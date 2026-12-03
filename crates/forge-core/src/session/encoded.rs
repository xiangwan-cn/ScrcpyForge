//! Compressed-packet fanout, independent of decoded-frame demand. Without a
//! direct viewer there is no packet copy, queue, or keyframe retention.
use bytes::Bytes;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, Notify};

const QUEUE_PACKETS: usize = 12;
const MAX_DIRECT_PACKET: usize = 8 * 1024 * 1024;
const MAX_BOOTSTRAP_BYTES: usize = 8 * 1024 * 1024;
// Two seconds at the maximum supported 120 FPS, with modest encoder jitter
// headroom. The byte ceiling remains independent of resolution/bitrate.
const MAX_BOOTSTRAP_PACKETS: usize = 256;
const KEYFRAME_REQUEST_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub epoch: u64,
    pub width: u32,
    pub height: u32,
    pub pts_us: i64,
    pub keyframe: bool,
    pub data: Bytes,
}

#[derive(Clone, Debug)]
pub enum EncodedEvent {
    Frame(EncodedFrame),
    Header { epoch: u64 },
    Discontinuity,
}

struct StreamInfo {
    epoch: u64,
    width: u32,
    height: u32,
    // Only while direct viewers exist, retain one complete, bounded GOP.
    // New viewers can join without resetting an existing viewer or script.
    bootstrap: VecDeque<EncodedFrame>,
    bootstrap_bytes: usize,
}

impl StreamInfo {
    fn clear_bootstrap(&mut self) {
        self.bootstrap.clear();
        self.bootstrap_bytes = 0;
    }
    fn retain_frame(&mut self, frame: &EncodedFrame) {
        if frame.keyframe {
            self.clear_bootstrap();
        }
        if !frame.keyframe && self.bootstrap.is_empty() {
            return;
        }
        if self.bootstrap.len() >= MAX_BOOTSTRAP_PACKETS
            || frame.data.len() > MAX_BOOTSTRAP_BYTES.saturating_sub(self.bootstrap_bytes)
        {
            // Never retain an incomplete reference chain.
            self.clear_bootstrap();
            return;
        }
        self.bootstrap_bytes += frame.data.len();
        self.bootstrap.push_back(frame.clone());
    }
}

pub struct EncodedHub {
    tx: broadcast::Sender<EncodedEvent>,
    viewers: AtomicU64,
    bytes: AtomicU64,
    info: Mutex<StreamInfo>,
    reset_requested: AtomicBool,
    last_reset: Mutex<Option<Instant>>,
    wake_reader: Arc<Notify>,
}

pub struct EncodedSubscription {
    hub: Arc<EncodedHub>,
    rx: broadcast::Receiver<EncodedEvent>,
    bootstrap: VecDeque<EncodedFrame>,
}

impl EncodedSubscription {
    pub async fn recv(&mut self) -> Result<EncodedEvent, broadcast::error::RecvError> {
        if let Some(frame) = self.bootstrap.pop_front() {
            return Ok(EncodedEvent::Frame(frame));
        }
        self.rx.recv().await
    }

    /// Ask for a fresh stream only after waiting for a natural keyframe.
    /// A lone subscriber may request a reset, but a late/slow subscriber
    /// must not restart a stream shared with another viewer.
    pub fn request_keyframe(&self) {
        self.hub.request_keyframe();
    }
}

impl Drop for EncodedSubscription {
    fn drop(&mut self) {
        if self.hub.viewers.fetch_sub(1, Ordering::AcqRel) == 1 {
            let mut info = self.hub.info.lock().unwrap();
            if self.hub.viewers() == 0 {
                info.clear_bootstrap();
                self.hub.reset_requested.store(false, Ordering::Release);
            }
        }
    }
}

impl EncodedHub {
    pub(crate) fn new(width: u32, height: u32, wake_reader: Arc<Notify>) -> Self {
        let (tx, _) = broadcast::channel(QUEUE_PACKETS);
        Self {
            tx,
            viewers: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            info: Mutex::new(StreamInfo {
                epoch: 1,
                width,
                height,
                bootstrap: VecDeque::new(),
                bootstrap_bytes: 0,
            }),
            reset_requested: AtomicBool::new(false),
            last_reset: Mutex::new(None),
            wake_reader,
        }
    }

    pub fn subscribe(self: &Arc<Self>) -> EncodedSubscription {
        // Snapshot the bounded GOP and subscribe to future events under the
        // same lock used by the producer: no gap or duplicate live packet.
        let info = self.info.lock().unwrap();
        let rx = self.tx.subscribe();
        let bootstrap = info.bootstrap.clone();
        self.viewers.fetch_add(1, Ordering::AcqRel);
        EncodedSubscription {
            hub: self.clone(),
            rx,
            bootstrap,
        }
    }

    pub fn viewers(&self) -> u64 {
        self.viewers.load(Ordering::Acquire)
    }

    /// Payload made available to direct viewers, counted once per packet,
    /// not multiplied by the number of clients.
    pub fn published_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    pub(super) fn header(&self, width: u32, height: u32) {
        let mut info = self.info.lock().unwrap();
        info.epoch = info.epoch.wrapping_add(1).max(1);
        info.width = width;
        info.height = height;
        info.clear_bootstrap();
        if self.viewers() != 0 {
            let _ = self.tx.send(EncodedEvent::Header { epoch: info.epoch });
        }
    }

    pub(super) fn publish(&self, pts_us: i64, keyframe: bool, data: &[u8]) {
        if self.viewers() == 0 {
            return;
        }
        let mut info = self.info.lock().unwrap();
        if self.viewers() == 0 {
            return;
        }
        if data.is_empty() || data.len() > MAX_DIRECT_PACKET {
            info.clear_bootstrap();
            let _ = self.tx.send(EncodedEvent::Discontinuity);
            return;
        }
        let frame = EncodedFrame {
            epoch: info.epoch,
            width: info.width,
            height: info.height,
            pts_us,
            keyframe,
            data: Bytes::copy_from_slice(data),
        };
        info.retain_frame(&frame);
        if self.tx.send(EncodedEvent::Frame(frame)).is_ok() {
            self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        }
    }

    fn request_keyframe(&self) {
        let mut last = self.last_reset.lock().unwrap();
        if self.viewers() == 1
            && last.is_none_or(|when| when.elapsed() >= KEYFRAME_REQUEST_INTERVAL)
        {
            *last = Some(Instant::now());
            self.reset_requested.store(true, Ordering::Release);
            self.wake_reader.notify_one();
        }
    }

    pub(super) fn take_keyframe_request(&self) -> bool {
        // Recheck the viewer count after consuming the flag: a second
        // subscriber may have joined since the request was queued.
        self.reset_requested.swap(false, Ordering::AcqRel) && self.viewers() == 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_demand_is_bounded_and_no_packets_are_retained_without_viewers() {
        let hub = Arc::new(EncodedHub::new(720, 1600, Arc::new(Notify::new())));
        hub.publish(0, true, b"unused");
        assert_eq!(hub.published_bytes(), 0);
        let mut a = hub.subscribe();
        let mut b = hub.subscribe();
        assert_eq!(hub.viewers(), 2);
        hub.publish(1, true, b"keyframe");
        let EncodedEvent::Frame(first) = a.recv().await.unwrap() else {
            panic!("expected frame")
        };
        let EncodedEvent::Frame(second) = b.recv().await.unwrap() else {
            panic!("expected frame")
        };
        assert_eq!(first.data.as_ref(), b"keyframe");
        assert_eq!(first.data.as_ptr(), second.data.as_ptr());
        a.request_keyframe();
        b.request_keyframe();
        assert!(!hub.take_keyframe_request());
        hub.header(1600, 720);
        assert!(matches!(
            a.recv().await.unwrap(),
            EncodedEvent::Header { epoch: 2 }
        ));
        drop((a, b));
        assert_eq!(hub.viewers(), 0);
        let before = hub.published_bytes();
        hub.publish(2, true, b"unused");
        assert_eq!(hub.published_bytes(), before);
    }

    #[tokio::test]
    async fn joining_viewer_cancels_an_unclaimed_reset() {
        let hub = Arc::new(EncodedHub::new(2, 2, Arc::new(Notify::new())));
        let first = hub.subscribe();
        first.request_keyframe();
        let second = hub.subscribe();
        assert!(!hub.take_keyframe_request());
        second.request_keyframe();
        assert!(!hub.take_keyframe_request());
        drop((first, second));
        assert_eq!(hub.viewers(), 0);
    }

    #[tokio::test]
    async fn bootstrap_keeps_a_complete_two_second_gop_within_byte_budget() {
        let hub = Arc::new(EncodedHub::new(2, 2, Arc::new(Notify::new())));
        let _first = hub.subscribe();
        for i in 0..240 {
            hub.publish(i, i == 0, b"packet");
        }
        let mut late = hub.subscribe();
        assert!(
            matches!(late.recv().await.unwrap(), EncodedEvent::Frame(frame)
            if frame.keyframe && frame.pts_us == 0)
        );
        for i in 1..240 {
            assert!(
                matches!(late.recv().await.unwrap(), EncodedEvent::Frame(frame)
                if frame.pts_us == i)
            );
        }
        for i in 240..=MAX_BOOTSTRAP_PACKETS as i64 {
            hub.publish(i, false, b"packet");
        }
        let mut after_limit = hub.subscribe();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), after_limit.recv())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn late_viewer_starts_with_complete_cached_gop_and_releases_cache() {
        let hub = Arc::new(EncodedHub::new(2, 2, Arc::new(Notify::new())));
        let first = hub.subscribe();
        hub.publish(1, true, b"IDR");
        hub.publish(2, false, b"delta");
        let mut late = hub.subscribe();
        hub.publish(3, false, b"live");
        for expected in [1, 2, 3] {
            assert!(
                matches!(late.recv().await.unwrap(), EncodedEvent::Frame(frame) if frame.pts_us == expected)
            );
        }
        drop((first, late));
        assert_eq!(hub.viewers(), 0);
        let mut next = hub.subscribe();
        assert!(tokio::time::timeout(Duration::from_millis(10), next.recv())
            .await
            .is_err());
    }

    #[tokio::test]
    async fn slow_direct_viewer_lags_instead_of_blocking_capture() {
        let hub = Arc::new(EncodedHub::new(2, 2, Arc::new(Notify::new())));
        let mut rx = hub.subscribe();
        for i in 0..64 {
            hub.publish(i, false, b"packet");
        }
        assert!(matches!(
            rx.recv().await,
            Err(broadcast::error::RecvError::Lagged(_))
        ));
    }
}

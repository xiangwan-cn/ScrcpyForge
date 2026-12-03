//! Ordered scrcpy stream transitions and ownership of the FFmpeg decoder.
use super::{encoded::EncodedHub, frames::FrameHub, input::VideoResetRequest};
use crate::{
    protocol::stream::{Codec, PacketReader, StreamPacket},
    video::FfmpegDecoder,
};
use anyhow::{bail, Context, Result};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, RwLock};

const MAX_VIDEO_DIMENSION: u32 = 8192;

pub(super) enum DecoderPacket {
    Reset {
        epoch: u64,
    },
    Session {
        epoch: u64,
        width: u32,
        height: u32,
    },
    Media {
        epoch: u64,
        data: Vec<u8>,
        pts_us: i64,
        keyframe: bool,
    },
}

const VIDEO_RESET_RETRY: Duration = Duration::from_secs(3);
const MAX_VIDEO_RESET_ATTEMPTS: u8 = 3;

// Only the socket reader produces decoder packets. Demand notifications
// never cancel a partially-read packet and never enqueue a cached keyframe
// out of order with the real stream.
struct VideoFlow {
    epoch: u64,
    demanded: bool,
    awaiting_header: bool,
    awaiting_keyframe: bool,
    reset_sent: bool,
    reset_attempts: u8,
    retry_at: Instant,
}

impl VideoFlow {
    fn new() -> Self {
        Self {
            epoch: 0,
            demanded: false,
            awaiting_header: false,
            awaiting_keyframe: false,
            reset_sent: false,
            reset_attempts: 0,
            retry_at: Instant::now(),
        }
    }

    // Return true if a packet completed before this synchronization must be
    // discarded. A reset sent during a pending socket read instead allows
    // that read to finish; old media is rejected until the new header.
    async fn sync(
        &mut self,
        frames: &FrameHub,
        packets: &mpsc::Sender<DecoderPacket>,
        resets: &mpsc::Sender<VideoResetRequest>,
        encoded: &EncodedHub,
    ) -> Result<bool> {
        let (demanded, epoch) = frames.video_state();
        let changed = self.epoch != epoch || self.demanded != demanded;
        if changed {
            self.epoch = epoch;
            self.demanded = demanded;
            self.awaiting_header = demanded;
            self.awaiting_keyframe = false;
            self.reset_sent = false;
            self.reset_attempts = 0;
            self.retry_at = Instant::now();
            // Wake blocking_recv even on a static screen. This releases the
            // codec/GPU context promptly when demand becomes suspended.
            packets
                .send(DecoderPacket::Reset { epoch })
                .await
                .context("decoder stopped")?;
        }
        if self.demanded
            && (self.awaiting_header || self.awaiting_keyframe)
            && Instant::now() >= self.retry_at
        {
            if self.reset_attempts >= MAX_VIDEO_RESET_ATTEMPTS {
                bail!("video reset did not produce a fresh stream");
            }
            self.awaiting_header = true;
            self.awaiting_keyframe = false;
            self.reset_sent = false;
            if request_video_reset(resets).await? {
                self.reset_sent = true;
                self.reset_attempts += 1;
                self.retry_at = Instant::now() + VIDEO_RESET_RETRY;
            } else {
                // The controller may be completing a legitimate long
                // gesture. Do not replay old frames or kill a healthy
                // control socket merely because the reset has to wait.
                self.retry_at = Instant::now() + Duration::from_millis(250);
            }
            let _ = encoded.take_keyframe_request();
            return Ok(true);
        }
        if encoded.take_keyframe_request()
            && !self.demanded
            && !self.awaiting_header
            && !self.awaiting_keyframe
        {
            // A Web viewer must not reset an active script or decoded preview.
            // Only a lone viewer of a suspended decode stream may request the
            // existing reset. Other viewers wait for a natural keyframe or
            // fall back to the existing JPEG path.
            let _ = request_video_reset(resets).await?;
        }
        Ok(changed)
    }

    fn accept_header(&mut self, frames: &FrameHub) -> Option<u64> {
        if !self.demanded || (self.awaiting_header && !self.reset_sent) {
            return None;
        }
        let epoch = frames.advance_stream_epoch(self.epoch, false)?;
        self.epoch = epoch;
        self.awaiting_header = false;
        self.awaiting_keyframe = true;
        self.reset_sent = false;
        self.retry_at = Instant::now() + VIDEO_RESET_RETRY;
        Some(epoch)
    }

    fn accept_media(&mut self, keyframe: bool) -> bool {
        if !self.demanded || self.awaiting_header || (self.awaiting_keyframe && !keyframe) {
            return false;
        }
        if self.awaiting_keyframe {
            self.awaiting_keyframe = false;
            self.reset_attempts = 0;
        }
        true
    }
}

async fn request_video_reset(resets: &mpsc::Sender<VideoResetRequest>) -> Result<bool> {
    let (done, result) = oneshot::channel();
    match resets.try_send(done) {
        Ok(()) => {}
        Err(mpsc::error::TrySendError::Full(_)) => return Ok(false),
        Err(mpsc::error::TrySendError::Closed(_)) => bail!("control writer stopped"),
    }
    match tokio::time::timeout(Duration::from_millis(500), result).await {
        Ok(Ok(result)) => result.map(|()| true),
        Ok(Err(_)) => bail!("control writer stopped"),
        Err(_) => Ok(false),
    }
}

pub(super) struct VideoReader {
    pub(super) frames: Arc<FrameHub>,
    pub(super) encoded: Arc<EncodedHub>,
    pub(super) size: Arc<RwLock<(u32, u32)>>,
    pub(super) alive: Arc<AtomicBool>,
    pub(super) packets: mpsc::Sender<DecoderPacket>,
    pub(super) resets: mpsc::Sender<VideoResetRequest>,
}

impl VideoReader {
    pub(super) async fn run<R: tokio::io::AsyncRead + Unpin>(
        self,
        mut video: R,
        mut reader: PacketReader,
        codec: Codec,
    ) -> Result<()> {
        let Self {
            frames,
            encoded,
            size,
            alive,
            packets,
            resets,
        } = self;
        let mut flow = VideoFlow::new();
        let notify = frames.demand_notify();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while alive.load(Ordering::Acquire) {
            flow.sync(&frames, &packets, &resets, &encoded).await?;
            let packet = {
                // Keep the future pinned across demand changes. read_exact is
                // not cancellation-safe in the middle of a packet header/body.
                let read = reader.read(&mut video, codec);
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        biased;
                        _ = notify.notified() => {
                            if !alive.load(Ordering::Acquire) { return Ok(()) }
                            flow.sync(&frames, &packets, &resets, &encoded).await?;
                        }
                        _ = tick.tick() => {
                            if !alive.load(Ordering::Acquire) { return Ok(()) }
                            flow.sync(&frames, &packets, &resets, &encoded).await?;
                        }
                        result = &mut read => break result?,
                    }
                }
            };
            let discard = flow.sync(&frames, &packets, &resets, &encoded).await?;
            match packet {
                StreamPacket::Session { width, height, .. } => {
                    validate_video_dimensions(width, height)?;
                    encoded.header(width, height);
                    let epoch = if discard {
                        None
                    } else {
                        flow.accept_header(&frames)
                    };
                    {
                        let mut dimensions = size.write().await;
                        if *dimensions != (width, height) {
                            *dimensions = (width, height);
                            frames.record_dimension_change();
                        }
                    }
                    // Never wait for a full decoder queue while holding the
                    // dimensions write lock: the decoder also needs this lock.
                    if let Some(epoch) = epoch {
                        packets
                            .send(DecoderPacket::Session {
                                epoch,
                                width,
                                height,
                            })
                            .await
                            .context("decoder stopped")?;
                    }
                }
                StreamPacket::Media {
                    pts_us,
                    keyframe,
                    data,
                } => {
                    frames.record_source_packet();
                    // The wire stream remains available even when decoded
                    // frames have no consumers. Fanout copies only compressed
                    // bytes and only while at least one direct viewer exists.
                    encoded.publish(pts_us.unwrap_or(0), keyframe, &data);
                    if discard || !flow.accept_media(keyframe) {
                        continue;
                    }
                    packets
                        .send(DecoderPacket::Media {
                            epoch: flow.epoch,
                            data,
                            pts_us: pts_us.unwrap_or(0),
                            keyframe,
                        })
                        .await
                        .context("decoder stopped")?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn run_video_decoder(
    mut packets: mpsc::Receiver<DecoderPacket>,
    codec: Codec,
    frames: Arc<FrameHub>,
    size: Arc<RwLock<(u32, u32)>>,
    alive: Arc<AtomicBool>,
) {
    let mut decoder: Option<FfmpegDecoder> = None;
    let mut decoder_epoch = None;
    let mut decoder_size = (0, 0);
    let mut frame_seq = 0u64;
    let mut awaiting_keyframe = true;
    let mut force_software = false;
    let mut failures = 0u8;
    while let Some(packet) = packets.blocking_recv() {
        if !alive.load(Ordering::Acquire) {
            break;
        }
        let (demanded, current_epoch) = frames.video_state();
        if !demanded || decoder_epoch.is_some_and(|epoch| epoch != current_epoch) {
            decoder = None;
            decoder_epoch = None;
            awaiting_keyframe = true;
        }
        let (epoch, data, pts_us, keyframe) = match packet {
            DecoderPacket::Reset { epoch } => {
                if epoch == current_epoch {
                    decoder = None;
                    decoder_epoch = None;
                    awaiting_keyframe = true;
                }
                continue;
            }
            DecoderPacket::Session {
                epoch,
                width,
                height,
            } => {
                if demanded && epoch == current_epoch {
                    decoder = None;
                    decoder_epoch = Some(epoch);
                    decoder_size = (width, height);
                    awaiting_keyframe = true;
                }
                continue;
            }
            DecoderPacket::Media {
                epoch,
                data,
                pts_us,
                keyframe,
            } => (epoch, data, pts_us, keyframe),
        };
        if !demanded
            || epoch != current_epoch
            || decoder_epoch != Some(epoch)
            || (awaiting_keyframe && !keyframe)
        {
            continue;
        }
        if decoder.is_none() {
            let opened = if force_software {
                FfmpegDecoder::software(codec, decoder_size.0, decoder_size.1)
            } else {
                FfmpegDecoder::new(codec, decoder_size.0, decoder_size.1)
            };
            match opened {
                Ok(value) => decoder = Some(value),
                Err(error) => {
                    frames.record_decode_error(error.to_string());
                    tracing::error!(%error, "decoder init failed");
                    break;
                }
            }
        }
        let current = decoder.as_mut().expect("decoder initialized");
        match current.decode(&data, pts_us) {
            Ok(decoded) => {
                awaiting_keyframe = false;
                if !decoded.is_empty() {
                    failures = 0;
                }
                for frame in decoded {
                    {
                        let mut dimensions = size.blocking_write();
                        // A header may invalidate this frame while the
                        // decoder is running. Do not overwrite new geometry.
                        if frames.demand_epoch() != epoch {
                            continue;
                        }
                        if *dimensions != (frame.width, frame.height) {
                            *dimensions = (frame.width, frame.height);
                            frames.record_dimension_change();
                        }
                    }
                    frame_seq = frame_seq.wrapping_add(1);
                    frames.publish_for_epoch(epoch, frame.with_sequence(frame_seq));
                }
            }
            Err(error) => {
                if current.uses_hardware() {
                    force_software = true;
                    tracing::warn!(
                        "VA-API decoding failed; recovering with software on a fresh stream"
                    );
                }
                decoder = None;
                decoder_epoch = None;
                awaiting_keyframe = true;
                frames.record_decode_error(error.to_string());
                failures = failures.saturating_add(1);
                if failures >= MAX_VIDEO_RESET_ATTEMPTS {
                    tracing::warn!(%error, "repeated video decode failures");
                    break;
                }
                // Never feed a later delta into a newly opened codec.
                // Ask the reader to reset the server and wait for its new
                // session/config/keyframe chain.
                let _ = frames.advance_stream_epoch(epoch, true);
            }
        }
    }
    alive.store(false, Ordering::Release);
}

pub(super) fn validate_video_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0
        || height == 0
        || !width.is_multiple_of(2)
        || !height.is_multiple_of(2)
        || width > MAX_VIDEO_DIMENSION
        || height > MAX_VIDEO_DIMENSION
    {
        bail!("video dimensions are outside the supported range")
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::frames::SessionActivityState;
    use tokio::io::AsyncWriteExt;
    async fn next_decoder_packet(rx: &mut mpsc::Receiver<DecoderPacket>) -> DecoderPacket {
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap()
    }

    fn encoded_packet(keyframe: bool, pts: u64, body: &[u8]) -> Vec<u8> {
        let mut packet = (pts | if keyframe { 1u64 << 61 } else { 0 })
            .to_be_bytes()
            .to_vec();
        packet.extend((body.len() as u32).to_be_bytes());
        packet.extend(body);
        packet
    }

    #[tokio::test]
    async fn direct_viewer_receives_packets_while_decoded_frames_stay_suspended() {
        use crate::session::encoded::EncodedEvent;
        let hub = Arc::new(FrameHub::new());
        let encoded = Arc::new(EncodedHub::new(2, 2, hub.demand_notify()));
        let mut direct = encoded.subscribe();
        let size = Arc::new(RwLock::new((2, 2)));
        let alive = Arc::new(AtomicBool::new(true));
        let (mut wire, video) = tokio::io::duplex(1024);
        let (packet_tx, mut packet_rx) = mpsc::channel(8);
        let (reset_tx, mut reset_rx) = mpsc::channel(1);
        let task = tokio::spawn(
            VideoReader {
                frames: hub.clone(),
                encoded: encoded.clone(),
                size,
                alive: alive.clone(),
                packets: packet_tx,
                resets: reset_tx,
            }
            .run(video, PacketReader::default(), Codec::H264),
        );

        wire.write_all(&encoded_packet(true, 1, &[1, 2]))
            .await
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(1), direct.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(event, EncodedEvent::Frame(frame) if frame.data.as_ref() == [1, 2]));
        assert!(!hub.video_demand());
        assert!(packet_rx.try_recv().is_err());
        assert_eq!(hub.metrics_now().source_packets, 1);
        assert_eq!(hub.metrics_now().decoded_frames, 0);

        direct.request_keyframe();
        let reset = tokio::time::timeout(Duration::from_secs(1), reset_rx.recv())
            .await
            .unwrap()
            .unwrap();
        reset.send(Ok(())).unwrap();
        let mut header = (1u64 << 63).to_be_bytes().to_vec();
        header[4..8].copy_from_slice(&2u32.to_be_bytes());
        header.extend(4u32.to_be_bytes());
        wire.write_all(&header).await.unwrap();
        wire.write_all(&encoded_packet(true, 2, &[3, 4]))
            .await
            .unwrap();
        assert!(matches!(
            direct.recv().await.unwrap(),
            EncodedEvent::Header { epoch: 2 }
        ));
        assert!(
            matches!(direct.recv().await.unwrap(), EncodedEvent::Frame(frame) if frame.epoch == 2 && frame.height == 4)
        );
        assert!(!hub.video_demand());
        assert!(packet_rx.try_recv().is_err());

        drop(direct);
        assert_eq!(encoded.viewers(), 0);
        alive.store(false, Ordering::Release);
        hub.demand_notify().notify_one();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn browser_request_does_not_reset_active_decoder() {
        let hub = Arc::new(FrameHub::new());
        let _lease = hub.acquire_frame_request();
        let (demanded, epoch) = hub.video_state();
        let mut flow = VideoFlow {
            demanded,
            epoch,
            ..VideoFlow::new()
        };
        let encoded = Arc::new(EncodedHub::new(2, 2, hub.demand_notify()));
        let viewer = encoded.subscribe();
        let (packet_tx, _packet_rx) = mpsc::channel(8);
        let (reset_tx, mut reset_rx) = mpsc::channel(1);
        viewer.request_keyframe();
        assert!(!flow
            .sync(&hub, &packet_tx, &reset_tx, &encoded)
            .await
            .unwrap());
        assert!(reset_rx.try_recv().is_err());
        assert!(hub.video_demand());
    }

    #[tokio::test]
    async fn reader_keeps_partial_packets_and_requires_a_fresh_reset_header_and_keyframe() {
        let hub = Arc::new(FrameHub::new());
        let size = Arc::new(RwLock::new((2, 2)));
        let alive = Arc::new(AtomicBool::new(true));
        let (mut wire, video) = tokio::io::duplex(1024);
        let (packet_tx, mut packet_rx) = mpsc::channel(8);
        let (reset_tx, mut reset_rx) = mpsc::channel(1);
        let task = tokio::spawn(
            VideoReader {
                frames: hub.clone(),
                encoded: Arc::new(EncodedHub::new(2, 2, hub.demand_notify())),
                size: size.clone(),
                alive: alive.clone(),
                packets: packet_tx,
                resets: reset_tx,
            }
            .run(video, PacketReader::default(), Codec::H264),
        );
        let old = encoded_packet(true, 1, &[1, 2, 3, 4]);
        wire.write_all(&old[..5]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let lease = hub.acquire_frame_request();
        let reset = tokio::time::timeout(Duration::from_secs(2), reset_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let first_epoch = hub.demand_epoch();
        assert!(
            matches!(next_decoder_packet(&mut packet_rx).await, DecoderPacket::Reset { epoch } if epoch == first_epoch)
        );
        reset.send(Ok(())).unwrap();
        // Finish the old packet (including its partially read header), then
        // send an old delta. Neither belongs to the reset response.
        wire.write_all(&old[5..]).await.unwrap();
        wire.write_all(&encoded_packet(false, 2, &[9]))
            .await
            .unwrap();
        let mut header = (1u64 << 63).to_be_bytes().to_vec();
        header[4..8].copy_from_slice(&4u32.to_be_bytes());
        header.extend(2u32.to_be_bytes());
        wire.write_all(&header).await.unwrap();
        wire.write_all(&encoded_packet(false, 3, &[8]))
            .await
            .unwrap();
        wire.write_all(&encoded_packet(true, 4, &[5, 6]))
            .await
            .unwrap();
        let epoch = match next_decoder_packet(&mut packet_rx).await {
            DecoderPacket::Session {
                epoch,
                width: 4,
                height: 2,
            } => epoch,
            _ => panic!("expected fresh session header before any media"),
        };
        assert_ne!(epoch, first_epoch);
        match next_decoder_packet(&mut packet_rx).await {
            DecoderPacket::Media {
                epoch: media_epoch,
                pts_us: 4,
                keyframe: true,
                data,
            } => {
                assert_eq!(media_epoch, epoch);
                assert_eq!(data, vec![5, 6]);
            }
            _ => panic!("expected the new keyframe, not an old packet or delta"),
        }
        assert_eq!(*size.read().await, (4, 2));
        // With no more socket data, suspension still wakes the decoder.
        drop(lease);
        hub.expire_idle_for_test(Duration::from_secs(2));
        assert_eq!(hub.activity().0, SessionActivityState::Suspended);
        assert!(
            matches!(next_decoder_packet(&mut packet_rx).await, DecoderPacket::Reset { epoch: e } if e == hub.demand_epoch())
        );
        alive.store(false, Ordering::Release);
        hub.demand_notify().notify_one();
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}

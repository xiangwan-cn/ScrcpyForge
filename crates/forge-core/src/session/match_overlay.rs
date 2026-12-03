//! Bounded, opt-in diagnostic results from existing template matches.
//! No image, template contents, target paths, or input actions are published.
use super::frames::FrameHub;
use crate::{cv::Match, video::VideoFrame};
use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::Instant;
use tokio::sync::watch;

const MAX_BOXES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct MatchBox {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub confidence: f32,
}

#[derive(Clone, Debug, Serialize)]
pub struct MatchSnapshot {
    pub generation: u64,
    pub video_epoch: u64,
    pub frame_seq: u64,
    pub pts_us: i64,
    pub width: u32,
    pub height: u32,
    pub boxes: Vec<MatchBox>,
    pub omitted: usize,
    #[serde(skip)]
    published_at: Instant,
}

impl MatchSnapshot {
    pub fn age_ms(&self) -> u64 {
        self.published_at
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64
    }
}

pub struct MatchOverlayHub {
    tx: watch::Sender<Option<Arc<MatchSnapshot>>>,
}

impl Default for MatchOverlayHub {
    fn default() -> Self {
        let (tx, _) = watch::channel(None);
        Self { tx }
    }
}

impl MatchOverlayHub {
    pub fn watched(&self) -> bool {
        self.viewer_count() != 0
    }

    pub fn viewer_count(&self) -> usize {
        self.tx.receiver_count()
    }

    pub fn subscribe(self: &Arc<Self>) -> MatchSubscription {
        MatchSubscription {
            hub: self.clone(),
            rx: Some(self.tx.subscribe()),
        }
    }

    pub(super) fn publish(&self, snapshot: MatchSnapshot) {
        // send() does not retain a new value if every viewer has left.
        let _ = self.tx.send(Some(Arc::new(snapshot)));
    }

    pub(super) fn clear(&self) {
        self.tx.send_if_modified(|value| value.take().is_some());
    }

    pub(super) fn clear_scan(&self, generation: u64, frame: &VideoFrame) {
        self.tx.send_if_modified(|value| {
            let Some(previous) = value.as_ref() else {
                return false;
            };
            if previous.generation != generation || previous.boxes.is_empty() {
                return false;
            }
            // A real scan found no qualifying matches. Timestamp the clear
            // against that scan, not against the previous successful frame.
            *value = Some(Arc::new(MatchSnapshot {
                generation,
                video_epoch: frame.video_epoch,
                frame_seq: frame.frame_seq,
                pts_us: frame.presentation_time_us,
                width: frame.width,
                height: frame.height,
                boxes: Vec::new(),
                omitted: 0,
                published_at: Instant::now(),
            }));
            true
        });
    }
}

pub struct MatchSubscription {
    hub: Arc<MatchOverlayHub>,
    rx: Option<watch::Receiver<Option<Arc<MatchSnapshot>>>>,
}

impl MatchSubscription {
    pub async fn changed(&mut self) -> Result<(), watch::error::RecvError> {
        self.rx.as_mut().unwrap().changed().await
    }
    pub fn latest(&mut self) -> Option<Arc<MatchSnapshot>> {
        self.rx.as_mut().unwrap().borrow_and_update().clone()
    }
}

impl Drop for MatchSubscription {
    fn drop(&mut self) {
        self.rx.take();
        self.hub.tx.send_if_modified(|value| {
            if self.hub.watched() {
                false
            } else {
                value.take().is_some()
            }
        });
    }
}

#[derive(Default)]
struct Collected {
    boxes: Vec<MatchBox>,
    omitted: usize,
    scanned: bool,
}

/// Owned by one Lua worker. Disabled callbacks do not allocate, lock the
/// collector, or serialize anything. Only successful CV return values enter
/// the diagnostic slot; script return values and actions are unchanged.
pub(crate) struct MatchCollector {
    frames: Arc<FrameHub>,
    generation: u64,
    enabled: AtomicBool,
    collected: Mutex<Collected>,
}

impl MatchCollector {
    pub(crate) fn new(frames: Arc<FrameHub>, generation: u64) -> Self {
        Self {
            frames,
            generation,
            enabled: AtomicBool::new(false),
            collected: Mutex::new(Collected::default()),
        }
    }

    pub(crate) fn begin(&self) {
        let enabled = self.frames.match_overlay.watched();
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            let mut data = self.collected.lock().unwrap();
            data.boxes.clear();
            data.omitted = 0;
            data.scanned = false;
        }
    }

    pub(crate) fn record(&self, frame: &VideoFrame, threshold: f32, matches: &[Match]) {
        if !self.enabled.load(Ordering::Relaxed)
            // A threshold of zero is used by scripts to obtain candidate
            // scores for their own classification, not a confirmed hit.
            || !threshold.is_finite()
            || threshold <= 0.0
            || !self.frames.match_overlay.watched()
        {
            return;
        }
        let mut data = self.collected.lock().unwrap();
        data.scanned = true;
        if matches.is_empty() {
            return;
        }
        let remaining = MAX_BOXES.saturating_sub(data.boxes.len());
        data.omitted = data
            .omitted
            .saturating_add(matches.len().saturating_sub(remaining));
        for item in matches.iter().take(remaining) {
            if !item.confidence.is_finite() || item.width == 0 || item.height == 0 {
                continue;
            }
            // Native matching returns centers, with integer half sizes.
            let x =
                (i64::from(item.x) - i64::from(item.width / 2)).clamp(0, i64::from(frame.width));
            let y =
                (i64::from(item.y) - i64::from(item.height / 2)).clamp(0, i64::from(frame.height));
            let right = (i64::from(item.x) - i64::from(item.width / 2) + i64::from(item.width))
                .clamp(x, i64::from(frame.width));
            let bottom = (i64::from(item.y) - i64::from(item.height / 2) + i64::from(item.height))
                .clamp(y, i64::from(frame.height));
            if right == x || bottom == y {
                continue;
            }
            let next = MatchBox {
                x: x as u32,
                y: y as u32,
                width: (right - x) as u32,
                height: (bottom - y) as u32,
                confidence: item.confidence.clamp(0.0, 1.0),
            };
            if let Some(old) = data.boxes.iter_mut().find(|b| {
                (b.x, b.y, b.width, b.height) == (next.x, next.y, next.width, next.height)
            }) {
                old.confidence = old.confidence.max(next.confidence);
            } else {
                data.boxes.push(next);
            }
        }
        if data.boxes.is_empty() {
            return;
        }
        self.frames.publish_match_overlay(MatchSnapshot {
            generation: self.generation,
            video_epoch: frame.video_epoch,
            frame_seq: frame.frame_seq,
            pts_us: frame.presentation_time_us,
            width: frame.width,
            height: frame.height,
            boxes: data.boxes.clone(),
            omitted: data.omitted,
            published_at: Instant::now(),
        });
    }

    pub(crate) fn finish(&self, frame: &VideoFrame) {
        if self.enabled.swap(false, Ordering::Relaxed) && self.frames.match_overlay.watched() {
            let data = self.collected.lock().unwrap();
            if data.scanned && data.boxes.is_empty() {
                self.frames
                    .clear_match_overlay_frame(self.generation, frame);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_boxes_are_opt_in_bounded_and_generation_safe() {
        let frames = Arc::new(FrameHub::new());
        let generation = frames.begin_script();
        let frame = VideoFrame::new_i420(100, 100, vec![128; 15000], 1234)
            .with_sequence(7)
            .with_epoch(frames.demand_epoch());
        let collector = MatchCollector::new(frames.clone(), generation);
        let found = Match {
            x: 20,
            y: 30,
            width: 11,
            height: 8,
            confidence: 0.95,
            template_index: 0,
        };
        collector.begin();
        collector.record(&frame, 0.8, std::slice::from_ref(&found));
        collector.finish(&frame);
        let mut viewer = frames.match_overlay.subscribe();
        assert!(viewer.latest().is_none());
        collector.begin();
        collector.record(&frame, 0.0, std::slice::from_ref(&found));
        collector.finish(&frame);
        assert!(
            viewer.latest().is_none(),
            "score probes are not positive matches"
        );
        collector.begin();
        collector.record(&frame, 0.8, std::slice::from_ref(&found));
        let result = viewer.latest().unwrap();
        assert_eq!((result.boxes[0].x, result.boxes[0].y), (15, 26));
        assert_eq!(result.pts_us, 1234);
        collector.record(&frame, 0.8, &vec![found; 4096]);
        let result = viewer.latest().unwrap();
        assert!(result.boxes.len() <= MAX_BOXES);
        assert!(result.omitted > 0);
        collector.finish(&frame);
        collector.begin();
        collector.finish(&frame);
        assert!(
            !viewer.latest().unwrap().boxes.is_empty(),
            "a waiting callback is not a failed scan"
        );
        let next = VideoFrame::new_i420(100, 100, vec![128; 15000], 5678)
            .with_sequence(8)
            .with_epoch(frames.demand_epoch());
        collector.begin();
        collector.record(&next, 0.8, &[]);
        collector.finish(&next);
        let cleared = viewer.latest().unwrap();
        assert!(cleared.boxes.is_empty());
        assert_eq!(cleared.frame_seq, 8);
        frames.detach_script_now();
        collector.begin();
        collector.record(
            &frame,
            0.8,
            &[Match {
                x: 2,
                y: 2,
                width: 2,
                height: 2,
                confidence: 1.0,
                template_index: 0,
            }],
        );
        assert!(viewer.latest().is_none());
        drop(viewer);
        assert!(!frames.match_overlay.watched());
    }
}

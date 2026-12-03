//! Demand state, frame ownership, and the latest-only consumer slots.
use super::{
    match_overlay::{MatchOverlayHub, MatchSnapshot},
    options::{PreviewMode, PreviewProfile},
};
use crate::video::VideoFrame;
use serde::Serialize;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{broadcast, watch};

mod metrics;
pub use metrics::SessionMetrics;
use metrics::{push_time, MetricWindow};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionActivityState {
    Active,
    IdleGrace,
    Suspended,
}

const IDLE_GRACE: Duration = Duration::from_secs(10);
const SNAPSHOT_IDLE_GRACE: Duration = Duration::from_secs(1);
pub struct FrameHub {
    pub match_overlay: Arc<MatchOverlayHub>,
    latest: watch::Sender<Option<Arc<VideoFrame>>>,
    preview: broadcast::Sender<Arc<VideoFrame>>,
    // These are deliberately short synchronous locks. `publish()` runs on
    // the decoder thread and must never await a Tokio mutex or strategy task.
    mode: std::sync::Mutex<PreviewMode>,
    last_preview: std::sync::Mutex<Instant>,
    script: std::sync::Mutex<ScriptSlot>,
    preview_profile: std::sync::Mutex<PreviewProfile>,
    started: Instant,
    decoded: AtomicU64,
    previewed: AtomicU64,
    preview_dropped: AtomicU64,
    scripted: AtomicU64,
    script_published: AtomicU64,
    script_dropped: AtomicU64,
    script_rescans: AtomicU64,
    script_source_seq: AtomicU64,
    source_packets: AtomicU64,
    video_packet_errors: AtomicU64,
    video_decode_errors: AtomicU64,
    video_dimension_changes: AtomicU64,
    video_resets: AtomicU64,
    last_video_error: std::sync::Mutex<Option<String>>,
    preview_leases: AtomicU64,
    frame_requests: AtomicU64,
    script_demand: AtomicBool,
    demand_epoch: AtomicU64,
    demand_notify: Arc<tokio::sync::Notify>,
    activity: std::sync::Mutex<ActivityState>,
    last_publish_us: AtomicU64,
    input_batches: AtomicU64,
    input_failures: AtomicU64,
    last_input_us: AtomicU64,
    window: std::sync::Mutex<MetricWindow>,
}

pub struct PreviewLease {
    hub: Arc<FrameHub>,
}

impl Drop for PreviewLease {
    fn drop(&mut self) {
        self.hub.release_preview();
    }
}

/// A short-lived lease for an explicit frame request (for example `/latest` or
/// template capture). Unlike a preview lease, this request reactivates the
/// decoder even when continuous preview mode is disabled.
pub struct FrameRequestLease {
    hub: Arc<FrameHub>,
}

impl Drop for FrameRequestLease {
    fn drop(&mut self) {
        self.hub.release_frame_request();
    }
}

struct ScriptSlot {
    generation: u64,
    sender: Option<watch::Sender<Option<Arc<VideoFrame>>>>,
    pending_seq: Option<u64>,
    active: bool,
}

struct ActivityState {
    state: SessionActivityState,
    idle_since: Option<Instant>,
    idle_grace: Duration,
}
impl FrameHub {
    pub fn new() -> Self {
        let (latest, _) = watch::channel(None);
        let (preview, _) = broadcast::channel(2);
        Self {
            match_overlay: Default::default(),
            latest,
            preview,
            // A session can remain connected without an active preview
            // consumer. Five-second preview keeps the default lightweight
            // while one-shot frame requests and scripts still wake decoding
            // immediately when they need a frame.
            mode: std::sync::Mutex::new(PreviewMode::FiveSeconds),
            last_preview: std::sync::Mutex::new(Instant::now() - Duration::from_secs(10)),
            script: std::sync::Mutex::new(ScriptSlot {
                generation: 0,
                sender: None,
                pending_seq: None,
                active: false,
            }),
            preview_profile: std::sync::Mutex::new(PreviewProfile::Eco),
            started: Instant::now(),
            decoded: AtomicU64::new(0),
            previewed: AtomicU64::new(0),
            preview_dropped: AtomicU64::new(0),
            scripted: AtomicU64::new(0),
            script_published: AtomicU64::new(0),
            script_dropped: AtomicU64::new(0),
            script_rescans: AtomicU64::new(0),
            script_source_seq: AtomicU64::new(0),
            source_packets: AtomicU64::new(0),
            video_packet_errors: AtomicU64::new(0),
            video_decode_errors: AtomicU64::new(0),
            video_dimension_changes: AtomicU64::new(0),
            video_resets: AtomicU64::new(0),
            last_video_error: std::sync::Mutex::new(None),
            preview_leases: AtomicU64::new(0),
            frame_requests: AtomicU64::new(0),
            script_demand: AtomicBool::new(false),
            demand_epoch: AtomicU64::new(0),
            demand_notify: Arc::new(tokio::sync::Notify::new()),
            activity: std::sync::Mutex::new(ActivityState {
                state: SessionActivityState::Suspended,
                idle_since: Some(Instant::now()),
                idle_grace: IDLE_GRACE,
            }),
            last_publish_us: AtomicU64::new(0),
            input_batches: AtomicU64::new(0),
            input_failures: AtomicU64::new(0),
            last_input_us: AtomicU64::new(0),
            window: Default::default(),
        }
    }
    pub fn latest(&self) -> watch::Receiver<Option<Arc<VideoFrame>>> {
        self.latest.subscribe()
    }
    pub fn preview(&self) -> broadcast::Receiver<Arc<VideoFrame>> {
        self.preview.subscribe()
    }
    /// Register a preview consumer. The lease is released automatically when
    /// the WebSocket or other consumer is dropped.
    pub fn acquire_preview(self: &Arc<Self>) -> PreviewLease {
        self.preview_leases.fetch_add(1, Ordering::AcqRel);
        self.refresh_activity();
        PreviewLease { hub: self.clone() }
    }
    pub fn preview_leases(&self) -> u64 {
        self.preview_leases.load(Ordering::Acquire)
    }
    /// Register a one-shot frame consumer. The lease stays active until the
    /// request has copied or encoded the frame, then lets the normal idle
    /// grace period resume.
    pub fn acquire_frame_request(self: &Arc<Self>) -> FrameRequestLease {
        self.frame_requests.fetch_add(1, Ordering::AcqRel);
        self.refresh_activity();
        FrameRequestLease { hub: self.clone() }
    }
    pub fn frame_requests(&self) -> u64 {
        self.frame_requests.load(Ordering::Acquire)
    }
    pub fn demand_notify(&self) -> Arc<tokio::sync::Notify> {
        self.demand_notify.clone()
    }
    fn script_active(&self) -> bool {
        self.script_demand.load(Ordering::Acquire)
    }
    fn frame_request_active(&self) -> bool {
        self.frame_requests() > 0
    }
    fn preview_active(&self) -> bool {
        self.preview_leases() > 0 && *self.mode.lock().unwrap() != PreviewMode::Off
    }
    // Call while holding the activity lock. Publication holds the same
    // lock, so a decoder for an obsolete epoch cannot refill either watch
    // slot after invalidation.
    fn invalidate_video_locked(&self) -> u64 {
        let epoch = self
            .demand_epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let mut slot = self.script.lock().unwrap();
        self.latest.send_replace(None);
        self.match_overlay.clear();
        if slot.pending_seq.take().is_some() {
            self.script_dropped.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(sender) = slot.sender.as_ref() {
            sender.send_replace(None);
        }
        epoch
    }

    fn activate_locked(&self, activity: &mut ActivityState) {
        if activity.state == SessionActivityState::Suspended {
            self.invalidate_video_locked();
            self.demand_notify.notify_one();
        }
        // IdleGrace never discards packets. Returning from it is a warm
        // transition, not a new decoder generation.
        activity.state = SessionActivityState::Active;
        activity.idle_since = None;
    }
    fn release_preview(&self) {
        let mut current = self.preview_leases.load(Ordering::Acquire);
        while current != 0 {
            match self.preview_leases.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => current = next,
            }
        }
        self.refresh_activity();
    }
    fn release_frame_request(&self) {
        let mut current = self.frame_requests.load(Ordering::Acquire);
        while current != 0 {
            match self.frame_requests.compare_exchange_weak(
                current,
                current - 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => current = next,
            }
        }
        self.refresh_activity_with_grace(SNAPSHOT_IDLE_GRACE);
    }
    fn refresh_activity(&self) {
        self.refresh_activity_with_grace(IDLE_GRACE);
    }
    fn refresh_activity_with_grace(&self, idle_grace: Duration) {
        let now = Instant::now();
        let mut activity = self.activity.lock().unwrap();
        // Re-read demand after taking the activity lock. Computing it before
        // locking allows a concurrent preview lease or script generation to
        // be overwritten by a stale Active -> IdleGrace transition.
        let active = self.script_active() || self.preview_active() || self.frame_request_active();
        if active {
            self.activate_locked(&mut activity);
            return;
        }
        match activity.state {
            SessionActivityState::Active => {
                activity.state = SessionActivityState::IdleGrace;
                activity.idle_since = Some(now);
                activity.idle_grace = idle_grace;
            }
            SessionActivityState::IdleGrace => {
                let idle_since = activity.idle_since.get_or_insert(now);
                let expired = idle_since.elapsed() >= activity.idle_grace;
                if expired {
                    activity.state = SessionActivityState::Suspended;
                    self.invalidate_video_locked();
                    self.demand_notify.notify_one();
                }
            }
            SessionActivityState::Suspended => {}
        }
    }
    pub fn activity(&self) -> (SessionActivityState, u64) {
        self.refresh_activity();
        let activity = self.activity.lock().unwrap();
        let idle_for_ms = activity
            .idle_since
            .map(|since| since.elapsed().as_millis().min(u64::MAX as u128) as u64)
            .unwrap_or(0);
        // Idle suspends decoding, while the server and transport stay alive.
        // A preview/script can resume without another push or startup wake.
        (activity.state, idle_for_ms)
    }
    /// Whether the decoder should retain and distribute decoded frames. During
    /// IdleGrace the decoder stays warm for quick reconnects; only Suspended
    /// drops encoded packets before FFmpeg.
    pub fn video_demand(&self) -> bool {
        self.video_state().0
    }
    pub(super) fn video_state(&self) -> (bool, u64) {
        self.refresh_activity();
        let activity = self.activity.lock().unwrap();
        (
            activity.state != SessionActivityState::Suspended,
            self.demand_epoch(),
        )
    }
    pub fn demand_epoch(&self) -> u64 {
        self.demand_epoch.load(Ordering::Acquire)
    }

    pub fn frame_is_current(&self, frame: &VideoFrame) -> bool {
        self.demand_epoch() == frame.video_epoch
    }

    // A new session header or a decoder failure also invalidates the
    // reference chain. Return None if the demand changed concurrently.
    pub(super) fn advance_stream_epoch(&self, expected: u64, wake_reader: bool) -> Option<u64> {
        let activity = self.activity.lock().unwrap();
        if activity.state == SessionActivityState::Suspended || self.demand_epoch() != expected {
            return None;
        }
        let epoch = self.invalidate_video_locked();
        if wake_reader {
            self.demand_notify.notify_one();
        }
        Some(epoch)
    }
    pub fn set_preview_mode_now(&self, mode: PreviewMode) {
        *self.mode.lock().unwrap() = mode;
        self.refresh_activity();
    }
    pub fn preview_mode_now(&self) -> PreviewMode {
        *self.mode.lock().unwrap()
    }
    pub fn set_preview_profile_now(&self, profile: PreviewProfile) {
        *self.preview_profile.lock().unwrap() = profile;
    }
    /// Return the small, stable portion of session state used by `/state`.
    /// Keeping this separate from `metrics_now()` avoids calculating rolling
    /// percentiles merely to validate a long-lived state ETag.
    pub fn stable_state_now(
        &self,
    ) -> (SessionActivityState, bool, u64, PreviewProfile, PreviewMode) {
        let (activity_state, _) = self.activity();
        let script = self.script.lock().unwrap();
        let script_active = script.active;
        let script_generation = script.generation;
        drop(script);
        let preview_profile = *self.preview_profile.lock().unwrap();
        let preview_mode = self.preview_mode_now();
        (
            activity_state,
            script_active,
            script_generation,
            preview_profile,
            preview_mode,
        )
    }
    pub fn begin_script(&self) -> u64 {
        let mut slot = self.script.lock().unwrap();
        self.match_overlay.clear();
        slot.generation = slot.generation.wrapping_add(1).max(1);
        slot.sender = None;
        slot.pending_seq = None;
        slot.active = true;
        let generation = slot.generation;
        self.script_demand.store(true, Ordering::Release);
        drop(slot);
        self.refresh_activity();
        generation
    }
    pub fn script_generation(&self) -> u64 {
        self.script.lock().unwrap().generation
    }
    pub fn attach_script_for_generation(
        &self,
        sender: watch::Sender<Option<Arc<VideoFrame>>>,
        generation: u64,
    ) -> bool {
        let mut slot = self.script.lock().unwrap();
        if slot.generation != generation {
            return false;
        }
        self.scripted.store(0, Ordering::Relaxed);
        self.script_published.store(0, Ordering::Relaxed);
        self.script_dropped.store(0, Ordering::Relaxed);
        self.script_rescans.store(0, Ordering::Relaxed);
        self.script_source_seq.store(0, Ordering::Relaxed);
        {
            let mut window = self.window.lock().unwrap();
            window.scripted.clear();
            window.script_ms.clear();
        }
        slot.pending_seq = None;
        // Install the sender before reading latest. If a decoder publishes in
        // between, publish() takes the same slot lock first and replaces the
        // value after this initial injection.
        slot.sender = Some(sender.clone());
        slot.active = true;
        self.script_demand.store(true, Ordering::Release);
        if let Some(frame) = self
            .latest
            .borrow()
            .clone()
            .filter(|frame| self.frame_is_current(frame))
        {
            self.queue_script_frame(&mut slot, frame);
        }
        drop(slot);
        self.refresh_activity();
        true
    }
    pub fn detach_script_now(&self) {
        let mut slot = self.script.lock().unwrap();
        self.match_overlay.clear();
        slot.generation = slot.generation.wrapping_add(1).max(1);
        slot.sender = None;
        slot.pending_seq = None;
        slot.active = false;
        self.script_demand.store(false, Ordering::Release);
        drop(slot);
        self.refresh_activity();
    }
    pub fn detach_script_if(&self, generation: u64) -> bool {
        let mut slot = self.script.lock().unwrap();
        if slot.generation != generation {
            return false;
        }
        self.match_overlay.clear();
        slot.generation = slot.generation.wrapping_add(1).max(1);
        slot.sender = None;
        slot.pending_seq = None;
        slot.active = false;
        self.script_demand.store(false, Ordering::Release);
        drop(slot);
        self.refresh_activity();
        true
    }

    fn queue_script_frame(&self, slot: &mut ScriptSlot, frame: Arc<VideoFrame>) {
        if let Some(sender) = slot.sender.as_ref() {
            if slot.pending_seq.replace(frame.frame_seq).is_some() {
                self.script_dropped.fetch_add(1, Ordering::Relaxed);
            }
            self.script_published.fetch_add(1, Ordering::Relaxed);
            sender.send_replace(Some(frame));
        }
    }

    pub(crate) fn publish_match_overlay(&self, snapshot: MatchSnapshot) {
        if !self.match_overlay.watched() {
            return;
        }
        let slot = self.script.lock().unwrap();
        if slot.active
            && slot.generation == snapshot.generation
            && self.demand_epoch() == snapshot.video_epoch
        {
            self.match_overlay.publish(snapshot);
        }
    }

    pub(crate) fn clear_match_overlay_frame(&self, generation: u64, frame: &VideoFrame) {
        let slot = self.script.lock().unwrap();
        if slot.active && slot.generation == generation && self.frame_is_current(frame) {
            self.match_overlay.clear_scan(generation, frame);
        }
    }

    // Claim the current watch value under the producer's slot lock. This
    // distinguishes replaced pending frames from an in-flight callback or
    // a timer recheck, even when the timer and a fresh frame wake together.
    pub(crate) fn take_script_frame(
        &self,
        generation: u64,
        receiver: &mut watch::Receiver<Option<Arc<VideoFrame>>>,
    ) -> Option<Arc<VideoFrame>> {
        let mut slot = self.script.lock().unwrap();
        if !slot.active || slot.generation != generation {
            return None;
        }
        let frame = receiver
            .borrow_and_update()
            .clone()
            .filter(|frame| self.frame_is_current(frame));
        if frame.as_ref().map(|f| f.frame_seq) == slot.pending_seq {
            slot.pending_seq = None;
        }
        frame
    }

    pub(super) fn script_input_current(&self, generation: u64, epoch: Option<u64>) -> bool {
        let slot = self.script.lock().unwrap();
        slot.active
            && slot.generation == generation
            && epoch.is_none_or(|epoch| self.demand_epoch() == epoch)
    }

    pub(super) fn publish_for_epoch(&self, epoch: u64, frame: VideoFrame) -> bool {
        let activity = self.activity.lock().unwrap();
        if activity.state == SessionActivityState::Suspended || self.demand_epoch() != epoch {
            return false;
        }
        self.publish(Arc::new(frame.with_epoch(epoch)));
        true
    }

    fn publish(&self, frame: Arc<VideoFrame>) {
        let started = Instant::now();
        self.decoded.fetch_add(1, Ordering::Relaxed);
        push_time(&mut self.window.lock().unwrap().decoded);
        // Keep the script-slot lock before the latest-frame watch lock. Attach
        // uses the same order so a publish racing a new run cannot deadlock or
        // put an older initial frame after a newer one.
        {
            let mut slot = self.script.lock().unwrap();
            self.latest.send_replace(Some(frame.clone()));
            // A script always receives the newest decoded frame. Replacing the
            // slot is non-blocking, so slow image processing can never build a
            // latency queue. Sending while the slot lock is held also prevents
            // a detached run from receiving a late frame.
            self.queue_script_frame(&mut slot, frame.clone());
        }
        let mode = *self.mode.lock().unwrap();
        let profile = *self.preview_profile.lock().unwrap();
        let interval = match mode {
            PreviewMode::Off => None,
            PreviewMode::FiveSeconds => Some(Duration::from_secs(5)),
            PreviewMode::Realtime => Some(match profile {
                PreviewProfile::Realtime => Duration::from_millis(33),
                PreviewProfile::Balanced => Duration::from_millis(100),
                PreviewProfile::Eco => Duration::from_millis(500),
                PreviewProfile::Auto => Duration::from_millis(200),
            }),
        };
        let emit = if self.preview.receiver_count() == 0 {
            false
        } else if let Some(interval) = interval {
            let mut last = self.last_preview.lock().unwrap();
            if last.elapsed() >= interval {
                *last = Instant::now();
                true
            } else {
                false
            }
        } else {
            false
        };
        if emit {
            if self.preview.send(frame).is_ok() {
                self.previewed.fetch_add(1, Ordering::Relaxed);
                push_time(&mut self.window.lock().unwrap().previewed);
            } else {
                self.preview_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.last_publish_us.store(
            started.elapsed().as_micros().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }
}

#[cfg(test)]
impl FrameHub {
    pub(super) fn expire_idle_for_test(&self, elapsed: Duration) {
        self.activity.lock().unwrap().idle_since = Some(Instant::now() - elapsed);
        self.refresh_activity();
    }
}

impl Default for FrameHub {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;

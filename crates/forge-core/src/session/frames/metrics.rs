use super::{FrameHub, SessionActivityState};
use crate::session::options::PreviewProfile;
use serde::Serialize;
use std::{
    collections::VecDeque,
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Serialize)]
pub struct SessionMetrics {
    /// Media packets accepted by the existing reader, independent of decoder
    /// demand. This is an arrival rate, not an advertised capture FPS limit.
    pub source_packets: u64,
    pub source_fps: f64,
    pub last_packet_age_ms: Option<f64>,
    pub decoded_frames: u64,
    pub preview_frames: u64,
    pub preview_dropped_frames: u64,
    pub script_frames: u64,
    pub dropped_script_frames: u64,
    pub decoded_fps: f64,
    pub preview_fps: f64,
    pub script_fps: f64,
    pub latest_frame_age_ms: f64,
    pub average_script_ms: f64,
    pub script_p50_ms: f64,
    pub script_p95_ms: f64,
    pub script_published: u64,
    pub script_rescans: u64,
    pub script_source_seq: u64,
    pub script_generation: u64,
    pub last_publish_us: u64,
    pub input_batches: u64,
    pub input_failures: u64,
    pub last_input_us: u64,
    pub video_packet_errors: u64,
    pub video_decode_errors: u64,
    pub video_dimension_changes: u64,
    pub video_epoch: u64,
    pub video_resets: u64,
    pub last_video_error: Option<String>,
    pub latest_frame_seq: u64,
    pub preview_leases: u64,
    pub script_active: bool,
    pub activity_state: SessionActivityState,
    pub idle_for_ms: u64,
    pub preview_profile: PreviewProfile,
}

#[derive(Default)]
pub(super) struct MetricWindow {
    pub(super) received: VecDeque<Instant>,
    pub(super) last_received: Option<Instant>,
    pub(super) decoded: VecDeque<Instant>,
    pub(super) previewed: VecDeque<Instant>,
    pub(super) scripted: VecDeque<Instant>,
    pub(super) script_ms: VecDeque<u64>,
}

impl FrameHub {
    pub fn metrics_now(&self) -> SessionMetrics {
        let preview_profile = *self.preview_profile.lock().unwrap();
        // Advance IdleGrace/Suspended before sampling the latest frame so a
        // snapshot cannot report an old image together with `suspended`.
        let (activity_state, idle_for_ms) = self.activity();
        let decoded = self.decoded.load(Ordering::Relaxed);
        let preview = self.previewed.load(Ordering::Relaxed);
        let script_frames = self.scripted.load(Ordering::Relaxed);
        let published = self.script_published.load(Ordering::Relaxed);
        let cutoff = Instant::now() - Duration::from_secs(5);
        let mut window = self.window.lock().unwrap();
        prune(&mut window.received, cutoff);
        prune(&mut window.decoded, cutoff);
        prune(&mut window.previewed, cutoff);
        prune(&mut window.scripted, cutoff);
        let seconds = self.started.elapsed().as_secs_f64().clamp(0.001, 5.0);
        let source_fps = window.received.len() as f64 / seconds;
        let last_packet_age_ms = window
            .last_received
            .map(|last| last.elapsed().as_secs_f64() * 1000.0);
        let source_packets = self.source_packets.load(Ordering::Relaxed);
        let decoded_fps = window.decoded.len() as f64 / seconds;
        let preview_fps = window.previewed.len() as f64 / seconds;
        let script_fps = window.scripted.len() as f64 / seconds;
        let mut samples = window.script_ms.iter().copied().collect::<Vec<_>>();
        drop(window);
        let average_script_ms = if samples.is_empty() {
            0.0
        } else {
            samples.iter().map(|v| *v as f64).sum::<f64>() / samples.len() as f64 / 1_000_000.0
        };
        samples.sort_unstable();
        let percentile = |p: f64| {
            samples
                .get(((samples.len().saturating_sub(1)) as f64 * p) as usize)
                .copied()
                .unwrap_or(0) as f64
                / 1_000_000.0
        };
        // End the watch borrow before taking the script-slot lock. Publish and
        // attach use slot -> latest ordering, so keeping both guards alive in
        // one struct literal could reintroduce a lock inversion.
        let (latest_frame_age_ms, latest_frame_seq) = self
            .latest
            .borrow()
            .as_ref()
            .filter(|frame| self.frame_is_current(frame))
            .map(|frame| (frame.age_ms(), frame.frame_seq))
            .unwrap_or((0.0, 0));
        let script = self.script.lock().unwrap();
        let script_generation = script.generation;
        let script_active = script.active;
        drop(script);
        SessionMetrics {
            source_packets,
            source_fps,
            last_packet_age_ms,
            decoded_frames: decoded,
            preview_frames: preview,
            preview_dropped_frames: self.preview_dropped.load(Ordering::Relaxed),
            script_frames,
            dropped_script_frames: self.script_dropped.load(Ordering::Relaxed),
            decoded_fps,
            preview_fps,
            script_fps,
            latest_frame_age_ms,
            average_script_ms,
            script_p50_ms: percentile(0.50),
            script_p95_ms: percentile(0.95),
            script_published: published,
            script_rescans: self.script_rescans.load(Ordering::Relaxed),
            script_source_seq: self.script_source_seq.load(Ordering::Relaxed),
            script_generation,
            last_publish_us: self.last_publish_us.load(Ordering::Relaxed),
            input_batches: self.input_batches.load(Ordering::Relaxed),
            input_failures: self.input_failures.load(Ordering::Relaxed),
            last_input_us: self.last_input_us.load(Ordering::Relaxed),
            video_packet_errors: self.video_packet_errors.load(Ordering::Relaxed),
            video_decode_errors: self.video_decode_errors.load(Ordering::Relaxed),
            video_dimension_changes: self.video_dimension_changes.load(Ordering::Relaxed),
            video_epoch: self.demand_epoch(),
            video_resets: self.video_resets.load(Ordering::Relaxed),
            last_video_error: self.last_video_error.lock().unwrap().clone(),
            latest_frame_seq,
            preview_leases: self.preview_leases(),
            script_active,
            activity_state,
            idle_for_ms,
            preview_profile,
        }
    }
    pub(in crate::session) fn record_source_packet(&self) {
        let mut window = self.window.lock().unwrap();
        push_time(&mut window.received);
        window.last_received = window.received.back().copied();
        self.source_packets.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_script_for_generation(
        &self,
        elapsed: Duration,
        frame_seq: u64,
        rescan: bool,
        generation: u64,
    ) {
        // Keep the generation guard and metric update under one lock. A
        // callback can finish while a new run is being attached; releasing the
        // guard before incrementing counters would let that stale callback
        // pollute the new run's metrics after its reset.
        let slot = self.script.lock().unwrap();
        if slot.generation != generation {
            return;
        }
        let ns = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        self.scripted.fetch_add(1, Ordering::Relaxed);
        self.script_source_seq.store(frame_seq, Ordering::Relaxed);
        if rescan {
            self.script_rescans.fetch_add(1, Ordering::Relaxed);
        }
        let mut window = self.window.lock().unwrap();
        push_time(&mut window.scripted);
        if window.script_ms.len() >= 256 {
            window.script_ms.pop_front();
        }
        window.script_ms.push_back(ns);
    }
    pub fn record_packet_error(&self, error: impl Into<String>) {
        self.video_packet_errors.fetch_add(1, Ordering::Relaxed);
        *self.last_video_error.lock().unwrap() = Some(error.into());
    }
    pub fn record_decode_error(&self, error: impl Into<String>) {
        self.video_decode_errors.fetch_add(1, Ordering::Relaxed);
        *self.last_video_error.lock().unwrap() = Some(error.into());
    }
    pub(in crate::session) fn record_input(&self, elapsed: Duration, success: bool) {
        self.input_batches.fetch_add(1, Ordering::Relaxed);
        if !success {
            self.input_failures.fetch_add(1, Ordering::Relaxed);
        }
        self.last_input_us.store(
            elapsed.as_micros().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }
    pub(in crate::session) fn record_input_rejected(&self) {
        self.input_failures.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_dimension_change(&self) {
        self.video_dimension_changes.fetch_add(1, Ordering::Relaxed);
    }
    pub(in crate::session) fn record_video_reset(&self) {
        self.video_resets.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_preview_dropped(&self, count: u64) {
        self.preview_dropped.fetch_add(count, Ordering::Relaxed);
    }
}

pub(super) fn push_time(queue: &mut VecDeque<Instant>) {
    if queue.len() >= 1200 {
        queue.pop_front();
    }
    queue.push_back(Instant::now());
}
fn prune(queue: &mut VecDeque<Instant>, cutoff: Instant) {
    while queue.front().is_some_and(|value| *value < cutoff) {
        queue.pop_front();
    }
}

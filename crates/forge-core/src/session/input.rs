//! Serialized control messages, deadlines, and script-run validity.
use super::{frames::FrameHub, ScrcpySession};
use crate::protocol::control;
use anyhow::{bail, Context, Result};
use rand::Rng;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWriteExt,
    sync::{mpsc, oneshot},
};

const MAX_SWIPE_DURATION_MS: u64 = 60_000;
const MAX_SWIPE_STEPS: u64 = 240;
const MAX_MULTI_TOUCH: usize = 10;
const MAX_TAP_RADIUS: u32 = 4096;

/// A control request rejected before any bytes were sent. In particular, a
/// queued gesture expiring is not a transport failure and must not be retried
/// automatically by a caller.
#[derive(Debug)]
pub struct InputNotDispatched(&'static str);

impl std::fmt::Display for InputNotDispatched {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for InputNotDispatched {}

pub(super) struct InputBatch {
    messages: Vec<(Vec<u8>, Duration)>,
    deadline: tokio::time::Instant,
    planned_delay: Duration,
    state: Arc<AtomicU8>,
    script: Option<ScriptInputScope>,
    done: oneshot::Sender<Result<()>>,
}

const INPUT_PENDING: u8 = 0;
const INPUT_STARTED: u8 = 1;
const INPUT_REJECTED: u8 = 2;

#[derive(Clone)]
pub(crate) struct ScriptInputScope {
    pub generation: u64,
    pub video_epoch: Option<u64>,
    pub cancelled: Arc<AtomicBool>,
}
impl ScriptInputScope {
    fn is_current(&self, frames: &FrameHub) -> bool {
        !self.cancelled.load(Ordering::Acquire)
            && frames.script_input_current(self.generation, self.video_epoch)
    }
}

// The scope is tied to the individual Lua host-call future, never to a
// shared session or runtime thread. Public non-script input APIs remain
// unchanged, while the writer can revalidate a queued script operation.
tokio::task_local! {
    static SCRIPT_INPUT_SCOPE: ScriptInputScope;
}
pub(crate) async fn scoped_script_input<T>(
    scope: ScriptInputScope,
    future: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    SCRIPT_INPUT_SCOPE.scope(scope, future).await
}

fn reject_pending_input(state: &AtomicU8, frames: &FrameHub) -> bool {
    if state
        .compare_exchange(
            INPUT_PENDING,
            INPUT_REJECTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
    {
        frames.record_input_rejected();
        true
    } else {
        false
    }
}

pub(super) type VideoResetRequest = oneshot::Sender<Result<()>>;

pub(super) async fn run_control_writer<W: tokio::io::AsyncWrite + Unpin>(
    mut control: W,
    mut input_rx: mpsc::Receiver<InputBatch>,
    mut reset_rx: mpsc::Receiver<VideoResetRequest>,
    alive: Arc<AtomicBool>,
    frames: Arc<FrameHub>,
) {
    while alive.load(Ordering::Acquire) {
        // A reset waits for the current gesture to finish, but does not sit
        // behind the entire user-input queue. Both messages use one writer.
        let batch = tokio::select! {
            biased;
            reset = reset_rx.recv() => {
                let Some(done) = reset else { break };
                if done.is_closed() {
                    continue;
                }
                let result = tokio::time::timeout(Duration::from_millis(500), async {
                    control.write_all(&control::reset_video()).await?;
                    control.flush().await?;
                    Ok::<(), anyhow::Error>(())
                })
                .await
                .unwrap_or_else(|_| Err(anyhow::anyhow!("video reset write timed out")));
                let failed = result.is_err();
                if !failed {
                    frames.record_video_reset();
                }
                let _ = done.send(result);
                if failed {
                    break;
                }
                continue;
            }
            batch = input_rx.recv() => {
                let Some(batch) = batch else { break };
                batch
            }
        };
        let can_start = || {
            !batch.done.is_closed()
                && alive.load(Ordering::Acquire)
                && batch
                    .script
                    .as_ref()
                    .is_none_or(|scope| scope.is_current(&frames))
                && tokio::time::Instant::now() < batch.deadline
                && tokio::time::Instant::now()
                    .checked_add(batch.planned_delay)
                    .is_some_and(|finish| finish <= batch.deadline)
        };
        if !can_start() {
            reject_pending_input(&batch.state, &frames);
            let _ = batch.done.send(Err(InputNotDispatched(
                "input expired or was cancelled before dispatch",
            )
            .into()));
            continue;
        }
        if batch
            .state
            .compare_exchange(
                INPUT_PENDING,
                INPUT_STARTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            let _ = batch.done.send(Err(
                InputNotDispatched("input expired before dispatch").into()
            ));
            continue;
        }
        if !can_start() {
            // Cancellation may race the claim. No control bytes have been
            // sent yet; reject without leaving an obsolete gesture queued.
            batch.state.store(INPUT_REJECTED, Ordering::Release);
            frames.record_input_rejected();
            let _ = batch.done.send(Err(InputNotDispatched(
                "input expired or was cancelled before dispatch",
            )
            .into()));
            continue;
        }
        let started = Instant::now();
        let result = tokio::time::timeout_at(batch.deadline, async {
            for (message, delay) in batch.messages {
                if !alive.load(Ordering::Acquire) {
                    bail!("session is stopped");
                }
                control.write_all(&message).await?;
                let wake_at = tokio::time::Instant::now() + delay;
                loop {
                    let remaining = wake_at.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    if !alive.load(Ordering::Acquire) {
                        bail!("session is stopped");
                    }
                    let step = remaining.min(Duration::from_millis(50));
                    tokio::time::sleep(step).await;
                }
            }
            control.flush().await?;
            Ok(())
        })
        .await
        .unwrap_or_else(|_| {
            Err(anyhow::anyhow!(
                "input execution deadline exceeded; outcome may be unknown"
            ))
        });
        let failed = result.is_err();
        frames.record_input(started.elapsed(), !failed);
        let _ = batch.done.send(result);
        // Once a gesture begins, dropping the caller is not permission to
        // leave a finger/key pressed. Finish it within its deadline. A
        // write failure/timeout closes the unhealthy control session.
        if failed {
            break;
        }
    }
    alive.store(false, Ordering::Release);
    let _ = tokio::time::timeout(Duration::from_millis(500), control.shutdown()).await;
}

impl ScrcpySession {
    async fn send_input(&self, messages: Vec<(Vec<u8>, Duration)>) -> Result<()> {
        if !self.is_alive() {
            bail!("session is stopped")
        }
        if messages.is_empty() || messages.len() > MAX_SWIPE_STEPS as usize + 2 {
            bail!("input batch contains too many messages")
        }
        let total_bytes = messages
            .iter()
            .try_fold(0usize, |total, (bytes, _)| total.checked_add(bytes.len()));
        if total_bytes.is_none_or(|bytes| bytes > 256 * 1024) {
            bail!("input batch is too large")
        }
        let planned_delay = messages
            .iter()
            .fold(Duration::ZERO, |total, (_, delay)| total + *delay);
        let deadline = tokio::time::Instant::now() + planned_delay + Duration::from_millis(500);
        let script = SCRIPT_INPUT_SCOPE.try_with(Clone::clone).ok();
        if script
            .as_ref()
            .is_some_and(|scope| !scope.is_current(&self.frames))
        {
            self.frames.record_input_rejected();
            bail!("script input belongs to an obsolete frame or run");
        }
        let sender = self
            .input
            .lock()
            .await
            .clone()
            .context("input writer stopped")?;
        let (tx, rx) = oneshot::channel();
        let state = Arc::new(AtomicU8::new(INPUT_PENDING));
        if let Err(error) = sender.try_send(InputBatch {
            messages,
            deadline,
            planned_delay,
            state: state.clone(),
            script,
            done: tx,
        }) {
            self.frames.record_input_rejected();
            return Err(match error {
                mpsc::error::TrySendError::Full(_) => InputNotDispatched("input queue busy").into(),
                mpsc::error::TrySendError::Closed(_) => {
                    InputNotDispatched("input writer stopped").into()
                }
            });
        }
        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                if reject_pending_input(&state, &self.frames) {
                    return Err(InputNotDispatched("input writer stopped before dispatch").into());
                }
                bail!("input writer stopped; outcome may be unknown")
            }
            Err(_) => {
                if reject_pending_input(&state, &self.frames) {
                    return Err(InputNotDispatched("input expired before dispatch").into());
                }
                if state.load(Ordering::Acquire) == INPUT_STARTED {
                    bail!("input timed out after dispatch; outcome may be unknown");
                }
                Err(InputNotDispatched("input expired before dispatch").into())
            }
        }
    }
    pub async fn tap(&self, x: i32, y: i32) -> Result<()> {
        let size = *self.size.read().await;
        self.tap_at_size(x, y, size).await
    }

    /// Bind browser gestures to the dimensions of the displayed image.
    /// Encode that same size even if a rotation races the control write;
    /// scrcpy rejects touches targeting a different video size.
    pub async fn tap_in_frame(&self, x: i32, y: i32, size: (u32, u32)) -> Result<()> {
        if *self.size.read().await != size {
            bail!("capture dimensions changed")
        }
        self.tap_at_size(x, y, size).await
    }

    async fn tap_at_size(&self, x: i32, y: i32, (w, h): (u32, u32)) -> Result<()> {
        validate_point(x, y, w, h)?;
        let mut bytes = control::touch(control::TouchAction::Down, x, y, w as u16, h as u16);
        bytes.extend(control::touch(
            control::TouchAction::Up,
            x,
            y,
            w as u16,
            h as u16,
        ));
        self.send_input(vec![(bytes, Duration::ZERO)]).await
    }
    pub async fn tap_random(&self, x: i32, y: i32, radius: u32) -> Result<()> {
        let (w, h) = *self.size.read().await;
        validate_point(x, y, w, h)?;
        if radius > MAX_TAP_RADIUS {
            bail!("tap radius must be at most {MAX_TAP_RADIUS} pixels")
        }
        let (tx, ty) = random_point(x, y, radius);
        self.tap(
            tx.clamp(0, w.saturating_sub(1) as i32),
            ty.clamp(0, h.saturating_sub(1) as i32),
        )
        .await
    }
    pub async fn swipe(&self, x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: u64) -> Result<()> {
        let size = *self.size.read().await;
        self.swipe_at_size((x1, y1), (x2, y2), duration_ms, size)
            .await
    }

    pub async fn swipe_in_frame(
        &self,
        from: (i32, i32),
        to: (i32, i32),
        duration_ms: u64,
        size: (u32, u32),
    ) -> Result<()> {
        if *self.size.read().await != size {
            bail!("capture dimensions changed")
        }
        self.swipe_at_size(from, to, duration_ms, size).await
    }

    async fn swipe_at_size(
        &self,
        (x1, y1): (i32, i32),
        (x2, y2): (i32, i32),
        duration_ms: u64,
        (w, h): (u32, u32),
    ) -> Result<()> {
        if !(1..=MAX_SWIPE_DURATION_MS).contains(&duration_ms) {
            bail!("swipe duration_ms must be between 1 and {MAX_SWIPE_DURATION_MS}")
        }
        validate_point(x1, y1, w, h)?;
        validate_point(x2, y2, w, h)?;
        let steps = (duration_ms / 16).clamp(2, MAX_SWIPE_STEPS);
        let delay = Duration::from_millis(duration_ms / (steps - 1));
        let messages = (0..steps)
            .map(|i| {
                let t = i as f64 / (steps - 1) as f64;
                let x = (x1 as f64 + (x2 - x1) as f64 * t) as i32;
                let y = (y1 as f64 + (y2 - y1) as f64 * t) as i32;
                let action = if i == 0 {
                    control::TouchAction::Down
                } else if i == steps - 1 {
                    control::TouchAction::Up
                } else {
                    control::TouchAction::Move
                };
                (
                    control::touch(action, x, y, w as u16, h as u16),
                    if i + 1 < steps { delay } else { Duration::ZERO },
                )
            })
            .collect();
        self.send_input(messages).await
    }
    pub async fn long_press(&self, x: i32, y: i32, duration_ms: u64) -> Result<()> {
        let (w, h) = *self.size.read().await;
        if !(1..=MAX_SWIPE_DURATION_MS).contains(&duration_ms) {
            bail!("long_press duration_ms must be between 1 and {MAX_SWIPE_DURATION_MS}")
        }
        validate_point(x, y, w, h)?;
        self.send_input(vec![
            (
                control::touch(control::TouchAction::Down, x, y, w as u16, h as u16),
                Duration::from_millis(duration_ms),
            ),
            (
                control::touch(control::TouchAction::Up, x, y, w as u16, h as u16),
                Duration::ZERO,
            ),
        ])
        .await
    }
    pub async fn multi_tap(&self, points: &[(i32, i32)]) -> Result<()> {
        let (w, h) = *self.size.read().await;
        if points.is_empty() || points.len() > MAX_MULTI_TOUCH {
            bail!("multi_tap requires between 1 and {MAX_MULTI_TOUCH} points")
        }
        for &(x, y) in points {
            validate_point(x, y, w, h)?;
        }
        let mut bytes = Vec::new();
        for (i, (x, y)) in points.iter().enumerate() {
            bytes.extend(control::touch_pointer(
                control::TouchAction::Down,
                *x,
                *y,
                w as u16,
                h as u16,
                i as u64,
            ))
        }
        let mut up = Vec::new();
        for (i, (x, y)) in points.iter().enumerate() {
            up.extend(control::touch_pointer(
                control::TouchAction::Up,
                *x,
                *y,
                w as u16,
                h as u16,
                i as u64,
            ))
        }
        self.send_input(vec![
            (bytes, Duration::from_millis(50)),
            (up, Duration::ZERO),
        ])
        .await
    }
    pub async fn key(&self, code: u32, long_press: bool) -> Result<()> {
        if code > 0xffff {
            bail!("key code must be between 0 and 65535")
        }
        self.send_input(vec![
            (
                control::keycode(code, 0, 0),
                if long_press {
                    Duration::from_millis(500)
                } else {
                    Duration::ZERO
                },
            ),
            (control::keycode(code, 1, 0), Duration::ZERO),
        ])
        .await
    }
    pub async fn back(&self) -> Result<()> {
        self.send_input(vec![(
            control::back_or_screen_on(0).to_vec(),
            Duration::ZERO,
        )])
        .await
    }
    pub async fn screen_power(&self, on: bool) -> Result<()> {
        self.send_input(vec![(control::screen_power(on).to_vec(), Duration::ZERO)])
            .await?;
        self.requested_screen_power
            .store(if on { 2 } else { 1 }, Ordering::Relaxed);
        Ok(())
    }
    pub async fn rotate_device(&self) -> Result<()> {
        self.send_input(vec![(control::rotate_device().to_vec(), Duration::ZERO)])
            .await
    }
    pub async fn text(&self, value: &str) -> Result<()> {
        if value.len() > 4 * 1024 {
            bail!("text must be at most 4096 bytes")
        }
        self.send_input(vec![(control::text(value), Duration::ZERO)])
            .await
    }
}

fn validate_point(x: i32, y: i32, width: u32, height: u32) -> Result<()> {
    if width == 0
        || height == 0
        || width > u16::MAX as u32
        || height > u16::MAX as u32
        || x < 0
        || y < 0
        || x >= width as i32
        || y >= height as i32
    {
        bail!("input coordinates are outside the device screen")
    }
    Ok(())
}

fn random_point(x: i32, y: i32, radius: u32) -> (i32, i32) {
    if radius == 0 {
        return (x, y);
    }
    let mut rng = rand::rng();
    loop {
        let r = radius.min(i32::MAX as u32) as i32;
        let dx = rng.random_range(-r..=r);
        let dy = rng.random_range(-r..=r);
        if dx as i64 * dx as i64 + dy as i64 * dy as i64 <= r as i64 * r as i64 {
            return (x.saturating_add(dx), y.saturating_add(dy));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adb::AdbTarget, protocol::stream::Codec};

    #[tokio::test]
    async fn video_reset_is_serialized_without_counting_as_a_device_input() {
        let frames = Arc::new(FrameHub::new());
        let alive = Arc::new(AtomicBool::new(true));
        let (_input_tx, input_rx) = mpsc::channel(16);
        let (reset_tx, reset_rx) = mpsc::channel(1);
        let (control, mut wire) = tokio::io::duplex(64);
        let writer = tokio::spawn(run_control_writer(
            control,
            input_rx,
            reset_rx,
            alive,
            frames.clone(),
        ));
        let (done, response) = oneshot::channel();
        reset_tx.send(done).await.unwrap();
        assert_eq!(wire.read_u8().await.unwrap(), 17);
        response.await.unwrap().unwrap();
        let metrics = frames.metrics_now();
        assert_eq!(
            (
                metrics.video_resets,
                metrics.input_batches,
                metrics.input_failures
            ),
            (1, 0, 0)
        );
        drop(reset_tx);
        writer.await.unwrap();
    }
    use tokio::{
        io::AsyncReadExt,
        sync::{Mutex, RwLock},
    };
    #[test]
    fn random_tap_stays_inside_radius() {
        for _ in 0..1000 {
            let (x, y) = random_point(100, 200, 12);
            let dx = (x - 100) as i64;
            let dy = (y - 200) as i64;
            assert!(dx * dx + dy * dy <= 144)
        }
    }
    #[test]
    fn zero_radius_is_exact() {
        assert_eq!(random_point(10, 20, 0), (10, 20));
    }
    fn mock_input_session(
        sender: mpsc::Sender<InputBatch>,
        frames: Arc<FrameHub>,
    ) -> Arc<ScrcpySession> {
        Arc::new(ScrcpySession {
            serial: "synthetic".into(),
            device_id: "synthetic".into(),
            aliases: Vec::new(),
            id: uuid::Uuid::nil(),
            target: AdbTarget::serial("synthetic"),
            device_name: "synthetic".into(),
            codec: Codec::H264,
            capture: crate::session::options::SessionOptions::default().capture_settings(),
            size: Arc::new(RwLock::new((2, 2))),
            encoded: Arc::new(super::super::encoded::EncodedHub::new(
                2,
                2,
                frames.demand_notify(),
            )),
            frames,
            input: Arc::new(Mutex::new(Some(sender))),
            server: Arc::new(Mutex::new(None)),
            forward_ports: [0, 0],
            alive: Arc::new(AtomicBool::new(true)),
            // No device or ADB resources were ever acquired by this mock.
            cleanup_started: Arc::new(AtomicBool::new(true)),
            requested_screen_power: AtomicU8::new(0),
        })
    }

    #[tokio::test]
    async fn timed_out_queued_input_never_reaches_the_control_writer() {
        let frames = Arc::new(FrameHub::new());
        let (sender, receiver) = mpsc::channel(16);
        let (reset_tx, reset_rx) = mpsc::channel(1);
        let session = mock_input_session(sender, frames.clone());
        let error = session
            .send_input(vec![(b"expired".to_vec(), Duration::ZERO)])
            .await
            .unwrap_err();
        assert!(error.to_string().contains("before dispatch"));
        assert!(error.is::<InputNotDispatched>());
        let (control, mut wire) = tokio::io::duplex(64);
        let writer = tokio::spawn(run_control_writer(
            control,
            receiver,
            reset_rx,
            session.alive.clone(),
            frames.clone(),
        ));
        session
            .send_input(vec![(b"ok".to_vec(), Duration::ZERO)])
            .await
            .unwrap();
        let mut received = [0; 2];
        wire.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"ok");
        assert!(
            tokio::time::timeout(Duration::from_millis(20), wire.read_u8())
                .await
                .is_err()
        );
        let metrics = frames.metrics_now();
        assert_eq!((metrics.input_batches, metrics.input_failures), (1, 1));
        drop(reset_tx);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn manual_tap_during_script_gesture_does_not_split_gesture_or_end_script() {
        let frames = Arc::new(FrameHub::new());
        let generation = frames.begin_script();
        let (sender, receiver) = mpsc::channel(16);
        let (reset_tx, reset_rx) = mpsc::channel(1);
        let session = mock_input_session(sender, frames.clone());
        let (control, mut wire) = tokio::io::duplex(256);
        let writer = tokio::spawn(run_control_writer(
            control,
            receiver,
            reset_rx,
            session.alive.clone(),
            frames.clone(),
        ));
        let script = session.clone();
        let scope = ScriptInputScope {
            generation,
            video_epoch: Some(frames.demand_epoch()),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let scripted =
            tokio::spawn(
                async move { scoped_script_input(scope, script.long_press(0, 0, 100)).await },
            );

        // The scripted finger is already down when the operator clicks.
        let mut message = [0u8; 32];
        tokio::time::timeout(Duration::from_secs(1), wire.read_exact(&mut message))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            message.as_slice(),
            control::touch(control::TouchAction::Down, 0, 0, 2, 2)
        );
        let manual = session.clone();
        let tapped = tokio::spawn(async move { manual.tap_in_frame(1, 1, (2, 2)).await });

        // A human tap must never be inserted between the script's Down/Up.
        for (action, x, y) in [
            (control::TouchAction::Up, 0, 0),
            (control::TouchAction::Down, 1, 1),
            (control::TouchAction::Up, 1, 1),
        ] {
            tokio::time::timeout(Duration::from_secs(1), wire.read_exact(&mut message))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(message.as_slice(), control::touch(action, x, y, 2, 2));
        }
        scripted.await.unwrap().unwrap();
        tapped.await.unwrap().unwrap();
        assert!(frames.script_input_current(generation, None));
        let metrics = frames.metrics_now();
        assert_eq!((metrics.input_batches, metrics.input_failures), (2, 0));
        drop(reset_tx);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn queued_script_input_is_rejected_after_stream_or_run_invalidation() {
        let frames = Arc::new(FrameHub::new());
        let generation = frames.begin_script();
        let epoch = frames.demand_epoch();
        let (sender, receiver) = mpsc::channel(16);
        let (reset_tx, reset_rx) = mpsc::channel(1);
        let session = mock_input_session(sender, frames.clone());
        let old = session.clone();
        let scope = ScriptInputScope {
            generation,
            video_epoch: Some(epoch),
            cancelled: Arc::new(AtomicBool::new(false)),
        };
        let queued = tokio::spawn(async move {
            scoped_script_input(
                scope,
                old.send_input(vec![(b"obsolete".to_vec(), Duration::ZERO)]),
            )
            .await
        });
        tokio::time::timeout(Duration::from_millis(200), async {
            while receiver.is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(frames.advance_stream_epoch(epoch, false).is_some());
        let (control, mut wire) = tokio::io::duplex(64);
        let writer = tokio::spawn(run_control_writer(
            control,
            receiver,
            reset_rx,
            session.alive.clone(),
            frames.clone(),
        ));
        assert!(queued.await.unwrap().is_err());
        session
            .send_input(vec![(b"ok".to_vec(), Duration::ZERO)])
            .await
            .unwrap();
        let mut received = [0; 2];
        wire.read_exact(&mut received).await.unwrap();
        assert_eq!(&received, b"ok");
        assert_eq!(
            (
                frames.metrics_now().input_batches,
                frames.metrics_now().input_failures
            ),
            (1, 1)
        );
        drop(reset_tx);
        writer.await.unwrap();
    }
}

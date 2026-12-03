//! Per-device session coordinator. Transport, frames, codec and control are
//! separate owners; the session only connects their bounded lifecycles.
use crate::{
    adb::{Adb, AdbTarget},
    protocol::stream::Codec,
    DeviceInfo,
};
use anyhow::{Context, Result};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    process::Child,
    sync::{mpsc, Mutex, RwLock},
};

pub mod encoded;
pub mod frames;
pub(crate) mod input;
pub mod match_overlay;
pub use input::InputNotDispatched;
pub mod options;
mod transport;
mod video_flow;

use frames::FrameHub;
use input::{run_control_writer, InputBatch, VideoResetRequest};
use options::{CaptureSettings, SessionOptions};
use transport::{
    cleanup_process_and_forwards, open_transport, ConnectedTransport, SessionStartupGuard,
};
use video_flow::{run_video_decoder, DecoderPacket, VideoReader};

pub struct ScrcpySession {
    pub serial: String,
    pub device_id: String,
    pub aliases: Vec<String>,
    pub id: uuid::Uuid,
    pub target: AdbTarget,
    pub device_name: String,
    pub codec: Codec,
    pub capture: CaptureSettings,
    pub size: Arc<RwLock<(u32, u32)>>,
    pub frames: Arc<FrameHub>,
    pub encoded: Arc<encoded::EncodedHub>,
    input: Arc<Mutex<Option<mpsc::Sender<InputBatch>>>>,
    server: Arc<Mutex<Option<Child>>>,
    forward_ports: [u16; 2],
    alive: Arc<AtomicBool>,
    cleanup_started: Arc<AtomicBool>,
    // The control socket acknowledges writes, not the physical display state.
    requested_screen_power: AtomicU8,
}
impl ScrcpySession {
    pub async fn connect(serial: String, options: SessionOptions) -> Result<Self> {
        Self::connect_target(
            AdbTarget::serial(serial.clone()),
            serial,
            Vec::new(),
            options,
        )
        .await
    }
    pub async fn connect_device(device: DeviceInfo, options: SessionOptions) -> Result<Self> {
        Self::connect_target(
            AdbTarget::from_device(&device),
            device.key().to_owned(),
            device.aliases,
            options,
        )
        .await
    }
    async fn connect_target(
        target: AdbTarget,
        device_id: String,
        aliases: Vec<String>,
        options: SessionOptions,
    ) -> Result<Self> {
        let adb = Adb::default();
        let mut options = options;
        let (width, height) =
            tokio::time::timeout(Duration::from_secs(3), adb.display_size(&target))
                .await
                .context("display size query timed out")??;
        options.resolve_display_size(width, height)?;
        let deadline = Instant::now() + Duration::from_secs(25);
        let mut last_error = None;
        for attempt in 0..3 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let mut guard = SessionStartupGuard::new(adb.clone(), target.clone());
            let result = tokio::time::timeout(
                remaining,
                Self::connect_inner(&target, &device_id, &aliases, &options, &adb, &mut guard),
            )
            .await;
            match result {
                Ok(Ok(session)) => {
                    guard.commit();
                    return Ok(session);
                }
                result => {
                    guard.rollback().await;
                    last_error = Some(match result {
                        Ok(Err(error)) => error,
                        Err(_) => anyhow::anyhow!("scrcpy session startup timed out"),
                        _ => unreachable!(),
                    });
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(100 * (attempt + 1))).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("scrcpy session startup timed out")))
    }

    async fn connect_inner(
        target: &AdbTarget,
        device_id: &str,
        aliases: &[String],
        options: &SessionOptions,
        adb: &Adb,
        guard: &mut SessionStartupGuard,
    ) -> Result<Self> {
        let serial = target.serial.as_str();
        let ConnectedTransport {
            video,
            control,
            reader,
            codec: actual_codec,
            width,
            height,
            device_name,
            forward_ports,
        } = open_transport(target, options, adb, guard).await?;
        options.validate_capture_geometry(width, height)?;
        let frames = Arc::new(FrameHub::new());
        let encoded = Arc::new(encoded::EncodedHub::new(
            width,
            height,
            frames.demand_notify(),
        ));
        let size = Arc::new(RwLock::new((width, height)));
        let alive = Arc::new(AtomicBool::new(true));
        let cleanup_started = Arc::new(AtomicBool::new(false));
        let (packet_tx, packet_rx) = mpsc::channel::<DecoderPacket>(8);
        let (input_tx, input_rx) = mpsc::channel::<InputBatch>(16);
        let (reset_tx, reset_rx) = mpsc::channel::<VideoResetRequest>(1);
        let decode_frames = frames.clone();
        let decode_size = size.clone();
        let decode_alive = alive.clone();
        std::thread::Builder::new()
            .name(format!("forge-decode-{serial}"))
            .spawn(move || {
                run_video_decoder(
                    packet_rx,
                    actual_codec,
                    decode_frames,
                    decode_size,
                    decode_alive,
                )
            })?;
        let reader_frames = frames.clone();
        let reader_encoded = encoded.clone();
        let reader_size = size.clone();
        let reader_alive = alive.clone();
        tokio::spawn(async move {
            let result = VideoReader {
                frames: reader_frames.clone(),
                encoded: reader_encoded,
                size: reader_size,
                alive: reader_alive.clone(),
                packets: packet_tx,
                resets: reset_tx,
            }
            .run(video, reader, actual_codec)
            .await;
            if reader_alive.swap(false, Ordering::AcqRel) {
                if let Err(error) = result {
                    reader_frames.record_packet_error(error.to_string());
                    tracing::warn!(%error, "video stream ended");
                }
            }
        });
        tokio::spawn(run_control_writer(
            control,
            input_rx,
            reset_rx,
            alive.clone(),
            frames.clone(),
        ));
        let server = guard.take_server().context("session server missing")?;
        let input = Arc::new(Mutex::new(Some(input_tx)));
        let server = Arc::new(Mutex::new(Some(server)));
        let session = Self {
            serial: serial.to_owned(),
            device_id: device_id.to_owned(),
            aliases: aliases.to_vec(),
            target: target.clone(),
            id: uuid::Uuid::new_v4(),
            device_name,
            codec: actual_codec,
            capture: options.capture_settings(),
            size,
            frames,
            encoded,
            input,
            server,
            forward_ports,
            alive,
            cleanup_started,
            requested_screen_power: AtomicU8::new(0),
        };
        Ok(session)
    }

    /// The last display-power command sent in this session, if any.
    pub fn requested_screen_power(&self) -> Option<bool> {
        match self.requested_screen_power.load(Ordering::Relaxed) {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
    pub async fn shutdown(&self) -> Result<()> {
        self.alive.store(false, Ordering::Relaxed);
        self.input.lock().await.take();
        self.frames.detach_script_now();
        if self.cleanup_started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let child = self.server.lock().await.take();
        cleanup_process_and_forwards(self.target.clone(), self.forward_ports, child).await;
        Ok(())
    }
}

impl Drop for ScrcpySession {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Relaxed);
        if self.cleanup_started.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Ok(mut input) = self.input.try_lock() {
            input.take();
        }
        let child = self
            .server
            .try_lock()
            .ok()
            .and_then(|mut guard| guard.take());
        let target = self.target.clone();
        let ports = self.forward_ports;
        let cleanup = async move { cleanup_process_and_forwards(target, ports, child).await };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(cleanup);
        } else {
            std::thread::Builder::new()
                .name("forge-session-cleanup".into())
                .spawn(move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        tracing::error!("could not create cleanup runtime for dropped session");
                        return;
                    };
                    runtime.block_on(cleanup);
                })
                .ok();
        }
    }
}

//! ADB forwards, scrcpy server startup/handshake, and resource rollback.
use super::{
    options::{SessionOptions, H264_IFRAME_INTERVAL_SECONDS, SCRCPY_SERVER_VERSION},
    video_flow::validate_video_dimensions,
};
use crate::{
    adb::{Adb, AdbTarget},
    protocol::stream::{Codec, PacketReader, StreamPacket},
};
use anyhow::{bail, Context, Result};
use rand::Rng;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    net::TcpStream,
    process::{Child, Command},
};

const REMOTE_SERVER: &str = "/data/local/tmp/scrcpy-server-v5.0.1.jar";

pub(super) struct ConnectedTransport {
    pub(super) video: TcpStream,
    pub(super) control: TcpStream,
    pub(super) reader: PacketReader,
    pub(super) codec: Codec,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) device_name: String,
    pub(super) forward_ports: [u16; 2],
}

pub(super) async fn open_transport(
    target: &AdbTarget,
    options: &SessionOptions,
    adb: &Adb,
    guard: &mut SessionStartupGuard,
) -> Result<ConnectedTransport> {
    let serial = target.serial.as_str();
    options.validate()?;
    if !options.server_jar.exists() {
        bail!(
            "scrcpy-server v{SCRCPY_SERVER_VERSION} not found at {}",
            options.server_jar.display()
        )
    }
    let pushed = ensure_server_jar(adb, target, &options.server_jar).await?;
    let scid: u32 = rand::rng().random_range(1..=0x7fff_ffff);
    let scid_hex = format!("{scid:08x}");
    let [video_port, control_port] = free_port_pair()?;
    let socket = format!("localabstract:scrcpy_{scid_hex}");
    for port in [video_port, control_port] {
        let local = format!("tcp:{port}");
        adb.output_for(target, &["forward", &local, &socket])
            .await?;
        guard.track_port(port);
    }
    let args = server_arguments(target, &scid_hex, options, pushed);
    let mut server =
        Command::new(std::env::var("SCRCPYFORGE_ADB").unwrap_or_else(|_| "adb".into()))
            .args(args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
    if let Some(stderr) = server.stderr.take() {
        spawn_server_stderr_collector(serial.to_owned(), stderr);
    }
    guard.server = Some(server);
    let mut video = connect_video(video_port)
        .await
        .context("video dummy byte")?;
    let control = connect_retry(control_port)
        .await
        .context("control socket")?;
    let mut name = [0u8; 64];
    video.read_exact(&mut name).await.context("device name")?;
    let device_name = String::from_utf8_lossy(&name).trim_end_matches('\0').into();
    let mut codec_id = [0u8; 4];
    video
        .read_exact(&mut codec_id)
        .await
        .context("video codec id")?;
    let actual_codec = Codec::from_id(u32::from_be_bytes(codec_id))?;
    let mut reader = PacketReader::default();
    let (width, height) = match reader
        .read(&mut video, actual_codec)
        .await
        .context("initial session header")?
    {
        StreamPacket::Session { width, height, .. } => (width, height),
        _ => bail!("expected initial session packet"),
    };
    validate_video_dimensions(width, height)?;
    Ok(ConnectedTransport {
        video,
        control,
        reader,
        codec: actual_codec,
        width,
        height,
        device_name,
        forward_ports: [video_port, control_port],
    })
}

/// Owns resources acquired during session startup until the session has been
/// fully constructed. Every fallible startup stage can therefore be rolled
/// back without leaking an adb forward or a server process.
pub(super) struct SessionStartupGuard {
    adb: Adb,
    target: AdbTarget,
    ports: Vec<u16>,
    server: Option<Child>,
    committed: bool,
}

impl SessionStartupGuard {
    pub(super) fn new(adb: Adb, target: AdbTarget) -> Self {
        Self {
            adb,
            target,
            ports: Vec::with_capacity(2),
            server: None,
            committed: false,
        }
    }

    fn track_port(&mut self, port: u16) {
        if !self.ports.contains(&port) {
            self.ports.push(port);
        }
    }

    pub(super) async fn rollback(&mut self) {
        if let Some(mut server) = self.server.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), server.kill()).await;
            let _ = tokio::time::timeout(Duration::from_secs(2), server.wait()).await;
        }
        for port in self.ports.drain(..) {
            let port_arg = format!("tcp:{port}");
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                self.adb
                    .output_for(&self.target, &["forward", "--remove", &port_arg]),
            )
            .await;
        }
    }

    pub(super) fn take_server(&mut self) -> Option<Child> {
        self.server.take()
    }

    pub(super) fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for SessionStartupGuard {
    fn drop(&mut self) {
        if self.committed || (self.server.is_none() && self.ports.is_empty()) {
            return;
        }
        let Some(runtime) = tokio::runtime::Handle::try_current().ok() else {
            if let Some(mut server) = self.server.take() {
                let _ = server.start_kill();
            }
            tracing::error!(serial = %self.target.serial, "session startup rollback could not schedule forward cleanup");
            return;
        };
        let adb = self.adb.clone();
        let target = self.target.clone();
        let ports = std::mem::take(&mut self.ports);
        let mut server = self.server.take();
        runtime.spawn(async move {
            if let Some(mut child) = server.take() {
                let _ = tokio::time::timeout(Duration::from_secs(2), child.kill()).await;
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            }
            for port in ports {
                let port_arg = format!("tcp:{port}");
                let _ = tokio::time::timeout(
                    Duration::from_secs(3),
                    adb.output_for(&target, &["forward", "--remove", &port_arg]),
                )
                .await;
            }
            tracing::debug!(serial = %target.serial, "cancelled session startup rolled back");
        });
    }
}

pub(super) async fn cleanup_process_and_forwards(
    target: AdbTarget,
    ports: [u16; 2],
    mut server: Option<Child>,
) {
    if let Some(mut child) = server.take() {
        let _ = tokio::time::timeout(Duration::from_secs(2), child.kill()).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
    }
    let adb = Adb::default();
    for port in ports {
        let port_arg = format!("tcp:{port}");
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            adb.output_for(&target, &["forward", "--remove", &port_arg]),
        )
        .await;
    }
}

fn spawn_server_stderr_collector(serial: String, mut stderr: tokio::process::ChildStderr) {
    const MAX_SERVER_STDERR: usize = 64 * 1024;
    tokio::spawn(async move {
        let mut ring = VecDeque::with_capacity(MAX_SERVER_STDERR);
        let mut buffer = [0u8; 4096];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) => break,
                Ok(count) => {
                    if count >= MAX_SERVER_STDERR {
                        ring.clear();
                        ring.extend(buffer[count - MAX_SERVER_STDERR..count].iter().copied());
                    } else {
                        ring.extend(buffer[..count].iter().copied());
                        while ring.len() > MAX_SERVER_STDERR {
                            ring.pop_front();
                        }
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, %serial, "scrcpy server stderr reader stopped");
                    break;
                }
            }
        }
        if !ring.is_empty() {
            let diagnostic = String::from_utf8_lossy(ring.make_contiguous())
                .trim()
                .to_owned();
            if !diagnostic.is_empty() {
                tracing::debug!(serial = %serial, stderr = %diagnostic, "scrcpy server stderr");
            }
        }
    });
}

fn free_port_pair() -> Result<[u16; 2]> {
    // Bind both sockets before releasing either one. This guarantees distinct
    // reservations within this process and narrows the window before adb
    // claims the ports; connect() retries the complete transaction if another
    // process wins the remaining OS-level race.
    let first = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let first_port = first.local_addr()?.port();
    let second = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let second_port = second.local_addr()?.port();
    if first_port == second_port {
        bail!("OS returned duplicate local ports")
    }
    Ok([first_port, second_port])
}
async fn connect_retry(port: u16) -> Result<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(s) => {
                s.set_nodelay(true)?;
                return Ok(s);
            }
            Err(_e) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => return Err(e.into()),
        }
    }
}
async fn connect_video(port: u16) -> Result<TcpStream> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match TcpStream::connect(("127.0.0.1", port)).await {
            Ok(mut s) => {
                s.set_nodelay(true)?;
                let mut dummy = [0u8; 1];
                match tokio::time::timeout(Duration::from_millis(750), s.read_exact(&mut dummy))
                    .await
                {
                    Ok(Ok(_)) => return Ok(s),
                    _ if Instant::now() < deadline => {
                        tokio::time::sleep(Duration::from_millis(100)).await
                    }
                    _ => bail!("server closed before dummy byte"),
                }
            }
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await
            }
            Err(e) => return Err(e.into()),
        }
    }
}

async fn ensure_server_jar(adb: &Adb, target: &AdbTarget, path: &std::path::Path) -> Result<bool> {
    use sha2::{Digest, Sha256};
    let local = path.to_owned();
    let expected = tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(local)?;
        Ok::<_, std::io::Error>(format!("{:x}", Sha256::digest(bytes)))
    })
    .await??;
    let remote = adb
        .output_for(target, &["shell", "sha256sum", REMOTE_SERVER])
        .await;
    if remote
        .as_ref()
        .is_ok_and(|bytes| remote_server_matches(bytes, &expected))
    {
        return Ok(false);
    }
    let jar = path.to_string_lossy().into_owned();
    adb.output_for(target, &["push", &jar, REMOTE_SERVER])
        .await?;
    let remote = adb
        .output_for(target, &["shell", "sha256sum", REMOTE_SERVER])
        .await?;
    anyhow::ensure!(
        remote_server_matches(&remote, &expected),
        "uploaded scrcpy server checksum mismatch"
    );
    Ok(true)
}

fn remote_server_matches(output: &[u8], expected: &str) -> bool {
    std::str::from_utf8(output)
        .ok()
        .and_then(|s| s.split_whitespace().next())
        .is_some_and(|hash| hash.len() == 64 && hash.eq_ignore_ascii_case(expected))
}

fn server_arguments(
    target: &AdbTarget,
    scid_hex: &str,
    options: &SessionOptions,
    power_on: bool,
) -> Vec<String> {
    let codec_name = match options.codec {
        Codec::H264 => "h264",
        Codec::H265 => "h265",
        Codec::Av1 => "av1",
    };
    let mut args = target
        .selector()
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();
    args.extend([
        "shell".into(),
        format!("CLASSPATH={REMOTE_SERVER}"),
        "app_process".into(),
        "/".into(),
        "com.genymobile.scrcpy.Server".into(),
        SCRCPY_SERVER_VERSION.into(),
        format!("scid={scid_hex}"),
        "video=true".into(),
        "audio=false".into(),
        "control=true".into(),
        // Only a fresh server upload may wake the phone; reconnects stay passive.
        format!("power_on={power_on}"),
        "tunnel_forward=true".into(),
        "send_frame_meta=true".into(),
        "send_dummy_byte=true".into(),
        "cleanup=false".into(),
        format!("max_size={}", options.max_size),
        "downsize_on_error=false".into(),
        format!("video_codec={codec_name}"),
        format!("video_bit_rate={}", options.bit_rate),
        format!("max_fps={}", options.max_fps),
        format!("stay_awake={}", options.stay_awake),
    ]);
    if options.codec == Codec::H264 {
        // Reuse the upstream scrcpy MediaFormat option; no additional encoder
        // or custom refresh protocol. Geometry, frame rate and bitrate stay
        // under the existing capture settings.
        args.push(format!(
            "video_codec_options=i-frame-interval={H264_IFRAME_INTERVAL_SECONDS}"
        ));
    }
    if let Some(encoder) = options.encoder.as_deref() {
        args.push(format!("video_encoder={encoder}"));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn h264_uses_the_native_keyframe_interval() {
        let mut options = SessionOptions::default();
        let target = AdbTarget::serial("phone");
        let args = server_arguments(&target, "00000001", &options, false);
        assert!(args
            .iter()
            .any(|arg| arg == "video_codec_options=i-frame-interval=2"));
        options.codec = Codec::H265;
        let args = server_arguments(&target, "00000001", &options, false);
        assert!(!args
            .iter()
            .any(|arg| arg.starts_with("video_codec_options=")));
    }
    #[test]
    fn recovering_a_session_does_not_power_on_the_screen() {
        let args = server_arguments(
            &AdbTarget::serial("phone"),
            "00000001",
            &SessionOptions::default(),
            false,
        );
        assert!(args.iter().any(|arg| arg == "power_on=false"));
        assert!(args.iter().any(|arg| arg == "stay_awake=false"));
        assert!(!args.iter().any(|arg| arg == "power_on=true"));
    }

    #[test]
    fn first_server_upload_may_power_on_the_screen() {
        let args = server_arguments(
            &AdbTarget::serial("phone"),
            "00000001",
            &SessionOptions::default(),
            true,
        );
        assert!(args.iter().any(|arg| arg == "power_on=true"));
        assert!(args.iter().any(|arg| arg == "stay_awake=false"));
    }

    #[test]
    fn an_identical_remote_server_is_reused() {
        let expected = "a".repeat(64);
        assert!(remote_server_matches(
            format!("{expected}  /data/local/tmp/server.jar\n").as_bytes(),
            &expected
        ));
        assert!(!remote_server_matches(
            format!("{}  /data/local/tmp/server.jar", "b".repeat(64)).as_bytes(),
            &expected
        ));
        assert!(!remote_server_matches(b"", &expected));
    }
}

use std::path::Path;
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};

use crate::{DeviceInfo, DeviceState, InputAction, PairingService};
use sha2::{Digest, Sha256};

const CONNECT_SERVICE: &str = "_adb-tls-connect._tcp";
const PAIRING_SERVICE: &str = "_adb-tls-pairing._tcp";
const MAX_ADB_OUTPUT_BYTES: usize = 32 * 1024 * 1024;
const MAX_ADB_ERROR_BYTES: usize = 8 * 1024;
const MAX_DEVICES: usize = 1024;
const MAX_MDNS_SERVICES: usize = 128;

#[derive(Debug, Clone)]
pub struct Adb {
    program: String,
}

/// An ADB target is a transport, not a physical identity. Prefer the exact
/// transport ID for operations and cleanup; names can be ambiguous or reused.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AdbTarget {
    pub serial: String,
    pub transport_id: Option<String>,
}
impl AdbTarget {
    pub fn serial(serial: impl Into<String>) -> Self {
        Self {
            serial: serial.into(),
            transport_id: None,
        }
    }
    pub fn from_device(device: &DeviceInfo) -> Self {
        Self {
            serial: device.serial.clone(),
            transport_id: device.transport_id.clone(),
        }
    }
    pub fn selector(&self) -> [&str; 2] {
        match self
            .transport_id
            .as_deref()
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        {
            Some(id) => ["-t", id],
            None => ["-s", &self.serial],
        }
    }
}

impl Default for Adb {
    fn default() -> Self {
        Self {
            program: std::env::var("SCRCPYFORGE_ADB").unwrap_or_else(|_| "adb".into()),
        }
    }
}

impl Adb {
    #[cfg(test)]
    pub(crate) fn test_program(program: String) -> Self {
        Self { program }
    }

    pub async fn output(&self, args: &[&str]) -> Result<Vec<u8>> {
        let mut command = Command::new(&self.program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let timeout = std::env::var("SCRCPYFORGE_ADB_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_millis)
            .unwrap_or_else(|| Duration::from_secs(15));
        let child = spawn_adb(&mut command)
            .await
            .with_context(|| format!("failed to execute {}", self.program))?;
        let output = tokio::time::timeout(timeout, wait_child_output_limited(child))
            .await
            .with_context(|| {
                format!(
                    "{} timed out after {} ms",
                    self.program,
                    timeout.as_millis()
                )
            })??;
        let (status, stdout, stderr) = output;
        if !status.success() {
            bail!("adb failed: {}", bounded_diagnostic(&stderr));
        }
        Ok(stdout)
    }

    pub async fn output_for(&self, target: &AdbTarget, args: &[&str]) -> Result<Vec<u8>> {
        let mut all = target.selector().to_vec();
        all.extend_from_slice(args);
        self.output(&all).await
    }

    pub async fn display_size(&self, target: &AdbTarget) -> Result<(u32, u32)> {
        let output = self.output_for(target, &["shell", "wm", "size"]).await?;
        parse_display_size(&output).context("could not determine Android display size")
    }

    /// ADB is also implemented by non-Android hardware (e.g. USB modems).
    /// Require a real Android display before admitting a transport to SF.
    pub(crate) async fn display_support(&self, target: &AdbTarget) -> DisplaySupport {
        match tokio::time::timeout(
            Duration::from_secs(3),
            self.output_for(target, &["shell", "wm", "size"]),
        )
        .await
        {
            Ok(Ok(output)) if parse_display_size(&output).is_some() => DisplaySupport::Confirmed,
            Ok(Ok(_)) => {
                // An Android device may be booting and not have WindowManager
                // yet. Check the SDK only on this uncommon path, rather than
                // misclassifying it as unsupported for the negative-cache TTL.
                match tokio::time::timeout(
                    Duration::from_secs(2),
                    self.output_for(target, &["shell", "getprop", "ro.build.version.sdk"]),
                )
                .await
                {
                    Ok(Ok(bytes))
                        if String::from_utf8_lossy(&bytes)
                            .trim()
                            .parse::<u32>()
                            .is_ok_and(|sdk| sdk > 0) =>
                    {
                        DisplaySupport::Checking
                    }
                    Ok(Ok(_)) => DisplaySupport::Unsupported,
                    _ => DisplaySupport::Checking,
                }
            }
            _ => DisplaySupport::Checking,
        }
    }

    /// Probe only already-authorized transports. Missing/placeholder serials
    /// are not evidence for merging devices; do not group by product/model.
    pub async fn physical_identity(&self, device: &DeviceInfo) -> Option<String> {
        let target = AdbTarget::from_device(device);
        let probe = async {
            for property in ["ro.serialno", "ro.boot.serialno"] {
                if let Ok(bytes) = self
                    .output_for(&target, &["shell", "getprop", property])
                    .await
                {
                    if let Some(id) = hardware_identity(&bytes, device) {
                        return Some(id);
                    }
                }
            }
            None
        };
        tokio::time::timeout(Duration::from_secs(3), probe)
            .await
            .ok()
            .flatten()
    }

    pub async fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let bytes = self.output(&["devices", "-l"]).await?;
        Ok(String::from_utf8_lossy(&bytes)
            .lines()
            .skip(1)
            .take(MAX_DEVICES)
            .filter_map(parse_device)
            .collect())
    }

    pub async fn connect(&self, endpoint: &str) -> Result<()> {
        validate_endpoint(endpoint)?;
        // adb server keeps retrying a silent/stale endpoint even after the
        // short-lived `adb connect` client is killed. Probe TCP first so an
        // old wireless-debugging mDNS record cannot accumulate SYN attempts.
        let stream = tokio::time::timeout(
            Duration::from_millis(1200),
            tokio::net::TcpStream::connect(endpoint),
        )
        .await
        .with_context(|| format!("wireless ADB endpoint did not respond: {endpoint}"))?
        .with_context(|| format!("wireless ADB endpoint is unavailable: {endpoint}"))?;
        drop(stream);
        let output =
            tokio::time::timeout(Duration::from_secs(3), self.output(&["connect", endpoint]))
                .await
                .with_context(|| format!("adb connect timed out: {endpoint}"))??;
        let response = String::from_utf8_lossy(&output).to_ascii_lowercase();
        if !response.lines().any(|line| {
            line.starts_with("connected to ") || line.starts_with("already connected to ")
        }) {
            bail!("adb did not confirm a connection to {endpoint}");
        }
        Ok(())
    }

    pub async fn pair(&self, endpoint: &str, code: &str) -> Result<Option<String>> {
        validate_endpoint(endpoint)?;
        if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            bail!("pairing code must contain exactly six digits");
        }

        let mut command = Command::new(&self.program);
        command
            .args(["pair", endpoint])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = spawn_adb(&mut command)
            .await
            .with_context(|| format!("failed to execute {}", self.program))?;
        let mut stdin = child
            .stdin
            .take()
            .context("failed to open adb pair input")?;
        stdin
            .write_all(format!("{code}\n").as_bytes())
            .await
            .context("failed to send pairing code to adb")?;
        drop(stdin);

        let output =
            tokio::time::timeout(Duration::from_secs(15), wait_child_output_limited(child))
                .await
                .context("adb pair timed out")??;
        let (status, stdout_bytes, stderr_bytes) = output;
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        let stdout = String::from_utf8_lossy(&stdout_bytes);
        if !status.success()
            || stdout.to_ascii_lowercase().contains("failed")
            || stderr.to_ascii_lowercase().contains("failed")
            || !stdout.to_ascii_lowercase().contains("successfully paired")
        {
            let message = if stderr.trim().is_empty() {
                bounded_diagnostic(&stdout_bytes)
            } else {
                bounded_diagnostic(&stderr_bytes)
            };
            bail!("adb pair failed: {}", message.replace(code, "******"));
        }
        // Preserve the pairing GUID, when adb provides it, to match the
        // exact TLS service rather than another device at the same host.
        let guid = stdout
            .split_once("[guid=")
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(guid, _)| guid.trim().to_owned())
            .filter(|guid| !guid.is_empty());
        Ok(guid)
    }

    pub async fn mdns_connect_services(&self) -> Result<Vec<PairingService>> {
        if let Ok(bytes) = self.output(&["mdns", "services"]).await {
            let services = parse_mdns_services(&bytes, CONNECT_SERVICE);
            if !services.is_empty() {
                return Ok(services);
            }
        }
        tokio::task::spawn_blocking(|| discover_adb_mdns(CONNECT_SERVICE)).await?
    }

    pub async fn pairing_services(&self) -> Result<Vec<PairingService>> {
        if let Ok(bytes) = self.output(&["mdns", "services"]).await {
            let services = parse_mdns_services(&bytes, PAIRING_SERVICE);
            if !services.is_empty() {
                return Ok(services);
            }
        }
        tokio::task::spawn_blocking(|| discover_adb_mdns(PAIRING_SERVICE)).await?
    }

    pub async fn screenshot(&self, serial: &str) -> Result<Vec<u8>> {
        self.screenshot_target(&AdbTarget::serial(serial)).await
    }

    pub async fn screenshot_target(&self, target: &AdbTarget) -> Result<Vec<u8>> {
        let output = self
            .output_for(target, &["exec-out", "screencap", "-p"])
            .await?;
        if output.len() > 16 * 1024 * 1024 {
            bail!("ADB screenshot exceeds 16 MiB")
        }
        Ok(output)
    }

    pub async fn screenshot_to(&self, serial: &str, path: &Path) -> Result<()> {
        tokio::fs::write(path, self.screenshot(serial).await?).await?;
        Ok(())
    }

    pub async fn input(&self, serial: &str, action: &InputAction) -> Result<()> {
        self.input_target(&AdbTarget::serial(serial), action).await
    }

    pub async fn input_target(&self, target: &AdbTarget, action: &InputAction) -> Result<()> {
        action.validate().map_err(anyhow::Error::msg)?;
        let mut owned = vec!["shell".into(), "input".into()];
        match action {
            InputAction::Tap { x, y } => owned.extend(["tap".into(), x.to_string(), y.to_string()]),
            InputAction::Swipe {
                x1,
                y1,
                x2,
                y2,
                duration_ms,
            } => owned.extend([
                "swipe".into(),
                x1.to_string(),
                y1.to_string(),
                x2.to_string(),
                y2.to_string(),
                duration_ms.to_string(),
            ]),
            InputAction::Text { value } => owned.extend(["text".into(), value.replace(' ', "%s")]),
            InputAction::Key { code } => owned.extend(["keyevent".into(), code.to_string()]),
        }
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        self.output_for(target, &refs).await.map(|_| ())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplaySupport {
    Confirmed,
    Unsupported,
    Checking,
}

fn parse_display_size(output: &[u8]) -> Option<(u32, u32)> {
    let mut physical = None;
    let mut overridden = None;
    for line in String::from_utf8_lossy(output).lines() {
        let Some((label, size)) = line.trim().split_once(':') else {
            continue;
        };
        let Some((width, height)) = size.trim().split_once('x') else {
            continue;
        };
        let (Ok(width), Ok(height)) = (width.trim().parse::<u32>(), height.trim().parse::<u32>())
        else {
            continue;
        };
        if width == 0 || height == 0 {
            continue;
        }
        match label.trim() {
            "Physical size" => physical = Some((width, height)),
            "Override size" => overridden = Some((width, height)),
            _ => {}
        }
    }
    overridden.or(physical)
}

// A concurrent updater (or a just-created test fixture inherited across
// fork) can briefly hold the executable open for writing. Retry only a
// failed exec, never a command that has actually started.
async fn spawn_adb(command: &mut Command) -> std::io::Result<Child> {
    for _ in 0..3 {
        match command.spawn() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            result => return result,
        }
    }
    command.spawn()
}

async fn wait_child_output_limited(
    mut child: Child,
) -> Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>)> {
    let stdout = child.stdout.take().context("failed to open adb stdout")?;
    let stderr = child.stderr.take().context("failed to open adb stderr")?;
    let budget = Arc::new(AtomicUsize::new(0));
    let mut stdout_reader = Box::pin(read_output_limited(stdout, budget.clone()));
    let mut stderr_reader = Box::pin(read_output_limited(stderr, budget));
    let mut wait = Box::pin(child.wait());
    let mut stdout_done = false;
    let mut stderr_done = false;
    let mut status = None;
    let mut stdout_result = None;
    let mut stderr_result = None;
    while status.is_none() || !stdout_done || !stderr_done {
        tokio::select! {
            result = &mut stdout_reader, if !stdout_done => {
                stdout_done = true;
                stdout_result = Some(result);
                if stdout_result.as_ref().is_some_and(|result| result.is_err()) {
                    break;
                }
            }
            result = &mut stderr_reader, if !stderr_done => {
                stderr_done = true;
                stderr_result = Some(result);
                if stderr_result.as_ref().is_some_and(|result| result.is_err()) {
                    break;
                }
            }
            result = &mut wait, if status.is_none() => {
                status = Some(result.context("failed to wait for adb")?);
            }
        }
    }
    if stdout_result.as_ref().is_some_and(|result| result.is_err())
        || stderr_result.as_ref().is_some_and(|result| result.is_err())
    {
        drop(stdout_reader);
        drop(stderr_reader);
        drop(wait);
        let _ = child.kill().await;
        let _ = child.wait().await;
        return Err(match stdout_result {
            Some(Err(error)) => error,
            _ => match stderr_result {
                Some(Err(error)) => error,
                _ => anyhow::anyhow!("failed to read adb output"),
            },
        });
    }
    let stdout = stdout_result.context("adb stdout reader did not finish")??;
    let stderr = stderr_result.context("adb stderr reader did not finish")??;
    Ok((
        status.context("adb exited without a status")?,
        stdout,
        stderr,
    ))
}

async fn read_output_limited<R: AsyncRead + Unpin>(
    mut reader: R,
    budget: Arc<AtomicUsize>,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        let mut used = budget.load(Ordering::Acquire);
        loop {
            let next = used
                .checked_add(count)
                .context("adb output size overflow")?;
            if next > MAX_ADB_OUTPUT_BYTES {
                bail!(
                    "adb output exceeds {} MiB",
                    MAX_ADB_OUTPUT_BYTES / (1024 * 1024)
                );
            }
            match budget.compare_exchange_weak(used, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(current) => used = current,
            }
        }
        output.extend_from_slice(&buffer[..count]);
    }
    Ok(output)
}

fn bounded_diagnostic(bytes: &[u8]) -> String {
    let truncated = bytes.len() > MAX_ADB_ERROR_BYTES;
    let mut message = String::from_utf8_lossy(&bytes[..bytes.len().min(MAX_ADB_ERROR_BYTES)])
        .trim()
        .to_owned();
    if truncated {
        message.push('…');
    }
    message
}

/// Validate a host:port endpoint before any network or ADB subprocess work.
/// The daemon uses this as its request-level validation so malformed input is
/// reported as a client error instead of an opaque subprocess failure.
pub fn validate_endpoint(endpoint: &str) -> Result<()> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty()
        || endpoint.len() > 255
        || endpoint
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || endpoint.contains('/')
    {
        bail!("invalid network endpoint")
    }
    if let Ok(address) = endpoint.parse::<std::net::SocketAddr>() {
        if address.port() != 0 {
            return Ok(());
        }
    }
    let (host, port) = if let Some(rest) = endpoint.strip_prefix('[') {
        let (host, port) = rest
            .split_once(']')
            .and_then(|(host, suffix)| suffix.strip_prefix(':').map(|port| (host, port)))
            .context("invalid bracketed endpoint")?;
        (host, port)
    } else {
        endpoint
            .rsplit_once(':')
            .context("endpoint must include a port")?
    };
    let ipv6_host = host
        .split_once('%')
        .map(|(address, _)| address)
        .unwrap_or(host)
        .parse::<std::net::Ipv6Addr>()
        .is_ok();
    if host.is_empty()
        || !port.parse::<u16>().ok().is_some_and(|value| value != 0)
        || (host.contains(':') && !ipv6_host)
        || host
            .bytes()
            .any(|byte| !(byte.is_ascii_alphanumeric() || b".-_:%".contains(&byte)))
    {
        bail!("invalid network endpoint")
    }
    Ok(())
}

fn discover_adb_mdns(service_type: &str) -> Result<Vec<PairingService>> {
    use mdns_sd::{ServiceDaemon, ServiceEvent};
    let daemon = ServiceDaemon::new()?;
    let service_fullname = format!("{service_type}.local.");
    let receiver = daemon.browse(&service_fullname)?;
    let timeout_ms = std::env::var("SCRCPYFORGE_MDNS_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(2_000)
        .clamp(500, 4_000);
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
    let mut services = Vec::new();
    while std::time::Instant::now() < deadline {
        match receiver.recv_timeout(std::time::Duration::from_millis(200)) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                if let Some(address) = info
                    .get_addresses()
                    .iter()
                    .find(|a| a.is_ipv4())
                    .or_else(|| info.get_addresses().iter().next())
                {
                    let endpoint = if address.is_ipv6() {
                        format!("[{address}]:{}", info.get_port())
                    } else {
                        format!("{address}:{}", info.get_port())
                    };
                    if !services
                        .iter()
                        .any(|item: &PairingService| item.endpoint == endpoint)
                    {
                        let name = info
                            .get_fullname()
                            .strip_suffix(&format!(".{service_fullname}"))
                            .unwrap_or(info.get_fullname())
                            .to_owned();
                        services.push(PairingService { name, endpoint })
                    }
                    if services.len() >= MAX_MDNS_SERVICES {
                        break;
                    }
                }
            }
            Ok(_) => {}
            Err(flume::RecvTimeoutError::Timeout) => {}
            Err(flume::RecvTimeoutError::Disconnected) => break,
        }
    }
    let _ = daemon.stop_browse(&service_fullname);
    let _ = daemon.shutdown();
    Ok(services)
}

pub(crate) fn mdns_instance(serial: &str) -> Option<&str> {
    serial
        .trim_end_matches('.')
        .strip_suffix("._adb-tls-connect._tcp")
}

fn parse_mdns_services(bytes: &[u8], service_type: &str) -> Vec<PairingService> {
    let mut services = Vec::new();
    for line in String::from_utf8_lossy(bytes).lines() {
        // The service instance can contain spaces (e.g. a DNS-SD conflict
        // suffix). Look for the service type and preserve the whole name.
        let Some((name, rest)) = line.split_once(service_type) else {
            continue;
        };
        let Some(endpoint) = rest.trim_start_matches('.').split_whitespace().next() else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() || validate_endpoint(endpoint).is_err() {
            continue;
        }
        if !services
            .iter()
            .any(|item: &PairingService| item.name == name && item.endpoint == endpoint)
        {
            services.push(PairingService {
                name: name.to_owned(),
                endpoint: endpoint.to_owned(),
            });
            if services.len() >= MAX_MDNS_SERVICES {
                break;
            }
        }
    }
    services
}

fn parse_device(line: &str) -> Option<DeviceInfo> {
    let line = line.trim();
    // Metadata is appended after the state; parse backwards so a space in
    // the transport name (or a multiword no-permissions state) is not lost.
    let metadata_start = line
        .split_whitespace()
        .find(|field| {
            ["usb:", "product:", "model:", "device:", "transport_id:"]
                .iter()
                .any(|prefix| field.starts_with(prefix))
        })
        .and_then(|field| line.find(field))
        .unwrap_or(line.len());
    let prefix = line[..metadata_start].trim_end();
    let (serial, state_text) = if let Some((serial, _)) = prefix.rsplit_once(" no permissions") {
        (serial.trim_end(), "unauthorized")
    } else {
        let (serial, state) = prefix.rsplit_once(char::is_whitespace)?;
        (serial.trim_end(), state)
    };
    if serial.is_empty() {
        return None;
    }
    let state = match state_text {
        "device" => DeviceState::Device,
        "offline" => DeviceState::Offline,
        "unauthorized" | "authorizing" => DeviceState::Unauthorized,
        _ => DeviceState::Unknown,
    };
    let mut product = None;
    let mut model = None;
    let mut transport_id = None;
    for field in line[metadata_start..].split_whitespace() {
        if let Some(value) = field.strip_prefix("product:") {
            product = Some(value.into());
        }
        if let Some(value) = field.strip_prefix("model:") {
            model = Some(value.into());
        }
        if let Some(value) = field.strip_prefix("transport_id:") {
            if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
                transport_id = Some(value.into());
            }
        }
    }
    Some(DeviceInfo {
        serial: serial.to_owned(),
        device_id: String::new(),
        aliases: vec![],
        state,
        product,
        model,
        transport_id,
        wireless: serial.contains(':') || mdns_instance(serial).is_some(),
    })
}

fn hardware_identity(bytes: &[u8], device: &DeviceInfo) -> Option<String> {
    let serial = std::str::from_utf8(bytes).ok()?.trim();
    if serial.len() < 4
        || serial.len() > 128
        || !serial
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        || [
            "unknown",
            "none",
            "null",
            "android",
            "0123456789abcdef",
            "1234567890",
        ]
        .iter()
        .any(|v| serial.eq_ignore_ascii_case(v))
        || serial.bytes().all(|c| c == b'0')
    {
        return None;
    }
    // Model/product guard against accidentally shared hardware serials.
    // Never expose raw hardware identifiers in responses or logs.
    let mut hash = Sha256::new();
    hash.update(b"scrcpyforge-device-v1\0");
    hash.update(serial.as_bytes());
    for value in [device.product.as_deref(), device.model.as_deref()] {
        hash.update(b"\0");
        hash.update(value.unwrap_or("").as_bytes());
    }
    Some(format!("sf-{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_size_prefers_logical_override() {
        assert_eq!(
            parse_display_size(b"Physical size: 1080x2412\nOverride size: 720x1608\n"),
            Some((720, 1608))
        );
        assert_eq!(
            parse_display_size(b"Physical size: 1920x1080\n"),
            Some((1920, 1080))
        );
        assert_eq!(parse_display_size(b"Physical size: 0x1080\n"), None);
    }

    #[test]
    fn parses_long_device_line() {
        let item = parse_device("192.168.1.2:5555 device product:foo model:Pixel_8 transport_id:4")
            .unwrap();
        assert_eq!(item.model.as_deref(), Some("Pixel_8"));
        assert!(item.wireless);
    }

    #[test]
    fn parses_mdns_transport_with_conflict_suffix() {
        let d = parse_device(
            "adb-phone (2)._adb-tls-connect._tcp device product:p model:m transport_id:7",
        )
        .unwrap();
        assert_eq!(d.serial, "adb-phone (2)._adb-tls-connect._tcp");
        assert_eq!(d.state, DeviceState::Device);
        assert_eq!(d.transport_id.as_deref(), Some("7"));
        assert!(d.wireless);
        let services = parse_mdns_services(
            b"adb-phone (2)\t_adb-tls-connect._tcp\t192.0.2.10:5555",
            CONNECT_SERVICE,
        );
        assert_eq!(services[0].name, "adb-phone (2)");
    }
    #[test]
    fn transport_selector_and_identity_are_safe_and_distinct() {
        let d = parse_device("phone device product:p model:m transport_id:5").unwrap();
        let t = AdbTarget::from_device(&d);
        assert_eq!(t.selector(), ["-t", "5"]);
        assert_ne!(
            hardware_identity(b"PHONE-A", &d),
            hardware_identity(b"PHONE-B", &d)
        );
        assert!(hardware_identity(b"unknown", &d).is_none());
    }

    #[test]
    fn parses_pairing_mdns_services_only() {
        let output = b"List of discovered mdns services\n\
adb-pair _adb-tls-pairing._tcp. 192.168.1.2:37123\n\
adb-connect _adb-tls-connect._tcp 192.168.1.2:39555\n";
        assert_eq!(
            parse_mdns_services(output, PAIRING_SERVICE),
            vec![PairingService {
                name: "adb-pair".into(),
                endpoint: "192.168.1.2:37123".into(),
            }]
        );
    }

    #[test]
    fn preserves_distinct_mdns_names_for_same_endpoint() {
        let output = b"one _adb-tls-connect._tcp [fe80::1]:4000\n\
two _adb-tls-connect._tcp [fe80::1]:4000\n";
        assert_eq!(parse_mdns_services(output, CONNECT_SERVICE).len(), 2); // preserve both instance names for matching existing transports
    }

    #[test]
    fn validates_network_endpoints_without_accepting_ambiguous_hosts() {
        for endpoint in [
            "192.168.1.2:5555",
            "[fe80::1]:5555",
            "fe80::1:5555",
            "phone.local:5555",
        ] {
            assert!(validate_endpoint(endpoint).is_ok(), "{endpoint}");
        }
        for endpoint in [
            "",
            "phone.local",
            "phone:bad",
            "a:b:5555",
            "host:0",
            "host/5555",
        ] {
            assert!(validate_endpoint(endpoint).is_err(), "{endpoint}");
        }
    }

    #[tokio::test]
    async fn rejects_invalid_pairing_code_before_starting_adb() {
        let adb = Adb {
            program: "this-adb-must-not-run".into(),
        };
        let error = adb
            .pair("192.168.1.2:37123", "12345")
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("six digits"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sends_pairing_code_only_over_stdin() {
        use std::os::unix::fs::PermissionsExt;

        let script = std::env::temp_dir().join(format!("forge-adb-test-{}", uuid::Uuid::new_v4()));
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             [ \"$#\" -eq 2 ] || exit 10\n\
             [ \"$1\" = pair ] || exit 11\n\
             [ \"$2\" = 192.168.1.2:37123 ] || exit 12\n\
             read -r code\n\
             [ \"$code\" = 123456 ] || exit 13\n\
             echo Successfully paired\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script, permissions).unwrap();

        let adb = Adb {
            program: script.to_string_lossy().into_owned(),
        };
        // Deliberately reproduce a transient ETXTBSY instead of leaving the
        // concurrent fixture creation race to scheduler luck.
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&script)
            .unwrap();
        let release_writer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            drop(writer);
        });
        let result = adb.pair("192.168.1.2:37123", "123456").await;
        release_writer.await.unwrap();
        let _ = std::fs::remove_file(script);
        result.unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn redacts_pairing_code_from_adb_errors() {
        use std::os::unix::fs::PermissionsExt;

        let script = std::env::temp_dir().join(format!("forge-adb-test-{}", uuid::Uuid::new_v4()));
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             read -r code\n\
             echo \"Failed: $code\" >&2\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&script, permissions).unwrap();

        let adb = Adb {
            program: script.to_string_lossy().into_owned(),
        };
        let error = adb
            .pair("192.168.1.2:37123", "123456")
            .await
            .unwrap_err()
            .to_string();
        let _ = std::fs::remove_file(script);
        assert!(!error.contains("123456"));
        assert!(error.contains("******"));
    }
}

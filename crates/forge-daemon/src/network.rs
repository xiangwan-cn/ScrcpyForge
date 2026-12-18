//! Optional trusted-LAN web console, using the configured token. Only the
//! explicitly supported browser operations are exposed; raw script upload,
//! daemon shutdown and other local integration APIs remain unavailable.
use anyhow::{bail, Context, Result};
use axum::http::{uri::Authority, Method};
use serde::Deserialize;
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct NetworkConfig {
    #[serde(default)]
    lan: Option<LanConfig>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LanConfig {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    token: String,
}

pub(crate) struct LanAccess {
    hostname: String,
    token: String,
    attempts: Mutex<AttemptWindow>,
}
struct AttemptWindow {
    started: Instant,
    failures: u8,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AuthDecision {
    Allowed,
    Rejected,
    RateLimited,
}
impl LanAccess {
    fn from_config(config: LanConfig) -> Result<Option<Self>> {
        if !config.enabled {
            return Ok(None);
        }
        if config.hostname.is_empty()
            || config.hostname.len() > 253
            || !config.hostname.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && label.as_bytes()[0].is_ascii_alphanumeric()
                    && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        {
            bail!("LAN hostname must be a DNS name without a port");
        }
        if !(4..=4096).contains(&config.token.len())
            || !config.token.bytes().all(|b| b.is_ascii_graphic())
        {
            bail!("LAN token must contain at least four ASCII graphic bytes");
        }
        Ok(Some(Self {
            hostname: config.hostname,
            token: config.token,
            attempts: Mutex::new(AttemptWindow {
                started: Instant::now(),
                failures: 0,
            }),
        }))
    }
    pub(crate) fn hostname(&self) -> &str {
        &self.hostname
    }
    pub(crate) fn permits_peer(&self, peer: SocketAddr, host: Option<&str>, port: u16) -> bool {
        // Use the TCP peer, never X-Forwarded-For. Do not authorize public
        // internet addresses merely because the listener binds all interfaces.
        private_peer(peer.ip())
            && host
                .and_then(|value| value.parse::<Authority>().ok())
                .is_some_and(|a| {
                    a.host().eq_ignore_ascii_case(&self.hostname)
                        && a.port_u16().unwrap_or(80) == port
                })
    }
    pub(crate) fn authorize(&self, supplied: Option<&str>) -> AuthDecision {
        let Some(supplied) = supplied.filter(|v| !v.is_empty()) else {
            return AuthDecision::Rejected;
        };
        let Ok(mut attempts) = self.attempts.lock() else {
            return AuthDecision::RateLimited;
        };
        if attempts.started.elapsed() >= Duration::from_secs(300) {
            attempts.started = Instant::now();
            attempts.failures = 0;
        }
        // Check the limit before comparison so lockout cannot be used as an
        // unlimited oracle for a four-digit token. Missing-token page loads
        // do not consume attempts.
        if attempts.failures >= 5 {
            return AuthDecision::RateLimited;
        }
        if supplied == self.token {
            return AuthDecision::Allowed;
        }
        attempts.failures += 1;
        AuthDecision::Rejected
    }
}

pub(crate) fn load_lan() -> Result<Option<LanAccess>> {
    let explicit = std::env::var_os("SCRCPYFORGE_NETWORK_CONFIG");
    let path = explicit.as_ref().map(PathBuf::from).or_else(|| {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .map(|root| root.join("scrcpyforge/network.json"))
    });
    let Some(path) = path else {
        return Ok(None);
    };
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && explicit.is_none() => {
            return Ok(None)
        }
        Err(error) => {
            return Err(error).context("could not read ScrcpyForge network configuration")
        }
    };
    if data.len() > 64 * 1024 {
        bail!("network configuration exceeds 64 KiB");
    }
    let config: NetworkConfig = serde_json::from_slice(&data)
        .map_err(|_| anyhow::anyhow!("invalid ScrcpyForge network configuration"))?;
    let Some(lan) = config.lan else {
        return Ok(None);
    };
    #[cfg(unix)]
    if lan.enabled {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&path)?.permissions().mode() & 0o077 != 0 {
            bail!("LAN configuration containing a token must be private (chmod 600)");
        }
    }
    LanAccess::from_config(lan)
}

fn private_peer(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

pub(crate) fn web_route_allowed(method: &Method, path: &str) -> bool {
    let read = matches!(*method, Method::GET | Method::HEAD);
    if read
        && (crate::web::public_asset(path)
            || matches!(
                path,
                "/api/v2/health"
                    | "/api/v2/state"
                    | "/api/v2/capabilities"
                    | "/api/v2/metrics"
                    | "/api/v2/devices/pairing-services"
                    | "/api/v2/scripts"
                    | "/api/v2/scripts/runs"
                    | "/api/v2/web/events"
                    | "/api/v2/web/scripts"
                    | "/api/v2/web/templates"
                    | "/api/v2/web/templates/image"
            ))
    {
        return true;
    }
    if *method == Method::POST
        && matches!(
            path,
            "/api/v2/devices/scan"
                | "/api/v2/devices/connect"
                | "/api/v2/devices/pair"
                | "/api/v2/scripts/run-named"
                | "/api/v2/scripts/run-all"
                | "/api/v2/scripts/stop-all"
                | "/api/v2/web/default-capture-profile"
        )
    {
        return true;
    }
    // Exact segment structure, not prefix matching on arbitrary API routes.
    let parts = path.split('/').collect::<Vec<_>>();
    match parts.as_slice() {
        ["", "api", "v2", "sessions", serial, action] if !serial.is_empty() => {
            (*action == "frame.jpg" && read)
                || (*method == Method::POST
                    && matches!(*action, "start" | "stop" | "capture-profile" | "regions"))
        }
        ["", "api", "v2", "scripts", "devices", serial, "stop"] => {
            !serial.is_empty() && *method == Method::POST
        }
        ["", "api", "v2", "web", "devices", serial, action] => {
            !serial.is_empty()
                && ((matches!(*action, "video.mp4" | "matches" | "roi-state")
                    && *method == Method::GET)
                    || (*action == "roi-state" && *method == Method::DELETE)
                    || (*method == Method::POST
                        && matches!(*action, "control" | "snapshot" | "region" | "test-template")))
        }
        ["", "api", "v2", "web", "scripts", name] => !name.is_empty() && read,
        ["", "api", "v2", "web", "scripts", name, "source"] => !name.is_empty() && read,
        ["", "api", "v2", "web", "snapshots", id] => !id.is_empty() && *method == Method::DELETE,
        ["", "api", "v2", "web", "templates"] => *method == Method::DELETE,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn lan() -> LanAccess {
        LanAccess::from_config(LanConfig {
            enabled: true,
            hostname: "workstation.local".into(),
            token: "1234".into(),
        })
        .unwrap()
        .unwrap()
    }
    #[test]
    fn private_peers_and_configured_authority_only() {
        let lan = lan();
        assert!(lan.permits_peer(
            "192.168.1.50:40000".parse().unwrap(),
            Some("workstation.local:27180"),
            27180
        ));
        for (peer, host) in [
            ("203.0.113.1:40000", "workstation.local:27180"),
            ("192.168.1.50:40000", "unrelated.test:27180"),
            ("192.168.1.50:40000", "workstation.local:81"),
        ] {
            assert!(!lan.permits_peer(peer.parse().unwrap(), Some(host), 27180));
        }
    }
    #[test]
    fn short_token_rate_limit_is_fail_closed() {
        let lan = lan();
        assert_eq!(lan.authorize(None), AuthDecision::Rejected);
        assert_eq!(lan.authorize(Some("1234")), AuthDecision::Allowed);
        for _ in 0..5 {
            assert_eq!(lan.authorize(Some("wrong")), AuthDecision::Rejected);
        }
        assert_eq!(lan.authorize(Some("1234")), AuthDecision::RateLimited);
    }
    #[test]
    fn lan_web_allows_only_supported_console_operations() {
        for path in [
            "/",
            "/web/tokens.css",
            "/web/app.css",
            "/web/app.js",
            "/web/store.js",
            "/web/direct_preview.js",
            "/web/match_overlay.js",
            "/api/v2/web/devices/device/video.mp4",
            "/api/v2/web/devices/device/matches",
            "/api/v2/state",
            "/api/v2/web/events",
            "/api/v2/web/templates",
            "/api/v2/web/templates/image",
            "/api/v2/web/scripts",
            "/api/v2/web/scripts/demo",
            "/api/v2/web/scripts/demo/source",
            "/api/v2/web/devices/device/roi-state",
            "/api/v2/sessions/device/frame.jpg",
        ] {
            assert!(web_route_allowed(&Method::GET, path), "{path}");
        }
        assert!(!web_route_allowed(
            &Method::POST,
            "/api/v2/web/devices/device/matches"
        ));
        for path in [
            "/api/v2/devices/pair",
            "/api/v2/devices/connect",
            "/api/v2/devices/scan",
            "/api/v2/scripts/run-named",
            "/api/v2/scripts/run-all",
            "/api/v2/scripts/stop-all",
            "/api/v2/scripts/devices/device/stop",
            "/api/v2/sessions/device/start",
            "/api/v2/sessions/device/stop",
            "/api/v2/sessions/device/capture-profile",
            "/api/v2/sessions/device/regions",
            "/api/v2/web/devices/device/control",
            "/api/v2/web/devices/device/snapshot",
            "/api/v2/web/devices/device/region",
            "/api/v2/web/devices/device/test-template",
            "/api/v2/web/default-capture-profile",
        ] {
            assert!(web_route_allowed(&Method::POST, path), "{path}");
        }
        for path in [
            "/api/v2/shutdown",
            "/api/v2/scripts/run",
            "/api/v2/devices/device/input",
            "/api/v2/sessions/stop-all",
            "/api/v2/sessions/device/preview-mode",
            "/api/v2/web/devices/device/control/unexpected",
        ] {
            assert!(!web_route_allowed(&Method::POST, path), "{path}");
        }
        assert!(web_route_allowed(&Method::DELETE, "/api/v2/web/templates"));
        assert!(web_route_allowed(
            &Method::DELETE,
            "/api/v2/web/devices/device/roi-state"
        ));
        assert!(!web_route_allowed(
            &Method::PUT,
            "/api/v2/web/scripts/demo/source"
        ));
        assert!(!web_route_allowed(
            &Method::GET,
            "/api/v2/devices/device/screenshot"
        ));
    }
}

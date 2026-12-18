use std::{
    collections::{BTreeMap, HashMap, HashSet},
    hash::{Hash, Hasher},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use axum::{
    body::{to_bytes, Body, Bytes},
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, DefaultBodyLimit, Path, Request, State,
    },
    http::{header, HeaderMap, StatusCode},
    middleware::{from_fn, from_fn_with_state, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use forge_core::{
    lua, DeviceInfo, DeviceManager, ExcludedTransports, InputAction, RunScriptRequest,
};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, Notify, Semaphore};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

mod capture_preferences;
mod device_operations;
mod network;
mod script_capture;
mod web;

const MAX_SCRIPT_BYTES: usize = 512 * 1024;
const MAX_SCRIPT_NAME_BYTES: usize = 128;
const MAX_SCRIPT_COUNT: usize = 1024;
const MAX_REQUEST_BYTES: usize = 512 * 1024;

#[derive(Clone, Copy)]
pub(crate) struct IsLanAccess(pub bool);

#[derive(Clone)]
struct AppState {
    manager: DeviceManager,
    scripts: Arc<Mutex<HashMap<Uuid, ActiveRun>>>,
    script_ops: Arc<device_operations::DeviceOperations>,
    capture_preferences_ops: Arc<Mutex<()>>,
    polling_wake: Arc<Notify>,
    script_catalog: Arc<Mutex<ScriptCatalog>>,
    // A manual stop suppresses the default auto-start policy until the
    // device disappears from a scan. An explicit start clears the entry.
    session_autostart_blocked: Arc<Mutex<HashSet<String>>>,
    shutdown: tokio::sync::broadcast::Sender<()>,
    auth_token: Option<Arc<str>>,
    lan_access: Option<Arc<network::LanAccess>>,
    listen_port: u16,
    web_url: String,
    api_gate: Arc<Semaphore>,
    ws_gate: Arc<Semaphore>,
    web_snapshots: Arc<web::Snapshots>,
    preview_timelines: Arc<web::PreviewTimelines>,
}
#[derive(Default)]
struct ScriptCatalog {
    refreshed: Option<Instant>,
    names: Vec<String>,
}
struct ActiveRun {
    run: lua::LuaRun,
    serial: String,
    device_id: String,
    session_id: Uuid,
    name: Option<String>,
    generation: u64,
    finished_at: Option<Instant>,
}

#[derive(Clone, Serialize)]
struct ScriptRunStatus {
    run_id: Uuid,
    serial: String,
    device_id: String,
    session_id: Uuid,
    name: Option<String>,
    generation: u64,
    running: bool,
    stalled: bool,
    error: Option<String>,
}

#[derive(Serialize)]
struct SessionStateSnapshot {
    serial: String,
    device_id: String,
    session_id: Uuid,
    capture: forge_core::session::options::CaptureSettings,
    activity_state: forge_core::session::frames::SessionActivityState,
    script_active: bool,
    script_generation: u64,
    preview_profile: forge_core::session::options::PreviewProfile,
    preview_mode: forge_core::session::options::PreviewMode,
    frame_width: u32,
    frame_height: u32,
    video_codec: &'static str,
    requested_screen_power: Option<bool>,
}

#[derive(Serialize)]
struct StateSnapshot {
    devices: Vec<DeviceInfo>,
    excluded_transports: ExcludedTransports,
    sessions: Vec<SessionStateSnapshot>,
    runs: Vec<ScriptRunStatus>,
    scripts: Vec<String>,
    script_catalog_available: bool,
    default_capture_profile: forge_core::session::options::CaptureProfile,
    capture_preferences: capture_preferences::Preferences,
}

#[derive(Serialize)]
struct Health {
    status: &'static str,
    version: &'static str,
    web_url: String,
}

#[derive(Deserialize)]
struct ConnectRequest {
    endpoint: String,
}

#[derive(Deserialize)]
struct PairRequest {
    endpoint: String,
    code: String,
}

#[derive(Serialize)]
struct RunResponse {
    run_id: Uuid,
}
#[derive(Deserialize)]
struct StartSessionRequest {
    codec: Option<String>,
    max_size: Option<u32>,
    bit_rate: Option<u32>,
    max_fps: Option<u32>,
    profile: Option<forge_core::session::options::CaptureProfile>,
}
#[derive(Deserialize)]
struct PreviewRequest {
    mode: String,
}
#[derive(Deserialize)]
struct ProfileRequest {
    profile: forge_core::session::options::PreviewProfile,
}
#[derive(Deserialize)]
struct CaptureProfileRequest {
    profile: forge_core::session::options::CaptureProfile,
}
#[derive(Deserialize)]
struct RunNamedRequest {
    serial: String,
    name: String,
}
#[derive(Deserialize)]
struct RunAllRequest {
    name: String,
}
#[derive(Deserialize)]
struct RegionRequest {
    session_id: Uuid,
    frame_width: u32,
    frame_height: u32,
    name: Option<String>,
    path: Option<String>,
    x1: u32,
    y1: u32,
    x2: u32,
    y2: u32,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Reject invalid capture configuration before accepting device work.
    let _ = forge_core::session::options::SessionOptions::from_env()?;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "forge_daemon=info,tower_http=info".into()),
        )
        .init();
    tokio::fs::create_dir_all(scripts_dir()).await?;
    tokio::fs::create_dir_all(templates_dir()).await?;
    let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel(1);
    let addr = std::env::var("SCRCPYFORGE_ADDR").unwrap_or_else(|_| "127.0.0.1:27180".into());
    let socket_addr: std::net::SocketAddr = addr
        .parse()
        .with_context(|| format!("SCRCPYFORGE_ADDR must be a socket address: {addr}"))?;
    let auth_token = std::env::var("SCRCPYFORGE_AUTH_TOKEN")
        .ok()
        .filter(|value| {
            !value.trim().is_empty()
                && value.len() >= 16
                && value.bytes().all(|byte| byte.is_ascii_graphic())
        })
        .map(Arc::<str>::from);
    if std::env::var_os("SCRCPYFORGE_AUTH_TOKEN").is_some() && auth_token.is_none() {
        anyhow::bail!("SCRCPYFORGE_AUTH_TOKEN must be at least 16 ASCII graphic bytes");
    }
    if !socket_addr.ip().is_loopback() && auth_token.is_none() {
        anyhow::bail!("non-loopback listeners require SCRCPYFORGE_AUTH_TOKEN; prefer a loopback listener behind an authenticated TLS proxy");
    }
    let lan_access = match network::load_lan() {
        Ok(Some(access)) if socket_addr.ip().is_loopback() => Some(Arc::new(access)),
        Ok(Some(_)) => {
            tracing::warn!("LAN web mode requires a loopback SCRCPYFORGE_ADDR; LAN web disabled");
            None
        }
        Ok(None) => None,
        Err(error) => {
            tracing::warn!(%error, "invalid LAN web configuration; keeping local listener");
            None
        }
    };
    // The configured LAN hostname can follow DHCP. The peer/authority and
    // route guards below restrict non-loopback traffic, not a hardcoded IP.
    let bind_addr = match (&lan_access, socket_addr.ip()) {
        (Some(_), IpAddr::V4(_)) => SocketAddr::from(([0, 0, 0, 0], socket_addr.port())),
        (Some(_), IpAddr::V6(_)) => SocketAddr::from(([0u16; 8], socket_addr.port())),
        _ => socket_addr,
    };
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let port = listener.local_addr()?.port();
    if let Some(access) = &lan_access {
        tracing::info!(
            hostname = access.hostname(),
            port = bind_addr.port(),
            "LAN web console enabled"
        );
    }
    let web_url = if let Some(access) = &lan_access {
        format!("http://{}:{port}/", access.hostname())
    } else {
        let ip = if socket_addr.ip().is_unspecified() {
            match socket_addr.ip() {
                IpAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            }
        } else {
            socket_addr.ip()
        };
        format!("http://{}/", SocketAddr::new(ip, port))
    };
    let manager = DeviceManager::new();
    manager.set_capture_preferences(capture_preferences::load(&capture_preferences_path())?);
    if let Some(profile) = capture_preferences::load_default(&default_capture_profile_path())? {
        manager.set_default_capture_profile(profile);
    }
    let app_state = AppState {
        manager,
        scripts: Default::default(),
        script_ops: Default::default(),
        capture_preferences_ops: Default::default(),
        polling_wake: Default::default(),
        script_catalog: Default::default(),
        session_autostart_blocked: Default::default(),
        shutdown,
        auth_token,
        lan_access,
        listen_port: port,
        web_url,
        api_gate: Arc::new(Semaphore::new(128)),
        ws_gate: Arc::new(Semaphore::new(64)),
        web_snapshots: Default::default(),
        preview_timelines: Default::default(),
    };
    spawn_polling(
        app_state.manager.clone(),
        app_state.session_autostart_blocked.clone(),
        app_state.polling_wake.clone(),
        app_state.shutdown.subscribe(),
    );
    spawn_script_reaper(app_state.clone());
    let app = Router::new()
        .merge(web::routes())
        .route("/api/v2/health", get(health))
        .route("/api/v2/capabilities", get(capabilities))
        .route("/api/v2/shutdown", post(request_shutdown))
        .route("/api/v2/devices", get(devices))
        .route("/api/v2/state", get(state))
        .route("/api/v2/metrics", get(metrics))
        .route("/api/v2/devices/scan", post(scan))
        .route("/api/v2/devices/connect", post(connect))
        .route("/api/v2/devices/pairing-services", get(pairing_services))
        .route("/api/v2/devices/pair", post(pair))
        .route("/api/v2/devices/{serial}/screenshot", get(screenshot))
        .route("/api/v2/devices/{serial}/input", post(input))
        .route("/api/v2/sessions/{serial}/start", post(start_session))
        .route(
            "/api/v2/sessions/{serial}/capture-profile",
            post(set_capture_profile),
        )
        .route("/api/v2/sessions/{serial}/stop", post(stop_session))
        .route("/api/v2/sessions/start-all", post(start_all_sessions))
        .route("/api/v2/sessions/stop-all", post(stop_all_sessions))
        .route("/api/v2/sessions", get(list_sessions))
        .route("/api/v2/sessions/{serial}/preview-mode", post(preview_mode))
        .route(
            "/api/v2/sessions/{serial}/preview-profile",
            post(set_preview_profile),
        )
        .route("/api/v2/sessions/{serial}/metrics", get(session_metrics))
        .route("/api/v2/sessions/{serial}/frame.jpg", get(latest_frame))
        .route("/api/v2/sessions/{serial}/preview", get(preview_stream))
        .route("/api/v2/sessions/{serial}/regions", post(save_region))
        .route("/api/v2/scripts", get(list_scripts))
        .route("/api/v2/scripts/runs", get(list_script_runs))
        .route("/api/v2/scripts/run-named", post(run_named))
        .route("/api/v2/scripts/run-all", post(run_all))
        .route("/api/v2/scripts/stop-all", post(stop_all_scripts))
        .route("/api/v2/scripts/run", post(run_script))
        .route("/api/v2/scripts/{run_id}/stop", post(stop_script))
        .route(
            "/api/v2/scripts/devices/{serial}/stop",
            post(stop_device_script),
        )
        .route("/api/v2/events", get(events))
        // Same-origin browser access needs no CORS response. Omitting a
        // wildcard layer prevents arbitrary web pages from calling control
        // endpoints on a local daemon.
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .layer(from_fn(request_size_limit))
        .layer(from_fn_with_state(app_state.clone(), auth_middleware))
        .layer(from_fn(request_id))
        .layer(from_fn(security_headers))
        .layer(TraceLayer::new_for_http())
        .with_state(app_state.clone());
    tracing::info!(%bind_addr, "ScrcpyForge backend listening");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal(shutdown_rx, app_state.shutdown.clone()))
    .await?;
    let active: Vec<_> = app_state
        .scripts
        .lock()
        .await
        .drain()
        .map(|(_, item)| item)
        .collect();
    for item in active {
        item.run.cancel();
    }
    app_state.manager.stop_all_sessions().await;
    Ok(())
}

async fn auth_middleware(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0);
    let lan = match (&state.lan_access, peer) {
        (Some(access), Some(peer)) if !peer.ip().to_canonical().is_loopback() => {
            let host = request
                .headers()
                .get(header::HOST)
                .and_then(|value| value.to_str().ok());
            if !access.permits_peer(peer, host, state.listen_port)
                || !network::web_route_allowed(request.method(), request.uri().path())
            {
                return json_error(
                    StatusCode::FORBIDDEN,
                    "lan_web_only",
                    "LAN access is limited to the configured web console",
                );
            }
            Some(access)
        }
        (Some(_), None) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "peer_required",
                "missing connection information",
            );
        }
        _ => None,
    };
    let public = matches!(
        *request.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && (request.uri().path() == "/api/v2/health"
        || web::public_asset(request.uri().path()));
    if !public {
        let supplied = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "));
        let authorized = if let Some(access) = lan {
            match access.authorize(supplied) {
                network::AuthDecision::Allowed => true,
                network::AuthDecision::Rejected => false,
                network::AuthDecision::RateLimited => {
                    return json_error(
                        StatusCode::TOO_MANY_REQUESTS,
                        "lan_auth_rate_limited",
                        "too many failed token attempts; retry later",
                    )
                }
            }
        } else {
            state
                .auth_token
                .as_deref()
                .is_none_or(|expected| supplied == Some(expected))
        };
        if !authorized {
            let mut response = json_error(
                StatusCode::UNAUTHORIZED,
                "authentication_required",
                "authentication required",
            );
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
            return response;
        }
        if lan.is_none()
            && state.auth_token.is_none()
            && !request
                .headers()
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .or_else(|| request.uri().authority().map(|a| a.as_str()))
                .is_some_and(loopback_authority)
        {
            return json_error(
                StatusCode::FORBIDDEN,
                "local_host_required",
                "unauthenticated API requires a loopback host",
            );
        }
        // Without a bearer token, same-origin browser requests remain
        // convenient while browser requests initiated by an unrelated origin
        // are rejected. The Origin header is absent for the desktop client
        // and direct non-browser requests, so those callers remain compatible.
        if request.headers().get(header::ORIGIN).is_some_and(|origin| {
            let origin = origin.to_str().ok();
            let host = request
                .headers()
                .get(header::HOST)
                .and_then(|value| value.to_str().ok());
            !origin.is_some_and(|origin| host.is_some_and(|host| same_origin(origin, host)))
        }) {
            return json_error(
                StatusCode::FORBIDDEN,
                "cross_origin_rejected",
                "cross-origin control request rejected",
            );
        }
    }
    let is_lan = lan.is_some();
    request.extensions_mut().insert(IsLanAccess(is_lan));
    let Ok(_permit) = state.api_gate.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "too many concurrent requests",
        );
    };
    next.run(request).await
}

async fn request_size_limit(request: Request, next: Next) -> Response {
    let too_large = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok())
        .is_some_and(|length| length > MAX_REQUEST_BYTES as u64);
    if too_large {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "request body exceeds 512 KiB",
        );
    }
    next.run(request).await
}

fn spawn_polling(
    manager: DeviceManager,
    session_autostart_blocked: Arc<Mutex<HashSet<String>>>,
    wake: Arc<Notify>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(1);
        loop {
            tokio::select! {
                _ = shutdown.recv() => break,
                _ = tokio::time::sleep(delay) => {},
                _ = wake.notified() => {},
            }
            let result = tokio::select! {
                _ = shutdown.recv() => break,
                result = manager.scan(true) => result,
            };
            match result {
                Ok(devices) => {
                    let has_active_device = devices
                        .iter()
                        .any(|device| device.state == forge_core::DeviceState::Device);
                    tokio::select! {
                        _ = shutdown.recv() => break,
                        _ = ensure_sessions_for_devices(&manager, &devices, &session_autostart_blocked) => {},
                    }
                    delay = if has_active_device || manager.excluded_transports().await.checking > 0
                    {
                        Duration::from_secs(5)
                    } else {
                        (delay * 2).min(Duration::from_secs(60))
                    };
                }
                Err(error) => {
                    tracing::debug!(%error, "device scan failed");
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
            }
            // Reuse the existing polling cadence; no extra timer or GPU
            // allocations on idle/no-GPU hosts. Device destruction may block.
            if forge_core::cv::gpu_workspace_active() {
                let _ = tokio::task::spawn_blocking(forge_core::cv::release_idle_gpu).await;
            }
        }
    });
}

async fn ensure_sessions_for_devices(
    manager: &DeviceManager,
    devices: &[DeviceInfo],
    blocked: &Arc<Mutex<HashSet<String>>>,
) {
    let mut active_serials = devices
        .iter()
        .filter(|device| matches!(device.state, forge_core::DeviceState::Device))
        .map(|device| device.key().to_owned())
        .collect::<Vec<_>>();
    active_serials.sort();
    active_serials.dedup();

    // A serial can be reused after a disconnect. Drop old manual-stop
    // suppressions as soon as a scan no longer reports the device as ready.
    let blocked_snapshot = {
        let mut guard = blocked.lock().await;
        let active = active_serials.iter().collect::<HashSet<_>>();
        guard.retain(|serial| active.contains(serial));
        guard.clone()
    };
    let targets = active_serials
        .into_iter()
        .filter(|serial| !blocked_snapshot.contains(serial))
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return;
    }

    let options = match manager
        .default_capture_profile()
        .map(forge_core::session::options::SessionOptions::with_capture_profile)
    {
        Ok(options) => options,
        Err(error) => {
            tracing::warn!(%error, "invalid automatic capture configuration");
            return;
        }
    };

    let concurrency = std::env::var("SCRCPYFORGE_SESSION_START_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 8);
    let permits = Arc::new(Semaphore::new(concurrency));
    let mut tasks = tokio::task::JoinSet::new();
    for serial in targets {
        let permit = match permits.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => break,
        };
        let manager = manager.clone();
        let blocked = blocked.clone();
        let options = options.clone();
        tasks.spawn(async move {
            let _permit = permit;
            // Re-check after waiting for a start slot so a simultaneous
            // manual stop wins over an auto-start that was queued earlier.
            if blocked.lock().await.contains(&serial) {
                return;
            }
            if manager.session(&serial).await.is_some() {
                return;
            }
            match manager
                .start_preferred_session(serial.clone(), options)
                .await
            {
                Ok(_) => {
                    if blocked.lock().await.contains(&serial) {
                        let _ = manager.stop_session(&serial).await;
                    } else {
                        tracing::info!(%serial, "automatically started scrcpy session");
                    }
                }
                Err(error) => tracing::warn!(%serial, %error, "automatic session start failed"),
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

fn spawn_script_reaper(state: AppState) {
    let mut shutdown = state.shutdown.subscribe();
    let mut events = state.manager.subscribe();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = shutdown.recv() => break,
                event = events.recv() => {
                    match event {
                        Ok(forge_core::ForgeEvent::ScriptStopped { .. }) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            script_capture::restore_idle(&state).await;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        _ => {}
                    }
                },
                _ = tick.tick() => {
                    let live = state.manager.sessions().await.into_iter().map(|(_, session)| session.id).collect::<HashSet<_>>();
                    let stale = {
                        let active_runs = state.scripts.lock().await;
                        active_runs.iter().filter(|(_, active)| active.run.is_running() && !live.contains(&active.session_id))
                            .map(|(id, active)| (*id, active.device_id.clone(), active.session_id)).collect::<Vec<_>>()
                    };
                    // A new capture session may have appeared between the
                    // inventory snapshot and script registration. Recheck
                    // each candidate before cancelling it.
                    for (id, device_id, session_id) in stale {
                        if state.manager.session(&device_id).await.is_some_and(|session| session.id == session_id) {
                            continue;
                        }
                        if let Some(active) = state.scripts.lock().await.get(&id) {
                            active.run.cancel();
                        }
                    }
                    {
                        let mut active_runs = state.scripts.lock().await;
                        retain_script_runs(&mut active_runs);
                    }
                    script_capture::restore_idle(&state).await;
                },
            }
        }
    });
}

fn loopback_authority(value: &str) -> bool {
    value
        .parse::<axum::http::uri::Authority>()
        .ok()
        .is_some_and(|authority| {
            let host = authority.host().trim_matches(['[', ']']);
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
}
fn same_origin(origin: &str, host: &str) -> bool {
    let Some((scheme, authority)) = origin.split_once("://") else {
        return false;
    };
    matches!(scheme, "http" | "https") && authority == host && !authority.is_empty()
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static(
            "default-src 'self'; connect-src 'self'; img-src 'self' blob: data:; media-src 'self' blob:; script-src 'self'; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
        ),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        header::HeaderValue::from_static("same-origin"),
    );
    response
}

async fn request_id(mut request: Request, next: Next) -> Response {
    let id = Uuid::new_v4().to_string();
    request.extensions_mut().insert(id.clone());
    let mut response = next.run(request).await;
    if let Ok(value) = header::HeaderValue::from_str(&id) {
        response
            .headers_mut()
            .insert(header::HeaderName::from_static("x-request-id"), value);
    }
    if response.status().is_client_error() || response.status().is_server_error() {
        let (parts, body) = response.into_parts();
        match to_bytes(body, 64 * 1024).await {
            Ok(bytes) => {
                if let Ok(mut payload) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    if let Some(error) = payload
                        .get_mut("error")
                        .and_then(|value| value.as_object_mut())
                    {
                        error.insert("request_id".into(), serde_json::Value::String(id));
                        let encoded =
                            serde_json::to_vec(&payload).unwrap_or_else(|_| bytes.to_vec());
                        let mut parts = parts;
                        parts.headers.remove(header::CONTENT_LENGTH);
                        response = Response::from_parts(parts, Body::from(encoded));
                    } else {
                        response = Response::from_parts(parts, Body::from(bytes));
                    }
                } else {
                    response = Response::from_parts(parts, Body::from(bytes));
                }
            }
            Err(error) => {
                tracing::debug!(%error, "unable to attach request id to error response");
                response = Response::from_parts(parts, Body::empty());
            }
        }
    }
    response
}

fn json_error(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (
        status,
        Json(serde_json::json!({
            "error": {"code": code, "message": message}
        })),
    )
        .into_response()
}

async fn health(State(state): State<AppState>) -> Json<Health> {
    Json(Health {
        status: "ok",
        version: env!("CARGO_PKG_VERSION"),
        web_url: state.web_url,
    })
}
async fn capabilities(State(s): State<AppState>) -> Json<serde_json::Value> {
    use forge_core::session::options::CaptureProfile;
    let capture_profiles: BTreeMap<_, _> = [
        ("eco", CaptureProfile::Eco),
        ("balanced", CaptureProfile::Balanced),
        ("realtime", CaptureProfile::Realtime),
    ]
    .into_iter()
    .map(|(name, profile)| {
        let (short_edge, max_fps, bit_rate) = profile.capture_defaults();
        (
            name,
            serde_json::json!({"short_edge": short_edge, "max_fps": max_fps, "bit_rate": bit_rate}),
        )
    })
    .collect();
    let default_capture_profile = s.manager.default_capture_profile().unwrap_or_default();
    let (short_edge, max_fps, bit_rate) = default_capture_profile.capture_defaults();
    Json(serde_json::json!({
        "api_version": 2,
        "scrcpy_server": forge_core::session::options::SCRCPY_SERVER_VERSION,
        "codecs": ["h264", "h265", "av1"],
        "frame_storage": "i420",
        "vision_modes": ["color", "gray", "multiscale"],
        "vision_api": ["find_candidates", "roi_rgb", "pixel_yuv"],
        "vision_acceleration": forge_core::cv::vision_acceleration(),
        "lua": "5.4",
        "preview": ["websocket_jpeg", "h264_fmp4", "five_seconds", "off"],
        "auto_session_start": true,
        "default_preview_mode": "five_seconds",
        "script_delivery": "latest_capture_frame",
        "script_capture_size": ["short_edge", "long_edge", "native"],
        "preview_profiles": ["auto", "eco", "balanced", "realtime"],
        "capture_profiles": capture_profiles,
        "default_capture_profile": default_capture_profile,
        "default_capture": {"short_edge": short_edge, "max_fps": max_fps, "bit_rate": bit_rate},
        "demand_aware_preview": true,
        "etag": ["state", "frame"],
        "state_endpoint": "/api/v2/state",
        "metrics_endpoint": "/api/v2/metrics",
        "wireless_pairing": true
    }))
}
async fn request_shutdown(State(s): State<AppState>) -> StatusCode {
    let _ = s.shutdown.send(());
    StatusCode::ACCEPTED
}
async fn devices(State(s): State<AppState>) -> impl IntoResponse {
    Json(s.manager.devices().await)
}
async fn state(State(s): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let forge_core::manager::ManagerSnapshot {
        devices,
        sessions: active_sessions,
        excluded_transports,
    } = s.manager.snapshot().await;
    let mut session_snapshots = Vec::with_capacity(active_sessions.len());
    for (serial, session) in active_sessions {
        let (activity_state, script_active, script_generation, preview_profile, preview_mode) =
            session.frames.stable_state_now();
        let (frame_width, frame_height) = *session.size.read().await;
        session_snapshots.push(SessionStateSnapshot {
            serial,
            device_id: session.device_id.clone(),
            session_id: session.id,
            capture: session.capture,
            activity_state,
            script_active,
            script_generation,
            preview_profile,
            preview_mode,
            frame_width,
            frame_height,
            video_codec: match session.codec {
                forge_core::protocol::stream::Codec::H264 => "h264",
                forge_core::protocol::stream::Codec::H265 => "h265",
                forge_core::protocol::stream::Codec::Av1 => "av1",
            },
            requested_screen_power: session.requested_screen_power(),
        });
    }
    session_snapshots.sort_by(|a, b| a.serial.cmp(&b.serial));
    let mut scripts = s.scripts.lock().await;
    retain_script_runs(&mut scripts);
    let mut runs = scripts
        .iter()
        .map(|(id, active)| ScriptRunStatus {
            run_id: *id,
            serial: active.serial.clone(),
            device_id: active.device_id.clone(),
            session_id: active.session_id,
            name: active.name.clone(),
            generation: active.generation,
            running: active.run.is_running(),
            stalled: active.run.is_stalled(),
            error: active.run.error(),
        })
        .collect::<Vec<_>>();
    runs.sort_by(|a, b| a.serial.cmp(&b.serial).then(a.run_id.cmp(&b.run_id)));
    drop(scripts);
    let (scripts, script_catalog_available) = match cached_script_names(&s).await {
        Ok(names) => (names, true),
        Err(error) => {
            tracing::warn!(error = %error.error, "script catalogue unavailable; serving device state");
            (s.script_catalog.lock().await.names.clone(), false)
        }
    };
    let snapshot = StateSnapshot {
        devices,
        excluded_transports,
        sessions: session_snapshots,
        runs,
        scripts,
        script_catalog_available,
        default_capture_profile: s.manager.default_capture_profile()?,
        capture_preferences: s.manager.capture_preferences(),
    };
    // The state representation contains only stable session fields. Rolling
    // FPS, frame sequence and cumulative counters are served by `/metrics` so
    // they do not invalidate this validator on every decoded frame.
    let etag = state_etag(&snapshot);
    if matches_etag(&headers, &etag) {
        return Ok(Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "private, no-cache")
            .body(Body::empty())
            .unwrap());
    }
    let body = serde_json::to_vec(&snapshot)?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, "private, no-cache")
        .body(Body::from(body))
        .unwrap())
}
#[derive(Serialize)]
struct SessionMetricsSnapshot {
    #[serde(flatten)]
    decoded: forge_core::session::frames::SessionMetrics,
    direct_preview_clients: u64,
    direct_preview_bytes: u64,
    match_overlay_clients: usize,
}

fn metrics_snapshot(session: &forge_core::session::ScrcpySession) -> SessionMetricsSnapshot {
    SessionMetricsSnapshot {
        decoded: session.frames.metrics_now(),
        direct_preview_clients: session.encoded.viewers(),
        direct_preview_bytes: session.encoded.published_bytes(),
        match_overlay_clients: session.frames.match_overlay.viewer_count(),
    }
}

async fn metrics(State(s): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    let mut values = BTreeMap::new();
    for (_, session) in s.manager.sessions().await {
        values.insert(session.device_id.clone(), metrics_snapshot(&session));
    }
    Ok(Json(values))
}
async fn scan(State(s): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    let devices = s.manager.scan(true).await?;
    s.polling_wake.notify_one();
    Ok(Json(devices))
}
async fn connect(
    State(s): State<AppState>,
    Json(body): Json<ConnectRequest>,
) -> Result<impl IntoResponse, ApiError> {
    forge_core::adb::validate_endpoint(&body.endpoint)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let result = s.manager.connect(&body.endpoint).await;
    s.polling_wake.notify_one();
    Ok(Json(result?))
}
async fn pairing_services(State(s): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(s.manager.pairing_services().await?))
}
async fn pair(
    State(s): State<AppState>,
    Json(body): Json<PairRequest>,
) -> Result<impl IntoResponse, ApiError> {
    forge_core::adb::validate_endpoint(&body.endpoint)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    if body.code.len() != 6 || !body.code.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(ApiError::bad_request(
            "pairing code must contain exactly six digits",
        ));
    }
    let outcome = s.manager.pair(&body.endpoint, &body.code).await?;
    s.polling_wake.notify_one();
    Ok(Json(outcome))
}
async fn screenshot(
    State(s): State<AppState>,
    Path(serial): Path<String>,
) -> Result<Response, ApiError> {
    validate_serial(&serial)?;
    let png = s.manager.screenshot(&serial).await?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from(png))
        .unwrap())
}
async fn input(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(action): Json<InputAction>,
) -> Result<StatusCode, ApiError> {
    validate_serial(&serial)?;
    action.validate().map_err(ApiError::bad_request)?;
    if let Some(session) = s.manager.session(&serial).await {
        match action {
            InputAction::Tap { x, y } => session.tap(x, y).await?,
            InputAction::Swipe {
                x1,
                y1,
                x2,
                y2,
                duration_ms,
            } => session.swipe(x1, y1, x2, y2, duration_ms).await?,
            InputAction::Text { value } => session.text(&value).await?,
            InputAction::Key { code } => {
                let code = u32::try_from(code)
                    .map_err(|_| ApiError::bad_request("key code must be non-negative"))?;
                session.key(code, false).await?
            }
        }
    } else {
        s.manager.input(&serial, &action).await?
    }
    Ok(StatusCode::NO_CONTENT)
}
async fn start_session(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<StartSessionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    let device = s
        .manager
        .device(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("device not found or ambiguous"))?;
    let _operation = s.script_ops.device(device.key()).await;
    let profile = match body
        .profile
        .or_else(|| s.manager.capture_preference(device.key()))
    {
        Some(profile) => profile,
        None => s.manager.default_capture_profile()?,
    };
    if body
        .max_size
        .is_some_and(|value| value != 0 && !(240..=8192).contains(&value))
    {
        return Err(ApiError::bad_request(
            "max_size must be zero (native) or between 240 and 8192",
        ));
    }
    if body
        .max_fps
        .is_some_and(|value| !(1..=120).contains(&value))
    {
        return Err(ApiError::bad_request("max_fps must be between 1 and 120"));
    }
    if body
        .bit_rate
        .is_some_and(|value| !(100_000..=50_000_000).contains(&value))
    {
        return Err(ApiError::bad_request(
            "bit_rate must be between 100000 and 50000000",
        ));
    }
    let mut options = forge_core::session::options::SessionOptions::with_capture_profile(profile);
    if let Some(v) = body.max_size {
        options.max_size = v;
        options.short_edge = None;
    }
    if let Some(v) = body.bit_rate {
        options.bit_rate = v
    }
    if let Some(v) = body.max_fps {
        options.max_fps = v
    }
    if let Some(v) = body.codec {
        options.codec = match v.as_str() {
            "h265" => forge_core::protocol::stream::Codec::H265,
            "av1" => forge_core::protocol::stream::Codec::Av1,
            "h264" => forge_core::protocol::stream::Codec::H264,
            _ => return Err(ApiError::bad_request("unsupported codec")),
        }
    }
    s.session_autostart_blocked
        .lock()
        .await
        .remove(device.key());
    let session = s
        .manager
        .start_session(device.key().to_owned(), options)
        .await?;
    Ok(Json(serde_json::json!({
        "device_name": session.device_name,
        "codec": format!("{:?}", session.codec),
        "capture_profile": session.capture.profile,
        "capture": session.capture
    })))
}
async fn set_capture_profile(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<CaptureProfileRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    // The selected geometry must not be left half-applied if the desktop
    // disconnects during the session handshake. The operation owns its lock.
    let capture =
        tokio::spawn(async move { switch_capture_profile(s, serial, body.profile).await })
            .await??;
    Ok(Json(serde_json::json!({"capture": capture})))
}

async fn switch_capture_profile(
    s: AppState,
    serial: String,
    profile: forge_core::session::options::CaptureProfile,
) -> Result<forge_core::session::options::CaptureSettings, ApiError> {
    use forge_core::session::options::SessionOptions;
    let device = s
        .manager
        .device(&serial)
        .await
        .filter(|device| device.state == forge_core::DeviceState::Device)
        .ok_or_else(|| ApiError::not_found("device is not online"))?;
    let key = device.key().to_owned();
    let _operation = s.script_ops.device(&key).await;
    if s.manager
        .session(&key)
        .await
        .is_some_and(|session| session.frames.stable_state_now().1)
        || s.scripts
            .lock()
            .await
            .values()
            .any(|run| run.device_id == key && run.run.is_running())
    {
        return Err(ApiError::conflict(
            "stop the script before switching capture preset",
        ));
    }
    // Preferences are committed as a whole file. Serialize only this small
    // I/O section, not the potentially long reconnect of another device.
    {
        let _preferences = s.capture_preferences_ops.lock().await;
        let mut preferences = s.manager.capture_preferences();
        if preferences.insert(key.clone(), profile) != Some(profile) {
            let path = capture_preferences_path();
            let manager = s.manager.clone();
            tokio::task::spawn_blocking(move || {
                capture_preferences::save(&path, &preferences)?;
                manager.set_capture_preferences(preferences);
                Ok::<(), anyhow::Error>(())
            })
            .await??;
        }
    }
    s.session_autostart_blocked.lock().await.remove(&key);
    let session = s
        .manager
        .replace_capture_session(key, SessionOptions::with_capture_profile(profile))
        .await?;
    Ok(session.capture)
}
async fn stop_session(
    State(s): State<AppState>,
    Path(serial): Path<String>,
) -> Result<StatusCode, ApiError> {
    validate_serial(&serial)?;
    let device = s
        .manager
        .device(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("device not found or ambiguous"))?;
    let _operation = s.script_ops.device(device.key()).await;
    s.session_autostart_blocked
        .lock()
        .await
        .insert(device.key().to_owned());
    stop_script_for_device(&s, device.key()).await;
    if s.manager.stop_session(device.key()).await {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found("session not running"))
    }
}
async fn list_sessions(State(s): State<AppState>) -> impl IntoResponse {
    let mut serials = s
        .manager
        .sessions()
        .await
        .into_iter()
        .map(|(serial, _)| serial)
        .collect::<Vec<_>>();
    serials.sort();
    Json(serials)
}
async fn start_all_sessions(State(s): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    let options = forge_core::session::options::SessionOptions::with_capture_profile(
        s.manager.default_capture_profile()?,
    );
    {
        let devices = s.manager.devices().await;
        let mut blocked = s.session_autostart_blocked.lock().await;
        for device in devices {
            if matches!(device.state, forge_core::DeviceState::Device) {
                blocked.remove(device.key());
            }
        }
    }
    let mut tasks = tokio::task::JoinSet::new();
    let concurrency = std::env::var("SCRCPYFORGE_SESSION_START_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 8);
    let permits = Arc::new(Semaphore::new(concurrency));
    for device in s.manager.devices().await {
        if !matches!(device.state, forge_core::DeviceState::Device) {
            continue;
        }
        let permit = permits.clone().acquire_owned().await?;
        let manager = s.manager.clone();
        let options = options.clone();
        tasks.spawn(async move {
            let _permit = permit;
            let key = device.key().to_owned();
            let serial = device.serial;
            let result = manager.start_preferred_session(key, options).await;
            result.map(|_| serial.clone()).map_err(|error| {
                tracing::warn!(serial = %serial, error = %error, "session start failed");
                (serial, "session start failed".to_owned())
            })
        });
    }
    let mut started = vec![];
    let mut failed = HashMap::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok(serial)) => started.push(serial),
            Ok(Err((serial, error))) => {
                failed.insert(serial, error);
            }
            Err(error) => {
                tracing::warn!(error = %error, "session start worker failed");
                failed.insert("worker".into(), "session start failed".into());
            }
        }
    }
    Ok(Json(serde_json::json!({"started":started,"failed":failed})))
}
async fn stop_all_sessions(State(s): State<AppState>) -> StatusCode {
    // Drain the script registry first. A script can outlive a device scan or
    // a dead session, so deriving this list from `manager.sessions()` would
    // leave a run attached to an offline serial behind.
    let _operation = s.script_ops.all().await;
    stop_all_scripts_inner(&s).await;
    {
        let devices = s.manager.devices().await;
        let mut blocked = s.session_autostart_blocked.lock().await;
        for device in devices {
            if matches!(device.state, forge_core::DeviceState::Device) {
                blocked.insert(device.key().to_owned());
            }
        }
    }
    s.manager.stop_all_sessions().await;
    StatusCode::NO_CONTENT
}
async fn preview_mode(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<PreviewRequest>,
) -> Result<StatusCode, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    let mode = match body.mode.as_str() {
        "off" => forge_core::session::options::PreviewMode::Off,
        "five_seconds" => forge_core::session::options::PreviewMode::FiveSeconds,
        "realtime" => forge_core::session::options::PreviewMode::Realtime,
        _ => return Err(ApiError::bad_request("unsupported preview mode")),
    };
    session.frames.set_preview_mode_now(mode);
    let _ = s
        .manager
        .event_sender()
        .send(forge_core::ForgeEvent::SessionChanged {
            device_id: session.device_id.clone(),
        });
    Ok(StatusCode::NO_CONTENT)
}
async fn set_preview_profile(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<ProfileRequest>,
) -> Result<StatusCode, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    session.frames.set_preview_profile_now(body.profile);
    let _ = s
        .manager
        .event_sender()
        .send(forge_core::ForgeEvent::SessionChanged {
            device_id: session.device_id.clone(),
        });
    Ok(StatusCode::NO_CONTENT)
}
async fn session_metrics(
    State(s): State<AppState>,
    Path(serial): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    Ok(Json(metrics_snapshot(&session)))
}
async fn latest_frame(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    let _lease = session.frames.acquire_frame_request();
    let frame = wait_for_latest_frame(&session).await?;
    let etag = frame_etag(session.id, frame.frame_seq);
    let age_ms = (frame.age_ms().max(0.0) as u64).to_string();
    let frame_seq = frame.frame_seq.to_string();
    if matches_etag(&headers, &etag) {
        return Ok(Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "private, no-cache")
            .header("x-scrcpyforge-frame-age-ms", &age_ms)
            .header("x-scrcpyforge-frame-seq", &frame_seq)
            .header("x-scrcpyforge-session-id", session.id.to_string())
            .body(Body::empty())
            .unwrap());
    }
    let encode_frame = frame.clone();
    let jpg = tokio::task::spawn_blocking(move || encode_frame.jpeg()).await??;
    if !session.frames.frame_is_current(&frame) {
        return Err(ApiError::conflict(
            "video stream changed; retry the frame request",
        ));
    }
    if jpg.len() > 8 * 1024 * 1024 {
        return Err(ApiError::too_large("encoded frame exceeds 8 MiB"));
    }
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, "private, no-cache")
        .header(header::ETAG, etag)
        .header("x-scrcpyforge-frame-age-ms", &age_ms)
        .header("x-scrcpyforge-frame-seq", &frame_seq)
        .header("x-scrcpyforge-session-id", session.id.to_string())
        .body(Body::from(jpg))
        .unwrap())
}
async fn preview_stream(
    ws: WebSocketUpgrade,
    State(s): State<AppState>,
    Path(serial): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    let permit = s
        .ws_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy("preview connection limit reached"))?;
    let mut shutdown = s.shutdown.subscribe();
    let session_id = session.id;
    let mut response = ws
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |mut socket| async move {
        let _permit = permit;
        // The lease is held for exactly the lifetime of this WebSocket. It
        // keeps preview demand visible to FrameHub and lets the session enter
        // its idle state as soon as the last client disconnects.
        // Subscribe before acquiring demand, otherwise a static screen's first
        // resumed frame can be published before this socket starts listening.
        let mut rx = session.frames.preview();
        let _lease = session.frames.acquire_preview();
        // Send the latest available frame even if the screen is static and
        // there will be no new capture packet after this client connects.
        if session.frames.preview_mode_now() != forge_core::session::options::PreviewMode::Off {
            let first = tokio::select! { _ = shutdown.recv() => return, result = wait_for_latest_frame(&session) => result };
            if let Ok(frame) = first {
                if let Some(jpg) = current_preview_jpeg(&session, frame).await {
                if jpg.len() > 8 * 1024 * 1024 { return; }
                let sent = tokio::time::timeout(Duration::from_secs(5), socket.send(Message::Binary(jpg))).await;
                if !matches!(sent, Ok(Ok(()))) { return; }
                }
            }
        }
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = shutdown.recv() => break,
                incoming = socket.recv() => match incoming { None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break, _ => {} },
                _ = tick.tick() => {
                    if !session.is_alive() { break }
                    let send = tokio::time::timeout(
                        Duration::from_secs(5),
                        socket.send(Message::Ping(Bytes::new())),
                    ).await;
                    if !matches!(send, Ok(Ok(()))) { break }
                },
                result = rx.recv() => match result {
                    Ok(frame) => if let Some(jpg) = current_preview_jpeg(&session, frame).await {
                        if jpg.len() > 8 * 1024 * 1024 {
                            tracing::warn!(serial = %session.serial, bytes = jpg.len(), "preview frame exceeds size limit");
                            break
                        }
                        let send = tokio::time::timeout(
                            Duration::from_secs(5),
                            socket.send(Message::Binary(jpg)),
                        ).await;
                        if !matches!(send, Ok(Ok(()))) { break }
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(count)) => {
                        session.frames.record_preview_dropped(count);
                        continue
                    },
                    Err(_) => break,
                }
            }
        }
        });
    response.headers_mut().insert(
        "x-scrcpyforge-session-id",
        header::HeaderValue::from_str(&session_id.to_string())
            .expect("UUID is a valid header value"),
    );
    Ok(response)
}
async fn save_region(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<RegionRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    if session.id != body.session_id {
        return Err(ApiError::conflict(
            "capture session changed; acquire a new frame before saving a region",
        ));
    }
    let path = resolve_region_path(&body)?;
    let _lease = session.frames.acquire_frame_request();
    let frame = wait_for_latest_frame(&session).await?;
    if (frame.width, frame.height) != (body.frame_width, body.frame_height) {
        return Err(ApiError::conflict(
            "capture dimensions changed; acquire a new frame before saving a region",
        ));
    }
    let region = (body.x1, body.y1, body.x2, body.y2);
    write_region_png(&session, &frame, &path, region, true, true).await?;
    Ok(Json(
        serde_json::json!({"path":path,"serial":serial,"region":[body.x1,body.y1,body.x2,body.y2]}),
    ))
}

fn resolve_region_path(body: &RegionRequest) -> Result<PathBuf, ApiError> {
    let root = templates_dir();
    let path = if let Some(value) = body.path.as_deref().filter(|v| !v.trim().is_empty()) {
        template_path(&root, value)?
    } else {
        let name = body
            .name
            .as_deref()
            .ok_or_else(|| ApiError::bad_request("template name or path is required"))?;
        if name.is_empty()
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(ApiError::bad_request("invalid template name"));
        }
        root.join(format!("{name}.png"))
    };
    ensure_png_path(&root, path)
}

async fn write_region_png(
    session: &Arc<forge_core::session::ScrcpySession>,
    frame: &Arc<forge_core::video::VideoFrame>,
    path: &std::path::Path,
    region: (u32, u32, u32, u32),
    require_current_epoch: bool,
    overwrite: bool,
) -> Result<(), ApiError> {
    let session = session.clone();
    let frame = frame.clone();
    let path = path.to_owned();
    tokio::spawn(async move {
        write_region_png_inner(
            &session,
            &frame,
            &path,
            region,
            require_current_epoch,
            overwrite,
        )
        .await
    })
    .await?
}

async fn write_region_png_inner(
    session: &forge_core::session::ScrcpySession,
    frame: &Arc<forge_core::video::VideoFrame>,
    path: &std::path::Path,
    region: (u32, u32, u32, u32),
    require_current_epoch: bool,
    overwrite: bool,
) -> Result<(), ApiError> {
    let (x1, y1, x2, y2) = region;
    if x1 >= x2 || y1 >= y2 || x2 > frame.width || y2 > frame.height {
        return Err(ApiError::bad_request(
            "region coordinates must form a non-empty rectangle inside the frame",
        ));
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    // Write beside the destination and atomically rename. This prevents a
    // reader from observing a partial PNG and avoids following a destination
    // symlink during the final replacement.
    let crop_path = path.with_file_name(format!(
        ".{}.tmp-{}.png",
        path.file_stem()
            .and_then(|v| v.to_str())
            .unwrap_or("template"),
        Uuid::new_v4()
    ));
    let output_path = path.to_owned();
    let crop_target = crop_path.clone();
    let crop_frame = frame.clone();
    let crop_result = tokio::task::spawn_blocking(move || {
        forge_core::cv::crop(&crop_frame, &crop_target, region)
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|result| result);
    if let Err(error) = crop_result {
        let _ = tokio::fs::remove_file(&crop_path).await;
        return Err(error.into());
    }
    let sync_result = async {
        let file = tokio::fs::File::open(&crop_path).await?;
        file.sync_all().await
    }
    .await;
    if let Err(error) = sync_result {
        let _ = tokio::fs::remove_file(&crop_path).await;
        return Err(error.into());
    }
    if !session.is_alive() || (require_current_epoch && !session.frames.frame_is_current(frame)) {
        let _ = tokio::fs::remove_file(&crop_path).await;
        return Err(ApiError::conflict(
            "video stream changed; retry the region capture",
        ));
    }
    if overwrite {
        if let Err(error) = tokio::fs::rename(&crop_path, &output_path).await {
            let _ = tokio::fs::remove_file(&crop_path).await;
            return Err(error.into());
        }
    } else {
        // Atomically publish only if the destination does not exist. Multiple
        // browser clients cannot accidentally overwrite one another's template.
        let result = tokio::fs::hard_link(&crop_path, &output_path).await;
        let _ = tokio::fs::remove_file(&crop_path).await;
        if let Err(error) = result {
            return Err(if error.kind() == std::io::ErrorKind::AlreadyExists {
                ApiError::conflict("template already exists; confirm replacement")
            } else {
                error.into()
            });
        }
    }
    Ok(())
}

async fn wait_for_latest_frame(
    session: &std::sync::Arc<forge_core::session::ScrcpySession>,
) -> anyhow::Result<std::sync::Arc<forge_core::video::VideoFrame>> {
    let mut latest = session.frames.latest();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(frame) = latest
            .borrow_and_update()
            .clone()
            .filter(|frame| session.frames.frame_is_current(frame))
        {
            return Ok(frame);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for a decoded frame");
        }
        tokio::time::timeout(remaining, latest.changed())
            .await
            .context("timed out waiting for a decoded frame")?
            .context("frame stream stopped")?;
    }
}

async fn current_preview_jpeg(
    session: &forge_core::session::ScrcpySession,
    frame: Arc<forge_core::video::VideoFrame>,
) -> Option<Bytes> {
    let allowed = || {
        session.frames.preview_mode_now() != forge_core::session::options::PreviewMode::Off
            && session.frames.frame_is_current(&frame)
    };
    if !allowed() {
        return None;
    }
    let encode_frame = frame.clone();
    let jpg = tokio::task::spawn_blocking(move || encode_frame.jpeg())
        .await
        .ok()?
        .ok()?;
    allowed().then_some(jpg)
}
async fn list_scripts(State(s): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    Ok(Json(cached_script_names(&s).await?))
}
async fn script_names() -> Result<Vec<String>, ApiError> {
    let mut names = vec![];
    let mut entries = tokio::fs::read_dir(scripts_dir()).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        let script = path.join("script.lua");
        let dir_ok = tokio::fs::symlink_metadata(&path)
            .await
            .map(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
            .unwrap_or(false);
        let file_ok = tokio::fs::symlink_metadata(&script)
            .await
            .map(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            .unwrap_or(false);
        if dir_ok && file_ok {
            if let Some(name) = entry.file_name().to_str() {
                if name.len() <= MAX_SCRIPT_NAME_BYTES && validate_script_name(name).is_ok() {
                    names.push(name.to_owned());
                }
                if names.len() >= MAX_SCRIPT_COUNT {
                    break;
                }
            }
        }
    }
    names.sort();
    Ok(names)
}

async fn cached_script_names(state: &AppState) -> Result<Vec<String>, ApiError> {
    {
        let cache = state.script_catalog.lock().await;
        if cache
            .refreshed
            .is_some_and(|refreshed| refreshed.elapsed() < Duration::from_secs(2))
        {
            return Ok(cache.names.clone());
        }
    }
    let names = script_names().await?;
    let mut cache = state.script_catalog.lock().await;
    cache.refreshed = Some(Instant::now());
    cache.names = names.clone();
    Ok(names)
}
async fn list_script_runs(State(s): State<AppState>) -> impl IntoResponse {
    let mut scripts = s.scripts.lock().await;
    retain_script_runs(&mut scripts);
    Json(
        scripts
            .iter()
            .map(|(id, active)| ScriptRunStatus {
                run_id: *id,
                serial: active.serial.clone(),
                device_id: active.device_id.clone(),
                session_id: active.session_id,
                name: active.name.clone(),
                generation: active.generation,
                running: active.run.is_running(),
                stalled: active.run.is_stalled(),
                error: active.run.error(),
            })
            .collect::<Vec<_>>(),
    )
}
async fn run_named(
    State(s): State<AppState>,
    Json(body): Json<RunNamedRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let source = load_named(&body.name).await?;
    run_script(
        State(s),
        Json(RunScriptRequest {
            serial: body.serial,
            source,
            name: Some(body.name),
        }),
    )
    .await
}
async fn run_all(
    State(s): State<AppState>,
    Json(body): Json<RunAllRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let source = load_named(&body.name).await?;
    let devices = s.manager.devices().await;
    let concurrency = std::env::var("SCRCPYFORGE_SCRIPT_START_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 8);
    let permits = Arc::new(Semaphore::new(concurrency));
    let mut tasks = tokio::task::JoinSet::new();
    for device in devices {
        if matches!(device.state, forge_core::DeviceState::Device) {
            let permit = permits.clone().acquire_owned().await?;
            let state = s.clone();
            let serial = device.serial;
            let script_name = body.name.clone();
            let script_source = source.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let result = start_script(
                    &state,
                    RunScriptRequest {
                        serial: serial.clone(),
                        source: script_source,
                        name: Some(script_name),
                    },
                )
                .await;
                result
                    .map(|run_id| (serial.clone(), run_id))
                    .map_err(|error| (serial, error.client_message()))
            });
        }
    }
    let mut ids = Vec::new();
    let mut failed = HashMap::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok(Ok((_, run_id))) => ids.push(run_id),
            Ok(Err((serial, error))) => {
                failed.insert(serial, error);
            }
            Err(error) => {
                tracing::warn!(error = %error, "script start worker failed");
                failed.insert("worker".into(), "script start failed".into());
            }
        }
    }
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"run_ids":ids,"failed":failed})),
    ))
}
async fn stop_all_scripts(State(s): State<AppState>) -> StatusCode {
    let _operation = s.script_ops.all().await;
    stop_all_scripts_inner(&s).await;
    StatusCode::NO_CONTENT
}
async fn stop_all_scripts_inner(s: &AppState) {
    let active = s
        .scripts
        .lock()
        .await
        .drain()
        .map(|(_, item)| item)
        .collect::<Vec<_>>();
    for item in active {
        item.run.cancel();
        if let Some(session) = s
            .manager
            .session(&item.device_id)
            .await
            .filter(|session| session.id == item.session_id)
        {
            session.frames.detach_script_if(item.generation);
        }
    }
}

async fn load_named(name: &str) -> Result<String, ApiError> {
    let path = safe_script_dir(name)?.join("script.lua");
    if std::fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(ApiError::bad_request(
            "script file may not be a symbolic link",
        ));
    }
    let metadata = tokio::fs::metadata(&path).await.map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ApiError::not_found("named script not found")
        } else {
            error.into()
        }
    })?;
    if !metadata.is_file() {
        return Err(ApiError::bad_request("script.lua must be a regular file"));
    }
    if metadata.len() > MAX_SCRIPT_BYTES as u64 {
        return Err(ApiError::bad_request("script is too large"));
    }
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::with_capacity(metadata.len().min(MAX_SCRIPT_BYTES as u64) as usize);
    file.take((MAX_SCRIPT_BYTES as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_SCRIPT_BYTES {
        return Err(ApiError::bad_request("script is too large"));
    }
    String::from_utf8(bytes).map_err(|_| ApiError::bad_request("script must be valid UTF-8"))
}

fn validate_script_name(name: &str) -> Result<(), ApiError> {
    if name.is_empty()
        || name.len() > MAX_SCRIPT_NAME_BYTES
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(ApiError::bad_request("invalid script name"));
    }
    Ok(())
}

fn validate_serial(serial: &str) -> Result<(), ApiError> {
    if serial.is_empty()
        || serial.len() > 255
        || serial.starts_with('-')
        || serial
            .bytes()
            .any(|byte| !(byte.is_ascii_graphic() || byte == b' ') || matches!(byte, b'/' | b'\\'))
    {
        return Err(ApiError::bad_request("invalid device serial"));
    }
    Ok(())
}

fn safe_script_dir(name: &str) -> Result<PathBuf, ApiError> {
    validate_script_name(name)?;
    let root = scripts_dir();
    let root_canonical = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    let path = root_canonical.join(name);
    if std::fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(ApiError::bad_request(
            "script directory may not be a symbolic link",
        ));
    }
    let canonical =
        std::fs::canonicalize(&path).map_err(|_| ApiError::not_found("named script not found"))?;
    if !canonical.starts_with(&root_canonical) || !canonical.is_dir() {
        return Err(ApiError::bad_request(
            "script directory is outside the scripts root",
        ));
    }
    Ok(canonical)
}

fn retain_script_runs(scripts: &mut HashMap<Uuid, ActiveRun>) {
    let now = Instant::now();
    scripts.retain(|_, active| {
        if active.run.is_running() {
            active.finished_at = None;
            true
        } else {
            let finished_at = active.finished_at.get_or_insert(now);
            finished_at.elapsed() < Duration::from_secs(60)
        }
    });
}

fn template_path(root: &std::path::Path, value: &str) -> Result<PathBuf, ApiError> {
    let value = value.trim();
    if value.len() > 1024 {
        return Err(ApiError::bad_request(
            "template path must be at most 1024 bytes",
        ));
    }
    let relative = std::path::Path::new(value);
    if relative.as_os_str().is_empty()
        || relative.is_absolute()
        || relative.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(ApiError::bad_request(
            "template path must be relative to the templates directory",
        ));
    }
    Ok(root.join(relative))
}

fn ensure_png_path(root: &std::path::Path, path: PathBuf) -> Result<PathBuf, ApiError> {
    let path = if path.extension().is_none() {
        path.with_extension("png")
    } else {
        path
    };
    if path.extension().and_then(|value| value.to_str()) != Some("png")
        || !path.starts_with(root)
        || std::fs::symlink_metadata(root)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false)
    {
        return Err(ApiError::bad_request(
            "template output must be a PNG inside the templates directory",
        ));
    }
    let mut current = root.to_owned();
    if let Ok(relative) = path.strip_prefix(root) {
        let components = relative.components().collect::<Vec<_>>();
        for component in components.iter().take(components.len().saturating_sub(1)) {
            current.push(component.as_os_str());
            match std::fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(ApiError::bad_request(
                        "template parent may not contain a symbolic link",
                    ))
                }
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(ApiError::bad_request("template parent is not a directory"))
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    if std::fs::symlink_metadata(&path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(ApiError::bad_request(
            "template output may not replace a symbolic link",
        ));
    }
    Ok(path)
}

fn data_dir(env_name: &str, leaf: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(env_name) {
        return path.into();
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(leaf));
            candidates.push(dir.join("resources").join(leaf));
            candidates.push(dir.join("../share/scrcpyforge").join(leaf));
            if let Some(root) = dir.parent().and_then(|path| path.parent()) {
                candidates.push(root.join(leaf));
                candidates.push(root.join("scrcpyforge-rs").join(leaf));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("scrcpyforge-rs").join(leaf));
        candidates.push(cwd.join(leaf));
    }
    candidates
        .iter()
        .find(|path| path.is_dir())
        .cloned()
        .unwrap_or_else(|| user_data_root().join(leaf))
}
fn user_data_root() -> PathBuf {
    if let Some(path) = std::env::var_os("SCRCPYFORGE_DATA_DIR") {
        return path.into();
    }
    #[cfg(target_os = "windows")]
    if let Some(path) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(path).join("ScrcpyForge");
    }
    #[cfg(target_os = "macos")]
    if let Some(path) = std::env::var_os("HOME") {
        return PathBuf::from(path).join("Library/Application Support/ScrcpyForge");
    }
    if let Some(path) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(path).join("scrcpyforge");
    }
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|path| path.join(".local/share/scrcpyforge"))
        .unwrap_or_else(|| PathBuf::from("scrcpyforge-data"))
}
fn capture_preferences_path() -> PathBuf {
    user_data_root().join("capture-profiles.json")
}
fn default_capture_profile_path() -> PathBuf {
    user_data_root().join("default-capture-profile.json")
}
fn scripts_dir() -> PathBuf {
    data_dir("SCRCPYFORGE_SCRIPTS_DIR", "scripts")
}
fn templates_dir() -> PathBuf {
    data_dir("SCRCPYFORGE_TEMPLATES_DIR", "templates")
}

fn state_etag(snapshot: &StateSnapshot) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    snapshot.excluded_transports.hash(&mut hasher);
    for device in &snapshot.devices {
        device.serial.hash(&mut hasher);
        device.device_id.hash(&mut hasher);
        device.aliases.hash(&mut hasher);
        device.state.hash(&mut hasher);
        device.product.hash(&mut hasher);
        device.model.hash(&mut hasher);
        device.transport_id.hash(&mut hasher);
        device.wireless.hash(&mut hasher);
    }
    for session in &snapshot.sessions {
        session.serial.hash(&mut hasher);
        session.device_id.hash(&mut hasher);
        session.session_id.hash(&mut hasher);
        session.activity_state.hash(&mut hasher);
        session.script_active.hash(&mut hasher);
        session.script_generation.hash(&mut hasher);
        session.capture.hash(&mut hasher);
        session.preview_profile.hash(&mut hasher);
        session.preview_mode.hash(&mut hasher);
        session.frame_width.hash(&mut hasher);
        session.frame_height.hash(&mut hasher);
        session.video_codec.hash(&mut hasher);
        session.requested_screen_power.hash(&mut hasher);
    }
    for run in &snapshot.runs {
        run.run_id.hash(&mut hasher);
        run.serial.hash(&mut hasher);
        run.device_id.hash(&mut hasher);
        run.session_id.hash(&mut hasher);
        run.name.hash(&mut hasher);
        run.generation.hash(&mut hasher);
        run.running.hash(&mut hasher);
        run.stalled.hash(&mut hasher);
        run.error.hash(&mut hasher);
    }
    snapshot.scripts.hash(&mut hasher);
    snapshot.script_catalog_available.hash(&mut hasher);
    snapshot.default_capture_profile.hash(&mut hasher);
    snapshot.capture_preferences.hash(&mut hasher);
    format!("\"state-{:016x}\"", hasher.finish())
}

fn frame_etag(session_id: Uuid, frame_seq: u64) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    session_id.hash(&mut hasher);
    frame_seq.hash(&mut hasher);
    format!("\"frame-{:016x}\"", hasher.finish())
}

fn matches_etag(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .split(',')
                .map(str::trim)
                .map(|item| item.strip_prefix("W/").unwrap_or(item))
                .any(|item| item == "*" || item == etag)
        })
}
async fn run_script(
    State(s): State<AppState>,
    Json(body): Json<RunScriptRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let id = start_script(&s, body).await?;
    Ok((StatusCode::ACCEPTED, Json(RunResponse { run_id: id })))
}
async fn start_script(s: &AppState, body: RunScriptRequest) -> Result<Uuid, ApiError> {
    // Starting a script may require a capture handshake. Finish or roll back
    // that operation even if a frontend disconnects before the response.
    let state = s.clone();
    tokio::spawn(async move { start_script_inner(&state, body).await }).await?
}
async fn start_script_inner(s: &AppState, body: RunScriptRequest) -> Result<Uuid, ApiError> {
    use forge_core::session::options::SessionOptions;
    let RunScriptRequest {
        serial,
        source,
        name,
    } = body;
    validate_serial(&serial)?;
    if source.trim().is_empty() {
        return Err(ApiError::bad_request("script source must not be empty"));
    }
    if source.len() > MAX_SCRIPT_BYTES {
        return Err(ApiError::bad_request("script is too large"));
    }
    if let Some(value) = name.as_deref() {
        validate_script_name(value)?;
    }
    lua::validate_source(&source)
        .map_err(|error| ApiError::bad_request(format!("invalid Lua source: {error}")))?;
    let capture_size = script_capture::declared_size(&source)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let script_dir = name.as_deref().map(safe_script_dir).transpose()?;
    let device = s
        .manager
        .device(&serial)
        .await
        .filter(|device| device.state == forge_core::DeviceState::Device)
        .ok_or_else(|| ApiError::not_found("device is not online"))?;
    let device_id = device.key().to_owned();
    let _operation = s.script_ops.device(&device_id).await;
    let profile = match s
        .manager
        .session(&device_id)
        .await
        .map(|session| session.capture.profile)
        .or_else(|| s.manager.capture_preference(&device_id))
    {
        Some(profile) => profile,
        None => s.manager.default_capture_profile()?,
    };
    let options = SessionOptions::for_script(profile, capture_size)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    // Only a validated replacement can stop the current run. Prepare the
    // requested capture before evaluating Lua or attaching its frame worker.
    stop_script_for_device(s, &device_id).await;
    s.session_autostart_blocked.lock().await.remove(&device_id);
    let session = s
        .manager
        .replace_capture_session(device_id.clone(), options)
        .await?;
    let serial = session.serial.clone();
    let session_id = session.id;
    let generation = session.frames.begin_script();
    let (run, frames) = lua::run_frames(
        source,
        script_dir,
        session.clone(),
        generation,
        s.manager.event_sender(),
    );
    if !session
        .frames
        .attach_script_for_generation(frames, generation)
    {
        run.cancel();
        session.frames.detach_script_if(generation);
        return Err(ApiError::conflict("script was superseded before attach"));
    }
    if session.frames.script_generation() != generation {
        run.cancel();
        session.frames.detach_script_if(generation);
        return Err(ApiError::conflict("script was superseded during start"));
    }
    let id = run.id;
    let mut scripts = s.scripts.lock().await;
    if session.frames.script_generation() != generation || !session.is_alive() {
        drop(scripts);
        run.cancel();
        session.frames.detach_script_if(generation);
        return Err(ApiError::conflict(
            "script was superseded during registration",
        ));
    }
    let replaced = scripts
        .iter()
        .filter_map(|(run_id, active)| (active.device_id == device_id).then_some(*run_id))
        .collect::<Vec<_>>();
    let replaced = replaced
        .into_iter()
        .filter_map(|run_id| scripts.remove(&run_id))
        .collect::<Vec<_>>();
    scripts.insert(
        id,
        ActiveRun {
            run,
            serial,
            device_id: device_id.clone(),
            session_id,
            name,
            generation,
            finished_at: None,
        },
    );
    drop(scripts);
    for active in replaced {
        active.run.cancel();
    }
    let _ = s
        .manager
        .event_sender()
        .send(forge_core::ForgeEvent::SessionChanged { device_id });
    Ok(id)
}
async fn stop_script(
    State(s): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let key = s
        .scripts
        .lock()
        .await
        .get(&id)
        .map(|active| active.device_id.clone())
        .ok_or_else(|| ApiError::not_found("script run not found"))?;
    let _operation = s.script_ops.device(&key).await;
    let active = s.scripts.lock().await.remove(&id);
    if let Some(active) = active {
        active.run.cancel();
        if let Some(session) = s
            .manager
            .session(&active.device_id)
            .await
            .filter(|session| session.id == active.session_id)
        {
            session.frames.detach_script_if(active.generation);
        }
        let _ = s
            .manager
            .event_sender()
            .send(forge_core::ForgeEvent::SessionChanged {
                device_id: active.device_id,
            });
        Ok(StatusCode::ACCEPTED)
    } else {
        Err(ApiError::not_found("script run not found"))
    }
}
async fn stop_device_script(
    State(s): State<AppState>,
    Path(serial): Path<String>,
) -> Result<StatusCode, ApiError> {
    validate_serial(&serial)?;
    let key = s
        .manager
        .device(&serial)
        .await
        .map(|d| d.key().to_owned())
        .ok_or_else(|| ApiError::not_found("device not found or ambiguous"))?;
    let _operation = s.script_ops.device(&key).await;
    if stop_script_for_device(&s, &key).await {
        Ok(StatusCode::ACCEPTED)
    } else {
        Err(ApiError::not_found("script run not found for device"))
    }
}
async fn stop_script_for_device(s: &AppState, device_id: &str) -> bool {
    let mut scripts = s.scripts.lock().await;
    let ids = scripts
        .iter()
        .filter_map(|(id, active)| (active.device_id == device_id).then_some(*id))
        .collect::<Vec<_>>();
    let active = ids
        .into_iter()
        .filter_map(|id| scripts.remove(&id))
        .collect::<Vec<_>>();
    drop(scripts);
    if active.is_empty() {
        return false;
    }
    for item in &active {
        item.run.cancel();
    }
    if let Some(session) = s.manager.session(device_id).await {
        for item in &active {
            if item.session_id == session.id {
                session.frames.detach_script_if(item.generation);
            }
        }
    }
    let _ = s
        .manager
        .event_sender()
        .send(forge_core::ForgeEvent::SessionChanged {
            device_id: device_id.to_owned(),
        });
    true
}

async fn events(
    ws: WebSocketUpgrade,
    State(s): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    let permit = s
        .ws_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy("event connection limit reached"))?;
    let shutdown = s.shutdown.subscribe();
    Ok(ws
        .max_message_size(64 * 1024)
        .max_frame_size(64 * 1024)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            event_socket(socket, s.manager.subscribe(), shutdown).await;
        }))
}
async fn event_socket(
    mut socket: WebSocket,
    mut rx: tokio::sync::broadcast::Receiver<forge_core::ForgeEvent>,
    mut shutdown: tokio::sync::broadcast::Receiver<()>,
) {
    let mut heartbeat = tokio::time::interval(Duration::from_secs(30));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = shutdown.recv() => break,
            incoming = socket.recv() => match incoming { None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break, _ => {} },
            _ = heartbeat.tick() => {
                let send = tokio::time::timeout(
                    Duration::from_secs(5),
                    socket.send(Message::Ping(Bytes::new())),
                ).await;
                if !matches!(send, Ok(Ok(()))) { break }
            }
            result = rx.recv() => match result {
                Ok(event) => {
                    let Ok(payload) = serde_json::to_string(&event) else {
                        tracing::warn!("failed to serialize forge event");
                        break;
                    };
                    if payload.len() > 64 * 1024 {
                        tracing::warn!(bytes = payload.len(), "event payload exceeds size limit");
                        continue;
                    }
                    let send = tokio::time::timeout(
                        Duration::from_secs(5),
                        socket.send(Message::Text(payload.into())),
                    )
                    .await;
                    if !matches!(send, Ok(Ok(()))) {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    }
}
async fn shutdown_signal(
    mut requested: tokio::sync::broadcast::Receiver<()>,
    notify: tokio::sync::broadcast::Sender<()>,
) {
    tokio::select! {
        _ = tokio::signal::ctrl_c() => { let _ = notify.send(()); },
        _ = requested.recv() => {},
    }
}

struct ApiError {
    error: anyhow::Error,
    status: StatusCode,
    code: &'static str,
}

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self {
            error: anyhow::Error::msg(message.into()),
            status: StatusCode::BAD_REQUEST,
            code: "invalid_request",
        }
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self {
            error: anyhow::Error::msg(message.into()),
            status: StatusCode::CONFLICT,
            code: "conflict",
        }
    }

    fn busy(message: impl Into<String>) -> Self {
        Self {
            error: anyhow::Error::msg(message.into()),
            status: StatusCode::TOO_MANY_REQUESTS,
            code: "busy",
        }
    }

    fn too_large(message: impl Into<String>) -> Self {
        Self {
            error: anyhow::Error::msg(message.into()),
            status: StatusCode::PAYLOAD_TOO_LARGE,
            code: "payload_too_large",
        }
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self {
            error: anyhow::Error::msg(message.into()),
            status: StatusCode::NOT_FOUND,
            code: "not_found",
        }
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self {
            error: anyhow::Error::msg(message.into()),
            status: StatusCode::FORBIDDEN,
            code: "forbidden",
        }
    }

    fn client_message(&self) -> String {
        if self.code == "internal_error" {
            "internal server error".to_owned()
        } else {
            self.error.to_string()
        }
    }
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(value: E) -> Self {
        let error: anyhow::Error = value.into();
        if error.is::<forge_core::session::InputNotDispatched>() {
            return Self {
                error,
                status: StatusCode::CONFLICT,
                code: "input_not_dispatched",
            };
        }
        Self {
            error,
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
        }
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.code == "internal_error" {
            tracing::error!(error = %self.error, "request failed");
        }
        let message = self.client_message();
        (
            self.status,
            Json(serde_json::json!({
                "error": {
                    "code": self.code,
                    "message": message
                }
            })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {

    use super::{frame_etag, loopback_authority, matches_etag, same_origin};
    use axum::http::{header, HeaderMap, HeaderValue};

    #[test]
    fn conditional_etags_accept_lists_and_wildcards() {
        let etag = frame_etag(uuid::Uuid::nil(), 42);
        let mut headers = HeaderMap::new();
        headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&format!("\"old\", {etag}")).unwrap(),
        );
        assert!(matches_etag(&headers, &etag));
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(matches_etag(&headers, &etag));
    }

    #[test]
    fn frame_etag_changes_only_when_frame_identity_changes() {
        let session = uuid::Uuid::new_v4();
        assert_eq!(frame_etag(session, 1), frame_etag(session, 1));
        assert_ne!(frame_etag(session, 1), frame_etag(session, 2));
        assert_ne!(frame_etag(session, 1), frame_etag(uuid::Uuid::new_v4(), 1));
    }

    #[test]
    fn local_mode_accepts_only_loopback_authorities() {
        assert!(loopback_authority("localhost:27180"));
        assert!(loopback_authority("127.0.0.1:27180"));
        assert!(loopback_authority("[::1]:27180"));
        assert!(!loopback_authority("example.invalid:27180"));
    }
    #[test]
    fn origin_guard_requires_exact_http_authority_match() {
        assert!(same_origin("http://127.0.0.1:27180", "127.0.0.1:27180"));
        assert!(!same_origin("http://127.0.0.1:27181", "127.0.0.1:27180"));
        assert!(!same_origin("null", "127.0.0.1:27180"));
        assert!(!same_origin("file://", "127.0.0.1:27180"));
    }
}

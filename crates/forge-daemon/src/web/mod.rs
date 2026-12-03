//! The built-in browser console. It reuses the daemon's device/session/script
//! operations and serves embedded assets, with no separate web process.
use crate::{
    capture_preferences, default_capture_profile_path, load_named, script_capture, ApiError,
    AppState,
};
use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use forge_core::session::options::{CaptureProfile, ScriptCaptureSize};
use serde::Deserialize;
use std::{convert::Infallible, time::Duration};
use tokio::sync::broadcast::error::RecvError;

mod control;
mod match_overlay;
mod templates;
mod video;
pub(crate) use match_overlay::PreviewTimelines;
pub(crate) use templates::Snapshots;

// Exact assets, also used by the LAN allowlist and public page bootstrap.
macro_rules! assets {
    ($($path:literal => ($mime:literal, $file:literal)),+ $(,)?) => {
        pub(crate) fn public_asset(path: &str) -> bool {
            matches!(path, $($path)|+)
        }
        fn asset_router() -> Router<AppState> {
            Router::new()$(.route($path, get(|| async {
                ([(header::CONTENT_TYPE, $mime),
                  (header::CACHE_CONTROL, "no-cache")],
                 include_str!(concat!("../../web/", $file)))
            })))+
        }
    }
}

assets! {
    "/" => ("text/html; charset=utf-8", "index.html"),
    "/web/app.css" => ("text/css; charset=utf-8", "app.css"),
    "/web/app.js" => ("text/javascript; charset=utf-8", "app.js"),
    "/web/api.js" => ("text/javascript; charset=utf-8", "api.js"),
    "/web/views.js" => ("text/javascript; charset=utf-8", "views.js"),
    "/web/preview.js" => ("text/javascript; charset=utf-8", "preview.js"),
    "/web/preview_stats.js" => ("text/javascript; charset=utf-8", "preview_stats.js"),
    "/web/direct_preview.js" => ("text/javascript; charset=utf-8", "direct_preview.js"),
    "/web/match_overlay.js" => ("text/javascript; charset=utf-8", "match_overlay.js"),
    "/web/workspace.js" => ("text/javascript; charset=utf-8", "workspace.js"),
    "/web/gallery.js" => ("text/javascript; charset=utf-8", "gallery.js"),
}

pub(crate) fn routes() -> Router<AppState> {
    asset_router()
        .route("/api/v2/web/events", get(events))
        .route(
            "/api/v2/web/devices/{serial}/video.mp4",
            get(video::direct_video),
        )
        .route(
            "/api/v2/web/devices/{serial}/matches",
            get(match_overlay::stream),
        )
        .route(
            "/api/v2/web/default-capture-profile",
            post(set_default_capture),
        )
        .route("/api/v2/web/scripts/{name}", get(script_details))
        .route(
            "/api/v2/web/devices/{serial}/control",
            post(control::control),
        )
        .route(
            "/api/v2/web/devices/{serial}/snapshot",
            post(templates::snapshot),
        )
        .route(
            "/api/v2/web/devices/{serial}/region",
            post(templates::save_snapshot_region),
        )
        .route(
            "/api/v2/web/snapshots/{id}",
            delete(templates::release_snapshot),
        )
        .route(
            "/api/v2/web/templates",
            get(templates::catalog).delete(templates::remove),
        )
        .route("/api/v2/web/templates/image", get(templates::image))
}

#[derive(Deserialize)]
struct DefaultCaptureRequest {
    profile: CaptureProfile,
}

async fn set_default_capture(
    State(s): State<AppState>,
    Json(body): Json<DefaultCaptureRequest>,
) -> Result<StatusCode, ApiError> {
    let _preferences = s.capture_preferences_ops.lock().await;
    let profile = body.profile;
    let manager = s.manager.clone();
    tokio::task::spawn_blocking(move || {
        capture_preferences::save_default(&default_capture_profile_path(), profile)?;
        manager.set_default_capture_profile(profile);
        Ok::<(), anyhow::Error>(())
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}

async fn script_details(Path(name): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let source = load_named(&name).await?;
    let size = script_capture::declared_size(&source)
        .map_err(|error| ApiError::bad_request(error.to_string()))?
        .map(|size| match size {
            ScriptCaptureSize::Native => "native".to_owned(),
            ScriptCaptureSize::ShortEdge(pixels) => format!("short_edge={pixels}"),
            ScriptCaptureSize::LongEdge(pixels) => format!("long_edge={pixels}"),
        });
    Ok(Json(serde_json::json!({
        "name": name,
        "capture_size": size,
    })))
}

/// A bearer-authorized HTTP stream for browsers, which cannot set an
/// Authorization header on native WebSockets. Each viewer subscribes directly
/// to the existing bounded broadcast channel; no event history, producer task
/// or serialization is added when no one is watching.
async fn events(State(s): State<AppState>) -> Result<Response, ApiError> {
    let permit = s
        .ws_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy("event connection limit reached"))?;
    let rx = s.manager.subscribe();
    let shutdown = s.shutdown.subscribe();
    let stream = futures_util::stream::unfold(
        (rx, shutdown, permit),
        |(mut rx, mut shutdown, permit)| async move {
            loop {
                let bytes = tokio::select! {
                    _ = shutdown.recv() => return None,
                    _ = tokio::time::sleep(Duration::from_secs(15)) => Bytes::from_static(b"\n"),
                    event = rx.recv() => match event {
                        Ok(event) => {
                            let Ok(mut payload) = serde_json::to_vec(&event) else { continue };
                            if payload.len() > 64 * 1024 {
                                continue
                            }
                            payload.push(b'\n');
                            Bytes::from(payload)
                        }
                        Err(RecvError::Lagged(_)) => Bytes::from_static(b"{\"type\":\"events_lagged\"}\n"),
                        Err(RecvError::Closed) => return None,
                    }
                };
                return Some((Ok::<_, Infallible>(bytes), (rx, shutdown, permit)));
            }
        },
    );
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap())
}

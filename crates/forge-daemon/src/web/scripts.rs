//! Named script metadata catalog and source endpoints for the built-in Web console.
//! Reading metadata/source works within the configured console allowlist; saving
//! script source is strictly limited to non-LAN (local loopback / strong-token) requests.
use crate::{
    cached_script_names, load_named, safe_script_dir, script_capture, ApiError, AppState,
    IsLanAccess, MAX_SCRIPT_BYTES,
};
use axum::{
    extract::{Extension, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use forge_core::session::options::ScriptCaptureSize;
use serde::{Deserialize, Serialize};
use std::{fs, time::UNIX_EPOCH};
use uuid::Uuid;

fn format_capture_size(size: Option<ScriptCaptureSize>) -> Option<String> {
    size.map(|size| match size {
        ScriptCaptureSize::Native => "native".to_owned(),
        ScriptCaptureSize::ShortEdge(pixels) => format!("short_edge={pixels}"),
        ScriptCaptureSize::LongEdge(pixels) => format!("long_edge={pixels}"),
    })
}

#[derive(Serialize)]
struct ScriptSummary {
    name: String,
    capture_size: Option<String>,
    bytes: u64,
    updated_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    invalid: Option<String>,
}

pub(super) async fn list_catalog(State(s): State<AppState>) -> Result<impl IntoResponse, ApiError> {
    let names = cached_script_names(&s).await?;
    let mut items = Vec::with_capacity(names.len());
    for name in names {
        let dir = match safe_script_dir(&name) {
            Ok(dir) => dir,
            Err(_) => continue,
        };
        let path = dir.join("script.lua");
        let (bytes, updated_ms) = tokio::fs::metadata(&path)
            .await
            .map(|meta| {
                let updated = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                (meta.len(), updated)
            })
            .unwrap_or((0, 0));
        match load_named(&name).await {
            Ok(source) => match script_capture::declared_size(&source) {
                Ok(size) => items.push(ScriptSummary {
                    name,
                    capture_size: format_capture_size(size),
                    bytes,
                    updated_ms,
                    invalid: None,
                }),
                Err(error) => items.push(ScriptSummary {
                    name,
                    capture_size: None,
                    bytes,
                    updated_ms,
                    invalid: Some(error.to_string()),
                }),
            },
            Err(error) => items.push(ScriptSummary {
                name,
                capture_size: None,
                bytes,
                updated_ms,
                invalid: Some(error.client_message()),
            }),
        }
    }
    Ok(Json(serde_json::json!({ "scripts": items })))
}

pub(super) async fn details(Path(name): Path<String>) -> Result<impl IntoResponse, ApiError> {
    let source = load_named(&name).await?;
    let size = script_capture::declared_size(&source)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    Ok(Json(serde_json::json!({
        "name": name,
        "capture_size": format_capture_size(size),
    })))
}

pub(super) async fn get_source(
    Path(name): Path<String>,
    lan: Option<Extension<IsLanAccess>>,
) -> Result<impl IntoResponse, ApiError> {
    let is_lan = lan.is_some_and(|Extension(v)| v.0);
    let source = load_named(&name).await?;
    let (capture_size, invalid) = match script_capture::declared_size(&source) {
        Ok(size) => (format_capture_size(size), None),
        Err(error) => (None, Some(error.to_string())),
    };
    Ok(Json(serde_json::json!({
        "name": name,
        "capture_size": capture_size,
        "invalid": invalid,
        "source": source,
        "writable": !is_lan,
    })))
}

#[derive(Deserialize)]
pub(super) struct SaveSourceRequest {
    source: String,
}

pub(super) async fn save_source(
    State(s): State<AppState>,
    Path(name): Path<String>,
    lan: Option<Extension<IsLanAccess>>,
    Json(body): Json<SaveSourceRequest>,
) -> Result<impl IntoResponse, ApiError> {
    if lan.is_some_and(|Extension(v)| v.0) {
        return Err(ApiError::forbidden(
            "saving script source is disabled over LAN web access",
        ));
    }
    if body.source.len() > MAX_SCRIPT_BYTES {
        return Err(ApiError::bad_request("script exceeds 512 KiB limit"));
    }
    let size = script_capture::declared_size(&body.source)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    let dir = safe_script_dir(&name)?;
    let target = dir.join("script.lua");
    if fs::symlink_metadata(&target)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(ApiError::bad_request(
            "script file may not be a symbolic link",
        ));
    }
    let source = body.source;
    tokio::task::spawn_blocking(move || {
        let temp = dir.join(format!(".script.tmp-{}.lua", Uuid::new_v4()));
        if let Err(error) = fs::write(&temp, source.as_bytes())
            .and_then(|_| fs::File::open(&temp).and_then(|file| file.sync_all()))
            .and_then(|_| fs::rename(&temp, &target))
        {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        Ok::<(), std::io::Error>(())
    })
    .await??;
    s.script_catalog.lock().await.refreshed = None;
    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "name": name,
            "capture_size": format_capture_size(size),
        })),
    ))
}

//! Template management and a short-lived frozen source frame. Templates are
//! cropped from the exact decoded frame shown when entering selection mode,
//! not from an arbitrary newer video frame when the user finally clicks Save.
use crate::{
    ensure_png_path, templates_dir, validate_serial, wait_for_latest_frame, write_region_png,
    ApiError, AppState, RegionRequest,
};
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use forge_core::video::VideoFrame;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Component, Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

const SNAPSHOT_TTL: Duration = Duration::from_secs(120);
const MAX_SNAPSHOTS: usize = 8;
// Account conservatively for I420 + cached RGB + JPEG. Only explicit template
// selections retain frames; ordinary preview requests do not use this store.
const MAX_SNAPSHOT_BYTES: u64 = 96 * 1024 * 1024;
const MAX_TEMPLATES: usize = 1024;
const MAX_SCAN_ENTRIES: usize = 8192;
const MAX_TEMPLATE_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone)]
struct Snapshot {
    session_id: Uuid,
    frame: Arc<VideoFrame>,
    expires: Instant,
}
impl Snapshot {
    fn bytes(&self) -> u64 {
        u64::from(self.frame.width) * u64::from(self.frame.height) * 6
    }
}

struct RetainedSnapshot {
    source: Snapshot,
    // Dropping the sender wakes and terminates its one-shot expiry task.
    _release: tokio::sync::oneshot::Sender<()>,
}

#[derive(Default)]
pub(crate) struct Snapshots {
    items: Mutex<HashMap<Uuid, RetainedSnapshot>>,
}
impl Snapshots {
    fn insert(
        self: &Arc<Self>,
        session_id: Uuid,
        frame: Arc<VideoFrame>,
    ) -> Result<Uuid, ApiError> {
        let snapshot = Snapshot {
            session_id,
            frame,
            expires: Instant::now() + SNAPSHOT_TTL,
        };
        if snapshot.bytes() > MAX_SNAPSHOT_BYTES {
            return Err(ApiError::too_large(
                "frame is too large for a frozen template snapshot",
            ));
        }
        let id = Uuid::new_v4();
        let (release, released) = tokio::sync::oneshot::channel();
        {
            let mut items = self.items.lock().unwrap();
            items.retain(|_, value| value.source.expires > Instant::now());
            if items.len() >= MAX_SNAPSHOTS
                || items.values().map(|item| item.source.bytes()).sum::<u64>() + snapshot.bytes()
                    > MAX_SNAPSHOT_BYTES
            {
                return Err(ApiError::busy(
                    "too many frozen snapshots; finish or cancel another selection",
                ));
            }
            items.insert(
                id,
                RetainedSnapshot {
                    source: snapshot,
                    _release: release,
                },
            );
        }
        // No periodic sweeper or background work when the web UI is unused.
        // An abandoned selection releases its bounded frame even if no later
        // request arrives. A Weak reference cannot keep the daemon alive.
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::select! {
                _ = released => {},
                _ = tokio::time::sleep(SNAPSHOT_TTL) => {
                    if let Some(store) = weak.upgrade() {
                        store.remove(id);
                    }
                }
            }
        });
        Ok(id)
    }

    fn get(&self, id: Uuid) -> Result<Snapshot, ApiError> {
        let mut items = self.items.lock().unwrap();
        items.retain(|_, value| value.source.expires > Instant::now());
        items
            .get(&id)
            .map(|item| item.source.clone())
            .ok_or_else(|| ApiError::conflict("template snapshot expired; capture a new image"))
    }

    fn remove(&self, id: Uuid) {
        self.items.lock().unwrap().remove(&id);
    }
}

#[derive(Deserialize)]
pub(super) struct SnapshotRequest {
    session_id: Uuid,
}

pub(super) async fn snapshot(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<SnapshotRequest>,
) -> Result<Response, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .filter(|session| session.is_alive())
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    if session.id != body.session_id {
        return Err(ApiError::conflict("capture session changed"));
    }
    let _lease = session.frames.acquire_frame_request();
    let frame = wait_for_latest_frame(&session).await?;
    let source = frame.clone();
    let jpg = tokio::task::spawn_blocking(move || source.jpeg()).await??;
    if jpg.len() > 8 * 1024 * 1024 {
        return Err(ApiError::too_large("encoded snapshot exceeds 8 MiB"));
    }
    if !session.is_alive() || !session.frames.frame_is_current(&frame) {
        return Err(ApiError::conflict(
            "video stream changed; capture a new snapshot",
        ));
    }
    let id = s.web_snapshots.insert(session.id, frame)?;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-scrcpyforge-snapshot-id", id.to_string())
        .header("x-scrcpyforge-session-id", session.id.to_string())
        .body(Body::from(jpg))
        .unwrap())
}

pub(super) async fn release_snapshot(
    State(s): State<AppState>,
    Path(id): Path<Uuid>,
) -> StatusCode {
    s.web_snapshots.remove(id);
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
pub(super) struct SaveSnapshotRequest {
    snapshot_id: Uuid,
    #[serde(default)]
    overwrite: bool,
    #[serde(flatten)]
    region: RegionRequest,
}

pub(super) async fn save_snapshot_region(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<SaveSnapshotRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    let device = s
        .manager
        .device(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("device not found"))?;
    let _operation = s.script_ops.device(device.key()).await;
    let session = s
        .manager
        .session(device.key())
        .await
        .filter(|session| session.is_alive())
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    let source = s.web_snapshots.get(body.snapshot_id)?;
    let region = body.region;
    if session.id != region.session_id || source.session_id != session.id {
        return Err(ApiError::conflict(
            "capture session changed; capture a new snapshot",
        ));
    }
    if (source.frame.width, source.frame.height) != (region.frame_width, region.frame_height) {
        return Err(ApiError::conflict(
            "selection dimensions do not match the frozen frame",
        ));
    }
    let root = templates_dir();
    let key = region
        .path
        .as_deref()
        .or(region.name.as_deref())
        .ok_or_else(|| ApiError::bad_request("template path is required"))?;
    let path = png_path(&root, key, true)?;
    let rect = (region.x1, region.y1, region.x2, region.y2);
    // This is the exact frozen source, so a suspended decoder or a newer
    // frame does not invalidate it. A replaced/stopped session still does.
    write_region_png(&session, &source.frame, &path, rect, false, body.overwrite).await?;
    s.web_snapshots.remove(body.snapshot_id);
    Ok(Json(serde_json::json!({
        "path": path.strip_prefix(&root).unwrap_or(&path),
        "region": [rect.0, rect.1, rect.2, rect.3],
    })))
}

fn png_path(root: &FsPath, value: &str, add_extension: bool) -> Result<PathBuf, ApiError> {
    if value.is_empty()
        || value.len() > 1024
        || value != value.trim()
        || value.contains('\\')
        || value.chars().any(char::is_control)
        || value
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.'))
        || FsPath::new(value)
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(ApiError::bad_request(
            "template must be a visible relative PNG path",
        ));
    }
    let mut path = root.join(value);
    if add_extension && path.extension().is_none() {
        path.set_extension("png");
    }
    if path.extension().and_then(|v| v.to_str()) != Some("png") {
        return Err(ApiError::bad_request("only PNG templates are supported"));
    }
    ensure_png_path(root, path)
}

pub(super) fn regular_png(root: &FsPath, key: &str) -> Result<(PathBuf, u64), ApiError> {
    let path = png_path(root, key, false)?;
    let metadata = fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ApiError::not_found("template not found")
        } else {
            error.into()
        }
    })?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(ApiError::bad_request("template must be a regular PNG file"));
    }
    if metadata.len() > MAX_TEMPLATE_BYTES {
        return Err(ApiError::too_large("template exceeds 16 MiB"));
    }
    Ok((path, metadata.len()))
}

fn dimensions(header: &[u8]) -> Result<(u32, u32), ApiError> {
    if header.len() < 24 || &header[..16] != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" {
        return Err(ApiError::bad_request("invalid PNG template"));
    }
    let width = u32::from_be_bytes(header[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(header[20..24].try_into().unwrap());
    if width == 0 || height == 0 || width > 8192 || height > 8192 {
        return Err(ApiError::bad_request("invalid PNG dimensions"));
    }
    Ok((width, height))
}

fn png_dimensions(path: &FsPath) -> Result<(u32, u32), ApiError> {
    let mut header = [0u8; 24];
    fs::File::open(path)?
        .read_exact(&mut header)
        .map_err(|_| ApiError::bad_request("invalid PNG template"))?;
    dimensions(&header)
}

#[derive(Serialize)]
struct Template {
    path: String,
    width: u32,
    height: u32,
    bytes: u64,
}

#[derive(Serialize)]
struct Catalog {
    templates: Vec<Template>,
    truncated: bool,
}

fn list(root: &FsPath) -> Result<Catalog, ApiError> {
    if fs::symlink_metadata(root)?.file_type().is_symlink() {
        return Err(ApiError::bad_request(
            "template directory cannot be a symbolic link",
        ));
    }
    let mut templates = Vec::new();
    let mut pending = vec![root.to_owned()];
    let mut visited = 0;
    let mut truncated = false;
    'scan: while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir)? {
            visited += 1;
            if visited > MAX_SCAN_ENTRIES || templates.len() >= MAX_TEMPLATES {
                truncated = true;
                break 'scan;
            }
            let entry = entry?;
            let path = entry.path();
            let Some(key) = path.strip_prefix(root).ok().and_then(FsPath::to_str) else {
                continue;
            };
            if key
                .split(std::path::MAIN_SEPARATOR)
                .any(|part| part.starts_with('.'))
            {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if !file_type.is_file() || !key.ends_with(".png") {
                continue;
            }
            let key = key.replace(std::path::MAIN_SEPARATOR, "/");
            let Ok((path, bytes)) = regular_png(root, &key) else {
                continue;
            };
            let Ok((width, height)) = png_dimensions(&path) else {
                continue;
            };
            templates.push(Template {
                path: key,
                width,
                height,
                bytes,
            });
        }
    }
    templates.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(Catalog {
        templates,
        truncated,
    })
}

pub(super) async fn catalog() -> Result<impl IntoResponse, ApiError> {
    Ok(Json(
        tokio::task::spawn_blocking(|| list(&templates_dir())).await??,
    ))
}

#[derive(Deserialize)]
pub(super) struct TemplatePath {
    path: String,
}

pub(super) async fn image(Query(query): Query<TemplatePath>) -> Result<Response, ApiError> {
    let bytes = tokio::task::spawn_blocking(move || {
        let (path, len) = regular_png(&templates_dir(), &query.path)?;
        let mut bytes = Vec::with_capacity(len as usize);
        fs::File::open(path)?
            .take(MAX_TEMPLATE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_TEMPLATE_BYTES {
            return Err(ApiError::too_large("template exceeds 16 MiB"));
        }
        dimensions(&bytes)?;
        Ok::<_, ApiError>(bytes)
    })
    .await??;
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::CACHE_CONTROL, "private, no-store")
        .body(Body::from(bytes))
        .unwrap())
}

pub(super) async fn remove(Query(query): Query<TemplatePath>) -> Result<StatusCode, ApiError> {
    tokio::task::spawn_blocking(move || {
        let (path, _) = regular_png(&templates_dir(), &query.path)?;
        png_dimensions(&path)?;
        fs::remove_file(path)?;
        Ok::<_, ApiError>(())
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates_dir;

    #[tokio::test]
    async fn frozen_frames_are_bounded_and_explicitly_released() {
        let store = Arc::new(Snapshots::default());
        let session = Uuid::new_v4();
        let source = Arc::new(VideoFrame::new_i420(2, 2, vec![0; 6], 0));
        let id = store.insert(session, source.clone()).ok().unwrap();
        assert_eq!(store.get(id).ok().unwrap().session_id, session);
        assert!(Arc::ptr_eq(&store.get(id).ok().unwrap().frame, &source));
        for _ in 1..MAX_SNAPSHOTS {
            assert!(store.insert(session, source.clone()).is_ok());
        }
        assert!(store.insert(session, source.clone()).is_err());
        store.remove(id);
        assert!(store.get(id).is_err());
        assert!(store.insert(session, source).is_ok());
    }

    #[test]
    fn template_catalog_rejects_hidden_traversal_and_symlinks() {
        let root = std::env::temp_dir().join(format!("sf-web-templates-{}", Uuid::new_v4()));
        assert_ne!(root, templates_dir());
        fs::create_dir_all(root.join("nested")).unwrap();
        let mut header = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        header.extend(12u32.to_be_bytes());
        header.extend(7u32.to_be_bytes());
        fs::write(root.join("nested/fixture.png"), &header).unwrap();
        fs::write(root.join(".tmp.png"), &header).unwrap();
        fs::write(root.join("invalid.png"), b"not an image").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("nested/fixture.png"), root.join("alias.png"))
            .unwrap();
        let result = list(&root).ok().unwrap();
        assert_eq!(result.templates.len(), 1);
        assert_eq!(result.templates[0].path, "nested/fixture.png");
        assert_eq!(
            (result.templates[0].width, result.templates[0].height),
            (12, 7)
        );
        for invalid in [
            "../escape.png",
            "/tmp/out.png",
            "nested/../out.png",
            ".tmp.png",
            "nested\\fixture.png",
            "invalid.txt",
        ] {
            assert!(png_path(&root, invalid, false).is_err(), "{invalid}");
        }
        #[cfg(unix)]
        assert!(regular_png(&root, "alias.png").is_err());
        fs::remove_dir_all(root).unwrap();
    }
}

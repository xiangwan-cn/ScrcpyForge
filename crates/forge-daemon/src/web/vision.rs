//! Read-only template test matching and per-device ROI memory inspection/reset
//! for the built-in Web console.
use crate::{
    safe_script_dir, templates_dir, validate_serial, wait_for_latest_frame, ApiError, AppState,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use forge_core::{cv, lua::vision_state_file_name, DeviceState};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path as FsPath, PathBuf},
    time::Instant,
};
use uuid::Uuid;

use super::templates;

const MAX_ROI_STATE_BYTES: u64 = 64 * 1024;

#[derive(Deserialize)]
pub(super) struct TestTemplateRequest {
    session_id: Uuid,
    path: String,
    #[serde(default = "default_threshold")]
    threshold: f32,
}

fn default_threshold() -> f32 {
    0.8
}

#[derive(Serialize)]
struct MatchBox {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

pub(super) async fn test_template(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<TestTemplateRequest>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    if !body.threshold.is_finite() || !(0.0..=1.0).contains(&body.threshold) {
        return Err(ApiError::bad_request("threshold must be between 0 and 1"));
    }
    let device = s
        .manager
        .device(&serial)
        .await
        .filter(|device| device.state == DeviceState::Device)
        .ok_or_else(|| ApiError::not_found("device not online"))?;
    let session = s
        .manager
        .session(device.key())
        .await
        .filter(|session| session.is_alive())
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    if session.id != body.session_id {
        return Err(ApiError::conflict(
            "capture session changed; refresh the selected device",
        ));
    }
    let (template_path, _) = templates::regular_png(&templates_dir(), &body.path)?;
    let _lease = session.frames.acquire_frame_request();
    let frame = wait_for_latest_frame(&session).await?;
    let frame_width = frame.width;
    let frame_height = frame.height;
    let threshold = body.threshold;
    let (best, elapsed_ms) = tokio::task::spawn_blocking(move || {
        let started = Instant::now();
        let best = cv::find(&frame, &template_path, 0.0, None)?;
        Ok::<_, anyhow::Error>((best, started.elapsed().as_secs_f64() * 1000.0))
    })
    .await??;

    let (found, confidence, matched_box) = match best {
        Some(m) => {
            let ok = m.confidence >= threshold;
            let x = (i64::from(m.x) - i64::from(m.width / 2)).clamp(0, i64::from(frame_width));
            let y = (i64::from(m.y) - i64::from(m.height / 2)).clamp(0, i64::from(frame_height));
            let right = (i64::from(m.x) - i64::from(m.width / 2) + i64::from(m.width))
                .clamp(x, i64::from(frame_width));
            let bottom = (i64::from(m.y) - i64::from(m.height / 2) + i64::from(m.height))
                .clamp(y, i64::from(frame_height));
            let bx = (right > x && bottom > y).then_some(MatchBox {
                x: x as i32,
                y: y as i32,
                width: (right - x) as u32,
                height: (bottom - y) as u32,
            });
            (ok, m.confidence.clamp(0.0, 1.0), bx)
        }
        None => (false, 0.0, None),
    };
    Ok(Json(serde_json::json!({
        "found": found,
        "threshold": threshold,
        "confidence": confidence,
        "box": matched_box,
        "frame_width": frame_width,
        "frame_height": frame_height,
        "elapsed_ms": (elapsed_ms * 10.0).round() / 10.0,
    })))
}

#[derive(Deserialize)]
pub(super) struct RoiQuery {
    script: String,
    #[serde(default)]
    identity: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct RoiEntry {
    identity: String,
    name: String,
    template: String,
    frame_width: u32,
    frame_height: u32,
    template_width: u32,
    template_height: u32,
    roi: [u32; 4],
}

fn unescape_state(value: &str) -> String {
    value
        .replace("%0D", "\r")
        .replace("%0A", "\n")
        .replace("%7C", "|")
        .replace("%25", "%")
}

fn escape_state(value: &str) -> String {
    value
        .replace('%', "%25")
        .replace('|', "%7C")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

fn parse_roi_state(content: &str) -> Vec<RoiEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line == "version=1" {
            continue;
        }
        let parts: Vec<&str> = line.splitn(9, '|').collect();
        if parts.len() != 9 {
            continue;
        }
        let identity = unescape_state(parts[0]);
        let (Ok(fw), Ok(fh), Ok(tw), Ok(th), Ok(x1), Ok(y1), Ok(x2), Ok(y2)) = (
            parts[1].parse::<u32>(),
            parts[2].parse::<u32>(),
            parts[3].parse::<u32>(),
            parts[4].parse::<u32>(),
            parts[5].parse::<u32>(),
            parts[6].parse::<u32>(),
            parts[7].parse::<u32>(),
            parts[8].parse::<u32>(),
        ) else {
            continue;
        };
        if identity.is_empty() || fw == 0 || fh == 0 || tw == 0 || th == 0 || x2 <= x1 || y2 <= y1 {
            continue;
        }
        let (name, template) = match identity.split_once('\t') {
            Some((n, t)) => (n.to_owned(), t.to_owned()),
            None => (identity.clone(), identity.clone()),
        };
        entries.push(RoiEntry {
            identity,
            name,
            template,
            frame_width: fw,
            frame_height: fh,
            template_width: tw,
            template_height: th,
            roi: [x1, y1, x2, y2],
        });
    }
    entries.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.template.cmp(&b.template))
    });
    entries
}

fn serialize_roi_state(entries: &[RoiEntry]) -> String {
    let mut out = String::from("version=1\n");
    for e in entries {
        out.push_str(&format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
            escape_state(&e.identity),
            e.frame_width,
            e.frame_height,
            e.template_width,
            e.template_height,
            e.roi[0],
            e.roi[1],
            e.roi[2],
            e.roi[3],
        ));
    }
    out
}

fn device_roi_paths(script_dir: &FsPath, device_id: &str, legacy: &[String]) -> Vec<PathBuf> {
    let mut keys = Vec::with_capacity(1 + legacy.len());
    keys.push(device_id.to_owned());
    for alias in legacy {
        if !keys.iter().any(|existing| existing == alias) {
            keys.push(alias.clone());
        }
    }
    keys.into_iter()
        .map(|k| script_dir.join(vision_state_file_name(&k)))
        .collect()
}

pub(super) async fn get_roi_state(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Query(query): Query<RoiQuery>,
) -> Result<impl IntoResponse, ApiError> {
    validate_serial(&serial)?;
    let device = s
        .manager
        .device(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("device not found"))?;
    let script_dir = safe_script_dir(&query.script)?;
    let device_id = device.key().to_owned();
    let mut legacy = device.aliases.clone();
    legacy.push(device.serial.clone());
    let script = query.script;
    let entries = tokio::task::spawn_blocking(move || {
        for path in device_roi_paths(&script_dir, &device_id, &legacy) {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_ROI_STATE_BYTES
            {
                continue;
            }
            if let Ok(content) = fs::read_to_string(&path) {
                return Ok::<_, std::io::Error>(parse_roi_state(&content));
            }
        }
        Ok::<_, std::io::Error>(Vec::new())
    })
    .await??;
    Ok(Json(serde_json::json!({
        "script": script,
        "device_id": device.key(),
        "entries": entries,
    })))
}

pub(super) async fn delete_roi_state(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Query(query): Query<RoiQuery>,
) -> Result<StatusCode, ApiError> {
    validate_serial(&serial)?;
    let device = s
        .manager
        .device(&serial)
        .await
        .ok_or_else(|| ApiError::not_found("device not found"))?;
    let script_dir = safe_script_dir(&query.script)?;
    let device_id = device.key().to_owned();
    let mut legacy = device.aliases.clone();
    legacy.push(device.serial.clone());
    let target_identity = query.identity;
    tokio::task::spawn_blocking(move || {
        let paths = device_roi_paths(&script_dir, &device_id, &legacy);
        for path in paths {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            match &target_identity {
                None => {
                    let _ = fs::remove_file(&path);
                }
                Some(identity) => {
                    if meta.len() > MAX_ROI_STATE_BYTES {
                        continue;
                    }
                    let Ok(content) = fs::read_to_string(&path) else {
                        continue;
                    };
                    let mut entries = parse_roi_state(&content);
                    let before = entries.len();
                    entries.retain(|e| &e.identity != identity);
                    if entries.len() == before {
                        continue;
                    }
                    if entries.is_empty() {
                        let _ = fs::remove_file(&path);
                    } else {
                        let serialized = serialize_roi_state(&entries);
                        let temp =
                            path.with_file_name(format!(".roi.tmp-{}.state", Uuid::new_v4()));
                        if fs::write(&temp, serialized.as_bytes())
                            .and_then(|_| fs::rename(&temp, &path))
                            .is_err()
                        {
                            let _ = fs::remove_file(&temp);
                        }
                    }
                }
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await??;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roi_state_roundtrip_preserves_escaped_identities() {
        let raw = "version=1\nbtn%7C1\tui/confirm%25.png|720|1600|100|40|120|900|320|1020\n";
        let parsed = parse_roi_state(raw);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "btn|1");
        assert_eq!(parsed[0].template, "ui/confirm%.png");
        assert_eq!(parsed[0].roi, [120, 900, 320, 1020]);
        let serialized = serialize_roi_state(&parsed);
        assert_eq!(parse_roi_state(&serialized), parsed);
    }
}

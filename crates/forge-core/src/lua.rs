use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::{
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
use mlua::{Error as LuaError, HookTriggers, Lua, LuaOptions, StdLib, Table, VmState};
use tokio::runtime::Handle;
use uuid::Uuid;

use crate::{
    adb::Adb,
    session::{
        input::{scoped_script_input, ScriptInputScope},
        match_overlay::MatchCollector,
        ScrcpySession,
    },
    video::VideoFrame,
    ForgeEvent, InputAction,
};

const MAX_TAP_RADIUS: u32 = 4096;
const MAX_LOG_BYTES: usize = 64 * 1024;
const MAX_TEMPLATES_PER_MATCH: usize = 64;
const VISION_STATE_FILE_PREFIX: &str = ".scrcpyforge-vision-roi";
const VISION_STATE_FILE_SUFFIX: &str = ".state";
const MAX_VISION_STATE_BYTES: u64 = 64 * 1024;

/// Construct the Lua runtime with only the libraries required by automation.
/// mlua's `ALL_SAFE` is safe for VM memory safety, but still exposes host I/O,
/// process control and package loading. Scripts received through the daemon are
/// untrusted input, so those capabilities must not exist in their globals.
fn new_lua() -> mlua::Result<Lua> {
    let lua = Lua::new_with(
        StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8,
        LuaOptions::default(),
    )?;
    let globals = lua.globals();
    for name in [
        "io", "os", "package", "debug", "ffi", "require", "dofile", "loadfile",
    ] {
        globals.set(name, mlua::Value::Nil)?;
    }
    Ok(lua)
}

pub struct LuaRun {
    pub id: Uuid,
    cancelled: Arc<AtomicBool>,
    cancel_wakeup: Arc<tokio::sync::Notify>,
    finished: Arc<AtomicBool>,
    processing: Arc<AtomicBool>,
    last_progress: Arc<std::sync::Mutex<Instant>>,
    error: Arc<std::sync::Mutex<Option<String>>>,
}

/// Parse Lua source with the same restricted runtime used for execution. This
/// is deliberately syntax-only: globals and host calls are resolved only when
/// a validated run is attached to a session.
pub fn validate_source(source: &str) -> Result<()> {
    let lua = new_lua()?;
    lua.set_memory_limit(64 * 1024 * 1024)?;
    lua.load(source).into_function()?;
    Ok(())
}
impl LuaRun {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel_wakeup.notify_one();
    }
    pub fn is_running(&self) -> bool {
        !self.finished.load(Ordering::Relaxed)
    }
    /// True only when a frame callback has remained inside Lua/native vision for
    /// several seconds. Waiting for a new (possibly static-screen) frame is not a stall.
    pub fn is_stalled(&self) -> bool {
        self.is_running()
            && self.processing.load(Ordering::Relaxed)
            && self.last_progress.lock().unwrap().elapsed() > Duration::from_secs(3)
    }
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}
impl Drop for LuaRun {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn run(
    source: String,
    serial: String,
    events: tokio::sync::broadcast::Sender<ForgeEvent>,
) -> LuaRun {
    let id = Uuid::new_v4();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_wakeup = Arc::new(tokio::sync::Notify::new());
    let finished = Arc::new(AtomicBool::new(false));
    let error = Arc::new(std::sync::Mutex::new(None));
    let error_out = error.clone();
    let done = finished.clone();
    let token = cancelled.clone();
    let runtime = Handle::current();
    std::thread::spawn(move || {
        let _ = events.send(ForgeEvent::ScriptStarted {
            run_id: id,
            serial: serial.clone(),
        });
        let result = execute(&source, &serial, id, token, events.clone(), runtime);
        let message = result.err().map(|e| e.to_string());
        *error_out.lock().unwrap() = message.clone();
        let _ = events.send(ForgeEvent::ScriptStopped {
            run_id: id,
            error: message,
        });
        done.store(true, Ordering::Relaxed);
    });
    LuaRun {
        id,
        cancelled,
        cancel_wakeup,
        finished,
        processing: Arc::new(AtomicBool::new(false)),
        last_progress: Arc::new(std::sync::Mutex::new(Instant::now())),
        error,
    }
}

/// Start a latency-first frame-driven Lua script for an already allocated
/// generation. While Lua processes a frame, newer frames replace the pending
/// slot so the next callback is always current.
pub fn run_frames(
    source: String,
    script_dir: Option<PathBuf>,
    session: Arc<ScrcpySession>,
    generation: u64,
    events: tokio::sync::broadcast::Sender<ForgeEvent>,
) -> (LuaRun, tokio::sync::watch::Sender<Option<Arc<VideoFrame>>>) {
    let serial = session.serial.clone();
    let id = Uuid::new_v4();
    let cancelled = Arc::new(AtomicBool::new(false));
    let token = cancelled.clone();
    let cancel_wakeup = Arc::new(tokio::sync::Notify::new());
    let cancel_wakeup_out = cancel_wakeup.clone();
    let finished = Arc::new(AtomicBool::new(false));
    let done = finished.clone();
    let processing = Arc::new(AtomicBool::new(false));
    let processing_out = processing.clone();
    let last_progress = Arc::new(std::sync::Mutex::new(Instant::now()));
    let progress_out = last_progress.clone();
    let error = Arc::new(std::sync::Mutex::new(None));
    let error_out = error.clone();
    let (tx, mut rx) = tokio::sync::watch::channel::<Option<Arc<VideoFrame>>>(None);
    let rescan_interval_ms = Arc::new(AtomicU64::new(0));
    let rescan_interval_out = rescan_interval_ms.clone();
    let runtime = Handle::current();
    std::thread::spawn(move || {
        let _ = events.send(ForgeEvent::ScriptStarted {
            run_id: id,
            serial: serial.clone(),
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            let lua = new_lua()?;
            let deadline = Arc::new(std::sync::Mutex::new(None));
            install_limits(&lua, token.clone(), Some(deadline.clone()))?;
            let forge = lua.create_table()?;
            forge.set(
                "_set_rescan_interval_ms",
                lua.create_function(move |_, millis: Option<u64>| {
                    let millis = millis.unwrap_or(0);
                    let interval = if millis == 0 {
                        0
                    } else {
                        millis.clamp(50, 60_000)
                    };
                    // Multiple vision engines share one frame worker. Keep
                    // the shortest requested wake-up so registering a second
                    // engine can never make an existing static-screen rescan
                    // less responsive.
                    if interval != 0 {
                        let mut current = rescan_interval_out.load(Ordering::Acquire);
                        loop {
                            if current != 0 && current <= interval {
                                break;
                            }
                            match rescan_interval_out.compare_exchange_weak(
                                current,
                                interval,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            ) {
                                Ok(_) => break,
                                Err(next) => current = next,
                            }
                        }
                    }
                    Ok(())
                })?,
            )?;
            forge.set(
                "serial",
                lua.create_function({
                    let serial = serial.clone();
                    move |_, ()| Ok(serial.clone())
                })?,
            )?;
            let clock = std::time::Instant::now();
            forge.set(
                "monotonic_ms",
                lua.create_function(move |_, ()| Ok(clock.elapsed().as_secs_f64() * 1000.0))?,
            )?;
            let frame_root = script_dir.clone();
            add_script_paths(&lua, &forge, script_dir)?;
            if frame_root.is_some() {
                let load_root = frame_root.clone();
                // Unverified transport identities are connection-scoped. Use
                // the historical route key until a verified physical ID exists,
                // so later verification can still migrate learned regions.
                let state_key = if session.device_id.starts_with("sf-link-") {
                    serial.clone()
                } else {
                    session.device_id.clone()
                };
                let load_id = state_key.clone();
                let mut legacy_keys = vec![serial.clone()];
                legacy_keys.extend(session.aliases.iter().cloned());
                forge.set(
                    "_vision_state_load",
                    lua.create_function(move |_, ()| {
                        read_device_vision_state(&load_root, &load_id, &legacy_keys)
                    })?,
                )?;
                let save_root = frame_root.clone();
                let save_serial = state_key;
                forge.set(
                    "_vision_state_save",
                    lua.create_function(move |_, content: String| {
                        write_vision_state(&save_root, &save_serial, &content)
                    })?,
                )?;
            }
            forge.set(
                "log",
                lua.create_function({
                    let events = events.clone();
                    move |_, message: String| {
                        if message.len() > MAX_LOG_BYTES {
                            return Err(LuaError::RuntimeError(
                                "log message must be at most 65536 bytes".into(),
                            ));
                        }
                        let _ = events.send(ForgeEvent::ScriptLog {
                            run_id: id,
                            message,
                        });
                        Ok(())
                    }
                })?,
            )?;
            for (name, value) in [
                ("KEY_BACK", 4),
                ("KEY_HOME", 3),
                ("KEY_ENTER", 66),
                ("KEY_POWER", 26),
                ("KEY_VOLUME_UP", 24),
                ("KEY_VOLUME_DOWN", 25),
                ("KEY_MENU", 82),
            ] {
                forge.set(name, value)?
            }
            forge.set("device_name", session.device_name.clone())?;
            add_wait(&lua, &forge, token.clone())?;
            let callback_epoch = Arc::new(AtomicU64::new(0));
            add_session_calls(
                &lua,
                &forge,
                session.clone(),
                LuaInputContext {
                    runtime: runtime.clone(),
                    cancelled: token.clone(),
                    cancel_wakeup: cancel_wakeup_out.clone(),
                    generation,
                    callback_epoch: callback_epoch.clone(),
                },
            )?;
            lua.globals().set("forge", forge)?;
            lua.load(include_str!("lua_vision.lua"))
                .set_name("scrcpyforge.vision")
                .exec()?;
            lua.load(&source).set_name("frame_automation").exec()?;
            let callback: mlua::Function = lua
                .globals()
                .get("on_frame")
                .map_err(|_| anyhow::anyhow!("Lua script must define on_frame(frame)"))?;
            let current = Arc::new(std::sync::RwLock::new(None));
            let matches = Arc::new(MatchCollector::new(session.frames.clone(), generation));
            let table = create_frame_table(&lua, current.clone(), frame_root, matches.clone())?;
            let mut first = true;
            let mut last_frame_seq = None;
            loop {
                if token.load(Ordering::Acquire) {
                    break;
                }
                // A static screen normally produces no packet. Wait for a new
                // frame or cancellation without invoking Lua. A script
                // may opt into explicit static-screen rescans through the
                // declarative vision configuration.
                // With no static-screen rescan, cancellation is delivered by
                // Notify instead of a periodic timer; it must not call Lua on
                // the same frame. Classify a rescan by the actual claimed
                // frame identity, not which branch of select! won.
                let ready = if first {
                    first = false;
                    true
                } else {
                    let interval_ms = rescan_interval_ms.load(Ordering::Acquire);
                    runtime.block_on(async {
                        if interval_ms == 0 {
                            tokio::select! {
                                changed = rx.changed() => changed.is_ok(),
                                _ = cancel_wakeup_out.notified() => false,
                            }
                        } else {
                            tokio::select! {
                                changed = rx.changed() => changed.is_ok(),
                                _ = tokio::time::sleep(Duration::from_millis(interval_ms)) => true,
                                _ = cancel_wakeup_out.notified() => false,
                            }
                        }
                    })
                };
                if !ready {
                    break;
                }
                ensure_running(&token)?;
                let Some(frame) = session.frames.take_script_frame(generation, &mut rx) else {
                    // A None publication invalidates the old reference
                    // chain. Never fall back to the last actionable image.
                    last_frame_seq = None;
                    *current.write().unwrap() = None;
                    callback_epoch.store(0, Ordering::Release);
                    continue;
                };
                let rescan = last_frame_seq == Some(frame.frame_seq);
                last_frame_seq = Some(frame.frame_seq);
                callback_epoch.store(frame.video_epoch, Ordering::Release);
                *current.write().unwrap() = Some(frame.clone());
                table.set("width", frame.width)?;
                table.set("height", frame.height)?;
                table.set("pts_us", frame.presentation_time_us)?;
                table.set("frame_seq", frame.frame_seq)?;
                table.set("video_epoch", frame.video_epoch)?;
                table.set("rescan", rescan)?;
                table.set("rescan_reason", if rescan { "timer" } else { "frame" })?;
                table.set("scene_signature", frame.luma_signature()?)?;
                let started = Instant::now();
                *progress_out.lock().unwrap() = started;
                *deadline.lock().unwrap() = Some(started + Duration::from_secs(5));
                processing_out.store(true, Ordering::Relaxed);
                matches.begin();
                let callback_result = callback.call::<()>(table.clone());
                matches.finish(&frame);
                processing_out.store(false, Ordering::Relaxed);
                *deadline.lock().unwrap() = None;
                *progress_out.lock().unwrap() = Instant::now();
                callback_result?;
                session.frames.record_script_for_generation(
                    started.elapsed(),
                    frame.frame_seq,
                    rescan,
                    generation,
                );
            }
            Ok(())
        }));
        let result = result.unwrap_or_else(|panic| {
            Err(anyhow::anyhow!(
                "Lua worker panicked: {}",
                if let Some(v) = panic.downcast_ref::<&str>() {
                    *v
                } else if let Some(v) = panic.downcast_ref::<String>() {
                    v.as_str()
                } else {
                    "unknown panic"
                }
            ))
        });
        // A script may finish because its source/callback failed, rather than
        // through the daemon's explicit stop endpoint. Detach only this run's
        // sender so a newer generation is never cleared by an old worker.
        session.frames.detach_script_if(generation);
        let message = result.err().map(|e| e.to_string());
        if let Some(ref value) = message {
            tracing::warn!(run_id=%id,error=%value,"Lua frame script stopped")
        }
        *error_out.lock().unwrap() = message.clone();
        let _ = events.send(ForgeEvent::ScriptStopped {
            run_id: id,
            error: message,
        });
        done.store(true, Ordering::Relaxed);
    });
    (
        LuaRun {
            id,
            cancelled,
            cancel_wakeup,
            finished,
            processing,
            last_progress,
            error,
        },
        tx,
    )
}

fn parse_roi(roi: Option<Table>) -> mlua::Result<Option<(u32, u32, u32, u32)>> {
    roi.map(|v| Ok((v.get(1)?, v.get(2)?, v.get(3)?, v.get(4)?)))
        .transpose()
}
fn match_table(lua: &Lua, m: &crate::cv::Match) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("x", m.x)?;
    t.set("y", m.y)?;
    t.set("w", m.width)?;
    t.set("h", m.height)?;
    t.set("confidence", m.confidence)?;
    Ok(t)
}
type CurrentFrame = Arc<std::sync::RwLock<Option<Arc<VideoFrame>>>>;
fn current_frame(value: &CurrentFrame) -> mlua::Result<Arc<VideoFrame>> {
    value
        .read()
        .unwrap()
        .clone()
        .ok_or_else(|| LuaError::RuntimeError("frame unavailable".into()))
}

fn frame_asset_path(root: &Option<PathBuf>, value: &str) -> mlua::Result<PathBuf> {
    let Some(root) = root.as_ref() else {
        return Err(LuaError::RuntimeError(
            "frame file operations require a named script asset path".into(),
        ));
    };
    let path = Path::new(value);
    let resolved = if path.is_absolute() {
        if !path.starts_with(root) {
            return Err(LuaError::RuntimeError(
                "absolute frame path must stay inside the script directory".into(),
            ));
        }
        path.to_owned()
    } else {
        if path.as_os_str().is_empty()
            || path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(LuaError::RuntimeError(
                "frame path must be relative to the script directory".into(),
            ));
        }
        root.join(path)
    };
    if resolved
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::Prefix(_)))
    {
        return Err(LuaError::RuntimeError(
            "frame path must be relative to the script directory".into(),
        ));
    }
    let root_canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    if let Ok(metadata) = std::fs::symlink_metadata(&resolved) {
        if metadata.file_type().is_symlink() {
            return Err(LuaError::RuntimeError(
                "symbolic-link frame paths are not allowed".into(),
            ));
        }
    }
    if resolved.exists() {
        let canonical = std::fs::canonicalize(&resolved).map_err(LuaError::external)?;
        if !canonical.starts_with(&root_canonical) {
            return Err(LuaError::RuntimeError(
                "frame path resolves outside the script directory".into(),
            ));
        }
    } else if let Some(parent) = resolved.parent() {
        let canonical_parent = std::fs::canonicalize(parent).map_err(LuaError::external)?;
        if !canonical_parent.starts_with(&root_canonical) {
            return Err(LuaError::RuntimeError(
                "frame path resolves outside the script directory".into(),
            ));
        }
    }
    Ok(resolved)
}

pub fn vision_state_file_name(serial: &str) -> String {
    // Keep the device component deterministic and filesystem-safe. The short
    // readable prefix helps identify files during troubleshooting, while the
    // hash keeps the name bounded even if a transport supplies a long serial.
    let mut hash = 0xcbf29ce484222325_u64;
    let mut prefix = String::new();
    for byte in serial.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
        if prefix.len() < 48 {
            use std::fmt::Write;
            let _ = write!(prefix, "{byte:02x}");
        }
    }
    format!("{VISION_STATE_FILE_PREFIX}.{prefix}-{hash:016x}{VISION_STATE_FILE_SUFFIX}")
}

fn vision_state_path(root: &Option<PathBuf>, serial: &str) -> mlua::Result<PathBuf> {
    frame_asset_path(root, &vision_state_file_name(serial))
}

fn read_vision_state(root: &Option<PathBuf>, serial: &str) -> mlua::Result<Option<String>> {
    let path = vision_state_path(root, serial)?;
    let metadata = match std::fs::metadata(&path) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(LuaError::external(error)),
    };
    if metadata.len() > MAX_VISION_STATE_BYTES {
        return Err(LuaError::RuntimeError(
            "vision state file exceeds 64 KiB".into(),
        ));
    }
    std::fs::read_to_string(path)
        .map(Some)
        .map_err(LuaError::external)
}

/// Preserve learned regions across transport changes. Existing serial-keyed
/// files remain untouched and can seed the stable physical-device file.
fn read_device_vision_state(
    root: &Option<PathBuf>,
    device_id: &str,
    legacy: &[String],
) -> mlua::Result<Option<String>> {
    if let Some(value) = read_vision_state(root, device_id)? {
        return Ok(Some(value));
    }
    for serial in legacy.iter().filter(|serial| serial.as_str() != device_id) {
        if let Some(value) = read_vision_state(root, serial)? {
            write_vision_state(root, device_id, &value)?;
            return Ok(Some(value));
        }
    }
    Ok(None)
}

fn write_vision_state(root: &Option<PathBuf>, serial: &str, content: &str) -> mlua::Result<()> {
    if content.len() as u64 > MAX_VISION_STATE_BYTES {
        return Err(LuaError::RuntimeError(
            "vision state file exceeds 64 KiB".into(),
        ));
    }
    let path = vision_state_path(root, serial)?;
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("vision-state");
    let temporary = path.with_file_name(format!(".{stem}.tmp-{}.state", Uuid::new_v4()));
    if let Err(error) = std::fs::write(&temporary, content.as_bytes())
        .and_then(|_| std::fs::File::open(&temporary).and_then(|file| file.sync_all()))
        .and_then(|_| std::fs::rename(&temporary, &path))
    {
        let _ = std::fs::remove_file(&temporary);
        return Err(LuaError::external(error));
    }
    Ok(())
}

fn create_frame_table(
    lua: &Lua,
    current: CurrentFrame,
    script_dir: Option<PathBuf>,
    matches: Arc<MatchCollector>,
) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set(
        "pixel",
        lua.create_function({
            let c = current.clone();
            move |_, (_, x, y): (Table, u32, u32)| {
                let f = current_frame(&c)?;
                if x >= f.width || y >= f.height {
                    return Err(LuaError::RuntimeError("pixel out of bounds".into()));
                }
                let (r, g, b) = f.pixel_rgb(x, y).map_err(LuaError::external)?;
                Ok((r, g, b, 255u8))
            }
        })?,
    )?;
    for (name, mode) in [
        ("find", 0),
        ("find_fast", 1),
        ("find_gray", 2),
        ("find_fast_gray", 3),
    ] {
        let c = current.clone();
        let root = script_dir.clone();
        let matches = matches.clone();
        table.set(
            name,
            lua.create_function(
                move |lua, (_, path, threshold, roi): (Table, String, Option<f32>, Option<Table>)| {
                    let f = current_frame(&c)?;
                    let path = frame_asset_path(&root, &path)?;
                    let roi = parse_roi(roi)?;
                    let threshold = threshold.unwrap_or(0.8);
                    let found = match mode {
                        1 => crate::cv::find_fast(&f, &path, threshold, roi),
                        2 => crate::cv::find_gray(&f, &path, threshold, roi, false),
                        3 => crate::cv::find_gray(&f, &path, threshold, roi, true),
                        _ => crate::cv::find(&f, &path, threshold, roi),
                    }
                    .map_err(LuaError::external)?;
                    matches.record(&f, threshold, found.as_slice());
                    found.map(|m| match_table(lua, &m)).transpose()
                },
            )?,
        )?;
    }
    table.set(
        "find_first",
        lua.create_function({
            let c = current.clone();
            let root = script_dir.clone();
            let matches = matches.clone();
            move |lua, (_, paths, threshold, roi): (Table, Table, Option<f32>, Option<Table>)| {
                let f = current_frame(&c)?;
                let mut values = Vec::new();
                for value in paths.sequence_values::<String>() {
                    if values.len() >= MAX_TEMPLATES_PER_MATCH {
                        return Err(LuaError::RuntimeError(format!(
                            "find_first accepts at most {MAX_TEMPLATES_PER_MATCH} templates"
                        )));
                    }
                    values.push(frame_asset_path(&root, &value?)?);
                }
                let threshold = threshold.unwrap_or(0.8);
                let found = crate::cv::find_first(&f, &values, threshold, parse_roi(roi)?)
                    .map_err(LuaError::external)?;
                matches.record(
                    &f,
                    threshold,
                    found
                        .as_ref()
                        .map(|(_, m)| std::slice::from_ref(m))
                        .unwrap_or(&[]),
                );
                match found {
                    Some((index, m)) => {
                        let result = match_table(lua, &m)?;
                        result.set("index", index + 1)?;
                        Ok(Some(result))
                    }
                    None => Ok(None),
                }
            }
        })?,
    )?;
    table.set(
        "find_candidates",
        lua.create_function({
            let c = current.clone();
            let root = script_dir.clone();
            let matches = matches.clone();
            move |lua, (_, paths, threshold, roi): (Table, Table, Option<f32>, Option<Table>)| {
                let f = current_frame(&c)?;
                let mut values = Vec::new();
                for value in paths.sequence_values::<String>() {
                    if values.len() >= MAX_TEMPLATES_PER_MATCH {
                        return Err(LuaError::RuntimeError(format!(
                            "find_candidates accepts at most {MAX_TEMPLATES_PER_MATCH} templates"
                        )));
                    }
                    values.push(frame_asset_path(&root, &value?)?);
                }
                let threshold = threshold.unwrap_or(0.8);
                let found = crate::cv::find_candidates(&f, &values, threshold, parse_roi(roi)?)
                    .map_err(LuaError::external)?;
                matches.record(&f, threshold, &found);
                let list = lua.create_table()?;
                for (position, item) in found.iter().enumerate() {
                    let result = match_table(lua, item)?;
                    // Native candidates carry a zero-based template index;
                    // Lua scripts use the stable one-based list index.
                    result.set("index", item.template_index + 1)?;
                    result.set("position", position + 1)?;
                    list.set(position + 1, result)?;
                }
                Ok(list)
            }
        })?,
    )?;
    table.set(
        "find_multiscale",
        lua.create_function({
            let c = current.clone();
            let root = script_dir.clone();
            let matches = matches.clone();
            move |lua, (_, path, threshold, roi): (Table, String, Option<f32>, Option<Table>)| {
                let f = current_frame(&c)?;
                let path = frame_asset_path(&root, &path)?;
                let threshold = threshold.unwrap_or(0.8);
                let found = crate::cv::find_multiscale(&f, &path, threshold, parse_roi(roi)?)
                    .map_err(LuaError::external)?;
                matches.record(&f, threshold, found.as_slice());
                found.map(|m| match_table(lua, &m)).transpose()
            }
        })?,
    )?;
    table.set(
        "find_all",
        lua.create_function({
            let c = current.clone();
            let root = script_dir.clone();
            let matches = matches.clone();
            move |lua, (_, path, threshold, roi): (Table, String, Option<f32>, Option<Table>)| {
                let f = current_frame(&c)?;
                let path = frame_asset_path(&root, &path)?;
                let threshold = threshold.unwrap_or(0.8);
                let found = crate::cv::find_all(&f, &path, threshold, parse_roi(roi)?)
                    .map_err(LuaError::external)?;
                matches.record(&f, threshold, &found);
                let list = lua.create_table()?;
                for (i, m) in found.iter().enumerate() {
                    list.set(i + 1, match_table(lua, m)?)?
                }
                Ok(list)
            }
        })?,
    )?;
    table.set(
        "save",
        lua.create_function({
            let c = current.clone();
            let root = script_dir.clone();
            move |_, (_, path): (Table, String)| {
                let f = current_frame(&c)?;
                let path = frame_asset_path(&root, &path)?;
                save_frame_atomic(&f, &path, None).map_err(LuaError::external)
            }
        })?,
    )?;
    table.set(
        "crop",
        lua.create_function({
            let root = script_dir.clone();
            move |_, (_, path, x1, y1, x2, y2): (Table, String, u32, u32, u32, u32)| {
                let f = current_frame(&current)?;
                let path = frame_asset_path(&root, &path)?;
                save_frame_atomic(&f, &path, Some((x1, y1, x2, y2))).map_err(LuaError::external)
            }
        })?,
    )?;
    Ok(table)
}

fn save_frame_atomic(
    frame: &VideoFrame,
    path: &Path,
    crop: Option<(u32, u32, u32, u32)>,
) -> anyhow::Result<()> {
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("frame");
    let temporary = path.with_file_name(format!(".{stem}.tmp-{}.png", Uuid::new_v4()));
    let result = match crop {
        Some(region) => crate::cv::crop(frame, &temporary, region),
        None => crate::cv::save(frame, &temporary),
    };
    if let Err(error) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = std::fs::File::open(&temporary).and_then(|file| file.sync_all()) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    if let Err(error) = std::fs::rename(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

fn add_script_paths(lua: &Lua, forge: &Table, script_dir: Option<PathBuf>) -> mlua::Result<()> {
    if let Some(dir) = script_dir {
        forge.set("script_dir", dir.to_string_lossy().into_owned())?;
        forge.set(
            "asset",
            lua.create_function(move |_, relative: String| {
                let path = Path::new(&relative);
                if path.as_os_str().is_empty()
                    || path.is_absolute()
                    || path.components().any(|part| {
                        matches!(
                            part,
                            Component::ParentDir | Component::RootDir | Component::Prefix(_)
                        )
                    })
                {
                    return Err(LuaError::RuntimeError(
                        "forge.asset() only accepts a relative path inside the script directory"
                            .into(),
                    ));
                }
                Ok(dir.join(path).to_string_lossy().into_owned())
            })?,
        )?;
    } else {
        forge.set(
            "asset",
            lua.create_function(|_, _: String| {
                Err::<String, _>(LuaError::RuntimeError(
                    "forge.asset() is available to named scripts only".into(),
                ))
            })?,
        )?;
    }
    Ok(())
}

fn execute(
    source: &str,
    serial: &str,
    run_id: Uuid,
    cancelled: Arc<AtomicBool>,
    events: tokio::sync::broadcast::Sender<ForgeEvent>,
    runtime: Handle,
) -> Result<()> {
    let lua = new_lua()?;
    install_limits(&lua, cancelled.clone(), None)?;
    let forge = lua.create_table()?;
    forge.set(
        "serial",
        lua.create_function({
            let serial = serial.to_owned();
            move |_, ()| Ok(serial.clone())
        })?,
    )?;
    forge.set(
        "log",
        lua.create_function(move |_, message: String| {
            if message.len() > MAX_LOG_BYTES {
                return Err(LuaError::RuntimeError(
                    "log message must be at most 65536 bytes".into(),
                ));
            }
            let _ = events.send(ForgeEvent::ScriptLog { run_id, message });
            Ok(())
        })?,
    )?;
    add_wait(&lua, &forge, cancelled.clone())?;
    add_adb_calls(&lua, &forge, serial.to_owned(), cancelled, runtime)?;
    lua.globals().set("forge", forge)?;
    lua.load(source).set_name("automation").exec()?;
    Ok(())
}

fn install_limits(
    lua: &Lua,
    cancelled: Arc<AtomicBool>,
    deadline: Option<Arc<std::sync::Mutex<Option<Instant>>>>,
) -> mlua::Result<()> {
    lua.set_memory_limit(64 * 1024 * 1024)?;
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(10_000),
        move |_, _| {
            if cancelled.load(Ordering::Acquire) {
                return Err(LuaError::RuntimeError("script cancelled".into()));
            }
            if deadline
                .as_ref()
                .and_then(|value| *value.lock().unwrap())
                .is_some_and(|limit| Instant::now() >= limit)
            {
                return Err(LuaError::RuntimeError(
                    "cooperative frame callback deadline exceeded (5 seconds)".into(),
                ));
            }
            Ok(VmState::Continue)
        },
    );
    Ok(())
}

fn ensure_running(cancelled: &AtomicBool) -> mlua::Result<()> {
    if cancelled.load(Ordering::Acquire) {
        Err(LuaError::RuntimeError("script cancelled".into()))
    } else {
        Ok(())
    }
}

fn add_wait(lua: &Lua, forge: &Table, cancelled: Arc<AtomicBool>) -> mlua::Result<()> {
    forge.set(
        "wait",
        lua.create_function(move |_, millis: u64| {
            if millis > 300_000 {
                return Err(LuaError::RuntimeError(
                    "wait duration must be at most 300000 ms".into(),
                ));
            }
            let mut remaining = millis;
            while remaining > 0 {
                ensure_running(&cancelled)?;
                let step = remaining.min(50);
                std::thread::sleep(Duration::from_millis(step));
                remaining -= step;
            }
            Ok(())
        })?,
    )
}

fn add_adb_calls(
    lua: &Lua,
    forge: &Table,
    serial: String,
    cancelled: Arc<AtomicBool>,
    runtime: Handle,
) -> mlua::Result<()> {
    let call = move |action: InputAction| -> mlua::Result<()> {
        ensure_running(&cancelled)?;
        runtime
            .block_on(Adb::default().input(&serial, &action))
            .map_err(LuaError::external)
    };
    let shared = Arc::new(call);
    forge.set(
        "tap",
        lua.create_function({
            let call = shared.clone();
            move |_, (x, y, radius): (i32, i32, Option<u32>)| {
                let radius = radius.unwrap_or(0);
                if radius > MAX_TAP_RADIUS {
                    return Err(LuaError::RuntimeError(
                        "tap radius must be at most 4096 pixels".into(),
                    ));
                }
                let (x, y) = random_point(x, y, radius);
                call(InputAction::Tap { x, y })
            }
        })?,
    )?;
    forge.set(
        "swipe",
        lua.create_function({
            let call = shared.clone();
            move |_, (x1, y1, x2, y2, duration_ms): (i32, i32, i32, i32, u64)| {
                call(InputAction::Swipe {
                    x1,
                    y1,
                    x2,
                    y2,
                    duration_ms,
                })
            }
        })?,
    )?;
    forge.set(
        "text",
        lua.create_function({
            let call = shared.clone();
            move |_, value: String| call(InputAction::Text { value })
        })?,
    )?;
    forge.set(
        "key",
        lua.create_function({
            let call = shared.clone();
            move |_, code: i32| call(InputAction::Key { code })
        })?,
    )?;
    Ok(())
}

#[derive(Clone)]
struct LuaInputContext {
    runtime: Handle,
    cancelled: Arc<AtomicBool>,
    cancel_wakeup: Arc<tokio::sync::Notify>,
    generation: u64,
    callback_epoch: Arc<AtomicU64>,
}
impl LuaInputContext {
    fn run<T>(&self, future: impl std::future::Future<Output = Result<T>>) -> mlua::Result<T> {
        ensure_running(&self.cancelled)?;
        let epoch = self.callback_epoch.load(Ordering::Acquire);
        let scope = ScriptInputScope {
            generation: self.generation,
            video_epoch: (epoch != 0).then_some(epoch),
            cancelled: self.cancelled.clone(),
        };
        self.runtime
            .block_on(async {
                tokio::select! {
                    biased;
                    _ = self.cancel_wakeup.notified() => Err(anyhow::anyhow!("script input cancelled")),
                    result = scoped_script_input(scope, future) => result,
                }
            })
            .map_err(LuaError::external)
    }
}

fn add_session_calls(
    lua: &Lua,
    forge: &Table,
    session: Arc<ScrcpySession>,
    input: LuaInputContext,
) -> mlua::Result<()> {
    forge.set(
        "tap",
        lua.create_function({
            let s = session.clone();
            let input = input.clone();
            move |_, (x, y, radius): (i32, i32, Option<u32>)| {
                input.run(s.tap_random(x, y, radius.unwrap_or(0)))
            }
        })?,
    )?;
    forge.set(
        "swipe",
        lua.create_function({
            let s = session.clone();
            let input = input.clone();
            move |_, (x1, y1, x2, y2, d): (i32, i32, i32, i32, Option<u64>)| {
                input.run(s.swipe(x1, y1, x2, y2, d.unwrap_or(300)))
            }
        })?,
    )?;
    forge.set(
        "long_press",
        lua.create_function({
            let s = session.clone();
            let input = input.clone();
            move |_, (x, y, d): (i32, i32, u64)| input.run(s.long_press(x, y, d))
        })?,
    )?;
    forge.set(
        "multi_tap",
        lua.create_function({
            let s = session.clone();
            let input = input.clone();
            move |_, points: Table| {
                let mut parsed = Vec::with_capacity(10);
                for pair in points.sequence_values::<Table>() {
                    if parsed.len() >= 10 {
                        return Err(LuaError::RuntimeError(
                            "multi_tap accepts at most 10 points".into(),
                        ));
                    }
                    let pair = pair?;
                    parsed.push((pair.get(1)?, pair.get(2)?))
                }
                input.run(s.multi_tap(&parsed))
            }
        })?,
    )?;
    forge.set(
        "press_key",
        lua.create_function({
            let s = session.clone();
            let input = input.clone();
            move |_, (code, long): (u32, Option<bool>)| {
                input.run(s.key(code, long.unwrap_or(false)))
            }
        })?,
    )?;
    forge.set(
        "press_back",
        lua.create_function({
            let s = session.clone();
            let input = input.clone();
            move |_, ()| input.run(s.back())
        })?,
    )?;
    forge.set(
        "input_text",
        lua.create_function({
            let s = session.clone();
            let input = input.clone();
            move |_, value: String| input.run(s.text(&value))
        })?,
    )?;
    forge.set(
        "screen_size",
        lua.create_function({
            let s = session.clone();
            let r = input.runtime.clone();
            move |_, ()| Ok(r.block_on(async { *s.size.read().await }))
        })?,
    )?;
    forge.set(
        "capture_settings",
        lua.create_function({
            let capture = session.capture;
            move |lua, ()| {
                let settings = lua.create_table()?;
                settings.set("profile", capture.profile.as_str())?;
                settings.set("short_edge", capture.short_edge)?;
                settings.set("max_size", capture.max_size)?;
                settings.set("script_size_override", capture.script_size_override)?;
                settings.set("max_fps", capture.max_fps)?;
                settings.set("bit_rate", capture.bit_rate)?;
                Ok(settings)
            }
        })?,
    )?;
    Ok(())
}

fn random_point(x: i32, y: i32, radius: u32) -> (i32, i32) {
    use rand::Rng;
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

    fn mock_vision_runtime() -> mlua::Result<Lua> {
        let lua = new_lua()?;
        lua.load(
            r#"
            now, taps, scans, loads, writes, stored = 0, {}, {}, 0, 0, nil
            forge = {
                monotonic_ms = function() return now end,
                tap = function(x, y, _) taps[#taps+1] = {time=now,x=x,y=y} end,
                _vision_state_load = function() loads=loads+1; return stored end,
                _vision_state_save = function(value) writes=writes+1; stored=value end,
                log = function() end,
            }
            function sample(time, hit, x, epoch, template_width)
                now = time
                return {
                    width=400,height=300,frame_seq=time+1,video_epoch=epoch or 1,
                    find_candidates=function(_, _, _, roi)
                        scans[#scans+1]=roi and table.concat(roi,",") or "full"
                        if not hit then return {} end
                        return {{index=1,x=x or 100,y=80,w=template_width or 20,
                            h=10,confidence=0.99}}
                    end,
                }
            end
            "#,
        )
        .exec()?;
        lua.load(include_str!("lua_vision.lua")).exec()?;
        Ok(lua)
    }

    #[test]
    fn global_cooldown_is_inherited_but_explicit_zero_overrides_it() -> mlua::Result<()> {
        let lua = mock_vision_runtime()?;
        lua.load(
            r#"
            local inherited=forge.vision{cooldown_ms=1000,tracking=false,action="tap",
                targets={{template="one.png",rearm="timer"}}}
            inherited:process(sample(0,true))
            inherited:process(sample(100,true))
            inherited:process(sample(999,true))
            assert(#taps==1 and #scans==1)
            inherited:process(sample(1000,true))
            assert(#taps==2 and taps[2].time==1000)
            local explicit=forge.vision{cooldown_ms=1000,tracking=false,action="tap",
                targets={{template="two.png",cooldown_ms=0,rearm="timer"}}}
            explicit:process(sample(2000,true))
            explicit:process(sample(2100,true))
            assert(#taps==4)
            forge.tap=function(x,y,_)
                now=now+500
                taps[#taps+1]={time=now,x=x,y=y}
            end
            local slow=forge.vision{cooldown_ms=1000,tracking=false,action="tap",
                targets={{template="slow.png",rearm="timer"}}}
            slow:process(sample(3000,true))
            assert(taps[5].time==3500)
            slow:process(sample(4100,true))
            assert(#taps==5)
            slow:process(sample(4500,true))
            assert(#taps==6)
            "#,
        )
        .exec()
    }

    #[test]
    fn disabled_tracking_does_not_load_learn_or_persist_regions() -> mlua::Result<()> {
        let lua = mock_vision_runtime()?;
        lua.load(
            r#"
            for _,tracking in ipairs({false,{enabled=false}}) do
                local e=forge.vision{tracking=tracking,action="none",
                    targets={{template="one.png"}}}
                for i=1,4 do e:process(sample(i*100,true)) end
                assert(e:stats().roi_locks==0)
                assert(e:stats().targets[1].persistent_roi==nil)
            end
            assert(loads==0 and writes==0 and #scans==8)
            for _,roi in ipairs(scans) do assert(roi=="full") end
            "#,
        )
        .exec()
    }

    #[test]
    fn delayed_actions_cancel_on_miss_and_use_the_due_frames_center() -> mlua::Result<()> {
        let lua = mock_vision_runtime()?;
        lua.load(
            r#"
            local target={template="one.png",rearm="timer"}
            local e=forge.vision{action_delay_ms=500,tracking=false,action="tap",
                targets={target}}
            e:process(sample(0,true,100))
            e:process(sample(100,false))
            e:process(sample(500,false))
            assert(#taps==0)
            e:process(sample(600,true,100))
            e:process(sample(1100,true,200))
            assert(#taps==1 and taps[1].x==200 and taps[1].time==1100)
            e:process(sample(1200,true,100))
            target.enabled=false
            e:process(sample(1700,true,100))
            assert(#taps==1)
            target.enabled=true
            e:process(sample(1800,true,100,1))
            e:process(sample(2300,true,200,2))
            assert(#taps==1)
            e:process(sample(2800,true,200,2))
            assert(#taps==2 and taps[2].x==200)
            "#,
        )
        .exec()
    }

    #[test]
    fn invalid_explicit_roi_never_falls_back_to_full_screen() -> mlua::Result<()> {
        let lua = mock_vision_runtime()?;
        lua.load(
            r#"
            local e=forge.vision{roi={500,500,600,600},tracking=false,action="tap",
                targets={{template="one.png",rearm="timer"}}}
            e:process(sample(0,true))
            assert(#taps==0 and #scans==0)
            assert(e:stats().targets[1].last_decision=="invalid_roi")
            local clipped=forge.vision{roi={-10,10,50,40},tracking=false,action="none",
                targets={{template="two.png"}}}
            clipped:process(sample(100,true))
            assert(#scans==1 and scans[1]=="0,10,50,40")
            "#,
        )
        .exec()
    }

    #[test]
    fn all_engines_share_persisted_state_without_overwriting_siblings() -> mlua::Result<()> {
        let lua = mock_vision_runtime()?;
        lua.load(
            r#"
            local a=forge.vision{action="none",targets={{name="a",template="a.png"}}}
            local b=forge.vision{action="none",targets={{name="b",template="b.png"}}}
            for i=1,3 do
                a:process(sample(i*100,true,100))
                b:process(sample(i*100,true,200))
            end
            assert(loads==1 and writes==2)
            assert(stored:find("a.png",1,true) and stored:find("b.png",1,true))
            local c=forge.vision{action="none",tracking={persistence=false,stable_hits=1},
                targets={{name="c",template="c.png"}}}
            c:process(sample(400,true,100,1,20))
            c:process(sample(500,true,100,1,40))
            assert(writes==2 and not stored:find("c.png",1,true))
            "#,
        )
        .exec()
    }

    #[test]
    fn declarative_vision_batches_targets_and_dispatches_action() -> mlua::Result<()> {
        let lua = new_lua()?;
        let forge = lua.create_table()?;
        forge.set("monotonic_ms", lua.create_function(|_, ()| Ok(1000.0))?)?;
        forge.set(
            "tap",
            lua.create_function(|lua, (x, y, radius): (i32, i32, u32)| {
                let tap = lua.create_table()?;
                tap.set(1, x)?;
                tap.set(2, y)?;
                tap.set(3, radius)?;
                lua.globals().set("last_tap", tap)
            })?,
        )?;
        lua.globals().set("forge", forge)?;
        lua.load(include_str!("lua_vision.lua")).exec()?;
        lua.load(
            r#"
            forge.vision {
                threshold = 0.9,
                action = {type = "tap", radius = 5},
                targets = {
                    {name = "first", template = "first.png"},
                    {name = "second", template = "second.png"},
                },
            }
        "#,
        )
        .exec()?;

        let frame = lua.create_table()?;
        frame.set(
            "find_first",
            lua.create_function(
                |lua, (_frame, paths, threshold, _roi): (Table, Table, f32, Option<Table>)| {
                    assert_eq!(paths.raw_len(), 2);
                    assert!((threshold - 0.9).abs() < f32::EPSILON);
                    let matched = lua.create_table()?;
                    matched.set("x", 120)?;
                    matched.set("y", 80)?;
                    matched.set("confidence", 0.95)?;
                    matched.set("index", 2)?;
                    Ok(matched)
                },
            )?,
        )?;
        let on_frame: mlua::Function = lua.globals().get("on_frame")?;
        on_frame.call::<()>(frame)?;
        let tap: Table = lua.globals().get("last_tap")?;
        let (x, y, radius): (i32, i32, u32) = (tap.get(1)?, tap.get(2)?, tap.get(3)?);
        assert_eq!((x, y, radius), (120, 80, 5));
        Ok(())
    }

    #[test]
    fn declarative_vision_persists_nearby_position_and_never_falls_back() -> mlua::Result<()> {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::sync::Mutex;

        let lua = new_lua()?;
        let forge = lua.create_table()?;
        let clock = Arc::new(AtomicU64::new(0));
        let clock_out = clock.clone();
        forge.set(
            "monotonic_ms",
            lua.create_function(move |_, ()| Ok(clock_out.load(Ordering::Relaxed) as f64))?,
        )?;

        let saved_state = Arc::new(Mutex::new(None::<String>));
        let saved_state_out = saved_state.clone();
        forge.set(
            "_vision_state_save",
            lua.create_function(move |_, value: String| {
                *saved_state_out.lock().unwrap() = Some(value);
                Ok(())
            })?,
        )?;
        lua.globals().set("forge", forge)?;
        lua.load(include_str!("lua_vision.lua")).exec()?;
        lua.load(
            r#"
            forge.vision {
                threshold = 0.9,
                tracking = {
                    enabled = true,
                    stable_history = 3,
                    stable_hits = 3,
                    position_tolerance_px = 16,
                    roi_width_multiplier = 2,
                    roi_height_multiplier = 3,
                },
                targets = {
                    {name = "one", template = "one.png", action = "none", rearm = "timer"},
                },
            }
            "#,
        )
        .exec()?;

        let calls = Arc::new(AtomicUsize::new(0));
        let rois = Arc::new(Mutex::new(Vec::<Option<[i32; 4]>>::new()));
        let calls_out = calls.clone();
        let rois_out = rois.clone();
        let frame = lua.create_table()?;
        frame.set(
            "find_candidates",
            lua.create_function(
                move |lua,
                      (_frame, paths, _threshold, roi): (
                    Table,
                    Table,
                    Option<f32>,
                    Option<Table>,
                )| {
                    let _path = paths.sequence_values::<String>().next().transpose()?;
                    let roi_value = roi
                        .as_ref()
                        .map(|value| {
                            Ok::<[i32; 4], mlua::Error>([
                                value.get(1)?,
                                value.get(2)?,
                                value.get(3)?,
                                value.get(4)?,
                            ])
                        })
                        .transpose()?;
                    rois_out.lock().unwrap().push(roi_value);
                    let index = calls_out.fetch_add(1, Ordering::Relaxed);
                    let result = lua.create_table()?;
                    if index < 4 {
                        let match_value = lua.create_table()?;
                        match_value.set("index", 1)?;
                        match_value.set("x", 100 + index as i32 * 4)?;
                        match_value.set("y", 100)?;
                        match_value.set("w", 20)?;
                        match_value.set("h", 10)?;
                        match_value.set("confidence", 0.99_f32)?;
                        result.set(1, match_value)?;
                    }
                    Ok(result)
                },
            )?,
        )?;
        frame.set("width", 1000)?;
        frame.set("height", 600)?;
        let on_frame: mlua::Function = lua.globals().get("on_frame")?;
        for sequence in 1..=6_u64 {
            clock.store(sequence * 100, Ordering::Relaxed);
            frame.set("frame_seq", sequence)?;
            frame.set("rescan", false)?;
            on_frame.call::<()>(frame.clone())?;
        }

        let scans = rois.lock().unwrap().clone();
        assert_eq!(scans.len(), 6);
        assert!(scans[0].is_none() && scans[1].is_none() && scans[2].is_none());
        assert_eq!(scans[3], Some([84, 85, 124, 115]));
        assert_eq!(scans[4], Some([84, 85, 124, 115]));
        assert_eq!(scans[5], Some([84, 85, 124, 115]));
        let state = saved_state.lock().unwrap().clone().unwrap();
        assert!(state.starts_with("version=1\n"));
        assert!(state.contains("one.png"));
        assert!(state.contains("|84|85|124|115"));
        Ok(())
    }

    #[test]
    fn declarative_vision_action_delay_and_duplicate_frames() -> mlua::Result<()> {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

        let lua = new_lua()?;
        let forge = lua.create_table()?;
        let clock = Arc::new(AtomicU64::new(0));
        let clock_out = clock.clone();
        forge.set(
            "monotonic_ms",
            lua.create_function(move |_, ()| Ok(clock_out.load(Ordering::Relaxed) as f64))?,
        )?;
        let taps = Arc::new(AtomicUsize::new(0));
        let taps_out = taps.clone();
        forge.set(
            "tap",
            lua.create_function(move |_, (_x, _y, _radius): (i32, i32, u32)| {
                taps_out.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })?,
        )?;
        lua.globals().set("forge", forge)?;
        lua.load(include_str!("lua_vision.lua")).exec()?;
        lua.load(
            r#"
            forge.vision {
                action_delay_ms = 500,
                action = {type = "tap", radius = 5},
                tracking = {stable_hits = 3, stable_history = 3},
                targets = {{name = "delayed", template = "delayed.png", rearm = "timer",
                    cooldown_ms = 1000}},
            }
            "#,
        )
        .exec()?;

        let frame = lua.create_table()?;
        frame.set("width", 400)?;
        frame.set("height", 300)?;
        frame.set(
            "find_candidates",
            lua.create_function(|lua, (_frame, _paths, _threshold, _roi): (
                Table,
                Table,
                Option<f32>,
                Option<Table>,
            )| {
                let match_value = lua.create_table()?;
                match_value.set("index", 1)?;
                match_value.set("x", 100)?;
                match_value.set("y", 80)?;
                match_value.set("w", 20)?;
                match_value.set("h", 10)?;
                match_value.set("confidence", 0.99_f32)?;
                let result = lua.create_table()?;
                result.set(1, match_value)?;
                Ok(result)
            })?,
        )?;
        let on_frame: mlua::Function = lua.globals().get("on_frame")?;
        for (time, sequence) in [(0_u64, 1_u64), (100, 1), (499, 1)] {
            clock.store(time, Ordering::Relaxed);
            frame.set("frame_seq", sequence)?;
            on_frame.call::<()>(frame.clone())?;
        }
        assert_eq!(taps.load(Ordering::Relaxed), 0);
        clock.store(500, Ordering::Relaxed);
        frame.set("frame_seq", 1_u64)?;
        on_frame.call::<()>(frame)?;
        assert_eq!(taps.load(Ordering::Relaxed), 1);
        Ok(())
    }

    #[test]
    fn declarative_vision_engine_count_is_bounded() -> mlua::Result<()> {
        let lua = new_lua()?;
        let forge = lua.create_table()?;
        forge.set("monotonic_ms", lua.create_function(|_, ()| Ok(0.0))?)?;
        lua.globals().set("forge", forge)?;
        lua.load(include_str!("lua_vision.lua")).exec()?;
        lua.load(
            r#"
            for _ = 1, 16 do
                forge.vision {targets = {{template = "button.png"}}}
            end
            "#,
        )
        .exec()?;
        assert!(lua
            .load(r#"forge.vision {targets = {{template = "overflow.png"}}}"#)
            .exec()
            .is_err());
        Ok(())
    }

    #[test]
    fn asset_paths_are_portable_and_cannot_escape_script_directory() -> mlua::Result<()> {
        let lua = new_lua()?;
        let forge = lua.create_table()?;
        add_script_paths(&lua, &forge, Some(PathBuf::from("/scripts/demo")))?;
        lua.globals().set("forge", forge)?;
        let value: String = lua
            .load(r#"return forge.asset("images/button.png")"#)
            .eval()?;
        assert_eq!(value, "/scripts/demo/images/button.png");
        assert!(lua
            .load(r#"return forge.asset("../secret")"#)
            .eval::<String>()
            .is_err());
        Ok(())
    }

    #[test]
    fn physical_roi_state_reuses_legacy_transport_without_deleting_it() {
        let dir =
            std::env::temp_dir().join(format!("forge-roi-migration-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let root = Some(dir.clone());
        write_vision_state(&root, "old-route", "state-v1").unwrap();
        assert_eq!(
            read_device_vision_state(&root, "physical-id", &["old-route".into()])
                .unwrap()
                .as_deref(),
            Some("state-v1")
        );
        assert_eq!(
            read_vision_state(&root, "old-route").unwrap().as_deref(),
            Some("state-v1")
        );
        assert_eq!(
            read_device_vision_state(&root, "physical-id", &["new-route".into()])
                .unwrap()
                .as_deref(),
            Some("state-v1")
        );
        for key in ["old-route", "physical-id"] {
            let _ = std::fs::remove_file(vision_state_path(&root, key).unwrap());
        }
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn vision_state_files_are_scoped_to_device() -> mlua::Result<()> {
        let root_path =
            std::env::temp_dir().join(format!("scrcpyforge-vision-state-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&root_path).map_err(LuaError::external)?;
        let root = Some(root_path.clone());
        let first_device = "192.0.2.10:5555";
        let second_device = "192.0.2.11:5555";
        let first_content = "version=1\nfirst\n";
        let second_content = "version=1\nsecond\n";

        write_vision_state(&root, first_device, first_content)?;
        write_vision_state(&root, second_device, second_content)?;

        assert_eq!(
            read_vision_state(&root, first_device)?.as_deref(),
            Some(first_content)
        );
        assert_eq!(
            read_vision_state(&root, second_device)?.as_deref(),
            Some(second_content)
        );
        let first_path = vision_state_path(&root, first_device)?;
        let second_path = vision_state_path(&root, second_device)?;
        assert_ne!(first_path, second_path);
        assert!(first_path
            .file_name()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.ends_with(".state")));
        assert!(second_path
            .file_name()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.ends_with(".state")));

        std::fs::remove_dir_all(root_path).map_err(LuaError::external)?;
        Ok(())
    }

    #[test]
    fn instruction_hook_interrupts_cancelled_infinite_loop() -> mlua::Result<()> {
        let lua = new_lua()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        install_limits(&lua, cancelled.clone(), None)?;
        cancelled.store(true, Ordering::Relaxed);
        assert!(lua.load("while true do end").exec().is_err());
        Ok(())
    }

    #[test]
    fn runtime_does_not_expose_host_capability_libraries() -> mlua::Result<()> {
        let lua = new_lua()?;
        for name in ["io", "os", "package", "require", "dofile", "loadfile"] {
            let kind: String = lua.load(format!("return type({name})")).eval()?;
            assert_eq!(kind, "nil", "{name} must not be available");
        }
        Ok(())
    }
}

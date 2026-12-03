//! Script-owned capture geometry is declared in a Lua header, so the daemon
//! can open the correct session before evaluating any automation code.
use crate::AppState;
use anyhow::{bail, Context, Result};
use forge_core::session::options::{ScriptCaptureSize, SessionOptions};
use std::sync::Arc;
use tokio::{sync::Semaphore, task::JoinSet};

pub(crate) fn declared_size(source: &str) -> Result<Option<ScriptCaptureSize>> {
    let mut size = None;
    for line in source.trim_start_matches('\u{feff}').lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(comment) = line.strip_prefix("--") else {
            break;
        };
        // The directive is a line-comment header, not example code inside a
        // Lua long comment.
        if comment
            .strip_prefix('[')
            .is_some_and(|rest| rest.trim_start_matches('=').starts_with('['))
        {
            break;
        }
        let Some(value) = comment.trim_start().strip_prefix("@capture_size") else {
            continue;
        };
        if size.is_some() {
            bail!("declare @capture_size at most once in the Lua header");
        }
        if !value.starts_with(char::is_whitespace) {
            bail!("@capture_size requires short_edge=<pixels>, long_edge=<pixels>, or native");
        }
        let value = value.trim();
        let capture = if value == "native" {
            ScriptCaptureSize::Native
        } else {
            let (edge, pixels) = value.split_once('=').context(
                "@capture_size requires short_edge=<pixels>, long_edge=<pixels>, or native",
            )?;
            let pixels = pixels
                .trim()
                .parse::<u32>()
                .context("invalid @capture_size pixel count")?;
            match edge.trim() {
                "short_edge" => ScriptCaptureSize::ShortEdge(pixels),
                "long_edge" => ScriptCaptureSize::LongEdge(pixels),
                _ => bail!("@capture_size supports short_edge, long_edge, or native only"),
            }
        };
        size = Some(capture.validate()?);
    }
    Ok(size)
}

/// Return an idle overridden session to its selected preset. The session ID
/// is checked again under the device operation lock: an old stop notification
/// cannot undo a newer script, capture selection, or explicit session stop.
pub(crate) async fn restore_idle(state: &AppState) {
    let concurrency = std::env::var("SCRCPYFORGE_SESSION_START_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(2)
        .clamp(1, 8);
    let permits = Arc::new(Semaphore::new(concurrency));
    let mut tasks = JoinSet::new();
    for (_, session) in state.manager.sessions().await {
        if !session.capture.script_size_override || session.frames.stable_state_now().1 {
            continue;
        }
        let key = session.device_id.clone();
        let session_id = session.id;
        let state = state.clone();
        let permits = permits.clone();
        tasks.spawn(async move {
            let Ok(_permit) = permits.acquire_owned().await else { return; };
            let _operation = state.script_ops.device(&key).await;
            let Some(session) = state.manager.session(&key).await.filter(|session| {
                session.id == session_id
                    && session.capture.script_size_override
                    && !session.frames.stable_state_now().1
            }) else { return; };
            if let Err(error) = state.manager.replace_capture_session(
                key.clone(), SessionOptions::with_capture_profile(session.capture.profile)
            ).await {
                tracing::warn!(device_id = %key, %error, "could not restore preset capture after script stopped");
            }
        });
    }
    while let Some(result) = tasks.join_next().await {
        if let Err(error) = result {
            tracing::warn!(%error, "capture restoration worker failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_lua_header_is_parsed_without_running_code() {
        assert_eq!(declared_size("function on_frame(frame) end").unwrap(), None);
        assert_eq!(
            declared_size(
                "-- description\r\n\r\n-- @capture_size long_edge=1280\r\nfunction on_frame(f) end"
            )
            .unwrap(),
            Some(ScriptCaptureSize::LongEdge(1280))
        );
        assert_eq!(
            declared_size("-- @capture_size short_edge = 720\nlocal x=1").unwrap(),
            Some(ScriptCaptureSize::ShortEdge(720))
        );
        assert_eq!(
            declared_size("-- @capture_size native\nlocal x=1").unwrap(),
            Some(ScriptCaptureSize::Native)
        );
        assert_eq!(
            declared_size("local x=1\n-- @capture_size native").unwrap(),
            None
        );
        assert_eq!(
            declared_size("--[[\n-- @capture_size native\n]]\nlocal x=1").unwrap(),
            None
        );
    }

    #[test]
    fn ambiguous_or_invalid_geometry_is_rejected() {
        for header in [
            "-- @capture_size",
            "-- @capture_size=1280",
            "-- @capture_size short_edge=0",
            "-- @capture_size long_edge=9000",
            "-- @capture_size long_edge=-1",
            "-- @capture_size fps=60",
            "-- @capture_size native extra",
            "-- @capture_size native\n-- @capture_size long_edge=1280",
        ] {
            assert!(declared_size(header).is_err(), "{header}");
        }
    }
}

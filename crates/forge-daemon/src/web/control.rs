//! Browser-only control uses an existing session and stable device identity.
//! Unlike the integration input API, it never falls back to an ADB command.
//! Manual and script actions use the same serialized session control writer;
//! only geometry-changing rotation requires the script to be stopped.
use crate::{validate_serial, ApiError, AppState};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use forge_core::{session::ScrcpySession, DeviceState, ForgeEvent, InputAction};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Deserialize)]
pub(super) struct ControlRequest {
    session_id: Uuid,
    #[serde(flatten)]
    action: Action,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Action {
    Tap {
        x: i32,
        y: i32,
        frame_width: u32,
        frame_height: u32,
    },
    Swipe {
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u64,
        frame_width: u32,
        frame_height: u32,
    },
    Back,
    Home,
    Recent,
    Rotate,
    VolumeUp,
    VolumeDown,
    Enter,
    Backspace,
    Text {
        value: String,
    },
    ScreenPower {
        on: bool,
    },
}

impl Action {
    fn validate(&self) -> Result<(), ApiError> {
        match self {
            Self::Tap { x, y, .. } => InputAction::Tap { x: *x, y: *y }.validate(),
            Self::Swipe {
                x1,
                y1,
                x2,
                y2,
                duration_ms,
                ..
            } => {
                if *duration_ms > 2000 {
                    return Err(ApiError::bad_request(
                        "browser swipe must be at most 2000 ms",
                    ));
                }
                InputAction::Swipe {
                    x1: *x1,
                    y1: *y1,
                    x2: *x2,
                    y2: *y2,
                    duration_ms: *duration_ms,
                }
                .validate()
            }
            Self::Text { value } => InputAction::Text {
                value: value.clone(),
            }
            .validate(),
            _ => Ok(()),
        }
        .map_err(ApiError::bad_request)
    }

    fn requires_idle_script(&self) -> bool {
        // Script template geometry must not be deliberately changed mid-run.
        // Ordinary gestures and keys do not reconfigure the capture session.
        matches!(self, Self::Rotate)
    }

    async fn execute(self, session: &ScrcpySession) -> Result<(), ApiError> {
        match self {
            Self::Tap {
                x,
                y,
                frame_width,
                frame_height,
            } => {
                let size = (frame_width, frame_height);
                check_dimensions(session, size, &[(x, y)]).await?;
                session.tap_in_frame(x, y, size).await?
            }
            Self::Swipe {
                x1,
                y1,
                x2,
                y2,
                duration_ms,
                frame_width,
                frame_height,
            } => {
                let size = (frame_width, frame_height);
                check_dimensions(session, size, &[(x1, y1), (x2, y2)]).await?;
                session
                    .swipe_in_frame((x1, y1), (x2, y2), duration_ms, size)
                    .await?
            }
            Self::Back => session.key(4, false).await?,
            Self::Home => session.key(3, false).await?,
            Self::Recent => session.key(187, false).await?,
            Self::Rotate => session.rotate_device().await?,
            Self::VolumeUp => session.key(24, false).await?,
            Self::VolumeDown => session.key(25, false).await?,
            Self::Enter => session.key(66, false).await?,
            Self::Backspace => session.key(67, false).await?,
            Self::Text { value } => session.text(&value).await?,
            Self::ScreenPower { on } => session.screen_power(on).await?,
        }
        Ok(())
    }
}

async fn check_dimensions(
    session: &ScrcpySession,
    size: (u32, u32),
    points: &[(i32, i32)],
) -> Result<(), ApiError> {
    if *session.size.read().await != size {
        return Err(ApiError::conflict(
            "capture dimensions changed; refresh the preview",
        ));
    }
    if points
        .iter()
        .any(|&(x, y)| x < 0 || y < 0 || x as u32 >= size.0 || y as u32 >= size.1)
    {
        return Err(ApiError::bad_request(
            "gesture is outside the displayed frame",
        ));
    }
    Ok(())
}

pub(super) async fn control(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Json(body): Json<ControlRequest>,
) -> Result<StatusCode, ApiError> {
    validate_serial(&serial)?;
    body.action.validate()?;
    let device = s
        .manager
        .device(&serial)
        .await
        .filter(|device| device.state == DeviceState::Device)
        .ok_or_else(|| ApiError::not_found("device not online"))?;
    let key = device.key();
    let _operation = s.script_ops.device(key).await;
    let session = s
        .manager
        .session(key)
        .await
        .filter(|session| session.is_alive())
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    if session.id != body.session_id {
        return Err(ApiError::conflict(
            "capture session changed; refresh the selected device",
        ));
    }
    if body.action.requires_idle_script() && session.frames.stable_state_now().1 {
        return Err(ApiError::conflict(
            "stop the running script before rotating the device",
        ));
    }
    let power_or_rotate = matches!(body.action, Action::ScreenPower { .. } | Action::Rotate);
    body.action.execute(&session).await?;
    if power_or_rotate {
        let _ = s.manager.event_sender().send(ForgeEvent::SessionChanged {
            device_id: key.to_owned(),
        });
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_actions_are_bounded_and_only_rotation_requires_idle_script() {
        let command: ControlRequest = serde_json::from_value(serde_json::json!({
            "session_id": Uuid::nil(), "type": "tap", "x": 1, "y": 2,
            "frame_width": 720, "frame_height": 1600
        }))
        .unwrap();
        assert!(command.action.validate().is_ok());
        assert!(!command.action.requires_idle_script());
        for action in [
            Action::Back,
            Action::Home,
            Action::Recent,
            Action::VolumeUp,
            Action::VolumeDown,
            Action::Enter,
            Action::Backspace,
            Action::Text {
                value: "test".into(),
            },
            Action::ScreenPower { on: false },
            Action::Swipe {
                x1: 0,
                y1: 0,
                x2: 1,
                y2: 1,
                duration_ms: 100,
                frame_width: 720,
                frame_height: 1600,
            },
        ] {
            assert!(!action.requires_idle_script());
        }
        assert!(Action::Rotate.requires_idle_script());
        assert!(Action::Swipe {
            x1: 0,
            y1: 0,
            x2: 1,
            y2: 1,
            duration_ms: 2001,
            frame_width: 720,
            frame_height: 1600
        }
        .validate()
        .is_err());
        assert!(serde_json::from_value::<ControlRequest>(serde_json::json!({
            "session_id": Uuid::nil(), "type": "shell", "command": "anything"
        }))
        .is_err());
    }
}

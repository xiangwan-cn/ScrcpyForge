//! Authenticated fragmented-MP4 preview. The source is the already encoded
//! scrcpy H264 stream, not FrameHub's decoded frames or a second encoder.
use super::match_overlay::PreviewTimeline;
use crate::{validate_serial, ApiError, AppState};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::header,
    response::Response,
};
use forge_core::{
    protocol::stream::Codec,
    session::{
        encoded::{EncodedEvent, EncodedFrame, EncodedSubscription},
        ScrcpySession,
    },
    video::H264Mp4Muxer,
};
use serde::Deserialize;
use std::{collections::VecDeque, convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::{broadcast, OwnedSemaphorePermit};
use uuid::Uuid;

#[derive(Deserialize)]
pub(super) struct VideoQuery {
    session_id: Uuid,
}

async fn first_keyframe(
    subscription: &mut EncodedSubscription,
    session: &ScrcpySession,
    shutdown: &mut broadcast::Receiver<()>,
) -> Result<EncodedFrame, ApiError> {
    let began = tokio::time::Instant::now();
    let deadline = began + Duration::from_secs(5);
    let mut next_request = began
        + Duration::from_millis(if session.encoded.viewers() > 1 {
            1500
        } else {
            800
        });
    loop {
        if !session.is_alive() {
            return Err(ApiError::not_found("session not running"));
        }
        let next = next_request.min(deadline);
        tokio::select! {
            _ = shutdown.recv() => return Err(ApiError::conflict("service is shutting down")),
            _ = tokio::time::sleep_until(next) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(ApiError::conflict("no fresh H264 keyframe; use JPEG"));
                }
                // A static phone may have sent no new IDR for a long time.
                // Prefer a natural IDR; request one reset only when needed.
                if session.encoded.viewers() == 1 && !session.frames.video_demand() {
                    subscription.request_keyframe();
                }
                next_request = tokio::time::Instant::now() + Duration::from_secs(2);
            }
            event = subscription.recv() => match event {
                Ok(EncodedEvent::Frame(frame)) if frame.keyframe => return Ok(frame),
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {},
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(ApiError::conflict("encoded video stream closed"));
                }
            }
        }
    }
}

struct DirectStream {
    subscription: EncodedSubscription,
    session: Arc<ScrcpySession>,
    shutdown: broadcast::Receiver<()>,
    mux: H264Mp4Muxer,
    epoch: u64,
    width: u32,
    height: u32,
    prefix: VecDeque<Bytes>,
    timeline: Arc<PreviewTimeline>,
    _permit: OwnedSemaphorePermit,
}

impl DirectStream {
    async fn next(&mut self) -> Option<Bytes> {
        if !self.session.is_alive() {
            return None;
        }
        if let Some(prefix) = self.prefix.pop_front() {
            return Some(prefix);
        }
        loop {
            let frame = tokio::select! {
                _ = self.shutdown.recv() => return None,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {
                    if !self.session.is_alive() { return None; }
                    continue;
                }
                event = self.subscription.recv() => match event {
                    Ok(EncodedEvent::Frame(frame)) => frame,
                    // A new stream header or dropped access unit invalidates
                    // inter-frame dependencies. Close instead of appending an
                    // undecodable delta frame; the browser reconnects at IDR.
                    Ok(EncodedEvent::Header { .. } | EncodedEvent::Discontinuity)
                    | Err(_) => return None,
                }
            };
            if frame.epoch != self.epoch || (frame.width, frame.height) != (self.width, self.height)
            {
                return None;
            }
            let media_time = self.mux.next_time_us();
            match self.mux.push(&frame.data, frame.pts_us, frame.keyframe) {
                Ok(fragment) if !fragment.is_empty() => {
                    self.timeline.record(
                        frame.pts_us,
                        self.session.frames.demand_epoch(),
                        media_time,
                    );
                    return Some(fragment);
                }
                Ok(_) => continue,
                Err(error) => {
                    tracing::debug!(%error, "direct video remux stopped");
                    return None;
                }
            }
        }
    }
}

impl Drop for DirectStream {
    fn drop(&mut self) {
        self.timeline.close();
    }
}

pub(super) async fn direct_video(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Query(query): Query<VideoQuery>,
) -> Result<Response, ApiError> {
    validate_serial(&serial)?;
    let session = s
        .manager
        .session(&serial)
        .await
        .filter(|session| session.is_alive())
        .ok_or_else(|| ApiError::not_found("session not running"))?;
    if session.id != query.session_id {
        return Err(ApiError::conflict("capture session changed"));
    }
    if session.codec != Codec::H264 {
        return Err(ApiError::bad_request(
            "direct preview requires H264; use JPEG",
        ));
    }
    let permit = s
        .ws_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy("preview connection limit reached"))?;
    let mut subscription = session.encoded.subscribe();
    let mut shutdown = s.shutdown.subscribe();
    let first = first_keyframe(&mut subscription, &session, &mut shutdown).await?;
    let (mut mux, init) = H264Mp4Muxer::new(
        first.width,
        first.height,
        session.capture.max_fps,
        &first.data,
    )
    .map_err(|error| {
        tracing::debug!(%error, "unsupported direct H264 configuration");
        ApiError::bad_request("H264 configuration is not supported; use JPEG")
    })?;
    let fragment = mux.push(&first.data, first.pts_us, true).map_err(|error| {
        tracing::debug!(%error, "direct H264 initial fragment failed");
        ApiError::bad_request("H264 stream cannot be packaged; use JPEG")
    })?;
    let mime = mux.mime_type();
    let timeline = s.preview_timelines.register(session.id);
    let preview_id = timeline.id;
    let stream = DirectStream {
        subscription,
        session: session.clone(),
        shutdown,
        mux,
        epoch: first.epoch,
        width: first.width,
        height: first.height,
        prefix: [init, fragment]
            .into_iter()
            .filter(|data| !data.is_empty())
            .collect(),
        timeline,
        _permit: permit,
    };
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-accel-buffering", "no")
        .header("x-scrcpyforge-session-id", session.id.to_string())
        .header("x-scrcpyforge-preview-id", preview_id.to_string())
        .body(Body::from_stream(futures_util::stream::unfold(
            stream,
            |mut stream| async move {
                let fragment = stream.next().await?;
                Some((Ok::<_, Infallible>(fragment), stream))
            },
        )))
        .unwrap())
}

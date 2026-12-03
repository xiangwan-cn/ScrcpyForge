//! Read-only Web diagnostics, separate from the shared PD event/log channel.
//! A direct-preview timeline is scoped to that HTTP video response. It only
//! retains timestamps while a browser is explicitly displaying match boxes.
use crate::{validate_serial, ApiError, AppState};
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::header,
    response::Response,
};
use forge_core::session::{
    match_overlay::{MatchSnapshot, MatchSubscription},
    ScrcpySession,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    convert::Infallible,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::Duration,
};
use tokio::sync::{broadcast, watch, OwnedSemaphorePermit};
use uuid::Uuid;

const MAX_TIMESTAMPS: usize = 256;

#[derive(Default)]
pub(crate) struct PreviewTimelines {
    entries: Mutex<HashMap<Uuid, Weak<PreviewTimeline>>>,
}

impl PreviewTimelines {
    pub(super) fn register(&self, session_id: Uuid) -> Arc<PreviewTimeline> {
        let timeline = Arc::new(PreviewTimeline::new(session_id));
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|_, weak| weak.upgrade().is_some_and(|t| !t.closed()));
        entries.insert(timeline.id, Arc::downgrade(&timeline));
        timeline
    }

    fn get(&self, id: Uuid, session_id: Uuid) -> Option<Arc<PreviewTimeline>> {
        self.entries
            .lock()
            .unwrap()
            .get(&id)?
            .upgrade()
            .filter(|timeline| timeline.session_id == session_id && !timeline.closed())
    }
}

pub(super) struct PreviewTimeline {
    pub(super) id: Uuid,
    session_id: Uuid,
    closed: AtomicBool,
    changed: watch::Sender<u64>,
    samples: Mutex<VecDeque<(i64, u64, i64)>>,
}

impl PreviewTimeline {
    fn new(session_id: Uuid) -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            id: Uuid::new_v4(),
            session_id,
            closed: AtomicBool::new(false),
            changed,
            samples: Mutex::new(VecDeque::new()),
        }
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.samples.lock().unwrap().clear();
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    pub(super) fn record(&self, pts_us: i64, video_epoch: u64, media_time_us: i64) {
        if self.changed.receiver_count() == 0 || self.closed() {
            return;
        }
        let mut samples = self.samples.lock().unwrap();
        if self.changed.receiver_count() == 0 || self.closed() {
            return;
        }
        if samples.len() == MAX_TIMESTAMPS {
            samples.pop_front();
        }
        samples.push_back((pts_us, video_epoch, media_time_us));
        drop(samples);
        self.changed.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn lookup(&self, pts_us: i64, video_epoch: u64) -> Option<i64> {
        let samples = self.samples.lock().unwrap();
        // Do not guess which displayed frame corresponds to duplicate source
        // timestamps. Missing/ambiguous matches are simply not drawn.
        let mut found = samples
            .iter()
            .filter(|(pts, epoch, _)| *pts == pts_us && *epoch == video_epoch);
        let (_, _, time) = found.next()?;
        found.next().is_none().then_some(*time)
    }

    fn passed(&self, pts_us: i64) -> bool {
        self.samples
            .lock()
            .unwrap()
            .back()
            .is_some_and(|(pts, _, _)| *pts > pts_us)
    }

    fn subscribe(self: &Arc<Self>) -> TimelineSubscription {
        TimelineSubscription {
            timeline: self.clone(),
            rx: Some(self.changed.subscribe()),
        }
    }
}

struct TimelineSubscription {
    timeline: Arc<PreviewTimeline>,
    rx: Option<watch::Receiver<u64>>,
}

impl Drop for TimelineSubscription {
    fn drop(&mut self) {
        self.rx.take();
        let mut samples = self.timeline.samples.lock().unwrap();
        if self.timeline.changed.receiver_count() == 0 {
            samples.clear();
        }
    }
}

#[derive(Deserialize)]
pub(super) struct MatchQuery {
    session_id: Uuid,
    preview_id: Option<Uuid>,
}

#[derive(Serialize)]
struct MatchMessage<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(flatten)]
    snapshot: &'a MatchSnapshot,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_time_us: Option<i64>,
    age_ms: u64,
}

struct MatchStream {
    session: Arc<ScrcpySession>,
    matches: MatchSubscription,
    timeline: Option<TimelineSubscription>,
    pending: Option<Arc<MatchSnapshot>>,
    shutdown: broadcast::Receiver<()>,
    _permit: OwnedSemaphorePermit,
}

async fn timeline_changed(timeline: &mut Option<TimelineSubscription>) {
    if let Some(timeline) = timeline {
        let _ = timeline.rx.as_mut().unwrap().changed().await;
    } else {
        std::future::pending::<()>().await;
    }
}

impl MatchStream {
    async fn next(&mut self) -> Option<Bytes> {
        loop {
            if !self.session.is_alive()
                || self.timeline.as_ref().is_some_and(|t| t.timeline.closed())
            {
                return None;
            }
            if let Some(snapshot) = self.pending.as_ref() {
                if snapshot.generation != self.session.frames.script_generation()
                    || snapshot.video_epoch != self.session.frames.demand_epoch()
                {
                    self.pending = None;
                    return Some(Bytes::from_static(b"{\"type\":\"clear\"}\n"));
                }
                let mapped = self
                    .timeline
                    .as_ref()
                    .and_then(|t| t.timeline.lookup(snapshot.pts_us, snapshot.video_epoch));
                let passed = self
                    .timeline
                    .as_ref()
                    .is_some_and(|t| t.timeline.passed(snapshot.pts_us));
                // An unavailable timing entry can still update the browser's
                // diagnostic status, but cannot authorize a drawn live box.
                if self.timeline.is_none() || mapped.is_some() || passed {
                    let mut bytes = serde_json::to_vec(&MatchMessage {
                        kind: "matches",
                        snapshot,
                        media_time_us: mapped,
                        age_ms: snapshot.age_ms(),
                    })
                    .ok()?;
                    self.pending = None;
                    bytes.push(b'\n');
                    return Some(Bytes::from(bytes));
                }
            }
            tokio::select! {
                _ = self.shutdown.recv() => return None,
                result = self.matches.changed() => {
                    if result.is_err() { return None; }
                    self.pending = self.matches.latest();
                    if self.pending.is_none() {
                        return Some(Bytes::from_static(b"{\"type\":\"clear\"}\n"));
                    }
                }
                _ = timeline_changed(&mut self.timeline), if self.pending.is_some() => {}
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    return Some(Bytes::from_static(b"\n"));
                }
            }
        }
    }
}

pub(super) async fn stream(
    State(s): State<AppState>,
    Path(serial): Path<String>,
    Query(query): Query<MatchQuery>,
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
    let permit = s
        .ws_gate
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::busy("preview connection limit reached"))?;
    let timeline = query
        .preview_id
        .map(|id| {
            s.preview_timelines
                .get(id, session.id)
                .map(|value| value.subscribe())
                .ok_or_else(|| ApiError::conflict("direct preview changed"))
        })
        .transpose()?;
    let mut matches = session.frames.match_overlay.subscribe();
    let pending = matches.latest();
    let stream = MatchStream {
        shutdown: s.shutdown.subscribe(),
        session,
        matches,
        timeline,
        pending,
        _permit: permit,
    };
    Ok(Response::builder()
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(futures_util::stream::unfold(
            stream,
            |mut stream| async move {
                let bytes = stream.next().await?;
                Some((Ok::<_, Infallible>(bytes), stream))
            },
        )))
        .unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeline_is_viewer_scoped_bounded_and_opt_in() {
        let registry = PreviewTimelines::default();
        let session = Uuid::new_v4();
        let a = registry.register(session);
        let b = registry.register(session);
        assert!(registry.get(a.id, Uuid::new_v4()).is_none());
        a.record(100, 2, 10);
        assert!(a.lookup(100, 2).is_none());
        let sub = a.subscribe();
        for n in 0..300 {
            a.record(n, 2, n * 25);
        }
        assert_eq!(a.lookup(299, 2), Some(7475));
        assert!(a.lookup(299, 3).is_none());
        assert!(a.lookup(0, 2).is_none());
        assert!(b.lookup(299, 2).is_none());
        a.record(299, 2, 7500);
        assert!(a.lookup(299, 2).is_none());
        drop(sub);
        assert!(a.samples.lock().unwrap().is_empty());
        a.close();
        assert!(registry.get(a.id, session).is_none());
    }
}

use std::convert::Infallible;
use std::sync::Arc;

use askama::Template;
use axum::{
    body::Body,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{
        Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures::stream::{self, Stream};
use tokio::sync::watch;
use tracing::{Instrument, error};

use crate::helpers::{OptionExt, ResultExt, RouteResult, SessionId};
use crate::state::{AppState, BatchSubscribeError, JobState, StartBatchError};
use crate::templates::ProgressTemplate;

pub async fn start_translate_all(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<SessionId>,
) -> RouteResult<Response> {
    let span = tracing::info_span!("start_translate_all", %session_id);
    async move {
        let session = state
            .get_session(session_id)
            .or_not_found("Session not found")?;

        let page_count = session.start_batch().await.map_err(|error| match error {
            StartBatchError::AlreadyActive => (
                StatusCode::CONFLICT,
                "A batch translation is already active".to_string(),
            ),
            StartBatchError::SessionGone => {
                (StatusCode::NOT_FOUND, "Session not found".to_string())
            }
        })?;

        let template = ProgressTemplate::connect(session_id, page_count);
        let html = template.render().or_internal_error()?;
        Response::builder()
            .status(StatusCode::ACCEPTED)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from(html))
            .or_internal_error()
    }
    .instrument(span)
    .await
}

enum SseStreamState {
    Initial {
        rx: watch::Receiver<JobState>,
        session_id: SessionId,
    },
    Subscribed {
        rx: watch::Receiver<JobState>,
        session_id: SessionId,
    },
    Done,
}

fn render_sse_event(session_id: SessionId, state: &JobState) -> Option<Result<Event, Infallible>> {
    let template = ProgressTemplate::from_job_state(session_id, state);
    match template.render() {
        Ok(html) => Some(Ok(Event::default().event(template.event_name()).data(html))),
        Err(error) => {
            error!(%session_id, "Failed to render SSE progress template: {error}");
            None
        }
    }
}

pub async fn translate_all_stream(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<SessionId>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    let span = tracing::info_span!("translate_all_stream", %session_id);
    async move {
        let session = state
            .get_session(session_id)
            .or_not_found("Session not found")?;
        let (state_rx, _page_count) =
            session
                .subscribe_batch()
                .await
                .map_err(|error| match error {
                    BatchSubscribeError::SessionGone => {
                        (StatusCode::NOT_FOUND, "Session not found".to_string())
                    }
                    BatchSubscribeError::NoActiveJob => {
                        (StatusCode::NOT_FOUND, "No active job".to_string())
                    }
                })?;

        let stream = stream::unfold(
            SseStreamState::Initial {
                rx: state_rx,
                session_id,
            },
            |stream_state| async move {
                match stream_state {
                    SseStreamState::Done => None,
                    SseStreamState::Initial { mut rx, session_id } => {
                        let current = rx.borrow_and_update().clone();
                        let event = render_sse_event(session_id, &current)?;
                        let next = if current.is_terminal() {
                            SseStreamState::Done
                        } else {
                            SseStreamState::Subscribed { rx, session_id }
                        };
                        Some((event, next))
                    }
                    SseStreamState::Subscribed { mut rx, session_id } => {
                        if rx.changed().await.is_err() {
                            return None;
                        }
                        let current = rx.borrow_and_update().clone();
                        let event = render_sse_event(session_id, &current)?;
                        let next = if current.is_terminal() {
                            SseStreamState::Done
                        } else {
                            SseStreamState::Subscribed { rx, session_id }
                        };
                        Some((event, next))
                    }
                }
            },
        );
        Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
    }
    .instrument(span)
    .await
}

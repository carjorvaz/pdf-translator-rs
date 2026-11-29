//! Batch translation routes backed by `tokio::sync::watch` SSE streams.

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
use futures::stream::Stream;
use tracing::Instrument;

use crate::helpers::{OptionExt, ResultExt, RouteResult};
use crate::state::{AppState, BatchSubscribeError, StartBatchError};
use crate::templates::ProgressTemplate;

pub async fn start_translate_all(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> RouteResult<Response> {
    let span = tracing::info_span!("start_translate_all", %session_id);
    async move {
        let session = state
            .get_session(&session_id)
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

#[allow(tail_expr_drop_order)]
pub async fn translate_all_stream(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, (StatusCode, String)> {
    let session = state
        .get_session(&session_id)
        .or_not_found("Session not found")?;
    let (mut state_rx, _page_count) =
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

    let stream = async_stream::stream! {
        loop {
            let current = state_rx.borrow_and_update().clone();
            let template = ProgressTemplate::from_job_state(session_id.clone(), &current);
            if let Ok(html) = template.render() {
                yield Ok(Event::default().event(template.event_name()).data(html));
            }
            if current.is_terminal() {
                break;
            }
            if state_rx.changed().await.is_err() {
                break;
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

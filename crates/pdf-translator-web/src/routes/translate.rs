//! Single-page translation and validated prefetch routes.

use std::sync::Arc;

use askama::Template;
use axum::{
    body::Body,
    extract::{Form, Path, State},
    http::{StatusCode, header},
    response::Response,
};
use tracing::Instrument;

use super::TranslateForm;
use crate::helpers::{OneBasedPage, OptionExt, ResultExt, RouteResult, ZeroBasedPage};
use crate::state::{AppState, TranslatePageError, TranslatePageOutcome};
use crate::templates::TranslateResultTemplate;

pub async fn translate_page(
    State(state): State<Arc<AppState>>,
    Path((session_id, url_page)): Path<(String, OneBasedPage)>,
    Form(form): Form<TranslateForm>,
) -> RouteResult<Response> {
    let force = form.force.is_some();
    let span = tracing::info_span!(
        "translate_page",
        %session_id,
        page = url_page.get(),
        force
    );
    async move {
        let session = state
            .get_session(&session_id)
            .or_not_found("Session not found")?;
        let page = url_page.into_page_index(session.document())?;

        match session.translate_page(page, force).await {
            Ok(TranslatePageOutcome::Published {
                version,
                from_cache,
            }) => {
                for offset in [1usize, 2] {
                    if let Ok(next_page) = session.page_index(page.as_usize() + offset) {
                        let _ = session.prefetch_page(next_page);
                    }
                }
                render_result(&TranslateResultTemplate::success(
                    session_id, page, version, from_cache,
                ))
            }
            Ok(TranslatePageOutcome::Failed {
                message,
                previous_version,
            }) => render_result(&TranslateResultTemplate::error(
                session_id,
                page,
                previous_version,
                message,
            )),
            Err(TranslatePageError::Conflict) => Err((
                StatusCode::CONFLICT,
                "This page is already being translated".to_string(),
            )),
            Err(TranslatePageError::Superseded) => Err((
                StatusCode::CONFLICT,
                "Translation was superseded by updated settings".to_string(),
            )),
            Err(TranslatePageError::SessionGone) => {
                Err((StatusCode::NOT_FOUND, "Session not found".to_string()))
            }
        }
    }
    .instrument(span)
    .await
}

fn render_result(template: &TranslateResultTemplate) -> RouteResult<Response> {
    let html = template.render().or_internal_error()?;
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Body::from(html))
        .or_internal_error()
}

pub async fn prefetch_page(
    State(state): State<Arc<AppState>>,
    Path((session_id, page)): Path<(String, ZeroBasedPage)>,
) -> RouteResult<StatusCode> {
    let span = tracing::info_span!("prefetch_page", %session_id, page = page.get());
    async move {
        let session = state
            .get_session(&session_id)
            .or_not_found("Session not found")?;
        let page_index = page.into_page_index(session.document())?;
        if !session.prefetch_page(page_index) {
            return Err((StatusCode::NOT_FOUND, "Session not found".to_string()));
        }
        Ok(StatusCode::NO_CONTENT)
    }
    .instrument(span)
    .await
}

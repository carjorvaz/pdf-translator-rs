use std::num::NonZeroUsize;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::Redirect;
use tracing::Instrument;

use super::ViewPageQuery;
use crate::helpers::{OneBasedPage, OptionExt, RouteResult, SessionId};
use crate::state::{AppState, ViewMode};
use crate::templates::{AppTemplate, DownloadStatus, IndexTemplate, PageStatus};

pub async fn index() -> IndexTemplate {
    let span = tracing::info_span!("index");
    let _entered = span.enter();
    IndexTemplate
}

pub async fn view_page_redirect(
    Path(session_id): Path<SessionId>,
    Query(query): Query<ViewPageQuery>,
) -> RouteResult<Redirect> {
    let span = tracing::info_span!("view_page_redirect", %session_id);
    let _entered = span.enter();
    let suffix = match query.mode.as_deref() {
        None => String::new(),
        Some(mode) => format!(
            "?mode={}",
            ViewMode::from_query(Some(mode), ViewMode::default())?.query_value()
        ),
    };
    Ok(Redirect::permanent(&format!(
        "/view/{session_id}/1{suffix}"
    )))
}

pub async fn view_page(
    State(state): State<Arc<AppState>>,
    Path((session_id, url_page)): Path<(SessionId, OneBasedPage)>,
    Query(query): Query<ViewPageQuery>,
) -> RouteResult<AppTemplate> {
    let span = tracing::info_span!("view_page", %session_id, page = url_page.get());
    async move {
        let session = state
            .get_session(session_id)
            .or_not_found("Session not found")?;
        let page = url_page.into_page_index(session.document())?;
        let snapshot = session
            .view_snapshot(page)
            .await
            .or_not_found("Session not found")?;
        let page_count = NonZeroUsize::new(snapshot.page_count).ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Document contains no pages".to_string(),
            )
        })?;
        let view_mode = ViewMode::from_query(query.mode.as_deref(), snapshot.settings.view_mode)?;

        Ok(AppTemplate::at_page(
            session_id,
            snapshot.original_filename,
            page_count,
            page,
            PageStatus::from_version(snapshot.page_version),
            DownloadStatus::from_has_translations(snapshot.has_any_translations),
            state.target_languages.clone(),
            snapshot.settings.current_source().to_string(),
            snapshot.settings.current_target().to_string(),
            snapshot.settings.current_color().to_string(),
            view_mode,
            snapshot.settings.auto_translate,
        ))
    }
    .instrument(span)
    .await
}

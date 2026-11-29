//! Full HTML page routes.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::Redirect;
use tracing::Instrument;

use super::ViewPageQuery;
use crate::helpers::{OneBasedPage, OptionExt, RouteResult};
use crate::state::{AppState, ViewMode};
use crate::templates::{AppTemplate, IndexTemplate};

pub async fn index() -> IndexTemplate {
    IndexTemplate
}

pub async fn view_page_redirect(
    Path(session_id): Path<String>,
    Query(query): Query<ViewPageQuery>,
) -> RouteResult<Redirect> {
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
    Path((session_id, url_page)): Path<(String, OneBasedPage)>,
    Query(query): Query<ViewPageQuery>,
) -> RouteResult<AppTemplate> {
    let span = tracing::info_span!("view_page", %session_id, page = url_page.get());
    async move {
        let session = state
            .get_session(&session_id)
            .or_not_found("Session not found")?;
        let page = url_page.into_page_index(session.document())?;
        let snapshot = session
            .view_snapshot(page)
            .await
            .or_not_found("Session not found")?;
        let view_mode = ViewMode::from_query(query.mode.as_deref(), snapshot.settings.view_mode)?;

        Ok(AppTemplate::at_page(
            session_id,
            snapshot.original_filename,
            snapshot.page_count,
            page,
            snapshot.page_version.is_some(),
            snapshot.has_any_translations,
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

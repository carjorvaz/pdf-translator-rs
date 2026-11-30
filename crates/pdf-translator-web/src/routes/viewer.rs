use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::Instant;

use askama::Template;
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use pdf_translator_core::{
    PageIndex, render_page, render_page_webp, render_single_page_png_owned,
    render_single_page_webp_owned,
};
use tracing::{Instrument, error};

use super::{PageImageQuery, PageVariant, PageViewQuery, prefetch_links};
use crate::helpers::{
    OneBasedPage, OptionExt, RenderScale, ResultExt, RouteResult, SessionId, ZeroBasedPage,
    spawn_blocking_traced,
};
use crate::render_cache::RenderCacheError;
use crate::state::{AppState, ImageFormatTag, RenderCacheKey, ViewMode};
use crate::templates::{DownloadStatus, PageStatus, ViewModeTemplate, ViewerFragmentTemplate};

const IMAGE_VARY: &str = "Accept, DPR, Sec-CH-DPR";
const PUBLIC_RENDER_ERROR: &str = "Failed to render page image";

async fn render_viewer_fragment(
    state: &Arc<AppState>,
    session_id: SessionId,
    url_page: OneBasedPage,
    mode: Option<&str>,
    push_url_page: Option<OneBasedPage>,
) -> RouteResult<Response> {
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
    let view_mode = ViewMode::from_query(mode, snapshot.settings.view_mode)?;

    let template = ViewerFragmentTemplate::new(
        session_id,
        page,
        page_count,
        PageStatus::from_version(snapshot.page_version),
        DownloadStatus::from_has_translations(snapshot.has_any_translations),
        view_mode,
        snapshot.settings.auto_translate,
    );

    let html = template.render().or_internal_error()?;
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8");

    if let Some(target_page) = push_url_page {
        builder = builder.header(
            "hx-push-url",
            format!(
                "/view/{session_id}/{}?mode={}",
                target_page.get(),
                view_mode.query_value()
            ),
        );
    }

    if let Some(links) = prefetch_links(session_id, page, snapshot.page_count) {
        builder = builder.header(header::LINK, links);
    }

    builder.body(Body::from(html)).or_internal_error()
}

pub fn accepts_webp(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|range| {
            let mut parts = range.split(';');
            let is_webp = parts
                .next()
                .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("image/webp"));
            if !is_webp {
                return false;
            }

            parts
                .filter_map(|parameter| parameter.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("q"))
                .is_none_or(|(_, value)| {
                    value
                        .trim()
                        .parse::<f32>()
                        .is_ok_and(|quality| quality > 0.0)
                })
        })
}

pub fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|candidate| {
            let candidate = candidate.trim();
            candidate == "*" || candidate.strip_prefix("W/").unwrap_or(candidate) == etag
        })
}

fn image_response(status: StatusCode) -> axum::http::response::Builder {
    Response::builder()
        .status(status)
        .header("Accept-CH", "DPR")
        .header(header::VARY, IMAGE_VARY)
}

fn translated_not_ready() -> RouteResult<Response> {
    image_response(StatusCode::NOT_FOUND)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("Translated page not ready"))
        .or_internal_error()
}

fn translated_changed() -> RouteResult<Response> {
    image_response(StatusCode::CONFLICT)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Body::from("Translated page changed; retry request"))
        .or_internal_error()
}

fn render_single_page_pdf_bytes(
    pdf_bytes: Vec<u8>,
    format: ImageFormatTag,
    scale: RenderScale,
) -> pdf_translator_core::Result<Vec<u8>> {
    match format {
        ImageFormatTag::Webp => render_single_page_webp_owned(pdf_bytes, scale.as_f32()),
        ImageFormatTag::Png => render_single_page_png_owned(pdf_bytes, scale.as_f32()),
    }
}

pub async fn get_page_image(
    State(state): State<Arc<AppState>>,
    Path((session_id, page_param)): Path<(SessionId, ZeroBasedPage)>,
    Query(query): Query<PageImageQuery>,
    headers: HeaderMap,
) -> RouteResult<Response> {
    let variant = query.variant();
    let format = if accepts_webp(&headers) {
        ImageFormatTag::Webp
    } else {
        ImageFormatTag::Png
    };
    let scale = RenderScale::from_headers(&headers);
    let span = tracing::info_span!(
        "get_page_image",
        %session_id,
        page = page_param.get(),
        variant = variant.as_str(),
        format = format.as_str(),
        scale = scale.etag_tag(),
        cache_status = tracing::field::Empty,
        semaphore_wait_ms = tracing::field::Empty,
        bytes = tracing::field::Empty,
    );
    async move {
        let session = state
            .get_session(session_id)
            .or_not_found("Session not found")?;
        let page: PageIndex = page_param.into_page_index(session.document())?;

        if variant == PageVariant::Translated {
            // Retry once if the published snapshot changes mid-render so the
            // returned bytes always match the response ETag.
            for _ in 0..2 {
                let snapshot = session
                    .page_snapshot(page)
                    .await
                    .or_not_found("Session not found")?;
                let Some(snapshot) = snapshot else {
                    return translated_not_ready();
                };

                let etag = format!(
                    "\"{session_id}-{}-{}-{}-{}\"",
                    page.as_usize(),
                    snapshot.version().get(),
                    format.as_str(),
                    scale.etag_tag()
                );
                if if_none_match(&headers, &etag) {
                    let unchanged = session
                        .page_snapshot(page)
                        .await
                        .or_not_found("Session not found")?
                        .is_some_and(|current| Arc::ptr_eq(&current, &snapshot));
                    if unchanged {
                        tracing::Span::current().record("cache_status", "not_modified");
                        return image_response(StatusCode::NOT_MODIFIED)
                            .header(header::ETAG, etag)
                            .header(
                                header::CACHE_CONTROL,
                                "private, max-age=3600, must-revalidate",
                            )
                            .body(Body::empty())
                            .or_internal_error();
                    }
                    continue;
                }

                let cache_key = RenderCacheKey::Translated {
                    session_id: session.id(),
                    page,
                    version: snapshot.version(),
                    format,
                    scale,
                };
                let path = snapshot.path().to_path_buf();
                let outcome = state
                    .render_cache()
                    .get_or_render(cache_key, || {
                        let state = Arc::clone(&state);
                        let path = path.clone();
                        async move {
                            let pdf_bytes = match state.page_fs().read_file(path).await {
                                Ok(bytes) => bytes,
                                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                                    return Err(RenderCacheError::NotReady);
                                }
                                Err(error) => {
                                    error!(
                                        %session_id,
                                        page = page.as_usize(),
                                        "Failed to read translated page for render: {error}"
                                    );
                                    return Err(RenderCacheError::RenderFailed);
                                }
                            };

                            let wait_started = Instant::now();
                            let Ok(_permit) = state.render_semaphore().acquire().await else {
                                return Err(RenderCacheError::RenderFailed);
                            };
                            tracing::Span::current().record(
                                "semaphore_wait_ms",
                                wait_started.elapsed().as_secs_f64() * 1_000.0,
                            );

                            let rendered = spawn_blocking_traced(move || {
                                render_single_page_pdf_bytes(pdf_bytes, format, scale)
                            })
                            .await
                            .map_err(|join_error| {
                                error!(
                                    %session_id,
                                    page = page.as_usize(),
                                    "Translated page render task panicked: {join_error}"
                                );
                                RenderCacheError::RenderFailed
                            })?
                            .map_err(|render_error| {
                                error!(
                                    %session_id,
                                    page = page.as_usize(),
                                    "Failed to render translated page: {render_error}"
                                );
                                RenderCacheError::RenderFailed
                            })?;
                            Ok(Bytes::from(rendered))
                        }
                    })
                    .await;

                let outcome = match outcome {
                    Ok(outcome) => outcome,
                    Err(RenderCacheError::NotReady) => return translated_not_ready(),
                    Err(RenderCacheError::RenderFailed) => {
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            PUBLIC_RENDER_ERROR.to_string(),
                        ));
                    }
                };

                let unchanged = session
                    .page_snapshot(page)
                    .await
                    .or_not_found("Session not found")?
                    .is_some_and(|current| Arc::ptr_eq(&current, &snapshot));
                if !unchanged {
                    continue;
                }

                let cache_status = outcome.cache_status();
                let image_bytes = outcome.into_bytes();
                let current_span = tracing::Span::current();
                current_span.record("cache_status", cache_status);
                current_span.record("bytes", image_bytes.len());

                return image_response(StatusCode::OK)
                    .header(header::CONTENT_TYPE, format.content_type())
                    .header(header::ETAG, etag)
                    .header(
                        header::CACHE_CONTROL,
                        "private, max-age=3600, must-revalidate",
                    )
                    .body(Body::from(image_bytes))
                    .or_internal_error();
            }

            return translated_changed();
        }

        let etag = format!(
            "\"orig-{session_id}-{}-{}-{}\"",
            page.as_usize(),
            format.as_str(),
            scale.etag_tag()
        );
        if if_none_match(&headers, &etag) {
            tracing::Span::current().record("cache_status", "not_modified");
            return image_response(StatusCode::NOT_MODIFIED)
                .header(header::ETAG, etag)
                .header(header::CACHE_CONTROL, "private, max-age=3600, immutable")
                .body(Body::empty())
                .or_internal_error();
        }

        let cache_key = RenderCacheKey::Original {
            session_id: session.id(),
            page,
            format,
            scale,
        };
        let outcome = state
            .render_cache()
            .get_or_render(cache_key, || {
                let state = Arc::clone(&state);
                let doc = session.document().clone();
                async move {
                    let wait_started = Instant::now();
                    let Ok(_permit) = state.render_semaphore().acquire().await else {
                        return Err(RenderCacheError::RenderFailed);
                    };
                    tracing::Span::current().record(
                        "semaphore_wait_ms",
                        wait_started.elapsed().as_secs_f64() * 1_000.0,
                    );

                    let rendered = spawn_blocking_traced(move || match format {
                        ImageFormatTag::Webp => render_page_webp(&doc, page, scale.as_f32()),
                        ImageFormatTag::Png => render_page(&doc, page, scale.as_f32()),
                    })
                    .await
                    .map_err(|join_error| {
                        error!(
                            %session_id,
                            page = page.as_usize(),
                            "Original page render task panicked: {join_error}"
                        );
                        RenderCacheError::RenderFailed
                    })?
                    .map_err(|render_error| {
                        error!(
                            %session_id,
                            page = page.as_usize(),
                            "Failed to render original page: {render_error}"
                        );
                        RenderCacheError::RenderFailed
                    })?;
                    Ok(Bytes::from(rendered))
                }
            })
            .await
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    PUBLIC_RENDER_ERROR.to_string(),
                )
            })?;

        let cache_status = outcome.cache_status();
        let image_bytes = outcome.into_bytes();
        let current_span = tracing::Span::current();
        current_span.record("cache_status", cache_status);
        current_span.record("bytes", image_bytes.len());

        image_response(StatusCode::OK)
            .header(header::CONTENT_TYPE, format.content_type())
            .header(header::ETAG, etag)
            .header(header::CACHE_CONTROL, "private, max-age=3600, immutable")
            .body(Body::from(image_bytes))
            .or_internal_error()
    }
    .instrument(span)
    .await
}

pub async fn get_page_view(
    State(state): State<Arc<AppState>>,
    Path((session_id, url_page)): Path<(SessionId, OneBasedPage)>,
    Query(query): Query<PageViewQuery>,
) -> RouteResult<Response> {
    let span = tracing::info_span!("get_page_view", %session_id, page = url_page.get());
    render_viewer_fragment(&state, session_id, url_page, query.mode.as_deref(), None)
        .instrument(span)
        .await
}

pub async fn get_page_view_query(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<SessionId>,
    Query(query): Query<PageViewQuery>,
) -> RouteResult<Response> {
    let url_page = query
        .page
        .unwrap_or_else(|| OneBasedPage::new(NonZeroUsize::MIN));
    let span = tracing::info_span!("get_page_view_query", %session_id, page = url_page.get());
    render_viewer_fragment(
        &state,
        session_id,
        url_page,
        query.mode.as_deref(),
        Some(url_page),
    )
    .instrument(span)
    .await
}

pub async fn set_view_mode(
    State(state): State<Arc<AppState>>,
    Path((session_id, url_page, new_mode)): Path<(SessionId, OneBasedPage, ViewMode)>,
) -> RouteResult<ViewModeTemplate> {
    let span = tracing::info_span!(
        "set_view_mode",
        %session_id,
        page = url_page.get(),
        mode = new_mode.query_value()
    );
    async move {
        let session = state
            .get_session(session_id)
            .or_not_found("Session not found")?;
        let page = url_page.into_page_index(session.document())?;
        let snapshot = session
            .set_view_mode(page, new_mode)
            .await
            .or_not_found("Session not found")?;
        let page_count = NonZeroUsize::new(snapshot.page_count).ok_or_else(|| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Document contains no pages".to_string(),
            )
        })?;

        Ok(ViewModeTemplate::new(
            session_id,
            page,
            page_count,
            PageStatus::from_version(snapshot.page_version),
            snapshot.settings.auto_translate,
            new_mode,
        ))
    }
    .instrument(span)
    .await
}

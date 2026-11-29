//! Viewer routes: page HTML fragments, view-mode toggles, and DPR-aware image rendering.

use std::num::NonZeroUsize;
use std::sync::Arc;

use askama::Template;
use axum::{
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use pdf_translator_core::{
    PageIndex, render_page, render_page_webp, render_single_page_png, render_single_page_webp,
};
use tracing::Instrument;

use super::{PageImageQuery, PageViewQuery, prefetch_links};
use crate::helpers::{OneBasedPage, OptionExt, ResultExt, RouteResult, ZeroBasedPage};
use crate::state::{AppState, ImageFormatTag, RenderCacheKey, ViewMode};
use crate::templates::{ViewModeTemplate, ViewerFragmentTemplate};

const IMAGE_VARY: &str = "Accept, DPR, Sec-CH-DPR";

async fn render_viewer_fragment(
    state: &Arc<AppState>,
    session_id: String,
    url_page: OneBasedPage,
    mode: Option<&str>,
    push_url_page: Option<OneBasedPage>,
) -> RouteResult<Response> {
    let session = state
        .get_session(&session_id)
        .or_not_found("Session not found")?;
    let page = url_page.into_page_index(session.document())?;

    let snapshot = session
        .view_snapshot(page)
        .await
        .or_not_found("Session not found")?;
    let view_mode = ViewMode::from_query(mode, snapshot.settings.view_mode)?;

    let template = ViewerFragmentTemplate::new(
        session_id.clone(),
        page,
        snapshot.page_count,
        snapshot.page_version.is_some(),
        snapshot.has_any_translations,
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

    if let Some(links) = prefetch_links(&session_id, page, snapshot.page_count) {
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
    pdf_bytes: &[u8],
    format: ImageFormatTag,
    scale: f32,
) -> Result<Vec<u8>, String> {
    match format {
        ImageFormatTag::Webp => render_single_page_webp(pdf_bytes, scale),
        ImageFormatTag::Png => render_single_page_png(pdf_bytes, scale),
    }
    .map_err(|error| error.to_string())
}

pub async fn get_page_image(
    State(state): State<Arc<AppState>>,
    Path((session_id, page_param)): Path<(String, ZeroBasedPage)>,
    Query(query): Query<PageImageQuery>,
    headers: HeaderMap,
) -> RouteResult<Response> {
    let translated = query.translated.is_some();
    let span = tracing::info_span!(
        "get_page_image",
        %session_id,
        page = page_param.get(),
        translated
    );
    async move {
        let session = state
            .get_session(&session_id)
            .or_not_found("Session not found")?;
        let page: PageIndex = page_param.into_page_index(session.document())?;

        let format = if accepts_webp(&headers) {
            ImageFormatTag::Webp
        } else {
            ImageFormatTag::Png
        };

        let scale = headers
            .get("dpr")
            .or_else(|| headers.get("sec-ch-dpr"))
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<f32>().ok())
            .map_or(2.0_f32, |dpr| if dpr < 1.5 { 1.0 } else { 2.0 });
        let scale_bits = scale.to_bits();

        if translated {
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
                    "\"{session_id}-{}-{}-{}-{scale}\"",
                    page.as_usize(),
                    snapshot.version(),
                    format.as_str()
                );
                if if_none_match(&headers, &etag) {
                    let unchanged = session
                        .page_snapshot(page)
                        .await
                        .or_not_found("Session not found")?
                        .is_some_and(|current| Arc::ptr_eq(&current, &snapshot));
                    if unchanged {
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
                    scale_bits,
                };
                let image_bytes = if let Some(cached) = state.render_cache().get(&cache_key).await {
                    cached
                } else {
                    let pdf_bytes = match state
                        .page_fs()
                        .read_file(snapshot.path().to_path_buf())
                        .await
                    {
                        Ok(bytes) => bytes,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            return translated_not_ready();
                        }
                        Err(error) => {
                            return Err((StatusCode::INTERNAL_SERVER_ERROR, error.to_string()));
                        }
                    };

                    let _permit = state
                        .render_semaphore()
                        .acquire()
                        .await
                        .or_internal_error()?;
                    let rendered = tokio::task::spawn_blocking(move || {
                        render_single_page_pdf_bytes(&pdf_bytes, format, scale)
                    })
                    .await
                    .map_err(|error| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            format!("Render task panicked: {error}"),
                        )
                    })?
                    .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error))?;
                    let bytes = Bytes::from(rendered);
                    state.render_cache().insert(cache_key, bytes.clone()).await;
                    bytes
                };

                let unchanged = session
                    .page_snapshot(page)
                    .await
                    .or_not_found("Session not found")?
                    .is_some_and(|current| Arc::ptr_eq(&current, &snapshot));
                if !unchanged {
                    continue;
                }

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
            "\"orig-{session_id}-{}-{}-{scale}\"",
            page.as_usize(),
            format.as_str()
        );
        if if_none_match(&headers, &etag) {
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
            scale_bits,
        };
        let image_bytes = if let Some(cached) = state.render_cache().get(&cache_key).await {
            cached
        } else {
            let doc = session.document().clone();
            let _permit = state
                .render_semaphore()
                .acquire()
                .await
                .or_internal_error()?;
            let rendered = tokio::task::spawn_blocking(move || match format {
                ImageFormatTag::Webp => render_page_webp(&doc, page, scale),
                ImageFormatTag::Png => render_page(&doc, page, scale),
            })
            .await
            .map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Render task panicked: {error}"),
                )
            })?
            .or_internal_error()?;
            let bytes = Bytes::from(rendered);
            state.render_cache().insert(cache_key, bytes.clone()).await;
            bytes
        };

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
    Path((session_id, url_page)): Path<(String, OneBasedPage)>,
    Query(query): Query<PageViewQuery>,
) -> RouteResult<Response> {
    render_viewer_fragment(&state, session_id, url_page, query.mode.as_deref(), None).await
}

pub async fn get_page_view_query(
    State(state): State<Arc<AppState>>,
    Path(session_id): Path<String>,
    Query(query): Query<PageViewQuery>,
) -> RouteResult<Response> {
    let url_page = query
        .page
        .unwrap_or_else(|| OneBasedPage::new(NonZeroUsize::MIN));
    render_viewer_fragment(
        &state,
        session_id,
        url_page,
        query.mode.as_deref(),
        Some(url_page),
    )
    .await
}

pub async fn set_view_mode(
    State(state): State<Arc<AppState>>,
    Path((session_id, url_page, mode)): Path<(String, OneBasedPage, String)>,
) -> RouteResult<ViewModeTemplate> {
    let new_mode = match mode.as_str() {
        "both" => ViewMode::Both,
        "translated" => ViewMode::TranslatedOnly,
        _ => return Err((StatusCode::BAD_REQUEST, "Invalid view mode".to_string())),
    };

    let session = state
        .get_session(&session_id)
        .or_not_found("Session not found")?;
    let page = url_page.into_page_index(session.document())?;
    let snapshot = session
        .view_snapshot(page)
        .await
        .or_not_found("Session not found")?;

    Ok(ViewModeTemplate::new(
        session_id,
        page,
        snapshot.page_count,
        snapshot.page_version.is_some(),
        snapshot.settings.auto_translate,
        new_mode,
    ))
}

//! Library interface for `pdf-translator-web`, exposing router construction,
//! session actors, linear page storage, and templates for server startup and
//! integration/DST suites.

pub mod helpers;
pub mod page_store;
pub mod routes;
pub mod state;
pub mod templates;

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use tower::ServiceBuilder;
use tower_http::{
    compression::CompressionLayer, services::ServeDir, set_header::SetResponseHeaderLayer,
    trace::TraceLayer,
};

pub use page_store::{
    CleanupTracker, OutputBudget, OutputReservation, PageFs, PageStore, PublishedFile, RealPageFs,
    SessionSlots, SourceBudget, SourceReservation, StageError, StagedWrite, StagingSlot,
    StoredPage, WrittenStagedPage,
};
pub use state::{
    AppState, AppStateOptions, BatchSubscribeError, CreateSessionError, DownloadSnapshot,
    ImageFormatTag, JobState, MAX_RETAINED_SOURCE_BYTES, MAX_RETAINED_TRANSLATED_BYTES,
    MAX_SESSIONS, RenderCacheKey, SessionDiagnostics, SessionHandle, SessionSettings,
    SessionViewSnapshot, SettingsUpdate, StartBatchError, TranslatePageError, TranslatePageOutcome,
    ViewMode,
};

pub const UPLOAD_BODY_LIMIT: usize = 64 * 1024 * 1024;

pub fn resolve_static_dir(explicit_path: Option<&str>) -> PathBuf {
    if let Some(path) = explicit_path {
        return PathBuf::from(path);
    }

    let local_static = PathBuf::from("static");
    if local_static.exists() && local_static.is_dir() {
        return local_static;
    }

    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/static"))
}

/// Reject cross-site state-changing requests by verifying `Origin` against
/// `Host` and rejecting `Sec-Fetch-Site: cross-site`.
async fn origin_guard(request: Request<Body>, next: Next) -> Response {
    let headers = request.headers();

    let origin_allowed = match headers.get(header::ORIGIN) {
        Some(origin) => {
            let Some(origin_host) = origin.to_str().ok().and_then(origin_authority) else {
                return forbidden();
            };
            headers
                .get(header::HOST)
                .and_then(|host| host.to_str().ok())
                .is_some_and(|host| origin_host.eq_ignore_ascii_case(host))
        }
        None => true,
    };
    if !origin_allowed {
        return forbidden();
    }

    if headers
        .get("sec-fetch-site")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"cross-site"))
    {
        return forbidden();
    }

    next.run(request).await
}

/// Extract the `host[:port]` authority from a `scheme://authority` `Origin` header.
pub fn origin_authority(origin: &str) -> Option<&str> {
    origin
        .split_once("://")
        .map(|(_, authority)| authority.trim_end_matches('/'))
}

fn forbidden() -> Response {
    let mut response = Response::new(Body::from("Forbidden: cross-site request rejected"));
    *response.status_mut() = StatusCode::FORBIDDEN;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Build the Axum application router with CSRF origin checks on all
/// state-changing POST endpoints.
pub fn build_router(state: Arc<AppState>, static_dir: Option<&str>) -> Router<()> {
    Router::new()
        .route("/", get(routes::index))
        .route("/view/{session_id}", get(routes::view_page_redirect))
        .route("/view/{session_id}/{page}", get(routes::view_page))
        .merge(
            Router::new()
                .route("/api/upload", post(routes::upload_pdf))
                .route(
                    "/api/translate/{session_id}/{page}",
                    post(routes::translate_page),
                )
                .route(
                    "/api/prefetch/{session_id}/{page}",
                    post(routes::prefetch_page),
                )
                .route(
                    "/api/translate-all/{session_id}/start",
                    post(routes::start_translate_all),
                )
                .route("/api/settings/{session_id}", post(routes::update_settings))
                .route(
                    "/api/auto-translate/{session_id}",
                    post(routes::toggle_auto_translate),
                )
                .route(
                    "/api/view-mode/{session_id}/{page}/{mode}",
                    post(routes::set_view_mode),
                )
                .route_layer(middleware::from_fn(origin_guard)),
        )
        .route(
            "/api/page-view/{session_id}/{page}",
            get(routes::get_page_view),
        )
        .route(
            "/api/page-view/{session_id}",
            get(routes::get_page_view_query),
        )
        .route(
            "/api/translate-all/{session_id}/stream",
            get(routes::translate_all_stream),
        )
        .route("/api/page/{session_id}/{page}", get(routes::get_page_image))
        .route("/api/download/{session_id}", get(routes::download_pdf))
        .nest_service(
            "/static",
            ServiceBuilder::new()
                .layer(SetResponseHeaderLayer::if_not_present(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache"),
                ))
                .service(ServeDir::new(resolve_static_dir(static_dir))),
        )
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, max-age=0"),
        ))
        .layer(CompressionLayer::new())
        .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

pub mod helpers;
pub mod page_store;
pub mod render_cache;
pub mod routes;
pub mod state;
pub mod templates;

use std::io::Read as _;
use std::num::NonZeroU16;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{DefaultBodyLimit, Path as AxumPath},
    http::{HeaderName, HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use tower_http::{
    compression::CompressionLayer,
    set_header::SetResponseHeaderLayer,
    trace::{DefaultMakeSpan, DefaultOnFailure, DefaultOnRequest, DefaultOnResponse, TraceLayer},
};

use crate::helpers::spawn_blocking_traced;

pub use helpers::{RenderScale, SessionId};
pub use page_store::{
    CleanupTracker, MAX_STORED_PAGE_BYTES, OutputBudget, OutputReservation, PageFs, PageStore,
    PublishedFile, PublishedPhase, RealPageFs, SessionSlots, SourceBudget, SourceReservation,
    StageError, StagedPhase, StagedWrite, StagingSlot, StoredPage, TrackedDiskFile,
    WrittenStagedPage,
};
pub use render_cache::{RenderCacheError, RenderCacheHandle, RenderCacheOutcome};
pub use state::{
    AppState, AppStateOptions, AutoTranslateState, BatchSubscribeError, CreateSessionError,
    DownloadSnapshot, ImageFormatTag, JobState, MAX_RETAINED_SOURCE_BYTES,
    MAX_RETAINED_TRANSLATED_BYTES, MAX_SESSIONS, RenderCacheKey, SESSION_COMMAND_CAPACITY,
    SessionDiagnostics, SessionHandle, SessionSettings, SessionViewSnapshot, SettingsUpdate,
    StartBatchError, TranslatePageError, TranslatePageOutcome, ViewMode,
};

pub const UPLOAD_BODY_LIMIT: usize = 64 * 1024 * 1024;
const MAX_STATIC_ASSET_BYTES: u64 = 2 * 1024 * 1024;
const MAX_STATIC_FILENAME_BYTES: usize = 128;

const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self' 'unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'self'; frame-ancestors 'none'; form-action 'self'";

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

fn single_header(
    headers: &axum::http::HeaderMap,
    name: impl axum::http::header::AsHeaderName,
) -> Result<Option<&HeaderValue>, ()> {
    let mut values = headers.get_all(name).iter();
    let first = values.next();
    if values.next().is_some() {
        return Err(());
    }
    Ok(first)
}

async fn origin_guard(request: Request<Body>, next: Next) -> Response {
    let headers = request.headers();

    let Ok(host_header) = single_header(headers, header::HOST) else {
        return forbidden();
    };
    let Ok(origin_header) = single_header(headers, header::ORIGIN) else {
        return forbidden();
    };
    let Ok(fetch_site_header) = single_header(headers, "sec-fetch-site") else {
        return forbidden();
    };

    if let Some(origin) = origin_header {
        let Some(origin_host) = origin.to_str().ok().and_then(origin_authority) else {
            return forbidden();
        };
        let host_matches = host_header
            .and_then(|host| host.to_str().ok())
            .is_some_and(|host| origin_host.eq_ignore_ascii_case(host));
        if !host_matches {
            return forbidden();
        }
    }

    if let Some(fetch_site) = fetch_site_header {
        let allowed = fetch_site.to_str().ok().is_some_and(|value| {
            value.eq_ignore_ascii_case("same-origin") || value.eq_ignore_ascii_case("none")
        });
        if !allowed {
            return forbidden();
        }
    }

    next.run(request).await
}

fn valid_port(port: &str) -> bool {
    !port.is_empty()
        && port.bytes().all(|byte| byte.is_ascii_digit())
        && port.parse::<NonZeroU16>().is_ok()
}

pub fn origin_authority(origin: &str) -> Option<&str> {
    let (scheme, authority) = origin.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return None;
    }
    if authority.is_empty()
        || authority.bytes().any(|byte| {
            byte.is_ascii_control()
                || byte.is_ascii_whitespace()
                || matches!(byte, b'/' | b'?' | b'#' | b'@' | b'\\')
        })
    {
        return None;
    }

    if let Some(rest) = authority.strip_prefix('[') {
        let (ipv6, after) = rest.split_once(']')?;
        if ipv6.is_empty()
            || !ipv6
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.'))
        {
            return None;
        }
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            if !valid_port(port) {
                return None;
            }
        }
        return Some(authority);
    }

    let host = match authority.split_once(':') {
        Some((host, port)) => {
            if !valid_port(port) {
                return None;
            }
            host
        }
        None => authority,
    };
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || !host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
    {
        return None;
    }
    Some(authority)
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

fn not_found() -> Response {
    let mut response = Response::new(Body::from("Not Found"));
    *response.status_mut() = StatusCode::NOT_FOUND;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn static_asset_content_type(file_name: &str) -> Option<&'static str> {
    if file_name.is_empty()
        || file_name.len() > MAX_STATIC_FILENAME_BYTES
        || file_name.starts_with('.')
        || file_name.contains("..")
        || file_name
            .bytes()
            .any(|byte| matches!(byte, b'/' | b'\\' | b'\0') || byte.is_ascii_control())
    {
        return None;
    }
    let mut components = Path::new(file_name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return None;
    }
    match Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())?
    {
        "js" => Some("application/javascript; charset=utf-8"),
        "css" => Some("text/css; charset=utf-8"),
        "svg" => Some("image/svg+xml"),
        "png" => Some("image/png"),
        "ico" => Some("image/x-icon"),
        _ => None,
    }
}

fn read_static_asset_sync(static_dir: &Path, file_name: &str) -> Option<Vec<u8>> {
    let path = static_dir.join(file_name);
    let file = pdf_translator_core::config::open_regular_file_nofollow(&path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_STATIC_ASSET_BYTES {
        return None;
    }
    let initial_cap = usize::try_from(metadata.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(MAX_STATIC_ASSET_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= MAX_STATIC_ASSET_BYTES).then_some(bytes)
}

async fn serve_static_asset(
    AxumPath(file_name): AxumPath<String>,
    static_dir: Arc<PathBuf>,
) -> Response {
    let Some(content_type) = static_asset_content_type(&file_name) else {
        return not_found();
    };
    let read_result =
        spawn_blocking_traced(move || read_static_asset_sync(&static_dir, &file_name))
            .await
            .ok()
            .flatten();
    let Some(bytes) = read_result else {
        return not_found();
    };
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

pub fn build_router(state: Arc<AppState>, static_dir: Option<&str>) -> Router<()> {
    let static_root = Arc::new(resolve_static_dir(static_dir));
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
        .route(
            "/static/{file}",
            get({
                let static_root = Arc::clone(&static_root);
                move |path| serve_static_asset(path, Arc::clone(&static_root))
            }),
        )
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, max-age=0"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_FRAME_OPTIONS,
            HeaderValue::from_static("DENY"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("content-security-policy"),
            HeaderValue::from_static(CONTENT_SECURITY_POLICY),
        ))
        .layer(CompressionLayer::new())
        .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT))
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(tracing::Level::INFO))
                .on_request(DefaultOnRequest::new().level(tracing::Level::INFO))
                .on_response(DefaultOnResponse::new().level(tracing::Level::INFO))
                .on_failure(DefaultOnFailure::new().level(tracing::Level::ERROR)),
        )
        .with_state(state)
}

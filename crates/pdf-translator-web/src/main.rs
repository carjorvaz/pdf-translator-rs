//! PDF Translator Web - Web server for translating PDF documents.

mod helpers;
mod page_store;
mod routes;
mod state;
mod templates;

use anyhow::{Context, Result};
use axum::{
    Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{HeaderValue, Request, StatusCode, header},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use clap::Parser;
use pdf_translator_core::AppConfig;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceBuilder;
use tower_http::{
    compression::CompressionLayer, services::ServeDir, set_header::SetResponseHeaderLayer,
    trace::TraceLayer,
};
use tracing::{info, warn};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use state::AppState;

pub(crate) const UPLOAD_BODY_LIMIT: usize = 64 * 1024 * 1024;

/// Resolve the static files directory.
///
/// Priority:
/// 1. Explicit path if provided
/// 2. ./static if it exists
/// 3. Crate's built-in static directory
fn resolve_static_dir(explicit_path: Option<&str>) -> PathBuf {
    if let Some(path) = explicit_path {
        return PathBuf::from(path);
    }

    // Try ./static first (works in development and when running from crate dir)
    let local_static = PathBuf::from("static");
    if local_static.exists() && local_static.is_dir() {
        return local_static;
    }

    // Fall back to compiled-in path (useful for cargo run)
    PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/static"))
}

/// Reject cross-site state-changing requests (CSRF defense).
///
/// Browsers attach an `Origin` header to state-changing requests (form posts,
/// fetch, XHR) but not to same-origin navigations, and cross-site HTML forms
/// can POST here without any CORS preflight - so CORS alone is no defense.
/// This middleware verifies the request's origin instead:
///
/// * If an `Origin` header is present, its host:port must match the request's
///   `Host` header (case-insensitive). Requests without an `Origin` header
///   (curl, scripts, same-origin navigations) pass through.
/// * Defense in depth: `Sec-Fetch-Site: cross-site` is rejected whenever
///   present (browsers send it on every fetch/XHR/navigation request).
///
/// Tradeoff: behind a reverse proxy that rewrites `Host` to an internal
/// hostname, the browser's `Origin` (public host) will not match and
/// legitimate requests would be rejected. Proxies must preserve the original
/// `Host` header (e.g. nginx `proxy_set_header Host $host`).
async fn origin_guard(request: Request<Body>, next: Next) -> Response {
    let headers = request.headers();

    // Primary check: a present Origin must belong to this server.
    let origin_allowed = match headers.get(header::ORIGIN) {
        Some(origin) => {
            // Malformed origins (no "scheme://authority" shape, or the
            // literal "null" origin from sandboxed frames) fail closed.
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

    // Defense in depth: a browser-declared cross-site request is never
    // legitimate for a state-changing endpoint.
    if headers
        .get("sec-fetch-site")
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"cross-site"))
    {
        return forbidden();
    }

    next.run(request).await
}

/// Extract the host:port authority from an Origin header value
/// (e.g. "http://localhost:3000" -> "localhost:3000"). Returns `None` for
/// values that are not a valid "scheme://authority" origin.
fn origin_authority(origin: &str) -> Option<&str> {
    origin
        .split_once("://")
        .map(|(_, authority)| authority.trim_end_matches('/'))
}

/// Build a plain-text 403 response for rejected cross-site requests.
fn forbidden() -> Response {
    let mut response = Response::new(Body::from("Forbidden: cross-site request rejected"));
    *response.status_mut() = StatusCode::FORBIDDEN;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// Build the application router.
///
/// All state-changing endpoints (currently every POST route) are wrapped in
/// the origin-verification middleware; GET routes, the SSE stream and static
/// files are not.
fn build_router(state: Arc<AppState>, static_dir: Option<&str>) -> Router<()> {
    Router::new()
        // Pages
        .route("/", get(routes::index))
        .route("/view/{session_id}", get(routes::view_page_redirect))
        .route("/view/{session_id}/{page}", get(routes::view_page))
        // State-changing API endpoints (all POST) - protected by origin
        // verification so cross-site HTML forms cannot drive them.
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
        // API endpoints - HTML fragments (HTMX)
        .route(
            "/api/page-view/{session_id}/{page}",
            get(routes::get_page_view),
        )
        // Query-based page view for HTMX page input (hypermedia control)
        .route(
            "/api/page-view/{session_id}",
            get(routes::get_page_view_query),
        )
        // SSE translation progress stream (GET - not state-changing)
        .route(
            "/api/translate-all/{session_id}/stream",
            get(routes::translate_all_stream),
        )
        // API endpoints - binary responses
        .route("/api/page/{session_id}/{page}", get(routes::get_page_image))
        .route("/api/download/{session_id}", get(routes::download_pdf))
        // Static files with Cache-Control: no-cache (cache but always revalidate via ETag)
        .nest_service(
            "/static",
            ServiceBuilder::new()
                .layer(SetResponseHeaderLayer::if_not_present(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache"),
                ))
                .service(ServeDir::new(resolve_static_dir(static_dir))),
        )
        // Middleware
        // Cache-Control for HTML fragments - prevents bfcache issues with HTMX
        // (images/downloads set their own headers, so this only affects HTML)
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, max-age=0"),
        ))
        .layer(CompressionLayer::new()) // Gzip compression for responses
        .layer(DefaultBodyLimit::max(UPLOAD_BODY_LIMIT))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

#[derive(Parser, Debug)]
#[command(name = "pdf-translator-web")]
#[command(author, version, about = "PDF Translator Web Server", long_about = None)]
struct Args {
    /// Loopback IP address to bind to
    #[arg(long, default_value = "127.0.0.1")]
    host: IpAddr,

    /// Port to bind to
    #[arg(short, long, default_value = "3000")]
    port: u16,

    /// OpenAI API base URL
    #[arg(long, env = "OPENAI_API_BASE")]
    api_base: Option<String>,

    /// Model name for OpenAI-compatible API
    #[arg(long, env = "OPENAI_MODEL")]
    model: Option<String>,

    /// Config file containing translator settings and optional local font packs
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// Verbose output
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Static files directory (defaults to ./static or crate's static dir)
    #[arg(long, env = "STATIC_DIR")]
    static_dir: Option<String>,

    /// Clear translation cache on startup
    #[arg(long)]
    clear_cache: bool,
}

async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            warn!("Failed to install SIGINT handler: {error}");
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => {
                warn!("Failed to install SIGTERM handler: {error}");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }

    info!("Shutdown signal received");
}

#[tokio::main]
async fn main() -> Result<()> {
    // Load .env file if present (before parsing args so env vars are available)
    dotenvy::dotenv().ok();

    let args = Args::parse();

    if !args.host.is_loopback() {
        anyhow::bail!("refusing to bind non-loopback address {}", args.host);
    }

    let api_key = std::env::var("OPENAI_API_KEY").ok();

    // Setup logging with per-crate filtering
    // font_kit emits many "Error loading font from handle: Parse" warnings for
    // system fonts it can't parse - these are expected and noisy
    let default_level = match args.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(format!("{default_level},font_kit=error")));

    tracing_subscriber::registry()
        .with(fmt::layer().with_target(false))
        .with(filter)
        .init();

    // Clear cache if requested
    if args.clear_cache {
        match pdf_translator_core::clear_translation_cache() {
            Ok(count) => info!("Cleared {} cached translations", count),
            Err(e) => tracing::warn!("Failed to clear cache: {}", e),
        }
    }

    // Create application state (validates optional fonts and opens the cache).
    let mut config = if let Some(path) = args.config.as_ref() {
        AppConfig::from_file(path).context("Failed to load config file")?
    } else {
        AppConfig::load().context("Failed to load config file")?
    };
    if let Some(api_base) = args.api_base {
        config.translator.api_base = api_base;
    }
    if let Some(model) = args.model {
        config.translator.model = model;
    }
    if api_key.is_some() {
        config.translator.api_key = api_key;
    }
    let state =
        Arc::new(AppState::with_config(config).context("Failed to initialize application state")?);

    // Spawn background task for session cleanup (runs every 5 minutes)
    let cleanup_state = Arc::downgrade(&state);
    let cleanup_task = tokio::spawn(async move {
        let cleanup_interval = Duration::from_secs(5 * 60); // 5 minutes
        loop {
            tokio::time::sleep(cleanup_interval).await;
            let Some(state) = cleanup_state.upgrade() else {
                break;
            };
            state.cleanup_old_sessions().await;
            info!("Completed session cleanup");
        }
    });

    // Build router (state-changing routes are protected by origin verification)
    let app = build_router(state, args.static_dir.as_deref());

    let addr = SocketAddr::new(args.host, args.port);
    info!("Starting server at http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    cleanup_task.abort();
    let _ = cleanup_task.await;
    serve_result?;

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    fn test_state() -> Arc<AppState> {
        let config = AppConfig {
            cache: pdf_translator_core::config::CacheConfig {
                memory_enabled: true,
                disk_enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        Arc::new(AppState::with_config(config).unwrap())
    }

    fn app() -> Router<()> {
        build_router(test_state(), None)
    }

    /// Send a request straight at the router (no TCP/hyper layer, so no
    /// headers are added implicitly - Host must be set explicitly when the
    /// origin guard needs to compare against it).
    async fn send(
        router: Router<()>,
        method: &str,
        uri: &str,
        origin: Option<&str>,
        host: Option<&str>,
        fetch_site: Option<&str>,
    ) -> Response {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        if let Some(host) = host {
            builder = builder.header(header::HOST, host);
        }
        if let Some(site) = fetch_site {
            builder = builder.header("sec-fetch-site", site);
        }
        router
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn cross_site_origin_is_rejected() {
        let response = send(
            app(),
            "POST",
            "/api/upload",
            Some("https://evil.example"),
            Some("localhost:3000"),
            None,
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(
            text.contains("Forbidden"),
            "expected plain-text rejection, got: {text:?}"
        );
    }

    #[tokio::test]
    async fn same_origin_request_passes() {
        let response = send(
            app(),
            "POST",
            "/api/upload",
            Some("http://localhost:3000"),
            Some("localhost:3000"),
            None,
        )
        .await;
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn request_without_origin_passes() {
        let response = send(
            app(),
            "POST",
            "/api/upload",
            None,
            Some("localhost:3000"),
            None,
        )
        .await;
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn sec_fetch_site_cross_site_is_rejected() {
        // Same-origin Origin/Host, but the browser explicitly declares a
        // cross-site fetch - rejected by the defense-in-depth check.
        let response = send(
            app(),
            "POST",
            "/api/upload",
            Some("http://localhost:3000"),
            Some("localhost:3000"),
            Some("cross-site"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn get_routes_are_not_blocked() {
        // The origin guard only wraps state-changing routes.
        let response = send(
            app(),
            "GET",
            "/",
            Some("https://evil.example"),
            Some("localhost:3000"),
            Some("cross-site"),
        )
        .await;
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn origin_authority_extracts_host_and_port() {
        assert_eq!(
            origin_authority("http://localhost:3000"),
            Some("localhost:3000")
        );
        assert_eq!(
            origin_authority("https://evil.example"),
            Some("evil.example")
        );
        assert_eq!(origin_authority("null"), None);
        assert_eq!(origin_authority("no-scheme"), None);
    }
}

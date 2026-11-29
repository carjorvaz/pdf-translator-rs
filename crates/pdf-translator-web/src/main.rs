//! Binary entrypoint for `pdf-translator-web`.

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use pdf_translator_core::AppConfig;
use pdf_translator_web::{AppState, build_router};
use tracing::{info, warn};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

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
    dotenvy::dotenv().ok();

    let args = Args::parse();
    if !args.host.is_loopback() {
        anyhow::bail!("refusing to bind non-loopback address {}", args.host);
    }

    let api_key = std::env::var("OPENAI_API_KEY").ok();
    let default_level = match args.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level));
    let otlp = pdf_translator_core::init_otlp_from_env("pdf-translator-web")
        .context("Failed to initialize OTLP telemetry")?;
    let (otlp_layer, otlp_guard) = match otlp {
        Some((layer, guard)) => (Some(layer), Some(guard)),
        None => (None, None),
    };
    tracing_subscriber::registry()
        .with(fmt::layer().with_target(false).with_filter(filter))
        .with(otlp_layer.map(|layer| layer.with_filter(LevelFilter::INFO)))
        .init();

    if args.clear_cache {
        match pdf_translator_core::clear_translation_cache() {
            Ok(count) => info!("Cleared {} cached translations", count),
            Err(error) => warn!("Failed to clear cache: {error}"),
        }
    }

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

    let cleanup_state = Arc::downgrade(&state);
    let cleanup_task = tokio::spawn(async move {
        let cleanup_interval = Duration::from_secs(5 * 60);
        loop {
            tokio::time::sleep(cleanup_interval).await;
            let Some(state) = cleanup_state.upgrade() else {
                break;
            };
            state.cleanup_old_sessions().await;
            info!("Completed session cleanup");
        }
    });

    let app = build_router(Arc::clone(&state), args.static_dir.as_deref());
    let addr = SocketAddr::new(args.host, args.port);
    info!("Starting server at http://{addr}");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    cleanup_task.abort();
    let _ = cleanup_task.await;
    state.shutdown().await;
    if let Some(guard) = otlp_guard {
        guard.shutdown().await;
    }
    serve_result?;

    Ok(())
}

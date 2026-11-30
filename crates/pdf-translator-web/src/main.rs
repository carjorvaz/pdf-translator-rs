use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use pdf_translator_core::AppConfig;
use pdf_translator_core::config::DotEnv;
use pdf_translator_core::telemetry::init_otlp_from_env_with_dotenv;
use pdf_translator_web::{AppState, build_router};
use tracing::{info, warn};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

#[derive(Parser, Debug)]
#[command(name = "pdf-translator-web")]
#[command(author, version, about = "PDF Translator Web Server", long_about = None)]
struct Args {
    #[arg(
        long,
        default_value = "127.0.0.1",
        help = "Loopback IP address to bind to"
    )]
    host: IpAddr,

    #[arg(short, long, default_value = "3000", help = "Port to bind to")]
    port: u16,

    #[arg(long, env = "OPENAI_API_BASE", help = "OpenAI API base URL")]
    api_base: Option<String>,

    #[arg(
        long,
        env = "OPENAI_MODEL",
        help = "Model name for OpenAI-compatible API"
    )]
    model: Option<String>,

    #[arg(
        short,
        long,
        help = "Config file containing translator settings and optional local font packs"
    )]
    config: Option<PathBuf>,

    #[arg(short, long, action = clap::ArgAction::Count, help = "Verbose output")]
    verbose: u8,

    #[arg(
        long,
        env = "STATIC_DIR",
        help = "Static files directory (defaults to ./static or crate's static dir)"
    )]
    static_dir: Option<String>,

    #[arg(long, help = "Clear translation cache on startup")]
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
    let dotenv = DotEnv::load_cwd();
    let args = Args::parse();
    if !args.host.is_loopback() {
        anyhow::bail!("refusing to bind non-loopback address {}", args.host);
    }

    let api_key = dotenv
        .get_env("OPENAI_API_KEY")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let default_level = match args.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    let filter = match std::env::var("RUST_LOG") {
        Ok(_) => {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_level))
        }
        Err(std::env::VarError::NotUnicode(_)) => EnvFilter::new(default_level),
        Err(std::env::VarError::NotPresent) => dotenv
            .get("RUST_LOG")
            .filter(|directives| !directives.trim().is_empty())
            .and_then(|directives| EnvFilter::try_new(directives).ok())
            .unwrap_or_else(|| EnvFilter::new(default_level)),
    };
    let otlp = init_otlp_from_env_with_dotenv("pdf-translator-web", &dotenv)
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
    if let Some(api_base) = args
        .api_base
        .or_else(|| dotenv.get_env("OPENAI_API_BASE"))
        .filter(|value| !value.trim().is_empty())
    {
        config.translator.api_base = api_base;
    }
    if let Some(model) = args
        .model
        .or_else(|| dotenv.get_env("OPENAI_MODEL"))
        .filter(|value| !value.trim().is_empty())
    {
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

    let static_dir = args
        .static_dir
        .or_else(|| dotenv.get_env("STATIC_DIR"))
        .filter(|value| !value.trim().is_empty());
    let app = build_router(Arc::clone(&state), static_dir.as_deref());
    let addr = SocketAddr::new(args.host, args.port);
    info!("Starting server at http://{addr}");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    cleanup_task.abort();
    let (_, ()) = tokio::join!(cleanup_task, state.shutdown());
    if let Some(guard) = otlp_guard {
        guard.shutdown().await;
    }
    serve_result?;

    Ok(())
}

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::{IsTerminal, Write as _};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use futures::stream::{self, StreamExt};
use pdf_translator_core::config::DotEnv;
use pdf_translator_core::pdf::combine_pdfs;
use pdf_translator_core::telemetry::init_otlp_from_env_with_dotenv;
use pdf_translator_core::{
    ApiKey, AppConfig, FontRegistry, Lang, NormalizedRgb, PageIndex, PageOutcome, PdfDocument,
    PdfTranslator, PooledHttpClient, TranslateMode, TranslationCache, TranslationSource,
};
use tracing::{Instrument, Level, info, info_span, warn};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{fmt, prelude::*};

const DEFAULT_CONCURRENCY: usize = 4;
const MIN_CONCURRENCY: usize = 1;
const MAX_CONCURRENCY: usize = 16;
const MAX_PAGE_RANGE_COMPONENTS: usize = 4_096;
const MAX_TEMP_OUTPUT_ATTEMPTS: usize = 128;
const PROGRESS_BAR_WIDTH: usize = 32;
const PROGRESS_BAR_FILLED: &str = "################################";
const PROGRESS_BAR_EMPTY: &str = "--------------------------------";

struct CliProgress {
    total: usize,
    completed: usize,
    started: Instant,
    interactive: bool,
    finished: bool,
}

impl CliProgress {
    fn new(total: usize) -> Self {
        let progress = Self {
            total: total.max(1),
            completed: 0,
            started: Instant::now(),
            interactive: std::io::stderr().is_terminal(),
            finished: false,
        };
        progress.render();
        progress
    }

    fn println(&self, message: &str) {
        let mut stderr = std::io::stderr().lock();
        if self.interactive {
            let _ = write!(stderr, "\r\x1b[2K{message}\n");
            self.write_bar(&mut stderr);
        } else {
            let _ = writeln!(stderr, "{message}");
        }
        let _ = stderr.flush();
    }

    fn inc(&mut self) {
        self.completed = self.completed.saturating_add(1).min(self.total);
        self.render();
    }

    fn finish(&mut self, message: &str) {
        self.finished = true;
        if !self.interactive {
            return;
        }
        let mut stderr = std::io::stderr().lock();
        let elapsed = self.started.elapsed().as_secs();
        let _ = writeln!(
            stderr,
            "\r\x1b[2K[{elapsed:>3}s] {}/{} {message}",
            self.completed, self.total
        );
        let _ = stderr.flush();
    }

    fn render(&self) {
        if !self.interactive {
            return;
        }
        let mut stderr = std::io::stderr().lock();
        self.write_bar(&mut stderr);
        let _ = stderr.flush();
    }

    fn write_bar(&self, stderr: &mut impl std::io::Write) {
        let filled = self
            .completed
            .saturating_mul(PROGRESS_BAR_WIDTH)
            .checked_div(self.total)
            .unwrap_or(0)
            .min(PROGRESS_BAR_WIDTH);
        let empty = PROGRESS_BAR_WIDTH.saturating_sub(filled);
        let elapsed = self.started.elapsed().as_secs();
        let _ = write!(
            stderr,
            "\r\x1b[2K[{elapsed:>3}s] [{}{}] {}/{}",
            &PROGRESS_BAR_FILLED[..filled],
            &PROGRESS_BAR_EMPTY[..empty],
            self.completed,
            self.total
        );
    }
}

impl Drop for CliProgress {
    fn drop(&mut self) {
        if self.interactive && !self.finished {
            let mut stderr = std::io::stderr().lock();
            let _ = write!(stderr, "\r\x1b[2K");
            let _ = stderr.flush();
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ColorOption {
    DarkRed,
    Black,
    Blue,
    DarkGreen,
    Purple,
}

impl From<ColorOption> for NormalizedRgb {
    fn from(opt: ColorOption) -> Self {
        match opt {
            ColorOption::DarkRed => Self::DARK_RED,
            ColorOption::Black => Self::BLACK,
            ColorOption::Blue => Self::BLUE,
            ColorOption::DarkGreen => Self::DARK_GREEN,
            ColorOption::Purple => Self::PURPLE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PageConcurrency(usize);

impl PageConcurrency {
    const fn clamped(requested: usize) -> Self {
        if requested < MIN_CONCURRENCY {
            Self(MIN_CONCURRENCY)
        } else if requested > MAX_CONCURRENCY {
            Self(MAX_CONCURRENCY)
        } else {
            Self(requested)
        }
    }

    const fn get(self) -> usize {
        self.0
    }
}

struct TranslationSummary {
    pdf_pages: Vec<Vec<u8>>,
    fallback_pages: Vec<PageIndex>,
}

#[derive(Parser, Debug)]
#[command(name = "pdf-translate")]
#[command(author, version, about = "Translate PDF documents", long_about = None)]
struct Args {
    #[arg(required = true, help = "Input PDF file")]
    input: PathBuf,

    #[arg(short, long, help = "Output PDF file (default: `input-<target>.pdf`)")]
    output: Option<PathBuf>,

    #[arg(short = 's', long, help = "Source language code")]
    source: Option<String>,

    #[arg(short = 't', long, help = "Target language code")]
    target: Option<String>,

    #[arg(long, env = "OPENAI_API_BASE", help = "OpenAI API base URL")]
    api_base: Option<String>,

    #[arg(long, env = "OPENAI_API_KEY", help = "OpenAI API key")]
    api_key: Option<String>,

    #[arg(
        long,
        env = "OPENAI_MODEL",
        help = "Model name for OpenAI-compatible API"
    )]
    model: Option<String>,

    #[arg(long, value_enum, help = "Translation text color")]
    color: Option<ColorOption>,

    #[arg(short, long, help = "Config file path")]
    config: Option<PathBuf>,

    #[arg(short, long, action = clap::ArgAction::Count, help = "Verbose output")]
    verbose: u8,

    #[arg(
        long,
        help = "Translate only specific pages (e.g., \"1-5\" or \"1,3,5\")"
    )]
    pages: Option<String>,

    #[arg(
        long,
        default_value_t = DEFAULT_CONCURRENCY,
        help = "Maximum concurrent page translations (clamped to 1..=16)"
    )]
    concurrency: usize,

    #[arg(long, help = "Disable caching")]
    no_cache: bool,
}

async fn spawn_blocking_traced<F, R>(work: F) -> std::result::Result<R, tokio::task::JoinError>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, move || {
            let result = {
                let _entered = span.enter();
                work()
            };
            drop(span);
            result
        })
    })
    .await
}

fn parse_page_range(pages: &str, doc: &PdfDocument) -> Result<Vec<PageIndex>> {
    if pages.trim().is_empty() {
        bail!("Page range cannot be empty");
    }

    let total = doc.page_count();

    // Validate every component before expanding any range so malformed or
    // enormous endpoints fail fast without partial allocation.
    let mut ranges: Vec<RangeInclusive<usize>> = Vec::new();
    for component in pages.split(',') {
        if ranges.len() >= MAX_PAGE_RANGE_COMPONENTS {
            bail!("Page range exceeds the maximum of {MAX_PAGE_RANGE_COMPONENTS} components");
        }
        let component = component.trim();
        if component.is_empty() {
            bail!("Page range contains an empty component");
        }

        if let Some((start, end)) = component.split_once('-') {
            if start.is_empty() || end.is_empty() || end.contains('-') {
                bail!("Invalid page range: {component}");
            }
            let start = start.parse::<usize>().context("Invalid page range start")?;
            let end = end.parse::<usize>().context("Invalid page range end")?;
            validate_page(start, total)?;
            validate_page(end, total)?;
            if start > end {
                bail!("Page range is reversed: {component}");
            }
            ranges.push(start..=end);
        } else {
            let page = component.parse::<usize>().context("Invalid page number")?;
            validate_page(page, total)?;
            ranges.push(page..=page);
        }
    }

    let mut selected = BTreeSet::new();
    for range in ranges {
        for page in range {
            selected.insert(doc.page_index(page - 1)?);
        }
    }

    Ok(selected.into_iter().collect())
}

fn validate_page(page: usize, total: usize) -> Result<()> {
    if page == 0 {
        bail!("Page numbers start at 1");
    }
    if page > total {
        bail!("Page {page} is out of range for a {total}-page document");
    }
    Ok(())
}

fn output_parent(output: &Path) -> &Path {
    output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn resolved_output_path(input: &Path, output: Option<PathBuf>, target: &Lang) -> PathBuf {
    output.unwrap_or_else(|| {
        let stem = input
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("output");
        input.with_file_name(format!("{stem}-{target}.pdf"))
    })
}

fn reject_input_alias(input: &Path, output: &Path) -> Result<()> {
    let input_canonical = input
        .canonicalize()
        .with_context(|| format!("Failed to resolve input path: {}", input.display()))?;

    if output.exists() {
        let output_canonical = output
            .canonicalize()
            .with_context(|| format!("Failed to resolve output path: {}", output.display()))?;
        if input_canonical == output_canonical {
            bail!("Output path aliases the input PDF");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let input_metadata = std::fs::metadata(&input_canonical)?;
            let output_metadata = std::fs::metadata(&output_canonical)?;
            if input_metadata.dev() == output_metadata.dev()
                && input_metadata.ino() == output_metadata.ino()
            {
                bail!("Output path aliases the input PDF");
            }
        }
    } else {
        let parent = output_parent(output);
        let file_name = output.file_name().context("Output path must name a file")?;
        let resolved_output = parent
            .canonicalize()
            .with_context(|| format!("Failed to resolve output directory: {}", parent.display()))?
            .join(file_name);
        if input_canonical == resolved_output {
            bail!("Output path aliases the input PDF");
        }
    }

    Ok(())
}

fn create_temp_output(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    // Keep default permissions (0o666 & ~umask on Unix) so newly created output
    // matches standard CLI file creation behavior.
    options.open(path)
}

fn write_atomic(output: &Path, bytes: &[u8]) -> Result<()> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    let parent = output_parent(output);
    let file_name = output.file_name().context("Output path must name a file")?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("System clock is before the Unix epoch")?
        .as_nanos();
    let process_id = std::process::id();

    let (temp_path, mut temp_file) = (0..MAX_TEMP_OUTPUT_ATTEMPTS)
        .find_map(|attempt| {
            let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let mut temp_name = OsString::from(".");
            temp_name.push(file_name);
            temp_name.push(format!(".tmp-{process_id}-{timestamp}-{id}-{attempt}"));
            let path = parent.join(temp_name);
            match create_temp_output(&path) {
                Ok(file) => Some(Ok((path, file))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(error)),
            }
        })
        .context("Could not allocate a unique temporary output file")?
        .with_context(|| format!("Failed to create temporary output in {}", parent.display()))?;

    let staged = (|| -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            if let Ok(metadata) = std::fs::metadata(output) {
                let mode = metadata.permissions().mode();
                temp_file.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
        }
        temp_file.write_all(bytes)?;
        temp_file.sync_all()?;
        Ok(())
    })();
    drop(temp_file);

    if let Err(error) = staged {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error).context("Failed to stage translated PDF");
    }

    if let Err(error) = std::fs::rename(&temp_path, output) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error)
            .with_context(|| format!("Failed to persist output: {}", output.display()));
    }

    Ok(())
}

fn load_config(args: &Args, dotenv: &DotEnv) -> Result<AppConfig> {
    let mut config = if let Some(config_path) = &args.config {
        AppConfig::from_file(config_path).context("Failed to load config file")?
    } else {
        AppConfig::load().context("Failed to load config file")?
    };

    if let Some(source) = args.source.as_deref() {
        config.source_lang = Lang::new(source);
    }
    if let Some(target) = args.target.as_deref() {
        config.target_lang = Lang::new(target);
    }
    if let Some(color) = args.color {
        config.text_color = color.into();
    }
    if let Some(api_base) = args.api_base.clone().or_else(|| {
        dotenv
            .get_env("OPENAI_API_BASE")
            .filter(|value| !value.trim().is_empty())
    }) {
        config.translator.api_base = api_base;
    }
    if let Some(api_key) = args
        .api_key
        .clone()
        .or_else(|| dotenv.get_env("OPENAI_API_KEY"))
        && let Some(validated) = ApiKey::parse(&api_key).context("Invalid OPENAI_API_KEY")?
    {
        config.translator.api_key = Some(validated.as_str().to_owned());
    }
    if let Some(model) = args.model.clone().or_else(|| {
        dotenv
            .get_env("OPENAI_MODEL")
            .filter(|value| !value.trim().is_empty())
    }) {
        config.translator.model = model;
    }
    if args.no_cache {
        config.cache.memory_enabled = false;
        config.cache.disk_enabled = false;
    }

    Ok(config.normalized())
}

fn build_translator(config: &AppConfig) -> Result<Arc<PdfTranslator>> {
    let font_registry =
        FontRegistry::from_config(config).context("Failed to initialize font registry")?;
    font_registry
        .validate_target_language(&config.target_lang)
        .context("Failed to initialize translator")?;
    let http_client = PooledHttpClient::new().context("Failed to initialize HTTP client")?;
    let cache =
        TranslationCache::new(&config.cache).context("Failed to initialize translation cache")?;
    let translator = PdfTranslator::with_pooled_client_cache_and_registry(
        &http_client,
        config.clone(),
        cache,
        font_registry,
    )
    .context("Failed to initialize translator")?;
    Ok(Arc::new(translator))
}

async fn translate_pages(
    translator: Arc<PdfTranslator>,
    doc: PdfDocument,
    pages: &[PageIndex],
    concurrency: PageConcurrency,
    mode: TranslateMode,
    progress: &mut CliProgress,
) -> Result<TranslationSummary> {
    let mut ordered_pages: Vec<Option<Vec<u8>>> = vec![None; pages.len()];
    let mut fallback_pages: Vec<PageIndex> = Vec::new();

    let mut translation_stream = stream::iter(pages.iter().copied().enumerate())
        .map(|(slot, page_index)| {
            let translator = Arc::clone(&translator);
            let doc = doc.clone();
            let display_page = page_index.as_usize() + 1;
            let page_span = info_span!("cli_translate_page", page = display_page, slot);

            async move {
                let translated = translator
                    .translate_page_with_mode(&doc, page_index, mode)
                    .await
                    .with_context(|| format!("Failed to translate page {display_page}"))?;
                Ok::<_, anyhow::Error>((slot, translated))
            }
            .instrument(page_span)
        })
        .buffer_unordered(concurrency.get());

    while let Some(item) = translation_stream.next().await {
        let (slot, translated) = item?;
        let page_index = pages[slot];
        let display_page = page_index.as_usize() + 1;
        match translated.outcome {
            PageOutcome::Translated {
                source: TranslationSource::Cached,
            } => {
                progress.println(&format!("Page {display_page} (cached)"));
            }
            PageOutcome::Translated {
                source: TranslationSource::Fresh,
            } => {}
            PageOutcome::FallbackOriginal => {
                fallback_pages.push(page_index);
                warn!(
                    page = display_page,
                    "Overlay rendering failed; kept untranslated original page"
                );
                progress.println(&format!(
                    "Warning: page {display_page} overlay failed; kept untranslated original page"
                ));
            }
        }
        debug_assert!(ordered_pages[slot].is_none());
        ordered_pages[slot] = Some(translated.pdf_bytes);
        progress.inc();
    }

    fallback_pages.sort_unstable();
    let pdf_pages = ordered_pages
        .into_iter()
        .enumerate()
        .map(|(slot, bytes)| {
            bytes.with_context(|| {
                format!(
                    "Missing translated output for page {}",
                    pages[slot].as_usize() + 1
                )
            })
        })
        .collect::<Result<Vec<_>>>()?;

    Ok(TranslationSummary {
        pdf_pages,
        fallback_pages,
    })
}

fn format_page_list(pages: &[PageIndex]) -> String {
    let mut formatted = String::new();
    for (index, page) in pages.iter().enumerate() {
        if index > 0 {
            formatted.push_str(", ");
        }
        let _ = write!(formatted, "{}", page.as_usize() + 1);
    }
    formatted
}

#[tokio::main]
async fn main() -> Result<()> {
    let dotenv = DotEnv::load_cwd();
    let args = Args::parse();

    let log_level = match args.verbose {
        0 => Level::WARN,
        1 => Level::INFO,
        2 => Level::DEBUG,
        _ => Level::TRACE,
    };

    let otlp = init_otlp_from_env_with_dotenv("pdf-translate", &dotenv)
        .context("Failed to initialize OTLP telemetry")?;
    let (otlp_layer, otlp_guard) = match otlp {
        Some((layer, guard)) => (Some(layer), Some(guard)),
        None => (None, None),
    };
    let otlp_level = match log_level {
        Level::TRACE => LevelFilter::TRACE,
        Level::DEBUG => LevelFilter::DEBUG,
        Level::INFO | Level::WARN | Level::ERROR => LevelFilter::INFO,
    };
    tracing_subscriber::registry()
        .with(
            fmt::layer()
                .with_target(false)
                .with_writer(std::io::stderr)
                .with_filter(LevelFilter::from_level(log_level)),
        )
        .with(otlp_layer.map(|layer| layer.with_filter(otlp_level)))
        .init();

    let run_result = run_cli(args, &dotenv).await;
    if let Some(guard) = otlp_guard {
        guard.shutdown().await;
    }
    run_result
}

async fn run_cli(args: Args, dotenv: &DotEnv) -> Result<()> {
    let concurrency = PageConcurrency::clamped(args.concurrency);
    if concurrency.get() != args.concurrency {
        warn!(
            requested = args.concurrency,
            clamped = concurrency.get(),
            min = MIN_CONCURRENCY,
            max = MAX_CONCURRENCY,
            "Clamped --concurrency to supported bounds"
        );
    }

    let translate_mode = if args.no_cache {
        TranslateMode::ForceRefresh
    } else {
        TranslateMode::Cached
    };

    let config = load_config(&args, dotenv)?;
    let translator = build_translator(&config)?;

    let output_path = resolved_output_path(&args.input, args.output, &config.target_lang);
    reject_input_alias(&args.input, &output_path)?;

    let doc_span = info_span!(
        "translate_document",
        input = %args.input.display(),
        output = %output_path.display(),
        total_pages = tracing::field::Empty,
        selected_pages = tracing::field::Empty,
        concurrency = concurrency.get(),
        source_lang = %config.source_lang,
        target_lang = %config.target_lang,
    );

    async move {
        info!("Loading PDF: {}", args.input.display());
        let input_path = args.input;
        let display_input = input_path.display().to_string();
        let doc = spawn_blocking_traced(move || PdfDocument::from_file(&input_path))
            .await
            .context("PDF loading worker failed")?
            .with_context(|| format!("Failed to load PDF: {display_input}"))?;

        let total_pages = doc.page_count();
        let current_span = tracing::Span::current();
        current_span.record("total_pages", total_pages);
        info!("Document has {} pages", total_pages);

        let pages = if let Some(ref page_spec) = args.pages {
            parse_page_range(page_spec, &doc)?
        } else {
            (0..total_pages)
                .map(|page_num| doc.page_index(page_num))
                .collect::<pdf_translator_core::Result<Vec<_>>>()
                .context("Document contains an invalid page index")?
        };

        if pages.is_empty() {
            bail!("No valid pages to translate");
        }
        current_span.record("selected_pages", pages.len());
        info!(
            "Translating {} pages with concurrency {}",
            pages.len(),
            concurrency.get()
        );

        let mut progress = CliProgress::new(pages.len());

        let summary = translate_pages(
            translator,
            doc,
            &pages,
            concurrency,
            translate_mode,
            &mut progress,
        )
        .await?;

        if summary.fallback_pages.is_empty() {
            progress.finish("Translation complete");
        } else {
            progress.finish(&format!(
                "Completed with {} untranslated fallback page(s)",
                summary.fallback_pages.len()
            ));
        }

        let page_count = summary.pdf_pages.len();
        let pages_to_combine = summary.pdf_pages;
        let output_bytes = spawn_blocking_traced(move || combine_pdfs(&pages_to_combine))
            .instrument(info_span!("combine_pdf", pages = page_count))
            .await
            .context("PDF combine worker failed")?
            .context("Failed to combine translated pages")?;

        let write_span = info_span!(
            "write_output",
            path = %output_path.display(),
            bytes = output_bytes.len(),
        );
        let write_path = output_path.clone();
        spawn_blocking_traced(move || write_atomic(&write_path, &output_bytes))
            .instrument(write_span)
            .await
            .context("Output persistence worker failed")??;

        #[allow(clippy::print_stdout)]
        if summary.fallback_pages.is_empty() {
            println!("Translated PDF saved to: {}", output_path.display());
        } else {
            let page_list = format_page_list(&summary.fallback_pages);
            warn!(
                fallback_count = summary.fallback_pages.len(),
                pages = %page_list,
                "Some pages fell back to untranslated originals"
            );
            println!(
                "PDF saved to: {} (warning: {} page(s) fell back to untranslated original: {})",
                output_path.display(),
                summary.fallback_pages.len(),
                page_list
            );
        }

        Ok(())
    }
    .instrument(doc_span)
    .await
}

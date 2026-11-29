//! PDF Translator CLI - Command line tool for translating PDF documents.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use clap::{Parser, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
use pdf_translator_core::pdf::combine_pdfs;
use pdf_translator_core::{
    AppConfig, FontRegistry, Lang, OpenAiTranslator, PageIndex, PageOutcome, PdfDocument,
    PdfTranslator, TextColor, TranslatedPage, TranslationCache,
};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{Instrument, Level, info, info_span, warn};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::{fmt, prelude::*};

const DEFAULT_CONCURRENCY: usize = 4;
const MIN_CONCURRENCY: usize = 1;
const MAX_CONCURRENCY: usize = 16;
const MAX_PAGE_RANGE_COMPONENTS: usize = 4_096;
const MAX_TEMP_OUTPUT_ATTEMPTS: usize = 128;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ColorOption {
    DarkRed,
    Black,
    Blue,
    DarkGreen,
    Purple,
}

impl From<ColorOption> for TextColor {
    fn from(opt: ColorOption) -> Self {
        match opt {
            ColorOption::DarkRed => Self::dark_red(),
            ColorOption::Black => Self::black(),
            ColorOption::Blue => Self::blue(),
            ColorOption::DarkGreen => Self::dark_green(),
            ColorOption::Purple => Self::purple(),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachePolicy {
    Enabled,
    Disabled,
}

struct TranslationSummary {
    pdf_pages: Vec<Vec<u8>>,
    fallback_pages: Vec<usize>,
}

#[derive(Parser, Debug)]
#[command(name = "pdf-translate")]
#[command(author, version, about = "Translate PDF documents", long_about = None)]
struct Args {
    /// Input PDF file
    #[arg(required = true)]
    input: PathBuf,

    /// Output PDF file (default: `input-<target>.pdf`)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Source language code
    #[arg(short = 's', long)]
    source: Option<String>,

    /// Target language code
    #[arg(short = 't', long)]
    target: Option<String>,

    /// OpenAI API base URL
    #[arg(long, env = "OPENAI_API_BASE")]
    api_base: Option<String>,

    /// OpenAI API key
    #[arg(long, env = "OPENAI_API_KEY")]
    api_key: Option<String>,

    /// Model name for OpenAI-compatible API
    #[arg(long, env = "OPENAI_MODEL")]
    model: Option<String>,

    /// Translation text color
    #[arg(long, value_enum)]
    color: Option<ColorOption>,

    /// Config file path
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Verbose output
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Translate only specific pages (e.g., "1-5" or "1,3,5")
    #[arg(long)]
    pages: Option<String>,

    /// Maximum concurrent page translations (clamped to 1..=16)
    #[arg(long, default_value_t = DEFAULT_CONCURRENCY)]
    concurrency: usize,

    /// Disable caching
    #[arg(long)]
    no_cache: bool,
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
        // Preserve existing destination permissions across atomic replacement.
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

fn load_config(args: &Args) -> Result<AppConfig> {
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
    if let Some(api_base) = args.api_base.as_deref() {
        config.translator.api_base = api_base.to_string();
    }
    if let Some(api_key) = args.api_key.as_deref() {
        config.translator.api_key = Some(api_key.to_string());
    }
    if let Some(model) = args.model.as_deref() {
        config.translator.model = model.to_string();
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
    // Validate the target language before creating cache directories or clients.
    font_registry
        .validate_target_language(&config.target_lang)
        .context("Failed to initialize translator")?;
    let http_client =
        OpenAiTranslator::build_http_client().context("Failed to initialize HTTP client")?;
    let cache =
        TranslationCache::new(&config.cache).context("Failed to initialize translation cache")?;
    let translator = PdfTranslator::with_client_cache_and_registry(
        http_client,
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
    cache_policy: CachePolicy,
    pb: &ProgressBar,
) -> Result<TranslationSummary> {
    let semaphore = Arc::new(Semaphore::new(concurrency.get()));
    let mut join_set: JoinSet<Result<(usize, TranslatedPage)>> = JoinSet::new();
    let mut ordered_pages: Vec<Option<Vec<u8>>> = vec![None; pages.len()];
    let mut fallback_pages = Vec::new();
    let mut pending = pages.iter().copied().enumerate();

    loop {
        while join_set.len() < concurrency.get() {
            let Some((slot, page_index)) = pending.next() else {
                break;
            };
            let permit = Arc::clone(&semaphore)
                .acquire_owned()
                .await
                .context("Translation concurrency semaphore closed unexpectedly")?;
            let translator = Arc::clone(&translator);
            let doc = doc.clone();
            let display_page = page_index.as_usize() + 1;
            let page_span = info_span!("translate_page", page = display_page, slot);

            join_set.spawn(
                async move {
                    let translated = match cache_policy {
                        CachePolicy::Enabled => translator.translate_page(&doc, page_index).await,
                        CachePolicy::Disabled => {
                            translator
                                .translate_page_force(&doc, page_index, true)
                                .await
                        }
                    }
                    .with_context(|| format!("Failed to translate page {display_page}"));
                    drop(permit);
                    translated.map(|page| (slot, page))
                }
                .instrument(page_span),
            );
        }

        let Some(joined) = join_set.join_next().await else {
            break;
        };

        match joined {
            Ok(Ok((slot, translated))) => {
                let display_page = pages[slot].as_usize() + 1;
                match translated.outcome {
                    PageOutcome::Translated => {
                        if translated.from_cache {
                            pb.println(format!("Page {display_page} (cached)"));
                        }
                    }
                    PageOutcome::FallbackOriginal => {
                        fallback_pages.push(display_page);
                        warn!(
                            page = display_page,
                            "Overlay rendering failed; kept untranslated original page"
                        );
                        pb.println(format!(
                            "Warning: page {display_page} overlay failed; kept untranslated original page"
                        ));
                    }
                }
                debug_assert!(ordered_pages[slot].is_none());
                ordered_pages[slot] = Some(translated.pdf_bytes);
                pb.inc(1);
            }
            Ok(Err(error)) => {
                join_set.abort_all();
                return Err(error);
            }
            Err(join_error) => {
                join_set.abort_all();
                return Err(join_error).context("Page translation task failed");
            }
        }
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

fn format_page_list(pages: &[usize]) -> String {
    let mut formatted = String::new();
    for (index, page) in pages.iter().enumerate() {
        if index > 0 {
            formatted.push_str(", ");
        }
        let _ = write!(formatted, "{page}");
    }
    formatted
}

#[tokio::main]
async fn main() -> Result<()> {
    // Load .env before clap parses env-backed flags so process env > .env > config.
    dotenvy::dotenv().ok();

    let args = Args::parse();

    let log_level = match args.verbose {
        0 => Level::WARN,
        1 => Level::INFO,
        2 => Level::DEBUG,
        _ => Level::TRACE,
    };

    let otlp = pdf_translator_core::init_otlp_from_env("pdf-translate")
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

    let run_result = run_cli(args).await;
    if let Some(guard) = otlp_guard {
        guard.shutdown().await;
    }
    run_result
}

async fn run_cli(args: Args) -> Result<()> {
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

    let cache_policy = if args.no_cache {
        CachePolicy::Disabled
    } else {
        CachePolicy::Enabled
    };

    let config = load_config(&args)?;

    // Core validation runs before touching the input PDF or translation API.
    let translator = build_translator(&config)?;

    let output_path = resolved_output_path(&args.input, args.output, &config.target_lang);
    reject_input_alias(&args.input, &output_path)?;

    info!("Loading PDF: {}", args.input.display());
    let doc = PdfDocument::from_file(&args.input)
        .with_context(|| format!("Failed to load PDF: {}", args.input.display()))?;

    let total_pages = doc.page_count();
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

    let doc_span = info_span!(
        "translate_document",
        input = %args.input.display(),
        output = %output_path.display(),
        total_pages,
        selected_pages = pages.len(),
        concurrency = concurrency.get(),
        source_lang = %config.source_lang,
        target_lang = %config.target_lang,
    );

    async move {
        info!(
            "Translating {} pages with concurrency {}",
            pages.len(),
            concurrency.get()
        );

        let pb = ProgressBar::new(u64::try_from(pages.len()).unwrap_or(u64::MAX));
        if let Ok(style) = ProgressStyle::default_bar().template(
            "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {pos}/{len} ({eta})",
        ) {
            pb.set_style(style.progress_chars("#>-"));
        }

        let summary =
            translate_pages(translator, doc, &pages, concurrency, cache_policy, &pb).await?;

        if summary.fallback_pages.is_empty() {
            pb.finish_with_message("Translation complete");
        } else {
            pb.finish_with_message(format!(
                "Completed with {} untranslated fallback page(s)",
                summary.fallback_pages.len()
            ));
        }

        let page_count = summary.pdf_pages.len();
        let pages_to_combine = summary.pdf_pages;
        let output_bytes = tokio::task::spawn_blocking(move || combine_pdfs(&pages_to_combine))
            .instrument(info_span!("combine_pdf", pages = page_count))
            .await
            .context("PDF combine worker failed")?
            .context("Failed to combine translated pages")?;

        let write_path = output_path.clone();
        tokio::task::spawn_blocking(move || write_atomic(&write_path, &output_bytes))
            .await
            .context("Output persistence worker failed")??;

        // CLI output is intentional.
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

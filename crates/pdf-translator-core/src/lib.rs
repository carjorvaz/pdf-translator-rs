pub mod cache;
pub mod config;
pub mod error;
pub mod pdf;
pub mod telemetry;
pub mod translator;
pub mod util;

pub use cache::{
    BLOCK_CACHE_VERSION, BlockTranslationKey, BoundedCacheActor, BoundedCacheConfig, ContentKey,
    DigestKey, MAX_PAGE_CACHE_ENTRY_BYTES, RENDER_CACHE_VERSION, RenderedPageKey, TranslationCache,
    is_valid_pdf_payload,
};
pub use config::{
    ApiKey, AppConfig, DEFAULT_SOURCE_LANG, DEFAULT_TARGET_LANG, DiskCachePolicy, FontPackConfig,
    FontPackKind, Lang, LanguageOption, MAX_CONFIG_BYTES, MAX_MEMORY_MAX_MB, MAX_RETRY_COUNT,
    MAX_RETRY_DELAY_MS, MIN_MEMORY_MAX_MB, MemoryCachePolicy, NormalizedRgb, SourceLang, TextColor,
    TranslatorCacheIdentity, TranslatorConfig, source_languages, target_languages,
};
pub use error::{Error, Result};
pub use pdf::{
    BoundingBox, LineStructure, OverlayOptions, PageBackground, PageGeometry, PageIndex,
    PageRenderer, PageRotation, PageSize, PdfDocument, PdfOverlay, PlacedLine, PositionedLine,
    SourceLineStructure, TextAlignment, TextBlock, TextExtractor, TranslationOverlay, ValidRect,
    render_single_page_png, render_single_page_png_owned,
};
#[cfg(feature = "webp")]
pub use pdf::{render_single_page_webp, render_single_page_webp_owned};
pub use telemetry::{
    OTEL_EXPORTER_OTLP_ENDPOINT_ENV, OTEL_EXPORTER_OTLP_HEADERS_ENV,
    OTEL_EXPORTER_OTLP_TRACES_ENDPOINT_ENV, OTEL_SERVICE_NAME_ENV, OTLP_CHANNEL_CAPACITY,
    OtlpConfig, OtlpEndpoint, OtlpLayer, OtlpTelemetryGuard, current_trace_context,
    current_traceparent, init_otlp_from_env, init_otlp_layer, parse_traceparent,
};
pub use translator::{
    BatchTranslationItem, MAX_BATCH_BLOCKS, MAX_BATCH_INPUT_CHARS, OpenAiTranslator,
    PooledHttpClient, TranslateBatchFuture, TranslateFuture, Translator, ValidatedApiBase,
    create_translator, create_translator_with_client, create_translator_with_pooled_client,
};
pub use util::clear_translation_cache;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use futures::stream::{self, StreamExt};
use tracing::{Instrument, debug, error, info, info_span, warn};

const MAX_CONCURRENT_BLOCK_TRANSLATIONS: usize = 4;

enum BlockResolution {
    Cached(String),
    Pending { unique_index: usize },
}

struct UniqueBlockMiss {
    key: BlockTranslationKey,
    text: String,
    expected_line_count: Option<usize>,
}

#[derive(Clone)]
pub struct FontRegistry {
    fonts: Arc<pdf::font::FontCollection>,
}

impl FontRegistry {
    pub fn from_config(config: &AppConfig) -> Result<Self> {
        Ok(Self {
            fonts: Arc::new(pdf::font::FontCollection::new(&config.font_packs)?),
        })
    }

    pub fn validate_target_language(&self, target: &Lang) -> Result<()> {
        if target_languages()
            .iter()
            .any(|language| language.code == target.as_str())
            || self.fonts.supports_language(target.as_str())
        {
            Ok(())
        } else {
            Err(Error::PdfUnsupportedTargetLanguage(
                target.as_str().to_string(),
            ))
        }
    }

    pub fn available_target_languages(&self) -> Vec<LanguageOption> {
        let mut languages = target_languages();
        languages.extend(
            self.fonts
                .advertised_languages()
                .filter_map(config::optional_target),
        );
        languages
    }

    pub(crate) fn fonts(&self) -> Arc<pdf::font::FontCollection> {
        Arc::clone(&self.fonts)
    }

    fn render_identity(&self) -> Option<&[u8; 32]> {
        self.fonts.render_identity()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslateMode {
    Cached,
    ForceRefresh,
    Prefetch,
}

impl TranslateMode {
    const fn bypass_cache(self) -> bool {
        matches!(self, Self::ForceRefresh)
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Cached => "cached",
            Self::ForceRefresh => "force",
            Self::Prefetch => "prefetch",
        }
    }

    const fn log_suffix(self) -> &'static str {
        match self {
            Self::Cached => "",
            Self::ForceRefresh => " (forced)",
            Self::Prefetch => " (prefetch)",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationSource {
    Fresh,
    Cached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageOutcome {
    Translated { source: TranslationSource },
    FallbackOriginal,
}

pub struct TranslatedPage {
    pub page: PageIndex,
    pub pdf_bytes: Vec<u8>,
    pub outcome: PageOutcome,
}

impl TranslatedPage {
    const fn translated(page: PageIndex, pdf_bytes: Vec<u8>, source: TranslationSource) -> Self {
        Self {
            page,
            pdf_bytes,
            outcome: PageOutcome::Translated { source },
        }
    }

    const fn fallback(page: PageIndex, pdf_bytes: Vec<u8>) -> Self {
        Self {
            page,
            pdf_bytes,
            outcome: PageOutcome::FallbackOriginal,
        }
    }

    #[must_use]
    pub const fn from_cache(&self) -> bool {
        matches!(
            self.outcome,
            PageOutcome::Translated {
                source: TranslationSource::Cached
            }
        )
    }

    #[must_use]
    pub const fn source(&self) -> Option<TranslationSource> {
        match self.outcome {
            PageOutcome::Translated { source } => Some(source),
            PageOutcome::FallbackOriginal => None,
        }
    }
}

impl std::fmt::Debug for TranslatedPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranslatedPage")
            .field("page", &self.page)
            .field("pdf_bytes_len", &self.pdf_bytes.len())
            .field("outcome", &self.outcome)
            .finish()
    }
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

pub struct PdfTranslator {
    translator: Arc<dyn Translator>,
    cache: TranslationCache,
    config: AppConfig,
    font_registry: FontRegistry,
}

impl PdfTranslator {
    fn from_parts(
        translator: Arc<dyn Translator>,
        cache: TranslationCache,
        config: AppConfig,
        font_registry: FontRegistry,
    ) -> Result<Self> {
        let config = config.normalized();
        font_registry.validate_target_language(&config.target_lang)?;
        Ok(Self {
            translator,
            cache,
            config,
            font_registry,
        })
    }

    pub fn new(config: AppConfig) -> Result<Self> {
        let config = config.normalized();
        let font_registry = FontRegistry::from_config(&config)?;
        let translator = create_translator(&config.translator)?;
        let cache = TranslationCache::new(&config.cache)?;
        Self::from_parts(translator, cache, config, font_registry)
    }

    pub fn with_cache_and_font_registry(
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<Self> {
        let config = config.normalized();
        let translator = create_translator(&config.translator)?;
        Self::from_parts(translator, cache, config, font_registry)
    }

    pub fn with_client_cache_and_registry(
        client: reqwest::Client,
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<Self> {
        let config = config.normalized();
        let translator = create_translator_with_client(&config.translator, client)?;
        Self::from_parts(translator, cache, config, font_registry)
    }

    pub fn with_pooled_client_cache_and_registry(
        client: &PooledHttpClient,
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<Self> {
        let config = config.normalized();
        let translator = create_translator_with_pooled_client(&config.translator, client)?;
        Self::from_parts(translator, cache, config, font_registry)
    }

    pub fn with_translator(translator: Arc<dyn Translator>, config: AppConfig) -> Result<Self> {
        let config = config.normalized();
        let font_registry = FontRegistry::from_config(&config)?;
        let cache = TranslationCache::new(&config.cache)?;
        Self::from_parts(translator, cache, config, font_registry)
    }

    pub fn with_translator_and_cache(
        translator: Arc<dyn Translator>,
        cache: TranslationCache,
        config: AppConfig,
        font_registry: FontRegistry,
    ) -> Result<Self> {
        Self::from_parts(translator, cache, config, font_registry)
    }

    pub async fn translate_page(
        &self,
        doc: &PdfDocument,
        page: PageIndex,
    ) -> Result<TranslatedPage> {
        self.translate_page_with_mode(doc, page, TranslateMode::Cached)
            .await
    }

    pub async fn translate_page_prefetch(
        &self,
        doc: &PdfDocument,
        page: PageIndex,
    ) -> Result<TranslatedPage> {
        self.translate_page_with_mode(doc, page, TranslateMode::Prefetch)
            .await
    }

    pub async fn translate_page_with_mode(
        &self,
        doc: &PdfDocument,
        page_index: PageIndex,
        mode: TranslateMode,
    ) -> Result<TranslatedPage> {
        let page_num = page_index.as_usize();
        let page_span = info_span!(
            "translate_page",
            page = page_num,
            mode = mode.as_str(),
            blocks = tracing::field::Empty,
            from_cache = tracing::field::Empty,
            outcome = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
            error = tracing::field::Empty,
        );

        async move {
            let started = Instant::now();
            let result = self.translate_page_impl(doc, page_index, mode).await;
            let current = tracing::Span::current();
            current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
            match &result {
                Ok(translated) => {
                    current.record("from_cache", translated.from_cache());
                    current.record(
                        "outcome",
                        match translated.outcome {
                            PageOutcome::Translated { .. } => "translated",
                            PageOutcome::FallbackOriginal => "fallback_original",
                        },
                    );
                }
                Err(err) => {
                    current.record("error", tracing::field::display(err));
                }
            }
            result
        }
        .instrument(page_span)
        .await
    }

    async fn translate_page_impl(
        &self,
        doc: &PdfDocument,
        page_index: PageIndex,
        mode: TranslateMode,
    ) -> Result<TranslatedPage> {
        let force = mode.bypass_cache();
        let page_num = page_index.as_usize();
        let page_index = doc.page_index(page_num)?;

        let extraction_doc = doc.clone();
        let blocks = spawn_blocking_traced(move || {
            let extractor = pdf::TextExtractor::new(&extraction_doc);
            extractor.extract_page_blocks(page_index)
        })
        .await
        .map_err(|join_error| {
            error!(page = page_num, error = %join_error, "text extraction worker failed");
            Error::PdfTextExtraction {
                page: page_num,
                reason: "text extraction worker failed".to_string(),
            }
        })??;

        let text_len = blocks
            .iter()
            .try_fold(0usize, |total, block| total.checked_add(block.text.len()));
        let capacity = text_len
            .and_then(|length| length.checked_add(blocks.len().saturating_sub(1)))
            .ok_or_else(|| Error::CacheKeyGeneration("page text length overflow".to_string()))?;
        let mut page_text = String::new();
        page_text.try_reserve_exact(capacity).map_err(|_| {
            Error::CacheKeyGeneration("page text is too large to cache".to_string())
        })?;
        for (index, block) in blocks.iter().enumerate() {
            if index != 0 {
                page_text.push('\n');
            }
            page_text.push_str(&block.text);
        }

        let translator_identity = self.translator.cache_identity();
        let cache_key = self.font_registry.render_identity().map_or_else(
            || {
                RenderedPageKey::from_page(
                    doc.cache_id(),
                    page_index,
                    &page_text,
                    &translator_identity,
                    &self.config.source_lang,
                    &self.config.target_lang,
                    self.config.text_color,
                )
            },
            |render_identity| {
                RenderedPageKey::from_page_with_render_identity(
                    doc.cache_id(),
                    page_index,
                    &page_text,
                    &translator_identity,
                    &self.config.source_lang,
                    &self.config.target_lang,
                    self.config.text_color,
                    render_identity,
                )
            },
        );

        if !force && let Some(cached) = self.cache.get(&cache_key).await {
            debug!("Cache hit for page {}", page_num);
            return Ok(TranslatedPage::translated(
                page_index,
                cached.to_vec(),
                TranslationSource::Cached,
            ));
        }

        info!(
            "Translating page {} with {}{}",
            page_num,
            self.translator.name(),
            mode.log_suffix()
        );

        // Preserve deterministic source block order for layout & collision while
        // translating unique cache misses in bounded batches.
        let non_empty_blocks: Vec<pdf::TextBlock> = blocks
            .into_iter()
            .filter(|block| !block.text.trim().is_empty())
            .collect();

        let block_count = non_empty_blocks.len();
        tracing::Span::current().record("blocks", block_count);

        let blocks_span = info_span!(
            "translate_blocks",
            page = page_num,
            blocks = block_count,
            cache_hits = tracing::field::Empty,
            cache_misses = tracing::field::Empty,
            unique_misses = tracing::field::Empty,
            chunks = tracing::field::Empty,
            newly_translated = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
            error = tracing::field::Empty,
        );

        let translate_blocks_fut = async {
            let blocks_started = Instant::now();
            let translator = Arc::clone(&self.translator);
            let cache = self.cache.clone();
            let source_lang = self.config.source_lang.clone();
            let target_lang = self.config.target_lang.clone();

            let block_meta: Vec<(BlockTranslationKey, Option<usize>)> = non_empty_blocks
                .iter()
                .map(|block| {
                    let key = BlockTranslationKey::new(
                        &block.text,
                        &source_lang,
                        &target_lang,
                        &translator_identity,
                    );
                    let expected_line_count = match block.typed_line_structure() {
                        pdf::LineStructure::Semantic(rects) => Some(rects.len()),
                        pdf::LineStructure::Visual => None,
                    };
                    (key, expected_line_count)
                })
                .collect();

            let mut cached_by_key: HashMap<BlockTranslationKey, String> = HashMap::new();
            if !force && !block_meta.is_empty() {
                let mut unique_keys: Vec<BlockTranslationKey> =
                    Vec::with_capacity(block_meta.len());
                let mut seen_keys = HashSet::with_capacity(block_meta.len());
                for &(key, _) in &block_meta {
                    if seen_keys.insert(key) {
                        unique_keys.push(key);
                    }
                }
                let mut lookup_stream = stream::iter(unique_keys)
                    .map(|key| {
                        let cache = cache.clone();
                        async move { (key, cache.get_block(&key).await) }
                    })
                    .buffer_unordered(MAX_CONCURRENT_BLOCK_TRANSLATIONS);
                while let Some((key, value)) = lookup_stream.next().await {
                    if let Some(translated) = value {
                        cached_by_key.insert(key, translated);
                    }
                }
            }

            let mut cache_hits = 0usize;
            let mut cache_misses = 0usize;
            let mut resolutions: Vec<BlockResolution> = Vec::with_capacity(block_count);
            let mut unique_misses: Vec<UniqueBlockMiss> = Vec::new();
            let mut dedup_map: HashMap<(&str, Option<usize>), usize> = HashMap::new();

            for (block, &(block_key, expected_line_count)) in
                non_empty_blocks.iter().zip(&block_meta)
            {
                if let Some(cached_text) = cached_by_key.get(&block_key) {
                    cache_hits += 1;
                    resolutions.push(BlockResolution::Cached(cached_text.clone()));
                } else {
                    cache_misses += 1;
                    let dedup_key = (block.text.as_str(), expected_line_count);
                    let unique_index = if let Some(&existing) = dedup_map.get(&dedup_key) {
                        existing
                    } else {
                        let next = unique_misses.len();
                        dedup_map.insert(dedup_key, next);
                        unique_misses.push(UniqueBlockMiss {
                            key: block_key,
                            text: block.text.clone(),
                            expected_line_count,
                        });
                        next
                    };
                    resolutions.push(BlockResolution::Pending { unique_index });
                }
            }
            drop(dedup_map);

            let unique_count = unique_misses.len();
            let use_batch = translator.supports_batch() && unique_count > 0;
            let chunk_ranges = if use_batch {
                translator::partition_batch_ranges(&unique_misses, |miss| miss.text.chars().count())
            } else {
                Vec::new()
            };
            let chunk_count = if use_batch {
                chunk_ranges.len()
            } else {
                unique_count
            };

            let current = tracing::Span::current();
            current.record("cache_hits", cache_hits);
            current.record("cache_misses", cache_misses);
            current.record("unique_misses", unique_count);
            current.record("chunks", chunk_count);

            let mut translated_by_unique: Vec<Option<String>> = vec![None; unique_count];
            let mut newly_translated_blocks: Vec<(BlockTranslationKey, String)> =
                Vec::with_capacity(unique_count);

            if use_batch {
                let mut pending_iter = unique_misses.into_iter().enumerate();
                let mut chunk_batches: Vec<Vec<(usize, UniqueBlockMiss)>> =
                    Vec::with_capacity(chunk_ranges.len());
                for range in chunk_ranges {
                    let chunk_len = range.len();
                    let mut chunk = Vec::with_capacity(chunk_len);
                    for _ in 0..chunk_len {
                        if let Some(entry) = pending_iter.next() {
                            chunk.push(entry);
                        }
                    }
                    if !chunk.is_empty() {
                        chunk_batches.push(chunk);
                    }
                }

                let mut chunk_stream = stream::iter(chunk_batches)
                    .map(|chunk| {
                        let translator = Arc::clone(&translator);
                        let source_lang = source_lang.clone();
                        let target_lang = target_lang.clone();
                        async move {
                            let items: Vec<BatchTranslationItem<'_>> = chunk
                                .iter()
                                .enumerate()
                                .map(|(local_id, (_, miss))| {
                                    BatchTranslationItem::new(
                                        local_id,
                                        &miss.text,
                                        miss.expected_line_count,
                                    )
                                })
                                .collect();
                            let translated = translator
                                .translate_batch(&items, &source_lang, &target_lang)
                                .await?;
                            if translated.len() != chunk.len() {
                                return Err(Error::TranslationInvalidResponse(format!(
                                    "batch translator returned {} items for {} inputs",
                                    translated.len(),
                                    chunk.len()
                                )));
                            }
                            let mut paired = Vec::with_capacity(chunk.len());
                            for ((unique_idx, miss), text) in chunk.into_iter().zip(translated) {
                                if text.trim().is_empty() {
                                    return Err(Error::TranslationInvalidResponse(
                                        "Translator returned an empty block translation"
                                            .to_string(),
                                    ));
                                }
                                paired.push((unique_idx, miss.key, text));
                            }
                            Ok::<_, Error>(paired)
                        }
                    })
                    .buffer_unordered(MAX_CONCURRENT_BLOCK_TRANSLATIONS);

                while let Some(chunk_result) = chunk_stream.next().await {
                    match chunk_result {
                        Ok(entries) => {
                            for (unique_idx, key, text) in entries {
                                newly_translated_blocks.push((key, text.clone()));
                                if let Some(slot) = translated_by_unique.get_mut(unique_idx) {
                                    *slot = Some(text);
                                }
                            }
                        }
                        Err(err) => {
                            // Persist completed block translations so retries avoid duplicate LLM calls.
                            drop(chunk_stream);
                            self.cache
                                .insert_blocks_batch(&newly_translated_blocks)
                                .await;
                            let current = tracing::Span::current();
                            current.record("newly_translated", newly_translated_blocks.len());
                            current.record(
                                "duration_ms",
                                blocks_started.elapsed().as_secs_f64() * 1_000.0,
                            );
                            current.record("error", tracing::field::display(&err));
                            return Err(err);
                        }
                    }
                }
            } else if unique_count > 0 {
                let mut translation_stream = stream::iter(unique_misses.into_iter().enumerate())
                    .map(|(unique_idx, miss)| {
                        let translator = Arc::clone(&translator);
                        let source_lang = source_lang.clone();
                        let target_lang = target_lang.clone();
                        async move {
                            let translated = translator
                                .translate(&miss.text, &source_lang, &target_lang)
                                .await?;
                            if translated.trim().is_empty() {
                                return Err(Error::TranslationInvalidResponse(
                                    "Translator returned an empty block translation".to_string(),
                                ));
                            }
                            Ok::<_, Error>((unique_idx, miss.key, translated))
                        }
                    })
                    .buffer_unordered(MAX_CONCURRENT_BLOCK_TRANSLATIONS);

                while let Some(item) = translation_stream.next().await {
                    match item {
                        Ok((unique_idx, key, text)) => {
                            newly_translated_blocks.push((key, text.clone()));
                            if let Some(slot) = translated_by_unique.get_mut(unique_idx) {
                                *slot = Some(text);
                            }
                        }
                        Err(err) => {
                            // Persist completed block translations so retries avoid duplicate LLM calls.
                            drop(translation_stream);
                            self.cache
                                .insert_blocks_batch(&newly_translated_blocks)
                                .await;
                            let current = tracing::Span::current();
                            current.record("newly_translated", newly_translated_blocks.len());
                            current.record(
                                "duration_ms",
                                blocks_started.elapsed().as_secs_f64() * 1_000.0,
                            );
                            current.record("error", tracing::field::display(&err));
                            return Err(err);
                        }
                    }
                }
            }

            let mut overlays: Vec<pdf::overlay::TranslationOverlay> =
                Vec::with_capacity(block_count);
            for (block, resolution) in non_empty_blocks.into_iter().zip(resolutions) {
                let translated = match resolution {
                    BlockResolution::Cached(text) => text,
                    BlockResolution::Pending { unique_index } => translated_by_unique
                        .get(unique_index)
                        .and_then(Option::as_ref)
                        .cloned()
                        .ok_or_else(|| {
                            Error::TranslationInvalidResponse(
                                "missing translation for deduplicated block".to_string(),
                            )
                        })?,
                };
                overlays.push(pdf::overlay::TranslationOverlay {
                    bbox: block.bbox,
                    translated,
                    font_size: block.font_size,
                    alignment: block.alignment,
                    source_line_bboxes: block.line_bboxes,
                    source_line_structure: block.line_structure,
                });
            }

            let current = tracing::Span::current();
            current.record("newly_translated", newly_translated_blocks.len());
            current.record(
                "duration_ms",
                blocks_started.elapsed().as_secs_f64() * 1_000.0,
            );
            Ok((overlays, newly_translated_blocks))
        }
        .instrument(blocks_span);

        let background_fut = async {
            if block_count == 0 {
                return None;
            }
            let bg_doc = doc.clone();
            match spawn_blocking_traced(move || {
                pdf::PageBackground::render_from_doc(&bg_doc, page_index)
            })
            .await
            {
                Ok(Ok(bg)) => Some(bg),
                Ok(Err(err)) => {
                    warn!(
                        page = page_num,
                        error = %err,
                        "Background sampling failed; falling back to white overlay covers"
                    );
                    None
                }
                Err(join_error) => {
                    error!(
                        page = page_num,
                        error = %join_error,
                        "Background sampling worker failed; falling back to white overlay covers"
                    );
                    None
                }
            }
        };

        let (translate_result, background) = tokio::join!(translate_blocks_fut, background_fut);
        let (overlays, newly_translated_blocks) = translate_result?;

        let overlay_options = OverlayOptions {
            text_color: self.config.text_color,
            language: Some(self.config.target_lang.as_str().to_string()),
            ..Default::default()
        };
        let overlay_doc = doc.clone();
        let font_registry = self.font_registry.clone();
        let overlay_result = spawn_blocking_traced(move || {
            let overlay = PdfOverlay::from_registry(overlay_options, &font_registry);
            overlay.apply_overlays_for_document_with_background(
                &overlay_doc,
                page_index,
                &overlays,
                background.as_ref(),
            )
        })
        .await;

        match overlay_result {
            Ok(Ok(pdf_bytes)) => {
                tokio::join!(
                    self.cache.insert_blocks_batch(&newly_translated_blocks),
                    self.cache.insert(&cache_key, pdf_bytes.clone()),
                );
                Ok(TranslatedPage::translated(
                    page_index,
                    pdf_bytes,
                    TranslationSource::Fresh,
                ))
            }
            Ok(Err(err)) => {
                // Fall back to the single requested original page without poisoning L1 or L2 caches.
                warn!(
                    "Page {} overlay failed ({}); falling back to untranslated single page",
                    page_num, err
                );
                let fallback_bytes = Self::extract_fallback_page(doc.clone(), page_index).await?;
                Ok(TranslatedPage::fallback(page_index, fallback_bytes))
            }
            Err(join_error) => {
                error!(
                    page = page_num,
                    error = %join_error,
                    "Page overlay worker panicked or was cancelled"
                );
                Err(Error::PdfOverlay(format!(
                    "overlay worker failed: {join_error}"
                )))
            }
        }
    }

    async fn extract_fallback_page(doc: PdfDocument, page_index: PageIndex) -> Result<Vec<u8>> {
        spawn_blocking_traced(move || {
            pdf::overlay::extract_single_page_from_document(&doc, page_index)
        })
        .await
        .map_err(|join_error| {
            error!(
                page = page_index.as_usize(),
                error = %join_error,
                "fallback single-page extraction worker failed"
            );
            Error::PdfOverlay("fallback single-page extraction worker failed".to_string())
        })?
    }

    pub const fn config(&self) -> &AppConfig {
        &self.config
    }
}

pub fn render_page(doc: &PdfDocument, page: PageIndex, scale: f32) -> Result<Vec<u8>> {
    let renderer = PageRenderer::with_scale(doc, scale);
    renderer.render_page_png(page)
}

#[cfg(feature = "webp")]
pub fn render_page_webp(doc: &PdfDocument, page: PageIndex, scale: f32) -> Result<Vec<u8>> {
    let renderer = PageRenderer::with_scale(doc, scale);
    renderer.render_page_webp(page)
}

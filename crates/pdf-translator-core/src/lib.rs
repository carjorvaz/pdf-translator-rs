//! Core PDF translation pipeline: extraction, OpenAI-compatible translation,
//! layered caching, OpenType shaping/layout, and PDF overlay rendering.

pub mod cache;
pub mod config;
pub mod error;
pub mod pdf;
pub mod telemetry;
pub mod translator;
pub mod util;

pub use cache::{
    BLOCK_CACHE_VERSION, BlockTranslationKey, ContentKey, RENDER_CACHE_VERSION, RenderedPageKey,
    TranslationCache,
};
pub use config::{
    AppConfig, DEFAULT_SOURCE_LANG, DEFAULT_TARGET_LANG, FontPackConfig, FontPackKind, Lang,
    LanguageOption, MAX_MEMORY_MAX_MB, MAX_RETRY_COUNT, MAX_RETRY_DELAY_MS, MIN_MEMORY_MAX_MB,
    NormalizedRgb, TextColor, TranslatorCacheIdentity, TranslatorConfig, source_languages,
    target_languages,
};
pub use error::{Error, Result};
#[cfg(feature = "webp")]
pub use pdf::render_single_page_webp;
pub use pdf::{
    BoundingBox, LineStructure, OverlayOptions, PageGeometry, PageIndex, PageRenderer,
    PageRotation, PageSize, PdfDocument, PdfOverlay, PlacedLine, PositionedLine,
    SourceLineStructure, TextAlignment, TextBlock, TextExtractor, TranslationOverlay, ValidRect,
    render_single_page_png,
};
pub use telemetry::{
    OTEL_EXPORTER_OTLP_ENDPOINT_ENV, OTEL_SERVICE_NAME_ENV, OTLP_CHANNEL_CAPACITY, OtlpConfig,
    OtlpEndpoint, OtlpLayer, OtlpTelemetryGuard, init_otlp_from_env, init_otlp_layer,
};
pub use translator::{
    OpenAiTranslator, Translator, ValidatedApiBase, create_translator,
    create_translator_with_client,
};
pub use util::clear_translation_cache;

use std::sync::Arc;

use futures::stream::{self, StreamExt};
use tracing::{debug, info, warn};

/// Upper bound on concurrent LLM requests issued for text blocks on a single page.
const MAX_CONCURRENT_BLOCK_TRANSLATIONS: usize = 4;

/// Validated, immutable snapshot of bundled and optional font bytes.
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

/// Whether page translation produced overlaid output or fell back to the
/// single-page untranslated original after an overlay error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageOutcome {
    Translated,
    FallbackOriginal,
}

pub struct TranslatedPage {
    pub page: PageIndex,
    pub pdf_bytes: Vec<u8>,
    pub from_cache: bool,
    pub outcome: PageOutcome,
}

impl std::fmt::Debug for TranslatedPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TranslatedPage")
            .field("page", &self.page)
            .field("pdf_bytes_len", &self.pdf_bytes.len())
            .field("from_cache", &self.from_cache)
            .field("outcome", &self.outcome)
            .finish()
    }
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

    /// Create a translator sharing an existing pooled HTTP client, cache, and
    /// startup font registry.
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
        self.translate_page_impl(doc, page, false, None).await
    }

    pub async fn translate_page_force(
        &self,
        doc: &PdfDocument,
        page: PageIndex,
        force: bool,
    ) -> Result<TranslatedPage> {
        self.translate_page_impl(doc, page, force, None).await
    }

    pub async fn translate_page_prefetch(
        &self,
        doc: &PdfDocument,
        page: PageIndex,
    ) -> Result<TranslatedPage> {
        self.translate_page_impl(doc, page, false, Some("(prefetch)"))
            .await
    }

    async fn translate_page_impl(
        &self,
        doc: &PdfDocument,
        page_index: PageIndex,
        force: bool,
        label: Option<&str>,
    ) -> Result<TranslatedPage> {
        let page_num = page_index.as_usize();
        let page_index = doc.page_index(page_num)?;

        let extraction_doc = doc.clone();
        let extraction_span = tracing::Span::current();
        let extraction_dispatch = tracing::dispatcher::get_default(Clone::clone);
        let blocks = tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&extraction_dispatch, || {
                let _entered = extraction_span.enter();
                let extractor = pdf::TextExtractor::new(&extraction_doc);
                extractor.extract_page_blocks(page_index)
            })
        })
        .await
        .map_err(|_| Error::PdfTextExtraction {
            page: page_num,
            reason: "text extraction worker failed".to_string(),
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
            return Ok(TranslatedPage {
                page: page_index,
                pdf_bytes: cached.to_vec(),
                from_cache: true,
                outcome: PageOutcome::Translated,
            });
        }

        info!(
            "Translating page {} with {}{}{}",
            page_num,
            self.translator.name(),
            if force { " (forced)" } else { "" },
            label.unwrap_or("")
        );

        // Translate non-empty blocks concurrently with bounded parallelism while
        // preserving deterministic source block order for layout & collision.
        let indexed_blocks: Vec<(usize, pdf::TextBlock)> = blocks
            .into_iter()
            .filter(|block| !block.text.trim().is_empty())
            .enumerate()
            .collect();

        let translator = Arc::clone(&self.translator);
        let cache = self.cache.clone();
        let source_lang = self.config.source_lang.clone();
        let target_lang = self.config.target_lang.clone();
        let block_count = indexed_blocks.len();
        let mut translation_stream = stream::iter(indexed_blocks)
            .map(|(index, block)| {
                let translator = Arc::clone(&translator);
                let cache = cache.clone();
                let source_lang = source_lang.clone();
                let target_lang = target_lang.clone();
                let block_key = BlockTranslationKey::new(
                    &block.text,
                    &source_lang,
                    &target_lang,
                    &translator_identity,
                );
                async move {
                    if !force && let Some(cached_text) = cache.get_block(&block_key).await {
                        return Ok::<_, Error>((index, block_key, cached_text, block, false));
                    }

                    let translated = translator
                        .translate(&block.text, &source_lang, &target_lang)
                        .await?;
                    if translated.trim().is_empty() {
                        return Err(Error::TranslationInvalidResponse(
                            "Translator returned an empty block translation".to_string(),
                        ));
                    }
                    Ok::<_, Error>((index, block_key, translated, block, true))
                }
            })
            .buffer_unordered(MAX_CONCURRENT_BLOCK_TRANSLATIONS);

        let mut translated_overlays: Vec<(usize, pdf::overlay::TranslationOverlay)> =
            Vec::with_capacity(block_count);
        let mut newly_translated_blocks: Vec<(BlockTranslationKey, String)> = Vec::new();

        while let Some(item) = translation_stream.next().await {
            match item {
                Ok((index, block_key, translated, block, newly_translated)) => {
                    if newly_translated {
                        newly_translated_blocks.push((block_key, translated.clone()));
                    }
                    translated_overlays.push((
                        index,
                        pdf::overlay::TranslationOverlay {
                            bbox: block.bbox,
                            translated,
                            font_size: block.font_size,
                            alignment: block.alignment,
                            source_line_bboxes: block.line_bboxes,
                            source_line_structure: block.line_structure,
                        },
                    ));
                }
                Err(error) => {
                    // Stop scheduling remaining blocks, but persist completed
                    // block translations so retries avoid duplicate LLM calls.
                    drop(translation_stream);
                    self.cache_translated_blocks(&newly_translated_blocks).await;
                    return Err(error);
                }
            }
        }
        translated_overlays.sort_unstable_by_key(|(index, _)| *index);
        let overlays: Vec<pdf::overlay::TranslationOverlay> = translated_overlays
            .into_iter()
            .map(|(_, overlay)| overlay)
            .collect();

        let overlay_options = OverlayOptions {
            text_color: self.config.text_color,
            language: Some(self.config.target_lang.as_str().to_string()),
            ..Default::default()
        };
        let pdf_data = doc.bytes_arc();
        let overlay_pdf_data = Arc::clone(&pdf_data);
        let font_registry = self.font_registry.clone();
        let overlay_span = tracing::Span::current();
        let overlay_dispatch = tracing::dispatcher::get_default(Clone::clone);
        let overlay_result = tokio::task::spawn_blocking(move || {
            tracing::dispatcher::with_default(&overlay_dispatch, || {
                let _entered = overlay_span.enter();
                let overlay = PdfOverlay::from_registry(overlay_options, &font_registry);
                overlay.apply_overlays(overlay_pdf_data.as_slice(), page_index, &overlays)
            })
        })
        .await;

        match overlay_result {
            Ok(Ok(pdf_bytes)) => {
                tokio::join!(
                    self.cache_translated_blocks(&newly_translated_blocks),
                    self.cache.insert(&cache_key, pdf_bytes.clone()),
                );
                Ok(TranslatedPage {
                    page: page_index,
                    pdf_bytes,
                    from_cache: false,
                    outcome: PageOutcome::Translated,
                })
            }
            Ok(Err(error)) => {
                // Fall back to the single requested original page (never the
                // full multi-page source PDF) and never poison L1 or L2 caches.
                warn!(
                    "Page {} overlay failed ({}); falling back to untranslated single page",
                    page_num, error
                );
                let fallback_bytes = Self::extract_fallback_page(pdf_data, page_index).await?;
                Ok(TranslatedPage {
                    page: page_index,
                    pdf_bytes: fallback_bytes,
                    from_cache: false,
                    outcome: PageOutcome::FallbackOriginal,
                })
            }
            Err(join_error) => {
                warn!(
                    "Page {} overlay worker failed ({}); falling back to untranslated single page",
                    page_num, join_error
                );
                let fallback_bytes = Self::extract_fallback_page(pdf_data, page_index).await?;
                Ok(TranslatedPage {
                    page: page_index,
                    pdf_bytes: fallback_bytes,
                    from_cache: false,
                    outcome: PageOutcome::FallbackOriginal,
                })
            }
        }
    }

    async fn cache_translated_blocks(&self, blocks: &[(BlockTranslationKey, String)]) {
        if blocks.is_empty() {
            return;
        }
        stream::iter(blocks)
            .for_each_concurrent(MAX_CONCURRENT_BLOCK_TRANSLATIONS, |(key, text)| {
                let cache = self.cache.clone();
                async move {
                    cache.insert_block(key, text).await;
                }
            })
            .await;
    }

    async fn extract_fallback_page(
        pdf_data: Arc<Vec<u8>>,
        page_index: PageIndex,
    ) -> Result<Vec<u8>> {
        tokio::task::spawn_blocking(move || {
            pdf::overlay::extract_single_page_pdf(pdf_data.as_slice(), page_index)
        })
        .await
        .map_err(|_| {
            Error::PdfOverlay("fallback single-page extraction worker failed".to_string())
        })?
    }

    pub const fn config(&self) -> &AppConfig {
        &self.config
    }
}

/// Render a PDF page as PNG.
pub fn render_page(doc: &PdfDocument, page: PageIndex, scale: f32) -> Result<Vec<u8>> {
    let renderer = PageRenderer::with_scale(doc, scale);
    renderer.render_page_png(page)
}

/// Render a PDF page as lossy WebP (quality 85).
#[cfg(feature = "webp")]
pub fn render_page_webp(doc: &PdfDocument, page: PageIndex, scale: f32) -> Result<Vec<u8>> {
    let renderer = PageRenderer::with_scale(doc, scale);
    renderer.render_page_webp(page)
}

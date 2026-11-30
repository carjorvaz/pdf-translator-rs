use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("failed to open PDF: {0}")]
    PdfOpen(String),

    #[error("invalid page number {page} (document has {total} pages)")]
    PdfInvalidPage { page: usize, total: usize },

    #[error("failed to extract text from page {page}: {reason}")]
    PdfTextExtraction { page: usize, reason: String },

    #[error("failed to render page {page}: {reason}")]
    PdfRender { page: usize, reason: String },

    #[error("failed to create PDF overlay: {0}")]
    PdfOverlay(String),

    #[error("unsupported target language for PDF rendering: {0}")]
    PdfUnsupportedTargetLanguage(String),

    #[error("failed to save PDF: {0}")]
    PdfSave(String),

    #[error("PDF structure error: {0}")]
    PdfStructure(String),

    #[error("translation API request failed: {0}")]
    TranslationRequest(String),

    #[error("invalid translation API response: {0}")]
    TranslationInvalidResponse(String),

    #[error("translation rate limited{}", retry_after.map(|s| format!(", retry after {s} seconds")).unwrap_or_default())]
    TranslationRateLimited { retry_after: Option<u64> },

    #[error("translation API key not configured")]
    TranslationMissingApiKey,

    #[error("translation request timed out")]
    TranslationTimeout,

    #[error("translation failed after {attempts} attempts: {last_error}")]
    TranslationMaxRetriesExceeded { attempts: u32, last_error: String },

    #[error("failed to initialize cache: {0}")]
    CacheInit(String),

    #[error("failed to write to cache: {0}")]
    CacheWrite(String),

    #[error("cache key generation failed: {0}")]
    CacheKeyGeneration(String),

    #[error("failed to load config: {0}")]
    ConfigLoad(String),

    #[error("invalid config value for '{field}': {reason}")]
    ConfigInvalid { field: String, reason: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

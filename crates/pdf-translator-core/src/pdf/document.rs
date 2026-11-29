use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use lopdf::Document as LoDocument;
use mupdf::{Document as MuDocument, MetadataName};
use sha2::{Digest, Sha256};

use super::page_index::PageIndex;
use crate::error::{Error, Result};

/// Maximum number of pages accepted from an untrusted PDF.
pub const MAX_PAGE_COUNT: usize = 2_000;

/// Immutable, cheaply cloneable wrapper around raw PDF bytes and lazy low-level
/// parsed state.
#[derive(Clone)]
pub struct PdfDocument {
    bytes: Arc<Vec<u8>>,
    page_count: usize,
    cache_id: String,
    lopdf: Arc<OnceLock<Option<LoDocument>>>,
}

impl PdfDocument {
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Result<Self> {
        let bytes = bytes.into();

        let doc = MuDocument::from_bytes(&bytes, "")
            .map_err(|e| Error::PdfOpen(format!("Failed to parse PDF: {e}")))?;

        if doc
            .needs_password()
            .map_err(|e| Error::PdfOpen(format!("Failed to inspect PDF encryption: {e}")))?
        {
            return Err(Error::PdfOpen(
                "Encrypted PDF documents are not supported".to_string(),
            ));
        }
        let encryption = doc
            .metadata(MetadataName::Encryption)
            .map_err(|e| Error::PdfOpen(format!("Failed to inspect PDF encryption: {e}")))?;
        if !encryption.is_empty() && encryption != "None" {
            return Err(Error::PdfOpen(
                "Encrypted PDF documents are not supported".to_string(),
            ));
        }

        let page_count = doc
            .page_count()
            .map_err(|e| Error::PdfOpen(format!("Failed to get page count: {e}")))?;
        let page_count = usize::try_from(page_count)
            .map_err(|_| Error::PdfOpen("PDF reported a negative page count".to_string()))?;
        if page_count == 0 {
            return Err(Error::PdfOpen("PDF contains no pages".to_string()));
        }
        if page_count > MAX_PAGE_COUNT {
            return Err(Error::PdfOpen(format!(
                "PDF has {page_count} pages, exceeding the limit of {MAX_PAGE_COUNT}"
            )));
        }

        let cache_id =
            Sha256::digest(&bytes)
                .iter()
                .fold(String::with_capacity(64), |mut value, byte| {
                    let _ = write!(value, "{byte:02x}");
                    value
                });

        Ok(Self {
            bytes: Arc::new(bytes),
            page_count,
            cache_id,
            lopdf: Arc::new(OnceLock::new()),
        })
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = std::fs::read(path.as_ref()).map_err(|e| {
            Error::PdfOpen(format!(
                "Failed to read file {}: {}",
                path.as_ref().display(),
                e
            ))
        })?;
        Self::from_bytes(bytes)
    }

    pub const fn page_count(&self) -> usize {
        self.page_count
    }

    /// Validate a 0-based `usize` page number against this document's page count.
    pub fn page_index(&self, page_num: usize) -> Result<PageIndex> {
        PageIndex::try_from_page_num(page_num, self.page_count)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn bytes_arc(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.bytes)
    }

    pub(crate) fn open_document(&self) -> Result<MuDocument> {
        MuDocument::from_bytes(&self.bytes, "")
            .map_err(|e| Error::PdfOpen(format!("Failed to open document: {e}")))
    }

    /// Parse the low-level document at most once and share it across clones.
    pub(crate) fn lopdf_document(&self) -> Option<&LoDocument> {
        self.lopdf
            .get_or_init(|| LoDocument::load_mem(&self.bytes).ok())
            .as_ref()
    }

    /// Returns whether the lazy `lopdf` parser cache has been initialized.
    pub fn lopdf_cache_initialized(&self) -> bool {
        self.lopdf.get().is_some()
    }

    pub fn cache_id(&self) -> &str {
        &self.cache_id
    }
}

impl std::fmt::Debug for PdfDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PdfDocument")
            .field("page_count", &self.page_count)
            .field("bytes_len", &self.bytes.len())
            .field("cache_id", &self.cache_id)
            .field("lopdf_initialized", &self.lopdf.get().is_some())
            .finish()
    }
}

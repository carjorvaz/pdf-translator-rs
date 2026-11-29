use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use hayro_syntax::{LoadPdfError, Pdf, page::Page};
use sha2::{Digest, Sha256};

use super::page_index::PageIndex;
use crate::error::{Error, Result};

/// Maximum number of pages accepted from an untrusted PDF.
pub const MAX_PAGE_COUNT: usize = 2_000;

/// Non-empty sentinel password that forces decryption failure on every
/// encrypted PDF (including empty-user-password AES-256 and RC4-128) while
/// succeeding transparently on unencrypted PDFs.
const ENCRYPTION_REJECT_SENTINEL: &str = "\x00\x01__pdf_translator_reject_encrypted__";

pub(super) fn parse_unencrypted_pdf(bytes: Arc<Vec<u8>>) -> Result<Pdf> {
    Pdf::new_with_password(bytes, ENCRYPTION_REJECT_SENTINEL).map_err(|error| match error {
        LoadPdfError::Decryption(_) => {
            Error::PdfOpen("Encrypted PDF documents are not supported".to_string())
        }
        LoadPdfError::Invalid => Error::PdfOpen("Failed to parse PDF".to_string()),
    })
}

/// Immutable, thread-safe, cheaply cloneable handle to a single-parsed PDF.
#[derive(Clone)]
pub struct PdfDocument {
    bytes: Arc<Vec<u8>>,
    pdf: Arc<Pdf>,
    page_count: usize,
    cache_id: String,
}

impl PdfDocument {
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Result<Self> {
        let bytes = Arc::new(bytes.into());
        let pdf = parse_unencrypted_pdf(Arc::clone(&bytes))?;

        let page_count = pdf.pages().len();
        if page_count == 0 {
            return Err(Error::PdfOpen("PDF contains no pages".to_string()));
        }
        if page_count > MAX_PAGE_COUNT {
            return Err(Error::PdfOpen(format!(
                "PDF has {page_count} pages, exceeding the limit of {MAX_PAGE_COUNT}"
            )));
        }

        let cache_id = Sha256::digest(bytes.as_slice()).iter().fold(
            String::with_capacity(64),
            |mut value, byte| {
                let _ = write!(value, "{byte:02x}");
                value
            },
        );

        Ok(Self {
            bytes,
            pdf: Arc::new(pdf),
            page_count,
            cache_id,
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

    pub(super) fn hayro_page(&self, page_index: PageIndex) -> Result<&Page<'_>> {
        let page_num = page_index.as_usize();
        self.pdf.pages().get(page_num).ok_or(Error::PdfInvalidPage {
            page: page_num,
            total: self.page_count,
        })
    }

    /// Returns whether a fallback `lopdf` parser cache has been initialized.
    ///
    /// With the pure-Rust `hayro-interpret` backend, extraction and rendering
    /// never initialize `lopdf`, so this is always `false`.
    pub const fn lopdf_cache_initialized(&self) -> bool {
        false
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
            .finish_non_exhaustive()
    }
}

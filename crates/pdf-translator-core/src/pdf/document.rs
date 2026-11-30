use std::fmt::Write as _;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use hayro_syntax::{LoadPdfError, Pdf, page::Page};
use sha2::{Digest, Sha256};
use tracing::info_span;

use super::page_index::PageIndex;
use crate::error::{Error, Result};

pub const MAX_PAGE_COUNT: usize = 2_000;
pub const MAX_PDF_BYTES: usize = 256 * 1024 * 1024;

// Non-empty sentinel password forces decryption failure on every encrypted PDF
// (including empty-user-password AES-256/RC4-128) while allowing unencrypted PDFs.
const ENCRYPTION_REJECT_SENTINEL: &str = "\x00\x01__pdf_translator_reject_encrypted__";

pub(super) fn parse_unencrypted_pdf(bytes: Arc<Vec<u8>>) -> Result<Pdf> {
    if bytes.len() > MAX_PDF_BYTES {
        return Err(Error::PdfOpen(format!(
            "PDF size {} bytes exceeds the limit of {MAX_PDF_BYTES} bytes",
            bytes.len()
        )));
    }
    Pdf::new_with_password(bytes, ENCRYPTION_REJECT_SENTINEL).map_err(|error| match error {
        LoadPdfError::Decryption(_) => {
            Error::PdfOpen("Encrypted PDF documents are not supported".to_string())
        }
        LoadPdfError::Invalid => Error::PdfOpen("Failed to parse PDF".to_string()),
    })
}

#[derive(Clone)]
pub struct PdfDocument {
    bytes: Arc<Vec<u8>>,
    pdf: Arc<Pdf>,
    page_count: usize,
    cache_id: String,
}

impl PdfDocument {
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Result<Self> {
        let raw = bytes.into();
        let span = info_span!(
            "pdf_parse",
            bytes = raw.len(),
            pages = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        let _guard = span.enter();
        let started = Instant::now();

        let bytes = Arc::new(raw);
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

        span.record("pages", page_count);
        span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);

        Ok(Self {
            bytes,
            pdf: Arc::new(pdf),
            page_count,
            cache_id,
        })
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path).map_err(|e| {
            Error::PdfOpen(format!("Failed to open file {}: {}", path.display(), e))
        })?;
        let metadata = file.metadata().map_err(|e| {
            Error::PdfOpen(format!("Failed to inspect file {}: {}", path.display(), e))
        })?;
        if !metadata.is_file() {
            return Err(Error::PdfOpen(format!(
                "Input path is not a regular file: {}",
                path.display()
            )));
        }
        let limit_u64 = u64::try_from(MAX_PDF_BYTES).unwrap_or(u64::MAX);
        if metadata.len() > limit_u64 {
            return Err(Error::PdfOpen(format!(
                "PDF size {} bytes exceeds the limit of {MAX_PDF_BYTES} bytes",
                metadata.len()
            )));
        }
        let capacity = usize::try_from(metadata.len()).unwrap_or(0);
        let mut bytes = Vec::with_capacity(capacity);
        file.take(limit_u64.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| {
                Error::PdfOpen(format!("Failed to read file {}: {}", path.display(), e))
            })?;
        if bytes.len() > MAX_PDF_BYTES {
            return Err(Error::PdfOpen(format!(
                "PDF size exceeds the limit of {MAX_PDF_BYTES} bytes"
            )));
        }
        Self::from_bytes(bytes)
    }

    pub const fn page_count(&self) -> usize {
        self.page_count
    }

    pub fn page_index(&self, page_num: usize) -> Result<PageIndex> {
        PageIndex::try_from_page_num(page_num, self.page_count)
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn bytes_arc(&self) -> Arc<Vec<u8>> {
        Arc::clone(&self.bytes)
    }

    pub(super) fn hayro_pdf(&self) -> &Pdf {
        &self.pdf
    }

    pub(super) fn hayro_page(&self, page_index: PageIndex) -> Result<&Page<'_>> {
        let page_num = page_index.as_usize();
        self.pdf.pages().get(page_num).ok_or(Error::PdfInvalidPage {
            page: page_num,
            total: self.page_count,
        })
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

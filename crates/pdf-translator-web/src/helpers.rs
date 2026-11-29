//! Shared route helpers and strongly-typed page number extractors.

use std::num::NonZeroUsize;

use axum::http::StatusCode;
use pdf_translator_core::{PageIndex, PdfDocument};
use serde::Deserialize;

/// Standard result type for route handlers.
pub type RouteResult<T> = Result<T, (StatusCode, String)>;

/// Strongly-typed 1-based page number extracted from public URL paths/queries.
///
/// Wrapping [`NonZeroUsize`] rejects page `0` at extraction time so 1-based
/// public URLs and 0-based internal indices cannot be mixed at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(transparent)]
pub struct OneBasedPage(NonZeroUsize);

impl OneBasedPage {
    pub const fn new(page: NonZeroUsize) -> Self {
        Self(page)
    }

    pub const fn get(self) -> usize {
        self.0.get()
    }

    pub const fn zero_based(self) -> usize {
        self.0.get() - 1
    }

    pub fn into_page_index(self, doc: &PdfDocument) -> RouteResult<PageIndex> {
        let zero_based = self.zero_based();
        doc.page_index(zero_based).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                format!(
                    "Page {} out of range (1..={})",
                    self.get(),
                    doc.page_count()
                ),
            )
        })
    }
}

/// Strongly-typed 0-based page number extracted from internal image/prefetch APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(transparent)]
pub struct ZeroBasedPage(usize);

impl ZeroBasedPage {
    pub const fn new(page: usize) -> Self {
        Self(page)
    }

    pub const fn get(self) -> usize {
        self.0
    }

    pub fn into_page_index(self, doc: &PdfDocument) -> RouteResult<PageIndex> {
        doc.page_index(self.0).map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                format!("Page {} out of range (0..{})", self.0, doc.page_count()),
            )
        })
    }
}

pub trait OptionExt<T> {
    fn or_not_found(self, msg: &str) -> RouteResult<T>;
}

impl<T> OptionExt<T> for Option<T> {
    fn or_not_found(self, msg: &str) -> RouteResult<T> {
        self.ok_or_else(|| (StatusCode::NOT_FOUND, msg.to_string()))
    }
}

pub trait ResultExt<T, E: std::fmt::Display> {
    fn or_internal_error(self) -> RouteResult<T>;
}

impl<T, E: std::fmt::Display> ResultExt<T, E> for Result<T, E> {
    fn or_internal_error(self) -> RouteResult<T> {
        self.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    }
}

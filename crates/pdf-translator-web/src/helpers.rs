use std::fmt;
use std::num::NonZeroUsize;

use axum::http::{HeaderMap, StatusCode};
use pdf_translator_core::{PageIndex, PdfDocument};
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub type RouteResult<T> = Result<T, (StatusCode, String)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(Uuid);

impl Serialize for SessionId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut buf = Uuid::encode_buffer();
        serializer.serialize_str(self.0.hyphenated().encode_lower(&mut buf))
    }
}

impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SessionIdVisitor;

        impl serde::de::Visitor<'_> for SessionIdVisitor {
            type Value = SessionId;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a UUID session id")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Uuid::parse_str(value)
                    .map(SessionId)
                    .map_err(|_| E::custom("invalid session id"))
            }
        }

        deserializer.deserialize_str(SessionIdVisitor)
    }
}

impl SessionId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub const fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub const fn as_uuid(self) -> Uuid {
        self.0
    }

    pub fn parse(raw: &str) -> Option<Self> {
        Uuid::parse_str(raw).ok().map(Self)
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl From<Uuid> for SessionId {
    fn from(uuid: Uuid) -> Self {
        Self(uuid)
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderScale {
    Standard1x,
    HiDpi2x,
}

impl RenderScale {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let dpr = headers
            .get("dpr")
            .or_else(|| headers.get("sec-ch-dpr"))
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<f32>().ok());
        match dpr {
            Some(value) if value.is_finite() && value < 1.5 => Self::Standard1x,
            _ => Self::HiDpi2x,
        }
    }

    pub const fn as_f32(self) -> f32 {
        match self {
            Self::Standard1x => 1.0,
            Self::HiDpi2x => 2.0,
        }
    }

    pub const fn etag_tag(self) -> &'static str {
        match self {
            Self::Standard1x => "1",
            Self::HiDpi2x => "2",
        }
    }
}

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

pub fn spawn_blocking_traced<F, R>(f: F) -> JoinHandle<R>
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
                f()
            };
            drop(span);
            result
        })
    })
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
        self.map_err(|error| {
            tracing::error!("Internal response construction error: {error}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal server error".to_string(),
            )
        })
    }
}

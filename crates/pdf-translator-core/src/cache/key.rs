use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use crate::config::{Lang, NormalizedRgb, TextColor, TranslatorCacheIdentity};
use crate::error::{Error, Result};
use crate::pdf::PageIndex;

const _: () = assert!(usize::BITS <= u64::BITS);

#[allow(clippy::cast_possible_truncation)]
const fn usize_as_u64(value: usize) -> u64 {
    value as u64
}

pub const CACHE_KEY_HEX_LEN: usize = 64;

/// Version salt folded into every Layer-1 text-block translation cache key.
///
/// Any prompt or translation-contract change that alters block translations
/// MUST bump this constant to invalidate cached block outputs.
pub const BLOCK_CACHE_VERSION: &str = "v1";

/// Version salt folded into every Layer-2 rendered-page cache key.
///
/// Rendered page bytes depend on layout, bundled/optional fonts, and overlay
/// generation in addition to translated text. Any renderer change that can
/// alter page output MUST bump this constant to invalidate cached renderings.
pub const RENDER_CACHE_VERSION: &str = "v1";

fn digest_to_hex(digest: &[u8]) -> String {
    digest.iter().fold(
        String::with_capacity(digest.len() * 2),
        |mut value, byte| {
            let _ = write!(value, "{byte:02x}");
            value
        },
    )
}

pub fn is_valid_hex_key(key: &str) -> bool {
    key.len() == CACHE_KEY_HEX_LEN
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn consume_field(context: &mut Sha256, value: &[u8]) {
    context.update(usize_as_u64(value.len()).to_be_bytes());
    context.update(value);
}

/// Validated Layer-1 text-block translation cache key guaranteed to be 64
/// lowercase ASCII hexadecimal characters.
///
/// Keyed strictly by `(BLOCK_CACHE_VERSION, source_text, source_lang,
/// target_lang, translator_cache_identity)` so rendering changes (`text_color`,
/// `font_packs`) and retries after partial failures reuse translated blocks
/// without redundant LLM calls.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BlockTranslationKey {
    hash: String,
}

impl BlockTranslationKey {
    pub fn new(
        source_text: &str,
        source_lang: &Lang,
        target_lang: &Lang,
        translator: &TranslatorCacheIdentity,
    ) -> Self {
        let mut context = Sha256::new();
        consume_field(&mut context, b"pdf-translator-block-cache-key");
        consume_field(&mut context, BLOCK_CACHE_VERSION.as_bytes());
        consume_field(&mut context, source_text.as_bytes());
        consume_field(&mut context, source_lang.as_str().as_bytes());
        consume_field(&mut context, target_lang.as_str().as_bytes());
        consume_field(&mut context, translator.backend().as_bytes());
        consume_field(&mut context, translator.endpoint().as_bytes());
        consume_field(&mut context, translator.model().as_bytes());

        Self {
            hash: digest_to_hex(&context.finalize()),
        }
    }

    /// Validate a 64-character lowercase hexadecimal digest string as a block cache key.
    pub fn try_from_hex(hex: impl Into<String>) -> Result<Self> {
        let hash = hex.into();
        if !is_valid_hex_key(&hash) {
            return Err(Error::CacheKeyGeneration(
                "Block cache key must be exactly 64 lowercase hexadecimal characters".to_string(),
            ));
        }
        Ok(Self { hash })
    }

    pub fn as_str(&self) -> &str {
        &self.hash
    }
}

impl std::fmt::Display for BlockTranslationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.hash)
    }
}

/// Content-only identity of a page translation.
///
/// Omits renderer version and optional font-pack identity; convert via
/// [`RenderedPageKey::from_content_key`] before querying cache storage.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ContentKey {
    hash: String,
}

impl ContentKey {
    pub fn new(
        doc_id: impl AsRef<str>,
        page: PageIndex,
        text_content: &str,
        translator: &TranslatorCacheIdentity,
        source_lang: &Lang,
        target_lang: &Lang,
        text_color: TextColor,
    ) -> Self {
        let color = NormalizedRgb::from(text_color);
        let mut context = Sha256::new();
        consume_field(&mut context, b"pdf-translator-cache-key-v5");
        consume_field(&mut context, doc_id.as_ref().as_bytes());
        context.update(usize_as_u64(page.as_usize()).to_be_bytes());
        consume_field(&mut context, text_content.as_bytes());
        consume_field(&mut context, translator.backend().as_bytes());
        consume_field(&mut context, translator.endpoint().as_bytes());
        consume_field(&mut context, translator.model().as_bytes());
        consume_field(&mut context, source_lang.as_str().as_bytes());
        consume_field(&mut context, target_lang.as_str().as_bytes());
        context.update(color.r().to_bits().to_be_bytes());
        context.update(color.g().to_bits().to_be_bytes());
        context.update(color.b().to_bits().to_be_bytes());

        Self {
            hash: digest_to_hex(&context.finalize()),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.hash
    }
}

/// Validated rendered-page cache key guaranteed to be 64 lowercase ASCII hex
/// characters and salted with [`RENDER_CACHE_VERSION`] plus active font-pack
/// identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RenderedPageKey {
    hash: String,
}

impl RenderedPageKey {
    /// Build a rendered-page key for pages rendered with only bundled fonts.
    pub fn from_page(
        doc_hash: &str,
        page: PageIndex,
        page_text: &str,
        translator: &TranslatorCacheIdentity,
        source_lang: &Lang,
        target_lang: &Lang,
        text_color: TextColor,
    ) -> Self {
        Self::from_page_with_render_identity(
            doc_hash,
            page,
            page_text,
            translator,
            source_lang,
            target_lang,
            text_color,
            &[],
        )
    }

    /// Build a rendered-page key folded with [`RENDER_CACHE_VERSION`] and the
    /// active optional font-pack digest.
    #[allow(clippy::too_many_arguments)]
    pub fn from_page_with_render_identity(
        doc_hash: &str,
        page: PageIndex,
        page_text: &str,
        translator: &TranslatorCacheIdentity,
        source_lang: &Lang,
        target_lang: &Lang,
        text_color: TextColor,
        render_identity: &[u8],
    ) -> Self {
        let content = ContentKey::new(
            doc_hash,
            page,
            page_text,
            translator,
            source_lang,
            target_lang,
            text_color,
        );
        Self::from_content_key(&content, render_identity)
    }

    /// Derive a rendered-page key from a [`ContentKey`] and optional font-pack
    /// fingerprint.
    pub fn from_content_key(base: &ContentKey, render_identity: &[u8]) -> Self {
        let mut context = Sha256::new();
        context.update(b"pdf-translator-render-cache-key");
        context.update(usize_as_u64(RENDER_CACHE_VERSION.len()).to_be_bytes());
        context.update(RENDER_CACHE_VERSION.as_bytes());
        context.update(usize_as_u64(base.hash.len()).to_be_bytes());
        context.update(base.hash.as_bytes());
        context.update(usize_as_u64(render_identity.len()).to_be_bytes());
        context.update(render_identity);
        Self {
            hash: digest_to_hex(&context.finalize()),
        }
    }

    /// Validate a 64-character lowercase hexadecimal digest string as a cache key.
    pub fn try_from_hex(hex: impl Into<String>) -> Result<Self> {
        let hash = hex.into();
        if !is_valid_hex_key(&hash) {
            return Err(Error::CacheKeyGeneration(
                "Cache key must be exactly 64 lowercase hexadecimal characters".to_string(),
            ));
        }
        Ok(Self { hash })
    }

    pub fn as_str(&self) -> &str {
        &self.hash
    }
}

impl std::fmt::Display for RenderedPageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.hash)
    }
}

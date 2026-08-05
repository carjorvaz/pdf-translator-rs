use crate::config::{Lang, TextColor, TranslatorCacheIdentity};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;

const _: () = assert!(usize::BITS <= u64::BITS);

#[allow(clippy::cast_possible_truncation)]
const fn usize_as_u64(value: usize) -> u64 {
    value as u64
}

/// Version salt folded into every rendered-page cache key.
///
/// The rendered-page cache stores page PDF/raster bytes whose visual output
/// depends on the renderer (layout algorithm, bundled and optional fonts,
/// overlay generation) as well as on the translated text content. Any change
/// that can alter how a page renders — layout tweaks, font-pack content,
/// overlay options, PDF library upgrades — MUST bump this constant; doing so
/// invalidates every previously cached rendering so stale pages are never
/// served from the disk cache after a rebuild.
pub const RENDER_CACHE_VERSION: &str = "v1";

/// Format a SHA-256 digest as lowercase hex.
///
/// Mirrors the byte-wise `write!` loop used in font.rs: a
/// `GenericArray<u8, U32>` implements neither `LowerHex` nor `UpperHex`,
/// so the digest bytes are folded into a string one `{:02x}` at a time.
/// Lowercase keeps keys stable for case-sensitive cache stores; the full
/// 32-byte digest always yields 64 hex chars.
fn digest_to_hex(digest: &[u8]) -> String {
    digest.iter().fold(
        String::with_capacity(digest.len() * 2),
        |mut value, byte| {
            let _ = write!(value, "{byte:02x}");
            value
        },
    )
}

/// Cache key for translated PDF pages.
///
/// Keys are opaque SHA-256 hashes of all relevant inputs, ensuring:
/// - Same document + page + content + settings = same key
/// - Any change to inputs produces a different key
/// - Keys are fixed-length (64 hex chars) for consistent storage
///
/// `CacheKey::new` captures the translation content identity (document, page,
/// text, translator, languages, color). The rendered-page builders
/// (`from_page` / `from_page_with_render_identity`) additionally fold in
/// `RENDER_CACHE_VERSION` and the active font-pack fingerprint, because the
/// cached page bytes also depend on renderer behavior.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    hash: String,
}

impl CacheKey {
    pub fn new(
        doc_id: impl AsRef<str>,
        page_num: usize,
        text_content: &str,
        translator: &TranslatorCacheIdentity,
        source_lang: &Lang,
        target_lang: &Lang,
        text_color: TextColor,
    ) -> Self {
        fn consume_field(context: &mut Sha256, value: &[u8]) {
            context.update(usize_as_u64(value.len()).to_be_bytes());
            context.update(value);
        }

        let mut context = Sha256::new();
        consume_field(&mut context, b"pdf-translator-cache-key-v5");
        consume_field(&mut context, doc_id.as_ref().as_bytes());
        context.update(usize_as_u64(page_num).to_be_bytes());
        consume_field(&mut context, text_content.as_bytes());
        consume_field(&mut context, translator.backend().as_bytes());
        consume_field(&mut context, translator.endpoint().as_bytes());
        consume_field(&mut context, translator.model().as_bytes());
        consume_field(&mut context, source_lang.as_str().as_bytes());
        consume_field(&mut context, target_lang.as_str().as_bytes());
        context.update(text_color.r.to_bits().to_be_bytes());
        context.update(text_color.g.to_bits().to_be_bytes());
        context.update(text_color.b.to_bits().to_be_bytes());

        Self {
            hash: digest_to_hex(&context.finalize()),
        }
    }

    /// Build a rendered-page cache key for a document rendered with only
    /// bundled fonts (no optional font packs configured).
    pub fn from_page(
        doc_hash: &str,
        page_num: usize,
        page_text: &str,
        translator: &TranslatorCacheIdentity,
        source_lang: &Lang,
        target_lang: &Lang,
        text_color: TextColor,
    ) -> Self {
        // No optional font packs: the font identity is empty, and the
        // bundled-font/layout side of the fingerprint is carried by
        // RENDER_CACHE_VERSION.
        Self::from_page_with_render_identity(
            doc_hash,
            page_num,
            page_text,
            translator,
            source_lang,
            target_lang,
            text_color,
            &[],
        )
    }

    /// Build a rendered-page cache key: the content identity (`Self::new`)
    /// salted with `RENDER_CACHE_VERSION` and partitioned by the active
    /// font packs.
    ///
    /// `render_identity` is the 32-byte SHA-256 fingerprint the font registry
    /// computes once at startup over every configured pack's spec name and
    /// file bytes (see `FontRegistry::render_identity`), so even an in-place
    /// font-file replacement changes the key; content addressing makes the
    /// filesystem path itself irrelevant. Documents rendered with only
    /// bundled fonts pass an empty slice — bundled font changes are covered
    /// by `RENDER_CACHE_VERSION`.
    #[allow(clippy::too_many_arguments)] // Mirrors the established page-key inputs plus font identity.
    pub fn from_page_with_render_identity(
        doc_hash: &str,
        page_num: usize,
        page_text: &str,
        translator: &TranslatorCacheIdentity,
        source_lang: &Lang,
        target_lang: &Lang,
        text_color: TextColor,
        render_identity: &[u8],
    ) -> Self {
        Self::with_render_version(
            &Self::new(
                doc_hash,
                page_num,
                page_text,
                translator,
                source_lang,
                target_lang,
                text_color,
            ),
            render_identity,
        )
    }

    /// Fold `RENDER_CACHE_VERSION` and the font-pack identity into a plain
    /// content key to produce the rendered-page cache key.
    ///
    /// The plain content key is deliberately never used for rendered-page
    /// caching: the cached page bytes also depend on renderer behavior
    /// (layout, fonts, overlay generation), which only the version salt
    /// captures.
    fn with_render_version(base: &Self, render_identity: &[u8]) -> Self {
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

    pub fn as_str(&self) -> &str {
        &self.hash
    }
}

impl std::fmt::Display for CacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Just output the hash - no need for human-readable format
        // since cache keys are opaque identifiers
        write!(f, "{}", self.hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLACK: TextColor = TextColor::new(0.0, 0.0, 0.0);

    fn key(doc: &str, page: usize, text: &str, translator: &str, src: &str, tgt: &str) -> CacheKey {
        let identity = TranslatorCacheIdentity::new(translator, "https://example.test/v1", "model");
        CacheKey::new(
            doc,
            page,
            text,
            &identity,
            &Lang::new(src),
            &Lang::new(tgt),
            BLACK,
        )
    }

    #[test]
    fn test_cache_key_is_fixed_length_hash() {
        let k = key("doc123", 5, "Hello world", "Google", "fr", "zh-CN");
        assert_eq!(k.to_string().len(), 64);
        assert!(k.to_string().chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_cache_key_differs_by_content() {
        assert_ne!(
            key("doc", 0, "Hello", "Google", "fr", "en"),
            key("doc", 0, "World", "Google", "fr", "en")
        );
    }

    #[test]
    fn test_cache_key_differs_by_page() {
        assert_ne!(
            key("doc", 0, "Hello", "Google", "fr", "en"),
            key("doc", 1, "Hello", "Google", "fr", "en")
        );
    }

    #[test]
    fn test_cache_key_differs_by_translator() {
        assert_ne!(
            key("doc", 0, "Hello", "Google", "fr", "en"),
            key("doc", 0, "Hello", "OpenAI", "fr", "en")
        );
    }

    #[test]
    fn test_cache_key_differs_by_language() {
        assert_ne!(
            key("doc", 0, "Hello", "Google", "fr", "en"),
            key("doc", 0, "Hello", "Google", "fr", "zh-CN")
        );
    }

    #[test]
    fn test_cache_key_differs_by_source_language() {
        assert_ne!(
            key("doc", 0, "Hello", "Google", "fr", "en"),
            key("doc", 0, "Hello", "Google", "auto", "en")
        );
    }

    #[test]
    fn test_cache_key_differs_by_color() {
        let identity = TranslatorCacheIdentity::new("OpenAI", "https://example.test/v1", "model");
        let k1 = CacheKey::new(
            "doc",
            0,
            "Hello",
            &identity,
            &Lang::new("fr"),
            &Lang::new("en"),
            BLACK,
        );
        let k2 = CacheKey::new(
            "doc",
            0,
            "Hello",
            &identity,
            &Lang::new("fr"),
            &Lang::new("en"),
            TextColor::new(0.8, 0.0, 0.0),
        );
        assert_ne!(k1, k2);
    }

    #[test]
    fn test_cache_key_same_inputs_same_key() {
        assert_eq!(
            key("doc", 0, "Hello", "Google", "fr", "en"),
            key("doc", 0, "Hello", "Google", "fr", "en")
        );
    }

    #[test]
    fn test_cache_key_distinguishes_translator_identity_case() {
        assert_ne!(
            key("doc", 0, "Hello", "Google", "fr", "en"),
            key("doc", 0, "Hello", "GOOGLE", "fr", "en")
        );
    }
    #[test]
    fn rendered_page_keys_fold_in_the_render_version_salt() {
        let identity = TranslatorCacheIdentity::new("OpenAI", "https://example.test/v1", "model");
        let plain = key("doc", 0, "Hello", "OpenAI", "fr", "en");
        let rendered = CacheKey::from_page(
            "doc",
            0,
            "Hello",
            &identity,
            &Lang::new("fr"),
            &Lang::new("en"),
            BLACK,
        );
        // A rendered-page key must never equal the plain content key: the
        // render-version salt is what makes stale renderings unservable
        // after a layout/font change.
        assert_ne!(rendered, plain);
    }
    #[test]
    fn rendered_cache_key_is_partitioned_by_optional_font_content() {
        let identity = TranslatorCacheIdentity::new("OpenAI", "https://example.test/v1", "model");
        let make = |font: &[u8]| {
            CacheKey::from_page_with_render_identity(
                "doc",
                0,
                "Hello",
                &identity,
                &Lang::new("fr"),
                &Lang::new("en"),
                BLACK,
                font,
            )
        };
        assert_eq!(make(b"font-a"), make(b"font-a"));
        assert_ne!(make(b"font-a"), make(b"font-b"));
        assert_ne!(
            make(b"font-a"),
            key("doc", 0, "Hello", "OpenAI", "fr", "en")
        );
    }
}

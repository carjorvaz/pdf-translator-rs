use sha2::{Digest, Sha256};

use crate::config::{Lang, TextColor, TranslatorCacheIdentity};
use crate::error::{Error, Result};
use crate::pdf::PageIndex;

const _: () = assert!(usize::BITS <= u64::BITS);

#[allow(clippy::cast_possible_truncation)]
const fn usize_as_u64(value: usize) -> u64 {
    value as u64
}

pub const CACHE_KEY_HEX_LEN: usize = 64;

pub const BLOCK_CACHE_VERSION: &str = "v1";

pub const RENDER_CACHE_VERSION: &str = "v1";

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

const fn encode_hex(digest: [u8; 32]) -> [u8; CACHE_KEY_HEX_LEN] {
    let mut hex = [0_u8; CACHE_KEY_HEX_LEN];
    let mut index = 0;
    while index < 32 {
        let byte = digest[index];
        hex[index * 2] = HEX_DIGITS[(byte >> 4) as usize];
        hex[index * 2 + 1] = HEX_DIGITS[(byte & 0x0f) as usize];
        index += 1;
    }
    hex
}

const fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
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

#[derive(Clone, Copy)]
pub struct DigestKey {
    digest: [u8; 32],
    hex: [u8; CACHE_KEY_HEX_LEN],
}

impl DigestKey {
    #[must_use]
    pub const fn from_digest(digest: [u8; 32]) -> Self {
        Self {
            digest,
            hex: encode_hex(digest),
        }
    }

    pub fn try_from_hex(hex: impl AsRef<str>) -> Option<Self> {
        let bytes = hex.as_ref().as_bytes();
        if bytes.len() != CACHE_KEY_HEX_LEN {
            return None;
        }
        let mut digest = [0_u8; 32];
        let mut hex_bytes = [0_u8; CACHE_KEY_HEX_LEN];
        for index in 0..32 {
            let hi_byte = bytes[index * 2];
            let lo_byte = bytes[index * 2 + 1];
            let hi = decode_hex_nibble(hi_byte)?;
            let lo = decode_hex_nibble(lo_byte)?;
            digest[index] = (hi << 4) | lo;
            hex_bytes[index * 2] = hi_byte;
            hex_bytes[index * 2 + 1] = lo_byte;
        }
        debug_assert_eq!(encode_hex(digest), hex_bytes);
        Some(Self {
            digest,
            hex: hex_bytes,
        })
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.digest
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        let valid = std::str::from_utf8(&self.hex);
        debug_assert!(valid.is_ok());
        valid.unwrap_or_default()
    }
}

impl PartialEq for DigestKey {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest
    }
}

impl Eq for DigestKey {}

impl std::hash::Hash for DigestKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.digest.hash(state);
    }
}

impl std::fmt::Debug for DigestKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DigestKey").field(&self.as_str()).finish()
    }
}

impl std::fmt::Display for DigestKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockTranslationKey {
    digest: DigestKey,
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
            digest: DigestKey::from_digest(context.finalize().into()),
        }
    }

    pub fn try_from_hex(hex: impl AsRef<str>) -> Result<Self> {
        let digest = DigestKey::try_from_hex(hex).ok_or_else(|| {
            Error::CacheKeyGeneration(
                "Block cache key must be exactly 64 lowercase hexadecimal characters".to_string(),
            )
        })?;
        Ok(Self { digest })
    }

    pub fn as_str(&self) -> &str {
        self.digest.as_str()
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        self.digest.as_bytes()
    }

    pub const fn digest_key(self) -> DigestKey {
        self.digest
    }
}

impl std::fmt::Display for BlockTranslationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentKey {
    digest: DigestKey,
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
        context.update(text_color.r().to_bits().to_be_bytes());
        context.update(text_color.g().to_bits().to_be_bytes());
        context.update(text_color.b().to_bits().to_be_bytes());

        Self {
            digest: DigestKey::from_digest(context.finalize().into()),
        }
    }

    pub fn as_str(&self) -> &str {
        self.digest.as_str()
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        self.digest.as_bytes()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RenderedPageKey {
    digest: DigestKey,
}

impl RenderedPageKey {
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

    pub fn from_content_key(base: &ContentKey, render_identity: &[u8]) -> Self {
        let mut context = Sha256::new();
        context.update(b"pdf-translator-render-cache-key");
        context.update(usize_as_u64(RENDER_CACHE_VERSION.len()).to_be_bytes());
        context.update(RENDER_CACHE_VERSION.as_bytes());
        context.update(usize_as_u64(CACHE_KEY_HEX_LEN).to_be_bytes());
        context.update(base.as_str().as_bytes());
        context.update(usize_as_u64(render_identity.len()).to_be_bytes());
        context.update(render_identity);
        Self {
            digest: DigestKey::from_digest(context.finalize().into()),
        }
    }

    pub fn try_from_hex(hex: impl AsRef<str>) -> Result<Self> {
        let digest = DigestKey::try_from_hex(hex).ok_or_else(|| {
            Error::CacheKeyGeneration(
                "Cache key must be exactly 64 lowercase hexadecimal characters".to_string(),
            )
        })?;
        Ok(Self { digest })
    }

    pub fn as_str(&self) -> &str {
        self.digest.as_str()
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        self.digest.as_bytes()
    }

    pub const fn digest_key(self) -> DigestKey {
        self.digest
    }
}

impl std::fmt::Display for RenderedPageKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

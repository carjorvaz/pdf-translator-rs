use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Maximum retry attempts allowed by configuration.
pub const MAX_RETRY_COUNT: u32 = 10;
/// Maximum delay between retries in milliseconds.
pub const MAX_RETRY_DELAY_MS: u64 = 60_000;
/// Minimum in-memory cache capacity in MiB.
pub const MIN_MEMORY_MAX_MB: u64 = 16;
/// Maximum in-memory cache capacity in MiB.
pub const MAX_MEMORY_MAX_MB: u64 = 65_536;

/// ISO 639-1 language code (optionally with a regional tag such as `zh-CN`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Lang(pub String);

impl Lang {
    pub fn new(code: impl Into<String>) -> Self {
        Self(code.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn default_source_lang() -> Lang {
    Lang::new(DEFAULT_SOURCE_LANG)
}

fn default_target_lang() -> Lang {
    Lang::new(DEFAULT_TARGET_LANG)
}

impl std::fmt::Display for Lang {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

const fn clamp_channel(value: f32) -> f32 {
    if value.is_nan() || value <= 0.0 {
        0.0
    } else if value >= 1.0 {
        1.0
    } else {
        value
    }
}

/// Validated sRGB color whose channels are finite and clamped to `[0.0, 1.0]`.
///
/// Equality and hashing compare quantized 8-bit RGB channels so colors can be
/// matched cleanly without fragile floating-point comparisons, while preserving
/// exact clamped `f32` channels for PDF operator output.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct NormalizedRgb {
    r: f32,
    g: f32,
    b: f32,
}

impl NormalizedRgb {
    pub const DARK_RED: Self = Self::clamped(0.8, 0.0, 0.0);
    pub const BLACK: Self = Self::clamped(0.0, 0.0, 0.0);
    pub const BLUE: Self = Self::clamped(0.0, 0.0, 0.8);
    pub const DARK_GREEN: Self = Self::clamped(0.0, 0.5, 0.0);
    pub const PURPLE: Self = Self::clamped(0.5, 0.0, 0.5);

    pub const fn clamped(r: f32, g: f32, b: f32) -> Self {
        Self {
            r: clamp_channel(r),
            g: clamp_channel(g),
            b: clamp_channel(b),
        }
    }

    pub fn try_new(r: f32, g: f32, b: f32) -> Result<Self> {
        for (channel, value) in [("r", r), ("g", g), ("b", b)] {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(Error::ConfigInvalid {
                    field: format!("text_color.{channel}"),
                    reason: format!(
                        "color channel must be finite and within 0.0..=1.0, got {value}"
                    ),
                });
            }
        }
        Ok(Self::clamped(r, g, b))
    }

    pub fn from_rgb_bytes(r: u8, g: u8, b: u8) -> Self {
        Self::clamped(
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
        )
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_lowercase().as_str() {
            "darkred" | "dark_red" | "dark-red" => Some(Self::DARK_RED),
            "black" => Some(Self::BLACK),
            "blue" => Some(Self::BLUE),
            "darkgreen" | "dark_green" | "dark-green" => Some(Self::DARK_GREEN),
            "purple" => Some(Self::PURPLE),
            _ => None,
        }
    }

    pub fn preset_name(self) -> Option<&'static str> {
        match self {
            c if c == Self::BLACK => Some("black"),
            c if c == Self::BLUE => Some("blue"),
            c if c == Self::DARK_GREEN => Some("darkgreen"),
            c if c == Self::PURPLE => Some("purple"),
            c if c == Self::DARK_RED => Some("darkred"),
            _ => None,
        }
    }

    pub const fn r(self) -> f32 {
        self.r
    }

    pub const fn g(self) -> f32 {
        self.g
    }

    pub const fn b(self) -> f32 {
        self.b
    }

    pub const fn as_f32_triple(self) -> [f32; 3] {
        [self.r, self.g, self.b]
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn to_rgb_bytes(self) -> (u8, u8, u8) {
        (
            (self.r * 255.0).round() as u8,
            (self.g * 255.0).round() as u8,
            (self.b * 255.0).round() as u8,
        )
    }
}

impl Default for NormalizedRgb {
    fn default() -> Self {
        Self::DARK_RED
    }
}

impl PartialEq for NormalizedRgb {
    fn eq(&self, other: &Self) -> bool {
        self.to_rgb_bytes() == other.to_rgb_bytes()
    }
}

impl Eq for NormalizedRgb {}

impl Hash for NormalizedRgb {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.to_rgb_bytes().hash(state);
    }
}

impl<'de> Deserialize<'de> for NormalizedRgb {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawRgb {
            r: f32,
            g: f32,
            b: f32,
        }
        let raw = RawRgb::deserialize(deserializer)?;
        Ok(Self::clamped(raw.r, raw.g, raw.b))
    }
}

/// Text color for translation overlays (channels clamped to `[0.0, 1.0]`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct TextColor {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl TextColor {
    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self {
            r: clamp_channel(r),
            g: clamp_channel(g),
            b: clamp_channel(b),
        }
    }

    pub const fn dark_red() -> Self {
        Self::new(0.8, 0.0, 0.0)
    }

    pub const fn black() -> Self {
        Self::new(0.0, 0.0, 0.0)
    }

    pub const fn blue() -> Self {
        Self::new(0.0, 0.0, 0.8)
    }

    pub const fn dark_green() -> Self {
        Self::new(0.0, 0.5, 0.0)
    }

    pub const fn purple() -> Self {
        Self::new(0.5, 0.0, 0.5)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        NormalizedRgb::from_name(name).map(Self::from)
    }

    pub const fn normalized(self) -> NormalizedRgb {
        NormalizedRgb::clamped(self.r, self.g, self.b)
    }

    pub fn preset_name(self) -> Option<&'static str> {
        self.normalized().preset_name()
    }

    pub fn to_rgb_bytes(self) -> (u8, u8, u8) {
        self.normalized().to_rgb_bytes()
    }
}

impl Default for TextColor {
    fn default() -> Self {
        Self::dark_red()
    }
}

impl From<NormalizedRgb> for TextColor {
    fn from(color: NormalizedRgb) -> Self {
        Self {
            r: color.r(),
            g: color.g(),
            b: color.b(),
        }
    }
}

impl From<TextColor> for NormalizedRgb {
    fn from(color: TextColor) -> Self {
        color.normalized()
    }
}

impl<'de> Deserialize<'de> for TextColor {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let normalized = NormalizedRgb::deserialize(deserializer)?;
        Ok(Self::from(normalized))
    }
}

/// Non-secret identity of a translator backend for cache partitioning.
///
/// Authentication material is excluded; backends must include every non-secret
/// setting that can change translation output.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TranslatorCacheIdentity {
    backend: String,
    endpoint: String,
    model: String,
}

impl TranslatorCacheIdentity {
    pub fn new(
        backend: impl Into<String>,
        endpoint: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            backend: backend.into(),
            endpoint: endpoint.into(),
            model: model.into(),
        }
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn model(&self) -> &str {
        &self.model
    }
}

/// OpenAI-compatible translator backend configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslatorConfig {
    pub api_base: String,
    pub api_key: Option<String>,
    pub model: String,
    /// Number of retries after an initial failed attempt, clamped to `0..=10`.
    #[serde(
        default = "default_retry_count",
        deserialize_with = "deserialize_retry_count"
    )]
    pub retry_count: u32,
    /// Delay between retries in milliseconds, clamped to `0..=60_000`.
    #[serde(
        default = "default_retry_delay_ms",
        deserialize_with = "deserialize_retry_delay_ms"
    )]
    pub retry_delay_ms: u64,
}

impl TranslatorConfig {
    pub fn normalize(&mut self) {
        self.retry_count = self.retry_count.min(MAX_RETRY_COUNT);
        self.retry_delay_ms = self.retry_delay_ms.min(MAX_RETRY_DELAY_MS);
    }
}

const fn default_retry_count() -> u32 {
    3
}

const fn default_retry_delay_ms() -> u64 {
    1000
}

fn deserialize_retry_count<'de, D>(deserializer: D) -> std::result::Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    let clamped = value.clamp(0, i64::from(MAX_RETRY_COUNT));
    Ok(u32::try_from(clamped).unwrap_or(MAX_RETRY_COUNT))
}

fn deserialize_retry_delay_ms<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    let clamped = value.clamp(0, i64::try_from(MAX_RETRY_DELAY_MS).unwrap_or(i64::MAX));
    Ok(u64::try_from(clamped).unwrap_or(MAX_RETRY_DELAY_MS))
}

impl Default for TranslatorConfig {
    fn default() -> Self {
        Self {
            api_base: "http://localhost:8080/v1".to_string(),
            api_key: None,
            model: "default_model".to_string(),
            retry_count: default_retry_count(),
            retry_delay_ms: default_retry_delay_ms(),
        }
    }
}

/// Cache configuration for in-memory and on-disk layers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    #[serde(default = "default_true")]
    pub memory_enabled: bool,

    /// Maximum memory cache size in MiB, clamped to `16..=65_536`.
    #[serde(
        default = "default_memory_max_mb",
        deserialize_with = "deserialize_memory_max_mb"
    )]
    pub memory_max_mb: u64,

    /// Memory cache TTL in seconds (`0` disables expiry).
    #[serde(default)]
    pub memory_ttl_seconds: u64,

    #[serde(default = "default_true")]
    pub disk_enabled: bool,

    /// Disk cache directory (defaults to `$XDG_CACHE_HOME/pdf-translator` or `~/.cache/pdf-translator`).
    pub disk_path: Option<PathBuf>,
}

impl CacheConfig {
    pub fn normalize(&mut self) {
        self.memory_max_mb = self
            .memory_max_mb
            .clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
    }
}

const fn default_true() -> bool {
    true
}

const fn default_memory_max_mb() -> u64 {
    512
}

fn deserialize_memory_max_mb<'de, D>(deserializer: D) -> std::result::Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = u64::deserialize(deserializer)?;
    Ok(value.clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB))
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            memory_enabled: true,
            memory_max_mb: default_memory_max_mb(),
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: None,
        }
    }
}

/// Vetted optional font family whose rendering capability can be advertised
/// after local TrueType validation and shaping probes succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontPackKind {
    NotoCjkSc,
    NotoSansDevanagari,
    NotoSansThai,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FontPackConfig {
    pub kind: FontPackKind,
    pub path: PathBuf,
}

/// Application configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_source_lang")]
    pub source_lang: Lang,

    #[serde(default = "default_target_lang")]
    pub target_lang: Lang,

    #[serde(default)]
    pub text_color: TextColor,

    #[serde(default)]
    pub translator: TranslatorConfig,

    #[serde(default)]
    pub cache: CacheConfig,

    #[serde(default)]
    pub font_packs: Vec<FontPackConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            source_lang: default_source_lang(),
            target_lang: default_target_lang(),
            text_color: TextColor::default(),
            translator: TranslatorConfig::default(),
            cache: CacheConfig::default(),
            font_packs: Vec::new(),
        }
    }
}

impl AppConfig {
    /// Load configuration from `path`, resolving relative font-pack paths
    /// against its parent directory. Parse and validation errors propagate.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path).map_err(|e| {
            Error::ConfigLoad(format!(
                "Failed to read config file {}: {e}",
                path.display()
            ))
        })?;

        let mut config: Self = toml::from_str(&content)
            .map_err(|e| Error::ConfigLoad(format!("Failed to parse config: {e}")))?;
        config.normalize();
        config.resolve_font_pack_paths(path.parent().unwrap_or_else(|| Path::new("")));
        Ok(config)
    }

    /// Load from `$XDG_CONFIG_HOME/pdf-translator/config.toml` (or `~/.config/...`)
    /// then `./config.toml`. Returns `Err` if an existing file is invalid;
    /// falls back to defaults only when no config file exists.
    pub fn load() -> Result<Self> {
        Self::load_with_config_dir(crate::util::config_dir())
    }

    /// Discovery shared by [`Self::load`] with an explicit user config root.
    pub fn load_with_config_dir(user_config_dir: Option<PathBuf>) -> Result<Self> {
        if let Some(config_dir) = user_config_dir {
            let user_config = config_dir.join("pdf-translator").join("config.toml");
            if user_config.exists() {
                tracing::debug!("Loaded config from {}", user_config.display());
                return Self::from_file(&user_config);
            }
        }

        let local_config = PathBuf::from("config.toml");
        if local_config.exists() {
            tracing::debug!("Loaded config from ./config.toml");
            return Self::from_file(&local_config);
        }

        tracing::debug!("No config file found, using defaults");
        Ok(Self::default())
    }

    /// Clamp all bounded configuration values and sanitize color channels.
    pub fn normalize(&mut self) {
        self.text_color = self.text_color.normalized().into();
        self.translator.normalize();
        self.cache.normalize();
    }

    /// Return a normalized copy of this configuration.
    #[must_use]
    pub fn normalized(mut self) -> Self {
        self.normalize();
        self
    }

    fn resolve_font_pack_paths(&mut self, base_dir: &Path) {
        for pack in &mut self.font_packs {
            if pack.path.is_relative() {
                pack.path = base_dir.join(&pack.path);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct LanguageOption {
    pub code: &'static str,
    pub name: &'static str,
    pub flag: &'static str,
}

#[derive(Clone, Copy)]
struct LanguageEntry {
    code: &'static str,
    name: &'static str,
    flag: &'static str,
    optional_label: Option<&'static str>,
}

static ALL_LANGUAGES: &[LanguageEntry] = &[
    LanguageEntry {
        code: "fr",
        name: "French",
        flag: "🇫🇷",
        optional_label: None,
    },
    LanguageEntry {
        code: "en",
        name: "English",
        flag: "🇬🇧",
        optional_label: None,
    },
    LanguageEntry {
        code: "de",
        name: "German",
        flag: "🇩🇪",
        optional_label: None,
    },
    LanguageEntry {
        code: "es",
        name: "Spanish",
        flag: "🇪🇸",
        optional_label: None,
    },
    LanguageEntry {
        code: "it",
        name: "Italian",
        flag: "🇮🇹",
        optional_label: None,
    },
    LanguageEntry {
        code: "pt",
        name: "Portuguese",
        flag: "🇵🇹",
        optional_label: None,
    },
    LanguageEntry {
        code: "el",
        name: "Greek",
        flag: "🇬🇷",
        optional_label: None,
    },
    LanguageEntry {
        code: "ru",
        name: "Russian",
        flag: "🇷🇺",
        optional_label: None,
    },
    LanguageEntry {
        code: "uk",
        name: "Ukrainian",
        flag: "🇺🇦",
        optional_label: None,
    },
    LanguageEntry {
        code: "bg",
        name: "Bulgarian",
        flag: "🇧🇬",
        optional_label: None,
    },
    LanguageEntry {
        code: "ar",
        name: "Arabic",
        flag: "🇸🇦",
        optional_label: None,
    },
    LanguageEntry {
        code: "he",
        name: "Hebrew",
        flag: "🇮🇱",
        optional_label: None,
    },
    LanguageEntry {
        code: "fa",
        name: "Persian",
        flag: "🇮🇷",
        optional_label: None,
    },
    LanguageEntry {
        code: "ur",
        name: "Urdu",
        flag: "🇵🇰",
        optional_label: None,
    },
    LanguageEntry {
        code: "zh-CN",
        name: "Chinese",
        flag: "🇨🇳",
        optional_label: Some("Chinese (Simplified, horizontal)"),
    },
    LanguageEntry {
        code: "ja",
        name: "Japanese",
        flag: "🇯🇵",
        optional_label: None,
    },
    LanguageEntry {
        code: "hi",
        name: "Hindi",
        flag: "🇮🇳",
        optional_label: Some("Hindi"),
    },
    LanguageEntry {
        code: "th",
        name: "Thai",
        flag: "🇹🇭",
        optional_label: Some("Thai"),
    },
    LanguageEntry {
        code: "auto",
        name: "Auto",
        flag: "🔍",
        optional_label: None,
    },
];

static TARGET_LANGUAGE_CODES: &[&str] = &[
    "en", "fr", "de", "es", "it", "pt", "el", "ru", "uk", "bg", "he", "fa", "ur", "ar",
];

fn lookup_language(code: &str) -> Option<LanguageEntry> {
    ALL_LANGUAGES
        .iter()
        .find(|entry| entry.code == code)
        .copied()
}

pub fn source_languages() -> Vec<LanguageOption> {
    ALL_LANGUAGES
        .iter()
        .map(|entry| LanguageOption {
            code: entry.code,
            name: entry.name,
            flag: entry.flag,
        })
        .collect()
}

pub fn target_languages() -> Vec<LanguageOption> {
    TARGET_LANGUAGE_CODES
        .iter()
        .copied()
        .filter_map(lookup_language)
        .map(|entry| LanguageOption {
            code: entry.code,
            name: entry.name,
            flag: entry.flag,
        })
        .collect()
}

pub(crate) fn optional_target(code: &str) -> Option<LanguageOption> {
    let entry = lookup_language(code)?;
    let label = entry.optional_label?;
    Some(LanguageOption {
        code: entry.code,
        name: label,
        flag: entry.flag,
    })
}

pub const DEFAULT_SOURCE_LANG: &str = "fr";
pub const DEFAULT_TARGET_LANG: &str = "en";

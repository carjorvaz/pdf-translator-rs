use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Language codes following ISO 639-1 with regional variants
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

// Serde default functions for common languages
fn default_source_lang() -> Lang {
    Lang::new("fr")
}

fn default_target_lang() -> Lang {
    Lang::new("en")
}

impl std::fmt::Display for Lang {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<&str> for Lang {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for Lang {
    fn from(s: String) -> Self {
        Self(s)
    }
}

/// Text color for translation overlay
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TextColor {
    pub r: f32,
    pub g: f32,
    pub b: f32,
}

impl TextColor {
    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self { r, g, b }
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
        match name.to_lowercase().as_str() {
            "darkred" | "dark_red" | "dark-red" => Some(Self::dark_red()),
            "black" => Some(Self::black()),
            "blue" => Some(Self::blue()),
            "darkgreen" | "dark_green" | "dark-green" => Some(Self::dark_green()),
            "purple" => Some(Self::purple()),
            _ => None,
        }
    }

    /// Convert to RGB bytes (0-255)
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn to_rgb_bytes(&self) -> (u8, u8, u8) {
        // Values are clamped to 0.0-1.0 range, so conversion is safe
        (
            (self.r.clamp(0.0, 1.0) * 255.0) as u8,
            (self.g.clamp(0.0, 1.0) * 255.0) as u8,
            (self.b.clamp(0.0, 1.0) * 255.0) as u8,
        )
    }

    /// Convert to CSS rgb() string
    pub fn to_css(&self) -> String {
        let (r, g, b) = self.to_rgb_bytes();
        format!("rgb({r}, {g}, {b})")
    }
}

impl Default for TextColor {
    fn default() -> Self {
        Self::dark_red()
    }
}

/// Non-secret identity of a translator backend for cache partitioning.
///
/// Authentication material is deliberately excluded. Backends must include
/// every non-secret setting that can change translation output.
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

/// Translator backend configuration for OpenAI-compatible APIs.
///
/// Supports llama.cpp, Ollama, DeepSeek, OpenAI, and any other OpenAI-compatible API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranslatorConfig {
    pub api_base: String,
    pub api_key: Option<String>,
    pub model: String,
    /// Number of retries for failed translation requests.
    ///
    /// Clamped to `0..=10` at load time; the default is 3.
    #[serde(
        default = "default_retry_count",
        deserialize_with = "deserialize_retry_count"
    )]
    pub retry_count: u32,
    /// Delay between retries in milliseconds.
    ///
    /// Clamped to `0..=60_000` at load time; the default is 1000.
    #[serde(
        default = "default_retry_delay_ms",
        deserialize_with = "deserialize_retry_delay_ms"
    )]
    pub retry_delay_ms: u64,
}

impl TranslatorConfig {
    /// Create a new translator config
    pub fn new(
        api_base: impl Into<String>,
        api_key: Option<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            api_base: api_base.into(),
            api_key,
            model: model.into(),
            retry_count: default_retry_count(),
            retry_delay_ms: default_retry_delay_ms(),
        }
    }
}

/// Upper bound for `retry_count`; larger values are clamped at load time.
const MAX_RETRY_COUNT: u32 = 10;
/// Upper bound for `retry_delay_ms`; larger values are clamped at load time.
const MAX_RETRY_DELAY_MS: u64 = 60_000;

const fn default_retry_count() -> u32 {
    3
}

const fn default_retry_delay_ms() -> u64 {
    1000
}

/// Deserialize `retry_count` with load-time clamping: negative values clamp to 0
/// and values above [`MAX_RETRY_COUNT`] clamp to it.
fn deserialize_retry_count<'de, D>(deserializer: D) -> Result<u32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    // Clamp in the source type first (negative -> 0, oversized -> MAX): the
    // clamped value is guaranteed to fit u32, so the conversion below cannot
    // lose sign or truncate.
    let clamped = value.clamp(0, i64::from(MAX_RETRY_COUNT));
    Ok(u32::try_from(clamped).unwrap_or(MAX_RETRY_COUNT))
}

/// Deserialize `retry_delay_ms` with load-time clamping: negative values clamp
/// to 0 and values above [`MAX_RETRY_DELAY_MS`] clamp to it.
fn deserialize_retry_delay_ms<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    // Clamp in the source type first (negative -> 0, oversized -> MAX): the
    // clamped value is guaranteed to fit u64, so the conversion below cannot
    // lose sign or truncate.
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

/// Cache configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    /// Enable memory cache
    #[serde(default = "default_true")]
    pub memory_enabled: bool,

    /// Maximum memory cache size in megabytes.
    ///
    /// Clamped to `16..=65_536` at load time; the default is 512.
    #[serde(default = "default_memory_max_mb")]
    pub memory_max_mb: u64,

    /// Memory cache TTL in seconds (0 = no expiry)
    #[serde(default)]
    pub memory_ttl_seconds: u64,

    /// Enable disk cache
    #[serde(default = "default_true")]
    pub disk_enabled: bool,

    /// Disk cache directory (defaults to .cache/pdf-translator)
    pub disk_path: Option<PathBuf>,
}

const fn default_true() -> bool {
    true
}

/// Lower bound for `memory_max_mb`; smaller values are clamped at load time.
const MIN_MEMORY_MAX_MB: u64 = 16;
/// Upper bound for `memory_max_mb`; larger values are clamped at load time.
const MAX_MEMORY_MAX_MB: u64 = 65_536;

const fn default_memory_max_mb() -> u64 {
    512
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            memory_enabled: true,
            memory_max_mb: 512,
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: None,
        }
    }
}

/// A vetted optional font family whose rendering capability can be advertised.
///
/// The application deliberately does not infer target-language support from
/// arbitrary font metadata. Each kind has a fixed shaping script, language,
/// and coverage contract; the user supplies only the local static TrueType file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FontPackKind {
    /// Noto Sans CJK Simplified Chinese, horizontal writing only.
    NotoCjkSc,
    /// Noto Sans Devanagari, initially advertised for Hindi.
    NotoSansDevanagari,
    /// Noto Sans Thai.
    NotoSansThai,
}

/// An opt-in, user-installed static TrueType font pack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FontPackConfig {
    pub kind: FontPackKind,
    pub path: PathBuf,
}

/// Application configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Source language
    #[serde(default = "default_source_lang")]
    pub source_lang: Lang,

    /// Target language
    #[serde(default = "default_target_lang")]
    pub target_lang: Lang,

    /// Translation text color
    #[serde(default)]
    pub text_color: TextColor,

    /// Translator backend configuration
    #[serde(default)]
    pub translator: TranslatorConfig,

    /// Cache configuration
    #[serde(default)]
    pub cache: CacheConfig,

    /// Optional local font packs. No fonts are downloaded automatically.
    #[serde(default)]
    pub font_packs: Vec<FontPackConfig>,

    /// PDF rendering scale factor (default: 2.0 for high DPI).
    ///
    /// Must be finite (NaN/inf are rejected at load time); other values are
    /// clamped to `0.25..=4.0`.
    #[serde(default = "default_render_scale")]
    pub render_scale: f32,

    /// Pages to load per batch in web UI
    #[serde(default = "default_pages_per_load")]
    pub pages_per_load: usize,
}

/// Lower bound for `render_scale`; smaller values are clamped at load time.
const MIN_RENDER_SCALE: f32 = 0.25;
/// Upper bound for `render_scale`; larger values are clamped at load time.
const MAX_RENDER_SCALE: f32 = 4.0;

const fn default_render_scale() -> f32 {
    2.0
}

const fn default_pages_per_load() -> usize {
    2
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
            render_scale: default_render_scale(),
            pages_per_load: default_pages_per_load(),
        }
    }
}

impl AppConfig {
    /// Load configuration from file.
    ///
    /// Relative font-pack paths are resolved against the directory containing
    /// the config file, so packs are found regardless of the process working
    /// directory. Parse and validation failures are returned as errors rather
    /// than silently falling back to defaults.
    pub fn from_file(path: impl AsRef<std::path::Path>) -> Result<Self, crate::error::Error> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path).map_err(|e| {
            crate::error::Error::ConfigLoad(format!(
                "Failed to read config file {}: {}",
                path.display(),
                e
            ))
        })?;

        let mut config: Self = toml::from_str(&content)
            .map_err(|e| crate::error::Error::ConfigLoad(format!("Failed to parse config: {e}")))?;
        config.validate_and_normalize()?;
        config.resolve_font_pack_paths(path.parent().unwrap_or_else(|| std::path::Path::new("")));
        Ok(config)
    }

    /// Load from default locations (~/.config/pdf-translator/config.toml, ./config.toml).
    ///
    /// Returns `Err` when an existing config file fails to parse or validate.
    /// Defaults are used only when no config file is found.
    pub fn load() -> crate::error::Result<Self> {
        Self::try_load()
    }

    /// Load from default locations (~/.config/pdf-translator/config.toml, ./config.toml).
    ///
    /// Returns `Err` when an existing config file fails to parse or validate.
    /// Defaults are used only when no config file is found.
    pub fn try_load() -> crate::error::Result<Self> {
        Self::try_load_from(crate::util::config_dir())
    }

    /// Discovery shared by [`Self::try_load`]; `user_config_dir` is the
    /// directory searched for `pdf-translator/config.toml`.
    fn try_load_from(user_config_dir: Option<PathBuf>) -> crate::error::Result<Self> {
        // Try user config
        if let Some(config_dir) = user_config_dir {
            let user_config = config_dir.join("pdf-translator").join("config.toml");
            if user_config.exists() {
                tracing::debug!("Loaded config from {}", user_config.display());
                return Self::from_file(&user_config);
            }
        }

        // Try local config
        let local_config = PathBuf::from("config.toml");
        if local_config.exists() {
            tracing::debug!("Loaded config from ./config.toml");
            return Self::from_file(&local_config);
        }

        // No config file found: defaults are safe.
        tracing::debug!("No config file found, using defaults");
        Ok(Self::default())
    }

    /// Apply load-time validation and clamping so a typo in a config file cannot
    /// produce degenerate runtime behavior (non-finite render scales, absurd
    /// cache sizes). Returns `Err` for values that cannot be repaired.
    fn validate_and_normalize(&mut self) -> crate::error::Result<()> {
        if !self.render_scale.is_finite() {
            return Err(crate::error::Error::ConfigInvalid {
                field: "render_scale".to_string(),
                reason: format!("must be a finite number, got {}", self.render_scale),
            });
        }
        self.render_scale = self.render_scale.clamp(MIN_RENDER_SCALE, MAX_RENDER_SCALE);
        self.cache.memory_max_mb = self
            .cache
            .memory_max_mb
            .clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
        Ok(())
    }

    /// Resolve relative font-pack paths against `base_dir` (the directory of the
    /// config file the values came from). Absolute paths are left untouched.
    fn resolve_font_pack_paths(&mut self, base_dir: &std::path::Path) {
        for pack in &mut self.font_packs {
            if pack.path.is_relative() {
                pack.path = base_dir.join(&pack.path);
            }
        }
    }
    /// Reject output languages that the PDF overlay renderer cannot produce.
    ///
    /// Source languages are intentionally unrestricted because they are consumed
    /// by the translation backend rather than rendered into the output PDF.
    pub fn validate_target_language(&self) -> crate::error::Result<()> {
        crate::FontRegistry::from_config(self)?.validate_target_language(&self.target_lang)
    }

    /// Return built-in targets plus only the optional targets whose configured
    /// files passed format, licensing, coverage, and shaping validation.
    pub fn available_target_languages(&self) -> crate::error::Result<Vec<LanguageOption>> {
        Ok(crate::FontRegistry::from_config(self)?.available_target_languages())
    }
}

/// A language option for UI dropdowns
#[derive(Debug, Clone)]
pub struct LanguageOption {
    /// ISO language code (e.g., "en", "fr", "zh-CN")
    pub code: &'static str,
    /// Display name (e.g., "English", "French")
    pub name: &'static str,
    /// Flag emoji
    pub flag: &'static str,
}

/// Languages available as translation source.
/// Includes all languages since input encoding is handled by the translation API.
pub fn source_languages() -> Vec<LanguageOption> {
    vec![
        LanguageOption {
            code: "fr",
            name: "French",
            flag: "🇫🇷",
        },
        LanguageOption {
            code: "en",
            name: "English",
            flag: "🇬🇧",
        },
        LanguageOption {
            code: "de",
            name: "German",
            flag: "🇩🇪",
        },
        LanguageOption {
            code: "es",
            name: "Spanish",
            flag: "🇪🇸",
        },
        LanguageOption {
            code: "it",
            name: "Italian",
            flag: "🇮🇹",
        },
        LanguageOption {
            code: "pt",
            name: "Portuguese",
            flag: "🇵🇹",
        },
        LanguageOption {
            code: "el",
            name: "Greek",
            flag: "🇬🇷",
        },
        LanguageOption {
            code: "ru",
            name: "Russian",
            flag: "🇷🇺",
        },
        LanguageOption {
            code: "uk",
            name: "Ukrainian",
            flag: "🇺🇦",
        },
        LanguageOption {
            code: "bg",
            name: "Bulgarian",
            flag: "🇧🇬",
        },
        LanguageOption {
            code: "ar",
            name: "Arabic",
            flag: "🇸🇦",
        },
        LanguageOption {
            code: "he",
            name: "Hebrew",
            flag: "🇮🇱",
        },
        LanguageOption {
            code: "fa",
            name: "Persian",
            flag: "🇮🇷",
        },
        LanguageOption {
            code: "ur",
            name: "Urdu",
            flag: "🇵🇰",
        },
        LanguageOption {
            code: "zh-CN",
            name: "Chinese",
            flag: "🇨🇳",
        },
        LanguageOption {
            code: "ja",
            name: "Japanese",
            flag: "🇯🇵",
        },
        LanguageOption {
            code: "hi",
            name: "Hindi",
            flag: "🇮🇳",
        },
        LanguageOption {
            code: "th",
            name: "Thai",
            flag: "🇹🇭",
        },
        LanguageOption {
            code: "auto",
            name: "Auto",
            flag: "🔍",
        },
    ]
}

/// Languages available as translation targets.
/// Limited to scripts the bundled font and PDF renderer can render correctly.
pub fn target_languages() -> Vec<LanguageOption> {
    vec![
        LanguageOption {
            code: "en",
            name: "English",
            flag: "🇬🇧",
        },
        LanguageOption {
            code: "fr",
            name: "French",
            flag: "🇫🇷",
        },
        LanguageOption {
            code: "de",
            name: "German",
            flag: "🇩🇪",
        },
        LanguageOption {
            code: "es",
            name: "Spanish",
            flag: "🇪🇸",
        },
        LanguageOption {
            code: "it",
            name: "Italian",
            flag: "🇮🇹",
        },
        LanguageOption {
            code: "pt",
            name: "Portuguese",
            flag: "🇵🇹",
        },
        LanguageOption {
            code: "el",
            name: "Greek",
            flag: "🇬🇷",
        },
        LanguageOption {
            code: "ru",
            name: "Russian",
            flag: "🇷🇺",
        },
        LanguageOption {
            code: "uk",
            name: "Ukrainian",
            flag: "🇺🇦",
        },
        LanguageOption {
            code: "bg",
            name: "Bulgarian",
            flag: "🇧🇬",
        },
        LanguageOption {
            code: "he",
            name: "Hebrew",
            flag: "🇮🇱",
        },
        LanguageOption {
            code: "fa",
            name: "Persian",
            flag: "🇮🇷",
        },
        LanguageOption {
            code: "ur",
            name: "Urdu",
            flag: "🇵🇰",
        },
        LanguageOption {
            code: "ar",
            name: "Arabic",
            flag: "🇸🇦",
        },
    ]
}

pub(crate) fn optional_target(code: &str) -> Option<LanguageOption> {
    match code {
        "zh-CN" => Some(LanguageOption {
            code: "zh-CN",
            name: "Chinese (Simplified, horizontal)",
            flag: "🇨🇳",
        }),
        "hi" => Some(LanguageOption {
            code: "hi",
            name: "Hindi",
            flag: "🇮🇳",
        }),
        "th" => Some(LanguageOption {
            code: "th",
            name: "Thai",
            flag: "🇹🇭",
        }),
        _ => None,
    }
}

/// Default source language code
pub const DEFAULT_SOURCE_LANG: &str = "fr";
/// Default target language code
pub const DEFAULT_TARGET_LANG: &str = "en";
/// Default text color name
pub const DEFAULT_TEXT_COLOR: &str = "blue";

/// Get flag emoji for a language code.
///
/// Returns a globe emoji for unknown language codes.
pub fn flag_for_lang(code: &str) -> &'static str {
    match code {
        "fr" => "🇫🇷",
        "en" => "🇬🇧",
        "de" => "🇩🇪",
        "es" => "🇪🇸",
        "it" => "🇮🇹",
        "pt" => "🇵🇹",
        "zh-CN" => "🇨🇳",
        "ja" => "🇯🇵",
        "ar" => "🇸🇦",
        "el" => "🇬🇷",
        "ru" => "🇷🇺",
        "uk" => "🇺🇦",
        "bg" => "🇧🇬",
        "he" => "🇮🇱",
        "fa" => "🇮🇷",
        "ur" => "🇵🇰",
        "hi" => "🇮🇳",
        "th" => "🇹🇭",
        "auto" => "🔍",
        _ => "🌐",
    }
}

/// Color options for UI
pub fn color_options() -> Vec<(&'static str, TextColor)> {
    vec![
        ("Dark Red", TextColor::dark_red()),
        ("Black", TextColor::black()),
        ("Blue", TextColor::blue()),
        ("Dark Green", TextColor::dark_green()),
        ("Purple", TextColor::purple()),
    ]
}

#[cfg(test)]
mod language_tests {
    use std::collections::BTreeSet;

    use super::{AppConfig, source_languages, target_languages};

    #[test]
    fn every_render_target_is_also_available_as_a_source() {
        let source_codes = source_languages()
            .into_iter()
            .map(|language| language.code)
            .collect::<BTreeSet<_>>();

        for target in target_languages() {
            assert!(
                source_codes.contains(target.code),
                "render target {} is missing from source languages",
                target.code
            );
        }
    }
    #[test]
    fn optional_targets_are_not_advertised_without_validated_packs() -> crate::error::Result<()> {
        let targets = AppConfig::default().available_target_languages()?;
        for optional in ["zh-CN", "hi", "th"] {
            assert!(!targets.iter().any(|language| language.code == optional));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::float_cmp,
    clippy::float_cmp_const,
    clippy::unwrap_used,
    clippy::expect_used
)]
mod config_tests {
    use std::path::PathBuf;

    use super::AppConfig;

    #[test]
    fn retry_and_cache_values_are_clamped_on_load() -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
render_scale = 42.0

[translator]
api_base = "http://localhost:11434/v1"
model = "test"
retry_count = 99
retry_delay_ms = 999_999_999

[cache]
memory_max_mb = 99_999_999
"#,
        )?;
        let config = AppConfig::from_file(&path)?;
        assert_eq!(config.translator.retry_count, 10);
        assert_eq!(config.translator.retry_delay_ms, 60_000);
        assert_eq!(config.cache.memory_max_mb, 65_536);
        assert_eq!(config.render_scale, 4.0);
        Ok(())
    }

    #[test]
    fn small_values_are_clamped_upward_on_load() -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            "
render_scale = 0.05

[cache]
memory_max_mb = 0
",
        )?;
        let config = AppConfig::from_file(&path)?;
        assert_eq!(config.render_scale, 0.25);
        assert_eq!(config.cache.memory_max_mb, 16);
        Ok(())
    }

    #[test]
    fn negative_retry_values_clamp_to_zero() -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[translator]
api_base = "http://localhost:11434/v1"
model = "test"
retry_count = -3
retry_delay_ms = -1
"#,
        )?;
        let config = AppConfig::from_file(&path)?;
        assert_eq!(config.translator.retry_count, 0);
        assert_eq!(config.translator.retry_delay_ms, 0);
        Ok(())
    }

    #[test]
    fn non_finite_render_scale_is_rejected() -> crate::error::Result<()> {
        for literal in ["nan", "inf", "-inf"] {
            let directory = tempfile::tempdir().expect("temp directory");
            let path = directory.path().join("config.toml");
            std::fs::write(&path, format!("render_scale = {literal}\n"))?;
            let error =
                AppConfig::from_file(&path).expect_err("non-finite render_scale must be rejected");
            assert!(
                matches!(
                    &error,
                    crate::error::Error::ConfigInvalid { field, .. } if field == "render_scale"
                ),
                "literal {literal}: unexpected error {error:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn parse_failure_in_existing_file_is_an_error() -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("config.toml");
        // Unterminated table header: a TOML parse error.
        std::fs::write(&path, "[translator\nretry_count = 3")?;
        assert!(AppConfig::from_file(&path).is_err());

        // Wrong value type for a known key: a deserialization error.
        std::fs::write(&path, "[translator]\nretry_count = \"three\"\n")?;
        assert!(AppConfig::from_file(&path).is_err());
        Ok(())
    }

    #[test]
    fn try_load_propagates_errors_of_existing_config_and_defaults_without_one()
    -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let config_dir = directory.path().join("pdf-translator");
        std::fs::create_dir_all(&config_dir)?;
        std::fs::write(
            config_dir.join("config.toml"),
            "[translator\nretry_count = 3",
        )?;

        let broken = AppConfig::try_load_from(Some(directory.path().to_path_buf()));

        // Remove the config: the same search must now fall back to defaults.
        std::fs::remove_file(config_dir.join("config.toml"))?;
        let defaults = AppConfig::try_load_from(Some(directory.path().to_path_buf()))?;

        assert!(
            broken.is_err(),
            "broken existing config must propagate, got {broken:?}"
        );
        assert_eq!(defaults.source_lang.as_str(), "fr");
        assert_eq!(defaults.render_scale, 2.0);
        assert_eq!(defaults.translator.retry_count, 3);
        Ok(())
    }

    #[test]
    fn relative_font_pack_paths_resolve_against_config_directory() -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[[font_packs]]
kind = "noto_cjk_sc"
path = "fonts/NotoSansCJKsc-Regular.otf"
"#,
        )?;
        let config = AppConfig::from_file(&path)?;
        assert_eq!(config.font_packs.len(), 1);
        assert_eq!(
            config.font_packs[0].path,
            directory.path().join("fonts/NotoSansCJKsc-Regular.otf")
        );
        Ok(())
    }

    #[test]
    fn absolute_font_pack_paths_are_left_unchanged() -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
[[font_packs]]
kind = "noto_sans_devanagari"
path = "/usr/share/fonts/NotoSansDevanagari-Regular.ttf"
"#,
        )?;
        let config = AppConfig::from_file(&path)?;
        assert_eq!(config.font_packs.len(), 1);
        assert_eq!(
            config.font_packs[0].path,
            PathBuf::from("/usr/share/fonts/NotoSansDevanagari-Regular.ttf")
        );
        Ok(())
    }
}

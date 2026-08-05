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
        config.validate_and_normalize();
        config.resolve_font_pack_paths(path.parent().unwrap_or_else(|| std::path::Path::new("")));
        Ok(config)
    }

    /// Load from default locations (~/.config/pdf-translator/config.toml, ./config.toml).
    ///
    /// Returns `Err` when an existing config file fails to parse or validate.
    /// Defaults are used only when no config file is found.
    pub fn load() -> crate::error::Result<Self> {
        Self::try_load_from(crate::util::config_dir())
    }

    /// Discovery shared by [`Self::load`]; `user_config_dir` is the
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

    /// Apply load-time clamping so a typo in a config file cannot produce
    /// degenerate runtime behavior (absurd cache sizes).
    fn validate_and_normalize(&mut self) {
        self.cache.memory_max_mb = self
            .cache
            .memory_max_mb
            .clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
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

/// Canonical language data: every {code, name, flag} triple is defined exactly
/// once here, and [`source_languages`], [`target_languages`], and
/// [`optional_target`] are derived from it by filtering.
///
/// The table is ordered as the [`source_languages`] dropdown; the target
/// dropdown order is preserved separately by [`TARGET_LANGUAGE_CODES`].
#[derive(Clone, Copy)]
struct LanguageEntry {
    code: &'static str,
    name: &'static str,
    flag: &'static str,
    /// `Some(label)` when this language is a pack-only optional target; `label`
    /// is the text shown in the optional-target dropdown (it may differ from
    /// `name`, e.g. "Chinese (Simplified, horizontal)").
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

/// Codes advertised as render targets, in [`target_languages`] dropdown order.
static TARGET_LANGUAGE_CODES: &[&str] = &[
    "en", "fr", "de", "es", "it", "pt", "el", "ru", "uk", "bg", "he", "fa", "ur", "ar",
];

/// Look up a language in the canonical table by code.
fn lookup_language(code: &str) -> Option<LanguageEntry> {
    ALL_LANGUAGES
        .iter()
        .find(|entry| entry.code == code)
        .copied()
}

/// Languages available as translation source.
/// Includes all languages since input encoding is handled by the translation API.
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

/// Languages available as translation targets.
/// Limited to scripts the bundled font and PDF renderer can render correctly.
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

/// Default source language code
pub const DEFAULT_SOURCE_LANG: &str = "fr";
/// Default target language code
pub const DEFAULT_TARGET_LANG: &str = "en";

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
        let targets =
            crate::FontRegistry::from_config(&AppConfig::default())?.available_target_languages();
        for optional in ["zh-CN", "hi", "th"] {
            assert!(!targets.iter().any(|language| language.code == optional));
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used)]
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
        Ok(())
    }

    #[test]
    fn small_values_are_clamped_upward_on_load() -> crate::error::Result<()> {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("config.toml");
        std::fs::write(
            &path,
            "
[cache]
memory_max_mb = 0
",
        )?;
        let config = AppConfig::from_file(&path)?;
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

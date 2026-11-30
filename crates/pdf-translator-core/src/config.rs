use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

pub const MAX_RETRY_COUNT: u32 = 10;
pub const MAX_RETRY_DELAY_MS: u64 = 60_000;
pub const MIN_MEMORY_MAX_MB: u64 = 16;
pub const MAX_MEMORY_MAX_MB: u64 = 65_536;
pub const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
pub const MAX_DOTENV_BYTES: u64 = 256 * 1024;
const MAX_DOTENV_ENTRIES: usize = 4_096;
const MAX_API_KEY_BYTES: usize = 8 * 1024;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct DotEnv {
    entries: BTreeMap<String, String>,
}

impl fmt::Debug for DotEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DotEnv")
            .field("entry_count", &self.entries.len())
            .finish()
    }
}

impl DotEnv {
    pub fn load_cwd() -> Self {
        Self::load_path(Path::new(".env"))
    }

    pub fn load_path(path: impl AsRef<Path>) -> Self {
        let Ok(file) = File::open(path.as_ref()) else {
            return Self::default();
        };
        let Ok(metadata) = file.metadata() else {
            return Self::default();
        };
        if !metadata.is_file() || metadata.len() > MAX_DOTENV_BYTES {
            return Self::default();
        }
        let initial_cap = usize::try_from(metadata.len()).unwrap_or(0);
        let mut raw = Vec::with_capacity(initial_cap);
        if file
            .take(MAX_DOTENV_BYTES.saturating_add(1))
            .read_to_end(&mut raw)
            .is_err()
        {
            return Self::default();
        }
        if u64::try_from(raw.len()).unwrap_or(u64::MAX) > MAX_DOTENV_BYTES {
            return Self::default();
        }
        let Ok(content) = String::from_utf8(raw) else {
            return Self::default();
        };
        Self::parse(&content)
    }

    pub fn parse(content: &str) -> Self {
        let mut entries = BTreeMap::new();
        let body = content.strip_prefix('\u{feff}').unwrap_or(content);
        for raw_line in body.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let line = trimmed
                .strip_prefix("export")
                .filter(|rest| rest.starts_with(|ch: char| ch.is_ascii_whitespace()))
                .map_or(trimmed, str::trim_start);
            let Some((raw_key, raw_value)) = line.split_once('=') else {
                continue;
            };
            let key = raw_key.trim();
            if !is_valid_env_key(key) {
                continue;
            }
            if !entries.contains_key(key) && entries.len() >= MAX_DOTENV_ENTRIES {
                break;
            }
            entries.insert(key.to_owned(), parse_dotenv_value(raw_value));
        }
        Self { entries }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    pub fn get_env(&self, key: &str) -> Option<String> {
        match std::env::var(key) {
            Ok(value) => Some(value),
            Err(std::env::VarError::NotPresent) => self.entries.get(key).cloned(),
            Err(std::env::VarError::NotUnicode(_)) => None,
        }
    }
}

fn is_valid_env_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && !bytes[0].is_ascii_digit()
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn parse_dotenv_value(raw: &str) -> String {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let mut out = String::with_capacity(rest.len());
        let mut escaped = false;
        for ch in rest.chars() {
            if escaped {
                match ch {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                break;
            } else {
                out.push(ch);
            }
        }
        if escaped {
            out.push('\\');
        }
        return out;
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        return rest
            .split_once('\'')
            .map_or(rest, |(value, _)| value)
            .to_owned();
    }
    if trimmed.starts_with('#') {
        return String::new();
    }
    let mut prev_ws = false;
    for (idx, ch) in trimmed.char_indices() {
        if ch == '#' && prev_ws {
            return trimmed[..idx].trim_end().to_owned();
        }
        prev_ws = ch.is_ascii_whitespace();
    }
    trimmed.trim_end().to_owned()
}

// Refuse symlinks via `O_NOFOLLOW` on Unix and verify `fstat` `is_file()` on the opened fd.
pub fn open_regular_file_nofollow(path: &Path) -> std::io::Result<File> {
    let file = open_no_follow(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("path is not a regular file: {}", path.display()),
        ))
    }
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> std::io::Result<File> {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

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

impl fmt::Display for Lang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SourceLang {
    Auto,
    Explicit(Lang),
}

impl SourceLang {
    #[must_use]
    pub fn from_lang(lang: &Lang) -> Self {
        if lang.as_str().trim().eq_ignore_ascii_case("auto") {
            Self::Auto
        } else {
            Self::Explicit(lang.clone())
        }
    }

    #[must_use]
    pub const fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }

    #[must_use]
    pub fn as_lang(&self) -> Lang {
        match self {
            Self::Auto => Lang::new("auto"),
            Self::Explicit(lang) => lang.clone(),
        }
    }
}

impl From<&Lang> for SourceLang {
    fn from(lang: &Lang) -> Self {
        Self::from_lang(lang)
    }
}

impl From<Lang> for SourceLang {
    fn from(lang: Lang) -> Self {
        if lang.as_str().trim().eq_ignore_ascii_case("auto") {
            Self::Auto
        } else {
            Self::Explicit(lang)
        }
    }
}

impl fmt::Display for SourceLang {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Explicit(lang) => write!(f, "{lang}"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    pub fn parse(raw: &str) -> Result<Option<Self>> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.len() > MAX_API_KEY_BYTES {
            return Err(Error::ConfigInvalid {
                field: "api_key".to_string(),
                reason: format!("API key exceeds {MAX_API_KEY_BYTES} bytes"),
            });
        }
        if trimmed.chars().any(char::is_control) {
            return Err(Error::ConfigInvalid {
                field: "api_key".to_string(),
                reason: "API key must not contain control characters".to_string(),
            });
        }
        Ok(Some(Self(trimmed.to_owned())))
    }

    pub fn try_from_optional(raw: Option<&str>) -> Result<Option<Self>> {
        raw.map_or(Ok(None), Self::parse)
    }

    pub fn try_from_owned(raw: Option<String>) -> Result<Option<Self>> {
        let Some(raw) = raw else {
            return Ok(None);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if trimmed.len() > MAX_API_KEY_BYTES {
            return Err(Error::ConfigInvalid {
                field: "api_key".to_string(),
                reason: format!("API key exceeds {MAX_API_KEY_BYTES} bytes"),
            });
        }
        if trimmed.chars().any(char::is_control) {
            return Err(Error::ConfigInvalid {
                field: "api_key".to_string(),
                reason: "API key must not contain control characters".to_string(),
            });
        }
        if trimmed.len() == raw.len() {
            Ok(Some(Self(raw)))
        } else {
            Ok(Some(Self(trimmed.to_owned())))
        }
    }

    #[must_use]
    pub fn from_optional_sanitized(raw: Option<String>) -> Option<Self> {
        Self::try_from_owned(raw).ok().flatten()
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey([REDACTED])")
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

    pub const fn new(r: f32, g: f32, b: f32) -> Self {
        Self::clamped(r, g, b)
    }

    pub const fn dark_red() -> Self {
        Self::DARK_RED
    }

    pub const fn black() -> Self {
        Self::BLACK
    }

    pub const fn blue() -> Self {
        Self::BLUE
    }

    pub const fn dark_green() -> Self {
        Self::DARK_GREEN
    }

    pub const fn purple() -> Self {
        Self::PURPLE
    }

    #[must_use]
    pub const fn normalized(self) -> Self {
        self
    }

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

pub type TextColor = NormalizedRgb;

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

#[derive(Clone, Serialize, Deserialize)]
pub struct TranslatorConfig {
    pub api_base: String,
    pub api_key: Option<String>,
    pub model: String,
    #[serde(
        default = "default_retry_count",
        deserialize_with = "deserialize_retry_count"
    )]
    pub retry_count: u32,
    #[serde(
        default = "default_retry_delay_ms",
        deserialize_with = "deserialize_retry_delay_ms"
    )]
    pub retry_delay_ms: u64,
}

impl fmt::Debug for TranslatorConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = self
            .api_key
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(|_| "[REDACTED]");
        f.debug_struct("TranslatorConfig")
            .field("api_base", &self.api_base)
            .field("api_key", &redacted_key)
            .field("model", &self.model)
            .field("retry_count", &self.retry_count)
            .field("retry_delay_ms", &self.retry_delay_ms)
            .finish()
    }
}

impl TranslatorConfig {
    pub fn normalize(&mut self) {
        self.retry_count = self.retry_count.min(MAX_RETRY_COUNT);
        self.retry_delay_ms = self.retry_delay_ms.min(MAX_RETRY_DELAY_MS);
        if self
            .api_key
            .as_deref()
            .is_some_and(|key| key.trim().is_empty())
        {
            self.api_key = None;
        }
    }

    pub fn validated_api_key(&self) -> Result<Option<ApiKey>> {
        ApiKey::try_from_optional(self.api_key.as_deref())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryCachePolicy {
    Disabled,
    Enabled { max_mb: u64, ttl: Option<Duration> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiskCachePolicy {
    Disabled,
    Enabled { path: PathBuf },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheConfig {
    #[serde(default = "default_true")]
    pub memory_enabled: bool,

    #[serde(
        default = "default_memory_max_mb",
        deserialize_with = "deserialize_memory_max_mb"
    )]
    pub memory_max_mb: u64,

    #[serde(default)]
    pub memory_ttl_seconds: u64,

    #[serde(default = "default_true")]
    pub disk_enabled: bool,

    pub disk_path: Option<PathBuf>,
}

impl CacheConfig {
    pub fn normalize(&mut self) {
        self.memory_max_mb = self
            .memory_max_mb
            .clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
    }

    #[must_use]
    pub fn memory_policy(&self) -> MemoryCachePolicy {
        if !self.memory_enabled {
            return MemoryCachePolicy::Disabled;
        }
        let max_mb = self
            .memory_max_mb
            .clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
        let ttl =
            (self.memory_ttl_seconds > 0).then(|| Duration::from_secs(self.memory_ttl_seconds));
        MemoryCachePolicy::Enabled { max_mb, ttl }
    }

    #[must_use]
    pub fn disk_policy(&self) -> DiskCachePolicy {
        if !self.disk_enabled {
            return DiskCachePolicy::Disabled;
        }
        let path = self
            .disk_path
            .clone()
            .unwrap_or_else(crate::util::translation_cache_path);
        DiskCachePolicy::Enabled { path }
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
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = File::open(path).map_err(|error| {
            Error::ConfigLoad(format!(
                "Failed to read config file {}: {error}",
                path.display()
            ))
        })?;
        let metadata = file.metadata().map_err(|error| {
            Error::ConfigLoad(format!(
                "Failed to inspect config file {}: {error}",
                path.display()
            ))
        })?;
        if !metadata.is_file() {
            return Err(Error::ConfigLoad(format!(
                "Config path {} is not a regular file",
                path.display()
            )));
        }
        if metadata.len() > MAX_CONFIG_BYTES {
            return Err(Error::ConfigLoad(format!(
                "Config file {} exceeds the {} byte limit",
                path.display(),
                MAX_CONFIG_BYTES
            )));
        }

        let initial_cap = usize::try_from(metadata.len().min(MAX_CONFIG_BYTES)).unwrap_or(0);
        let mut raw = Vec::with_capacity(initial_cap);
        file.take(MAX_CONFIG_BYTES.saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|error| {
                Error::ConfigLoad(format!(
                    "Failed to read config file {}: {error}",
                    path.display()
                ))
            })?;
        if u64::try_from(raw.len()).unwrap_or(u64::MAX) > MAX_CONFIG_BYTES {
            return Err(Error::ConfigLoad(format!(
                "Config file {} exceeds the {} byte limit",
                path.display(),
                MAX_CONFIG_BYTES
            )));
        }
        let content = String::from_utf8(raw).map_err(|error| {
            Error::ConfigLoad(format!(
                "Config file {} is not valid UTF-8: {error}",
                path.display()
            ))
        })?;

        let mut config: Self = toml::from_str(&content)
            .map_err(|e| Error::ConfigLoad(format!("Failed to parse config: {e}")))?;
        config.normalize();
        config.resolve_font_pack_paths(path.parent().unwrap_or_else(|| Path::new("")));
        Ok(config)
    }

    pub fn load() -> Result<Self> {
        Self::load_with_config_dir(crate::util::config_dir())
    }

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

    pub fn normalize(&mut self) {
        self.translator.normalize();
        self.cache.normalize();
    }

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

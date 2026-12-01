use std::ops::Range;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use futures::stream::{self, StreamExt};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{Instrument, debug, error, info_span, warn};

use super::traits::{
    BatchTranslationItem, TranslateBatchFuture, TranslateFuture, Translator, TranslatorInfo,
};
use crate::config::{
    ApiKey, Lang, MAX_RETRY_COUNT, MAX_RETRY_DELAY_MS, SourceLang, TranslatorCacheIdentity,
};
use crate::error::{Error, Result};

pub const DEFAULT_RETRY_COUNT: u32 = 3;
pub const DEFAULT_RETRY_DELAY_MS: u64 = 1000;
pub const MAX_BATCH_BLOCKS: usize = 16;
pub const MAX_BATCH_INPUT_CHARS: usize = 8_000;

const MAX_BATCH_FALLBACK_CONCURRENCY: usize = 4;
const MAX_RESPONSE_FORMAT_DOWNGRADES: usize = 2;
const MAX_SUCCESS_BODY_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_RETRY_AFTER_SECONDS: u64 = 300;
const DEFAULT_RATE_LIMIT_DELAY_SECONDS: u64 = 5;
const MAX_URL_BYTES: usize = 2_048;
const RESPONSE_FORMAT_REJECTION_PATTERNS: [&str; 9] = [
    "response_format",
    "json_schema",
    "json_object",
    "schema",
    "grammar",
    "unknown field",
    "extra_forbidden",
    "unsupported",
    "not supported",
];

pub fn partition_batch_ranges<T>(items: &[T], char_len: impl Fn(&T) -> usize) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = 0;
    let mut current_chars = 0usize;

    for (idx, item) in items.iter().enumerate() {
        let len = char_len(item);
        let current_count = idx - start;
        if current_count > 0
            && (current_count >= MAX_BATCH_BLOCKS
                || current_chars.saturating_add(len) > MAX_BATCH_INPUT_CHARS)
        {
            ranges.push(start..idx);
            start = idx;
            current_chars = 0;
        }
        current_chars = current_chars.saturating_add(len);
    }

    if start < items.len() {
        ranges.push(start..items.len());
    }
    ranges
}

pub fn validate_http_url(raw: &str, field: &str) -> Result<reqwest::Url> {
    let trimmed = raw.trim();
    if trimmed.len() > MAX_URL_BYTES {
        return Err(Error::ConfigInvalid {
            field: field.to_string(),
            reason: format!("URL exceeds {MAX_URL_BYTES} bytes"),
        });
    }
    // Reject empty authority up front: `url::Url` backtracks `http:///v1`
    // into host `v1` and `http://?x` into a path-only URL.
    let Some((_, authority)) = trimmed.split_once("://") else {
        return Err(Error::ConfigInvalid {
            field: field.to_string(),
            reason: format!("invalid URL: {trimmed}"),
        });
    };
    if authority.is_empty() || authority.starts_with(['/', '?', '#', '\\']) {
        return Err(Error::ConfigInvalid {
            field: field.to_string(),
            reason: "URL has no host".to_string(),
        });
    }
    let base_url = reqwest::Url::parse(trimmed).map_err(|_| Error::ConfigInvalid {
        field: field.to_string(),
        reason: format!("invalid URL: {trimmed}"),
    })?;
    match base_url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(Error::ConfigInvalid {
                field: field.to_string(),
                reason: format!("unsupported URL scheme '{other}' (expected http or https)"),
            });
        }
    }
    if base_url.host_str().is_none_or(str::is_empty) {
        return Err(Error::ConfigInvalid {
            field: field.to_string(),
            reason: "URL has no host".to_string(),
        });
    }
    Ok(base_url)
}

#[derive(Clone, Debug)]
pub struct PooledHttpClient(Client);

impl PooledHttpClient {
    pub fn new() -> Result<Self> {
        OpenAiTranslator::build_http_client().map(Self)
    }

    #[must_use]
    pub const fn from_client(client: Client) -> Self {
        Self(client)
    }

    #[must_use]
    pub const fn client(&self) -> &Client {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedApiBase {
    raw: String,
    chat_completions: reqwest::Url,
    normalized_endpoint: String,
}

impl ValidatedApiBase {
    pub fn parse(api_base: &str) -> Result<Self> {
        let base_url = validate_http_url(api_base, "api_base")?;

        let mut join_base = base_url.clone();
        if !join_base.path().ends_with('/') {
            let path = format!("{}/", join_base.path());
            join_base.set_path(&path);
        }
        let chat_completions =
            join_base
                .join("chat/completions")
                .map_err(|_| Error::ConfigInvalid {
                    field: "api_base".to_string(),
                    reason: "cannot resolve chat completions endpoint".to_string(),
                })?;

        let mut normalized = base_url.clone();
        let path = normalized.path().trim_end_matches('/').to_string();
        normalized.set_path(if path.is_empty() { "/" } else { &path });
        let _ = normalized.set_username("");
        let _ = normalized.set_password(None);
        normalized.set_query(None);
        normalized.set_fragment(None);
        let normalized_endpoint = normalized.as_str().trim_end_matches('/').to_string();

        Ok(Self {
            raw: base_url.to_string(),
            chat_completions,
            normalized_endpoint,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub const fn chat_completions_url(&self) -> &reqwest::Url {
        &self.chat_completions
    }

    pub fn normalized_endpoint(&self) -> &str {
        &self.normalized_endpoint
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum BatchResponseFormat {
    JsonSchema = 0,
    JsonObject = 1,
    PlainPrompt = 2,
}

impl BatchResponseFormat {
    const fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::JsonSchema,
            1 => Self::JsonObject,
            _ => Self::PlainPrompt,
        }
    }

    const fn as_u8(self) -> u8 {
        self as u8
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::JsonSchema => "json_schema",
            Self::JsonObject => "json_object",
            Self::PlainPrompt => "plain",
        }
    }

    const fn downgrade(self) -> Option<Self> {
        match self {
            Self::JsonSchema => Some(Self::JsonObject),
            Self::JsonObject => Some(Self::PlainPrompt),
            Self::PlainPrompt => None,
        }
    }

    const fn payload(self) -> Option<ResponseFormatPayload> {
        match self {
            Self::JsonSchema => Some(ResponseFormatPayload::batch_json_schema()),
            Self::JsonObject => Some(ResponseFormatPayload::JsonObject),
            Self::PlainPrompt => None,
        }
    }
}

struct AtomicBatchResponseFormat(AtomicU8);

impl AtomicBatchResponseFormat {
    const fn new(initial: BatchResponseFormat) -> Self {
        Self(AtomicU8::new(initial.as_u8()))
    }

    fn load(&self) -> BatchResponseFormat {
        BatchResponseFormat::from_u8(self.0.load(Ordering::Acquire))
    }

    fn downgrade_from(&self, failed_mode: BatchResponseFormat) -> Option<BatchResponseFormat> {
        let target = failed_mode.downgrade()?;
        // Monotonic fetch_max prevents concurrent late 400s from reverting a stricter downgrade.
        let prev = self.0.fetch_max(target.as_u8(), Ordering::AcqRel);
        Some(BatchResponseFormat::from_u8(prev.max(target.as_u8())))
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(tag = "type")]
enum ResponseFormatPayload {
    #[serde(rename = "json_schema")]
    JsonSchema { json_schema: JsonSchemaSpec },
    #[serde(rename = "json_object")]
    JsonObject,
}

impl ResponseFormatPayload {
    const fn batch_json_schema() -> Self {
        Self::JsonSchema {
            json_schema: JsonSchemaSpec {
                name: "pdf_translation_batch",
                strict: true,
                schema: BatchOutputSchema {
                    schema_type: "object",
                    properties: BatchOutputProperties {
                        translations: TranslationsArraySchema {
                            schema_type: "array",
                            items: TranslationEntrySchema {
                                schema_type: "object",
                                properties: TranslationEntryProperties {
                                    id: PrimitiveSchema {
                                        schema_type: "integer",
                                    },
                                    text: PrimitiveSchema {
                                        schema_type: "string",
                                    },
                                },
                                required: ["id", "text"],
                                additional_properties: false,
                            },
                        },
                    },
                    required: ["translations"],
                    additional_properties: false,
                },
            },
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
struct JsonSchemaSpec {
    name: &'static str,
    strict: bool,
    schema: BatchOutputSchema,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchOutputSchema {
    #[serde(rename = "type")]
    schema_type: &'static str,
    properties: BatchOutputProperties,
    required: [&'static str; 1],
    additional_properties: bool,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct BatchOutputProperties {
    translations: TranslationsArraySchema,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct TranslationsArraySchema {
    #[serde(rename = "type")]
    schema_type: &'static str,
    items: TranslationEntrySchema,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct TranslationEntrySchema {
    #[serde(rename = "type")]
    schema_type: &'static str,
    properties: TranslationEntryProperties,
    required: [&'static str; 2],
    additional_properties: bool,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct TranslationEntryProperties {
    id: PrimitiveSchema,
    text: PrimitiveSchema,
}

#[derive(Debug, Clone, Copy, Serialize)]
struct PrimitiveSchema {
    #[serde(rename = "type")]
    schema_type: &'static str,
}

pub struct OpenAiTranslator {
    client: Client,
    api_base: ValidatedApiBase,
    api_key: Option<ApiKey>,
    model: String,
    retry_count: u32,
    retry_delay_ms: u64,
    batch_response_format: AtomicBatchResponseFormat,
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormatPayload>,
}

#[derive(Debug, Serialize)]
struct Message {
    role: String,
    content: String,
}

#[derive(Debug, Deserialize)]
struct ChatResponse {
    choices: Vec<Choice>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ResponseMessage,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponseMessage {
    content: String,
}

#[derive(Debug, Serialize)]
struct BatchPromptPayload<'a> {
    items: Vec<BatchPromptItem<'a>>,
}

#[derive(Debug, Serialize)]
struct BatchPromptItem<'a> {
    id: usize,
    text: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct BatchTranslationResponse {
    translations: Vec<BatchTranslationEntry>,
}

#[derive(Debug, Deserialize)]
struct BatchTranslationEntry {
    id: usize,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchParseFailure {
    Truncated,
    MalformedJson,
    CountMismatch,
    OutOfRangeId,
    DuplicateId,
    MissingId,
    EmptyTranslation,
}

impl BatchParseFailure {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Truncated => "truncated",
            Self::MalformedJson => "malformed_json",
            Self::CountMismatch => "count_mismatch",
            Self::OutOfRangeId => "out_of_range_id",
            Self::DuplicateId => "duplicate_id",
            Self::MissingId => "missing_id",
            Self::EmptyTranslation => "empty_translation",
        }
    }
}

enum BatchCompletion {
    Content(String),
    Truncated,
}

enum ChatAttemptResult<T> {
    Ok(T),
    Err(Error),
    ResponseFormatRejected { status: u16, body: String },
}

struct RetryOutcome<T> {
    result: ChatAttemptResult<T>,
    attempts: u32,
    last_http_status: Option<u16>,
}

fn strip_matching_quotes(s: &str) -> &str {
    let s = s.trim();
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return s;
    };
    let Some(last) = chars.next_back() else {
        return s;
    };
    if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
        s[first.len_utf8()..s.len() - last.len_utf8()].trim()
    } else {
        s
    }
}

fn strip_code_fence(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(after_open) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let Some((header, rest)) = after_open.split_once('\n') else {
        return trimmed;
    };
    let lang = header.trim();
    if !lang.is_empty() && !lang.eq_ignore_ascii_case("json") {
        return trimmed;
    }
    rest.trim_end()
        .strip_suffix("```")
        .map_or(trimmed, str::trim)
}

fn parse_batch_response(
    raw: &str,
    expected_count: usize,
) -> std::result::Result<Vec<String>, BatchParseFailure> {
    let cleaned = strip_code_fence(raw);
    let parsed: BatchTranslationResponse =
        serde_json::from_str(cleaned).map_err(|_| BatchParseFailure::MalformedJson)?;

    if parsed.translations.len() != expected_count {
        return Err(BatchParseFailure::CountMismatch);
    }

    let mut slots: Vec<Option<String>> = vec![None; expected_count];
    for entry in parsed.translations {
        let Some(slot) = slots.get_mut(entry.id) else {
            return Err(BatchParseFailure::OutOfRangeId);
        };
        if slot.is_some() {
            return Err(BatchParseFailure::DuplicateId);
        }
        let trimmed = entry.text.trim();
        if trimmed.is_empty() {
            return Err(BatchParseFailure::EmptyTranslation);
        }
        *slot = Some(trimmed.to_owned());
    }

    let mut ordered = Vec::with_capacity(expected_count);
    for slot in slots {
        let Some(text) = slot else {
            return Err(BatchParseFailure::MissingId);
        };
        ordered.push(text);
    }
    Ok(ordered)
}

fn reassemble_active_items(
    items: &[BatchTranslationItem<'_>],
    active_indices: &[usize],
    translated_active: Vec<String>,
) -> Result<Vec<String>> {
    if active_indices.len() != translated_active.len() {
        return Err(Error::TranslationInvalidResponse(
            "batch translation count did not match active inputs".to_string(),
        ));
    }
    let mut out: Vec<String> = items.iter().map(|item| item.text.to_string()).collect();
    for (&idx, text) in active_indices.iter().zip(translated_active) {
        let slot = out.get_mut(idx).ok_or_else(|| {
            Error::TranslationInvalidResponse("batch translation index out of bounds".to_string())
        })?;
        *slot = text;
    }
    Ok(out)
}

async fn read_error_body(mut response: reqwest::Response) -> String {
    let mut body = Vec::new();
    while body.len() < MAX_ERROR_BODY_BYTES {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let remaining = MAX_ERROR_BODY_BYTES - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
            }
            Ok(None) | Err(_) => break,
        }
    }
    String::from_utf8_lossy(&body).trim().to_string()
}

fn is_permanent_status(status: reqwest::StatusCode) -> bool {
    let code = status.as_u16();
    status.is_redirection() || (status.is_client_error() && code != 408 && code != 429)
}

fn is_missing_api_key(status: reqwest::StatusCode, body: &str) -> bool {
    if status.as_u16() == 401 {
        return true;
    }
    status.as_u16() == 403 && body.to_ascii_lowercase().contains("api key")
}

fn is_response_format_rejection(status: reqwest::StatusCode, body: &str) -> bool {
    if !matches!(status.as_u16(), 400 | 422) {
        return false;
    }
    let lowered = body.to_ascii_lowercase();
    RESPONSE_FORMAT_REJECTION_PATTERNS
        .iter()
        .any(|pattern| lowered.contains(pattern))
}

fn parse_first_choice(body: &[u8]) -> Result<Choice> {
    let response: ChatResponse = serde_json::from_slice(body).map_err(|_| {
        Error::TranslationInvalidResponse("translation API returned malformed JSON".to_string())
    })?;
    response.choices.into_iter().next().ok_or_else(|| {
        Error::TranslationInvalidResponse(
            "translation API response contained no choices".to_string(),
        )
    })
}

fn parse_single_completion(body: &[u8]) -> Result<String> {
    let choice = parse_first_choice(body)?;
    match choice.finish_reason.as_deref() {
        Some("stop") => {}
        Some("length") => {
            return Err(Error::TranslationInvalidResponse(
                "translation API response was truncated".to_string(),
            ));
        }
        Some("content_filter") => {
            return Err(Error::TranslationInvalidResponse(
                "translation API response was content-filtered".to_string(),
            ));
        }
        _ => {
            return Err(Error::TranslationInvalidResponse(
                "translation API response was incomplete".to_string(),
            ));
        }
    }

    let translated = strip_matching_quotes(&choice.message.content);
    if translated.is_empty() {
        return Err(Error::TranslationInvalidResponse(
            "translation API response was blank".to_string(),
        ));
    }
    Ok(translated.to_string())
}

fn parse_batch_completion(body: &[u8]) -> Result<BatchCompletion> {
    let choice = parse_first_choice(body)?;
    match choice.finish_reason.as_deref() {
        Some("stop") => Ok(BatchCompletion::Content(choice.message.content)),
        Some("length") => Ok(BatchCompletion::Truncated),
        Some("content_filter") => Err(Error::TranslationInvalidResponse(
            "translation API response was content-filtered".to_string(),
        )),
        _ => Err(Error::TranslationInvalidResponse(
            "translation API response was incomplete".to_string(),
        )),
    }
}

impl OpenAiTranslator {
    // Disable redirects so bearer tokens are never forwarded to another host.
    pub fn build_http_client() -> Result<Client> {
        Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                Error::TranslationRequest(format!("failed to create HTTP client: {error}"))
            })
    }

    pub fn try_new(
        api_base: &str,
        api_key: Option<String>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Result<Self> {
        let base = ValidatedApiBase::parse(api_base)?;
        let validated_key = ApiKey::try_from_owned(api_key)?;
        let client = Self::build_http_client()?;
        Ok(Self::from_validated(
            client,
            base,
            validated_key,
            model,
            retry_count,
            retry_delay_ms,
        ))
    }

    pub fn with_client(
        client: Client,
        api_base: ValidatedApiBase,
        api_key: Option<String>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Self {
        Self::from_validated(
            client,
            api_base,
            ApiKey::from_optional_sanitized(api_key),
            model,
            retry_count,
            retry_delay_ms,
        )
    }

    pub fn try_with_client(
        client: Client,
        api_base: &str,
        api_key: Option<String>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Result<Self> {
        let base = ValidatedApiBase::parse(api_base)?;
        let validated_key = ApiKey::try_from_owned(api_key)?;
        Ok(Self::from_validated(
            client,
            base,
            validated_key,
            model,
            retry_count,
            retry_delay_ms,
        ))
    }

    pub fn try_with_pooled_client(
        client: &PooledHttpClient,
        api_base: &str,
        api_key: Option<String>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Result<Self> {
        Self::try_with_client(
            client.client().clone(),
            api_base,
            api_key,
            model,
            retry_count,
            retry_delay_ms,
        )
    }

    fn from_validated(
        client: Client,
        api_base: ValidatedApiBase,
        api_key: Option<ApiKey>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Self {
        Self {
            client,
            api_base,
            api_key,
            model,
            retry_count: retry_count.min(MAX_RETRY_COUNT),
            retry_delay_ms: retry_delay_ms.min(MAX_RETRY_DELAY_MS),
            batch_response_format: AtomicBatchResponseFormat::new(BatchResponseFormat::JsonSchema),
        }
    }

    pub fn with_defaults(api_base: &str, api_key: Option<String>, model: String) -> Result<Self> {
        Self::try_new(
            api_base,
            api_key,
            model,
            DEFAULT_RETRY_COUNT,
            DEFAULT_RETRY_DELAY_MS,
        )
    }

    pub const fn api_base(&self) -> &ValidatedApiBase {
        &self.api_base
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub const fn retry_count(&self) -> u32 {
        self.retry_count
    }

    pub const fn retry_delay_ms(&self) -> u64 {
        self.retry_delay_ms
    }

    async fn read_body_limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
        let limit_u64 = u64::try_from(limit).map_err(|_| {
            Error::TranslationInvalidResponse("response size limit is invalid".to_string())
        })?;
        if response
            .content_length()
            .is_some_and(|length| length > limit_u64)
        {
            return Err(Error::TranslationInvalidResponse(
                "translation API response exceeded the size limit".to_string(),
            ));
        }

        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| {
            Error::TranslationRequest("failed to read translation API response".to_string())
        })? {
            let new_len = body.len().checked_add(chunk.len()).ok_or_else(|| {
                Error::TranslationInvalidResponse(
                    "translation API response exceeded the size limit".to_string(),
                )
            })?;
            if new_len > limit {
                return Err(Error::TranslationInvalidResponse(
                    "translation API response exceeded the size limit".to_string(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }

    fn http_error_detail(body: &str) -> String {
        if body.is_empty() {
            String::new()
        } else {
            format!(": {body}")
        }
    }

    pub fn create_prompt(text: &str, source: &Lang, target: &Lang) -> String {
        let source_hint = match SourceLang::from_lang(source) {
            SourceLang::Auto => String::new(),
            SourceLang::Explicit(lang) => format!(" from {}", language_name(&lang)),
        };
        let structure_hint = if text.contains('\n') {
            " Preserve every existing newline: output the same number of lines in the same positions."
        } else {
            ""
        };
        format!(
            "Translate the following text{} into {}. Output only the translation, no explanations.{}\n\nText: \"{}\"",
            source_hint,
            language_name(target),
            structure_hint,
            text
        )
    }

    fn create_batch_system_prompt(source: &Lang, target: &Lang, has_line_hints: bool) -> String {
        let source_hint = match SourceLang::from_lang(source) {
            SourceLang::Auto => String::new(),
            SourceLang::Explicit(lang) => format!(" from {}", language_name(&lang)),
        };
        let line_hint = if has_line_hints {
            " Preserve every newline; when an item specifies \"lines\": N, output exactly N newline-separated lines."
        } else {
            ""
        };
        format!(
            "You are a precise translator. Translate EVERY item's \"text\" field{} into {}. \
             Do not leave source text untranslated or copy input text verbatim when translation is required. \
             Preserve every input \"id\" exactly.{} \
             Output ONLY valid JSON of the form {{\"translations\":[{{\"id\":0,\"text\":\"...\"}}]}}.",
            source_hint,
            language_name(target),
            line_hint,
        )
    }

    pub fn create_batch_prompt(
        items: &[BatchTranslationItem<'_>],
        source: &Lang,
        target: &Lang,
    ) -> Result<String> {
        let source_hint = match SourceLang::from_lang(source) {
            SourceLang::Auto => String::new(),
            SourceLang::Explicit(lang) => format!(" from {}", language_name(&lang)),
        };
        let has_line_hints = items.iter().any(|item| {
            item.expected_line_count.is_some_and(|count| count > 0) || item.text.contains('\n')
        });
        let line_hint = if has_line_hints {
            " Preserve every existing newline; when an item includes \"lines\": N, output exactly N newline-separated lines."
        } else {
            ""
        };
        let payload = BatchPromptPayload {
            items: items
                .iter()
                .enumerate()
                .map(|(local_id, item)| BatchPromptItem {
                    id: local_id,
                    text: item.text,
                    lines: item.expected_line_count.filter(|&count| count > 0),
                })
                .collect(),
        };
        let serialized = serde_json::to_string(&payload).map_err(|err| {
            Error::TranslationRequest(format!("failed to serialize batch prompt: {err}"))
        })?;
        Ok(format!(
            "Translate EVERY item's \"text\"{} into {} (do not leave source text untranslated).{} \
             Preserve every \"id\" and return ONLY a JSON object of the form \
             {{\"translations\":[{{\"id\":0,\"text\":\"...\"}}]}} with no extra commentary.\n\nInput JSON:\n{}",
            source_hint,
            language_name(target),
            line_hint,
            serialized,
        ))
    }

    async fn request_chat_with_retry<T: Send>(
        &self,
        messages: &[Message],
        response_format: Option<ResponseFormatPayload>,
        parse: fn(&[u8]) -> Result<T>,
    ) -> RetryOutcome<T> {
        let url = self.api_base.chat_completions_url().clone();
        let request = ChatRequest {
            model: &self.model,
            messages,
            temperature: Some(0.3),
            max_tokens: None,
            response_format,
        };
        let total_attempts = self.retry_count.saturating_add(1);
        let mut last_error: Option<Error> = None;
        let mut last_http_status: Option<u16> = None;
        let mut attempts_made = 0_u32;

        for attempt in 0..total_attempts {
            attempts_made = attempt + 1;
            let attempt_span = info_span!(
                "llm_http_attempt",
                attempt = attempts_made,
                max_attempts = total_attempts,
                http_status = tracing::field::Empty,
                duration_ms = tracing::field::Empty,
                error = tracing::field::Empty,
                "otel.kind" = "client",
            );

            let outcome = async {
                let attempt_started = Instant::now();
                debug!(
                    "Translation request attempt {}/{} to {}",
                    attempts_made, total_attempts, url
                );

                let mut req = self.client.post(url.clone()).json(&request);
                if let Some(key) = &self.api_key {
                    req = req.header("Authorization", format!("Bearer {}", key.as_str()));
                }
                if let Some(traceparent) = crate::telemetry::current_traceparent() {
                    req = req.header("traceparent", traceparent);
                }

                let step_result = match req.send().await {
                    Ok(response) => {
                        let status = response.status();
                        let code = status.as_u16();
                        tracing::Span::current().record("http_status", u64::from(code));
                        if status.is_success() {
                            match Self::read_body_limited(response, MAX_SUCCESS_BODY_BYTES).await {
                                Ok(body) => match parse(&body) {
                                    Ok(parsed) => AttemptOutcome::Done(
                                        ChatAttemptResult::Ok(parsed),
                                        Some(code),
                                    ),
                                    Err(err) => {
                                        tracing::Span::current()
                                            .record("error", tracing::field::display(&err));
                                        AttemptOutcome::Retry(err, Some(code), None)
                                    }
                                },
                                Err(err) => {
                                    tracing::Span::current()
                                        .record("error", tracing::field::display(&err));
                                    AttemptOutcome::Retry(err, Some(code), None)
                                }
                            }
                        } else if is_permanent_status(status) {
                            let body = read_error_body(response).await;
                            let detail = Self::http_error_detail(&body);
                            if response_format.is_some()
                                && is_response_format_rejection(status, &body)
                            {
                                let summary = format!("upstream returned HTTP {status}{detail}");
                                tracing::Span::current().record("error", summary.as_str());
                                AttemptOutcome::Done(
                                    ChatAttemptResult::ResponseFormatRejected {
                                        status: code,
                                        body,
                                    },
                                    Some(code),
                                )
                            } else {
                                let err = if is_missing_api_key(status, &body) {
                                    error!(
                                        "Translation API rejected the request (missing or invalid API key){detail}"
                                    );
                                    Error::TranslationMissingApiKey
                                } else {
                                    error!(
                                        "Translation API returned permanent HTTP {status}{detail}"
                                    );
                                    Error::TranslationRequest(format!(
                                        "upstream returned HTTP {status}{detail}"
                                    ))
                                };
                                tracing::Span::current()
                                    .record("error", tracing::field::display(&err));
                                AttemptOutcome::Done(ChatAttemptResult::Err(err), Some(code))
                            }
                        } else if code == 429 {
                            let retry_after = response
                                .headers()
                                .get("retry-after")
                                .and_then(|value| value.to_str().ok())
                                .and_then(|value| value.parse::<u64>().ok())
                                .map(|seconds| seconds.min(MAX_RETRY_AFTER_SECONDS));
                            let body = read_error_body(response).await;
                            let detail = Self::http_error_detail(&body);
                            warn!("Translation API rate limited the request{detail}");
                            let err = Error::TranslationRateLimited { retry_after };
                            tracing::Span::current().record("error", tracing::field::display(&err));
                            let delay = Duration::from_secs(
                                retry_after
                                    .unwrap_or(DEFAULT_RATE_LIMIT_DELAY_SECONDS)
                                    .min(MAX_RETRY_AFTER_SECONDS),
                            );
                            AttemptOutcome::Retry(err, Some(code), Some(delay))
                        } else {
                            let body = read_error_body(response).await;
                            let detail = Self::http_error_detail(&body);
                            warn!("Translation API returned HTTP {status}{detail}");
                            let err = Error::TranslationRequest(format!(
                                "upstream returned HTTP {status}{detail}"
                            ));
                            tracing::Span::current().record("error", tracing::field::display(&err));
                            AttemptOutcome::Retry(err, Some(code), None)
                        }
                    }
                    Err(err) => {
                        warn!("Translation request failed: {err}");
                        let mapped = if err.is_timeout() {
                            Error::TranslationTimeout
                        } else {
                            Error::TranslationRequest(
                                "translation API request could not be completed".to_string(),
                            )
                        };
                        tracing::Span::current().record("error", tracing::field::display(&mapped));
                        AttemptOutcome::Retry(mapped, None, None)
                    }
                };

                tracing::Span::current()
                    .record("duration_ms", attempt_started.elapsed().as_secs_f64() * 1_000.0);
                step_result
            }
            .instrument(attempt_span)
            .await;

            match outcome {
                AttemptOutcome::Done(result, status) => {
                    if status.is_some() {
                        last_http_status = status;
                    }
                    return RetryOutcome {
                        result,
                        attempts: attempts_made,
                        last_http_status,
                    };
                }
                AttemptOutcome::Retry(err, status, override_delay) => {
                    if status.is_some() {
                        last_http_status = status;
                    }
                    last_error = Some(err);
                    if attempt + 1 < total_attempts {
                        let delay = override_delay
                            .unwrap_or_else(|| Duration::from_millis(self.retry_delay_ms));
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }

        error!("Translation failed after {total_attempts} attempts");
        let final_error = last_error.unwrap_or_else(|| {
            Error::TranslationRequest("translation API request failed".to_string())
        });
        let result = if self.retry_count > 0 {
            ChatAttemptResult::Err(Error::TranslationMaxRetriesExceeded {
                attempts: total_attempts,
                last_error: final_error.to_string(),
            })
        } else {
            ChatAttemptResult::Err(final_error)
        };
        RetryOutcome {
            result,
            attempts: attempts_made,
            last_http_status,
        }
    }

    async fn translate_items_individually(
        &self,
        items: &[BatchTranslationItem<'_>],
        source: &Lang,
        target: &Lang,
    ) -> Result<Vec<String>> {
        let mut results: Vec<(usize, String)> = Vec::with_capacity(items.len());
        let mut stream = stream::iter(0..items.len())
            .map(|slot| async move {
                let Some(item) = items.get(slot) else {
                    return Err(Error::TranslationInvalidResponse(
                        "batch item index out of bounds".to_string(),
                    ));
                };
                let translated = self.translate(item.text, source, target).await?;
                Ok::<_, Error>((slot, translated))
            })
            .buffer_unordered(MAX_BATCH_FALLBACK_CONCURRENCY);
        while let Some(entry) = stream.next().await {
            results.push(entry?);
        }
        results.sort_unstable_by_key(|(slot, _)| *slot);
        Ok(results.into_iter().map(|(_, text)| text).collect())
    }

    async fn translate_batch_chunk(
        &self,
        items: &[BatchTranslationItem<'_>],
        source: &Lang,
        target: &Lang,
    ) -> Result<Vec<String>> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        if let [single] = items {
            let translated = self.translate(single.text, source, target).await?;
            return Ok(vec![translated]);
        }

        let input_bytes: usize = items.iter().map(|item| item.text.len()).sum();
        let span = info_span!(
            "llm_translate_batch",
            model = %self.model,
            source = %source,
            target = %target,
            batch_size = items.len(),
            input_bytes,
            response_format = tracing::field::Empty,
            output_bytes = tracing::field::Empty,
            attempts = tracing::field::Empty,
            http_status = tracing::field::Empty,
            fallback_to_single = false,
            fallback_reason = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
            error = tracing::field::Empty,
        );

        async {
            let started = Instant::now();
            let source_lang = SourceLang::from_lang(source);
            if let SourceLang::Explicit(explicit) = &source_lang
                && explicit.as_str() == target.as_str()
            {
                let current = tracing::Span::current();
                current.record("output_bytes", input_bytes);
                current.record("attempts", 0u64);
                current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                return Ok(items.iter().map(|item| item.text.to_string()).collect());
            }

            let active_indices: Vec<usize> = items
                .iter()
                .enumerate()
                .filter_map(|(idx, item)| (!item.text.trim().is_empty()).then_some(idx))
                .collect();

            if active_indices.is_empty() {
                let current = tracing::Span::current();
                current.record("output_bytes", input_bytes);
                current.record("attempts", 0u64);
                current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                return Ok(items.iter().map(|item| item.text.to_string()).collect());
            }

            if let [only_idx] = active_indices.as_slice() {
                let Some(item) = items.get(*only_idx) else {
                    return Err(Error::TranslationInvalidResponse(
                        "batch translation index out of bounds".to_string(),
                    ));
                };
                match self.translate(item.text, source, target).await {
                    Ok(translated) => {
                        let out = reassemble_active_items(items, &active_indices, vec![translated])?;
                        let output_bytes: usize = out.iter().map(String::len).sum();
                        let current = tracing::Span::current();
                        current.record("output_bytes", output_bytes);
                        current.record("attempts", 1u64);
                        current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                        return Ok(out);
                    }
                    Err(err) => {
                        let current = tracing::Span::current();
                        current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                        current.record("error", tracing::field::display(&err));
                        return Err(err);
                    }
                }
            }

            let active_items: Vec<BatchTranslationItem<'_>> = active_indices
                .iter()
                .enumerate()
                .filter_map(|(local_id, &idx)| {
                    items.get(idx).map(|item| {
                        BatchTranslationItem::new(local_id, item.text, item.expected_line_count)
                    })
                })
                .collect();

            let prompt = match Self::create_batch_prompt(&active_items, source, target) {
                Ok(prompt) => prompt,
                Err(err) => {
                    let current = tracing::Span::current();
                    current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    current.record("error", tracing::field::display(&err));
                    return Err(err);
                }
            };

            let has_line_hints = active_items.iter().any(|item| {
                item.expected_line_count.is_some_and(|count| count > 0) || item.text.contains('\n')
            });
            let messages = [
                Message {
                    role: "system".to_string(),
                    content: Self::create_batch_system_prompt(source, target, has_line_hints),
                },
                Message {
                    role: "user".to_string(),
                    content: prompt,
                },
            ];

            let current = tracing::Span::current();
            let mut active_format = self.batch_response_format.load();
            let mut total_attempts = 0_u32;
            let mut last_http_status: Option<u16> = None;
            let mut batch_result: Option<Result<BatchCompletion>> = None;

            for _ in 0..=MAX_RESPONSE_FORMAT_DOWNGRADES {
                current.record("response_format", active_format.as_str());
                let outcome = self
                    .request_chat_with_retry(
                        &messages,
                        active_format.payload(),
                        parse_batch_completion,
                    )
                    .await;
                total_attempts = total_attempts.saturating_add(outcome.attempts);
                if outcome.last_http_status.is_some() {
                    last_http_status = outcome.last_http_status;
                }

                match outcome.result {
                    ChatAttemptResult::Ok(completion) => {
                        batch_result = Some(Ok(completion));
                        break;
                    }
                    ChatAttemptResult::Err(err) => {
                        batch_result = Some(Err(err));
                        break;
                    }
                    ChatAttemptResult::ResponseFormatRejected { status, body } => {
                        let detail = Self::http_error_detail(&body);
                        if let Some(next_format) =
                            self.batch_response_format.downgrade_from(active_format)
                        {
                            warn!(
                                from = active_format.as_str(),
                                to = next_format.as_str(),
                                http_status = status,
                                "Translation API rejected batch response_format; downgrading and retrying{detail}"
                            );
                            active_format = next_format;
                        } else {
                            batch_result = Some(Err(Error::TranslationRequest(format!(
                                "upstream returned HTTP {status}{detail}"
                            ))));
                            break;
                        }
                    }
                }
            }

            let batch_result = batch_result.unwrap_or_else(|| {
                Err(Error::TranslationRequest(
                    "batch response_format downgrade limit exceeded".to_string(),
                ))
            });
            current.record("attempts", u64::from(total_attempts));
            if let Some(status) = last_http_status {
                current.record("http_status", u64::from(status));
            }

            let failure = match batch_result {
                Ok(BatchCompletion::Content(raw_content)) => {
                    match parse_batch_response(&raw_content, active_items.len()) {
                        Ok(translated_active) => {
                            let out =
                                reassemble_active_items(items, &active_indices, translated_active)?;
                            let output_bytes: usize = out.iter().map(String::len).sum();
                            current.record("output_bytes", output_bytes);
                            current
                                .record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                            return Ok(out);
                        }
                        Err(failure) => failure,
                    }
                }
                Ok(BatchCompletion::Truncated) => BatchParseFailure::Truncated,
                Err(err) => {
                    current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    current.record("error", tracing::field::display(&err));
                    return Err(err);
                }
            };

            let reason = failure.as_str();
            current.record("fallback_to_single", true);
            current.record("fallback_reason", reason);
            warn!(
                batch_size = active_items.len(),
                fallback_reason = reason,
                "Batch translation response failed validation; falling back to single-block requests"
            );

            match self
                .translate_items_individually(&active_items, source, target)
                .await
            {
                Ok(translated_active) => {
                    let out = reassemble_active_items(items, &active_indices, translated_active)?;
                    let output_bytes: usize = out.iter().map(String::len).sum();
                    current.record("output_bytes", output_bytes);
                    current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    Ok(out)
                }
                Err(err) => {
                    current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    current.record("error", tracing::field::display(&err));
                    Err(err)
                }
            }
        }
        .instrument(span)
        .await
    }
}

enum AttemptOutcome<T> {
    Done(ChatAttemptResult<T>, Option<u16>),
    Retry(Error, Option<u16>, Option<Duration>),
}

impl Translator for OpenAiTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo {
            name: "OpenAI Compatible",
        }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new(
            "openai-compatible",
            self.api_base.normalized_endpoint(),
            self.model.clone(),
        )
    }

    fn supports_batch(&self) -> bool {
        true
    }

    fn translate<'a>(
        &'a self,
        text: &'a str,
        source: &'a Lang,
        target: &'a Lang,
    ) -> TranslateFuture<'a> {
        Box::pin(async move {
            let span = info_span!(
                "llm_translate",
                model = %self.model,
                source = %source,
                target = %target,
                input_bytes = text.len(),
                output_bytes = tracing::field::Empty,
                attempts = tracing::field::Empty,
                http_status = tracing::field::Empty,
                duration_ms = tracing::field::Empty,
                error = tracing::field::Empty,
            );
            async {
                let started = Instant::now();
                if text.trim().is_empty() {
                    let current = tracing::Span::current();
                    current.record("output_bytes", text.len());
                    current.record("attempts", 0u64);
                    current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    return Ok(text.to_string());
                }
                let source_lang = SourceLang::from_lang(source);
                if let SourceLang::Explicit(explicit) = &source_lang
                    && explicit.as_str() == target.as_str()
                {
                    let current = tracing::Span::current();
                    current.record("output_bytes", text.len());
                    current.record("attempts", 0u64);
                    current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    return Ok(text.to_string());
                }

                let messages = [Message {
                    role: "user".to_string(),
                    content: Self::create_prompt(text, source, target),
                }];
                let outcome = self
                    .request_chat_with_retry(&messages, None, parse_single_completion)
                    .await;
                let current = tracing::Span::current();
                current.record("attempts", u64::from(outcome.attempts));
                if let Some(status) = outcome.last_http_status {
                    current.record("http_status", u64::from(status));
                }
                current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                match outcome.result {
                    ChatAttemptResult::Ok(translated) => {
                        current.record("output_bytes", translated.len());
                        Ok(translated)
                    }
                    ChatAttemptResult::Err(err) => {
                        current.record("error", tracing::field::display(&err));
                        Err(err)
                    }
                    ChatAttemptResult::ResponseFormatRejected { status, body } => {
                        let detail = Self::http_error_detail(&body);
                        let err = Error::TranslationRequest(format!(
                            "upstream returned HTTP {status}{detail}"
                        ));
                        current.record("error", tracing::field::display(&err));
                        Err(err)
                    }
                }
            }
            .instrument(span)
            .await
        })
    }

    fn translate_batch<'a>(
        &'a self,
        items: &'a [BatchTranslationItem<'a>],
        source: &'a Lang,
        target: &'a Lang,
    ) -> TranslateBatchFuture<'a> {
        Box::pin(async move {
            if items.is_empty() {
                return Ok(Vec::new());
            }
            if let [single] = items {
                let translated = self.translate(single.text, source, target).await?;
                return Ok(vec![translated]);
            }

            let ranges = partition_batch_ranges(items, |item| item.text.chars().count());
            if ranges.len() == 1 {
                return self.translate_batch_chunk(items, source, target).await;
            }

            let mut chunk_results: Vec<(usize, Vec<String>)> = Vec::with_capacity(ranges.len());
            let mut stream = stream::iter(ranges.into_iter().enumerate())
                .map(|(chunk_idx, range)| async move {
                    let translated = self
                        .translate_batch_chunk(&items[range], source, target)
                        .await?;
                    Ok::<_, Error>((chunk_idx, translated))
                })
                .buffer_unordered(MAX_BATCH_FALLBACK_CONCURRENCY);
            while let Some(entry) = stream.next().await {
                chunk_results.push(entry?);
            }
            chunk_results.sort_unstable_by_key(|(chunk_idx, _)| *chunk_idx);

            let mut ordered = Vec::with_capacity(items.len());
            for (_, chunk_texts) in chunk_results {
                ordered.extend(chunk_texts);
            }
            Ok(ordered)
        })
    }
}

fn language_name(lang: &Lang) -> &str {
    match lang.as_str() {
        "en" => "English",
        "zh-CN" => "Simplified Chinese",
        "zh-TW" => "Traditional Chinese",
        "ja" => "Japanese",
        "ko" => "Korean",
        "es" => "Spanish",
        "fr" => "French",
        "de" => "German",
        "it" => "Italian",
        "pt" => "Portuguese",
        "el" => "Greek",
        "ru" => "Russian",
        "uk" => "Ukrainian",
        "bg" => "Bulgarian",
        "ar" => "Arabic",
        "he" => "Hebrew",
        "fa" => "Persian",
        "ur" => "Urdu",
        "hi" => "Hindi",
        "th" => "Thai",
        "vi" => "Vietnamese",
        _ => lang.as_str(),
    }
}

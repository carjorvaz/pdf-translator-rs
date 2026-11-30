use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{Instrument, debug, error, info_span, warn};

use super::traits::{TranslateFuture, Translator, TranslatorInfo};
use crate::config::{
    ApiKey, Lang, MAX_RETRY_COUNT, MAX_RETRY_DELAY_MS, SourceLang, TranslatorCacheIdentity,
};
use crate::error::{Error, Result};

pub const DEFAULT_RETRY_COUNT: u32 = 3;
pub const DEFAULT_RETRY_DELAY_MS: u64 = 1000;

const MAX_SUCCESS_BODY_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_RETRY_AFTER_SECONDS: u64 = 300;
const DEFAULT_RATE_LIMIT_DELAY_SECONDS: u64 = 5;
const MAX_URL_BYTES: usize = 2_048;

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

pub struct OpenAiTranslator {
    client: Client,
    api_base: ValidatedApiBase,
    api_key: Option<ApiKey>,
    model: String,
    retry_count: u32,
    retry_delay_ms: u64,
}

#[derive(Debug, Serialize)]
struct ChatRequest {
    model: String,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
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

struct RetryOutcome {
    result: Result<String>,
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

fn parse_completion(body: &[u8]) -> Result<String> {
    let response: ChatResponse = serde_json::from_slice(body).map_err(|_| {
        Error::TranslationInvalidResponse("translation API returned malformed JSON".to_string())
    })?;
    let choice = response.choices.first().ok_or_else(|| {
        Error::TranslationInvalidResponse(
            "translation API response contained no choices".to_string(),
        )
    })?;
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

    async fn request_with_retry(&self, text: &str, source: &Lang, target: &Lang) -> RetryOutcome {
        let url = self.api_base.chat_completions_url().clone();
        let prompt = Self::create_prompt(text, source, target);
        let request = ChatRequest {
            model: self.model.clone(),
            messages: vec![Message {
                role: "user".to_string(),
                content: prompt,
            }],
            temperature: Some(0.3),
            max_tokens: None,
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
                                Ok(body) => match parse_completion(&body) {
                                    Ok(translated) => AttemptOutcome::Done(Ok(translated), Some(code)),
                                    Err(err) => {
                                        tracing::Span::current().record("error", tracing::field::display(&err));
                                        AttemptOutcome::Retry(err, Some(code), None)
                                    }
                                },
                                Err(err) => {
                                    tracing::Span::current().record("error", tracing::field::display(&err));
                                    AttemptOutcome::Retry(err, Some(code), None)
                                }
                            }
                        } else if is_permanent_status(status) {
                            let body = read_error_body(response).await;
                            let detail = Self::http_error_detail(&body);
                            let err = if is_missing_api_key(status, &body) {
                                error!(
                                    "Translation API rejected the request (missing or invalid API key){detail}"
                                );
                                Error::TranslationMissingApiKey
                            } else {
                                error!("Translation API returned permanent HTTP {status}{detail}");
                                Error::TranslationRequest(format!(
                                    "upstream returned HTTP {status}{detail}"
                                ))
                            };
                            tracing::Span::current().record("error", tracing::field::display(&err));
                            AttemptOutcome::Done(Err(err), Some(code))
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
            Err(Error::TranslationMaxRetriesExceeded {
                attempts: total_attempts,
                last_error: final_error.to_string(),
            })
        } else {
            Err(final_error)
        };
        RetryOutcome {
            result,
            attempts: attempts_made,
            last_http_status,
        }
    }
}

enum AttemptOutcome {
    Done(Result<String>, Option<u16>),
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

                let outcome = self.request_with_retry(text, source, target).await;
                let current = tracing::Span::current();
                current.record("attempts", u64::from(outcome.attempts));
                if let Some(status) = outcome.last_http_status {
                    current.record("http_status", u64::from(status));
                }
                current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                match outcome.result {
                    Ok(translated) => {
                        current.record("output_bytes", translated.len());
                        Ok(translated)
                    }
                    Err(err) => {
                        current.record("error", tracing::field::display(&err));
                        Err(err)
                    }
                }
            }
            .instrument(span)
            .await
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

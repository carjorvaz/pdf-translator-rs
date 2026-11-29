use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tracing::{Instrument, debug, error, info_span, warn};

use super::traits::{Translator, TranslatorInfo};
use crate::config::{Lang, MAX_RETRY_COUNT, MAX_RETRY_DELAY_MS, TranslatorCacheIdentity};
use crate::error::{Error, Result};

pub const DEFAULT_RETRY_COUNT: u32 = 3;
pub const DEFAULT_RETRY_DELAY_MS: u64 = 1000;

const MAX_SUCCESS_BODY_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_RETRY_AFTER_SECONDS: u64 = 300;
const DEFAULT_RATE_LIMIT_DELAY_SECONDS: u64 = 5;

/// Validated `http`/`https` API base URL with precomputed chat-completions
/// endpoint and credential-stripped cache identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedApiBase {
    raw: String,
    chat_completions: reqwest::Url,
    normalized_endpoint: String,
}

impl ValidatedApiBase {
    pub fn parse(api_base: &str) -> Result<Self> {
        let trimmed = api_base.trim();
        // Reject empty authority up front: `url::Url` backtracks `http:///v1`
        // into host `v1` and `http://?x` into a path-only URL.
        let Some((_, authority)) = trimmed.split_once("://") else {
            return Err(Error::ConfigInvalid {
                field: "api_base".to_string(),
                reason: format!("invalid URL: {trimmed}"),
            });
        };
        if authority.is_empty() || authority.starts_with(['/', '?', '#', '\\']) {
            return Err(Error::ConfigInvalid {
                field: "api_base".to_string(),
                reason: "URL has no host".to_string(),
            });
        }
        let base_url = reqwest::Url::parse(trimmed).map_err(|_| Error::ConfigInvalid {
            field: "api_base".to_string(),
            reason: format!("invalid URL: {trimmed}"),
        })?;
        match base_url.scheme() {
            "http" | "https" => {}
            other => {
                return Err(Error::ConfigInvalid {
                    field: "api_base".to_string(),
                    reason: format!("unsupported URL scheme '{other}' (expected http or https)"),
                });
            }
        }
        if base_url.host_str().is_none_or(str::is_empty) {
            return Err(Error::ConfigInvalid {
                field: "api_base".to_string(),
                reason: "URL has no host".to_string(),
            });
        }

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

/// OpenAI-compatible HTTP translator supporting llama.cpp, Ollama, DeepSeek,
/// and OpenAI endpoints.
pub struct OpenAiTranslator {
    client: Client,
    api_base: ValidatedApiBase,
    api_key: Option<String>,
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
    status.is_client_error() && code != 408 && code != 429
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
    /// Build a default pooled HTTP client configured with a 60-second request
    /// timeout and redirects disabled so bearer tokens are never forwarded to
    /// an unexpected host.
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
        let client = Self::build_http_client()?;
        Ok(Self::with_client(
            client,
            base,
            api_key,
            model,
            retry_count,
            retry_delay_ms,
        ))
    }

    /// Construct a translator reusing a caller-owned pooled `reqwest::Client`.
    pub fn with_client(
        client: Client,
        api_base: ValidatedApiBase,
        api_key: Option<String>,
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

    /// Validate `api_base` and construct a translator reusing `client`.
    pub fn try_with_client(
        client: Client,
        api_base: &str,
        api_key: Option<String>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Result<Self> {
        let base = ValidatedApiBase::parse(api_base)?;
        Ok(Self::with_client(
            client,
            base,
            api_key,
            model,
            retry_count,
            retry_delay_ms,
        ))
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
        let source_hint = if source.as_str() == "auto" {
            String::new()
        } else {
            format!(" from {}", language_name(source))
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

    async fn request_with_retry(&self, text: &str, source: &Lang, target: &Lang) -> Result<String> {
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

        for attempt in 0..total_attempts {
            debug!(
                "Translation request attempt {}/{} to {}",
                attempt + 1,
                total_attempts,
                url
            );

            let mut req = self.client.post(url.clone()).json(&request);
            if let Some(key) = &self.api_key {
                req = req.header("Authorization", format!("Bearer {key}"));
            }

            match req.send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        match Self::read_body_limited(response, MAX_SUCCESS_BODY_BYTES).await {
                            Ok(body) => match parse_completion(&body) {
                                Ok(translated) => return Ok(translated),
                                Err(error) => last_error = Some(error),
                            },
                            Err(error) => last_error = Some(error),
                        }
                    } else if is_permanent_status(status) {
                        let body = read_error_body(response).await;
                        let detail = Self::http_error_detail(&body);
                        if is_missing_api_key(status, &body) {
                            error!(
                                "Translation API rejected the request (missing or invalid API key){detail}"
                            );
                            return Err(Error::TranslationMissingApiKey);
                        }
                        error!("Translation API returned permanent HTTP {status}{detail}");
                        return Err(Error::TranslationRequest(format!(
                            "upstream returned HTTP {status}{detail}"
                        )));
                    } else if status.as_u16() == 429 {
                        let retry_after = response
                            .headers()
                            .get("retry-after")
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.parse::<u64>().ok())
                            .map(|seconds| seconds.min(MAX_RETRY_AFTER_SECONDS));
                        let body = read_error_body(response).await;
                        let detail = Self::http_error_detail(&body);
                        warn!("Translation API rate limited the request{detail}");
                        last_error = Some(Error::TranslationRateLimited { retry_after });

                        if attempt + 1 < total_attempts {
                            let delay = retry_after
                                .unwrap_or(DEFAULT_RATE_LIMIT_DELAY_SECONDS)
                                .min(MAX_RETRY_AFTER_SECONDS);
                            tokio::time::sleep(Duration::from_secs(delay)).await;
                        }
                        continue;
                    } else {
                        let body = read_error_body(response).await;
                        let detail = Self::http_error_detail(&body);
                        warn!("Translation API returned HTTP {status}{detail}");
                        last_error = Some(Error::TranslationRequest(format!(
                            "upstream returned HTTP {status}{detail}"
                        )));
                    }
                }
                Err(error) => {
                    warn!("Translation request failed: {error}");
                    last_error = Some(if error.is_timeout() {
                        Error::TranslationTimeout
                    } else {
                        Error::TranslationRequest(
                            "translation API request could not be completed".to_string(),
                        )
                    });
                }
            }

            if attempt + 1 < total_attempts {
                tokio::time::sleep(Duration::from_millis(self.retry_delay_ms)).await;
            }
        }

        error!("Translation failed after {total_attempts} attempts");
        let final_error = last_error.unwrap_or_else(|| {
            Error::TranslationRequest("translation API request failed".to_string())
        });
        if self.retry_count > 0 {
            Err(Error::TranslationMaxRetriesExceeded {
                attempts: total_attempts,
                last_error: final_error.to_string(),
            })
        } else {
            Err(final_error)
        }
    }
}

#[async_trait]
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

    async fn translate(&self, text: &str, source: &Lang, target: &Lang) -> Result<String> {
        let span = info_span!(
            "llm_translate",
            model = %self.model,
            source = %source,
            target = %target,
            input_bytes = text.len(),
            output_bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        async {
            let started = Instant::now();
            if text.trim().is_empty() {
                return Ok(text.to_string());
            }
            if source.as_str() == target.as_str() && source.as_str() != "auto" {
                return Ok(text.to_string());
            }
            let translated = self.request_with_retry(text, source, target).await?;
            let current = tracing::Span::current();
            current.record("output_bytes", translated.len());
            current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
            Ok(translated)
        }
        .instrument(span)
        .await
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

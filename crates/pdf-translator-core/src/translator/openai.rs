use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tracing::{debug, error, warn};

use super::traits::{Translator, TranslatorInfo};
use crate::config::{Lang, TranslatorCacheIdentity};
use crate::error::{Error, Result};

/// Default number of retry attempts
pub const DEFAULT_RETRY_COUNT: u32 = 3;
/// Default delay between retries in milliseconds
pub const DEFAULT_RETRY_DELAY_MS: u64 = 1000;

const MAX_SUCCESS_BODY_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_RETRY_AFTER_SECONDS: u64 = 300;
const DEFAULT_RATE_LIMIT_DELAY_SECONDS: u64 = 5;

/// OpenAI-compatible API translator
/// Works with: llama.cpp server, Ollama, DeepSeek, OpenAI, etc.
pub struct OpenAiTranslator {
    client: Client,
    /// Base URL for the API (e.g., "http://localhost:8080/v1")
    pub api_base: String,
    /// Optional API key for authentication
    pub api_key: Option<String>,
    /// Model identifier
    pub model: String,
    /// Number of retry attempts
    pub retry_count: u32,
    /// Delay between retries in milliseconds
    pub retry_delay_ms: u64,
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

/// Validate an API base URL: it must parse, use `http` or `https`, and have
/// a host. Anything else (file://, ftp://, data:, missing host, ...) is
/// rejected before any HTTP client or request is built.
fn parse_api_base(api_base: &str) -> Result<reqwest::Url> {
    let trimmed = api_base.trim();
    // Reject an empty authority up front: url::Url backtracks "http:///v1"
    // into a host of "v1" (and "http://?x" into a path-only URL), so the
    // parsed host check below cannot see that no authority was given.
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
    let url = reqwest::Url::parse(trimmed).map_err(|_| Error::ConfigInvalid {
        field: "api_base".to_string(),
        reason: format!("invalid URL: {trimmed}"),
    })?;
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(Error::ConfigInvalid {
                field: "api_base".to_string(),
                reason: format!("unsupported URL scheme '{other}' (expected http or https)"),
            });
        }
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(Error::ConfigInvalid {
            field: "api_base".to_string(),
            reason: "URL has no host".to_string(),
        });
    }
    Ok(url)
}

/// Remove at most ONE pair of matching outer quotes (both `'` or both `"`)
/// from a translation. Interior quotes and unmatched quote characters are
/// left intact.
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

/// Read a bounded error body for diagnostics. Never fails: any read
/// problem or an oversized body yields an empty string.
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

/// HTTP status codes that will never succeed on retry: all 4xx except
/// 408 (Request Timeout) and 429 (Too Many Requests), which may be
/// transient.
fn is_permanent_status(status: reqwest::StatusCode) -> bool {
    let code = status.as_u16();
    status.is_client_error() && code != 408 && code != 429
}

/// Detect authentication failures: 401 always, 403 when the upstream
/// body mentions the API key.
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
    /// Create a new OpenAI translator with all options.
    ///
    /// # Panics
    /// Panics if the API base URL is invalid (unsupported scheme or missing
    /// host) or the HTTP client cannot be created (e.g., TLS backend
    /// unavailable on the system). Use [`Self::try_new`] for a non-panicking
    /// variant.
    #[allow(clippy::expect_used)]
    pub fn new(
        api_base: &str,
        api_key: Option<String>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Self {
        Self::try_new(api_base, api_key, model, retry_count, retry_delay_ms)
            .expect("Failed to create OpenAI translator (invalid api_base or HTTP client)")
    }

    /// Create a new OpenAI translator, validating the API base URL before
    /// building the HTTP client.
    ///
    /// # Errors
    /// Returns [`Error::ConfigInvalid`] when `api_base` is not an
    /// `http`/`https` URL with a host, and a translation error when the HTTP
    /// client cannot be built.
    pub fn try_new(
        api_base: &str,
        api_key: Option<String>,
        model: String,
        retry_count: u32,
        retry_delay_ms: u64,
    ) -> Result<Self> {
        // Validate the base URL before building the client so misconfigured
        // schemes (file://, ftp://, ...) or missing hosts fail fast.
        let base_url = parse_api_base(api_base)?;

        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            // Never follow redirects: an API base that redirects is
            // suspicious, and following one could silently send the API key
            // to an unexpected host.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| {
                Error::TranslationRequest(format!("failed to create HTTP client: {error}"))
            })?;

        Ok(Self {
            client,
            api_base: base_url.to_string(),
            api_key,
            model,
            retry_count,
            retry_delay_ms,
        })
    }

    /// Create a new OpenAI translator with default retry settings.
    ///
    /// # Panics
    /// Panics if the API base URL is invalid or the HTTP client cannot be
    /// created.
    pub fn with_defaults(api_base: &str, api_key: Option<String>, model: String) -> Self {
        Self::new(
            api_base,
            api_key,
            model,
            DEFAULT_RETRY_COUNT,
            DEFAULT_RETRY_DELAY_MS,
        )
    }

    fn normalized_endpoint(&self) -> String {
        let trimmed = self.api_base.trim();
        if let Ok(mut url) = reqwest::Url::parse(trimmed) {
            let path = url.path().trim_end_matches('/').to_string();
            url.set_path(if path.is_empty() { "/" } else { &path });
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
            return url.as_str().trim_end_matches('/').to_string();
        }

        trimmed.trim_end_matches('/').to_string()
    }

    /// Build the chat completions endpoint URL from the API base using proper
    /// path resolution (`Url::join`) instead of string concatenation. The
    /// base path is kept intact, so `http://host/v1` maps to
    /// `http://host/v1/chat/completions`.
    fn chat_completions_url(&self) -> Result<reqwest::Url> {
        let mut url = parse_api_base(&self.api_base)?;
        // Ensure the base path ends with '/' so that joining a relative
        // reference appends to it instead of replacing its last segment.
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        url.join("chat/completions")
            .map_err(|_| Error::ConfigInvalid {
                field: "api_base".to_string(),
                reason: "cannot resolve chat completions endpoint".to_string(),
            })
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

    /// Format an error-body snippet for inclusion in errors and logs.
    fn http_error_detail(body: &str) -> String {
        if body.is_empty() {
            String::new()
        } else {
            format!(": {body}")
        }
    }

    /// Create translation prompt
    fn create_prompt(text: &str, source: &Lang, target: &Lang) -> String {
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

    /// Make API request with retry logic
    async fn request_with_retry(&self, text: &str, source: &Lang, target: &Lang) -> Result<String> {
        let url = self.chat_completions_url()?;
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
        let attempts = self.retry_count.max(1);
        let mut last_error = None;

        for attempt in 0..attempts {
            debug!(
                "Translation request attempt {}/{} to {}",
                attempt + 1,
                attempts,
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
                        // 4xx (except 408/429) will never succeed on retry:
                        // fail immediately instead of sleeping through
                        // pointless attempts.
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

                        if attempt + 1 < attempts {
                            let delay = retry_after
                                .unwrap_or(DEFAULT_RATE_LIMIT_DELAY_SECONDS)
                                .min(MAX_RETRY_AFTER_SECONDS);
                            tokio::time::sleep(Duration::from_secs(delay)).await;
                        }
                        continue;
                    } else {
                        // Retryable: 408 or any 5xx (redirects with the
                        // none redirect policy also land here and fail after
                        // retries are exhausted).
                        let body = read_error_body(response).await;
                        let detail = Self::http_error_detail(&body);
                        warn!("Translation API returned HTTP {status}{detail}");
                        last_error = Some(Error::TranslationRequest(format!(
                            "upstream returned HTTP {status}{detail}"
                        )));
                    }
                }
                Err(error) => {
                    warn!("Translation request failed: {}", error);
                    last_error = Some(if error.is_timeout() {
                        Error::TranslationTimeout
                    } else {
                        Error::TranslationRequest(
                            "translation API request could not be completed".to_string(),
                        )
                    });
                }
            }

            if attempt + 1 < attempts {
                tokio::time::sleep(Duration::from_millis(self.retry_delay_ms)).await;
            }
        }

        error!("Translation failed after {} attempts", attempts);
        Err(last_error.unwrap_or(Error::TranslationMaxRetriesExceeded))
    }
}

#[async_trait]
impl Translator for OpenAiTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo {
            name: "OpenAI Compatible",
            requires_api_key: false, // Optional for local servers
            supports_auto_detect: true,
        }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new(
            "openai-compatible",
            self.normalized_endpoint(),
            self.model.clone(),
        )
    }

    async fn translate(&self, text: &str, source: &Lang, target: &Lang) -> Result<String> {
        // Skip empty text
        if text.trim().is_empty() {
            return Ok(text.to_string());
        }

        // Skip if source and target are the same
        if source.as_str() == target.as_str() && source.as_str() != "auto" {
            return Ok(text.to_string());
        }

        self.request_with_retry(text, source, target).await
    }

    fn is_available(&self) -> bool {
        // For local servers, we don't require an API key
        true
    }
}

/// Convert a language code to a human-readable prompt value when known.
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use reqwest::StatusCode;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    #[test]
    fn multiline_prompt_requests_exact_break_preservation_only_for_structured_input() {
        let multiline = OpenAiTranslator::create_prompt(
            "First verse\nSecond verse",
            &Lang::new("en"),
            &Lang::new("fr"),
        );
        assert!(multiline.contains("same number of lines in the same positions"));

        let prose =
            OpenAiTranslator::create_prompt("Ordinary prose", &Lang::new("en"), &Lang::new("fr"));
        assert!(!prose.contains("same number of lines"));
    }

    #[test]
    fn test_language_name() {
        assert_eq!(language_name(&Lang::new("en")), "English");
        assert_eq!(language_name(&Lang::new("zh-CN")), "Simplified Chinese");
        assert_eq!(language_name(&Lang::new("unknown")), "unknown");
        for (code, name) in [
            ("el", "Greek"),
            ("ru", "Russian"),
            ("uk", "Ukrainian"),
            ("bg", "Bulgarian"),
            ("he", "Hebrew"),
            ("fa", "Persian"),
            ("ur", "Urdu"),
        ] {
            assert_eq!(language_name(&Lang::new(code)), name);
        }
    }

    // ------------------------------------------------------------------
    // Fix 1: permanent vs retryable status classification
    // ------------------------------------------------------------------

    #[test]
    fn status_classification_distinguishes_permanent_and_retryable() {
        for code in [400, 401, 403, 404, 422, 499] {
            assert!(
                is_permanent_status(StatusCode::from_u16(code).unwrap()),
                "{code} should be classified as permanent"
            );
        }
        for code in [408, 429, 500, 502, 503, 504] {
            assert!(
                !is_permanent_status(StatusCode::from_u16(code).unwrap()),
                "{code} should be classified as retryable"
            );
        }
    }

    #[tokio::test]
    async fn permanent_401_is_not_retried_and_reports_missing_api_key() {
        let (addr, received) = stub_server(
            401,
            r#"{"error":{"message":"Incorrect API key provided"}}"#,
            3,
        )
        .await;
        let translator = OpenAiTranslator::new(
            &format!("http://{addr}/v1"),
            Some("bad-key".to_string()),
            "test-model".to_string(),
            3,
            1,
        );
        let result = translator
            .request_with_retry("hello", &Lang::new("en"), &Lang::new("fr"))
            .await;
        assert!(
            matches!(&result, Err(Error::TranslationMissingApiKey)),
            "401 must map to TranslationMissingApiKey, got {result:?}"
        );
        assert_eq!(
            received.await.unwrap(),
            1,
            "permanent errors must not be retried"
        );
    }

    #[tokio::test]
    async fn retryable_500_is_retried_and_final_error_contains_body() {
        let (addr, received) =
            stub_server(500, r#"{"error":{"message":"upstream exploded"}}"#, 3).await;
        let translator = OpenAiTranslator::new(
            &format!("http://{addr}/v1"),
            None,
            "test-model".to_string(),
            3,
            1,
        );
        let result = translator
            .request_with_retry("hello", &Lang::new("en"), &Lang::new("fr"))
            .await;
        assert_eq!(received.await.unwrap(), 3, "5xx should be retried");
        let err = result.unwrap_err();
        match err {
            Error::TranslationRequest(message) => {
                assert!(message.contains("HTTP 500"), "message: {message}");
                assert!(
                    message.contains("upstream exploded"),
                    "error body must be propagated, message: {message}"
                );
            }
            other => panic!("expected TranslationRequest, got {other:?}"),
        }
    }

    // ------------------------------------------------------------------
    // Fix 2: error body propagation and missing-api-key detection
    // ------------------------------------------------------------------

    #[test]
    fn missing_api_key_detection_uses_status_and_body() {
        assert!(is_missing_api_key(StatusCode::UNAUTHORIZED, ""));
        assert!(is_missing_api_key(
            StatusCode::FORBIDDEN,
            r#"{"error":"Invalid API key provided"}"#
        ));
        assert!(!is_missing_api_key(
            StatusCode::FORBIDDEN,
            "insufficient permissions"
        ));
        assert!(!is_missing_api_key(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Invalid API key provided"
        ));
    }

    // ------------------------------------------------------------------
    // Fix 3: API base validation and endpoint URL building
    // ------------------------------------------------------------------

    #[test]
    fn api_base_validation_rejects_unsupported_schemes_and_missing_host() {
        for bad in [
            "file:///etc/passwd",
            "ftp://example.com/v1",
            "data:text/plain,hello",
            "http:///v1",
        ] {
            let Err(err) = OpenAiTranslator::try_new(bad, None, "m".to_string(), 3, 1000) else {
                panic!("api base {bad:?} should have been rejected")
            };
            assert!(
                matches!(&err, Error::ConfigInvalid { field, .. } if field == "api_base"),
                "{bad:?}: unexpected error {err}"
            );
        }
    }

    #[test]
    fn api_base_validation_accepts_http_and_https() {
        for base in ["http://localhost:8080/v1", "https://api.openai.com/v1/"] {
            let translator = OpenAiTranslator::try_new(base, None, "m".to_string(), 3, 1000)
                .unwrap_or_else(|err| panic!("{base:?} should be accepted: {err}"));
            assert_eq!(translator.api_base, base);
        }
    }

    #[test]
    fn chat_completions_url_appends_to_base_path() {
        let with_path =
            OpenAiTranslator::new("http://localhost:8080/v1", None, "m".to_string(), 3, 1000);
        assert_eq!(
            with_path.chat_completions_url().unwrap().as_str(),
            "http://localhost:8080/v1/chat/completions"
        );

        let trailing_slash =
            OpenAiTranslator::new("http://localhost:8080/v1/", None, "m".to_string(), 3, 1000);
        assert_eq!(
            trailing_slash.chat_completions_url().unwrap().as_str(),
            "http://localhost:8080/v1/chat/completions"
        );

        let bare_host =
            OpenAiTranslator::new("http://localhost:8080", None, "m".to_string(), 3, 1000);
        assert_eq!(
            bare_host.chat_completions_url().unwrap().as_str(),
            "http://localhost:8080/chat/completions"
        );
    }

    // ------------------------------------------------------------------
    // Fix 4: quote stripping
    // ------------------------------------------------------------------

    #[test]
    fn parse_completion_strips_only_matching_outer_quote_pair() {
        let completion = |content: &str| {
            serde_json::json!({
                "choices": [{
                    "message": { "content": content },
                    "finish_reason": "stop"
                }]
            })
        };

        // Nested quotes: only the outermost matching pair is stripped and
        // interior quotes survive.
        let body = serde_json::to_vec(&completion("\"He said \"hi\"\"")).unwrap();
        assert_eq!(parse_completion(&body).unwrap(), "He said \"hi\"");

        // A legitimately quote-free translation is untouched.
        let body = serde_json::to_vec(&completion("Bonjour le monde")).unwrap();
        assert_eq!(parse_completion(&body).unwrap(), "Bonjour le monde");

        // Unmatched quote characters are preserved, not stripped.
        let body = serde_json::to_vec(&completion("\"unmatched")).unwrap();
        assert_eq!(parse_completion(&body).unwrap(), "\"unmatched");

        // Interior quotes without an outer pair are preserved.
        let body = serde_json::to_vec(&completion("He said \"hi\"")).unwrap();
        assert_eq!(parse_completion(&body).unwrap(), "He said \"hi\"");

        // Single-quote pairs are stripped like double quotes.
        let body = serde_json::to_vec(&completion("'hello'")).unwrap();
        assert_eq!(parse_completion(&body).unwrap(), "hello");
    }

    #[test]
    fn strip_matching_quotes_keeps_whitespace_trimming_behavior() {
        assert_eq!(strip_matching_quotes("  \" hi \"  "), "hi");
        assert_eq!(strip_matching_quotes("a"), "a");
        assert_eq!(strip_matching_quotes(""), "");
        assert_eq!(strip_matching_quotes("\"\""), "");
    }

    // ------------------------------------------------------------------
    // Stub HTTP server for retry-loop tests
    // ------------------------------------------------------------------

    /// Serve `expected_connections` responses with the given status and body
    /// on an ephemeral local port, then report how many requests actually
    /// arrived. Accepting stops after 2s without a connection so a regression
    /// that sends fewer requests than expected fails the assertion instead of
    /// hanging the test.
    async fn stub_server(
        status: u16,
        body: &'static str,
        expected_connections: usize,
    ) -> (std::net::SocketAddr, oneshot::Receiver<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = oneshot::channel();
        tokio::spawn(async move {
            let reason = match status {
                401 => "Unauthorized",
                500 => "Internal Server Error",
                _ => "Error",
            };
            let mut received = 0;
            while received < expected_connections {
                let accepted =
                    tokio::time::timeout(Duration::from_secs(2), listener.accept()).await;
                let Ok(Ok((mut socket, _))) = accepted else {
                    break;
                };
                received += 1;
                let mut buf = [0u8; 4096];
                let mut read = 0;
                while read < buf.len() {
                    let n = socket.read(&mut buf[read..]).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    read += n;
                    if buf[..read].windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
            let _ = tx.send(received);
        });
        (addr, rx)
    }
}

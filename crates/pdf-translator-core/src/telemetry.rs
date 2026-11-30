use std::cell::RefCell;
use std::fmt::{self, Write as _};
use std::num::{NonZeroU64, NonZeroU128};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::stream::{self, StreamExt};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Url};
use serde::Serialize;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{mpsc, oneshot};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber, span, warn};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::config::DotEnv;
use crate::error::{Error, Result};
use crate::translator::validate_http_url;

pub const OTEL_EXPORTER_OTLP_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
pub const OTEL_EXPORTER_OTLP_TRACES_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT";
pub const OTEL_EXPORTER_OTLP_HEADERS_ENV: &str = "OTEL_EXPORTER_OTLP_HEADERS";
pub const OTEL_SERVICE_NAME_ENV: &str = "OTEL_SERVICE_NAME";

pub const OTLP_CHANNEL_CAPACITY: usize = 1024;
const OTLP_MAX_CHANNEL_CAPACITY: usize = 16_384;
const OTLP_DEFAULT_BATCH_SIZE: usize = 128;
const OTLP_MAX_BATCH_SIZE: usize = 1024;
const OTLP_CONTROL_CHANNEL_CAPACITY: usize = 16;
const OTLP_DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(2);
const OTLP_DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const OTLP_DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const OTLP_DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const OTLP_FLUSH_MAX_RETRIES: u32 = 2;
const OTLP_FLUSH_BASE_BACKOFF_MS: u64 = 50;
const OTLP_MAX_CONCURRENT_FLUSHES: usize = 4;
const MAX_SPAN_ATTRIBUTES: usize = 64;
const MAX_SPAN_EVENTS: usize = 32;
const MAX_ATTRIBUTE_VALUE_BYTES: usize = 1024;
const MAX_OTLP_HEADERS: usize = 32;
const MAX_OTLP_HEADER_BYTES: usize = 4_096;
const MAX_TRACE_STACK_DEPTH: usize = 128;

const SPAN_KIND_INTERNAL: u8 = 1;
const SPAN_KIND_SERVER: u8 = 2;
const SPAN_KIND_CLIENT: u8 = 3;
const STATUS_CODE_UNSET: u8 = 0;
const STATUS_CODE_ERROR: u8 = 2;

thread_local! {
    static ACTIVE_TRACE_STACK: RefCell<Vec<(NonZeroU128, NonZeroU64)>> = const { RefCell::new(Vec::new()) };
}

#[must_use]
pub fn current_trace_context() -> Option<(NonZeroU128, NonZeroU64)> {
    ACTIVE_TRACE_STACK
        .try_with(|stack| stack.try_borrow().ok().and_then(|s| s.last().copied()))
        .ok()
        .flatten()
}

#[must_use]
pub fn current_traceparent() -> Option<String> {
    let (trace_id, span_id) = current_trace_context()?;
    Some(format!(
        "00-{:032x}-{:016x}-01",
        trace_id.get(),
        span_id.get()
    ))
}

#[must_use]
pub fn parse_traceparent(header: &str) -> Option<(NonZeroU128, NonZeroU64)> {
    let mut parts = header.trim().split('-');
    let version = parts.next()?;
    let trace_hex = parts.next()?;
    let span_hex = parts.next()?;
    let flags = parts.next()?;
    if parts.next().is_some()
        || version.len() != 2
        || version.eq_ignore_ascii_case("ff")
        || !version.bytes().all(|b| b.is_ascii_hexdigit())
        || trace_hex.len() != 32
        || span_hex.len() != 16
        || flags.len() != 2
        || !flags.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let trace_raw = u128::from_str_radix(trace_hex, 16).ok()?;
    let span_raw = u64::from_str_radix(span_hex, 16).ok()?;
    Some((NonZeroU128::new(trace_raw)?, NonZeroU64::new(span_raw)?))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtlpEndpoint {
    traces_url: Url,
}

impl OtlpEndpoint {
    pub fn parse(raw: &str) -> Result<Self> {
        let mut traces_url = validate_http_url(raw, OTEL_EXPORTER_OTLP_ENDPOINT_ENV)?;
        traces_url.set_query(None);
        traces_url.set_fragment(None);
        let trimmed_path = traces_url.path().trim_end_matches('/').to_string();
        if trimmed_path.ends_with("/v1/traces") {
            traces_url.set_path(&trimmed_path);
        } else {
            let resolved_path = if trimmed_path.is_empty() {
                "/v1/traces".to_string()
            } else {
                format!("{trimmed_path}/v1/traces")
            };
            traces_url.set_path(&resolved_path);
        }

        Ok(Self { traces_url })
    }

    pub fn parse_traces_endpoint(raw: &str) -> Result<Self> {
        let mut traces_url = validate_http_url(raw, OTEL_EXPORTER_OTLP_TRACES_ENDPOINT_ENV)?;
        traces_url.set_query(None);
        traces_url.set_fragment(None);
        Ok(Self { traces_url })
    }

    pub const fn traces_url(&self) -> &Url {
        &self.traces_url
    }

    pub fn as_str(&self) -> &str {
        self.traces_url.as_str()
    }
}

#[derive(Clone)]
pub struct OtlpConfig {
    endpoint: OtlpEndpoint,
    service_name: String,
    headers: HeaderMap,
    channel_capacity: usize,
    max_batch_size: usize,
    flush_interval: Duration,
    connect_timeout: Duration,
    request_timeout: Duration,
    shutdown_timeout: Duration,
}

impl fmt::Debug for OtlpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OtlpConfig")
            .field("endpoint", &self.endpoint)
            .field("service_name", &self.service_name)
            .field("header_count", &self.headers.len())
            .field("channel_capacity", &self.channel_capacity)
            .field("max_batch_size", &self.max_batch_size)
            .field("flush_interval", &self.flush_interval)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("shutdown_timeout", &self.shutdown_timeout)
            .finish()
    }
}

impl OtlpConfig {
    pub fn new(endpoint: OtlpEndpoint, service_name: impl Into<String>) -> Self {
        let name = service_name.into();
        let service_name = if name.trim().is_empty() {
            "pdf-translator".to_string()
        } else {
            name
        };
        Self {
            endpoint,
            service_name,
            headers: HeaderMap::new(),
            channel_capacity: OTLP_CHANNEL_CAPACITY,
            max_batch_size: OTLP_DEFAULT_BATCH_SIZE,
            flush_interval: OTLP_DEFAULT_FLUSH_INTERVAL,
            connect_timeout: OTLP_DEFAULT_CONNECT_TIMEOUT,
            request_timeout: OTLP_DEFAULT_REQUEST_TIMEOUT,
            shutdown_timeout: OTLP_DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Result<Self> {
        if self.headers.len() >= MAX_OTLP_HEADERS {
            return Err(Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: format!("exceeded maximum of {MAX_OTLP_HEADERS} OTLP headers"),
            });
        }
        let header_name =
            HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: format!("invalid OTLP header name '{name}'"),
            })?;
        let header_value =
            HeaderValue::from_str(value.trim()).map_err(|_| Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: format!("invalid value for OTLP header '{name}'"),
            })?;
        self.headers.insert(header_name, header_value);
        Ok(self)
    }

    #[must_use]
    pub fn with_channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = capacity.clamp(1, OTLP_MAX_CHANNEL_CAPACITY);
        self
    }

    #[must_use]
    pub fn with_max_batch_size(mut self, max_batch_size: usize) -> Self {
        self.max_batch_size = max_batch_size.clamp(1, OTLP_MAX_BATCH_SIZE);
        self
    }

    #[must_use]
    pub const fn with_flush_interval(mut self, interval: Duration) -> Self {
        self.flush_interval = if interval.is_zero() {
            Duration::from_millis(10)
        } else {
            interval
        };
        self
    }

    #[must_use]
    pub const fn with_timeouts(
        mut self,
        connect_timeout: Duration,
        request_timeout: Duration,
        shutdown_timeout: Duration,
    ) -> Self {
        self.connect_timeout = connect_timeout;
        self.request_timeout = request_timeout;
        self.shutdown_timeout = shutdown_timeout;
        self
    }
}

fn read_optional_env_utf8(name: &str, dotenv: Option<&DotEnv>) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        Err(std::env::VarError::NotPresent) => Ok(dotenv
            .and_then(|env| env.get(name))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)),
        Err(std::env::VarError::NotUnicode(_)) => Err(Error::ConfigInvalid {
            field: name.to_string(),
            reason: "environment variable must be valid UTF-8".to_string(),
        }),
    }
}

fn percent_decode_header_value(raw: &str) -> Result<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err(Error::ConfigInvalid {
                    field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                    reason: "truncated percent-encoding in OTLP header value".to_string(),
                });
            }
            let hi = decode_hex_char(bytes[idx + 1]).ok_or_else(|| Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: "invalid percent-encoding in OTLP header value".to_string(),
            })?;
            let lo = decode_hex_char(bytes[idx + 2]).ok_or_else(|| Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: "invalid percent-encoding in OTLP header value".to_string(),
            })?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|_| Error::ConfigInvalid {
        field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
        reason: "decoded OTLP header value is not valid UTF-8".to_string(),
    })
}

const fn decode_hex_char(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_otlp_headers(raw: &str) -> Result<HeaderMap> {
    if raw.len() > MAX_OTLP_HEADER_BYTES {
        return Err(Error::ConfigInvalid {
            field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
            reason: format!("OTLP headers exceed {MAX_OTLP_HEADER_BYTES} bytes"),
        });
    }
    let mut map = HeaderMap::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if map.len() >= MAX_OTLP_HEADERS {
            return Err(Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: format!("exceeded maximum of {MAX_OTLP_HEADERS} OTLP headers"),
            });
        }
        let Some((name, value)) = entry.split_once('=') else {
            return Err(Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: "OTLP header entries must have key=value format".to_string(),
            });
        };
        let header_name =
            HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
                reason: format!("invalid OTLP header name '{}'", name.trim()),
            })?;
        let decoded = percent_decode_header_value(value.trim())?;
        let header_value = HeaderValue::from_str(&decoded).map_err(|_| Error::ConfigInvalid {
            field: OTEL_EXPORTER_OTLP_HEADERS_ENV.to_string(),
            reason: format!("invalid value for OTLP header '{}'", name.trim()),
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

pub fn init_otlp_from_env(service_name: &str) -> Result<Option<(OtlpLayer, OtlpTelemetryGuard)>> {
    init_otlp_with_dotenv(service_name, None)
}

pub fn init_otlp_from_env_with_dotenv(
    service_name: &str,
    dotenv: &DotEnv,
) -> Result<Option<(OtlpLayer, OtlpTelemetryGuard)>> {
    init_otlp_with_dotenv(service_name, Some(dotenv))
}

fn init_otlp_with_dotenv(
    service_name: &str,
    dotenv: Option<&DotEnv>,
) -> Result<Option<(OtlpLayer, OtlpTelemetryGuard)>> {
    let endpoint = if let Some(traces_raw) =
        read_optional_env_utf8(OTEL_EXPORTER_OTLP_TRACES_ENDPOINT_ENV, dotenv)?
    {
        OtlpEndpoint::parse_traces_endpoint(&traces_raw)?
    } else if let Some(base_raw) = read_optional_env_utf8(OTEL_EXPORTER_OTLP_ENDPOINT_ENV, dotenv)?
    {
        OtlpEndpoint::parse(&base_raw)?
    } else {
        return Ok(None);
    };

    let resolved_service = read_optional_env_utf8(OTEL_SERVICE_NAME_ENV, dotenv)?
        .unwrap_or_else(|| service_name.to_string());
    let mut config = OtlpConfig::new(endpoint, resolved_service);
    if let Some(raw_headers) = read_optional_env_utf8(OTEL_EXPORTER_OTLP_HEADERS_ENV, dotenv)? {
        config.headers = parse_otlp_headers(&raw_headers)?;
    }

    let (layer, guard) = init_otlp_layer(config)?;
    Ok(Some((layer, guard)))
}

pub fn init_otlp_layer(config: OtlpConfig) -> Result<(OtlpLayer, OtlpTelemetryGuard)> {
    let runtime = Handle::try_current().map_err(|_| Error::ConfigInvalid {
        field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
        reason: "OTLP telemetry requires an active Tokio runtime".to_string(),
    })?;

    let client = Client::builder()
        .connect_timeout(config.connect_timeout)
        .timeout(config.request_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| Error::ConfigInvalid {
            field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
            reason: format!("failed to build OTLP HTTP client: {error}"),
        })?;

    let (span_tx, span_rx) = mpsc::channel(config.channel_capacity);
    let (control_tx, control_rx) = mpsc::channel(OTLP_CONTROL_CHANNEL_CAPACITY);
    let dropped_spans = Arc::new(AtomicU64::new(0));

    let actor = OtlpExporterActor {
        client,
        endpoint: config.endpoint,
        service_name: config.service_name,
        headers: config.headers,
        span_rx,
        control_rx,
        max_batch_size: config.max_batch_size,
        flush_interval: config.flush_interval,
        dropped_spans: Arc::clone(&dropped_spans),
        last_reported_drops: 0,
    };
    runtime.spawn(actor.run());

    let layer = OtlpLayer {
        span_tx,
        dropped_spans: Arc::clone(&dropped_spans),
    };
    let guard = OtlpTelemetryGuard {
        state: GuardState::Active(ActiveGuard {
            control_tx,
            shutdown_timeout: config.shutdown_timeout,
        }),
        dropped_spans,
    };

    Ok((layer, guard))
}

#[derive(Clone)]
pub struct OtlpLayer {
    span_tx: mpsc::Sender<ExportedSpan>,
    dropped_spans: Arc<AtomicU64>,
}

impl OtlpLayer {
    pub fn dropped_spans(&self) -> u64 {
        self.dropped_spans.load(Ordering::Relaxed)
    }
}

enum GuardState {
    Active(ActiveGuard),
    ShutDown,
}

struct ActiveGuard {
    control_tx: mpsc::Sender<ControlCommand>,
    shutdown_timeout: Duration,
}

pub struct OtlpTelemetryGuard {
    state: GuardState,
    dropped_spans: Arc<AtomicU64>,
}

impl OtlpTelemetryGuard {
    pub fn dropped_spans(&self) -> u64 {
        self.dropped_spans.load(Ordering::Relaxed)
    }

    pub async fn flush(&self) {
        let GuardState::Active(active) = &self.state else {
            return;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        if active
            .control_tx
            .send(ControlCommand::Flush(ack_tx))
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(active.shutdown_timeout, ack_rx).await;
        }
    }

    pub async fn shutdown(mut self) {
        let GuardState::Active(active) = std::mem::replace(&mut self.state, GuardState::ShutDown)
        else {
            return;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        if active
            .control_tx
            .send(ControlCommand::Shutdown(ack_tx))
            .await
            .is_ok()
        {
            let _ = tokio::time::timeout(active.shutdown_timeout, ack_rx).await;
        }
    }
}

impl Drop for OtlpTelemetryGuard {
    fn drop(&mut self) {
        let GuardState::Active(active) = std::mem::replace(&mut self.state, GuardState::ShutDown)
        else {
            return;
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        if active
            .control_tx
            .try_send(ControlCommand::Shutdown(ack_tx))
            .is_err()
        {
            return;
        }

        // Wait synchronously for flush only on multi-thread runtimes where
        // `block_in_place` is permitted; single-thread callers use `.shutdown().await`.
        if let Ok(handle) = Handle::try_current()
            && handle.runtime_flavor() == RuntimeFlavor::MultiThread
        {
            let timeout = active.shutdown_timeout;
            tokio::task::block_in_place(|| {
                let _ = handle.block_on(tokio::time::timeout(timeout, ack_rx));
            });
        }
    }
}

enum ControlCommand {
    Flush(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
}

#[derive(Debug, Clone)]
enum SpanStatus {
    Unset,
    Error(Option<String>),
}

struct RecordedEvent {
    time_unix_nano: u64,
    name: String,
    attributes: Vec<OtlpKeyValue>,
}

struct SpanData {
    trace_id: NonZeroU128,
    span_id: NonZeroU64,
    parent_span_id: Option<NonZeroU64>,
    name: &'static str,
    target: &'static str,
    level: &'static str,
    kind: u8,
    start_time_unix_nano: u64,
    started_at: Instant,
    attributes: Vec<OtlpKeyValue>,
    events: Vec<RecordedEvent>,
    status: SpanStatus,
}

struct ExportedSpan {
    trace_id: NonZeroU128,
    span_id: NonZeroU64,
    parent_span_id: Option<NonZeroU64>,
    name: &'static str,
    target: &'static str,
    level: &'static str,
    kind: u8,
    start_time_unix_nano: u64,
    end_time_unix_nano: u64,
    attributes: Vec<OtlpKeyValue>,
    events: Vec<RecordedEvent>,
    status: SpanStatus,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpKeyValue {
    key: String,
    value: OtlpAnyValue,
}

#[derive(Debug, Clone, Serialize)]
enum OtlpAnyValue {
    #[serde(rename = "stringValue")]
    String(String),
    #[serde(rename = "boolValue")]
    Bool(bool),
    #[serde(rename = "intValue")]
    Int(String),
    #[serde(rename = "doubleValue")]
    Double(f64),
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportTraceServiceRequest {
    resource_spans: Vec<ResourceSpans>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ResourceSpans {
    resource: OtlpResource,
    scope_spans: Vec<ScopeSpans>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpResource {
    attributes: Vec<OtlpKeyValue>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeSpans {
    scope: OtlpScope,
    spans: Vec<OtlpSpan>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpScope {
    name: &'static str,
    version: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpEvent {
    time_unix_nano: String,
    name: String,
    attributes: Vec<OtlpKeyValue>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpSpan {
    trace_id: String,
    span_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_span_id: Option<String>,
    name: &'static str,
    kind: u8,
    start_time_unix_nano: String,
    end_time_unix_nano: String,
    attributes: Vec<OtlpKeyValue>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    events: Vec<OtlpEvent>,
    status: OtlpStatus,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpStatus {
    code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

struct OtlpAttributeVisitor<'a> {
    attributes: &'a mut Vec<OtlpKeyValue>,
    status: Option<&'a mut SpanStatus>,
    kind: Option<&'a mut u8>,
    message: Option<String>,
}

impl<'a> OtlpAttributeVisitor<'a> {
    const fn for_span(
        attributes: &'a mut Vec<OtlpKeyValue>,
        status: &'a mut SpanStatus,
        kind: &'a mut u8,
    ) -> Self {
        Self {
            attributes,
            status: Some(status),
            kind: Some(kind),
            message: None,
        }
    }

    const fn for_event(attributes: &'a mut Vec<OtlpKeyValue>) -> Self {
        Self {
            attributes,
            status: None,
            kind: None,
            message: None,
        }
    }

    fn upsert(&mut self, key: &str, value: OtlpAnyValue) {
        if let Some(existing) = self.attributes.iter_mut().find(|item| item.key == key) {
            existing.value = value;
            return;
        }
        if self.attributes.len() < MAX_SPAN_ATTRIBUTES {
            self.attributes.push(OtlpKeyValue {
                key: key.to_owned(),
                value,
            });
        }
    }

    fn maybe_update_span_meta(&mut self, key: &str, text: &str) {
        if key == "otel.kind"
            && let Some(kind) = self.kind.as_deref_mut()
        {
            match text {
                "client" | "CLIENT" => *kind = SPAN_KIND_CLIENT,
                "server" | "SERVER" => *kind = SPAN_KIND_SERVER,
                _ => {}
            }
            return;
        }
        if let Some(status) = self.status.as_deref_mut() {
            if key == "otel.status_code" && text.eq_ignore_ascii_case("error") {
                if !matches!(status, SpanStatus::Error(Some(_))) {
                    *status = SpanStatus::Error(None);
                }
            } else if key == "error" && !text.trim().is_empty() {
                *status = SpanStatus::Error(Some(truncate_utf8(text, MAX_ATTRIBUTE_VALUE_BYTES)));
            }
        }
    }
}

impl Visit for OtlpAttributeVisitor<'_> {
    fn record_f64(&mut self, field: &Field, value: f64) {
        let val = if value.is_finite() {
            OtlpAnyValue::Double(value)
        } else {
            OtlpAnyValue::String(value.to_string())
        };
        self.upsert(field.name(), val);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.upsert(field.name(), OtlpAnyValue::Int(value.to_string()));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        let val = if i64::try_from(value).is_ok() {
            OtlpAnyValue::Int(value.to_string())
        } else {
            OtlpAnyValue::String(value.to_string())
        };
        self.upsert(field.name(), val);
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        let val = if i64::try_from(value).is_ok() {
            OtlpAnyValue::Int(value.to_string())
        } else {
            OtlpAnyValue::String(value.to_string())
        };
        self.upsert(field.name(), val);
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        let val = if i64::try_from(value).is_ok() {
            OtlpAnyValue::Int(value.to_string())
        } else {
            OtlpAnyValue::String(value.to_string())
        };
        self.upsert(field.name(), val);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "otel.error"
            && value
            && let Some(status) = self.status.as_deref_mut()
            && !matches!(status, SpanStatus::Error(Some(_)))
        {
            *status = SpanStatus::Error(None);
        }
        self.upsert(field.name(), OtlpAnyValue::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        let truncated = truncate_utf8(value, MAX_ATTRIBUTE_VALUE_BYTES);
        if field.name() == "message" {
            self.message = Some(truncated.clone());
        }
        self.maybe_update_span_meta(field.name(), &truncated);
        self.upsert(field.name(), OtlpAnyValue::String(truncated));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let mut rendered = String::new();
        let _ = write!(rendered, "{value:?}");
        let truncated = truncate_utf8(&rendered, MAX_ATTRIBUTE_VALUE_BYTES);
        if field.name() == "message" {
            self.message = Some(truncated.clone());
        }
        self.maybe_update_span_meta(field.name(), &truncated);
        self.upsert(field.name(), OtlpAnyValue::String(truncated));
    }
}

fn should_ignore_target(target: &str) -> bool {
    target.starts_with("pdf_translator_core::telemetry")
        || target.starts_with("reqwest")
        || target.starts_with("hyper")
        || target.starts_with("h2")
}

impl<S> Layer<S> for OtlpLayer
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn on_new_span(&self, attrs: &span::Attributes<'_>, id: &span::Id, ctx: Context<'_, S>) {
        let metadata = attrs.metadata();
        if should_ignore_target(metadata.target()) {
            return;
        }
        let Some(span_ref) = ctx.span(id) else {
            return;
        };

        let parent_ids = if attrs.is_contextual() {
            ctx.lookup_current()
        } else {
            attrs.parent().and_then(|parent_id| ctx.span(parent_id))
        }
        .and_then(|parent| {
            parent
                .extensions()
                .get::<SpanData>()
                .map(|data| (data.trace_id, data.span_id))
        });

        let (trace_id, parent_span_id) = match parent_ids {
            Some((trace_id, parent_span_id)) => (trace_id, Some(parent_span_id)),
            None => (next_trace_id(), None),
        };
        let span_id = next_span_id();
        let mut attributes = Vec::new();
        let mut status = SpanStatus::Unset;
        let mut kind = SPAN_KIND_INTERNAL;
        let mut visitor = OtlpAttributeVisitor::for_span(&mut attributes, &mut status, &mut kind);
        attrs.record(&mut visitor);

        span_ref.extensions_mut().insert(SpanData {
            trace_id,
            span_id,
            parent_span_id,
            name: metadata.name(),
            target: metadata.target(),
            level: metadata.level().as_str(),
            kind,
            start_time_unix_nano: unix_time_nanos(),
            started_at: Instant::now(),
            attributes,
            events: Vec::new(),
            status,
        });
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        let Some(span_ref) = ctx.span(id) else {
            return;
        };
        if let Some(data) = span_ref.extensions_mut().get_mut::<SpanData>() {
            let mut visitor = OtlpAttributeVisitor::for_span(
                &mut data.attributes,
                &mut data.status,
                &mut data.kind,
            );
            values.record(&mut visitor);
        }
    }

    fn on_enter(&self, id: &span::Id, ctx: Context<'_, S>) {
        let Some(span_ref) = ctx.span(id) else {
            return;
        };
        let ids = span_ref
            .extensions()
            .get::<SpanData>()
            .map(|data| (data.trace_id, data.span_id));
        if let Some(pair) = ids {
            let _ = ACTIVE_TRACE_STACK.try_with(|stack| {
                if let Ok(mut guard) = stack.try_borrow_mut()
                    && guard.len() < MAX_TRACE_STACK_DEPTH
                {
                    guard.push(pair);
                }
            });
        }
    }

    fn on_exit(&self, id: &span::Id, ctx: Context<'_, S>) {
        let Some(span_ref) = ctx.span(id) else {
            return;
        };
        let ids = span_ref
            .extensions()
            .get::<SpanData>()
            .map(|data| (data.trace_id, data.span_id));
        if let Some(pair) = ids {
            let _ = ACTIVE_TRACE_STACK.try_with(|stack| {
                if let Ok(mut guard) = stack.try_borrow_mut() {
                    if guard.last().copied() == Some(pair) {
                        guard.pop();
                    } else if let Some(pos) = guard.iter().rposition(|&item| item == pair) {
                        guard.remove(pos);
                    }
                }
            });
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let level = *metadata.level();
        if !matches!(level, Level::WARN | Level::ERROR) || should_ignore_target(metadata.target()) {
            return;
        }
        let Some(current) = ctx.lookup_current() else {
            return;
        };

        let mut attributes = Vec::new();
        let mut visitor = OtlpAttributeVisitor::for_event(&mut attributes);
        event.record(&mut visitor);
        let message = visitor.message;

        if let Some(data) = current.extensions_mut().get_mut::<SpanData>() {
            if level == Level::ERROR
                && !matches!((&data.status, &message), (SpanStatus::Error(Some(_)), None))
            {
                data.status = SpanStatus::Error(message.clone());
            }

            if data.events.len() >= MAX_SPAN_EVENTS {
                return;
            }

            if attributes.len() < MAX_SPAN_ATTRIBUTES {
                attributes.push(OtlpKeyValue {
                    key: "event.level".to_string(),
                    value: OtlpAnyValue::String(level.as_str().to_string()),
                });
            }
            if attributes.len() < MAX_SPAN_ATTRIBUTES {
                attributes.push(OtlpKeyValue {
                    key: "code.namespace".to_string(),
                    value: OtlpAnyValue::String(metadata.target().to_string()),
                });
            }

            let elapsed = u64::try_from(data.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let time_unix_nano = data.start_time_unix_nano.saturating_add(elapsed);
            let name = message.unwrap_or_else(|| metadata.name().to_string());
            data.events.push(RecordedEvent {
                time_unix_nano,
                name,
                attributes,
            });
        }
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let Some(span_ref) = ctx.span(&id) else {
            return;
        };
        let Some(data) = span_ref.extensions_mut().remove::<SpanData>() else {
            return;
        };
        let elapsed_nanos = u64::try_from(data.started_at.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let end_time_unix_nano = data.start_time_unix_nano.saturating_add(elapsed_nanos);
        let exported = ExportedSpan {
            trace_id: data.trace_id,
            span_id: data.span_id,
            parent_span_id: data.parent_span_id,
            name: data.name,
            target: data.target,
            level: data.level,
            kind: data.kind,
            start_time_unix_nano: data.start_time_unix_nano,
            end_time_unix_nano,
            attributes: data.attributes,
            events: data.events,
            status: data.status,
        };

        if self.span_tx.try_send(exported).is_err() {
            self.dropped_spans.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct OtlpExporterActor {
    client: Client,
    endpoint: OtlpEndpoint,
    service_name: String,
    headers: HeaderMap,
    span_rx: mpsc::Receiver<ExportedSpan>,
    control_rx: mpsc::Receiver<ControlCommand>,
    max_batch_size: usize,
    flush_interval: Duration,
    dropped_spans: Arc<AtomicU64>,
    last_reported_drops: u64,
}

impl OtlpExporterActor {
    async fn run(mut self) {
        let mut batch = Vec::with_capacity(self.max_batch_size);
        let mut ticker = tokio::time::interval(self.flush_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume the immediate first tick so periodic flushes start after one interval.
        ticker.tick().await;

        loop {
            tokio::select! {
                biased;
                maybe_control = self.control_rx.recv() => {
                    match maybe_control {
                        Some(ControlCommand::Flush(ack)) => {
                            self.drain_and_flush(&mut batch, false).await;
                            let _ = ack.send(());
                        }
                        Some(ControlCommand::Shutdown(ack)) => {
                            self.drain_and_flush(&mut batch, true).await;
                            let _ = ack.send(());
                            break;
                        }
                        None => {
                            self.drain_and_flush(&mut batch, true).await;
                            break;
                        }
                    }
                }
                maybe_span = self.span_rx.recv() => {
                    if let Some(span) = maybe_span {
                        batch.push(span);
                        if batch.len() >= self.max_batch_size {
                            let to_send = std::mem::take(&mut batch);
                            self.report_dropped_spans();
                            let _ = self.send_batch(to_send, OTLP_FLUSH_MAX_RETRIES).await;
                        }
                    } else {
                        if !batch.is_empty() {
                            let to_send = std::mem::take(&mut batch);
                            self.report_dropped_spans();
                            let _ = self.send_batch(to_send, 0).await;
                        }
                        break;
                    }
                }
                _ = ticker.tick() => {
                    self.report_dropped_spans();
                    if !batch.is_empty() {
                        let to_send = std::mem::take(&mut batch);
                        let _ = self.send_batch(to_send, OTLP_FLUSH_MAX_RETRIES).await;
                    }
                }
            }
        }
    }

    async fn drain_and_flush(&mut self, batch: &mut Vec<ExportedSpan>, shutdown: bool) {
        self.report_dropped_spans();
        let mut chunks: Vec<Vec<ExportedSpan>> = Vec::new();
        let mut current = std::mem::take(batch);

        for _ in 0..OTLP_MAX_CHANNEL_CAPACITY {
            match self.span_rx.try_recv() {
                Ok(span) => {
                    current.push(span);
                    if current.len() >= self.max_batch_size {
                        chunks.push(std::mem::replace(
                            &mut current,
                            Vec::with_capacity(self.max_batch_size),
                        ));
                    }
                }
                Err(_) => break,
            }
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        if chunks.is_empty() {
            return;
        }

        let retries = if shutdown { 0 } else { OTLP_FLUSH_MAX_RETRIES };
        let client = &self.client;
        let endpoint = &self.endpoint;
        let service_name = &self.service_name;
        let headers = &self.headers;
        stream::iter(chunks)
            .map(|chunk| {
                send_batch_with_retry(client, endpoint, service_name, headers, chunk, retries)
            })
            .buffer_unordered(OTLP_MAX_CONCURRENT_FLUSHES)
            .for_each(|_| async {})
            .await;
    }

    fn report_dropped_spans(&mut self) {
        let total = self.dropped_spans.load(Ordering::Relaxed);
        if total > self.last_reported_drops {
            let delta = total - self.last_reported_drops;
            self.last_reported_drops = total;
            warn!(
                target: "pdf_translator_core::telemetry",
                dropped_since_last = delta,
                total_dropped = total,
                "OTLP span channel full or closed; dropped spans"
            );
        }
    }

    async fn send_batch(&self, spans: Vec<ExportedSpan>, max_retries: u32) -> bool {
        send_batch_with_retry(
            &self.client,
            &self.endpoint,
            &self.service_name,
            &self.headers,
            spans,
            max_retries,
        )
        .await
    }
}

async fn send_batch_with_retry(
    client: &Client,
    endpoint: &OtlpEndpoint,
    service_name: &str,
    headers: &HeaderMap,
    batch: Vec<ExportedSpan>,
    max_retries: u32,
) -> bool {
    if batch.is_empty() {
        return true;
    }
    let spans: Vec<OtlpSpan> = batch.into_iter().map(ExportedSpan::into_otlp).collect();
    let payload = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: OtlpResource {
                attributes: vec![
                    OtlpKeyValue {
                        key: "service.name".to_string(),
                        value: OtlpAnyValue::String(service_name.to_string()),
                    },
                    OtlpKeyValue {
                        key: "service.version".to_string(),
                        value: OtlpAnyValue::String(env!("CARGO_PKG_VERSION").to_string()),
                    },
                ],
            },
            scope_spans: vec![ScopeSpans {
                scope: OtlpScope {
                    name: "pdf-translator-core",
                    version: env!("CARGO_PKG_VERSION"),
                },
                spans,
            }],
        }],
    };

    let total_attempts = max_retries.saturating_add(1);
    for attempt in 0..total_attempts {
        let mut req = client.post(endpoint.traces_url().clone()).json(&payload);
        if !headers.is_empty() {
            req = req.headers(headers.clone());
        }
        match req.send().await {
            Ok(response) if response.status().is_success() => return true,
            Ok(response) => {
                let status = response.status();
                let code = status.as_u16();
                let transient = status.is_server_error() || code == 429 || code == 408;
                warn!(
                    target: "pdf_translator_core::telemetry",
                    status = code,
                    attempt = attempt + 1,
                    endpoint = endpoint.as_str(),
                    "OTLP trace export returned non-success HTTP status"
                );
                if !transient || attempt + 1 >= total_attempts {
                    return false;
                }
            }
            Err(error) => {
                warn!(
                    target: "pdf_translator_core::telemetry",
                    attempt = attempt + 1,
                    endpoint = endpoint.as_str(),
                    "OTLP trace export failed: {error}"
                );
                if attempt + 1 >= total_attempts {
                    return false;
                }
            }
        }
        let backoff = OTLP_FLUSH_BASE_BACKOFF_MS.saturating_mul(1_u64 << attempt.min(4));
        tokio::time::sleep(Duration::from_millis(backoff)).await;
    }
    false
}

impl ExportedSpan {
    fn into_otlp(mut self) -> OtlpSpan {
        if self.attributes.len() < MAX_SPAN_ATTRIBUTES
            && !self
                .attributes
                .iter()
                .any(|attr| attr.key == "code.namespace")
        {
            self.attributes.push(OtlpKeyValue {
                key: "code.namespace".to_string(),
                value: OtlpAnyValue::String(self.target.to_string()),
            });
        }
        if self.attributes.len() < MAX_SPAN_ATTRIBUTES
            && !self
                .attributes
                .iter()
                .any(|attr| attr.key == "tracing.level")
        {
            self.attributes.push(OtlpKeyValue {
                key: "tracing.level".to_string(),
                value: OtlpAnyValue::String(self.level.to_string()),
            });
        }

        let events = self
            .events
            .into_iter()
            .map(|event| OtlpEvent {
                time_unix_nano: event.time_unix_nano.to_string(),
                name: event.name,
                attributes: event.attributes,
            })
            .collect();

        let status = match self.status {
            SpanStatus::Unset => OtlpStatus {
                code: STATUS_CODE_UNSET,
                message: None,
            },
            SpanStatus::Error(message) => OtlpStatus {
                code: STATUS_CODE_ERROR,
                message,
            },
        };

        OtlpSpan {
            trace_id: format!("{:032x}", self.trace_id.get()),
            span_id: format!("{:016x}", self.span_id.get()),
            parent_span_id: self.parent_span_id.map(|id| format!("{:016x}", id.get())),
            name: self.name,
            kind: self.kind,
            start_time_unix_nano: self.start_time_unix_nano.to_string(),
            end_time_unix_nano: self.end_time_unix_nano.to_string(),
            attributes: self.attributes,
            events,
            status,
        }
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

fn unix_time_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
        })
}

fn id_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| {
        let nanos = unix_time_nanos();
        let pid = u64::from(std::process::id());
        splitmix64(nanos ^ pid.rotate_left(32) ^ 0x9E37_79B9_7F4A_7C15)
    })
}

const fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn next_nonzero_u64() -> NonZeroU64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = splitmix64(id_seed().wrapping_add(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)));
    NonZeroU64::new(mixed).unwrap_or(NonZeroU64::MIN)
}

fn next_span_id() -> NonZeroU64 {
    next_nonzero_u64()
}

fn next_trace_id() -> NonZeroU128 {
    let hi = u128::from(next_nonzero_u64().get());
    let lo = u128::from(next_nonzero_u64().get());
    NonZeroU128::new((hi << 64) | lo).unwrap_or(NonZeroU128::MIN)
}

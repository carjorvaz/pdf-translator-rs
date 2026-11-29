//! Optional OpenTelemetry OTLP/HTTP JSON trace exporter activated only when
//! `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
//!
//! Spans are forwarded from `tracing_subscriber::Layer::on_close` into a
//! bounded Tokio channel via `try_send` so instrumentation never blocks hot
//! paths. A single background actor owns HTTP batching and flushes on
//! interval ticks, explicit flush requests, or guard shutdown/drop.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::{Client, Url};
use serde::Serialize;
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{mpsc, oneshot};
use tracing::field::{Field, Visit};
use tracing::{Subscriber, span, warn};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;
use tracing_subscriber::registry::LookupSpan;

use crate::error::{Error, Result};

pub const OTEL_EXPORTER_OTLP_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";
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
const MAX_SPAN_ATTRIBUTES: usize = 64;
const MAX_ATTRIBUTE_VALUE_BYTES: usize = 1024;
const SPAN_KIND_INTERNAL: u8 = 1;
const STATUS_CODE_UNSET: u8 = 0;

/// Validated `http`/`https` OTLP/HTTP collector endpoint with resolved
/// `/v1/traces` destination URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtlpEndpoint {
    traces_url: Url,
}

impl OtlpEndpoint {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        let Some((_, authority)) = trimmed.split_once("://") else {
            return Err(Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
                reason: format!("invalid URL: {trimmed}"),
            });
        };
        if authority.is_empty() || authority.starts_with(['/', '?', '#', '\\']) {
            return Err(Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
                reason: "URL has no host".to_string(),
            });
        }

        let base_url = Url::parse(trimmed).map_err(|_| Error::ConfigInvalid {
            field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
            reason: format!("invalid URL: {trimmed}"),
        })?;
        match base_url.scheme() {
            "http" | "https" => {}
            other => {
                return Err(Error::ConfigInvalid {
                    field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
                    reason: format!("unsupported URL scheme '{other}' (expected http or https)"),
                });
            }
        }
        if base_url.host_str().is_none_or(str::is_empty) {
            return Err(Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
                reason: "URL has no host".to_string(),
            });
        }

        let mut traces_url = base_url;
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

    pub const fn traces_url(&self) -> &Url {
        &self.traces_url
    }

    pub fn as_str(&self) -> &str {
        self.traces_url.as_str()
    }
}

/// Bounded configuration for the OTLP/HTTP JSON trace exporter actor.
#[derive(Debug, Clone)]
pub struct OtlpConfig {
    endpoint: OtlpEndpoint,
    service_name: String,
    channel_capacity: usize,
    max_batch_size: usize,
    flush_interval: Duration,
    connect_timeout: Duration,
    request_timeout: Duration,
    shutdown_timeout: Duration,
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
            channel_capacity: OTLP_CHANNEL_CAPACITY,
            max_batch_size: OTLP_DEFAULT_BATCH_SIZE,
            flush_interval: OTLP_DEFAULT_FLUSH_INTERVAL,
            connect_timeout: OTLP_DEFAULT_CONNECT_TIMEOUT,
            request_timeout: OTLP_DEFAULT_REQUEST_TIMEOUT,
            shutdown_timeout: OTLP_DEFAULT_SHUTDOWN_TIMEOUT,
        }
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

/// Initialize the OTLP/HTTP JSON layer only when `OTEL_EXPORTER_OTLP_ENDPOINT`
/// is set and non-empty. Returns `Ok(None)` with zero runtime overhead when
/// unset.
pub fn init_otlp_from_env(service_name: &str) -> Result<Option<(OtlpLayer, OtlpTelemetryGuard)>> {
    let raw = match std::env::var(OTEL_EXPORTER_OTLP_ENDPOINT_ENV) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(Error::ConfigInvalid {
                field: OTEL_EXPORTER_OTLP_ENDPOINT_ENV.to_string(),
                reason: "environment variable must be valid UTF-8".to_string(),
            });
        }
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }

    let endpoint = OtlpEndpoint::parse(&raw)?;
    let resolved_service = std::env::var(OTEL_SERVICE_NAME_ENV)
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| service_name.to_string());

    let (layer, guard) = init_otlp_layer(OtlpConfig::new(endpoint, resolved_service))?;
    Ok(Some((layer, guard)))
}

/// Construct an [`OtlpLayer`] and its background batching actor handle for an
/// explicit [`OtlpConfig`]. Must be called inside an active Tokio runtime.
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

/// Non-blocking `tracing_subscriber::Layer` forwarding closed spans to the
/// bounded OTLP/HTTP JSON exporter actor.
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

/// Lifecycle guard that flushes buffered OTLP spans on explicit
/// [`Self::shutdown`] or [`Drop`].
pub struct OtlpTelemetryGuard {
    state: GuardState,
    dropped_spans: Arc<AtomicU64>,
}

impl OtlpTelemetryGuard {
    pub fn dropped_spans(&self) -> u64 {
        self.dropped_spans.load(Ordering::Relaxed)
    }

    /// Flush all queued spans to the collector without stopping the exporter.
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

    /// Flush all queued spans and stop the exporter actor cleanly within the
    /// configured shutdown timeout.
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

struct SpanData {
    trace_id: u128,
    span_id: u64,
    parent_span_id: Option<u64>,
    name: &'static str,
    target: &'static str,
    level: &'static str,
    start_time_unix_nano: u64,
    attributes: Vec<OtlpKeyValue>,
}

struct ExportedSpan {
    trace_id: u128,
    span_id: u64,
    parent_span_id: Option<u64>,
    name: &'static str,
    target: &'static str,
    level: &'static str,
    start_time_unix_nano: u64,
    end_time_unix_nano: u64,
    attributes: Vec<OtlpKeyValue>,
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
    status: OtlpStatus,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct OtlpStatus {
    code: u8,
}

struct OtlpAttributeVisitor<'a> {
    attributes: &'a mut Vec<OtlpKeyValue>,
}

impl OtlpAttributeVisitor<'_> {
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
        self.upsert(field.name(), OtlpAnyValue::Bool(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.upsert(
            field.name(),
            OtlpAnyValue::String(truncate_utf8(value, MAX_ATTRIBUTE_VALUE_BYTES)),
        );
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let mut rendered = String::new();
        let _ = write!(rendered, "{value:?}");
        self.upsert(
            field.name(),
            OtlpAnyValue::String(truncate_utf8(&rendered, MAX_ATTRIBUTE_VALUE_BYTES)),
        );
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
        let mut visitor = OtlpAttributeVisitor {
            attributes: &mut attributes,
        };
        attrs.record(&mut visitor);

        span_ref.extensions_mut().insert(SpanData {
            trace_id,
            span_id,
            parent_span_id,
            name: metadata.name(),
            target: metadata.target(),
            level: metadata.level().as_str(),
            start_time_unix_nano: unix_time_nanos(),
            attributes,
        });
    }

    fn on_record(&self, id: &span::Id, values: &span::Record<'_>, ctx: Context<'_, S>) {
        let Some(span_ref) = ctx.span(id) else {
            return;
        };
        if let Some(data) = span_ref.extensions_mut().get_mut::<SpanData>() {
            let mut visitor = OtlpAttributeVisitor {
                attributes: &mut data.attributes,
            };
            values.record(&mut visitor);
        }
    }

    fn on_close(&self, id: span::Id, ctx: Context<'_, S>) {
        let Some(span_ref) = ctx.span(&id) else {
            return;
        };
        let Some(data) = span_ref.extensions_mut().remove::<SpanData>() else {
            return;
        };
        let end_time_unix_nano = unix_time_nanos().max(data.start_time_unix_nano);
        let exported = ExportedSpan {
            trace_id: data.trace_id,
            span_id: data.span_id,
            parent_span_id: data.parent_span_id,
            name: data.name,
            target: data.target,
            level: data.level,
            start_time_unix_nano: data.start_time_unix_nano,
            end_time_unix_nano,
            attributes: data.attributes,
        };

        if let Err(mpsc::error::TrySendError::Full(_)) = self.span_tx.try_send(exported) {
            self.dropped_spans.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct OtlpExporterActor {
    client: Client,
    endpoint: OtlpEndpoint,
    service_name: String,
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
                            let _ = self.flush_batch(&mut batch).await;
                        }
                    } else {
                        let _ = self.flush_batch(&mut batch).await;
                        break;
                    }
                }
                _ = ticker.tick() => {
                    self.report_dropped_spans();
                    let _ = self.flush_batch(&mut batch).await;
                }
            }
        }
    }

    async fn drain_and_flush(&mut self, batch: &mut Vec<ExportedSpan>, stop_on_error: bool) {
        self.report_dropped_spans();
        for _ in 0..OTLP_MAX_CHANNEL_CAPACITY {
            match self.span_rx.try_recv() {
                Ok(span) => {
                    batch.push(span);
                    if batch.len() >= self.max_batch_size
                        && !self.flush_batch(batch).await
                        && stop_on_error
                    {
                        batch.clear();
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = self.flush_batch(batch).await;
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
                "OTLP span channel full; dropped newest spans"
            );
        }
    }

    async fn flush_batch(&mut self, batch: &mut Vec<ExportedSpan>) -> bool {
        if batch.is_empty() {
            return true;
        }
        self.report_dropped_spans();

        let spans: Vec<OtlpSpan> = batch.drain(..).map(ExportedSpan::into_otlp).collect();
        let payload = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: OtlpResource {
                    attributes: vec![
                        OtlpKeyValue {
                            key: "service.name".to_string(),
                            value: OtlpAnyValue::String(self.service_name.clone()),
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

        let result = self
            .client
            .post(self.endpoint.traces_url().clone())
            .json(&payload)
            .send()
            .await;

        match result {
            Ok(response) if response.status().is_success() => true,
            Ok(response) => {
                warn!(
                    target: "pdf_translator_core::telemetry",
                    status = response.status().as_u16(),
                    endpoint = self.endpoint.as_str(),
                    "OTLP trace export returned non-success HTTP status"
                );
                false
            }
            Err(error) => {
                warn!(
                    target: "pdf_translator_core::telemetry",
                    endpoint = self.endpoint.as_str(),
                    "OTLP trace export failed: {error}"
                );
                false
            }
        }
    }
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

        OtlpSpan {
            trace_id: format!("{:032x}", self.trace_id),
            span_id: format!("{:016x}", self.span_id),
            parent_span_id: self.parent_span_id.map(|id| format!("{id:016x}")),
            name: self.name,
            kind: SPAN_KIND_INTERNAL,
            start_time_unix_nano: self.start_time_unix_nano.to_string(),
            end_time_unix_nano: self.end_time_unix_nano.to_string(),
            attributes: self.attributes,
            status: OtlpStatus {
                code: STATUS_CODE_UNSET,
            },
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

fn next_nonzero_u64() -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = splitmix64(id_seed().wrapping_add(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)));
    if mixed == 0 { 1 } else { mixed }
}

fn next_span_id() -> u64 {
    next_nonzero_u64()
}

fn next_trace_id() -> u128 {
    let hi = u128::from(next_nonzero_u64());
    let lo = u128::from(next_nonzero_u64());
    let combined = (hi << 64) | lo;
    if combined == 0 { 1 } else { combined }
}

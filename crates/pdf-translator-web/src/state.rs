use std::collections::HashMap;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use axum::http::StatusCode;
use futures::future::join_all;
use futures::stream::{self, StreamExt};
use pdf_translator_core::{
    AppConfig, DEFAULT_SOURCE_LANG, DEFAULT_TARGET_LANG, FontRegistry, Lang, LanguageOption,
    NormalizedRgb, PageIndex, PageOutcome, PdfDocument, PdfTranslator, PooledHttpClient,
    TranslateMode, TranslationCache, TranslationSource, Translator,
};
use serde::Deserialize;
use thiserror::Error;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use tracing::{Instrument, debug, error, info_span, warn};

use crate::helpers::{RenderScale, RouteResult, SessionId};
use crate::page_store::{
    OutputBudget, PageFs, PageStore, PendingCommit, PublishedPage, RealPageFs,
    SessionSlotReservation, SessionSlots, SourceBudget, SourceReservation, StageError, StoredPage,
    WrittenStagedPage,
};
use crate::render_cache::RenderCacheHandle;

pub const MAX_SESSIONS: usize = 16;
pub const MAX_RETAINED_SOURCE_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_RETAINED_TRANSLATED_BYTES: usize = 512 * 1024 * 1024;
pub const DEFAULT_TRANSLATE_CONCURRENCY: usize = 4;
pub const DEFAULT_RENDER_CONCURRENCY: usize = 2;
pub const DEFAULT_UPLOAD_CONCURRENCY: usize = 4;
pub const DEFAULT_RENDER_CACHE_BYTES: u64 = 64 * 1024 * 1024;
pub const SESSION_COMMAND_CAPACITY: usize = 256;
const INTERNAL_COMMAND_CAPACITY: usize = 1024;
const REGISTRY_COMMAND_CAPACITY: usize = 64;
const MAX_DROP_FALLBACK_TASKS: usize = 32;
const MAX_SESSION_IDLE_MILLIS: u64 = 3_600_000;

#[derive(Debug, Error)]
pub enum CreateSessionError {
    #[error("session limit reached")]
    SessionLimit,
    #[error("retained source PDF storage limit exceeded")]
    StorageLimit,
    #[error("failed to create page store: {0}")]
    PageStore(#[source] std::io::Error),
    #[error("server is shutting down")]
    ShuttingDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ImageFormatTag {
    Png,
    Webp,
}

impl ImageFormatTag {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Webp => "webp",
        }
    }

    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Webp => "image/webp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RenderCacheKey {
    Original {
        session_id: SessionId,
        page: PageIndex,
        format: ImageFormatTag,
        scale: RenderScale,
    },
    Translated {
        session_id: SessionId,
        page: PageIndex,
        version: NonZeroU64,
        format: ImageFormatTag,
        scale: RenderScale,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobState {
    Idle,
    Running {
        completed: usize,
        total: usize,
    },
    Succeeded {
        completed: usize,
        total: usize,
    },
    Failed {
        completed: usize,
        total: usize,
        error: String,
    },
    Cancelled {
        completed: usize,
        total: usize,
    },
}

impl JobState {
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub const fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded { .. } | Self::Failed { .. } | Self::Cancelled { .. }
        )
    }

    pub const fn completed(&self) -> usize {
        match self {
            Self::Idle => 0,
            Self::Running { completed, .. }
            | Self::Succeeded { completed, .. }
            | Self::Failed { completed, .. }
            | Self::Cancelled { completed, .. } => *completed,
        }
    }

    pub const fn total(&self) -> usize {
        match self {
            Self::Idle => 0,
            Self::Running { total, .. }
            | Self::Succeeded { total, .. }
            | Self::Failed { total, .. }
            | Self::Cancelled { total, .. } => *total,
        }
    }
}

fn transition_job(tx: &watch::Sender<JobState>, next: JobState) -> bool {
    tx.send_if_modified(|current| {
        if current.is_terminal() {
            return false;
        }
        *current = next;
        true
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub enum ViewMode {
    #[default]
    #[serde(rename = "both")]
    Both,
    #[serde(rename = "translated")]
    TranslatedOnly,
}

impl ViewMode {
    pub const fn viewer_class(self) -> &'static str {
        match self {
            Self::Both => "viewer",
            Self::TranslatedOnly => "viewer single",
        }
    }

    pub const fn is_translated_only(self) -> bool {
        matches!(self, Self::TranslatedOnly)
    }

    pub fn from_query(value: Option<&str>, default: Self) -> RouteResult<Self> {
        match value {
            Some("both") => Ok(Self::Both),
            Some("translated") => Ok(Self::TranslatedOnly),
            Some(_) => Err((StatusCode::BAD_REQUEST, "Invalid view mode".to_string())),
            None => Ok(default),
        }
    }

    pub const fn query_value(self) -> &'static str {
        match self {
            Self::Both => "both",
            Self::TranslatedOnly => "translated",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AutoTranslateState {
    #[default]
    Disabled,
    Enabled,
}

impl AutoTranslateState {
    pub const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }

    #[must_use]
    pub const fn toggled(self) -> Self {
        match self {
            Self::Disabled => Self::Enabled,
            Self::Enabled => Self::Disabled,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSettings {
    pub source_lang: Lang,
    pub target_lang: Lang,
    pub text_color: NormalizedRgb,
    pub view_mode: ViewMode,
    pub auto_translate: AutoTranslateState,
}

impl SessionSettings {
    pub fn current_source(&self) -> &str {
        self.source_lang.as_str()
    }

    pub fn current_target(&self) -> &str {
        self.target_lang.as_str()
    }

    pub fn current_color(&self) -> &'static str {
        self.text_color.preset_name().unwrap_or("darkred")
    }
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            source_lang: Lang::new(DEFAULT_SOURCE_LANG),
            target_lang: Lang::new(DEFAULT_TARGET_LANG),
            text_color: NormalizedRgb::default(),
            view_mode: ViewMode::default(),
            auto_translate: AutoTranslateState::Disabled,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SettingsUpdate {
    pub source_lang: Option<Lang>,
    pub target_lang: Option<Lang>,
    pub text_color: Option<NormalizedRgb>,
}

pub trait TranslatorFactory: Send + Sync + 'static {
    fn build(
        &self,
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<PdfTranslator>;
}

struct PooledOpenAiFactory {
    http_client: PooledHttpClient,
}

impl TranslatorFactory for PooledOpenAiFactory {
    fn build(
        &self,
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<PdfTranslator> {
        PdfTranslator::with_pooled_client_cache_and_registry(
            &self.http_client,
            config,
            cache,
            font_registry,
        )
        .map_err(|error| anyhow::anyhow!("Failed to create translator: {error}"))
    }
}

struct CustomTranslatorFactory {
    translator: Arc<dyn Translator>,
}

impl TranslatorFactory for CustomTranslatorFactory {
    fn build(
        &self,
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<PdfTranslator> {
        PdfTranslator::with_translator_and_cache(
            Arc::clone(&self.translator),
            cache,
            config,
            font_registry,
        )
        .map_err(|error| anyhow::anyhow!("Failed to create translator: {error}"))
    }
}

pub struct AppStateOptions {
    pub max_sessions: usize,
    pub max_source_bytes: usize,
    pub max_output_bytes: usize,
    pub translate_concurrency: usize,
    pub render_concurrency: usize,
    pub upload_concurrency: usize,
    pub render_cache_bytes: u64,
    pub session_idle_limit: Duration,
    pub session_command_capacity: usize,
    pub page_fs: Arc<dyn PageFs>,
    pub translator: Option<Arc<dyn Translator>>,
}

impl Default for AppStateOptions {
    fn default() -> Self {
        Self {
            max_sessions: MAX_SESSIONS,
            max_source_bytes: MAX_RETAINED_SOURCE_BYTES,
            max_output_bytes: MAX_RETAINED_TRANSLATED_BYTES,
            translate_concurrency: DEFAULT_TRANSLATE_CONCURRENCY,
            render_concurrency: DEFAULT_RENDER_CONCURRENCY,
            upload_concurrency: DEFAULT_UPLOAD_CONCURRENCY,
            render_cache_bytes: DEFAULT_RENDER_CACHE_BYTES,
            session_idle_limit: Duration::from_millis(MAX_SESSION_IDLE_MILLIS),
            session_command_capacity: SESSION_COMMAND_CAPACITY,
            page_fs: Arc::new(RealPageFs::new()),
            translator: None,
        }
    }
}

#[derive(Clone)]
struct ActorServices {
    config: AppConfig,
    cache: TranslationCache,
    font_registry: FontRegistry,
    translator_factory: Arc<dyn TranslatorFactory>,
    output_budget: Arc<OutputBudget>,
    translate_semaphore: Arc<Semaphore>,
    translate_concurrency: usize,
}

impl ActorServices {
    fn create_translator(&self, settings: &SessionSettings) -> Result<PdfTranslator> {
        let mut config = self.config.clone();
        config.source_lang = settings.source_lang.clone();
        config.target_lang = settings.target_lang.clone();
        config.text_color = settings.text_color;
        self.translator_factory
            .build(config, self.cache.clone(), self.font_registry.clone())
    }
}

#[derive(Clone, Debug)]
pub struct SessionViewSnapshot {
    pub original_filename: String,
    pub page_count: usize,
    pub page_version: Option<NonZeroU64>,
    pub has_any_translations: bool,
    pub settings: SessionSettings,
    pub settings_generation: u64,
}

pub struct DownloadSnapshot {
    pub page_snapshots: Vec<Arc<StoredPage>>,
    pub page_count: usize,
    pub original_filename: String,
}

#[derive(Clone, Debug)]
pub struct SessionDiagnostics {
    pub settings_generation: u64,
    pub in_flight_pages: usize,
    pub active_waiters: usize,
    pub batch_state: Option<JobState>,
    pub stored_pages: Vec<(usize, u64, usize)>,
    pub dir_path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranslatePageOutcome {
    Published {
        version: NonZeroU64,
        from_cache: bool,
    },
    Failed {
        message: String,
        previous_version: Option<NonZeroU64>,
    },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TranslatePageError {
    #[error("session not found")]
    SessionGone,
    #[error("this page is already being translated")]
    Conflict,
    #[error("translation was superseded by updated settings")]
    Superseded,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StartBatchError {
    #[error("session not found")]
    SessionGone,
    #[error("a batch translation is already active")]
    AlreadyActive,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum BatchSubscribeError {
    #[error("session not found")]
    SessionGone,
    #[error("no active job")]
    NoActiveJob,
}

#[derive(Clone, Debug)]
enum PageWorkOutcome {
    Published {
        version: NonZeroU64,
        from_cache: bool,
    },
    Failed {
        message: String,
        previous_version: Option<NonZeroU64>,
    },
    Superseded,
}

#[derive(Clone, Copy, Debug)]
enum PageRequestMode {
    Interactive { force: bool },
    Batch { generation: u64 },
}

enum PageRequestReply {
    AlreadyTranslated {
        version: NonZeroU64,
    },
    Waiting {
        rx: watch::Receiver<Option<PageWorkOutcome>>,
        guard: WaiterGuard,
    },
    Conflict,
    Superseded,
}

enum PrepareCommitReply {
    Ready(PendingCommit),
    Stale(WrittenStagedPage),
}

enum SessionCommand {
    ViewSnapshot {
        page: PageIndex,
        reply: oneshot::Sender<SessionViewSnapshot>,
    },
    PageSnapshot {
        page: PageIndex,
        reply: oneshot::Sender<Option<Arc<StoredPage>>>,
    },
    DownloadSnapshot {
        reply: oneshot::Sender<DownloadSnapshot>,
    },
    UpdateSettings {
        update: SettingsUpdate,
        reply: oneshot::Sender<bool>,
    },
    SetViewMode {
        page: PageIndex,
        mode: ViewMode,
        reply: oneshot::Sender<SessionViewSnapshot>,
    },
    ToggleAutoTranslate {
        reply: oneshot::Sender<AutoTranslateState>,
    },
    RequestPage {
        page: PageIndex,
        mode: PageRequestMode,
        span: tracing::Span,
        reply: oneshot::Sender<PageRequestReply>,
    },
    PrefetchPage {
        page: PageIndex,
        span: tracing::Span,
    },
    StartBatch {
        span: tracing::Span,
        reply: oneshot::Sender<std::result::Result<usize, StartBatchError>>,
    },
    SubscribeBatch {
        reply: oneshot::Sender<Option<(watch::Receiver<JobState>, usize)>>,
    },
    TryEvictIfIdle {
        idle_limit: Duration,
        reply: oneshot::Sender<bool>,
    },
    Diagnostics {
        reply: oneshot::Sender<SessionDiagnostics>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

enum InternalCommand {
    DropWaiter {
        page: PageIndex,
        generation: u64,
        worker_id: u64,
    },
    PrepareCommit {
        page: PageIndex,
        generation: u64,
        worker_id: u64,
        staged: WrittenStagedPage,
        reply: oneshot::Sender<std::io::Result<PrepareCommitReply>>,
    },
    CompleteCommit {
        page: PageIndex,
        generation: u64,
        worker_id: u64,
        published: PublishedPage,
        from_cache: bool,
    },
    WorkerFailed {
        page: PageIndex,
        generation: u64,
        worker_id: u64,
        message: String,
    },
    BatchFinished {
        batch_id: u64,
    },
}

#[derive(Clone)]
struct InternalSender {
    tx: mpsc::Sender<InternalCommand>,
    fallback_permits: Arc<Semaphore>,
}

impl InternalSender {
    fn new(tx: mpsc::Sender<InternalCommand>) -> Self {
        Self {
            tx,
            fallback_permits: Arc::new(Semaphore::new(MAX_DROP_FALLBACK_TASKS)),
        }
    }

    async fn send(&self, command: InternalCommand) -> std::result::Result<(), ()> {
        self.tx.send(command).await.map_err(|_| ())
    }

    fn send_from_drop(&self, command: InternalCommand) {
        match self.tx.try_send(command) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
            Err(mpsc::error::TrySendError::Full(command)) => {
                // Bound fallback tasks strictly so saturated internal queues can never
                // spawn unbounded background tasks.
                if let Ok(permit) = Arc::clone(&self.fallback_permits).try_acquire_owned()
                    && let Ok(handle) = tokio::runtime::Handle::try_current()
                {
                    let tx = self.tx.clone();
                    handle.spawn(async move {
                        let _permit = permit;
                        let _ = tx.send(command).await;
                    });
                } else {
                    warn!("Session internal drop queue saturated; unable to schedule fallback");
                }
            }
        }
    }
}

struct WaiterGuard {
    internal_tx: InternalSender,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    armed: bool,
}

impl WaiterGuard {
    const fn new(
        internal_tx: InternalSender,
        page: PageIndex,
        generation: u64,
        worker_id: u64,
    ) -> Self {
        Self {
            internal_tx,
            page,
            generation,
            worker_id,
            armed: true,
        }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if self.armed {
            self.internal_tx
                .send_from_drop(InternalCommand::DropWaiter {
                    page: self.page,
                    generation: self.generation,
                    worker_id: self.worker_id,
                });
        }
    }
}

struct WorkerFinishGuard {
    internal_tx: InternalSender,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    armed: bool,
}

impl WorkerFinishGuard {
    const fn new(
        internal_tx: InternalSender,
        page: PageIndex,
        generation: u64,
        worker_id: u64,
    ) -> Self {
        Self {
            internal_tx,
            page,
            generation,
            worker_id,
            armed: true,
        }
    }

    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for WorkerFinishGuard {
    fn drop(&mut self) {
        if self.armed {
            self.internal_tx
                .send_from_drop(InternalCommand::WorkerFailed {
                    page: self.page,
                    generation: self.generation,
                    worker_id: self.worker_id,
                    message: "Translation worker stopped unexpectedly; please retry".to_string(),
                });
        }
    }
}

struct BatchFinishGuard {
    session_id: SessionId,
    batch_id: u64,
    state_tx: watch::Sender<JobState>,
    internal_tx: InternalSender,
}

impl Drop for BatchFinishGuard {
    fn drop(&mut self) {
        let snapshot = self.state_tx.borrow().clone();
        if snapshot.is_active() {
            let transitioned = transition_job(
                &self.state_tx,
                JobState::Failed {
                    completed: snapshot.completed(),
                    total: snapshot.total(),
                    error: "Batch translation stopped unexpectedly; please retry".to_string(),
                },
            );
            if transitioned {
                error!(
                    session_id = %self.session_id,
                    "batch translation worker terminated before finishing; job marked failed"
                );
            }
        }
        self.internal_tx
            .send_from_drop(InternalCommand::BatchFinished {
                batch_id: self.batch_id,
            });
    }
}

#[derive(Clone, Copy, Debug)]
enum WorkerKind {
    Prefetch,
    Interactive { force: bool, waiters: NonZeroUsize },
}

impl WorkerKind {
    const fn is_prefetch(self) -> bool {
        matches!(self, Self::Prefetch)
    }

    const fn is_force(self) -> bool {
        matches!(self, Self::Interactive { force: true, .. })
    }

    const fn waiter_count(self) -> usize {
        match self {
            Self::Prefetch => 0,
            Self::Interactive { waiters, .. } => waiters.get(),
        }
    }
}

struct InFlightPage {
    worker_id: u64,
    generation: u64,
    kind: WorkerKind,
    outcome_tx: watch::Sender<Option<PageWorkOutcome>>,
    abort_handle: AbortHandle,
}

struct BatchHandle {
    batch_id: u64,
    state_tx: watch::Sender<JobState>,
    state_rx: watch::Receiver<JobState>,
    abort_handle: AbortHandle,
}

impl BatchHandle {
    fn is_active(&self) -> bool {
        self.state_rx.borrow().is_active()
    }
}

struct SessionResources {
    _slot: SessionSlotReservation,
    _source_reservation: SourceReservation,
}

struct SessionActor {
    id: SessionId,
    document: PdfDocument,
    original_filename: String,
    page_store: PageStore,
    settings: SessionSettings,
    settings_generation: u64,
    cached_translator: Option<Arc<PdfTranslator>>,
    last_activity: Instant,
    in_flight: HashMap<PageIndex, InFlightPage>,
    next_worker_id: u64,
    next_batch_id: u64,
    batch: Option<BatchHandle>,
    services: ActorServices,
    cmd_tx: mpsc::Sender<SessionCommand>,
    internal_tx: InternalSender,
    quiescent_tx: watch::Sender<bool>,
}

impl SessionActor {
    async fn run(
        mut self,
        resources: SessionResources,
        mut cmd_rx: mpsc::Receiver<SessionCommand>,
        mut internal_rx: mpsc::Receiver<InternalCommand>,
    ) {
        let mut shutdown_reply: Option<oneshot::Sender<()>> = None;
        let mut evict_reply: Option<oneshot::Sender<bool>> = None;

        loop {
            // Drain internal worker/drop signals ahead of external HTTP commands so
            // cancellation and commit completion are never starved under load.
            tokio::select! {
                biased;
                Some(internal) = internal_rx.recv() => {
                    self.handle_internal(internal);
                }
                maybe_cmd = cmd_rx.recv() => {
                    let Some(command) = maybe_cmd else {
                        break;
                    };
                    match command {
                        SessionCommand::TryEvictIfIdle { idle_limit, reply } => {
                            if self.last_activity.elapsed() >= idle_limit && !self.has_active_work() {
                                evict_reply = Some(reply);
                                break;
                            }
                            let _ = reply.send(false);
                        }
                        SessionCommand::Shutdown { reply } => {
                            shutdown_reply = Some(reply);
                            break;
                        }
                        other => self.handle_external(other),
                    }
                }
            }
        }

        self.shutdown_internal();
        // Release slot and source byte budgets before replying to eviction/shutdown.
        drop(resources);
        if let Some(reply) = evict_reply {
            let _ = reply.send(true);
        }
        if let Some(reply) = shutdown_reply {
            let _ = reply.send(());
        }
    }

    fn update_quiescence(&self) {
        let quiescent =
            self.in_flight.is_empty() && !self.batch.as_ref().is_some_and(BatchHandle::is_active);
        let _ = self.quiescent_tx.send_if_modified(|current| {
            if *current == quiescent {
                false
            } else {
                *current = quiescent;
                true
            }
        });
    }

    fn handle_internal(&mut self, command: InternalCommand) {
        match command {
            InternalCommand::DropWaiter {
                page,
                generation,
                worker_id,
            } => {
                self.drop_waiter(page, generation, worker_id);
            }
            InternalCommand::PrepareCommit {
                page,
                generation,
                worker_id,
                staged,
                reply,
            } => {
                let is_current = self.settings_generation == generation
                    && self
                        .in_flight
                        .get(&page)
                        .is_some_and(|entry| entry.worker_id == worker_id);
                let response = if is_current {
                    self.page_store
                        .prepare_commit(staged)
                        .map(PrepareCommitReply::Ready)
                } else {
                    Ok(PrepareCommitReply::Stale(staged))
                };
                let _ = reply.send(response);
            }
            InternalCommand::CompleteCommit {
                page,
                generation,
                worker_id,
                published,
                from_cache,
            } => {
                let is_current = self.settings_generation == generation
                    && self
                        .in_flight
                        .get(&page)
                        .is_some_and(|entry| entry.worker_id == worker_id);
                if !is_current {
                    drop(published);
                    return;
                }
                let outcome = match self.page_store.install_published(published) {
                    Ok(stored) => PageWorkOutcome::Published {
                        version: stored.version(),
                        from_cache,
                    },
                    Err(error) => {
                        error!(
                            session_id = %self.id,
                            page = page.as_usize(),
                            "Failed to install translated page: {error}"
                        );
                        PageWorkOutcome::Failed {
                            message: "Failed to install translated page".to_string(),
                            previous_version: self.page_store.version(page),
                        }
                    }
                };
                if let Some(entry) = self.in_flight.remove(&page) {
                    let _ = entry.outcome_tx.send(Some(outcome));
                }
                self.update_quiescence();
            }
            InternalCommand::WorkerFailed {
                page,
                generation,
                worker_id,
                message,
            } => {
                let matches = self.settings_generation == generation
                    && self
                        .in_flight
                        .get(&page)
                        .is_some_and(|entry| entry.worker_id == worker_id);
                if matches && let Some(entry) = self.in_flight.remove(&page) {
                    let previous_version = self.page_store.version(page);
                    let _ = entry.outcome_tx.send(Some(PageWorkOutcome::Failed {
                        message,
                        previous_version,
                    }));
                }
                self.update_quiescence();
            }
            InternalCommand::BatchFinished { batch_id } => {
                if let Some(batch) = &self.batch
                    && batch.batch_id == batch_id
                {
                    self.update_quiescence();
                }
            }
        }
    }

    fn handle_external(&mut self, command: SessionCommand) {
        match command {
            SessionCommand::ViewSnapshot { page, reply } => {
                self.touch_activity();
                let _ = reply.send(self.view_snapshot_for(page));
            }
            SessionCommand::PageSnapshot { page, reply } => {
                self.touch_activity();
                let _ = reply.send(self.page_store.page_snapshot(page));
            }
            SessionCommand::DownloadSnapshot { reply } => {
                self.touch_activity();
                let _ = reply.send(DownloadSnapshot {
                    page_snapshots: self.page_store.all_page_snapshots(),
                    page_count: self.document.page_count(),
                    original_filename: self.original_filename.clone(),
                });
            }
            SessionCommand::UpdateSettings { update, reply } => {
                self.touch_activity();
                let changed = self.apply_settings(update);
                let _ = reply.send(changed);
            }
            SessionCommand::SetViewMode { page, mode, reply } => {
                self.touch_activity();
                self.settings.view_mode = mode;
                let _ = reply.send(self.view_snapshot_for(page));
            }
            SessionCommand::ToggleAutoTranslate { reply } => {
                self.touch_activity();
                self.settings.auto_translate = self.settings.auto_translate.toggled();
                let _ = reply.send(self.settings.auto_translate);
            }
            SessionCommand::RequestPage {
                page,
                mode,
                span,
                reply,
            } => {
                self.touch_activity();
                self.handle_request_page(page, mode, span, reply);
            }
            SessionCommand::PrefetchPage { page, span } => {
                self.handle_prefetch_page(page, span);
            }
            SessionCommand::StartBatch { span, reply } => {
                self.touch_activity();
                let _ = reply.send(self.start_batch(span));
            }
            SessionCommand::SubscribeBatch { reply } => {
                self.touch_activity();
                let response = self
                    .batch
                    .as_ref()
                    .map(|batch| (batch.state_rx.clone(), self.document.page_count()));
                let _ = reply.send(response);
            }
            SessionCommand::Diagnostics { reply } => {
                let active_waiters = self
                    .in_flight
                    .values()
                    .map(|entry| entry.kind.waiter_count())
                    .sum();
                let stored_pages = self
                    .page_store
                    .all_page_snapshots()
                    .into_iter()
                    .map(|stored| {
                        (
                            stored.page().as_usize(),
                            stored.version().get(),
                            stored.bytes(),
                        )
                    })
                    .collect();
                let _ = reply.send(SessionDiagnostics {
                    settings_generation: self.settings_generation,
                    in_flight_pages: self.in_flight.len(),
                    active_waiters,
                    batch_state: self
                        .batch
                        .as_ref()
                        .map(|batch| batch.state_rx.borrow().clone()),
                    stored_pages,
                    dir_path: self.page_store.dir_path().to_path_buf(),
                });
            }
            SessionCommand::TryEvictIfIdle { .. } | SessionCommand::Shutdown { .. } => {
                debug_assert!(false, "handled in run loop");
            }
        }
    }

    fn view_snapshot_for(&self, page: PageIndex) -> SessionViewSnapshot {
        SessionViewSnapshot {
            original_filename: self.original_filename.clone(),
            page_count: self.document.page_count(),
            page_version: self.page_store.version(page),
            has_any_translations: !self.page_store.is_empty(),
            settings: self.settings.clone(),
            settings_generation: self.settings_generation,
        }
    }

    fn touch_activity(&mut self) {
        self.last_activity = Instant::now();
    }

    fn has_active_work(&self) -> bool {
        self.batch.as_ref().is_some_and(BatchHandle::is_active)
            || self
                .in_flight
                .values()
                .any(|entry| matches!(entry.kind, WorkerKind::Interactive { .. }))
    }

    fn get_or_build_translator(&mut self) -> std::result::Result<Arc<PdfTranslator>, String> {
        if let Some(cached) = &self.cached_translator {
            return Ok(Arc::clone(cached));
        }
        let translator = self
            .services
            .create_translator(&self.settings)
            .map(Arc::new)
            .map_err(|error| error.to_string())?;
        self.cached_translator = Some(Arc::clone(&translator));
        Ok(translator)
    }

    fn apply_settings(&mut self, update: SettingsUpdate) -> bool {
        let changed = update
            .source_lang
            .as_ref()
            .is_some_and(|value| value != &self.settings.source_lang)
            || update
                .target_lang
                .as_ref()
                .is_some_and(|value| value != &self.settings.target_lang)
            || update
                .text_color
                .is_some_and(|value| value != self.settings.text_color);
        if !changed {
            return false;
        }
        if let Some(source) = update.source_lang {
            self.settings.source_lang = source;
        }
        if let Some(target) = update.target_lang {
            self.settings.target_lang = target;
        }
        if let Some(color) = update.text_color {
            self.settings.text_color = color;
        }
        self.invalidate_translations();
        true
    }

    fn invalidate_translations(&mut self) {
        self.settings_generation = self.settings_generation.wrapping_add(1);
        self.cached_translator = None;
        self.page_store.clear();
        for (_, entry) in self.in_flight.drain() {
            entry.abort_handle.abort();
            let _ = entry.outcome_tx.send(Some(PageWorkOutcome::Superseded));
        }
        if let Some(batch) = self.batch.take() {
            let current = batch.state_rx.borrow().clone();
            if current.is_active() {
                // Transition to terminal Cancelled before aborting so the
                // batch drop guard does not reclassify it as Failed.
                transition_job(
                    &batch.state_tx,
                    JobState::Cancelled {
                        completed: current.completed(),
                        total: current.total(),
                    },
                );
                batch.abort_handle.abort();
            }
        }
        self.update_quiescence();
    }

    fn shutdown_internal(&mut self) {
        for (_, entry) in self.in_flight.drain() {
            entry.abort_handle.abort();
            let _ = entry.outcome_tx.send(Some(PageWorkOutcome::Superseded));
        }
        if let Some(batch) = self.batch.take() {
            let current = batch.state_rx.borrow().clone();
            if current.is_active() {
                transition_job(
                    &batch.state_tx,
                    JobState::Cancelled {
                        completed: current.completed(),
                        total: current.total(),
                    },
                );
                batch.abort_handle.abort();
            }
        }
        self.page_store.clear();
        self.update_quiescence();
    }

    const fn allocate_worker_id(&mut self) -> u64 {
        self.next_worker_id = self.next_worker_id.wrapping_add(1);
        self.next_worker_id
    }

    const fn allocate_batch_id(&mut self) -> u64 {
        self.next_batch_id = self.next_batch_id.wrapping_add(1);
        self.next_batch_id
    }

    fn handle_request_page(
        &mut self,
        page: PageIndex,
        mode: PageRequestMode,
        span: tracing::Span,
        reply: oneshot::Sender<PageRequestReply>,
    ) {
        let force = match mode {
            PageRequestMode::Interactive { force } => force,
            PageRequestMode::Batch { generation } => {
                if generation != self.settings_generation {
                    let _ = reply.send(PageRequestReply::Superseded);
                    return;
                }
                false
            }
        };

        if !force && let Some(stored) = self.page_store.page_snapshot(page) {
            let _ = reply.send(PageRequestReply::AlreadyTranslated {
                version: stored.version(),
            });
            return;
        }

        if let Some(existing) = self.in_flight.get_mut(&page) {
            if !force || existing.kind.is_force() {
                existing.kind = match existing.kind {
                    WorkerKind::Prefetch => WorkerKind::Interactive {
                        force: false,
                        waiters: NonZeroUsize::MIN,
                    },
                    WorkerKind::Interactive {
                        force: existing_force,
                        waiters,
                    } => WorkerKind::Interactive {
                        force: existing_force,
                        waiters: waiters.saturating_add(1),
                    },
                };
                let rx = existing.outcome_tx.subscribe();
                let generation = existing.generation;
                let worker_id = existing.worker_id;
                // Arm WaiterGuard before sending so dropping the oneshot::Receiver
                // unread still notifies the actor via DropWaiter.
                let guard = WaiterGuard::new(self.internal_tx.clone(), page, generation, worker_id);
                if let Err(PageRequestReply::Waiting { mut guard, .. }) =
                    reply.send(PageRequestReply::Waiting { rx, guard })
                {
                    guard.disarm();
                    self.drop_waiter(page, generation, worker_id);
                }
                return;
            }
            if existing.kind.is_prefetch() {
                if let Some(stale) = self.in_flight.remove(&page) {
                    stale.abort_handle.abort();
                    let _ = stale.outcome_tx.send(Some(PageWorkOutcome::Superseded));
                }
            } else {
                let _ = reply.send(PageRequestReply::Conflict);
                return;
            }
        }

        let (rx, generation, worker_id) = self.spawn_page_worker(
            page,
            WorkerKind::Interactive {
                force,
                waiters: NonZeroUsize::MIN,
            },
            span,
        );
        let guard = WaiterGuard::new(self.internal_tx.clone(), page, generation, worker_id);
        if let Err(PageRequestReply::Waiting { mut guard, .. }) =
            reply.send(PageRequestReply::Waiting { rx, guard })
        {
            guard.disarm();
            self.drop_waiter(page, generation, worker_id);
        }
    }

    fn handle_prefetch_page(&mut self, page: PageIndex, span: tracing::Span) {
        if self.page_store.has_page(page)
            || self.in_flight.contains_key(&page)
            || self.batch.as_ref().is_some_and(BatchHandle::is_active)
        {
            return;
        }
        let _ = self.spawn_page_worker(page, WorkerKind::Prefetch, span);
    }

    fn spawn_page_worker(
        &mut self,
        page: PageIndex,
        kind: WorkerKind,
        parent_span: tracing::Span,
    ) -> (watch::Receiver<Option<PageWorkOutcome>>, u64, u64) {
        let generation = self.settings_generation;
        let worker_id = self.allocate_worker_id();
        let slot = self.page_store.allocate_slot(page);
        let (outcome_tx, outcome_rx) = watch::channel(None);
        let translator = self.get_or_build_translator();

        let internal_tx = self.internal_tx.clone();
        let output_budget = Arc::clone(&self.services.output_budget);
        let translate_semaphore = Arc::clone(&self.services.translate_semaphore);
        let document = self.document.clone();
        let session_id = self.id;

        let handle = tokio::spawn(async move {
            run_page_worker(PageWorkerArgs {
                session_id,
                page,
                generation,
                worker_id,
                kind,
                translator,
                document,
                slot,
                output_budget,
                translate_semaphore,
                internal_tx,
                parent_span,
            })
            .await;
        });

        self.in_flight.insert(
            page,
            InFlightPage {
                worker_id,
                generation,
                kind,
                outcome_tx,
                abort_handle: handle.abort_handle(),
            },
        );
        self.update_quiescence();

        (outcome_rx, generation, worker_id)
    }

    fn drop_waiter(&mut self, page: PageIndex, generation: u64, worker_id: u64) {
        let should_abort = self.in_flight.get_mut(&page).is_some_and(|entry| {
            if entry.generation != generation || entry.worker_id != worker_id {
                return false;
            }
            match &mut entry.kind {
                WorkerKind::Prefetch => false,
                WorkerKind::Interactive { waiters, .. } => NonZeroUsize::new(waiters.get() - 1)
                    .is_none_or(|remaining| {
                        *waiters = remaining;
                        false
                    }),
            }
        });
        if should_abort && let Some(entry) = self.in_flight.remove(&page) {
            debug!(
                session_id = %self.id,
                page = page.as_usize(),
                "aborting unshared page translation after caller disconnect"
            );
            entry.abort_handle.abort();
            let _ = entry.outcome_tx.send(Some(PageWorkOutcome::Superseded));
            self.update_quiescence();
        }
    }

    fn start_batch(
        &mut self,
        parent_span: tracing::Span,
    ) -> std::result::Result<usize, StartBatchError> {
        if self.batch.as_ref().is_some_and(BatchHandle::is_active) {
            return Err(StartBatchError::AlreadyActive);
        }
        let total = self.document.page_count();
        let generation = self.settings_generation;
        let batch_id = self.allocate_batch_id();
        let (state_tx, state_rx) = watch::channel(JobState::Running {
            completed: 0,
            total,
        });

        let batch_tx = state_tx.clone();
        let cmd_tx = self.cmd_tx.clone();
        let internal_tx = self.internal_tx.clone();
        let document = self.document.clone();
        let session_id = self.id;
        let concurrency = self.services.translate_concurrency;

        let handle = tokio::spawn(async move {
            run_batch_worker(BatchWorkerArgs {
                session_id,
                batch_id,
                document,
                generation,
                concurrency,
                cmd_tx,
                internal_tx,
                state_tx: batch_tx,
                parent_span,
            })
            .await;
        });

        self.batch = Some(BatchHandle {
            batch_id,
            state_tx,
            state_rx,
            abort_handle: handle.abort_handle(),
        });
        self.update_quiescence();
        Ok(total)
    }
}

struct PageWorkerArgs {
    session_id: SessionId,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    kind: WorkerKind,
    translator: std::result::Result<Arc<PdfTranslator>, String>,
    document: PdfDocument,
    slot: crate::page_store::StagingSlot,
    output_budget: Arc<OutputBudget>,
    translate_semaphore: Arc<Semaphore>,
    internal_tx: InternalSender,
    parent_span: tracing::Span,
}

async fn run_page_worker(args: PageWorkerArgs) {
    let PageWorkerArgs {
        session_id,
        page,
        generation,
        worker_id,
        kind,
        translator,
        document,
        slot,
        output_budget,
        translate_semaphore,
        internal_tx,
        parent_span,
    } = args;

    let force = kind.is_force();
    let is_prefetch = kind.is_prefetch();
    let span = info_span!(
        parent: &parent_span,
        "web_page_worker",
        %session_id,
        page = page.as_usize(),
        generation,
        force,
        is_prefetch
    );
    drop(parent_span);

    let commit_tx = internal_tx.clone();
    let complete_cmd = async move {
        let mut guard = WorkerFinishGuard::new(internal_tx.clone(), page, generation, worker_id);

        let translator = match translator {
            Ok(translator) => translator,
            Err(error) => {
                report_worker_failure(&internal_tx, &mut guard, page, generation, worker_id, error)
                    .await;
                return None;
            }
        };

        let translated = {
            let Ok(_permit) = translate_semaphore.acquire().await else {
                report_worker_failure(
                    &internal_tx,
                    &mut guard,
                    page,
                    generation,
                    worker_id,
                    "Translation service is shutting down".to_string(),
                )
                .await;
                return None;
            };

            let mode = if is_prefetch {
                TranslateMode::Prefetch
            } else if force {
                TranslateMode::ForceRefresh
            } else {
                TranslateMode::Cached
            };
            let result = translator
                .translate_page_with_mode(&document, page, mode)
                .await;

            match result {
                Ok(page_result) => page_result,
                Err(error) => {
                    if !is_prefetch {
                        error!("Translation failed for page {}: {error}", page.as_usize());
                    }
                    report_worker_failure(
                        &internal_tx,
                        &mut guard,
                        page,
                        generation,
                        worker_id,
                        error.to_string(),
                    )
                    .await;
                    return None;
                }
            }
        };

        let translation_source = match translated.outcome {
            PageOutcome::Translated { source } => source,
            PageOutcome::FallbackOriginal => {
                warn!(
                    session_id = %session_id,
                    page = page.as_usize(),
                    "overlay fell back to untranslated page; surfacing retryable error instead of storing"
                );
                report_worker_failure(
                    &internal_tx,
                    &mut guard,
                    page,
                    generation,
                    worker_id,
                    "Failed to render translation overlay for this page; please retry".to_string(),
                )
                .await;
                return None;
            }
        };

        let written = match slot.stage(&output_budget, translated.pdf_bytes).await {
            Ok(written) => written,
            Err(StageError::StorageLimit) => {
                report_worker_failure(
                    &internal_tx,
                    &mut guard,
                    page,
                    generation,
                    worker_id,
                    StageError::StorageLimit.to_string(),
                )
                .await;
                return None;
            }
            Err(StageError::Io(error)) => {
                error!(
                    session_id = %session_id,
                    page = page.as_usize(),
                    "Failed to stage translated page: {error}"
                );
                report_worker_failure(
                    &internal_tx,
                    &mut guard,
                    page,
                    generation,
                    worker_id,
                    "Failed to store translated page".to_string(),
                )
                .await;
                return None;
            }
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        if internal_tx
            .send(InternalCommand::PrepareCommit {
                page,
                generation,
                worker_id,
                staged: written,
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            guard.disarm();
            return None;
        }

        let pending = match reply_rx.await {
            Ok(Ok(PrepareCommitReply::Ready(pending))) => pending,
            Ok(Ok(PrepareCommitReply::Stale(staged))) => {
                staged.discard().await;
                guard.disarm();
                return None;
            }
            Ok(Err(error)) => {
                error!(
                    session_id = %session_id,
                    page = page.as_usize(),
                    "Failed to prepare page commit: {error}"
                );
                report_worker_failure(
                    &internal_tx,
                    &mut guard,
                    page,
                    generation,
                    worker_id,
                    "Failed to prepare page commit".to_string(),
                )
                .await;
                return None;
            }
            Err(_) => {
                guard.disarm();
                return None;
            }
        };

        let published = match pending.execute().await {
            Ok(published) => published,
            Err(error) => {
                error!(
                    session_id = %session_id,
                    page = page.as_usize(),
                    "Failed to publish translated page: {error}"
                );
                report_worker_failure(
                    &internal_tx,
                    &mut guard,
                    page,
                    generation,
                    worker_id,
                    "Failed to publish translated page".to_string(),
                )
                .await;
                return None;
            }
        };

        guard.disarm();
        if is_prefetch {
            debug!("Prefetch completed for page {}", page.as_usize());
        }
        Some(InternalCommand::CompleteCommit {
            page,
            generation,
            worker_id,
            published,
            from_cache: matches!(translation_source, TranslationSource::Cached),
        })
    }
    .instrument(span)
    .await;

    if let Some(cmd) = complete_cmd {
        let _ = commit_tx.send(cmd).await;
    }
}

async fn report_worker_failure(
    internal_tx: &InternalSender,
    guard: &mut WorkerFinishGuard,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    message: String,
) {
    guard.disarm();
    let _ = internal_tx
        .send(InternalCommand::WorkerFailed {
            page,
            generation,
            worker_id,
            message,
        })
        .await;
}

struct BatchWorkerArgs {
    session_id: SessionId,
    batch_id: u64,
    document: PdfDocument,
    generation: u64,
    concurrency: usize,
    cmd_tx: mpsc::Sender<SessionCommand>,
    internal_tx: InternalSender,
    state_tx: watch::Sender<JobState>,
    parent_span: tracing::Span,
}

enum BatchPageStop {
    Failed { page_num: usize, message: String },
    Cancelled,
}

async fn run_batch_worker(args: BatchWorkerArgs) {
    let BatchWorkerArgs {
        session_id,
        batch_id,
        document,
        generation,
        concurrency,
        cmd_tx,
        internal_tx,
        state_tx,
        parent_span,
    } = args;

    let total = document.page_count();
    let concurrency = concurrency.max(1);
    let span = info_span!(
        parent: &parent_span,
        "web_batch_worker",
        %session_id,
        generation,
        total,
        concurrency
    );

    async move {
        let _guard = BatchFinishGuard {
            session_id,
            batch_id,
            state_tx: state_tx.clone(),
            internal_tx,
        };
        let mut pages = Vec::with_capacity(total);
        for page_num in 0..total {
            let Ok(page) = document.page_index(page_num) else {
                transition_job(
                    &state_tx,
                    JobState::Failed {
                        completed: 0,
                        total,
                        error: format!("Invalid page index {}", page_num + 1),
                    },
                );
                return;
            };
            pages.push(page);
        }

        let batch_span = tracing::Span::current();
        let mut stream = stream::iter(pages)
            .map(|page| {
                let cmd_tx = cmd_tx.clone();
                let state_tx = state_tx.clone();
                let page_span = info_span!(
                    parent: &batch_span,
                    "batch_page_request",
                    page = page.as_usize()
                );
                async move {
                    if state_tx.borrow().is_terminal() {
                        return Err(BatchPageStop::Cancelled);
                    }
                    let (reply_tx, reply_rx) = oneshot::channel();
                    if cmd_tx
                        .send(SessionCommand::RequestPage {
                            page,
                            mode: PageRequestMode::Batch { generation },
                            span: tracing::Span::current(),
                            reply: reply_tx,
                        })
                        .await
                        .is_err()
                    {
                        return Err(BatchPageStop::Cancelled);
                    }

                    match reply_rx.await {
                        Ok(PageRequestReply::AlreadyTranslated { .. }) => Ok(()),
                        Ok(PageRequestReply::Waiting {
                            mut rx,
                            guard: mut waiter_guard,
                        }) => {
                            let outcome = rx
                                .wait_for(Option::is_some)
                                .await
                                .ok()
                                .and_then(|value| value.clone());
                            waiter_guard.disarm();
                            match outcome {
                                Some(PageWorkOutcome::Published { .. }) => Ok(()),
                                Some(PageWorkOutcome::Failed { message, .. }) => {
                                    Err(BatchPageStop::Failed {
                                        page_num: page.as_usize(),
                                        message,
                                    })
                                }
                                Some(PageWorkOutcome::Superseded) | None => {
                                    Err(BatchPageStop::Cancelled)
                                }
                            }
                        }
                        Ok(PageRequestReply::Conflict) => Err(BatchPageStop::Failed {
                            page_num: page.as_usize(),
                            message: "Page is busy; please retry".to_string(),
                        }),
                        Ok(PageRequestReply::Superseded) | Err(_) => Err(BatchPageStop::Cancelled),
                    }
                }
                .instrument(page_span)
            })
            .buffer_unordered(concurrency);

        let mut completed = 0usize;
        while let Some(result) = stream.next().await {
            if state_tx.borrow().is_terminal() {
                drop(stream);
                return;
            }
            match result {
                Ok(()) => {
                    completed += 1;
                    transition_job(&state_tx, JobState::Running { completed, total });
                }
                Err(BatchPageStop::Failed { page_num, message }) => {
                    drop(stream);
                    transition_job(
                        &state_tx,
                        JobState::Failed {
                            completed,
                            total,
                            error: format!("Failed at page {}: {message}", page_num + 1),
                        },
                    );
                    return;
                }
                Err(BatchPageStop::Cancelled) => {
                    drop(stream);
                    transition_job(&state_tx, JobState::Cancelled { completed, total });
                    return;
                }
            }
        }

        transition_job(&state_tx, JobState::Succeeded { completed, total });
    }
    .instrument(span)
    .await;
}

#[derive(Clone)]
pub struct SessionHandle {
    id: SessionId,
    document: PdfDocument,
    cmd_tx: mpsc::Sender<SessionCommand>,
    quiescent_rx: watch::Receiver<bool>,
}

impl SessionHandle {
    pub const fn id(&self) -> SessionId {
        self.id
    }

    pub const fn page_count(&self) -> usize {
        self.document.page_count()
    }

    pub const fn document(&self) -> &PdfDocument {
        &self.document
    }

    pub fn page_index(&self, page: usize) -> pdf_translator_core::Result<PageIndex> {
        self.document.page_index(page)
    }

    pub fn is_quiescent(&self) -> bool {
        *self.quiescent_rx.borrow()
    }

    pub async fn wait_quiescent(&self) {
        let mut rx = self.quiescent_rx.clone();
        let _ = rx.wait_for(|&quiescent| quiescent).await;
    }

    pub async fn view_snapshot(&self, page: PageIndex) -> Option<SessionViewSnapshot> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ViewSnapshot { page, reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn page_snapshot(&self, page: PageIndex) -> Option<Option<Arc<StoredPage>>> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::PageSnapshot { page, reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn download_snapshot(&self) -> Option<DownloadSnapshot> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::DownloadSnapshot { reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn update_settings(&self, update: SettingsUpdate) -> Option<bool> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::UpdateSettings { update, reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn set_view_mode(
        &self,
        page: PageIndex,
        mode: ViewMode,
    ) -> Option<SessionViewSnapshot> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SetViewMode { page, mode, reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn toggle_auto_translate(&self) -> Option<AutoTranslateState> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::ToggleAutoTranslate { reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    pub async fn translate_page(
        &self,
        page: PageIndex,
        force: bool,
    ) -> std::result::Result<TranslatePageOutcome, TranslatePageError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::RequestPage {
                page,
                mode: PageRequestMode::Interactive { force },
                span: tracing::Span::current(),
                reply,
            })
            .await
            .map_err(|_| TranslatePageError::SessionGone)?;

        match rx.await.map_err(|_| TranslatePageError::SessionGone)? {
            PageRequestReply::AlreadyTranslated { version } => {
                Ok(TranslatePageOutcome::Published {
                    version,
                    from_cache: true,
                })
            }
            PageRequestReply::Conflict => Err(TranslatePageError::Conflict),
            PageRequestReply::Superseded => Err(TranslatePageError::Superseded),
            PageRequestReply::Waiting { mut rx, mut guard } => {
                let outcome = rx
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|value| value.clone());
                guard.disarm();
                match outcome {
                    Some(PageWorkOutcome::Published {
                        version,
                        from_cache,
                    }) => Ok(TranslatePageOutcome::Published {
                        version,
                        from_cache,
                    }),
                    Some(PageWorkOutcome::Failed {
                        message,
                        previous_version,
                    }) => Ok(TranslatePageOutcome::Failed {
                        message,
                        previous_version,
                    }),
                    Some(PageWorkOutcome::Superseded) => Err(TranslatePageError::Superseded),
                    None => Err(TranslatePageError::SessionGone),
                }
            }
        }
    }

    pub fn prefetch_page(&self, page: PageIndex) -> bool {
        match self.cmd_tx.try_send(SessionCommand::PrefetchPage {
            page,
            span: tracing::Span::current(),
        }) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                debug!(
                    session_id = %self.id,
                    page = page.as_usize(),
                    "skipping prefetch because session command queue is full"
                );
                true
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    pub async fn start_batch(&self) -> std::result::Result<usize, StartBatchError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::StartBatch {
                span: tracing::Span::current(),
                reply,
            })
            .await
            .map_err(|_| StartBatchError::SessionGone)?;
        rx.await.map_err(|_| StartBatchError::SessionGone)?
    }

    pub async fn subscribe_batch(
        &self,
    ) -> std::result::Result<(watch::Receiver<JobState>, usize), BatchSubscribeError> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::SubscribeBatch { reply })
            .await
            .map_err(|_| BatchSubscribeError::SessionGone)?;
        rx.await
            .map_err(|_| BatchSubscribeError::SessionGone)?
            .ok_or(BatchSubscribeError::NoActiveJob)
    }

    pub async fn diagnostics(&self) -> Option<SessionDiagnostics> {
        let (reply, rx) = oneshot::channel();
        self.cmd_tx
            .send(SessionCommand::Diagnostics { reply })
            .await
            .ok()?;
        rx.await.ok()
    }

    async fn try_evict_if_idle(&self, idle_limit: Duration) -> bool {
        let (reply, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::TryEvictIfIdle { idle_limit, reply })
            .await
            .is_err()
        {
            return true;
        }
        rx.await.unwrap_or(true)
    }

    async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(SessionCommand::Shutdown { reply })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

struct SessionEntry {
    handle: SessionHandle,
    actor_task: JoinHandle<()>,
}

type SessionSnapshotMap = HashMap<SessionId, SessionHandle>;

enum RegistryCommand {
    Insert {
        id: SessionId,
        entry: SessionEntry,
        reply: oneshot::Sender<()>,
    },
    RemoveBatch {
        ids: Vec<SessionId>,
        reply: oneshot::Sender<Vec<JoinHandle<()>>>,
    },
    Shutdown {
        reply: oneshot::Sender<Vec<SessionEntry>>,
    },
}

struct SessionRegistryActor {
    sessions: HashMap<SessionId, SessionEntry>,
    snapshot_tx: watch::Sender<Arc<SessionSnapshotMap>>,
}

impl SessionRegistryActor {
    fn publish_snapshot(&self) {
        let snapshot: SessionSnapshotMap = self
            .sessions
            .iter()
            .map(|(&id, entry)| (id, entry.handle.clone()))
            .collect();
        self.snapshot_tx.send_replace(Arc::new(snapshot));
    }

    async fn run(mut self, mut rx: mpsc::Receiver<RegistryCommand>) {
        while let Some(command) = rx.recv().await {
            match command {
                RegistryCommand::Insert { id, entry, reply } => {
                    self.sessions.insert(id, entry);
                    self.publish_snapshot();
                    let _ = reply.send(());
                }
                RegistryCommand::RemoveBatch { ids, reply } => {
                    let mut removed_tasks = Vec::with_capacity(ids.len());
                    for id in ids {
                        if let Some(entry) = self.sessions.remove(&id) {
                            removed_tasks.push(entry.actor_task);
                        }
                    }
                    if !removed_tasks.is_empty() {
                        self.publish_snapshot();
                    }
                    let _ = reply.send(removed_tasks);
                }
                RegistryCommand::Shutdown { reply } => {
                    let entries: Vec<SessionEntry> =
                        self.sessions.drain().map(|(_, entry)| entry).collect();
                    self.snapshot_tx.send_replace(Arc::new(HashMap::new()));
                    let _ = reply.send(entries);
                    break;
                }
            }
        }
    }
}

pub struct AppState {
    registry_tx: mpsc::Sender<RegistryCommand>,
    sessions_rx: watch::Receiver<Arc<SessionSnapshotMap>>,
    session_slots: Arc<SessionSlots>,
    source_budget: Arc<SourceBudget>,
    output_budget: Arc<OutputBudget>,
    translate_semaphore: Arc<Semaphore>,
    render_semaphore: Arc<Semaphore>,
    upload_semaphore: Arc<Semaphore>,
    translate_concurrency: usize,
    session_command_capacity: usize,
    render_cache: RenderCacheHandle,
    page_fs: Arc<dyn PageFs>,
    translator_factory: Arc<dyn TranslatorFactory>,
    pub config: AppConfig,
    cache: TranslationCache,
    font_registry: FontRegistry,
    pub target_languages: Vec<LanguageOption>,
    session_idle_limit: Duration,
}

impl AppState {
    pub fn with_config(config: AppConfig) -> Result<Self> {
        Self::with_config_and_options(config, AppStateOptions::default())
    }

    pub fn with_config_and_options(config: AppConfig, options: AppStateOptions) -> Result<Self> {
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| anyhow::anyhow!("AppState requires an active Tokio runtime"))?;
        let config = config.normalized();
        let font_registry = FontRegistry::from_config(&config)
            .map_err(|error| anyhow::anyhow!("Failed to validate optional font packs: {error}"))?;
        font_registry
            .validate_target_language(&config.target_lang)
            .map_err(|error| anyhow::anyhow!("Invalid default target language: {error}"))?;
        let target_languages = font_registry.available_target_languages();
        let cache = TranslationCache::new(&config.cache)
            .map_err(|error| anyhow::anyhow!("Failed to initialize translation cache: {error}"))?;

        let translator_factory: Arc<dyn TranslatorFactory> =
            if let Some(translator) = options.translator {
                Arc::new(CustomTranslatorFactory { translator })
            } else {
                let http_client = PooledHttpClient::new().map_err(|error| {
                    anyhow::anyhow!("Failed to initialize shared HTTP client: {error}")
                })?;
                Arc::new(PooledOpenAiFactory { http_client })
            };

        let (registry_tx, registry_rx) = mpsc::channel(REGISTRY_COMMAND_CAPACITY);
        let (snapshot_tx, sessions_rx) = watch::channel(Arc::new(HashMap::new()));
        let registry_actor = SessionRegistryActor {
            sessions: HashMap::new(),
            snapshot_tx,
        };
        runtime.spawn(registry_actor.run(registry_rx));

        let render_cache = {
            let _entered = runtime.enter();
            RenderCacheHandle::spawn(options.render_cache_bytes)
        };
        let translate_concurrency = options.translate_concurrency.max(1);

        Ok(Self {
            registry_tx,
            sessions_rx,
            session_slots: Arc::new(SessionSlots::new(options.max_sessions)),
            source_budget: Arc::new(SourceBudget::new(options.max_source_bytes)),
            output_budget: Arc::new(OutputBudget::new(options.max_output_bytes)),
            translate_semaphore: Arc::new(Semaphore::new(translate_concurrency)),
            render_semaphore: Arc::new(Semaphore::new(options.render_concurrency.max(1))),
            upload_semaphore: Arc::new(Semaphore::new(options.upload_concurrency.max(1))),
            translate_concurrency,
            session_command_capacity: options.session_command_capacity.max(1),
            render_cache,
            page_fs: options.page_fs,
            translator_factory,
            config,
            target_languages,
            font_registry,
            cache,
            session_idle_limit: options.session_idle_limit,
        })
    }

    pub fn try_acquire_session_slot(
        &self,
    ) -> std::result::Result<SessionSlotReservation, CreateSessionError> {
        self.session_slots
            .try_acquire()
            .ok_or(CreateSessionError::SessionLimit)
    }

    pub fn try_reserve_source_bytes(
        &self,
        bytes: usize,
    ) -> std::result::Result<SourceReservation, CreateSessionError> {
        self.source_budget
            .reserve(bytes)
            .ok_or(CreateSessionError::StorageLimit)
    }

    pub async fn create_session(
        &self,
        doc: PdfDocument,
        filename: String,
    ) -> std::result::Result<SessionId, CreateSessionError> {
        let slot = self.try_acquire_session_slot()?;
        let source_reservation = self.try_reserve_source_bytes(doc.bytes().len())?;
        self.create_session_with_reservations(doc, filename, slot, source_reservation)
            .await
    }

    pub async fn create_session_with_reservations(
        &self,
        doc: PdfDocument,
        filename: String,
        slot: SessionSlotReservation,
        source_reservation: SourceReservation,
    ) -> std::result::Result<SessionId, CreateSessionError> {
        let page_store = PageStore::with_fs(Arc::clone(&self.page_fs))
            .await
            .map_err(CreateSessionError::PageStore)?;

        let id = SessionId::new();
        let (cmd_tx, cmd_rx) = mpsc::channel(self.session_command_capacity);
        let (raw_internal_tx, internal_rx) = mpsc::channel(INTERNAL_COMMAND_CAPACITY);
        let internal_tx = InternalSender::new(raw_internal_tx);
        let (quiescent_tx, quiescent_rx) = watch::channel(true);

        let services = ActorServices {
            config: self.config.clone(),
            cache: self.cache.clone(),
            font_registry: self.font_registry.clone(),
            translator_factory: Arc::clone(&self.translator_factory),
            output_budget: Arc::clone(&self.output_budget),
            translate_semaphore: Arc::clone(&self.translate_semaphore),
            translate_concurrency: self.translate_concurrency,
        };
        let settings = SessionSettings {
            source_lang: self.config.source_lang.clone(),
            target_lang: self.config.target_lang.clone(),
            text_color: self.config.text_color,
            view_mode: ViewMode::default(),
            auto_translate: AutoTranslateState::Disabled,
        };
        let handle = SessionHandle {
            id,
            document: doc.clone(),
            cmd_tx: cmd_tx.clone(),
            quiescent_rx,
        };
        let actor = SessionActor {
            id,
            document: doc,
            original_filename: filename,
            page_store,
            settings,
            settings_generation: 0,
            cached_translator: None,
            last_activity: Instant::now(),
            in_flight: HashMap::new(),
            next_worker_id: 0,
            next_batch_id: 0,
            batch: None,
            services,
            cmd_tx,
            internal_tx,
            quiescent_tx,
        };
        let resources = SessionResources {
            _slot: slot,
            _source_reservation: source_reservation,
        };
        let actor_task = tokio::spawn(actor.run(resources, cmd_rx, internal_rx));

        let (reply, rx) = oneshot::channel();
        if self
            .registry_tx
            .send(RegistryCommand::Insert {
                id,
                entry: SessionEntry {
                    handle: handle.clone(),
                    actor_task,
                },
                reply,
            })
            .await
            .is_err()
            || rx.await.is_err()
        {
            handle.shutdown().await;
            return Err(CreateSessionError::ShuttingDown);
        }

        Ok(id)
    }

    pub fn get_session(&self, id: SessionId) -> Option<SessionHandle> {
        self.sessions_rx.borrow().get(&id).cloned()
    }

    pub fn create_translator(&self, settings: &SessionSettings) -> Result<PdfTranslator> {
        let mut config = self.config.clone();
        config.source_lang = settings.source_lang.clone();
        config.target_lang = settings.target_lang.clone();
        config.text_color = settings.text_color;
        self.translator_factory
            .build(config, self.cache.clone(), self.font_registry.clone())
    }

    pub const fn render_semaphore(&self) -> &Arc<Semaphore> {
        &self.render_semaphore
    }

    pub const fn translate_semaphore(&self) -> &Arc<Semaphore> {
        &self.translate_semaphore
    }

    pub const fn upload_semaphore(&self) -> &Arc<Semaphore> {
        &self.upload_semaphore
    }

    pub const fn render_cache(&self) -> &RenderCacheHandle {
        &self.render_cache
    }

    pub const fn page_fs(&self) -> &Arc<dyn PageFs> {
        &self.page_fs
    }

    pub const fn source_budget(&self) -> &Arc<SourceBudget> {
        &self.source_budget
    }

    pub const fn output_budget(&self) -> &Arc<OutputBudget> {
        &self.output_budget
    }

    pub const fn session_slots(&self) -> &Arc<SessionSlots> {
        &self.session_slots
    }

    pub fn active_session_count(&self) -> usize {
        self.sessions_rx.borrow().len()
    }

    pub async fn cleanup_old_sessions(&self) {
        let snapshot: Vec<(SessionId, SessionHandle)> = self
            .sessions_rx
            .borrow()
            .iter()
            .map(|(&id, handle)| (id, handle.clone()))
            .collect();
        if snapshot.is_empty() {
            return;
        }

        let idle_limit = self.session_idle_limit;
        let concurrency = snapshot.len().min(MAX_SESSIONS);
        let evicted_ids: Vec<SessionId> =
            stream::iter(snapshot)
                .map(|(id, handle)| async move {
                    handle.try_evict_if_idle(idle_limit).await.then_some(id)
                })
                .buffer_unordered(concurrency)
                .filter_map(|maybe_id| async move { maybe_id })
                .collect()
                .await;

        if evicted_ids.is_empty() {
            return;
        }

        let (reply, rx) = oneshot::channel();
        if self
            .registry_tx
            .send(RegistryCommand::RemoveBatch {
                ids: evicted_ids,
                reply,
            })
            .await
            .is_ok()
            && let Ok(evicted_tasks) = rx.await
        {
            let _ = join_all(evicted_tasks).await;
        }
    }

    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        let entries = if self
            .registry_tx
            .send(RegistryCommand::Shutdown { reply })
            .await
            .is_ok()
        {
            rx.await.unwrap_or_default()
        } else {
            Vec::new()
        };

        let sessions_fut = join_all(entries.into_iter().map(|entry| async move {
            entry.handle.shutdown().await;
            let _ = entry.actor_task.await;
        }));
        tokio::join!(sessions_fut, self.render_cache.shutdown());
        self.page_fs.drain_cleanups().await;
    }

    pub async fn drain_cleanups(&self) {
        self.page_fs.drain_cleanups().await;
    }
}

//! Lock-free session actor runtime, typed batch job state, and shared
//! application state.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError, RwLock as StdRwLock};
use std::time::Duration;

use anyhow::Result;
use axum::body::Bytes;
use axum::http::StatusCode;
use moka::future::Cache;
use pdf_translator_core::{
    AppConfig, DEFAULT_SOURCE_LANG, DEFAULT_TARGET_LANG, FontRegistry, Lang, LanguageOption,
    NormalizedRgb, OpenAiTranslator, PageIndex, PageOutcome, PdfDocument, PdfTranslator, TextColor,
    TranslationCache, Translator,
};
use thiserror::Error;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time::Instant;
use tracing::{debug, error, info_span, warn};
use uuid::Uuid;

use crate::helpers::RouteResult;
use crate::page_store::{
    OutputBudget, PageFs, PageStore, PendingCommit, PublishedPage, RealPageFs,
    SessionSlotReservation, SessionSlots, SourceBudget, SourceReservation, StageError, StoredPage,
    WrittenStagedPage,
};

pub const MAX_SESSIONS: usize = 16;
pub const MAX_RETAINED_SOURCE_BYTES: usize = 512 * 1024 * 1024;
pub const MAX_RETAINED_TRANSLATED_BYTES: usize = 512 * 1024 * 1024;
pub const DEFAULT_TRANSLATE_CONCURRENCY: usize = 4;
pub const DEFAULT_RENDER_CONCURRENCY: usize = 2;
pub const DEFAULT_RENDER_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const SESSION_COMMAND_CAPACITY: usize = 256;
const MAX_SESSION_IDLE_MILLIS: u64 = 3_600_000;

#[derive(Debug, Error)]
pub enum CreateSessionError {
    #[error("session limit reached")]
    SessionLimit,
    #[error("retained source PDF storage limit exceeded")]
    StorageLimit,
    #[error("failed to create page store: {0}")]
    PageStore(#[source] std::io::Error),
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
        session_id: Uuid,
        page: PageIndex,
        format: ImageFormatTag,
        scale_bits: u32,
    },
    Translated {
        session_id: Uuid,
        page: PageIndex,
        version: u64,
        format: ImageFormatTag,
        scale_bits: u32,
    },
}

/// Algebraic lifecycle state for a session's batch translation job.
///
/// Carried in a per-job `tokio::sync::watch` channel so SSE streams wake on
/// transitions without polling and terminal states can never be overwritten.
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    Both,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionSettings {
    pub source_lang: Lang,
    pub target_lang: Lang,
    pub text_color: NormalizedRgb,
    pub view_mode: ViewMode,
    pub auto_translate: bool,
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
            auto_translate: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SettingsUpdate {
    pub source_lang: Option<Lang>,
    pub target_lang: Option<Lang>,
    pub text_color: Option<NormalizedRgb>,
}

/// Factory constructing [`PdfTranslator`] instances for a session's settings.
///
/// Production uses a shared pooled `reqwest::Client`; tests and DST harnesses
/// can inject deterministic or fault-injecting [`Translator`] backends.
pub trait TranslatorFactory: Send + Sync + 'static {
    fn build(
        &self,
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<PdfTranslator>;
}

struct PooledOpenAiFactory {
    http_client: reqwest::Client,
}

impl TranslatorFactory for PooledOpenAiFactory {
    fn build(
        &self,
        config: AppConfig,
        cache: TranslationCache,
        font_registry: FontRegistry,
    ) -> Result<PdfTranslator> {
        PdfTranslator::with_client_cache_and_registry(
            self.http_client.clone(),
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

/// Configuration overrides for constructing an [`AppState`] in tests or DST.
pub struct AppStateOptions {
    pub max_sessions: usize,
    pub max_source_bytes: usize,
    pub max_output_bytes: usize,
    pub translate_concurrency: usize,
    pub render_concurrency: usize,
    pub render_cache_bytes: u64,
    pub session_idle_limit: Duration,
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
            render_cache_bytes: DEFAULT_RENDER_CACHE_BYTES,
            session_idle_limit: Duration::from_millis(MAX_SESSION_IDLE_MILLIS),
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
}

impl ActorServices {
    fn create_translator(&self, settings: &SessionSettings) -> Result<PdfTranslator> {
        let mut config = self.config.clone();
        config.source_lang = settings.source_lang.clone();
        config.target_lang = settings.target_lang.clone();
        config.text_color = TextColor::from(settings.text_color);
        self.translator_factory
            .build(config, self.cache.clone(), self.font_registry.clone())
    }
}

/// Snapshot of session state returned to viewer/page routes in one actor hop.
#[derive(Clone, Debug)]
pub struct SessionViewSnapshot {
    pub original_filename: String,
    pub page_count: usize,
    pub page_version: Option<u64>,
    pub has_any_translations: bool,
    pub settings: SessionSettings,
    pub settings_generation: u64,
}

/// Snapshot of published pages for assembling a PDF download.
pub struct DownloadSnapshot {
    pub page_snapshots: Vec<Arc<StoredPage>>,
    pub page_count: usize,
    pub original_filename: String,
}

/// Diagnostic snapshot exposed for deterministic simulation invariant checks.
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
        version: u64,
        from_cache: bool,
    },
    Failed {
        message: String,
        previous_version: Option<u64>,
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
        version: u64,
        from_cache: bool,
    },
    Failed {
        message: String,
        previous_version: Option<u64>,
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
        version: u64,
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
    ToggleAutoTranslate {
        reply: oneshot::Sender<bool>,
    },
    RequestPage {
        page: PageIndex,
        mode: PageRequestMode,
        reply: oneshot::Sender<PageRequestReply>,
    },
    PrefetchPage {
        page: PageIndex,
    },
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
    StartBatch {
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

fn send_drop_command(tx: &mpsc::Sender<SessionCommand>, command: SessionCommand) {
    match tx.try_send(command) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
        Err(mpsc::error::TrySendError::Full(command)) => {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let tx = tx.clone();
                handle.spawn(async move {
                    let _ = tx.send(command).await;
                });
            }
        }
    }
}

/// RAII waiter registration tied to an interactive or batch caller's future.
///
/// Dropping the future mid-await (for example via HTMX `hx-sync="#app:abort"`
/// or TCP disconnect) notifies the owning actor to decrement waiters and abort
/// an unshared worker immediately so claims and sessions can never leak.
struct WaiterGuard {
    tx: mpsc::Sender<SessionCommand>,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    armed: bool,
}

impl WaiterGuard {
    const fn new(
        tx: mpsc::Sender<SessionCommand>,
        page: PageIndex,
        generation: u64,
        worker_id: u64,
    ) -> Self {
        Self {
            tx,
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
            send_drop_command(
                &self.tx,
                SessionCommand::DropWaiter {
                    page: self.page,
                    generation: self.generation,
                    worker_id: self.worker_id,
                },
            );
        }
    }
}

struct WorkerFinishGuard {
    tx: mpsc::Sender<SessionCommand>,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    armed: bool,
}

impl WorkerFinishGuard {
    const fn new(
        tx: mpsc::Sender<SessionCommand>,
        page: PageIndex,
        generation: u64,
        worker_id: u64,
    ) -> Self {
        Self {
            tx,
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
            send_drop_command(
                &self.tx,
                SessionCommand::WorkerFailed {
                    page: self.page,
                    generation: self.generation,
                    worker_id: self.worker_id,
                    message: "Translation worker stopped unexpectedly; please retry".to_string(),
                },
            );
        }
    }
}

struct BatchFinishGuard {
    session_id: Uuid,
    state_tx: watch::Sender<JobState>,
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
    }
}

struct InFlightPage {
    worker_id: u64,
    generation: u64,
    force: bool,
    waiters: usize,
    is_prefetch: bool,
    outcome_tx: watch::Sender<Option<PageWorkOutcome>>,
    abort_handle: AbortHandle,
}

struct BatchHandle {
    state_tx: watch::Sender<JobState>,
    state_rx: watch::Receiver<JobState>,
    abort_handle: AbortHandle,
}

impl BatchHandle {
    fn is_active(&self) -> bool {
        self.state_rx.borrow().is_active()
    }
}

struct SessionActor {
    id: Uuid,
    document: PdfDocument,
    original_filename: String,
    page_store: PageStore,
    settings: SessionSettings,
    settings_generation: u64,
    last_activity: Instant,
    in_flight: HashMap<PageIndex, InFlightPage>,
    next_worker_id: u64,
    batch: Option<BatchHandle>,
    slot: Option<SessionSlotReservation>,
    source_reservation: Option<SourceReservation>,
    services: ActorServices,
    self_tx: mpsc::Sender<SessionCommand>,
}

impl SessionActor {
    async fn run(mut self, mut rx: mpsc::Receiver<SessionCommand>) {
        while let Some(command) = rx.recv().await {
            match command {
                SessionCommand::ViewSnapshot { page, reply } => {
                    self.touch_activity();
                    let snapshot = SessionViewSnapshot {
                        original_filename: self.original_filename.clone(),
                        page_count: self.document.page_count(),
                        page_version: self.page_store.version(page),
                        has_any_translations: !self.page_store.is_empty(),
                        settings: self.settings.clone(),
                        settings_generation: self.settings_generation,
                    };
                    let _ = reply.send(snapshot);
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
                SessionCommand::ToggleAutoTranslate { reply } => {
                    self.touch_activity();
                    self.settings.auto_translate = !self.settings.auto_translate;
                    let _ = reply.send(self.settings.auto_translate);
                }
                SessionCommand::RequestPage { page, mode, reply } => {
                    self.touch_activity();
                    self.handle_request_page(page, mode, reply);
                }
                SessionCommand::PrefetchPage { page } => {
                    self.handle_prefetch_page(page);
                }
                SessionCommand::DropWaiter {
                    page,
                    generation,
                    worker_id,
                } => {
                    self.drop_waiter(page, generation, worker_id);
                }
                SessionCommand::PrepareCommit {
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
                SessionCommand::CompleteCommit {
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
                        continue;
                    }
                    let outcome = match self.page_store.install_published(published) {
                        Ok(stored) => PageWorkOutcome::Published {
                            version: stored.version(),
                            from_cache,
                        },
                        Err(error) => PageWorkOutcome::Failed {
                            message: format!("Failed to install translated page: {error}"),
                            previous_version: self.page_store.version(page),
                        },
                    };
                    if let Some(entry) = self.in_flight.remove(&page) {
                        let _ = entry.outcome_tx.send(Some(outcome));
                    }
                }
                SessionCommand::WorkerFailed {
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
                }
                SessionCommand::StartBatch { reply } => {
                    self.touch_activity();
                    let _ = reply.send(self.start_batch());
                }
                SessionCommand::SubscribeBatch { reply } => {
                    self.touch_activity();
                    let response = self
                        .batch
                        .as_ref()
                        .map(|batch| (batch.state_rx.clone(), self.document.page_count()));
                    let _ = reply.send(response);
                }
                SessionCommand::TryEvictIfIdle { idle_limit, reply } => {
                    if self.last_activity.elapsed() >= idle_limit && !self.has_active_work() {
                        self.shutdown_internal();
                        let _ = reply.send(true);
                        break;
                    }
                    let _ = reply.send(false);
                }
                SessionCommand::Diagnostics { reply } => {
                    let active_waiters = self.in_flight.values().map(|entry| entry.waiters).sum();
                    let stored_pages = self
                        .page_store
                        .all_page_snapshots()
                        .into_iter()
                        .map(|stored| (stored.page().as_usize(), stored.version(), stored.bytes()))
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
                SessionCommand::Shutdown { reply } => {
                    self.shutdown_internal();
                    let _ = reply.send(());
                    break;
                }
            }
        }
        self.shutdown_internal();
    }

    fn touch_activity(&mut self) {
        self.last_activity = Instant::now();
    }

    fn has_active_work(&self) -> bool {
        self.batch.as_ref().is_some_and(BatchHandle::is_active)
            || self.in_flight.values().any(|entry| entry.waiters > 0)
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
        // Release slot and source byte budgets before replying to eviction/shutdown.
        self.slot.take();
        self.source_reservation.take();
    }

    const fn allocate_worker_id(&mut self) -> u64 {
        self.next_worker_id = self.next_worker_id.wrapping_add(1);
        self.next_worker_id
    }

    fn handle_request_page(
        &mut self,
        page: PageIndex,
        mode: PageRequestMode,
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
            if !force || existing.force {
                existing.waiters += 1;
                existing.is_prefetch = false;
                let rx = existing.outcome_tx.subscribe();
                let generation = existing.generation;
                let worker_id = existing.worker_id;
                // Arm WaiterGuard before sending so dropping the oneshot::Receiver
                // unread still notifies the actor via DropWaiter.
                let guard = WaiterGuard::new(self.self_tx.clone(), page, generation, worker_id);
                if let Err(PageRequestReply::Waiting { mut guard, .. }) =
                    reply.send(PageRequestReply::Waiting { rx, guard })
                {
                    guard.disarm();
                    self.drop_waiter(page, generation, worker_id);
                }
                return;
            }
            if existing.is_prefetch && existing.waiters == 0 {
                if let Some(stale) = self.in_flight.remove(&page) {
                    stale.abort_handle.abort();
                    let _ = stale.outcome_tx.send(Some(PageWorkOutcome::Superseded));
                }
            } else {
                let _ = reply.send(PageRequestReply::Conflict);
                return;
            }
        }

        let (rx, generation, worker_id) = self.spawn_page_worker(page, force, false);
        let guard = WaiterGuard::new(self.self_tx.clone(), page, generation, worker_id);
        if let Err(PageRequestReply::Waiting { mut guard, .. }) =
            reply.send(PageRequestReply::Waiting { rx, guard })
        {
            guard.disarm();
            self.drop_waiter(page, generation, worker_id);
        }
    }

    fn handle_prefetch_page(&mut self, page: PageIndex) {
        if self.page_store.has_page(page)
            || self.in_flight.contains_key(&page)
            || self.batch.as_ref().is_some_and(BatchHandle::is_active)
        {
            return;
        }
        let _ = self.spawn_page_worker(page, false, true);
    }

    fn spawn_page_worker(
        &mut self,
        page: PageIndex,
        force: bool,
        is_prefetch: bool,
    ) -> (watch::Receiver<Option<PageWorkOutcome>>, u64, u64) {
        let generation = self.settings_generation;
        let worker_id = self.allocate_worker_id();
        let slot = self.page_store.allocate_slot(page);
        let (outcome_tx, outcome_rx) = watch::channel(None);

        let cmd_tx = self.self_tx.clone();
        let services = self.services.clone();
        let settings = self.settings.clone();
        let document = self.document.clone();
        let session_id = self.id;

        let handle = tokio::spawn(async move {
            run_page_worker(PageWorkerArgs {
                session_id,
                page,
                generation,
                worker_id,
                force,
                is_prefetch,
                settings,
                document,
                slot,
                services,
                cmd_tx,
            })
            .await;
        });

        self.in_flight.insert(
            page,
            InFlightPage {
                worker_id,
                generation,
                force,
                waiters: usize::from(!is_prefetch),
                is_prefetch,
                outcome_tx,
                abort_handle: handle.abort_handle(),
            },
        );

        (outcome_rx, generation, worker_id)
    }

    fn drop_waiter(&mut self, page: PageIndex, generation: u64, worker_id: u64) {
        let should_abort = self.in_flight.get_mut(&page).is_some_and(|entry| {
            if entry.generation != generation || entry.worker_id != worker_id {
                return false;
            }
            entry.waiters = entry.waiters.saturating_sub(1);
            entry.waiters == 0 && !entry.is_prefetch
        });
        if should_abort && let Some(entry) = self.in_flight.remove(&page) {
            debug!(
                session_id = %self.id,
                page = page.as_usize(),
                "aborting unshared page translation after caller disconnect"
            );
            entry.abort_handle.abort();
            let _ = entry.outcome_tx.send(Some(PageWorkOutcome::Superseded));
        }
    }

    fn start_batch(&mut self) -> std::result::Result<usize, StartBatchError> {
        if self.batch.as_ref().is_some_and(BatchHandle::is_active) {
            return Err(StartBatchError::AlreadyActive);
        }
        let total = self.document.page_count();
        let generation = self.settings_generation;
        let (state_tx, state_rx) = watch::channel(JobState::Running {
            completed: 0,
            total,
        });

        let batch_tx = state_tx.clone();
        let cmd_tx = self.self_tx.clone();
        let document = self.document.clone();
        let session_id = self.id;

        let handle = tokio::spawn(async move {
            run_batch_worker(session_id, document, generation, cmd_tx, batch_tx).await;
        });

        self.batch = Some(BatchHandle {
            state_tx,
            state_rx,
            abort_handle: handle.abort_handle(),
        });
        Ok(total)
    }
}

struct PageWorkerArgs {
    session_id: Uuid,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    force: bool,
    is_prefetch: bool,
    settings: SessionSettings,
    document: PdfDocument,
    slot: crate::page_store::StagingSlot,
    services: ActorServices,
    cmd_tx: mpsc::Sender<SessionCommand>,
}

async fn run_page_worker(args: PageWorkerArgs) {
    let PageWorkerArgs {
        session_id,
        page,
        generation,
        worker_id,
        force,
        is_prefetch,
        settings,
        document,
        slot,
        services,
        cmd_tx,
    } = args;

    let _span = info_span!(
        "web_page_worker",
        %session_id,
        page = page.as_usize(),
        generation,
        force,
        is_prefetch
    );

    let mut guard = WorkerFinishGuard::new(cmd_tx.clone(), page, generation, worker_id);

    let translator = match services.create_translator(&settings) {
        Ok(translator) => translator,
        Err(error) => {
            report_worker_failure(
                &cmd_tx,
                &mut guard,
                page,
                generation,
                worker_id,
                error.to_string(),
            )
            .await;
            return;
        }
    };

    let translated = {
        let Ok(_permit) = services.translate_semaphore.acquire().await else {
            report_worker_failure(
                &cmd_tx,
                &mut guard,
                page,
                generation,
                worker_id,
                "Translation service is shutting down".to_string(),
            )
            .await;
            return;
        };

        let result = if is_prefetch {
            translator.translate_page_prefetch(&document, page).await
        } else {
            translator
                .translate_page_force(&document, page, force)
                .await
        };

        match result {
            Ok(page_result) => page_result,
            Err(error) => {
                if !is_prefetch {
                    error!("Translation failed for page {}: {error}", page.as_usize());
                }
                report_worker_failure(
                    &cmd_tx,
                    &mut guard,
                    page,
                    generation,
                    worker_id,
                    error.to_string(),
                )
                .await;
                return;
            }
        }
    };

    if translated.outcome == PageOutcome::FallbackOriginal {
        warn!(
            session_id = %session_id,
            page = page.as_usize(),
            "overlay fell back to untranslated page; surfacing retryable error instead of storing"
        );
        report_worker_failure(
            &cmd_tx,
            &mut guard,
            page,
            generation,
            worker_id,
            "Failed to render translation overlay for this page; please retry".to_string(),
        )
        .await;
        return;
    }

    let written = match slot
        .stage(&services.output_budget, translated.pdf_bytes)
        .await
    {
        Ok(written) => written,
        Err(StageError::StorageLimit) => {
            report_worker_failure(
                &cmd_tx,
                &mut guard,
                page,
                generation,
                worker_id,
                StageError::StorageLimit.to_string(),
            )
            .await;
            return;
        }
        Err(StageError::Io(error)) => {
            error!(
                "Failed to durably stage translated page {}: {error}",
                page.as_usize()
            );
            report_worker_failure(
                &cmd_tx,
                &mut guard,
                page,
                generation,
                worker_id,
                format!("Failed to store translated page: {error}"),
            )
            .await;
            return;
        }
    };

    let (reply_tx, reply_rx) = oneshot::channel();
    if cmd_tx
        .send(SessionCommand::PrepareCommit {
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
        return;
    }

    let pending = match reply_rx.await {
        Ok(Ok(PrepareCommitReply::Ready(pending))) => pending,
        Ok(Ok(PrepareCommitReply::Stale(staged))) => {
            staged.discard().await;
            guard.disarm();
            return;
        }
        Ok(Err(error)) => {
            report_worker_failure(
                &cmd_tx,
                &mut guard,
                page,
                generation,
                worker_id,
                format!("Failed to prepare page commit: {error}"),
            )
            .await;
            return;
        }
        Err(_) => {
            guard.disarm();
            return;
        }
    };

    let published = match pending.execute().await {
        Ok(published) => published,
        Err(error) => {
            error!(
                "Failed to publish translated page {}: {error}",
                page.as_usize()
            );
            report_worker_failure(
                &cmd_tx,
                &mut guard,
                page,
                generation,
                worker_id,
                format!("Failed to publish translated page: {error}"),
            )
            .await;
            return;
        }
    };

    guard.disarm();
    let _ = cmd_tx
        .send(SessionCommand::CompleteCommit {
            page,
            generation,
            worker_id,
            published,
            from_cache: translated.from_cache,
        })
        .await;
    if is_prefetch {
        debug!("Prefetch completed for page {}", page.as_usize());
    }
}

async fn report_worker_failure(
    cmd_tx: &mpsc::Sender<SessionCommand>,
    guard: &mut WorkerFinishGuard,
    page: PageIndex,
    generation: u64,
    worker_id: u64,
    message: String,
) {
    guard.disarm();
    let _ = cmd_tx
        .send(SessionCommand::WorkerFailed {
            page,
            generation,
            worker_id,
            message,
        })
        .await;
}

async fn run_batch_worker(
    session_id: Uuid,
    document: PdfDocument,
    generation: u64,
    cmd_tx: mpsc::Sender<SessionCommand>,
    state_tx: watch::Sender<JobState>,
) {
    let _guard = BatchFinishGuard {
        session_id,
        state_tx: state_tx.clone(),
    };
    let total = document.page_count();
    let mut completed = 0usize;

    for page_num in 0..total {
        if state_tx.borrow().is_terminal() {
            return;
        }
        let Ok(page) = document.page_index(page_num) else {
            transition_job(
                &state_tx,
                JobState::Failed {
                    completed,
                    total,
                    error: format!("Invalid page index {}", page_num + 1),
                },
            );
            return;
        };

        let (reply_tx, reply_rx) = oneshot::channel();
        if cmd_tx
            .send(SessionCommand::RequestPage {
                page,
                mode: PageRequestMode::Batch { generation },
                reply: reply_tx,
            })
            .await
            .is_err()
        {
            transition_job(&state_tx, JobState::Cancelled { completed, total });
            return;
        }

        match reply_rx.await {
            Ok(PageRequestReply::AlreadyTranslated { .. }) => {
                completed += 1;
                transition_job(&state_tx, JobState::Running { completed, total });
            }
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
                    Some(PageWorkOutcome::Published { .. }) => {
                        completed += 1;
                        transition_job(&state_tx, JobState::Running { completed, total });
                    }
                    Some(PageWorkOutcome::Failed { message, .. }) => {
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
                    Some(PageWorkOutcome::Superseded) | None => {
                        transition_job(&state_tx, JobState::Cancelled { completed, total });
                        return;
                    }
                }
            }
            Ok(PageRequestReply::Conflict) => {
                transition_job(
                    &state_tx,
                    JobState::Failed {
                        completed,
                        total,
                        error: format!("Page {} is busy; please retry", page_num + 1),
                    },
                );
                return;
            }
            Ok(PageRequestReply::Superseded) | Err(_) => {
                transition_job(&state_tx, JobState::Cancelled { completed, total });
                return;
            }
        }
    }

    transition_job(&state_tx, JobState::Succeeded { completed, total });
}

/// Cheaply cloneable message-passing handle to a running per-session actor.
#[derive(Clone)]
pub struct SessionHandle {
    id: Uuid,
    document: PdfDocument,
    cmd_tx: mpsc::Sender<SessionCommand>,
}

impl SessionHandle {
    pub const fn id(&self) -> Uuid {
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

    pub async fn toggle_auto_translate(&self) -> Option<bool> {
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
        match self.cmd_tx.try_send(SessionCommand::PrefetchPage { page }) {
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
            .send(SessionCommand::StartBatch { reply })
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

pub struct AppState {
    sessions: StdRwLock<HashMap<Uuid, SessionEntry>>,
    session_slots: Arc<SessionSlots>,
    source_budget: Arc<SourceBudget>,
    output_budget: Arc<OutputBudget>,
    translate_semaphore: Arc<Semaphore>,
    render_semaphore: Arc<Semaphore>,
    render_cache: Cache<RenderCacheKey, Bytes>,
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
                let http_client = OpenAiTranslator::build_http_client().map_err(|error| {
                    anyhow::anyhow!("Failed to initialize shared HTTP client: {error}")
                })?;
                Arc::new(PooledOpenAiFactory { http_client })
            };

        let render_cache = Cache::builder()
            .max_capacity(options.render_cache_bytes)
            .weigher(|_key: &RenderCacheKey, value: &Bytes| -> u32 {
                u32::try_from(value.len()).unwrap_or(u32::MAX)
            })
            .build();

        Ok(Self {
            sessions: StdRwLock::new(HashMap::new()),
            session_slots: Arc::new(SessionSlots::new(options.max_sessions)),
            source_budget: Arc::new(SourceBudget::new(options.max_source_bytes)),
            output_budget: Arc::new(OutputBudget::new(options.max_output_bytes)),
            translate_semaphore: Arc::new(Semaphore::new(options.translate_concurrency.max(1))),
            render_semaphore: Arc::new(Semaphore::new(options.render_concurrency.max(1))),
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

    pub async fn create_session(
        &self,
        doc: PdfDocument,
        filename: String,
    ) -> std::result::Result<String, CreateSessionError> {
        let slot = self
            .session_slots
            .try_acquire()
            .ok_or(CreateSessionError::SessionLimit)?;
        let source_reservation = self
            .source_budget
            .reserve(doc.bytes().len())
            .ok_or(CreateSessionError::StorageLimit)?;
        let page_store = PageStore::with_fs(Arc::clone(&self.page_fs))
            .await
            .map_err(CreateSessionError::PageStore)?;

        let id = Uuid::new_v4();
        let (cmd_tx, cmd_rx) = mpsc::channel(SESSION_COMMAND_CAPACITY);
        let services = ActorServices {
            config: self.config.clone(),
            cache: self.cache.clone(),
            font_registry: self.font_registry.clone(),
            translator_factory: Arc::clone(&self.translator_factory),
            output_budget: Arc::clone(&self.output_budget),
            translate_semaphore: Arc::clone(&self.translate_semaphore),
        };
        let settings = SessionSettings {
            source_lang: self.config.source_lang.clone(),
            target_lang: self.config.target_lang.clone(),
            text_color: self.config.text_color.normalized(),
            view_mode: ViewMode::default(),
            auto_translate: false,
        };
        let handle = SessionHandle {
            id,
            document: doc.clone(),
            cmd_tx: cmd_tx.clone(),
        };
        let actor = SessionActor {
            id,
            document: doc,
            original_filename: filename,
            page_store,
            settings,
            settings_generation: 0,
            last_activity: Instant::now(),
            in_flight: HashMap::new(),
            next_worker_id: 0,
            batch: None,
            slot: Some(slot),
            source_reservation: Some(source_reservation),
            services,
            self_tx: cmd_tx,
        };
        let actor_task = tokio::spawn(actor.run(cmd_rx));

        {
            let mut sessions = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            sessions.insert(id, SessionEntry { handle, actor_task });
        }

        Ok(id.to_string())
    }

    pub fn get_session(&self, id: &str) -> Option<SessionHandle> {
        let uuid = Uuid::parse_str(id).ok()?;
        let sessions = self.sessions.read().unwrap_or_else(PoisonError::into_inner);
        sessions.get(&uuid).map(|entry| entry.handle.clone())
    }

    pub fn create_translator(&self, settings: &SessionSettings) -> Result<PdfTranslator> {
        let mut config = self.config.clone();
        config.source_lang = settings.source_lang.clone();
        config.target_lang = settings.target_lang.clone();
        config.text_color = TextColor::from(settings.text_color);
        self.translator_factory
            .build(config, self.cache.clone(), self.font_registry.clone())
    }

    pub const fn render_semaphore(&self) -> &Arc<Semaphore> {
        &self.render_semaphore
    }

    pub const fn translate_semaphore(&self) -> &Arc<Semaphore> {
        &self.translate_semaphore
    }

    pub const fn render_cache(&self) -> &Cache<RenderCacheKey, Bytes> {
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
        self.sessions
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub async fn cleanup_old_sessions(&self) {
        let snapshot: Vec<(Uuid, SessionHandle)> = {
            let sessions = self.sessions.read().unwrap_or_else(PoisonError::into_inner);
            sessions
                .iter()
                .map(|(&id, entry)| (id, entry.handle.clone()))
                .collect()
        };

        let mut evicted_tasks = Vec::new();
        for (id, handle) in snapshot {
            if handle.try_evict_if_idle(self.session_idle_limit).await {
                let removed = {
                    let mut sessions = self
                        .sessions
                        .write()
                        .unwrap_or_else(PoisonError::into_inner);
                    sessions.remove(&id)
                };
                if let Some(entry) = removed {
                    evicted_tasks.push(entry.actor_task);
                }
            }
        }

        for task in evicted_tasks {
            let _ = task.await;
        }
    }

    /// Gracefully shut down every session actor and await pending disk cleanups.
    pub async fn shutdown(&self) {
        let entries: Vec<SessionEntry> = {
            let mut sessions = self
                .sessions
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            sessions.drain().map(|(_, entry)| entry).collect()
        };

        for entry in &entries {
            entry.handle.shutdown().await;
        }
        for entry in entries {
            let _ = entry.actor_task.await;
        }
        self.page_fs.drain_cleanups().await;
    }

    pub async fn drain_cleanups(&self) {
        self.page_fs.drain_cleanups().await;
    }
}

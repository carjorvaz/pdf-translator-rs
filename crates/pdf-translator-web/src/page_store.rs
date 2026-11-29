//! Durable, immutable disk-backed storage for translated PDF pages with
//! linear staging typestates and lock-free byte/slot budgets.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pdf_translator_core::PageIndex;
use tempfile::TempDir;
use thiserror::Error;
use tokio::sync::Notify;
use tracing::{debug, warn};
use uuid::Uuid;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug)]
struct AtomicBudget {
    retained: AtomicUsize,
    limit: usize,
}

impl AtomicBudget {
    const fn new(limit: usize) -> Self {
        Self {
            retained: AtomicUsize::new(0),
            limit,
        }
    }

    fn try_reserve(&self, amount: usize) -> bool {
        self.retained
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |retained| {
                retained
                    .checked_add(amount)
                    .filter(|&total| total <= self.limit)
            })
            .is_ok()
    }

    fn release(&self, amount: usize) {
        self.retained.fetch_sub(amount, Ordering::AcqRel);
    }

    fn retained(&self) -> usize {
        self.retained.load(Ordering::Acquire)
    }

    const fn limit(&self) -> usize {
        self.limit
    }
}

/// Lock-free atomic byte budget guarding total retained translated-page storage.
#[derive(Debug)]
pub struct OutputBudget(AtomicBudget);

impl OutputBudget {
    pub const fn new(limit: usize) -> Self {
        Self(AtomicBudget::new(limit))
    }

    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Option<OutputReservation> {
        self.0.try_reserve(bytes).then(|| OutputReservation {
            budget: Arc::clone(self),
            bytes,
        })
    }

    pub fn retained(&self) -> usize {
        self.0.retained()
    }

    pub const fn limit(&self) -> usize {
        self.0.limit()
    }
}

/// RAII reservation of translated-page bytes in an [`OutputBudget`].
#[derive(Debug)]
pub struct OutputReservation {
    budget: Arc<OutputBudget>,
    bytes: usize,
}

impl OutputReservation {
    pub const fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for OutputReservation {
    fn drop(&mut self) {
        self.budget.0.release(self.bytes);
    }
}

/// Lock-free atomic byte budget guarding total retained uploaded source PDFs.
#[derive(Debug)]
pub struct SourceBudget(AtomicBudget);

impl SourceBudget {
    pub const fn new(limit: usize) -> Self {
        Self(AtomicBudget::new(limit))
    }

    pub fn reserve(self: &Arc<Self>, bytes: usize) -> Option<SourceReservation> {
        self.0.try_reserve(bytes).then(|| SourceReservation {
            budget: Arc::clone(self),
            bytes,
        })
    }

    pub fn retained(&self) -> usize {
        self.0.retained()
    }

    pub const fn limit(&self) -> usize {
        self.0.limit()
    }
}

/// RAII reservation of source PDF bytes in a [`SourceBudget`].
#[derive(Debug)]
pub struct SourceReservation {
    budget: Arc<SourceBudget>,
    bytes: usize,
}

impl SourceReservation {
    pub const fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for SourceReservation {
    fn drop(&mut self) {
        self.budget.0.release(self.bytes);
    }
}

/// Lock-free atomic counter bounding concurrent active sessions.
#[derive(Debug)]
pub struct SessionSlots(AtomicBudget);

impl SessionSlots {
    pub const fn new(limit: usize) -> Self {
        Self(AtomicBudget::new(limit))
    }

    pub fn try_acquire(self: &Arc<Self>) -> Option<SessionSlotReservation> {
        self.0.try_reserve(1).then(|| SessionSlotReservation {
            slots: Arc::clone(self),
        })
    }

    pub fn active(&self) -> usize {
        self.0.retained()
    }

    pub const fn limit(&self) -> usize {
        self.0.limit()
    }
}

/// RAII slot reservation released automatically when a session actor exits.
#[derive(Debug)]
pub struct SessionSlotReservation {
    slots: Arc<SessionSlots>,
}

impl Drop for SessionSlotReservation {
    fn drop(&mut self) {
        self.slots.0.release(1);
    }
}

/// Lock-free tracker for offloaded background filesystem cleanup tasks.
#[derive(Debug, Default)]
pub struct CleanupTracker {
    pending: AtomicUsize,
    drained: Notify,
}

impl CleanupTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn begin(&self) {
        self.pending.fetch_add(1, Ordering::AcqRel);
    }

    fn finish(&self) {
        if self.pending.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.drained.notify_waiters();
        }
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    pub async fn drain(&self) {
        loop {
            let notified = self.drained.notified();
            if self.pending.load(Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

struct CleanupGuard {
    cleanups: Arc<CleanupTracker>,
}

impl CleanupGuard {
    fn begin(cleanups: Arc<CleanupTracker>) -> Self {
        cleanups.begin();
        Self { cleanups }
    }
}

impl Drop for CleanupGuard {
    fn drop(&mut self) {
        self.cleanups.finish();
    }
}

struct TrackedFile {
    path: PathBuf,
    reservation: OutputReservation,
    dir: Arc<StoreDir>,
}

/// Self-cleaning proof that a staged file has been durably written and fsynced.
///
/// If dropped without transferring into [`WrittenStagedPage`] (for example when
/// an unread `oneshot::Receiver` drops after the blocking write succeeded), its
/// `Drop` impl offloads unlinking the file and releasing its [`OutputReservation`].
pub struct StagedWrite {
    inner: Option<TrackedFile>,
}

impl StagedWrite {
    pub const fn new(path: PathBuf, reservation: OutputReservation, dir: Arc<StoreDir>) -> Self {
        Self {
            inner: Some(TrackedFile {
                path,
                reservation,
                dir,
            }),
        }
    }

    /// Synchronously unlink the written file and release its budget on the
    /// current blocking thread.
    pub fn unlink_inline(mut self) {
        if let Some(TrackedFile {
            path,
            reservation,
            dir,
        }) = self.inner.take()
        {
            unlink_with_budget(&path, reservation);
            drop(dir);
        }
    }

    fn into_parts(mut self) -> Option<(PathBuf, OutputReservation, Arc<StoreDir>)> {
        self.inner
            .take()
            .map(|inner| (inner.path, inner.reservation, inner.dir))
    }
}

impl Drop for StagedWrite {
    fn drop(&mut self) {
        if let Some(TrackedFile {
            path,
            reservation,
            dir,
        }) = self.inner.take()
        {
            let fs = Arc::clone(&dir.fs);
            fs.spawn_unlink(path, reservation, dir);
        }
    }
}

/// Self-cleaning proof that a staged file has been durably renamed to its
/// immutable published path and its directory fsynced.
///
/// If dropped without transferring into [`StoredPage`] (for example when an
/// unread `oneshot::Receiver` drops after the blocking publish succeeded), its
/// `Drop` impl offloads unlinking the published file and releasing its
/// [`OutputReservation`].
pub struct PublishedFile {
    inner: Option<TrackedFile>,
}

impl PublishedFile {
    pub const fn new(path: PathBuf, reservation: OutputReservation, dir: Arc<StoreDir>) -> Self {
        Self {
            inner: Some(TrackedFile {
                path,
                reservation,
                dir,
            }),
        }
    }

    /// Synchronously unlink the published file and release its budget on the
    /// current blocking thread.
    pub fn unlink_inline(mut self) {
        if let Some(TrackedFile {
            path,
            reservation,
            dir,
        }) = self.inner.take()
        {
            unlink_with_budget(&path, reservation);
            drop(dir);
        }
    }

    fn into_parts(mut self) -> Option<(PathBuf, OutputReservation, Arc<StoreDir>)> {
        self.inner
            .take()
            .map(|inner| (inner.path, inner.reservation, inner.dir))
    }
}

impl Drop for PublishedFile {
    fn drop(&mut self) {
        if let Some(TrackedFile {
            path,
            reservation,
            dir,
        }) = self.inner.take()
        {
            let fs = Arc::clone(&dir.fs);
            fs.spawn_unlink(path, reservation, dir);
        }
    }
}

/// Filesystem abstraction for [`PageStore`].
///
/// Every blocking syscall runs on Tokio's blocking pool in [`RealPageFs`];
/// DST harnesses can inject deterministic filesystem failures through a custom
/// implementation.
pub trait PageFs: Send + Sync + 'static {
    fn create_temp_dir(&self) -> BoxFuture<'_, io::Result<TempDir>>;
    fn write_staged_file(
        &self,
        path: PathBuf,
        data: Vec<u8>,
        reservation: OutputReservation,
        dir: Arc<StoreDir>,
    ) -> BoxFuture<'_, io::Result<StagedWrite>>;
    fn publish_staged_file(
        &self,
        staged_path: PathBuf,
        published_path: PathBuf,
        reservation: OutputReservation,
        dir: Arc<StoreDir>,
    ) -> BoxFuture<'_, io::Result<PublishedFile>>;
    fn read_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<Vec<u8>>>;
    fn remove_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<()>>;
    fn spawn_unlink(&self, path: PathBuf, reservation: OutputReservation, dir: Arc<StoreDir>);
    fn spawn_drop_dir(&self, dir: TempDir);
    fn drain_cleanups(&self) -> BoxFuture<'_, ()>;
}

/// Production [`PageFs`] offloading every blocking filesystem operation onto
/// `tokio::task::spawn_blocking`.
#[derive(Debug, Default)]
pub struct RealPageFs {
    cleanups: Arc<CleanupTracker>,
}

impl RealPageFs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_cleanups(&self) -> usize {
        self.cleanups.pending()
    }
}

fn unlink_with_budget(path: &Path, reservation: OutputReservation) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        warn!(
            "Failed to remove page file at {}: {error}; retaining output budget",
            path.display()
        );
        // Never reclaim budget for bytes that could not be unlinked from disk.
        std::mem::forget(reservation);
    }
}

impl PageFs for RealPageFs {
    fn create_temp_dir(&self) -> BoxFuture<'_, io::Result<TempDir>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(TempDir::new)
                .await
                .map_err(|error| io::Error::other(format!("temp dir task failed: {error}")))?
        })
    }

    fn write_staged_file(
        &self,
        path: PathBuf,
        data: Vec<u8>,
        reservation: OutputReservation,
        dir: Arc<StoreDir>,
    ) -> BoxFuture<'_, io::Result<StagedWrite>> {
        let cleanups = Arc::clone(&self.cleanups);
        Box::pin(async move {
            // Transfer ownership of (reservation, dir) into the tracked
            // spawn_blocking task so cancellation cleanup runs strictly in order
            // on the same thread instead of racing a concurrent spawn_unlink.
            let (tx, rx) = tokio::sync::oneshot::channel::<io::Result<StagedWrite>>();
            let cleanup_guard = CleanupGuard::begin(cleanups);
            let _join = tokio::task::spawn_blocking(move || {
                let _cleanup_guard = cleanup_guard;

                if tx.is_closed() {
                    drop(reservation);
                    drop(dir);
                    return;
                }

                let mut created = false;
                let write_result = (|| -> io::Result<()> {
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&path)?;
                    created = true;
                    file.write_all(&data)?;
                    file.sync_all()?;
                    Ok(())
                })();

                match write_result {
                    Ok(()) => {
                        let staged = StagedWrite::new(path, reservation, dir);
                        if let Err(Ok(staged)) = tx.send(Ok(staged)) {
                            staged.unlink_inline();
                        }
                    }
                    Err(error) => {
                        if created {
                            unlink_with_budget(&path, reservation);
                        } else {
                            drop(reservation);
                        }
                        drop(dir);
                        let _ = tx.send(Err(error));
                    }
                }
            });

            rx.await
                .map_err(|_| io::Error::other("stage write task terminated unexpectedly"))?
        })
    }

    fn publish_staged_file(
        &self,
        staged_path: PathBuf,
        published_path: PathBuf,
        reservation: OutputReservation,
        dir: Arc<StoreDir>,
    ) -> BoxFuture<'_, io::Result<PublishedFile>> {
        let cleanups = Arc::clone(&self.cleanups);
        Box::pin(async move {
            // Transfer ownership of (reservation, dir) into the tracked
            // spawn_blocking task so cancellation before or after rename cleans
            // up the exact owned path sequentially without racing rename().
            let (tx, rx) = tokio::sync::oneshot::channel::<io::Result<PublishedFile>>();
            let cleanup_guard = CleanupGuard::begin(cleanups);
            let _join = tokio::task::spawn_blocking(move || {
                let _cleanup_guard = cleanup_guard;

                if tx.is_closed() {
                    unlink_with_budget(&staged_path, reservation);
                    drop(dir);
                    return;
                }

                let expected_bytes = reservation.bytes();
                let dir_path = dir.path().to_path_buf();
                let mut renamed = false;
                let publish_result = (|| -> io::Result<()> {
                    let byte_len = usize::try_from(std::fs::metadata(&staged_path)?.len())
                        .map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "translated page size exceeds platform limits",
                            )
                        })?;
                    if byte_len != expected_bytes {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "staged page size does not match its output reservation",
                        ));
                    }
                    if published_path.exists() {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            "immutable page version already exists",
                        ));
                    }
                    std::fs::rename(&staged_path, &published_path)?;
                    renamed = true;
                    #[cfg(unix)]
                    {
                        std::fs::File::open(&dir_path)?.sync_all()?;
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = &dir_path;
                    }
                    Ok(())
                })();

                match publish_result {
                    Ok(()) => {
                        let published = PublishedFile::new(published_path, reservation, dir);
                        if let Err(Ok(published)) = tx.send(Ok(published)) {
                            published.unlink_inline();
                        }
                    }
                    Err(error) => {
                        if renamed {
                            unlink_with_budget(&published_path, reservation);
                        } else {
                            unlink_with_budget(&staged_path, reservation);
                        }
                        drop(dir);
                        let _ = tx.send(Err(error));
                    }
                }
            });

            rx.await
                .map_err(|_| io::Error::other("publish task terminated unexpectedly"))?
        })
    }

    fn read_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<Vec<u8>>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || std::fs::read(&path))
                .await
                .map_err(|error| io::Error::other(format!("read task failed: {error}")))?
        })
    }

    fn remove_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            })
            .await
            .map_err(|error| io::Error::other(format!("remove task failed: {error}")))?
        })
    }

    fn spawn_unlink(&self, path: PathBuf, reservation: OutputReservation, dir: Arc<StoreDir>) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let cleanup_guard = CleanupGuard::begin(Arc::clone(&self.cleanups));
            handle.spawn_blocking(move || {
                let _cleanup_guard = cleanup_guard;
                unlink_with_budget(&path, reservation);
                drop(dir);
            });
        } else {
            unlink_with_budget(&path, reservation);
            drop(dir);
        }
    }

    fn spawn_drop_dir(&self, dir: TempDir) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let cleanup_guard = CleanupGuard::begin(Arc::clone(&self.cleanups));
            handle.spawn_blocking(move || {
                let _cleanup_guard = cleanup_guard;
                drop(dir);
            });
        } else {
            drop(dir);
        }
    }

    fn drain_cleanups(&self) -> BoxFuture<'_, ()> {
        let cleanups = Arc::clone(&self.cleanups);
        Box::pin(async move {
            cleanups.drain().await;
        })
    }
}

/// Unique identity binding staging artifacts to their owning [`PageStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct StoreId(Uuid);

/// Shared handle keeping a session's backing temporary directory alive until
/// every staged and published snapshot referencing it has dropped.
pub struct StoreDir {
    path: PathBuf,
    temp_dir: Option<TempDir>,
    fs: Arc<dyn PageFs>,
}

impl StoreDir {
    fn new(temp_dir: TempDir, fs: Arc<dyn PageFs>) -> Self {
        let path = temp_dir.path().to_path_buf();
        Self {
            path,
            temp_dir: Some(temp_dir),
            fs,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for StoreDir {
    fn drop(&mut self) {
        if let Some(dir) = self.temp_dir.take() {
            self.fs.spawn_drop_dir(dir);
        }
    }
}

/// Errors returned while staging a translated page to disk.
#[derive(Debug, Error)]
pub enum StageError {
    #[error("translated output storage limit exceeded")]
    StorageLimit,
    #[error("failed to write staged page: {0}")]
    Io(#[from] io::Error),
}

struct StagedFile {
    path: PathBuf,
    reservation: OutputReservation,
}

/// Typestate 1: an unwritten, unreserved staging slot inside a [`PageStore`].
///
/// The only way to advance is [`StagingSlot::stage`], which atomically pairs
/// an [`OutputReservation`] with the exact byte payload written and fsynced.
pub struct StagingSlot {
    store_id: StoreId,
    dir: Arc<StoreDir>,
    page: PageIndex,
    path: PathBuf,
    fs: Arc<dyn PageFs>,
}

impl StagingSlot {
    pub const fn page(&self) -> PageIndex {
        self.page
    }

    /// Reserve output budget for `data`, write and fsync the staging file, and
    /// return a [`WrittenStagedPage`] ready for commit.
    pub async fn stage(
        self,
        budget: &Arc<OutputBudget>,
        data: Vec<u8>,
    ) -> Result<WrittenStagedPage, StageError> {
        let reservation = budget.reserve(data.len()).ok_or(StageError::StorageLimit)?;
        let staged_write = self
            .fs
            .write_staged_file(self.path, data, reservation, Arc::clone(&self.dir))
            .await?;
        let Some((path, reservation, dir)) = staged_write.into_parts() else {
            return Err(StageError::Io(io::Error::other(
                "staged write token already consumed",
            )));
        };
        Ok(WrittenStagedPage {
            store_id: self.store_id,
            dir,
            page: self.page,
            fs: self.fs,
            inner: Some(StagedFile { path, reservation }),
        })
    }
}

/// Typestate 2: a durably written, fsynced staging file backed by an exact
/// [`OutputReservation`].
///
/// Dropping without committing automatically unlinks the temp file and returns
/// its reserved bytes to the [`OutputBudget`].
pub struct WrittenStagedPage {
    store_id: StoreId,
    dir: Arc<StoreDir>,
    page: PageIndex,
    fs: Arc<dyn PageFs>,
    inner: Option<StagedFile>,
}

impl WrittenStagedPage {
    pub const fn page(&self) -> PageIndex {
        self.page
    }

    /// Explicitly remove the staged file off-runtime and release its budget.
    pub async fn discard(mut self) {
        if let Some(StagedFile { path, reservation }) = self.inner.take()
            && let Err(error) = self.fs.remove_file(path).await
        {
            warn!("Failed to discard staged page: {error}; retaining output budget");
            std::mem::forget(reservation);
        }
    }
}

impl Drop for WrittenStagedPage {
    fn drop(&mut self) {
        if let Some(StagedFile { path, reservation }) = self.inner.take() {
            self.fs
                .spawn_unlink(path, reservation, Arc::clone(&self.dir));
        }
    }
}

/// Typestate 3: an allocated monotonic page version ready to execute its
/// blocking rename + directory fsync off the actor loop.
pub struct PendingCommit {
    store_id: StoreId,
    dir: Arc<StoreDir>,
    page: PageIndex,
    version: u64,
    published_path: PathBuf,
    fs: Arc<dyn PageFs>,
    inner: Option<StagedFile>,
}

impl PendingCommit {
    pub const fn page(&self) -> PageIndex {
        self.page
    }

    pub const fn version(&self) -> u64 {
        self.version
    }

    /// Execute the atomic rename and directory fsync off the async runtime.
    pub async fn execute(mut self) -> io::Result<PublishedPage> {
        let Some(StagedFile {
            path: staged_path,
            reservation,
        }) = self.inner.take()
        else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pending commit already consumed",
            ));
        };

        let published = self
            .fs
            .publish_staged_file(
                staged_path,
                self.published_path.clone(),
                reservation,
                Arc::clone(&self.dir),
            )
            .await?;
        let Some((published_path, reservation, dir)) = published.into_parts() else {
            return Err(io::Error::other("published file token already consumed"));
        };
        debug!(
            "Durably published page {} v{}",
            self.page.as_usize(),
            self.version
        );
        Ok(PublishedPage {
            store_id: self.store_id,
            stored: Arc::new(StoredPage {
                page: self.page,
                version: self.version,
                path: published_path.clone(),
                bytes: reservation.bytes(),
                inner: Some(StoredInner {
                    path: published_path,
                    reservation,
                    dir,
                    fs: Arc::clone(&self.fs),
                }),
            }),
        })
    }
}

impl Drop for PendingCommit {
    fn drop(&mut self) {
        if let Some(StagedFile { path, reservation }) = self.inner.take() {
            self.fs
                .spawn_unlink(path, reservation, Arc::clone(&self.dir));
        }
    }
}

/// Durably published immutable page ready to be installed in its owning
/// [`PageStore`].
pub struct PublishedPage {
    store_id: StoreId,
    stored: Arc<StoredPage>,
}

impl PublishedPage {
    pub fn page(&self) -> PageIndex {
        self.stored.page
    }

    pub fn version(&self) -> u64 {
        self.stored.version
    }

    pub const fn stored(&self) -> &Arc<StoredPage> {
        &self.stored
    }
}

struct StoredInner {
    path: PathBuf,
    reservation: OutputReservation,
    dir: Arc<StoreDir>,
    fs: Arc<dyn PageFs>,
}

/// Immutable handle to a published translated page file on disk.
///
/// Cloning `Arc<StoredPage>` keeps the file and temporary directory alive for
/// concurrent image renders and PDF downloads even after settings invalidation.
pub struct StoredPage {
    page: PageIndex,
    version: u64,
    path: PathBuf,
    bytes: usize,
    inner: Option<StoredInner>,
}

impl StoredPage {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub const fn page(&self) -> PageIndex {
        self.page
    }

    pub const fn version(&self) -> u64 {
        self.version
    }

    pub const fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for StoredPage {
    fn drop(&mut self) {
        if let Some(StoredInner {
            path,
            reservation,
            dir,
            fs,
        }) = self.inner.take()
        {
            fs.spawn_unlink(path, reservation, dir);
        }
    }
}

/// Per-session store managing versioned, immutable translated page files.
pub struct PageStore {
    id: StoreId,
    dir: Arc<StoreDir>,
    fs: Arc<dyn PageFs>,
    pages: HashMap<PageIndex, Arc<StoredPage>>,
    last_versions: HashMap<PageIndex, u64>,
}

impl PageStore {
    pub async fn new() -> io::Result<Self> {
        Self::with_fs(Arc::new(RealPageFs::new())).await
    }

    pub async fn with_fs(fs: Arc<dyn PageFs>) -> io::Result<Self> {
        let temp_dir = fs.create_temp_dir().await?;
        debug!("Created page store at {}", temp_dir.path().display());
        let dir = Arc::new(StoreDir::new(temp_dir, Arc::clone(&fs)));
        Ok(Self {
            id: StoreId(Uuid::new_v4()),
            dir,
            fs,
            pages: HashMap::new(),
            last_versions: HashMap::new(),
        })
    }

    pub fn dir_path(&self) -> &Path {
        self.dir.path()
    }

    pub fn page_snapshot(&self, page: PageIndex) -> Option<Arc<StoredPage>> {
        self.pages.get(&page).cloned()
    }

    pub fn all_page_snapshots(&self) -> Vec<Arc<StoredPage>> {
        let mut pages: Vec<_> = self.pages.values().cloned().collect();
        pages.sort_unstable_by_key(|page| page.page());
        pages
    }

    pub fn version(&self, page: PageIndex) -> Option<u64> {
        self.pages.get(&page).map(|page| page.version())
    }

    pub fn has_page(&self, page: PageIndex) -> bool {
        self.pages.contains_key(&page)
    }

    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Allocate a linear [`StagingSlot`] inside this store's directory.
    pub fn allocate_slot(&self, page: PageIndex) -> StagingSlot {
        StagingSlot {
            store_id: self.id,
            dir: Arc::clone(&self.dir),
            page,
            path: self
                .dir
                .path()
                .join(format!(".page_{}_{}.tmp", page.as_usize(), Uuid::new_v4())),
            fs: Arc::clone(&self.fs),
        }
    }

    /// Allocate the next monotonic version and construct a [`PendingCommit`]
    /// whose blocking rename/fsync runs off the actor loop.
    pub fn prepare_commit(&mut self, mut staged: WrittenStagedPage) -> io::Result<PendingCommit> {
        if staged.store_id != self.id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged page belongs to a different page store",
            ));
        }
        let page = staged.page;
        let version = self
            .last_versions
            .get(&page)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| io::Error::other("page version counter overflow"))?;
        let Some(inner) = staged.inner.take() else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "staged page already consumed",
            ));
        };
        let published_path = self.versioned_path(page, version);
        self.last_versions.insert(page, version);
        Ok(PendingCommit {
            store_id: self.id,
            dir: Arc::clone(&self.dir),
            page,
            version,
            published_path,
            fs: Arc::clone(&self.fs),
            inner: Some(inner),
        })
    }

    /// Install a [`PublishedPage`] as the store's active snapshot for its page.
    pub fn install_published(&mut self, published: PublishedPage) -> io::Result<Arc<StoredPage>> {
        if published.store_id != self.id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "published page belongs to a different page store",
            ));
        }
        let page = published.stored.page;
        let stored = published.stored;
        self.pages.insert(page, Arc::clone(&stored));
        Ok(stored)
    }

    /// Atomically publish and install a [`WrittenStagedPage`] in a single step.
    pub async fn commit(&mut self, staged: WrittenStagedPage) -> io::Result<Arc<StoredPage>> {
        let pending = self.prepare_commit(staged)?;
        let published = pending.execute().await?;
        self.install_published(published)
    }

    /// Clear all active page pointers. Any concurrent reader snapshots keep
    /// their files alive until dropped; unreferenced files unlink off-runtime.
    pub fn clear(&mut self) {
        self.pages.clear();
    }

    fn versioned_path(&self, page: PageIndex, version: u64) -> PathBuf {
        self.dir
            .path()
            .join(format!("page_{}_v{version}.pdf", page.as_usize()))
    }
}

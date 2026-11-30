use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::hash::BuildHasher;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures::stream::{self, StreamExt};
use tokio::runtime::{Handle, RuntimeFlavor};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tracing::{debug, error, warn};

use super::key::{BlockTranslationKey, DigestKey, RenderedPageKey, is_valid_hex_key};
use super::memory::MAX_BLOCK_VALUE_BYTES;
use crate::error::{Error, Result};

const TEMP_PREFIX: &str = ".tmp-";
const DISK_COMMAND_CAPACITY: usize = 256;
const MAX_CONCURRENT_DISK_IO: usize = 16;
const MAX_TEMP_ATTEMPTS: usize = 32;
const MAX_SYNC_SEND_RETRIES: usize = 5_000;

pub const MAX_PAGE_CACHE_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_MAX_BLOCK_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, Copy)]
struct DiskLimits {
    max_bytes: Option<u64>,
    max_entry_bytes: u64,
    ttl: Option<Duration>,
}

impl DiskLimits {
    const fn new(max_bytes: Option<u64>, max_entry_bytes: u64, ttl: Option<Duration>) -> Self {
        let clamped_entry = if max_entry_bytes == 0 {
            1
        } else if max_entry_bytes > MAX_PAGE_CACHE_ENTRY_BYTES {
            MAX_PAGE_CACHE_ENTRY_BYTES
        } else {
            max_entry_bytes
        };
        Self {
            max_bytes,
            max_entry_bytes: clamped_entry,
            ttl,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DiskEntryMeta {
    len: u64,
    modified: SystemTime,
}

#[derive(Debug, Default)]
struct DiskIndex {
    entries: HashMap<DigestKey, DiskEntryMeta>,
    total_bytes: u64,
}

impl DiskIndex {
    fn record(&mut self, key: DigestKey, meta: DiskEntryMeta) {
        if let Some(previous) = self.entries.insert(key, meta) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.len);
        }
        self.total_bytes = self.total_bytes.saturating_add(meta.len);
        self.debug_assert_invariants();
    }

    fn remove(&mut self, key: &DigestKey) {
        if let Some(previous) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.len);
        }
        self.debug_assert_invariants();
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
        self.debug_assert_invariants();
    }

    fn debug_assert_invariants(&self) {
        if self.entries.len() <= 4_096 {
            let expected = self
                .entries
                .values()
                .fold(0u64, |acc, meta| acc.saturating_add(meta.len));
            debug_assert_eq!(self.total_bytes, expected);
        }
    }

    fn purge_if_expired(&mut self, key: DigestKey, dir: &Path, ttl: Option<Duration>) {
        let path = dir.join(key.as_str());
        let expired = open_cache_entry(&path)
            .ok()
            .is_some_and(|file| file_is_expired(&file, ttl));
        if !expired {
            return;
        }
        match fs::remove_file(&path) {
            Ok(()) => self.remove(&key),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.remove(&key),
            Err(error) => {
                warn!(
                    "Failed to purge expired cache entry {}: {error}",
                    path.display()
                );
            }
        }
    }

    fn remove_entry(&mut self, key: DigestKey, dir: &Path) -> Result<()> {
        let path = dir.join(key.as_str());
        match fs::remove_file(&path) {
            Ok(()) => self.remove(&key),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.remove(&key),
            Err(error) => {
                return Err(Error::CacheWrite(format!(
                    "Failed to remove cache entry {}: {error}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    fn publish_file(temporary: &Path, destination: &Path) -> io::Result<()> {
        match fs::rename(temporary, destination) {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) && destination.exists() =>
            {
                fs::remove_file(destination)?;
                fs::rename(temporary, destination)
            }
            Err(error) => Err(error),
        }
    }

    fn publish_and_enforce(
        &mut self,
        dir: &Path,
        limits: &DiskLimits,
        key: DigestKey,
        temporary: &Path,
        inserted_len: u64,
    ) -> Result<()> {
        let destination = dir.join(key.as_str());
        let publish_result =
            Self::publish_file(temporary, &destination).and_then(|()| sync_directory(dir));
        if let Err(error) = publish_result {
            let _ = fs::remove_file(temporary);
            return Err(Error::CacheWrite(format!(
                "Failed to atomically publish {}: {error}",
                destination.display()
            )));
        }

        let modified = fs::metadata(&destination)
            .and_then(|meta| meta.modified())
            .unwrap_or_else(|_| SystemTime::now());
        self.record(
            key,
            DiskEntryMeta {
                len: inserted_len,
                modified,
            },
        );
        self.enforce_limits(dir, limits, &[key]);
        Ok(())
    }

    fn publish_batch_and_enforce(
        &mut self,
        dir: &Path,
        limits: &DiskLimits,
        entries: &[(DigestKey, PathBuf, u64)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut protected = Vec::with_capacity(entries.len());
        let mut published_any = false;
        let mut first_error: Option<Error> = None;

        for (key, temporary, inserted_len) in entries {
            let destination = dir.join(key.as_str());
            match Self::publish_file(temporary, &destination) {
                Ok(()) => {
                    published_any = true;
                    protected.push(*key);
                    let modified = fs::metadata(&destination)
                        .and_then(|meta| meta.modified())
                        .unwrap_or_else(|_| SystemTime::now());
                    self.record(
                        *key,
                        DiskEntryMeta {
                            len: *inserted_len,
                            modified,
                        },
                    );
                }
                Err(error) => {
                    let _ = fs::remove_file(temporary);
                    if first_error.is_none() {
                        first_error = Some(Error::CacheWrite(format!(
                            "Failed to atomically publish {}: {error}",
                            destination.display()
                        )));
                    }
                }
            }
        }

        if published_any {
            if let Err(error) = sync_directory(dir)
                && first_error.is_none()
            {
                first_error = Some(Error::CacheWrite(format!(
                    "Failed to sync cache directory {}: {error}",
                    dir.display()
                )));
            }
            self.enforce_limits(dir, limits, &protected);
        }

        first_error.map_or(Ok(()), Err)
    }

    fn enforce_limits(&mut self, dir: &Path, limits: &DiskLimits, protected: &[DigestKey]) {
        let Some(max_bytes) = limits.max_bytes else {
            return;
        };
        if self.total_bytes <= max_bytes {
            return;
        }

        // Refresh mtimes from disk only when eviction triggers so externally
        // aged or concurrently written entries sort accurately.
        *self = Self::rebuild_from_dir(dir);
        let now = SystemTime::now();

        if let Some(ttl) = limits.ttl {
            let expired: Vec<DigestKey> = self
                .entries
                .iter()
                .filter(|(key, meta)| {
                    !protected.contains(key)
                        && now
                            .duration_since(meta.modified)
                            .is_ok_and(|age| age >= ttl)
                })
                .map(|(&key, _)| key)
                .collect();
            for key in expired {
                let path = dir.join(key.as_str());
                if fs::remove_file(&path).is_ok() || fs::metadata(&path).is_err() {
                    self.remove(&key);
                }
            }
        }

        if self.total_bytes <= max_bytes {
            return;
        }

        let mut candidates: Vec<(SystemTime, DigestKey)> = self
            .entries
            .iter()
            .filter(|(key, _)| !protected.contains(key))
            .map(|(&key, meta)| (meta.modified, key))
            .collect();
        candidates.sort_by_key(|(modified, _)| *modified);

        for (_, key) in candidates {
            if self.total_bytes <= max_bytes {
                break;
            }
            let path = dir.join(key.as_str());
            if fs::remove_file(&path).is_ok() || fs::metadata(&path).is_err() {
                self.remove(&key);
            }
        }
        self.debug_assert_invariants();
    }

    fn clear_directory(&mut self, dir: &Path) -> Result<()> {
        let _ = clear_directory_entries(dir)?;
        self.clear();
        Ok(())
    }

    fn rebuild_from_dir(dir: &Path) -> Self {
        let mut index = Self::default();
        let Ok(entries) = fs::read_dir(dir) else {
            return index;
        };
        for entry in entries.filter_map(std::result::Result::ok) {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let Some(key) = DigestKey::try_from_hex(name.as_ref()) else {
                continue;
            };
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            index.record(
                key,
                DiskEntryMeta {
                    len: metadata.len(),
                    modified,
                },
            );
        }
        index
    }
}

fn clear_directory_entries(dir: &Path) -> Result<usize> {
    let entries = fs::read_dir(dir)
        .map_err(|error| Error::CacheWrite(format!("Failed to read cache: {error}")))?;
    let mut removed_keys = 0usize;
    let mut removed_any = false;

    for entry in entries {
        let entry =
            entry.map_err(|error| Error::CacheWrite(format!("Failed to read cache: {error}")))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_key = is_valid_hex_key(&name);
        let is_temp = name.starts_with(TEMP_PREFIX);
        if (is_key || is_temp)
            && entry
                .file_type()
                .map_err(|error| Error::CacheWrite(error.to_string()))?
                .is_file()
        {
            fs::remove_file(entry.path()).map_err(|error| {
                Error::CacheWrite(format!(
                    "Failed to remove cache entry {}: {error}",
                    entry.path().display()
                ))
            })?;
            if is_key {
                removed_keys = removed_keys.saturating_add(1);
            }
            removed_any = true;
        }
    }

    if removed_any {
        sync_directory(dir)
            .map_err(|error| Error::CacheWrite(format!("Failed to persist clear: {error}")))?;
    }
    Ok(removed_keys)
}

pub fn clear_directory_standalone(dir: &Path) -> Result<usize> {
    if !dir.exists() {
        return Ok(0);
    }
    clear_directory_entries(dir)
}

enum DiskReply<T> {
    Async(oneshot::Sender<T>),
    Sync(std_mpsc::SyncSender<T>),
}

impl<T> DiskReply<T> {
    fn send(self, value: T) {
        match self {
            Self::Async(tx) => {
                let _ = tx.send(value);
            }
            Self::Sync(tx) => {
                let _ = tx.send(value);
            }
        }
    }
}

enum DiskCommand {
    AllocateTempId {
        reply: DiskReply<u64>,
    },
    Publish {
        key: DigestKey,
        temporary: PathBuf,
        inserted_len: u64,
        reply: DiskReply<Result<()>>,
    },
    PublishBatch {
        entries: Vec<(DigestKey, PathBuf, u64)>,
        reply: DiskReply<Result<()>>,
    },
    PurgeExpired {
        key: DigestKey,
        reply: DiskReply<()>,
    },
    Remove {
        key: DigestKey,
        reply: DiskReply<Result<()>>,
    },
    Clear {
        reply: DiskReply<Result<()>>,
    },
    Len {
        reply: DiskReply<usize>,
    },
}

struct DiskCacheActor {
    dir: PathBuf,
    limits: DiskLimits,
    index: DiskIndex,
    next_temp_id: u64,
    rx: mpsc::Receiver<DiskCommand>,
}

impl DiskCacheActor {
    fn run(mut self) {
        while let Some(command) = self.rx.blocking_recv() {
            match command {
                DiskCommand::AllocateTempId { reply } => {
                    let id = self.next_temp_id;
                    self.next_temp_id = self.next_temp_id.wrapping_add(1);
                    reply.send(id);
                }
                DiskCommand::Publish {
                    key,
                    temporary,
                    inserted_len,
                    reply,
                } => {
                    let result = self.index.publish_and_enforce(
                        &self.dir,
                        &self.limits,
                        key,
                        &temporary,
                        inserted_len,
                    );
                    reply.send(result);
                }
                DiskCommand::PublishBatch { entries, reply } => {
                    let result =
                        self.index
                            .publish_batch_and_enforce(&self.dir, &self.limits, &entries);
                    reply.send(result);
                }
                DiskCommand::PurgeExpired { key, reply } => {
                    self.index.purge_if_expired(key, &self.dir, self.limits.ttl);
                    reply.send(());
                }
                DiskCommand::Remove { key, reply } => {
                    let result = self.index.remove_entry(key, &self.dir);
                    reply.send(result);
                }
                DiskCommand::Clear { reply } => {
                    let result = self.index.clear_directory(&self.dir);
                    reply.send(result);
                }
                DiskCommand::Len { reply } => {
                    reply.send(self.index.entries.len());
                }
            }
        }
    }
}

enum ReadOutcome {
    Hit(Bytes),
    Expired,
    Miss,
}

fn read_entry_bounded(path: &Path, limits: DiskLimits) -> ReadOutcome {
    let file = match open_cache_entry(path) {
        Ok(handle) => handle,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ReadOutcome::Miss,
        Err(error) => {
            warn!("Cache read error for {}: {error}", path.display());
            return ReadOutcome::Miss;
        }
    };

    if file_is_expired(&file, limits.ttl) {
        return ReadOutcome::Expired;
    }

    let Ok(metadata) = file.metadata() else {
        return ReadOutcome::Miss;
    };
    if metadata.len() > limits.max_entry_bytes {
        warn!(
            "Ignoring oversized disk cache entry {} ({} bytes > {} limit)",
            path.display(),
            metadata.len(),
            limits.max_entry_bytes
        );
        return ReadOutcome::Miss;
    }

    let initial_cap = usize::try_from(metadata.len().min(limits.max_entry_bytes)).unwrap_or(0);
    let mut value = Vec::with_capacity(initial_cap);
    let read_cap = limits.max_entry_bytes.saturating_add(1);
    if let Err(error) = file.take(read_cap).read_to_end(&mut value) {
        warn!("Cache read error for {}: {error}", path.display());
        return ReadOutcome::Miss;
    }
    if u64::try_from(value.len()).unwrap_or(u64::MAX) > limits.max_entry_bytes {
        warn!(
            "Ignoring disk cache entry {} that grew beyond {} bytes during read",
            path.display(),
            limits.max_entry_bytes
        );
        return ReadOutcome::Miss;
    }

    ReadOutcome::Hit(Bytes::from(value))
}

fn stage_temp_file_sync(
    dir: &Path,
    value: &[u8],
    mut allocate_id: impl FnMut() -> Result<u64>,
) -> Result<PathBuf> {
    let pid = std::process::id();
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let sequence = allocate_id()?;
        let name = format!("{TEMP_PREFIX}{pid}-{sequence:016x}");
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                let staged = (|| -> io::Result<()> {
                    file.write_all(value)?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(error) = staged {
                    let _ = fs::remove_file(&path);
                    return Err(Error::CacheWrite(format!(
                        "Failed to write temporary cache file {}: {error}",
                        path.display()
                    )));
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(Error::CacheWrite(format!(
                    "Failed to create temporary cache file: {error}"
                )));
            }
        }
    }
    Err(Error::CacheWrite(
        "Failed to allocate a unique temporary cache file".into(),
    ))
}

#[derive(Clone)]
struct HexDiskStore {
    dir: Arc<PathBuf>,
    limits: DiskLimits,
    cmd_tx: mpsc::Sender<DiskCommand>,
    io_semaphore: Arc<Semaphore>,
}

impl HexDiskStore {
    fn open(path: &Path, limits: DiskLimits) -> Result<Self> {
        fs::create_dir_all(path).map_err(|error| {
            Error::CacheInit(format!(
                "Failed to create cache directory {}: {error}",
                path.display()
            ))
        })?;

        let index = DiskIndex::rebuild_from_dir(path);
        debug!(
            "Opened disk cache at {} ({} entries, {} bytes)",
            path.display(),
            index.entries.len(),
            index.total_bytes
        );

        let seed = RandomState::new().hash_one((path, std::process::id()));
        let (cmd_tx, rx) = mpsc::channel(DISK_COMMAND_CAPACITY);
        let dir = Arc::new(path.to_path_buf());
        let actor = DiskCacheActor {
            dir: path.to_path_buf(),
            limits,
            index,
            next_temp_id: seed,
            rx,
        };

        if let Ok(handle) = Handle::try_current() {
            handle.spawn_blocking(move || actor.run());
        } else {
            std::thread::Builder::new()
                .name("disk-cache-actor".to_string())
                .spawn(move || actor.run())
                .map_err(|error| {
                    Error::CacheInit(format!("Failed to start disk cache actor: {error}"))
                })?;
        }

        Ok(Self {
            dir,
            limits,
            cmd_tx,
            io_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DISK_IO)),
        })
    }

    fn key_path(&self, key: DigestKey) -> PathBuf {
        self.dir.join(key.as_str())
    }

    fn send_sync<T>(&self, build: impl FnOnce(DiskReply<T>) -> DiskCommand) -> Result<T> {
        let (tx, rx) = std_mpsc::sync_channel(1);
        let mut command = build(DiskReply::Sync(tx));

        if let Ok(handle) = Handle::try_current() {
            match self.cmd_tx.try_send(command) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    return Err(Error::CacheWrite("Disk cache actor is shut down".into()));
                }
                Err(mpsc::error::TrySendError::Full(returned)) => {
                    if handle.runtime_flavor() == RuntimeFlavor::MultiThread {
                        tokio::task::block_in_place(|| self.cmd_tx.blocking_send(returned))
                            .map_err(|_| {
                                Error::CacheWrite("Disk cache actor is shut down".into())
                            })?;
                    } else {
                        command = returned;
                        let mut sent = false;
                        for _ in 0..MAX_SYNC_SEND_RETRIES {
                            match self.cmd_tx.try_send(command) {
                                Ok(()) => {
                                    sent = true;
                                    break;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    return Err(Error::CacheWrite(
                                        "Disk cache actor is shut down".into(),
                                    ));
                                }
                                Err(mpsc::error::TrySendError::Full(retry)) => {
                                    command = retry;
                                    std::thread::sleep(Duration::from_millis(1));
                                }
                            }
                        }
                        if !sent {
                            return Err(Error::CacheWrite(
                                "Disk cache actor command queue remained full".into(),
                            ));
                        }
                    }
                }
            }
        } else {
            self.cmd_tx
                .blocking_send(command)
                .map_err(|_| Error::CacheWrite("Disk cache actor is shut down".into()))?;
        }

        rx.recv()
            .map_err(|_| Error::CacheWrite("Disk cache actor terminated before replying".into()))
    }

    async fn send_async<T>(&self, build: impl FnOnce(DiskReply<T>) -> DiskCommand) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(build(DiskReply::Async(tx)))
            .await
            .map_err(|_| Error::CacheWrite("Disk cache actor is shut down".into()))?;
        rx.await
            .map_err(|_| Error::CacheWrite("Disk cache actor terminated before replying".into()))
    }

    async fn spawn_io<F, R>(&self, work: F) -> Result<R>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let permit = Arc::clone(&self.io_semaphore)
            .acquire_owned()
            .await
            .map_err(|_| Error::CacheWrite("Disk I/O semaphore closed".into()))?;
        let span = tracing::Span::current();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            tracing::dispatcher::with_default(&dispatch, move || {
                let result = {
                    let _entered = span.enter();
                    work()
                };
                drop(span);
                result
            })
        })
        .await
        .map_err(|join_error| {
            error!(error = %join_error, "Disk cache I/O worker failed");
            Error::CacheWrite(format!("Disk cache I/O worker failed: {join_error}"))
        })
    }

    fn get_sync(&self, key: DigestKey) -> Option<Bytes> {
        let path = self.key_path(key);
        match read_entry_bounded(&path, self.limits) {
            ReadOutcome::Hit(bytes) => Some(bytes),
            ReadOutcome::Expired => {
                let _ = self.send_sync(|reply| DiskCommand::PurgeExpired { key, reply });
                None
            }
            ReadOutcome::Miss => None,
        }
    }

    async fn get_async(&self, key: DigestKey) -> Result<Option<Bytes>> {
        let path = self.key_path(key);
        let limits = self.limits;
        match self
            .spawn_io(move || read_entry_bounded(&path, limits))
            .await?
        {
            ReadOutcome::Hit(bytes) => Ok(Some(bytes)),
            ReadOutcome::Expired => {
                let _ = self
                    .send_async(|reply| DiskCommand::PurgeExpired { key, reply })
                    .await;
                Ok(None)
            }
            ReadOutcome::Miss => Ok(None),
        }
    }

    fn insert_sync(&self, key: DigestKey, value: &[u8]) -> Result<()> {
        let inserted_len = u64::try_from(value.len()).unwrap_or(u64::MAX);
        if inserted_len > self.limits.max_entry_bytes {
            return Err(Error::CacheWrite(format!(
                "Cache entry ({inserted_len} bytes) exceeds entry limit ({} bytes)",
                self.limits.max_entry_bytes
            )));
        }

        let temporary = stage_temp_file_sync(&self.dir, value, || {
            self.send_sync(|reply| DiskCommand::AllocateTempId { reply })
        })?;
        self.send_sync(|reply| DiskCommand::Publish {
            key,
            temporary,
            inserted_len,
            reply,
        })?
    }

    async fn insert_async(&self, key: DigestKey, value: Bytes) -> Result<()> {
        let inserted_len = u64::try_from(value.len()).unwrap_or(u64::MAX);
        if inserted_len > self.limits.max_entry_bytes {
            return Err(Error::CacheWrite(format!(
                "Cache entry ({inserted_len} bytes) exceeds entry limit ({} bytes)",
                self.limits.max_entry_bytes
            )));
        }

        let temporary = self.stage_temp_async(value).await?;
        self.send_async(|reply| DiskCommand::Publish {
            key,
            temporary,
            inserted_len,
            reply,
        })
        .await?
    }

    async fn stage_temp_async(&self, value: Bytes) -> Result<PathBuf> {
        let sequence = self
            .send_async(|reply| DiskCommand::AllocateTempId { reply })
            .await?;
        let dir = Arc::clone(&self.dir);
        let store = self.clone();
        self.spawn_io(move || {
            let mut next_id = Some(sequence);
            stage_temp_file_sync(&dir, &value, || {
                next_id.take().map_or_else(
                    || store.send_sync(|reply| DiskCommand::AllocateTempId { reply }),
                    Ok,
                )
            })
        })
        .await?
    }

    async fn insert_batch_async(&self, items: Vec<(DigestKey, Bytes)>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let max_entry = self.limits.max_entry_bytes;
        let mut seen = HashSet::with_capacity(items.len());
        let mut valid_items: Vec<(DigestKey, Bytes, u64)> = Vec::with_capacity(items.len());
        for (key, value) in items.into_iter().rev() {
            let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
            if len <= max_entry && seen.insert(key) {
                valid_items.push((key, value, len));
            }
        }
        if valid_items.is_empty() {
            return Ok(());
        }
        valid_items.reverse();

        let staged: Vec<(DigestKey, PathBuf, u64)> = stream::iter(valid_items)
            .map(|(key, value, inserted_len)| {
                let store = self.clone();
                async move {
                    match store.stage_temp_async(value).await {
                        Ok(temp_path) => Some((key, temp_path, inserted_len)),
                        Err(error) => {
                            warn!("Failed to stage cache entry {}: {error}", key.as_str());
                            None
                        }
                    }
                }
            })
            .buffer_unordered(MAX_CONCURRENT_DISK_IO)
            .filter_map(std::future::ready)
            .collect()
            .await;

        if staged.is_empty() {
            return Ok(());
        }
        self.send_async(|reply| DiskCommand::PublishBatch {
            entries: staged,
            reply,
        })
        .await?
    }

    fn remove_sync(&self, key: DigestKey) -> Result<()> {
        self.send_sync(|reply| DiskCommand::Remove { key, reply })?
    }

    async fn remove_async(&self, key: DigestKey) -> Result<()> {
        self.send_async(|reply| DiskCommand::Remove { key, reply })
            .await?
    }

    fn clear_sync(&self) -> Result<()> {
        self.send_sync(|reply| DiskCommand::Clear { reply })?
    }

    async fn clear_async(&self) -> Result<()> {
        self.send_async(|reply| DiskCommand::Clear { reply })
            .await?
    }

    fn len_sync(&self) -> usize {
        self.send_sync(|reply| DiskCommand::Len { reply })
            .unwrap_or(0)
    }
}

#[derive(Clone)]
pub struct DiskCache {
    store: HexDiskStore,
}

impl DiskCache {
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        Self::with_limits(path, Some(DEFAULT_MAX_CACHE_BYTES), Some(DEFAULT_CACHE_TTL))
    }

    pub fn with_limits(
        path: impl AsRef<Path>,
        max_bytes: Option<u64>,
        ttl: Option<Duration>,
    ) -> Result<Self> {
        Self::with_entry_limit(path, max_bytes, MAX_PAGE_CACHE_ENTRY_BYTES, ttl)
    }

    pub fn with_entry_limit(
        path: impl AsRef<Path>,
        max_bytes: Option<u64>,
        max_entry_bytes: u64,
        ttl: Option<Duration>,
    ) -> Result<Self> {
        Ok(Self {
            store: HexDiskStore::open(
                path.as_ref(),
                DiskLimits::new(max_bytes, max_entry_bytes, ttl),
            )?,
        })
    }

    pub fn get(&self, key: &RenderedPageKey) -> Option<Bytes> {
        self.store.get_sync(key.digest_key())
    }

    pub async fn get_async(&self, key: &RenderedPageKey) -> Result<Option<Bytes>> {
        self.store.get_async(key.digest_key()).await
    }

    pub fn insert(&self, key: &RenderedPageKey, value: &[u8]) -> Result<()> {
        self.store.insert_sync(key.digest_key(), value)
    }

    pub async fn insert_async(&self, key: &RenderedPageKey, value: Bytes) -> Result<()> {
        self.store.insert_async(key.digest_key(), value).await
    }

    pub async fn remove_async(&self, key: &RenderedPageKey) -> Result<()> {
        self.store.remove_async(key.digest_key()).await
    }

    pub fn contains(&self, key: &RenderedPageKey) -> bool {
        self.get(key).is_some()
    }

    pub fn clear(&self) -> Result<()> {
        self.store.clear_sync()
    }

    pub async fn clear_async(&self) -> Result<()> {
        self.store.clear_async().await
    }

    pub fn len(&self) -> usize {
        self.store.len_sync()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

pub(super) enum BlockDiskLookup {
    Hit(String),
    Corrupt,
    Miss,
}

#[derive(Clone)]
pub struct BlockDiskCache {
    store: HexDiskStore,
}

impl BlockDiskCache {
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        Self::with_limits(
            path,
            Some(DEFAULT_MAX_BLOCK_CACHE_BYTES),
            Some(DEFAULT_CACHE_TTL),
        )
    }

    pub fn with_limits(
        path: impl AsRef<Path>,
        max_bytes: Option<u64>,
        ttl: Option<Duration>,
    ) -> Result<Self> {
        let entry_limit = u64::try_from(MAX_BLOCK_VALUE_BYTES).unwrap_or(u64::MAX);
        Ok(Self {
            store: HexDiskStore::open(path.as_ref(), DiskLimits::new(max_bytes, entry_limit, ttl))?,
        })
    }

    pub fn get(&self, key: &BlockTranslationKey) -> Option<String> {
        let digest = key.digest_key();
        let bytes = self.store.get_sync(digest)?;
        if let Some(text) = decode_non_empty_utf8(&bytes) {
            return Some(text);
        }
        warn!(
            key_prefix = &key.as_str()[..8],
            bytes = bytes.len(),
            "Refusing corrupt or empty text block from Layer-1 disk cache"
        );
        if let Err(error) = self.store.remove_sync(digest) {
            warn!("Failed to purge corrupt block disk cache entry: {error}");
        }
        None
    }

    pub(super) async fn lookup_async(&self, key: &BlockTranslationKey) -> Result<BlockDiskLookup> {
        let digest = key.digest_key();
        let Some(bytes) = self.store.get_async(digest).await? else {
            return Ok(BlockDiskLookup::Miss);
        };
        if let Some(text) = decode_non_empty_utf8(&bytes) {
            return Ok(BlockDiskLookup::Hit(text));
        }
        warn!(
            key_prefix = &key.as_str()[..8],
            bytes = bytes.len(),
            "Refusing corrupt or empty text block from Layer-1 disk cache"
        );
        if let Err(error) = self.store.remove_async(digest).await {
            warn!("Failed to purge corrupt block disk cache entry: {error}");
        }
        Ok(BlockDiskLookup::Corrupt)
    }

    pub async fn get_async(&self, key: &BlockTranslationKey) -> Result<Option<String>> {
        match self.lookup_async(key).await? {
            BlockDiskLookup::Hit(text) => Ok(Some(text)),
            BlockDiskLookup::Corrupt | BlockDiskLookup::Miss => Ok(None),
        }
    }

    pub fn insert(&self, key: &BlockTranslationKey, value: &str) -> Result<()> {
        if value.trim().is_empty() {
            return Err(Error::CacheWrite(
                "Refusing to cache an empty text-block translation".to_string(),
            ));
        }
        self.store.insert_sync(key.digest_key(), value.as_bytes())
    }

    pub async fn insert_async(&self, key: &BlockTranslationKey, value: &str) -> Result<()> {
        if value.trim().is_empty() {
            return Err(Error::CacheWrite(
                "Refusing to cache an empty text-block translation".to_string(),
            ));
        }
        self.store
            .insert_async(key.digest_key(), Bytes::copy_from_slice(value.as_bytes()))
            .await
    }

    pub(super) async fn insert_deduped_batch_async(
        &self,
        items: &[(BlockTranslationKey, &str)],
    ) -> Result<()> {
        let staged_items: Vec<(DigestKey, Bytes)> = items
            .iter()
            .filter(|(_, text)| !text.trim().is_empty() && text.len() <= MAX_BLOCK_VALUE_BYTES)
            .map(|(key, text)| (key.digest_key(), Bytes::copy_from_slice(text.as_bytes())))
            .collect();
        self.store.insert_batch_async(staged_items).await
    }

    pub async fn insert_batch_async(&self, items: &[(BlockTranslationKey, String)]) -> Result<()> {
        let mut seen = HashSet::with_capacity(items.len());
        let mut staged_items: Vec<(DigestKey, Bytes)> = Vec::with_capacity(items.len());
        for (key, text) in items.iter().rev() {
            if text.trim().is_empty() || text.len() > MAX_BLOCK_VALUE_BYTES {
                continue;
            }
            let digest = key.digest_key();
            if seen.insert(digest) {
                staged_items.push((digest, Bytes::copy_from_slice(text.as_bytes())));
            }
        }
        staged_items.reverse();
        self.store.insert_batch_async(staged_items).await
    }

    pub async fn remove_async(&self, key: &BlockTranslationKey) -> Result<()> {
        self.store.remove_async(key.digest_key()).await
    }

    pub fn contains(&self, key: &BlockTranslationKey) -> bool {
        self.get(key).is_some()
    }

    pub fn clear(&self) -> Result<()> {
        self.store.clear_sync()
    }

    pub async fn clear_async(&self) -> Result<()> {
        self.store.clear_async().await
    }

    pub fn len(&self) -> usize {
        self.store.len_sync()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn decode_non_empty_utf8(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    (!text.trim().is_empty()).then(|| text.to_owned())
}

fn file_is_expired(file: &File, ttl: Option<Duration>) -> bool {
    let Some(ttl) = ttl else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age >= ttl)
}

// Refuse symlinks via `O_NOFOLLOW` on Unix and verify `fstat` `is_file()` on the opened fd.
fn open_cache_entry(path: &Path) -> io::Result<File> {
    let file = open_no_follow(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cache entry is not a regular file: {}", path.display()),
        ))
    }
}

#[cfg(unix)]
fn open_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_no_follow(path: &Path) -> io::Result<File> {
    File::open(path)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

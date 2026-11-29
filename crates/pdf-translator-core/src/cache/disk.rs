use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use tracing::{debug, warn};

use super::key::{BlockTranslationKey, RenderedPageKey, is_valid_hex_key};
use super::memory::MAX_BLOCK_VALUE_BYTES;
use crate::error::{Error, Result};

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);
const TEMP_PREFIX: &str = ".tmp-";

const DEFAULT_MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;
const DEFAULT_MAX_BLOCK_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ValidatedHexKey(String);

impl ValidatedHexKey {
    fn from_trusted(hex: &str) -> Self {
        debug_assert!(is_valid_hex_key(hex));
        Self(hex.to_owned())
    }

    fn try_from_str(hex: &str) -> Option<Self> {
        is_valid_hex_key(hex).then(|| Self(hex.to_owned()))
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy)]
struct DiskLimits {
    max_bytes: Option<u64>,
    max_entry_bytes: Option<u64>,
    ttl: Option<Duration>,
}

#[derive(Debug, Clone, Copy)]
struct DiskEntryMeta {
    len: u64,
    modified: SystemTime,
}

#[derive(Debug, Default)]
struct DiskIndex {
    entries: HashMap<ValidatedHexKey, DiskEntryMeta>,
    total_bytes: u64,
}

impl DiskIndex {
    fn record(&mut self, key: ValidatedHexKey, meta: DiskEntryMeta) {
        if let Some(previous) = self.entries.insert(key, meta) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.len);
        }
        self.total_bytes = self.total_bytes.saturating_add(meta.len);
    }

    fn remove(&mut self, key: &ValidatedHexKey) {
        if let Some(previous) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.len);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn purge_if_expired(&mut self, key: &ValidatedHexKey, path: &Path, ttl: Option<Duration>) {
        let expired = open_cache_entry(path)
            .ok()
            .is_some_and(|file| file_is_expired(&file, ttl));
        if !expired {
            return;
        }
        match fs::remove_file(path) {
            Ok(()) => self.remove(key),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.remove(key),
            Err(error) => {
                warn!(
                    "Failed to purge expired cache entry {}: {error}",
                    path.display()
                );
            }
        }
    }

    fn publish_and_enforce(
        &mut self,
        dir: &Path,
        limits: &DiskLimits,
        key: &ValidatedHexKey,
        temporary: &Path,
        destination: &Path,
        inserted_len: u64,
    ) -> Result<()> {
        let publish_result = (|| -> io::Result<()> {
            match fs::rename(temporary, destination) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                    ) && destination.exists() =>
                {
                    fs::remove_file(destination)?;
                    fs::rename(temporary, destination)?;
                }
                Err(error) => return Err(error),
            }
            sync_directory(dir)
        })();

        if let Err(error) = publish_result {
            let _ = fs::remove_file(temporary);
            return Err(Error::CacheWrite(format!(
                "Failed to atomically publish {}: {error}",
                destination.display()
            )));
        }

        let modified = fs::metadata(destination)
            .and_then(|meta| meta.modified())
            .unwrap_or_else(|_| SystemTime::now());
        self.record(
            key.clone(),
            DiskEntryMeta {
                len: inserted_len,
                modified,
            },
        );
        self.enforce_limits(dir, limits, key);
        Ok(())
    }

    fn enforce_limits(&mut self, dir: &Path, limits: &DiskLimits, protected: &ValidatedHexKey) {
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
            let expired: Vec<ValidatedHexKey> = self
                .entries
                .iter()
                .filter(|(key, meta)| {
                    *key != protected
                        && now
                            .duration_since(meta.modified)
                            .is_ok_and(|age| age >= ttl)
                })
                .map(|(key, _)| key.clone())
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

        let mut candidates: Vec<(SystemTime, ValidatedHexKey)> = self
            .entries
            .iter()
            .filter(|(key, _)| *key != protected)
            .map(|(key, meta)| (meta.modified, key.clone()))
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
    }

    fn clear_directory(&mut self, dir: &Path) -> Result<()> {
        let entries = fs::read_dir(dir)
            .map_err(|error| Error::CacheWrite(format!("Failed to read cache: {error}")))?;
        let mut removed_any = false;

        for entry in entries {
            let entry = entry
                .map_err(|error| Error::CacheWrite(format!("Failed to read cache: {error}")))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (is_valid_hex_key(&name) || name.starts_with(TEMP_PREFIX))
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
                removed_any = true;
            }
        }

        self.clear();
        if removed_any {
            sync_directory(dir)
                .map_err(|error| Error::CacheWrite(format!("Failed to persist clear: {error}")))?;
        }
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
            let Some(key) = ValidatedHexKey::try_from_str(name.as_ref()) else {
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

#[derive(Clone)]
struct HexDiskStore {
    inner: Arc<HexDiskStoreInner>,
}

struct HexDiskStoreInner {
    path: PathBuf,
    index: Mutex<DiskIndex>,
    limits: DiskLimits,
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

        Ok(Self {
            inner: Arc::new(HexDiskStoreInner {
                path: path.to_path_buf(),
                index: Mutex::new(index),
                limits,
            }),
        })
    }

    fn get(&self, key: &ValidatedHexKey) -> Option<Bytes> {
        let path = self.key_path(key);
        let mut file = match open_cache_entry(&path) {
            Ok(handle) => handle,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                warn!("Cache read error for {}: {error}", path.display());
                return None;
            }
        };

        if file_is_expired(&file, self.inner.limits.ttl) {
            drop(file);
            self.purge_expired_entry(key, &path);
            return None;
        }

        if let Some(max_entry_bytes) = self.inner.limits.max_entry_bytes {
            let Ok(metadata) = file.metadata() else {
                return None;
            };
            if metadata.len() > max_entry_bytes {
                warn!(
                    "Ignoring oversized disk cache entry {} ({} bytes > {} limit)",
                    path.display(),
                    metadata.len(),
                    max_entry_bytes
                );
                return None;
            }
        }

        let mut value = Vec::new();
        if let Err(error) = file.read_to_end(&mut value) {
            warn!("Cache read error for {}: {error}", path.display());
            return None;
        }
        if let Some(max_entry_bytes) = self.inner.limits.max_entry_bytes
            && u64::try_from(value.len()).unwrap_or(u64::MAX) > max_entry_bytes
        {
            return None;
        }
        Some(Bytes::from(value))
    }

    fn purge_expired_entry(&self, key: &ValidatedHexKey, path: &Path) {
        self.inner
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .purge_if_expired(key, path, self.inner.limits.ttl);
    }

    fn insert(&self, key: &ValidatedHexKey, value: &[u8]) -> Result<()> {
        let inserted_len = u64::try_from(value.len()).unwrap_or(u64::MAX);
        if let Some(max_entry_bytes) = self.inner.limits.max_entry_bytes
            && inserted_len > max_entry_bytes
        {
            return Err(Error::CacheWrite(format!(
                "Cache entry ({inserted_len} bytes) exceeds entry limit ({max_entry_bytes} bytes)"
            )));
        }

        let destination = self.key_path(key);
        let (temporary, mut file) = self.create_temporary_file()?;

        let staged = (|| -> io::Result<()> {
            file.write_all(value)?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);

        if let Err(error) = staged {
            let _ = fs::remove_file(&temporary);
            return Err(Error::CacheWrite(format!(
                "Failed to write temporary cache file for {}: {error}",
                destination.display()
            )));
        }

        self.inner
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .publish_and_enforce(
                &self.inner.path,
                &self.inner.limits,
                key,
                &temporary,
                &destination,
                inserted_len,
            )
    }

    fn clear(&self) -> Result<()> {
        self.inner
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_directory(&self.inner.path)
    }

    fn len(&self) -> usize {
        self.inner
            .index
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .len()
    }

    fn key_path(&self, key: &ValidatedHexKey) -> PathBuf {
        self.inner.path.join(key.as_str())
    }

    fn create_temporary_file(&self) -> Result<(PathBuf, File)> {
        for _ in 0..16 {
            let sequence = NEXT_TEMP_FILE.fetch_add(1, Ordering::Relaxed);
            let name = format!("{TEMP_PREFIX}{}-{sequence:016x}", std::process::id());
            let path = self.inner.path.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((path, file)),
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
}

/// Disk-based Layer-2 rendered-page cache using one atomically replaced file
/// per validated [`RenderedPageKey`].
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
        Ok(Self {
            store: HexDiskStore::open(
                path.as_ref(),
                DiskLimits {
                    max_bytes,
                    max_entry_bytes: None,
                    ttl,
                },
            )?,
        })
    }

    /// Lock-free read of an atomically published cache entry.
    ///
    /// Opens the handle with `O_NOFOLLOW` on Unix and verifies `fstat`
    /// `is_file()` on the opened descriptor to prevent symlink redirection.
    pub fn get(&self, key: &RenderedPageKey) -> Option<Bytes> {
        let hex = ValidatedHexKey::from_trusted(key.as_str());
        self.store.get(&hex)
    }

    /// Atomically write and publish `value` for `key`.
    ///
    /// Temp-file write and `fsync` run outside the index lock so concurrent
    /// readers and writers do not stall on file I/O. Only rename, directory
    /// sync, and budget-triggered eviction hold the mutex.
    pub fn insert(&self, key: &RenderedPageKey, value: &[u8]) -> Result<()> {
        let hex = ValidatedHexKey::from_trusted(key.as_str());
        self.store.insert(&hex, value)
    }

    pub fn contains(&self, key: &RenderedPageKey) -> bool {
        self.get(key).is_some()
    }

    pub fn clear(&self) -> Result<()> {
        self.store.clear()
    }

    pub fn len(&self) -> usize {
        self.store.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Disk-based Layer-1 text-block translation cache storing validated non-empty
/// UTF-8 translations under one atomically replaced file per
/// [`BlockTranslationKey`].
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
        Ok(Self {
            store: HexDiskStore::open(
                path.as_ref(),
                DiskLimits {
                    max_bytes,
                    max_entry_bytes: Some(u64::try_from(MAX_BLOCK_VALUE_BYTES).unwrap_or(u64::MAX)),
                    ttl,
                },
            )?,
        })
    }

    pub fn get(&self, key: &BlockTranslationKey) -> Option<String> {
        let hex = ValidatedHexKey::from_trusted(key.as_str());
        let bytes = self.store.get(&hex)?;
        let text = String::from_utf8(bytes.to_vec()).ok()?;
        (!text.trim().is_empty()).then_some(text)
    }

    pub fn insert(&self, key: &BlockTranslationKey, value: &str) -> Result<()> {
        if value.trim().is_empty() {
            return Err(Error::CacheWrite(
                "Refusing to cache an empty text-block translation".to_string(),
            ));
        }
        let hex = ValidatedHexKey::from_trusted(key.as_str());
        self.store.insert(&hex, value.as_bytes())
    }

    pub fn contains(&self, key: &BlockTranslationKey) -> bool {
        self.get(key).is_some()
    }

    pub fn clear(&self) -> Result<()> {
        self.store.clear()
    }

    pub fn len(&self) -> usize {
        self.store.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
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

/// Opens a cache entry refusing symlinks via `libc::O_NOFOLLOW` on Unix and
/// verifies `fstat` `is_file()` on the opened descriptor.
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

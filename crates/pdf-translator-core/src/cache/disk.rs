use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use tracing::{debug, warn};

use crate::error::{Error, Result};

static NEXT_TEMP_FILE: AtomicU64 = AtomicU64::new(0);
const CACHE_KEY_LEN: usize = 32;
const TEMP_PREFIX: &str = ".tmp-";

/// Default maximum total size of the on-disk cache: 512 MiB.
const DEFAULT_MAX_CACHE_BYTES: u64 = 512 * 1024 * 1024;
/// Default entry time-to-live: 30 days.
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Bounds enforced by [`DiskCache`]; `None` disables the corresponding bound.
#[derive(Debug, Clone, Copy)]
struct DiskLimits {
    max_bytes: Option<u64>,
    ttl: Option<Duration>,
}

/// Disk-based cache using one atomically replaced file per opaque cache key.
#[derive(Clone)]
pub struct DiskCache {
    inner: Arc<DiskCacheInner>,
}

struct DiskCacheInner {
    path: PathBuf,
    operations: RwLock<()>,
    limits: DiskLimits,
}

impl DiskCache {
    /// Opens the cache at `path` with the default bounds
    /// (`DEFAULT_MAX_CACHE_BYTES`, `DEFAULT_CACHE_TTL`).
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        Self::with_limits(path, Some(DEFAULT_MAX_CACHE_BYTES), Some(DEFAULT_CACHE_TTL))
    }

    /// Opens the cache at `path` with explicit bounds.
    ///
    /// `max_bytes` caps the total on-disk size; an insert that would exceed it
    /// evicts the oldest entries (by modified time) until the cache fits.
    /// `ttl` marks entries older than the duration stale: they read as misses
    /// and are purged opportunistically. `None` disables the corresponding
    /// bound.
    pub fn with_limits(
        path: impl AsRef<Path>,
        max_bytes: Option<u64>,
        ttl: Option<Duration>,
    ) -> Result<Self> {
        let path = path.as_ref();
        fs::create_dir_all(path).map_err(|error| {
            Error::CacheInit(format!(
                "Failed to create cache directory {}: {error}",
                path.display()
            ))
        })?;

        debug!("Opened disk cache at {}", path.display());

        Ok(Self {
            inner: Arc::new(DiskCacheInner {
                path: path.to_path_buf(),
                operations: RwLock::new(()),
                limits: DiskLimits { max_bytes, ttl },
            }),
        })
    }

    pub fn get(&self, key: &str) -> Option<Vec<u8>> {
        let path = self.key_path(key)?;
        let guard = self
            .inner
            .operations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Open first, then verify the *opened handle* (fstat): a symlink
        // swapped in between a path-based check and the read cannot redirect
        // it. On unix the open itself also refuses symlinks (O_NOFOLLOW).
        let opened = open_cache_entry(&path);
        let mut file = match opened {
            Ok(handle) => handle,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
            Err(error) => {
                warn!("Cache read error for {}: {error}", path.display());
                return None;
            }
        };

        // Stale entries read as misses; purge them outside the read lock.
        if self.is_expired(&file) {
            drop(file);
            drop(guard);
            self.purge_expired_entry(&path);
            return None;
        }

        let mut value = Vec::new();
        if let Err(error) = file.read_to_end(&mut value) {
            warn!("Cache read error for {}: {error}", path.display());
            return None;
        }
        Some(value)
    }

    /// True when the entry held by `file` is older than the configured TTL.
    fn is_expired(&self, file: &File) -> bool {
        let Some(ttl) = self.inner.limits.ttl else {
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

    /// Best-effort removal of an entry that was stale when opened. Re-verifies
    /// staleness under the write lock so a concurrently replaced entry is not
    /// deleted.
    fn purge_expired_entry(&self, path: &Path) {
        let _guard = self
            .inner
            .operations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let expired = open_cache_entry(path)
            .ok()
            .is_some_and(|file| self.is_expired(&file));
        if !expired {
            return;
        }
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                warn!(
                    "Failed to purge expired cache entry {}: {error}",
                    path.display()
                );
            }
        }
    }

    pub fn insert(&self, key: &str, value: &[u8]) -> Result<()> {
        let destination = self.validated_key_path(key)?;
        let _guard = self
            .inner
            .operations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (temporary, mut file) = self.create_temporary_file()?;

        let write_result = (|| -> io::Result<()> {
            file.write_all(value)?;
            file.sync_all()?;
            drop(file);

            match fs::rename(&temporary, &destination) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                    ) && destination.exists() =>
                {
                    fs::remove_file(&destination)?;
                    fs::rename(&temporary, &destination)?;
                }
                Err(error) => return Err(error),
            }
            sync_directory(&self.inner.path)
        })();

        if let Err(error) = write_result {
            let _ = fs::remove_file(&temporary);
            return Err(Error::CacheWrite(format!(
                "Failed to atomically write {}: {error}",
                destination.display()
            )));
        }

        // Still under the write lock: enforce size/TTL bounds atomically.
        self.enforce_limits(&destination, value.len() as u64);

        Ok(())
    }

    pub fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn remove(&self, key: &str) -> Result<()> {
        let path = self.validated_key_path(key)?;
        let _guard = self
            .inner
            .operations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        match fs::remove_file(&path) {
            Ok(()) => sync_directory(&self.inner.path)
                .map_err(|error| Error::CacheWrite(format!("Failed to persist removal: {error}"))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Error::CacheWrite(format!(
                "Failed to remove {}: {error}",
                path.display()
            ))),
        }
    }

    pub fn clear(&self) -> Result<()> {
        let _guard = self
            .inner
            .operations
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entries = fs::read_dir(&self.inner.path)
            .map_err(|error| Error::CacheWrite(format!("Failed to read cache: {error}")))?;
        let mut removed_any = false;

        for entry in entries {
            let entry = entry
                .map_err(|error| Error::CacheWrite(format!("Failed to read cache: {error}")))?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if (is_valid_key(&name) || name.starts_with(TEMP_PREFIX))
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

        if removed_any {
            sync_directory(&self.inner.path)
                .map_err(|error| Error::CacheWrite(format!("Failed to persist clear: {error}")))?;
        }
        Ok(())
    }

    pub fn size_on_disk(&self) -> u64 {
        self.cache_files()
            .filter_map(|entry| entry.metadata().ok().map(|m| m.len()))
            .sum()
    }

    pub fn len(&self) -> usize {
        self.cache_files().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn key_path(&self, key: &str) -> Option<PathBuf> {
        is_valid_key(key).then(|| self.inner.path.join(key))
    }

    fn validated_key_path(&self, key: &str) -> Result<PathBuf> {
        self.key_path(key).ok_or_else(|| {
            Error::CacheWrite(
                "Cache key must be exactly 32 lowercase hexadecimal characters".into(),
            )
        })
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

    /// Enforces the configured size and TTL bounds. Must be called with the
    /// write lock held (it takes no lock itself). Expired entries are purged
    /// first, then the oldest entries by modified time are evicted until the
    /// cache fits within `max_bytes`. Removals are best-effort: entries that
    /// fail to unlink are skipped, and the entry just written is never a
    /// candidate.
    fn enforce_limits(&self, destination: &Path, inserted_len: u64) {
        let (max_bytes, ttl) = (self.inner.limits.max_bytes, self.inner.limits.ttl);
        if max_bytes.is_none() && ttl.is_none() {
            return;
        }

        let now = SystemTime::now();
        let mut entries: Vec<(SystemTime, PathBuf, u64)> = Vec::new();
        let mut total = inserted_len;
        for entry in self.cache_files_locked() {
            let path = entry.path();
            if path == destination {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            total = total.saturating_add(metadata.len());
            entries.push((modified, path, metadata.len()));
        }

        if let Some(ttl) = ttl {
            entries.retain(|(modified, path, len)| {
                if now.duration_since(*modified).is_ok_and(|age| age >= ttl) {
                    if fs::remove_file(path).is_ok() {
                        total = total.saturating_sub(*len);
                    }
                    false
                } else {
                    true
                }
            });
        }

        if let Some(max_bytes) = max_bytes
            && total > max_bytes
        {
            entries.sort_by_key(|(modified, _, _)| *modified);
            for (_, path, len) in entries {
                if total <= max_bytes {
                    break;
                }
                if fs::remove_file(path).is_ok() {
                    total = total.saturating_sub(len);
                }
            }
        }
    }

    /// Lists valid cache entries without taking the operations lock; callers
    /// must already hold it (read or write) so the listing cannot race with
    /// mutation.
    fn cache_files_locked(&self) -> Vec<fs::DirEntry> {
        let Ok(entries) = fs::read_dir(&self.inner.path) else {
            return Vec::new();
        };
        entries
            .filter_map(std::result::Result::ok)
            .filter(|entry| {
                is_valid_key(&entry.file_name().to_string_lossy())
                    && entry.file_type().is_ok_and(|kind| kind.is_file())
            })
            .collect()
    }

    fn cache_files(&self) -> impl Iterator<Item = fs::DirEntry> {
        let _guard = self
            .inner
            .operations
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cache_files_locked().into_iter()
    }
}

fn is_valid_key(key: &str) -> bool {
    key.len() == CACHE_KEY_LEN
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Opens a cache entry and verifies the *opened handle* is a regular file.
///
/// The verification uses fstat on the handle rather than a path-based check,
/// so a symlink swapped in between check and read can no longer redirect the
/// read. On unix the open additionally passes `O_NOFOLLOW`, refusing a symlink
/// at the final path component outright.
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

/// `O_NOFOLLOW` for `custom_flags`, hardcoded because `libc` is not a
/// dependency: Linux and Android define it as `0o200000` (0x20000), Apple
/// platforms as `0o000400` (0x000100).
#[cfg(any(target_os = "linux", target_os = "android"))]
const O_NOFOLLOW: i32 = 0o200_000;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
const O_NOFOLLOW: i32 = 0o000_400;

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
))]
fn open_no_follow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

/// Platforms without a hardcoded `O_NOFOLLOW` value: plain open, with the
/// fstat-regular-file check in [`open_cache_entry`] as the available guard.
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos"
)))]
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

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    const KEY: &str = "0123456789abcdef0123456789abcdef";
    const OTHER_KEY: &str = "fedcba9876543210fedcba9876543210";
    const THIRD_KEY: &str = "abcdef0123456789abcdef0123456789";

    #[test]
    fn entries_persist_and_can_be_replaced_and_removed() {
        let directory = tempfile::tempdir().expect("temp directory");
        let cache = DiskCache::new(directory.path()).expect("cache");

        cache.insert(KEY, b"first").expect("initial insert");
        cache.insert(KEY, b"second").expect("replacement insert");
        assert_eq!(cache.get(KEY).as_deref(), Some(b"second".as_slice()));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.size_on_disk(), 6);

        drop(cache);
        let reopened = DiskCache::new(directory.path()).expect("reopen cache");
        assert_eq!(reopened.get(KEY).as_deref(), Some(b"second".as_slice()));
        reopened.remove(KEY).expect("remove");
        reopened.remove(KEY).expect("idempotent remove");
        assert!(reopened.is_empty());
    }

    #[test]
    fn incomplete_temporary_files_are_never_cache_hits() {
        let directory = tempfile::tempdir().expect("temp directory");
        let cache = DiskCache::new(directory.path()).expect("cache");
        fs::write(directory.path().join(".tmp-interrupted"), b"partial").expect("partial write");

        assert_eq!(cache.get(KEY), None);
        assert!(!cache.contains(KEY));
        assert_eq!(cache.len(), 0);

        cache.clear().expect("clear temporary files");
        assert!(!directory.path().join(".tmp-interrupted").exists());
    }

    #[test]
    fn independent_handles_publish_only_complete_values() {
        let directory = tempfile::tempdir().expect("temp directory");
        let first = DiskCache::new(directory.path()).expect("first handle");
        let second = DiskCache::new(directory.path()).expect("second handle");
        let first_value = vec![b'a'; 16 * 1024];
        let second_value = vec![b'b'; 16 * 1024];

        let first_writer = {
            let value = first_value.clone();
            std::thread::spawn(move || {
                for _ in 0..8 {
                    first.insert(KEY, &value).expect("first writer");
                }
            })
        };
        let second_writer = {
            let value = second_value.clone();
            std::thread::spawn(move || {
                for _ in 0..8 {
                    second.insert(KEY, &value).expect("second writer");
                }
            })
        };
        first_writer.join().expect("first thread");
        second_writer.join().expect("second thread");

        let reopened = DiskCache::new(directory.path()).expect("reopened handle");
        let stored = reopened.get(KEY).expect("published value");
        assert!(stored == first_value || stored == second_value);
    }

    #[test]
    fn invalid_keys_cannot_address_paths_outside_cache() {
        let directory = tempfile::tempdir().expect("temp directory");
        let cache = DiskCache::new(directory.path().join("cache")).expect("cache");
        let outside = directory.path().join("outside");
        fs::write(&outside, b"keep").expect("outside file");

        assert!(cache.insert("../outside", b"overwrite").is_err());
        assert_eq!(cache.get("../outside"), None);
        assert!(cache.remove("../outside").is_err());
        assert_eq!(fs::read(outside).expect("outside contents"), b"keep");
    }

    #[test]
    fn clear_removes_entries_but_preserves_unowned_files() {
        let directory = tempfile::tempdir().expect("temp directory");
        let cache = DiskCache::new(directory.path()).expect("cache");
        cache.insert(KEY, b"one").expect("first insert");
        cache.insert(OTHER_KEY, b"two").expect("second insert");
        fs::write(directory.path().join("README"), b"unowned").expect("unowned file");

        cache.clear().expect("clear");

        assert!(cache.is_empty());
        assert_eq!(
            fs::read(directory.path().join("README")).expect("unowned contents"),
            b"unowned"
        );
    }

    #[cfg(unix)]
    #[test]
    fn get_does_not_follow_symlink_entries() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().expect("temp directory");
        let cache = DiskCache::new(directory.path()).expect("cache");
        let secret = directory.path().join("secret.txt");
        fs::write(&secret, b"secret").expect("write secret file");
        symlink(&secret, directory.path().join(KEY)).expect("create symlink entry");

        assert_eq!(cache.get(KEY), None);
        assert!(!cache.contains(KEY));
        // The symlink must be neither followed nor removed.
        assert!(fs::symlink_metadata(directory.path().join(KEY)).is_ok());
        assert_eq!(fs::read(&secret).expect("read secret"), b"secret");
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn eviction_removes_oldest_entries_when_over_budget() {
        let directory = tempfile::tempdir().expect("temp directory");
        // 20-byte budget: two 8-byte entries fit; the third insert must evict
        // the oldest (by modified time) of the earlier two.
        let cache = DiskCache::with_limits(directory.path(), Some(20), None).expect("cache");

        cache.insert(KEY, b"aaaaaaaa").expect("insert first");
        age_entry(&directory.path().join(KEY), 315_542_800);
        cache.insert(OTHER_KEY, b"bbbbbbbb").expect("insert second");
        age_entry(&directory.path().join(OTHER_KEY), 315_552_800);
        cache.insert(THIRD_KEY, b"cccccccc").expect("insert third");

        assert_eq!(cache.get(KEY), None);
        assert_eq!(
            cache.get(OTHER_KEY).as_deref(),
            Some(b"bbbbbbbb".as_slice())
        );
        assert_eq!(
            cache.get(THIRD_KEY).as_deref(),
            Some(b"cccccccc".as_slice())
        );
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.size_on_disk(), 16);
    }

    #[test]
    fn expired_entries_are_not_returned_and_are_purged() {
        let directory = tempfile::tempdir().expect("temp directory");
        let cache = DiskCache::with_limits(directory.path(), None, Some(Duration::from_secs(60)))
            .expect("cache");

        cache.insert(KEY, b"fresh").expect("insert");
        assert_eq!(cache.get(KEY).as_deref(), Some(b"fresh".as_slice()));

        let path = directory.path().join(KEY);
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open entry to age it");
        file.set_modified(SystemTime::now() - Duration::from_secs(120))
            .expect("age entry past TTL");

        assert_eq!(cache.get(KEY), None);
        assert!(!path.exists(), "stale entry should be purged by get");
        assert_eq!(cache.len(), 0);
    }

    /// Pins `path`'s modified time to a fixed, unambiguous instant so eviction
    /// order is deterministic regardless of filesystem timestamp granularity
    /// (values are even and well past 1980 for FAT-style rounding).
    fn age_entry(path: &Path, unix_seconds: u64) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("open entry to age it");
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(unix_seconds))
            .expect("set modified time");
    }
}

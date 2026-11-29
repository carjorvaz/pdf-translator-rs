mod disk;
mod key;
mod memory;

pub use disk::{BlockDiskCache, DiskCache};
pub use key::{
    BLOCK_CACHE_VERSION, BlockTranslationKey, ContentKey, RENDER_CACHE_VERSION, RenderedPageKey,
};
pub use memory::{BlockMemoryCache, MAX_BLOCK_VALUE_BYTES, MemoryCache};

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use tracing::{Instrument, info_span};

use crate::config::CacheConfig;
use crate::error::Result;

const BLOCK_CACHE_SUBDIR: &str = "blocks";

/// Combined two-layer (Layer-1 text blocks + Layer-2 rendered pages) memory
/// and disk cache cheaply shareable across translators via `Arc`.
#[derive(Clone)]
pub struct TranslationCache {
    inner: Arc<TranslationCacheInner>,
}

struct TranslationCacheInner {
    memory: Option<MemoryCache>,
    disk: Option<DiskCache>,
    block_memory: Option<BlockMemoryCache>,
    block_disk: Option<BlockDiskCache>,
}

impl TranslationCache {
    pub fn new(config: &CacheConfig) -> Result<Self> {
        let mut config = config.clone();
        config.normalize();

        let memory = config
            .memory_enabled
            .then(|| MemoryCache::new(config.memory_max_mb, config.memory_ttl_seconds));
        let block_memory = config
            .memory_enabled
            .then(|| BlockMemoryCache::new(config.memory_max_mb, config.memory_ttl_seconds));

        let (disk, block_disk) = if config.disk_enabled {
            let path = config
                .disk_path
                .clone()
                .unwrap_or_else(crate::util::translation_cache_path);
            let page_disk = DiskCache::new(&path)?;
            let block_disk = BlockDiskCache::new(path.join(BLOCK_CACHE_SUBDIR))?;
            (Some(page_disk), Some(block_disk))
        } else {
            (None, None)
        };

        Ok(Self {
            inner: Arc::new(TranslationCacheInner {
                memory,
                disk,
                block_memory,
                block_disk,
            }),
        })
    }

    pub async fn get(&self, key: &RenderedPageKey) -> Option<Bytes> {
        let span = info_span!(
            "cache_get",
            key_prefix = &key.as_str()[..8],
            layer = tracing::field::Empty,
            bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        async {
            let started = Instant::now();
            if let Some(memory) = &self.inner.memory
                && let Some(value) = memory.get(key).await
            {
                let span = tracing::Span::current();
                span.record("layer", "memory");
                span.record("bytes", value.len());
                span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                return Some(value);
            }

            if let Some(disk) = self.inner.disk.clone() {
                let disk_key = key.clone();
                let disk_result = tokio::task::spawn_blocking(move || disk.get(&disk_key))
                    .await
                    .ok()
                    .flatten();

                if let Some(value) = disk_result {
                    if let Some(memory) = &self.inner.memory {
                        memory.insert(key.clone(), value.clone()).await;
                    }
                    let span = tracing::Span::current();
                    span.record("layer", "disk");
                    span.record("bytes", value.len());
                    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    return Some(value);
                }
            }

            let span = tracing::Span::current();
            span.record("layer", "miss");
            span.record("bytes", 0usize);
            span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
            None
        }
        .instrument(span)
        .await
    }

    pub async fn insert(&self, key: &RenderedPageKey, value: impl Into<Bytes>) {
        let value = value.into();
        let span = info_span!(
            "cache_insert",
            key_prefix = &key.as_str()[..8],
            bytes = value.len(),
            duration_ms = tracing::field::Empty,
        );
        async {
            let started = Instant::now();
            let memory_fut = async {
                if let Some(memory) = &self.inner.memory {
                    memory.insert(key.clone(), value.clone()).await;
                }
            };
            let disk_fut = async {
                if let Some(disk) = self.inner.disk.clone() {
                    let disk_key = key.clone();
                    let disk_value = value.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(e) = disk.insert(&disk_key, &disk_value) {
                            tracing::warn!("Failed to write to disk cache: {e}");
                        }
                    })
                    .await;
                }
            };
            tokio::join!(memory_fut, disk_fut);
            tracing::Span::current()
                .record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        }
        .instrument(span)
        .await;
    }

    /// Look up a translated text block in the Layer-1 memory/disk cache.
    pub async fn get_block(&self, key: &BlockTranslationKey) -> Option<String> {
        let span = info_span!(
            "block_cache_get",
            key_prefix = &key.as_str()[..8],
            layer = tracing::field::Empty,
            bytes = tracing::field::Empty,
            duration_ms = tracing::field::Empty,
        );
        async {
            let started = Instant::now();
            if let Some(memory) = &self.inner.block_memory
                && let Some(value) = memory.get(key).await
            {
                let span = tracing::Span::current();
                span.record("layer", "memory");
                span.record("bytes", value.len());
                span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                return Some(value);
            }

            if let Some(disk) = self.inner.block_disk.clone() {
                let disk_key = key.clone();
                let disk_result = tokio::task::spawn_blocking(move || disk.get(&disk_key))
                    .await
                    .ok()
                    .flatten();

                if let Some(value) = disk_result {
                    if let Some(memory) = &self.inner.block_memory {
                        memory.insert(key.clone(), &value).await;
                    }
                    let span = tracing::Span::current();
                    span.record("layer", "disk");
                    span.record("bytes", value.len());
                    span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    return Some(value);
                }
            }

            let span = tracing::Span::current();
            span.record("layer", "miss");
            span.record("bytes", 0usize);
            span.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
            None
        }
        .instrument(span)
        .await
    }

    /// Store a non-empty translated text block in the Layer-1 memory/disk cache.
    ///
    /// Blank or oversized strings are ignored so failed or degenerate outputs
    /// never poison the cache.
    pub async fn insert_block(&self, key: &BlockTranslationKey, value: &str) {
        if value.trim().is_empty() || value.len() > MAX_BLOCK_VALUE_BYTES {
            return;
        }
        let span = info_span!(
            "block_cache_insert",
            key_prefix = &key.as_str()[..8],
            bytes = value.len(),
            duration_ms = tracing::field::Empty,
        );
        async {
            let started = Instant::now();
            let memory_fut = async {
                if let Some(memory) = &self.inner.block_memory {
                    memory.insert(key.clone(), value).await;
                }
            };
            let disk_fut = async {
                if let Some(disk) = self.inner.block_disk.clone() {
                    let disk_key = key.clone();
                    let disk_value = value.to_owned();
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(e) = disk.insert(&disk_key, &disk_value) {
                            tracing::warn!("Failed to write block to disk cache: {e}");
                        }
                    })
                    .await;
                }
            };
            tokio::join!(memory_fut, disk_fut);
            tracing::Span::current()
                .record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        }
        .instrument(span)
        .await;
    }

    /// Clear both Layer-2 rendered-page and Layer-1 text-block caches across
    /// memory and disk, offloading blocking filesystem removal to the blocking
    /// thread pool.
    pub async fn clear(&self) {
        if let Some(memory) = &self.inner.memory {
            memory.clear();
        }
        if let Some(block_memory) = &self.inner.block_memory {
            block_memory.clear();
        }

        let page_disk_fut = async {
            if let Some(disk) = self.inner.disk.clone() {
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = disk.clear() {
                        tracing::warn!("Failed to clear disk cache: {e}");
                    }
                })
                .await;
            }
        };
        let block_disk_fut = async {
            if let Some(block_disk) = self.inner.block_disk.clone() {
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = block_disk.clear() {
                        tracing::warn!("Failed to clear block disk cache: {e}");
                    }
                })
                .await;
            }
        };
        tokio::join!(page_disk_fut, block_disk_fut);
    }
}

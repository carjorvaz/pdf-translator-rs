mod disk;
mod key;
mod memory;

use disk::BlockDiskLookup;
pub(crate) use disk::clear_directory_standalone;
pub use disk::{BlockDiskCache, DiskCache, MAX_PAGE_CACHE_ENTRY_BYTES};
pub use key::{
    BLOCK_CACHE_VERSION, BlockTranslationKey, ContentKey, DigestKey, RENDER_CACHE_VERSION,
    RenderedPageKey,
};
pub use memory::{
    BlockMemoryCache, BoundedCacheActor, BoundedCacheConfig, DEFAULT_CACHE_CHANNEL_CAPACITY,
    DEFAULT_MAX_CACHE_ENTRIES, MAX_BLOCK_VALUE_BYTES, MAX_CACHE_CHANNEL_CAPACITY, MemoryCache,
};

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures::stream::{self, StreamExt};
use tracing::{Instrument, error, info_span, warn};

use crate::config::{CacheConfig, DiskCachePolicy, MemoryCachePolicy};
use crate::error::Result;

const BLOCK_CACHE_SUBDIR: &str = "blocks";
const PDF_HEADER_MAGIC: &[u8] = b"%PDF-";
const PDF_EOF_MARKER: &[u8] = b"%%EOF";
const PDF_EOF_SCAN_TAIL_BYTES: usize = 1024;
const MAX_CONCURRENT_BLOCK_CACHE_INSERTS: usize = 4;

#[must_use]
pub fn is_valid_pdf_payload(bytes: &[u8]) -> bool {
    if bytes.is_empty()
        || u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_PAGE_CACHE_ENTRY_BYTES
    {
        return false;
    }
    if !bytes.starts_with(PDF_HEADER_MAGIC) {
        return false;
    }
    let tail_start = bytes.len().saturating_sub(PDF_EOF_SCAN_TAIL_BYTES);
    bytes[tail_start..]
        .windows(PDF_EOF_MARKER.len())
        .any(|window| window == PDF_EOF_MARKER)
}

#[derive(Clone)]
pub struct TranslationCache {
    inner: Arc<TranslationCacheInner>,
}

struct MemoryLayers {
    pages: MemoryCache,
    blocks: BlockMemoryCache,
}

struct DiskLayers {
    pages: DiskCache,
    blocks: BlockDiskCache,
}

struct TranslationCacheInner {
    memory: Option<MemoryLayers>,
    disk: Option<DiskLayers>,
}

impl TranslationCache {
    pub fn new(config: &CacheConfig) -> Result<Self> {
        let mut config = config.clone();
        config.normalize();
        Self::from_policies(config.memory_policy(), config.disk_policy())
    }

    pub fn from_policies(memory: MemoryCachePolicy, disk: DiskCachePolicy) -> Result<Self> {
        let memory = match memory {
            MemoryCachePolicy::Disabled => None,
            MemoryCachePolicy::Enabled { max_mb, ttl } => {
                let ttl_seconds = ttl.map_or(0, |duration| duration.as_secs());
                Some(MemoryLayers {
                    pages: MemoryCache::new(max_mb, ttl_seconds),
                    blocks: BlockMemoryCache::new(max_mb, ttl_seconds),
                })
            }
        };

        let disk = match disk {
            DiskCachePolicy::Disabled => None,
            DiskCachePolicy::Enabled { path } => Some(DiskLayers {
                pages: DiskCache::new(&path)?,
                blocks: BlockDiskCache::new(path.join(BLOCK_CACHE_SUBDIR))?,
            }),
        };

        Ok(Self {
            inner: Arc::new(TranslationCacheInner { memory, disk }),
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
                && let Some(value) = memory.pages.get(key).await
            {
                if is_valid_pdf_payload(&value) {
                    let current = tracing::Span::current();
                    current.record("layer", "memory");
                    current.record("bytes", value.len());
                    current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                    return Some(value);
                }
                warn!(
                    key_prefix = &key.as_str()[..8],
                    "Evicting corrupt PDF bytes from Layer-2 memory cache"
                );
                memory.pages.remove(key).await;
            }

            if let Some(disk) = &self.inner.disk {
                match disk.pages.get_async(key).await {
                    Ok(Some(value)) => {
                        if !is_valid_pdf_payload(&value) {
                            warn!(
                                key_prefix = &key.as_str()[..8],
                                bytes = value.len(),
                                "Refusing corrupt or truncated PDF bytes from Layer-2 disk cache"
                            );
                            if let Err(error) = disk.pages.remove_async(key).await {
                                warn!("Failed to purge corrupt disk cache entry: {error}");
                            }
                            let current = tracing::Span::current();
                            current.record("layer", "corrupt");
                            current.record("bytes", 0usize);
                            current
                                .record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                            return None;
                        }

                        if let Some(memory) = &self.inner.memory {
                            memory.pages.insert(*key, value.clone()).await;
                        }
                        let current = tracing::Span::current();
                        current.record("layer", "disk");
                        current.record("bytes", value.len());
                        current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                        return Some(value);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        error!(
                            key_prefix = &key.as_str()[..8],
                            error = %err,
                            "Layer-2 disk cache read failed"
                        );
                    }
                }
            }

            let current = tracing::Span::current();
            current.record("layer", "miss");
            current.record("bytes", 0usize);
            current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
            None
        }
        .instrument(span)
        .await
    }

    pub async fn insert(&self, key: &RenderedPageKey, value: impl Into<Bytes>) {
        let value = value.into();
        if !is_valid_pdf_payload(&value) {
            warn!(
                key_prefix = &key.as_str()[..8],
                bytes = value.len(),
                "Refusing to cache invalid PDF payload"
            );
            return;
        }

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
                    memory.pages.insert(*key, value.clone()).await;
                }
            };
            let disk_fut = async {
                if let Some(disk) = &self.inner.disk
                    && let Err(error) = disk.pages.insert_async(key, value.clone()).await
                {
                    warn!("Failed to write to disk cache: {error}");
                }
            };
            tokio::join!(memory_fut, disk_fut);
            tracing::Span::current()
                .record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        }
        .instrument(span)
        .await;
    }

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
            if let Some(memory) = &self.inner.memory
                && let Some(value) = memory.blocks.get(key).await
            {
                let current = tracing::Span::current();
                current.record("layer", "memory");
                current.record("bytes", value.len());
                current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                return Some(value);
            }

            if let Some(disk) = &self.inner.disk {
                match disk.blocks.lookup_async(key).await {
                    Ok(BlockDiskLookup::Hit(value)) => {
                        if let Some(memory) = &self.inner.memory {
                            memory.blocks.insert(*key, &value).await;
                        }
                        let current = tracing::Span::current();
                        current.record("layer", "disk");
                        current.record("bytes", value.len());
                        current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                        return Some(value);
                    }
                    Ok(BlockDiskLookup::Corrupt) => {
                        let current = tracing::Span::current();
                        current.record("layer", "corrupt");
                        current.record("bytes", 0usize);
                        current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
                        return None;
                    }
                    Ok(BlockDiskLookup::Miss) => {}
                    Err(err) => {
                        error!(
                            key_prefix = &key.as_str()[..8],
                            error = %err,
                            "Layer-1 block disk cache read failed"
                        );
                    }
                }
            }

            let current = tracing::Span::current();
            current.record("layer", "miss");
            current.record("bytes", 0usize);
            current.record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
            None
        }
        .instrument(span)
        .await
    }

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
                if let Some(memory) = &self.inner.memory {
                    memory.blocks.insert(*key, value).await;
                }
            };
            let disk_fut = async {
                if let Some(disk) = &self.inner.disk
                    && let Err(error) = disk.blocks.insert_async(key, value).await
                {
                    warn!("Failed to write block to disk cache: {error}");
                }
            };
            tokio::join!(memory_fut, disk_fut);
            tracing::Span::current()
                .record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        }
        .instrument(span)
        .await;
    }

    pub async fn insert_blocks_batch(&self, blocks: &[(BlockTranslationKey, String)]) {
        if blocks.is_empty() {
            return;
        }
        let mut seen = HashSet::with_capacity(blocks.len());
        let mut deduped: Vec<(BlockTranslationKey, &str)> = Vec::with_capacity(blocks.len());
        for (key, text) in blocks.iter().rev() {
            if text.trim().is_empty() || text.len() > MAX_BLOCK_VALUE_BYTES {
                continue;
            }
            if seen.insert(*key) {
                deduped.push((*key, text.as_str()));
            }
        }
        if deduped.is_empty() {
            return;
        }
        deduped.reverse();

        let span = info_span!(
            "block_cache_insert",
            blocks = deduped.len(),
            duration_ms = tracing::field::Empty,
        );
        async {
            let started = Instant::now();
            let memory_fut = async {
                if let Some(memory) = &self.inner.memory {
                    stream::iter(&deduped)
                        .for_each_concurrent(MAX_CONCURRENT_BLOCK_CACHE_INSERTS, |&(key, text)| {
                            let cache = memory.blocks.clone();
                            async move {
                                cache.insert(key, text).await;
                            }
                        })
                        .await;
                }
            };
            let disk_fut = async {
                if let Some(disk) = &self.inner.disk
                    && let Err(error) = disk.blocks.insert_deduped_batch_async(&deduped).await
                {
                    warn!("Failed to write block batch to disk cache: {error}");
                }
            };
            tokio::join!(memory_fut, disk_fut);
            tracing::Span::current()
                .record("duration_ms", started.elapsed().as_secs_f64() * 1_000.0);
        }
        .instrument(span)
        .await;
    }

    pub async fn clear(&self) {
        let memory_pages_fut = async {
            if let Some(memory) = &self.inner.memory {
                memory.pages.clear_async().await;
            }
        };
        let memory_blocks_fut = async {
            if let Some(memory) = &self.inner.memory {
                memory.blocks.clear_async().await;
            }
        };
        let disk_pages_fut = async {
            if let Some(disk) = &self.inner.disk
                && let Err(error) = disk.pages.clear_async().await
            {
                warn!("Failed to clear disk cache: {error}");
            }
        };
        let disk_blocks_fut = async {
            if let Some(disk) = &self.inner.disk
                && let Err(error) = disk.blocks.clear_async().await
            {
                warn!("Failed to clear block disk cache: {error}");
            }
        };
        tokio::join!(
            memory_pages_fut,
            memory_blocks_fut,
            disk_pages_fut,
            disk_blocks_fut
        );
    }
}

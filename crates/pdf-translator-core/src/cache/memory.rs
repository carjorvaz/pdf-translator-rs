use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use moka::future::Cache;

use super::key::{BlockTranslationKey, RenderedPageKey};
use crate::config::{MAX_MEMORY_MAX_MB, MIN_MEMORY_MAX_MB};

/// Upper bound on a single cached Layer-1 text-block translation in bytes.
pub const MAX_BLOCK_VALUE_BYTES: usize = 1024 * 1024;
const MIN_BLOCK_MEMORY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BLOCK_MEMORY_BYTES: u64 = 64 * 1024 * 1024;

/// Lock-free in-memory Layer-2 rendered-page cache using moka with byte-size
/// eviction and zero-copy `Bytes` handles.
pub struct MemoryCache {
    cache: Cache<RenderedPageKey, Bytes>,
}

impl MemoryCache {
    pub fn new(max_mb: u64, ttl_seconds: u64) -> Self {
        let clamped_mb = max_mb.clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
        let max_bytes = clamped_mb.saturating_mul(1024 * 1024);

        let mut builder = Cache::builder().max_capacity(max_bytes).weigher(
            |_key: &RenderedPageKey, value: &Bytes| -> u32 {
                value.len().try_into().unwrap_or(u32::MAX)
            },
        );

        if ttl_seconds > 0 {
            builder = builder.time_to_live(Duration::from_secs(ttl_seconds));
        }

        Self {
            cache: builder.build(),
        }
    }

    pub async fn get(&self, key: &RenderedPageKey) -> Option<Bytes> {
        self.cache.get(key).await
    }

    pub async fn insert(&self, key: RenderedPageKey, value: Bytes) {
        self.cache.insert(key, value).await;
    }

    pub fn clear(&self) {
        self.cache.invalidate_all();
    }
}

/// Lock-free in-memory Layer-1 text-block translation cache using moka with
/// bounded byte capacity and explicit entry size limits.
pub struct BlockMemoryCache {
    cache: Cache<BlockTranslationKey, Arc<str>>,
}

impl BlockMemoryCache {
    pub fn new(max_mb: u64, ttl_seconds: u64) -> Self {
        let clamped_mb = max_mb.clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
        let max_bytes = (clamped_mb / 4)
            .saturating_mul(1024 * 1024)
            .clamp(MIN_BLOCK_MEMORY_BYTES, MAX_BLOCK_MEMORY_BYTES);

        let mut builder = Cache::builder().max_capacity(max_bytes).weigher(
            |_key: &BlockTranslationKey, value: &Arc<str>| -> u32 {
                value.len().try_into().unwrap_or(u32::MAX)
            },
        );

        if ttl_seconds > 0 {
            builder = builder.time_to_live(Duration::from_secs(ttl_seconds));
        }

        Self {
            cache: builder.build(),
        }
    }

    pub async fn get(&self, key: &BlockTranslationKey) -> Option<String> {
        self.cache
            .get(key)
            .await
            .map(|text| text.as_ref().to_owned())
    }

    pub async fn insert(&self, key: BlockTranslationKey, value: &str) {
        if value.trim().is_empty() || value.len() > MAX_BLOCK_VALUE_BYTES {
            return;
        }
        self.cache.insert(key, Arc::from(value)).await;
    }

    pub fn clear(&self) {
        self.cache.invalidate_all();
    }
}

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::time::{Duration, Instant as StdInstant};

use bytes::Bytes;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant as TokioInstant;

use super::key::{BlockTranslationKey, RenderedPageKey};
use crate::config::{MAX_MEMORY_MAX_MB, MIN_MEMORY_MAX_MB};

pub const MAX_BLOCK_VALUE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_CACHE_CHANNEL_CAPACITY: usize = 1024;
pub const MAX_CACHE_CHANNEL_CAPACITY: usize = 16_384;
pub const DEFAULT_MAX_CACHE_ENTRIES: usize = 65_536;
const MIN_BLOCK_MEMORY_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BLOCK_MEMORY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_PAGE_VALUE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EXPIRED_SWEEP_STEPS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundedCacheConfig {
    pub max_bytes: u64,
    pub max_entry_bytes: u64,
    pub max_entries: usize,
    pub ttl: Option<Duration>,
    pub channel_capacity: usize,
}

impl BoundedCacheConfig {
    #[must_use]
    pub const fn new(max_bytes: u64) -> Self {
        let clamped_bytes = if max_bytes == 0 { 1 } else { max_bytes };
        Self {
            max_bytes: clamped_bytes,
            max_entry_bytes: clamped_bytes,
            max_entries: DEFAULT_MAX_CACHE_ENTRIES,
            ttl: None,
            channel_capacity: DEFAULT_CACHE_CHANNEL_CAPACITY,
        }
    }

    #[must_use]
    pub const fn with_max_entry_bytes(mut self, max_entry_bytes: u64) -> Self {
        let clamped = if max_entry_bytes == 0 {
            1
        } else if max_entry_bytes > self.max_bytes {
            self.max_bytes
        } else {
            max_entry_bytes
        };
        self.max_entry_bytes = clamped;
        self
    }

    #[must_use]
    pub const fn with_max_entries(mut self, max_entries: usize) -> Self {
        self.max_entries = if max_entries == 0 {
            1
        } else if max_entries > DEFAULT_MAX_CACHE_ENTRIES {
            DEFAULT_MAX_CACHE_ENTRIES
        } else {
            max_entries
        };
        self
    }

    #[must_use]
    pub const fn with_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.ttl = match ttl {
            Some(duration) if !duration.is_zero() => Some(duration),
            _ => None,
        };
        self
    }

    #[must_use]
    pub const fn with_channel_capacity(mut self, capacity: usize) -> Self {
        self.channel_capacity = if capacity == 0 {
            1
        } else if capacity > MAX_CACHE_CHANNEL_CAPACITY {
            MAX_CACHE_CHANNEL_CAPACITY
        } else {
            capacity
        };
        self
    }

    const fn normalized(self) -> Self {
        let max_bytes = if self.max_bytes == 0 {
            1
        } else {
            self.max_bytes
        };
        let max_entry_bytes = if self.max_entry_bytes == 0 {
            1
        } else if self.max_entry_bytes > max_bytes {
            max_bytes
        } else {
            self.max_entry_bytes
        };
        let max_entries = if self.max_entries == 0 {
            1
        } else if self.max_entries > DEFAULT_MAX_CACHE_ENTRIES {
            DEFAULT_MAX_CACHE_ENTRIES
        } else {
            self.max_entries
        };
        let channel_capacity = if self.channel_capacity == 0 {
            1
        } else if self.channel_capacity > MAX_CACHE_CHANNEL_CAPACITY {
            MAX_CACHE_CHANNEL_CAPACITY
        } else {
            self.channel_capacity
        };
        let ttl = match self.ttl {
            Some(duration) if !duration.is_zero() => Some(duration),
            _ => None,
        };
        Self {
            max_bytes,
            max_entry_bytes,
            max_entries,
            ttl,
            channel_capacity,
        }
    }
}

enum CacheCommand<K, V> {
    Get {
        key: K,
        reply: oneshot::Sender<Option<V>>,
    },
    Insert {
        key: K,
        value: V,
        weight: u64,
        reply: Option<oneshot::Sender<()>>,
    },
    Remove {
        key: K,
        reply: Option<oneshot::Sender<bool>>,
    },
    Clear {
        reply: Option<oneshot::Sender<()>>,
    },
    Stats {
        reply: oneshot::Sender<(usize, u64)>,
    },
}

#[derive(Clone, Copy)]
enum Timestamp {
    Tokio(TokioInstant),
    Std(StdInstant),
}

impl Timestamp {
    fn elapsed_since(self, earlier: Self) -> Duration {
        match (self, earlier) {
            (Self::Tokio(now), Self::Tokio(prev)) => now.saturating_duration_since(prev),
            (Self::Std(now), Self::Std(prev)) => now.saturating_duration_since(prev),
            _ => Duration::ZERO,
        }
    }
}

struct LruNode<K, V> {
    key: K,
    value: V,
    weight: u64,
    inserted_at: Timestamp,
    prev: Option<usize>,
    next: Option<usize>,
}

struct LruArena<K, V> {
    config: BoundedCacheConfig,
    nodes: Vec<Option<LruNode<K, V>>>,
    free_slots: Vec<usize>,
    index: HashMap<K, usize>,
    head: Option<usize>,
    tail: Option<usize>,
    live_count: usize,
    total_bytes: u128,
}

impl<K, V> LruArena<K, V>
where
    K: Eq + Hash + Clone,
    V: Clone,
{
    fn new(config: BoundedCacheConfig) -> Self {
        Self {
            config,
            nodes: Vec::new(),
            free_slots: Vec::new(),
            index: HashMap::new(),
            head: None,
            tail: None,
            live_count: 0,
            total_bytes: 0,
        }
    }

    fn is_expired(&self, inserted_at: Timestamp, now: Timestamp) -> bool {
        self.config
            .ttl
            .is_some_and(|ttl| now.elapsed_since(inserted_at) >= ttl)
    }

    fn get(&mut self, key: &K, now: Timestamp) -> Option<V> {
        let slot = *self.index.get(key)?;
        let expired = self.nodes[slot]
            .as_ref()
            .is_some_and(|node| self.is_expired(node.inserted_at, now));
        if expired {
            self.remove_slot(slot);
            self.debug_assert_invariants();
            return None;
        }
        self.move_to_front(slot);
        let value = self.nodes[slot].as_ref().map(|node| node.value.clone());
        self.debug_assert_invariants();
        value
    }

    fn insert(&mut self, key: K, value: V, weight: u64, now: Timestamp) {
        if weight > self.config.max_entry_bytes || weight > self.config.max_bytes {
            return;
        }
        if let Some(&slot) = self.index.get(&key) {
            if let Some(node) = self.nodes[slot].as_mut() {
                debug_assert!(self.total_bytes >= u128::from(node.weight));
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(u128::from(node.weight))
                    .saturating_add(u128::from(weight));
                node.value = value;
                node.weight = weight;
                node.inserted_at = now;
            }
            self.move_to_front(slot);
        } else {
            self.sweep_expired_tail(now);
            let slot = self.allocate_slot(LruNode {
                key: key.clone(),
                value,
                weight,
                inserted_at: now,
                prev: None,
                next: None,
            });
            self.index.insert(key, slot);
            self.push_front(slot);
            self.live_count += 1;
            self.total_bytes = self.total_bytes.saturating_add(u128::from(weight));
        }

        self.evict_to_budget(now);
        self.debug_assert_invariants();
    }

    fn remove(&mut self, key: &K) -> bool {
        let Some(slot) = self.index.get(key).copied() else {
            return false;
        };
        self.remove_slot(slot);
        self.debug_assert_invariants();
        true
    }

    fn clear(&mut self) {
        self.nodes.clear();
        self.free_slots.clear();
        self.index.clear();
        self.head = None;
        self.tail = None;
        self.live_count = 0;
        self.total_bytes = 0;
        self.debug_assert_invariants();
    }

    fn sweep_expired_tail(&mut self, now: Timestamp) {
        if self.config.ttl.is_none() {
            return;
        }
        for _ in 0..MAX_EXPIRED_SWEEP_STEPS {
            let Some(tail_slot) = self.tail else {
                break;
            };
            let expired = self.nodes[tail_slot]
                .as_ref()
                .is_some_and(|node| self.is_expired(node.inserted_at, now));
            if !expired {
                break;
            }
            self.remove_slot(tail_slot);
        }
    }

    fn evict_to_budget(&mut self, now: Timestamp) {
        self.sweep_expired_tail(now);
        let max_bytes = u128::from(self.config.max_bytes);
        while self.total_bytes > max_bytes || self.live_count > self.config.max_entries {
            let Some(tail_slot) = self.tail else {
                break;
            };
            self.remove_slot(tail_slot);
        }
    }

    fn allocate_slot(&mut self, node: LruNode<K, V>) -> usize {
        if let Some(slot) = self.free_slots.pop() {
            debug_assert!(self.nodes[slot].is_none());
            self.nodes[slot] = Some(node);
            slot
        } else {
            let slot = self.nodes.len();
            self.nodes.push(Some(node));
            slot
        }
    }

    fn unlink(&mut self, slot: usize) {
        let Some((prev, next)) = self.nodes[slot].as_ref().map(|node| (node.prev, node.next))
        else {
            return;
        };
        match prev {
            Some(prev_slot) => {
                if let Some(prev_node) = self.nodes[prev_slot].as_mut() {
                    prev_node.next = next;
                }
            }
            None => self.head = next,
        }
        match next {
            Some(next_slot) => {
                if let Some(next_node) = self.nodes[next_slot].as_mut() {
                    next_node.prev = prev;
                }
            }
            None => self.tail = prev,
        }
        if let Some(node) = self.nodes[slot].as_mut() {
            node.prev = None;
            node.next = None;
        }
    }

    fn push_front(&mut self, slot: usize) {
        let old_head = self.head;
        if let Some(node) = self.nodes[slot].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        match old_head {
            Some(head_slot) => {
                if let Some(head_node) = self.nodes[head_slot].as_mut() {
                    head_node.prev = Some(slot);
                }
            }
            None => self.tail = Some(slot),
        }
        self.head = Some(slot);
    }

    fn move_to_front(&mut self, slot: usize) {
        if self.head == Some(slot) {
            return;
        }
        self.unlink(slot);
        self.push_front(slot);
    }

    fn remove_slot(&mut self, slot: usize) {
        self.unlink(slot);
        if let Some(node) = self.nodes[slot].take() {
            self.index.remove(&node.key);
            debug_assert!(self.total_bytes >= u128::from(node.weight));
            self.total_bytes = self.total_bytes.saturating_sub(u128::from(node.weight));
            self.live_count = self.live_count.saturating_sub(1);
            self.free_slots.push(slot);
        }
    }

    fn handle_command(&mut self, command: CacheCommand<K, V>, now: Timestamp) {
        match command {
            CacheCommand::Get { key, reply } => {
                let _ = reply.send(self.get(&key, now));
            }
            CacheCommand::Insert {
                key,
                value,
                weight,
                reply,
            } => {
                self.insert(key, value, weight, now);
                if let Some(reply) = reply {
                    let _ = reply.send(());
                }
            }
            CacheCommand::Remove { key, reply } => {
                let removed = self.remove(&key);
                if let Some(reply) = reply {
                    let _ = reply.send(removed);
                }
            }
            CacheCommand::Clear { reply } => {
                self.clear();
                if let Some(reply) = reply {
                    let _ = reply.send(());
                }
            }
            CacheCommand::Stats { reply } => {
                let reported_bytes = u64::try_from(self.total_bytes).unwrap_or(u64::MAX);
                let _ = reply.send((self.live_count, reported_bytes));
            }
        }
    }

    fn debug_assert_invariants(&self) {
        debug_assert_eq!(self.index.len(), self.live_count);
        debug_assert!(self.live_count <= self.config.max_entries);
        debug_assert!(self.total_bytes <= u128::from(self.config.max_bytes));
        debug_assert_eq!(self.live_count + self.free_slots.len(), self.nodes.len());
        if self.live_count == 0 {
            debug_assert!(self.head.is_none() && self.tail.is_none());
            debug_assert_eq!(self.total_bytes, 0);
            return;
        }
        debug_assert!(self.head.is_some() && self.tail.is_some());
        if self.live_count <= 256 {
            let mut visited = 0usize;
            let mut bytes = 0u128;
            let mut prev = None;
            let mut current = self.head;
            while let Some(slot) = current {
                visited += 1;
                debug_assert!(visited <= self.live_count);
                let Some(node) = self.nodes[slot].as_ref() else {
                    debug_assert!(false, "LRU list references empty arena slot");
                    break;
                };
                debug_assert_eq!(node.prev, prev);
                bytes = bytes.saturating_add(u128::from(node.weight));
                prev = Some(slot);
                current = node.next;
            }
            debug_assert_eq!(visited, self.live_count);
            debug_assert_eq!(prev, self.tail);
            debug_assert_eq!(bytes, self.total_bytes);
        }
    }
}

pub struct BoundedCacheActor<K, V> {
    cmd_tx: mpsc::Sender<CacheCommand<K, V>>,
    max_entry_bytes: u64,
}

impl<K, V> Clone for BoundedCacheActor<K, V> {
    fn clone(&self) -> Self {
        Self {
            cmd_tx: self.cmd_tx.clone(),
            max_entry_bytes: self.max_entry_bytes,
        }
    }
}

impl<K, V> BoundedCacheActor<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + 'static,
{
    #[must_use]
    pub fn new(config: BoundedCacheConfig) -> Self {
        let config = config.normalized();
        let (cmd_tx, mut cmd_rx) = mpsc::channel(config.channel_capacity);
        let max_entry_bytes = config.max_entry_bytes;

        if let Ok(handle) = Handle::try_current() {
            handle.spawn(async move {
                let mut arena = LruArena::new(config);
                while let Some(command) = cmd_rx.recv().await {
                    arena.handle_command(command, Timestamp::Tokio(TokioInstant::now()));
                }
            });
        } else {
            // Sync constructors outside a Tokio runtime run the actor on a
            // dedicated OS thread that exits as soon as all handles drop.
            let _ = std::thread::Builder::new()
                .name("bounded-cache-actor".to_string())
                .spawn(move || {
                    let mut arena = LruArena::new(config);
                    while let Some(command) = cmd_rx.blocking_recv() {
                        arena.handle_command(command, Timestamp::Std(StdInstant::now()));
                    }
                });
        }

        Self {
            cmd_tx,
            max_entry_bytes,
        }
    }

    pub async fn get(&self, key: &K) -> Option<V> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.cmd_tx
            .send(CacheCommand::Get {
                key: key.clone(),
                reply: reply_tx,
            })
            .await
            .ok()?;
        reply_rx.await.ok().flatten()
    }

    pub async fn insert(&self, key: K, value: V, weight: u64) {
        if weight > self.max_entry_bytes {
            return;
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(CacheCommand::Insert {
                key,
                value,
                weight,
                reply: Some(reply_tx),
            })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    pub fn try_insert(&self, key: K, value: V, weight: u64) {
        if weight > self.max_entry_bytes {
            return;
        }
        let _ = self.cmd_tx.try_send(CacheCommand::Insert {
            key,
            value,
            weight,
            reply: None,
        });
    }

    pub async fn remove(&self, key: &K) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(CacheCommand::Remove {
                key: key.clone(),
                reply: Some(reply_tx),
            })
            .await
            .is_err()
        {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    pub async fn clear_async(&self) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(CacheCommand::Clear {
                reply: Some(reply_tx),
            })
            .await
            .is_ok()
        {
            let _ = reply_rx.await;
        }
    }

    pub fn clear(&self) {
        if let Err(mpsc::error::TrySendError::Full(cmd)) =
            self.cmd_tx.try_send(CacheCommand::Clear { reply: None })
            && let Ok(handle) = Handle::try_current()
        {
            let tx = self.cmd_tx.clone();
            handle.spawn(async move {
                let _ = tx.send(cmd).await;
            });
        }
    }

    pub async fn stats(&self) -> (usize, u64) {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(CacheCommand::Stats { reply: reply_tx })
            .await
            .is_err()
        {
            return (0, 0);
        }
        reply_rx.await.unwrap_or((0, 0))
    }
}

#[derive(Clone)]
pub struct MemoryCache {
    actor: BoundedCacheActor<RenderedPageKey, Bytes>,
}

impl MemoryCache {
    pub fn new(max_mb: u64, ttl_seconds: u64) -> Self {
        let clamped_mb = max_mb.clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
        let max_bytes = clamped_mb.saturating_mul(1024 * 1024);
        let ttl = (ttl_seconds > 0).then(|| Duration::from_secs(ttl_seconds));
        let config = BoundedCacheConfig::new(max_bytes)
            .with_max_entry_bytes(MAX_PAGE_VALUE_BYTES)
            .with_ttl(ttl);
        Self {
            actor: BoundedCacheActor::new(config),
        }
    }

    pub async fn get(&self, key: &RenderedPageKey) -> Option<Bytes> {
        self.actor.get(key).await
    }

    pub async fn insert(&self, key: RenderedPageKey, value: Bytes) {
        let weight = u64::try_from(value.len()).unwrap_or(u64::MAX);
        self.actor.insert(key, value, weight).await;
    }

    pub async fn remove(&self, key: &RenderedPageKey) -> bool {
        self.actor.remove(key).await
    }

    pub async fn clear_async(&self) {
        self.actor.clear_async().await;
    }

    pub fn clear(&self) {
        self.actor.clear();
    }
}

#[derive(Clone)]
pub struct BlockMemoryCache {
    actor: BoundedCacheActor<BlockTranslationKey, Arc<str>>,
}

impl BlockMemoryCache {
    pub fn new(max_mb: u64, ttl_seconds: u64) -> Self {
        let clamped_mb = max_mb.clamp(MIN_MEMORY_MAX_MB, MAX_MEMORY_MAX_MB);
        let max_bytes = (clamped_mb / 4)
            .saturating_mul(1024 * 1024)
            .clamp(MIN_BLOCK_MEMORY_BYTES, MAX_BLOCK_MEMORY_BYTES);
        let ttl = (ttl_seconds > 0).then(|| Duration::from_secs(ttl_seconds));
        let max_entry = u64::try_from(MAX_BLOCK_VALUE_BYTES).unwrap_or(u64::MAX);
        let config = BoundedCacheConfig::new(max_bytes)
            .with_max_entry_bytes(max_entry)
            .with_ttl(ttl);
        Self {
            actor: BoundedCacheActor::new(config),
        }
    }

    pub async fn get(&self, key: &BlockTranslationKey) -> Option<String> {
        self.actor
            .get(key)
            .await
            .map(|text| text.as_ref().to_owned())
    }

    pub async fn insert(&self, key: BlockTranslationKey, value: &str) {
        if value.trim().is_empty() || value.len() > MAX_BLOCK_VALUE_BYTES {
            return;
        }
        let weight = u64::try_from(value.len()).unwrap_or(u64::MAX);
        self.actor.insert(key, Arc::from(value), weight).await;
    }

    pub async fn clear_async(&self) {
        self.actor.clear_async().await;
    }

    pub fn clear(&self) {
        self.actor.clear();
    }
}

use std::collections::{BTreeMap, HashMap};
use std::future::Future;

use axum::body::Bytes;
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{Instrument, info_span};

use crate::state::RenderCacheKey;

const RENDER_CACHE_COMMAND_CAPACITY: usize = 256;
const MAX_SINGLEFLIGHT_RETRIES: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderCacheError {
    NotReady,
    RenderFailed,
}

#[derive(Debug, Clone)]
pub enum RenderCacheOutcome {
    Hit(Bytes),
    Rendered(Bytes),
    Coalesced(Bytes),
}

impl RenderCacheOutcome {
    pub fn into_bytes(self) -> Bytes {
        match self {
            Self::Hit(bytes) | Self::Rendered(bytes) | Self::Coalesced(bytes) => bytes,
        }
    }

    pub const fn cache_status(&self) -> &'static str {
        match self {
            Self::Hit(_) => "hit",
            Self::Rendered(_) => "miss",
            Self::Coalesced(_) => "coalesced",
        }
    }
}

#[derive(Clone, Debug)]
enum InFlightResult {
    Ready(Bytes),
    Failed(RenderCacheError),
    LeaderCancelled,
}

enum LookupReply {
    Hit(Bytes),
    Coalesced(watch::Receiver<Option<InFlightResult>>),
    Leader(RenderLeaderGuard),
}

enum RenderCacheCommand {
    LookupOrClaim {
        key: RenderCacheKey,
        reply: oneshot::Sender<LookupReply>,
    },
    Complete {
        key: RenderCacheKey,
        flight_id: u64,
        bytes: Bytes,
    },
    Fail {
        key: RenderCacheKey,
        flight_id: u64,
        error: RenderCacheError,
    },
    Abort {
        key: RenderCacheKey,
        flight_id: u64,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

struct RenderLeaderGuard {
    key: RenderCacheKey,
    flight_id: u64,
    tx: watch::Sender<Option<InFlightResult>>,
    cmd_tx: mpsc::Sender<RenderCacheCommand>,
    settled: bool,
}

impl RenderLeaderGuard {
    async fn complete(mut self, bytes: Bytes) {
        let _ = self
            .cmd_tx
            .send(RenderCacheCommand::Complete {
                key: self.key.clone(),
                flight_id: self.flight_id,
                bytes: bytes.clone(),
            })
            .await;
        self.settled = true;
        self.tx.send_replace(Some(InFlightResult::Ready(bytes)));
    }

    async fn fail(mut self, error: RenderCacheError) {
        let _ = self
            .cmd_tx
            .send(RenderCacheCommand::Fail {
                key: self.key.clone(),
                flight_id: self.flight_id,
                error,
            })
            .await;
        self.settled = true;
        self.tx.send_replace(Some(InFlightResult::Failed(error)));
    }
}

impl Drop for RenderLeaderGuard {
    fn drop(&mut self) {
        if !self.settled {
            // Wake coalesced waiters synchronously before attempting actor cleanup
            // so a full command queue can never stall waiters or spawn detached tasks.
            self.tx.send_replace(Some(InFlightResult::LeaderCancelled));
            let _ = self.cmd_tx.try_send(RenderCacheCommand::Abort {
                key: self.key.clone(),
                flight_id: self.flight_id,
            });
        }
    }
}

struct CacheEntry {
    bytes: Bytes,
    tick: u64,
}

struct InFlightRender {
    flight_id: u64,
    tx: watch::Sender<Option<InFlightResult>>,
}

struct RenderCacheActor {
    max_bytes: u64,
    used_bytes: u64,
    next_tick: u64,
    next_flight_id: u64,
    entries: HashMap<RenderCacheKey, CacheEntry>,
    lru_order: BTreeMap<u64, RenderCacheKey>,
    in_flight: HashMap<RenderCacheKey, InFlightRender>,
    self_tx: mpsc::Sender<RenderCacheCommand>,
}

impl RenderCacheActor {
    fn new(max_bytes: u64, self_tx: mpsc::Sender<RenderCacheCommand>) -> Self {
        Self {
            max_bytes,
            used_bytes: 0,
            next_tick: 0,
            next_flight_id: 0,
            entries: HashMap::new(),
            lru_order: BTreeMap::new(),
            in_flight: HashMap::new(),
            self_tx,
        }
    }

    const fn alloc_tick(&mut self) -> u64 {
        self.next_tick = self.next_tick.wrapping_add(1);
        self.next_tick
    }

    const fn alloc_flight_id(&mut self) -> u64 {
        self.next_flight_id = self.next_flight_id.wrapping_add(1);
        self.next_flight_id
    }

    fn debug_assert_accounting(&self) {
        debug_assert_eq!(self.entries.len(), self.lru_order.len());
        debug_assert_eq!(
            self.used_bytes,
            self.entries
                .values()
                .map(|entry| u64::try_from(entry.bytes.len()).unwrap_or(u64::MAX))
                .sum::<u64>()
        );
    }

    fn insert_lru(&mut self, key: RenderCacheKey, bytes: Bytes) {
        let entry_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if self.max_bytes == 0 || entry_len > self.max_bytes {
            return;
        }
        if let Some(previous) = self.entries.remove(&key) {
            self.lru_order.remove(&previous.tick);
            self.used_bytes = self
                .used_bytes
                .saturating_sub(u64::try_from(previous.bytes.len()).unwrap_or(u64::MAX));
        }

        while self.used_bytes.saturating_add(entry_len) > self.max_bytes {
            let Some((&oldest_tick, oldest_key)) = self.lru_order.iter().next() else {
                break;
            };
            let oldest_key = oldest_key.clone();
            self.lru_order.remove(&oldest_tick);
            if let Some(evicted) = self.entries.remove(&oldest_key) {
                self.used_bytes = self
                    .used_bytes
                    .saturating_sub(u64::try_from(evicted.bytes.len()).unwrap_or(u64::MAX));
            }
        }

        let tick = self.alloc_tick();
        self.used_bytes = self.used_bytes.saturating_add(entry_len);
        self.lru_order.insert(tick, key.clone());
        self.entries.insert(key, CacheEntry { bytes, tick });
        self.debug_assert_accounting();
    }

    fn handle_lookup(&mut self, key: RenderCacheKey, reply: oneshot::Sender<LookupReply>) {
        if let Some(entry) = self.entries.get_mut(&key) {
            let old_tick = entry.tick;
            let bytes = entry.bytes.clone();
            self.next_tick = self.next_tick.wrapping_add(1);
            let new_tick = self.next_tick;
            entry.tick = new_tick;
            self.lru_order.remove(&old_tick);
            self.lru_order.insert(new_tick, key);
            let _ = reply.send(LookupReply::Hit(bytes));
            return;
        }

        // Prune stale entry if a cancelled leader's Abort was dropped on a full queue.
        if let Some(flight) = self.in_flight.get(&key) {
            let stale = flight.tx.borrow().is_some();
            if !stale {
                let rx = flight.tx.subscribe();
                let _ = reply.send(LookupReply::Coalesced(rx));
                return;
            }
            self.in_flight.remove(&key);
        }

        let flight_id = self.alloc_flight_id();
        let (tx, _rx) = watch::channel(None);
        let guard = RenderLeaderGuard {
            key: key.clone(),
            flight_id,
            tx: tx.clone(),
            cmd_tx: self.self_tx.clone(),
            settled: false,
        };
        self.in_flight.insert(key, InFlightRender { flight_id, tx });
        let _ = reply.send(LookupReply::Leader(guard));
    }

    async fn run(mut self, mut rx: mpsc::Receiver<RenderCacheCommand>) {
        while let Some(command) = rx.recv().await {
            match command {
                RenderCacheCommand::LookupOrClaim { key, reply } => {
                    self.handle_lookup(key, reply);
                }
                RenderCacheCommand::Complete {
                    key,
                    flight_id,
                    bytes,
                } => {
                    if let Some(flight) = self.in_flight.get(&key)
                        && flight.flight_id == flight_id
                        && let Some(removed) = self.in_flight.remove(&key)
                    {
                        removed
                            .tx
                            .send_replace(Some(InFlightResult::Ready(bytes.clone())));
                    }
                    self.insert_lru(key, bytes);
                }
                RenderCacheCommand::Fail {
                    key,
                    flight_id,
                    error,
                } => {
                    if let Some(flight) = self.in_flight.get(&key)
                        && flight.flight_id == flight_id
                        && let Some(removed) = self.in_flight.remove(&key)
                    {
                        removed.tx.send_replace(Some(InFlightResult::Failed(error)));
                    }
                }
                RenderCacheCommand::Abort { key, flight_id } => {
                    if let Some(flight) = self.in_flight.get(&key)
                        && flight.flight_id == flight_id
                        && let Some(removed) = self.in_flight.remove(&key)
                    {
                        removed
                            .tx
                            .send_replace(Some(InFlightResult::LeaderCancelled));
                    }
                }
                RenderCacheCommand::Shutdown { reply } => {
                    for (_, flight) in self.in_flight.drain() {
                        flight
                            .tx
                            .send_replace(Some(InFlightResult::LeaderCancelled));
                    }
                    self.entries.clear();
                    self.lru_order.clear();
                    self.used_bytes = 0;
                    let _ = reply.send(());
                    break;
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct RenderCacheHandle {
    cmd_tx: mpsc::Sender<RenderCacheCommand>,
}

impl RenderCacheHandle {
    pub fn spawn(max_bytes: u64) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel(RENDER_CACHE_COMMAND_CAPACITY);
        let actor = RenderCacheActor::new(max_bytes, cmd_tx.clone());
        tokio::spawn(actor.run(cmd_rx));
        Self { cmd_tx }
    }

    pub async fn shutdown(&self) {
        let (reply, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(RenderCacheCommand::Shutdown { reply })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }

    pub async fn get_or_render<F, Fut>(
        &self,
        key: RenderCacheKey,
        mut render: F,
    ) -> Result<RenderCacheOutcome, RenderCacheError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<Bytes, RenderCacheError>>,
    {
        for _ in 0..MAX_SINGLEFLIGHT_RETRIES {
            let (reply, rx) = oneshot::channel();
            if self
                .cmd_tx
                .send(RenderCacheCommand::LookupOrClaim {
                    key: key.clone(),
                    reply,
                })
                .await
                .is_err()
            {
                let bytes = render().await?;
                return Ok(RenderCacheOutcome::Rendered(bytes));
            }

            let Ok(decision) = rx.await else {
                let bytes = render().await?;
                return Ok(RenderCacheOutcome::Rendered(bytes));
            };

            match decision {
                LookupReply::Hit(bytes) => return Ok(RenderCacheOutcome::Hit(bytes)),
                LookupReply::Coalesced(mut watch_rx) => {
                    let span = info_span!("render_cache_coalesce");
                    let outcome = async {
                        watch_rx
                            .wait_for(Option::is_some)
                            .await
                            .ok()
                            .and_then(|value| value.clone())
                    }
                    .instrument(span)
                    .await;
                    match outcome {
                        Some(InFlightResult::Ready(bytes)) => {
                            return Ok(RenderCacheOutcome::Coalesced(bytes));
                        }
                        Some(InFlightResult::Failed(error)) => return Err(error),
                        Some(InFlightResult::LeaderCancelled) | None => {}
                    }
                }
                LookupReply::Leader(leader) => {
                    return match render().await {
                        Ok(bytes) => {
                            leader.complete(bytes.clone()).await;
                            Ok(RenderCacheOutcome::Rendered(bytes))
                        }
                        Err(error) => {
                            leader.fail(error).await;
                            Err(error)
                        }
                    };
                }
            }
        }

        let bytes = render().await?;
        Ok(RenderCacheOutcome::Rendered(bytes))
    }
}

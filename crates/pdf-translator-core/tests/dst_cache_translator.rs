#![allow(
    clippy::cast_possible_truncation,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use pdf_translator_core::cache::{
    BlockDiskCache, BoundedCacheActor, BoundedCacheConfig, DiskCache, is_valid_pdf_payload,
};
use pdf_translator_core::config::CacheConfig;
use pdf_translator_core::pdf::writer::{PdfDict, PdfDoc, PdfStream, PdfVal};
use pdf_translator_core::translator::TranslatorInfo;
use pdf_translator_core::{
    AppConfig, BatchTranslationItem, BlockTranslationKey, Error, FontPackConfig, FontPackKind,
    FontRegistry, Lang, MAX_BATCH_BLOCKS, MAX_BATCH_INPUT_CHARS, OpenAiTranslator, OtlpConfig,
    OtlpEndpoint, PageIndex, PageOutcome, PdfDocument, PdfTranslator, RenderedPageKey, TextColor,
    TranslateFuture, TranslateMode, TranslationCache, TranslationSource, Translator,
    TranslatorCacheIdentity, ValidatedApiBase, init_otlp_layer, parse_traceparent,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Barrier, Notify};
use tracing::Instrument;
use tracing_subscriber::prelude::*;

const DEFAULT_CACHE_DST_SEED: u64 = 0xCA0C_AE20_2600_0001;

fn dst_seed(default: u64) -> u64 {
    std::env::var("DST_SEED").ok().map_or(default, |raw| {
        let cleaned: String = raw.trim().chars().filter(|&c| c != '_').collect();
        let parsed = cleaned
            .strip_prefix("0x")
            .or_else(|| cleaned.strip_prefix("0X"))
            .map_or_else(
                || cleaned.parse::<u64>(),
                |hex| u64::from_str_radix(hex, 16),
            );
        parsed.unwrap_or_else(|err| panic!("invalid DST_SEED '{raw}': {err}"))
    })
}

fn dst_trials(default: usize) -> usize {
    std::env::var("DST_TRIALS").ok().map_or(default, |raw| {
        let cleaned: String = raw.trim().chars().filter(|&c| c != '_').collect();
        let parsed = cleaned
            .parse::<usize>()
            .unwrap_or_else(|err| panic!("invalid DST_TRIALS '{raw}': {err}"));
        assert!(parsed > 0, "DST_TRIALS must be >= 1, got '{raw}'");
        parsed
    })
}

struct SplitMix64(u64);

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range_usize(&mut self, lo: usize, hi: usize) -> usize {
        lo + (usize::try_from(self.next_u64()).unwrap_or(0) % (hi - lo))
    }

    const fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        lo + (self.next_u64() % (hi - lo))
    }

    const fn gen_bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

struct ScriptedResponse {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ScriptedResponse {
    fn json(status: u16, reason: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            reason,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.into(),
        }
    }

    fn completion(content: &str, finish_reason: &str) -> Self {
        let payload = serde_json::json!({
            "choices": [{
                "message": { "content": content },
                "finish_reason": finish_reason,
            }]
        });
        Self::json(200, "OK", serde_json::to_vec(&payload).unwrap())
    }
}

enum ServerAction {
    Response(ScriptedResponse),
    MidBodyReset {
        declared_len: usize,
        partial_body: Vec<u8>,
    },
    Stall {
        release: Arc<Notify>,
    },
}

struct RecordedRequest {
    headers_lower: HashMap<String, String>,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers_lower
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

async fn read_full_http_request(stream: &mut tokio::net::TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 256 * 1024 {
            return None;
        }
    };

    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_length = headers
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| val.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);

    while buf.len() < header_end + content_length {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = buf[header_end..buf.len().min(header_end + content_length)].to_vec();
    Some((headers, body))
}

fn parse_header_map(raw_headers: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in raw_headers.lines().skip(1) {
        if let Some((name, val)) = line.split_once(':') {
            map.insert(name.trim().to_ascii_lowercase(), val.trim().to_string());
        }
    }
    map
}

async fn spawn_action_http_server(
    actions: Vec<ServerAction>,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<RecordedRequest>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::from(actions)));
    let hits = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::new(Mutex::new(Vec::new()));

    let hits_clone = Arc::clone(&hits);
    let recorded_clone = Arc::clone(&recorded);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let next = queue.lock().unwrap().pop_front();
            let Some(action) = next else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);

            let Some((raw_headers, _body)) = read_full_http_request(&mut stream).await else {
                continue;
            };
            let headers_lower = parse_header_map(&raw_headers);
            recorded_clone
                .lock()
                .unwrap()
                .push(RecordedRequest { headers_lower });

            match action {
                ServerAction::Response(resp) => {
                    let mut head = format!(
                        "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp.status,
                        resp.reason,
                        resp.body.len()
                    );
                    for (k, v) in &resp.headers {
                        let _ = write!(head, "{k}: {v}\r\n");
                    }
                    head.push_str("\r\n");
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&resp.body).await;
                    let _ = stream.shutdown().await;
                }
                ServerAction::MidBodyReset {
                    declared_len,
                    partial_body,
                } => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&partial_body).await;
                    let _ = stream.flush().await;
                    drop(stream);
                }
                ServerAction::Stall { release } => {
                    tokio::spawn(async move {
                        let _held = stream;
                        release.notified().await;
                    });
                }
            }

            if queue.lock().unwrap().is_empty() {
                break;
            }
        }
    });

    (addr, hits, recorded, task)
}

async fn spawn_scripted_http_server(
    responses: Vec<ScriptedResponse>,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let actions = responses.into_iter().map(ServerAction::Response).collect();
    let (addr, hits, recorded, _task) = spawn_action_http_server(actions).await;
    (addr, hits, recorded)
}

fn virtual_clock_client() -> reqwest::Client {
    // Omit connect/request timers so Tokio's paused virtual clock only advances
    // OpenAiTranslator's backoff sleeps instead of expiring loopback TCP I/O.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
}

struct ReferenceLru {
    max_bytes: u64,
    max_entry_bytes: u64,
    max_entries: usize,
    ttl: Option<Duration>,
    entries: VecDeque<(u32, Vec<u8>, u64, tokio::time::Instant)>,
    total_bytes: u64,
}

impl ReferenceLru {
    const fn new(
        max_bytes: u64,
        max_entry_bytes: u64,
        max_entries: usize,
        ttl: Option<Duration>,
    ) -> Self {
        Self {
            max_bytes,
            max_entry_bytes,
            max_entries,
            ttl,
            entries: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn is_expired(&self, inserted_at: tokio::time::Instant, now: tokio::time::Instant) -> bool {
        self.ttl
            .is_some_and(|ttl| now.saturating_duration_since(inserted_at) >= ttl)
    }

    fn sweep_expired_tail(&mut self, now: tokio::time::Instant) {
        if self.ttl.is_none() {
            return;
        }
        for _ in 0..64 {
            let expired = self
                .entries
                .back()
                .is_some_and(|entry| self.is_expired(entry.3, now));
            if !expired {
                break;
            }
            if let Some((_, _, weight, _)) = self.entries.pop_back() {
                self.total_bytes = self.total_bytes.saturating_sub(weight);
            }
        }
    }

    fn get(&mut self, key: u32, now: tokio::time::Instant) -> Option<Vec<u8>> {
        let pos = self.entries.iter().position(|entry| entry.0 == key)?;
        if self.is_expired(self.entries[pos].3, now) {
            if let Some((_, _, weight, _)) = self.entries.remove(pos) {
                self.total_bytes = self.total_bytes.saturating_sub(weight);
            }
            return None;
        }
        let item = self.entries.remove(pos)?;
        let value = item.1.clone();
        self.entries.push_front(item);
        Some(value)
    }

    fn insert(&mut self, key: u32, value: Vec<u8>, weight: u64, now: tokio::time::Instant) {
        if weight > self.max_entry_bytes || weight > self.max_bytes {
            return;
        }
        if let Some(pos) = self.entries.iter().position(|entry| entry.0 == key) {
            if let Some((_, _, old_w, _)) = self.entries.remove(pos) {
                self.total_bytes = self.total_bytes.saturating_sub(old_w);
            }
        } else {
            self.sweep_expired_tail(now);
        }
        self.entries.push_front((key, value, weight, now));
        self.total_bytes = self.total_bytes.saturating_add(weight);
        self.sweep_expired_tail(now);
        while self.total_bytes > self.max_bytes || self.entries.len() > self.max_entries {
            let Some((_, _, evicted_w, _)) = self.entries.pop_back() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted_w);
        }
    }

    fn remove(&mut self, key: u32) -> bool {
        let Some(pos) = self.entries.iter().position(|entry| entry.0 == key) else {
            return false;
        };
        if let Some((_, _, weight, _)) = self.entries.remove(pos) {
            self.total_bytes = self.total_bytes.saturating_sub(weight);
        }
        true
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    fn stats(&self) -> (usize, u64) {
        (self.entries.len(), self.total_bytes)
    }
}

#[tokio::test(start_paused = true)]
async fn dst_seeded_bounded_cache_actor_matches_reference_lru_and_ttl_model() {
    let base_seed = dst_seed(DEFAULT_CACHE_DST_SEED);
    let trials = dst_trials(4);
    let mut rng = SplitMix64::new(base_seed ^ 0x1010_0001);

    for trial in 0..trials {
        for ttl in [None, Some(Duration::from_secs(30))] {
            let max_bytes = rng.range_u64(128, 320);
            let max_entry_bytes = rng.range_u64(48, max_bytes);
            let max_entries = rng.range_usize(3, 10);
            let config = BoundedCacheConfig::new(max_bytes)
                .with_max_entry_bytes(max_entry_bytes)
                .with_max_entries(max_entries)
                .with_ttl(ttl)
                .with_channel_capacity(32);

            let actor: BoundedCacheActor<u32, Bytes> = BoundedCacheActor::new(config);
            let mut model = ReferenceLru::new(max_bytes, max_entry_bytes, max_entries, ttl);

            for step in 0..120_usize {
                let op = rng.range_usize(0, 100);
                let key = rng.range_usize(0, 14) as u32;
                let now = tokio::time::Instant::now();

                match op {
                    0..=44 => {
                        let weight = if rng.range_usize(0, 10) == 0 {
                            max_entry_bytes + rng.range_u64(1, 32)
                        } else {
                            rng.range_u64(8, max_entry_bytes + 1)
                        };
                        let payload = vec![(step as u8).wrapping_add(key as u8); weight as usize];
                        actor
                            .insert(key, Bytes::from(payload.clone()), weight)
                            .await;
                        model.insert(key, payload, weight, now);
                    }
                    45..=74 => {
                        let actual = actor.get(&key).await.map(|b| b.to_vec());
                        let expected = model.get(key, now);
                        assert_eq!(
                            actual, expected,
                            "DST_SEED={base_seed:#018x} trial={trial} ttl={ttl:?} step={step}: get({key}) diverged"
                        );
                    }
                    75..=84 => {
                        let actual = actor.remove(&key).await;
                        let expected = model.remove(key);
                        assert_eq!(
                            actual, expected,
                            "DST_SEED={base_seed:#018x} trial={trial} ttl={ttl:?} step={step}: remove({key}) diverged"
                        );
                    }
                    85..=89 => {
                        actor.clear_async().await;
                        model.clear();
                    }
                    _ => {
                        let advance_secs = rng.range_u64(1, 45);
                        tokio::time::advance(Duration::from_secs(advance_secs)).await;
                    }
                }

                let actual_stats = actor.stats().await;
                let expected_stats = model.stats();
                assert_eq!(
                    actual_stats, expected_stats,
                    "DST_SEED={base_seed:#018x} trial={trial} ttl={ttl:?} step={step}: stats diverged"
                );
                assert!(
                    actual_stats.0 <= max_entries && actual_stats.1 <= max_bytes,
                    "DST_SEED={base_seed:#018x} trial={trial} step={step}: budget exceeded {actual_stats:?}"
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn dst_bounded_cache_actor_edge_cases_large_sweep_u64_max_zero_weight_full_channel_and_head_ttl()
 {
    // 1. max_entries > 256 exercises MAX_EXPIRED_SWEEP_STEPS (64) bounded sweeps.
    {
        let ttl = Duration::from_secs(10);
        let actor: BoundedCacheActor<u32, Bytes> = BoundedCacheActor::new(
            BoundedCacheConfig::new(1024 * 1024)
                .with_max_entry_bytes(1024)
                .with_max_entries(320)
                .with_ttl(Some(ttl))
                .with_channel_capacity(512),
        );
        for k in 0..300_u32 {
            actor.insert(k, Bytes::from_static(b"payload8"), 8).await;
        }
        assert_eq!(actor.stats().await, (300, 2400));

        tokio::time::advance(Duration::from_secs(15)).await;
        // Insert a live key; bounded sweep evicts in <=64-step chunks without starving the actor.
        actor.insert(999, Bytes::from_static(b"freshval"), 8).await;
        assert_eq!(actor.get(&999).await, Some(Bytes::from_static(b"freshval")));
        assert_eq!(actor.get(&0).await, None);
        // Trigger additional sweeps until all 300 expired entries are drained.
        for probe in 1000..1010_u32 {
            actor
                .insert(probe, Bytes::from_static(b"liveitem"), 8)
                .await;
        }
        assert_eq!(actor.stats().await, (11, 88));
    }

    // 2. max_bytes = u64::MAX must never saturate total_bytes or break eviction/remove accounting.
    {
        let actor: BoundedCacheActor<u32, Bytes> = BoundedCacheActor::new(
            BoundedCacheConfig::new(u64::MAX)
                .with_max_entry_bytes(u64::MAX)
                .with_max_entries(8)
                .with_channel_capacity(16),
        );
        let half_plus = (u64::MAX / 2) + 100;
        actor.insert(1, Bytes::from_static(b"a"), half_plus).await;
        actor.insert(2, Bytes::from_static(b"b"), half_plus).await;
        let (entries, bytes) = actor.stats().await;
        assert_eq!(
            entries, 1,
            "second entry must evict first rather than saturating u64::MAX"
        );
        assert_eq!(bytes, half_plus);
        assert_eq!(actor.get(&1).await, None);
        assert_eq!(actor.get(&2).await, Some(Bytes::from_static(b"b")));
        assert!(actor.remove(&2).await);
        assert_eq!(actor.stats().await, (0, 0));
    }

    // 3. weight = 0 entries track count cleanly and never underflow bytes.
    {
        let actor: BoundedCacheActor<u32, Bytes> = BoundedCacheActor::new(
            BoundedCacheConfig::new(64)
                .with_max_entry_bytes(64)
                .with_max_entries(4)
                .with_channel_capacity(16),
        );
        for k in 0..6_u32 {
            actor.insert(k, Bytes::new(), 0).await;
        }
        assert_eq!(actor.stats().await, (4, 0));
        assert_eq!(actor.get(&0).await, None);
        assert_eq!(actor.get(&5).await, Some(Bytes::new()));
        assert!(actor.remove(&5).await);
        assert_eq!(actor.stats().await, (3, 0));
    }

    // 4. Full-channel try_insert drops cleanly without blocking or wedging the actor.
    {
        let actor: BoundedCacheActor<u32, Bytes> = BoundedCacheActor::new(
            BoundedCacheConfig::new(1024)
                .with_max_entry_bytes(128)
                .with_max_entries(64)
                .with_channel_capacity(1),
        );
        for k in 0..32_u32 {
            actor.try_insert(k, Bytes::from_static(b"drop"), 4);
        }
        // Actor still processes subsequent awaited operations cleanly.
        actor.insert(999, Bytes::from_static(b"kept"), 4).await;
        assert_eq!(actor.get(&999).await, Some(Bytes::from_static(b"kept")));
        let (count, _) = actor.stats().await;
        assert!((1..=33).contains(&count));
    }

    // 5. Post-move-to-head TTL expiry: moving an older entry to head via get() must not extend its TTL.
    {
        let actor: BoundedCacheActor<u32, Bytes> = BoundedCacheActor::new(
            BoundedCacheConfig::new(1024)
                .with_max_entry_bytes(128)
                .with_max_entries(8)
                .with_ttl(Some(Duration::from_secs(20)))
                .with_channel_capacity(16),
        );
        actor.insert(1, Bytes::from_static(b"older"), 5).await;
        tokio::time::advance(Duration::from_secs(15)).await;
        actor.insert(2, Bytes::from_static(b"newer"), 5).await;
        tokio::time::advance(Duration::from_secs(3)).await;
        // At t=18, key 1 is still alive (expires at 20) and moves to LRU head.
        assert_eq!(actor.get(&1).await, Some(Bytes::from_static(b"older")));

        // At t=21, key 1 is expired even though it is at head, while key 2 (expires at 35) stays live.
        tokio::time::advance(Duration::from_secs(3)).await;
        assert_eq!(actor.get(&1).await, None);
        assert_eq!(actor.get(&2).await, Some(Bytes::from_static(b"newer")));
        assert_eq!(actor.stats().await, (1, 5));
    }
}

fn synthetic_valid_pdf_payload(seed: u64, tag: usize) -> Vec<u8> {
    format!("%PDF-1.4\n1 0 obj<< /Seed {seed} /Tag {tag} >>endobj\n%%EOF\n").into_bytes()
}

#[tokio::test]
async fn dst_seeded_l1_l2_translation_cache_model_restarts_and_corruption_recovery() {
    let base_seed = dst_seed(DEFAULT_CACHE_DST_SEED);
    let trials = dst_trials(4);
    let mut rng = SplitMix64::new(base_seed ^ 0x2020_0002);

    let identity = TranslatorCacheIdentity::new("dst-model", "http://local.test/v1", "m1");
    let page_keys: Vec<RenderedPageKey> = (0..8_u16)
        .map(|idx| {
            RenderedPageKey::from_page(
                "dst-doc",
                PageIndex::new(idx),
                &format!("page-source-{idx}"),
                &identity,
                &Lang::new("fr"),
                &Lang::new("en"),
                TextColor::black(),
            )
        })
        .collect();
    let block_keys: Vec<BlockTranslationKey> = (0..8_usize)
        .map(|idx| {
            BlockTranslationKey::new(
                &format!("block-source-{idx}"),
                &Lang::new("fr"),
                &Lang::new("en"),
                &identity,
            )
        })
        .collect();

    for trial in 0..trials {
        let dir = tempfile::tempdir().unwrap();
        let cfg = CacheConfig {
            memory_enabled: true,
            memory_max_mb: 16,
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: Some(dir.path().to_path_buf()),
        };

        let mut cache = TranslationCache::new(&cfg).unwrap();
        let mut expected_pages: HashMap<RenderedPageKey, Vec<u8>> = HashMap::new();
        let mut expected_blocks: HashMap<BlockTranslationKey, String> = HashMap::new();

        for step in 0..40_usize {
            let op = rng.range_usize(0, 100);
            match op {
                0..=21 => {
                    let key = page_keys[rng.range_usize(0, page_keys.len())];
                    let payload = synthetic_valid_pdf_payload(base_seed, trial * 1000 + step);
                    assert!(is_valid_pdf_payload(&payload));
                    cache.insert(&key, payload.clone()).await;
                    expected_pages.insert(key, payload);
                }
                22..=29 => {
                    let key = page_keys[rng.range_usize(0, page_keys.len())];
                    let bad_payload = match rng.range_usize(0, 4) {
                        0 => Vec::new(),
                        1 => b"%PDF-1.4\ntruncated-without-eof".to_vec(),
                        2 => b"NOT-A-PDF\n%%EOF\n".to_vec(),
                        _ => {
                            let mut padded = b"%PDF-1.4\n%%EOF\n".to_vec();
                            padded.extend(std::iter::repeat_n(b'x', 1200));
                            padded
                        }
                    };
                    assert!(!is_valid_pdf_payload(&bad_payload));
                    cache.insert(&key, bad_payload).await;
                    let observed = cache.get(&key).await.map(|b| b.to_vec());
                    assert_eq!(
                        observed.as_deref(),
                        expected_pages.get(&key).map(Vec::as_slice),
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: invalid PDF poisoned cache"
                    );
                }
                30..=44 => {
                    let key = page_keys[rng.range_usize(0, page_keys.len())];
                    let observed = cache.get(&key).await.map(|b| b.to_vec());
                    assert_eq!(
                        observed.as_deref(),
                        expected_pages.get(&key).map(Vec::as_slice),
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: page get mismatch"
                    );
                }
                45..=52 => {
                    let key = page_keys[rng.range_usize(0, page_keys.len())];
                    let disk_file = dir.path().join(key.as_str());
                    let corrupt = match rng.range_usize(0, 3) {
                        0 => b"%PDF-1.4\nbitflipped-no-eof".to_vec(),
                        1 => b"garbage-bytes".to_vec(),
                        _ => Vec::new(),
                    };
                    fs::write(&disk_file, corrupt).unwrap();
                    // Reopen cold memory layer so lookup exercises Layer-2 disk validation & purge.
                    cache = TranslationCache::new(&cfg).unwrap();
                    expected_pages.remove(&key);
                    assert_eq!(
                        cache.get(&key).await,
                        None,
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: corrupt L2 disk entry returned hit"
                    );
                    assert!(
                        !disk_file.exists(),
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: corrupt L2 disk file was not purged"
                    );
                    assert_eq!(cache.get(&key).await, None);
                }
                53..=69 => {
                    let key = block_keys[rng.range_usize(0, block_keys.len())];
                    let text = format!("translated-{trial}-{step}-{}", rng.next_u64() & 0xFFFF);
                    cache.insert_block(&key, &text).await;
                    expected_blocks.insert(key, text);
                }
                70..=75 => {
                    // Deliberately allow duplicate keys (and occasional trailing blank entries)
                    // in a single batch to verify last-valid-write-wins convergence across L1 memory & disk.
                    let count = rng.range_usize(1, 5);
                    let mut batch = Vec::with_capacity(count);
                    for i in 0..count {
                        let key = block_keys[rng.range_usize(0, block_keys.len())];
                        if i + 1 == count && rng.range_usize(0, 4) == 0 {
                            batch.push((key, "   \n ".to_string()));
                        } else {
                            let text = format!("batch-{trial}-{step}-{i}");
                            expected_blocks.insert(key, text.clone());
                            batch.push((key, text));
                        }
                    }
                    cache.insert_blocks_batch(&batch).await;
                }
                76..=80 => {
                    let key = block_keys[rng.range_usize(0, block_keys.len())];
                    let blank = if rng.gen_bool() { "" } else { "  \t\n " };
                    cache.insert_block(&key, blank).await;
                    assert_eq!(
                        cache.get_block(&key).await,
                        expected_blocks.get(&key).cloned(),
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: blank block poisoned cache"
                    );
                }
                81..=88 => {
                    let key = block_keys[rng.range_usize(0, block_keys.len())];
                    assert_eq!(
                        cache.get_block(&key).await,
                        expected_blocks.get(&key).cloned(),
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: block get mismatch"
                    );
                }
                89..=93 => {
                    let key = block_keys[rng.range_usize(0, block_keys.len())];
                    let blocks_dir = dir.path().join("blocks");
                    fs::create_dir_all(&blocks_dir).unwrap();
                    let block_file = blocks_dir.join(key.as_str());
                    let corrupt: &[u8] = match rng.range_usize(0, 3) {
                        0 => &[0xFF, 0xFE, 0x80, 0xC0],
                        1 => b"",
                        _ => b"   \n\t ",
                    };
                    fs::write(&block_file, corrupt).unwrap();
                    cache = TranslationCache::new(&cfg).unwrap();
                    expected_blocks.remove(&key);
                    assert_eq!(
                        cache.get_block(&key).await,
                        None,
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: corrupt L1 disk block returned hit"
                    );
                    assert!(
                        !block_file.exists(),
                        "DST_SEED={base_seed:#018x} trial={trial} step={step}: corrupt L1 disk block file was not purged"
                    );
                    assert_eq!(cache.get_block(&key).await, None);
                }
                94..=97 => {
                    cache = TranslationCache::new(&cfg).unwrap();
                }
                _ => {
                    cache.clear().await;
                    expected_pages.clear();
                    expected_blocks.clear();
                }
            }
        }

        // Final full-universe verification after cold restart.
        let reopened = TranslationCache::new(&cfg).unwrap();
        for key in &page_keys {
            assert_eq!(
                reopened.get(key).await.map(|b| b.to_vec()).as_deref(),
                expected_pages.get(key).map(Vec::as_slice),
                "DST_SEED={base_seed:#018x} trial={trial}: post-restart page mismatch"
            );
        }
        for key in &block_keys {
            assert_eq!(
                reopened.get_block(key).await,
                expected_blocks.get(key).cloned(),
                "DST_SEED={base_seed:#018x} trial={trial}: post-restart block mismatch"
            );
        }
    }
}

fn age_entry(path: &Path, unix_seconds: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(unix_seconds))
        .unwrap();
}

#[tokio::test]
async fn disk_cache_dst_atomic_writes_symlink_defense_eviction_and_ttl() {
    let k1 = RenderedPageKey::try_from_hex(
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    )
    .unwrap();
    let k2 = RenderedPageKey::try_from_hex(
        "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
    )
    .unwrap();
    let k3 = RenderedPageKey::try_from_hex(
        "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
    )
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let cache = DiskCache::new(dir.path()).unwrap();
    fs::write(dir.path().join(".tmp-interrupted"), b"partial").unwrap();
    fs::write(dir.path().join("README"), b"unowned").unwrap();
    assert_eq!(cache.get_async(&k1).await.unwrap(), None);
    assert_eq!(cache.len(), 0);

    cache
        .insert_async(&k1, Bytes::from_static(b"first"))
        .await
        .unwrap();
    cache
        .insert_async(&k1, Bytes::from_static(b"second"))
        .await
        .unwrap();
    assert_eq!(
        cache.get_async(&k1).await.unwrap().as_deref(),
        Some(b"second".as_slice())
    );
    assert_eq!(cache.len(), 1);

    let reopened = DiskCache::new(dir.path()).unwrap();
    assert_eq!(
        reopened.get_async(&k1).await.unwrap().as_deref(),
        Some(b"second".as_slice())
    );

    cache.clear_async().await.unwrap();
    assert_eq!(cache.len(), 0);
    assert!(!dir.path().join(".tmp-interrupted").exists());
    assert_eq!(fs::read(dir.path().join("README")).unwrap(), b"unowned");

    let dir_conc = tempfile::tempdir().unwrap();
    let h1 = DiskCache::new(dir_conc.path()).unwrap();
    let h2 = DiskCache::new(dir_conc.path()).unwrap();
    let v1 = Bytes::from(vec![b'a'; 16 * 1024]);
    let v2 = Bytes::from(vec![b'b'; 16 * 1024]);
    let w1 = async {
        for _ in 0..8 {
            h1.insert_async(&k1, v1.clone()).await.unwrap();
        }
    };
    let w2 = async {
        for _ in 0..8 {
            h2.insert_async(&k1, v2.clone()).await.unwrap();
        }
    };
    tokio::join!(w1, w2);
    let stored = DiskCache::new(dir_conc.path())
        .unwrap()
        .get_async(&k1)
        .await
        .unwrap()
        .unwrap();
    assert!(stored == v1 || stored == v2);

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let dir_sym = tempfile::tempdir().unwrap();
        let sym_cache = DiskCache::new(dir_sym.path()).unwrap();
        let secret = dir_sym.path().join("secret.txt");
        fs::write(&secret, b"secret").unwrap();
        symlink(&secret, dir_sym.path().join(k1.as_str())).unwrap();

        assert_eq!(sym_cache.get_async(&k1).await.unwrap(), None);
        assert!(fs::symlink_metadata(dir_sym.path().join(k1.as_str())).is_ok());
        assert_eq!(fs::read(&secret).unwrap(), b"secret");
    }

    let dir_evict = tempfile::tempdir().unwrap();
    let evict_cache = DiskCache::with_limits(dir_evict.path(), Some(20), None).unwrap();
    evict_cache
        .insert_async(&k1, Bytes::from_static(b"aaaaaaaa"))
        .await
        .unwrap();
    age_entry(&dir_evict.path().join(k1.as_str()), 315_542_800);
    evict_cache
        .insert_async(&k2, Bytes::from_static(b"bbbbbbbb"))
        .await
        .unwrap();
    age_entry(&dir_evict.path().join(k2.as_str()), 315_552_800);
    evict_cache
        .insert_async(&k3, Bytes::from_static(b"cccccccc"))
        .await
        .unwrap();
    assert_eq!(evict_cache.get_async(&k1).await.unwrap(), None);
    assert_eq!(
        evict_cache.get_async(&k2).await.unwrap().as_deref(),
        Some(b"bbbbbbbb".as_slice())
    );
    assert_eq!(
        evict_cache.get_async(&k3).await.unwrap().as_deref(),
        Some(b"cccccccc".as_slice())
    );
    assert_eq!(evict_cache.len(), 2);

    let dir_ttl = tempfile::tempdir().unwrap();
    let ttl_cache =
        DiskCache::with_limits(dir_ttl.path(), None, Some(Duration::from_secs(60))).unwrap();
    ttl_cache
        .insert_async(&k1, Bytes::from_static(b"fresh"))
        .await
        .unwrap();
    assert_eq!(
        ttl_cache.get_async(&k1).await.unwrap().as_deref(),
        Some(b"fresh".as_slice())
    );
    let path = dir_ttl.path().join(k1.as_str());
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(120))
        .unwrap();
    assert_eq!(ttl_cache.get_async(&k1).await.unwrap(), None);
    assert!(!path.exists());
    assert_eq!(ttl_cache.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn dst_seeded_translator_fault_injection_virtual_clock() {
    let base_seed = dst_seed(DEFAULT_CACHE_DST_SEED);
    let trials = dst_trials(8);
    let mut rng = SplitMix64::new(base_seed ^ 0x3030_0003);

    let _prod_client = OpenAiTranslator::build_http_client().unwrap();

    for trial in 0..trials {
        let fault_count = rng.range_usize(1, 5);
        let should_recover = trial % 3 != 2;
        let retry_delay_ms = 500_u64;
        let mut actions = Vec::with_capacity(fault_count + 1);
        let mut expected_min_virtual = Duration::ZERO;

        for fault_idx in 0..fault_count {
            let kind = if trial == 0 && fault_idx == 0 {
                0
            } else if trial == 0 && fault_idx == 1 {
                1
            } else if trial == 0 && fault_idx == 2 {
                2
            } else {
                rng.range_usize(0, 7)
            };

            let (action, delay) = match kind {
                0 => {
                    let secs = rng.range_u64(350, 9999);
                    (
                        ServerAction::Response(ScriptedResponse {
                            status: 429,
                            reason: "Too Many Requests",
                            headers: vec![("Retry-After".to_string(), secs.to_string())],
                            body: b"rate limited".to_vec(),
                        }),
                        Duration::from_secs(300),
                    )
                }
                1 => (
                    ServerAction::Response(ScriptedResponse {
                        status: 429,
                        reason: "Too Many Requests",
                        headers: vec![(
                            "Retry-After".to_string(),
                            "Wed, 21 Oct 2026 07:28:00 GMT".to_string(),
                        )],
                        body: b"http-date retry-after".to_vec(),
                    }),
                    Duration::from_secs(5),
                ),
                2 => (
                    ServerAction::MidBodyReset {
                        declared_len: 2048,
                        partial_body: b"{\"choices\":[{\"message\":{\"content\":\"part".to_vec(),
                    },
                    Duration::from_millis(retry_delay_ms),
                ),
                3 => (
                    ServerAction::Response(ScriptedResponse::json(
                        408,
                        "Request Timeout",
                        "request timeout",
                    )),
                    Duration::from_millis(retry_delay_ms),
                ),
                4 => {
                    let code = [500_u16, 502, 503, 504][rng.range_usize(0, 4)];
                    (
                        ServerAction::Response(ScriptedResponse::json(
                            code,
                            "Server Error",
                            "upstream failed",
                        )),
                        Duration::from_millis(retry_delay_ms),
                    )
                }
                5 => (
                    ServerAction::Response(ScriptedResponse::json(
                        200,
                        "OK",
                        b"{malformed".to_vec(),
                    )),
                    Duration::from_millis(retry_delay_ms),
                ),
                _ => (
                    ServerAction::Response(ScriptedResponse::completion("partial", "length")),
                    Duration::from_millis(retry_delay_ms),
                ),
            };
            actions.push(action);
            if should_recover || fault_idx + 1 < fault_count {
                expected_min_virtual += delay;
            }
        }

        let retry_count = if should_recover {
            actions.push(ServerAction::Response(ScriptedResponse::completion(
                &format!("\"Recovered trial {trial}\""),
                "stop",
            )));
            fault_count as u32
        } else {
            (fault_count - 1) as u32
        };
        let expected_attempts = actions.len();

        let (addr, hits, recorded, server_task) = spawn_action_http_server(actions).await;
        let base = ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap();
        let translator = OpenAiTranslator::with_client(
            virtual_clock_client(),
            base,
            Some("secret-token".to_string()),
            "sim-model".to_string(),
            retry_count,
            retry_delay_ms,
        );

        let started = tokio::time::Instant::now();
        let result = translator
            .translate("Hello", &Lang::new("en"), &Lang::new("fr"))
            .await;
        let elapsed = started.elapsed();
        server_task.abort();

        assert_eq!(
            hits.load(Ordering::SeqCst),
            expected_attempts,
            "DST_SEED={base_seed:#018x} trial={trial}: attempt count mismatch"
        );
        assert!(
            elapsed >= expected_min_virtual,
            "DST_SEED={base_seed:#018x} trial={trial}: expected virtual elapsed >= {expected_min_virtual:?}, got {elapsed:?}"
        );
        assert_eq!(
            recorded.lock().unwrap()[0].header("authorization"),
            Some("Bearer secret-token"),
            "DST_SEED={base_seed:#018x} trial={trial}: missing Authorization header"
        );

        if should_recover {
            let text = result.unwrap_or_else(|err| {
                panic!("DST_SEED={base_seed:#018x} trial={trial}: expected recovery, got {err:?}")
            });
            assert_eq!(text, format!("Recovered trial {trial}"));
        } else {
            let err = result.expect_err("exhausted retries must fail");
            if retry_count > 0 {
                assert!(
                    matches!(
                        err,
                        Error::TranslationMaxRetriesExceeded { attempts, .. }
                            if attempts == expected_attempts as u32
                    ),
                    "DST_SEED={base_seed:#018x} trial={trial}: expected TranslationMaxRetriesExceeded, got {err:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn translator_dst_timeout_returns_translation_timeout_and_recovers_on_retry() {
    let release1 = Arc::new(Notify::new());
    let (addr1, hits1, _, task1) = spawn_action_http_server(vec![ServerAction::Stall {
        release: Arc::clone(&release1),
    }])
    .await;

    let fast_timeout_client = reqwest::Client::builder()
        .timeout(Duration::from_millis(80))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();

    let translator_no_retry = OpenAiTranslator::with_client(
        fast_timeout_client.clone(),
        ValidatedApiBase::parse(&format!("http://{addr1}/v1")).unwrap(),
        None,
        "timeout-model".to_string(),
        0,
        10,
    );
    let err = translator_no_retry
        .translate("stalled", &Lang::new("en"), &Lang::new("fr"))
        .await
        .expect_err("stalled socket must time out");
    release1.notify_waiters();
    task1.abort();
    assert_eq!(hits1.load(Ordering::SeqCst), 1);
    assert!(
        matches!(err, Error::TranslationTimeout),
        "expected Error::TranslationTimeout, got {err:?}"
    );

    let release2 = Arc::new(Notify::new());
    let (addr2, hits2, _, task2) = spawn_action_http_server(vec![
        ServerAction::Stall {
            release: Arc::clone(&release2),
        },
        ServerAction::Response(ScriptedResponse::completion("After timeout", "stop")),
    ])
    .await;
    let translator_retry = OpenAiTranslator::with_client(
        fast_timeout_client,
        ValidatedApiBase::parse(&format!("http://{addr2}/v1")).unwrap(),
        None,
        "timeout-model".to_string(),
        1,
        10,
    );
    let recovered = translator_retry
        .translate("stalled", &Lang::new("en"), &Lang::new("fr"))
        .await
        .expect("second attempt after timeout should recover");
    release2.notify_waiters();
    task2.abort();
    assert_eq!(hits2.load(Ordering::SeqCst), 2);
    assert_eq!(recovered, "After timeout");
}

#[tokio::test]
async fn translator_dst_permanent_4xx_short_circuits_and_detects_missing_api_key() {
    for (status, reason, body, expect_missing_key) in [
        (
            401,
            "Unauthorized",
            r#"{"error":{"message":"Incorrect API key provided"}}"#,
            true,
        ),
        (
            403,
            "Forbidden",
            r#"{"error":"Invalid API key provided"}"#,
            true,
        ),
        (403, "Forbidden", "insufficient permissions", false),
        (400, "Bad Request", "bad prompt", false),
        (404, "Not Found", "model not found", false),
        (422, "Unprocessable Entity", "invalid payload", false),
    ] {
        let (addr, hits, _rec) =
            spawn_scripted_http_server(vec![ScriptedResponse::json(status, reason, body)]).await;
        let translator = OpenAiTranslator::try_new(
            &format!("http://{addr}/v1"),
            Some("test-key".to_string()),
            "test-model".to_string(),
            3,
            5_000,
        )
        .unwrap();

        let started = std::time::Instant::now();
        let err = translator
            .translate("hello", &Lang::new("en"), &Lang::new("fr"))
            .await
            .expect_err("permanent 4xx must fail");

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "HTTP {status} must fail fast without backoff sleep"
        );
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "HTTP {status} must not be retried"
        );
        if expect_missing_key {
            assert!(
                matches!(err, Error::TranslationMissingApiKey),
                "HTTP {status} expected TranslationMissingApiKey, got {err:?}"
            );
        } else {
            assert!(
                matches!(&err, Error::TranslationRequest(msg) if msg.contains(&status.to_string())),
                "HTTP {status} expected TranslationRequest, got {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn translator_dst_redirect_oversized_and_completion_validation() {
    for (label, response) in [
        (
            "redirect",
            ScriptedResponse {
                status: 302,
                reason: "Found",
                headers: vec![(
                    "Location".to_string(),
                    "http://evil.invalid/steal".to_string(),
                )],
                body: Vec::new(),
            },
        ),
        (
            "truncated",
            ScriptedResponse::completion("partial", "length"),
        ),
        (
            "content_filter",
            ScriptedResponse::completion("blocked", "content_filter"),
        ),
        ("blank", ScriptedResponse::completion("  \"\"  ", "stop")),
        (
            "malformed_json",
            ScriptedResponse::json(200, "OK", b"{not valid json".to_vec()),
        ),
        (
            "oversized",
            ScriptedResponse::json(200, "OK", vec![b'a'; 1024 * 1024 + 64]),
        ),
    ] {
        let (addr, hits, _) = spawn_scripted_http_server(vec![response]).await;
        let translator = OpenAiTranslator::try_new(
            &format!("http://{addr}/v1"),
            Some("key".to_string()),
            "m".to_string(),
            0,
            10,
        )
        .unwrap();
        let err = translator
            .translate("hello", &Lang::new("en"), &Lang::new("fr"))
            .await
            .expect_err(&format!("{label} must be rejected"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "{label} attempt count");
        assert!(
            matches!(
                err,
                Error::TranslationRequest(_) | Error::TranslationInvalidResponse(_)
            ),
            "{label} returned unexpected error: {err:?}"
        );
    }

    // Permanent 301/302/307/308 redirects must short-circuit on attempt 1 even when retry_count = 3.
    for (status, reason) in [
        (301_u16, "Moved Permanently"),
        (302, "Found"),
        (307, "Temporary Redirect"),
        (308, "Permanent Redirect"),
    ] {
        let responses = (0..4)
            .map(|_| ScriptedResponse {
                status,
                reason,
                headers: vec![(
                    "Location".to_string(),
                    "http://evil.invalid/steal".to_string(),
                )],
                body: Vec::new(),
            })
            .collect();
        let (addr, hits, _) = spawn_scripted_http_server(responses).await;
        let translator = OpenAiTranslator::try_new(
            &format!("http://{addr}/v1"),
            Some("key".to_string()),
            "m".to_string(),
            3,
            10,
        )
        .unwrap();
        let err = translator
            .translate("hello", &Lang::new("en"), &Lang::new("fr"))
            .await
            .expect_err(&format!("HTTP {status} redirect must fail immediately"));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "HTTP {status} redirect must not burn retries"
        );
        assert!(
            matches!(err, Error::TranslationRequest(_)),
            "HTTP {status} returned unexpected error: {err:?}"
        );
    }

    for (raw, expected) in [
        ("Bonjour le monde", "Bonjour le monde"),
        ("\"unmatched", "\"unmatched"),
        ("He said \"hi\"", "He said \"hi\""),
        ("'hello'", "hello"),
        ("  \" hi \"  ", "hi"),
    ] {
        let (addr, _, _) =
            spawn_scripted_http_server(vec![ScriptedResponse::completion(raw, "stop")]).await;
        let translator =
            OpenAiTranslator::try_new(&format!("http://{addr}/v1"), None, "m".to_string(), 0, 10)
                .unwrap();
        let out = translator
            .translate("hello", &Lang::new("en"), &Lang::new("fr"))
            .await
            .unwrap();
        assert_eq!(out, expected, "quote stripping failed for {raw:?}");
    }
}

struct UnrenderableEmojiTranslator {
    calls: Arc<AtomicUsize>,
}

impl Translator for UnrenderableEmojiTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo {
            name: "emoji-fail-overlay",
        }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("emoji-fail", "local", "v1")
    }

    fn translate<'a>(
        &'a self,
        _text: &'a str,
        _source: &'a Lang,
        _target: &'a Lang,
    ) -> TranslateFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("Overlay failure trigger 💩".to_string())
        })
    }
}

fn two_page_text_pdf() -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .unwrap();
    let resources = PdfDict::from_iter([(
        "Font",
        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
    )]);

    let mut kids = Vec::new();
    for (idx, text) in ["First page content", "Second page content"]
        .into_iter()
        .enumerate()
    {
        let stream_str = format!("BT\n/F1 14 Tf\n1 0 0 1 50 220 Tm\n({text} {idx}) Tj\nET\n");
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), stream_str.into_bytes()))
            .unwrap();
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(resources.clone())),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
                ),
            ]))
            .unwrap();
        kids.push(PdfVal::Ref(page_id));
    }

    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(kids)),
            ("Count", PdfVal::Int(2)),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    doc.set_root(catalog_id);
    doc.to_bytes().unwrap()
}

#[tokio::test]
async fn overlay_failure_falls_back_to_single_page_without_poisoning_caches() {
    let dir = tempfile::tempdir().unwrap();
    let doc = PdfDocument::from_bytes(two_page_text_pdf()).unwrap();
    assert_eq!(doc.page_count(), 2);

    let calls = Arc::new(AtomicUsize::new(0));
    let config = AppConfig {
        cache: CacheConfig {
            memory_enabled: true,
            memory_max_mb: 16,
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: Some(dir.path().to_path_buf()),
        },
        ..AppConfig::default()
    };
    let cache = TranslationCache::new(&config.cache).unwrap();
    let registry = FontRegistry::from_config(&config).unwrap();
    let translator = PdfTranslator::with_translator_and_cache(
        Arc::new(UnrenderableEmojiTranslator {
            calls: Arc::clone(&calls),
        }),
        cache,
        config,
        registry,
    )
    .unwrap();

    let first = translator
        .translate_page(&doc, PageIndex::new(1))
        .await
        .unwrap();
    assert_eq!(first.outcome, PageOutcome::FallbackOriginal);
    assert!(!first.from_cache());

    let fallback_doc = PdfDocument::from_bytes(first.pdf_bytes).unwrap();
    assert_eq!(fallback_doc.page_count(), 1);
    let extracted = pdf_translator_core::TextExtractor::new(&fallback_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    let text: String = extracted.iter().map(|b| b.text.as_str()).collect();
    assert!(text.contains("Second page content"));
    assert!(!text.contains("First page content"));

    assert_eq!(DiskCache::new(dir.path()).unwrap().len(), 0);
    assert_eq!(
        BlockDiskCache::new(dir.path().join("blocks"))
            .unwrap()
            .len(),
        0
    );
    let second = translator
        .translate_page(&doc, PageIndex::new(1))
        .await
        .unwrap();
    assert_eq!(second.outcome, PageOutcome::FallbackOriginal);
    assert!(!second.from_cache());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn parallel_block_translation_preserves_deterministic_order() {
    struct BarrierEchoTranslator {
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
        barrier: Arc<Barrier>,
        block_one_release: Arc<Notify>,
    }

    impl Translator for BarrierEchoTranslator {
        fn info(&self) -> TranslatorInfo {
            TranslatorInfo {
                name: "barrier-echo",
            }
        }

        fn cache_identity(&self) -> TranslatorCacheIdentity {
            TranslatorCacheIdentity::new("barrier-echo", "local", "v1")
        }

        fn translate<'a>(
            &'a self,
            text: &'a str,
            _source: &'a Lang,
            _target: &'a Lang,
        ) -> TranslateFuture<'a> {
            Box::pin(async move {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak_in_flight.fetch_max(current, Ordering::SeqCst);
                self.barrier.wait().await;
                if text.contains("Block One") {
                    self.block_one_release.notified().await;
                } else {
                    self.block_one_release.notify_one();
                }
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(format!("TR:{text}"))
            })
        }
    }

    let pdf = PdfDocument::from_bytes(multi_block_single_page_pdf(&[
        "Block One",
        "Block Two",
        "Block Three",
        "Block Four",
    ]))
    .unwrap();
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let config = AppConfig {
        cache: CacheConfig {
            memory_enabled: false,
            disk_enabled: false,
            ..CacheConfig::default()
        },
        ..AppConfig::default()
    };
    let translator = PdfTranslator::with_translator(
        Arc::new(BarrierEchoTranslator {
            in_flight,
            peak_in_flight: Arc::clone(&peak),
            barrier: Arc::new(Barrier::new(4)),
            block_one_release: Arc::new(Notify::new()),
        }),
        config,
    )
    .unwrap();

    let result = translator
        .translate_page(&pdf, PageIndex::new(0))
        .await
        .unwrap();
    assert_eq!(
        result.outcome,
        PageOutcome::Translated {
            source: TranslationSource::Fresh
        }
    );
    assert!(peak.load(Ordering::SeqCst) >= 4);

    let out_doc = PdfDocument::from_bytes(result.pdf_bytes).unwrap();
    let blocks = pdf_translator_core::TextExtractor::new(&out_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    let texts: Vec<&str> = blocks.iter().map(|b| b.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "TR:Block One",
            "TR:Block Two",
            "TR:Block Three",
            "TR:Block Four"
        ]
    );
}

fn multi_block_single_page_pdf(lines: &[&str]) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .unwrap();
    let mut content = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let y = 680_i64 - i64::try_from(idx).unwrap() * 110;
        let _ = writeln!(content, "BT\n/F1 14 Tf\n1 0 0 1 40 {y} Tm\n({line}) Tj\nET");
    }
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), content.into_bytes()))
        .unwrap();
    let resources = PdfDict::from_iter([(
        "Font",
        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
    )]);
    let page_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Ref(content_id)),
            ("Resources", PdfVal::Dict(resources)),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 450.into(), 760.into()]),
            ),
        ]))
        .unwrap();
    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    doc.set_root(catalog_id);
    doc.to_bytes().unwrap()
}

#[tokio::test]
async fn layer1_block_cache_reuses_blocks_across_render_changes_and_partial_failure_retry() {
    struct CountingTranslator {
        calls: Arc<Mutex<HashMap<String, usize>>>,
        prefix: Arc<Mutex<String>>,
        fail_once_on: Arc<Mutex<Option<String>>>,
        siblings_done: Arc<AtomicUsize>,
        release_failing: Arc<Notify>,
    }

    impl Translator for CountingTranslator {
        fn info(&self) -> TranslatorInfo {
            TranslatorInfo {
                name: "counting-mock",
            }
        }

        fn cache_identity(&self) -> TranslatorCacheIdentity {
            TranslatorCacheIdentity::new("counting-mock", "local", "v1")
        }

        fn translate<'a>(
            &'a self,
            text: &'a str,
            _source: &'a Lang,
            _target: &'a Lang,
        ) -> TranslateFuture<'a> {
            Box::pin(async move {
                *self
                    .calls
                    .lock()
                    .unwrap()
                    .entry(text.to_string())
                    .or_insert(0) += 1;
                let should_fail = {
                    let mut guard = self.fail_once_on.lock().unwrap();
                    if guard.as_deref() == Some(text) {
                        *guard = None;
                        true
                    } else {
                        false
                    }
                };
                if should_fail {
                    // Wait deterministically for the 4 sibling blocks to finish before failing.
                    while self.siblings_done.load(Ordering::SeqCst) < 4 {
                        self.release_failing.notified().await;
                    }
                    return Err(Error::TranslationRequest(format!(
                        "transient failure on {text}"
                    )));
                }
                let prefix = self.prefix.lock().unwrap().clone();
                if text.starts_with("Retry ")
                    && self.siblings_done.fetch_add(1, Ordering::SeqCst) + 1 >= 4
                {
                    self.release_failing.notify_waiters();
                }
                Ok(format!("{prefix}:{text}"))
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cache_cfg = CacheConfig {
        memory_enabled: true,
        memory_max_mb: 16,
        memory_ttl_seconds: 0,
        disk_enabled: true,
        disk_path: Some(dir.path().to_path_buf()),
    };
    let shared_cache = TranslationCache::new(&cache_cfg).unwrap();
    let calls = Arc::new(Mutex::new(HashMap::new()));
    let prefix = Arc::new(Mutex::new("V1".to_string()));
    let fail_once_on = Arc::new(Mutex::new(None));
    let siblings_done = Arc::new(AtomicUsize::new(0));
    let release_failing = Arc::new(Notify::new());
    let backend: Arc<dyn Translator> = Arc::new(CountingTranslator {
        calls: Arc::clone(&calls),
        prefix: Arc::clone(&prefix),
        fail_once_on: Arc::clone(&fail_once_on),
        siblings_done: Arc::clone(&siblings_done),
        release_failing: Arc::clone(&release_failing),
    });

    let pdf = PdfDocument::from_bytes(multi_block_single_page_pdf(&[
        "Alpha Block",
        "Beta Block",
        "Gamma Block",
        "Delta Block",
    ]))
    .unwrap();
    let page0 = pdf.page_index(0).unwrap();

    let cfg_black = AppConfig {
        text_color: TextColor::black(),
        cache: cache_cfg.clone(),
        ..AppConfig::default()
    };
    let t_black = PdfTranslator::with_translator_and_cache(
        Arc::clone(&backend),
        shared_cache.clone(),
        cfg_black.clone(),
        FontRegistry::from_config(&cfg_black).unwrap(),
    )
    .unwrap();
    let first = t_black.translate_page(&pdf, page0).await.unwrap();
    assert!(!first.from_cache());
    let total_calls = || calls.lock().unwrap().values().sum::<usize>();
    assert_eq!(total_calls(), 4);

    let cfg_blue = AppConfig {
        text_color: TextColor::blue(),
        cache: cache_cfg.clone(),
        ..AppConfig::default()
    };
    let t_blue = PdfTranslator::with_translator_and_cache(
        Arc::clone(&backend),
        shared_cache.clone(),
        cfg_blue.clone(),
        FontRegistry::from_config(&cfg_blue).unwrap(),
    )
    .unwrap();
    let recolored = t_blue.translate_page(&pdf, page0).await.unwrap();
    assert!(!recolored.from_cache());
    assert_eq!(total_calls(), 4);

    let thai_pack = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/fonts/NotoSansThai-Regular.ttf");
    let cfg_pack = AppConfig {
        text_color: TextColor::blue(),
        cache: cache_cfg.clone(),
        font_packs: vec![FontPackConfig {
            kind: FontPackKind::NotoSansThai,
            path: thai_pack,
        }],
        ..AppConfig::default()
    };
    let t_pack = PdfTranslator::with_translator_and_cache(
        Arc::clone(&backend),
        shared_cache.clone(),
        cfg_pack.clone(),
        FontRegistry::from_config(&cfg_pack).unwrap(),
    )
    .unwrap();
    let with_pack = t_pack.translate_page(&pdf, page0).await.unwrap();
    assert!(!with_pack.from_cache());
    assert_eq!(total_calls(), 4);

    let reopened_cache = TranslationCache::new(&cache_cfg).unwrap();
    let cfg_green = AppConfig {
        text_color: TextColor::dark_green(),
        cache: cache_cfg.clone(),
        ..AppConfig::default()
    };
    let t_green = PdfTranslator::with_translator_and_cache(
        Arc::clone(&backend),
        reopened_cache,
        cfg_green.clone(),
        FontRegistry::from_config(&cfg_green).unwrap(),
    )
    .unwrap();
    let green_out = t_green.translate_page(&pdf, page0).await.unwrap();
    assert!(!green_out.from_cache());
    assert_eq!(total_calls(), 4);

    let retry_pdf = PdfDocument::from_bytes(multi_block_single_page_pdf(&[
        "Retry One",
        "Retry Two",
        "Retry Three",
        "Retry Four",
        "Retry Five",
    ]))
    .unwrap();
    *fail_once_on.lock().unwrap() = Some("Retry Five".to_string());

    let err = t_black
        .translate_page(&retry_pdf, retry_pdf.page_index(0).unwrap())
        .await
        .expect_err("attempt 1 must fail on Retry Five");
    assert!(err.to_string().contains("transient failure on Retry Five"));

    let retry_ok = t_black
        .translate_page(&retry_pdf, retry_pdf.page_index(0).unwrap())
        .await
        .expect("attempt 2 must succeed");
    assert!(!retry_ok.from_cache());

    let call_map = calls.lock().unwrap().clone();
    for block in ["Retry One", "Retry Two", "Retry Three", "Retry Four"] {
        assert_eq!(call_map.get(block).copied(), Some(1));
    }
    assert_eq!(call_map.get("Retry Five").copied(), Some(2));
}

#[tokio::test]
async fn layer1_block_cache_force_bypass_no_poisoning_and_clear_wipes_both_layers() {
    struct VersionedBlankableTranslator {
        calls: Arc<AtomicUsize>,
        version: Arc<AtomicUsize>,
        return_blank: Arc<AtomicBool>,
    }

    impl Translator for VersionedBlankableTranslator {
        fn info(&self) -> TranslatorInfo {
            TranslatorInfo {
                name: "versioned-blankable",
            }
        }

        fn cache_identity(&self) -> TranslatorCacheIdentity {
            TranslatorCacheIdentity::new("versioned-blankable", "local", "v1")
        }

        fn translate<'a>(
            &'a self,
            text: &'a str,
            _source: &'a Lang,
            _target: &'a Lang,
        ) -> TranslateFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                if self.return_blank.load(Ordering::SeqCst) {
                    return Ok("   \n\t ".to_string());
                }
                let v = self.version.load(Ordering::SeqCst);
                Ok(format!("REV{v}:{text}"))
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let cache_cfg = CacheConfig {
        memory_enabled: true,
        memory_max_mb: 16,
        memory_ttl_seconds: 0,
        disk_enabled: true,
        disk_path: Some(dir.path().to_path_buf()),
    };
    let cache = TranslationCache::new(&cache_cfg).unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let version = Arc::new(AtomicUsize::new(1));
    let return_blank = Arc::new(AtomicBool::new(true));
    let backend: Arc<dyn Translator> = Arc::new(VersionedBlankableTranslator {
        calls: Arc::clone(&calls),
        version: Arc::clone(&version),
        return_blank: Arc::clone(&return_blank),
    });

    let pdf = PdfDocument::from_bytes(multi_block_single_page_pdf(&["First Line", "Second Line"]))
        .unwrap();
    let page0 = pdf.page_index(0).unwrap();

    let cfg = AppConfig {
        cache: cache_cfg.clone(),
        ..AppConfig::default()
    };
    let translator = PdfTranslator::with_translator_and_cache(
        Arc::clone(&backend),
        cache.clone(),
        cfg.clone(),
        FontRegistry::from_config(&cfg).unwrap(),
    )
    .unwrap();

    let blank_err = translator
        .translate_page(&pdf, page0)
        .await
        .expect_err("blank block translation must be rejected");
    assert!(matches!(blank_err, Error::TranslationInvalidResponse(_)));
    assert_eq!(DiskCache::new(dir.path()).unwrap().len(), 0);
    assert_eq!(
        BlockDiskCache::new(dir.path().join("blocks"))
            .unwrap()
            .len(),
        0
    );

    return_blank.store(false, Ordering::SeqCst);
    let calls_before = calls.load(Ordering::SeqCst);
    let rev1 = translator.translate_page(&pdf, page0).await.unwrap();
    assert!(!rev1.from_cache());
    assert_eq!(calls.load(Ordering::SeqCst) - calls_before, 2);

    version.store(2, Ordering::SeqCst);
    let calls_before_force = calls.load(Ordering::SeqCst);
    let rev2 = translator
        .translate_page_with_mode(&pdf, page0, TranslateMode::ForceRefresh)
        .await
        .unwrap();
    assert!(!rev2.from_cache());
    assert_eq!(calls.load(Ordering::SeqCst) - calls_before_force, 2);
    let rev2_doc = PdfDocument::from_bytes(rev2.pdf_bytes).unwrap();
    let rev2_texts: Vec<String> = pdf_translator_core::TextExtractor::new(&rev2_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect();
    assert_eq!(rev2_texts, vec!["REV2:First Line", "REV2:Second Line"]);

    cache.clear().await;
    assert_eq!(DiskCache::new(dir.path()).unwrap().len(), 0);
    assert_eq!(
        BlockDiskCache::new(dir.path().join("blocks"))
            .unwrap()
            .len(),
        0
    );

    version.store(3, Ordering::SeqCst);
    let calls_before_after_clear = calls.load(Ordering::SeqCst);
    let rev3 = translator.translate_page(&pdf, page0).await.unwrap();
    assert!(!rev3.from_cache());
    assert_eq!(calls.load(Ordering::SeqCst) - calls_before_after_clear, 2);
    let rev3_doc = PdfDocument::from_bytes(rev3.pdf_bytes).unwrap();
    let rev3_texts: Vec<String> = pdf_translator_core::TextExtractor::new(&rev3_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect();
    assert_eq!(rev3_texts, vec!["REV3:First Line", "REV3:Second Line"]);
}

#[tokio::test(flavor = "current_thread")]
async fn otlp_http_json_exports_spans_status_events_headers_and_traceparent() {
    type CapturedOtlpRequest = (String, HashMap<String, String>, serde_json::Value);
    let otlp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let otlp_addr = otlp_listener.local_addr().unwrap();
    let captured_requests: Arc<Mutex<Vec<CapturedOtlpRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_requests);
    let collector_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = otlp_listener.accept().await else {
                break;
            };
            let Some((headers, body)) = read_full_http_request(&mut stream).await else {
                continue;
            };
            let header_map = parse_header_map(&headers);
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body) {
                captured_clone
                    .lock()
                    .unwrap()
                    .push((headers, header_map, json));
            }
            let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = stream.write_all(response).await;
            let _ = stream.shutdown().await;
        }
    });

    let (llm_addr, _, llm_recorded) = spawn_scripted_http_server(vec![
        ScriptedResponse::completion("Translated OTLP sample", "stop"),
        ScriptedResponse::json(500, "Internal Server Error", "simulated llm outage"),
    ])
    .await;

    // Exercise exact traces endpoint parsing (does not append /v1/traces) and custom OTLP headers.
    let endpoint =
        OtlpEndpoint::parse_traces_endpoint(&format!("http://{otlp_addr}/custom/otlp/traces"))
            .unwrap();
    let otlp_cfg = OtlpConfig::new(endpoint, "pdf-translator-dst")
        .with_header("authorization", "Bearer otlp-dst-secret")
        .unwrap()
        .with_header("x-otlp-tenant", "swarm-wave3")
        .unwrap()
        .with_flush_interval(Duration::from_secs(60));
    let (otlp_layer, otlp_guard) = init_otlp_layer(otlp_cfg).unwrap();

    // Register two live `Dispatch` handles up front so `tracing-core`'s
    // `has_just_one` fast path is disabled before parallel test threads hit
    // unregistered callsites without a subscriber.
    let _multi_dispatch_guards = (
        tracing::Dispatch::new(tracing_subscriber::registry()),
        tracing::Dispatch::new(tracing_subscriber::registry()),
    );
    let subscriber = tracing_subscriber::registry().with(otlp_layer);
    let _default_guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();

    let pdf = PdfDocument::from_bytes(multi_block_single_page_pdf(&["Bonjour OTLP"])).unwrap();
    let mut app_cfg = AppConfig::default();
    app_cfg.translator.api_base = format!("http://{llm_addr}/v1");
    app_cfg.translator.model = "otlp-test-model".to_string();
    app_cfg.translator.retry_count = 0;
    app_cfg.cache.memory_enabled = true;
    app_cfg.cache.disk_enabled = false;
    let pdf_translator = PdfTranslator::new(app_cfg).unwrap();

    let root_span = tracing::info_span!("translate_page_test", page = 0usize);
    let translated = pdf_translator
        .translate_page(&pdf, pdf.page_index(0).unwrap())
        .instrument(root_span)
        .await
        .unwrap();
    assert_eq!(
        translated.outcome,
        PageOutcome::Translated {
            source: TranslationSource::Fresh
        }
    );

    // Second traced operation verifies STATUS_CODE_ERROR and WARN/ERROR on_event export.
    let failing_translator = OpenAiTranslator::try_new(
        &format!("http://{llm_addr}/v1"),
        None,
        "otlp-error-model".to_string(),
        0,
        10,
    )
    .unwrap();
    let error_root = tracing::info_span!("error_event_root");
    async {
        tracing::warn!(detail = "retry-warn", "simulated warning event");
        let err = failing_translator
            .translate("trigger failure", &Lang::new("en"), &Lang::new("fr"))
            .await
            .expect_err("HTTP 500 must fail with retry_count=0");
        tracing::error!(reason = %err, "simulated fatal error event");
    }
    .instrument(error_root)
    .await;

    otlp_guard.shutdown().await;
    collector_task.abort();

    let requests = captured_requests.lock().unwrap().clone();
    assert!(!requests.is_empty());
    for (raw_headers, header_map, _) in &requests {
        assert!(
            raw_headers.starts_with("POST /custom/otlp/traces HTTP/1.1"),
            "expected exact traces endpoint path, got: {raw_headers}"
        );
        assert_eq!(
            header_map.get("authorization").map(String::as_str),
            Some("Bearer otlp-dst-secret")
        );
        assert_eq!(
            header_map.get("x-otlp-tenant").map(String::as_str),
            Some("swarm-wave3")
        );
        assert_eq!(
            header_map.get("content-type").map(String::as_str),
            Some("application/json")
        );
    }

    let mut spans_by_name: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    for (_, _, payload) in &requests {
        for rs in payload["resourceSpans"].as_array().unwrap() {
            for ss in rs["scopeSpans"].as_array().unwrap() {
                for span in ss["spans"].as_array().unwrap() {
                    let name = span["name"].as_str().unwrap().to_string();
                    spans_by_name.entry(name).or_default().push(span.clone());
                }
            }
        }
    }

    let observed_names: HashSet<&str> = spans_by_name.keys().map(String::as_str).collect();
    for required in [
        "translate_page_test",
        "translate_page",
        "extract_blocks",
        "cache_get",
        "translate_blocks",
        "block_cache_get",
        "llm_translate",
        "llm_http_attempt",
        "pdf_overlay",
        "font_subset",
        "block_cache_insert",
        "cache_insert",
        "error_event_root",
    ] {
        assert!(
            observed_names.contains(required),
            "missing expected OTLP span `{required}`; observed: {observed_names:?}"
        );
    }

    let root = &spans_by_name["translate_page_test"][0];
    let root_trace_id = root["traceId"].as_str().unwrap();
    let root_span_id = root["spanId"].as_str().unwrap();
    assert!(root.get("parentSpanId").is_none());

    let translate_page_span = &spans_by_name["translate_page"][0];
    let translate_page_span_id = translate_page_span["spanId"].as_str().unwrap();
    assert_eq!(
        translate_page_span["traceId"].as_str().unwrap(),
        root_trace_id
    );
    assert_eq!(
        translate_page_span["parentSpanId"].as_str().unwrap(),
        root_span_id
    );

    let translate_blocks_span = &spans_by_name["translate_blocks"][0];
    let translate_blocks_span_id = translate_blocks_span["spanId"].as_str().unwrap();
    assert_eq!(
        translate_blocks_span["parentSpanId"].as_str().unwrap(),
        translate_page_span_id
    );

    let ok_llm = spans_by_name["llm_translate"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(root_trace_id))
        .expect("success llm_translate span");
    assert_eq!(
        ok_llm["parentSpanId"].as_str().unwrap(),
        translate_blocks_span_id
    );
    assert_eq!(ok_llm["status"]["code"].as_u64(), Some(0));

    let ok_attempt = spans_by_name["llm_http_attempt"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(root_trace_id))
        .expect("success llm_http_attempt span");
    let ok_attempt_span_id = ok_attempt["spanId"].as_str().unwrap();
    assert_eq!(
        ok_attempt["parentSpanId"].as_str().unwrap(),
        ok_llm["spanId"].as_str().unwrap()
    );
    assert_eq!(ok_attempt["kind"].as_u64(), Some(3));
    assert_eq!(ok_attempt["status"]["code"].as_u64(), Some(0));

    // Verify outbound W3C traceparent header sent to OpenAI matches active attempt span.
    let tp_first = llm_recorded
        .lock()
        .unwrap()
        .first()
        .and_then(|req| req.header("traceparent").map(ToOwned::to_owned))
        .expect("outbound LLM request missing W3C traceparent header");
    let expected_tp = format!("00-{root_trace_id}-{ok_attempt_span_id}-01");
    assert_eq!(tp_first, expected_tp);
    let (parsed_tid, parsed_sid) = parse_traceparent(&tp_first).expect("valid traceparent");
    assert_eq!(format!("{:032x}", parsed_tid.get()), root_trace_id);
    assert_eq!(format!("{:016x}", parsed_sid.get()), ok_attempt_span_id);

    // Verify STATUS_CODE_ERROR (2) and WARN/ERROR on_event capture on the failing trace.
    let err_root = &spans_by_name["error_event_root"][0];
    let err_trace_id = err_root["traceId"].as_str().unwrap();
    assert_eq!(err_root["status"]["code"].as_u64(), Some(2));
    assert_eq!(
        err_root["status"]["message"].as_str(),
        Some("simulated fatal error event")
    );
    let err_events = err_root["events"].as_array().expect("span events array");
    assert!(
        err_events
            .iter()
            .any(|ev| ev["name"] == "simulated warning event"),
        "missing WARN on_event in {err_events:?}"
    );
    assert!(
        err_events
            .iter()
            .any(|ev| ev["name"] == "simulated fatal error event"),
        "missing ERROR on_event in {err_events:?}"
    );

    let err_llm = spans_by_name["llm_translate"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(err_trace_id))
        .expect("failing llm_translate span");
    assert_eq!(err_llm["status"]["code"].as_u64(), Some(2));

    let err_attempt = spans_by_name["llm_http_attempt"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(err_trace_id))
        .expect("failing llm_http_attempt span");
    assert_eq!(err_attempt["status"]["code"].as_u64(), Some(2));
}

#[tokio::test(flavor = "current_thread")]
async fn otlp_exporter_drops_newest_non_blocking_when_collector_unreachable() {
    let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    let stall_task = tokio::spawn(async move {
        let mut held_sockets = Vec::new();
        while let Ok((socket, _)) = stall_listener.accept().await {
            held_sockets.push(socket);
        }
        held_sockets.len()
    });

    let endpoint = OtlpEndpoint::parse(&format!("http://{stall_addr}")).unwrap();
    let cfg = OtlpConfig::new(endpoint, "otlp-backpressure-test")
        .with_channel_capacity(4)
        .with_max_batch_size(2)
        .with_flush_interval(Duration::from_secs(60))
        .with_timeouts(
            Duration::from_millis(150),
            Duration::from_millis(200),
            Duration::from_millis(300),
        );
    let _multi_dispatch_guards = (
        tracing::Dispatch::new(tracing_subscriber::registry()),
        tracing::Dispatch::new(tracing_subscriber::registry()),
    );
    let (layer, guard) = init_otlp_layer(cfg).unwrap();
    let subscriber = tracing_subscriber::registry().with(layer);

    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        for idx in 0..64_u64 {
            let span = tracing::info_span!("hot_path_span", idx);
            let _entered = span.enter();
        }
    });
    assert!(guard.dropped_spans() >= 50);

    let shutdown_started = std::time::Instant::now();
    guard.shutdown().await;
    assert!(shutdown_started.elapsed() < Duration::from_secs(2));
    stall_task.abort();

    let closed_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = closed_listener.local_addr().unwrap();
    drop(closed_listener);

    let closed_endpoint = OtlpEndpoint::parse(&format!("http://{closed_addr}")).unwrap();
    let closed_cfg = OtlpConfig::new(closed_endpoint, "otlp-refused-test").with_timeouts(
        Duration::from_millis(200),
        Duration::from_millis(200),
        Duration::from_millis(500),
    );
    let (closed_layer, closed_guard) = init_otlp_layer(closed_cfg).unwrap();
    let closed_sub = tracing_subscriber::registry().with(closed_layer);
    tracing::subscriber::with_default(closed_sub, || {
        let span = tracing::info_span!("refused_collector_span", ok = true);
        let _entered = span.enter();
    });
    closed_guard.shutdown().await;
}

#[derive(Debug, Clone)]
struct ParsedBatchItem {
    id: usize,
    text: String,
    lines: Option<usize>,
}

#[derive(Debug, Clone)]
enum ParsedLlmPrompt {
    Single(String),
    Batch(Vec<ParsedBatchItem>),
}

#[derive(Debug, Clone)]
struct CapturedLlmCall {
    headers_lower: HashMap<String, String>,
    prompt: ParsedLlmPrompt,
    body_json: serde_json::Value,
}

impl CapturedLlmCall {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers_lower
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    fn response_format(&self) -> Option<&serde_json::Value> {
        self.body_json.get("response_format")
    }

    fn response_format_type(&self) -> Option<&str> {
        self.response_format()
            .and_then(|rf| rf.get("type"))
            .and_then(serde_json::Value::as_str)
    }
}

fn parse_llm_request_body(payload: &serde_json::Value) -> ParsedLlmPrompt {
    let content = payload["messages"]
        .as_array()
        .and_then(|msgs| {
            msgs.iter()
                .rev()
                .find(|m| m["role"].as_str() == Some("user"))
                .or_else(|| msgs.first())
        })
        .and_then(|m| m["content"].as_str())
        .unwrap_or("");
    if let Some((_, json_part)) = content.split_once("\n\nInput JSON:\n")
        && let Ok(batch_val) = serde_json::from_str::<serde_json::Value>(json_part.trim())
        && let Some(items) = batch_val["items"].as_array()
    {
        let parsed = items
            .iter()
            .map(|item| ParsedBatchItem {
                id: usize::try_from(item["id"].as_u64().unwrap()).unwrap(),
                text: item["text"].as_str().unwrap().to_string(),
                lines: item
                    .get("lines")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| usize::try_from(v).unwrap()),
            })
            .collect();
        return ParsedLlmPrompt::Batch(parsed);
    }
    if let Some((_, quoted)) = content.split_once("\n\nText: \"")
        && let Some(inner) = quoted.strip_suffix('"')
    {
        return ParsedLlmPrompt::Single(inner.to_string());
    }
    ParsedLlmPrompt::Single(content.to_string())
}

async fn spawn_dynamic_llm_server<F>(
    handler: F,
) -> (
    std::net::SocketAddr,
    Arc<Mutex<Vec<CapturedLlmCall>>>,
    tokio::task::JoinHandle<()>,
)
where
    F: Fn(&CapturedLlmCall, usize) -> ScriptedResponse + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let counter = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(handler);

    let recorded_loop = Arc::clone(&recorded);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let recorded_conn = Arc::clone(&recorded_loop);
            let counter_conn = Arc::clone(&counter);
            let handler_conn = Arc::clone(&handler);
            tokio::spawn(async move {
                let Some((raw_headers, body)) = read_full_http_request(&mut stream).await else {
                    return;
                };
                let headers_lower = parse_header_map(&raw_headers);
                let body_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let prompt = parse_llm_request_body(&body_json);
                let call = CapturedLlmCall {
                    headers_lower,
                    prompt,
                    body_json,
                };
                let call_idx = counter_conn.fetch_add(1, Ordering::SeqCst);
                recorded_conn.lock().unwrap().push(call.clone());

                let resp = handler_conn(&call, call_idx);
                let mut head = format!(
                    "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    resp.status,
                    resp.reason,
                    resp.body.len()
                );
                for (k, v) in &resp.headers {
                    let _ = write!(head, "{k}: {v}\r\n");
                }
                head.push_str("\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&resp.body).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (addr, recorded, task)
}

fn escape_pdf_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '(' => out.push_str("\\("),
            ')' => out.push_str("\\)"),
            _ => out.push(ch),
        }
    }
    out
}

fn multi_block_tall_pdf(lines: &[&str]) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .unwrap();
    let spacing = 48_i64;
    let height = (i64::try_from(lines.len()).unwrap() * spacing + 140).max(760);
    let mut content = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let y = height - 70 - i64::try_from(idx).unwrap() * spacing;
        let _ = writeln!(
            content,
            "BT\n/F1 12 Tf\n1 0 0 1 40 {y} Tm\n({}) Tj\nET",
            escape_pdf_text(line)
        );
    }
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), content.into_bytes()))
        .unwrap();
    let resources = PdfDict::from_iter([(
        "Font",
        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
    )]);
    let page_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Ref(content_id)),
            ("Resources", PdfVal::Dict(resources)),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 520.into(), height.into()]),
            ),
        ]))
        .unwrap();
    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    doc.set_root(catalog_id);
    doc.to_bytes().unwrap()
}

fn verse_and_prose_single_page_pdf() -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .unwrap();
    let content = concat!(
        "BT\n/F1 14 Tf\n",
        "1 0 0 1 40 620 Tm\n(Cricket sang) Tj\n",
        "24 -20 Td\n(through summer) Tj\n",
        "-12 -20 Td\n(winter arrived) Tj\n",
        "18 -20 Td\n(nothing remained) Tj\n",
        "ET\n",
        "BT\n/F1 14 Tf\n",
        "1 0 0 1 40 420 Tm\n(Ordinary prose block below the stanza.) Tj\n",
        "ET\n",
    );
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), content.as_bytes().to_vec()))
        .unwrap();
    let resources = PdfDict::from_iter([(
        "Font",
        PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
    )]);
    let page_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Ref(content_id)),
            ("Resources", PdfVal::Dict(resources)),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 450.into(), 700.into()]),
            ),
        ]))
        .unwrap();
    doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    doc.set_root(catalog_id);
    doc.to_bytes().unwrap()
}

fn batch_json_response(items: &[ParsedBatchItem], prefix: &str) -> String {
    let entries: Vec<serde_json::Value> = items
        .iter()
        .map(|item| {
            let text = item
                .text
                .split('\n')
                .map(|line| format!("{prefix}:{line}"))
                .collect::<Vec<_>>()
                .join("\n");
            serde_json::json!({ "id": item.id, "text": text })
        })
        .collect();
    serde_json::json!({ "translations": entries }).to_string()
}

#[tokio::test]
async fn dst_batch_single_http_l1_cache_dedup_partial_hits_and_line_hints() {
    let (addr, recorded, server_task) = spawn_dynamic_llm_server(|call, _| match &call.prompt {
        ParsedLlmPrompt::Batch(items) => {
            ScriptedResponse::completion(&batch_json_response(items, "TR"), "stop")
        }
        ParsedLlmPrompt::Single(text) => {
            ScriptedResponse::completion(&format!("TR:{text}"), "stop")
        }
    })
    .await;

    let dir = tempfile::tempdir().unwrap();
    let cache_cfg = CacheConfig {
        memory_enabled: true,
        memory_max_mb: 16,
        memory_ttl_seconds: 0,
        disk_enabled: true,
        disk_path: Some(dir.path().to_path_buf()),
    };
    let shared_cache = TranslationCache::new(&cache_cfg).unwrap();

    let make_translator = |text_color: TextColor, cache: TranslationCache| {
        let mut cfg = AppConfig {
            text_color,
            cache: cache_cfg.clone(),
            ..AppConfig::default()
        };
        cfg.translator.api_base = format!("http://{addr}/v1");
        cfg.translator.model = "batch-model".to_string();
        cfg.translator.retry_count = 0;
        let registry = FontRegistry::from_config(&cfg).unwrap();
        PdfTranslator::with_client_cache_and_registry(virtual_clock_client(), cfg, cache, registry)
            .unwrap()
    };

    let page_blocks = [
        "Title Alpha",
        "Paragraph Beta",
        "Paragraph Gamma",
        "Paragraph Delta",
        "Paragraph Epsilon",
        "Footer Zeta",
    ];
    let pdf1 = PdfDocument::from_bytes(multi_block_tall_pdf(&page_blocks)).unwrap();
    let page0 = pdf1.page_index(0).unwrap();

    // 1. Multi-block page translates in 1 HTTP batch request.
    let t_black = make_translator(TextColor::black(), shared_cache.clone());
    let first = t_black.translate_page(&pdf1, page0).await.unwrap();
    assert_eq!(
        first.outcome,
        PageOutcome::Translated {
            source: TranslationSource::Fresh
        }
    );
    {
        let calls = recorded.lock().unwrap();
        assert_eq!(
            calls.len(),
            1,
            "6-block page must issue exactly 1 HTTP call"
        );
        match &calls[0].prompt {
            ParsedLlmPrompt::Batch(items) => assert_eq!(items.len(), 6),
            ParsedLlmPrompt::Single(s) => panic!("expected batch prompt, got single: {s:?}"),
        }
    }
    let out1 = PdfDocument::from_bytes(first.pdf_bytes).unwrap();
    let texts1: Vec<String> = pdf_translator_core::TextExtractor::new(&out1)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect();
    let expected1: Vec<String> = page_blocks.iter().map(|s| format!("TR:{s}")).collect();
    assert_eq!(texts1, expected1);

    // 2. Identical second run hits L2 page cache with 0 HTTP requests.
    let second = t_black.translate_page(&pdf1, page0).await.unwrap();
    assert!(second.from_cache());
    assert_eq!(recorded.lock().unwrap().len(), 1);

    // 3. Re-render with different text_color misses L2 but hits L1 for every block -> 0 HTTP requests.
    let t_blue = make_translator(TextColor::blue(), shared_cache.clone());
    let third = t_blue.translate_page(&pdf1, page0).await.unwrap();
    assert!(!third.from_cache());
    assert_eq!(recorded.lock().unwrap().len(), 1);

    // 4. Reopened cold memory cache still hits L1 disk block cache -> 0 HTTP requests.
    let reopened = TranslationCache::new(&cache_cfg).unwrap();
    let t_green = make_translator(TextColor::dark_green(), reopened);
    let fourth = t_green.translate_page(&pdf1, page0).await.unwrap();
    assert!(!fourth.from_cache());
    assert_eq!(recorded.lock().unwrap().len(), 1);

    // 5. Partial L1 hits + duplicate uncached blocks send ONLY unique misses in 1 batch request.
    let mixed_blocks = [
        "Title Alpha",
        "Repeated Header",
        "Unique Body One",
        "Repeated Header",
        "Footer Zeta",
        "Unique Body Two",
        "Repeated Header",
    ];
    let pdf2 = PdfDocument::from_bytes(multi_block_tall_pdf(&mixed_blocks)).unwrap();
    let mixed_out = t_black
        .translate_page(&pdf2, pdf2.page_index(0).unwrap())
        .await
        .unwrap();
    assert!(!mixed_out.from_cache());
    {
        let calls = recorded.lock().unwrap();
        assert_eq!(
            calls.len(),
            2,
            "partial L1 + duplicates must add exactly 1 HTTP request"
        );
        match &calls[1].prompt {
            ParsedLlmPrompt::Batch(items) => {
                let sent_texts: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
                assert_eq!(
                    sent_texts,
                    vec!["Repeated Header", "Unique Body One", "Unique Body Two"]
                );
            }
            ParsedLlmPrompt::Single(s) => panic!("expected batch prompt, got single: {s:?}"),
        }
    }
    let out2 = PdfDocument::from_bytes(mixed_out.pdf_bytes).unwrap();
    let texts2: Vec<String> = pdf_translator_core::TextExtractor::new(&out2)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect();
    let expected2: Vec<String> = mixed_blocks.iter().map(|s| format!("TR:{s}")).collect();
    assert_eq!(texts2, expected2);

    // 6. Semantic line-structure block carries exact expected line count hint in batch JSON.
    let verse_pdf = PdfDocument::from_bytes(verse_and_prose_single_page_pdf()).unwrap();
    let verse_out = t_black
        .translate_page(&verse_pdf, verse_pdf.page_index(0).unwrap())
        .await
        .unwrap();
    assert!(!verse_out.from_cache());
    {
        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 3);
        match &calls[2].prompt {
            ParsedLlmPrompt::Batch(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].lines, Some(4));
                assert_eq!(items[1].lines, None);
            }
            ParsedLlmPrompt::Single(s) => panic!("expected batch prompt, got single: {s:?}"),
        }
    }

    // 7. Direct translate_batch edge cases: empty, 1-item direct delegation, same-lang no-op,
    // and mixed blank + non-blank preservation.
    let calls_before = recorded.lock().unwrap().len();
    let direct = OpenAiTranslator::with_client(
        virtual_clock_client(),
        ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
        None,
        "batch-model".to_string(),
        0,
        10,
    );
    assert!(direct.supports_batch());
    assert!(
        direct
            .translate_batch(&[], &Lang::new("en"), &Lang::new("fr"))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(recorded.lock().unwrap().len(), calls_before);

    let same_lang_items = [
        BatchTranslationItem::new(0, "Unchanged A", None),
        BatchTranslationItem::new(1, "Unchanged B", None),
    ];
    let same_lang_out = direct
        .translate_batch(&same_lang_items, &Lang::new("en"), &Lang::new("en"))
        .await
        .unwrap();
    assert_eq!(same_lang_out, vec!["Unchanged A", "Unchanged B"]);
    assert_eq!(recorded.lock().unwrap().len(), calls_before);

    let single_item = [BatchTranslationItem::new(0, "Only One Block", None)];
    let single_out = direct
        .translate_batch(&single_item, &Lang::new("en"), &Lang::new("fr"))
        .await
        .unwrap();
    assert_eq!(single_out, vec!["TR:Only One Block"]);
    let calls = recorded.lock().unwrap().clone();
    assert_eq!(calls.len(), calls_before + 1);
    assert!(matches!(
        calls[calls_before].prompt,
        ParsedLlmPrompt::Single(_)
    ));

    let mixed_blank_items = [
        BatchTranslationItem::new(0, "   ", None),
        BatchTranslationItem::new(1, "Real One", None),
        BatchTranslationItem::new(2, "Real Two", None),
    ];
    let mixed_blank_out = direct
        .translate_batch(&mixed_blank_items, &Lang::new("en"), &Lang::new("fr"))
        .await
        .unwrap();
    assert_eq!(mixed_blank_out, vec!["   ", "TR:Real One", "TR:Real Two"]);

    server_task.abort();
}

#[tokio::test]
async fn dst_batch_chunking_bounds_max_blocks_and_max_input_chars() {
    let (addr, recorded, server_task) = spawn_dynamic_llm_server(|call, _| match &call.prompt {
        ParsedLlmPrompt::Batch(items) => {
            ScriptedResponse::completion(&batch_json_response(items, "CH"), "stop")
        }
        ParsedLlmPrompt::Single(text) => {
            ScriptedResponse::completion(&format!("CH:{text}"), "stop")
        }
    })
    .await;

    // 1. Page with 25 distinct blocks (> MAX_BATCH_BLOCKS = 16) splits into 2 bounded chunks (16 + 9).
    let labels: Vec<String> = (0..25_usize)
        .map(|idx| format!("Large page block {idx:02}"))
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let pdf = PdfDocument::from_bytes(multi_block_tall_pdf(&label_refs)).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig {
        cache: CacheConfig {
            memory_enabled: true,
            memory_max_mb: 16,
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: Some(dir.path().to_path_buf()),
        },
        ..AppConfig::default()
    };
    cfg.translator.api_base = format!("http://{addr}/v1");
    cfg.translator.model = "chunk-model".to_string();
    cfg.translator.retry_count = 0;
    let shared_cache = TranslationCache::new(&cfg.cache).unwrap();
    let registry = FontRegistry::from_config(&cfg).unwrap();
    let pdf_translator = PdfTranslator::with_client_cache_and_registry(
        virtual_clock_client(),
        cfg.clone(),
        shared_cache.clone(),
        registry,
    )
    .unwrap();

    let result = pdf_translator
        .translate_page(&pdf, pdf.page_index(0).unwrap())
        .await
        .unwrap();
    assert!(!result.from_cache());

    let calls = recorded.lock().unwrap().clone();
    assert_eq!(calls.len(), 2, "25 blocks must split into 2 bounded chunks");
    let mut sizes = Vec::new();
    for call in &calls {
        match &call.prompt {
            ParsedLlmPrompt::Batch(items) => {
                assert!(items.len() <= MAX_BATCH_BLOCKS);
                let total_chars: usize = items.iter().map(|i| i.text.chars().count()).sum();
                assert!(total_chars <= MAX_BATCH_INPUT_CHARS);
                sizes.push(items.len());
            }
            ParsedLlmPrompt::Single(_) => panic!("expected batch chunks for 25-block page"),
        }
    }
    sizes.sort_unstable();
    assert_eq!(sizes, vec![9, 16]);

    let out_doc = PdfDocument::from_bytes(result.pdf_bytes).unwrap();
    let out_texts: Vec<String> = pdf_translator_core::TextExtractor::new(&out_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect();
    let expected: Vec<String> = labels.iter().map(|s| format!("CH:{s}")).collect();
    assert_eq!(out_texts, expected);

    // 2. Inputs exceeding MAX_BATCH_INPUT_CHARS (8_000) split cleanly, and an oversized
    // single block (> 8_000 chars) delegates directly to single-block translate.
    recorded.lock().unwrap().clear();
    let direct = OpenAiTranslator::with_client(
        virtual_clock_client(),
        ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
        None,
        "chunk-model".to_string(),
        0,
        10,
    );
    let b0 = "a".repeat(3_500);
    let b1 = "b".repeat(3_500);
    let b2 = "c".repeat(3_500);
    let b3 = "d".repeat(8_500);
    let b4 = "short tail".to_string();
    let inputs = [
        b0.as_str(),
        b1.as_str(),
        b2.as_str(),
        b3.as_str(),
        b4.as_str(),
    ];
    let items: Vec<BatchTranslationItem<'_>> = inputs
        .iter()
        .enumerate()
        .map(|(id, text)| BatchTranslationItem::new(id, text, None))
        .collect();

    let translated = direct
        .translate_batch(&items, &Lang::new("en"), &Lang::new("fr"))
        .await
        .unwrap();
    let expected_direct: Vec<String> = inputs.iter().map(|s| format!("CH:{s}")).collect();
    assert_eq!(translated, expected_direct);

    let calls = recorded.lock().unwrap().clone();
    // Chunks: [b0, b1] (7000 chars, batch), [b2] (3500 chars, single),
    // [b3] (8500 chars, single), [b4] (10 chars, single).
    assert_eq!(calls.len(), 4);
    let mut batch_calls = 0usize;
    let mut single_calls = 0usize;
    for call in &calls {
        match &call.prompt {
            ParsedLlmPrompt::Batch(chunk) => {
                batch_calls += 1;
                assert!(chunk.len() <= MAX_BATCH_BLOCKS);
                let chars: usize = chunk.iter().map(|i| i.text.chars().count()).sum();
                assert!(chars <= MAX_BATCH_INPUT_CHARS);
            }
            ParsedLlmPrompt::Single(_) => single_calls += 1,
        }
    }
    assert_eq!(batch_calls, 1);
    assert_eq!(single_calls, 3);

    server_task.abort();
}

#[tokio::test]
async fn dst_seeded_batch_fault_injection_validation_retries_and_fallback() {
    #[derive(Clone, Copy, Debug)]
    enum BatchFault {
        FencedJson,
        ReorderedValidIds,
        Transient429ThenValid,
        Transient503ThenFenced,
        MalformedProse,
        MissingId,
        DuplicateId,
        OutOfRangeId,
        EmptyTranslation,
        TruncatedLength,
    }

    let base_seed = dst_seed(DEFAULT_CACHE_DST_SEED);
    let trials = dst_trials(8);
    let mut rng = SplitMix64::new(base_seed ^ 0x4040_0004);

    let deterministic_suite = [
        BatchFault::FencedJson,
        BatchFault::ReorderedValidIds,
        BatchFault::Transient429ThenValid,
        BatchFault::Transient503ThenFenced,
        BatchFault::MalformedProse,
        BatchFault::MissingId,
        BatchFault::DuplicateId,
        BatchFault::OutOfRangeId,
        BatchFault::EmptyTranslation,
        BatchFault::TruncatedLength,
    ];

    let total_cases = deterministic_suite.len() + trials;
    for case_idx in 0..total_cases {
        let fault = if case_idx < deterministic_suite.len() {
            deterministic_suite[case_idx]
        } else {
            deterministic_suite[rng.range_usize(0, deterministic_suite.len())]
        };

        let block_count = rng.range_usize(3, 6);
        let source_blocks: Vec<String> = (0..block_count)
            .map(|i| format!("Case{case_idx} Block{i} Text"))
            .collect();
        let source_refs: Vec<&str> = source_blocks.iter().map(String::as_str).collect();
        let pdf = PdfDocument::from_bytes(multi_block_tall_pdf(&source_refs)).unwrap();

        let batch_attempt = Arc::new(AtomicUsize::new(0));
        let batch_attempt_cb = Arc::clone(&batch_attempt);
        let (addr, recorded, server_task) = spawn_dynamic_llm_server(move |call, _| match &call
            .prompt
        {
            ParsedLlmPrompt::Single(text) => {
                ScriptedResponse::completion(&format!("FB:{text}"), "stop")
            }
            ParsedLlmPrompt::Batch(items) => {
                let attempt = batch_attempt_cb.fetch_add(1, Ordering::SeqCst);
                match fault {
                    BatchFault::FencedJson => {
                        let json = batch_json_response(items, "OK");
                        ScriptedResponse::completion(&format!("```json\n{json}\n```"), "stop")
                    }
                    BatchFault::ReorderedValidIds => {
                        let mut reversed = items.clone();
                        reversed.reverse();
                        let json = batch_json_response(&reversed, "OK");
                        ScriptedResponse::completion(&json, "stop")
                    }
                    BatchFault::Transient429ThenValid => {
                        if attempt == 0 {
                            ScriptedResponse {
                                status: 429,
                                reason: "Too Many Requests",
                                headers: vec![("Retry-After".to_string(), "0".to_string())],
                                body: b"rate limited".to_vec(),
                            }
                        } else {
                            ScriptedResponse::completion(&batch_json_response(items, "OK"), "stop")
                        }
                    }
                    BatchFault::Transient503ThenFenced => {
                        if attempt == 0 {
                            ScriptedResponse::json(503, "Service Unavailable", "busy")
                        } else {
                            let json = batch_json_response(items, "OK");
                            ScriptedResponse::completion(&format!("```JSON\r\n{json}\r\n```"), "stop")
                        }
                    }
                    BatchFault::MalformedProse => ScriptedResponse::completion(
                        "Sure! Here are your translated blocks:\n1. Not JSON at all.",
                        "stop",
                    ),
                    BatchFault::MissingId => {
                        let truncated = &items[..items.len() - 1];
                        ScriptedResponse::completion(&batch_json_response(truncated, "BAD"), "stop")
                    }
                    BatchFault::DuplicateId => {
                        let mut dup: Vec<serde_json::Value> = items
                            .iter()
                            .map(|i| serde_json::json!({"id": i.id, "text": format!("BAD:{}", i.text)}))
                            .collect();
                        if let Some(last) = dup.last_mut() {
                            *last = serde_json::json!({"id": 0, "text": "BAD:dup"});
                        }
                        let payload = serde_json::json!({ "translations": dup }).to_string();
                        ScriptedResponse::completion(&payload, "stop")
                    }
                    BatchFault::OutOfRangeId => {
                        let entries: Vec<serde_json::Value> = items
                            .iter()
                            .map(|i| {
                                serde_json::json!({
                                    "id": i.id + 1,
                                    "text": format!("BAD:{}", i.text)
                                })
                            })
                            .collect();
                        let payload = serde_json::json!({ "translations": entries }).to_string();
                        ScriptedResponse::completion(&payload, "stop")
                    }
                    BatchFault::EmptyTranslation => {
                        let entries: Vec<serde_json::Value> = items
                            .iter()
                            .enumerate()
                            .map(|(idx, i)| {
                                let text = if idx == 1 {
                                    "  \n\t ".to_string()
                                } else {
                                    format!("BAD:{}", i.text)
                                };
                                serde_json::json!({ "id": i.id, "text": text })
                            })
                            .collect();
                        let payload = serde_json::json!({ "translations": entries }).to_string();
                        ScriptedResponse::completion(&payload, "stop")
                    }
                    BatchFault::TruncatedLength => {
                        ScriptedResponse::completion("{\"translations\":[{\"id\":0", "length")
                    }
                }
            }
        })
        .await;

        let dir = tempfile::tempdir().unwrap();
        let cache_cfg = CacheConfig {
            memory_enabled: true,
            memory_max_mb: 16,
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: Some(dir.path().to_path_buf()),
        };
        let cache = TranslationCache::new(&cache_cfg).unwrap();
        let mut cfg = AppConfig {
            cache: cache_cfg.clone(),
            ..AppConfig::default()
        };
        cfg.translator.api_base = format!("http://{addr}/v1");
        cfg.translator.model = "fault-model".to_string();
        cfg.translator.retry_count = 2;
        cfg.translator.retry_delay_ms = 5;

        let registry = FontRegistry::from_config(&cfg).unwrap();
        let pdf_translator = PdfTranslator::with_client_cache_and_registry(
            virtual_clock_client(),
            cfg.clone(),
            cache.clone(),
            registry,
        )
        .unwrap();

        let page0 = pdf.page_index(0).unwrap();
        let out = pdf_translator.translate_page(&pdf, page0).await.unwrap();
        assert!(!out.from_cache());

        let (expected_prefix, expected_batch_calls, expected_single_calls) = match fault {
            BatchFault::FencedJson | BatchFault::ReorderedValidIds => ("OK", 1usize, 0usize),
            BatchFault::Transient429ThenValid | BatchFault::Transient503ThenFenced => {
                ("OK", 2usize, 0usize)
            }
            BatchFault::MalformedProse
            | BatchFault::MissingId
            | BatchFault::DuplicateId
            | BatchFault::OutOfRangeId
            | BatchFault::EmptyTranslation
            | BatchFault::TruncatedLength => ("FB", 1usize, block_count),
        };

        let calls = recorded.lock().unwrap().clone();
        let batch_count = calls
            .iter()
            .filter(|c| matches!(c.prompt, ParsedLlmPrompt::Batch(_)))
            .count();
        let single_count = calls
            .iter()
            .filter(|c| matches!(c.prompt, ParsedLlmPrompt::Single(_)))
            .count();
        assert_eq!(
            (batch_count, single_count),
            (expected_batch_calls, expected_single_calls),
            "DST_SEED={base_seed:#018x} case={case_idx} fault={fault:?}: unexpected call split"
        );

        let out_doc = PdfDocument::from_bytes(out.pdf_bytes).unwrap();
        let extracted: Vec<String> = pdf_translator_core::TextExtractor::new(&out_doc)
            .extract_page_blocks(PageIndex::new(0))
            .unwrap()
            .into_iter()
            .map(|b| b.text)
            .collect();
        let expected_texts: Vec<String> = source_blocks
            .iter()
            .map(|s| format!("{expected_prefix}:{s}"))
            .collect();
        assert_eq!(
            extracted, expected_texts,
            "DST_SEED={base_seed:#018x} case={case_idx} fault={fault:?}: output mismatch"
        );

        // Verify clean non-poisoned L1 cache: re-render with blue text requires 0 HTTP calls.
        let calls_before = recorded.lock().unwrap().len();
        let mut blue_cfg = cfg.clone();
        blue_cfg.text_color = TextColor::blue();
        let blue_registry = FontRegistry::from_config(&blue_cfg).unwrap();
        let blue_translator = PdfTranslator::with_client_cache_and_registry(
            virtual_clock_client(),
            blue_cfg,
            cache,
            blue_registry,
        )
        .unwrap();
        let recolored = blue_translator.translate_page(&pdf, page0).await.unwrap();
        assert!(!recolored.from_cache());
        assert_eq!(
            recorded.lock().unwrap().len(),
            calls_before,
            "DST_SEED={base_seed:#018x} case={case_idx} fault={fault:?}: L1 cache missed after translation"
        );

        server_task.abort();
    }

    // Permanent 401 on batch must fail fast with 1 attempt, 0 fallback calls, and 0 cache writes.
    let (auth_addr, auth_recorded, auth_task) = spawn_dynamic_llm_server(|_, _| {
        ScriptedResponse::json(
            401,
            "Unauthorized",
            r#"{"error":{"message":"Incorrect API key provided"}}"#,
        )
    })
    .await;
    let auth_dir = tempfile::tempdir().unwrap();
    let mut auth_cfg = AppConfig {
        cache: CacheConfig {
            memory_enabled: true,
            memory_max_mb: 16,
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: Some(auth_dir.path().to_path_buf()),
        },
        ..AppConfig::default()
    };
    auth_cfg.translator.api_base = format!("http://{auth_addr}/v1");
    auth_cfg.translator.model = "auth-model".to_string();
    auth_cfg.translator.retry_count = 3;
    auth_cfg.translator.retry_delay_ms = 5_000;
    let auth_cache = TranslationCache::new(&auth_cfg.cache).unwrap();
    let auth_registry = FontRegistry::from_config(&auth_cfg).unwrap();
    let auth_pdf_translator = PdfTranslator::with_client_cache_and_registry(
        virtual_clock_client(),
        auth_cfg,
        auth_cache,
        auth_registry,
    )
    .unwrap();
    let auth_pdf = PdfDocument::from_bytes(multi_block_tall_pdf(&[
        "Auth One",
        "Auth Two",
        "Auth Three",
    ]))
    .unwrap();
    let auth_err = auth_pdf_translator
        .translate_page(&auth_pdf, auth_pdf.page_index(0).unwrap())
        .await
        .expect_err("HTTP 401 must fail batch immediately");
    assert!(matches!(auth_err, Error::TranslationMissingApiKey));
    assert_eq!(auth_recorded.lock().unwrap().len(), 1);
    assert_eq!(DiskCache::new(auth_dir.path()).unwrap().len(), 0);
    assert_eq!(
        BlockDiskCache::new(auth_dir.path().join("blocks"))
            .unwrap()
            .len(),
        0
    );
    auth_task.abort();

    // Batch validation failure followed by single-block fallback failure must fail without
    // poisoning L1 or L2 caches.
    let (fail_addr, _, fail_task) = spawn_dynamic_llm_server(|call, _| match &call.prompt {
        ParsedLlmPrompt::Batch(_) => ScriptedResponse::completion("prose not json", "stop"),
        ParsedLlmPrompt::Single(text) => {
            if text.contains("Poison") {
                ScriptedResponse::completion("   ", "stop")
            } else {
                ScriptedResponse::completion(&format!("FB:{text}"), "stop")
            }
        }
    })
    .await;
    let fail_dir = tempfile::tempdir().unwrap();
    let mut fail_cfg = AppConfig {
        cache: CacheConfig {
            memory_enabled: true,
            memory_max_mb: 16,
            memory_ttl_seconds: 0,
            disk_enabled: true,
            disk_path: Some(fail_dir.path().to_path_buf()),
        },
        ..AppConfig::default()
    };
    fail_cfg.translator.api_base = format!("http://{fail_addr}/v1");
    fail_cfg.translator.model = "fail-fallback-model".to_string();
    fail_cfg.translator.retry_count = 0;
    let fail_cache = TranslationCache::new(&fail_cfg.cache).unwrap();
    let fail_registry = FontRegistry::from_config(&fail_cfg).unwrap();
    let fail_translator = PdfTranslator::with_client_cache_and_registry(
        virtual_clock_client(),
        fail_cfg,
        fail_cache,
        fail_registry,
    )
    .unwrap();
    let fail_pdf = PdfDocument::from_bytes(multi_block_tall_pdf(&[
        "Clean Block",
        "Poison Trigger Block",
        "Another Block",
    ]))
    .unwrap();
    let fail_err = fail_translator
        .translate_page(&fail_pdf, fail_pdf.page_index(0).unwrap())
        .await
        .expect_err("blank fallback translation must fail");
    assert!(matches!(fail_err, Error::TranslationInvalidResponse(_)));
    assert_eq!(DiskCache::new(fail_dir.path()).unwrap().len(), 0);
    assert_eq!(
        BlockDiskCache::new(fail_dir.path().join("blocks"))
            .unwrap()
            .len(),
        0
    );
    fail_task.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn otlp_batch_span_hierarchy_attributes_fallback_and_traceparent() {
    type CapturedOtlpRequest = (String, HashMap<String, String>, serde_json::Value);
    let otlp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let otlp_addr = otlp_listener.local_addr().unwrap();
    let captured_requests: Arc<Mutex<Vec<CapturedOtlpRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_requests);
    let collector_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = otlp_listener.accept().await else {
                break;
            };
            let Some((headers, body)) = read_full_http_request(&mut stream).await else {
                continue;
            };
            let header_map = parse_header_map(&headers);
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body) {
                captured_clone
                    .lock()
                    .unwrap()
                    .push((headers, header_map, json));
            }
            let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = stream.write_all(response).await;
            let _ = stream.shutdown().await;
        }
    });

    let (llm_addr, llm_calls, llm_task) = spawn_dynamic_llm_server(|call, _| match &call.prompt {
        ParsedLlmPrompt::Batch(items) => {
            if items.iter().any(|i| i.text.contains("DowngradeTrigger"))
                && call.response_format_type() == Some("json_schema")
            {
                ScriptedResponse::json(
                    400,
                    "Bad Request",
                    r#"{"error":{"message":"json_schema response_format is not supported"}}"#,
                )
            } else if items.iter().any(|i| i.text.contains("FallbackTrigger")) {
                ScriptedResponse::completion("Not JSON prose response", "stop")
            } else {
                ScriptedResponse::completion(&batch_json_response(items, "OTLP"), "stop")
            }
        }
        ParsedLlmPrompt::Single(text) => {
            ScriptedResponse::completion(&format!("OTLP_FB:{text}"), "stop")
        }
    })
    .await;

    let endpoint =
        OtlpEndpoint::parse_traces_endpoint(&format!("http://{otlp_addr}/v1/traces")).unwrap();
    let otlp_cfg = OtlpConfig::new(endpoint, "pdf-translator-batch-dst")
        .with_flush_interval(Duration::from_secs(60));
    let (otlp_layer, otlp_guard) = init_otlp_layer(otlp_cfg).unwrap();

    let _multi_dispatch_guards = (
        tracing::Dispatch::new(tracing_subscriber::registry()),
        tracing::Dispatch::new(tracing_subscriber::registry()),
    );
    let subscriber = tracing_subscriber::registry().with(otlp_layer);
    let _default_guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();

    let mut app_cfg = AppConfig::default();
    app_cfg.translator.api_base = format!("http://{llm_addr}/v1");
    app_cfg.translator.model = "otlp-batch-model".to_string();
    app_cfg.translator.retry_count = 0;
    app_cfg.cache.memory_enabled = true;
    app_cfg.cache.disk_enabled = false;
    let pdf_translator = PdfTranslator::new(app_cfg).unwrap();

    // Trace 1: 4 blocks (1 duplicate -> 3 unique misses -> 1 batch HTTP call, no fallback).
    let ok_pdf = PdfDocument::from_bytes(multi_block_tall_pdf(&[
        "Batch Header",
        "Batch Body One",
        "Batch Body Two",
        "Batch Header",
    ]))
    .unwrap();
    let ok_root = tracing::info_span!("batch_ok_root");
    pdf_translator
        .translate_page(&ok_pdf, ok_pdf.page_index(0).unwrap())
        .instrument(ok_root)
        .await
        .unwrap();

    // Trace 2: 3 unique blocks where batch returns prose -> automatic fallback to 3 single calls.
    let fb_pdf = PdfDocument::from_bytes(multi_block_tall_pdf(&[
        "FallbackTrigger One",
        "FallbackTrigger Two",
        "FallbackTrigger Three",
    ]))
    .unwrap();
    let fb_root = tracing::info_span!("batch_fallback_root");
    pdf_translator
        .translate_page(&fb_pdf, fb_pdf.page_index(0).unwrap())
        .instrument(fb_root)
        .await
        .unwrap();

    // Trace 3: 2 unique blocks where json_schema returns 400 -> atomic downgrade to json_object.
    let dg_pdf = PdfDocument::from_bytes(multi_block_tall_pdf(&[
        "DowngradeTrigger One",
        "DowngradeTrigger Two",
    ]))
    .unwrap();
    let dg_root = tracing::info_span!("batch_downgrade_root");
    pdf_translator
        .translate_page(&dg_pdf, dg_pdf.page_index(0).unwrap())
        .instrument(dg_root)
        .await
        .unwrap();

    otlp_guard.shutdown().await;
    collector_task.abort();
    llm_task.abort();

    let requests = captured_requests.lock().unwrap().clone();
    let mut spans_by_name: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    for (_, _, payload) in &requests {
        for rs in payload["resourceSpans"].as_array().unwrap() {
            for ss in rs["scopeSpans"].as_array().unwrap() {
                for span in ss["spans"].as_array().unwrap() {
                    let name = span["name"].as_str().unwrap().to_string();
                    spans_by_name.entry(name).or_default().push(span.clone());
                }
            }
        }
    }

    let span_attr = |span: &serde_json::Value, key: &str| -> Option<serde_json::Value> {
        span["attributes"]
            .as_array()?
            .iter()
            .find(|attr| attr["key"].as_str() == Some(key))
            .map(|attr| attr["value"].clone())
    };

    // Verify Trace 1 parent-child chain: batch_ok_root -> translate_page -> translate_blocks ->
    // llm_translate_batch -> llm_http_attempt + outbound traceparent.
    let ok_root_span = &spans_by_name["batch_ok_root"][0];
    let ok_trace_id = ok_root_span["traceId"].as_str().unwrap();

    let ok_page = spans_by_name["translate_page"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(ok_trace_id))
        .expect("ok translate_page span");
    let ok_blocks = spans_by_name["translate_blocks"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(ok_trace_id))
        .expect("ok translate_blocks span");
    assert_eq!(ok_blocks["parentSpanId"], ok_page["spanId"]);
    assert_eq!(span_attr(ok_blocks, "cache_hits").unwrap()["intValue"], "0");
    assert_eq!(
        span_attr(ok_blocks, "cache_misses").unwrap()["intValue"],
        "4"
    );
    assert_eq!(
        span_attr(ok_blocks, "unique_misses").unwrap()["intValue"],
        "3"
    );
    assert_eq!(span_attr(ok_blocks, "chunks").unwrap()["intValue"], "1");

    let ok_batch = spans_by_name["llm_translate_batch"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(ok_trace_id))
        .expect("ok llm_translate_batch span");
    assert_eq!(ok_batch["parentSpanId"], ok_blocks["spanId"]);
    assert_eq!(span_attr(ok_batch, "batch_size").unwrap()["intValue"], "3");
    assert_eq!(
        span_attr(ok_batch, "response_format").unwrap()["stringValue"],
        "json_schema"
    );
    assert_eq!(
        span_attr(ok_batch, "fallback_to_single").unwrap()["boolValue"],
        false
    );
    assert_eq!(ok_batch["status"]["code"].as_u64(), Some(0));

    let ok_attempt = spans_by_name["llm_http_attempt"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(ok_trace_id))
        .expect("ok llm_http_attempt span");
    assert_eq!(ok_attempt["parentSpanId"], ok_batch["spanId"]);
    assert_eq!(ok_attempt["kind"].as_u64(), Some(3));

    let calls = llm_calls.lock().unwrap().clone();
    assert_eq!(
        calls.len(),
        7,
        "1 ok batch + 1 failed batch + 3 fallback singles + 2 downgrade attempts"
    );
    let ok_tp = calls[0]
        .header("traceparent")
        .expect("batch request missing traceparent");
    let expected_ok_tp = format!(
        "00-{ok_trace_id}-{}-01",
        ok_attempt["spanId"].as_str().unwrap()
    );
    assert_eq!(ok_tp, expected_ok_tp);
    let (parsed_tid, parsed_sid) = parse_traceparent(ok_tp).expect("valid traceparent");
    assert_eq!(format!("{:032x}", parsed_tid.get()), ok_trace_id);
    assert_eq!(
        format!("{:016x}", parsed_sid.get()),
        ok_attempt["spanId"].as_str().unwrap()
    );

    // Verify Trace 2 fallback span attributes, WARN event, and nested fallback llm_translate spans.
    let fb_root_span = &spans_by_name["batch_fallback_root"][0];
    let fb_trace_id = fb_root_span["traceId"].as_str().unwrap();

    let fb_blocks = spans_by_name["translate_blocks"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(fb_trace_id))
        .expect("fallback translate_blocks span");
    let fb_batch = spans_by_name["llm_translate_batch"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(fb_trace_id))
        .expect("fallback llm_translate_batch span");
    assert_eq!(fb_batch["parentSpanId"], fb_blocks["spanId"]);
    assert_eq!(
        span_attr(fb_batch, "response_format").unwrap()["stringValue"],
        "json_schema"
    );
    assert_eq!(
        span_attr(fb_batch, "fallback_to_single").unwrap()["boolValue"],
        true
    );
    assert_eq!(
        span_attr(fb_batch, "fallback_reason").unwrap()["stringValue"],
        "malformed_json"
    );
    assert_eq!(fb_batch["status"]["code"].as_u64(), Some(0));
    assert!(
        fb_batch["events"]
            .as_array()
            .is_some_and(|events| !events.is_empty()),
        "fallback llm_translate_batch should record WARN event"
    );

    let fb_singles: Vec<&serde_json::Value> = spans_by_name["llm_translate"]
        .iter()
        .filter(|s| s["traceId"].as_str() == Some(fb_trace_id))
        .collect();
    assert_eq!(fb_singles.len(), 3);
    for single in fb_singles {
        assert_eq!(single["parentSpanId"], fb_batch["spanId"]);
    }

    let fb_attempt_ids: HashSet<&str> = spans_by_name["llm_http_attempt"]
        .iter()
        .filter(|s| s["traceId"].as_str() == Some(fb_trace_id))
        .filter_map(|s| s["spanId"].as_str())
        .collect();
    assert_eq!(fb_attempt_ids.len(), 4);
    for call in &calls[1..5] {
        let tp = call
            .header("traceparent")
            .expect("fallback LLM call missing traceparent");
        let (tid, sid) = parse_traceparent(tp).expect("valid traceparent");
        assert_eq!(format!("{:032x}", tid.get()), fb_trace_id);
        let sid_hex = format!("{:016x}", sid.get());
        assert!(fb_attempt_ids.contains(sid_hex.as_str()));
    }

    // Verify Trace 3 records downgraded response_format="json_object", attempts=2, and WARN event.
    let dg_root_span = &spans_by_name["batch_downgrade_root"][0];
    let dg_trace_id = dg_root_span["traceId"].as_str().unwrap();
    let dg_batch = spans_by_name["llm_translate_batch"]
        .iter()
        .find(|s| s["traceId"].as_str() == Some(dg_trace_id))
        .expect("downgrade llm_translate_batch span");
    assert_eq!(
        span_attr(dg_batch, "response_format").unwrap()["stringValue"],
        "json_object"
    );
    assert_eq!(span_attr(dg_batch, "attempts").unwrap()["intValue"], "2");
    assert_eq!(
        span_attr(dg_batch, "http_status").unwrap()["intValue"],
        "200"
    );
    assert_eq!(dg_batch["status"]["code"].as_u64(), Some(0));
    assert!(
        dg_batch["events"]
            .as_array()
            .is_some_and(|events| !events.is_empty()),
        "downgraded llm_translate_batch should record WARN event"
    );
}

#[tokio::test]
async fn dst_batch_response_format_schema_downgrade_sticky_and_fast_fail() {
    let base_seed = dst_seed(DEFAULT_CACHE_DST_SEED);
    let trials = dst_trials(4);
    let mut rng = SplitMix64::new(base_seed ^ 0x5050_0005);

    // 1. Default batch request sends strict json_schema and tightened system/user prompt;
    // single-block request omits response_format.
    {
        let (addr, recorded, server_task) =
            spawn_dynamic_llm_server(|call, _| match &call.prompt {
                ParsedLlmPrompt::Batch(items) => {
                    ScriptedResponse::completion(&batch_json_response(items, "EN"), "stop")
                }
                ParsedLlmPrompt::Single(text) => {
                    ScriptedResponse::completion(&format!("EN:{text}"), "stop")
                }
            })
            .await;

        let translator = OpenAiTranslator::with_client(
            virtual_clock_client(),
            ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
            None,
            "qwen3-1.7b".to_string(),
            0,
            10,
        );

        let items = [
            BatchTranslationItem::new(0, "La cigale ayant chanté\nTout l'été", Some(2)),
            BatchTranslationItem::new(1, "Se trouva fort dépourvue", None),
        ];
        let out = translator
            .translate_batch(&items, &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(
            out,
            vec![
                "EN:La cigale ayant chanté\nEN:Tout l'été",
                "EN:Se trouva fort dépourvue"
            ]
        );

        let single_out = translator
            .translate("Bonjour", &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(single_out, "EN:Bonjour");

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);

        let expected_rf = serde_json::json!({
            "type": "json_schema",
            "json_schema": {
                "name": "pdf_translation_batch",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": {
                        "translations": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "integer" },
                                    "text": { "type": "string" }
                                },
                                "required": ["id", "text"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["translations"],
                    "additionalProperties": false
                }
            }
        });
        assert_eq!(calls[0].response_format(), Some(&expected_rf));
        assert_eq!(calls[0].response_format_type(), Some("json_schema"));

        let msgs = calls[0].body_json["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"].as_str(), Some("system"));
        assert_eq!(msgs[1]["role"].as_str(), Some("user"));
        let sys_text = msgs[0]["content"].as_str().unwrap();
        let usr_text = msgs[1]["content"].as_str().unwrap();
        assert!(sys_text.contains("French") && sys_text.contains("English"));
        assert!(sys_text.contains("untranslated"));
        assert!(sys_text.contains("lines"));
        assert!(usr_text.contains("French") && usr_text.contains("English"));
        assert!(usr_text.contains("untranslated"));

        assert!(
            calls[1].response_format().is_none(),
            "single-block translate must omit response_format"
        );
        server_task.abort();
    }

    // 2. Lock-free downgrade JsonSchema -> JsonObject sticks across subsequent batch calls
    // with zero redundant 400s, even when retry_count == 0.
    {
        let (addr, recorded, server_task) =
            spawn_dynamic_llm_server(|call, _| match &call.prompt {
                ParsedLlmPrompt::Batch(items) => {
                    if call.response_format_type() == Some("json_schema") {
                        ScriptedResponse::json(
                            400,
                            "Bad Request",
                            r#"{"error":{"message":"Unsupported response_format: json_schema"}}"#,
                        )
                    } else {
                        ScriptedResponse::completion(&batch_json_response(items, "JO"), "stop")
                    }
                }
                ParsedLlmPrompt::Single(text) => {
                    ScriptedResponse::completion(&format!("SINGLE:{text}"), "stop")
                }
            })
            .await;

        let translator = OpenAiTranslator::with_client(
            virtual_clock_client(),
            ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
            None,
            "json-object-only-model".to_string(),
            0,
            10,
        );

        let page1 = [
            BatchTranslationItem::new(0, "Page 1 Block A", None),
            BatchTranslationItem::new(1, "Page 1 Block B", None),
        ];
        let out1 = translator
            .translate_batch(&page1, &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(out1, vec!["JO:Page 1 Block A", "JO:Page 1 Block B"]);

        let page2 = [
            BatchTranslationItem::new(0, "Page 2 Block A", None),
            BatchTranslationItem::new(1, "Page 2 Block B", None),
        ];
        let out2 = translator
            .translate_batch(&page2, &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(out2, vec!["JO:Page 2 Block A", "JO:Page 2 Block B"]);

        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 3, "page 1: 400+200; page 2: direct 200");
        assert_eq!(calls[0].response_format_type(), Some("json_schema"));
        assert_eq!(
            calls[1].response_format(),
            Some(&serde_json::json!({ "type": "json_object" }))
        );
        assert_eq!(
            calls[2].response_format(),
            Some(&serde_json::json!({ "type": "json_object" }))
        );
        server_task.abort();
    }

    // 3. Full lock-free downgrade JsonSchema -> JsonObject -> PlainPrompt sticks across
    // subsequent sequential and concurrent batch calls, and PlainPrompt never retries 400s.
    {
        let reject_plain = Arc::new(AtomicBool::new(false));
        let reject_plain_cb = Arc::clone(&reject_plain);
        let (addr, recorded, server_task) =
            spawn_dynamic_llm_server(move |call, _| match &call.prompt {
                ParsedLlmPrompt::Batch(items) => match call.response_format_type() {
                    Some("json_schema") => ScriptedResponse::json(
                        422,
                        "Unprocessable Entity",
                        r#"{"detail":[{"type":"extra_forbidden","msg":"Unknown field response_format"}]}"#,
                    ),
                    Some("json_object") => ScriptedResponse::json(
                        400,
                        "Bad Request",
                        r#"{"error":{"message":"GRAMMAR mode Not Supported"}}"#,
                    ),
                    None => {
                        if reject_plain_cb.load(Ordering::SeqCst) {
                            ScriptedResponse::json(
                                400,
                                "Bad Request",
                                r#"{"error":{"message":"response_format not supported"}}"#,
                            )
                        } else {
                            ScriptedResponse::completion(&batch_json_response(items, "PL"), "stop")
                        }
                    }
                    Some(other) => panic!("unexpected response_format type: {other}"),
                },
                ParsedLlmPrompt::Single(text) => {
                    ScriptedResponse::completion(&format!("SINGLE:{text}"), "stop")
                }
            })
            .await;

        let translator = Arc::new(OpenAiTranslator::with_client(
            virtual_clock_client(),
            ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
            None,
            "plain-only-model".to_string(),
            0,
            10,
        ));

        let page1 = [
            BatchTranslationItem::new(0, "Plain P1 A", None),
            BatchTranslationItem::new(1, "Plain P1 B", None),
        ];
        let out1 = translator
            .translate_batch(&page1, &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(out1, vec!["PL:Plain P1 A", "PL:Plain P1 B"]);

        let page2 = [
            BatchTranslationItem::new(0, "Plain P2 A", None),
            BatchTranslationItem::new(1, "Plain P2 B", None),
        ];
        let page3 = [
            BatchTranslationItem::new(0, "Plain P3 A", None),
            BatchTranslationItem::new(1, "Plain P3 B", None),
        ];
        let fr = Lang::new("fr");
        let en = Lang::new("en");
        let (res2, res3) = tokio::join!(
            translator.translate_batch(&page2, &fr, &en),
            translator.translate_batch(&page3, &fr, &en),
        );
        assert_eq!(res2.unwrap(), vec!["PL:Plain P2 A", "PL:Plain P2 B"]);
        assert_eq!(res3.unwrap(), vec!["PL:Plain P3 A", "PL:Plain P3 B"]);

        {
            let calls = recorded.lock().unwrap().clone();
            assert_eq!(
                calls.len(),
                5,
                "page 1: 422+400+200; pages 2 and 3: 1 plain request each"
            );
            assert_eq!(calls[0].response_format_type(), Some("json_schema"));
            assert_eq!(calls[1].response_format_type(), Some("json_object"));
            assert!(calls[2].response_format().is_none());
            assert!(calls[3].response_format().is_none());
            assert!(calls[4].response_format().is_none());
        }

        // Once in PlainPrompt, even a 400 mentioning response_format must fast-fail in 1 attempt.
        reject_plain.store(true, Ordering::SeqCst);
        let calls_before = recorded.lock().unwrap().len();
        let plain_err = translator
            .translate_batch(&page1, &Lang::new("fr"), &Lang::new("en"))
            .await
            .expect_err("PlainPrompt 400 must fail fast");
        assert!(matches!(plain_err, Error::TranslationRequest(_)));
        assert_eq!(recorded.lock().unwrap().len(), calls_before + 1);
        server_task.abort();
    }

    // 4. Concurrent batches racing on downgrade monotonically converge to PlainPrompt without reverting.
    {
        let (addr, recorded, server_task) =
            spawn_dynamic_llm_server(|call, _| match &call.prompt {
                ParsedLlmPrompt::Batch(items) => match call.response_format_type() {
                    Some("json_schema") => ScriptedResponse::json(
                        400,
                        "Bad Request",
                        r#"{"error":{"message":"schema rejected"}}"#,
                    ),
                    Some("json_object") => ScriptedResponse::json(
                        422,
                        "Unprocessable Entity",
                        r#"{"error":{"message":"json_object unsupported"}}"#,
                    ),
                    None => {
                        ScriptedResponse::completion(&batch_json_response(items, "CONC"), "stop")
                    }
                    Some(other) => panic!("unexpected response_format type: {other}"),
                },
                ParsedLlmPrompt::Single(text) => {
                    ScriptedResponse::completion(&format!("SINGLE:{text}"), "stop")
                }
            })
            .await;

        let translator = Arc::new(OpenAiTranslator::with_client(
            virtual_clock_client(),
            ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
            None,
            "concurrent-downgrade-model".to_string(),
            0,
            10,
        ));
        let b1 = [
            BatchTranslationItem::new(0, "Race 1A", None),
            BatchTranslationItem::new(1, "Race 1B", None),
        ];
        let b2 = [
            BatchTranslationItem::new(0, "Race 2A", None),
            BatchTranslationItem::new(1, "Race 2B", None),
        ];
        let fr = Lang::new("fr");
        let en = Lang::new("en");
        let (r1, r2) = tokio::join!(
            translator.translate_batch(&b1, &fr, &en),
            translator.translate_batch(&b2, &fr, &en),
        );
        assert_eq!(r1.unwrap(), vec!["CONC:Race 1A", "CONC:Race 1B"]);
        assert_eq!(r2.unwrap(), vec!["CONC:Race 2A", "CONC:Race 2B"]);

        let calls_before = recorded.lock().unwrap().len();
        let b3 = [
            BatchTranslationItem::new(0, "After Race A", None),
            BatchTranslationItem::new(1, "After Race B", None),
        ];
        let r3 = translator
            .translate_batch(&b3, &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(r3, vec!["CONC:After Race A", "CONC:After Race B"]);
        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), calls_before + 1);
        assert!(calls[calls_before].response_format().is_none());
        server_task.abort();
    }

    // 5. Unrelated HTTP 400 (invalid model) fast-fails on attempt 1 without downgrading or retrying.
    {
        let (addr, recorded, server_task) =
            spawn_dynamic_llm_server(|call, idx| match &call.prompt {
                ParsedLlmPrompt::Batch(items) => {
                    if idx == 0 {
                        ScriptedResponse::json(
                            400,
                            "Bad Request",
                            r#"{"error":{"message":"invalid model: nonexistent-qwen"}}"#,
                        )
                    } else {
                        ScriptedResponse::completion(&batch_json_response(items, "OK"), "stop")
                    }
                }
                ParsedLlmPrompt::Single(text) => {
                    ScriptedResponse::completion(&format!("SINGLE:{text}"), "stop")
                }
            })
            .await;

        let translator = OpenAiTranslator::with_client(
            virtual_clock_client(),
            ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
            None,
            "nonexistent-qwen".to_string(),
            3,
            5_000,
        );
        let items = [
            BatchTranslationItem::new(0, "Fast Fail A", None),
            BatchTranslationItem::new(1, "Fast Fail B", None),
        ];
        let err = translator
            .translate_batch(&items, &Lang::new("fr"), &Lang::new("en"))
            .await
            .expect_err("invalid model HTTP 400 must fail fast");
        assert!(
            matches!(err, Error::TranslationRequest(ref msg) if msg.contains("invalid model")),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            recorded.lock().unwrap().len(),
            1,
            "unrelated HTTP 400 must make exactly 1 attempt"
        );

        // Next call must still use JsonSchema (proving unrelated 400 did not downgrade).
        let recovered = translator
            .translate_batch(&items, &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(recovered, vec!["OK:Fast Fail A", "OK:Fast Fail B"]);
        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].response_format_type(), Some("json_schema"));
        assert_eq!(calls[1].response_format_type(), Some("json_schema"));
        server_task.abort();
    }

    // 6. Seeded verification of all case-insensitive response_format rejection patterns on 400/422.
    let patterns = [
        "Response_Format rejected",
        "JSON_SCHEMA invalid",
        "json_object disallowed",
        "Strict SCHEMA error",
        "GRAMMAR build failed",
        "Unknown Field provided",
        "EXTRA_FORBIDDEN on body",
        "Feature UNSUPPORTED here",
        "Structured output Not Supported",
    ];
    for trial in 0..trials.max(patterns.len()) {
        let msg = if trial < patterns.len() {
            patterns[trial]
        } else {
            patterns[rng.range_usize(0, patterns.len())]
        };
        let status = if rng.gen_bool() { 400 } else { 422 };
        let reason = if status == 400 {
            "Bad Request"
        } else {
            "Unprocessable Entity"
        };
        let (addr, recorded, server_task) =
            spawn_dynamic_llm_server(move |call, _| match &call.prompt {
                ParsedLlmPrompt::Batch(items) => {
                    if call.response_format_type() == Some("json_schema") {
                        ScriptedResponse::json(status, reason, format!(r#"{{"error":"{msg}"}}"#))
                    } else {
                        ScriptedResponse::completion(&batch_json_response(items, "PAT"), "stop")
                    }
                }
                ParsedLlmPrompt::Single(text) => {
                    ScriptedResponse::completion(&format!("SINGLE:{text}"), "stop")
                }
            })
            .await;

        let translator = OpenAiTranslator::with_client(
            virtual_clock_client(),
            ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap(),
            None,
            "pattern-model".to_string(),
            0,
            10,
        );
        let items = [
            BatchTranslationItem::new(0, "Pattern A", None),
            BatchTranslationItem::new(1, "Pattern B", None),
        ];
        let out = translator
            .translate_batch(&items, &Lang::new("fr"), &Lang::new("en"))
            .await
            .unwrap();
        assert_eq!(
            out,
            vec!["PAT:Pattern A", "PAT:Pattern B"],
            "DST_SEED={base_seed:#018x} trial={trial} status={status} msg={msg:?}"
        );
        let calls = recorded.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].response_format_type(), Some("json_schema"));
        assert_eq!(calls[1].response_format_type(), Some("json_object"));
        server_task.abort();
    }
}

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Write as _;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use flate2::{Compression, write::ZlibEncoder};
use hayro_syntax::{
    Pdf as HayroPdf,
    object::{
        MaybeRef, Name as HayroName, Number as HayroNumber, Object as HayroObject, ObjectIdentifier,
    },
};
use pdf_translator_core::cache::{BoundedCacheActor, BoundedCacheConfig};
use pdf_translator_core::pdf::combine_pdfs;
use pdf_translator_core::pdf::writer::{
    MAX_DECOMPRESSED_STREAM_BYTES, PdfDict, PdfDoc, PdfStream, PdfVal, flate_compress,
    flate_decompress_bounded,
};
use pdf_translator_core::{
    Error, LineStructure, OverlayOptions, PageGeometry, PageIndex, PageRenderer, PageRotation,
    PdfDocument, PdfOverlay, TextAlignment, TextColor, TextExtractor, TranslationOverlay,
    ValidRect,
};

const DEFAULT_FORMAL_DST_SEED: u64 = 0xF02A_1100_2026_0001;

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

    const fn gen_bool(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheOp {
    Insert { key: u8, weight: u64 },
    Get { key: u8 },
    Remove { key: u8 },
    Clear,
    AdvanceTime { ticks: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RefEntry {
    value: u32,
    weight: u64,
    inserted_tick: u64,
}

#[derive(Debug, Clone)]
struct TextbookLruModel {
    max_entries: usize,
    max_bytes: u64,
    max_entry_bytes: u64,
    ttl_ticks: Option<u64>,
    now_tick: u64,
    map: BTreeMap<u8, RefEntry>,
    mru_to_lru: Vec<u8>,
}

type CanonicalCacheState = Vec<(u8, u64, u64)>;

impl TextbookLruModel {
    const fn new(max_entries: usize, max_bytes: u64, ttl_ticks: Option<u64>) -> Self {
        let eff_max_bytes = if max_bytes == 0 { 1 } else { max_bytes };
        let eff_max_entries = if max_entries == 0 { 1 } else { max_entries };
        Self {
            max_entries: eff_max_entries,
            max_bytes: eff_max_bytes,
            max_entry_bytes: eff_max_bytes,
            ttl_ticks: match ttl_ticks {
                Some(0) | None => None,
                Some(t) => Some(t),
            },
            now_tick: 0,
            map: BTreeMap::new(),
            mru_to_lru: Vec::new(),
        }
    }

    fn total_bytes_u128(&self) -> u128 {
        self.map.values().map(|e| u128::from(e.weight)).sum()
    }

    fn stats(&self) -> (usize, u64) {
        let bytes = u64::try_from(self.total_bytes_u128()).unwrap_or(u64::MAX);
        (self.map.len(), bytes)
    }

    fn is_expired(&self, entry: &RefEntry) -> bool {
        self.ttl_ticks
            .is_some_and(|ttl| self.now_tick.saturating_sub(entry.inserted_tick) >= ttl)
    }

    fn sweep_expired_tail(&mut self) {
        if self.ttl_ticks.is_none() {
            return;
        }
        for _ in 0..64 {
            let Some(&tail_key) = self.mru_to_lru.last() else {
                break;
            };
            let expired = self
                .map
                .get(&tail_key)
                .is_some_and(|entry| self.is_expired(entry));
            if !expired {
                break;
            }
            self.mru_to_lru.pop();
            self.map.remove(&tail_key);
        }
    }

    fn get(&mut self, key: u8) -> Option<u32> {
        let expired = self.map.get(&key).map(|entry| self.is_expired(entry))?;
        if expired {
            self.map.remove(&key);
            self.mru_to_lru.retain(|&k| k != key);
            return None;
        }
        self.mru_to_lru.retain(|&k| k != key);
        self.mru_to_lru.insert(0, key);
        self.map.get(&key).map(|entry| entry.value)
    }

    fn insert(&mut self, key: u8, value: u32, weight: u64) {
        if weight > self.max_entry_bytes || weight > self.max_bytes {
            return;
        }
        if let Some(entry) = self.map.get_mut(&key) {
            entry.value = value;
            entry.weight = weight;
            entry.inserted_tick = self.now_tick;
            self.mru_to_lru.retain(|&k| k != key);
        } else {
            self.sweep_expired_tail();
            self.map.insert(
                key,
                RefEntry {
                    value,
                    weight,
                    inserted_tick: self.now_tick,
                },
            );
        }
        self.mru_to_lru.insert(0, key);
        self.sweep_expired_tail();
        while self.total_bytes_u128() > u128::from(self.max_bytes)
            || self.map.len() > self.max_entries
        {
            let Some(evicted) = self.mru_to_lru.pop() else {
                break;
            };
            self.map.remove(&evicted);
        }
        assert_eq!(self.map.len(), self.mru_to_lru.len());
    }

    fn remove(&mut self, key: u8) -> bool {
        if self.map.remove(&key).is_some() {
            self.mru_to_lru.retain(|&k| k != key);
            true
        } else {
            false
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.mru_to_lru.clear();
    }

    const fn advance_time(&mut self, ticks: u64) {
        self.now_tick = self.now_tick.saturating_add(ticks);
    }

    fn canonical(&self) -> CanonicalCacheState {
        self.mru_to_lru
            .iter()
            .map(|&k| {
                let entry = &self.map[&k];
                let age = self.ttl_ticks.map_or(0, |ttl| {
                    self.now_tick.saturating_sub(entry.inserted_tick).min(ttl)
                });
                (k, entry.weight, age)
            })
            .collect()
    }
}

async fn apply_op_pair(
    actor: &BoundedCacheActor<u8, u32>,
    model: &mut TextbookLruModel,
    op: CacheOp,
    val_seq: &mut u32,
    ctx: &str,
) {
    match op {
        CacheOp::Insert { key, weight } => {
            *val_seq = val_seq.wrapping_add(1);
            let val = *val_seq;
            actor.insert(key, val, weight).await;
            model.insert(key, val, weight);
        }
        CacheOp::Get { key } => {
            let actual = actor.get(&key).await;
            let expected = model.get(key);
            assert_eq!(actual, expected, "{ctx}: get({key}) diverged");
        }
        CacheOp::Remove { key } => {
            let actual = actor.remove(&key).await;
            let expected = model.remove(key);
            assert_eq!(actual, expected, "{ctx}: remove({key}) diverged");
        }
        CacheOp::Clear => {
            actor.clear_async().await;
            model.clear();
        }
        CacheOp::AdvanceTime { ticks } => {
            tokio::time::advance(Duration::from_secs(ticks)).await;
            model.advance_time(ticks);
        }
    }
    let actual_stats = actor.stats().await;
    let expected_stats = model.stats();
    assert_eq!(
        actual_stats, expected_stats,
        "{ctx}: stats diverged after {op:?}"
    );
    assert!(
        actual_stats.0 <= model.max_entries && actual_stats.1 <= model.max_bytes,
        "{ctx}: budget invariant violated: stats={actual_stats:?}, max_entries={}, max_bytes={}",
        model.max_entries,
        model.max_bytes
    );
}

async fn verify_exact_lru_order(
    actor: &BoundedCacheActor<u8, u32>,
    model: &mut TextbookLruModel,
    ctx: &str,
) {
    // Inserting zero-weight sentinel keys forces eviction strictly by max_entries,
    // exposing the exact tail-to-head LRU order without violating tight byte budgets.
    let mut next_sentinel: u8 = 100;
    let initial_keys: Vec<u8> = model.mru_to_lru.clone();
    let max_probes = model.max_entries + initial_keys.len() + 2;

    for probe_idx in 0..max_probes {
        if !model.mru_to_lru.iter().any(|&k| k < 100) {
            break;
        }
        let before_keys: Vec<u8> = model.mru_to_lru.clone();
        let sentinel = next_sentinel;
        next_sentinel = next_sentinel.wrapping_add(1);
        actor
            .insert(sentinel, 0xFFFF_0000 + u32::from(sentinel), 0)
            .await;
        model.insert(sentinel, 0xFFFF_0000 + u32::from(sentinel), 0);

        assert_eq!(
            actor.stats().await,
            model.stats(),
            "{ctx}: LRU order probe {probe_idx} stats mismatch"
        );
        for &old_key in &before_keys {
            if !model.map.contains_key(&old_key) {
                assert!(
                    !actor.remove(&old_key).await,
                    "{ctx}: key {old_key} was evicted in model at probe {probe_idx} but remained in actor"
                );
            }
        }
    }
    // Every original key must now be evicted; confirm none remain in the actor.
    for key in initial_keys {
        assert!(
            !actor.remove(&key).await,
            "{ctx}: original key {key} unexpectedly survived full LRU flush"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn formal_bfs_bounded_cache_actor_exhaustive_small_world() {
    let mut total_configs = 0_usize;
    let mut total_unique_states = 0_usize;
    let mut total_transitions_verified = 0_usize;

    // Also verify raw unnormalized zero-field struct literal matches clamped defaults.
    {
        let raw_zero = BoundedCacheConfig {
            max_bytes: 0,
            max_entry_bytes: 0,
            max_entries: 0,
            ttl: Some(Duration::ZERO),
            channel_capacity: 0,
        };
        let actor: BoundedCacheActor<u8, u32> = BoundedCacheActor::new(raw_zero);
        let mut model = TextbookLruModel::new(0, 0, Some(0));
        let mut val_seq = 0_u32;
        for op in [
            CacheOp::Insert { key: 0, weight: 2 },
            CacheOp::Insert { key: 0, weight: 1 },
            CacheOp::Get { key: 0 },
            CacheOp::Insert { key: 1, weight: 0 },
            CacheOp::Get { key: 0 },
            CacheOp::Get { key: 1 },
            CacheOp::Remove { key: 1 },
            CacheOp::Clear,
        ] {
            apply_op_pair(&actor, &mut model, op, &mut val_seq, "raw_zero_config").await;
        }
    }

    for &max_entries in &[1_usize, 2, 3] {
        for &max_bytes in &[0_u64, 2, 4, u64::MAX] {
            for &ttl_ticks in &[None, Some(2_u64)] {
                total_configs += 1;
                let config = BoundedCacheConfig::new(max_bytes)
                    .with_max_entries(max_entries)
                    .with_ttl(ttl_ticks.map(Duration::from_secs))
                    .with_channel_capacity(64);

                let mut weights = vec![0_u64, 1, 2, 5];
                if max_bytes == u64::MAX {
                    weights.push((u64::MAX / 2) + 1);
                }

                let mut ops = Vec::new();
                for key in 0..3_u8 {
                    for &weight in &weights {
                        ops.push(CacheOp::Insert { key, weight });
                    }
                    ops.push(CacheOp::Get { key });
                    ops.push(CacheOp::Remove { key });
                }
                ops.push(CacheOp::Clear);
                if ttl_ticks.is_some() {
                    ops.push(CacheOp::AdvanceTime { ticks: 1 });
                }

                // Exhaustive BFS over reachable canonical states up to bounded depth.
                let max_depth = match (ttl_ticks.is_some(), max_entries, max_bytes) {
                    (false, _, _) | (true, 1, _) => 4_usize,
                    (true, 2, _) => 3_usize,
                    (true, _, _) => 2_usize,
                };
                let max_states_per_cfg = 260_usize;

                let root_model = TextbookLruModel::new(max_entries, max_bytes, ttl_ticks);
                let mut visited: HashSet<CanonicalCacheState> = HashSet::new();
                let mut states_with_traces: Vec<(Vec<CacheOp>, TextbookLruModel)> = Vec::new();
                let mut queue: VecDeque<(Vec<CacheOp>, TextbookLruModel)> = VecDeque::new();

                visited.insert(root_model.canonical());
                states_with_traces.push((Vec::new(), root_model.clone()));
                queue.push_back((Vec::new(), root_model));

                while let Some((trace, state_model)) = queue.pop_front() {
                    if trace.len() >= max_depth {
                        continue;
                    }
                    for &op in &ops {
                        let mut next_model = state_model.clone();
                        let synthetic_val = (trace.len() as u32 + 1) * 100;
                        match op {
                            CacheOp::Insert { key, weight } => {
                                next_model.insert(key, synthetic_val, weight);
                            }
                            CacheOp::Get { key } => {
                                let _ = next_model.get(key);
                            }
                            CacheOp::Remove { key } => {
                                let _ = next_model.remove(key);
                            }
                            CacheOp::Clear => next_model.clear(),
                            CacheOp::AdvanceTime { ticks } => next_model.advance_time(ticks),
                        }
                        let canon = next_model.canonical();
                        if visited.insert(canon) {
                            let mut next_trace = trace.clone();
                            next_trace.push(op);
                            if states_with_traces.len() < max_states_per_cfg {
                                states_with_traces.push((next_trace.clone(), next_model.clone()));
                                queue.push_back((next_trace, next_model));
                            }
                        }
                    }
                }

                let actor: BoundedCacheActor<u8, u32> = BoundedCacheActor::new(config);
                let mut val_seq = 0_u32;

                for (state_idx, (trace, _)) in states_with_traces.iter().enumerate() {
                    // Verify exact state and full MRU-to-LRU eviction order on the state itself.
                    actor.clear_async().await;
                    let mut check_model = TextbookLruModel::new(max_entries, max_bytes, ttl_ticks);
                    let state_ctx = format!(
                        "cfg(entries={max_entries},bytes={max_bytes},ttl={ttl_ticks:?}) state#{state_idx} trace={trace:?}"
                    );
                    for &step_op in trace {
                        apply_op_pair(&actor, &mut check_model, step_op, &mut val_seq, &state_ctx)
                            .await;
                    }
                    verify_exact_lru_order(&actor, &mut check_model, &state_ctx).await;

                    // Exhaustively verify EVERY outgoing transition from this reachable state.
                    for &next_op in &ops {
                        actor.clear_async().await;
                        let mut model = TextbookLruModel::new(max_entries, max_bytes, ttl_ticks);
                        let trans_ctx = format!(
                            "cfg(entries={max_entries},bytes={max_bytes},ttl={ttl_ticks:?}) state#{state_idx} trace={trace:?} + {next_op:?}"
                        );
                        for &step_op in trace {
                            apply_op_pair(&actor, &mut model, step_op, &mut val_seq, &trans_ctx)
                                .await;
                        }
                        apply_op_pair(&actor, &mut model, next_op, &mut val_seq, &trans_ctx).await;
                        total_transitions_verified += 1;
                    }
                }

                total_unique_states += states_with_traces.len();
            }
        }
    }

    // Targeted depth-5 TTL-after-MRU-promotion matrix for max_entries=2..=3.
    for &max_entries in &[2_usize, 3] {
        let config = BoundedCacheConfig::new(4)
            .with_max_entries(max_entries)
            .with_ttl(Some(Duration::from_secs(2)))
            .with_channel_capacity(32);
        let actor: BoundedCacheActor<u8, u32> = BoundedCacheActor::new(config);
        let mut val_seq = 0_u32;
        let prefix = [
            CacheOp::Insert { key: 0, weight: 1 },
            CacheOp::AdvanceTime { ticks: 1 },
            CacheOp::Insert { key: 1, weight: 1 },
            CacheOp::Get { key: 0 },
            CacheOp::AdvanceTime { ticks: 1 },
        ];
        for follow_op in [
            CacheOp::Get { key: 0 },
            CacheOp::Get { key: 1 },
            CacheOp::Insert { key: 2, weight: 1 },
            CacheOp::Insert { key: 2, weight: 4 },
            CacheOp::Insert { key: 0, weight: 2 },
            CacheOp::Remove { key: 0 },
            CacheOp::Remove { key: 1 },
            CacheOp::AdvanceTime { ticks: 1 },
            CacheOp::Clear,
        ] {
            actor.clear_async().await;
            let mut model = TextbookLruModel::new(max_entries, 4, Some(2));
            let ctx = format!("ttl_head_expiry(entries={max_entries}) follow={follow_op:?}");
            for &op in &prefix {
                apply_op_pair(&actor, &mut model, op, &mut val_seq, &ctx).await;
            }
            apply_op_pair(&actor, &mut model, follow_op, &mut val_seq, &ctx).await;
            verify_exact_lru_order(&actor, &mut model, &ctx).await;
            total_transitions_verified += 1;
        }
    }

    assert_eq!(total_configs, 24);
    assert!(
        total_unique_states >= 1_500,
        "expected >= 1500 BFS states explored, got {total_unique_states}"
    );
    assert!(
        total_transitions_verified >= 25_000,
        "expected >= 25000 transitions verified, got {total_transitions_verified}"
    );
}

fn local_to_pdf(geom: PageGeometry, lx: f32, ly: f32) -> (f32, f32) {
    let [m00, m01, m10, m11, tx, ty] = geom.content_matrix();
    (
        m00.mul_add(lx, m10 * ly) + tx,
        m01.mul_add(lx, m11 * ly) + ty,
    )
}

fn reference_overlaps_significantly(a: ValidRect, b: ValidRect, min_ratio: f32) -> bool {
    if min_ratio.is_nan() {
        return false;
    }
    let width = (f64::from(a.x1().min(b.x1())) - f64::from(a.x0().max(b.x0()))).max(0.0);
    let height = (f64::from(a.y1().min(b.y1())) - f64::from(a.y0().max(b.y0()))).max(0.0);
    let intersection = width * height;
    let area_a = (f64::from(a.x1()) - f64::from(a.x0())) * (f64::from(a.y1()) - f64::from(a.y0()));
    let area_b = (f64::from(b.x1()) - f64::from(b.x0())) * (f64::from(b.y1()) - f64::from(b.y0()));
    let smaller = area_a.min(area_b);
    smaller > 0.0 && (intersection / smaller) >= f64::from(min_ratio)
}

fn build_geometry_probe_pdf(
    media_box: [f64; 4],
    crop_box: Option<[f64; 4]>,
    rotation: i64,
) -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let content_id = doc
        .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
        .unwrap();
    let mut page_dict = PdfDict::from_iter([
        ("Type", PdfVal::name(b"Page")),
        ("Parent", PdfVal::Ref(tree_id)),
        ("Contents", PdfVal::Ref(content_id)),
        ("Resources", PdfVal::Dict(PdfDict::new())),
        (
            "MediaBox",
            PdfVal::Array(media_box.into_iter().map(PdfVal::Real).collect()),
        ),
    ]);
    if let Some(crop) = crop_box {
        page_dict.set(
            b"CropBox",
            PdfVal::Array(crop.into_iter().map(PdfVal::Real).collect()),
        );
    }
    if rotation != 0 {
        page_dict.set(b"Rotate", PdfVal::Int(rotation));
    }
    let page_id = doc.add_object(page_dict).unwrap();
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

type BoxCase = (&'static str, [f64; 4], Option<[f64; 4]>);

#[test]
fn formal_algebraic_and_boundary_proofs_valid_rect_and_page_geometry() {
    let subnormal = f32::from_bits(1);
    let coords: [f32; 19] = [
        f32::NAN,
        f32::NEG_INFINITY,
        f32::INFINITY,
        -f32::MAX,
        -2e38_f32,
        -1e37_f32,
        -1000.0,
        -1.0,
        -f32::MIN_POSITIVE,
        -subnormal,
        -0.0,
        0.0,
        subnormal,
        f32::MIN_POSITIVE,
        1.0,
        1000.0,
        1e37_f32,
        2e38_f32,
        f32::MAX,
    ];

    // 1. Exhaustive ValidRect::try_new finite strictly-positive invariant across all boundary pairs.
    for &x0 in &coords {
        for &x1 in &coords {
            let expected = x0.is_finite() && x1.is_finite() && x0 < x1 && (x1 - x0).is_finite();
            let res_x = ValidRect::try_new(x0, 0.0, x1, 1.0);
            assert_eq!(
                res_x.is_some(),
                expected,
                "try_new({x0:?}, 0, {x1:?}, 1) mismatch"
            );
            if let Some(r) = res_x {
                assert!(r.x0().is_finite() && r.x1().is_finite());
                assert!(r.x1() > r.x0() && r.width().is_finite() && r.width() > 0.0);
                assert!(
                    r.center_x().is_finite() && r.center_x() >= r.x0() && r.center_x() <= r.x1()
                );
                assert_eq!(r.intersect(r), Some(r));
                assert_eq!(ValidRect::try_from(r.to_bbox()).unwrap(), r);
            }

            let res_y = ValidRect::try_new(0.0, x0, 1.0, x1);
            assert_eq!(
                res_y.is_some(),
                expected,
                "try_new(0, {x0:?}, 1, {x1:?}) mismatch"
            );
            if let Some(r) = res_y {
                assert!(r.y0().is_finite() && r.y1().is_finite());
                assert!(r.y1() > r.y0() && r.height().is_finite() && r.height() > 0.0);
                assert_eq!(r.intersect(r), Some(r));
            }
        }
    }

    // Explicitly verify -2e38..2e38 overflow rejection and +/-1e37 acceptance.
    assert!(ValidRect::try_new(-2e38, 0.0, 2e38, 1.0).is_none());
    assert!(ValidRect::try_new(0.0, -2e38, 1.0, 2e38).is_none());
    assert!(ValidRect::try_new(-1e37, -1e37, 1e37, 1e37).is_some());
    assert!(ValidRect::try_new(-0.0, -0.0, 0.0, 1.0).is_none());
    assert!(ValidRect::try_new(0.0, 0.0, -0.0, 1.0).is_none());

    // 2. Exhaustive overlaps_significantly reflexivity, symmetry, and zero-NaN proof.
    let rect_corpus: Vec<ValidRect> = vec![
        ValidRect::try_new(0.0, 0.0, 100.0, 100.0).unwrap(),
        ValidRect::try_new(25.0, 25.0, 75.0, 75.0).unwrap(),
        ValidRect::try_new(50.0, 0.0, 150.0, 100.0).unwrap(),
        ValidRect::try_new(100.0, 0.0, 200.0, 100.0).unwrap(),
        ValidRect::try_new(-200.0, -150.0, -50.0, -25.0).unwrap(),
        ValidRect::try_new(-100.0, -100.0, 50.0, 50.0).unwrap(),
        ValidRect::try_new(0.0, 0.0, subnormal, subnormal).unwrap(),
        ValidRect::try_new(0.0, 0.0, 1e-25, 1e-25).unwrap(),
        ValidRect::try_new(0.0, 0.0, f32::MIN_POSITIVE, f32::MIN_POSITIVE).unwrap(),
        ValidRect::try_new(-1e37, -1e37, 1e37, 1e37).unwrap(),
        ValidRect::try_new(0.0, 0.0, 1e37, 1e37).unwrap(),
        ValidRect::try_new(0.0, 0.0, 1e20, 1e20).unwrap(),
        ValidRect::try_new(0.0, 0.0, 1e20, 5e19).unwrap(),
        ValidRect::try_new(0.0, 0.0, 1e37, subnormal).unwrap(),
        ValidRect::try_new(-2e38, 0.0, -1e38, 1.0).unwrap(),
        ValidRect::try_new(1e38, 0.0, 2e38, 1.0).unwrap(),
    ];

    let ratios = [
        0.0_f32,
        0.1,
        0.25,
        0.5,
        0.75,
        1.0,
        1.01,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
    ];

    for &r in &rect_corpus {
        for &ratio in &[0.0_f32, 0.25, 0.5, 0.99, 1.0] {
            assert!(
                r.overlaps_significantly(r, ratio),
                "reflexivity failed for {r:?} at min_ratio={ratio}"
            );
        }
        assert!(
            !r.overlaps_significantly(r, f32::NAN),
            "NaN min_ratio must return false for {r:?}"
        );
        assert!(
            !r.overlaps_significantly(r, f32::INFINITY),
            "+Inf min_ratio must return false for {r:?}"
        );
    }

    for &a in &rect_corpus {
        for &b in &rect_corpus {
            for &ratio in &ratios {
                let ab = a.overlaps_significantly(b, ratio);
                let ba = b.overlaps_significantly(a, ratio);
                assert_eq!(
                    ab, ba,
                    "symmetry failed for a={a:?}, b={b:?}, min_ratio={ratio}"
                );
                let expected = reference_overlaps_significantly(a, b, ratio);
                assert_eq!(
                    ab, expected,
                    "overlaps_significantly diverged from exact f64 reference for a={a:?}, b={b:?}, min_ratio={ratio}"
                );
            }
            if let Some(inter) = a.intersect(b) {
                assert!(inter.x0() >= a.x0() && inter.x1() <= a.x1());
                assert!(inter.y0() >= a.y0() && inter.y1() <= a.y1());
                assert!(inter.x0() >= b.x0() && inter.x1() <= b.x1());
                assert!(inter.y0() >= b.y0() && inter.y1() <= b.y1());
                assert_eq!(a.intersect(b), b.intersect(a));
            }
            let expected_union = ValidRect::try_new(
                a.x0().min(b.x0()),
                a.y0().min(b.y0()),
                a.x1().max(b.x1()),
                a.y1().max(b.y1()),
            );
            assert_eq!(a.try_union(b), expected_union);
            assert_eq!(a.try_union(b), b.try_union(a));
            if let Some(u) = a.try_union(b) {
                assert!(u.width().is_finite() && u.width() > 0.0);
                assert!(u.height().is_finite() && u.height() > 0.0);
                assert!(
                    u.x0() <= a.x0() && u.x1() >= a.x1() && u.y0() <= a.y0() && u.y1() >= a.y1()
                );
                assert!(
                    u.x0() <= b.x0() && u.x1() >= b.x1() && u.y0() <= b.y0() && u.y1() >= b.y1()
                );
            }
        }
    }

    // Overflowing union (-2e38..-1e38) U (1e38..2e38) must return None instead of violating finiteness.
    let neg_extreme = ValidRect::try_new(-2e38, 0.0, -1e38, 1.0).unwrap();
    let pos_extreme = ValidRect::try_new(1e38, 0.0, 2e38, 1.0).unwrap();
    assert!(neg_extreme.try_union(pos_extreme).is_none());

    // clip_to must reject invalid bounds and preserve finite containment on valid bounds.
    for &r in &rect_corpus {
        for &bound in &[f32::NAN, f32::NEG_INFINITY, f32::INFINITY, -1.0, -0.0, 0.0] {
            assert!(r.clip_to(bound, 100.0).is_none());
            assert!(r.clip_to(100.0, bound).is_none());
        }
        for &bound in &[subnormal, 50.0, 1e37_f32] {
            if let Some(clipped) = r.clip_to(bound, bound) {
                assert!(clipped.x0() >= 0.0 && clipped.x1() <= bound);
                assert!(clipped.y0() >= 0.0 && clipped.y1() <= bound);
                assert!(clipped.width().is_finite() && clipped.width() > 0.0);
                assert!(clipped.height().is_finite() && clipped.height() > 0.0);
            }
        }
    }

    // 3. Exhaustive PageRotation parsing + coordinate bijection involution across all 4 rotations & offsets.
    for (deg, expected) in [
        (-720, Some(PageRotation::Deg0)),
        (-360, Some(PageRotation::Deg0)),
        (-270, Some(PageRotation::Deg90)),
        (-180, Some(PageRotation::Deg180)),
        (-90, Some(PageRotation::Deg270)),
        (0, Some(PageRotation::Deg0)),
        (90, Some(PageRotation::Deg90)),
        (180, Some(PageRotation::Deg180)),
        (270, Some(PageRotation::Deg270)),
        (360, Some(PageRotation::Deg0)),
        (450, Some(PageRotation::Deg90)),
        (1, None),
        (45, None),
        (-45, None),
        (89, None),
    ] {
        assert_eq!(PageRotation::try_from_degrees(deg), expected);
    }

    let rotations = [
        PageRotation::Deg0,
        PageRotation::Deg90,
        PageRotation::Deg180,
        PageRotation::Deg270,
    ];
    let visible_boxes = [
        ValidRect::try_new(0.0, 0.0, 612.0, 792.0).unwrap(),
        ValidRect::try_new(72.0, 108.0, 540.0, 720.0).unwrap(),
        ValidRect::try_new(-250.5, -120.25, 361.5, 671.75).unwrap(),
        ValidRect::try_new(1000.0, 2000.0, 1420.0, 2310.0).unwrap(),
        ValidRect::try_new(0.0, 0.0, 1e-4, 2e-4).unwrap(),
        ValidRect::try_new(-1e37, -5e36, 1e37, 5e36).unwrap(),
    ];

    for &rot in &rotations {
        for &vbox in &visible_boxes {
            let geom = PageGeometry::new(vbox, rot);
            let lbox = geom.local_box();
            assert_eq!(lbox.x0().to_bits(), 0.0_f32.to_bits());
            assert_eq!(lbox.y0().to_bits(), 0.0_f32.to_bits());
            assert!(lbox.width().is_finite() && lbox.width() > 0.0);
            assert!(lbox.height().is_finite() && lbox.height() > 0.0);

            let mag = vbox
                .as_array()
                .into_iter()
                .map(f32::abs)
                .fold(1.0_f32, f32::max);
            let eps = (mag * f32::EPSILON * 8.0).max(1e-5);

            // Point involution across corners, edges, center, and interior points.
            for &fx in &[0.0_f32, 0.25, 0.5, 0.75, 1.0] {
                for &fy in &[0.0_f32, 0.25, 0.5, 0.75, 1.0] {
                    let lx = lbox.width() * fx;
                    let ly = lbox.height() * fy;
                    let (px, py) = local_to_pdf(geom, lx, ly);
                    assert!(px.is_finite() && py.is_finite());
                    assert!(
                        px >= vbox.x0() - eps && px <= vbox.x1() + eps,
                        "mapped px={px} escaped visible_box x=[{}, {}] (rot={rot:?})",
                        vbox.x0(),
                        vbox.x1()
                    );
                    assert!(
                        py >= vbox.y0() - eps && py <= vbox.y1() + eps,
                        "mapped py={py} escaped visible_box y=[{}, {}] (rot={rot:?})",
                        vbox.y0(),
                        vbox.y1()
                    );
                    let (lx2, ly2) = geom.user_to_local(px, py);
                    assert!(
                        (lx2 - lx).abs() <= eps && (ly2 - ly).abs() <= eps,
                        "pdf_to_local(local_to_pdf(({lx},{ly}))) = ({lx2},{ly2}) exceeded eps={eps} (rot={rot:?}, vbox={vbox:?})"
                    );
                    let (px2, py2) = local_to_pdf(geom, lx2, ly2);
                    assert!(
                        (px2 - px).abs() <= eps && (py2 - py).abs() <= eps,
                        "local_to_pdf(pdf_to_local(({px},{py}))) = ({px2},{py2}) exceeded eps={eps} (rot={rot:?}, vbox={vbox:?})"
                    );
                }
            }

            // Rect round-trip involution across interior sub-rectangles.
            let sub_local = ValidRect::try_new(
                lbox.width() * 0.125,
                lbox.height() * 0.25,
                lbox.width() * 0.75,
                lbox.height() * 0.875,
            )
            .unwrap();
            let local_corners = [
                (sub_local.x0(), sub_local.y0()),
                (sub_local.x1(), sub_local.y0()),
                (sub_local.x0(), sub_local.y1()),
                (sub_local.x1(), sub_local.y1()),
            ];
            let pdf_corners: Vec<(f32, f32)> = local_corners
                .into_iter()
                .map(|(x, y)| local_to_pdf(geom, x, y))
                .collect();
            let pdf_min_x = pdf_corners
                .iter()
                .map(|p| p.0)
                .fold(f32::INFINITY, f32::min);
            let pdf_min_y = pdf_corners
                .iter()
                .map(|p| p.1)
                .fold(f32::INFINITY, f32::min);
            let pdf_max_x = pdf_corners
                .iter()
                .map(|p| p.0)
                .fold(f32::NEG_INFINITY, f32::max);
            let pdf_max_y = pdf_corners
                .iter()
                .map(|p| p.1)
                .fold(f32::NEG_INFINITY, f32::max);
            let back_corners: Vec<(f32, f32)> = [
                (pdf_min_x, pdf_min_y),
                (pdf_max_x, pdf_min_y),
                (pdf_min_x, pdf_max_y),
                (pdf_max_x, pdf_max_y),
            ]
            .into_iter()
            .map(|(x, y)| geom.user_to_local(x, y))
            .collect();
            let back_rect = ValidRect::try_new(
                back_corners
                    .iter()
                    .map(|p| p.0)
                    .fold(f32::INFINITY, f32::min),
                back_corners
                    .iter()
                    .map(|p| p.1)
                    .fold(f32::INFINITY, f32::min),
                back_corners
                    .iter()
                    .map(|p| p.0)
                    .fold(f32::NEG_INFINITY, f32::max),
                back_corners
                    .iter()
                    .map(|p| p.1)
                    .fold(f32::NEG_INFINITY, f32::max),
            )
            .unwrap();
            for (actual, expected) in back_rect.as_array().into_iter().zip(sub_local.as_array()) {
                assert!(
                    (actual - expected).abs() <= eps,
                    "rect round-trip diverged: back={back_rect:?}, orig={sub_local:?}, eps={eps}, rot={rot:?}"
                );
            }
        }
    }

    // 4. End-to-end CropBox ∩ MediaBox containment, overhanging CropBox, and inverted corners
    //    across all 4 rotations through PdfDocument + PdfOverlay + PageRenderer.
    let overlay_engine = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    });
    let box_cases: [BoxCase; 6] = [
        (
            "offset_crop_inside",
            [0.0, 0.0, 500.0, 700.0],
            Some([40.0, 60.0, 440.0, 620.0]),
        ),
        (
            "overhang_left_bottom",
            [20.0, 30.0, 420.0, 530.0],
            Some([-60.0, -40.0, 360.0, 480.0]),
        ),
        (
            "overhang_right_top",
            [0.0, 0.0, 400.0, 500.0],
            Some([80.0, 100.0, 560.0, 680.0]),
        ),
        (
            "crop_enclosing_media",
            [30.0, 40.0, 390.0, 520.0],
            Some([-100.0, -100.0, 700.0, 800.0]),
        ),
        (
            "inverted_media_and_crop",
            [450.0, 600.0, 50.0, 100.0],
            Some([400.0, 550.0, 80.0, 140.0]),
        ),
        (
            "inverted_overhang_crop",
            [0.0, 0.0, 400.0, 500.0],
            Some([520.0, 610.0, -40.0, 70.0]),
        ),
    ];

    for &rot in &rotations {
        for &(label, media_raw, crop_raw) in &box_cases {
            let norm = |b: [f64; 4]| {
                ValidRect::try_new(
                    b[0].min(b[2]) as f32,
                    b[1].min(b[3]) as f32,
                    b[0].max(b[2]) as f32,
                    b[1].max(b[3]) as f32,
                )
                .unwrap()
            };
            let media_rect = norm(media_raw);
            let visible = crop_raw.map_or(media_rect, |c| {
                let crop_rect = norm(c);
                let inter = crop_rect.intersect(media_rect).unwrap();
                assert!(
                    inter.x0() >= media_rect.x0()
                        && inter.y0() >= media_rect.y0()
                        && inter.x1() <= media_rect.x1()
                        && inter.y1() <= media_rect.y1(),
                    "{label}: visible_box not contained in media_box"
                );
                assert!(
                    inter.x0() >= crop_rect.x0()
                        && inter.y0() >= crop_rect.y0()
                        && inter.x1() <= crop_rect.x1()
                        && inter.y1() <= crop_rect.y1(),
                    "{label}: visible_box not contained in crop_box"
                );
                inter
            });

            let expected_geom = PageGeometry::new(visible, rot);
            let expected_local = expected_geom.local_box();
            let pdf_bytes = build_geometry_probe_pdf(media_raw, crop_raw, rot.as_degrees());
            let doc = PdfDocument::from_bytes(pdf_bytes).unwrap();
            let page0 = doc.page_index(0).unwrap();

            let probe_text = format!("Geo {label} rot{}", rot.as_degrees());
            let out_bytes = overlay_engine
                .apply_overlays_for_document(
                    &doc,
                    page0,
                    &[TranslationOverlay::from_typed(
                        ValidRect::try_new(
                            12.0,
                            12.0,
                            (expected_local.width() - 12.0).max(40.0),
                            (expected_local.height() * 0.4).max(48.0),
                        )
                        .unwrap(),
                        probe_text.clone(),
                        12.0,
                        TextAlignment::Left,
                        LineStructure::Visual,
                    )],
                )
                .unwrap();

            let out_doc = PdfDocument::from_bytes(out_bytes).unwrap();
            let size = PageRenderer::with_scale(&out_doc, 1.0)
                .page_size(PageIndex::new(0))
                .unwrap();
            #[allow(clippy::cast_sign_loss)]
            let expected_w = expected_local.width().round() as u32;
            #[allow(clippy::cast_sign_loss)]
            let expected_h = expected_local.height().round() as u32;
            assert!(
                size.width.abs_diff(expected_w) <= 1 && size.height.abs_diff(expected_h) <= 1,
                "{label} rot={rot:?}: rendered page_size={size:?} != expected ({expected_w}x{expected_h})"
            );
            let extracted = TextExtractor::new(&out_doc)
                .extract_page_blocks(PageIndex::new(0))
                .unwrap();
            let combined_text: String = extracted
                .iter()
                .map(|b| b.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            assert!(
                combined_text.contains(&probe_text),
                "{label} rot={rot:?}: extracted text missing probe {probe_text:?}, got {combined_text:?}"
            );
        }
    }

    // Disjoint CropBox ∩ MediaBox = ∅ must be rejected cleanly.
    let disjoint_pdf = build_geometry_probe_pdf(
        [0.0, 0.0, 200.0, 200.0],
        Some([300.0, 300.0, 400.0, 400.0]),
        0,
    );
    let disjoint_doc = PdfDocument::from_bytes(disjoint_pdf).unwrap();
    let err = overlay_engine
        .apply_overlays_for_document(&disjoint_doc, PageIndex::new(0), &[])
        .unwrap_err();
    assert!(
        matches!(err, Error::PdfStructure(ref msg) if msg.contains("CropBox does not intersect MediaBox")),
        "expected disjoint CropBox rejection, got {err:?}"
    );
}

fn build_streaming_zero_flate_bomb(uncompressed_bytes: usize) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    let chunk = vec![0_u8; 1024 * 1024];
    let mut remaining = uncompressed_bytes;
    while remaining > 0 {
        let take = remaining.min(chunk.len());
        encoder.write_all(&chunk[..take]).unwrap();
        remaining -= take;
    }
    encoder.finish().unwrap()
}

fn gen_seeded_pdf_val(rng: &mut SplitMix64, depth: usize, valid_refs: &[u32]) -> PdfVal {
    // ISO 32000-1 §7.3.10: indirect references appear inside containers (Array/Dict),
    // not as bare top-level indirect object bodies.
    let choice = if depth >= 4 {
        rng.range_usize(0, 8)
    } else {
        rng.range_usize(0, 10)
    };
    let choice = if depth == 0 && choice == 7 { 8 } else { choice };
    match choice {
        0 => PdfVal::Null,
        1 => PdfVal::Bool(rng.gen_bool()),
        2 => {
            let candidates = [
                0_i64,
                1,
                -1,
                42,
                -987_654_321,
                i64::from(i32::MIN),
                i64::from(i32::MAX),
                i64::MIN,
                i64::MAX,
            ];
            PdfVal::Int(candidates[rng.range_usize(0, candidates.len())])
        }
        3 => {
            let candidates = [
                0.0_f64,
                -0.0,
                0.25,
                -123.456_789,
                1e-5,
                -1e-9,
                999_999.125,
                1e12,
                1e15,
                -1e15,
            ];
            PdfVal::Real(candidates[rng.range_usize(0, candidates.len())])
        }
        4 => {
            let names: [&[u8]; 7] = [
                b"PlainName",
                b"Name With Spaces",
                b"Hash#20And#Tag",
                b"Delims()<>[]{}/%",
                b"Ctrl\x01\x09\x0A\x0D\x1F\x7F",
                b"High\x80\xA5\xFE\xFF",
                b"",
            ];
            PdfVal::Name(names[rng.range_usize(0, names.len())].to_vec())
        }
        5 => {
            let len = rng.range_usize(0, 48);
            let mut bytes = Vec::with_capacity(len + 8);
            bytes.extend_from_slice(b"()\\a\r\n\0");
            for _ in 0..len {
                bytes.push(rng.next_u64() as u8);
            }
            PdfVal::Str(bytes)
        }
        6 => {
            let len = rng.range_usize(0, 48);
            let bytes: Vec<u8> = (0..len).map(|_| rng.next_u64() as u8).collect();
            PdfVal::HexStr(bytes)
        }
        7 => PdfVal::Ref(valid_refs[rng.range_usize(0, valid_refs.len())]),
        8 => {
            let len = rng.range_usize(0, 5);
            PdfVal::Array(
                (0..len)
                    .map(|_| gen_seeded_pdf_val(rng, depth + 1, valid_refs))
                    .collect(),
            )
        }
        _ => {
            let len = rng.range_usize(0, 5);
            let mut dict = PdfDict::new();
            for i in 0..len {
                let key = format!("K{i}# {}", rng.range_usize(0, 100));
                dict.set(
                    key.into_bytes(),
                    gen_seeded_pdf_val(rng, depth + 1, valid_refs),
                );
            }
            PdfVal::Dict(dict)
        }
    }
}

fn assert_hayro_matches_pdf_val(
    expected: &PdfVal,
    actual: &MaybeRef<HayroObject<'_>>,
    label: &str,
) {
    match (expected, actual) {
        (PdfVal::Ref(exp_id), MaybeRef::Ref(obj_ref)) => {
            assert_eq!(
                obj_ref.obj_number, *exp_id,
                "{label}: indirect ref number mismatch"
            );
            assert_eq!(obj_ref.gen_number, 0, "{label}: gen number mismatch");
        }
        (PdfVal::Null, MaybeRef::NotRef(HayroObject::Null(_))) => {}
        (PdfVal::Bool(exp), MaybeRef::NotRef(HayroObject::Boolean(act))) => {
            assert_eq!(exp, act, "{label}: bool mismatch");
        }
        (PdfVal::Int(exp), MaybeRef::NotRef(HayroObject::Number(num))) => {
            assert_eq!(*exp, num.as_i64(), "{label}: int mismatch for {exp}");
        }
        (PdfVal::Real(exp), MaybeRef::NotRef(HayroObject::Number(num))) => {
            let act = num.as_f64();
            let tol = (exp.abs() * 1e-9).max(1e-10);
            assert!(
                (act - exp).abs() <= tol,
                "{label}: real mismatch expected={exp}, actual={act}, tol={tol}"
            );
        }
        (PdfVal::Name(exp), MaybeRef::NotRef(HayroObject::Name(act))) => {
            assert_eq!(exp.as_slice(), act.as_ref(), "{label}: name mismatch");
        }
        (PdfVal::Str(exp) | PdfVal::HexStr(exp), MaybeRef::NotRef(HayroObject::String(act))) => {
            assert_eq!(
                exp.as_slice(),
                act.as_bytes(),
                "{label}: string bytes mismatch"
            );
        }
        (PdfVal::Array(exp_items), MaybeRef::NotRef(HayroObject::Array(act_arr))) => {
            let act_items: Vec<_> = act_arr.raw_iter().collect();
            assert_eq!(
                exp_items.len(),
                act_items.len(),
                "{label}: array len mismatch"
            );
            for (idx, (e, a)) in exp_items.iter().zip(&act_items).enumerate() {
                assert_hayro_matches_pdf_val(e, a, &format!("{label}[{idx}]"));
            }
        }
        (PdfVal::Dict(exp_dict), MaybeRef::NotRef(HayroObject::Dict(act_dict))) => {
            let act_entries: BTreeMap<Vec<u8>, MaybeRef<HayroObject<'_>>> = act_dict
                .entries()
                .map(|(k, v)| (k.as_ref().to_vec(), v))
                .collect();
            assert_eq!(
                exp_dict.len(),
                act_entries.len(),
                "{label}: dict key count mismatch"
            );
            for (k, exp_v) in exp_dict {
                let act_v = act_entries
                    .get(k)
                    .unwrap_or_else(|| panic!("{label}: missing dict key {k:?}"));
                assert_hayro_matches_pdf_val(exp_v, act_v, &format!("{label}/{k:?}"));
            }
        }
        (PdfVal::Stream(exp_stream), MaybeRef::NotRef(HayroObject::Stream(act_stream))) => {
            assert_eq!(
                exp_stream.data.as_slice(),
                act_stream.raw_data().as_ref(),
                "{label}: stream raw data mismatch"
            );
            let act_dict = act_stream.dict();
            assert_eq!(
                act_dict.get::<HayroNumber>(b"Length").map(|n| n.as_i64()),
                Some(i64::try_from(exp_stream.data.len()).unwrap()),
                "{label}: stream /Length mismatch"
            );
            for (k, exp_v) in &exp_stream.dict {
                if k.as_slice() == b"Length" {
                    continue;
                }
                let act_v = act_dict
                    .get_raw::<HayroObject<'_>>(k)
                    .unwrap_or_else(|| panic!("{label}: missing stream dict key {k:?}"));
                assert_hayro_matches_pdf_val(exp_v, &act_v, &format!("{label}.dict/{k:?}"));
            }
        }
        (exp, act) => {
            panic!("{label}: AST variant mismatch: expected={exp:?}, actual={act:?}");
        }
    }
}

#[test]
fn formal_flate_decompression_bomb_proof_and_writer_ast_roundtrip() {
    // Part A: 65 MiB Flate decompression bomb (> MAX_DECOMPRESSED_STREAM_BYTES = 64 MiB)
    let bomb_uncompressed_len = MAX_DECOMPRESSED_STREAM_BYTES + 1024 * 1024;
    let bomb_compressed = build_streaming_zero_flate_bomb(bomb_uncompressed_len);
    assert!(
        bomb_compressed.len() < 128 * 1024,
        "expected tiny compressed bomb (< 128 KiB), got {} bytes",
        bomb_compressed.len()
    );

    let start = Instant::now();
    let bomb_err = flate_decompress_bounded(&bomb_compressed, MAX_DECOMPRESSED_STREAM_BYTES)
        .expect_err("65 MiB bomb must be rejected at MAX_DECOMPRESSED_STREAM_BYTES + 1");
    let elapsed = start.elapsed();
    assert!(
        matches!(&bomb_err, Error::PdfStructure(msg) if msg.contains("exceeded maximum size")),
        "unexpected bomb error: {bomb_err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "bounded bomb rejection took too long: {elapsed:?}"
    );

    // Exact MAX vs MAX+1 proof + 1 MiB lossless round-trip.
    let valid_1mib: Vec<u8> = (0_usize..(1024 * 1024))
        .map(|i| ((i * 31) ^ (i >> 7)) as u8)
        .collect();
    let valid_1mib_compressed = flate_compress(&valid_1mib).unwrap();
    let decoded_1mib = flate_decompress_bounded(&valid_1mib_compressed, valid_1mib.len()).unwrap();
    assert_eq!(decoded_1mib, valid_1mib);

    let off_by_one_err = flate_decompress_bounded(&valid_1mib_compressed, valid_1mib.len() - 1)
        .expect_err("MAX + 1 must be strictly rejected");
    assert!(
        matches!(&off_by_one_err, Error::PdfStructure(msg) if msg.contains("exceeded maximum size"))
    );

    // Direct PdfStream tests (/Filter /FlateDecode and /Filter [/FlateDecode]).
    for filter_val in [
        PdfVal::name(b"FlateDecode"),
        PdfVal::Array(vec![PdfVal::name(b"FlateDecode")]),
    ] {
        let bomb_stream = PdfStream::raw(
            PdfDict::from_iter([("Filter", filter_val.clone())]),
            bomb_compressed.clone(),
        );
        let err = bomb_stream
            .flate_decode_bounded(MAX_DECOMPRESSED_STREAM_BYTES)
            .expect_err("PdfStream bomb must be rejected");
        assert!(matches!(&err, Error::PdfStructure(msg) if msg.contains("exceeded maximum size")));

        let ok_stream = PdfStream::raw(
            PdfDict::from_iter([("Filter", filter_val)]),
            valid_1mib_compressed.clone(),
        );
        assert_eq!(
            ok_stream
                .flate_decode_bounded(MAX_DECOMPRESSED_STREAM_BYTES)
                .unwrap(),
            valid_1mib
        );
    }

    // Wrap bomb + valid 1 MiB stream in a full PDF, serialize, parse with hayro_syntax, and verify.
    let mut bomb_pdf_doc = PdfDoc::new();
    let tree_id = bomb_pdf_doc.alloc_id().unwrap();
    let bomb_stream_id = bomb_pdf_doc
        .add_object(PdfStream::raw(
            PdfDict::from_iter([("Filter", PdfVal::name(b"FlateDecode"))]),
            bomb_compressed,
        ))
        .unwrap();
    let valid_1mib_compressed_len = valid_1mib_compressed.len();
    let valid_stream_id = bomb_pdf_doc
        .add_object(PdfStream::raw(
            PdfDict::from_iter([("Filter", PdfVal::name(b"FlateDecode"))]),
            valid_1mib_compressed,
        ))
        .unwrap();
    let page_id = bomb_pdf_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Page")),
            ("Parent", PdfVal::Ref(tree_id)),
            ("Contents", PdfVal::Ref(bomb_stream_id)),
            (
                "Resources",
                PdfVal::Dict(PdfDict::from_iter([(
                    "ValidPayload",
                    PdfVal::Ref(valid_stream_id),
                )])),
            ),
            (
                "MediaBox",
                PdfVal::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
            ),
        ]))
        .unwrap();
    bomb_pdf_doc.insert_object(
        tree_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
            ("Count", PdfVal::Int(1)),
        ]),
    );
    let catalog_id = bomb_pdf_doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(tree_id)),
        ]))
        .unwrap();
    bomb_pdf_doc.set_root(catalog_id);
    let bomb_pdf_bytes = bomb_pdf_doc.to_bytes().unwrap();
    assert!(
        bomb_pdf_bytes.len() < 128 * 1024 + valid_1mib_compressed_len,
        "bomb PDF wire size unexpectedly large: {} bytes",
        bomb_pdf_bytes.len()
    );

    // End-to-end combine_pdfs must handle bomb streams with bounded memory/latency (zero OOM).
    let combine_bomb_start = Instant::now();
    let combined_bomb = combine_pdfs(&[bomb_pdf_bytes.clone(), bomb_pdf_bytes.clone()]).unwrap();
    assert!(
        combine_bomb_start.elapsed() < Duration::from_secs(10),
        "combine_pdfs on Flate bomb took too long"
    );
    assert_eq!(
        HayroPdf::new(Arc::new(combined_bomb))
            .unwrap()
            .pages()
            .len(),
        2
    );

    let parsed_bomb_pdf = HayroPdf::new(Arc::new(bomb_pdf_bytes)).unwrap();
    let bomb_hayro_obj = parsed_bomb_pdf
        .xref()
        .get::<HayroObject<'_>>(ObjectIdentifier::new(bomb_stream_id, 0))
        .unwrap();
    let HayroObject::Stream(parsed_bomb_stream) = bomb_hayro_obj else {
        panic!("expected Stream for bomb object");
    };
    let reconstructed_bomb = PdfStream::raw(
        PdfDict::from_iter([("Filter", PdfVal::name(b"FlateDecode"))]),
        parsed_bomb_stream.raw_data().into_owned(),
    );
    let pdf_bomb_err = reconstructed_bomb
        .flate_decode_bounded(MAX_DECOMPRESSED_STREAM_BYTES)
        .expect_err("parsed PDF Flate bomb must be rejected cleanly");
    assert!(
        matches!(&pdf_bomb_err, Error::PdfStructure(msg) if msg.contains("exceeded maximum size"))
    );

    let valid_hayro_obj = parsed_bomb_pdf
        .xref()
        .get::<HayroObject<'_>>(ObjectIdentifier::new(valid_stream_id, 0))
        .unwrap();
    let HayroObject::Stream(parsed_valid_stream) = valid_hayro_obj else {
        panic!("expected Stream for valid 1 MiB object");
    };
    let reconstructed_valid = PdfStream::raw(
        PdfDict::from_iter([("Filter", PdfVal::name(b"FlateDecode"))]),
        parsed_valid_stream.raw_data().into_owned(),
    );
    assert_eq!(
        reconstructed_valid
            .flate_decode_bounded(MAX_DECOMPRESSED_STREAM_BYTES)
            .unwrap(),
        valid_1mib
    );

    // Part B: Non-finite reals must fail serialization cleanly.
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut bad_doc = PdfDoc::new();
        bad_doc.add_object(PdfVal::Real(bad)).unwrap();
        let err = bad_doc.to_bytes().expect_err("non-finite real must fail");
        assert!(matches!(err, Error::PdfSave(_)));
    }

    // Part C: Deterministic + seeded PdfVal / PdfDoc AST round-trip via hayro_syntax.
    let base_seed = dst_seed(DEFAULT_FORMAL_DST_SEED);
    let trials = dst_trials(8);
    let mut rng = SplitMix64::new(base_seed ^ 0xA570_0003);

    for trial in 0..trials {
        let mut doc = PdfDoc::new();
        let tree_id = doc.alloc_id().unwrap();
        let page_id = doc.alloc_id().unwrap();
        let catalog_id = doc.alloc_id().unwrap();

        let all_bytes: Vec<u8> = (0..=255_u8).collect();
        let raw_payload = b"raw-binary-\x00\x01\nendstream\r\n\xFF-tail".to_vec();
        let compressed_plain = format!("Compressed trial {trial} payload: {}", "xyz123".repeat(80));

        let raw_stream_id = doc
            .add_object(PdfStream::raw(
                PdfDict::from_iter([("Tag", PdfVal::lit_str(b"raw(stream)\\\r\n"))]),
                raw_payload.clone(),
            ))
            .unwrap();
        let comp_stream_id = doc
            .add_object(PdfStream::compressed(
                PdfDict::from_iter([("Tag", PdfVal::name(b"Compressed#Stream 1"))]),
                compressed_plain.as_bytes(),
            ))
            .unwrap();

        // Dedicated real-only object to assert ZERO scientific notation ('e'/'E') in raw bytes.
        let reals_only = PdfVal::Array(vec![
            PdfVal::Real(0.0),
            PdfVal::Real(-0.0),
            PdfVal::Real(1e-9),
            PdfVal::Real(-1e-8),
            PdfVal::Real(1e-5),
            PdfVal::Real(0.123_456_789),
            PdfVal::Real(-42.5),
            PdfVal::Real(1e12),
            PdfVal::Real(1e15),
            PdfVal::Real(-1e16),
            PdfVal::Real(1e20),
        ]);
        let reals_id = doc.add_object(reals_only).unwrap();

        // Dedicated edge-case showcase covering every PdfVal variant.
        let showcase_dict = PdfDict::from_iter([
            ("VNull", PdfVal::Null),
            ("VTrue", PdfVal::Bool(true)),
            ("VFalse", PdfVal::Bool(false)),
            ("VIntMin", PdfVal::Int(i64::MIN)),
            ("VIntMax", PdfVal::Int(i64::MAX)),
            ("VIntZero", PdfVal::Int(0)),
            ("VRealSmall", PdfVal::Real(1e-9)),
            ("VRealNegSmall", PdfVal::Real(-5e-7)),
            ("VRealLarge", PdfVal::Real(1e15)),
            (
                "VNameSpecial",
                PdfVal::name(b"Space #Hash ()<>[]{}/% \x01\x7F\xFE"),
            ),
            ("VNameEmpty", PdfVal::name(b"")),
            ("VStrAllBytes", PdfVal::lit_str(all_bytes.clone())),
            (
                "VStrEscapes",
                PdfVal::lit_str(b"((nested)\\backslash\r\n\r\n)end\\"),
            ),
            ("VHexAllBytes", PdfVal::hex_str(all_bytes)),
            ("VHexEmpty", PdfVal::hex_str(Vec::new())),
            ("VRefRaw", PdfVal::Ref(raw_stream_id)),
            ("VRefComp", PdfVal::Ref(comp_stream_id)),
            ("VEmptyArr", PdfVal::Array(Vec::new())),
            ("VEmptyDict", PdfVal::Dict(PdfDict::new())),
        ]);
        // Use a sparse object ID on odd trials to also verify non-dense xref subsections.
        let showcase_id = if trial % 2 == 1 {
            40 + trial as u32 * 3
        } else {
            doc.alloc_id().unwrap()
        };
        doc.insert_object(showcase_id, PdfVal::Dict(showcase_dict));

        let valid_refs = [raw_stream_id, comp_stream_id, reals_id, showcase_id];
        let mut seeded_ids = Vec::new();
        for _ in 0..6 {
            let val = gen_seeded_pdf_val(&mut rng, 0, &valid_refs);
            let id = doc.add_object(val).unwrap();
            seeded_ids.push(id);
        }

        let mut resources = PdfDict::from_iter([
            ("Showcase", PdfVal::Ref(showcase_id)),
            ("Reals", PdfVal::Ref(reals_id)),
            ("RawS", PdfVal::Ref(raw_stream_id)),
            ("CompS", PdfVal::Ref(comp_stream_id)),
        ]);
        for (i, &id) in seeded_ids.iter().enumerate() {
            resources.set(format!("Seeded{i}").into_bytes(), PdfVal::Ref(id));
        }

        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), Vec::new()))
            .unwrap();
        doc.insert_object(
            page_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Dict(resources)),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
                ),
            ]),
        );
        doc.insert_object(
            tree_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Pages")),
                ("Kids", PdfVal::Array(vec![PdfVal::Ref(page_id)])),
                ("Count", PdfVal::Int(1)),
            ]),
        );
        doc.insert_object(
            catalog_id,
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"Catalog")),
                ("Pages", PdfVal::Ref(tree_id)),
            ]),
        );
        doc.set_root(catalog_id);

        let bytes = doc.to_bytes().unwrap();

        // Assert ZERO scientific notation ('e'/'E') in the serialized real-only object body.
        let header_marker = format!("{reals_id} 0 obj\n").into_bytes();
        let start_pos = bytes
            .windows(header_marker.len())
            .position(|w| w == header_marker.as_slice())
            .expect("reals object header present")
            + header_marker.len();
        let end_rel = bytes[start_pos..]
            .windows(b"\nendobj".len())
            .position(|w| w == b"\nendobj")
            .expect("reals endobj present");
        let reals_slice = &bytes[start_pos..start_pos + end_rel];
        assert!(
            !reals_slice.contains(&b'e') && !reals_slice.contains(&b'E'),
            "DST_SEED={base_seed:#018x} trial={trial}: scientific notation emitted in reals: {}",
            String::from_utf8_lossy(reals_slice)
        );

        let parsed = HayroPdf::new(Arc::new(bytes)).unwrap();
        assert_eq!(parsed.pages().len(), 1);
        for (&id, expected_val) in doc.objects() {
            let obj_id = ObjectIdentifier::new(id, 0);
            let actual = parsed
                .xref()
                .get::<HayroObject<'_>>(obj_id)
                .unwrap_or_else(|| {
                    panic!("DST_SEED={base_seed:#018x} trial={trial}: missing object {id}")
                });
            assert_hayro_matches_pdf_val(
                expected_val,
                &MaybeRef::NotRef(actual),
                &format!("DST_SEED={base_seed:#018x} trial={trial} obj#{id}"),
            );
        }

        // Verify compressed stream decompresses back to exact plaintext.
        let comp_obj = parsed
            .xref()
            .get::<HayroObject<'_>>(ObjectIdentifier::new(comp_stream_id, 0))
            .unwrap();
        let HayroObject::Stream(comp_s) = comp_obj else {
            panic!("expected compressed stream");
        };
        let decoded = flate_decompress_bounded(comp_s.raw_data().as_ref(), 64 * 1024).unwrap();
        assert_eq!(decoded, compressed_plain.as_bytes());
    }
}

fn run_poppler(tool: &str, args: &[&str]) -> String {
    let output = Command::new(tool)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("failed to invoke Poppler tool `{tool}`: {e}"));
    assert!(
        output.status.success(),
        "`{tool} {args:?}` failed (status {:?})\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

struct PdfFontRow {
    name: String,
    is_cid_truetype: bool,
    emb: String,
    sub: String,
    uni: String,
}

fn parse_pdffonts(output: &str) -> Vec<PdfFontRow> {
    output
        .lines()
        .skip(2)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let tokens: Vec<&str> = line.split_whitespace().collect();
            assert!(tokens.len() >= 7, "unexpected pdffonts line: {line:?}");
            let n = tokens.len();
            PdfFontRow {
                name: tokens[0].to_string(),
                is_cid_truetype: line.contains("CID TrueType"),
                emb: tokens[n - 5].to_string(),
                sub: tokens[n - 4].to_string(),
                uni: tokens[n - 3].to_string(),
            }
        })
        .collect()
}

fn has_iso_subset_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 7 && bytes[6] == b'+' && bytes[..6].iter().all(u8::is_ascii_uppercase)
}

fn font_file2_refs(doc: &HayroPdf) -> HashSet<ObjectIdentifier> {
    doc.objects()
        .into_iter()
        .filter_map(|obj| match obj {
            HayroObject::Dict(dict) => Some(dict),
            _ => None,
        })
        .filter(|d| {
            d.get::<HayroName<'_>>(b"Type")
                .is_some_and(|n| n.as_ref() == b"FontDescriptor")
        })
        .filter_map(|d| d.get_ref(b"FontFile2").map(ObjectIdentifier::from))
        .collect()
}

fn count_blue_ink(img: &image::RgbImage) -> usize {
    img.pixels()
        .filter(|p| {
            i16::from(p.0[2]) > 100
                && i16::from(p.0[2]) - i16::from(p.0[0]) > 45
                && i16::from(p.0[2]) - i16::from(p.0[1]) > 45
        })
        .count()
}

fn build_100page_scale_pdf() -> Vec<u8> {
    let mut doc = PdfDoc::new();
    let tree_id = doc.alloc_id().unwrap();
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .unwrap();

    // Shared Form XObject drawing a light decorative rule & header frame (non-translation font).
    let form_xobj_id = doc
        .add_object(PdfStream::compressed(
            PdfDict::from_iter([
                ("Type", PdfVal::name(b"XObject")),
                ("Subtype", PdfVal::name(b"Form")),
                (
                    "BBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 540.into(), 32.into()]),
                ),
                ("Resources", PdfVal::Dict(PdfDict::new())),
            ]),
            b"0.92 0.94 0.97 rg 0 0 540 32 re f 0.6 0.65 0.72 RG 1 w 0 0 540 32 re S\n",
        ))
        .unwrap();

    let mut kids = Vec::with_capacity(100);
    for page_idx in 0..100_usize {
        let page_num = page_idx + 1;
        let part1 = b"q 1 0 0 1 36 730 cm /Fm0 Do Q\n0.98 0.97 0.95 rg 36 600 540 110 re f\n";
        let part2 = format!(
            "0.1 0.1 0.1 rg BT /F1 12 Tf 1 0 0 1 48 670 Tm (Source page {page_num} original text) Tj ET\n"
        );
        let s1_id = doc
            .add_object(PdfStream::compressed(PdfDict::new(), part1))
            .unwrap();
        let s2_id = doc
            .add_object(PdfStream::compressed(PdfDict::new(), part2.as_bytes()))
            .unwrap();

        // Alternate indirect /Contents arrays and direct multi-stream /Contents arrays.
        let contents_val = if page_idx % 2 == 0 {
            let arr_id = doc
                .add_object(PdfVal::Array(vec![PdfVal::Ref(s1_id), PdfVal::Ref(s2_id)]))
                .unwrap();
            PdfVal::Ref(arr_id)
        } else {
            PdfVal::Array(vec![PdfVal::Ref(s1_id), PdfVal::Ref(s2_id)])
        };

        let resources = PdfDict::from_iter([
            (
                "Font",
                PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
            ),
            (
                "XObject",
                PdfVal::Dict(PdfDict::from_iter([("Fm0", PdfVal::Ref(form_xobj_id))])),
            ),
        ]);
        let page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(tree_id)),
                ("Contents", contents_val),
                ("Resources", PdfVal::Dict(resources)),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 612.into(), 792.into()]),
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
            ("Count", PdfVal::Int(100)),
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

#[test]
fn formal_100page_single_parse_and_subset_merge_scale_proof() {
    let dir = tempfile::tempdir().unwrap();
    let src_bytes = build_100page_scale_pdf();

    // Parse ONCE via PdfDocument::from_bytes.
    let doc = PdfDocument::from_bytes(src_bytes).unwrap();
    assert_eq!(doc.page_count(), 100);

    let latin_overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("en".to_string()),
        ..Default::default()
    });
    let arabic_overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("ar".to_string()),
        ..Default::default()
    });
    let cyrillic_overlay = PdfOverlay::new(OverlayOptions {
        text_color: TextColor::blue(),
        language: Some("ru".to_string()),
        ..Default::default()
    });

    let latin_vocab = [
        "quasar", "zephyr", "fjord", "glyph", "sphinx", "quartz", "vortex", "jigsaw", "waltz",
        "oxygen",
    ];
    let arabic_vocab = [
        "ترجمة",
        "مستند",
        "صفحة",
        "نصوص",
        "طباعة",
        "خطوط",
        "بيانات",
        "تخطيط",
        "جودة",
        "سرعة",
    ];
    let cyrillic_vocab = [
        "перевод",
        "страница",
        "шрифт",
        "документ",
        "строка",
        "текст",
        "проверка",
        "слияние",
        "масштаб",
        "качество",
    ];

    let mut single_pages = Vec::with_capacity(100);
    let mut expected_markers: Vec<String> = Vec::with_capacity(100);

    for page_idx in 0..100_usize {
        let page_num = page_idx + 1;
        let idx = doc.page_index(page_idx).unwrap();
        let (engine, text, align, marker) = match page_idx % 3 {
            0 => {
                let word = latin_vocab[(page_idx / 3) % latin_vocab.len()];
                let text = format!(
                    "Page {page_num} Latin {word}: Verified single-parse overlay scaling #{page_num}."
                );
                (
                    &latin_overlay,
                    text,
                    TextAlignment::Left,
                    format!("Latin {word}"),
                )
            }
            1 => {
                let word = arabic_vocab[(page_idx / 3) % arabic_vocab.len()];
                let text =
                    format!("صفحة {page_num} {word}: اختبار دمج الخطوط العربية لمئة صفحة بنجاح");
                (
                    &arabic_overlay,
                    text,
                    TextAlignment::Right,
                    word.to_string(),
                )
            }
            _ => {
                let word = cyrillic_vocab[(page_idx / 3) % cyrillic_vocab.len()];
                let text = format!(
                    "Страница {page_num} {word}: проверка объединения шрифтов на ста страницах."
                );
                (
                    &cyrillic_overlay,
                    text,
                    TextAlignment::Left,
                    word.to_string(),
                )
            }
        };

        let out_page = engine
            .apply_overlays_for_document(
                &doc,
                idx,
                &[TranslationOverlay::from_typed(
                    ValidRect::try_new(40.0, 90.0, 560.0, 170.0).unwrap(),
                    text,
                    14.0,
                    align,
                    LineStructure::Visual,
                )],
            )
            .unwrap();
        single_pages.push(out_page);
        expected_markers.push(marker);
    }

    let sum_single_bytes: usize = single_pages.iter().map(Vec::len).sum();
    let combined = combine_pdfs(&single_pages).unwrap();

    assert!(
        combined.len() * 3 < sum_single_bytes,
        "100-page merged PDF ({} bytes) was not dramatically smaller than sum of single pages ({sum_single_bytes} bytes)",
        combined.len()
    );

    let combined_path = dir.path().join("scale-100.pdf");
    std::fs::write(&combined_path, &combined).unwrap();
    let combined_str = combined_path.to_str().unwrap();

    let info = run_poppler("pdfinfo", &[combined_str]);
    assert!(
        info.lines()
            .any(|line| line.starts_with("Pages:") && line.trim().ends_with("100")),
        "pdfinfo did not report 100 pages:\n{info}"
    );

    let fonts_out = run_poppler("pdffonts", &[combined_str]);
    let rows = parse_pdffonts(&fonts_out);
    let cid_rows: Vec<&PdfFontRow> = rows.iter().filter(|r| r.is_cid_truetype).collect();
    assert_eq!(
        cid_rows.len(),
        2,
        "expected 100 Latin/Arabic/Cyrillic pages to collapse to 2 embedded CID TrueType subsets (1 NotoSerif + 1 NotoNaskhArabic):\n{fonts_out}"
    );
    let latin_rows = cid_rows
        .iter()
        .filter(|r| r.name.ends_with("+NotoSerif-Regular"))
        .count();
    let arabic_rows = cid_rows
        .iter()
        .filter(|r| r.name.ends_with("+NotoNaskhArabic-Regular"))
        .count();
    assert_eq!(
        latin_rows, 1,
        "expected exactly 1 merged NotoSerif-Regular subset:\n{fonts_out}"
    );
    assert_eq!(
        arabic_rows, 1,
        "expected exactly 1 merged NotoNaskhArabic-Regular subset:\n{fonts_out}"
    );
    for row in &cid_rows {
        assert!(
            has_iso_subset_prefix(&row.name)
                && row.emb == "yes"
                && row.sub == "yes"
                && row.uni == "yes",
            "unexpected pdffonts entry `{}`:\n{fonts_out}",
            row.name
        );
    }

    let parsed_combined = HayroPdf::new(Arc::new(combined.clone())).unwrap();
    assert_eq!(
        font_file2_refs(&parsed_combined).len(),
        2,
        "expected exactly 2 FontFile2 streams across all 100 merged pages"
    );

    // TextExtractor round-trip on sampled Latin, Arabic, and Cyrillic pages.
    let combined_doc = PdfDocument::from_bytes(combined).unwrap();
    assert_eq!(combined_doc.page_count(), 100);
    let extractor = TextExtractor::new(&combined_doc);
    for &sample_idx in &[0_usize, 1, 2, 49, 50, 99] {
        let blocks = extractor
            .extract_page_blocks(combined_doc.page_index(sample_idx).unwrap())
            .unwrap();
        let text: String = blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let page_num_str = (sample_idx + 1).to_string();
        assert!(
            text.contains(&page_num_str) && text.contains(&expected_markers[sample_idx]),
            "page {} TextExtractor round-trip missing {:?} / {page_num_str}: got {text:?}",
            sample_idx + 1,
            expected_markers[sample_idx]
        );
    }

    // Poppler pdftoppm rendering of pages 1, 50, and 100 + pixel-exact parity with unmerged pages.
    for &page_num in &[1_usize, 50, 100] {
        let page_str = page_num.to_string();
        let prefix = dir.path().join(format!("ppm-merged-p{page_num}"));
        run_poppler(
            "pdftoppm",
            &[
                "-png",
                "-cropbox",
                "-r",
                "144",
                "-f",
                &page_str,
                "-l",
                &page_str,
                combined_str,
                prefix.to_str().unwrap(),
            ],
        );
        let merged_png = [
            dir.path()
                .join(format!("ppm-merged-p{page_num}-{page_num:03}.png")),
            dir.path()
                .join(format!("ppm-merged-p{page_num}-{page_num:02}.png")),
            dir.path()
                .join(format!("ppm-merged-p{page_num}-{page_num}.png")),
        ]
        .into_iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| panic!("pdftoppm output missing for page {page_num}"));
        let merged_img = image::open(&merged_png).unwrap().to_rgb8();
        assert!(
            count_blue_ink(&merged_img) >= 200,
            "page {page_num} rendered too little translated blue ink"
        );

        let single_path = dir.path().join(format!("single-p{page_num}.pdf"));
        std::fs::write(&single_path, &single_pages[page_num - 1]).unwrap();
        let single_prefix = dir.path().join(format!("ppm-single-p{page_num}"));
        run_poppler(
            "pdftoppm",
            &[
                "-png",
                "-cropbox",
                "-r",
                "144",
                single_path.to_str().unwrap(),
                single_prefix.to_str().unwrap(),
            ],
        );
        let single_img = image::open(dir.path().join(format!("ppm-single-p{page_num}-1.png")))
            .unwrap()
            .to_rgb8();
        assert_eq!(
            merged_img.dimensions(),
            single_img.dimensions(),
            "page {page_num} merged vs single dimensions diverged"
        );
        assert_eq!(
            merged_img.as_raw(),
            single_img.as_raw(),
            "page {page_num} merged subset render diverged from unmerged single-page render"
        );
    }
}

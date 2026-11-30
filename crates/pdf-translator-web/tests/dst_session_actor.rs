#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::io;
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use futures::StreamExt;
use pdf_translator_core::{
    AppConfig, Error as CoreError, FontPackConfig, FontPackKind, Lang, NormalizedRgb, OtlpConfig,
    OtlpEndpoint, PageIndex, PdfDocument, TranslateFuture, Translator, TranslatorCacheIdentity,
    init_otlp_layer,
    pdf::writer::{PdfDict, PdfDoc, PdfStream, PdfVal},
    translator::TranslatorInfo,
};
use pdf_translator_web::page_store::{BoxFuture, MAX_STORED_PAGE_BYTES, StoreDir};
use pdf_translator_web::{
    AppState, AppStateOptions, CreateSessionError, ImageFormatTag, JobState, MAX_SESSIONS,
    OutputBudget, OutputReservation, PageFs, PageStore, PublishedFile, RealPageFs,
    RenderCacheError, RenderCacheHandle, RenderCacheKey, RenderCacheOutcome, RenderScale,
    SESSION_COMMAND_CAPACITY, SessionId, SessionSettings, SettingsUpdate, SourceBudget,
    StagedWrite, TranslatePageOutcome, build_router,
};
use tempfile::TempDir;
use tokio::sync::{Barrier, mpsc};
use tower::ServiceExt;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::prelude::*;

#[derive(Clone)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    const fn next_usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            (self.next_u64() as usize) % upper
        }
    }
}

fn parse_env_seed() -> Option<u64> {
    let raw = std::env::var("DST_SEED").ok()?;
    let cleaned: String = raw.trim().chars().filter(|&ch| ch != '_').collect();
    let parsed = cleaned
        .strip_prefix("0x")
        .or_else(|| cleaned.strip_prefix("0X"))
        .map_or_else(
            || cleaned.parse::<u64>(),
            |hex| u64::from_str_radix(hex, 16),
        );
    Some(parsed.unwrap_or_else(|err| panic!("invalid DST_SEED '{raw}': {err}")))
}

fn parse_env_trials() -> Option<usize> {
    let raw = std::env::var("DST_TRIALS").ok()?;
    let cleaned: String = raw.trim().chars().filter(|&ch| ch != '_').collect();
    let parsed = cleaned
        .parse::<usize>()
        .unwrap_or_else(|err| panic!("invalid DST_TRIALS '{raw}': {err}"));
    assert!(parsed > 0, "invalid DST_TRIALS '{raw}': must be >= 1");
    Some(parsed)
}

fn dst_seeds(default_base: u64, default_trials: usize) -> Vec<u64> {
    let env_seed = parse_env_seed();
    let env_trials = parse_env_trials();

    match (env_seed, env_trials) {
        (Some(seed), Some(trials)) => (0..trials)
            .map(|offset| seed.wrapping_add(offset as u64))
            .collect(),
        (Some(seed), None) => vec![seed],
        (None, Some(trials)) => (0..trials)
            .map(|offset| default_base.wrapping_add(offset as u64))
            .collect(),
        (None, None) => (0..default_trials)
            .map(|offset| default_base.wrapping_add(offset as u64))
            .collect(),
    }
}

fn synthetic_multipage_pdf(pages: usize) -> PdfDocument {
    let mut doc = PdfDoc::new();
    let pages_id = doc.alloc_id().expect("pages id");
    let font_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Font")),
            ("Subtype", PdfVal::name(b"Type1")),
            ("BaseFont", PdfVal::name(b"Helvetica")),
        ]))
        .expect("font");
    let resources_id = doc
        .add_object(PdfDict::from_iter([(
            "Font",
            PdfVal::Dict(PdfDict::from_iter([("F1", PdfVal::Ref(font_id))])),
        )]))
        .expect("resources");

    let mut kids = Vec::with_capacity(pages);
    for page_idx in 0..pages {
        let content = format!(
            "BT\n/F1 14 Tf\n1 0 0 1 40 240 Tm\n(Sample text on page {}) Tj\nET\n",
            page_idx + 1
        );
        let content_id = doc
            .add_object(PdfStream::new(PdfDict::new(), content.into_bytes()))
            .expect("content");
        let leaf_page_id = doc
            .add_object(PdfDict::from_iter([
                ("Type", PdfVal::name(b"Page")),
                ("Parent", PdfVal::Ref(pages_id)),
                ("Contents", PdfVal::Ref(content_id)),
                ("Resources", PdfVal::Ref(resources_id)),
                (
                    "MediaBox",
                    PdfVal::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
                ),
            ]))
            .expect("page");
        kids.push(PdfVal::Ref(leaf_page_id));
    }

    doc.insert_object(
        pages_id,
        PdfDict::from_iter([
            ("Type", PdfVal::name(b"Pages")),
            ("Kids", PdfVal::Array(kids)),
            (
                "Count",
                PdfVal::Int(i64::try_from(pages).expect("page count fits i64")),
            ),
        ]),
    );
    let catalog_id = doc
        .add_object(PdfDict::from_iter([
            ("Type", PdfVal::name(b"Catalog")),
            ("Pages", PdfVal::Ref(pages_id)),
        ]))
        .expect("catalog");
    doc.set_root(catalog_id);

    let bytes = doc.to_bytes().expect("synthetic PDF saves");
    PdfDocument::from_bytes(bytes).expect("synthetic PDF parses")
}

fn fixture_document() -> PdfDocument {
    PdfDocument::from_bytes(
        include_bytes!("../../pdf-translator-core/tests/fixtures/test.pdf").to_vec(),
    )
    .expect("fixture PDF parses")
}

fn memory_only_config() -> AppConfig {
    AppConfig {
        cache: pdf_translator_core::config::CacheConfig {
            memory_enabled: false,
            disk_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

struct SimulatedTranslator {
    seed: u64,
    calls: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    fail_percent: usize,
    fallback_percent: usize,
    delay_ms: u64,
}

impl SimulatedTranslator {
    const fn new(seed: u64, fail_percent: usize, fallback_percent: usize, delay_ms: u64) -> Self {
        Self {
            seed,
            calls: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            fail_percent,
            fallback_percent,
            delay_ms,
        }
    }

    fn max_observed_concurrency(&self) -> usize {
        self.max_in_flight.load(Ordering::Acquire)
    }
}

struct ActiveCallCounter<'a> {
    counter: &'a AtomicUsize,
}

impl Drop for ActiveCallCounter<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Translator for SimulatedTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo { name: "simulated" }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("simulated", "local", format!("seed-{}", self.seed))
    }

    fn translate<'a>(
        &'a self,
        text: &'a str,
        _source: &'a Lang,
        target: &'a Lang,
    ) -> TranslateFuture<'a> {
        Box::pin(async move {
            let call_num = self.calls.fetch_add(1, Ordering::AcqRel);
            let active = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
            let _active_guard = ActiveCallCounter {
                counter: &self.in_flight,
            };
            self.max_in_flight.fetch_max(active, Ordering::AcqRel);

            let mut rng =
                SplitMix64::new(self.seed ^ ((call_num as u64).wrapping_mul(0x9e37_79b9)));
            if self.delay_ms > 0 {
                let jitter = (rng.next_u64() % self.delay_ms).max(1);
                tokio::time::sleep(Duration::from_millis(jitter)).await;
            }

            let roll = rng.next_usize(100);
            if roll < self.fail_percent {
                return Err(CoreError::TranslationRequest(format!(
                    "simulated LLM failure #{call_num}"
                )));
            }
            if roll < self.fail_percent + self.fallback_percent {
                return Ok("Uncovered 💩 fallback".to_string());
            }

            Ok(format!("[{target}] {text}"))
        })
    }
}

struct PanickingTranslator {
    panic_on_text: Option<&'static str>,
}

impl Translator for PanickingTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo { name: "panicking" }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("panicking", "local", "panic-v1")
    }

    fn translate<'a>(
        &'a self,
        text: &'a str,
        _source: &'a Lang,
        _target: &'a Lang,
    ) -> TranslateFuture<'a> {
        Box::pin(async move {
            if self
                .panic_on_text
                .is_none_or(|needle| text.contains(needle))
            {
                panic!("injected translator panic for DST");
            }
            Ok(format!("ok: {text}"))
        })
    }
}

struct GatedTranslator {
    calls_tx: tokio::sync::watch::Sender<usize>,
    release_tx: tokio::sync::watch::Sender<bool>,
    calls: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
    output: String,
}

impl GatedTranslator {
    fn new(output: impl Into<String>) -> Self {
        let (calls_tx, _) = tokio::sync::watch::channel(0usize);
        let (release_tx, _) = tokio::sync::watch::channel(false);
        Self {
            calls_tx,
            release_tx,
            calls: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            output: output.into(),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::Acquire)
    }

    fn max_observed_concurrency(&self) -> usize {
        self.max_in_flight.load(Ordering::Acquire)
    }

    async fn wait_for_calls_gt(&self, threshold: usize) {
        let mut rx = self.calls_tx.subscribe();
        let _ = rx.wait_for(|count| *count > threshold).await;
    }

    fn open_gate(&self) {
        self.release_tx.send_replace(true);
    }

    fn close_gate(&self) {
        self.release_tx.send_replace(false);
    }
}

impl Translator for GatedTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo { name: "gated" }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("gated", "local", "deterministic")
    }

    fn translate<'a>(
        &'a self,
        _text: &'a str,
        _source: &'a Lang,
        _target: &'a Lang,
    ) -> TranslateFuture<'a> {
        Box::pin(async move {
            let active = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
            let _active_guard = ActiveCallCounter {
                counter: &self.in_flight,
            };
            self.max_in_flight.fetch_max(active, Ordering::AcqRel);
            let count = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
            self.calls_tx.send_replace(count);
            let mut rx = self.release_tx.subscribe();
            let _ = rx.wait_for(|open| *open).await;
            Ok(self.output.clone())
        })
    }
}

struct FaultPageFs {
    inner: RealPageFs,
    seed: u64,
    create_dir_fail_percent: usize,
    write_fail_percent: usize,
    publish_fail_percent: usize,
    read_fail_percent: usize,
    remove_fail_percent: usize,
    error_detail: &'static str,
    op_counter: AtomicUsize,
}

impl FaultPageFs {
    fn new(seed: u64, write_fail_percent: usize, publish_fail_percent: usize) -> Self {
        Self {
            inner: RealPageFs::new(),
            seed,
            create_dir_fail_percent: 0,
            write_fail_percent,
            publish_fail_percent,
            read_fail_percent: 0,
            remove_fail_percent: 0,
            error_detail: "/tmp/secret-session-path/page_0_v1.pdf: injected fault",
            op_counter: AtomicUsize::new(0),
        }
    }

    const fn with_read_fault(mut self, percent: usize) -> Self {
        self.read_fail_percent = percent;
        self
    }

    const fn with_create_dir_fault(mut self, percent: usize) -> Self {
        self.create_dir_fail_percent = percent;
        self
    }

    const fn with_remove_fault(mut self, percent: usize) -> Self {
        self.remove_fail_percent = percent;
        self
    }

    fn should_fail(&self, percent: usize) -> bool {
        if percent == 0 {
            return false;
        }
        if percent >= 100 {
            return true;
        }
        let op = self.op_counter.fetch_add(1, Ordering::AcqRel) as u64;
        let mut rng = SplitMix64::new(self.seed ^ op.wrapping_mul(0x517c_c1b7_2722_0a95));
        rng.next_usize(100) < percent
    }
}

impl PageFs for FaultPageFs {
    fn create_temp_dir(&self) -> BoxFuture<'_, io::Result<TempDir>> {
        let fail = self.should_fail(self.create_dir_fail_percent);
        let detail = self.error_detail;
        Box::pin(async move {
            if fail {
                return Err(io::Error::other(detail));
            }
            self.inner.create_temp_dir().await
        })
    }

    fn write_staged_file(
        &self,
        path: PathBuf,
        data: Vec<u8>,
        reservation: OutputReservation,
        dir: Arc<StoreDir>,
    ) -> BoxFuture<'_, io::Result<StagedWrite>> {
        let fail = self.should_fail(self.write_fail_percent);
        let detail = self.error_detail;
        Box::pin(async move {
            if fail {
                drop(reservation);
                drop(dir);
                return Err(io::Error::other(detail));
            }
            self.inner
                .write_staged_file(path, data, reservation, dir)
                .await
        })
    }

    fn publish_staged_file(
        &self,
        staged_path: PathBuf,
        published_path: PathBuf,
        reservation: OutputReservation,
        dir: Arc<StoreDir>,
    ) -> BoxFuture<'_, io::Result<PublishedFile>> {
        let fail = self.should_fail(self.publish_fail_percent);
        let detail = self.error_detail;
        Box::pin(async move {
            if fail {
                self.inner.spawn_unlink(staged_path, reservation, dir);
                return Err(io::Error::other(detail));
            }
            self.inner
                .publish_staged_file(staged_path, published_path, reservation, dir)
                .await
        })
    }

    fn read_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<Vec<u8>>> {
        let fail = self.should_fail(self.read_fail_percent);
        let detail = self.error_detail;
        Box::pin(async move {
            if fail {
                return Err(io::Error::other(detail));
            }
            self.inner.read_file(path).await
        })
    }

    fn remove_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<()>> {
        let fail = self.should_fail(self.remove_fail_percent);
        let detail = self.error_detail;
        Box::pin(async move {
            if fail {
                return Err(io::Error::other(detail));
            }
            self.inner.remove_file(path).await
        })
    }

    fn spawn_unlink(&self, path: PathBuf, reservation: OutputReservation, dir: Arc<StoreDir>) {
        self.inner.spawn_unlink(path, reservation, dir);
    }

    fn spawn_drop_dir(&self, dir: TempDir) {
        self.inner.spawn_drop_dir(dir);
    }

    fn drain_cleanups(&self) -> BoxFuture<'_, ()> {
        self.inner.drain_cleanups()
    }
}

async fn wait_sessions_quiescent(state: &Arc<AppState>, session_ids: &[SessionId]) {
    let waits = session_ids.iter().filter_map(|&sid| {
        state
            .get_session(sid)
            .map(|handle| async move { handle.wait_quiescent().await })
    });
    let _ = futures::future::join_all(waits).await;
}

async fn assert_quiescent_invariants(
    state: &Arc<AppState>,
    session_ids: &[SessionId],
    expected_source_bytes: usize,
    seed: u64,
) {
    state.drain_cleanups().await;

    let mut live_sessions = 0usize;
    let mut live_output_bytes = 0usize;

    for &sid in session_ids {
        let Some(handle) = state.get_session(sid) else {
            continue;
        };
        live_sessions += 1;
        let diag = handle
            .diagnostics()
            .await
            .expect("live session answers diagnostics");
        assert_eq!(
            diag.active_waiters, 0,
            "seed {seed}: session {sid} leaked interactive/batch waiters"
        );
        assert_eq!(
            diag.in_flight_pages, 0,
            "seed {seed}: session {sid} leaked in-flight page claims"
        );

        let mut expected_files = BTreeSet::new();
        for (page, version, bytes) in &diag.stored_pages {
            live_output_bytes += *bytes;
            expected_files.insert(format!("page_{page}_v{version}.pdf"));
        }

        let actual_files: BTreeSet<String> = std::fs::read_dir(&diag.dir_path)
            .expect("session temp dir readable")
            .map(|entry| {
                entry
                    .expect("dir entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            actual_files, expected_files,
            "seed {seed}: session {sid} has orphaned temp or stale page files on disk"
        );
    }

    assert_eq!(
        state.active_session_count(),
        live_sessions,
        "seed {seed}: active session count mismatch"
    );
    assert_eq!(
        state.session_slots().active(),
        live_sessions,
        "seed {seed}: session slot count mismatch"
    );
    assert_eq!(
        state.source_budget().retained(),
        live_sessions * expected_source_bytes,
        "seed {seed}: SourceBudget drifted from live sessions"
    );
    assert_eq!(
        state.output_budget().retained(),
        live_output_bytes,
        "seed {seed}: OutputBudget drifted from live stored pages"
    );
}

#[tokio::test(start_paused = true)]
async fn dst_seeded_session_actor_interleavings_and_cancellation() {
    let doc = synthetic_multipage_pdf(3);
    let doc_bytes_len = doc.bytes().len();

    for (trial_idx, seed) in dst_seeds(1, 6).into_iter().enumerate() {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0x1337_cafe));
        let translate_cap = 2;
        let translator = Arc::new(SimulatedTranslator::new(seed, 12, 8, 25));
        let fault_fs = Arc::new(FaultPageFs::new(seed ^ 0x55aa, 10, 10).with_read_fault(10));
        let max_output_bytes = if trial_idx % 2 == 1 {
            24 * 1024
        } else {
            64 * 1024 * 1024
        };

        let state = Arc::new(
            AppState::with_config_and_options(
                memory_only_config(),
                AppStateOptions {
                    max_sessions: 4,
                    max_source_bytes: doc_bytes_len * 4,
                    max_output_bytes,
                    translate_concurrency: translate_cap,
                    render_concurrency: 2,
                    session_idle_limit: Duration::from_secs(30),
                    page_fs: fault_fs,
                    translator: Some(translator.clone()),
                    ..AppStateOptions::default()
                },
            )
            .expect("DST state"),
        );

        let sid_a = state
            .create_session(doc.clone(), "alpha.pdf".to_string())
            .await
            .expect("session a");
        let sid_b = state
            .create_session(doc.clone(), "beta.pdf".to_string())
            .await
            .expect("session b");
        let session_ids = vec![sid_a, sid_b];
        let router = build_router(Arc::clone(&state), None);

        let mut tasks = tokio::task::JoinSet::new();
        for _step in 0..48 {
            let sid = session_ids[rng.next_usize(session_ids.len())];
            let op = rng.next_usize(9);
            match op {
                0 | 1 => {
                    let page_idx = rng.next_usize(3);
                    let force = rng.next_usize(4) == 0;
                    let cancel_after_ms = (rng.next_usize(2) == 0).then(|| rng.next_u64() % 12 + 1);
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        let Some(session) = state.get_session(sid) else {
                            return;
                        };
                        let page = session.page_index(page_idx).expect("valid page");
                        if let Some(delay) = cancel_after_ms {
                            let _ = tokio::time::timeout(
                                Duration::from_millis(delay),
                                session.translate_page(page, force),
                            )
                            .await;
                        } else {
                            let _ = session.translate_page(page, force).await;
                        }
                    });
                }
                2 => {
                    let page_idx = rng.next_usize(3);
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        if let Some(session) = state.get_session(sid) {
                            let page = session.page_index(page_idx).expect("valid page");
                            let _ = session.prefetch_page(page);
                        }
                    });
                }
                3 => {
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        let Some(session) = state.get_session(sid) else {
                            return;
                        };
                        if session.start_batch().await.is_ok()
                            && let Ok((mut rx, _)) = session.subscribe_batch().await
                        {
                            loop {
                                let current = rx.borrow_and_update().clone();
                                if current.is_terminal() {
                                    assert!(
                                        !matches!(current, JobState::Running { .. }),
                                        "seed {seed}: terminal state cannot be Running"
                                    );
                                    break;
                                }
                                if rx.changed().await.is_err() {
                                    break;
                                }
                            }
                        }
                    });
                }
                4 => {
                    let target = ["en", "fr", "de"][rng.next_usize(3)];
                    let color = [
                        NormalizedRgb::DARK_RED,
                        NormalizedRgb::BLUE,
                        NormalizedRgb::BLACK,
                    ][rng.next_usize(3)];
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        if let Some(session) = state.get_session(sid) {
                            let _ = session
                                .update_settings(SettingsUpdate {
                                    source_lang: None,
                                    target_lang: Some(Lang::new(target)),
                                    text_color: Some(color),
                                })
                                .await;
                        }
                    });
                }
                5 => {
                    let page_idx = rng.next_usize(3);
                    let router = router.clone();
                    tasks.spawn(async move {
                        let req = Request::builder()
                            .method("GET")
                            .uri(format!("/api/page/{sid}/{page_idx}?translated=1"))
                            .header(header::ACCEPT, "image/png")
                            .header("dpr", "1")
                            .body(Body::empty())
                            .unwrap();
                        let resp = router.oneshot(req).await.unwrap();
                        assert!(
                            matches!(
                                resp.status(),
                                StatusCode::OK
                                    | StatusCode::NOT_FOUND
                                    | StatusCode::CONFLICT
                                    | StatusCode::INTERNAL_SERVER_ERROR
                            ),
                            "seed {seed}: unexpected page image status {}",
                            resp.status()
                        );
                    });
                }
                6 => {
                    let router = router.clone();
                    tasks.spawn(async move {
                        let req = Request::builder()
                            .method("GET")
                            .uri(format!("/api/download/{sid}"))
                            .body(Body::empty())
                            .unwrap();
                        let resp = router.oneshot(req).await.unwrap();
                        if resp.status() == StatusCode::OK {
                            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
                                .await
                                .unwrap();
                            let combined = PdfDocument::from_bytes(bytes.to_vec())
                                .expect("downloaded PDF must be valid");
                            assert_eq!(
                                combined.page_count(),
                                3,
                                "seed {seed}: downloaded PDF must contain every page"
                            );
                        } else {
                            assert!(matches!(
                                resp.status(),
                                StatusCode::BAD_REQUEST
                                    | StatusCode::CONFLICT
                                    | StatusCode::NOT_FOUND
                                    | StatusCode::INTERNAL_SERVER_ERROR
                            ));
                        }
                    });
                }
                7 => {
                    tokio::time::advance(Duration::from_millis(5)).await;
                    state.cleanup_old_sessions().await;
                }
                _ => {
                    let page_idx = rng.next_usize(3);
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        let Some(session) = state.get_session(sid) else {
                            return;
                        };
                        let page = session.page_index(page_idx).expect("valid page");
                        let _ = tokio::join!(
                            session.translate_page(page, false),
                            session.translate_page(page, false),
                        );
                    });
                }
            }
            tokio::time::advance(Duration::from_millis(2)).await;
        }

        while let Some(res) = tasks.join_next().await {
            res.expect("DST task must not panic");
        }

        wait_sessions_quiescent(&state, &session_ids).await;

        assert!(
            translator.max_observed_concurrency() <= translate_cap,
            "seed {seed}: observed {} concurrent LLM calls, exceeding semaphore cap {translate_cap}",
            translator.max_observed_concurrency()
        );
        assert_quiescent_invariants(&state, &session_ids, doc_bytes_len, seed).await;

        tokio::time::advance(Duration::from_secs(35)).await;
        state.cleanup_old_sessions().await;
        state.drain_cleanups().await;

        assert_eq!(
            state.active_session_count(),
            0,
            "seed {seed}: idle sessions failed to evict"
        );
        assert_eq!(state.session_slots().active(), 0);
        assert_eq!(state.source_budget().retained(), 0);
        assert_eq!(state.output_budget().retained(), 0);

        state.shutdown().await;
    }
}

#[tokio::test]
async fn dst_tight_output_budget_triggers_storage_limit_and_recovers() {
    let doc = synthetic_multipage_pdf(2);
    let translator = Arc::new(SimulatedTranslator::new(99, 0, 0, 0));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                max_output_bytes: 512,
                translator: Some(translator),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );

    let sid = state
        .create_session(doc, "tight.pdf".to_string())
        .await
        .expect("session");
    let session = state.get_session(sid).expect("session");
    let page0 = session.page_index(0).expect("page 0");

    let outcome = session.translate_page(page0, false).await.expect("outcome");
    match outcome {
        TranslatePageOutcome::Failed {
            message,
            previous_version,
        } => {
            assert!(
                message.contains("storage limit"),
                "expected storage limit error, got: {message}"
            );
            assert_eq!(previous_version, None);
        }
        TranslatePageOutcome::Published { .. } => {
            panic!("tiny 512-byte output budget must trigger StageError::StorageLimit")
        }
    }

    assert_quiescent_invariants(&state, &[sid], session.document().bytes().len(), 99).await;
    assert_eq!(state.output_budget().retained(), 0);
    state.shutdown().await;
}

#[tokio::test]
async fn dst_panicking_translator_guards_release_claims_and_fail_batch() {
    let doc = synthetic_multipage_pdf(2);
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(Arc::new(PanickingTranslator {
                    panic_on_text: None,
                })),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );

    let sid = state
        .create_session(doc, "panic.pdf".to_string())
        .await
        .expect("session");
    let session = state.get_session(sid).expect("session");
    let page0 = session.page_index(0).expect("page 0");

    let outcome = session
        .translate_page(page0, false)
        .await
        .expect("worker panic must surface Failed, not hang");
    assert!(matches!(outcome, TranslatePageOutcome::Failed { .. }));

    session.start_batch().await.expect("start batch");
    let (mut rx, _) = session.subscribe_batch().await.expect("subscribe batch");
    let final_state = rx
        .wait_for(JobState::is_terminal)
        .await
        .expect("batch terminal")
        .clone();
    assert!(
        matches!(final_state, JobState::Failed { .. }),
        "panicking page worker must mark batch Failed, got {final_state:?}"
    );

    session.wait_quiescent().await;
    assert_quiescent_invariants(&state, &[sid], session.document().bytes().len(), 0).await;
    state.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn dst_command_queue_saturation_preserves_drop_waiter_priority() {
    let doc = synthetic_multipage_pdf(4);
    let gated = Arc::new(GatedTranslator::new("Saturated output"));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                session_command_capacity: 4,
                translator: Some(gated.clone()),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );

    let sid = state
        .create_session(doc, "saturated.pdf".to_string())
        .await
        .expect("session");
    let session = state.get_session(sid).expect("session");
    let page0 = session.page_index(0).expect("page 0");

    let s_waiter = session.clone();
    let waiter = tokio::spawn(async move { s_waiter.translate_page(page0, false).await });
    gated.wait_for_calls_gt(0).await;

    // Flood external queue past capacity with prefetch + diagnostics calls while dropping waiter.
    for idx in 0..32 {
        let p = session.page_index(idx % 4).expect("valid page");
        assert!(session.prefetch_page(p));
    }
    let mut flood_tasks = tokio::task::JoinSet::new();
    for _ in 0..16 {
        let s = session.clone();
        flood_tasks.spawn(async move { s.view_snapshot(page0).await });
    }

    waiter.abort();
    let _ = waiter.await;
    while let Some(res) = flood_tasks.join_next().await {
        assert!(res.expect("snapshot task").is_some());
    }

    gated.open_gate();
    session.wait_quiescent().await;
    const { assert!(SESSION_COMMAND_CAPACITY >= 64) };
    assert_quiescent_invariants(&state, &[sid], session.document().bytes().len(), 0).await;
    state.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn dst_abort_mid_flight_then_immediate_retry_succeeds_and_session_evicts() {
    let doc = fixture_document();
    let doc_len = doc.bytes().len();
    let gated = Arc::new(GatedTranslator::new("Translated text"));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                session_idle_limit: Duration::from_secs(10),
                translator: Some(gated.clone()),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );

    let sid = state
        .create_session(doc.clone(), "abort.pdf".to_string())
        .await
        .expect("session");
    let router = build_router(Arc::clone(&state), None);

    {
        let before = gated.call_count();
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/translate/{sid}/1"))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::empty())
            .unwrap();
        let router_clone = router.clone();
        let handle = tokio::spawn(async move { router_clone.oneshot(req).await });
        gated.wait_for_calls_gt(before).await;
        handle.abort();
        let _ = handle.await;
    }

    let session = state.get_session(sid).expect("session still active");
    session.wait_quiescent().await;

    let diag = session.diagnostics().await.expect("diagnostics");
    assert_eq!(diag.in_flight_pages, 0);
    assert_eq!(diag.active_waiters, 0);

    let before_retry = gated.call_count();
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/translate/{sid}/1"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::empty())
        .unwrap();
    let retry_task = tokio::spawn(async move { router.oneshot(req).await.unwrap() });
    gated.wait_for_calls_gt(before_retry).await;
    gated.open_gate();
    let response = retry_task.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = String::from_utf8(
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(body.contains("translated=1&amp;version=1"));

    gated.close_gate();
    let before_abandoned = gated.call_count();
    let sid2 = state
        .create_session(doc, "abandoned.pdf".to_string())
        .await
        .expect("session 2");
    let session2 = state.get_session(sid2).expect("session 2");
    let page0 = session2.page_index(0).expect("page 0");
    let s2_task = session2.clone();
    let abandoned = tokio::spawn(async move { s2_task.translate_page(page0, false).await });
    gated.wait_for_calls_gt(before_abandoned).await;
    abandoned.abort();
    let _ = abandoned.await;
    session2.wait_quiescent().await;

    assert_eq!(state.source_budget().retained(), doc_len * 2);
    tokio::time::advance(Duration::from_secs(15)).await;
    state.cleanup_old_sessions().await;
    state.drain_cleanups().await;

    assert_eq!(state.active_session_count(), 0);
    assert_eq!(state.session_slots().active(), 0);
    assert_eq!(state.source_budget().retained(), 0);
    assert_eq!(state.output_budget().retained(), 0);
}

#[tokio::test(start_paused = true)]
async fn dst_coalescing_and_concurrent_batch_fanout() {
    let doc = synthetic_multipage_pdf(1);
    let gated = Arc::new(GatedTranslator::new("Coalesced output"));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(gated.clone()),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );

    let sid = state
        .create_session(doc, "coalesce.pdf".to_string())
        .await
        .expect("session");
    let session = state.get_session(sid).expect("session");
    let page0 = session.page_index(0).expect("page 0");

    let s1 = session.clone();
    let s2 = session.clone();
    let s3 = session.clone();
    let barrier = Arc::new(Barrier::new(4));

    let b1 = Arc::clone(&barrier);
    let t1 = tokio::spawn(async move {
        b1.wait().await;
        s1.translate_page(page0, false).await
    });
    let b2 = Arc::clone(&barrier);
    let t2 = tokio::spawn(async move {
        b2.wait().await;
        s2.translate_page(page0, false).await
    });
    let b3 = Arc::clone(&barrier);
    let t3 = tokio::spawn(async move {
        b3.wait().await;
        s3.translate_page(page0, false).await
    });

    barrier.wait().await;
    gated.wait_for_calls_gt(0).await;

    session.start_batch().await.expect("start batch");
    let (mut batch_rx, _) = session.subscribe_batch().await.expect("subscribe batch");

    gated.open_gate();

    let (r1, r2, r3) = tokio::join!(t1, t2, t3);
    for result in [r1.unwrap(), r2.unwrap(), r3.unwrap()] {
        assert!(matches!(
            result,
            Ok(TranslatePageOutcome::Published { version, .. }) if version == NonZeroU64::MIN
        ));
    }

    let final_batch = batch_rx
        .wait_for(JobState::is_terminal)
        .await
        .expect("batch terminal")
        .clone();
    assert_eq!(
        final_batch,
        JobState::Succeeded {
            completed: 1,
            total: 1
        }
    );
    assert_eq!(gated.call_count(), 1);
    state.shutdown().await;

    // Verify multi-page batch runs pages concurrently up to translate_concurrency.
    let doc4 = synthetic_multipage_pdf(4);
    let gated4 = Arc::new(GatedTranslator::new("Parallel batch output"));
    let state4 = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translate_concurrency: 4,
                translator: Some(gated4.clone()),
                ..AppStateOptions::default()
            },
        )
        .expect("state4"),
    );
    let sid4 = state4
        .create_session(doc4, "parallel-batch.pdf".to_string())
        .await
        .expect("session4");
    let session4 = state4.get_session(sid4).expect("session4");
    session4.start_batch().await.expect("start batch4");
    let (mut rx4, _) = session4.subscribe_batch().await.expect("subscribe batch4");

    gated4.wait_for_calls_gt(3).await;
    assert_eq!(
        gated4.max_observed_concurrency(),
        4,
        "4-page batch with translate_concurrency=4 must fan out all 4 pages concurrently"
    );
    gated4.open_gate();
    let done4 = rx4
        .wait_for(JobState::is_terminal)
        .await
        .expect("batch4 terminal")
        .clone();
    assert_eq!(
        done4,
        JobState::Succeeded {
            completed: 4,
            total: 4
        }
    );
    state4.shutdown().await;
}

async fn sync_render_cache_barrier(cache: &RenderCacheHandle) {
    let probe_key = RenderCacheKey::Original {
        session_id: SessionId::new(),
        page: PageIndex::new(u16::MAX),
        format: ImageFormatTag::Png,
        scale: RenderScale::Standard1x,
    };
    let outcome = cache
        .get_or_render(probe_key, || async { Ok(Bytes::from_static(b"b")) })
        .await
        .expect("render cache barrier");
    assert_eq!(outcome.into_bytes(), Bytes::from_static(b"b"));
}

#[tokio::test(flavor = "current_thread")]
async fn dst_render_cache_singleflight_coalescing_and_leader_cancel() {
    let cache = RenderCacheHandle::spawn(1024 * 1024);
    let key = RenderCacheKey::Original {
        session_id: SessionId::new(),
        page: PageIndex::new(0),
        format: ImageFormatTag::Png,
        scale: RenderScale::Standard1x,
    };

    let render_calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let leader_cache = cache.clone();
    let leader_key = key.clone();
    let leader_calls = Arc::clone(&render_calls);
    let leader_started = Arc::clone(&started);
    let leader_release = Arc::clone(&release);
    let leader = tokio::spawn(async move {
        leader_cache
            .get_or_render(leader_key, || {
                let render_calls = Arc::clone(&leader_calls);
                let started = Arc::clone(&leader_started);
                let release = Arc::clone(&leader_release);
                async move {
                    render_calls.fetch_add(1, Ordering::AcqRel);
                    started.notify_one();
                    release.notified().await;
                    Ok(Bytes::from_static(b"png-bytes"))
                }
            })
            .await
    });

    started.notified().await;

    let mut followers = Vec::new();
    for _ in 0..7 {
        let follower_cache = cache.clone();
        let follower_key = key.clone();
        let follower_calls = Arc::clone(&render_calls);
        let mut fut = Box::pin(async move {
            follower_cache
                .get_or_render(follower_key, || {
                    let render_calls = Arc::clone(&follower_calls);
                    async move {
                        render_calls.fetch_add(1, Ordering::AcqRel);
                        Ok(Bytes::from_static(b"unexpected-follower-render"))
                    }
                })
                .await
        });
        assert!(poll_once(fut.as_mut()).is_pending());
        followers.push(fut);
    }

    // Drain the actor's FIFO queue past all 7 LookupOrClaim commands so every
    // follower receives LookupReply::Coalesced before the leader finishes.
    sync_render_cache_barrier(&cache).await;
    for fut in &mut followers {
        assert!(poll_once(fut.as_mut()).is_pending());
    }
    release.notify_waiters();

    let leader_outcome = leader.await.unwrap().expect("leader renders");
    assert!(matches!(
        leader_outcome,
        RenderCacheOutcome::Rendered(ref bytes) if bytes == &Bytes::from_static(b"png-bytes")
    ));

    let mut coalesced_count = 0usize;
    for fut in followers {
        match fut.await.expect("follower coalesces") {
            RenderCacheOutcome::Coalesced(bytes) => {
                assert_eq!(bytes, Bytes::from_static(b"png-bytes"));
                coalesced_count += 1;
            }
            other => panic!("expected Coalesced follower outcome, got {other:?}"),
        }
    }
    assert_eq!(render_calls.load(Ordering::Acquire), 1);
    assert_eq!(coalesced_count, 7);

    // Leader abort wakes coalesced follower so follower becomes new leader and succeeds.
    let key2 = RenderCacheKey::Original {
        session_id: SessionId::new(),
        page: PageIndex::new(1),
        format: ImageFormatTag::Png,
        scale: RenderScale::HiDpi2x,
    };
    let leader_entered = Arc::new(tokio::sync::Notify::new());
    let first_call = Arc::new(AtomicBool::new(true));

    let c1 = cache.clone();
    let k1 = key2.clone();
    let entered1 = Arc::clone(&leader_entered);
    let leader = tokio::spawn(async move {
        c1.get_or_render(k1, || {
            let entered = Arc::clone(&entered1);
            async move {
                entered.notify_one();
                std::future::pending::<Result<Bytes, RenderCacheError>>().await
            }
        })
        .await
    });

    leader_entered.notified().await;

    let c2 = cache.clone();
    let k2 = key2.clone();
    let fc = Arc::clone(&first_call);
    let mut follower_fut = Box::pin(async move {
        c2.get_or_render(k2, || {
            let fc = Arc::clone(&fc);
            async move {
                fc.store(false, Ordering::Release);
                Ok(Bytes::from_static(b"recovered-after-abort"))
            }
        })
        .await
    });

    assert!(poll_once(follower_fut.as_mut()).is_pending());
    sync_render_cache_barrier(&cache).await;
    assert!(poll_once(follower_fut.as_mut()).is_pending());

    leader.abort();
    let _ = leader.await;

    let recovered = follower_fut.await.expect("follower recovers");
    assert!(matches!(
        recovered,
        RenderCacheOutcome::Rendered(ref bytes) if bytes == &Bytes::from_static(b"recovered-after-abort")
    ));
    assert!(!first_call.load(Ordering::Acquire));

    // HTTP render_semaphore contention check across concurrent requests.
    let doc = synthetic_multipage_pdf(2);
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                render_concurrency: 1,
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );
    let sid = state
        .create_session(doc, "render.pdf".to_string())
        .await
        .expect("session");
    let router = build_router(Arc::clone(&state), None);
    let mut http_tasks = tokio::task::JoinSet::new();
    for i in 0..6 {
        let router = router.clone();
        let page = i % 2;
        http_tasks.spawn(async move {
            let req = Request::builder()
                .method("GET")
                .uri(format!("/api/page/{sid}/{page}"))
                .header(header::ACCEPT, "image/png")
                .header("dpr", "1")
                .body(Body::empty())
                .unwrap();
            let resp = router.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        });
    }
    while let Some(res) = http_tasks.join_next().await {
        res.expect("render request");
    }

    cache.shutdown().await;
    state.shutdown().await;
}

#[tokio::test]
async fn dst_sse_disconnect_mid_stream_keeps_session_healthy() {
    let doc = synthetic_multipage_pdf(2);
    let gated = Arc::new(GatedTranslator::new("SSE disconnect output"));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(gated.clone()),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );
    let router = build_router(Arc::clone(&state), None);
    let sid = state
        .create_session(doc, "sse-drop.pdf".to_string())
        .await
        .expect("session");

    let start = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate-all/{sid}/start"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start.status(), StatusCode::ACCEPTED);
    gated.wait_for_calls_gt(0).await;

    {
        let sse = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/translate-all/{sid}/stream"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse.status(), StatusCode::OK);
        let mut data_stream = sse.into_body().into_data_stream();
        let first_chunk = data_stream
            .next()
            .await
            .expect("initial SSE event")
            .unwrap();
        assert!(!first_chunk.is_empty());
        // Drop SSE stream mid-flight while batch is still blocked on the translator gate.
    }

    gated.open_gate();
    let session = state.get_session(sid).expect("session alive");
    session.wait_quiescent().await;

    let (rx, _) = session
        .subscribe_batch()
        .await
        .expect("batch still visible");
    assert_eq!(
        *rx.borrow(),
        JobState::Succeeded {
            completed: 2,
            total: 2
        }
    );
    assert_quiescent_invariants(&state, &[sid], session.document().bytes().len(), 0).await;
    state.shutdown().await;
}

#[tokio::test]
async fn dst_fallback_original_outcome_is_not_stored_and_returns_retryable_error() {
    let doc = synthetic_multipage_pdf(1);
    let translator = Arc::new(SimulatedTranslator::new(42, 0, 100, 0));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(translator),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );

    let sid = state
        .create_session(doc, "fallback.pdf".to_string())
        .await
        .expect("session");
    let router = build_router(Arc::clone(&state), None);

    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/translate/{sid}/1"))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(html.contains("Translation failed:"));
    assert!(!html.contains("translated=1&amp;version="));

    let session = state.get_session(sid).expect("session");
    let page0 = session.page_index(0).expect("page 0");
    assert!(session.page_snapshot(page0).await.unwrap().is_none());
    assert_eq!(state.output_budget().retained(), 0);

    state.shutdown().await;
}

#[tokio::test]
async fn dst_page_store_linear_typestate_budgets_and_fault_fs() {
    let fs = Arc::new(RealPageFs::new());
    let budget = Arc::new(OutputBudget::new(1024));
    let mut store = PageStore::with_fs(fs.clone()).await.expect("store");
    let page0 = PageIndex::new(0);

    let v1_staged = store
        .allocate_slot(page0)
        .stage(&budget, b"v1".to_vec())
        .await
        .expect("stage v1");
    let v1 = store.commit(v1_staged).await.expect("commit v1");
    assert_eq!(v1.version().get(), 1);
    assert_eq!(budget.retained(), 2);

    let v2_staged = store
        .allocate_slot(page0)
        .stage(&budget, b"v2-bytes".to_vec())
        .await
        .expect("stage v2");
    let v2 = store.commit(v2_staged).await.expect("commit v2");
    assert_eq!(v2.version().get(), 2);
    assert_ne!(v1.path(), v2.path());
    assert_eq!(fs.read_file(v1.path().to_path_buf()).await.unwrap(), b"v1");
    assert_eq!(
        fs.read_file(v2.path().to_path_buf()).await.unwrap(),
        b"v2-bytes"
    );
    assert_eq!(budget.retained(), 10);

    store.clear();
    assert!(store.is_empty());
    assert_eq!(std::fs::read(v1.path()).unwrap(), b"v1");

    let v3_staged = store
        .allocate_slot(page0)
        .stage(&budget, b"v3".to_vec())
        .await
        .expect("stage v3");
    let v3 = store.commit(v3_staged).await.expect("commit v3");
    assert_eq!(v3.version().get(), 3);
    assert_eq!(store.version(page0), NonZeroU64::new(3));

    let discarded = store
        .allocate_slot(page0)
        .stage(&budget, b"discard-me".to_vec())
        .await
        .expect("stage discard");
    assert_eq!(budget.retained(), 22);
    discarded.discard().await;
    assert_eq!(budget.retained(), 12);

    let other_store = PageStore::with_fs(fs.clone()).await.expect("other store");
    let foreign = other_store
        .allocate_slot(page0)
        .stage(&budget, b"foreign".to_vec())
        .await
        .expect("stage foreign");
    assert!(store.prepare_commit(foreign).is_err());

    let tight_out = Arc::new(OutputBudget::new(4));
    let res = tight_out.reserve(3).expect("fits");
    assert!(tight_out.reserve(2).is_none());
    drop(res);
    assert!(tight_out.reserve(4).is_some());

    let tight_src = Arc::new(SourceBudget::new(8));
    let sres = tight_src.reserve(6).expect("fits");
    assert!(tight_src.reserve(3).is_none());
    drop(sres);
    assert_eq!(tight_src.retained(), 0);

    // FaultPageFs create_temp_dir and remove_file faults.
    let dir_fault = Arc::new(FaultPageFs::new(1, 0, 0).with_create_dir_fault(100));
    assert!(PageStore::with_fs(dir_fault).await.is_err());

    let rm_fault = Arc::new(FaultPageFs::new(2, 0, 0).with_remove_fault(100));
    let rm_budget = Arc::new(OutputBudget::new(1024));
    let rm_store = PageStore::with_fs(rm_fault.clone())
        .await
        .expect("rm store");
    let staged_rm = rm_store
        .allocate_slot(page0)
        .stage(&rm_budget, b"retained".to_vec())
        .await
        .expect("stage");
    staged_rm.discard().await;
    // Failed unlink must retain budget rather than releasing bytes still on disk.
    assert_eq!(rm_budget.retained(), 8);
    drop(rm_store);
    rm_fault.drain_cleanups().await;

    const { assert!(MAX_STORED_PAGE_BYTES >= 64 * 1024 * 1024) };

    drop(v1);
    drop(v2);
    drop(v3);
    drop(store);
    drop(other_store);
    fs.drain_cleanups().await;
    assert_eq!(budget.retained(), 0);
}

async fn send_request(
    router: Router<()>,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
) -> axum::response::Response {
    let mut builder = Request::builder().method(method).uri(uri);
    for &(name, value) in headers {
        builder = builder.header(name, value);
    }
    router
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

fn build_multipart_pdf_body(boundary: &str, filename: &str, pdf_bytes: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: application/pdf\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(pdf_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    body
}

#[tokio::test]
async fn http_security_csrf_traversal_upload_bomb_headers_and_error_sanitization() {
    let state = Arc::new(AppState::with_config(memory_only_config()).expect("state"));
    let app = || build_router(Arc::clone(&state), None);

    // CSRF origin smuggling & multi-header attacks.
    let forbidden_cases: &[&[(&str, &str)]] = &[
        &[
            ("origin", "https://evil.example"),
            ("host", "localhost:3000"),
        ],
        &[
            ("origin", "http://evil.com@localhost:3000"),
            ("host", "localhost:3000"),
        ],
        &[
            ("origin", "javascript://localhost:3000"),
            ("host", "localhost:3000"),
        ],
        &[
            ("origin", "http://localhost:3000/"),
            ("host", "localhost:3000"),
        ],
        &[
            ("origin", "http://localhost:3000/path"),
            ("host", "localhost:3000"),
        ],
        &[("origin", "http://localhost:0"), ("host", "localhost:0")],
        &[("origin", "null"), ("host", "localhost:3000")],
        &[
            ("origin", "http://localhost:3000"),
            ("origin", "https://evil.example"),
            ("host", "localhost:3000"),
        ],
        &[
            ("origin", "http://localhost:3000"),
            ("host", "localhost:3000"),
            ("host", "evil.example"),
        ],
        &[
            ("origin", "http://localhost:3000"),
            ("host", "localhost:3000"),
            ("sec-fetch-site", "cross-site"),
        ],
        &[
            ("origin", "http://localhost:3000"),
            ("host", "localhost:3000"),
            ("sec-fetch-site", "same-site"),
        ],
        &[
            ("sec-fetch-site", "same-origin"),
            ("sec-fetch-site", "cross-site"),
        ],
    ];
    for headers in forbidden_cases {
        let resp = send_request(app(), "POST", "/api/upload", headers).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected 403 for headers {headers:?}"
        );
    }

    for allowed_headers in [
        &[
            ("origin", "http://localhost:3000"),
            ("host", "localhost:3000"),
            ("sec-fetch-site", "same-origin"),
        ][..],
        &[
            ("origin", "http://[::1]:3000"),
            ("host", "[::1]:3000"),
            ("sec-fetch-site", "none"),
        ][..],
        &[("host", "localhost:3000")][..],
    ] {
        let resp = send_request(app(), "POST", "/api/upload", allowed_headers).await;
        assert_ne!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected non-403 for {allowed_headers:?}"
        );
    }

    // Defensive security headers on HTML responses.
    let root_resp = send_request(app(), "GET", "/", &[]).await;
    assert_eq!(root_resp.status(), StatusCode::OK);
    assert_eq!(
        root_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap(),
        "nosniff"
    );
    assert_eq!(
        root_resp.headers().get(header::X_FRAME_OPTIONS).unwrap(),
        "DENY"
    );
    assert_eq!(
        root_resp.headers().get(header::REFERRER_POLICY).unwrap(),
        "no-referrer"
    );
    let csp = root_resp
        .headers()
        .get("content-security-policy")
        .expect("CSP header")
        .to_str()
        .unwrap();
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));

    // Invalid SessionId redirect must return 400 Bad Request, never panic.
    for bad_uri in [
        "/view/not-a-uuid",
        "/view/bad%0d%0aSet-Cookie:evil=1",
        "/view/..%2f..%2fetc%2fpasswd",
    ] {
        let resp = send_request(app(), "GET", bad_uri, &[]).await;
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for {bad_uri}"
        );
    }
    let bad_prefetch = send_request(app(), "POST", "/api/prefetch/not-a-uuid/0", &[]).await;
    assert_eq!(bad_prefetch.status(), StatusCode::BAD_REQUEST);

    let unknown_uuid = SessionId::new();
    let missing_session = send_request(
        app(),
        "POST",
        &format!("/api/prefetch/{unknown_uuid}/0"),
        &[],
    )
    .await;
    assert_eq!(missing_session.status(), StatusCode::NOT_FOUND);

    // Static asset path traversal protection.
    for traversal in [
        "/static/../../Cargo.toml",
        "/static/%2e%2e/%2e%2e/Cargo.toml",
        "/static/..%5c..%5cCargo.toml",
    ] {
        let resp = send_request(app(), "GET", traversal, &[]).await;
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "traversal path {traversal} returned {}",
            resp.status()
        );
    }

    // Multipart field flood rejected.
    let boundary = "----FloodBoundary";
    let mut flood_body = Vec::new();
    for idx in 0..20 {
        flood_body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"extra_{idx}\"\r\n\r\nval\r\n"
            )
            .as_bytes(),
        );
    }
    flood_body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    let flood_resp = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(flood_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(flood_resp.status(), StatusCode::BAD_REQUEST);

    // Pre-parse session slot & source budget checks on upload.
    let doc = synthetic_multipage_pdf(1);
    let tight_slots_state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                max_sessions: 1,
                max_source_bytes: doc.bytes().len() * 2,
                ..AppStateOptions::default()
            },
        )
        .expect("tight slots"),
    );
    tight_slots_state
        .create_session(doc.clone(), "occupier.pdf".to_string())
        .await
        .expect("occupier");
    let tight_router = build_router(Arc::clone(&tight_slots_state), None);
    let slot_full_resp = tight_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(build_multipart_pdf_body(
                    boundary,
                    "blocked.pdf",
                    b"not even parsed",
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(slot_full_resp.status(), StatusCode::TOO_MANY_REQUESTS);
    tight_slots_state.shutdown().await;

    let tight_budget_state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                max_source_bytes: 16,
                ..AppStateOptions::default()
            },
        )
        .expect("tight budget"),
    );
    let budget_router = build_router(Arc::clone(&tight_budget_state), None);
    let budget_full_resp = budget_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(build_multipart_pdf_body(
                    boundary,
                    "too-big-for-budget.pdf",
                    doc.bytes(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(budget_full_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    tight_budget_state.shutdown().await;

    // Sanitized error responses: secret filesystem path must never leak to HTTP responses.
    let leak_fs = Arc::new(FaultPageFs::new(7, 100, 0));
    let leak_state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                page_fs: leak_fs,
                translator: Some(Arc::new(SimulatedTranslator::new(3, 0, 0, 0))),
                ..AppStateOptions::default()
            },
        )
        .expect("leak state"),
    );
    let leak_sid = leak_state
        .create_session(doc.clone(), "leak-test.pdf".to_string())
        .await
        .expect("leak session");
    let leak_router = build_router(Arc::clone(&leak_state), None);
    let write_err_resp = leak_router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate/{leak_sid}/1"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let write_err_body = String::from_utf8(
        axum::body::to_bytes(write_err_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(write_err_body.contains("Failed to store translated page"));
    assert!(!write_err_body.contains("/tmp/secret-session-path"));
    leak_state.shutdown().await;

    let read_leak_fs = Arc::new(FaultPageFs::new(8, 0, 0).with_read_fault(100));
    let read_leak_state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                page_fs: read_leak_fs,
                translator: Some(Arc::new(SimulatedTranslator::new(4, 0, 0, 0))),
                ..AppStateOptions::default()
            },
        )
        .expect("read leak state"),
    );
    let read_leak_sid = read_leak_state
        .create_session(doc, "read-leak.pdf".to_string())
        .await
        .expect("read leak session");
    let read_session = read_leak_state.get_session(read_leak_sid).unwrap();
    let page0 = read_session.page_index(0).unwrap();
    assert!(matches!(
        read_session.translate_page(page0, false).await.unwrap(),
        TranslatePageOutcome::Published { .. }
    ));
    let read_leak_router = build_router(Arc::clone(&read_leak_state), None);
    let img_err_resp = read_leak_router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/page/{read_leak_sid}/0?translated=1"))
                .header(header::ACCEPT, "image/png")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(img_err_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let img_err_body = String::from_utf8(
        axum::body::to_bytes(img_err_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(!img_err_body.contains("/tmp/secret-session-path"));
    read_leak_state.shutdown().await;

    state.shutdown().await;
}

#[tokio::test]
async fn http_upload_translate_view_settings_prefetch_and_download_flow() {
    let doc = synthetic_multipage_pdf(2);
    let translator = Arc::new(SimulatedTranslator::new(7, 0, 0, 0));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(translator),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );
    let router = build_router(Arc::clone(&state), None);

    let boundary = "----TestBoundary1234";
    let body = build_multipart_pdf_body(boundary, "résumé 2026.pdf", doc.bytes());
    let upload_req = Request::builder()
        .method("POST")
        .uri("/api/upload")
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .header("HX-Request", "true")
        .body(Body::from(body))
        .unwrap();
    let upload_resp = router.clone().oneshot(upload_req).await.unwrap();
    assert_eq!(upload_resp.status(), StatusCode::OK);
    let redirect = upload_resp
        .headers()
        .get("HX-Redirect")
        .expect("HX-Redirect header")
        .to_str()
        .unwrap()
        .to_string();
    let sid_str = redirect
        .strip_prefix("/view/")
        .and_then(|rest| rest.strip_suffix("/1"))
        .expect("redirect format /view/<id>/1");
    let sid = SessionId::parse(sid_str).expect("valid SessionId");

    for bad_uri in [
        format!("/view/{sid}/0"),
        format!("/api/page-view/{sid}/0"),
        format!("/api/page-view/{sid}?page=0"),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(bad_uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    let bad_translate = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate/{sid}/0"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_translate.status(), StatusCode::BAD_REQUEST);

    let bad_prefetch_page = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/prefetch/{sid}/99"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_prefetch_page.status(), StatusCode::BAD_REQUEST);

    // Setting view mode persists into SessionActor so subsequent GET /view omits ?mode and retains it.
    let view_mode_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/view-mode/{sid}/1/translated"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(view_mode_resp.status(), StatusCode::OK);
    let view_mode_html = String::from_utf8(
        axum::body::to_bytes(view_mode_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(view_mode_html.contains("viewer single"));
    assert!(view_mode_html.contains("?mode=translated"));

    let persisted_view = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/view/{sid}/1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(persisted_view.status(), StatusCode::OK);
    let persisted_html = String::from_utf8(
        axum::body::to_bytes(persisted_view.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(
        persisted_html.contains("viewer single"),
        "set_view_mode must persist ViewMode in SessionActor"
    );

    let bad_view_mode = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/view-mode/{sid}/1/invalid"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_view_mode.status(), StatusCode::BAD_REQUEST);

    let not_ready = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/page/{sid}/0?translated=1"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(not_ready.status(), StatusCode::NOT_FOUND);

    let orig_webp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/page/{sid}/0"))
                .header(header::ACCEPT, "image/webp")
                .header("dpr", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(orig_webp.status(), StatusCode::OK);
    assert_eq!(
        orig_webp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/webp"
    );
    let orig_etag = orig_webp
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let orig_bytes = axum::body::to_bytes(orig_webp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(orig_bytes.starts_with(b"RIFF") && &orig_bytes[8..12] == b"WEBP");

    let orig_304 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/page/{sid}/0"))
                .header(header::ACCEPT, "image/webp")
                .header("dpr", "1")
                .header(header::IF_NONE_MATCH, orig_etag)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(orig_304.status(), StatusCode::NOT_MODIFIED);

    let t1_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate/{sid}/1"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(t1_resp.status(), StatusCode::OK);

    let trans_png = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/page/{sid}/0?translated=1"))
                .header(header::ACCEPT, "image/webp;q=0, image/png;q=1")
                .header("dpr", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trans_png.status(), StatusCode::OK);
    assert_eq!(
        trans_png.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    let trans_etag = trans_png
        .headers()
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let trans_png_bytes = axum::body::to_bytes(trans_png.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(trans_png_bytes.starts_with(&[0x89, b'P', b'N', b'G']));

    let trans_304 = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/page/{sid}/0?translated=1"))
                .header(header::ACCEPT, "image/webp;q=0, image/png;q=1")
                .header("dpr", "1")
                .header(header::IF_NONE_MATCH, format!("W/{trans_etag}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(trans_304.status(), StatusCode::NOT_MODIFIED);

    let t2_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate/{sid}/2"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(t2_resp.status(), StatusCode::OK);

    let dl_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/download/{sid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dl_resp.status(), StatusCode::OK);
    assert_eq!(
        dl_resp.headers().get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"translated_r_sum__2026.pdf\"; \
         filename*=UTF-8''translated_r%C3%A9sum%C3%A9%202026.pdf"
    );
    let dl_bytes = axum::body::to_bytes(dl_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let combined = PdfDocument::from_bytes(dl_bytes.to_vec()).expect("valid combined PDF");
    assert_eq!(combined.page_count(), 2);

    let settings_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/settings/{sid}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("target_lang=de&text_color=blue"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(settings_resp.status(), StatusCode::OK);

    let after_settings_dl = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/download/{sid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(after_settings_dl.status(), StatusCode::BAD_REQUEST);

    let sid_incomplete = state
        .create_session(doc, "partial.pdf".to_string())
        .await
        .expect("partial session");
    let session_inc = state.get_session(sid_incomplete).expect("session");
    let page0 = session_inc.page_index(0).expect("page 0");
    let outcome = session_inc.translate_page(page0, false).await.unwrap();
    assert!(matches!(outcome, TranslatePageOutcome::Published { .. }));
    let incomplete_dl = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/download/{sid_incomplete}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(incomplete_dl.status(), StatusCode::CONFLICT);

    state.shutdown().await;
}

#[tokio::test]
async fn http_translate_all_and_sse_terminal_close_and_settings_cancel() {
    let doc = synthetic_multipage_pdf(2);
    let translator = Arc::new(SimulatedTranslator::new(11, 0, 0, 0));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(translator),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );
    let router = build_router(Arc::clone(&state), None);
    let sid = state
        .create_session(doc.clone(), "batch.pdf".to_string())
        .await
        .expect("session");

    let start_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate-all/{sid}/start"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::ACCEPTED);
    let start_html = String::from_utf8(
        axum::body::to_bytes(start_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(start_html.contains("sse-swap=\"progress,complete\""));
    assert!(start_html.contains("sse-close=\"complete\""));

    let stream_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/translate-all/{sid}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let sse_body = String::from_utf8(
        axum::body::to_bytes(stream_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_body.contains("event: complete"));
    assert!(sse_body.contains("add .auto-hide to #progress-area"));
    assert!(sse_body.contains("Completed 2 of 2 pages"));

    let gated = Arc::new(GatedTranslator::new("Slow output"));
    let state2 = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(gated.clone()),
                ..AppStateOptions::default()
            },
        )
        .expect("state2"),
    );
    let router2 = build_router(Arc::clone(&state2), None);
    let sid2 = state2
        .create_session(doc, "cancel-batch.pdf".to_string())
        .await
        .expect("session2");

    let started = router2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate-all/{sid2}/start"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::ACCEPTED);

    let dup = router2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate-all/{sid2}/start"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dup.status(), StatusCode::CONFLICT);

    gated.wait_for_calls_gt(0).await;

    let sse_resp = router2
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/translate-all/{sid2}/stream"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);

    let cancel_resp = router2
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/settings/{sid2}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("target_lang=es"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cancel_resp.status(), StatusCode::OK);

    let sse_text = String::from_utf8(
        axum::body::to_bytes(sse_resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(sse_text.contains("event: complete"));
    assert!(sse_text.contains("Translation cancelled because settings changed"));

    state.shutdown().await;
    state2.shutdown().await;
}

#[tokio::test]
async fn session_limits_source_budget_and_startup_font_snapshot() {
    let state = AppState::with_config(memory_only_config()).expect("state");
    let doc = fixture_document();
    for index in 0..MAX_SESSIONS {
        state
            .create_session(doc.clone(), format!("{index}.pdf"))
            .await
            .expect("session within cap");
    }
    assert!(matches!(
        state
            .create_session(doc.clone(), "overflow.pdf".to_string())
            .await,
        Err(CreateSessionError::SessionLimit)
    ));
    assert_eq!(
        state.source_budget().retained(),
        doc.bytes().len() * MAX_SESSIONS
    );
    state.shutdown().await;
    assert_eq!(state.source_budget().retained(), 0);
    assert_eq!(state.session_slots().active(), 0);

    let tight_state = AppState::with_config_and_options(
        memory_only_config(),
        AppStateOptions {
            max_source_bytes: doc.bytes().len(),
            ..AppStateOptions::default()
        },
    )
    .expect("tight state");
    tight_state
        .create_session(doc.clone(), "one.pdf".to_string())
        .await
        .expect("first fits");
    assert!(matches!(
        tight_state.create_session(doc, "two.pdf".to_string()).await,
        Err(CreateSessionError::StorageLimit)
    ));
    tight_state.shutdown().await;

    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../pdf-translator-core/tests/fixtures/fonts/NotoSansDevanagari-Regular.ttf");
    let bytes = std::fs::read(fixture).expect("fixture font");
    let mut installed = tempfile::NamedTempFile::new().expect("temp font");
    std::io::Write::write_all(&mut installed, &bytes).expect("write temp font");
    let installed_path = installed.path().to_path_buf();
    let config = AppConfig {
        target_lang: Lang::new("hi"),
        font_packs: vec![FontPackConfig {
            kind: FontPackKind::NotoSansDevanagari,
            path: installed_path.clone(),
        }],
        cache: pdf_translator_core::config::CacheConfig {
            memory_enabled: true,
            disk_enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let font_state = AppState::with_config(config).expect("font state");
    installed.close().expect("remove font file");
    assert!(!installed_path.exists());

    let mut settings = SessionSettings {
        target_lang: Lang::new("hi"),
        text_color: NormalizedRgb::BLACK,
        ..Default::default()
    };
    font_state
        .create_translator(&settings)
        .expect("hi black translator");
    settings.text_color = NormalizedRgb::BLUE;
    font_state
        .create_translator(&settings)
        .expect("hi blue translator");
    settings.target_lang = Lang::new("en");
    font_state
        .create_translator(&settings)
        .expect("en translator");
    font_state.shutdown().await;
}

#[derive(Debug, Clone)]
struct CapturedSpan {
    trace_id: String,
    span_id: String,
    parent_span_id: Option<String>,
    name: String,
}

fn parse_otlp_spans(payload: &[u8]) -> Vec<CapturedSpan> {
    let text = String::from_utf8_lossy(payload);
    let mut spans = Vec::new();
    let mut rest = text.as_ref();
    while let Some(pos) = rest.find("\"traceId\":\"") {
        rest = &rest[pos + "\"traceId\":\"".len()..];
        let Some(end_trace) = rest.find('"') else {
            break;
        };
        let trace_id = rest[..end_trace].to_string();
        let window_end = rest.find("\"traceId\":\"").unwrap_or(rest.len());
        let chunk = &rest[..window_end];

        let extract_field = |key: &str| -> Option<String> {
            let needle = format!("\"{key}\":\"");
            let idx = chunk.find(&needle)?;
            let after = &chunk[idx + needle.len()..];
            let end = after.find('"')?;
            Some(after[..end].to_string())
        };

        if let (Some(span_id), Some(name)) = (extract_field("spanId"), extract_field("name")) {
            let parent_span_id = extract_field("parentSpanId");
            spans.push(CapturedSpan {
                trace_id,
                span_id,
                parent_span_id,
                name,
            });
        }
    }
    spans
}

fn is_descendant(
    by_id: &HashMap<&str, &CapturedSpan>,
    child: &CapturedSpan,
    ancestor_name: &str,
) -> bool {
    let mut current = child.parent_span_id.as_deref();
    for _ in 0..32 {
        let Some(parent_id) = current else {
            return false;
        };
        let Some(parent) = by_id.get(parent_id) else {
            return false;
        };
        if parent.name == ancestor_name {
            return true;
        }
        current = parent.parent_span_id.as_deref();
    }
    false
}

#[tokio::test]
async fn web_otel_end_to_end_parent_child_traces() {
    // Register two live `Dispatch` handles up front so `tracing-core`'s
    // `has_just_one` fast path is disabled before parallel test threads hit
    // unregistered callsites without a subscriber.
    let _multi_dispatch_guards = (
        tracing::Dispatch::new(tracing_subscriber::registry()),
        tracing::Dispatch::new(tracing_subscriber::registry()),
    );

    let (batch_tx, mut batch_rx) = mpsc::channel::<Vec<u8>>(32);
    let collector_app = Router::new().route(
        "/v1/traces",
        post(move |body: Bytes| {
            let tx = batch_tx.clone();
            async move {
                let _ = tx.send(body.to_vec()).await;
                StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind collector");
    let addr = listener.local_addr().expect("collector addr");
    let collector_task = tokio::spawn(async move {
        let _ = axum::serve(listener, collector_app).await;
    });

    let endpoint = OtlpEndpoint::parse(&format!("http://{addr}")).expect("otlp endpoint");
    let (otlp_layer, otlp_guard) = init_otlp_layer(
        OtlpConfig::new(endpoint, "pdf-translator-web-test")
            .with_flush_interval(Duration::from_millis(20)),
    )
    .expect("init otlp");

    let subscriber = tracing_subscriber::registry().with(otlp_layer.with_filter(LevelFilter::INFO));
    let _default_guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();

    let doc = synthetic_multipage_pdf(1);
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(Arc::new(SimulatedTranslator::new(19, 0, 0, 0))),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );
    let router = build_router(Arc::clone(&state), None);

    let boundary = "----OtelBoundary";
    let upload_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/upload")
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header("HX-Request", "true")
                .body(Body::from(build_multipart_pdf_body(
                    boundary,
                    "trace.pdf",
                    doc.bytes(),
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(upload_resp.status(), StatusCode::OK);
    let sid_str = upload_resp
        .headers()
        .get("HX-Redirect")
        .unwrap()
        .to_str()
        .unwrap()
        .strip_prefix("/view/")
        .unwrap()
        .strip_suffix("/1")
        .unwrap()
        .to_string();

    let translate_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/translate/{sid_str}/1"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(translate_resp.status(), StatusCode::OK);

    let img_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/page/{sid_str}/0?translated=1"))
                .header(header::ACCEPT, "image/png")
                .header("dpr", "1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(img_resp.status(), StatusCode::OK);

    let dl_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/download/{sid_str}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dl_resp.status(), StatusCode::OK);

    // Drop HTTP responses before flushing OTLP so TraceLayer's ResponseBody
    // closes its parent `request` spans.
    drop((upload_resp, translate_resp, img_resp, dl_resp));

    state.shutdown().await;
    otlp_guard.shutdown().await;
    collector_task.abort();

    let mut all_spans = Vec::new();
    while let Ok(payload) = batch_rx.try_recv() {
        all_spans.extend(parse_otlp_spans(&payload));
    }

    let by_id: HashMap<&str, &CapturedSpan> = all_spans
        .iter()
        .map(|span| (span.span_id.as_str(), span))
        .collect();

    assert!(
        all_spans.iter().any(|s| s.name == "request"),
        "TraceLayer HTTP INFO span missing from OTLP export; captured spans: {all_spans:?}"
    );

    let worker = all_spans
        .iter()
        .find(|s| s.name == "web_page_worker")
        .unwrap_or_else(|| panic!("web_page_worker span exported; captured spans: {all_spans:?}"));
    assert!(
        is_descendant(&by_id, worker, "translate_page"),
        "web_page_worker must be a descendant of translate_page; worker={worker:?}; spans={all_spans:?}"
    );
    assert!(
        is_descendant(&by_id, worker, "request"),
        "web_page_worker must inherit HTTP TraceLayer root; worker={worker:?}; spans={all_spans:?}"
    );

    for core_child in [
        "extract_blocks",
        "pdf_overlay",
        "page_store_stage",
        "page_store_publish",
    ] {
        let span = all_spans
            .iter()
            .find(|s| s.name == core_child)
            .unwrap_or_else(|| {
                panic!("expected {core_child} span in OTLP export; captured spans: {all_spans:?}")
            });
        assert_eq!(
            span.trace_id, worker.trace_id,
            "{core_child} must share traceId with web_page_worker (not orphaned)"
        );
        assert!(
            is_descendant(&by_id, span, "web_page_worker"),
            "{core_child} must be a descendant of web_page_worker"
        );
    }

    let img_span = all_spans
        .iter()
        .find(|s| s.name == "get_page_image")
        .expect("get_page_image span exported");
    let read_span = all_spans
        .iter()
        .find(|s| s.name == "page_store_read" && s.trace_id == img_span.trace_id)
        .expect("page_store_read must inherit get_page_image trace");
    assert!(
        is_descendant(&by_id, read_span, "get_page_image"),
        "page_store_read must be a descendant of get_page_image"
    );
}

fn poll_once<F: Future>(fut: Pin<&mut F>) -> Poll<F::Output> {
    let mut cx = Context::from_waker(Waker::noop());
    fut.poll(&mut cx)
}

#[tokio::test(start_paused = true)]
async fn dst_drop_translate_page_after_request_reply_before_polling_oneshot() {
    let translator = Arc::new(GatedTranslator::new("Translated page"));
    let state = Arc::new(
        AppState::with_config_and_options(
            memory_only_config(),
            AppStateOptions {
                translator: Some(translator.clone()),
                session_idle_limit: Duration::from_secs(30),
                ..AppStateOptions::default()
            },
        )
        .expect("state"),
    );

    let doc = fixture_document();
    let sid = state
        .create_session(doc, "oneshot-drop.pdf".to_string())
        .await
        .expect("session");
    let session = state.get_session(sid).expect("session handle");
    let page0 = session.page_index(0).expect("page 0");

    let mut translate_fut = Box::pin(session.translate_page(page0, false));
    assert!(poll_once(translate_fut.as_mut()).is_pending());

    translator.wait_for_calls_gt(0).await;

    let before_drop = session.diagnostics().await.expect("diagnostics");
    assert_eq!(before_drop.in_flight_pages, 1);
    assert_eq!(before_drop.active_waiters, 1);

    drop(translate_fut);
    session.wait_quiescent().await;

    let after_drop = session.diagnostics().await.expect("diagnostics");
    assert_eq!(after_drop.in_flight_pages, 0);
    assert_eq!(after_drop.active_waiters, 0);

    translator.open_gate();
    let retry = session
        .translate_page(page0, true)
        .await
        .expect("immediate force retry must not conflict");
    assert!(matches!(
        retry,
        TranslatePageOutcome::Published { version, .. } if version == NonZeroU64::MIN
    ));

    tokio::time::advance(Duration::from_secs(31)).await;
    state.cleanup_old_sessions().await;
    assert_eq!(state.active_session_count(), 0);
    assert_quiescent_invariants(&state, &[sid], 0, 0).await;
    state.shutdown().await;
}

#[test]
fn dst_cancel_stage_and_publish_while_blocking_fs_paused_or_unread() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("single-blocking-thread runtime");

    runtime.block_on(async {
        let fs = Arc::new(RealPageFs::new());
        let budget = Arc::new(OutputBudget::new(4096));
        let mut store = PageStore::with_fs(fs.clone()).await.expect("store");
        let dir = store.dir_path().to_path_buf();
        let page0 = PageIndex::new(0);

        let dir_entries = |path: &std::path::Path| -> usize {
            std::fs::read_dir(path)
                .expect("read store dir")
                .filter_map(Result::ok)
                .count()
        };

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.blocking_recv();
        });
        started_rx.await.expect("blocking thread entered gate");

        let payload = vec![b'a'; 128];
        let slot = store.allocate_slot(page0);
        let mut stage_fut = Box::pin(slot.stage(&budget, payload.clone()));
        assert!(poll_once(stage_fut.as_mut()).is_pending());
        assert_eq!(budget.retained(), payload.len());
        assert_eq!(fs.pending_cleanups(), 1);
        assert_eq!(dir_entries(&dir), 0);

        drop(stage_fut);
        release_tx.send(()).expect("release gate");
        blocker.await.expect("blocker exits");
        fs.drain_cleanups().await;

        assert_eq!(fs.pending_cleanups(), 0);
        assert_eq!(budget.retained(), 0);
        assert_eq!(dir_entries(&dir), 0);

        let slot = store.allocate_slot(page0);
        let mut unread_stage_fut = Box::pin(slot.stage(&budget, payload.clone()));
        assert!(poll_once(unread_stage_fut.as_mut()).is_pending());
        fs.drain_cleanups().await;
        assert_eq!(dir_entries(&dir), 1);
        assert_eq!(budget.retained(), payload.len());

        drop(unread_stage_fut);
        fs.drain_cleanups().await;
        assert_eq!(budget.retained(), 0);
        assert_eq!(dir_entries(&dir), 0);

        let staged = store
            .allocate_slot(page0)
            .stage(&budget, payload.clone())
            .await
            .expect("stage for paused publish");
        let pending = store.prepare_commit(staged).expect("prepare commit");

        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.blocking_recv();
        });
        started_rx.await.expect("blocking thread entered gate");

        let mut publish_fut = Box::pin(pending.execute());
        assert!(poll_once(publish_fut.as_mut()).is_pending());
        assert_eq!(fs.pending_cleanups(), 1);

        drop(publish_fut);
        release_tx.send(()).expect("release gate");
        blocker.await.expect("blocker exits");
        fs.drain_cleanups().await;

        assert_eq!(fs.pending_cleanups(), 0);
        assert_eq!(budget.retained(), 0);
        assert_eq!(dir_entries(&dir), 0);

        let staged = store
            .allocate_slot(page0)
            .stage(&budget, payload.clone())
            .await
            .expect("stage for unread publish");
        let pending = store.prepare_commit(staged).expect("prepare commit");
        let mut unread_publish_fut = Box::pin(pending.execute());
        assert!(poll_once(unread_publish_fut.as_mut()).is_pending());
        fs.drain_cleanups().await;
        assert_eq!(dir_entries(&dir), 1);
        assert_eq!(budget.retained(), payload.len());

        drop(unread_publish_fut);
        fs.drain_cleanups().await;
        assert_eq!(budget.retained(), 0);
        assert_eq!(dir_entries(&dir), 0);

        drop(store);
        fs.drain_cleanups().await;
        assert!(!dir.exists());
        assert_eq!(budget.retained(), 0);
    });
}

#[tokio::test(flavor = "current_thread")]
async fn dst_seeded_render_cache_lru_errors_shutdown_and_stale_abort_pruning() {
    for seed in dst_seeds(0xCACE_0001, 6) {
        let mut rng = SplitMix64::new(seed);
        let max_bytes = 64 + (rng.next_u64() % 129);
        let cache = RenderCacheHandle::spawn(max_bytes);
        let sid = SessionId::new();
        let keys: Vec<RenderCacheKey> = (0..10_u16)
            .map(|page| RenderCacheKey::Original {
                session_id: sid,
                page: PageIndex::new(page),
                format: if page % 2 == 0 {
                    ImageFormatTag::Png
                } else {
                    ImageFormatTag::Webp
                },
                scale: RenderScale::Standard1x,
            })
            .collect();

        // Reference LRU model ordered oldest (front) to newest (back).
        let mut model: Vec<(RenderCacheKey, Vec<u8>)> = Vec::new();
        let mut model_bytes = 0_u64;

        for step in 0..80_usize {
            let key_idx = rng.next_usize(keys.len());
            let key = keys[key_idx].clone();
            let payload_len = 8 + rng.next_usize(217);
            let payload: Vec<u8> = (0..payload_len)
                .map(|i| {
                    let mix = seed
                        .wrapping_add(u64::try_from(step * 31 + key_idx * 7 + i).unwrap())
                        & 0xFF;
                    u8::try_from(mix).unwrap()
                })
                .collect();

            let render_calls = Arc::new(AtomicUsize::new(0));
            let calls_ref = Arc::clone(&render_calls);
            let payload_bytes = Bytes::from(payload.clone());
            let outcome = cache
                .get_or_render(key.clone(), move || {
                    let calls_ref = Arc::clone(&calls_ref);
                    let payload_bytes = payload_bytes.clone();
                    async move {
                        calls_ref.fetch_add(1, Ordering::AcqRel);
                        Ok(payload_bytes)
                    }
                })
                .await
                .expect("seeded render cache lookup");

            if let Some(pos) = model.iter().position(|(existing, _)| existing == &key) {
                let (existing_key, expected_bytes) = model.remove(pos);
                model.push((existing_key, expected_bytes.clone()));
                assert_eq!(
                    render_calls.load(Ordering::Acquire),
                    0,
                    "seed={seed:#x} step={step}: cached key must not re-render"
                );
                assert!(
                    matches!(outcome, RenderCacheOutcome::Hit(ref b) if b.as_ref() == expected_bytes.as_slice()),
                    "seed={seed:#x} step={step}: expected Hit matching reference LRU"
                );
            } else {
                assert_eq!(
                    render_calls.load(Ordering::Acquire),
                    1,
                    "seed={seed:#x} step={step}: missed key must render once"
                );
                assert!(
                    matches!(outcome, RenderCacheOutcome::Rendered(ref b) if b.as_ref() == payload.as_slice()),
                    "seed={seed:#x} step={step}: expected Rendered payload"
                );
                let entry_len = u64::try_from(payload.len()).unwrap();
                if entry_len <= max_bytes {
                    while model_bytes + entry_len > max_bytes {
                        let (_, evicted) = model.remove(0);
                        model_bytes -= u64::try_from(evicted.len()).unwrap();
                    }
                    model_bytes += entry_len;
                    model.push((key, payload));
                }
            }
            assert!(model_bytes <= max_bytes);
        }

        cache.shutdown().await;
    }

    // Error fanout propagates leader error to coalesced followers without poisoning.
    let err_cache = RenderCacheHandle::spawn(4096);
    for (idx, expected_err) in [RenderCacheError::NotReady, RenderCacheError::RenderFailed]
        .into_iter()
        .enumerate()
    {
        let key = RenderCacheKey::Original {
            session_id: SessionId::new(),
            page: PageIndex::new(u16::try_from(idx).unwrap()),
            format: ImageFormatTag::Png,
            scale: RenderScale::Standard1x,
        };
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));

        let c_leader = err_cache.clone();
        let k_leader = key.clone();
        let s_leader = Arc::clone(&started);
        let r_leader = Arc::clone(&release);
        let calls_leader = Arc::clone(&calls);
        let leader = tokio::spawn(async move {
            c_leader
                .get_or_render(k_leader, || {
                    let s = Arc::clone(&s_leader);
                    let r = Arc::clone(&r_leader);
                    let calls = Arc::clone(&calls_leader);
                    async move {
                        calls.fetch_add(1, Ordering::AcqRel);
                        s.notify_one();
                        r.notified().await;
                        Err(expected_err)
                    }
                })
                .await
        });
        started.notified().await;

        let mut followers = Vec::new();
        for _ in 0..3 {
            let c_f = err_cache.clone();
            let k_f = key.clone();
            let calls_f = Arc::clone(&calls);
            let mut fut = Box::pin(async move {
                c_f.get_or_render(k_f, || {
                    let calls = Arc::clone(&calls_f);
                    async move {
                        calls.fetch_add(1, Ordering::AcqRel);
                        Ok(Bytes::from_static(b"unexpected"))
                    }
                })
                .await
            });
            assert!(poll_once(fut.as_mut()).is_pending());
            followers.push(fut);
        }
        sync_render_cache_barrier(&err_cache).await;
        for fut in &mut followers {
            assert!(poll_once(fut.as_mut()).is_pending());
        }

        release.notify_waiters();
        assert_eq!(leader.await.unwrap().unwrap_err(), expected_err);
        for fut in followers {
            assert_eq!(fut.await.unwrap_err(), expected_err);
        }
        assert_eq!(calls.load(Ordering::Acquire), 1);

        let retry = err_cache
            .get_or_render(key, || async { Ok(Bytes::from_static(b"healthy-retry")) })
            .await
            .expect("failed render must not poison key");
        assert!(matches!(
            retry,
            RenderCacheOutcome::Rendered(ref bytes) if bytes == &Bytes::from_static(b"healthy-retry")
        ));
    }
    err_cache.shutdown().await;

    // Shutdown wakes all coalesced followers cleanly so they fall back without hanging.
    let shutdown_cache = RenderCacheHandle::spawn(4096);
    let shutdown_key = RenderCacheKey::Original {
        session_id: SessionId::new(),
        page: PageIndex::new(9),
        format: ImageFormatTag::Png,
        scale: RenderScale::HiDpi2x,
    };
    let leader_entered = Arc::new(tokio::sync::Notify::new());
    let c_leader = shutdown_cache.clone();
    let k_leader = shutdown_key.clone();
    let entered = Arc::clone(&leader_entered);
    let parked_leader = tokio::spawn(async move {
        c_leader
            .get_or_render(k_leader, || {
                let entered = Arc::clone(&entered);
                async move {
                    entered.notify_one();
                    std::future::pending::<Result<Bytes, RenderCacheError>>().await
                }
            })
            .await
    });
    leader_entered.notified().await;

    let mut followers = Vec::new();
    for i in 0..3_u8 {
        let c_f = shutdown_cache.clone();
        let k_f = shutdown_key.clone();
        let mut fut = Box::pin(async move {
            c_f.get_or_render(k_f, move || async move { Ok(Bytes::from(vec![b's', i])) })
                .await
        });
        assert!(poll_once(fut.as_mut()).is_pending());
        followers.push((i, fut));
    }
    sync_render_cache_barrier(&shutdown_cache).await;
    for (_, fut) in &mut followers {
        assert!(poll_once(fut.as_mut()).is_pending());
    }

    shutdown_cache.shutdown().await;
    for (i, fut) in followers {
        let outcome = fut.await.expect("shutdown wakes follower to direct render");
        assert!(matches!(
            outcome,
            RenderCacheOutcome::Rendered(ref bytes) if bytes.as_ref() == [b's', i]
        ));
    }
    parked_leader.abort();
    let _ = parked_leader.await;

    // Full-queue stale Abort pruning: saturate the 256-slot actor queue while dropping a
    // pinned leader so RenderLeaderGuard's try_send(Abort) is dropped, then verify the next
    // lookup prunes the stale in-flight slot and succeeds.
    let prune_cache = RenderCacheHandle::spawn(4096);
    let stale_key = RenderCacheKey::Original {
        session_id: SessionId::new(),
        page: PageIndex::new(42),
        format: ImageFormatTag::Png,
        scale: RenderScale::Standard1x,
    };
    let leader_claimed = Arc::new(AtomicBool::new(false));
    let claimed_ref = Arc::clone(&leader_claimed);
    let c_prune = prune_cache.clone();
    let k_prune = stale_key.clone();
    let mut leader_fut = Box::pin(async move {
        c_prune
            .get_or_render(k_prune, || {
                let claimed = Arc::clone(&claimed_ref);
                async move {
                    claimed.store(true, Ordering::Release);
                    std::future::pending::<Result<Bytes, RenderCacheError>>().await
                }
            })
            .await
    });
    assert!(poll_once(leader_fut.as_mut()).is_pending());
    sync_render_cache_barrier(&prune_cache).await;
    assert!(poll_once(leader_fut.as_mut()).is_pending());
    assert!(leader_claimed.load(Ordering::Acquire));

    let flood_sid = SessionId::new();
    let mut flood_futs = Vec::with_capacity(264);
    for idx in 0..264_u16 {
        let c_flood = prune_cache.clone();
        let flood_key = RenderCacheKey::Original {
            session_id: flood_sid,
            page: PageIndex::new(10_000_u16 + idx),
            format: ImageFormatTag::Png,
            scale: RenderScale::Standard1x,
        };
        let mut fut = Box::pin(async move {
            c_flood
                .get_or_render(flood_key, || async { Ok(Bytes::from_static(b"f")) })
                .await
        });
        assert!(poll_once(fut.as_mut()).is_pending());
        flood_futs.push(fut);
    }

    drop(leader_fut);
    drop(flood_futs);

    let recovered = prune_cache
        .get_or_render(stale_key, || async {
            Ok(Bytes::from_static(b"pruned-and-recovered"))
        })
        .await
        .expect("stale in-flight entry must be pruned after dropped Abort");
    assert!(matches!(
        recovered,
        RenderCacheOutcome::Rendered(ref bytes) if bytes == &Bytes::from_static(b"pruned-and-recovered")
    ));
    prune_cache.shutdown().await;
}

#[tokio::test]
async fn http_static_assets_mime_cache_control_and_path_hardening() {
    let state = Arc::new(AppState::with_config(memory_only_config()).expect("state"));
    let default_router = || build_router(Arc::clone(&state), None);

    // Bundled static assets serve with explicit MIME, Cache-Control: no-cache, and security headers.
    let static_root = PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/static"));
    for (asset, expected_mime) in [
        ("style.css", "text/css; charset=utf-8"),
        ("htmx.min.js", "application/javascript; charset=utf-8"),
    ] {
        let resp = send_request(default_router(), "GET", &format!("/static/{asset}"), &[]).await;
        assert_eq!(resp.status(), StatusCode::OK, "asset {asset}");
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            expected_mime
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        assert_eq!(
            resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
            "nosniff"
        );
        let body = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        let disk_bytes = std::fs::read(static_root.join(asset)).expect("read static fixture");
        assert_eq!(body.as_ref(), disk_bytes.as_slice());
    }

    // Custom static_dir: verify allowlisted extensions, traversal, dotfiles, directories,
    // oversized payloads, unknown extensions, and Unix symlinks.
    let temp = TempDir::new().expect("temp static dir");
    let dir = temp.path().join("static");
    std::fs::create_dir(&dir).expect("create static dir");
    std::fs::write(dir.join("icon.svg"), b"<svg/>").expect("write svg");
    std::fs::write(dir.join("logo.png"), b"\x89PNG\r\n\x1a\n").expect("write png");
    std::fs::write(dir.join("favicon.ico"), b"\x00\x00\x01\x00").expect("write ico");
    std::fs::write(dir.join("notes.txt"), b"secret").expect("write txt");
    std::fs::write(dir.join(".hidden.js"), b"secret").expect("write dotfile");
    std::fs::write(dir.join("noext"), b"secret").expect("write noext");
    std::fs::create_dir(dir.join("dir.js")).expect("create dir.js");
    std::fs::write(dir.join("huge.js"), vec![b'x'; 2 * 1024 * 1024 + 1]).expect("write huge.js");

    let outside_secret = temp.path().join("outside.js");
    std::fs::write(&outside_secret, b"console.log('leak');").expect("write outside");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_secret, dir.join("symlink.js")).expect("create symlink");

    let dir_str = dir.to_str().expect("utf8 static dir").to_owned();
    let custom_router = || build_router(Arc::clone(&state), Some(&dir_str));

    for (asset, expected_mime, expected_body) in [
        ("icon.svg", "image/svg+xml", b"<svg/>".as_slice()),
        ("logo.png", "image/png", b"\x89PNG\r\n\x1a\n".as_slice()),
        (
            "favicon.ico",
            "image/x-icon",
            b"\x00\x00\x01\x00".as_slice(),
        ),
    ] {
        let resp = send_request(custom_router(), "GET", &format!("/static/{asset}"), &[]).await;
        assert_eq!(resp.status(), StatusCode::OK, "custom asset {asset}");
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            expected_mime
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache"
        );
        let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), expected_body);
    }

    let mut rejected = vec![
        "/static/../../Cargo.toml",
        "/static/%2e%2e/%2e%2e/Cargo.toml",
        "/static/..%5c..%5cCargo.toml",
        "/static/%2e%2e",
        "/static/sub%2ffile.js",
        "/static/sub/file.js",
        "/static/foo%00.js",
        "/static/notes.txt",
        "/static/.hidden.js",
        "/static/noext",
        "/static/dir.js",
        "/static/huge.js",
        "/static/missing.js",
    ];
    #[cfg(unix)]
    rejected.push("/static/symlink.js");

    for uri in rejected {
        let resp = send_request(custom_router(), "GET", uri, &[]).await;
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "rejected static URI {uri} returned {}",
            resp.status()
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store, max-age=0",
            "404 static URI {uri} must not advertise no-cache"
        );
    }

    state.shutdown().await;
}

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use askama::Template;
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use lopdf::{Dictionary, Document as LoDocument, Object, Stream};
use pdf_translator_core::{
    AppConfig, Error as CoreError, FontPackConfig, FontPackKind, Lang, NormalizedRgb, PageIndex,
    PdfDocument, Result as CoreResult, Translator, TranslatorCacheIdentity,
    translator::TranslatorInfo,
};
use pdf_translator_web::page_store::{BoxFuture, StoreDir};
use pdf_translator_web::routes::{
    download::content_disposition,
    upload::sanitize_for_log,
    viewer::{accepts_webp, if_none_match},
};
use pdf_translator_web::templates::{ProgressTemplate, TranslateResultTemplate, ViewModeTemplate};
use pdf_translator_web::{
    AppState, AppStateOptions, CreateSessionError, JobState, MAX_SESSIONS, OutputBudget,
    OutputReservation, PageFs, PageStore, PublishedFile, RealPageFs, SessionSettings,
    SettingsUpdate, SourceBudget, StagedWrite, TranslatePageOutcome, ViewMode, build_router,
    origin_authority,
};
use tempfile::TempDir;
use tokio::sync::Barrier;
use tower::ServiceExt;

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

fn synthetic_multipage_pdf(pages: usize) -> PdfDocument {
    let mut doc = LoDocument::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Font".to_vec())),
        ("Subtype", Object::Name(b"Type1".to_vec())),
        ("BaseFont", Object::Name(b"Helvetica".to_vec())),
    ]));
    let resources_id = doc.add_object(Dictionary::from_iter([(
        "Font",
        Object::Dictionary(Dictionary::from_iter([("F1", Object::Reference(font_id))])),
    )]));

    let mut kids = Vec::with_capacity(pages);
    for page_idx in 0..pages {
        let content = format!(
            "BT\n/F1 14 Tf\n1 0 0 1 40 240 Tm\n(Sample text on page {}) Tj\nET\n",
            page_idx + 1
        );
        let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
        let leaf_page_id = doc.add_object(Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(pages_id)),
            ("Contents", Object::Reference(content_id)),
            ("Resources", Object::Reference(resources_id)),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
            ),
        ]));
        kids.push(Object::Reference(leaf_page_id));
    }

    doc.objects.insert(
        pages_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(kids)),
            (
                "Count",
                Object::Integer(i64::try_from(pages).expect("page count fits i64")),
            ),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(pages_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));

    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("synthetic PDF saves");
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

#[async_trait]
impl Translator for SimulatedTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo { name: "simulated" }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("simulated", "local", format!("seed-{}", self.seed))
    }

    async fn translate(&self, text: &str, _source: &Lang, target: &Lang) -> CoreResult<String> {
        let call_num = self.calls.fetch_add(1, Ordering::AcqRel);
        let active = self.in_flight.fetch_add(1, Ordering::AcqRel) + 1;
        let _active_guard = ActiveCallCounter {
            counter: &self.in_flight,
        };
        self.max_in_flight.fetch_max(active, Ordering::AcqRel);

        let mut rng = SplitMix64::new(self.seed ^ ((call_num as u64).wrapping_mul(0x9e37_79b9)));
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
            // Emoji is uncovered by bundled fonts, triggering real overlay
            // failure -> PageOutcome::FallbackOriginal in PdfTranslator.
            return Ok("Uncovered 💩 fallback".to_string());
        }

        Ok(format!("[{target}] {text}"))
    }
}

struct GatedTranslator {
    calls_tx: tokio::sync::watch::Sender<usize>,
    release_tx: tokio::sync::watch::Sender<bool>,
    calls: AtomicUsize,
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
            output: output.into(),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::Acquire)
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

#[async_trait]
impl Translator for GatedTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo { name: "gated" }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("gated", "local", "deterministic")
    }

    async fn translate(&self, _text: &str, _source: &Lang, _target: &Lang) -> CoreResult<String> {
        let count = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
        self.calls_tx.send_replace(count);
        let mut rx = self.release_tx.subscribe();
        let _ = rx.wait_for(|open| *open).await;
        Ok(self.output.clone())
    }
}

struct FaultPageFs {
    inner: RealPageFs,
    seed: u64,
    write_fail_percent: usize,
    publish_fail_percent: usize,
    op_counter: AtomicUsize,
}

impl FaultPageFs {
    fn new(seed: u64, write_fail_percent: usize, publish_fail_percent: usize) -> Self {
        Self {
            inner: RealPageFs::new(),
            seed,
            write_fail_percent,
            publish_fail_percent,
            op_counter: AtomicUsize::new(0),
        }
    }

    fn should_fail(&self, percent: usize) -> bool {
        if percent == 0 {
            return false;
        }
        let op = self.op_counter.fetch_add(1, Ordering::AcqRel) as u64;
        let mut rng = SplitMix64::new(self.seed ^ op.wrapping_mul(0x517c_c1b7_2722_0a95));
        rng.next_usize(100) < percent
    }
}

impl PageFs for FaultPageFs {
    fn create_temp_dir(&self) -> BoxFuture<'_, io::Result<TempDir>> {
        self.inner.create_temp_dir()
    }

    fn write_staged_file(
        &self,
        path: PathBuf,
        data: Vec<u8>,
        reservation: OutputReservation,
        dir: Arc<StoreDir>,
    ) -> BoxFuture<'_, io::Result<StagedWrite>> {
        let fail = self.should_fail(self.write_fail_percent);
        Box::pin(async move {
            if fail {
                drop(reservation);
                drop(dir);
                return Err(io::Error::other("injected write_staged_file failure"));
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
        Box::pin(async move {
            if fail {
                self.inner.spawn_unlink(staged_path, reservation, dir);
                return Err(io::Error::other("injected publish_staged_file failure"));
            }
            self.inner
                .publish_staged_file(staged_path, published_path, reservation, dir)
                .await
        })
    }

    fn read_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<Vec<u8>>> {
        self.inner.read_file(path)
    }

    fn remove_file(&self, path: PathBuf) -> BoxFuture<'_, io::Result<()>> {
        self.inner.remove_file(path)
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

async fn assert_quiescent_invariants(
    state: &Arc<AppState>,
    session_ids: &[String],
    expected_source_bytes: usize,
) {
    state.drain_cleanups().await;

    let mut live_sessions = 0usize;
    let mut live_output_bytes = 0usize;

    for sid in session_ids {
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
            "session {sid} leaked interactive/batch waiters"
        );
        assert_eq!(
            diag.in_flight_pages, 0,
            "session {sid} leaked in-flight page claims"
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
            "session {sid} has orphaned temp or stale page files on disk"
        );
    }

    assert_eq!(state.active_session_count(), live_sessions);
    assert_eq!(state.session_slots().active(), live_sessions);
    assert_eq!(
        state.source_budget().retained(),
        live_sessions * expected_source_bytes,
        "SourceBudget drifted from live sessions"
    );
    assert_eq!(
        state.output_budget().retained(),
        live_output_bytes,
        "OutputBudget drifted from live stored pages"
    );
}

#[tokio::test(start_paused = true)]
async fn dst_seeded_session_actor_interleavings_and_cancellation() {
    let doc = synthetic_multipage_pdf(3);
    let doc_bytes_len = doc.bytes().len();

    for seed in 1_u64..=6 {
        let mut rng = SplitMix64::new(seed * 0x1337_cafe);
        let translate_cap = 2;
        let translator = Arc::new(SimulatedTranslator::new(seed, 12, 8, 25));
        let fault_fs = Arc::new(FaultPageFs::new(seed ^ 0x55aa, 10, 10));

        let state = Arc::new(
            AppState::with_config_and_options(
                memory_only_config(),
                AppStateOptions {
                    max_sessions: 4,
                    max_source_bytes: doc_bytes_len * 4,
                    max_output_bytes: 64 * 1024 * 1024,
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
            let sid = session_ids[rng.next_usize(session_ids.len())].clone();
            let op = rng.next_usize(9);
            match op {
                0 | 1 => {
                    // Interactive translate with 50% chance of mid-flight cancellation.
                    let page_idx = rng.next_usize(3);
                    let force = rng.next_usize(4) == 0;
                    let cancel_after_ms = (rng.next_usize(2) == 0).then(|| rng.next_u64() % 12 + 1);
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        let Some(session) = state.get_session(&sid) else {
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
                    // Prefetch request.
                    let page_idx = rng.next_usize(3);
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        if let Some(session) = state.get_session(&sid) {
                            let page = session.page_index(page_idx).expect("valid page");
                            let _ = session.prefetch_page(page);
                        }
                    });
                }
                3 => {
                    // Start batch and observe watch stream for terminal immutability.
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        let Some(session) = state.get_session(&sid) else {
                            return;
                        };
                        if session.start_batch().await.is_ok()
                            && let Ok((mut rx, _)) = session.subscribe_batch().await
                        {
                            loop {
                                let current = rx.borrow_and_update().clone();
                                if current.is_terminal() {
                                    // Terminal state must never transition again.
                                    assert!(
                                        !matches!(current, JobState::Running { .. }),
                                        "terminal state cannot be Running"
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
                    // Settings change invalidating in-flight generation.
                    let target = ["en", "fr", "de"][rng.next_usize(3)];
                    let color = [
                        NormalizedRgb::DARK_RED,
                        NormalizedRgb::BLUE,
                        NormalizedRgb::BLACK,
                    ][rng.next_usize(3)];
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        if let Some(session) = state.get_session(&sid) {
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
                    // Translated image fetch via HTTP router.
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
                        assert!(matches!(
                            resp.status(),
                            StatusCode::OK
                                | StatusCode::NOT_FOUND
                                | StatusCode::CONFLICT
                                | StatusCode::INTERNAL_SERVER_ERROR
                        ));
                    });
                }
                6 => {
                    // Download check: any 200 OK PDF must be complete and parseable.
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
                                "downloaded PDF must contain every page"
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
                    // Advance virtual time slightly and tick idle cleanup.
                    tokio::time::advance(Duration::from_millis(5)).await;
                    state.cleanup_old_sessions().await;
                }
                _ => {
                    // Concurrent duplicate translate pair on the same page.
                    let page_idx = rng.next_usize(3);
                    let state = Arc::clone(&state);
                    tasks.spawn(async move {
                        let Some(session) = state.get_session(&sid) else {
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

        // Wait for any in-flight `spawn_blocking` overlay/prefetch work to
        // settle while advancing the virtual clock for simulated LLM sleeps.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut all_idle = true;
            for sid in &session_ids {
                if let Some(handle) = state.get_session(sid)
                    && let Some(diag) = handle.diagnostics().await
                    && (diag.in_flight_pages > 0
                        || diag.batch_state.as_ref().is_some_and(JobState::is_active))
                {
                    all_idle = false;
                }
            }
            if all_idle {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "seed {seed}: session actor failed to reach quiescence (leaked claim or stuck batch)"
            );
            tokio::time::advance(Duration::from_millis(50)).await;
            std::thread::sleep(Duration::from_millis(2));
            tokio::task::yield_now().await;
        }

        assert!(
            translator.max_observed_concurrency() <= translate_cap,
            "seed {seed}: observed {} concurrent LLM calls, exceeding semaphore cap {translate_cap}",
            translator.max_observed_concurrency()
        );
        assert_quiescent_invariants(&state, &session_ids, doc_bytes_len).await;

        // Advance past idle limit -> cleanup must evict both sessions cleanly.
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

    // Start POST /api/translate/{sid}/1 and drop it mid-flight (simulates hx-sync="#app:abort").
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

    // Yield so WaiterGuard's DropWaiter command reaches the session actor.
    tokio::task::yield_now().await;
    tokio::time::advance(Duration::from_millis(1)).await;

    let session = state.get_session(&sid).expect("session still active");
    let diag = session.diagnostics().await.expect("diagnostics");
    assert_eq!(
        diag.in_flight_pages, 0,
        "aborted request must release in-flight claim immediately"
    );
    assert_eq!(diag.active_waiters, 0);

    // Retry immediately: must succeed with 200 OK (never 409 Conflict).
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

    // Verify a second session aborted with NO retry still evicts cleanly after idle timeout.
    gated.close_gate();
    let before_abandoned = gated.call_count();
    let sid2 = state
        .create_session(doc, "abandoned.pdf".to_string())
        .await
        .expect("session 2");
    let session2 = state.get_session(&sid2).expect("session 2");
    let page0 = session2.page_index(0).expect("page 0");
    let abandoned = tokio::spawn(async move { session2.translate_page(page0, false).await });
    gated.wait_for_calls_gt(before_abandoned).await;
    abandoned.abort();
    let _ = abandoned.await;
    tokio::task::yield_now().await;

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
async fn dst_coalescing_deduplicates_concurrent_requests_and_batch_has_no_polling() {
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
    let session = state.get_session(&sid).expect("session");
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

    // Also start a batch while page 0 is in flight: batch must coalesce onto it.
    session.start_batch().await.expect("start batch");
    let (mut batch_rx, _) = session.subscribe_batch().await.expect("subscribe batch");

    gated.open_gate();

    let (r1, r2, r3) = tokio::join!(t1, t2, t3);
    for result in [r1.unwrap(), r2.unwrap(), r3.unwrap()] {
        assert!(matches!(
            result,
            Ok(TranslatePageOutcome::Published { version: 1, .. })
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
    assert_eq!(
        gated.calls.load(Ordering::Acquire),
        1,
        "coalesced interactive + batch requests must execute exactly one LLM call"
    );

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
    assert!(
        html.contains("Translation failed:"),
        "fallback outcome must render retryable error, got: {html}"
    );
    assert!(!html.contains("translated=1&amp;version="));

    let session = state.get_session(&sid).expect("session");
    let page0 = session.page_index(0).expect("page 0");
    assert!(
        session.page_snapshot(page0).await.unwrap().is_none(),
        "fallback page must never be committed to PageStore"
    );
    assert_eq!(state.output_budget().retained(), 0);

    state.shutdown().await;
}

#[tokio::test]
async fn dst_page_store_linear_typestate_immutability_and_budgets() {
    let fs = Arc::new(RealPageFs::new());
    let budget = Arc::new(OutputBudget::new(1024));
    let mut store = PageStore::with_fs(fs.clone()).await.expect("store");
    let page0 = PageIndex::new(0);

    // Stage and commit v1 & v2; snapshots remain immutable across overwrite and clear.
    let v1_staged = store
        .allocate_slot(page0)
        .stage(&budget, b"v1".to_vec())
        .await
        .expect("stage v1");
    let v1 = store.commit(v1_staged).await.expect("commit v1");
    assert_eq!(v1.version(), 1);
    assert_eq!(budget.retained(), 2);

    let v2_staged = store
        .allocate_slot(page0)
        .stage(&budget, b"v2-bytes".to_vec())
        .await
        .expect("stage v2");
    let v2 = store.commit(v2_staged).await.expect("commit v2");
    assert_eq!(v2.version(), 2);
    assert_ne!(v1.path(), v2.path());
    assert_eq!(std::fs::read(v1.path()).unwrap(), b"v1");
    assert_eq!(std::fs::read(v2.path()).unwrap(), b"v2-bytes");
    assert_eq!(budget.retained(), 10);

    store.clear();
    assert!(store.is_empty());
    assert_eq!(std::fs::read(v1.path()).unwrap(), b"v1");
    assert_eq!(std::fs::read(v2.path()).unwrap(), b"v2-bytes");

    let v3_staged = store
        .allocate_slot(page0)
        .stage(&budget, b"v3".to_vec())
        .await
        .expect("stage v3");
    let v3 = store.commit(v3_staged).await.expect("commit v3");
    assert_eq!(v3.version(), 3);
    assert_eq!(store.version(page0), Some(3));

    // Discarding a WrittenStagedPage removes its file and releases budget.
    let discarded = store
        .allocate_slot(page0)
        .stage(&budget, b"discard-me".to_vec())
        .await
        .expect("stage discard");
    assert_eq!(budget.retained(), 22);
    discarded.discard().await;
    assert_eq!(budget.retained(), 12);

    // Cross-store commit is rejected.
    let other_store = PageStore::with_fs(fs.clone()).await.expect("other store");
    let foreign = other_store
        .allocate_slot(page0)
        .stage(&budget, b"foreign".to_vec())
        .await
        .expect("stage foreign");
    assert!(store.prepare_commit(foreign).is_err());

    // SourceBudget & OutputBudget enforce hard limits.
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
    origin: Option<&str>,
    host: Option<&str>,
    fetch_site: Option<&str>,
) -> axum::response::Response {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    if let Some(host) = host {
        builder = builder.header(header::HOST, host);
    }
    if let Some(site) = fetch_site {
        builder = builder.header("sec-fetch-site", site);
    }
    router
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn http_csrf_origin_guard_and_authority_parsing() {
    let state = Arc::new(AppState::with_config(memory_only_config()).expect("state"));
    let app = || build_router(Arc::clone(&state), None);

    let cross_site = send_request(
        app(),
        "POST",
        "/api/upload",
        Some("https://evil.example"),
        Some("localhost:3000"),
        None,
    )
    .await;
    assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
    let text = String::from_utf8(
        axum::body::to_bytes(cross_site.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(text.contains("Forbidden"));

    let same_origin = send_request(
        app(),
        "POST",
        "/api/upload",
        Some("http://localhost:3000"),
        Some("localhost:3000"),
        None,
    )
    .await;
    assert_ne!(same_origin.status(), StatusCode::FORBIDDEN);

    let no_origin = send_request(
        app(),
        "POST",
        "/api/upload",
        None,
        Some("localhost:3000"),
        None,
    )
    .await;
    assert_ne!(no_origin.status(), StatusCode::FORBIDDEN);

    let fetch_cross = send_request(
        app(),
        "POST",
        "/api/upload",
        Some("http://localhost:3000"),
        Some("localhost:3000"),
        Some("cross-site"),
    )
    .await;
    assert_eq!(fetch_cross.status(), StatusCode::FORBIDDEN);

    let get_route = send_request(
        app(),
        "GET",
        "/",
        Some("https://evil.example"),
        Some("localhost:3000"),
        Some("cross-site"),
    )
    .await;
    assert_ne!(get_route.status(), StatusCode::FORBIDDEN);

    assert_eq!(
        origin_authority("http://localhost:3000"),
        Some("localhost:3000")
    );
    assert_eq!(
        origin_authority("https://evil.example"),
        Some("evil.example")
    );
    assert_eq!(origin_authority("null"), None);
    assert_eq!(origin_authority("no-scheme"), None);

    state.shutdown().await;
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

    // Upload via multipart with HTMX header.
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
    let sid = redirect
        .strip_prefix("/view/")
        .and_then(|rest| rest.strip_suffix("/1"))
        .expect("redirect format /view/<id>/1")
        .to_string();

    // OneBasedPage rejects 0 across view/page-view/translate routes.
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

    // Prefetch validates session and page before enqueuing.
    let bad_prefetch_session = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/prefetch/not-a-uuid/0")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_prefetch_session.status(), StatusCode::NOT_FOUND);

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

    // View mode & page view query routes.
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

    // Untranslated page image -> 404; original page image -> 200 WebP/PNG + 304 ETag.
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

    // Translate page 1 only -> download returns 409 Conflict (incomplete).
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

    // Fetch translated page 1 image (direct single-parse render, PNG when WebP q=0).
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

    // Translate page 2 -> download returns complete 2-page PDF with RFC 5987 header.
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

    // Settings update invalidates translations -> download is 400 (no pages translated) & translated image 404.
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

    // Test incomplete download explicitly on a fresh 2-page session where prefetch won't race page 2.
    let sid_incomplete = state
        .create_session(doc, "partial.pdf".to_string())
        .await
        .expect("partial session");
    let session_inc = state.get_session(&sid_incomplete).expect("session");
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

    // Header/log sanitization & WebP/ETag/ViewMode helpers.
    assert_eq!(
        content_disposition("evil\";\r\nfilename=owned/文.pdf"),
        "attachment; filename=\"translated_evil____filename_owned__.pdf\"; \
         filename*=UTF-8''translated_evil%22%3B__filename%3Downed_%E6%96%87.pdf"
    );
    assert_eq!(
        sanitize_for_log("evil\u{1b}name\r\n.pdf"),
        "evil_name__.pdf"
    );
    assert_eq!(sanitize_for_log("résumé 2026.pdf"), "résumé 2026.pdf");

    let mut headers = HeaderMap::new();
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("image/avif, image/webp;q=0, image/png;q=1"),
    );
    assert!(!accepts_webp(&headers));
    headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("image/png;q=0.8, image/webp;q=0.5"),
    );
    assert!(accepts_webp(&headers));
    headers.insert(
        header::IF_NONE_MATCH,
        HeaderValue::from_static("\"old\", W/\"current\""),
    );
    assert!(if_none_match(&headers, "\"current\""));
    assert!(!if_none_match(&headers, "\"other\""));
    headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
    assert!(if_none_match(&headers, "\"anything\""));

    assert_eq!(
        ViewMode::from_query(None, ViewMode::TranslatedOnly).unwrap(),
        ViewMode::TranslatedOnly
    );
    assert_eq!(
        ViewMode::from_query(Some("both"), ViewMode::TranslatedOnly).unwrap(),
        ViewMode::Both
    );
    assert_eq!(
        ViewMode::from_query(Some("Translated"), ViewMode::Both)
            .unwrap_err()
            .0,
        StatusCode::BAD_REQUEST
    );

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

    // Settings update mid-batch must cancel cleanly and close SSE with terminal event.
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

    // Duplicate start while active returns 409 Conflict.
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
    // Session count limit enforced atomically.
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

    // Source budget cap enforced atomically.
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

    // Startup font snapshot survives removal of the installed font file.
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

#[test]
fn templates_xss_escaping_and_version_preservation() {
    let view_html = ViewModeTemplate::new(
        "session".to_string(),
        PageIndex::new(1),
        3,
        false,
        true,
        ViewMode::TranslatedOnly,
    )
    .render()
    .unwrap();
    assert!(view_html.contains("?mode=translated"));
    assert!(view_html.contains("hx-vals='{\"mode\":\"translated\"}'"));
    assert!(view_html.contains("hx-trigger=\"load\""));
    assert!(view_html.contains("hx-sync=\"#app:abort\""));
    assert!(view_html.contains("id=\"pagination\" hx-swap-oob=\"true\""));

    let active = ProgressTemplate::connect("session".to_string(), 2)
        .render()
        .unwrap();
    assert!(active.contains("sse-swap=\"progress,complete\""));
    assert!(active.contains("sse-close=\"complete\""));

    let done = ProgressTemplate::from_job_state(
        "session".to_string(),
        &JobState::Succeeded {
            completed: 2,
            total: 2,
        },
    )
    .render()
    .unwrap();
    assert!(done.contains("add .auto-hide to #progress-area"));
    assert!(done.contains("hx-boost=\"false\""));

    let success =
        TranslateResultTemplate::success("session".to_string(), PageIndex::new(0), 7, false)
            .render()
            .unwrap();
    assert!(success.contains("translated=1&amp;version=7"));
    assert!(success.contains("hx-boost=\"false\""));

    let error = TranslateResultTemplate::error(
        "session".to_string(),
        PageIndex::new(0),
        Some(7),
        "<bad>".to_string(),
    )
    .render()
    .unwrap();
    assert!(error.contains("translated=1&amp;version=7"));
    assert!(error.contains("force"));
    assert!(error.contains("bad"));
    assert!(!error.contains("<bad>"));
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
    let session = state.get_session(&sid).expect("session handle");
    let page0 = session.page_index(0).expect("page 0");

    // First poll enqueues SessionCommand::RequestPage (channel has capacity)
    // and suspends at reply_rx.await without ever polling reply_rx again.
    let mut translate_fut = Box::pin(session.translate_page(page0, false));
    assert!(poll_once(translate_fut.as_mut()).is_pending());

    // Wait until the spawned page worker reaches translator.translate(), which
    // proves handle_request_page already sent PageRequestReply::Waiting over
    // the oneshot while translate_fut still holds the unread oneshot::Receiver.
    translator.wait_for_calls_gt(0).await;

    let before_drop = session.diagnostics().await.expect("diagnostics");
    assert_eq!(before_drop.in_flight_pages, 1);
    assert_eq!(before_drop.active_waiters, 1);

    // Drop translate_fut without polling reply_rx: dropping the unread
    // oneshot::Receiver must drop the embedded WaiterGuard and notify the actor.
    drop(translate_fut);

    let after_drop = session.diagnostics().await.expect("diagnostics");
    assert_eq!(after_drop.in_flight_pages, 0);
    assert_eq!(after_drop.active_waiters, 0);

    // Immediate force=true retry must succeed without 409 Conflict.
    translator.open_gate();
    let retry = session
        .translate_page(page0, true)
        .await
        .expect("immediate force retry must not conflict");
    assert!(matches!(
        retry,
        TranslatePageOutcome::Published { version: 1, .. }
    ));

    // Session must not be stuck active and must evict cleanly once idle.
    tokio::time::advance(Duration::from_secs(31)).await;
    state.cleanup_old_sessions().await;
    assert_eq!(state.active_session_count(), 0);
    assert_quiescent_invariants(&state, std::slice::from_ref(&sid), 0).await;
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

        // Case A: Cancel StagingSlot::stage while RealPageFs::write_staged_file
        // is queued before OpenOptions::open (single blocking thread occupied).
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
        assert_eq!(dir_entries(&dir), 0, "zero orphaned .tmp files allowed");

        // Case B: Cancel StagingSlot::stage AFTER write_staged_file finished
        // writing/fsyncing and sent StagedWrite over oneshot, before rx is polled.
        let slot = store.allocate_slot(page0);
        let mut unread_stage_fut = Box::pin(slot.stage(&budget, payload.clone()));
        assert!(poll_once(unread_stage_fut.as_mut()).is_pending());
        fs.drain_cleanups().await;
        assert_eq!(dir_entries(&dir), 1, "staged .tmp file exists before drop");
        assert_eq!(budget.retained(), payload.len());

        drop(unread_stage_fut);
        fs.drain_cleanups().await;
        assert_eq!(budget.retained(), 0);
        assert_eq!(dir_entries(&dir), 0, "unread staged .tmp must be unlinked");

        // Case C1: Cancel PendingCommit::execute while publish_staged_file is
        // paused before rename().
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
        assert_eq!(dir_entries(&dir), 0, "cancelled publish leaves zero files");

        // Case C2: Cancel PendingCommit::execute AFTER rename succeeded and sent
        // PublishedFile over oneshot, before rx is polled.
        let staged = store
            .allocate_slot(page0)
            .stage(&budget, payload.clone())
            .await
            .expect("stage for unread publish");
        let pending = store.prepare_commit(staged).expect("prepare commit");
        let mut unread_publish_fut = Box::pin(pending.execute());
        assert!(poll_once(unread_publish_fut.as_mut()).is_pending());
        fs.drain_cleanups().await;
        assert_eq!(dir_entries(&dir), 1, "published file exists before drop");
        assert_eq!(budget.retained(), payload.len());

        drop(unread_publish_fut);
        fs.drain_cleanups().await;
        assert_eq!(budget.retained(), 0);
        assert_eq!(
            dir_entries(&dir),
            0,
            "unread published file must be unlinked"
        );

        drop(store);
        fs.drain_cleanups().await;
        assert!(!dir.exists(), "temp store directory cleaned up");
        assert_eq!(budget.retained(), 0);
    });
}

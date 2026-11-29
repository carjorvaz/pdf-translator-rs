#![allow(
    clippy::cast_possible_truncation,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

//! Deterministic Simulation Tests for `OpenAiTranslator`, `RenderedPageKey`,
//! `MemoryCache`, `DiskCache`, `TranslationCache`, and overlay-fallback cache
//! isolation.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use lopdf::{Dictionary, Document as LoDocument, Object, Stream};
use pdf_translator_core::cache::{
    BLOCK_CACHE_VERSION, BlockDiskCache, DiskCache, RENDER_CACHE_VERSION,
};
use pdf_translator_core::config::CacheConfig;
use pdf_translator_core::translator::TranslatorInfo;
use pdf_translator_core::{
    AppConfig, BlockTranslationKey, ContentKey, Error, FontPackConfig, FontPackKind, FontRegistry,
    Lang, OpenAiTranslator, OtlpConfig, OtlpEndpoint, PageIndex, PageOutcome, PdfDocument,
    PdfTranslator, RenderedPageKey, Result, TextColor, TranslationCache, Translator,
    TranslatorCacheIdentity, ValidatedApiBase, init_otlp_layer,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing::Instrument;
use tracing_subscriber::prelude::*;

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

struct RecordedRequest {
    raw: String,
}

async fn spawn_scripted_http_server(
    responses: Vec<ScriptedResponse>,
) -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<RecordedRequest>>>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let hits = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::new(Mutex::new(Vec::new()));

    let hits_clone = Arc::clone(&hits);
    let recorded_clone = Arc::clone(&recorded);
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let next = queue.lock().unwrap().pop_front();
            let Some(resp) = next else {
                break;
            };
            hits_clone.fetch_add(1, Ordering::SeqCst);

            let mut buf = vec![0_u8; 64 * 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            recorded_clone.lock().unwrap().push(RecordedRequest {
                raw: String::from_utf8_lossy(&buf[..n]).into_owned(),
            });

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

            if queue.lock().unwrap().is_empty() {
                break;
            }
        }
    });

    (addr, hits, recorded)
}

#[test]
fn validated_api_base_enforces_scheme_host_and_endpoint_joining() {
    for bad in [
        "file:///etc/passwd",
        "ftp://example.com/v1",
        "data:text/plain,hello",
        "http:///v1",
        "http://?query",
        "not-a-url",
    ] {
        let err = ValidatedApiBase::parse(bad).expect_err("invalid api_base must be rejected");
        assert!(
            matches!(&err, Error::ConfigInvalid { field, .. } if field == "api_base"),
            "{bad:?} -> {err}"
        );
    }

    for (raw, expected_chat, expected_norm) in [
        (
            "http://localhost:8080/v1",
            "http://localhost:8080/v1/chat/completions",
            "http://localhost:8080/v1",
        ),
        (
            "https://api.openai.com/v1/",
            "https://api.openai.com/v1/chat/completions",
            "https://api.openai.com/v1",
        ),
        (
            "http://user:secret@localhost:8080/v1/?foo=bar#frag",
            "http://user:secret@localhost:8080/v1/chat/completions",
            "http://localhost:8080/v1",
        ),
        (
            "http://localhost:8080",
            "http://localhost:8080/chat/completions",
            "http://localhost:8080",
        ),
    ] {
        let parsed = ValidatedApiBase::parse(raw).expect("valid api_base");
        assert_eq!(parsed.chat_completions_url().as_str(), expected_chat);
        assert_eq!(parsed.normalized_endpoint(), expected_norm);
    }
}

#[test]
fn prompt_structure_hint_and_language_names() {
    let multiline = OpenAiTranslator::create_prompt(
        "First verse\nSecond verse",
        &Lang::new("en"),
        &Lang::new("fr"),
    );
    assert!(multiline.contains("same number of lines in the same positions"));
    assert!(multiline.contains("from English into French"));

    let prose =
        OpenAiTranslator::create_prompt("Ordinary prose", &Lang::new("auto"), &Lang::new("zh-CN"));
    assert!(!prose.contains("same number of lines"));
    assert!(!prose.contains("from auto"));
    assert!(prose.contains("into Simplified Chinese"));

    for (code, expected) in [
        ("el", "Greek"),
        ("ru", "Russian"),
        ("uk", "Ukrainian"),
        ("bg", "Bulgarian"),
        ("he", "Hebrew"),
        ("fa", "Persian"),
        ("ur", "Urdu"),
        ("unknown-code", "unknown-code"),
    ] {
        let prompt = OpenAiTranslator::create_prompt("hi", &Lang::new("en"), &Lang::new(code));
        assert!(
            prompt.contains(expected),
            "code {code} expected {expected} in {prompt}"
        );
    }
}

fn virtual_clock_client() -> reqwest::Client {
    // Omit connect/request timers so Tokio's `start_paused` auto-advance only
    // advances across `OpenAiTranslator`'s backoff `tokio::time::sleep` calls
    // rather than prematurely expiring loopback TCP I/O.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap()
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

#[tokio::test(start_paused = true)]
async fn translator_dst_retries_429_408_5xx_with_virtual_clock_and_pooled_client() {
    // Verify the production pooled client constructor succeeds as well.
    let _prod_client = OpenAiTranslator::build_http_client().unwrap();
    let client = virtual_clock_client();

    // Sequence: 429 (Retry-After: 9999 -> capped to 300s) -> 408 -> 503 -> 200 OK
    // Under `start_paused = true`, tokio auto-advances virtual time past the 300s sleep instantaneously.
    let (addr, hits, recorded) = spawn_scripted_http_server(vec![
        ScriptedResponse {
            status: 429,
            reason: "Too Many Requests",
            headers: vec![("Retry-After".to_string(), "9999".to_string())],
            body: b"slow down".to_vec(),
        },
        ScriptedResponse::json(408, "Request Timeout", "timeout"),
        ScriptedResponse::json(503, "Service Unavailable", "overloaded"),
        ScriptedResponse::completion("\"He said \"hi\"\"", "stop"),
    ])
    .await;

    let base = ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap();
    let translator = OpenAiTranslator::with_client(
        client,
        base,
        Some("secret-token".to_string()),
        "sim-model".to_string(),
        4,
        1_000,
    );

    let start = tokio::time::Instant::now();
    let output = translator
        .translate("Hello", &Lang::new("en"), &Lang::new("fr"))
        .await
        .expect("transient burst should recover on 4th attempt");
    let virtual_elapsed = start.elapsed();

    assert_eq!(output, "He said \"hi\"");
    assert_eq!(hits.load(Ordering::SeqCst), 4);
    assert!(
        virtual_elapsed >= Duration::from_secs(300),
        "capped 300s Retry-After sleep should have elapsed in virtual time: {virtual_elapsed:?}"
    );
    assert!(
        recorded.lock().unwrap()[0]
            .raw
            .contains("authorization: Bearer secret-token")
            || recorded.lock().unwrap()[0]
                .raw
                .contains("Authorization: Bearer secret-token")
    );
}

#[tokio::test(start_paused = true)]
async fn translator_dst_exhaustion_returns_max_retries_with_virtual_clock() {
    // Exhausted retries return TranslationMaxRetriesExceeded with upstream body detail.
    let (addr, hits, _) = spawn_scripted_http_server(vec![
        ScriptedResponse::json(500, "Internal Server Error", "upstream exploded"),
        ScriptedResponse::json(500, "Internal Server Error", "upstream exploded"),
        ScriptedResponse::json(500, "Internal Server Error", "upstream exploded"),
    ])
    .await;
    let base = ValidatedApiBase::parse(&format!("http://{addr}/v1")).unwrap();
    let translator = OpenAiTranslator::with_client(
        virtual_clock_client(),
        base,
        None,
        "m".to_string(),
        2, // 1 initial + 2 retries = 3 total attempts
        1_000,
    );
    let start = tokio::time::Instant::now();
    let err = translator
        .translate("hello", &Lang::new("en"), &Lang::new("fr"))
        .await
        .unwrap_err();
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert!(
        start.elapsed() >= Duration::from_secs(2),
        "two 1s retry delays should have elapsed in virtual time: {:?}",
        start.elapsed()
    );
    assert!(
        matches!(
            &err,
            Error::TranslationMaxRetriesExceeded { attempts: 3, last_error }
                if last_error.contains("HTTP 500") && last_error.contains("upstream exploded")
        ),
        "unexpected exhaustion error: {err:?}"
    );
}

#[tokio::test]
async fn translator_dst_redirect_oversized_and_completion_validation() {
    // Redirect refusal (302), truncated ("length"), content_filter, blank, malformed JSON, >1 MiB body
    // exercised against the production `OpenAiTranslator::build_http_client()`.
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
            0, // 0 retries = 1 attempt -> direct error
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

    // 3. Matching outer quotes stripped once; unmatched & interior quotes preserved.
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

#[test]
fn rendered_page_key_partitioning_and_validation() {
    let id =
        |backend: &str| TranslatorCacheIdentity::new(backend, "https://example.test/v1", "model");
    let rendered = |doc: &str, page: u16, text: &str, backend: &str, src: &str, tgt: &str| {
        RenderedPageKey::from_page(
            doc,
            PageIndex::new(page),
            text,
            &id(backend),
            &Lang::new(src),
            &Lang::new(tgt),
            TextColor::black(),
        )
    };

    let k = rendered("doc123", 5, "Hello world", "OpenAI", "fr", "zh-CN");
    assert_eq!(k.as_str().len(), 64);
    assert!(k.as_str().chars().all(|c| c.is_ascii_hexdigit()));
    assert!(!RENDER_CACHE_VERSION.is_empty());

    assert_eq!(
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en"),
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en")
    );
    assert_ne!(
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en"),
        rendered("doc", 0, "World", "OpenAI", "fr", "en")
    );
    assert_ne!(
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en"),
        rendered("doc", 1, "Hello", "OpenAI", "fr", "en")
    );
    assert_ne!(
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en"),
        rendered("doc", 0, "Hello", "OPENAI", "fr", "en")
    );
    assert_ne!(
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en"),
        rendered("doc", 0, "Hello", "OpenAI", "auto", "en")
    );
    assert_ne!(
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en"),
        rendered("doc", 0, "Hello", "OpenAI", "fr", "ar")
    );

    let red = RenderedPageKey::from_page(
        "doc",
        PageIndex::new(0),
        "Hello",
        &id("OpenAI"),
        &Lang::new("fr"),
        &Lang::new("en"),
        TextColor::dark_red(),
    );
    assert_ne!(rendered("doc", 0, "Hello", "OpenAI", "fr", "en"), red);

    // ContentKey is distinct from RenderedPageKey (version salt always applied).
    let content = ContentKey::new(
        "doc",
        PageIndex::new(0),
        "Hello",
        &id("OpenAI"),
        &Lang::new("fr"),
        &Lang::new("en"),
        TextColor::black(),
    );
    assert_ne!(
        content.as_str(),
        rendered("doc", 0, "Hello", "OpenAI", "fr", "en").as_str()
    );

    // Optional font-pack fingerprint partitions rendered keys.
    let font_a = RenderedPageKey::from_content_key(&content, b"font-a");
    let font_b = RenderedPageKey::from_content_key(&content, b"font-b");
    assert_eq!(
        font_a,
        RenderedPageKey::from_content_key(&content, b"font-a")
    );
    assert_ne!(font_a, font_b);
    assert_ne!(font_a, rendered("doc", 0, "Hello", "OpenAI", "fr", "en"));

    // Path-traversal and malformed keys rejected at key construction time.
    for bad in [
        "../outside",
        "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
        "short",
    ] {
        assert!(RenderedPageKey::try_from_hex(bad).is_err());
    }
}

fn age_entry(path: &Path, unix_seconds: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(unix_seconds))
        .unwrap();
}

#[test]
fn disk_cache_dst_atomic_writes_symlink_defense_eviction_and_ttl() {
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

    // Persistence, replacement, .tmp cleanup, preserving unowned files.
    let dir = tempfile::tempdir().unwrap();
    let cache = DiskCache::new(dir.path()).unwrap();
    fs::write(dir.path().join(".tmp-interrupted"), b"partial").unwrap();
    fs::write(dir.path().join("README"), b"unowned").unwrap();
    assert_eq!(cache.get(&k1), None);
    assert_eq!(cache.len(), 0);

    cache.insert(&k1, b"first").unwrap();
    cache.insert(&k1, b"second").unwrap();
    assert_eq!(cache.get(&k1).as_deref(), Some(b"second".as_slice()));
    assert_eq!(cache.len(), 1);

    let reopened = DiskCache::new(dir.path()).unwrap();
    assert_eq!(reopened.get(&k1).as_deref(), Some(b"second".as_slice()));

    cache.clear().unwrap();
    assert_eq!(cache.len(), 0);
    assert!(!dir.path().join(".tmp-interrupted").exists());
    assert_eq!(fs::read(dir.path().join("README")).unwrap(), b"unowned");

    // Concurrent independent handles publish only complete payloads.
    let dir_conc = tempfile::tempdir().unwrap();
    let h1 = DiskCache::new(dir_conc.path()).unwrap();
    let h2 = DiskCache::new(dir_conc.path()).unwrap();
    let v1 = vec![b'a'; 16 * 1024];
    let v2 = vec![b'b'; 16 * 1024];
    let t1 = {
        let key = k1.clone();
        let v = v1.clone();
        std::thread::spawn(move || {
            for _ in 0..8 {
                h1.insert(&key, &v).unwrap();
            }
        })
    };
    let t2 = {
        let key = k1.clone();
        let v = v2.clone();
        std::thread::spawn(move || {
            for _ in 0..8 {
                h2.insert(&key, &v).unwrap();
            }
        })
    };
    t1.join().unwrap();
    t2.join().unwrap();
    let stored = DiskCache::new(dir_conc.path()).unwrap().get(&k1).unwrap();
    assert!(stored.as_ref() == v1.as_slice() || stored.as_ref() == v2.as_slice());

    // Unix libc::O_NOFOLLOW refuses symlinks without reading or deleting them.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let dir_sym = tempfile::tempdir().unwrap();
        let sym_cache = DiskCache::new(dir_sym.path()).unwrap();
        let secret = dir_sym.path().join("secret.txt");
        fs::write(&secret, b"secret").unwrap();
        symlink(&secret, dir_sym.path().join(k1.as_str())).unwrap();

        assert_eq!(sym_cache.get(&k1), None);
        assert!(!sym_cache.contains(&k1));
        assert!(fs::symlink_metadata(dir_sym.path().join(k1.as_str())).is_ok());
        assert_eq!(fs::read(&secret).unwrap(), b"secret");
    }

    // Budget eviction removes oldest entries by mtime.
    let dir_evict = tempfile::tempdir().unwrap();
    let evict_cache = DiskCache::with_limits(dir_evict.path(), Some(20), None).unwrap();
    evict_cache.insert(&k1, b"aaaaaaaa").unwrap();
    age_entry(&dir_evict.path().join(k1.as_str()), 315_542_800);
    evict_cache.insert(&k2, b"bbbbbbbb").unwrap();
    age_entry(&dir_evict.path().join(k2.as_str()), 315_552_800);
    evict_cache.insert(&k3, b"cccccccc").unwrap();
    assert_eq!(evict_cache.get(&k1), None);
    assert_eq!(
        evict_cache.get(&k2).as_deref(),
        Some(b"bbbbbbbb".as_slice())
    );
    assert_eq!(
        evict_cache.get(&k3).as_deref(),
        Some(b"cccccccc".as_slice())
    );
    assert_eq!(evict_cache.len(), 2);

    // TTL expiry returns miss and purges stale entry.
    let dir_ttl = tempfile::tempdir().unwrap();
    let ttl_cache =
        DiskCache::with_limits(dir_ttl.path(), None, Some(Duration::from_secs(60))).unwrap();
    ttl_cache.insert(&k1, b"fresh").unwrap();
    assert_eq!(ttl_cache.get(&k1).as_deref(), Some(b"fresh".as_slice()));
    let path = dir_ttl.path().join(k1.as_str());
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(120))
        .unwrap();
    assert_eq!(ttl_cache.get(&k1), None);
    assert!(!path.exists());
    assert_eq!(ttl_cache.len(), 0);
}

#[tokio::test]
async fn combined_translation_cache_promotes_disk_hits_and_clears_async() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = CacheConfig {
        memory_enabled: true,
        memory_max_mb: 16,
        memory_ttl_seconds: 0,
        disk_enabled: true,
        disk_path: Some(dir.path().to_path_buf()),
    };
    let key = RenderedPageKey::try_from_hex(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    )
    .unwrap();

    let cache1 = TranslationCache::new(&cfg).unwrap();
    cache1.insert(&key, b"translated-pdf-bytes".to_vec()).await;
    assert_eq!(
        cache1.get(&key).await.as_deref(),
        Some(b"translated-pdf-bytes".as_slice())
    );

    // Fresh cache instance misses memory, hits disk, and promotes to memory.
    let cache2 = TranslationCache::new(&cfg).unwrap();
    assert_eq!(
        cache2.get(&key).await.as_deref(),
        Some(b"translated-pdf-bytes".as_slice())
    );

    cache2.clear().await;
    assert_eq!(cache2.get(&key).await, None);
}

struct UnrenderableEmojiTranslator {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Translator for UnrenderableEmojiTranslator {
    fn info(&self) -> TranslatorInfo {
        TranslatorInfo {
            name: "emoji-fail-overlay",
        }
    }

    fn cache_identity(&self) -> TranslatorCacheIdentity {
        TranslatorCacheIdentity::new("emoji-fail", "local", "v1")
    }

    async fn translate(&self, _text: &str, _source: &Lang, _target: &Lang) -> Result<String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        // Bundled fonts deliberately refuse emoji (no tofu fallback), triggering overlay error.
        Ok("Overlay failure trigger 💩".to_string())
    }
}

fn two_page_text_pdf() -> Vec<u8> {
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let font_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Font".to_vec())),
        ("Subtype", Object::Name(b"Type1".to_vec())),
        ("BaseFont", Object::Name(b"Helvetica".to_vec())),
    ]));
    let resources = Dictionary::from_iter([(
        "Font",
        Object::Dictionary(Dictionary::from_iter([("F1", Object::Reference(font_id))])),
    )]);

    let mut kids = Vec::new();
    for (idx, text) in ["First page content", "Second page content"]
        .into_iter()
        .enumerate()
    {
        let stream_str = format!("BT\n/F1 14 Tf\n1 0 0 1 50 220 Tm\n({text} {idx}) Tj\nET\n");
        let content_id = doc.add_object(Stream::new(Dictionary::new(), stream_str.into_bytes()));
        let page_id = doc.add_object(Dictionary::from_iter([
            ("Type", Object::Name(b"Page".to_vec())),
            ("Parent", Object::Reference(tree_id)),
            ("Contents", Object::Reference(content_id)),
            ("Resources", Object::Dictionary(resources.clone())),
            (
                "MediaBox",
                Object::Array(vec![0.into(), 0.into(), 400.into(), 300.into()]),
            ),
        ]));
        kids.push(Object::Reference(page_id));
    }

    doc.objects.insert(
        tree_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(kids)),
            ("Count", Object::Integer(2)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(tree_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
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

    // Translate page 1 (second page): overlay fails due to uncovered emoji.
    let first = translator
        .translate_page(&doc, PageIndex::new(1))
        .await
        .unwrap();
    assert_eq!(first.outcome, PageOutcome::FallbackOriginal);
    assert!(!first.from_cache);

    // Fallback PDF MUST be a single-page PDF containing page 1 ("Second page content"),
    // NEVER the full 2-page original document!
    let fallback_doc = PdfDocument::from_bytes(first.pdf_bytes).unwrap();
    assert_eq!(fallback_doc.page_count(), 1);
    let extracted = pdf_translator_core::TextExtractor::new(&fallback_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap();
    let text: String = extracted.iter().map(|b| b.text.as_str()).collect();
    assert!(
        text.contains("Second page content"),
        "fallback returned wrong page: {text:?}"
    );
    assert!(
        !text.contains("First page content"),
        "fallback leaked page 0: {text:?}"
    );

    // Neither memory nor disk cache (L1 or L2) may be poisoned by the fallback!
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
    assert!(!second.from_cache);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "second call must not hit poisoned cache"
    );
}

#[tokio::test]
async fn parallel_block_translation_preserves_deterministic_order() {
    struct DelayedEchoTranslator {
        in_flight: Arc<AtomicUsize>,
        peak_in_flight: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Translator for DelayedEchoTranslator {
        fn info(&self) -> TranslatorInfo {
            TranslatorInfo {
                name: "delayed-echo",
            }
        }

        fn cache_identity(&self) -> TranslatorCacheIdentity {
            TranslatorCacheIdentity::new("delayed-echo", "local", "v1")
        }

        async fn translate(&self, text: &str, _source: &Lang, _target: &Lang) -> Result<String> {
            let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_in_flight.fetch_max(current, Ordering::SeqCst);
            // Reverse delay by content so later blocks finish sooner if parallel.
            let delay_ms = if text.contains("Block One") { 40 } else { 5 };
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(format!("TR:{text}"))
        }
    }

    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let font_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Font".to_vec())),
        ("Subtype", Object::Name(b"Type1".to_vec())),
        ("BaseFont", Object::Name(b"Helvetica".to_vec())),
    ]));
    let content = "\
        BT\n/F1 14 Tf\n1 0 0 1 40 600 Tm\n(Block One) Tj\nET\n\
        BT\n/F1 14 Tf\n1 0 0 1 40 480 Tm\n(Block Two) Tj\nET\n\
        BT\n/F1 14 Tf\n1 0 0 1 40 360 Tm\n(Block Three) Tj\nET\n\
        BT\n/F1 14 Tf\n1 0 0 1 40 240 Tm\n(Block Four) Tj\nET\n";
    let content_id = doc.add_object(Stream::new(Dictionary::new(), content.as_bytes().to_vec()));
    let resources = Dictionary::from_iter([(
        "Font",
        Object::Dictionary(Dictionary::from_iter([("F1", Object::Reference(font_id))])),
    )]);
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(tree_id)),
        ("Contents", Object::Reference(content_id)),
        ("Resources", Object::Dictionary(resources)),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 400.into(), 700.into()]),
        ),
    ]));
    doc.objects.insert(
        tree_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(tree_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();

    let pdf = PdfDocument::from_bytes(bytes).unwrap();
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
        Arc::new(DelayedEchoTranslator {
            in_flight,
            peak_in_flight: Arc::clone(&peak),
        }),
        config,
    )
    .unwrap();

    let result = translator
        .translate_page(&pdf, PageIndex::new(0))
        .await
        .unwrap();
    assert_eq!(result.outcome, PageOutcome::Translated);
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "expected concurrent block translation, peak was {}",
        peak.load(Ordering::SeqCst)
    );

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
    let mut doc = LoDocument::with_version("1.7");
    let tree_id = doc.new_object_id();
    let font_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Font".to_vec())),
        ("Subtype", Object::Name(b"Type1".to_vec())),
        ("BaseFont", Object::Name(b"Helvetica".to_vec())),
    ]));
    let mut content = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let y = 680_i64 - i64::try_from(idx).unwrap() * 110;
        let _ = writeln!(content, "BT\n/F1 14 Tf\n1 0 0 1 40 {y} Tm\n({line}) Tj\nET");
    }
    let content_id = doc.add_object(Stream::new(Dictionary::new(), content.into_bytes()));
    let resources = Dictionary::from_iter([(
        "Font",
        Object::Dictionary(Dictionary::from_iter([("F1", Object::Reference(font_id))])),
    )]);
    let page_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Page".to_vec())),
        ("Parent", Object::Reference(tree_id)),
        ("Contents", Object::Reference(content_id)),
        ("Resources", Object::Dictionary(resources)),
        (
            "MediaBox",
            Object::Array(vec![0.into(), 0.into(), 450.into(), 760.into()]),
        ),
    ]));
    doc.objects.insert(
        tree_id,
        Object::Dictionary(Dictionary::from_iter([
            ("Type", Object::Name(b"Pages".to_vec())),
            ("Kids", Object::Array(vec![Object::Reference(page_id)])),
            ("Count", Object::Integer(1)),
        ])),
    );
    let catalog_id = doc.add_object(Dictionary::from_iter([
        ("Type", Object::Name(b"Catalog".to_vec())),
        ("Pages", Object::Reference(tree_id)),
    ]));
    doc.trailer.set("Root", Object::Reference(catalog_id));
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

#[test]
fn block_translation_key_partitioning_and_validation() {
    assert!(!BLOCK_CACHE_VERSION.is_empty());
    let id = |backend: &str, endpoint: &str, model: &str| {
        TranslatorCacheIdentity::new(backend, endpoint, model)
    };
    let k_base = BlockTranslationKey::new(
        "Bonjour le monde",
        &Lang::new("fr"),
        &Lang::new("en"),
        &id("openai", "https://api.example/v1", "gpt-4"),
    );
    assert_eq!(k_base.as_str().len(), 64);
    assert!(
        k_base
            .as_str()
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(
        k_base,
        BlockTranslationKey::new(
            "Bonjour le monde",
            &Lang::new("fr"),
            &Lang::new("en"),
            &id("openai", "https://api.example/v1", "gpt-4"),
        )
    );
    assert_ne!(
        k_base,
        BlockTranslationKey::new(
            "Autre texte",
            &Lang::new("fr"),
            &Lang::new("en"),
            &id("openai", "https://api.example/v1", "gpt-4"),
        )
    );
    assert_ne!(
        k_base,
        BlockTranslationKey::new(
            "Bonjour le monde",
            &Lang::new("auto"),
            &Lang::new("en"),
            &id("openai", "https://api.example/v1", "gpt-4"),
        )
    );
    assert_ne!(
        k_base,
        BlockTranslationKey::new(
            "Bonjour le monde",
            &Lang::new("fr"),
            &Lang::new("de"),
            &id("openai", "https://api.example/v1", "gpt-4"),
        )
    );
    assert_ne!(
        k_base,
        BlockTranslationKey::new(
            "Bonjour le monde",
            &Lang::new("fr"),
            &Lang::new("en"),
            &id("openai", "https://api.example/v1", "gpt-4o"),
        )
    );
    for bad in [
        "../escape",
        "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
        "short",
    ] {
        assert!(BlockTranslationKey::try_from_hex(bad).is_err());
    }
}

#[tokio::test]
async fn layer1_block_cache_reuses_blocks_across_render_changes_and_partial_failure_retry() {
    struct CountingTranslator {
        calls: Arc<Mutex<HashMap<String, usize>>>,
        prefix: Arc<Mutex<String>>,
        fail_once_on: Arc<Mutex<Option<String>>>,
    }

    #[async_trait]
    impl Translator for CountingTranslator {
        fn info(&self) -> TranslatorInfo {
            TranslatorInfo {
                name: "counting-mock",
            }
        }

        fn cache_identity(&self) -> TranslatorCacheIdentity {
            TranslatorCacheIdentity::new("counting-mock", "local", "v1")
        }

        async fn translate(&self, text: &str, _source: &Lang, _target: &Lang) -> Result<String> {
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
                // Yield briefly so concurrent sibling blocks finish first deterministically.
                tokio::time::sleep(Duration::from_millis(25)).await;
                return Err(Error::TranslationRequest(format!(
                    "transient failure on {text}"
                )));
            }
            let prefix = self.prefix.lock().unwrap().clone();
            Ok(format!("{prefix}:{text}"))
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
    let backend: Arc<dyn Translator> = Arc::new(CountingTranslator {
        calls: Arc::clone(&calls),
        prefix: Arc::clone(&prefix),
        fail_once_on: Arc::clone(&fail_once_on),
    });

    let pdf = PdfDocument::from_bytes(multi_block_single_page_pdf(&[
        "Alpha Block",
        "Beta Block",
        "Gamma Block",
        "Delta Block",
    ]))
    .unwrap();
    let page0 = pdf.page_index(0).unwrap();

    // 1. Cold translation: invokes LLM for all 4 blocks and populates L1 + L2.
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
    assert!(!first.from_cache);
    assert_eq!(first.outcome, PageOutcome::Translated);
    let total_calls = || calls.lock().unwrap().values().sum::<usize>();
    assert_eq!(total_calls(), 4);

    // 2. Changing text_color misses L2 page cache, reuses all 4 blocks from L1 with ZERO LLM calls.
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
    assert!(
        !recolored.from_cache,
        "color change must miss L2 page cache"
    );
    assert_eq!(recolored.outcome, PageOutcome::Translated);
    assert_eq!(
        total_calls(),
        4,
        "color change must reuse L1 block cache with zero redundant LLM calls"
    );

    // 3. Changing font_packs misses L2 render identity, reuses all 4 blocks from L1 with ZERO LLM calls.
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
    assert!(
        !with_pack.from_cache,
        "font_packs change must miss L2 page cache"
    );
    assert_eq!(
        total_calls(),
        4,
        "font_packs change must reuse L1 block cache with zero redundant LLM calls"
    );

    // 4. Fresh TranslationCache pointing to same disk_path with new color hits L1 disk cache (0 LLM calls).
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
    assert!(!green_out.from_cache);
    assert_eq!(
        total_calls(),
        4,
        "fresh cache instance must hit persisted L1 disk block cache"
    );

    // 5. Partial failure retry on a 5-block page: blocks 0..4 succeed, block 5 fails once.
    // Retry must reuse already-cached blocks with ZERO duplicate LLM calls for them.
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
    assert!(!retry_ok.from_cache);
    assert_eq!(retry_ok.outcome, PageOutcome::Translated);

    let call_map = calls.lock().unwrap().clone();
    for block in ["Retry One", "Retry Two", "Retry Three", "Retry Four"] {
        assert_eq!(
            call_map.get(block).copied(),
            Some(1),
            "succeeded block `{block}` must not be re-requested on retry: {call_map:?}"
        );
    }
    assert_eq!(
        call_map.get("Retry Five").copied(),
        Some(2),
        "failed block must be called once for failure and once for retry"
    );
}

#[tokio::test]
async fn layer1_block_cache_force_bypass_no_poisoning_and_clear_wipes_both_layers() {
    struct VersionedBlankableTranslator {
        calls: Arc<AtomicUsize>,
        version: Arc<AtomicUsize>,
        return_blank: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl Translator for VersionedBlankableTranslator {
        fn info(&self) -> TranslatorInfo {
            TranslatorInfo {
                name: "versioned-blankable",
            }
        }

        fn cache_identity(&self) -> TranslatorCacheIdentity {
            TranslatorCacheIdentity::new("versioned-blankable", "local", "v1")
        }

        async fn translate(&self, text: &str, _source: &Lang, _target: &Lang) -> Result<String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.return_blank.load(Ordering::SeqCst) {
                return Ok("   \n\t ".to_string());
            }
            let v = self.version.load(Ordering::SeqCst);
            Ok(format!("REV{v}:{text}"))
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

    // Empty/whitespace strings must never poison L1 memory or disk cache.
    let probe_key = BlockTranslationKey::new(
        "Source",
        &Lang::new("fr"),
        &Lang::new("en"),
        &TranslatorCacheIdentity::new("versioned-blankable", "local", "v1"),
    );
    cache.insert_block(&probe_key, "").await;
    cache.insert_block(&probe_key, "   \n ").await;
    assert_eq!(cache.get_block(&probe_key).await, None);
    assert_eq!(
        BlockDiskCache::new(dir.path().join("blocks"))
            .unwrap()
            .len(),
        0
    );

    let calls = Arc::new(AtomicUsize::new(0));
    let version = Arc::new(AtomicUsize::new(1));
    let return_blank = Arc::new(std::sync::atomic::AtomicBool::new(true));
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

    // Blank translation response returns Err and leaves L1 and L2 completely unpoisoned.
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

    // Normal translation succeeds (REV1) and populates both L1 and L2.
    return_blank.store(false, Ordering::SeqCst);
    let calls_before = calls.load(Ordering::SeqCst);
    let rev1 = translator.translate_page(&pdf, page0).await.unwrap();
    assert!(!rev1.from_cache);
    assert_eq!(calls.load(Ordering::SeqCst) - calls_before, 2);
    assert_eq!(DiskCache::new(dir.path()).unwrap().len(), 1);
    assert_eq!(
        BlockDiskCache::new(dir.path().join("blocks"))
            .unwrap()
            .len(),
        2
    );

    // `force == true` must bypass BOTH L2 page cache AND L1 block cache, producing REV2.
    version.store(2, Ordering::SeqCst);
    let calls_before_force = calls.load(Ordering::SeqCst);
    let rev2 = translator
        .translate_page_force(&pdf, page0, true)
        .await
        .unwrap();
    assert!(!rev2.from_cache);
    assert_eq!(
        calls.load(Ordering::SeqCst) - calls_before_force,
        2,
        "force == true must bypass L1 block cache and re-translate all blocks"
    );
    let rev2_doc = PdfDocument::from_bytes(rev2.pdf_bytes).unwrap();
    let rev2_texts: Vec<String> = pdf_translator_core::TextExtractor::new(&rev2_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect();
    assert_eq!(rev2_texts, vec!["REV2:First Line", "REV2:Second Line"]);

    // `TranslationCache::clear().await` must clear BOTH L2 page and L1 block caches (memory + disk).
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
    assert!(!rev3.from_cache);
    assert_eq!(
        calls.load(Ordering::SeqCst) - calls_before_after_clear,
        2,
        "after TranslationCache::clear(), neither L2 nor L1 cache may hit"
    );
    let rev3_doc = PdfDocument::from_bytes(rev3.pdf_bytes).unwrap();
    let rev3_texts: Vec<String> = pdf_translator_core::TextExtractor::new(&rev3_doc)
        .extract_page_blocks(PageIndex::new(0))
        .unwrap()
        .into_iter()
        .map(|b| b.text)
        .collect();
    assert_eq!(rev3_texts, vec!["REV3:First Line", "REV3:Second Line"]);
}

#[test]
fn otlp_endpoint_validation_rejects_invalid_urls_and_resolves_traces_path() {
    for bad in [
        "",
        "   ",
        "file:///etc/passwd",
        "ftp://collector.local:4318",
        "http:///v1/traces",
        "http://?query=1",
        "not-a-url",
    ] {
        let err = OtlpEndpoint::parse(bad).expect_err("invalid OTLP endpoint must fail");
        assert!(
            matches!(&err, Error::ConfigInvalid { field, .. } if field == "OTEL_EXPORTER_OTLP_ENDPOINT"),
            "{bad:?} -> {err}"
        );
    }

    for (raw, expected) in [
        ("http://127.0.0.1:4318", "http://127.0.0.1:4318/v1/traces"),
        ("http://127.0.0.1:4318/", "http://127.0.0.1:4318/v1/traces"),
        (
            "http://127.0.0.1:4318/otel/",
            "http://127.0.0.1:4318/otel/v1/traces",
        ),
        (
            "http://127.0.0.1:4318/v1/traces",
            "http://127.0.0.1:4318/v1/traces",
        ),
        (
            "https://collector.example:4318/base/?foo=bar#frag",
            "https://collector.example:4318/base/v1/traces",
        ),
    ] {
        let parsed = OtlpEndpoint::parse(raw).expect("valid OTLP endpoint");
        assert_eq!(parsed.as_str(), expected);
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

#[tokio::test(flavor = "current_thread")]
async fn otlp_http_json_exports_real_pipeline_spans_and_flushes_on_shutdown() {
    // Spawn local mock OTLP collector capturing POST /v1/traces JSON payloads.
    let otlp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let otlp_addr = otlp_listener.local_addr().unwrap();
    let captured_requests: Arc<Mutex<Vec<(String, serde_json::Value)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_requests);
    let collector_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = otlp_listener.accept().await else {
                break;
            };
            let Some((headers, body)) = read_full_http_request(&mut stream).await else {
                continue;
            };
            if let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body) {
                captured_clone.lock().unwrap().push((headers, json));
            }
            let response =
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
            let _ = stream.write_all(response).await;
            let _ = stream.shutdown().await;
        }
    });

    // Spawn local OpenAI-compatible mock translator so `llm_translate` fires natively.
    let (llm_addr, _, _) = spawn_scripted_http_server(vec![ScriptedResponse::completion(
        "Translated OTLP sample",
        "stop",
    )])
    .await;

    let endpoint = OtlpEndpoint::parse(&format!("http://{otlp_addr}")).unwrap();
    let otlp_cfg = OtlpConfig::new(endpoint, "pdf-translator-dst")
        .with_flush_interval(Duration::from_secs(60));
    let (otlp_layer, otlp_guard) = init_otlp_layer(otlp_cfg).unwrap();

    let subscriber = tracing_subscriber::registry().with(otlp_layer);
    let _default_guard = tracing::subscriber::set_default(subscriber);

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
    assert_eq!(translated.outcome, PageOutcome::Translated);

    // Flush interval is 60s, so delivery depends on explicit shutdown flush.
    otlp_guard.shutdown().await;
    collector_task.abort();

    let requests = captured_requests.lock().unwrap().clone();
    assert!(
        !requests.is_empty(),
        "expected OTLP collector to receive flushed trace payload"
    );
    for (headers, _) in &requests {
        assert!(
            headers.starts_with("POST /v1/traces HTTP/1.1"),
            "unexpected HTTP request line: {headers}"
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("content-type: application/json"),
            "missing JSON content-type header: {headers}"
        );
    }

    let mut spans_by_name: HashMap<String, Vec<serde_json::Value>> = HashMap::new();
    for (_, payload) in &requests {
        let resource_spans = payload["resourceSpans"]
            .as_array()
            .expect("resourceSpans array");
        assert!(!resource_spans.is_empty());
        for rs in resource_spans {
            let resource_attrs = rs["resource"]["attributes"]
                .as_array()
                .expect("resource attributes");
            assert!(resource_attrs.iter().any(|attr| {
                attr["key"] == "service.name"
                    && attr["value"]["stringValue"] == "pdf-translator-dst"
            }));
            for ss in rs["scopeSpans"].as_array().expect("scopeSpans array") {
                for span in ss["spans"].as_array().expect("spans array") {
                    let name = span["name"].as_str().expect("span name").to_string();
                    let trace_id = span["traceId"].as_str().expect("traceId");
                    let span_id = span["spanId"].as_str().expect("spanId");
                    assert_eq!(trace_id.len(), 32);
                    assert_eq!(span_id.len(), 16);
                    assert!(trace_id.bytes().all(|b| b.is_ascii_hexdigit()));
                    assert!(span_id.bytes().all(|b| b.is_ascii_hexdigit()));
                    let start: u64 = span["startTimeUnixNano"]
                        .as_str()
                        .expect("startTimeUnixNano")
                        .parse()
                        .unwrap();
                    let end: u64 = span["endTimeUnixNano"]
                        .as_str()
                        .expect("endTimeUnixNano")
                        .parse()
                        .unwrap();
                    assert!(start > 0 && end >= start);
                    spans_by_name.entry(name).or_default().push(span.clone());
                }
            }
        }
    }

    let observed_names: HashSet<&str> = spans_by_name.keys().map(String::as_str).collect();
    for required in [
        "translate_page_test",
        "extract_blocks",
        "cache_get",
        "block_cache_get",
        "llm_translate",
        "lopdf_overlay",
        "font_subset",
        "block_cache_insert",
        "cache_insert",
    ] {
        assert!(
            observed_names.contains(required),
            "missing expected OTLP span `{required}`; observed: {observed_names:?}"
        );
    }

    // Verify trace/parent propagation across async + spawn_blocking boundaries.
    let root = &spans_by_name["translate_page_test"][0];
    let root_trace_id = root["traceId"].as_str().unwrap();
    let root_span_id = root["spanId"].as_str().unwrap();
    assert!(root.get("parentSpanId").is_none());

    for child_name in ["extract_blocks", "llm_translate", "lopdf_overlay"] {
        let child = &spans_by_name[child_name][0];
        assert_eq!(
            child["traceId"].as_str().unwrap(),
            root_trace_id,
            "{child_name} must inherit root traceId"
        );
        assert_eq!(
            child["parentSpanId"].as_str().unwrap(),
            root_span_id,
            "{child_name} must link parentSpanId to root span"
        );
    }

    // `font_subset` runs inside `lopdf_overlay` and must record subset telemetry attributes.
    let overlay_span_id = spans_by_name["lopdf_overlay"][0]["spanId"]
        .as_str()
        .unwrap();
    let subset_span = &spans_by_name["font_subset"][0];
    assert_eq!(subset_span["traceId"].as_str().unwrap(), root_trace_id);
    assert_eq!(
        subset_span["parentSpanId"].as_str().unwrap(),
        overlay_span_id
    );
    let subset_attr_keys: HashSet<&str> = subset_span["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["key"].as_str())
        .collect();
    for attr in ["glyphs_in", "glyphs_out", "raw_bytes", "subset_bytes"] {
        assert!(
            subset_attr_keys.contains(attr),
            "font_subset missing attribute `{attr}`: {subset_attr_keys:?}"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn otlp_exporter_drops_newest_non_blocking_when_collector_unreachable() {
    // 1. Stalled black-hole collector: accepts TCP connection and never replies so
    // the exporter actor blocks in HTTP POST while the bounded channel saturates.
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
    let (layer, guard) = init_otlp_layer(cfg).unwrap();
    let subscriber = tracing_subscriber::registry().with(layer);

    let emit_started = std::time::Instant::now();
    tracing::subscriber::with_default(subscriber, || {
        for idx in 0..64u64 {
            let span = tracing::info_span!("hot_path_span", idx);
            let _entered = span.enter();
        }
    });
    assert!(
        emit_started.elapsed() < Duration::from_millis(100),
        "OTLP layer must never block hot paths (took {:?})",
        emit_started.elapsed()
    );
    assert!(
        guard.dropped_spans() >= 50,
        "bounded channel (cap 4) must drop newest spans under burst, dropped={}",
        guard.dropped_spans()
    );

    let shutdown_started = std::time::Instant::now();
    guard.shutdown().await;
    assert!(
        shutdown_started.elapsed() < Duration::from_secs(2),
        "shutdown against unresponsive collector must remain bounded (took {:?})",
        shutdown_started.elapsed()
    );
    stall_task.abort();

    // 2. Closed port (immediate connection refused): flush & shutdown complete cleanly without panic.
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

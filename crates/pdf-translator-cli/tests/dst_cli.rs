#![allow(
    clippy::cast_possible_truncation,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::unwrap_used
)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use futures::stream::{self, StreamExt};
use pdf_translator_core::{PdfDocument, TextExtractor, parse_traceparent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

const CLI_BIN: &str = env!("CARGO_BIN_EXE_pdf-translate");
const DEFAULT_CLI_DST_SEED: u64 = 0xC11D_5720_2600_0001;
const MAX_HTTP_HEADER_BYTES: usize = 32 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_PAGE_RANGE_COMPONENTS: usize = 4_096;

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
}

struct TestDir {
    path: PathBuf,
    xdg_config: PathBuf,
    xdg_cache: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock before unix epoch")?
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "pdf-translate-dst-{label}-{}-{nanos}-{id}",
            std::process::id()
        ));
        let xdg_config = path.join("xdg-config");
        let xdg_cache = path.join("xdg-cache");
        std::fs::create_dir_all(&xdg_config)?;
        std::fs::create_dir_all(&xdg_cache)?;
        Ok(Self {
            path,
            xdg_config,
            xdg_cache,
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn cli_command(&self) -> Command {
        let mut cmd = Command::new(CLI_BIN);
        cmd.current_dir(&self.path)
            .env_remove("OPENAI_API_BASE")
            .env_remove("OPENAI_API_KEY")
            .env_remove("OPENAI_MODEL")
            .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
            .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
            .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
            .env_remove("OTEL_SERVICE_NAME")
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_CACHE_HOME", &self.xdg_cache)
            .env("HOME", &self.path);
        cmd
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn escape_pdf_literal(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '(' => escaped.push_str("\\("),
            ')' => escaped.push_str("\\)"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn build_synthetic_pdf(page_texts: &[String]) -> Result<Vec<u8>> {
    if page_texts.is_empty() {
        bail!("synthetic PDF requires at least one page");
    }

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = vec![0_usize];
    let mut push_object = |pdf: &mut Vec<u8>, id: usize, body: &[u8]| {
        offsets.push(pdf.len());
        let _ = writeln!(pdf, "{id} 0 obj");
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    };

    push_object(&mut pdf, 1, b"<< /Type /Catalog /Pages 2 0 R >>");

    let mut kids = String::new();
    for idx in 0..page_texts.len() {
        let page_obj_id = 4 + idx * 2;
        if idx > 0 {
            kids.push(' ');
        }
        let _ = write!(kids, "{page_obj_id} 0 R");
    }
    let page_tree_dict = format!(
        "<< /Type /Pages /Kids [ {kids} ] /Count {} >>",
        page_texts.len()
    );
    push_object(&mut pdf, 2, page_tree_dict.as_bytes());
    push_object(
        &mut pdf,
        3,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    );

    for (idx, text) in page_texts.iter().enumerate() {
        let page_obj_id = 4 + idx * 2;
        let content_obj_id = page_obj_id + 1;
        let single_page_dict = format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents {content_obj_id} 0 R >>"
        );
        push_object(&mut pdf, page_obj_id, single_page_dict.as_bytes());

        let stream_data = format!(
            "BT /F1 14 Tf 72 720 Td ({}) Tj ET\n",
            escape_pdf_literal(text)
        );
        let stream_obj = format!(
            "<< /Length {} >>\nstream\n{}endstream",
            stream_data.len(),
            stream_data
        );
        push_object(&mut pdf, content_obj_id, stream_obj.as_bytes());
    }

    let xref_offset = pdf.len();
    let _ = writeln!(pdf, "xref");
    let _ = writeln!(pdf, "0 {}", offsets.len());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets[1..] {
        let _ = writeln!(pdf, "{offset:010} 00000 n ");
    }
    let _ = writeln!(
        pdf,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF",
        offsets.len()
    );
    Ok(pdf)
}

#[derive(Debug, Clone)]
struct RecordedLlmRequest {
    source_text: String,
    raw_prompt: String,
    traceparent: Option<String>,
    response_format_type: Option<String>,
}

enum MockReply {
    Ok {
        delay: Duration,
        translated: String,
    },
    Hold {
        seen: Arc<Notify>,
        release: Arc<Notify>,
    },
}

type ReplyHandler = Arc<dyn Fn(&RecordedLlmRequest) -> MockReply + Send + Sync>;

struct MockOpenAiServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedLlmRequest>>>,
    task: JoinHandle<()>,
}

impl MockOpenAiServer {
    async fn start(handler: ReplyHandler) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}/v1");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let loop_requests = Arc::clone(&requests);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let req_log = Arc::clone(&loop_requests);
                let reply_fn = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _ = handle_llm_connection(stream, req_log, reply_fn).await;
                });
            }
        });

        Ok(Self {
            base_url,
            requests,
            task,
        })
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn requests(&self) -> Vec<RecordedLlmRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn clear_requests(&self) {
        self.requests.lock().unwrap().clear();
    }
}

impl Drop for MockOpenAiServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_http_message(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
) -> Result<Option<(String, HashMap<String, String>, Vec<u8>)>> {
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buffer.len() > MAX_HTTP_HEADER_BYTES {
            bail!("HTTP headers exceeded limit");
        }
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };

    let header_text = std::str::from_utf8(&buffer[..header_end])?.to_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().context("missing request line")?.to_owned();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), val.trim().to_owned());
        }
    }
    let content_length = headers
        .get("content-length")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    if content_length > MAX_HTTP_BODY_BYTES {
        bail!("HTTP body exceeded limit");
    }

    let body_start = header_end + 4;
    let message_end = body_start + content_length;
    while buffer.len() < message_end {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            bail!("unexpected EOF reading HTTP body");
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body = buffer[body_start..message_end].to_vec();
    buffer.drain(..message_end);
    Ok(Some((request_line, headers, body)))
}

async fn handle_llm_connection(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<RecordedLlmRequest>>>,
    handler: ReplyHandler,
) -> Result<()> {
    let mut buffer = Vec::new();
    while let Some((_req_line, headers, body)) = read_http_message(&mut stream, &mut buffer).await?
    {
        let body_str = String::from_utf8(body)?;
        let parsed_body = parse_json(body_str.as_bytes());
        let prompt = parsed_body
            .as_ref()
            .and_then(|json| json.get("messages").and_then(JsonVal::as_array))
            .and_then(|msgs| {
                msgs.iter()
                    .rev()
                    .find(|m| m.get("role").and_then(JsonVal::as_str) == Some("user"))
                    .or_else(|| msgs.first())
            })
            .and_then(|m| m.get("content").and_then(JsonVal::as_str))
            .map(str::to_owned)
            .or_else(|| extract_json_string_field(&body_str, "content"))
            .unwrap_or_default();
        let response_format_type = parsed_body
            .as_ref()
            .and_then(|json| json.get("response_format"))
            .and_then(|rf| rf.get("type"))
            .and_then(JsonVal::as_str)
            .map(str::to_owned);
        let source_text = extract_prompt_source_text(&prompt);
        let recorded = RecordedLlmRequest {
            source_text,
            raw_prompt: prompt,
            traceparent: headers.get("traceparent").cloned(),
            response_format_type,
        };
        requests.lock().unwrap().push(recorded.clone());

        let translated = match handler(&recorded) {
            MockReply::Ok { delay, translated } => {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                translated
            }
            MockReply::Hold { seen, release } => {
                seen.notify_waiters();
                release.notified().await;
                return Ok(());
            }
        };

        let response_body = format!(
            "{{\"choices\":[{{\"message\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}",
            json_escape(&translated)
        );
        let close_requested = headers
            .get("connection")
            .is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let conn = if close_requested {
            "close"
        } else {
            "keep-alive"
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n{response_body}",
            response_body.len()
        );
        stream.write_all(response.as_bytes()).await?;
        stream.flush().await?;
        if close_requested {
            return Ok(());
        }
    }
    Ok(())
}

fn json_escape(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(escaped, "\\u{:04x}", u32::from(c));
            }
            c => escaped.push(c),
        }
    }
    escaped
}

fn parse_json_string_at(bytes: &[u8], start_quote: usize) -> Option<(String, usize)> {
    if bytes.get(start_quote) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = start_quote + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                let esc = *bytes.get(i)?;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'u' => {
                        let hex = std::str::from_utf8(bytes.get(i + 1..i + 5)?).ok()?;
                        let code = u32::from_str_radix(hex, 16).ok()?;
                        if let Some(ch) = char::from_u32(code) {
                            out.push(ch);
                        }
                        i += 4;
                    }
                    _ => return None,
                }
                i += 1;
            }
            _ => {
                let remaining = std::str::from_utf8(&bytes[i..]).ok()?;
                let ch = remaining.chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn extract_json_string_field(json: &str, target_key: &str) -> Option<String> {
    let bytes = json.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let (token, next_i) = parse_json_string_at(bytes, i)?;
            i = next_i;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if bytes.get(i) == Some(&b':') {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if token == target_key && bytes.get(i) == Some(&b'"') {
                    let (value, _) = parse_json_string_at(bytes, i)?;
                    return Some(value);
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn extract_prompt_source_text(prompt: &str) -> String {
    if let Some((_, quoted)) = prompt.split_once("\n\nText: \"")
        && let Some(inner) = quoted.strip_suffix('"')
    {
        return inner.to_string();
    }
    prompt.to_string()
}

// Minimal recursive-descent JSON value parser for inspecting OTLP HTTP/JSON payloads
// without adding extra dev-dependencies to `pdf-translator-cli`.
#[derive(Debug, Clone)]
enum JsonVal {
    Null,
    Bool,
    Num,
    Str(String),
    Array(Vec<Self>),
    Object(BTreeMap<String, Self>),
}

impl JsonVal {
    const fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    const fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(map) => map.get(key),
            _ => None,
        }
    }
}

fn parse_json(input: &[u8]) -> Option<JsonVal> {
    fn skip_ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }

    fn parse_val(b: &[u8], i: &mut usize) -> Option<JsonVal> {
        skip_ws(b, i);
        let ch = *b.get(*i)?;
        match ch {
            b'"' => {
                let (s, next) = parse_json_string_at(b, *i)?;
                *i = next;
                Some(JsonVal::Str(s))
            }
            b'[' => {
                *i += 1;
                let mut items = Vec::new();
                skip_ws(b, i);
                if b.get(*i) == Some(&b']') {
                    *i += 1;
                    return Some(JsonVal::Array(items));
                }
                loop {
                    items.push(parse_val(b, i)?);
                    skip_ws(b, i);
                    match b.get(*i)? {
                        b',' => *i += 1,
                        b']' => {
                            *i += 1;
                            return Some(JsonVal::Array(items));
                        }
                        _ => return None,
                    }
                }
            }
            b'{' => {
                *i += 1;
                let mut map = BTreeMap::new();
                skip_ws(b, i);
                if b.get(*i) == Some(&b'}') {
                    *i += 1;
                    return Some(JsonVal::Object(map));
                }
                loop {
                    skip_ws(b, i);
                    let (key, next) = parse_json_string_at(b, *i)?;
                    *i = next;
                    skip_ws(b, i);
                    if b.get(*i) != Some(&b':') {
                        return None;
                    }
                    *i += 1;
                    let val = parse_val(b, i)?;
                    map.insert(key, val);
                    skip_ws(b, i);
                    match b.get(*i)? {
                        b',' => *i += 1,
                        b'}' => {
                            *i += 1;
                            return Some(JsonVal::Object(map));
                        }
                        _ => return None,
                    }
                }
            }
            b't' => {
                if b.get(*i..*i + 4) == Some(b"true") {
                    *i += 4;
                    Some(JsonVal::Bool)
                } else {
                    None
                }
            }
            b'f' => {
                if b.get(*i..*i + 5) == Some(b"false") {
                    *i += 5;
                    Some(JsonVal::Bool)
                } else {
                    None
                }
            }
            b'n' => {
                if b.get(*i..*i + 4) == Some(b"null") {
                    *i += 4;
                    Some(JsonVal::Null)
                } else {
                    None
                }
            }
            b'-' | b'0'..=b'9' => {
                while *i < b.len()
                    && matches!(b[*i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                {
                    *i += 1;
                }
                Some(JsonVal::Num)
            }
            _ => None,
        }
    }

    let mut idx = 0;
    parse_val(input, &mut idx)
}

fn otlp_span_attr<'a>(span: &'a JsonVal, key: &str) -> Option<&'a JsonVal> {
    span.get("attributes")?
        .as_array()?
        .iter()
        .find(|attr| attr.get("key").and_then(JsonVal::as_str) == Some(key))
        .and_then(|attr| attr.get("value"))
}

fn extract_page_texts(pdf_path: &Path) -> Result<Vec<String>> {
    let doc = PdfDocument::from_file(pdf_path)?;
    let extractor = TextExtractor::new(&doc);
    let mut pages = Vec::with_capacity(doc.page_count());
    for index in 0..doc.page_count() {
        let page_index = doc.page_index(index)?;
        let blocks = extractor.extract_page_blocks(page_index)?;
        let text = blocks
            .into_iter()
            .map(|block| block.text)
            .collect::<Vec<_>>()
            .join("\n");
        pages.push(text);
    }
    Ok(pages)
}

fn assert_no_leftover_temp_files(dir: &Path) -> Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.contains(".tmp-"),
            "found leftover temporary file in {}: {name}",
            dir.display()
        );
    }
    Ok(())
}

#[tokio::test]
async fn dst_seeded_pages_parser_fuzzing_and_component_limit_boundary() -> Result<()> {
    let base_seed = dst_seed(DEFAULT_CLI_DST_SEED);
    let trials = dst_trials(6);
    let mut rng = SplitMix64::new(base_seed ^ 0xA101_0001);

    let dir = Arc::new(TestDir::new("pages-fuzz")?);
    let total_pages = 10_usize;
    let sources: Vec<String> = (1..=total_pages)
        .map(|p| format!("SourcePage{p:02} content"))
        .collect();
    let input_path = Arc::new(dir.path().join("input.pdf"));
    std::fs::write(input_path.as_ref(), build_synthetic_pdf(&sources)?)?;

    let server = Arc::new(
        MockOpenAiServer::start(Arc::new(|req| MockReply::Ok {
            delay: Duration::ZERO,
            translated: format!("TR[{}]", req.source_text),
        }))
        .await?,
    );

    // 1. Seeded valid --pages specs compared against a reference BTreeSet oracle.
    let mut valid_cases: Vec<(usize, String, Vec<usize>)> = Vec::with_capacity(trials);
    for trial in 0..trials {
        let comp_count = rng.range_usize(1, 7);
        let mut parts = Vec::with_capacity(comp_count);
        let mut expected = BTreeSet::new();
        for _ in 0..comp_count {
            if rng.range_usize(0, 2) == 0 {
                let p = rng.range_usize(1, total_pages + 1);
                parts.push(format!(" {p} "));
                expected.insert(p);
            } else {
                let a = rng.range_usize(1, total_pages + 1);
                let b = rng.range_usize(a, total_pages + 1);
                parts.push(format!("{a}-{b}"));
                for p in a..=b {
                    expected.insert(p);
                }
            }
        }
        valid_cases.push((trial, parts.join(","), expected.into_iter().collect()));
    }

    let valid_results: Vec<Result<()>> = stream::iter(valid_cases)
        .map(|(trial, spec, expected_pages)| {
            let dir = Arc::clone(&dir);
            let input_path = Arc::clone(&input_path);
            let server = Arc::clone(&server);
            async move {
                let out_path = dir.path().join(format!("valid-{trial}.pdf"));
                let out = dir
                    .cli_command()
                    .args([
                        input_path.to_str().unwrap(),
                        "-o",
                        out_path.to_str().unwrap(),
                        "--api-base",
                        server.base_url(),
                        "--pages",
                        &spec,
                        "--no-cache",
                    ])
                    .output()
                    .await?;
                assert!(
                    out.status.success(),
                    "DST_SEED={base_seed:#018x} trial={trial} spec={spec:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let extracted = extract_page_texts(&out_path)?;
                assert_eq!(
                    extracted.len(),
                    expected_pages.len(),
                    "DST_SEED={base_seed:#018x} trial={trial} spec={spec:?}: page count mismatch"
                );
                for (slot, page_num) in expected_pages.iter().enumerate() {
                    let needle = format!("TR[SourcePage{page_num:02} content]");
                    assert!(
                        extracted[slot].contains(&needle),
                        "DST_SEED={base_seed:#018x} trial={trial} spec={spec:?}: slot {slot} missing {needle:?}, got {:?}",
                        extracted[slot]
                    );
                }
                Ok(())
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    for res in valid_results {
        res?;
    }

    // 2. Seeded invalid --pages specs (zero, overflow, reversed, unicode, out of range) fail fast
    // with zero API calls and zero output files.
    server.clear_requests();
    let invalid_pool = [
        "0".to_string(),
        "0-3".to_string(),
        format!("{}-1", rng.range_usize(2, total_pages + 1)),
        format!("{}", total_pages + rng.range_usize(1, 50)),
        "1-999999999999999999999999999999".to_string(),
        "1,,2".to_string(),
        "1-2-3".to_string(),
        "١-٢".to_string(),
        "-1".to_string(),
        "   ".to_string(),
    ];
    let invalid_results: Vec<Result<()>> = stream::iter(invalid_pool.into_iter().enumerate())
        .map(|(idx, spec)| {
            let dir = Arc::clone(&dir);
            let input_path = Arc::clone(&input_path);
            let server = Arc::clone(&server);
            async move {
                let out_path = dir.path().join(format!("invalid-{idx}.pdf"));
                let pages_arg = format!("--pages={spec}");
                let out = dir
                    .cli_command()
                    .args([
                        input_path.to_str().unwrap(),
                        "-o",
                        out_path.to_str().unwrap(),
                        "--api-base",
                        server.base_url(),
                        pages_arg.as_str(),
                        "--no-cache",
                    ])
                    .output()
                    .await?;
                assert!(
                    !out.status.success(),
                    "DST_SEED={base_seed:#018x} invalid spec {spec:?} unexpectedly succeeded"
                );
                assert!(!out_path.exists());
                Ok(())
            }
        })
        .buffer_unordered(4)
        .collect()
        .await;
    for res in invalid_results {
        res?;
    }
    assert!(
        server.requests().is_empty(),
        "DST_SEED={base_seed:#018x}: invalid --pages specs must fail before calling translator API"
    );

    // 3. Exact MAX_PAGE_RANGE_COMPONENTS (4096) boundary: 4096 succeeds, 4097 fails before API call.
    let spec_4096 = vec!["1"; MAX_PAGE_RANGE_COMPONENTS].join(",");
    let out_4096 = dir.path().join("boundary-4096.pdf");
    let res_4096 = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            out_4096.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--pages",
            &spec_4096,
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        res_4096.status.success(),
        "4096 components must succeed: {}",
        String::from_utf8_lossy(&res_4096.stderr)
    );
    assert_eq!(extract_page_texts(&out_4096)?.len(), 1);

    server.clear_requests();
    let spec_4097 = vec!["1"; MAX_PAGE_RANGE_COMPONENTS + 1].join(",");
    let out_4097 = dir.path().join("boundary-4097.pdf");
    let res_4097 = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            out_4097.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--pages",
            &spec_4097,
            "--no-cache",
        ])
        .output()
        .await?;
    let stderr_4097 = String::from_utf8_lossy(&res_4097.stderr);
    assert!(!res_4097.status.success());
    assert!(
        stderr_4097.contains("exceeds the maximum of 4096 components"),
        "unexpected 4097 stderr: {stderr_4097}"
    );
    assert!(!out_4097.exists());
    assert!(server.requests().is_empty());

    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

#[tokio::test]
async fn dst_seeded_fallback_original_multipage_warnings_and_preservation() -> Result<()> {
    let base_seed = dst_seed(DEFAULT_CLI_DST_SEED);
    let mut rng = SplitMix64::new(base_seed ^ 0xB202_0002);

    let dir = TestDir::new("fallback-warn")?;
    let total_pages = 5_usize;
    let sources: Vec<String> = (1..=total_pages)
        .map(|p| format!("FallbackDoc Page{p} Original"))
        .collect();
    let input_path = dir.path().join("input.pdf");
    std::fs::write(&input_path, build_synthetic_pdf(&sources)?)?;

    let first_bad = rng.range_usize(1, total_pages + 1);
    let mut second_bad = rng.range_usize(1, total_pages + 1);
    while second_bad == first_bad {
        second_bad = (second_bad % total_pages) + 1;
    }
    let mut bad_pages = [first_bad, second_bad];
    bad_pages.sort_unstable();
    let bad_set: HashSet<usize> = bad_pages.into_iter().collect();

    let bad_set_handler = bad_set.clone();
    let server = MockOpenAiServer::start(Arc::new(move |req| {
        let is_bad = bad_set_handler
            .iter()
            .any(|p| req.source_text.contains(&format!("Page{p} ")));
        if is_bad {
            MockReply::Ok {
                delay: Duration::ZERO,
                translated: format!("Uncovered emoji trigger 💩 {}", req.source_text),
            }
        } else {
            MockReply::Ok {
                delay: Duration::ZERO,
                translated: format!("TRANSLATED[{}]", req.source_text),
            }
        }
    }))
    .await?;

    let output_path = dir.path().join("out-fallback.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--concurrency",
            "3",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "DST_SEED={base_seed:#018x}: CLI fallback run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected_warning = format!(
        "warning: 2 page(s) fell back to untranslated original: {}, {}",
        bad_pages[0], bad_pages[1]
    );
    assert!(
        stdout.contains(&expected_warning),
        "DST_SEED={base_seed:#018x}: stdout missing fallback summary {expected_warning:?}; got: {stdout}"
    );

    let pages = extract_page_texts(&output_path)?;
    assert_eq!(pages.len(), total_pages);
    for p in 1..=total_pages {
        let text = &pages[p - 1];
        if bad_set.contains(&p) {
            assert!(
                text.contains(&format!("FallbackDoc Page{p} Original"))
                    && !text.contains("TRANSLATED["),
                "DST_SEED={base_seed:#018x}: fallback page {p} corrupted: {text:?}"
            );
        } else {
            assert!(
                text.contains(&format!("TRANSLATED[FallbackDoc Page{p} Original]")),
                "DST_SEED={base_seed:#018x}: translated sibling page {p} missing translation: {text:?}"
            );
        }
    }

    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

#[tokio::test]
async fn dst_concurrent_cli_processes_shared_disk_cache_contention() -> Result<()> {
    let base_seed = dst_seed(DEFAULT_CLI_DST_SEED);
    let mut rng = SplitMix64::new(base_seed ^ 0xC303_0003);

    let dir = Arc::new(TestDir::new("cache-contention")?);
    let sources: Vec<String> = (1..=4)
        .map(|p| format!("Contention page {p} source"))
        .collect();
    let input_path = Arc::new(dir.path().join("shared.pdf"));
    std::fs::write(input_path.as_ref(), build_synthetic_pdf(&sources)?)?;

    let delays: Vec<u64> = (0..4).map(|_| rng.range_u64(5, 35)).collect();
    let server = MockOpenAiServer::start(Arc::new(move |req| {
        let page_idx = (1..=4)
            .find(|p| req.source_text.contains(&format!("page {p} ")))
            .unwrap_or(1)
            - 1;
        MockReply::Ok {
            delay: Duration::from_millis(delays[page_idx]),
            translated: format!("SHARED_TR[{}]", req.source_text),
        }
    }))
    .await?;

    let cache_dir = dir.path().join("shared-disk-cache");
    let config_path = Arc::new(dir.path().join("shared-cache.toml"));
    std::fs::write(
        config_path.as_ref(),
        format!(
            "source_lang = \"fr\"\ntarget_lang = \"en\"\n\n[translator]\napi_base = \"{}\"\nmodel = \"contention-model\"\n\n[cache]\nmemory_enabled = true\ndisk_enabled = true\ndisk_path = \"{}\"\n",
            server.base_url(),
            cache_dir.display()
        ),
    )?;

    let worker_count = 4_usize;
    let handles: Vec<JoinHandle<Result<PathBuf>>> = (0..worker_count)
        .map(|worker_id| {
            let dir = Arc::clone(&dir);
            let input_path = Arc::clone(&input_path);
            let config_path = Arc::clone(&config_path);
            tokio::spawn(async move {
                let out_path = dir.path().join(format!("worker-{worker_id}.pdf"));
                let out = dir
                    .cli_command()
                    .args([
                        input_path.to_str().unwrap(),
                        "-o",
                        out_path.to_str().unwrap(),
                        "--config",
                        config_path.to_str().unwrap(),
                        "--concurrency",
                        "2",
                    ])
                    .output()
                    .await?;
                assert!(
                    out.status.success(),
                    "DST_SEED={base_seed:#018x} worker={worker_id} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                Ok(out_path)
            })
        })
        .collect();

    for handle in handles {
        let out_path = handle.await??;
        let pages = extract_page_texts(&out_path)?;
        assert_eq!(pages.len(), 4);
        for (idx, text) in pages.iter().enumerate() {
            let expected = format!("SHARED_TR[Contention page {} source]", idx + 1);
            assert!(
                text.contains(&expected),
                "DST_SEED={base_seed:#018x} {} page {} missing {expected:?}: {text:?}",
                out_path.display(),
                idx + 1
            );
        }
    }

    assert_no_leftover_temp_files(dir.path())?;
    assert_no_leftover_temp_files(&cache_dir)?;
    assert_no_leftover_temp_files(&cache_dir.join("blocks"))?;

    // Subsequent run must hit the populated shared disk cache with zero API requests.
    server.clear_requests();
    let warm_out = dir.path().join("warm-hit.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            warm_out.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "warm cache run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        server.requests().is_empty(),
        "DST_SEED={base_seed:#018x}: expected 0 API calls on warm disk cache, got {}",
        server.requests().len()
    );
    assert_eq!(extract_page_texts(&warm_out)?.len(), 4);
    Ok(())
}

#[tokio::test]
async fn dst_clean_cancellation_leaves_no_partial_pdf_or_temp_files() -> Result<()> {
    let dir = TestDir::new("cancel-clean")?;
    let input_path = dir.path().join("cancel.pdf");
    let sources: Vec<String> = (1..=3)
        .map(|p| format!("Cancellation page {p} source"))
        .collect();
    std::fs::write(&input_path, build_synthetic_pdf(&sources)?)?;

    let first_req_seen = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let seen_clone = Arc::clone(&first_req_seen);
    let release_clone = Arc::clone(&release);
    let server = MockOpenAiServer::start(Arc::new(move |_req| MockReply::Hold {
        seen: Arc::clone(&seen_clone),
        release: Arc::clone(&release_clone),
    }))
    .await?;

    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&out_dir)?;
    let output_path = out_dir.join("cancelled.pdf");
    let cache_dir = dir.path().join("cancel-cache");
    let config_path = dir.path().join("cancel.toml");
    std::fs::write(
        &config_path,
        format!(
            "source_lang = \"fr\"\ntarget_lang = \"en\"\n\n[translator]\napi_base = \"{}\"\nmodel = \"cancel-model\"\n\n[cache]\nmemory_enabled = true\ndisk_enabled = true\ndisk_path = \"{}\"\n",
            server.base_url(),
            cache_dir.display()
        ),
    )?;

    let mut child = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--concurrency",
            "2",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;

    tokio::time::timeout(Duration::from_secs(10), first_req_seen.notified())
        .await
        .context("timed out waiting for CLI to enter in-flight translation")?;

    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await;
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill().await;
    }

    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .context("CLI did not terminate promptly after cancellation signal")??;
    release.notify_waiters();

    assert!(
        !status.success(),
        "cancelled CLI must not exit with success"
    );
    assert!(
        !output_path.exists(),
        "cancelled CLI left behind partial output PDF"
    );
    assert_no_leftover_temp_files(&out_dir)?;
    assert_no_leftover_temp_files(&cache_dir)?;
    assert_no_leftover_temp_files(&cache_dir.join("blocks"))?;
    Ok(())
}

#[tokio::test]
async fn dst_cli_otlp_e2e_collector_trace_headers_and_traceparent() -> Result<()> {
    type CapturedOtlpRequest = (String, HashMap<String, String>, JsonVal);

    let dir = TestDir::new("cli-otlp")?;
    let input_path = dir.path().join("otlp.pdf");
    let sources = vec![
        "CLI OTLP page one".to_string(),
        "CLI OTLP page two".to_string(),
    ];
    std::fs::write(&input_path, build_synthetic_pdf(&sources)?)?;

    // Mock OTLP HTTP/JSON collector recording exact request line, headers, and parsed JSON body.
    let otlp_listener = TcpListener::bind("127.0.0.1:0").await?;
    let otlp_addr = otlp_listener.local_addr()?;
    let captured: Arc<Mutex<Vec<CapturedOtlpRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_loop = Arc::clone(&captured);
    let collector_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = otlp_listener.accept().await {
            let captured_conn = Arc::clone(&captured_loop);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                if let Ok(Some((req_line, headers, body))) =
                    read_http_message(&mut stream, &mut buf).await
                {
                    if let Some(json) = parse_json(&body) {
                        captured_conn
                            .lock()
                            .unwrap()
                            .push((req_line, headers, json));
                    }
                    let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = stream.write_all(resp).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });

    let llm_server = MockOpenAiServer::start(Arc::new(|req| MockReply::Ok {
        delay: Duration::ZERO,
        translated: format!("OTLP_TR[{}]", req.source_text),
    }))
    .await?;

    let output_path = dir.path().join("otlp-out.pdf");
    let out = dir
        .cli_command()
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:1/wrong")
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("http://{otlp_addr}/custom/cli-traces"),
        )
        .env(
            "OTEL_EXPORTER_OTLP_HEADERS",
            "Authorization=Bearer%20cli-otlp-token,X-Scope=dst%2Ccli",
        )
        .env("OTEL_SERVICE_NAME", "pdf-translate-dst")
        .args([
            input_path.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
            "--api-base",
            llm_server.base_url(),
            "--concurrency",
            "2",
            "--no-cache",
        ])
        .output()
        .await?;
    collector_task.abort();

    assert!(
        out.status.success(),
        "CLI OTLP run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(extract_page_texts(&output_path)?.len(), 2);

    let otlp_requests = captured.lock().unwrap().clone();
    assert!(
        !otlp_requests.is_empty(),
        "mock OTLP collector received zero trace requests"
    );

    let mut spans_by_name: HashMap<String, Vec<JsonVal>> = HashMap::new();
    let mut saw_service_name = false;
    for (req_line, headers, payload) in &otlp_requests {
        assert!(
            req_line.starts_with("POST /custom/cli-traces HTTP/1.1"),
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT precedence/path violated: {req_line}"
        );
        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("Bearer cli-otlp-token")
        );
        assert_eq!(headers.get("x-scope").map(String::as_str), Some("dst,cli"));

        let resource_spans = payload
            .get("resourceSpans")
            .and_then(JsonVal::as_array)
            .expect("resourceSpans");
        for rs in resource_spans {
            if let Some(attrs) = rs
                .get("resource")
                .and_then(|r| r.get("attributes"))
                .and_then(JsonVal::as_array)
            {
                for attr in attrs {
                    if attr.get("key").and_then(JsonVal::as_str) == Some("service.name")
                        && attr
                            .get("value")
                            .and_then(|v| v.get("stringValue"))
                            .and_then(JsonVal::as_str)
                            == Some("pdf-translate-dst")
                    {
                        saw_service_name = true;
                    }
                }
            }
            for ss in rs
                .get("scopeSpans")
                .and_then(JsonVal::as_array)
                .unwrap_or(&[])
            {
                for span in ss.get("spans").and_then(JsonVal::as_array).unwrap_or(&[]) {
                    if let Some(name) = span.get("name").and_then(JsonVal::as_str) {
                        spans_by_name
                            .entry(name.to_owned())
                            .or_default()
                            .push(span.clone());
                    }
                }
            }
        }
    }
    assert!(
        saw_service_name,
        "missing OTEL_SERVICE_NAME resource attribute"
    );

    let observed: HashSet<&str> = spans_by_name.keys().map(String::as_str).collect();
    for required in [
        "translate_document",
        "pdf_parse",
        "cli_translate_page",
        "translate_page",
        "extract_blocks",
        "translate_blocks",
        "llm_translate",
        "llm_http_attempt",
        "pdf_overlay",
        "font_subset",
        "combine_pdf",
        "combine_pdfs",
        "write_output",
    ] {
        assert!(
            observed.contains(required),
            "CLI OTLP trace missing span `{required}`; observed: {observed:?}"
        );
    }

    let doc_span = &spans_by_name["translate_document"][0];
    let root_trace_id = doc_span
        .get("traceId")
        .and_then(JsonVal::as_str)
        .expect("root traceId");
    let doc_span_id = doc_span
        .get("spanId")
        .and_then(JsonVal::as_str)
        .expect("doc spanId");
    assert!(doc_span.get("parentSpanId").is_none());
    assert_eq!(
        otlp_span_attr(doc_span, "total_pages")
            .and_then(|v| v.get("intValue"))
            .and_then(JsonVal::as_str),
        Some("2")
    );
    assert_eq!(
        otlp_span_attr(doc_span, "selected_pages")
            .and_then(|v| v.get("intValue"))
            .and_then(JsonVal::as_str),
        Some("2")
    );

    // Every exported span across the entire CLI run (including pdf_parse) must share
    // one single unbroken traceId rooted at translate_document.
    let mut all_trace_ids = HashSet::new();
    for (name, spans) in &spans_by_name {
        for span in spans {
            let tid = span
                .get("traceId")
                .and_then(JsonVal::as_str)
                .unwrap_or_else(|| panic!("span `{name}` missing traceId"));
            all_trace_ids.insert(tid);
            assert_eq!(
                tid, root_trace_id,
                "span `{name}` broke single-trace propagation"
            );
        }
    }
    assert_eq!(
        all_trace_ids.len(),
        1,
        "expected exactly 1 traceId across all CLI spans, got {all_trace_ids:?}"
    );

    let pdf_parse_spans = &spans_by_name["pdf_parse"];
    assert_eq!(pdf_parse_spans.len(), 1);
    assert_eq!(
        pdf_parse_spans[0]
            .get("parentSpanId")
            .and_then(JsonVal::as_str),
        Some(doc_span_id),
        "pdf_parse must be a direct child of translate_document"
    );

    let combine_pdf_span = &spans_by_name["combine_pdf"][0];
    assert_eq!(
        combine_pdf_span
            .get("parentSpanId")
            .and_then(JsonVal::as_str),
        Some(doc_span_id)
    );
    let combine_pdf_id = combine_pdf_span
        .get("spanId")
        .and_then(JsonVal::as_str)
        .unwrap();
    assert_eq!(
        spans_by_name["combine_pdfs"][0]
            .get("parentSpanId")
            .and_then(JsonVal::as_str),
        Some(combine_pdf_id)
    );
    assert_eq!(
        spans_by_name["write_output"][0]
            .get("parentSpanId")
            .and_then(JsonVal::as_str),
        Some(doc_span_id)
    );

    // Verify outbound W3C traceparent headers on LLM requests match exported attempt spans.
    let attempt_span_ids: HashSet<&str> = spans_by_name["llm_http_attempt"]
        .iter()
        .filter_map(|s| s.get("spanId").and_then(JsonVal::as_str))
        .collect();
    let llm_reqs = llm_server.requests();
    assert_eq!(llm_reqs.len(), 2);
    for req in &llm_reqs {
        let tp = req
            .traceparent
            .as_deref()
            .expect("CLI LLM request missing W3C traceparent");
        let (tid, sid) = parse_traceparent(tp).expect("valid W3C traceparent");
        assert_eq!(format!("{:032x}", tid.get()), root_trace_id);
        let sid_hex = format!("{:016x}", sid.get());
        assert!(
            attempt_span_ids.contains(sid_hex.as_str()),
            "traceparent span_id {sid_hex} not in exported llm_http_attempt spans {attempt_span_ids:?}"
        );
    }

    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

fn build_multiblock_single_page_pdf(blocks: &[&str]) -> Vec<u8> {
    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = vec![0_usize];
    let mut push_object = |pdf: &mut Vec<u8>, id: usize, body: &[u8]| {
        offsets.push(pdf.len());
        let _ = writeln!(pdf, "{id} 0 obj");
        pdf.extend_from_slice(body);
        pdf.extend_from_slice(b"\nendobj\n");
    };

    push_object(&mut pdf, 1, b"<< /Type /Catalog /Pages 2 0 R >>");
    push_object(&mut pdf, 2, b"<< /Type /Pages /Kids [ 4 0 R ] /Count 1 >>");
    push_object(
        &mut pdf,
        3,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    );
    push_object(
        &mut pdf,
        4,
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents 5 0 R >>",
    );

    let mut stream_data = String::new();
    for (idx, line) in blocks.iter().enumerate() {
        let y = 700_i64 - i64::try_from(idx).unwrap() * 90;
        let _ = writeln!(
            stream_data,
            "BT /F1 14 Tf 1 0 0 1 72 {y} Tm ({}) Tj ET",
            escape_pdf_literal(line)
        );
    }
    let stream_obj = format!(
        "<< /Length {} >>\nstream\n{}endstream",
        stream_data.len(),
        stream_data
    );
    push_object(&mut pdf, 5, stream_obj.as_bytes());

    let xref_offset = pdf.len();
    let _ = writeln!(pdf, "xref");
    let _ = writeln!(pdf, "0 {}", offsets.len());
    pdf.extend_from_slice(b"0000000000 65535 f \n");
    for offset in &offsets[1..] {
        let _ = writeln!(pdf, "{offset:010} 00000 n ");
    }
    let _ = writeln!(
        pdf,
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF",
        offsets.len()
    );
    pdf
}

#[tokio::test]
async fn dst_cli_multiblock_page_batches_single_request_and_exports_batch_otlp_span() -> Result<()>
{
    type CapturedOtlpRequest = (String, HashMap<String, String>, JsonVal);

    let dir = TestDir::new("cli-batch-otlp")?;
    let input_path = dir.path().join("multiblock.pdf");
    std::fs::write(
        &input_path,
        build_multiblock_single_page_pdf(&[
            "CLI Batch Heading",
            "CLI Batch Paragraph One",
            "CLI Batch Paragraph Two",
            "CLI Batch Heading",
        ]),
    )?;

    let otlp_listener = TcpListener::bind("127.0.0.1:0").await?;
    let otlp_addr = otlp_listener.local_addr()?;
    let captured: Arc<Mutex<Vec<CapturedOtlpRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_loop = Arc::clone(&captured);
    let collector_task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = otlp_listener.accept().await {
            let captured_conn = Arc::clone(&captured_loop);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                if let Ok(Some((req_line, headers, body))) =
                    read_http_message(&mut stream, &mut buf).await
                {
                    if let Some(json) = parse_json(&body) {
                        captured_conn
                            .lock()
                            .unwrap()
                            .push((req_line, headers, json));
                    }
                    let resp = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                    let _ = stream.write_all(resp).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });

    let llm_server = MockOpenAiServer::start(Arc::new(|req| {
        if let Some((_, json_part)) = req.raw_prompt.split_once("\n\nInput JSON:\n")
            && let Some(parsed) = parse_json(json_part.trim().as_bytes())
            && let Some(items) = parsed.get("items").and_then(JsonVal::as_array)
        {
            let mut entries = Vec::with_capacity(items.len());
            for (idx, item) in items.iter().enumerate() {
                let text = item.get("text").and_then(JsonVal::as_str).unwrap_or("");
                entries.push(format!(
                    "{{\"id\":{idx},\"text\":\"{}\"}}",
                    json_escape(&format!("BATCH_TR[{text}]"))
                ));
            }
            return MockReply::Ok {
                delay: Duration::ZERO,
                translated: format!("{{\"translations\":[{}]}}", entries.join(",")),
            };
        }
        MockReply::Ok {
            delay: Duration::ZERO,
            translated: format!("SINGLE_TR[{}]", req.source_text),
        }
    }))
    .await?;

    let output_path = dir.path().join("multiblock-out.pdf");
    let out = dir
        .cli_command()
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("http://{otlp_addr}/v1/traces"),
        )
        .env("OTEL_SERVICE_NAME", "pdf-translate-batch-dst")
        .args([
            input_path.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
            "--api-base",
            llm_server.base_url(),
            "--no-cache",
        ])
        .output()
        .await?;
    collector_task.abort();

    assert!(
        out.status.success(),
        "CLI multi-block batch run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let llm_reqs = llm_server.requests();
    assert_eq!(
        llm_reqs.len(),
        1,
        "4-block page with 1 duplicate must issue exactly 1 batched HTTP request"
    );
    assert_eq!(
        llm_reqs[0].response_format_type.as_deref(),
        Some("json_schema")
    );

    let pages = extract_page_texts(&output_path)?;
    assert_eq!(pages.len(), 1);
    for needle in [
        "BATCH_TR[CLI Batch Heading]",
        "BATCH_TR[CLI Batch Paragraph One]",
        "BATCH_TR[CLI Batch Paragraph Two]",
    ] {
        assert!(
            pages[0].contains(needle),
            "CLI batched output missing {needle:?}: {:?}",
            pages[0]
        );
    }

    let mut spans_by_name: HashMap<String, Vec<JsonVal>> = HashMap::new();
    for (_, _, payload) in captured.lock().unwrap().iter() {
        for rs in payload
            .get("resourceSpans")
            .and_then(JsonVal::as_array)
            .unwrap_or(&[])
        {
            for ss in rs
                .get("scopeSpans")
                .and_then(JsonVal::as_array)
                .unwrap_or(&[])
            {
                for span in ss.get("spans").and_then(JsonVal::as_array).unwrap_or(&[]) {
                    if let Some(name) = span.get("name").and_then(JsonVal::as_str) {
                        spans_by_name
                            .entry(name.to_owned())
                            .or_default()
                            .push(span.clone());
                    }
                }
            }
        }
    }

    let doc_span = &spans_by_name["translate_document"][0];
    let doc_trace_id = doc_span
        .get("traceId")
        .and_then(JsonVal::as_str)
        .expect("root traceId");
    let doc_span_id = doc_span
        .get("spanId")
        .and_then(JsonVal::as_str)
        .expect("doc spanId");

    let mut all_trace_ids = HashSet::new();
    for (name, spans) in &spans_by_name {
        for span in spans {
            let tid = span
                .get("traceId")
                .and_then(JsonVal::as_str)
                .unwrap_or_else(|| panic!("span `{name}` missing traceId"));
            all_trace_ids.insert(tid);
            assert_eq!(
                tid, doc_trace_id,
                "span `{name}` broke single-trace propagation"
            );
        }
    }
    assert_eq!(all_trace_ids.len(), 1);
    assert_eq!(
        spans_by_name["pdf_parse"][0]
            .get("parentSpanId")
            .and_then(JsonVal::as_str),
        Some(doc_span_id)
    );

    let blocks_span = &spans_by_name["translate_blocks"][0];
    let batch_span = &spans_by_name["llm_translate_batch"][0];
    let attempt_span = &spans_by_name["llm_http_attempt"][0];
    let batch_response_format = otlp_span_attr(batch_span, "response_format")
        .and_then(|v| v.get("stringValue"))
        .and_then(JsonVal::as_str);
    assert_eq!(batch_response_format, Some("json_schema"));
    assert_eq!(
        batch_span.get("parentSpanId").and_then(JsonVal::as_str),
        blocks_span.get("spanId").and_then(JsonVal::as_str)
    );
    assert_eq!(
        attempt_span.get("parentSpanId").and_then(JsonVal::as_str),
        batch_span.get("spanId").and_then(JsonVal::as_str)
    );
    let tp = llm_reqs[0]
        .traceparent
        .as_deref()
        .expect("CLI batch request missing W3C traceparent");
    let (tid, sid) = parse_traceparent(tp).expect("valid W3C traceparent");
    assert_eq!(format!("{:032x}", tid.get()), doc_trace_id);
    assert_eq!(
        Some(format!("{:016x}", sid.get()).as_str()),
        attempt_span.get("spanId").and_then(JsonVal::as_str)
    );

    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

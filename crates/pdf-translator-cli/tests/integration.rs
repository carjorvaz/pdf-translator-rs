#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use pdf_translator_core::{PdfDocument, TextExtractor};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::Command;
use tokio::task::JoinHandle;

const CLI_BIN: &str = env!("CARGO_BIN_EXE_pdf-translate");
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;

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
            "pdf-translate-cli-{label}-{}-{nanos}-{id}",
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

    fn xdg_config(&self) -> &Path {
        &self.xdg_config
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

fn build_synthetic_pdf(page_texts: &[&str]) -> Result<Vec<u8>> {
    if page_texts.is_empty() {
        bail!("synthetic PDF requires at least one page");
    }

    let mut pdf = Vec::new();
    pdf.extend_from_slice(b"%PDF-1.4\n");

    let mut offsets = vec![0usize];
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
struct RecordedRequest {
    path: String,
    authorization: Option<String>,
    model: Option<String>,
    source_text: String,
}

#[derive(Debug, Clone)]
enum MockReply {
    Ok { delay: Duration, translated: String },
    Error { status: u16, body: String },
}

impl MockReply {
    fn ok(delay: Duration, translated: impl Into<String>) -> Self {
        Self::Ok {
            delay,
            translated: translated.into(),
        }
    }

    fn error(status: u16, body: impl Into<String>) -> Self {
        Self::Error {
            status,
            body: body.into(),
        }
    }
}

type ReplyHandler = Arc<dyn Fn(&RecordedRequest) -> MockReply + Send + Sync>;

struct MockOpenAiServer {
    base_url: String,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    max_in_flight: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockOpenAiServer {
    async fn start(handler: ReplyHandler) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}/v1");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));

        let loop_requests = Arc::clone(&requests);
        let loop_in_flight = Arc::clone(&in_flight);
        let loop_max_in_flight = Arc::clone(&max_in_flight);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let req_log = Arc::clone(&loop_requests);
                let active = Arc::clone(&loop_in_flight);
                let peak = Arc::clone(&loop_max_in_flight);
                let reply_fn = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _ = handle_http_connection(stream, req_log, active, peak, reply_fn).await;
                });
            }
        });

        Ok(Self {
            base_url,
            requests,
            max_in_flight,
            task,
        })
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn clear_stats(&self) {
        self.requests.lock().unwrap().clear();
        self.max_in_flight.store(0, Ordering::SeqCst);
    }

    fn max_in_flight(&self) -> usize {
        self.max_in_flight.load(Ordering::SeqCst)
    }
}

impl Drop for MockOpenAiServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl InFlightGuard {
    fn enter(counter: Arc<AtomicUsize>, peak: &AtomicUsize) -> Self {
        let current = counter.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(current, Ordering::SeqCst);
        Self { counter }
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn handle_http_connection(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    in_flight: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
    handler: ReplyHandler,
) -> Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let header_end = loop {
            if let Some(pos) = find_header_end(&buffer) {
                break pos;
            }
            if buffer.len() > MAX_HTTP_HEADER_BYTES {
                bail!("HTTP request headers exceeded limit");
            }
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                return Ok(());
            }
            buffer.extend_from_slice(&chunk[..read]);
        };

        let header_text = std::str::from_utf8(&buffer[..header_end])?;
        let mut lines = header_text.split("\r\n");
        let request_line = lines.next().context("missing HTTP request line")?;
        let mut parts = request_line.split_whitespace();
        let _method = parts.next().context("missing HTTP method")?;
        let path = parts.next().context("missing HTTP path")?.to_string();

        let mut content_length: usize = 0;
        let mut authorization: Option<String> = None;
        let mut close_requested = false;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                let value = value.trim();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse::<usize>()?;
                } else if name.eq_ignore_ascii_case("authorization") {
                    authorization = Some(value.to_string());
                } else if name.eq_ignore_ascii_case("connection")
                    && value.eq_ignore_ascii_case("close")
                {
                    close_requested = true;
                }
            }
        }

        if content_length > MAX_HTTP_BODY_BYTES {
            bail!("HTTP request body exceeded limit");
        }

        let body_start = header_end + 4;
        let message_end = body_start + content_length;
        while buffer.len() < message_end {
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                bail!("unexpected EOF while reading HTTP body");
            }
            buffer.extend_from_slice(&chunk[..read]);
        }

        let body = String::from_utf8(buffer[body_start..message_end].to_vec())?;
        buffer.drain(..message_end);

        let model = extract_json_string_field(&body, "model");
        let prompt = extract_json_string_field(&body, "content").unwrap_or_default();
        let source_text = extract_prompt_source_text(&prompt);

        let recorded = RecordedRequest {
            path,
            authorization,
            model,
            source_text,
        };
        requests.lock().unwrap().push(recorded.clone());

        let reply = {
            let _guard = InFlightGuard::enter(Arc::clone(&in_flight), &max_in_flight);
            let reply = handler(&recorded);
            if let MockReply::Ok { delay, .. } = &reply
                && !delay.is_zero()
            {
                tokio::time::sleep(*delay).await;
            }
            reply
        };

        let (status_line, response_body) = match reply {
            MockReply::Ok { translated, .. } => (
                "200 OK",
                format!(
                    "{{\"choices\":[{{\"message\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}",
                    json_escape(&translated)
                ),
            ),
            MockReply::Error { status, body } => {
                let reason = match status {
                    400 => "400 Bad Request",
                    401 => "401 Unauthorized",
                    _ => "500 Internal Server Error",
                };
                (reason, body)
            }
        };
        let connection_header = if close_requested {
            "close"
        } else {
            "keep-alive"
        };
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {connection_header}\r\n\r\n{response_body}",
            response_body.len()
        );
        stream.write_all(response.as_bytes()).await?;
        stream.flush().await?;

        if close_requested {
            return Ok(());
        }
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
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

async fn pdftotext_page_texts(pdf_path: &Path) -> Option<Vec<String>> {
    let output = Command::new("pdftotext")
        .arg(pdf_path)
        .arg("-")
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let mut pages: Vec<String> = raw.split('\u{000C}').map(str::to_string).collect();
    if pages.last().is_some_and(|page| page.trim().is_empty()) {
        pages.pop();
    }
    Some(pages)
}

fn assert_no_leftover_temp_files(dir: &Path) -> Result<()> {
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

fn default_echo_handler() -> ReplyHandler {
    Arc::new(|req| MockReply::ok(Duration::ZERO, format!("TRANSLATED[{}]", req.source_text)))
}

#[tokio::test]
async fn parse_page_range_accepts_single_range_and_comma_lists() -> Result<()> {
    let dir = TestDir::new("page-range-ok")?;
    let input_path = dir.path().join("input.pdf");
    let pdf_bytes = build_synthetic_pdf(&[
        "Source alpha page one",
        "Source beta page two",
        "Source gamma page three",
        "Source delta page four",
    ])?;
    std::fs::write(&input_path, &pdf_bytes)?;

    let server = MockOpenAiServer::start(default_echo_handler()).await?;

    let single_out = dir.path().join("single.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            single_out.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--pages",
            "2",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "single page failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pages = extract_page_texts(&single_out)?;
    assert_eq!(pages.len(), 1);
    assert!(
        pages[0].contains("TRANSLATED[Source beta page two]"),
        "unexpected single page text: {pages:?}"
    );

    let range_out = dir.path().join("range.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            range_out.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--pages",
            "2-4",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "inclusive range failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pages = extract_page_texts(&range_out)?;
    assert_eq!(pages.len(), 3);
    assert!(pages[0].contains("TRANSLATED[Source beta page two]"));
    assert!(pages[1].contains("TRANSLATED[Source gamma page three]"));
    assert!(pages[2].contains("TRANSLATED[Source delta page four]"));

    let list_out = dir.path().join("list.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            list_out.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--pages",
            "4,1-2,2",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "comma list failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pages = extract_page_texts(&list_out)?;
    assert_eq!(pages.len(), 3);
    assert!(pages[0].contains("TRANSLATED[Source alpha page one]"));
    assert!(pages[1].contains("TRANSLATED[Source beta page two]"));
    assert!(pages[2].contains("TRANSLATED[Source delta page four]"));

    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

#[tokio::test]
async fn parse_page_range_rejects_invalid_zero_reversed_and_out_of_bounds() -> Result<()> {
    let dir = TestDir::new("page-range-err")?;
    let input_path = dir.path().join("input.pdf");
    let pdf_bytes = build_synthetic_pdf(&[
        "Source alpha page one",
        "Source beta page two",
        "Source gamma page three",
        "Source delta page four",
    ])?;
    std::fs::write(&input_path, &pdf_bytes)?;

    let server = MockOpenAiServer::start(default_echo_handler()).await?;

    let cases = [
        ("", "Page range cannot be empty"),
        ("   ", "Page range cannot be empty"),
        ("0", "Page numbers start at 1"),
        ("0-2", "Page numbers start at 1"),
        ("3-1", "Page range is reversed"),
        ("5", "out of range"),
        ("1,5", "out of range"),
        ("1,,2", "empty component"),
        ("1--2", "Invalid page range"),
        ("-2", "Invalid page range"),
        ("2-", "Invalid page range"),
        ("abc", "Invalid page number"),
    ];

    for (idx, (spec, expected_err)) in cases.iter().enumerate() {
        let output_path = dir.path().join(format!("rejected-{idx}.pdf"));
        let pages_arg = format!("--pages={spec}");
        let out = dir
            .cli_command()
            .args([
                input_path.to_str().unwrap(),
                "-o",
                output_path.to_str().unwrap(),
                "--api-base",
                server.base_url(),
                pages_arg.as_str(),
                "--no-cache",
            ])
            .output()
            .await?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "spec '{spec}' unexpectedly succeeded"
        );
        assert!(
            stderr.contains(expected_err),
            "spec '{spec}' expected error containing '{expected_err}', got: {stderr}"
        );
        assert!(
            !output_path.exists(),
            "rejected spec '{spec}' created output file"
        );
    }

    assert!(
        server.requests().is_empty(),
        "invalid page specs should fail before calling translator API"
    );
    Ok(())
}

#[tokio::test]
async fn reject_input_alias_blocks_identical_and_symlink_paths() -> Result<()> {
    let dir = TestDir::new("alias")?;
    let input_path = dir.path().join("input.pdf");
    let original_bytes = build_synthetic_pdf(&["Original protected document text"])?;
    std::fs::write(&input_path, &original_bytes)?;

    let server = MockOpenAiServer::start(default_echo_handler()).await?;

    let mut alias_targets = vec![input_path.clone()];

    #[cfg(unix)]
    {
        let symlink_path = dir.path().join("input-symlink.pdf");
        std::os::unix::fs::symlink(&input_path, &symlink_path)?;
        alias_targets.push(symlink_path);

        let hardlink_path = dir.path().join("input-hardlink.pdf");
        std::fs::hard_link(&input_path, &hardlink_path)?;
        alias_targets.push(hardlink_path);

        let dir_link = dir.path().join("dir-link");
        std::os::unix::fs::symlink(dir.path(), &dir_link)?;
        alias_targets.push(dir_link.join("input.pdf"));
    }

    for alias in &alias_targets {
        let out = dir
            .cli_command()
            .args([
                input_path.to_str().unwrap(),
                "-o",
                alias.to_str().unwrap(),
                "--api-base",
                server.base_url(),
                "--no-cache",
            ])
            .output()
            .await?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "alias {} unexpectedly succeeded",
            alias.display()
        );
        assert!(
            stderr.contains("Output path aliases the input PDF"),
            "alias {} unexpected stderr: {stderr}",
            alias.display()
        );
    }

    assert_eq!(std::fs::read(&input_path)?, original_bytes);
    assert!(
        server.requests().is_empty(),
        "aliased output must be rejected before calling translator API"
    );
    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

#[tokio::test]
async fn write_atomic_persists_cleanly_and_leaves_no_temp_files_on_success_or_failure() -> Result<()>
{
    let dir = TestDir::new("atomic")?;
    let input_path = dir.path().join("input.pdf");
    std::fs::write(
        &input_path,
        build_synthetic_pdf(&["Atomic output test page"])?,
    )?;

    let out_dir = dir.path().join("out");
    std::fs::create_dir_all(&out_dir)?;
    let output_path = out_dir.join("translated.pdf");

    let server = MockOpenAiServer::start(default_echo_handler()).await?;

    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            output_path.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "fresh atomic write failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(extract_page_texts(&output_path)?.len(), 1);
    assert_no_leftover_temp_files(&out_dir)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        std::fs::write(&output_path, b"stale placeholder")?;
        std::fs::set_permissions(&output_path, std::fs::Permissions::from_mode(0o640))?;

        let out = dir
            .cli_command()
            .args([
                input_path.to_str().unwrap(),
                "-o",
                output_path.to_str().unwrap(),
                "--api-base",
                server.base_url(),
                "--no-cache",
            ])
            .output()
            .await?;
        assert!(
            out.status.success(),
            "atomic overwrite failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mode = std::fs::metadata(&output_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o640, "existing output mode was not preserved");
        let texts = extract_page_texts(&output_path)?;
        assert!(texts[0].contains("TRANSLATED[Atomic output test page]"));
        assert_no_leftover_temp_files(&out_dir)?;
    }

    let dir_target = out_dir.join("existing-directory");
    std::fs::create_dir_all(&dir_target)?;
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            dir_target.to_str().unwrap(),
            "--api-base",
            server.base_url(),
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        !out.status.success(),
        "writing over an existing directory must fail"
    );
    assert!(dir_target.is_dir());
    assert_no_leftover_temp_files(&out_dir)?;

    Ok(())
}

#[tokio::test]
async fn config_dotenv_env_and_cli_precedence_and_invalid_config_errors() -> Result<()> {
    let dir = TestDir::new("precedence")?;
    let input_path = dir.path().join("doc.pdf");
    std::fs::write(
        &input_path,
        build_synthetic_pdf(&["Precedence check text"])?,
    )?;

    let server_a = MockOpenAiServer::start(default_echo_handler()).await?;
    let server_b = MockOpenAiServer::start(default_echo_handler()).await?;

    let bad_config = dir.path().join("broken.toml");
    std::fs::write(&bad_config, "not valid toml = [")?;
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "--config",
            bad_config.to_str().unwrap(),
            "--no-cache",
        ])
        .output()
        .await?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("Failed to load config file"),
        "expected config load error, got: {stderr}"
    );

    let xdg_app_dir = dir.xdg_config().join("pdf-translator");
    std::fs::create_dir_all(&xdg_app_dir)?;
    let xdg_config_file = xdg_app_dir.join("config.toml");
    std::fs::write(&xdg_config_file, "broken = [")?;
    let out = dir
        .cli_command()
        .args([input_path.to_str().unwrap(), "--no-cache"])
        .output()
        .await?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("Failed to load config file"),
        "invalid XDG config must propagate error, got: {stderr}"
    );
    std::fs::remove_file(&xdg_config_file)?;

    let local_config = dir.path().join("config.toml");
    std::fs::write(&local_config, "broken = [")?;
    let out = dir
        .cli_command()
        .args([input_path.to_str().unwrap(), "--no-cache"])
        .output()
        .await?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(
        stderr.contains("Failed to load config file"),
        "invalid local config.toml must propagate error, got: {stderr}"
    );

    std::fs::write(
        &local_config,
        format!(
            "source_lang = \"fr\"\ntarget_lang = \"es\"\n\n[translator]\napi_base = \"{}\"\napi_key = \"key-config\"\nmodel = \"model-config\"\n",
            server_a.base_url()
        ),
    )?;

    let out = dir
        .cli_command()
        .args([input_path.to_str().unwrap(), "--no-cache"])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "config-only run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let default_es_output = dir.path().join("doc-es.pdf");
    assert!(
        default_es_output.exists(),
        "default output path should use target_lang from config.toml"
    );
    let reqs = server_a.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].path, "/v1/chat/completions");
    assert_eq!(reqs[0].model.as_deref(), Some("model-config"));
    assert_eq!(reqs[0].authorization.as_deref(), Some("Bearer key-config"));

    server_a.clear_stats();
    std::fs::write(
        dir.path().join(".env"),
        "OPENAI_MODEL=model-dotenv\nOPENAI_API_KEY=key-dotenv\n",
    )?;
    let dotenv_out = dir.path().join("dotenv.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            dotenv_out.to_str().unwrap(),
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        ".env override run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reqs = server_a.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model.as_deref(), Some("model-dotenv"));
    assert_eq!(reqs[0].authorization.as_deref(), Some("Bearer key-dotenv"));

    server_a.clear_stats();
    let env_out = dir.path().join("env.pdf");
    let out = dir
        .cli_command()
        .env("OPENAI_MODEL", "model-env")
        .env("OPENAI_API_KEY", "key-env")
        .args([
            input_path.to_str().unwrap(),
            "-o",
            env_out.to_str().unwrap(),
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "process env override run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reqs = server_a.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model.as_deref(), Some("model-env"));
    assert_eq!(reqs[0].authorization.as_deref(), Some("Bearer key-env"));

    server_a.clear_stats();
    server_b.clear_stats();
    let cli_out = dir.path().join("cli.pdf");
    let out = dir
        .cli_command()
        .env("OPENAI_MODEL", "model-env")
        .env("OPENAI_API_KEY", "key-env")
        .args([
            input_path.to_str().unwrap(),
            "-o",
            cli_out.to_str().unwrap(),
            "--api-base",
            server_b.base_url(),
            "--model",
            "model-cli",
            "--api-key",
            "key-cli",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "CLI flag override run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        server_a.requests().is_empty(),
        "--api-base CLI flag must override config.toml api_base"
    );
    let reqs = server_b.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model.as_deref(), Some("model-cli"));
    assert_eq!(reqs[0].authorization.as_deref(), Some("Bearer key-cli"));

    Ok(())
}

#[tokio::test]
async fn concurrent_multipage_translation_preserves_order_and_respects_no_cache() -> Result<()> {
    let dir = TestDir::new("concurrent-cache")?;
    let input_path = dir.path().join("multipage.pdf");
    let sources = [
        "First page source alpha",
        "Second page source beta",
        "Third page source gamma",
        "Fourth page source delta",
        "Fifth page source epsilon",
    ];
    std::fs::write(&input_path, build_synthetic_pdf(&sources)?)?;

    let generation = Arc::new(AtomicUsize::new(1));
    let handler_gen = Arc::clone(&generation);
    let handler: ReplyHandler = Arc::new(move |req| {
        let round = handler_gen.load(Ordering::SeqCst);
        let (page_num, delay_ms) = if req.source_text.contains("alpha") {
            (1, 140)
        } else if req.source_text.contains("beta") {
            (2, 110)
        } else if req.source_text.contains("gamma") {
            (3, 80)
        } else if req.source_text.contains("delta") {
            (4, 40)
        } else {
            (5, 5)
        };
        MockReply::ok(
            Duration::from_millis(delay_ms),
            format!("GEN{round}-PAGE{page_num}: {}", req.source_text),
        )
    });

    let server = MockOpenAiServer::start(handler).await?;
    let cache_dir = dir.path().join("disk-cache");
    let config_path = dir.path().join("cache-config.toml");
    std::fs::write(
        &config_path,
        format!(
            "source_lang = \"fr\"\ntarget_lang = \"en\"\n\n[translator]\napi_base = \"{}\"\nmodel = \"test-model\"\n\n[cache]\nmemory_enabled = true\ndisk_enabled = true\ndisk_path = \"{}\"\n",
            server.base_url(),
            cache_dir.display()
        ),
    )?;

    let out_run1 = dir.path().join("run1.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            out_run1.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--concurrency",
            "3",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "concurrent run 1 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(server.requests().len(), 5);
    let peak = server.max_in_flight();
    assert!(
        (2..=3).contains(&peak),
        "expected peak in-flight requests within 2..=3 for --concurrency 3, observed {peak}"
    );

    let extracted = extract_page_texts(&out_run1)?;
    assert_eq!(extracted.len(), 5);
    for (idx, text) in extracted.iter().enumerate() {
        let expected_tag = format!("GEN1-PAGE{}", idx + 1);
        assert!(
            text.contains(&expected_tag),
            "page {} missing '{expected_tag}': {text:?}",
            idx + 1
        );
        for other in 1..=5 {
            if other != idx + 1 {
                let wrong_tag = format!("GEN1-PAGE{other}");
                assert!(
                    !text.contains(&wrong_tag),
                    "page {} unexpectedly contained '{wrong_tag}': {text:?}",
                    idx + 1
                );
            }
        }
    }

    if let Some(poppler_pages) = pdftotext_page_texts(&out_run1).await {
        assert_eq!(poppler_pages.len(), 5);
        for (idx, page_text) in poppler_pages.iter().enumerate() {
            let expected_tag = format!("GEN1-PAGE{}", idx + 1);
            assert!(
                page_text.contains(&expected_tag),
                "pdftotext page {} missing '{expected_tag}': {page_text:?}",
                idx + 1
            );
        }
    }

    generation.store(2, Ordering::SeqCst);
    server.clear_stats();
    let out_cached = dir.path().join("run2-cached.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            out_cached.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--concurrency",
            "3",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "cached run 2 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        server.requests().len(),
        0,
        "cached run should not call the mock OpenAI API"
    );
    let cached_pages = extract_page_texts(&out_cached)?;
    assert_eq!(cached_pages.len(), 5);
    for (idx, text) in cached_pages.iter().enumerate() {
        assert!(text.contains(&format!("GEN1-PAGE{}", idx + 1)));
    }

    server.clear_stats();
    let out_nocache = dir.path().join("run3-nocache.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            out_nocache.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--concurrency",
            "3",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "--no-cache run 3 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        server.requests().len(),
        5,
        "--no-cache must bypass the disk cache and re-translate every page"
    );
    assert!(
        server.max_in_flight() <= 3,
        "peak concurrency exceeded --concurrency 3: {}",
        server.max_in_flight()
    );
    let nocache_pages = extract_page_texts(&out_nocache)?;
    assert_eq!(nocache_pages.len(), 5);
    for (idx, text) in nocache_pages.iter().enumerate() {
        let expected_tag = format!("GEN2-PAGE{}", idx + 1);
        assert!(
            text.contains(&expected_tag),
            "--no-cache page {} missing fresh '{expected_tag}': {text:?}",
            idx + 1
        );
    }

    server.clear_stats();
    let out_clamped = dir.path().join("run4-clamped.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            out_clamped.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--pages",
            "1-2",
            "--concurrency",
            "0",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "clamped --concurrency 0 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Clamped --concurrency"),
        "expected clamping warning on stderr for --concurrency 0"
    );
    assert_eq!(server.requests().len(), 2);
    assert_eq!(server.max_in_flight(), 1);
    let clamped_pages = extract_page_texts(&out_clamped)?;
    assert_eq!(clamped_pages.len(), 2);
    assert!(clamped_pages[0].contains("GEN2-PAGE1"));
    assert!(clamped_pages[1].contains("GEN2-PAGE2"));

    server.clear_stats();
    let out_clamped_high = dir.path().join("run5-clamped-high.pdf");
    let out = dir
        .cli_command()
        .args([
            input_path.to_str().unwrap(),
            "-o",
            out_clamped_high.to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
            "--pages",
            "1-2",
            "--concurrency",
            "99",
            "--no-cache",
        ])
        .output()
        .await?;
    assert!(
        out.status.success(),
        "clamped --concurrency 99 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Clamped --concurrency"),
        "expected clamping warning on stderr for --concurrency 99"
    );
    assert_eq!(extract_page_texts(&out_clamped_high)?.len(), 2);

    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

#[tokio::test]
async fn concurrent_translation_error_fails_cleanly_without_partial_output() -> Result<()> {
    let dir = TestDir::new("concurrent-err")?;
    let input_path = dir.path().join("multipage.pdf");
    std::fs::write(
        &input_path,
        build_synthetic_pdf(&[
            "First page source alpha",
            "Second page source beta",
            "Third page source gamma",
            "Fourth page source delta",
        ])?,
    )?;

    let handler: ReplyHandler = Arc::new(|req| {
        if req.source_text.contains("beta") {
            MockReply::error(400, "simulated bad request")
        } else {
            MockReply::ok(
                Duration::from_millis(80),
                format!("OK: {}", req.source_text),
            )
        }
    });
    let server = MockOpenAiServer::start(handler).await?;

    let output_path = dir.path().join("failed.pdf");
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

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "HTTP 400 page failure must fail CLI");
    assert!(
        stderr.contains("Failed to translate page 2"),
        "expected failing page context in stderr, got: {stderr}"
    );
    assert!(
        !output_path.exists(),
        "failed translation must not create partial output PDF"
    );
    assert_no_leftover_temp_files(dir.path())?;
    Ok(())
}

#[tokio::test]
async fn target_language_validation_rejects_unsupported_before_input_and_allows_arabic()
-> Result<()> {
    let dir = TestDir::new("target-validation")?;

    let unsupported = dir
        .cli_command()
        .args([
            "this-input-must-not-exist.pdf",
            "--target",
            "zh-CN",
            "--no-cache",
        ])
        .output()
        .await?;
    let unsupported_stderr = String::from_utf8_lossy(&unsupported.stderr);
    assert!(!unsupported.status.success());
    assert!(
        unsupported_stderr.contains("unsupported target language for PDF rendering: zh-CN"),
        "unexpected stderr: {unsupported_stderr}"
    );
    assert!(
        !unsupported_stderr.contains("Failed to resolve input path"),
        "input PDF was touched before target validation: {unsupported_stderr}"
    );

    let arabic = dir
        .cli_command()
        .args([
            "this-input-must-not-exist.pdf",
            "--target",
            "ar",
            "--no-cache",
        ])
        .output()
        .await?;
    let arabic_stderr = String::from_utf8_lossy(&arabic.stderr);
    assert!(!arabic.status.success());
    assert!(
        arabic_stderr.contains("Failed to resolve input path"),
        "supported Arabic target did not reach input handling: {arabic_stderr}"
    );
    assert!(
        !arabic_stderr.contains("unsupported target language for PDF rendering"),
        "supported Arabic target was rejected: {arabic_stderr}"
    );
    Ok(())
}

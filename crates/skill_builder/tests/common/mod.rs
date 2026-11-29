#![allow(dead_code)]

use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{json, Value};

use skill_builder::fixture::{build_epub_from_dir, locate_sample_epub_src};

static TEMP_DIR_COUNTER: AtomicUsize = AtomicUsize::new(0);

pub struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub fn new(label: &str) -> Self {
        let idx = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "skill_builder_test_{}_{}_{}",
            label,
            std::process::id(),
            idx
        ));
        if path.exists() {
            let _ = fs::remove_dir_all(&path);
        }
        fs::create_dir_all(&path).expect("create temp test folder");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub enum MockReply {
    ChatContent(String),
    DelayThenChatContent { delay_ms: u64, content: String },
}

pub struct MockLocalServer {
    port: u16,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl MockLocalServer {
    /// Start a mock local model server with scripted chapter replies and automatic valid evals replies.
    pub fn start(replies: Vec<MockReply>) -> Self {
        Self::start_internal(replies, Vec::new(), true)
    }

    /// Start a mock local model server with explicit scripted chapter and evals reply queues.
    pub fn start_with_evals(
        chapter_replies: Vec<MockReply>,
        eval_replies: Vec<MockReply>,
        auto_fallback_evals: bool,
    ) -> Self {
        Self::start_internal(chapter_replies, eval_replies, auto_fallback_evals)
    }

    fn start_internal(
        chapter_replies: Vec<MockReply>,
        eval_replies: Vec<MockReply>,
        auto_fallback_evals: bool,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral test port");
        let port = listener.local_addr().expect("read local addr").port();
        assert_ne!(port, 8080, "tests must use an ephemeral port, never 8080");
        assert_ne!(port, 8090, "tests must use an ephemeral port, never 8090");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");

        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let chapter_queue = Arc::new(Mutex::new(VecDeque::from(chapter_replies)));
        let eval_queue = Arc::new(Mutex::new(VecDeque::from(eval_replies)));

        let stop_clone = Arc::clone(&stop);
        let requests_clone = Arc::clone(&requests);
        let chapter_clone = Arc::clone(&chapter_queue);
        let eval_clone = Arc::clone(&eval_queue);

        let accept_thread = thread::spawn(move || {
            while !stop_clone.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let req_log = Arc::clone(&requests_clone);
                        let ch_q = Arc::clone(&chapter_clone);
                        let ev_q = Arc::clone(&eval_clone);
                        thread::spawn(move || {
                            handle_connection(stream, req_log, ch_q, ev_q, auto_fallback_evals);
                        });
                    }
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            stop,
            requests,
            accept_thread: Some(accept_thread),
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn chat_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/chat/completions", self.port)
    }

    pub fn bus_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Return all chapter synthesis `/v1/chat/completions` requests (excluding evals requests).
    pub fn chat_requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .expect("lock requests")
            .iter()
            .filter(|r| r.path == "/v1/chat/completions" && !is_evals_request(&r.body))
            .cloned()
            .collect()
    }

    /// Return all day-one evals `/v1/chat/completions` requests.
    pub fn eval_requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .expect("lock requests")
            .iter()
            .filter(|r| r.path == "/v1/chat/completions" && is_evals_request(&r.body))
            .cloned()
            .collect()
    }

    pub fn register_requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .expect("lock requests")
            .iter()
            .filter(|r| r.path == "/agents/register")
            .cloned()
            .collect()
    }
}

impl Drop for MockLocalServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

fn is_evals_request(body: &str) -> bool {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(sys) = val
            .get("messages")
            .and_then(|m| m.as_array())
            .and_then(|arr| arr.first())
            .and_then(|msg| msg.get("content"))
            .and_then(|c| c.as_str())
        {
            return sys.contains("day-one trigger evals");
        }
    }
    false
}

fn extract_skill_slug_from_eval_request(body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(body) {
        if let Some(user_msg) = val
            .get("messages")
            .and_then(|m| m.as_array())
            .and_then(|arr| arr.get(1))
            .and_then(|msg| msg.get("content"))
            .and_then(|c| c.as_str())
        {
            for line in user_msg.lines() {
                if let Some(rest) = line.strip_prefix("Skill slug:") {
                    let slug = rest.trim();
                    if !slug.is_empty() {
                        return slug.to_string();
                    }
                }
            }
        }
    }
    "generated-skill".to_string()
}

pub fn valid_evals_json(skill_slug: &str) -> String {
    json!({
        "skill": skill_slug,
        "positive": [
            {
                "prompt": format!("Apply {} guidelines to structure a new production module.", skill_slug),
                "why": "Directly targets the core domain covered by this skill."
            },
            {
                "prompt": format!("Review my implementation against {} decision rules and anti-patterns.", skill_slug),
                "why": "Uses the decision rules and pitfalls documented in this skill."
            },
            {
                "prompt": format!("Show a minimal working pattern for {} with bounded resource usage.", skill_slug),
                "why": "Matches the skill's Use When criteria and extracted templates."
            }
        ],
        "near_miss": [
            {
                "prompt": format!("Configure cloud billing alerts unrelated to {}.", skill_slug),
                "why": "Falls outside this skill's technical domain scope."
            },
            {
                "prompt": "Write marketing copy for a product launch announcement.",
                "why": "Non-engineering task excluded by NOT For boundaries."
            },
            {
                "prompt": "Run an unbounded offline archive migration where latency does not matter.",
                "why": "Adjacent workflow explicitly excluded by NOT For criteria."
            }
        ]
    })
    .to_string()
}

fn handle_connection(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    chapter_scripted: Arc<Mutex<VecDeque<MockReply>>>,
    eval_scripted: Arc<Mutex<VecDeque<MockReply>>>,
    auto_fallback_evals: bool,
) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let req = match read_http_request(&mut stream) {
        Some(r) => r,
        None => return,
    };

    let path = req.path.clone();
    let req_body = req.body.clone();
    requests.lock().expect("lock requests").push(req);

    if path == "/agents/register" {
        let resp_body = serde_json::from_str::<Value>(&req_body)
            .ok()
            .unwrap_or_else(|| {
                json!({
                    "member_id": "skill_builder",
                    "display_name": "Skill Builder",
                    "kind": "agent"
                })
            })
            .to_string();
        write_http_response(&mut stream, "201 Created", &resp_body);
        return;
    }

    if path == "/v1/chat/completions" {
        let next = if is_evals_request(&req_body) {
            let queued = eval_scripted.lock().expect("lock eval scripted").pop_front();
            match queued {
                Some(reply) => Some(reply),
                None if auto_fallback_evals => {
                    let slug = extract_skill_slug_from_eval_request(&req_body);
                    Some(MockReply::ChatContent(valid_evals_json(&slug)))
                }
                None => None,
            }
        } else {
            chapter_scripted
                .lock()
                .expect("lock chapter scripted")
                .pop_front()
        };

        match next {
            Some(MockReply::ChatContent(content)) => {
                let body = json!({
                    "choices": [
                        { "message": { "role": "assistant", "content": content } }
                    ]
                })
                .to_string();
                write_http_response(&mut stream, "200 OK", &body);
            }
            Some(MockReply::DelayThenChatContent { delay_ms, content }) => {
                thread::sleep(Duration::from_millis(delay_ms));
                let body = json!({
                    "choices": [
                        { "message": { "role": "assistant", "content": content } }
                    ]
                })
                .to_string();
                write_http_response(&mut stream, "200 OK", &body);
            }
            None => {
                let body = json!({
                    "error": { "message": "mock server had no scripted reply remaining" }
                })
                .to_string();
                write_http_response(&mut stream, "500 Internal Server Error", &body);
            }
        }
        return;
    }

    write_http_response(&mut stream, "404 Not Found", r#"{"error":"not found"}"#);
}

fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let mut header_end: Option<usize> = None;

    while header_end.is_none() {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
        header_end = find_header_end(&raw);
        if raw.len() > 4 * 1024 * 1024 {
            return None;
        }
    }

    let hdr_end = header_end?;
    let header_text = String::from_utf8_lossy(&raw[..hdr_end]).into_owned();
    let mut lines = header_text.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();

    let mut content_length: usize = 0;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(parsed) = val.trim().parse::<usize>() {
                    content_length = parsed;
                }
            }
        }
    }

    let body_start = hdr_end + 4;
    let total_needed = body_start + content_length;
    while raw.len() < total_needed {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }

    let body_end = raw.len().min(total_needed);
    let body = String::from_utf8_lossy(&raw[body_start..body_end]).into_owned();

    Some(RecordedRequest { method, path, body })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn write_http_response(stream: &mut TcpStream, status_line: &str, body: &str) {
    let response = format!(
        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status_line,
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

pub fn unused_ephemeral_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    drop(listener);
    assert_ne!(port, 8080);
    assert_ne!(port, 8090);
    port
}

pub fn build_fixture_epub(dir: &Path) -> PathBuf {
    let src = locate_sample_epub_src().expect("locate sample_epub_src");
    let epub_path = dir.join("sample.epub");
    build_epub_from_dir(&src, &epub_path).expect("build sample.epub");
    epub_path
}

pub fn valid_synthesis_json(tag: &str, summary: &str, with_script: bool) -> String {
    let scripts = if with_script {
        json!([
            {
                "code_block_index": 0,
                "language": "cpp",
                "suggested_filename": "ring_buffer.hpp",
                "purpose": "Single-producer single-consumer bounded ring buffer"
            }
        ])
    } else {
        json!([])
    };

    json!({
        "domain_tag": tag,
        "summary": summary,
        "frameworks": [
            {
                "name": "Bounded Stage Pipeline",
                "description": "Separates capture, processing, and output with fixed buffers."
            }
        ],
        "decision_rules": [
            "Allocate fixed-capacity queues at startup to prevent runtime jitter."
        ],
        "anti_patterns": [
            "Sharing unsynchronized mutable buffers across stages."
        ],
        "use_when": [
            "Building deterministic streaming data pipelines."
        ],
        "not_for": [
            "Unbounded offline batch scripts where latency spikes are acceptable."
        ],
        "scripts": scripts,
        "glossary": [
            {
                "term": "Ring Buffer",
                "definition": "Circular fixed-capacity queue with independent read and write pointers."
            }
        ]
    })
    .to_string()
}

pub fn write_routes_file(path: &Path, endpoint_json: Value) {
    let routes = json!({
        "routes": [
            {
                "topic_pattern": "models/local",
                "endpoints": [endpoint_json],
                "fallback": false
            }
        ]
    });
    fs::write(
        path,
        serde_json::to_string_pretty(&routes).expect("serialize routes.json"),
    )
    .expect("write routes.json");
}

pub fn bin_cmd() -> Command {
    Command::new(env!("CARGO_BIN_EXE_skill_builder"))
}

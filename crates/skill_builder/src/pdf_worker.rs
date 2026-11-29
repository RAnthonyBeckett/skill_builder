//! Optional local Python worker client for extracting higher-resolution figures
//! from a companion PDF when EPUB images are missing or below `--min-figure-px`.
//!
//! Python remains 100% optional: if no companion PDF exists, no local venv Python
//! is detected, `--no-pdf-worker` is set, or the worker fails to start, `skill_builder`
//! emits one clear plain-English `[INFO]` line and continues cleanly in EPUB-only mode.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};
use crate::inspect::detect_companion_pdf;
use crate::synthesis::shorten_single_line;

/// Default pixel threshold on the longer side below which an EPUB figure image
/// triggers an on-demand request to the companion PDF worker.
pub const DEFAULT_MIN_FIGURE_PX: u32 = 400;

/// Maximum time to wait for `GET /health` after spawning the worker.
const WORKER_HEALTH_TIMEOUT: Duration = Duration::from_secs(15);

/// Poll interval while waiting for `GET /health`.
const WORKER_HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Timeout for one `POST /extract-figure` call.
const WORKER_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Cap on captured worker stderr bytes for diagnostic reporting.
const MAX_STDERR_CAPTURE_BYTES: usize = 4096;

/// Outcome of resolving companion PDF and optional Python environment settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfWorkerPlan {
    /// Both a regular companion PDF and a valid Python interpreter are available.
    Ready {
        pdf_path: PathBuf,
        python_path: PathBuf,
    },
    /// Degrade gracefully to EPUB-only mode with one plain-English `[INFO]` line.
    EpubOnly { info_line: String },
}

impl PdfWorkerPlan {
    /// Return the resolved companion PDF path when ready for worker use.
    pub fn resolved_pdf_path(&self) -> Option<&Path> {
        match self {
            PdfWorkerPlan::Ready { pdf_path, .. } => Some(pdf_path.as_path()),
            PdfWorkerPlan::EpubOnly { .. } => None,
        }
    }
}

/// Successful figure extraction result validated inside a skill's `assets/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PdfExtractedFigure {
    /// Relative path inside the skill folder (always `assets/<filename>.png`).
    pub relative_path: String,
    pub method: String,
    pub page: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct HealthResponse {
    status: String,
    #[serde(default)]
    vector: bool,
}

#[derive(Debug, Serialize)]
struct ExtractFigureRequest<'a> {
    pdf_path: &'a str,
    figure_query: &'a str,
    output_dir: &'a str,
}

/// Wire response returned by `POST /extract-figure`.
#[derive(Debug, Clone, Deserialize)]
pub struct ExtractFigureResponse {
    pub found: bool,
    pub relative_path: Option<String>,
    pub method: String,
    pub page: Option<u32>,
    pub message: String,
}

/// Resolve whether this build can use the optional Python PDF worker or should run EPUB-only.
pub fn resolve_pdf_worker_plan(
    epub_path: &Path,
    explicit_pdf: Option<&Path>,
    explicit_python: Option<&Path>,
    no_pdf_worker: bool,
) -> PdfWorkerPlan {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_pdf_worker_plan_in_dir(&cwd, epub_path, explicit_pdf, explicit_python, no_pdf_worker)
}

/// Deterministic helper accepting an explicit working directory for unit testing.
pub fn resolve_pdf_worker_plan_in_dir(
    cwd: &Path,
    epub_path: &Path,
    explicit_pdf: Option<&Path>,
    explicit_python: Option<&Path>,
    no_pdf_worker: bool,
) -> PdfWorkerPlan {
    if no_pdf_worker {
        return PdfWorkerPlan::EpubOnly {
            info_line: "[INFO] PDF figure worker disabled (--no-pdf-worker); continuing in EPUB-only mode."
                .to_string(),
        };
    }

    // Validate an explicitly configured --python path first so a bad --python always
    // produces a clear plain-English diagnostic and degrades cleanly to EPUB-only.
    let explicit_py_resolved = if let Some(py_path) = explicit_python {
        match resolve_explicit_python(py_path) {
            Some(found) => Some(found),
            None => {
                return PdfWorkerPlan::EpubOnly {
                    info_line: to_ascii_safe(&format!(
                        "[INFO] Configured Python interpreter '{}' was not found; pass a valid venv Python path with --python or omit --python. Continuing in EPUB-only mode.",
                        py_path.display()
                    )),
                };
            }
        }
    } else {
        None
    };

    // Resolve companion PDF (explicit --pdf or same-stem .pdf beside the EPUB).
    let pdf_path = if let Some(pdf) = explicit_pdf {
        match fs::symlink_metadata(pdf) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return PdfWorkerPlan::EpubOnly {
                    info_line: to_ascii_safe(&format!(
                        "[INFO] Companion PDF '{}' is a symbolic link, which skill_builder does not follow; continuing in EPUB-only mode.",
                        pdf.display()
                    )),
                };
            }
            Ok(meta) if meta.is_file() => pdf.to_path_buf(),
            _ => {
                return PdfWorkerPlan::EpubOnly {
                    info_line: to_ascii_safe(&format!(
                        "[INFO] Companion PDF '{}' was not found; continuing in EPUB-only mode.",
                        pdf.display()
                    )),
                };
            }
        }
    } else {
        match detect_companion_pdf(epub_path) {
            Some(detected) => detected,
            None => {
                return PdfWorkerPlan::EpubOnly {
                    info_line: "[INFO] No companion PDF found; continuing in EPUB-only mode."
                        .to_string(),
                };
            }
        }
    };

    // Use explicit --python if provided; otherwise auto-detect ONLY local venvs
    // (./.venv or workers/pdf_visuals/.venv). Never fall back to bare system python.
    let python_path = match explicit_py_resolved {
        Some(found) => found,
        None => match detect_local_venv_python(cwd) {
            Some(venv_py) => venv_py,
            None => {
                return PdfWorkerPlan::EpubOnly {
                    info_line: "[INFO] Companion PDF found, but no Python virtual environment was detected at ./.venv or workers/pdf_visuals/.venv; continuing in EPUB-only mode."
                        .to_string(),
                };
            }
        },
    };

    PdfWorkerPlan::Ready {
        pdf_path,
        python_path,
    }
}

/// Auto-detect a local virtual environment Python interpreter at `./.venv` or
/// `workers/pdf_visuals/.venv` (`Scripts/python.exe` on Windows, `bin/python` elsewhere).
pub fn detect_local_venv_python(cwd: &Path) -> Option<PathBuf> {
    let venv_roots = [
        cwd.join(".venv"),
        cwd.join("workers").join("pdf_visuals").join(".venv"),
    ];

    let rel_candidates: &[&str] = if cfg!(windows) {
        &["Scripts/python.exe"]
    } else {
        &["bin/python", "bin/python3"]
    };

    for root in &venv_roots {
        for rel in rel_candidates {
            let mut candidate = root.clone();
            for part in rel.split('/') {
                candidate.push(part);
            }
            // Use `fs::metadata` (not `symlink_metadata`) because POSIX Python venvs
            // typically create `bin/python` as a symlink to the base interpreter.
            if fs::metadata(&candidate)
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_explicit_python(py_path: &Path) -> Option<PathBuf> {
    let raw = py_path.to_string_lossy();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let has_separator = trimmed.contains('/')
        || trimmed.contains('\\')
        || py_path.components().count() > 1;

    if has_separator {
        if fs::metadata(py_path).map(|m| m.is_file()).unwrap_or(false) {
            return Some(py_path.to_path_buf());
        }
        return None;
    }

    // Bare interpreter name explicitly passed via --python: check PATH.
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(trimmed);
        if fs::metadata(&candidate).map(|m| m.is_file()).unwrap_or(false) {
            return Some(candidate);
        }
        if cfg!(windows) && !trimmed.to_ascii_lowercase().ends_with(".exe") {
            let exe_candidate = dir.join(format!("{}.exe", trimmed));
            if fs::metadata(&exe_candidate)
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return Some(exe_candidate);
            }
        }
    }
    None
}

/// Running local `pdf_visuals` child process bound to an ephemeral `127.0.0.1` port.
///
/// Guarantees child process termination in [`Drop`], including on early errors or panics.
pub struct PdfVisualsWorker {
    child: Child,
    port: u16,
    vector_enabled: bool,
    client: reqwest::Client,
    _stderr_buf: Arc<Mutex<String>>,
}

impl PdfVisualsWorker {
    /// Pick a free ephemeral `127.0.0.1` port, spawn `python -m pdf_visuals --port N`,
    /// and wait for `GET /health` to return `{"status": "ok"}`.
    pub async fn start(
        python_path: &Path,
        client: reqwest::Client,
    ) -> std::result::Result<Self, String> {
        let port = pick_free_local_port()?;

        let mut child = Command::new(python_path)
            .args(["-m", "pdf_visuals", "--port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                to_ascii_safe(&format!(
                    "could not launch Python worker '{}': {}",
                    python_path.display(),
                    err
                ))
            })?;

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr_pipe) = child.stderr.take() {
            let buf_clone = Arc::clone(&stderr_buf);
            thread::spawn(move || {
                let mut chunk = [0u8; 512];
                while let Ok(n) = stderr_pipe.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut guard) = buf_clone.lock() {
                        if guard.len() < MAX_STDERR_CAPTURE_BYTES {
                            let remaining = MAX_STDERR_CAPTURE_BYTES - guard.len();
                            let snippet = String::from_utf8_lossy(&chunk[..n]);
                            guard.push_str(&snippet.chars().take(remaining).collect::<String>());
                        }
                    }
                }
            });
        }

        // Wrap child immediately so any timeout or early error kills and reaps it on drop.
        let mut worker = Self {
            child,
            port,
            vector_enabled: false,
            client,
            _stderr_buf: stderr_buf,
        };

        let health_url = format!("http://127.0.0.1:{}/health", port);
        let deadline = Instant::now() + WORKER_HEALTH_TIMEOUT;

        loop {
            if let Ok(Some(exit_status)) = worker.child.try_wait() {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let detail = read_stderr_snippet(&worker._stderr_buf);
                let hint = if detail.contains("No module named") {
                    " Install the optional worker in your venv with: pip install -e workers/pdf_visuals"
                } else {
                    ""
                };
                if detail.is_empty() {
                    return Err(to_ascii_safe(&format!(
                        "PDF figure worker exited early with status {}.{}",
                        exit_status, hint
                    )));
                }
                return Err(to_ascii_safe(&format!(
                    "PDF figure worker exited early ({}): {}.{}",
                    exit_status, detail, hint
                )));
            }

            let probe = tokio::time::timeout(
                Duration::from_secs(1),
                worker.client.get(&health_url).send(),
            )
            .await;

            if let Ok(Ok(resp)) = probe {
                if resp.status().is_success() {
                    if let Ok(parsed) = resp.json::<HealthResponse>().await {
                        if parsed.status.eq_ignore_ascii_case("ok") {
                            worker.vector_enabled = parsed.vector;
                            return Ok(worker);
                        }
                    }
                }
            }

            if Instant::now() >= deadline {
                let detail = read_stderr_snippet(&worker._stderr_buf);
                if detail.is_empty() {
                    return Err(format!(
                        "PDF figure worker on 127.0.0.1:{} did not become healthy within {}s",
                        port,
                        WORKER_HEALTH_TIMEOUT.as_secs()
                    ));
                }
                return Err(to_ascii_safe(&format!(
                    "PDF figure worker on 127.0.0.1:{} did not become healthy within {}s ({})",
                    port,
                    WORKER_HEALTH_TIMEOUT.as_secs(),
                    detail
                )));
            }

            tokio::time::sleep(WORKER_HEALTH_POLL_INTERVAL).await;
        }
    }

    /// Bound ephemeral TCP port on `127.0.0.1`.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Whether optional `pymupdf` vector diagram cropping is available in the worker.
    pub fn vector_enabled(&self) -> bool {
        self.vector_enabled
    }

    /// Send `POST /extract-figure` to the local worker and parse its JSON response.
    pub async fn extract_figure(
        &self,
        pdf_path: &Path,
        figure_query: &str,
        output_dir: &Path,
    ) -> std::result::Result<ExtractFigureResponse, String> {
        let abs_pdf = absolutize_path(pdf_path);
        let abs_out = absolutize_path(output_dir);
        let pdf_str = abs_pdf.to_string_lossy().into_owned();
        let out_str = abs_out.to_string_lossy().into_owned();

        let payload = ExtractFigureRequest {
            pdf_path: &pdf_str,
            figure_query,
            output_dir: &out_str,
        };

        let url = format!("http://127.0.0.1:{}/extract-figure", self.port);
        let req_fut = self
            .client
            .post(&url)
            .json(&payload)
            .timeout(WORKER_REQUEST_TIMEOUT)
            .send();

        let resp = tokio::time::timeout(WORKER_REQUEST_TIMEOUT, req_fut)
            .await
            .map_err(|_| {
                format!(
                    "request timed out after {}s",
                    WORKER_REQUEST_TIMEOUT.as_secs()
                )
            })?
            .map_err(|err| to_ascii_safe(&shorten_single_line(&err.to_string(), 140)))?;

        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|err| to_ascii_safe(&shorten_single_line(&err.to_string(), 140)))?;

        match serde_json::from_str::<ExtractFigureResponse>(&body) {
            Ok(parsed) => Ok(parsed),
            Err(err) => Err(to_ascii_safe(&format!(
                "worker returned HTTP {} with unreadable JSON ({})",
                status.as_u16(),
                shorten_single_line(&err.to_string(), 100)
            ))),
        }
    }
}

impl Drop for PdfVisualsWorker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Lazy-starting session that shares one local worker across all skills of a book
/// and shuts it down cleanly when dropped.
pub struct PdfFigureSession {
    pdf_path: PathBuf,
    python_path: PathBuf,
    min_figure_px: u32,
    client: reqwest::Client,
    worker: Option<PdfVisualsWorker>,
    disabled: bool,
}

impl PdfFigureSession {
    /// Create a lazy session that will only spawn Python if a figure needs PDF extraction.
    pub fn new(
        pdf_path: PathBuf,
        python_path: PathBuf,
        min_figure_px: u32,
        client: reqwest::Client,
    ) -> Self {
        Self {
            pdf_path,
            python_path,
            min_figure_px,
            client,
            worker: None,
            disabled: false,
        }
    }

    /// Configured pixel threshold on the longer side.
    pub fn min_figure_px(&self) -> u32 {
        self.min_figure_px
    }

    /// Return `true` while the session has not degraded to EPUB-only mode.
    pub fn is_active(&self) -> bool {
        !self.disabled
    }

    /// Request one figure from the companion PDF, starting the worker lazily on first call.
    pub async fn request_figure<W: Write>(
        &mut self,
        skill_slug: &str,
        figure_query: &str,
        assets_dir: &Path,
        out: &mut W,
    ) -> Result<Option<PdfExtractedFigure>> {
        if self.disabled {
            return Ok(None);
        }

        if self.worker.is_none() {
            write_heartbeat(out, "Starting optional local PDF figure worker...")?;
            match PdfVisualsWorker::start(&self.python_path, self.client.clone()).await {
                Ok(started) => {
                    let vector_label = if started.vector_enabled() {
                        "enabled"
                    } else {
                        "disabled"
                    };
                    write_heartbeat(
                        out,
                        &format!(
                            "PDF figure worker ready on 127.0.0.1:{} (vector cropping: {}).",
                            started.port(),
                            vector_label
                        ),
                    )?;
                    self.worker = Some(started);
                }
                Err(reason) => {
                    write_line(
                        out,
                        &format!(
                            "[INFO] Could not start PDF figure worker ({}); continuing in EPUB-only mode.",
                            reason
                        ),
                    )?;
                    self.disabled = true;
                    return Ok(None);
                }
            }
        }

        if !assets_dir.exists() {
            fs::create_dir_all(assets_dir)
                .map_err(|err| Diagnostic::io("create skill assets directory", Some(assets_dir), &err))?;
        }

        let safe_skill = to_ascii_safe(skill_slug);
        let safe_query = to_ascii_safe(figure_query);
        write_heartbeat(
            out,
            &format!(
                "[Skill \"{}\"] requesting \"{}\" from companion PDF...",
                safe_skill, safe_query
            ),
        )?;

        let worker = match self.worker.as_ref() {
            Some(w) => w,
            None => return Ok(None),
        };

        match worker
            .extract_figure(&self.pdf_path, figure_query, assets_dir)
            .await
        {
            Ok(resp) if resp.found => {
                let Some(rel_raw) = resp.relative_path.as_deref() else {
                    write_heartbeat(
                        out,
                        &format!(
                            "[Skill \"{}\"] PDF worker reported found for \"{}\" without a file path; keeping EPUB assets.",
                            safe_skill, safe_query
                        ),
                    )?;
                    return Ok(None);
                };

                let Some(clean_rel) = validate_worker_relative_path(assets_dir, rel_raw) else {
                    write_heartbeat(
                        out,
                        &format!(
                            "[Skill \"{}\"] PDF worker returned an unsafe or missing file path '{}' for \"{}\"; ignoring result.",
                            safe_skill,
                            to_ascii_safe(rel_raw),
                            safe_query
                        ),
                    )?;
                    return Ok(None);
                };

                let page_label = match resp.page {
                    Some(p) => format!("page {}", p),
                    None => "page unknown".to_string(),
                };
                write_heartbeat(
                    out,
                    &format!(
                        "[Skill \"{}\"] extracted \"{}\" -> assets/{} (method: {}, {}).",
                        safe_skill,
                        safe_query,
                        clean_rel,
                        to_ascii_safe(&resp.method),
                        page_label
                    ),
                )?;

                Ok(Some(PdfExtractedFigure {
                    relative_path: format!("assets/{}", clean_rel),
                    method: to_ascii_safe(&resp.method),
                    page: resp.page,
                }))
            }
            Ok(resp) => {
                write_heartbeat(
                    out,
                    &format!(
                        "[Skill \"{}\"] figure \"{}\" not extracted from PDF ({}).",
                        safe_skill,
                        safe_query,
                        to_ascii_safe(&shorten_single_line(&resp.message, 160))
                    ),
                )?;
                Ok(None)
            }
            Err(reason) => {
                write_heartbeat(
                    out,
                    &format!(
                        "[Skill \"{}\"] PDF worker request for \"{}\" failed ({}); keeping EPUB assets.",
                        safe_skill, safe_query, reason
                    ),
                )?;
                Ok(None)
            }
        }
    }
}

fn validate_worker_relative_path(assets_dir: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.starts_with('/') {
        return None;
    }
    let rel_path = Path::new(trimmed);
    let mut parts = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_str()?;
                if s.is_empty() {
                    return None;
                }
                parts.push(s);
            }
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }

    let full_path = assets_dir.join(rel_path);
    let meta = fs::symlink_metadata(&full_path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() == 0 {
        return None;
    }

    Some(parts.join("/"))
}

fn pick_free_local_port() -> std::result::Result<u16, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| format!("could not bind ephemeral port on 127.0.0.1: {}", err))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("could not read ephemeral local port: {}", err))?
        .port();
    drop(listener);
    Ok(port)
}

fn absolutize_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    }
}

fn read_stderr_snippet(buf: &Arc<Mutex<String>>) -> String {
    match buf.lock() {
        Ok(guard) => shorten_single_line(&guard, 220),
        Err(_) => String::new(),
    }
}

fn write_heartbeat<W: Write>(out: &mut W, message: &str) -> Result<()> {
    write_line(out, &format!("[HEARTBEAT] {}", message))
}

fn write_line<W: Write>(out: &mut W, line: &str) -> Result<()> {
    let safe = to_ascii_safe(line);
    writeln!(out, "{}", safe).map_err(|err| Diagnostic::io("write status line", None, &err))?;
    out.flush()
        .map_err(|err| Diagnostic::io("flush status output", None, &err))?;
    Ok(())
}

/// Return `true` for scalable vector image extensions that do not have fixed pixel dimensions.
pub fn is_vector_image_ext(ext: &str) -> bool {
    ext.eq_ignore_ascii_case("svg")
}

/// Parse pixel `(width, height)` directly from common raster image headers (PNG, GIF, BMP,
/// JPEG, WebP) using pure Rust with zero external image crates.
pub fn detect_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // 1. PNG
    if bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }

    // 2. GIF (GIF87a / GIF89a)
    if bytes.len() >= 10 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }

    // 3. BMP
    if bytes.len() >= 26 && &bytes[..2] == b"BM" {
        let w = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]).unsigned_abs();
        let h = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]).unsigned_abs();
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }

    // 4. WebP (RIFF....WEBP)
    if bytes.len() >= 30 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        if chunk == b"VP8 " && bytes.len() >= 30 {
            let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        } else if chunk == b"VP8L" && bytes.len() >= 25 {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        } else if chunk == b"VP8X" && bytes.len() >= 30 {
            let w = (u32::from(bytes[24])
                | (u32::from(bytes[25]) << 8)
                | (u32::from(bytes[26]) << 16))
                + 1;
            let h = (u32::from(bytes[27])
                | (u32::from(bytes[28]) << 8)
                | (u32::from(bytes[29]) << 16))
                + 1;
            if w > 0 && h > 0 {
                return Some((w, h));
            }
        }
    }

    // 5. JPEG (SOI followed by markers until SOF)
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 1 < bytes.len() {
            while i < bytes.len() && bytes[i] != 0xFF {
                i += 1;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;

            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if matches!(marker, 0x01 | 0xD0..=0xD8) {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }

            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 7 && i + 7 <= bytes.len() {
                let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
                let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            i += seg_len;
        }
    }

    None
}

/// Canonicalize a figure reference string so `"Figure 1.1"` and `"Fig. 1.1"`
/// produce the same deduplication key (`"figure 1.1"`).
pub fn normalize_figure_key(raw: &str) -> String {
    let collapsed = to_ascii_safe(raw)
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
        .to_ascii_lowercase();
    if let Some(rest) = collapsed.strip_prefix("fig.") {
        format!("figure {}", rest.trim())
    } else if let Some(rest) = collapsed.strip_prefix("fig ") {
        format!("figure {}", rest.trim())
    } else {
        collapsed
    }
}

/// Extract the numeric/appendix identifier from a figure reference (for example
/// `"Figure 1.1"` -> `Some("1.1")`, `"Fig. A-2"` -> `Some("a-2")`).
pub fn extract_figure_number_token(raw: &str) -> Option<String> {
    let norm = normalize_figure_key(raw);
    let rest = norm.strip_prefix("figure ")?.trim();
    let token = rest
        .split_whitespace()
        .next()?
        .trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
    if token.is_empty() || !token.chars().any(|c| c.is_ascii_digit()) {
        None
    } else {
        Some(token.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::generate_sample_png_bytes;

    #[test]
    fn detects_png_gif_bmp_and_jpeg_dimensions() {
        let png = generate_sample_png_bytes();
        assert_eq!(detect_image_dimensions(&png), Some((8, 8)));

        let gif = b"GIF89a\x40\x01\xf0\x00"; // 320x240
        assert_eq!(detect_image_dimensions(gif), Some((320, 240)));

        // Minimal JPEG with SOF0 segment: 640x480
        let jpeg = [
            0xFF, 0xD8, // SOI
            0xFF, 0xC0, // SOF0
            0x00, 0x0B, // length = 11
            0x08, // precision
            0x01, 0xE0, // height = 480
            0x02, 0x80, // width = 640
            0x03, 0x01, 0x11, 0x00, // components placeholder
            0xFF, 0xD9, // EOI
        ];
        assert_eq!(detect_image_dimensions(&jpeg), Some((640, 480)));
        assert_eq!(detect_image_dimensions(b"not an image"), None);
    }

    #[test]
    fn normalizes_figure_keys_consistently() {
        assert_eq!(normalize_figure_key("Figure 1.1"), "figure 1.1");
        assert_eq!(normalize_figure_key("Fig.  1.1"), "figure 1.1");
        assert_eq!(normalize_figure_key("Fig 1.1"), "figure 1.1");
        assert_eq!(
            extract_figure_number_token("Fig. 4.2"),
            Some("4.2".to_string())
        );
    }

    #[test]
    fn resolve_plan_degrades_gracefully_for_flag_missing_pdf_and_bad_python() {
        let tmp = std::env::temp_dir().join(format!(
            "skill_builder_pdf_plan_unit_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).expect("create temp dir");
        let epub = tmp.join("book.epub");
        fs::write(&epub, b"placeholder").expect("write epub placeholder");

        // 1. --no-pdf-worker
        let disabled = resolve_pdf_worker_plan_in_dir(&tmp, &epub, None, None, true);
        match disabled {
            PdfWorkerPlan::EpubOnly { info_line } => {
                assert!(info_line.starts_with("[INFO] "));
                assert!(info_line.contains("--no-pdf-worker"));
            }
            other => panic!("expected EpubOnly, got {:?}", other),
        }

        // 2. Missing companion PDF
        let no_pdf = resolve_pdf_worker_plan_in_dir(&tmp, &epub, None, None, false);
        match no_pdf {
            PdfWorkerPlan::EpubOnly { info_line } => {
                assert!(info_line.starts_with("[INFO] "));
                assert!(info_line.contains("No companion PDF"));
            }
            other => panic!("expected EpubOnly, got {:?}", other),
        }

        // 3. Explicit nonexistent --python
        let fake_py = tmp.join("does_not_exist").join("python");
        let bad_py = resolve_pdf_worker_plan_in_dir(&tmp, &epub, None, Some(&fake_py), false);
        match bad_py {
            PdfWorkerPlan::EpubOnly { info_line } => {
                assert!(info_line.starts_with("[INFO] "));
                assert!(info_line.contains("Configured Python interpreter"));
                assert!(info_line.contains("EPUB-only"));
            }
            other => panic!("expected EpubOnly, got {:?}", other),
        }

        // 4. Companion PDF exists, no venv -> does NOT fall back to bare system python
        let pdf = tmp.join("book.pdf");
        fs::write(&pdf, b"%PDF-1.4").expect("write pdf placeholder");
        let no_venv = resolve_pdf_worker_plan_in_dir(&tmp, &epub, None, None, false);
        match no_venv {
            PdfWorkerPlan::EpubOnly { info_line } => {
                assert!(info_line.starts_with("[INFO] "));
                assert!(info_line.contains(".venv"));
            }
            other => panic!("expected EpubOnly, got {:?}", other),
        }

        // 5. Auto-detected workers/pdf_visuals/.venv -> Ready
        let venv_py = if cfg!(windows) {
            tmp.join("workers")
                .join("pdf_visuals")
                .join(".venv")
                .join("Scripts")
                .join("python.exe")
        } else {
            tmp.join("workers")
                .join("pdf_visuals")
                .join(".venv")
                .join("bin")
                .join("python")
        };
        fs::create_dir_all(venv_py.parent().expect("venv parent")).expect("create venv dirs");
        fs::write(&venv_py, b"").expect("write fake python file");
        let ready = resolve_pdf_worker_plan_in_dir(&tmp, &epub, None, None, false);
        assert_eq!(
            ready,
            PdfWorkerPlan::Ready {
                pdf_path: pdf,
                python_path: venv_py,
            }
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::json;

use common::{
    bin_cmd, build_fixture_epub, valid_synthesis_json, write_routes_file, MockLocalServer,
    MockReply, TestDir,
};
use skill_builder::assemble::SkillManifest;
use skill_builder::pdf_worker::detect_image_dimensions;

fn locate_sample_pdf() -> Option<PathBuf> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        PathBuf::from("tests/fixtures/sample.pdf"),
        PathBuf::from("../../tests/fixtures/sample.pdf"),
        manifest_dir.join("../../tests/fixtures/sample.pdf"),
    ];
    candidates.into_iter().find(|candidate| {
        fs::symlink_metadata(candidate)
            .map(|m| m.is_file() && !m.file_type().is_symlink())
            .unwrap_or(false)
    })
}

fn start_three_chapter_server() -> MockLocalServer {
    MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json(
            "pipeline-architecture",
            "Splits streaming workloads into isolated bounded stages.",
            false,
        )),
        MockReply::ChatContent(valid_synthesis_json(
            "ring-buffers",
            "Implements low-latency single-producer single-consumer queues.",
            true,
        )),
        MockReply::ChatContent(valid_synthesis_json(
            "latency-budgets",
            "Defines per-stage time ceilings and overflow policies.",
            false,
        )),
    ])
}

#[test]
fn no_pdf_worker_flag_exits_zero_and_prints_info_line() {
    let temp = TestDir::new("phase5_no_pdf_worker");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = start_three_chapter_server();
    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let output = bin_cmd()
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--no-bus", "--no-pdf-worker"])
        .output()
        .expect("run skill_builder build --no-pdf-worker");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0 with --no-pdf-worker; stderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );
    assert!(stdout.is_ascii());

    let info_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("[INFO] "))
        .collect();
    assert_eq!(
        info_lines.len(),
        1,
        "expected exactly one [INFO] line for --no-pdf-worker; got:\n{}",
        stdout
    );
    assert!(
        info_lines[0].contains("--no-pdf-worker") && info_lines[0].contains("EPUB-only"),
        "unexpected [INFO] line: {}",
        info_lines[0]
    );

    let native_png = output_dir
        .join("practical-signal-processing-pipelines")
        .join("pipeline-architecture")
        .join("assets")
        .join("pipeline_diagram.png");
    assert!(
        native_png.is_file(),
        "EPUB native image extraction must stay unchanged"
    );
}

#[test]
fn missing_pdf_prints_info_line_and_continues_epub_only() {
    let temp = TestDir::new("phase5_missing_pdf");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = start_three_chapter_server();
    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    // 1. No companion PDF beside EPUB and no --pdf flag.
    let output = bin_cmd()
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder build without companion PDF");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0 when companion PDF is absent; stderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );
    assert!(stdout.is_ascii());
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with("[INFO] ") && l.contains("No companion PDF") && l.contains("EPUB-only")),
        "expected [INFO] line noting missing companion PDF:\n{}",
        stdout
    );

    // 2. Explicit --pdf pointing to a nonexistent file also degrades cleanly.
    let missing_pdf = temp.path().join("does_not_exist.pdf");
    let output2 = bin_cmd()
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--pdf"])
        .arg(&missing_pdf)
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder build with nonexistent --pdf");

    let stdout2 = String::from_utf8_lossy(&output2.stdout);
    assert!(
        output2.status.success(),
        "expected exit 0 with nonexistent --pdf; stderr: {}",
        String::from_utf8_lossy(&output2.stderr)
    );
    assert!(
        stdout2
            .lines()
            .any(|l| l.starts_with("[INFO] ") && l.contains("was not found") && l.contains("EPUB-only")),
        "expected [INFO] line noting missing explicit --pdf:\n{}",
        stdout2
    );
}

#[test]
fn nonexistent_python_path_prints_plain_english_diagnostic_and_continues_epub_only() {
    let temp = TestDir::new("phase5_bad_python");
    let epub_path = build_fixture_epub(temp.path());
    let dummy_pdf = temp.path().join("sample.pdf");
    fs::write(&dummy_pdf, b"%PDF-1.4\n%%EOF\n").expect("write dummy companion pdf");

    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");
    let nonexistent_python = temp.path().join("missing_venv").join("python_missing");

    let server = start_three_chapter_server();
    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let output = bin_cmd()
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--pdf"])
        .arg(&dummy_pdf)
        .args(["--python"])
        .arg(&nonexistent_python)
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder build with nonexistent --python");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected exit 0 when --python does not exist; stderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );
    assert!(stdout.is_ascii());
    assert!(
        stdout.lines().any(|line| {
            line.starts_with("[INFO] ")
                && line.contains("Configured Python interpreter")
                && line.contains("was not found")
                && line.contains("EPUB-only")
        }),
        "expected plain-English diagnostic for nonexistent --python:\n{}",
        stdout
    );
    assert!(stdout.contains("Audit passed:"));
}

#[test]
fn pdf_worker_extracts_figure_into_assets_and_passes_audit_when_python_env_set() {
    let python_path = match std::env::var("SKILL_BUILDER_PYTHON") {
        Ok(val) if !val.trim().is_empty() => val,
        _ => {
            println!(
                "Skipping PDF worker integration test: SKILL_BUILDER_PYTHON is not set."
            );
            return;
        }
    };

    let sample_pdf = locate_sample_pdf().expect(
        "tests/fixtures/sample.pdf must exist when SKILL_BUILDER_PYTHON is set; run `python tests/fixtures/make_sample_pdf.py` first",
    );

    let temp = TestDir::new("phase5_live_pdf_worker");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = start_three_chapter_server();
    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    // The sample EPUB's embedded PNG is 8x8 px; --min-figure-px 500 forces a PDF worker request.
    let output = bin_cmd()
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--pdf"])
        .arg(&sample_pdf)
        .args(["--python", &python_path])
        .args(["--min-figure-px", "500"])
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder build with live Python PDF worker");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "build with live PDF worker must succeed; stderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );
    assert!(stdout.is_ascii());
    assert!(
        stdout.contains("[HEARTBEAT] PDF figure worker ready on 127.0.0.1:"),
        "expected worker startup heartbeat:\n{}",
        stdout
    );
    assert!(
        stdout.contains("requesting \"Figure 1.1\" from companion PDF"),
        "expected figure request heartbeat:\n{}",
        stdout
    );
    assert!(
        stdout.contains("assets/figure_1_1.png") && stdout.contains("pypdf-raster"),
        "expected figure extraction result heartbeat:\n{}",
        stdout
    );

    let skill_dir = output_dir
        .join("practical-signal-processing-pipelines")
        .join("pipeline-architecture");
    let epub_png = skill_dir.join("assets").join("pipeline_diagram.png");
    let pdf_png = skill_dir.join("assets").join("figure_1_1.png");
    assert!(epub_png.is_file(), "native EPUB asset must still be extracted");
    assert!(
        pdf_png.is_file(),
        "expected PDF-extracted figure PNG at {}",
        pdf_png.display()
    );

    let png_bytes = fs::read(&pdf_png).expect("read extracted figure PNG");
    assert_eq!(
        detect_image_dimensions(&png_bytes),
        Some((64, 64)),
        "extracted PNG must match the 64x64 raster XObject from tests/fixtures/sample.pdf"
    );

    let skill_md = fs::read_to_string(skill_dir.join("SKILL.md")).expect("read SKILL.md");
    assert!(
        skill_md.contains("assets/figure_1_1.png"),
        "SKILL.md must link extracted PDF figure with a relative path:\n{}",
        skill_md
    );

    let manifest: SkillManifest = serde_json::from_str(
        &fs::read_to_string(skill_dir.join("manifest.json")).expect("read manifest.json"),
    )
    .expect("parse manifest.json");
    assert!(
        manifest
            .files
            .assets
            .contains(&"assets/figure_1_1.png".to_string()),
        "manifest.json must list assets/figure_1_1.png"
    );

    let audit_out = bin_cmd()
        .args(["audit"])
        .arg(&output_dir)
        .output()
        .expect("run skill_builder audit");
    let audit_stdout = String::from_utf8_lossy(&audit_out.stdout);
    let audit_stderr = String::from_utf8_lossy(&audit_out.stderr);
    assert!(
        audit_out.status.success(),
        "skill_builder audit must pass cleanly; stderr:\n{}\nstdout:\n{}",
        audit_stderr,
        audit_stdout
    );
    assert!(audit_stdout.contains("0 problem(s) found."));
}

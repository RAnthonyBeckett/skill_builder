mod common;

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use serde_json::{json, Value};
use zip::ZipArchive;

use common::{
    bin_cmd, valid_synthesis_json, write_routes_file, MockLocalServer, MockReply, TestDir,
};
use skill_builder::fixture::build_epub_from_entries;
use skill_builder::router::RouterIndex;
use skill_builder::state::{BatchBookStatus, StateDb};

fn build_synthetic_book(
    epub_path: &Path,
    book_id: &str,
    title: &str,
    author: &str,
    ch1_title: &str,
    ch1_body_html: &str,
) {
    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;

    let opf_xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:uuid:{}</dc:identifier>
    <dc:title>{}</dc:title>
    <dc:creator>{}</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="ch1"/>
  </spine>
</package>"#,
        book_id, title, author
    );

    let ch1_xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
  <head><title>{}</title></head>
  <body>
    <h1>{}</h1>
    {}
  </body>
</html>"#,
        ch1_title, ch1_title, ch1_body_html
    );

    build_epub_from_entries(
        epub_path,
        &[
            ("META-INF/container.xml", container_xml),
            ("OEBPS/content.opf", opf_xml.as_bytes()),
            ("OEBPS/ch1.xhtml", ch1_xhtml.as_bytes()),
        ],
    )
    .expect("build synthetic epub");
}

fn assert_zip_contains_valid_skill_md(zip_path: &Path, expected_skill_name: &str) {
    assert!(
        zip_path.is_file(),
        "expected zip archive at {}",
        zip_path.display()
    );
    let file = File::open(zip_path).expect("open zip archive");
    let mut archive = ZipArchive::new(file).expect("parse zip archive");
    assert!(!archive.is_empty(), "zip archive must not be empty");

    let mut found_skill_md = false;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).expect("read zip entry");
        let name = entry.name().replace('\\', "/");
        if name == "SKILL.md" || name.ends_with("/SKILL.md") {
            let mut text = String::new();
            entry
                .read_to_string(&mut text)
                .expect("read SKILL.md from zip");
            assert!(text.starts_with("---"), "SKILL.md must start with YAML front matter");
            assert!(
                text.contains(&format!("name: {}", expected_skill_name)),
                "SKILL.md in {} should list skill '{}':\n{}",
                zip_path.display(),
                expected_skill_name,
                text
            );
            assert!(text.contains("## Use When"));
            assert!(text.contains("## NOT For"));
            found_skill_md = true;
            break;
        }
    }
    assert!(
        found_skill_md,
        "zip archive {} must contain a SKILL.md entry",
        zip_path.display()
    );
}

fn locate_colab_notebook() -> PathBuf {
    let candidates = [
        PathBuf::from("colab/batch_runner.ipynb"),
        PathBuf::from("../../colab/batch_runner.ipynb"),
    ];
    for candidate in &candidates {
        if candidate.is_file() {
            return candidate.clone();
        }
    }
    panic!("could not locate colab/batch_runner.ipynb from current working directory");
}

fn cell_source_text(cell: &Value) -> String {
    match cell.get("source") {
        Some(Value::Array(lines)) => lines
            .iter()
            .filter_map(|v| v.as_str())
            .collect::<Vec<&str>>()
            .join(""),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

#[test]
fn batch_end_to_end_zips_skips_completed_and_resumes_from_drive_copy() {
    let temp = TestDir::new("phase6_batch_e2e");
    let fake_drive_in = temp.path().join("fake_drive_in");
    let fake_scratch = temp.path().join("fake_scratch");
    let fake_drive_out = temp.path().join("fake_drive_out");
    let scratch_state_db = temp.path().join("scratch_state.db");
    let routes_path = temp.path().join("routes.json");

    fs::create_dir_all(&fake_drive_in).expect("create fake_drive_in");
    fs::create_dir_all(&fake_scratch).expect("create fake_scratch");
    fs::create_dir_all(&fake_drive_out).expect("create fake_drive_out");

    build_synthetic_book(
        &fake_drive_in.join("01_storage_book.epub"),
        "11111111-2222-3333-4444-555555555551",
        "Distributed Storage Internals",
        "Morgan Patel",
        "Chapter 1: Write-Ahead Logging",
        "<p>Write-ahead logs guarantee crash durability by flushing sequential frames before updating B-tree pages.</p>",
    );
    build_synthetic_book(
        &fake_drive_in.join("02_network_book.epub"),
        "11111111-2222-3333-4444-555555555552",
        "Packet Pipeline Design",
        "Jordan Blake",
        "Chapter 1: Zero-Copy Framing",
        "<p>Zero-copy framing avoids duplicate buffer copies between network ring queues and parser stages.</p>",
    );

    // Run 1: process both books end-to-end.
    let server1 = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json(
            "write-ahead-logging",
            "Crash durability via sequential append-only log commits.",
            false,
        )),
        MockReply::ChatContent(valid_synthesis_json(
            "zero-copy-framing",
            "Packet parsing directly over bounded ring buffers without extra copies.",
            false,
        )),
    ]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server1.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let out1 = bin_cmd()
        .args(["batch", "--input-dir"])
        .arg(&fake_drive_in)
        .args(["--scratch-dir"])
        .arg(&fake_scratch)
        .args(["--output-dir"])
        .arg(&fake_drive_out)
        .args(["--state-db"])
        .arg(&scratch_state_db)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder batch (run 1)");

    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "batch run 1 must succeed; stderr:\n{}\nstdout:\n{}",
        stderr1,
        stdout1
    );
    assert!(stdout1.is_ascii(), "stdout must be strictly ASCII:\n{}", stdout1);
    assert!(stdout1.contains("[HEARTBEAT] Batch plan: 2 book(s) to do, 0 already done"));
    assert!(stdout1.contains("[Book 1/2: \"Distributed Storage Internals\"]"));
    assert!(stdout1.contains("[Book 2/2: \"Packet Pipeline Design\"]"));
    assert!(stdout1.contains("zip written to"));
    assert!(stdout1.contains("state DB copied back to"));
    assert!(stdout1.contains("scratch wiped."));
    assert!(stdout1.contains("[HEARTBEAT] Batch summary: 2 of 2 book(s) completed"));
    assert_eq!(server1.chat_requests().len(), 2);
    assert_eq!(server1.eval_requests().len(), 2);

    // After completion, fake_scratch must be completely empty (no book files left).
    let remaining_scratch: Vec<PathBuf> = fs::read_dir(&fake_scratch)
        .expect("read fake_scratch")
        .map(|e| e.expect("scratch entry").path())
        .collect();
    assert!(
        remaining_scratch.is_empty(),
        "fake_scratch must be empty after batch completion, found: {:?}",
        remaining_scratch
    );

    // Verify both valid .zip archives in fake_drive_out and SKILL.md inside each.
    let zip1 = fake_drive_out.join("distributed-storage-internals.zip");
    let zip2 = fake_drive_out.join("packet-pipeline-design.zip");
    assert_zip_contains_valid_skill_md(&zip1, "write-ahead-logging");
    assert_zip_contains_valid_skill_md(&zip2, "zero-copy-framing");

    // Verify synced SQLite DB copy in fake_drive_out records both books completed.
    let drive_db_copy = fake_drive_out.join("scratch_state.db");
    assert!(
        drive_db_copy.is_file(),
        "updated state DB must be copied back to fake_drive_out"
    );
    {
        let db = StateDb::open(&drive_db_copy).expect("open copied drive state db");
        let rec1 = db
            .get_batch_book("01_storage_book.epub")
            .expect("query book 1")
            .expect("book 1 row exists");
        assert_eq!(rec1.status, BatchBookStatus::Completed);
        assert_eq!(
            rec1.zip_filename.as_deref(),
            Some("distributed-storage-internals.zip")
        );

        let rec2 = db
            .get_batch_book("02_network_book.epub")
            .expect("query book 2")
            .expect("book 2 row exists");
        assert_eq!(rec2.status, BatchBookStatus::Completed);
        assert_eq!(
            rec2.zip_filename.as_deref(),
            Some("packet-pipeline-design.zip")
        );
    }

    // Verify unified SKILL_ROUTER.md and router.json list skills from both books.
    let router_md_path = fake_drive_out.join("SKILL_ROUTER.md");
    let router_json_path = fake_drive_out.join("router.json");
    assert!(router_md_path.is_file());
    assert!(router_json_path.is_file());

    let router_md = fs::read_to_string(&router_md_path).expect("read SKILL_ROUTER.md");
    assert!(router_md.contains("write-ahead-logging"));
    assert!(router_md.contains("zero-copy-framing"));
    assert!(router_md.contains("Distributed Storage Internals"));
    assert!(router_md.contains("Packet Pipeline Design"));

    let index: RouterIndex =
        serde_json::from_str(&fs::read_to_string(&router_json_path).expect("read router.json"))
            .expect("parse router.json");
    assert_eq!(index.books_found, 2);
    assert_eq!(index.skills_indexed, 2);
    assert!(index.skills.iter().any(|s| s.name == "write-ahead-logging"));
    assert!(index.skills.iter().any(|s| s.name == "zero-copy-framing"));

    // Run 2: re-running batch skips both completed books immediately (0 new chat requests).
    let server2 = MockLocalServer::start(vec![]);
    write_routes_file(
        &routes_path,
        json!({
            "url": server2.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let out2 = bin_cmd()
        .args(["batch", "--input-dir"])
        .arg(&fake_drive_in)
        .args(["--scratch-dir"])
        .arg(&fake_scratch)
        .args(["--output-dir"])
        .arg(&fake_drive_out)
        .args(["--state-db"])
        .arg(&scratch_state_db)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder batch (run 2 skip)");

    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2.status.success(),
        "batch run 2 must succeed; stderr:\n{}\nstdout:\n{}",
        String::from_utf8_lossy(&out2.stderr),
        stdout2
    );
    assert!(
        server2.chat_requests().is_empty(),
        "re-run must send 0 new chat requests for completed books"
    );
    assert!(
        server2.eval_requests().is_empty(),
        "re-run must send 0 new eval requests for completed books"
    );
    assert!(stdout2.contains("[HEARTBEAT] Batch plan: 0 book(s) to do, 2 already done"));

    // Run 3: resume-from-Drive-copy after deleting the local scratch state DB.
    fs::remove_file(&scratch_state_db).expect("delete local scratch state DB");
    assert!(!scratch_state_db.exists());

    let server3 = MockLocalServer::start(vec![]);
    write_routes_file(
        &routes_path,
        json!({
            "url": server3.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let out3 = bin_cmd()
        .args(["batch", "--input-dir"])
        .arg(&fake_drive_in)
        .args(["--scratch-dir"])
        .arg(&fake_scratch)
        .args(["--output-dir"])
        .arg(&fake_drive_out)
        .args(["--state-db"])
        .arg(&scratch_state_db)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder batch (run 3 resume from Drive copy)");

    let stdout3 = String::from_utf8_lossy(&out3.stdout);
    assert!(
        out3.status.success(),
        "batch run 3 (resume from Drive copy) must succeed; stderr:\n{}\nstdout:\n{}",
        String::from_utf8_lossy(&out3.stderr),
        stdout3
    );
    assert!(
        scratch_state_db.is_file(),
        "resumed state DB must be restored to --state-db path"
    );
    assert!(stdout3.contains("Resuming state database from output copy"));
    assert!(stdout3.contains("[HEARTBEAT] Batch plan: 0 book(s) to do, 2 already done"));
    assert!(
        server3.chat_requests().is_empty(),
        "resumed run must skip both books with 0 new chat requests"
    );
    assert!(
        server3.eval_requests().is_empty(),
        "resumed run must skip both books with 0 new eval requests"
    );
}

#[test]
fn batch_failed_book_marked_failed_not_zipped_scratch_wiped_and_other_book_completes() {
    let temp = TestDir::new("phase6_batch_partial_failure");
    let fake_drive_in = temp.path().join("fake_drive_in");
    let fake_scratch = temp.path().join("fake_scratch");
    let fake_drive_out = temp.path().join("fake_drive_out");
    // Place state DB inside fake_scratch (mirroring the Colab layout) to verify
    // per-book scratch wiping removes all book files without touching state.db.
    let scratch_state_db = fake_scratch.join("state.db");
    let routes_path = temp.path().join("routes.json");

    fs::create_dir_all(&fake_drive_in).expect("create fake_drive_in");
    fs::create_dir_all(&fake_scratch).expect("create fake_scratch");
    fs::create_dir_all(&fake_drive_out).expect("create fake_drive_out");

    build_synthetic_book(
        &fake_drive_in.join("01_broken_book.epub"),
        "22222222-3333-4444-5555-666666666661",
        "Broken Pipeline Guide",
        "Taylor Chen",
        "Chapter 1: Unparseable Responses",
        "<p>This synthetic chapter will receive malformed model responses on every retry attempt.</p>",
    );
    build_synthetic_book(
        &fake_drive_in.join("02_healthy_book.epub"),
        "22222222-3333-4444-5555-666666666662",
        "Healthy Telemetry Guide",
        "Alex Rivera",
        "Chapter 1: Metric Sampling",
        "<p>Metric sampling tracks bounded stage latency percentiles with fixed memory overhead.</p>",
    );

    // Book 1 gets garbage for both attempts (--max-retries 2); Book 2 gets valid JSON.
    let server = MockLocalServer::start(vec![
        MockReply::ChatContent("this is not json at all".to_string()),
        MockReply::ChatContent("still complete garbage without braces".to_string()),
        MockReply::ChatContent(valid_synthesis_json(
            "metric-sampling",
            "Fixed-memory stage latency sampling and histogram reporting.",
            false,
        )),
    ]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let out = bin_cmd()
        .args(["batch", "--input-dir"])
        .arg(&fake_drive_in)
        .args(["--scratch-dir"])
        .arg(&fake_scratch)
        .args(["--output-dir"])
        .arg(&fake_drive_out)
        .args(["--state-db"])
        .arg(&scratch_state_db)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--max-retries", "2", "--no-bus"])
        .output()
        .expect("run skill_builder batch with one failing book");

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "batch must exit non-zero when one book fails; stderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );
    assert!(stdout.is_ascii());
    assert!(
        stdout.contains("marked failed (partial output NOT zipped)"),
        "expected failure heartbeat:\n{}",
        stdout
    );
    assert!(
        stdout.contains("Failed books (1):") && stdout.contains("Broken Pipeline Guide"),
        "expected failed book summary and retry hint:\n{}",
        stdout
    );
    assert!(
        stdout.contains("skill_builder batch --input-dir"),
        "expected retry command in summary:\n{}",
        stdout
    );

    // Book 1 must NOT be zipped; Book 2 must be zipped and valid.
    assert!(
        !fake_drive_out.join("broken-pipeline-guide.zip").exists(),
        "failed book must never be zipped as complete"
    );
    assert_zip_contains_valid_skill_md(
        &fake_drive_out.join("healthy-telemetry-guide.zip"),
        "metric-sampling",
    );

    // Verify no lingering temporary files in fake_drive_out.
    for entry in fs::read_dir(&fake_drive_out).expect("read fake_drive_out") {
        let name = entry.expect("out entry").file_name();
        let name_str = name.to_string_lossy();
        assert!(
            !name_str.contains(".tmp."),
            "temporary file left behind in fake_drive_out: {}",
            name_str
        );
    }

    // Verify fake_scratch has NO book files or subdirectories left (only state.db).
    for entry in fs::read_dir(&fake_scratch).expect("read fake_scratch") {
        let path = entry.expect("scratch entry").path();
        assert!(
            path.is_file(),
            "no book working folders may remain in fake_scratch: {}",
            path.display()
        );
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(
            name.starts_with("state.db"),
            "unexpected leftover file in fake_scratch: {}",
            name
        );
    }

    // Verify synced state DB copy in fake_drive_out marks Book 1 failed with reason and Book 2 completed.
    let drive_db = fake_drive_out.join("state.db");
    assert!(drive_db.is_file(), "state.db must be copied back to fake_drive_out");
    let db = StateDb::open(&drive_db).expect("open copied state.db");

    let failed_rec = db
        .get_batch_book("01_broken_book.epub")
        .expect("query book 1")
        .expect("book 1 record exists");
    assert_eq!(failed_rec.status, BatchBookStatus::Failed);
    assert!(
        failed_rec
            .last_error
            .as_deref()
            .map(|e| !e.trim().is_empty())
            .unwrap_or(false),
        "failed book must store a plain-English failure reason"
    );

    let ok_rec = db
        .get_batch_book("02_healthy_book.epub")
        .expect("query book 2")
        .expect("book 2 record exists");
    assert_eq!(ok_rec.status, BatchBookStatus::Completed);

    // Unified router still lists the completed book's skill.
    let index: RouterIndex = serde_json::from_str(
        &fs::read_to_string(fake_drive_out.join("router.json")).expect("read router.json"),
    )
    .expect("parse router.json");
    assert_eq!(index.books_found, 1);
    assert_eq!(index.skills_indexed, 1);
    assert_eq!(index.skills[0].name, "metric-sampling");
}

#[test]
fn old_state_db_without_batch_table_opens_cleanly_and_supports_batch_tracking() {
    let temp = TestDir::new("phase6_old_db_compat");
    let db_path = temp.path().join("legacy_state.db");

    // Simulate an older Phase 2/3/4 SQLite database without batch_books.
    {
        let conn = Connection::open(&db_path).expect("create legacy sqlite db");
        conn.execute_batch(
            "
            CREATE TABLE runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_key TEXT NOT NULL UNIQUE,
                command TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
            INSERT INTO runs (run_key, command, status) VALUES ('build:old-book', 'build', 'done');
            ",
        )
        .expect("seed legacy schema");
    }

    let db = StateDb::open(&db_path).expect("old state DB must open cleanly");
    db.register_batch_book("legacy_book.epub")
        .expect("register batch book on old db");
    db.mark_batch_book_completed(
        "legacy_book.epub",
        "legacy-book",
        "Legacy Book",
        "legacy-book.zip",
    )
    .expect("mark batch book completed");
    db.checkpoint_wal().expect("checkpoint WAL");

    let rows = db.list_batch_books().expect("list batch books");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, BatchBookStatus::Completed);
    assert_eq!(rows[0].zip_filename.as_deref(), Some("legacy-book.zip"));
}

#[test]
fn batch_help_lists_required_flags_and_resume_rule() {
    let out = bin_cmd()
        .args(["batch", "--help"])
        .output()
        .expect("run skill_builder batch --help");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "batch --help must exit 0");
    assert!(stdout.is_ascii(), "batch --help must be ASCII-only");

    for flag in [
        "--input-dir",
        "--scratch-dir",
        "--output-dir",
        "--state-db",
        "--routes",
        "--max-retries",
        "--no-bus",
        "--bus-url",
        "--python",
        "--no-pdf-worker",
        "--min-figure-px",
        "--max-chapter-chars",
        "--heartbeat-secs",
    ] {
        assert!(
            stdout.contains(flag),
            "batch --help should document flag '{}':\n{}",
            flag,
            stdout
        );
    }
    assert!(
        stdout.contains("<output-dir>/<state-db file name>"),
        "batch --help must document the state DB resume-from-output-dir rule:\n{}",
        stdout
    );
}

#[test]
fn colab_batch_runner_notebook_is_valid_nbformat4_with_markdown_build_and_unassign() {
    let nb_path = locate_colab_notebook();
    let raw = fs::read_to_string(&nb_path).expect("read colab/batch_runner.ipynb");
    let parsed: Value =
        serde_json::from_str(&raw).expect("colab/batch_runner.ipynb must be valid JSON");

    assert_eq!(
        parsed.get("nbformat").and_then(|v| v.as_u64()),
        Some(4),
        "notebook must use nbformat 4"
    );

    let cells = parsed
        .get("cells")
        .and_then(|v| v.as_array())
        .expect("notebook must contain a 'cells' array");
    assert!(
        !cells.is_empty(),
        "notebook must contain at least one cell"
    );

    let mut code_cell_count = 0usize;
    let mut all_code_source = String::new();

    for (idx, cell) in cells.iter().enumerate() {
        let cell_type = cell
            .get("cell_type")
            .and_then(|v| v.as_str())
            .expect("each cell must have a string cell_type");
        if cell_type == "code" {
            code_cell_count += 1;
            assert!(
                idx > 0,
                "code cell at index 0 must be preceded by a markdown cell"
            );
            let prev = &cells[idx - 1];
            assert_eq!(
                prev.get("cell_type").and_then(|v| v.as_str()),
                Some("markdown"),
                "code cell at index {} must be immediately preceded by a markdown cell",
                idx
            );
            assert!(
                !cell_source_text(prev).trim().is_empty(),
                "markdown cell preceding code cell at index {} must not be empty",
                idx
            );
            all_code_source.push_str(&cell_source_text(cell));
            all_code_source.push('\n');
        }
    }

    assert!(
        code_cell_count >= 5,
        "expected at least 5 code cells in batch_runner.ipynb, found {}",
        code_cell_count
    );
    assert!(
        all_code_source.contains("cargo build --release"),
        "notebook code cells must compile skill_builder with 'cargo build --release'"
    );

    let last_cell = cells.last().expect("notebook must have a last cell");
    assert_eq!(
        last_cell.get("cell_type").and_then(|v| v.as_str()),
        Some("code"),
        "the LAST cell in batch_runner.ipynb must be a code cell"
    );
    let last_source = cell_source_text(last_cell);
    assert!(
        last_source.contains("runtime.unassign()"),
        "the LAST cell in batch_runner.ipynb must contain 'runtime.unassign()'"
    );
}

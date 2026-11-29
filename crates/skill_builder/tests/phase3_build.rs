mod common;

use std::fs;

use serde_json::{json, Value};

use common::{
    bin_cmd, build_fixture_epub, unused_ephemeral_port, valid_synthesis_json, write_routes_file,
    MockLocalServer, MockReply, TestDir,
};
use skill_builder::epub::parse_epub;
use skill_builder::fixture::build_epub_from_entries;
use skill_builder::state::{ChapterStatus, StateDb};
use skill_builder::synthesis::{slugify, ChapterSynthesis};

#[test]
fn clean_end_to_end_run_synthesizes_all_fixture_chapters() {
    let temp = TestDir::new("clean_e2e");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = MockLocalServer::start(vec![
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
    ]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000,
            "headers": { "X-Test-Client": "phase3-private-header" },
            "model": "local-test",
            "max_tokens": 2048,
            "temperature": 0.1,
            "response_format": "json_object"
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
        .args(["--bus-url", &server.bus_url()])
        .output()
        .expect("run skill_builder build");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected clean exit; stderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );
    assert!(stdout.is_ascii(), "stdout must be strictly ASCII:\n{}", stdout);
    assert!(
        !stdout.contains("X-Test-Client") && !stdout.contains("phase3-private-header"),
        "heartbeat output must never leak HTTP headers:\n{}",
        stdout
    );

    // Verify Rusty Bus registration contract.
    let reg_reqs = server.register_requests();
    assert_eq!(reg_reqs.len(), 1, "expected 1 POST /agents/register call");
    assert_eq!(reg_reqs[0].method, "POST");
    let reg_json: Value = serde_json::from_str(&reg_reqs[0].body).expect("parse register body");
    assert_eq!(reg_json["member_id"], "skill_builder");
    assert_eq!(reg_json["display_name"], "Skill Builder");
    assert_eq!(reg_json["kind"], "agent");

    // Verify 3 chapter calls sent directly to /v1/chat/completions.
    let chat_reqs = server.chat_requests();
    assert_eq!(chat_reqs.len(), 3, "expected 3 model calls for 3 chapters");
    let ch2_req: Value = serde_json::from_str(&chat_reqs[1].body).expect("parse ch2 request");
    assert_eq!(ch2_req["model"], "local-test");
    assert_eq!(ch2_req["max_tokens"], 2048);
    assert_eq!(ch2_req["response_format"], json!({ "type": "json_object" }));
    let ch2_user_msg = ch2_req["messages"][1]["content"].as_str().unwrap_or("");
    assert!(ch2_user_msg.contains("language: cpp"));
    assert!(ch2_user_msg.contains("language: python"));

    // Verify heartbeats include plan, chapter tags, host:port, saved paths, and summary.
    let expected_host_port = format!("127.0.0.1:{}", server.port());
    assert!(stdout.contains("[HEARTBEAT] Build plan for"));
    assert!(stdout.contains("[Chapter 1/3: \"Chapter 1: Pipeline Architecture\"]"));
    assert!(stdout.contains("[Chapter 2/3: \"Chapter 2: Low-Latency Buffer Implementation\"]"));
    assert!(stdout.contains("[Chapter 3/3: \"Chapter 3: Latency Budgets and Reference Metrics\"]"));
    assert!(stdout.contains(&expected_host_port));
    assert!(stdout.contains("saved validated JSON to"));
    assert!(stdout.contains("[HEARTBEAT] Build summary for"));

    // Verify all 3 chapter JSON files on disk parse strictly into ChapterSynthesis.
    let chapters_dir = output_dir
        .join("practical-signal-processing-pipelines")
        .join("chapters");
    let expected_files = [
        "01-chapter-1-pipeline-architecture.json",
        "02-chapter-2-low-latency-buffer-implementation.json",
        "03-chapter-3-latency-budgets-and-reference-metrics.json",
    ];
    for name in expected_files {
        let path = chapters_dir.join(name);
        assert!(path.is_file(), "expected output JSON file at {}", path.display());
        let raw = fs::read_to_string(&path).expect("read output JSON");
        let parsed: ChapterSynthesis =
            serde_json::from_str(&raw).expect("output JSON must match ChapterSynthesis schema");
        assert!(!parsed.use_when.is_empty());
        assert!(!parsed.not_for.is_empty());
    }

    // Verify SQLite checkpoint database has all 3 chapters done with validated JSON.
    let db = StateDb::open(&state_db).expect("open state db");
    let run_id = db
        .upsert_run("build:practical-signal-processing-pipelines", "build")
        .expect("fetch run");
    let book_id = db
        .upsert_book(
            run_id,
            "practical-signal-processing-pipelines",
            &epub_path.display().to_string(),
            "Practical Signal Processing Pipelines",
            3,
            None,
        )
        .expect("fetch book");
    let rows = db.list_chapters(book_id).expect("list chapters");
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert_eq!(row.status, ChapterStatus::Done);
        let stored = row.validated_json.expect("validated_json stored");
        let _: ChapterSynthesis =
            serde_json::from_str(&stored).expect("SQLite JSON must match schema");
    }
}

#[test]
fn malformed_json_on_chapter_2_retries_and_succeeds() {
    let temp = TestDir::new("malformed_retry");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json("ch1", "Chapter 1 summary.", false)),
        // Chapter 2 attempt 1: truncated JSON object.
        MockReply::ChatContent(
            r#"{"domain_tag": "ring-buffers", "summary": "cut off mid-stream"#.to_string(),
        ),
        // Chapter 2 attempt 2: valid JSON.
        MockReply::ChatContent(valid_synthesis_json("ch2", "Chapter 2 fixed summary.", true)),
        MockReply::ChatContent(valid_synthesis_json("ch3", "Chapter 3 summary.", false)),
    ]);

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
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder build");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "expected build to succeed after retry; stderr:\n{}\nstdout:\n{}",
        stderr,
        stdout
    );

    let chat_reqs = server.chat_requests();
    assert_eq!(chat_reqs.len(), 4, "expected 4 requests (1 retry on chapter 2)");

    // Verify retry request included a targeted correction prompt quoting the validation error.
    let retry_body: Value = serde_json::from_str(&chat_reqs[2].body).expect("parse retry req");
    let retry_msgs = retry_body["messages"].as_array().expect("messages array");
    assert_eq!(retry_msgs.len(), 4, "retry should send system, user, assistant, correction");
    let correction = retry_msgs[3]["content"].as_str().unwrap_or("");
    assert!(
        correction.contains("validation error"),
        "correction prompt should quote the validation error:\n{}",
        correction
    );

    // Verify plain-English retry [HEARTBEAT] line was printed.
    assert!(
        stdout.contains("[HEARTBEAT]")
            && stdout.contains("not valid JSON")
            && stdout.contains("retrying, attempt 2 of 3"),
        "expected plain-English retry heartbeat in stdout:\n{}",
        stdout
    );

    // Verify chapter 2 ended done on disk.
    let ch2_file = output_dir
        .join("practical-signal-processing-pipelines")
        .join("chapters")
        .join("02-chapter-2-low-latency-buffer-implementation.json");
    assert!(ch2_file.is_file());
    let ch2_parsed: ChapterSynthesis =
        serde_json::from_str(&fs::read_to_string(&ch2_file).expect("read ch2"))
            .expect("parse ch2 json");
    assert_eq!(ch2_parsed.domain_tag, "ch2");
}

#[test]
fn crash_simulation_stop_after_chapters_resumes_without_repeating_done_chapters() {
    let temp = TestDir::new("crash_resume");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    // Run 1: stop cleanly right after chapter 2 is saved.
    let server1 = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json("ch1", "Chapter 1 summary.", false)),
        MockReply::ChatContent(valid_synthesis_json("ch2", "Chapter 2 summary.", true)),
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
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--no-bus", "--stop-after-chapters", "2"])
        .output()
        .expect("run 1");

    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        out1.status.success(),
        "run 1 should exit cleanly; stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert_eq!(server1.chat_requests().len(), 2);
    assert!(stdout1.contains("--stop-after-chapters 2"));

    let chapters_dir = output_dir
        .join("practical-signal-processing-pipelines")
        .join("chapters");
    assert!(chapters_dir
        .join("01-chapter-1-pipeline-architecture.json")
        .is_file());
    assert!(chapters_dir
        .join("02-chapter-2-low-latency-buffer-implementation.json")
        .is_file());
    assert!(!chapters_dir
        .join("03-chapter-3-latency-budgets-and-reference-metrics.json")
        .exists());

    // Run 2: resume against the SAME state DB without --stop-after-chapters.
    let server2 = MockLocalServer::start(vec![MockReply::ChatContent(valid_synthesis_json(
        "ch3",
        "Chapter 3 summary.",
        false,
    ))]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server2.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let out2 = bin_cmd()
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
        .expect("run 2");

    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        out2.status.success(),
        "run 2 should finish cleanly; stderr: {}\nstdout:\n{}",
        String::from_utf8_lossy(&out2.stderr),
        stdout2
    );

    // Chapters 1 and 2 must NOT be requested again.
    let run2_reqs = server2.chat_requests();
    assert_eq!(
        run2_reqs.len(),
        1,
        "resumed run must request only chapter 3, never chapters 1-2"
    );
    assert!(
        run2_reqs[0].body.contains("Chapter 3: Latency Budgets and Reference Metrics"),
        "single resumed request must be for Chapter 3"
    );
    assert!(
        !run2_reqs[0].body.contains("Chapter 1: Pipeline Architecture")
            && !run2_reqs[0].body.contains("Chapter 2: Low-Latency Buffer Implementation"),
        "chapters 1-2 must not appear in resumed request"
    );
    assert!(stdout2.contains("1 chapter(s) to do, 2 already done"));
    assert!(chapters_dir
        .join("03-chapter-3-latency-budgets-and-reference-metrics.json")
        .is_file());
}

#[test]
fn fenced_json_and_balanced_object_fallback_parse() {
    let temp = TestDir::new("fenced_fallback");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let fenced_ch1 = format!(
        "Sure! Here is the extracted knowledge:\n\n```json\n{}\n```\n\nLet me know if you need more.",
        valid_synthesis_json("fenced-ch1", "Extracted from a fenced json block.", false)
    );
    let prose_wrapped_ch2 = format!(
        "Note {{ignored}} before JSON output:\n{}\nDone.",
        valid_synthesis_json("balanced-ch2", "Extracted from balanced {braces} JSON.", true)
    );
    let bare_ch3 = valid_synthesis_json("bare-ch3", "Bare JSON output.", false);

    let server = MockLocalServer::start(vec![
        MockReply::ChatContent(fenced_ch1),
        MockReply::ChatContent(prose_wrapped_ch2),
        MockReply::ChatContent(bare_ch3),
    ]);

    // Minimal routes.json without optional model, max_tokens, temperature, or response_format.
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
        .args(["--no-bus"])
        .output()
        .expect("run skill_builder build");

    assert!(
        output.status.success(),
        "fenced/balanced fallback build should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Verify omitted optional fields are absent from the HTTP request JSON.
    let reqs = server.chat_requests();
    assert_eq!(reqs.len(), 3);
    let first_body: Value = serde_json::from_str(&reqs[0].body).expect("parse req 0");
    let obj = first_body.as_object().expect("request must be JSON object");
    assert_eq!(obj.get("model"), Some(&json!("local")));
    assert!(!obj.contains_key("max_tokens"));
    assert!(!obj.contains_key("temperature"));
    assert!(!obj.contains_key("response_format"));

    let chapters_dir = output_dir
        .join("practical-signal-processing-pipelines")
        .join("chapters");
    let ch1: ChapterSynthesis = serde_json::from_str(
        &fs::read_to_string(chapters_dir.join("01-chapter-1-pipeline-architecture.json"))
            .expect("read ch1"),
    )
    .expect("parse ch1");
    let ch2: ChapterSynthesis = serde_json::from_str(
        &fs::read_to_string(
            chapters_dir.join("02-chapter-2-low-latency-buffer-implementation.json"),
        )
        .expect("read ch2"),
    )
    .expect("parse ch2");
    assert_eq!(ch1.domain_tag, "fenced-ch1");
    assert_eq!(ch2.domain_tag, "balanced-ch2");
}

#[test]
fn bus_unreachable_prints_info_line_and_completes_standalone() {
    let temp = TestDir::new("bus_unreachable");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json("ch1", "Chapter 1.", false)),
        MockReply::ChatContent(valid_synthesis_json("ch2", "Chapter 2.", true)),
        MockReply::ChatContent(valid_synthesis_json("ch3", "Chapter 3.", false)),
    ]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let dead_bus_port = unused_ephemeral_port();
    let dead_bus_url = format!("http://127.0.0.1:{}", dead_bus_port);

    let output = bin_cmd()
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--bus-url", &dead_bus_url])
        .output()
        .expect("run build with unreachable bus");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "build must still succeed when bus is down; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let info_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("[INFO] Message bus"))
        .collect();
    assert_eq!(
        info_lines.len(),
        1,
        "expected exactly one [INFO] line when bus is unreachable; got:\n{}",
        stdout
    );
    assert!(
        info_lines[0].contains("continuing standalone"),
        "expected standalone notice in [INFO] line: {}",
        info_lines[0]
    );
    assert_eq!(server.chat_requests().len(), 3);
}

#[test]
fn timeout_retries_then_marks_chapter_failed_and_rerun_retries_only_failed() {
    let temp = TestDir::new("timeout_fail_and_rerun");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server1 = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json("ch1", "Chapter 1.", false)),
        // Chapter 2 attempt 1 & 2 exceed 200ms timeout.
        MockReply::DelayThenChatContent {
            delay_ms: 700,
            content: valid_synthesis_json("ch2-late-1", "Too late.", false),
        },
        MockReply::DelayThenChatContent {
            delay_ms: 700,
            content: valid_synthesis_json("ch2-late-2", "Too late.", false),
        },
        MockReply::ChatContent(valid_synthesis_json("ch3", "Chapter 3.", false)),
    ]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server1.chat_url(),
            "type": "openai",
            "timeout_ms": 200
        }),
    );

    let out1 = bin_cmd()
        .args(["build"])
        .arg(&epub_path)
        .args(["--routes"])
        .arg(&routes_path)
        .args(["--state-db"])
        .arg(&state_db)
        .args(["--output-dir"])
        .arg(&output_dir)
        .args(["--max-retries", "2", "--no-bus"])
        .output()
        .expect("run 1 with timeout");

    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        !out1.status.success(),
        "build with failed chapter should exit non-zero"
    );
    assert!(
        stdout1.contains("timed out after 200ms") && stdout1.contains("retrying, attempt 2 of 2"),
        "expected plain-English timeout retry heartbeat:\n{}",
        stdout1
    );
    assert!(
        stdout1.contains("Failed chapters (1):"),
        "expected failed chapter list at end:\n{}",
        stdout1
    );

    // Check SQLite: ch1 done, ch2 failed with plain reason, ch3 done.
    let db = StateDb::open(&state_db).expect("open state db");
    let run_id = db
        .upsert_run("build:practical-signal-processing-pipelines", "build")
        .expect("run id");
    let book_id = db
        .upsert_book(
            run_id,
            "practical-signal-processing-pipelines",
            &epub_path.display().to_string(),
            "Practical Signal Processing Pipelines",
            3,
            None,
        )
        .expect("book id");
    let rows = db.list_chapters(book_id).expect("list chapters");
    assert_eq!(rows[0].status, ChapterStatus::Done);
    assert_eq!(rows[1].status, ChapterStatus::Failed);
    assert!(
        rows[1]
            .last_error
            .as_deref()
            .unwrap_or("")
            .contains("timed out"),
        "failed chapter should record timeout reason: {:?}",
        rows[1].last_error
    );
    assert_eq!(rows[2].status, ChapterStatus::Done);
    drop(db);

    // Re-running build with a healthy endpoint should retry ONLY failed Chapter 2.
    let server2 = MockLocalServer::start(vec![MockReply::ChatContent(valid_synthesis_json(
        "ch2-recovered",
        "Chapter 2 recovered on re-run.",
        true,
    ))]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server2.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let out2 = bin_cmd()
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
        .expect("run 2 recovery");

    assert!(
        out2.status.success(),
        "re-run should finish cleanly; stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let rerun_reqs = server2.chat_requests();
    assert_eq!(
        rerun_reqs.len(),
        1,
        "re-run must send only the failed chapter (chapter 2)"
    );
    assert!(rerun_reqs[0]
        .body
        .contains("Chapter 2: Low-Latency Buffer Implementation"));
}

#[test]
fn waiting_heartbeat_emits_elapsed_time_while_model_is_slow() {
    let temp = TestDir::new("waiting_heartbeat");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = MockLocalServer::start(vec![
        MockReply::DelayThenChatContent {
            delay_ms: 1300,
            content: valid_synthesis_json("ch1-slow", "Slow chapter 1.", false),
        },
        MockReply::ChatContent(valid_synthesis_json("ch2", "Chapter 2.", true)),
        MockReply::ChatContent(valid_synthesis_json("ch3", "Chapter 3.", false)),
    ]);

    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 5000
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
        .args(["--heartbeat-secs", "1", "--no-bus"])
        .output()
        .expect("run build with 1s heartbeat");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "slow chapter within timeout should succeed; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("still waiting for the model,") && stdout.contains("elapsed of 5s allowed"),
        "expected elapsed-time waiting heartbeat line:\n{}",
        stdout
    );
}

#[test]
fn skipped_spine_items_are_excluded_and_in_progress_chapter_is_recovered() {
    let temp = TestDir::new("skipped_and_in_progress");
    let epub_path = temp.path().join("mixed.epub");
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/>
  </rootfiles>
</container>"#;

    let opf_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="id">urn:uuid:22222222-3333-4444-5555-666666666666</dc:identifier>
    <dc:title>Compact Systems Handbook</dc:title>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="copy" href="copyright.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch1" href="ch1.xhtml" media-type="application/xhtml+xml"/>
    <item id="ch2" href="ch2.xhtml" media-type="application/xhtml+xml"/>
  </manifest>
  <spine>
    <itemref idref="copy"/>
    <itemref idref="ch1"/>
    <itemref idref="ch2"/>
  </spine>
</package>"#;

    let copyright_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><title>Copyright</title></head>
  <body>
    <h1>Copyright</h1>
    <p>Copyright 2026 Example Press. All rights reserved. ISBN 978-0-00000-000-0.</p>
  </body>
</html>"#;

    let ch1_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><title>Chapter 1: Memory Pools</title></head>
  <body>
    <h1>Chapter 1: Memory Pools</h1>
    <p>Fixed-block memory pools provide constant-time allocation and eliminate fragmentation across long-running services.</p>
  </body>
</html>"#;

    let ch2_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml">
  <head><title>Chapter 2: Lock-Free Queues</title></head>
  <body>
    <h1>Chapter 2: Lock-Free Queues</h1>
    <p>Single-producer single-consumer queues coordinate with acquire-release atomics and require no kernel mutexes.</p>
  </body>
</html>"#;

    build_epub_from_entries(
        &epub_path,
        &[
            ("META-INF/container.xml", container_xml),
            ("OEBPS/content.opf", opf_xml),
            ("OEBPS/copyright.xhtml", copyright_xhtml),
            ("OEBPS/ch1.xhtml", ch1_xhtml),
            ("OEBPS/ch2.xhtml", ch2_xhtml),
        ],
    )
    .expect("build mixed epub");

    // Pre-populate SQLite with Chapter 1 stuck in_progress (simulating a hard crash).
    let parsed = parse_epub(&epub_path).expect("parse mixed epub");
    assert_eq!(parsed.chapters.len(), 2);
    assert_eq!(parsed.skipped_items.len(), 1);
    let book_slug = slugify(&parsed.title, "book");
    {
        let db = StateDb::open(&state_db).expect("open db");
        let run_id = db
            .upsert_run(&format!("build:{}", book_slug), "build")
            .expect("upsert run");
        let book_id = db
            .upsert_book(
                run_id,
                &book_slug,
                &epub_path.display().to_string(),
                &parsed.title,
                parsed.chapters.len(),
                None,
            )
            .expect("upsert book");
        for ch in &parsed.chapters {
            db.register_chapter(book_id, ch.spine_index, &ch.idref, &ch.href, &ch.title)
                .expect("register chapter");
        }
        db.mark_chapter_in_progress(book_id, parsed.chapters[0].spine_index)
            .expect("mark ch1 in_progress");
    }

    let server = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json("memory-pools", "Pool allocators.", false)),
        MockReply::ChatContent(valid_synthesis_json(
            "lock-free-queues",
            "Atomic ring queues.",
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
        .expect("run build on mixed epub");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "build should recover in_progress and skip copyright; stderr: {}\nstdout:\n{}",
        String::from_utf8_lossy(&output.stderr),
        stdout
    );

    let reqs = server.chat_requests();
    assert_eq!(reqs.len(), 2, "only the 2 real chapters may be sent to model");
    for req in &reqs {
        assert!(
            !req.body.contains("ISBN 978-0-00000-000-0"),
            "skipped copyright spine item must never be sent to model"
        );
    }
    assert!(stdout.contains("1 skipped (not chapters)"));
    assert!(stdout.contains("Recovered 1 interrupted chapter(s) left in_progress"));
}

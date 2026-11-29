mod common;

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use rusqlite::Connection;
use serde_json::{json, Value};
use zip::write::FileOptions;
use zip::{CompressionMethod, ZipWriter};

use common::{
    bin_cmd, build_fixture_epub, valid_evals_json, valid_synthesis_json, write_routes_file,
    MockLocalServer, MockReply, TestDir,
};
use skill_builder::assemble::{BookManifest, SkillManifest, MAX_SKILL_MD_LINES};
use skill_builder::fixture::build_epub_from_entries;
use skill_builder::router::RouterIndex;
use skill_builder::synthesis::SkillEvals;

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create destination folder");
    for entry in fs::read_dir(src).expect("read source dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target);
        } else {
            fs::copy(&path, &target).expect("copy file");
        }
    }
}

fn zip_directory(src_dir: &Path, zip_path: &Path, root_prefix: &str) {
    let file = File::create(zip_path).expect("create zip archive");
    let mut zip = ZipWriter::new(file);
    let options = FileOptions::default().compression_method(CompressionMethod::Deflated);

    fn add_dir(
        zip: &mut ZipWriter<File>,
        base: &Path,
        current: &Path,
        prefix: &str,
        options: FileOptions,
    ) {
        let mut entries: Vec<_> = fs::read_dir(current)
            .expect("read dir for zip")
            .map(|e| e.expect("zip entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                add_dir(zip, base, &path, prefix, options);
            } else if path.is_file() {
                let rel = path.strip_prefix(base).expect("strip prefix");
                let rel_posix = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<String>>()
                    .join("/");
                let entry_name = if prefix.is_empty() {
                    rel_posix
                } else {
                    format!("{}/{}", prefix, rel_posix)
                };
                zip.start_file(entry_name, options)
                    .expect("start zip file entry");
                let bytes = fs::read(&path).expect("read file for zip");
                zip.write_all(&bytes).expect("write zip entry bytes");
            }
        }
    }

    add_dir(&mut zip, src_dir, src_dir, root_prefix, options);
    zip.finish().expect("finish zip archive");
}

fn build_custom_book_epub(
    epub_path: &Path,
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
    <dc:identifier id="id">urn:uuid:44444444-5555-6666-7777-888888888888</dc:identifier>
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
        title, author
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

#[test]
fn full_mock_build_produces_alterlab_skills_that_pass_real_audit_binary() {
    let temp = TestDir::new("phase4_full_build_audit");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    // Chapters 1 and 2 have near-identical tags ("Ring Buffers" and "ring-buffer")
    // so they merge into one focused skill; Chapter 3 forms a second skill.
    let server = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json(
            "Ring Buffers",
            "Pipeline stage isolation using bounded circular queues.",
            false,
        )),
        MockReply::ChatContent(valid_synthesis_json(
            "ring-buffer",
            "Lock-free single-producer single-consumer buffer implementation.",
            true,
        )),
        MockReply::ChatContent(valid_synthesis_json(
            "latency-budgets",
            "Per-stage latency ceilings and deterministic overflow handling.",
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

    let build_out = bin_cmd()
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

    let build_stdout = String::from_utf8_lossy(&build_out.stdout);
    let build_stderr = String::from_utf8_lossy(&build_out.stderr);
    assert!(
        build_out.status.success(),
        "build must succeed cleanly; stderr:\n{}\nstdout:\n{}",
        build_stderr,
        build_stdout
    );
    assert!(build_stdout.is_ascii());
    assert!(build_stdout.contains("Audit passed: 2 skill(s) checked, 0 problem(s) found."));
    assert_eq!(server.chat_requests().len(), 3);
    assert_eq!(server.eval_requests().len(), 2);

    let book_dir = output_dir.join("practical-signal-processing-pipelines");
    let book_json_path = book_dir.join("book.json");
    assert!(book_json_path.is_file(), "book.json must be written");

    let book_manifest: BookManifest = serde_json::from_str(
        &fs::read_to_string(&book_json_path).expect("read book.json"),
    )
    .expect("parse book.json");
    assert_eq!(book_manifest.title, "Practical Signal Processing Pipelines");
    assert_eq!(book_manifest.authors, vec!["Alex Rivera"]);
    assert_eq!(
        book_manifest.source_filename, "sample.epub",
        "book.json must store only the source filename, never a full path"
    );
    assert_eq!(book_manifest.skills.len(), 2);
    assert_eq!(book_manifest.chapter_to_skill.len(), 3);
    assert_eq!(
        book_manifest.chapter_to_skill[0].skill_slug,
        book_manifest.chapter_to_skill[1].skill_slug,
        "near-identical tags should merge into one skill"
    );
    assert_ne!(
        book_manifest.chapter_to_skill[0].skill_slug,
        book_manifest.chapter_to_skill[2].skill_slug
    );

    let merged_skill_dir = book_dir.join(&book_manifest.chapter_to_skill[0].skill_slug);
    assert!(merged_skill_dir.join("SKILL.md").is_file());
    assert!(merged_skill_dir.join("assets").join("pipeline_diagram.png").is_file());
    assert!(merged_skill_dir.join("evals").join("evals.json").is_file());
    assert!(merged_skill_dir.join("manifest.json").is_file());

    let evals: SkillEvals = serde_json::from_str(
        &fs::read_to_string(merged_skill_dir.join("evals").join("evals.json"))
            .expect("read evals.json"),
    )
    .expect("parse evals.json");
    assert!(evals.positive.len() >= 3);
    assert!(evals.near_miss.len() >= 3);

    // Run the real `skill_builder audit` binary on output_dir, book_dir, and one skill folder.
    for target in [&output_dir, &book_dir, &merged_skill_dir] {
        let audit_out = bin_cmd()
            .args(["audit"])
            .arg(target)
            .output()
            .expect("run skill_builder audit");
        let audit_stdout = String::from_utf8_lossy(&audit_out.stdout);
        let audit_stderr = String::from_utf8_lossy(&audit_out.stderr);
        assert!(
            audit_out.status.success(),
            "audit on {} must exit 0; stderr:\n{}\nstdout:\n{}",
            target.display(),
            audit_stderr,
            audit_stdout
        );
        assert!(audit_stdout.is_ascii());
        assert!(audit_stdout.contains("Audit passed:"));
        assert!(audit_stdout.contains("0 problem(s) found."));
    }
}

#[test]
fn router_indexes_skills_from_both_folder_and_zip_archive_in_place() {
    let temp = TestDir::new("phase4_router_folder_and_zip");
    let epub_a = temp.path().join("storage_book.epub");
    let epub_b = temp.path().join("shader_book.epub");
    let routes_path = temp.path().join("routes.json");
    let state_db_a = temp.path().join("state_a.db");
    let state_db_b = temp.path().join("state_b.db");
    let output_dir = temp.path().join("output");

    build_custom_book_epub(
        &epub_a,
        "Distributed Storage Internals",
        "Morgan Patel",
        "Chapter 1: Write-Ahead Logging",
        "<p>Write-ahead logs guarantee crash durability by flushing append-only log frames before modifying B-tree pages.</p>",
    );
    build_custom_book_epub(
        &epub_b,
        "Shader Pipeline Craft",
        "Casey Lin",
        "Chapter 1: Post-Process Tone Mapping",
        "<p>Tone mapping compresses high-dynamic-range scene radiance into display-ready color gamuts using filmic curves.</p>",
    );

    let server = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json(
            "write-ahead-logging",
            "Durability guarantees via sequential append-only log commits.",
            false,
        )),
        MockReply::ChatContent(valid_synthesis_json(
            "post-process-passes",
            "High-dynamic-range tone mapping and screen-space compositing.",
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

    for (epub, db) in [(&epub_a, &state_db_a), (&epub_b, &state_db_b)] {
        let out = bin_cmd()
            .args(["build"])
            .arg(epub)
            .args(["--routes"])
            .arg(&routes_path)
            .args(["--state-db"])
            .arg(db)
            .args(["--output-dir"])
            .arg(&output_dir)
            .args(["--no-bus"])
            .output()
            .expect("build synthetic book");
        assert!(
            out.status.success(),
            "build failed for {}: {}",
            epub.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Zip ONE of the two book output folders and remove its extracted folder on disk.
    let book_b_dir = output_dir.join("shader-pipeline-craft");
    assert!(book_b_dir.is_dir());
    let book_b_zip = output_dir.join("shader-pipeline-craft.zip");
    zip_directory(&book_b_dir, &book_b_zip, "shader-pipeline-craft");
    fs::remove_dir_all(&book_b_dir).expect("remove uncompressed book B folder");
    assert!(!book_b_dir.exists());

    // Add one intentionally unreadable zip to verify graceful reporting.
    fs::write(output_dir.join("corrupted.zip"), b"not a real zip archive")
        .expect("write corrupted zip");

    let router_out = bin_cmd()
        .args(["router"])
        .arg(&output_dir)
        .output()
        .expect("run skill_builder router");
    let router_stdout = String::from_utf8_lossy(&router_out.stdout);
    let router_stderr = String::from_utf8_lossy(&router_out.stderr);
    assert!(
        router_out.status.success(),
        "router must succeed; stderr:\n{}\nstdout:\n{}",
        router_stderr,
        router_stdout
    );
    assert!(router_stdout.is_ascii());
    assert!(router_stdout.contains("Books found: 2"));
    assert!(router_stdout.contains("Skills indexed: 2"));
    assert!(router_stdout.contains("corrupted.zip"));

    // Verify zip was read in place and NOT extracted back to disk.
    assert!(
        !book_b_dir.exists(),
        "router must read .zip archives in place without extracting them to disk"
    );

    let router_md_path = output_dir.join("SKILL_ROUTER.md");
    let router_json_path = output_dir.join("router.json");
    assert!(router_md_path.is_file());
    assert!(router_json_path.is_file());

    let router_md = fs::read_to_string(&router_md_path).expect("read SKILL_ROUTER.md");
    assert!(router_md.contains("write-ahead-logging"));
    assert!(router_md.contains("post-process-passes"));
    assert!(router_md.contains("Distributed Storage Internals"));
    assert!(router_md.contains("Shader Pipeline Craft"));

    let index: RouterIndex =
        serde_json::from_str(&fs::read_to_string(&router_json_path).expect("read router.json"))
            .expect("parse router.json");
    assert_eq!(index.books_found, 2);
    assert_eq!(index.skills_indexed, 2);
    assert!(!index.generated_at.is_empty());
    assert!(!index.tool_version.is_empty());

    let folder_skill = index
        .skills
        .iter()
        .find(|s| s.name == "write-ahead-logging")
        .expect("folder skill must be indexed");
    assert_eq!(folder_skill.source_type, "directory");
    assert_eq!(folder_skill.book, "Distributed Storage Internals");

    let zip_skill = index
        .skills
        .iter()
        .find(|s| s.name == "post-process-passes")
        .expect("zip skill must be indexed");
    assert_eq!(zip_skill.source_type, "zip");
    assert_eq!(zip_skill.book, "Shader Pipeline Craft");
    assert!(zip_skill.relative_path.contains("shader-pipeline-craft.zip!/"));
}

#[test]
fn negative_auditor_catches_501_line_skill_broken_image_and_leaked_path() {
    let temp = TestDir::new("phase4_negative_audit");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    let server = MockLocalServer::start(vec![
        MockReply::ChatContent(valid_synthesis_json("pipeline-architecture", "Ch1.", false)),
        MockReply::ChatContent(valid_synthesis_json("ring-buffers", "Ch2.", true)),
        MockReply::ChatContent(valid_synthesis_json("latency-budgets", "Ch3.", false)),
    ]);
    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let build_out = bin_cmd()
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
        .expect("run build");
    assert!(build_out.status.success());

    let good_skill = output_dir
        .join("practical-signal-processing-pipelines")
        .join("pipeline-architecture");
    let broken_skill = temp.path().join("broken_skill");
    copy_dir_recursive(&good_skill, &broken_skill);

    // Inject violations into SKILL.md:
    // 1. Broken image link
    // 2. Leaked Windows machine path (built by concatenation so repo stays clean)
    // 3. Pad to exactly 501 lines (> 500)
    let skill_md_path = broken_skill.join("SKILL.md");
    let mut content = fs::read_to_string(&skill_md_path).expect("read SKILL.md");
    content.push_str("\n![Broken Diagram](assets/missing_diagram.png)\n");
    let leaked_path = concat!("C:", "\\", "Users", "\\", "example_user", "\\", "notes.txt");
    content.push_str(&format!("Machine reference: {}\n", leaked_path));
    while content.lines().count() < 501 {
        content.push_str("Additional filler guidance line.\n");
    }
    assert_eq!(content.lines().count(), 501);
    fs::write(&skill_md_path, &content).expect("write violated SKILL.md");

    // 4. Inject a nested subfolder inside references/ (violates depth <= 1).
    let nested_ref = broken_skill.join("references").join("nested").join("deep.md");
    fs::create_dir_all(nested_ref.parent().expect("nested parent"))
        .expect("create nested references dir");
    fs::write(&nested_ref, "# Too deep\n").expect("write nested ref");

    let audit_out = bin_cmd()
        .args(["audit"])
        .arg(&broken_skill)
        .output()
        .expect("run audit on broken skill");
    let audit_stdout = String::from_utf8_lossy(&audit_out.stdout);
    assert!(
        !audit_out.status.success(),
        "audit must exit non-zero when violations exist; stdout:\n{}",
        audit_stdout
    );
    assert!(audit_stdout.is_ascii());
    assert!(
        audit_stdout.contains("501 lines") && audit_stdout.contains("Fix:"),
        "expected 501-line violation with plain-English fix:\n{}",
        audit_stdout
    );
    assert!(
        audit_stdout.contains("assets/missing_diagram.png") && audit_stdout.contains("Fix:"),
        "expected broken image link violation with plain-English fix:\n{}",
        audit_stdout
    );
    assert!(
        audit_stdout.contains("Hardcoded machine path") && audit_stdout.contains("Fix:"),
        "expected machine path leak violation with plain-English fix:\n{}",
        audit_stdout
    );
    assert!(
        audit_stdout.contains("references/") && audit_stdout.contains("depth of 1"),
        "expected nested references/ depth violation:\n{}",
        audit_stdout
    );
}

#[test]
fn reference_db_manifest_headers_and_flat_references_for_large_table_and_overflow() {
    let temp = TestDir::new("phase4_assets_refdb_overflow");
    let epub_path = temp.path().join("telemetry_book.epub");
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    // Build an HTML table with 16 rows (>= 15 default threshold), plus Python and C++ code blocks.
    let mut table_rows_html = String::new();
    for i in 1..=16 {
        table_rows_html.push_str(&format!(
            "<tr><td>metric.stage_{}</td><td>{}</td><td>ms</td></tr>\n",
            i,
            i * 2
        ));
    }
    let ch1_html = format!(
        r#"<p>Telemetry pipelines monitor per-stage latency budgets and tuning variables.</p>
<table>
  <caption>Pipeline Stage Metrics Reference</caption>
  <thead><tr><th>Metric</th><th>Budget</th><th>Unit</th></tr></thead>
  <tbody>{}</tbody>
</table>
<pre><code class="language-python">import sqlite3
import numpy as np

def summarize(values):
    return float(np.mean(values))

if __name__ == "__main__":
    print(summarize([1.0, 2.0, 3.0]))</code></pre>
<pre><code class="language-cpp">#include &lt;vulkan/vulkan.h&gt;
// compile with -std=c++20
struct TelemetryFrame {{
    unsigned int frame_id;
    double elapsed_ms;
}};</code></pre>"#,
        table_rows_html
    );

    build_custom_book_epub(
        &epub_path,
        "Telemetry Systems Engineering",
        "Devon Brooks",
        "Chapter 1: Stage Metrics and Instrumentation",
        &ch1_html,
    );

    // Build a large synthesis payload (many frameworks, rules, glossary items) to exercise overflow -> references/*.md
    let frameworks: Vec<Value> = (1..=18)
        .map(|i| {
            json!({
                "name": format!("Telemetry Framework {}", i),
                "description": format!("Structured instrumentation pattern {} for deterministic overhead budgets.", i)
            })
        })
        .collect();
    let rules: Vec<String> = (1..=20)
        .map(|i| format!("Rule {}: keep sampling overhead below {} microseconds per frame.", i, i * 5))
        .collect();
    let glossary: Vec<Value> = (1..=16)
        .map(|i| {
            json!({
                "term": format!("MetricTerm{}", i),
                "definition": format!("Operational telemetry definition number {}.", i)
            })
        })
        .collect();

    let rich_synthesis = json!({
        "domain_tag": "telemetry-instrumentation",
        "summary": "Instruments stage budgets with queryable metric tables and low-overhead probes.",
        "frameworks": frameworks,
        "decision_rules": rules,
        "anti_patterns": ["Allocating dynamic strings on every telemetry sample."],
        "use_when": ["Instrumenting latency-sensitive pipelines with structured metrics."],
        "not_for": ["Ad-hoc manual logging in one-off scripts."],
        "scripts": [
            {
                "code_block_index": 0,
                "language": "python",
                "suggested_filename": "summarize_metrics.py",
                "purpose": "Compute mean telemetry frame timing using numpy"
            },
            {
                "code_block_index": 1,
                "language": "cpp",
                "suggested_filename": "telemetry_frame.hpp",
                "purpose": "Fixed-layout C++ telemetry frame struct header"
            }
        ],
        "glossary": glossary,
        "requirements": {
            "sdks": ["Telemetry SDK 2.1"],
            "engine_versions": ["Runtime 4.2"],
            "databases": ["DuckDB"]
        }
    })
    .to_string();

    let server = MockLocalServer::start(vec![MockReply::ChatContent(rich_synthesis)]);
    write_routes_file(
        &routes_path,
        json!({
            "url": server.chat_url(),
            "type": "openai",
            "timeout_ms": 10000
        }),
    );

    let build_out = bin_cmd()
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
        .expect("run build");
    let build_stdout = String::from_utf8_lossy(&build_out.stdout);
    let build_stderr = String::from_utf8_lossy(&build_out.stderr);
    assert!(
        build_out.status.success(),
        "build must succeed; stderr:\n{}\nstdout:\n{}",
        build_stderr,
        build_stdout
    );

    let skill_dir = output_dir
        .join("telemetry-systems-engineering")
        .join("telemetry-instrumentation");

    // 1. Verify data/reference.db exists and is queryable with _sources + 16 data rows.
    let ref_db_path = skill_dir.join("data").join("reference.db");
    assert!(ref_db_path.is_file(), "data/reference.db must be created");
    let conn = Connection::open(&ref_db_path).expect("open reference.db");
    let (table_name, chapter_title, caption, row_count): (String, String, String, i64) = conn
        .query_row(
            "SELECT table_name, chapter_title, caption, row_count FROM _sources LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .expect("query _sources table");
    assert_eq!(chapter_title, "Chapter 1: Stage Metrics and Instrumentation");
    assert_eq!(caption, "Pipeline Stage Metrics Reference");
    assert_eq!(row_count, 16);

    let actual_rows: i64 = conn
        .query_row(&format!("SELECT COUNT(*) FROM \"{}\"", table_name), [], |r| {
            r.get(0)
        })
        .expect("count rows in extracted reference table");
    assert_eq!(actual_rows, 16);

    // 2. Verify SKILL.md < 500 lines and mentions data/reference.db + example query.
    let skill_md = fs::read_to_string(skill_dir.join("SKILL.md")).expect("read SKILL.md");
    assert!(skill_md.lines().count() < MAX_SKILL_MD_LINES);
    assert!(skill_md.contains("data/reference.db"));
    assert!(skill_md.contains("SELECT "));

    // 3. Verify references/ exists, contains overflow *.md files, and NEVER nests subfolders.
    let refs_dir = skill_dir.join("references");
    assert!(refs_dir.is_dir(), "overflow content should create references/");
    let mut ref_md_count = 0usize;
    for entry in fs::read_dir(&refs_dir).expect("read references/") {
        let entry = entry.expect("ref entry");
        let path = entry.path();
        assert!(path.is_file(), "references/ must never contain nested folders: {}", path.display());
        assert_eq!(
            path.extension().and_then(|e| e.to_str()),
            Some("md"),
            "references/ must contain only .md files"
        );
        ref_md_count += 1;
    }
    assert!(ref_md_count >= 3, "expected frameworks, rules, and glossary overflow files");

    // 4. Verify scripts/ and templates/ carry language-native source-chapter headers.
    let py_script = fs::read_to_string(skill_dir.join("scripts").join("summarize_metrics.py"))
        .expect("read extracted python script");
    assert!(py_script.starts_with(
        "# Source chapter: Chapter 1: Stage Metrics and Instrumentation\n# Purpose: Compute mean telemetry frame timing using numpy\n"
    ));

    let cpp_template = fs::read_to_string(skill_dir.join("templates").join("telemetry_frame.hpp"))
        .expect("read extracted cpp template");
    assert!(cpp_template.starts_with(
        "// Source chapter: Chapter 1: Stage Metrics and Instrumentation\n// Purpose: Fixed-layout C++ telemetry frame struct header\n"
    ));

    // 5. Verify manifest.json lists merged synthesized + code-detected requirements and files.
    let manifest: SkillManifest = serde_json::from_str(
        &fs::read_to_string(skill_dir.join("manifest.json")).expect("read manifest.json"),
    )
    .expect("parse manifest.json");
    assert!(manifest.requirements.sdks.contains(&"Telemetry SDK 2.1".to_string()));
    assert!(manifest.requirements.sdks.contains(&"Vulkan SDK".to_string()));
    assert!(manifest.requirements.sdks.contains(&"python:numpy".to_string()));
    assert!(manifest.requirements.engine_versions.contains(&"Runtime 4.2".to_string()));
    assert!(manifest.requirements.engine_versions.contains(&"c++20".to_string()));
    assert!(manifest.requirements.databases.contains(&"DuckDB".to_string()));
    assert!(manifest.requirements.databases.contains(&"SQLite".to_string()));
    assert!(manifest.files.scripts.contains(&"scripts/summarize_metrics.py".to_string()));
    assert!(manifest.files.templates.contains(&"templates/telemetry_frame.hpp".to_string()));
    assert!(manifest.files.data.contains(&"data/reference.db".to_string()));
    assert!(!manifest.files.references.is_empty());

    // 6. Real audit binary passes with 0 errors.
    let audit_out = bin_cmd()
        .args(["audit"])
        .arg(&skill_dir)
        .output()
        .expect("run audit");
    assert!(
        audit_out.status.success(),
        "audit must pass; stdout:\n{}",
        String::from_utf8_lossy(&audit_out.stdout)
    );
}

#[test]
fn evals_retry_and_sqlite_checkpoint_resume_without_repeating_done_evals() {
    let temp = TestDir::new("phase4_evals_checkpoint_resume");
    let epub_path = build_fixture_epub(temp.path());
    let routes_path = temp.path().join("routes.json");
    let state_db = temp.path().join("state.db");
    let output_dir = temp.path().join("output");

    // Run 1: all 3 chapters succeed (3 distinct skills).
    // Skill 1 evals: attempt 1 invalid (too few prompts), attempt 2 valid.
    // Skill 2 evals: fails both attempts (max_retries = 2) -> exits non-zero.
    // Skill 3 evals: valid.
    let bad_eval = json!({
        "skill": "pipeline-architecture",
        "positive": [{"prompt": "Only one", "why": "Too short"}],
        "near_miss": [{"prompt": "Only one", "why": "Too short"}]
    })
    .to_string();

    let server1 = MockLocalServer::start_with_evals(
        vec![
            MockReply::ChatContent(valid_synthesis_json("pipeline-architecture", "Ch1.", false)),
            MockReply::ChatContent(valid_synthesis_json("ring-buffers", "Ch2.", true)),
            MockReply::ChatContent(valid_synthesis_json("latency-budgets", "Ch3.", false)),
        ],
        vec![
            MockReply::ChatContent(bad_eval),
            MockReply::ChatContent(valid_evals_json("pipeline-architecture")),
            MockReply::ChatContent("{truncated eval json".to_string()),
            MockReply::ChatContent("{still broken eval json".to_string()),
            MockReply::ChatContent(valid_evals_json("latency-budgets")),
        ],
        false,
    );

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
        .args(["--max-retries", "2", "--no-bus"])
        .output()
        .expect("run 1");
    assert!(
        !out1.status.success(),
        "run 1 should exit non-zero because skill 2 evals failed"
    );
    assert_eq!(server1.chat_requests().len(), 3);
    assert_eq!(server1.eval_requests().len(), 5);

    // Run 2: resume with SAME state DB.
    // Chapters 1-3 are already done (0 chapter calls);
    // Skill 1 and Skill 3 evals are already done (only Skill 2 eval should be requested!).
    let server2 = MockLocalServer::start_with_evals(
        vec![],
        vec![MockReply::ChatContent(valid_evals_json("ring-buffers"))],
        false,
    );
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
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        out2.status.success(),
        "run 2 resume must succeed; stderr:\n{}\nstdout:\n{}",
        stderr2,
        stdout2
    );
    assert_eq!(
        server2.chat_requests().len(),
        0,
        "resumed run must not repeat completed chapters"
    );
    assert_eq!(
        server2.eval_requests().len(),
        1,
        "resumed run must request evals ONLY for unfinished skill 'ring-buffers'"
    );
    assert!(server2.eval_requests()[0].body.contains("Skill slug: ring-buffers"));
    assert!(stdout2.contains("Audit passed: 3 skill(s) checked, 0 problem(s) found."));
}

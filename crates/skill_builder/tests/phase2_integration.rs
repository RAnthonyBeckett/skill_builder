//! Phase 2 integration tests for EPUB parsing, diagnostics, SQLite checkpoints, and inspect.
//!
//! All tests build their own synthetic EPUBs inside temporary directories so they never
//! depend on pre-generated fixture binaries existing on disk.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use zip::write::FileOptions;
use zip::{CompressionMethod, ZipWriter};

use skill_builder::diagnostics::ErrorKind;
use skill_builder::epub::{detect_code_language, parse_epub, SpineItemKind};
use skill_builder::fixture::{
    build_epub_from_dir, build_epub_from_entries, locate_sample_epub_src, SAMPLE_PNG_ARCHIVE_PATH,
};
use skill_builder::inspect::{
    format_inspection_report, inspect_path, DEFAULT_TPS, ESTIMATED_OUTPUT_TOKENS_PER_CALL,
};
use skill_builder::state::{ChapterStatus, StateDb};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TestTempDir {
    path: PathBuf,
}

impl TestTempDir {
    fn new(label: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "skill_builder_test_{}_{}_{}",
            label,
            std::process::id(),
            id
        ));
        fs::create_dir_all(&dir).expect("create test temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn build_temp_sample_epub(dir: &Path, filename: &str) -> PathBuf {
    let src_dir = locate_sample_epub_src().expect("locate sample_epub_src");
    let out = dir.join(filename);
    build_epub_from_dir(&src_dir, &out).expect("build synthetic sample EPUB");
    out
}

fn write_zip_entries(path: &Path, entries: &[(&str, &[u8])]) {
    let file = File::create(path).expect("create test zip");
    let mut zip = ZipWriter::new(file);
    let deflated = FileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, data) in entries {
        zip.start_file(*name, deflated).expect("start zip entry");
        zip.write_all(data).expect("write zip entry");
    }
    zip.finish().expect("finish test zip");
}

#[test]
fn parser_extracts_chapters_headings_code_tables_image_and_figure_ref() {
    let tmp = TestTempDir::new("parse_valid");
    let epub_path = build_temp_sample_epub(tmp.path(), "sample.epub");

    let book = parse_epub(&epub_path).expect("parse synthetic EPUB");
    assert_eq!(book.title, "Practical Signal Processing Pipelines");
    assert_eq!(book.chapters.len(), 3);

    // Verify exact spine order
    let hrefs: Vec<&str> = book.chapters.iter().map(|c| c.href.as_str()).collect();
    assert_eq!(
        hrefs,
        vec!["OEBPS/ch01.xhtml", "OEBPS/ch02.xhtml", "OEBPS/ch03.xhtml"]
    );
    assert_eq!(book.chapters[0].spine_index, 0);
    assert_eq!(book.chapters[1].spine_index, 1);
    assert_eq!(book.chapters[2].spine_index, 2);

    // Headings
    assert!(book.chapters[0].headings.len() >= 3);
    assert_eq!(book.chapters[0].headings[0].level, 1);
    assert_eq!(
        book.chapters[0].headings[0].text,
        "Chapter 1: Pipeline Architecture"
    );
    assert_eq!(book.chapters[0].headings[1].level, 2);
    assert_eq!(
        book.chapters[0].headings[1].text,
        "Stage Isolation and Buffering"
    );

    // Embedded PNG image + chapter reference
    assert_eq!(book.embedded_images.len(), 1);
    assert_eq!(book.embedded_images[0].archive_path, SAMPLE_PNG_ARCHIVE_PATH);
    assert_eq!(book.embedded_images[0].media_type, "image/png");
    assert!(book.embedded_images[0].byte_size > 100);
    assert!(book.chapters[0]
        .image_refs
        .contains(&SAMPLE_PNG_ARCHIVE_PATH.to_string()));

    // Figure references
    assert!(book.chapters[0]
        .figure_refs
        .contains(&"Figure 1.1".to_string()));
    assert!(book.chapters[2]
        .figure_refs
        .contains(&"Fig. 1.1".to_string()));

    // Code blocks in both C++ and Python
    assert_eq!(book.chapters[1].code_blocks.len(), 2);
    assert_eq!(book.chapters[1].code_blocks[0].language, "cpp");
    assert!(book.chapters[1].code_blocks[0].code.contains("RingBuffer"));
    assert_eq!(book.chapters[1].code_blocks[1].language, "python");
    assert!(book.chapters[1].code_blocks[1]
        .code
        .contains("check_frame_rms"));

    // Reference table in chapter 3
    assert_eq!(book.chapters[2].tables.len(), 1);
    let table = &book.chapters[2].tables[0];
    assert_eq!(
        table.caption.as_deref(),
        Some("Stage Latency Reference Table")
    );
    assert_eq!(
        table.headers,
        vec!["Stage", "Target Budget (ms)", "Overflow Policy"]
    );
    assert_eq!(table.rows.len(), 3);
    assert_eq!(table.rows[0][0], "Capture");
    assert_eq!(table.rows[1][0], "Filter");
    assert_eq!(table.rows[2][0], "Output");
}

#[test]
fn malformed_and_drm_epubs_return_plain_english_diagnostics() {
    let tmp = TestTempDir::new("malformed");

    // 1. Not a ZIP file at all
    let garbage = tmp.path().join("broken.epub");
    fs::write(&garbage, b"this is not a zip archive").expect("write broken file");
    let diag = parse_epub(&garbage).expect_err("garbage file must fail");
    assert_eq!(diag.kind, ErrorKind::Zip);
    let rendered = diag.to_string();
    assert!(rendered.contains("What happened:"));
    assert!(rendered.contains("Why it matters:"));
    assert!(rendered.contains("What to do next:"));
    assert!(rendered.is_ascii());

    // 2. Valid ZIP missing META-INF/container.xml
    let missing_container = tmp.path().join("no_container.epub");
    write_zip_entries(
        &missing_container,
        &[("mimetype", b"application/epub+zip".as_slice())],
    );
    let diag = parse_epub(&missing_container).expect_err("missing container must fail");
    assert_eq!(diag.kind, ErrorKind::Epub);

    // 3. Malformed XML in container.xml
    let bad_xml = tmp.path().join("bad_xml.epub");
    write_zip_entries(
        &bad_xml,
        &[(
            "META-INF/container.xml",
            b"<container><rootfiles></wrong>".as_slice(),
        )],
    );
    let diag = parse_epub(&bad_xml).expect_err("bad XML must fail");
    assert_eq!(diag.kind, ErrorKind::Xml);

    // 4. DRM marker file (META-INF/rights.xml)
    let drm_rights = tmp.path().join("drm_rights.epub");
    write_zip_entries(
        &drm_rights,
        &[
            ("mimetype", b"application/epub+zip".as_slice()),
            ("META-INF/rights.xml", b"<rights />".as_slice()),
        ],
    );
    let diag = parse_epub(&drm_rights).expect_err("DRM rights.xml must fail");
    assert_eq!(diag.kind, ErrorKind::Drm);

    // 5. DRM encryption.xml encrypting an XHTML chapter
    let drm_enc = tmp.path().join("drm_enc.epub");
    let enc_xml: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
    <encryption xmlns="urn:oasis:names:tc:opendocument:xmlns:container"
                xmlns:enc="http://www.w3.org/2001/04/xmlenc#">
      <enc:EncryptedData>
        <enc:EncryptionMethod Algorithm="http://www.w3.org/2001/04/xmlenc#aes128-cbc" />
        <enc:CipherData>
          <enc:CipherReference URI="OEBPS/ch01.xhtml" />
        </enc:CipherData>
      </enc:EncryptedData>
    </encryption>"#;
    write_zip_entries(
        &drm_enc,
        &[
            ("mimetype", b"application/epub+zip".as_slice()),
            ("META-INF/encryption.xml", enc_xml),
        ],
    );
    let diag = parse_epub(&drm_enc).expect_err("DRM encryption.xml must fail");
    assert_eq!(diag.kind, ErrorKind::Drm);
}

#[test]
fn checkpoint_db_creates_tables_and_preserves_done_chapters_after_reopen() {
    let tmp = TestTempDir::new("state_db");
    let db_path = tmp.path().join("state.db");

    let payload = r#"{"skill":"pipeline-architecture","headings":3}"#;
    let book_id: i64;

    {
        let db = StateDb::open(&db_path).expect("open new state DB");
        let tables = db.table_names().expect("list tables");
        assert_eq!(tables, vec!["assets", "books", "chapters", "runs"]);

        let run_id = db.upsert_run("run-001", "build").expect("upsert run");
        book_id = db
            .upsert_book(
                run_id,
                "sample-book",
                "sample.epub",
                "Practical Signal Processing Pipelines",
                3,
                None,
            )
            .expect("upsert book");

        db.register_chapter(book_id, 0, "ch01", "OEBPS/ch01.xhtml", "Chapter 1")
            .expect("register ch01");
        db.register_chapter(book_id, 1, "ch02", "OEBPS/ch02.xhtml", "Chapter 2")
            .expect("register ch02");
        db.register_chapter(book_id, 2, "ch03", "OEBPS/ch03.xhtml", "Chapter 3")
            .expect("register ch03");
        db.register_asset(book_id, SAMPLE_PNG_ARCHIVE_PATH, "image/png", 256)
            .expect("register asset");

        db.mark_chapter_in_progress(book_id, 0)
            .expect("mark ch01 in_progress");

        // Invalid JSON payload must be rejected cleanly
        let bad_json = db.mark_chapter_done(book_id, 0, "{not valid json");
        assert!(bad_json.is_err());

        db.mark_chapter_done(book_id, 0, payload)
            .expect("mark ch01 done");
        db.mark_chapter_failed(book_id, 1, "local server busy")
            .expect("mark ch02 failed");
    }

    // Reopen existing DB and simulate resuming the same run
    let reopened = StateDb::open(&db_path).expect("reopen existing state DB");
    let run_id = reopened
        .upsert_run("run-001", "build")
        .expect("resume run");
    let resumed_book_id = reopened
        .upsert_book(
            run_id,
            "sample-book",
            "sample.epub",
            "Practical Signal Processing Pipelines",
            3,
            None,
        )
        .expect("resume book");
    assert_eq!(resumed_book_id, book_id);

    // Re-registering chapters must NOT reset completed or failed work
    reopened
        .register_chapter(book_id, 0, "ch01", "OEBPS/ch01.xhtml", "Chapter 1")
        .expect("re-register ch01");
    reopened
        .register_chapter(book_id, 1, "ch02", "OEBPS/ch02.xhtml", "Chapter 2")
        .expect("re-register ch02");
    reopened
        .register_chapter(book_id, 2, "ch03", "OEBPS/ch03.xhtml", "Chapter 3")
        .expect("re-register ch03");

    let ch0 = reopened
        .get_chapter(book_id, 0)
        .expect("get ch0")
        .expect("ch0 exists");
    assert_eq!(ch0.status, ChapterStatus::Done);
    assert_eq!(ch0.validated_json.as_deref(), Some(payload));

    let ch1 = reopened
        .get_chapter(book_id, 1)
        .expect("get ch1")
        .expect("ch1 exists");
    assert_eq!(ch1.status, ChapterStatus::Failed);
    assert_eq!(ch1.retry_count, 1);

    let unfinished = reopened
        .list_unfinished_chapters(book_id)
        .expect("list unfinished chapters");
    assert_eq!(unfinished.len(), 2);
    assert_eq!(unfinished[0].spine_index, 1);
    assert_eq!(unfinished[1].spine_index, 2);

    let assets = reopened.list_assets(book_id).expect("list assets");
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].archive_path, SAMPLE_PNG_ARCHIVE_PATH);
}

#[test]
fn inspect_handles_single_epub_companion_pdf_and_folder_dry_run() {
    let tmp = TestTempDir::new("inspect");
    let book_a = build_temp_sample_epub(tmp.path(), "book_a.epub");
    let _book_b = build_temp_sample_epub(tmp.path(), "book_b.epub");

    // Add companion PDF for book_a only
    let companion_pdf = tmp.path().join("book_a.pdf");
    fs::write(&companion_pdf, b"%PDF-1.4\n% synthetic placeholder\n").expect("write companion pdf");

    let single = inspect_path(&book_a, DEFAULT_TPS).expect("inspect single EPUB");
    assert_eq!(single.len(), 1);
    assert!(single[0].companion_pdf_detected);
    assert_eq!(single[0].chapter_count, 3);
    assert_eq!(single[0].embedded_image_count, 1);
    assert_eq!(single[0].table_count, 1);
    assert_eq!(single[0].code_blocks_by_language.get("cpp"), Some(&1));
    assert_eq!(single[0].code_blocks_by_language.get("python"), Some(&1));
    assert!(single[0].figure_refs.contains(&"Figure 1.1".to_string()));
    assert_eq!(single[0].estimated_model_calls, 6);

    let report = format_inspection_report(&single);
    assert!(report.is_ascii());
    assert!(report.contains("dry run"));
    assert!(report.contains("Companion PDF detected: yes"));
    assert!(report.contains("Estimated model calls: 6"));
    assert!(report.contains("1200 output tokens per call at 22.0 tokens/sec"));

    // Inspect whole folder
    let folder_plans = inspect_path(tmp.path(), DEFAULT_TPS).expect("inspect folder");
    assert_eq!(folder_plans.len(), 2);
    assert!(folder_plans[0].companion_pdf_detected);
    assert!(!folder_plans[1].companion_pdf_detected);

    // Dry run must never create a state DB in the inspected folder
    assert!(!tmp.path().join("skill_builder_state.db").exists());

    // Invalid TPS produces plain-English diagnostic
    let bad_tps = inspect_path(&book_a, 0.0).expect_err("zero tps must fail");
    assert_eq!(bad_tps.kind, ErrorKind::Input);
}

#[test]
fn front_back_matter_classification_chapter_titles_and_chapter_only_estimates() {
    let tmp = TestTempDir::new("phase2_quality_epub");
    let epub_path = tmp.path().join("synthetic_technical_book.epub");

    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml" />
  </rootfiles>
</container>"#;

    let content_opf = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/opf" version="3.0" unique-identifier="book-id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="book-id">urn:uuid:aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee</dc:identifier>
    <dc:title>Systems Architecture Reference</dc:title>
    <dc:creator>Jordan Taylor</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav" />
    <item id="cover" href="cover.xhtml" media-type="application/xhtml+xml" />
    <item id="toc" href="toc.xhtml" media-type="application/xhtml+xml" />
    <item id="part1" href="part1.xhtml" media-type="application/xhtml+xml" />
    <item id="ch01" href="ch01.xhtml" media-type="application/xhtml+xml" />
    <item id="ch02" href="ch02.xhtml" media-type="application/xhtml+xml" />
    <item id="index" href="index.xhtml" media-type="application/xhtml+xml" />
    <item id="promo" href="promo.xhtml" media-type="application/xhtml+xml" />
  </manifest>
  <spine>
    <itemref idref="cover" linear="no" />
    <itemref idref="toc" />
    <itemref idref="part1" />
    <itemref idref="ch01" />
    <itemref idref="ch02" />
    <itemref idref="index" />
    <itemref idref="promo" />
  </spine>
</package>"#;

    let nav_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops" lang="en">
<head><title>Navigation</title></head>
<body>
  <nav epub:type="toc" id="toc">
    <h1>Contents</h1>
    <ol>
      <li><a href="toc.xhtml">Table of Contents</a></li>
      <li><a href="part1.xhtml">Part 1: Basics</a></li>
      <li><a href="ch01.xhtml">1</a></li>
      <li><a href="ch02.xhtml">Memory Layout and Data Pipelines</a></li>
      <li><a href="index.xhtml">Index</a></li>
      <li><a href="promo.xhtml">Why subscribe?</a></li>
    </ol>
  </nav>
  <nav epub:type="landmarks">
    <ol>
      <li><a epub:type="cover" href="cover.xhtml">Cover</a></li>
      <li><a epub:type="toc" href="toc.xhtml">Table of Contents</a></li>
    </ol>
  </nav>
</body>
</html>"#;

    let cover_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Cover</title></head>
<body><div><p>Systems Architecture Reference</p></div></body>
</html>"#;

    let toc_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Table of Contents</title></head>
<body>
  <h1>Table of Contents</h1>
  <ul>
    <li>Part 1: Basics</li>
    <li>1. Understanding the Engine and its Layers</li>
    <li>2. Memory Layout and Data Pipelines</li>
  </ul>
</body>
</html>"#;

    let part1_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Part 1</title></head>
<body>
  <h1>Part 1: Basics</h1>
  <p>This part introduces the foundational layers and memory patterns used throughout the book.</p>
</body>
</html>"#;

    let ch01_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Chapter 1</title></head>
<body>
  <h1 class="chapter-number">1</h1>
  <h1>Understanding the Engine and its Layers</h1>
  <p>A layered runtime separates platform abstractions from scene scheduling so subsystems evolve independently without tight coupling across build boundaries.</p>
  <h2>Component Registration</h2>
  <pre class="source-code">REFLECT_CLASS(Exportable)
class LayerScheduler : public BaseScheduler {
    GENERATED_META()
public:
    REFLECT_PROP(Editable)
    float StepSeconds = 0.016f;

    virtual void Advance(float dt) override {
        if (queue != nullptr) {
            queue-&gt;Flush(dt);
        }
    }
};</pre>
</body>
</html>"#;

    let ch02_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Chapter 2</title></head>
<body>
  <h1 class="chapter-number">2</h1>
  <h1>Memory Layout and Data Pipelines</h1>
  <p>Contiguous pools eliminate pointer chasing during inner update loops and keep cache lines predictable under steady streaming loads.</p>
  <h2>Pool Verification Script</h2>
  <pre class="source-code">import math

class PoolMetrics:
    def utilization(self, used, capacity):
        if capacity == 0:
            return 0.0
        elif used &gt; capacity:
            return 1.0
        return math.fsum([used]) / capacity</pre>
</body>
</html>"#;

    let index_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Index</title></head>
<body>
  <h1>Index</h1>
  <p>Allocators, 42; Cache lines, 51; Schedulers, 14.</p>
</body>
</html>"#;

    let promo_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Why subscribe?</title></head>
<body>
  <h1>Why subscribe?</h1>
  <p>Subscribe to our newsletter for announcements about new technical releases and sample code updates.</p>
</body>
</html>"#;

    build_epub_from_entries(
        &epub_path,
        &[
            ("META-INF/container.xml", container_xml.as_slice()),
            ("OEBPS/content.opf", content_opf.as_slice()),
            ("OEBPS/nav.xhtml", nav_xhtml.as_slice()),
            ("OEBPS/cover.xhtml", cover_xhtml.as_slice()),
            ("OEBPS/toc.xhtml", toc_xhtml.as_slice()),
            ("OEBPS/part1.xhtml", part1_xhtml.as_slice()),
            ("OEBPS/ch01.xhtml", ch01_xhtml.as_slice()),
            ("OEBPS/ch02.xhtml", ch02_xhtml.as_slice()),
            ("OEBPS/index.xhtml", index_xhtml.as_slice()),
            ("OEBPS/promo.xhtml", promo_xhtml.as_slice()),
        ],
    )
    .expect("build realistic synthetic EPUB");

    let book = parse_epub(&epub_path).expect("parse realistic synthetic EPUB");

    // Exactly 2 real chapters with "N. Title" formatting.
    assert_eq!(book.chapters.len(), 2);
    assert_eq!(
        book.chapters[0].title,
        "1. Understanding the Engine and its Layers"
    );
    assert_eq!(
        book.chapters[1].title,
        "2. Memory Layout and Data Pipelines"
    );

    // Code blocks inside <pre class="source-code"> detected from content.
    assert_eq!(book.chapters[0].code_blocks.len(), 1);
    assert_eq!(book.chapters[0].code_blocks[0].language, "cpp");
    assert_eq!(book.chapters[1].code_blocks.len(), 1);
    assert_eq!(book.chapters[1].code_blocks[0].language, "python");

    // All 5 non-chapter spine items are skipped with plain-English reasons.
    assert_eq!(book.skipped_items.len(), 5);
    let skipped_hrefs: Vec<&str> = book.skipped_items.iter().map(|s| s.href.as_str()).collect();
    assert_eq!(
        skipped_hrefs,
        vec![
            "OEBPS/cover.xhtml",
            "OEBPS/toc.xhtml",
            "OEBPS/part1.xhtml",
            "OEBPS/index.xhtml",
            "OEBPS/promo.xhtml",
        ]
    );
    for item in &book.skipped_items {
        assert!(
            !item.reason.trim().is_empty(),
            "skipped item '{}' must carry a reason",
            item.href
        );
    }

    // Stored classification list matches the 2 chapters + 5 skipped items in spine order.
    assert_eq!(book.spine_classifications.len(), 7);
    assert_eq!(
        book.spine_classifications
            .iter()
            .filter(|c| c.kind == SpineItemKind::Chapter)
            .count(),
        2
    );
    assert_eq!(
        book.spine_classifications
            .iter()
            .filter(|c| c.kind == SpineItemKind::Skipped && c.reason.is_some())
            .count(),
        5
    );

    // Inspect estimates must be based on the 2 chapters only.
    let plans = inspect_path(&epub_path, DEFAULT_TPS).expect("inspect synthetic EPUB");
    assert_eq!(plans.len(), 1);
    let plan = &plans[0];
    assert_eq!(plan.chapter_count, 2);
    assert_eq!(plan.skipped_count, 5);
    assert_eq!(plan.expected_skills, 2);
    assert_eq!(plan.estimated_model_calls, 4);
    assert_eq!(
        plan.estimated_output_tokens,
        4 * ESTIMATED_OUTPUT_TOKENS_PER_CALL
    );
    assert_eq!(plan.code_blocks_by_language.get("cpp"), Some(&1));
    assert_eq!(plan.code_blocks_by_language.get("python"), Some(&1));

    let report = format_inspection_report(&plans);
    assert!(report.is_ascii());
    assert!(report.contains("Chapters (spine order): 2"));
    assert!(report.contains("1. Understanding the Engine and its Layers"));
    assert!(report.contains("2. Memory Layout and Data Pipelines"));
    assert!(report.contains("Skipped (not chapters):"));
    assert!(report.contains("Part 1: Basics"));
    assert!(report.contains("Why subscribe?"));
    assert!(report.contains("Estimated model calls: 4"));
}

#[test]
fn preface_word_threshold_and_epub_type_or_guide_skip_rules() {
    let tmp = TestTempDir::new("preface_and_guide");
    let epub_path = tmp.path().join("preface_book.epub");

    let long_prose = "technical systems architecture guidance and practical engineering workflow ".repeat(45);
    let long_preface_xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops" lang="en">
<head><title>Preface</title></head>
<body epub:type="frontmatter preface">
  <h1>Preface</h1>
  <p>{}</p>
</body>
</html>"#,
        long_prose
    );

    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml" />
  </rootfiles>
</container>"#;

    let content_opf = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/opf" version="2.0" unique-identifier="book-id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:title>Compact Systems Guide</dc:title>
  </metadata>
  <manifest>
    <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml" />
    <item id="copy" href="copyright.xhtml" media-type="application/xhtml+xml" />
    <item id="foreword" href="foreword.xhtml" media-type="application/xhtml+xml" />
    <item id="preface" href="preface.xhtml" media-type="application/xhtml+xml" />
    <item id="ch01" href="ch01.xhtml" media-type="application/xhtml+xml" />
    <item id="colophon" href="colophon.xhtml" media-type="application/xhtml+xml" />
  </manifest>
  <spine toc="ncx">
    <itemref idref="copy" />
    <itemref idref="foreword" />
    <itemref idref="preface" />
    <itemref idref="ch01" />
    <itemref idref="colophon" />
  </spine>
  <guide>
    <reference type="colophon" title="Colophon" href="colophon.xhtml" />
  </guide>
</package>"#;

    let toc_ncx = br#"<?xml version="1.0" encoding="UTF-8"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1">
  <navMap>
    <navPoint id="np-1" playOrder="1">
      <navLabel><text>Core Runtime Scheduling</text></navLabel>
      <content src="ch01.xhtml" />
    </navPoint>
  </navMap>
</ncx>"#;

    let copyright_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops" lang="en">
<head><title>Copyright</title></head>
<body epub:type="frontmatter copyright-page">
  <h1>Legal Information</h1>
  <p>All rights reserved.</p>
</body>
</html>"#;

    let short_foreword_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Foreword</title></head>
<body>
  <h1>Foreword</h1>
  <p>A brief welcome note with well under three hundred words.</p>
</body>
</html>"#;

    let ch01_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Ch 1</title></head>
<body>
  <h1 class="chapter-num">Chapter 1</h1>
  <h1>Core Runtime Scheduling</h1>
  <p>Deterministic queues keep frame pacing bounded.</p>
</body>
</html>"#;

    let colophon_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Colophon</title></head>
<body>
  <h1>Production Notes</h1>
  <p>Typeset in open-source fonts.</p>
</body>
</html>"#;

    build_epub_from_entries(
        &epub_path,
        &[
            ("META-INF/container.xml", container_xml.as_slice()),
            ("OEBPS/content.opf", content_opf.as_slice()),
            ("OEBPS/toc.ncx", toc_ncx.as_slice()),
            ("OEBPS/copyright.xhtml", copyright_xhtml.as_slice()),
            ("OEBPS/foreword.xhtml", short_foreword_xhtml.as_slice()),
            ("OEBPS/preface.xhtml", long_preface_xhtml.as_bytes()),
            ("OEBPS/ch01.xhtml", ch01_xhtml.as_slice()),
            ("OEBPS/colophon.xhtml", colophon_xhtml.as_slice()),
        ],
    )
    .expect("build preface test EPUB");

    let book = parse_epub(&epub_path).expect("parse preface test EPUB");
    assert_eq!(book.chapters.len(), 2);
    assert_eq!(book.chapters[0].title, "Preface");
    assert_eq!(book.chapters[1].title, "1. Core Runtime Scheduling");
    assert_eq!(book.skipped_items.len(), 3);
}

#[test]
fn language_detector_scores_all_required_languages_and_keeps_fragments_unknown() {
    let cases: [(&str, &str, &str); 9] = [
        (
            "source-code",
            r#"CLASS_META(Exportable)
class EntityController : public BaseController {
    GENERATED_BODY_DECL()
public:
    FIELD_META(Editable)
    float MaxSpeed = 600.0f;

    virtual void UpdateTick(float dt) override {
        if (target != nullptr) {
            target->ApplyVelocity(MaxSpeed);
        }
    }
};"#,
            "cpp",
        ),
        (
            "source-code",
            r#"import os

class Runner:
    def execute(self, items):
        if not items:
            return []
        elif len(items) == 1:
            return items
        return [os.path.basename(p) for p in items]"#,
            "python",
        ),
        (
            "screen",
            r#"$ mkdir -p build && cd build
$ cmake .. -DCMAKE_BUILD_TYPE=Release
$ git status
$ ./verify_pipeline --strict"#,
            "console",
        ),
        (
            "programlisting",
            r#"[RenderSettings]
MaxFrameRate=120
EnableVSync=true
ShadowResolution=2048"#,
            "ini",
        ),
        (
            "source-code",
            r#"using System;

namespace AudioSuite {
    public class GainStage {
        public float TargetDb { get; set; }
        public void Report() {
            Console.WriteLine(TargetDb);
        }
    }
}"#,
            "csharp",
        ),
        (
            "source-code",
            r#"cbuffer CameraBlock : register(b0) {
    float4x4 ViewProj;
};

float4 MainPS(float4 pos : SV_Position, float3 normal : NORMAL) : SV_Target {
    return float4(saturate(normal), 1.0);
}"#,
            "hlsl",
        ),
        (
            "code",
            r#"local function clamp_value(value, ceiling)
    if value ~= nil and value > ceiling then
        return ceiling
    end
    return value
end"#,
            "lua",
        ),
        (
            "source-code",
            r#"{
  "service": "indexer",
  "workers": 4,
  "stages": ["parse", "score", "emit"]
}"#,
            "json",
        ),
        ("source-code", "total = left + right", "unknown"),
    ];

    for (class_name, snippet, expected) in cases {
        let detected = detect_code_language(&[], &[class_name.to_string()], snippet);
        assert_eq!(
            detected, expected,
            "expected '{}' for snippet with class '{}', got '{}'",
            expected, class_name, detected
        );
    }
}

#[test]
fn part_divider_with_chapter_list_and_title_copyright_page_are_skipped() {
    let tmp = TestTempDir::new("part_divider_and_title_copyright");
    let epub_path = tmp.path().join("frontmatter_and_parts.epub");

    let container_xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles>
    <rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml" />
  </rootfiles>
</container>"#;

    let content_opf = br#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/opf" version="3.0" unique-identifier="book-id">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="book-id">urn:uuid:22222222-3333-4444-5555-666666666666</dc:identifier>
    <dc:title>Modular Runtime Architecture</dc:title>
    <dc:creator>Casey Morgan</dc:creator>
    <dc:language>en</dc:language>
  </metadata>
  <manifest>
    <item id="title_page" href="title_page.xhtml" media-type="application/xhtml+xml" />
    <item id="copyright_only" href="copyright_only.xhtml" media-type="application/xhtml+xml" />
    <item id="part2" href="part2.xhtml" media-type="application/xhtml+xml" />
    <item id="ch01" href="ch01.xhtml" media-type="application/xhtml+xml" />
    <item id="ch_part_table" href="ch_part_table.xhtml" media-type="application/xhtml+xml" />
    <item id="ch_part_headings" href="ch_part_headings.xhtml" media-type="application/xhtml+xml" />
    <item id="ch_title_with_code" href="ch_title_with_code.xhtml" media-type="application/xhtml+xml" />
  </manifest>
  <spine>
    <itemref idref="title_page" />
    <itemref idref="copyright_only" />
    <itemref idref="part2" />
    <itemref idref="ch01" />
    <itemref idref="ch_part_table" />
    <itemref idref="ch_part_headings" />
    <itemref idref="ch_title_with_code" />
  </spine>
</package>"#;

    let author_bio = "Experienced systems engineer specializing in deterministic runtimes, storage pipelines, and cross-platform profiling tools. ".repeat(15);
    let title_page_xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Modular Runtime Architecture</title></head>
<body>
  <h1>Modular Runtime Architecture</h1>
  <p>Copyright 2026 Generic Technical Press. All rights reserved. ISBN 978-0-00-000000-0.</p>
  <h2>About the Author</h2>
  <p>{bio}</p>
  <h2>Contributors</h2>
  <p>Technical review by Sam Patel and Riley Chen.</p>
</body>
</html>"#,
        bio = author_bio
    );

    let copyright_only_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Publishing Information</title></head>
<body>
  <h1>Publishing Information</h1>
  <p>&copy; 2026 Generic Technical Press. ISBN-13: 978-0-00-000000-0. First edition.</p>
</body>
</html>"#;

    let heading_text = "Part 2:Something";
    let intro_base = "This part introduces the runtime chapters covering memory allocation, worker scheduling, storage streaming, and telemetry.";
    let list_items = [
        "Chapter 4: Memory Arenas and Fixed Pools",
        "Chapter 5: Job Queues and Worker Threads",
        "Chapter 6: Streaming Assets from Storage",
        "Chapter 7: Telemetry Counters and Frame Budgets",
        "Chapter 8: Deterministic Replay and Verification",
    ];
    let base_words = heading_text.split_whitespace().count()
        + intro_base.split_whitespace().count()
        + list_items
            .iter()
            .map(|item| item.split_whitespace().count())
            .sum::<usize>();
    assert!(base_words < 157);
    let filler_needed = 157 - base_words;
    let filler = vec!["context"; filler_needed].join(" ");
    let part2_xhtml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Part 2</title></head>
<body>
  <h1>{heading}</h1>
  <p>{intro} {filler}.</p>
  <ul>
    <li>{li0}</li>
    <li>{li1}</li>
    <li>{li2}</li>
    <li>{li3}</li>
    <li>{li4}</li>
  </ul>
</body>
</html>"#,
        heading = heading_text,
        intro = intro_base,
        filler = filler,
        li0 = list_items[0],
        li1 = list_items[1],
        li2 = list_items[2],
        li3 = list_items[3],
        li4 = list_items[4],
    );

    let ch01_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Chapter 1</title></head>
<body>
  <h1>Chapter 1: Core Execution Loop</h1>
  <p>Each simulation tick drains queued commands before updating world state and publishing snapshots.</p>
</body>
</html>"#;

    let ch_part_table_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Part 3 Reference</title></head>
<body>
  <h1>Part 3: Reference Table</h1>
  <p>This short chapter contains a structured lookup table, so it must not be treated as a part divider.</p>
  <table>
    <tr><th>Subsystem</th><th>Budget</th></tr>
    <tr><td>Jobs</td><td>2 ms</td></tr>
  </table>
</body>
</html>"#;

    let ch_part_headings_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Part 4 Overview</title></head>
<body>
  <h1>Part 4: Multi-Section Overview</h1>
  <p>Three headings exceed the part-divider ceiling.</p>
  <h2>First Subsystem</h2>
  <p>Details for the first subsystem.</p>
  <h2>Second Subsystem</h2>
  <p>Details for the second subsystem.</p>
</body>
</html>"#;

    let ch_title_with_code_xhtml = br#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" lang="en">
<head><title>Architecture Listing</title></head>
<body>
  <h1>Modular Runtime Architecture</h1>
  <p>All rights reserved header examples appear here alongside runnable code, so this chapter stays included.</p>
  <pre class="language-python">def main():
    return 0</pre>
</body>
</html>"#;

    build_epub_from_entries(
        &epub_path,
        &[
            ("META-INF/container.xml", container_xml.as_slice()),
            ("OEBPS/content.opf", content_opf.as_slice()),
            ("OEBPS/title_page.xhtml", title_page_xhtml.as_bytes()),
            ("OEBPS/copyright_only.xhtml", copyright_only_xhtml.as_slice()),
            ("OEBPS/part2.xhtml", part2_xhtml.as_bytes()),
            ("OEBPS/ch01.xhtml", ch01_xhtml.as_slice()),
            ("OEBPS/ch_part_table.xhtml", ch_part_table_xhtml.as_slice()),
            (
                "OEBPS/ch_part_headings.xhtml",
                ch_part_headings_xhtml.as_slice(),
            ),
            (
                "OEBPS/ch_title_with_code.xhtml",
                ch_title_with_code_xhtml.as_slice(),
            ),
        ],
    )
    .expect("build synthetic EPUB for part divider and title/copyright tests");

    let book = parse_epub(&epub_path).expect("parse synthetic EPUB");

    let skipped_hrefs: Vec<&str> = book.skipped_items.iter().map(|s| s.href.as_str()).collect();
    assert_eq!(
        skipped_hrefs,
        vec![
            "OEBPS/title_page.xhtml",
            "OEBPS/copyright_only.xhtml",
            "OEBPS/part2.xhtml",
        ]
    );
    assert!(book.skipped_items[0]
        .reason
        .contains("title/copyright page"));
    assert!(book.skipped_items[1]
        .reason
        .contains("title/copyright page"));
    assert!(book.skipped_items[2].reason.contains("part divider"));
    assert_eq!(book.skipped_items[2].word_count, 157);

    let chapter_hrefs: Vec<&str> = book.chapters.iter().map(|c| c.href.as_str()).collect();
    assert_eq!(
        chapter_hrefs,
        vec![
            "OEBPS/ch01.xhtml",
            "OEBPS/ch_part_table.xhtml",
            "OEBPS/ch_part_headings.xhtml",
            "OEBPS/ch_title_with_code.xhtml",
        ]
    );

    let plans = inspect_path(&epub_path, DEFAULT_TPS).expect("inspect synthetic EPUB");
    assert_eq!(plans.len(), 1);
    assert_eq!(plans[0].chapter_count, 4);
    assert_eq!(plans[0].skipped_count, 3);
    let report = format_inspection_report(&plans);
    assert!(report.is_ascii());
    assert!(report.contains("title/copyright page"));
    assert!(report.contains("part divider"));
}

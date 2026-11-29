//! Native EPUB parser: reads `META-INF/container.xml` -> OPF -> spine order.
//!
//! Extracts ordered chapters, headings, embedded images, code blocks (with language
//! detection from class attributes or content scoring), tables, and figure/diagram
//! caption references. Classifies every HTML spine item as either `chapter` or
//! `skipped` (with a plain-English reason) so `inspect` and downstream phases operate
//! on the exact same chapter list. Malformed or DRM-protected EPUBs always return a
//! plain-English [`Diagnostic`] and never panic.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek};
use std::path::Path;

use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::diagnostics::{Diagnostic, Result};
use crate::lang_detect::{detect_code_language as detect_lang_impl, has_generic_code_class};

/// Maximum word count (exclusive) for a part-divider page (for example
/// "Part 1: Basics" with an intro paragraph and chapter list) that has at most
/// [`PART_DIVIDER_MAX_HEADINGS`] headings and no code blocks or tables.
pub const PART_DIVIDER_MAX_WORDS: usize = 400;

/// Maximum number of headings (inclusive) allowed on a part-divider page.
pub const PART_DIVIDER_MAX_HEADINGS: usize = 2;

/// Number of leading characters scanned for copyright/ISBN notices on
/// title/copyright pages.
pub const TITLE_COPYRIGHT_SCAN_CHARS: usize = 2000;

/// Minimum word count (exclusive) required to keep front-matter prose sections
/// such as Preface, Introduction, or Foreword as real chapters. Shorter entries
/// are classified as skipped.
pub const FRONT_MATTER_PROSE_MIN_WORDS: usize = 300;

/// Complete parsed representation of an EPUB book.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedBook {
    pub source_path: String,
    pub title: String,
    pub creators: Vec<String>,
    pub language: Option<String>,
    pub opf_path: String,
    pub chapters: Vec<Chapter>,
    pub skipped_items: Vec<SkippedSpineItem>,
    pub spine_classifications: Vec<SpineClassification>,
    pub embedded_images: Vec<EmbeddedImage>,
}

/// Classification of one HTML spine item.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SpineItemKind {
    Chapter,
    Skipped,
}

/// Ordered classification entry stored on [`ParsedBook`] so downstream phases
/// use the exact same chapter vs. skipped split as `inspect`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpineClassification {
    pub spine_index: usize,
    pub idref: String,
    pub href: String,
    pub title: String,
    pub kind: SpineItemKind,
    pub reason: Option<String>,
}

/// A spine item excluded from chapter extraction, with a plain-English reason.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkippedSpineItem {
    pub spine_index: usize,
    pub idref: String,
    pub href: String,
    pub title: String,
    pub reason: String,
    pub word_count: usize,
}

/// One spine-ordered chapter extracted from the EPUB.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Chapter {
    pub spine_index: usize,
    pub idref: String,
    pub href: String,
    pub title: String,
    pub headings: Vec<Heading>,
    pub code_blocks: Vec<CodeBlock>,
    pub tables: Vec<TableData>,
    pub image_refs: Vec<String>,
    pub figure_refs: Vec<String>,
    pub plain_text: String,
    pub word_count: usize,
}

/// An HTML heading (`h1` through `h6`) extracted from a chapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Heading {
    pub level: u8,
    pub text: String,
}

/// A fenced/preformatted code block extracted from a chapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeBlock {
    pub language: String,
    pub code: String,
}

/// A structured HTML table extracted from a chapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableData {
    pub caption: Option<String>,
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

/// An embedded image file stored inside the EPUB archive.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EmbeddedImage {
    pub id: Option<String>,
    pub archive_path: String,
    pub media_type: String,
    pub byte_size: u64,
}

#[derive(Debug, Clone)]
struct ManifestItem {
    id: String,
    href: String,
    media_type: String,
    properties: String,
}

#[derive(Debug, Clone)]
struct SpineRef {
    idref: String,
    linear: bool,
}

#[derive(Debug, Clone)]
struct GuideReference {
    ref_type: String,
    title: Option<String>,
    href: String,
}

#[derive(Debug, Clone)]
struct OpfPackage {
    title: String,
    creators: Vec<String>,
    language: Option<String>,
    manifest: HashMap<String, ManifestItem>,
    spine_refs: Vec<SpineRef>,
    spine_toc_id: Option<String>,
    guide_refs: Vec<GuideReference>,
}

#[derive(Debug, Default)]
struct NavMetadata {
    toc_labels: HashMap<String, String>,
    toc_has_fragmentless: HashSet<String>,
    landmark_types: HashMap<String, Vec<String>>,
    landmark_labels: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct RawHeading {
    text: String,
    class_attr: String,
}

struct ParsedSpineDoc {
    headings: Vec<Heading>,
    raw_headings: Vec<RawHeading>,
    code_blocks: Vec<CodeBlock>,
    tables: Vec<TableData>,
    image_refs: Vec<String>,
    figure_refs: Vec<String>,
    plain_text: String,
    word_count: usize,
    head_title: Option<String>,
    doc_epub_types: Vec<String>,
}

/// Detect programming language from element attributes, falling back to content scoring
/// or `"unknown"`.
pub fn detect_code_language(code_attrs: &[String], pre_attrs: &[String], code: &str) -> String {
    detect_lang_impl(code_attrs, pre_attrs, code)
}

/// Parse an EPUB file from disk into a [`ParsedBook`].
pub fn parse_epub(path: &Path) -> Result<ParsedBook> {
    let file = File::open(path).map_err(|err| Diagnostic::io("open EPUB file", Some(path), &err))?;
    let mut archive = ZipArchive::new(file).map_err(|err| Diagnostic::zip(path, &err))?;

    check_for_drm(&mut archive, path)?;

    let container_xml = read_zip_text(&mut archive, path, "META-INF/container.xml")?;
    let opf_path = parse_container_xml(&container_xml, path)?;

    let opf_xml = read_zip_text(&mut archive, path, &opf_path)?;
    let opf_dir = parent_epub_dir(&opf_path);
    let package = parse_opf_xml(&opf_xml, path, &opf_path)?;

    if package.spine_refs.is_empty() {
        return Err(Diagnostic::epub_malformed(
            path,
            "OPF spine contains no chapter entries",
        ));
    }

    let nav_meta = collect_navigation_metadata(&mut archive, &opf_dir, &package);

    let mut chapters = Vec::new();
    let mut skipped_items = Vec::new();
    let mut spine_classifications = Vec::new();
    let mut chapter_image_paths: Vec<String> = Vec::new();

    for (spine_idx, spine_ref) in package.spine_refs.iter().enumerate() {
        let item = package.manifest.get(&spine_ref.idref).ok_or_else(|| {
            Diagnostic::epub_malformed(
                path,
                format!(
                    "spine references manifest id '{}' which does not exist",
                    spine_ref.idref
                ),
            )
        })?;

        if !is_html_manifest_item(item) {
            continue;
        }

        let chapter_archive_path = resolve_epub_path(&opf_dir, &item.href);
        let chapter_html = read_zip_text(&mut archive, path, &chapter_archive_path)?;
        let chapter_dir = parent_epub_dir(&chapter_archive_path);
        let parsed = parse_spine_xhtml(&chapter_archive_path, &chapter_dir, &chapter_html)?;

        let is_manifest_nav = item
            .properties
            .split_whitespace()
            .any(|p| p.eq_ignore_ascii_case("nav"));

        let nav_label = nav_meta.toc_labels.get(&chapter_archive_path).map(|s| s.as_str());
        let landmark_label = nav_meta
            .landmark_labels
            .get(&chapter_archive_path)
            .map(|s| s.as_str());
        let landmark_types = nav_meta
            .landmark_types
            .get(&chapter_archive_path)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        let (kind, skip_reason) = classify_spine_item(
            spine_ref.linear,
            is_manifest_nav,
            landmark_types,
            &parsed.doc_epub_types,
            nav_label,
            &parsed.raw_headings,
            parsed.head_title.as_deref(),
            &package.title,
            &parsed.plain_text,
            parsed.word_count,
            !parsed.code_blocks.is_empty(),
            !parsed.tables.is_empty(),
        );

        let fallback_skipped_title = landmark_label
            .or(parsed.head_title.as_deref())
            .or(Some(spine_ref.idref.as_str()));

        let resolved_title = resolve_item_title(
            spine_idx,
            nav_label,
            &parsed.raw_headings,
            fallback_skipped_title,
            kind == SpineItemKind::Chapter,
        );

        spine_classifications.push(SpineClassification {
            spine_index: spine_idx,
            idref: spine_ref.idref.clone(),
            href: chapter_archive_path.clone(),
            title: resolved_title.clone(),
            kind,
            reason: skip_reason.clone(),
        });

        match kind {
            SpineItemKind::Chapter => {
                for img_ref in &parsed.image_refs {
                    chapter_image_paths.push(img_ref.clone());
                }
                chapters.push(Chapter {
                    spine_index: spine_idx,
                    idref: spine_ref.idref.clone(),
                    href: chapter_archive_path,
                    title: resolved_title,
                    headings: parsed.headings,
                    code_blocks: parsed.code_blocks,
                    tables: parsed.tables,
                    image_refs: parsed.image_refs,
                    figure_refs: parsed.figure_refs,
                    plain_text: parsed.plain_text,
                    word_count: parsed.word_count,
                });
            }
            SpineItemKind::Skipped => {
                skipped_items.push(SkippedSpineItem {
                    spine_index: spine_idx,
                    idref: spine_ref.idref.clone(),
                    href: chapter_archive_path,
                    title: resolved_title,
                    reason: skip_reason.unwrap_or_else(|| "excluded non-chapter spine item".to_string()),
                    word_count: parsed.word_count,
                });
            }
        }
    }

    if spine_classifications.is_empty() {
        return Err(Diagnostic::epub_malformed(
            path,
            "spine did not contain any readable XHTML/HTML chapters",
        ));
    }

    let embedded_images = collect_embedded_images(
        &mut archive,
        &opf_dir,
        &package.manifest,
        &chapter_image_paths,
    );

    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled Book")
        .to_string();
    let title = if package.title.trim().is_empty() {
        fallback_title
    } else {
        package.title
    };

    Ok(ParsedBook {
        source_path: path.display().to_string(),
        title,
        creators: package.creators,
        language: package.language,
        opf_path,
        chapters,
        skipped_items,
        spine_classifications,
        embedded_images,
    })
}

fn collect_navigation_metadata<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    opf_dir: &str,
    package: &OpfPackage,
) -> NavMetadata {
    let mut meta = NavMetadata::default();

    // 1. Parse EPUB 3 navigation document (nav.xhtml) when declared in manifest.
    let nav_item = package.manifest.values().find(|item| {
        item.properties
            .split_whitespace()
            .any(|p| p.eq_ignore_ascii_case("nav"))
    });
    if let Some(item) = nav_item {
        let nav_path = resolve_epub_path(opf_dir, &item.href);
        if let Some(nav_xml) = read_zip_text_optional(archive, &nav_path) {
            let nav_dir = parent_epub_dir(&nav_path);
            parse_nav_xhtml(&nav_xml, &nav_dir, &mut meta);
        }
    }

    // 2. Parse EPUB 2 NCX table of contents (toc.ncx) for any labels not already in nav.xhtml.
    let ncx_item = package
        .spine_toc_id
        .as_deref()
        .and_then(|toc_id| package.manifest.get(toc_id))
        .or_else(|| {
            package.manifest.values().find(|item| {
                item.media_type
                    .eq_ignore_ascii_case("application/x-dtbncx+xml")
                    || item.href.to_ascii_lowercase().ends_with(".ncx")
            })
        });
    if let Some(item) = ncx_item {
        let ncx_path = resolve_epub_path(opf_dir, &item.href);
        if let Some(ncx_xml) = read_zip_text_optional(archive, &ncx_path) {
            let ncx_dir = parent_epub_dir(&ncx_path);
            let ncx_labels = parse_ncx_xml(&ncx_xml, &ncx_dir);
            for (href, label) in ncx_labels {
                meta.toc_labels.entry(href).or_insert(label);
            }
        }
    }

    // 3. Merge OPF <guide> references (EPUB 2 landmarks).
    for guide in &package.guide_refs {
        let resolved = resolve_epub_path(opf_dir, &guide.href);
        let types = meta.landmark_types.entry(resolved.clone()).or_default();
        for tok in guide.ref_type.split_whitespace() {
            let lower = tok.to_ascii_lowercase();
            if !lower.is_empty() && !types.contains(&lower) {
                types.push(lower);
            }
        }
        if let Some(title) = &guide.title {
            if !title.is_empty() {
                meta.landmark_labels.entry(resolved).or_insert_with(|| title.clone());
            }
        }
    }

    meta
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavSectionKind {
    Toc,
    Landmarks,
    Other,
}

fn parse_nav_xhtml(xml: &str, nav_dir: &str, meta: &mut NavMetadata) {
    let mut reader = Reader::from_str(xml);
    reader.check_end_names(false);

    let mut nav_stack: Vec<NavSectionKind> = Vec::new();
    let mut in_a = false;
    let mut active_href: Option<String> = None;
    let mut active_epub_type: Option<String> = None;
    let mut a_text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                if tag == "nav" {
                    let kind = epub_type_attr(&e)
                        .or_else(|| attr_value(&e, "type"))
                        .map(|val| {
                            let tokens: Vec<String> = val
                                .split_whitespace()
                                .map(|t| t.to_ascii_lowercase())
                                .collect();
                            if tokens.iter().any(|t| t == "toc") {
                                NavSectionKind::Toc
                            } else if tokens.iter().any(|t| t == "landmarks") {
                                NavSectionKind::Landmarks
                            } else {
                                NavSectionKind::Other
                            }
                        })
                        .unwrap_or(NavSectionKind::Other);
                    nav_stack.push(kind);
                } else if tag == "a"
                    && matches!(
                        nav_stack.last(),
                        Some(NavSectionKind::Toc | NavSectionKind::Landmarks)
                    )
                {
                    in_a = true;
                    active_href = attr_value(&e, "href");
                    active_epub_type = epub_type_attr(&e).or_else(|| attr_value(&e, "type"));
                    a_text_buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                if tag == "a" && nav_stack.last() == Some(&NavSectionKind::Landmarks) {
                    if let Some(href) = attr_value(&e, "href") {
                        let resolved = resolve_epub_path(nav_dir, &href);
                        if let Some(et) = epub_type_attr(&e).or_else(|| attr_value(&e, "type")) {
                            record_landmark_tokens(&resolved, &et, meta);
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if in_a {
                    if let Ok(raw) = std::str::from_utf8(&e) {
                        a_text_buf.push_str(&decode_entities(raw));
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_a {
                    if let Ok(raw) = std::str::from_utf8(&e) {
                        a_text_buf.push_str(raw);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                if tag == "a" && in_a {
                    in_a = false;
                    let label = collapse_whitespace(&a_text_buf);
                    a_text_buf.clear();
                    let href_opt = active_href.take();
                    let epub_type_opt = active_epub_type.take();

                    if let Some(href) = href_opt {
                        let has_fragment = href.contains('#');
                        let resolved = resolve_epub_path(nav_dir, &href);
                        match nav_stack.last() {
                            Some(NavSectionKind::Toc) => {
                                if !label.is_empty() {
                                    if !has_fragment {
                                        if !meta.toc_has_fragmentless.contains(&resolved) {
                                            meta.toc_labels.insert(resolved.clone(), label);
                                            meta.toc_has_fragmentless.insert(resolved);
                                        }
                                    } else {
                                        meta.toc_labels.entry(resolved).or_insert(label);
                                    }
                                }
                            }
                            Some(NavSectionKind::Landmarks) => {
                                if let Some(et) = epub_type_opt {
                                    record_landmark_tokens(&resolved, &et, meta);
                                }
                                if !label.is_empty() {
                                    meta.landmark_labels.entry(resolved).or_insert(label);
                                }
                            }
                            _ => {}
                        }
                    }
                } else if tag == "nav" {
                    nav_stack.pop();
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

fn record_landmark_tokens(resolved_href: &str, raw_types: &str, meta: &mut NavMetadata) {
    let entry = meta
        .landmark_types
        .entry(resolved_href.to_string())
        .or_default();
    for tok in raw_types.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if !lower.is_empty() && !entry.contains(&lower) {
            entry.push(lower);
        }
    }
}

#[derive(Default)]
struct NcxPointState {
    label: String,
    src: Option<String>,
    recorded: bool,
}

fn parse_ncx_xml(xml: &str, ncx_dir: &str) -> HashMap<String, String> {
    let mut reader = Reader::from_str(xml);
    reader.check_end_names(false);

    let mut labels: HashMap<String, String> = HashMap::new();
    let mut has_fragmentless: HashSet<String> = HashSet::new();
    let mut stack: Vec<NcxPointState> = Vec::new();
    let mut in_nav_label = false;
    let mut in_text = false;
    let mut text_buf = String::new();

    let record_point = |state: &mut NcxPointState,
                        labels: &mut HashMap<String, String>,
                        has_fragmentless: &mut HashSet<String>| {
        if state.recorded || state.label.is_empty() {
            return;
        }
        if let Some(src) = &state.src {
            let has_fragment = src.contains('#');
            let resolved = resolve_epub_path(ncx_dir, src);
            if !has_fragment {
                if !has_fragmentless.contains(&resolved) {
                    labels.insert(resolved.clone(), state.label.clone());
                    has_fragmentless.insert(resolved);
                }
            } else {
                labels
                    .entry(resolved)
                    .or_insert_with(|| state.label.clone());
            }
            state.recorded = true;
        }
    };

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                match tag.as_str() {
                    "navpoint" => stack.push(NcxPointState::default()),
                    "navlabel" => in_nav_label = true,
                    "text" if in_nav_label => {
                        in_text = true;
                        text_buf.clear();
                    }
                    "content" => {
                        if let Some(src) = attr_value(&e, "src") {
                            if let Some(top) = stack.last_mut() {
                                top.src = Some(src);
                                record_point(top, &mut labels, &mut has_fragmentless);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                if tag == "content" {
                    if let Some(src) = attr_value(&e, "src") {
                        if let Some(top) = stack.last_mut() {
                            top.src = Some(src);
                            record_point(top, &mut labels, &mut has_fragmentless);
                        }
                    }
                }
            }
            Ok(Event::Text(e)) => {
                if in_text {
                    if let Ok(raw) = std::str::from_utf8(&e) {
                        text_buf.push_str(&decode_entities(raw));
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if in_text {
                    if let Ok(raw) = std::str::from_utf8(&e) {
                        text_buf.push_str(raw);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                match tag.as_str() {
                    "text" if in_text => {
                        in_text = false;
                        let cleaned = collapse_whitespace(&text_buf);
                        text_buf.clear();
                        if let Some(top) = stack.last_mut() {
                            if top.label.is_empty() && !cleaned.is_empty() {
                                top.label = cleaned;
                                record_point(top, &mut labels, &mut has_fragmentless);
                            }
                        }
                    }
                    "navlabel" => in_nav_label = false,
                    "navpoint" => {
                        if let Some(mut finished) = stack.pop() {
                            record_point(&mut finished, &mut labels, &mut has_fragmentless);
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }

    labels
}

#[allow(clippy::too_many_arguments)]
fn classify_spine_item(
    linear: bool,
    is_manifest_nav: bool,
    landmark_types: &[String],
    doc_epub_types: &[String],
    nav_label: Option<&str>,
    raw_headings: &[RawHeading],
    head_title: Option<&str>,
    book_title: &str,
    plain_text: &str,
    word_count: usize,
    has_code_blocks: bool,
    has_tables: bool,
) -> (SpineItemKind, Option<String>) {
    // 1. Non-linear spine items (linear="no") are auxiliary content such as covers or popups.
    if !linear {
        return (
            SpineItemKind::Skipped,
            Some("marked non-linear (linear=\"no\") in OPF spine".to_string()),
        );
    }

    // 2. Navigation document declared in OPF manifest (properties="nav").
    if is_manifest_nav {
        return (
            SpineItemKind::Skipped,
            Some("marked as navigation document (toc) in OPF manifest".to_string()),
        );
    }

    let mut semantic_tokens: Vec<&str> = Vec::new();
    for tok in landmark_types.iter().chain(doc_epub_types.iter()) {
        semantic_tokens.push(tok.as_str());
    }

    // 3. Hard structural semantics from nav landmarks, epub:type, or OPF guide.
    for &tok in &semantic_tokens {
        if let Some(reason) = hard_skip_semantic_reason(tok) {
            return (SpineItemKind::Skipped, Some(reason.to_string()));
        }
    }

    let first_non_numeric_heading = raw_headings
        .iter()
        .find(|h| !is_numeric_heading(h))
        .map(|h| h.text.as_str());
    let first_any_heading = raw_headings.first().map(|h| h.text.as_str());

    // 4. Preface / Introduction / Foreword prose threshold rule.
    let has_chapter_semantic = semantic_tokens
        .iter()
        .any(|&t| t == "chapter" || t == "bodymatter");
    let is_preface_semantic = semantic_tokens.iter().any(|&t| {
        t == "preface" || t == "foreword" || (t == "introduction" && !has_chapter_semantic)
    });
    let is_preface_by_label = nav_label.map(is_preface_like_title).unwrap_or(false)
        || first_non_numeric_heading
            .map(is_preface_like_title)
            .unwrap_or(false);

    if is_preface_semantic || is_preface_by_label {
        if word_count > FRONT_MATTER_PROSE_MIN_WORDS {
            return (SpineItemKind::Chapter, None);
        }
        return (
            SpineItemKind::Skipped,
            Some(format!(
                "short front-matter prose section ({} words; requires over {} words to count as a chapter)",
                word_count, FRONT_MATTER_PROSE_MIN_WORDS
            )),
        );
    }

    // 5. Generic frontmatter / backmatter semantic tags (when not kept as substantial preface/chapter).
    if !has_chapter_semantic {
        for &tok in &semantic_tokens {
            if tok == "frontmatter" || tok == "front-matter" {
                return (
                    SpineItemKind::Skipped,
                    Some("marked as frontmatter in EPUB metadata/landmarks".to_string()),
                );
            }
            if tok == "backmatter" || tok == "back-matter" {
                return (
                    SpineItemKind::Skipped,
                    Some("marked as backmatter in EPUB metadata/landmarks".to_string()),
                );
            }
        }
    }

    // 6. Nav/NCX label or first heading indicates non-chapter front/back matter or publisher advert.
    let title_candidates = [
        nav_label,
        first_non_numeric_heading,
        if nav_label.is_none() && first_non_numeric_heading.is_none() {
            head_title
        } else {
            None
        },
    ];
    for candidate in title_candidates.into_iter().flatten() {
        if let Some(reason) = non_chapter_heading_reason(candidate) {
            return (SpineItemKind::Skipped, Some(reason));
        }
    }

    // 7. Part-divider page (first heading matches Part N / Part IV, at most 2 headings,
    //    no code blocks, no tables, and under PART_DIVIDER_MAX_WORDS words).
    if !has_code_blocks
        && !has_tables
        && raw_headings.len() <= PART_DIVIDER_MAX_HEADINGS
        && word_count < PART_DIVIDER_MAX_WORDS
    {
        let is_part_semantic = semantic_tokens.contains(&"part");
        let is_part_heading = first_any_heading
            .map(is_part_divider_heading)
            .unwrap_or(false)
            || first_non_numeric_heading
                .map(is_part_divider_heading)
                .unwrap_or(false)
            || nav_label.map(is_part_divider_heading).unwrap_or(false);
        if is_part_semantic || is_part_heading {
            let heading_word = if raw_headings.len() == 1 {
                "heading"
            } else {
                "headings"
            };
            return (
                SpineItemKind::Skipped,
                Some(format!(
                    "part divider ({} words, {} {}, no code blocks or tables)",
                    word_count,
                    raw_headings.len(),
                    heading_word
                )),
            );
        }
    }

    // 8. Title / copyright / contributors page (no code blocks, and either first heading
    //    equals OPF dc:title or the opening ~2000 characters contain a copyright notice).
    if !has_code_blocks {
        if let Some(reason) =
            matches_title_or_copyright_page(book_title, first_any_heading, plain_text)
        {
            return (SpineItemKind::Skipped, Some(reason.to_string()));
        }
    }

    (SpineItemKind::Chapter, None)
}

fn hard_skip_semantic_reason(token: &str) -> Option<&'static str> {
    match token {
        "cover" | "cover-page" | "coverpage" => {
            Some("marked as cover in EPUB metadata/landmarks")
        }
        "toc" | "brief-toc" | "loi" | "lot" => {
            Some("marked as toc in EPUB metadata/landmarks")
        }
        "index" => Some("marked as index in EPUB metadata/landmarks"),
        "copyright-page" | "copyright" | "imprint" => {
            Some("marked as copyright-page in EPUB metadata/landmarks")
        }
        "titlepage" | "title-page" | "halftitlepage" | "half-title" | "fulltitle" => {
            Some("marked as titlepage in EPUB metadata/landmarks")
        }
        "acknowledgments" | "acknowledgements" | "dedication" | "epigraph" => {
            Some("marked as acknowledgments in EPUB metadata/landmarks")
        }
        "colophon" => Some("marked as colophon in EPUB metadata/landmarks"),
        _ => None,
    }
}

fn normalize_label_for_match(raw: &str) -> String {
    let collapsed = collapse_whitespace(raw).to_ascii_lowercase();
    collapsed
        .trim_matches(|c: char| matches!(c, '?' | '!' | ':' | '.' | '-' | '"' | '\''))
        .trim()
        .to_string()
}

fn is_preface_like_title(label: &str) -> bool {
    let norm = normalize_label_for_match(label);
    norm == "preface"
        || norm.starts_with("preface ")
        || norm == "foreword"
        || norm.starts_with("foreword ")
        || norm == "introduction"
}

fn non_chapter_heading_reason(label: &str) -> Option<String> {
    let norm = normalize_label_for_match(label);
    if norm.is_empty() {
        return None;
    }

    if matches!(
        norm.as_str(),
        "table of contents"
            | "contents"
            | "brief contents"
            | "full contents"
            | "detailed contents"
            | "toc"
            | "list of figures"
            | "list of tables"
    ) {
        return Some("table of contents page".to_string());
    }

    if matches!(
        norm.as_str(),
        "index"
            | "subject index"
            | "general index"
            | "name index"
            | "author index"
            | "alphabetical index"
    ) {
        return Some("index page".to_string());
    }

    if matches!(
        norm.as_str(),
        "copyright"
            | "copyright page"
            | "copyright notice"
            | "colophon"
            | "imprint"
            | "credits"
            | "legal notice"
            | "title page"
            | "titlepage"
            | "half title"
            | "half-title"
            | "cover"
            | "cover page"
            | "front cover"
            | "back cover"
            | "acknowledgments"
            | "acknowledgements"
            | "dedication"
            | "front matter"
            | "frontmatter"
            | "back matter"
            | "backmatter"
    ) {
        return Some(format!("front/back matter page ({})", collapse_whitespace(label)));
    }

    let advert_phrases = [
        "other books you may enjoy",
        "books you may enjoy",
        "why subscribe",
        "about the publisher",
        "more from the publisher",
        "leave a review",
        "share your thoughts",
        "join our community",
        "stay connected",
        "also available from",
    ];
    if advert_phrases.iter().any(|p| norm.contains(p))
        || matches!(
            norm.as_str(),
            "about the author"
                | "about the authors"
                | "about the reviewer"
                | "about the reviewers"
                | "about the technical reviewer"
                | "about the technical reviewers"
                | "contributors"
                | "subscribe"
                | "newsletter"
                | "advertisement"
        )
    {
        return Some(format!(
            "publisher or promotional page ({})",
            collapse_whitespace(label)
        ));
    }

    None
}

fn is_part_divider_heading(text: &str) -> bool {
    let cleaned = collapse_whitespace(text);
    let lower = cleaned.to_ascii_lowercase();
    let rest = match lower.strip_prefix("part ") {
        Some(r) => r.trim_start(),
        None => return false,
    };
    if rest.is_empty() {
        return false;
    }
    let token_end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    let num_token = &rest[..token_end];
    if num_token.is_empty() {
        return false;
    }
    if num_token.bytes().all(|b| b.is_ascii_digit())
        || num_token
            .bytes()
            .all(|b| matches!(b, b'i' | b'v' | b'x' | b'l' | b'c'))
    {
        return true;
    }
    matches!(
        num_token,
        "one"
            | "two"
            | "three"
            | "four"
            | "five"
            | "six"
            | "seven"
            | "eight"
            | "nine"
            | "ten"
    )
}

fn normalize_title_for_exact_match(raw: &str) -> String {
    collapse_whitespace(raw).to_lowercase()
}

fn prefix_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &text[..byte_idx],
        None => text,
    }
}

fn matches_title_or_copyright_page(
    book_title: &str,
    first_heading: Option<&str>,
    plain_text: &str,
) -> Option<&'static str> {
    let norm_book_title = normalize_title_for_exact_match(book_title);
    if !norm_book_title.is_empty() {
        if let Some(heading) = first_heading {
            if normalize_title_for_exact_match(heading) == norm_book_title {
                return Some("title/copyright page (first heading matches book title)");
            }
        }
    }

    let head = prefix_chars(plain_text, TITLE_COPYRIGHT_SCAN_CHARS);
    let lower = collapse_whitespace(head).to_lowercase();

    if lower.contains("all rights reserved") {
        return Some("title/copyright page (contains copyright notice)");
    }

    let has_copyright_marker =
        lower.contains('\u{00A9}') || lower.contains("(c)") || lower.contains("copyright");
    if has_copyright_marker && contains_isbn_pattern(&lower) {
        return Some("title/copyright page (contains copyright notice and ISBN)");
    }

    None
}

fn contains_isbn_pattern(lower_text: &str) -> bool {
    let mut search_from = 0;
    while let Some(rel_idx) = lower_text[search_from..].find("isbn") {
        let idx = search_from + rel_idx;
        let prev_char = lower_text[..idx].chars().next_back();
        let valid_start = match prev_char {
            None => true,
            Some(c) if !c.is_ascii_alphanumeric() => true,
            Some('e') => lower_text[..idx - 1]
                .chars()
                .next_back()
                .map(|c| !c.is_ascii_alphanumeric())
                .unwrap_or(true),
            _ => false,
        };
        if valid_start {
            let after = &lower_text[idx + 4..];
            let window = prefix_chars(after, 48);
            if scan_for_isbn_token(window, false) {
                return true;
            }
        }
        search_from = idx + 4;
    }

    scan_for_isbn_token(lower_text, true)
}

fn scan_for_isbn_token(text: &str, require_978_979: bool) -> bool {
    let mut prev_alnum = false;
    for (byte_idx, ch) in text.char_indices() {
        if ch.is_ascii_digit() && !prev_alnum {
            let slice = &text[byte_idx..];
            if is_isbn_token_at(slice, false, require_978_979) {
                return true;
            }
            if !require_978_979 && is_isbn_token_at(slice, true, false) {
                return true;
            }
        }
        prev_alnum = ch.is_ascii_alphanumeric();
    }
    false
}

fn is_isbn_token_at(slice: &str, allow_spaces: bool, require_978_979: bool) -> bool {
    let mut digits = Vec::with_capacity(14);
    let mut prev_was_sep = false;
    let mut iter = slice.chars().peekable();

    while let Some(ch) = iter.next() {
        if ch.is_ascii_digit() {
            digits.push(ch as u8);
            prev_was_sep = false;
            if digits.len() > 13 {
                return false;
            }
            if allow_spaces && digits.len() == 13 && iter.peek() == Some(&' ') {
                break;
            }
        } else if (ch == 'x' || ch == 'X') && digits.len() == 9 && !require_978_979 {
            digits.push(b'X');
            if iter
                .peek()
                .map(|c| c.is_ascii_alphanumeric())
                .unwrap_or(false)
            {
                return false;
            }
            break;
        } else if ch == '-' || ch == '\u{2013}' || (allow_spaces && ch == ' ') {
            if prev_was_sep {
                break;
            }
            prev_was_sep = true;
        } else if ch.is_ascii_alphanumeric() {
            return false;
        } else {
            break;
        }
    }

    if require_978_979 {
        digits.len() == 13
            && (digits.starts_with(b"978") || digits.starts_with(b"979"))
            && digits.iter().all(|b| b.is_ascii_digit())
    } else if digits.len() == 13 {
        digits.iter().all(|b| b.is_ascii_digit())
    } else {
        digits.len() == 10
    }
}

fn resolve_item_title(
    spine_index: usize,
    nav_label: Option<&str>,
    raw_headings: &[RawHeading],
    fallback_skipped_title: Option<&str>,
    is_chapter: bool,
) -> String {
    let mut preceding_number: Option<String> = None;
    let mut first_non_numeric_heading: Option<&RawHeading> = None;

    for h in raw_headings {
        if is_numeric_heading(h) {
            if preceding_number.is_none() {
                preceding_number = extract_heading_number(h);
            }
            continue;
        }
        first_non_numeric_heading = Some(h);
        break;
    }

    // (a) Use nav.xhtml / toc.ncx label if present and not purely numeric.
    if let Some(label) = nav_label {
        let cleaned = collapse_whitespace(label);
        if !cleaned.is_empty() && !is_purely_numeric(&cleaned) {
            return apply_preceding_number(&cleaned, preceding_number.as_deref());
        }
    }

    // (b) Use the first heading that is not purely numeric and not marked as a chapter number.
    if let Some(h) = first_non_numeric_heading {
        return apply_preceding_number(&h.text, preceding_number.as_deref());
    }

    // (c) Fallback: "Chapter N" for chapters, or landmark/head title/idref for skipped items.
    if is_chapter {
        if let Some(num) = preceding_number {
            format!("Chapter {}", num)
        } else {
            format!("Chapter {}", spine_index + 1)
        }
    } else if let Some(fallback) = fallback_skipped_title {
        let cleaned = collapse_whitespace(fallback);
        if !cleaned.is_empty() {
            cleaned
        } else {
            format!("Spine item {}", spine_index + 1)
        }
    } else {
        format!("Spine item {}", spine_index + 1)
    }
}

fn apply_preceding_number(title: &str, preceding_number: Option<&str>) -> String {
    if let Some(num) = preceding_number {
        if !num.is_empty() && !title_already_has_number(title, num) {
            return format!("{}. {}", num, title);
        }
    }
    title.to_string()
}

fn title_already_has_number(title: &str, num: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    let num_lower = num.trim().to_ascii_lowercase();
    if num_lower.is_empty() {
        return false;
    }

    let variants: Vec<&str> = {
        let trimmed = num_lower.trim_start_matches('0');
        if !trimmed.is_empty() && trimmed != num_lower {
            vec![num_lower.as_str(), trimmed]
        } else {
            vec![num_lower.as_str()]
        }
    };

    for v in variants {
        if lower.starts_with(&format!("{}.", v))
            || lower.starts_with(&format!("{}:", v))
            || lower.starts_with(&format!("{} ", v))
            || lower.starts_with(&format!("{}-", v))
            || lower.starts_with(&format!("chapter {}", v))
        {
            return true;
        }
    }
    false
}

fn is_purely_numeric(text: &str) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit())
}

fn is_number_class(class_attr: &str) -> bool {
    let lower = class_attr.to_ascii_lowercase();
    lower.contains("number") || lower.contains("chapter-num") || lower.contains("chap-num")
}

fn extract_pure_chapter_number(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = if trimmed.len() >= 7 && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"chapter") {
        let after = &trimmed[7..];
        if after.is_empty() {
            return None;
        }
        if after.as_bytes()[0].is_ascii_whitespace() {
            after.trim_start()
        } else if after.bytes().all(|b| b.is_ascii_digit()) {
            after
        } else {
            return None;
        }
    } else {
        trimmed
    };

    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        Some(rest.to_string())
    } else {
        None
    }
}

fn is_numeric_heading(h: &RawHeading) -> bool {
    is_number_class(&h.class_attr) || extract_pure_chapter_number(&h.text).is_some()
}

fn extract_heading_number(h: &RawHeading) -> Option<String> {
    if let Some(num) = extract_pure_chapter_number(&h.text) {
        return Some(num);
    }
    let bytes = h.text.as_bytes();
    let mut start = None;
    let mut end = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b.is_ascii_digit() {
            if start.is_none() {
                start = Some(i);
            }
            end = i + 1;
        } else if start.is_some() {
            break;
        }
    }
    start.map(|s| h.text[s..end].to_string())
}

fn check_for_drm<R: Read + Seek>(archive: &mut ZipArchive<R>, epub_path: &Path) -> Result<()> {
    for drm_marker in ["META-INF/rights.xml", "META-INF/license.lcpl"] {
        if archive.by_name(drm_marker).is_ok() {
            return Err(Diagnostic::drm_protected(
                epub_path,
                format!("found {}", drm_marker),
            ));
        }
    }

    let encryption_xml = match archive.by_name("META-INF/encryption.xml") {
        Ok(mut entry) => {
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).map_err(|err| {
                Diagnostic::io("read META-INF/encryption.xml", Some(epub_path), &err)
            })?;
            Some(String::from_utf8_lossy(&bytes).into_owned())
        }
        Err(zip::result::ZipError::FileNotFound) => None,
        Err(err) => return Err(Diagnostic::zip(epub_path, &err)),
    };

    if let Some(xml) = encryption_xml {
        inspect_encryption_xml(&xml, epub_path)?;
    }
    Ok(())
}

fn inspect_encryption_xml(xml: &str, epub_path: &Path) -> Result<()> {
    let mut reader = Reader::from_str(xml);
    reader.check_end_names(true);

    let mut in_encrypted_data = false;
    let mut current_algorithm: Option<String> = None;
    let mut current_uri: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = local_name_string(e.local_name().as_ref());
                if tag.eq_ignore_ascii_case("EncryptedData") {
                    in_encrypted_data = true;
                    current_algorithm = None;
                    current_uri = None;
                } else if in_encrypted_data && tag.eq_ignore_ascii_case("EncryptionMethod") {
                    current_algorithm = attr_value(&e, "Algorithm");
                } else if in_encrypted_data && tag.eq_ignore_ascii_case("CipherReference") {
                    current_uri = attr_value(&e, "URI");
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = local_name_string(e.local_name().as_ref());
                if in_encrypted_data && tag.eq_ignore_ascii_case("EncryptionMethod") {
                    current_algorithm = attr_value(&e, "Algorithm");
                } else if in_encrypted_data && tag.eq_ignore_ascii_case("CipherReference") {
                    current_uri = attr_value(&e, "URI");
                }
            }
            Ok(Event::End(e)) => {
                let tag = local_name_string(e.local_name().as_ref());
                if tag.eq_ignore_ascii_case("EncryptedData") {
                    if is_drm_encryption_entry(
                        current_algorithm.as_deref(),
                        current_uri.as_deref(),
                    ) {
                        let detail = match (&current_uri, &current_algorithm) {
                            (Some(uri), Some(alg)) => {
                                format!("encrypted entry '{}' using {}", uri, alg)
                            }
                            (Some(uri), None) => format!("encrypted entry '{}'", uri),
                            (None, Some(alg)) => format!("encryption algorithm {}", alg),
                            (None, None) => {
                                "encrypted content declared in encryption.xml".to_string()
                            }
                        };
                        return Err(Diagnostic::drm_protected(epub_path, detail));
                    }
                    in_encrypted_data = false;
                    current_algorithm = None;
                    current_uri = None;
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(Diagnostic::xml("META-INF/encryption.xml", &err));
            }
        }
    }

    Ok(())
}

fn is_drm_encryption_entry(algorithm: Option<&str>, uri: Option<&str>) -> bool {
    const IDPF_FONT_OBFUSCATION: &str = "http://www.idpf.org/2008/embedding";
    const ADOBE_FONT_OBFUSCATION: &str = "http://ns.adobe.com/pdf/enc#RC";

    if let Some(target) = uri {
        let lower = target.to_ascii_lowercase();
        if lower.ends_with(".xhtml")
            || lower.ends_with(".html")
            || lower.ends_with(".htm")
            || lower.ends_with(".opf")
            || lower.ends_with(".ncx")
            || lower.ends_with(".xml")
        {
            return true;
        }
    }

    match algorithm {
        Some(alg)
            if alg.eq_ignore_ascii_case(IDPF_FONT_OBFUSCATION)
                || alg.eq_ignore_ascii_case(ADOBE_FONT_OBFUSCATION) =>
        {
            false
        }
        Some(_) => true,
        None => true,
    }
}

fn parse_container_xml(xml: &str, epub_path: &Path) -> Result<String> {
    let mut reader = Reader::from_str(xml);
    reader.check_end_names(true);

    let mut fallback_path: Option<String> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let tag = local_name_string(e.local_name().as_ref());
                if tag.eq_ignore_ascii_case("rootfile") {
                    if let Some(full_path) = attr_value(&e, "full-path") {
                        let trimmed = full_path.trim().to_string();
                        if !trimmed.is_empty() {
                            let media_type = attr_value(&e, "media-type").unwrap_or_default();
                            if media_type.eq_ignore_ascii_case("application/oebps-package+xml") {
                                return Ok(normalize_epub_path(&trimmed));
                            }
                            if fallback_path.is_none() {
                                fallback_path = Some(normalize_epub_path(&trimmed));
                            }
                        }
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(Diagnostic::xml("META-INF/container.xml", &err)),
        }
    }

    fallback_path.ok_or_else(|| {
        Diagnostic::epub_malformed(
            epub_path,
            "META-INF/container.xml does not specify an OPF rootfile full-path",
        )
    })
}

fn parse_opf_xml(xml: &str, epub_path: &Path, opf_path: &str) -> Result<OpfPackage> {
    let mut reader = Reader::from_str(xml);
    reader.check_end_names(true);

    let mut in_metadata = false;
    let mut in_manifest = false;
    let mut in_spine = false;
    let mut in_guide = false;
    let mut active_meta_tag: Option<String> = None;
    let mut active_meta_buf = String::new();

    let mut title = String::new();
    let mut creators = Vec::new();
    let mut language: Option<String> = None;
    let mut manifest = HashMap::new();
    let mut spine_refs = Vec::new();
    let mut spine_toc_id: Option<String> = None;
    let mut guide_refs = Vec::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = local_name_string(e.local_name().as_ref());
                if tag.eq_ignore_ascii_case("metadata") {
                    in_metadata = true;
                } else if tag.eq_ignore_ascii_case("manifest") {
                    in_manifest = true;
                } else if tag.eq_ignore_ascii_case("spine") {
                    in_spine = true;
                    if spine_toc_id.is_none() {
                        spine_toc_id = attr_value(&e, "toc")
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                    }
                } else if tag.eq_ignore_ascii_case("guide") {
                    in_guide = true;
                } else if in_metadata
                    && (tag.eq_ignore_ascii_case("title")
                        || tag.eq_ignore_ascii_case("creator")
                        || tag.eq_ignore_ascii_case("language"))
                {
                    active_meta_tag = Some(tag.to_ascii_lowercase());
                    active_meta_buf.clear();
                } else if in_manifest && tag.eq_ignore_ascii_case("item") {
                    record_manifest_item(&e, &mut manifest);
                } else if in_spine && tag.eq_ignore_ascii_case("itemref") {
                    record_spine_ref(&e, &mut spine_refs);
                } else if in_guide && tag.eq_ignore_ascii_case("reference") {
                    record_guide_ref(&e, &mut guide_refs);
                }
            }
            Ok(Event::Empty(e)) => {
                let tag = local_name_string(e.local_name().as_ref());
                if in_manifest && tag.eq_ignore_ascii_case("item") {
                    record_manifest_item(&e, &mut manifest);
                } else if in_spine && tag.eq_ignore_ascii_case("itemref") {
                    record_spine_ref(&e, &mut spine_refs);
                } else if in_guide && tag.eq_ignore_ascii_case("reference") {
                    record_guide_ref(&e, &mut guide_refs);
                }
            }
            Ok(Event::Text(e)) => {
                if active_meta_tag.is_some() {
                    if let Ok(raw) = std::str::from_utf8(&e) {
                        active_meta_buf.push_str(&decode_entities(raw));
                    }
                }
            }
            Ok(Event::CData(e)) => {
                if active_meta_tag.is_some() {
                    if let Ok(raw) = std::str::from_utf8(&e) {
                        active_meta_buf.push_str(raw);
                    }
                }
            }
            Ok(Event::End(e)) => {
                let tag = local_name_string(e.local_name().as_ref());
                if tag.eq_ignore_ascii_case("metadata") {
                    in_metadata = false;
                } else if tag.eq_ignore_ascii_case("manifest") {
                    in_manifest = false;
                } else if tag.eq_ignore_ascii_case("spine") {
                    in_spine = false;
                } else if tag.eq_ignore_ascii_case("guide") {
                    in_guide = false;
                } else if active_meta_tag
                    .as_deref()
                    .map(|active| tag.eq_ignore_ascii_case(active))
                    .unwrap_or(false)
                {
                    if let Some(active) = active_meta_tag.take() {
                        let cleaned = collapse_whitespace(&active_meta_buf);
                        if !cleaned.is_empty() {
                            match active.as_str() {
                                "title" if title.is_empty() => title = cleaned,
                                "creator" => creators.push(cleaned),
                                "language" if language.is_none() => language = Some(cleaned),
                                _ => {}
                            }
                        }
                        active_meta_buf.clear();
                    }
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(Diagnostic::xml(
                    &format!("OPF package '{}' in '{}'", opf_path, epub_path.display()),
                    &err,
                ));
            }
        }
    }

    if manifest.is_empty() {
        return Err(Diagnostic::epub_malformed(
            epub_path,
            format!("OPF package '{}' has an empty manifest", opf_path),
        ));
    }

    Ok(OpfPackage {
        title,
        creators,
        language,
        manifest,
        spine_refs,
        spine_toc_id,
        guide_refs,
    })
}

fn record_manifest_item(e: &BytesStart<'_>, manifest: &mut HashMap<String, ManifestItem>) {
    let id = attr_value(e, "id").unwrap_or_default().trim().to_string();
    let href = attr_value(e, "href").unwrap_or_default().trim().to_string();
    let media_type = attr_value(e, "media-type")
        .unwrap_or_default()
        .trim()
        .to_string();
    let properties = attr_value(e, "properties")
        .unwrap_or_default()
        .trim()
        .to_string();

    if !id.is_empty() && !href.is_empty() {
        manifest.insert(
            id.clone(),
            ManifestItem {
                id,
                href,
                media_type,
                properties,
            },
        );
    }
}

fn record_spine_ref(e: &BytesStart<'_>, spine_refs: &mut Vec<SpineRef>) {
    if let Some(idref) = attr_value(e, "idref") {
        let trimmed = idref.trim().to_string();
        if !trimmed.is_empty() {
            let linear = !attr_value(e, "linear")
                .map(|v| v.trim().eq_ignore_ascii_case("no"))
                .unwrap_or(false);
            spine_refs.push(SpineRef {
                idref: trimmed,
                linear,
            });
        }
    }
}

fn record_guide_ref(e: &BytesStart<'_>, guide_refs: &mut Vec<GuideReference>) {
    let ref_type = attr_value(e, "type").unwrap_or_default().trim().to_string();
    let href = attr_value(e, "href").unwrap_or_default().trim().to_string();
    let title = attr_value(e, "title")
        .map(|s| collapse_whitespace(&s))
        .filter(|s| !s.is_empty());

    if !ref_type.is_empty() && !href.is_empty() {
        guide_refs.push(GuideReference {
            ref_type,
            title,
            href,
        });
    }
}

fn is_html_manifest_item(item: &ManifestItem) -> bool {
    let mt = item.media_type.to_ascii_lowercase();
    if mt == "application/xhtml+xml" || mt == "text/html" {
        return true;
    }
    let lower_href = item.href.to_ascii_lowercase();
    lower_href.ends_with(".xhtml") || lower_href.ends_with(".html") || lower_href.ends_with(".htm")
}

fn collect_embedded_images<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    opf_dir: &str,
    manifest: &HashMap<String, ManifestItem>,
    chapter_image_paths: &[String],
) -> Vec<EmbeddedImage> {
    let mut by_path: BTreeMap<String, (Option<String>, String)> = BTreeMap::new();

    for item in manifest.values() {
        if item.media_type.to_ascii_lowercase().starts_with("image/") {
            let resolved = resolve_epub_path(opf_dir, &item.href);
            by_path.insert(resolved, (Some(item.id.clone()), item.media_type.clone()));
        }
    }

    for img_path in chapter_image_paths {
        by_path
            .entry(img_path.clone())
            .or_insert_with(|| (None, guess_image_media_type(img_path).to_string()));
    }

    let mut images = Vec::new();
    for (archive_path, (id, media_type)) in by_path {
        if let Some(byte_size) = zip_entry_size(archive, &archive_path) {
            images.push(EmbeddedImage {
                id,
                archive_path,
                media_type,
                byte_size,
            });
        }
    }
    images
}

fn guess_image_media_type(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else {
        "image/unknown"
    }
}

#[derive(Default)]
struct TableBuilder {
    caption: Option<String>,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    current_row_has_th: bool,
    in_caption: bool,
    in_thead: bool,
    in_cell: bool,
    cell_buf: String,
    caption_buf: String,
}

impl TableBuilder {
    fn finish_cell(&mut self) {
        if self.in_cell {
            let text = collapse_whitespace(&self.cell_buf);
            self.current_row.push(text);
            self.cell_buf.clear();
            self.in_cell = false;
        }
    }

    fn finish_row(&mut self) {
        self.finish_cell();
        if self.current_row.is_empty() {
            self.current_row_has_th = false;
            return;
        }
        let row = std::mem::take(&mut self.current_row);
        let is_header_row = (self.in_thead || self.current_row_has_th) && self.headers.is_empty();
        if is_header_row {
            self.headers = row;
        } else {
            self.rows.push(row);
        }
        self.current_row_has_th = false;
    }

    fn into_table_data(mut self) -> Option<TableData> {
        self.finish_row();
        if self.headers.is_empty() && self.rows.is_empty() {
            return None;
        }
        Some(TableData {
            caption: self.caption,
            headers: self.headers,
            rows: self.rows,
        })
    }
}

fn parse_spine_xhtml(href: &str, chapter_dir: &str, xhtml: &str) -> Result<ParsedSpineDoc> {
    let mut reader = Reader::from_str(xhtml);
    reader.check_end_names(false);

    let mut in_head = false;
    let mut in_head_title = false;
    let mut head_title_buf = String::new();
    let mut skip_depth: usize = 0;

    let mut in_body = false;
    let mut body_depth: usize = 0;
    let mut doc_epub_types: Vec<String> = Vec::new();

    let mut heading_level: Option<u8> = None;
    let mut heading_class = String::new();
    let mut heading_buf = String::new();
    let mut headings: Vec<Heading> = Vec::new();
    let mut raw_headings: Vec<RawHeading> = Vec::new();

    let mut code_container_depth: usize = 0;
    let mut code_container_tag: Option<String> = None;
    let mut pre_attrs: Vec<String> = Vec::new();
    let mut code_attrs: Vec<String> = Vec::new();
    let mut code_buf = String::new();
    let mut code_blocks: Vec<CodeBlock> = Vec::new();

    let mut table_depth: usize = 0;
    let mut active_table: Option<TableBuilder> = None;
    let mut tables: Vec<TableData> = Vec::new();

    let mut image_refs: Vec<String> = Vec::new();
    let mut seen_images: HashSet<String> = HashSet::new();
    let mut alt_texts: Vec<String> = Vec::new();

    let mut plain_text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                if tag == "script" || tag == "style" {
                    skip_depth += 1;
                    continue;
                }
                if skip_depth > 0 {
                    continue;
                }
                if tag == "head" {
                    in_head = true;
                    continue;
                }
                if in_head {
                    if tag == "title" {
                        in_head_title = true;
                    }
                    continue;
                }

                if tag == "body" {
                    in_body = true;
                    body_depth = 0;
                    if let Some(et) = epub_type_attr(&e) {
                        push_unique_tokens(&et, &mut doc_epub_types);
                    }
                } else if in_body {
                    body_depth += 1;
                    if body_depth <= 2
                        && matches!(tag.as_str(), "section" | "article" | "nav" | "div")
                    {
                        if let Some(et) = epub_type_attr(&e) {
                            let allow_nav = tag != "nav"
                                || body_depth == 1
                                || !doc_epub_types
                                    .iter()
                                    .any(|t| t == "chapter" || t == "bodymatter");
                            if allow_nav {
                                push_unique_tokens(&et, &mut doc_epub_types);
                            }
                        }
                    }
                }

                handle_img_tag(
                    &tag,
                    &e,
                    chapter_dir,
                    &mut image_refs,
                    &mut seen_images,
                    &mut alt_texts,
                );

                if code_container_depth == 0
                    && is_block_tag(&tag)
                    && !plain_text.is_empty()
                    && !plain_text.ends_with('\n')
                {
                    plain_text.push('\n');
                }

                let entered_code_container = if code_container_depth == 0 {
                    if tag == "pre" {
                        true
                    } else if table_depth == 0 && (tag == "p" || tag == "div") {
                        attr_value(&e, "class")
                            .map(|cls| has_generic_code_class(&cls))
                            .unwrap_or(false)
                    } else {
                        false
                    }
                } else {
                    false
                };

                if entered_code_container {
                    code_container_depth = 1;
                    code_container_tag = Some(tag);
                    pre_attrs = collect_lang_hints(&e);
                    code_attrs.clear();
                    code_buf.clear();
                } else if code_container_depth > 0 {
                    if code_container_tag.as_deref() == Some(tag.as_str()) {
                        code_container_depth += 1;
                    }
                    if tag == "code" || tag == "pre" {
                        code_attrs.extend(collect_lang_hints(&e));
                    } else if tag == "br"
                        || (matches!(tag.as_str(), "p" | "div" | "li")
                            && !code_buf.is_empty()
                            && !code_buf.ends_with('\n'))
                    {
                        code_buf.push('\n');
                    }
                } else if let Some(level) = heading_tag_level(&tag) {
                    heading_level = Some(level);
                    heading_class = attr_value(&e, "class").unwrap_or_default();
                    heading_buf.clear();
                } else if tag == "table" {
                    table_depth += 1;
                    if table_depth == 1 {
                        active_table = Some(TableBuilder::default());
                    }
                } else if table_depth == 1 {
                    if let Some(tb) = active_table.as_mut() {
                        match tag.as_str() {
                            "caption" => {
                                tb.in_caption = true;
                                tb.caption_buf.clear();
                            }
                            "thead" => tb.in_thead = true,
                            "tr" => {
                                tb.current_row.clear();
                                tb.current_row_has_th = false;
                            }
                            "th" => {
                                tb.in_cell = true;
                                tb.current_row_has_th = true;
                                tb.cell_buf.clear();
                            }
                            "td" => {
                                tb.in_cell = true;
                                tb.cell_buf.clear();
                            }
                            _ => {}
                        }
                    }
                }
            }
            Ok(Event::Empty(e)) => {
                if skip_depth > 0 || in_head {
                    continue;
                }
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                handle_img_tag(
                    &tag,
                    &e,
                    chapter_dir,
                    &mut image_refs,
                    &mut seen_images,
                    &mut alt_texts,
                );
                if tag == "br" {
                    if code_container_depth > 0 {
                        code_buf.push('\n');
                    } else {
                        plain_text.push('\n');
                    }
                }
            }
            Ok(Event::Text(e)) => {
                let raw = match std::str::from_utf8(&e) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                let decoded = decode_entities(raw);
                if skip_depth > 0 {
                    continue;
                }
                if in_head {
                    if in_head_title {
                        head_title_buf.push_str(&decoded);
                    }
                    continue;
                }

                if code_container_depth > 0 {
                    code_buf.push_str(&decoded);
                } else {
                    plain_text.push_str(&decoded);
                }

                if heading_level.is_some() {
                    heading_buf.push_str(&decoded);
                }
                if table_depth == 1 {
                    if let Some(tb) = active_table.as_mut() {
                        if tb.in_caption {
                            tb.caption_buf.push_str(&decoded);
                        } else if tb.in_cell {
                            tb.cell_buf.push_str(&decoded);
                        }
                    }
                }
            }
            Ok(Event::CData(e)) => {
                let raw = match std::str::from_utf8(&e) {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                if skip_depth > 0 || in_head {
                    continue;
                }
                if code_container_depth > 0 {
                    code_buf.push_str(raw);
                } else {
                    plain_text.push_str(raw);
                }
            }
            Ok(Event::End(e)) => {
                let tag = local_name_string(e.local_name().as_ref()).to_ascii_lowercase();
                if tag == "script" || tag == "style" {
                    skip_depth = skip_depth.saturating_sub(1);
                    continue;
                }
                if skip_depth > 0 {
                    continue;
                }
                if tag == "head" {
                    in_head = false;
                    in_head_title = false;
                    continue;
                }
                if in_head {
                    if tag == "title" {
                        in_head_title = false;
                    }
                    continue;
                }

                if tag == "body" {
                    in_body = false;
                    body_depth = 0;
                } else if in_body {
                    body_depth = body_depth.saturating_sub(1);
                }

                if code_container_depth > 0 {
                    if code_container_tag.as_deref() == Some(tag.as_str()) {
                        code_container_depth -= 1;
                        if code_container_depth == 0 {
                            let cleaned_code = trim_code_block(&code_buf);
                            if !cleaned_code.is_empty() {
                                let language =
                                    detect_code_language(&code_attrs, &pre_attrs, &cleaned_code);
                                code_blocks.push(CodeBlock {
                                    language,
                                    code: cleaned_code,
                                });
                            }
                            code_container_tag = None;
                            pre_attrs.clear();
                            code_attrs.clear();
                            code_buf.clear();
                        }
                    } else if matches!(tag.as_str(), "p" | "div" | "li")
                        && !code_buf.is_empty()
                        && !code_buf.ends_with('\n')
                    {
                        code_buf.push('\n');
                    }
                    continue;
                }

                if let Some(level) = heading_tag_level(&tag) {
                    if heading_level == Some(level) {
                        let text = collapse_whitespace(&heading_buf);
                        if !text.is_empty() {
                            raw_headings.push(RawHeading {
                                text: text.clone(),
                                class_attr: std::mem::take(&mut heading_class),
                            });
                            headings.push(Heading { level, text });
                        }
                        heading_level = None;
                        heading_class.clear();
                        heading_buf.clear();
                    }
                } else if tag == "table" && table_depth > 0 {
                    if table_depth == 1 {
                        if let Some(tb) = active_table.take() {
                            if let Some(table) = tb.into_table_data() {
                                tables.push(table);
                            }
                        }
                    }
                    table_depth -= 1;
                } else if table_depth == 1 {
                    if let Some(tb) = active_table.as_mut() {
                        match tag.as_str() {
                            "caption" => {
                                let cap = collapse_whitespace(&tb.caption_buf);
                                if !cap.is_empty() {
                                    tb.caption = Some(cap);
                                }
                                tb.caption_buf.clear();
                                tb.in_caption = false;
                            }
                            "thead" => tb.in_thead = false,
                            "tr" => tb.finish_row(),
                            "th" | "td" => tb.finish_cell(),
                            _ => {}
                        }
                    }
                }

                if is_block_tag(&tag) && !plain_text.is_empty() && !plain_text.ends_with('\n') {
                    plain_text.push('\n');
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => {
                return Err(Diagnostic::xml(&format!("chapter '{}'", href), &err));
            }
        }
    }

    let cleaned_text = normalize_plain_text(&plain_text);
    let mut figure_source = cleaned_text.clone();
    for alt in &alt_texts {
        figure_source.push('\n');
        figure_source.push_str(alt);
    }
    let figure_refs = extract_figure_references(&figure_source);
    let word_count = cleaned_text.split_whitespace().count();
    let head_title = {
        let t = collapse_whitespace(&head_title_buf);
        if t.is_empty() {
            None
        } else {
            Some(t)
        }
    };

    Ok(ParsedSpineDoc {
        headings,
        raw_headings,
        code_blocks,
        tables,
        image_refs,
        figure_refs,
        plain_text: cleaned_text,
        word_count,
        head_title,
        doc_epub_types,
    })
}

fn push_unique_tokens(raw: &str, dest: &mut Vec<String>) {
    for tok in raw.split_whitespace() {
        let lower = tok.to_ascii_lowercase();
        if !lower.is_empty() && !dest.contains(&lower) {
            dest.push(lower);
        }
    }
}

fn handle_img_tag(
    tag: &str,
    e: &BytesStart<'_>,
    chapter_dir: &str,
    image_refs: &mut Vec<String>,
    seen_images: &mut HashSet<String>,
    alt_texts: &mut Vec<String>,
) {
    if tag == "img" {
        if let Some(src) = attr_value(e, "src") {
            let trimmed = src.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("data:") {
                let resolved = resolve_epub_path(chapter_dir, trimmed);
                if seen_images.insert(resolved.clone()) {
                    image_refs.push(resolved);
                }
            }
        }
        if let Some(alt) = attr_value(e, "alt") {
            let cleaned = collapse_whitespace(&alt);
            if !cleaned.is_empty() {
                alt_texts.push(cleaned);
            }
        }
    } else if tag == "image" {
        if let Some(href) = attr_value(e, "href") {
            let trimmed = href.trim();
            if !trimmed.is_empty() && !trimmed.starts_with("data:") {
                let resolved = resolve_epub_path(chapter_dir, trimmed);
                if seen_images.insert(resolved.clone()) {
                    image_refs.push(resolved);
                }
            }
        }
    }
}

fn collect_lang_hints(e: &BytesStart<'_>) -> Vec<String> {
    let mut hints = Vec::new();
    for attr_name in ["class", "data-lang", "data-language", "lang"] {
        if let Some(val) = attr_value(e, attr_name) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                hints.push(trimmed.to_string());
            }
        }
    }
    hints
}

/// Extract deduplicated figure and diagram caption references (e.g., `"Figure 4.2"`, `"Fig. 1.1"`).
pub fn extract_figure_references(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut results = Vec::new();
    let mut seen = HashSet::new();
    let mut i = 0;

    while i < len {
        let at_word_start = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if !at_word_start {
            i += 1;
            continue;
        }

        let (label_prefix, mut cursor) = if matches_ascii_ci(bytes, i, b"figure") {
            ("Figure", i + 6)
        } else if matches_ascii_ci(bytes, i, b"fig") {
            if i + 3 < len && bytes[i + 3] == b'.' {
                ("Fig.", i + 4)
            } else {
                ("Fig", i + 3)
            }
        } else {
            i += 1;
            continue;
        };

        // Must be followed by at least one ASCII whitespace character.
        let ws_start = cursor;
        while cursor < len && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor == ws_start {
            i += 1;
            continue;
        }

        // Capture reference number token (digits, optional appendix letter, dots, hyphens).
        let tok_start = cursor;
        while cursor < len
            && (bytes[cursor].is_ascii_alphanumeric()
                || bytes[cursor] == b'.'
                || bytes[cursor] == b'-')
        {
            cursor += 1;
        }

        let raw_token = &text[tok_start..cursor];
        let cleaned_token = raw_token.trim_end_matches(['.', '-']);

        if is_valid_figure_number(cleaned_token) {
            let formatted = format!("{} {}", label_prefix, cleaned_token);
            if seen.insert(formatted.clone()) {
                results.push(formatted);
            }
            i = cursor;
        } else {
            i += 1;
        }
    }

    results
}

fn matches_ascii_ci(haystack: &[u8], offset: usize, needle: &[u8]) -> bool {
    if offset + needle.len() > haystack.len() {
        return false;
    }
    haystack[offset..offset + needle.len()].eq_ignore_ascii_case(needle)
}

fn is_valid_figure_number(token: &str) -> bool {
    if token.is_empty() || !token.chars().any(|c| c.is_ascii_digit()) {
        return false;
    }
    let bytes = token.as_bytes();
    if bytes[0].is_ascii_digit() {
        return true;
    }
    // Allow appendix numbering like "A.1" or "B-2".
    bytes.len() >= 3
        && bytes[0].is_ascii_uppercase()
        && (bytes[1] == b'.' || bytes[1] == b'-')
        && bytes[2].is_ascii_digit()
}

fn read_zip_text<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    epub_path: &Path,
    entry_name: &str,
) -> Result<String> {
    let mut entry = archive.by_name(entry_name).map_err(|err| match err {
        zip::result::ZipError::FileNotFound => Diagnostic::epub_malformed(
            epub_path,
            format!("expected archive entry '{}' was not found", entry_name),
        ),
        other => Diagnostic::zip(epub_path, &other),
    })?;

    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).map_err(|err| {
        Diagnostic::io(
            &format!("read '{}' inside EPUB", entry_name),
            Some(epub_path),
            &err,
        )
    })?;

    String::from_utf8(bytes).map_err(|_| {
        Diagnostic::epub_malformed(
            epub_path,
            format!("archive entry '{}' is not valid UTF-8 text", entry_name),
        )
    })
}

fn read_zip_text_optional<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entry_name: &str,
) -> Option<String> {
    let mut entry = archive.by_name(entry_name).ok()?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn zip_entry_size<R: Read + Seek>(archive: &mut ZipArchive<R>, entry_name: &str) -> Option<u64> {
    archive.by_name(entry_name).ok().map(|entry| entry.size())
}

fn attr_value(e: &BytesStart<'_>, target_local_name: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if let Ok(key) = std::str::from_utf8(attr.key.local_name().as_ref()) {
            if key.eq_ignore_ascii_case(target_local_name) {
                let raw = String::from_utf8_lossy(attr.value.as_ref());
                return Some(decode_entities(&raw));
            }
        }
    }
    None
}

fn epub_type_attr(e: &BytesStart<'_>) -> Option<String> {
    for attr in e.attributes().flatten() {
        if let Ok(raw_key) = std::str::from_utf8(attr.key.into_inner()) {
            let lower = raw_key.to_ascii_lowercase();
            if lower == "epub:type" || lower.ends_with(":type") {
                let raw = String::from_utf8_lossy(attr.value.as_ref());
                return Some(decode_entities(&raw));
            }
        }
    }
    None
}

fn local_name_string(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn parent_epub_dir(path: &str) -> String {
    match path.rfind('/') {
        Some(idx) => path[..idx].to_string(),
        None => String::new(),
    }
}

fn resolve_epub_path(base_dir: &str, href: &str) -> String {
    let without_fragment = href.split('#').next().unwrap_or(href);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let decoded = percent_decode(without_query);

    let combined = if decoded.starts_with('/') || base_dir.is_empty() {
        decoded
    } else {
        format!("{}/{}", base_dir, decoded)
    };
    normalize_epub_path(&combined)
}

fn normalize_epub_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            normal => parts.push(normal),
        }
    }
    parts.join("/")
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn heading_tag_level(tag: &str) -> Option<u8> {
    match tag {
        "h1" => Some(1),
        "h2" => Some(2),
        "h3" => Some(3),
        "h4" => Some(4),
        "h5" => Some(5),
        "h6" => Some(6),
        _ => None,
    }
}

fn is_block_tag(tag: &str) -> bool {
    matches!(
        tag,
        "p" | "div"
            | "section"
            | "article"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "li"
            | "blockquote"
            | "figure"
            | "figcaption"
            | "tr"
            | "table"
            | "caption"
    )
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::new();
    for word in input.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn normalize_plain_text(input: &str) -> String {
    let mut lines = Vec::new();
    for line in input.lines() {
        let cleaned = collapse_whitespace(line);
        if !cleaned.is_empty() {
            lines.push(cleaned);
        }
    }
    lines.join("\n")
}

fn trim_code_block(input: &str) -> String {
    let normalized = input.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let start = lines.iter().position(|l| !l.trim().is_empty());
    let end = lines.iter().rposition(|l| !l.trim().is_empty());
    match (start, end) {
        (Some(s), Some(e)) if s <= e => lines[s..=e].join("\n"),
        _ => String::new(),
    }
}

fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';') {
            let entity = &after_amp[..semi_idx];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push_str(&decoded);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<String> {
    match entity {
        "amp" => Some("&".to_string()),
        "lt" => Some("<".to_string()),
        "gt" => Some(">".to_string()),
        "quot" => Some("\"".to_string()),
        "apos" => Some("'".to_string()),
        "nbsp" => Some(" ".to_string()),
        "mdash" => Some("-".to_string()),
        "ndash" => Some("-".to_string()),
        "hellip" => Some("...".to_string()),
        "lsquo" | "rsquo" => Some("'".to_string()),
        "ldquo" | "rdquo" => Some("\"".to_string()),
        "times" => Some("x".to_string()),
        "minus" => Some("-".to_string()),
        "copy" => Some("(c)".to_string()),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            let code = u32::from_str_radix(&entity[2..], 16).ok()?;
            char::from_u32(code).map(|c| c.to_string())
        }
        _ if entity.starts_with('#') => {
            let code = entity[1..].parse::<u32>().ok()?;
            char::from_u32(code).map(|c| c.to_string())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_language_detects_class_attributes_heuristics_and_unknown() {
        assert_eq!(
            detect_code_language(&["language-cpp".to_string()], &[], "x = 1;"),
            "cpp"
        );
        assert_eq!(
            detect_code_language(&["lang-python".to_string()], &[], "x = 1"),
            "python"
        );
        assert_eq!(
            detect_code_language(&[], &["brush:cpp; toolbar:false".to_string()], "x = 1;"),
            "cpp"
        );
        assert_eq!(
            detect_code_language(&[], &["brush: python".to_string()], "x = 1"),
            "python"
        );
        assert_eq!(
            detect_code_language(&[], &[], "#include <vector>\nstd::vector<int> v;"),
            "cpp"
        );
        assert_eq!(
            detect_code_language(&[], &[], "def run(items):\n    return len(items)"),
            "python"
        );
        assert_eq!(
            detect_code_language(&[], &[], "alpha beta gamma 42"),
            "unknown"
        );
    }

    #[test]
    fn figure_reference_extractor_finds_standard_patterns_and_ignores_prose() {
        let text = "See Figure 1.1: Pipeline layout. Also check Fig. 4.2, Fig 7, and Figure A.1. \
                    Do not match figure out 2 or configured 3.";
        let refs = extract_figure_references(text);
        assert_eq!(refs, vec!["Figure 1.1", "Fig. 4.2", "Fig 7", "Figure A.1"]);
    }

    #[test]
    fn title_resolution_handles_chapter_number_heading_and_numeric_nav_labels() {
        let headings = vec![
            RawHeading {
                text: "1".to_string(),
                class_attr: "chapter-number".to_string(),
            },
            RawHeading {
                text: "Understanding the Engine and its Layers".to_string(),
                class_attr: String::new(),
            },
        ];

        // Numeric nav label is skipped in favor of heading resolution with "N. Title".
        assert_eq!(
            resolve_item_title(0, Some("1"), &headings, None, true),
            "1. Understanding the Engine and its Layers"
        );

        // Non-numeric nav label without leading number gets prefixed from the numeric heading.
        assert_eq!(
            resolve_item_title(
                0,
                Some("Understanding the Engine and its Layers"),
                &headings,
                None,
                true
            ),
            "1. Understanding the Engine and its Layers"
        );

        // Nav label that already includes the chapter number is not duplicated.
        assert_eq!(
            resolve_item_title(
                0,
                Some("1. Understanding the Engine and its Layers"),
                &headings,
                None,
                true
            ),
            "1. Understanding the Engine and its Layers"
        );

        // Fallback when no nav label and no non-numeric heading exist.
        assert_eq!(resolve_item_title(4, None, &[], None, true), "Chapter 5");
    }

    #[test]
    fn part_divider_heading_matches_numbers_romans_and_words_only() {
        assert!(is_part_divider_heading("Part 1: Basics"));
        assert!(is_part_divider_heading("Part 2"));
        assert!(is_part_divider_heading("Part 2:Something"));
        assert!(is_part_divider_heading("Part 1:Learning from Core Systems"));
        assert!(is_part_divider_heading("Part III - Runtime Systems"));
        assert!(is_part_divider_heading("Part XIV\u{2014}Advanced Topics"));
        assert!(is_part_divider_heading("  part  12.Overview"));
        assert!(is_part_divider_heading("Part One: Getting Started"));
        assert!(!is_part_divider_heading("Part 2a: Addendum"));
        assert!(!is_part_divider_heading("Part : Missing Number"));
        assert!(!is_part_divider_heading("Particle Simulation Basics"));
        assert!(!is_part_divider_heading("Part of the Architecture"));
    }

    #[test]
    fn title_copyright_detection_matches_book_title_rights_and_copyright_isbn() {
        // Exact match with dc:title (case-insensitive, whitespace-normalized)
        assert!(matches_title_or_copyright_page(
            "Modular Runtime Architecture",
            Some("  modular   runtime\narchitecture "),
            "Author Bio and Contributors"
        )
        .is_some());

        // "All rights reserved" in opening ~2000 characters
        assert!(matches_title_or_copyright_page(
            "Modular Runtime Architecture",
            Some("Publication Details"),
            "First published 2026. All rights reserved. No part may be reproduced."
        )
        .is_some());

        // Copyright word/symbol paired with ISBN-13 or ISBN-10
        assert!(matches_title_or_copyright_page(
            "Modular Runtime Architecture",
            Some("Credits"),
            "Copyright 2026 Generic Press. ISBN-13: 978-0-00-000000-0."
        )
        .is_some());
        assert!(matches_title_or_copyright_page(
            "Modular Runtime Architecture",
            Some("Credits"),
            "(c) 2026 Generic Press. ISBN-10: 0-00-000000-X."
        )
        .is_some());
        assert!(matches_title_or_copyright_page(
            "Modular Runtime Architecture",
            Some("Credits"),
            "\u{00A9} 2026 Generic Press 978-0-00-000000-0."
        )
        .is_some());

        // Prose mentioning "copyright" without ISBN or "all rights reserved" is not skipped
        assert!(matches_title_or_copyright_page(
            "Modular Runtime Architecture",
            Some("Chapter 1: Asset Metadata"),
            "This chapter explains how copyright metadata fields are serialized in asset headers."
        )
        .is_none());

        // Boilerplate past the first 2000 characters does not trigger the rule
        let long_opening = "runtime architecture prose ".repeat(100);
        let late_notice = format!("{} All rights reserved.", long_opening);
        assert!(matches_title_or_copyright_page(
            "Modular Runtime Architecture",
            Some("Chapter 2: Licensing Discussion"),
            &late_notice
        )
        .is_none());
    }
}

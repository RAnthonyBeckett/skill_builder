//! Deterministic Phase 4 skill assembly and actionable asset extraction.
//!
//! Turns completed Phase 3 chapter synthesis JSON plus the parsed EPUB structure
//! into focused, domain-scoped AlterLab-style skills:
//! - Normalizes and merges near-identical `domain_tag` values (each chapter belongs to 1 skill)
//! - Writes `output/<book-slug>/book.json` (source filename only, never a full disk path)
//! - Enforces AlterLab gates (`SKILL.md` < 500 lines, `references/` depth <= 1, YAML front matter,
//!   explicit `## Use When` and `## NOT For` sections)
//! - Extracts runnable code blocks into `scripts/` or `templates/` with language-native headers
//! - Copies chapter-referenced images from the EPUB archive into `assets/`
//! - Converts large structured tables and console-variable lists into `data/reference.db`
//! - Writes per-skill `manifest.json` with merged synthesized + code-detected requirements

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::{params, params_from_iter, Connection};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};
use crate::epub::{Chapter, CodeBlock, ParsedBook, TableData};
use crate::pdf_worker::{
    detect_image_dimensions, extract_figure_number_token, is_vector_image_ext,
    normalize_figure_key, PdfFigureSession,
};
use crate::synthesis::{shorten_single_line, slugify, ChapterRequirements, ChapterSynthesis, FrameworkItem, GlossaryItem};
use crate::time_util::utc_timestamp_now;

/// Default minimum row count for extracting an HTML table into `data/reference.db`.
pub const DEFAULT_REFERENCE_TABLE_MIN_ROWS: usize = 15;

/// Strict upper bound on `SKILL.md` line count enforced by AlterLab gates.
pub const MAX_SKILL_MD_LINES: usize = 500;

/// Target character ceiling for `SKILL.md` front-matter and router descriptions.
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 300;

/// Target ceiling used by the assembler to keep `SKILL.md` safely below 500 lines.
const TARGET_SKILL_MD_LINES: usize = 460;

/// Input pairing one parsed EPUB chapter with its validated Phase 3 synthesis JSON.
#[derive(Debug, Clone)]
pub struct ChapterAssemblyInput<'a> {
    pub chapter: &'a Chapter,
    pub chapter_ordinal: usize,
    pub synthesis: ChapterSynthesis,
}

/// Summary metadata for one assembled skill directory.
#[derive(Debug, Clone)]
pub struct AssembledSkillInfo {
    pub skill_slug: String,
    pub skill_dir: PathBuf,
    pub description: String,
    pub chapter_titles: Vec<String>,
    pub use_when: Vec<String>,
    pub not_for: Vec<String>,
    pub framework_names: Vec<String>,
    pub script_files: Vec<String>,
    pub template_files: Vec<String>,
    pub asset_files: Vec<String>,
    pub data_files: Vec<String>,
    pub reference_files: Vec<String>,
}

/// Complete output produced by deterministic book assembly.
#[derive(Debug, Clone)]
pub struct AssemblyOutcome {
    pub book_dir: PathBuf,
    pub book_manifest_path: PathBuf,
    pub skills: Vec<AssembledSkillInfo>,
}

/// Book-level metadata manifest written to `output/<book-slug>/book.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BookManifest {
    pub title: String,
    pub book_slug: String,
    pub authors: Vec<String>,
    pub source_filename: String,
    pub language: Option<String>,
    pub chapter_to_skill: Vec<ChapterSkillMapping>,
    pub skills: Vec<String>,
    pub skipped_items: Vec<BookSkippedItem>,
    pub tool_version: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Mapping from one book chapter to the focused skill that owns it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChapterSkillMapping {
    pub spine_index: usize,
    pub chapter_ordinal: usize,
    pub chapter_title: String,
    pub domain_tag: String,
    pub skill_slug: String,
}

/// Record of a non-chapter spine item skipped during EPUB parsing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BookSkippedItem {
    pub spine_index: usize,
    pub title: String,
    pub href: String,
    pub reason: String,
    pub word_count: usize,
}

/// Per-skill manifest written to `<skill-dir>/manifest.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillManifest {
    pub skill: String,
    pub book_title: String,
    pub book_slug: String,
    pub tool_version: String,
    pub source_chapters: Vec<ManifestChapterRef>,
    pub requirements: ChapterRequirements,
    pub files: SkillManifestFiles,
}

/// Reference to one source chapter contributing to a skill.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManifestChapterRef {
    pub spine_index: usize,
    pub chapter_ordinal: usize,
    pub title: String,
}

/// Relative file inventory stored inside `manifest.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SkillManifestFiles {
    pub skill_md: String,
    pub references: Vec<String>,
    pub scripts: Vec<String>,
    pub templates: Vec<String>,
    pub assets: Vec<String>,
    pub data: Vec<String>,
    pub evals: String,
}

/// A grouped cluster of chapters that assemble into one focused skill.
#[derive(Debug, Clone)]
pub struct SkillGroup {
    pub skill_slug: String,
    pub chapter_indices: Vec<usize>,
}

struct ExtractedCodeAsset {
    relative_path: String,
    is_script: bool,
    language: String,
    purpose: String,
    chapter_title: String,
}

struct ExtractedImageAsset {
    relative_path: String,
    alt_label: String,
}

#[derive(Debug, Clone, Copy)]
struct EpubImageQuality {
    longer_side: Option<u32>,
    is_vector: bool,
}

impl EpubImageQuality {
    fn meets_threshold(self, min_figure_px: u32) -> bool {
        if self.is_vector {
            return true;
        }
        match self.longer_side {
            Some(px) => px >= min_figure_px,
            None => false,
        }
    }
}

struct PreparedSkillAssets {
    skill_dir: PathBuf,
    data_files: Vec<String>,
    ref_db_tables: Vec<ReferenceDbTableInfo>,
    code_assets: Vec<ExtractedCodeAsset>,
    image_assets: Vec<ExtractedImageAsset>,
    epub_image_qualities: HashMap<String, EpubImageQuality>,
}

struct ReferenceDbTableInfo {
    table_name: String,
    caption: String,
    chapter_ordinal: usize,
    chapter_title: String,
    row_count: usize,
    columns: Vec<String>,
}

struct ExtractedReferenceTable {
    caption: String,
    chapter_ordinal: usize,
    chapter_title: String,
    source_kind: &'static str,
    headers: Vec<String>,
    rows: Vec<Vec<String>>,
}

/// Normalize a synthesized `domain_tag` to a lowercase portable skill slug.
pub fn normalize_domain_tag(raw: &str) -> String {
    let slug = slugify(raw, "general");
    // Avoid colliding with the per-chapter JSON directory `output/<book-slug>/chapters/`.
    if slug == "chapters" {
        "chapters-skill".to_string()
    } else {
        slug
    }
}

/// Group chapters deterministically by normalized `domain_tag`, merging near-identical tags.
///
/// Every input chapter belongs to exactly one [`SkillGroup`].
pub fn group_chapters_into_skills(domain_tags: &[String]) -> Vec<SkillGroup> {
    struct RawCluster {
        normalized_tags: Vec<String>,
        chapter_indices: Vec<usize>,
    }

    let mut clusters: Vec<RawCluster> = Vec::new();

    for (idx, raw_tag) in domain_tags.iter().enumerate() {
        let norm = normalize_domain_tag(raw_tag);
        let matching_cluster = clusters.iter().position(|cluster| {
            cluster
                .normalized_tags
                .iter()
                .any(|existing| are_tags_near_identical(existing, &norm))
        });

        match matching_cluster {
            Some(c_idx) => {
                clusters[c_idx].normalized_tags.push(norm);
                clusters[c_idx].chapter_indices.push(idx);
            }
            None => {
                clusters.push(RawCluster {
                    normalized_tags: vec![norm],
                    chapter_indices: vec![idx],
                });
            }
        }
    }

    let mut used_slugs: HashSet<String> = HashSet::new();
    let mut groups = Vec::with_capacity(clusters.len());

    for cluster in clusters {
        let preferred = pick_cluster_slug(&cluster.normalized_tags);
        let unique = make_unique_slug(&preferred, &mut used_slugs);
        groups.push(SkillGroup {
            skill_slug: unique,
            chapter_indices: cluster.chapter_indices,
        });
    }

    groups
}

/// Determine whether two normalized domain slugs are near-identical and should merge.
pub fn are_tags_near_identical(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }

    // Never merge tags that differ in embedded numbers (for example "ch1" vs "ch2" or "v1" vs "v2").
    let digits_a = extract_digit_tokens(a);
    let digits_b = extract_digit_tokens(b);
    if digits_a != digits_b {
        return false;
    }

    let tokens_a = canonical_tag_tokens(a);
    let tokens_b = canonical_tag_tokens(b);
    if !tokens_a.is_empty() && tokens_a == tokens_b {
        return true;
    }

    let set_a: BTreeSet<&str> = tokens_a.iter().map(String::as_str).collect();
    let set_b: BTreeSet<&str> = tokens_b.iter().map(String::as_str).collect();
    if !set_a.is_empty() && set_a == set_b {
        return true;
    }

    if set_a.len() >= 2 && set_b.len() >= 2 {
        let inter = set_a.intersection(&set_b).count();
        let union = set_a.union(&set_b).count();
        if union > 0 && inter * 4 >= union * 3 {
            return true;
        }
    }

    let joined_a = tokens_a.join("-");
    let joined_b = tokens_b.join("-");
    let min_len = joined_a.len().min(joined_b.len());
    if min_len >= 6 && joined_a.as_bytes().first() == joined_b.as_bytes().first() {
        let dist = levenshtein_distance(&joined_a, &joined_b);
        if dist <= 1 || (min_len >= 10 && dist <= 2) {
            return true;
        }
    }

    false
}

fn extract_digit_tokens(slug: &str) -> Vec<String> {
    let mut digits = Vec::new();
    let mut current = String::new();
    for ch in slug.chars() {
        if ch.is_ascii_digit() {
            current.push(ch);
        } else if !current.is_empty() {
            digits.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        digits.push(current);
    }
    digits
}

fn canonical_tag_tokens(slug: &str) -> Vec<String> {
    const STOP_WORDS: &[&str] = &["and", "or", "of", "the", "for", "in", "to", "with", "a", "an"];
    let mut tokens = Vec::new();
    for part in slug.split('-').filter(|p| !p.is_empty()) {
        if STOP_WORDS.contains(&part) {
            continue;
        }
        tokens.push(singularize_token(part));
    }
    if tokens.is_empty() {
        slug.split('-')
            .filter(|p| !p.is_empty())
            .map(singularize_token)
            .collect()
    } else {
        tokens
    }
}

fn singularize_token(token: &str) -> String {
    if token.len() > 4 && token.ends_with("ies") {
        format!("{}y", &token[..token.len() - 3])
    } else if token.len() > 4
        && (token.ends_with("ches")
            || token.ends_with("shes")
            || token.ends_with("xes")
            || token.ends_with("zes")
            || token.ends_with("ses"))
    {
        token[..token.len() - 2].to_string()
    } else if token.len() > 3
        && token.ends_with('s')
        && !token.ends_with("ss")
        && !token.ends_with("us")
        && !token.ends_with("is")
    {
        token[..token.len() - 1].to_string()
    } else {
        token.to_string()
    }
}

fn levenshtein_distance(a: &str, b: &str) -> usize {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let n = b_bytes.len();
    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];

    for (i, &ac) in a_bytes.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_bytes.iter().enumerate() {
            let cost = if ac == bc { 0 } else { 1 };
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            curr[j + 1] = del.min(ins).min(sub);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[n]
}

fn pick_cluster_slug(tags: &[String]) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut first_seen: HashMap<&str, usize> = HashMap::new();
    for (pos, tag) in tags.iter().enumerate() {
        *counts.entry(tag.as_str()).or_insert(0) += 1;
        first_seen.entry(tag.as_str()).or_insert(pos);
    }

    let mut best_tag = tags.first().map(String::as_str).unwrap_or("general");
    let mut best_key = (0usize, 0usize, 0usize);
    for (tag, count) in counts {
        let pos = *first_seen.get(tag).unwrap_or(&usize::MAX);
        // Prefer highest frequency, then shorter slug, then earlier appearance.
        let candidate = (count, usize::MAX - tag.len(), usize::MAX - pos);
        if candidate > best_key {
            best_key = candidate;
            best_tag = tag;
        }
    }
    best_tag.to_string()
}

fn make_unique_slug(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut suffix = 2usize;
    loop {
        let candidate = format!("{}-{}", base, suffix);
        if used.insert(candidate.clone()) {
            return candidate;
        }
        suffix += 1;
    }
}

/// Deterministically assemble all domain-scoped skills and `book.json` for a completed book
/// in EPUB-only mode (no companion PDF worker requests).
pub fn assemble_book_skills(
    book: &ParsedBook,
    epub_path: &Path,
    output_dir: &Path,
    book_slug: &str,
    chapters: &[ChapterAssemblyInput<'_>],
    reference_table_min_rows: usize,
) -> Result<AssemblyOutcome> {
    let book_dir = output_dir.join(book_slug);
    fs::create_dir_all(&book_dir)
        .map_err(|err| Diagnostic::io("create book output directory", Some(&book_dir), &err))?;

    let epub_file =
        File::open(epub_path).map_err(|err| Diagnostic::io("open EPUB archive", Some(epub_path), &err))?;
    let mut epub_archive = ZipArchive::new(epub_file).map_err(|err| Diagnostic::zip(epub_path, &err))?;

    let domain_tags: Vec<String> = chapters
        .iter()
        .map(|c| c.synthesis.domain_tag.clone())
        .collect();
    let groups = group_chapters_into_skills(&domain_tags);

    let mut chapter_to_skill_by_idx: HashMap<usize, String> = HashMap::new();
    let mut assembled_skills = Vec::with_capacity(groups.len());

    for group in &groups {
        let group_inputs: Vec<&ChapterAssemblyInput<'_>> = group
            .chapter_indices
            .iter()
            .map(|&idx| &chapters[idx])
            .collect();

        for &idx in &group.chapter_indices {
            chapter_to_skill_by_idx.insert(idx, group.skill_slug.clone());
        }

        let prepared = prepare_skill_assets(
            &book_dir,
            &group.skill_slug,
            &group_inputs,
            &mut epub_archive,
            reference_table_min_rows,
        )?;
        let info = finalize_single_skill(
            book,
            book_slug,
            &group.skill_slug,
            &group_inputs,
            prepared,
        )?;
        assembled_skills.push(info);
    }

    finalize_book_manifest(
        book,
        epub_path,
        book_dir,
        book_slug,
        chapters,
        &chapter_to_skill_by_idx,
        assembled_skills,
    )
}

/// Assemble all domain-scoped skills and `book.json`, always extracting native EPUB images
/// first and optionally requesting missing or small figures from a local companion PDF worker.
#[allow(clippy::too_many_arguments)]
pub async fn assemble_book_skills_with_pdf<W: Write>(
    book: &ParsedBook,
    epub_path: &Path,
    output_dir: &Path,
    book_slug: &str,
    chapters: &[ChapterAssemblyInput<'_>],
    reference_table_min_rows: usize,
    mut pdf_session: Option<&mut PdfFigureSession>,
    out: &mut W,
) -> Result<AssemblyOutcome> {
    let book_dir = output_dir.join(book_slug);
    fs::create_dir_all(&book_dir)
        .map_err(|err| Diagnostic::io("create book output directory", Some(&book_dir), &err))?;

    let epub_file =
        File::open(epub_path).map_err(|err| Diagnostic::io("open EPUB archive", Some(epub_path), &err))?;
    let mut epub_archive = ZipArchive::new(epub_file).map_err(|err| Diagnostic::zip(epub_path, &err))?;

    let domain_tags: Vec<String> = chapters
        .iter()
        .map(|c| c.synthesis.domain_tag.clone())
        .collect();
    let groups = group_chapters_into_skills(&domain_tags);

    let mut chapter_to_skill_by_idx: HashMap<usize, String> = HashMap::new();
    let mut assembled_skills = Vec::with_capacity(groups.len());

    for group in &groups {
        let group_inputs: Vec<&ChapterAssemblyInput<'_>> = group
            .chapter_indices
            .iter()
            .map(|&idx| &chapters[idx])
            .collect();

        for &idx in &group.chapter_indices {
            chapter_to_skill_by_idx.insert(idx, group.skill_slug.clone());
        }

        let mut prepared = prepare_skill_assets(
            &book_dir,
            &group.skill_slug,
            &group_inputs,
            &mut epub_archive,
            reference_table_min_rows,
        )?;

        if let Some(session) = pdf_session.as_deref_mut() {
            if session.is_active() {
                augment_skill_figures_from_pdf(
                    &prepared.skill_dir,
                    &group.skill_slug,
                    &group_inputs,
                    &prepared.epub_image_qualities,
                    &mut prepared.image_assets,
                    session,
                    out,
                )
                .await?;
            }
        }

        let info = finalize_single_skill(
            book,
            book_slug,
            &group.skill_slug,
            &group_inputs,
            prepared,
        )?;
        assembled_skills.push(info);
    }

    finalize_book_manifest(
        book,
        epub_path,
        book_dir,
        book_slug,
        chapters,
        &chapter_to_skill_by_idx,
        assembled_skills,
    )
}

fn finalize_book_manifest(
    book: &ParsedBook,
    epub_path: &Path,
    book_dir: PathBuf,
    book_slug: &str,
    chapters: &[ChapterAssemblyInput<'_>],
    chapter_to_skill_by_idx: &HashMap<usize, String>,
    assembled_skills: Vec<AssembledSkillInfo>,
) -> Result<AssemblyOutcome> {
    let chapter_to_skill: Vec<ChapterSkillMapping> = chapters
        .iter()
        .enumerate()
        .map(|(idx, input)| {
            let skill_slug = chapter_to_skill_by_idx
                .get(&idx)
                .cloned()
                .unwrap_or_else(|| normalize_domain_tag(&input.synthesis.domain_tag));
            ChapterSkillMapping {
                spine_index: input.chapter.spine_index,
                chapter_ordinal: input.chapter_ordinal,
                chapter_title: to_ascii_safe(&input.chapter.title),
                domain_tag: to_ascii_safe(&input.synthesis.domain_tag),
                skill_slug,
            }
        })
        .collect();

    let source_filename = epub_path
        .file_name()
        .and_then(|s| s.to_str())
        .map(to_ascii_safe)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "book.epub".to_string());

    let skipped_items: Vec<BookSkippedItem> = book
        .skipped_items
        .iter()
        .map(|item| BookSkippedItem {
            spine_index: item.spine_index,
            title: to_ascii_safe(&item.title),
            href: to_ascii_safe(&item.href),
            reason: to_ascii_safe(&item.reason),
            word_count: item.word_count,
        })
        .collect();

    let now = utc_timestamp_now();
    let book_manifest_path = book_dir.join("book.json");
    let created_at = read_existing_created_at(&book_manifest_path).unwrap_or_else(|| now.clone());

    let book_manifest = BookManifest {
        title: to_ascii_safe(&book.title),
        book_slug: book_slug.to_string(),
        authors: book.creators.iter().map(|a| to_ascii_safe(a)).collect(),
        source_filename,
        language: book.language.as_deref().map(to_ascii_safe),
        chapter_to_skill,
        skills: assembled_skills
            .iter()
            .map(|s| s.skill_slug.clone())
            .collect(),
        skipped_items,
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        created_at,
        updated_at: now,
    };

    let mut manifest_json = serde_json::to_string_pretty(&book_manifest).map_err(|err| {
        Diagnostic::invalid_input(
            "Could not serialize book.json metadata manifest.",
            "book.json records the chapter-to-skill map and skipped items for downstream tools.",
            "Check the book metadata fields and retry the build.",
        )
        .with_detail(err.to_string())
    })?;
    manifest_json.push('\n');
    fs::write(&book_manifest_path, manifest_json)
        .map_err(|err| Diagnostic::io("write book.json manifest", Some(&book_manifest_path), &err))?;

    Ok(AssemblyOutcome {
        book_dir,
        book_manifest_path,
        skills: assembled_skills,
    })
}

fn read_existing_created_at(book_manifest_path: &Path) -> Option<String> {
    let raw = fs::read_to_string(book_manifest_path).ok()?;
    let existing: BookManifest = serde_json::from_str(&raw).ok()?;
    if existing.created_at.trim().is_empty() {
        None
    } else {
        Some(existing.created_at)
    }
}

fn prepare_skill_assets(
    book_dir: &Path,
    skill_slug: &str,
    inputs: &[&ChapterAssemblyInput<'_>],
    epub_archive: &mut ZipArchive<File>,
    reference_table_min_rows: usize,
) -> Result<PreparedSkillAssets> {
    let skill_dir = book_dir.join(skill_slug);
    fs::create_dir_all(&skill_dir)
        .map_err(|err| Diagnostic::io("create skill output directory", Some(&skill_dir), &err))?;

    // 1. Collect and write structured reference tables / console-variable lists to data/reference.db.
    let (ref_tables, cvar_block_keys) =
        collect_reference_tables(inputs, reference_table_min_rows);
    let mut data_files = Vec::new();
    let ref_db_tables = if !ref_tables.is_empty() {
        let info = write_reference_db(&skill_dir, &ref_tables)?;
        data_files.push("data/reference.db".to_string());
        info
    } else {
        Vec::new()
    };

    // 2. Extract code blocks into scripts/ or templates/ with language-native comment headers.
    let code_assets = extract_code_assets(&skill_dir, inputs, &cvar_block_keys)?;

    // 3. Always copy usable chapter-referenced images natively from the EPUB archive first.
    let (image_assets, epub_image_qualities) =
        extract_image_assets(&skill_dir, inputs, epub_archive)?;

    Ok(PreparedSkillAssets {
        skill_dir,
        data_files,
        ref_db_tables,
        code_assets,
        image_assets,
        epub_image_qualities,
    })
}

fn finalize_single_skill(
    book: &ParsedBook,
    book_slug: &str,
    skill_slug: &str,
    inputs: &[&ChapterAssemblyInput<'_>],
    prepared: PreparedSkillAssets,
) -> Result<AssembledSkillInfo> {
    let PreparedSkillAssets {
        skill_dir,
        data_files,
        ref_db_tables,
        code_assets,
        image_assets,
        ..
    } = prepared;

    let script_files: Vec<String> = code_assets
        .iter()
        .filter(|a| a.is_script)
        .map(|a| a.relative_path.clone())
        .collect();
    let template_files: Vec<String> = code_assets
        .iter()
        .filter(|a| !a.is_script)
        .map(|a| a.relative_path.clone())
        .collect();
    let asset_files: Vec<String> = image_assets
        .iter()
        .map(|a| a.relative_path.clone())
        .collect();

    // 4. Aggregate deduplicated knowledge fields across the skill's chapters.
    let chapter_titles: Vec<String> = inputs
        .iter()
        .map(|i| to_ascii_safe(&i.chapter.title))
        .collect();
    let summaries: Vec<(String, String)> = inputs
        .iter()
        .map(|i| {
            (
                to_ascii_safe(&i.chapter.title),
                to_ascii_safe(i.synthesis.summary.trim()),
            )
        })
        .collect();
    let use_when = dedup_clean_strings(
        inputs
            .iter()
            .flat_map(|i| i.synthesis.use_when.iter().map(String::as_str)),
    );
    let not_for = dedup_clean_strings(
        inputs
            .iter()
            .flat_map(|i| i.synthesis.not_for.iter().map(String::as_str)),
    );
    let decision_rules = dedup_clean_strings(
        inputs
            .iter()
            .flat_map(|i| i.synthesis.decision_rules.iter().map(String::as_str)),
    );
    let anti_patterns = dedup_clean_strings(
        inputs
            .iter()
            .flat_map(|i| i.synthesis.anti_patterns.iter().map(String::as_str)),
    );
    let frameworks = dedup_frameworks(inputs);
    let glossary = dedup_glossary(inputs);

    let description = build_skill_description(skill_slug, &summaries);

    // 5. Render SKILL.md and any flat references/*.md files while enforcing < 500 lines.
    let (skill_md_content, reference_files) = render_skill_markdown_and_references(
        &skill_dir,
        skill_slug,
        &to_ascii_safe(&book.title),
        &description,
        &summaries,
        &use_when,
        &not_for,
        &frameworks,
        &decision_rules,
        &anti_patterns,
        &glossary,
        &code_assets,
        &image_assets,
        &ref_db_tables,
    )?;

    let skill_md_path = skill_dir.join("SKILL.md");
    fs::write(&skill_md_path, &skill_md_content)
        .map_err(|err| Diagnostic::io("write SKILL.md", Some(&skill_md_path), &err))?;

    // 6. Merge synthesized + deterministic code-detected requirements and write manifest.json.
    let requirements = build_skill_requirements(inputs, !data_files.is_empty());
    let manifest = SkillManifest {
        skill: skill_slug.to_string(),
        book_title: to_ascii_safe(&book.title),
        book_slug: book_slug.to_string(),
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        source_chapters: inputs
            .iter()
            .map(|i| ManifestChapterRef {
                spine_index: i.chapter.spine_index,
                chapter_ordinal: i.chapter_ordinal,
                title: to_ascii_safe(&i.chapter.title),
            })
            .collect(),
        requirements,
        files: SkillManifestFiles {
            skill_md: "SKILL.md".to_string(),
            references: reference_files.clone(),
            scripts: script_files.clone(),
            templates: template_files.clone(),
            assets: asset_files.clone(),
            data: data_files.clone(),
            evals: "evals/evals.json".to_string(),
        },
    };

    let manifest_path = skill_dir.join("manifest.json");
    let mut manifest_json = serde_json::to_string_pretty(&manifest).map_err(|err| {
        Diagnostic::invalid_input(
            format!("Could not serialize manifest.json for skill '{}'.", skill_slug),
            "Each skill requires a valid manifest.json listing its requirements and extracted files.",
            "Check the skill metadata and retry the build.",
        )
        .with_detail(err.to_string())
    })?;
    manifest_json.push('\n');
    fs::write(&manifest_path, manifest_json)
        .map_err(|err| Diagnostic::io("write skill manifest.json", Some(&manifest_path), &err))?;

    let framework_names: Vec<String> = frameworks.iter().map(|f| f.name.clone()).collect();

    Ok(AssembledSkillInfo {
        skill_slug: skill_slug.to_string(),
        skill_dir,
        description,
        chapter_titles,
        use_when,
        not_for,
        framework_names,
        script_files,
        template_files,
        asset_files,
        data_files,
        reference_files,
    })
}

fn build_skill_description(skill_slug: &str, summaries: &[(String, String)]) -> String {
    let clean = dedupe_description_sentences(
        summaries.iter().map(|(_, s)| s.as_str()),
        MAX_SKILL_DESCRIPTION_CHARS,
    );
    if clean.is_empty() {
        format!("Focused domain guidance for {}.", humanize_slug(skill_slug))
    } else {
        clean
    }
}

/// Deduplicate sentences across one or more summary strings (case- and whitespace-insensitive),
/// keeping first-seen order and capping the description on a sentence boundary within `max_chars`.
pub fn dedupe_description_sentences<'a>(
    sources: impl IntoIterator<Item = &'a str>,
    max_chars: usize,
) -> String {
    let mut unique: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for src in sources {
        for sentence in split_ascii_sentences(src) {
            let key = normalize_sentence_key(&sentence);
            if key.is_empty() {
                continue;
            }
            if seen.insert(key) {
                unique.push(sentence);
            }
        }
    }

    if unique.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    for sentence in unique {
        if out.is_empty() {
            if sentence.chars().count() <= max_chars {
                out = sentence;
            } else {
                out = truncate_at_word_boundary(&sentence, max_chars);
                break;
            }
        } else {
            let needs_period = !out
                .trim_end_matches(['"', '\'', ')', ']'])
                .ends_with(['.', '!', '?']);
            let sep_len = if needs_period { 2 } else { 1 };
            if out.chars().count() + sep_len + sentence.chars().count() <= max_chars {
                if needs_period {
                    out.push('.');
                }
                out.push(' ');
                out.push_str(&sentence);
            } else {
                break;
            }
        }
    }

    out
}

fn split_ascii_sentences(raw: &str) -> Vec<String> {
    let cleaned = to_ascii_safe(raw)
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ");
    if cleaned.is_empty() {
        return Vec::new();
    }

    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let mut sentences = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < len {
        if matches!(bytes[i], b'.' | b'!' | b'?') {
            let mut end = i + 1;
            while end < len && matches!(bytes[end], b'.' | b'!' | b'?') {
                end += 1;
            }
            while end < len && matches!(bytes[end], b'"' | b'\'' | b')' | b']') {
                end += 1;
            }

            let at_end = end == len;
            let followed_by_space = !at_end && bytes[end] == b' ';

            if at_end || (followed_by_space && !is_non_splitting_abbreviation(&cleaned, i, end)) {
                let piece = cleaned[start..end].trim();
                if !piece.is_empty() {
                    sentences.push(piece.to_string());
                }
                i = end;
                while i < len && bytes[i] == b' ' {
                    i += 1;
                }
                start = i;
                continue;
            }
            i = end;
        } else {
            i += 1;
        }
    }

    if start < len {
        let tail = cleaned[start..].trim();
        if !tail.is_empty() {
            sentences.push(tail.to_string());
        }
    }

    sentences
}

fn is_non_splitting_abbreviation(text: &str, punct_idx: usize, end_idx: usize) -> bool {
    let bytes = text.as_bytes();
    if bytes[punct_idx] != b'.' || end_idx != punct_idx + 1 {
        return false;
    }

    let mut tok_start = punct_idx;
    while tok_start > 0 && bytes[tok_start - 1] != b' ' {
        tok_start -= 1;
    }
    let token = text[tok_start..punct_idx].trim_start_matches(['(', '[', '"', '\'']);
    let lower = token.to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "e.g"
            | "i.e"
            | "fig"
            | "figs"
            | "vs"
            | "dr"
            | "mr"
            | "mrs"
            | "ms"
            | "st"
            | "no"
            | "ch"
            | "sec"
            | "vol"
            | "pp"
            | "al"
    ) {
        return true;
    }

    if lower == "etc" {
        let mut next = end_idx;
        while next < bytes.len() && bytes[next] == b' ' {
            next += 1;
        }
        if next < bytes.len() && bytes[next].is_ascii_lowercase() {
            return true;
        }
    }

    false
}

fn normalize_sentence_key(sentence: &str) -> String {
    const EDGE_CHARS: [char; 8] = [' ', '"', '\'', '.', '!', '?', ';', ':'];
    sentence
        .split_whitespace()
        .collect::<Vec<&str>>()
        .join(" ")
        .to_ascii_lowercase()
        .trim_matches(EDGE_CHARS)
        .to_string()
}

fn truncate_at_word_boundary(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let limit = max_chars - 3;
    let prefix: String = text.chars().take(limit).collect();
    let cut = match prefix.rfind(' ') {
        Some(space_idx) if space_idx * 2 >= limit => &prefix[..space_idx],
        _ => prefix.as_str(),
    };
    let clean = cut.trim_end_matches([' ', ',', ';', ':', '-', '.']);
    if clean.is_empty() {
        format!("{}...", prefix.trim_end())
    } else {
        format!("{}...", clean)
    }
}

fn humanize_slug(slug: &str) -> String {
    slug.split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

fn dedup_clean_strings<'a>(items: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw in items {
        let cleaned = to_ascii_safe(raw).split_whitespace().collect::<Vec<&str>>().join(" ");
        if cleaned.is_empty() {
            continue;
        }
        let key = cleaned.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(cleaned);
        }
    }
    out
}

fn dedup_frameworks(inputs: &[&ChapterAssemblyInput<'_>]) -> Vec<FrameworkItem> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for input in inputs {
        for fw in &input.synthesis.frameworks {
            let name = to_ascii_safe(fw.name.trim());
            let description = to_ascii_safe(fw.description.trim());
            if name.is_empty() && description.is_empty() {
                continue;
            }
            let key = format!("{}|{}", name.to_ascii_lowercase(), description.to_ascii_lowercase());
            if seen.insert(key) {
                out.push(FrameworkItem { name, description });
            }
        }
    }
    out
}

fn dedup_glossary(inputs: &[&ChapterAssemblyInput<'_>]) -> Vec<GlossaryItem> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for input in inputs {
        for item in &input.synthesis.glossary {
            let term = to_ascii_safe(item.term.trim());
            let definition = to_ascii_safe(item.definition.trim());
            if term.is_empty() && definition.is_empty() {
                continue;
            }
            let key = term.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(GlossaryItem { term, definition });
            }
        }
    }
    out
}

// ============================================================================
// Structured Reference Table & Console-Variable DB (`data/reference.db`)
// ============================================================================

fn collect_reference_tables(
    inputs: &[&ChapterAssemblyInput<'_>],
    min_rows: usize,
) -> (Vec<ExtractedReferenceTable>, HashSet<(usize, usize)>) {
    let mut extracted = Vec::new();
    let mut cvar_blocks = HashSet::new();

    for input in inputs {
        let ch_title = to_ascii_safe(&input.chapter.title);
        for (t_idx, table) in input.chapter.tables.iter().enumerate() {
            if should_extract_html_table(table, min_rows) {
                let caption = table
                    .caption
                    .as_deref()
                    .map(to_ascii_safe)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| {
                        format!("Chapter {} Table {}", input.chapter_ordinal, t_idx + 1)
                    });
                extracted.push(ExtractedReferenceTable {
                    caption,
                    chapter_ordinal: input.chapter_ordinal,
                    chapter_title: ch_title.clone(),
                    source_kind: "html_table",
                    headers: table.headers.iter().map(|h| to_ascii_safe(h)).collect(),
                    rows: table
                        .rows
                        .iter()
                        .map(|r| r.iter().map(|c| to_ascii_safe(c)).collect())
                        .collect(),
                });
            }
        }

        for (b_idx, block) in input.chapter.code_blocks.iter().enumerate() {
            if let Some(rows) = extract_cvar_or_kv_rows(&block.code, min_rows) {
                cvar_blocks.insert((input.chapter.spine_index, b_idx));
                let has_notes = rows.iter().any(|r| !r[2].is_empty());
                let (headers, normalized_rows) = if has_notes {
                    (
                        vec!["name".to_string(), "value".to_string(), "notes".to_string()],
                        rows,
                    )
                } else {
                    (
                        vec!["name".to_string(), "value".to_string()],
                        rows.into_iter().map(|r| vec![r[0].clone(), r[1].clone()]).collect(),
                    )
                };
                extracted.push(ExtractedReferenceTable {
                    caption: format!(
                        "Chapter {} Reference Settings Block {}",
                        input.chapter_ordinal,
                        b_idx + 1
                    ),
                    chapter_ordinal: input.chapter_ordinal,
                    chapter_title: ch_title.clone(),
                    source_kind: "settings_list",
                    headers,
                    rows: normalized_rows,
                });
            }
        }
    }

    (extracted, cvar_blocks)
}

fn should_extract_html_table(table: &TableData, min_rows: usize) -> bool {
    if table.rows.is_empty() {
        return false;
    }
    if table.rows.len() >= min_rows {
        return true;
    }
    // Also promote structured console-variable / key-value tables with >= 5 rows.
    if table.rows.len() >= 5 {
        let setting_like = table
            .rows
            .iter()
            .filter(|row| {
                row.first()
                    .map(|cell| is_dotted_setting_key(cell.trim()) || parse_kv_pair(cell.trim()).is_some())
                    .unwrap_or(false)
            })
            .count();
        if setting_like * 5 >= table.rows.len() * 3 {
            return true;
        }
    }
    false
}

fn extract_cvar_or_kv_rows(code: &str, min_rows: usize) -> Option<Vec<Vec<String>>> {
    let mut non_comment_lines = 0usize;
    let mut parsed_rows: Vec<Vec<String>> = Vec::new();

    for raw_line in code.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed.starts_with(';')
            || trimmed.starts_with("//")
            || (trimmed.starts_with('[') && trimmed.ends_with(']'))
        {
            continue;
        }
        non_comment_lines += 1;
        if let Some((name, val, note)) = parse_setting_line(trimmed) {
            parsed_rows.push(vec![
                to_ascii_safe(&name),
                to_ascii_safe(&val),
                to_ascii_safe(&note),
            ]);
        }
    }

    if parsed_rows.is_empty() {
        return None;
    }

    let meets_row_floor = parsed_rows.len() >= min_rows;
    let dense_cvar_list =
        parsed_rows.len() >= 8 && parsed_rows.len() * 5 >= non_comment_lines * 4;
    if meets_row_floor || dense_cvar_list {
        Some(parsed_rows)
    } else {
        None
    }
}

fn parse_setting_line(line: &str) -> Option<(String, String, String)> {
    // Reject obvious code statements with braces or semicolons at end.
    if line.ends_with('{') || line.ends_with('}') || line.ends_with(';') || line.ends_with(':') {
        return None;
    }

    let (body, note) = split_inline_comment(line);
    let body = body.trim();
    if body.is_empty() {
        return None;
    }

    if let Some((k, v)) = parse_kv_pair(body) {
        return Some((k, v, note));
    }

    // Space-separated console variable style: e.g. "r.Something 1" or "net.MaxRate 60000"
    let mut parts = body.split_whitespace();
    let key = parts.next()?;
    if !is_dotted_setting_key(key) {
        return None;
    }
    let rest: Vec<&str> = parts.collect();
    if rest.is_empty() || rest.len() > 4 {
        return None;
    }
    let value = rest.join(" ");
    if value.contains('(') || value.contains(')') {
        return None;
    }
    Some((key.to_string(), value, note))
}

fn split_inline_comment(line: &str) -> (&str, String) {
    for marker in [" //", " #", " ;"] {
        if let Some(idx) = line.find(marker) {
            let body = &line[..idx];
            let note = line[idx + marker.len()..].trim().to_string();
            return (body, note);
        }
    }
    (line, String::new())
}

fn parse_kv_pair(body: &str) -> Option<(String, String)> {
    let eq_idx = body.find('=')?;
    if eq_idx == 0 {
        return None;
    }
    let bytes = body.as_bytes();
    if eq_idx + 1 < bytes.len() && matches!(bytes[eq_idx + 1], b'=' | b'>') {
        return None;
    }
    if matches!(
        bytes[eq_idx - 1],
        b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'~' | b'='
    ) {
        return None;
    }
    let key = body[..eq_idx].trim();
    let val = body[eq_idx + 1..].trim();
    if key.is_empty() || val.is_empty() || key.contains(char::is_whitespace) {
        return None;
    }
    if !key.chars().next()?.is_ascii_alphabetic() {
        return None;
    }
    if !key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | ':'))
    {
        return None;
    }
    Some((key.to_string(), val.to_string()))
}

fn is_dotted_setting_key(token: &str) -> bool {
    if !token.contains('.') || token.starts_with('.') || token.ends_with('.') {
        return false;
    }
    let mut parts = token.split('.');
    let first = match parts.next() {
        Some(p) if !p.is_empty() && p.chars().next().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) => p,
        _ => return false,
    };
    let _ = first;
    let mut seg_count = 1usize;
    for seg in parts {
        if seg.is_empty() || !seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return false;
        }
        seg_count += 1;
    }
    seg_count >= 2 && token.len() <= 80
}

fn write_reference_db(
    skill_dir: &Path,
    tables: &[ExtractedReferenceTable],
) -> Result<Vec<ReferenceDbTableInfo>> {
    let data_dir = skill_dir.join("data");
    fs::create_dir_all(&data_dir)
        .map_err(|err| Diagnostic::io("create skill data directory", Some(&data_dir), &err))?;

    let db_path = data_dir.join("reference.db");
    // Remove stale DB and any sidecars so assembly stays deterministic and self-contained.
    for suffix in ["", "-wal", "-shm"] {
        let candidate = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        if candidate.exists() {
            let _ = fs::remove_file(&candidate);
        }
    }

    let mut conn = Connection::open(&db_path)
        .map_err(|err| Diagnostic::sqlite("create reference.db", Some(&db_path), &err))?;

    conn.execute_batch(
        "PRAGMA journal_mode = DELETE;
         CREATE TABLE _sources (
             table_name TEXT PRIMARY KEY,
             chapter_ordinal INTEGER NOT NULL,
             chapter_title TEXT NOT NULL,
             caption TEXT NOT NULL,
             source_kind TEXT NOT NULL,
             row_count INTEGER NOT NULL
         );",
    )
    .map_err(|err| Diagnostic::sqlite("initialize reference.db schema", Some(&db_path), &err))?;

    let tx = conn
        .transaction()
        .map_err(|err| Diagnostic::sqlite("start reference.db transaction", Some(&db_path), &err))?;

    let mut used_table_names: HashSet<String> = HashSet::new();
    used_table_names.insert("_sources".to_string());
    let mut table_infos = Vec::with_capacity(tables.len());

    for (idx, table) in tables.iter().enumerate() {
        let base_name = sanitize_sql_identifier(
            &table.caption,
            &format!("ref_table_{}", idx + 1),
        );
        let table_name = make_unique_sql_ident(&base_name, &mut used_table_names);

        let max_cols = table
            .rows
            .iter()
            .map(|r| r.len())
            .max()
            .unwrap_or(0)
            .max(table.headers.len())
            .max(1);

        let mut used_cols: HashSet<String> = HashSet::new();
        let mut columns = Vec::with_capacity(max_cols);
        for c_idx in 0..max_cols {
            let raw_header = table
                .headers
                .get(c_idx)
                .map(String::as_str)
                .unwrap_or("");
            let base_col = sanitize_sql_identifier(raw_header, &format!("col_{}", c_idx + 1));
            let col_name = make_unique_sql_ident(&base_col, &mut used_cols);
            columns.push(col_name);
        }

        let col_defs = columns
            .iter()
            .map(|c| format!("\"{}\" TEXT NOT NULL", c))
            .collect::<Vec<String>>()
            .join(", ");
        let create_sql = format!("CREATE TABLE \"{}\" ({});", table_name, col_defs);
        tx.execute(&create_sql, [])
            .map_err(|err| Diagnostic::sqlite("create reference table", Some(&db_path), &err))?;

        let placeholders = (0..columns.len())
            .map(|_| "?")
            .collect::<Vec<&str>>()
            .join(", ");
        let col_list = columns
            .iter()
            .map(|c| format!("\"{}\"", c))
            .collect::<Vec<String>>()
            .join(", ");
        let insert_sql = format!(
            "INSERT INTO \"{}\" ({}) VALUES ({});",
            table_name, col_list, placeholders
        );

        {
            let mut stmt = tx
                .prepare(&insert_sql)
                .map_err(|err| Diagnostic::sqlite("prepare reference row insert", Some(&db_path), &err))?;
            for row in &table.rows {
                let mut padded = Vec::with_capacity(columns.len());
                for c_idx in 0..columns.len() {
                    if c_idx + 1 == columns.len() && row.len() > columns.len() {
                        padded.push(row[c_idx..].join(" | "));
                    } else {
                        padded.push(row.get(c_idx).cloned().unwrap_or_default());
                    }
                }
                stmt.execute(params_from_iter(padded.iter()))
                    .map_err(|err| Diagnostic::sqlite("insert reference row", Some(&db_path), &err))?;
            }
        }

        tx.execute(
            "INSERT INTO _sources (table_name, chapter_ordinal, chapter_title, caption, source_kind, row_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                table_name,
                i64::try_from(table.chapter_ordinal).unwrap_or(0),
                table.chapter_title,
                table.caption,
                table.source_kind,
                i64::try_from(table.rows.len()).unwrap_or(0),
            ],
        )
        .map_err(|err| Diagnostic::sqlite("insert _sources metadata row", Some(&db_path), &err))?;

        table_infos.push(ReferenceDbTableInfo {
            table_name,
            caption: table.caption.clone(),
            chapter_ordinal: table.chapter_ordinal,
            chapter_title: table.chapter_title.clone(),
            row_count: table.rows.len(),
            columns,
        });
    }

    tx.commit()
        .map_err(|err| Diagnostic::sqlite("commit reference.db", Some(&db_path), &err))?;

    Ok(table_infos)
}

fn sanitize_sql_identifier(raw: &str, fallback: &str) -> String {
    let ascii = to_ascii_safe(raw).to_ascii_lowercase();
    let mut out = String::with_capacity(ascii.len().min(48));
    let mut prev_underscore = true;
    for ch in ascii.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_underscore = false;
        } else if !prev_underscore {
            out.push('_');
            prev_underscore = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('_').to_string();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let candidate = if trimmed
        .chars()
        .next()
        .map(|c| c.is_ascii_alphabetic())
        .unwrap_or(false)
    {
        trimmed
    } else {
        format!("t_{}", trimmed)
    };
    if candidate.starts_with("sqlite_")
        || matches!(
            candidate.as_str(),
            "select" | "table" | "index" | "order" | "group" | "from" | "where" | "values" | "insert"
        )
    {
        format!("ref_{}", candidate)
    } else {
        candidate
    }
}

fn make_unique_sql_ident(base: &str, used: &mut HashSet<String>) -> String {
    if used.insert(base.to_string()) {
        return base.to_string();
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{}_{}", base, n);
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

// ============================================================================
// Code Block Extraction (`scripts/` and `templates/`)
// ============================================================================

fn extract_code_assets(
    skill_dir: &Path,
    inputs: &[&ChapterAssemblyInput<'_>],
    cvar_blocks: &HashSet<(usize, usize)>,
) -> Result<Vec<ExtractedCodeAsset>> {
    let mut extracted = Vec::new();
    let mut used_script_names: HashSet<String> = HashSet::new();
    let mut used_template_names: HashSet<String> = HashSet::new();

    for input in inputs {
        let mut handled_indices: HashSet<usize> = HashSet::new();
        let chapter_title = to_ascii_safe(&input.chapter.title);

        // 1. Honor synthesized `scripts[]` metadata first.
        for script_meta in &input.synthesis.scripts {
            let idx = script_meta.code_block_index;
            let Some(block) = input.chapter.code_blocks.get(idx) else {
                continue;
            };
            if !handled_indices.insert(idx) {
                continue;
            }
            if block.code.trim().is_empty() {
                continue;
            }

            let lang = resolve_effective_language(&script_meta.language, &block.language);
            let purpose = {
                let p = to_ascii_safe(script_meta.purpose.trim());
                if p.is_empty() {
                    format!("Code example {} from {}", idx + 1, chapter_title)
                } else {
                    p
                }
            };
            let is_script = classify_as_script(
                &lang,
                &block.code,
                Some(&script_meta.suggested_filename),
                &purpose,
            );
            let used_set = if is_script {
                &mut used_script_names
            } else {
                &mut used_template_names
            };
            let fallback_stem = format!("ch{:02}_snippet_{}", input.chapter_ordinal, idx + 1);
            let filename = build_clean_code_filename(
                Some(&script_meta.suggested_filename),
                &fallback_stem,
                &lang,
                used_set,
            );
            let subdir = if is_script { "scripts" } else { "templates" };
            let target_dir = skill_dir.join(subdir);
            fs::create_dir_all(&target_dir)
                .map_err(|err| Diagnostic::io("create code asset directory", Some(&target_dir), &err))?;

            let content = format_code_with_header(&lang, &chapter_title, &purpose, &block.code);
            let disk_path = target_dir.join(&filename);
            fs::write(&disk_path, content)
                .map_err(|err| Diagnostic::io("write extracted code asset", Some(&disk_path), &err))?;

            extracted.push(ExtractedCodeAsset {
                relative_path: format!("{}/{}", subdir, filename),
                is_script,
                language: lang,
                purpose,
                chapter_title: chapter_title.clone(),
            });
        }

        // 2. Also extract any remaining substantive code blocks with a detected language.
        for (idx, block) in input.chapter.code_blocks.iter().enumerate() {
            if handled_indices.contains(&idx)
                || cvar_blocks.contains(&(input.chapter.spine_index, idx))
            {
                continue;
            }
            let non_empty_lines = block.code.lines().filter(|l| !l.trim().is_empty()).count();
            if non_empty_lines < 2 || block.language.eq_ignore_ascii_case("unknown") {
                continue;
            }

            let lang = normalize_lang_key(&block.language);
            let purpose = format!("Extracted {} listing from {}", lang, chapter_title);
            let is_script = classify_as_script(&lang, &block.code, None, &purpose);
            let used_set = if is_script {
                &mut used_script_names
            } else {
                &mut used_template_names
            };
            let fallback_stem = format!("ch{:02}_listing_{}", input.chapter_ordinal, idx + 1);
            let filename = build_clean_code_filename(None, &fallback_stem, &lang, used_set);
            let subdir = if is_script { "scripts" } else { "templates" };
            let target_dir = skill_dir.join(subdir);
            fs::create_dir_all(&target_dir)
                .map_err(|err| Diagnostic::io("create code asset directory", Some(&target_dir), &err))?;

            let content = format_code_with_header(&lang, &chapter_title, &purpose, &block.code);
            let disk_path = target_dir.join(&filename);
            fs::write(&disk_path, content)
                .map_err(|err| Diagnostic::io("write extracted code asset", Some(&disk_path), &err))?;

            extracted.push(ExtractedCodeAsset {
                relative_path: format!("{}/{}", subdir, filename),
                is_script,
                language: lang,
                purpose,
                chapter_title: chapter_title.clone(),
            });
        }
    }

    Ok(extracted)
}

fn resolve_effective_language(meta_lang: &str, detected_lang: &str) -> String {
    let m = normalize_lang_key(meta_lang);
    if !m.is_empty() && m != "unknown" {
        return m;
    }
    let d = normalize_lang_key(detected_lang);
    if !d.is_empty() {
        d
    } else {
        "unknown".to_string()
    }
}

fn normalize_lang_key(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "c++" | "cxx" | "cc" | "hpp" => "cpp".to_string(),
        "py" | "python3" => "python".to_string(),
        "rs" => "rust".to_string(),
        "js" => "javascript".to_string(),
        "ts" => "typescript".to_string(),
        "sh" | "shell" | "zsh" => "bash".to_string(),
        "c#" | "cs" => "csharp".to_string(),
        "yml" => "yaml".to_string(),
        "cfg" | "conf" => "ini".to_string(),
        other => other.to_string(),
    }
}

fn classify_as_script(
    lang: &str,
    code: &str,
    suggested_filename: Option<&str>,
    purpose: &str,
) -> bool {
    let lower_name = suggested_filename.unwrap_or("").to_ascii_lowercase();
    let lower_purpose = purpose.to_ascii_lowercase();

    // Header / config / shader / markup files are always templates.
    if matches!(
        lang,
        "ini" | "yaml" | "json" | "xml" | "html" | "css" | "hlsl" | "glsl" | "wgsl" | "cmake"
    ) {
        return false;
    }
    if lower_name.ends_with(".h")
        || lower_name.ends_with(".hpp")
        || lower_name.ends_with(".hh")
        || lower_name.ends_with(".hxx")
        || lower_name.ends_with(".ush")
        || lower_name.ends_with(".usf")
    {
        return false;
    }
    if lower_purpose.contains("template")
        || lower_purpose.contains("boilerplate")
        || lower_purpose.contains("skeleton")
        || lower_purpose.contains("header")
    {
        return false;
    }

    // Shell/console commands and scripts with shebangs are runnable scripts.
    if matches!(lang, "bash" | "console" | "powershell" | "bat" | "cmd" | "sql")
        || code.trim_start().starts_with("#!")
    {
        return true;
    }

    // Explicit entry points across compiled and interpreted languages.
    if code.contains("if __name__ ==")
        || code.contains("def main(")
        || code.contains("int main(")
        || code.contains("fn main(")
        || code.contains("func main(")
        || code.contains("static void Main(")
        || code.contains("public static void main(")
    {
        return true;
    }

    // Python / JS / TS / Ruby / Lua standalone scripts with executable logic or harness purpose.
    if matches!(lang, "python" | "javascript" | "typescript" | "ruby" | "lua")
        && (lower_purpose.contains("script")
            || lower_purpose.contains("harness")
            || lower_purpose.contains("verify")
            || lower_purpose.contains("cli")
            || lower_purpose.contains("tool")
            || lower_purpose.contains("automate")
            || code.contains("print(")
            || code.contains("console.log("))
    {
        return true;
    }

    false
}

fn default_extension_for_language(lang: &str) -> &'static str {
    match lang {
        "cpp" => "cpp",
        "c" => "c",
        "python" => "py",
        "rust" => "rs",
        "javascript" => "js",
        "typescript" => "ts",
        "bash" | "console" => "sh",
        "powershell" => "ps1",
        "bat" | "cmd" => "bat",
        "csharp" => "cs",
        "java" => "java",
        "go" => "go",
        "sql" => "sql",
        "json" => "jsonc",
        "ini" => "ini",
        "yaml" => "yaml",
        "xml" => "xml",
        "html" => "html",
        "css" => "css",
        "ruby" => "rb",
        "lua" => "lua",
        "glsl" => "glsl",
        "hlsl" => "hlsl",
        "wgsl" => "wgsl",
        "cmake" => "cmake",
        _ => "txt",
    }
}

fn is_compatible_extension(lang: &str, ext: &str) -> bool {
    match lang {
        "cpp" => matches!(ext, "cpp" | "cc" | "cxx" | "hpp" | "h" | "hh" | "hxx"),
        "c" => matches!(ext, "c" | "h"),
        "python" => matches!(ext, "py"),
        "rust" => matches!(ext, "rs"),
        "javascript" => matches!(ext, "js" | "mjs" | "cjs" | "jsx"),
        "typescript" => matches!(ext, "ts" | "mts" | "tsx"),
        "bash" | "console" => matches!(ext, "sh" | "bash" | "zsh" | "ps1" | "bat" | "cmd" | "txt"),
        "csharp" => matches!(ext, "cs"),
        "java" => matches!(ext, "java"),
        "go" => matches!(ext, "go"),
        "sql" => matches!(ext, "sql"),
        "json" => matches!(ext, "json" | "jsonc"),
        "ini" => matches!(ext, "ini" | "cfg" | "conf"),
        "yaml" => matches!(ext, "yaml" | "yml"),
        "xml" => matches!(ext, "xml"),
        "html" => matches!(ext, "html" | "xhtml" | "htm"),
        "css" => matches!(ext, "css"),
        "ruby" => matches!(ext, "rb"),
        "lua" => matches!(ext, "lua"),
        "glsl" => matches!(ext, "glsl" | "vert" | "frag" | "comp" | "geom"),
        "hlsl" => matches!(ext, "hlsl" | "fx" | "usf" | "ush"),
        "wgsl" => matches!(ext, "wgsl"),
        "cmake" => matches!(ext, "cmake" | "txt"),
        _ => !ext.is_empty() && ext.len() <= 8 && ext.bytes().all(|b| b.is_ascii_alphanumeric()),
    }
}

fn build_clean_code_filename(
    suggested: Option<&str>,
    fallback_stem: &str,
    lang: &str,
    used_lower: &mut HashSet<String>,
) -> String {
    let raw_base = suggested
        .and_then(|s| s.rsplit(['/', '\\']).next())
        .map(str::trim)
        .unwrap_or("");

    let (raw_stem, raw_ext) = if let Some((s, e)) = raw_base.rsplit_once('.') {
        (s, Some(e.to_ascii_lowercase()))
    } else {
        (raw_base, None)
    };

    let stem = sanitize_filename_stem(raw_stem, fallback_stem);
    let ext = match raw_ext.as_deref() {
        Some(e) if is_compatible_extension(lang, e) => e.to_string(),
        _ => default_extension_for_language(lang).to_string(),
    };

    make_unique_filename(&stem, &ext, used_lower)
}

fn sanitize_filename_stem(raw: &str, fallback: &str) -> String {
    let ascii = to_ascii_safe(raw).to_ascii_lowercase();
    let mut out = String::with_capacity(ascii.len().min(56));
    let mut prev_sep = true;
    for ch in ascii.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_sep = false;
        } else if (ch == '_' || ch == '-') && !prev_sep {
            out.push(ch);
            prev_sep = true;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
        if out.len() >= 56 {
            break;
        }
    }
    let trimmed = out.trim_matches(|c| c == '_' || c == '-').to_string();
    let stem = if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed
    };

    // Guard against reserved filenames on Windows.
    if matches!(
        stem.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    ) {
        format!("{}_file", stem)
    } else {
        stem
    }
}

fn make_unique_filename(stem: &str, ext: &str, used_lower: &mut HashSet<String>) -> String {
    let first = format!("{}.{}", stem, ext);
    if used_lower.insert(first.to_ascii_lowercase()) {
        return first;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{}_{}.{}", stem, n, ext);
        if used_lower.insert(candidate.to_ascii_lowercase()) {
            return candidate;
        }
        n += 1;
    }
}

/// Format an extracted code block with a comment header naming the source chapter and purpose
/// using the target language's native comment syntax.
pub fn format_code_with_header(
    lang: &str,
    chapter_title: &str,
    purpose: &str,
    code: &str,
) -> String {
    let clean_chapter = shorten_single_line(chapter_title, 160);
    let clean_purpose = shorten_single_line(purpose, 200);
    let header_block = match lang {
        "cpp" | "c" | "csharp" | "java" | "javascript" | "typescript" | "rust" | "go"
        | "hlsl" | "glsl" | "wgsl" | "json" => format!(
            "// Source chapter: {}\n// Purpose: {}\n",
            clean_chapter, clean_purpose
        ),
        "sql" | "lua" => format!(
            "-- Source chapter: {}\n-- Purpose: {}\n",
            clean_chapter, clean_purpose
        ),
        "ini" => format!(
            "; Source chapter: {}\n; Purpose: {}\n",
            clean_chapter, clean_purpose
        ),
        "html" | "xml" => format!(
            "<!-- Source chapter: {} | Purpose: {} -->\n",
            clean_chapter, clean_purpose
        ),
        "css" => format!(
            "/* Source chapter: {} | Purpose: {} */\n",
            clean_chapter, clean_purpose
        ),
        "bat" | "cmd" => format!(
            "REM Source chapter: {}\nREM Purpose: {}\n",
            clean_chapter, clean_purpose
        ),
        _ => format!(
            "# Source chapter: {}\n# Purpose: {}\n",
            clean_chapter, clean_purpose
        ),
    };

    let normalized_code = code.replace("\r\n", "\n");
    let mut out = String::with_capacity(header_block.len() + normalized_code.len() + 2);
    if normalized_code.starts_with("#!") {
        if let Some((shebang, rest)) = normalized_code.split_once('\n') {
            out.push_str(shebang);
            out.push('\n');
            out.push_str(&header_block);
            out.push('\n');
            out.push_str(rest);
        } else {
            out.push_str(&normalized_code);
            out.push('\n');
            out.push_str(&header_block);
        }
    } else {
        out.push_str(&header_block);
        out.push('\n');
        out.push_str(&normalized_code);
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

// ============================================================================
// Image Asset Extraction (`assets/`)
// ============================================================================

fn extract_image_assets(
    skill_dir: &Path,
    inputs: &[&ChapterAssemblyInput<'_>],
    epub_archive: &mut ZipArchive<File>,
) -> Result<(Vec<ExtractedImageAsset>, HashMap<String, EpubImageQuality>)> {
    let mut extracted = Vec::new();
    let mut qualities: HashMap<String, EpubImageQuality> = HashMap::new();
    let mut seen_archive_paths: HashSet<String> = HashSet::new();
    let mut used_filenames: HashSet<String> = HashSet::new();

    for input in inputs {
        for archive_path in &input.chapter.image_refs {
            if !seen_archive_paths.insert(archive_path.clone()) {
                continue;
            }
            let bytes = match read_zip_bytes_optional(epub_archive, archive_path) {
                Some(b) if !b.is_empty() => b,
                _ => continue,
            };

            let assets_dir = skill_dir.join("assets");
            fs::create_dir_all(&assets_dir)
                .map_err(|err| Diagnostic::io("create skill assets directory", Some(&assets_dir), &err))?;

            let raw_name = archive_path.rsplit('/').next().unwrap_or("figure.png");
            let (raw_stem, raw_ext) = match raw_name.rsplit_once('.') {
                Some((s, e)) => (s, e.to_ascii_lowercase()),
                None => (raw_name, "png".to_string()),
            };
            let ext = if raw_ext.is_empty()
                || raw_ext.len() > 8
                || !raw_ext.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                "png".to_string()
            } else {
                raw_ext
            };
            let stem = sanitize_filename_stem(raw_stem, "figure");
            let filename = make_unique_filename(&stem, &ext, &mut used_filenames);
            let disk_path = assets_dir.join(&filename);
            fs::write(&disk_path, &bytes)
                .map_err(|err| Diagnostic::io("write extracted image asset", Some(&disk_path), &err))?;

            let is_vector = is_vector_image_ext(&ext);
            let longer_side = detect_image_dimensions(&bytes).map(|(w, h)| w.max(h));
            qualities.insert(
                archive_path.clone(),
                EpubImageQuality {
                    longer_side,
                    is_vector,
                },
            );

            let alt_label = humanize_slug(&stem.replace('_', "-"));
            extracted.push(ExtractedImageAsset {
                relative_path: format!("assets/{}", filename),
                alt_label,
            });
        }
    }

    Ok((extracted, qualities))
}

async fn augment_skill_figures_from_pdf<W: Write>(
    skill_dir: &Path,
    skill_slug: &str,
    inputs: &[&ChapterAssemblyInput<'_>],
    epub_image_qualities: &HashMap<String, EpubImageQuality>,
    image_assets: &mut Vec<ExtractedImageAsset>,
    pdf_session: &mut PdfFigureSession,
    out: &mut W,
) -> Result<()> {
    let needed = collect_figures_needing_pdf(
        inputs,
        epub_image_qualities,
        pdf_session.min_figure_px(),
    );
    if needed.is_empty() {
        return Ok(());
    }

    let assets_dir = skill_dir.join("assets");
    for fig_query in needed {
        if !pdf_session.is_active() {
            break;
        }
        if let Some(extracted) = pdf_session
            .request_figure(skill_slug, &fig_query, &assets_dir, out)
            .await?
        {
            let alt_label = match extracted.page {
                Some(page) => format!("{} (PDF page {})", to_ascii_safe(&fig_query), page),
                None => format!("{} (PDF)", to_ascii_safe(&fig_query)),
            };
            if let Some(existing) = image_assets
                .iter_mut()
                .find(|a| a.relative_path == extracted.relative_path)
            {
                existing.alt_label = alt_label;
            } else {
                image_assets.push(ExtractedImageAsset {
                    relative_path: extracted.relative_path,
                    alt_label,
                });
            }
        }
    }

    Ok(())
}

fn collect_figures_needing_pdf(
    inputs: &[&ChapterAssemblyInput<'_>],
    epub_image_qualities: &HashMap<String, EpubImageQuality>,
    min_figure_px: u32,
) -> Vec<String> {
    let mut needed = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();

    for input in inputs {
        let ch_images: Vec<(&str, EpubImageQuality)> = input
            .chapter
            .image_refs
            .iter()
            .filter_map(|p| epub_image_qualities.get(p).copied().map(|q| (p.as_str(), q)))
            .collect();

        for (fig_idx, fig_ref) in input.chapter.figure_refs.iter().enumerate() {
            let key = normalize_figure_key(fig_ref);
            if key.is_empty() || !seen_keys.insert(key) {
                continue;
            }

            let fig_token = extract_figure_number_token(fig_ref);
            let matched_quality = fig_token
                .as_deref()
                .and_then(|tok| {
                    ch_images
                        .iter()
                        .find(|(path, _)| archive_path_matches_figure_token(path, tok))
                        .map(|(_, q)| *q)
                })
                .or_else(|| ch_images.get(fig_idx).map(|(_, q)| *q));

            let satisfied = matched_quality
                .map(|q| q.meets_threshold(min_figure_px))
                .unwrap_or(false);
            if !satisfied {
                needed.push(fig_ref.clone());
            }
        }
    }

    needed
}

fn archive_path_matches_figure_token(archive_path: &str, token: &str) -> bool {
    let filename = archive_path
        .rsplit('/')
        .next()
        .unwrap_or(archive_path)
        .to_ascii_lowercase();
    let stem = filename
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&filename);

    let variants = [
        token.to_string(),
        token.replace('.', "_"),
        token.replace('.', "-"),
    ];
    for needle in variants {
        if needle.is_empty() {
            continue;
        }
        let mut offset = 0usize;
        while let Some(rel) = stem[offset..].find(&needle) {
            let idx = offset + rel;
            let end = idx + needle.len();
            let prev_ok = idx == 0 || !stem.as_bytes()[idx - 1].is_ascii_digit();
            let next_ok = end == stem.len() || !stem.as_bytes()[end].is_ascii_digit();
            if prev_ok && next_ok {
                return true;
            }
            offset = idx + needle.len();
        }
    }
    false
}

fn read_zip_bytes_optional(archive: &mut ZipArchive<File>, entry_name: &str) -> Option<Vec<u8>> {
    let mut entry = archive.by_name(entry_name).ok()?;
    let mut buf = Vec::new();
    entry.read_to_end(&mut buf).ok()?;
    Some(buf)
}

// ============================================================================
// Deterministic Requirements Detection (`manifest.json`)
// ============================================================================

fn build_skill_requirements(
    inputs: &[&ChapterAssemblyInput<'_>],
    has_reference_db: bool,
) -> ChapterRequirements {
    let mut sdks: BTreeSet<String> = BTreeSet::new();
    let mut engine_versions: BTreeSet<String> = BTreeSet::new();
    let mut databases: BTreeSet<String> = BTreeSet::new();

    // (a) Synthesized requirements from Phase 3 JSON (optional).
    for input in inputs {
        for item in &input.synthesis.requirements.sdks {
            let clean = to_ascii_safe(item.trim());
            if !clean.is_empty() {
                sdks.insert(clean);
            }
        }
        for item in &input.synthesis.requirements.engine_versions {
            let clean = to_ascii_safe(item.trim());
            if !clean.is_empty() {
                engine_versions.insert(clean);
            }
        }
        for item in &input.synthesis.requirements.databases {
            let clean = to_ascii_safe(item.trim());
            if !clean.is_empty() {
                databases.insert(clean);
            }
        }

        // (b) Deterministic detection from extracted code blocks.
        for block in &input.chapter.code_blocks {
            detect_requirements_from_code(block, &mut sdks, &mut engine_versions, &mut databases);
        }
    }

    if has_reference_db {
        databases.insert("SQLite".to_string());
    }

    ChapterRequirements {
        sdks: sdks.into_iter().collect(),
        engine_versions: engine_versions.into_iter().collect(),
        databases: databases.into_iter().collect(),
    }
}

fn detect_requirements_from_code(
    block: &CodeBlock,
    sdks: &mut BTreeSet<String>,
    engine_versions: &mut BTreeSet<String>,
    databases: &mut BTreeSet<String>,
) {
    let lang = normalize_lang_key(&block.language);
    let code = &block.code;

    match lang.as_str() {
        "cpp" => {
            sdks.insert("C++ toolchain".to_string());
        }
        "c" => {
            sdks.insert("C toolchain".to_string());
        }
        "python" => {
            sdks.insert("Python 3".to_string());
        }
        "rust" => {
            sdks.insert("Rust toolchain".to_string());
        }
        "csharp" => {
            sdks.insert(".NET SDK".to_string());
        }
        "java" => {
            sdks.insert("JDK".to_string());
        }
        "go" => {
            sdks.insert("Go toolchain".to_string());
        }
        "javascript" | "typescript" => {
            sdks.insert("Node.js".to_string());
        }
        "cmake" => {
            sdks.insert("CMake".to_string());
        }
        "sql" => {
            databases.insert("SQL database".to_string());
        }
        _ => {}
    }

    for raw_line in code.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        // C / C++ #include headers
        if let Some(rest) = line.strip_prefix("#include") {
            let header = rest
                .trim()
                .trim_matches(|c| c == '<' || c == '>' || c == '"');
            detect_from_c_include(header, sdks, databases);
        }

        // Shader version directives (e.g. `#version 450`)
        if let Some(rest) = line.strip_prefix("#version ") {
            let ver = rest.split_whitespace().next().unwrap_or("");
            if !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit()) {
                engine_versions.insert(format!("GLSL {}", ver));
            }
        }

        // Compiler standard flags (e.g. `-std=c++20`)
        if let Some(idx) = line.find("-std=") {
            let flag_val: String = line[idx + 5..]
                .chars()
                .take_while(|c| !c.is_whitespace() && *c != '"' && *c != '\'')
                .collect();
            if !flag_val.is_empty() {
                engine_versions.insert(flag_val);
            }
        }

        // Python imports
        if lang == "python" {
            if let Some(rest) = line.strip_prefix("import ") {
                for part in rest.split(',') {
                    let mod_name = part
                        .trim()
                        .split(|c: char| c.is_whitespace() || c == '.')
                        .next()
                        .unwrap_or("");
                    detect_from_python_import(mod_name, sdks, databases);
                }
            } else if let Some(rest) = line.strip_prefix("from ") {
                let mod_name = rest
                    .trim()
                    .split(|c: char| c.is_whitespace() || c == '.')
                    .next()
                    .unwrap_or("");
                detect_from_python_import(mod_name, sdks, databases);
            }
        }

        // Rust `use` statements
        if lang == "rust" {
            if let Some(rest) = line.strip_prefix("use ") {
                let crate_name = rest
                    .trim()
                    .split("::")
                    .next()
                    .unwrap_or("")
                    .trim_end_matches(';');
                detect_from_rust_crate(crate_name, sdks, databases);
            }
        }

        // C# `using` directives
        if lang == "csharp" {
            if let Some(rest) = line.strip_prefix("using ") {
                let ns = rest.trim().trim_end_matches(';');
                if ns.contains("Sqlite") {
                    databases.insert("SQLite".to_string());
                } else if ns.contains("SqlClient") {
                    databases.insert("SQL Server".to_string());
                } else if ns.starts_with("Npgsql") {
                    databases.insert("PostgreSQL".to_string());
                }
            }
        }

        // JS/TS imports / requires
        if lang == "javascript" || lang == "typescript" {
            if let Some(pkg) = extract_js_module_specifier(line) {
                detect_from_js_package(&pkg, sdks, databases);
            }
        }

        // Console / shell command names
        if matches!(lang.as_str(), "bash" | "console" | "powershell" | "bat" | "cmd") {
            let cleaned = line
                .trim_start_matches('$')
                .trim_start_matches('>')
                .trim_start();
            for segment in cleaned.split("&&").flat_map(|s| s.split('|')) {
                let cmd = segment.split_whitespace().next().unwrap_or("");
                detect_from_command_name(cmd, sdks, databases);
            }
        }
    }
}

fn detect_from_c_include(
    header: &str,
    sdks: &mut BTreeSet<String>,
    databases: &mut BTreeSet<String>,
) {
    if header.is_empty() {
        return;
    }
    let lower = header.to_ascii_lowercase();
    if lower.starts_with("vulkan/") || lower == "vulkan.h" {
        sdks.insert("Vulkan SDK".to_string());
    } else if lower.starts_with("gl/") || lower.starts_with("glad/") || lower.starts_with("glfw/") {
        sdks.insert("OpenGL".to_string());
    } else if lower.starts_with("sdl") {
        sdks.insert("SDL".to_string());
    } else if lower.starts_with("boost/") {
        sdks.insert("Boost".to_string());
    } else if lower.starts_with("eigen/") {
        sdks.insert("Eigen".to_string());
    } else if lower.starts_with("opencv2/") {
        sdks.insert("OpenCV".to_string());
    } else if lower.starts_with("cuda") {
        sdks.insert("CUDA Toolkit".to_string());
    } else if lower == "d3d12.h" || lower == "d3d11.h" {
        sdks.insert("DirectX SDK".to_string());
    } else if lower == "sqlite3.h" {
        databases.insert("SQLite".to_string());
    } else if lower == "libpq-fe.h" {
        databases.insert("PostgreSQL".to_string());
    } else if lower.starts_with("mysql") {
        databases.insert("MySQL".to_string());
    } else if let Some((prefix, _)) = header.split_once('/') {
        let clean_prefix = to_ascii_safe(prefix);
        if !clean_prefix.is_empty()
            && !matches!(clean_prefix.to_ascii_lowercase().as_str(), "sys" | "bits" | "arpa" | "netinet")
        {
            sdks.insert(format!("{} headers", clean_prefix));
        }
    }
}

fn detect_from_python_import(
    mod_name: &str,
    sdks: &mut BTreeSet<String>,
    databases: &mut BTreeSet<String>,
) {
    match mod_name {
        "sqlite3" => {
            databases.insert("SQLite".to_string());
        }
        "psycopg2" | "psycopg" | "asyncpg" => {
            databases.insert("PostgreSQL".to_string());
        }
        "pymysql" | "mysql" => {
            databases.insert("MySQL".to_string());
        }
        "pymongo" => {
            databases.insert("MongoDB".to_string());
        }
        "redis" => {
            databases.insert("Redis".to_string());
        }
        "duckdb" => {
            databases.insert("DuckDB".to_string());
        }
        "numpy" | "scipy" | "pandas" | "torch" | "tensorflow" | "sklearn" | "matplotlib"
        | "cv2" | "fastapi" | "flask" | "django" | "requests" | "aiohttp" | "pydantic"
        | "pytest" | "sqlalchemy" => {
            sdks.insert(format!("python:{}", mod_name));
        }
        _ => {}
    }
}

fn detect_from_rust_crate(
    crate_name: &str,
    sdks: &mut BTreeSet<String>,
    databases: &mut BTreeSet<String>,
) {
    match crate_name {
        "rusqlite" => {
            databases.insert("SQLite".to_string());
            sdks.insert("rust:rusqlite".to_string());
        }
        "sqlx" => {
            databases.insert("SQL database".to_string());
            sdks.insert("rust:sqlx".to_string());
        }
        "tokio" | "serde" | "serde_json" | "reqwest" | "axum" | "actix_web" | "clap" | "wgpu" => {
            sdks.insert(format!("rust:{}", crate_name));
        }
        _ => {}
    }
}

fn extract_js_module_specifier(line: &str) -> Option<String> {
    if let Some(idx) = line.find(" from ") {
        let rest = line[idx + 6..].trim().trim_end_matches(';').trim();
        if rest.len() >= 2
            && ((rest.starts_with('\'') && rest.ends_with('\''))
                || (rest.starts_with('"') && rest.ends_with('"')))
        {
            return Some(rest[1..rest.len() - 1].to_string());
        }
    }
    if let Some(idx) = line.find("require(") {
        let rest = &line[idx + 8..];
        let end = rest.find(')')?;
        let inner = rest[..end].trim();
        if inner.len() >= 2
            && ((inner.starts_with('\'') && inner.ends_with('\''))
                || (inner.starts_with('"') && inner.ends_with('"')))
        {
            return Some(inner[1..inner.len() - 1].to_string());
        }
    }
    None
}

fn detect_from_js_package(
    pkg: &str,
    sdks: &mut BTreeSet<String>,
    databases: &mut BTreeSet<String>,
) {
    if pkg.starts_with('.') || pkg.starts_with('/') {
        return;
    }
    match pkg {
        "pg" => {
            databases.insert("PostgreSQL".to_string());
        }
        "mysql2" | "mysql" => {
            databases.insert("MySQL".to_string());
        }
        "mongodb" | "mongoose" => {
            databases.insert("MongoDB".to_string());
        }
        "redis" | "ioredis" => {
            databases.insert("Redis".to_string());
        }
        "better-sqlite3" | "sqlite3" => {
            databases.insert("SQLite".to_string());
        }
        "react" | "express" | "next" | "three" | "ws" => {
            sdks.insert(format!("node:{}", pkg));
        }
        _ => {}
    }
}

fn detect_from_command_name(
    cmd: &str,
    sdks: &mut BTreeSet<String>,
    databases: &mut BTreeSet<String>,
) {
    match cmd {
        "cmake" => {
            sdks.insert("CMake".to_string());
        }
        "docker" => {
            sdks.insert("Docker".to_string());
        }
        "kubectl" => {
            sdks.insert("Kubernetes CLI".to_string());
        }
        "git" => {
            sdks.insert("Git".to_string());
        }
        "cargo" | "rustc" => {
            sdks.insert("Rust toolchain".to_string());
        }
        "npm" | "npx" | "node" => {
            sdks.insert("Node.js".to_string());
        }
        "python" | "python3" | "pip" | "pip3" | "pytest" => {
            sdks.insert("Python 3".to_string());
        }
        "dotnet" => {
            sdks.insert(".NET SDK".to_string());
        }
        "gcc" | "g++" | "clang" | "clang++" => {
            sdks.insert("C/C++ compiler".to_string());
        }
        "sqlite3" => {
            databases.insert("SQLite".to_string());
        }
        "psql" => {
            databases.insert("PostgreSQL".to_string());
        }
        "mysql" => {
            databases.insert("MySQL".to_string());
        }
        "mongosh" => {
            databases.insert("MongoDB".to_string());
        }
        "redis-cli" => {
            databases.insert("Redis".to_string());
        }
        _ => {}
    }
}

// ============================================================================
// AlterLab `SKILL.md` + Flat `references/*.md` Renderer
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn render_skill_markdown_and_references(
    skill_dir: &Path,
    skill_slug: &str,
    book_title: &str,
    description: &str,
    summaries: &[(String, String)],
    use_when: &[String],
    not_for: &[String],
    frameworks: &[FrameworkItem],
    decision_rules: &[String],
    anti_patterns: &[String],
    glossary: &[GlossaryItem],
    code_assets: &[ExtractedCodeAsset],
    image_assets: &[ExtractedImageAsset],
    ref_db_tables: &[ReferenceDbTableInfo],
) -> Result<(String, Vec<String>)> {
    let mut reference_files: Vec<String> = Vec::new();

    // First-pass overflow thresholds for long sections.
    let overflow_frameworks = frameworks.len() > 6
        || frameworks
            .iter()
            .map(|f| f.description.len())
            .sum::<usize>()
            > 1_200;
    let overflow_rules = decision_rules.len() > 12;
    let overflow_anti_patterns = anti_patterns.len() > 12;
    let overflow_glossary = glossary.len() > 10;

    let mut md = build_skill_md_pass(
        skill_dir,
        skill_slug,
        book_title,
        description,
        summaries,
        use_when,
        not_for,
        frameworks,
        decision_rules,
        anti_patterns,
        glossary,
        code_assets,
        image_assets,
        ref_db_tables,
        overflow_frameworks,
        overflow_rules,
        overflow_anti_patterns,
        overflow_glossary,
        false,
        &mut reference_files,
    )?;

    // Safety gate: if a very large multi-chapter skill still exceeds TARGET_SKILL_MD_LINES,
    // compact inline previews aggressively and move all extended detail into flat references/*.md.
    if md.lines().count() >= TARGET_SKILL_MD_LINES {
        reference_files.clear();
        md = build_skill_md_pass(
            skill_dir,
            skill_slug,
            book_title,
            description,
            summaries,
            use_when,
            not_for,
            frameworks,
            decision_rules,
            anti_patterns,
            glossary,
            code_assets,
            image_assets,
            ref_db_tables,
            !frameworks.is_empty(),
            !decision_rules.is_empty(),
            !anti_patterns.is_empty(),
            !glossary.is_empty(),
            true,
            &mut reference_files,
        )?;
    }

    // Final hard safety assertion in code: truncate only if somehow still >= MAX_SKILL_MD_LINES.
    if md.lines().count() >= MAX_SKILL_MD_LINES {
        let kept: Vec<&str> = md.lines().take(MAX_SKILL_MD_LINES - 2).collect();
        md = format!("{}\n", kept.join("\n"));
    }

    Ok((md, reference_files))
}

#[allow(clippy::too_many_arguments)]
fn build_skill_md_pass(
    skill_dir: &Path,
    skill_slug: &str,
    book_title: &str,
    description: &str,
    summaries: &[(String, String)],
    use_when: &[String],
    not_for: &[String],
    frameworks: &[FrameworkItem],
    decision_rules: &[String],
    anti_patterns: &[String],
    glossary: &[GlossaryItem],
    code_assets: &[ExtractedCodeAsset],
    image_assets: &[ExtractedImageAsset],
    ref_db_tables: &[ReferenceDbTableInfo],
    overflow_frameworks: bool,
    overflow_rules: bool,
    overflow_anti_patterns: bool,
    overflow_glossary: bool,
    compact_mode: bool,
    reference_files: &mut Vec<String>,
) -> Result<String> {
    let mut out = String::new();

    // YAML front matter
    out.push_str("---\n");
    out.push_str(&format!("name: {}\n", skill_slug));
    out.push_str(&format!(
        "description: \"{}\"\n",
        escape_yaml_double_quoted(description)
    ));
    out.push_str("---\n\n");

    out.push_str(&format!("# {}\n\n", humanize_slug(skill_slug)));
    out.push_str(&format!(
        "Focused domain skill extracted from *{}*.\n\n",
        book_title
    ));

    // Overview
    out.push_str("## Overview\n\n");
    let summary_limit = if compact_mode { 4 } else { 10 };
    for (ch_title, summary) in summaries.iter().take(summary_limit) {
        out.push_str(&format!("- **{}**: {}\n", ch_title, summary));
    }
    if summaries.len() > summary_limit {
        let rel = write_reference_markdown(
            skill_dir,
            "chapter-summaries.md",
            &render_chapter_summaries_ref(skill_slug, summaries),
            reference_files,
        )?;
        out.push_str(&format!(
            "- See [{}]({}) for all {} covered chapter summaries.\n",
            rel,
            rel,
            summaries.len()
        ));
    }
    out.push('\n');

    // Explicit `## Use When`
    out.push_str("## Use When\n\n");
    let cue_limit = if compact_mode { 8 } else { 20 };
    if use_when.is_empty() {
        out.push_str(&format!(
            "- Applying {} concepts from {}.\n",
            humanize_slug(skill_slug),
            book_title
        ));
    } else {
        for cue in use_when.iter().take(cue_limit) {
            out.push_str(&format!("- {}\n", cue));
        }
    }
    if use_when.len() > cue_limit {
        let rel = write_reference_markdown(
            skill_dir,
            "trigger-cues.md",
            &render_cues_ref(skill_slug, use_when, not_for),
            reference_files,
        )?;
        out.push_str(&format!(
            "- See [{}]({}) for the complete list of Use When and NOT For cues.\n",
            rel, rel
        ));
    }
    out.push('\n');

    // Explicit `## NOT For`
    out.push_str("## NOT For\n\n");
    if not_for.is_empty() {
        out.push_str("- Tasks outside this skill's documented domain scope.\n");
    } else {
        for cue in not_for.iter().take(cue_limit) {
            out.push_str(&format!("- {}\n", cue));
        }
    }
    if not_for.len() > cue_limit {
        let rel = write_reference_markdown(
            skill_dir,
            "trigger-cues.md",
            &render_cues_ref(skill_slug, use_when, not_for),
            reference_files,
        )?;
        out.push_str(&format!(
            "- See [{}]({}) for additional boundary exclusions.\n",
            rel, rel
        ));
    }
    out.push('\n');

    // Frameworks
    if !frameworks.is_empty() {
        out.push_str("## Core Frameworks\n\n");
        if overflow_frameworks {
            let rel = write_reference_markdown(
                skill_dir,
                "frameworks.md",
                &render_frameworks_ref(skill_slug, frameworks),
                reference_files,
            )?;
            let preview_n = if compact_mode { 2 } else { 3 };
            for fw in frameworks.iter().take(preview_n) {
                out.push_str(&format!(
                    "- **{}**: {}\n",
                    fw.name,
                    shorten_single_line(&fw.description, 160)
                ));
            }
            out.push_str(&format!(
                "- Full framework catalog ({} total): [{}]({})\n\n",
                frameworks.len(),
                rel,
                rel
            ));
        } else {
            for fw in frameworks {
                out.push_str(&format!("- **{}**: {}\n", fw.name, fw.description));
            }
            out.push('\n');
        }
    }

    // Decision Rules
    if !decision_rules.is_empty() {
        out.push_str("## Decision Rules\n\n");
        if overflow_rules {
            let rel = write_reference_markdown(
                skill_dir,
                "decision-rules.md",
                &render_string_list_ref("Decision Rules", skill_slug, decision_rules),
                reference_files,
            )?;
            let preview_n = if compact_mode { 3 } else { 5 };
            for rule in decision_rules.iter().take(preview_n) {
                out.push_str(&format!("- {}\n", rule));
            }
            out.push_str(&format!(
                "- All {} decision rules: [{}]({})\n\n",
                decision_rules.len(),
                rel,
                rel
            ));
        } else {
            for rule in decision_rules {
                out.push_str(&format!("- {}\n", rule));
            }
            out.push('\n');
        }
    }

    // Anti-Patterns
    if !anti_patterns.is_empty() {
        out.push_str("## Anti-Patterns\n\n");
        if overflow_anti_patterns {
            let rel = write_reference_markdown(
                skill_dir,
                "anti-patterns.md",
                &render_string_list_ref("Anti-Patterns", skill_slug, anti_patterns),
                reference_files,
            )?;
            let preview_n = if compact_mode { 3 } else { 5 };
            for item in anti_patterns.iter().take(preview_n) {
                out.push_str(&format!("- {}\n", item));
            }
            out.push_str(&format!(
                "- All {} anti-patterns: [{}]({})\n\n",
                anti_patterns.len(),
                rel,
                rel
            ));
        } else {
            for item in anti_patterns {
                out.push_str(&format!("- {}\n", item));
            }
            out.push('\n');
        }
    }

    // Glossary
    if !glossary.is_empty() {
        out.push_str("## Glossary\n\n");
        if overflow_glossary {
            let rel = write_reference_markdown(
                skill_dir,
                "glossary.md",
                &render_glossary_ref(skill_slug, glossary),
                reference_files,
            )?;
            let preview_n = if compact_mode { 3 } else { 5 };
            for item in glossary.iter().take(preview_n) {
                out.push_str(&format!("- **{}**: {}\n", item.term, item.definition));
            }
            out.push_str(&format!(
                "- Complete glossary ({} terms): [{}]({})\n\n",
                glossary.len(),
                rel,
                rel
            ));
        } else {
            for item in glossary {
                out.push_str(&format!("- **{}**: {}\n", item.term, item.definition));
            }
            out.push('\n');
        }
    }

    // Scripts and Templates
    if !code_assets.is_empty() {
        out.push_str("## Scripts and Templates\n\n");
        let asset_limit = if compact_mode { 10 } else { 40 };
        for asset in code_assets.iter().take(asset_limit) {
            let kind_label = if asset.is_script { "script" } else { "template" };
            out.push_str(&format!(
                "- [{}]({}) ({}, {}) - {}\n",
                asset.relative_path,
                asset.relative_path,
                kind_label,
                asset.language,
                shorten_single_line(&asset.purpose, 140)
            ));
        }
        if code_assets.len() > asset_limit {
            let rel = write_reference_markdown(
                skill_dir,
                "asset-index.md",
                &render_asset_index_ref(skill_slug, code_assets, image_assets),
                reference_files,
            )?;
            out.push_str(&format!(
                "- Full index of all {} extracted scripts and templates: [{}]({})\n",
                code_assets.len(),
                rel,
                rel
            ));
        }
        out.push('\n');
    }

    // Visual Assets
    if !image_assets.is_empty() {
        out.push_str("## Visual Assets\n\n");
        let img_limit = if compact_mode { 6 } else { 20 };
        for img in image_assets.iter().take(img_limit) {
            out.push_str(&format!("![{}]({})\n\n", img.alt_label, img.relative_path));
        }
        if image_assets.len() > img_limit {
            let rel = write_reference_markdown(
                skill_dir,
                "asset-index.md",
                &render_asset_index_ref(skill_slug, code_assets, image_assets),
                reference_files,
            )?;
            out.push_str(&format!(
                "- Full visual asset list ({} images): [{}]({})\n\n",
                image_assets.len(),
                rel,
                rel
            ));
        }
    }

    // Structured Reference Database (`data/reference.db`)
    if !ref_db_tables.is_empty() {
        out.push_str("## Structured Reference Database\n\n");
        out.push_str(
            "Large structured tables and setting lists from this skill's chapters are stored in [data/reference.db](data/reference.db) (SQLite 3).\n\n",
        );
        for info in ref_db_tables.iter().take(12) {
            out.push_str(&format!(
                "- `{}` ({} rows, columns: {}, from chapter {} - {}): {}\n",
                info.table_name,
                info.row_count,
                info.columns.join(", "),
                info.chapter_ordinal,
                info.chapter_title,
                info.caption
            ));
        }
        let sample_table = &ref_db_tables[0].table_name;
        out.push_str("\nExample queries:\n\n");
        out.push_str("```sql\n");
        out.push_str("-- List all extracted tables and their source chapters:\n");
        out.push_str("SELECT table_name, chapter_title, caption, row_count FROM _sources;\n\n");
        out.push_str(&format!(
            "-- Inspect rows from {}:\nSELECT * FROM \"{}\" LIMIT 10;\n",
            sample_table, sample_table
        ));
        out.push_str("```\n\n");
    }

    // References footer (when any flat reference docs were written)
    if !reference_files.is_empty() {
        out.push_str("## References\n\n");
        for rel in reference_files.iter() {
            out.push_str(&format!("- [{}]({})\n", rel, rel));
        }
        out.push('\n');
    }

    Ok(to_ascii_safe(&out))
}

fn write_reference_markdown(
    skill_dir: &Path,
    filename: &str,
    content: &str,
    reference_files: &mut Vec<String>,
) -> Result<String> {
    let refs_dir = skill_dir.join("references");
    fs::create_dir_all(&refs_dir)
        .map_err(|err| Diagnostic::io("create skill references directory", Some(&refs_dir), &err))?;

    // Guarantee depth <= 1 by taking only the basename and forcing .md extension.
    let safe_base = filename.rsplit(['/', '\\']).next().unwrap_or("details.md");
    let final_name = if safe_base.to_ascii_lowercase().ends_with(".md") {
        safe_base.to_string()
    } else {
        format!("{}.md", safe_base)
    };
    let disk_path = refs_dir.join(&final_name);
    fs::write(&disk_path, to_ascii_safe(content))
        .map_err(|err| Diagnostic::io("write reference markdown", Some(&disk_path), &err))?;

    let rel = format!("references/{}", final_name);
    if !reference_files.contains(&rel) {
        reference_files.push(rel.clone());
    }
    Ok(rel)
}

fn render_frameworks_ref(skill_slug: &str, frameworks: &[FrameworkItem]) -> String {
    let mut out = format!("# {} - Core Frameworks\n\n", humanize_slug(skill_slug));
    for fw in frameworks {
        out.push_str(&format!("## {}\n\n{}\n\n", fw.name, fw.description));
    }
    out
}

fn render_string_list_ref(heading: &str, skill_slug: &str, items: &[String]) -> String {
    let mut out = format!("# {} - {}\n\n", humanize_slug(skill_slug), heading);
    for item in items {
        out.push_str(&format!("- {}\n", item));
    }
    out
}

fn render_glossary_ref(skill_slug: &str, glossary: &[GlossaryItem]) -> String {
    let mut out = format!("# {} - Glossary\n\n", humanize_slug(skill_slug));
    for item in glossary {
        out.push_str(&format!("- **{}**: {}\n", item.term, item.definition));
    }
    out
}

fn render_chapter_summaries_ref(skill_slug: &str, summaries: &[(String, String)]) -> String {
    let mut out = format!("# {} - Covered Chapters\n\n", humanize_slug(skill_slug));
    for (title, summary) in summaries {
        out.push_str(&format!("## {}\n\n{}\n\n", title, summary));
    }
    out
}

fn render_cues_ref(skill_slug: &str, use_when: &[String], not_for: &[String]) -> String {
    let mut out = format!("# {} - Trigger Cues\n\n## Use When\n\n", humanize_slug(skill_slug));
    for cue in use_when {
        out.push_str(&format!("- {}\n", cue));
    }
    out.push_str("\n## NOT For\n\n");
    for cue in not_for {
        out.push_str(&format!("- {}\n", cue));
    }
    out
}

fn render_asset_index_ref(
    skill_slug: &str,
    code_assets: &[ExtractedCodeAsset],
    image_assets: &[ExtractedImageAsset],
) -> String {
    let mut out = format!("# {} - Extracted Asset Index\n\n", humanize_slug(skill_slug));
    if !code_assets.is_empty() {
        out.push_str("## Scripts and Templates\n\n");
        for asset in code_assets {
            // Links inside references/*.md use ../ to point back to sibling skill folders.
            out.push_str(&format!(
                "- [{}](../{}) ({}) - {} (from {})\n",
                asset.relative_path,
                asset.relative_path,
                asset.language,
                asset.purpose,
                asset.chapter_title
            ));
        }
        out.push('\n');
    }
    if !image_assets.is_empty() {
        out.push_str("## Visual Assets\n\n");
        for img in image_assets {
            out.push_str(&format!(
                "- [{}](../{})\n",
                img.alt_label, img.relative_path
            ));
        }
    }
    out
}

fn escape_yaml_double_quoted(raw: &str) -> String {
    to_ascii_safe(raw)
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r', '\t'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_near_identical_domain_tags_and_keeps_distinct_tags_separate() {
        let tags = vec![
            "Ring Buffers".to_string(),
            "ring-buffer".to_string(),
            "Latency Budgets".to_string(),
            "latency-budget".to_string(),
            "ch1".to_string(),
            "ch2".to_string(),
        ];
        let groups = group_chapters_into_skills(&tags);
        assert_eq!(groups.len(), 4);
        assert_eq!(groups[0].chapter_indices, vec![0, 1]);
        assert_eq!(groups[1].chapter_indices, vec![2, 3]);
        assert_eq!(groups[2].chapter_indices, vec![4]);
        assert_eq!(groups[3].chapter_indices, vec![5]);
    }

    #[test]
    fn formats_language_native_comment_headers_preserving_shebang() {
        let cpp = format_code_with_header(
            "cpp",
            "Chapter 2: Buffers",
            "Bounded ring buffer",
            "class RingBuffer {};",
        );
        assert!(cpp.starts_with("// Source chapter: Chapter 2: Buffers\n// Purpose: Bounded ring buffer\n"));

        let py = format_code_with_header(
            "python",
            "Chapter 2: Buffers",
            "Verify RMS",
            "#!/usr/bin/env python3\nprint(1)\n",
        );
        assert!(py.starts_with("#!/usr/bin/env python3\n# Source chapter: Chapter 2: Buffers\n# Purpose: Verify RMS\n"));

        let sql = format_code_with_header("sql", "Chapter 4: Queries", "Index lookup", "SELECT 1;");
        assert!(sql.starts_with("-- Source chapter: Chapter 4: Queries\n-- Purpose: Index lookup\n"));
    }

    #[test]
    fn detects_cvar_lists_in_code_blocks() {
        let block = (0..16)
            .map(|i| format!("r.Setting{} {}", i, i % 2))
            .collect::<Vec<String>>()
            .join("\n");
        let rows = extract_cvar_or_kv_rows(&block, 15).expect("16 cvar lines should qualify");
        assert_eq!(rows.len(), 16);
        assert_eq!(rows[0][0], "r.Setting0");
        assert_eq!(rows[0][1], "0");
    }

    #[test]
    fn detects_requirements_from_code_includes_and_imports() {
        let mut sdks = BTreeSet::new();
        let mut versions = BTreeSet::new();
        let mut dbs = BTreeSet::new();

        let cpp_block = CodeBlock {
            language: "cpp".to_string(),
            code: "#include <vulkan/vulkan.h>\n#include <sqlite3.h>\n// build with -std=c++20".to_string(),
        };
        detect_requirements_from_code(&cpp_block, &mut sdks, &mut versions, &mut dbs);
        assert!(sdks.contains("Vulkan SDK"));
        assert!(dbs.contains("SQLite"));
        assert!(versions.contains("c++20"));

        let py_block = CodeBlock {
            language: "python".to_string(),
            code: "import numpy as np\nimport psycopg2\n".to_string(),
        };
        detect_requirements_from_code(&py_block, &mut sdks, &mut versions, &mut dbs);
        assert!(sdks.contains("python:numpy"));
        assert!(dbs.contains("PostgreSQL"));
    }

    #[test]
    fn builds_deduped_sentence_bounded_yaml_description() {
        let summaries = vec![
            (
                "Chapter 1".to_string(),
                "Covers Fig. 1.1 and bounded ring buffers.   covers fig. 1.1 and bounded\nring buffers.".to_string(),
            ),
            (
                "Chapter 2".to_string(),
                "COVERS FIG. 1.1 AND BOUNDED RING BUFFERS! Prevents heap allocation on hot paths using \"fixed\" queues.".to_string(),
            ),
            (
                "Chapter 3".to_string(),
                "Prevents heap allocation on hot paths using \"fixed\" queues. Measures per-stage latency budgets across capture, filter, and output workers.".to_string(),
            ),
            (
                "Chapter 4".to_string(),
                "Documents extended benchmark setups and tuning tables that should be dropped cleanly at a sentence boundary once the description cap is reached.".to_string(),
            ),
        ];

        let desc = build_skill_description("ring-buffers", &summaries);
        assert_eq!(
            desc,
            "Covers Fig. 1.1 and bounded ring buffers. Prevents heap allocation on hot paths using \"fixed\" queues. Measures per-stage latency budgets across capture, filter, and output workers."
        );
        assert!(desc.len() <= MAX_SKILL_DESCRIPTION_CHARS);
        assert!(desc.ends_with('.'));
        assert_eq!(
            desc.to_ascii_lowercase()
                .matches("covers fig. 1.1 and bounded ring buffers")
                .count(),
            1
        );

        let yaml_line = format!("description: \"{}\"", escape_yaml_double_quoted(&desc));
        assert!(yaml_line.is_ascii());
        assert!(!yaml_line.contains('\n') && !yaml_line.contains('\r'));
        assert!(yaml_line.contains("\\\"fixed\\\""));

        let long_only = vec![(
            "Chapter 1".to_string(),
            "streaming pipeline stage ".repeat(20),
        )];
        let capped = build_skill_description("streaming", &long_only);
        assert!(capped.len() <= MAX_SKILL_DESCRIPTION_CHARS);
        assert!(capped.ends_with("..."));
    }
}

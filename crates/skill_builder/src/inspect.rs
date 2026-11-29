//! Dry-run inspection of one EPUB file or a folder of EPUB files.
//!
//! `inspect` never calls a local model and never writes to the SQLite state database.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};
use crate::epub::{parse_epub, ParsedBook};

/// Default tokens-per-second assumption used for rough runtime estimates.
pub const DEFAULT_TPS: f64 = 22.0;

/// Assumed average output length (in tokens) generated per local model call.
pub const ESTIMATED_OUTPUT_TOKENS_PER_CALL: usize = 1200;

/// Summary of one inspected EPUB book and its dry-run execution plan.
#[derive(Debug, Clone)]
pub struct BookInspection {
    pub source_path: PathBuf,
    pub title: String,
    pub chapter_count: usize,
    pub skipped_count: usize,
    pub embedded_image_count: usize,
    pub companion_pdf_detected: bool,
    pub companion_pdf_path: Option<PathBuf>,
    pub figure_refs: Vec<String>,
    pub code_blocks_by_language: BTreeMap<String, usize>,
    pub total_code_blocks: usize,
    pub table_count: usize,
    pub expected_skills: usize,
    pub estimated_model_calls: usize,
    pub estimated_output_tokens: usize,
    pub tps: f64,
    pub estimated_seconds: f64,
    pub book: ParsedBook,
}

/// Inspect a single EPUB file or all `.epub` files directly inside a folder.
pub fn inspect_path(target: &Path, tps: f64) -> Result<Vec<BookInspection>> {
    validate_tps(tps)?;

    let epub_paths = discover_epubs(target)?;
    let mut reports = Vec::with_capacity(epub_paths.len());
    for epub_path in epub_paths {
        reports.push(inspect_single_epub(&epub_path, tps)?);
    }
    Ok(reports)
}

/// Inspect one EPUB file and build its dry-run execution plan.
pub fn inspect_single_epub(epub_path: &Path, tps: f64) -> Result<BookInspection> {
    validate_tps(tps)?;

    let book = parse_epub(epub_path)?;
    let companion_pdf_path = detect_companion_pdf(epub_path);
    let companion_pdf_detected = companion_pdf_path.is_some();

    let mut figure_refs = Vec::new();
    let mut seen_figs = HashSet::new();
    let mut code_blocks_by_language: BTreeMap<String, usize> = BTreeMap::new();
    let mut total_code_blocks = 0usize;
    let mut table_count = 0usize;

    for ch in &book.chapters {
        for fig in &ch.figure_refs {
            if seen_figs.insert(fig.clone()) {
                figure_refs.push(fig.clone());
            }
        }
        for block in &ch.code_blocks {
            *code_blocks_by_language
                .entry(block.language.clone())
                .or_insert(0) += 1;
            total_code_blocks += 1;
        }
        table_count += ch.tables.len();
    }

    let chapter_count = book.chapters.len();
    let skipped_count = book.skipped_items.len();
    let expected_skills = chapter_count;
    let estimated_model_calls = chapter_count + expected_skills;
    let estimated_output_tokens = estimated_model_calls * ESTIMATED_OUTPUT_TOKENS_PER_CALL;
    let estimated_seconds = estimated_output_tokens as f64 / tps;

    Ok(BookInspection {
        source_path: epub_path.to_path_buf(),
        title: book.title.clone(),
        chapter_count,
        skipped_count,
        embedded_image_count: book.embedded_images.len(),
        companion_pdf_detected,
        companion_pdf_path,
        figure_refs,
        code_blocks_by_language,
        total_code_blocks,
        table_count,
        expected_skills,
        estimated_model_calls,
        estimated_output_tokens,
        tps,
        estimated_seconds,
        book,
    })
}

/// Render a plain-English, strictly ASCII-only execution plan for one or more inspected books.
pub fn format_inspection_report(inspections: &[BookInspection]) -> String {
    let mut out = String::new();
    out.push_str("skill_builder inspect (dry run)\n");
    out.push_str("No local model was called and no state database was written.\n");

    for (idx, plan) in inspections.iter().enumerate() {
        out.push('\n');
        out.push_str("============================================================\n");
        if inspections.len() > 1 {
            out.push_str(&format!(
                "Book {} of {}: {}\n",
                idx + 1,
                inspections.len(),
                to_ascii_safe(&plan.title)
            ));
        } else {
            out.push_str(&format!("Book: {}\n", to_ascii_safe(&plan.title)));
        }
        out.push_str("============================================================\n");
        out.push_str(&format!(
            "Source file: {}\n",
            to_ascii_safe(&plan.source_path.display().to_string())
        ));
        out.push_str(&format!("Chapters (spine order): {}\n", plan.chapter_count));
        out.push_str(&format!("Skipped (not chapters): {}\n", plan.skipped_count));
        out.push_str(&format!(
            "Embedded images: {}\n",
            plan.embedded_image_count
        ));

        let pdf_line = match &plan.companion_pdf_path {
            Some(p) => format!("yes ({})", to_ascii_safe(&p.display().to_string())),
            None => "no".to_string(),
        };
        out.push_str(&format!("Companion PDF detected: {}\n", pdf_line));

        if plan.figure_refs.is_empty() {
            out.push_str("Figure references found: 0\n");
        } else {
            let preview: Vec<String> = plan
                .figure_refs
                .iter()
                .take(8)
                .map(|s| to_ascii_safe(s))
                .collect();
            let suffix = if plan.figure_refs.len() > 8 {
                format!(", ... (+{} more)", plan.figure_refs.len() - 8)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "Figure references found: {} ({}{})\n",
                plan.figure_refs.len(),
                preview.join(", "),
                suffix
            ));
        }

        if plan.code_blocks_by_language.is_empty() {
            out.push_str("Code blocks by language: 0\n");
        } else {
            let breakdown: Vec<String> = plan
                .code_blocks_by_language
                .iter()
                .map(|(lang, count)| format!("{}={}", to_ascii_safe(lang), count))
                .collect();
            out.push_str(&format!(
                "Code blocks by language: {} total ({})\n",
                plan.total_code_blocks,
                breakdown.join(", ")
            ));
        }

        out.push_str(&format!("Tables: {}\n", plan.table_count));
        out.push_str(&format!(
            "Estimated model calls: {} (assumption: 1 call per chapter + 1 evals call per expected skill, assuming 1 skill per chapter)\n",
            plan.estimated_model_calls
        ));
        out.push_str(&format!(
            "Rough runtime estimate: {} (assumption: {} output tokens per call at {:.1} tokens/sec)\n",
            format_duration(plan.estimated_seconds),
            ESTIMATED_OUTPUT_TOKENS_PER_CALL,
            plan.tps
        ));

        out.push_str("\nChapters:\n");
        if plan.book.chapters.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for (c_idx, ch) in plan.book.chapters.iter().enumerate() {
                out.push_str(&format!(
                    "  [{}] {} (headings: {}, code blocks: {}, tables: {}, figure refs: {})\n",
                    c_idx + 1,
                    to_ascii_safe(&ch.title),
                    ch.headings.len(),
                    ch.code_blocks.len(),
                    ch.tables.len(),
                    ch.figure_refs.len()
                ));
            }
        }

        out.push_str("\nSkipped (not chapters):\n");
        if plan.book.skipped_items.is_empty() {
            out.push_str("  (none)\n");
        } else {
            for item in &plan.book.skipped_items {
                out.push_str(&format!(
                    "  - {} [{}] - {}\n",
                    to_ascii_safe(&item.title),
                    to_ascii_safe(&item.href),
                    to_ascii_safe(&item.reason)
                ));
            }
        }
    }

    if inspections.len() > 1 {
        let total_chapters: usize = inspections.iter().map(|i| i.chapter_count).sum();
        let total_calls: usize = inspections.iter().map(|i| i.estimated_model_calls).sum();
        let total_seconds: f64 = inspections.iter().map(|i| i.estimated_seconds).sum();
        out.push_str("\n------------------------------------------------------------\n");
        out.push_str(&format!(
            "Folder summary: {} books, {} chapters, {} estimated model calls, rough total runtime {}\n",
            inspections.len(),
            total_chapters,
            total_calls,
            format_duration(total_seconds)
        ));
    }

    to_ascii_safe(&out)
}

/// Check for a companion PDF with the same file stem in the same folder.
pub fn detect_companion_pdf(epub_path: &Path) -> Option<PathBuf> {
    let parent = epub_path.parent()?;
    let stem = epub_path.file_stem()?.to_str()?;

    for ext in ["pdf", "PDF"] {
        let candidate = parent.join(format!("{}.{}", stem, ext));
        if is_regular_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn discover_epubs(target: &Path) -> Result<Vec<PathBuf>> {
    let meta = fs::symlink_metadata(target)
        .map_err(|err| Diagnostic::io("inspect target path", Some(target), &err))?;

    if meta.file_type().is_symlink() {
        return Err(Diagnostic::invalid_input(
            format!("'{}' is a symbolic link, which skill_builder does not follow.", target.display()),
            "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
            "Pass the real path to the EPUB file or folder instead.",
        ));
    }

    if meta.is_file() {
        return Ok(vec![target.to_path_buf()]);
    }

    if meta.is_dir() {
        let entries = fs::read_dir(target)
            .map_err(|err| Diagnostic::io("read folder", Some(target), &err))?;
        let mut epubs = Vec::new();
        for entry_res in entries {
            let entry = entry_res
                .map_err(|err| Diagnostic::io("list folder entry", Some(target), &err))?;
            let ft = entry
                .file_type()
                .map_err(|err| Diagnostic::io("check file type", Some(&entry.path()), &err))?;
            if !ft.is_file() {
                continue;
            }
            let path = entry.path();
            if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("epub"))
                .unwrap_or(false)
            {
                epubs.push(path);
            }
        }
        epubs.sort();
        if epubs.is_empty() {
            return Err(Diagnostic::invalid_input(
                format!("No .epub files were found inside '{}'.", target.display()),
                "skill_builder inspect needs at least one EPUB book to plan a run.",
                "Point inspect at a specific .epub file or a folder containing .epub files.",
            ));
        }
        return Ok(epubs);
    }

    Err(Diagnostic::invalid_input(
        format!("'{}' is neither a regular file nor a folder.", target.display()),
        "skill_builder inspect can only read regular EPUB files or folders of EPUB files.",
        "Pass a valid .epub file path or folder path and try again.",
    ))
}

fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

fn validate_tps(tps: f64) -> Result<()> {
    if !tps.is_finite() || tps <= 0.0 {
        return Err(Diagnostic::invalid_input(
            format!("Invalid --tps value: {}.", tps),
            "Tokens per second must be a positive number to estimate runtime.",
            "Pass a positive number such as --tps 22 (the default) and try again.",
        ));
    }
    Ok(())
}

fn format_duration(total_seconds: f64) -> String {
    if total_seconds <= 0.0 {
        return "0s".to_string();
    }
    let rounded = total_seconds.round().max(1.0) as u64;
    let hours = rounded / 3600;
    let minutes = (rounded % 3600) / 60;
    let seconds = rounded % 60;

    if hours > 0 {
        format!("about {}h {}m {}s", hours, minutes, seconds)
    } else if minutes > 0 {
        format!("about {}m {}s", minutes, seconds)
    } else {
        format!("about {}s", seconds)
    }
}

//! Fast, CPU-only bundle router for `skill_builder router <output-dir>`.
//!
//! Scans generated skill folders on disk AND `.zip` archives in place (without
//! extracting archives to disk), producing:
//! - `<output-dir>/SKILL_ROUTER.md` (human-readable skill catalog)
//! - `<output-dir>/router.json` (machine-readable index with timestamp and tool version)

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zip::ZipArchive;

use crate::assemble::{dedupe_description_sentences, MAX_SKILL_DESCRIPTION_CHARS};
use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};
use crate::synthesis::shorten_single_line;
use crate::time_util::utc_timestamp_now;

/// One indexed skill entry written into `router.json` and `SKILL_ROUTER.md`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouterSkillEntry {
    pub name: String,
    pub book: String,
    pub description: String,
    pub use_when: Vec<String>,
    pub not_for: Vec<String>,
    pub relative_path: String,
    pub source_type: String,
}

/// One unreadable file, folder, or archive recorded without aborting the router.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UnreadableItem {
    pub path: String,
    pub reason: String,
}

/// Complete machine-readable bundle router index written to `router.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouterIndex {
    pub tool_version: String,
    pub generated_at: String,
    pub books_found: usize,
    pub skills_indexed: usize,
    pub skills: Vec<RouterSkillEntry>,
    pub unreadable: Vec<UnreadableItem>,
}

struct ParsedSkillCard {
    name: String,
    description: String,
    use_when: Vec<String>,
    not_for: Vec<String>,
}

/// Scan `output_dir` (folders and in-place `.zip` archives) and write
/// `SKILL_ROUTER.md` and `router.json` into `output_dir`.
pub fn run_router(output_dir: &Path) -> Result<RouterIndex> {
    let meta = fs::symlink_metadata(output_dir)
        .map_err(|err| Diagnostic::io("inspect router output directory", Some(output_dir), &err))?;

    if meta.file_type().is_symlink() {
        return Err(Diagnostic::invalid_input(
            format!(
                "'{}' is a symbolic link, which skill_builder does not follow.",
                output_dir.display()
            ),
            "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
            "Pass the real directory path containing generated skills or .zip archives.",
        ));
    }

    if !meta.is_dir() {
        return Err(Diagnostic::invalid_input(
            format!("'{}' is not a directory.", output_dir.display()),
            "skill_builder router scans a directory of generated skill folders and .zip archives.",
            "Pass a valid output directory path and run router again.",
        ));
    }

    let mut skills: Vec<RouterSkillEntry> = Vec::new();
    let mut unreadable: Vec<UnreadableItem> = Vec::new();

    scan_directory_recursive(output_dir, output_dir, &mut skills, &mut unreadable)?;

    skills.sort_by(|a, b| {
        a.book
            .to_ascii_lowercase()
            .cmp(&b.book.to_ascii_lowercase())
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
            .then_with(|| a.relative_path.cmp(&b.relative_path))
    });
    unreadable.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.reason.cmp(&b.reason)));

    let distinct_books: BTreeSet<String> = skills
        .iter()
        .map(|s| s.book.to_ascii_lowercase())
        .collect();

    let index = RouterIndex {
        tool_version: env!("CARGO_PKG_VERSION").to_string(),
        generated_at: utc_timestamp_now(),
        books_found: distinct_books.len(),
        skills_indexed: skills.len(),
        skills,
        unreadable,
    };

    let router_json_path = output_dir.join("router.json");
    let mut json_text = serde_json::to_string_pretty(&index).map_err(|err| {
        Diagnostic::invalid_input(
            "Could not serialize router.json.",
            "The bundle router writes a machine-readable JSON index for downstream agents.",
            "Inspect the indexed skill metadata and retry.",
        )
        .with_detail(err.to_string())
    })?;
    json_text.push('\n');
    fs::write(&router_json_path, json_text)
        .map_err(|err| Diagnostic::io("write router.json", Some(&router_json_path), &err))?;

    let router_md_path = output_dir.join("SKILL_ROUTER.md");
    let md_text = render_skill_router_md(&index);
    fs::write(&router_md_path, md_text)
        .map_err(|err| Diagnostic::io("write SKILL_ROUTER.md", Some(&router_md_path), &err))?;

    Ok(index)
}

/// Render a plain-English, strictly ASCII-safe summary for stdout after running `router`.
pub fn format_router_summary(output_dir: &Path, index: &RouterIndex) -> String {
    let mut out = String::new();
    out.push_str("skill_builder router complete.\n");
    out.push_str(&format!("Books found: {}\n", index.books_found));
    out.push_str(&format!("Skills indexed: {}\n", index.skills_indexed));
    out.push_str(&format!(
        "Wrote: {} and {}\n",
        to_ascii_safe(&output_dir.join("SKILL_ROUTER.md").display().to_string()),
        to_ascii_safe(&output_dir.join("router.json").display().to_string())
    ));
    if index.unreadable.is_empty() {
        out.push_str("Unreadable items: 0\n");
    } else {
        out.push_str(&format!(
            "Unreadable items ({}):\n",
            index.unreadable.len()
        ));
        for item in &index.unreadable {
            out.push_str(&format!(
                "  - {}: {}\n",
                to_ascii_safe(&item.path),
                to_ascii_safe(&item.reason)
            ));
        }
    }
    to_ascii_safe(&out)
}

fn scan_directory_recursive(
    root: &Path,
    dir: &Path,
    skills: &mut Vec<RouterSkillEntry>,
    unreadable: &mut Vec<UnreadableItem>,
) -> Result<()> {
    // If this directory itself is a skill folder (contains regular SKILL.md), index it.
    let skill_md_path = dir.join("SKILL.md");
    if let Ok(meta) = fs::symlink_metadata(&skill_md_path) {
        if meta.file_type().is_symlink() {
            unreadable.push(UnreadableItem {
                path: to_rel_posix(root, &skill_md_path),
                reason: "SKILL.md is a symbolic link and was skipped".to_string(),
            });
            return Ok(());
        }
        if meta.is_file() {
            index_skill_directory(root, dir, &skill_md_path, skills, unreadable);
            return Ok(());
        }
    }

    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            unreadable.push(UnreadableItem {
                path: to_rel_posix(root, dir),
                reason: format!("could not read directory ({})", err),
            });
            return Ok(());
        }
    };

    let mut entries: Vec<PathBuf> = Vec::new();
    for entry_res in read_dir {
        match entry_res {
            Ok(entry) => entries.push(entry.path()),
            Err(err) => {
                unreadable.push(UnreadableItem {
                    path: to_rel_posix(root, dir),
                    reason: format!("could not list directory entry ({})", err),
                });
            }
        }
    }
    entries.sort();

    for path in entries {
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) => {
                unreadable.push(UnreadableItem {
                    path: to_rel_posix(root, &path),
                    reason: format!("could not read entry metadata ({})", err),
                });
                continue;
            }
        };

        if meta.file_type().is_symlink() {
            unreadable.push(UnreadableItem {
                path: to_rel_posix(root, &path),
                reason: "symbolic link skipped for cross-platform safety".to_string(),
            });
            continue;
        }

        if meta.is_dir() {
            let dir_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if dir_name == "chapters" {
                continue;
            }
            scan_directory_recursive(root, &path, skills, unreadable)?;
        } else if meta.is_file() {
            let is_zip = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("zip"))
                .unwrap_or(false);
            if is_zip {
                scan_zip_in_place(root, &path, skills, unreadable);
            }
        }
    }

    Ok(())
}

fn index_skill_directory(
    root: &Path,
    skill_dir: &Path,
    skill_md_path: &Path,
    skills: &mut Vec<RouterSkillEntry>,
    unreadable: &mut Vec<UnreadableItem>,
) {
    let rel_skill_md = to_rel_posix(root, skill_md_path);
    let content = match fs::read_to_string(skill_md_path) {
        Ok(c) => c,
        Err(err) => {
            unreadable.push(UnreadableItem {
                path: rel_skill_md,
                reason: format!("could not read SKILL.md ({})", err),
            });
            return;
        }
    };

    let card = match parse_skill_markdown_card(&content) {
        Ok(c) => c,
        Err(reason) => {
            unreadable.push(UnreadableItem {
                path: rel_skill_md,
                reason,
            });
            return;
        }
    };

    let book = resolve_book_title_for_disk_skill(root, skill_dir);
    skills.push(RouterSkillEntry {
        name: card.name,
        book,
        description: card.description,
        use_when: card.use_when,
        not_for: card.not_for,
        relative_path: rel_skill_md,
        source_type: "directory".to_string(),
    });
}

fn resolve_book_title_for_disk_skill(root: &Path, skill_dir: &Path) -> String {
    // 1. Check `<skill-dir>/manifest.json` -> `book_title`.
    if let Ok(raw) = fs::read_to_string(skill_dir.join("manifest.json")) {
        if let Some(title) = extract_json_string(&raw, "book_title") {
            return to_ascii_safe(&title);
        }
    }

    // 2. Check parent `<book-dir>/book.json` -> `title`.
    if let Some(parent) = skill_dir.parent() {
        if parent.starts_with(root) {
            if let Ok(raw) = fs::read_to_string(parent.join("book.json")) {
                if let Some(title) = extract_json_string(&raw, "title") {
                    return to_ascii_safe(&title);
                }
            }
            if parent != root {
                if let Some(name) = parent.file_name().and_then(|n| n.to_str()) {
                    if !name.trim().is_empty() {
                        return to_ascii_safe(name);
                    }
                }
            }
        }
    }

    "Unknown Book".to_string()
}

fn scan_zip_in_place(
    root: &Path,
    zip_path: &Path,
    skills: &mut Vec<RouterSkillEntry>,
    unreadable: &mut Vec<UnreadableItem>,
) {
    let rel_zip = to_rel_posix(root, zip_path);
    let file = match File::open(zip_path) {
        Ok(f) => f,
        Err(err) => {
            unreadable.push(UnreadableItem {
                path: rel_zip,
                reason: format!("could not open zip archive ({})", err),
            });
            return;
        }
    };

    let mut archive = match ZipArchive::new(file) {
        Ok(a) => a,
        Err(err) => {
            unreadable.push(UnreadableItem {
                path: rel_zip,
                reason: format!("not a valid ZIP archive ({})", err),
            });
            return;
        }
    };

    // Collect entry names first to avoid conflicting mutable borrows on ZipArchive.
    let mut entries: Vec<(String, String)> = Vec::new();
    for i in 0..archive.len() {
        if let Ok(entry) = archive.by_index(i) {
            if entry.is_dir() {
                continue;
            }
            let raw_name = entry.name().to_string();
            let norm = normalize_zip_entry_path(&raw_name);
            if !norm.is_empty() {
                entries.push((raw_name, norm));
            }
        }
    }

    // Read book.json and manifest.json metadata in memory (zero disk extraction).
    let mut book_titles_by_dir: HashMap<String, String> = HashMap::new();
    let mut manifest_books_by_dir: HashMap<String, String> = HashMap::new();
    let mut skill_md_entries: Vec<(String, String)> = Vec::new();

    for (raw_name, norm) in &entries {
        if norm == "book.json" || norm.ends_with("/book.json") {
            if let Some(text) = read_zip_utf8(&mut archive, raw_name) {
                if let Some(title) = extract_json_string(&text, "title") {
                    book_titles_by_dir.insert(zip_parent_dir(norm), to_ascii_safe(&title));
                }
            }
        } else if norm == "manifest.json" || norm.ends_with("/manifest.json") {
            if let Some(text) = read_zip_utf8(&mut archive, raw_name) {
                if let Some(title) = extract_json_string(&text, "book_title") {
                    manifest_books_by_dir.insert(zip_parent_dir(norm), to_ascii_safe(&title));
                }
            }
        } else if norm == "SKILL.md" || norm.ends_with("/SKILL.md") {
            skill_md_entries.push((raw_name.clone(), norm.clone()));
        }
    }

    if skill_md_entries.is_empty() {
        unreadable.push(UnreadableItem {
            path: rel_zip,
            reason: "ZIP archive contained no SKILL.md files".to_string(),
        });
        return;
    }

    let zip_stem = zip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(to_ascii_safe)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Archived Book".to_string());

    for (raw_name, norm_md) in skill_md_entries {
        let combined_rel = format!("{}!/{}", rel_zip, norm_md);
        let content = match read_zip_utf8(&mut archive, &raw_name) {
            Some(text) => text,
            None => {
                unreadable.push(UnreadableItem {
                    path: combined_rel,
                    reason: "could not read UTF-8 text from SKILL.md inside zip archive"
                        .to_string(),
                });
                continue;
            }
        };

        let card = match parse_skill_markdown_card(&content) {
            Ok(c) => c,
            Err(reason) => {
                unreadable.push(UnreadableItem {
                    path: combined_rel,
                    reason,
                });
                continue;
            }
        };

        let skill_dir_prefix = zip_parent_dir(&norm_md);
        let book_dir_prefix = zip_parent_dir(&skill_dir_prefix);
        let book = manifest_books_by_dir
            .get(&skill_dir_prefix)
            .or_else(|| book_titles_by_dir.get(&book_dir_prefix))
            .or_else(|| book_titles_by_dir.get(""))
            .cloned()
            .unwrap_or_else(|| {
                if !book_dir_prefix.is_empty() {
                    book_dir_prefix
                        .rsplit('/')
                        .next()
                        .unwrap_or(&zip_stem)
                        .to_string()
                } else {
                    zip_stem.clone()
                }
            });

        skills.push(RouterSkillEntry {
            name: card.name,
            book,
            description: card.description,
            use_when: card.use_when,
            not_for: card.not_for,
            relative_path: combined_rel,
            source_type: "zip".to_string(),
        });
    }
}

fn read_zip_utf8(archive: &mut ZipArchive<File>, entry_name: &str) -> Option<String> {
    let mut entry = archive.by_name(entry_name).ok()?;
    let mut bytes = Vec::new();
    entry.read_to_end(&mut bytes).ok()?;
    String::from_utf8(bytes).ok()
}

fn normalize_zip_entry_path(raw: &str) -> String {
    raw.replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

fn zip_parent_dir(norm_path: &str) -> String {
    match norm_path.rsplit_once('/') {
        Some((parent, _)) => parent.to_string(),
        None => String::new(),
    }
}

fn extract_json_string(raw_json: &str, key: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw_json).ok()?;
    val.get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn parse_skill_markdown_card(content: &str) -> std::result::Result<ParsedSkillCard, String> {
    let stripped = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let lines: Vec<&str> = stripped.lines().collect();

    if lines.first().map(|l| l.trim()) != Some("---") {
        return Err("SKILL.md is missing YAML front matter".to_string());
    }

    let mut end_idx = None;
    let mut name = String::new();
    let mut description = String::new();

    for (idx, line) in lines.iter().enumerate().skip(1) {
        let trimmed = line.trim();
        if trimmed == "---" {
            end_idx = Some(idx);
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim();
            let val = unquote_yaml_value(v.trim());
            if key == "name" {
                name = to_ascii_safe(&val);
            } else if key == "description" {
                description =
                    dedupe_description_sentences([val.as_str()], MAX_SKILL_DESCRIPTION_CHARS);
            }
        }
    }

    let body_start = match end_idx {
        Some(idx) => idx + 1,
        None => return Err("SKILL.md YAML front matter is missing closing '---'".to_string()),
    };

    if name.trim().is_empty() {
        return Err("SKILL.md YAML front matter is missing a non-empty 'name' field".to_string());
    }
    if description.trim().is_empty() {
        return Err(
            "SKILL.md YAML front matter is missing a non-empty 'description' field".to_string(),
        );
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Other,
        UseWhen,
        NotFor,
    }

    let mut section = Section::Other;
    let mut in_fence = false;
    let mut use_when = Vec::new();
    let mut not_for = Vec::new();

    for line in &lines[body_start..] {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        if trimmed == "## Use When" {
            section = Section::UseWhen;
            continue;
        } else if trimmed == "## NOT For" {
            section = Section::NotFor;
            continue;
        } else if trimmed.starts_with("## ") {
            section = Section::Other;
            continue;
        }

        if section != Section::Other {
            if let Some(bullet) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
            {
                let clean = shorten_single_line(bullet, 200);
                if !clean.is_empty() && !clean.starts_with("See [references/") {
                    match section {
                        Section::UseWhen => use_when.push(clean),
                        Section::NotFor => not_for.push(clean),
                        Section::Other => {}
                    }
                }
            }
        }
    }

    Ok(ParsedSkillCard {
        name,
        description,
        use_when,
        not_for,
    })
}

fn unquote_yaml_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        trimmed[1..trimmed.len() - 1].replace("''", "'")
    } else {
        trimmed.to_string()
    }
}

fn render_skill_router_md(index: &RouterIndex) -> String {
    let mut out = String::new();
    out.push_str("# Skill Router\n\n");
    out.push_str(
        "Use this index to pick the single most focused skill before loading its `SKILL.md`.\n\n",
    );
    out.push_str(&format!("- Books found: {}\n", index.books_found));
    out.push_str(&format!("- Skills indexed: {}\n", index.skills_indexed));
    out.push_str(&format!("- Generated at: {}\n", index.generated_at));
    out.push_str(&format!("- Tool version: {}\n\n", index.tool_version));

    if index.skills.is_empty() {
        out.push_str("No skills were indexed.\n");
        return to_ascii_safe(&out);
    }

    for skill in &index.skills {
        out.push_str(&format!("## {}\n\n", skill.name));
        out.push_str(&format!("- **Book**: {}\n", skill.book));
        out.push_str(&format!("- **Description**: {}\n", skill.description));
        if skill.source_type == "directory" {
            out.push_str(&format!(
                "- **Path**: [{}]({})\n",
                skill.relative_path, skill.relative_path
            ));
        } else {
            out.push_str(&format!(
                "- **Path**: `{}` (zip archive)\n",
                skill.relative_path
            ));
        }

        if skill.use_when.is_empty() {
            out.push_str("- **Use When**: (none listed)\n");
        } else {
            out.push_str(&format!("- **Use When**: {}\n", skill.use_when.join("; ")));
        }

        if skill.not_for.is_empty() {
            out.push_str("- **NOT For**: (none listed)\n");
        } else {
            out.push_str(&format!("- **NOT For**: {}\n", skill.not_for.join("; ")));
        }
        out.push('\n');
    }

    if !index.unreadable.is_empty() {
        out.push_str("## Unreadable Items\n\n");
        for item in &index.unreadable {
            out.push_str(&format!("- `{}`: {}\n", item.path, item.reason));
        }
        out.push('\n');
    }

    to_ascii_safe(&out)
}

fn to_rel_posix(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let rendered = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<String>>()
        .join("/");
    if rendered.is_empty() {
        ".".to_string()
    } else {
        to_ascii_safe(&rendered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_skill_md_front_matter_and_cues() {
        let md = "\
---
name: ring-buffers
description: \"Fixed-capacity single-producer queues for streaming stages.\"
---

# Ring Buffers

## Use When

- Building bounded streaming stages.
- Avoiding heap allocation on hot paths.

## NOT For

- Offline batch ETL scripts.
";
        let card = parse_skill_markdown_card(md).expect("valid SKILL.md should parse");
        assert_eq!(card.name, "ring-buffers");
        assert_eq!(
            card.description,
            "Fixed-capacity single-producer queues for streaming stages."
        );
        assert_eq!(card.use_when.len(), 2);
        assert_eq!(card.not_for.len(), 1);
    }

    #[test]
    fn deduplicates_and_caps_router_description_on_sentence_boundary() {
        let md = "\
---
name: ring-buffers
description: \"Fixed-capacity queues prevent jitter.   FIXED-CAPACITY queues prevent jitter. Separate head and tail indices keep updates lock-free. Pre-allocate buffers at startup to avoid allocation spikes during audio callbacks. This fourth long sentence pushes the total description well past three hundred characters so the router must stop cleanly at the prior sentence boundary.\"
---

# Ring Buffers

## Use When

- Building bounded streaming stages.

## NOT For

- Offline batch ETL scripts.
";
        let card = parse_skill_markdown_card(md).expect("valid SKILL.md should parse");
        assert_eq!(
            card.description,
            "Fixed-capacity queues prevent jitter. Separate head and tail indices keep updates lock-free. Pre-allocate buffers at startup to avoid allocation spikes during audio callbacks."
        );
        assert!(card.description.len() <= MAX_SKILL_DESCRIPTION_CHARS);
        assert!(card.description.ends_with('.'));
    }
}

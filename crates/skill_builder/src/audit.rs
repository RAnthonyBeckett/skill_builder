//! Deterministic structural auditor for `skill_builder audit <target-dir>`.
//!
//! Runs with zero model calls on a single skill folder, a book output folder,
//! or an entire output root. Verifies AlterLab structure, link integrity,
//! `evals/evals.json`, and absence of leaked credentials or machine paths.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::assemble::MAX_SKILL_MD_LINES;
use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};

/// One structural or hygiene violation reported by the auditor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditIssue {
    pub relative_path: String,
    pub line: usize,
    pub problem: String,
    pub fix: String,
}

impl AuditIssue {
    /// Format this problem as a single plain-English, ASCII-safe line with location and exact fix.
    pub fn format_one_line(&self) -> String {
        to_ascii_safe(&format!(
            "[ERROR] {}:{} | {} | Fix: {}",
            self.relative_path, self.line, self.problem, self.fix
        ))
    }
}

/// Aggregated result returned by [`audit_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditReport {
    pub skills_checked: usize,
    pub issues: Vec<AuditIssue>,
}

impl AuditReport {
    /// Return `true` when zero problems were found.
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Audit a single skill folder, a book output folder, or an entire output directory.
pub fn audit_path(target_dir: &Path) -> Result<AuditReport> {
    let meta = fs::symlink_metadata(target_dir)
        .map_err(|err| Diagnostic::io("inspect audit target", Some(target_dir), &err))?;

    if meta.file_type().is_symlink() {
        return Err(Diagnostic::invalid_input(
            format!(
                "'{}' is a symbolic link, which skill_builder does not follow.",
                target_dir.display()
            ),
            "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
            "Pass the real path to a skill folder, book folder, or output directory.",
        ));
    }

    if !meta.is_dir() {
        return Err(Diagnostic::invalid_input(
            format!("'{}' is not a directory.", target_dir.display()),
            "skill_builder audit inspects a skill folder, a book folder, or an output folder.",
            "Pass a directory path containing generated skills and run audit again.",
        ));
    }

    let mut issues = Vec::new();
    let mut skill_dirs = Vec::new();
    let mut extra_text_files = Vec::new();

    if looks_like_skill_dir(target_dir) {
        skill_dirs.push(target_dir.to_path_buf());
    } else {
        discover_skill_dirs_recursive(
            target_dir,
            target_dir,
            &mut skill_dirs,
            &mut extra_text_files,
            &mut issues,
        )?;
    }

    skill_dirs.sort();
    extra_text_files.sort();

    if skill_dirs.is_empty() {
        issues.push(AuditIssue {
            relative_path: ".".to_string(),
            line: 1,
            problem: "No generated skill folders containing SKILL.md were found in the target directory."
                .to_string(),
            fix: "Run skill_builder build first or point audit at a skill folder, book folder, or output folder containing SKILL.md."
                .to_string(),
        });
        return Ok(AuditReport {
            skills_checked: 0,
            issues,
        });
    }

    for skill_dir in &skill_dirs {
        audit_single_skill(target_dir, skill_dir, &mut issues)?;
    }

    for file_path in &extra_text_files {
        scan_file_for_leaks(target_dir, file_path, &mut issues)?;
    }

    Ok(AuditReport {
        skills_checked: skill_dirs.len(),
        issues,
    })
}

/// Format an [`AuditReport`] as strictly ASCII-safe plain-English lines.
pub fn format_audit_report(report: &AuditReport) -> String {
    let mut out = String::new();
    for issue in &report.issues {
        out.push_str(&issue.format_one_line());
        out.push('\n');
    }
    if report.is_clean() {
        out.push_str(&format!(
            "Audit passed: {} skill(s) checked, 0 problem(s) found.\n",
            report.skills_checked
        ));
    } else {
        out.push_str(&format!(
            "Audit failed: {} skill(s) checked, {} problem(s) found. Apply each fix above and re-run skill_builder audit.\n",
            report.skills_checked,
            report.issues.len()
        ));
    }
    to_ascii_safe(&out)
}

fn looks_like_skill_dir(dir: &Path) -> bool {
    is_regular_file_no_symlink(&dir.join("SKILL.md"))
        || (is_regular_file_no_symlink(&dir.join("manifest.json"))
            && dir.join("evals").is_dir())
}

fn is_regular_file_no_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| m.is_file() && !m.file_type().is_symlink())
        .unwrap_or(false)
}

fn discover_skill_dirs_recursive(
    root: &Path,
    dir: &Path,
    skill_dirs: &mut Vec<PathBuf>,
    extra_text_files: &mut Vec<PathBuf>,
    issues: &mut Vec<AuditIssue>,
) -> Result<()> {
    let read_dir = fs::read_dir(dir)
        .map_err(|err| Diagnostic::io("read directory during audit", Some(dir), &err))?;

    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry_res in read_dir {
        entries.push(
            entry_res
                .map_err(|err| Diagnostic::io("list directory entry during audit", Some(dir), &err))?,
        );
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| Diagnostic::io("inspect entry metadata during audit", Some(&path), &err))?;

        if meta.file_type().is_symlink() {
            issues.push(AuditIssue {
                relative_path: to_rel_posix(root, &path),
                line: 1,
                problem: "Symbolic link found inside output directory.".to_string(),
                fix: "Remove the symbolic link and replace it with a regular file or folder."
                    .to_string(),
            });
            continue;
        }

        if meta.is_dir() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            // Skip raw Phase 3 chapter JSON folder when locating assembled skills.
            if name == "chapters" {
                continue;
            }
            if looks_like_skill_dir(&path) {
                skill_dirs.push(path);
            } else {
                discover_skill_dirs_recursive(root, &path, skill_dirs, extra_text_files, issues)?;
            }
        } else if meta.is_file() {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if matches!(name.as_str(), "book.json" | "router.json" | "skill_router.md") {
                extra_text_files.push(path);
            }
        }
    }

    Ok(())
}

fn audit_single_skill(
    audit_root: &Path,
    skill_dir: &Path,
    issues: &mut Vec<AuditIssue>,
) -> Result<()> {
    // 1. Check SKILL.md exists, <= 500 lines, YAML front matter, ## Use When, ## NOT For, and links.
    let skill_md_path = skill_dir.join("SKILL.md");
    let skill_md_rel = to_rel_posix(audit_root, &skill_md_path);
    match fs::symlink_metadata(&skill_md_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            issues.push(AuditIssue {
                relative_path: skill_md_rel,
                line: 1,
                problem: "SKILL.md is a symbolic link.".to_string(),
                fix: "Replace SKILL.md with a regular markdown file.".to_string(),
            });
        }
        Ok(meta) if meta.is_file() => {
            let content = fs::read_to_string(&skill_md_path)
                .map_err(|err| Diagnostic::io("read SKILL.md", Some(&skill_md_path), &err))?;
            check_skill_md_structure(&skill_md_rel, &content, issues);
            check_markdown_links(audit_root, skill_dir, &skill_md_path, &content, issues);
        }
        _ => {
            issues.push(AuditIssue {
                relative_path: skill_md_rel,
                line: 1,
                problem: "SKILL.md is missing from this skill folder.".to_string(),
                fix: "Generate or restore SKILL.md with YAML front matter and '## Use When' / '## NOT For' sections."
                    .to_string(),
            });
        }
    }

    // 2. Check references/ depth <= 1 and validate links inside references/*.md.
    check_references_dir(audit_root, skill_dir, issues)?;

    // 3. Check evals/evals.json is valid JSON with non-empty positive and near_miss arrays.
    check_evals_file(audit_root, skill_dir, issues)?;

    // 4. Scan all text files inside the skill folder for leaked credentials or machine paths (and symlinks).
    scan_skill_tree_for_leaks_and_symlinks(audit_root, skill_dir, issues)?;

    Ok(())
}

fn check_skill_md_structure(rel_path: &str, content: &str, issues: &mut Vec<AuditIssue>) {
    let stripped = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    let lines: Vec<&str> = stripped.lines().collect();

    if lines.len() > MAX_SKILL_MD_LINES {
        issues.push(AuditIssue {
            relative_path: rel_path.to_string(),
            line: MAX_SKILL_MD_LINES + 1,
            problem: format!(
                "SKILL.md has {} lines, exceeding the {}-line AlterLab limit.",
                lines.len(),
                MAX_SKILL_MD_LINES
            ),
            fix: format!(
                "Move detailed frameworks, decision rules, or glossary items into flat references/*.md files and link them so SKILL.md stays at or under {} lines.",
                MAX_SKILL_MD_LINES
            ),
        });
    }

    // Validate YAML front matter.
    let mut front_matter_end_line: Option<usize> = None;
    let mut has_name = false;
    let mut has_description = false;

    if lines.first().map(|l| l.trim()) == Some("---") {
        for (idx, line) in lines.iter().enumerate().skip(1) {
            let trimmed = line.trim();
            if trimmed == "---" {
                front_matter_end_line = Some(idx);
                break;
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                let k = key.trim();
                let v = val.trim().trim_matches(|c| c == '"' || c == '\'').trim();
                if k == "name" && !v.is_empty() {
                    has_name = true;
                } else if k == "description" && !v.is_empty() {
                    has_description = true;
                }
            }
        }
    }

    if front_matter_end_line.is_none() {
        issues.push(AuditIssue {
            relative_path: rel_path.to_string(),
            line: 1,
            problem: "SKILL.md is missing valid YAML front matter delimited by --- lines."
                .to_string(),
            fix: "Add a YAML front matter block at line 1 of SKILL.md with 'name:' and 'description:' enclosed between --- lines."
                .to_string(),
        });
    } else {
        if !has_name {
            issues.push(AuditIssue {
                relative_path: rel_path.to_string(),
                line: 2,
                problem: "SKILL.md YAML front matter is missing a non-empty 'name' field."
                    .to_string(),
                fix: "Add 'name: <skill-slug>' inside the YAML front matter at the top of SKILL.md."
                    .to_string(),
            });
        }
        if !has_description {
            issues.push(AuditIssue {
                relative_path: rel_path.to_string(),
                line: 2,
                problem: "SKILL.md YAML front matter is missing a non-empty 'description' field."
                    .to_string(),
                fix: "Add 'description: \"<one-line summary>\"' inside the YAML front matter at the top of SKILL.md."
                    .to_string(),
            });
        }
    }

    // Validate explicit "## Use When" and "## NOT For" headings outside fenced code blocks.
    let mut in_fence = false;
    let mut has_use_when = false;
    let mut has_not_for = false;

    for line in &lines {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed == "## Use When" {
            has_use_when = true;
        } else if trimmed == "## NOT For" {
            has_not_for = true;
        }
    }

    if !has_use_when {
        issues.push(AuditIssue {
            relative_path: rel_path.to_string(),
            line: 1,
            problem: "SKILL.md is missing the required '## Use When' section.".to_string(),
            fix: "Add a '## Use When' heading with concrete bullet points explaining when an agent should load this skill."
                .to_string(),
        });
    }
    if !has_not_for {
        issues.push(AuditIssue {
            relative_path: rel_path.to_string(),
            line: 1,
            problem: "SKILL.md is missing the required '## NOT For' section.".to_string(),
            fix: "Add a '## NOT For' heading with bullet points explaining when an agent must NOT use this skill."
                .to_string(),
        });
    }
}

fn check_references_dir(
    audit_root: &Path,
    skill_dir: &Path,
    issues: &mut Vec<AuditIssue>,
) -> Result<()> {
    let refs_dir = skill_dir.join("references");
    let meta = match fs::symlink_metadata(&refs_dir) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };

    if meta.file_type().is_symlink() {
        issues.push(AuditIssue {
            relative_path: to_rel_posix(audit_root, &refs_dir),
            line: 1,
            problem: "references/ is a symbolic link.".to_string(),
            fix: "Replace references/ with a regular directory containing flat *.md files."
                .to_string(),
        });
        return Ok(());
    }

    if !meta.is_dir() {
        issues.push(AuditIssue {
            relative_path: to_rel_posix(audit_root, &refs_dir),
            line: 1,
            problem: "references exists but is not a directory.".to_string(),
            fix: "Remove the file named 'references' and create a references/ folder for *.md files."
                .to_string(),
        });
        return Ok(());
    }

    let read_dir = fs::read_dir(&refs_dir)
        .map_err(|err| Diagnostic::io("read references directory", Some(&refs_dir), &err))?;

    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry_res in read_dir {
        entries.push(
            entry_res
                .map_err(|err| Diagnostic::io("list references entry", Some(&refs_dir), &err))?,
        );
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let rel = to_rel_posix(audit_root, &path);
        let entry_meta = fs::symlink_metadata(&path)
            .map_err(|err| Diagnostic::io("inspect references entry", Some(&path), &err))?;

        if entry_meta.file_type().is_symlink() {
            issues.push(AuditIssue {
                relative_path: rel,
                line: 1,
                problem: "references/ contains a symbolic link.".to_string(),
                fix: "Remove the symbolic link and place a regular .md file directly in references/."
                    .to_string(),
            });
            continue;
        }

        if entry_meta.is_dir() {
            issues.push(AuditIssue {
                relative_path: rel,
                line: 1,
                problem: "references/ exceeds the maximum depth of 1 because it contains a nested subfolder."
                    .to_string(),
                fix: "Move all reference markdown files directly into references/*.md and delete the nested subfolder."
                    .to_string(),
            });
            continue;
        }

        let is_md = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("md"))
            .unwrap_or(false);
        if !is_md {
            issues.push(AuditIssue {
                relative_path: rel,
                line: 1,
                problem: "references/ contains a non-markdown file (only references/*.md files are allowed)."
                    .to_string(),
                fix: "Move non-markdown files to assets/, scripts/, templates/, or data/ and update any links."
                    .to_string(),
            });
            continue;
        }

        if let Ok(content) = fs::read_to_string(&path) {
            check_markdown_links(audit_root, skill_dir, &path, &content, issues);
        }
    }

    Ok(())
}

fn check_markdown_links(
    audit_root: &Path,
    skill_dir: &Path,
    md_path: &Path,
    content: &str,
    issues: &mut Vec<AuditIssue>,
) {
    let md_rel = to_rel_posix(audit_root, md_path);
    let md_dir = md_path.parent().unwrap_or(skill_dir);
    let mut in_fence = false;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }

        for raw_target in extract_markdown_link_targets(line) {
            let cleaned = clean_markdown_target(&raw_target);
            if cleaned.is_empty()
                || cleaned.starts_with('#')
                || cleaned.starts_with("http://")
                || cleaned.starts_with("https://")
                || cleaned.starts_with("mailto:")
                || cleaned.starts_with("data:")
            {
                continue;
            }

            if is_absolute_or_drive_link(&cleaned) {
                issues.push(AuditIssue {
                    relative_path: md_rel.clone(),
                    line: line_no,
                    problem: format!(
                        "Link '{}' uses an absolute path instead of a relative path.",
                        cleaned
                    ),
                    fix: "Replace the absolute link with a relative forward-slash path inside this skill folder."
                        .to_string(),
                });
                continue;
            }

            let resolved = normalize_lexical_join(md_dir, &cleaned);
            let normalized_skill_root = normalize_lexical_path(skill_dir);
            let escapes_skill = !resolved.starts_with(&normalized_skill_root)
                || resolved
                    .strip_prefix(&normalized_skill_root)
                    .map(|rel| rel.components().any(|c| matches!(c, Component::ParentDir)))
                    .unwrap_or(true);
            if escapes_skill {
                issues.push(AuditIssue {
                    relative_path: md_rel.clone(),
                    line: line_no,
                    problem: format!(
                        "Relative link '{}' escapes outside the skill folder.",
                        cleaned
                    ),
                    fix: "Keep all referenced assets, scripts, templates, databases, and markdown files inside the skill folder."
                        .to_string(),
                });
                continue;
            }

            match fs::symlink_metadata(&resolved) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    issues.push(AuditIssue {
                        relative_path: md_rel.clone(),
                        line: line_no,
                        problem: format!(
                            "Relative link '{}' points to a symbolic link.",
                            cleaned
                        ),
                        fix: format!(
                            "Replace the symbolic link at '{}' with a regular file.",
                            cleaned
                        ),
                    });
                }
                Ok(_) => {}
                Err(_) => {
                    issues.push(AuditIssue {
                        relative_path: md_rel.clone(),
                        line: line_no,
                        problem: format!(
                            "Broken relative link '{}': target file does not exist on disk.",
                            cleaned
                        ),
                        fix: format!(
                            "Create or copy the missing file at '{}' or update/remove the broken link in {}.",
                            cleaned, md_rel
                        ),
                    });
                }
            }
        }
    }
}

fn extract_markdown_link_targets(line: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut in_backticks = false;

    while i < len {
        if bytes[i] == b'`' {
            in_backticks = !in_backticks;
            i += 1;
            continue;
        }
        if in_backticks {
            i += 1;
            continue;
        }

        if bytes[i] == b'[' {
            // Find matching ']'
            let mut j = i + 1;
            let mut bracket_depth = 1usize;
            while j < len && bracket_depth > 0 {
                if bytes[j] == b'\\' && j + 1 < len {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'[' {
                    bracket_depth += 1;
                } else if bytes[j] == b']' {
                    bracket_depth -= 1;
                }
                j += 1;
            }
            if bracket_depth == 0 && j < len && bytes[j] == b'(' {
                let start = j + 1;
                let mut k = start;
                let mut paren_depth = 1usize;
                while k < len && paren_depth > 0 {
                    if bytes[k] == b'\\' && k + 1 < len {
                        k += 2;
                        continue;
                    }
                    if bytes[k] == b'(' {
                        paren_depth += 1;
                    } else if bytes[k] == b')' {
                        paren_depth -= 1;
                        if paren_depth == 0 {
                            break;
                        }
                    }
                    k += 1;
                }
                if paren_depth == 0 {
                    if let Ok(raw) = std::str::from_utf8(&bytes[start..k]) {
                        targets.push(raw.to_string());
                    }
                    i = k + 1;
                    continue;
                }
            }
        }
        i += 1;
    }

    targets
}

fn clean_markdown_target(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_title = if let Some(rest) = trimmed.strip_prefix('<') {
        rest.split('>').next().unwrap_or("").trim()
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    };
    let no_frag = without_title.split('#').next().unwrap_or("");
    let no_query = no_frag.split('?').next().unwrap_or("");
    no_query.trim().to_string()
}

fn is_absolute_or_drive_link(target: &str) -> bool {
    if target.starts_with('/') || target.starts_with('\\') {
        return true;
    }
    let bytes = target.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn normalize_lexical_join(base: &Path, rel: &str) -> PathBuf {
    let mut joined = base.to_path_buf();
    for part in rel.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        joined.push(part);
    }
    normalize_lexical_path(&joined)
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn check_evals_file(
    audit_root: &Path,
    skill_dir: &Path,
    issues: &mut Vec<AuditIssue>,
) -> Result<()> {
    let evals_path = skill_dir.join("evals").join("evals.json");
    let rel = to_rel_posix(audit_root, &evals_path);

    let meta = match fs::symlink_metadata(&evals_path) {
        Ok(m) => m,
        Err(_) => {
            issues.push(AuditIssue {
                relative_path: rel,
                line: 1,
                problem: "evals/evals.json is missing.".to_string(),
                fix: "Run skill_builder build to generate day-one trigger evals at evals/evals.json with non-empty 'positive' and 'near_miss' arrays."
                    .to_string(),
            });
            return Ok(());
        }
    };

    if meta.file_type().is_symlink() || !meta.is_file() {
        issues.push(AuditIssue {
            relative_path: rel,
            line: 1,
            problem: "evals/evals.json is not a regular file.".to_string(),
            fix: "Replace evals/evals.json with a regular JSON file containing 'positive' and 'near_miss' arrays."
                .to_string(),
        });
        return Ok(());
    }

    let raw = fs::read_to_string(&evals_path)
        .map_err(|err| Diagnostic::io("read evals/evals.json", Some(&evals_path), &err))?;

    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            issues.push(AuditIssue {
                relative_path: rel,
                line: 1,
                problem: format!("evals/evals.json is not valid JSON ({}).", err),
                fix: "Repair the JSON syntax in evals/evals.json or regenerate it with skill_builder build."
                    .to_string(),
            });
            return Ok(());
        }
    };

    for field in ["positive", "near_miss"] {
        match parsed.get(field).and_then(|v| v.as_array()) {
            Some(arr) if !arr.is_empty() => {
                let all_valid = arr.iter().all(|item| {
                    let p = item
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    let w = item
                        .get("why")
                        .and_then(|v| v.as_str())
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                    p && w
                });
                if !all_valid {
                    issues.push(AuditIssue {
                        relative_path: rel.clone(),
                        line: 1,
                        problem: format!(
                            "evals/evals.json '{}' array contains an item missing non-empty 'prompt' or 'why' strings.",
                            field
                        ),
                        fix: format!(
                            "Ensure every entry in '{}' inside evals/evals.json has non-empty 'prompt' and 'why' strings.",
                            field
                        ),
                    });
                }
            }
            _ => {
                issues.push(AuditIssue {
                    relative_path: rel.clone(),
                    line: 1,
                    problem: format!(
                        "evals/evals.json is missing a non-empty '{}' array.",
                        field
                    ),
                    fix: format!(
                        "Add at least one (recommended 3+) {{\"prompt\": ..., \"why\": ...}} entry to '{}' in evals/evals.json.",
                        field
                    ),
                });
            }
        }
    }

    Ok(())
}

fn scan_skill_tree_for_leaks_and_symlinks(
    audit_root: &Path,
    dir: &Path,
    issues: &mut Vec<AuditIssue>,
) -> Result<()> {
    let read_dir = fs::read_dir(dir)
        .map_err(|err| Diagnostic::io("read skill directory for leak scan", Some(dir), &err))?;

    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry_res in read_dir {
        entries.push(
            entry_res
                .map_err(|err| Diagnostic::io("list skill entry for leak scan", Some(dir), &err))?,
        );
    }
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| Diagnostic::io("inspect skill entry for leak scan", Some(&path), &err))?;
        if meta.file_type().is_symlink() {
            // Avoid duplicating symlink warnings already reported on SKILL.md / references/.
            let rel = to_rel_posix(audit_root, &path);
            if !issues.iter().any(|i| i.relative_path == rel && i.problem.contains("symbolic link")) {
                issues.push(AuditIssue {
                    relative_path: rel,
                    line: 1,
                    problem: "Skill folder contains a symbolic link.".to_string(),
                    fix: "Remove the symbolic link and store a regular file instead.".to_string(),
                });
            }
            continue;
        }
        if meta.is_dir() {
            scan_skill_tree_for_leaks_and_symlinks(audit_root, &path, issues)?;
        } else if meta.is_file() {
            scan_file_for_leaks(audit_root, &path, issues)?;
        }
    }

    Ok(())
}

fn scan_file_for_leaks(
    audit_root: &Path,
    file_path: &Path,
    issues: &mut Vec<AuditIssue>,
) -> Result<()> {
    if is_known_binary_extension(file_path) {
        return Ok(());
    }

    let bytes = fs::read(file_path)
        .map_err(|err| Diagnostic::io("read text file for hygiene scan", Some(file_path), &err))?;
    if bytes.contains(&0u8) {
        return Ok(());
    }
    let text = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(_) => return Ok(()),
    };

    let rel = to_rel_posix(audit_root, file_path);

    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if let Some((kind, fix)) = detect_leaked_machine_path(line) {
            issues.push(AuditIssue {
                relative_path: rel.clone(),
                line: line_no,
                problem: format!("Hardcoded machine path detected ({}).", kind),
                fix: fix.to_string(),
            });
        }
        if let Some((kind, fix)) = detect_leaked_credential(line) {
            issues.push(AuditIssue {
                relative_path: rel.clone(),
                line: line_no,
                problem: format!("Possible leaked credential or key detected ({}).", kind),
                fix: fix.to_string(),
            });
        }
    }

    Ok(())
}

fn is_known_binary_extension(path: &Path) -> bool {
    let ext = match path.extension().and_then(|e| e.to_str()) {
        Some(e) => e.to_ascii_lowercase(),
        None => return false,
    };
    matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "db"
            | "sqlite"
            | "sqlite3"
            | "zip"
            | "pdf"
            | "woff"
            | "woff2"
            | "ttf"
            | "otf"
            | "bin"
            | "exe"
            | "dll"
            | "so"
            | "dylib"
    )
}

fn detect_leaked_machine_path(line: &str) -> Option<(&'static str, &'static str)> {
    // 1. Windows drive-letter path: any [A-Za-z]:\ preceded by start-of-line or non-alphanumeric.
    let bytes = line.as_bytes();
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i].is_ascii_alphabetic() && bytes[i + 1] == b':' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if !prev_ok {
                continue;
            }
            if bytes[i + 2] == b'\\' {
                return Some((
                    "Windows drive-letter path",
                    "Remove the hardcoded drive-letter path and use a relative path or placeholder instead.",
                ));
            }
            if bytes[i + 2] == b'/' {
                let after = &line[i + 3..];
                let lower_after = after.to_ascii_lowercase();
                if lower_after.starts_with("users/")
                    || lower_after.starts_with("windows/")
                    || lower_after.starts_with("program ")
                    || lower_after.starts_with("programdata/")
                    || lower_after.starts_with("home/")
                {
                    return Some((
                        "Windows drive-letter path",
                        "Remove the hardcoded drive-letter path and use a relative path or placeholder instead.",
                    ));
                }
            }
        }
    }

    // 2. macOS /Users/ or Linux /home/ home-directory paths.
    for (needle, label) in [
        ("/Users/", "macOS /Users/ home path"),
        ("/home/", "Linux /home/ home path"),
    ] {
        if has_path_token(line, needle) {
            return Some((
                label,
                "Remove the hardcoded local home directory path and replace it with a relative path or generic placeholder.",
            ));
        }
    }

    None
}

fn has_path_token(line: &str, needle: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(needle) {
        let idx = offset + rel;
        let prev_ok = idx == 0
            || !line.as_bytes()[idx - 1].is_ascii_alphanumeric()
                && line.as_bytes()[idx - 1] != b'_';
        if prev_ok {
            return true;
        }
        offset = idx + needle.len();
    }
    false
}

fn detect_leaked_credential(line: &str) -> Option<(&'static str, &'static str)> {
    // 1. Private-key PEM headers.
    if line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
        return Some((
            "private-key PEM header",
            "Remove the private key material immediately and rotate the compromised key.",
        ));
    }

    // 2. Common provider API-key shapes.
    if has_prefixed_token(line, "sk-", 20, is_key_token_char) {
        return Some((
            "sk- style API key",
            "Remove the API key from the file and replace it with an environment variable placeholder.",
        ));
    }
    for prefix in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"] {
        if has_prefixed_token(line, prefix, 20, is_key_token_char) {
            return Some((
                "personal access token shape",
                "Remove the token from the file and replace it with an environment variable placeholder.",
            ));
        }
    }
    if has_aws_access_key(line) {
        return Some((
            "cloud access key ID shape",
            "Remove the cloud access key ID from the file and use a placeholder instead.",
        ));
    }
    if has_prefixed_token(line, "AIza", 30, is_key_token_char) {
        return Some((
            "provider API key shape",
            "Remove the API key from the file and replace it with a placeholder.",
        ));
    }
    for prefix in ["xoxb-", "xoxp-", "xoxa-", "xoxr-"] {
        if has_prefixed_token(line, prefix, 10, is_key_token_char) {
            return Some((
                "workspace API token shape",
                "Remove the API token from the file and replace it with a placeholder.",
            ));
        }
    }

    // 3. Auth header token pattern (constructed via concat! so this source stays clean).
    let lower = line.to_ascii_lowercase();
    let auth_prefix = concat!("b", "earer ");
    if let Some(idx) = lower.find(auth_prefix) {
        let after = &line[idx + auth_prefix.len()..];
        let token_len = after
            .bytes()
            .take_while(|&b| is_key_token_char(b) || b == b'.' || b == b'+' || b == b'/')
            .count();
        let token = &after[..token_len];
        if token_len >= 16 && !is_placeholder_value(token) {
            return Some((
                "auth header token",
                "Remove the hardcoded authorization token and read it from local configuration at runtime.",
            ));
        }
    }

    // 4. Hardcoded key/token assignments (constructed via concat! so this source stays clean).
    let assignment_keys = [
        concat!("api", "_", "key"),
        concat!("api", "_", "token"),
        concat!("access", "_", "token"),
        concat!("client", "_", "s", "ecret"),
        concat!("s", "ecret", "_", "key"),
    ];
    for key_name in assignment_keys {
        if has_hardcoded_assignment(&lower, line, key_name) {
            return Some((
                "hardcoded key or token assignment",
                "Remove the hardcoded credential value and replace it with a placeholder or environment variable.",
            ));
        }
    }

    None
}

fn is_key_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn has_prefixed_token(
    line: &str,
    prefix: &str,
    min_suffix_len: usize,
    is_char: fn(u8) -> bool,
) -> bool {
    let bytes = line.as_bytes();
    let mut offset = 0usize;
    while let Some(rel) = line[offset..].find(prefix) {
        let idx = offset + rel;
        let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        if prev_ok {
            let suffix = &line[idx + prefix.len()..];
            let count = suffix.bytes().take_while(|&b| is_char(b)).count();
            if count >= min_suffix_len {
                let candidate = &suffix[..count];
                if !is_placeholder_value(candidate) {
                    return true;
                }
            }
        }
        offset = idx + prefix.len();
    }
    false
}

fn has_aws_access_key(line: &str) -> bool {
    let bytes = line.as_bytes();
    for prefix in ["AKIA", "ASIA"] {
        let mut offset = 0usize;
        while let Some(rel) = line[offset..].find(prefix) {
            let idx = offset + rel;
            let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
            let end = idx + 20;
            if prev_ok && end <= bytes.len() {
                let next_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
                let tail = &bytes[idx + 4..end];
                if next_ok
                    && tail
                        .iter()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                {
                    return true;
                }
            }
            offset = idx + 4;
        }
    }
    false
}

fn has_hardcoded_assignment(lower_line: &str, orig_line: &str, key_name: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = lower_line[offset..].find(key_name) {
        let idx = offset + rel;
        let prev_ok = idx == 0 || !lower_line.as_bytes()[idx - 1].is_ascii_alphanumeric();
        if prev_ok {
            let after = orig_line[idx + key_name.len()..].trim_start();
            let after_quote = after.trim_start_matches(['"', '\'']).trim_start();
            if let Some(sep_rest) = after_quote
                .strip_prefix('=')
                .or_else(|| after_quote.strip_prefix(':'))
            {
                let val_raw = sep_rest.trim_start();
                let val = if let Some(rest) = val_raw.strip_prefix('"') {
                    rest.split('"').next().unwrap_or("")
                } else if let Some(rest) = val_raw.strip_prefix('\'') {
                    rest.split('\'').next().unwrap_or("")
                } else {
                    val_raw
                        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
                        .next()
                        .unwrap_or("")
                };
                if val.len() >= 12
                    && !is_placeholder_value(val)
                    && val.bytes().any(|b| b.is_ascii_digit() || b.is_ascii_alphabetic())
                {
                    return true;
                }
            }
        }
        offset = idx + key_name.len();
    }
    false
}

fn is_placeholder_value(val: &str) -> bool {
    let upper = val.to_ascii_uppercase();
    upper.contains("YOUR_")
        || upper.contains("EXAMPLE")
        || upper.contains("PLACEHOLDER")
        || upper.contains("CHANGEME")
        || upper.contains("DUMMY")
        || upper.starts_with('<')
        || upper.starts_with('$')
        || upper.starts_with("ENV[")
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
    fn detects_machine_paths_and_credentials_without_false_positives() {
        let win_path = concat!("C:", "\\", "Users", "\\", "alice", "\\", "docs");
        assert!(detect_leaked_machine_path(win_path).is_some());
        assert!(detect_leaked_machine_path("See /Users/alice/project for details").is_some());
        assert!(detect_leaked_machine_path("Path: /home/bob/data").is_some());
        assert!(detect_leaked_machine_path("See assets/diagram.png and std::vector<int>").is_none());

        let pem = concat!("-----BEGIN RSA ", "PRIVATE KEY-----");
        assert!(detect_leaked_credential(pem).is_some());

        let fake_sk = concat!("sk-", "1234567890abcdefghijklmnop");
        assert!(detect_leaked_credential(fake_sk).is_some());

        assert!(detect_leaked_credential("const int max_size = 1024;").is_none());
    }

    #[test]
    fn extracts_markdown_links_while_ignoring_inline_code() {
        let line = "See ![Diagram](assets/fig.png) and [script](scripts/run.py) but ignore `[x](missing.txt)`.";
        let targets = extract_markdown_link_targets(line);
        assert_eq!(targets, vec!["assets/fig.png", "scripts/run.py"]);
    }
}

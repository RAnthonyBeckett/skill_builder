//! Programming language detection for EPUB code blocks.
//!
//! Resolves language labels in two stages:
//! 1. Explicit element attributes (`class`, `data-lang`, `data-language`, `lang`),
//!    treating generic styling classes such as `source-code`, `programlisting`,
//!    `code`, and `screen` as code-block markers without implying a language.
//! 2. Content-based token scoring when no attribute names a language. A candidate
//!    is chosen only when it reaches [`LANG_DETECT_MIN_SCORE`] and leads the
//!    runner-up by at least [`LANG_DETECT_MIN_MARGIN`]; otherwise `"unknown"` is returned.

/// Minimum content score required before assigning a detected language.
pub const LANG_DETECT_MIN_SCORE: i32 = 4;

/// Minimum score lead the best candidate must hold over the runner-up.
pub const LANG_DETECT_MIN_MARGIN: i32 = 2;

/// Generic HTML class names that identify a code block without naming a language.
pub const GENERIC_CODE_BLOCK_CLASSES: &[&str] = &[
    "source-code",
    "sourcecode",
    "programlisting",
    "code",
    "screen",
    "code-block",
    "codeblock",
    "code-listing",
    "codelisting",
];

/// Return `true` when an HTML `class` attribute contains a generic code-block class token
/// (such as `"source-code"`, `"programlisting"`, `"code"`, or `"screen"`).
pub fn has_generic_code_class(class_attr: &str) -> bool {
    class_attr
        .split_whitespace()
        .any(is_generic_code_class_token)
}

fn is_generic_code_class_token(token: &str) -> bool {
    let lower = token.trim().to_ascii_lowercase();
    GENERIC_CODE_BLOCK_CLASSES.contains(&lower.as_str())
}

/// Detect programming language from element attributes, falling back to content scoring
/// or `"unknown"`.
pub fn detect_code_language(code_attrs: &[String], pre_attrs: &[String], code: &str) -> String {
    for attr in code_attrs.iter().chain(pre_attrs.iter()) {
        if let Some(lang) = parse_language_from_attr(attr) {
            return lang;
        }
    }
    if let Some(lang) = detect_language_by_content(code) {
        return lang.to_string();
    }
    "unknown".to_string()
}

/// Parse an explicit programming language name from a single attribute value.
///
/// Generic code container classes (`source-code`, `programlisting`, `code`, `screen`)
/// indicate that an element is a code block without implying any language on their own.
pub fn parse_language_from_attr(attr: &str) -> Option<String> {
    let trimmed = attr.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Handle direct single-token values such as data-lang="python" or class="language-cpp".
    if !trimmed.contains(char::is_whitespace) && !trimmed.contains(';') && !trimmed.contains(':') {
        if is_generic_code_class_token(trimmed) {
            return None;
        }
        if let Some(stripped) = strip_lang_prefix(trimmed) {
            return normalize_explicit_language(stripped);
        }
        if let Some(known) = match_known_language_token(trimmed) {
            return Some(known.to_string());
        }
        return None;
    }

    // Split by whitespace and semicolons to handle class lists and SyntaxHighlighter strings.
    let tokens: Vec<&str> = trimmed
        .split(|c: char| c.is_whitespace() || c == ';')
        .filter(|t| !t.is_empty())
        .collect();

    let mut expect_brush_lang = false;
    let mut has_code_marker = false;

    for token in &tokens {
        let lower = token.to_ascii_lowercase();
        if expect_brush_lang {
            let cleaned = lower.trim_matches(|c: char| c == ':' || c == ';');
            if let Some(lang) = normalize_explicit_language(cleaned) {
                return Some(lang);
            }
            expect_brush_lang = false;
        }

        if lower == "brush:" {
            expect_brush_lang = true;
            continue;
        }

        if let Some(rest) = lower.strip_prefix("brush:") {
            let cleaned = rest.trim();
            if let Some(lang) = normalize_explicit_language(cleaned) {
                return Some(lang);
            }
            expect_brush_lang = true;
            continue;
        }

        if is_generic_code_class_token(&lower) || lower == "highlight" || lower == "prettyprint" {
            has_code_marker = true;
            continue;
        }

        if let Some(stripped) = strip_lang_prefix(&lower) {
            if let Some(lang) = normalize_explicit_language(stripped) {
                return Some(lang);
            }
        }
    }

    if has_code_marker {
        for token in &tokens {
            if is_generic_code_class_token(token) {
                continue;
            }
            if let Some(known) = match_known_language_token(token) {
                return Some(known.to_string());
            }
        }
    }

    None
}

fn strip_lang_prefix(token: &str) -> Option<&str> {
    let explicit_prefixes = [
        "language-",
        "lang-",
        "highlight-",
        "language_",
        "lang_",
    ];
    let bytes = token.as_bytes();
    for prefix in explicit_prefixes {
        let plen = prefix.len();
        if bytes.len() > plen && bytes[..plen].eq_ignore_ascii_case(prefix.as_bytes()) {
            let rest = token[plen..].trim();
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }

    // For `code-<suffix>`, only treat `<suffix>` as a language when it matches a known language
    // so styling classes like `code-block` or `code-listing` never become fake language names.
    if bytes.len() > 5 && bytes[..5].eq_ignore_ascii_case(b"code-") {
        let rest = token[5..].trim();
        if match_known_language_token(rest).is_some() {
            return Some(rest);
        }
    }

    None
}

fn normalize_explicit_language(raw: &str) -> Option<String> {
    let cleaned = raw.trim().to_ascii_lowercase();
    if cleaned.is_empty()
        || matches!(
            cleaned.as_str(),
            "none" | "plain" | "plaintext" | "text" | "unknown" | "default" | "nohighlight"
        )
    {
        return None;
    }
    if let Some(known) = match_known_language_token(&cleaned) {
        return Some(known.to_string());
    }
    Some(cleaned)
}

fn match_known_language_token(token: &str) -> Option<&'static str> {
    match token.to_ascii_lowercase().as_str() {
        "cpp" | "c++" | "cxx" | "cc" | "hpp" => Some("cpp"),
        "python" | "py" | "python3" => Some("python"),
        "rust" | "rs" => Some("rust"),
        "javascript" | "js" | "ecmascript" => Some("javascript"),
        "typescript" | "ts" => Some("typescript"),
        "bash" | "sh" | "shell" | "zsh" => Some("bash"),
        "console" | "terminal" | "cmd" | "powershell" => Some("console"),
        "csharp" | "cs" | "c#" => Some("csharp"),
        "c" => Some("c"),
        "java" => Some("java"),
        "go" | "golang" => Some("go"),
        "sql" => Some("sql"),
        "json" => Some("json"),
        "ini" | "cfg" | "conf" | "config" => Some("ini"),
        "yaml" | "yml" => Some("yaml"),
        "xml" => Some("xml"),
        "html" | "xhtml" => Some("html"),
        "css" => Some("css"),
        "ruby" | "rb" => Some("ruby"),
        "lua" => Some("lua"),
        "glsl" => Some("glsl"),
        "hlsl" => Some("hlsl"),
        "wgsl" => Some("wgsl"),
        "cmake" => Some("cmake"),
        _ => None,
    }
}

/// Score candidate programming languages purely from code text.
///
/// Returns `Some(language)` only when the top candidate scores at least
/// [`LANG_DETECT_MIN_SCORE`] and beats the second-best candidate by at least
/// [`LANG_DETECT_MIN_MARGIN`].
pub fn detect_language_by_content(code: &str) -> Option<&'static str> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return None;
    }

    let js_score = score_javascript(trimmed);
    let ts_score = score_typescript(trimmed, js_score);

    let candidates: [(&'static str, i32); 14] = [
        ("cpp", score_cpp(trimmed)),
        ("c", score_c(trimmed)),
        ("csharp", score_csharp(trimmed)),
        ("python", score_python(trimmed)),
        ("console", score_console(trimmed)),
        ("ini", score_ini(trimmed)),
        ("json", score_json(trimmed)),
        ("xml", score_xml(trimmed)),
        ("html", score_html(trimmed)),
        ("hlsl", score_hlsl(trimmed)),
        ("glsl", score_glsl(trimmed)),
        ("lua", score_lua(trimmed)),
        ("javascript", js_score),
        ("typescript", ts_score),
    ];

    // Also evaluate Rust and SQL so those technical books continue to classify cleanly.
    let extra_candidates: [(&'static str, i32); 2] = [
        ("rust", score_rust(trimmed)),
        ("sql", score_sql(trimmed)),
    ];

    let mut best_lang: Option<&'static str> = None;
    let mut best_score = 0i32;
    let mut second_score = 0i32;

    for (lang, score) in candidates.into_iter().chain(extra_candidates) {
        if score > best_score {
            second_score = best_score;
            best_score = score;
            best_lang = Some(lang);
        } else if score > second_score {
            second_score = score;
        }
    }

    if best_score >= LANG_DETECT_MIN_SCORE && (best_score - second_score) >= LANG_DETECT_MIN_MARGIN {
        best_lang
    } else {
        None
    }
}

fn score_cpp(code: &str) -> i32 {
    let mut score = 0;

    if code.contains("#include <") {
        score += 4;
    } else if code.contains("#include \"") {
        score += 2;
    }

    if code.contains("std::") && !code.contains("use std::") {
        score += 5;
    }
    if has_scope_resolution(code) && !code.contains("use std::") {
        score += 3;
    }
    if code.contains("template<") || code.contains("template <") {
        score += 5;
    }
    if has_cpp_inheritance(code) {
        score += 4;
    }
    if code.contains("->") && !has_word(code, "fn") {
        score += 2;
    }
    if has_word(code, "nullptr") {
        score += 4;
    }
    if has_word(code, "constexpr") {
        score += 4;
    }
    if has_word(code, "typename") {
        score += 3;
    }
    if has_word(code, "virtual") {
        score += 2;
    }
    if has_word(code, "override") && !has_csharp_override_order(code) {
        score += 3;
    }
    if code.contains("cout <<") || code.contains("cerr <<") {
        score += 4;
    }
    if code.contains("#pragma once") {
        score += 3;
    }
    if has_access_specifier_label(code) {
        score += 2;
    }
    if code.contains("namespace ") && code.contains('{') {
        score += 2;
    }
    if has_word(code, "const") && code.contains('&') && code.contains('(') {
        score += 2;
    }
    if has_word(code, "auto") && code.contains('=') && code.contains(';') {
        score += 2;
    }

    let macro_calls = count_all_caps_macro_calls(code);
    if macro_calls > 0 {
        score += (3 + (macro_calls as i32 - 1)).min(5);
    }

    score
}

fn score_c(code: &str) -> i32 {
    let mut score = 0;

    let std_c_headers = [
        "<stdio.h>",
        "<stdlib.h>",
        "<stdint.h>",
        "<string.h>",
        "<math.h>",
        "<stdbool.h>",
        "<stddef.h>",
        "<unistd.h>",
        "<errno.h>",
    ];
    if std_c_headers.iter().any(|h| code.contains(h)) {
        score += 5;
    } else if code.contains("#include \"") {
        score += 3;
    }

    if code.contains("printf(")
        || code.contains("fprintf(")
        || code.contains("snprintf(")
        || code.contains("scanf(")
    {
        score += 3;
    }
    if code.contains("malloc(")
        || code.contains("calloc(")
        || code.contains("realloc(")
        || code.contains("free(")
    {
        score += 3;
    }
    if code.contains("typedef struct") {
        score += 4;
    }
    if code.contains("sizeof(") {
        score += 2;
    }
    if has_word(code, "NULL") && !has_word(code, "nullptr") {
        score += 2;
    }
    if code.contains("int main(") {
        score += 2;
    }
    if code.contains("#define ") {
        score += 2;
    }
    if code.contains("->") && !has_word(code, "fn") {
        score += 1;
    }

    score
}

fn score_csharp(code: &str) -> i32 {
    let mut score = 0;

    if code.contains("using System") {
        score += 5;
    }
    let has_using_directive = code.lines().any(|line| {
        let t = line.trim();
        t.starts_with("using ")
            && t.ends_with(';')
            && !t.starts_with("using namespace ")
            && !t.contains("::")
    });
    if has_using_directive {
        score += 3;
    }
    if code.contains("namespace ") {
        score += 2;
    }
    if [
        "public class ",
        "private class ",
        "internal class ",
        "sealed class ",
        "abstract class ",
        "static class ",
    ]
    .iter()
    .any(|kw| code.contains(kw))
    {
        score += 4;
    }
    if ["public struct ", "public interface ", "public enum "]
        .iter()
        .any(|kw| code.contains(kw))
    {
        score += 3;
    }
    if code.contains("get;") && code.contains("set;") {
        score += 5;
    }
    if code.contains("Console.WriteLine") || code.contains("Console.Write(") {
        score += 4;
    }
    if code.contains("async Task") || code.contains("Task<") {
        score += 3;
    }
    if has_csharp_override_order(code) {
        score += 3;
    }
    if has_word(code, "string") && code.contains(';') && !code.contains("std::string") {
        score += 2;
    }
    if code.contains("var ") && code.contains("new ") && code.contains(';') {
        score += 2;
    }

    score
}

fn score_python(code: &str) -> i32 {
    let mut score = 0;

    let has_def = code.lines().any(|line| {
        let t = line.trim();
        (t.starts_with("def ") || t.starts_with("async def ")) && t.ends_with(':')
    });
    if has_def {
        score += 5;
    }

    let has_class = code.lines().any(|line| {
        let t = line.trim();
        t.starts_with("class ") && t.ends_with(':')
    });
    if has_class {
        score += 4;
    }

    let has_import = code.lines().any(|line| {
        let t = line.trim();
        (t.starts_with("import ") || (t.starts_with("from ") && t.contains(" import ")))
            && !t.ends_with(';')
            && !t.contains(" from '")
            && !t.contains(" from \"")
    });
    if has_import {
        score += 3;
    }

    if code.contains("self.") {
        score += 4;
    }

    let has_elif = code.lines().any(|line| {
        let t = line.trim();
        t.starts_with("elif ") && t.ends_with(':')
    });
    if has_elif {
        score += 4;
    }

    if code.contains("if __name__ ==") {
        score += 5;
    }

    let colon_blocks = code
        .lines()
        .filter(|line| {
            let t = line.trim();
            t.ends_with(':')
                && (t.starts_with("if ")
                    || t.starts_with("for ")
                    || t.starts_with("while ")
                    || t.starts_with("with ")
                    || t.starts_with("except ")
                    || t == "else:"
                    || t == "try:"
                    || t == "finally:"
                    || t == "except:")
        })
        .count();
    if colon_blocks >= 2 {
        score += 4;
    } else if colon_blocks == 1 {
        score += 2;
    }

    let semicolon_lines = code
        .lines()
        .filter(|line| line.trim().ends_with(';'))
        .count();
    if semicolon_lines == 0 {
        if code.contains("print(") {
            score += 2;
        }
        if has_word(code, "None") || has_word(code, "True") || has_word(code, "False") {
            score += 2;
        }
    } else if semicolon_lines >= 2 && code.contains('{') && code.contains('}') {
        score -= 4;
    }

    if code.contains("lambda ") && code.contains(':') {
        score += 3;
    }

    score.max(0)
}

fn score_console(code: &str) -> i32 {
    let mut score = 0;

    if code.starts_with("#!/bin/bash")
        || code.starts_with("#!/bin/sh")
        || code.starts_with("#!/usr/bin/env bash")
        || code.starts_with("#!/usr/bin/env sh")
        || code.starts_with("#!/bin/zsh")
    {
        score += 6;
    }

    let mut dollar_prompts = 0usize;
    let mut gt_prompts = 0usize;
    let mut command_lines = 0usize;

    let looks_like_markup = code.contains("</");

    for raw_line in code.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let after_prompt = if let Some(rest) = trimmed.strip_prefix("$ ") {
            dollar_prompts += 1;
            rest.trim_start()
        } else if !looks_like_markup && trimmed.starts_with("> ") {
            let rest = trimmed[2..].trim_start();
            if starts_with_shell_command(rest) {
                gt_prompts += 1;
            }
            rest
        } else if let Some(idx) = trimmed.find("> ") {
            // Recognize Windows-style prompts such as `PS> ` or `C:\path> `.
            let prefix = &trimmed[..idx];
            let rest = trimmed[idx + 2..].trim_start();
            if !looks_like_markup
                && (prefix == "PS" || prefix.contains(":\\"))
                && !rest.is_empty()
            {
                gt_prompts += 1;
                rest
            } else {
                trimmed
            }
        } else {
            trimmed
        };

        if starts_with_shell_command(after_prompt) {
            command_lines += 1;
        }
    }

    if dollar_prompts > 0 {
        score += (4 + (dollar_prompts as i32 - 1)).min(6);
    }
    if gt_prompts > 0 {
        score += (4 + (gt_prompts as i32 - 1)).min(6);
    }

    if command_lines == 1 {
        score += 3;
    } else if command_lines == 2 {
        score += 5;
    } else if command_lines >= 3 {
        score += 7;
    }

    if (command_lines > 0 || dollar_prompts > 0 || gt_prompts > 0)
        && (code.contains(" && ") || code.contains(" | "))
    {
        score += 2;
    }

    let semicolon_lines = code.lines().filter(|l| l.trim().ends_with(';')).count();
    if dollar_prompts == 0
        && gt_prompts == 0
        && !code.starts_with("#!/")
        && semicolon_lines >= 2
        && code.contains('{')
        && code.contains('}')
    {
        score -= 4;
    }

    score.max(0)
}

fn starts_with_shell_command(line: &str) -> bool {
    if line.starts_with("./") || line.starts_with("../") || line.starts_with(".\\") {
        return true;
    }

    let first_tok = match line.split_whitespace().next() {
        Some(tok) => tok,
        None => return false,
    };

    const SHELL_COMMANDS: &[&str] = &[
        "sudo", "cd", "ls", "apt", "apt-get", "cmake", "git", "mkdir", "chmod", "chown",
        "export", "echo", "curl", "wget", "tar", "grep", "find", "pip", "pip3", "npm", "npx",
        "cargo", "rustc", "docker", "kubectl", "make", "ninja", "dotnet", "python", "python3",
        "pytest", "brew", "winget", "choco", "cat", "cp", "mv", "rm", "touch", "pwd", "ssh",
        "scp", "rsync", "env", "dir",
    ];

    SHELL_COMMANDS.contains(&first_tok)
}

fn score_ini(code: &str) -> i32 {
    let mut section_headers = 0usize;
    let mut kv_lines = 0usize;
    let mut comment_lines = 0usize;
    let mut brace_or_semi_penalty = false;

    for raw_line in code.lines() {
        let t = raw_line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with(';') || t.starts_with('#') {
            comment_lines += 1;
            continue;
        }
        if t.ends_with(';') || t.ends_with('{') || t.ends_with('}') {
            brace_or_semi_penalty = true;
            continue;
        }
        if is_ini_section_header(t) {
            section_headers += 1;
            continue;
        }
        if is_ini_kv_line(t) {
            kv_lines += 1;
        }
    }

    let mut score = 0;
    if section_headers > 0 {
        score += 3;
    }
    if kv_lines >= 3 {
        score += 4;
    } else if kv_lines >= 1 {
        score += 2;
    }
    if section_headers > 0 && kv_lines > 0 {
        score += 3;
    }
    if (section_headers > 0 || kv_lines > 0) && comment_lines > 0 {
        score += 1;
    }
    if brace_or_semi_penalty {
        score -= 5;
    }

    score.max(0)
}

fn is_ini_section_header(line: &str) -> bool {
    if !line.starts_with('[') || !line.ends_with(']') || line.len() < 3 {
        return false;
    }
    let inner = line[1..line.len() - 1].trim();
    if inner.is_empty() {
        return false;
    }
    if inner.chars().any(|c| {
        matches!(
            c,
            '[' | ']' | '"' | '\'' | ',' | '{' | '}' | ';' | '=' | '(' | ')'
        )
    }) {
        return false;
    }
    inner.chars().any(|c| c.is_ascii_alphabetic())
}

fn is_ini_kv_line(line: &str) -> bool {
    if line.starts_with("//") || line.starts_with("/*") || line.starts_with('*') {
        return false;
    }
    if line.ends_with(';')
        || line.ends_with('{')
        || line.ends_with('}')
        || line.ends_with(',')
        || line.ends_with(':')
    {
        return false;
    }

    let bytes = line.as_bytes();
    let eq_idx = match line.find('=') {
        Some(idx) if idx > 0 => idx,
        _ => return false,
    };

    // Reject comparison or compound assignment operators.
    if eq_idx + 1 < bytes.len() && matches!(bytes[eq_idx + 1], b'=' | b'>') {
        return false;
    }
    if matches!(
        bytes[eq_idx - 1],
        b'!' | b'<' | b'>' | b'+' | b'-' | b'*' | b'/' | b'~' | b'='
    ) {
        return false;
    }

    let key = line[..eq_idx].trim();
    let val = line[eq_idx + 1..].trim();
    if key.is_empty() || val.is_empty() {
        return false;
    }

    // INI keys do not contain spaces (which filters out `int x = 1`, `local x = 1`, etc.).
    if key.contains(char::is_whitespace) {
        return false;
    }
    if !key.chars().all(|c| {
        c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/' | '+' | ':')
    }) {
        return false;
    }
    key.chars().any(|c| c.is_ascii_alphabetic())
}

fn score_json(code: &str) -> i32 {
    if (code.starts_with('{') && code.ends_with('}'))
        || (code.starts_with('[') && code.ends_with(']'))
    {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(code) {
            match val {
                serde_json::Value::Object(map) if !map.is_empty() => return 8,
                serde_json::Value::Array(items)
                    if items.len() >= 2
                        || items.iter().any(|v| v.is_object())
                        || code.contains('\n') =>
                {
                    return 7;
                }
                _ => {}
            }
        }
    }

    // Fallback for JSON snippets that contain trailing commas or ellipses.
    let json_kv_lines = code
        .lines()
        .filter(|line| {
            let t = line.trim();
            t.starts_with('"') && t.contains("\":")
        })
        .count();
    if code.starts_with('{') && json_kv_lines >= 2 {
        5
    } else {
        0
    }
}

fn score_xml(code: &str) -> i32 {
    if code.contains("template<") || code.contains("template <") {
        return 0;
    }
    let mut score = 0;
    if code.starts_with("<?xml") {
        score += 6;
    }
    if code.contains("xmlns") {
        score += 4;
    }
    let tag_lines = code
        .lines()
        .filter(|line| {
            let t = line.trim();
            t.starts_with('<') && t.ends_with('>') && !t.starts_with("<!")
        })
        .count();
    if tag_lines >= 2 && (code.contains("</") || code.contains("/>")) {
        score += 4;
    }
    score
}

fn score_html(code: &str) -> i32 {
    let lower = code.to_ascii_lowercase();
    let mut score = 0;

    if lower.contains("<!doctype html") {
        score += 6;
    }
    let html_markers = [
        "<html", "<head>", "<body>", "<div", "<span", "<p>", "<h1", "<h2", "<a href=",
        "<script", "<link ", "<meta ", "<ul", "<ol", "<li", "<table",
    ];
    let matches = html_markers
        .iter()
        .copied()
        .filter(|&m| lower.contains(m))
        .count();
    if matches >= 2 {
        score += 6;
    } else if matches == 1 && (lower.contains("</") || lower.contains("/>")) {
        score += 4;
    }
    if lower.contains("</div>")
        || lower.contains("</html>")
        || lower.contains("</body>")
        || lower.contains("</p>")
    {
        score += 2;
    }
    score
}

fn score_hlsl(code: &str) -> i32 {
    let mut score = 0;

    let hlsl_vec_types = [
        "float2", "float3", "float4", "float3x3", "float4x4", "half2", "half3", "half4",
        "uint2", "uint3", "uint4",
    ];
    let vec_hits = hlsl_vec_types
        .iter()
        .copied()
        .filter(|&ty| has_word(code, ty))
        .count();
    if vec_hits >= 2 {
        score += 5;
    } else if vec_hits == 1 {
        score += 3;
    }

    if code.contains("SV_Target")
        || code.contains("SV_Position")
        || code.contains("SV_POSITION")
        || code.contains("SV_TARGET")
        || code.contains("SV_DispatchThreadID")
        || code.contains("SV_VertexID")
        || code.contains("SV_Depth")
    {
        score += 5;
    }

    let hlsl_resources = [
        "cbuffer ",
        "Texture2D",
        "TextureCube",
        "SamplerState",
        "RWTexture2D",
        "StructuredBuffer",
        "RWStructuredBuffer",
        "[numthreads(",
        "register(b",
        "register(t",
        "register(s",
    ];
    let res_hits = hlsl_resources
        .iter()
        .copied()
        .filter(|&r| code.contains(r))
        .count();
    if res_hits > 0 {
        score += (4 + (res_hits as i32 - 1) * 2).min(6);
    }

    let semantics = [": POSITION", ": TEXCOORD", ": NORMAL", ": COLOR", ": TANGENT"];
    if semantics.iter().any(|s| code.contains(s)) {
        score += 3;
    }

    if code.contains("saturate(") || code.contains("mul(") || code.contains("lerp(") {
        score += 2;
    }

    score
}

fn score_glsl(code: &str) -> i32 {
    let mut score = 0;

    if code.contains("#version ") {
        score += 6;
    }

    let glsl_types = [
        "vec2", "vec3", "vec4", "ivec2", "ivec3", "ivec4", "mat2", "mat3", "mat4",
    ];
    let type_hits = glsl_types
        .iter()
        .copied()
        .filter(|&ty| has_word(code, ty))
        .count();
    if type_hits >= 2 {
        score += 5;
    } else if type_hits == 1 {
        score += 3;
    }

    if has_word(code, "uniform") {
        score += 4;
    }
    if code.contains("layout(") {
        score += 4;
    }
    if code.contains("gl_Position")
        || code.contains("gl_FragColor")
        || code.contains("gl_FragCoord")
        || code.contains("gl_VertexID")
        || code.contains("gl_GlobalInvocationID")
    {
        score += 5;
    }
    if has_word(code, "sampler2D") || has_word(code, "samplerCube") {
        score += 4;
    }
    if code.contains("discard;") {
        score += 2;
    }

    score
}

fn score_lua(code: &str) -> i32 {
    let mut score = 0;

    let has_local = code.lines().any(|line| {
        let t = line.trim();
        t.starts_with("local ")
    });
    if has_local {
        score += 4;
    }

    let has_end_line = code.lines().any(|line| {
        let t = line.trim();
        t == "end" || t == "end)" || t == "end," || t == "end;"
    });
    if code.contains("function ") && has_end_line && !code.contains(") {") {
        score += 4;
    }

    let has_then = code.lines().any(|line| {
        let t = line.trim();
        t.ends_with(" then") || t == "then"
    });
    if has_then {
        score += 3;
    }

    if code.contains("~=") {
        score += 4;
    }
    if has_word(code, "elseif") {
        score += 3;
    }
    if has_end_line {
        score += 2;
    }
    if has_word(code, "nil") {
        score += 2;
    }
    if code.lines().any(|l| l.trim().starts_with("-- ")) {
        score += 2;
    }
    if code.contains("pairs(") || code.contains("ipairs(") {
        score += 2;
    }

    if code.contains(") {") {
        score -= 3;
    }

    score.max(0)
}

fn score_javascript(code: &str) -> i32 {
    let mut score = 0;

    if code.contains("console.log(") {
        score += 4;
    }
    if code.contains("function ") && code.contains('{') {
        score += 3;
    }
    if (code.contains("const ") || code.contains("let ")) && code.contains("=>") {
        score += 4;
    }
    if code.contains("===") || code.contains("!==") {
        score += 3;
    }
    if code.contains("export default ")
        || code.contains("export function ")
        || code.contains("export const ")
        || code.contains("module.exports")
    {
        score += 3;
    }
    if code.contains("async function ")
        || code.contains("document.")
        || code.contains("window.")
    {
        score += 3;
    }
    if code.contains("import ") && (code.contains(" from '") || code.contains(" from \"")) {
        score += 4;
    }

    score
}

fn score_typescript(code: &str, js_base: i32) -> i32 {
    let mut ts_bonus = 0;

    if code.contains("interface ") && code.contains('{') && !code.contains("public interface ") {
        ts_bonus += 5;
    }
    let ts_type_annotations = [
        ": string",
        ": number",
        ": boolean",
        ": void",
        ": unknown",
        ": Record<",
        ": Promise<",
        ": Array<",
    ];
    if ts_type_annotations.iter().any(|ann| code.contains(ann)) {
        ts_bonus += 4;
    }
    if has_word(code, "readonly") && (code.contains(':') || code.contains("interface ")) {
        ts_bonus += 3;
    }
    if code.contains("as const") {
        ts_bonus += 3;
    }
    if code.lines().any(|l| {
        let t = l.trim();
        (t.starts_with("type ") || t.starts_with("export type ")) && t.contains(" = ")
    }) {
        ts_bonus += 4;
    }

    // Only compete as TypeScript when at least one TypeScript-specific construct is present.
    if ts_bonus == 0 {
        0
    } else {
        js_base + ts_bonus
    }
}

fn score_rust(code: &str) -> i32 {
    let mut score = 0;

    if has_word(code, "fn") && (code.contains("->") || code.contains('{')) {
        score += 4;
    }
    if code.contains("let mut ") {
        score += 5;
    }
    if code.contains("println!(")
        || code.contains("eprintln!(")
        || code.contains("format!(")
        || code.contains("vec![")
    {
        score += 4;
    }
    if code.contains("pub struct ")
        || code.contains("pub enum ")
        || code.contains("pub fn ")
        || code.contains("pub mod ")
    {
        score += 4;
    }
    if code.contains("impl ") && code.contains('{') {
        score += 4;
    }
    if code.contains("use ") && code.contains("::") && code.contains(';') {
        score += 4;
    }
    if code.contains("match ") && code.contains('{') && code.contains("=>") {
        score += 4;
    }

    score
}

fn score_sql(code: &str) -> i32 {
    let upper = code.to_ascii_uppercase();
    let mut score = 0;

    if upper.contains("SELECT ") && upper.contains("FROM ") {
        score += 6;
    }
    if upper.contains("CREATE TABLE ")
        || upper.contains("ALTER TABLE ")
        || upper.contains("DROP TABLE ")
    {
        score += 5;
    }
    if upper.contains("INSERT INTO ") {
        score += 5;
    }
    if upper.contains("UPDATE ") && upper.contains("SET ") {
        score += 4;
    }
    if upper.contains("WHERE ") || upper.contains("GROUP BY ") || upper.contains("ORDER BY ") {
        score += 2;
    }

    score
}

fn is_ascii_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_word(text: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let bytes = text.as_bytes();
    let mut offset = 0;
    while offset + word.len() <= bytes.len() {
        if let Some(rel) = text[offset..].find(word) {
            let start = offset + rel;
            let end = start + word.len();
            let left_ok = start == 0 || !is_ascii_ident_char(bytes[start - 1]);
            let right_ok = end == bytes.len() || !is_ascii_ident_char(bytes[end]);
            if left_ok && right_ok {
                return true;
            }
            offset = end;
        } else {
            break;
        }
    }
    false
}

fn has_scope_resolution(code: &str) -> bool {
    let bytes = code.as_bytes();
    if bytes.len() < 4 {
        return false;
    }
    for i in 1..bytes.len().saturating_sub(2) {
        if bytes[i] == b':' && bytes[i + 1] == b':' {
            let before = bytes[i - 1];
            let after = bytes[i + 2];
            let before_ok = is_ascii_ident_char(before) || before == b'>';
            let after_ok = after.is_ascii_alphabetic() || after == b'_' || after == b'~';
            if before_ok && after_ok {
                return true;
            }
        }
    }
    false
}

fn has_cpp_inheritance(code: &str) -> bool {
    for line in code.lines() {
        let t = line.trim();
        if !(t.contains("class ") || t.contains("struct ")) {
            continue;
        }
        if let Some(colon_idx) = t.find(':') {
            let after = t[colon_idx + 1..].trim_start();
            if after.starts_with("public ")
                || after.starts_with("private ")
                || after.starts_with("protected ")
            {
                return true;
            }
        }
    }
    false
}

fn has_access_specifier_label(code: &str) -> bool {
    code.lines().any(|line| {
        let t = line.trim();
        t == "public:" || t == "private:" || t == "protected:"
    })
}

fn has_csharp_override_order(code: &str) -> bool {
    code.contains("public override ")
        || code.contains("protected override ")
        || code.contains("internal override ")
        || code.contains("override public ")
}

fn count_all_caps_macro_calls(code: &str) -> usize {
    const SQL_KEYWORDS: &[&str] = &[
        "SELECT", "INSERT", "UPDATE", "DELETE", "CREATE", "ALTER", "DROP", "WHERE", "VALUES",
        "HAVING", "ORDER", "GROUP", "UNION", "TABLE", "INDEX", "FROM", "JOIN", "INTO", "CASE",
        "WHEN", "THEN", "ELSE", "CAST", "COUNT", "COALESCE",
    ];

    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut count = 0usize;
    let mut i = 0usize;

    while i < len {
        let at_start = i == 0 || !is_ascii_ident_char(bytes[i - 1]);
        if at_start && bytes[i].is_ascii_uppercase() {
            let start = i;
            let mut upper_count = 0usize;
            while i < len
                && (bytes[i].is_ascii_uppercase() || bytes[i].is_ascii_digit() || bytes[i] == b'_')
            {
                if bytes[i].is_ascii_uppercase() {
                    upper_count += 1;
                }
                i += 1;
            }
            let token_end = i;
            let ended_cleanly = token_end == len || !is_ascii_ident_char(bytes[token_end]);

            if ended_cleanly && (token_end - start) >= 4 && upper_count >= 3 {
                let mut cursor = token_end;
                while cursor < len && (bytes[cursor] == b' ' || bytes[cursor] == b'\t') {
                    cursor += 1;
                }
                if cursor < len && bytes[cursor] == b'(' {
                    let token = &code[start..token_end];
                    if !SQL_KEYWORDS.contains(&token) {
                        count += 1;
                    }
                }
            }
        } else {
            i += 1;
        }
    }

    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generic_code_classes_do_not_imply_a_language() {
        for cls in ["source-code", "programlisting", "code", "screen", "code-block"] {
            assert!(has_generic_code_class(cls), "expected {} to be recognized", cls);
            assert_eq!(
                parse_language_from_attr(cls),
                None,
                "generic class {} must not imply a language",
                cls
            );
        }
        assert_eq!(
            parse_language_from_attr("source-code python"),
            Some("python".to_string())
        );
        assert_eq!(
            parse_language_from_attr("programlisting cpp"),
            Some("cpp".to_string())
        );
    }

    #[test]
    fn content_scoring_detects_all_required_languages_and_leaves_fragments_unknown() {
        let cpp_sample = r#"
REFLECT_CLASS(Exportable)
class EntityController : public BaseController {
    GENERATED_META()
public:
    REFLECT_PROP(Editable)
    float MaxSpeed = 600.0f;

    virtual void UpdateTick(float delta) override {
        if (target != nullptr) {
            target->ApplyVelocity(MaxSpeed);
        }
    }
};
"#;
        assert_eq!(
            detect_code_language(&[], &["source-code".to_string()], cpp_sample),
            "cpp"
        );

        let python_sample = r#"
import math

class MovingAverage:
    def compute(self, values):
        if not values:
            return 0.0
        elif len(values) == 1:
            return values[0]
        return math.fsum(values) / len(values)
"#;
        assert_eq!(
            detect_code_language(&[], &["source-code".to_string()], python_sample),
            "python"
        );

        let console_sample = r#"
$ mkdir -p build && cd build
$ cmake .. -DCMAKE_BUILD_TYPE=Release
$ git status
$ ./run_suite --all
"#;
        assert_eq!(
            detect_code_language(&[], &["screen".to_string()], console_sample),
            "console"
        );

        let ini_sample = r#"
[AudioEngine]
SampleRate=48000
BufferFrames=256
EnableLimiter=true
"#;
        assert_eq!(
            detect_code_language(&[], &["programlisting".to_string()], ini_sample),
            "ini"
        );

        let csharp_sample = r#"
using System;

namespace PipelineTools {
    public class MeterSettings {
        public float ThresholdDb { get; set; }
        public void Print() {
            Console.WriteLine(ThresholdDb);
        }
    }
}
"#;
        assert_eq!(
            detect_code_language(&[], &["source-code".to_string()], csharp_sample),
            "csharp"
        );

        let hlsl_sample = r#"
cbuffer SceneParams : register(b0) {
    float4x4 WorldViewProj;
};

float4 PixelMain(float4 pos : SV_Position, float3 nrm : NORMAL) : SV_Target {
    float3 lit = saturate(nrm);
    return float4(lit, 1.0);
}
"#;
        assert_eq!(
            detect_code_language(&[], &["source-code".to_string()], hlsl_sample),
            "hlsl"
        );

        let lua_sample = r#"
local function clamp_value(x, limit)
    if x ~= nil and x > limit then
        return limit
    end
    return x
end
"#;
        assert_eq!(
            detect_code_language(&[], &["code".to_string()], lua_sample),
            "lua"
        );

        let json_sample = r#"
{
  "pipeline": "realtime",
  "stages": ["capture", "filter", "output"],
  "maxLatencyMs": 8
}
"#;
        assert_eq!(
            detect_code_language(&[], &["source-code".to_string()], json_sample),
            "json"
        );

        // Ambiguous one-line fragment must stay unknown.
        assert_eq!(
            detect_code_language(&[], &["source-code".to_string()], "result = alpha + beta"),
            "unknown"
        );
    }
}

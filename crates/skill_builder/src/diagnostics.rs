//! Plain-English, ASCII-safe diagnostics for IO, ZIP, XML, EPUB, DRM, SQLite, and HTTP errors.
//!
//! Every error reports three clear parts:
//! 1. What happened
//! 2. Why it matters
//! 3. What to do next

use std::fmt;
use std::io;
use std::path::Path;

/// Convenience result alias used across `skill_builder`.
pub type Result<T> = std::result::Result<T, Diagnostic>;

/// High-level category for a plain-English diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Io,
    Zip,
    Xml,
    Epub,
    Drm,
    Sqlite,
    Http,
    Input,
}

impl ErrorKind {
    /// Short ASCII label printed in error headings.
    pub fn label(self) -> &'static str {
        match self {
            ErrorKind::Io => "File system error",
            ErrorKind::Zip => "EPUB archive error",
            ErrorKind::Xml => "XML parsing error",
            ErrorKind::Epub => "Malformed EPUB",
            ErrorKind::Drm => "DRM-protected EPUB",
            ErrorKind::Sqlite => "State database error",
            ErrorKind::Http => "Local model HTTP error",
            ErrorKind::Input => "Invalid input",
        }
    }
}

/// Structured, plain-English error with actionable recovery guidance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub kind: ErrorKind,
    pub what_happened: String,
    pub why_it_matters: String,
    pub what_to_do_next: String,
    pub technical_detail: Option<String>,
}

impl Diagnostic {
    /// Create a diagnostic with explicit plain-English sections.
    pub fn new(
        kind: ErrorKind,
        what_happened: impl Into<String>,
        why_it_matters: impl Into<String>,
        what_to_do_next: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            what_happened: to_ascii_safe(&what_happened.into()),
            why_it_matters: to_ascii_safe(&why_it_matters.into()),
            what_to_do_next: to_ascii_safe(&what_to_do_next.into()),
            technical_detail: None,
        }
    }

    /// Attach an optional technical detail line for debugging.
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        let cleaned = to_ascii_safe(&detail.into());
        if !cleaned.trim().is_empty() {
            self.technical_detail = Some(cleaned);
        }
        self
    }

    /// Wrap a file system IO error with action and path context.
    pub fn io(action: &str, path: Option<&Path>, err: &io::Error) -> Self {
        let target = match path {
            Some(p) => format!("'{}'", p.display()),
            None => "the requested path".to_string(),
        };

        let what = format!("Could not {} at {}.", action, target);
        let why = match err.kind() {
            io::ErrorKind::NotFound => {
                "The file or folder does not exist at that location, so skill_builder has nothing to read.".to_string()
            }
            io::ErrorKind::PermissionDenied => {
                "Your operating system denied permission to access that file or folder.".to_string()
            }
            _ => "A file system operation failed before the step could finish.".to_string(),
        };

        let next = match err.kind() {
            io::ErrorKind::NotFound => {
                format!(
                    "Check that {} exists and that the spelling is right, then run the command again.",
                    target
                )
            }
            io::ErrorKind::PermissionDenied => {
                format!(
                    "Close any program locking {} or check folder permissions, then try again.",
                    target
                )
            }
            _ => {
                format!(
                    "Verify the disk is reachable and {} is readable or writable, then try again.",
                    target
                )
            }
        };

        Self::new(ErrorKind::Io, what, why, next).with_detail(err.to_string())
    }

    /// Wrap a ZIP container error when opening or reading an EPUB.
    pub fn zip(path: &Path, err: &zip::result::ZipError) -> Self {
        let display = path.display();
        #[allow(unreachable_patterns)]
        let (what, why, next) = match err {
            zip::result::ZipError::InvalidArchive(_) => (
                format!("'{}' is not a valid EPUB (ZIP) archive.", display),
                "An EPUB file must be a standard ZIP container; damaged or non-EPUB files cannot be unpacked.".to_string(),
                "Confirm the file is a real .epub (not a renamed PDF or incomplete download) and try again.".to_string(),
            ),
            zip::result::ZipError::UnsupportedArchive(_) => (
                format!("'{}' uses a ZIP compression or encryption feature that is not supported.", display),
                "Standard EPUB files use Stored or Deflated entries; unsupported archive formats cannot be read safely.".to_string(),
                "Re-export the book as a standard DRM-free EPUB (ZIP/Deflate) and try again.".to_string(),
            ),
            zip::result::ZipError::FileNotFound => (
                format!("An expected entry is missing inside EPUB '{}'.", display),
                "The book index references an internal file that does not exist inside the archive.".to_string(),
                "Validate the EPUB with EPUBCheck or re-export it from its source tool, then run again.".to_string(),
            ),
            zip::result::ZipError::Io(_) => (
                format!("Failed to read archive bytes from '{}'.", display),
                "The file could not be read completely from disk.".to_string(),
                "Check that the file is not corrupted or locked by another app, then try again.".to_string(),
            ),
            _ => (
                format!("Could not read ZIP archive '{}'.", display),
                "An unexpected archive error prevented reading the EPUB safely.".to_string(),
                "Verify the EPUB opens in a standard reader or re-export it, then try again.".to_string(),
            ),
        };

        Self::new(ErrorKind::Zip, what, why, next).with_detail(err.to_string())
    }

    /// Wrap an XML parsing error from `quick-xml`.
    pub fn xml(context: &str, err: &quick_xml::Error) -> Self {
        Self::new(
            ErrorKind::Xml,
            format!("Could not parse XML while reading {}.", context),
            "EPUB metadata and chapters rely on well-formed XML; broken markup prevents reliable extraction.",
            "Inspect or re-export the EPUB (for example with Calibre or EPUBCheck) to fix malformed XML, then retry.",
        )
        .with_detail(err.to_string())
    }

    /// Report a structural EPUB problem (missing container.xml, OPF, spine, etc.).
    pub fn epub_malformed(path: &Path, detail: impl Into<String>) -> Self {
        let detail_str = detail.into();
        Self::new(
            ErrorKind::Epub,
            format!("EPUB '{}' is missing required structure: {}", path.display(), detail_str),
            "Without a valid container, OPF manifest, and reading-order spine, skill_builder cannot locate chapters safely.",
            "Verify the file opens in a standard EPUB reader or validate it with EPUBCheck, then re-export and retry.",
        )
    }

    /// Report a DRM-protected EPUB without panicking.
    pub fn drm_protected(path: &Path, indicator: impl Into<String>) -> Self {
        let indicator_str = indicator.into();
        Self::new(
            ErrorKind::Drm,
            format!("EPUB '{}' appears to be DRM-protected ({}).", path.display(), indicator_str),
            "Encrypted chapters cannot be read or turned into skills.",
            "Use a DRM-free copy of the book (such as a publisher DRM-free download or open-licensed edition) and try again.",
        )
    }

    /// Wrap a SQLite checkpoint database error.
    pub fn sqlite(action: &str, path: Option<&Path>, err: &rusqlite::Error) -> Self {
        let location = match path {
            Some(p) => format!("'{}'", p.display()),
            None => "the state database".to_string(),
        };
        Self::new(
            ErrorKind::Sqlite,
            format!("State database failed while trying to {} ({}).", action, location),
            "skill_builder uses SQLite checkpoints to track completed chapters so interrupted runs can resume safely.",
            "Check that the database path is writable, not locked by another process, or pass a fresh path with --state-db.",
        )
        .with_detail(err.to_string())
    }

    /// Wrap a local HTTP / local model server error.
    pub fn http(endpoint: &str, status_code: Option<u16>, detail: impl Into<String>) -> Self {
        let detail_str = detail.into();
        let what = match status_code {
            Some(code) => format!(
                "Local model endpoint '{}' returned HTTP status {}.",
                endpoint, code
            ),
            None => format!(
                "Could not connect to local model endpoint '{}'.",
                endpoint
            ),
        };
        let why = "skill_builder runs local-first with no cloud fallback, so a healthy local endpoint is required for model calls.";
        let next = match status_code {
            Some(404) => {
                "Check the URL path in routes.json (for example /v1/chat/completions) and verify the loaded model name."
            }
            Some(500..=599) => {
                "Check the local model server logs for out-of-memory or model-loading errors, restart the server if needed, and retry."
            }
            _ => {
                "Start your local OpenAI-compatible model server, confirm the host and port in routes.json, and run the command again."
            }
        };

        Self::new(ErrorKind::Http, what, why, next).with_detail(detail_str)
    }

    /// Wrap an HTTP request timeout against a local model server.
    pub fn http_timeout(endpoint: &str, timeout_secs: u64) -> Self {
        Self::new(
            ErrorKind::Http,
            format!(
                "Request to local model endpoint '{}' timed out after {} seconds.",
                endpoint, timeout_secs
            ),
            "Large chapters can take longer than expected on local hardware, and incomplete responses cannot be trusted.",
            "Check that the local model server is still responding and not overloaded, then retry (completed chapters remain saved).",
        )
    }

    /// Report an invalid CLI flag or user input.
    pub fn invalid_input(
        what_happened: impl Into<String>,
        why_it_matters: impl Into<String>,
        what_to_do_next: impl Into<String>,
    ) -> Self {
        Self::new(ErrorKind::Input, what_happened, why_it_matters, what_to_do_next)
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Error: {}", self.kind.label())?;
        writeln!(f, "What happened: {}", self.what_happened)?;
        writeln!(f, "Why it matters: {}", self.why_it_matters)?;
        write!(f, "What to do next: {}", self.what_to_do_next)?;
        if let Some(detail) = &self.technical_detail {
            write!(f, "\nDetails: {}", detail)?;
        }
        Ok(())
    }
}

impl std::error::Error for Diagnostic {}

impl From<io::Error> for Diagnostic {
    fn from(err: io::Error) -> Self {
        Self::io("access file", None, &err)
    }
}

impl From<zip::result::ZipError> for Diagnostic {
    fn from(err: zip::result::ZipError) -> Self {
        Self::zip(Path::new("<epub>"), &err)
    }
}

impl From<quick_xml::Error> for Diagnostic {
    fn from(err: quick_xml::Error) -> Self {
        Self::xml("EPUB XML document", &err)
    }
}

impl From<rusqlite::Error> for Diagnostic {
    fn from(err: rusqlite::Error) -> Self {
        Self::sqlite("run database query", None, &err)
    }
}

/// Convert any text to strictly ASCII-safe characters for Windows cp1252 consoles.
pub fn to_ascii_safe(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{201C}' | '\u{201D}' => out.push('"'),
            '\u{2013}' | '\u{2014}' | '\u{2212}' => out.push('-'),
            '\u{2026}' => out.push_str("..."),
            '\u{00A0}' => out.push(' '),
            '\u{2022}' => out.push('*'),
            '\u{2192}' => out.push_str("->"),
            '\u{00D7}' => out.push('x'),
            c if c.is_ascii() => out.push(c),
            _ => out.push('?'),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_diagnostic_contains_three_plain_english_parts_and_is_ascii() {
        let diag = Diagnostic::http("http://127.0.0.1:8080/v1/chat/completions", Some(503), "busy");
        let rendered = diag.to_string();
        assert!(rendered.contains("What happened:"));
        assert!(rendered.contains("Why it matters:"));
        assert!(rendered.contains("What to do next:"));
        assert!(rendered.is_ascii());
    }

    #[test]
    fn to_ascii_safe_replaces_unicode_punctuation() {
        let cleaned = to_ascii_safe("Title \u{2014} \u{201C}Alpha\u{201D} \u{2192} Beta\u{2026}");
        assert_eq!(cleaned, "Title - \"Alpha\" -> Beta...");
        assert!(cleaned.is_ascii());
    }
}

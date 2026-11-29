//! Resumable SQLite checkpoint store for `skill_builder`.
//!
//! Tables managed by this module:
//! - `runs`: top-level command executions
//! - `books`: EPUB files registered under a run
//! - `chapters`: per-chapter checkpoint status (`pending`, `in_progress`, `done`, `failed`),
//!   `retry_count`, and `validated_json` payload
//! - `assets`: embedded images and companion assets discovered for a book
//!
//! Opening an existing database preserves all completed work.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::diagnostics::{Diagnostic, Result};

/// Default relative path for the SQLite checkpoint database.
pub const DEFAULT_STATE_DB: &str = "./skill_builder_state.db";

/// Allowed lifecycle states for runs, books, chapters, and assets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChapterStatus {
    Pending,
    InProgress,
    Done,
    Failed,
}

impl ChapterStatus {
    /// SQLite text representation of the status.
    pub fn as_str(self) -> &'static str {
        match self {
            ChapterStatus::Pending => "pending",
            ChapterStatus::InProgress => "in_progress",
            ChapterStatus::Done => "done",
            ChapterStatus::Failed => "failed",
        }
    }

    /// Parse a SQLite status string back into an enum variant.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(ChapterStatus::Pending),
            "in_progress" => Some(ChapterStatus::InProgress),
            "done" => Some(ChapterStatus::Done),
            "failed" => Some(ChapterStatus::Failed),
            _ => None,
        }
    }
}

/// Stored checkpoint row from the `chapters` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterRecord {
    pub id: i64,
    pub book_id: i64,
    pub spine_index: usize,
    pub idref: String,
    pub href: String,
    pub title: String,
    pub status: ChapterStatus,
    pub retry_count: u32,
    pub validated_json: Option<String>,
    pub last_error: Option<String>,
}

/// Stored asset row from the `assets` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetRecord {
    pub id: i64,
    pub book_id: i64,
    pub archive_path: String,
    pub media_type: String,
    pub byte_size: u64,
    pub extracted_path: Option<String>,
    pub status: ChapterStatus,
}

/// Stored checkpoint row from the `skill_evals` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEvalRecord {
    pub id: i64,
    pub book_id: i64,
    pub skill_slug: String,
    pub status: ChapterStatus,
    pub retry_count: u32,
    pub validated_json: Option<String>,
    pub last_error: Option<String>,
}

/// Lifecycle states for a book tracked in the `batch_books` table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchBookStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
}

impl BatchBookStatus {
    /// SQLite text representation of the batch book status.
    pub fn as_str(self) -> &'static str {
        match self {
            BatchBookStatus::Pending => "pending",
            BatchBookStatus::InProgress => "in_progress",
            BatchBookStatus::Completed => "completed",
            BatchBookStatus::Failed => "failed",
        }
    }

    /// Parse a SQLite batch book status string back into an enum variant.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(BatchBookStatus::Pending),
            "in_progress" => Some(BatchBookStatus::InProgress),
            "completed" => Some(BatchBookStatus::Completed),
            "failed" => Some(BatchBookStatus::Failed),
            _ => None,
        }
    }
}

/// Stored book-level checkpoint row from the `batch_books` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchBookRecord {
    pub id: i64,
    pub source_filename: String,
    pub book_slug: Option<String>,
    pub book_title: Option<String>,
    pub zip_filename: Option<String>,
    pub status: BatchBookStatus,
    pub last_error: Option<String>,
}

/// SQLite-backed checkpoint store.
pub struct StateDb {
    path: PathBuf,
    conn: Connection,
}

impl StateDb {
    /// Open (or create) a checkpoint database at `path` without erasing completed work.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                fs::create_dir_all(parent)
                    .map_err(|err| Diagnostic::io("create state database folder", Some(parent), &err))?;
            }
        }

        let conn = Connection::open(path)
            .map_err(|err| Diagnostic::sqlite("open checkpoint database", Some(path), &err))?;

        let db = Self {
            path: path.to_path_buf(),
            conn,
        };
        db.init_schema()?;
        Ok(db)
    }

    /// Return the path of this SQLite database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn init_schema(&self) -> Result<()> {
        let schema = "
            PRAGMA foreign_keys = ON;
            PRAGMA journal_mode = WAL;
            PRAGMA busy_timeout = 5000;

            CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_key TEXT NOT NULL UNIQUE,
                command TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'in_progress', 'done', 'failed')),
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );

            CREATE TABLE IF NOT EXISTS books (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
                book_key TEXT NOT NULL,
                source_path TEXT NOT NULL,
                title TEXT NOT NULL,
                chapter_count INTEGER NOT NULL DEFAULT 0,
                companion_pdf TEXT,
                status TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'in_progress', 'done', 'failed')),
                created_at TEXT NOT NULL DEFAULT (datetime('now')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE(run_id, book_key)
            );

            CREATE TABLE IF NOT EXISTS chapters (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                book_id INTEGER NOT NULL REFERENCES books(id) ON DELETE CASCADE,
                spine_index INTEGER NOT NULL,
                idref TEXT NOT NULL,
                href TEXT NOT NULL,
                title TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'in_progress', 'done', 'failed')),
                retry_count INTEGER NOT NULL DEFAULT 0,
                validated_json TEXT,
                last_error TEXT,
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE(book_id, spine_index)
            );

            CREATE TABLE IF NOT EXISTS assets (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                book_id INTEGER NOT NULL REFERENCES books(id) ON DELETE CASCADE,
                archive_path TEXT NOT NULL,
                media_type TEXT NOT NULL,
                byte_size INTEGER NOT NULL DEFAULT 0,
                extracted_path TEXT,
                status TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'in_progress', 'done', 'failed')),
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE(book_id, archive_path)
            );
        ";

        self.conn
            .execute_batch(schema)
            .map_err(|err| Diagnostic::sqlite("initialize schema", Some(&self.path), &err))
    }

    /// List all user table names present in the database (sorted alphabetically).
    pub fn table_names(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name ASC",
            )
            .map_err(|err| Diagnostic::sqlite("list tables", Some(&self.path), &err))?;

        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|err| Diagnostic::sqlite("query table names", Some(&self.path), &err))?;

        let mut names = Vec::new();
        for row in rows {
            names.push(
                row.map_err(|err| Diagnostic::sqlite("read table name", Some(&self.path), &err))?,
            );
        }
        Ok(names)
    }

    /// Register or resume a run by `run_key`. Preserves existing status if already present.
    pub fn upsert_run(&self, run_key: &str, command: &str) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO runs (run_key, command, status)
                 VALUES (?1, ?2, 'in_progress')
                 ON CONFLICT(run_key) DO UPDATE SET
                     updated_at = datetime('now')",
                params![run_key, command],
            )
            .map_err(|err| Diagnostic::sqlite("upsert run", Some(&self.path), &err))?;

        self.conn
            .query_row(
                "SELECT id FROM runs WHERE run_key = ?1",
                params![run_key],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| Diagnostic::sqlite("fetch run id", Some(&self.path), &err))
    }

    /// Update the status of a run.
    pub fn update_run_status(&self, run_id: i64, status: ChapterStatus) -> Result<()> {
        self.conn
            .execute(
                "UPDATE runs SET status = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![status.as_str(), run_id],
            )
            .map_err(|err| Diagnostic::sqlite("update run status", Some(&self.path), &err))?;
        Ok(())
    }

    /// Register or resume a book under `run_id`. Existing book status is preserved.
    pub fn upsert_book(
        &self,
        run_id: i64,
        book_key: &str,
        source_path: &str,
        title: &str,
        chapter_count: usize,
        companion_pdf: Option<&str>,
    ) -> Result<i64> {
        let count_i64 = i64::try_from(chapter_count).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "INSERT INTO books (run_id, book_key, source_path, title, chapter_count, companion_pdf, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'pending')
                 ON CONFLICT(run_id, book_key) DO UPDATE SET
                     source_path = excluded.source_path,
                     title = excluded.title,
                     chapter_count = excluded.chapter_count,
                     companion_pdf = excluded.companion_pdf,
                     updated_at = datetime('now')",
                params![run_id, book_key, source_path, title, count_i64, companion_pdf],
            )
            .map_err(|err| Diagnostic::sqlite("upsert book", Some(&self.path), &err))?;

        self.conn
            .query_row(
                "SELECT id FROM books WHERE run_id = ?1 AND book_key = ?2",
                params![run_id, book_key],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| Diagnostic::sqlite("fetch book id", Some(&self.path), &err))
    }

    /// Update the status of a book.
    pub fn update_book_status(&self, book_id: i64, status: ChapterStatus) -> Result<()> {
        self.conn
            .execute(
                "UPDATE books SET status = ?1, updated_at = datetime('now') WHERE id = ?2",
                params![status.as_str(), book_id],
            )
            .map_err(|err| Diagnostic::sqlite("update book status", Some(&self.path), &err))?;
        Ok(())
    }

    /// Register a chapter if it does not already exist.
    ///
    /// Existing chapter rows (including `done` status and `validated_json`) are never overwritten.
    pub fn register_chapter(
        &self,
        book_id: i64,
        spine_index: usize,
        idref: &str,
        href: &str,
        title: &str,
    ) -> Result<i64> {
        let index_i64 = i64::try_from(spine_index).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "INSERT INTO chapters (book_id, spine_index, idref, href, title, status)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'pending')
                 ON CONFLICT(book_id, spine_index) DO NOTHING",
                params![book_id, index_i64, idref, href, title],
            )
            .map_err(|err| Diagnostic::sqlite("register chapter", Some(&self.path), &err))?;

        self.conn
            .query_row(
                "SELECT id FROM chapters WHERE book_id = ?1 AND spine_index = ?2",
                params![book_id, index_i64],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| Diagnostic::sqlite("fetch chapter id", Some(&self.path), &err))
    }

    /// Mark a chapter as `in_progress`.
    pub fn mark_chapter_in_progress(&self, book_id: i64, spine_index: usize) -> Result<()> {
        let index_i64 = i64::try_from(spine_index).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "UPDATE chapters
                 SET status = 'in_progress', updated_at = datetime('now')
                 WHERE book_id = ?1 AND spine_index = ?2",
                params![book_id, index_i64],
            )
            .map_err(|err| Diagnostic::sqlite("mark chapter in_progress", Some(&self.path), &err))?;
        Ok(())
    }

    /// Reset any chapters left `in_progress` by an interrupted run back to `pending`.
    ///
    /// Returns the number of chapter rows reset.
    pub fn reset_in_progress_chapters(&self, book_id: i64) -> Result<usize> {
        let updated = self
            .conn
            .execute(
                "UPDATE chapters
                 SET status = 'pending', updated_at = datetime('now')
                 WHERE book_id = ?1 AND status = 'in_progress'",
                params![book_id],
            )
            .map_err(|err| {
                Diagnostic::sqlite("reset in_progress chapters", Some(&self.path), &err)
            })?;
        Ok(updated)
    }

    /// Record an intermediate failed attempt for a chapter while keeping it `in_progress`.
    pub fn record_chapter_retry(
        &self,
        book_id: i64,
        spine_index: usize,
        error_message: &str,
    ) -> Result<()> {
        let index_i64 = i64::try_from(spine_index).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "UPDATE chapters
                 SET retry_count = retry_count + 1,
                     last_error = ?1,
                     updated_at = datetime('now')
                 WHERE book_id = ?2 AND spine_index = ?3",
                params![error_message, book_id, index_i64],
            )
            .map_err(|err| Diagnostic::sqlite("record chapter retry", Some(&self.path), &err))?;
        Ok(())
    }

    /// Mark a chapter as `done` and store its validated JSON payload.
    ///
    /// Returns a diagnostic without writing if `validated_json` is not valid JSON.
    pub fn mark_chapter_done(
        &self,
        book_id: i64,
        spine_index: usize,
        validated_json: &str,
    ) -> Result<()> {
        let _: serde_json::Value = serde_json::from_str(validated_json).map_err(|err| {
            Diagnostic::invalid_input(
                "Refused to save chapter checkpoint because the JSON payload is not valid JSON.",
                "Only validated JSON payloads may be stored in completed chapter checkpoints.",
                "Fix or re-validate the chapter output before saving it to the state database.",
            )
            .with_detail(err.to_string())
        })?;

        let index_i64 = i64::try_from(spine_index).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "UPDATE chapters
                 SET status = 'done',
                     validated_json = ?1,
                     last_error = NULL,
                     updated_at = datetime('now')
                 WHERE book_id = ?2 AND spine_index = ?3",
                params![validated_json, book_id, index_i64],
            )
            .map_err(|err| Diagnostic::sqlite("mark chapter done", Some(&self.path), &err))?;
        Ok(())
    }

    /// Mark a chapter as `failed`, increment `retry_count`, and store the diagnostic reason.
    pub fn mark_chapter_failed(
        &self,
        book_id: i64,
        spine_index: usize,
        error_message: &str,
    ) -> Result<()> {
        let index_i64 = i64::try_from(spine_index).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "UPDATE chapters
                 SET status = 'failed',
                     retry_count = retry_count + 1,
                     last_error = ?1,
                     updated_at = datetime('now')
                 WHERE book_id = ?2 AND spine_index = ?3",
                params![error_message, book_id, index_i64],
            )
            .map_err(|err| Diagnostic::sqlite("mark chapter failed", Some(&self.path), &err))?;
        Ok(())
    }

    /// Retrieve a single chapter checkpoint row.
    pub fn get_chapter(&self, book_id: i64, spine_index: usize) -> Result<Option<ChapterRecord>> {
        let index_i64 = i64::try_from(spine_index).unwrap_or(i64::MAX);
        self.conn
            .query_row(
                "SELECT id, book_id, spine_index, idref, href, title, status, retry_count, validated_json, last_error
                 FROM chapters
                 WHERE book_id = ?1 AND spine_index = ?2",
                params![book_id, index_i64],
                map_chapter_row,
            )
            .optional()
            .map_err(|err| Diagnostic::sqlite("get chapter", Some(&self.path), &err))
    }

    /// List all chapters for a book in spine order.
    pub fn list_chapters(&self, book_id: i64) -> Result<Vec<ChapterRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, book_id, spine_index, idref, href, title, status, retry_count, validated_json, last_error
                 FROM chapters
                 WHERE book_id = ?1
                 ORDER BY spine_index ASC",
            )
            .map_err(|err| Diagnostic::sqlite("prepare chapter list", Some(&self.path), &err))?;

        let rows = stmt
            .query_map(params![book_id], map_chapter_row)
            .map_err(|err| Diagnostic::sqlite("query chapter list", Some(&self.path), &err))?;

        let mut chapters = Vec::new();
        for row in rows {
            chapters.push(
                row.map_err(|err| Diagnostic::sqlite("read chapter row", Some(&self.path), &err))?,
            );
        }
        Ok(chapters)
    }

    /// List chapters for a book that are not yet `done` (for resumable execution).
    pub fn list_unfinished_chapters(&self, book_id: i64) -> Result<Vec<ChapterRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, book_id, spine_index, idref, href, title, status, retry_count, validated_json, last_error
                 FROM chapters
                 WHERE book_id = ?1 AND status != 'done'
                 ORDER BY spine_index ASC",
            )
            .map_err(|err| {
                Diagnostic::sqlite("prepare unfinished chapters", Some(&self.path), &err)
            })?;

        let rows = stmt
            .query_map(params![book_id], map_chapter_row)
            .map_err(|err| {
                Diagnostic::sqlite("query unfinished chapters", Some(&self.path), &err)
            })?;

        let mut chapters = Vec::new();
        for row in rows {
            chapters.push(
                row.map_err(|err| Diagnostic::sqlite("read chapter row", Some(&self.path), &err))?,
            );
        }
        Ok(chapters)
    }

    /// Register an embedded asset for a book without overwriting an existing row.
    pub fn register_asset(
        &self,
        book_id: i64,
        archive_path: &str,
        media_type: &str,
        byte_size: u64,
    ) -> Result<i64> {
        let size_i64 = i64::try_from(byte_size).unwrap_or(i64::MAX);
        self.conn
            .execute(
                "INSERT INTO assets (book_id, archive_path, media_type, byte_size, status)
                 VALUES (?1, ?2, ?3, ?4, 'pending')
                 ON CONFLICT(book_id, archive_path) DO NOTHING",
                params![book_id, archive_path, media_type, size_i64],
            )
            .map_err(|err| Diagnostic::sqlite("register asset", Some(&self.path), &err))?;

        self.conn
            .query_row(
                "SELECT id FROM assets WHERE book_id = ?1 AND archive_path = ?2",
                params![book_id, archive_path],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| Diagnostic::sqlite("fetch asset id", Some(&self.path), &err))
    }

    /// List all assets registered for a book.
    pub fn list_assets(&self, book_id: i64) -> Result<Vec<AssetRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, book_id, archive_path, media_type, byte_size, extracted_path, status
                 FROM assets
                 WHERE book_id = ?1
                 ORDER BY archive_path ASC",
            )
            .map_err(|err| Diagnostic::sqlite("prepare asset list", Some(&self.path), &err))?;

        let rows = stmt
            .query_map(params![book_id], |row| {
                let status_str: String = row.get(6)?;
                let status = ChapterStatus::parse(&status_str).unwrap_or(ChapterStatus::Pending);
                let byte_size_i64: i64 = row.get(4)?;
                Ok(AssetRecord {
                    id: row.get(0)?,
                    book_id: row.get(1)?,
                    archive_path: row.get(2)?,
                    media_type: row.get(3)?,
                    byte_size: u64::try_from(byte_size_i64).unwrap_or(0),
                    extracted_path: row.get(5)?,
                    status,
                })
            })
            .map_err(|err| Diagnostic::sqlite("query asset list", Some(&self.path), &err))?;

        let mut assets = Vec::new();
        for row in rows {
            assets.push(
                row.map_err(|err| Diagnostic::sqlite("read asset row", Some(&self.path), &err))?,
            );
        }
        Ok(assets)
    }

    fn ensure_skill_evals_table(&self) -> Result<()> {
        let ddl = "
            CREATE TABLE IF NOT EXISTS skill_evals (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                book_id INTEGER NOT NULL REFERENCES books(id) ON DELETE CASCADE,
                skill_slug TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'in_progress', 'done', 'failed')),
                retry_count INTEGER NOT NULL DEFAULT 0,
                validated_json TEXT,
                last_error TEXT,
                updated_at TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE(book_id, skill_slug)
            );
        ";
        self.conn
            .execute_batch(ddl)
            .map_err(|err| Diagnostic::sqlite("ensure skill_evals table", Some(&self.path), &err))
    }

    /// Register a skill eval checkpoint if it does not already exist.
    ///
    /// Existing rows (including `done` status and `validated_json`) are preserved.
    pub fn register_skill_eval(&self, book_id: i64, skill_slug: &str) -> Result<i64> {
        self.ensure_skill_evals_table()?;
        self.conn
            .execute(
                "INSERT INTO skill_evals (book_id, skill_slug, status)
                 VALUES (?1, ?2, 'pending')
                 ON CONFLICT(book_id, skill_slug) DO NOTHING",
                params![book_id, skill_slug],
            )
            .map_err(|err| Diagnostic::sqlite("register skill eval", Some(&self.path), &err))?;

        self.conn
            .query_row(
                "SELECT id FROM skill_evals WHERE book_id = ?1 AND skill_slug = ?2",
                params![book_id, skill_slug],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| Diagnostic::sqlite("fetch skill eval id", Some(&self.path), &err))
    }

    /// Reset any skill eval rows left `in_progress` by an interrupted run back to `pending`.
    pub fn reset_in_progress_skill_evals(&self, book_id: i64) -> Result<usize> {
        self.ensure_skill_evals_table()?;
        let updated = self
            .conn
            .execute(
                "UPDATE skill_evals
                 SET status = 'pending', updated_at = datetime('now')
                 WHERE book_id = ?1 AND status = 'in_progress'",
                params![book_id],
            )
            .map_err(|err| {
                Diagnostic::sqlite("reset in_progress skill evals", Some(&self.path), &err)
            })?;
        Ok(updated)
    }

    /// Mark a skill eval as `in_progress`.
    pub fn mark_skill_eval_in_progress(&self, book_id: i64, skill_slug: &str) -> Result<()> {
        self.ensure_skill_evals_table()?;
        self.conn
            .execute(
                "UPDATE skill_evals
                 SET status = 'in_progress', updated_at = datetime('now')
                 WHERE book_id = ?1 AND skill_slug = ?2",
                params![book_id, skill_slug],
            )
            .map_err(|err| {
                Diagnostic::sqlite("mark skill eval in_progress", Some(&self.path), &err)
            })?;
        Ok(())
    }

    /// Record an intermediate failed attempt for a skill eval while keeping it `in_progress`.
    pub fn record_skill_eval_retry(
        &self,
        book_id: i64,
        skill_slug: &str,
        error_message: &str,
    ) -> Result<()> {
        self.ensure_skill_evals_table()?;
        self.conn
            .execute(
                "UPDATE skill_evals
                 SET retry_count = retry_count + 1,
                     last_error = ?1,
                     updated_at = datetime('now')
                 WHERE book_id = ?2 AND skill_slug = ?3",
                params![error_message, book_id, skill_slug],
            )
            .map_err(|err| {
                Diagnostic::sqlite("record skill eval retry", Some(&self.path), &err)
            })?;
        Ok(())
    }

    /// Mark a skill eval as `done` and store its validated JSON payload.
    pub fn mark_skill_eval_done(
        &self,
        book_id: i64,
        skill_slug: &str,
        validated_json: &str,
    ) -> Result<()> {
        self.ensure_skill_evals_table()?;
        let _: serde_json::Value = serde_json::from_str(validated_json).map_err(|err| {
            Diagnostic::invalid_input(
                "Refused to save skill eval checkpoint because the JSON payload is not valid JSON.",
                "Only validated evals JSON payloads may be stored in completed skill eval checkpoints.",
                "Fix or re-validate the evals output before saving it to the state database.",
            )
            .with_detail(err.to_string())
        })?;

        self.conn
            .execute(
                "UPDATE skill_evals
                 SET status = 'done',
                     validated_json = ?1,
                     last_error = NULL,
                     updated_at = datetime('now')
                 WHERE book_id = ?2 AND skill_slug = ?3",
                params![validated_json, book_id, skill_slug],
            )
            .map_err(|err| Diagnostic::sqlite("mark skill eval done", Some(&self.path), &err))?;
        Ok(())
    }

    /// Mark a skill eval as `failed`, increment `retry_count`, and store the diagnostic reason.
    pub fn mark_skill_eval_failed(
        &self,
        book_id: i64,
        skill_slug: &str,
        error_message: &str,
    ) -> Result<()> {
        self.ensure_skill_evals_table()?;
        self.conn
            .execute(
                "UPDATE skill_evals
                 SET status = 'failed',
                     retry_count = retry_count + 1,
                     last_error = ?1,
                     updated_at = datetime('now')
                 WHERE book_id = ?2 AND skill_slug = ?3",
                params![error_message, book_id, skill_slug],
            )
            .map_err(|err| Diagnostic::sqlite("mark skill eval failed", Some(&self.path), &err))?;
        Ok(())
    }

    /// Retrieve a single skill eval checkpoint row.
    pub fn get_skill_eval(
        &self,
        book_id: i64,
        skill_slug: &str,
    ) -> Result<Option<SkillEvalRecord>> {
        self.ensure_skill_evals_table()?;
        self.conn
            .query_row(
                "SELECT id, book_id, skill_slug, status, retry_count, validated_json, last_error
                 FROM skill_evals
                 WHERE book_id = ?1 AND skill_slug = ?2",
                params![book_id, skill_slug],
                map_skill_eval_row,
            )
            .optional()
            .map_err(|err| Diagnostic::sqlite("get skill eval", Some(&self.path), &err))
    }

    /// List all skill eval checkpoint rows for a book ordered by `skill_slug`.
    pub fn list_skill_evals(&self, book_id: i64) -> Result<Vec<SkillEvalRecord>> {
        self.ensure_skill_evals_table()?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, book_id, skill_slug, status, retry_count, validated_json, last_error
                 FROM skill_evals
                 WHERE book_id = ?1
                 ORDER BY skill_slug ASC",
            )
            .map_err(|err| Diagnostic::sqlite("prepare skill eval list", Some(&self.path), &err))?;

        let rows = stmt
            .query_map(params![book_id], map_skill_eval_row)
            .map_err(|err| Diagnostic::sqlite("query skill eval list", Some(&self.path), &err))?;

        let mut evals = Vec::new();
        for row in rows {
            evals.push(
                row.map_err(|err| Diagnostic::sqlite("read skill eval row", Some(&self.path), &err))?,
            );
        }
        Ok(evals)
    }

    /// Flush all SQLite WAL frames into the main database file so a file copy is self-contained.
    pub fn checkpoint_wal(&self) -> Result<()> {
        self.conn
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(|err| Diagnostic::sqlite("checkpoint WAL journal", Some(&self.path), &err))
    }

    fn ensure_batch_books_table(&self) -> Result<()> {
        let ddl = "
            CREATE TABLE IF NOT EXISTS batch_books (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                source_filename TEXT NOT NULL UNIQUE,
                book_slug TEXT,
                book_title TEXT,
                zip_filename TEXT,
                status TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending', 'in_progress', 'completed', 'failed')),
                last_error TEXT,
                updated_at TEXT NOT NULL DEFAULT (datetime('now'))
            );
        ";
        self.conn
            .execute_batch(ddl)
            .map_err(|err| Diagnostic::sqlite("ensure batch_books table", Some(&self.path), &err))
    }

    /// Register a book filename in `batch_books` without overwriting an existing status.
    pub fn register_batch_book(&self, source_filename: &str) -> Result<i64> {
        self.ensure_batch_books_table()?;
        self.conn
            .execute(
                "INSERT INTO batch_books (source_filename, status)
                 VALUES (?1, 'pending')
                 ON CONFLICT(source_filename) DO NOTHING",
                params![source_filename],
            )
            .map_err(|err| Diagnostic::sqlite("register batch book", Some(&self.path), &err))?;

        self.conn
            .query_row(
                "SELECT id FROM batch_books WHERE source_filename = ?1",
                params![source_filename],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|err| Diagnostic::sqlite("fetch batch book id", Some(&self.path), &err))
    }

    /// Reset any batch books left `in_progress` by an interrupted run back to `pending`.
    pub fn reset_in_progress_batch_books(&self) -> Result<usize> {
        self.ensure_batch_books_table()?;
        let updated = self
            .conn
            .execute(
                "UPDATE batch_books
                 SET status = 'pending', updated_at = datetime('now')
                 WHERE status = 'in_progress'",
                [],
            )
            .map_err(|err| {
                Diagnostic::sqlite("reset in_progress batch books", Some(&self.path), &err)
            })?;
        Ok(updated)
    }

    /// Mark a batch book as `in_progress`, optionally recording its parsed slug and title.
    pub fn mark_batch_book_in_progress(
        &self,
        source_filename: &str,
        book_slug: Option<&str>,
        book_title: Option<&str>,
    ) -> Result<()> {
        self.ensure_batch_books_table()?;
        self.conn
            .execute(
                "INSERT INTO batch_books (source_filename, book_slug, book_title, status, last_error)
                 VALUES (?1, ?2, ?3, 'in_progress', NULL)
                 ON CONFLICT(source_filename) DO UPDATE SET
                     book_slug = COALESCE(excluded.book_slug, batch_books.book_slug),
                     book_title = COALESCE(excluded.book_title, batch_books.book_title),
                     status = 'in_progress',
                     last_error = NULL,
                     updated_at = datetime('now')",
                params![source_filename, book_slug, book_title],
            )
            .map_err(|err| {
                Diagnostic::sqlite("mark batch book in_progress", Some(&self.path), &err)
            })?;
        Ok(())
    }

    /// Mark a batch book as `completed` after its zip archive has been written atomically.
    pub fn mark_batch_book_completed(
        &self,
        source_filename: &str,
        book_slug: &str,
        book_title: &str,
        zip_filename: &str,
    ) -> Result<()> {
        self.ensure_batch_books_table()?;
        self.conn
            .execute(
                "INSERT INTO batch_books (source_filename, book_slug, book_title, zip_filename, status, last_error)
                 VALUES (?1, ?2, ?3, ?4, 'completed', NULL)
                 ON CONFLICT(source_filename) DO UPDATE SET
                     book_slug = excluded.book_slug,
                     book_title = excluded.book_title,
                     zip_filename = excluded.zip_filename,
                     status = 'completed',
                     last_error = NULL,
                     updated_at = datetime('now')",
                params![source_filename, book_slug, book_title, zip_filename],
            )
            .map_err(|err| {
                Diagnostic::sqlite("mark batch book completed", Some(&self.path), &err)
            })?;
        Ok(())
    }

    /// Mark a batch book as `failed` and store the plain-English failure reason.
    pub fn mark_batch_book_failed(
        &self,
        source_filename: &str,
        book_slug: Option<&str>,
        book_title: Option<&str>,
        error_message: &str,
    ) -> Result<()> {
        self.ensure_batch_books_table()?;
        self.conn
            .execute(
                "INSERT INTO batch_books (source_filename, book_slug, book_title, status, last_error)
                 VALUES (?1, ?2, ?3, 'failed', ?4)
                 ON CONFLICT(source_filename) DO UPDATE SET
                     book_slug = COALESCE(excluded.book_slug, batch_books.book_slug),
                     book_title = COALESCE(excluded.book_title, batch_books.book_title),
                     status = 'failed',
                     last_error = excluded.last_error,
                     updated_at = datetime('now')",
                params![source_filename, book_slug, book_title, error_message],
            )
            .map_err(|err| Diagnostic::sqlite("mark batch book failed", Some(&self.path), &err))?;
        Ok(())
    }

    /// Retrieve one book-level batch checkpoint row by source EPUB filename.
    pub fn get_batch_book(&self, source_filename: &str) -> Result<Option<BatchBookRecord>> {
        self.ensure_batch_books_table()?;
        self.conn
            .query_row(
                "SELECT id, source_filename, book_slug, book_title, zip_filename, status, last_error
                 FROM batch_books
                 WHERE source_filename = ?1",
                params![source_filename],
                map_batch_book_row,
            )
            .optional()
            .map_err(|err| Diagnostic::sqlite("get batch book", Some(&self.path), &err))
    }

    /// List all book-level batch checkpoint rows sorted by `source_filename`.
    pub fn list_batch_books(&self) -> Result<Vec<BatchBookRecord>> {
        self.ensure_batch_books_table()?;
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, source_filename, book_slug, book_title, zip_filename, status, last_error
                 FROM batch_books
                 ORDER BY source_filename ASC",
            )
            .map_err(|err| Diagnostic::sqlite("prepare batch book list", Some(&self.path), &err))?;

        let rows = stmt
            .query_map([], map_batch_book_row)
            .map_err(|err| Diagnostic::sqlite("query batch book list", Some(&self.path), &err))?;

        let mut books = Vec::new();
        for row in rows {
            books.push(
                row.map_err(|err| Diagnostic::sqlite("read batch book row", Some(&self.path), &err))?,
            );
        }
        Ok(books)
    }
}

fn map_batch_book_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<BatchBookRecord> {
    let status_str: String = row.get(5)?;
    let status = BatchBookStatus::parse(&status_str).unwrap_or(BatchBookStatus::Pending);

    Ok(BatchBookRecord {
        id: row.get(0)?,
        source_filename: row.get(1)?,
        book_slug: row.get(2)?,
        book_title: row.get(3)?,
        zip_filename: row.get(4)?,
        status,
        last_error: row.get(6)?,
    })
}

fn map_skill_eval_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SkillEvalRecord> {
    let status_str: String = row.get(3)?;
    let retry_i64: i64 = row.get(4)?;
    let status = ChapterStatus::parse(&status_str).unwrap_or(ChapterStatus::Pending);

    Ok(SkillEvalRecord {
        id: row.get(0)?,
        book_id: row.get(1)?,
        skill_slug: row.get(2)?,
        status,
        retry_count: u32::try_from(retry_i64).unwrap_or(0),
        validated_json: row.get(5)?,
        last_error: row.get(6)?,
    })
}

fn map_chapter_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ChapterRecord> {
    let spine_i64: i64 = row.get(2)?;
    let status_str: String = row.get(6)?;
    let retry_i64: i64 = row.get(7)?;
    let status = ChapterStatus::parse(&status_str).unwrap_or(ChapterStatus::Pending);

    Ok(ChapterRecord {
        id: row.get(0)?,
        book_id: row.get(1)?,
        spine_index: usize::try_from(spine_i64).unwrap_or(0),
        idref: row.get(3)?,
        href: row.get(4)?,
        title: row.get(5)?,
        status,
        retry_count: u32::try_from(retry_i64).unwrap_or(0),
        validated_json: row.get(8)?,
        last_error: row.get(9)?,
    })
}

//! Overnight resumable multi-book batch runner for `skill_builder batch`.
//!
//! Designed for zero-tunneling Google Colab runs (and local multi-book folders)
//! that survive disconnects cleanly:
//! 1. Copies one EPUB (plus optional matching-stem companion PDF) from `--input-dir`
//!    to a per-book working folder inside `--scratch-dir`.
//! 2. Runs the full build + evals + audit pipeline strictly under `--scratch-dir`
//!    by reusing `run_build_with_writer` directly in-process.
//! 3. Atomically packages the finished book output folder into
//!    `--output-dir/<book-slug>.zip` (write to temp file + rename) and atomically
//!    copies the updated SQLite checkpoint DB back to `--output-dir` after every book.
//! 4. Wipes that book's scratch files before moving to the next book.
//! 5. Runs `run_router` over `--output-dir` at the end to emit unified
//!    `SKILL_ROUTER.md` and `router.json`.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use zip::write::FileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::build::{run_build_with_writer, BuildOptions};
use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};
use crate::epub::parse_epub;
use crate::inspect::detect_companion_pdf;
use crate::router::{run_router, RouterIndex};
use crate::routes::RoutesFile;
use crate::state::{BatchBookStatus, StateDb};
use crate::synthesis::slugify;

/// Default relative scratch directory for per-book working copies and outputs.
pub const DEFAULT_SCRATCH_DIR: &str = "./scratch";

/// Runtime options for `skill_builder batch`.
#[derive(Debug, Clone)]
pub struct BatchOptions {
    pub input_dir: PathBuf,
    pub scratch_dir: PathBuf,
    pub output_dir: PathBuf,
    pub state_db_path: PathBuf,
    pub routes_path: PathBuf,
    pub topic: String,
    pub max_retries: u32,
    pub bus_url: String,
    pub no_bus: bool,
    pub max_chapter_chars: usize,
    pub heartbeat_secs: u64,
    pub reference_table_min_rows: usize,
    pub python_path: Option<PathBuf>,
    pub no_pdf_worker: bool,
    pub min_figure_px: u32,
}

/// Summary of one book that failed during batch execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedBookSummary {
    pub book_ordinal: usize,
    pub total_books: usize,
    pub source_filename: String,
    pub title: String,
    pub reason: String,
}

/// Final outcome returned by [`run_batch`] and [`run_batch_with_writer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchSummary {
    pub total_books: usize,
    pub already_done: usize,
    pub completed_this_run: usize,
    pub completed_zips: Vec<PathBuf>,
    pub failed_books: Vec<FailedBookSummary>,
    pub router_index: RouterIndex,
}

/// Execute `skill_builder batch` synchronously on a Tokio runtime, printing heartbeats to stdout.
pub fn run_batch(options: &BatchOptions) -> Result<BatchSummary> {
    let runtime = tokio::runtime::Runtime::new().map_err(|err| {
        Diagnostic::io("initialize async runtime for batch", None, &err)
    })?;
    let mut stdout = io::stdout();
    runtime.block_on(run_batch_with_writer(options, &mut stdout))
}

/// Execute `skill_builder batch` asynchronously, writing all `[HEARTBEAT]` and summary
/// lines to `out` and flushing after every line.
pub async fn run_batch_with_writer<W: Write>(
    options: &BatchOptions,
    out: &mut W,
) -> Result<BatchSummary> {
    validate_batch_options(options)?;

    // Validate routes.json upfront so configuration typos fail fast before any copying.
    let routes_file = RoutesFile::load(&options.routes_path)?;
    let _ = routes_file.find_route(&options.topic)?;

    // Ensure scratch and output directories exist.
    ensure_real_directory(&options.scratch_dir, "scratch")?;
    ensure_real_directory(&options.output_dir, "output")?;

    // Resume rule: if --state-db does not exist yet, check <output-dir>/<state-db filename>
    // copied back by an earlier run and restore it into --state-db before opening SQLite.
    let db_filename = extract_state_db_filename(&options.state_db_path)?;
    let output_db_copy = options.output_dir.join(&db_filename);
    maybe_restore_state_db_from_output(&options.state_db_path, &output_db_copy, out)?;

    // Discover all regular .epub files in --input-dir sorted deterministically by filename.
    let epub_paths = discover_batch_epubs(&options.input_dir)?;
    let total_books = epub_paths.len();

    // Register books in batch_books and determine how many are already completed.
    let (already_done, recovered_books) = {
        let db = StateDb::open(&options.state_db_path)?;
        let recovered = db.reset_in_progress_batch_books()?;
        let mut done_count = 0usize;
        for epub_path in &epub_paths {
            let source_filename = file_name_utf8(epub_path)?;
            db.register_batch_book(&source_filename)?;
            if let Some(rec) = db.get_batch_book(&source_filename)? {
                if rec.status == BatchBookStatus::Completed {
                    done_count += 1;
                }
            }
        }
        db.checkpoint_wal()?;
        (done_count, recovered)
    };

    let books_to_do = total_books.saturating_sub(already_done);
    emit_heartbeat(
        out,
        &format!(
            "Batch plan: {} book(s) to do, {} already done ({} total in {}).",
            books_to_do,
            already_done,
            total_books,
            to_ascii_safe(&options.input_dir.display().to_string())
        ),
    )?;

    if recovered_books > 0 {
        emit_heartbeat(
            out,
            &format!(
                "Recovered {} interrupted book(s) left in_progress from an earlier run; reset to pending.",
                recovered_books
            ),
        )?;
    }

    let mut completed_this_run = 0usize;
    let mut completed_zips: Vec<PathBuf> = Vec::new();
    let mut failed_books: Vec<FailedBookSummary> = Vec::new();

    for (idx, epub_src_path) in epub_paths.iter().enumerate() {
        let book_ordinal = idx + 1;
        let source_filename = file_name_utf8(epub_src_path)?;

        let existing = {
            let db = StateDb::open(&options.state_db_path)?;
            db.get_batch_book(&source_filename)?
        };

        if let Some(record) = &existing {
            if record.status == BatchBookStatus::Completed {
                let display_title = record
                    .book_title
                    .as_deref()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or(&source_filename);
                emit_heartbeat(
                    out,
                    &format!(
                        "[Book {}/{}: \"{}\"] already completed in state DB; skipping.",
                        book_ordinal,
                        total_books,
                        to_ascii_safe(display_title)
                    ),
                )?;
                continue;
            }
        }

        let book_work_dir = options
            .scratch_dir
            .join(format!("book_work_{:04}", book_ordinal));
        if book_work_dir.exists() {
            fs::remove_dir_all(&book_work_dir).map_err(|err| {
                Diagnostic::io(
                    "clean leftover scratch folder before book",
                    Some(&book_work_dir),
                    &err,
                )
            })?;
        }

        let outcome = process_single_book(
            options,
            epub_src_path,
            &source_filename,
            book_ordinal,
            total_books,
            &book_work_dir,
            &output_db_copy,
            out,
        )
        .await;

        // Always wipe this book's scratch working directory before moving to the next book.
        let wipe_res = wipe_book_scratch(&book_work_dir);

        match outcome {
            Ok(BookProcessOutcome::Completed {
                display_title,
                zip_path,
            }) => {
                wipe_res?;
                emit_heartbeat(
                    out,
                    &format!(
                        "[Book {}/{}: \"{}\"] scratch wiped.",
                        book_ordinal,
                        total_books,
                        to_ascii_safe(&display_title)
                    ),
                )?;
                completed_this_run += 1;
                completed_zips.push(zip_path);
            }
            Ok(BookProcessOutcome::Failed {
                display_title,
                reason,
            }) => {
                wipe_res?;
                emit_heartbeat(
                    out,
                    &format!(
                        "[Book {}/{}: \"{}\"] scratch wiped.",
                        book_ordinal,
                        total_books,
                        to_ascii_safe(&display_title)
                    ),
                )?;
                failed_books.push(FailedBookSummary {
                    book_ordinal,
                    total_books,
                    source_filename,
                    title: display_title,
                    reason,
                });
            }
            Err(fatal_err) => {
                let _ = wipe_res;
                return Err(fatal_err);
            }
        }
    }

    // Build unified SKILL_ROUTER.md + router.json across all finished .zip archives in --output-dir.
    let router_index = run_router(&options.output_dir)?;
    emit_heartbeat(
        out,
        &format!(
            "Updated unified router in {}: {} book(s), {} skill(s) indexed (SKILL_ROUTER.md and router.json).",
            to_ascii_safe(&options.output_dir.display().to_string()),
            router_index.books_found,
            router_index.skills_indexed
        ),
    )?;

    let total_completed = already_done + completed_this_run;
    emit_heartbeat(
        out,
        &format!(
            "Batch summary: {} of {} book(s) completed ({} completed this run, {} already done), {} failed, {} skill(s) indexed in SKILL_ROUTER.md.",
            total_completed,
            total_books,
            completed_this_run,
            already_done,
            failed_books.len(),
            router_index.skills_indexed
        ),
    )?;

    if !failed_books.is_empty() {
        write_line_flushed(out, &format!("Failed books ({}):", failed_books.len()))?;
        for failed in &failed_books {
            write_line_flushed(
                out,
                &format!(
                    "  - [Book {}/{}: \"{}\" ({})] {}",
                    failed.book_ordinal,
                    failed.total_books,
                    to_ascii_safe(&failed.title),
                    to_ascii_safe(&failed.source_filename),
                    to_ascii_safe(&failed.reason)
                ),
            )?;
        }
        write_line_flushed(
            out,
            "To retry only the failed and unfinished books (completed books are skipped automatically), run:",
        )?;
        write_line_flushed(
            out,
            &format!(
                "  skill_builder batch --input-dir \"{}\" --scratch-dir \"{}\" --output-dir \"{}\" --state-db \"{}\" --routes \"{}\"",
                to_ascii_safe(&options.input_dir.display().to_string()),
                to_ascii_safe(&options.scratch_dir.display().to_string()),
                to_ascii_safe(&options.output_dir.display().to_string()),
                to_ascii_safe(&options.state_db_path.display().to_string()),
                to_ascii_safe(&options.routes_path.display().to_string()),
            ),
        )?;
    }

    Ok(BatchSummary {
        total_books,
        already_done,
        completed_this_run,
        completed_zips,
        failed_books,
        router_index,
    })
}

enum BookProcessOutcome {
    Completed {
        display_title: String,
        zip_path: PathBuf,
    },
    Failed {
        display_title: String,
        reason: String,
    },
}

#[allow(clippy::too_many_arguments)]
async fn process_single_book<W: Write>(
    options: &BatchOptions,
    epub_src_path: &Path,
    source_filename: &str,
    book_ordinal: usize,
    total_books: usize,
    book_work_dir: &Path,
    output_db_copy: &Path,
    out: &mut W,
) -> Result<BookProcessOutcome> {
    let book_input_dir = book_work_dir.join("input");
    let book_output_dir = book_work_dir.join("output");

    fs::create_dir_all(&book_input_dir).map_err(|err| {
        Diagnostic::io("create per-book scratch input folder", Some(&book_input_dir), &err)
    })?;
    fs::create_dir_all(&book_output_dir).map_err(|err| {
        Diagnostic::io(
            "create per-book scratch output folder",
            Some(&book_output_dir),
            &err,
        )
    })?;

    // 1. Copy one EPUB (+ optional matching-stem PDF) from --input-dir to --scratch-dir.
    let initial_label = format!(
        "[Book {}/{}: \"{}\"]",
        book_ordinal,
        total_books,
        to_ascii_safe(source_filename)
    );
    let companion_src_pdf = detect_companion_pdf(epub_src_path);
    if let Some(pdf_src) = &companion_src_pdf {
        emit_heartbeat(
            out,
            &format!(
                "{} copying {} and companion PDF {} to scratch...",
                initial_label,
                to_ascii_safe(source_filename),
                to_ascii_safe(
                    &pdf_src
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "companion.pdf".to_string())
                )
            ),
        )?;
    } else {
        emit_heartbeat(
            out,
            &format!(
                "{} copying {} to scratch...",
                initial_label,
                to_ascii_safe(source_filename)
            ),
        )?;
    }

    let scratch_epub_path = book_input_dir.join(source_filename);
    if let Err(err) = fs::copy(epub_src_path, &scratch_epub_path) {
        let reason = format!("could not copy EPUB to scratch ({})", err);
        record_book_failure_and_sync(
            options,
            source_filename,
            None,
            None,
            &reason,
            &initial_label,
            output_db_copy,
            out,
        )?;
        return Ok(BookProcessOutcome::Failed {
            display_title: source_filename.to_string(),
            reason,
        });
    }

    let scratch_pdf_path = if let Some(pdf_src) = &companion_src_pdf {
        let pdf_name = file_name_utf8(pdf_src)?;
        let dst_pdf = book_input_dir.join(&pdf_name);
        if let Err(err) = fs::copy(pdf_src, &dst_pdf) {
            let reason = format!("could not copy companion PDF to scratch ({})", err);
            record_book_failure_and_sync(
                options,
                source_filename,
                None,
                None,
                &reason,
                &initial_label,
                output_db_copy,
                out,
            )?;
            return Ok(BookProcessOutcome::Failed {
                display_title: source_filename.to_string(),
                reason,
            });
        }
        Some(dst_pdf)
    } else {
        None
    };

    // Parse title quickly from the local SSD copy so heartbeats display the real book title.
    let parsed_book = match parse_epub(&scratch_epub_path) {
        Ok(book) => book,
        Err(diag) => {
            let reason = diag.what_happened.clone();
            record_book_failure_and_sync(
                options,
                source_filename,
                None,
                None,
                &reason,
                &initial_label,
                output_db_copy,
                out,
            )?;
            return Ok(BookProcessOutcome::Failed {
                display_title: source_filename.to_string(),
                reason,
            });
        }
    };

    let display_title = parsed_book.title.clone();
    let book_slug = slugify(&display_title, "book");
    let book_label = format!(
        "[Book {}/{}: \"{}\"]",
        book_ordinal,
        total_books,
        to_ascii_safe(&display_title)
    );

    {
        let db = StateDb::open(&options.state_db_path)?;
        db.mark_batch_book_in_progress(source_filename, Some(&book_slug), Some(&display_title))?;
        db.checkpoint_wal()?;
    }

    emit_heartbeat(
        out,
        &format!(
            "{} starting build and audit in scratch (source: {}).",
            book_label,
            to_ascii_safe(source_filename)
        ),
    )?;

    // 2. Run full build + audit strictly on --scratch-dir, reusing existing code in-process.
    let build_options = BuildOptions {
        epub_path: scratch_epub_path,
        routes_path: options.routes_path.clone(),
        topic: options.topic.clone(),
        state_db_path: options.state_db_path.clone(),
        output_dir: book_output_dir.clone(),
        max_retries: options.max_retries,
        bus_url: options.bus_url.clone(),
        no_bus: options.no_bus,
        max_chapter_chars: options.max_chapter_chars,
        heartbeat_secs: options.heartbeat_secs,
        reference_table_min_rows: options.reference_table_min_rows,
        pdf_path: scratch_pdf_path,
        python_path: options.python_path.clone(),
        no_pdf_worker: options.no_pdf_worker,
        min_figure_px: options.min_figure_px,
        stop_after_chapters: None,
    };

    let build_summary = match run_build_with_writer(&build_options, out).await {
        Ok(summary) => summary,
        Err(diag) => {
            let reason = diag.what_happened.clone();
            record_book_failure_and_sync(
                options,
                source_filename,
                Some(&book_slug),
                Some(&display_title),
                &reason,
                &book_label,
                output_db_copy,
                out,
            )?;
            return Ok(BookProcessOutcome::Failed {
                display_title,
                reason,
            });
        }
    };

    let failure_reason = if !build_summary.failed_chapters.is_empty() {
        Some(format!(
            "{} chapter(s) failed synthesis (first: {})",
            build_summary.failed_chapters.len(),
            build_summary.failed_chapters[0].reason
        ))
    } else if !build_summary.failed_evals.is_empty() {
        Some(format!(
            "{} skill eval(s) failed (first: {})",
            build_summary.failed_evals.len(),
            build_summary.failed_evals[0].reason
        ))
    } else if !build_summary.audit_issues.is_empty() {
        Some(format!(
            "audit found {} problem(s) (first: {})",
            build_summary.audit_issues.len(),
            build_summary.audit_issues[0].problem
        ))
    } else if build_summary.assembled_skills.is_empty() {
        Some("no skills were assembled from this book".to_string())
    } else {
        None
    };

    if let Some(reason) = failure_reason {
        record_book_failure_and_sync(
            options,
            source_filename,
            Some(&build_summary.book_slug),
            Some(&build_summary.book_title),
            &reason,
            &book_label,
            output_db_copy,
            out,
        )?;
        return Ok(BookProcessOutcome::Failed {
            display_title: build_summary.book_title,
            reason,
        });
    }

    // 3. Atomically package the finished book folder into --output-dir/<book-slug>.zip.
    let built_book_dir = book_output_dir.join(&build_summary.book_slug);
    let zip_filename = format!("{}.zip", build_summary.book_slug);
    let final_zip_path = options.output_dir.join(&zip_filename);

    if let Err(diag) =
        zip_directory_atomic(&built_book_dir, &final_zip_path, &build_summary.book_slug)
    {
        let reason = diag.what_happened.clone();
        record_book_failure_and_sync(
            options,
            source_filename,
            Some(&build_summary.book_slug),
            Some(&build_summary.book_title),
            &reason,
            &book_label,
            output_db_copy,
            out,
        )?;
        return Ok(BookProcessOutcome::Failed {
            display_title: build_summary.book_title,
            reason,
        });
    }

    emit_heartbeat(
        out,
        &format!(
            "{} zip written to {}",
            book_label,
            to_ascii_safe(&final_zip_path.display().to_string())
        ),
    )?;

    // Mark completed in SQLite, checkpoint WAL, close DB, and atomically copy DB back to --output-dir.
    {
        let db = StateDb::open(&options.state_db_path)?;
        db.mark_batch_book_completed(
            source_filename,
            &build_summary.book_slug,
            &build_summary.book_title,
            &zip_filename,
        )?;
        db.checkpoint_wal()?;
    }

    sync_state_db_to_output(&options.state_db_path, output_db_copy, &book_label, out)?;

    Ok(BookProcessOutcome::Completed {
        display_title: build_summary.book_title,
        zip_path: final_zip_path,
    })
}

#[allow(clippy::too_many_arguments)]
fn record_book_failure_and_sync<W: Write>(
    options: &BatchOptions,
    source_filename: &str,
    book_slug: Option<&str>,
    book_title: Option<&str>,
    reason: &str,
    book_label: &str,
    output_db_copy: &Path,
    out: &mut W,
) -> Result<()> {
    {
        let db = StateDb::open(&options.state_db_path)?;
        db.mark_batch_book_failed(source_filename, book_slug, book_title, reason)?;
        db.checkpoint_wal()?;
    }

    emit_heartbeat(
        out,
        &format!(
            "{} marked failed (partial output NOT zipped): {}.",
            book_label,
            to_ascii_safe(reason)
        ),
    )?;

    sync_state_db_to_output(&options.state_db_path, output_db_copy, book_label, out)?;
    Ok(())
}

fn maybe_restore_state_db_from_output<W: Write>(
    state_db_path: &Path,
    output_db_copy: &Path,
    out: &mut W,
) -> Result<()> {
    match fs::symlink_metadata(state_db_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Diagnostic::invalid_input(
                    format!(
                        "'{}' is a symbolic link, which skill_builder does not follow.",
                        state_db_path.display()
                    ),
                    "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
                    "Pass a regular file path with --state-db.",
                ));
            }
            if !meta.is_file() {
                return Err(Diagnostic::invalid_input(
                    format!("'{}' is not a regular file.", state_db_path.display()),
                    "--state-db must point to a SQLite database file, not a directory.",
                    "Pass a file path such as --state-db ./scratch/state.db.",
                ));
            }
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(Diagnostic::io(
                "inspect state database path",
                Some(state_db_path),
                &err,
            ));
        }
    }

    // --state-db is absent; check if <output-dir>/<state-db filename> exists from an earlier run.
    match fs::symlink_metadata(output_db_copy) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Diagnostic::invalid_input(
                    format!(
                        "'{}' is a symbolic link, which skill_builder does not follow.",
                        output_db_copy.display()
                    ),
                    "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
                    "Replace the symbolic link in --output-dir with the real SQLite database file.",
                ));
            }
            if meta.is_file() {
                if let Some(parent) = state_db_path.parent() {
                    if !parent.as_os_str().is_empty() && !parent.exists() {
                        fs::create_dir_all(parent).map_err(|err| {
                            Diagnostic::io(
                                "create parent directory for resumed state DB",
                                Some(parent),
                                &err,
                            )
                        })?;
                    }
                }
                copy_file_atomic(output_db_copy, state_db_path, "restore state database from output copy")?;
                emit_heartbeat(
                    out,
                    &format!(
                        "Resuming state database from output copy: {} -> {}",
                        to_ascii_safe(&output_db_copy.display().to_string()),
                        to_ascii_safe(&state_db_path.display().to_string())
                    ),
                )?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Diagnostic::io(
            "check output directory for saved state database",
            Some(output_db_copy),
            &err,
        )),
    }
}

fn sync_state_db_to_output<W: Write>(
    state_db_path: &Path,
    output_db_copy: &Path,
    book_label: &str,
    out: &mut W,
) -> Result<()> {
    if paths_refer_to_same_file(state_db_path, output_db_copy) {
        emit_heartbeat(
            out,
            &format!(
                "{} state DB updated in place at {}",
                book_label,
                to_ascii_safe(&output_db_copy.display().to_string())
            ),
        )?;
        return Ok(());
    }

    copy_file_atomic(
        state_db_path,
        output_db_copy,
        "copy updated state database back to output directory",
    )?;
    emit_heartbeat(
        out,
        &format!(
            "{} state DB copied back to {}",
            book_label,
            to_ascii_safe(&output_db_copy.display().to_string())
        ),
    )?;
    Ok(())
}

fn copy_file_atomic(src: &Path, dst: &Path, action: &str) -> Result<()> {
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() && !parent.exists() {
        fs::create_dir_all(parent)
            .map_err(|err| Diagnostic::io("create destination directory", Some(parent), &err))?;
    }

    let file_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "state.db".to_string());
    let temp_path = parent.join(format!(".{}.tmp.{}", file_name, std::process::id()));

    if let Err(err) = fs::copy(src, &temp_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(Diagnostic::io(action, Some(dst), &err));
    }

    atomic_replace_file(&temp_path, dst, action)
}

fn zip_directory_atomic(src_dir: &Path, final_zip_path: &Path, root_prefix: &str) -> Result<()> {
    let meta = fs::symlink_metadata(src_dir)
        .map_err(|err| Diagnostic::io("inspect finished book output folder", Some(src_dir), &err))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(Diagnostic::invalid_input(
            format!(
                "Finished book output folder '{}' is missing or not a directory.",
                src_dir.display()
            ),
            "Batch mode packages the finished book directory into a portable .zip archive.",
            "Re-run the book build and verify skills were assembled before zipping.",
        ));
    }

    let parent = final_zip_path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() && !parent.exists() {
        fs::create_dir_all(parent)
            .map_err(|err| Diagnostic::io("create output directory for zip", Some(parent), &err))?;
    }

    let zip_name = final_zip_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "book.zip".to_string());
    // Note: temp name does NOT end in `.zip` so an interrupted write never looks like a real archive.
    let temp_zip_path = parent.join(format!(".{}.tmp.{}", zip_name, std::process::id()));

    let write_result: Result<()> = (|| {
        let out_file = File::create(&temp_zip_path).map_err(|err| {
            Diagnostic::io("create temporary zip archive", Some(&temp_zip_path), &err)
        })?;
        let mut zip = ZipWriter::new(out_file);
        let file_opts = FileOptions::default().compression_method(CompressionMethod::Deflated);

        let mut files: Vec<(String, PathBuf)> = Vec::new();
        collect_regular_files_sorted(src_dir, src_dir, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));

        for (rel_posix, disk_path) in files {
            let entry_name = if root_prefix.is_empty() {
                rel_posix
            } else {
                format!("{}/{}", root_prefix, rel_posix)
            };
            zip.start_file(entry_name.as_str(), file_opts)
                .map_err(|err| Diagnostic::zip(&temp_zip_path, &err))?;
            let bytes = fs::read(&disk_path).map_err(|err| {
                Diagnostic::io("read book file for zip archive", Some(&disk_path), &err)
            })?;
            zip.write_all(&bytes).map_err(|err| {
                Diagnostic::io("write zip archive entry", Some(&temp_zip_path), &err)
            })?;
        }

        let finished_file = zip
            .finish()
            .map_err(|err| Diagnostic::zip(&temp_zip_path, &err))?;
        let _ = finished_file.sync_all();
        drop(finished_file);
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_zip_path);
        return Err(err);
    }

    atomic_replace_file(&temp_zip_path, final_zip_path, "finalize book zip archive")
}

fn collect_regular_files_sorted(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let read_dir = fs::read_dir(dir)
        .map_err(|err| Diagnostic::io("read book output directory for zip", Some(dir), &err))?;

    let mut entries: Vec<PathBuf> = Vec::new();
    for entry_res in read_dir {
        let entry = entry_res.map_err(|err| {
            Diagnostic::io("list book output directory entry", Some(dir), &err)
        })?;
        entries.push(entry.path());
    }
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| Diagnostic::io("inspect book output entry", Some(&path), &err))?;
        if meta.file_type().is_symlink() {
            return Err(Diagnostic::invalid_input(
                format!(
                    "Symbolic link '{}' found inside finished book output.",
                    path.display()
                ),
                "skill_builder never packages symlinks so zip archives stay portable across Windows, macOS, and Linux.",
                "Remove the symbolic link and re-run the build.",
            ));
        }
        if meta.is_dir() {
            collect_regular_files_sorted(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path.strip_prefix(root).map_err(|_| {
                Diagnostic::invalid_input(
                    format!("Could not compute relative path for '{}'.", path.display()),
                    "ZIP archive entries must use portable relative paths.",
                    "Verify the book output folder structure and retry.",
                )
            })?;
            let rel_posix = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<String>>()
                .join("/");
            out.push((rel_posix, path));
        }
    }
    Ok(())
}

fn atomic_replace_file(temp_path: &Path, final_path: &Path, action: &str) -> Result<()> {
    match fs::rename(temp_path, final_path) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            // Some FUSE mounts (such as mounted cloud drives) reject overwriting an
            // existing target via rename; remove destination and retry once.
            if final_path.exists()
                && fs::remove_file(final_path).is_ok()
                && fs::rename(temp_path, final_path).is_ok()
            {
                return Ok(());
            }
            let _ = fs::remove_file(temp_path);
            Err(Diagnostic::io(action, Some(final_path), &first_err))
        }
    }
}

fn wipe_book_scratch(book_work_dir: &Path) -> Result<()> {
    if book_work_dir.exists() {
        fs::remove_dir_all(book_work_dir).map_err(|err| {
            Diagnostic::io("wipe per-book scratch folder", Some(book_work_dir), &err)
        })?;
    }
    Ok(())
}

fn discover_batch_epubs(input_dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = fs::read_dir(input_dir)
        .map_err(|err| Diagnostic::io("read --input-dir folder", Some(input_dir), &err))?;

    let mut epubs: Vec<(String, PathBuf)> = Vec::new();
    for entry_res in entries {
        let entry = entry_res
            .map_err(|err| Diagnostic::io("list entry in --input-dir", Some(input_dir), &err))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| Diagnostic::io("inspect entry in --input-dir", Some(&path), &err))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let is_epub = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("epub"))
            .unwrap_or(false);
        if is_epub {
            let name = file_name_utf8(&path)?;
            epubs.push((name, path));
        }
    }

    epubs.sort_by(|a, b| a.0.cmp(&b.0));

    if epubs.is_empty() {
        return Err(Diagnostic::invalid_input(
            format!("No .epub files were found inside '{}'.", input_dir.display()),
            "skill_builder batch needs at least one regular .epub file in --input-dir.",
            "Place one or more DRM-free .epub files inside --input-dir and run batch again.",
        ));
    }

    Ok(epubs.into_iter().map(|(_, p)| p).collect())
}

fn validate_batch_options(options: &BatchOptions) -> Result<()> {
    if options.max_retries == 0 {
        return Err(Diagnostic::invalid_input(
            "Invalid --max-retries value: 0.",
            "Each chapter needs at least 1 attempt to call the local model.",
            "Pass --max-retries 1 or higher (default is 3) and run batch again.",
        ));
    }

    if options.max_chapter_chars == 0 {
        return Err(Diagnostic::invalid_input(
            "Invalid --max-chapter-chars value: 0.",
            "A chapter prompt needs at least 1 character of chapter text.",
            "Pass a positive number such as --max-chapter-chars 60000 and try again.",
        ));
    }

    if options.heartbeat_secs == 0 {
        return Err(Diagnostic::invalid_input(
            "Invalid --heartbeat-secs value: 0.",
            "Waiting heartbeat intervals must be at least 1 second.",
            "Pass --heartbeat-secs 1 or higher (default is 15) and try again.",
        ));
    }

    if options.reference_table_min_rows == 0 {
        return Err(Diagnostic::invalid_input(
            "Invalid --reference-table-min-rows value: 0.",
            "Reference table extraction requires at least 1 row.",
            "Pass --reference-table-min-rows 1 or higher (default is 15) and try again.",
        ));
    }

    let input_meta = fs::symlink_metadata(&options.input_dir)
        .map_err(|err| Diagnostic::io("inspect --input-dir", Some(&options.input_dir), &err))?;
    if input_meta.file_type().is_symlink() {
        return Err(Diagnostic::invalid_input(
            format!(
                "'{}' is a symbolic link, which skill_builder does not follow.",
                options.input_dir.display()
            ),
            "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
            "Pass a real directory path with --input-dir.",
        ));
    }
    if !input_meta.is_dir() {
        return Err(Diagnostic::invalid_input(
            format!("'{}' is not a directory.", options.input_dir.display()),
            "--input-dir must point to a folder containing .epub books.",
            "Pass a valid folder path with --input-dir and try again.",
        ));
    }

    let _ = extract_state_db_filename(&options.state_db_path)?;

    Ok(())
}

fn ensure_real_directory(dir: &Path, label: &str) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(Diagnostic::invalid_input(
                    format!(
                        "'{}' is a symbolic link, which skill_builder does not follow.",
                        dir.display()
                    ),
                    "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
                    format!("Pass a real directory path for --{}-dir.", label),
                ));
            }
            if !meta.is_dir() {
                return Err(Diagnostic::invalid_input(
                    format!("'{}' exists but is not a directory.", dir.display()),
                    format!("skill_builder batch requires a folder path for --{}-dir.", label),
                    format!("Pass a directory path for --{}-dir and try again.", label),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir_all(dir)
            .map_err(|create_err| Diagnostic::io(&format!("create {} directory", label), Some(dir), &create_err)),
        Err(err) => Err(Diagnostic::io(
            &format!("inspect {} directory", label),
            Some(dir),
            &err,
        )),
    }
}

fn extract_state_db_filename(state_db_path: &Path) -> Result<String> {
    let name = state_db_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Diagnostic::invalid_input(
                format!(
                    "Invalid --state-db path '{}': missing file name.",
                    state_db_path.display()
                ),
                "Batch mode copies the state database back to --output-dir using its file name so interrupted runs can resume cleanly.",
                "Pass a file path such as --state-db ./scratch/state.db.",
            )
        })?;
    Ok(name.to_string())
}

fn file_name_utf8(path: &Path) -> Result<String> {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Diagnostic::invalid_input(
                format!("Path '{}' does not end with a valid file name.", path.display()),
                "Batch mode needs each file name to copy files to scratch and track progress.",
                "Ensure all files inside --input-dir have regular filenames.",
            )
        })
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn emit_heartbeat<W: Write>(out: &mut W, message: &str) -> Result<()> {
    write_line_flushed(out, &format!("[HEARTBEAT] {}", message))
}

fn write_line_flushed<W: Write>(out: &mut W, line: &str) -> Result<()> {
    let safe = to_ascii_safe(line);
    writeln!(out, "{}", safe)
        .map_err(|err| Diagnostic::io("write batch status line", None, &err))?;
    out.flush()
        .map_err(|err| Diagnostic::io("flush batch status output", None, &err))?;
    Ok(())
}

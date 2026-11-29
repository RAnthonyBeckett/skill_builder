//! Bounded single-chapter synthesis worker loop for `skill_builder build`.
//!
//! Coordinates EPUB parsing, best-effort bus registration, SQLite checkpointing,
//! direct OpenAI-compatible HTTP calls to local model endpoints, periodic
//! `[HEARTBEAT]` progress output, targeted retry correction prompts, and
//! per-chapter validated JSON output files.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::assemble::{assemble_book_skills_with_pdf, ChapterAssemblyInput};
pub use crate::assemble::DEFAULT_REFERENCE_TABLE_MIN_ROWS;
use crate::audit::{audit_path, AuditIssue};
use crate::bus::{format_bus_info_line, register_with_bus};
use crate::diagnostics::{to_ascii_safe, Diagnostic, Result};
use crate::epub::parse_epub;
use crate::inspect::detect_companion_pdf;
pub use crate::pdf_worker::DEFAULT_MIN_FIGURE_PX;
use crate::pdf_worker::{resolve_pdf_worker_plan, PdfFigureSession, PdfWorkerPlan};
use crate::routes::{
    format_endpoint_host_port, format_timeout_label, RouteConfig, RouteEndpoint, RoutesFile,
};
use crate::state::{ChapterStatus, StateDb};
use crate::synthesis::{
    build_chapter_user_prompt, build_chat_request_body_with_schema, build_evals_retry_messages,
    build_evals_system_prompt, build_evals_user_prompt, build_retry_messages, build_system_prompt,
    chapter_synthesis_json_schema, extract_assistant_content, parse_and_validate_chapter_synthesis,
    parse_and_validate_skill_evals, shorten_single_line, skill_evals_json_schema, slugify,
    ChapterSynthesis, ChatMessage,
};

/// Default relative directory where build outputs are written.
pub const DEFAULT_OUTPUT_DIR: &str = "./output";

/// Default maximum total attempts per chapter before marking it failed.
pub const DEFAULT_MAX_RETRIES: u32 = 3;

/// Default interval in seconds between waiting `[HEARTBEAT]` lines.
pub const DEFAULT_HEARTBEAT_SECS: u64 = 15;

/// Runtime options for `skill_builder build`.
#[derive(Debug, Clone)]
pub struct BuildOptions {
    pub epub_path: PathBuf,
    pub routes_path: PathBuf,
    pub topic: String,
    pub state_db_path: PathBuf,
    pub output_dir: PathBuf,
    pub max_retries: u32,
    pub bus_url: String,
    pub no_bus: bool,
    pub max_chapter_chars: usize,
    pub heartbeat_secs: u64,
    pub reference_table_min_rows: usize,
    pub pdf_path: Option<PathBuf>,
    pub python_path: Option<PathBuf>,
    pub no_pdf_worker: bool,
    pub min_figure_px: u32,
    pub stop_after_chapters: Option<usize>,
}

/// Summary of one chapter that exhausted retries and was marked `failed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedChapterSummary {
    pub chapter_ordinal: usize,
    pub total_chapters: usize,
    pub spine_index: usize,
    pub title: String,
    pub reason: String,
}

/// Summary of one assembled skill whose day-one evals call exhausted retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedEvalSummary {
    pub skill_slug: String,
    pub reason: String,
}

/// Final outcome returned by [`run_build`] and [`run_build_with_writer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSummary {
    pub book_title: String,
    pub book_slug: String,
    pub total_chapters: usize,
    pub skipped_non_chapters: usize,
    pub already_done: usize,
    pub completed_this_run: usize,
    pub failed_chapters: Vec<FailedChapterSummary>,
    pub assembled_skills: Vec<String>,
    pub failed_evals: Vec<FailedEvalSummary>,
    pub audit_issues: Vec<AuditIssue>,
    pub stopped_early: bool,
}

enum EndpointCallError {
    Timeout {
        endpoint: String,
        timeout_ms: u64,
    },
    HttpStatus {
        endpoint: String,
        status: u16,
        detail: String,
    },
    Transport {
        endpoint: String,
        detail: String,
    },
    InvalidEnvelope {
        endpoint: String,
        detail: String,
    },
}

impl EndpointCallError {
    fn plain_reason(&self) -> String {
        match self {
            EndpointCallError::Timeout {
                endpoint,
                timeout_ms,
            } => format!(
                "request to {} timed out after {}",
                endpoint,
                format_timeout_label(*timeout_ms)
            ),
            EndpointCallError::HttpStatus {
                endpoint,
                status,
                detail,
            } => {
                if detail.is_empty() {
                    format!("local model endpoint {} returned HTTP {}", endpoint, status)
                } else {
                    format!(
                        "local model endpoint {} returned HTTP {}: {}",
                        endpoint,
                        status,
                        shorten_single_line(detail, 140)
                    )
                }
            }
            EndpointCallError::Transport { endpoint, detail } => format!(
                "could not reach local model endpoint {}: {}",
                endpoint,
                shorten_single_line(detail, 140)
            ),
            EndpointCallError::InvalidEnvelope { endpoint, detail } => format!(
                "local model endpoint {} returned an unreadable response: {}",
                endpoint,
                shorten_single_line(detail, 140)
            ),
        }
    }
}

/// Execute `skill_builder build` synchronously on a Tokio runtime, printing heartbeats to stdout.
pub fn run_build(options: &BuildOptions) -> Result<BuildSummary> {
    let runtime = tokio::runtime::Runtime::new().map_err(|err| {
        Diagnostic::io("initialize async runtime for build", None, &err)
    })?;
    let mut stdout = io::stdout();
    runtime.block_on(run_build_with_writer(options, &mut stdout))
}

/// Execute `skill_builder build` asynchronously, writing all `[INFO]` and `[HEARTBEAT]`
/// lines to `out` and flushing after every line.
pub async fn run_build_with_writer<W: Write>(
    options: &BuildOptions,
    out: &mut W,
) -> Result<BuildSummary> {
    validate_build_options(options)?;

    let routes_file = RoutesFile::load(&options.routes_path)?;
    let route = routes_file.find_route(&options.topic)?;

    // Parse EPUB using Phase 2's chapter/skipped classifier: only `book.chapters`
    // (SpineItemKind::Chapter) are ever registered or sent to a model.
    let book = parse_epub(&options.epub_path)?;
    let pdf_plan = resolve_pdf_worker_plan(
        &options.epub_path,
        options.pdf_path.as_deref(),
        options.python_path.as_deref(),
        options.no_pdf_worker,
    );
    let companion_pdf = pdf_plan
        .resolved_pdf_path()
        .map(|p| p.display().to_string())
        .or_else(|| detect_companion_pdf(&options.epub_path).map(|p| p.display().to_string()));

    let client = reqwest::Client::new();

    // Best-effort bus registration (skipped silently when --no-bus is set).
    let bus_outcome = register_with_bus(&client, &options.bus_url, options.no_bus).await;
    if let Some(info_line) = format_bus_info_line(&bus_outcome) {
        write_line_flushed(out, &info_line)?;
    }

    // Graceful degradation notice when the optional PDF figure worker will not run.
    if let PdfWorkerPlan::EpubOnly { info_line } = &pdf_plan {
        write_line_flushed(out, info_line)?;
    }

    let db = StateDb::open(&options.state_db_path)?;
    let book_slug = slugify(&book.title, "book");
    let run_key = format!("build:{}", book_slug);

    let run_id = db.upsert_run(&run_key, "build")?;
    let book_id = db.upsert_book(
        run_id,
        &book_slug,
        &options.epub_path.display().to_string(),
        &book.title,
        book.chapters.len(),
        companion_pdf.as_deref(),
    )?;

    for chapter in &book.chapters {
        db.register_chapter(
            book_id,
            chapter.spine_index,
            &chapter.idref,
            &chapter.href,
            &chapter.title,
        )?;
    }
    for img in &book.embedded_images {
        db.register_asset(book_id, &img.archive_path, &img.media_type, img.byte_size)?;
    }

    // Recover any chapters left in_progress by a prior abrupt shutdown.
    let recovered = db.reset_in_progress_chapters(book_id)?;

    db.update_run_status(run_id, ChapterStatus::InProgress)?;
    db.update_book_status(book_id, ChapterStatus::InProgress)?;

    let stored_chapters = db.list_chapters(book_id)?;
    let done_spine_indices: HashSet<usize> = stored_chapters
        .iter()
        .filter(|row| row.status == ChapterStatus::Done)
        .map(|row| row.spine_index)
        .collect();

    let total_chapters = book.chapters.len();
    let already_done = book
        .chapters
        .iter()
        .filter(|ch| done_spine_indices.contains(&ch.spine_index))
        .count();
    let chapters_to_do = total_chapters.saturating_sub(already_done);
    let skipped_non_chapters = book.skipped_items.len();

    emit_heartbeat(
        out,
        &format!(
            "Build plan for \"{}\": {} chapter(s) to do, {} already done, {} skipped (not chapters).",
            to_ascii_safe(&book.title),
            chapters_to_do,
            already_done,
            skipped_non_chapters
        ),
    )?;

    if recovered > 0 {
        emit_heartbeat(
            out,
            &format!(
                "Recovered {} interrupted chapter(s) left in_progress from an earlier run; reset to pending.",
                recovered
            ),
        )?;
    }

    if options.stop_after_chapters == Some(0) {
        emit_heartbeat(
            out,
            "Stopping cleanly after 0 chapters (--stop-after-chapters 0).",
        )?;
        return Ok(BuildSummary {
            book_title: book.title,
            book_slug,
            total_chapters,
            skipped_non_chapters,
            already_done,
            completed_this_run: 0,
            failed_chapters: Vec::new(),
            assembled_skills: Vec::new(),
            failed_evals: Vec::new(),
            audit_issues: Vec::new(),
            stopped_early: true,
        });
    }

    let system_msg = ChatMessage::system(build_system_prompt());
    let chapters_output_dir = options
        .output_dir
        .join(&book_slug)
        .join("chapters");

    let mut completed_this_run = 0usize;
    let mut failed_chapters: Vec<FailedChapterSummary> = Vec::new();
    let mut stopped_early = false;

    for (idx, chapter) in book.chapters.iter().enumerate() {
        if done_spine_indices.contains(&chapter.spine_index) {
            continue;
        }

        let chapter_ordinal = idx + 1;
        let chapter_label = format!(
            "[Chapter {}/{}: \"{}\"]",
            chapter_ordinal,
            total_chapters,
            to_ascii_safe(&chapter.title)
        );

        db.mark_chapter_in_progress(book_id, chapter.spine_index)?;

        emit_heartbeat(
            out,
            &format!(
                "{} starting synthesis (code blocks: {}).",
                chapter_label,
                chapter.code_blocks.len()
            ),
        )?;

        let (user_prompt, truncation) = build_chapter_user_prompt(
            &book.title,
            chapter,
            chapter_ordinal,
            total_chapters,
            options.max_chapter_chars,
        );
        if let Some(info) = truncation {
            emit_heartbeat(
                out,
                &format!(
                    "{} chapter text truncated from {} to {} characters (--max-chapter-chars).",
                    chapter_label, info.original_chars, info.kept_chars
                ),
            )?;
        }

        let base_user_msg = ChatMessage::user(user_prompt);
        let mut messages = vec![system_msg.clone(), base_user_msg.clone()];
        let mut chapter_succeeded = false;

        for attempt in 1..=options.max_retries {
            let call_outcome = call_route_with_heartbeat(
                route,
                &client,
                &messages,
                "chapter_synthesis",
                chapter_synthesis_json_schema(),
                &chapter_label,
                attempt,
                options.max_retries,
                options.heartbeat_secs,
                out,
            )
            .await?;

            match call_outcome {
                Ok(raw_content) => match parse_and_validate_chapter_synthesis(&raw_content) {
                    Ok(synthesis) => {
                        let mut pretty_json =
                            serde_json::to_string_pretty(&synthesis).map_err(|err| {
                                Diagnostic::invalid_input(
                                    format!(
                                        "Could not serialize validated JSON for {}.",
                                        chapter_label
                                    ),
                                    "Validated chapter synthesis must be serialized before saving to disk and SQLite.",
                                    "Inspect the chapter input and retry the build.",
                                )
                                .with_detail(err.to_string())
                            })?;
                        pretty_json.push('\n');

                        let file_path = write_chapter_json_file(
                            &chapters_output_dir,
                            chapter_ordinal,
                            &chapter.title,
                            &pretty_json,
                        )?;

                        db.mark_chapter_done(book_id, chapter.spine_index, &pretty_json)?;

                        emit_heartbeat(
                            out,
                            &format!(
                                "{} saved validated JSON to {}",
                                chapter_label,
                                to_ascii_safe(&file_path.display().to_string())
                            ),
                        )?;

                        completed_this_run += 1;
                        chapter_succeeded = true;
                        break;
                    }
                    Err(parse_err) => {
                        let plain_reason = parse_err.plain_reason();
                        if attempt < options.max_retries {
                            db.record_chapter_retry(book_id, chapter.spine_index, &plain_reason)?;
                            emit_heartbeat(
                                out,
                                &format!(
                                    "{} {}; retrying, attempt {} of {}.",
                                    chapter_label,
                                    plain_reason,
                                    attempt + 1,
                                    options.max_retries
                                ),
                            )?;
                            messages = build_retry_messages(
                                &system_msg,
                                &base_user_msg,
                                &raw_content,
                                parse_err.detailed_error(),
                            );
                        } else {
                            db.mark_chapter_failed(book_id, chapter.spine_index, &plain_reason)?;
                            emit_heartbeat(
                                out,
                                &format!(
                                    "{} marked failed after {} attempt(s): {}.",
                                    chapter_label, options.max_retries, plain_reason
                                ),
                            )?;
                            failed_chapters.push(FailedChapterSummary {
                                chapter_ordinal,
                                total_chapters,
                                spine_index: chapter.spine_index,
                                title: chapter.title.clone(),
                                reason: plain_reason,
                            });
                        }
                    }
                },
                Err(call_err) => {
                    let plain_reason = call_err.plain_reason();
                    if attempt < options.max_retries {
                        db.record_chapter_retry(book_id, chapter.spine_index, &plain_reason)?;
                        emit_heartbeat(
                            out,
                            &format!(
                                "{} {}; retrying, attempt {} of {}.",
                                chapter_label,
                                plain_reason,
                                attempt + 1,
                                options.max_retries
                            ),
                        )?;
                        // No invalid model JSON was produced; keep the clean bounded chapter prompt.
                        messages = vec![system_msg.clone(), base_user_msg.clone()];
                    } else {
                        db.mark_chapter_failed(book_id, chapter.spine_index, &plain_reason)?;
                        emit_heartbeat(
                            out,
                            &format!(
                                "{} marked failed after {} attempt(s): {}.",
                                chapter_label, options.max_retries, plain_reason
                            ),
                        )?;
                        failed_chapters.push(FailedChapterSummary {
                            chapter_ordinal,
                            total_chapters,
                            spine_index: chapter.spine_index,
                            title: chapter.title.clone(),
                            reason: plain_reason,
                        });
                    }
                }
            }
        }

        if chapter_succeeded {
            if let Some(limit) = options.stop_after_chapters {
                if completed_this_run >= limit {
                    emit_heartbeat(
                        out,
                        &format!(
                            "Stopping cleanly after saving {} chapter(s) (--stop-after-chapters {}).",
                            completed_this_run, limit
                        ),
                    )?;
                    stopped_early = true;
                    break;
                }
            }
        }
    }

    let total_done = already_done + completed_this_run;
    let mut assembled_skills: Vec<String> = Vec::new();
    let mut failed_evals: Vec<FailedEvalSummary> = Vec::new();
    let mut audit_issues: Vec<AuditIssue> = Vec::new();

    if !stopped_early && failed_chapters.is_empty() && total_done == total_chapters {
        // Phase 4 Step 1 & 2: Deterministic domain-scoped skill assembly from stored chapter JSON.
        let latest_rows = db.list_chapters(book_id)?;
        let mut synthesis_by_spine: HashMap<usize, ChapterSynthesis> = HashMap::new();
        for row in &latest_rows {
            if let Some(raw_json) = &row.validated_json {
                let parsed: ChapterSynthesis = serde_json::from_str(raw_json).map_err(|err| {
                    Diagnostic::invalid_input(
                        format!(
                            "Stored synthesis JSON for chapter '{}' in state database could not be parsed.",
                            to_ascii_safe(&row.title)
                        ),
                        "Skill assembly requires valid stored chapter synthesis JSON for every completed chapter.",
                        "Re-run the chapter synthesis or use a fresh --state-db path.",
                    )
                    .with_detail(err.to_string())
                })?;
                synthesis_by_spine.insert(row.spine_index, parsed);
            }
        }

        let mut assembly_inputs: Vec<ChapterAssemblyInput<'_>> =
            Vec::with_capacity(book.chapters.len());
        for (idx, chapter) in book.chapters.iter().enumerate() {
            let synthesis = synthesis_by_spine
                .remove(&chapter.spine_index)
                .ok_or_else(|| {
                    Diagnostic::invalid_input(
                        format!(
                            "Missing stored synthesis JSON for completed chapter '{}'.",
                            to_ascii_safe(&chapter.title)
                        ),
                        "Every chapter must have validated JSON stored before assembling domain skills.",
                        "Re-run build with a clean --state-db path to regenerate missing chapter JSON.",
                    )
                })?;
            assembly_inputs.push(ChapterAssemblyInput {
                chapter,
                chapter_ordinal: idx + 1,
                synthesis,
            });
        }

        emit_heartbeat(
            out,
            &format!(
                "All {} chapter(s) done; assembling domain-scoped skills for \"{}\"...",
                total_chapters,
                to_ascii_safe(&book.title)
            ),
        )?;

        let mut pdf_session = match &pdf_plan {
            PdfWorkerPlan::Ready {
                pdf_path,
                python_path,
            } => Some(PdfFigureSession::new(
                pdf_path.clone(),
                python_path.clone(),
                options.min_figure_px,
                client.clone(),
            )),
            PdfWorkerPlan::EpubOnly { .. } => None,
        };

        let assembly = assemble_book_skills_with_pdf(
            &book,
            &options.epub_path,
            &options.output_dir,
            &book_slug,
            &assembly_inputs,
            options.reference_table_min_rows,
            pdf_session.as_mut(),
            out,
        )
        .await?;

        // Shut down the optional PDF worker cleanly as soon as asset extraction completes.
        drop(pdf_session);

        assembled_skills = assembly
            .skills
            .iter()
            .map(|s| s.skill_slug.clone())
            .collect();

        emit_heartbeat(
            out,
            &format!(
                "Assembled {} domain-scoped skill(s) and wrote {}.",
                assembly.skills.len(),
                to_ascii_safe(&assembly.book_manifest_path.display().to_string())
            ),
        )?;

        // Phase 4 Step 3: Day-one evals pass (one bounded model call per skill, SQLite-checkpointed).
        for skill in &assembly.skills {
            db.register_skill_eval(book_id, &skill.skill_slug)?;
        }
        let recovered_evals = db.reset_in_progress_skill_evals(book_id)?;
        if recovered_evals > 0 {
            emit_heartbeat(
                out,
                &format!(
                    "Recovered {} interrupted skill eval(s) left in_progress from an earlier run; reset to pending.",
                    recovered_evals
                ),
            )?;
        }

        let evals_system_msg = ChatMessage::system(build_evals_system_prompt());
        let total_skills = assembly.skills.len();

        for (s_idx, skill) in assembly.skills.iter().enumerate() {
            let skill_label = format!(
                "[Skill {}/{}: \"{}\"]",
                s_idx + 1,
                total_skills,
                to_ascii_safe(&skill.skill_slug)
            );

            if let Some(existing) = db.get_skill_eval(book_id, &skill.skill_slug)? {
                if existing.status == ChapterStatus::Done {
                    if let Some(stored_json) = existing.validated_json {
                        let evals_path = write_skill_evals_file(&skill.skill_dir, &stored_json)?;
                        emit_heartbeat(
                            out,
                            &format!(
                                "{} evals already done in checkpoint; ensured {} without repeating model call.",
                                skill_label,
                                to_ascii_safe(&evals_path.display().to_string())
                            ),
                        )?;
                        continue;
                    }
                }
            }

            db.mark_skill_eval_in_progress(book_id, &skill.skill_slug)?;
            emit_heartbeat(
                out,
                &format!("{} generating day-one trigger evals...", skill_label),
            )?;

            let eval_user_prompt = build_evals_user_prompt(
                &skill.skill_slug,
                &book.title,
                &skill.description,
                &skill.chapter_titles,
                &skill.use_when,
                &skill.not_for,
                &skill.framework_names,
            );
            let base_user_msg = ChatMessage::user(eval_user_prompt);
            let mut messages = vec![evals_system_msg.clone(), base_user_msg.clone()];

            for attempt in 1..=options.max_retries {
                let call_outcome = call_route_with_heartbeat(
                    route,
                    &client,
                    &messages,
                    "skill_evals",
                    skill_evals_json_schema(),
                    &skill_label,
                    attempt,
                    options.max_retries,
                    options.heartbeat_secs,
                    out,
                )
                .await?;

                match call_outcome {
                    Ok(raw_content) => {
                        match parse_and_validate_skill_evals(&raw_content, &skill.skill_slug) {
                            Ok(evals) => {
                                let mut pretty_json =
                                    serde_json::to_string_pretty(&evals).map_err(|err| {
                                        Diagnostic::invalid_input(
                                            format!(
                                                "Could not serialize validated evals JSON for {}.",
                                                skill_label
                                            ),
                                            "Validated evals must be serialized before saving to evals/evals.json and SQLite.",
                                            "Inspect the skill metadata and retry the build.",
                                        )
                                        .with_detail(err.to_string())
                                    })?;
                                pretty_json.push('\n');

                                let evals_path =
                                    write_skill_evals_file(&skill.skill_dir, &pretty_json)?;
                                db.mark_skill_eval_done(book_id, &skill.skill_slug, &pretty_json)?;

                                emit_heartbeat(
                                    out,
                                    &format!(
                                        "{} saved validated evals to {}",
                                        skill_label,
                                        to_ascii_safe(&evals_path.display().to_string())
                                    ),
                                )?;
                                break;
                            }
                            Err(parse_err) => {
                                let plain_reason = parse_err.plain_reason();
                                if attempt < options.max_retries {
                                    db.record_skill_eval_retry(
                                        book_id,
                                        &skill.skill_slug,
                                        &plain_reason,
                                    )?;
                                    emit_heartbeat(
                                        out,
                                        &format!(
                                            "{} {}; retrying, attempt {} of {}.",
                                            skill_label,
                                            plain_reason,
                                            attempt + 1,
                                            options.max_retries
                                        ),
                                    )?;
                                    messages = build_evals_retry_messages(
                                        &evals_system_msg,
                                        &base_user_msg,
                                        &raw_content,
                                        &skill.skill_slug,
                                        parse_err.detailed_error(),
                                    );
                                } else {
                                    db.mark_skill_eval_failed(
                                        book_id,
                                        &skill.skill_slug,
                                        &plain_reason,
                                    )?;
                                    emit_heartbeat(
                                        out,
                                        &format!(
                                            "{} evals marked failed after {} attempt(s): {}.",
                                            skill_label, options.max_retries, plain_reason
                                        ),
                                    )?;
                                    failed_evals.push(FailedEvalSummary {
                                        skill_slug: skill.skill_slug.clone(),
                                        reason: plain_reason,
                                    });
                                }
                            }
                        }
                    }
                    Err(call_err) => {
                        let plain_reason = call_err.plain_reason();
                        if attempt < options.max_retries {
                            db.record_skill_eval_retry(book_id, &skill.skill_slug, &plain_reason)?;
                            emit_heartbeat(
                                out,
                                &format!(
                                    "{} {}; retrying, attempt {} of {}.",
                                    skill_label,
                                    plain_reason,
                                    attempt + 1,
                                    options.max_retries
                                ),
                            )?;
                            messages = vec![evals_system_msg.clone(), base_user_msg.clone()];
                        } else {
                            db.mark_skill_eval_failed(book_id, &skill.skill_slug, &plain_reason)?;
                            emit_heartbeat(
                                out,
                                &format!(
                                    "{} evals marked failed after {} attempt(s): {}.",
                                    skill_label, options.max_retries, plain_reason
                                ),
                            )?;
                            failed_evals.push(FailedEvalSummary {
                                skill_slug: skill.skill_slug.clone(),
                                reason: plain_reason,
                            });
                        }
                    }
                }
            }
        }

        // Phase 4 Step 5: Run deterministic structural audit automatically at the end of build.
        let audit_report = audit_path(&assembly.book_dir)?;
        if audit_report.is_clean() {
            emit_heartbeat(
                out,
                &format!(
                    "Audit passed: {} skill(s) checked, 0 problem(s) found.",
                    audit_report.skills_checked
                ),
            )?;
        } else {
            emit_heartbeat(
                out,
                &format!(
                    "Audit found {} problem(s) across {} skill(s):",
                    audit_report.issues.len(),
                    audit_report.skills_checked
                ),
            )?;
            for issue in &audit_report.issues {
                write_line_flushed(out, &issue.format_one_line())?;
            }
        }
        audit_issues = audit_report.issues;
    }

    if !stopped_early {
        let final_status = if failed_chapters.is_empty()
            && failed_evals.is_empty()
            && total_done == total_chapters
        {
            ChapterStatus::Done
        } else {
            ChapterStatus::Failed
        };
        db.update_book_status(book_id, final_status)?;
        db.update_run_status(run_id, final_status)?;
    }

    emit_heartbeat(
        out,
        &format!(
            "Build summary for \"{}\": {} of {} chapter(s) done ({} completed this run, {} already done), {} failed, {} skipped (not chapters), {} skill(s) assembled.",
            to_ascii_safe(&book.title),
            total_done,
            total_chapters,
            completed_this_run,
            already_done,
            failed_chapters.len(),
            skipped_non_chapters,
            assembled_skills.len()
        ),
    )?;

    if !failed_chapters.is_empty() {
        write_line_flushed(
            out,
            &format!("Failed chapters ({}):", failed_chapters.len()),
        )?;
        for failed in &failed_chapters {
            write_line_flushed(
                out,
                &format!(
                    "  - [Chapter {}/{}: \"{}\"] {}",
                    failed.chapter_ordinal,
                    failed.total_chapters,
                    to_ascii_safe(&failed.title),
                    to_ascii_safe(&failed.reason)
                ),
            )?;
        }
        write_line_flushed(
            out,
            "To re-run only the failed and pending chapters (completed chapters are skipped automatically), run:",
        )?;
        write_line_flushed(
            out,
            &format!(
                "  skill_builder build \"{}\" --routes \"{}\" --state-db \"{}\" --output-dir \"{}\"",
                to_ascii_safe(&options.epub_path.display().to_string()),
                to_ascii_safe(&options.routes_path.display().to_string()),
                to_ascii_safe(&options.state_db_path.display().to_string()),
                to_ascii_safe(&options.output_dir.display().to_string()),
            ),
        )?;
    }

    if !failed_evals.is_empty() {
        write_line_flushed(
            out,
            &format!("Failed skill evals ({}):", failed_evals.len()),
        )?;
        for failed in &failed_evals {
            write_line_flushed(
                out,
                &format!(
                    "  - [Skill \"{}\"] {}",
                    to_ascii_safe(&failed.skill_slug),
                    to_ascii_safe(&failed.reason)
                ),
            )?;
        }
        write_line_flushed(
            out,
            "To retry only unfinished skill evals (completed chapters and evals are skipped automatically), re-run the same build command.",
        )?;
    }

    Ok(BuildSummary {
        book_title: book.title,
        book_slug,
        total_chapters,
        skipped_non_chapters,
        already_done,
        completed_this_run,
        failed_chapters,
        assembled_skills,
        failed_evals,
        audit_issues,
        stopped_early,
    })
}

#[allow(clippy::too_many_arguments)]
async fn call_route_with_heartbeat<W: Write>(
    route: &RouteConfig,
    client: &reqwest::Client,
    messages: &[ChatMessage],
    schema_name: &str,
    schema: serde_json::Value,
    chapter_label: &str,
    attempt: u32,
    max_retries: u32,
    heartbeat_secs: u64,
    out: &mut W,
) -> Result<std::result::Result<String, EndpointCallError>> {
    let mut last_error: Option<EndpointCallError> = None;

    for (ep_idx, endpoint) in route.endpoints.iter().enumerate() {
        let host_port = format_endpoint_host_port(&endpoint.url);
        let allowed_label = format_timeout_label(endpoint.timeout_ms);
        let request_body =
            build_chat_request_body_with_schema(endpoint, messages, schema_name, schema.clone());

        emit_heartbeat(
            out,
            &format!(
                "{} sent request to {} (attempt {} of {}, timeout {}).",
                chapter_label, host_port, attempt, max_retries, allowed_label
            ),
        )?;

        let req_fut = send_post_json(client, endpoint, &host_port, &request_body);
        tokio::pin!(req_fut);

        let started = Instant::now();
        let mut ticker = tokio::time::interval(Duration::from_secs(heartbeat_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await; // consume immediate t=0 tick

        let outcome = loop {
            tokio::select! {
                res = &mut req_fut => break res,
                _ = ticker.tick() => {
                    let elapsed_ms = started.elapsed().as_millis();
                    let elapsed_secs = ((elapsed_ms + 500) / 1_000).max(1);
                    emit_heartbeat(
                        out,
                        &format!(
                            "{} still waiting for the model, {}s elapsed of {} allowed.",
                            chapter_label, elapsed_secs, allowed_label
                        ),
                    )?;
                }
            }
        };

        match outcome {
            Ok(content) => return Ok(Ok(content)),
            Err(err) => {
                let can_fallback = route.fallback && (ep_idx + 1) < route.endpoints.len();
                if can_fallback {
                    emit_heartbeat(
                        out,
                        &format!(
                            "{} endpoint {} failed ({}); falling back to next configured local endpoint.",
                            chapter_label,
                            host_port,
                            err.plain_reason()
                        ),
                    )?;
                    last_error = Some(err);
                } else {
                    return Ok(Err(err));
                }
            }
        }
    }

    Ok(Err(last_error.unwrap_or(EndpointCallError::Transport {
        endpoint: "unknown-endpoint".to_string(),
        detail: "no endpoints configured for route".to_string(),
    })))
}

async fn send_post_json(
    client: &reqwest::Client,
    endpoint: &RouteEndpoint,
    host_port: &str,
    request_body: &serde_json::Value,
) -> std::result::Result<String, EndpointCallError> {
    let timeout = Duration::from_millis(endpoint.timeout_ms);
    let mut builder = client
        .post(&endpoint.url)
        .json(request_body)
        .timeout(timeout);

    // Send configured headers without ever logging their names or values.
    for (key, value) in &endpoint.headers {
        builder = builder.header(key.as_str(), value.as_str());
    }

    let response_result = tokio::time::timeout(timeout, async {
        let resp = builder.send().await?;
        let status = resp.status();
        let body = resp.text().await?;
        Ok::<(u16, bool, String), reqwest::Error>((status.as_u16(), status.is_success(), body))
    })
    .await;

    match response_result {
        Err(_) => Err(EndpointCallError::Timeout {
            endpoint: host_port.to_string(),
            timeout_ms: endpoint.timeout_ms,
        }),
        Ok(Err(err)) => {
            if err.is_timeout() {
                Err(EndpointCallError::Timeout {
                    endpoint: host_port.to_string(),
                    timeout_ms: endpoint.timeout_ms,
                })
            } else {
                Err(EndpointCallError::Transport {
                    endpoint: host_port.to_string(),
                    detail: err.to_string(),
                })
            }
        }
        Ok(Ok((status, is_success, body))) => {
            if !is_success {
                return Err(EndpointCallError::HttpStatus {
                    endpoint: host_port.to_string(),
                    status,
                    detail: extract_http_error_snippet(&body),
                });
            }
            extract_assistant_content(&body).map_err(|detail| EndpointCallError::InvalidEnvelope {
                endpoint: host_port.to_string(),
                detail,
            })
        }
    }
}

fn extract_http_error_snippet(body: &str) -> String {
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
        {
            return shorten_single_line(msg, 140);
        }
    }
    shorten_single_line(body, 140)
}

fn write_chapter_json_file(
    chapters_dir: &Path,
    chapter_ordinal: usize,
    chapter_title: &str,
    pretty_json: &str,
) -> Result<PathBuf> {
    if !chapters_dir.exists() {
        fs::create_dir_all(chapters_dir)
            .map_err(|err| Diagnostic::io("create chapters output folder", Some(chapters_dir), &err))?;
    }

    let chapter_slug = slugify(chapter_title, "chapter");
    let filename = format!("{:02}-{}.json", chapter_ordinal, chapter_slug);
    let file_path = chapters_dir.join(filename);

    fs::write(&file_path, pretty_json)
        .map_err(|err| Diagnostic::io("write chapter synthesis JSON file", Some(&file_path), &err))?;

    Ok(file_path)
}

fn write_skill_evals_file(skill_dir: &Path, pretty_json: &str) -> Result<PathBuf> {
    let evals_dir = skill_dir.join("evals");
    if !evals_dir.exists() {
        fs::create_dir_all(&evals_dir)
            .map_err(|err| Diagnostic::io("create skill evals folder", Some(&evals_dir), &err))?;
    }
    let file_path = evals_dir.join("evals.json");
    fs::write(&file_path, pretty_json)
        .map_err(|err| Diagnostic::io("write evals/evals.json", Some(&file_path), &err))?;
    Ok(file_path)
}

fn validate_build_options(options: &BuildOptions) -> Result<()> {
    if options.max_retries == 0 {
        return Err(Diagnostic::invalid_input(
            "Invalid --max-retries value: 0.",
            "Each chapter needs at least 1 attempt to call the local model.",
            "Pass --max-retries 1 or higher (default is 3) and run the command again.",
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

    let epub_meta = fs::symlink_metadata(&options.epub_path)
        .map_err(|err| Diagnostic::io("inspect EPUB file", Some(&options.epub_path), &err))?;
    if epub_meta.file_type().is_symlink() {
        return Err(Diagnostic::invalid_input(
            format!(
                "'{}' is a symbolic link, which skill_builder does not follow.",
                options.epub_path.display()
            ),
            "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
            "Pass the real path to the .epub file instead.",
        ));
    }
    if !epub_meta.is_file() {
        return Err(Diagnostic::invalid_input(
            format!("'{}' is not a regular .epub file.", options.epub_path.display()),
            "skill_builder build operates on one EPUB file at a time.",
            "Pass a path to a regular .epub file and try again.",
        ));
    }

    if let Ok(out_meta) = fs::symlink_metadata(&options.output_dir) {
        if out_meta.file_type().is_symlink() {
            return Err(Diagnostic::invalid_input(
                format!(
                    "'{}' is a symbolic link, which skill_builder does not follow.",
                    options.output_dir.display()
                ),
                "To stay identical and safe across Windows, macOS, and Linux, skill_builder avoids symlinks.",
                "Pass a real folder path with --output-dir.",
            ));
        }
    }

    Ok(())
}

fn emit_heartbeat<W: Write>(out: &mut W, message: &str) -> Result<()> {
    write_line_flushed(out, &format!("[HEARTBEAT] {}", message))
}

fn write_line_flushed<W: Write>(out: &mut W, line: &str) -> Result<()> {
    let safe = to_ascii_safe(line);
    writeln!(out, "{}", safe)
        .map_err(|err| Diagnostic::io("write status line", None, &err))?;
    out.flush()
        .map_err(|err| Diagnostic::io("flush status output", None, &err))?;
    Ok(())
}

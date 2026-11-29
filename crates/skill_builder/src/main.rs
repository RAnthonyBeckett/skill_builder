use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use skill_builder::audit::{audit_path, format_audit_report};
use skill_builder::batch::{run_batch, BatchOptions, DEFAULT_SCRATCH_DIR};
use skill_builder::build::{
    run_build, BuildOptions, DEFAULT_HEARTBEAT_SECS, DEFAULT_MAX_RETRIES, DEFAULT_MIN_FIGURE_PX,
    DEFAULT_OUTPUT_DIR, DEFAULT_REFERENCE_TABLE_MIN_ROWS,
};
use skill_builder::bus::DEFAULT_BUS_URL;
use skill_builder::inspect::{format_inspection_report, inspect_path, DEFAULT_TPS};
use skill_builder::router::{format_router_summary, run_router};
use skill_builder::routes::{DEFAULT_ROUTES_PATH, DEFAULT_TOPIC};
use skill_builder::state::DEFAULT_STATE_DB;
use skill_builder::synthesis::DEFAULT_MAX_CHAPTER_CHARS;

/// Turn any technical book (EPUB and optional companion PDF) into focused agent skills.
#[derive(Debug, Parser)]
#[command(name = "skill_builder", version, about)]
struct Cli {
    /// Path to the SQLite checkpoint database (used by stateful commands; inspect never writes it).
    #[arg(long, global = true, default_value = DEFAULT_STATE_DB)]
    state_db: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect an EPUB (or folder of EPUBs) and print a plain-English execution plan (dry run).
    Inspect {
        /// Path to one .epub file or a folder containing .epub files.
        path: PathBuf,
        /// Assumed local model generation speed in tokens per second for rough runtime estimates.
        #[arg(long, default_value_t = DEFAULT_TPS)]
        tps: f64,
    },
    /// Synthesize chapters, assemble focused skills, generate day-one evals, and audit output.
    Build {
        /// Path to the input .epub file.
        epub: PathBuf,
        /// Path to routes.json defining local model endpoints.
        #[arg(long, default_value = DEFAULT_ROUTES_PATH)]
        routes: PathBuf,
        /// Route topic_pattern to select from routes.json.
        #[arg(long, default_value = DEFAULT_TOPIC)]
        topic: String,
        /// Directory where book skills and chapter outputs are written.
        #[arg(long, default_value = DEFAULT_OUTPUT_DIR)]
        output_dir: PathBuf,
        /// Maximum attempts per chapter or skill eval before marking it failed.
        #[arg(long, default_value_t = DEFAULT_MAX_RETRIES)]
        max_retries: u32,
        /// Base URL of the optional local agent message bus.
        #[arg(long, default_value = DEFAULT_BUS_URL)]
        bus_url: String,
        /// Skip best-effort registration with the local message bus silently.
        #[arg(long, default_value_t = false)]
        no_bus: bool,
        /// Maximum characters of chapter plain text sent in a single prompt.
        #[arg(long, default_value_t = DEFAULT_MAX_CHAPTER_CHARS)]
        max_chapter_chars: usize,
        /// Seconds between waiting heartbeat lines while a model request is in flight.
        #[arg(long, default_value_t = DEFAULT_HEARTBEAT_SECS)]
        heartbeat_secs: u64,
        /// Minimum data rows required to promote a structured table into data/reference.db.
        #[arg(long, default_value_t = DEFAULT_REFERENCE_TABLE_MIN_ROWS)]
        reference_table_min_rows: usize,
        /// Optional companion PDF path for on-demand higher-resolution figure extraction.
        #[arg(long)]
        pdf: Option<PathBuf>,
        /// Optional Python interpreter path for the local pdf_visuals worker.
        #[arg(long)]
        python: Option<PathBuf>,
        /// Disable the optional Python PDF figure worker and continue in EPUB-only mode.
        #[arg(long, default_value_t = false)]
        no_pdf_worker: bool,
        /// Minimum pixel size on the longer side for EPUB figures before requesting PDF extraction.
        #[arg(long, default_value_t = DEFAULT_MIN_FIGURE_PX)]
        min_figure_px: u32,
        /// Hidden test-only flag: exit cleanly right after saving N chapters.
        #[arg(long, hide = true)]
        stop_after_chapters: Option<usize>,
    },
    /// Index generated skill folders and .zip archives into SKILL_ROUTER.md and router.json.
    Router {
        /// Output directory containing generated skill folders and/or .zip archives.
        output_dir: PathBuf,
    },
    /// Deterministically audit a skill folder, book folder, or whole output directory.
    Audit {
        /// Path to one skill folder, a book folder, or a whole output folder.
        target_dir: PathBuf,
    },
    /// Process a folder of EPUB books one at a time on local scratch storage, zipping finished books and syncing SQLite state back to --output-dir.
    ///
    /// State DB resume rule: batch reads --state-db at startup. If --state-db does not exist
    /// yet, batch checks <output-dir>/<state-db file name> (copied back after every book by an
    /// earlier run) and resumes from that copy automatically.
    #[command(
        after_help = "State DB resume rule: if --state-db is absent at startup but <output-dir>/<state-db file name> exists from an earlier run, skill_builder batch copies it into --state-db and resumes, skipping completed books."
    )]
    Batch {
        /// Folder containing input .epub books (and optional matching-stem companion .pdf files).
        #[arg(long)]
        input_dir: PathBuf,
        /// Fast local scratch folder where one book at a time is copied, built, audited, and then wiped.
        #[arg(long, default_value = DEFAULT_SCRATCH_DIR)]
        scratch_dir: PathBuf,
        /// Durable destination folder for finished <book-slug>.zip archives, synced state DB copy, SKILL_ROUTER.md, and router.json.
        #[arg(long, default_value = DEFAULT_OUTPUT_DIR)]
        output_dir: PathBuf,
        /// Path to routes.json defining local model endpoints.
        #[arg(long, default_value = DEFAULT_ROUTES_PATH)]
        routes: PathBuf,
        /// Route topic_pattern to select from routes.json.
        #[arg(long, default_value = DEFAULT_TOPIC)]
        topic: String,
        /// Maximum attempts per chapter or skill eval before marking it failed.
        #[arg(long, default_value_t = DEFAULT_MAX_RETRIES)]
        max_retries: u32,
        /// Base URL of the optional local agent message bus.
        #[arg(long, default_value = DEFAULT_BUS_URL)]
        bus_url: String,
        /// Skip best-effort registration with the local message bus silently.
        #[arg(long, default_value_t = false)]
        no_bus: bool,
        /// Optional Python interpreter path for the local pdf_visuals worker.
        #[arg(long)]
        python: Option<PathBuf>,
        /// Disable the optional Python PDF figure worker and continue in EPUB-only mode.
        #[arg(long, default_value_t = false)]
        no_pdf_worker: bool,
        /// Minimum pixel size on the longer side for EPUB figures before requesting PDF extraction.
        #[arg(long, default_value_t = DEFAULT_MIN_FIGURE_PX)]
        min_figure_px: u32,
        /// Maximum characters of chapter plain text sent in a single prompt.
        #[arg(long, default_value_t = DEFAULT_MAX_CHAPTER_CHARS)]
        max_chapter_chars: usize,
        /// Seconds between waiting heartbeat lines while a model request is in flight.
        #[arg(long, default_value_t = DEFAULT_HEARTBEAT_SECS)]
        heartbeat_secs: u64,
        /// Minimum data rows required to promote a structured table into data/reference.db.
        #[arg(long, default_value_t = DEFAULT_REFERENCE_TABLE_MIN_ROWS)]
        reference_table_min_rows: usize,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Commands::Inspect { path, tps } => match inspect_path(&path, tps) {
            Ok(inspections) => {
                print!("{}", format_inspection_report(&inspections));
                ExitCode::SUCCESS
            }
            Err(diag) => {
                eprintln!("{}", diag);
                ExitCode::from(1)
            }
        },
        Commands::Build {
            epub,
            routes,
            topic,
            output_dir,
            max_retries,
            bus_url,
            no_bus,
            max_chapter_chars,
            heartbeat_secs,
            reference_table_min_rows,
            pdf,
            python,
            no_pdf_worker,
            min_figure_px,
            stop_after_chapters,
        } => {
            let options = BuildOptions {
                epub_path: epub,
                routes_path: routes,
                topic,
                state_db_path: cli.state_db,
                output_dir,
                max_retries,
                bus_url,
                no_bus,
                max_chapter_chars,
                heartbeat_secs,
                reference_table_min_rows,
                pdf_path: pdf,
                python_path: python,
                no_pdf_worker,
                min_figure_px,
                stop_after_chapters,
            };
            match run_build(&options) {
                Ok(summary) => {
                    if summary.failed_chapters.is_empty()
                        && summary.failed_evals.is_empty()
                        && summary.audit_issues.is_empty()
                    {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(diag) => {
                    eprintln!("{}", diag);
                    ExitCode::from(1)
                }
            }
        }
        Commands::Router { output_dir } => match run_router(&output_dir) {
            Ok(index) => {
                print!("{}", format_router_summary(&output_dir, &index));
                ExitCode::SUCCESS
            }
            Err(diag) => {
                eprintln!("{}", diag);
                ExitCode::from(1)
            }
        },
        Commands::Audit { target_dir } => match audit_path(&target_dir) {
            Ok(report) => {
                print!("{}", format_audit_report(&report));
                if report.is_clean() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                }
            }
            Err(diag) => {
                eprintln!("{}", diag);
                ExitCode::from(1)
            }
        },
        Commands::Batch {
            input_dir,
            scratch_dir,
            output_dir,
            routes,
            topic,
            max_retries,
            bus_url,
            no_bus,
            python,
            no_pdf_worker,
            min_figure_px,
            max_chapter_chars,
            heartbeat_secs,
            reference_table_min_rows,
        } => {
            let options = BatchOptions {
                input_dir,
                scratch_dir,
                output_dir,
                state_db_path: cli.state_db,
                routes_path: routes,
                topic,
                max_retries,
                bus_url,
                no_bus,
                max_chapter_chars,
                heartbeat_secs,
                reference_table_min_rows,
                python_path: python,
                no_pdf_worker,
                min_figure_px,
            };
            match run_batch(&options) {
                Ok(summary) => {
                    if summary.failed_books.is_empty() {
                        ExitCode::SUCCESS
                    } else {
                        ExitCode::from(1)
                    }
                }
                Err(diag) => {
                    eprintln!("{}", diag);
                    ExitCode::from(1)
                }
            }
        }
    }
}

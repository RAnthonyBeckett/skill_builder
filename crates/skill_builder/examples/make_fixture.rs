//! Build `tests/fixtures/sample.epub` from `tests/fixtures/sample_epub_src/`.
//!
//! Run from the repository root:
//! `cargo run -p skill_builder --example make_fixture`

use std::process::ExitCode;

use skill_builder::fixture::{build_epub_from_dir, locate_sample_epub_src};

fn main() -> ExitCode {
    let src_dir = match locate_sample_epub_src() {
        Ok(dir) => dir,
        Err(diag) => {
            eprintln!("{}", diag);
            return ExitCode::from(1);
        }
    };

    let output_epub = src_dir
        .parent()
        .map(|parent| parent.join("sample.epub"))
        .unwrap_or_else(|| src_dir.with_file_name("sample.epub"));

    match build_epub_from_dir(&src_dir, &output_epub) {
        Ok(()) => {
            println!(
                "Built synthetic EPUB fixture at {} from {}.",
                output_epub.display(),
                src_dir.display()
            );
            ExitCode::SUCCESS
        }
        Err(diag) => {
            eprintln!("{}", diag);
            ExitCode::from(1)
        }
    }
}

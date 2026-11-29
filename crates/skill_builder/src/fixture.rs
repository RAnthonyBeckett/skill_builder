//! Synthetic EPUB fixture builder shared by tests and `examples/make_fixture.rs`.
//!
//! Builds a valid EPUB archive from a source directory (`mimetype` first and Stored,
//! remaining files Deflated) and injects a valid generated 8x8 PNG image at the
//! archive path referenced by the sample chapter.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use zip::write::FileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::diagnostics::{Diagnostic, Result};

/// Archive path inside the sample EPUB where the generated PNG is stored.
pub const SAMPLE_PNG_ARCHIVE_PATH: &str = "OEBPS/images/pipeline_diagram.png";

/// Locate `tests/fixtures/sample_epub_src` relative to the current working directory.
///
/// Works from both the workspace root (`cargo run --example make_fixture`) and
/// the crate directory (`cargo test -p skill_builder`).
pub fn locate_sample_epub_src() -> Result<PathBuf> {
    let candidates = [
        PathBuf::from("tests/fixtures/sample_epub_src"),
        PathBuf::from("../../tests/fixtures/sample_epub_src"),
    ];

    for candidate in &candidates {
        if fs::symlink_metadata(candidate)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            return Ok(candidate.clone());
        }
    }

    Err(Diagnostic::invalid_input(
        "Could not find tests/fixtures/sample_epub_src relative to the current folder.",
        "The synthetic EPUB builder needs the sample_epub_src source tree to assemble sample.epub.",
        "Run this command from the repository root (or crates/skill_builder) where tests/fixtures/sample_epub_src exists.",
    ))
}

/// Build an EPUB archive at `output_epub` from the source files in `src_dir`.
///
/// Writes `mimetype` first with `Stored` compression (uncompressed per the EPUB spec),
/// then writes all remaining files with `Deflated` compression, and embeds a generated
/// valid 8x8 PNG at `OEBPS/images/pipeline_diagram.png` if not already present in `src_dir`.
pub fn build_epub_from_dir(src_dir: &Path, output_epub: &Path) -> Result<()> {
    let mimetype_path = src_dir.join("mimetype");
    let raw_mimetype = fs::read_to_string(&mimetype_path).map_err(|err| {
        Diagnostic::io("read fixture mimetype file", Some(&mimetype_path), &err)
    })?;
    let mimetype_bytes = raw_mimetype.trim().as_bytes();

    if let Some(parent) = output_epub.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|err| Diagnostic::io("create fixture output folder", Some(parent), &err))?;
        }
    }

    let out_file = File::create(output_epub)
        .map_err(|err| Diagnostic::io("create output EPUB file", Some(output_epub), &err))?;
    let mut zip = ZipWriter::new(out_file);

    let stored = FileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = FileOptions::default().compression_method(CompressionMethod::Deflated);

    // 1. EPUB spec requires `mimetype` first and uncompressed (Stored).
    zip.start_file("mimetype", stored)
        .map_err(|err| Diagnostic::zip(output_epub, &err))?;
    zip.write_all(mimetype_bytes)
        .map_err(|err| Diagnostic::io("write mimetype entry", Some(output_epub), &err))?;

    // 2. Collect all remaining regular files deterministically (zero symlinks).
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    collect_files_recursive(src_dir, src_dir, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut wrote_sample_png = false;
    for (zip_path, disk_path) in entries {
        if zip_path == "mimetype" {
            continue;
        }
        if zip_path == SAMPLE_PNG_ARCHIVE_PATH {
            wrote_sample_png = true;
        }
        let bytes = fs::read(&disk_path)
            .map_err(|err| Diagnostic::io("read fixture source file", Some(&disk_path), &err))?;
        zip.start_file(zip_path.as_str(), deflated)
            .map_err(|err| Diagnostic::zip(output_epub, &err))?;
        zip.write_all(&bytes)
            .map_err(|err| Diagnostic::io("write EPUB entry", Some(output_epub), &err))?;
    }

    // 3. Inject generated 8x8 PNG at the path referenced by chapter 1.
    if !wrote_sample_png {
        let png_bytes = generate_sample_png_bytes();
        zip.start_file(SAMPLE_PNG_ARCHIVE_PATH, deflated)
            .map_err(|err| Diagnostic::zip(output_epub, &err))?;
        zip.write_all(&png_bytes)
            .map_err(|err| Diagnostic::io("write embedded PNG entry", Some(output_epub), &err))?;
    }

    zip.finish()
        .map_err(|err| Diagnostic::zip(output_epub, &err))?;
    Ok(())
}

/// Build a valid synthetic EPUB archive directly from in-memory `(archive_path, bytes)` entries.
///
/// Writes `mimetype` first with `Stored` compression (uncompressed per the EPUB spec),
/// then writes all remaining entries with `Deflated` compression.
pub fn build_epub_from_entries(output_epub: &Path, entries: &[(&str, &[u8])]) -> Result<()> {
    if let Some(parent) = output_epub.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|err| Diagnostic::io("create fixture output folder", Some(parent), &err))?;
        }
    }

    let out_file = File::create(output_epub)
        .map_err(|err| Diagnostic::io("create output EPUB file", Some(output_epub), &err))?;
    let mut zip = ZipWriter::new(out_file);

    let stored = FileOptions::default().compression_method(CompressionMethod::Stored);
    let deflated = FileOptions::default().compression_method(CompressionMethod::Deflated);

    // 1. EPUB spec requires `mimetype` first and uncompressed (Stored).
    zip.start_file("mimetype", stored)
        .map_err(|err| Diagnostic::zip(output_epub, &err))?;
    zip.write_all(b"application/epub+zip")
        .map_err(|err| Diagnostic::io("write mimetype entry", Some(output_epub), &err))?;

    // 2. Write remaining archive entries with Deflated compression.
    for (zip_path, bytes) in entries {
        if *zip_path == "mimetype" {
            continue;
        }
        zip.start_file(*zip_path, deflated)
            .map_err(|err| Diagnostic::zip(output_epub, &err))?;
        zip.write_all(bytes)
            .map_err(|err| Diagnostic::io("write EPUB entry", Some(output_epub), &err))?;
    }

    zip.finish()
        .map_err(|err| Diagnostic::zip(output_epub, &err))?;
    Ok(())
}

fn collect_files_recursive(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let read_dir = fs::read_dir(dir)
        .map_err(|err| Diagnostic::io("read fixture directory", Some(dir), &err))?;

    for entry_res in read_dir {
        let entry = entry_res
            .map_err(|err| Diagnostic::io("list fixture directory entry", Some(dir), &err))?;
        let ft = entry
            .file_type()
            .map_err(|err| Diagnostic::io("inspect fixture entry type", Some(&entry.path()), &err))?;
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_files_recursive(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path.strip_prefix(root).map_err(|_| {
                Diagnostic::invalid_input(
                    format!("Failed to compute relative path for '{}'.", path.display()),
                    "ZIP archive entries must use relative paths.",
                    "Ensure all fixture files live inside the sample_epub_src folder.",
                )
            })?;
            let zip_path = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<String>>()
                .join("/");
            out.push((zip_path, path));
        }
    }
    Ok(())
}

/// Generate a valid 8x8 RGB PNG image in memory (no binary file needed in source control).
pub fn generate_sample_png_bytes() -> Vec<u8> {
    const WIDTH: u32 = 8;
    const HEIGHT: u32 = 8;

    let mut png = Vec::new();
    // Standard 8-byte PNG signature
    png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);

    // IHDR chunk: 8x8, 8-bit Truecolor RGB (color type 2)
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&WIDTH.to_be_bytes());
    ihdr.extend_from_slice(&HEIGHT.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(2); // color type: RGB
    ihdr.push(0); // compression method: deflate
    ihdr.push(0); // filter method: adaptive
    ihdr.push(0); // interlace method: none
    write_png_chunk(&mut png, b"IHDR", &ihdr);

    // Raw scanlines: 8 rows, each prefixed with filter byte 0 (None) + 8 RGB pixels
    let mut scanlines = Vec::with_capacity((HEIGHT as usize) * (1 + (WIDTH as usize) * 3));
    for y in 0..HEIGHT {
        scanlines.push(0u8); // filter = None
        for x in 0..WIDTH {
            let checker = ((x + y) % 2) == 0;
            if checker {
                scanlines.extend_from_slice(&[36, 99, 235]); // blue pixel
            } else {
                scanlines.extend_from_slice(&[226, 232, 240]); // light gray pixel
            }
        }
    }

    // Wrap raw scanlines in a valid zlib stream with a single stored (uncompressed) DEFLATE block
    let raw_len = scanlines.len() as u16;
    let mut zlib_stream = Vec::with_capacity(2 + 5 + scanlines.len() + 4);
    zlib_stream.extend_from_slice(&[0x78, 0x01]); // valid zlib header (30721 % 31 == 0)
    zlib_stream.push(0x01); // BFINAL=1, BTYPE=00 (stored)
    zlib_stream.extend_from_slice(&raw_len.to_le_bytes());
    zlib_stream.extend_from_slice(&(!raw_len).to_le_bytes());
    zlib_stream.extend_from_slice(&scanlines);
    zlib_stream.extend_from_slice(&adler32(&scanlines).to_be_bytes());

    write_png_chunk(&mut png, b"IDAT", &zlib_stream);
    write_png_chunk(&mut png, b"IEND", &[]);
    png
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(data);
    let crc = crc32_png(chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_png(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65_521;
    let mut s1: u32 = 1;
    let mut s2: u32 = 0;
    for &byte in data {
        s1 = (s1 + u32::from(byte)) % MOD_ADLER;
        s2 = (s2 + s1) % MOD_ADLER;
    }
    (s2 << 16) | s1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_png_has_valid_signature_and_iend_crc() {
        let bytes = generate_sample_png_bytes();
        assert_eq!(&bytes[..8], &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        // Standard IEND chunk with verified IEEE CRC-32 (0xAE426082)
        let expected_iend = [
            0x00, 0x00, 0x00, 0x00, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82,
        ];
        assert!(bytes.ends_with(&expected_iend));
    }
}

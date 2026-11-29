# pdf_visuals (Optional Companion PDF Worker)

`pdf_visuals` is an optional local HTTP worker used by `skill_builder build` to extract higher-resolution figures and diagrams from a companion PDF when an EPUB figure image is missing or smaller than `--min-figure-px` (default `400` pixels on the longer side).

## Completely Optional

You do **not** need Python or this package to compile, test, or run `skill_builder`. When no companion PDF is present, no local virtual environment is found, or `--no-pdf-worker` is passed, `skill_builder` prints one `[INFO]` line and runs cleanly in EPUB-only mode.

## What It Does

- Binds strictly to `127.0.0.1` on an ephemeral port chosen by `skill_builder` (no external network access).
- Exposes `GET /health` reporting `{"status": "ok", "vector": true|false}`.
- Exposes `POST /extract-figure` which:
  1. Locates the PDF page matching a figure label or caption (normalizing whitespace and `Fig.`/`Figure`).
  2. Extracts the largest embedded raster image on that page via `pypdf` and writes it as a PNG inside `output_dir`.
  3. If no embedded raster image is found on that page and `pymupdf` is installed via the `[vector]` extra, renders a crop around the figure caption (or the full page if the caption box cannot be located) to PNG inside `output_dir`.

## Installation (Inside a Virtual Environment)

From this directory (`workers/pdf_visuals/`):

```bash
python -m venv .venv
```

Activate the virtual environment:

- Windows (PowerShell): `.venv\Scripts\Activate.ps1`
- macOS / Linux: `source .venv/bin/activate`

Install the base worker (`fastapi`, `uvicorn`, `pypdf`):

```bash
pip install -e .
```

Or install with optional PyMuPDF vector-diagram cropping support:

```bash
pip install -e ".[vector]"
```

`skill_builder` automatically detects a virtual environment at `./.venv` or `workers/pdf_visuals/.venv`, or you can point directly to any interpreter with `--python <path>`.

## Running Manually or Testing

Start the worker directly on a local port:

```bash
python -m pdf_visuals --port 8765
```

Run the worker unit tests from the repository root (after generating `tests/fixtures/sample.pdf`):

```bash
python -m unittest discover -s workers/pdf_visuals/tests -v
```

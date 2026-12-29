# skill_builder

`skill_builder` turns any technical book (EPUB, with an optional companion PDF) into small, focused, AlterLab-style agent skills. Each book becomes several domain-scoped skill folders, never one giant dump. Each folder holds a `SKILL.md` under 500 lines with `## Use When` and `## NOT For` routing sections, the book's code extracted into `scripts/` and `templates/`, figures in `assets/`, a `manifest.json`, an optional queryable `data/reference.db`, and day-one trigger evals. A router indexes every skill across every book, and a built-in auditor checks the result.

## Design principles

- **Subject-agnostic.** It works on any technical manual, reference book or textbook. Nothing in the code, defaults or output is tied to one subject, engine or publisher.
- **Local-first.** It talks to a local OpenAI-compatible model endpoint (for example `llama-server`), with a 600-second default timeout and no cloud fallback.
- **Resumable.** Every finished chapter, eval and book is checkpointed in SQLite, so a crash or a disconnect never loses completed work. Re-run the same command to carry on.
- **Explains itself.** `inspect` previews the work and gives a runtime estimate before any model is called. Long runs print plain-English `[HEARTBEAT]` lines. Every error says what broke, why it matters and what to do next.
- **Cross-platform.** It behaves the same on Windows, macOS and Linux. Paths are relative or come from flags, and there are no symlinks.
- **Python is optional.** It is only needed for the PDF figure helper. Everything else is a single Rust binary.

## What you need

- Rust, installed with [rustup](https://rustup.rs).
- A local OpenAI-compatible chat endpoint, such as [llama.cpp](https://github.com/ggml-org/llama.cpp)'s `llama-server`, serving a model.
- Optional: Python 3.10 or newer, for sharper figures from a companion PDF.
- DRM-free EPUB files that you have the right to process.

## Quick start: Windows (PowerShell)

```powershell
git clone https://github.com/RAnthonyBeckett/skill_builder.git skill_builder
cd skill_builder
cargo build --release
Copy-Item routes.example.json routes.json      # then edit the url to point at your local model
.\target\release\skill_builder.exe inspect C:\path\to\book.epub
.\target\release\skill_builder.exe build C:\path\to\book.epub --routes routes.json --output-dir output
.\target\release\skill_builder.exe audit output
.\target\release\skill_builder.exe router output
```

Optional PDF figure helper:

```powershell
py -m venv .venv
.\.venv\Scripts\python.exe -m pip install -e "workers/pdf_visuals[vector]"
.\target\release\skill_builder.exe build C:\path\to\book.epub --pdf C:\path\to\book.pdf
```

## Quick start: macOS and Linux

```bash
git clone https://github.com/RAnthonyBeckett/skill_builder.git skill_builder
cd skill_builder
cargo build --release
cp routes.example.json routes.json             # then edit the url to point at your local model
./target/release/skill_builder inspect ~/books/book.epub
./target/release/skill_builder build ~/books/book.epub --routes routes.json --output-dir output
./target/release/skill_builder audit output
./target/release/skill_builder router output
```

Optional PDF figure helper:

```bash
python3 -m venv .venv
./.venv/bin/python -m pip install -e "workers/pdf_visuals[vector]"
./target/release/skill_builder build ~/books/book.epub --pdf ~/books/book.pdf
```

The PDF helper starts only when a companion PDF is given, or when one with the same name sits beside the EPUB, and a Python environment is found (`--python <path>`, `./.venv` or `workers/pdf_visuals/.venv`). Without them the tool prints one `[INFO]` line and carries on using only the EPUB. Use `--no-pdf-worker` to turn the helper off.

## Quick start: Google Colab (overnight batches)

Open `colab/batch_runner.ipynb` in Colab, choose a GPU runtime, and fill in the config cell: your Drive input folder of EPUBs, your Drive output folder, and the GGUF model. Then use Run all. The notebook compiles `skill_builder` from source and starts `llama-server` on the Colab GPU. It then runs `skill_builder batch` one book at a time on local scratch storage. Each finished book is zipped to Drive and the progress database is copied back after every book. The last cell calls `runtime.unassign()`, so compute stops as soon as the batch ends. If Colab disconnects, run it again: finished books are skipped. See `colab/README.md`.

To run the same batch from a terminal with the Google Colab CLI instead, using local folders rather than Drive, use `colab/cli/run_batch.sh`; `colab/README.md` covers it.

The same batch mode works on any machine:

```bash
./target/release/skill_builder batch --input-dir books --scratch-dir scratch --output-dir skills_out --state-db scratch/state.db --routes routes.json
```

## Commands

- `inspect <epub-or-folder> [--tps 22]` is a dry run. It reports chapters, skipped front and back matter, images, figure references, code by language, tables, estimated model calls and a rough runtime. It never calls a model.
- `build <epub>` runs per-chapter synthesis, then skill assembly, then evals, then an automatic audit. Common flags: `--routes`, `--output-dir`, `--state-db`, `--max-retries`, `--max-chapter-chars`, `--heartbeat-secs`, `--pdf`, `--python`, `--no-pdf-worker`, `--no-bus`.
- `router <output-dir>` writes `SKILL_ROUTER.md` and `router.json` from skill folders and `.zip` archives. It is fast and CPU-only.
- `audit <dir>` is a deterministic structural check: line limits, required sections, reference depth, links, evals, and leaked secrets or machine paths. It exits with a non-zero code when it finds problems.
- `batch` processes a folder of books one at a time, as described above.

Run any command with `--help` for every option.

## Configuration

`routes.example.json` shows the schema. `timeout_ms` is in milliseconds, so `600000` means 600 seconds. `model`, `max_tokens`, `temperature` and `response_format` are optional. `routes.json` is git-ignored, so your local settings stay private.

## Workspace layout

- `crates/skill_builder` is the CLI: the EPUB parser, the SQLite state, synthesis, the assembler, the router, the auditor and batch.
- `crates/agent_message_bus` is an optional local message bus that `build` registers with, best-effort.
- `crates/task_sharing` is a WebSocket worker and sender client for the bus.
- `workers/pdf_visuals` is the optional Python PDF figure helper.
- `colab/` holds the Colab batch notebook and its guide.

## Credits

This project builds on ideas and skill-authoring patterns from:

- [virgiliojr94/book-to-skill](https://github.com/virgiliojr94/book-to-skill)
- [AlterLab-IEU/AlterLab-Academic-Skills](https://github.com/AlterLab-IEU/AlterLab-Academic-Skills)

## Why this is free

I build software with AI. Those AI models learned from a huge amount of other people's work, and there's a real argument going on about that. So the software I make this way is free to use, change and build on, under the Apache 2.0 license. All I ask is credit.

I do this to get ideas out of my head and into something that works. AI helps me with the research and the code. The stories and the academic writing are mine to do.

The credit to keep is in [NOTICE](NOTICE).

## License

Apache License 2.0. See `LICENSE`.

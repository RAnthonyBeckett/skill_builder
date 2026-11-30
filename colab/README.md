# Google Colab Batch Runner

`colab/batch_runner.ipynb` runs `skill_builder batch` overnight on a Google Colab GPU runtime with zero tunneling and zero cloud model fallbacks.

## What the notebook does

1. **Mount Google Drive and configure paths (Cell 1):** Mounts Google Drive and sets placeholder folder paths (`DRIVE_INPUT_DIR`, `DRIVE_OUTPUT_DIR`), local SSD scratch paths (`/content/scratch`, `/content/scratch/state.db`), and your local GGUF model settings (`MODEL_PATH` or `MODEL_URL`, context size, GPU layers).
2. **Install Rust and compile from source (Cell 2):** Installs `rustup` non-interactively, fetches `skill_builder` from your `REPO_URL` or a Google Drive copy (`DRIVE_SOURCE_DIR`), and compiles the release binary with `cargo build --release`.
3. **Run local `llama-server` on the Colab GPU (Cell 3):** Copies or downloads your GGUF model to local SSD, builds `llama-server` (`llama.cpp`) with CUDA support, binds it strictly to `127.0.0.1:8080`, waits for `/health`, and writes a local `routes.json` matching `routes.example.json` (`timeout_ms` 600000, `fallback: false`).
4. **Process books one at a time on local scratch (Cell 4):** Runs `skill_builder batch` with `--no-bus` and streams `[HEARTBEAT]` progress live. For each `.epub` (and optional matching-stem `.pdf`), it copies the book to `/content/scratch`, builds and audits strictly on local SSD, writes `--output-dir/<book-slug>.zip` atomically (temp file + rename), copies the updated SQLite checkpoint database back to `DRIVE_OUTPUT_DIR` atomically, wipes the book from `/content/scratch`, and finally writes the unified `SKILL_ROUTER.md` and `router.json` in `DRIVE_OUTPUT_DIR`.
5. **Stop compute automatically (Cell 5):** Calls `runtime.unassign()` as soon as the batch finishes.

## Cost note (`runtime.unassign()`)

Colab GPU runtimes keep consuming compute units while idle after a job ends. Cell 5 calls `from google.colab import runtime; runtime.unassign()` so the GPU session is released immediately when Cell 4 finishes. Cell 4 intentionally does not raise an exception if a single book fails, ensuring Cell 5 still runs when you use **Run all** overnight.

## How resume works after a disconnect

When a Colab runtime disconnects or resets, `/content/scratch` is wiped, but everything already written to `DRIVE_OUTPUT_DIR` on Google Drive persists:

- Every completed book is saved as `<book-slug>.zip` (never half-written, because each archive is written to a temporary filename and renamed only after completion).
- After every book (completed or failed), `skill_builder batch` flushes SQLite WAL changes and atomically copies `state.db` back to `<DRIVE_OUTPUT_DIR>/state.db`.
- When you reconnect and run the notebook again with `--state-db /content/scratch/state.db`, `skill_builder batch` detects that `/content/scratch/state.db` is missing, copies `<DRIVE_OUTPUT_DIR>/state.db` back to `/content/scratch/state.db`, skips every book already marked `completed`, and resumes from the next unfinished or failed book (preserving any already-completed chapters inside SQLite).

## Run from your terminal with the Colab CLI (no notebook, no Drive)

The `colab/cli/` scripts do the same job from a local terminal using the [Google Colab CLI](https://github.com/googlecolab/google-colab-cli) (Linux and macOS; on Windows use WSL). Books are read from a local folder and finished skills are written to a local folder, so Google Drive is not involved.

1. Install and sign in once:

   ```bash
   uv tool install google-colab-cli
   colab usage
   ```

   The first `colab usage` prints a Google sign-in link; open it, approve, and paste the code back. It then shows your compute-unit balance.

2. Run a batch:

   ```bash
   bash colab/cli/run_batch.sh --input-dir books --output-dir skills_out --model-url <direct .gguf URL> --model-sha256 <sha256> --gpu L4
   ```

   The runner creates a Colab VM, uploads a source snapshot of this repo (`git archive HEAD`, so commit first), builds `skill_builder` and a CUDA `llama-server` there, downloads the model on the VM, then sends one book at a time. After each book it downloads `<book-slug>.zip` and `state.db` into `--output-dir`. It always stops the VM when it exits, including after an error or Ctrl-C. Every step is logged as one JSON line to `--output-dir/run_log.jsonl` (`--log` to change), with timings, bytes moved and the compute-unit balance before and after.

Keep the terminal open until it finishes: without background execution, the job runs only while this connection is alive, and Colab caps a VM at about 12 hours. If the connection drops, run the same command again: books already listed in `--output-dir/books_done.tsv` with their zip present are skipped (zips are named after each book's title, so that file records which zip came from which EPUB), and the uploaded `state.db` lets `skill_builder batch` resume inside an unfinished book.

Pick a GPU whose memory holds the whole model plus its context (for example a 24 GB L4 for a model file under about 20 GB). `bash colab/cli/run_batch.sh --help` lists every option.

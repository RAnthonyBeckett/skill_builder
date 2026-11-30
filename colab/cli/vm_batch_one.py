#!/usr/bin/env python3
"""Run skill_builder batch for a single uploaded book folder on a Colab VM.

This script runs inside the Colab VM kernel via `colab exec -f` and reads its
configuration from environment variables passed with `--env`:
  - SB_BOOK_DIR: directory containing one book's EPUB (and optional PDF), required
  - SB_OUT_DIR: durable VM output folder (default /content/out)
  - SB_SCRATCH: fast local scratch folder (default /content/scratch)
  - SB_STATE_DB: working SQLite checkpoint database (default /content/scratch/state.db)

It ensures llama-server is healthy (restarting it detached from
/content/llama_server.cmd.json if needed), streams `skill_builder batch`
output line by line, prints `[RESULT] <exit code>` as the final line, and
always exits 0 without raising so the local runner can parse `[RESULT]`.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shlex
import subprocess
import sys
import time
import urllib.request

DEFAULT_OUT_DIR = "/content/out"
DEFAULT_SCRATCH = "/content/scratch"
DEFAULT_STATE_DB = "/content/scratch/state.db"

SRC_DIR = Path("/content/skill_builder")
SKILL_BUILDER_BIN = SRC_DIR / "target" / "release" / "skill_builder"
ROUTES_PATH = Path("/content/routes.colab.json")
LLAMA_CMD_JSON = Path("/content/llama_server.cmd.json")
LLAMA_LOG_PATH = Path("/content/llama_server.log")
HEALTH_URL = "http://127.0.0.1:18181/health"

HEARTBEAT_INTERVAL_SECS = 15.0
SERVER_HEALTH_DEADLINE_SECS = 600.0
LOG_TAIL_CHARS = 2000


def to_ascii(text: str) -> str:
    """Convert any text into printable 7-bit ASCII (preserving newlines and tabs)."""
    cleaned: list[str] = []
    for ch in text:
        code = ord(ch)
        if ch in ("\n", "\t") or (32 <= code <= 126):
            cleaned.append(ch)
        elif ch == "\r":
            continue
        else:
            cleaned.append("?")
    return "".join(cleaned)


def emit(message: str) -> None:
    """Print an ASCII-only line and flush immediately."""
    print(to_ascii(message), flush=True)


def load_settings() -> dict[str, str]:
    """Read configuration from environment variables with documented defaults."""
    book_dir = os.environ.get("SB_BOOK_DIR", "").strip()
    out_dir = os.environ.get("SB_OUT_DIR", DEFAULT_OUT_DIR).strip() or DEFAULT_OUT_DIR
    scratch_dir = os.environ.get("SB_SCRATCH", DEFAULT_SCRATCH).strip() or DEFAULT_SCRATCH
    state_db = os.environ.get("SB_STATE_DB", DEFAULT_STATE_DB).strip() or DEFAULT_STATE_DB
    return {
        "SB_BOOK_DIR": book_dir,
        "SB_OUT_DIR": out_dir,
        "SB_SCRATCH": scratch_dir,
        "SB_STATE_DB": state_db,
    }


def build_batch_cmd(settings: dict[str, str], book_dir_override: str | None = None) -> list[str]:
    """Build the exact skill_builder batch command line."""
    book_dir = book_dir_override if book_dir_override is not None else settings["SB_BOOK_DIR"]
    return [
        str(SKILL_BUILDER_BIN),
        "batch",
        "--input-dir",
        book_dir,
        "--scratch-dir",
        settings["SB_SCRATCH"],
        "--output-dir",
        settings["SB_OUT_DIR"],
        "--state-db",
        settings["SB_STATE_DB"],
        "--routes",
        str(ROUTES_PATH),
        "--no-bus",
    ]


def read_log_tail(path: Path, max_chars: int = LOG_TAIL_CHARS) -> str:
    """Return the last max_chars characters of a log file as ASCII text."""
    try:
        raw = path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return f"(unable to read log {path}: {exc})"
    return to_ascii(raw[-max_chars:])


def is_server_healthy(url: str = HEALTH_URL) -> bool:
    """Return True if GET /health responds with HTTP 200."""
    try:
        with urllib.request.urlopen(url, timeout=2) as resp:
            return resp.status == 200
    except Exception:
        return False


def load_saved_llama_cmd() -> list[str]:
    """Load the saved llama-server command line from /content/llama_server.cmd.json."""
    if not LLAMA_CMD_JSON.is_file():
        raise RuntimeError(f"Saved server command file not found: {LLAMA_CMD_JSON}")
    raw_text = LLAMA_CMD_JSON.read_text(encoding="utf-8")
    parsed = json.loads(raw_text)
    if isinstance(parsed, dict) and isinstance(parsed.get("cmd"), list):
        cmd_items = parsed["cmd"]
    elif isinstance(parsed, list):
        cmd_items = parsed
    else:
        raise RuntimeError(f"Unexpected JSON structure in {LLAMA_CMD_JSON}")
    if not cmd_items or not all(isinstance(item, str) for item in cmd_items):
        raise RuntimeError(f"Saved server command list in {LLAMA_CMD_JSON} is empty or invalid.")
    return cmd_items


def ensure_server_healthy() -> None:
    """Ensure llama-server answers HTTP 200 on /health, restarting it detached if needed."""
    if is_server_healthy(HEALTH_URL):
        return

    emit("[INFO] llama-server is not responding on 127.0.0.1:18181/health; restarting detached.")
    cmd = load_saved_llama_cmd()
    with open(LLAMA_LOG_PATH, "ab") as log_file:
        proc = subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=log_file,
            stderr=subprocess.STDOUT,
            start_new_session=True,
            close_fds=True,
        )

    start_time = time.monotonic()
    deadline = start_time + SERVER_HEALTH_DEADLINE_SECS
    last_hb = start_time

    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            tail = read_log_tail(LLAMA_LOG_PATH)
            raise RuntimeError(
                f"restarted llama-server exited early with code {rc}.\nLog tail:\n{tail}"
            )
        if is_server_healthy(HEALTH_URL):
            emit(f"[INFO] llama-server is healthy after {int(time.monotonic() - start_time)}s.")
            return
        now = time.monotonic()
        if now - last_hb >= HEARTBEAT_INTERVAL_SECS:
            emit(f"[HEARTBEAT] server still running, {int(now - start_time)}s")
            last_hb = now
        time.sleep(2.0)

    try:
        proc.terminate()
    except OSError:
        pass
    tail = read_log_tail(LLAMA_LOG_PATH)
    raise RuntimeError(
        f"restarted llama-server did not become healthy within "
        f"{int(SERVER_HEALTH_DEADLINE_SECS)}s.\nLog tail:\n{tail}"
    )


def run_batch_streaming(cmd: list[str]) -> int:
    """Execute skill_builder batch and stream every output line with flush."""
    cwd = str(SRC_DIR) if SRC_DIR.is_dir() else None
    proc = subprocess.Popen(
        cmd,
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    ended_with_newline = True
    if proc.stdout is not None:
        try:
            for raw_line in proc.stdout:
                line = to_ascii(raw_line.decode("utf-8", errors="replace"))
                print(line, end="", flush=True)
                ended_with_newline = line.endswith("\n")
        finally:
            try:
                proc.stdout.close()
            except OSError:
                pass
    if not ended_with_newline:
        print("", flush=True)
    return int(proc.wait())


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parse known CLI flags safely (tolerates Jupyter kernel flags when run via colab exec)."""
    parser = argparse.ArgumentParser(
        description="Run skill_builder batch for one book on a Colab VM.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the exact skill_builder batch command and exit 0.",
    )
    args, _unknown = parser.parse_known_args(argv)
    return args


def main(argv: list[str] | None = None) -> int:
    """Run one book batch job, always emit [RESULT] <code> last, and exit 0."""
    try:
        args = parse_args(argv)
        settings = load_settings()

        if args.dry_run:
            display_book_dir = settings["SB_BOOK_DIR"] or "/content/in/<slug>"
            cmd = build_batch_cmd(settings, book_dir_override=display_book_dir)
            emit(shlex.join(cmd))
            return 0

        if not settings["SB_BOOK_DIR"]:
            emit("[FAILED] batch_one: SB_BOOK_DIR environment variable is required.")
            emit("[RESULT] 1")
            return 0

        book_path = Path(settings["SB_BOOK_DIR"])
        if not book_path.is_dir() or book_path.is_symlink():
            emit(f"[FAILED] batch_one: SB_BOOK_DIR does not exist or is not a directory: {book_path}")
            emit("[RESULT] 1")
            return 0

        if not SKILL_BUILDER_BIN.is_file():
            emit(f"[FAILED] batch_one: skill_builder binary not found at {SKILL_BUILDER_BIN}")
            emit("[RESULT] 1")
            return 0

        Path(settings["SB_OUT_DIR"]).mkdir(parents=True, exist_ok=True)
        Path(settings["SB_SCRATCH"]).mkdir(parents=True, exist_ok=True)

        ensure_server_healthy()

        cmd = build_batch_cmd(settings)
        emit(f"[INFO] Running: {shlex.join(cmd)}")
        rc = run_batch_streaming(cmd)
        emit(f"[RESULT] {rc}")
        return 0
    except Exception as exc:
        emit(f"[FAILED] batch_one: {exc}")
        emit("[RESULT] 1")
        return 0


if __name__ == "__main__":
    main(sys.argv[1:])

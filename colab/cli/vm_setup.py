#!/usr/bin/env python3
"""Prepare a Google Colab GPU VM to run skill_builder batch via the Colab CLI.

This script runs inside the Colab VM kernel via `colab exec -f` and reads its
configuration from environment variables passed with `--env`:
  - SB_SRC_TAR: path to uploaded source tarball (default /content/skill_builder_src.tar.gz)
  - MODEL_URL: direct download URL to a GGUF model file (required for real runs)
  - MODEL_SHA256: optional expected hex SHA-256 digest for the GGUF model
  - MODEL_CTX_SIZE: context window size for llama-server (default 32768; long technical
    chapters reach ~21k prompt tokens plus the 8192-token reply)
  - MODEL_GPU_LAYERS: GPU layer offload count for llama-server (default 99)

All eight stages are idempotent on re-run and emit ASCII-only status lines.
"""

from __future__ import annotations

import argparse
from collections import deque
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import threading
import time
from typing import Callable
import urllib.request

STAGE_NAMES: tuple[str, ...] = (
    "gpu",
    "source",
    "rust",
    "pdf_worker",
    "model",
    "llama",
    "server",
    "routes",
)

DEFAULT_SRC_TAR = "/content/skill_builder_src.tar.gz"
DEFAULT_CTX_SIZE = "32768"
DEFAULT_GPU_LAYERS = "99"

SRC_DIR = Path("/content/skill_builder")
SKILL_BUILDER_BIN = SRC_DIR / "target" / "release" / "skill_builder"
PDF_WORKER_VENV = SRC_DIR / "workers" / "pdf_visuals" / ".venv"
PDF_WORKER_PYTHON = PDF_WORKER_VENV / "bin" / "python"
PDF_WORKER_PIP = PDF_WORKER_VENV / "bin" / "pip"
PDF_WORKER_MARKER = PDF_WORKER_VENV / ".installed_vector"

MODEL_PATH = Path("/content/model.gguf")
MODEL_PART_PATH = Path("/content/model.gguf.part")

LLAMA_REPO_URL = "https://github.com/ggml-org/llama.cpp.git"
LLAMA_DIR = Path("/content/llama.cpp")
LLAMA_SERVER_BIN = LLAMA_DIR / "build" / "bin" / "llama-server"
LLAMA_LOG_PATH = Path("/content/llama_server.log")
LLAMA_CMD_JSON = Path("/content/llama_server.cmd.json")
HEALTH_URL = "http://127.0.0.1:18181/health"

ROUTES_PATH = Path("/content/routes.colab.json")
OUT_DIR = Path("/content/out")
SCRATCH_DIR = Path("/content/scratch")

HEARTBEAT_INTERVAL_SECS = 15.0
SERVER_HEALTH_DEADLINE_SECS = 600.0
HASH_CHUNK_BYTES = 1024 * 1024
LOG_TAIL_CHARS = 2000


class StepError(RuntimeError):
    """Raised when a setup stage fails with a plain-English reason."""

    def __init__(self, step: str, reason: str) -> None:
        super().__init__(reason)
        self.step = step
        self.reason = reason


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
    src_tar = os.environ.get("SB_SRC_TAR", DEFAULT_SRC_TAR).strip() or DEFAULT_SRC_TAR
    model_url = os.environ.get("MODEL_URL", "").strip()
    model_sha256 = os.environ.get("MODEL_SHA256", "").strip().lower()
    ctx_size = os.environ.get("MODEL_CTX_SIZE", DEFAULT_CTX_SIZE).strip() or DEFAULT_CTX_SIZE
    gpu_layers = os.environ.get("MODEL_GPU_LAYERS", DEFAULT_GPU_LAYERS).strip() or DEFAULT_GPU_LAYERS
    return {
        "SB_SRC_TAR": src_tar,
        "MODEL_URL": model_url,
        "MODEL_SHA256": model_sha256,
        "MODEL_CTX_SIZE": ctx_size,
        "MODEL_GPU_LAYERS": gpu_layers,
    }


def parse_positive_int(step: str, name: str, raw: str, allow_zero: bool = False) -> int:
    """Validate an integer environment variable."""
    try:
        value = int(raw)
    except ValueError as exc:
        raise StepError(step, f"{name} must be an integer, got '{raw}'.") from exc
    if allow_zero:
        if value < 0:
            raise StepError(step, f"{name} must be 0 or greater, got {value}.")
    else:
        if value <= 0:
            raise StepError(step, f"{name} must be greater than 0, got {value}.")
    return value


def read_log_tail(path: Path, max_chars: int = LOG_TAIL_CHARS) -> str:
    """Return the last max_chars characters of a log file as ASCII text."""
    try:
        raw = path.read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        return f"(unable to read log {path}: {exc})"
    return to_ascii(raw[-max_chars:])


def run_cmd_with_heartbeat(
    step: str,
    cmd: list[str] | str,
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    shell: bool = False,
    heartbeat_interval: float = HEARTBEAT_INTERVAL_SECS,
) -> None:
    """Run a subprocess, printing heartbeats at least every 20s until it finishes."""
    try:
        proc = subprocess.Popen(
            cmd,
            cwd=str(cwd) if cwd is not None else None,
            env=env,
            shell=shell,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
    except OSError as exc:
        raise StepError(step, f"failed to start command: {exc}") from exc

    tail_chunks: deque[str] = deque()
    tail_len = 0

    def _drain() -> None:
        nonlocal tail_len
        if proc.stdout is None:
            return
        try:
            while True:
                data = proc.stdout.read(4096)
                if not data:
                    break
                text = to_ascii(data.decode("utf-8", errors="replace"))
                tail_chunks.append(text)
                tail_len += len(text)
                while tail_len > LOG_TAIL_CHARS * 2 and len(tail_chunks) > 1:
                    removed = tail_chunks.popleft()
                    tail_len -= len(removed)
        finally:
            try:
                proc.stdout.close()
            except OSError:
                pass

    reader = threading.Thread(target=_drain, daemon=True)
    reader.start()

    start_time = time.monotonic()
    last_hb = start_time
    while True:
        try:
            rc = proc.wait(timeout=1.0)
            break
        except subprocess.TimeoutExpired:
            now = time.monotonic()
            if now - last_hb >= heartbeat_interval:
                emit(f"[HEARTBEAT] {step} still running, {int(now - start_time)}s")
                last_hb = now

    reader.join(timeout=5.0)
    if rc != 0:
        combined = "".join(tail_chunks)[-LOG_TAIL_CHARS:].strip()
        cmd_desc = cmd if isinstance(cmd, str) else " ".join(cmd)
        detail = f"command '{cmd_desc}' exited with code {rc}."
        if combined:
            detail = f"{detail}\nOutput tail:\n{combined}"
        raise StepError(step, detail)


def is_server_healthy(url: str = HEALTH_URL) -> bool:
    """Return True if GET /health answers HTTP 200."""
    try:
        with urllib.request.urlopen(url, timeout=2) as resp:
            return resp.status == 200
    except Exception:
        return False


def stage_gpu() -> str | None:
    """Stage 1: verify a GPU is attached via nvidia-smi."""
    run_cmd_with_heartbeat("gpu", ["nvidia-smi"])
    return None


def stage_source(src_tar_str: str) -> str | None:
    """Stage 2: unpack SB_SRC_TAR into /content/skill_builder safely without symlinks."""
    if (SRC_DIR / "Cargo.toml").is_file() and not SRC_DIR.is_symlink():
        return f"source already unpacked at {SRC_DIR}"

    tar_path = Path(src_tar_str)
    if tar_path.is_symlink() or not tar_path.is_file():
        raise StepError("source", f"source tarball not found or not a regular file: {tar_path}")

    part_dir = Path("/content/skill_builder.part")
    if part_dir.exists():
        shutil.rmtree(part_dir)
    part_dir.mkdir(parents=True, exist_ok=True)

    root_resolved = part_dir.resolve()
    try:
        with tarfile.open(tar_path, "r:gz") as tf:
            members = tf.getmembers()
            for member in members:
                if member.issym() or member.islnk():
                    raise StepError(
                        "source",
                        f"source archive contains a link entry ({member.name}), which is not allowed.",
                    )
                if not (member.isfile() or member.isdir()):
                    continue
                target_path = (part_dir / member.name).resolve()
                if target_path != root_resolved and root_resolved not in target_path.parents:
                    raise StepError(
                        "source",
                        f"source archive contains an unsafe path outside target directory: {member.name}",
                    )
            if hasattr(tarfile, "data_filter"):
                tf.extractall(path=part_dir, filter="data")
            else:
                tf.extractall(path=part_dir, members=members)
    except StepError:
        shutil.rmtree(part_dir, ignore_errors=True)
        raise
    except (tarfile.TarError, OSError) as exc:
        shutil.rmtree(part_dir, ignore_errors=True)
        raise StepError("source", f"failed to unpack {tar_path}: {exc}") from exc

    if not (part_dir / "Cargo.toml").is_file():
        shutil.rmtree(part_dir, ignore_errors=True)
        raise StepError("source", f"unpacked archive does not contain Cargo.toml at root: {tar_path}")

    if SRC_DIR.exists():
        shutil.rmtree(SRC_DIR)
    os.replace(part_dir, SRC_DIR)
    return None


def stage_rust() -> str | None:
    """Stage 3: install rustup if cargo is missing and build skill_builder --release."""
    cargo_bin = str(Path.home() / ".cargo" / "bin")
    current_path = os.environ.get("PATH", "")
    if cargo_bin not in current_path.split(os.pathsep):
        os.environ["PATH"] = cargo_bin + os.pathsep + current_path if current_path else cargo_bin

    if SKILL_BUILDER_BIN.is_file() and not SKILL_BUILDER_BIN.is_symlink():
        return f"release binary already built at {SKILL_BUILDER_BIN}"

    if not (SRC_DIR / "Cargo.toml").is_file():
        raise StepError("rust", f"source directory is missing Cargo.toml: {SRC_DIR}")

    if shutil.which("cargo") is None:
        run_cmd_with_heartbeat(
            "rust",
            "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y",
            shell=True,
        )

    if shutil.which("cargo") is None:
        raise StepError("rust", "cargo is still missing from PATH after rustup installation.")

    run_cmd_with_heartbeat("rust", ["cargo", "build", "--release"], cwd=SRC_DIR)

    if not SKILL_BUILDER_BIN.is_file():
        raise StepError("rust", f"expected compiled binary not found at {SKILL_BUILDER_BIN}")
    return None


def stage_pdf_worker() -> str | None:
    """Stage 4: create workers/pdf_visuals/.venv and install -e workers/pdf_visuals[vector]."""
    if PDF_WORKER_PYTHON.exists() and PDF_WORKER_MARKER.is_file():
        return f"pdf_visuals venv already installed at {PDF_WORKER_VENV}"

    worker_dir = SRC_DIR / "workers" / "pdf_visuals"
    if not (worker_dir / "pyproject.toml").is_file():
        raise StepError("pdf_worker", f"pdf_visuals worker project missing at {worker_dir}")

    if not PDF_WORKER_PYTHON.exists():
        try:
            run_cmd_with_heartbeat(
                "pdf_worker",
                ["python3", "-m", "venv", str(PDF_WORKER_VENV)],
                cwd=SRC_DIR,
            )
        except StepError:
            # Colab's Python has no ensurepip, so a plain venv fails. Build one without
            # pip that can see the system packages, and use the system pip from inside it.
            emit("[INFO] pdf_worker: plain venv failed (no ensurepip); retrying without pip.")
            shutil.rmtree(PDF_WORKER_VENV, ignore_errors=True)
            run_cmd_with_heartbeat(
                "pdf_worker",
                ["python3", "-m", "venv", "--without-pip", "--system-site-packages", str(PDF_WORKER_VENV)],
                cwd=SRC_DIR,
            )

    run_cmd_with_heartbeat(
        "pdf_worker",
        [str(PDF_WORKER_PYTHON), "-m", "pip", "install", "-e", "workers/pdf_visuals[vector]"],
        cwd=SRC_DIR,
    )

    try:
        PDF_WORKER_MARKER.write_text("installed\n", encoding="utf-8")
    except OSError as exc:
        raise StepError("pdf_worker", f"failed to write install marker: {exc}") from exc
    return None


def compute_sha256_streaming(path: Path, step: str) -> str:
    """Hash a file in 1 MiB chunks without loading it into memory, emitting heartbeats."""
    digest = hashlib.sha256()
    start_time = time.monotonic()
    last_hb = start_time
    try:
        with open(path, "rb") as handle:
            while True:
                chunk = handle.read(HASH_CHUNK_BYTES)
                if not chunk:
                    break
                digest.update(chunk)
                now = time.monotonic()
                if now - last_hb >= HEARTBEAT_INTERVAL_SECS:
                    emit(f"[HEARTBEAT] {step} still running, {int(now - start_time)}s")
                    last_hb = now
    except OSError as exc:
        raise StepError(step, f"failed to read downloaded model for SHA-256 check: {exc}") from exc
    return digest.hexdigest().lower()


def stage_model(model_url: str, model_sha256: str) -> str | None:
    """Stage 5: download GGUF model to .part, optionally verify SHA-256, rename to model.gguf."""
    if MODEL_PATH.is_file() and not MODEL_PATH.is_symlink():
        return f"model already present at {MODEL_PATH}"

    if not model_url:
        raise StepError("model", "MODEL_URL environment variable is required.")

    if MODEL_PART_PATH.exists():
        try:
            MODEL_PART_PATH.unlink()
        except OSError as exc:
            raise StepError("model", f"failed to remove stale partial file {MODEL_PART_PATH}: {exc}") from exc

    run_cmd_with_heartbeat(
        "model",
        ["curl", "-L", "--fail", "-sS", "-o", str(MODEL_PART_PATH), model_url],
    )

    if not MODEL_PART_PATH.is_file():
        raise StepError("model", f"model download finished without creating {MODEL_PART_PATH}")

    if model_sha256:
        actual = compute_sha256_streaming(MODEL_PART_PATH, "model")
        if actual != model_sha256:
            try:
                MODEL_PART_PATH.unlink()
            except OSError:
                pass
            raise StepError(
                "model",
                f"model SHA-256 mismatch: expected {model_sha256}, got {actual}. "
                "The partial download was deleted.",
            )

    try:
        os.replace(MODEL_PART_PATH, MODEL_PATH)
    except OSError as exc:
        raise StepError("model", f"failed to rename {MODEL_PART_PATH} to {MODEL_PATH}: {exc}") from exc
    return None


def stage_llama() -> str | None:
    """Stage 6: clone and compile llama.cpp llama-server with CUDA support."""
    if LLAMA_SERVER_BIN.is_file() and not LLAMA_SERVER_BIN.is_symlink():
        return f"llama-server already built at {LLAMA_SERVER_BIN}"

    if not LLAMA_DIR.exists():
        run_cmd_with_heartbeat(
            "llama",
            ["git", "clone", "--depth", "1", LLAMA_REPO_URL, str(LLAMA_DIR)],
        )

    run_cmd_with_heartbeat(
        "llama",
        ["cmake", "-B", "build", "-DGGML_CUDA=ON", "-DLLAMA_CURL=OFF"],
        cwd=LLAMA_DIR,
    )

    nproc = str(os.cpu_count() or 2)
    run_cmd_with_heartbeat(
        "llama",
        ["cmake", "--build", "build", "--target", "llama-server", "-j", nproc],
        cwd=LLAMA_DIR,
    )

    if not LLAMA_SERVER_BIN.is_file():
        raise StepError("llama", f"expected llama-server binary not found at {LLAMA_SERVER_BIN}")
    return None


def build_llama_server_cmd(ctx_size: int, gpu_layers: int) -> list[str]:
    """Return the exact llama-server command line bound to 127.0.0.1:18181."""
    return [
        str(LLAMA_SERVER_BIN),
        "-m",
        str(MODEL_PATH),
        "--host",
        "127.0.0.1",
        "--port",
        "18181",
        "-c",
        str(ctx_size),
        "-ngl",
        str(gpu_layers),
        # Thinking models would spend the 8192-token reply budget on hidden reasoning
        # and return empty JSON; skill_builder wants the answer only.
        "--reasoning-budget",
        "0",
    ]


def stage_server(ctx_size: int, gpu_layers: int) -> str | None:
    """Stage 7: start detached llama-server, save command JSON, wait for GET /health."""
    cmd = build_llama_server_cmd(ctx_size, gpu_layers)
    try:
        LLAMA_CMD_JSON.write_text(json.dumps(cmd, indent=2) + "\n", encoding="utf-8")
    except OSError as exc:
        raise StepError("server", f"failed to write {LLAMA_CMD_JSON}: {exc}") from exc

    if is_server_healthy(HEALTH_URL):
        return f"llama-server is already healthy on {HEALTH_URL}"

    if not LLAMA_SERVER_BIN.is_file():
        raise StepError("server", f"llama-server binary missing at {LLAMA_SERVER_BIN}")
    if not MODEL_PATH.is_file():
        raise StepError("server", f"model file missing at {MODEL_PATH}")

    try:
        with open(LLAMA_LOG_PATH, "wb") as log_file:
            proc = subprocess.Popen(
                cmd,
                stdin=subprocess.DEVNULL,
                stdout=log_file,
                stderr=subprocess.STDOUT,
                start_new_session=True,
                close_fds=True,
            )
    except OSError as exc:
        raise StepError("server", f"failed to launch llama-server: {exc}") from exc

    start_time = time.monotonic()
    deadline = start_time + SERVER_HEALTH_DEADLINE_SECS
    last_hb = start_time

    while time.monotonic() < deadline:
        rc = proc.poll()
        if rc is not None:
            tail = read_log_tail(LLAMA_LOG_PATH)
            raise StepError(
                "server",
                f"llama-server exited early with code {rc}.\nLog tail:\n{tail}",
            )
        if is_server_healthy(HEALTH_URL):
            return None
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
    raise StepError(
        "server",
        f"llama-server did not answer HTTP 200 on {HEALTH_URL} within "
        f"{int(SERVER_HEALTH_DEADLINE_SECS)}s.\nLog tail:\n{tail}",
    )


def build_routes_json_text() -> str:
    """Return routes.colab.json content matching colab/batch_runner.ipynb cell 5."""
    routes_config = {
        "routes": [
            {
                "topic_pattern": "models/local",
                "endpoints": [
                    {
                        "url": "http://127.0.0.1:18181/v1/chat/completions",
                        "type": "openai",
                        "timeout_ms": 600000,
                        "headers": {},
                        "model": "local",
                        "max_tokens": 8192,
                        "temperature": 0.2,
                        "response_format": "json_object",
                    }
                ],
                "fallback": False,
            }
        ]
    }
    return json.dumps(routes_config, indent=2) + "\n"


def stage_routes() -> str | None:
    """Stage 8: write /content/routes.colab.json identical in shape to notebook cell 5."""
    expected = build_routes_json_text()
    if ROUTES_PATH.is_file() and not ROUTES_PATH.is_symlink():
        try:
            if ROUTES_PATH.read_text(encoding="utf-8") == expected:
                return f"routes file already up to date at {ROUTES_PATH}"
        except OSError:
            pass

    try:
        ROUTES_PATH.write_text(expected, encoding="utf-8")
    except OSError as exc:
        raise StepError("routes", f"failed to write {ROUTES_PATH}: {exc}") from exc
    return None


def run_stage(name: str, action: Callable[[], str | None]) -> None:
    """Run one stage, emitting start, optional skip, and done lines."""
    emit(f"[STEP] {name} start")
    t0 = time.monotonic()
    skip_reason = action()
    if skip_reason is not None:
        emit(f"[SKIP] {name}: {skip_reason}")
    elapsed = int(round(time.monotonic() - t0))
    emit(f"[STEP] {name} done in {elapsed}s")


def print_dry_run(settings: dict[str, str]) -> None:
    """Print the 8 stages and active settings without touching the filesystem."""
    emit("[DRY-RUN] vm_setup.py plan (no files or processes will be touched)")
    emit("Settings:")
    emit(f"  SB_SRC_TAR       = {settings['SB_SRC_TAR']}")
    model_url_display = settings["MODEL_URL"] if settings["MODEL_URL"] else "(not set; required for real run)"
    model_sha_display = settings["MODEL_SHA256"] if settings["MODEL_SHA256"] else "(not set; optional)"
    emit(f"  MODEL_URL        = {model_url_display}")
    emit(f"  MODEL_SHA256     = {model_sha_display}")
    emit(f"  MODEL_CTX_SIZE   = {settings['MODEL_CTX_SIZE']}")
    emit(f"  MODEL_GPU_LAYERS = {settings['MODEL_GPU_LAYERS']}")
    emit("Stages:")
    for idx, stage in enumerate(STAGE_NAMES, start=1):
        emit(f"  {idx}. {stage}")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parse known CLI flags safely (tolerates Jupyter kernel flags when run via colab exec)."""
    parser = argparse.ArgumentParser(
        description="Set up a Colab GPU VM for skill_builder batch runs.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the 8 stage names and settings without modifying anything, then exit 0.",
    )
    args, _unknown = parser.parse_known_args(argv)
    return args


def main(argv: list[str] | None = None) -> int:
    """Run VM setup stages and return 0 on success or 1 on failure."""
    args = parse_args(argv)
    settings = load_settings()

    if args.dry_run:
        print_dry_run(settings)
        return 0

    current_step = "config"
    try:
        if not settings["MODEL_URL"] and not MODEL_PATH.is_file():
            raise StepError("config", "MODEL_URL environment variable is required.")
        ctx_size = parse_positive_int("config", "MODEL_CTX_SIZE", settings["MODEL_CTX_SIZE"])
        gpu_layers = parse_positive_int(
            "config",
            "MODEL_GPU_LAYERS",
            settings["MODEL_GPU_LAYERS"],
            allow_zero=True,
        )

        OUT_DIR.mkdir(parents=True, exist_ok=True)
        SCRATCH_DIR.mkdir(parents=True, exist_ok=True)

        stages: list[tuple[str, Callable[[], str | None]]] = [
            ("gpu", stage_gpu),
            ("source", lambda: stage_source(settings["SB_SRC_TAR"])),
            ("rust", stage_rust),
            ("pdf_worker", stage_pdf_worker),
            ("model", lambda: stage_model(settings["MODEL_URL"], settings["MODEL_SHA256"])),
            ("llama", stage_llama),
            ("server", lambda: stage_server(ctx_size, gpu_layers)),
            ("routes", stage_routes),
        ]

        for stage_name, stage_fn in stages:
            current_step = stage_name
            run_stage(stage_name, stage_fn)

        emit("[READY]")
        return 0
    except StepError as exc:
        emit(f"[FAILED] {exc.step}: {exc.reason}")
        return 1
    except Exception as exc:
        emit(f"[FAILED] {current_step}: unexpected error: {exc}")
        return 1


if __name__ == "__main__":
    exit_code = main(sys.argv[1:])
    if exit_code != 0:
        raise SystemExit(exit_code)

"""Tests for the optional local `pdf_visuals` HTTP worker.

Compatible with both `python -m unittest discover -s workers/pdf_visuals/tests`
and `pytest workers/pdf_visuals/tests`, requiring no extra test packages beyond
the worker's base dependencies (`fastapi`, `uvicorn`, `pypdf`).
"""

from __future__ import annotations

import json
from pathlib import Path
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
REPO_ROOT = Path(__file__).resolve().parents[3]
SAMPLE_PDF = REPO_ROOT / "tests" / "fixtures" / "sample.pdf"


def _pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def _http_get_json(url: str, timeout: float = 5.0) -> tuple[int, dict[str, object]]:
    with urllib.request.urlopen(url, timeout=timeout) as resp:
        return (resp.status, json.loads(resp.read().decode("utf-8")))


def _http_post_json(
    url: str,
    payload: dict[str, object],
    timeout: float = 15.0,
) -> tuple[int, dict[str, object]]:
    body = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(
        url,
        data=body,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return (resp.status, json.loads(resp.read().decode("utf-8")))
    except urllib.error.HTTPError as err:
        return (err.code, json.loads(err.read().decode("utf-8")))


class PdfVisualsWorkerTests(unittest.TestCase):
    """End-to-end HTTP tests against `python -m pdf_visuals --port N`."""

    proc: subprocess.Popen[bytes] | None = None
    base_url: str = ""

    @classmethod
    def setUpClass(cls) -> None:
        if not SAMPLE_PDF.is_file():
            raise AssertionError(
                f"Expected synthetic PDF fixture at {SAMPLE_PDF}. "
                "Run `python tests/fixtures/make_sample_pdf.py` first."
            )

        port = _pick_free_port()
        cls.base_url = f"http://127.0.0.1:{port}"
        cls.proc = subprocess.Popen(
            [sys.executable, "-m", "pdf_visuals", "--port", str(port)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
        )

        deadline = time.monotonic() + 15.0
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            if cls.proc.poll() is not None:
                stderr_text = ""
                if cls.proc.stderr is not None:
                    stderr_text = cls.proc.stderr.read().decode("utf-8", errors="replace")
                raise RuntimeError(
                    f"pdf_visuals worker exited early (code {cls.proc.returncode}): {stderr_text}"
                )
            try:
                status, data = _http_get_json(f"{cls.base_url}/health", timeout=1.0)
                if status == 200 and data.get("status") == "ok":
                    return
            except Exception as exc:
                last_err = exc
            time.sleep(0.15)

        cls.tearDownClass()
        raise RuntimeError(f"pdf_visuals worker failed health check: {last_err}")

    @classmethod
    def tearDownClass(cls) -> None:
        if cls.proc is not None:
            if cls.proc.poll() is None:
                cls.proc.terminate()
                try:
                    cls.proc.wait(timeout=5.0)
                except subprocess.TimeoutExpired:
                    cls.proc.kill()
                    cls.proc.wait(timeout=5.0)
            if cls.proc.stderr is not None:
                cls.proc.stderr.close()
            cls.proc = None

    def test_health_returns_ok_and_boolean_vector_flag(self) -> None:
        status, data = _http_get_json(f"{self.base_url}/health")
        self.assertEqual(status, 200)
        self.assertEqual(data.get("status"), "ok")
        self.assertIsInstance(data.get("vector"), bool)

    def test_extract_figure_finds_figure_1_1_on_page_2_via_pypdf_raster(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pdf_visuals_test_") as tmp_dir:
            status, data = _http_post_json(
                f"{self.base_url}/extract-figure",
                {
                    "pdf_path": str(SAMPLE_PDF),
                    "figure_query": "Figure 1.1",
                    "output_dir": tmp_dir,
                },
            )
            self.assertEqual(status, 200)
            self.assertIs(data.get("found"), True)
            self.assertEqual(data.get("method"), "pypdf-raster")
            self.assertEqual(data.get("page"), 2)

            rel_path = data.get("relative_path")
            self.assertIsInstance(rel_path, str)
            assert isinstance(rel_path, str)
            self.assertTrue(rel_path.endswith(".png"))
            self.assertNotIn("/", rel_path)
            self.assertNotIn("\\", rel_path)

            out_file = Path(tmp_dir) / rel_path
            self.assertTrue(out_file.is_file(), f"Expected extracted PNG at {out_file}")
            png_bytes = out_file.read_bytes()
            self.assertTrue(png_bytes.startswith(PNG_SIGNATURE))
            self.assertEqual(png_bytes[12:16], b"IHDR")
            width, height = struct.unpack(">II", png_bytes[16:24])
            self.assertEqual((width, height), (64, 64))

            message = str(data.get("message", ""))
            self.assertTrue(message)
            self.assertNotIn("Traceback", message)

    def test_extract_figure_normalizes_fig_abbreviation_and_whitespace(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pdf_visuals_norm_") as tmp_dir:
            status, data = _http_post_json(
                f"{self.base_url}/extract-figure",
                {
                    "pdf_path": str(SAMPLE_PDF),
                    "figure_query": "  Fig.   1.1  ",
                    "output_dir": tmp_dir,
                },
            )
            self.assertEqual(status, 200)
            self.assertIs(data.get("found"), True)
            self.assertEqual(data.get("method"), "pypdf-raster")
            self.assertEqual(data.get("page"), 2)
            rel_path = str(data.get("relative_path"))
            self.assertTrue((Path(tmp_dir) / rel_path).is_file())

    def test_missing_figure_returns_found_false_with_plain_message(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pdf_visuals_missing_") as tmp_dir:
            status, data = _http_post_json(
                f"{self.base_url}/extract-figure",
                {
                    "pdf_path": str(SAMPLE_PDF),
                    "figure_query": "Figure 99.9",
                    "output_dir": tmp_dir,
                },
            )
            self.assertEqual(status, 200)
            self.assertIs(data.get("found"), False)
            self.assertIsNone(data.get("relative_path"))
            self.assertEqual(data.get("method"), "none")
            self.assertIsNone(data.get("page"))

            message = str(data.get("message", ""))
            self.assertIn("Figure 99.9", message)
            self.assertNotIn("Traceback", message)
            self.assertEqual(list(Path(tmp_dir).iterdir()), [])

    def test_missing_pdf_returns_plain_message_without_traceback(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pdf_visuals_nopdf_") as tmp_dir:
            missing_pdf = Path(tmp_dir) / "missing.pdf"
            status, data = _http_post_json(
                f"{self.base_url}/extract-figure",
                {
                    "pdf_path": str(missing_pdf),
                    "figure_query": "Figure 1.1",
                    "output_dir": tmp_dir,
                },
            )
            self.assertEqual(status, 200)
            self.assertIs(data.get("found"), False)
            self.assertEqual(data.get("method"), "none")
            message = str(data.get("message", ""))
            self.assertTrue(message)
            self.assertNotIn("Traceback", message)


if __name__ == "__main__":
    unittest.main()

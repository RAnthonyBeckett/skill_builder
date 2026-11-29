"""Generate the synthetic companion PDF fixture at `tests/fixtures/sample.pdf`.

Uses only the Python standard library (`zlib`, `pathlib`, `sys`).
Produces a tiny, valid 2-page PDF 1.4 file:
  - Page 1: Book title and chapter overview text.
  - Page 2: Caption text "Figure 1.1: Fixed-size ring buffer stage pipeline."
            plus an embedded 64x64 RGB FlateDecode raster image XObject drawn on the page.
"""

from pathlib import Path
import sys
import zlib


def _build_sample_rgb_pixels(width: int = 64, height: int = 64) -> bytes:
    """Create deterministic 64x64 RGB bytes depicting three colored pipeline stages."""
    pixels = bytearray(width * height * 3)
    idx = 0
    for y in range(height):
        for x in range(width):
            if y < 6 or y >= height - 6 or x < 4 or x >= width - 4:
                r, g, b = 240, 244, 248  # clean light border
            elif x < width // 3:
                r, g, b = 37, 99, 235  # capture stage (blue)
            elif x < (2 * width) // 3:
                r, g, b = 16, 185, 129  # filter stage (teal)
            else:
                r, g, b = 245, 158, 11  # output stage (amber)
            pixels[idx] = r
            pixels[idx + 1] = g
            pixels[idx + 2] = b
            idx += 3
    return bytes(pixels)


def build_sample_pdf_bytes() -> bytes:
    """Build a tiny valid 2-page PDF 1.4 document with an embedded 64x64 RGB image on page 2."""
    width = 64
    height = 64
    raw_rgb = _build_sample_rgb_pixels(width, height)
    compressed_img = zlib.compress(raw_rgb, level=9)

    page1_stream = (
        b"BT\n"
        b"/F1 18 Tf\n"
        b"72 720 Td\n"
        b"(Practical Signal Processing Pipelines) Tj\n"
        b"0 -28 Td\n"
        b"/F1 12 Tf\n"
        b"(Chapter 1: Pipeline Architecture Overview) Tj\n"
        b"ET\n"
    )

    page2_stream = (
        b"q\n"
        b"256 0 0 256 72 420 cm\n"
        b"/Im1 Do\n"
        b"Q\n"
        b"BT\n"
        b"/F1 12 Tf\n"
        b"72 390 Td\n"
        b"(Figure 1.1: Fixed-size ring buffer stage pipeline.) Tj\n"
        b"ET\n"
    )

    objects: list[bytes] = [
        # 1 0 obj: Catalog
        b"<< /Type /Catalog /Pages 2 0 R >>",
        # 2 0 obj: Pages tree
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>",
        # 3 0 obj: Page 1
        (
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
            b"/Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>"
        ),
        # 4 0 obj: Page 2 (caption + embedded 64x64 image XObject /Im1)
        (
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
            b"/Resources << /Font << /F1 5 0 R >> /XObject << /Im1 8 0 R >> >> "
            b"/Contents 7 0 R >>"
        ),
        # 5 0 obj: Standard Type1 Helvetica font
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        # 6 0 obj: Page 1 content stream
        (
            f"<< /Length {len(page1_stream)} >>\nstream\n".encode("ascii")
            + page1_stream
            + b"endstream"
        ),
        # 7 0 obj: Page 2 content stream
        (
            f"<< /Length {len(page2_stream)} >>\nstream\n".encode("ascii")
            + page2_stream
            + b"endstream"
        ),
        # 8 0 obj: 64x64 RGB FlateDecode Image XObject
        (
            f"<< /Type /XObject /Subtype /Image /Width {width} /Height {height} "
            f"/ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode "
            f"/Length {len(compressed_img)} >>\nstream\n"
        ).encode("ascii")
        + compressed_img
        + b"\nendstream",
    ]

    out = bytearray()
    out.extend(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")

    offsets: list[int] = [0]
    for obj_num, body in enumerate(objects, start=1):
        offsets.append(len(out))
        out.extend(f"{obj_num} 0 obj\n".encode("ascii"))
        out.extend(body)
        out.extend(b"\nendobj\n")

    xref_offset = len(out)
    total_entries = len(objects) + 1
    out.extend(f"xref\n0 {total_entries}\n".encode("ascii"))
    out.extend(b"0000000000 65535 f \n")
    for offset in offsets[1:]:
        out.extend(f"{offset:010d} 00000 n \n".encode("ascii"))

    out.extend(
        (
            f"trailer\n<< /Size {total_entries} /Root 1 0 R >>\n"
            f"startxref\n{xref_offset}\n%%EOF\n"
        ).encode("ascii")
    )
    return bytes(out)


def main(argv: list[str] | None = None) -> int:
    """Write the synthetic sample PDF to `tests/fixtures/sample.pdf` (or an explicit path)."""
    args = sys.argv[1:] if argv is None else argv
    if args:
        target = Path(args[0])
    else:
        target = Path(__file__).resolve().parent / "sample.pdf"

    target.parent.mkdir(parents=True, exist_ok=True)
    pdf_bytes = build_sample_pdf_bytes()
    target.write_bytes(pdf_bytes)
    print(f"Wrote synthetic PDF fixture ({len(pdf_bytes)} bytes) to {target}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

"""Core figure extraction logic for the optional local PDF visuals worker.

Uses `pypdf` for page discovery and embedded raster image extraction (with a pure
standard-library PNG encoder so FlateDecode raster images work without Pillow),
and optionally falls back to `pymupdf` (`fitz`) to render vector diagrams when
no embedded raster image is found on the matched page.
"""

from __future__ import annotations

import importlib
import io
import re
import struct
import zlib
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from pypdf import PdfReader

_FIG_DOT_RE = re.compile(r"\bfig\.\s*(?=(?:\d|[a-z][.-]\d))", re.IGNORECASE)
_FIG_WORD_RE = re.compile(r"\bfig(?:ure)?\s+(?=(?:\d|[a-z][.-]\d))", re.IGNORECASE)
_LEADING_FIG_LABEL_RE = re.compile(
    r"^(figure\s+(?:\d+[0-9a-z.-]*|[a-z][.-]\d[0-9a-z.-]*))",
    re.IGNORECASE,
)
_WINDOWS_RESERVED_STEMS = frozenset(
    {
        "con",
        "prn",
        "aux",
        "nul",
        "com1",
        "com2",
        "com3",
        "com4",
        "com5",
        "com6",
        "com7",
        "com8",
        "com9",
        "lpt1",
        "lpt2",
        "lpt3",
        "lpt4",
        "lpt5",
        "lpt6",
        "lpt7",
        "lpt8",
        "lpt9",
    }
)
_PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
_NON_RAW_FILTERS = frozenset(
    {
        "/DCTDecode",
        "/JPXDecode",
        "/JBIG2Decode",
        "/CCITTFaxDecode",
    }
)


@dataclass(frozen=True)
class ExtractResult:
    """Structured result returned by `extract_figure` and serialized to JSON."""

    found: bool
    relative_path: str | None
    method: str
    page: int | None
    message: str

    def to_dict(self) -> dict[str, Any]:
        """Serialize to the JSON response contract."""
        return {
            "found": self.found,
            "relative_path": self.relative_path,
            "method": self.method,
            "page": self.page,
            "message": to_ascii_safe(self.message),
        }


def has_pymupdf() -> bool:
    """Return True if optional PyMuPDF (`fitz`) is importable in this environment."""
    try:
        importlib.import_module("fitz")
        return True
    except Exception:
        return False


def to_ascii_safe(text: str) -> str:
    """Convert text to strictly ASCII-safe characters for portable plain-English logs."""
    replacements = {
        "\u2018": "'",
        "\u2019": "'",
        "\u201c": '"',
        "\u201d": '"',
        "\u2013": "-",
        "\u2014": "-",
        "\u2212": "-",
        "\u2026": "...",
        "\u00a0": " ",
        "\u2192": "->",
        "\u00d7": "x",
    }
    out: list[str] = []
    for ch in text:
        if ch in replacements:
            out.append(replacements[ch])
        elif ord(ch) < 128:
            out.append(ch)
        else:
            out.append("?")
    return "".join(out)


def normalize_figure_text(text: str) -> str:
    """Normalize whitespace, casing, and 'Fig.'/'Figure' prefixes for matching."""
    collapsed = " ".join(text.replace("\u00a0", " ").split()).lower()
    normalized = _FIG_DOT_RE.sub("figure ", collapsed)
    normalized = _FIG_WORD_RE.sub("figure ", normalized)
    return " ".join(normalized.split())


def extract_figure(
    pdf_path: str | Path,
    figure_query: str,
    output_dir: str | Path,
) -> ExtractResult:
    """Locate a figure page in `pdf_path` and write a PNG inside `output_dir`.

    Never raises unhandled exceptions to callers; all failures are converted to a
    plain-English `ExtractResult` with `found=False` and `method="none"`.
    """
    query_clean = " ".join(str(figure_query or "").split())
    if not query_clean:
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Figure query was empty; nothing was extracted.",
        )

    pdf = Path(str(pdf_path))
    if not str(pdf_path).strip():
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="PDF path was empty; cannot search for figures.",
        )
    if pdf.is_symlink():
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Refused to read companion PDF because it is a symbolic link.",
        )
    if not pdf.is_file():
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Companion PDF file was not found on disk.",
        )

    safe_target = _prepare_output_path(output_dir, query_clean)
    if isinstance(safe_target, ExtractResult):
        return safe_target
    dest_file, relative_name = safe_target

    try:
        reader = PdfReader(str(pdf))
    except Exception as exc:
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message=f"Could not open companion PDF with pypdf: {exc}",
        )

    if len(reader.pages) == 0:
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Companion PDF contains no pages.",
        )

    page_index = _locate_figure_page(reader, query_clean)
    if page_index is None:
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message=f"Could not find a page matching '{query_clean}' in the companion PDF.",
        )

    page_number = page_index + 1
    page_obj = reader.pages[page_index]

    # 1. Try embedded raster extraction via pypdf first.
    raster = _extract_largest_raster_png(page_obj)
    if raster is not None:
        width, height, png_bytes = raster
        try:
            dest_file.write_bytes(png_bytes)
        except OSError as exc:
            return ExtractResult(
                found=False,
                relative_path=None,
                method="none",
                page=page_number,
                message=f"Found '{query_clean}' on page {page_number}, but could not write PNG into output_dir: {exc}",
            )
        return ExtractResult(
            found=True,
            relative_path=relative_name,
            method="pypdf-raster",
            page=page_number,
            message=(
                f"Extracted embedded raster image ({width}x{height} px) for "
                f"'{query_clean}' from page {page_number} via pypdf."
            ),
        )

    # 2. Fall back to PyMuPDF crop if installed.
    if not has_pymupdf():
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=page_number,
            message=(
                f"Found '{query_clean}' on page {page_number}, but no embedded raster image "
                "was present and optional pymupdf ([vector] extra) is not installed."
            ),
        )

    crop_ok, crop_note = _render_pymupdf_crop(pdf, page_index, query_clean, dest_file)
    if crop_ok:
        return ExtractResult(
            found=True,
            relative_path=relative_name,
            method="pymupdf-crop",
            page=page_number,
            message=(
                f"Rendered vector diagram for '{query_clean}' from page {page_number} "
                f"via pymupdf ({crop_note})."
            ),
        )

    return ExtractResult(
        found=False,
        relative_path=None,
        method="none",
        page=page_number,
        message=(
            f"Found '{query_clean}' on page {page_number}, but neither embedded raster "
            f"extraction nor pymupdf rendering succeeded: {crop_note}"
        ),
    )


def _prepare_output_path(
    output_dir: str | Path,
    figure_query: str,
) -> tuple[Path, str] | ExtractResult:
    raw_dir = str(output_dir or "").strip()
    if not raw_dir:
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Output directory path was empty; cannot save extracted figure.",
        )

    out_path = Path(raw_dir)
    if out_path.is_symlink():
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Refused to write into output_dir because it is a symbolic link.",
        )

    try:
        out_path.mkdir(parents=True, exist_ok=True)
        resolved_dir = out_path.resolve()
    except OSError as exc:
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message=f"Could not create output_dir: {exc}",
        )

    if not resolved_dir.is_dir():
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Provided output_dir is not a directory.",
        )

    filename = f"{_sanitize_figure_stem(figure_query)}.png"
    dest_file = (resolved_dir / filename).resolve()
    if dest_file.parent != resolved_dir:
        return ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message="Refused to write outside output_dir.",
        )

    return dest_file, filename


def _sanitize_figure_stem(figure_query: str) -> str:
    norm = normalize_figure_text(figure_query)
    chars: list[str] = []
    prev_sep = True
    for ch in norm:
        if ("a" <= ch <= "z") or ("0" <= ch <= "9"):
            chars.append(ch)
            prev_sep = False
        elif not prev_sep:
            chars.append("_")
            prev_sep = True
        if len(chars) >= 56:
            break
    stem = "".join(chars).strip("_")
    if not stem:
        stem = "figure"
    if stem in _WINDOWS_RESERVED_STEMS:
        stem = f"{stem}_figure"
    return stem


def _build_query_pattern(norm_query: str) -> re.Pattern[str]:
    escaped = re.escape(norm_query)
    prefix = r"(?<![a-z0-9])" if norm_query and norm_query[0].isalnum() else ""
    suffix = r"(?![a-z0-9])" if norm_query and norm_query[-1].isalnum() else ""
    return re.compile(prefix + escaped + suffix)


def _extract_leading_label(norm_query: str) -> str | None:
    match = _LEADING_FIG_LABEL_RE.match(norm_query)
    if not match:
        return None
    label = match.group(1).rstrip(".-")
    return label if label and label != norm_query else None


def _locate_figure_page(reader: PdfReader, figure_query: str) -> int | None:
    norm_query = normalize_figure_text(figure_query)
    if not norm_query:
        return None

    normalized_pages: list[str] = []
    for page in reader.pages:
        try:
            raw_text = page.extract_text() or ""
        except Exception:
            raw_text = ""
        normalized_pages.append(normalize_figure_text(raw_text))

    candidates = [norm_query]
    leading_label = _extract_leading_label(norm_query)
    if leading_label:
        candidates.append(leading_label)

    for candidate in candidates:
        pattern = _build_query_pattern(candidate)
        matched_indices = [
            idx
            for idx, page_text in enumerate(normalized_pages)
            if pattern.search(page_text) is not None
        ]
        if not matched_indices:
            continue
        if len(matched_indices) == 1:
            return matched_indices[0]

        # Prefer a matching page that actually holds an embedded raster image.
        for idx in matched_indices:
            if _page_has_image_xobject(reader.pages[idx]):
                return idx

        # Next prefer a caption-style match (e.g. "figure 1.1:" or "figure 1.1 -").
        caption_re = re.compile(re.escape(candidate) + r"\s*[:\-]")
        for idx in matched_indices:
            if caption_re.search(normalized_pages[idx]) is not None:
                return idx

        return matched_indices[0]

    return None


def _resolve_obj(obj: Any) -> Any:
    if obj is None:
        return None
    if hasattr(obj, "get_object"):
        try:
            return obj.get_object()
        except Exception:
            return obj
    return obj


def _iter_image_xobjects(page_or_form: Any, visited: set[int] | None = None) -> list[Any]:
    if visited is None:
        visited = set()

    results: list[Any] = []
    resources = _resolve_obj(page_or_form.get("/Resources")) if hasattr(page_or_form, "get") else None
    if not resources or not hasattr(resources, "get"):
        return results

    xobjects = _resolve_obj(resources.get("/XObject"))
    if not xobjects or not hasattr(xobjects, "values"):
        return results

    for ref in xobjects.values():
        xobj = _resolve_obj(ref)
        if xobj is None or not hasattr(xobj, "get"):
            continue
        obj_key = id(xobj)
        if obj_key in visited:
            continue
        visited.add(obj_key)

        subtype = str(xobj.get("/Subtype", ""))
        if subtype == "/Image":
            results.append(xobj)
        elif subtype == "/Form":
            results.extend(_iter_image_xobjects(xobj, visited))

    return results


def _page_has_image_xobject(page: Any) -> bool:
    return bool(_iter_image_xobjects(page))


def _extract_largest_raster_png(page: Any) -> tuple[int, int, bytes] | None:
    best: tuple[int, int, int, bytes] | None = None  # (area, width, height, png_bytes)

    for xobj in _iter_image_xobjects(page):
        decoded = _xobject_to_png(xobj)
        if decoded is None:
            continue
        width, height, png_bytes = decoded
        area = width * height
        if best is None or (area, len(png_bytes)) > (best[0], len(best[3])):
            best = (area, width, height, png_bytes)

    if best is not None:
        return (best[1], best[2], best[3])

    # Secondary fallback via pypdf's `page.images` (handles masks/palettes when Pillow is installed).
    try:
        page_images = list(page.images)
    except Exception:
        page_images = []

    for img in page_images:
        converted = _pypdf_image_file_to_png(img)
        if converted is None:
            continue
        width, height, png_bytes = converted
        area = width * height
        if best is None or (area, len(png_bytes)) > (best[0], len(best[3])):
            best = (area, width, height, png_bytes)

    if best is not None:
        return (best[1], best[2], best[3])
    return None


def _get_filter_names(xobj: Any) -> list[str]:
    flt = _resolve_obj(xobj.get("/Filter"))
    if flt is None:
        return []
    if isinstance(flt, (list, tuple)):
        return [str(_resolve_obj(item)) for item in flt]
    return [str(flt)]


def _resolve_color_mode(xobj: Any) -> tuple[str, int] | None:
    cs = _resolve_obj(xobj.get("/ColorSpace"))
    if cs is None:
        return None
    if isinstance(cs, (list, tuple)) and len(cs) >= 2:
        cs_name = str(_resolve_obj(cs[0]))
        if cs_name == "/ICCBased":
            stream = _resolve_obj(cs[1])
            n_channels = int(stream.get("/N", 0)) if hasattr(stream, "get") else 0
            if n_channels == 1:
                return ("GRAY", 1)
            if n_channels == 3:
                return ("RGB", 3)
            if n_channels == 4:
                return ("CMYK", 4)
            return None
        if cs_name == "/CalRGB":
            return ("RGB", 3)
        if cs_name == "/CalGray":
            return ("GRAY", 1)
        return None

    cs_str = str(cs)
    if cs_str in ("/DeviceRGB", "/RGB"):
        return ("RGB", 3)
    if cs_str in ("/DeviceGray", "/G"):
        return ("GRAY", 1)
    if cs_str in ("/DeviceCMYK", "/CMYK"):
        return ("CMYK", 4)
    return None


def _xobject_to_png(xobj: Any) -> tuple[int, int, bytes] | None:
    try:
        width = int(xobj.get("/Width", 0))
        height = int(xobj.get("/Height", 0))
    except Exception:
        return None
    if width <= 0 or height <= 0:
        return None

    filters = _get_filter_names(xobj)
    bits = int(xobj.get("/BitsPerComponent", 8))

    # 1. Pure standard-library path for raw / FlateDecode / ASCII-decoded pixel buffers.
    if not any(f in _NON_RAW_FILTERS for f in filters):
        mode_info = _resolve_color_mode(xobj)
        if bits == 8 and mode_info is not None:
            mode, channels = mode_info
            try:
                raw = xobj.get_data()
            except Exception:
                raw = b""
            expected = width * height * channels
            if len(raw) >= expected:
                png_bytes = _encode_png_stdlib(width, height, raw[:expected], mode)
                return (width, height, png_bytes)

    # 2. Encoded image streams (e.g. JPEG /DCTDecode) or complex color spaces via Pillow or PyMuPDF.
    try:
        raw_stream = xobj.get_data()
    except Exception:
        return None

    if raw_stream.startswith(_PNG_SIGNATURE):
        dims = _read_png_dimensions(raw_stream)
        if dims is not None:
            return (dims[0], dims[1], raw_stream)

    pil_png = _bytes_to_png_via_pillow(raw_stream)
    if pil_png is not None:
        return pil_png

    fitz_png = _bytes_to_png_via_pymupdf(raw_stream)
    if fitz_png is not None:
        return fitz_png

    return None


def _pypdf_image_file_to_png(img_file: Any) -> tuple[int, int, bytes] | None:
    data = getattr(img_file, "data", b"")
    if isinstance(data, (bytes, bytearray)) and bytes(data).startswith(_PNG_SIGNATURE):
        raw = bytes(data)
        dims = _read_png_dimensions(raw)
        if dims is not None:
            return (dims[0], dims[1], raw)

    try:
        pil_img = getattr(img_file, "image", None)
        if pil_img is not None:
            buf = io.BytesIO()
            if pil_img.mode not in ("RGB", "RGBA", "L"):
                pil_img = pil_img.convert("RGB")
            pil_img.save(buf, format="PNG")
            return (pil_img.width, pil_img.height, buf.getvalue())
    except Exception:
        pass

    if isinstance(data, (bytes, bytearray)):
        pil_png = _bytes_to_png_via_pillow(bytes(data))
        if pil_png is not None:
            return pil_png
        fitz_png = _bytes_to_png_via_pymupdf(bytes(data))
        if fitz_png is not None:
            return fitz_png

    return None


def _bytes_to_png_via_pillow(raw_bytes: bytes) -> tuple[int, int, bytes] | None:
    try:
        pil_image_mod = importlib.import_module("PIL.Image")
    except Exception:
        return None
    try:
        with pil_image_mod.open(io.BytesIO(raw_bytes)) as img:
            if img.mode not in ("RGB", "RGBA", "L"):
                img = img.convert("RGB")
            buf = io.BytesIO()
            img.save(buf, format="PNG")
            return (img.width, img.height, buf.getvalue())
    except Exception:
        return None


def _bytes_to_png_via_pymupdf(raw_bytes: bytes) -> tuple[int, int, bytes] | None:
    try:
        fitz = importlib.import_module("fitz")
    except Exception:
        return None
    try:
        pix = fitz.Pixmap(raw_bytes)
        if pix.n >= 5:
            pix = fitz.Pixmap(fitz.csRGB, pix)
        return (pix.width, pix.height, pix.tobytes("png"))
    except Exception:
        return None


def _read_png_dimensions(png_bytes: bytes) -> tuple[int, int] | None:
    if len(png_bytes) < 24 or not png_bytes.startswith(_PNG_SIGNATURE):
        return None
    if png_bytes[12:16] != b"IHDR":
        return None
    width, height = struct.unpack(">II", png_bytes[16:24])
    if width <= 0 or height <= 0:
        return None
    return (width, height)


def _encode_png_stdlib(width: int, height: int, raw: bytes, mode: str) -> bytes:
    """Encode 8-bit GRAY, RGB, or CMYK pixel bytes into a valid PNG using stdlib zlib."""
    if mode == "CMYK":
        rgb = bytearray(width * height * 3)
        dst = 0
        for idx in range(0, width * height * 4, 4):
            c = raw[idx]
            m = raw[idx + 1]
            y = raw[idx + 2]
            k = raw[idx + 3]
            inv_k = 255 - k
            rgb[dst] = ((255 - c) * inv_k) // 255
            rgb[dst + 1] = ((255 - m) * inv_k) // 255
            rgb[dst + 2] = ((255 - y) * inv_k) // 255
            dst += 3
        pixel_bytes = bytes(rgb)
        color_type = 2
        row_stride = width * 3
    elif mode == "GRAY":
        pixel_bytes = raw
        color_type = 0
        row_stride = width
    else:
        pixel_bytes = raw
        color_type = 2
        row_stride = width * 3

    scanlines = bytearray(height * (1 + row_stride))
    pos = 0
    for y in range(height):
        scanlines[pos] = 0  # filter type 0 (None)
        pos += 1
        row_start = y * row_stride
        scanlines[pos : pos + row_stride] = pixel_bytes[row_start : row_start + row_stride]
        pos += row_stride

    ihdr = struct.pack(">IIBBBBB", width, height, 8, color_type, 0, 0, 0)
    idat = zlib.compress(bytes(scanlines), level=6)
    return (
        _PNG_SIGNATURE
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def _png_chunk(chunk_type: bytes, data: bytes) -> bytes:
    crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", crc)


def _build_search_variants(figure_query: str) -> list[str]:
    variants: list[str] = [figure_query]
    norm = normalize_figure_text(figure_query)
    leading = _extract_leading_label(norm) or norm
    if leading.startswith("figure "):
        num = leading[len("figure ") :].strip()
        if num:
            for candidate in (f"Figure {num}", f"Fig. {num}", f"Fig {num}"):
                if candidate not in variants:
                    variants.append(candidate)
    return variants


def _render_pymupdf_crop(
    pdf_path: Path,
    page_index: int,
    figure_query: str,
    dest_file: Path,
) -> tuple[bool, str]:
    try:
        fitz = importlib.import_module("fitz")
    except Exception as exc:
        return (False, f"pymupdf could not be imported: {exc}")

    try:
        with fitz.open(str(pdf_path)) as doc:
            if page_index < 0 or page_index >= len(doc):
                return (False, "matched page index was out of range")
            page = doc[page_index]
            page_rect = page.rect

            caption_rect = None
            for term in _build_search_variants(figure_query):
                hits = page.search_for(term)
                if hits:
                    caption_rect = hits[0]
                    break

            matrix = fitz.Matrix(2.0, 2.0)
            if caption_rect is not None:
                space_above = caption_rect.y0 - page_rect.y0
                if space_above >= page_rect.height * 0.18:
                    top = max(page_rect.y0, caption_rect.y0 - page_rect.height * 0.55)
                    bottom = min(page_rect.y1, caption_rect.y1 + page_rect.height * 0.12)
                else:
                    top = max(page_rect.y0, caption_rect.y0 - page_rect.height * 0.08)
                    bottom = min(page_rect.y1, caption_rect.y1 + page_rect.height * 0.55)
                clip = fitz.Rect(page_rect.x0, top, page_rect.x1, bottom)
                pix = page.get_pixmap(matrix=matrix, clip=clip)
                note = "cropped around caption"
            else:
                pix = page.get_pixmap(matrix=matrix)
                note = "full page fallback"

            pix.save(str(dest_file))
            return (True, note)
    except Exception as exc:
        return (False, str(exc))

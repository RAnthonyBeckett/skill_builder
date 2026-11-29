"""Optional local HTTP worker for extracting figures from companion PDFs."""

from .app import app, create_app
from .extract import ExtractResult, extract_figure, has_pymupdf

__all__ = [
    "ExtractResult",
    "app",
    "create_app",
    "extract_figure",
    "has_pymupdf",
]

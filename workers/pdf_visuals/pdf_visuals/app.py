"""FastAPI application for the optional local PDF figure extraction worker."""

from fastapi import FastAPI, Request
from fastapi.exceptions import RequestValidationError
from fastapi.responses import JSONResponse
from pydantic import BaseModel, Field

from .extract import ExtractResult, extract_figure, has_pymupdf, to_ascii_safe


class ExtractFigureRequest(BaseModel):
    """JSON payload accepted by `POST /extract-figure`."""

    pdf_path: str = Field(..., description="Path to the companion PDF file on local disk.")
    figure_query: str = Field(
        ...,
        description="Figure label or caption text to locate (for example 'Figure 1.1').",
    )
    output_dir: str = Field(
        ...,
        description="Target directory where the extracted PNG file will be saved.",
    )


def create_app() -> FastAPI:
    """Construct the local-only FastAPI app with plain-English error handling."""
    application = FastAPI(
        title="skill_builder pdf_visuals worker",
        version="0.1.0",
        docs_url=None,
        redoc_url=None,
    )

    @application.exception_handler(RequestValidationError)
    async def handle_validation_error(
        _request: Request,
        exc: RequestValidationError,
    ) -> JSONResponse:
        result = ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message=(
                "Invalid request payload: expected JSON with pdf_path, figure_query, "
                f"and output_dir ({to_ascii_safe(str(exc.errors()))})."
            ),
        )
        return JSONResponse(status_code=422, content=result.to_dict())

    @application.exception_handler(Exception)
    async def handle_unexpected_error(
        _request: Request,
        exc: Exception,
    ) -> JSONResponse:
        result = ExtractResult(
            found=False,
            relative_path=None,
            method="none",
            page=None,
            message=f"PDF figure extraction failed: {to_ascii_safe(str(exc))}",
        )
        return JSONResponse(status_code=500, content=result.to_dict())

    @application.get("/health")
    def health() -> dict[str, object]:
        return {
            "status": "ok",
            "vector": has_pymupdf(),
        }

    @application.post("/extract-figure")
    def extract_figure_endpoint(payload: ExtractFigureRequest) -> dict[str, object]:
        result = extract_figure(
            pdf_path=payload.pdf_path,
            figure_query=payload.figure_query,
            output_dir=payload.output_dir,
        )
        return result.to_dict()

    return application


app = create_app()

"""CLI entry point for `python -m pdf_visuals --port N`.

Always binds strictly to 127.0.0.1 with no external network exposure.
"""

from __future__ import annotations

import argparse
import sys
import uvicorn

from .app import app

FIXED_HOST = "127.0.0.1"


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parse CLI arguments for the local PDF visuals worker."""
    parser = argparse.ArgumentParser(
        prog="python -m pdf_visuals",
        description="Run the optional local PDF figure extraction worker on 127.0.0.1.",
    )
    parser.add_argument(
        "--port",
        type=int,
        required=True,
        help="Local TCP port on 127.0.0.1 to bind.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    """Start uvicorn on 127.0.0.1 with the requested port."""
    args = parse_args(argv)
    if args.port < 1 or args.port > 65535:
        print(
            f"Invalid --port value: {args.port}. Port must be between 1 and 65535.",
            file=sys.stderr,
        )
        return 2

    uvicorn.run(
        app,
        host=FIXED_HOST,
        port=args.port,
        log_level="warning",
        access_log=False,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

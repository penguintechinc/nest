"""Structured logging configuration for Nest API (penguin-utils, auto-sanitized)."""

from __future__ import annotations

import logging
import os
from collections.abc import Sequence

import structlog
from penguintechinc_utils.logging import configure_logging as _configure_penguin_logging
from penguintechinc_utils.sinks import Sink


def configure_logging(sinks: Sequence[Sink] | None = None) -> None:
    """Configure structlog via penguin-utils: JSON lines, sanitized, optional extra sinks.

    Reads LOG_LEVEL (default INFO). Safe to call again (e.g. once at process start, then by
    ``obs.otel.configure_otel`` to add the OTel sink).
    """
    level = getattr(logging, os.getenv("LOG_LEVEL", "INFO").upper(), logging.INFO)
    _configure_penguin_logging(level=level, json_output=True, sinks=sinks)
    # penguin-utils caches bound loggers on first use, which would pin module-level loggers
    # (e.g. auth.authz.log) to the pre-sink pipeline; re-configuring must take effect everywhere.
    structlog.configure(cache_logger_on_first_use=False)
    # basicConfig is a no-op when the root logger already has handlers; set the level explicitly.
    logging.getLogger().setLevel(level)

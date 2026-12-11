"""Bridge penguin structured logging to the OTel logs signal.

``configure_logging`` (penguintechinc_utils) sanitizes every structlog event, then hands it to
sinks. ``OtelLogSink`` is such a sink: it forwards the already-sanitized event to whichever OTel
``LoggerProvider`` is currently bound, so logs reach the OTLP backend alongside traces/metrics.
"""

from __future__ import annotations

import copy
import logging
import re
import threading
from typing import Any

from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs import LoggerProvider, LoggingHandler
from penguintechinc_utils.logging import EMAIL_REGEX, sanitize_log_data

_SEVERITY: dict[str, SeverityNumber] = {
    "debug": SeverityNumber.DEBUG,
    "info": SeverityNumber.INFO,
    "warning": SeverityNumber.WARN,
    "warn": SeverityNumber.WARN,
    "error": SeverityNumber.ERROR,
    "critical": SeverityNumber.FATAL,
    "exception": SeverityNumber.ERROR,
}
_RESERVED = frozenset({"event", "level", "timestamp"})


class _SkipOtelInternals(logging.Filter):
    """Drop the OTel SDK's own log records so a dead exporter cannot feed back into itself."""

    def filter(self, record: logging.LogRecord) -> bool:
        """Reject records emitted by ``opentelemetry.*`` loggers."""
        return not record.name.startswith("opentelemetry")


_lock = threading.Lock()
_provider: LoggerProvider | None = None
_handler: LoggingHandler | None = None

# Standard LogRecord attributes; anything else on a record came from ``extra=`` and is data.
_STD_RECORD_ATTRS = frozenset(
    logging.LogRecord("n", 0, "", 0, "", (), None).__dict__.keys()
    | {"message", "asctime", "taskName"}
)
_REDACTED = "[REDACTED]"
_SECRET_PATTERNS = (
    re.compile(r"(?i)\bbearer\s+[\w\-.~+/=]+"),
    re.compile(r"\beyJ[\w-]+\.[\w-]+\.[\w-]*"),  # JWT
    re.compile(
        r"(?i)\b(password|passwd|secret|token|api[_-]?key|authorization|cookie)\b(\s*[=:]\s*)\S+"
    ),
)


def _redact_text(text: str) -> str:
    """Redact bearer tokens, JWTs, key=value secrets and email addresses in free text."""
    text = _SECRET_PATTERNS[0].sub(_REDACTED, text)
    text = _SECRET_PATTERNS[1].sub(_REDACTED, text)
    text = _SECRET_PATTERNS[2].sub(
        lambda m: f"{m.group(1)}{m.group(2)}{_REDACTED}", text
    )
    return EMAIL_REGEX.sub("[email]", text)


class _SanitizingHandler(LoggingHandler):
    """OTel logging handler that applies the penguin sanitizer to stdlib records first.

    Third-party stdlib loggers (penguin_aaa, hypercorn, ...) bypass the structlog sanitizer, so
    this handler sanitizes a *copy* of each record: message text is redacted, ``extra=`` fields
    go through ``sanitize_log_data`` and exception tracebacks (which can embed secrets) are
    reduced to the exception type name.
    """

    def emit(self, record: logging.LogRecord) -> None:
        """Sanitize a copy of ``record`` and hand it to the OTel handler."""
        clean = copy.copy(record)
        message = clean.getMessage()
        if clean.exc_info and clean.exc_info[0] is not None:
            message = f"{message} [exception: {clean.exc_info[0].__name__}]"
        clean.msg, clean.args = _redact_text(message), ()
        clean.exc_info, clean.exc_text, clean.stack_info = None, None, None
        extras = {k: v for k, v in clean.__dict__.items() if k not in _STD_RECORD_ATTRS}
        for key, value in sanitize_log_data(extras).items():
            setattr(
                clean, key, _redact_text(value) if isinstance(value, str) else value
            )
        super().emit(clean)


def bind(logger_provider: LoggerProvider) -> None:
    """Bind the provider the sink and the stdlib handler emit to (replaces any previous one)."""
    global _provider, _handler
    root = logging.getLogger()
    with _lock:
        if _handler is not None:
            root.removeHandler(_handler)
        _provider = logger_provider
        _handler = _SanitizingHandler(
            level=logging.NOTSET, logger_provider=logger_provider
        )
        _handler.addFilter(_SkipOtelInternals())
        root.addHandler(_handler)


def _attr(value: Any) -> str | bool | int | float:
    """Coerce a log field to an OTel-safe primitive attribute value."""
    if isinstance(value, (str, bool, int, float)):
        return value
    return str(value)


class OtelLogSink:
    """penguin-utils ``Sink`` that emits each sanitized event as an OTel log record."""

    def emit(self, event: dict[str, Any]) -> None:
        """Forward one event; telemetry problems must never fail the caller."""
        provider = _provider
        if provider is None:
            return
        try:
            level = str(event.get("level", "info")).lower()
            provider.get_logger("nest-hub-api").emit(
                body=str(event.get("event", "")),
                severity_number=_SEVERITY.get(level, SeverityNumber.INFO),
                severity_text=level.upper(),
                attributes={
                    k: _attr(v) for k, v in event.items() if k not in _RESERVED
                },
            )
        except Exception:  # noqa: BLE001 - a broken exporter pipeline is never a request failure
            return

    def flush(self) -> None:
        """No local buffering; the OTel batch processor owns flushing."""

    def close(self) -> None:
        """Nothing to release; the provider is shut down by ``obs.otel``."""

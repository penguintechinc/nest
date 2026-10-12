"""Bridge penguin structured logging to the OTel logs signal.

``configure_logging`` (penguintechinc_utils) sanitizes every structlog event, then hands it to
sinks. ``OtelLogSink`` is such a sink: it forwards the already-sanitized event to whichever OTel
``LoggerProvider`` is currently bound, so logs reach the OTLP backend alongside traces/metrics.
"""

from __future__ import annotations

import logging
import threading
from typing import Any

from opentelemetry._logs import SeverityNumber
from opentelemetry.sdk._logs import LoggerProvider, LoggingHandler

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


def bind(logger_provider: LoggerProvider) -> None:
    """Bind the provider the sink and the stdlib handler emit to (replaces any previous one)."""
    global _provider, _handler
    root = logging.getLogger()
    with _lock:
        if _handler is not None:
            root.removeHandler(_handler)
        _provider = logger_provider
        _handler = LoggingHandler(level=logging.NOTSET, logger_provider=logger_provider)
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

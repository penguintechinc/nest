"""Thin shim: OpenTelemetry is configured by ``obs.otel`` (traces, metrics and logs)."""

from __future__ import annotations

from obs.otel import OtelHandles, ensure_configured
from quart import Quart


def configure_telemetry(app: Quart | None = None) -> OtelHandles:
    """Ensure OTel is configured from OTEL_* env (idempotent); the ASGI layer is added by
    ``auth.stack.build_asgi_stack`` so it wraps the whole stack, not just Quart.
    """
    return ensure_configured()

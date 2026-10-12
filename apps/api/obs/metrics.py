"""Hub API metric instruments, created lazily from the configured OTel meter provider.

Instruments are bound by ``bind(meter_provider)`` (called from ``obs.otel.configure_otel``); until
then they are created from the global provider, which is a harmless no-op. Labels are bounded:
route *templates* only (never raw paths or tenant ids), a closed set of ``kind`` / ``reason``
values, and never PII.
"""

from __future__ import annotations

import threading
from dataclasses import dataclass, field

import structlog
from opentelemetry import metrics as otel_metrics
from opentelemetry.metrics import Counter, Histogram, MeterProvider
from opentelemetry.metrics import (
    _Gauge as Gauge,  # public alias is private-named in the API
)

log = structlog.get_logger()

_LATENCY_BUCKETS: tuple[float, ...] = (
    0.005,
    0.01,
    0.025,
    0.05,
    0.1,
    0.25,
    0.5,
    1.0,
    2.5,
    5.0,
    10.0,
)
_SIZE_BUCKETS: tuple[float, ...] = (
    256,
    1024,
    4096,
    16384,
    65536,
    262144,
    1048576,
    4194304,
)


@dataclass(slots=True)
class _Instruments:
    """The lazily created instrument set for one meter provider."""

    request_duration: Histogram
    upstream_duration: Histogram
    auth_denied: Counter
    probe_state: Gauge
    payload_bytes: Histogram


@dataclass(slots=True)
class _State:
    """Module state: the provider instruments are created from, and the cached instruments."""

    provider: MeterProvider | None = None
    instruments: _Instruments | None = None
    lock: threading.Lock = field(default_factory=threading.Lock)


_state = _State()


def bind(meter_provider: MeterProvider | None) -> None:
    """Point the instruments at ``meter_provider`` (None = global); instruments are recreated."""
    with _state.lock:
        _state.provider = meter_provider
        _state.instruments = None


def _get() -> _Instruments:
    """Return the cached instruments, creating them on first use."""
    inst = _state.instruments
    if inst is not None:
        return inst
    with _state.lock:
        if _state.instruments is None:
            provider = _state.provider or otel_metrics.get_meter_provider()
            meter = provider.get_meter("nest-hub-api")
            _state.instruments = _Instruments(
                request_duration=meter.create_histogram(
                    "nest_hub_request_duration_seconds",
                    unit="s",
                    description="Hub API request latency by method, route template, status class",
                    explicit_bucket_boundaries_advisory=_LATENCY_BUCKETS,
                ),
                upstream_duration=meter.create_histogram(
                    "nest_hub_upstream_duration_seconds",
                    unit="s",
                    description="Upstream call latency by kind (k8s|db|http|module)",
                    explicit_bucket_boundaries_advisory=_LATENCY_BUCKETS,
                ),
                auth_denied=meter.create_counter(
                    "nest_hub_auth_denied_total",
                    description="Requests rejected by authn/authz, by reason",
                ),
                probe_state=meter.create_gauge(
                    "nest_hub_probe_state",
                    description="Current state of a named health probe (1 ok, 0 failing)",
                ),
                payload_bytes=meter.create_histogram(
                    "nest_hub_payload_bytes",
                    unit="By",
                    description="Request/response/upstream payload sizes by kind",
                    explicit_bucket_boundaries_advisory=_SIZE_BUCKETS,
                ),
            )
        return _state.instruments


def record_request(method: str, route: str, status: int, seconds: float) -> None:
    """Record request latency; ``route`` MUST be a template such as ``/api/v1/tenants/<tenant_id>``."""
    _get().request_duration.record(
        seconds,
        {"method": method, "route": route, "status_class": f"{status // 100}xx"},
    )


def record_upstream(kind: str, seconds: float, ok: bool) -> None:
    """Record an upstream call duration; ``kind`` is one of k8s, db, http, module."""
    _get().upstream_duration.record(
        seconds, {"kind": kind, "ok": "true" if ok else "false"}
    )


def auth_denied(reason: str) -> None:
    """Count one auth denial (nest_hub_auth_denied_total{reason}) and log it without PII."""
    _get().auth_denied.add(1, {"reason": reason})
    log.warning("auth_denied", reason=reason)


def set_probe_gauge(name: str, value: int) -> None:
    """Set nest_hub_probe_state{probe=name} to ``value``."""
    _get().probe_state.set(value, {"probe": name})


def record_payload(kind: str, size_bytes: int) -> None:
    """Record a payload size in bytes for ``kind`` (e.g. request, response, k8s_list)."""
    _get().payload_bytes.record(size_bytes, {"kind": kind})

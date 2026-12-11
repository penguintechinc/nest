"""OpenTelemetry three-signal scaffold: traces, metrics and logs, configured from OTEL_* env.

Destinations are never hardcoded: ``OTEL_EXPORTER_OTLP_ENDPOINT`` (or the per-signal
``OTEL_EXPORTER_OTLP_{TRACES,METRICS,LOGS}_ENDPOINT``) enables OTLP export; protocol is
``OTEL_EXPORTER_OTLP_PROTOCOL`` (``grpc`` default or ``http/protobuf``); headers, timeout and
batch tuning are read by the SDK from the standard variables. With no endpoint, nothing is
exported but every instrument still works, so unit tests and local dev run unchanged.

A dead exporter never fails a request: spans/logs go through bounded Batch processors (the
queue drops the oldest items when full) and metrics through a periodic reader, all on
background threads.
"""

from __future__ import annotations

import atexit
import functools
import inspect
import os
import threading
import time
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any, ParamSpec, TypeVar, cast

from obs import logs, metrics
from opentelemetry import _logs as otel_logs_api
from opentelemetry import metrics as otel_metrics_api
from opentelemetry import trace
from opentelemetry.metrics import NoOpMeterProvider
from opentelemetry.sdk._logs import LoggerProvider
from opentelemetry.sdk._logs.export import (
    BatchLogRecordProcessor,
    LogRecordExporter,
    SimpleLogRecordProcessor,
)
from opentelemetry.sdk.metrics import MeterProvider
from opentelemetry.sdk.metrics.export import MetricReader, PeriodicExportingMetricReader
from opentelemetry.sdk.resources import Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import (
    BatchSpanProcessor,
    SimpleSpanProcessor,
    SpanExporter,
)
from opentelemetry.trace import Tracer

P = ParamSpec("P")
R = TypeVar("R")

SERVICE_NAME = "nest-hub-api"
_TRACER_NAME = "nest-hub-api"


@dataclass(slots=True, frozen=True)
class OtelHandles:
    """The three configured providers, kept so they can be flushed/shut down."""

    tracer_provider: TracerProvider
    meter_provider: MeterProvider
    logger_provider: LoggerProvider


@dataclass(slots=True)
class _State:
    """Process-wide OTel state (set once per configure)."""

    handles: OtelHandles | None = None
    globals_set: bool = False


_state = _State()
_lock = threading.Lock()
# SDK providers register their own unbounded atexit shutdown; we disable it
# (shutdown_on_exit=False) and register a bounded one instead.
atexit.register(lambda: shutdown(timeout_millis=2000))


def _endpoint_set(signal: str) -> bool:
    """True when OTLP export is enabled for ``signal`` (generic or per-signal endpoint)."""
    if os.environ.get(f"OTEL_{signal.upper()}_EXPORTER", "").lower() == "none":
        return False
    return bool(
        os.environ.get("OTEL_EXPORTER_OTLP_ENDPOINT")
        or os.environ.get(f"OTEL_EXPORTER_OTLP_{signal.upper()}_ENDPOINT")
    )


def _http_protocol() -> bool:
    """True when ``OTEL_EXPORTER_OTLP_PROTOCOL`` selects http/protobuf (default is grpc)."""
    return (
        os.environ.get("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc").lower() == "http/protobuf"
    )


def _otlp_span_exporter() -> SpanExporter:
    """Build the OTLP span exporter for the configured protocol (endpoint read from env)."""
    if _http_protocol():
        from opentelemetry.exporter.otlp.proto.http.trace_exporter import (
            OTLPSpanExporter as H,
        )

        return H()
    from opentelemetry.exporter.otlp.proto.grpc.trace_exporter import (
        OTLPSpanExporter as G,
    )

    return G()


def _otlp_metric_exporter() -> Any:
    """Build the OTLP metric exporter for the configured protocol."""
    if _http_protocol():
        from opentelemetry.exporter.otlp.proto.http.metric_exporter import (
            OTLPMetricExporter as H,
        )

        return H()
    from opentelemetry.exporter.otlp.proto.grpc.metric_exporter import (
        OTLPMetricExporter as G,
    )

    return G()


def _otlp_log_exporter() -> LogRecordExporter:
    """Build the OTLP log exporter for the configured protocol."""
    if _http_protocol():
        from opentelemetry.exporter.otlp.proto.http._log_exporter import (
            OTLPLogExporter as H,
        )

        return cast(LogRecordExporter, H())
    from opentelemetry.exporter.otlp.proto.grpc._log_exporter import (
        OTLPLogExporter as G,
    )

    return cast(LogRecordExporter, G())


def _resource(service_name: str) -> Resource:
    """Resource for all signals; OTEL_SERVICE_NAME / OTEL_RESOURCE_ATTRIBUTES win over defaults."""
    attrs: dict[str, str] = {"service.version": os.environ.get("APP_VERSION", "0.0.0")}
    if not os.environ.get("OTEL_SERVICE_NAME"):
        attrs["service.name"] = service_name
    return Resource.create(attrs)


def configure_otel(
    *,
    service_name: str = SERVICE_NAME,
    span_exporter: SpanExporter | None = None,
    metric_reader: MetricReader | None = None,
    log_exporter: LogRecordExporter | None = None,
) -> OtelHandles:
    """Build the three providers, bind metrics/logs to them, and record them as current.

    Injected exporters/reader (tests) take precedence over env-driven OTLP export and are
    processed synchronously so assertions need no flush.
    """
    from logging_config import configure_logging

    resource = _resource(service_name)

    tracer_provider = TracerProvider(resource=resource, shutdown_on_exit=False)
    if span_exporter is not None:
        tracer_provider.add_span_processor(SimpleSpanProcessor(span_exporter))
    elif _endpoint_set("traces"):
        tracer_provider.add_span_processor(BatchSpanProcessor(_otlp_span_exporter()))

    readers: list[MetricReader] = []
    if metric_reader is not None:
        readers.append(metric_reader)
    elif _endpoint_set("metrics"):
        readers.append(PeriodicExportingMetricReader(_otlp_metric_exporter()))
    meter_provider = MeterProvider(
        resource=resource, metric_readers=readers, shutdown_on_exit=False
    )

    logger_provider = LoggerProvider(resource=resource, shutdown_on_exit=False)
    if log_exporter is not None:
        logger_provider.add_log_record_processor(SimpleLogRecordProcessor(log_exporter))
    elif _endpoint_set("logs"):
        logger_provider.add_log_record_processor(
            BatchLogRecordProcessor(_otlp_log_exporter())
        )

    handles = OtelHandles(tracer_provider, meter_provider, logger_provider)
    with _lock:
        previous = _state.handles
        _state.handles = handles
        if not _state.globals_set:
            # Globals are set-once in the OTel API; later (test) reconfigures use _state.handles.
            trace.set_tracer_provider(tracer_provider)
            otel_metrics_api.set_meter_provider(meter_provider)
            otel_logs_api.set_logger_provider(logger_provider)
            _state.globals_set = True
    metrics.bind(meter_provider)
    logs.bind(logger_provider)
    configure_logging(sinks=[logs.OtelLogSink()])
    if previous is not None:
        shutdown(previous)
    return handles


def current_handles() -> OtelHandles | None:
    """Return the handles from the latest ``configure_otel`` call, if any."""
    return _state.handles


def ensure_configured() -> OtelHandles:
    """Configure from env on first use; later calls (e.g. repeated create_app) are no-ops."""
    existing = _state.handles
    if existing is not None:
        return existing
    return configure_otel()


def _safe_shutdown(provider: Any) -> None:
    """Shut one provider down, swallowing errors (a dead exporter must not raise)."""
    try:
        provider.shutdown()
    except Exception:  # noqa: BLE001 - shutdown of a dead exporter must not raise
        return


def shutdown(handles: OtelHandles | None = None, timeout_millis: int = 2000) -> None:
    """Flush and shut down the providers concurrently, bounded by ``timeout_millis`` overall.

    OTLP exporters retry with backoff against a dead collector (~30s); shutdown must never hold
    up process exit or a SIGTERM grace period, so each provider shuts down on a daemon thread
    that is abandoned once the deadline passes.
    """
    target = handles or _state.handles
    if target is None:
        return
    deadline = time.monotonic() + timeout_millis / 1000
    threads = [
        threading.Thread(
            target=_safe_shutdown, args=(p,), name="otel-shutdown", daemon=True
        )
        for p in (target.tracer_provider, target.meter_provider, target.logger_provider)
    ]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join(max(0.0, deadline - time.monotonic()))


def get_tracer() -> Tracer:
    """Tracer from the current provider (falls back to the global no-op/proxy before configure)."""
    handles = _state.handles
    if handles is None:
        return trace.get_tracer(_TRACER_NAME)
    return handles.tracer_provider.get_tracer(_TRACER_NAME)


_ORIGINAL_SCOPE_KEY = "nest.original_scope"
ASGIApp = Callable[..., Awaitable[None]]


class _RedactScopeForSpans:
    """Hand the OTel instrumentor a *redacted copy* of the scope, never the real one.

    The instrumentor derives span attributes (http.target, http.url, query string, client ip/port)
    from the scope. The raw path carries tenant ids, the query string arbitrary client data and the
    client address is PII, so the copy has path ``/``, an empty query and no client. The original
    scope rides along under ``_ORIGINAL_SCOPE_KEY`` for ``_RestoreScope`` (just inside the
    instrumentor) to put back before the app runs.
    """

    def __init__(self, app: ASGIApp) -> None:
        """Wrap the instrumented ``app``."""
        self._app = app

    async def __call__(self, scope: dict[str, Any], receive: Any, send: Any) -> None:
        """Pass a redacted copy for http/websocket scopes; lifespan passes through."""
        if scope["type"] in ("http", "websocket"):
            scope = {
                **scope,
                "path": "/",
                "raw_path": b"/",
                "query_string": b"",
                "client": None,
                _ORIGINAL_SCOPE_KEY: scope,
            }
        await self._app(scope, receive, send)


class _RestoreScope:
    """Undo ``_RedactScopeForSpans`` so the application sees the real request scope."""

    def __init__(self, app: ASGIApp) -> None:
        """Wrap the real ``app``."""
        self._app = app

    async def __call__(self, scope: dict[str, Any], receive: Any, send: Any) -> None:
        """Swap the original scope back in (no-op if there is none)."""
        await self._app(scope.get(_ORIGINAL_SCOPE_KEY, scope), receive, send)


def instrument_asgi(app: ASGIApp) -> ASGIApp:
    """Wrap an ASGI app with server-span instrumentation bound to the current tracer provider.

    Spans are started with a redacted scope (see ``_RedactScopeForSpans``) so no raw path, query
    or client address reaches span attributes; ``RequestMetricsMiddleware`` later names the span
    and sets http.target/url to the route template. The instrumentor's own metrics are disabled
    (no-op meter) so only the bounded ``nest_hub_*`` instruments exist, and receive/send child
    spans are dropped to keep trace volume sane.
    """
    from opentelemetry.instrumentation.asgi import OpenTelemetryMiddleware

    handles = ensure_configured()

    def span_details(scope: dict[str, Any]) -> tuple[str, dict[str, Any]]:
        """Name server spans by method only until the route template is known."""
        return metrics.normalize_method(str(scope.get("method") or "")), {}

    instrumented = OpenTelemetryMiddleware(
        _RestoreScope(app),
        default_span_details=span_details,
        tracer_provider=handles.tracer_provider,
        meter_provider=NoOpMeterProvider(),
        exclude_spans=["receive", "send"],
        # Disable header capture, including environment wildcards: arbitrary
        # header names AND values can carry secrets. Empty lists fall back to
        # SDK environment settings, so use explicit never-matching patterns.
        http_capture_headers_server_request=["(?!)"],
        http_capture_headers_server_response=["(?!)"],
        http_capture_headers_sanitize_fields=[".*"],
    )
    return _RedactScopeForSpans(cast(ASGIApp, instrumented))


def traced(name: str) -> Callable[[Callable[P, R]], Callable[P, R]]:
    """Decorator: span ``name`` ("kind.op", kind in k8s|db|http|module) + upstream latency metric.

    Works on sync and async callables. Exceptions are recorded on the span and re-raised.
    """
    kind = name.split(".", 1)[0]
    if kind not in metrics.UPSTREAM_KINDS:
        raise ValueError(
            f"traced name must start with one of {sorted(metrics.UPSTREAM_KINDS)}: {name!r}"
        )

    def decorator(fn: Callable[P, R]) -> Callable[P, R]:
        if inspect.iscoroutinefunction(fn):

            @functools.wraps(fn)
            async def async_wrapper(*args: P.args, **kwargs: P.kwargs) -> Any:
                start = time.perf_counter()
                ok = False
                with get_tracer().start_as_current_span(name):
                    try:
                        result = await fn(*args, **kwargs)
                        ok = True
                        return result
                    finally:
                        metrics.record_upstream(kind, time.perf_counter() - start, ok)

            return cast(Callable[P, R], async_wrapper)

        @functools.wraps(fn)
        def sync_wrapper(*args: P.args, **kwargs: P.kwargs) -> R:
            start = time.perf_counter()
            ok = False
            with get_tracer().start_as_current_span(name):
                try:
                    result = fn(*args, **kwargs)
                    ok = True
                    return result
                finally:
                    metrics.record_upstream(kind, time.perf_counter() - start, ok)

        return sync_wrapper

    return decorator


def reset() -> None:
    """Shut down and forget the current providers (tests / re-init); instruments go back to global."""
    with _lock:
        handles = _state.handles
        _state.handles = None
    if handles is not None:
        shutdown(handles)
    metrics.bind(None)

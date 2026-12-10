"""OTel three-signal scaffold: all signals emit, no PII leaks, dead exporter never fails requests."""

from __future__ import annotations

import logging
import time
from collections.abc import Iterator
from dataclasses import dataclass
from typing import Any

import pytest
from app import create_app
from obs import metrics, otel
from obs.otel import configure_otel, traced
from opentelemetry.sdk._logs.export import InMemoryLogRecordExporter
from opentelemetry.sdk.metrics.export import InMemoryMetricReader
from opentelemetry.sdk.trace.export import (
    BatchSpanProcessor,
    SpanExporter,
    SpanExportResult,
)
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter

from tests.tokens import _mint_token

DR_TEMPLATE = "/api/v1/tenants/<tenant_id>/data-resources"
DR = "/api/v1/tenants/{}/data-resources"


@dataclass(slots=True)
class Sinks:
    """In-memory exporters bound to the freshly configured providers."""

    spans: InMemorySpanExporter
    reader: InMemoryMetricReader
    logs: InMemoryLogRecordExporter


@pytest.fixture
def sinks() -> Iterator[Sinks]:
    """Configure OTel with in-memory exporters; restore the unconfigured state afterwards."""
    s = Sinks(
        InMemorySpanExporter(), InMemoryMetricReader(), InMemoryLogRecordExporter()
    )
    configure_otel(span_exporter=s.spans, metric_reader=s.reader, log_exporter=s.logs)
    yield s
    otel.reset()


def _metric_names(reader: InMemoryMetricReader) -> set[str]:
    data = reader.get_metrics_data()
    assert data is not None
    return {
        m.name
        for rm in data.resource_metrics
        for sm in rm.scope_metrics
        for m in sm.metrics
    }


def _points(reader: InMemoryMetricReader, name: str) -> list[Any]:
    data = reader.get_metrics_data()
    assert data is not None
    return [
        p
        for rm in data.resource_metrics
        for sm in rm.scope_metrics
        for m in sm.metrics
        if m.name == name
        for p in m.data.data_points
    ]


def test_three_signals_emitted(sinks: Sinks) -> None:
    """Metrics are real instruments (histogram + counter) and spans/logs reach the exporters."""
    metrics.record_request("GET", DR_TEMPLATE, 200, 0.012)
    metrics.auth_denied("scope_denied")
    metrics.set_probe_gauge("k8s", 1)
    metrics.record_payload("request", 512)
    metrics.record_upstream("k8s", 0.05, True)
    with otel.get_tracer().start_as_current_span("probe"):
        pass

    names = _metric_names(sinks.reader)
    assert {
        "nest_hub_request_duration_seconds",
        "nest_hub_auth_denied_total",
        "nest_hub_probe_state",
        "nest_hub_payload_bytes",
        "nest_hub_upstream_duration_seconds",
    } <= names
    data = sinks.reader.get_metrics_data()
    assert data is not None
    hist = [
        m
        for rm in data.resource_metrics
        for sm in rm.scope_metrics
        for m in sm.metrics
        if m.name == "nest_hub_request_duration_seconds"
    ][0]
    assert type(hist.data).__name__ == "Histogram"
    (point,) = _points(sinks.reader, "nest_hub_request_duration_seconds")
    assert dict(point.attributes) == {
        "method": "GET",
        "route": DR_TEMPLATE,
        "status_class": "2xx",
    }
    # auth_denied also logs (counted denominators: 1 span, >=1 log record)
    assert len(sinks.spans.get_finished_spans()) == 1
    denied_logs = [
        r for r in sinks.logs.get_finished_logs() if r.log_record.body == "auth_denied"
    ]
    assert len(denied_logs) == 1
    assert dict(denied_logs[0].log_record.attributes or {})["reason"] == "scope_denied"


async def test_request_emits_span_and_log_without_pii(sinks: Sinks) -> None:
    """A real request yields a route-template span + log, and no token/tenant in metric labels."""
    client = create_app().test_client()
    token = _mint_token("u", "t1", "free", ["*:read"])
    auth = {"Authorization": f"Bearer {token}"}

    assert (await client.get("/health", headers=auth)).status_code == 200
    assert (await client.get(DR.format("t1"), headers=auth)).status_code in (200, 404)
    assert (await client.get(DR.format("t1"))).status_code == 401  # no token

    spans = sinks.spans.get_finished_spans()
    span_names = {s.name for s in spans}
    assert "GET /health" in span_names
    assert f"GET {DR_TEMPLATE}" in span_names
    assert not any("t1" in n for n in span_names), span_names
    tenant_spans = [s for s in spans if s.attributes and "nest.tenant" in s.attributes]
    assert tenant_spans and all(
        s.attributes["nest.tenant"] == "t1" for s in tenant_spans
    )  # type: ignore[index]

    logs = sinks.logs.get_finished_logs()
    assert len(logs) >= 1
    assert any(r.log_record.body == "request.end" for r in logs)

    # No bearer token anywhere in any signal.
    blob = "".join(s.to_json() for s in spans) + "".join(
        r.log_record.body or "" for r in logs
    )
    blob += "".join(r.to_json() for r in logs)
    data = sinks.reader.get_metrics_data()
    assert data is not None
    blob += data.to_json()
    assert token not in blob and "Bearer" not in blob

    # Tenant claim value never appears as a metric label value; routes are templates.
    label_values: set[str] = set()
    for name in _metric_names(sinks.reader):
        for p in _points(sinks.reader, name):
            label_values |= {str(v) for v in dict(p.attributes).values()}
    assert "t1" not in label_values
    assert DR_TEMPLATE in label_values and "/health" in label_values
    assert not any("/tenants/t1" in v for v in label_values)


async def test_auth_denials_emit_metric_and_log(sinks: Sinks) -> None:
    """401 (no token) and 403 (scope / tenant mismatch) each count and log; reasons are bounded."""
    client = create_app().test_client()
    assert (await client.get(DR.format("t1"))).status_code == 401
    no_scope = {
        "Authorization": f"Bearer {_mint_token('u', 't1', 'free', ['other:read'])}"
    }
    assert (await client.get(DR.format("t1"), headers=no_scope)).status_code == 403
    assert (await client.get(DR.format("t2"), headers=no_scope)).status_code == 403

    by_reason = {
        dict(p.attributes)["reason"]: p.value
        for p in _points(sinks.reader, "nest_hub_auth_denied_total")
    }
    assert by_reason == {"unauthenticated": 1, "scope_denied": 1, "tenant_mismatch": 1}
    denied = [
        r for r in sinks.logs.get_finished_logs() if r.log_record.body == "auth_denied"
    ]
    assert len(denied) == 3


async def test_traced_records_span_and_upstream_metric(sinks: Sinks) -> None:
    """@traced works on sync + async callables, records ok/err upstream latency, rejects bad kinds."""

    @traced("k8s.list")
    async def alist() -> int:
        return 1

    @traced("db.query")
    def boom() -> None:
        raise RuntimeError("x")

    assert await alist() == 1
    with pytest.raises(RuntimeError):
        boom()
    assert {s.name for s in sinks.spans.get_finished_spans()} == {
        "k8s.list",
        "db.query",
    }
    got = {
        (dict(p.attributes)["kind"], dict(p.attributes)["ok"])
        for p in _points(sinks.reader, "nest_hub_upstream_duration_seconds")
    }
    assert got == {("k8s", "true"), ("db", "false")}
    with pytest.raises(ValueError):
        traced("bogus.op")


def test_endpoint_env_selects_otlp_exporters(monkeypatch: pytest.MonkeyPatch) -> None:
    """The OTLP endpoint/protocol come only from OTEL_* env: grpc default, http/protobuf opt-in."""
    for proto, mod in (("grpc", "grpc"), ("http/protobuf", "http")):
        monkeypatch.setenv(
            "OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector.invalid:4317"
        )
        monkeypatch.setenv("OTEL_EXPORTER_OTLP_PROTOCOL", proto)
        assert mod in type(otel._otlp_span_exporter()).__module__
    monkeypatch.delenv("OTEL_EXPORTER_OTLP_ENDPOINT")
    assert not otel._endpoint_set("traces")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", "http://x:4317")
    assert otel._endpoint_set("logs") and not otel._endpoint_set("traces")
    monkeypatch.setenv("OTEL_LOGS_EXPORTER", "none")
    assert not otel._endpoint_set("logs")


@pytest.mark.parametrize("protocol", ["grpc", "http/protobuf"])
async def test_dead_exporter_never_fails_request(
    monkeypatch: pytest.MonkeyPatch, protocol: str
) -> None:
    """With an unreachable collector, 20 requests still return 200 within a 2s total budget."""
    monkeypatch.setenv(
        "OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9"
    )  # nothing listens
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_PROTOCOL", protocol)
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_TIMEOUT", "500")
    monkeypatch.setenv("OTEL_METRIC_EXPORT_INTERVAL", "100")
    monkeypatch.setenv("OTEL_BSP_SCHEDULE_DELAY", "50")
    monkeypatch.setenv("OTEL_BLRP_SCHEDULE_DELAY", "50")
    otel.reset()
    configure_otel()
    try:
        client = create_app().test_client()
        start = time.perf_counter()
        for _ in range(20):
            assert (await client.get("/health")).status_code == 200
        assert time.perf_counter() - start < 2.0
    finally:
        otel.shutdown(timeout_millis=500)
        otel.reset()


async def test_span_attributes_carry_route_template_not_raw_path_query_or_client_ip(
    sinks: Sinks,
) -> None:
    """Spans never carry the raw path (tenant id), the query string or the client IP."""
    client = create_app().test_client()
    token = _mint_token("u", "t1", "free", ["*:read"])
    secret_q = "filter=zzquery"
    r = await client.get(
        DR.format("t1"),
        headers={"Authorization": f"Bearer {token}"},
        query_string={"filter": "zzquery"},
        scope_base={"client": ("203.0.113.9", 55555)},
    )
    assert r.status_code in (200, 404)
    # also a rejected (401) request: never reaches Quart, must still be redacted
    await client.get(
        DR.format("t9"),
        query_string={"x": "leak-me"},
        scope_base={"client": ("203.0.113.9", 1)},
    )

    spans = sinks.spans.get_finished_spans()
    assert len(spans) == 2
    for span in spans:
        attrs = dict(span.attributes or {})
        blob = span.name + "".join(f"{k}={v}" for k, v in attrs.items())
        for forbidden in (
            "/tenants/t1",
            "/tenants/t9",
            secret_q,
            "zzquery",
            "leak-me",
            "203.0.113.9",
        ):
            assert forbidden not in blob, (forbidden, blob)
        assert attrs["http.target"] == attrs["http.route"]
        assert not any(
            k in attrs for k in ("net.peer.ip", "net.peer.port", "client.address")
        )
    authed = next(
        s for s in spans if s.attributes and s.attributes.get("nest.tenant") == "t1"
    )
    assert dict(authed.attributes or {})["http.target"] == DR_TEMPLATE
    assert dict(authed.attributes or {})["http.url"] == DR_TEMPLATE
    assert authed.name == f"GET {DR_TEMPLATE}"


async def test_method_label_is_bounded(sinks: Sinks) -> None:
    """A client-chosen method collapses to OTHER in both OTel and Prometheus labels."""
    client = create_app().test_client()
    await client.open("/health", method="BREW")
    await client.open("/health", method="GET")
    methods = {
        dict(p.attributes)["method"]
        for p in _points(sinks.reader, "nest_hub_request_duration_seconds")
    }
    assert methods == {"GET", "OTHER"}
    from prometheus_client import generate_latest

    text = generate_latest().decode()
    assert 'method="BREW"' not in text and 'method="OTHER"' in text
    assert (
        metrics.normalize_method("get") == "GET"
        and metrics.normalize_method("x" * 500) == "OTHER"
    )


async def test_configured_header_capture_cannot_export_secrets(
    sinks: Sinks, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Exercise real SDK capture while preserving original headers for the app.

    Even permissive operator capture settings must redact both directions.
    """
    from obs.asgi import RequestMetricsMiddleware

    monkeypatch.setenv("OTEL_INSTRUMENTATION_HTTP_CAPTURE_HEADERS_SERVER_REQUEST", ".*")
    monkeypatch.setenv(
        "OTEL_INSTRUMENTATION_HTTP_CAPTURE_HEADERS_SERVER_RESPONSE", ".*"
    )
    monkeypatch.setenv(
        "OTEL_INSTRUMENTATION_HTTP_CAPTURE_HEADERS_SANITIZE_FIELDS", "unrelated"
    )
    headers = [
        (b"authorization", b"Bearer synthetic-secret"),
        (b"x-forwarded-for", b"203.0.113.9"),
        (b"x-secret-in-header-name", b"name-value"),
    ]

    async def downstream(scope: dict[str, Any], receive: Any, send: Any) -> None:
        """Assert authentication sees the real request, then emit a sensitive cookie."""
        assert scope["headers"] == headers
        assert scope["path"] == "/tenants/t1"
        await send(
            {
                "type": "http.response.start",
                "status": 200,
                "headers": [(b"set-cookie", b"session=response-secret")],
            }
        )
        await send({"type": "http.response.body", "body": b""})

    async def receive() -> dict[str, Any]:
        """Supply the empty request body to the real ASGI wrapper."""
        return {"type": "http.request", "body": b""}

    sent: list[dict[str, Any]] = []

    async def send(message: dict[str, Any]) -> None:
        """Capture the unmodified client response after instrumentation."""
        sent.append(message)

    scope = {
        "type": "http",
        "http_version": "1.1",
        "scheme": "http",
        "method": "GET",
        "path": "/tenants/t1",
        "raw_path": b"/tenants/t1",
        "query_string": b"",
        "headers": headers,
        "server": ("localhost", 80),
        "client": ("203.0.113.9", 123),
        "state": {},
    }
    await otel.instrument_asgi(RequestMetricsMiddleware(downstream))(
        scope, receive, send
    )
    spans = sinks.spans.get_finished_spans()
    assert len(spans) == 1
    attrs = dict(spans[0].attributes or {})
    assert not any(".header." in key for key in attrs)
    assert sent[0]["headers"] == [(b"set-cookie", b"session=response-secret")]
    for secret in (
        "synthetic-secret",
        "203.0.113.9",
        "response-secret",
        "secret_in_header_name",
    ):
        assert secret not in str(attrs)


async def test_initial_span_name_normalizes_method_without_response(
    sinks: Sinks,
) -> None:
    """An app failure before response.start cannot retain an arbitrary method name."""

    async def downstream(scope: Any, receive: Any, send: Any) -> None:
        """Fail before any response reaches request-metrics naming."""
        raise RuntimeError("failed before response")

    async def unused() -> None:
        """No receive or send calls should occur before the deliberate failure."""
        raise AssertionError("unexpected ASGI IO")

    scope = {
        "type": "http",
        "method": "ATTACKER-METHOD",
        "path": "/",
        "headers": [],
        "scheme": "http",
        "server": ("localhost", 80),
    }
    with pytest.raises(RuntimeError, match="failed before response"):
        await otel.instrument_asgi(downstream)(scope, unused, unused)
    spans = sinks.spans.get_finished_spans()
    assert len(spans) == 1
    assert spans[0].name == "OTHER"


def test_metric_labels_are_bounded_enums(sinks: Sinks) -> None:
    """auth_denied reason and upstream kind outside the allowed sets collapse to 'other'."""
    metrics.auth_denied("attacker-" + "x" * 50)
    metrics.record_upstream("https://evil/" + "y" * 50, 0.1, True)
    reasons = {
        dict(p.attributes)["reason"]
        for p in _points(sinks.reader, "nest_hub_auth_denied_total")
    }
    kinds = {
        dict(p.attributes)["kind"]
        for p in _points(sinks.reader, "nest_hub_upstream_duration_seconds")
    }
    assert reasons == {"other"} and kinds == {"other"}


def test_auth_denied_warn_log_is_rate_limited(
    sinks: Sinks, monkeypatch: pytest.MonkeyPatch
) -> None:
    """A denial flood counts every request but logs only a burst at WARN; repeats drop to DEBUG."""
    now = [1000.0]
    monkeypatch.setattr(metrics.time, "monotonic", lambda: now[0])
    metrics._state.deny_windows.clear()
    for _ in range(50):
        metrics.auth_denied("unauthenticated")
    (point,) = _points(sinks.reader, "nest_hub_auth_denied_total")
    assert point.value == 50  # metric is never sampled
    levels = [r.log_record.severity_text for r in sinks.logs.get_finished_logs()]
    assert levels.count("WARNING") == 10 and levels.count("DEBUG") == 40
    now[0] += 61  # new window: warns again
    metrics.auth_denied("unauthenticated")
    levels = [r.log_record.severity_text for r in sinks.logs.get_finished_logs()]
    assert levels.count("WARNING") == 11


def test_stdlib_records_are_sanitized_before_otlp(sinks: Sinks) -> None:
    """Third-party stdlib logs go through the penguin sanitizer; structlog events are not doubled."""
    import structlog

    logging.getLogger("penguin_aaa.thirdparty").warning(
        "verify failed for bob@example.com with Bearer abc.def.ghi password=hunter2",
        extra={"authorization": "Bearer zzz", "note": "ok"},
    )
    try:
        raise ValueError("secret-in-exception-text")
    except ValueError:
        logging.getLogger("hypercorn.error").exception("boom")
    structlog.get_logger().info("once-only", password="p")

    logs = [r.log_record for r in sinks.logs.get_finished_logs()]
    blob = "".join(r.to_json() for r in sinks.logs.get_finished_logs())
    for leaked in (
        "bob@example.com",
        "abc.def.ghi",
        "hunter2",
        "zzz",
        "secret-in-exception-text",
    ):
        assert leaked not in blob, leaked
    assert any(r.body and "[REDACTED]" in str(r.body) for r in logs)
    assert any(r.body and "ValueError" in str(r.body) for r in logs)
    assert (
        dict(next(r for r in logs if "verify failed" in str(r.body)).attributes or {})[
            "note"
        ]
        == "ok"
    )
    assert [r.body for r in logs].count("once-only") == 1  # no stdlib double-emission
    assert "p" not in [dict(r.attributes or {}).get("password") for r in logs]


class _Blocked(SpanExporter):
    """Exporter that blocks until released, to fill the batch queue deterministically."""

    def __init__(self) -> None:
        import threading

        self.gate = threading.Event()
        self.exported: list[str] = []

    def export(self, spans):  # type: ignore[no-untyped-def]
        self.gate.wait(5)
        self.exported += [s.name for s in spans]
        return SpanExportResult.SUCCESS

    def shutdown(self) -> None:
        self.gate.set()


def test_batch_queue_is_bounded_and_drops_oldest() -> None:
    """The SDK batch processor we rely on keeps the NEWEST items when its bounded queue is full."""
    from opentelemetry.sdk.trace import TracerProvider

    exporter = _Blocked()
    provider = TracerProvider()
    processor = BatchSpanProcessor(
        exporter, max_queue_size=3, max_export_batch_size=1, schedule_delay_millis=10
    )
    provider.add_span_processor(processor)
    tracer = provider.get_tracer("t")
    with tracer.start_as_current_span("first"):
        pass
    time.sleep(0.2)  # worker takes "first" and blocks inside export()
    for i in range(10):
        with tracer.start_as_current_span(f"s{i}"):
            pass
    exporter.gate.set()
    provider.force_flush()
    provider.shutdown()
    assert exporter.exported[0] == "first"
    assert exporter.exported[1:] == [
        "s7",
        "s8",
        "s9",
    ]  # oldest (s0..s6) dropped, newest kept


@pytest.mark.parametrize("protocol", ["grpc", "http/protobuf"])
def test_shutdown_is_bounded_against_dead_collector(
    monkeypatch: pytest.MonkeyPatch, protocol: str
) -> None:
    """regression: SDK shutdown against a dead OTLP collector blocked ~30s per provider."""
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9")
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_PROTOCOL", protocol)
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_TIMEOUT", "500")
    monkeypatch.setenv("OTEL_METRIC_EXPORT_INTERVAL", "100")
    monkeypatch.setenv("OTEL_BSP_SCHEDULE_DELAY", "50")
    monkeypatch.setenv("OTEL_BLRP_SCHEDULE_DELAY", "50")
    otel.reset()
    handles = configure_otel()
    try:
        for _ in range(20):
            metrics.record_request("GET", "/x", 200, 0.1)
            with otel.get_tracer().start_as_current_span("s"):
                pass
            logging.getLogger("t").warning("w")
        time.sleep(0.5)  # exporters are now mid-retry against the dead endpoint
        start = time.perf_counter()
        otel.shutdown(handles, timeout_millis=500)
        assert time.perf_counter() - start < 1.5
    finally:
        otel.reset()

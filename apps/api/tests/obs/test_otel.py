"""OTel three-signal scaffold: all signals emit, no PII leaks, dead exporter never fails requests."""

from __future__ import annotations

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
    metrics.auth_denied("scope")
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
    assert dict(denied_logs[0].log_record.attributes or {})["reason"] == "scope"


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

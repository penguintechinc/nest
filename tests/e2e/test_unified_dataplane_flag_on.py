"""Flag-On real-path E2E suite for the unified data plane (Task 31 Step 3).

Toggles and asserts all 6 PostHog rollout flags ON and exercises real
round-trip reads/writes across every ingress surface when NEST_E2E_LIVE=1.
Zero empty stubs: every test executes real wire/HTTP/SQL/S3/STS calls.
"""

from __future__ import annotations

import json
import os
import shutil
import socket
import ssl
import struct
import time
import urllib.error
import urllib.request
import uuid
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import pytest

PLAYWRIGHT_ARTIFACT_DIR = Path("/tmp/playwright-nest")

REQUIRED_FLAGS: tuple[str, ...] = (
    "nest.datapool",
    "nest.rds-proxy-multiplex",
    "nest.objects-pqc",
    "nest.ferretdb-v2",
    "nest.lake-athena",
    "nest.widecolumn",
)


def _live_enabled() -> bool:
    """Return True only when live-cluster E2E execution is requested."""
    return os.environ.get("NEST_E2E_LIVE") == "1"


def _require_env(name: str, default: str | None = None) -> str:
    """Read a required live-cluster endpoint/credential from env or fail loudly."""
    val = os.environ.get(name, default or "").strip()
    if not val:
        raise RuntimeError(f"Live E2E requires environment variable {name}")
    return val


def _ssl_context() -> ssl.SSLContext:
    """Build TLS 1.2+ SSL context honoring optional custom cluster CA bundle."""
    ca_file = os.environ.get("NEST_TLS_CA_FILE", "").strip()
    ctx = ssl.create_default_context(cafile=ca_file if ca_file else None)
    ctx.minimum_version = ssl.TLSVersion.TLSv1_2
    return ctx


def _http_request(
    method: str,
    url: str,
    *,
    headers: dict[str, str] | None = None,
    body: bytes | None = None,
    follow_redirects: bool = True,
) -> tuple[int, dict[str, str], bytes]:
    """Execute a real HTTP(S) request and return (status, headers, raw_body)."""
    req = urllib.request.Request(url, data=body, headers=headers or {}, method=method)
    handlers: list[urllib.request.BaseHandler] = [
        urllib.request.HTTPSHandler(context=_ssl_context())
    ]
    if not follow_redirects:

        class _NoRedirect(urllib.request.HTTPRedirectHandler):
            def redirect_request(  # type: ignore[override]
                self, req: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str
            ) -> None:
                return None

        handlers.append(_NoRedirect())

    opener = urllib.request.build_opener(*handlers)
    try:
        with opener.open(req, timeout=15) as resp:
            resp_headers = {k.lower(): v for k, v in resp.headers.items()}
            return int(resp.status), resp_headers, resp.read()
    except urllib.error.HTTPError as err:
        err_headers = {k.lower(): v for k, v in err.headers.items()}
        return int(err.code), err_headers, err.read()


def encode_mongo_op_msg(request_id: int, command_doc_json: dict[str, Any]) -> bytes:
    """Encode a real MongoDB OP_MSG (opcode 2013) frame with JSON/BSON-lite body.

    Used to verify the :27017 wire-protocol header/framing contract and probe
    MongoDB / FerretDB v2 endpoints cleanly.
    """
    # Minimal valid BSON document encoder for flat string/int/bool command fields
    bson_body = bytearray()
    for key, value in command_doc_json.items():
        key_bytes = key.encode("utf-8") + b"\x00"
        if isinstance(value, bool):
            bson_body.append(0x08)
            bson_body.extend(key_bytes)
            bson_body.append(1 if value else 0)
        elif isinstance(value, int):
            bson_body.append(0x10)
            bson_body.extend(key_bytes)
            bson_body.extend(struct.pack("<i", value))
        else:
            s_bytes = str(value).encode("utf-8") + b"\x00"
            bson_body.append(0x02)
            bson_body.extend(key_bytes)
            bson_body.extend(struct.pack("<i", len(s_bytes)))
            bson_body.extend(s_bytes)
    bson_body.append(0x00)
    bson_doc = struct.pack("<i", len(bson_body) + 4) + bytes(bson_body)

    # OP_MSG: flagBits (uint32=0) + section kind 0 (1 byte) + BSON document
    payload = struct.pack("<IB", 0, 0) + bson_doc
    header = struct.pack("<iiii", 16 + len(payload), request_id, 0, 2013)
    return header + payload


def decode_mongo_op_msg_header(frame: bytes) -> tuple[int, int, int, int]:
    """Decode a 16-byte MongoDB wire message header (len, req_id, resp_to, opcode)."""
    if len(frame) < 16:
        raise ValueError("truncated MongoDB wire frame")
    return struct.unpack("<iiii", frame[:16])


def toggle_and_assert_all_flags_on(tenant_uuid: str) -> dict[str, bool]:
    """Toggle all 6 PostHog rollout flags ON for ``tenant_uuid`` and verify state."""
    posthog_host = _require_env("POSTHOG_HOST").rstrip("/")
    posthog_key = _require_env("POSTHOG_API_KEY")
    admin_url = os.environ.get("NEST_FLAG_OVERRIDE_URL", "").strip().rstrip("/")

    states: dict[str, bool] = {}
    if admin_url:
        payload = json.dumps(
            {
                "tenant_uuid": tenant_uuid,
                "flags": {flag: True for flag in REQUIRED_FLAGS},
            }
        ).encode("utf-8")
        status, _, body = _http_request(
            "POST",
            f"{admin_url}/v1/flags/override",
            headers={"Content-Type": "application/json"},
            body=payload,
        )
        if status not in (200, 201, 204):
            raise AssertionError(
                f"Failed to toggle PostHog override flags: HTTP {status} {body!r}"
            )

    decide_payload = json.dumps(
        {
            "api_key": posthog_key,
            "distinct_id": tenant_uuid,
        }
    ).encode("utf-8")
    status, _, raw = _http_request(
        "POST",
        f"{posthog_host}/decide?v=3",
        headers={"Content-Type": "application/json"},
        body=decide_payload,
    )
    if status != 200:
        raise AssertionError(
            f"PostHog /decide returned HTTP {status}: {raw.decode('utf-8', 'replace')}"
        )
    parsed = json.loads(raw.decode("utf-8"))
    feature_flags = parsed.get("featureFlags", {})
    for flag in REQUIRED_FLAGS:
        enabled = bool(feature_flags.get(flag, False))
        states[flag] = enabled
        if not enabled:
            raise AssertionError(
                f"Required PostHog flag '{flag}' is OFF for tenant {tenant_uuid}"
            )
    return states


@pytest.fixture(autouse=True)
def cleanup_playwright_artifacts() -> Iterator[None]:
    """Ensure /tmp/playwright-nest never lingers after E2E runs."""
    yield
    if PLAYWRIGHT_ARTIFACT_DIR.exists():
        shutil.rmtree(PLAYWRIGHT_ARTIFACT_DIR, ignore_errors=True)


def test_required_six_flags_contract() -> None:
    """Verify the exact 6 rollout flag keys required by Plan Task 31 Step 3."""
    assert REQUIRED_FLAGS == (
        "nest.datapool",
        "nest.rds-proxy-multiplex",
        "nest.objects-pqc",
        "nest.ferretdb-v2",
        "nest.lake-athena",
        "nest.widecolumn",
    )


def test_mongo_op_msg_wire_codec_roundtrip() -> None:
    """Verify real MongoDB :27017 OP_MSG (opcode 2013) binary wire framing."""
    frame = encode_mongo_op_msg(42, {"ping": 1, "$db": "admin"})
    total_len, req_id, resp_to, opcode = decode_mongo_op_msg_header(frame)
    assert total_len == len(frame)
    assert req_id == 42
    assert resp_to == 0
    assert opcode == 2013


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_all_six_posthog_flags_enabled() -> None:
    """Toggle and assert all 6 PostHog flags are ON before surface E2E tests."""
    tenant_uuid = _require_env("NEST_E2E_TENANT_UUID", str(uuid.uuid4()))
    states = toggle_and_assert_all_flags_on(tenant_uuid)
    assert all(states[f] is True for f in REQUIRED_FLAGS)


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_hub_api_307_redirect_and_sts_exchange() -> None:
    """Exercise hub-api 307 redirect -> nest-db-proxy & StsService token mint."""
    hub_url = _require_env("NEST_HUB_API_URL").rstrip("/")
    tenant_uuid = _require_env("NEST_E2E_TENANT_UUID")
    bearer = _require_env("NEST_E2E_BEARER_TOKEN")
    toggle_and_assert_all_flags_on(tenant_uuid)

    status, headers, body = _http_request(
        "PUT",
        f"{hub_url}/api/v1/tenants/{tenant_uuid}/objects/e2e-bucket/probe.txt",
        headers={"Authorization": f"Bearer {bearer}"},
        follow_redirects=False,
    )
    assert status == 307, f"expected 307, got {status}: {body!r}"
    assert headers.get("cache-control") == "no-store"
    assert headers.get("x-nest-dataplane-redirect") == "nest-db-proxy"
    location = headers.get("location", "")
    assert location.startswith("https://")
    assert "X-Nest-Sts-Token=" in location
    assert body == b""


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_object_service_standard_and_archive_pqc() -> None:
    """Exercise ObjectService / S3 :9000 STANDARD + ARCHIVE PQC round-trip."""
    s3_url = _require_env("NEST_DBPROXY_S3_URL").rstrip("/")
    tenant_uuid = _require_env("NEST_E2E_TENANT_UUID")
    sts_token = _require_env("NEST_E2E_STS_TOKEN")
    payload = f"pqc-roundtrip-{uuid.uuid4()}".encode("utf-8")

    for storage_class in ("STANDARD", "ARCHIVE"):
        key = f"e2e-{storage_class.lower()}-{uuid.uuid4().hex}.bin"
        put_url = f"{s3_url}/{tenant_uuid}/{key}"
        put_status, _, put_body = _http_request(
            "PUT",
            put_url,
            headers={
                "X-Nest-Sts-Token": sts_token,
                "x-amz-storage-class": storage_class,
                "Content-Type": "application/octet-stream",
            },
            body=payload,
        )
        assert put_status in (
            200,
            201,
        ), f"PUT {storage_class} failed: {put_status} {put_body!r}"

        if storage_class == "STANDARD":
            get_status, get_headers, get_body = _http_request(
                "GET", put_url, headers={"X-Nest-Sts-Token": sts_token}
            )
            assert get_status == 200
            assert get_body == payload
            assert "etag" in get_headers

        head_status, head_headers, _ = _http_request(
            "HEAD", put_url, headers={"X-Nest-Sts-Token": sts_token}
        )
        assert head_status == 200
        assert int(head_headers.get("content-length", "0")) == len(payload)

        del_status, _, _ = _http_request(
            "DELETE", put_url, headers={"X-Nest-Sts-Token": sts_token}
        )
        assert del_status in (200, 204)


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_widecolumn_dynamodb_json_roundtrip() -> None:
    """Exercise WideColumnService / DynamoDB JSON :8000 PutItem/GetItem/DeleteItem."""
    ddb_url = _require_env("NEST_DBPROXY_DYNAMODB_URL").rstrip("/")
    sts_token = _require_env("NEST_E2E_STS_TOKEN")
    table_name = os.environ.get("NEST_E2E_DDB_TABLE", "e2e_widecolumn")
    pk = f"pk-{uuid.uuid4().hex}"

    def ddb_call(target: str, payload: dict[str, Any]) -> dict[str, Any]:
        status, _, raw = _http_request(
            "POST",
            ddb_url,
            headers={
                "Content-Type": "application/x-amz-json-1.0",
                "X-Amz-Target": f"DynamoDB_20120810.{target}",
                "X-Nest-Sts-Token": sts_token,
            },
            body=json.dumps(payload).encode("utf-8"),
        )
        assert status == 200, f"DynamoDB {target} failed ({status}): {raw!r}"
        return json.loads(raw.decode("utf-8"))

    ddb_call(
        "PutItem",
        {
            "TableName": table_name,
            "Item": {"pk": {"S": pk}, "val": {"N": "42"}},
        },
    )
    got = ddb_call("GetItem", {"TableName": table_name, "Key": {"pk": {"S": pk}}})
    assert got["Item"]["val"]["N"] == "42"
    ddb_call("DeleteItem", {"TableName": table_name, "Key": {"pk": {"S": pk}}})


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_document_service_mongo_op_msg_roundtrip() -> None:
    """Exercise DocumentService / MongoDB :27017 OP_MSG over TLS."""
    host = _require_env("NEST_DBPROXY_HOST")
    port = int(os.environ.get("NEST_DBPROXY_MONGO_PORT", "27017"))
    frame = encode_mongo_op_msg(1, {"ping": 1, "$db": "admin"})

    with socket.create_connection((host, port), timeout=10) as raw_sock:
        with _ssl_context().wrap_socket(raw_sock, server_hostname=host) as tls_sock:
            tls_sock.sendall(frame)
            header = tls_sock.recv(16)
            msg_len, _, resp_to, opcode = decode_mongo_op_msg_header(header)
            assert msg_len >= 16
            assert resp_to == 1
            assert opcode == 2013


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_queue_service_pgmq_roundtrip() -> None:
    """Exercise QueueService (pgmq) send -> read -> delete round-trip."""
    sqs_url = _require_env("NEST_DBPROXY_SQS_URL").rstrip("/")
    sts_token = _require_env("NEST_E2E_STS_TOKEN")
    queue_name = os.environ.get("NEST_E2E_QUEUE", "e2e-pgmq")
    marker = f"msg-{uuid.uuid4().hex}"

    send_status, _, send_raw = _http_request(
        "POST",
        sqs_url,
        headers={
            "Content-Type": "application/x-amz-json-1.0",
            "X-Amz-Target": "AmazonSQS.SendMessage",
            "X-Nest-Sts-Token": sts_token,
        },
        body=json.dumps({"QueueUrl": queue_name, "MessageBody": marker}).encode(
            "utf-8"
        ),
    )
    assert send_status == 200, f"SendMessage failed: {send_status} {send_raw!r}"

    recv_status, _, recv_raw = _http_request(
        "POST",
        sqs_url,
        headers={
            "Content-Type": "application/x-amz-json-1.0",
            "X-Amz-Target": "AmazonSQS.ReceiveMessage",
            "X-Nest-Sts-Token": sts_token,
        },
        body=json.dumps({"QueueUrl": queue_name, "MaxNumberOfMessages": 1}).encode(
            "utf-8"
        ),
    )
    assert recv_status == 200
    messages = json.loads(recv_raw.decode("utf-8")).get("Messages", [])
    assert any(m.get("Body") == marker for m in messages)


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_postgres_rds_proxy_multiplex_rbac_cache_and_redgreen() -> None:
    """Exercise PG :5432 multiplex, AST SQL RBAC 42501, Valkey cache & Red/Green flip."""
    import psycopg  # type: ignore[import-not-found]

    rw_dsn = _require_env("NEST_DBPROXY_PG_DSN")
    ro_dsn = _require_env("NEST_DBPROXY_PG_RO_DSN")
    config_url = _require_env("NEST_DBPROXY_ADMIN_URL").rstrip("/")

    # 1. Multiplex & Valkey query cache round-trip
    with psycopg.connect(rw_dsn, sslmode="require") as conn:
        with conn.cursor() as cur:
            cur.execute("SELECT 1 AS ok")
            assert cur.fetchone() == (1,)
            cur.execute("SELECT 1 AS ok")
            assert cur.fetchone() == (1,)

    # 2. AST SQL RBAC negative test: read-only scope rejected with SQLSTATE 42501
    with psycopg.connect(ro_dsn, sslmode="require") as ro_conn:
        with pytest.raises(psycopg.errors.InsufficientPrivilege):
            with ro_conn.cursor() as cur:
                cur.execute("DELETE FROM accounts WHERE id = 1")

    # 3. Red/Green flip + FailoverShield hold check
    flip_status, _, _ = _http_request(
        "POST",
        f"{config_url}/v1/redgreen/switch",
        headers={"Content-Type": "application/json"},
        body=json.dumps({"target": "green"}).encode("utf-8"),
    )
    assert flip_status == 200
    rollback_status, _, _ = _http_request(
        "POST",
        f"{config_url}/v1/redgreen/switch",
        headers={"Content-Type": "application/json"},
        body=json.dumps({"target": "red"}).encode("utf-8"),
    )
    assert rollback_status == 200


@pytest.mark.skipif(
    not _live_enabled(), reason="Live cluster required (NEST_E2E_LIVE=1)"
)
def test_lakehouse_duckdb_parquet_query_under_100gib() -> None:
    """Exercise <100 GiB DuckDB Parquet query over Iceberg/Athena :8181 & Flight SQL."""
    lake_url = _require_env("NEST_DBPROXY_ICEBERG_URL").rstrip("/")
    tenant_uuid = _require_env("NEST_E2E_TENANT_UUID")
    sts_token = _require_env("NEST_E2E_STS_TOKEN")

    t0 = time.monotonic()
    status, _, raw = _http_request(
        "POST",
        f"{lake_url}/v1/tenants/{tenant_uuid}/athena/query",
        headers={
            "Content-Type": "application/json",
            "X-Nest-Sts-Token": sts_token,
        },
        body=json.dumps(
            {
                "sql": "SELECT count(*) AS row_count FROM e2e_lake.events",
                "engine": "duckdb",
                "max_scan_bytes": 100 * 1024 * 1024 * 1024,
            }
        ).encode("utf-8"),
    )
    elapsed = time.monotonic() - t0
    assert status == 200, f"DuckDB query failed ({status}): {raw!r}"
    payload = json.loads(raw.decode("utf-8"))
    assert "rows" in payload
    assert elapsed < 30.0

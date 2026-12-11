"""Integration and unit tests for outbound webhook API, store, and emitter."""

from __future__ import annotations

import threading
import uuid
from http.server import BaseHTTPRequestHandler, HTTPServer
from unittest.mock import AsyncMock, patch

import pytest
from webhooks.contract import EventType, ResourceKind
from webhooks.crd_store import (
    MemoryWebhookStore,
    validate_subscription_events,
    validate_subscription_url,
)
from webhooks.emitter import build_dataresource_event, emit_webhook_event

TENANT_UUID = "22222222-2222-4222-8222-222222222222"
OTHER_TENANT_UUID = "99999999-9999-4999-8999-999999999999"
SUB_UUID = "33333333-3333-4333-8333-333333333333"


def _auth_headers(mint_token, tenant: str = TENANT_UUID) -> dict[str, str]:
    token = mint_token(sub=SUB_UUID, tenant=tenant, tier="pro")
    return {"Authorization": f"Bearer {token}"}


@pytest.mark.asyncio
async def test_webhook_gate_blocks_when_flag_off(client, mint_token):
    with patch("handlers.webhooks._flag_or_cached", return_value=False):
        resp = await client.get(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks",
            headers=_auth_headers(mint_token),
        )
        assert resp.status_code == 403
        data = await resp.get_json()
        assert data["code"] == "nest.gate.flag_disabled"


@pytest.mark.asyncio
async def test_webhook_crud_lifecycle(client, mint_token):
    with patch("handlers.webhooks._flag_or_cached", return_value=True):
        # Create
        resp = await client.post(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks",
            headers=_auth_headers(mint_token),
            json={
                "url": "https://hooks.example.com/nest",
                "events": ["database.created", "bucket.created"],
            },
        )
        assert resp.status_code == 201
        created = await resp.get_json()
        assert created["url"] == "https://hooks.example.com/nest"
        assert created["events"] == ["database.created", "bucket.created"]
        assert created["enabled"] is True
        assert created["state"] == "active"
        assert len(created["signingSecret"]) == 64
        wh_id = created["id"]

        # List never leaks signingSecret
        list_resp = await client.get(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks",
            headers=_auth_headers(mint_token),
        )
        assert list_resp.status_code == 200
        listed = await list_resp.get_json()
        assert listed["meta"]["count"] == 1
        assert "signingSecret" not in listed["items"][0]

        # Get
        get_resp = await client.get(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks/{wh_id}",
            headers=_auth_headers(mint_token),
        )
        assert get_resp.status_code == 200
        assert "signingSecret" not in (await get_resp.get_json())

        # Cross-tenant isolation
        other_resp = await client.get(
            f"/api/v1/tenants/{OTHER_TENANT_UUID}/webhooks/{wh_id}",
            headers=_auth_headers(mint_token, OTHER_TENANT_UUID),
        )
        assert other_resp.status_code == 404

        # Patch
        patch_resp = await client.patch(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks/{wh_id}",
            headers=_auth_headers(mint_token),
            json={"enabled": False, "events": ["database.deleted"]},
        )
        assert patch_resp.status_code == 200
        patched = await patch_resp.get_json()
        assert patched["enabled"] is False
        assert patched["events"] == ["database.deleted"]

        # Test ping
        with patch(
            "handlers.webhooks.emit_webhook_event", new_callable=AsyncMock
        ) as mock_emit:
            test_resp = await client.post(
                f"/api/v1/tenants/{TENANT_UUID}/webhooks/{wh_id}/test",
                headers=_auth_headers(mint_token),
            )
            assert test_resp.status_code == 202
            assert (await test_resp.get_json())["dispatched"] is True
            assert mock_emit.called

        # Delete
        del_resp = await client.delete(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks/{wh_id}",
            headers=_auth_headers(mint_token),
        )
        assert del_resp.status_code == 204

        missing_resp = await client.get(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks/{wh_id}",
            headers=_auth_headers(mint_token),
        )
        assert missing_resp.status_code == 404


@pytest.mark.asyncio
async def test_create_webhook_validation_errors(client, mint_token):
    with patch("handlers.webhooks._flag_or_cached", return_value=True):
        # HTTP rejected by default
        resp = await client.post(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks",
            headers=_auth_headers(mint_token),
            json={"url": "http://hooks.example.com/wh", "events": ["database.created"]},
        )
        assert resp.status_code == 400

        # Unsupported event rejected
        resp2 = await client.post(
            f"/api/v1/tenants/{TENANT_UUID}/webhooks",
            headers=_auth_headers(mint_token),
            json={"url": "https://hooks.example.com/wh", "events": ["bogus.*"]},
        )
        assert resp2.status_code == 400


def test_url_and_event_validators(monkeypatch):
    with pytest.raises(ValueError):
        validate_subscription_url("http://example.com/wh")
    monkeypatch.setenv("ALLOW_INSECURE_WEBHOOKS", "true")
    assert validate_subscription_url("http://example.com/wh") == "http://example.com/wh"

    assert validate_subscription_events(["database.created", "database.created"]) == [
        "database.created"
    ]
    with pytest.raises(ValueError):
        validate_subscription_events([])


@pytest.mark.asyncio
async def test_memory_webhook_store_reactivation():
    store = MemoryWebhookStore()
    rec, _ = await store.create_subscription(
        TENANT_UUID, "https://hooks.example.com/wh", ["bucket.created"]
    )
    rec.state = "suspended"
    rec.failure_count = 10
    updated = await store.update_subscription(TENANT_UUID, rec.public_id, enabled=True)
    assert updated is not None
    assert updated.state == "active"
    assert updated.failure_count == 0


def test_build_dataresource_event_mapping():
    res_id = str(uuid.uuid4())
    db_ev = build_dataresource_event(
        action="create",
        category="database",
        resource_type="postgresql",
        tenant_id=TENANT_UUID,
        resource_id=res_id,
        actor_id=SUB_UUID,
    )
    assert db_ev is not None
    assert db_ev.event_type == EventType.DATABASE_CREATED
    assert db_ev.resource_kind == ResourceKind.DATABASE

    bucket_ev = build_dataresource_event(
        action="delete",
        category="storage",
        resource_type="object",
        tenant_id=TENANT_UUID,
        resource_id=res_id,
    )
    assert bucket_ev is not None
    assert bucket_ev.event_type == EventType.BUCKET_DELETED
    assert bucket_ev.resource_kind == ResourceKind.BUCKET

    # Non-UUID tenant skips gracefully
    assert (
        build_dataresource_event(
            action="create",
            category="database",
            resource_type="postgresql",
            tenant_id="test-tenant",
            resource_id=res_id,
        )
        is None
    )


@pytest.mark.asyncio
async def test_emit_webhook_event_posts_exact_bytes(monkeypatch):
    received: list[bytes] = []

    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            received.append(self.rfile.read(length))
            self.send_response(202)
            self.end_headers()

        def log_message(self, format, *args):  # noqa: A002
            return

    server = HTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        monkeypatch.setenv(
            "WEBHOOK_DISPATCHER_URL", f"http://127.0.0.1:{server.server_port}"
        )
        ev = build_dataresource_event(
            action="create",
            category="database",
            resource_type="postgresql",
            tenant_id=TENANT_UUID,
            resource_id=str(uuid.uuid4()),
        )
        assert ev is not None
        await emit_webhook_event(ev)
        assert received == [ev.to_bytes()]
    finally:
        server.shutdown()
        server.server_close()

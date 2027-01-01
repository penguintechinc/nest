"""Integration and unit tests for outbound webhook API, store, and emitter."""

from __future__ import annotations

import datetime
import ipaddress
import uuid
from concurrent import futures
from unittest.mock import AsyncMock, patch

import grpc
import pytest
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID
from joserfc import jwe, jwt
from joserfc.jwk import ECKey
from webhooks.contract import EventType, ResourceKind
from webhooks.crd_store import (
    MemoryWebhookStore,
    validate_subscription_events,
    validate_subscription_url,
)
from webhooks.emitter import build_dataresource_event, emit_webhook_event
from webhooks.proto.webhooks.v1 import webhooks_pb2, webhooks_pb2_grpc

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


def _write_test_mtls_and_jwt_keys(tmp_path):
    """Generate self-signed ECC P-256 mTLS cert/key and JWT signing/recipient keys."""
    tls_key = ec.generate_private_key(ec.SECP256R1())
    now = datetime.datetime.now(datetime.timezone.utc)
    subject = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "localhost")])
    cert = (
        x509.CertificateBuilder()
        .subject_name(subject)
        .issuer_name(subject)
        .public_key(tls_key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(minutes=1))
        .not_valid_after(now + datetime.timedelta(hours=1))
        .add_extension(
            x509.SubjectAlternativeName(
                [
                    x509.DNSName("localhost"),
                    x509.IPAddress(ipaddress.IPv6Address("::1")),
                    x509.IPAddress(ipaddress.IPv4Address("127.0.0.1")),
                ]
            ),
            critical=False,
        )
        .sign(tls_key, hashes.SHA256())
    )
    cert_pem = cert.public_bytes(serialization.Encoding.PEM)
    key_pem = tls_key.private_bytes(
        serialization.Encoding.PEM,
        serialization.PrivateFormat.PKCS8,
        serialization.NoEncryption(),
    )
    cert_path = tmp_path / "tls.crt"
    key_path = tmp_path / "tls.key"
    cert_path.write_bytes(cert_pem)
    key_path.write_bytes(key_pem)

    sign_key = ec.generate_private_key(ec.SECP256R1())
    sign_priv_path = tmp_path / "jwt-sign.pem"
    sign_priv_path.write_bytes(
        sign_key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        )
    )
    sign_pub_jwk = ECKey.import_key(
        sign_key.public_key().public_bytes(
            serialization.Encoding.PEM,
            serialization.PublicFormat.SubjectPublicKeyInfo,
        )
    )

    rec_key = ec.generate_private_key(ec.SECP256R1())
    rec_pub_path = tmp_path / "jwt-rec-pub.pem"
    rec_pub_path.write_bytes(
        rec_key.public_key().public_bytes(
            serialization.Encoding.PEM,
            serialization.PublicFormat.SubjectPublicKeyInfo,
        )
    )
    rec_priv_jwk = ECKey.import_key(
        rec_key.private_bytes(
            serialization.Encoding.PEM,
            serialization.PrivateFormat.PKCS8,
            serialization.NoEncryption(),
        )
    )
    return {
        "cert_pem": cert_pem,
        "key_pem": key_pem,
        "cert_path": str(cert_path),
        "key_path": str(key_path),
        "sign_priv_path": str(sign_priv_path),
        "sign_pub_jwk": sign_pub_jwk,
        "rec_pub_path": str(rec_pub_path),
        "rec_priv_jwk": rec_priv_jwk,
    }


@pytest.mark.asyncio
async def test_emit_webhook_event_sends_grpc_mtls_with_nested_jwe(
    monkeypatch, tmp_path
):
    keys = _write_test_mtls_and_jwt_keys(tmp_path)
    received: list[tuple[webhooks_pb2.IngestEventRequest, dict[str, str]]] = []

    class Servicer(webhooks_pb2_grpc.WebhookDispatcherServiceServicer):
        def IngestEvent(self, request, context):
            meta = dict(context.invocation_metadata())
            received.append((request, meta))
            return webhooks_pb2.IngestEventResponse(
                accepted=True, event_id=request.event_id
            )

    server = grpc.server(futures.ThreadPoolExecutor(max_workers=2))
    webhooks_pb2_grpc.add_WebhookDispatcherServiceServicer_to_server(Servicer(), server)
    creds = grpc.ssl_server_credentials(
        [(keys["key_pem"], keys["cert_pem"])],
        root_certificates=keys["cert_pem"],
        require_client_auth=True,
    )
    port = server.add_secure_port("[::1]:0", creds)
    server.start()
    try:
        monkeypatch.setenv("WEBHOOK_DISPATCHER_GRPC_TARGET", f"localhost:{port}")
        monkeypatch.setenv("NEST_GRPC_TLS_CERT", keys["cert_path"])
        monkeypatch.setenv("NEST_GRPC_TLS_KEY", keys["key_path"])
        monkeypatch.setenv("NEST_GRPC_TLS_CLIENT_CA", keys["cert_path"])
        monkeypatch.setenv("NEST_GRPC_JWT_SIGNING_KEY_PATH", keys["sign_priv_path"])
        monkeypatch.setenv(
            "WEBHOOK_DISPATCHER_JWT_RECIPIENT_PUBLIC_KEY_PATH", keys["rec_pub_path"]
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

        assert len(received) == 1
        req, meta = received[0]
        assert req.api_version == "v1"
        assert req.payload == ev.to_bytes()
        assert req.event_id == str(ev.event_id)
        assert req.tenant_id == TENANT_UUID
        assert meta["x-nest-tenant"] == TENANT_UUID
        bearer = meta["authorization"].removeprefix("Bearer ")
        assert bearer.count(".") == 4
        unwrapped = jwe.decrypt_compact(bearer, keys["rec_priv_jwk"]).plaintext.decode(
            "utf-8"
        )
        decoded = jwt.decode(unwrapped, keys["sign_pub_jwk"])
        assert decoded.claims["tenant"] == TENANT_UUID
        assert decoded.claims["scope"] == "webhooks:write"
        assert decoded.claims["aud"] == "svc-webhooks"
    finally:
        server.stop(grace=0)

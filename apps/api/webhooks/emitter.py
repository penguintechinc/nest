"""Async fire-and-forget gRPC emitter for WH-01 WebhookEvents to svc-webhooks."""

from __future__ import annotations

import asyncio
import logging
import os
from datetime import datetime, timezone
from pathlib import Path
from uuid import UUID, uuid4

import grpc

from .contract import EventType, ResourceKind, WebhookEvent
from .grpc_auth import issue_machine_jwt, load_ec_key_pem
from .proto.webhooks.v1 import webhooks_pb2, webhooks_pb2_grpc

logger = logging.getLogger(__name__)

_DEFAULT_DISPATCHER_TARGET = "svc-webhooks.nest.svc.cluster.local:8088"
_DEFAULT_ISSUER = "spiffe://penguintech.io/alpha/hub-api"
_DEFAULT_AUDIENCE = "svc-webhooks"
_DEFAULT_SUBJECT = "hub-api"
_GRPC_TIMEOUT_SECONDS = 5.0

_CATEGORY_EVENT_MAP: dict[tuple[str, str], tuple[EventType, ResourceKind]] = {
    ("database", "create"): (EventType.DATABASE_CREATED, ResourceKind.DATABASE),
    ("database", "delete"): (EventType.DATABASE_DELETED, ResourceKind.DATABASE),
    ("object", "create"): (EventType.BUCKET_CREATED, ResourceKind.BUCKET),
    ("object", "delete"): (EventType.BUCKET_DELETED, ResourceKind.BUCKET),
}


def _parse_uuid_or_none(value: str | None) -> UUID | None:
    if not value:
        return None
    try:
        parsed = UUID(value)
    except (ValueError, AttributeError):
        return None
    return None if parsed.int == 0 else parsed


def build_dataresource_event(
    *,
    action: str,
    category: str,
    resource_type: str,
    tenant_id: str,
    resource_id: str,
    actor_id: str | None = None,
    correlation_id: str | None = None,
) -> WebhookEvent | None:
    """Build a WH-01 WebhookEvent for database or object-bucket DataResource CRUD.

    Returns ``None`` when the resource category/type does not map to a WH-01
    event or when any required identifier is not a valid non-nil UUID.
    """
    key_kind = "object" if resource_type == "object" else category
    mapping = _CATEGORY_EVENT_MAP.get((key_kind, action))
    if mapping is None:
        return None

    tenant_uuid = _parse_uuid_or_none(tenant_id)
    resource_uuid = _parse_uuid_or_none(resource_id)
    if tenant_uuid is None or resource_uuid is None:
        logger.debug(
            "skipping webhook event; non-UUID tenant=%r or resource=%r",
            tenant_id,
            resource_id,
        )
        return None

    event_type, resource_kind = mapping
    return WebhookEvent(
        event_id=uuid4(),
        event_type=event_type,
        resource_kind=resource_kind,
        resource_id=resource_uuid,
        tenant_id=tenant_uuid,
        occurred_at=datetime.now(timezone.utc),
        actor_id=_parse_uuid_or_none(actor_id),
        correlation_id=_parse_uuid_or_none(correlation_id),
    )


def _send_grpc_event(target: str, event: WebhookEvent, payload: bytes) -> None:
    """Send one WH-01 event to svc-webhooks over ECC P-256 mTLS gRPC with JWT auth."""
    cert_path = os.environ.get("NEST_GRPC_TLS_CERT", "")
    key_path = os.environ.get("NEST_GRPC_TLS_KEY", "")
    ca_path = os.environ.get("NEST_GRPC_TLS_CLIENT_CA", "")
    jwt_key_path = os.environ.get("NEST_GRPC_JWT_SIGNING_KEY_PATH", "")
    if not (cert_path and key_path and ca_path and jwt_key_path):
        logger.warning(
            "webhook gRPC emit skipped; missing TLS or JWT signing key env configuration"
        )
        return

    try:
        creds = grpc.ssl_channel_credentials(
            root_certificates=Path(ca_path).read_bytes(),
            private_key=Path(key_path).read_bytes(),
            certificate_chain=Path(cert_path).read_bytes(),
        )
        signing_key = load_ec_key_pem(jwt_key_path)
        recipient_path = os.environ.get(
            "WEBHOOK_DISPATCHER_JWT_RECIPIENT_PUBLIC_KEY_PATH", ""
        )
        recipient_key = load_ec_key_pem(recipient_path) if recipient_path else None
        token = issue_machine_jwt(
            sub=os.environ.get("NEST_GRPC_JWT_SUBJECT", _DEFAULT_SUBJECT),
            iss=os.environ.get("NEST_GRPC_JWT_ISSUER", _DEFAULT_ISSUER),
            aud=os.environ.get("WEBHOOK_DISPATCHER_JWT_AUDIENCE", _DEFAULT_AUDIENCE),
            tenant=str(event.tenant_id),
            scope="webhooks:write",
            signing_key=signing_key,
            recipient_key=recipient_key,
        )
    except Exception as exc:  # noqa: BLE001
        logger.warning("webhook gRPC credential/token setup failed: %s", exc)
        return

    options: list[tuple[str, str]] = []
    server_name = os.environ.get("WEBHOOK_DISPATCHER_TLS_SERVER_NAME", "")
    if server_name:
        options.append(("grpc.ssl_target_name_override", server_name))

    req = webhooks_pb2.IngestEventRequest(
        api_version="v1",
        payload=payload,
        event_id=str(event.event_id),
        tenant_id=str(event.tenant_id),
    )
    metadata = (
        ("authorization", f"Bearer {token}"),
        ("x-nest-tenant", str(event.tenant_id)),
    )
    try:
        with grpc.secure_channel(target, creds, options=options) as channel:
            stub = webhooks_pb2_grpc.WebhookDispatcherServiceStub(channel)
            resp = stub.IngestEvent(
                req, timeout=_GRPC_TIMEOUT_SECONDS, metadata=metadata
            )
            if not resp.accepted:
                logger.warning("svc-webhooks rejected event %s", event.event_id)
    except grpc.RpcError as exc:
        logger.warning("webhook gRPC emit failed: %s %s", exc.code(), exc.details())
    except Exception as exc:  # noqa: BLE001
        logger.warning("webhook gRPC emit unexpected error: %s", exc)


async def emit_webhook_event(event: WebhookEvent) -> None:
    """Fire-and-forget gRPC IngestEvent call carrying exact WH-01 bytes.

    Never raises — logs WARNING on failure and returns silently.
    Skipped when ``WEBHOOK_DISPATCHER_GRPC_TARGET`` is explicitly set to empty string.
    """
    target = os.environ.get(
        "WEBHOOK_DISPATCHER_GRPC_TARGET", _DEFAULT_DISPATCHER_TARGET
    )
    if not target:
        return

    payload = event.to_bytes()
    try:
        await asyncio.to_thread(_send_grpc_event, target, event, payload)
    except Exception as exc:  # noqa: BLE001
        logger.warning("webhook emit thread error: %s", exc)

"""WebhookSubscription CRUD handlers for apps/api."""

from __future__ import annotations

import asyncio
import uuid
from datetime import datetime, timezone
from uuid import UUID

from gating import _flag_or_cached
from middleware import get_claims, get_tenant
from quart import g, jsonify, request
from webhooks.contract import EventType, ResourceKind, WebhookEvent
from webhooks.crd_store import (
    WebhookStore,
    validate_subscription_events,
    validate_subscription_url,
)
from webhooks.emitter import emit_webhook_event


def _check_webhook_gate(tenant: str):
    """Return a 403 response tuple if the nest.webhooks flag is disabled."""
    if not _flag_or_cached("nest.webhooks", tenant):
        return (
            jsonify(
                {
                    "code": "nest.gate.flag_disabled",
                    "message": "The 'webhooks' module is not enabled in this environment.",
                }
            ),
            403,
        )
    return None


def _parse_tenant_uuid(tenant: str) -> str | None:
    try:
        parsed = UUID(tenant)
    except (ValueError, AttributeError):
        return None
    return None if parsed.int == 0 else str(parsed)


async def list_webhooks(store: WebhookStore):
    """GET /api/v1/tenants/<tenant_id>/webhooks."""
    tenant = get_tenant()
    if denied := _check_webhook_gate(tenant):
        return denied

    subs = await store.list_subscriptions(tenant)
    return jsonify(
        {
            "items": [s.to_dto() for s in subs],
            "meta": {"count": len(subs), "version": 1},
        }
    )


async def create_webhook(store: WebhookStore):
    """POST /api/v1/tenants/<tenant_id>/webhooks."""
    tenant = get_tenant()
    if denied := _check_webhook_gate(tenant):
        return denied

    request_id = getattr(g, "request_id", str(uuid.uuid4()))
    tenant_uuid = _parse_tenant_uuid(tenant)
    if tenant_uuid is None:
        return (
            jsonify(
                {
                    "code": "nest.webhook.invalid",
                    "message": "tenant_id must be a valid non-nil UUID",
                    "requestId": request_id,
                }
            ),
            400,
        )

    body = await request.get_json(silent=True) or {}
    try:
        url = validate_subscription_url(body.get("url", ""))
        events = validate_subscription_events(body.get("events", []))
        enabled = bool(body.get("enabled", True))
    except ValueError as exc:
        return (
            jsonify(
                {
                    "code": "nest.webhook.invalid",
                    "message": str(exc),
                    "requestId": request_id,
                }
            ),
            400,
        )

    rec, signing_secret = await store.create_subscription(
        tenant_uuid, url, events, enabled=enabled
    )
    dto = rec.to_dto()
    # Signing secret is returned once at creation and never stored/returned again.
    dto["signingSecret"] = signing_secret
    return jsonify(dto), 201


async def get_webhook(store: WebhookStore, webhook_id: str):
    """GET /api/v1/tenants/<tenant_id>/webhooks/<webhook_id>."""
    tenant = get_tenant()
    if denied := _check_webhook_gate(tenant):
        return denied

    rec = await store.get_subscription(tenant, webhook_id)
    if rec is None:
        return (
            jsonify(
                {
                    "code": "nest.webhook.not_found",
                    "message": "Webhook subscription not found",
                }
            ),
            404,
        )
    return jsonify(rec.to_dto())


async def update_webhook(store: WebhookStore, webhook_id: str):
    """PATCH /api/v1/tenants/<tenant_id>/webhooks/<webhook_id>."""
    tenant = get_tenant()
    if denied := _check_webhook_gate(tenant):
        return denied

    body = await request.get_json(silent=True) or {}
    try:
        url = validate_subscription_url(body["url"]) if "url" in body else None
        events = (
            validate_subscription_events(body["events"]) if "events" in body else None
        )
        enabled = bool(body["enabled"]) if "enabled" in body else None
    except ValueError as exc:
        return jsonify({"code": "nest.webhook.invalid", "message": str(exc)}), 400

    rec = await store.update_subscription(
        tenant, webhook_id, url=url, events=events, enabled=enabled
    )
    if rec is None:
        return (
            jsonify(
                {
                    "code": "nest.webhook.not_found",
                    "message": "Webhook subscription not found",
                }
            ),
            404,
        )
    return jsonify(rec.to_dto())


async def delete_webhook(store: WebhookStore, webhook_id: str):
    """DELETE /api/v1/tenants/<tenant_id>/webhooks/<webhook_id>."""
    tenant = get_tenant()
    if denied := _check_webhook_gate(tenant):
        return denied

    deleted = await store.delete_subscription(tenant, webhook_id)
    if not deleted:
        return (
            jsonify(
                {
                    "code": "nest.webhook.not_found",
                    "message": "Webhook subscription not found",
                }
            ),
            404,
        )
    return "", 204


async def test_webhook(store: WebhookStore, webhook_id: str):
    """POST /api/v1/tenants/<tenant_id>/webhooks/<webhook_id>/test."""
    tenant = get_tenant()
    if denied := _check_webhook_gate(tenant):
        return denied

    rec = await store.get_subscription(tenant, webhook_id)
    if rec is None:
        return (
            jsonify(
                {
                    "code": "nest.webhook.not_found",
                    "message": "Webhook subscription not found",
                }
            ),
            404,
        )

    tenant_uuid = _parse_tenant_uuid(tenant)
    sub_uuid = _parse_tenant_uuid(rec.public_id) or uuid.uuid4()
    if tenant_uuid is None:
        return (
            jsonify(
                {
                    "code": "nest.webhook.invalid",
                    "message": "tenant_id must be a valid UUID",
                }
            ),
            400,
        )

    claims = get_claims()
    actor_uuid = _parse_tenant_uuid(claims.sub if claims else "")
    event = WebhookEvent(
        event_id=uuid.uuid4(),
        event_type=EventType.BUCKET_READ,
        resource_kind=ResourceKind.BUCKET,
        resource_id=UUID(sub_uuid),
        tenant_id=UUID(tenant_uuid),
        occurred_at=datetime.now(timezone.utc),
        actor_id=UUID(actor_uuid) if actor_uuid else None,
    )
    asyncio.create_task(emit_webhook_event(event))
    return jsonify({"dispatched": True, "eventId": str(event.event_id)}), 202

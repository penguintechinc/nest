"""Async fire-and-forget emitter for WH-01 WebhookEvents to svc-webhooks."""

from __future__ import annotations

import asyncio
import logging
import os
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime, timezone
from uuid import UUID, uuid4

from .contract import EventType, ResourceKind, WebhookEvent

logger = logging.getLogger(__name__)

_DEFAULT_DISPATCHER_URL = "http://svc-webhooks.nest.svc.cluster.local:8088"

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


def _post_event(url: str, payload: bytes) -> None:
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme not in {"http", "https"}:
        logger.warning("webhook emit rejected invalid URL scheme: %s", parsed.scheme)
        return

    req = urllib.request.Request(
        url,
        data=payload,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    try:
        resp = urllib.request.urlopen(req, timeout=5)  # nosec B310
        with resp:
            if resp.status >= 400:
                logger.warning("svc-webhooks returned %s", resp.status)
    except urllib.error.URLError as exc:
        logger.warning("webhook emit failed: %s", exc)
    except Exception as exc:  # noqa: BLE001
        logger.warning("webhook emit unexpected error: %s", exc)


async def emit_webhook_event(event: WebhookEvent) -> None:
    """Fire-and-forget POST of exact WH-01 bytes to svc-webhooks.

    Never raises — logs WARNING on failure and returns silently.
    Skipped when ``WEBHOOK_DISPATCHER_URL`` is explicitly set to empty string.
    """
    url = os.environ.get("WEBHOOK_DISPATCHER_URL", _DEFAULT_DISPATCHER_URL)
    if not url:
        return

    endpoint = url.rstrip("/") + "/api/v1/events"
    payload = event.to_bytes()
    try:
        await asyncio.to_thread(_post_event, endpoint, payload)
    except Exception as exc:  # noqa: BLE001
        logger.warning("webhook emit thread error: %s", exc)

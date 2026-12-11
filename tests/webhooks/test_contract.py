"""Exercise strict serialization and validation on real DTO instances."""

import json
from dataclasses import FrozenInstanceError, replace
from datetime import UTC, datetime, timedelta, timezone
from typing import Any
from uuid import UUID

import pytest

from apps.api.webhooks import EVENT_NAMES, EventType, ResourceKind, WebhookEvent


def test_exact_payload_and_immutability(event: WebhookEvent) -> None:
    """Assert the exact output field set and stable immutable representation.

    Any accidental metadata/PII field addition changes this assertion.
    """
    expected = (
        b'{"actor_id":null,"container_id":null,"correlation_id":null,'
        b'"event_id":"11111111-1111-4111-8111-111111111111",'
        b'"event_name":"user.created","event_type":101,'
        b'"occurred_at":"2026-11-06T12:00:00.000000Z",'
        b'"resource_id":"33333333-3333-4333-8333-333333333333",'
        b'"resource_kind":1,"schema_version":1,'
        b'"tenant_id":"22222222-2222-4222-8222-222222222222"}'
    )
    assert event.to_bytes() == expected
    assert WebhookEvent.from_bytes(expected) == event
    assert not hasattr(event, "__dict__")
    with pytest.raises(FrozenInstanceError):
        setattr(event, "actor_id", event.event_id)
    with pytest.raises(TypeError):
        EVENT_NAMES[EventType.USER_CREATED] = "other"  # type: ignore[index]


@pytest.mark.parametrize("event_type", list(EventType))
def test_catalog_round_trip(event: WebhookEvent, event_type: EventType) -> None:
    """Round trip every supported event and its required resource pairing.

    Optional UUID references remain exact, including object container identity.
    """
    kind = ResourceKind(event_type.value // 100)
    changed = replace(
        event,
        event_type=event_type,
        resource_kind=kind,
        actor_id=event.event_id,
        correlation_id=event.resource_id,
        container_id=event.tenant_id if kind is ResourceKind.OBJECT else None,
    )
    assert WebhookEvent.from_bytes(changed.to_bytes()) == changed
    assert changed.event_name == EVENT_NAMES[event_type]
    assert "overwrite" not in changed.event_name


@pytest.mark.parametrize(
    "changes",
    [
        {"schema_version": True},
        {"schema_version": 2},
        {"event_id": "bad"},
        {"tenant_id": UUID(int=0)},
        {"resource_id": 1},
        {"actor_id": False},
        {"correlation_id": "bad"},
        {"container_id": "bad"},
        {"event_type": 101},
        {"event_type": True},
        {"resource_kind": 1},
        {"resource_kind": True},
        {"resource_kind": ResourceKind.BUCKET},
        {"container_id": UUID(int=1)},
        {"occurred_at": "bad"},
        {"occurred_at": datetime(2026, 1, 1)},
        {"occurred_at": datetime(2026, 1, 1, tzinfo=timezone(timedelta(hours=1)))},
        {"event_type": EventType.OBJECT_CREATED, "resource_kind": ResourceKind.OBJECT},
    ],
)
def test_constructor_rejects_invalid(
    event: WebhookEvent, changes: dict[str, Any]
) -> None:
    """Reject type confusion and semantically incompatible DTO construction.

    Validation runs even when no JSON boundary is involved.
    """
    with pytest.raises(ValueError):
        replace(event, **changes)


@pytest.mark.parametrize(
    "field,value",
    [
        ("schema_version", True),
        ("schema_version", 2),
        ("event_type", True),
        ("event_type", 999),
        ("resource_kind", False),
        ("resource_kind", 999),
        ("event_name", "database.created"),
        ("event_name", None),
        ("occurred_at", 123),
        ("occurred_at", "2026-11-06T12:00:00Z"),
        ("occurred_at", "2026-11-06T13:00:00.000000+01:00"),
        ("occurred_at", "2026-11-06T12:00:00.000000"),
        ("occurred_at", "invalid"),
        ("event_id", 123),
        ("event_id", "11111111111141118111111111111111"),
        ("event_id", "ABCDEFAB-1111-4111-8111-111111111111"),
        ("event_id", "00000000-0000-0000-0000-000000000000"),
        ("actor_id", []),
        ("resource_id", "invalid"),
    ],
)
def test_wire_rejects_invalid(event: WebhookEvent, field: str, value: object) -> None:
    """Reject malformed identities, codes, event names and timestamps.

    The wire parser never silently coerces incoming values.
    """
    payload = json.loads(event.to_bytes())
    payload[field] = value
    with pytest.raises(ValueError):
        WebhookEvent.from_bytes(json.dumps(payload).encode())


@pytest.mark.parametrize(
    "body",
    [
        b"",
        b"x" * 4097,
        b"\xff",
        b"[]",
        b"null",
        b"{}",
        b'{"a":1,"a":2}',
        b'{"a":NaN}',
        b'{"a":Infinity}',
        b"[" * 2000,
        b"{",
        bytearray(b"{}"),
        "{}",
    ],
)
def test_invalid_json(body: Any) -> None:
    """Reject duplicate/nonstandard JSON, invalid UTF-8 and excessive input.

    Deeply nested malformed data is normalized to a validation failure.
    """
    with pytest.raises(ValueError):
        WebhookEvent.from_bytes(body)


def test_unknown_and_missing_fields(event: WebhookEvent) -> None:
    """Unknown detail dictionaries and missing optional fields fail closed.

    Optional UUIDs are represented explicitly as JSON null.
    """
    payload = json.loads(event.to_bytes())
    payload["details"] = {"email": "excluded"}
    with pytest.raises(ValueError):
        WebhookEvent.from_bytes(json.dumps(payload).encode())
    del payload["details"]
    del payload["actor_id"]
    with pytest.raises(ValueError):
        WebhookEvent.from_bytes(json.dumps(payload).encode())


def test_zero_offset_normalized(event: WebhookEvent) -> None:
    """Normalize aware zero-offset datetime instances to the UTC singleton.

    Valid timestamps keep their full microsecond precision.
    """
    changed = replace(
        event,
        occurred_at=datetime(
            2026, 1, 1, microsecond=7, tzinfo=timezone(timedelta(0), "zero")
        ),
    )
    assert changed.occurred_at.tzinfo is UTC
    assert WebhookEvent.from_bytes(changed.to_bytes()) == changed

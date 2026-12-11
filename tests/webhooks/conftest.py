"""Shared concrete UUID fixtures for pure webhook contract tests."""

from datetime import UTC, datetime
from uuid import UUID

import pytest

from apps.api.webhooks import EventType, ResourceKind, WebhookEvent


@pytest.fixture
def event() -> WebhookEvent:
    """Construct a reproducible event without database or framework fixtures.

    Fixed public UUIDs make byte and cryptographic vectors repeatable.
    """
    return WebhookEvent(
        event_id=UUID("11111111-1111-4111-8111-111111111111"),
        tenant_id=UUID("22222222-2222-4222-8222-222222222222"),
        resource_id=UUID("33333333-3333-4333-8333-333333333333"),
        occurred_at=datetime(2026, 11, 6, 12, 0, tzinfo=UTC),
        event_type=EventType.USER_CREATED,
        resource_kind=ResourceKind.USER,
    )

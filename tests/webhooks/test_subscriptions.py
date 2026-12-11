"""Prove explicit read selection and immutable tenant-scoped matching."""

from dataclasses import FrozenInstanceError, replace
from typing import Any
from uuid import UUID

import pytest

from apps.api.webhooks import (
    READ_EVENTS,
    EventType,
    ResourceKind,
    SubscriptionFilter,
    WebhookEvent,
)


def test_defaults_and_cross_tenant(event: WebhookEvent) -> None:
    """Default subscriptions match writes and always reject other tenants.

    Every read event is excluded until selected explicitly.
    """
    subscription = SubscriptionFilter(event.tenant_id)
    assert subscription.matches(event)
    assert not subscription.matches(replace(event, tenant_id=UUID(int=8)))
    for event_type in READ_EVENTS:
        kind = ResourceKind(event_type.value // 100)
        read = replace(
            event,
            event_type=event_type,
            resource_kind=kind,
            container_id=event.resource_id if kind is ResourceKind.OBJECT else None,
        )
        assert not subscription.matches(read)
        explicit = SubscriptionFilter(event.tenant_id, frozenset({event_type}))
        assert explicit.matches(read)
        assert not explicit.matches(replace(read, tenant_id=UUID(int=8)))
    with pytest.raises(ValueError):
        subscription.matches(None)  # type: ignore[arg-type]


def test_filter_snapshots_and_intersection(event: WebhookEvent) -> None:
    """All filters intersect and defensively copy mutable input sets.

    Explicit empty ID sets match nothing; container filters apply to objects.
    """
    events = {EventType.OBJECT_CREATED}
    resources = {event.resource_id}
    containers = {event.tenant_id}
    subscription = SubscriptionFilter(event.tenant_id, events, resources, containers)  # type: ignore[arg-type]
    events.clear()
    resources.clear()
    containers.clear()
    obj = replace(
        event,
        event_type=EventType.OBJECT_CREATED,
        resource_kind=ResourceKind.OBJECT,
        container_id=event.tenant_id,
    )
    assert subscription.matches(obj)
    assert not subscription.matches(replace(obj, resource_id=UUID(int=9)))
    assert not subscription.matches(replace(obj, container_id=UUID(int=9)))
    assert not subscription.matches(event)
    assert not SubscriptionFilter(event.tenant_id, resource_ids=frozenset()).matches(
        event
    )
    assert not SubscriptionFilter(event.tenant_id, container_ids=frozenset()).matches(
        obj
    )
    with pytest.raises(FrozenInstanceError):
        setattr(subscription, "events", frozenset())


@pytest.mark.parametrize(
    "changes",
    [
        {"tenant_id": "invalid"},
        {"events": frozenset()},
        {"events": {True}},
        {"events": {101}},
        {"events": {"*"}},
        {"events": [EventType.USER_CREATED]},
        {"resource_ids": [UUID(int=1)]},
        {"container_ids": {"bad"}},
        {"resource_ids": {UUID(int=value) for value in range(1, 258)}},
    ],
)
def test_invalid_filters(event: WebhookEvent, changes: dict[str, Any]) -> None:
    """Reject wildcard, type confusion and oversized filter collections.

    Only concrete enum selections and bounded public UUID sets are accepted.
    """
    with pytest.raises(ValueError):
        SubscriptionFilter(**({"tenant_id": event.tenant_id} | changes))


def test_filter_size_boundary(event: WebhookEvent) -> None:
    """Accept exactly the documented maximum resource filter cardinality.

    The limit bounds subscription snapshots independently of data volume.
    """
    ids = frozenset(UUID(int=value) for value in range(1, 257))
    assert (
        len(SubscriptionFilter(event.tenant_id, resource_ids=ids).resource_ids or ())
        == 256
    )

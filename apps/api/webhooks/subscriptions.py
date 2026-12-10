"""Bounded immutable subscription filters, independent of delivery runtime."""

from dataclasses import dataclass
from uuid import UUID

from .contract import DEFAULT_EVENTS, EventType, WebhookEvent, require_uuid

MAX_FILTER_IDS = 256


@dataclass(frozen=True, slots=True)
class SubscriptionFilter:
    """Snapshot tenant, event, and optional resource/container selection.

    Omitted ID filters allow all IDs; an explicit empty filter matches none.
    """

    tenant_id: UUID
    events: frozenset[EventType] = DEFAULT_EVENTS
    resource_ids: frozenset[UUID] | None = None
    container_ids: frozenset[UUID] | None = None

    def __post_init__(self) -> None:
        """Copy bounded input sets so caller mutation cannot broaden a filter.

        Strings, wildcard codes, booleans and unbounded iterators are rejected.
        """
        require_uuid(self.tenant_id)
        if type(self.events) not in (set, frozenset) or not 0 < len(self.events) <= len(
            EventType
        ):
            raise ValueError("events must be a bounded nonempty set")
        if any(type(event) is not EventType for event in self.events):
            raise ValueError("events must contain EventType values")
        object.__setattr__(self, "events", frozenset(self.events))
        for name in ("resource_ids", "container_ids"):
            values = getattr(self, name)
            if values is not None:
                if type(values) not in (set, frozenset) or len(values) > MAX_FILTER_IDS:
                    raise ValueError("ID filters must be sets of at most 256 UUIDs")
                for value in values:
                    require_uuid(value)
                object.__setattr__(self, name, frozenset(values))

    def matches(self, event: WebhookEvent) -> bool:
        """Match only validated events in the exact subscription tenant.

        Every populated filter narrows the match using conjunction.
        """
        if type(event) is not WebhookEvent:
            raise ValueError("expected WebhookEvent")
        return (
            event.tenant_id == self.tenant_id
            and event.event_type in self.events
            and (self.resource_ids is None or event.resource_id in self.resource_ids)
            and (self.container_ids is None or event.container_id in self.container_ids)
        )

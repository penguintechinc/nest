"""Immutable, PII-free outbound event contract.

Construction validates shape, never caller authorization or tenant ownership.
"""

import json
from dataclasses import dataclass
from datetime import UTC, datetime
from enum import IntEnum
from types import MappingProxyType
from uuid import UUID

MAX_BODY_BYTES = 4096


class ResourceKind(IntEnum):
    """Stable numeric resource codes used across the webhook boundary.

    Existing values must never be reassigned.
    """

    USER = 1
    DATABASE = 2
    BUCKET = 3
    OBJECT = 4


class EventType(IntEnum):
    """Explicit event catalog; read events always require explicit selection.

    Object metadata updates do not imply content writes or overwrites.
    """

    USER_CREATED = 101
    USER_UPDATED = 102
    USER_DELETED = 103
    USER_READ = 104
    DATABASE_CREATED = 201
    DATABASE_UPDATED = 202
    DATABASE_DELETED = 203
    DATABASE_READ = 204
    BUCKET_CREATED = 301
    BUCKET_UPDATED = 302
    BUCKET_DELETED = 303
    BUCKET_READ = 304
    OBJECT_CREATED = 401
    OBJECT_DELETED = 402
    OBJECT_READ = 403
    OBJECT_METADATA_UPDATED = 404


EVENT_NAMES = MappingProxyType(
    {event: event.name.lower().replace("_", ".", 1) for event in EventType}
)
READ_EVENTS = frozenset(
    {
        EventType.USER_READ,
        EventType.DATABASE_READ,
        EventType.BUCKET_READ,
        EventType.OBJECT_READ,
    }
)
DEFAULT_EVENTS = frozenset(EventType) - READ_EVENTS
_FIELDS = frozenset(
    {
        "schema_version",
        "event_id",
        "event_type",
        "event_name",
        "tenant_id",
        "occurred_at",
        "actor_id",
        "correlation_id",
        "resource_kind",
        "resource_id",
        "container_id",
    }
)


def require_uuid(value: object) -> UUID:
    """Require a concrete non-nil UUID, without coercing strings or integers.

    Public entity identities must be allocated before event construction.
    """
    if type(value) is not UUID or value.int == 0:
        raise ValueError("expected non-nil UUID")
    return value


def _parse_uuid(value: object) -> UUID:
    """Parse canonical UUID text on the JSON boundary.

    Alternate forms are rejected to preserve a single wire representation.
    """
    if type(value) is not str:
        raise ValueError("expected UUID string")
    parsed = require_uuid(UUID(value))
    if str(parsed) != value:
        raise ValueError("UUID must use canonical lowercase form")
    return parsed


def _pairs(pairs: list[tuple[str, object]]) -> dict[str, object]:
    """Reject duplicate JSON keys instead of silently accepting the last value.

    Ambiguous payloads cannot cross the signature verification boundary.
    """
    result: dict[str, object] = {}
    for key, value in pairs:
        if key in result:
            raise ValueError("duplicate JSON field")
        result[key] = value
    return result


def _constant(value: str) -> object:
    """Reject nonstandard JSON constants such as NaN and Infinity.

    These values have no valid interpretation in the event contract.
    """
    raise ValueError("nonstandard JSON constant")


@dataclass(frozen=True, slots=True)
class WebhookEvent:
    """Validated immutable event containing only UUID references and codes.

    Callers must authorize tenant/resource ownership before creating it.
    """

    event_id: UUID
    event_type: EventType
    tenant_id: UUID
    occurred_at: datetime
    resource_kind: ResourceKind
    resource_id: UUID
    actor_id: UUID | None = None
    correlation_id: UUID | None = None
    container_id: UUID | None = None
    schema_version: int = 1

    def __post_init__(self) -> None:
        """Validate all constructor inputs without implicit type conversions.

        Event/resource pairing and object container identity are mandatory.
        """
        if type(self.schema_version) is not int or self.schema_version != 1:
            raise ValueError("unsupported schema_version")
        for value in (self.event_id, self.tenant_id, self.resource_id):
            require_uuid(value)
        for optional_id in (self.actor_id, self.correlation_id, self.container_id):
            if optional_id is not None:
                require_uuid(optional_id)
        if type(self.event_type) is not EventType:
            raise ValueError("expected EventType")
        if type(self.resource_kind) is not ResourceKind:
            raise ValueError("expected ResourceKind")
        if self.event_type.value // 100 != self.resource_kind.value:
            raise ValueError("event/resource kind mismatch")
        if (self.resource_kind is ResourceKind.OBJECT) != (
            self.container_id is not None
        ):
            raise ValueError("container_id is required only for objects")
        if (
            type(self.occurred_at) is not datetime
            or self.occurred_at.tzinfo is None
            or self.occurred_at.utcoffset() != UTC.utcoffset(None)
        ):
            raise ValueError("occurred_at must be an aware UTC datetime")
        object.__setattr__(self, "occurred_at", self.occurred_at.astimezone(UTC))

    @property
    def event_name(self) -> str:
        """Return the stable public event name for subscription adapters.

        The wire payload carries this name and the numeric event_type.
        """
        return EVENT_NAMES[self.event_type]

    def to_bytes(self) -> bytes:
        """Serialize deterministic compact UTF-8 JSON with explicit nulls.

        Signatures bind these exact immutable bytes, not reserialized JSON.
        """
        payload: dict[str, object] = {
            "schema_version": self.schema_version,
            "event_id": str(self.event_id),
            "event_type": self.event_type.value,
            "event_name": self.event_name,
            "tenant_id": str(self.tenant_id),
            "occurred_at": self.occurred_at.isoformat(timespec="microseconds").replace(
                "+00:00", "Z"
            ),
            "resource_kind": self.resource_kind.value,
            "resource_id": str(self.resource_id),
            "actor_id": str(self.actor_id) if self.actor_id else None,
            "correlation_id": str(self.correlation_id) if self.correlation_id else None,
            "container_id": str(self.container_id) if self.container_id else None,
        }
        return json.dumps(
            payload,
            sort_keys=True,
            separators=(",", ":"),
            ensure_ascii=False,
            allow_nan=False,
        ).encode("utf-8", "strict")

    @classmethod
    def from_bytes(cls, body: bytes) -> "WebhookEvent":
        """Parse bounded strict UTF-8 JSON and reject unknown or missing fields.

        UUIDs and timestamps use the canonical serialization representation.
        """
        if type(body) is not bytes or not 0 < len(body) <= MAX_BODY_BYTES:
            raise ValueError("body must be bytes of length 1..4096")
        try:
            data = json.loads(
                body.decode("utf-8", "strict"),
                object_pairs_hook=_pairs,
                parse_constant=_constant,
            )
            if type(data) is not dict or data.keys() != _FIELDS:
                raise ValueError("unexpected event fields")
            for field in ("schema_version", "event_type", "resource_kind"):
                if type(data[field]) is not int:
                    raise ValueError("expected integer code")
            event_type = EventType(data["event_type"])
            if data["event_name"] != EVENT_NAMES[event_type]:
                raise ValueError("event_name does not match event_type")
            time_text = data["occurred_at"]
            if type(time_text) is not str:
                raise ValueError("expected UTC timestamp string")
            occurred_at = datetime.fromisoformat(time_text)
            if (
                occurred_at.isoformat(timespec="microseconds").replace("+00:00", "Z")
                != time_text
            ):
                raise ValueError("expected canonical UTC timestamp")
            return cls(
                event_id=_parse_uuid(data["event_id"]),
                event_type=event_type,
                tenant_id=_parse_uuid(data["tenant_id"]),
                occurred_at=occurred_at,
                resource_kind=ResourceKind(data["resource_kind"]),
                resource_id=_parse_uuid(data["resource_id"]),
                actor_id=_parse_uuid(data["actor_id"])
                if data["actor_id"] is not None
                else None,
                correlation_id=_parse_uuid(data["correlation_id"])
                if data["correlation_id"] is not None
                else None,
                container_id=_parse_uuid(data["container_id"])
                if data["container_id"] is not None
                else None,
                schema_version=data["schema_version"],
            )
        except (UnicodeError, TypeError, OverflowError, RecursionError) as exc:
            raise ValueError("invalid event JSON") from exc

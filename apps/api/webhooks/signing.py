"""Exact-byte HMAC authentication with strict headers and bounded freshness."""

import hashlib
import hmac
import re
from dataclasses import dataclass, field
from uuid import UUID

from .contract import WebhookEvent

_HEADER = re.compile(
    r"v1,t=(0|[1-9][0-9]{0,18}),id=([0-9a-f-]{36}),h=([0-9a-f]{64})", re.ASCII
)
MAX_ACTIVE_KEYS = 4
MAX_WINDOW_SECONDS = 3600


def _integer(value: int, maximum: int) -> None:
    """Reject booleans, negative times and values outside the protocol bounds.

    Freshness checks never coerce floats or platform timestamps.
    """
    if type(value) is not int or not 0 <= value <= maximum:
        raise ValueError("integer outside supported range")


def _key(key: bytes) -> None:
    """Require immutable HMAC key material with at least 256 bits.

    Key loading and encrypted storage belong to the runtime integration.
    """
    if type(key) is not bytes or not 32 <= len(key) <= 4096:
        raise ValueError("key must contain 32..4096 bytes")


def _digest(body: bytes, timestamp: int, event_id: UUID, key: bytes) -> str:
    """Authenticate timestamp, canonical event ID and exact payload bytes.

    Period separators delimit the fixed-format prefix unambiguously.
    """
    message = f"{timestamp}.{event_id}.".encode("ascii") + body
    return hmac.new(key, message, hashlib.sha256).hexdigest()


def sign(body: bytes, *, timestamp: int, key: bytes) -> str:
    """Validate the body and produce a versioned signature header.

    The header event ID always comes from the validated signed payload.
    """
    _integer(timestamp, 2**63 - 1)
    _key(key)
    event = WebhookEvent.from_bytes(body)
    digest = _digest(body, timestamp, event.event_id, key)
    return f"v1,t={timestamp},id={event.event_id},h={digest}"


@dataclass(frozen=True, slots=True)
class SignatureVerifier:
    """Validate against a bounded snapshot of active rotation keys.

    Verification returns a validated event only after HMAC and freshness pass.
    """

    keys: tuple[bytes, ...] = field(repr=False)
    max_age_seconds: int = 300
    max_future_seconds: int = 30

    def __post_init__(self) -> None:
        """Validate all keys and freshness policy before accepting traffic.

        All active keys are checked on each request without early success exit.
        """
        if type(self.keys) is not tuple or not 1 <= len(self.keys) <= MAX_ACTIVE_KEYS:
            raise ValueError("expected tuple of 1..4 active keys")
        for key in self.keys:
            _key(key)
        if len(set(self.keys)) != len(self.keys):
            raise ValueError("duplicate active keys")
        _integer(self.max_age_seconds, MAX_WINDOW_SECONDS)
        _integer(self.max_future_seconds, MAX_WINDOW_SECONDS)

    def verify(self, body: bytes, header: str, *, now: int) -> WebhookEvent:
        """Reject malformed, stale, future or tampered requests with ValueError.

        Callers must deduplicate verified event IDs to prevent in-window replay.
        """
        _integer(now, 2**63 - 1)
        if type(header) is not str or len(header) > 160:
            raise ValueError("invalid signature header")
        match = _HEADER.fullmatch(header)
        if match is None:
            raise ValueError("unsupported or malformed signature header")
        timestamp_text, id_text, expected = match.groups()
        timestamp = int(timestamp_text)
        _integer(timestamp, 2**63 - 1)
        if not now - self.max_age_seconds <= timestamp <= now + self.max_future_seconds:
            raise ValueError("signature outside freshness window")
        event = WebhookEvent.from_bytes(body)
        if str(event.event_id) != id_text:
            raise ValueError("signature event ID does not match body")
        valid = False
        for key in self.keys:
            valid |= hmac.compare_digest(
                _digest(body, timestamp, event.event_id, key), expected
            )
        if not valid:
            raise ValueError("signature mismatch")
        return event

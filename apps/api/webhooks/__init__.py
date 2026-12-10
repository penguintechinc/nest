"""Portable outbound webhook contract, matching and signing primitives.

No HTTP routing, persistence, authorization or delivery is installed by import.
"""

from .contract import (
    DEFAULT_EVENTS,
    EVENT_NAMES,
    READ_EVENTS,
    EventType,
    ResourceKind,
    WebhookEvent,
)
from .signing import SignatureVerifier, sign
from .subscriptions import SubscriptionFilter

__all__ = [
    "DEFAULT_EVENTS",
    "EVENT_NAMES",
    "READ_EVENTS",
    "EventType",
    "ResourceKind",
    "WebhookEvent",
    "SignatureVerifier",
    "SubscriptionFilter",
    "sign",
]

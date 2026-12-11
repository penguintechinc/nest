"""Exercise real HMAC bytes, rotation, strict headers and time boundaries."""

import hashlib
import hmac
import json
from dataclasses import replace
from typing import Any
from uuid import UUID

import pytest

from apps.api.webhooks import SignatureVerifier, WebhookEvent, sign

KEY = bytes(range(32))  # Public test-vector material, never a production secret.
TIME = 1793966400


def test_fixed_vector(event: WebhookEvent) -> None:
    """Verify a reproducible SHA256 vector and exact signed message framing.

    Independent stdlib HMAC computation checks the exposed protocol formula.
    """
    body = event.to_bytes()
    header = sign(body, timestamp=TIME, key=KEY)
    expected = hmac.new(
        KEY,
        str(TIME).encode() + b"." + str(event.event_id).encode() + b"." + body,
        hashlib.sha256,
    ).hexdigest()
    assert (
        expected == "7de7cf4ab18b713a7c9c75f36722a726f42d26f3cf8ec431c6198b04febd1019"
    )
    assert header == f"v1,t={TIME},id={event.event_id},h={expected}"
    assert SignatureVerifier((KEY,)).verify(body, header, now=TIME) == event


@pytest.mark.parametrize(
    "offset,valid", [(-301, False), (-300, True), (0, True), (30, True), (31, False)]
)
def test_freshness_boundaries(event: WebhookEvent, offset: int, valid: bool) -> None:
    """Accept inclusive configured past/future boundaries and reject outside.

    A repeated valid request remains valid until durable receiver deduplication.
    """
    body = event.to_bytes()
    header = sign(body, timestamp=TIME + offset, key=KEY)
    verifier = SignatureVerifier((KEY,))
    if valid:
        assert verifier.verify(body, header, now=TIME) == event
        assert verifier.verify(body, header, now=TIME) == event
    else:
        with pytest.raises(ValueError, match="freshness"):
            verifier.verify(body, header, now=TIME)


def test_tampering_and_rotation(event: WebhookEvent) -> None:
    """Authenticate exact whitespace, body identity, timestamp and key material.

    Both old and new active rotation keys verify; retired keys do not.
    """
    body = event.to_bytes()
    header = sign(body, timestamp=TIME, key=KEY)
    changed = replace(event, event_id=UUID(int=42)).to_bytes()
    verifier = SignatureVerifier((b"r" * 32, KEY))
    assert verifier.verify(body, header, now=TIME) == event
    assert (
        verifier.verify(body, sign(body, timestamp=TIME, key=b"r" * 32), now=TIME)
        == event
    )
    changed_resource = replace(event, resource_id=UUID(int=42)).to_bytes()
    for candidate_body, candidate_header in [
        (body + b" ", header),
        (changed, header),
        (changed_resource, header),
        (body, header.replace(str(TIME), str(TIME + 1))),
        (body, header[:-1] + ("1" if header[-1] == "0" else "0")),
        (b"x" * 4097, header),
        (b"\xff", header),
    ]:
        with pytest.raises(ValueError):
            verifier.verify(candidate_body, candidate_header, now=TIME)
    with pytest.raises(ValueError, match="mismatch"):
        SignatureVerifier((b"r" * 32,)).verify(body, header, now=TIME)
    payload = json.loads(body)
    payload["event_id"] = str(UUID(int=42))
    with pytest.raises(ValueError, match="event ID"):
        verifier.verify(json.dumps(payload).encode(), header, now=TIME)


@pytest.mark.parametrize(
    "header",
    [None, "", "x" * 161, "v2,t=1,id=x,h=x", "v1,t=01,id=x,h=x", "v1,t=-1,id=x,h=x"],
)
def test_invalid_header(event: WebhookEvent, header: Any) -> None:
    """Reject unsupported versions and malformed headers before cryptography.

    Header parsing has a small fixed maximum input size.
    """
    with pytest.raises(ValueError):
        SignatureVerifier((KEY,)).verify(event.to_bytes(), header, now=TIME)


@pytest.mark.parametrize(
    "mutation",
    [
        lambda h: h + ",h=" + "0" * 64,
        lambda h: " " + h,
        lambda h: h + "\n",
        lambda h: h.replace("v1", "v2"),
        lambda h: h.replace("t=", "t=0"),
        lambda h: h.replace("h=", "h=A"),
        lambda h: h.replace(str(TIME), str(2**63)),
    ],
)
def test_strict_header_syntax(event: WebhookEvent, mutation: Any) -> None:
    """Reject duplicate components, whitespace, noncanonical digits and overflow.

    A valid signature does not make an ambiguous header acceptable.
    """
    header = sign(event.to_bytes(), timestamp=TIME, key=KEY)
    with pytest.raises(ValueError):
        SignatureVerifier((KEY,)).verify(event.to_bytes(), mutation(header), now=TIME)


@pytest.mark.parametrize("key", [b"", b"a" * 31, b"a" * 4097, "a" * 32, bytearray(32)])
def test_invalid_keys(event: WebhookEvent, key: Any) -> None:
    """Signing and verification reject weak or mutable key input.

    The same policy applies across both sides of the boundary.
    """
    with pytest.raises(ValueError):
        sign(event.to_bytes(), timestamp=TIME, key=key)
    with pytest.raises(ValueError):
        SignatureVerifier((key,))


@pytest.mark.parametrize("value", [True, -1, 1.0, "1", 2**63])
def test_invalid_times(event: WebhookEvent, value: Any) -> None:
    """Reject noninteger and overflowing time values consistently.

    Booleans are not valid timestamps despite Python integer inheritance.
    """
    with pytest.raises(ValueError):
        sign(event.to_bytes(), timestamp=value, key=KEY)
    with pytest.raises(ValueError):
        SignatureVerifier((KEY,)).verify(event.to_bytes(), "", now=value)


@pytest.mark.parametrize(
    "changes",
    [
        {"keys": ()},
        {"keys": [KEY]},
        {"keys": (KEY, KEY)},
        {"keys": tuple(bytes([v]) * 32 for v in range(5))},
        {"max_age_seconds": True},
        {"max_age_seconds": -1},
        {"max_age_seconds": 3601},
        {"max_future_seconds": 1.5},
    ],
)
def test_invalid_verifier_policy(changes: dict[str, Any]) -> None:
    """Reject empty/unbounded keyrings and unsupported freshness policies.

    Misconfiguration fails at verifier construction rather than delivery time.
    """
    with pytest.raises(ValueError):
        SignatureVerifier(**({"keys": (KEY,)} | changes))


def test_time_extremes_and_zero_window(event: WebhookEvent) -> None:
    """Exercise zero and maximum supported integer timestamp boundaries.

    Zero tolerance requires exact equality with the caller supplied clock.
    """
    verifier = SignatureVerifier((KEY,), max_age_seconds=0, max_future_seconds=0)
    for timestamp in (0, 2**63 - 1):
        header = sign(event.to_bytes(), timestamp=timestamp, key=KEY)
        assert verifier.verify(event.to_bytes(), header, now=timestamp) == event


def test_verifier_representation_excludes_secrets() -> None:
    """Keep key material out of implicit string/repr logging of configuration.

    Nonsecret freshness policy remains visible for operational diagnostics.
    """
    secret = b"recognizable-private-signing-key-material"
    verifier = SignatureVerifier((secret,))
    assert secret.decode() not in repr(verifier)
    assert secret.decode() not in str(verifier)
    assert "keys=" not in repr(verifier)
    assert "max_age_seconds=300" in repr(verifier)

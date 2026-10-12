"""Shared RS256 test-token minting. One session keypair; imported by conftest and tests."""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
from datetime import datetime, timedelta, timezone
from typing import Any

import jwt
from cryptography.hazmat.backends import default_backend
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric import rsa
from cryptography.hazmat.primitives.asymmetric.rsa import RSAPrivateKey, RSAPublicKey

TEST_KID = "test-key-id"
TEST_ISSUER = "https://nest.penguintech.io"
TEST_AUDIENCE = "nest-api"
TIER_CLAIM = "https://nest.penguintech.io/tier"

_state: dict[str, RSAPrivateKey] = {}


def _generate_test_keypair() -> tuple[RSAPrivateKey, RSAPublicKey]:
    """Return the lazily generated session RSA keypair."""
    if "key" not in _state:
        _state["key"] = rsa.generate_private_key(
            public_exponent=65537, key_size=2048, backend=default_backend()
        )
    return _state["key"], _state["key"].public_key()


def mint_claims(
    sub: str,
    tenant: str | None,
    tier: str,
    scopes: list[str] | None = None,
    **overrides: Any,
) -> dict[str, Any]:
    """Build a valid claim set; ``overrides`` replace/add claims, a None value drops one."""
    now = datetime.now(timezone.utc)
    payload: dict[str, Any] = {
        "sub": sub,
        "scope": " ".join(["nest:*:admin"] if scopes is None else scopes),
        "iss": TEST_ISSUER,
        "aud": TEST_AUDIENCE,
        "iat": int(now.timestamp()),
        "exp": int((now + timedelta(hours=1)).timestamp()),
        TIER_CLAIM: tier,
    }
    if tenant is not None:
        payload["tenant"] = tenant
    payload.update(overrides)
    return {k: v for k, v in payload.items() if v is not None}


def _mint_token(
    sub: str, tenant: str, tier: str, scopes: list[str] | None = None, **overrides: Any
) -> str:
    """Mint a valid RS256 JWT (no "Bearer " prefix) with the required claims."""
    private_key, _ = _generate_test_keypair()
    return jwt.encode(
        mint_claims(sub, tenant, tier, scopes, **overrides),
        private_key,
        algorithm="RS256",
        headers={"kid": TEST_KID},
    )


# Scopes carried by each otherwise-valid token kind; mirrors the Go auth-matrix recorder.
KIND_SCOPES: dict[str, list[str] | None] = {
    "valid": ["*:read", "*:write", "*:admin"],
    "scope_wildcard_read_on_write": ["*:read"],
    "scope_admin_action": ["databases:admin"],
    "scope_cross_resource": ["analytics:write"],
    "missing_scope": None,  # token has no scope claim at all
}
# Token kinds the ASGI auth layer must reject (401) before any route is consulted.
TOKEN_LEVEL_KINDS: frozenset[str] = frozenset(
    {
        "expired", "not_yet_valid", "wrong_iss", "wrong_aud", "bad_signature", "alg_none",
        "alg_hs256", "truncated", "empty_bearer", "no_header", "basic_scheme",
        "missing_tenant",
    }
)  # fmt: skip


def _b64(raw: bytes) -> str:
    """URL-safe base64 without padding."""
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


def _forged_hs256(tenant: str) -> str:
    """HS256 token MACed with the RSA public key bytes (classic alg-confusion attack)."""
    pub = _generate_test_keypair()[1].public_bytes(
        serialization.Encoding.PEM, serialization.PublicFormat.SubjectPublicKeyInfo
    )
    head = _b64(json.dumps({"alg": "HS256", "typ": "JWT", "kid": TEST_KID}).encode())
    body = _b64(json.dumps(mint_claims("u", tenant, "free", ["*:admin"])).encode())
    mac = hmac.new(pub, f"{head}.{body}".encode(), hashlib.sha256).digest()
    return f"{head}.{body}.{_b64(mac)}"


def mint_for_kind(kind: str, tenant: str = "t1") -> dict[str, str]:
    """Return the request headers for auth-matrix ``kind`` (empty dict = no Authorization).

    Every kind other than the one named is a fully valid RS256 token for ``tenant``; this
    mirrors how the Go recorder built its 17 token kinds.
    """
    if kind in KIND_SCOPES:
        return {
            "Authorization": "Bearer "
            + _mint_token(
                "u", tenant, "free", KIND_SCOPES[kind], **_scope_override(kind)
            )
        }
    now = int(datetime.now(timezone.utc).timestamp())
    if kind == "no_header":
        return {}
    if kind == "empty_bearer":
        return {"Authorization": "Bearer "}
    if kind == "basic_scheme":
        return {"Authorization": "Basic " + _b64(b"user:pass")}
    if kind == "expired":
        tok = _mint_token(
            "u", tenant, "free", ["*:admin"], exp=now - 3600, iat=now - 7200
        )
    elif kind == "not_yet_valid":
        tok = _mint_token("u", tenant, "free", ["*:admin"], nbf=now + 3600)
    elif kind == "wrong_iss":
        tok = _mint_token("u", tenant, "free", ["*:admin"], iss="https://evil.example")
    elif kind == "wrong_aud":
        tok = _mint_token("u", tenant, "free", ["*:admin"], aud="someone-else")
    elif kind == "missing_tenant":
        private_key, _ = _generate_test_keypair()
        tok = jwt.encode(
            mint_claims("u", None, "free", ["*:admin"]),
            private_key,
            algorithm="RS256",
            headers={"kid": TEST_KID},
        )
    elif kind == "bad_signature":
        other = rsa.generate_private_key(public_exponent=65537, key_size=2048)
        tok = jwt.encode(
            mint_claims("u", tenant, "free", ["*:admin"]),
            other,
            algorithm="RS256",
            headers={"kid": TEST_KID},
        )
    elif kind == "alg_none":
        tok = jwt.encode(
            mint_claims("u", tenant, "free", ["*:admin"]), key=None, algorithm="none"
        )  # type: ignore[arg-type]
    elif kind == "alg_hs256":
        tok = _forged_hs256(tenant)
    elif kind == "truncated":
        tok = _mint_token("u", tenant, "free", ["*:admin"])[:-40]
    else:
        raise ValueError(f"unknown token kind: {kind!r}")
    return {"Authorization": f"Bearer {tok}"}


def _scope_override(kind: str) -> dict[str, Any]:
    """Drop the scope claim entirely for ``missing_scope`` (None removes a claim)."""
    return {"scope": None} if KIND_SCOPES[kind] is None else {}

"""Inter-service ES256 JWS and nested JWE (sign-then-encrypt) token issuer.

Follows RFC 7519 §11.2 and RFC 8725 §3.4 using ``joserfc`` (>=1.7.4).
"""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any

from joserfc import jwe, jwt
from joserfc.jwk import ECKey

ACCESS_TOKEN_TTL = timedelta(hours=1)


def load_ec_key_pem(path: str) -> ECKey:
    """Load an EC P-256 public or private key from a PEM file."""
    data = Path(path).read_bytes()
    return ECKey.import_key(data)


def issue_machine_jwt(
    *,
    sub: str,
    iss: str,
    aud: str,
    tenant: str,
    scope: str,
    signing_key: ECKey,
    recipient_key: ECKey | None = None,
    teams: list[str] | None = None,
    roles: list[str] | None = None,
    ttl: timedelta = ACCESS_TOKEN_TTL,
) -> str:
    """Issue a signed ES256 machine JWT, optionally wrapped in ECDH-ES+A256KW/A256GCM JWE."""
    now = datetime.now(timezone.utc)
    claims: dict[str, Any] = {
        "sub": sub,
        "iss": iss,
        "aud": aud,
        "iat": int(now.timestamp()),
        "exp": int((now + ttl).timestamp()),
        "scope": scope,
        "tenant": tenant,
        "teams": teams if teams is not None else [],
        "roles": roles if roles is not None else ["service"],
    }
    signed = jwt.encode({"alg": "ES256", "typ": "JWT"}, claims, signing_key)
    if recipient_key is None:
        return signed
    return jwe.encrypt_compact(
        {"alg": "ECDH-ES+A256KW", "enc": "A256GCM", "cty": "JWT"},
        signed.encode("utf-8"),
        recipient_key,
    )

"""Control-plane 307 redirect and StsService presigner for Track A streaming cutover.

Hub-API never buffers object or query payloads in Python Quart; instead it
authenticates the caller, validates tenant isolation and OIDC scope, mints a
short-lived HMAC-signed STS token (default 900s, ceiling 3600s), and returns
an unbuffered 307 Temporary Redirect pointing directly at ``nest-db-proxy``.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import json
import os
import time
import uuid
from collections.abc import Iterable, Mapping
from dataclasses import dataclass
from typing import Any
from urllib.parse import quote, urlencode, urlsplit

from dto.problem import ProblemError

DEFAULT_STS_TTL_SECS = 900
MAX_STS_TTL_SECS = 3600

REDIRECT_HEADER_NAME = "X-Nest-Dataplane-Redirect"
REDIRECT_HEADER_VALUE = "nest-db-proxy"

ENV_EXTERNAL_URL = "NEST_DBPROXY_EXTERNAL_URL"
ENV_STS_SIGNING_KEY = "NEST_STS_SIGNING_KEY"

_OBJECT_METHOD_SCOPES: Mapping[str, str] = {
    "GET": "object:read",
    "HEAD": "object:read",
    "PUT": "object:write",
    "DELETE": "object:delete",
}
_QUERY_MODE_SCOPES: Mapping[str, str] = {
    "read": "query:read",
    "write": "query:write",
}
_ADMIN_COVERS = frozenset({"read", "write", "admin"})
_LEGACY_SUPER_GRANT = "nest:*:admin"


@dataclass(slots=True, frozen=True)
class StsRedirectResult:
    """Presigned redirect outcome returned by the STS minting pipeline."""

    token: str
    signature: str
    expires_at: int
    ttl_secs: int
    scope: str
    tenant_id: str
    location: str
    headers: dict[str, str]


def _b64url_encode(raw: bytes) -> str:
    """Encode bytes as unpadded URL-safe base64."""
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode("ascii")


def _b64url_decode(encoded: str) -> bytes:
    """Decode unpadded URL-safe base64, raising ValueError on invalid input."""
    padding = "=" * (-len(encoded) % 4)
    return base64.urlsafe_b64decode(encoded + padding)


def validate_dbproxy_external_url(raw_url: str | None) -> str:
    """Validate and normalize ``NEST_DBPROXY_EXTERNAL_URL``, enforcing HTTPS.

    Raises ProblemError(503) when unconfigured and ProblemError(500) when the
    configured URL uses insecure ``http://`` or malformed components.
    """
    if raw_url is None or not raw_url.strip():
        raise ProblemError(
            503,
            "nest.dataplane.unconfigured",
            f"{ENV_EXTERNAL_URL} is not configured",
        )
    parsed = urlsplit(raw_url.strip())
    if parsed.scheme.lower() != "https":
        raise ProblemError(
            500,
            "nest.dataplane.insecure_url",
            f"{ENV_EXTERNAL_URL} must use https://",
        )
    if not parsed.netloc or parsed.username or parsed.password:
        raise ProblemError(
            500,
            "nest.dataplane.invalid_config",
            f"{ENV_EXTERNAL_URL} must be a clean https:// host origin",
        )
    if parsed.query or parsed.fragment:
        raise ProblemError(
            500,
            "nest.dataplane.invalid_config",
            f"{ENV_EXTERNAL_URL} must not include query or fragment",
        )
    path = parsed.path.rstrip("/")
    return f"https://{parsed.netloc}{path}"


def load_sts_signing_key(raw_key: str | bytes | None = None) -> bytes:
    """Return the non-empty HMAC-SHA256 STS signing key or fail closed (503)."""
    candidate = os.environ.get(ENV_STS_SIGNING_KEY) if raw_key is None else raw_key
    if isinstance(candidate, str):
        key_bytes = candidate.strip().encode("utf-8")
    elif isinstance(candidate, bytes):
        key_bytes = candidate.strip()
    else:
        key_bytes = b""
    if not key_bytes:
        raise ProblemError(
            503,
            "nest.dataplane.unconfigured",
            f"{ENV_STS_SIGNING_KEY} is not configured",
        )
    return key_bytes


def resolve_sts_ttl(
    raw_ttl: str | int | None,
    *,
    clamp: bool = False,
) -> int:
    """Parse and bound requested STS TTL (default 900s, ceiling 3600s).

    When ``clamp=True``, values above 3600s clamp to 3600s; otherwise values
    above 3600s fail loudly with ProblemError(400).
    """
    if raw_ttl is None or raw_ttl == "":
        return DEFAULT_STS_TTL_SECS
    if isinstance(raw_ttl, bool):
        raise ProblemError(
            400,
            "nest.dataplane.invalid_ttl",
            "ttl must be a positive integer",
        )
    try:
        ttl = int(raw_ttl)
    except (TypeError, ValueError) as exc:
        raise ProblemError(
            400,
            "nest.dataplane.invalid_ttl",
            "ttl must be a positive integer",
        ) from exc
    if ttl <= 0:
        raise ProblemError(
            400,
            "nest.dataplane.invalid_ttl",
            "ttl must be greater than zero",
        )
    if ttl > MAX_STS_TTL_SECS:
        if clamp:
            return MAX_STS_TTL_SECS
        raise ProblemError(
            400,
            "nest.dataplane.ttl_exceeded",
            f"ttl_secs must be <= {MAX_STS_TTL_SECS}",
        )
    return ttl


def validate_object_key(object_key: str) -> str:
    """Validate an object key, rejecting empty keys, backslashes, or traversal."""
    if not object_key or object_key.startswith("/") or "\\" in object_key:
        raise ProblemError(
            400,
            "nest.dataplane.invalid_object_key",
            "object_key must be a non-empty relative path",
        )
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in object_key):
        raise ProblemError(
            400,
            "nest.dataplane.invalid_object_key",
            "object_key contains control characters",
        )
    segments = object_key.split("/")
    if any(seg in ("", ".", "..") for seg in segments):
        raise ProblemError(
            400,
            "nest.dataplane.invalid_object_key",
            "object_key must not contain empty or traversal segments",
        )
    return object_key


def required_scope_for_object_method(method: str) -> str:
    """Map an HTTP object verb to its required OIDC scope."""
    normalized = method.upper()
    scope = _OBJECT_METHOD_SCOPES.get(normalized)
    if scope is None:
        raise ProblemError(
            405,
            "nest.dataplane.method_not_allowed",
            f"unsupported object HTTP method: {normalized}",
        )
    return scope


def required_scope_for_query_mode(mode: str | None) -> str:
    """Map an optional query mode (``read`` or ``write``) to its required OIDC scope."""
    normalized = "read" if mode is None or not mode.strip() else mode.strip().lower()
    scope = _QUERY_MODE_SCOPES.get(normalized)
    if scope is None:
        raise ProblemError(
            400,
            "nest.dataplane.invalid_query_mode",
            "mode must be 'read' or 'write'",
        )
    return scope


def principal_has_scope(granted_scopes: Iterable[str], required_scope: str) -> bool:
    """Check whether granted scopes satisfy ``required_scope`` without role names."""
    req_parts = required_scope.split(":")
    if len(req_parts) != 2 or not all(req_parts):
        return False
    req_res, req_act = req_parts
    for scope in granted_scopes:
        if scope == _LEGACY_SUPER_GRANT:
            return True
        parts = scope.split(":")
        if len(parts) != 2 or not all(parts):
            continue
        res, act = parts
        action_ok = act == req_act or (act == "admin" and req_act in _ADMIN_COVERS)
        if action_ok and res in (req_res, "*"):
            return True
    return False


def authorize_principal(
    principal: Any,
    tenant_id: str,
    required_scope: str,
) -> tuple[str, str]:
    """Enforce authentication, tenant isolation, and OIDC scope before minting.

    Returns ``(sub, tenant)`` on success; raises ProblemError(401/403) on denial.
    """
    if principal is None or not getattr(principal, "tenant", None):
        raise ProblemError(
            401,
            "nest.auth.unauthenticated",
            "authentication required",
        )
    principal_tenant = str(principal.tenant)
    if principal_tenant != str(tenant_id):
        raise ProblemError(
            403,
            "nest.auth.tenant_mismatch",
            "tenant mismatch",
        )
    scopes = getattr(principal, "scopes", ())
    if not principal_has_scope(scopes, required_scope):
        raise ProblemError(
            403,
            "nest.auth.scope_denied",
            "insufficient scope",
        )
    sub = str(getattr(principal, "sub", "") or principal_tenant)
    return sub, principal_tenant


def mint_sts_token(
    *,
    sub: str,
    tenant_id: str,
    scope: str,
    method: str,
    resource_path: str,
    signing_key: bytes,
    ttl_secs: int = DEFAULT_STS_TTL_SECS,
    now: int | None = None,
) -> tuple[str, str, int]:
    """Mint a short-lived HMAC-SHA256 STS token bound to tenant, scope, and resource."""
    issued_at = int(time.time()) if now is None else int(now)
    expires_at = issued_at + ttl_secs
    payload = {
        "ver": 1,
        "jti": str(uuid.uuid4()),
        "sub": sub,
        "tenant": tenant_id,
        "scope": scope,
        "method": method.upper(),
        "resource": resource_path,
        "iat": issued_at,
        "exp": expires_at,
    }
    payload_bytes = json.dumps(payload, separators=(",", ":"), sort_keys=True).encode(
        "utf-8"
    )
    payload_b64 = _b64url_encode(payload_bytes)
    signing_input = f"v1.{payload_b64}".encode("ascii")
    sig_bytes = hmac.new(signing_key, signing_input, hashlib.sha256).digest()
    sig_b64 = _b64url_encode(sig_bytes)
    return f"v1.{payload_b64}.{sig_b64}", sig_b64, expires_at


def verify_sts_token(
    token: str,
    signing_key: bytes,
    *,
    now: int | None = None,
    expected_tenant: str | None = None,
    expected_scope: str | None = None,
    expected_method: str | None = None,
    expected_resource: str | None = None,
) -> dict[str, Any]:
    """Verify an STS token's HMAC-SHA256 signature, expiry, and bound claims."""
    parts = token.split(".")
    if len(parts) != 3 or parts[0] != "v1":
        raise ProblemError(
            401,
            "nest.sts.invalid_token",
            "malformed STS token",
        )
    _, payload_b64, provided_sig = parts
    signing_input = f"v1.{payload_b64}".encode("ascii")
    expected_sig = _b64url_encode(
        hmac.new(signing_key, signing_input, hashlib.sha256).digest()
    )
    if not hmac.compare_digest(provided_sig, expected_sig):
        raise ProblemError(
            401,
            "nest.sts.invalid_signature",
            "invalid STS token signature",
        )
    try:
        claims = json.loads(_b64url_decode(payload_b64).decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as exc:
        raise ProblemError(
            401,
            "nest.sts.invalid_token",
            "corrupt STS token payload",
        ) from exc
    if not isinstance(claims, dict) or claims.get("ver") != 1:
        raise ProblemError(401, "nest.sts.invalid_token", "invalid STS version")
    current_time = int(time.time()) if now is None else int(now)
    exp = claims.get("exp")
    if not isinstance(exp, int) or current_time >= exp:
        raise ProblemError(401, "nest.sts.expired", "STS token expired")
    if expected_tenant is not None and claims.get("tenant") != expected_tenant:
        raise ProblemError(403, "nest.auth.tenant_mismatch", "tenant mismatch")
    if expected_scope is not None and claims.get("scope") != expected_scope:
        raise ProblemError(403, "nest.auth.scope_denied", "STS scope mismatch")
    if expected_method is not None and claims.get("method") != expected_method.upper():
        raise ProblemError(403, "nest.sts.method_mismatch", "STS method mismatch")
    if expected_resource is not None and claims.get("resource") != expected_resource:
        raise ProblemError(403, "nest.sts.resource_mismatch", "STS resource mismatch")
    return claims


def _build_presigned_redirect(
    *,
    principal: Any,
    tenant_id: str,
    method: str,
    required_scope: str,
    target_path: str,
    external_url: str | None = None,
    signing_key: str | bytes | None = None,
    raw_ttl: str | int | None = None,
    clamp_ttl: bool = False,
    now: int | None = None,
) -> StsRedirectResult:
    """Authorize the caller, mint an STS presigned URL, and build 307 headers."""
    sub, verified_tenant = authorize_principal(principal, tenant_id, required_scope)
    base_url = validate_dbproxy_external_url(
        os.environ.get(ENV_EXTERNAL_URL) if external_url is None else external_url
    )
    key_bytes = load_sts_signing_key(signing_key)
    ttl_secs = resolve_sts_ttl(raw_ttl, clamp=clamp_ttl)
    token, sig_b64, expires_at = mint_sts_token(
        sub=sub,
        tenant_id=verified_tenant,
        scope=required_scope,
        method=method,
        resource_path=target_path,
        signing_key=key_bytes,
        ttl_secs=ttl_secs,
        now=now,
    )
    query = urlencode(
        {
            "X-Nest-Sts-Token": token,
            "X-Nest-Expires": str(expires_at),
            "X-Nest-Signature": sig_b64,
        }
    )
    location = f"{base_url}{target_path}?{query}"
    headers = {
        "Location": location,
        "Cache-Control": "no-store",
        REDIRECT_HEADER_NAME: REDIRECT_HEADER_VALUE,
        "X-Nest-Sts-Expires": str(expires_at),
        "Vary": "Authorization",
    }
    return StsRedirectResult(
        token=token,
        signature=sig_b64,
        expires_at=expires_at,
        ttl_secs=ttl_secs,
        scope=required_scope,
        tenant_id=verified_tenant,
        location=location,
        headers=headers,
    )


def build_object_redirect(
    *,
    principal: Any,
    tenant_id: str,
    object_key: str,
    method: str,
    external_url: str | None = None,
    signing_key: str | bytes | None = None,
    raw_ttl: str | int | None = None,
    clamp_ttl: bool = False,
    now: int | None = None,
) -> StsRedirectResult:
    """Build a 307 presigned redirect for an object-plane request."""
    clean_key = validate_object_key(object_key)
    scope = required_scope_for_object_method(method)
    target_path = f"/s3/{quote(tenant_id, safe='')}/{quote(clean_key, safe='/')}"
    return _build_presigned_redirect(
        principal=principal,
        tenant_id=tenant_id,
        method=method,
        required_scope=scope,
        target_path=target_path,
        external_url=external_url,
        signing_key=signing_key,
        raw_ttl=raw_ttl,
        clamp_ttl=clamp_ttl,
        now=now,
    )


def build_query_redirect(
    *,
    principal: Any,
    tenant_id: str,
    method: str = "POST",
    mode: str | None = None,
    external_url: str | None = None,
    signing_key: str | bytes | None = None,
    raw_ttl: str | int | None = None,
    clamp_ttl: bool = False,
    now: int | None = None,
) -> StsRedirectResult:
    """Build a 307 presigned redirect for a query-plane POST request."""
    if method.upper() != "POST":
        raise ProblemError(
            405,
            "nest.dataplane.method_not_allowed",
            f"unsupported query HTTP method: {method.upper()}",
        )
    scope = required_scope_for_query_mode(mode)
    target_path = f"/api/v1/tenants/{quote(tenant_id, safe='')}/query"
    return _build_presigned_redirect(
        principal=principal,
        tenant_id=tenant_id,
        method="POST",
        required_scope=scope,
        target_path=target_path,
        external_url=external_url,
        signing_key=signing_key,
        raw_ttl=raw_ttl,
        clamp_ttl=clamp_ttl,
        now=now,
    )


async def redirect_object_operation(tenant_id: str, object_key: str) -> Any:
    """Quart handler issuing an unbuffered 307 redirect for object operations."""
    import structlog
    from quart import Response, g, request

    result = build_object_redirect(
        principal=getattr(g, "principal", None),
        tenant_id=tenant_id,
        object_key=object_key,
        method=request.method,
        raw_ttl=request.args.get("ttl"),
    )
    structlog.get_logger("nest.api.dataplane").info(
        "dataplane.object_redirect",
        tenant=result.tenant_id,
        method=request.method,
        scope=result.scope,
        ttl_secs=result.ttl_secs,
        request_id=getattr(g, "request_id", None),
    )
    return Response(b"", status=307, headers=result.headers)


async def redirect_query_operation(tenant_id: str) -> Any:
    """Quart handler issuing an unbuffered 307 redirect for query operations."""
    import structlog
    from quart import Response, g, request

    mode = request.args.get("mode") or request.headers.get("X-Nest-Query-Mode")
    result = build_query_redirect(
        principal=getattr(g, "principal", None),
        tenant_id=tenant_id,
        method=request.method,
        mode=mode,
        raw_ttl=request.args.get("ttl"),
    )
    structlog.get_logger("nest.api.dataplane").info(
        "dataplane.query_redirect",
        tenant=result.tenant_id,
        method=request.method,
        scope=result.scope,
        ttl_secs=result.ttl_secs,
        request_id=getattr(g, "request_id", None),
    )
    return Response(b"", status=307, headers=result.headers)

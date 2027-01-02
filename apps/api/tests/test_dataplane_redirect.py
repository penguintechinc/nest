"""Unit and handler tests for Track A 307 dataplane redirect & StsService presigning."""

from __future__ import annotations

import ast
import importlib.util
import sys
from dataclasses import dataclass
from pathlib import Path
from types import SimpleNamespace
from urllib.parse import parse_qs, urlsplit

import pytest
from dto.problem import ProblemError

try:
    from handlers import dataplane_redirect as dr
except ModuleNotFoundError:
    _HANDLER_PATH = (
        Path(__file__).resolve().parent.parent / "handlers" / "dataplane_redirect.py"
    )
    _SPEC = importlib.util.spec_from_file_location("dataplane_redirect", _HANDLER_PATH)
    assert _SPEC is not None and _SPEC.loader is not None
    dr = importlib.util.module_from_spec(_SPEC)
    sys.modules["dataplane_redirect"] = dr
    _SPEC.loader.exec_module(dr)

TENANT_A = "11111111-1111-4111-8111-111111111111"
TENANT_B = "22222222-2222-4222-8222-222222222222"
SUB_ID = "33333333-3333-4333-8333-333333333333"
EXTERNAL_URL = "https://dbproxy.nest.penguintech.io:9000"
SIGNING_KEY = b"test-sts-hmac-signing-key-32bytes!!"


@dataclass(frozen=True)
class FakePrincipal:
    """Minimal principal stand-in matching auth.authz.Principal attributes."""

    sub: str
    tenant: str
    scopes: tuple[str, ...]
    tier: str = "enterprise"
    teams: tuple[str, ...] = ()


def _has_quart_runtime() -> bool:
    """Return True when Quart and structlog are installed in this Python."""
    try:
        __import__("quart")
        __import__("structlog")
    except ModuleNotFoundError:
        return False
    return True


@pytest.mark.parametrize(
    ("method", "expected_scope"),
    [
        ("GET", "object:read"),
        ("HEAD", "object:read"),
        ("PUT", "object:write"),
        ("DELETE", "object:delete"),
    ],
)
def test_object_redirect_all_verbs_and_headers(
    method: str, expected_scope: str
) -> None:
    """Every allowed object verb mints a scoped 307 redirect with required headers."""
    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=(expected_scope,))
    result = dr.build_object_redirect(
        principal=principal,
        tenant_id=TENANT_A,
        object_key="lake/warehouse/part-0001.parquet",
        method=method,
        external_url=EXTERNAL_URL,
        signing_key=SIGNING_KEY,
        now=1_700_000_000,
    )

    assert result.scope == expected_scope
    assert result.ttl_secs == 900
    assert result.expires_at == 1_700_000_900
    assert result.headers["Cache-Control"] == "no-store"
    assert result.headers["X-Nest-Dataplane-Redirect"] == "nest-db-proxy"
    assert result.headers["Vary"] == "Authorization"
    assert result.headers["X-Nest-Sts-Expires"] == "1700000900"

    parsed = urlsplit(result.location)
    assert parsed.scheme == "https"
    assert parsed.netloc == "dbproxy.nest.penguintech.io:9000"
    assert parsed.path == f"/s3/{TENANT_A}/lake/warehouse/part-0001.parquet"

    qs = parse_qs(parsed.query)
    token = qs["X-Nest-Sts-Token"][0]
    assert qs["X-Nest-Expires"][0] == "1700000900"
    assert qs["X-Nest-Signature"][0] == result.signature

    claims = dr.verify_sts_token(
        token,
        SIGNING_KEY,
        now=1_700_000_100,
        expected_tenant=TENANT_A,
        expected_scope=expected_scope,
        expected_method=method,
        expected_resource=parsed.path,
    )
    assert claims["sub"] == SUB_ID
    assert claims["tenant"] == TENANT_A
    assert claims["scope"] == expected_scope


@pytest.mark.parametrize(
    ("mode", "expected_scope"),
    [
        (None, "query:read"),
        ("read", "query:read"),
        ("write", "query:write"),
    ],
)
def test_query_redirect_post_modes(mode: str | None, expected_scope: str) -> None:
    """POST /query mints query:read by default and query:write for write mode."""
    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=(expected_scope,))
    result = dr.build_query_redirect(
        principal=principal,
        tenant_id=TENANT_A,
        method="POST",
        mode=mode,
        external_url=EXTERNAL_URL,
        signing_key=SIGNING_KEY,
        now=1_700_000_000,
    )

    assert result.scope == expected_scope
    assert result.headers["Cache-Control"] == "no-store"
    assert result.headers["X-Nest-Dataplane-Redirect"] == "nest-db-proxy"
    parsed = urlsplit(result.location)
    assert parsed.path == f"/api/v1/tenants/{TENANT_A}/query"
    qs = parse_qs(parsed.query)
    claims = dr.verify_sts_token(
        qs["X-Nest-Sts-Token"][0],
        SIGNING_KEY,
        now=1_700_000_010,
        expected_tenant=TENANT_A,
        expected_scope=expected_scope,
        expected_method="POST",
        expected_resource=parsed.path,
    )
    assert claims["method"] == "POST"


def test_unsupported_methods_fail_with_405() -> None:
    """Unsupported verbs on object and query endpoints raise 405."""
    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=("*:admin",))
    with pytest.raises(ProblemError) as obj_exc:
        dr.build_object_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            object_key="bucket/k",
            method="POST",
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert obj_exc.value.status == 405

    with pytest.raises(ProblemError) as qry_exc:
        dr.build_query_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            method="GET",
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert qry_exc.value.status == 405


def test_missing_auth_returns_401() -> None:
    """Missing principal or missing tenant claim raises 401."""
    with pytest.raises(ProblemError) as exc_none:
        dr.build_object_redirect(
            principal=None,
            tenant_id=TENANT_A,
            object_key="b/k",
            method="GET",
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert exc_none.value.status == 401
    assert exc_none.value.code == "nest.auth.unauthenticated"

    empty_tenant = SimpleNamespace(sub=SUB_ID, tenant="", scopes=("object:read",))
    with pytest.raises(ProblemError) as exc_empty:
        dr.build_query_redirect(
            principal=empty_tenant,
            tenant_id=TENANT_A,
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert exc_empty.value.status == 401


def test_cross_tenant_returns_403() -> None:
    """Token tenant differing from path tenant_id is denied with 403."""
    principal = FakePrincipal(
        sub=SUB_ID, tenant=TENANT_B, scopes=("object:read", "query:read")
    )
    with pytest.raises(ProblemError) as obj_exc:
        dr.build_object_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            object_key="b/k",
            method="GET",
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert obj_exc.value.status == 403
    assert obj_exc.value.code == "nest.auth.tenant_mismatch"

    with pytest.raises(ProblemError) as qry_exc:
        dr.build_query_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert qry_exc.value.status == 403
    assert qry_exc.value.code == "nest.auth.tenant_mismatch"


@pytest.mark.parametrize(
    ("method", "granted_scopes"),
    [
        ("GET", ("query:read",)),
        ("HEAD", ("object:write",)),
        ("PUT", ("object:read",)),
        ("DELETE", ("object:write", "object:admin")),
    ],
)
def test_object_missing_scope_returns_403(
    method: str, granted_scopes: tuple[str, ...]
) -> None:
    """Insufficient object scopes fail with 403 (admin does not imply delete)."""
    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=granted_scopes)
    with pytest.raises(ProblemError) as exc:
        dr.build_object_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            object_key="b/k",
            method=method,
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert exc.value.status == 403
    assert exc.value.code == "nest.auth.scope_denied"


def test_query_write_mode_requires_query_write_scope() -> None:
    """A read-only query:read token is rejected with 403 when mode=write."""
    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=("query:read",))
    with pytest.raises(ProblemError) as exc:
        dr.build_query_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            mode="write",
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert exc.value.status == 403
    assert exc.value.code == "nest.auth.scope_denied"


def test_admin_and_wildcard_scopes_authorize_reads_and_writes() -> None:
    """Scope bundles like object:admin and *:write expand properly without role names."""
    p_admin = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=("object:admin",))
    res = dr.build_object_redirect(
        principal=p_admin,
        tenant_id=TENANT_A,
        object_key="b/k",
        method="PUT",
        external_url=EXTERNAL_URL,
        signing_key=SIGNING_KEY,
    )
    assert res.scope == "object:write"


def test_ttl_default_clamping_and_rejection() -> None:
    """TTL defaults to 900s, clamps >3600s when clamp=True, and rejects >3600s strictly."""
    assert dr.resolve_sts_ttl(None) == 900
    assert dr.resolve_sts_ttl("") == 900
    assert dr.resolve_sts_ttl("120") == 120
    assert dr.resolve_sts_ttl(3600) == 3600
    assert dr.resolve_sts_ttl(7200, clamp=True) == 3600

    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=("object:read",))
    clamped = dr.build_object_redirect(
        principal=principal,
        tenant_id=TENANT_A,
        object_key="b/k",
        method="GET",
        external_url=EXTERNAL_URL,
        signing_key=SIGNING_KEY,
        raw_ttl="7200",
        clamp_ttl=True,
        now=1_700_000_000,
    )
    assert clamped.ttl_secs == 3600
    assert clamped.expires_at == 1_700_003_600

    with pytest.raises(ProblemError) as exc_over:
        dr.build_object_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            object_key="b/k",
            method="GET",
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
            raw_ttl="3601",
        )
    assert exc_over.value.status == 400
    assert exc_over.value.code == "nest.dataplane.ttl_exceeded"

    for bad_ttl in ("0", "-5", "abc", True):
        with pytest.raises(ProblemError) as exc_bad:
            dr.resolve_sts_ttl(bad_ttl)
        assert exc_bad.value.status == 400
        assert exc_bad.value.code == "nest.dataplane.invalid_ttl"


@pytest.mark.parametrize(
    ("bad_url", "expected_status", "expected_code"),
    [
        (None, 503, "nest.dataplane.unconfigured"),
        ("", 503, "nest.dataplane.unconfigured"),
        (
            "http://dbproxy.nest.svc.cluster.local:9000",
            500,
            "nest.dataplane.insecure_url",
        ),
        ("ftp://dbproxy.nest.penguintech.io", 500, "nest.dataplane.insecure_url"),
        (
            "https://user:pass@dbproxy.nest.penguintech.io",
            500,
            "nest.dataplane.invalid_config",
        ),
        (
            "https://dbproxy.nest.penguintech.io?foo=bar",
            500,
            "nest.dataplane.invalid_config",
        ),
        ("https://", 500, "nest.dataplane.invalid_config"),
    ],
)
def test_insecure_and_invalid_external_url_rejected(
    bad_url: str | None, expected_status: int, expected_code: str
) -> None:
    """Insecure http:// or malformed NEST_DBPROXY_EXTERNAL_URL fails loudly."""
    with pytest.raises(ProblemError) as exc:
        dr.validate_dbproxy_external_url(bad_url)
    assert exc.value.status == expected_status
    assert exc.value.code == expected_code


@pytest.mark.parametrize(
    "bad_key",
    ["", "/leading", "a/../b", "a/./b", "a//b", "a\\b", "bad\x00key"],
)
def test_object_key_traversal_rejected(bad_key: str) -> None:
    """Path traversal, leading slashes, and control characters fail with 400."""
    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=("object:read",))
    with pytest.raises(ProblemError) as exc:
        dr.build_object_redirect(
            principal=principal,
            tenant_id=TENANT_A,
            object_key=bad_key,
            method="GET",
            external_url=EXTERNAL_URL,
            signing_key=SIGNING_KEY,
        )
    assert exc.value.status == 400
    assert exc.value.code == "nest.dataplane.invalid_object_key"


def test_hmac_signature_validation_and_tamper_resistance() -> None:
    """Tampered payloads, wrong keys, expired tokens, and claim mismatches fail."""
    principal = FakePrincipal(sub=SUB_ID, tenant=TENANT_A, scopes=("object:write",))
    res = dr.build_object_redirect(
        principal=principal,
        tenant_id=TENANT_A,
        object_key="bucket/data.parquet",
        method="PUT",
        external_url=EXTERNAL_URL,
        signing_key=SIGNING_KEY,
        raw_ttl=60,
        now=1_700_000_000,
    )
    parts = res.token.split(".")
    assert len(parts) == 3

    # Tampered signature
    tampered_sig = f"{parts[0]}.{parts[1]}.{'A' * len(parts[2])}"
    with pytest.raises(ProblemError) as exc_sig:
        dr.verify_sts_token(tampered_sig, SIGNING_KEY, now=1_700_000_010)
    assert exc_sig.value.status == 401
    assert exc_sig.value.code == "nest.sts.invalid_signature"

    # Wrong signing key
    with pytest.raises(ProblemError) as exc_key:
        dr.verify_sts_token(res.token, b"wrong-key", now=1_700_000_010)
    assert exc_key.value.status == 401

    # Expired token
    with pytest.raises(ProblemError) as exc_exp:
        dr.verify_sts_token(res.token, SIGNING_KEY, now=1_700_000_060)
    assert exc_exp.value.status == 401
    assert exc_exp.value.code == "nest.sts.expired"

    # Bound tenant/scope/method/resource mismatch
    with pytest.raises(ProblemError) as exc_tenant:
        dr.verify_sts_token(
            res.token, SIGNING_KEY, now=1_700_000_010, expected_tenant=TENANT_B
        )
    assert exc_tenant.value.status == 403

    with pytest.raises(ProblemError) as exc_scope:
        dr.verify_sts_token(
            res.token, SIGNING_KEY, now=1_700_000_010, expected_scope="object:delete"
        )
    assert exc_scope.value.status == 403

    with pytest.raises(ProblemError) as exc_method:
        dr.verify_sts_token(
            res.token, SIGNING_KEY, now=1_700_000_010, expected_method="GET"
        )
    assert exc_method.value.status == 403

    with pytest.raises(ProblemError) as exc_res:
        dr.verify_sts_token(
            res.token,
            SIGNING_KEY,
            now=1_700_000_010,
            expected_resource=f"/s3/{TENANT_A}/other/key",
        )
    assert exc_res.value.status == 403


def test_app_py_registers_required_redirect_routes_with_scopes() -> None:
    """Verify apps/api/app.py declares the redirect routes with @require_scope."""
    app_path = Path(__file__).resolve().parent.parent / "app.py"
    tree = ast.parse(app_path.read_text(encoding="utf-8"))
    found_routes: dict[tuple[str, tuple[str, ...]], str] = {}

    for node in ast.walk(tree):
        if not isinstance(node, ast.AsyncFunctionDef):
            continue
        route_path: str | None = None
        methods: tuple[str, ...] = ()
        required_scope: str | None = None
        for dec in node.decorator_list:
            if not isinstance(dec, ast.Call):
                continue
            func = dec.func
            if isinstance(func, ast.Attribute) and func.attr == "route":
                if dec.args and isinstance(dec.args[0], ast.Constant):
                    route_path = str(dec.args[0].value)
                for kw in dec.keywords:
                    if kw.arg == "methods" and isinstance(kw.value, ast.List):
                        methods = tuple(
                            str(elt.value)
                            for elt in kw.value.elts
                            if isinstance(elt, ast.Constant)
                        )
            elif isinstance(func, ast.Name) and func.id == "require_scope":
                if dec.args and isinstance(dec.args[0], ast.Constant):
                    required_scope = str(dec.args[0].value)
        if route_path and (
            route_path == "/api/v1/tenants/<tenant_id>/objects/<path:object_key>"
            or route_path == "/api/v1/tenants/<tenant_id>/query"
        ):
            assert required_scope is not None
            found_routes[(route_path, methods)] = required_scope

    assert found_routes == {
        (
            "/api/v1/tenants/<tenant_id>/objects/<path:object_key>",
            ("GET", "HEAD"),
        ): "object:read",
        (
            "/api/v1/tenants/<tenant_id>/objects/<path:object_key>",
            ("PUT",),
        ): "object:write",
        (
            "/api/v1/tenants/<tenant_id>/objects/<path:object_key>",
            ("DELETE",),
        ): "object:delete",
        ("/api/v1/tenants/<tenant_id>/query", ("POST",)): "query:read",
    }


@pytest.mark.skipif(
    not _has_quart_runtime(),
    reason="quart/structlog not installed in system pytest interpreter",
)
def test_quart_handler_zero_buffering_307_contract(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Exercise the real Quart handlers to assert zero body buffering and 307 headers."""
    import asyncio

    from quart import Quart, Request, g

    monkeypatch.setenv(dr.ENV_EXTERNAL_URL, EXTERNAL_URL)
    monkeypatch.setenv(dr.ENV_STS_SIGNING_KEY, SIGNING_KEY.decode("ascii"))

    app = Quart(__name__, static_folder=None)
    body_read_calls: list[str] = []

    async def fail_get_data(*args: object, **kwargs: object) -> bytes:
        body_read_calls.append("get_data")
        raise AssertionError("handler must never buffer request body")

    async def fail_get_json(*args: object, **kwargs: object) -> object:
        body_read_calls.append("get_json")
        raise AssertionError("handler must never parse request body")

    monkeypatch.setattr(Request, "get_data", fail_get_data)
    monkeypatch.setattr(Request, "get_json", fail_get_json)

    @app.before_request
    async def attach_principal() -> None:
        g.principal = FakePrincipal(
            sub=SUB_ID,
            tenant=TENANT_A,
            scopes=("object:read", "object:write", "object:delete", "query:write"),
        )
        g.request_id = "req-307-test"

    @app.route(
        "/api/v1/tenants/<tenant_id>/objects/<path:object_key>",
        methods=["GET", "HEAD", "PUT", "DELETE"],
    )
    async def obj_ep(tenant_id: str, object_key: str):  # type: ignore[no-untyped-def]
        return await dr.redirect_object_operation(tenant_id, object_key)

    @app.route("/api/v1/tenants/<tenant_id>/query", methods=["POST"])
    async def qry_ep(tenant_id: str):  # type: ignore[no-untyped-def]
        return await dr.redirect_query_operation(tenant_id)

    async def _run() -> None:
        client = app.test_client()
        put_resp = await client.put(
            f"/api/v1/tenants/{TENANT_A}/objects/bucket/payload.bin",
            data=b"streaming-body-never-buffered-in-python",
        )
        assert put_resp.status_code == 307
        assert put_resp.headers["Cache-Control"] == "no-store"
        assert put_resp.headers["X-Nest-Dataplane-Redirect"] == "nest-db-proxy"
        assert await put_resp.get_data() == b""

        qry_resp = await client.post(
            f"/api/v1/tenants/{TENANT_A}/query?mode=write&ttl=120",
            data=b'{"sql":"INSERT INTO t VALUES (1)"}',
        )
        assert qry_resp.status_code == 307
        assert qry_resp.headers["Cache-Control"] == "no-store"
        assert qry_resp.headers["X-Nest-Dataplane-Redirect"] == "nest-db-proxy"
        assert await qry_resp.get_data() == b""
        assert body_read_calls == []

    asyncio.run(_run())

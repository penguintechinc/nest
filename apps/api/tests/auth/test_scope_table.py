"""Blocking gate: every route's declared scope equals the Go-derived rule (or a pinned entry).

Gateway-shaped routes are checked against ``oracles.go_scope_rule.derive``; the Python-only
legacy routes against the pinned ``LEGACY_SCOPES`` table. Both denominators are asserted
exactly, and a negative self-test proves the check can fail.
"""

from __future__ import annotations

import re
from dataclasses import dataclass, field

from app import create_app
from auth.authz import require_scope
from auth.stack import PUBLIC_PATHS
from quart import Quart

from tests.auth.deviations import (
    APPROVED_SCOPE_DEVIATIONS,
    EXPECTED_GATEWAY_ROUTES,
    EXPECTED_LEGACY_ROUTES,
    LEGACY_LIFECYCLE,
    LEGACY_SCOPES,
)
from tests.oracles.go_scope_rule import derive

_ARG = re.compile(r"<(?:[^:<>]+:)?([^<>]+)>")
_SKIP_METHODS = {"HEAD", "OPTIONS"}


@dataclass(slots=True)
class ScopeTableResult:
    """Outcome of one scope-table pass: counts examined plus every mismatch found."""

    gateway_checked: int = 0
    legacy_checked: int = 0
    mismatches: list[tuple[str, str, str | None, str | None]] = field(
        default_factory=list
    )


def _concrete(rule: str) -> str:
    """Fill every path arg with a placeholder so the oracle sees a concrete path."""
    return _ARG.sub(lambda m: "t" if m.group(1) == "tenant_id" else "n", rule)


def check_scope_table(app: Quart) -> ScopeTableResult:
    """Compare every authed /api/v1 route's ``__required_scope__`` to its expected scope."""
    result = ScopeTableResult()
    for rule in app.url_map.iter_rules():
        if rule.rule in PUBLIC_PATHS or not rule.rule.startswith("/api/v1/"):
            continue
        scope = getattr(app.view_functions[rule.endpoint], "__required_scope__", None)
        for method in sorted((rule.methods or set()) - _SKIP_METHODS):
            if rule.rule in LEGACY_LIFECYCLE:
                expected = LEGACY_SCOPES.get((method, rule.rule))
                result.legacy_checked += 1
            else:
                expected = APPROVED_SCOPE_DEVIATIONS.get(
                    (rule.rule, method), derive(method, _concrete(rule.rule))
                )
                result.gateway_checked += 1
            if scope is None or scope != expected:
                result.mismatches.append((rule.rule, method, scope, expected))
    return result


def test_every_route_scope_equals_expected() -> None:
    """Real app: zero mismatches, with exact (not >=) denominators for both route classes."""
    result = check_scope_table(create_app())
    print(
        f"scope-table routes examined: gateway={result.gateway_checked} "
        f"legacy={result.legacy_checked}"
    )
    assert result.mismatches == []
    assert result.legacy_checked == EXPECTED_LEGACY_ROUTES == len(LEGACY_SCOPES)
    assert result.gateway_checked == EXPECTED_GATEWAY_ROUTES


def test_scope_table_can_fail() -> None:
    """Negative self-test: wrong-action, wrong-resource and missing scopes are all flagged."""
    app = Quart(__name__, static_folder=None)

    @app.route("/api/v1/tenants/<tenant_id>/databases", methods=["GET"])
    @require_scope("databases:read")
    async def ok(tenant_id: str) -> str:
        return "ok"

    @app.route("/api/v1/tenants/<tenant_id>/engines", methods=["POST"])
    @require_scope("engines:read")  # POST must require :write
    async def wrong_action(tenant_id: str) -> str:
        return "x"

    @app.route("/api/v1/tenants/<tenant_id>/warehouses/<name>", methods=["DELETE"])
    @require_scope("warehouses:delete")  # DELETE must require :admin
    async def wrong_delete(tenant_id: str, name: str) -> str:
        return "x"

    @app.route("/api/v1/tenants/<tenant_id>/storage", methods=["GET"])
    async def unscoped(tenant_id: str) -> str:
        return "x"

    result = check_scope_table(app)
    assert result.gateway_checked == 4
    assert sorted(m[:2] for m in result.mismatches) == [
        ("/api/v1/tenants/<tenant_id>/engines", "POST"),
        ("/api/v1/tenants/<tenant_id>/storage", "GET"),
        ("/api/v1/tenants/<tenant_id>/warehouses/<name>", "DELETE"),
    ]

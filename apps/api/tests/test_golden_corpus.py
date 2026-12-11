"""Sanity checks on the recorded Go gateway golden corpus (golden/gateway/*).

Guards against a hollow or drifted corpus: the later parity tests (T6/T13/T16-T18) assert
against these files, so they must be non-empty and agree with the Go scope-derivation oracle.
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest

from tests.oracles.go_scope_rule import derive

GOLDEN = Path(__file__).parent / "golden" / "gateway"
FAMILIES = {"storage", "databases", "engines", "warehouses", "dataresources"}
# token_kind -> scopes carried by the (otherwise valid) token
SCOPES: dict[str, list[tuple[str, str]]] = {
    "valid": [("*", "read"), ("*", "write"), ("*", "admin")],
    "scope_wildcard_read_on_write": [("*", "read")],
    "scope_admin_action": [("databases", "admin")],
    "scope_cross_resource": [("analytics", "write")],
    "missing_scope": [],
}


def _satisfies(scopes: list[tuple[str, str]], required: str) -> bool:
    res, act = required.split(":")
    return any((r == res or r == "*") and (a == act or a == "admin") for r, a in scopes)


def _matrix() -> list[dict[str, object]]:
    data: list[dict[str, object]] = json.loads(
        (GOLDEN / "auth_matrix.json").read_text()
    )
    return data


def test_auth_matrix_nonempty_and_covers_all_kinds() -> None:
    """Every required token_kind is present and the corpus is not empty."""
    kinds = {str(e["token_kind"]) for e in _matrix()}
    required = {
        "valid", "expired", "not_yet_valid", "wrong_iss", "wrong_aud", "bad_signature",
        "alg_none", "alg_hs256", "truncated", "empty_bearer", "no_header", "basic_scheme",
        "missing_tenant", "missing_scope", "scope_wildcard_read_on_write",
        "scope_admin_action", "scope_cross_resource",
    }  # fmt: skip
    assert len(_matrix()) > 0
    assert required <= kinds


def test_auth_matrix_scope_decisions_match_oracle() -> None:
    """For authenticated cases the recorded allow/deny equals the oracle's derivation."""
    examined = 0
    for e in _matrix():
        kind = str(e["token_kind"])
        if kind not in SCOPES:
            continue
        required = derive(str(e["method"]), str(e["path"]))
        expect = "allow" if required and _satisfies(SCOPES[kind], required) else "deny"
        assert e["scope_decision"] == expect, e["case"]
        examined += 1
    assert examined > 0


def test_unauthenticated_kinds_all_denied_401() -> None:
    """Token-level failures are 401/deny on every route."""
    bad = {"expired", "not_yet_valid", "wrong_iss", "wrong_aud", "bad_signature", "alg_none",
           "alg_hs256", "truncated", "empty_bearer", "no_header", "basic_scheme",
           "missing_tenant"}  # fmt: skip
    rows = [e for e in _matrix() if e["token_kind"] in bad]
    assert rows
    assert all(e["status"] == 401 and e["scope_decision"] == "deny" for e in rows)


def test_route_goldens_cover_every_family() -> None:
    """Each CRD family has list/get/create/delete goldens with the documented shape."""
    files = sorted((GOLDEN / "routes").glob("*.json"))
    assert files
    seen: dict[str, set[str]] = {}
    for f in files:
        fam, op, _case = f.stem.split("__")
        seen.setdefault(fam, set()).add(op)
        g = json.loads(f.read_text())
        assert set(g) == {"request", "response"}
        assert set(g["request"]) == {"method", "path", "body", "scopes", "tenant"}
        assert set(g["response"]) == {"status", "headers", "body"}
    assert set(seen) == FAMILIES
    assert all(ops == {"list", "get", "create", "delete"} for ops in seen.values())


@pytest.mark.parametrize("family", sorted(FAMILIES))
def test_create_accepted_has_location(family: str) -> None:
    """A 202 create always carries a Location header."""
    g = json.loads((GOLDEN / "routes" / f"{family}__create__accepted.json").read_text())
    assert g["response"]["status"] == 202
    assert g["response"]["headers"]["Location"].startswith("/api/v1/tenants/t1/")

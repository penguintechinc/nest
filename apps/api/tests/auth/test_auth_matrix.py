"""Blocking gate: the hub reproduces the Go gateway's recorded 221-case auth matrix.

Each case is replayed through the full ASGI auth stack. STATUS is asserted (not just the
allow/deny decision), plus WWW-Authenticate presence. Cases that need a route the hub has not
registered yet (authenticated kinds on Go-only paths) are counted and pinned, never skipped
silently; the pinned count falls to 0 as Tasks 12-23 land the routes.
"""

from __future__ import annotations

import json
import pathlib
from typing import Any

import pytest
from app import create_app
from werkzeug.exceptions import HTTPException

from tests.auth.deviations import (
    APPROVED,
    EXPECTED_MATRIX_CASES,
    EXPECTED_PENDING_ROUTE_CASES,
)
from tests.tokens import KIND_SCOPES, mint_for_kind

GOLDEN = pathlib.Path(__file__).parents[1] / "golden" / "gateway"
CORPUS: list[dict[str, Any]] = json.loads((GOLDEN / "auth_matrix.json").read_text())
ROUTE_GOLDENS = sorted((GOLDEN / "routes").glob("*.json"))
EXPECTED_ROUTE_GOLDENS = 78


def _route_registered(app: Any, method: str, path: str) -> bool:
    """True when the hub's URL map has a rule for this method and path."""
    adapter = app.url_map.bind("localhost")
    try:
        adapter.match(path, method=method)
    except HTTPException:
        return False
    return True


def _is_pending(app: Any, c: dict[str, Any]) -> bool:
    """Authenticated kind on a path the hub has not registered yet (route lands later)."""
    return c["token_kind"] in KIND_SCOPES and not _route_registered(
        app, c["method"], c["path"]
    )


def test_corpus_size_is_exact() -> None:
    """A dropped matrix case or route golden fails here (zero/short corpus = FAIL)."""
    print(
        f"auth-matrix cases examined: {len(CORPUS)}; route goldens: {len(ROUTE_GOLDENS)}"
    )
    assert len(CORPUS) == EXPECTED_MATRIX_CASES == 221
    assert len(ROUTE_GOLDENS) == EXPECTED_ROUTE_GOLDENS
    assert len({c["case"] for c in CORPUS}) == 221


def test_pending_route_cases_pinned() -> None:
    """Exactly the pinned number of cases still wait on an unregistered route."""
    app = create_app()
    pending = [c["case"] for c in CORPUS if _is_pending(app, c)]
    print(
        f"auth-matrix: compared={len(CORPUS) - len(pending)} "
        f"pending-route={len(pending)} of {len(CORPUS)}"
    )
    assert len(pending) == EXPECTED_PENDING_ROUTE_CASES


@pytest.mark.parametrize(
    "c", CORPUS, ids=lambda c: f"{c['case']}|{c['method']} {c['path']}"
)
async def test_matches_go(c: dict[str, Any]) -> None:
    """Hub status, WWW-Authenticate presence and allow/deny decision equal the Go record."""
    app = create_app()
    client: Any = app.test_client()
    resp = await client.open(
        c["path"], method=c["method"], headers=mint_for_kind(c["token_kind"])
    )
    dev = next((d for d in APPROVED if d.case == c["case"]), None)
    if dev is not None:
        assert dev.go == c["status"], f"{dev.id}: stale go status"
    expected = dev.hub if dev else c["status"]

    if _is_pending(app, c):
        # Route not registered yet: the only honest hub answer is Quart's 404, never a 2xx.
        assert (
            resp.status_code == 404
        ), f"{c['case']}: pending route answered {resp.status_code}"
        return

    assert (
        resp.status_code == expected
    ), f"{c['case']}: go={c['status']} hub={resp.status_code}"
    has_www = resp.headers.get("WWW-Authenticate") is not None
    assert has_www == (c["www_authenticate"] is not None), c["case"]
    decision = "deny" if resp.status_code in (401, 403) else "allow"
    assert decision == c["scope_decision"] or dev is not None, c["case"]

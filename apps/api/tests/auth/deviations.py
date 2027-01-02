"""Approved Go-vs-hub auth deviations and the pinned route inventories for the parity gates.

Every entry here is a deliberate, justified departure from the Go gateway and needs the
orchestrator's approval; nothing is allow-listed silently. The pinned counts are ratchets:
each later route task moves them, and the final gate (Task 24) drives them to their end state.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from types import MappingProxyType


@dataclass(slots=True, frozen=True)
class Deviation:
    """One approved auth-matrix divergence between the Go gateway and the hub."""

    id: str
    case: str
    go: int
    hub: int
    reason: str


APPROVED: tuple[Deviation, ...] = ()

# Method+rule -> scope for the existing Python-only routes (no Go gateway counterpart, so the
# Go derivation rule does not apply). Pinned so a silent decorator change still fails.
LEGACY_SCOPES: Mapping[tuple[str, str], str] = MappingProxyType(
    {
        ("GET", "/api/v1/catalog"): "catalog:read",
        ("GET", "/api/v1/versions"): "catalog:read",
        ("GET", "/api/v1/tenants/<tenant_id>/anomalies"): "anomaly:read",
        ("GET", "/api/v1/tenants/<tenant_id>/cost-report"): "cost:read",
        ("GET", "/api/v1/tenants/<tenant_id>/cost-report/summary"): "cost:read",
        ("GET", "/api/v1/tenants/<tenant_id>/operations/<op_id>"): "operations:read",
        ("GET", "/api/v1/tenants/<tenant_id>/data-resources"): "dataresource:read",
        ("POST", "/api/v1/tenants/<tenant_id>/data-resources"): "dataresource:write",
        ("GET", "/api/v1/tenants/<tenant_id>/data-resources/<name>"): "dataresource:read",
        ("DELETE", "/api/v1/tenants/<tenant_id>/data-resources/<name>"): "dataresource:delete",
        ("POST", "/api/v1/tenants/<tenant_id>/data-resources/<name>/introspect"): "dataresource:read",
        ("POST", "/api/v1/tenants/<tenant_id>/data-resources/<name>/migrate"): "dataresource:write",
        ("POST", "/api/v1/tenants/<tenant_id>/data-resources/<name>/restore"): "dataresource:write",
        ("POST", "/api/v1/tenants/<tenant_id>/data-resources/<name>/snapshot"): "dataresource:write",
        ("GET", "/api/v1/tenants/<tenant_id>/snapshots"): "snapshot:read",
        ("POST", "/api/v1/tenants/<tenant_id>/snapshots"): "snapshot:write",
        ("DELETE", "/api/v1/tenants/<tenant_id>/snapshots/<name>"): "snapshot:delete",
        ("GET", "/api/v1/tenants/<tenant_id>/protection-policies"): "policy:read",
        ("POST", "/api/v1/tenants/<tenant_id>/protection-policies"): "policy:write",
        ("DELETE", "/api/v1/tenants/<tenant_id>/protection-policies/<name>"): "policy:delete",
        ("GET", "/api/v1/tenants/<tenant_id>/search-pools"): "searchpool:read",
        ("POST", "/api/v1/tenants/<tenant_id>/search-pools"): "searchpool:write",
        ("GET", "/api/v1/tenants/<tenant_id>/search-pools/<name>"): "searchpool:read",
        ("DELETE", "/api/v1/tenants/<tenant_id>/search-pools/<name>"): "searchpool:delete",
        ("GET", "/api/v1/tenants/<tenant_id>/webhooks"): "webhooks:read",
        ("POST", "/api/v1/tenants/<tenant_id>/webhooks"): "webhooks:write",
        ("GET", "/api/v1/tenants/<tenant_id>/webhooks/<webhook_id>"): "webhooks:read",
        ("PATCH", "/api/v1/tenants/<tenant_id>/webhooks/<webhook_id>"): "webhooks:write",
        ("DELETE", "/api/v1/tenants/<tenant_id>/webhooks/<webhook_id>"): "webhooks:delete",
        ("POST", "/api/v1/tenants/<tenant_id>/webhooks/<webhook_id>/test"): "webhooks:write",
        ("GET", "/api/v1/tenants/<tenant_id>/objects/<path:object_key>"): "object:read",
        ("PUT", "/api/v1/tenants/<tenant_id>/objects/<path:object_key>"): "object:write",
        ("DELETE", "/api/v1/tenants/<tenant_id>/objects/<path:object_key>"): "object:delete",
        ("POST", "/api/v1/tenants/<tenant_id>/query"): "query:read",
    }
)  # fmt: skip

LEGACY_LIFECYCLE: frozenset[str] = frozenset(rule for _m, rule in LEGACY_SCOPES)

# (rule, method) -> hub scope, for Go-derived gateway routes that deliberately differ.
APPROVED_SCOPE_DEVIATIONS: Mapping[tuple[str, str], str] = MappingProxyType({})

# Ratchets, asserted EXACTLY (never >=). Registered-route counts at Task 6:
#   24 authed Python-only routes (all legacy) + 0 Go-gateway routes (they land in Tasks 12-23).
EXPECTED_LEGACY_ROUTES = 34
EXPECTED_GATEWAY_ROUTES = 0
# Auth-matrix: 221 recorded cases; 13 routes x 5 authenticated kinds hit a route the hub has
# not registered yet, so only their token-level (ASGI) half can be compared today.
EXPECTED_MATRIX_CASES = 221
EXPECTED_PENDING_ROUTE_CASES = 65

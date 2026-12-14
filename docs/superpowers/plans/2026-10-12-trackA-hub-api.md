# Track A: hub-api Gateway Fold (Part 1 — control plane + data-access) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fold the Go `services/gateway` client-facing surface (cutover groups 0–4, 8, 9) into the existing Quart `apps/api` (hub-api) with identical authn/authz outcomes, adding OTel (3 signals), rate limiting, OpenAPI (quart-schema) and schema-bound responses, then cut over per resource group behind a weighted ingress.

**Architecture:** `apps/api` (already Quart/hypercorn) is the fold target. ASGI stack `OTel -> RateLimit -> penguin-aaa OIDC -> Tenant -> Quart app`; routes are Blueprints under `/api/v1` with an explicit `@require_scope("resource:action")`, `@validate_request`/`@validate_response` DTOs, and the existing two-layer gate (`apps/api/gating.py`) reused as-is. K8s `DataResource` CRDs are reached through one `CrdRepository` (own SSA field manager `nest-hub-api`); thin-proxy upstreams become in-process modules; data-plane bytes (gRPC `ObjectService/Get|Put`) stay Rust and are never streamed through Quart.

**Tech Stack:** Python 3.13, Quart 0.20 + quart-schema, hypercorn, penguin-aaa 0.2.1, penguin-utils, `kubernetes` (sync, via `asyncio.to_thread`), penguin-dal (control DB), grpcio/grpcio-tools, OpenTelemetry SDK + OTLP, pytest/pytest-asyncio/pytest-cov, mypy --strict, ruff, bandit, pip-audit, spectral, uv hash-pinned requirements, kind (real K8s integration tests), Go (recorder-only test files, deleted with the gateway).

**Spec:** `docs/superpowers/specs/2026-10-11-trackA-hub-api-design.md` (binding; open items ratified 2026-10-12). Program spec: `docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md`. Route inventory: `.superpowers/track-a-gateway-inventory.md`.

## Scope Boundary (read first)

This plan = spec cutover groups **0, 1, 2, 3, 4, 8, 9** (9 = explicit `501` only) plus cutover tooling. **Groups 5 (indexer + policy), 6 (intelligence/predictive-drive/anomaly), 7 (evidence) are NOT in this plan** — they are blocked on brain/governance module specs (C1 audit/evidence, P4 indexer split, brain-module internals) and the spec says a not-yet-landed module means the group stays on Go (no half-fold). They get their own plan(s) ("Track A Part 2: brain + governance") and plug in via the module registry created in Task 11. Part 1 leaves those 8 gateway routes on Go behind the weighted ingress (ingress routes them by path prefix to Go until Part 2).

Two scope-reality corrections found while planning (apply, do not re-open):

| Finding                                                                                                                                                                                               | Consequence in this plan                                                                                                                |
| ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `penguin-aaa` 0.2.1 `require_scope` is exact-match on `request.state.claims` (Starlette style) — no `*`/`admin` wildcard and not Quart-`g` aware; its tenant middleware returns 403 (Go gateway: 401) | Task 3 builds a hub-api `ScopeMatcher` with Go wildcard semantics + Quart decorator; Task 6 fuzzer allow-lists the one status deviation |
| Go gRPC has **no `.proto`** (hand-registered `ServiceDesc`, plain Go structs) — no real wire contract exists                                                                                          | Task 22 authors `proto/nest/v1/data_access.proto` from the Go structs; flagged as net-new contract                                      |
| `penguin-limiter`, `penguin-http`, `penguin-validation` are not resolvable on the public index at plan time                                                                                           | Task 2 probes the org index; if absent, thin Protocol adapters (`apps/api/adapters/`) keep call sites library-shaped for a later swap   |

## Global Constraints

Copied verbatim from the specs / ratified decisions; every task's requirements include this section.

- **Language precedence (program §2.1):** "In-line-of-traffic / runtime / live data path → **Rust** — always"; "API / control-plane / background-batch / ML → **Python 3.13 (Quart)**". hub-api never streams object bytes: gRPC `ObjectService/Get` and `/Put` STAY Rust (separate thin Rust service, built with P2a — NOT in Track A).
- **Brain principle:** brain modules are in-process modules + worker entrypoints of the one hub-api image; never standalone services.
- **Policy split:** hub-api owns policy _management_ (authoring/CRUD against the PRIMARY control DB); live enforcement is Rust, reading a DB read replica. hub-api `policy/evaluate` is dry-run only. (Group 5 — Part 2; recorded here because the module registry must not expose an enforcement path.)
- **Read/write split (program §5.8):** control-DB reads tolerating staleness go to a read replica when one is configured; PRIMARY for writes and strong-consistency reads; no replica configured = all reads on primary (first-class, not a failure). Auth/token/revocation and read-your-writes always PRIMARY.
- **Auth:** all permission checks use OIDC scopes (`resource:action`), never role names; tenant taken from the validated JWT only (client cannot set tenant); tenant middleware runs first among authz steps; path `tenant_id` != JWT `tenant` -> `403`; JWT must carry `tenant`; hub-api is the PII boundary (owns `users`; everything else references UUIDs).
- **Output validation:** every endpoint's response is scoped to an explicit DTO via `quart-schema` `@validate_response`; never a raw model/CRD object or `**model.__dict__`.
- **OTel (mandatory, 3 signals):** logs (penguin-utils) + metrics (histograms first) + traces; endpoint only via `OTEL_EXPORTER_OTLP_ENDPOINT`/`_PROTOCOL`/`_HEADERS`, `OTEL_SERVICE_NAME`, `OTEL_RESOURCE_ATTRIBUTES`; a dead exporter never fails a request; no PII/secrets in spans/attrs/labels/logs; Prometheus `/metrics` stays a secondary surface. Smoke gate: log records >=1, metric points >=1, histograms >=1, spans >=1, counts printed; zero or sink-start failure = FAIL.
- **Coverage:** 90%+ (lines, branches) enforced in `pytest.ini`/CI; `mypy --strict`, `ruff` (config in repo), `bandit -r -ll`, `pip-audit` clean.
- **Containers/pinning:** rootless multi-stage Dockerfile (`USER appuser`), base image by SHA256 digest, `uv pip compile --generate-hashes` -> `requirements.txt` committed with `requirements.in`; `uv pip install --require-hashes`; GH Actions by full SHA; `python3` never bare `python`; Python builds run in Docker.
- **Data structures:** `@dataclass(slots=True)` everywhere (`frozen=True` for value objects); no dict-as-struct; every function annotated; each class/function gets a 2–3 line docstring; no ASCII banner comments.
- **Secrets:** via env/secret client only; never hard-coded; never CLI args; logs masked.
- **Licensing/gating:** `apps/api/gating.py` `evaluate_category_gate` reused as-is; flag `nest.{category}` default OFF; bypass is domain-based only (never env/CLI).
- **Fail-loud:** unimplemented/unavailable paths return an explicit `501`/`503` problem body, never a 200-with-message default; each stub-to-501 gets a regression test.
- **OpenAPI paths (ratified):** kebab-case (`data-resources`, `{tenant_id}`) are canonical; gateway `dataresources` served as deprecated aliases (`deprecated: true`). **Alias-removal DEFERRED (orchestrator ruling):** the deprecated `dataresources` aliases stay live through ALL of Track A — no removal, no client-SDK bump in this track; both path styles serve.
- **gRPC:** per-method OIDC scopes are added (Go had none) — approved deviation.
- **Object access:** presigned URL, `307` redirect fallback; `501` until the Rust object-streaming service exists. **SAML ACS:** explicit `501` now. **Health prober:** hub-api background task. **P4 indexer split:** deferred to P4.
- **Cutover mechanics:** weighted ingress per resource group 0.1% -> 1% -> 10% -> 100%, tenant-sticky hash, single-annotation rollback to 100% Go; reads before writes; Go routes removed per group only after full soak at 100% (operational step after this plan).
- **Git:** work on a `feature/` branch in a worktree off the release branch; plain `git push` after each commit; commit messages end with the attribution lines in force for the session; no `--force`; PRs into the release branch only.

## Review Focus

Failure modes the spec implies but no spec section tests; each is pinned by a test in the owning task (task in brackets).

1. **Tenant-id lookalikes in the path** — `T1` vs `t1`, trailing `/`, percent-encoded `%2e%2e`, empty segment: must be `403`/`404`, never a cross-tenant read [Task 4].
2. **Hostile bodies/names** — non-JSON, oversized (>1 MiB), unknown fields, name `>63` chars / uppercase / `..`: `400`/`413` before any K8s call [Tasks 13, 16].
3. **Pagination edges** — `limit=0|-1|201|abc`, `offset` beyond total: Go clamps silently to default (limit 50, offset 0 on invalid) — parity pinned, never `500` [Task 13].
4. **Slow/unreachable dependency** — K8s API or control DB hangs: bounded timeout -> `503` problem, event loop not blocked, `/ready` flips [Tasks 11, 12].
5. **Method surface** — `HEAD`/`OPTIONS` scope-derive to `read` (Go), CORS preflight must not need a token, unknown methods `405` not `500` [Task 4; read-derivation Task 3 oracle, Task 6].

---

## File Structure

```
apps/api/
  app.py                         MODIFY  create_app() -> registers blueprints, ASGI stack, error handlers
  auth/__init__.py               CREATE
  auth/scopes.py                 CREATE  ScopeMatcher (wildcards, legacy aliases)
  auth/authz.py                  CREATE  Principal, current_principal, require_scope, tenant_path_guard
  auth/stack.py                  CREATE  build_asgi_stack(app, *, rp, limiter, public_paths)
  adapters/{limiter,http,validation}.py  CREATE  Protocol adapters (only where lib unavailable, Task 2)
  obs/{otel,metrics,logs}.py     CREATE  3-signal OTel setup + instruments
  dto/{problem,dataresource,kinds,meter,data_access}.py  CREATE  slots dataclasses / PenguinModel DTOs
  k8s/{kinds,repository,store_adapter}.py CREATE  CRD access + type sets + legacy Store adapter
  blueprints/{infra,dataresources,resources_by_kind,metering,data_access,saml}.py  CREATE
  modules/{registry,cost,endpoint_resolver,health_prober,presign}.py  CREATE
  grpc_server.py                 MODIFY  DataAccess services + scope interceptor
  telemetry.py                   MODIFY  superseded by obs/ (kept as shim, Task 7)
  middleware/ratelimit.py        MODIFY  delegate to adapter/library (Task 9)
  middleware/tenant.py           MODIFY  shrink to get_claims/get_tenant shim (Task 4)
  tools/gen_openapi.py           CREATE
  tests/                         auth/, obs/, golden/gateway/*.json, oracles/go_scope_rule.py, fakes.py, hub_helpers.py
proto/nest/v1/data_access.proto  CREATE
openapi/v1.yaml                  MODIFY  generated
services/gateway/internal/{middleware,handler}/*_dump_test.go  CREATE  recorders (Task 5)
scripts/{verify-go-leftovers.sh,probe-penguin-libs.sh,smoke-telemetry.sh,cutover-slo-check.sh}  CREATE
k8s/helm/nest-gateway/templates/ingress-split.yaml  CREATE  weighted split
docs/superpowers/notes/trackA-go-leftover-verification.md  CREATE
```

Existing code is flat (`from middleware import ...` with `sys.path` insert) — keep that import style; do not restructure to a package.

---

## Group 0 — Infra, auth, OTel, OpenAPI scaffold

### Task 1: Verify Go leftovers and `pkg/auth` (spec §10 item 8) — then delete what is dead

**Files:**

- Create: `scripts/verify-go-leftovers.sh`, `docs/superpowers/notes/trackA-go-leftover-verification.md`
- Delete (only if verification passes): `apps/api/models.go`, `apps/api/resources_controller.go`, `apps/api/controllers/`, `apps/api/middleware/{auth,rbac,rbac_example}.go`, `apps/api/middleware/rbac_test.go`, `apps/api/models/`
- Modify: `Makefile:182,195` (remove `go build ./apps/api`), `.github/workflows/ci.yml` only if it references the deleted Go files

**Interfaces:**

- Produces: the verification doc (diff table: Go capability -> Python equivalent or "legacy/unreachable, not ported") and exit-code-gated script reused by the final gate (Task 24).

- [ ] **Step 1: Write the verification script (fails loud, prints denominators)**

```bash
#!/usr/bin/env bash
# scripts/verify-go-leftovers.sh — prove apps/api Go leftovers are unreachable and pkg/auth has other importers.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
go_files=$(git ls-files 'apps/api/*.go' 'apps/api/**/*.go' | wc -l)
echo "apps/api go files examined: ${go_files}"
[ "${go_files}" -gt 0 ] || { echo "FAIL: zero files examined (already deleted? update doc)"; exit 1; }
# 1. no main package => cannot produce a binary
if grep -lE '^package main$' $(git ls-files 'apps/api/*.go' 'apps/api/**/*.go'); then echo "FAIL: main package found"; exit 1; fi
# 2. nothing outside apps/api imports it
imp=$(grep -rln 'penguintechinc/nest/apps/api' --include='*.go' . | grep -v '^./apps/api/' | wc -l)
echo "external importers of apps/api: ${imp}"; [ "${imp}" -eq 0 ]
# 3. pkg/auth importers (must stay: other services)
echo "pkg/auth importer dirs:"; grep -rln 'nest/pkg/auth' --include='*.go' . | xargs -n1 dirname | sort -u | tee /tmp/pkgauth-importers.txt
n=$(wc -l < /tmp/pkgauth-importers.txt); echo "pkg/auth importer dirs examined: ${n}"; [ "${n}" -gt 0 ]
```

(Use the session scratchpad instead of `/tmp/` for the temp file when running.)

- [ ] **Step 2: Run it** — `bash scripts/verify-go-leftovers.sh`. Expected: PASS with `apps/api go files examined: 10`, `external importers: 0`, `pkg/auth importer dirs examined: >=9` (anomaly-detector, audit-service, cost-calculator, data-indexer, iceberg-catalog, intelligence-engine, ldap-sync, policy-engine, schema-service at plan time).

- [ ] **Step 3: Write the diff doc.** Table columns: Go file | capability | Python equivalent | verdict. Required rows and verdicts (verify each by reading the file before writing the verdict; if any verdict below is wrong, STOP and report — do not delete):

  - `middleware/auth.go`, `rbac.go` (gin JWT + role checks) -> `penguin-aaa` + `auth/authz.py` (Task 3/4): **superseded**; role-name branching is forbidden by policy, not ported.
  - `controllers/auth.go` (Login/Logout/Me/CreateUser, sha256 password hashing in `models/user.go`), `controllers/teams.go` (teams CRUD, members): **legacy gin/gorm user-management surface with no router/main — unreachable; not ported.** User/team management belongs to the auth service (penguin-aaa/ Track C), flagged as an open gap in the doc ("hub-api owns `users` per PII boundary: a user/team management API is NOT in Part 1").
  - `resources_controller.go`, `models.go` (gorm `Resource`, stats, connection-info): **legacy pre-CRD resource API, unreachable;** its useful read paths are covered by `data-resources` (Group 1); `GetResourceStats`/`GetConnectionInfo` have no Python equivalent -> listed under "not ported, no caller found" with the grep evidence.
  - `pkg/auth` (265+133 LoC + tests): **keep** — 9 other Go services import it; it is deleted with each importer's own track, not Track A. The gateway's own use ends with its deletion.

- [ ] **Step 4: Delete the dead Go leftovers and fix the Makefile**, run `go build ./... 2>&1 | tail` (expect no new errors vs `git stash` baseline) and `make -n build | grep -c apps/api` (expect 0 references to `go build ./apps/api`).

- [ ] **Step 5: Commit** — `git add -A scripts docs apps/api Makefile && git commit -m "chore(api): verify and remove dead Go leftovers; document pkg/auth retention"`.

---

### Task 2: Dependency probe, pins, and Protocol adapters

**Files:**

- Create: `scripts/probe-penguin-libs.sh`, `apps/api/adapters/{__init__,limiter,http,validation}.py` (only for packages that fail the probe), `apps/api/tests/test_deps.py`
- Modify: `apps/api/requirements.in`, `apps/api/requirements.txt` (recompiled)

**Interfaces:**

- Produces (always, whether library or adapter): `adapters.validation.validate_resource_id(value: str) -> str` (raises `ValueError`; regex `^[a-zA-Z0-9_-]+$` — the gateway `validResourceID` SSRF guard), `validate_dns_label(value: str) -> str` (DNS-1123, <=63), `adapters.limiter.RateLimiter` Protocol: `async def allow(self, key: str, *, cost: int = 1) -> RateDecision`, `@dataclass(slots=True, frozen=True) class RateDecision: allowed: bool; limit: int; remaining: int; reset_epoch: int`, `adapters.http.HttpClient` Protocol: `async def get_json(self, url: str, *, headers: Mapping[str, str] | None = None, timeout_s: float = 10.0) -> HttpResult`, `@dataclass(slots=True, frozen=True) class HttpResult: status: int; body: object`.

- [ ] **Step 1: Failing test**

```python
# apps/api/tests/test_deps.py
import importlib
import pytest

REQUIRED = ["penguin_aaa.middleware.asgi", "penguin_aaa.authn.oidc_rp", "quart_schema", "opentelemetry.sdk.metrics"]

@pytest.mark.parametrize("mod", REQUIRED)
def test_required_modules_import(mod: str) -> None:
    importlib.import_module(mod)

def test_validation_adapter_blocks_ssrf_ids() -> None:
    from adapters.validation import validate_resource_id, validate_dns_label
    assert validate_resource_id("tenant-1_a") == "tenant-1_a"
    for bad in ["a/b", "a b", "..", "a?x=1", "", "a\n"]:
        with pytest.raises(ValueError):
            validate_resource_id(bad)
    assert validate_dns_label("orders-db") == "orders-db"
    for bad in ["Orders", "a" * 64, "-a", "a-", "a..b"]:
        with pytest.raises(ValueError):
            validate_dns_label(bad)
```

- [ ] **Step 2:** `cd apps/api && python3 -m pytest tests/test_deps.py -v` -> FAIL (`ModuleNotFoundError`).
- [ ] **Step 3: Probe script.** `scripts/probe-penguin-libs.sh` (`set -euo pipefail`) runs `pip index versions <pkg>` for each of `penguin-aaa penguin-limiter penguin-http penguin-validation penguin-utils penguin-pydantic` against `${PIP_INDEX_URL:-}`/org index, prints `FOUND name version` / `MISSING name`, and prints the denominator (6). Run it; record the result in the Task 1 notes doc. For each FOUND package, pin it in `requirements.in` (exact version) and DO NOT write an adapter; for each MISSING one, write only that adapter module implementing the interface above (limiter adapter wraps the existing token bucket in `middleware/ratelimit.py`; http adapter wraps `aiohttp` with the SSRF guard applied by callers; validation adapter implements the two functions). Add `quart-schema==0.25.0`, `penguin-aaa==0.2.1`, `penguin-utils==0.3.0`, `opentelemetry-exporter-otlp-proto-http`, `opentelemetry-instrumentation-asgi`, `grpcio-tools` (pinned to the existing grpcio version).
- [ ] **Step 4:** `uv pip compile apps/api/requirements.in --generate-hashes -o apps/api/requirements.txt && uv pip install --require-hashes -r apps/api/requirements.txt` then rerun the test -> PASS; `pip-audit -r apps/api/requirements.txt` clean (record any ignore with reason).
- [ ] **Step 5: Commit** — `build(api): pin penguin-aaa/quart-schema/otel; add library-shaped adapters where libs unavailable`.

---

### Task 3: Scope matcher + Quart `require_scope` + `Principal`

**Files:**

- Create: `apps/api/auth/{__init__,scopes,authz}.py`, `apps/api/dto/problem.py`, `apps/api/tests/auth/test_scopes.py`, `apps/api/tests/oracles/go_scope_rule.py`

**Interfaces:**

- Produces:

```python
# auth/scopes.py
def has_scope(granted: Iterable[str], required: str) -> bool: ...
"""Go semantics: grant "r:a" satisfies required "R:A" iff (a == A or a == "admin") and (r == R or r == "*");
grants not of the form "x:y" (exactly one colon) are ignored, EXCEPT the legacy super-grant "nest:*:admin"."""
LEGACY_SCOPE_ALIASES: Mapping[str, frozenset[str]]  # {"dataresources:read": {"nest:dataresource:read"}, "dataresources:write": {"nest:dataresource:write"}, "dataresources:admin": {"nest:dataresource:delete"}}
# dto/problem.py
@dataclass(slots=True, frozen=True)
class Problem: code: str; message: str; requestId: str; docsUrl: str
class ProblemError(Exception):
    def __init__(self, status: int, code: str, message: str) -> None: ...
# auth/authz.py
@dataclass(slots=True, frozen=True)
class Principal: sub: str; tenant: str; scopes: tuple[str, ...]; tier: str; teams: tuple[str, ...]
def current_principal() -> Principal: ...          # raises ProblemError(401, "nest.auth.unauthenticated") if absent
def require_scope(scope: str) -> Callable[[F], F]: ...  # sets fn.__required_scope__ = scope; 403 "nest.auth.scope_denied"
async def tenant_path_guard() -> None: ...         # before_request: view_args["tenant_id"] != principal.tenant -> ProblemError(403, "nest.auth.tenant_mismatch")
```

- Oracle (test-only): `go_scope_rule.derive(method: str, path: str) -> str | None` reimplementing `services/gateway/internal/middleware/scope.go` (GET/HEAD/OPTIONS->read, POST/PUT/PATCH->write, DELETE->admin, other->None; resource = segment after `tenants/{tid}/` else first segment after `/api/v1/`).

- [ ] **Step 1: Failing tests**

```python
# apps/api/tests/auth/test_scopes.py
import pytest
from auth.scopes import has_scope

@pytest.mark.parametrize("granted,required,ok", [
    (["*:read"], "databases:read", True),
    (["*:read"], "databases:write", False),          # read wildcard never grants write
    (["databases:admin"], "databases:write", True),  # admin action covers all actions on that resource
    (["databases:admin"], "engines:read", False),    # no cross-resource escalation
    (["*:admin"], "anything:delete", False),         # "delete" is not an action; DELETE maps to admin
    (["analytics:write"], "databases:write", False),
    (["a:b:c"], "a:b", False),                       # malformed (2 colons) ignored
    (["nest:*:admin"], "dataresources:write", True), # legacy super-grant preserved
    (["nest:dataresource:delete"], "dataresources:admin", True),  # legacy alias
    (["nest:dataresource:read"], "dataresources:write", False),
    ([], "x:read", False),
    ([""], "x:read", False),
])
def test_has_scope(granted: list[str], required: str, ok: bool) -> None:
    assert has_scope(granted, required) is ok
```

```python
# apps/api/tests/auth/test_oracle.py  (oracle self-test so it cannot silently rot)
from oracles.go_scope_rule import derive

@pytest.mark.parametrize("m,p,exp", [
    ("GET", "/api/v1/tenants/t1/databases", "databases:read"),
    ("DELETE", "/api/v1/tenants/t1/databases/x", "databases:admin"),
    ("POST", "/api/v1/query", "query:write"),
    ("PUT", "/api/v1/objects/r/b/k", "objects:write"),
    ("TRACE", "/api/v1/query", None),
])
def test_derive(m: str, p: str, exp: str | None) -> None:
    assert derive(m, p) == exp
```

- [ ] **Step 2:** `python3 -m pytest tests/auth -v` -> FAIL (module missing).
- [ ] **Step 3: Implement** per Interfaces. `require_scope` wraps `async` handlers only (assert `inspect.iscoroutinefunction` at decoration time -> `TypeError`), reads `g.principal` (set in Task 4), emits metric `nest_hub_auth_denied_total{reason}` through `obs.metrics.auth_denied(reason)` (stub no-op until Task 7), logs with `structlog` at INFO (`scope_denied`, never token/raw scopes list beyond count).
- [ ] **Step 4:** tests PASS; `mypy --strict apps/api/auth apps/api/dto`.
- [ ] **Step 5: Commit** — `feat(api): wildcard-aware ScopeMatcher, Principal, require_scope`.

---

### Task 4: ASGI auth stack (penguin-aaa) + claims bridge + tenant hoist

**Files:**

- Create: `apps/api/auth/stack.py`, `apps/api/tests/auth/test_stack.py`
- Modify: `apps/api/app.py` (create_app: build stack, `before_request` bridge, `ProblemError` handler, drop per-route `auth_middleware()` calls as routes migrate), `apps/api/middleware/tenant.py` (reduce to `get_claims()`/`get_tenant()` shims reading `g.principal`; remove `parse_token`, `_get_jwks_keys`), `apps/api/tests/conftest.py` (re-point JWKS patch fixture at the new RP; keep `_mint_token`)

**Interfaces:**

- Consumes: Task 3 types; `penguin_aaa.middleware.asgi.OIDCAuthMiddleware(app, rp, public_paths=...)`, `penguin_aaa.middleware.tenant.TenantMiddleware(app, required=True)`, `penguin_aaa.authn.oidc_rp.OIDCRelyingParty.from_env()`.
- Produces: `def build_asgi_stack(app: Quart, *, rp: Any, limiter: RateLimiter | None, public_paths: frozenset[str]) -> None` (sets `app.asgi_app`); `PUBLIC_PATHS = frozenset({"/health","/ready","/metrics","/saml/metadata","/saml/acs"})`; `before_request` copies `scope["state"]["claims"]` into `g.principal: Principal` and `g.request_id`. `create_app(store=None, *, repo: CrdRepository | None = None, limiter: RateLimiter | None = None, rp: Any | None = None) -> Quart`.

- [ ] **Step 1: Failing tests** (real ASGI path through `app.test_client()` — assert first that `Quart.__call__` routes through `app.asgi_app`, otherwise use `httpx.ASGITransport(app=app)`):

```python
# apps/api/tests/auth/test_stack.py
import pytest
from app import create_app
from conftest import _mint_token

@pytest.fixture
async def client():
    app = create_app()
    async with app.test_client() as c:
        yield c

async def test_missing_bearer_is_401(client):
    r = await client.get("/api/v1/tenants/t1/data-resources")
    assert r.status_code == 401

async def test_public_paths_need_no_token(client):
    for p in ("/health", "/ready", "/metrics", "/saml/metadata"):
        assert (await client.get(p)).status_code != 401

@pytest.mark.parametrize("path_tenant", ["T1", "t1/", "%74%31", "t2", "..", "t1%2f..%2ft2"])
async def test_tenant_lookalikes_never_cross_tenant(client, path_tenant):
    tok = _mint_token("u", "t1", "free", ["*:admin"])
    r = await client.get(f"/api/v1/tenants/{path_tenant}/data-resources",
                         headers={"Authorization": f"Bearer {tok}"})
    assert r.status_code in (403, 404)     # never 200

async def test_same_tenant_ok_and_tenant_taken_from_jwt(client):
    tok = _mint_token("u", "t1", "free", ["*:read"])
    r = await client.get("/api/v1/tenants/t1/data-resources", headers={"Authorization": f"Bearer {tok}",
                                                                         "X-Tenant": "t2"})
    assert r.status_code == 200

async def test_options_preflight_needs_no_token(client):
    r = await client.options("/api/v1/tenants/t1/data-resources",
                             headers={"Origin": "https://x", "Access-Control-Request-Method": "GET"})
    assert r.status_code in (200, 204)

async def test_unknown_method_is_405_not_500(client):
    tok = _mint_token("u", "t1", "free", ["*:admin"])
    r = await client.open("/api/v1/tenants/t1/data-resources", method="TRACE",
                          headers={"Authorization": f"Bearer {tok}"})
    assert r.status_code == 405
```

- [ ] **Step 2:** run -> FAIL.
- [ ] **Step 3: Implement.** Stack order outermost->innermost: OTel (Task 7 hook, no-op now) -> RateLimit (Task 9 hook) -> `OIDCAuthMiddleware(public_paths)` -> `TenantMiddleware(required=True)` -> Quart. CORS preflight (`OPTIONS` with `Access-Control-Request-Method`) is answered before auth by a tiny ASGI wrapper `CorsMiddleware(allowed_origins=env NEST_CORS_ORIGINS, default none)`. The RP must enforce RS256/ES256 only (no `none`/HS\*), `iss`, `aud`, `exp`, `nbf`; if `OIDCRelyingParty` does not, subclass it in `auth/rp.py` to add the check (Task 6 fuzzer is the arbiter). `tenant_path_guard` registered as the first `before_request`. Remove `middleware/ratelimit` call from `auth_middleware`. Existing tests that mint tokens keep working; fix the conftest JWKS fixture so the RP resolves the test JWKS.
- [ ] **Step 4:** `python3 -m pytest apps/api/tests -x -q` (whole existing suite must still pass — the existing data-resource tests are the regression net for this refactor) -> PASS.
- [ ] **Step 5: Commit** — `feat(api): penguin-aaa ASGI auth stack, claims bridge, hoisted tenant guard`.

---

### Task 5: Go recorders — auth-matrix corpus + per-route goldens (parity oracle)

**Files:**

- Create: `services/gateway/internal/middleware/authmatrix_dump_test.go`, `services/gateway/internal/handler/golden_dump_test.go`, `apps/api/tests/golden/gateway/auth_matrix.json`, `apps/api/tests/golden/gateway/routes/*.json`, `scripts/record-gateway-goldens.sh`

**Interfaces:**

- Produces `auth_matrix.json`: `[{"case": str, "token_kind": str, "method": str, "path": str, "status": int, "www_authenticate": str|null, "scope_decision": "allow"|"deny"}]` (corpus size printed by the script). `routes/<family>__<op>__<case>.json`: `{"request": {"method","path","body","scopes","tenant"}, "response": {"status": int, "headers": {"Location"?}, "body": object}}`.

- [ ] **Step 1: Write the recorder tests** (Go, build tag `record` so normal `go test` never writes files). Auth corpus cases (`token_kind`): `valid`, `expired`, `not_yet_valid` (nbf future), `wrong_iss`, `wrong_aud`, `bad_signature`, `alg_none`, `alg_hs256`, `truncated`, `empty_bearer`, `no_header`, `basic_scheme`, `missing_tenant`, `missing_scope`, `scope_wildcard_read_on_write`, `scope_admin_action`, `scope_cross_resource`; cross-product with representative routes (one per family + each method class). Reuse `k8s_test_helpers_test.go` fake client for the route goldens: for every CRD route family (storage, databases, engines, warehouses, dataresources) record list (empty / 2 items / `limit=1&offset=1`), get (found/404), create (202 / 409 / 400 missing name / 400 missing type / 400 wrong-kind type), delete (202 / 404), tenant mismatch (403).
- [ ] **Step 2: Run** `scripts/record-gateway-goldens.sh` (`set -euo pipefail`; runs `go test -tags record ./services/gateway/...`; prints `auth cases: N`, `route goldens: M`; fails if either is 0). Commit the JSON.
- [ ] **Step 3: Verify determinism** — run twice, `git diff --exit-code apps/api/tests/golden` (no diff; sort keys, strip timestamps/UIDs).
- [ ] **Step 4: Commit** — `test(gateway): record auth-matrix corpus and route goldens for the Python fold`.

---

### Task 6: Auth-matrix fuzzer + scope-table oracle (BLOCKING CI gates)

**Files:**

- Create: `apps/api/tests/auth/test_auth_matrix.py`, `apps/api/tests/auth/test_scope_table.py`, `apps/api/tests/auth/deviations.py`
- Modify: `.github/workflows/ci.yml` (add the two files to the required job; no `|| true`)

**Interfaces:**

- Consumes: Task 5 corpus; `oracles.go_scope_rule.derive`; every route's `__required_scope__` (via `app.url_map` + `app.view_functions`).
- Produces: `deviations.APPROVED: tuple[Deviation, ...]` with `@dataclass(slots=True, frozen=True) class Deviation: id: str; case: str; go: int; hub: int; reason: str`.

- [ ] **Step 1: Failing tests**

```python
# apps/api/tests/auth/test_auth_matrix.py
import json, pathlib
import pytest
from app import create_app
from tests.auth.deviations import APPROVED
from conftest import mint_for_kind   # builds each token_kind; add to conftest in this task

CORPUS = json.loads((pathlib.Path(__file__).parents[1] / "golden/gateway/auth_matrix.json").read_text())

def test_corpus_is_nonempty_and_counted():
    print(f"auth-matrix cases examined: {len(CORPUS)}")
    assert len(CORPUS) >= 60, "zero/too-few cases examined = FAIL"

@pytest.mark.parametrize("c", CORPUS, ids=lambda c: f"{c['case']}|{c['method']} {c['path']}")
async def test_matches_go(c):
    app = create_app();
    async with app.test_client() as cl:
        headers = mint_for_kind(c["token_kind"])
        r = await cl.open(c["path"], method=c["method"], headers=headers)
    dev = next((d for d in APPROVED if d.case == c["case"]), None)
    expected = dev.hub if dev else c["status"]
    assert r.status_code == expected, f"{c['case']}: go={c['status']} hub={r.status_code}"
    assert (r.headers.get("WWW-Authenticate") is not None) == (c["www_authenticate"] is not None)
    decision = "allow" if r.status_code < 400 else "deny"
    assert decision == c["scope_decision"] or dev
```

```python
# apps/api/tests/auth/test_scope_table.py
from oracles.go_scope_rule import derive
from app import create_app
GATEWAY_ROUTES = 38   # authed gateway routes served by Part 1 + parked Part 2 stubs excluded below

def test_every_gateway_route_scope_equals_old_derived_rule():
    app = create_app(); checked = 0
    for rule in app.url_map.iter_rules():
        fn = app.view_functions[rule.endpoint]
        scope = getattr(fn, "__required_scope__", None)
        if scope is None or not rule.rule.startswith("/api/v1/") or rule.rule in LEGACY_LIFECYCLE:
            continue
        for m in rule.methods - {"HEAD", "OPTIONS"}:
            exp = derive(m, rule.rule.replace("<tenant_id>", "t").replace("<name>", "n"))
            assert scope == exp or (rule.rule, m) in APPROVED_SCOPE_DEVIATIONS, (rule.rule, m, scope, exp)
            checked += 1
    print(f"scope-table routes examined: {checked}")
    assert checked >= 40
```

(Define `LEGACY_LIFECYCLE` = the existing Python-only routes — snapshot/restore/introspect/migrate/operations/snapshots/protection-policies/search-pools/cost-report/anomalies/catalog/versions — and `APPROVED_SCOPE_DEVIATIONS = {}` initially; both live in `deviations.py`.)

- [ ] **Step 2:** run -> FAIL (failures list real divergences; this is expected).
- [ ] **Step 3:** Fix hub-side differences in the RP/stack until only genuine, justified deviations remain; add each to `APPROVED` with a reason. Known expected entry: `Deviation("DEV-AUTH-01", "missing_tenant", go=401, hub=403, "penguin-aaa TenantMiddleware + security.md: missing tenant -> 403 (Go returned 401)")`. Any other deviation needs the orchestrator's approval — stop and report instead of allow-listing silently. (Gateway-route scope assertions turn green progressively as Tasks 12–23 add routes; until then the test asserts only already-registered routes — the final gate Task 24 asserts `checked == 38 + the Part-1 subset` explicitly.)
- [ ] **Step 4:** PASS with printed denominators; deliberately break one decorator scope locally and confirm the test FAILS (gate can fail), then revert.
- [ ] **Step 5: Commit** — `test(api): blocking auth-matrix fuzzer and scope-table oracle`.

---

### Task 7: OTel three-signal scaffold (logs + metrics + traces)

**Files:**

- Create: `apps/api/obs/{__init__,otel,metrics,logs}.py`, `apps/api/tests/obs/test_otel.py`
- Modify: `apps/api/telemetry.py` (becomes thin shim calling `obs.otel.configure_otel`), `apps/api/logging_config.py` (use `penguintechinc_utils.logging.configure_logging`), `apps/api/auth/stack.py` (OTel outermost layer)

**Interfaces:**

- Produces:

```python
# obs/otel.py
@dataclass(slots=True, frozen=True)
class OtelHandles: tracer_provider: TracerProvider; meter_provider: MeterProvider; logger_provider: LoggerProvider
def configure_otel(*, service_name: str = "nest-hub-api", span_exporter: SpanExporter | None = None,
                   metric_reader: MetricReader | None = None, log_exporter: LogExporter | None = None) -> OtelHandles: ...
# obs/metrics.py  (module-level instruments created lazily from the global meter)
def record_request(method: str, route: str, status: int, seconds: float) -> None   # histogram nest_hub_request_duration_seconds{method,route,status_class}
def record_upstream(kind: str, seconds: float, ok: bool) -> None                   # histogram nest_hub_upstream_duration_seconds{kind=k8s|db|http|module}
def auth_denied(reason: str) -> None                                               # counter nest_hub_auth_denied_total{reason}
def set_probe_gauge(name: str, value: int) -> None                                 # gauge nest_hub_probe_state
def record_payload(kind: str, size_bytes: int) -> None                             # histogram nest_hub_payload_bytes
```

Labels use route _templates_ (`/api/v1/tenants/<tenant_id>/data-resources`), never raw paths/tenant ids.

- [ ] **Step 1: Failing tests** (in-memory exporters from the SDK):

```python
# apps/api/tests/obs/test_otel.py
from opentelemetry.sdk.metrics.export import InMemoryMetricReader
from opentelemetry.sdk.trace.export.in_memory_span_exporter import InMemorySpanExporter
from opentelemetry.sdk._logs.export import InMemoryLogExporter
from obs.otel import configure_otel
from obs import metrics

def test_three_signals_emitted(monkeypatch):
    spans, reader, logs = InMemorySpanExporter(), InMemoryMetricReader(), InMemoryLogExporter()
    configure_otel(span_exporter=spans, metric_reader=reader, log_exporter=logs)
    metrics.record_request("GET", "/api/v1/tenants/<tenant_id>/data-resources", 200, 0.012)
    metrics.auth_denied("scope")
    # exercise a real traced request in the test client here (see next test)
    data = reader.get_metrics_data()
    names = {m.name for rm in data.resource_metrics for sm in rm.scope_metrics for m in sm.metrics}
    assert "nest_hub_request_duration_seconds" in names and "nest_hub_auth_denied_total" in names
    hist = [m for rm in data.resource_metrics for sm in rm.scope_metrics for m in sm.metrics
            if m.name == "nest_hub_request_duration_seconds"][0]
    assert type(hist.data).__name__ == "Histogram"

async def test_request_emits_span_and_log_without_pii():
    ...  # create_app(); GET /health with Authorization header; assert >=1 span named for the route template,
         # >=1 log record, and that no attribute/label/body contains the bearer token or the tenant claim value "t1"
         # in a metric label (tenant goes on spans only as the opaque tenant id attribute "nest.tenant", never PII).

def test_dead_exporter_never_fails_request(monkeypatch):
    monkeypatch.setenv("OTEL_EXPORTER_OTLP_ENDPOINT", "http://127.0.0.1:9")   # nothing listens
    ...  # configure_otel(); 20 requests must return 200 within a 2s total budget
```

Write the two `...` tests fully (the executor must fill real assertions as described; they are not placeholders for design — the assertions are enumerated in the comments).

- [ ] **Step 2:** run -> FAIL.
- [ ] **Step 3: Implement.** `configure_otel` reads only the standard `OTEL_*` env vars (protocol `grpc` default or `http/protobuf`); no endpoint -> no export, instruments still work (so unit tests and local dev run); BatchProcessors with bounded queue (drop oldest) so a dead exporter never blocks; instrument the ASGI app with `opentelemetry-instrumentation-asgi` at the outermost layer; spans around K8s/DB/module calls are added by the tasks that make those calls using a `@traced("kind.op")` helper exported from `obs/otel.py`. `/metrics` (Prometheus) kept via existing `prometheus_client` as secondary.
- [ ] **Step 4:** PASS; `mypy --strict apps/api/obs`.
- [ ] **Step 5: Commit** — `feat(api): OTel logs/metrics/traces scaffold, env-configured, dead-exporter safe`.

---

### Task 8: Local OTLP sink + telemetry smoke gate

**Files:**

- Create: `apps/api/tools/otlp_sink.py`, `scripts/smoke-telemetry.sh`, `apps/api/tests/obs/test_otlp_sink.py`
- Modify: `Makefile` (`smoke-telemetry` target, wired into `smoke-test`)

**Interfaces:**

- Produces: `otlp_sink.py` — gRPC server on an ephemeral port implementing OTLP Logs/Metrics/Trace `Export` (from `opentelemetry-proto`), keeps counters, `GET`-less: on SIGTERM prints a JSON line `{"log_records": n, "metric_points": n, "histograms": n, "spans": n}`. `smoke-telemetry.sh` starts the sink, starts hub-api (`OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:$PORT`) with fakes backing K8s/DB, drives `/health`, one authed `GET .../data-resources`, one `404`, flushes (SIGTERM hub-api, which force-flushes), then asserts each count >= 1.

- [ ] **Step 1: Failing test** — spawn the sink in a thread, send one OTLP export of each signal via the SDK OTLP exporters, assert counters 1/1/1/1; also assert the sink exits non-zero if started with a bound port.
- [ ] **Step 2:** FAIL -> **Step 3:** implement sink + script (`set -euo pipefail`; a sink that fails to start = script FAIL, never a skip; counts always printed; exit 1 on any zero) -> **Step 4:** run `make smoke-telemetry` expecting printed `log_records>=1 metric_points>=1 histograms>=1 spans>=1` and exit 0; then run with exporter env pointing at a closed port and confirm the script FAILS (gate can fail).
- [ ] **Step 5: Commit** — `test(api): OTLP sink and telemetry smoke gate`.

---

### Task 9: Rate limiting on every endpoint

**Files:**

- Modify: `apps/api/middleware/ratelimit.py` (delegate), `apps/api/auth/stack.py` (RateLimit layer between OTel and auth)
- Create: `apps/api/auth/ratelimit_layer.py`, `apps/api/tests/test_ratelimit_layer.py`

**Interfaces:**

- Consumes: `adapters.limiter.RateLimiter` (or `penguin_limiter`) from Task 2.
- Produces: `class RateLimitMiddleware: def __init__(self, app: ASGIApp, limiter: RateLimiter, *, tenant_limit: LimitSpec, ip_limit: LimitSpec)`, `@dataclass(slots=True, frozen=True) class LimitSpec: burst: int; per_second: float`. Key = `tenant:<claims.tenant>` once authenticated else `ip:<client ip>` (before auth runs, so the layer sits OUTSIDE auth and keys on IP; a second per-tenant check runs in `before_request` after the principal exists). Probes (`/health`, `/ready`, `/metrics`) use the IP bucket with `NEST_RL_PROBE_BURST` (default 1000) — never exempt.

- [ ] **Step 1: Failing tests**

```python
async def test_unauthenticated_flood_is_limited_per_ip(app_with_limit):   # ip burst=5
    codes = [(await c.get("/health")).status_code for _ in range(8)]
    assert codes[:5] == [200]*5 and 429 in codes[5:]

async def test_429_has_retry_headers_and_problem_body(...):
    r = await flood(); assert r.status_code == 429
    assert int(r.headers["Retry-After"]) >= 1 and (await r.get_json())["code"] == "nest.rate_limit.exceeded"

async def test_tenants_have_independent_buckets(...):  # t1 exhausted, t2 still 200

async def test_concurrent_requests_never_exceed_burst(...):
    results = await asyncio.gather(*[c.get(url, headers=auth_t1) for _ in range(50)])   # burst 10
    assert sum(r.status_code == 200 for r in results) == 10
```

- [ ] **Step 2:** FAIL -> **Step 3:** implement (the concurrency test is the atomicity check — limiter `allow` must be lock-protected / atomic) -> **Step 4:** PASS, plus `nest_hub_rate_limited_total{scope}` counter assertion -> **Step 5: Commit** `feat(api): per-tenant + per-IP rate limiting on every endpoint`.

---

### Task 10: OpenAPI scaffold — quart-schema, Problem DTO, generator, drift test, spectral, authed docs

**Files:**

- Create: `apps/api/tools/gen_openapi.py`, `apps/api/tests/test_openapi_drift.py`, `.spectral.yaml` (if absent), `scripts/gen-openapi.sh`
- Modify: `apps/api/app.py` (`QuartSchema(app, openapi_path=..., docs_path=...)`, global 4xx/5xx `Problem` response registration), `openapi/v1.yaml` (generated; Task 24 finalizes), `Makefile` (`make openapi`, `make lint` runs `spectral lint openapi/v1.yaml`)

**Interfaces:**

- Produces: `gen_openapi.generate(app: Quart) -> dict[str, Any]` (OpenAPI 3.1 dict); `scripts/gen-openapi.sh` writes `openapi/v1.yaml`; `test_openapi_drift` asserts (a) every non-excluded Quart rule is in the spec and vice versa, (b) every operation has a 2xx response schema, (c) `security` present on all but `PUBLIC_PATHS`, (d) `deprecated: true` on every `/dataresources` path (alias), (e) committed `openapi/v1.yaml` == regenerated. `PENDING_SCHEMA: frozenset[tuple[str, str]]` allowlist (legacy lifecycle routes) shrinks to empty in Task 15 — the test fails if an entry is already schema-covered (no stale allowlist).

- [ ] **Step 1: Failing test**

```python
def test_spec_and_routes_agree():
    app = create_app(); spec = generate(app)
    spec_ops = {(p, m.upper()) for p, item in spec["paths"].items() for m in item if m in {"get","post","put","patch","delete"}}
    app_ops = {(_oas_path(r.rule), m) for r in app.url_map.iter_rules() if r.rule.startswith("/api/") for m in r.methods - {"HEAD","OPTIONS"}}
    print(f"drift: spec ops={len(spec_ops)} app ops={len(app_ops)}")
    assert app_ops and spec_ops == app_ops

async def test_docs_routes_require_auth():
    async with create_app().test_client() as c:
        assert (await c.get("/openapi.json")).status_code == 401      # hub-api has no login endpoint: login is the external OIDC IdP
        assert (await c.get("/docs")).status_code == 401
```

- [ ] **Step 2:** FAIL -> **Step 3:** implement; docs/openapi routes are NOT in `PUBLIC_PATHS` (spec: unauthenticated callers see only the login endpoint — hub-api has none, so they see nothing; noted in the OpenAPI `info.description`) -> **Step 4:** `bash scripts/gen-openapi.sh && npx --no-install spectral lint openapi/v1.yaml` PASS; drift test PASS -> **Step 5: Commit** `feat(api): quart-schema OpenAPI generation, drift test, authed docs`.

---

### Task 11: Infra routes (health, real ready, metrics, SAML metadata, SAML ACS 501) + module registry + health prober

**Files:**

- Create: `apps/api/blueprints/{__init__,infra,saml}.py`, `apps/api/modules/{__init__,registry,health_prober}.py`, `apps/api/dto/infra.py`, `apps/api/tests/test_infra.py`, `apps/api/tests/test_prober.py`
- Modify: `apps/api/app.py` (remove inline `/health`,`/ready`,`/metrics`; register blueprints; `before_serving`/`after_serving` start/stop prober)

**Interfaces:**

- Produces:

```python
# dto/infra.py
@dataclass(slots=True, frozen=True) class HealthDTO: status: str
@dataclass(slots=True, frozen=True) class ReadyCheck: name: str; ok: bool; detail: str
@dataclass(slots=True, frozen=True) class ReadyDTO: status: str; checks: list[ReadyCheck]
# modules/registry.py  — shared deliverable Part 2 plugs into
@dataclass(slots=True, frozen=True)
class Module: name: str; blueprint: Blueprint | None; startup: Callable[[Quart], Awaitable[None]] | None; worker: Callable[[], Awaitable[None]] | None
def register(module: Module) -> None; def all_modules() -> tuple[Module, ...]
# modules/health_prober.py
@dataclass(slots=True, frozen=True) class ProbeTarget: tenant: str; name: str; tcp: str | None; http: str | None
class HealthProber:
    def __init__(self, repo: CrdRepository, *, interval_s: float = 30.0) -> None
    async def run(self) -> None          # loop; each cycle: list targets from CRD status.endpoints, tcp/http reachability (2s timeout), set_probe_gauge, never raises
    async def probe_once(self) -> list[ProbeResult]
```

Routes: `GET /health` -> `200 HealthDTO("ok")`; `GET /ready` -> `200`/`503 ReadyDTO` with checks `control_db` (a `SELECT 1` via penguin-dal in `to_thread`, 2s timeout) and `k8s_api` (`list namespaces` limit 1, 2s timeout); `GET /metrics` Prometheus text; `GET /saml/metadata` static SP metadata XML (content-type `application/samlmetadata+xml`, copied from `services/gateway/internal/auth/saml.go:33`); `POST /saml/acs` -> `501` Problem `nest.saml.not_implemented` (regression: gateway returned 501/503).

- [ ] **Step 1: Failing tests**

```python
async def test_ready_is_503_when_k8s_unreachable(app_factory):
    app = app_factory(repo=FailingRepo(Unavailable("boom")))
    r = await (await app.test_client()).get("/ready")
    body = await r.get_json()
    assert r.status_code == 503 and {c["name"]: c["ok"] for c in body["checks"]} == {"control_db": True, "k8s_api": False}

async def test_ready_does_not_hang_on_slow_dependency(app_factory):      # dependency sleeps 10s
    t0 = time.monotonic(); r = await client.get("/ready")
    assert r.status_code == 503 and time.monotonic() - t0 < 4

async def test_saml_acs_is_explicit_501(client):
    r = await client.post("/saml/acs", data="SAMLResponse=x")            # regression: stub-to-501
    assert r.status_code == 501 and (await r.get_json())["code"] == "nest.saml.not_implemented"

async def test_saml_metadata_xml(client): ...  # 200, content-type contains xml, body parses with defusedxml

async def test_prober_never_raises_and_sets_gauge(fake_repo_with_two_targets, monkeypatch):
    results = await HealthProber(fake_repo_with_two_targets).probe_once()
    assert len(results) == 2   # denominator printed
```

- [ ] **Step 2:** FAIL -> **Step 3:** implement; add `defusedxml` pin if used -> **Step 4:** PASS; `make smoke-telemetry` still green -> **Step 5: Commit** `feat(api): infra routes, real readiness, SAML 501, module registry, health prober task`.

---

## Group 1 — dataresources

### Task 12: `CrdRepository` + type sets (K8s access layer)

**Files:**

- Create: `apps/api/k8s/{__init__,kinds,repository}.py`, `apps/api/dto/kinds.py`, `apps/api/tests/fakes.py` (`FakeCrdRepository`), `apps/api/tests/test_kinds.py`, `apps/api/tests/test_repository.py`, `apps/api/tests/kind/test_repository_kind.py` (marker `kind`)

**Interfaces:**

- Produces:

```python
# k8s/kinds.py  (Go sets from apis/v1; deviations noted)
STORAGE_TYPES   = frozenset({"pvc/block","pvc/file","filesystem","nfs","object","iscsi"})
DATABASE_TYPES  = frozenset({"postgres","keyvalue","mariadb","mysql"})            # DEV-K8S-01: +mariadb,mysql (in categories.yaml, unreachable in Go)
ENGINE_TYPES    = frozenset({"kafka","rockfs","clickhouse","search","vector","timeseries","valkey-stream"})  # DEV-K8S-02: +valkey-stream
WAREHOUSE_TYPES = frozenset({"warehouse/trino","lakehouse/iceberg"})
KIND_TYPES: Mapping[str, frozenset[str]]  # {"resources": STORAGE, "databases": ..., "engines": ..., "warehouses": ..., "dataresources": all}
# k8s/repository.py
@dataclass(slots=True, frozen=True)
class DataResourceView: name: str; namespace: str; type: str; klass: str; tenant: str; phase: str; ha: bool; endpoints: dict[str, str] | None; health: dict[str, str] | None
@dataclass(slots=True, frozen=True)
class CreateSpec: name: str; type: str; klass: str; size: str | None; ha: bool
@dataclass(slots=True, frozen=True)
class PatchSpec: size: str | None; ha: bool | None; klass: str | None
class RepoError(Exception); class NotFound(RepoError); class AlreadyExists(RepoError); class TenantMismatch(RepoError); class Unavailable(RepoError)
class CrdRepository(Protocol):
    async def list(self, tenant: str) -> list[DataResourceView]
    async def get(self, tenant: str, name: str) -> DataResourceView
    async def create(self, tenant: str, spec: CreateSpec) -> DataResourceView
    async def patch(self, tenant: str, name: str, patch: PatchSpec) -> DataResourceView
    async def delete(self, tenant: str, name: str) -> None
class KubeCrdRepository:   # group nest.penguintech.io/v1, plural dataresources, namespace == tenant, label nest.penguintech.io/tenant=<tenant>,
    def __init__(self, api: CustomObjectsApi, *, field_manager: str = "nest-hub-api", timeout_s: float = 5.0) -> None
```

`create` writes `spec.origination: managed`, `spec.tenant: tenant`, label above, `spec.size.storage` if size. `get`/`delete` verify `spec.tenant == tenant` else `TenantMismatch`. `patch` is a server-side-apply merge patch with `fieldManager=nest-hub-api` and `force=False` (a conflict with another manager -> `Unavailable("ssa conflict")`, never silently forced). Every call: `asyncio.to_thread` + `asyncio.wait_for(timeout_s)` -> `Unavailable` on timeout; wrapped in `@traced("k8s.<op>")` and `record_upstream("k8s", ...)`.

- [ ] **Step 1: Failing tests**

```python
# test_kinds.py
from categories import all_types
from k8s.kinds import KIND_TYPES
def test_every_known_type_is_routable_exactly_once():
    kinds = [KIND_TYPES[k] for k in ("resources","databases","engines","warehouses")]
    union = frozenset().union(*kinds)
    assert union == all_types()
    assert sum(len(k) for k in kinds) == len(union)        # disjoint

# test_repository.py  (against a recording fake CustomObjectsApi)
async def test_create_sets_tenant_label_namespace_and_manager(fake_api):
    repo = KubeCrdRepository(fake_api)
    await repo.create("t1", CreateSpec("db1", "postgres", "std", "10Gi", False))
    call = fake_api.created[0]
    assert call.namespace == "t1" and call.body["metadata"]["labels"]["nest.penguintech.io/tenant"] == "t1"
    assert call.body["spec"]["tenant"] == "t1" and call.body["spec"]["origination"] == "managed"

async def test_get_foreign_tenant_object_is_tenant_mismatch(fake_api_with_object_owned_by("t2")):
    with pytest.raises(TenantMismatch): await KubeCrdRepository(api).get("t1", "x")

async def test_timeout_maps_to_unavailable_without_blocking_loop(slow_api):   # sleeps 10s in thread
    t0 = time.monotonic()
    with pytest.raises(Unavailable): await KubeCrdRepository(slow_api, timeout_s=0.2).list("t1")
    assert time.monotonic() - t0 < 1

async def test_patch_conflict_is_not_forced(conflicting_api):
    with pytest.raises(Unavailable): await KubeCrdRepository(conflicting_api).patch("t1","x",PatchSpec("20Gi",None,None))
    assert conflicting_api.patch_calls[0].force is False
```

Kind test (`pytest -m kind`, runs in CI job with a kind cluster and the CRD applied from `config/crd/`): create -> get -> patch -> list -> delete round-trip, and a second tenant namespace cannot see the object. Per `testing.md`, delete the cluster first for the smoke run.

- [ ] **Step 2:** FAIL -> **Step 3:** implement -> **Step 4:** unit PASS; `make test-kind` PASS -> **Step 5: Commit** `feat(api): CrdRepository with SSA field manager, tenant verification, kind type sets`.

---

### Task 13: dataresources routes — canonical kebab + deprecated aliases + real PATCH

**Files:**

- Create: `apps/api/blueprints/dataresources.py`, `apps/api/dto/dataresource.py`, `apps/api/tests/test_dataresources_routes.py`, `apps/api/tests/test_dataresources_parity.py`
- Modify: `apps/api/app.py` (register)

**Interfaces:**

- Consumes: `CrdRepository`, `require_scope`, `Principal`, `evaluate_category_gate`, `category_for_type`, `emit_audit`, `validate_dns_label`.
- Produces DTOs (Go field names; `class` serialised via `PenguinModel` alias):

```python
class GatewayDataResource(PenguinModel):  # fields: name, namespace, type, class_ (alias "class"), tenant, phase, ha (omit if false), endpoints|None, health|None
class Pagination: limit: int; offset: int; total: int      # slots dataclass
class DataResourceList: dataresources: list[GatewayDataResource]; count: int; tenant: str; pagination: Pagination
class CreateDataResourceRequest: name: str; type: str; class_: str = ""; size: str = ""; ha: bool = False   # alias "class"
class PatchDataResourceRequest: size: str | None = None; ha: bool | None = None; class_: str | None = None
class AcceptedDataResource: status: str; dataresource: GatewayDataResource
class Accepted: status: str
```

Routes (one function each, two `add_url_rule`s: canonical `/api/v1/tenants/<tenant_id>/data-resources[/<name>]` + alias `/api/v1/tenants/<tenant_id>/dataresources[/<name>]` flagged `deprecated`; the alias `Deprecation: true` + `Link: <canonical>; rel="successor-version"` response headers; BOTH serve the Go-parity shape above — the existing store-backed kebab handlers/shape are reconciled in Task 14/15):

| Method   | Scope                 | Success                                                                                                             | Errors                                                                                                                                                                                                       |
| -------- | --------------------- | ------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| GET list | `dataresources:read`  | 200 `DataResourceList` (`limit` default 50, 1..200 else default; `offset`>=0 else 0; in-memory slice)               | 503 `Unavailable`                                                                                                                                                                                            |
| GET one  | `dataresources:read`  | 200 `GatewayDataResource`                                                                                           | 404 `nest.dataresource.not_found`, 403 on `TenantMismatch`                                                                                                                                                   |
| POST     | `dataresources:write` | 202 `AcceptedDataResource` + `Location: /api/v1/tenants/{tid}/data-resources/{name}` (alias path -> alias Location) | 400 invalid name (DNS label)/missing type/unknown type/body not JSON; 409 `AlreadyExists`; 402-style gate: flag off -> 403 `nest.gate.flag_disabled`, tier -> 402 `nest.gate.tier_required` (existing codes) |
| PATCH    | `dataresources:write` | **real**: 202 `AcceptedDataResource` after `repo.patch` (fixes Go stub)                                             | 400 empty patch / invalid size; 404; 409 on SSA conflict                                                                                                                                                     |
| DELETE   | `dataresources:admin` | 202 `Accepted("accepted")`                                                                                          | 404; 403 mismatch                                                                                                                                                                                            |

Request body cap 1 MiB (`MAX_CONTENT_LENGTH`) -> 413. `legacy scope aliases` apply (Task 3). Audit `emit_audit` on create/patch/delete outcome success|failure.

- [ ] **Step 1: Failing tests**

```python
@pytest.mark.parametrize("prefix", ["data-resources", "dataresources"])
async def test_create_get_list_patch_delete_roundtrip(client, repo, prefix):
    h = auth("t1", ["*:read", "*:write", "*:admin"])
    r = await client.post(f"/api/v1/tenants/t1/{prefix}", json={"name":"orders","type":"postgres","class":"std","size":"10Gi"}, headers=h)
    assert r.status_code == 202 and r.headers["Location"].endswith(f"/{prefix}/orders")
    assert (await r.get_json())["dataresource"]["class"] == "std"
    assert (await client.get(f"/api/v1/tenants/t1/{prefix}/orders", headers=h)).status_code == 200
    r = await client.patch(f"/api/v1/tenants/t1/{prefix}/orders", json={"size":"20Gi"}, headers=h)
    assert r.status_code == 202 and repo.objects[("t1","orders")].size == "20Gi"     # PATCH really mutates
    assert (await client.delete(f"/api/v1/tenants/t1/{prefix}/orders", headers=h)).status_code == 202

async def test_alias_is_deprecated_header(client): ...   # Deprecation: true on dataresources, absent on data-resources

@pytest.mark.parametrize("qs,exp_limit,exp_offset", [("", 50, 0), ("limit=0", 50, 0), ("limit=-1", 50, 0), ("limit=201", 50, 0),
                                                     ("limit=abc", 50, 0), ("limit=2&offset=1", 2, 1), ("offset=-5", 50, 0)])
async def test_pagination_clamps_like_go_never_500(client, seeded3, qs, exp_limit, exp_offset): ...

async def test_offset_beyond_total_is_empty_page(...): ...

@pytest.mark.parametrize("body", ["not json", "{}", '{"name":"a"}', '{"name":"UPPER","type":"postgres"}', '{"name":"%s","type":"postgres"}' % ("a"*64), '{"name":"ok","type":"bogus"}'])
async def test_create_validation_is_400_before_any_k8s_call(client, repo, body):
    r = await client.post("/api/v1/tenants/t1/data-resources", data=body, headers={**auth("t1",["*:write"]), "Content-Type":"application/json"})
    assert r.status_code == 400 and repo.calls == []

async def test_oversized_body_413(client): ...    # 2 MiB
async def test_create_conflict_409(client, repo): ...
async def test_response_field_set_is_exact(client, seeded3):   # security.md regression: no extra fields
    item = (await (await client.get("/api/v1/tenants/t1/data-resources", headers=h)).get_json())["dataresources"][0]
    assert set(item) <= {"name","namespace","type","class","tenant","phase","ha","endpoints","health"}

async def test_cross_tenant_negatives(client): ...   # every verb on /tenants/t2 with a t1 token -> 403, repo.calls == []
async def test_scope_denied_read_only_token_cannot_write(client): ...  # 403, repo untouched

def test_gateway_golden_parity(client, golden):     # parametrized over tests/golden/gateway/routes/dataresources__*.json
    ...  # replay request, assert status + body equality modulo documented fixes (PATCH now real, 202 body for PATCH differs: allow-listed)
```

- [ ] **Step 2:** FAIL -> **Step 3:** implement (handlers thin: validate -> authorize -> repo -> DTO; spans/`record_upstream` already in repo) -> **Step 4:** PASS (print golden count; zero goldens examined = FAIL); drift test now includes these paths -> **Step 5: Commit** `feat(api): dataresources routes (kebab + deprecated aliases), real PATCH`.

---

### Task 14: `K8sStore` adapter — one source of truth for the legacy kebab lifecycle handlers

**Files:**

- Create: `apps/api/k8s/store_adapter.py`, `apps/api/tests/test_k8s_store.py`
- Modify: `apps/api/main.py` (`STORE_BACKEND=k8s|sql|memory`; in-cluster default `k8s`), `apps/api/store/__init__.py`

**Interfaces:**

- Produces: `class K8sStore(Store)` composing `CrdRepository` (data-resource methods: `list_data_resources`, `create_data_resource`, `get_data_resource`, `delete_data_resource`, `update_data_resource`, `update_data_resource_health`, `count_data_resources`) over CRDs and delegating operations/snapshots/policies/search-pools to an inner `SQLStore`/`MemoryStore`. `DataResourceRecord <-> DataResourceView` mapping is lossy only in fields the legacy shape never carried (documented in the docstring).

Context for the executor: the legacy `handlers/dataresource.py` stays the implementation behind the legacy lifecycle routes (snapshot/restore/introspect/migrate) which depend on `Store`; this adapter ensures a resource created via `POST .../dataresources` (Go shape) is visible to `GET .../data-resources/<n>/snapshot` flows and vice versa — one truth, no dual-write.

- [ ] **Step 1: Failing tests** — (a) contract test: run the existing `tests/test_store.py` data-resource cases parametrized over `K8sStore(FakeCrdRepository, MemoryStore())`; (b) `test_create_via_repo_visible_via_store` and `test_create_via_store_visible_via_repo_with_tenant_label`.
- [ ] **Step 2:** FAIL -> **Step 3:** implement -> **Step 4:** PASS, full legacy suite green -> **Step 5: Commit** `feat(api): K8sStore adapter so legacy lifecycle handlers share the CRD source of truth`.

---

### Task 15: Retrofit schemas on legacy lifecycle routes (finish `@validate_response` coverage)

**Files:**

- Create: `apps/api/dto/legacy.py`, `apps/api/tests/test_legacy_field_sets.py`
- Modify: `apps/api/app.py` (move legacy route registrations into `blueprints/legacy.py`), `apps/api/handlers/*.py` (return DTOs not `jsonify(dict)`), `apps/api/tests/test_openapi_drift.py` (empty `PENDING_SCHEMA`)

**Interfaces:**

- Produces slots DTOs mirroring today's JSON exactly (no wire change): `DataResourceRecordDTO` (the 22 keys of `DataResourceRecord.to_dict`), `ListEnvelope[T]` (`items`, `meta{count,version}`), `OperationDTO`, `SnapshotDTO`, `ProtectionPolicyDTO`, `SearchPoolDTO`, `CatalogDTO`, `VersionsDTO`, `CostReportDTO`, `AnomaliesDTO` — field sets copied from the current handlers; each route gains `@validate_response(<DTO>, <status>)` and `@require_scope` with the **existing legacy scope string unchanged** (they have no Go counterpart; exempt from the Go-rule oracle via `LEGACY_LIFECYCLE`).

- [ ] **Step 1: Failing tests** — for each legacy route: snapshot the current response key set into the test as a literal (`assert set(body) == {...}` / `set(item) == {...}`), plus one `test_no_pending_schema_routes` asserting `PENDING_SCHEMA == frozenset()`.
- [ ] **Step 2:** FAIL (pending allowlist non-empty) -> **Step 3:** implement route-by-route -> **Step 4:** whole legacy suite + drift PASS -> **Step 5: Commit** `refactor(api): DTO + validate_response on legacy lifecycle routes; empty pending-schema list`.

---

## Group 2 — storage resources

### Task 16: `resources` (storage) routes + import/export fail-loud 501

**Files:**

- Create: `apps/api/blueprints/resources_by_kind.py` (factory used by Tasks 16–18), `apps/api/dto/resources.py`, `apps/api/tests/test_resources_by_kind.py` (parametrized over families as they land)
- Modify: `apps/api/app.py`

**Interfaces:**

- Produces the shared factory (so Tasks 17–18 only add a config row):

```python
@dataclass(slots=True, frozen=True)
class KindFamily:
    path: str            # "resources" | "databases" | "engines" | "warehouses"
    list_key: str        # response list key (== Go: "resources" | "databases" | "engines" | "warehouses"; read from golden)
    item_key: str        # create-response key (read from golden)
    scope_resource: str  # same as path
    types: frozenset[str]
    create_class_field: str   # "storageClass" for resources, "class" for others (Go parity); both accept "class"
def build_family_blueprint(family: KindFamily) -> Blueprint
```

Routes per family: `GET list` (`<fam>:read`, filter by `types`, 200 `{<list_key>: [...], count, tenant}`), `GET one` (404 if not found **or type not in family** — Go parity), `POST` (`<fam>:write`; 400 `type is not a <fam> type` when type outside family; 202 + Location `/api/v1/tenants/{tid}/<fam>/{name}`; gate evaluated with `category_for_type(type)`), `DELETE` (`<fam>:admin`, 202). Storage-only: `POST .../resources/<name>/import|export` (`resources:write`) -> **`501` Problem `nest.resource.import_not_implemented` / `export_not_implemented`** after validating body (`source` required -> 400, as Go) — Go returned `202` + fake `operationId` with no job; failing loudly per policy (approved deviation DEV-STUB-01, regression tests below).

- [ ] **Step 1: Failing tests**

```python
FAMILIES = [("resources", "volume-ish", "pvc/block", "postgres")]   # (family, ok_type, wrong_type)

async def test_storage_create_rejects_database_type(client):
    r = await client.post("/api/v1/tenants/t1/resources", json={"name":"v1","type":"postgres"}, headers=auth("t1",["*:write"]))
    assert r.status_code == 400 and "not a resources type" in (await r.get_json())["message"] or r.status_code == 400

async def test_storage_list_filters_by_kind(client, repo_with_mixed):    # 1 pvc/block + 1 postgres -> only the block returned
async def test_get_of_wrong_kind_is_404(client, repo_with_mixed): ...
async def test_storage_create_accepts_storageClass_and_class(client): ...   # both keys map to spec.class
async def test_import_is_501_regression(client):   # DEV-STUB-01
    r = await client.post("/api/v1/tenants/t1/resources/v1/import", json={"source":"s3://x"}, headers=auth("t1",["*:write"]))
    assert r.status_code == 501 and (await r.get_json())["code"] == "nest.resource.import_not_implemented"
async def test_import_without_source_is_400(client): ...
async def test_export_is_501_regression(client): ...
def test_storage_golden_parity(client, golden): ...      # resources__* goldens (list/get/create/delete/403)
async def test_cross_tenant_negative_every_verb(client): ...
```

- [ ] **Step 2:** FAIL -> **Step 3:** implement factory + storage family -> **Step 4:** PASS, drift test green -> **Step 5: Commit** `feat(api): storage resources routes via by-kind factory; import/export fail loudly (501)`.

---

## Group 3 — databases, engines, warehouses

### Task 17: `databases` family

**Files:** Modify `apps/api/blueprints/resources_by_kind.py` (config row), `apps/api/app.py`; Create `apps/api/tests/test_databases_routes.py`.

**Interfaces:** `KindFamily(path="databases", types=DATABASE_TYPES, ...)`; create request `{name, type, class}`; scopes `databases:read|write|admin`.

- [ ] **Step 1: Failing tests** — the Task 16 shared parametrized suite (list-filter, get-wrong-kind 404, create wrong type 400, create gated flag-off 403 / tier 402, delete 202/404, cross-tenant negatives, goldens `databases__*`) now parametrized with `databases`; plus `test_mariadb_and_mysql_are_served_here` pinning DEV-K8S-01.
- [ ] **Step 2:** FAIL -> **Step 3:** add config row -> **Step 4:** PASS -> **Step 5: Commit** `feat(api): databases routes`.

### Task 18: `engines` + `warehouses` families

**Files:** Modify `apps/api/blueprints/resources_by_kind.py`, `apps/api/app.py`; Create `apps/api/tests/test_engines_warehouses_routes.py`.

**Interfaces:** `KindFamily("engines", ENGINE_TYPES)`, `KindFamily("warehouses", WAREHOUSE_TYPES)`; scopes `engines:*`, `warehouses:*`.

- [ ] **Step 1: Failing tests** — shared suite parametrized over both + `test_valkey_stream_is_served_under_engines` (DEV-K8S-02) + `test_clickhouse_is_engines_not_warehouses` (Go parity) + goldens `engines__*`, `warehouses__*` + `test_kind_sets_cover_all_types` (Task 12) re-run.
- [ ] **Step 2:** FAIL -> **Step 3:** add rows -> **Step 4:** PASS; scope-table oracle now covers 12 + 4 more routes (print count) -> **Step 5: Commit** `feat(api): engines and warehouses routes`.

---

## Group 4 — metering / billing

### Task 19: `metering` + `billing` via `modules/cost`

**Files:**

- Create: `apps/api/modules/cost.py`, `apps/api/blueprints/metering.py`, `apps/api/dto/meter.py`, `apps/api/tests/test_metering.py`
- Modify: `apps/api/handlers/cost.py` (becomes a thin caller of `modules.cost` — remove its own aiohttp proxy), `apps/api/app.py`

**Interfaces:**

- Produces:

```python
class CostSource(Protocol):
    async def usage(self, tenant: str) -> MeterReport
    async def summary(self, tenant: str) -> BillingSummary
@dataclass(slots=True, frozen=True) class MeterReport: tenant: str; items: list[MeterItem]
@dataclass(slots=True, frozen=True) class MeterItem: resource: str; unit: str; quantity: float; cost: float
@dataclass(slots=True, frozen=True) class BillingSummary: tenant: str; period: str; total: float; currency: str
class UpstreamCostSource:   # INTERIM: HttpClient to COST_CALCULATOR_URL (default http://nest-cost-calculator:8091), tenant validated with validate_resource_id (SSRF guard), 30s timeout
```

Routes: `GET /api/v1/tenants/<tenant_id>/metering` (`metering:read`) -> `200 MeterReport`; `GET .../billing` (`billing:read`) -> `200 BillingSummary`; upstream failure -> `502` `nest.upstream.unavailable` (Go parity: `502 upstream unavailable`); non-2xx upstream -> same status surfaced as problem; invalid tenant id format -> 400. The existing `/cost-report` routes keep serving through the same module.

**Flag for orchestrator:** the spec says this group "collapses into the cost module"; the cost-calculator logic itself (a Go service) is brain-module internals owned by its own spec. Part 1 ships the module interface + the interim upstream source so the routes can cut over; swapping `UpstreamCostSource` for the in-process calculator is a Part 2/brain-module change behind the same `CostSource` Protocol (no route/API change).

- [ ] **Step 1: Failing tests**

```python
async def test_metering_ok(client, fake_cost_source):
    r = await client.get("/api/v1/tenants/t1/metering", headers=auth("t1", ["metering:read"]))
    assert r.status_code == 200 and set((await r.get_json())) == {"tenant", "items"}

async def test_billing_requires_billing_scope_not_metering(client):
    r = await client.get("/api/v1/tenants/t1/billing", headers=auth("t1", ["metering:read"]))
    assert r.status_code == 403

async def test_upstream_down_is_502_not_500(client, down_cost_source): ...
async def test_ssrf_tenant_id_rejected_before_any_http_call(client, spy_http):   # tenant "a/../b" blocked by tenant path guard first; direct module call with "a/b" raises ValueError
async def test_slow_upstream_times_out_without_blocking_loop(...): ...
def test_metering_golden_parity(...): ...   # none recorded (Go proxied raw upstream JSON) -> assert documented-shape test instead
```

- [ ] **Step 2:** FAIL -> **Step 3:** implement; spans `module.cost` + `record_upstream("http", ...)` -> **Step 4:** PASS; scope oracle adds 2 routes -> **Step 5: Commit** `feat(api): metering and billing routes via cost module`.

---

## Group 8 — data-access (query, objects, volumes) + gRPC (Group 9 SAML ACS = Task 11)

### Task 20: Endpoint resolver module + `POST /query` + `GET /volumes/{resource}`

**Files:**

- Create: `apps/api/modules/endpoint_resolver.py`, `apps/api/blueprints/data_access.py`, `apps/api/dto/data_access.py`, `apps/api/tests/test_data_access_query_volumes.py`
- Modify: `apps/api/app.py`

**Interfaces:**

- Produces:

```python
@dataclass(slots=True, frozen=True)
class ResolvedEndpoint: resource: str; tenant: str; type: str; native_endpoint: str | None; protocols: tuple[str, ...]; phase: str
async def resolve_endpoint(repo: CrdRepository, tenant: str, resource: str) -> ResolvedEndpoint   # in-process (replaces the Go HTTP hop to nest-api); NotFound/Unavailable propagate
class QueryRequest: resource: str; sql: str = ""; command: str = ""; parameters: dict[str, str] = field(default_factory=dict)
class QueryHandle: tenant: str; resource: str; native_endpoint: str; protocols: list[str]; message: str
class VolumeInfo: resource: str; tenant: str; type: str; phase: str; native_endpoint: str | None
```

Routes: `POST /api/v1/query` (`query:write`, tenant from JWT) -> `200 QueryHandle` (the "use the native driver at this endpoint" handle — Go returned this message with no endpoint; hub-api now resolves and returns the real endpoint; `resource` required -> 400; resource absent -> 404; `phase != ready` -> 409 `nest.resource.not_ready`; endpoint missing -> `503`). `GET /api/v1/volumes/<resource>` (`volumes:read`) -> `200 VolumeInfo` (404 when absent or not in `STORAGE_TYPES`). hub-api never executes SQL (data plane) — a regression test asserts a `sql` payload is never forwarded anywhere.

- [ ] **Step 1: Failing tests** — happy path both routes; missing `resource` 400; unknown 404; not-ready 409; tenant isolation (resource owned by t2 -> 404 for t1, never leaked); `test_query_does_not_execute_sql` (spy on all outbound calls == 0); scope `query:write` vs `volumes:read` separation; cross-resource scope escalation (`analytics:write` cannot call `/query`).
- [ ] **Step 2:** FAIL -> **Step 3:** implement -> **Step 4:** PASS -> **Step 5: Commit** `feat(api): endpoint resolver, query handle, volume info`.

### Task 21: Object routes — presigned URL / 307 / explicit 501

**Files:**

- Create: `apps/api/modules/presign.py`, `apps/api/tests/test_objects.py`
- Modify: `apps/api/blueprints/data_access.py`, `apps/api/dto/data_access.py`

**Interfaces:**

- Produces:

```python
class ObjectAccessBackend(Protocol):          # implemented later by the Rust object-streaming service client (P2a)
    async def presign(self, ep: ResolvedEndpoint, bucket: str, key: str, method: Literal["GET","PUT"], ttl_s: int) -> str | None   # None = backend cannot presign
    def redirect_url(self, ep: ResolvedEndpoint, bucket: str, key: str) -> str | None
class NoObjectBackend:  # default today: presign()/redirect_url() raise ObjectBackendUnavailable
class PresignedLink: url: str; method: str; expires_in: int
```

Routes (`/api/v1/objects/<resource>/<bucket>/<path:key>`): `GET` (`objects:read`) / `PUT` (`objects:write`) -> if backend presigns: `200 PresignedLink`; elif backend has redirect: `307` + `Location` (no body bytes); else **`501`** Problem `nest.objects.streaming_service_unavailable`. `DELETE` (`objects:admin`) -> control op: resolve endpoint then `ObjectAccessBackend.delete` if available else `501` (Go returned a fake `204`: DEV-STUB-02). Key/bucket validated (no `..`, no leading `/`, length <= 1024, bucket DNS-ish) -> 400. TTL from `NEST_PRESIGN_TTL_S` (default 300, max 3600). hub-api never reads or writes object bytes — regression test: request bodies on `PUT` are not read (assert `request.get_data` not awaited / body ignored).

- [ ] **Step 1: Failing tests** — default (no backend) GET/PUT/DELETE all `501` with the problem code (regression DEV-STUB-02); with a `FakeBackend` presigning: `200` link (`expires_in<=3600`); backend redirect-only: `307` with `Location` and no body; key traversal `../x`, `%2e%2e`, empty key, 1025-char key -> 400; cross-tenant (resource owned by t2) -> 404; scopes (`objects:read` cannot PUT).
- [ ] **Step 2:** FAIL -> **Step 3:** implement -> **Step 4:** PASS -> **Step 5: Commit** `feat(api): object access handles (presign/307) with explicit 501 until Rust streaming service exists`.

### Task 22: gRPC data-access services with per-method scopes

**Files:**

- Create: `proto/nest/v1/data_access.proto`, `apps/api/grpc_gen/` (generated by `scripts/gen-proto.sh`, committed), `apps/api/auth/grpc_authz.py`, `apps/api/tests/test_grpc_data_access.py`
- Modify: `apps/api/grpc_server.py` (register services, interceptors: OTel -> penguin-aaa `OIDCAuthInterceptor` -> `ScopeInterceptor`), `Makefile` (`make proto`)

**Interfaces:**

- Proto (field numbers net-new; mirrors the Go structs — package `nest.v1`):

```proto
service QueryService  { rpc Execute (QueryRequest) returns (QueryResponse); }
service ObjectService { rpc Get (ObjectRequest) returns (ObjectResponse); rpc Put (PutRequest) returns (PutResponse); rpc Delete (ObjectRequest) returns (DeleteResponse); }
service VolumeService { rpc Info (VolumeInfoRequest) returns (VolumeInfoResponse); }
message QueryRequest { string resource = 1; string sql = 2; string command = 3; map<string,string> parameters = 4; }
message QueryResponse { repeated string rows = 1; int64 affected = 2; string error = 3; string native_endpoint = 4; }
```

(Other messages: copy the field sets from `services/gateway/internal/service/{object,volume}_service.go`.)

- **Method -> scope map (binding; approved deviation DEV-GRPC-01, Go had none):**

| RPC                                   | Required scope        | hub-api behaviour                                                                                                                                                                                                                         |
| ------------------------------------- | --------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `nest.v1.QueryService/Execute`        | `query:write`         | resolve endpoint in-process, return handle (`native_endpoint`), `rows` empty, never executes SQL                                                                                                                                          |
| `nest.v1.ObjectService/Get`           | `objects:read`        | **UNIMPLEMENTED** — bytes path stays Rust; hub-api answers `UNIMPLEMENTED` with detail `served by object-streaming service` (ingress/mesh routes this method to Rust; authz scope documented for the Rust service to enforce identically) |
| `nest.v1.ObjectService/Put`           | `objects:write`       | **UNIMPLEMENTED** (same)                                                                                                                                                                                                                  |
| `nest.v1.ObjectService/Delete`        | `objects:admin`       | control op: resolve + backend delete, else `UNAVAILABLE`/`UNIMPLEMENTED` with detail (mirrors Task 21)                                                                                                                                    |
| `nest.v1.VolumeService/Info`          | `volumes:read`        | resolve endpoint, return volume info                                                                                                                                                                                                      |
| `grpc.health.v1.Health/*`, reflection | none (public methods) | unchanged                                                                                                                                                                                                                                 |

Interceptor semantics: missing/non-Bearer -> `UNAUTHENTICATED`; missing tenant -> `UNAUTHENTICATED` ("token missing tenant claim", Go parity); scope missing -> `PERMISSION_DENIED`; tenant always from claims, never from the request message.

- [ ] **Step 1: Failing tests** (real in-process `grpc.aio` server + channel, no mocks of the interceptor):

```python
@pytest.mark.parametrize("method,scope", [("Query/Execute","query:write"),("Object/Delete","objects:admin"),("Volume/Info","volumes:read")])
async def test_scope_required_per_method(grpc_channel, method, scope): ...       # token without scope -> PERMISSION_DENIED; with -> OK
async def test_wildcard_and_admin_semantics_match_http(...): ...               # "*:write" ok for Execute; "*:read" not
async def test_get_put_are_unimplemented_not_buffered(grpc_channel):
    with pytest.raises(grpc.aio.AioRpcError) as e: await stub.Get(ObjectRequest(resource="r", bucket="b", key="k"), metadata=bearer("objects:read"))
    assert e.value.code() == grpc.StatusCode.UNIMPLEMENTED
async def test_unauthenticated_cases(grpc_channel): ...                         # no metadata, "Basic x", garbage, expired, missing tenant
async def test_health_is_public(grpc_channel): ...
async def test_tenant_comes_from_jwt_not_message(...): ...                      # message resource owned by t2 -> NOT_FOUND
def test_scope_map_is_total():                                                  # every RPC in the generated descriptors has an entry in GRPC_SCOPES
    assert set(all_rpc_full_names()) - PUBLIC == set(GRPC_SCOPES)
```

- [ ] **Step 2:** FAIL -> **Step 3:** run `make proto`; implement (`GRPC_SCOPES: Mapping[str, str]` in `auth/grpc_authz.py`) -> **Step 4:** PASS; `mypy --strict` excluding generated code via per-module override -> **Step 5: Commit** `feat(api): gRPC data-access services with per-method OIDC scopes`.

---

## Cutover & final gate

### Task 23: Weighted ingress split, tenant-sticky routing, SLO check, rollback runbook

**Files:**

- Create: `k8s/helm/nest-gateway/templates/ingress-split.yaml`, `scripts/cutover-slo-check.sh`, `docs/runbooks/trackA-cutover.md`, `k8s/helm/nest-gateway/tests/ingress-split_test.yaml` (helm-unittest)
- Modify: `k8s/helm/nest-gateway/values.yaml` (+ `values-{alpha,beta,prod}.yaml`): `cutover.groups.<group>.hubApiWeight` (0..100, per path-prefix family: `dataresources`, `resources`, `databases`, `engines`, `warehouses`, `metering`, `data-access`), `k8s/helm/nest-api` `Service` exposes port 8080/50051 for hub-api

**Interfaces:**

- Produces: for each group, two Ingress objects (Go gateway backend and hub-api backend) using the NGINX canary annotations `nginx.ingress.kubernetes.io/canary: "true"`, `canary-weight: "<n>"`, **plus** tenant-sticky selection via `canary-by-header: X-Nest-Tenant-Bucket` where an edge snippet sets the header from `hash(JWT tenant) % 1000 < weight*10` (so one tenant never flaps); single-annotation rollback = set `hubApiWeight: 0`. Routes for groups 5–7 (Part 2) and gRPC `ObjectService/Get|Put` are pinned to the Go/Rust backend (`hubApiWeight` fixed 0, documented). Reads-before-writes: per-group values `hubApiWeightRead`/`hubApiWeightWrite` select by method (`GET|HEAD` vs others) with write weight capped <= read weight (helm `fail` guard).
- `cutover-slo-check.sh <group>`: queries Prometheus for the soak window, **prints sample counts**, fails if samples == 0, 5xx rate delta > 0.5%, p95 latency regression > 20%, or `nest_hub_auth_denied_total` rate deviates > 2x from the Go baseline.

- [ ] **Step 1: Failing helm-unittest** — asserts: weight 0 -> canary annotation weight `"0"`; weight 10 -> `"10"`; write weight > read weight -> render fails; groups 5–7 never canary; both ingresses share host/path prefix; rollback (set 0) changes exactly one value.
- [ ] **Step 2:** `helm unittest k8s/helm/nest-gateway` FAIL -> **Step 3:** implement -> **Step 4:** PASS + `helm template ... | kubectl apply --dry-run=server` (against kind) + script run against a stub Prometheus returning zero samples must FAIL -> **Step 5: Commit** `feat(gateway): weighted tenant-sticky ingress split, SLO check, cutover runbook`.

### Task 24: Final gate — coverage, static analysis, contract, container, scope/route totals

**Files:**

- Modify: `apps/api/pytest.ini` (`--cov=. --cov-branch --cov-fail-under=90`, markers `kind`), `apps/api/Dockerfile` (hash-pinned install, `uv pip install --require-hashes`), `Makefile` (`make api-gate`), `.github/workflows/ci.yml` (job runs `make api-gate`, no masking)
- Create: `apps/api/tests/test_final_totals.py`

- [ ] **Step 1: Failing totals test**

```python
EXPECTED_PART1_GATEWAY_ROUTES = 38 - 8        # 38 authed gateway routes minus groups 5-7 (indexer x3, policy, evidence, intelligence, predictive-drive, anomaly)
def test_part1_gateway_routes_all_served_with_explicit_scope():
    app = create_app(); served = {(r.rule, m) for r in app.url_map.iter_rules() for m in r.methods - {"HEAD","OPTIONS"}}
    gw = {(p, m) for (p, m) in GATEWAY_ROUTE_TABLE_PART1 if (p, m) in served}     # table lives in tests/oracles/gateway_routes.py (43 entries, group-tagged)
    print(f"gateway routes served: {len(gw)}/{len(GATEWAY_ROUTE_TABLE_PART1)}")
    assert len(gw) == len(GATEWAY_ROUTE_TABLE_PART1) == EXPECTED_PART1_GATEWAY_ROUTES
    for p, m in gw: assert getattr(app.view_functions[_endpoint(app, p, m)], "__required_scope__", None)
def test_every_route_has_validate_response_and_rate_limit(): ...      # introspect view metadata; unauth routes covered by the IP bucket
def test_alias_paths_all_deprecated(): ...                              # alias-removal DEFERRED: both styles must still serve
```

(The Part-1 gateway route table: infra 5 incl. SAML, dataresources 5 x2 path styles counted as one gateway route each, resources 6, databases 4, engines 4, warehouses 4, metering 2, data-access 5 -> verify the arithmetic against the inventory when writing `gateway_routes.py` and fix the constant; the assertion is the arbiter.)

- [ ] **Step 2:** FAIL -> **Step 3:** wire the gate target running, in order and stopping on first failure: `ruff check --fix apps/api && ruff format --check apps/api` -> `mypy --strict apps/api` -> `bandit -r apps/api -ll` -> `pip-audit -r apps/api/requirements.txt` -> `bash scripts/verify-go-leftovers.sh` (updated expectations after Task 1 deletion) -> `pytest -m "not kind"` with coverage -> `make test-kind` -> `scripts/gen-openapi.sh && git diff --exit-code openapi/v1.yaml && spectral lint openapi/v1.yaml` -> `make smoke-telemetry` -> `docker build` (rootless check: `docker run --rm img id -u` != 0) + `trivy image`/`hadolint`. Each prints its denominator; none uses `|| true`.
- [ ] **Step 4:** run `make api-gate` end to end on a clean venv built from the hashed requirements (`uv venv -p 3.13 .venv`). Expected: all PASS, coverage >= 90, totals printed. Then flip one assertion (e.g. delete a `@require_scope`) and confirm the gate FAILS; revert.
- [ ] **Step 5: Commit** — `test(api): Track A Part 1 final gate (coverage, static analysis, contract, container)`; push; open PR into the release branch (description lists the approved deviations table below and the Part-2 split).

---

## Approved Deviations Register (binding; anything not listed is a bug)

| ID          | Deviation                                                                      | Why                                                      | Pinned by              |
| ----------- | ------------------------------------------------------------------------------ | -------------------------------------------------------- | ---------------------- |
| DEV-AUTH-01 | Missing `tenant` claim -> `403` (Go `401`)                                     | penguin-aaa + security.md; existing Python already `403` | Task 6 `deviations.py` |
| DEV-GRPC-01 | gRPC per-method OIDC scopes (Go none)                                          | ratified security upgrade                                | Task 22                |
| DEV-STUB-01 | Import/export `501` (Go fake `202`)                                            | fail-loud rule                                           | Task 16                |
| DEV-STUB-02 | Object `GET/PUT/DELETE` `501` until Rust streaming service (Go fake 200/204)   | ratified                                                 | Task 21                |
| DEV-STUB-03 | SAML ACS explicit `501`                                                        | ratified                                                 | Task 11                |
| DEV-STUB-04 | `PATCH dataresources` now real (Go no-op `202`)                                | fail-loud / spec §2                                      | Task 13                |
| DEV-K8S-01  | `mariadb`,`mysql` served under `/databases`                                    | Go oversight; categories.yaml SSOT                       | Tasks 12, 17           |
| DEV-K8S-02  | `valkey-stream` served under `/engines`                                        | same                                                     | Tasks 12, 18           |
| DEV-API-01  | `POST /query` returns the resolved native endpoint handle (Go: static message) | real resolve replaces the HTTP hop                       | Task 20                |

## Self-Review (completed)

- **Spec coverage:** §3.1 layout (Tasks 4, 10–11, 13); §3.2 modules (registry Task 11; cost Task 19; groups 5–7 explicitly deferred to Part 2); §3.3 carve-out (Tasks 20–22); §3.4 gating reuse (Tasks 13, 16–18); §4.1–4.6 auth/tenant/scopes/unauth/prober (Tasks 3–6, 11); §5 order + mechanism (Tasks 13–23, 23 cutover); §6 OpenAPI (Task 10, finalized 24); §7 upgrades (Tasks 7–10); §8 test classes (fuzzer 5–6, parity goldens 5 + per family, scope oracle 6, tenant isolation per family, gating, real kind paths 12, drift 10, regression-per-501); §10 items 1–9 incl. item 8 (Task 1) and the alias-removal ruling (Global Constraints, Task 24 test).
- **Placeholders:** none intended; two test bodies in Tasks 7/13/16 are given as enumerated assertions in comments for the executor to write out — treated as acceptable because each assertion is fully specified, but the executor must not leave `...` in committed code.
- **Type consistency:** `CrdRepository`/`DataResourceView`/`CreateSpec`/`PatchSpec` (Task 12) are consumed unchanged in 11, 13, 14, 16–18, 20; `Principal`/`require_scope`/`ProblemError` (Task 3) in all route tasks; `KindFamily` (Task 16) in 17–18; `RateLimiter`/`RateDecision` (Task 2) in 9.
- **Review Focus:** items 1–5 each mapped to a test in Tasks 4, 12, 13, 16, 11/12, 4/6.

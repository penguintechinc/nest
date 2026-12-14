# Track A: `hub-api` (Python/Quart) — Gateway Fold — Design

**Date:** 2026-10-11
**Status:** Design (for review)
**Author:** justin@penguintech.io (with Claude)
**Program spec:** `docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md` (§4 Track A, §2 precedence, §5.6 gating/tenancy, §5.8 read/write split)
**Input:** `.superpowers/track-a-gateway-inventory.md` (43 HTTP routes + 5 gRPC RPCs)
**Scope:** Fold the Go `services/gateway` control-plane surface into the Quart hub-api, as an upgrade (OTel, rate limiting, OpenAPI, response DTOs), with a per-resource-group strangler cutover.

---

## 1. Problem & Goal

The Go `gateway` is the client-facing edge, and it is Go on the zero-Go path (stdlib CVEs, org standard Go 1.25.x effectively security-EOL). It is also security-sensitive (OIDC, scopes, tenant isolation), where the language rule is Rust or Python, never Go. The program spec already decided it is **verified control-plane REST**, not a data edge, so it becomes Python/Quart.

**Goal:** one Quart `hub-api` that serves every control-plane route the gateway serves today, with _identical_ authn/authz outcomes, and adds what the gateway never had: OTel logs/metrics/traces, rate limiting, a published OpenAPI 3.x spec, and schema-bound responses. Brain/governance upstreams that the gateway only proxies collapse into in-process hub-api modules, removing the hop.

**Non-goal:** data-plane byte streaming (stays Rust, §3.3); the brain modules' internal ML design (own specs); policy _enforcement_ (Rust data-plane).

---

## 2. Real Scope (stub / dead-code correction)

The program spec sizes this at ~19.4k Go LoC for the gateway. That is the wrong denominator:

| Component                                                                  | LoC (approx) | Reality                                                                                            | Track A treatment                                                                           |
| -------------------------------------------------------------------------- | ------------ | -------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------- |
| Handlers + middleware (`handler/*`, `middleware/*`, `auth/*`, `service/*`) | ~2.2k        | The real surface: **43 HTTP + 5 gRPC**                                                             | **Ported**                                                                                  |
| `internal/provider/*` (aws/gcp/azure/vultr/cloudflare/generic)             | bulk of 19k  | **Unwired** — only blank-imported in `main.go`, no route reaches it; a duplicate of `pkg/provider` | **Not ported.** Dedup + disposition owned by **P2a** (Rust crate). Deleted with the gateway |
| `internal/healthprobe`                                                     | small        | In-process 30s prober                                                                              | Becomes a hub-api background task (or operator-side; §4.6)                                  |
| `internal/metering`                                                        | small        | Not on any route (dead)                                                                            | Drop unless the cost-calculator brain module needs it                                       |

Many of the 43 routes are **stubs today** (object HTTP x3, `POST /query`, `PATCH dataresource`, import/export x2, `/ready`, `/saml/acs`). Per the fail-loud rule they are **not** copied as 200-with-message: each is either implemented for real or returns an explicit `501`/`503` problem response. The true port is roughly 25 working routes (K8s-CRD CRUD + thin proxies) plus the stubs to finish or fail loudly. Track A's size is dominated by the **brain-module folds** (~7.9k) and the apps/api + pkg/auth fold (4.6k), not by the gateway handlers.

Existing Python: `apps/api/` is **already Quart** (hypercorn, kubernetes client, `ratelimit.py`, `tenant.py`, `audit.py`, `telemetry.py`, `gating.py`/`categories.py`, `handlers/`, gRPC server). It is the **fold target and scaffold**, not a new app. `apps/manager/` is separate and untouched here.

---

## 3. Architecture

```
 client ──► Ingress (weighted per resource group; Go gateway ⇄ hub-api)
                │
                ▼
 hub-api (Quart / hypercorn)
   ASGI:  OTel ─► RateLimiter ─► JWT (penguin-aaa) ─► Tenant (first authz step) ─► route
   route: @require_scope · @validate_request · @validate_response · gate (L1 flag + L2 tier)
        │
        ├─ resource modules ─► K8s API (DataResource CRDs) / penguin-dal (control DB PRIMARY)
        ├─ brain modules (in-process) ─► intelligence · predictive-drive · anomaly · predictor · cost-calculator
        ├─ governance modules (in-process) ─► policy-management · audit/evidence (C1) · metering/billing
        └─ data-access handles ─► resolve endpoint (in-process) ─► mint presigned/redirect ─┐
                                                                                            ▼
                                       Rust object-streaming carve-out (bytes in-line; NOT Quart)
```

### 3.1 App layout

Quart app factory (existing `apps/api/app.py`) with one Blueprint per resource group under `/api/v1`. Handlers are thin: validate → authorize → call a module → return a `@dataclass(slots=True)` DTO. No raw model/CRD object is ever serialized (`security.md` Output Validation).

### 3.2 Modules (collapse targets)

Thin-proxy routes are **not** ported as proxies. Their upstreams are themselves folding into hub-api, so each becomes an in-process module call.

| Gateway route(s)                                                 | Upstream today                 | hub-api module                                                                        | Kind                               |
| ---------------------------------------------------------------- | ------------------------------ | ------------------------------------------------------------------------------------- | ---------------------------------- |
| `GET .../intelligence/recommend`                                 | nest-intelligence-engine:50057 | `brain.intelligence`                                                                  | brain (Enterprise + WaddleAI-flag) |
| `GET .../predictive-drive/risk`                                  | nest-predictive-drive:50059    | `brain.predictive_drive`                                                              | brain                              |
| `GET .../anomaly/current`                                        | nest-anomaly-detector:50061    | `brain.anomaly`                                                                       | brain                              |
| (none on gateway; capacity forecast)                             | predictor                      | `brain.predictor`                                                                     | brain worker                       |
| `GET .../metering`, `GET .../billing`                            | nest-cost-calculator:8091      | `brain.cost` (+ worker)                                                               | brain worker (confirmed brain)     |
| `POST .../policy/evaluate`                                       | nest-policy-engine:50058       | `governance.policy` (management half)                                                 | governance                         |
| `GET /evidence/compliance/{bundle}`                              | static manifest                | `governance.evidence` (C1 audit/compliance)                                           | governance, Enterprise             |
| `GET .../indexer/{catalog,pii-targets}`, `POST .../indexer/scan` | nest-data-indexer:8090         | `brain.classifier` if background scan, else **retained proxy** to P4 query-plane half | split ownership (P4 spec decides)  |

Rules:

- **Brain principle:** brain modules are in-process modules + worker entrypoints of the _one_ hub-api image; never standalone services. Heavier AI integrates WaddleAI (Enterprise, tier-gated).
- **Policy split:** `governance.policy` is **management** (authoring/CRUD against the PRIMARY control DB, §5.8). `POST .../policy/evaluate` today proxies a live-evaluate call; the _enforcement_ half stays Rust, embedded in in-line components reading a DB read replica. hub-api keeps a dry-run/"explain" evaluate for authoring UX only, and must not be a production enforcement path.
- **SSRF guard:** the gateway's `validResourceID` check on proxied ids is kept as a `penguin-validation` validator, even after the proxy dissolves (ids still reach K8s names and URLs).
- **Indexer stays a proxy** (via `penguin-http` `HttpClient`, env-driven URL) until P4 decides the data-indexer split; that is the one retained hop.

### 3.3 Data-plane carve-out (precedence rule)

Precedence row: in-line-of-traffic bytes are **Rust**, regardless of the control plane's language. The inventory finds exactly one in-line byte path:

| Path                                                                                                                          | Verdict                                                                                                                                                                                                                                    |
| ----------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| gRPC `ObjectService/Get`, `/Put` (buffer whole body via `io.ReadAll`, in-line)                                                | **STAYS Rust** — a thin Rust object-streaming service (true streaming, bounded memory), owned/built with **P2a** (`svc-storage`); NOT Quart                                                                                                |
| HTTP `GET`/`PUT /api/v1/objects/{resource}/{bucket}/{key}` (stubs today)                                                      | hub-api does **not** stream. It authenticates/authorizes, resolves the endpoint in-process, and returns a **presigned URL or 307 redirect** to the Rust streaming service / object backend. Fails loudly (`501`) until that service exists |
| gRPC `ObjectService/Delete`, `QueryService/Execute`, `VolumeService/Info`; HTTP `DELETE objects`, `GET volumes`, `POST query` | **Control ops → hub-api** (resolve-endpoint handle, delete, info). Delete may live with Get/Put in the Rust service if that is simpler; spec-time call with P2a                                                                            |
| `resolveEndpoint` (HTTP hop to nest-api today)                                                                                | Collapses to an **in-process lookup**                                                                                                                                                                                                      |

The 5 gRPC RPCs: hub-api keeps a gRPC server (existing `apps/api/grpc_server.py`) for the control RPCs; the unary JWT interceptor gains the same tenant + explicit per-method scope the HTTP side gets (the Go interceptor had no per-method scope check — a parity _upgrade_, flagged in §9).

### 3.4 Gating (already in Python)

`apps/api/gating.py`/`categories.py` already implement the two-layer gate (`evaluate_category_gate`: Layer 1 PostHog `nest.{category}` default OFF with cached fallback; Layer 2 license tier). Track A **reuses it as-is** at every gated route; no re-implementation. Enterprise gates map as: evidence, pii-targets, intelligence/predictive-drive/anomaly -> `get_tier()=="enterprise"` (plus the WaddleAI flag for intelligence), returning `402` as today. Statutory rights stay un-gated. Licensing never reads an env var/CLI bypass (domain-based only).

---

## 4. Auth, Tenant, Scope

### 4.1 Middleware order

`OTel → RateLimiter → penguin-aaa JWT (iss/aud/exp/sig/JWKS, reject missing tenant) → Tenant → @require_scope → handler`. Tenant middleware runs first among authz steps, always.

### 4.2 Tenant

- Tenant is taken from the validated JWT only. For `/tenants/{tid}/...` routes, middleware compares path `tid` to the claim and returns `403` on mismatch, replacing the per-handler `cl.Tenant != tid` repetition (one place, not 30).
- K8s namespace = JWT tenant (as in the gateway's resource handlers). Super-admin/`system` tenant behaviour follows `security.md` (separately issued, audit-logged), not an ad hoc bypass.

### 4.3 Scopes

Replace the path/method heuristic (`middleware/scope.go:60`: resource = path segment, GET→read / POST,PUT,PATCH→write / DELETE→admin, `*` and `admin` wildcards) with an **explicit `@require_scope("resource:action")` per endpoint**. To keep parity, a generated **scope table** (route -> scope derived by the _old_ rule) is the oracle the explicit decorators are tested against; any deliberate deviation (e.g. DELETE `admin` vs OIDC bundle `*:delete`) is listed and approved, not accidental. Wildcard semantics (`*:read`, `resource:admin`) are preserved by the penguin-aaa scope matcher.

### 4.4 Unauthenticated routes

`/health`, `/ready` (now a **real** readiness check: control DB, K8s API reachable), `/metrics`, `/saml/metadata`. `POST /saml/acs`: Enterprise-gated; implemented fresh via a SAML library behind the license tier (currently 501/503 stub) or kept as an explicit `501` until implemented.

### 4.5 Dropped / added

Dropped: custom claims parsing (use `penguin_aaa.authn.jwt.validate_token()`). Added: CORS policy, request logging middleware (structured), SPIFFE/mTLS-ready service identity for downstream calls (machine JWTs where SPIRE isn't live).

### 4.6 Health prober

`internal/healthprobe` (30s in-process prober) becomes a hub-api background task feeding OTel gauges; if it needs cluster-wide privilege it moves to the operator side (decided at plan time, low stakes).

---

## 5. Resource-Group Cutover

### 5.1 Order (lowest risk / least blast radius first)

| #   | Group                                        | Routes                                | Why here                                                                      |
| --- | -------------------------------------------- | ------------------------------------- | ----------------------------------------------------------------------------- |
| 0   | infra + OpenAPI/obs scaffold                 | health, ready, metrics, saml/metadata | Zero tenant data; proves ingress split, OTel, rate-limit                      |
| 1   | dataresources                                | 5                                     | Overlaps existing apps/api `data-resources`; reconcile paths (§6)             |
| 2   | storage resources (+import/export)           | 6                                     | CRD CRUD                                                                      |
| 3   | databases, engines, warehouses               | 12                                    | Same shape as 2: one `dataresource-by-kind` module                            |
| 4   | metering / billing                           | 2                                     | Read-only, collapses into cost module                                         |
| 5   | indexer + policy                             | 4                                     | Policy management half + indexer proxy; depends on C1/P4 decisions            |
| 6   | intelligence / predictive-drive / anomaly    | 3                                     | Needs the brain modules landed; Enterprise-gated                              |
| 7   | evidence                                     | 1                                     | Needs C1 audit/compliance module                                              |
| 8   | data-access (query, objects, volumes) + gRPC | 5 + 5                                 | Last: depends on the Rust object-streaming service (P2a) for redirect targets |
| 9   | SAML ACS                                     | 1                                     | Net-new implementation, Enterprise                                            |

Groups 1–4 are independent of other tracks and can start immediately; groups 5–8 are gated on the module landing noted in the table.

### 5.2 Mechanism

- **Weighted ingress per resource group:** 0.1% → 1% → 10% → 100%, each step held for a soak window with error/latency/auth-deny SLO checks. **Single-annotation rollback** to 100% Go. Both stacks serve during cutover; Go routes are removed per group only after a full soak at 100%.
- **Sticky by tenant:** weight selection hashes the _tenant_, so one tenant never flaps between stacks mid-session.
- **Read vs write:** reads cut over first within each group; writes follow once the read path is at 100% (CRD writes are idempotent but the CRD SSA owner is a single field manager — hub-api uses its own field manager name, §5.7 of the program spec).
- **No dual-write ambiguity:** both stacks write the same CRDs through the K8s API; there is no separate hub-api state to reconcile for these groups.

---

## 6. OpenAPI Reconciliation

- **Gateway publishes none.** Existing `openapi/v1.yaml` (3.1.0, 18 paths) describes the apps/api lifecycle (`/tenants/{tenant_id}/data-resources`, snapshots, restore) — a _different_ surface and **path style** (`data-resources` kebab vs gateway `dataresources`; `{tenant_id}` vs `{tid}`).
- **Decision (proposed):** hub-api's spec is **generated by quart-schema** (source of truth = code), emitted to `openapi/v1.yaml`, spectral-clean in CI. The kebab/`{tenant_id}` style of the existing spec wins (it is the documented public contract); the gateway's `dataresources` paths are served as **deprecated aliases** (same handler, `deprecated: true`) for the cutover so existing clients keep working, then removed in the next minor.
- Net-new groups (databases, engines, warehouses, indexer, policy, billing, intelligence...) are authored from the inventory, versioned under `/api/v1`.
- A **drift test** asserts spec == code (every route in the app is in the spec with a response schema, and vice versa).
- The docs/spec route is wrapped in the penguin-aaa middleware; unauthenticated callers see only the login endpoint.

---

## 7. Upgrades the Gateway Lacks

| Capability          | Gateway            | hub-api                                                                                                                                                      |
| ------------------- | ------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| Logs                | zap, handler-level | `penguin-utils` structured, sanitized; DEBUG-generous                                                                                                        |
| Metrics             | none               | OTel histograms (request latency, upstream/K8s call duration, startup), counters (auth denies by reason), gauges; `/metrics` :9090 secondary                 |
| Traces              | none               | spans for K8s API, DB, module calls, outbound HTTP; context propagated across boundaries                                                                     |
| Rate limiting       | none               | `penguin-limiter` on **every** input endpoint (per-tenant + per-IP for unauthenticated); existing `apps/api/middleware/ratelimit.py` replaced by the library |
| Response validation | raw handler output | `@validate_response` DTO on every endpoint; field-set regression tests                                                                                       |
| OpenAPI             | none               | quart-schema, §6                                                                                                                                             |
| Readiness           | static             | real dependency checks                                                                                                                                       |

OTel endpoint is env-configurable (`OTEL_EXPORTER_OTLP_*`); a dead exporter never fails a request. Smoke test asserts log records ≥1, metric points ≥1, histogram ≥1, spans ≥1 (hub-api calls K8s/DB), counts printed.

---

## 8. Testing

- **Auth-matrix fuzzer (CI, blocking):** drives the Go gateway and hub-api with the same corpus — expired, not-yet-valid, revoked, wrong `iss`/`aud`, bad signature, `alg:none`, malformed/truncated JWT, missing `tenant`, tenant mismatch, missing/insufficient/wildcard scopes — and asserts **status code, relevant headers (e.g. `WWW-Authenticate`), and effective scope decision match exactly**. Corpus size and per-route denominator are printed; zero cases examined = FAIL. Any intentional divergence is allow-listed with a reason.
- **Parity tests vs Go:** golden request/response pairs per route (CRD CRUD against a kind/fake K8s, thin proxies against recorded upstream responses); response-shape equality modulo documented fixes (stubs now fail loudly).
- **Scope-table oracle:** every route's explicit scope == the old derived scope, except approved deviations.
- **Tenant isolation:** cross-tenant read/write/delete negatives on every `/tenants/{tid}` route; namespace derivation.
- **Gating:** Layer 1 off/on, Layer 2 tier allow/deny, backend-unreachable fallback, `402` mapping.
- **Real paths:** integration tests hit a real control DB and a K8s API (kind), not mocks, at capability boundaries; Rust object-streaming redirect tested end-to-end once it exists.
- **Contract:** OpenAPI drift test + spectral. Coverage **≥90%** (pytest-cov, branches). `mypy --strict`, ruff, bandit, pip-audit clean; hash-pinned requirements.
- **Regression for each ported stub-to-501** (explicit behaviour change, documented).

---

## 9. Risks

| #   | Risk                                                                                                                                                                               | Mitigation                                                                                                                                                                                                                                                    |
| --- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | **Auth parity (security-sensitive).** A subtle JWT/scope/tenant difference opens or closes access                                                                                  | Fuzzer + scope-table oracle are blocking CI gates; weighted rollout with auth-deny SLO and single-annotation rollback; Go interceptor lacked per-method gRPC scope checks, so "parity" there means _upgrading_ — treat as an approved, listed deviation       |
| 2   | **OpenAPI reconciliation.** Two path styles, existing clients on either                                                                                                            | Code-generated spec is SoT; deprecated aliases for gateway paths; drift test; alias removal is a versioned, announced step                                                                                                                                    |
| 3   | **Cross-track coordination.** Brain-module folds, C1 governance folds (audit/evidence), P2a Rust streaming service, and the P4 indexer decision all land inside or beneath hub-api | Resource-group order (§5.1) sequences by dependency; groups 1–4 need none of them; a module not yet landed means that group stays on Go (no half-fold); the hub-api scaffold (module registry + worker entrypoint convention) is the first shared deliverable |
| 4   | Stubs hiding behavioural expectations                                                                                                                                              | Fail-loud (`501`) instead of fake 200; client impact checked against the webui/SDK/nestctl callers before each group cuts over                                                                                                                                |
| 5   | Policy evaluate becomes a latent enforcement path                                                                                                                                  | Documented dry-run only; enforcement stays Rust on read replica (§5.8)                                                                                                                                                                                        |

---

## 10. Open Items

1. **Rust object-streaming service home:** a new component in `svc-storage` (P2a) vs a separate thin service; and whether `ObjectService/Delete` rides with it. Needs a P2a spec decision before group 8. — **Ratified 2026-10-12:** separate thin Rust service, built/co-owned with P2a (svc-storage).
2. **Presigned URL vs 307 redirect** for HTTP object access (presign requires backend support across providers). — **Ratified 2026-10-12:** presigned URL, 307 redirect fallback; return `501` until the Rust object-streaming service exists.
3. **Indexer split (P4):** brain-classifier half as hub-api module vs retained proxy; blocks the indexer routes in group 5. — **Ratified 2026-10-12:** defer to P4 spec (not Track A).
4. **Alias-removal timeline** for gateway `dataresources` paths and whether `{tid}`/`{tenant_id}` unification needs a client SDK bump.
5. **Health prober home:** hub-api task vs operator. — **Ratified 2026-10-12:** hub-api background task.
6. **gRPC scope parity:** adopt explicit per-method scopes (recommended) vs strict Go parity. — **Ratified 2026-10-12:** add per-method OIDC scopes (Go had none; security upgrade).
7. **SAML ACS:** implement now (Enterprise) or ship explicit `501` and defer. — **Ratified 2026-10-12:** `501` stub now; implement in a later auth slice (not Track A).
8. `apps/api` Go leftovers (`models.go`, `resources_controller.go`, `middleware/*.go`) and `pkg/auth` (1.5k): confirm nothing beyond the gateway needs porting beyond what the Python already has (verify at plan time).
9. **OpenAPI path style** (§6, previously "proposed"). — **Ratified 2026-10-12:** keep kebab-case paths (`data-resources`, `{tenant_id}`); gateway `dataresources` paths served as deprecated aliases.

---

## 11. Self-Review

- Placeholders/TBDs: none; open decisions are listed in §10 with owners.
- Consistency with program spec: language precedence (Rust owns in-line bytes), brain principle, policy split, §5.8 read/write split, SSA ownership, weighted ingress + fuzzer all respected.
- Scope claim checked against the inventory: 43 + 5 enumerated; collapse table covers all 9 thin-proxy routes; carve-out covers the only byte-streaming RPCs (Get/Put).
- Not covered by design here (deliberately): brain-module internals, C1 audit/evidence internals, P4 indexer — each has its own spec.

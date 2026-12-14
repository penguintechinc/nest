# Phase 2a: `svc-storage` (Rust) — object + volume reconcilers + `nest-storage-provider` crate — Design

**Date:** 2026-10-11
**Status:** Design (draft for review)
**Author:** justin@penguintech.io (with Claude)
**Program spec:** `docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md` §4 P2 · **Reference pattern:** `docs/superpowers/specs/2026-10-10-phase1-svc-streaming-design.md`
**Scope:** Second Rust `svc-*` module. Reconcile-only slice for the `object` + `volume` categories, plus the `pkg/provider` Rust port. NFS/iSCSI gateways are **P2b**.

---

## 1. Problem & Goal

Continue the Go→Rust phase-out (Go stdlib CVEs; Go is legacy-only per `critical-rules.md`). P1 proved the module pattern (`services/svc-streaming`, `crates/nest-gating`). P2a re-applies it to storage, moving the object/volume slice of the Go `k8s-controller` and the 6.3k-LoC `pkg/provider` library to Rust — the first phase that retires existing Go code rather than adding a net-new engine.

**Deliverable:** a Rust `svc-storage` kube-rs controller that owns the in-cluster `object`/`pvc/block`/`pvc/file`/`filesystem` types and the external (cloud) storage types, gated, with `pkg/provider` replaced by a Rust crate, cut over per-type via the strangler `rust-owned` set with SSA ownership (program §5.7). Phase 2a also fixes the volume semantics that P6 (CSI/`nest-node`) depends on.

---

## 2. Scope

**Types in P2a** (from `apis/v1/categories.yaml`):

| Category | Engine `type` | Go reconciler                    | Data engine provisioned                                                                         |
| -------- | ------------- | -------------------------------- | ----------------------------------------------------------------------------------------------- |
| object   | `object`      | `object_reconciler.go` (245)     | Rook-Ceph RGW: `CephObjectStoreUser` CR + credentials Secret copied into tenant ns              |
| volume   | `pvc/block`   | `pvcblock_reconciler.go` (179)   | RWO PVC on Ceph RBD StorageClass (`nest-block`), optional at-rest-KMS StorageClass verification |
| volume   | `pvc/file`    | `pvcfile_reconciler.go` (134)    | RWO PVC (file-profile StorageClass)                                                             |
| volume   | `filesystem`  | `filesystem_reconciler.go` (134) | RWX PVC on CephFS StorageClass (`nest-fs`)                                                      |

**Deferred to P2b (NOT in P2a):** `nfs` and `iscsi` (both `volume` category). Their Go reconcilers (`nfs_reconciler.go` 308, `iscsi_reconciler.go` 393) do not provision storage — they register exports/targets with the in-line `nfs-gateway` / `iscsi-gateway` over HTTP (`NFS_GATEWAY_ENDPOINT`) and are coupled to the gateways by `gateway_contract_test.go`. They port together with the gateways in P2b; until then Go keeps reconciling `nfs`/`iscsi`, so the `volume` category is **split-owned** at the type level through P2a (per-type, not per-category, ownership — same as kafka in P1). **P2b must preserve and port the Go protocol-conformance tests** (no Go oracle once deleted).

**External cloud storage (origination=external):** Go dispatches `spec.origination == external` _before_ the category/type switch, routing the 13 cloud types (`ebs`, `azure-disk`, `gcp-disk`, `do-volume`, `vultr-block`, `linode-block` → block; `s3`, `gcs`, `azure-blob`, `do-spaces`, `vultr-object`, `linode-object`, `s3-compat` → object) to `pkg/provider`. These types are **not** in `categories.yaml` today (see §9 item 1). P2a ports this path as the provider-crate consumer.

**Also in P2a:** `nest-storage-provider` crate (§5); `NEST_RUST_OWNED_TYPES` extension + Go skip (existing hook, `dataresource_controller.go:95`); Dockerfile (rootless), Helm chart `k8s/helm/nest-svc-storage`, `rust-test` CI job coverage; `tracing` + OTel; Prometheus `/metrics`; ≥90% coverage.

**Out of scope:** NFS/iSCSI gateways + their reconcilers (P2b); CSI driver / node agent (P6); `rockfs` (database category, P3); object data-path proxying (clients talk S3 direct to RGW / the cloud provider); the generic Go controller shell and tenant-namespace/admission bits (stay in Go until P5).

**Tier:** `object` and `volume` are **Free**. `apps/api/gating.py` `_MIN_TIER` only elevates `analytics` → Professional; every other category defaults to Free. The `nest.object` / `nest.volume` PostHog flags remain the (default-OFF) layer; the tier layer short-circuits allow.

---

## 3. Architecture

```
DataResource{category=object|volume, type=...}   or  {origination=external, type=s3|ebs|...}
      │ (admission CEL validates type∈category — Phase 0)
      ▼
 svc-storage (Rust, kube-rs, leader-elected)        Go k8s-controller
   watch DataResource                                  dispatch: SKIP type ∈ NEST_RUST_OWNED_TYPES
   filter: type ∈ rust-owned ∩ P2a-set                 (applies before the origination=external branch)
      │ gate: nest-gating (nest.object / nest.volume, Free tier) — deny → Blocked, no side effects
      ▼
   per-type reconcile (SSA, fieldManager=nest-svc-storage)
     object      → CephObjectStoreUser → wait Ready → copy creds Secret → status endpoint
     pvc/block   → [verify StorageClass KMS if spec.tls.atRestKmsId] → PVC(RWO,nest-block) → wait Bound
     pvc/file    → PVC(RWO) → wait Bound
     filesystem  → PVC(RWX,nest-fs) → wait Bound
     external/*  → nest-storage-provider (provision/status/deprovision) → status volumeId/bucket
      ▼
   status subresource patch: phase + conditions(Validated,Gated,Ready) + endpoints
```

### 3.1 Crates / binaries

- **`services/svc-storage`** (bin) — kube-rs `Controller` (DataResource, owned-object watches), Axum `/healthz` `/readyz` `:9090/metrics`, OTel 3-signal init, `Lease` leader election (copied from svc-streaming `lease.rs`/`lease_io.rs`; shared extraction into a `nest-controller-kit` crate is open item 4).
- **`crates/nest-storage-provider`** (lib) — §5.
- **`crates/nest-gating`** — reused unchanged.

### 3.2 Reconcilers (behavioral port, not line-for-line)

- **`object`** — create `CephObjectStoreUser` (unstructured/dynamic API; no generated Rook types), poll Ready, copy RGW credentials into a Secret in `dr.spec.tenant` ns, set `endpoints.native = s3://nest-rgw.rook-ceph.svc.cluster.local` (RGW service name from config, not a literal), bucket name annotation. The Go code mutates metadata and status with two `Update` calls; Rust sets the bucket-name annotation via an SSA metadata apply and phase/endpoint via a status-subresource patch.
- **`pvc/block`** — PVC RWO; storage class from annotation `nest.penguintech.io/storage-class` else `nest-block`; size from `spec.size.storage` (default 10Gi); if `spec.tls.atRestKmsId` set, verify the StorageClass carries `csi.storage.k8s.io/kms-config-name` else `Failed` (no PVC created); endpoint `rbd://<pvc>.<ns>.svc.cluster.local` once Bound.
- **`pvc/file`** — as above, file profile. **`filesystem`** — RWX, `nest-fs`, endpoint `cephfs://…`.
- **External** — §5 consumer: resolve `spec.external.credentialSecret` (read from `dr.metadata.namespace`), call provider, persist `status.volumeId` / bucket name, requeue while Provisioning, deprovision in the finalizer. Resource IDs validated (`^[a-zA-Z0-9_-]+$`, SSRF guard) and idempotency token = `name-<uid[:8]>` preserved.

### 3.3 Cross-cutting rules applied

| Rule                             | P2a application                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| -------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **SSA fieldManager (§5.7)**      | Every apply uses `nest-svc-storage`; Go uses `nest-k8s-controller`. Per-type flip is one-at-a-time; a stray non-owner write surfaces as an SSA conflict. Rollback: remove type from `rust-owned`; the Rust manager's fields are released via SSA apply-empty-for-manager, never hand-deleted. Pre-existing Go-created PVCs/Secrets were written via `Create`/`Update` (manager `manager`/`Go-http-client`); the flip adopts them with a **forced one-time SSA apply** (`force=true` only on the adoption pass, logged) — PVC `spec` is immutable post-bind, so the apply must send only owned-and-unchanged fields and never resize/class-change a bound PVC. |
| **Owner refs vs finalizer (F3)** | Children (PVC, creds Secret, `CephObjectStoreUser`) land in `dr.spec.tenant`, while the DataResource lives in its own namespace. Owner reference **only when child ns == DataResource ns**; otherwise a **finalizer-only** cleanup path (label `nest.penguintech.io/dataresource` lookup, delete children, then drop finalizer). Cluster-scoped/other-ns `CephObjectStoreUser` (in `rook-ceph`) is always finalizer-cleaned. The Go code sets cross-namespace ownerRefs (invalid; GC ignores or rejects them) — P2a deliberately fixes this.                                                                                                                  |
| **Status subresource patch**     | `status` only via `/status` patch; metadata via SSA. No full-object `Update`.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                 |
| **Read-replica reads (§5.8)**    | svc-storage is a K8s controller with **no direct control-DB read path** — reconcile reads the K8s API/informer cache only. The one control-state read that exists — license-tier entitlement via `nest-gating` — goes through the license client, which (per §5.8) uses a **read-only replica account** where a replica is configured and falls back to the primary when none exists (single-node/Free = normal topology, not a failure). Staleness budget: tier is cached (TTL), consistent with P1. Provisioning (writes) never reads from a replica.                                                                                                       |
| **Fail-safe gate**               | Flag backend / license error → last-known-cached else OFF (default-OFF flag ⇒ Blocked). Never panics, never provisions on uncertainty. Gate is evaluated at create/update reconcile only; it is **not** consulted on delete (a gate flip must not strand deletion — finalizers always run).                                                                                                                                                                                                                                                                                                                                                                   |
| **Per-node rule (§5.1)**         | svc-storage is a central Deployment (no node residency); CSI node half stays P6. No new DaemonSet.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| **Isolation (§5.2)**             | Standard rootless container, PSA `restricted`, no gVisor.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| **Resource requests (§5.5)**     | Modest controller requests (target 50m CPU / 64Mi, limits 250m / 256Mi); stated in Helm values and reviewed.                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |

### 3.4 Strangler cutover

- Set source: existing `NEST_RUST_OWNED_TYPES` env (Go reads it; svc-storage reads the same value). P2a adds types **one at a time**, in this risk order: `filesystem` → `pvc/file` → `object` → `pvc/block` → external **object** types → external **block** types (cloud data-safety last). Each step is a config change + soak, independently revertible.
- svc-storage's filter is `type ∈ rust-owned ∩ {P2a-set}`; it never touches `nfs`/`iscsi`/others, and the Go controller keeps them.
- Go skip must precede **both** the origination=external branch and the type switch (verify at plan time — the external branch runs before the switch in `dataresource_controller.go:142`).
- Delete path: Go and Rust both observe a deletion; ownership of the finalizer follows `rust-owned` — a distinct finalizer name per controller (`nest.penguintech.io/svc-storage`) so Go never removes the Rust finalizer or vice versa. In-flight resources at flip time carry the Go finalizer; Rust handles the legacy finalizer name on adoption (add Rust finalizer, then remove Go's) so deletion never strands.
- Service-selector flips: **none** in P2a (no in-line gateways here — that mechanism arrives with P2b).

### 3.5 Contract/SSOT

No `categories.yaml` edit required for the four in-cluster types. External cloud types: see open item 1.

---

## 4. Stack & conventions

Identical to Phase 1 §4: Rust latest stable, tokio, kube-rs/k8s-openapi, Axum, `tracing`+OTel (OTLP env-configured), `thiserror` at edges, `Result` everywhere, no `.unwrap()`/`.expect()` outside tests, `clippy -D warnings`, `cargo deny`. Multi-stage rootless Dockerfile (pinned digests, amd64/arm64). Helm chart `nest-svc-storage`: Deployment (leader election, 1–2 replicas), RBAC (DataResource get/list/watch + status/finalizers; PVC, Secret manage; `StorageClass` get; `CephObjectStoreUser` manage; leases), ServiceMonitor, default-deny CiliumNetworkPolicy with egress allowlist (kube-apiserver, OTLP, PostHog/license, DNS, **and the cloud-provider API endpoints** — a deliberately wider allowlist than svc-streaming, scoped to the configured provider hostnames), PSA `restricted`, SPIFFE-ready. Cloud credentials are only ever read from user-referenced Secrets at reconcile time, never mounted into the controller pod or logged.

---

## 5. `nest-storage-provider` crate

**One-line scope:** async Rust trait `StorageProvisioner` (provision/deprovision/status for block volumes; provision/deprovision for object buckets) with AWS, GCP, Azure, DigitalOcean, Vultr, Linode and generic S3-compatible implementations, replacing `pkg/provider` (6.3k Go).

- **Surface (ported 1:1 from `storage.go`):** `ProvisionBlockVolume` / `DeprovisionBlockVolume` / `GetBlockVolumeStatus` / `ProvisionObjectBucket` / `DeprovisionObjectBucket`, `ExternalProviderConfig{provider, region, resource_id, credential_data, endpoint, extra, idempotency_token}`, factory by provider name. Credential lookup helper (`Credential(key)`) preserved.
- **Idempotency:** provision calls are keyed by `idempotency_token`; a repeat call with an existing resource returns it (no duplicate volume/bucket). Deprovision of a missing resource is success.
- **Implementation strategy (reuse over reinvent):** prefer maintained official/standard SDKs — `aws-sdk-ec2`/`aws-sdk-s3`, `azure_*` SDK crates, `google-cloud-*`/REST — over hand-rolled HTTP; for DO/Vultr/Linode (REST-only, no first-class Rust SDKs) a thin `reqwest`+`rustls` client per provider behind the trait. S3-compat and DO Spaces/Vultr/Linode object share **one** S3 client implementation with endpoint override (collapses 4 of 7 providers' object paths). TLS via `rustls` only; no OpenSSL.
- **Supply-chain gate:** every candidate SDK crate and transitive set is checked against the PRC/sanctioned-entity rule (`general.md`) and `cargo deny` before adoption; an SDK that fails is replaced by REST+`reqwest`.
- **Testability seam:** the trait is the fake boundary (in-memory `FakeProvisioner`); each provider implementation is tested against a recorded-HTTP mock server (`wiremock`) using the existing Go `*_test.go` fixtures as the scenario catalog. Real-cloud tests are opt-in, out of CI.
- **Phasing within P2a (breadth mitigation):** land the trait + S3-compat/Ceph-adjacent object + AWS first (exercise the framework), then GCP/Azure, then the REST-only three. Each provider is a feature flag (`aws`, `gcp`, `azure`, `do`, `vultr`, `linode`, default all) so a slow provider does not block cutover of the others. External types for a not-yet-ported provider **remain Go-owned** (they simply stay out of `rust-owned`), which makes provider breadth incrementally shippable instead of a single big-bang.
- **Dedupe with the gateway's provider code:** Track A discovery found `services/gateway/internal/provider/*` (the bulk of the gateway's ~19k LoC) holds cloud-provider code not wired to any gateway route, likely overlapping `pkg/provider`. **`pkg/provider` is the single source of truth for this crate; the gateway copy is NOT ported in P2a (no scope expansion).** At plan time, diff the two to confirm dead-or-duplicate; if so it is deleted under Track A/G0, never ported a second time. Any logic found only in the gateway copy is raised as an open item rather than silently ported by either phase.
- Delete of the Go `pkg/provider` happens in P2a's final step, only after every provider type is Rust-owned and the Go consumers (`external_reconciler.go`) are removed.

---

## 6. Error handling & resilience

- Typed errors (`thiserror`); transient (API 5xx, provider throttling, Ceph user not yet Ready, PVC not Bound) → kube-rs requeue with exponential backoff / `RequeueAfter`; permanent (invalid spec, missing credential Secret, StorageClass lacking KMS config) → `phase=Failed` + condition, no requeue storm.
- Gate deny → `Blocked` + `Gated=False`, no side effects; re-evaluated on requeue.
- **Provider calls**: per-call timeout (5s default, configurable; cloud provisioning calls use a longer bounded timeout), bounded retries with jitter for throttling only, **never retry non-idempotent calls without the idempotency token**; errors from providers are sanitized (no credentials/request signing material in conditions, logs, spans).
- **Volume data-safety on delete:** deprovision of a cloud volume/bucket and deletion of a PVC honor a `deletionPolicy` (default **Retain** for volumes/buckets holding data, matching PV reclaim semantics; `Delete` must be explicit). A non-empty bucket is **not** force-emptied by deprovision. Never delete a volume whose `status.volumeId` is unknown — set a `Failed` condition instead of guessing from `spec.external.resourceID`.
- PVC immutability: a spec change to storage class / access mode on a bound PVC is rejected with a `Failed` condition; size expansion honors `allowVolumeExpansion` only.
- Graceful shutdown (SIGTERM drain, lease release). No secrets/PII in logs/spans/metric labels; tenant id only. Telemetry failure never fails a reconcile.
- Metrics: reconcile duration histogram, provider-call duration histogram (labeled provider/op), reconciles-total by type/result, active-resources gauge by phase.

---

## 7. Testing

- **Reconciler unit tests (fake kube client, as P1):** reuse svc-streaming's `tower-test`/mock-service harness; per type assert emitted objects (PVC access mode/class/size, CephObjectStoreUser spec, creds Secret in tenant ns, labels), status transitions (Pending→Provisioning→Ready, Blocked, Failed), SSA fieldManager on every patch, the **F3 matrix** (child ns == DR ns → ownerRef; differs → no ownerRef + finalizer cleanup), PVC-immutability rejection, KMS-StorageClass verification pass/fail, default size/class, gate-denied → no objects, type not owned → ignored, finalizer adoption of Go-finalizered resources, deletion not gated.
- **Provider crate:** trait-level conformance suite run against `FakeProvisioner` and each provider via `wiremock` (provision→status→deprovision, idempotent re-provision, deprovision-missing, throttling retry, credential-missing, SSRF-id rejection); ported scenarios from Go `*_test.go` are the checklist (count tracked: every Go test case maps to a Rust case — zero-mapped = FAIL).
- **Contract/drift:** existing Phase-0 drift tests still pass; add assertion that `{object, volume}` type sets match what svc-storage + the Go skip list claim, and that nothing in the four types is unowned.
- **Go-side test:** Go controller skips each type listed in `NEST_RUST_OWNED_TYPES` on both the external and in-cluster paths (extend `controllers_test.go`).
- **Integration (real path, not mocks only):** kind cluster with a stub StorageClass (rancher local-path with a `nest-block`/`nest-fs` alias) exercises PVC create/bind/delete and F3 cross-namespace cleanup; a fake `CephObjectStoreUser` CRD + status-patching stub exercises the object flow; the dual-controller strangler flip (Go owns → Rust owns → rollback) is run with SSA conflict detection asserted.
- **Telemetry smoke:** local OTLP sink asserts ≥1 log, ≥1 metric point, ≥1 histogram (counts printed; zero = FAIL).
- Coverage ≥90% (`cargo llvm-cov`) on `svc-storage` and `nest-storage-provider`; `clippy -D warnings`, `fmt --check`, `cargo deny` clean.

---

## 8. Rollout

1. Land `nest-storage-provider` (trait + first providers) and `svc-storage` skeleton with `filesystem`.
2. Deploy svc-storage; extend `NEST_RUST_OWNED_TYPES` one type at a time (order §3.4), soak each, flags `nest.object`/`nest.volume` default OFF → ON per env after validation.
3. Remaining providers port in parallel feature-flagged slices; each external type flips only when its provider is verified.
4. Delete Go `object_reconciler`/`pvc*`/`filesystem`/`external_reconciler` + `pkg/provider` once all P2a types are Rust-owned (the Go shell remains for P2b types until P5).
5. Rollback per type: remove from `rust-owned` → Go resumes; no data movement (PVCs/buckets are untouched by an owner flip).

---

## 9. Risks & Open Items

**Risks**

| #   | Risk                                                                                                                                                                                                | Mitigation                                                                                                                                                         |
| --- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| 1   | **Provider breadth** — 7 providers, 6.3k LoC, multi-cloud SDK maturity in Rust varies; hardest to verify without real clouds                                                                        | Trait + shared S3 client collapse surface; provider feature flags; per-provider Go-test parity count; unported providers stay Go-owned (incremental, not big-bang) |
| 2   | **Volume data safety** — PVC/cloud-disk delete or an SSA adoption that resizes/rebinds loses tenant data                                                                                            | Retain-by-default, never delete on unknown volume id, immutable-field-safe adoption, per-type soak, riskiest (external block) last                                 |
| 3   | **CSI interplay with P6** — volume semantics (storage class names, KMS parameters, access modes, `rbd://`/`cephfs://` endpoint format) become the contract P6's CSI controller/`nest-node` consumes | Document the contract in this spec's output (`docs/`), freeze names/params, P6 spec cites it; no CSI code touched in P2a                                           |
| 4   | Split `volume` category ownership (nfs/iscsi remain Go through P2b) confuses status/ops                                                                                                             | Per-type ownership documented; UI/ops read `rust-owned` set; finalizer names distinct                                                                              |
| 5   | Dual-finalizer adoption races at flip                                                                                                                                                               | Add-then-remove ordering, tested in strangler integration test                                                                                                     |

**Open items (confirm at plan time)**

1. **External cloud types vs `categories.yaml`.** The 13 cloud types are not in the SSOT and are routed by `origination=external`, bypassing the category gate/CEL. — **Ratified 2026-10-12:** (a) add the 13 cloud types (listed §2) to `object`/`volume` in `apis/v1/categories.yaml` so the category gate applies to external provisioning; propagates to CRD CEL + Python copy. Closes the gate-bypass.
2. Confirm Go's `rust-owned` skip precedes the external-origination branch (else cloud types are double-reconciled).
3. `object` Go code returns a hardcoded RGW endpoint and `nest-rgw` service name; make configurable (Helm value/env) in Rust — confirm no consumer parses the literal.
4. Extract shared `nest-controller-kit` (lease, server, telemetry, SSA/status helpers) from svc-streaming now vs after P2a — recommended after P2a's second use is proven (rule of three with P3).
5. Delete-policy surface: where `deletionPolicy` lives (`spec` field vs annotation) — touches CRD; if a CRD change, it needs the Phase-0 drift-test pass. — **Ratified 2026-10-12:** CRD `spec` field (versioned), not an annotation.
6. `pvc/file` is RWO (identical to `pvc/block` except class) — confirm that is intended vs RWX semantics, and keep as-is for parity rather than silently changing. — **Ratified 2026-10-12:** RWO (parity with existing Go behavior).
7. Follow-ups #39–#44 (program §5.6): P2a consumes #39 (tenant-isolation VAP covers the tenant-namespace writes); the rest stated at plan time, none dropped.

---

## 10. Self-review

- **Placeholders:** none; open items are explicit decisions, not TODOs.
- **Type coverage:** categories.yaml `object` = {object} → covered; `volume` = {pvc/block, pvc/file, nfs, iscsi, filesystem} → pvc/block, pvc/file, filesystem in P2a; nfs + iscsi explicitly deferred to P2b (and remain Go-owned). External cloud types covered via the provider path (open item 1).
- **Consistency:** SSA manager name, finalizer names, F3 pattern, status-subresource-only, Free tier and fail-safe gate are used identically in §3, §6, §7. Strangler order in §3.4 matches §8.
- **P2b boundary:** gateways, gateway contract tests and Service-selector flips are absent from P2a scope and called out as P2b prerequisites.

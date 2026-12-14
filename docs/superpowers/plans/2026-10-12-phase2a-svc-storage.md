# Phase 2a: svc-storage (Rust) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax. **Rust tasks are built by the `penguin-rust-dev` specialist, Go tasks by `penguin-go-dev`, Helm/manifest tasks by `k8s-manifest-builder`, the Python/CRD/openapi SSOT edits by a Sonnet code agent** — this plan pins the exact _what_ (names, object fields, gating cases, SSA/strangler semantics, test cases, signatures); the specialist supplies idiomatic Rust (module layout inside a file, kube-rs/Axum wiring, SDK choice) per `backend-rust.md` / the `building-rust-services` and `writing-rust-tests` skills.

**Goal:** Ship the second Rust `svc-*` service — `svc-storage` — owning the in-cluster `object` / `pvc/block` / `pvc/file` / `filesystem` types and the 13 external cloud-storage types, gated by `nest-gating`, backed by a new `nest-storage-provider` crate that replaces Go `pkg/provider`, cut over one type at a time via the `NEST_RUST_OWNED_TYPES` strangler set with SSA ownership.

**Architecture:** A kube-rs leader-elected reconcile-only controller (`services/svc-storage`, copied/adapted from `services/svc-streaming`) dispatching per `spec.type` to small slices (shared PVC engine + object/Rook + external/provider). A `Store` trait is the fake boundary for all Kubernetes I/O; a `StorageProvisioner` trait is the fake boundary for cloud I/O. Ownership flips per type with distinct finalizer + SSA fieldManager; the Go controller's existing top-of-`Reconcile` skip keeps it out.

**Tech Stack:** Rust 1.98.0 (pinned in `rust-toolchain.toml`), tokio, kube-rs 4.2 / k8s-openapi 0.28 (workspace-pinned), Axum, tracing + opentelemetry-otlp, `async-trait`, `reqwest` (rustls only), `aws-sdk-*` / REST per provider, `wiremock`; `cargo clippy -D warnings`, `cargo deny`, `cargo llvm-cov`. Go (tests/skip only), Helm, Python (SSOT copy test).

**Spec:** `docs/superpowers/specs/2026-10-11-phase2a-svc-storage-design.md` (binding; §9 open items ratified 2026-10-12). Program spec: `docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md`. Reference implementation: `services/svc-streaming/` + `crates/nest-gating/` (plan: `docs/superpowers/plans/2026-10-10-phase1-svc-streaming.md`).

## Global Constraints

Verbatim from the program spec (binding on every task):

- **Language-assignment precedence (program §2.1):** 1. In-line-of-traffic / runtime / live data path → **Rust** always. 2. DaemonSet / per-node → **Rust** always. 3. Brain (ML/analytics/…) → hub-api (Python). 4. Otherwise base split: reconcilers/controllers → **Rust**. svc-storage is a reconciler → Rust; no new Go (Go work in this plan is test/skip/deletion only).
- **Common to every Rust phase (program §2.1):** rootless multi-stage Dockerfile; Helm chart with leader-elected controller Deployment, default-deny CiliumNetworkPolicy, PSA `restricted`, SPIFFE-ready; `tracing` + OTel + `/metrics`; `nest-gating` two-layer gate enforced at reconcile; `rust-owned` ownership set for the Go skip; ≥90% coverage; `cargo clippy -D warnings` + `cargo deny`.
- **SSA ownership (program §5.7):** every Rust reconciler and the Go controller apply with server-side apply using a distinct `fieldManager` (`nest-svc-storage` here; Go = `nest-k8s-controller`). Exactly one owner per type; a stray non-owner write surfaces as an SSA field conflict. Per-type ownership flips are one-at-a-time; rollback flips the owner back — the new manager's fields are released via SSA (apply-empty-for-manager), never deleted by hand.
- **Read/write split (program §5.8):** svc-storage has **no direct control-DB read path** — it reads the K8s API/informer cache only. The single control-state read (license-tier entitlement via `nest-gating`) goes through the license client which uses a read-only replica account where configured and falls back to the primary when none exists (single-node/Free is normal, not a failure). Staleness budget: tier cached (TTL), as P1. Provisioning (writes) never reads from a replica.
- **Two-layer fail-safe gate (program §5.6):** flag `nest.{category}` (default OFF, cached, fail-safe) + license tier (Free short-circuit) via `nest-gating`, enforced at reconcile. Flag/license error → last-known-cached else OFF; never panics; never provisions on uncertainty. `object` and `volume` are **Free**. The gate is **never consulted on delete**.
- **Per-node rule (§5.1):** central Deployment, no DaemonSet. **Isolation (§5.2):** standard rootless, PSA `restricted`, no gVisor. **Resources (§5.5):** requests 50m CPU / 64Mi, limits 250m / 256Mi, stated in Helm values.
- **OTel (critical-rules):** logs + metrics + traces all mandatory; `OTEL_EXPORTER_OTLP_*` env-configured, never hardcoded; histograms for latency; Prometheus `/metrics` on :9090 is secondary. A dead exporter never fails a reconcile. No secrets/PII in spans, labels, logs (tenant id only).
- **Coverage ≥90%** lines (`cargo llvm-cov`, `make test-coverage-rust`) on `svc-storage` and `nest-storage-provider`.
- **Dependency pinning:** exact versions in every `Cargo.toml` (`=x.y.z` for new third-party deps); commit `Cargo.lock`; Docker base images `@sha256:`; GitHub Actions by full SHA. **Supply chain:** no PRC/sanctioned-entity crates or images; every new SDK crate set must pass `cargo deny check` (licenses/advisories/sources) before adoption — an SDK that fails is replaced by REST + `reqwest`; TLS via `rustls` only (no OpenSSL).
- **No `.unwrap()`/`.expect()`/`panic!` outside `#[cfg(test)]`**; `Result<T,E>` everywhere; `thiserror` at edges; `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` clean. Every function/struct gets a 2-3 line doc comment (what + why). No ASCII-art dividers.
- **Gates cannot be masked:** no `|| true` on a check; every script `set -euo pipefail`; every verification reports its denominator (zero examined = FAIL).

Orchestrator rulings + ratified decisions (binding, do not re-open):

- **No `nest-controller-kit` extraction in P2a** (deferred post-P2a, rule-of-three with P3). Lease / server / telemetry / SSA / status helpers are **copied and adapted locally** into `services/svc-storage/src/`. Do not plan or create a shared crate.
- **External 13 cloud types are added to `apis/v1/categories.yaml`** (`object`/`volume`), propagated to the CRD CEL clause, the Python copy, and `openapi/v1.yaml`. **`deletionPolicy` is a CRD `spec` field** (versioned, enum `Retain|Delete`, default `Retain`). **`pvc/file` is RWO** (Go parity).
- **Fixed status phase enum:** Unknown/Pending/Provisioning/Ready/Degraded/Failed/Deleting — there is **no `Blocked` phase** (spec §6 wording is superseded, as in P1): gate-denied → `phase=Pending` + condition `Gated=False`.
- **Names (use exactly):** SSA/patch fieldManager `nest-svc-storage`; Rust finalizer `nest.penguintech.io/svc-storage`; Go finalizer (legacy, adopted away) `nest.penguintech.io/dataresource`; Lease `svc-storage-leader`; labels `nest.penguintech.io/tenant`, `nest.penguintech.io/dataresource`, plus **new** `nest.penguintech.io/dataresource-namespace`; annotations `nest.penguintech.io/storage-class`, `nest.penguintech.io/bucket-name`; strangler env `NEST_RUST_OWNED_TYPES`; Prometheus/probes `:9090`; metric/logical service name `svc-storage`; SPIFFE `spiffe://penguintech.io/<env>/svc-storage`.
- **Behavioral deviations from Go (intentional, all spec-ratified or fail-loud fixes):** (a) cross-namespace owner refs are not written (F3); (b) status/metadata never via full `Update`; (c) `deletionPolicy` default **Retain** (Go deleted); (d) an unparsable/zero/negative `spec.size.storage` is `Failed` (Go silently used 10Gi); (e) external deprovision never falls back to `spec.external.resourceId`.

## Review Focus

Failure modes the spec implies but no happy-path task exercises; each has a pinning test in the named task.

1. **Category omitted/mismatched to dodge the gate:** a `DataResource` with `type=ebs` (or `object`) and **no** `spec.category`, or `origination=external` — gate must key on the SSOT-**derived** category, never `spec.category` (T9 `gate_uses_derived_category_not_spec_category`, T30).
2. **Same-name DataResources in different namespaces sharing one tenant namespace** (child names are `<tenant>-<name>-…`): delete/cleanup must never remove a child labelled for a different DataResource (T13 `cleanup_skips_child_labelled_for_other_dataresource`).
3. **Bad `spec.size.storage`:** `""`→10Gi default; `"10GB"`, `"0"`, `"-5Gi"`, `"1e99"` → `Failed`/`Validated=False`, **no PVC written** (T13).
4. **Tenant namespace missing or `Terminating`:** no child writes into a terminating namespace; missing → created (T12) with labels; terminating → `Pending` + `NamespaceReady=False`, requeue (T12).
5. **External delete with unknown identity:** `status.volumeId` empty, credential Secret already deleted, provider throttling on deprovision, non-empty bucket — never delete by guessing `spec.external.resourceId`; finalizer held with a sanitized `Failed`/`DeprovisionBlocked` condition; credentials never appear in the condition text (T30).

---

## File Structure

```
Cargo.toml                                   # members += crates/nest-storage-provider, services/svc-storage
crates/nest-storage-provider/
  Cargo.toml                                 # features: aws gcp azure do vultr linode (default = all); s3 client shared
  PARITY.tsv                                 # Go pkg/provider test -> Rust test mapping (153 Go tests)
  src/lib.rs                                 # re-exports, provisioner_for(), BLOCK_TYPES/OBJECT_TYPES
  src/types.rs                               # BlockVolumeSpec/Info, ObjectBucketSpec/Info, ExternalProviderConfig
  src/error.rs                               # ProviderError (+ is_transient, sanitize)
  src/validate.rs                            # resource-id regex, endpoint SSRF guard
  src/retry.rs                               # throttle-only bounded jittered retry (idempotency-token gated)
  src/fake.rs                                # FakeProvisioner (in-memory, token-idempotent)
  src/conformance.rs                         # generic conformance suite over &dyn StorageProvisioner
  src/s3.rs                                  # shared S3 client (endpoint override) -> s3-compat, do-spaces, vultr-object, linode-object, aws bucket
  src/aws.rs gcp.rs azure.rs do_.rs vultr.rs linode.rs   # per-provider, each behind its feature
  tests/*.rs                                 # wiremock suites per provider
services/svc-storage/
  Cargo.toml  Dockerfile
  src/main.rs                                # wiring (I/O; coverage-ignored)
  src/config.rs                              # Config, RgwConfig (env, pure from_lookup)
  src/crd.rs                                 # DataResource (extended: origination, external, tls, deletionPolicy, status.volumeId)
  src/error.rs  src/status.rs                # Error(+is_permanent); condition/status helpers, Outcome
  src/categories.rs                          # SSOT embed of apis/v1/categories.yaml, Kind, P2A types
  src/controller.rs                          # predicate, owned-types parse, backoff error policy
  src/gate.rs                                # derived-category gate adapter
  src/store.rs                               # Store trait, ApplyMode, KubeStore, cfg(test) FakeStore + MockApi
  src/finalizer.rs                           # dual-finalizer adoption + cleanup entry
  src/namespace.rs                           # tenant namespace + default-deny NetworkPolicy guard, quota check
  src/volume.rs                              # PvcProfile engine; BLOCK/FILE/FILESYSTEM profiles; KMS verify
  src/object.rs                              # Rook CephObjectStoreUser flow
  src/external.rs                            # provider-backed block/bucket flow
  src/reconcile.rs                           # dispatcher (validate -> gate -> quota -> namespace -> slice -> status)
  src/lease.rs lease_io.rs server.rs telemetry.rs otlp.rs   # copied/adapted from svc-streaming
k8s/helm/nest-svc-storage/                   # Chart.yaml, values{,-alpha,-beta,-gamma,-prod}.yaml, templates/*
scripts/check-provider-parity.sh             # Go->Rust test parity denominators
scripts/it-svc-storage.sh                    # kind integration harness (delete cluster first)
scripts/smoke-svc-storage-telemetry.sh       # OTLP sink assertions
tests/contract/test_rust_owned_sets.py       # helm strangler-set contract
docs/storage-volume-contract.md              # frozen contract for P6 CSI
```

Modified: `apis/v1/categories.yaml`, `apps/api/categories.yaml`, `k8s/kustomize/base/crds/dataresource.yaml`, `openapi/v1.yaml`, `apis/v1/{crd_cel_test.go,dataresource_types.go,storage_types.go}`, `apps/api/tests/test_categories_sync.py`, `services/k8s-controller/controllers/controllers_test.go`, `k8s/helm/nest-controller/values.yaml`, `Makefile`, `.github/workflows/ci.yml`, `deny.toml`.

**Milestones & parallelism.** **M1 = T1–T22** (in-cluster types; shippable without any cloud provider). **M2 = T23–T31** (provider crate, external types, Go deletion). M2 provider tasks (T23–T29) touch only `crates/nest-storage-provider/` and can run in parallel worktrees with M1 after T4 (workspace scaffold lands first so nobody else edits root `Cargo.toml`; on merge, regenerate `Cargo.lock` by rebase, never hand-merge). **Scope note:** this is large; if the orchestrator prefers two plan files, split exactly at the M1/M2 boundary — T30 is the only task with a cross-milestone dependency (needs T23+).

---

## Task 1: Go strangler verification — skip precedes the external branch; shared owned-set contract

**Files:** Modify `services/k8s-controller/controllers/controllers_test.go` (add tests near `TestReconcileRustOwnedTypeSkip`, ~line 2525); Modify `k8s/helm/nest-controller/values.yaml` (`env:`); Create `tests/contract/test_rust_owned_sets.py`.

**Interfaces:** Consumes the existing `rustOwnedTypes() map[string]bool` (`dataresource_controller.go:96`) and the top-of-`Reconcile` skip (lines ~57-67, **before** the finalizer add, before `reconcileCreate`'s `origination==external` branch at ~line 134, and before `reconcileDelete`). Produces: proof (tests) that every P2a type is skipped on both create and delete and on both the in-cluster and external paths; a Helm-rendered `NEST_RUST_OWNED_TYPES` on the Go controller.

Plan-time finding (spec §9 item 2): the skip already precedes the external branch — this task **locks it with tests** and only edits Go source if a test fails. Also found: the Go controller's chart/ConfigMap currently sets **no** `NEST_RUST_OWNED_TYPES` (`valkey-stream` is therefore not actually skipped in a Helm-deployed Go controller) — fix here.

- [ ] **Step 1 (RED): Go table test** — one subtest per P2a type (4 in-cluster + 13 external with `Origination: nestv1.OriginationExternal`, `External: &nestv1.ExternalSpec{Provider:"aws"}`):

```go
func TestReconcileRustOwnedP2aTypesSkipped(t *testing.T) {
	cases := []struct{ typ string; external bool }{
		{"object", false}, {"pvc/block", false}, {"pvc/file", false}, {"filesystem", false},
		{"ebs", true}, {"azure-disk", true}, {"gcp-disk", true}, {"do-volume", true},
		{"vultr-block", true}, {"linode-block", true}, {"s3", true}, {"gcs", true},
		{"azure-blob", true}, {"do-spaces", true}, {"vultr-object", true},
		{"linode-object", true}, {"s3-compat", true},
	}
	for _, tc := range cases {
		for _, deleting := range []bool{false, true} {
			t.Run(fmt.Sprintf("%s/delete=%v", tc.typ, deleting), func(t *testing.T) {
				t.Setenv("NEST_RUST_OWNED_TYPES", tc.typ)
				scheme := newTestScheme(t)
				dr := &nestv1.DataResource{
					ObjectMeta: metav1.ObjectMeta{Name: "x", Namespace: "default",
						Finalizers: finalizersIf(deleting, "nest.penguintech.io/dataresource")},
					Spec: nestv1.DataResourceSpec{Type: tc.typ, Tenant: "t1", Class: "standard"},
				}
				if tc.external {
					dr.Spec.Origination = nestv1.OriginationExternal
					dr.Spec.External = &nestv1.ExternalSpec{Provider: "aws"}
				}
				var writes int
				fc := fake.NewClientBuilder().WithScheme(scheme).WithObjects(dr).
					WithStatusSubresource(&nestv1.DataResource{}).
					WithInterceptorFuncs(interceptor.Funcs{
						Create: func(ctx context.Context, c client.WithWatch, o client.Object, opts ...client.CreateOption) error { writes++; return c.Create(ctx, o, opts...) },
						Update: func(ctx context.Context, c client.WithWatch, o client.Object, opts ...client.UpdateOption) error { writes++; return c.Update(ctx, o, opts...) },
						Patch:  func(ctx context.Context, c client.WithWatch, o client.Object, p client.Patch, opts ...client.PatchOption) error { writes++; return c.Patch(ctx, o, p, opts...) },
						SubResourceUpdate: func(ctx context.Context, c client.Client, sub string, o client.Object, opts ...client.SubResourceUpdateOption) error { writes++; return c.SubResource(sub).Update(ctx, o, opts...) },
					}).Build()
				// deleting=true: set DeletionTimestamp via fc.Delete (object carries a finalizer so it persists)
				r := &DataResourceReconciler{Client: fc, Scheme: scheme}
				res, err := r.Reconcile(context.Background(), ctrl.Request{NamespacedName: types.NamespacedName{Name: "x", Namespace: "default"}})
				if err != nil || res != (ctrl.Result{}) { t.Fatalf("res=%v err=%v, want zero/nil", res, err) }
				if writes != 0 { t.Fatalf("Go controller wrote %d times for rust-owned %s", writes, tc.typ) }
			})
		}
	}
}

func TestReconcileRustOwnedDoesNotSkipGoOwnedVolumeTypes(t *testing.T) {
	t.Setenv("NEST_RUST_OWNED_TYPES", "object,pvc/block,pvc/file,filesystem,ebs,s3")
	// nfs must still get the Go finalizer + reach reconcileNFS (fails on missing gateway env, which is fine):
	// assert got.Finalizers contains "nest.penguintech.io/dataresource" after Reconcile.
}
```

(`finalizersIf` is a tiny test helper returning `[]string{f}` or nil.) Add the mirror assertion that with the env **unset**, `type=ebs` + `origination=external` still reaches `reconcileExternal` (Go behavior unchanged).

- [ ] **Step 2:** `go test ./services/k8s-controller/controllers/ -run 'RustOwnedP2a|DoesNotSkipGoOwned' -v` — expected PASS on the skip (source already correct); any FAIL means the skip order regressed → fix by moving the `rustOwnedTypes()` check back above the finalizer add.
- [ ] **Step 3: Helm env + contract test.** Add to `k8s/helm/nest-controller/values.yaml` `env:` → `NEST_RUST_OWNED_TYPES: "valkey-stream"` (the ConfigMap renders `.Values.env`). `tests/contract/test_rust_owned_sets.py`:

```python
import pathlib, yaml
ROOT = pathlib.Path(__file__).resolve().parents[2]
def _set(path):
    raw = yaml.safe_load(path.read_text())["env"]["NEST_RUST_OWNED_TYPES"]
    return {t.strip() for t in raw.split(",") if t.strip()}
RUST_CHARTS = ["nest-svc-streaming", "nest-svc-storage"]
def test_go_set_is_union_of_rust_sets():
    go = _set(ROOT / "k8s/helm/nest-controller/values.yaml")
    rust = {c: _set(ROOT / f"k8s/helm/{c}/values.yaml") for c in RUST_CHARTS if (ROOT / f"k8s/helm/{c}/values.yaml").exists()}
    assert rust, "no rust chart values examined (denominator 0)"
    assert go == set().union(*rust.values())
def test_rust_sets_pairwise_disjoint():
    sets = [_set(ROOT / f"k8s/helm/{c}/values.yaml") for c in RUST_CHARTS if (ROOT / f"k8s/helm/{c}/values.yaml").exists()]
    assert sets, "denominator 0"
    seen = set()
    for s in sets:
        assert not (seen & s); seen |= s
```

(`nest-svc-streaming` values keep key under `env:` — if its key path differs, adapt the loader, not the assertion. `nest-svc-storage` starts with an empty set until T19 and is included once its values file exists.)

- [ ] **Step 4:** `python -m pytest tests/contract/test_rust_owned_sets.py -q` PASS (denominator printed via `-rA`); `go test ./services/k8s-controller/...` green.
- [ ] **Step 5:** Commit `test(controller): lock P2a rust-owned skip incl. external origination; wire NEST_RUST_OWNED_TYPES on Go chart`.

---

## Task 2: SSOT — add the 13 cloud types to `object`/`volume`

**Files:** Modify `apis/v1/categories.yaml`, `apps/api/categories.yaml` (byte-identical copy), `k8s/kustomize/base/crds/dataresource.yaml` (CEL, lines ~43-46), `openapi/v1.yaml` (`ResourceType` enum ~line 840 + description ~851); extend `apis/v1/crd_cel_test.go`, `apis/v1/category_test.go`, `apps/api/tests/test_categories_sync.py`.

**Interfaces:** Produces the contract Rust `categories.rs` (T7) embeds and the gate (T9) derives categories from. Resulting membership — `object`: `object, s3, gcs, azure-blob, do-spaces, vultr-object, linode-object, s3-compat`; `volume`: `pvc/block, pvc/file, nfs, iscsi, filesystem, ebs, azure-disk, gcp-disk, do-volume, vultr-block, linode-block`.

- [ ] **Step 1 (RED):**

```go
func TestCloudStorageTypesBelongToObjectVolume(t *testing.T) {
	blocks := []string{"ebs","azure-disk","gcp-disk","do-volume","vultr-block","linode-block"}
	objs := []string{"s3","gcs","azure-blob","do-spaces","vultr-object","linode-object","s3-compat"}
	for _, ty := range blocks { if c, ok := CategoryForType(ty); !ok || c != CategoryVolume { t.Fatalf("%s -> %v,%v want volume", ty, c, ok) } }
	for _, ty := range objs   { if c, ok := CategoryForType(ty); !ok || c != CategoryObject { t.Fatalf("%s -> %v,%v want object", ty, c, ok) } }
	for ty := range CloudStorageTypes { if _, ok := CategoryForType(ty); !ok { t.Fatalf("cloud type %s missing from SSOT", ty) } } // denominators: 13
}
```

and in `test_categories_sync.py`: `assert category_for_type("ebs") == "volume"` / `("s3") == "object"` for all 13 (loop, assert count == 13). Run both → FAIL.

- [ ] **Step 2:** Edit `apis/v1/categories.yaml` (append the 13 under `object:` / `volume:`), `cp apis/v1/categories.yaml apps/api/categories.yaml`, extend the CEL `object` and `volume` clauses with the same lists (set-equal; the existing `TestCRDCELMatchesMapping` enforces), add the 13 to `openapi/v1.yaml` `ResourceType` enum and mention in the description.
- [ ] **Step 3:** Audit consumers of `TypesForCategory`/`CategoryForType` for assumptions that every member has a Go reconciler switch case (`grep -rn "TypesForCategory\|CategoryForType" --include=*.go --include=*.py`); record the list in the commit body. The Go in-cluster defense-in-depth check (`reconcileCreate` ~line 129) runs **after** the external branch, so cloud types are unaffected on the Go path.
- [ ] **Step 4:** `go test ./apis/v1/ -run 'Category|CRDCEL|CloudStorage'`, `python -m pytest apps/api/tests/test_categories_sync.py -q`, plus `apps/api` gating tests (`pytest apps/api/tests -k gating -q`) PASS — confirm gating now resolves `nest.object` / `nest.volume` for external types (closes the gate-bypass).
- [ ] **Step 5:** Commit `feat(apis): add 13 external cloud storage types to object/volume categories`.

---

## Task 3: CRD schema completeness + `deletionPolicy`

**Files:** Modify `k8s/kustomize/base/crds/dataresource.yaml`, `apis/v1/dataresource_types.go`, `openapi/v1.yaml`; extend `apis/v1/crd_cel_test.go` (new `TestCRDSchemaCoversGoSpecFields`).

**Interfaces:** Produces the CRD fields Rust `crd.rs` (T6) reads/writes: `spec.deletionPolicy`, `spec.external.{blockVolume,objectBucket,extra}`, `status.volumeId`, `status.observedGeneration`.

Plan-time finding: the kustomize CRD has **no** `preserve-unknown-fields` and its schema lacks `spec.external.blockVolume`, `.objectBucket`, `.extra`, `status.volumeId`, `status.observedGeneration` — all declared in the Go types (`dataresource_types.go:153-158, 203-206`). The API server therefore **prunes** them: today's Go external path silently loses `blockVolume`/`objectBucket` config and the persisted `volumeId` (pre-existing defect; P2a's "never delete an unknown volumeId" rule depends on this being fixed). Fix here.

- [ ] **Step 1 (RED):** Go test that parses the CRD YAML (`sigs.k8s.io/yaml`) and asserts, for `spec.versions[0].schema.openAPIV3Schema.properties.spec.properties`: `deletionPolicy` (enum `[Retain, Delete]`, default `Retain`), `external.properties.{blockVolume,objectBucket,extra}`, and `status.properties.{volumeId,observedGeneration}` exist; plus a reflection loop asserting every json-tagged field of `ExternalSpec` and `DataResourceStatus` appears in the schema (denominator printed; 0 fields examined = fail). Run → FAIL.
- [ ] **Step 2:** Add `DeletionPolicy string \`json:"deletionPolicy,omitempty"\``to`DataResourceSpec`with`// +kubebuilder:validation:Enum=Retain;Delete`and`// +kubebuilder:default=Retain`(string field —`zz_generated.deepcopy.go`unchanged; run`go test ./apis/v1/ -run DeepCopy`). Add the CRD schema entries (`blockVolume`: sizeGB/iops/throughput int64, volumeType/availabilityZone/encryptionKeyId string, multiAttach bool; `objectBucket`: bucketName, versioning, encryptionType, lifecycleDays int, publicAccessBlock, crossRegionReplication, replicationTargetRegion; `extra`: `additionalProperties: {type: string}`; status `volumeId`string,`observedGeneration`int64).`openapi/v1.yaml`: add `deletionPolicy` to the DataResource spec schema.
- [ ] **Step 3:** Go behavior note (document in the commit, no Go reconciler change): Go ignores `deletionPolicy`; existing resources default to `Retain` on read, which only Rust honors.
- [ ] **Step 4:** `go test ./apis/v1/... ./services/k8s-controller/...` PASS; `npx @stoplight/spectral-cli lint openapi/v1.yaml` clean (`make lint`).
- [ ] **Step 5:** Commit `fix(crd): complete DataResource schema (external config, volumeId, observedGeneration) and add spec.deletionPolicy`.

---

## Task 4: Cargo workspace — add both crate skeletons

**Files:** Modify `Cargo.toml`, `deny.toml`; Create `crates/nest-storage-provider/{Cargo.toml,src/lib.rs}`, `services/svc-storage/{Cargo.toml,src/main.rs}`.

**Interfaces:** Produces compiling empty crates so later tasks (including parallel provider tasks) never edit the root manifest.

- [ ] **Step 1:** Root `Cargo.toml` `members = ["crates/nest-gating", "crates/nest-storage-provider", "services/svc-streaming", "services/svc-storage"]`; add to `[workspace.dependencies]` only the crates shared by both new crates (`async-trait = "=0.1.x"`, `thiserror`/`serde`/`tokio`/`tracing` already present) — penguin-rust-dev picks exact current versions.
- [ ] **Step 2:** `nest-storage-provider/Cargo.toml`: `[features] default = ["aws","gcp","azure","do","vultr","linode"]`, one empty feature per provider; `lib.rs` = crate doc + `#![forbid(unsafe_code)]`. `svc-storage/Cargo.toml`: deps mirroring `services/svc-streaming/Cargo.toml` (kube, k8s-openapi, axum, prometheus, opentelemetry\*, tracing-subscriber, getrandom not needed) + `nest-gating` (features `posthog-client`) + `nest-storage-provider` path dep `default-features = true`; dev-deps `tower`, `http`, `serde_yaml_ng`. `main.rs` = `fn main() {}` with the doc header.
- [ ] **Step 3:** Verify: `cargo build --workspace --locked` (after `cargo generate-lockfile` once), `cargo deny check` clean (if a new license is needed, add to `deny.toml` `allow` with a one-line justification — never an advisory `ignore`), `cargo metadata` lists both new members and still excludes `pkg/sdk/rust`.
- [ ] **Step 4:** Commit `build(rust): add nest-storage-provider and svc-storage workspace members`.

---

## Task 5: `config.rs` — env config incl. configurable RGW (spec §9 item 3)

**Files:** Create `services/svc-storage/src/config.rs`.

**Interfaces — Produces:**

```rust
pub struct RgwConfig { pub store: String, pub namespace: String, pub endpoint: String }
pub struct Config {
    pub owned_types: BTreeSet<String>,        // NEST_RUST_OWNED_TYPES
    pub rgw: RgwConfig,
    pub lease_namespace: String,              // NEST_NAMESPACE, default "default"
    pub provider_timeout: Duration,           // NEST_PROVIDER_TIMEOUT_SECS, default 5
    pub provision_timeout: Duration,          // NEST_PROVIDER_PROVISION_TIMEOUT_SECS, default 60
}
impl Config { pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config, Error>; }
```

RGW env: `NEST_RGW_STORE` (default `nest-rgw`), `NEST_RGW_NAMESPACE` (default `rook-ceph`), `NEST_RGW_ENDPOINT` (default `format!("s3://{store}.{namespace}.svc.cluster.local")` — byte-identical to the Go literal when defaults apply). `store`/`namespace` must be DNS-1123 labels; endpoint scheme ∈ `s3|http|https` else `Error::Config`.

- [ ] **Step 1 (RED):**

```rust
#[test]
fn defaults_match_go_literals() {
    let c = Config::from_lookup(|_| None).unwrap();
    assert_eq!(c.rgw.store, "nest-rgw");
    assert_eq!(c.rgw.namespace, "rook-ceph");
    assert_eq!(c.rgw.endpoint, "s3://nest-rgw.rook-ceph.svc.cluster.local");
    assert!(c.owned_types.is_empty());
    assert_eq!(c.provider_timeout, Duration::from_secs(5));
}
#[test]
fn overrides_and_owned_types_parse() {
    let env: HashMap<&str, &str> = [("NEST_RGW_STORE","my-store"),("NEST_RGW_NAMESPACE","ceph"),
        ("NEST_RUST_OWNED_TYPES"," filesystem , ,pvc/file,")].into();
    let c = Config::from_lookup(|k| env.get(k).map(|s| s.to_string())).unwrap();
    assert_eq!(c.rgw.endpoint, "s3://my-store.ceph.svc.cluster.local");
    assert_eq!(c.owned_types, ["filesystem","pvc/file"].iter().map(|s| s.to_string()).collect());
}
#[test]
fn rejects_bad_scheme_and_bad_dns_label() {
    assert!(Config::from_lookup(|k| (k=="NEST_RGW_ENDPOINT").then(|| "ftp://x".into())).is_err());
    assert!(Config::from_lookup(|k| (k=="NEST_RGW_STORE").then(|| "Bad_Name".into())).is_err());
}
```

(`unwrap` allowed in tests.) Run → FAIL.

- [ ] **Step 2:** Implement `config.rs` + the `Error::Config(String)` variant is added in T6 — here define a local `pub type Result<T> = std::result::Result<T, crate::error::Error>`; if T6 hasn't landed, create `error.rs` with only `Config(String)` and extend in T6 (T6 owns the full enum).
- [ ] **Step 3:** **Consumer survey (recorded in the commit body, not code):** `grep -rn "nest-rgw\|s3://nest-rgw\|bucket-name"` outside `docs/` — plan-time result: the literal `s3://nest-rgw.rook-ceph.svc.cluster.local` and annotation `nest.penguintech.io/bucket-name` are written only by `object_reconciler.go:53,58` and asserted only in `controllers_test.go`; velero/cnpg values use `rook-ceph-rgw-nest-rgw…` (a different, Rook-generated Service) and `postgres_reconciler.go:107` uses its own literal — **no consumer parses the endpoint**. Re-run the grep at build time; any new consumer found → stop and report.
- [ ] **Step 4:** `cargo test -p svc-storage config` PASS; clippy clean.
- [ ] **Step 5:** Commit `feat(svc-storage): env config with configurable RGW store/namespace/endpoint`.

---

## Task 6: `crd.rs`, `error.rs`, `status.rs`

**Files:** Create `services/svc-storage/src/{crd.rs,error.rs,status.rs}`.

**Interfaces — Produces:**

```rust
// crd.rs  (kube CustomResource, group nest.penguintech.io, version v1, kind DataResource, namespaced, status = DataResourceStatus)
pub struct DataResourceSpec {
    pub r#type: String, pub category: Option<String>, pub tenant: String,
    pub origination: Option<String>,                 // managed|imported|external
    pub size: Option<ResourceSize>,                  // storage: Option<String>
    pub tls: Option<TlsSpec>,                        // at_rest_kms_id (json "atRestKmsId")
    pub external: Option<ExternalSpec>,
    pub deletion_policy: Option<DeletionPolicy>,     // json "deletionPolicy"
}
pub enum DeletionPolicy { Retain, Delete }          // serde exact strings; Default = Retain
impl DataResourceSpec { pub fn policy(&self) -> DeletionPolicy; }   // None => Retain
pub struct ExternalSpec { provider: String, region, resource_id (json resourceId), credential_secret, endpoint: Option<String>,
                          extra: Option<BTreeMap<String,String>>, block_volume: Option<BlockVolumeConfig>, object_bucket: Option<ObjectBucketConfig> }
pub struct DataResourceStatus { phase, conditions: Option<Vec<Condition>>, endpoints: Option<ResourceEndpoints>,
                                observed_generation: Option<i64>, volume_id: Option<String> }   // all skip_serializing_if none; camelCase
#[cfg(test)] pub(crate) mod fixtures { pub fn dr(ty: &str, tenant: &str) -> DataResource; } // ns "tenant-a", name "d1", uid "12345678-aaaa-bbbb-cccc-000000000000", generation 1, class irrelevant

// error.rs
pub enum Error { MissingName, MissingNamespace, Kube(kube::Error), Serialize(serde_json::Error), Config(String),
    InvalidSize(String), InvalidSpec(String), SsaConflict{kind:String,name:String}, ImmutableField(String),
    StorageClassNotFound(String), EncryptionNotConfigured{class:String,kms_id:String}, NamespaceNotReady(String),
    QuotaExceeded(String), Finalizer(Box<dyn std::error::Error+Send+Sync>), Other(String) }
impl Error { pub fn is_permanent(&self) -> bool; pub fn reason(&self) -> &'static str; }   // permanent: InvalidSize, InvalidSpec, ImmutableField, StorageClassNotFound, EncryptionNotConfigured, QuotaExceeded
pub type Result<T> = std::result::Result<T, Error>;

// status.rs
pub fn upsert_condition(conds: &mut Vec<Condition>, new: Condition);
pub fn condition(type_: &str, ok: bool, reason: &str, message: &str, generation: Option<i64>) -> Condition;
pub struct Outcome { pub status: DataResourceStatus, pub requeue: Duration }
pub fn provisioning(existing: &[Condition], generation: Option<i64>, msg: &str) -> DataResourceStatus;
pub fn ready(existing: &[Condition], generation: Option<i64>, endpoint: Option<String>, volume_id: Option<String>) -> DataResourceStatus;
pub fn failed(existing: &[Condition], generation: Option<i64>, reason: &str, msg: &str) -> DataResourceStatus;
pub const REQUEUE_PROVISIONING: Duration = 15s; REQUEUE_READY = 300s; REQUEUE_GATED = 60s;
```

- [ ] **Step 1 (RED):**

```rust
#[test]
fn spec_roundtrips_go_json() {
    let spec: DataResourceSpec = serde_json::from_value(serde_json::json!({
        "type":"ebs","tenant":"t","origination":"external","deletionPolicy":"Delete",
        "tls":{"atRestKmsId":"k1"},
        "external":{"provider":"aws","resourceId":"vol-1","credentialSecret":"c",
                    "blockVolume":{"sizeGB":50,"multiAttach":true},"extra":{"a":"b"}}})).unwrap();
    assert_eq!(spec.policy(), DeletionPolicy::Delete);
    assert_eq!(spec.external.as_ref().unwrap().block_volume.as_ref().unwrap().size_gb, 50);
}
#[test] fn policy_defaults_to_retain() { assert_eq!(fixtures::dr("pvc/block","t").spec.policy(), DeletionPolicy::Retain); }
#[test]
fn status_serializes_camel_case_and_skips_none() {
    let s = DataResourceStatus { phase: Some("Ready".into()), volume_id: Some("v".into()), observed_generation: Some(2), ..Default::default() };
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["volumeId"], "v"); assert_eq!(v["observedGeneration"], 2); assert!(v.get("endpoints").is_none());
}
#[test]
fn failed_status_has_failed_condition_and_phase() { /* failed(&[], Some(1), "InvalidSize", "bad") -> phase Failed, condition Failed=True reason InvalidSize */ }
#[test]
fn upsert_replaces_same_type_only() { /* two types -> len 2; same type twice -> len 1 and latest message */ }
#[test]
fn permanent_errors_are_classified() { assert!(Error::InvalidSize("x".into()).is_permanent()); assert!(!Error::NamespaceNotReady("n".into()).is_permanent()); }
```

- [ ] **Step 2:** `cargo test -p svc-storage crd status error` → FAIL. **Step 3:** Implement (field names/JSON exactly as the Go types + T3 CRD; `observed_generation` etc.). Fill in `Error` variants referenced by T5.
- [ ] **Step 4:** tests PASS; clippy clean. **Step 5:** Commit `feat(svc-storage): DataResource CRD type (extended), Error, status helpers`.

---

## Task 7: `categories.rs` (SSOT embed) + `controller.rs` (predicate, backoff)

**Files:** Create `services/svc-storage/src/{categories.rs,controller.rs}`; Modify `services/svc-storage/Cargo.toml` (`serde_yaml_ng` as a normal dependency for the embed parse).

**Interfaces — Produces:**

```rust
// categories.rs — include_str!("../../../apis/v1/categories.yaml"), parsed once in a LazyLock<BTreeMap<String,Vec<String>>>
pub enum Category { Object, Volume }
pub fn category_for_type(ty: &str) -> Option<&'static str>;        // from SSOT: "object" | "volume" | other categories too
pub enum Kind { Object, PvcBlock, PvcFile, Filesystem, ExternalBlock, ExternalObject }
pub fn kind_of(ty: &str) -> Option<Kind>;
pub const P2A_TYPES: &[&str];            // 4 in-cluster + 13 external (exact lists in T2)
pub const EXTERNAL_BLOCK_TYPES: &[&str]; pub const EXTERNAL_OBJECT_TYPES: &[&str];

// controller.rs
pub const OWNED_TYPES_ENV: &str = "NEST_RUST_OWNED_TYPES";
pub fn parse_owned_types(raw: &str) -> BTreeSet<String>;
pub fn should_reconcile(category: Option<&str>, ty: &str, owned: &BTreeSet<String>) -> bool;   // ty ∈ owned ∩ P2A_TYPES; if category set it must equal category_for_type(ty)
pub fn owns(dr: &DataResource, owned: &BTreeSet<String>) -> bool;
pub struct Backoff { .. }                // per-object consecutive-failure counter
impl Backoff { pub fn new() -> Self; pub fn on_error(&self, key: &str) -> Duration; pub fn on_success(&self, key: &str); }  // min(2^n * 2s, 300s) + jitter in [0, 25%]
pub fn error_policy(dr: Arc<DataResource>, err: &Error, ctx: Arc<Runtime>) -> Action;  // permanent => Action::await_change(); transient => requeue(backoff)
```

(`Runtime` = the main-state struct from T17 holding `backoff: Backoff`; define a small `pub trait HasBackoff { fn backoff(&self) -> &Backoff; }` here so `error_policy` stays testable without `main`.)

- [ ] **Step 1 (RED):**

```rust
#[test]
fn p2a_types_are_exactly_object_volume_minus_nfs_iscsi() {
    // contract/drift: P2A = (SSOT object ∪ volume) − {nfs, iscsi}, nothing unowned, nothing extra
    let ssot: BTreeSet<&str> = ["object","volume"].iter().flat_map(|c| types_in_category(c)).collect();
    let p2a: BTreeSet<&str> = P2A_TYPES.iter().copied().collect();
    let expected: BTreeSet<&str> = ssot.into_iter().filter(|t| *t != "nfs" && *t != "iscsi").collect();
    assert_eq!(p2a, expected); assert_eq!(p2a.len(), 17);
}
#[test] fn external_types_map_to_object_or_volume() {
    for t in EXTERNAL_BLOCK_TYPES { assert_eq!(category_for_type(t), Some("volume")); }
    for t in EXTERNAL_OBJECT_TYPES { assert_eq!(category_for_type(t), Some("object")); }
}
#[test] fn predicate_cases() {
    let owned = parse_owned_types("filesystem,ebs");
    assert!(should_reconcile(None, "filesystem", &owned));                    // unset category must not fall through both controllers
    assert!(should_reconcile(Some("volume"), "ebs", &owned));
    assert!(!should_reconcile(Some("object"), "ebs", &owned));                // mismatched category
    assert!(!should_reconcile(Some("volume"), "pvc/file", &owned));           // not owned yet
    assert!(!should_reconcile(Some("volume"), "nfs", &parse_owned_types("nfs"))); // never touch P2b types even if listed
    assert!(!should_reconcile(None, "filesystem", &BTreeSet::new()));
}
#[test] fn backoff_doubles_caps_and_resets() {
    let b = Backoff::new();
    let d1 = b.on_error("k"); let d2 = b.on_error("k");
    assert!(d2 >= d1); for _ in 0..20 { assert!(b.on_error("k") <= Duration::from_secs(300 + 75)); }
    b.on_success("k"); assert!(b.on_error("k") <= Duration::from_secs(3));
}
#[test] fn error_policy_permanent_awaits_change_transient_requeues() { /* InvalidSize -> Action::await_change(); NamespaceNotReady -> requeue(Some) */ }
```

- [ ] **Step 2:** FAIL. **Step 3:** Implement (the `include_str!` path is relative to the file; the Dockerfile in T18 must copy `apis/v1/categories.yaml`). Parse failure of the embedded YAML is a **startup** `Error::Config`, surfaced from `LazyLock` via a `pub fn init() -> Result<()>` called from `main` (no panic).
- [ ] **Step 4:** PASS; clippy clean. **Step 5:** Commit `feat(svc-storage): SSOT-embedded categories, strangler predicate, backoff policy`.

---

## Task 8: Copied infra modules — lease, lease_io, server, telemetry, otlp

**Files:** Create `services/svc-storage/src/{lease.rs,lease_io.rs,server.rs,telemetry.rs,otlp.rs}` copied from `services/svc-streaming/src/` and adapted.

**Interfaces — Produces:** same public API as the svc-streaming files (`lease::{LEASE_DURATION,RENEW_INTERVAL,STEP_DOWN_AFTER,should_step_down,LeaseAction,evaluate}`, `lease_io::LeaderElector`, `server::{AppState,router}`, `otlp::Telemetry::init() -> Result<(Telemetry, Arc<Metrics>)>`, `telemetry::{Metrics,DEFAULT_SERVICE_NAME,resolve_endpoint,resolve_service_name,local_metrics}`) with these changes: `DEFAULT_SERVICE_NAME = "svc-storage"`; `Metrics` gains

```rust
impl Metrics {
    pub fn record_reconcile(&self, ty: &str, ok: bool, seconds: f64);          // counter nest_storage_reconciles_total{type,result} + histogram nest_storage_reconcile_duration_seconds
    pub fn record_provider_call(&self, provider: &str, op: &str, ok: bool, seconds: f64); // histogram nest_storage_provider_call_duration_seconds{provider,op}
    pub fn set_active(&self, phase: &str, n: i64);                              // gauge nest_storage_active_resources{phase}
}
```

Labels carry type/provider/op/phase only — never tenant, names, or secrets.

- [ ] **Step 1 (RED):** Port every unit test from the svc-streaming files (lease evaluate matrix, `should_step_down`, router `/healthz` `/readyz` `/metrics` via `tower::ServiceExt::oneshot`, `resolve_endpoint`/`resolve_service_name`) and add:

```rust
#[test]
fn metrics_render_includes_storage_series_with_bounded_labels() {
    let m = telemetry::local_metrics().unwrap();
    m.record_reconcile("filesystem", true, 0.02); m.record_provider_call("aws","provision_block_volume", false, 1.5); m.set_active("Ready", 3);
    let out = m.render().unwrap();
    for s in ["nest_storage_reconciles_total","nest_storage_reconcile_duration_seconds_bucket",
              "nest_storage_provider_call_duration_seconds_bucket","nest_storage_active_resources"] { assert!(out.contains(s), "{s}"); }
    assert!(!out.contains("tenant"));
}
```

- [ ] **Step 2:** FAIL. **Step 3:** Copy + adapt (module docs, names, new metrics); `lease_io.rs`/`otlp.rs`/`main.rs` stay coverage-ignored (existing `RUST_COV_IGNORE`, see T20). **Do not** create or reference a shared crate.
- [ ] **Step 4:** `cargo test -p svc-storage lease server telemetry` PASS; clippy clean. **Step 5:** Commit `feat(svc-storage): lease/server/telemetry modules adapted from svc-streaming`.

---

## Task 9: `gate.rs` — derived-category gate

**Files:** Create `services/svc-storage/src/gate.rs`.

**Interfaces:** Consumes `nest_gating::Gate::evaluate(&self, category:&str, namespace:&str, tenant:&str) -> GateDecision`, `categories::category_for_type`. Produces:

```rust
pub const GATED_CONDITION_TYPE: &str = "Gated";
pub enum Decision { Allowed, Denied(DataResourceStatus) }
pub fn gate_category(dr: &DataResource) -> Option<&'static str>;   // category_for_type(spec.type); NEVER spec.category
pub async fn check_blocking(gate: &Arc<nest_gating::Gate>, dr: &DataResource, existing: Vec<Condition>, last_transition: Time) -> Result<Decision>;
```

Runs the sync `Gate::evaluate` inside `tokio::task::spawn_blocking` (PostHog via blocking HTTP); join error → `Error::Other` (never a panic). Deny → `phase=Pending`, `Gated=False` with decision code/message, `endpoints`/`observed_generation` left `None` so a gate flip does not wipe an earlier endpoint. Unknown type (`gate_category` None) → `Error::InvalidSpec`.

- [ ] **Step 1 (RED):** fakes mirroring svc-streaming's `OnFlag`/`FixedTier` (`impl FlagProvider`, `impl TierProvider`); tests:

```rust
#[tokio::test] async fn allowed_when_flag_on_free_tier_never_asks_tier_provider() { /* object+volume: FlagProvider on, TierProvider returns Err("must not be called") => still Allowed (Free short-circuit; issue #43 stays open) */ }
#[tokio::test] async fn flag_off_denies_with_pending_and_gated_false() { /* status.phase==Pending, Gated=False reason nest.gate.flag_disabled, endpoints None */ }
#[tokio::test] async fn flag_error_with_no_cache_denies_fail_safe() { /* FlagProvider Err => Denied, no panic */ }
#[tokio::test] async fn gate_uses_derived_category_not_spec_category() {
    // regression Review-Focus #1: spec.category = None for type=ebs, external origination -> evaluated flag key must be "nest.volume"
    let seen = Arc::new(Mutex::new(vec![])); /* recording FlagProvider */
    let dr = fixtures::dr("ebs","t"); assert!(dr.spec.category.is_none());
    check_blocking(&gate(seen.clone()), &dr, vec![], now()).await.unwrap();
    assert_eq!(seen.lock().unwrap()[0], "nest.volume");
}
#[tokio::test] async fn denial_preserves_unrelated_condition() { /* existing Ready cond survives upsert */ }
```

- [ ] **Step 2:** FAIL. **Step 3:** Implement. **Step 4:** PASS; clippy. **Step 5:** Commit `feat(svc-storage): derived-category fail-safe gate adapter`.

---

## Task 10: `store.rs` — Store trait, ApplyMode/SSA adoption, KubeStore, test doubles

**Files:** Create `services/svc-storage/src/store.rs` (trait + `KubeStore` + `#[cfg(test)] pub(crate) mod testing { FakeStore, MockApi }`).

**Interfaces — Produces:**

```rust
pub const FIELD_MANAGER: &str = "nest-svc-storage";
pub enum ApplyMode { Normal, Adopt }          // Adopt => PatchParams::force() + tracing::warn!(adopting=true); Normal => no force (conflict => Error::SsaConflict)
pub enum ChildKind { Pvc, Secret }

pub trait Store: Send + Sync {
    fn get_namespace(&self, name: &str) -> impl Future<Output = Result<Option<Namespace>>> + Send;
    fn create_namespace(&self, ns: &Namespace) -> impl Future<Output = Result<()>> + Send;            // 409 AlreadyExists => Ok
    fn create_network_policy_if_absent(&self, ns: &str, np: &NetworkPolicy) -> impl Future<Output = Result<()>> + Send;
    fn get_pvc(&self, ns: &str, name: &str) -> impl Future<Output = Result<Option<PersistentVolumeClaim>>> + Send;
    fn apply_pvc(&self, pvc: &PersistentVolumeClaim, mode: ApplyMode) -> impl Future<Output = Result<()>> + Send;
    fn delete_pvc(&self, ns: &str, name: &str) -> impl Future<Output = Result<()>> + Send;            // 404 => Ok
    fn get_storage_class(&self, name: &str) -> impl Future<Output = Result<Option<StorageClass>>> + Send;
    fn get_secret(&self, ns: &str, name: &str) -> impl Future<Output = Result<Option<Secret>>> + Send;
    fn apply_secret(&self, s: &Secret, mode: ApplyMode) -> impl Future<Output = Result<()>> + Send;
    fn delete_secret(&self, ns: &str, name: &str) -> impl Future<Output = Result<()>> + Send;
    fn get_object_store_user(&self, ns: &str, name: &str) -> impl Future<Output = Result<Option<DynamicObject>>> + Send;   // ceph.rook.io/v1 CephObjectStoreUser
    fn apply_object_store_user(&self, o: &DynamicObject, mode: ApplyMode) -> impl Future<Output = Result<()>> + Send;
    fn delete_object_store_user(&self, ns: &str, name: &str) -> impl Future<Output = Result<()>> + Send;
    fn strip_owner_refs(&self, kind: ChildKind, ns: &str, name: &str, owner_uid: &str) -> impl Future<Output = Result<()>> + Send; // JSON patch: test resourceVersion + replace ownerReferences minus owner_uid
    fn tenant_quota_exceeded(&self, dr_ns: &str, tenant: &str) -> impl Future<Output = Result<Option<String>>> + Send;           // Tenant CR status.conditions QuotaExceeded=True -> Some(message); absent Tenant -> None
    fn patch_status(&self, dr_ns: &str, dr_name: &str, status: &DataResourceStatus) -> impl Future<Output = Result<()>> + Send;    // merge patch on /status
    fn apply_dr_annotation(&self, dr_ns: &str, dr_name: &str, key: &str, value: &str) -> impl Future<Output = Result<()>> + Send; // SSA metadata-only apply
    fn replace_finalizers(&self, dr_ns: &str, dr_name: &str, resource_version: &str, finalizers: &[String]) -> impl Future<Output = Result<()>> + Send; // merge patch with metadata.resourceVersion precondition; 409 => Error::Kube (requeue)
}
pub fn mode_for(existing: Option<&ObjectMeta>) -> ApplyMode;   // existing object whose managedFields has no entry with manager == FIELD_MANAGER => Adopt; absent object or present entry => Normal
pub fn owned_by(meta: &ObjectMeta, dr_ns: &str, dr_name: &str) -> bool;  // label dataresource==dr_name AND (label dataresource-namespace==dr_ns OR label absent [legacy])
pub struct KubeStore { .. } impl KubeStore { pub fn new(client: Client) -> Self }
```

Every non-GET request carries `fieldManager=nest-svc-storage` (SSA and merge/JSON patches alike). `Api<DynamicObject>` uses `ApiResource::from_gvk` for `ceph.rook.io/v1/CephObjectStoreUser`. Test doubles: `FakeStore` (in-memory maps; records `Vec<Write{kind,ns,name,mode}>`; scripted `fail_next`), `MockApi` (`tower::service_fn` over `Request<Body>` recording `(method, path, query, body)` and returning scripted `(status, json)`).

- [ ] **Step 1 (RED):**

```rust
#[test] fn mode_is_adopt_only_when_object_exists_without_our_manager() {
    assert!(matches!(mode_for(None), ApplyMode::Normal));
    let go_made = meta_with_managers(&["manager"]);          assert!(matches!(mode_for(Some(&go_made)), ApplyMode::Adopt));
    let ours   = meta_with_managers(&["nest-svc-storage"]);   assert!(matches!(mode_for(Some(&ours)), ApplyMode::Normal));
}
#[test] fn owned_by_requires_matching_labels_and_tolerates_legacy() {
    assert!(owned_by(&labels(&[("nest.penguintech.io/dataresource","d1"),("nest.penguintech.io/dataresource-namespace","ns")]), "ns","d1"));
    assert!(owned_by(&labels(&[("nest.penguintech.io/dataresource","d1")]), "ns","d1"));           // legacy (Go-created) object
    assert!(!owned_by(&labels(&[("nest.penguintech.io/dataresource","d1"),("nest.penguintech.io/dataresource-namespace","other")]), "ns","d1"));
    assert!(!owned_by(&labels(&[("nest.penguintech.io/dataresource","d2")]), "ns","d1"));
}
#[tokio::test] async fn every_write_carries_field_manager() {
    let api = MockApi::ok_all(); let store = KubeStore::new(api.client());
    store.apply_pvc(&pvc(), ApplyMode::Normal).await.unwrap();
    store.patch_status("ns","d1",&DataResourceStatus::default()).await.unwrap();
    store.replace_finalizers("ns","d1","7",&["nest.penguintech.io/svc-storage".into()]).await.unwrap();
    for r in api.writes() { assert!(r.query.contains("fieldManager=nest-svc-storage"), "{r:?}"); }
    assert!(api.writes().len() == 3);
}
#[tokio::test] async fn normal_apply_never_forces_and_adopt_always_forces() { /* query contains force=true only for Adopt */ }
#[tokio::test] async fn ssa_409_maps_to_ssa_conflict() { /* MockApi returns 409 Conflict Status => Err(Error::SsaConflict{..}) */ }
#[tokio::test] async fn delete_404_is_ok() { /* delete_pvc / delete_secret / delete_object_store_user */ }
#[tokio::test] async fn status_patch_targets_status_subresource() { /* path ends /dataresources/d1/status */ }
#[tokio::test] async fn strip_owner_refs_keeps_other_owners() { /* body filters only owner_uid */ }
```

- [ ] **Step 2:** FAIL. **Step 3:** Implement `KubeStore` + `testing` doubles (`pub(crate)`, consumed by T11–T17, T30). **Step 4:** PASS; clippy clean. **Step 5:** Commit `feat(svc-storage): Store trait with SSA adopt/normal modes, KubeStore, test doubles`.

---

## Task 11: `finalizer.rs` — dual-finalizer adoption + cleanup entry

**Files:** Create `services/svc-storage/src/finalizer.rs`.

**Interfaces — Produces:**

```rust
pub const FINALIZER: &str = "nest.penguintech.io/svc-storage";
pub const GO_FINALIZER: &str = "nest.penguintech.io/dataresource";
pub enum Step { AddedRust, RemovedGo, Proceed, Cleanup }     // what the reconcile should do next
pub async fn ensure<S: Store>(dr: &DataResource, store: &S) -> Result<Step>;
pub async fn release<S: Store>(dr: &DataResource, store: &S) -> Result<()>;   // after successful cleanup: remove Rust finalizer AND any lingering Go finalizer
```

`ensure` semantics: deletionTimestamp set → `Cleanup` (never adds finalizers, never gated). Else: no Rust finalizer → add it (keeping existing others), return `AddedRust`; Rust present and Go present → remove Go, return `RemovedGo` (**add-then-remove, two separate patches, each with the object's `resourceVersion`**, so a crash between them leaves both finalizers — safe); only Rust present → `Proceed`. Each patch preserves unrelated finalizers (e.g. `foregroundDeletion`, other controllers').

- [ ] **Step 1 (RED):** with `FakeStore` recording `replace_finalizers` calls:

```rust
#[tokio::test] async fn adds_rust_finalizer_when_none() { /* dr with no finalizers -> Step::AddedRust; recorded == [FINALIZER] */ }
#[tokio::test] async fn go_finalized_resource_adds_rust_before_removing_go() {
    let dr = with_finalizers(fixtures::dr("pvc/file","t"), &[GO_FINALIZER]);
    assert_eq!(ensure(&dr,&s).await.unwrap(), Step::AddedRust);
    assert_eq!(s.finalizer_writes(), vec![vec![GO_FINALIZER, FINALIZER]]);          // add-first, Go still present
    let dr2 = with_finalizers(fixtures::dr("pvc/file","t"), &[GO_FINALIZER, FINALIZER]);
    assert_eq!(ensure(&dr2,&s).await.unwrap(), Step::RemovedGo);
    assert_eq!(s.finalizer_writes().last().unwrap(), &vec![FINALIZER]);
}
#[tokio::test] async fn unrelated_finalizers_preserved() { /* ["foregroundDeletion"] + Rust -> writes keep it */ }
#[tokio::test] async fn deleting_resource_is_cleanup_and_writes_nothing() { /* deletionTimestamp set, only Go finalizer -> Step::Cleanup, zero writes, gate not consulted */ }
#[tokio::test] async fn release_removes_both_rust_and_legacy_go() { /* [Go, Rust, other] -> [other] */ }
#[tokio::test] async fn stale_resource_version_conflict_surfaces_for_requeue() { /* FakeStore.fail_next(409) -> Err(Error::Kube(..)) is_permanent()==false */ }
```

- [ ] **Step 2:** FAIL. **Step 3:** Implement (uses `dr.metadata.resource_version` as the precondition). **Step 4:** PASS. **Step 5:** Commit `feat(svc-storage): dual-finalizer adoption and release (deletion never gated)`.

---

## Task 12: `namespace.rs` — tenant namespace guard + quota check

**Files:** Create `services/svc-storage/src/namespace.rs`.

**Interfaces — Produces:**

```rust
pub fn build_namespace(tenant: &str) -> Namespace;            // labels {"nest.penguintech.io/managed":"true","nest.penguintech.io/tenant":tenant}
pub fn build_default_deny(ns: &str) -> NetworkPolicy;          // port of ensureTenantNetworkPolicies (dataresource_controller.go:410-): name "nest-default-deny", labels managed=true,type=default-deny, deny ingress+egress, allow same-namespace pods, DNS to kube-system, and the controller/gateway egress rules exactly as Go
pub async fn ensure_tenant<S: Store>(tenant: &str, store: &S) -> Result<()>;   // get ns: absent => create (409 ok); Terminating => Err(NamespaceNotReady); then create_network_policy_if_absent (failure logged, NOT fatal — Go parity)
pub async fn check_quota<S: Store>(dr_ns: &str, tenant: &str, store: &S) -> Result<()>;   // Some(msg) => Err(Error::QuotaExceeded(msg))
pub fn allowed_write_namespaces(dr: &DataResource, rgw: &RgwConfig) -> [String; 2];       // [spec.tenant, rgw.namespace] — follow-up #39 consumption
```

**Design note (flag):** the spec says tenant-namespace/admission bits stay in Go until P5, but the Go skip means a tenant whose only DataResources are Rust-owned would never get a namespace. This task ports **only** create-if-absent + label backfill + the default-deny policy (idempotent, create-if-absent, never mutates an existing policy). Namespace PSA labels are **not** added (Go parity; follow-up #44 stays open).

- [ ] **Step 1 (RED):**

```rust
#[tokio::test] async fn creates_missing_namespace_with_labels_and_default_deny() {
    let s = FakeStore::default(); ensure_tenant("t1", &s).await.unwrap();
    assert_eq!(s.namespace("t1").labels["nest.penguintech.io/tenant"], "t1");
    assert!(s.network_policy("t1","nest-default-deny").is_some());
}
#[tokio::test] async fn existing_namespace_and_policy_untouched() { /* no create calls recorded */ }
#[tokio::test] async fn terminating_namespace_is_namespace_not_ready() {
    let s = FakeStore::with_namespace("t1", Some("Terminating"));
    assert!(matches!(ensure_tenant("t1",&s).await, Err(Error::NamespaceNotReady(_))));   // Review Focus #4
}
#[tokio::test] async fn network_policy_failure_is_not_fatal() { /* FakeStore.fail_next_np(500) -> Ok(()) + warn */ }
#[tokio::test] async fn quota_exceeded_condition_blocks() { /* tenant_quota_exceeded -> Some("pods") => Err(QuotaExceeded) permanent; None => Ok */ }
#[test] fn default_deny_matches_go_policy_shape() { /* policy_types == [Ingress, Egress]; empty pod selector; >=3 egress rules incl. kube-system DNS (udp/tcp 53) */ }
#[test] fn write_namespaces_are_only_tenant_and_rgw() { /* follow-up #39: [tenant, rook-ceph] */ }
```

- [ ] **Step 2:** FAIL. **Step 3:** Implement (read the Go policy body in full at build time and port rule-for-rule). **Step 4:** PASS. **Step 5:** Commit `feat(svc-storage): tenant namespace guard, default-deny policy, quota check`.

---

## Task 13: `volume.rs` — shared PVC engine + `filesystem` slice (first flip)

**Files:** Create `services/svc-storage/src/volume.rs`.

**Interfaces — Produces:**

```rust
pub struct PvcProfile { pub kind: Kind, pub suffix: &'static str, pub default_class: &'static str, pub access_mode: &'static str, pub scheme: &'static str, pub verify_kms: bool }
pub const FILESYSTEM: PvcProfile = PvcProfile{ kind: Kind::Filesystem, suffix:"cephfs",     default_class:"nest-fs",     access_mode:"ReadWriteMany", scheme:"cephfs",     verify_kms:false };
pub const FILE:       PvcProfile = PvcProfile{ kind: Kind::PvcFile,    suffix:"cephfs-rwo", default_class:"nest-fs-rwo", access_mode:"ReadWriteOnce", scheme:"cephfs-rwo", verify_kms:false };   // T14
pub const BLOCK:      PvcProfile = PvcProfile{ kind: Kind::PvcBlock,   suffix:"rbd",        default_class:"nest-block",  access_mode:"ReadWriteOnce", scheme:"rbd",        verify_kms:true  };   // T15
pub fn pvc_name(p: &PvcProfile, tenant: &str, dr_name: &str) -> String;            // "{tenant}-{dr_name}-{suffix}"
pub fn storage_size(spec: &DataResourceSpec) -> Result<Quantity>;                   // None/"" => "10Gi"; parse via k8s Quantity; must be > 0 and plain bytes-integral, else Error::InvalidSize
pub fn storage_class(dr: &DataResource, p: &PvcProfile) -> String;                  // annotation nest.penguintech.io/storage-class else default_class
pub fn endpoint(p: &PvcProfile, pvc: &str, ns: &str) -> String;                    // "{scheme}://{pvc}.{ns}.svc.cluster.local"
pub fn child_labels(dr: &DataResource) -> BTreeMap<String,String>;                  // tenant, dataresource, dataresource-namespace
pub fn owner_refs(dr: &DataResource) -> Option<Vec<OwnerReference>>;               // Some ONLY if dr.namespace == spec.tenant AND policy == Delete (so GC matches policy); never cross-namespace
pub fn build_pvc(dr: &DataResource, p: &PvcProfile, size: &Quantity, class: &str, existing: Option<&PersistentVolumeClaim>) -> PersistentVolumeClaim;
pub async fn reconcile_pvc<S: Store>(dr: &DataResource, p: &PvcProfile, store: &S) -> Result<Outcome>;
pub async fn cleanup_pvc<S: Store>(dr: &DataResource, p: &PvcProfile, store: &S) -> Result<()>;
```

**Semantics (binding):**

- New PVC: full spec (`accessModes=[p.access_mode]`, `storageClassName`, `resources.requests.storage`), labels = `child_labels`, `apply_pvc(.., ApplyMode::Normal)`; status `provisioning("PVC created")`.
- Existing PVC: `mode = mode_for(existing.metadata)`. The apply body for an **existing** PVC contains **only** metadata (labels/ownerRefs) and — only when expansion is requested **and** allowed — `spec.resources.requests.storage`; it **never** sends `accessModes`, `storageClassName`, or `volumeName` (spec immutable post-bind). Immutability check _before any write_: existing `storageClassName` ≠ desired class, or `accessModes` ≠ `[p.access_mode]` → `Error::ImmutableField` (→ `Failed`, zero writes). Size: requested < current → `ImmutableField` (shrink); requested > current → allowed only if the StorageClass `allowVolumeExpansion == Some(true)` else `ImmutableField`.
- Legacy ownerRefs: if the existing child has an ownerRef to `dr.uid` and `owner_refs(dr)` is `None` → `store.strip_owner_refs(Pvc, ns, name, uid)` (releases the Go-written cross-namespace / Retain-incompatible owner ref).
- Bound (`status.phase == "Bound"`) → `ready(.., endpoint, None)`, requeue `REQUEUE_READY`; else `provisioning("Waiting for PVC to bind (current: <phase>)")`, requeue 15s.
- `cleanup_pvc`: policy `Retain` → no delete (only `strip_owner_refs` of this DR's ref); `Delete` → `get_pvc`, delete only if `owned_by(meta, dr_ns, dr_name)` else skip with a warn.

- [ ] **Step 1 (RED):**

```rust
#[test] fn filesystem_pvc_shape_is_rwx_nest_fs() {
    let dr = fixtures::dr("filesystem","t1");
    let pvc = build_pvc(&dr, &FILESYSTEM, &storage_size(&dr.spec).unwrap(), &storage_class(&dr,&FILESYSTEM), None);
    let spec = pvc.spec.unwrap();
    assert_eq!(pvc.metadata.name.as_deref(), Some("t1-d1-cephfs"));
    assert_eq!(spec.access_modes.unwrap(), vec!["ReadWriteMany"]);
    assert_eq!(spec.storage_class_name.as_deref(), Some("nest-fs"));
    assert_eq!(spec.resources.unwrap().requests.unwrap()["storage"], Quantity("10Gi".into()));
}
#[test] fn bad_sizes_are_invalid_size_not_default() {
    for bad in ["10GB","0","-5Gi","1e99","abc"] { assert!(matches!(storage_size(&with_size("filesystem", bad).spec), Err(Error::InvalidSize(_))), "{bad}"); }
    assert_eq!(storage_size(&with_size("filesystem","").spec).unwrap(), Quantity("10Gi".into()));
}
#[test] fn storage_class_annotation_overrides_default() { /* annotation nest.penguintech.io/storage-class=fast */ }
#[test] fn owner_ref_only_same_namespace_and_delete_policy() {   // F3 matrix
    // dr ns "t1", tenant "t1", policy Delete -> Some;  policy Retain -> None;  tenant "t2" (cross-ns) -> None
}
#[tokio::test] async fn creates_pvc_in_tenant_ns_with_normal_mode_and_provisioning_status() { /* FakeStore: write{Pvc,"t1","t1-d1-cephfs",Normal}; status.phase Provisioning */ }
#[tokio::test] async fn bound_pvc_is_ready_with_cephfs_endpoint() { /* endpoints.native == "cephfs://t1-d1-cephfs.t1.svc.cluster.local"; observedGeneration == 1 */ }
#[tokio::test] async fn go_created_pvc_is_adopted_with_force_and_without_immutable_fields() {
    // existing PVC: managedFields manager "manager", Bound, class nest-fs, RWX
    let w = s.pvc_writes()[0]; assert!(matches!(w.mode, ApplyMode::Adopt));
    let spec = w.pvc.spec.as_ref(); assert!(spec.map_or(true, |sp| sp.access_modes.is_none() && sp.storage_class_name.is_none() && sp.volume_name.is_none()));
}
#[tokio::test] async fn second_pass_after_adoption_is_normal_mode() { /* managedFields now has nest-svc-storage -> Normal */ }
#[tokio::test] async fn class_or_access_mode_change_on_bound_pvc_is_immutable_failed_no_write() { /* annotation changes class -> Err(ImmutableField), pvc_writes().is_empty() */ }
#[tokio::test] async fn expansion_only_when_storage_class_allows() { /* 10Gi->20Gi: allowVolumeExpansion=true => write with only requests.storage; false => ImmutableField; shrink => ImmutableField */ }
#[tokio::test] async fn legacy_owner_ref_is_stripped_on_cross_namespace_dataresource() { /* strip_owner_refs(Pvc,..,uid) recorded */ }
#[tokio::test] async fn cleanup_retain_keeps_pvc_delete_removes_it() { /* policy matrix; Retain also strips legacy ownerRef */ }
#[tokio::test] async fn cleanup_skips_child_labelled_for_other_dataresource() { /* Review Focus #2: PVC labelled dataresource-namespace=other => no delete_pvc */ }
```

- [ ] **Step 2:** FAIL. **Step 3:** Implement the engine; wire only `FILESYSTEM` consumption in this task (`pub async fn reconcile_filesystem`/`cleanup_filesystem` thin wrappers), `FILE`/`BLOCK` consts exist but are exercised in T14/T15. **Step 4:** PASS; clippy clean; `cargo llvm-cov -p svc-storage` on `volume.rs` ≥90%. **Step 5:** Commit `feat(svc-storage): shared PVC engine + filesystem (RWX/nest-fs/cephfs://) slice`.

---

## Task 14: `pvc/file` slice

**Files:** Modify `services/svc-storage/src/volume.rs` (tests + thin wrappers only; engine unchanged).

**Interfaces:** Consumes T13. Produces `pub async fn reconcile_pvc_file<S: Store>(dr:&DataResource, store:&S)->Result<Outcome>` and `cleanup_pvc_file`.

Ratified: **RWO** (Go parity), class default `nest-fs-rwo`, name `<tenant>-<name>-cephfs-rwo`, endpoint scheme `cephfs-rwo://` (all preserved from `pvcfile_reconciler.go`).

- [ ] **Step 1 (RED):**

```rust
#[tokio::test] async fn pvc_file_is_rwo_with_nest_fs_rwo_and_cephfs_rwo_endpoint() {
    let s = FakeStore::with_bound_pvc("t1", "t1-d1-cephfs-rwo");           // simulate Bound
    let o = reconcile_pvc_file(&fixtures::dr("pvc/file","t1"), &s).await.unwrap();
    let w = &s.pvc_writes()[0]; let sp = w.pvc.spec.as_ref().unwrap();
    assert_eq!(sp.access_modes.as_ref().unwrap(), &vec!["ReadWriteOnce".to_string()]);
    assert_eq!(sp.storage_class_name.as_deref(), Some("nest-fs-rwo"));
    assert_eq!(o.status.endpoints.unwrap().native.as_deref(), Some("cephfs-rwo://t1-d1-cephfs-rwo.t1.svc.cluster.local"));
}
#[tokio::test] async fn pvc_file_does_not_verify_kms_even_if_requested() { /* spec.tls.atRestKmsId set -> no get_storage_class call */ }
```

- [ ] **Step 2–4:** FAIL → add wrappers → PASS. **Step 5:** Commit `feat(svc-storage): pvc/file (RWO) slice`.

---

## Task 15: `pvc/block` slice — KMS StorageClass verification

**Files:** Modify `services/svc-storage/src/volume.rs`.

**Interfaces:** Produces `reconcile_pvc_block`, `cleanup_pvc_block`, `pub async fn verify_kms<S: Store>(store:&S, class:&str, kms_id:&str) -> Result<()>`. Semantics (port of `verifyStorageClassEncryption`): only when `spec.tls.atRestKmsId` is non-empty; StorageClass missing → `Error::StorageClassNotFound`; `parameters["csi.storage.k8s.io/kms-config-name"]` missing/empty → `Error::EncryptionNotConfigured` — both **before any PVC write** (permanent → `Failed`, `Validated=False`, no requeue storm). Block defaults: class `nest-block`, name `<tenant>-<name>-rbd`, RWO, endpoint `rbd://<pvc>.<ns>.svc.cluster.local`.

- [ ] **Step 1 (RED):**

```rust
#[tokio::test] async fn kms_requested_class_with_kms_param_passes_and_creates_pvc() { /* class params {"csi.storage.k8s.io/kms-config-name":"cfg"} -> pvc write recorded */ }
#[tokio::test] async fn kms_requested_class_without_param_fails_no_pvc() {
    let r = reconcile_pvc_block(&dr_with_kms("t1","kms-1"), &s_with_class("nest-block", &[])).await;
    assert!(matches!(r, Err(Error::EncryptionNotConfigured{..}))); assert!(s.pvc_writes().is_empty());
}
#[tokio::test] async fn kms_requested_missing_class_fails() { /* StorageClassNotFound */ }
#[tokio::test] async fn no_kms_requested_never_reads_storage_class() { /* get_storage_class call count == 0 */ }
#[tokio::test] async fn block_defaults_rbd_nest_block_endpoint() { /* name t1-d1-rbd, class nest-block, rbd:// endpoint when Bound */ }
```

- [ ] **Step 2–4:** FAIL → implement → PASS; **Step 5:** Commit `feat(svc-storage): pvc/block slice with at-rest KMS StorageClass verification`.

---

## Task 16: `object.rs` — Rook CephObjectStoreUser slice

**Files:** Create `services/svc-storage/src/object.rs`.

**Interfaces — Produces:**

```rust
pub fn user_name(tenant: &str, dr_name: &str) -> String;                 // "nest-{tenant}-{dr_name}"
pub fn creds_secret_name(dr_name: &str) -> String;                       // "{dr_name}-s3-credentials"
pub fn rook_source_secret(rgw: &RgwConfig, user: &str) -> String;        // "rook-ceph-object-user-{store}-{user}"
pub fn build_user(dr: &DataResource, rgw: &RgwConfig) -> DynamicObject;  // ns=rgw.namespace; labels tenant/dataresource/dataresource-namespace; spec.store=rgw.store; spec.displayName="Nest tenant {tenant} bucket {name}"; NO ownerRef (cross-ns/rook-ceph => finalizer-cleaned always)
pub fn build_creds_secret(dr: &DataResource, src: &Secret) -> Secret;    // ns=spec.tenant, type Opaque, data copied, labels as above, ownerRef only same-ns && Delete (volume::owner_refs)
pub async fn reconcile_object<S: Store>(dr: &DataResource, rgw: &RgwConfig, store: &S) -> Result<Outcome>;
pub async fn cleanup_object<S: Store>(dr: &DataResource, rgw: &RgwConfig, store: &S) -> Result<()>;
```

**Flow:** apply user (Normal/Adopt via `mode_for`) → `get_object_store_user`; `status.phase != "Ready"` → `provisioning("Waiting for CephObjectStoreUser to be ready")` (requeue 15s; absent/unready is **transient, not an error**) → `get_secret(rgw.namespace, rook_source_secret)`; absent → `provisioning("Waiting for credentials secret from Rook")` → apply creds Secret in `spec.tenant` → `apply_dr_annotation(dr_ns, name, "nest.penguintech.io/bucket-name", dr_name)` (SSA metadata apply; no full-object update) → `ready(endpoint = rgw.endpoint, ..)`. **Cleanup:** policy `Delete` → delete user CR (label-checked via `owned_by`) + creds Secret (label-checked); policy `Retain` → keep both (RGW user owns the bucket data; interpretation of spec §6 "buckets holding data") and `strip_owner_refs(Secret, …)` for a legacy ref.

- [ ] **Step 1 (RED):**

```rust
#[test] fn user_cr_shape() {
    let u = build_user(&fixtures::dr("object","t1"), &RgwConfig::default_for_tests());
    assert_eq!(u.metadata.name.as_deref(), Some("nest-t1-d1")); assert_eq!(u.metadata.namespace.as_deref(), Some("rook-ceph"));
    assert_eq!(u.data["spec"]["store"], "nest-rgw"); assert_eq!(u.data["spec"]["displayName"], "Nest tenant t1 bucket d1");
    assert!(u.metadata.owner_references.is_none());
}
#[test] fn custom_rgw_config_flows_into_cr_secret_name_and_endpoint() { /* store "my-store", ns "ceph" => spec.store, ns, rook_source_secret "rook-ceph-object-user-my-store-nest-t1-d1" */ }
#[tokio::test] async fn waits_when_user_not_ready_then_when_secret_missing_then_ready() { /* 3 stages, each requeue 15s, creds secret written only at stage 3 */ }
#[tokio::test] async fn ready_sets_configured_endpoint_creds_secret_and_annotation_via_ssa() {
    /* status.endpoints.native == rgw.endpoint; apply_dr_annotation == ("nest.penguintech.io/bucket-name","d1");
       creds Secret in "t1" with data copied; every write recorded with fieldManager path */ }
#[tokio::test] async fn creds_secret_ownerref_follows_f3_matrix() { /* same-ns+Delete => Some, else None */ }
#[tokio::test] async fn cleanup_matrix_retain_vs_delete() { /* Delete: user+secret deleted; Retain: neither; label mismatch => skip */ }
#[tokio::test] async fn go_created_secret_adopted_with_force() { /* existing creds Secret managed by "manager" => ApplyMode::Adopt */ }
```

- [ ] **Step 2–4:** FAIL → implement → PASS (also assert the secret value bytes never appear in `Outcome` condition messages). **Step 5:** Commit `feat(svc-storage): object slice (Rook CephObjectStoreUser, creds copy, configurable RGW)`.

---

## Task 17: `reconcile.rs` dispatcher + `main.rs` wiring

**Files:** Create `services/svc-storage/src/reconcile.rs`; Modify `services/svc-storage/src/main.rs`.

**Interfaces — Consumes:** T5–T16. **Produces:**

```rust
pub struct Context { pub client: Client, pub gate: Arc<nest_gating::Gate>, pub config: Config, pub metrics: Arc<Metrics>, pub backoff: Backoff,
                     pub provisioners: Arc<dyn ProvisionerSource> }       // T30 injects providers; M1 uses NoProviders (external types => Failed "provider support not built")
pub async fn reconcile(dr: Arc<DataResource>, ctx: Arc<Context>) -> Result<Action>;
pub async fn reconcile_with<S: Store>(dr: &DataResource, store: &S, gate: &Arc<Gate>, cfg: &Config, prov: &dyn ProvisionerSource, metrics: &Metrics) -> Result<Action>;  // testable core
pub trait ProvisionerSource: Send + Sync { fn for_type(&self, provider: &str, ty: &str) -> Result<Box<dyn StorageProvisioner>>; }  // thin seam over nest_storage_provider::provisioner_for
```

**Order (binding):** (1) names/namespace present; (2) `finalizer::ensure` → `AddedRust|RemovedGo` return `Action::requeue(0s)`-equivalent (`requeue(Duration::from_secs(1))`); `Cleanup` → cleanup path (no gate, no quota, no namespace creation): set `phase=Deleting` best-effort, run the type's cleanup, `finalizer::release`, `Action::await_change()`; (3) **validate**: `category_for_type(type)` must be `Some` and equal `spec.category` when set, `kind_of(type)` must be `Some`, `origination==external` ⇔ external types and `spec.external` present → else `failed(.. "Validated" False ..)` + `await_change` (permanent); (4) **gate** (T9); (5) **quota** (T12) → `Failed`; (6) `ensure_tenant` for in-cluster kinds only (external types create no tenant-namespace children); (7) dispatch by `Kind`; (8) `patch_status(outcome.status)`; (9) record metrics; (10) permanent `Error` → `failed` status + `await_change`; transient → `Err` (backoff).

- [ ] **Step 1 (RED):** dispatcher tests on `FakeStore`:

```rust
#[tokio::test] async fn gate_denied_writes_nothing_but_status() { /* gate off: store.writes() empty except one patch_status with Pending+Gated=False; requeue 60s */ }
#[tokio::test] async fn delete_with_gate_off_still_cleans_up_and_releases() { /* Review: deletionTimestamp + gate OFF + Delete policy => PVC deleted, finalizers empty */ }
#[tokio::test] async fn type_category_mismatch_fails_permanently_without_writes() { /* spec.category="object", type="filesystem" */ }
#[tokio::test] async fn dispatches_each_in_cluster_kind() { /* table over the 4 types asserting which child object kind appears */ }
#[tokio::test] async fn nfs_and_iscsi_are_rejected_as_not_p2a() { /* kind_of(nfs)=None => Err(InvalidSpec) (predicate prevents this in prod; defense in depth) */ }
#[tokio::test] async fn first_pass_only_adds_finalizer_and_requeues() { /* no gate evaluation before the finalizer is durable */ }
#[tokio::test] async fn quota_exceeded_is_failed_no_pvc() {}
#[tokio::test] async fn writes_only_to_allowed_namespaces() { /* follow-up #39: every FakeStore write ns ∈ allowed_write_namespaces(dr, rgw) */ }
```

`main.rs` (coverage-ignored I/O): init telemetry; `Config::from_lookup(env)`; `categories::init()?`; Lease election (`svc-storage-leader`, ns from config); `Controller::new(Api::<DataResource>::all)` filtered by `controller::owns`; `.owns(Api::<PersistentVolumeClaim>::all, watcher::Config::default().labels("nest.penguintech.io/dataresource"))` and the same label-scoped `Secret` watch (follow-up #40: label-scoped, never an unscoped cluster-wide Secret watch); Axum :9090; SIGTERM → stop controller + release lease. `reconcile_guarded` skips (no finalizer) anything `!owns`.

- [ ] **Step 2–4:** FAIL → implement → `cargo test -p svc-storage` PASS, clippy, `cargo build -p svc-storage`; run the binary against no cluster → clear `Error`, exit non-zero, **no panic**. **Step 5:** Commit `feat(svc-storage): reconcile dispatcher and controller runtime wiring`.

---

## Task 18: Dockerfile (rootless multi-stage)

**Files:** Create `services/svc-storage/Dockerfile`; Modify root `.dockerignore` only if needed (`apis/v1/categories.yaml` must be in the build context — `!apis/v1/categories.yaml` exception if `apis` is excluded).

**Interfaces:** Build context = repo root (path deps + SSOT embed). Mirror `services/svc-streaming/Dockerfile` exactly (same pinned `rust:1.98-slim-bookworm@sha256:…` builder and `debian:bookworm-slim@sha256:…` runtime digests — re-verify digests are current via the `pinning-dependency-digests` skill), with: dependency-layer manifests for **both** new crates + `nest-gating`; `COPY apis/v1/categories.yaml apis/v1/categories.yaml` before the source build (embedded by `include_str!`); binary `/svc-storage`; `USER 1000:1000`; `EXPOSE 9090`; **no** `curl` HEALTHCHECK.

- [ ] **Step 1:** Author. **Step 2:** `docker build -f services/svc-storage/Dockerfile -t svc-storage:dev .` succeeds; `docker run --rm --entrypoint id svc-storage:dev` → uid 1000; `hadolint services/svc-storage/Dockerfile` clean; `docker run --rm svc-storage:dev` fails fast (no kubeconfig) with a clear error, exit ≠ 0, no panic backtrace. Also `docker buildx build --platform linux/arm64` builds (cross-arch rule).
- [ ] **Step 3:** Commit `build(svc-storage): rootless multi-stage Dockerfile`.

---

## Task 19: Helm chart `nest-svc-storage` (k8s-manifest-builder)

**Files:** Create `k8s/helm/nest-svc-storage/{Chart.yaml,values.yaml,values-alpha.yaml,values-beta.yaml,values-gamma.yaml,values-prod.yaml,templates/{_helpers.tpl,deployment.yaml,serviceaccount.yaml,clusterrole.yaml,clusterrolebinding.yaml,configmap.yaml,service.yaml,servicemonitor.yaml,networkpolicy.yaml,namespace.yaml}}` — copy the structure of `k8s/helm/nest-svc-streaming/` and adapt.

**Interfaces / content (binding):**

- `values.yaml`: `env.NEST_RUST_OWNED_TYPES: ""` (**starts empty — nothing flips until ops adds a type**, ordering in T22), `env.NEST_RGW_STORE/NAMESPACE/ENDPOINT` (defaults as T5), `env.NEST_PROVIDER_TIMEOUT_SECS: "5"`, `env.NEST_PROVIDER_PROVISION_TIMEOUT_SECS: "60"`, OTEL*\* + POSTHOG*\* placeholders (secrets via existing Secret refs, never inline), `replicaCount: 1` (max 2, leader-elected), `resources: {requests: {cpu: 50m, memory: 64Mi}, limits: {cpu: 250m, memory: 256Mi}}`, `providerHosts:` list (cloud API hostnames for egress, grouped per provider with an `enabled` flag each).
- Deployment `securityContext`: runAsNonRoot, runAsUser 1000, readOnlyRootFilesystem, drop ALL caps (use the canonical `k8s-manifest-builder` block); probes `:9090/healthz` `/readyz`; SPIFFE annotation `spiffe://penguintech.io/<env>/svc-storage`.
- ClusterRole (least-privilege, follow-up #40): `dataresources` get/list/watch; `dataresources/status` get/patch; `dataresources/finalizers` update; `dataresources` patch (finalizers + annotation apply); `tenants` get; `namespaces` get/create/patch; `networkpolicies` get/create; `persistentvolumeclaims` get/list/watch/create/patch/delete; `secrets` get/list/watch/create/patch/delete; `storageclasses` get; `cephobjectstoreusers.ceph.rook.io` get/create/patch/delete; `leases` get/create/update (lease namespace only, a Role); `events` create. **No wildcards.** `values.yaml` documents that secret **reads** of external credentials are `get` on named Secrets in DataResource namespaces.
- CiliumNetworkPolicy: default-deny + egress allowlist: kube-apiserver, kube-dns, OTLP collector, PostHog/license hosts, and `toFQDNs` for each enabled `providerHosts` entry (deliberately wider than svc-streaming, scoped to configured provider hostnames).
- PSA `restricted` labels documented exactly as `nest-svc-streaming` (`namespace.manage=false` default; follow-up #44 unchanged). ServiceMonitor `:9090/metrics`.
- Per-env values: alpha/beta/gamma/prod set only image tag/registry and OTLP endpoints (five-tier convention).

- [ ] **Step 1 (RED):** extend `tests/contract/test_rust_owned_sets.py` — it already loads `k8s/helm/nest-svc-storage/values.yaml` once the file exists; add `test_storage_chart_starts_empty_and_resources_set` asserting `NEST_RUST_OWNED_TYPES == ""`, limits/requests as above, and no ClusterRole rule with `"*"` in `resources`/`verbs` (render via `helm template` + yaml). Run → FAIL (chart absent).
- [ ] **Step 2:** Author the chart. **Step 3:** `helm lint k8s/helm/nest-svc-storage` clean; `helm template` renders for all five values files; `kubeconform`/`checkov` no HIGH/CRITICAL; the contract tests PASS (denominator printed).
- [ ] **Step 4:** Commit `feat(helm): nest-svc-storage chart (least-privilege RBAC, provider egress allowlist, PSA, SPIFFE-ready)`.

---

## Task 20: CI + Make coverage wiring

**Files:** Modify `Makefile` (`RUST_COV_IGNORE`, new `check-provider-parity`, `test-integration-svc-storage` targets), `.github/workflows/ci.yml` (`changes.rust` filter, `rust-test`), `deny.toml` if T23+ added licenses.

- [ ] **Step 1:** Extend the paths-filter `rust:` list with `crates/nest-storage-provider/**`, `services/svc-storage/**`, `apis/v1/categories.yaml` (the embed). Confirm `RUST_COV_IGNORE := src/(main|lease_io|otlp)\.rs` still excludes only the I/O files (it matches `svc-storage/src/{main,lease_io,otlp}.rs`); **do not add `store.rs`/`reconcile.rs` to the ignore list** — they are covered by `MockApi`/`FakeStore`. Add Make targets: `check-provider-parity: ; @scripts/check-provider-parity.sh` and `test-integration-svc-storage: ; @scripts/it-svc-storage.sh` (both `set -euo pipefail` scripts; created in T21/T23).
- [ ] **Step 2:** Verify the gate can fail: temporarily lower a test (or run `cargo llvm-cov --fail-under-lines 99`) and confirm `make test-coverage-rust` exits non-zero, then revert; `make test-coverage-rust` reports ≥90% across the workspace with the printed per-crate denominators; `actionlint`/`zizmor .github/workflows/ci.yml` clean; `python3 -c "import yaml;yaml.safe_load(open('.github/workflows/ci.yml'))"`.
- [ ] **Step 3:** Commit `ci: cover svc-storage and nest-storage-provider in rust-test; add parity/integration make targets`.

---

## Task 21: Real-path integration harness (kind) + telemetry smoke

**Files:** Create `scripts/it-svc-storage.sh`, `services/svc-storage/tests/kind_it.rs` (`#[ignore]`, run only by the script), `services/svc-storage/tests/fixtures/{rook-cephobjectstoreuser-crd.yaml,storageclasses.yaml}`, `scripts/smoke-svc-storage-telemetry.sh`.

**Interfaces:** `scripts/it-svc-storage.sh` (`set -euo pipefail`): **deletes any existing `nest-it-storage` kind cluster first** (testing.md), creates it, applies the real `dataresource` CRD (`k8s/kustomize/base/crds/dataresource.yaml`), fixture CRD for `CephObjectStoreUser` (status subresource), fixture StorageClasses (`nest-block`, `nest-fs-rwo` on rancher local-path; `nest-fs` as `kubernetes.io/no-provisioner` with the harness pre-creating a matching RWX `PersistentVolume` so the RWX claim can bind), runs `cargo test -p svc-storage --test kind_it -- --ignored --test-threads=1`, runs Go and Rust controllers as **host processes** against the kind kubeconfig (Go via `go run ./services/k8s-controller` with `NEST_RUST_OWNED_TYPES` set per phase; Rust via `cargo run -p svc-storage`), always tears the cluster down (`trap`), and prints the counts of scenarios run/passed (0 run = exit 1).

Scenarios (each a `#[tokio::test]` in `kind_it.rs`, helper `harness::{apply_yaml, wait_phase, kubectl_ssa}`):

1. `filesystem_bind_and_cross_namespace_cleanup`: DR in ns `default`, `spec.tenant=tenant-a`, `deletionPolicy: Delete`; PVC appears in `tenant-a` **without** ownerRef; DR deleted → PVC removed by finalizer path; Rust finalizer gone.
2. `retain_default_keeps_pvc`: default policy; DR deleted → PVC still exists and carries no ownerRef to the DR.
3. `object_flow`: harness patches the fake `CephObjectStoreUser` `status.phase=Ready` and creates `rook-ceph-object-user-nest-rgw-nest-tenant-a-d1`; DR reaches `Ready` with `endpoints.native` == configured endpoint; creds Secret copied to `tenant-a`.
4. `strangler_flip_and_rollback`: (a) `NEST_RUST_OWNED_TYPES=""`: Go creates the `pvc/file` PVC + Go finalizer; (b) restart with `pvc/file` owned: Rust adopts (`ApplyMode::Adopt` logged), adds Rust finalizer then removes Go's, **PVC UID unchanged and spec untouched**; (c) **SSA conflict asserted**: `kubectl apply --server-side --field-manager=nest-k8s-controller` of a Rust-owned PVC label returns a Conflict (exit ≠ 0, "conflict" in stderr); (d) rollback — remove from the set, restart: Go resumes, Rust releases its fields via apply-empty-for-manager, **PVC UID unchanged**.
5. `gate_off_blocks_and_delete_not_gated`: flag provider forced OFF → DR `Pending` + `Gated=False`, no PVC; delete → finalizers cleared.

`scripts/smoke-svc-storage-telemetry.sh` (`set -euo pipefail`): runs a local OTLP collector (`otel/opentelemetry-collector` image pinned by digest, file exporter — reuse the upstream collector, do not hand-roll a sink), runs svc-storage briefly against the kind cluster with `OTEL_EXPORTER_OTLP_ENDPOINT` set, then asserts and **prints counts**: log records ≥1, metric data points ≥1, histogram series ≥1 (`nest_storage_reconcile_duration_seconds`), spans ≥1; sink failing to start = FAIL; asserts the logging-conformance scan (≥1 service source file scanned, `tracing` used, 0 `println!`/`eprintln!` outside `main.rs`/CLI paths).

- [ ] **Step 1:** Write the harness + scenarios (they FAIL until run against a built svc-storage). **Step 2:** `make test-integration-svc-storage` → all 5 pass with printed denominator "5/5"; flip scenario output includes the conflict text. **Step 3:** `scripts/smoke-svc-storage-telemetry.sh` prints non-zero counts. **Step 4:** Commit `test(svc-storage): kind integration harness (bind/cleanup/object/strangler flip) and telemetry smoke`.

---

## Task 22: Volume contract doc + rollout runbook (M1 close-out)

**Files:** Create `docs/storage-volume-contract.md`; Create `docs/runbooks/svc-storage-cutover.md`.

**Content (binding):**

- **P6 contract (spec §9 risk 3)** — frozen table: type → StorageClass default → access mode → PVC name pattern → endpoint scheme (`filesystem`: `nest-fs`/RWX/`<tenant>-<name>-cephfs`/`cephfs://`; `pvc/file`: `nest-fs-rwo`/RWO/`…-cephfs-rwo`/`cephfs-rwo://`; `pvc/block`: `nest-block`/RWO/`…-rbd`/`rbd://`), KMS parameter `csi.storage.k8s.io/kms-config-name`, annotation `nest.penguintech.io/storage-class`, labels, `deletionPolicy` semantics (Retain default), PVC immutability rules. States P2a touches no CSI code.
- **Runbook:** flip order and per-step commands — `filesystem` → `pvc/file` → `object` → `pvc/block` → external object → external block; per step: edit **both** `nest-svc-storage` and `nest-controller` `NEST_RUST_OWNED_TYPES` (the contract test enforces union/disjoint), enable `nest.object`/`nest.volume` flag per env, soak criteria (reconcile error rate 0, no SSA conflicts in logs, active-resources gauge stable), rollback (remove type from both lists → Go resumes; no data movement; Rust releases SSA fields). **Preconditions before flipping any type in beta/gamma/prod:** follow-up #39 VAP present in the target cluster; beta unavailable while dal2 is offline (per `testing.md`) → alpha-only until restored. Records the per-type split ownership of `volume` (nfs/iscsi remain Go through P2b) and that P2b must preserve and port the Go gateway protocol-conformance tests.
- **Follow-up disposition (none dropped):**

| #   | Issue                                 | P2a disposition                                                                                                                           |
| --- | ------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------- |
| 39  | tenant-isolation VAP                  | **Consumed** — T12/T17 pin writes to `spec.tenant` + RGW namespace; flip precondition (runbook)                                           |
| 40  | scope watches + least-privilege RBAC  | **Applied** to svc-storage — label-scoped PVC/Secret watches (T17), no-wildcard RBAC (T19); svc-streaming's own fix stays on #40          |
| 41  | kind integration tests for I/O        | **Applied** to svc-storage (T21); harness reusable for svc-streaming; #41 stays open for svc-streaming                                    |
| 42  | `live.rs` PostHog provider untested   | **Not consumed** — no new `nest-gating` code; stays open                                                                                  |
| 43  | `KubeTierProvider`                    | **Not consumed** — object/volume are Free, T9 proves the TierProvider is never called; stays open (blocker before first paid-tier module) |
| 44  | PSA labels on shared `nest` namespace | **Not consumed** — chart mirrors P1's `namespace.manage=false` doc; tenant namespaces keep Go parity (no PSA labels); stays open          |

- [ ] **Step 1:** Write both docs. **Step 2:** Verify every constant in the contract table against code with a test: `services/svc-storage/src/volume.rs` `#[test] fn contract_doc_matches_profiles()` reads `docs/storage-volume-contract.md` via `include_str!` and asserts each profile's `default_class`/`scheme`/`suffix` strings appear (denominator 3). **Step 3:** `cargo test -p svc-storage contract_doc` PASS. **Step 4:** Commit `docs(storage): frozen volume contract for P6 + svc-storage cutover runbook`.

---

## Task 23: `nest-storage-provider` core — trait, types, errors, validation, retry, fake, conformance, parity script

**Files:** Create `crates/nest-storage-provider/src/{lib.rs,types.rs,error.rs,validate.rs,retry.rs,fake.rs,conformance.rs}`, `crates/nest-storage-provider/PARITY.tsv` (header + rows added per provider task), `scripts/check-provider-parity.sh`.

**Interfaces — Produces (ported 1:1 from `pkg/provider/storage.go`):**

```rust
pub struct BlockVolumeSpec { pub size_gb: i64, pub iops: i64, pub throughput: i64, pub volume_type: String, pub availability_zone: String, pub encryption_key_id: String, pub multi_attach: bool }
pub struct BlockVolumeInfo { pub volume_id: String, pub state: String, pub size_gb: i64, pub availability_zone: String, pub endpoint: String }
pub struct ObjectBucketSpec { pub bucket_name: String, pub versioning: bool, pub encryption_type: String, pub lifecycle_days: i32, pub public_access_block: bool, pub cross_region_replication: bool, pub replication_target_region: String }
pub struct ObjectBucketInfo { pub bucket_name: String, pub endpoint: String, pub region: String, pub arn: String }
pub struct ExternalProviderConfig { pub provider: String, pub region: String, pub resource_id: String, pub credential_secret: String,
    pub credential_data: BTreeMap<String, Vec<u8>>, /* custom Debug => "<redacted N keys>" */ pub endpoint: String, pub extra: BTreeMap<String,String>, pub idempotency_token: String }
impl ExternalProviderConfig { pub fn credential(&self, key: &str) -> Option<String>; }   // credential_data wins over extra (Go parity)

#[async_trait::async_trait]
pub trait StorageProvisioner: Send + Sync {
    async fn provision_block_volume(&self, cfg: &ExternalProviderConfig, spec: &BlockVolumeSpec) -> Result<BlockVolumeInfo, ProviderError>;
    async fn deprovision_block_volume(&self, cfg: &ExternalProviderConfig, volume_id: &str) -> Result<(), ProviderError>;
    async fn get_block_volume_status(&self, cfg: &ExternalProviderConfig, volume_id: &str) -> Result<BlockVolumeInfo, ProviderError>;
    async fn provision_object_bucket(&self, cfg: &ExternalProviderConfig, spec: &ObjectBucketSpec) -> Result<ObjectBucketInfo, ProviderError>;
    async fn deprovision_object_bucket(&self, cfg: &ExternalProviderConfig, bucket_name: &str) -> Result<(), ProviderError>;
}
pub enum ProviderError { Unsupported{provider:String, op:&'static str}, ProviderDisabled(&'static str), InvalidConfig(String), MissingCredential(String),
    InvalidResourceId(String), InvalidEndpoint(String), Throttled{retry_after: Option<Duration>}, NotFound(String), BucketNotEmpty(String),
    Timeout, Transport(String), Api{provider:String, op:&'static str, message:String} }
impl ProviderError { pub fn is_transient(&self) -> bool; }     // Throttled | Timeout | Transport
pub fn sanitize(msg: &str, cfg: &ExternalProviderConfig) -> String;   // replaces every credential value (len>=4) and any "Authorization"/"X-Amz-Signature=…" with "<redacted>"
pub fn validate_resource_id(id: &str) -> Result<(), ProviderError>;   // ^[a-zA-Z0-9_-]+$ (non-empty, ≤128); NEW hardening — plan-time finding: Go pkg/provider has NO such guard (spec §3.2 says "preserved"; it is net-new here)
pub fn validate_endpoint(url: &str, allow_private: bool) -> Result<(), ProviderError>;   // https only (http only when cfg extra "allowInsecureEndpoint"=="true"); rejects loopback/link-local/RFC1918/metadata (169.254.169.254) literal IPs and "localhost" unless allow_private (tests only)
pub async fn with_retry<T, F, Fut>(token: &str, max_attempts: u32, op: F) -> Result<T, ProviderError> where F: FnMut() -> Fut, Fut: Future<Output = Result<T, ProviderError>>;  // retries ONLY Throttled (honors retry_after, jittered exp backoff base 200ms, ≤3 attempts); empty token + non-idempotent op => 1 attempt
pub fn provisioner_for(provider: &str, resource_type: &str) -> Result<Box<dyn StorageProvisioner>, ProviderError>;   // port of providerForType: by provider name (aws|azure|gcp|digitalocean|vultr|linode|s3-compat) else infer from type; provider whose feature is off => ProviderDisabled(feature)
pub const BLOCK_TYPES: [&str; 6]; pub const OBJECT_TYPES: [&str; 7];
pub mod fake { pub struct FakeProvisioner { .. } impl FakeProvisioner { pub fn new() -> Self; pub fn calls(&self) -> Vec<String>; pub fn provision_count(&self) -> usize; pub fn fail_next(&self, e: ProviderError); } impl StorageProvisioner for FakeProvisioner {..} }   // token-idempotent: same idempotency_token => same volume_id, count unchanged
pub mod conformance { pub async fn run_block(p: &dyn StorageProvisioner, cfg: &ExternalProviderConfig); pub async fn run_object(p: &dyn StorageProvisioner, cfg: &ExternalProviderConfig); }   // asserts: provision→status→deprovision, idempotent re-provision, deprovision-missing => Ok, credential-missing => MissingCredential, invalid id => InvalidResourceId
```

- [ ] **Step 1 (RED):**

```rust
#[tokio::test] async fn fake_passes_conformance() { let p = FakeProvisioner::new(); conformance::run_block(&p, &cfg("t-1")).await; conformance::run_object(&p, &cfg("t-1")).await; }
#[tokio::test] async fn reprovision_with_same_token_returns_same_resource() {
    let p = FakeProvisioner::new(); let c = cfg("tok-1");
    let a = p.provision_block_volume(&c, &spec()).await.unwrap(); let b = p.provision_block_volume(&c, &spec()).await.unwrap();
    assert_eq!(a.volume_id, b.volume_id); assert_eq!(p.provision_count(), 1);
}
#[test] fn credential_prefers_secret_data_over_extra() { /* both carry "k" -> data wins; only extra -> extra */ }
#[test] fn debug_never_prints_credential_values() { assert!(!format!("{:?}", cfg_with_cred("hunter2secret")).contains("hunter2secret")); }
#[test] fn sanitize_redacts_credentials_and_signatures() { /* message containing the secret + "X-Amz-Signature=abc" => no occurrence */ }
#[test] fn resource_id_guard() { for bad in ["", "../x", "a b", "a/b", "vol;rm", "http://169.254.169.254"] { assert!(validate_resource_id(bad).is_err(), "{bad}"); } for ok in ["vol-0abc","my_bucket-1"] { assert!(validate_resource_id(ok).is_ok()); } }
#[test] fn endpoint_ssrf_guard() { for bad in ["http://169.254.169.254/","https://127.0.0.1","https://localhost","https://10.0.0.5","https://[::1]","ftp://x"] { assert!(validate_endpoint(bad,false).is_err(), "{bad}"); } assert!(validate_endpoint("https://s3.example.com", false).is_ok()); }
#[tokio::test] async fn retry_only_throttled_bounded_and_token_gated() {
    // Throttled x2 then Ok => 3 calls; Api error => 1 call; Throttled forever => exactly max_attempts; empty token => 1 call
}
#[test] fn provisioner_for_maps_provider_then_type_and_reports_disabled() { /* "aws" ok; unknown provider + type "ebs" => aws; unknown+unknown => InvalidConfig; feature-off => ProviderDisabled */ }
```

- [ ] **Step 2:** `cargo test -p nest-storage-provider` FAIL.
- [ ] **Step 3:** Implement. **Parity script** `scripts/check-provider-parity.sh` (`set -euo pipefail`): (a) `go_tests = grep -h '^func Test' pkg/provider/*_test.go | awk '{print $2}' | cut -d'(' -f1` — **fails if 0**; (b) `PARITY.tsv` columns `go_test<TAB>rust_test<TAB>status` with `status ∈ {mapped, na:<reason>}`; (c) every Go test name must appear in the TSV (missing ⇒ list + exit 1); (d) every `mapped` rust test must exist in `cargo test -p nest-storage-provider -- --list` output; `na` requires a non-empty reason; (e) accepts `--provider aws|gcp|azure|do|vultr|linode|s3compat|credentials` to scope to a Go file prefix (incremental); (f) prints `go=<N> mapped=<M> na=<K> missing=<J>`; `N=0` or `J>0` ⇒ exit 1. Plan-time baseline: **153 Go tests** (aws 40, azure 52, gcp 32, do 7, linode 7, vultr 7, s3compat 5, credentials 3). Seed the TSV with the 3 `credentials_test.go` rows mapped to the tests above.
- [ ] **Step 4:** `cargo test -p nest-storage-provider` PASS; clippy clean; `scripts/check-provider-parity.sh --provider credentials` prints `go=3 mapped=3 …` exit 0 and a deliberately-broken TSV (temporarily remove a row) exits 1 (verify the gate can fail, then restore).
- [ ] **Step 5:** Commit `feat(nest-storage-provider): trait, types, errors, SSRF/id validation, retry, fake, conformance, parity gate`.

---

## Task 24: Shared S3 client + object providers (s3-compat, do-spaces, vultr-object, linode-object)

**Files:** Create `crates/nest-storage-provider/src/s3.rs`, `src/vultr.rs` (object part), `src/linode.rs` (object part), `src/do_.rs` (object part), `src/s3compat.rs`; tests `crates/nest-storage-provider/tests/s3_wiremock.rs`; update `PARITY.tsv` for `s3compat_test.go` (5) and the object-path rows of `do/vultr/linode_test.go`.

**Interfaces — Produces:**

```rust
pub struct S3Client { /* endpoint override + region + static creds + path-style flag */ }
impl S3Client { pub fn new(cfg: &ExternalProviderConfig, default_endpoint: Option<&str>) -> Result<Self, ProviderError>;   // endpoint validated via validate_endpoint; creds from cfg.credential("accessKeyId"/"secretAccessKey")
                pub async fn create_bucket(&self, name: &str, spec: &ObjectBucketSpec) -> Result<ObjectBucketInfo, ProviderError>;   // idempotent: BucketAlreadyOwnedByYou => Ok existing
                pub async fn delete_bucket(&self, name: &str) -> Result<(), ProviderError>; }  // NoSuchBucket => Ok; BucketNotEmpty => Err(BucketNotEmpty) (NEVER force-empty)
pub struct S3CompatProvisioner; pub struct DoProvisioner; pub struct VultrProvisioner; pub struct LinodeProvisioner;  // object ops via S3Client with provider default endpoints (do: https://{region}.digitaloceanspaces.com; vultr: https://{region}.vultrobjects.com; linode: https://{region}.linodeobjects.com); block ops => Unsupported (S3Compat) or implemented in T28 (do/vultr/linode)
```

Implementation choice: prefer `aws-sdk-s3` with endpoint override + `rustls`; if `cargo deny` fails on its transitive licenses (e.g. `aws-lc-sys`'s OpenSSL license) record the failing license and either allow it in `deny.toml` with a justification comment **only if OSI-approved/permissive**, else fall back to `aws-sigv4` + `reqwest` hand-signed REST. TLS = `rustls` only.

- [ ] **Step 1 (RED):** wiremock tests (scenario catalog = Go `s3compat_test.go`, `do_test.go` object cases):

```rust
#[tokio::test] async fn create_bucket_puts_to_endpoint_and_returns_info() { /* MockServer expects PUT /bucket-1; info.endpoint == server uri-derived; cfg.endpoint = server.uri() with allow_private test hook */ }
#[tokio::test] async fn create_bucket_already_owned_is_idempotent() { /* 409 BucketAlreadyOwnedByYou => Ok */ }
#[tokio::test] async fn delete_bucket_missing_is_ok_and_not_empty_is_error() { /* 404 NoSuchBucket => Ok; 409 BucketNotEmpty => Err(BucketNotEmpty); no DeleteObjects call recorded */ }
#[tokio::test] async fn throttling_503_slowdown_retries_then_succeeds() {}
#[tokio::test] async fn missing_credentials_is_missing_credential() {}
#[tokio::test] async fn ssrf_endpoint_rejected_before_any_request() { /* MockServer.received_requests().len()==0 */ }
#[tokio::test] async fn s3_compat_requires_endpoint() {}
#[tokio::test] async fn provider_error_message_is_sanitized() { /* secret key never in Err(..).to_string() */ }
#[tokio::test] async fn s3_compat_conformance_suite() { conformance::run_object(&S3CompatProvisioner::new(), &cfg_for(&server)).await; }
```

- [ ] **Step 2–4:** FAIL → implement → PASS; fill `PARITY.tsv` rows for the Go tests covered here; `scripts/check-provider-parity.sh --provider s3compat` exit 0 (go=5); clippy; `cargo deny check` clean. **Step 5:** Commit `feat(nest-storage-provider): shared S3 client; s3-compat, do-spaces, vultr/linode object`.

---

## Task 25: AWS provider (EBS block + S3 bucket)

**Files:** Create `crates/nest-storage-provider/src/aws.rs` (feature `aws`), tests `tests/aws_wiremock.rs`; `PARITY.tsv` rows for `aws_test.go` (40).

**Interfaces:** `pub struct AwsProvisioner` implementing `StorageProvisioner`. Behavior ported from `pkg/provider/aws.go`: size bounds (`0 < size_gb ≤ i32::MAX` else `InvalidConfig`), IOPS/throughput int32-overflow guards, EBS `ClientToken = cfg.idempotency_token` (empty ⇒ generated UUIDv4 **and then the call is not retried**), `DescribeVolumes` status (`state` mapped), `DeleteVolume` `InvalidVolume.NotFound` ⇒ `Ok`, bucket path via the T24 `S3Client` + `PutBucketVersioning` / `PutBucketEncryption(aes256|kms)` / `PutPublicAccessBlock`, `DeprovisionObjectBucket` `NoSuchBucket` ⇒ Ok, `BucketNotEmpty` ⇒ error (no force-empty). Region from `cfg.region` (required). SDK: `aws-sdk-ec2` (+ `aws-config`) with endpoint override for wiremock; deny/supply-chain gate as T24.

- [ ] **Step 1 (RED):** port the Go `aws_test.go` scenarios as wiremock/`aws-smithy` test-connection cases (checklist = `PARITY.tsv`); anchor cases that **must** exist:

```rust
#[tokio::test] async fn provision_volume_sends_client_token_from_idempotency_token() {}
#[tokio::test] async fn reprovision_same_token_returns_same_volume_id() {}
#[tokio::test] async fn size_zero_negative_and_overflow_rejected_without_http_call() {}
#[tokio::test] async fn deprovision_not_found_is_ok() {}
#[tokio::test] async fn describe_maps_state_available_to_ready_states() {}
#[tokio::test] async fn bucket_flow_applies_versioning_encryption_public_access_block() {}
#[tokio::test] async fn kms_encryption_requires_key_id() {}
#[tokio::test] async fn throttling_retried_but_provision_without_token_is_not() {}
#[tokio::test] async fn aws_passes_conformance_suites() {}
```

- [ ] **Step 2–4:** FAIL → implement → PASS; `scripts/check-provider-parity.sh --provider aws` ⇒ `go=40 … missing=0`; clippy; deny. **Step 5:** Commit `feat(nest-storage-provider): AWS EBS + S3 provisioner`.

---

## Task 26: GCP provider (Persistent Disk + GCS)

**Files:** Create `src/gcp.rs` (feature `gcp`), `tests/gcp_wiremock.rs`; `PARITY.tsv` rows for `gcp_test.go` (32).

**Interfaces:** `pub struct GcpProvisioner`. Port `pkg/provider/gcp.go`: service-account JSON from `cfg.credential("serviceAccountJson")`, OAuth2 token via JWT-bearer (never logged), disk create with `requestId` = idempotency token (GCP's idempotency key), encryption-config validation **before** any API call (Go line ~237), GCS bucket create/delete (non-empty ⇒ `BucketNotEmpty`). Prefer `google-cloud-*` crates if they pass the supply-chain + `cargo deny` gate; else REST + `reqwest` + a maintained JWT-signing crate.

- [ ] **Step 1 (RED):** wiremock tests including the anchors: token endpoint exchange, `requestId` on `insert`, idempotent re-provision (409 `alreadyExists` ⇒ fetch existing), encryption config invalid ⇒ error with **zero** HTTP requests received, 404 on delete ⇒ Ok, 429/503 retried, malformed service-account JSON ⇒ `InvalidConfig` with no secret echo, conformance suites.
- [ ] **Step 2–4:** FAIL → implement → PASS; parity `--provider gcp` go=32 missing=0. **Step 5:** Commit `feat(nest-storage-provider): GCP disk + GCS provisioner`.

---

## Task 27: Azure provider (Managed Disk + Blob)

**Files:** Create `src/azure.rs` (feature `azure`), `tests/azure_wiremock.rs`; `PARITY.tsv` rows for `azure_test.go` (52).

**Interfaces:** `pub struct AzureProvisioner`. Port `pkg/provider/azure.go`: disk name = idempotency token (Go line ~122; empty ⇒ generated + not retried), `EncryptionType` validated before any call (line ~262), **`PublicAccessBlock` must be true** for containers (line ~275 — security invariant, ported with its test), AAD client-credentials token, async operation polling bounded by `provision_timeout`. Prefer `azure_*` SDK crates if they pass the supply-chain/deny gate, else REST.

- [ ] **Step 1 (RED):** wiremock anchors: client-credentials token flow, disk `PUT` idempotent re-provision, polling until `Succeeded` / bounded timeout ⇒ `Timeout`, invalid encryption ⇒ zero requests, `PublicAccessBlock=false` ⇒ error, 404 delete ⇒ Ok, throttled `429 Retry-After` honored, conformance suites.
- [ ] **Step 2–4:** FAIL → implement → PASS; parity `--provider azure` go=52 missing=0. **Step 5:** Commit `feat(nest-storage-provider): Azure managed disk + blob provisioner`.

---

## Task 28: DigitalOcean / Vultr / Linode block (REST) + object wiring

**Files:** Create `src/rest.rs` (shared thin `reqwest` JSON helper with bearer auth, timeout, sanitized errors), complete `src/{do_,vultr,linode}.rs` block halves, `tests/{do,vultr,linode}_wiremock.rs`; `PARITY.tsv` rows for the three Go test files (7 each).

**Interfaces:** `DoProvisioner` (`/v2/volumes`), `VultrProvisioner` (`/v2/blocks`), `LinodeProvisioner` (`/v4/volumes`) — block provision/deprovision/status with the provider's idempotency mechanism where one exists (name-based dedupe: list-by-name before create, token appended to the name `<name>-<token>`), API base overridable via `cfg.endpoint` (validated), API token from `cfg.credential("apiToken")`. Object ops delegate to T24 `S3Client`. Three separate commits (one per provider) so a reviewer can accept one while rejecting another.

- [ ] **Step 1 (RED):** per provider: provision (token ⇒ name dedupe: second call returns existing), status mapping, delete 404 ⇒ Ok, 429 retried, missing token ⇒ `MissingCredential`, SSRF endpoint rejected, conformance run.
- [ ] **Step 2–4:** FAIL → implement → PASS; parity `--provider do|vultr|linode` each go=7 missing=0. **Step 5:** Commits `feat(nest-storage-provider): DigitalOcean block`, `…: Vultr block`, `…: Linode block`.

---

## Task 29: Gateway provider-code dedupe survey (diff only — no port)

**Files:** none modified; findings recorded as a comment on the tracking issue and in the commit body of an empty documentation commit **only if** a decision is needed; otherwise recorded in `docs/runbooks/svc-storage-cutover.md` §"Gateway provider code".

- [ ] **Step 1:** `diff`-survey `services/gateway/internal/provider/{aws,azure,gcp,generic,helpers,provider,cloudflare}.go` against `pkg/provider/*.go`: for each exported function, classify as **duplicate**, **dead (no route)**, or **unique logic**; confirm via `grep -rn "internal/provider" services/gateway --include=*.go` which are reachable from a gateway route.
- [ ] **Step 2:** Write the classification table (function → class → evidence). **Any unique logic found only in the gateway copy is raised to the orchestrator as an open item — never silently ported or silently dropped.** Dead/duplicate code is **not** deleted here (it falls under Track A/G0).
- [ ] **Step 3:** Commit `docs(storage): gateway provider-code dedupe survey for pkg/provider SSOT` (docs only).

---

## Task 30: `external.rs` — provider-backed block/bucket reconcilers

**Files:** Create `services/svc-storage/src/external.rs`; Modify `services/svc-storage/src/reconcile.rs` (dispatch `Kind::ExternalBlock|ExternalObject`, inject `ProvisionerSource`), `services/svc-storage/src/main.rs` (real source = `nest_storage_provider::provisioner_for`); Modify `store.rs` (`get_secret` already present).

**Interfaces — Produces:**

```rust
pub fn provider_config(dr: &DataResource, creds: Option<&Secret>) -> ExternalProviderConfig;          // idempotency_token = "{name}-{uid[..8]}" (uid empty => name) — Go parity
pub async fn reconcile_external<S: Store>(dr: &DataResource, store: &S, prov: &dyn ProvisionerSource, cfg: &Config, metrics: &Metrics) -> Result<Outcome>;
pub async fn cleanup_external<S: Store>(dr: &DataResource, store: &S, prov: &dyn ProvisionerSource, cfg: &Config, metrics: &Metrics) -> Result<CleanupResult>;
pub enum CleanupResult { Done, Blocked{reason: &'static str, message: String} }    // Blocked => finalizer retained, Failed/DeprovisionBlocked condition, requeue 300s
```

**Semantics (binding):**

- Credential Secret is read from `dr.metadata.namespace` (never the tenant ns) at reconcile time only; never mounted, never logged. Missing Secret on provision → permanent `Failed` (`CredentialSecretMissing`).
- **Block:** `status.volumeId` present → `get_block_volume_status` → `ready` if state ∈ {`available`,`ready`,`in-use`} else `provisioning`; absent → `provision_block_volume` (timeout `provision_timeout`; provider call timeout otherwise) → one status patch persisting `volumeId`, `endpoints.native`, `observedGeneration`, phase; a failed status patch ⇒ next reconcile re-provisions and the **idempotency token dedupes** (no duplicate).
- **Bucket:** bucket name = `spec.external.objectBucket.bucketName` else `dr.name`; `status.endpoints.native` set ⇒ no-op Ready; else provision, persist endpoint **and** `status.volumeId = bucket name`. Adoption of a Go-provisioned bucket (Ready, endpoint set, `volumeId` empty): backfill `volumeId` from the same name rule Go used, via one status patch (logged).
- Provider errors → `ProviderError::is_transient()` ⇒ transient `Err` (backoff) else permanent `Failed` with `sanitize()`d message; each call recorded via `metrics.record_provider_call(provider, op, ok, secs)`.
- **Cleanup:** policy `Retain` (default) ⇒ `Done` **without any provider call**; `Delete` ⇒ requires `status.volumeId` (unknown ⇒ `Blocked{"UnknownVolumeId"}` — **never** falls back to `spec.external.resourceId`); credential Secret missing ⇒ `Blocked{"CredentialSecretMissing"}`; `BucketNotEmpty` ⇒ `Blocked{"BucketNotEmpty"}` (no force-empty); throttled ⇒ transient retry; deprovision-missing ⇒ `Done`. Blocked messages go through `sanitize()`.
- Gate/validation/quota run in the T17 dispatcher before this module; external types skip tenant-namespace creation.

- [ ] **Step 1 (RED):** with `FakeStore` + `FakeProvisioner`:

```rust
#[test] fn idempotency_token_is_name_dash_uid8() { /* "d1-12345678"; empty uid => "d1" */ }
#[tokio::test] async fn block_provision_persists_volume_id_endpoint_and_phase() { /* status.volume_id == fake id */ }
#[tokio::test] async fn failed_status_patch_then_retry_does_not_duplicate_volume() {
    store.fail_next_status_patch(); assert!(reconcile_external(&dr,&store,&prov,&cfg,&m).await.is_err());
    reconcile_external(&dr,&store,&prov,&cfg,&m).await.unwrap(); assert_eq!(prov_fake.provision_count(), 1);
}
#[tokio::test] async fn existing_volume_id_checks_status_and_does_not_reprovision() {}
#[tokio::test] async fn bucket_name_defaults_to_dr_name_and_volume_id_is_bucket_name() {}
#[tokio::test] async fn go_provisioned_bucket_adoption_backfills_volume_id() {}
#[tokio::test] async fn credential_secret_read_from_dr_namespace_not_tenant() { /* FakeStore records get_secret("tenant-a") not "t1" */ }
#[tokio::test] async fn missing_credential_secret_is_permanent_failed_on_provision() {}
#[tokio::test] async fn cleanup_retain_makes_no_provider_call() { /* default policy => FakeProvisioner.calls().is_empty() */ }
#[tokio::test] async fn cleanup_delete_with_unknown_volume_id_is_blocked_never_guesses_resource_id() {
    let dr = with_policy_delete(with_resource_id(dr("ebs","t"), "vol-FROM-SPEC"));   // status.volume_id None
    assert!(matches!(cleanup_external(&dr,&s,&p,&c,&m).await.unwrap(), CleanupResult::Blocked{reason:"UnknownVolumeId",..}));
    assert!(p_fake.calls().is_empty());                                                                    // Review Focus #5
}
#[tokio::test] async fn cleanup_delete_missing_credentials_or_nonempty_bucket_or_throttle_is_blocked_or_retried_and_sanitized() { /* message has no secret value */ }
#[tokio::test] async fn provider_disabled_or_unsupported_is_permanent_failed() {}
#[tokio::test] async fn external_types_are_gated_with_volume_or_object_flag() { /* via dispatcher: ebs => nest.volume, s3 => nest.object (Review Focus #1) */ }
#[tokio::test] async fn provider_call_metrics_recorded_with_bounded_labels() {}
```

- [ ] **Step 2–4:** FAIL → implement → PASS; coverage ≥90% for `external.rs`; clippy. **Step 5:** Commit `feat(svc-storage): external block/bucket reconcilers on nest-storage-provider (retain-by-default, never delete unknown id)`.

---

## Task 31: Per-type flips complete → delete Go code (post-soak, gated)

**Files:** Delete `services/k8s-controller/controllers/{object_reconciler.go,pvcblock_reconciler.go,pvcfile_reconciler.go,filesystem_reconciler.go,external_reconciler.go}` and their tests (`object_test.go`, `pvcblock_test.go`, `external_reconciler_test.go`), `pkg/provider/`; Modify `dataresource_controller.go` (remove those dispatch cases + the `origination==external` branch + `providerForType` use), `go.mod`/`go.sum` (`go mod tidy`), `Makefile`/CI references to `pkg/provider`.

**Preconditions (this task MUST NOT start until all are true — verify and record each, otherwise STOP and report):**

1. Every one of the 17 P2a types is listed in `NEST_RUST_OWNED_TYPES` in **prod-equivalent** config, soaked per the runbook, with no rollback in the last soak window.
2. `scripts/check-provider-parity.sh` prints `go=153 … missing=0` (every Go provider test mapped or `na:<reason>`).
3. T29 found no unique gateway-only logic (or it was resolved by the orchestrator).
4. `nfs`/`iscsi` Go reconcilers are **retained** (P2b) — the Go shell, `ensureTenantNamespace`, and `reconcileNFS/ISCSI` stay.

- [ ] **Step 1:** Re-run T1's `TestReconcileRustOwnedP2aTypesSkipped` before deletion (still green). **Step 2:** Delete the files/cases; `go build ./... && go vet ./...` clean; `go test ./services/k8s-controller/... ./apis/...` PASS; `grep -rn "pkg/provider" --include=*.go .` returns 0 hits (denominator printed). **Step 3:** In `dataresource_controller.go` the removed types now fall to `default: unsupported DataResource type` — keep the T1 skip so a mis-set env cannot resurrect them; add a Go test that an unowned `filesystem` DR now fails loudly with `unsupported DataResource type` (fail-loud, not a silent no-op). **Step 4:** `govulncheck ./...` shows the AWS/Azure/GCP SDK advisories for `pkg/provider` removed from the Go module graph (record before/after counts). **Step 5:** Commit `chore(go): remove object/volume/external reconcilers and pkg/provider (Rust-owned, P2a complete)`.

---

## Self-Review

**Spec coverage** (spec § → task): §1/§2 scope & 17 types → T7 (`P2A_TYPES`, drift test), T13–T16, T30; §3.1 crates → T4, T8; §3.2 object/pvc/filesystem/external → T16, T13–T15, T30; §3.3 SSA fieldManager → T10 (every write asserted), adoption force-once → T10/T13; F3 owner refs vs finalizer → T13 (`owner_refs`), T16; status subresource only → T10 (`patch_status`, no full `Update`); read-replica §5.8 → Global Constraints + T9 (no replica read path; TierProvider never called); fail-safe gate/not-on-delete → T9, T11, T17; per-node/isolation/resources → T19; §3.4 strangler (one-at-a-time, filter, Go skip before external, distinct finalizer, legacy-finalizer adoption) → T1, T7, T11, T21, T22; §3.5 SSOT + open item 1 → T2; §4 stack/chart/Docker/egress → T18, T19; §5 provider crate (surface, idempotency, SDK reuse, supply-chain gate, fake + wiremock seam, feature flags, parity count, dedupe, Go deletion) → T23–T29, T31; §6 error handling (typed errors, transient/permanent, gate deny, provider timeouts/retry/sanitize, Retain default, unknown-id, PVC immutability, shutdown, metrics) → T5–T8, T13, T23, T30; §7 testing (unit via fakes, provider conformance + parity, contract/drift, Go-side skip test, kind integration, telemetry smoke, coverage) → every task + T1, T20, T21; §8 rollout/rollback → T22; §9 open items 1→T2, 2→T1, 3→T5, 4→(orchestrator ruling: not planned), 5→T3, 6→T14, 7→T12/T17/T19/T21/T22 + disposition table. **Gap check:** none open.

**Placeholder scan:** no TBD/TODO. Deliberate build-time lookups (not vague requirements): exact crate versions (T4/T24–T28), container digests (T18, re-verified via the skill), the Go default-deny policy body ported rule-for-rule (T12, read at build), per-provider wiremock case bodies beyond the listed anchors (checklist = `PARITY.tsv`, enforced by the script, so the executor cannot under-port silently).

**Type consistency:** `Store`/`ApplyMode`/`ChildKind`/`FIELD_MANAGER` (T10) used verbatim in T11–T17, T30; `FINALIZER`/`GO_FINALIZER` (T11) = Global Constraints names; `Outcome`/`status::{provisioning,ready,failed}` (T6) used by T13–T16, T30; `PvcProfile` consts `FILESYSTEM`/`FILE`/`BLOCK` (T13) consumed by T14/T15; `RgwConfig` (T5) consumed by T12, T16, T17; `Kind`/`P2A_TYPES`/`category_for_type` (T7) consumed by T9, T17, T30; `ProvisionerSource` (T17) ↔ `provisioner_for` (T23) ↔ `StorageProvisioner` methods (T23) match T24–T28/T30; `deletionPolicy` JSON (`Retain|Delete`, T3) ↔ `DeletionPolicy` (T6) ↔ `policy()` used in T13/T16/T30; `status.volumeId` (T3) ↔ `volume_id` (T6) ↔ T30.

**Review Focus coverage:** #1 → T9 + T30 tests; #2 → T13 `cleanup_skips_child_labelled_for_other_dataresource` (+T16 label-check); #3 → T13 `bad_sizes_are_invalid_size_not_default`; #4 → T12 `terminating_namespace_is_namespace_not_ready`; #5 → T30 `cleanup_delete_with_unknown_volume_id_is_blocked…` + `…missing_credentials_or_nonempty_bucket…`.

**Findings surfaced at plan time (deviations to confirm):** (1) Go skip already precedes the external branch — T1 locks it; the Go **chart never set** `NEST_RUST_OWNED_TYPES` (P1 gap) — fixed in T1. (2) The CRD schema prunes `external.blockVolume/objectBucket/extra` and `status.volumeId/observedGeneration` — fixed in T3 (pre-existing defect). (3) Spec §3.2 says the resource-id regex/SSRF guard is "preserved" — Go `pkg/provider` has none; T23 adds it as net-new hardening. (4) Spec says tenant-namespace bits stay in Go, but the Go skip makes Rust the only toucher for Rust-only tenants — T12 ports create-if-absent + default-deny (decision to confirm). (5) Go `pvc/file` uses class `nest-fs-rwo` and `cephfs-rwo://` (spec only says "file-profile") — ported exactly. (6) `Retain` default means legacy ownerRef stripping (T13/T16) is required or GC would still delete data.

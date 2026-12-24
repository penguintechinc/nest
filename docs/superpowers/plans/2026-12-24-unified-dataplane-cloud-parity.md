# Unified Rust Dataplane (`nest-db-proxy`), Two-Mode PaaS & Cloud Parity Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax. **Rust tasks are built by `penguin-rust-dev` (`developer` persona loading `building-rust-services` and `writing-rust-tests`), Helm/Dockerfile/hardening tasks by `k8s-manifest-builder` (`infra-engineer` loading `authoring-helm-charts`, `harden-k8s-workload`, and `build-container-image`), Python/CRD/OpenAPI SSOT sync tasks by a Sonnet `developer` agent (`develop-python-quart-app` + `writing-python-tests`), advisory license inventory checks by `legal` (`review-oss-licenses`), and pre-merge security scans by `security` (`security-scanning-app`).**
> This plan pins the exact _what_ (Protobuf contracts, cryptographic constructions, RDS Proxy multiplexing/pinning/failover state machines, DuckDB sandbox locks, `SlateDB` fencing modes, CRD schemas, and denominator-verified test gates); specialists supply idiomatic implementation code per the loaded skills.

**Goal:** Deliver Nest's unified Rust data-plane front door (`nest-db-proxy` with native gRPC + AWS protocols + DB wire protocols + full AWS RDS Proxy / GCP Cloud SQL Auth Proxy parity), two-mode PaaS consumption (`mode: shared` `DataPool` slices + live `shared → dedicated` `blue_green` graduation), PQC object storage (`crates/nest-objects` over Rook-Ceph), consolidated CNPG PostgreSQL 17 (`pgvector` + `pg_documentdb`/FerretDB v2 + `pgmq` + Iceberg catalog), "Nest Athena" serverless data lake (`crates/nest-lake-query` DuckDB + Trino), and zero-disk wide-column engine (`crates/nest-widecolumn` `SlateDB`).

**Spec:** [`docs/superpowers/specs/2026-12-24-unified-dataplane-cloud-parity-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-12-24-unified-dataplane-cloud-parity-design.md) (binding).
**Program spec:** [`docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md).
**Sibling phase specs:** [`docs/superpowers/specs/2026-10-11-phase2a-svc-storage-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-11-phase2a-svc-storage-design.md) · [`docs/superpowers/specs/2026-10-12-phase3-svc-database-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-12-phase3-svc-database-design.md) · [`docs/superpowers/specs/2026-10-11-trackA-hub-api-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-11-trackA-hub-api-design.md).

---

## Global Constraints

1. **Toolchain & Memory Safety:** Rust `1.98.0` (pinned in [`rust-toolchain.toml`](file:///home/penguin/code/nest/rust-toolchain.toml)), Tokio async runtime, `bytes::Bytes` zero-copy buffers on all streaming paths. Zero `.unwrap()`, `.expect()`, or `panic!` outside `#[cfg(test)]`; `Result<T, E>` everywhere with `thiserror` at crate/RPC boundaries; `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` clean. Only `crates/nest-objects/src/memlock.rs` may encapsulate FFI `libc::mlock`/`munlock` inside a reviewed, bounds-tested safe wrapper; `#![forbid(unsafe_code)]` is set on every other crate.
2. **Strict Clean-Room Denylist:** Zero code, comments, fixtures, or identifiers derived from **the denylisted third-party AGPL S3 vendor**. `scripts/check-cleanroom-denylist.sh` runs in pre-commit and CI (`set -euo pipefail`, reporting non-zero files scanned) and fails fatally on any hex-matched occurrence.
3. **OSS License Advisory Rigor (`review-oss-licenses`):** Every new dependency in `Cargo.toml` / container `Dockerfile` must pass `cargo deny check` ([`deny.toml`](file:///home/penguin/code/nest/deny.toml)) and carry third-party `NOTICE` / license text in `/usr/share/licenses/` inside distributed images. Never write legal clearance wording; flag any copyleft or dual-license question for counsel against [`LICENSE.md`](file:///home/penguin/code/nest/LICENSE.md). Zero PRC-origin or BSL/SSPL/RSAL dependencies (`general.md` Supply Chain Security).
4. **Post-Quantum Cryptography (`aws-lc-rs` + `rustls`):** Zero OpenSSL. All TLS listeners use `rustls` with `aws-lc-rs` hybrid `X25519MLKEM768` (TLS 1.3). Object envelopes use hybrid `X25519 + ML-KEM-1024` (FIPS 203) + HKDF-SHA384 + 256 KiB chunked `AES-256-GCM` with 57-byte AAD (`tenant_uuid || bucket_uuid || object_uuid || chunk_index_be64 || is_final`) and `ECDSA P-256 + ML-DSA-65` (FIPS 204) signed manifests.
5. **Hot-Path Cache & Locking Discipline (`building-rust-services`):** Generation-guarded (`u64` CAS) authz and route caches must be bounded-seeded at startup and lazy-loaded on miss (`ensure_loaded`), keyed on numeric `TenantPk(u64)` / `RoutePk(u64)` on the hot path, and must **never** hold a synchronous `Mutex`/`RwLock` guard across `.await`. `invalidate()` increments the generation counter even for non-resident keys.
6. **Feature Flags, License Tiers & Statutory Rights (`critical-rules.md`):** Wrap every capability in its PostHog feature flag (`nest.datapool`, `nest.rds-proxy-multiplex`, `nest.objects-pqc`, `nest.ferretdb-v2`, `nest.lake-athena`, `nest.widecolumn`, `nest.sqs-compat`, defaulted OFF) + `nest-gating` `get_tier()` check (`free` / `professional` / `enterprise`). All engines are available to Free tier via `mode: shared`; `mode: dedicated`, Tier-2/Tier-3 storage placement, and Pro+ ECDSA P-256 Event Webhooks gate on Professional/Enterprise. Statutory DSAR/GDPR `erasure-engine` paths are **never** tier-gated (`grc-auditor` G2).
7. **Coverage, Dependency Pinning & Verification Integrity:** `>= 90%` line and branch coverage (`cargo llvm-cov --branch --fail-under-lines 90 --fail-under-branches 90`) on every crate and service. Exact `=x.y.z` dependency pins in `Cargo.toml`, `@sha256:<64-hex>` digests on all `Dockerfile` `FROM` lines, rootless containers (`UID 1000` for Rust services; `UID 26` for CNPG Postgres). Zero `|| true` on any check; every test and smoke gate prints its non-zero denominator (`0 examined = FAIL`).
8. **OTel 3-Signal Blocking Gate:** Every service emits structured `tracing` logs, OTel metrics (including latency histograms, `nest_dbproxy_pinned_sessions_total`, `nest_lake_bytes_scanned_total`), and W3C distributed trace spans to `OTEL_EXPORTER_OTLP_*` without crashing if the collector is unreachable.
9. **In-Flight Worktree Isolation (`.worktrees/phase3`):** Active Phase 3 work in `.worktrees/phase3` owns initial `crates/nest-db-proxy` scaffolding (P3b). **Do not edit or touch `.worktrees/phase3` or `crates/nest-db-proxy` during Milestones 1–5.** Milestones 1–5 build disjoint crates/manifests in separate `.worktrees/feature-*` branches; Milestone 6 wires them into `crates/nest-db-proxy` strictly after `.worktrees/phase3` merges to `release/v*`.

---

## Worktree Sequencing & Parallelism Graph

```
  [Immediate Parallel Wave — Disjoint Worktrees, Zero Overlap with .worktrees/phase3]
  ┌─────────────────────────────────────────────────────────────────────────────────┐
  │                                                                                 │
  │  M1 (.worktrees/chore-cleanroom-dataplane-proto)                                │
  │   ├─ scripts/check-cleanroom-denylist.sh + 4-file docs scrub + CLAUDE.local.md  │
  │   └─ proto/nest/dataplane/v1/*.proto + crates/nest-dataplane-proto              │
  │          │                                                                      │
  │          ├──────────────────────────────┬───────────────────────────┐           │
  │          ▼                              ▼                           ▼           │
  │  M2 (.worktrees/feature-datapool-pg17) M3 (.worktrees/feature-    M4 (.worktrees│
  │   ├─ DataPool CRD + DataResource mode  │    nest-objects-pqc)      │   /feature-│
  │   ├─ cnpg-postgres17-ext Dockerfile    │ └─ crates/nest-objects    │   athena)  │
  │   └─ Shared PG/Vector/pgmq/FerretDBv2  │    + DarkDrive CRUSH SSA  │ └─ crates/ │
  │                                        │          │                │   nest-lake│
  │                                        │          ▼                │   -query   │
  │                                        │  M5 (.worktrees/feature-  │            │
  │                                        │      widecolumn-slatedb)  │            │
  │                                        │   └─ crates/nest-         │            │
  │                                        │      widecolumn           │            │
  └───────────────────┬────────────────────┴──────────┬────────────────┴─────┬──────┘
                      │                               │                      │
                      ▼                               ▼                      ▼
        [ Barrier: .worktrees/phase3 (P3b crates/nest-db-proxy) Merged to release/v* ]
                                              │
                                              ▼
  M6 (.worktrees/feature-unified-dbproxy-rds-parity)
   └─ Composes M1-M5 into crates/nest-db-proxy + RDS Proxy Multiplex/OIDC/Failover Hold
      + Live shared->dedicated blue_green + Statutory erasure-engine + Tetragon/Cilium + E2E
```

---

## File Structure

```
proto/
└── nest/
    └── dataplane/
        └── v1/
            ├── common.proto                   # ApiVersion, TenantContext, Pagination, ErrorDetail
            ├── query.proto                    # QueryService (ExecuteStream Arrow IPC, AsyncJobs)
            ├── object.proto                   # ObjectService (Chunked Put/Get, Multipart, Archive)
            ├── widecolumn.proto               # WideColumnService (CRUD, Query, TransactWriteItems)
            ├── document.proto                 # DocumentService (BSON/JSON CRUD & Aggregate)
            ├── queue.proto                    # QueueService (pgmq Send/Receive/Ack/Visibility)
            └── sts.proto                      # StsService (AssumeWithWebIdentity / SpiffeSvid)
crates/
├── nest-dataplane-proto/
│   ├── Cargo.toml
│   ├── build.rs                               # tonic-build Prost/Tonic codegen
│   └── src/
│       └── lib.rs                             # Generated nest::dataplane::v1 modules + version guard
├── nest-objects/
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs                             # ObjectEngine, Config, Tonic + S3 HTTP router export
│       ├── error.rs                           # ObjectError -> S3 XML error & tonic::Status mapping
│       ├── memlock.rs                         # Safe CAP_IPC_LOCK mlock/Zeroizing slab for DEKs/KEKs
│       ├── pqc/
│       │   ├── mod.rs
│       │   ├── kem.rs                         # Hybrid X25519 + ML-KEM-1024 (aws-lc-rs) + HKDF-SHA384
│       │   ├── stream_aead.rs                 # 256 KiB AES-256-GCM chunked encoder/decoder + range seek
│       │   └── manifest_sig.rs                # Hybrid ECDSA P-256 + ML-DSA-65 envelope/manifest signer
│       ├── s3_http/
│       │   ├── mod.rs
│       │   ├── sigv4_streaming.rs             # Clean-room AWS4-HMAC-SHA256 & STREAMING chunk verifier
│       │   ├── xml_serde.rs                   # Clean-room S3 REST XML codecs (List, Multipart, Error)
│       │   └── conditional.rs                 # Atomic If-None-Match: * / If-Match -> RGW 412 CAS
│       ├── placement.rs                       # Tier 1 (KEK/RGW ns), Tier 2 (RADOS pool), Tier 3 (CRUSH)
│       ├── qos.rs                             # Lock-free per-TenantPk SFQ & token-bucket limiter
│       ├── cache_nvme.rs                      # Ciphertext-only io_uring + O_DIRECT cache (SIEVE)
│       ├── coalescer.rs                       # Sub-64 KiB -> 4 MiB RADOS packfile coalescer
│       ├── archive.rs                         # ARCHIVE class: Zstd-9 + 8+3 EC HDD pool + WORM + thaw
│       └── security_tee.rs                    # Async ring-buffer tee to SkausWatch ClamAV + ECC webhooks
├── nest-lake-query/
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── error.rs
│       ├── iceberg_catalog.rs                 # apache/iceberg-rust SQL catalog on DataPool(postgres)
│       ├── router.rs                          # Manifest-pruning byte estimator (<100 GiB vs >=100 GiB)
│       ├── duckdb_worker.rs                   # 6-point locked DuckDB sandbox + Arrow IPC/Flight stream
│       ├── trino_client.rs                    # PQ-TLS Trino coordinator client & page->Arrow adapter
│       ├── async_jobs.rs                      # Athena-compatible StartQueryExecution job state machine
│       └── metering.rs                        # OTel nest_lake_bytes_scanned_total + license reporter
├── nest-widecolumn/
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs
│       ├── error.rs
│       ├── engine.rs                          # SlateDB wrapper over nest-objects (If-None-Match fencing)
│       ├── shard_ring.rs                      # K8s Lease shard assignment (0..63) + xxh3 consistent hash
│       ├── key_codec.rs                       # Byte-lexicographical composite PK + SK encoding
│       ├── expressions.rs                     # Condition / Update / KeyCondition / Filter evaluator
│       ├── transactions.rs                    # HLC two-phase OCC TransactWriteItems coordinator
│       ├── indexes.rs                         # Sync LSI & async GSI projection maintainers + TTL filter
│       ├── grpc_service.rs                    # WideColumnService Tonic implementation
│       └── dynamodb_json.rs                   # Clean-room DynamoDB_20120810 HTTP/JSON + SigV4 handler
└── nest-db-proxy/                             # Extended in Milestone 6 ONLY AFTER .worktrees/phase3 merges
    └── src/
        ├── config_bus.rs                      # Tonic nest.dbproxy.v1.ConfigService + Valkey Pub/Sub watcher
        ├── authz_cache.rs                     # Generation-guarded (u64 CAS) seeded + lazy route/RBAC cache
        ├── sql_rbac.rs                        # Fine-grained AST verb/table/column RBAC (policy-engine RO)
        ├── sts.rs                             # StsService OIDC JWT / SPIFFE SVID -> short-lived token minter
        ├── rds_proxy/
        │   ├── mod.rs
        │   ├── multiplexer.rs                 # Tx-boundary ReadyForQuery('I') / MySQL pool multiplexer
        │   ├── pinning.rs                     # 6-trigger pinning detector + startup param normalizer + metrics
        │   ├── iam_scram_exchange.rs          # Passwordless OIDC/SPIFFE -> SkausWatch/Vault SCRAM injector
        │   └── failover_shield.rs             # K8s EndpointSlice watcher + bounded checkout hold queue
        ├── routing/
        │   └── red_green.rs                   # Red/Green (blue_green) + multi_write + shadow read-diff router
        ├── cache/
        │   └── valkey_store.rs                # Distributed Valkey 8 query cache (qcache/qtag Lua + Pub/Sub)
        ├── protocol/
        │   ├── mongo_opmsg.rs                 # MongoDB :27017 OP_MSG framing -> FerretDB v2 pool
        │   └── flight_sql.rs                  # Apache Arrow Flight SQL :32010 listener
        ├── graduation.rs                      # Live shared -> dedicated blue_green + multi_write cutover
        └── frontdoor.rs                       # Unified Tonic + AWS HTTP + Wire listener composition
k8s/
├── docker/
│   └── cnpg-postgres17-ext/
│       ├── Dockerfile                         # Rootless UID 26 PG17 + pgvector + pg_documentdb + pgmq
│       └── THIRD_PARTY_NOTICES.txt            # PostgreSQL + MIT copyright notices
├── kustomize/base/crds/
│   ├── datapool.yaml                          # Generic DataPool CRD
│   └── dataresource.yaml                      # Updated with top-level spec.mode, spec.poolRef, new types
└── helm/
    ├── nest-datapools/                        # Pre-warmed shared DataPool manifests & PDBs
    ├── nest-db-proxy/                         # Unified front door + Tetragon + Cilium + PSA restricted
    └── nest-svc-query/                        # DuckDB stateless workers + Iceberg catalog + Trino chart
scripts/
├── check-cleanroom-denylist.sh                # Hex-escaped denylist pre-commit & CI gate
└── smoke-unified-dataplane-telemetry.sh       # OTel 3-signal + pinning/scan metric denominator gate
```

---

## Task Breakdown

### Milestone 1: Clean-Room Pre-Commit Gate, 4-File Doc Scrub, `CLAUDE.local.md` Update & `proto/nest/dataplane/v1/` Native gRPC Contract (Tasks 1–4)

*Worktree: `.worktrees/chore-cleanroom-dataplane-proto` (zero overlap with `.worktrees/phase3`).*

#### Task 1: Hex-Escaped Clean-Room Denylist Blocker (`scripts/check-cleanroom-denylist.sh`)

**Files:** Create `scripts/check-cleanroom-denylist.sh`; Modify `.pre-commit-config.yaml`, `Makefile`, `.github/workflows/ci.yml`; Create `tests/contract/test_cleanroom_gate.py`.

- [ ] **Step 1:** Author `scripts/check-cleanroom-denylist.sh` (`chmod +x`, Bash 3.2-compatible, `set -euo pipefail`) using Python 3.13 stdlib byte-decoding (`bytes.fromhex("6d696e696f").decode("ascii")`) so the gate script itself contains **zero** literal characters of the denylisted vendor name:
  ```bash
  #!/usr/bin/env bash
  set -euo pipefail
  python3 - <<'PY'
  import pathlib, re, subprocess, sys

  needle = bytes.fromhex("6d696e696f").decode("ascii")
  pattern = re.compile(r"\b" + re.escape(needle) + r"\b|" + re.escape(needle), re.IGNORECASE)
  out = subprocess.check_output(["git", "ls-files", "-z"], text=False)
  paths = [pathlib.Path(p.decode("utf-8")) for p in out.split(b"\x00") if p]
  if not paths:
      sys.stderr.write("CLEANROOM GATE FAIL: 0 tracked files examined\n")
      sys.exit(1)

  hits = []
  examined = 0
  for path in paths:
      if not path.is_file():
          continue
      raw = path.read_bytes()
      if b"\x00" in raw[:4096]:
          continue
      examined += 1
      text = raw.decode("utf-8", errors="replace")
      for lineno, line in enumerate(text.splitlines(), start=1):
          if pattern.search(line):
              hits.append(f"{path}:{lineno}")

  if examined == 0:
      sys.stderr.write("CLEANROOM GATE FAIL: 0 text files examined\n")
      sys.exit(1)
  if hits:
      sys.stderr.write(f"CLEANROOM GATE FAIL: denylisted vendor token found in {len(hits)} location(s) across {examined} files:\n")
      for h in hits:
          sys.stderr.write(f"  - {h}\n")
      sys.exit(1)
  print(f"CLEANROOM GATE PASS: 0 hits across {examined} text files examined")
  PY
  ```
- [ ] **Step 2 (Verification Integrity — Prove Gate Fails First):** Run `./scripts/check-cleanroom-denylist.sh` *before* Task 2's scrub and assert it **exits non-zero** and flags the exact 4 legacy documentation files (`docs/USAGE.md:254`, `docs/ADMIN_GUIDE.md:270`, `docs/spec/provider-support.md:107,114,121,129-130`, `docs/superpowers/specs/2026-05-23-cloud-storage-providers-design.md:13,115,127`).
- [ ] **Step 3:** Add `make check-cleanroom` target to `Makefile`, register a `local` hook in `.pre-commit-config.yaml`, add a blocking step to `.github/workflows/ci.yml`, and write `tests/contract/test_cleanroom_gate.py` verifying that an injected temp buffer containing `bytes.fromhex("6d696e696f")` causes a non-zero exit while a clean corpus prints `examined >= 1`.

#### Task 2: Scrub the 4 Legacy Documentation Files

**Files:** Modify `docs/USAGE.md:254`, `docs/ADMIN_GUIDE.md:270`, `docs/spec/provider-support.md:107,114,121,129-130`, `docs/superpowers/specs/2026-05-23-cloud-storage-providers-design.md:13,115,127`.

- [ ] **Step 1:** Replace every reference to the denylisted third-party AGPL S3 vendor at those exact line ranges with Rook-Ceph RGW (`nest-rgw` / `nest-objects`) or generic RFC-conformant `s3-compat` object-storage endpoints.
- [ ] **Step 2:** Re-run `make check-cleanroom` and verify exit code `0` with `0 hits across <N> text files examined` (`N > 200`).

#### Task 3: Update `CLAUDE.local.md` Transport-Rule Exception & Port-Surface Contract Test

**Files:** Modify `CLAUDE.local.md`; Create `tests/contract/test_rust_transport_exception.py`.

- [ ] **Step 1:** Update [`CLAUDE.local.md`](file:///home/penguin/code/nest/CLAUDE.local.md) (per Spec §3.4 & §9.5 Review Item 1) so the external client protocol-compatibility exception transfers cleanly from retiring Go `svc-gateway` to **`nest-db-proxy`** (covering client-facing S3 `:9000`, DynamoDB `:8000`, Iceberg/Athena REST `:8181`, and native wire ports `:5432`, `:3306`, `:27017`, `:6379`, `:32010`), while stating explicitly that all intra-cluster peer-to-peer communication (`hub-api`, `svc-streaming`, `svc-storage`, `svc-database`, `svc-query`, `nest-lake-query`, `nest-widecolumn`) remains strictly Tonic gRPC-only.
- [ ] **Step 2:** Write `tests/contract/test_rust_transport_exception.py` scanning all `k8s/helm/nest-svc-*/templates/*.yaml` Service manifests (asserting `charts_examined >= 1`) to verify no `svc-*` Service exposes client REST ports outside gRPC + `:9090` health/metrics.

#### Task 4: Native Unified gRPC Contract (`proto/nest/dataplane/v1/`) & `crates/nest-dataplane-proto`

**Files:** Create `proto/nest/dataplane/v1/{common,query,object,widecolumn,document,queue,sts}.proto`; Create `crates/nest-dataplane-proto/{Cargo.toml,build.rs,src/lib.rs,tests/proto_contract_test.rs}`; Modify root `Cargo.toml` (`members` + pinned `tonic = "=0.12.3"`, `prost = "=0.13.4"`, `tonic-build = "=0.12.3"`).

- [ ] **Step 1:** Author all 7 `.proto` files under `package nest.dataplane.v1;`. Every request message MUST carry `string api_version = 1;` (`"v1"`). Key streaming and ACID definitions:
  - `object.proto`: `PutObject(stream PutObjectChunk) returns (PutObjectResponse)` (initial frame carries metadata + `storage_class` `STANDARD | ARCHIVE`, `if_none_match_star`, `if_match_etag`, `object_lock_mode`; subsequent frames carry `bytes payload` up to `1048576` bytes); `GetObject(GetObjectRequest) returns (stream GetObjectChunk)` (supports `optional ByteRange range`); Multipart RPCs; `RestoreArchiveObject`.
  - `query.proto`: `ExecuteStream(ExecuteQueryRequest) returns (stream ArrowBatchChunk)` (Arrow IPC schema + `RecordBatch` frames + trailing `QueryExecutionStats` with `uint64 bytes_scanned`); `SubmitAsyncJob`, `GetAsyncJob`, `FetchAsyncResults`, `CancelAsyncJob`.
  - `widecolumn.proto`: `GetItem`, `PutItem`, `UpdateItem`, `DeleteItem`, `Query` (server-stream), `BatchGetItem`, `BatchWriteItem`, `TransactWriteItems` (up to 100 `TransactWriteOp` entries with OCC condition expressions).
  - `document.proto`: `InsertDocuments`, `FindDocuments` (server-stream raw BSON/JSON bytes), `UpdateDocuments`, `DeleteDocuments`, `Aggregate`.
  - `queue.proto`: `CreateQueue`, `DeleteQueue`, `SendMessage`, `SendMessageBatch`, `ReceiveMessages` (`visibility_timeout_secs`), `ChangeMessageVisibility`, `AckMessage`, `ArchiveMessage`, `GetQueueAttributes`.
  - `sts.proto`: `AssumeWithWebIdentity` and `AssumeWithSpiffeSvid` returning `TemporaryCredentials { access_key_id, secret_access_key, session_token, expires_at_unix_ms }` capped at `ttl_secs <= 3600`.
- [ ] **Step 2:** Implement `crates/nest-dataplane-proto/src/lib.rs` with helper `pub fn require_api_version_v1(ver: &str) -> Result<(), tonic::Status>` returning `Status::unimplemented` on any value other than `"v1"`.
- [ ] **Step 3:** Add `tests/proto_contract_test.rs` using `tonic::transport::Server` over an in-memory duplex channel asserting descriptor completeness across all 6 services and `api_version` rejection on `"v2"` / `""`. Run `cargo test -p nest-dataplane-proto` and `cargo deny check`.

---

### Milestone 2: Generic `DataPool` CRD, Shared CNPG PG17 (`pgvector` + `pg_documentdb` + `pgmq`) & `ferretdb` v2 Consolidation (Tasks 5–9)

*Worktree: `.worktrees/feature-datapool-pg17` (depends on M1 Task 3/4 workspace pins only; zero overlap with `.worktrees/phase3`).*

#### Task 5: SSOT `apis/v1/categories.yaml` Expansion & Drift Synchronization

**Files:** Modify `apis/v1/categories.yaml`, `apps/api/categories.yaml`, `k8s/kustomize/base/crds/dataresource.yaml`, `openapi/v1.yaml`, `apis/v1/crd_cel_test.go`, `apps/api/tests/test_categories_sync.py`.

- [ ] **Step 1:** Update [`apis/v1/categories.yaml`](file:///home/penguin/code/nest/apis/v1/categories.yaml):
  - Under `database`: add `ferretdb` and `widecolumn` (retain `rockfs` with comment `# deprecated alias for ferretdb; kept for v1 CRD compatibility`).
  - Under `streaming`: add `queue` (`pgmq` transactional queues).
  - Under `analytics`: add `warehouse/duckdb`.
- [ ] **Step 2:** Propagate exact enum lists to `apps/api/categories.yaml`, the CEL validation rules in `k8s/kustomize/base/crds/dataresource.yaml`, and `openapi/v1.yaml` (marking `rockfs` deprecated in OpenAPI description).
- [ ] **Step 3:** Run `pytest apps/api/tests/test_categories_sync.py` and `go test ./apis/v1/...` — assert non-zero test counts and 100% SSOT parity.

#### Task 6: Generic `DataPool` CRD & Top-Level `DataResourceSpec.{mode, poolRef}`

**Files:** Create `k8s/kustomize/base/crds/datapool.yaml`; Modify `k8s/kustomize/base/crds/dataresource.yaml`, `k8s/kustomize/base/kustomization.yaml`, `services/svc-storage/src/crd.rs`; Create `crates/nest-datapool-types/{Cargo.toml,src/lib.rs}`.

- [ ] **Step 1:** Author `k8s/kustomize/base/crds/datapool.yaml` (`group: nest.penguintech.io`, `version: v1`, `kind: DataPool`, `subresources: { status: {} }`) with CEL validation enforcing `spec.engineType in ['postgres','mariadb','valkey','object','iceberg','widecolumn','clickhouse','kafka','search','trino']`, `spec.tier in ['free','professional','enterprise']`, `spec.maxTenants >= 1`, and `spec.replicas >= 1`.
- [ ] **Step 2:** Add optional top-level `mode` (`enum: [shared, dedicated]`) and `poolRef` (`type: string`, `maxLength: 63`, `pattern: '^[a-z0-9]([-a-z0-9]*[a-z0-9])?$'`) to `k8s/kustomize/base/crds/dataresource.yaml` and mirror into `crates/nest-datapool-types/src/lib.rs` (mapping `PoolTier` and `EngineKind` to `#[repr(u16)]` integer enum codes internally per `critical-rules.md` Entity Identity & Typing).
- [ ] **Step 3:** Write unit tests in `crates/nest-datapool-types` covering `SearchSpec` fallback (`spec.mode` unset + `spec.search.mode == "shared"` resolves to `ConsumptionMode::Shared`) and legacy-resource preservation (`nest.penguintech.io/legacy-mode: dedicated` resolves to `ConsumptionMode::Dedicated`).

#### Task 7: Rootless Custom CNPG PostgreSQL 17 Image (`pgvector` + `pg_documentdb` + `pgmq`)

**Files:** Create `k8s/docker/cnpg-postgres17-ext/Dockerfile`, `k8s/docker/cnpg-postgres17-ext/THIRD_PARTY_NOTICES.txt`, `scripts/verify-cnpg-pg17-ext.sh`.

- [ ] **Step 1:** Write multi-stage digest-pinned `k8s/docker/cnpg-postgres17-ext/Dockerfile` (`linux/amd64` + `linux/arm64`):
  - Builder stage compiles `pgvector` `v0.8.0`, Microsoft `documentdb` (`pg_documentdb_core` + `pg_documentdb` `v0.102.0`, MIT), and installs `pgmq` `v1.5.0` SQL/control files from SHA256-verified source tarballs (zero unverified `curl | sh`, zero `apt` left in runtime).
  - Runtime stage extends `ghcr.io/cloudnative-pg/postgresql:17.2@sha256:<pinned-64-hex-digest>`, copies compiled `.so` and `.sql`/`.control` artifacts, places `THIRD_PARTY_NOTICES.txt` (PostgreSQL License + Microsoft MIT copyright notice + Tembo MIT/PostgreSQL notice) into `/usr/share/licenses/nest-pg17-ext/NOTICE`, enforces `USER 26:26` (`postgres`), and defines a native `pg_isready` `HEALTHCHECK`.
- [ ] **Step 2:** Create `scripts/verify-cnpg-pg17-ext.sh` (`set -euo pipefail`) booting the built image in an isolated rootless container and executing:
  ```sql
  CREATE EXTENSION vector;
  CREATE EXTENSION pg_documentdb_core;
  CREATE EXTENSION pg_documentdb;
  CREATE EXTENSION pgmq;
  SELECT pgmq.create('smoke_q');
  SELECT pgmq.send('smoke_q', '{"tenant_uuid":"0193f8a2-7c11-7000-8000-4a91c0ffee01"}'::jsonb);
  ```
  Asserts `4` extensions active in `pg_extension`, `1` message dequeued, and container running UID `== 26`.

#### Task 8: `<200 ms` Shared `PostgresPool` Slice Provisioner

**Files:** Create `crates/nest-pg-slice/{Cargo.toml,src/lib.rs,src/provisioner.rs,tests/pg_slice_it.rs}`.

- [ ] **Step 1:** Build `crates/nest-pg-slice` (consumable by `svc-database` and `svc-query` without touching `.worktrees/phase3`) implementing `PostgresSliceProvisioner` over `tokio-postgres` + `tokio-postgres-rustls` (`sslmode=verify-full`):
  - Generates a 32-byte random SCRAM-SHA-256 secret via `aws_lc_rs::rand::fill`, stores it in SkausWatch IceBox / tenant K8s `Secret`, executes parameterized identifier-quoted role + database creation (`r_<res_uuid_hex>`, `db_<res_uuid_hex>`), revokes `PUBLIC` connect rights, sets per-tier `CONNECTION LIMIT`, `statement_timeout`, and `temp_file_limit`, and enables the slice's target extension (`vector` for `type: vector`, `pg_documentdb` for `type: ferretdb`, `pgmq` for `type: queue`, schema bootstrap for `lakehouse/iceberg`).
  - Gate check: evaluates `nest-gating` (`nest.datapool`, Free tier allowed for `mode: shared`; `mode: dedicated` requires `get_tier() >= Professional`).
- [ ] **Step 2:** Integration test `tests/pg_slice_it.rs` against `cnpg-postgres17-ext` container asserting: (a) slice creation completes in `< 200 ms` on a warm pool; (b) Tenant A's role `r_a` receives PostgreSQL `42501 insufficient_privilege` when attempting to connect to Tenant B's `db_b`; (c) slice deletion drops database and role cleanly when `deletionPolicy == "Delete"` and retains when `"Retain"`.

#### Task 9: `ferretdb` v2 Consolidation & Security Hardening

**Files:** Create `crates/nest-pg-slice/src/ferretdb.rs`; Modify `k8s/helm/nest-ferretdb/{Chart.yaml,values.yaml,templates/deployment.yaml}`.

- [ ] **Step 1:** Upgrade `k8s/helm/nest-ferretdb` from `ghcr.io/ferretdb/ferretdb:1.21.0` to digest-pinned **FerretDB v2 (`2.1.0@sha256:<pinned-64-hex-digest>`)** configured as a shared stateless protocol-adapter pool (`readOnlyRootFilesystem: true`, `runAsNonRoot: true`, `runAsUser: 1000`, `drop: ["ALL"]`).
- [ ] **Step 2:** Implement `FerretDbReconcileSlice` in `crates/nest-pg-slice/src/ferretdb.rs` handling both `spec.type == "ferretdb"` and deprecated alias `"rockfs"`, replacing the insecure `postgres://ferretdb:ferretdb@.../?sslmode=disable` string (`ferretdb_reconciler.go:121`) with `secretKeyRef`-injected per-slice SCRAM credentials and `sslmode=verify-full`. Write unit tests asserting zero plaintext passwords appear in rendered K8s `Deployment` `env` specs and `sslmode=disable` is rejected as a validation error.

---

### Milestone 3: `crates/nest-objects` (PQC `ML-KEM-1024`/`ML-DSA-65` Envelope, 3-Tier Ceph/CRUSH Segregation, QoS, NVMe Cache, Glacier `ARCHIVE` Class & `If-None-Match` Passthrough) (Tasks 10–15)

*Worktree: `.worktrees/feature-nest-objects-pqc` (depends on M1 Task 4 `nest-dataplane-proto`; runs in parallel with M2, M4, and `.worktrees/phase3`).*

#### Task 10: Scaffold `crates/nest-objects`, `mlock` Key Slab & Hybrid PQ-TLS 1.3 (`X25519MLKEM768`)

**Files:** Create `crates/nest-objects/{Cargo.toml,src/lib.rs,src/error.rs,src/memlock.rs,src/tls.rs}`.

- [ ] **Step 1:** Configure `crates/nest-objects/Cargo.toml` with exact pins (`aws-lc-rs = "=1.12.2"`, `rustls = { version = "=0.23.23", default-features = false, features = ["aws-lc-rs", "tls12", "std"] }`, `tokio-rustls = "=0.26.1"`, `zeroize = { version = "=1.8.1", features = ["derive"] }`, `zstd = "=0.13.2"`, `quick-xml = { version = "=0.37.2", features = ["serialize"] }`, `hyper = "=1.6.0"`, `bytes = "=1.10.0"`, `moka = { version = "=0.12.10", features = ["future"] }`).
- [ ] **Step 2:** Implement `LockedKeyBuffer<const N: usize>` in `src/memlock.rs`: page-aligned slab backed by `libc::mlock` when `CAP_IPC_LOCK` is available (logging a structured `WARN` metric `nest_objects_mlock_degraded_total` if running in an unprivileged unit-test runner without `CAP_IPC_LOCK`, while enforcing `require_mlock = true` fail-loud in production config), wiping bytes via `zeroize` before `munlock` on `Drop`.
- [ ] **Step 3:** Implement `build_pq_tls_server_config()` in `src/tls.rs` registering `rustls::crypto::aws_lc_rs::default_provider()` with `KX_GROUPS` prioritizing **`X25519MLKEM768`** followed by `X25519`, `TLS13` only (`minVersion = 1.3`), and optional SPIFFE X.509-SVID client-cert verifier. Test PQ handshake negotiation in `tests/pq_tls_test.rs` asserting negotiated key-exchange group name `== "X25519MLKEM768"`.

#### Task 11: Hybrid `X25519 + ML-KEM-1024` Envelope, Chunked `AES-256-GCM` Stream & `ML-DSA-65` Manifests

**Files:** Create `crates/nest-objects/src/pqc/{mod.rs,kem.rs,stream_aead.rs,manifest_sig.rs}`; Create `crates/nest-objects/tests/pqc_envelope_vectors_test.rs`.

- [ ] **Step 1:** Implement `HybridKem1024` (`src/pqc/kem.rs`): encapsulates against a tenant's `(X25519PublicKey, MlKem1024PublicKey)` fetched from SkausWatch IceBox (`KekProvider` trait with `FakeIceBox` for unit tests), concatenates `ss_x25519 (32B) || ss_mlkem1024 (32B)`, and derives `(LockedKeyBuffer<32> /* DEK */, [u8; 12] /* IV salt */)` via `aws_lc_rs::hkdf` (`HKDF_SHA384`) bound to `(tenant_uuid, bucket_uuid, object_uuid)`.
- [ ] **Step 2:** Implement `ChunkedAes256GcmStream` (`src/pqc/stream_aead.rs`):
  - Encrypts incoming `Bytes` stream into `256 KiB` (`262,144` B) plaintext chunks (`262,160` B ciphertext w/ 16-byte GCM tag), computing `Nonce_i = iv_salt ^ (i as u96)` and `AAD_i = b"nest-aad-v1" || tenant_uuid || bucket_uuid || object_uuid || i.to_be_bytes() || [is_final as u8]`.
  - Implements `translate_byte_range(plain_start: u64, plain_end: u64) -> CipherRangePlan` computing the exact aligned RADOS byte range (`chunk_lo * 262_160 .. (chunk_hi + 1) * 262_160`), verifying GCM tags on those intersecting chunks, and slicing the requested plaintext sub-range zero-copy.
- [ ] **Step 3:** Implement `HybridManifestSigner` (`src/pqc/manifest_sig.rs`) producing and verifying dual `ECDSA_P256_SHA256 + ML_DSA_65` signatures over the serialized `ObjectEnvelopeHeaderV1`.
- [ ] **Step 4:** Write exhaustive negative & property tests in `tests/pqc_envelope_vectors_test.rs`:
  - Cross-tenant AAD mismatch fails decryption with `ObjectError::IntegrityViolation`;
  - Swapping chunk `0` and chunk `1` fails decryption;
  - Truncating final chunk (`is_final == 0` at EOF) fails decryption;
  - Byte-range read of `[1_000_000 .. 1_016_384]` on a `10 MiB` object fetches only `2` ciphertext chunks (`524,320` B) from backend and matches plaintext slice byte-for-byte.

#### Task 12: Clean-Room S3 REST/XML + Streaming SigV4, Tonic `ObjectService` & Atomic `If-None-Match` CAS

**Files:** Create `crates/nest-objects/src/s3_http/{mod.rs,sigv4_streaming.rs,xml_serde.rs,conditional.rs}`, `crates/nest-objects/src/grpc_service.rs`; Create `crates/nest-objects/tests/s3_cas_and_streaming_test.rs`.

- [ ] **Step 1:** Implement clean-room `AWS4-HMAC-SHA256` + `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` chunk signature verifier (`sigv4_streaming.rs`) directly from the AWS S3 Chunked Upload public specification, validating per-chunk `chunk-signature=` chains in constant time (`aws_lc_rs::constant_time::verify_slices_are_equal`).
- [ ] **Step 2:** Implement `RgwLoopbackClient` speaking HTTP/1.1 strictly to `127.0.0.1:7480` (configurable only to loopback or SPIFFE-mTLS upstream), forwarding `If-None-Match: *` and `If-Match: "<etag>"` headers alongside an in-process per-`(bucket_uuid, key)` async CAS serialization guard (`conditional.rs`) that maps RGW `412 Precondition Failed` deterministically to S3 XML `<Code>PreconditionFailed</Code>` (HTTP `412`) and gRPC `Status::already_exists` / `Status::failed_precondition`.
- [ ] **Step 3:** Implement `nest.dataplane.v1.ObjectService` (`grpc_service.rs`) sharing the identical `ObjectPipeline` core with S3 HTTP (`PutObject`, `GetObject`, `HeadObject`, `DeleteObject`, `ListObjectsV2`, Multipart Upload lifecycle).
- [ ] **Step 4:** Test concurrent `50`-task `PutObject(..., if_none_match_star = true)` race against a wiremock/RGW harness: assert **exactly `1` task succeeds (`200 OK`) and `49` tasks receive `412 Precondition Failed`**, and verify peak heap allocation during a `128 MiB` streamed `PutObject` stays `< 4 MiB`.

#### Task 13: 3-Tier Ceph Data Segregation & `DarkDrive` `PatchCephCluster` Completion (`svc-storage`)

**Files:** Create `crates/nest-objects/src/placement.rs`, `services/svc-storage/src/darkdrive.rs`; Modify `services/svc-storage/src/object.rs`.

- [ ] **Step 1:** Implement `PlacementResolver` (`crates/nest-objects/src/placement.rs`) enforcing license-tier placement via `nest-gating` (`nest.objects-pqc`):
  - `Free` → Tier 1 (`t_<tenant_uuid_hex>$<bucket>`, default placement target, tenant PQ KEK);
  - `Professional` → Tier 2 (`X-Storage-Policy: nest-pro-<pool_id>` RADOS placement target);
  - `Enterprise` → Tier 3 (`X-Storage-Policy: nest-ent-<tenant_short>` dedicated CRUSH placement target + optional external KMS `Vault` KEK wrapper).
- [ ] **Step 2:** Complete the unapplied `PatchCephCluster` logic from [`services/k8s-controller/controllers/darkdrive_adopter.go:212-243`](file:///home/penguin/code/nest/services/k8s-controller/controllers/darkdrive_adopter.go#L212-L243) in Rust `services/svc-storage/src/darkdrive.rs`:
  - Validates device against `HardwareInventory` (`^[a-zA-Z0-9.-]+$` node, `^/dev/[a-zA-Z0-9/_-]+$` device, `Active` devices rejected, `foreign-fs:*` rejected without `eraseConfirmed == true`).
  - Assigns `deviceClass` (`hdd-archive` for rotational drives, `nvme-shared` for shared flash, `ent-<tenant_short>` when `spec.dedicatedTenant` is set) and applies a real `kube::api::Patch::Apply` (`fieldManager = "nest-svc-storage"`) to `ceph.rook.io/v1` `CephCluster` (`rook-ceph`) + reconciles the matching `CephBlockPool` / RGW placement-pool CRUSH rule.
- [ ] **Step 3:** Add fake-store unit tests verifying `CephCluster` SSA patch emission, foreign-fs safety rejection, and Tier-3 enterprise gate denial (`402` / `Gated=False`) when a Free tenant requests Tier-3 CRUSH pinning.

#### Task 14: Per-Tenant SFQ QoS, Tier-0 Ciphertext NVMe `io_uring` Cache & Sub-64 KiB Coalescer

**Files:** Create `crates/nest-objects/src/{qos.rs,cache_nvme.rs,coalescer.rs}`; Create `crates/nest-objects/tests/qos_and_cache_test.rs`.

- [ ] **Step 1:** Implement `TenantQosScheduler` (`qos.rs`) keyed by `TenantPk(u64)`: atomic token buckets for IOPS and bytes/sec plus Start-Time Fair Queuing (SFQ) virtual-time priority heap across active streams.
- [ ] **Step 2:** Implement `CiphertextNvmeCache` (`cache_nvme.rs`): stores **only encrypted `262,160`-byte frames** on an ephemeral NVMe file (`O_DIRECT` + async `io_uring` worker thread with automatic `tokio::fs` pread/pwrite fallback when `io_uring` syscall is unavailable), indexed by SIEVE eviction metadata `(object_uuid, etag_u64, chunk_idx)` and invalidated immediately on `PutObject`/`DeleteObject`.
- [ ] **Step 3:** Implement `SmallObjectCoalescer` (`coalescer.rs`) packing `< 64 KiB` tenant-encrypted objects into `4 MiB` immutable RADOS stripes when bucket policy `coalesce_small_objects` is enabled.
- [ ] **Step 4:** Write `tests/qos_and_cache_test.rs` verifying: (a) raw NVMe cache file inspection contains zero plaintext substrings (`grep` over cache backing file finds 0 bytes of known test payload); (b) noisy Tenant A saturating 10,000 IOPS cannot starve Tenant B's p99 latency beyond `< 5 ms`; (c) ETag mutation evicts stale cached chunks deterministically.

#### Task 15: `ARCHIVE` Storage Class (`8+3` EC + Zstd-9 + WORM), ClamAV Tee & Pro+ Event Webhooks

**Files:** Create `crates/nest-objects/src/{archive.rs,security_tee.rs}`; Modify `k8s/helm/nest-rgw/templates/objectstore.yaml`.

- [ ] **Step 1:** Add the `nest-archive-ec83` `CephObjectStore` placement pool (`erasureCoded: { dataChunks: 8, codingChunks: 3 }`, `deviceClass: hdd-archive`) to `k8s/helm/nest-rgw/templates/objectstore.yaml`.
- [ ] **Step 2:** Implement `ArchivePipeline` (`archive.rs`): per-chunk Zstd level-9 compression *prior* to PQ `AES-256-GCM` encryption (fresh compressor context per object so zero cross-object/cross-tenant dictionary state exists), `403 InvalidObjectState` guard on unthawed `ARCHIVE` reads, background `RestoreArchiveObject` thaw task populating `CiphertextNvmeCache` for `restore_days`, and WORM `GOVERNANCE`/`COMPLIANCE` retention enforcement blocking `DeleteObject`/overwrite prior to `retain_until_unix_ms`.
- [ ] **Step 3:** Implement `SecurityTeeAndWebhooks` (`security_tee.rs`): non-blocking bounded channel teeing chunks to SkausWatch ClamAV/YARA gRPC scanner + async ECDSA P-256 signed outbound Event Webhooks (UUID-only payloads, gated on `nest.event-webhooks` + `get_tier() >= Professional`, delivery failures logged/metered without failing object writes per `general.md`).

---

### Milestone 4: "Nest Athena" Serverless Data Lake (`warehouse/duckdb` Sandboxed Worker + `Trino` S3 Wiring + `PostgresPool`-Backed Iceberg Catalog + Smart Router) (Tasks 16–19)

*Worktree: `.worktrees/feature-athena-lake-query` (depends on M1 Task 4 `nest-dataplane-proto`; runs in parallel with M2, M3, M5, and `.worktrees/phase3`).*

#### Task 16: Persistent Rust Iceberg Catalog on `DataPool(postgres)` (Retiring In-Memory `iceberg-catalog`)

**Files:** Create `crates/nest-lake-query/{Cargo.toml,src/lib.rs,src/error.rs,src/iceberg_catalog.rs}`; Create `crates/nest-lake-query/tests/iceberg_catalog_it.rs`.

- [ ] **Step 1:** Implement `PostgresIcebergCatalog` (`iceberg_catalog.rs`) using `apache/iceberg-rust` (`iceberg = "=0.4.0"`, `iceberg-catalog-sql = "=0.4.0"`) backed by the tenant's isolated catalog schema on `DataPool(postgres)` (`sslmode=verify-full`, SCRAM credentials—eliminating the ephemeral Go `map` in `services/iceberg-catalog/catalog.go:36-49` and the hardcoded `iceberg:iceberg` + broken `rook-ceph-rgw-nest` HTTP URL in `iceberg_reconciler.go:255-294`).
- [ ] **Step 2:** Wire Iceberg REST OpenAPI v1 endpoints (`/v1/config`, `/v1/{prefix}/namespaces`, `/v1/{prefix}/namespaces/{ns}/tables`, atomic `CommitTable` optimistic concurrency, and vended S3 credentials via `StsService` scoped strictly to `s3://nest-lake-{tenant_uuid}/{warehouse_uuid}/*` pointing to `nest-objects` HTTPS `:9000`).
- [ ] **Step 3:** Integration test `tests/iceberg_catalog_it.rs`: create namespace + table, commit 2 Parquet snapshots, drop and restart the `PostgresIcebergCatalog` struct instance against the same PG17 database, and assert both snapshots and table schema survive restart intact (`tables_recovered == 1`, `snapshots_recovered == 2`).

#### Task 17: 6-Point Sandboxed Stateless `DuckDB` Worker & Arrow IPC / Flight Streamer

**Files:** Create `crates/nest-lake-query/src/duckdb_worker.rs`; Create `crates/nest-lake-query/tests/duckdb_sandbox_escape_test.rs`.

- [ ] **Step 1:** Implement `SandboxedDuckDbWorker` (`duckdb_worker.rs`) executing every `< 100 GiB` query inside a fresh `duckdb::Connection::open_in_memory()` initialized with the mandatory 6-point lockdown sequence (Spec §7.3):
  1. Verify only pre-baked core MIT extensions (`parquet`, `httpfs`, `iceberg`, `json`) are available; run `SET autoinstall_known_extensions = false; SET autoload_known_extensions = false; SET allow_community_extensions = false; SET allow_unsigned_extensions = false;`.
  2. Attach vended 15-minute S3 secret via `CREATE SECRET nest_tenant_s3 (TYPE S3, KEY_ID '<sts_ak>', SECRET '<sts_sk>', SESSION_TOKEN '<sts_tok>', ENDPOINT 'nest-db-proxy.nest.svc.cluster.local:9000', URL_STYLE 'path', USE_SSL true, SCOPE 's3://nest-lake-<tenant_uuid>/');`.
  3. Configure spill directory `/tmp/duckdb-spill/<query_uuid>` (`max_temp_directory_size = '8GiB'`).
  4. Lock down local FS & arbitrary network: `SET disabled_filesystems = 'LocalFileSystem'; SET enable_external_access = false;`.
  5. Cap compute & freeze config: `SET memory_limit = '2GB'; SET threads = 4; SET lock_configuration = true;`.
  6. Stream results directly via `stmt.query_arrow([])` yielding zero-copy `arrow::record_batch::RecordBatch` IPC frames over Tonic (`QueryService::ExecuteStream` & Arrow Flight SQL), interrupting via `InterruptHandle` on timeout and deleting `/tmp/duckdb-spill/<query_uuid>` in a RAII drop guard.
- [ ] **Step 2:** Write adversarial escape test suite `tests/duckdb_sandbox_escape_test.rs` asserting **every** attack below fails loudly with a DuckDB permission/binder error while legitimate `SELECT count(*), sum(amount) FROM read_parquet('s3://nest-lake-<tenant_uuid>/orders/*.parquet')` succeeds:
  - `SELECT * FROM read_csv_auto('/etc/passwd')` → DENIED;
  - `COPY (SELECT 1) TO '/tmp/pwn.parquet'` → DENIED;
  - `SELECT * FROM read_parquet('http://169.254.169.254/latest/meta-data/')` → DENIED;
  - `SELECT * FROM read_parquet('s3://nest-lake-OTHER-TENANT/secret.parquet')` → DENIED (`403` / out-of-scope);
  - `SET enable_external_access = true` → DENIED (`configuration is locked`);
  - `INSTALL spatial; LOAD spatial;` → DENIED.

#### Task 18: `Trino` Reconciler S3 PQ-TLS & `readOnlyRootFilesystem` Hardening (`svc-query`)

**Files:** Create `services/svc-query/{Cargo.toml,Dockerfile,src/main.rs,src/trino_reconciler.rs}`; Create `k8s/helm/nest-svc-query/{Chart.yaml,values.yaml,templates/deployment.yaml,templates/ciliumnetworkpolicy.yaml,templates/tracingpolicy.yaml}`.

- [ ] **Step 1:** Scaffold `services/svc-query` (following `svc-storage` kube-rs SSA pattern, `fieldManager = "nest-svc-query"`, `nest-gating` `nest.analytics` + `nest.lake-athena`) reconciling `warehouse/trino`, `warehouse/duckdb`, `lakehouse/iceberg`, `clickhouse`, and `search`.
- [ ] **Step 2:** Fix both defects from Go [`trino_reconciler.go:79-82,251,375`](file:///home/penguin/code/nest/services/k8s-controller/controllers/trino_reconciler.go#L79-L82):
  - Render `catalog/iceberg.properties` with `fs.native-s3.enabled=true`, `s3.endpoint=https://nest-db-proxy.nest.svc.cluster.local:9000`, `s3.path-style-access=true`, `s3.ssl.trust-store-path=/etc/nest-tls/ca.p12`, and vended/Secret-mounted tenant credentials (zero plaintext secrets in ConfigMaps).
  - Set `securityContext.readOnlyRootFilesystem = true` on both Trino coordinator and worker pods, mounting `emptyDir` volumes at `/tmp` and `/var/trino/data`.
  - Support `mode: shared` (`DataPool(trino)` with `etc/access-control.properties` restricting each tenant JWT/SPIFFE principal strictly to `catalog = t_<tenant_uuid_hex>`) and `mode: dedicated`.

#### Task 19: Smart `<100 GiB` vs `>=100 GiB` Query Router, Athena Async Jobs & Scan Metering

**Files:** Create `crates/nest-lake-query/src/{router.rs,trino_client.rs,async_jobs.rs,metering.rs}`; Create `crates/nest-lake-query/tests/smart_router_test.rs`.

- [ ] **Step 1:** Implement `SmartLakeRouter` (`router.rs`): parses incoming SQL with `sqlparser-rs`, prunes Iceberg snapshot manifests via `PostgresIcebergCatalog` to compute `estimated_scan_bytes`, routes `< 100 GiB` single-warehouse queries (`LAKE_DUCKDB_MAX_SCAN_BYTES`, default `107_374_182_400`) to `SandboxedDuckDbWorker`, and routes `>= 100 GiB` or multi-catalog federated queries to `TrinoClient` (`trino_client.rs`).
- [ ] **Step 2:** Implement `AthenaAsyncJobManager` (`async_jobs.rs`) persisting job lifecycle (`QUEUED → RUNNING → SUCCEEDED | FAILED | CANCELLED`, result manifest location `s3://nest-lake-<tenant_uuid>/_query_results/<job_uuid>.arrow`) in `DataPool(postgres)` so both gRPC `SubmitAsyncJob`/`FetchAsyncResults` and AWS Athena JSON (`AmazonAthena.StartQueryExecution` / `GetQueryResults`) work identically.
- [ ] **Step 3:** Emit OTel counter `nest_lake_bytes_scanned_total{tenant_id, engine="duckdb"|"trino"}` and histogram `nest_lake_query_duration_seconds` (`metering.rs`), enforcing tenant `QuotaSpec` scan budgets before execution. Test boundary routing at `10 GiB` (asserts `DuckDB` selected), `150 GiB` (asserts `Trino` selected), and cross-catalog join (asserts `Trino` selected).

---

### Milestone 5: `crates/nest-widecolumn` (`SlateDB` Zero-Disk LSM over `nest-objects` + DynamoDB JSON & gRPC `WideColumnService`) (Tasks 20–23)

*Worktree: `.worktrees/feature-widecolumn-slatedb` (depends on M1 Task 4 `nest-dataplane-proto` and M3 `nest-objects` CAS contract; zero overlap with `.worktrees/phase3`).*

#### Task 20: `SlateDB` Engine Wrapper over `nest-objects` with `If-None-Match: *` Split-Brain Fencing

**Files:** Create `crates/nest-widecolumn/{Cargo.toml,src/lib.rs,src/error.rs,src/engine.rs}`; Create `crates/nest-widecolumn/tests/slatedb_fencing_test.rs`.

- [ ] **Step 1:** Configure `crates/nest-widecolumn/Cargo.toml` with exact pins (`slatedb = "=0.5.0"`, `object_store = { version = "=0.11.2", features = ["aws"] }`, `xxhash-rust = { version = "=0.8.15", features = ["xxh3"] }`, `moka = { version = "=0.12.10", features = ["future"] }`) and run `cargo deny check` to confirm permissive Apache-2.0/MIT dependency closure.
- [ ] **Step 2:** Implement `WideColumnShardEngine` (`engine.rs`) opening a `slatedb::Db` backed by `object_store::aws::AmazonS3Builder` pointed at `nest-objects` (`https://nest-db-proxy.nest.svc.cluster.local:9000`, `S3ConditionalPut::ETagMatch` / `If-None-Match: *`), configured with `WriteOptions { await_durable: true }`, a `256 MiB` L1 RAM `moka` block cache, and a `4 GiB` ephemeral NVMe SST block cache (`/var/cache/nest-widecolumn`).
- [ ] **Step 3:** Write deterministic dual-writer split-brain test `tests/slatedb_fencing_test.rs` against a live `crates/nest-objects` test server: open Writer 1 on shard `0`, write key `k1=v1`, open Writer 2 on shard `0` (bumping manifest epoch via `If-None-Match: *`), then attempt `put(k2=v2)` on stale Writer 1 — assert **Writer 1 fails loudly with `WideColumnError::ShardFenced`**, `k2` is absent, and Writer 2 reads `k1=v1` with zero data loss.

#### Task 21: K8s `Lease` Consistent-Hash Shard Ring & Order-Preserving Composite Key Codec

**Files:** Create `crates/nest-widecolumn/src/{shard_ring.rs,key_codec.rs}`; Create `crates/nest-widecolumn/tests/key_codec_prop_test.rs`.

- [ ] **Step 1:** Implement `KeyCodec` (`key_codec.rs`): encodes `(TablePk(u64), PartitionKey, Option<SortKey>)` using order-preserving byte escaping for `String` (`UTF-8 + 0x0000` terminator), `Binary`, and IEEE-754 / sign-flipped big-endian `Number` so lexicographical `SlateDB::scan(start..end)` matches DynamoDB `SortKey` ordering across negative numbers, decimals, and variable-length strings.
- [ ] **Step 2:** Implement `LeaseShardRing` (`shard_ring.rs`): hashes `(TenantPk(u64), PartitionKey)` via `xxh3_64` onto `64` virtual shards (`nest-widecolumn-shard-00..63`), managed via `coordination.k8s.io/v1` `Lease` renewals (`leaseDurationSeconds: 10`, `renewDeadlineSeconds: 6`). If a pod receives an RPC for a shard leased by a peer pod, it forwards over internal Tonic gRPC or returns a `ShardMoved` routing hint to `nest-db-proxy`.
- [ ] **Step 3:** Property-test `KeyCodec` across `10,000` random `(f64/Decimal, String, Vec<u8>)` sort keys verifying `encode(a) < encode(b) <=> a < b`.

#### Task 22: OCC `TransactWriteItems`, DynamoDB Expression Engine, LSI/GSI Projections & TTL

**Files:** Create `crates/nest-widecolumn/src/{expressions.rs,transactions.rs,indexes.rs}`; Create `crates/nest-widecolumn/tests/transactions_acid_test.rs`.

- [ ] **Step 1:** Build clean-room parser & evaluator (`expressions.rs`) for `ConditionExpression` (`attribute_exists`, `attribute_not_exists`, `begins_with`, `contains`, `BETWEEN`, `=`, `<>`, `<`, `<=`, `>`, `>=`, `AND`, `OR`, `NOT`), `UpdateExpression` (`SET`, `REMOVE`, `ADD`, `DELETE`), `KeyConditionExpression`, and `FilterExpression`.
- [ ] **Step 2:** Implement `OccTransactionCoordinator` (`transactions.rs`) supporting up to `100` items in `TransactWriteItems`: validates all `ConditionCheck` predicates under shard row locks + HLC version stamps, writes an atomic `SlateDB` `WriteBatch` (single-shard fast path) or HLC-committed intent record + participant apply (cross-shard path), and updates synchronous LSIs in the same batch while queuing async GSI updates (`indexes.rs`). Add a compaction/read filter expiring items where `ttl_epoch_secs < now()`.
- [ ] **Step 3:** Test `20` concurrent `TransactWriteItems` bank-transfer tasks moving balances across `10` accounts: assert total sum invariant is preserved `100%` of the time and conflicted transactions return `TransactionCanceledException` with exact per-item `CancellationReasons`.

#### Task 23: Native gRPC `WideColumnService` & Clean-Room DynamoDB HTTP/JSON (`DynamoDB_20120810`)

**Files:** Create `crates/nest-widecolumn/src/{grpc_service.rs,dynamodb_json.rs}`; Create `k8s/helm/nest-widecolumn/{Chart.yaml,values.yaml,templates/deployment.yaml}`; Create `crates/nest-widecolumn/tests/dynamodb_sdk_compat_test.rs`.

- [ ] **Step 1:** Implement `nest.dataplane.v1.WideColumnService` (`grpc_service.rs`, `require_api_version_v1`, `nest-gating` `nest.widecolumn` check).
- [ ] **Step 2:** Implement `DynamoDbJsonHandler` (`dynamodb_json.rs`) dispatching `X-Amz-Target: DynamoDB_20120810.{CreateTable,DeleteTable,DescribeTable,ListTables,PutItem,GetItem,UpdateItem,DeleteItem,Query,Scan,BatchGetItem,BatchWriteItem,TransactWriteItems,TransactGetItems,UpdateTimeToLive}` with AWS SigV4 verification and exact DynamoDB AttributeValue (`{"S":...}`, `{"N":...}`, `{"B":...}`, `{"M":...}`, `{"L":...}`, `{"SS":...}`, `{"NS":...}`, `{"BOOL":...}`, `{"NULL":true}`) serialization.
- [ ] **Step 3:** Integration test `tests/dynamodb_sdk_compat_test.rs` driving the server with official `aws-sdk-dynamodb` (Rust SDK pointed at the local test port!) across table creation, conditional `PutItem`, `Query` with `KeyConditionExpression`, `TransactWriteItems`, and GSI query — asserting `100%` wire compatibility.

---

### Milestone 6: Unified `nest-db-proxy` Front-Door Integration, P3b Gap Closure, AWS RDS Proxy Parity, AST SQL RBAC, Red/Green + Valkey Query Cache, Live Graduation & Hardening (Tasks 24–31)

*Worktree: `.worktrees/feature-unified-dbproxy-rds-parity` — **PREREQUISITE BARRIER: Start Milestone 6 ONLY AFTER `.worktrees/phase3` (P3b `crates/nest-db-proxy`, ~6.7k LoC) has merged into the active `release/v*` branch and its worktree has been cleaned up. Milestone 6 explicitly closes all 4 audited P3b gaps (`handlers/tcp.rs:105-108`, `ConfigService` + Pub/Sub watcher, V3 `blue_green` + `multi_write`, and `cache/store.rs:135` `InMemoryCacheStore` → Valkey 8) so Go `services/db-proxy/` is deleted cleanly at exit.***

#### Task 24: P3b Gap Closure (Config Bus) — `nest.dbproxy.v1.ConfigService`, Valkey Pub/Sub Watcher, Generation-Guarded Cache & `StsService`

**Files:** Create `crates/nest-db-proxy/src/{config_bus.rs,authz_cache.rs,sts.rs}`; Create `crates/nest-db-proxy/tests/authz_cache_toctou_test.rs`.

- [ ] **Step 1 (Close P3b Gap #2 — `ConfigService` & Dynamic Config Watcher):**
  - Compile [`services/db-proxy/proto/config.proto`](file:///home/penguin/code/nest/services/db-proxy/proto/config.proto) via `tonic-build` and implement `nest.dbproxy.v1.ConfigService` (`GetConfig`, `SetConfig`, `ReloadConfig`, `GetStatus` enforcing `api_version == "v1"`, SPIFFE mTLS + `dbproxy:admin` scope) in `config_bus.rs`.
  - Implement the dynamic Valkey/Redis watcher subscribing to `{DBPROXY_REDIS_PREFIX}:config:updated` (`nest:dbproxy:config:updated`, plus `nest:dbproxy:policy:updated` and bounded fallback key polling per [`services/db-proxy/CONFIG_CONTRACT.md:198-211`](file:///home/penguin/code/nest/services/db-proxy/CONFIG_CONTRACT.md#L198-L211)), triggering `GenGuardedRouteCache::invalidate` on every route, security, or RBAC policy update.
- [ ] **Step 2 (Generation-Guarded Route & Grant Cache):** Implement `GenGuardedRouteCache` (`authz_cache.rs`) strictly following `building-rust-services` (*Caches, Authz Gates & Data-Plane Hot Path*):
  - Normalizes incoming `tenant` UUID strings once at ingress into `TenantPk(u64)` / `RoutePk(u64)`.
  - Seeds up to `DBPROXY_CACHE_SEED_LIMIT` (default `4096`) active routes/grants at startup and executes `ensure_loaded(key).await` on cache miss.
  - Captures `gen_before: u64` from sharded generation map *before* `loader.load(key).await` (zero sync guards held across `.await`), re-acquires write shard after `.await`, and inserts **only if `current_gen == gen_before`**.
  - `invalidate(key)` increments `generations[key] += 1` even when `key` is absent from `memo`.
- [ ] **Step 3 (`StsService`):** Implement `StsServiceImpl` (`sts.rs`) handling `AssumeWithWebIdentity` (validating OIDC JWT `iss`/`aud`/`exp`/`tenant`/`scope`) and `AssumeWithSpiffeSvid` (extracting peer X.509-SVID URI `spiffe://penguintech.io/<env>/<svc>`), minting HMAC-signed session tokens (`default_ttl = 900s`, `max_ttl = 3600s` per Spec §9.5 Review Item 2).
- [ ] **Step 4:** Write deterministic concurrency test `tests/authz_cache_toctou_test.rs` pausing an in-flight `loader.load(tenant_a)` via a Tokio `Barrier`, firing `ConfigService::SetConfig` / `cache.invalidate(tenant_a)` while the load is suspended, resuming the load, and asserting the stale grant is **discarded** and subsequent `authorize(tenant_a)` denies closed.

#### Task 25: P3b Gap Closure (`tcp.rs` Wire Loop) & AWS RDS Proxy / GCP Cloud SQL Auth Proxy Parity

**Files:** Create `crates/nest-db-proxy/src/rds_proxy/{mod.rs,multiplexer.rs,pinning.rs,iam_scram_exchange.rs,failover_shield.rs}`; Modify `crates/nest-db-proxy/src/handlers/{tcp.rs,proxy_loop.rs}`; Create `crates/nest-db-proxy/tests/rds_proxy_parity_test.rs`.

- [ ] **Step 1 (Close P3b Gap #1 + Transaction-Level Multiplexing & Pinning Detection):**
  - Replace the incomplete `handle_connection` wire loop in P3b's `crates/nest-db-proxy/src/handlers/tcp.rs:105-108` with the full end-to-end protocol dispatcher (`ProxyLoop` + `TransactionMultiplexer` in `multiplexer.rs`) decoupling client TCP sessions from upstream backend sockets: checks out a warm backend socket on query arrival and releases it back to the tenant pool immediately when the backend frame decoder observes PostgreSQL `ReadyForQuery('I')` (`0x5a`, status `'I'`) or MySQL `OK`/`EOF` with `SERVER_STATUS_IN_TRANS == 0` (keeping the socket bound while status is `'T'` or `'E'`).
  - Implement `PinningInspector` (`pinning.rs`) + `StartupParamNormalizer`: absorbs benign driver startup `SET` statements (`application_name`, `client_encoding`, `DateStyle`, `TimeZone`, `extra_float_digits`) without pinning, while pinning sessions executing `CREATE TEMP TABLE` (`temp_table`), session `pg_advisory_lock` / `GET_LOCK` (`advisory_lock`), `LISTEN`/`UNLISTEN` (`listen_notify`), non-local session `SET` (`session_variable`), named `Parse('P')`/`PREPARE` (`named_prepared_stmt`), or `DECLARE ... WITH HOLD` (`with_hold_cursor`). Emits `counter!("nest_dbproxy_pinned_sessions_total", "engine" => engine, "reason" => reason)` and `gauge!("nest_dbproxy_active_pinned_sessions", "engine" => engine, "reason" => reason)` and runs `DISCARD ALL` / `COM_RESET_CONNECTION` on client disconnect before recycling.
- [ ] **Step 2 (Passwordless OIDC JWT / SPIFFE SVID → SkausWatch/Vault SCRAM Exchange):**
  - Implement `IamCredentialExchanger` (`iam_scram_exchange.rs`): accepts OIDC JWTs or `StsService` tokens in PG/MySQL/Mongo/Valkey password packets over PQ-TLS 1.3 (or zero-password mTLS SPIFFE SVIDs), validates `tenant` + `database:read|write|admin` scopes first, and authenticates upstream backend pool sockets using hot-rotated SCRAM-SHA-256 / `caching_sha2_password` secrets watched from SkausWatch IceBox / Vault. Rotating the secret in SkausWatch drains idle old-generation sockets and opens new ones with zero dropped client connections.
- [ ] **Step 3 (DNS-Bypass Failover Shielding & Bounded Hold Queue):**
  - Implement `FailoverShield` (`failover_shield.rs`): watches K8s `discovery.k8s.io/v1` `EndpointSlice` + CNPG `.status.currentPrimary` + `ConfigService` updates directly (bypassing DNS TTL caches). When primary drops or reports `SQLSTATE 25006` (`read_only_sql_transaction`), holds new transaction checkouts in a FIFO bounded queue (`DBPROXY_FAILOVER_HOLD_MS = 1500`, configurable `500..=3000`, `DBPROXY_MAX_HOLD_WAITERS = 1024`), dials the new primary IP directly, verifies `pg_is_in_recovery() == false`, and resumes queued checkouts seamlessly.
- [ ] **Step 4:** Write `tests/rds_proxy_parity_test.rs` proving all three RDS Proxy guarantees against real PG17 containers:
  1. **100:1 Multiplex Ratio:** `500` concurrent Tokio client tasks executing transactions multiplex cleanly onto a pool capped at `max_connections = 5` with `0` `53300 too_many_connections` errors, and `CREATE TEMP TABLE t_pin(x int)` increments `nest_dbproxy_pinned_sessions_total{reason="temp_table"} == 1`;
  2. **Passwordless IAM Login & Hot Rotation:** Client connects using an OIDC JWT (zero DB password knowledge), runs `SELECT 1`, SkausWatch rotates the PG role SCRAM password mid-session via `ALTER ROLE`, and the client's next transaction succeeds without reconnecting;
  3. **Zero-Drop Failover Shield:** Simulated primary promotion (`450 ms` outage window) holds `50` in-flight client queries in the hold queue and completes all `50/50` queries with `0` client TCP disconnects.

#### Task 26: Fine-Grained AST-Level SQL RBAC Validation (Embedded `policy-engine` Read-Replica Enforcement)

**Files:** Create `crates/nest-db-proxy/src/sql_rbac.rs`; Create `crates/nest-db-proxy/tests/sql_rbac_ast_test.rs`.

- [ ] **Step 1:** Implement `AstSqlRbacExtractor` (`sql_rbac.rs`) walking `sqlparser::ast::Statement` trees across PostgreSQL Simple `Query('Q')`, PostgreSQL Extended `Parse('P')`, MySQL `COM_QUERY`/`COM_STMT_PREPARE`, and gRPC `QueryService`:
  - Extracts `(SqlVerb, Vec<QualifiedRelation>, Vec<ColumnRef>)` recursively across `FROM`, `JOIN`, subqueries, CTE `WITH` bodies (catching data-modifying CTEs like `WITH del AS (DELETE FROM ledger RETURNING *) SELECT * FROM del` as `SqlVerb::Delete` on `ledger`!), `INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `COPY`, `GRANT`, and `DDL`.
- [ ] **Step 2:** Implement `PolicyRbacEvaluator` (`sql_rbac.rs`) loading tenant table/column/verb RBAC policies from the **control-DB read replica** via SeaORM (`.filter(policy::Column::TenantId.eq(tenant_id))`, falling back cleanly to primary on single-node Free setups per Program Spec §5.8) into `GenGuardedRouteCache`:
  - Enforces both Layer-A OIDC JWT verb ceilings (`database:read` / `database:write` / `database:admin`) and Layer-B table/column allow/deny grants before backend pool checkout.
  - Emits wire-native fail-closed errors on denial: PostgreSQL `ErrorResponse` `SQLSTATE 42501` (`insufficient_privilege`), MySQL `ERR_Packet` `1142` (`ER_TABLEACCESS_DENIED_ERROR`), or gRPC `Status::permission_denied`, incrementing `counter!("nest_dbproxy_rbac_denies_total", "tenant_id" => tenant_uuid, "verb" => verb.as_str())`.
- [ ] **Step 3:** Write `tests/sql_rbac_ast_test.rs` covering `25+` adversarial AST cases (read-only OIDC token attempting `DELETE`-inside-CTE, `SELECT` touching restricted `payment_token` column, schema-qualified cross-schema table access, `COPY users TO PROGRAM`, MySQL prepared `UPDATE` on read-only table, and live policy revocation via `nest:dbproxy:policy:updated`) — asserting `SQLSTATE 42501` / MySQL `1142` / `Status::permission_denied` and zero backend queries executed on denied calls.

#### Task 27: P3b Gap Closure (Distributed Cache) — Lag-Gated Read-Replica Redirect & Valkey 8 Query-Result Cache

**Files:** Create `crates/nest-db-proxy/src/cache/valkey_store.rs`; Modify `crates/nest-db-proxy/src/routing/{splitter.rs,lag_monitor.rs}`; Create `crates/nest-db-proxy/tests/valkey_qcache_multinode_test.rs`.

- [ ] **Step 1 (Close P3b Gap #4 — Distributed `ValkeyQueryCacheStore`):**
  - Replace P3b's local-only `InMemoryCacheStore` (`crates/nest-db-proxy/src/cache/store.rs:135`, kept under `#[cfg(test)]` only) with `ValkeyQueryCacheStore` (`valkey_store.rs`) backed by Valkey 8 over TLS/RESP3:
  - Keys entries as `qcache:{tenant_pk}:{route_pk}:{blake3(normalized_ast || rbac_mask_hash || canonical_bind_params)}` and registers table dependencies in Valkey Sets `qtag:{tenant_pk}:{route_pk}:{schema}.{table}`.
  - Executes an atomic Valkey Lua invalidation script (`SMEMBERS qtag:...` → batched `UNLINK qcache:...` + `DEL qtag:...`) + `PUBLISH nest:dbproxy:qcache:invalidate` on any write (`INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `COPY`, `DDL`) touching `{schema}.{table}` so all `nest-db-proxy` pods evict stale results immediately.
  - Strictly bypasses cache inside transactions (`BEGIN`..`COMMIT`), on `SELECT ... FOR UPDATE/SHARE`, on volatile expressions (`now()`, `random()`, `nextval()`, `currval()`), and within per-session read-your-writes windows (`DBPROXY_RYW_WINDOW_MS`). Degrades gracefully to backend DB reads if Valkey is unreachable.
- [ ] **Step 2 (Lag-Gated Read-Replica Redirect):** Wire `ValkeyQueryCacheStore` miss path into `ReadWriteSplitter` + `LagMonitor`: routes cache-miss reads to healthy replicas with lag `<= DBPROXY_MAX_REPLICA_LAG_MS` (`5000 ms` default), falling back transparently to Primary when lag exceeds threshold or when `replicas` is empty (single-node / Free tier).
- [ ] **Step 3:** Integration test `tests/valkey_qcache_multinode_test.rs` spawning **2 independent `nest-db-proxy` server instances** sharing 1 Valkey 8 container + 1 PG17 primary + 1 PG17 replica:
  - Proxy Pod A executes `SELECT balance FROM accounts WHERE id = $1` (asserts cache miss → replica read → `qcache:*` populated; repeat on Pod B asserts distributed cache hit `nest_dbproxy_qcache_hits_total == 1` with `0` PG queries);
  - Proxy Pod A executes `UPDATE accounts SET balance = 500 WHERE id = $1`;
  - Proxy Pod B immediately re-runs `SELECT balance FROM accounts WHERE id = $1` — asserts **fresh value `500` returned** (`0` stale cross-pod reads) and replica lag injection (`6000 ms > 5000 ms`) automatically redirects reads to Primary.

#### Task 28: P3b Gap Closure (V3 Routing) — First-Class Red/Green (`blue_green` + `multi_write`) & Live `shared → dedicated` Graduation

**Files:** Create `crates/nest-db-proxy/src/routing/red_green.rs`, `crates/nest-db-proxy/src/graduation.rs`, `services/svc-database/src/graduation_reconciler.rs`; Create `crates/nest-db-proxy/tests/{red_green_multiwrite_test.rs,live_graduation_e2e_test.rs}`.

- [ ] **Step 1 (Close P3b Gap #3 — General Red/Green & `multi_write` Router):**
  - Port and extend Go MarchProxy's V3 routing contract ([`services/db-proxy/internal/routing/router.go:30-60`](file:///home/penguin/code/nest/services/db-proxy/internal/routing/router.go#L30-L60) & [`CONFIG_CONTRACT.md:102-188`](file:///home/penguin/code/nest/services/db-proxy/CONFIG_CONTRACT.md#L102-L188)) in `routing/red_green.rs`:
  - Supports general-purpose **Red/Green (`red`/`blue` vs `green`)** endpoint sets for schema migrations, major-version DB upgrades (PG16 → PG17), and app rollouts (`#[serde(alias = "red")]` on `blue` so `active: "red" | "blue" | "green"` all work seamlessly).
  - Implements non-blocking shadow read-diffing (`nest_dbproxy_redgreen_read_diffs_total`), `multi_write` fanout (`consistency_policy: "best-effort" | "strict"` with authoritative target response relay), and atomic `FailoverShield`-guarded `red ↔ green` switchover + 1-command rollback (`SetConfig` flipping `active` back to `"red"` with `0` dropped TCP sessions).
- [ ] **Step 2 (Zero-Downtime `shared → dedicated` Live Graduation):**
  - Implement `LiveGraduationController` (`graduation_reconciler.rs` + `graduation.rs`) driving `RedGreenMultiWriteRouter` to graduate `spec.mode: shared → dedicated` slices via PG17 logical replication (`PUBLICATION`/`SUBSCRIPTION`), MariaDB GTID stream, or `nest-objects` `multi_write` + backfill, engaging `FailoverShield` hold queue (`<= 1500 ms`) once lag `< 64 KiB`, verifying `replay_lsn == sent_lsn` + syncing sequences, and flipping `active = "green"`.
- [ ] **Step 3:** Run `tests/red_green_multiwrite_test.rs` (testing `best-effort` secondary failure survival, `strict` secondary failure rejection, shadow read-diff counter, and `red → green → red` instant rollback) and `tests/live_graduation_e2e_test.rs` (`100` inserts/sec continuous writer loop during PG17 `shared → dedicated` graduation — asserting **zero lost rows, zero duplicate PKs, and zero dropped client TCP connections**).

#### Task 29: Compose Unified Front-Door Surfaces, Complete Track A Streaming Cutover & Delete Go `services/db-proxy/`

**Files:** Create `crates/nest-db-proxy/src/protocol/{mongo_opmsg.rs,flight_sql.rs}`, `crates/nest-db-proxy/src/frontdoor.rs`; Modify `apps/api/` object & query handlers; Delete `services/db-proxy/`.

- [ ] **Step 1:** Wire all 6 `nest.dataplane.v1` Tonic services (`QueryService`, `ObjectService`, `WideColumnService`, `DocumentService`, `QueueService` backed by `pgmq.send`/`pgmq.read`/`pgmq.delete`, `StsService`) + `nest.dbproxy.v1.ConfigService` + `grpc.health.v1.Health` onto `nest-db-proxy`'s PQ-TLS Tonic server, alongside AWS HTTP adapters (`:9000` S3, `:8000` DynamoDB, `:8181` Iceberg/Athena, plus optional `:8001` SQS JSON behind `nest.sqs-compat`), MongoDB `:27017` `OP_MSG` → FerretDB v2 router, and Arrow Flight SQL `:32010` (`frontdoor.rs`).
- [ ] **Step 2:** Point `hub-api` (`apps/api`) `/api/v1/tenants/{tenant_id}/objects/*` and `/api/v1/tenants/{tenant_id}/query` control endpoints to mint short-lived `StsService` presigned URLs / `307 Temporary Redirect` handles to `nest-db-proxy`, closing Track A §3.3.
- [ ] **Step 3 (Clean Go Retirement):** Verify `PARITY.tsv` maps `100%` of Go tests from `services/db-proxy/` (`118/118` mapped, `0` unmapped), then delete `services/db-proxy/` (and `services/iceberg-catalog/`) completely and update workspace `Makefile` / CI targets.

#### Task 30: Statutory GDPR/DSAR `erasure-engine` Hooks Across All New Engines (`grc-auditor` G2)

**Files:** Create `proto/nest/dataplane/v1/erasure.proto` (internal SPIFFE-mTLS `ErasureTargetService`); Modify `crates/nest-pg-slice`, `crates/nest-widecolumn`, `crates/nest-lake-query`, and `services/erasure-engine` (or Python C3 `erasure-engine` module).

- [ ] **Step 1:** Implement real, fail-loud-verified statutory subject erasure across every new substrate—**explicitly un-gated across Free, Professional, and Enterprise tiers** (`critical-rules.md` Statutory rights are never tier-gated):
  - `PostgresPool` (`postgres`, `vector`, `queue`) & `FerretDB` (`pg_documentdb`): parameterized subject row deletion + BSON `documentdb_api.delete` + `pgmq` subject message purge + `ValkeyQueryCacheStore` tenant flush;
  - `SlateDB` (`widecolumn`): subject key range tombstone batch + immediate `db.compact()` major compaction + superseded SST deletion in `nest-objects` (and O(1) SkausWatch tenant KEK destruction on full-tenant erasure);
  - `Iceberg` (`lakehouse/iceberg`): commits Iceberg v2 equality-delete Parquet file via `iceberg-rust`, runs `expire_snapshots` + orphan data-file removal in `nest-objects`, and invalidates `CiphertextNvmeCache`.
- [ ] **Step 2:** Write regression tests verifying `deleted_count >= 1` across Postgres, FerretDB, `pgmq`, `SlateDB`, and Iceberg for a Free-tier tenant, and confirming subsequent DuckDB/SlateDB/Mongo/cached-SQL queries return `0` matching subject records.

#### Task 31: Cluster Security Hardening (Tetragon / Cilium / PSA), License `NOTICE` Audit, Flag-On Real-Path E2E & OTel 3-Signal Gate

**Files:** Create `k8s/helm/nest-db-proxy/templates/{ciliumnetworkpolicy.yaml,tracingpolicy.yaml}`, `scripts/smoke-unified-dataplane-telemetry.sh`, `tests/e2e/test_unified_dataplane_flag_on.py`.

- [ ] **Step 1 (Kubernetes Security Baseline — `harden-k8s-workload`):**
  - Ship Pod Security Admission `restricted` labels, `readOnlyRootFilesystem: true`, `runAsNonRoot: true`, `allowPrivilegeEscalation: false`, `drop: ["ALL"]` (with explicit documented `add: ["IPC_LOCK"]` + `64 MiB` `RLIMIT_MEMLOCK` solely on `nest-objects` / `nest-db-proxy` for PQC key `mlock`).
  - Ship default-deny `CiliumNetworkPolicy` locking `radosgw` strictly to `127.0.0.1` / `nest-objects` SPIFFE identity and scoping egress of `nest-lake-query` DuckDB workers strictly to `nest-db-proxy`, `DataPool(postgres)`, and `otel-collector`.
  - Ship enforced Tetragon `TracingPolicy` (`PostQuit` / `Sigkill` on unallowlisted `execve`) allowlisting exclusively the static Rust entrypoint binary in each data-plane pod.
- [ ] **Step 2 (Supply-Chain & Advisory License Gate):**
  - Run `make check-cleanroom`, `cargo deny check`, `trivy` (`<= v0.69.3`), `hadolint`, `checkov`, `gitleaks`, and verify `/usr/share/licenses/*/NOTICE` exists and is non-empty inside every built container image. Prepare advisory `review-oss-licenses` summary flagging the 2 separate-container copyleft images (Ceph RGW/OSD, MariaDB) for counsel sign-off prior to prod release.
- [ ] **Step 3 (Flag-On Real-Path E2E & OTel 3-Signal Blocking Gate — `enforcing-no-stubs` & `testing-app`):**
  - Execute `tests/e2e/test_unified_dataplane_flag_on.py` on a clean kind/MicroK8s cluster (`delete cluster first` per `testing.md`) with all 6 PostHog flags (`nest.datapool`, `nest.rds-proxy-multiplex`, `nest.objects-pqc`, `nest.ferretdb-v2`, `nest.lake-athena`, `nest.widecolumn`) explicitly toggled **ON**, exercising real round-trip writes and reads across every ingress surface (`QueryService`, `ObjectService` `STANDARD` + `ARCHIVE`, `WideColumnService` + DynamoDB JSON, `DocumentService` + `:27017` `OP_MSG`, `QueueService` `pgmq`, `StsService`, PG `:5432` RDS Proxy multiplex + AST SQL RBAC + Red/Green flip + Valkey query cache + failover hold, and `<100 GiB` DuckDB Parquet query).
  - Run `scripts/smoke-unified-dataplane-telemetry.sh` (`set -euo pipefail`) against a local OTLP test sink asserting and printing exact non-zero counts (`0 = FAIL`):
    - OTel log records received `>= 1` (using `tracing`, zero `println!` in service source);
    - OTel metric data points received `>= 1` (explicitly asserting presence of latency histograms, `nest_dbproxy_pinned_sessions_total`, `nest_dbproxy_rbac_denies_total`, `nest_dbproxy_qcache_hits_total`, and `nest_lake_bytes_scanned_total`);
    - OTel distributed trace spans received `>= 1`;
    - Workspace test coverage `cargo llvm-cov --workspace --branch` `>= 90.0%` lines and branches.

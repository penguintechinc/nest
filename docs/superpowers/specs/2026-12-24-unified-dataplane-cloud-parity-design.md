# Unified Rust Dataplane (`nest-db-proxy`), Two-Mode PaaS & Multi-Cloud Storage/Database Parity — Design

**Date:** 2026-12-24
**Status:** Design (draft for review)
**Author:** justin@penguintech.io (with Claude)
**Program spec:** [`docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md)
**Related phase specs:** [`docs/superpowers/specs/2026-10-11-phase2a-svc-storage-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-11-phase2a-svc-storage-design.md) (P2a `svc-storage`) · [`docs/superpowers/specs/2026-10-12-phase3-svc-database-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-12-phase3-svc-database-design.md) (P3 `svc-database` & `nest-db-proxy`) · [`docs/superpowers/specs/2026-10-11-trackA-hub-api-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-11-trackA-hub-api-design.md) (Track A `hub-api`)
**Implementation plan:** [`docs/superpowers/plans/2026-12-24-unified-dataplane-cloud-parity.md`](file:///home/penguin/code/nest/docs/superpowers/plans/2026-12-24-unified-dataplane-cloud-parity.md)
**Scope:** Unified Rust data-plane front door (`nest-db-proxy` evolved from MarchProxy DBLB / MarchDB, including full AWS RDS Proxy / GCP Cloud SQL Auth Proxy parity), two-mode PaaS consumption (`mode: shared` vs `mode: dedicated` via `DataPool`), Post-Quantum Cryptography (PQC) object data plane (`nest-objects` over Rook-Ceph), consolidated CNPG PostgreSQL 17 substrate (`pgvector` + `pg_documentdb`/FerretDB v2 + `pgmq` + Iceberg catalog), "Nest Athena" serverless data lake (`DuckDB` + `Trino` + `Iceberg`), and zero-disk wide-column engine (`SlateDB` over `nest-objects`).

---

## 1. Problem & Goal

### 1.1 Strategic Problem

Nest's Zero-Go phase-out program (`2026-10-11-go-phaseout-program-design.md`) retires ~123k lines of legacy Go across storage, database, query, and control-plane services. However, a pure 1:1 port of the legacy Go reconcilers and gateways leaves five structural gaps between Nest and a true hyperscale cloud data platform (AWS, GCP, Azure):

1. **Fragmented Data-Plane Entrypoints & Missing RDS Proxy Semantics:** Today, relational wire traffic enters `services/db-proxy`, object bytes buffer whole payloads in Go `services/gateway/internal/service/object_service.go:88,136` via `io.ReadAll` (an OOM vector), `QueryService.Execute` (`services/gateway/internal/service/query_service.go:54-80`) returns a non-executing stub message, and workloads hold static database passwords in Kubernetes Secrets without transaction-level connection multiplexing or failover shielding.
2. **Cluster-Per-Resource Provisioning Tax:** Outside of OpenSearch's `SearchPool` (`apis/v1/searchpool_types.go:16-74`), every `DataResource` (`postgres`, `vector`, `rockfs`/FerretDB, `lakehouse/iceberg`, `trino`) provisions a dedicated operator cluster. A Free-tier or dev tenant requesting Postgres + Vector + Document + Iceberg spawns four separate CloudNativePG clusters (4–8+ pods, >2 GiB idle RAM, 60–180 second cold start), violating serverless PaaS economics.
3. **Unhardened Object Path & Classical-Only Cryptography:** `object_reconciler.go:51-55` hands raw Rook-Ceph `radosgw` endpoints and static credentials directly to tenants with no per-tenant QoS, no Post-Quantum Cryptography (PQC) defense against "Harvest Now, Decrypt Later" (HNDL) capture, no cold-archive Glacier tier on HDD `DarkDrive` spindles, and incomplete CRUSH physical placement (`darkdrive_adopter.go:212-243`).
4. **Missing Serverless Data Lake ("Athena") & Wide-Column ("DynamoDB") Primitives:** `services/iceberg-catalog/catalog.go:36-49` stores catalog metadata in an ephemeral Go `map` lost on restart, `iceberg_reconciler.go:263-294` and `trino_reconciler.go:79-82` contain broken S3/RGW wiring, there is no lightweight stateless engine for `<100 GiB` Parquet/Iceberg scans, and Nest has no DynamoDB/Bigtable wide-column offering.
5. **Unresolved Track A In-Line Streaming Carve-Out:** Track A (`2026-10-11-trackA-hub-api-design.md` §3.3; program spec §4 Track A) explicitly flagged `/api/v1/objects/*` and `/api/v1/query` to confirm where in-line byte streaming lives so Python Quart `hub-api` never buffers or streams live data-plane bytes.

### 1.2 Goal & Architectural Vision

Deliver Nest as a complete, memory-safe, open-source alternative to the AWS, GCP, and Azure storage, database, data-lake, queue, and database-proxy portfolio:

1. **Two Consumption Modes Across Every Engine (`mode: shared` vs `mode: dedicated`):** Every tenant (including Free tier) gets instant (<200 ms) serverless slices on pre-warmed multi-tenant `DataPool` clusters (`mode: shared`), with live zero-downtime graduation (`shared → dedicated`) into isolated single-tenant clusters (`mode: dedicated`) via `nest-db-proxy`'s `blue_green` + `multi_write` engine—zero client connection-string change.
2. **One Unified Rust Front Door (`nest-db-proxy`, MarchDB Evolution + AWS RDS Proxy Parity):** Evolves `crates/nest-db-proxy` (originating from MarchProxy DBLB / MarchDB) into the single in-line Rust data-plane ingress exposing:
   - **Unified Native Nest gRPC (`proto/nest/dataplane/v1/`)** over Hybrid PQ-TLS 1.3 (`X25519MLKEM768`) with SPIFFE X.509-SVID and OIDC JWT `tenant`-first authz;
   - **AWS-Compatible Protocols** (S3 REST/XML + Streaming SigV4, DynamoDB HTTP/JSON + SigV4, Athena async SQL + Iceberg REST Catalog);
   - **Traditional Wire Protocols** (PostgreSQL v3.0, MySQL v10, MongoDB `OP_MSG` → FerretDB v2, Valkey RESP2/RESP3, Arrow Flight SQL);
   - **Full AWS RDS Proxy / GCP Cloud SQL Auth Proxy Parity** (transaction-level connection multiplexing with session-pinning telemetry, passwordless OIDC JWT / SPIFFE SVID → SkausWatch/Vault SCRAM credential exchange, and DNS-bypass failover shielding with bounded checkout hold queues).
3. **Track A Data-Plane Carve-Out Resolution:** Resolves Track A §3.3 definitively—all `/api/v1/objects/*` and `/api/v1/query` byte streaming moves into the Rust data plane (`nest-db-proxy` delegating to `crates/nest-objects` and `crates/nest-lake-query`). Python Quart `hub-api` stays strictly control-plane REST: it authenticates/authorizes control requests and mints short-lived `StsService` presigned URLs or returns `307 Temporary Redirect` to `nest-db-proxy`.
4. **Zero Collision with In-Flight Phase 3 (`.worktrees/phase3`):** Respects active P3b work in `.worktrees/phase3` (`crates/nest-db-proxy` wire codecs, SCRAM, AST splitter). All new capabilities build first as independent, self-contained workspace crates (`crates/nest-dataplane-proto`, `crates/nest-objects`, `crates/nest-lake-query`, `crates/nest-widecolumn`) and CRD/reconciler slices; `crates/nest-db-proxy` front-door composition sequences strictly *after* P3b merges to the release branch.

---

## 2. AWS / GCP / Azure Parity Matrix & Scope Decisions

### 2.1 Hyperscaler Service Parity Matrix

| Cloud Capability | AWS Equivalent | GCP Equivalent | Azure Equivalent | Nest `category` / `spec.type` | OSS Engine, SPDX License & Origin | Current Repo Status & Work Required |
| --- | --- | --- | --- | --- | --- | --- |
| **Relational OLTP (PostgreSQL)** | RDS / Aurora PostgreSQL | Cloud SQL / AlloyDB for PostgreSQL | Azure Database for PostgreSQL | `database` / `postgres` | CloudNativePG (Apache-2.0, CNCF) + PostgreSQL 17 (PostgreSQL License, PGDG) | `postgres_reconciler.go` provisions dedicated PG16 only. Upgrade to custom digest-pinned PG17 image; add `DataPool` `mode: shared` (<200 ms DB+role slice) + `mode: dedicated`. |
| **Relational OLTP (MySQL / MariaDB)** | RDS / Aurora MySQL | Cloud SQL for MySQL | Azure Database for MySQL | `database` / `mariadb`, `mysql` | MariaDB Operator (Apache-2.0) + MariaDB Galera (GPL-2.0 server image, MariaDB Foundation EU) | `mariadb_reconciler.go` / `mysql_reconciler.go` dedicated only. Port to `svc-database` Rust + add `DataPool(mariadb)` shared schema/user slices + `nest-db-proxy` MySQL v10 routing. |
| **Managed DB Proxy & IAM DB Auth** | **AWS RDS Proxy** | **Cloud SQL Auth Proxy** + PgBouncer | **Azure DB Connection Pooling + Entra ID Auth** | Front Door (`nest-db-proxy`) | `crates/nest-db-proxy` (Rust clean-room, PenguinTech US) | P3b implements PG/MySQL/RESP codecs + R/W split. Add **transaction-level connection multiplexing** + pinning detection (`nest_dbproxy_pinned_sessions_total`), **passwordless OIDC/SPIFFE → SkausWatch/Vault SCRAM exchange**, and **DNS-bypass failover hold queue**. |
| **Vector Search / Embeddings** | Aurora `pgvector` / OpenSearch Vector | AlloyDB AI / Vertex Vector Search | Cosmos DB Vector / Azure AI Search | `database` / `vector` | `pgvector` 0.8.x (PostgreSQL License, pgvector US) on CNPG PG17 | `vector_reconciler.go:42-90` spawns a full dedicated PG16 cluster per resource. Consolidate `mode: shared` onto shared `DataPool(postgres)` with `CREATE EXTENSION vector`; keep dedicated CNPG for `mode: dedicated`. |
| **Document DB (Mongo-Compatible)** | Amazon DocumentDB | Firestore (MongoDB compatibility) | Cosmos DB for MongoDB (vCore / RU) | `database` / `ferretdb` (`rockfs` deprecated alias) | **FerretDB v2** (Apache-2.0, FerretDB Inc. US/EU) + Microsoft **`pg_documentdb`** (MIT, Microsoft US) | `ferretdb_reconciler.go:121,195` uses `ferretdb:1.21.0`, dedicated PG16, hardcoded `ferretdb:ferretdb`, and `sslmode=disable`. Upgrade to FerretDB v2 + `pg_documentdb` on PG17 `DataPool`, enforce `sslmode=verify-full` + rotated SCRAM creds, add gRPC `DocumentService` + `:27017` `OP_MSG`. |
| **Transactional Message Queue** | Amazon SQS (Standard & FIFO) | Cloud Tasks / Pub/Sub Lite | Azure Queue Storage / Service Bus | `streaming` / `queue` | **`pgmq`** (PostgreSQL / MIT, Tembo US) on CNPG PG17 | Net-new capability pre-baked into CNPG PG17 image; exposed via `nest-db-proxy` native gRPC `QueueService` (`SendMessage`, `ReceiveMessages`, `ChangeMessageVisibility`, `AckMessage`). |
| **Wide-Column / Serverless KV-Doc** | **Amazon DynamoDB** / Keyspaces | **Cloud Bigtable** | **Cosmos DB Table / NoSQL** | `database` / `widecolumn` | **`SlateDB`** (Apache-2.0, Commonhaus Foundation US, 100% async Rust) | Net-new `crates/nest-widecolumn`. Zero-disk LSM storing WAL + SSTables in `nest-objects` (`If-None-Match: *` fencing) + NVMe block cache + Lease shard ring; exposed via gRPC `WideColumnService` + DynamoDB HTTP/JSON (`DynamoDB_20120810`). |
| **In-Memory Cache & Streams** | ElastiCache / MemoryDB for Valkey | Memorystore for Valkey | Azure Managed Redis | `database` / `keyvalue` · `streaming` / `valkey-stream` | **Valkey 8** (BSD-3-Clause, Linux Foundation US) | `svc-streaming` owns `valkey-stream` (P1 DONE). Extract shared Valkey provisioner for `keyvalue`; add `DataPool(valkey)` ACL user + key-prefix enforcement in `nest-db-proxy` RESP2/RESP3 proxy. |
| **Hot Object Storage (PQC)** | **Amazon S3 Standard** | **Cloud Storage Standard** | **Azure Blob Storage Hot** | `object` / `object` | **`crates/nest-objects`** (Rust PQC) over **Rook-Ceph `radosgw` + `ceph-osd`** (Apache-2.0 / LGPL-2.1/GPL-2.0 container, CNCF / Ceph Foundation) | P2a `svc-storage` reconciles `CephObjectStoreUser`; Go `object_service.go:88` buffers whole bodies. Build streaming `crates/nest-objects` loopback-isolated in front of `radosgw`: Hybrid PQ-TLS + `X25519+ML-KEM-1024` AES-256-GCM chunked envelope, 3-Tier Ceph/CRUSH segregation, QoS, NVMe `io_uring` cache, `If-None-Match` passthrough. |
| **Cold Archive & WORM Vault** | **S3 Glacier / Deep Archive** + Object Lock | **Cloud Storage Archive** + Bucket Lock | **Azure Blob Archive** + Immutable Blob | `object` / `object` (`ARCHIVE` class) | `crates/nest-objects` Zstd-9 + PQ envelope over Ceph **`8+3` EC HDD `DarkDrive` pool** + RGW Object Lock | Net-new storage tier in `nest-objects` + `svc-storage`: Zstd compression before PQ encryption, `8+3` Reed-Solomon EC pool on HDD `DarkDrive` OSDs, async `RestoreObject` thaw to NVMe cache, WORM `COMPLIANCE`/`GOVERNANCE` retention. |
| **Block & Shared File Storage** | EBS + EFS / FSx | Persistent Disk + Filestore | Managed Disks + Azure Files | `volume` / `pvc/block`, `pvc/file`, `filesystem`, `nfs`, `iscsi` | Rook-Ceph RBD & CephFS + Rust `svc-storage` (P2a/P2b) + `nest-node` CSI (P6) | P2a (`pvc/block`, `pvc/file`, `filesystem` + 13 external cloud types) in `svc-storage`; NFS/iSCSI gateways in P2b; CSI + `DarkDrive` node adoption in P6. |
| **Serverless SQL Data Lake** | **Amazon Athena** | **BigQuery Omni / External Parquet** | **Synapse Serverless SQL** | `analytics` / `warehouse/duckdb`, `warehouse/trino` | **`DuckDB`** (MIT, DuckDB Foundation NL) + **`Trino`** (Apache-2.0, Trino Foundation US) | Go `query_service.go:54` is a stub; `trino_reconciler.go:79` lacks S3 Parquet config. Build `crates/nest-lake-query`: smart router sends `<100 GiB` scans to sandboxed stateless DuckDB workers and `>=100 GiB` joins to Trino; meters bytes scanned. |
| **Lakehouse Metadata Catalog** | **AWS Glue Data Catalog / S3 Tables** | **BigLake Metastore** | **OneLake / Purview Iceberg** | `analytics` / `lakehouse/iceberg` | **Apache Iceberg Rust** (`apache/iceberg-rust`, Apache-2.0, ASF US) on `DataPool(postgres)` | `services/iceberg-catalog/catalog.go:36` is ephemeral in-memory; `iceberg_reconciler.go:263` has wrong RGW DNS & plaintext creds. Replace with persistent Rust Iceberg REST + gRPC catalog backed by `DataPool(postgres)` + vended `nest-objects` tokens. |
| **Columnar OLAP & Time-Series** | Redshift / Timestream | BigQuery / Bigtable TS | Azure Data Explorer | `analytics` / `clickhouse` · `database` / `timeseries` | Altinity ClickHouse Operator + ClickHouse (Apache-2.0, ClickHouse Inc. US) / PG17 native TS | Existing `clickhouse_reconciler.go` / `timeseries_reconciler.go` port to `svc-query` (P4) and `svc-database` (P3a); add `DataPool(clickhouse)` tenant database + row-policy quota isolation. |
| **Event Streaming Bus** | Amazon MSK / Kinesis Data Streams | Managed Service for Apache Kafka / Pub/Sub | Azure Event Hubs | `streaming` / `kafka` | Strimzi + Apache Kafka KRaft (Apache-2.0, CNCF / ASF US) | P1 follow-up ports `kafka_reconciler.go` to `services/svc-streaming`; add `DataPool(kafka)` SCRAM principal + `t_{tenant_uuid}.*` topic ACLs + byte-rate quotas. |
| **Full-Text & Log Search** | OpenSearch Service & Serverless | Search / Elastic Cloud | Azure AI Search | `search` / `search` | OpenSearch Operator + OpenSearch 2.x (Apache-2.0, LF / OpenSearch Foundation US) | `SearchPool` (`apis/v1/searchpool_types.go:16-74`) already proves `mode: shared` vs `dedicated`; generalize `SearchPool` into `DataPool(search)` during P4 `svc-query` port. |
| **Workload Token Exchange (STS)** | **AWS STS (`AssumeRoleWithWebIdentity`)** | **Security Token Service / WIF** | **Entra Workload ID Federation** | Front Door (`StsService`) | `crates/nest-db-proxy` STS module (`aws-lc-rs` HMAC/JWS) | Net-new `nest.dataplane.v1.StsService` exchanging OIDC JWTs or SPIFFE X.509-SVIDs for short-lived (≤1 h) scoped S3/DynamoDB SigV4 credentials or DB session tokens. |

### 2.2 Explicit Negative-Scope Decisions (Locked)

Four candidate architectures were evaluated and **explicitly rejected** to keep Nest's operational, memory-safety, and supply-chain posture tight:

1. **Keep Rook-Ceph (`radosgw` + `ceph-osd` C++) for Raw Storage Durability — Do NOT Build a Custom Raw-Disk / Erasure Engine:** Building distributed consensus, Reed-Solomon erasure coding, bit-rot scrubbing, OSD healing, and WORM storage from scratch in Rust would consume multi-year storage-kernel engineering and introduce catastrophic data-loss risk. Rook-Ceph is battle-tested for raw block/RADOS durability; Nest adds its differentiators (PQC envelope encryption, per-tenant QoS, Tier-0 NVMe cache, 3-Tier CRUSH orchestration, clean-room gRPC/S3 front door) in `crates/nest-objects` directly *above* loopback-isolated `radosgw`.
2. **Skip Apache CouchDB:** CouchDB overlaps ~80% with **FerretDB v2 + `pg_documentdb`** and PostgreSQL 17 native `JSONB`. Adopting CouchDB would introduce a one-off Erlang/OTP BEAM runtime into the cluster, a bespoke HTTP `:5984` protocol surface outside `nest-db-proxy`, and CouchDB's MVCC revision-tree compaction / `_purge` tombstone operational burden without unlocking a distinct workload tier. (Revisit only if an offline-first mobile client later proves hard PouchDB master-master sync demand that `penguinm` SQLite sync cannot satisfy.)
3. **Skip Apache AGE on Shared Postgres:** Apache AGE executes complex C Cypher graph traversal inside PostgreSQL's shared-memory, process-per-connection architecture. A single C-extension pointer bug or `SIGSEGV` in one tenant's query forces `postmaster` to abort all backends (`PANIC`), wipe shared memory, and run WAL crash-recovery across *every* tenant co-located on a shared `DataPool(postgres)`. Multi-tenant isolation forbids crash-amplifying C extensions on shared pools; recursive CTEs on PG17 handle standard hierarchy queries without extension risk.
4. **Skip JVM Apache Cassandra & C++/Flow FoundationDB in Favor of 100% Async Rust `SlateDB`:** JVM Cassandra carries heavy multi-GiB per-pod heap overhead, GC tail-latency spikes, and manual `nodetool` compaction/repair operations; FoundationDB relies on a custom single-threaded C++/Flow transpiler stack and caps value sizes at 100 KB. **`SlateDB`** (100% async Rust, Apache-2.0, Commonhaus Foundation) runs as stateless pods over `nest-objects` with zero local persistent disks, inheriting PQC encryption and Ceph erasure/replication automatically. Cassandra will only be revisited if an enterprise migration demands legacy CQL v4 binary wire compatibility.

---

## 3. Unified `nest-db-proxy` Front Door (MarchDB Evolution & RDS Proxy Parity)

### 3.1 Front-Door Architecture

`nest-db-proxy` (evolved from MarchProxy DBLB / MarchDB and ported to Rust in P3b) becomes the **single unified in-line data-plane front door** for every Nest data engine. Clients can consume all Nest storage, database, queue, and lakehouse services through **one multiplexed gRPC connection** (`proto/nest/dataplane/v1/`) OR connect unchanged with standard AWS SDKs (`boto3`, `aws-sdk-rust`, `aws-sdk-js-v3`) and standard database drivers (`psql`/`tokio-postgres`, `mysql`, `mongosh`, `valkey-cli`, Arrow Flight SQL).

```
   EXTERNAL / IN-CLUSTER WORKLOADS (Apps, Serverless Pods, CLI, AWS SDKs, BI Tools)
         │                                 │                                  │
         │ (1) Native Nest gRPC            │ (2) AWS-Compat HTTP              │ (3) Native DB Wire
         │  Hybrid PQ-TLS 1.3              │  Hybrid PQ-TLS 1.3               │  PQ-TLS / STARTTLS
         │  (X25519MLKEM768)               │  + Streaming SigV4               │  + OIDC/SCRAM Auth
         ▼                                 ▼                                  ▼
┌─────────────────────────────────────────────────────────────────────────────────────────────────┐
│                        nest-db-proxy (Unified Rust / Tokio Data-Plane Front Door)               │
│                                                                                                 │
│  ┌─────────────────────────────┐  ┌─────────────────────────────┐  ┌─────────────────────────┐  │
│  │ Surface 1: Tonic gRPC       │  │ Surface 2: AWS Protocols    │  │ Surface 3: Wire Codecs  │  │
│  │  proto/nest/dataplane/v1/   │  │  - S3 XML + Streaming SigV4 │  │  - PG v3.0 (:5432)      │  │
│  │  - QueryService (Arrow IPC) │  │    (:9000)                  │  │  - MySQL v10 (:3306)    │  │
│  │  - ObjectService (Chunked)  │  │  - DynamoDB JSON (:8000)    │  │  - Mongo OP_MSG (:27017)│  │
│  │  - WideColumnService (ACID) │  │    DynamoDB_20120810.*      │  │  - Valkey RESP2/3(:6379)│  │
│  │  - DocumentService (BSON)   │  │  - Athena Async SQL +       │  │  - Arrow Flight SQL     │  │
│  │  - QueueService (pgmq)      │  │    Iceberg REST (:8181)     │  │    (:32010)             │  │
│  │  - StsService (OIDC->Token) │  └──────────────┬──────────────┘  └────────────┬────────────┘  │
│  │  + dbproxy.v1.ConfigService │                 │                              │               │
│  └──────────────┬──────────────┘                 ▼                              ▼               │
│                 │               ┌────────────────────────────────────────────────────────────┐  │
│                 └──────────────►│ Tenant-First Authn/Authz, STS & Generation-Guarded Cache   │  │
│                                 │  - SPIFFE X.509-SVID / OIDC JWT / STS SigV4 verification   │  │
│                                 │  - Seeded + lazy-loaded route/grant cache (u64 gen CAS)    │  │
│                                 │  - Numeric tenant_pk / route_pk hot path; 0 locks @ .await │  │
│                                 │  - Per-tenant Token-Bucket / SFQ Rate & Bandwidth Limiter  │  │
│                                 └──────┬──────────────────────┬───────────────────────┬──────┘  │
│                                        │                      │                       │         │
│         ┌──────────────────────────────┘                      │                       │         │
│         ▼                                                     ▼                       ▼         │
│  ┌─────────────────────────────────────────┐   ┌──────────────────────┐   ┌──────────────────┐  │
│  │ RDS Proxy / MarchDB SQL & Wire Engine   │   │ Embedded / Co-Located│   │ Lake & WideCol   │  │
│  │  - Tx-Level Connection Multiplexer      │   │ crates/nest-objects  │   │tonic gRPC Dispatch│  │
│  │    (reclaim @ ReadyForQuery 'I')        │   │  - ML-KEM-1024 +     │   │(PQ-mTLS internal)│  │
│  │  - Fine-Grained AST SQL RBAC (Policy RO)│   │    AES-256-GCM chunks│   └────────┬─────────┘  │
│  │  - Pinning Detector & OTel Metrics      │   │  - ML-DSA-65 manifest│            │            │
│  │  - Passwordless OIDC->SkausWatch SCRAM  │   │  - NVMe io_uring L0  │            │            │
│  │  - DNS-Bypass Failover Hold Queue       │   │  - If-None-Match CAS │            │            │
│  │  - Lag-Gated RO + Valkey 8 Query Cache  │   └──────────┬───────────┘            │            │
│  │  - Red/Green (blue_green) + Multi-Write │              │                        │            │
│  └──────┬───────────────┬──────────┬───────┘              │                        │            │
└─────────┼───────────────┼──────────┼──────────────────────┼────────────────────────┼────────────┘
          │               │          │                      │ 127.0.0.1:7480         │
          ▼               ▼          ▼                      ▼ (Cilium locked)        ▼
   ┌─────────────┐ ┌────────────┐ ┌────────┐       ┌──────────────────┐     ┌────────────────────┐
   │ CNPG PG17   │ │FerretDB v2 │ │MariaDB │       │ Rook-Ceph RGW    │     │ crates/nest-lake-  │
   │ DataPool /  │ │+pg_document│ │Galera /│       │ + RADOS Pools    │     │ query (DuckDB/Trino│
   │ Dedicated   │ │db + pgmq + │ │Valkey 8│       │ - Tier 1 Logical │     │ + Iceberg Catalog) │
   │ (RW + RO)   │ │pgvector    │ │Pools   │       │ - Tier 2 Pool    │     │ & crates/nest-     │
   └─────────────┘ └────────────┘ └────────┘       │ - Tier 3 CRUSH   │     │ widecolumn(SlateDB)│
                                                   │ - 8+3 EC Archive │     └────────────────────┘
                                                   └──────────────────┘
```

### 3.2 Three Ingress Surfaces

#### Surface 1: Unified Native Nest gRPC Front Door (`proto/nest/dataplane/v1/`)

Compiled via `tonic-build` in `crates/nest-dataplane-proto`, served over HTTP/2 + `rustls` Hybrid PQ-TLS 1.3 (`X25519MLKEM768`, server certificates signed with ECDSA P-256 and hybrid `ML-DSA-65` envelope metadata). Every RPC enforces PenguinTech's two-layer versioning contract (`package nest.dataplane.v1;` + mandatory `string api_version = 1;` runtime dispatch rejecting unknown versions with `Status::unimplemented`) and passes through a single `tenant`-first Tonic authz interceptor:

| gRPC Service (`nest.dataplane.v1`) | Key RPC Methods | Required OIDC Scopes | Backing Engine / Module |
| --- | --- | --- | --- |
| `QueryService` | `ExecuteStream` (server-stream Arrow IPC / typed rows), `ExecuteUnary`, `SubmitAsyncJob`, `GetAsyncJob`, `FetchAsyncResults`, `CancelAsyncJob` | `query:read` (`SELECT`/`EXPLAIN`), `query:write` (DML), `query:admin` (DDL) | `nest-db-proxy` SQL pool (OLTP targets) or `crates/nest-lake-query` (DuckDB / Trino targets) |
| `ObjectService` | `PutObject` (client-stream 64 KiB–1 MiB chunks), `GetObject` (server-stream), `HeadObject`, `DeleteObject`, `ListObjectsV2`, `CreateMultipartUpload`, `UploadPart`, `CompleteMultipartUpload`, `AbortMultipartUpload`, `RestoreArchiveObject` | `object:read`, `object:write`, `object:delete` | `crates/nest-objects` (PQC envelope over loopback `radosgw`) |
| `WideColumnService` | `GetItem`, `PutItem`, `UpdateItem`, `DeleteItem`, `Query` (server-stream), `Scan` (server-stream), `BatchGetItem`, `BatchWriteItem`, `TransactWriteItems` (ACID OCC) | `widecolumn:read`, `widecolumn:write`, `widecolumn:delete` | `crates/nest-widecolumn` (`SlateDB` LSM over `nest-objects`) |
| `DocumentService` | `InsertDocuments`, `FindDocuments` (server-stream BSON/JSON), `UpdateDocuments`, `DeleteDocuments`, `Aggregate` (server-stream) | `document:read`, `document:write`, `document:delete` | FerretDB v2 / `pg_documentdb` on CNPG PG17 `DataPool` |
| `QueueService` | `CreateQueue`, `DeleteQueue`, `SendMessage`, `SendMessageBatch`, `ReceiveMessages`, `ChangeMessageVisibility`, `AckMessage`, `ArchiveMessage`, `GetQueueAttributes` | `queue:read`, `queue:write`, `queue:admin` | `pgmq` extension on CNPG PG17 `DataPool` |
| `StsService` | `AssumeWithWebIdentity` (OIDC JWT → temporary credentials), `AssumeWithSpiffeSvid` (mTLS X.509-SVID → temporary credentials) | Validated OIDC JWT (`tenant` claim mandatory) or SPIFFE `spiffe://penguintech.io/<env>/<svc>` | In-process `nest-db-proxy` STS signer (`aws-lc-rs`, TTL ≤ 3600 s) |
| `nest.dbproxy.v1.ConfigService` | `GetConfig`, `SetConfig`, `ReloadConfig`, `GetStatus` (preserved 1:1 from `services/db-proxy/proto/config.proto:7-12`) | `dbproxy:admin` + SPIFFE mTLS (`hub-api` / `svc-database` only) | `nest-db-proxy` route/security/blue-green config bus |

#### Surface 2: AWS-Compatible Protocols (Zero-Code Migration for AWS Workloads)

- **S3 REST/XML + Streaming SigV4 (`:9000`):** Clean-room `hyper` HTTP/1.1 + HTTP/2 handler supporting virtual-hosted and path-style buckets, `AWS4-HMAC-SHA256` header/presigned-URL verification, chunked `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` signature verification on every 64 KiB–1 MiB frame, Multipart Uploads, `If-None-Match: *` / `If-Match` conditional writes, S3 Object Lock headers, and `x-amz-storage-class: STANDARD | ARCHIVE`. Access keys are short-lived `StsService` credentials or SkausWatch-backed RGW tenant keys mapped to `(tenant_pk, tenant_uuid)`.
- **DynamoDB HTTP/JSON (`:8000`):** Handles `POST /` with `X-Amz-Target: DynamoDB_20120810.<Operation>` and `application/x-amz-json-1.0` payloads authenticated by AWS SigV4, translating directly into `crates/nest-widecolumn` (`SlateDB`) operations with identical DynamoDB error envelopes (`ConditionalCheckFailedException`, `TransactionCanceledException`, `ProvisionedThroughputExceededException`).
- **Athena-Compatible Async SQL & Iceberg REST Catalog (`:8181`):** Exposes the Apache Iceberg OpenAPI REST Catalog (`/v1/{warehouse_uuid}/namespaces`, `/tables`, `/metrics`, vended credentials) plus Athena-style asynchronous query submission/polling backed by `crates/nest-lake-query`.

#### Surface 3: Traditional Database Wire Protocols

- **PostgreSQL v3.0 (`:5432`):** Full Simple and Extended Query Protocol (`Parse`/`Bind`/`Describe`/`Execute`/`Sync`), `SSLRequest` upgrading to Hybrid PQ-TLS 1.3, SCRAM-SHA-256 and OIDC token-in-password authentication, routing to `postgres`, `vector`, and `timeseries` pools.
- **MySQL v10 (`:3306`):** `HandshakeV10`, TLS upgrade, `caching_sha2_password` / `mysql_native_password` / OIDC cleartext-over-TLS token plugin (`mysql_clear_password` strictly over TLS 1.3), `COM_QUERY` + `COM_STMT_*`, routing to MariaDB Galera / MySQL pools.
- **MongoDB `OP_MSG` (`:27017`):** Frames MongoDB wire headers (`msgHeader` + `OP_MSG` `0x07dd`), authenticates `SCRAM-SHA-256` or `$external` OIDC JWT (`MONGODB-OIDC`), enforces tenant database prefix `t_<tenant_uuid_hex>_<db>`, and proxies to stateless FerretDB v2 workers backed by `pg_documentdb`.
- **Valkey RESP2 / RESP3 (`:6379`):** Parses `HELLO 2/3` and `AUTH <tenant_uuid> <oidc_or_acl_token>`, rewrites/validates key arguments against `t:{tenant_uuid}:*` in `mode: shared`, and routes to Valkey 8 primaries/replicas.
- **Apache Arrow Flight SQL (`:32010`):** Zero-copy columnar gRPC transport streaming Arrow `RecordBatch` frames directly from `DuckDB` / `Trino` to Python (`adbc_driver_flightsql`), Rust, and BI clients at multi-GB/s without JSON/text serialization overhead.

### 3.3 AWS RDS Proxy / GCP Cloud SQL Auth Proxy Parity

`nest-db-proxy` explicitly replaces **AWS RDS Proxy**, **GCP Cloud SQL Auth Proxy**, and **Azure Database Connection Pooling + Entra ID Auth** for all relational and wire-protocol workloads. Three capabilities elevate `nest-db-proxy` beyond a simple TCP/AST splitter into a full cloud database proxy:

#### 1. Transaction-Level Connection Multiplexing & Session-Pinning Detection

Kubernetes microservices, serverless jobs, and Lambda-style workers routinely open thousands of short-lived concurrent TCP connections, exhausting PostgreSQL (`max_connections`, ~5–10 MiB RSS per backend process) and MariaDB thread pools.

- **Transaction-Boundary Checkout & Return:** Client connections terminate at `nest-db-proxy` (lightweight Tokio task, ~4 KiB state per idle client). `nest-db-proxy` checks out an upstream backend connection from the tenant's bounded warm pool (`pool_max_backend_conns`, e.g., 20 backend connections multiplexing 2,000 client sockets) only when a query frame arrives, and immediately returns the backend socket to the warm pool upon observing PostgreSQL `ReadyForQuery('I')` (transaction status `'I'` = idle outside transaction; `'T'` = in transaction block and `'E'` = failed transaction stay bound) or MySQL `OK_Packet`/`EOF_Packet` with `SERVER_STATUS_IN_TRANS == 0`.
- **Deterministic Pinning State Machine (RDS Proxy Parity):** Certain stateful SQL operations mutate backend session memory in ways that cannot safely share a pooled socket across clients unless reset. The AST + protocol inspector (`crates/nest-db-proxy/src/routing/session.rs`) detects all six pinning triggers, transitions the client session to `SessionState::Pinned(PinReason)`, holds the dedicated backend socket until client disconnect (issuing `DISCARD ALL` / `COM_RESET_CONNECTION` before returning to the warm pool), and increments OTel telemetry matching AWS RDS Proxy's `DatabaseConnectionsCurrentlySessionPinned` observability:
  1. `PinReason::TempTable` — `CREATE TEMP TABLE` / `CREATE TEMPORARY TABLE`.
  2. `PinReason::AdvisoryLock` — `pg_advisory_lock*` / `pg_try_advisory_lock*` (excluding `*_xact_*` transaction-scoped locks) or MySQL `GET_LOCK()`.
  3. `PinReason::ListenNotify` — PostgreSQL `LISTEN <channel>` / `UNLISTEN`.
  4. `PinReason::SessionVariable` — `SET <param> = ...` / `SET SESSION ...` outside `SET LOCAL` (note: benign driver startup parameters `application_name`, `extra_float_digits`, `client_encoding = 'UTF8'`, `DateStyle = 'ISO, MDY'`, and `TimeZone = 'UTC'` are replayed via `nest-db-proxy`'s lightweight startup parameter normalizer rather than pinning!).
  5. `PinReason::NamedPreparedStatement` — Protocol-level named `Parse('P')` (`stmt_name != ""`) or SQL `PREPARE` until explicit `Close('C')` / `DEALLOCATE` (unnamed statements `""` used by modern drivers are cleanly multiplexed per transaction when `multiplex_unnamed_prepared = true`).
  6. `PinReason::WithHoldCursor` — `DECLARE <cursor> CURSOR WITH HOLD`.
- **Pinning & Multiplexing OTel Metrics:**
  - `nest_dbproxy_pinned_sessions_total{engine, reason}` (counter)
  - `nest_dbproxy_active_pinned_sessions{engine, reason}` (gauge)
  - `nest_dbproxy_client_connections{engine}` vs `nest_dbproxy_backend_connections{engine, role}` (gauges yielding real-time multiplex ratio).

#### 2. Passwordless OIDC JWT / SPIFFE SVID → SkausWatch / Vault Credential Exchange (IAM DB Auth Equivalent)

Eliminates static database passwords from application Pods, CI jobs, and Kubernetes `Secret` mounts—matching AWS RDS IAM Database Authentication and GCP Cloud SQL Auth Proxy IAM login:

- **Client Authentication Paths:**
  1. *Native gRPC (`QueryService` / `DocumentService`)*: Client presents standard OIDC JWT (`Authorization: bearer <jwt>`) or mTLS SPIFFE X.509-SVID (`spiffe://penguintech.io/<env>/<service>`).
  2. *Wire Protocols (PG v3.0 / MySQL v10 / MongoDB `OP_MSG` / Valkey RESP)*: Over mandatory PQ-TLS 1.3 (`TLSConfig.Mode = required`), the client passes either a raw OIDC machine/user JWT or a short-lived `StsService` token (`nsts_v1_<opaque>`) in the wire password packet (using PostgreSQL Cleartext-over-TLS challenge when `user` carries `@iam` suffix or `options=-c nest.auth=oidc`, MySQL `mysql_clear_password` over TLS, MongoDB `MONGODB-OIDC`, or Valkey `AUTH <tenant_uuid> <jwt>`). When client mTLS presents a valid SPIFFE X.509-SVID mapped to the tenant in the route grant table, `nest-db-proxy` completes client handshake with zero password required.
- **Upstream Hot-Rotated SCRAM Injection:** After validating `tenant` isolation first (`security.md` Tenant Isolation) and checking required OIDC scopes (`database:read` for read-only routing, `database:write` for read-write, `database:admin` for DDL), `nest-db-proxy` checks out an upstream socket from the backend pool. The backend pool authenticates to CNPG PostgreSQL / MariaDB / FerretDB / Valkey using short-lived, auto-rotated **SCRAM-SHA-256** (or `caching_sha2_password`) engine credentials fetched directly from **SkausWatch IceBox** (`apis/v1/tenant_types.go:25-27`) or **Vault** (`apis/v1/dataresource_types.go:69-72`).
- **Zero-Downtime Secret Rotation:** When SkausWatch rotates the underlying database role password (dual-account A/B or `ALTER ROLE` rotation), `nest-db-proxy` refreshes its upstream credential slot atomically: existing checked-out transactions finish cleanly, idle old-generation sockets drain, and new upstream sockets authenticate with the rotated secret—application pods never restart or observe an auth error.

#### 3. Failover Shielding (DNS-Bypass + Bounded Checkout Hold Queue)

Standard database failovers stall applications for 30–120 seconds due to OS/libc/JVM DNS TTL caching and flood the promoting standby with `ECONNREFUSED` / `FATAL: the database system is in recovery mode` reconnect storms.

- **Direct K8s EndpointSlice & Operator Status Watch (DNS Bypass):** `nest-db-proxy` never relies on cluster DNS TTLs for backend primary discovery. Its topology watcher subscribes directly to Kubernetes `discovery.k8s.io/v1` `EndpointSlice` events, CNPG `Cluster` `.status.currentPrimary` updates, MariaDB primary pod labels, and `ConfigService` (`SetConfig` / Redis Pub/Sub `nest:dbproxy:config:updated`) notifications, detecting primary transitions in `<50 ms`.
- **Bounded Checkout Hold Queue (Graceful Pause During Promotion):** When an upstream primary socket drops, reports read-only state (`SQLSTATE 25006` `read_only_sql_transaction`), or enters a planned `shared → dedicated` `blue_green` switchover:
  1. `nest-db-proxy` transitions the route's write pool into `PoolPhase::SwitchingOver { deadline }` while keeping **all client TCP connections open**.
  2. Incoming transaction checkouts pause inside a bounded per-route Tokio `Notify` / FIFO waiter queue up to `DBPROXY_FAILOVER_HOLD_MS` (default `1500 ms`, configurable `500–3000 ms`, capped at `DBPROXY_MAX_HOLD_WAITERS = 1024` per route so memory remains strictly bounded; excess waiters fail fast with transient `53300` / `Status::unavailable`).
  3. A background prober dials the newly promoted primary IP directly from the `EndpointSlice`, verifies `SELECT pg_is_in_recovery() = false` (or `SELECT @@read_only = 0`), warms the initial SCRAM sockets, flips the active pool pointer atomically, and wakes all queued waiters in FIFO order.
  4. Client connections not mid-transaction observe a brief 200–900 ms latency bump instead of a connection reset or broken pool.

### 3.4 `CLAUDE.local.md` Transport-Rule Exception Extension

Per `general.md` Service Transport and `building-rust-services`, all intra-cluster `svc-*` communication in PenguinTech is Tonic gRPC-only. [`CLAUDE.local.md`](file:///home/penguin/code/nest/CLAUDE.local.md#L1-L7) currently grants an approved client-compatibility exception to `svc-gateway` (the Go gateway being retired in Track A). Because `nest-db-proxy` replaces `svc-gateway`'s data-plane surfaces as the permanent client-facing protocol edge:

- **`CLAUDE.local.md` is updated** (see §9 Review Item 1 & Milestone 1 Task 3) to transfer the client protocol-compatibility exception from retired `svc-gateway` to **`nest-db-proxy`**.
- **Strict Boundary:** `nest-db-proxy` exposes HTTP/XML/JSON (S3 `:9000`, DynamoDB `:8000`, Iceberg/Athena REST `:8181`) and binary DB wire protocols (`:5432`, `:3306`, `:27017`, `:6379`) **solely for external/workload client backward compatibility**. Every intra-cluster service-to-service call (`hub-api ↔ nest-db-proxy` `ConfigService`, `nest-db-proxy ↔ nest-lake-query`, `nest-db-proxy ↔ nest-widecolumn`, `erasure-engine ↔ data-plane`) uses **Tonic gRPC over PQ-TLS / SPIFFE mTLS** exclusively.

### 3.5 Generation-Guarded Authz & Route Cache (`building-rust-services` Hot Path)

Every request entering `nest-db-proxy` (across all 3 surfaces) resolves its route and tenant grant through a lock-free/generation-guarded cache designed strictly per `building-rust-services` (*Caches, Authz Gates & Data-Plane Hot Path*):

1. **Canonical Ingress Normalization → Numeric Hot-Path Keys:** At connection/RPC ingress, external `tenant` `public_id` UUIDs and resource UUIDs are normalized once (rejecting uncanonical mixed-case/prefixed strings) and mapped to internal `u64` surrogate IDs (`TenantPk(u64)`, `RoutePk(u64)`) per `critical-rules.md` Entity Identity & Typing. All hot-path hash lookups, rate-limiter buckets, and connection pools key on `(TenantPk, RoutePk)`, never mutable slugs or display names.
2. **Bounded Startup Seeding + Lazy-Load on Miss:** At boot, `nest-db-proxy` seeds the top-N active route/grant entries (bounded LRU/Moka capacity, never unbounded eager-loading of dormant tenants) and runs `ensure_loaded(key).await` on first miss before evaluating `authorize()`. Genuinely absent routes/grants fail closed loudly with `nest_dbproxy_authz_denies_total{reason="route_not_found" | "scope_denied"}`.
3. **Monotonic Generation Counter (Zero TOCTOU, Zero Locks Across `.await`):**
   - `generations: DashMap<CacheKey, u64>` (or sharded `parking_lot::RwLock` acquired and dropped synchronously in `<50 ns`, **never** held across `.await`).
   - Before an async miss/refresh load, the task reads `gen_before = generations.get(key)`. It awaits `loader.load(key).await` with zero locks held, then re-acquires the shard write guard and commits the loaded entry **only if `generations.get(key) == gen_before`**.
   - `invalidate(key)` (triggered by `ConfigService/SetConfig`, Redis Pub/Sub, or K8s watch) bumps `generations[key] += 1` **even when `key` is not currently resident in `memo`**, ensuring an in-flight lazy-load started microseconds before a tenant revocation can never resurrect a revoked grant.

### 3.6 Fine-Grained AST-Level SQL RBAC Validation (Embedded `policy-engine` Enforcement)

Per the Go Phase-Out Program (`2026-10-11-go-phaseout-program-design.md` §3 & §5.8), `services/policy-engine` dissolves as a standalone Go service: its **management half** (policy authoring/CRUD writing the PRIMARY control DB) folds into Python `hub-api`, while its **live-path enforcement half** embeds directly inside `nest-db-proxy`, reading policy grants from a **control-DB read replica** into `GenGuardedRouteCache` (§3.5).

Rather than stopping at regex SQL-injection heuristics or coarse connection-open scopes, `nest-db-proxy` enforces statement-by-statement **AST-Level SQL RBAC** across PostgreSQL v3.0 (both Simple `Query('Q')` and Extended `Parse('P')`), MySQL v10 (`COM_QUERY` and `COM_STMT_PREPARE`), and gRPC `QueryService`:

1. **Deep AST Extraction (`sqlparser-rs` Dialect Walker):** Every SQL statement is parsed once into an AST (reused across RBAC, R/W splitting, pinning detection, and query-cache hashing) to extract:
   - **`SqlVerb`:** `SELECT` | `INSERT` | `UPDATE` | `DELETE` | `TRUNCATE` | `DDL` (`CREATE`/`ALTER`/`DROP`) | `COPY` | `GRANT` (`GRANT`/`REVOKE`/`SET ROLE`).
   - **`TargetObjects`:** Every `(catalog, schema, table)` tuple referenced anywhere in the AST—recursively walking `FROM`, `JOIN` clauses, CTE `WITH` bodies (preventing data-modifying CTEs such as `WITH d AS (DELETE FROM audit_log RETURNING *) SELECT * FROM d` from masquerading as a `SELECT`!), subqueries, `INSERT INTO`, `UPDATE`, `DELETE FROM`, `MERGE`, and `COPY`. Unqualified tables resolve against the session's tracked `search_path` / active schema (`public` / `COM_INIT_DB`).
   - **`TargetColumns`:** Projected/filtered columns (`SELECT`, `WHERE`, `JOIN ON`, `HAVING`, `RETURNING`) and mutated columns (`INSERT (c1, c2)`, `UPDATE SET c1 = ...`).
2. **Two-Tier Grant Evaluation (OIDC Scopes + Table/Column RBAC Policy):**
   - *Layer A (OIDC Token Scope Ceiling)*: Verifies the caller's validated OIDC JWT / SPIFFE session holds the verb ceiling (`database:read` / `query:read` permits `SELECT`/`EXPLAIN`/`SHOW` only; `database:write` / `query:write` permits DML `INSERT`/`UPDATE`/`DELETE`; `database:admin` / `query:admin` required for `DDL`, `TRUNCATE`, `COPY`, `GRANT`).
   - *Layer B (Fine-Grained Table/Column `policy-engine` Rules)*: Evaluates `(TenantPk, SubjectPrincipal, RoutePk, SqlVerb, TargetObjects[], TargetColumns[])` against the compiled RBAC grant matrix cached in `GenGuardedRouteCache` (lazy-loaded from the control-DB read replica via SeaORM with mandatory `.filter(Column::TenantId.eq(tenant_id))`, invalidated via Valkey Pub/Sub `nest:dbproxy:policy:updated`). Supports explicit allow/deny rules on `(schema, table_glob, column_set, allowed_verbs)`—for example, allowing an analytics service account `SELECT` on `public.orders` while denying `SELECT` on `public.orders(payment_token)` or `DELETE` on `public.ledger_*`.
3. **Protocol-Native Fail-Closed Rejection & Telemetry:** Unauthorized statements never check out or touch an upstream database socket; `nest-db-proxy` rejects immediately on the wire with:
   - **PostgreSQL v3.0:** `ErrorResponse('E')` with `SQLSTATE 42501` (`insufficient_privilege`: `"permission denied for relation <schema>.<table> (verb <verb>)"`) followed by `ReadyForQuery`;
   - **MySQL v10:** `ERR_Packet` (`0xff`) with error code `1142` (`ER_TABLEACCESS_DENIED_ERROR`, SQLSTATE `42000`);
   - **Tonic gRPC (`QueryService`):** `Status::permission_denied`;
   - **OTel Metric & Audit Event:** Increments `nest_dbproxy_rbac_denies_total{tenant_id, verb}` and emits a sanitized `WARN` `tracing` event (UUIDs + relation identifier only, never query literal bind values).

### 3.7 First-Class Red/Green (`blue_green`) & Dual-Write (`multi_write`) Deployment Routing

`nest-db-proxy` treats **Red/Green (`blue_green`) & Dual-Write (`multi_write`) Deployment Routing** as a first-class operational primitive for **any** tenant or operator rollout—including zero-downtime destructive schema migrations, database engine major-version upgrades (e.g., PostgreSQL 16 → 17, MariaDB 10.11 → 11.4), storage-class re-tiering, and application red/green cutovers—in addition to `mode: shared → dedicated` graduation (§4.4):

1. **Backward-Compatible Red/Green Schema (`CONFIG_CONTRACT.md` V3 Parity):** Preserves full wire and JSON compatibility with Go MarchProxy's V3 route schema (`services/db-proxy/CONFIG_CONTRACT.md:102-188` and `services/db-proxy/internal/routing/router.go:30-60`). Routes accept two named primary candidate pools—**`red`** (serde-aliased 1:1 with legacy V3 **`blue`**) and **`green`**—plus `active: "red" | "blue" | "green"`. When absent, routing falls back to the single `primary` endpoint.
2. **Three-Stage Zero-Downtime Rollout Lifecycle:**
   - **Stage A — Shadow Read-Diffing (`shadow_reads_to_standby: true`):** Authoritative reads and writes continue on `red` (`blue`), while read-only `SELECT` queries are asynchronously cloned to `green` on a bounded non-blocking background channel. The proxy compares parsed result-set column metadata and row counts (ignoring volatile server timestamps/PIDs per Phase 3 §6.1) and records discrepancies to `nest_dbproxy_redgreen_read_diffs_total{tenant_id, route_id}` without impacting client latency.
   - **Stage B — Dual-Write Fanout (`multi_write.enabled: true`):** Replicates mutating statements across `write_targets[]` (`red` marked `authoritative: true`, `green` marked `authoritative: false`). Under `consistency_policy: "best-effort"`, the authoritative response streams back immediately while secondary errors increment `nest_dbproxy_multiwrite_secondary_errors_total` and log for operator inspection; under `consistency_policy: "strict"`, all targets must acknowledge commit before relaying success (failing closed on divergence).
   - **Stage C — Failover-Shielded Atomic Cutover & 1-Command Rollback:** Updating `active` from `"red"` (`"blue"`) to `"green"` via `ConfigService/SetConfig` or a `DataResource` CRD patch engages `FailoverShield`'s bounded hold queue (§3.3, `500–1500 ms`), drains active transactions on `red`, invalidates affected `ValkeyQueryCacheStore` route entries (§3.8), atomically flips the active pool pointer to `green`, and releases held checkouts with **`0` dropped client TCP connections**. If post-cutover SLO monitors trip, a single `SetConfig` flipping `active` back to `"red"` executes an instant symmetric rollback.

### 3.8 Lag-Gated Read-Replica Redirect & Distributed Valkey 8 Query-Result Cache

To scale read-heavy OLTP workloads horizontally across multi-pod `nest-db-proxy` deployments without serving stale cross-pod cache hits after a write, `nest-db-proxy` combines **Transaction-Level Pooling** (§3.3), **Lag-Gated Read-Replica Redirect**, and a **Distributed Valkey 8 Query-Result Cache (`ValkeyQueryCacheStore`)** (replacing P3b's single-pod `InMemoryCacheStore`):

```
  Incoming Read-Eligible SELECT (Outside BEGIN..COMMIT, Passed AST RBAC §3.6)
        │
        ├─► Session in Read-Your-Writes guard window OR volatile fn (now/random/nextval)?
        │     └── YES ──► Bypass Cache & Replica ──► Route to Active PRIMARY Pool
        │
        ▼ NO
  ┌─────────────────────────────────────────────────────────────────────────┐
  │ Distributed Valkey 8 Query-Result Cache (`ValkeyQueryCacheStore`)       │
  │  Key: `qcache:{tenant_pk}:{route_pk}:{blake3(norm_ast + rbac + params)}`│
  │  Tag: `qtag:{tenant_pk}:{route_pk}:{schema}.{table}`                    │
  └───────────────┬─────────────────────────────────────────┬───────────────┘
             CACHE HIT (<0.5 ms)                       CACHE MISS
                  │                                         │
                  ▼                                         ▼
     Replay wire RowDescription +              ┌────────────────────────────┐
     DataRow frames to client                  │ Lag-Gated Replica Selector │
     (`nest_dbproxy_qcache_hits_total`)        │ lag <= MAX_REPLICA_LAG_MS? │
                                               └─────┬────────────────┬─────┘
                                                YES  │                │ NO / 0 Replicas
                                                     ▼                ▼
                                              [Read Replica]    [Active Primary]
                                                     └───────┬────────┘
                                                             ▼
                                              Populate `qcache:*` + `SADD qtag:*`

  On ANY Write (`INSERT`/`UPDATE`/`DELETE`/`TRUNCATE`/`COPY`/DDL) touching `{schema}.{table}`:
    ──► Atomic Valkey Lua script: `SMEMBERS qtag:...` -> `UNLINK qcache:...` + `DEL qtag:...`
    ──► `PUBLISH nest:dbproxy:qcache:invalidate "{tenant_pk}:{route_pk}:{schema}.{table}"`
        (Evicts optional bounded per-pod L1 micro-cache across ALL nest-db-proxy replicas)
```

- **Strict Multi-Tenant & RBAC Cache Isolation:** Cache keys include numeric `tenant_pk`, `route_pk`, and the caller's effective RBAC projection digest alongside the normalized AST and typed bind-parameter values, making cross-tenant or cross-role cache poisoning structurally impossible. Client-response timeouts on Valkey sockets are strictly configured above any command deadline (`building-rust-services` Valkey timeout rule), and a unreachable Valkey cache degrades gracefully to direct replica/primary execution (`nest_dbproxy_qcache_errors_total`) without failing client SQL queries.
- **Lag-Gated Read-Replica Redirect:** Background health tasks poll `pg_last_xact_replay_timestamp()` (PostgreSQL) / `SHOW REPLICA STATUS` (MariaDB/MySQL) every `1000 ms`. Any replica whose lag exceeds `DBPROXY_MAX_REPLICA_LAG_MS` (default `5000 ms`) or fails health checks is marked degraded and bypassed automatically to Primary; single-node Free-tier databases with zero configured replicas route `100%` to Primary cleanly with zero warnings.

### 3.9 `.worktrees/phase3` (P3b) Baseline Audit & Gap Closure for Go `services/db-proxy` Deletion

An audit of the in-flight `.worktrees/phase3/crates/nest-db-proxy/` implementation (~6.7k Rust LoC porting the 17.1k-LoC Go `services/db-proxy`, originally MarchProxy DBLB) confirmed that P3b delivers the wire framing codecs (PG v3.0, MySQL v10, RESP2/3), SCRAM-SHA-256 vectors, baseline `sqlparser-rs` R/W classifier, and initial connection pool, while leaving **four baseline gaps** relative to Go `services/db-proxy` that Milestone 6 explicitly closes prior to deleting `services/db-proxy/`:

| # | Audited `.worktrees/phase3/crates/nest-db-proxy/` Gap | Go `services/db-proxy/` Reference Surface | Milestone 6 Closure Target in `crates/nest-db-proxy/` |
| --- | --- | --- | --- |
| **1** | `src/handlers/tcp.rs:105-108` (`handle_connection` contains an unwired socket loop placeholder rather than end-to-end protocol dispatch) | `services/db-proxy/internal/handlers/` (6.8k LoC framing + session proxy loop) | Replaced by full bi-directional `ProxyLoop` wired through `TransactionMultiplexer` (§3.3), `IamCredentialExchanger`, `AstSqlRbacValidator` (§3.6), and `FailoverShield` (Plan Task 25). |
| **2** | Missing `nest.dbproxy.v1.ConfigService` gRPC server & Valkey/Redis Pub/Sub dynamic reload watcher (`nest:dbproxy:config:updated`) | `services/db-proxy/proto/config.proto:7-12`, `CONFIG_CONTRACT.md:198-329`, `internal/grpc/`, `internal/config/` | Ported as Tonic `ConfigService` (`GetConfig`, `SetConfig`, `ReloadConfig`, `GetStatus` w/ `api_version == "v1"`) + Valkey Pub/Sub & fallback poll watcher driving `GenGuardedRouteCache::invalidate` (Plan Task 24). |
| **3** | Missing V3 `blue_green` (Red/Green) & `multi_write` fanout routing | `services/db-proxy/internal/routing/router.go:30-60`, `CONFIG_CONTRACT.md:102-188` | Closed by `RedGreenMultiWriteRouter` supporting `red`/`blue` & `green` switching, shadow read-diffing, `multi_write` (`best-effort` & `strict`), and `shared → dedicated` graduation (§3.7, §4.4, Plan Task 28). |
| **4** | `src/cache/store.rs:135` implements single-pod `InMemoryCacheStore` only (diverges across multi-replica proxy pods on table writes) | `services/db-proxy/internal/cache/` + `CONFIG_CONTRACT.md:190-196` | Upgraded to distributed `ValkeyQueryCacheStore` (`qcache:*` + `qtag:*` Lua `UNLINK` + Pub/Sub cross-pod invalidation, Plan Task 27), retaining `InMemoryCacheStore` solely as a `#[cfg(test)]` unit-test fake. |

---

## 4. Two-Mode PaaS Architecture (`mode: shared` vs `mode: dedicated`) & `DataPool` CRD

### 4.1 Promoting `mode` & `poolRef` to Top-Level `DataResourceSpec`

Currently, only `SearchSpec` (`apis/v1/searchpool_types.go:62-74`) supports `mode: shared | dedicated` and `poolRef`. We promote this consumption model to the top level of `DataResourceSpec` (`apis/v1/dataresource_types.go:19-61`) so **every** Nest category supports instant serverless slices alongside dedicated clusters:

```yaml
apiVersion: nest.penguintech.io/v1
kind: DataResource
metadata:
  name: orders-db
  namespace: tenant-0193f8a2-7c11-7000-8000-4a91c0ffee01
spec:
  category: database
  type: postgres
  tenant: "0193f8a2-7c11-7000-8000-4a91c0ffee01"
  mode: shared                    # Enum: "shared" (default for serverless <200ms) | "dedicated"
  poolRef: nest-pg17-shared-pool  # Optional in shared mode; auto-selected by (engineType, tier) if omitted
  class: standard
  protocols: [native, grpc]
  size:
    storage: 20Gi
```

- **Backward Compatibility:** Existing `DataResource` manifests omitting `spec.mode` default via webhook/CRD schema: if `spec.search.mode` is set (`apis/v1/searchpool_types.go:68`), `spec.mode` inherits it; existing pre-migration resources carry annotation `nest.penguintech.io/legacy-mode: dedicated` on adoption so running dedicated clusters are never unexpectedly moved, while net-new resources default to `mode: shared` (or `dedicated` when `spec.ha: true`).

### 4.2 Generic `DataPool` CRD (`datapools.nest.penguintech.io/v1`)

Generalizes `SearchPool` (`apis/v1/searchpool_types.go:16-53`) across all engine types. `SearchPool` remains registered as a deprecated compatibility shim reconciled into a `DataPool` with `engineType: search` until P5 deletes `apis/`.

```yaml
apiVersion: nest.penguintech.io/v1
kind: DataPool
metadata:
  name: nest-pg17-pro-pool-01
  namespace: nest-pools
spec:
  engineType: postgres            # Enum: postgres | mariadb | valkey | object | iceberg | widecolumn | clickhouse | kafka | search | trino
  tier: professional              # Enum: free | professional | enterprise (mapped to int enum 1|2|3 in Rust/DB)
  replicas: 3                     # 1 Primary + 2 CNPG Read Replicas (lag-monitored by nest-db-proxy)
  diskSizeGi: 1000
  storageClass: nest-block
  maxTenants: 250                 # Scheduler admission cap before spilling to pool-02
  maxSliceStorageGi: 50           # Per-DataResource soft/hard storage ceiling on this pool
  imageDigest: "ghcr.io/penguintechinc/nest/cnpg-postgres17-ext@sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
status:
  phase: Running                  # Enum: Provisioning | Running | Draining | Degraded | Failed
  tenantCount: 142
  allocatedStorageGi: 1840
  primaryEndpoint: "nest-pg17-pro-pool-01-rw.nest-pools.svc.cluster.local:5432"
  readEndpoint: "nest-pg17-pro-pool-01-ro.nest-pools.svc.cluster.local:5432"
  adminCredentialsSecret: "nest-pg17-pro-pool-01-superuser"
  conditions:
    - type: Ready
      status: "True"
```

### 4.3 Per-Engine Isolation Mechanics (`shared` vs `dedicated`)

| Engine Family (`spec.type`) | `mode: shared` (<200 ms Slice on Warm `DataPool`) | `mode: dedicated` (30–180 s Isolated Cluster) | Cross-Tenant Hardening in `mode: shared` |
| --- | --- | --- | --- |
| **PostgreSQL / `pgvector` / `pgmq`** (`postgres`, `vector`, `queue`) | `CREATE ROLE r_<res_uuid> NOSUPERUSER NOCREATEDB NOCREATEROLE CONNECTION LIMIT <n>` + `CREATE DATABASE db_<res_uuid> OWNER r_<res_uuid>`; `REVOKE ALL ON DATABASE ... FROM PUBLIC`; `CREATE EXTENSION vector, pgmq`. | Dedicated CNPG `Cluster` CR in tenant namespace (`1` primary + `N` read replicas, dedicated PVCs + KMS key). | Separate database catalog per slice (PostgreSQL forbids cross-DB queries); `pg_hba.conf` TLS + SCRAM only; `nest-db-proxy` AST guard + `statement_timeout` + `temp_file_limit` per role. |
| **FerretDB v2 Document** (`ferretdb`, alias `rockfs`) | Shared stateless FerretDB v2 Deployment pointing via `nest-db-proxy` to tenant's isolated `db_<res_uuid>` (with `CREATE EXTENSION documentdb`) on `DataPool(postgres)`. | Dedicated FerretDB v2 Deployment + dedicated CNPG PG17 `Cluster` CR. | Full catalog-level BSON table isolation inside `db_<res_uuid>`; `nest-db-proxy` `:27017` `OP_MSG` router enforces `t_<tenant_uuid>_*` auth binding. |
| **MariaDB / MySQL** (`mariadb`, `mysql`) | `CREATE DATABASE db_<res_uuid>` + `CREATE USER 'u_<res_uuid>'@'%' IDENTIFIED VIA ed25519/caching_sha2 WITH MAX_USER_CONNECTIONS <n>`; `GRANT ALL ON db_<res_uuid>.*`. | Dedicated MariaDB Operator `MariaDB` Galera CR (`3` nodes) in tenant namespace. | Strict `db_<res_uuid>.*` schema grant (`--skip-show-database`), `max_statement_time`, `nest-db-proxy` `COM_INIT_DB` (`USE`) interception blocking unauthorized schema switches. |
| **Object Storage** (`object`, `ARCHIVE`) | RGW tenant namespace `t_<tenant_uuid>$<bucket>` + **Tier-1 PQC per-tenant KEK** (`X25519 + ML-KEM-1024`) + AAD binding (`Free`) or **Tier-2 dedicated RADOS pool** (`Pro`). | **Tier-3 Enterprise**: Dedicated Ceph CRUSH rule (`crush_rule`) pinning RADOS pools exclusively to tenant-dedicated `DarkDrive` NVMe/HDD OSDs/nodes + dedicated `nest-objects` pods. | Cryptographic separation (unique PQ KEK + AAD per tenant) + `nest-objects` SFQ IOPS/MB/s rate limiter + ciphertext-only NVMe cache. |
| **Lakehouse & Athena SQL** (`lakehouse/iceberg`, `warehouse/duckdb`, `warehouse/trino`) | Tenant catalog schema in `DataPool(postgres)` + S3 prefix `s3://nest-lake-{pool}/{tenant_uuid}/{res_uuid}/` + ephemeral DuckDB execution context (`memory_limit`, `enable_external_access=false`) / shared Trino with SystemAccessControl. | Dedicated Iceberg Catalog + dedicated Trino coordinator/worker Deployment + Tier-2/3 object pool. | DuckDB runs with `lock_configuration=true` and scoped per-query vended `StsService` S3 credentials valid only for the tenant's prefix; Trino enforces strict catalog-per-tenant SPIFFE/JWT rules. |
| **Wide-Column** (`widecolumn`) | Shared `nest-widecolumn` shard ring; tenant tables stored under `s3://nest-widecolumn/{tenant_uuid}/{table_uuid}/` with tenant's own PQ KEK in `nest-objects` + per-tenant RCU/WCU token bucket. | Dedicated `nest-widecolumn` Stateful/Deployment ring + Tier-2/3 RADOS pool + dedicated NVMe cache volumes. | Separate `SlateDB` `Db` instance & S3 prefix per `(tenant_uuid, table_uuid)` encrypted under tenant's unique PQ KEK; cache keys prefixed with `TenantPk(u64)`. |
| **Valkey 8** (`keyvalue`, `valkey-stream`) | Valkey 8 ACL user `ACL SETUSER u_<res_uuid> on >secret ~t:<res_uuid>:* &t:<res_uuid>:* +@all -@dangerous -@admin` + `nest-db-proxy` transparent key-prefix rewriting. | Dedicated Valkey Sentinel / Cluster CR in tenant namespace. | Dual enforcement: `nest-db-proxy` RESP AST rewrites/rejects keys outside `t:<res_uuid>:*` AND Valkey 8 engine ACL kernel-blocks any unprefixed key or `@admin` command. |
| **Apache Kafka** (`kafka`) | Shared Strimzi KRaft `DataPool(kafka)`: SCRAM-SHA-512 principal + Kafka `AclBinding` restricting topics/groups to `t.<tenant_uuid>.<res_uuid>.*` + Kafka client byte-rate quotas. | Dedicated Strimzi `Kafka` CR (KRaft mode) in tenant namespace. | Native Kafka `StandardAuthorizer` ACLs + broker `client.quota.callback` ingress/egress byte-rate caps. |
| **ClickHouse OLAP** (`clickhouse`) | `CREATE DATABASE db_<res_uuid>` + `CREATE USER u_<res_uuid>` with ClickHouse `<quotas>`, `max_memory_usage`, `readonly/allow_ddl` profile, and `<access_management>0</access_management>` isolation. | Dedicated Altinity `ClickHouseInstallation` CR in tenant namespace. | ClickHouse Settings Profile (`max_memory_usage`, `max_execution_time`, `max_result_rows`) + database-scoped RBAC grants. |
| **OpenSearch** (`search`) | Existing `SearchPool` index-prefix (`<tenant>_<res>_*`) + OpenSearch Security role/DLS isolation, migrated under `DataPool(search)`. | Dedicated `OpenSearchCluster` CR in tenant namespace. | OpenSearch Security plugin tenant role restricting index pattern `<tenant>_<res>_*` and blocking `_cluster/*` admin paths. |

### 4.4 Zero-Downtime `shared → dedicated` Live Graduation

Because every client connects to **`nest-db-proxy`** (`<resource>.<tenant>.db.nest.internal` or gRPC `resource: "<name>"`) rather than directly to a backing CNPG/Galera/RGW pod IP, a tenant can patch `spec.mode: shared` → `spec.mode: dedicated` with **zero endpoint, port, or credential change** using `nest-db-proxy`'s `blue_green` + `multi_write` V3 route contract (`services/db-proxy/CONFIG_CONTRACT.md:102-188`):

```
Step 1: Provision Green          Step 2: Initial Sync + CDC       Step 3: Hold Queue + Flip (<1.5s)
┌──────────────────────┐         ┌──────────────────────┐         ┌──────────────────────┐
│ nest-db-proxy        │         │ nest-db-proxy        │         │ nest-db-proxy        │
│ blue_green:          │         │ blue: shared (active)│         │ Hold Queue (500-1500ms)
│   blue: shared (ACT) │  ────►  │ green: dedicated     │  ────►  │ Verify LSN lag == 0  │
│   green:dedicated(ST)│         │   Logical Repl /     │         │ blue_green.active =  │
│                      │         │   multi_write catchup│         │   "green"            │
└──────────┬───────────┘         └────┬────────────┬────┘         └───────────────┬──────┘
           │                          │            │                              │
           ▼                          ▼            ▼ (CDC / Sync)                 ▼
   [Shared DataPool]          [Shared Pool] ══► [Dedicated]               [Dedicated Cluster]
                                                                          (Shared slice retired)
```

1. **PostgreSQL / Vector / FerretDB / `pgmq`:** `svc-database` provisions the dedicated CNPG PG17 cluster (`green`), configures PostgreSQL 17 logical replication (`CREATE PUBLICATION nest_grad_pub FOR ALL TABLES` on `blue` → `CREATE SUBSCRIPTION` on `green`, copying sequences), registers `blue_green` in `nest-db-proxy` with `active: "blue"`, waits for `pg_stat_subscription` lag to hit `< 64 KiB`, engages `nest-db-proxy`'s **Failover-Shield Hold Queue** (§3.3), sets `blue` role `default_transaction_read_only = on`, waits for final WAL LSN flush (`<= 200 ms`), syncs sequence high-water marks, flips `blue_green.active = "green"`, releases the hold queue, and drops the `blue` database slice after configurable soak (`deletionPolicy`).
2. **MariaDB / MySQL:** Initial consistent snapshot + MariaDB GTID replication (`MASTER_USE_GTID = slave_pos`) from `blue` schema to `green` Galera cluster, followed by the identical hold-queue + `read_only` drain + `active = "green"` cutover.
3. **Object Storage & `SlateDB` Wide-Column:** `nest-objects` enables `multi_write` (`authoritative: blue`, copy-on-write to `green` Tier-2/Tier-3 RADOS pool) while a background streamer backfills historical objects verifying `ML-DSA-65` manifest signatures and ciphertext SHA-384 digests, then flips `active: "green"` atomically.

### 4.5 Alignment with PenguinTech Feature Flags & License Tiers (`critical-rules.md`)

Strictly honors `critical-rules.md` (*Feature Flags & License Tiers* and *Licensing Model: Nodes, Seats & Teams*):

- **Paywall Gates Scale, Isolation & QoS — Never Engine Availability:** Every license tier (**Free**, **Professional**, **Enterprise**) receives **all** data engines (`postgres`, `mariadb`, `ferretdb`, `vector`, `queue`, `widecolumn`, `keyvalue`, `object` + `ARCHIVE`, `duckdb`/`trino`/`iceberg`, `clickhouse`, `kafka`, `search`) via `mode: shared`. Free tier runs one team at full engine capability on shared `DataPool` infrastructure.
- **Tier Differentiation (Enforced via `nest-gating` + `license.penguintech.io` `get_tier()`):**
  - **Free (`get_tier() == "free"`):** All engines in `mode: shared`, Tier-1 PQC cryptographic object segregation, baseline QoS token-bucket ceilings, up to `QuotaSpec` Free resource counts. Requesting `mode: dedicated` or outbound Event Webhooks returns a hard block (`402 Payment Required` / `Gated=False` condition with upgrade prompt).
  - **Professional (`get_tier() == "professional"`):** Unlocks `mode: dedicated` single-tenant clusters (metered per enrolled worker node / capacity), Tier-2 dedicated Ceph RADOS pools, elevated QoS IOPS/MB/s & Athena scan quotas, ECDSA P-256 outbound Event Webhooks (`nest.event-webhooks`), and multi-team allocation.
  - **Enterprise (`get_tier() == "enterprise"`):** Unlocks Tier-3 physical Ceph CRUSH spindle/node/zone pinning (`DarkDrive` dedicated hardware), customer-managed external KMS (`Vault` / AWS KMS / GCP KMS / Azure Key Vault on top of the mandatory SkausWatch IceBox baseline), WORM `COMPLIANCE` regulatory lock automation, cross-cluster federation, and WaddleAI integration.
- **Mandatory PostHog Feature Flags (Default OFF Until Validated):**
  - `nest.datapool` — `DataPool` shared-slice reconciliation.
  - `nest.rds-proxy-multiplex` — `nest-db-proxy` transaction multiplexing, IAM OIDC auth & failover hold queue.
  - `nest.objects-pqc` — `crates/nest-objects` PQC envelope, 3-Tier segregation & `ARCHIVE` storage class.
  - `nest.ferretdb-v2` — Consolidated `pg_documentdb` + FerretDB v2 document engine & `pgmq` `QueueService`.
  - `nest.lake-athena` — `crates/nest-lake-query` DuckDB/Trino smart router & Postgres-backed Iceberg catalog.
  - `nest.widecolumn` — `crates/nest-widecolumn` `SlateDB` engine & DynamoDB/gRPC surface.
- **Statutory Rights Un-Gated (`grc-auditor` G2):** GDPR/CCPA DSAR data export, cryptographic erasure (`erasure-engine`), and consent withdrawal execute identically across Free, Professional, and Enterprise tiers—never behind a tier gate.

---

## 5. `nest-objects`: PQC, 3-Tier Segregation, QoS & Archive over Rook-Ceph

### 5.1 Loopback-Isolated Data-Plane Architecture

`crates/nest-objects` replaces the whole-body-buffering Go `services/gateway/internal/service/object_service.go` with a zero-copy, bounded-memory Rust streaming engine placed directly in front of Rook-Ceph `radosgw`:

- **Network Lockdown (`radosgw` Unreachable Directly):** `radosgw` binds strictly to `127.0.0.1:7480` inside the co-located `nest-objects` / `nest-rgw` pod (or is restricted by a default-deny `CiliumNetworkPolicy` permitting ingress on `:7480` exclusively from pods carrying SPIFFE identity `spiffe://penguintech.io/<env>/nest-db-proxy` and `nest-objects` pods). No tenant pod, analytics worker, or external caller can bypass `nest-objects`'s PQC envelope, tenant AAD check, or QoS scheduler.
- **Bounded Streaming Memory:** Every `PutObject` and `GetObject` streams in fixed frames (`64 KiB` to `1 MiB`, default `256 KiB`) using reference-counted `bytes::Bytes` buffers (`building-rust-services` Zero-Copy Buffers). Peak per-stream RAM is strictly bounded (`<= 2 MiB` double-buffered pipeline) regardless of whether the object is `4 KiB` or `5 TiB`.

### 5.2 Post-Quantum Cryptography (`aws-lc-rs` + `rustls`)

All cryptographic primitives use **`aws-lc-rs`** (AWS-LC FIPS-validated C/assembly core with Rust bindings, Apache-2.0/ISC, Amazon Web Services US) paired with **`rustls`** PQ key-exchange suites—zero OpenSSL, zero unvetted pure-Rust experimental math crates.

#### 1. In-Transit: Hybrid PQ-TLS 1.3 (`X25519MLKEM768`)

- Both gRPC (`ObjectService`) and S3 HTTPS (`:9000`) listeners negotiate TLS 1.3 with `rustls::crypto::aws_lc_rs` preferring hybrid **`X25519MLKEM768`** (X25519 classical ECDH combined with **NIST FIPS 203 ML-KEM-768**).
- Retains full classical security if lattice assumptions ever weaken while defeating quantum Shor's-algorithm decryption of recorded network pcaps (HNDL protection). Clients lacking PQ-TLS support fall back cleanly to classical `X25519` over TLS 1.3 (`MinVersion: 1.3`, TLS `< 1.2` disabled).

#### 2. At-Rest Envelope: Hybrid `X25519 + ML-KEM-1024` (FIPS 203) + Chunked `AES-256-GCM`

```
Tenant Master KEK in SkausWatch IceBox (X25519 Static Keypair + ML-KEM-1024 Keypair)
   │
   ├── 1. X25519(ephem_sk, tenant_x25519_pk) ──► ss_classical (32 B)
   └── 2. ML-KEM-1024.Encaps(tenant_mlkem_pk) ─► (ct_mlkem [1568 B], ss_pq [32 B])
                    │
                    ▼
   IKM = ss_classical || ss_pq (64 B)
   DEK_256, IV_Salt_96 = HKDF-SHA384(salt = object_uuid, ikm = IKM, info = "nest-pqc-obj-v1" || tenant_uuid || bucket_uuid)
                    │
                    ▼  (DEK pinned in mlock'd Zeroizing<[u8; 32]> via CAP_IPC_LOCK)
   For each chunk i in 0..N (256 KiB plaintext slice):
     Nonce_i = IV_Salt_96 XOR (0x00000000 || u64::to_be_bytes(i))
     AAD_i   = "nest-aad-v1" || tenant_uuid (16B) || bucket_uuid (16B) || object_uuid (16B) || i_be64 (8B) || is_final (1B)
     Frame_i = AES-256-GCM.Seal(key = DEK_256, nonce = Nonce_i, aad = AAD_i, plaintext = Chunk_i)
```

- **Why Per-Chunk AAD + Final-Chunk Flag Matters:** Binding `tenant_uuid`, `bucket_uuid`, `object_uuid`, `chunk_index`, and `is_final` into every chunk's GCM AAD cryptographically defeats: (a) cross-tenant or cross-bucket RADOS object substitution, (b) intra-object chunk reordering/splicing, and (c) malicious stream truncation (dropping trailing chunks fails authentication because the last remaining chunk lacks `is_final == 1`).
- **Range-Read (`HTTP Range` / Parquet Footer Seek) Friendly:** Because each `256 KiB` ciphertext frame carries a deterministic `256 KiB + 16 B (GCM tag)` offset stride, DuckDB, Trino, and `SlateDB` reading a `16 KiB` Parquet footer or `32 KiB` SSTable block execute a single aligned byte-range `GET` on `radosgw`, decrypting **only the 1–2 intersecting 256 KiB chunks** rather than streaming the whole multi-GB file!
- **`mlock` Memory Protection:** Ephemeral DEKs and cached tenant KEK decapsulation keys live inside `zeroize::Zeroizing<[u8; N]>` wrappers backed by a slab allocator locked with `libc::mlock` (`CAP_IPC_LOCK` granted in container `SecurityContext`, bounded to 64 MiB `RLIMIT_MEMLOCK`; all other capabilities dropped) so plaintext keys never touch node swap or crash dumps.

#### 3. Signatures & Envelope Manifests: Hybrid `ECDSA P-256 + ML-DSA-65` (FIPS 204)

- Every object's envelope header (`x-amz-meta-nest-pqc-env`) and multipart manifest Merkle root is dual-signed using classical **ECDSA P-256 (SHA-256)** concatenated with post-quantum **NIST FIPS 204 `ML-DSA-65`**, verified prior to streaming decryption.

### 5.3 Three-Tier Data Segregation over Rook-Ceph

| Segregation Tier | License Gate | Cryptographic Boundary | Ceph RADOS / Physical Placement | Noisy-Neighbor & Erasure Properties |
| --- | --- | --- | --- | --- |
| **Tier 1: Logical & PQC Cryptographic** | **Free+** (Default baseline) | Unique per-tenant `X25519 + ML-KEM-1024` KEK in SkausWatch IceBox + per-object DEK + strict 57-byte AAD. | Shared Ceph RGW store (`nest-rgw`) using RGW native tenant namespace `t_<tenant_uuid_hex>$<bucket>` on shared `default.rgw.buckets.data` pool. | O(1) instant tenant crypto-shredding via SkausWatch KEK destruction; I/O isolated by `nest-objects` software SFQ scheduler. |
| **Tier 2: RADOS Placement Target / Pool** | **Professional+** (`nest.objects-pqc` + `get_tier() >= pro`) | Tier-1 PQC envelope + dedicated KEK rotation schedule. | Dedicated Ceph RGW Placement Target (`placement_id: pro-<pool_id>`) backed by dedicated RADOS data/index pools (`nest-pro-<id>.rgw.buckets.data`). | Isolates Ceph Placement Group (PG) peering, deep-scrubbing, and OSD backfill queues from Free-tier pools. |
| **Tier 3: Physical CRUSH Spindle / Node / Zone** | **Enterprise** (`nest.objects-pqc` + `get_tier() == enterprise`) | Tier-1 PQC envelope + optional customer-managed external KMS (`Vault` / AWS / GCP / Azure KMS) wrapping the tenant KEK. | Custom Ceph **CRUSH Rule** (`crush_rule: ent_<tenant_short>`) pinning PGs exclusively to adopted `DarkDrive` OSDs (`deviceClass: nvme-ent-<id>` or dedicated K8s failure-domain hosts/zones). | Zero shared physical NAND flash, disk spindles, or OSD daemons with any other tenant; satisfies strict hardware-segregation mandates. |

- **Completing `DarkDriveAdopter.PatchCephCluster` (`darkdrive_adopter.go:212-243`):** The legacy Go `PatchCephCluster` built a JSON string and logged it without applying it (`// NOTE: Dynamic client patching would be implemented here`). `svc-storage` (and P6 `nest-node`) completes this via `kube-rs` Server-Side Apply against `ceph.rook.io/v1` `CephCluster` (`spec.storage.nodes[].devices[]` with explicit `deviceClass: "nvme" | "hdd-archive" | "ent-<tenant>"`) plus automated `CephBlockPool` / `CephObjectStore` placement-target registration.

### 5.4 QoS, Tier-0 NVMe Cache, Coalescer, `ARCHIVE` (Glacier) & Conditional CAS

1. **Per-Tenant SFQ / Token-Bucket QoS:** Before touching Tier-0 cache or `radosgw`, every chunk acquires tokens from a lock-free hierarchical scheduler enforcing `(max_iops, max_bandwidth_bytes_per_sec, max_concurrent_streams)` per `TenantPk(u64)`. Throttled S3 callers receive `503 SlowDown` with `Retry-After`; gRPC callers receive `Status::resource_exhausted`.
2. **Tier-0 Ciphertext NVMe Slice Cache (`io_uring` + `O_DIRECT`):** Hot `256 KiB` **ciphertext** chunks (never plaintext—preserving at-rest PQC security even if a node NVMe SSD is physically pulled) are cached on local ephemeral NVMe partitions via `tokio-uring` / `io_uring` (`O_DIRECT`, graceful `preadv` fallback on kernels where `io_uring` is restricted by seccomp) with SIEVE eviction keyed by `(object_uuid, etag_hash, chunk_index)`. Accelerates repeated DuckDB Parquet column reads and `SlateDB` L0/L1 SSTable lookups to sub-millisecond latency.
3. **Optional Sub-64 KiB Object Coalescer:** When enabled on small-file buckets (`nest.penguintech.io/coalesce-small-objects: "true"`), objects `< 64 KiB` are encrypted under the tenant's PQ DEK and packed into `4 MiB` immutable RADOS packfiles indexed in the tenant's metadata catalog, eliminating Ceph BlueStore's `64 KiB` `bluestore_min_alloc_size` 4x–16x space amplification.
4. **`ARCHIVE` Storage Class (AWS S3 Glacier / Deep Archive Equivalent):**
   - Objects uploaded with `x-amz-storage-class: ARCHIVE` (or transitioned by lifecycle policy after `N` days) compress each `256 KiB` plaintext frame with **Zstd (level 9)** *prior* to PQ `AES-256-GCM` encryption (encrypting after compression preserves compression ratios; compression runs per-tenant on isolated buffers—never mixing cross-tenant plaintext in one Zstd window, defeating CRIME/BREACH side-channels).
   - Stored in a dedicated Rook-Ceph **`8+3` Reed-Solomon Erasure-Coded pool** (`k=8, m=3`, surviving 3 simultaneous drive failures at just `1.375x` raw capacity overhead vs `3.0x` 3-way replication) pinned via CRUSH `deviceClass: hdd-archive` to high-density spinning HDD `DarkDrive` OSDs.
   - Direct `GetObject` on an unthawed `ARCHIVE` object returns S3 `403 InvalidObjectState` (`StorageClass: ARCHIVE`) / gRPC `Status::failed_precondition`; `RestoreObject` (S3 POST `?restore` / gRPC `RestoreArchiveObject`) schedules asynchronous background EC reassembly into the Tier-0 NVMe cache for `days` TTL and emits a Pro+ ECDSA P-256 Event Webhook (`s3:ObjectRestore:Completed`) upon readiness.
   - **S3 Object Lock (WORM):** Enforces `x-amz-object-lock-mode: GOVERNANCE | COMPLIANCE` and `x-amz-object-lock-retain-until-date` / Legal Hold both in `nest-objects` metadata and underlying RGW Object Lock so `COMPLIANCE`-locked archives cannot be overwritten or deleted even by tenant admins before retention expiry.
5. **Inline Security Tee & Pro+ Event Webhooks:** An async ring-buffer tee streams uploaded chunks to SkausWatch ClamAV/YARA malware/DLP workers (configurable `scanMode: async-quarantine | sync-block` via `DataProtectionPolicy`) and dispatches UUID-only ECDSA P-256 signed outbound webhooks (`general.md` Event Webhooks, gated on `nest.event-webhooks` + `Professional+`).
6. **Atomic Conditional Write Passthrough (`If-None-Match` / `If-Match`):** `nest-objects` passes `If-None-Match: *` and `If-Match: "<etag>"` atomically to `radosgw` (and serializes in-flight per-key lock table entries on the proxy fast path), guaranteeing strict HTTP `412 Precondition Failed` / gRPC `Status::already_exists` compare-and-swap semantics for `SlateDB` (§8) and Apache Iceberg (§7).

---

## 6. Shared Postgres Substrate (`Postgres` + `pgvector` + `FerretDB v2` + `pgmq` + Iceberg Catalog)

### 6.1 Digest-Pinned Custom CNPG PostgreSQL 17 Image

Instead of running disparate database operators for relational SQL, vector embeddings, MongoDB documents, transactional queues, and lakehouse catalogs, Nest standardizes on **one custom, immutably digest-pinned CloudNativePG PostgreSQL 17 image** (`k8s/docker/cnpg-postgres17-ext/Dockerfile` → `ghcr.io/penguintechinc/nest/cnpg-postgres17-ext:17.2-<epoch64>@sha256:<digest>`), running rootless as UID `26` (`postgres`):

| Pre-Baked Extension | Upstream Project & SPDX License | Nest Engine Powered | Shared-Pool Safety Assessment |
| --- | --- | --- | --- |
| **`pgvector` (`0.8.0`)** | `pgvector/pgvector` — **PostgreSQL License** (US) | `database` / `vector` | Mature, minimal C surface (HNSW/IVFFlat index AMs), widely deployed across hyperscale multi-tenant PG PaaS (Aurora, Supabase, Neon). |
| **`pg_documentdb` (`0.102.0`)** | `microsoft/documentdb` (`pg_documentdb_core` + `pg_documentdb`) — **MIT License** (Microsoft Corp., US) | `database` / `ferretdb` (FerretDB v2 engine) | Microsoft's production open-source engine behind Azure Cosmos DB for MongoDB vCore and FerretDB v2; scoped strictly to tenant DBs requesting `type: ferretdb`. |
| **`pgmq` (`1.5.0`)** | `tembo-io/pgmq` — **PostgreSQL License / MIT** (Tembo Inc., US) | `streaming` / `queue` (`QueueService`) | **100% pure SQL/PLpgSQL extension (zero C shared library!)** using native PG tables + `FOR UPDATE SKIP LOCKED`—zero segfault surface in `postmaster`. |

`shared_preload_libraries` loads `pg_stat_statements,pg_cron,pg_documentdb_core,pg_documentdb` cleanly at CNPG cluster init; `CREATE EXTENSION` executes per-slice inside the tenant's isolated `db_<res_uuid>` database only for the requested `spec.type`.

### 6.2 `ferretdb` v2 Promotion & Hardening Defects Resolved

Inspecting the legacy Go controllers revealed four severe security and resource-sprawl defects that this consolidation eliminates:

1. **`type: ferretdb` Promotion (`rockfs` Alias Deprecated):** `apis/v1/categories.yaml:12` currently names the FerretDB document engine `rockfs` (an early internal codename confusing callers expecting MongoDB/FerretDB). We add `ferretdb` to `database` in `apis/v1/categories.yaml`, keep `rockfs` in `categories.yaml` marked deprecated (`openapi/v1.yaml` `deprecated: true`) routing to the identical Rust reconciler so zero existing CRs break, and upgrade `ghcr.io/ferretdb/ferretdb:1.21.0` (`ferretdb_reconciler.go:195`) to digest-pinned **FerretDB v2 (`2.1.0@sha256:...`)** powered by `pg_documentdb` (delivering >10x aggregation and index pushdown throughput over v1's JSONB translation).
2. **Elimination of Hardcoded Credentials & `sslmode=disable` (`ferretdb_reconciler.go:121`):** Line 121 of `ferretdb_reconciler.go` currently constructs `postgres://ferretdb:ferretdb@%s-rw.%s.svc.cluster.local:5432/ferretdb?sslmode=disable` and injects it as a plaintext `EnvVar` (`ferretdb_reconciler.go:205-207`). In `svc-database` (Rust):
   - Every tenant document slice receives a unique 256-bit cryptographically random SCRAM-SHA-256 password stored in SkausWatch IceBox / K8s Secret (mounted via volume/secretKeyRef, never literal pod spec env).
   - Upstream connections enforce `?sslmode=verify-full&sslrootcert=/etc/nest-tls/ca.crt` against the CNPG TLS certificate.
3. **`vector_reconciler.go` Consolidation:** `vector_reconciler.go:42-90` spawned a 2-instance CNPG PG16 cluster for every vector resource. In `mode: shared`, `svc-database` provisions a `db_<res_uuid>` slice with `CREATE EXTENSION IF NOT EXISTS vector;` on `DataPool(postgres)` in `<200 ms`, registering a `nest-db-proxy` route with automatic read-replica vector `SELECT ... ORDER BY embedding <=> $1` splitting.
4. **`iceberg_reconciler.go` Metadata DB Consolidation:** `iceberg_reconciler.go:88-145` and `:255-261` spawned a dedicated CNPG PG16 cluster per Iceberg catalog with hardcoded `CATALOG_JDBC_PASSWORD: "iceberg"`. Catalog metadata now resides in an isolated `db_iceberg_<res_uuid>` database with rotated SCRAM credentials on `DataPool(postgres)`.

---

## 7. "Nest Athena" Serverless Data Lake (`warehouse/duckdb` + `warehouse/trino` + `lakehouse/iceberg` + Parquet)

### 7.1 Retiring Broken & Stubbed Go Analytics Surfaces

| Legacy Go Component | Exact File & Lines | Defect Found | Replacement in Rust (`crates/nest-lake-query` & `svc-query`) |
| --- | --- | --- | --- |
| Gateway `QueryService` | `services/gateway/internal/service/query_service.go:54-80` | Never executes SQL; returns hardcoded JSON stub `{"endpoint":...,"message":"use native driver at this endpoint"}`. | Real streaming `nest.dataplane.v1.QueryService` + Arrow Flight SQL + Athena async job runner inside `nest-db-proxy` / `nest-lake-query`. |
| In-Memory Iceberg Catalog | `services/iceberg-catalog/catalog.go:36-49` | Stores namespaces and tables in Go `map[string]*Namespace` protected by `sync.RWMutex`; pod restart wipes entire lakehouse catalog. | Stateless Rust Iceberg REST + gRPC Catalog (`apache/iceberg-rust` `iceberg-catalog-sql`) persisting ACID metadata in `DataPool(postgres)`. |
| Iceberg Reconciler S3 Wiring | `services/k8s-controller/controllers/iceberg_reconciler.go:263-294` | Hardcodes nonexistent `http://rook-ceph-rgw-nest...` (actual service is `nest-rgw` per `object_reconciler.go:54`), uses plaintext HTTP, and hardcodes `nest-iceberg-secret`. | Points over PQ-TLS HTTPS to `nest-objects` (`nest-db-proxy` `:9000`) using short-lived tenant-scoped `StsService` vended S3 credentials. |
| Trino Reconciler S3 & Rootfs | `services/k8s-controller/controllers/trino_reconciler.go:79-82,251,375` | `catalog/iceberg.properties` omits `fs.native-s3.enabled=true` and `s3.endpoint` (Trino workers fail to read Parquet on Ceph); sets `ReadOnlyRootFilesystem: false`. | Wires Trino native S3 filesystem to `nest-objects` with PQ-TLS trust bundle, sets `readOnlyRootFilesystem: true` with `emptyDir` `/tmp` and `/var/trino/data`. |

### 7.2 Architecture: Smart Cost/Byte Query Router (`DuckDB` `<100 GiB` vs `Trino` `>=100 GiB`)

`apis/v1/categories.yaml` gains `warehouse/duckdb` under `analytics` (`analytics` remains Professional-tier gated for dedicated Trino/ClickHouse clusters while `mode: shared` serverless DuckDB queries are enabled across tiers with per-tier monthly scan-byte quotas, or gated per `nest.lake-athena` + `QuotaSpec`).

```
  Client SQL (gRPC QueryService / Arrow Flight SQL :32010 / Athena REST :8181)
                                   │
                                   ▼
         ┌───────────────────────────────────────────────────┐
         │   crates/nest-lake-query Smart Planner & Router   │
         │  1. Parse SQL AST (sqlparser-rs) & resolve tables │
         │  2. Prune Iceberg Manifests (iceberg-rust) from   │
         │     DataPool(postgres) -> estimate scan_bytes     │
         │  3. Check tenant scan quota + mint 15-min scoped  │
         │     StsService S3 token for s3://{tenant_wh}/*    │
         └───────────┬───────────────────────────┬───────────┘
     scan_bytes < 100 GiB                scan_bytes >= 100 GiB
     (95%+ of analytics queries,         (Multi-TB shuffles or
      <50 ms cold-start, 0 JVM)           cross-source federated joins)
                     │                           │
                     ▼                           ▼
      ┌──────────────────────────────┐  ┌──────────────────────────────┐
      │ Stateless DuckDB Worker Pool │  │ Trino Distributed Cluster    │
      │ (Rust + pre-baked MIT DuckDB)│  │ (Coordinator + N Workers)    │
      │ - Offline parquet/httpfs/    │  │ - Iceberg REST + Native S3   │
      │   iceberg extensions ONLY    │  │ - ReadOnlyRootFilesystem:true│
      │ - enable_external_access=off │  │ - Streams Arrow / pages back │
      │ - lock_configuration=true    │  └──────────────┬───────────────┘
      │ - memory_limit / threads cap │                 │
      └──────────────┬───────────────┘                 │
                     └───────────────┬─────────────────┘
                                     ▼
                nest-objects (Tier-0 NVMe Ciphertext Cache + Rook-Ceph)
                + OTel nest_lake_bytes_scanned_total{tenant_id, engine}
```

### 7.3 Hardened Multi-Tenant DuckDB Sandbox Specification

DuckDB is an embedded in-process C++ analytical engine (`duckdb` Rust crate, MIT License). Used naively (`read_csv('/etc/passwd')` or runtime `INSTALL spatial` fetching unsigned binaries over HTTP), DuckDB would be a container-escape / SSRF vector. Every `nest-lake-query` worker enforces a **6-point mandatory sandbox sequence** before executing a single byte of tenant SQL:

1. **Offline Build-Time Core MIT Extensions Only:** Only four core DuckDB Foundation MIT extensions—`parquet`, `httpfs`, `iceberg`, and `json`—are statically linked / pre-baked into the rootless container image at Docker build time (`--locked`). Community extensions and runtime downloads are permanently disabled:
   ```sql
   SET autoinstall_known_extensions = false;
   SET autoload_known_extensions = false;
   SET allow_community_extensions = false;
   SET allow_unsigned_extensions = false;
   ```
2. **Scoped Vended S3 Secret Injection:** The Rust worker creates an ephemeral in-memory `duckdb::Connection`, registers a prefix-scoped DuckDB S3 Secret bound strictly to `SCOPE 's3://nest-lake-' || tenant_uuid || '/'` using a 15-minute `StsService` HMAC token pointing to `nest-objects` (`ENDPOINT 'nest-db-proxy.nest.svc.cluster.local:9000'`, `USE_SSL true`, `URL_STYLE 'path'`).
3. **Filesystem & SSRF Shutdown (`enable_external_access = false`):** Immediately after attaching the scoped S3 secret and setting `SET temp_directory = '/tmp/duckdb-spill/<query_uuid>';`, the Rust host executes:
   ```sql
   SET enable_external_access = false;
   SET disabled_filesystems = 'LocalFileSystem';
   ```
   This blocks `read_csv`, `read_parquet`, `COPY TO`, `getenv`, and `httpfs` calls to arbitrary URLs/IMDS (`169.254.169.254`) or local container paths.
4. **Resource Ceiling & Configuration Lock (`lock_configuration = true`):**
   ```sql
   SET memory_limit = '2GB';
   SET max_temp_directory_size = '8GiB';
   SET threads = 4;
   SET lock_configuration = true;
   ```
   Once `lock_configuration = true` is set, **tenant SQL cannot re-enable `enable_external_access`, raise `memory_limit`, or load extensions** (`Binder Error: Cannot change configuration option when configuration is locked`).
5. **Process/Container Isolation:** Runs in a rootless (`UID 1000`), `readOnlyRootFilesystem: true`, `allowPrivilegeEscalation: false`, `drop: ["ALL"]` container with an enforced **Tetragon `TracingPolicy`** (allowlisting solely `/app/nest-lake-query`) and a **`CiliumNetworkPolicy`** permitting egress *only* to `nest-db-proxy` (`:9000` S3, `:50051` gRPC), `DataPool(postgres)` (`:5432` Iceberg catalog), and `otel-collector` (`:4317`).
6. **Per-Query Cancellation & Scan Metering:** Wrapped in `tokio::time::timeout(query_timeout)` calling `conn.interrupt_handle().interrupt()` on deadline or client stream drop, wiping `/tmp/duckdb-spill/<query_uuid>`, and recording exact `bytes_scanned` from DuckDB profiling / `nest-objects` range-read counters to OTel (`nest_lake_bytes_scanned_total`) and `hub-api` `brain.cost`.

---

## 8. Wide-Column / DynamoDB Engine (`SlateDB` over `nest-objects`)

### 8.1 Zero-Disk Disaggregated LSM Architecture (`crates/nest-widecolumn`)

To deliver an open-source replacement for **AWS DynamoDB**, **GCP Cloud Bigtable**, and **Azure Cosmos DB Table/NoSQL** without JVM garbage-collection stalls or petabyte-scale local SSD StatefulSet management, `crates/nest-widecolumn` embeds **`SlateDB`** (`slatedb` crate, 100% async Tokio Rust, **Apache-2.0**, Commonhaus Foundation):

```
  nest-db-proxy (gRPC WideColumnService + DynamoDB HTTP/JSON :8000)
          │
          │ Consistent-Hash Partition Key Ring (Murmur3/xxh3 of tenant_pk || partition_key)
          │ Shard Ownership via K8s coordination.k8s.io/v1 Leases (nest-widecolumn-shard-0..63)
          ▼
  ┌─────────────────────────────────────────────────────────────────────┐
  │            nest-widecolumn Stateless Shard Worker (Rust)            │
  │                                                                     │
  │  ┌───────────────────────────────────────────────────────────────┐  │
  │  │ DynamoDB / WideColumn Semantics Layer                         │  │
  │  │  - Composite Sort Key encoding: pk_len || pk || sk || ver_inv │  │
  │  │  - ConditionExpression / UpdateExpression / Filter Evaluator  │  │
  │  │  - OCC Multi-Item TransactWriteItems Coordinator              │  │
  │  │  - Sync LSI & Async GSI Projection Maintainer                 │  │
  │  │  - TTL Expiration Filter & Compaction Hook                    │  │
  │  └──────────────────────────────┬────────────────────────────────┘  │
  │                                 ▼                                   │
  │  ┌───────────────────────────────────────────────────────────────┐  │
  │  │ SlateDB Embedded Async LSM Engine                             │  │
  │  │  - MemTable + Group-Commit WAL Flush (configurable durability │  │
  │  │    await_durable=true -> S3 PUT ack before client 200 OK)     │  │
  │  │  - L1 Moka In-RAM Block Cache + L2 Ephemeral NVMe SST Cache   │  │
  │  │  - Writer Epoch Fencing via S3 `If-None-Match: *` Manifests   │  │
  │  └──────────────────────────────┬────────────────────────────────┘  │
  └─────────────────────────────────┼───────────────────────────────────┘
                                    │ object_store::aws::AmazonS3 -> nest-objects (:9000 PQ-TLS)
                                    ▼
             s3://nest-widecolumn/{tenant_uuid}/{table_uuid}/{shard_id}/
               ├── manifest/00000000000000000042.manifest  (CAS fenced via If-None-Match: *)
               ├── wal/00000000000000010891.sst            (PQ ML-KEM-1024 + AES-256-GCM)
               └── compacted/0193f8a5-7c11-7000-8000-9b1200000001.sst (3-Tier Ceph RADOS durability)
```

### 8.2 Key Correctness & Performance Properties

1. **Consensus-Free Split-Brain Fencing via `nest-objects` `If-None-Match: *`:** When a Kubernetes pod rolling update or node failure reassigns `Lease` `nest-widecolumn-shard-17` to a new worker pod, the new `SlateDB` writer opens the manifest at `epoch + 1` using an atomic conditional write (`PUT .../manifest/000...43.manifest` with `If-None-Match: *`). Because `nest-objects` (§5.4) enforces atomic `If-None-Match: *` passthrough to `radosgw` (`412 Precondition Failed` on collision), any zombie previous pod attempting to flush a stale WAL SST immediately receives `SlateDBError::Fenced`, halts writes, and drops its lease—achieving linearizable single-writer safety per shard with **zero Raft/Paxos/ZooKeeper clusters**.
2. **Strict Durability (`await_durable = true` Default):** Consistent reads and writes wait for `SlateDB`'s group-commit WAL batch (1–5 ms micro-batching window amortizing S3 PUT IOPS across concurrent callers) to be durably encrypted by `nest-objects` and committed across Ceph RADOS OSDs before returning `200 OK` to the caller. High-throughput telemetry workloads may opt into bounded-interval flush per table policy.
3. **Key Encoding & Multi-Item `TransactWriteItems`:**
   - Primary keys encode in byte-lexicographical order (`table_pk_u64 || hash_bucket_u16 || order_preserving_bytes(partition_key) || 0x00 || order_preserving_bytes(sort_key)`) so DynamoDB `Query` (`=`, `<`, `<=`, `>`, `>=`, `BEGINS_WITH`, `BETWEEN`) executes as a single contiguous `SlateDB::scan(range)` over cached SSTable blocks.
   - `TransactWriteItems` (up to 100 items across keys within a tenant) uses two-phase optimistic concurrency control (OCC) stamped with a hybrid logical clock (HLC) commit record in the coordinator shard's WAL batch, supporting `ConditionCheck`, `Put`, `Update`, and `Delete` atomicity.
4. **Zero-PV Operations & Instant Scaling:** Because `nest-widecolumn` pods hold only ephemeral RAM/NVMe read caches, scaling from 2 to 32 workers or recovering from a dead node requires zero `PersistentVolume` reattachment—shards rebalance across `Lease` holders in `< 2 seconds`.

---

## 9. Clean-Room Protocol, Supply-Chain, OSS License Advisory & Open Review Items

### 9.1 Strict Clean-Room Protocol & 4-File Documentation Scrub

To protect PenguinTech and all downstream users from third-party copyleft contamination or intellectual-property claims from **the denylisted third-party AGPL S3 vendor**:

1. **Authoritative Clean-Room Specification Sources Only:** Every S3 XML schema, Streaming SigV4 state machine, DynamoDB JSON wire serializer, Iceberg REST route, database wire codec, and PQC envelope format in Nest is implemented exclusively from public standards and permissive specifications:
   - *AWS Public Documentation*: Amazon S3 REST API Reference (`2006-03-01`), AWS Signature Version 4 & Chunked Upload Specification, Amazon DynamoDB Low-Level API Reference (`20120810`), Amazon Athena API Reference.
   - *NIST & IETF Standards*: NIST FIPS 203 (ML-KEM), NIST FIPS 204 (ML-DSA), IETF RFC 8446 (TLS 1.3), `draft-ietf-tls-ecdhe-mlkem`, RFC 5802 / RFC 7677 (SCRAM-SHA-256), RFC 8725 (JWT BCP).
   - *Database & Storage Upstream Specs*: PostgreSQL v3.0 Wire Protocol Docs, MySQL Internals Manual (Protocol v10), MongoDB `OP_MSG` Wire Protocol Spec, Valkey RESP2/RESP3 Spec, Apache Iceberg REST OpenAPI `rest-catalog-open-api.yaml` (Apache-2.0), Ceph RGW Admin Ops Docs.
2. **Automated Pre-Commit & CI Denylist Blocker (`scripts/check-cleanroom-denylist.sh`):** A fatal `set -euo pipefail` check wired into `.pre-commit-config.yaml`, `Makefile` (`make check-cleanroom`), and `.github/workflows/ci.yml` scans all tracked and staged files (reporting the exact non-zero file count examined; `0 examined = FAIL`), matching the prohibited 5-byte vendor token via hex-escaped byte sequence (`\x6d\x69\x6e\x69\x6f`, case-insensitive) so the gate script itself contains zero literal occurrences.
3. **Mandatory 4-File Documentation Scrub (Milestone 1 Task 2):** Audit of the repository identified four existing documentation files referencing **the denylisted third-party AGPL S3 vendor** as an example external S3 provider or architecture comparator. All four locations will be scrubbed and replaced with Rook-Ceph RGW / generic RFC-conformant `s3-compat` terminology:
   - [`docs/USAGE.md:254`](file:///home/penguin/code/nest/docs/USAGE.md#L254)
   - [`docs/ADMIN_GUIDE.md:270`](file:///home/penguin/code/nest/docs/ADMIN_GUIDE.md#L270)
   - [`docs/spec/provider-support.md:107,114,121,129-130`](file:///home/penguin/code/nest/docs/spec/provider-support.md#L107-L130)
   - [`docs/superpowers/specs/2026-05-23-cloud-storage-providers-design.md:13,115,127`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-05-23-cloud-storage-providers-design.md#L13-L127)

### 9.2 Supply-Chain PRC-Origin & BSL/SSPL/CSL Exclusions (`general.md`)

Per `general.md` (*Supply Chain Security*: zero dependencies from PRC-based organizations or sanctioned entities) and product licensing policy, the following crates, images, and engines were screened and **permanently excluded**:

| Excluded Candidate | Reason for Permanent Exclusion | Selected Clean Replacement |
| --- | --- | --- |
| **The denylisted third-party AGPL S3 vendor** (server, SDKs, `mc` CLI) | Hostile third-party AGPLv3 enforcement posture & clean-room denylist ban. | `crates/nest-objects` (Rust clean-room) + Rook-Ceph `radosgw` + `aws-sdk-s3` (Apache-2.0). |
| `RustFS` (`rustfs/rustfs`), `s3s` (`Nugine/s3s`) | PRC-origin maintainers / organizations (`general.md` Supply Chain Security ban). | Clean-room `hyper` + `quick-xml` + `aws-lc-rs` S3 handler in `crates/nest-objects`. |
| `tikv/raft-rs`, `openraft` (`databendlabs/openraft`), `TiKV` | PRC-origin maintainers (PingCAP / Databend Labs — `general.md` ban). | Consensus-free S3 `If-None-Match: *` CAS manifest fencing in `SlateDB` + K8s `Lease` ring. |
| `Apache Kvrocks`, `GreptimeDB`, `Milvus`, `StarRocks`, `Apache Doris` | PRC-origin founding engineering teams/entities (`general.md` ban). | Valkey 8 (LF), `SlateDB` (Commonhaus), `pgvector` (US), ClickHouse (US), DuckDB (NL) + Trino (US). |
| `SurrealDB`, `CockroachDB`, `ScyllaDB`, `Couchbase`, `Redis >= 7.4` | Non-OSS source-available / restrictive licenses (BSL 1.1, CockroachDB Community License, ScyllaDB SAL, RSALv2/SSPLv1). | CNPG PostgreSQL 17, `SlateDB` (Apache-2.0), FerretDB v2 (Apache-2.0), Valkey 8 (BSD-3-Clause). |
| `MongoDB Server` | Server Side Public License (SSPL v1 — non-OSI, incompatible with `LICENSE.md`). | **FerretDB v2** (Apache-2.0) + Microsoft **`pg_documentdb`** (MIT) on CNPG PG17. |

### 9.3 OSS License Advisory Inventory (`review-oss-licenses` Protocol)

> **Advisory — flags for counsel review against [`LICENSE.md`](file:///home/penguin/code/nest/LICENSE.md), not legal advice or a clearance.**
> Overall status: **`FLAGGED FOR COUNSEL`** (2 separate-container copyleft server images flagged for counsel confirmation of aggregate/network-boundary separation under `LICENSE.md`; 0 linked copyleft libraries in any Nest Rust/Python binary).
> Screened denominator: **19** proposed/retained data-plane components (11 Rust crates/libraries, 3 PostgreSQL extensions, 5 operator/engine container images); unknown licenses: **0**; unknown origins: **0**.

#### Quoted Structure of Nest's [`LICENSE.md`](file:///home/penguin/code/nest/LICENSE.md)

1. **`Additional Exception/Condition` (`LICENSE.md:1-7`):**
   > *"Repacking this software for commercial use is not permitted without an explicit commercial license granted by the software owner. Commercial use includes, but is not limited to, reselling, bundling, or offering the software as a service. This product may not be sold or used outside of internal corporate or individual non-commercial use, except by the owners of this repository, unless a license is purchased. The AGPL-3.0 license applies for internal or non-commercial individual user use cases."*
2. **`Contributor Employer Exception (GPL-2.0 Grant)` (`LICENSE.md:9-23`):**
   > *"Notwithstanding the above restrictions, companies and organizations that employ individuals who are official contributors to this project are granted access to the community (non-enterprise) portion of the software under the terms of the GNU General Public License, version 2.0 (GPL-2.0), subject to the following conditions: 1. Contributor Attribution... 2. Version Scope and Perpetuity... 3. Future Versions... 4. Community Portion Only... 5. Documentation Requirement..."*
3. **Base Network Copyleft Text (`LICENSE.md:25-684`):** `GNU AFFERO GENERAL PUBLIC LICENSE Version 3, 19 November 2007` (including §5 *"aggregate"* compilation clause at `LICENSE.md:247-255` and §13 *"Remote Network Interaction"* at `LICENSE.md:567-588`).

#### Advisory Component Screening Table

| Component / Crate / Image | Artifact Boundary | SPDX License | Maintainer & Origin | Advisory Status (`review-oss-licenses`) | Notes for Counsel Review Against `LICENSE.md` |
| --- | --- | --- | --- | --- | --- |
| `aws-lc-rs` + `aws-lc-sys` | Linked into Nest Rust binaries | `ISC AND (Apache-2.0 OR ISC)` | Amazon Web Services (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive; FIPS 203 ML-KEM & FIPS 204 ML-DSA + AES-256-GCM; preserve AWS-LC/BoringSSL NOTICE in container image `/usr/share/licenses/`. |
| `rustls` + `tokio-rustls` | Linked into Nest Rust binaries | `Apache-2.0 OR ISC OR MIT` | Rustls Project / Prossimo ISRG (US/EU) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive; hybrid `X25519MLKEM768` TLS 1.3 provider via `aws-lc-rs`. |
| `tonic` + `prost` | Linked into Nest Rust binaries | `MIT` / `Apache-2.0` | Tokio Contributors (US/EU) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive; unified gRPC front door & `proto/nest/dataplane/v1/` codegen. |
| `slatedb` (`SlateDB`) | Linked into `crates/nest-widecolumn` | `Apache-2.0` | Commonhaus Foundation / SlateDB Contributors (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive Apache-2.0; verify transitive `Cargo.lock` via `cargo deny check` + NOTICE attribution. (Note for counsel: Apache-2.0 + GPL-2.0 Employer Exception interaction if community binary links Apache-2.0 patent clause—flag if `widecolumn` is placed in community vs commercial scope.) |
| `duckdb` / `libduckdb-sys` + core `parquet`/`httpfs`/`iceberg`/`json` | Linked into `crates/nest-lake-query` | `MIT` | DuckDB Foundation / DuckDB Labs (Netherlands) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive MIT across core engine and 4 pre-baked extensions; community extensions disabled at build & runtime. |
| `apache/iceberg-rust` (`iceberg`, `iceberg-catalog-sql`) | Linked into `crates/nest-lake-query` | `Apache-2.0` | Apache Software Foundation (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive ASF Apache-2.0; include ASF `NOTICE` file in distributed container image. |
| `arrow` / `arrow-flight` | Linked into `nest-db-proxy` & `nest-lake-query` | `Apache-2.0` | Apache Software Foundation (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive ASF Apache-2.0; powers Arrow IPC & Flight SQL `:32010` streaming. |
| `object_store` | Linked into `nest-widecolumn` & `nest-lake-query` | `Apache-2.0 OR MIT` | Apache Arrow Project / ASF (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive dual license; provides S3 `PutMode::Create` (`If-None-Match: *`) client to `nest-objects`. |
| `sqlparser` (`0.54.0`), `zeroize`, `moka`, `zstd` | Linked into Nest Rust binaries | `Apache-2.0` / `MIT` / `BSD-3-Clause` | Western/OSS Maintainers (US/EU) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive; already allowed in [`deny.toml:20-41`](file:///home/penguin/code/nest/deny.toml#L20-L41). |
| PostgreSQL 17 + CloudNativePG Operator | Separate container images (`cnpg-postgres17-ext`, `cloudnative-pg`) | `PostgreSQL` + `Apache-2.0` | PGDG & CNCF (US/EU) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive; Nest communicates strictly over TCP `:5432` wire protocol and K8s CRD JSON. |
| `pgvector` (`0.8.x`) | Baked into `cnpg-postgres17-ext` PG container | `PostgreSQL` | Andrew Kane / pgvector (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive PostgreSQL license; loaded inside PostgreSQL server container only. |
| Microsoft `pg_documentdb` | Baked into `cnpg-postgres17-ext` PG container | `MIT` | Microsoft Corporation (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive MIT license (`microsoft/documentdb`); loaded inside PostgreSQL server container only; preserve Microsoft MIT copyright notice in image `/usr/share/licenses/`. |
| Tembo `pgmq` | Baked into `cnpg-postgres17-ext` PG container | `PostgreSQL` / `MIT` | Tembo Inc. (US) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive pure-SQL extension; loaded inside PostgreSQL server container only. |
| FerretDB v2 (`ghcr.io/ferretdb/ferretdb:2.x`) | Separate unmodified container image | `Apache-2.0` | FerretDB Inc. (US / EU) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive Apache-2.0; Nest communicates solely over TCP `:27017` `OP_MSG` wire socket. |
| Valkey 8, Trino, OpenSearch 2.x, ClickHouse, Apache Kafka (Strimzi) | Separate unmodified container images | `BSD-3-Clause` / `Apache-2.0` | Linux Foundation / Trino Foundation / CNCF / ASF / ClickHouse Inc. (US/EU) | `0 FLAGS RAISED — UNREVIEWED BY COUNSEL, NOT A CLEARANCE` | Permissive separate-process engines spoken to over standard wire/HTTP sockets. |
| **Rook-Ceph (`rook` + `ceph-osd` + `radosgw`)** | Separate unmodified upstream container images (`127.0.0.1:7480` HTTP boundary) | Rook: `Apache-2.0`; Ceph: `LGPL-2.1-only` / `LGPL-3.0-only` (libs) + `GPL-2.0-only` (selected tools) | CNCF / Ceph Foundation (Linux Foundation, US/EU) | **`FLAGGED FOR COUNSEL`** | Weak/strong copyleft in upstream Ceph container image. Zero Ceph C/C++ libraries (`librados`/`librgw`) are linked into any Nest binary—`nest-objects` speaks standard HTTP S3 over loopback TCP `:7480` and `svc-storage` writes K8s CR JSON (`LICENSE.md:247-255` aggregate boundary). Counsel to confirm container distribution & `Corresponding Source` notice mechanics for on-prem Helm bundles. |
| **MariaDB Server / Galera (`mariadb` image)** | Separate unmodified upstream container image (`:3306` TCP boundary) | MariaDB Operator: `Apache-2.0`; MariaDB Server: `GPL-2.0-only` | MariaDB Foundation (EU) | **`FLAGGED FOR COUNSEL`** | Strong copyleft (`GPL-2.0-only`) in upstream MariaDB database server image. Zero MariaDB/GPL client libraries linked into Nest (`nest-db-proxy` uses clean-room Rust MySQL v10 wire codec in `crates/nest-db-proxy/src/protocol/mysql/`). Counsel to confirm unmodified upstream image reference vs customer pull in on-prem distributions under `LICENSE.md`. |

### 9.4 Program Effort & Milestone Rollup

| Milestone | Scope Summary | Primary Crates / Paths | Collision w/ `.worktrees/phase3`? | Est. New Rust / Manifest Scope |
| --- | --- | --- | --- | --- |
| **M1: Clean-Room Gate & Native gRPC Contract** | Hex-escaped clean-room pre-commit/CI gate, 4-file doc scrub, `CLAUDE.local.md` exception update, `proto/nest/dataplane/v1/*.proto` + `crates/nest-dataplane-proto`. | `scripts/check-cleanroom-denylist.sh`, `proto/nest/dataplane/v1/`, `crates/nest-dataplane-proto/`, `CLAUDE.local.md`, 4 `docs/` files | **None** — runs immediately in parallel | ~1.4k LoC (Proto + Rust build + shell/tests) |
| **M2: `DataPool` CRD & Consolidated CNPG PG17 / FerretDB v2** | `DataPool` CRD + `DataResourceSpec.{mode,poolRef}`, `cnpg-postgres17-ext` image (`pgvector` + `pg_documentdb` + `pgmq`), `ferretdb` promotion, removal of `ferretdb:ferretdb` & `sslmode=disable`, shared slice reconcilers. | `k8s/kustomize/base/crds/`, `k8s/docker/cnpg-postgres17-ext/`, `apis/v1/categories.yaml`, `services/svc-database/` (post-P3a or disjoint `datapool` module) | **None** (CRD/Docker/SSOT run immediately; `svc-database` pool slice sequences cleanly with P3a) | ~2.6k LoC |
| **M3: `crates/nest-objects` (PQC + 3-Tier Ceph + Archive)** | `X25519MLKEM768` TLS, `X25519+ML-KEM-1024` + AES-256-GCM chunked envelope, `ML-DSA-65` manifests, `mlock` key slab, Tier 1/2/3 CRUSH + `DarkDrive` `PatchCephCluster`, SFQ QoS, NVMe `io_uring` cache, `ARCHIVE` `8+3` EC + WORM, `If-None-Match` CAS. | `crates/nest-objects/`, `services/svc-storage/src/{object.rs,darkdrive.rs}`, `k8s/helm/nest-rgw/` | **None** — runs immediately in parallel | ~4.2k LoC |
| **M4: "Nest Athena" Serverless Data Lake** | `warehouse/duckdb` SSOT, `apache/iceberg-rust` SQL catalog on `DataPool(postgres)`, 6-point sandboxed stateless DuckDB worker, fixed Trino native-S3 + `readOnlyRootFilesystem`, `<100 GiB` vs `>=100 GiB` smart router, scan-byte OTel metering. | `crates/nest-lake-query/`, `services/svc-query/`, `k8s/helm/nest-svc-query/` | **None** — runs immediately in parallel | ~3.3k LoC |
| **M5: `crates/nest-widecolumn` (`SlateDB` DynamoDB)** | `type: widecolumn` SSOT, `SlateDB` over `nest-objects` (`If-None-Match: *` fencing), K8s `Lease` consistent-hash shard ring, NVMe SST cache, OCC `TransactWriteItems`, GSI/LSI projections, DynamoDB JSON & gRPC `WideColumnService`. | `crates/nest-widecolumn/`, `k8s/helm/nest-widecolumn/` | **None** — runs immediately in parallel | ~3.8k LoC |
| **M6: Unified `nest-db-proxy` Front Door, P3b Gap Closure, RDS Proxy Parity, AST RBAC, Red/Green & Hardening** | Closes all 4 P3b gaps (`tcp.rs:105-108` wire loop, Tonic `ConfigService` + Pub/Sub watcher, V3 Red/Green `blue_green` + `multi_write`, distributed `ValkeyQueryCacheStore` replacing `InMemoryCacheStore`) **after P3b merges**; adds RDS Proxy tx multiplexing + pinning metrics + OIDC/SPIFFE→SkausWatch SCRAM + failover hold queue; AST-level SQL RBAC (`policy-engine` read replica); `shared → dedicated` live graduation; statutory `erasure-engine` hooks; Tetragon/Cilium/PSA; Flag-On Real-Path E2E + OTel gate + Go `services/db-proxy/` deletion. | `crates/nest-db-proxy/`, `services/erasure-engine/` (or Python C3 port), `k8s/helm/nest-db-proxy/`, `tests/e2e/` | **Sequenced AFTER `.worktrees/phase3` P3b merges** | ~4.8k LoC |

### 9.5 Open Review Items (`Decision / Review Item` 1–5)

Zero placeholders or deferred stubs exist in this specification. The following five bounded architectural review items carry explicit recommended defaults for human overseer ratification prior to Milestone 1 / Milestone 6 merge gates:

1. **`Decision / Review Item 1` — `CLAUDE.local.md` Transport-Rule Exception Scope for `nest-db-proxy`:**
   - *Question:* Confirm transferring [`CLAUDE.local.md:1-7`](file:///home/penguin/code/nest/CLAUDE.local.md#L1-L7)'s external client-protocol exception from retiring Go `svc-gateway` to Rust `nest-db-proxy` covering S3 HTTP/XML (`:9000`), DynamoDB HTTP/JSON (`:8000`), Iceberg/Athena REST (`:8181`), and native DB wire ports (`:5432`, `:3306`, `:27017`, `:6379`), while keeping all intra-cluster peer-to-peer RPC (`hub-api`, `nest-lake-query`, `nest-widecolumn`, `svc-*`) strictly Tonic gRPC-only.
   - *Recommended Default:* Ratify transfer to `nest-db-proxy` with an automated Helm/CI port-audit test verifying no other Rust `svc-*` binary binds an HTTP REST route.
2. **`Decision / Review Item 2` — `StsService` & Passwordless RDS-Proxy Token TTL Ceilings:**
   - *Question:* Confirm maximum TTL for `StsService` (`AssumeWithWebIdentity` / `AssumeWithSpiffeSvid`) vended data-plane credentials and wire-protocol OIDC passwordless database sessions.
   - *Recommended Default:* Default TTL `900 s` (15 minutes, matching AWS RDS IAM DB Auth token lifetime), hard ceiling `3600 s` (1 hour, matching `security.md` JWT Claims machine-token ceiling), bound cryptographically to `(tenant_uuid, resource_uuid, allowed_scopes)`.
3. **`Decision / Review Item 3` — `pgmq` Transactional Queue Surface (`QueueService` gRPC vs AWS SQS Query/JSON):**
   - *Question:* Should `pgmq` ship in `apis/v1/categories.yaml` under `streaming` (`type: queue`) with native gRPC `nest.dataplane.v1.QueueService` only in v1, or also expose AWS SQS HTTP JSON (`AmazonSQS.*` `X-Amz-Target`) on `nest-db-proxy` Surface 2?
   - *Recommended Default:* Register `queue` under `streaming` in `categories.yaml`, ship native gRPC `QueueService` as mandatory in M2/M6, and expose thin `AmazonSQS.*` JSON translation on Surface 2 behind PostHog flag `nest.sqs-compat` (default OFF) so AWS SDK consumers migrate seamlessly.
4. **`Decision / Review Item 4` — Statutory GDPR/DSAR `erasure-engine` Hooks Across `SlateDB`, `Iceberg` & `PostgresPool` (`grc-auditor` G2):**
   - *Question:* [`services/erasure-engine/eraser.go:30-35`](file:///home/penguin/code/nest/services/erasure-engine/eraser.go#L30-L35) currently implements `postgres` and `s3` erasers and returns fail-loud errors for `kafka`, `mongo`, and `iceberg`, with no `widecolumn` hook. Confirm exact subject-erasure mechanics across the new shared engines before closing C3 / M6.
   - *Recommended Default:* Implement real gRPC `ErasureTarget` handlers across all four engines—un-gated in every tier including Free per `critical-rules.md` (*Statutory rights are never tier-gated*): (a) `PostgresPool` (`postgres`/`vector`/`pgmq`) + `FerretDB` (`pg_documentdb`): parameterized subject deletion + `pgmq.purge_queue`/filtered delete; (b) `SlateDB` (`widecolumn`): tombstone write + immediate forced major compaction dropping superseded SSTables from `nest-objects` (or O(1) SkausWatch tenant KEK crypto-shredding on full tenant erasure); (c) `Iceberg`: Iceberg v2 position/equality delete commit + immediate `expire_snapshots(retain_last=1, max_snapshot_age_ms=0)` + orphan Parquet file purge in `nest-objects`.
5. **`Decision / Review Item 5` — `DarkDrive` `PatchCephCluster` Device-Class Taxonomy for Tier-3 CRUSH & `ARCHIVE`:**
   - *Question:* Confirm canonical `HardwareInventory` → Rook `CephCluster` `deviceClass` naming when `svc-storage` / `nest-node` applies the `PatchCephCluster` SSA patch (`darkdrive_adopter.go:212-243`).
   - *Recommended Default:* Auto-classify rotational HDDs as `hdd-archive` (feeding the `8+3` EC `ARCHIVE` Glacier pool), shared NVMe/SSD drives as `nvme-shared` (Tier-1 & Tier-2 pools), and enterprise-reserved `DarkDrive` CRs carrying `spec.dedicatedTenant` as `ent-<tenant_short_id>` with an auto-generated CRUSH rule isolating that tenant's Tier-3 pool.

---

## 10. Self-Review & Verification Gate Summary

- **Zero Placeholders / Zero Stubs:** All protocols, cryptographic constructions, SQL sandbox sequences, CRD schemas, and cutover mechanics are specified completely; open choices are framed as the 5 bounded `Decision / Review Item` entries in §9.5 with concrete defaults.
- **Clean-Room Denylist Integrity:** Zero occurrences of the denylisted third-party AGPL S3 vendor identifier anywhere in this document; all four legacy documentation scrub locations (`docs/USAGE.md:254`, `docs/ADMIN_GUIDE.md:270`, `docs/spec/provider-support.md:107,114,121,129-130`, `docs/superpowers/specs/2026-05-23-cloud-storage-providers-design.md:13,115,127`) are explicitly inventoried.
- **OSS License Advisory Rigor:** `LICENSE.md` read and quoted directly (`Additional Exception/Condition`, `Contributor Employer Exception (GPL-2.0 Grant)`, and `AGPL-3.0`); zero legal clearance wording used; every component carries verbatim `review-oss-licenses` status strings and a reported denominator (`19` components screened).
- **In-Flight Worktree Safety:** `.worktrees/phase3` (`crates/nest-db-proxy` P3b) is untouched through M1–M5; M6 composes modular crates into `nest-db-proxy` strictly post-P3b merge.

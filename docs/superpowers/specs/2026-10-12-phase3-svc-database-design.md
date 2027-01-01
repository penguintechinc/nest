# Phase 3: `svc-database` (Rust) & `nest-db-proxy` Dataplane — Design

**Date:** 2026-10-12
**Status:** Design (draft for review)
**Author:** justin@penguintech.io (with Claude)
**Program spec:** `docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md` §4 P3 · **Reference pattern:** `docs/superpowers/specs/2026-10-10-phase1-svc-streaming-design.md`
**Scope:** In-line database proxy (`services/db-proxy`, 17.1k Go LoC) + database reconciler slice of `k8s-controller` ported to Rust.

---

## 1. Problem & Goal

`services/db-proxy` is the single largest Go service (~17.1k LoC) and the core in-line dataplane component of Nest. It sits directly in the line of traffic between client applications and tenant databases (PostgreSQL, MySQL, Redis/Valkey). It handles wire-protocol framing, SCRAM-SHA-256 authentication, SQL injection filtering, query-result caching, and transparent read/write splitting.

**Goal:** Complete retirement of Go in `services/db-proxy` by building:

1. `crates/nest-db-proxy`: A pure-Rust asynchronous wire-protocol proxy library.
2. `services/svc-database`: The consolidated Rust service image hosting the `nest-db-proxy` data-path and the `database` category reconcilers (`postgres`, `mariadb`, `mysql`, `keyvalue`, `timeseries`, `vector`, `rockfs`).
3. Seamless zero-downtime cutover via shadow reads, AST diffing, and Envoy/iptables fallback bypass.

---

## 2. Scope & Inventory

### 2.1 Go Units Retired in Phase 3

| Go Unit                         | Current Path                                              | ~LoC | Role in Go                              | Target in Rust                             |
| ------------------------------- | --------------------------------------------------------- | ---- | --------------------------------------- | ------------------------------------------ |
| db-proxy core & handlers        | `services/db-proxy/internal/handlers/`                    | 6.8k | Framing, proxy loop, TCP, session state | `crates/nest-db-proxy/src/handlers/`       |
| Wire protocols & auth           | `services/db-proxy/internal/protocol/`                    | 4.2k | PG v3.0, MySQL v10, Redis RESP, SCRAM   | `crates/nest-db-proxy/src/protocol/`       |
| Query routing & splitting       | `services/db-proxy/internal/routing/`                     | 1.8k | Read/write split, replica selection     | `crates/nest-db-proxy/src/routing/`        |
| Security & SQL heuristics       | `services/db-proxy/internal/security/`                    | 1.2k | SQL injection checks, blocked tables    | `crates/nest-db-proxy/src/security/`       |
| Result caching & pools          | `services/db-proxy/internal/cache/`, `pool/`              | 1.9k | Redis caching, connection pools         | `crates/nest-db-proxy/src/cache/`, `pool/` |
| Config & gRPC / XDP             | `services/db-proxy/internal/config/`, `grpc/`, `net_*.go` | 1.2k | Dynamic config bus, XDP net driver      | `crates/nest-db-proxy/src/config/`, `net/` |
| DB reconcilers (k8s-controller) | `services/k8s-controller/.../database/`                   | 3.5k | Reconciles CNPG, MariaDB Galera, Valkey | `services/svc-database/src/reconcilers/`   |

**Total Go LoC Retired:** ~20.6k (17.1k `db-proxy` + 3.5k reconcilers).

### 2.2 Slicing Decision: P3a vs P3b

To maintain velocity without risking cross-cutting dependencies, Phase 3 is decoupled into two cleanly separated crates:

- **P3a (`svc-database` reconcilers)**: Focuses on Kubernetes CRD reconciliation (`postgres`, `mysql`, `valkey`) using `kube-rs`. Provisioning CNPG clusters, Galera clusters, and provisioning database read replicas.
- **P3b (`nest-db-proxy` data plane)**: The pure in-line wire proxy running as a standalone Tokio binary (or co-located container) handling TCP client traffic.

---

## 3. Architecture & Wire Protocols

```
  CLIENT APPLICATIONS (psql, mysql-client, redis-cli, ORMs)
                │
                │ TLS / Plain TCP
                ▼
  ┌─────────────────────────────────────────────────────────────┐
  │                 nest-db-proxy (Rust / Tokio)                │
  │                                                             │
  │  ┌───────────────────────────────────────────────────────┐  │
  │  │ Listener & Stream Framing (tokio_util::codec)         │  │
  │  │  - PostgreSQL v3.0 Parser                             │  │
  │  │  - MySQL HandshakeV10 / Packet Framing                │  │
  │  │  - Redis RESP2 / RESP3 Codec                          │  │
  │  └──────────────────────────┬────────────────────────────┘  │
  │                             │                               │
  │  ┌──────────────────────────▼────────────────────────────┐  │
  │  │ Authentication Handshake Engine                       │  │
  │  │  - SCRAM-SHA-256 (RFC 5802 / 7677 via ring)           │  │
  │  │  - MD5 / Cleartext / mysql_native_password            │  │
  │  └──────────────────────────┬────────────────────────────┘  │
  │                             │                               │
  │  ┌──────────────────────────▼────────────────────────────┐  │
  │  │ Query Inspection & AST Classifier                     │  │
  │  │  - sqlparser-rs / Dialect Lexer                       │  │
  │  │  - Statement Tagging: Read vs Write                   │  │
  │  │  - Session-Pinning State Machine                      │  │
  │  │  - Embedded Security & Policy Checks                  │  │
  │  └──────────────┬─────────────────────────┬──────────────┘  │
  │                 │ Cache Hit               │ Cache Miss      │
  │                 ▼                         ▼                 │
  │         ┌───────────────┐         ┌──────────────┐          │
  │         │  Query Cache  │         │ Router Engine│          │
  │         │(Redis/Valkey) │         └───────┬──────┘          │
  │         └───────────────┘                 │                 │
  └───────────────────────────────────────────┼─────────────────┘
                                              │
                      ┌───────────────────────┴───────────────────────┐
                      │ Writes / Session Pinned                       │ Reads (Split)
                      ▼                                               ▼
         ┌───────────────────────────┐                 ┌───────────────────────────┐
         │       PRIMARY NODE        │                 │       READ REPLICA        │
         │  (CNPG Primary / Galera)  │                 │  (CNPG Replica / Galera)  │
         └───────────────────────────┘                 └───────────────────────────┘
```

### 3.1 PostgreSQL Wire Protocol Engine

- **Framing**: `tokio_util::codec::Decoder` implementing message framing: 1-byte message type identifier (`'Q'`, `'P'`, `'B'`, `'E'`, `'D'`, `'S'`, etc.) + 4-byte big-endian packet length. Startup messages lack the 1-byte type header (first 4 bytes are length, followed by protocol version `0x00030000` or SSLRequest `80877103`).
- **Authentication**:
  - SCRAM-SHA-256: Handles `AuthenticationSASL` (client-first-message, server-first-message nonce parsing, client-final-message proof generation using PBKDF2 with SHA-256 via `ring`, server-final-message signature validation).
  - Cleartext & MD5: Implements standard PostgreSQL MD5 salt hashing (`md5(md5(password + user) + salt)`).
- **Extended Query Protocol**: Handles `Parse` (`'P'`), `Bind` (`'B'`), `Execute` (`'E'`), and `Sync` (`'S'`) packets. Ensures named prepared statements and portal states pin the connection to the primary.

### 3.2 MySQL Wire Protocol Engine

- **Framing**: 3-byte little-endian packet length + 1-byte sequence ID + payload. Handles packet splitting when payload exceeds $2^{24}-1$ bytes (16MB).
- **Handshake & Auth**:
  - `HandshakeV10` generation with server capability flags (`CLIENT_PROTOCOL_41`, `CLIENT_SECURE_CONNECTION`, `CLIENT_PLUGIN_AUTH`).
  - `HandshakeResponse41` parsing.
  - Authentication plugin negotiation for `mysql_native_password` (SHA1 XOR handshake) and `caching_sha2_password`.
- **Command Handling**: `COM_QUERY` (0x03), `COM_STMT_PREPARE` (0x16), `COM_STMT_EXECUTE` (0x17), `COM_QUIT` (0x01).

### 3.3 Redis RESP2 / RESP3 Engine

- Lightweight parser for simple strings (`+`), errors (`-`), integers (`:`), bulk strings (`$`), and arrays (`*`).
- Transparent pass-through with command inspection (`GET`, `MGET`, `HGET` vs `SET`, `DEL`, `HSET`).

---

## 4. Query Analysis, AST Classification & Read/Write Splitting

### 4.1 AST Lexing & Classification

- Rather than naive regex or prefix matching, `nest-db-proxy` utilizes `sqlparser-rs` with PostgreSQL and MySQL dialect overrides.
- **Classification Rules**:
  1. **Read Candidate**: `SELECT ...` (without `FOR UPDATE` or `FOR SHARE`), `EXPLAIN ...`, `SHOW ...`.
  2. **Write Statement**: `INSERT`, `UPDATE`, `DELETE`, `CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `SELECT ... FOR UPDATE`.
  3. **Session-Pinning Statement**: Any query executing `SET ...`, `PREPARE ...`, `DECLARE ...`, temporary table manipulation, `USE <db>`, or entering a transaction (`BEGIN`, `START TRANSACTION`) pins all subsequent queries on that client connection to the **Primary** until connection reset or `DISCARD ALL` / `ROLLBACK`.

### 4.2 Replica Lag Gating & Degradation

- **Target Topology**: Direct connection to CNPG read replica service or Galera follower nodes.
- **Health & Lag Checker**:
  - A background Tokio task runs `SELECT pg_last_xact_replay_timestamp()` (Postgres) or `SHOW SLAVE STATUS` (MySQL) every 1–2 seconds.
  - Bounded staleness budget: Configured via `DBPROXY_MAX_REPLICA_LAG_MS` (default 5000ms).
  - If replica lag exceeds budget or the replica connection fails, the proxy transparently falls back to routing reads to the Primary.
  - **Single-Node / Free-Tier Support**: If no read replica is defined in the configuration, 100% of queries route to the primary without warning or degraded status.

---

## 5. Security Filtering & Query Caching

### 5.1 SQL Injection & Statement Security

- Pre-execution AST validation checks against tenant security policies:
  - Disallow destructive DDL (`DROP DATABASE`, `DROP TABLE`) unless connection has `admin:ddl` privilege.
  - SQL injection heuristic filters (tautologies like `'1'='1'`, stacked comments).
  - Multi-tenant schema/table isolation: verifies that table access matches the authenticated tenant prefix (`tenant_<uuid>_*`).

### 5.2 Result Caching & Invalidation

- Read queries eligible for caching (`SELECT` queries with cacheable hint or registered read pattern) check a tenant-isolated Redis/Valkey cache.
- Table-tag invalidation: When a write statement (`UPDATE`, `INSERT`, `DELETE`) targets table `users`, all cache keys tagged with `table:users` are invalidated via Redis scan/pipelining.

---

## 6. Cutover & De-Risking Protocol

The database proxy sits in the critical line of customer data traffic. Cutover adheres to the strict de-risking methodology:

1. **AST / Protocol State Comparison**:
   - Integration test suites replay thousands of recorded production query traces simultaneously to the Go `db-proxy` and the Rust `nest-db-proxy`.
   - The test harness verifies **AST equivalence and protocol frame equality**, ignoring volatile fields (thread IDs, process PIDs, server timestamps).
2. **100% Shadow Reads in Canary**:
   - In staging/canary deployments, duplicate incoming read traffic (`SELECT`) to the Rust proxy while serving live answers from the Go proxy.
   - Measure CPU usage, memory consumption (zero GC pauses), and latency histograms.
3. **Copy-on-Write (CoW) Write Mirroring**:
   - For write verification, mirror writes to ephemeral copy-on-write database clones to confirm transactional execution equivalence before cutting over real data.
4. **Traffic Cutover via Service / Envoy**:
   - Flip Kubernetes Service selectors from Go pods to Rust pods.
   - Maintain the Go proxy instances warm in the background.
   - An iptables/Envoy bypass connection handler ensures that if a Rust proxy pod encounters a panic, existing TCP sessions cleanly fall back to Go rather than resetting client connections.

---

## 7. Crate Structure & File Layout

```
crates/nest-db-proxy/
├── Cargo.toml
├── src/
│   ├── lib.rs                  # Library entrypoint & exports
│   ├── error.rs                # ProxyError, ProtocolError, AuthError
│   ├── config.rs               # Listener, backend, and replica configs
│   ├── protocol/
│   │   ├── mod.rs              # ProtocolCodec trait & framing
│   │   ├── postgres/           # PG v3.0 framing, message types, startup
│   │   │   ├── codec.rs
│   │   │   ├── messages.rs
│   │   │   └── scram.rs        # SCRAM-SHA-256 client/server handshake
│   │   ├── mysql/              # MySQL HandshakeV10, packet codec
│   │   │   ├── codec.rs
│   │   │   ├── packet.rs
│   │   │   └── auth.rs         # mysql_native_password & caching_sha2
│   │   └── redis/              # RESP2 / RESP3 codec
│   ├── handlers/
│   │   ├── mod.rs
│   │   ├── tcp.rs              # Tokio listener loop & graceful shutdown
│   │   ├── proxy_loop.rs       # Client <-> Backend bi-directional streaming
│   │   └── session.rs          # Per-connection session pinning & state
│   ├── routing/
│   │   ├── mod.rs
│   │   ├── ast.rs              # sqlparser-rs query classification
│   │   ├── splitter.rs         # Read/write splitter & primary pinning
│   │   └── lag_monitor.rs      # Replica lag polling & fallback
│   ├── pool/
│   │   └── mod.rs              # Async connection pool & backend health
│   ├── cache/
│   │   └── mod.rs              # Valkey query caching & tag invalidation
│   ├── security/
│   │   └── mod.rs              # SQL injection heuristics & tenant bounds
│   └── telemetry/
│       └── mod.rs              # Tracing spans, metrics (latency histograms)
└── tests/
    ├── postgres_e2e_test.rs    # Wire compatibility tests with real PG
    ├── mysql_e2e_test.rs       # Wire compatibility tests with real MariaDB
    ├── scram_vectors_test.rs   # RFC 5802 / 7677 test vectors
    └── rw_split_test.rs        # Read/write splitting & session pinning tests
```

---

## 8. Success Criteria & Exit Gate

1. **Zero Unsafe / Zero Panics**: `cargo clippy --all-targets -- -D warnings`, zero unhandled `.unwrap()` in production paths.
2. **Protocol Compatibility**: 100% of existing tests in `services/db-proxy/internal/protocol/*_test.go` and `handlers/*_test.go` ported to Rust and passing.
3. **Telemetry Validation**: Emits OTel logs, metrics (query latency histograms, connection counters), and distributed trace spans with tenant context.
4. **Coverage**: $\ge 90\%$ statement and branch test coverage.
5. **Clean Go Deletion**: `services/db-proxy/` completely deleted from the repository.

---

## 9. Data-Plane Hot-Path, Cache & Transport Invariants (Admin Spec Compliance)

All Phase 3 crates (`crates/nest-db-proxy`, `services/svc-database`) must satisfy these invariants before cutover:

1. **Seed + Lazy-Load Caches**: Every decision-gating cache (tenant policy, query grants, authz rules, feature flags) MUST be seeded at startup from the active set AND lazy-load on first miss (`ensure_loaded(key)` awaited before lookup). Genuinely absent entries remain fail-closed; an empty unpopulated cache is a defect.
2. **No Lock Across `.await` & Generation CAS**: Never hold a `std::sync::Mutex`/`RwLock` guard across `.await`. Capture a per-key generation counter before async loads, release the lock during I/O, and apply the loaded value ONLY if the generation is unchanged on re-acquire. `invalidate(key)` MUST bump the generation counter even for non-resident keys to close the in-flight lazy-load TOCTOU window.
3. **UUID / Numeric Keying & Canonical Normalization**: Key hot-path lookup tables by numeric IDs or canonical `Uuid`, never mutable display names/slugs. Normalize identifiers at one boundary helper before comparison and test both producers against it.
4. **Bounded, Lazy-Loaded, Pooled Backends**: Do not eager-open a dedicated Valkey/DB connection per `(tenant x resource)`. Use bounded pools with lazy creation and explicit timeouts.
5. **Valkey `BLOCK` vs Client Response Timeout**: For any `XREAD BLOCK` or blocking Valkey command, the client response timeout MUST strictly exceed the `BLOCK` duration so idle waits never trigger timeout/reconnect flaps.
6. **gRPC-Only Control Surface**: Control/health/management endpoints on `svc-database` are Tonic gRPC over ECC P-256 mTLS (`nest-grpc`) with tenant-first JWT/JWE authentication and native `grpc.health.v1` probes. Zero HTTP/Axum endpoints; telemetry pushes via OTLP. Wire-protocol client listeners (PostgreSQL, MySQL, RESP) are governed strictly by the `CLAUDE.local.md` / `.claude/rules/general.local.md` protocol-compatibility scope.

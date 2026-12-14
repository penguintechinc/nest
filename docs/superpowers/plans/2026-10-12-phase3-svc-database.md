# Phase 3: `svc-database` & `nest-db-proxy` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax. Rust tasks are built by `penguin-rust-dev`, Helm/manifest tasks by `k8s-manifest-builder`, Go parity test extraction by `penguin-go-dev`.
> This plan pins the exact _what_ (wire codecs, framing algorithms, SCRAM vectors, AST classification rules, replica lag budgets, and test fixtures); the specialist supplies idiomatic Rust per `building-rust-services` and `writing-rust-tests`.

**Goal:** Build `crates/nest-db-proxy` and `services/svc-database` in Rust to replace the 17.1k-LoC Go `services/db-proxy` with a memory-safe, zero-GC-stall, query-aware database proxy with transparent read/write splitting, SCRAM-SHA-256 auth, AST security filtering, and zero-downtime cutover.

**Spec:** [`docs/superpowers/specs/2026-10-12-phase3-svc-database-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-12-phase3-svc-database-design.md) (binding).
**Program spec:** [`docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md`](file:///home/penguin/code/nest/docs/superpowers/specs/2026-10-11-go-phaseout-program-design.md).
**Reference Go Implementation:** [`services/db-proxy/`](file:///home/penguin/code/nest/services/db-proxy).

---

## Global Constraints

- **Language:** Rust 1.98.0 (pinned in `rust-toolchain.toml`), tokio, `bytes`, `tokio-util`, `sqlparser` (0.54.0), `ring` (0.17.8), `tracing` + OTel sink, `thiserror`.
- **No Unsafe / No Panics:** Zero `.unwrap()` / `.expect()` in non-test code; `Result<T, E>` everywhere; `cargo clippy --all-targets -- -D warnings` and `cargo fmt --check` clean.
- **Coverage:** $\ge 90\%$ line and branch coverage (`cargo llvm-cov`).
- **Dependency Pinning:** Exact versions (`=x.y.z`) in `Cargo.toml`; commit `Cargo.lock`; rootless container (UID 1000).
- **Read/Write Split:** Push read traffic to read replicas; writes and read-your-writes to primary; single-node / Free-tier falls back to primary cleanly.
- **Observability:** Logs (`tracing`), metrics (latencies, connection gauges), traces (W3C context propagation).

---

## File Structure

```
crates/nest-db-proxy/
├── Cargo.toml
├── PARITY.tsv                                 # Go services/db-proxy test -> Rust test mapping (118 tests)
├── src/
│   ├── lib.rs                                 # Re-exports, ProxyServer, Config
│   ├── error.rs                               # ProxyError, ProtocolError, AuthError
│   ├── config.rs                              # Listeners, backends, replicas, lag budgets
│   ├── protocol/
│   │   ├── mod.rs                             # ProtocolCodec trait
│   │   ├── postgres/                          # PG v3.0 framing, message types, startup
│   │   │   ├── mod.rs
│   │   │   ├── codec.rs                       # Decoder/Encoder for PG frames
│   │   │   ├── messages.rs                    # Frontend/Backend message structures
│   │   │   └── scram.rs                       # SCRAM-SHA-256 (RFC 5802 / 7677)
│   │   ├── mysql/                             # MySQL HandshakeV10, packet framing
│   │   │   ├── mod.rs
│   │   │   ├── codec.rs                       # Length-prefixed packet decoder
│   │   │   ├── packet.rs                      # HandshakeResponse41, Command packets
│   │   │   └── auth.rs                        # mysql_native_password & caching_sha2
│   │   └── redis/                             # RESP2 / RESP3 framing
│   │       ├── mod.rs
│   │       └── codec.rs
│   ├── routing/
│   │   ├── mod.rs
│   │   ├── ast.rs                             # sqlparser-rs classifier (Read vs Write)
│   │   ├── session.rs                         # Session state & pinning tracker
│   │   ├── splitter.rs                        # Route decision (Primary vs Replica)
│   │   └── lag_monitor.rs                     # Replica lag health check
│   ├── cache/
│   │   ├── mod.rs
│   │   └── query_cache.rs                     # Valkey query caching & table tags
│   ├── security/
│   │   ├── mod.rs
│   │   └── injection.rs                       # SQL injection heuristics & tenant bounds
│   ├── pool/
│   │   ├── mod.rs
│   │   └── connection_pool.rs                 # Backend connection pooling
│   └── handlers/
│       ├── mod.rs
│       ├── tcp.rs                             # Tokio TCP listener & accept loop
│       └── proxy_loop.rs                      # Bi-directional stream forwarding
└── tests/
    ├── postgres_wire_test.rs
    ├── mysql_wire_test.rs
    ├── scram_auth_test.rs
    ├── ast_classifier_test.rs
    ├── rw_split_test.rs
    └── e2e_proxy_test.rs
```

---

## Task Breakdown

### Milestone 1: Core Protocols, Handshakes & AST Classification (Tasks 1–6)

#### Task 1: Scaffold `crates/nest-db-proxy`

- [ ] Create `crates/nest-db-proxy/Cargo.toml` with dependencies (`tokio`, `bytes`, `tokio-util`, `sqlparser = "=0.54.0"`, `ring = "=0.17.8"`, `tracing`, `thiserror`).
- [ ] Create `crates/nest-db-proxy/src/lib.rs`, `error.rs`, and `config.rs`.
- [ ] Verify `cargo check` and `cargo test` pass.

#### Task 2: PostgreSQL v3.0 Protocol Framing & Codec

- [ ] Implement `protocol/postgres/codec.rs` handling:
  - StartupMessage (`0x00030000`) and SSLRequest (`80877103`).
  - Standard framing: 1-byte message type (`'Q'`, `'P'`, `'B'`, `'E'`, `'D'`, `'S'`, `'Z'`) + 4-byte length + payload.
- [ ] Implement `protocol/postgres/messages.rs` with frontend/backend message representations.
- [ ] Port framing tests from `services/db-proxy/internal/handlers/framing.go` and `internal/protocol/postgresql.go`.

#### Task 3: PostgreSQL Authentication (SCRAM-SHA-256, MD5, Cleartext)

- [ ] Implement `protocol/postgres/scram.rs` using `ring` (PBKDF2 with SHA-256, HMAC, nonce generation).
- [ ] Implement `AuthenticationSASL`, `AuthenticationSASLContinue`, `AuthenticationSASLFinal` flow (RFC 5802 / 7677).
- [ ] Port all test vectors from `services/db-proxy/internal/protocol/postgresql_scram_test.go` and `pgauth_pure_test.go`.

#### Task 4: MySQL HandshakeV10 & Packet Framing

- [ ] Implement `protocol/mysql/codec.rs` handling 3-byte length + 1-byte sequence ID.
- [ ] Implement `protocol/mysql/packet.rs` handling `HandshakeV10`, `HandshakeResponse41`, `COM_QUERY`.
- [ ] Implement `protocol/mysql/auth.rs` for `mysql_native_password` (SHA1 XOR) and `caching_sha2_password`.
- [ ] Port tests from `services/db-proxy/internal/protocol/mysql_handshake_test.go` and `mysql_auth_branches_test.go`.

#### Task 5: Redis RESP2 / RESP3 Codec

- [ ] Implement `protocol/redis/codec.rs` handling simple strings, errors, integers, bulk strings, and arrays.
- [ ] Port tests from `services/db-proxy/internal/protocol/redis.go`.

#### Task 6: AST Query Classification & Session Pinning

- [ ] Implement `routing/ast.rs` using `sqlparser-rs`:
  - Classify statements as `QueryType::Read`, `QueryType::Write`, `QueryType::Admin`.
- [ ] Implement `routing/session.rs` state machine:
  - Detect pinning triggers: `SET`, `PREPARE`, `DECLARE`, temporary tables, `USE`, and active transaction (`BEGIN`).
- [ ] Port classification test cases from `services/db-proxy/internal/protocol/parser_test.go`.

---

### Milestone 2: Routing, Caching, Proxy Loop & Cutover (Tasks 7–12)

#### Task 7: Transparent Read/Write Splitter & Lag Monitor

- [ ] Implement `routing/splitter.rs` routing reads to replicas and writes to primary.
- [ ] Implement `routing/lag_monitor.rs` polling replica replication timestamps with fallback to primary.
- [ ] Single-node fallback: if no replica is configured, 100% of queries route to primary without error.
- [ ] Port unit tests from `services/db-proxy/internal/routing/*`.

#### Task 8: Tenant Query Cache & Table Tag Invalidation

- [ ] Implement `cache/query_cache.rs` with Redis/Valkey integration.
- [ ] Implement table-tag tracking: invalidates all cache entries tagged with modified tables on write.
- [ ] Port tests from `services/db-proxy/internal/handlers/cache_acceptance_test.go`.

#### Task 9: SQL Injection & Security Heuristics

- [ ] Implement `security/injection.rs` evaluating AST against blocked statement rules and tenant table prefixes.
- [ ] Port test cases from `services/db-proxy/internal/security/*`.

#### Task 10: Asynchronous Connection Pool & Backend Management

- [ ] Implement `pool/connection_pool.rs` managing tenant-scoped connection pools to backend databases.
- [ ] Implement health checking, idle reaping, and connection validation on checkout.

#### Task 11: End-to-End Proxy Loop & TCP Listener

- [ ] Implement `handlers/tcp.rs` and `handlers/proxy_loop.rs` handling client-to-backend bi-directional streaming.
- [ ] Port full acceptance test suites from `services/db-proxy/internal/handlers/postgresql_acceptance_test.go` and `mysql_acceptance_test.go`.

#### Task 12: Packaging, Telemetry & Decommissioning Runbook

- [ ] Add rootless Dockerfile (UID 1000) for `nest-db-proxy` / `svc-database`.
- [ ] Wire OpenTelemetry traces and Prometheus metrics on `:9090`.
- [ ] Create shadow testing harness and zero-downtime cutover runbook in `docs/runbooks/db-proxy-cutover.md`.
- [ ] Final task: Delete `services/db-proxy/` and update Makefile / CI targets.

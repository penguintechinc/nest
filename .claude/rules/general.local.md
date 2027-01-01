# Nest Local Rule Overrides (`general.local.md`)

Cross-reference: root `CLAUDE.md`.

## Service Transport Exception (`svc-gateway`)

- **`svc-gateway` is an approved exception** to the `svc-*` gRPC-only rule (`general.md` Service transport, `building-apis` Transport Rule, `building-rust-services` No REST in Rust).
- `svc-gateway` may expose REST/HTTP and native wire-protocol endpoints (e.g., SQL, S3) alongside gRPC strictly for backwards compatibility with existing client protocols.

## Scope & Unchanged Controls

- **All other `svc-*` services** (`svc-streaming`, `svc-storage`, `svc-webhooks`, `svc-database`, `svc-query`, and future `svc-*` modules) remain strictly **gRPC-only**: Tonic + `rustls` with ECC P-256 certificates, native `grpc.health.v1` probes, OTLP push observability, and zero HTTP/Axum surfaces.
- All other `security.md` and `critical-rules.md` controls (JWT/JWE inter-service auth, tenant isolation, TLS 1.2+, OTel 3-signal observability, rootless read-only containers, Tetragon `TracingPolicyNamespaced`, Cilium default-deny policies, PSA `restricted`) apply to every service, including `svc-gateway`.

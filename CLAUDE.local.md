# Nest Local Overrides (`CLAUDE.local.md`)

## Transport Rule Exception (`svc-gateway`)

- **`svc-gateway` is an approved exception to the `svc-*` gRPC-only rule** (`general.md` Service transport / `building-apis` Transport Rule / `building-rust-services` No REST in Rust).
- **Allowed endpoints:** `svc-gateway` may expose REST/HTTP and native wire-protocol endpoints (e.g., SQL, S3, etc.) alongside gRPC — the primary intent is backwards compatibility for existing client protocols.
- **Scope of exception:** Applies to `svc-gateway` client/protocol-compatibility surfaces only. Other `svc-*` services remain gRPC-only unless explicitly excepted here, and all other `security.md` / `critical-rules.md` controls (auth/authz, tenant isolation, TLS 1.2+, OTel 3-signal observability, rootless containers, Tetragon/Cilium/PSA) still apply.

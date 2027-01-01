#![forbid(unsafe_code)]
//! `nest-grpc`: shared Tonic gRPC transport helpers for Nest's Rust services.
//! Provides ECC P-256 TLS/mTLS + SPIFFE X.509-SVID validation, ES256 JWS and
//! sign-then-encrypt nested JWE (RFC 7519 §11.2 / RFC 8725 §3.4) verification,
//! tenant-first JWT auth interceptors, and `grpc.health.v1` serving/probing.

pub mod error;
pub mod health;
pub mod interceptor;
pub mod jwt;
pub mod server;
pub mod tls;

pub use error::GrpcError;
pub use health::HealthHandle;
pub use interceptor::{require_scope, AuthClaims, AuthInterceptor};
pub use jwt::{issue_machine_jwt, JwtConfig, JwtVerifier, RawClaims};
pub use server::{
    build_grpc_server, probe_health, run_healthcheck, serve_health_only, DEFAULT_GRPC_TIMEOUT,
};
pub use tls::{
    ensure_crypto_provider, extract_spiffe_id, load_client_tls_from_env, load_server_tls_from_env,
    validate_p256_cert_pem, TlsPaths,
};

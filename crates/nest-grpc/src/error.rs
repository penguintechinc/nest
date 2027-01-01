//! Error types for `nest-grpc`. Messages intentionally exclude raw tokens,
//! private keys, and secret material so errors are safe to log and surface.

use thiserror::Error;

/// Unified error type for TLS/SPIFFE setup, JWT/JWE validation, and gRPC
/// authorization checks. Never embeds token or key bytes in formatted output.
#[derive(Debug, Error)]
pub enum GrpcError {
    /// Missing or invalid environment configuration or file path.
    #[error("configuration error: {0}")]
    Config(String),
    /// Failed to read a certificate or key file from disk.
    #[error("failed to read {path}: {source}")]
    Io {
        path: String,
        source: std::io::Error,
    },
    /// TLS certificate or key validation failed (including non-P-256 keys).
    #[error("tls validation error: {0}")]
    Tls(String),
    /// SPIFFE X.509-SVID identity missing or trust domain mismatch.
    #[error("spiffe identity error: {0}")]
    Spiffe(String),
    /// JWT or JWE parsing, signature, decryption, or format error.
    #[error("token verification failed: {0}")]
    Token(String),
    /// Token claims violated policy (`iss`, `aud`, `exp`, `iat`, `sub`, `tenant`).
    #[error("invalid token claims: {0}")]
    Claims(String),
    /// Authenticated caller lacked the required tenant or scope.
    #[error("authorization denied: {0}")]
    Forbidden(String),
    /// Cryptographic random generation or encoding failed.
    #[error("crypto error: {0}")]
    Crypto(String),
    /// Underlying Tonic transport error while serving gRPC.
    #[error("grpc transport error: {0}")]
    Transport(#[from] tonic::transport::Error),
}

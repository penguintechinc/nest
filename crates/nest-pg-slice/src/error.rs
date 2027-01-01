//! Error types for PostgreSQL 17 shared-pool slice provisioning and FerretDB v2
//! reconciliation.

use thiserror::Error;

/// Errors returned by `nest-pg-slice` operations.
#[derive(Debug, Error)]
pub enum PgSliceError {
    /// PostHog rollout flag or license tier denied the requested operation.
    #[error("operation gated ({code}): {message}")]
    Gated { code: String, message: String },

    /// Resource UUID failed canonical hex validation.
    #[error("invalid resource UUID {0:?}")]
    InvalidUuid(String),

    /// SQL identifier exceeded bounds or contained disallowed characters.
    #[error("invalid PostgreSQL identifier {0:?}")]
    InvalidIdentifier(String),

    /// Configuration or input parameter failed validation.
    #[error("invalid configuration: {0}")]
    InvalidConfiguration(String),

    /// Plaintext credential or disabled TLS transport was rejected.
    #[error("insecure transport or credential configuration rejected: {0}")]
    InsecureTransport(String),

    /// CSPRNG or cryptographic operation failed.
    #[error("cryptographic failure: {0}")]
    Crypto(String),

    /// Underlying PostgreSQL client error.
    #[error("postgres admin error: {0}")]
    Postgres(#[from] tokio_postgres::Error),

    /// TLS configuration or CA bundle loading failed.
    #[error("tls configuration error: {0}")]
    Tls(String),

    /// Secret store or I/O operation failed.
    #[error("secret/io error: {0}")]
    Io(#[from] std::io::Error),
}

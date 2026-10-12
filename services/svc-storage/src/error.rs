//! Error types for `svc-storage`. This task introduces only the `Config`
//! variant; the reconciler/provider variants are added where they are first
//! needed so the whole crate converges on one `Result<T, Error>`.

/// Unified error type for `svc-storage`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Required configuration (env var) was missing or invalid.
    #[error("configuration error: {0}")]
    Config(String),
}

/// Crate-wide result alias over [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

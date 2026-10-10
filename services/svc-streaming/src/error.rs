//! Error types shared across `svc-streaming`'s reconciler and controller
//! entrypoint (added in later tasks). Centralized here so every fallible
//! edge converts into one `Result<T, Error>` instead of ad hoc `anyhow`
//! propagation leaking into the API boundary.

/// Unified error type for `svc-streaming`. Each variant wraps the
/// underlying failure (via `#[from]` where a clean conversion exists) so
/// callers can `?`-propagate without manual mapping.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A `kube` API call (watch, get, patch status, …) failed.
    #[error("kubernetes API error: {0}")]
    Kube(#[from] kube::Error),

    /// Serializing or deserializing a resource (spec/status JSON, patches)
    /// failed.
    #[error("serialization error: {0}")]
    Serialize(#[from] serde_json::Error),

    /// Required configuration (env var, CLI flag) was missing or invalid.
    #[error("configuration error: {0}")]
    Config(String),
}

/// Convenience alias for `Result<T, Error>`, used throughout `svc-streaming`.
pub type Result<T> = std::result::Result<T, Error>;

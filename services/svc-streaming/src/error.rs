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

    /// The system CSPRNG failed while generating a Valkey auth password.
    /// Fails closed (propagated as `Err`) rather than falling back to a
    /// weaker source — mirrors the Go reconciler's `generateRandomPassword`.
    #[error("CSPRNG failure generating password: {0}")]
    Rng(#[from] getrandom::Error),

    /// `spec.replicas.write` was present but `default` was `<= 0` — mirrors
    /// the Go reconciler's `invalid replica count: %d (must be > 0)` guard.
    #[error("invalid replica count: {0} (must be > 0)")]
    InvalidReplicaCount(i32),

    /// A `DataResource` (or a child object being built for one) had no
    /// `metadata.name` set — should never happen for an object read back
    /// from the API server.
    #[error("object has no metadata.name")]
    MissingName,

    /// The `kube::runtime::finalizer` add/remove/apply/cleanup wrapper
    /// failed.
    #[error("finalizer error: {0}")]
    Finalizer(#[source] Box<kube::runtime::finalizer::Error<Error>>),

    /// The blocking gate-evaluation task panicked or was cancelled.
    #[error("gate evaluation task failed: {0}")]
    GateTask(String),

    /// A `DataResource` had no `metadata.namespace` set — should never
    /// happen for a namespaced custom resource read back from the API
    /// server.
    #[error("DataResource has no metadata.namespace")]
    MissingNamespace,
}

/// Convenience alias for `Result<T, Error>`, used throughout `svc-streaming`.
pub type Result<T> = std::result::Result<T, Error>;

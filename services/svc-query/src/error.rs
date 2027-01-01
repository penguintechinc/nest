//! Unified error types for `svc-query`.
//! Permanent spec/security violations are distinguished from transient
//! Kubernetes/network errors so the controller can park vs. requeue cleanly.

/// Unified error type for `svc-query`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A `DataResource` had no `metadata.name`.
    #[error("object has no metadata.name")]
    MissingName,
    /// A `DataResource` had no `metadata.namespace`.
    #[error("DataResource has no metadata.namespace")]
    MissingNamespace,
    /// A `kube` API call failed.
    #[error("kubernetes API error: {0}")]
    Kube(#[from] kube::Error),
    /// Serializing or deserializing a manifest or status patch failed.
    #[error("serialization error: {0}")]
    Serialize(#[from] serde_json::Error),
    /// Environment or controller configuration was invalid.
    #[error("configuration error: {0}")]
    Config(String),
    /// The `DataResource` spec failed validation (unknown type, invalid tenant,
    /// or plaintext secret attempt).
    #[error("invalid spec: {0}")]
    InvalidSpec(String),
    /// A server-side-apply conflict occurred for `kind`/`name`.
    #[error("server-side apply conflict on {kind}/{name}")]
    SsaConflict {
        /// Kubernetes resource kind.
        kind: String,
        /// Kubernetes resource name.
        name: String,
    },
    /// Any other controller failure.
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// Returns `true` when retrying without a spec change cannot succeed.
    pub fn is_permanent(&self) -> bool {
        matches!(self, Error::InvalidSpec(_) | Error::Config(_))
    }

    /// Stable CamelCase reason string for Kubernetes status conditions and metrics.
    pub fn reason(&self) -> &'static str {
        match self {
            Error::MissingName => "MissingName",
            Error::MissingNamespace => "MissingNamespace",
            Error::Kube(_) => "KubeError",
            Error::Serialize(_) => "SerializeError",
            Error::Config(_) => "ConfigError",
            Error::InvalidSpec(_) => "InvalidSpec",
            Error::SsaConflict { .. } => "SsaConflict",
            Error::Other(_) => "Other",
        }
    }
}

/// Crate-wide result alias over [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_and_permanence_cover_all_variants() {
        let cases: Vec<(Error, &str, bool)> = vec![
            (Error::MissingName, "MissingName", false),
            (Error::MissingNamespace, "MissingNamespace", false),
            (
                Error::Kube(kube::Error::Auth(kube::client::AuthError::MissingCommand)),
                "KubeError",
                false,
            ),
            (
                Error::Serialize(serde_json::from_str::<u8>("bad").unwrap_err()),
                "SerializeError",
                false,
            ),
            (Error::Config("bad".into()), "ConfigError", true),
            (Error::InvalidSpec("bad".into()), "InvalidSpec", true),
            (
                Error::SsaConflict {
                    kind: "Deployment".into(),
                    name: "trino".into(),
                },
                "SsaConflict",
                false,
            ),
            (Error::Other("misc".into()), "Other", false),
        ];
        assert_eq!(cases.len(), 8);
        for (err, expected_reason, expected_perm) in &cases {
            assert_eq!(err.reason(), *expected_reason);
            assert_eq!(err.is_permanent(), *expected_perm);
            assert!(!err.to_string().is_empty());
        }
    }
}

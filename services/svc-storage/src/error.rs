//! Error types for `svc-storage`: the full reconciler/provider error enum,
//! so the whole crate converges on one `Result<T, Error>`. Permanent errors
//! (spec problems no retry can fix) are classified separately from transient
//! ones so the controller can park vs. requeue.

/// Unified error type for `svc-storage`.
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
    /// Serializing/deserializing a resource or patch failed.
    #[error("serialization error: {0}")]
    Serialize(#[from] serde_json::Error),
    /// Required configuration (env var) was missing or invalid.
    #[error("configuration error: {0}")]
    Config(String),
    /// `spec.size` was missing, unparsable, or out of bounds.
    #[error("invalid size: {0}")]
    InvalidSize(String),
    /// The spec was otherwise invalid for the requested type/origination.
    #[error("invalid spec: {0}")]
    InvalidSpec(String),
    /// A server-side-apply field-manager conflict on `kind`/`name`.
    #[error("server-side apply conflict on {kind}/{name}")]
    SsaConflict {
        /// Kind of the conflicting object.
        kind: String,
        /// Name of the conflicting object.
        name: String,
    },
    /// An immutable field was changed after creation.
    #[error("immutable field changed: {0}")]
    ImmutableField(String),
    /// The referenced StorageClass does not exist.
    #[error("storage class not found: {0}")]
    StorageClassNotFound(String),
    /// The StorageClass is not configured for the requested at-rest KMS key.
    #[error("storage class {class} is not configured for encryption with KMS id {kms_id}")]
    EncryptionNotConfigured {
        /// StorageClass name.
        class: String,
        /// Requested KMS ID.
        kms_id: String,
    },
    /// The tenant namespace is not ready yet (transient).
    #[error("namespace not ready: {0}")]
    NamespaceNotReady(String),
    /// A quota would be exceeded.
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
    /// The `kube::runtime::finalizer` wrapper failed.
    #[error("finalizer error: {0}")]
    Finalizer(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// Any other failure.
    #[error("{0}")]
    Other(String),
}

impl Error {
    /// True when retrying cannot help (the spec/class/quota must change), so
    /// the reconciler should record `Failed` and back off rather than hot-loop.
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            Error::InvalidSize(_)
                | Error::InvalidSpec(_)
                | Error::ImmutableField(_)
                | Error::StorageClassNotFound(_)
                | Error::EncryptionNotConfigured { .. }
                | Error::QuotaExceeded(_)
        )
    }

    /// Stable CamelCase reason string for status conditions and metrics.
    pub fn reason(&self) -> &'static str {
        match self {
            Error::MissingName => "MissingName",
            Error::MissingNamespace => "MissingNamespace",
            Error::Kube(_) => "KubeError",
            Error::Serialize(_) => "SerializeError",
            Error::Config(_) => "ConfigError",
            Error::InvalidSize(_) => "InvalidSize",
            Error::InvalidSpec(_) => "InvalidSpec",
            Error::SsaConflict { .. } => "SsaConflict",
            Error::ImmutableField(_) => "ImmutableField",
            Error::StorageClassNotFound(_) => "StorageClassNotFound",
            Error::EncryptionNotConfigured { .. } => "EncryptionNotConfigured",
            Error::NamespaceNotReady(_) => "NamespaceNotReady",
            Error::QuotaExceeded(_) => "QuotaExceeded",
            Error::Finalizer(_) => "FinalizerError",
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
    fn permanent_errors_are_classified() {
        assert!(Error::InvalidSize("x".into()).is_permanent());
        assert!(!Error::NamespaceNotReady("n".into()).is_permanent());
    }

    #[test]
    fn every_permanent_variant_and_reason() {
        let perm = [
            Error::InvalidSpec("s".into()),
            Error::ImmutableField("f".into()),
            Error::StorageClassNotFound("c".into()),
            Error::EncryptionNotConfigured {
                class: "c".into(),
                kms_id: "k".into(),
            },
            Error::QuotaExceeded("q".into()),
        ];
        for e in &perm {
            assert!(e.is_permanent(), "{e} should be permanent");
        }
        let transient = [
            Error::MissingName,
            Error::MissingNamespace,
            Error::Config("c".into()),
            Error::SsaConflict {
                kind: "PVC".into(),
                name: "n".into(),
            },
            Error::Finalizer("boom".into()),
            Error::Other("o".into()),
        ];
        for e in &transient {
            assert!(!e.is_permanent(), "{e} should be transient");
        }
        assert_eq!(Error::InvalidSize("x".into()).reason(), "InvalidSize");
        assert_eq!(Error::Other("x".into()).reason(), "Other");
        assert_eq!(
            Error::SsaConflict {
                kind: "k".into(),
                name: "n".into()
            }
            .to_string(),
            "server-side apply conflict on k/n"
        );
    }
}

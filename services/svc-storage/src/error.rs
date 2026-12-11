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
    /// The tenant namespace already exists but is not a Nest-managed namespace
    /// for this tenant (hijack attempt or unlabelled admin namespace);
    /// nothing was applied.
    #[error("namespace not owned by tenant: {0}")]
    NamespaceNotOwned(String),
    /// Default-deny network isolation could not be applied, so nothing may be
    /// provisioned into the namespace (transient; fail closed).
    #[error("network isolation unavailable: {0}")]
    NetworkIsolationUnavailable(String),
    /// The tenant's quota cannot be verified (no `Tenant` CR); fail closed.
    #[error("cannot verify quota: {0}")]
    QuotaUnverifiable(String),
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
                | Error::NamespaceNotOwned(_)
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
            Error::NamespaceNotOwned(_) => "NamespaceNotOwned",
            Error::NetworkIsolationUnavailable(_) => "NetworkIsolationUnavailable",
            Error::QuotaUnverifiable(_) => "QuotaUnverifiable",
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

    /// Builds one instance of every variant with its expected
    /// `(reason, is_permanent)`; the length assert in the test flags a new variant.
    fn all_variants() -> Vec<(Error, &'static str, bool)> {
        vec![
            (Error::MissingName, "MissingName", false),
            (Error::MissingNamespace, "MissingNamespace", false),
            (
                Error::Kube(kube::Error::Auth(kube::client::AuthError::MissingCommand)),
                "KubeError",
                false,
            ),
            (
                Error::Serialize(serde_json::from_str::<u8>("x").unwrap_err()),
                "SerializeError",
                false,
            ),
            (Error::Config("c".into()), "ConfigError", false),
            (Error::InvalidSize("s".into()), "InvalidSize", true),
            (Error::InvalidSpec("s".into()), "InvalidSpec", true),
            (
                Error::SsaConflict {
                    kind: "k".into(),
                    name: "n".into(),
                },
                "SsaConflict",
                false,
            ),
            (Error::ImmutableField("f".into()), "ImmutableField", true),
            (
                Error::StorageClassNotFound("c".into()),
                "StorageClassNotFound",
                true,
            ),
            (
                Error::EncryptionNotConfigured {
                    class: "c".into(),
                    kms_id: "k".into(),
                },
                "EncryptionNotConfigured",
                true,
            ),
            (
                Error::NamespaceNotReady("n".into()),
                "NamespaceNotReady",
                false,
            ),
            (Error::QuotaExceeded("q".into()), "QuotaExceeded", true),
            (
                Error::NamespaceNotOwned("n".into()),
                "NamespaceNotOwned",
                true,
            ),
            (
                Error::NetworkIsolationUnavailable("n".into()),
                "NetworkIsolationUnavailable",
                false,
            ),
            (
                Error::QuotaUnverifiable("t".into()),
                "QuotaUnverifiable",
                false,
            ),
            (Error::Finalizer("boom".into()), "FinalizerError", false),
            (Error::Other("o".into()), "Other", false),
        ]
    }

    #[test]
    fn reason_and_permanence_table_covers_every_variant() {
        let table = all_variants();
        assert_eq!(table.len(), 18);
        for (e, reason, permanent) in &table {
            assert_eq!(e.reason(), *reason, "reason for {e}");
            assert_eq!(e.is_permanent(), *permanent, "permanence for {e}");
        }
    }

    #[test]
    fn from_conversions_map_to_expected_variants() {
        let e: Error = serde_json::from_str::<u8>("x").unwrap_err().into();
        assert_eq!(e.reason(), "SerializeError");
        let e: Error = kube::Error::Auth(kube::client::AuthError::MissingCommand).into();
        assert_eq!(e.reason(), "KubeError");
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
            Error::NamespaceNotOwned("n".into()),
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
            Error::NetworkIsolationUnavailable("n".into()),
            Error::QuotaUnverifiable("t".into()),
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

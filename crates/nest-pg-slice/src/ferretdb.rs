//! FerretDB v2 reconciler slice handling `ferretdb` and deprecated `rockfs`
//! with mandatory `secretKeyRef` credentials and `sslmode=verify-full`.

use serde::{Deserialize, Serialize};

use crate::error::PgSliceError;

/// Digest-pinned FerretDB v2 image (`pg_documentdb` native backend).
pub const FERRETDB_V2_IMAGE: &str = "ghcr.io/ferretdb/ferretdb:2.1.0@sha256:71dc3d3aa200856082d7aad51da43ee9e57499701107320a66ca5626d029ef3b";

/// Kubernetes environment variable value source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EnvVarSource {
    /// Literal non-secret value or pod-env interpolation template.
    Literal(String),
    /// Reference to a Kubernetes `Secret` key.
    SecretKeyRef { name: String, key: String },
}

/// Rendered container environment variable entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvVarSpec {
    pub name: String,
    pub source: EnvVarSource,
}

/// Rendered rootless FerretDB v2 Deployment specification subset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FerretDbDeploymentSpec {
    pub image: String,
    pub run_as_non_root: bool,
    pub run_as_user: u32,
    pub read_only_root_filesystem: bool,
    pub allow_privilege_escalation: bool,
    pub drop_capabilities: Vec<String>,
    pub listen_port: u16,
    pub tls_secret_name: String,
    pub tls_mount_path: String,
    pub env: Vec<EnvVarSpec>,
}

/// Input parameters for reconciling a `ferretdb` (or deprecated `rockfs`) slice.
#[derive(Debug, Clone)]
pub struct FerretDbReconcileInput {
    pub resource_type: String,
    pub tenant_id: String,
    pub pg_host: String,
    pub pg_port: u16,
    pub database_name: String,
    pub ssl_mode: String,
    pub ssl_root_cert: String,
    pub tls_secret_name: String,
    pub credentials_secret_name: String,
    pub username_key: String,
    pub password_key: String,
    pub listen_port: u16,
}

/// Result of reconciling a FerretDB v2 slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FerretDbRenderedSlice {
    pub deprecated_alias: bool,
    pub deployment: FerretDbDeploymentSpec,
}

/// Stateless reconciler validating and rendering FerretDB v2 specs.
pub struct FerretDbReconcileSlice;

impl FerretDbReconcileSlice {
    /// Reconciles `ferretdb` (or deprecated `rockfs`) into a hardened rootless
    /// FerretDB v2 Deployment spec, rejecting `sslmode=disable` and plaintext credentials.
    pub fn reconcile(
        input: &FerretDbReconcileInput,
    ) -> Result<FerretDbRenderedSlice, PgSliceError> {
        let deprecated_alias = match input.resource_type.as_str() {
            "ferretdb" => false,
            "rockfs" => {
                tracing::warn!(
                    tenant_id = %input.tenant_id,
                    "DataResource spec.type='rockfs' is deprecated; migrate to 'ferretdb'"
                );
                true
            }
            other => {
                return Err(PgSliceError::InvalidConfiguration(format!(
                    "unsupported resource type {other:?} for FerretDB v2 reconciler"
                )));
            }
        };

        if input.ssl_mode != "verify-full" {
            return Err(PgSliceError::InsecureTransport(format!(
                "FerretDB PostgreSQL sslmode must be 'verify-full', got {:?}",
                input.ssl_mode
            )));
        }
        if input.pg_host.trim().is_empty()
            || input.database_name.trim().is_empty()
            || input.ssl_root_cert.trim().is_empty()
            || input.tls_secret_name.trim().is_empty()
        {
            return Err(PgSliceError::InvalidConfiguration(
                "pg_host, database_name, ssl_root_cert, and tls_secret_name are required"
                    .to_string(),
            ));
        }
        if input.credentials_secret_name.trim().is_empty()
            || input.username_key.trim().is_empty()
            || input.password_key.trim().is_empty()
        {
            return Err(PgSliceError::InsecureTransport(
                "credentials_secret_name, username_key, and password_key must be non-empty"
                    .to_string(),
            ));
        }
        if input.pg_host.contains('@') || input.pg_host.contains("://") {
            return Err(PgSliceError::InsecureTransport(
                "pg_host must not embed URI scheme or inline credentials".to_string(),
            ));
        }

        let url = format!(
            "postgres://$(FERRETDB_PG_USER):$(FERRETDB_PG_PASSWORD)@{}:{}/{}?sslmode=verify-full&sslrootcert={}",
            input.pg_host, input.pg_port, input.database_name, input.ssl_root_cert
        );

        let env = vec![
            EnvVarSpec {
                name: "FERRETDB_LISTEN_ADDR".to_string(),
                source: EnvVarSource::Literal(format!(":{}", input.listen_port)),
            },
            EnvVarSpec {
                name: "FERRETDB_PG_USER".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: input.credentials_secret_name.clone(),
                    key: input.username_key.clone(),
                },
            },
            EnvVarSpec {
                name: "FERRETDB_PG_PASSWORD".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: input.credentials_secret_name.clone(),
                    key: input.password_key.clone(),
                },
            },
            EnvVarSpec {
                name: "FERRETDB_POSTGRESQL_URL".to_string(),
                source: EnvVarSource::Literal(url),
            },
            EnvVarSpec {
                name: "FERRETDB_TELEMETRY".to_string(),
                source: EnvVarSource::Literal("disable".to_string()),
            },
        ];

        Self::validate_rendered_env(&env)?;

        let deployment = FerretDbDeploymentSpec {
            image: FERRETDB_V2_IMAGE.to_string(),
            run_as_non_root: true,
            run_as_user: 1000,
            read_only_root_filesystem: true,
            allow_privilege_escalation: false,
            drop_capabilities: vec!["ALL".to_string()],
            listen_port: input.listen_port,
            tls_secret_name: input.tls_secret_name.clone(),
            tls_mount_path: "/etc/nest-tls".to_string(),
            env,
        };

        Ok(FerretDbRenderedSlice {
            deprecated_alias,
            deployment,
        })
    }

    /// Asserts rendered FerretDB env entries contain no plaintext credentials and enforce `verify-full`.
    pub fn validate_rendered_env(env: &[EnvVarSpec]) -> Result<(), PgSliceError> {
        let mut saw_user_ref = false;
        let mut saw_pass_ref = false;
        let mut saw_url = false;

        for entry in env {
            match entry.name.as_str() {
                "FERRETDB_PG_USER" => {
                    if !matches!(entry.source, EnvVarSource::SecretKeyRef { .. }) {
                        return Err(PgSliceError::InsecureTransport(
                            "FERRETDB_PG_USER must use SecretKeyRef".to_string(),
                        ));
                    }
                    saw_user_ref = true;
                }
                "FERRETDB_PG_PASSWORD" => {
                    if !matches!(entry.source, EnvVarSource::SecretKeyRef { .. }) {
                        return Err(PgSliceError::InsecureTransport(
                            "FERRETDB_PG_PASSWORD must use SecretKeyRef".to_string(),
                        ));
                    }
                    saw_pass_ref = true;
                }
                "FERRETDB_POSTGRESQL_URL" => {
                    let EnvVarSource::Literal(val) = &entry.source else {
                        return Err(PgSliceError::InvalidConfiguration(
                            "FERRETDB_POSTGRESQL_URL must be an interpolation template".to_string(),
                        ));
                    };
                    if val.contains("sslmode=disable") || !val.contains("sslmode=verify-full") {
                        return Err(PgSliceError::InsecureTransport(
                            "FERRETDB_POSTGRESQL_URL must enforce sslmode=verify-full".to_string(),
                        ));
                    }
                    if !val.starts_with("postgres://$(FERRETDB_PG_USER):$(FERRETDB_PG_PASSWORD)@") {
                        return Err(PgSliceError::InsecureTransport(
                            "FERRETDB_POSTGRESQL_URL must not contain literal credentials"
                                .to_string(),
                        ));
                    }
                    saw_url = true;
                }
                _ => {}
            }
        }

        if !saw_user_ref || !saw_pass_ref || !saw_url {
            return Err(PgSliceError::InsecureTransport(
                "missing mandatory SecretKeyRef or FERRETDB_POSTGRESQL_URL env entries".to_string(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_input(resource_type: &str) -> FerretDbReconcileInput {
        FerretDbReconcileInput {
            resource_type: resource_type.to_string(),
            tenant_id: "0193f8a2-7c11-7000-8000-4a91c0ffee01".to_string(),
            pg_host: "nest-pg17-free-01-rw.nest-pools.svc.cluster.local".to_string(),
            pg_port: 5432,
            database_name: "db_0193f8a27c11700080004a91c0ffee99".to_string(),
            ssl_mode: "verify-full".to_string(),
            ssl_root_cert: "/etc/nest-tls/ca.crt".to_string(),
            tls_secret_name: "nest-pg17-ca".to_string(),
            credentials_secret_name: "nest-slice-0193f8a27c11700080004a91c0ffee99".to_string(),
            username_key: "username".to_string(),
            password_key: "password".to_string(),
            listen_port: 27017,
        }
    }

    #[test]
    fn reconciles_ferretdb_and_deprecated_rockfs_with_secret_refs_and_verify_full() {
        let modern = FerretDbReconcileSlice::reconcile(&valid_input("ferretdb")).unwrap();
        assert!(!modern.deprecated_alias);
        assert!(modern.deployment.image.contains("@sha256:"));
        assert!(modern.deployment.run_as_non_root);
        assert_eq!(modern.deployment.run_as_user, 1000);
        assert!(modern.deployment.read_only_root_filesystem);
        assert!(!modern.deployment.allow_privilege_escalation);
        assert_eq!(modern.deployment.drop_capabilities, vec!["ALL"]);

        let legacy = FerretDbReconcileSlice::reconcile(&valid_input("rockfs")).unwrap();
        assert!(legacy.deprecated_alias);
        assert_eq!(legacy.deployment, modern.deployment);
    }

    #[test]
    fn rejects_sslmode_disable_plaintext_credentials_and_unknown_type() {
        let mut bad_ssl = valid_input("ferretdb");
        bad_ssl.ssl_mode = "disable".to_string();
        assert!(matches!(
            FerretDbReconcileSlice::reconcile(&bad_ssl),
            Err(PgSliceError::InsecureTransport(_))
        ));

        let mut bad_host = valid_input("ferretdb");
        bad_host.pg_host = "ferretdb:ferretdb@pg-rw".to_string();
        assert!(matches!(
            FerretDbReconcileSlice::reconcile(&bad_host),
            Err(PgSliceError::InsecureTransport(_))
        ));

        let mut missing_secret = valid_input("ferretdb");
        missing_secret.credentials_secret_name = "".to_string();
        assert!(matches!(
            FerretDbReconcileSlice::reconcile(&missing_secret),
            Err(PgSliceError::InsecureTransport(_))
        ));

        let bad_type = valid_input("postgres");
        assert!(matches!(
            FerretDbReconcileSlice::reconcile(&bad_type),
            Err(PgSliceError::InvalidConfiguration(_))
        ));

        let mut empty_db = valid_input("ferretdb");
        empty_db.database_name = "".to_string();
        assert!(matches!(
            FerretDbReconcileSlice::reconcile(&empty_db),
            Err(PgSliceError::InvalidConfiguration(_))
        ));

        let mut scheme_host = valid_input("ferretdb");
        scheme_host.pg_host = "postgres://pg-rw".to_string();
        assert!(matches!(
            FerretDbReconcileSlice::reconcile(&scheme_host),
            Err(PgSliceError::InsecureTransport(_))
        ));

        // Missing required env entries
        assert!(matches!(
            FerretDbReconcileSlice::validate_rendered_env(&[]),
            Err(PgSliceError::InsecureTransport(_))
        ));

        // FERRETDB_PG_PASSWORD literal instead of SecretKeyRef
        let bad_pass_env = vec![
            EnvVarSpec {
                name: "FERRETDB_PG_USER".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: "s".to_string(),
                    key: "u".to_string(),
                },
            },
            EnvVarSpec {
                name: "FERRETDB_PG_PASSWORD".to_string(),
                source: EnvVarSource::Literal("plain".to_string()),
            },
        ];
        assert!(matches!(
            FerretDbReconcileSlice::validate_rendered_env(&bad_pass_env),
            Err(PgSliceError::InsecureTransport(_))
        ));

        // FERRETDB_POSTGRESQL_URL with SecretKeyRef instead of template literal
        let non_literal_url = vec![
            EnvVarSpec {
                name: "FERRETDB_PG_USER".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: "s".to_string(),
                    key: "u".to_string(),
                },
            },
            EnvVarSpec {
                name: "FERRETDB_PG_PASSWORD".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: "s".to_string(),
                    key: "p".to_string(),
                },
            },
            EnvVarSpec {
                name: "FERRETDB_POSTGRESQL_URL".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: "s".to_string(),
                    key: "url".to_string(),
                },
            },
        ];
        assert!(matches!(
            FerretDbReconcileSlice::validate_rendered_env(&non_literal_url),
            Err(PgSliceError::InvalidConfiguration(_))
        ));

        // FERRETDB_POSTGRESQL_URL with literal userinfo even with sslmode=verify-full
        let literal_creds_url = vec![
            EnvVarSpec {
                name: "FERRETDB_PG_USER".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: "s".to_string(),
                    key: "u".to_string(),
                },
            },
            EnvVarSpec {
                name: "FERRETDB_PG_PASSWORD".to_string(),
                source: EnvVarSource::SecretKeyRef {
                    name: "s".to_string(),
                    key: "p".to_string(),
                },
            },
            EnvVarSpec {
                name: "FERRETDB_POSTGRESQL_URL".to_string(),
                source: EnvVarSource::Literal(
                    "postgres://alice:pw@pg-rw:5432/db?sslmode=verify-full".to_string(),
                ),
            },
        ];
        assert!(matches!(
            FerretDbReconcileSlice::validate_rendered_env(&literal_creds_url),
            Err(PgSliceError::InsecureTransport(_))
        ));

        let plaintext_env = vec![
            EnvVarSpec {
                name: "FERRETDB_PG_USER".to_string(),
                source: EnvVarSource::Literal("ferretdb".to_string()),
            },
            EnvVarSpec {
                name: "FERRETDB_PG_PASSWORD".to_string(),
                source: EnvVarSource::Literal("ferretdb".to_string()),
            },
            EnvVarSpec {
                name: "FERRETDB_POSTGRESQL_URL".to_string(),
                source: EnvVarSource::Literal(
                    "postgres://ferretdb:ferretdb@pg-rw:5432/ferretdb?sslmode=disable".to_string(),
                ),
            },
        ];
        assert!(matches!(
            FerretDbReconcileSlice::validate_rendered_env(&plaintext_env),
            Err(PgSliceError::InsecureTransport(_))
        ));
    }
}

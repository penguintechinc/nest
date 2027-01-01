//! Trait-abstracted PostgreSQL admin executor with real `tokio-postgres` +
//! `tokio-postgres-rustls` (`sslmode=verify-full`, `aws-lc-rs`) implementation.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use rustls::RootCertStore;
use rustls_pki_types::{pem::PemObject, CertificateDer};
use tokio_postgres::config::SslMode;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::error::PgSliceError;

/// Abstract admin SQL executor used by [`crate::PostgresSliceProvisioner`].
#[async_trait]
pub trait PgAdminExecutor: Send + Sync {
    /// Executes a SQL batch against the pool's administrative database.
    async fn execute_batch(&self, sql: &str) -> Result<(), PgSliceError>;

    /// Executes a SQL batch against a newly provisioned tenant database.
    async fn execute_on_db(&self, database: &str, sql: &str) -> Result<(), PgSliceError>;

    /// Returns `true` if `database` currently exists in `pg_database`.
    async fn database_exists(&self, database: &str) -> Result<bool, PgSliceError>;

    /// Returns `true` if `role` currently exists in `pg_roles`.
    async fn role_exists(&self, role: &str) -> Result<bool, PgSliceError>;
}

#[async_trait]
impl<T: PgAdminExecutor + ?Sized> PgAdminExecutor for Arc<T> {
    async fn execute_batch(&self, sql: &str) -> Result<(), PgSliceError> {
        (**self).execute_batch(sql).await
    }

    async fn execute_on_db(&self, database: &str, sql: &str) -> Result<(), PgSliceError> {
        (**self).execute_on_db(database, sql).await
    }

    async fn database_exists(&self, database: &str) -> Result<bool, PgSliceError> {
        (**self).database_exists(database).await
    }

    async fn role_exists(&self, role: &str) -> Result<bool, PgSliceError> {
        (**self).role_exists(role).await
    }
}

/// Connection configuration for [`TokioPostgresAdminExecutor`] enforcing `verify-full` TLS.
#[derive(Debug, Clone)]
pub struct TokioPostgresAdminConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub admin_database: String,
    pub ca_pem_path: PathBuf,
}

/// Real `tokio-postgres` + `tokio-postgres-rustls` (`aws-lc-rs`) admin executor.
pub struct TokioPostgresAdminExecutor {
    cfg: TokioPostgresAdminConfig,
    tls: MakeRustlsConnect,
}

impl TokioPostgresAdminExecutor {
    /// Builds an executor loading the trusted CA bundle from `cfg.ca_pem_path`.
    pub fn from_config(cfg: TokioPostgresAdminConfig) -> Result<Self, PgSliceError> {
        let ca_bytes = std::fs::read(&cfg.ca_pem_path)?;
        Self::from_pem_bytes(cfg, &ca_bytes)
    }

    /// Builds an executor from in-memory PEM CA certificate bytes.
    pub fn from_pem_bytes(
        cfg: TokioPostgresAdminConfig,
        ca_pem: &[u8],
    ) -> Result<Self, PgSliceError> {
        if cfg.host.trim().is_empty() || cfg.user.trim().is_empty() {
            return Err(PgSliceError::InvalidConfiguration(
                "host and user must be non-empty".to_string(),
            ));
        }
        if ca_pem.is_empty() {
            return Err(PgSliceError::InsecureTransport(
                "CA PEM bundle must not be empty; verify-full TLS is mandatory".to_string(),
            ));
        }

        let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(ca_pem)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| PgSliceError::Tls(format!("parse CA PEM: {e}")))?;
        if certs.is_empty() {
            return Err(PgSliceError::Tls(
                "no X.509 certificates found in CA PEM bundle".to_string(),
            ));
        }

        let mut roots = RootCertStore::empty();
        for cert in certs {
            roots
                .add(cert)
                .map_err(|e| PgSliceError::Tls(format!("add root cert: {e}")))?;
        }

        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| PgSliceError::Tls(format!("protocol versions: {e}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();

        Ok(Self {
            cfg,
            tls: MakeRustlsConnect::new(client_cfg),
        })
    }

    async fn connect_db(&self, database: &str) -> Result<tokio_postgres::Client, PgSliceError> {
        let mut pg_cfg = tokio_postgres::Config::new();
        pg_cfg
            .host(&self.cfg.host)
            .port(self.cfg.port)
            .user(&self.cfg.user)
            .password(&self.cfg.password)
            .dbname(database)
            .ssl_mode(SslMode::Require);

        let (client, connection) = pg_cfg.connect(self.tls.clone()).await?;
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                tracing::error!(error = %err, "postgres admin connection terminated with error");
            }
        });
        Ok(client)
    }
}

#[async_trait]
impl PgAdminExecutor for TokioPostgresAdminExecutor {
    async fn execute_batch(&self, sql: &str) -> Result<(), PgSliceError> {
        let client = self.connect_db(&self.cfg.admin_database).await?;
        client.batch_execute(sql).await?;
        Ok(())
    }

    async fn execute_on_db(&self, database: &str, sql: &str) -> Result<(), PgSliceError> {
        let client = self.connect_db(database).await?;
        client.batch_execute(sql).await?;
        Ok(())
    }

    async fn database_exists(&self, database: &str) -> Result<bool, PgSliceError> {
        let client = self.connect_db(&self.cfg.admin_database).await?;
        let row = client
            .query_opt("SELECT 1 FROM pg_database WHERE datname = $1", &[&database])
            .await?;
        Ok(row.is_some())
    }

    async fn role_exists(&self, role: &str) -> Result<bool, PgSliceError> {
        let client = self.connect_db(&self.cfg.admin_database).await?;
        let row = client
            .query_opt("SELECT 1 FROM pg_roles WHERE rolname = $1", &[&role])
            .await?;
        Ok(row.is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cfg() -> TokioPostgresAdminConfig {
        TokioPostgresAdminConfig {
            host: "127.0.0.1".to_string(),
            port: 5432,
            user: "postgres".to_string(),
            password: "secret".to_string(),
            admin_database: "postgres".to_string(),
            ca_pem_path: PathBuf::from("/nonexistent/ca.pem"),
        }
    }

    #[test]
    fn from_pem_bytes_rejects_empty_host_empty_ca_and_invalid_pem() {
        let mut bad_host = sample_cfg();
        bad_host.host = "   ".to_string();
        assert!(matches!(
            TokioPostgresAdminExecutor::from_pem_bytes(bad_host, b"dummy"),
            Err(PgSliceError::InvalidConfiguration(_))
        ));

        assert!(matches!(
            TokioPostgresAdminExecutor::from_pem_bytes(sample_cfg(), b""),
            Err(PgSliceError::InsecureTransport(_))
        ));

        assert!(matches!(
            TokioPostgresAdminExecutor::from_pem_bytes(sample_cfg(), b"not a pem cert"),
            Err(PgSliceError::Tls(_))
        ));

        assert!(matches!(
            TokioPostgresAdminExecutor::from_config(sample_cfg()),
            Err(PgSliceError::Io(_))
        ));
    }
}

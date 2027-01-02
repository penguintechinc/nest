//! Live CNPG PostgreSQL 17 integration tests for `PostgresSliceProvisioner`.
//!
//! These tests require a running `cnpg-postgres17-ext` container and TLS CA
//! bundle, so they are marked `#[ignore]` in environments without a Docker daemon.

use std::sync::Arc;
use std::time::Instant;

use nest_datapool_types::{ConsumptionMode, PoolTier};
use nest_gating::{FlagProvider, Gate, TierProvider};
use nest_pg_slice::{
    DeletionPolicy, DeprovisionOutcome, InMemorySliceSecretStore, PgAdminExecutor,
    PostgresSliceProvisioner, SliceDeprovisionRequest, SliceProvisionRequest,
    TokioPostgresAdminConfig, TokioPostgresAdminExecutor,
};
use rustls::RootCertStore;
use rustls_pki_types::{pem::PemObject, CertificateDer};
use tokio_postgres::config::SslMode;
use tokio_postgres_rustls::MakeRustlsConnect;

struct AlwaysEnabledFlag;
impl FlagProvider for AlwaysEnabledFlag {
    fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
        Ok(true)
    }
}

struct EnvTierProvider(String);
impl TierProvider for EnvTierProvider {
    fn tier(&self, _namespace: &str, _tenant: &str) -> anyhow::Result<String> {
        Ok(self.0.clone())
    }
}

fn load_tls_connector(ca_pem_path: &str) -> MakeRustlsConnect {
    let pem = std::fs::read(ca_pem_path).expect("read NEST_PG17_CA_PEM");
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(pem.as_slice())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse CA PEM");
    let mut roots = RootCertStore::empty();
    for cert in certs {
        roots.add(cert).expect("add CA cert");
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    MakeRustlsConnect::new(cfg)
}

#[tokio::test]
#[ignore = "requires live cnpg-postgres17-ext container (no docker in sandbox)"]
async fn live_pg17_slice_warm_latency_isolation_and_cleanup() {
    let host = std::env::var("NEST_PG17_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port: u16 = std::env::var("NEST_PG17_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5432);
    let admin_user =
        std::env::var("NEST_PG17_ADMIN_USER").unwrap_or_else(|_| "postgres".to_string());
    let admin_password =
        std::env::var("NEST_PG17_ADMIN_PASSWORD").expect("NEST_PG17_ADMIN_PASSWORD");
    let ca_pem_path = std::env::var("NEST_PG17_CA_PEM").expect("NEST_PG17_CA_PEM");

    let executor = TokioPostgresAdminExecutor::from_config(TokioPostgresAdminConfig {
        host: host.clone(),
        port,
        user: admin_user,
        password: admin_password,
        admin_database: "postgres".to_string(),
        ca_pem_path: ca_pem_path.clone().into(),
    })
    .expect("build live PG17 admin executor");

    let secrets = Arc::new(InMemorySliceSecretStore::default());
    let tier_provider: Arc<dyn TierProvider> = Arc::new(EnvTierProvider("free".to_string()));
    let gate = Gate::new(AlwaysEnabledFlag, EnvTierProvider("free".to_string()));
    let provisioner = PostgresSliceProvisioner::new(executor, secrets, gate, tier_provider);

    let uuid_a = "0193f8a2-7c11-7000-8000-00000000000a";
    let uuid_b = "0193f8a2-7c11-7000-8000-00000000000b";

    // (a) Warm pool slice creation completes in < 200 ms.
    let start = Instant::now();
    let slice_a = provisioner
        .provision(&SliceProvisionRequest {
            tenant_namespace: "tenant-a".to_string(),
            tenant_id: "tenant-a".to_string(),
            resource_uuid: uuid_a.to_string(),
            resource_type: "vector".to_string(),
            mode: ConsumptionMode::Shared,
            tier: PoolTier::Free,
            pg_host: host.clone(),
            pg_port: port,
            ssl_root_cert_path: ca_pem_path.clone(),
        })
        .await
        .expect("provision slice A");
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_millis() < 200,
        "warm slice provisioning took {:?} (>= 200ms)",
        elapsed
    );

    let slice_b = provisioner
        .provision(&SliceProvisionRequest {
            tenant_namespace: "tenant-b".to_string(),
            tenant_id: "tenant-b".to_string(),
            resource_uuid: uuid_b.to_string(),
            resource_type: "queue".to_string(),
            mode: ConsumptionMode::Shared,
            tier: PoolTier::Free,
            pg_host: host.clone(),
            pg_port: port,
            ssl_root_cert_path: ca_pem_path.clone(),
        })
        .await
        .expect("provision slice B");

    // (b) Cross-tenant role r_a is denied (42501) when attempting to connect to db_b.
    let mut cfg = tokio_postgres::Config::new();
    cfg.host(&host)
        .port(port)
        .user(&slice_a.role_name)
        .password(slice_a.scram_secret.as_str())
        .dbname(&slice_b.database_name)
        .ssl_mode(SslMode::Require);
    let err = match cfg.connect(load_tls_connector(&ca_pem_path)).await {
        Ok(_) => panic!("tenant A must not connect to tenant B database"),
        Err(err) => err,
    };
    let sqlstate = err.as_db_error().map(|d| d.code().code());
    assert_eq!(sqlstate, Some("42501"));

    // (c) DeletionPolicy::Retain keeps DB; DeletionPolicy::Delete drops DB + role cleanly.
    let retained = provisioner
        .deprovision(&SliceDeprovisionRequest {
            tenant_namespace: "tenant-a".to_string(),
            resource_uuid: uuid_a.to_string(),
            deletion_policy: DeletionPolicy::Retain,
        })
        .await
        .expect("retain slice A");
    assert_eq!(retained, DeprovisionOutcome::Retained);

    let deleted_a = provisioner
        .deprovision(&SliceDeprovisionRequest {
            tenant_namespace: "tenant-a".to_string(),
            resource_uuid: uuid_a.to_string(),
            deletion_policy: DeletionPolicy::Delete,
        })
        .await
        .expect("delete slice A");
    assert_eq!(deleted_a, DeprovisionOutcome::Deleted);

    let deleted_b = provisioner
        .deprovision(&SliceDeprovisionRequest {
            tenant_namespace: "tenant-b".to_string(),
            resource_uuid: uuid_b.to_string(),
            deletion_policy: DeletionPolicy::Delete,
        })
        .await
        .expect("delete slice B");
    assert_eq!(deleted_b, DeprovisionOutcome::Deleted);

    let verify_exec = TokioPostgresAdminExecutor::from_config(TokioPostgresAdminConfig {
        host,
        port,
        user: std::env::var("NEST_PG17_ADMIN_USER").unwrap_or_else(|_| "postgres".to_string()),
        password: std::env::var("NEST_PG17_ADMIN_PASSWORD").expect("NEST_PG17_ADMIN_PASSWORD"),
        admin_database: "postgres".to_string(),
        ca_pem_path: ca_pem_path.into(),
    })
    .expect("admin executor");
    assert!(!verify_exec
        .database_exists(&slice_a.database_name)
        .await
        .unwrap());
    assert!(!verify_exec.role_exists(&slice_a.role_name).await.unwrap());
}

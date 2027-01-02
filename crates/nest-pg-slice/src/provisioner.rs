//! Shared `DataPool(postgres)` slice provisioner (<200 ms role/DB isolation,
//! 32-byte `aws-lc-rs` SCRAM secrets, per-tier limits, and `nest.datapool` gate).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nest_datapool_types::{ConsumptionMode, PoolTier};
use nest_gating::{Gate, TierProvider, TIER_REQUIRED_CODE};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::error::PgSliceError;
use crate::executor::PgAdminExecutor;

/// PostHog category name checked against [`Gate::evaluate`] (`nest.datapool`).
const DATAPOOL_GATE_CATEGORY: &str = "datapool";

/// Supported PostgreSQL 17 shared-pool engine slice flavors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceEngine {
    Postgres,
    Vector,
    FerretDb,
    Queue,
    IcebergCatalog,
}

impl SliceEngine {
    /// Maps `DataResource.spec.type` to the shared PG17 slice flavor.
    pub fn from_resource_type(resource_type: &str) -> Result<Self, PgSliceError> {
        match resource_type {
            "postgres" | "timeseries" => Ok(Self::Postgres),
            "vector" => Ok(Self::Vector),
            "ferretdb" | "rockfs" => Ok(Self::FerretDb),
            "queue" => Ok(Self::Queue),
            "lakehouse/iceberg" => Ok(Self::IcebergCatalog),
            _ => Err(PgSliceError::InvalidConfiguration(format!(
                "resource type {resource_type:?} is not backed by CNPG PG17 shared slices"
            ))),
        }
    }

    /// Returns the idempotent SQL bootstrap statement run inside the slice DB.
    #[must_use]
    pub const fn extension_sql(self) -> Option<&'static str> {
        match self {
            Self::Postgres => None,
            Self::Vector => Some("CREATE EXTENSION IF NOT EXISTS vector;"),
            Self::FerretDb => Some(
                "CREATE EXTENSION IF NOT EXISTS pg_documentdb_core CASCADE;\n\
                 CREATE EXTENSION IF NOT EXISTS pg_documentdb CASCADE;",
            ),
            Self::Queue => Some("CREATE EXTENSION IF NOT EXISTS pgmq;"),
            Self::IcebergCatalog => Some("CREATE SCHEMA IF NOT EXISTS iceberg_catalog;"),
        }
    }
}

/// Resource deletion behavior mirroring `DataResource.spec.deletionPolicy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeletionPolicy {
    #[default]
    Retain,
    Delete,
}

/// Per-tier PostgreSQL role resource limits applied on slice creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TierLimits {
    pub connection_limit: u32,
    pub statement_timeout_ms: u64,
    pub temp_file_limit_kb: u64,
}

impl TierLimits {
    /// Returns the role limits enforced for `tier`.
    #[must_use]
    pub const fn for_tier(tier: PoolTier) -> Self {
        match tier {
            PoolTier::Free => Self {
                connection_limit: 10,
                statement_timeout_ms: 30_000,
                temp_file_limit_kb: 262_144,
            },
            PoolTier::Professional => Self {
                connection_limit: 50,
                statement_timeout_ms: 120_000,
                temp_file_limit_kb: 2_097_152,
            },
            PoolTier::Enterprise => Self {
                connection_limit: 200,
                statement_timeout_ms: 300_000,
                temp_file_limit_kb: 16_777_216,
            },
        }
    }
}

/// Input specification for provisioning one isolated PostgreSQL 17 slice.
#[derive(Debug, Clone)]
pub struct SliceProvisionRequest {
    pub tenant_namespace: String,
    pub tenant_id: String,
    pub resource_uuid: String,
    pub resource_type: String,
    pub mode: ConsumptionMode,
    pub tier: PoolTier,
    pub pg_host: String,
    pub pg_port: u16,
    pub ssl_root_cert_path: String,
}

/// Input specification for deprovisioning one PostgreSQL 17 slice.
#[derive(Debug, Clone)]
pub struct SliceDeprovisionRequest {
    pub tenant_namespace: String,
    pub resource_uuid: String,
    pub deletion_policy: DeletionPolicy,
}

/// Outcome of a slice deprovision call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeprovisionOutcome {
    Retained,
    Deleted,
}

/// Provisioned PostgreSQL slice metadata and generated SCRAM secret.
#[derive(Debug, Clone)]
pub struct ProvisionedSlice {
    pub role_name: String,
    pub database_name: String,
    pub secret_name: String,
    pub scram_secret: Zeroizing<String>,
    pub ssl_mode: String,
    pub dsn_template: String,
    pub tier_limits: TierLimits,
}

/// Secret persistence sink (SkausWatch IceBox / K8s Secret in production, fake in tests).
#[async_trait]
pub trait SliceSecretStore: Send + Sync {
    /// Stores the generated SCRAM role credentials under `namespace/secret_name`.
    async fn store_slice_secret(
        &self,
        namespace: &str,
        secret_name: &str,
        role_name: &str,
        scram_secret: &str,
    ) -> Result<(), PgSliceError>;

    /// Deletes the slice secret when `DeletionPolicy::Delete` runs.
    async fn delete_slice_secret(
        &self,
        namespace: &str,
        secret_name: &str,
    ) -> Result<(), PgSliceError>;
}

#[async_trait]
impl<T: SliceSecretStore + ?Sized> SliceSecretStore for Arc<T> {
    async fn store_slice_secret(
        &self,
        namespace: &str,
        secret_name: &str,
        role_name: &str,
        scram_secret: &str,
    ) -> Result<(), PgSliceError> {
        (**self)
            .store_slice_secret(namespace, secret_name, role_name, scram_secret)
            .await
    }

    async fn delete_slice_secret(
        &self,
        namespace: &str,
        secret_name: &str,
    ) -> Result<(), PgSliceError> {
        (**self).delete_slice_secret(namespace, secret_name).await
    }
}

type SecretMap = HashMap<(String, String), (String, Zeroizing<String>)>;

/// In-memory [`SliceSecretStore`] implementation for unit tests.
#[derive(Debug, Default)]
pub struct InMemorySliceSecretStore {
    entries: Mutex<SecretMap>,
}

impl InMemorySliceSecretStore {
    /// Returns the stored `(role_name, secret)` pair if present.
    pub fn get(&self, namespace: &str, secret_name: &str) -> Option<(String, String)> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(&(namespace.to_string(), secret_name.to_string()))
            .map(|(r, s)| (r.clone(), s.to_string()))
    }
}

#[async_trait]
impl SliceSecretStore for InMemorySliceSecretStore {
    async fn store_slice_secret(
        &self,
        namespace: &str,
        secret_name: &str,
        role_name: &str,
        scram_secret: &str,
    ) -> Result<(), PgSliceError> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            (namespace.to_string(), secret_name.to_string()),
            (
                role_name.to_string(),
                Zeroizing::new(scram_secret.to_string()),
            ),
        );
        Ok(())
    }

    async fn delete_slice_secret(
        &self,
        namespace: &str,
        secret_name: &str,
    ) -> Result<(), PgSliceError> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&(namespace.to_string(), secret_name.to_string()));
        Ok(())
    }
}

/// Normalizes a hyphenated or bare 32-hex UUID into lowercase 32 hex characters.
pub fn normalize_uuid_hex(raw: &str) -> Result<String, PgSliceError> {
    let stripped: String = raw.chars().filter(|&c| c != '-').collect();
    if stripped.len() != 32 || !stripped.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PgSliceError::InvalidUuid(raw.to_string()));
    }
    Ok(stripped.to_ascii_lowercase())
}

/// Safely quotes a validated PostgreSQL identifier (`max 63 bytes`, no NUL).
pub fn quote_ident(ident: &str) -> Result<String, PgSliceError> {
    if ident.is_empty() || ident.len() > 63 || ident.bytes().any(|b| b == 0) {
        return Err(PgSliceError::InvalidIdentifier(ident.to_string()));
    }
    if !ident
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(PgSliceError::InvalidIdentifier(ident.to_string()));
    }
    Ok(format!("\"{}\"", ident.replace('"', "\"\"")))
}

/// Escapes a SQL string literal safely, rejecting NUL bytes.
fn escape_literal(val: &str) -> Result<String, PgSliceError> {
    if val.bytes().any(|b| b == 0) {
        return Err(PgSliceError::InvalidConfiguration(
            "SQL literal contains NUL byte".to_string(),
        ));
    }
    Ok(format!("'{}'", val.replace('\'', "''")))
}

/// Generates a 32-byte random SCRAM secret encoded as 64 lowercase hex characters.
pub fn generate_scram_secret() -> Result<Zeroizing<String>, PgSliceError> {
    let mut raw = Zeroizing::new([0u8; 32]);
    aws_lc_rs::rand::fill(raw.as_mut())
        .map_err(|_| PgSliceError::Crypto("aws_lc_rs::rand::fill failed".to_string()))?;
    let mut hex = Zeroizing::new(String::with_capacity(64));
    for byte in raw.iter() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Provisioner creating isolated tenant databases and roles on a warm `DataPool(postgres)`.
pub struct PostgresSliceProvisioner<E, S> {
    executor: E,
    secret_store: S,
    gate: Gate,
    tier_provider: Arc<dyn TierProvider>,
}

impl<E: PgAdminExecutor, S: SliceSecretStore> PostgresSliceProvisioner<E, S> {
    /// Creates a new provisioner wired with an admin SQL executor, secret store, and gate.
    pub fn new(
        executor: E,
        secret_store: S,
        gate: Gate,
        tier_provider: Arc<dyn TierProvider>,
    ) -> Self {
        Self {
            executor,
            secret_store,
            gate,
            tier_provider,
        }
    }

    /// Evaluates the `nest.datapool` rollout flag and `Professional+` tier floor for `dedicated`.
    fn check_gate(&self, req: &SliceProvisionRequest) -> Result<(), PgSliceError> {
        let decision = self.gate.evaluate(
            DATAPOOL_GATE_CATEGORY,
            &req.tenant_namespace,
            &req.tenant_id,
        );
        if !decision.allowed {
            return Err(PgSliceError::Gated {
                code: decision.code,
                message: decision.message,
            });
        }

        if req.mode == ConsumptionMode::Dedicated {
            let resolved = self
                .tier_provider
                .tier(&req.tenant_namespace, &req.tenant_id)
                .map_err(|err| PgSliceError::Gated {
                    code: TIER_REQUIRED_CODE.to_string(),
                    message: format!("dedicated mode requires Professional+ tier ({err})"),
                })?;
            let tier = PoolTier::from_str_lenient(&resolved).unwrap_or(PoolTier::Free);
            if tier < PoolTier::Professional {
                return Err(PgSliceError::Gated {
                    code: TIER_REQUIRED_CODE.to_string(),
                    message: "dedicated mode requires Professional or Enterprise tier".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Provisions an isolated role, database, resource limits, secret, and engine extension.
    pub async fn provision(
        &self,
        req: &SliceProvisionRequest,
    ) -> Result<ProvisionedSlice, PgSliceError> {
        self.check_gate(req)?;
        if req.pg_host.trim().is_empty() || req.ssl_root_cert_path.trim().is_empty() {
            return Err(PgSliceError::InvalidConfiguration(
                "pg_host and ssl_root_cert_path are mandatory".to_string(),
            ));
        }

        let engine = SliceEngine::from_resource_type(&req.resource_type)?;
        let uuid_hex = normalize_uuid_hex(&req.resource_uuid)?;
        let role_name = format!("r_{uuid_hex}");
        let database_name = format!("db_{uuid_hex}");
        let secret_name = format!("nest-slice-{uuid_hex}");
        let q_role = quote_ident(&role_name)?;
        let q_db = quote_ident(&database_name)?;

        let scram_secret = generate_scram_secret()?;
        let secret_lit = escape_literal(&scram_secret)?;
        let limits = TierLimits::for_tier(req.tier);

        self.secret_store
            .store_slice_secret(
                &req.tenant_namespace,
                &secret_name,
                &role_name,
                &scram_secret,
            )
            .await?;

        let role_exists = self.executor.role_exists(&role_name).await?;
        let role_sql = if role_exists {
            format!(
                "ALTER ROLE {q_role} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION CONNECTION LIMIT {} PASSWORD {secret_lit};",
                limits.connection_limit
            )
        } else {
            format!(
                "CREATE ROLE {q_role} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOINHERIT NOREPLICATION CONNECTION LIMIT {} PASSWORD {secret_lit};",
                limits.connection_limit
            )
        };
        let limits_sql = format!(
            "{role_sql}\n\
             ALTER ROLE {q_role} SET statement_timeout = '{}ms';\n\
             ALTER ROLE {q_role} SET temp_file_limit = '{}';",
            limits.statement_timeout_ms, limits.temp_file_limit_kb
        );
        self.executor.execute_batch(&limits_sql).await?;

        if !self.executor.database_exists(&database_name).await? {
            let create_db_sql = format!("CREATE DATABASE {q_db} OWNER {q_role};");
            self.executor.execute_batch(&create_db_sql).await?;
        }

        let db_acl_sql = format!(
            "REVOKE ALL ON DATABASE {q_db} FROM PUBLIC;\n\
             GRANT CONNECT, TEMP ON DATABASE {q_db} TO {q_role};"
        );
        self.executor.execute_batch(&db_acl_sql).await?;

        let mut schema_sql = format!(
            "REVOKE CREATE ON SCHEMA public FROM PUBLIC;\n\
             GRANT USAGE, CREATE ON SCHEMA public TO {q_role};"
        );
        if let Some(ext_sql) = engine.extension_sql() {
            schema_sql.push('\n');
            schema_sql.push_str(ext_sql);
        }
        self.executor
            .execute_on_db(&database_name, &schema_sql)
            .await?;

        let dsn_template = format!(
            "postgres://$(PG_USER):$(PG_PASSWORD)@{}:{}/{}?sslmode=verify-full&sslrootcert={}",
            req.pg_host, req.pg_port, database_name, req.ssl_root_cert_path
        );

        tracing::info!(
            tenant_id = %req.tenant_id,
            role = %role_name,
            database = %database_name,
            mode = %req.mode,
            "provisioned shared postgres slice"
        );

        Ok(ProvisionedSlice {
            role_name,
            database_name,
            secret_name,
            scram_secret,
            ssl_mode: "verify-full".to_string(),
            dsn_template,
            tier_limits: limits,
        })
    }

    /// Drops the slice database, role, and secret when `deletion_policy == Delete`.
    pub async fn deprovision(
        &self,
        req: &SliceDeprovisionRequest,
    ) -> Result<DeprovisionOutcome, PgSliceError> {
        if req.deletion_policy == DeletionPolicy::Retain {
            return Ok(DeprovisionOutcome::Retained);
        }

        let uuid_hex = normalize_uuid_hex(&req.resource_uuid)?;
        let role_name = format!("r_{uuid_hex}");
        let database_name = format!("db_{uuid_hex}");
        let secret_name = format!("nest-slice-{uuid_hex}");
        let q_role = quote_ident(&role_name)?;
        let q_db = quote_ident(&database_name)?;
        let db_lit = escape_literal(&database_name)?;

        let drop_sql = format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = {db_lit} AND pid <> pg_backend_pid();\n\
             DROP DATABASE IF EXISTS {q_db};\n\
             DROP ROLE IF EXISTS {q_role};"
        );
        self.executor.execute_batch(&drop_sql).await?;
        self.secret_store
            .delete_slice_secret(&req.tenant_namespace, &secret_name)
            .await?;

        Ok(DeprovisionOutcome::Deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::Mutex as StdMutex;

    use nest_gating::{FlagProvider, FLAG_DISABLED_CODE};

    struct StaticFlag(Result<bool, &'static str>);

    impl FlagProvider for StaticFlag {
        fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
            match self.0 {
                Ok(v) => Ok(v),
                Err(msg) => Err(anyhow::anyhow!("{msg}")),
            }
        }
    }

    struct StaticTier(Result<&'static str, &'static str>);

    impl TierProvider for StaticTier {
        fn tier(&self, _namespace: &str, _tenant: &str) -> anyhow::Result<String> {
            match self.0 {
                Ok(t) => Ok(t.to_string()),
                Err(msg) => Err(anyhow::anyhow!("{msg}")),
            }
        }
    }

    #[derive(Default)]
    struct FakeAdminExecutor {
        roles: StdMutex<HashSet<String>>,
        dbs: StdMutex<HashSet<String>>,
        batch_log: StdMutex<Vec<String>>,
        db_log: StdMutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl PgAdminExecutor for FakeAdminExecutor {
        async fn execute_batch(&self, sql: &str) -> Result<(), PgSliceError> {
            self.batch_log.lock().unwrap().push(sql.to_string());
            for line in sql.lines() {
                if let Some(rest) = line.strip_prefix("CREATE ROLE \"") {
                    if let Some((name, _)) = rest.split_once('"') {
                        self.roles.lock().unwrap().insert(name.to_string());
                    }
                } else if let Some(rest) = line.strip_prefix("CREATE DATABASE \"") {
                    if let Some((name, _)) = rest.split_once('"') {
                        self.dbs.lock().unwrap().insert(name.to_string());
                    }
                } else if let Some(rest) = line.strip_prefix("DROP DATABASE IF EXISTS \"") {
                    if let Some((name, _)) = rest.split_once('"') {
                        self.dbs.lock().unwrap().remove(name);
                    }
                } else if let Some(rest) = line.strip_prefix("DROP ROLE IF EXISTS \"") {
                    if let Some((name, _)) = rest.split_once('"') {
                        self.roles.lock().unwrap().remove(name);
                    }
                }
            }
            Ok(())
        }

        async fn execute_on_db(&self, database: &str, sql: &str) -> Result<(), PgSliceError> {
            self.db_log
                .lock()
                .unwrap()
                .push((database.to_string(), sql.to_string()));
            Ok(())
        }

        async fn database_exists(&self, database: &str) -> Result<bool, PgSliceError> {
            Ok(self.dbs.lock().unwrap().contains(database))
        }

        async fn role_exists(&self, role: &str) -> Result<bool, PgSliceError> {
            Ok(self.roles.lock().unwrap().contains(role))
        }
    }

    fn make_req(
        resource_type: &str,
        mode: ConsumptionMode,
        tier: PoolTier,
    ) -> SliceProvisionRequest {
        SliceProvisionRequest {
            tenant_namespace: "tenant-a".to_string(),
            tenant_id: "0193f8a2-7c11-7000-8000-4a91c0ffee01".to_string(),
            resource_uuid: "0193F8A2-7C11-7000-8000-4A91C0FFEE99".to_string(),
            resource_type: resource_type.to_string(),
            mode,
            tier,
            pg_host: "nest-pg17-free-01-rw.nest-pools.svc.cluster.local".to_string(),
            pg_port: 5432,
            ssl_root_cert_path: "/etc/nest-tls/ca.crt".to_string(),
        }
    }

    fn make_provisioner(
        flag_on: bool,
        tier: &'static str,
    ) -> PostgresSliceProvisioner<Arc<FakeAdminExecutor>, Arc<InMemorySliceSecretStore>> {
        let exec = Arc::new(FakeAdminExecutor::default());
        let secrets = Arc::new(InMemorySliceSecretStore::default());
        let tier_prov: Arc<dyn TierProvider> = Arc::new(StaticTier(Ok(tier)));
        let gate = Gate::new(StaticFlag(Ok(flag_on)), StaticTier(Ok(tier)));
        PostgresSliceProvisioner::new(exec, secrets, gate, tier_prov)
    }

    #[tokio::test]
    async fn shared_provision_creates_isolated_role_db_extensions_and_limits() {
        for (ty, expected_ext) in [
            ("postgres", None),
            ("vector", Some("CREATE EXTENSION IF NOT EXISTS vector;")),
            ("ferretdb", Some("pg_documentdb")),
            ("rockfs", Some("pg_documentdb")),
            ("queue", Some("CREATE EXTENSION IF NOT EXISTS pgmq;")),
            (
                "lakehouse/iceberg",
                Some("CREATE SCHEMA IF NOT EXISTS iceberg_catalog;"),
            ),
        ] {
            let exec = Arc::new(FakeAdminExecutor::default());
            let secrets = Arc::new(InMemorySliceSecretStore::default());
            let tier_prov: Arc<dyn TierProvider> = Arc::new(StaticTier(Ok("free")));
            let gate = Gate::new(StaticFlag(Ok(true)), StaticTier(Ok("free")));
            let prov =
                PostgresSliceProvisioner::new(exec.clone(), secrets.clone(), gate, tier_prov);

            let res = prov
                .provision(&make_req(ty, ConsumptionMode::Shared, PoolTier::Free))
                .await
                .unwrap();

            assert_eq!(res.role_name, "r_0193f8a27c11700080004a91c0ffee99");
            assert_eq!(res.database_name, "db_0193f8a27c11700080004a91c0ffee99");
            assert_eq!(res.scram_secret.len(), 64);
            assert!(res.scram_secret.bytes().all(|b| b.is_ascii_hexdigit()));
            assert_eq!(res.ssl_mode, "verify-full");
            assert!(res.dsn_template.contains("sslmode=verify-full"));
            assert_eq!(res.tier_limits.connection_limit, 10);

            let stored = secrets.get("tenant-a", &res.secret_name).unwrap();
            assert_eq!(stored.0, res.role_name);
            assert_eq!(stored.1, *res.scram_secret);

            let batches = exec.batch_log.lock().unwrap().join("\n");
            assert!(batches.contains(
                "REVOKE ALL ON DATABASE \"db_0193f8a27c11700080004a91c0ffee99\" FROM PUBLIC"
            ));
            assert!(batches.contains("CONNECTION LIMIT 10"));
            assert!(batches.contains("statement_timeout = '30000ms'"));
            assert!(batches.contains("temp_file_limit = '262144'"));

            let db_logs = exec.db_log.lock().unwrap();
            assert_eq!(db_logs[0].0, res.database_name);
            assert!(db_logs[0]
                .1
                .contains("REVOKE CREATE ON SCHEMA public FROM PUBLIC"));
            if let Some(ext) = expected_ext {
                assert!(db_logs[0].1.contains(ext));
            }
        }

        // Re-running provision updates existing role via ALTER ROLE (idempotency)
        let exec = Arc::new(FakeAdminExecutor::default());
        let secrets = Arc::new(InMemorySliceSecretStore::default());
        let tier_prov: Arc<dyn TierProvider> = Arc::new(StaticTier(Ok("enterprise")));
        let gate = Gate::new(StaticFlag(Ok(true)), StaticTier(Ok("enterprise")));
        let prov = PostgresSliceProvisioner::new(exec.clone(), secrets, gate, tier_prov);
        let req = make_req("postgres", ConsumptionMode::Shared, PoolTier::Enterprise);
        let first = prov.provision(&req).await.unwrap();
        let second = prov.provision(&req).await.unwrap();
        assert_ne!(*first.scram_secret, *second.scram_secret);
        assert_eq!(second.tier_limits.connection_limit, 200);
        let batches = exec.batch_log.lock().unwrap();
        assert!(batches.iter().any(|s| s.starts_with("ALTER ROLE")));
    }

    #[tokio::test]
    async fn gate_and_tier_enforcement_blocks_flag_off_and_free_dedicated() {
        // Flag OFF denies shared even on free
        let off = make_provisioner(false, "free");
        let err = off
            .provision(&make_req(
                "postgres",
                ConsumptionMode::Shared,
                PoolTier::Free,
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, PgSliceError::Gated { code, .. } if code == FLAG_DISABLED_CODE));

        // Free tier cannot request Dedicated mode
        let free = make_provisioner(true, "free");
        let err = free
            .provision(&make_req(
                "postgres",
                ConsumptionMode::Dedicated,
                PoolTier::Free,
            ))
            .await
            .unwrap_err();
        assert!(matches!(err, PgSliceError::Gated { code, .. } if code == TIER_REQUIRED_CODE));

        // Professional tier allows Dedicated mode
        let pro = make_provisioner(true, "professional");
        assert!(pro
            .provision(&make_req(
                "postgres",
                ConsumptionMode::Dedicated,
                PoolTier::Professional,
            ))
            .await
            .is_ok());

        // Tier provider error fails closed
        let exec = Arc::new(FakeAdminExecutor::default());
        let secrets = Arc::new(InMemorySliceSecretStore::default());
        let gate = Gate::new(StaticFlag(Ok(true)), StaticTier(Err("k8s down")));
        let prov = PostgresSliceProvisioner::new(
            exec,
            secrets,
            gate,
            Arc::new(StaticTier(Err("k8s down"))),
        );
        assert!(matches!(
            prov.provision(&make_req(
                "postgres",
                ConsumptionMode::Dedicated,
                PoolTier::Professional
            ))
            .await,
            Err(PgSliceError::Gated { .. })
        ));
    }

    #[tokio::test]
    async fn deprovision_respects_retain_vs_delete() {
        let exec = Arc::new(FakeAdminExecutor::default());
        let secrets = Arc::new(InMemorySliceSecretStore::default());
        let tier_prov: Arc<dyn TierProvider> = Arc::new(StaticTier(Ok("free")));
        let gate = Gate::new(StaticFlag(Ok(true)), StaticTier(Ok("free")));
        let prov = PostgresSliceProvisioner::new(exec.clone(), secrets.clone(), gate, tier_prov);

        let prov_res = prov
            .provision(&make_req("queue", ConsumptionMode::Shared, PoolTier::Free))
            .await
            .unwrap();
        assert!(exec.database_exists(&prov_res.database_name).await.unwrap());
        assert!(exec.role_exists(&prov_res.role_name).await.unwrap());

        // Retain leaves everything untouched
        let retained = prov
            .deprovision(&SliceDeprovisionRequest {
                tenant_namespace: "tenant-a".to_string(),
                resource_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
                deletion_policy: DeletionPolicy::Retain,
            })
            .await
            .unwrap();
        assert_eq!(retained, DeprovisionOutcome::Retained);
        assert!(exec.database_exists(&prov_res.database_name).await.unwrap());
        assert!(secrets.get("tenant-a", &prov_res.secret_name).is_some());

        // Delete drops database, role, and secret
        let deleted = prov
            .deprovision(&SliceDeprovisionRequest {
                tenant_namespace: "tenant-a".to_string(),
                resource_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
                deletion_policy: DeletionPolicy::Delete,
            })
            .await
            .unwrap();
        assert_eq!(deleted, DeprovisionOutcome::Deleted);
        assert!(!exec.database_exists(&prov_res.database_name).await.unwrap());
        assert!(!exec.role_exists(&prov_res.role_name).await.unwrap());
        assert!(secrets.get("tenant-a", &prov_res.secret_name).is_none());
    }

    #[test]
    fn identifiers_and_input_validation_reject_bad_inputs() {
        assert!(normalize_uuid_hex("not-a-uuid").is_err());
        assert!(quote_ident("").is_err());
        assert!(quote_ident("BadUpper").is_err());
        assert!(quote_ident(&"a".repeat(64)).is_err());
        assert!(escape_literal("bad\0str").is_err());
        assert!(SliceEngine::from_resource_type("kafka").is_err());
    }
}

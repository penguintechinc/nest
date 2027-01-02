//! Lag-gated read-replica selector (`LagGatedReplicaSelector`) and integrated
//! cache-miss read/write router (`CachedReadWriteRouter`).
//! Routes cache-miss reads to healthy replicas with replication lag `<= 5000 ms`
//! (`DBPROXY_MAX_REPLICA_LAG_MS`), transparently falling back to Primary when lag
//! exceeds the threshold or zero replicas are configured.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;

use crate::authz_cache::{RoutePk, TenantPk};
use crate::cache::valkey_store::{CachedQueryResult, ValkeyQueryCacheStore};
use crate::error::Result;
use crate::sql_rbac::{AstSqlRbacExtractor, SqlDialectKind};

/// Default maximum permitted replica lag in milliseconds (`DBPROXY_MAX_REPLICA_LAG_MS`).
pub const DEFAULT_MAX_REPLICA_LAG_MS: u64 = 5_000;

/// Health and replication lag observation for a single read replica.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaStatus {
    /// Replica logical name (e.g. `"replica-1"`).
    pub name: String,
    /// Direct endpoint `host:port`.
    pub endpoint: String,
    /// Whether the replica passed its latest TCP/SQL health probe.
    pub healthy: bool,
    /// Observed replication lag behind Primary in milliseconds.
    pub lag_ms: u64,
}

/// Alias describing a replica's health snapshot.
pub type ReplicaHealth = ReplicaStatus;

/// Role of the selected database backend target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetRole {
    /// Authoritative writable Primary endpoint.
    Primary,
    /// Healthy read replica within `max_replica_lag_ms`.
    Replica,
}

/// Selected database endpoint and role returned by [`LagGatedReplicaSelector`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutedBackendTarget {
    /// Logical target name.
    pub name: String,
    /// Direct `host:port` endpoint.
    pub endpoint: String,
    /// Whether this target is `Primary` or `Replica`.
    pub role: TargetRole,
}

/// Selects healthy, lag-compliant read replicas for cache-miss reads and falls
/// back transparently to Primary when lag exceeds `max_lag_ms` or no replicas exist.
pub struct LagGatedReplicaSelector {
    primary_name: String,
    primary_endpoint: String,
    max_lag_ms: u64,
    replicas: RwLock<Vec<ReplicaStatus>>,
    rr_cursor: AtomicUsize,
}

impl LagGatedReplicaSelector {
    /// Creates a [`LagGatedReplicaSelector`] with `max_lag_ms` threshold.
    #[must_use]
    pub fn new(
        primary_name: impl Into<String>,
        primary_endpoint: impl Into<String>,
        replicas: Vec<ReplicaStatus>,
        max_lag_ms: u64,
    ) -> Self {
        Self {
            primary_name: primary_name.into(),
            primary_endpoint: primary_endpoint.into(),
            max_lag_ms,
            replicas: RwLock::new(replicas),
            rr_cursor: AtomicUsize::new(0),
        }
    }

    /// Reads `DBPROXY_MAX_REPLICA_LAG_MS` from env (default `5000 ms`).
    #[must_use]
    pub fn max_lag_ms_from_env() -> u64 {
        std::env::var("DBPROXY_MAX_REPLICA_LAG_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_MAX_REPLICA_LAG_MS)
    }

    /// Updates observed lag and health for `replica_name`.
    pub fn update_replica_lag(&self, replica_name: &str, lag_ms: u64, healthy: bool) -> bool {
        let mut guard = self.replicas.write();
        for r in guard.iter_mut() {
            if r.name == replica_name {
                r.lag_ms = lag_ms;
                r.healthy = healthy;
                return true;
            }
        }
        false
    }

    /// Returns the Primary target unconditionally (used for writes and transactions).
    #[must_use]
    pub fn select_primary(&self) -> RoutedBackendTarget {
        RoutedBackendTarget {
            name: self.primary_name.clone(),
            endpoint: self.primary_endpoint.clone(),
            role: TargetRole::Primary,
        }
    }

    /// Selects a healthy replica whose `lag_ms <= max_lag_ms` via round-robin,
    /// or transparently falls back to Primary when none qualify.
    #[must_use]
    pub fn select_read_target(&self) -> RoutedBackendTarget {
        let eligible: Vec<ReplicaStatus> = {
            let guard = self.replicas.read();
            guard
                .iter()
                .filter(|r| r.healthy && r.lag_ms <= self.max_lag_ms)
                .cloned()
                .collect()
        };

        if eligible.is_empty() {
            return self.select_primary();
        }

        let idx = self.rr_cursor.fetch_add(1, Ordering::Relaxed) % eligible.len();
        let chosen = &eligible[idx];
        RoutedBackendTarget {
            name: chosen.name.clone(),
            endpoint: chosen.endpoint.clone(),
            role: TargetRole::Replica,
        }
    }
}

/// Async SQL executor targeting a specific [`RoutedBackendTarget`].
#[async_trait]
pub trait RoutedSqlExecutor: Send + Sync {
    /// Executes `sql` against `target` and returns the serialized query result.
    async fn execute_on(
        &self,
        target: &RoutedBackendTarget,
        sql: &str,
        bind_params: &[u8],
    ) -> Result<CachedQueryResult>;
}

/// Outcome returned by [`CachedReadWriteRouter::execute`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedExecutionOutcome {
    /// Query result payload.
    pub result: CachedQueryResult,
    /// True when served from distributed Valkey cache without touching any DB.
    pub from_cache: bool,
    /// Backend target used when `from_cache == false`.
    pub target_used: Option<RoutedBackendTarget>,
}

/// End-to-end read/write router composing [`ValkeyQueryCacheStore`] with
/// [`LagGatedReplicaSelector`] across multiple stateless `nest-db-proxy` pods.
pub struct CachedReadWriteRouter {
    cache: Arc<ValkeyQueryCacheStore>,
    selector: Arc<LagGatedReplicaSelector>,
    executor: Arc<dyn RoutedSqlExecutor>,
    dialect: SqlDialectKind,
    default_schema: String,
}

impl CachedReadWriteRouter {
    /// Creates a [`CachedReadWriteRouter`] wiring distributed cache, lag monitor, and DB executor.
    #[must_use]
    pub fn new(
        cache: Arc<ValkeyQueryCacheStore>,
        selector: Arc<LagGatedReplicaSelector>,
        executor: Arc<dyn RoutedSqlExecutor>,
        dialect: SqlDialectKind,
        default_schema: impl Into<String>,
    ) -> Self {
        Self {
            cache,
            selector,
            executor,
            dialect,
            default_schema: default_schema.into(),
        }
    }

    /// Executes `sql`: serves eligible read hits from Valkey, routes cache-miss reads
    /// to a lag-compliant replica (or Primary fallback) and populates Valkey, and routes
    /// writes to Primary followed by atomic Lua tag invalidation.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute(
        &self,
        session_id: u64,
        in_transaction: bool,
        tenant_pk: TenantPk,
        route_pk: RoutePk,
        rbac_mask_hash: &str,
        sql: &str,
        bind_params: &[u8],
    ) -> Result<CachedExecutionOutcome> {
        let extracted = AstSqlRbacExtractor::extract(sql, self.dialect, &self.default_schema)?;
        let bypass = self
            .cache
            .check_bypass(session_id, in_transaction, &extracted);

        if extracted.verb.is_write() {
            let primary = self.selector.select_primary();
            let result = self.executor.execute_on(&primary, sql, bind_params).await?;
            let _ = self
                .cache
                .invalidate_on_write(session_id, tenant_pk, route_pk, &extracted.relations)
                .await;
            return Ok(CachedExecutionOutcome {
                result,
                from_cache: false,
                target_used: Some(primary),
            });
        }

        if bypass.is_none() {
            if let Some(hit) = self
                .cache
                .lookup(tenant_pk, route_pk, sql, rbac_mask_hash, bind_params)
                .await
            {
                return Ok(CachedExecutionOutcome {
                    result: hit,
                    from_cache: true,
                    target_used: None,
                });
            }
        }

        let target = if in_transaction {
            self.selector.select_primary()
        } else {
            self.selector.select_read_target()
        };
        let result = self.executor.execute_on(&target, sql, bind_params).await?;

        if bypass.is_none() {
            self.cache
                .store(
                    tenant_pk,
                    route_pk,
                    sql,
                    rbac_mask_hash,
                    bind_params,
                    &extracted.relations,
                    &result,
                )
                .await;
        }

        Ok(CachedExecutionOutcome {
            result,
            from_cache: false,
            target_used: Some(target),
        })
    }
}

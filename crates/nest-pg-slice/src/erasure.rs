//! Statutory GDPR/DSAR erasure hooks for PostgreSQL 17 shared-pool slices,
//! FerretDB v2 (`documentdb_api.delete`), and `pgmq` subject message queues.
//! Statutory erasure is strictly UN-GATED across Free, Professional, and Enterprise tiers.

use std::sync::Arc;

use async_trait::async_trait;
use nest_datapool_types::PoolTier;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::error::PgSliceError;

/// Maximum length of a PostgreSQL identifier (`NAMEDATALEN - 1`).
const MAX_PG_IDENT_LEN: usize = 63;

/// Validated request to erase all records belonging to one subject in a tenant.
/// Applies uniformly across [`PoolTier::Free`], [`PoolTier::Professional`], and
/// [`PoolTier::Enterprise`] without any feature-flag or license-tier gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgErasureRequest {
    /// Canonical tenant UUID (`public_id`).
    pub tenant_uuid: String,
    /// Canonical data-subject UUID (`public_id`).
    pub subject_uuid: String,
    /// Tenant tier recorded for audit telemetry only (never used to gate erasure).
    pub tier: PoolTier,
    /// Relational PostgreSQL tables containing `(tenant_uuid, subject_uuid)` rows.
    pub postgres_tables: Vec<String>,
    /// FerretDB / DocumentDB `(database, collection)` pairs to purge via `documentdb_api.delete`.
    pub ferretdb_collections: Vec<(String, String)>,
    /// `pgmq` queue names whose messages carrying `subject_uuid` must be purged.
    pub pgmq_queues: Vec<String>,
}

/// Summary of a completed statutory subject erasure across Postgres, FerretDB, and `pgmq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgErasureReport {
    /// Rows deleted across relational PostgreSQL tables.
    pub postgres_deleted: u64,
    /// Documents deleted via `documentdb_api.delete`.
    pub ferretdb_deleted: u64,
    /// Messages purged across `pgmq` queues.
    pub pgmq_deleted: u64,
    /// Aggregate count of deleted rows, documents, and messages.
    pub total_deleted: u64,
    /// Whether the downstream cache invalidation callback succeeded.
    pub cache_invalidated: bool,
    /// Tenant tier echoed for audit records (statutory erasure is never tier-gated).
    pub tier: PoolTier,
    /// Non-fatal diagnostic errors encountered during secondary steps.
    pub errors: Vec<String>,
}

/// Validates that a UUID string is non-empty and contains only canonical hex/hyphen chars.
fn validate_uuid_field(value: &str, field: &str) -> Result<(), PgSliceError> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return Err(PgSliceError::InvalidUuid(format!("{field}: {value:?}")));
    }
    Ok(())
}

/// Validates a PostgreSQL table, database, collection, or queue identifier before
/// interpolating it into a quoted SQL identifier position.
pub fn validate_pg_identifier(ident: &str) -> Result<(), PgSliceError> {
    if ident.is_empty() || ident.len() > MAX_PG_IDENT_LEN {
        return Err(PgSliceError::InvalidIdentifier(ident.to_string()));
    }
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return Err(PgSliceError::InvalidIdentifier(ident.to_string()));
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err(PgSliceError::InvalidIdentifier(ident.to_string()));
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(PgSliceError::InvalidIdentifier(ident.to_string()));
    }
    Ok(())
}

/// Builds a parameterized PostgreSQL `DELETE` statement scoped strictly to
/// `(tenant_uuid = $1 AND subject_uuid = $2)`.
pub fn build_postgres_delete_sql(table: &str) -> Result<String, PgSliceError> {
    validate_pg_identifier(table)?;
    Ok(format!(
        "DELETE FROM \"{table}\" WHERE tenant_uuid = $1 AND subject_uuid = $2"
    ))
}

/// Returns the parameterized SQL call invoking FerretDB v2's `documentdb_api.delete`
/// BSON command for a subject filter.
#[must_use]
pub const fn build_documentdb_delete_sql() -> &'static str {
    "SELECT documentdb_api.delete($1, $2::documentdb_core.bson)"
}

/// Builds the BSON/JSON command payload passed to `documentdb_api.delete` to erase
/// all documents matching `(tenant_uuid, subject_uuid)` in `collection`.
pub fn build_documentdb_delete_command(
    collection: &str,
    tenant_uuid: &str,
    subject_uuid: &str,
) -> Result<String, PgSliceError> {
    validate_pg_identifier(collection)?;
    validate_uuid_field(tenant_uuid, "tenant_uuid")?;
    validate_uuid_field(subject_uuid, "subject_uuid")?;
    let payload = serde_json::json!({
        "delete": collection,
        "deletes": [
            {
                "q": {
                    "tenant_uuid": tenant_uuid,
                    "subject_uuid": subject_uuid
                },
                "limit": 0
            }
        ]
    });
    serde_json::to_string(&payload)
        .map_err(|e| PgSliceError::InvalidConfiguration(format!("serialize bson command: {e}")))
}

/// Builds a parameterized `pgmq` subject message purge statement deleting every
/// queued message whose JSONB payload carries the matching `(tenant_uuid, subject_uuid)`.
pub fn build_pgmq_purge_sql(queue: &str) -> Result<String, PgSliceError> {
    validate_pg_identifier(queue)?;
    Ok(format!(
        "DELETE FROM pgmq.\"q_{queue}\" WHERE message->>'tenant_uuid' = $1 AND message->>'subject_uuid' = $2"
    ))
}

/// Storage executor trait implementing parameterized subject erasure against
/// PostgreSQL 17, FerretDB v2 (`documentdb_api.delete`), and `pgmq`.
#[async_trait]
pub trait PgErasureExecutor: Send + Sync {
    /// Deletes rows from `table` matching `(tenant_uuid, subject_uuid)`.
    async fn delete_postgres_subject_rows(
        &self,
        table: &str,
        tenant_uuid: &str,
        subject_uuid: &str,
    ) -> Result<u64, PgSliceError>;

    /// Deletes documents in `database.collection` via `documentdb_api.delete`.
    async fn delete_ferretdb_subject_docs(
        &self,
        database: &str,
        collection: &str,
        tenant_uuid: &str,
        subject_uuid: &str,
    ) -> Result<u64, PgSliceError>;

    /// Purges queued messages in `pgmq` queue `queue` matching `(tenant_uuid, subject_uuid)`.
    async fn purge_pgmq_subject_messages(
        &self,
        queue: &str,
        tenant_uuid: &str,
        subject_uuid: &str,
    ) -> Result<u64, PgSliceError>;
}

/// Callback trait invoked after subject deletion to flush L1/L2 caches holding
/// erased subject records.
#[async_trait]
pub trait ErasureCacheInvalidator: Send + Sync {
    /// Invalidates all cached entries belonging to `(tenant_uuid, subject_uuid)`.
    async fn invalidate_subject_cache(
        &self,
        tenant_uuid: &str,
        subject_uuid: &str,
    ) -> Result<(), PgSliceError>;
}

/// Production [`PgErasureExecutor`] backed by a live `tokio_postgres::Client`.
pub struct TokioPostgresErasureExecutor {
    client: Arc<tokio_postgres::Client>,
}

impl TokioPostgresErasureExecutor {
    /// Wraps an established `tokio_postgres::Client` for parameterized erasure queries.
    #[must_use]
    pub fn new(client: Arc<tokio_postgres::Client>) -> Self {
        Self { client }
    }
}

#[async_trait]
impl PgErasureExecutor for TokioPostgresErasureExecutor {
    async fn delete_postgres_subject_rows(
        &self,
        table: &str,
        tenant_uuid: &str,
        subject_uuid: &str,
    ) -> Result<u64, PgSliceError> {
        let sql = build_postgres_delete_sql(table)?;
        let rows = self
            .client
            .execute(&sql, &[&tenant_uuid, &subject_uuid])
            .await?;
        Ok(rows)
    }

    async fn delete_ferretdb_subject_docs(
        &self,
        database: &str,
        collection: &str,
        tenant_uuid: &str,
        subject_uuid: &str,
    ) -> Result<u64, PgSliceError> {
        validate_pg_identifier(database)?;
        let bson_cmd = build_documentdb_delete_command(collection, tenant_uuid, subject_uuid)?;
        let row = self
            .client
            .query_one(build_documentdb_delete_sql(), &[&database, &bson_cmd])
            .await?;
        let deleted: i64 = row.try_get(0).unwrap_or(0);
        Ok(u64::try_from(deleted).unwrap_or(0))
    }

    async fn purge_pgmq_subject_messages(
        &self,
        queue: &str,
        tenant_uuid: &str,
        subject_uuid: &str,
    ) -> Result<u64, PgSliceError> {
        let sql = build_pgmq_purge_sql(queue)?;
        let rows = self
            .client
            .execute(&sql, &[&tenant_uuid, &subject_uuid])
            .await?;
        Ok(rows)
    }
}

/// Orchestrates statutory GDPR/DSAR subject erasure across PostgreSQL tables,
/// FerretDB v2 collections, `pgmq` queues, and downstream cache invalidation.
/// Intentionally holds NO feature flag or license tier gate so Free, Professional,
/// and Enterprise tenants always exercise statutory erasure unhindered.
pub struct PgSliceEraser<E, C> {
    executor: Arc<E>,
    cache_invalidator: Arc<C>,
}

impl<E, C> PgSliceEraser<E, C>
where
    E: PgErasureExecutor,
    C: ErasureCacheInvalidator,
{
    /// Creates a new un-gated [`PgSliceEraser`] with the given executor and cache invalidator.
    #[must_use]
    pub fn new(executor: Arc<E>, cache_invalidator: Arc<C>) -> Self {
        Self {
            executor,
            cache_invalidator,
        }
    }

    /// Erases all records for `(req.tenant_uuid, req.subject_uuid)` across every
    /// configured PostgreSQL table, FerretDB collection, and `pgmq` queue, then
    /// flushes subject caches. Never gates on `req.tier`.
    pub async fn erase_subject(
        &self,
        req: &PgErasureRequest,
    ) -> Result<PgErasureReport, PgSliceError> {
        validate_uuid_field(&req.tenant_uuid, "tenant_uuid")?;
        validate_uuid_field(&req.subject_uuid, "subject_uuid")?;

        let mut postgres_deleted = 0_u64;
        for table in &req.postgres_tables {
            validate_pg_identifier(table)?;
            let count = self
                .executor
                .delete_postgres_subject_rows(table, &req.tenant_uuid, &req.subject_uuid)
                .await?;
            postgres_deleted = postgres_deleted.saturating_add(count);
        }

        let mut ferretdb_deleted = 0_u64;
        for (database, collection) in &req.ferretdb_collections {
            validate_pg_identifier(database)?;
            validate_pg_identifier(collection)?;
            let count = self
                .executor
                .delete_ferretdb_subject_docs(
                    database,
                    collection,
                    &req.tenant_uuid,
                    &req.subject_uuid,
                )
                .await?;
            ferretdb_deleted = ferretdb_deleted.saturating_add(count);
        }

        let mut pgmq_deleted = 0_u64;
        for queue in &req.pgmq_queues {
            validate_pg_identifier(queue)?;
            let count = self
                .executor
                .purge_pgmq_subject_messages(queue, &req.tenant_uuid, &req.subject_uuid)
                .await?;
            pgmq_deleted = pgmq_deleted.saturating_add(count);
        }

        let mut errors = Vec::new();
        let cache_invalidated = match self
            .cache_invalidator
            .invalidate_subject_cache(&req.tenant_uuid, &req.subject_uuid)
            .await
        {
            Ok(()) => true,
            Err(err) => {
                errors.push(format!("cache invalidation failed: {err}"));
                false
            }
        };

        let total_deleted = postgres_deleted
            .saturating_add(ferretdb_deleted)
            .saturating_add(pgmq_deleted);

        info!(
            tenant_uuid = %req.tenant_uuid,
            subject_uuid = %req.subject_uuid,
            tier = ?req.tier,
            postgres_deleted,
            ferretdb_deleted,
            pgmq_deleted,
            total_deleted,
            cache_invalidated,
            "statutory pg-slice subject erasure completed"
        );

        Ok(PgErasureReport {
            postgres_deleted,
            ferretdb_deleted,
            pgmq_deleted,
            total_deleted,
            cache_invalidated,
            tier: req.tier,
            errors,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    type TenantSubjectPair = (String, String);
    type FerretCollectionMap = HashMap<(String, String), Vec<TenantSubjectPair>>;

    #[derive(Default)]
    struct InMemoryPgStore {
        pg_rows: Mutex<HashMap<String, Vec<TenantSubjectPair>>>,
        ferret_docs: Mutex<FerretCollectionMap>,
        pgmq_msgs: Mutex<HashMap<String, Vec<TenantSubjectPair>>>,
        recorded_sql: Mutex<Vec<String>>,
    }

    impl InMemoryPgStore {
        fn insert_pg_row(&self, table: &str, tenant: &str, subject: &str) {
            self.pg_rows
                .lock()
                .expect("lock")
                .entry(table.to_string())
                .or_default()
                .push((tenant.to_string(), subject.to_string()));
        }

        fn insert_ferret_doc(&self, db: &str, coll: &str, tenant: &str, subject: &str) {
            self.ferret_docs
                .lock()
                .expect("lock")
                .entry((db.to_string(), coll.to_string()))
                .or_default()
                .push((tenant.to_string(), subject.to_string()));
        }

        fn insert_pgmq_msg(&self, queue: &str, tenant: &str, subject: &str) {
            self.pgmq_msgs
                .lock()
                .expect("lock")
                .entry(queue.to_string())
                .or_default()
                .push((tenant.to_string(), subject.to_string()));
        }

        fn count_pg_rows(&self, table: &str, tenant: &str, subject: &str) -> usize {
            self.pg_rows
                .lock()
                .expect("lock")
                .get(table)
                .map(|rows| {
                    rows.iter()
                        .filter(|(t, s)| t == tenant && s == subject)
                        .count()
                })
                .unwrap_or(0)
        }

        fn count_ferret_docs(&self, db: &str, coll: &str, tenant: &str, subject: &str) -> usize {
            self.ferret_docs
                .lock()
                .expect("lock")
                .get(&(db.to_string(), coll.to_string()))
                .map(|docs| {
                    docs.iter()
                        .filter(|(t, s)| t == tenant && s == subject)
                        .count()
                })
                .unwrap_or(0)
        }

        fn count_pgmq_msgs(&self, queue: &str, tenant: &str, subject: &str) -> usize {
            self.pgmq_msgs
                .lock()
                .expect("lock")
                .get(queue)
                .map(|msgs| {
                    msgs.iter()
                        .filter(|(t, s)| t == tenant && s == subject)
                        .count()
                })
                .unwrap_or(0)
        }
    }

    #[async_trait]
    impl PgErasureExecutor for InMemoryPgStore {
        async fn delete_postgres_subject_rows(
            &self,
            table: &str,
            tenant_uuid: &str,
            subject_uuid: &str,
        ) -> Result<u64, PgSliceError> {
            let sql = build_postgres_delete_sql(table)?;
            self.recorded_sql.lock().expect("lock").push(sql);
            let mut guard = self.pg_rows.lock().expect("lock");
            let entry = guard.entry(table.to_string()).or_default();
            let before = entry.len();
            entry.retain(|(t, s)| !(t == tenant_uuid && s == subject_uuid));
            Ok((before - entry.len()) as u64)
        }

        async fn delete_ferretdb_subject_docs(
            &self,
            database: &str,
            collection: &str,
            tenant_uuid: &str,
            subject_uuid: &str,
        ) -> Result<u64, PgSliceError> {
            let cmd = build_documentdb_delete_command(collection, tenant_uuid, subject_uuid)?;
            self.recorded_sql
                .lock()
                .expect("lock")
                .push(format!("{} :: {cmd}", build_documentdb_delete_sql()));
            let mut guard = self.ferret_docs.lock().expect("lock");
            let entry = guard
                .entry((database.to_string(), collection.to_string()))
                .or_default();
            let before = entry.len();
            entry.retain(|(t, s)| !(t == tenant_uuid && s == subject_uuid));
            Ok((before - entry.len()) as u64)
        }

        async fn purge_pgmq_subject_messages(
            &self,
            queue: &str,
            tenant_uuid: &str,
            subject_uuid: &str,
        ) -> Result<u64, PgSliceError> {
            let sql = build_pgmq_purge_sql(queue)?;
            self.recorded_sql.lock().expect("lock").push(sql);
            let mut guard = self.pgmq_msgs.lock().expect("lock");
            let entry = guard.entry(queue.to_string()).or_default();
            let before = entry.len();
            entry.retain(|(t, s)| !(t == tenant_uuid && s == subject_uuid));
            Ok((before - entry.len()) as u64)
        }
    }

    #[derive(Default)]
    struct RecordingCacheInvalidator {
        invalidated: Mutex<Vec<(String, String)>>,
        fail_next: Mutex<bool>,
    }

    #[async_trait]
    impl ErasureCacheInvalidator for RecordingCacheInvalidator {
        async fn invalidate_subject_cache(
            &self,
            tenant_uuid: &str,
            subject_uuid: &str,
        ) -> Result<(), PgSliceError> {
            if *self.fail_next.lock().expect("lock") {
                return Err(PgSliceError::Io(std::io::Error::other("cache down")));
            }
            self.invalidated
                .lock()
                .expect("lock")
                .push((tenant_uuid.to_string(), subject_uuid.to_string()));
            Ok(())
        }
    }

    #[tokio::test]
    async fn free_tier_statutory_erasure_purges_postgres_ferretdb_and_pgmq() {
        let store = Arc::new(InMemoryPgStore::default());
        let cache = Arc::new(RecordingCacheInvalidator::default());
        let eraser = PgSliceEraser::new(Arc::clone(&store), Arc::clone(&cache));

        let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee01";
        let other_tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee02";
        let subject = "0193f8a2-7c11-7000-8000-4a91c0ffee99";
        let bystander = "0193f8a2-7c11-7000-8000-4a91c0ffee88";

        // Seed rows for target subject, bystander subject, and other tenant.
        store.insert_pg_row("user_events", tenant, subject);
        store.insert_pg_row("user_events", tenant, subject);
        store.insert_pg_row("user_events", tenant, bystander);
        store.insert_pg_row("user_events", other_tenant, subject);

        store.insert_ferret_doc("app_db", "profiles", tenant, subject);
        store.insert_ferret_doc("app_db", "profiles", tenant, bystander);

        store.insert_pgmq_msg("audit_jobs", tenant, subject);
        store.insert_pgmq_msg("audit_jobs", tenant, bystander);

        let req = PgErasureRequest {
            tenant_uuid: tenant.to_string(),
            subject_uuid: subject.to_string(),
            tier: PoolTier::Free,
            postgres_tables: vec!["user_events".to_string()],
            ferretdb_collections: vec![("app_db".to_string(), "profiles".to_string())],
            pgmq_queues: vec!["audit_jobs".to_string()],
        };

        let report = eraser
            .erase_subject(&req)
            .await
            .expect("Free-tier statutory erasure must never be gated");
        assert_eq!(report.tier, PoolTier::Free);
        assert_eq!(report.postgres_deleted, 2);
        assert_eq!(report.ferretdb_deleted, 1);
        assert_eq!(report.pgmq_deleted, 1);
        assert_eq!(report.total_deleted, 4);
        assert!(report.cache_invalidated);
        assert!(report.errors.is_empty());

        // Subsequent queries for erased subject return 0 matching rows everywhere.
        assert_eq!(store.count_pg_rows("user_events", tenant, subject), 0);
        assert_eq!(
            store.count_ferret_docs("app_db", "profiles", tenant, subject),
            0
        );
        assert_eq!(store.count_pgmq_msgs("audit_jobs", tenant, subject), 0);

        // Bystander subject and other tenant remain intact.
        assert_eq!(store.count_pg_rows("user_events", tenant, bystander), 1);
        assert_eq!(store.count_pg_rows("user_events", other_tenant, subject), 1);
        assert_eq!(
            store.count_ferret_docs("app_db", "profiles", tenant, bystander),
            1
        );
        assert_eq!(store.count_pgmq_msgs("audit_jobs", tenant, bystander), 1);

        // Cache invalidator was invoked once for (tenant, subject).
        assert_eq!(
            *cache.invalidated.lock().expect("lock"),
            vec![(tenant.to_string(), subject.to_string())]
        );

        // Verify parameterized SQL statements were generated.
        let sqls = store.recorded_sql.lock().expect("lock");
        assert!(sqls.iter().any(
            |s| s == "DELETE FROM \"user_events\" WHERE tenant_uuid = $1 AND subject_uuid = $2"
        ));
        assert!(sqls
            .iter()
            .any(|s| s.contains("documentdb_api.delete($1, $2::documentdb_core.bson)")));
        assert!(sqls.iter().any(|s| s
            == "DELETE FROM pgmq.\"q_audit_jobs\" WHERE message->>'tenant_uuid' = $1 AND message->>'subject_uuid' = $2"));
    }

    #[tokio::test]
    async fn validation_rejects_bad_identifiers_and_uuids_and_records_cache_errors() {
        let store = Arc::new(InMemoryPgStore::default());
        let cache = Arc::new(RecordingCacheInvalidator::default());
        let eraser = PgSliceEraser::new(Arc::clone(&store), Arc::clone(&cache));

        // Reject SQL-injection table name.
        assert!(matches!(
            build_postgres_delete_sql("users; DROP TABLE users"),
            Err(PgSliceError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            validate_pg_identifier(""),
            Err(PgSliceError::InvalidIdentifier(_))
        ));
        assert!(matches!(
            validate_pg_identifier("1leading_digit"),
            Err(PgSliceError::InvalidIdentifier(_))
        ));

        // Reject invalid UUID.
        let bad_uuid_req = PgErasureRequest {
            tenant_uuid: "not valid uuid!".to_string(),
            subject_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
            tier: PoolTier::Professional,
            postgres_tables: vec![],
            ferretdb_collections: vec![],
            pgmq_queues: vec![],
        };
        assert!(matches!(
            eraser.erase_subject(&bad_uuid_req).await,
            Err(PgSliceError::InvalidUuid(_))
        ));

        // Cache failure is captured in report.errors without discarding delete counts.
        *cache.fail_next.lock().expect("lock") = true;
        let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee01";
        let subject = "0193f8a2-7c11-7000-8000-4a91c0ffee99";
        store.insert_pg_row("orders", tenant, subject);
        let req = PgErasureRequest {
            tenant_uuid: tenant.to_string(),
            subject_uuid: subject.to_string(),
            tier: PoolTier::Enterprise,
            postgres_tables: vec!["orders".to_string()],
            ferretdb_collections: vec![],
            pgmq_queues: vec![],
        };
        let report = eraser.erase_subject(&req).await.expect("erasure succeeds");
        assert_eq!(report.total_deleted, 1);
        assert!(!report.cache_invalidated);
        assert_eq!(report.errors.len(), 1);
    }
}

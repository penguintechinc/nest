//! Athena-compatible asynchronous query job state machine (`AthenaAsyncJobManager`).
//! Persists job lifecycle (`QUEUED -> RUNNING -> SUCCEEDED | FAILED | CANCELLED`)
//! in SQL (`SqliteJobStore` / `DataPool(postgres)`) with deterministic result
//! manifest paths `s3://nest-lake-<tenant_uuid>/_query_results/<job_uuid>.arrow`.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{LakeError, Result};
use crate::metering::LakeEngineLabel;

/// Lifecycle states of an Athena-compatible asynchronous query job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AsyncJobState {
    /// Accepted and waiting for a worker slot.
    Queued,
    /// Actively executing on DuckDB or Trino.
    Running,
    /// Completed successfully; Arrow IPC results written to `result_manifest_uri`.
    Succeeded,
    /// Execution failed; error message recorded.
    Failed,
    /// Cancelled by tenant request before completion.
    Cancelled,
}

impl AsyncJobState {
    /// Returns `true` for terminal states (`Succeeded`, `Failed`, `Cancelled`).
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            AsyncJobState::Succeeded | AsyncJobState::Failed | AsyncJobState::Cancelled
        )
    }

    /// Returns `true` when transitioning from `self` to `next` is legal.
    pub fn can_transition_to(self, next: AsyncJobState) -> bool {
        matches!(
            (self, next),
            (AsyncJobState::Queued, AsyncJobState::Running)
                | (AsyncJobState::Queued, AsyncJobState::Cancelled)
                | (AsyncJobState::Queued, AsyncJobState::Failed)
                | (AsyncJobState::Running, AsyncJobState::Succeeded)
                | (AsyncJobState::Running, AsyncJobState::Failed)
                | (AsyncJobState::Running, AsyncJobState::Cancelled)
        )
    }
}

/// Persisted record describing an Athena-compatible async query execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AsyncJobRecord {
    /// Unique job UUID.
    pub job_uuid: Uuid,
    /// Owning tenant UUID.
    pub tenant_uuid: Uuid,
    /// Target warehouse UUID.
    pub warehouse_uuid: Uuid,
    /// SQL text submitted by the caller.
    pub sql: String,
    /// Current lifecycle state.
    pub state: AsyncJobState,
    /// Selected execution engine once scheduled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<LakeEngineLabel>,
    /// Deterministic Arrow IPC result manifest URI in the tenant bucket.
    pub result_manifest_uri: String,
    /// Bytes scanned upon completion.
    pub bytes_scanned: u64,
    /// Rows returned upon completion.
    pub rows_returned: u64,
    /// Optional failure reason when `state == Failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: u64,
    /// Last update timestamp in Unix milliseconds.
    pub updated_at_ms: u64,
}

/// SQL persistence trait for [`AthenaAsyncJobManager`].
#[async_trait]
pub trait AsyncJobStore: Send + Sync {
    /// Persists a newly submitted job record.
    async fn insert(&self, record: &AsyncJobRecord) -> Result<()>;
    /// Loads a job record scoped to `tenant_uuid`.
    async fn get(&self, tenant_uuid: Uuid, job_uuid: Uuid) -> Result<AsyncJobRecord>;
    /// Updates an existing job record.
    async fn update(&self, record: &AsyncJobRecord) -> Result<()>;
}

/// Embedded SQLite-backed [`AsyncJobStore`] for deterministic local/restart tests.
pub struct SqliteJobStore {
    conn: Mutex<rusqlite::Connection>,
}

impl SqliteJobStore {
    /// Opens or creates a SQLite job database at `path` and ensures schema exists.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = rusqlite::Connection::open(path)
            .map_err(|e| LakeError::Storage(format!("sqlite job store open: {e}")))?;
        Self::init_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Creates an in-memory SQLite job store for fast unit tests.
    pub fn in_memory() -> Result<Self> {
        let conn = rusqlite::Connection::open_in_memory()
            .map_err(|e| LakeError::Storage(format!("sqlite job store mem: {e}")))?;
        Self::init_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn init_schema(conn: &rusqlite::Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS lake_async_jobs (
                 tenant_uuid TEXT NOT NULL,
                 job_uuid TEXT NOT NULL,
                 record_json TEXT NOT NULL,
                 PRIMARY KEY (tenant_uuid, job_uuid)
             );",
        )
        .map_err(|e| LakeError::Storage(format!("sqlite job schema: {e}")))
    }
}

#[async_trait]
impl AsyncJobStore for SqliteJobStore {
    async fn insert(&self, record: &AsyncJobRecord) -> Result<()> {
        let json = serde_json::to_string(record)
            .map_err(|e| LakeError::Internal(format!("serialize job: {e}")))?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("job store mutex poisoned".to_string()))?;
        conn.execute(
            "INSERT INTO lake_async_jobs (tenant_uuid, job_uuid, record_json)
             VALUES (?1, ?2, ?3)",
            rusqlite::params![
                record.tenant_uuid.to_string(),
                record.job_uuid.to_string(),
                json
            ],
        )
        .map_err(|e| LakeError::Storage(format!("sqlite insert job: {e}")))?;
        Ok(())
    }

    async fn get(&self, tenant_uuid: Uuid, job_uuid: Uuid) -> Result<AsyncJobRecord> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("job store mutex poisoned".to_string()))?;
        let raw: String = conn
            .query_row(
                "SELECT record_json FROM lake_async_jobs
                 WHERE tenant_uuid = ?1 AND job_uuid = ?2",
                rusqlite::params![tenant_uuid.to_string(), job_uuid.to_string()],
                |r| r.get(0),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    LakeError::NotFound(format!("async job {job_uuid} not found"))
                }
                other => LakeError::Storage(format!("sqlite get job: {other}")),
            })?;
        serde_json::from_str(&raw).map_err(|e| LakeError::Internal(format!("deserialize job: {e}")))
    }

    async fn update(&self, record: &AsyncJobRecord) -> Result<()> {
        let json = serde_json::to_string(record)
            .map_err(|e| LakeError::Internal(format!("serialize job: {e}")))?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("job store mutex poisoned".to_string()))?;
        let rows = conn
            .execute(
                "UPDATE lake_async_jobs SET record_json = ?1
                 WHERE tenant_uuid = ?2 AND job_uuid = ?3",
                rusqlite::params![
                    json,
                    record.tenant_uuid.to_string(),
                    record.job_uuid.to_string()
                ],
            )
            .map_err(|e| LakeError::Storage(format!("sqlite update job: {e}")))?;
        if rows != 1 {
            return Err(LakeError::NotFound(format!(
                "async job {} not found",
                record.job_uuid
            )));
        }
        Ok(())
    }
}

/// Manages Athena-compatible async query job lifecycle and result manifest paths.
#[derive(Clone)]
pub struct AthenaAsyncJobManager {
    store: Arc<dyn AsyncJobStore>,
}

impl AthenaAsyncJobManager {
    /// Creates a new [`AthenaAsyncJobManager`] backed by `store`.
    pub fn new(store: Arc<dyn AsyncJobStore>) -> Self {
        Self { store }
    }

    /// Computes the canonical Arrow IPC result manifest URI for `(tenant_uuid, job_uuid)`:
    /// `s3://nest-lake-<tenant_uuid>/_query_results/<job_uuid>.arrow`.
    pub fn result_manifest_uri(tenant_uuid: Uuid, job_uuid: Uuid) -> String {
        format!("s3://nest-lake-{tenant_uuid}/_query_results/{job_uuid}.arrow")
    }

    /// Submits a new async job in [`AsyncJobState::Queued`].
    pub async fn submit_job(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        sql: impl Into<String>,
    ) -> Result<AsyncJobRecord> {
        let sql = sql.into();
        if sql.trim().is_empty() {
            return Err(LakeError::InvalidArgument(
                "async query SQL must not be empty".to_string(),
            ));
        }
        let job_uuid = Uuid::now_v7();
        let now = now_ms();
        let record = AsyncJobRecord {
            job_uuid,
            tenant_uuid,
            warehouse_uuid,
            sql,
            state: AsyncJobState::Queued,
            engine: None,
            result_manifest_uri: Self::result_manifest_uri(tenant_uuid, job_uuid),
            bytes_scanned: 0,
            rows_returned: 0,
            error_message: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        self.store.insert(&record).await?;
        Ok(record)
    }

    /// Transitions a job from `QUEUED` to `RUNNING` on `engine`.
    pub async fn mark_running(
        &self,
        tenant_uuid: Uuid,
        job_uuid: Uuid,
        engine: LakeEngineLabel,
    ) -> Result<AsyncJobRecord> {
        let mut rec = self.store.get(tenant_uuid, job_uuid).await?;
        ensure_transition(rec.state, AsyncJobState::Running)?;
        rec.state = AsyncJobState::Running;
        rec.engine = Some(engine);
        rec.updated_at_ms = now_ms();
        self.store.update(&rec).await?;
        Ok(rec)
    }

    /// Transitions a job from `RUNNING` to `SUCCEEDED` with final scan statistics.
    pub async fn mark_succeeded(
        &self,
        tenant_uuid: Uuid,
        job_uuid: Uuid,
        bytes_scanned: u64,
        rows_returned: u64,
    ) -> Result<AsyncJobRecord> {
        let mut rec = self.store.get(tenant_uuid, job_uuid).await?;
        ensure_transition(rec.state, AsyncJobState::Succeeded)?;
        rec.state = AsyncJobState::Succeeded;
        rec.bytes_scanned = bytes_scanned;
        rec.rows_returned = rows_returned;
        rec.updated_at_ms = now_ms();
        self.store.update(&rec).await?;
        Ok(rec)
    }

    /// Transitions a job from `QUEUED` or `RUNNING` to `FAILED`.
    pub async fn mark_failed(
        &self,
        tenant_uuid: Uuid,
        job_uuid: Uuid,
        error_message: impl Into<String>,
    ) -> Result<AsyncJobRecord> {
        let mut rec = self.store.get(tenant_uuid, job_uuid).await?;
        ensure_transition(rec.state, AsyncJobState::Failed)?;
        rec.state = AsyncJobState::Failed;
        rec.error_message = Some(error_message.into());
        rec.updated_at_ms = now_ms();
        self.store.update(&rec).await?;
        Ok(rec)
    }

    /// Cancels a `QUEUED` or `RUNNING` job.
    pub async fn cancel_job(&self, tenant_uuid: Uuid, job_uuid: Uuid) -> Result<AsyncJobRecord> {
        let mut rec = self.store.get(tenant_uuid, job_uuid).await?;
        ensure_transition(rec.state, AsyncJobState::Cancelled)?;
        rec.state = AsyncJobState::Cancelled;
        rec.updated_at_ms = now_ms();
        self.store.update(&rec).await?;
        Ok(rec)
    }

    /// Loads the current job record scoped to `tenant_uuid`.
    pub async fn get_job(&self, tenant_uuid: Uuid, job_uuid: Uuid) -> Result<AsyncJobRecord> {
        self.store.get(tenant_uuid, job_uuid).await
    }
}

fn ensure_transition(from: AsyncJobState, to: AsyncJobState) -> Result<()> {
    if from.can_transition_to(to) {
        Ok(())
    } else {
        Err(LakeError::InvalidStateTransition(format!(
            "cannot transition async job from {from:?} to {to:?}"
        )))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn enforces_state_machine_and_manifest_path() {
        let store = Arc::new(SqliteJobStore::in_memory().expect("store"));
        let mgr = AthenaAsyncJobManager::new(store);
        let tenant = Uuid::now_v7();
        let other_tenant = Uuid::now_v7();
        let wh = Uuid::now_v7();

        assert!(mgr.submit_job(tenant, wh, "   ").await.is_err());

        let job = mgr
            .submit_job(tenant, wh, "SELECT count(*) FROM orders")
            .await
            .expect("submit");
        assert_eq!(job.state, AsyncJobState::Queued);
        assert_eq!(
            job.result_manifest_uri,
            format!(
                "s3://nest-lake-{tenant}/_query_results/{}.arrow",
                job.job_uuid
            )
        );
        // Cross-tenant isolation on lookup.
        assert!(matches!(
            mgr.get_job(other_tenant, job.job_uuid).await,
            Err(LakeError::NotFound(_))
        ));

        let running = mgr
            .mark_running(tenant, job.job_uuid, LakeEngineLabel::DuckDb)
            .await
            .expect("running");
        assert_eq!(running.state, AsyncJobState::Running);
        assert!(!running.state.is_terminal());

        let done = mgr
            .mark_succeeded(tenant, job.job_uuid, 1024, 42)
            .await
            .expect("succeeded");
        assert_eq!(done.state, AsyncJobState::Succeeded);
        assert!(done.state.is_terminal());
        assert_eq!(done.bytes_scanned, 1024);
        assert_eq!(done.rows_returned, 42);

        // Cannot cancel or re-run a succeeded job.
        assert!(matches!(
            mgr.cancel_job(tenant, job.job_uuid).await,
            Err(LakeError::InvalidStateTransition(_))
        ));

        // Cancel and Fail paths.
        let j2 = mgr
            .submit_job(tenant, wh, "SELECT 1")
            .await
            .expect("submit 2");
        let cancelled = mgr.cancel_job(tenant, j2.job_uuid).await.expect("cancel");
        assert_eq!(cancelled.state, AsyncJobState::Cancelled);

        let j3 = mgr
            .submit_job(tenant, wh, "SELECT 2")
            .await
            .expect("submit 3");
        let failed = mgr
            .mark_failed(tenant, j3.job_uuid, "oom")
            .await
            .expect("fail");
        assert_eq!(failed.state, AsyncJobState::Failed);
        assert_eq!(failed.error_message.as_deref(), Some("oom"));
    }
}

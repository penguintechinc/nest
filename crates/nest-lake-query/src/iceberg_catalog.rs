//! Persistent SQL-backed Iceberg REST OpenAPI v1 catalog (`PostgresIcebergCatalog`).
//! Persists namespaces, tables, schemas, and atomic optimistic-concurrency snapshots
//! in `DataPool(postgres)` (or embedded SQLite for local/restart tests), vending
//! S3 credentials scoped strictly to `s3://nest-lake-{tenant_uuid}/{warehouse_uuid}/*`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{LakeError, Result};

/// Default PQ-TLS S3 endpoint served by `nest-objects` via `nest-db-proxy:9000`.
pub const DEFAULT_S3_ENDPOINT: &str = "https://nest-db-proxy.nest.svc.cluster.local:9000";

/// Default vended credential TTL (15 minutes).
pub const VENDED_CREDENTIAL_TTL_SECS: u64 = 900;

/// Iceberg column definition persisted in table schema metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IcebergField {
    /// Iceberg field ID.
    pub id: i32,
    /// Column name.
    pub name: String,
    /// Whether the column is non-nullable.
    pub required: bool,
    /// Iceberg primitive/complex type name (e.g. `"long"`, `"string"`, `"double"`).
    #[serde(rename = "type")]
    pub field_type: String,
}

/// Iceberg table schema definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IcebergSchema {
    /// Schema identifier version.
    pub schema_id: i32,
    /// Ordered fields in this schema.
    pub fields: Vec<IcebergField>,
}

/// Manifest summary attached to a committed Iceberg snapshot for byte-pruning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IcebergSnapshot {
    /// Unique monotonically increasing snapshot ID.
    pub snapshot_id: i64,
    /// Optional parent snapshot ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_snapshot_id: Option<i64>,
    /// Commit timestamp in epoch milliseconds.
    pub timestamp_ms: i64,
    /// Manifest list path inside the tenant warehouse bucket.
    pub manifest_list: String,
    /// Total Parquet data bytes referenced by this snapshot's manifests.
    pub total_data_bytes: u64,
    /// Total data files referenced by this snapshot.
    pub total_data_files: u64,
    /// Optional summary properties (e.g. `"operation": "append"`).
    #[serde(default)]
    pub summary: BTreeMap<String, String>,
}

/// Complete persisted Iceberg table metadata record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IcebergTableMetadata {
    /// Unique table UUID.
    pub table_uuid: Uuid,
    /// Owning tenant UUID.
    pub tenant_uuid: Uuid,
    /// Warehouse UUID.
    pub warehouse_uuid: Uuid,
    /// Namespace name.
    pub namespace: String,
    /// Table name.
    pub table_name: String,
    /// Fully qualified S3 table root (`s3://nest-lake-{tenant}/{warehouse}/{ns}/{table}`).
    pub location: String,
    /// Optimistic-concurrency metadata version counter.
    pub metadata_version: i64,
    /// Active table schema.
    pub schema: IcebergSchema,
    /// Current snapshot ID, if any snapshots have been committed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_snapshot_id: Option<i64>,
    /// Ordered history of committed snapshots.
    pub snapshots: Vec<IcebergSnapshot>,
}

/// Short-lived S3 credentials vended strictly for one tenant warehouse prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VendedS3Credentials {
    /// Scoped STS access key ID.
    pub access_key_id: String,
    /// Scoped STS secret access key.
    pub secret_access_key: String,
    /// Scoped STS session token.
    pub session_token: String,
    /// Expiration timestamp in Unix milliseconds.
    pub expires_at_unix_ms: u64,
    /// Exact S3 scope prefix (`s3://nest-lake-{tenant_uuid}/{warehouse_uuid}/*`).
    pub scope_prefix: String,
    /// HTTPS `nest-objects` endpoint (`https://nest-db-proxy.nest.svc.cluster.local:9000`).
    pub s3_endpoint: String,
}

/// Request payload for `POST /v1/{prefix}/namespaces`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateNamespaceRequest {
    /// Namespace path segments (joined with `.`).
    pub namespace: Vec<String>,
    /// Optional namespace properties.
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
}

/// Response payload for namespace creation/lookup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NamespaceResponse {
    /// Namespace path segments.
    pub namespace: Vec<String>,
    /// Namespace properties.
    pub properties: BTreeMap<String, String>,
}

/// Response payload for `GET /v1/{prefix}/namespaces`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListNamespacesResponse {
    /// All namespaces in the warehouse.
    pub namespaces: Vec<Vec<String>>,
}

/// Request payload for `POST /v1/{prefix}/namespaces/{ns}/tables`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateTableRequest {
    /// Table name.
    pub name: String,
    /// Initial Iceberg schema.
    pub schema: IcebergSchema,
    /// Optional custom location (must still lie inside tenant warehouse prefix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
}

/// Response payload for `GET /v1/{prefix}/namespaces/{ns}/tables`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListTablesResponse {
    /// Table identifiers under the namespace.
    pub identifiers: Vec<TableIdentifier>,
}

/// Iceberg REST OpenAPI v1 table identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableIdentifier {
    /// Namespace path segments.
    pub namespace: Vec<String>,
    /// Table name.
    pub name: String,
}

/// Atomic optimistic-concurrency `CommitTable` request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommitTableRequest {
    /// Expected `current_snapshot_id` (`None` when committing the first snapshot).
    pub expected_snapshot_id: Option<i64>,
    /// Expected `metadata_version` for strict compare-and-swap.
    pub expected_metadata_version: i64,
    /// New snapshot to commit atomically.
    pub new_snapshot: IcebergSnapshot,
}

/// Response returned by `CreateTable`, `LoadTable`, and `CommitTable`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LoadTableResponse {
    /// Metadata location URI.
    pub metadata_location: String,
    /// Full Iceberg table metadata.
    pub metadata: IcebergTableMetadata,
    /// Vended S3 credentials scoped to `s3://nest-lake-{tenant}/{warehouse}/*`.
    pub config: BTreeMap<String, String>,
    /// Structured vended S3 credentials.
    pub vended_credentials: VendedS3Credentials,
}

/// Iceberg REST `/v1/config` discovery response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogConfigResponse {
    /// Default catalog properties.
    pub defaults: BTreeMap<String, String>,
    /// Non-overridable catalog properties.
    pub overrides: BTreeMap<String, String>,
}

/// Trait abstracting the SQL persistence store backing [`PostgresIcebergCatalog`].
#[async_trait]
pub trait CatalogSqlStore: Send + Sync {
    /// Creates a namespace if it does not already exist.
    async fn create_namespace(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        properties: &BTreeMap<String, String>,
    ) -> Result<()>;

    /// Lists all namespaces for `(tenant_uuid, warehouse_uuid)`.
    async fn list_namespaces(&self, tenant_uuid: Uuid, warehouse_uuid: Uuid)
        -> Result<Vec<String>>;

    /// Persists a newly created table metadata record.
    async fn create_table(&self, metadata: &IcebergTableMetadata) -> Result<()>;

    /// Lists all table names in a namespace.
    async fn list_tables(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
    ) -> Result<Vec<String>>;

    /// Loads complete table metadata including snapshot history.
    async fn load_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
    ) -> Result<IcebergTableMetadata>;

    /// Atomically commits a new snapshot using optimistic concurrency control.
    async fn commit_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        commit: &CommitTableRequest,
    ) -> Result<IcebergTableMetadata>;

    /// Expires historical snapshots older than `max_snapshot_age_ms` while keeping
    /// at least `retain_last` most recent snapshots (and always retaining the current
    /// active snapshot). Returns updated metadata and the list of expired snapshots.
    async fn expire_snapshots(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        retain_last: usize,
        max_snapshot_age_ms: u64,
    ) -> Result<(IcebergTableMetadata, Vec<IcebergSnapshot>)>;
}

/// Embedded SQLite-backed [`CatalogSqlStore`] for deterministic restart-persistence
/// tests without requiring a live Docker/PostgreSQL daemon.
pub struct SqliteCatalogStore {
    conn: Mutex<rusqlite::Connection>,
}

impl SqliteCatalogStore {
    /// Opens (or creates) a persistent SQLite catalog database at `path` and
    /// bootstraps the Iceberg catalog tables if absent.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = rusqlite::Connection::open(path)
            .map_err(|e| LakeError::Storage(format!("sqlite open: {e}")))?;
        Self::init_schema(&conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn init_schema(conn: &rusqlite::Connection) -> Result<()> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             CREATE TABLE IF NOT EXISTS iceberg_namespaces (
                 tenant_uuid TEXT NOT NULL,
                 warehouse_uuid TEXT NOT NULL,
                 namespace TEXT NOT NULL,
                 properties_json TEXT NOT NULL,
                 PRIMARY KEY (tenant_uuid, warehouse_uuid, namespace)
             );
             CREATE TABLE IF NOT EXISTS iceberg_tables (
                 tenant_uuid TEXT NOT NULL,
                 warehouse_uuid TEXT NOT NULL,
                 namespace TEXT NOT NULL,
                 table_name TEXT NOT NULL,
                 metadata_version INTEGER NOT NULL,
                 current_snapshot_id INTEGER,
                 metadata_json TEXT NOT NULL,
                 PRIMARY KEY (tenant_uuid, warehouse_uuid, namespace, table_name),
                 FOREIGN KEY (tenant_uuid, warehouse_uuid, namespace)
                     REFERENCES iceberg_namespaces (tenant_uuid, warehouse_uuid, namespace)
             );",
        )
        .map_err(|e| LakeError::Storage(format!("sqlite init schema: {e}")))
    }
}

#[async_trait]
impl CatalogSqlStore for SqliteCatalogStore {
    async fn create_namespace(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        properties: &BTreeMap<String, String>,
    ) -> Result<()> {
        let props_json = serde_json::to_string(properties)
            .map_err(|e| LakeError::Internal(format!("serialize props: {e}")))?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("sqlite mutex poisoned".to_string()))?;
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO iceberg_namespaces
                 (tenant_uuid, warehouse_uuid, namespace, properties_json)
                 VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    tenant_uuid.to_string(),
                    warehouse_uuid.to_string(),
                    namespace,
                    props_json
                ],
            )
            .map_err(|e| LakeError::Storage(format!("sqlite insert namespace: {e}")))?;
        if inserted == 0 {
            return Err(LakeError::AlreadyExists(format!(
                "namespace {namespace:?} already exists"
            )));
        }
        Ok(())
    }

    async fn list_namespaces(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
    ) -> Result<Vec<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("sqlite mutex poisoned".to_string()))?;
        let mut stmt = conn
            .prepare(
                "SELECT namespace FROM iceberg_namespaces
                 WHERE tenant_uuid = ?1 AND warehouse_uuid = ?2
                 ORDER BY namespace ASC",
            )
            .map_err(|e| LakeError::Storage(format!("sqlite prepare list ns: {e}")))?;
        let rows = stmt
            .query_map(
                rusqlite::params![tenant_uuid.to_string(), warehouse_uuid.to_string()],
                |r| r.get::<_, String>(0),
            )
            .map_err(|e| LakeError::Storage(format!("sqlite query list ns: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| LakeError::Storage(format!("sqlite row: {e}")))?);
        }
        Ok(out)
    }

    async fn create_table(&self, metadata: &IcebergTableMetadata) -> Result<()> {
        let meta_json = serde_json::to_string(metadata)
            .map_err(|e| LakeError::Internal(format!("serialize metadata: {e}")))?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("sqlite mutex poisoned".to_string()))?;
        let ns_exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM iceberg_namespaces
                 WHERE tenant_uuid = ?1 AND warehouse_uuid = ?2 AND namespace = ?3",
                rusqlite::params![
                    metadata.tenant_uuid.to_string(),
                    metadata.warehouse_uuid.to_string(),
                    metadata.namespace
                ],
                |r| r.get(0),
            )
            .map_err(|e| LakeError::Storage(format!("sqlite check ns: {e}")))?;
        if ns_exists == 0 {
            return Err(LakeError::NotFound(format!(
                "namespace {:?} not found",
                metadata.namespace
            )));
        }
        let inserted = conn
            .execute(
                "INSERT OR IGNORE INTO iceberg_tables
                 (tenant_uuid, warehouse_uuid, namespace, table_name, metadata_version, current_snapshot_id, metadata_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    metadata.tenant_uuid.to_string(),
                    metadata.warehouse_uuid.to_string(),
                    metadata.namespace,
                    metadata.table_name,
                    metadata.metadata_version,
                    metadata.current_snapshot_id,
                    meta_json
                ],
            )
            .map_err(|e| LakeError::Storage(format!("sqlite insert table: {e}")))?;
        if inserted == 0 {
            return Err(LakeError::AlreadyExists(format!(
                "table {}.{} already exists",
                metadata.namespace, metadata.table_name
            )));
        }
        Ok(())
    }

    async fn list_tables(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
    ) -> Result<Vec<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("sqlite mutex poisoned".to_string()))?;
        let mut stmt = conn
            .prepare(
                "SELECT table_name FROM iceberg_tables
                 WHERE tenant_uuid = ?1 AND warehouse_uuid = ?2 AND namespace = ?3
                 ORDER BY table_name ASC",
            )
            .map_err(|e| LakeError::Storage(format!("sqlite prepare list tables: {e}")))?;
        let rows = stmt
            .query_map(
                rusqlite::params![
                    tenant_uuid.to_string(),
                    warehouse_uuid.to_string(),
                    namespace
                ],
                |r| r.get::<_, String>(0),
            )
            .map_err(|e| LakeError::Storage(format!("sqlite query list tables: {e}")))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(|e| LakeError::Storage(format!("sqlite row: {e}")))?);
        }
        Ok(out)
    }

    async fn load_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
    ) -> Result<IcebergTableMetadata> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("sqlite mutex poisoned".to_string()))?;
        let raw: String = conn
            .query_row(
                "SELECT metadata_json FROM iceberg_tables
                 WHERE tenant_uuid = ?1 AND warehouse_uuid = ?2 AND namespace = ?3 AND table_name = ?4",
                rusqlite::params![
                    tenant_uuid.to_string(),
                    warehouse_uuid.to_string(),
                    namespace,
                    table_name
                ],
                |r| r.get(0),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    LakeError::NotFound(format!("table {namespace}.{table_name} not found"))
                }
                other => LakeError::Storage(format!("sqlite load table: {other}")),
            })?;
        serde_json::from_str(&raw)
            .map_err(|e| LakeError::Internal(format!("deserialize metadata: {e}")))
    }

    async fn commit_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        commit: &CommitTableRequest,
    ) -> Result<IcebergTableMetadata> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("sqlite mutex poisoned".to_string()))?;
        let tx = conn
            .transaction()
            .map_err(|e| LakeError::Storage(format!("sqlite begin tx: {e}")))?;

        let raw: String = tx
            .query_row(
                "SELECT metadata_json FROM iceberg_tables
                 WHERE tenant_uuid = ?1 AND warehouse_uuid = ?2 AND namespace = ?3 AND table_name = ?4",
                rusqlite::params![
                    tenant_uuid.to_string(),
                    warehouse_uuid.to_string(),
                    namespace,
                    table_name
                ],
                |r| r.get(0),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    LakeError::NotFound(format!("table {namespace}.{table_name} not found"))
                }
                other => LakeError::Storage(format!("sqlite commit load: {other}")),
            })?;

        let mut meta: IcebergTableMetadata = serde_json::from_str(&raw)
            .map_err(|e| LakeError::Internal(format!("deserialize metadata: {e}")))?;

        if meta.metadata_version != commit.expected_metadata_version
            || meta.current_snapshot_id != commit.expected_snapshot_id
        {
            return Err(LakeError::CommitConflict(format!(
                "expected version={} snapshot={:?}, actual version={} snapshot={:?}",
                commit.expected_metadata_version,
                commit.expected_snapshot_id,
                meta.metadata_version,
                meta.current_snapshot_id
            )));
        }

        let new_version = meta.metadata_version + 1;
        let new_snap_id = commit.new_snapshot.snapshot_id;
        meta.metadata_version = new_version;
        meta.current_snapshot_id = Some(new_snap_id);
        meta.snapshots.push(commit.new_snapshot.clone());

        let updated_json = serde_json::to_string(&meta)
            .map_err(|e| LakeError::Internal(format!("serialize updated metadata: {e}")))?;
        let rows = tx
            .execute(
                "UPDATE iceberg_tables
                 SET metadata_version = ?1, current_snapshot_id = ?2, metadata_json = ?3
                 WHERE tenant_uuid = ?4 AND warehouse_uuid = ?5 AND namespace = ?6 AND table_name = ?7
                   AND metadata_version = ?8",
                rusqlite::params![
                    new_version,
                    new_snap_id,
                    updated_json,
                    tenant_uuid.to_string(),
                    warehouse_uuid.to_string(),
                    namespace,
                    table_name,
                    commit.expected_metadata_version
                ],
            )
            .map_err(|e| LakeError::Storage(format!("sqlite commit update: {e}")))?;
        if rows != 1 {
            return Err(LakeError::CommitConflict(
                "concurrent modification detected during CommitTable".to_string(),
            ));
        }
        tx.commit()
            .map_err(|e| LakeError::Storage(format!("sqlite commit tx: {e}")))?;
        Ok(meta)
    }

    async fn expire_snapshots(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        retain_last: usize,
        max_snapshot_age_ms: u64,
    ) -> Result<(IcebergTableMetadata, Vec<IcebergSnapshot>)> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| LakeError::Internal("sqlite mutex poisoned".to_string()))?;
        let tx = conn
            .transaction()
            .map_err(|e| LakeError::Storage(format!("sqlite begin expire tx: {e}")))?;

        let raw: String = tx
            .query_row(
                "SELECT metadata_json FROM iceberg_tables
                 WHERE tenant_uuid = ?1 AND warehouse_uuid = ?2 AND namespace = ?3 AND table_name = ?4",
                rusqlite::params![
                    tenant_uuid.to_string(),
                    warehouse_uuid.to_string(),
                    namespace,
                    table_name
                ],
                |r| r.get(0),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    LakeError::NotFound(format!("table {namespace}.{table_name} not found"))
                }
                other => LakeError::Storage(format!("sqlite expire load: {other}")),
            })?;

        let mut meta: IcebergTableMetadata = serde_json::from_str(&raw)
            .map_err(|e| LakeError::Internal(format!("deserialize metadata: {e}")))?;
        let expected_version = meta.metadata_version;
        let expired = prune_expired_snapshots(&mut meta, retain_last, max_snapshot_age_ms);
        if expired.is_empty() {
            return Ok((meta, expired));
        }

        let new_version = expected_version + 1;
        meta.metadata_version = new_version;
        let updated_json = serde_json::to_string(&meta)
            .map_err(|e| LakeError::Internal(format!("serialize metadata: {e}")))?;
        let rows = tx
            .execute(
                "UPDATE iceberg_tables
                 SET metadata_version = ?1, current_snapshot_id = ?2, metadata_json = ?3
                 WHERE tenant_uuid = ?4 AND warehouse_uuid = ?5 AND namespace = ?6 AND table_name = ?7
                   AND metadata_version = ?8",
                rusqlite::params![
                    new_version,
                    meta.current_snapshot_id,
                    updated_json,
                    tenant_uuid.to_string(),
                    warehouse_uuid.to_string(),
                    namespace,
                    table_name,
                    expected_version
                ],
            )
            .map_err(|e| LakeError::Storage(format!("sqlite expire update: {e}")))?;
        if rows != 1 {
            return Err(LakeError::CommitConflict(
                "concurrent modification detected during expire_snapshots".to_string(),
            ));
        }
        tx.commit()
            .map_err(|e| LakeError::Storage(format!("sqlite expire commit: {e}")))?;
        Ok((meta, expired))
    }
}

/// PostgreSQL 17 `DataPool(postgres)` implementation of [`CatalogSqlStore`].
/// Uses parameterized queries and `UPDATE ... WHERE metadata_version = $8` for
/// atomic optimistic concurrency on `CommitTable`.
pub struct PostgresCatalogStore {
    client: tokio_postgres::Client,
}

impl PostgresCatalogStore {
    /// Connects to PostgreSQL via `tokio-postgres` and initializes the Iceberg
    /// catalog schema tables if absent.
    pub async fn connect_no_tls(dsn: &str) -> Result<Self> {
        let (client, connection) = tokio_postgres::connect(dsn, tokio_postgres::NoTls)
            .await
            .map_err(|e| LakeError::Storage(format!("postgres connect: {e}")))?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::error!(error = %e, "postgres iceberg catalog connection error");
            }
        });
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS iceberg_namespaces (
                     tenant_uuid TEXT NOT NULL,
                     warehouse_uuid TEXT NOT NULL,
                     namespace TEXT NOT NULL,
                     properties_json TEXT NOT NULL,
                     PRIMARY KEY (tenant_uuid, warehouse_uuid, namespace)
                 );
                 CREATE TABLE IF NOT EXISTS iceberg_tables (
                     tenant_uuid TEXT NOT NULL,
                     warehouse_uuid TEXT NOT NULL,
                     namespace TEXT NOT NULL,
                     table_name TEXT NOT NULL,
                     metadata_version BIGINT NOT NULL,
                     current_snapshot_id BIGINT,
                     metadata_json TEXT NOT NULL,
                     PRIMARY KEY (tenant_uuid, warehouse_uuid, namespace, table_name),
                     FOREIGN KEY (tenant_uuid, warehouse_uuid, namespace)
                         REFERENCES iceberg_namespaces (tenant_uuid, warehouse_uuid, namespace)
                 );",
            )
            .await
            .map_err(|e| LakeError::Storage(format!("postgres init schema: {e}")))?;
        Ok(Self { client })
    }
}

#[async_trait]
impl CatalogSqlStore for PostgresCatalogStore {
    async fn create_namespace(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        properties: &BTreeMap<String, String>,
    ) -> Result<()> {
        let props_json = serde_json::to_string(properties)
            .map_err(|e| LakeError::Internal(format!("serialize props: {e}")))?;
        let t = tenant_uuid.to_string();
        let w = warehouse_uuid.to_string();
        let rows = self
            .client
            .execute(
                "INSERT INTO iceberg_namespaces (tenant_uuid, warehouse_uuid, namespace, properties_json)
                 VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                &[&t, &w, &namespace, &props_json],
            )
            .await
            .map_err(|e| LakeError::Storage(format!("pg create namespace: {e}")))?;
        if rows == 0 {
            return Err(LakeError::AlreadyExists(format!(
                "namespace {namespace:?} already exists"
            )));
        }
        Ok(())
    }

    async fn list_namespaces(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
    ) -> Result<Vec<String>> {
        let t = tenant_uuid.to_string();
        let w = warehouse_uuid.to_string();
        let rows = self
            .client
            .query(
                "SELECT namespace FROM iceberg_namespaces
                 WHERE tenant_uuid = $1 AND warehouse_uuid = $2 ORDER BY namespace ASC",
                &[&t, &w],
            )
            .await
            .map_err(|e| LakeError::Storage(format!("pg list namespaces: {e}")))?;
        Ok(rows.into_iter().map(|r| r.get::<_, String>(0)).collect())
    }

    async fn create_table(&self, metadata: &IcebergTableMetadata) -> Result<()> {
        let meta_json = serde_json::to_string(metadata)
            .map_err(|e| LakeError::Internal(format!("serialize metadata: {e}")))?;
        let t = metadata.tenant_uuid.to_string();
        let w = metadata.warehouse_uuid.to_string();
        let rows = self
            .client
            .execute(
                "INSERT INTO iceberg_tables
                 (tenant_uuid, warehouse_uuid, namespace, table_name, metadata_version, current_snapshot_id, metadata_json)
                 VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT DO NOTHING",
                &[
                    &t,
                    &w,
                    &metadata.namespace,
                    &metadata.table_name,
                    &metadata.metadata_version,
                    &metadata.current_snapshot_id,
                    &meta_json,
                ],
            )
            .await
            .map_err(|e| LakeError::Storage(format!("pg create table: {e}")))?;
        if rows == 0 {
            return Err(LakeError::AlreadyExists(format!(
                "table {}.{} already exists",
                metadata.namespace, metadata.table_name
            )));
        }
        Ok(())
    }

    async fn list_tables(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
    ) -> Result<Vec<String>> {
        let t = tenant_uuid.to_string();
        let w = warehouse_uuid.to_string();
        let rows = self
            .client
            .query(
                "SELECT table_name FROM iceberg_tables
                 WHERE tenant_uuid = $1 AND warehouse_uuid = $2 AND namespace = $3
                 ORDER BY table_name ASC",
                &[&t, &w, &namespace],
            )
            .await
            .map_err(|e| LakeError::Storage(format!("pg list tables: {e}")))?;
        Ok(rows.into_iter().map(|r| r.get::<_, String>(0)).collect())
    }

    async fn load_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
    ) -> Result<IcebergTableMetadata> {
        let t = tenant_uuid.to_string();
        let w = warehouse_uuid.to_string();
        let row = self
            .client
            .query_opt(
                "SELECT metadata_json FROM iceberg_tables
                 WHERE tenant_uuid = $1 AND warehouse_uuid = $2 AND namespace = $3 AND table_name = $4",
                &[&t, &w, &namespace, &table_name],
            )
            .await
            .map_err(|e| LakeError::Storage(format!("pg load table: {e}")))?
            .ok_or_else(|| {
                LakeError::NotFound(format!("table {namespace}.{table_name} not found"))
            })?;
        let raw: String = row.get(0);
        serde_json::from_str(&raw)
            .map_err(|e| LakeError::Internal(format!("deserialize metadata: {e}")))
    }

    async fn commit_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        commit: &CommitTableRequest,
    ) -> Result<IcebergTableMetadata> {
        let mut meta = self
            .load_table(tenant_uuid, warehouse_uuid, namespace, table_name)
            .await?;
        if meta.metadata_version != commit.expected_metadata_version
            || meta.current_snapshot_id != commit.expected_snapshot_id
        {
            return Err(LakeError::CommitConflict(format!(
                "expected version={} snapshot={:?}, actual version={} snapshot={:?}",
                commit.expected_metadata_version,
                commit.expected_snapshot_id,
                meta.metadata_version,
                meta.current_snapshot_id
            )));
        }
        let new_version = meta.metadata_version + 1;
        let new_snap_id = commit.new_snapshot.snapshot_id;
        meta.metadata_version = new_version;
        meta.current_snapshot_id = Some(new_snap_id);
        meta.snapshots.push(commit.new_snapshot.clone());

        let updated_json = serde_json::to_string(&meta)
            .map_err(|e| LakeError::Internal(format!("serialize metadata: {e}")))?;
        let t = tenant_uuid.to_string();
        let w = warehouse_uuid.to_string();
        let rows = self
            .client
            .execute(
                "UPDATE iceberg_tables
                 SET metadata_version = $1, current_snapshot_id = $2, metadata_json = $3
                 WHERE tenant_uuid = $4 AND warehouse_uuid = $5 AND namespace = $6 AND table_name = $7
                   AND metadata_version = $8",
                &[
                    &new_version,
                    &new_snap_id,
                    &updated_json,
                    &t,
                    &w,
                    &namespace,
                    &table_name,
                    &commit.expected_metadata_version,
                ],
            )
            .await
            .map_err(|e| LakeError::Storage(format!("pg commit update: {e}")))?;
        if rows != 1 {
            return Err(LakeError::CommitConflict(
                "concurrent modification detected during CommitTable".to_string(),
            ));
        }
        Ok(meta)
    }

    async fn expire_snapshots(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        retain_last: usize,
        max_snapshot_age_ms: u64,
    ) -> Result<(IcebergTableMetadata, Vec<IcebergSnapshot>)> {
        let mut meta = self
            .load_table(tenant_uuid, warehouse_uuid, namespace, table_name)
            .await?;
        let expected_version = meta.metadata_version;
        let expired = prune_expired_snapshots(&mut meta, retain_last, max_snapshot_age_ms);
        if expired.is_empty() {
            return Ok((meta, expired));
        }
        let new_version = expected_version + 1;
        meta.metadata_version = new_version;
        let updated_json = serde_json::to_string(&meta)
            .map_err(|e| LakeError::Internal(format!("serialize metadata: {e}")))?;
        let t = tenant_uuid.to_string();
        let w = warehouse_uuid.to_string();
        let rows = self
            .client
            .execute(
                "UPDATE iceberg_tables
                 SET metadata_version = $1, current_snapshot_id = $2, metadata_json = $3
                 WHERE tenant_uuid = $4 AND warehouse_uuid = $5 AND namespace = $6 AND table_name = $7
                   AND metadata_version = $8",
                &[
                    &new_version,
                    &meta.current_snapshot_id,
                    &updated_json,
                    &t,
                    &w,
                    &namespace,
                    &table_name,
                    &expected_version,
                ],
            )
            .await
            .map_err(|e| LakeError::Storage(format!("pg expire update: {e}")))?;
        if rows != 1 {
            return Err(LakeError::CommitConflict(
                "concurrent modification detected during expire_snapshots".to_string(),
            ));
        }
        Ok((meta, expired))
    }
}

fn prune_expired_snapshots(
    meta: &mut IcebergTableMetadata,
    retain_last: usize,
    max_snapshot_age_ms: u64,
) -> Vec<IcebergSnapshot> {
    let keep_count = retain_last.max(1);
    if meta.snapshots.len() <= keep_count {
        return Vec::new();
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let keep_from = meta.snapshots.len().saturating_sub(keep_count);
    let mut kept = Vec::with_capacity(meta.snapshots.len());
    let mut expired = Vec::new();
    for (idx, snap) in meta.snapshots.drain(..).enumerate() {
        let is_current = meta.current_snapshot_id == Some(snap.snapshot_id);
        let snap_ts = u64::try_from(snap.timestamp_ms).unwrap_or(0);
        let age_ms = now_ms.saturating_sub(snap_ts);
        if idx >= keep_from || is_current || age_ms < max_snapshot_age_ms {
            kept.push(snap);
        } else {
            expired.push(snap);
        }
    }
    meta.snapshots = kept;
    expired
}

/// Persistent Iceberg REST OpenAPI v1 catalog backed by [`CatalogSqlStore`].
#[derive(Clone)]
pub struct PostgresIcebergCatalog {
    store: Arc<dyn CatalogSqlStore>,
    s3_endpoint: String,
}

impl PostgresIcebergCatalog {
    /// Creates a new catalog instance with the given SQL backend and HTTPS S3 endpoint.
    pub fn new(store: Arc<dyn CatalogSqlStore>, s3_endpoint: impl Into<String>) -> Result<Self> {
        let s3_endpoint = s3_endpoint.into();
        if !s3_endpoint.starts_with("https://") {
            return Err(LakeError::InvalidArgument(format!(
                "s3_endpoint {s3_endpoint:?} must use https:// (PQ-TLS required)"
            )));
        }
        Ok(Self { store, s3_endpoint })
    }

    /// Computes the canonical tenant warehouse S3 root prefix:
    /// `s3://nest-lake-{tenant_uuid}/{warehouse_uuid}`.
    pub fn warehouse_prefix(tenant_uuid: Uuid, warehouse_uuid: Uuid) -> String {
        format!("s3://nest-lake-{tenant_uuid}/{warehouse_uuid}")
    }

    /// Mints short-lived vended S3 credentials scoped strictly to
    /// `s3://nest-lake-{tenant_uuid}/{warehouse_uuid}/*` pointing to `nest-objects` HTTPS `:9000`.
    pub fn vend_s3_credentials(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
    ) -> VendedS3Credentials {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let scope_prefix = format!("{}/*", Self::warehouse_prefix(tenant_uuid, warehouse_uuid));
        let token_id = Uuid::now_v7();
        VendedS3Credentials {
            access_key_id: format!("NESTSTS{}", &token_id.simple().to_string()[..16]),
            secret_access_key: format!("nest-vended-sk-{}", Uuid::new_v4().simple()),
            session_token: format!("nest-sts-v1.{tenant_uuid}.{warehouse_uuid}.{token_id}"),
            expires_at_unix_ms: now_ms.saturating_add(VENDED_CREDENTIAL_TTL_SECS * 1000),
            scope_prefix,
            s3_endpoint: self.s3_endpoint.clone(),
        }
    }

    /// Creates a namespace in `(tenant_uuid, warehouse_uuid)`.
    pub async fn create_namespace(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        req: CreateNamespaceRequest,
    ) -> Result<NamespaceResponse> {
        let ns = normalize_namespace(&req.namespace)?;
        self.store
            .create_namespace(tenant_uuid, warehouse_uuid, &ns, &req.properties)
            .await?;
        Ok(NamespaceResponse {
            namespace: req.namespace,
            properties: req.properties,
        })
    }

    /// Lists all namespaces in `(tenant_uuid, warehouse_uuid)`.
    pub async fn list_namespaces(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
    ) -> Result<ListNamespacesResponse> {
        let names = self
            .store
            .list_namespaces(tenant_uuid, warehouse_uuid)
            .await?;
        Ok(ListNamespacesResponse {
            namespaces: names
                .into_iter()
                .map(|n| n.split('.').map(str::to_string).collect())
                .collect(),
        })
    }

    /// Creates an Iceberg table inside `namespace` with location strictly under
    /// `s3://nest-lake-{tenant_uuid}/{warehouse_uuid}/`.
    pub async fn create_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        req: CreateTableRequest,
    ) -> Result<LoadTableResponse> {
        validate_identifier(namespace, "namespace")?;
        validate_identifier(&req.name, "table name")?;
        let warehouse_root = Self::warehouse_prefix(tenant_uuid, warehouse_uuid);
        let location = match req.location {
            Some(loc) => {
                let required_prefix = format!("{warehouse_root}/");
                if !loc.starts_with(&required_prefix) {
                    return Err(LakeError::SandboxDenied(format!(
                        "table location {loc:?} escapes tenant warehouse {required_prefix:?}"
                    )));
                }
                loc
            }
            None => format!("{warehouse_root}/{namespace}/{}", req.name),
        };
        let metadata = IcebergTableMetadata {
            table_uuid: Uuid::now_v7(),
            tenant_uuid,
            warehouse_uuid,
            namespace: namespace.to_string(),
            table_name: req.name,
            location,
            metadata_version: 1,
            schema: req.schema,
            current_snapshot_id: None,
            snapshots: Vec::new(),
        };
        self.store.create_table(&metadata).await?;
        Ok(self.build_load_response(metadata))
    }

    /// Lists all tables inside `namespace`.
    pub async fn list_tables(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
    ) -> Result<ListTablesResponse> {
        let tables = self
            .store
            .list_tables(tenant_uuid, warehouse_uuid, namespace)
            .await?;
        let ns_parts: Vec<String> = namespace.split('.').map(str::to_string).collect();
        Ok(ListTablesResponse {
            identifiers: tables
                .into_iter()
                .map(|name| TableIdentifier {
                    namespace: ns_parts.clone(),
                    name,
                })
                .collect(),
        })
    }

    /// Loads table metadata and vends scoped S3 credentials.
    pub async fn load_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
    ) -> Result<LoadTableResponse> {
        let meta = self
            .store
            .load_table(tenant_uuid, warehouse_uuid, namespace, table_name)
            .await?;
        Ok(self.build_load_response(meta))
    }

    /// Atomically commits a new snapshot via optimistic concurrency.
    pub async fn commit_table(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        commit: CommitTableRequest,
    ) -> Result<LoadTableResponse> {
        let warehouse_root = format!("{}/", Self::warehouse_prefix(tenant_uuid, warehouse_uuid));
        if !commit
            .new_snapshot
            .manifest_list
            .starts_with(&warehouse_root)
        {
            return Err(LakeError::SandboxDenied(format!(
                "manifest_list {:?} escapes tenant warehouse {warehouse_root:?}",
                commit.new_snapshot.manifest_list
            )));
        }
        let meta = self
            .store
            .commit_table(tenant_uuid, warehouse_uuid, namespace, table_name, &commit)
            .await?;
        Ok(self.build_load_response(meta))
    }

    /// Expires historical snapshots older than `max_snapshot_age_ms` while retaining
    /// at least `retain_last` most recent snapshots. Returns the updated table response
    /// and the list of expired snapshots for orphan Parquet cleanup.
    pub async fn expire_snapshots(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
        retain_last: usize,
        max_snapshot_age_ms: u64,
    ) -> Result<(LoadTableResponse, Vec<IcebergSnapshot>)> {
        let (meta, expired) = self
            .store
            .expire_snapshots(
                tenant_uuid,
                warehouse_uuid,
                namespace,
                table_name,
                retain_last,
                max_snapshot_age_ms,
            )
            .await?;
        Ok((self.build_load_response(meta), expired))
    }

    /// Estimates scan bytes for a table by inspecting its current active snapshot's
    /// manifest byte totals (returns `0` if the table has no snapshots yet).
    pub async fn estimate_table_scan_bytes(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        namespace: &str,
        table_name: &str,
    ) -> Result<u64> {
        let meta = self
            .store
            .load_table(tenant_uuid, warehouse_uuid, namespace, table_name)
            .await?;
        let Some(current_id) = meta.current_snapshot_id else {
            return Ok(0);
        };
        let bytes = meta
            .snapshots
            .iter()
            .rev()
            .find(|s| s.snapshot_id == current_id)
            .map(|s| s.total_data_bytes)
            .unwrap_or(0);
        Ok(bytes)
    }

    fn build_load_response(&self, metadata: IcebergTableMetadata) -> LoadTableResponse {
        let creds = self.vend_s3_credentials(metadata.tenant_uuid, metadata.warehouse_uuid);
        let metadata_location = format!(
            "{}/metadata/v{}.metadata.json",
            metadata.location, metadata.metadata_version
        );
        let config = BTreeMap::from([
            ("s3.endpoint".to_string(), creds.s3_endpoint.clone()),
            ("s3.path-style-access".to_string(), "true".to_string()),
            ("s3.access-key-id".to_string(), creds.access_key_id.clone()),
            (
                "s3.secret-access-key".to_string(),
                creds.secret_access_key.clone(),
            ),
            ("s3.session-token".to_string(), creds.session_token.clone()),
            ("s3.scope".to_string(), creds.scope_prefix.clone()),
        ]);
        LoadTableResponse {
            metadata_location,
            metadata,
            config,
            vended_credentials: creds,
        }
    }

    /// Builds an Axum `Router` exposing Iceberg REST OpenAPI v1 routes:
    /// `/v1/config`, `/v1/{prefix}/namespaces`, `/v1/{prefix}/namespaces/{ns}/tables`,
    /// and `/v1/{prefix}/namespaces/{ns}/tables/{table}` (`GET` load, `POST` `CommitTable`).
    /// The `{prefix}` path parameter encodes `{tenant_uuid}_{warehouse_uuid}`.
    pub fn into_rest_router(self) -> Router {
        Router::new()
            .route("/v1/config", get(handle_config))
            .route(
                "/v1/{prefix}/namespaces",
                get(handle_list_namespaces).post(handle_create_namespace),
            )
            .route(
                "/v1/{prefix}/namespaces/{ns}/tables",
                get(handle_list_tables).post(handle_create_table),
            )
            .route(
                "/v1/{prefix}/namespaces/{ns}/tables/{table}",
                get(handle_load_table).post(handle_commit_table),
            )
            .with_state(self)
    }
}

fn parse_prefix(prefix: &str) -> Result<(Uuid, Uuid)> {
    let (t_str, w_str) = prefix.split_once('_').ok_or_else(|| {
        LakeError::InvalidArgument(format!(
            "catalog prefix {prefix:?} must be formatted as <tenant_uuid>_<warehouse_uuid>"
        ))
    })?;
    let tenant = Uuid::parse_str(t_str)
        .map_err(|e| LakeError::InvalidArgument(format!("invalid tenant uuid: {e}")))?;
    let warehouse = Uuid::parse_str(w_str)
        .map_err(|e| LakeError::InvalidArgument(format!("invalid warehouse uuid: {e}")))?;
    Ok((tenant, warehouse))
}

fn normalize_namespace(parts: &[String]) -> Result<String> {
    if parts.is_empty() {
        return Err(LakeError::InvalidArgument(
            "namespace must not be empty".to_string(),
        ));
    }
    for part in parts {
        validate_identifier(part, "namespace segment")?;
    }
    Ok(parts.join("."))
}

fn validate_identifier(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return Err(LakeError::InvalidArgument(format!(
            "invalid {label} {value:?}"
        )));
    }
    Ok(())
}

fn err_response(err: LakeError) -> Response {
    let status = err.http_status();
    let body = serde_json::json!({
        "error": {
            "message": err.to_string(),
            "type": format!("{status}"),
            "code": status.as_u16()
        }
    });
    (status, Json(body)).into_response()
}

async fn handle_config(State(cat): State<PostgresIcebergCatalog>) -> Json<CatalogConfigResponse> {
    Json(CatalogConfigResponse {
        defaults: BTreeMap::from([("s3.endpoint".to_string(), cat.s3_endpoint)]),
        overrides: BTreeMap::from([
            ("vended-credentials-enabled".to_string(), "true".to_string()),
            ("s3.path-style-access".to_string(), "true".to_string()),
        ]),
    })
}

async fn handle_list_namespaces(
    State(cat): State<PostgresIcebergCatalog>,
    AxumPath(prefix): AxumPath<String>,
) -> Response {
    let (tenant, warehouse) = match parse_prefix(&prefix) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match cat.list_namespaces(tenant, warehouse).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_create_namespace(
    State(cat): State<PostgresIcebergCatalog>,
    AxumPath(prefix): AxumPath<String>,
    Json(req): Json<CreateNamespaceRequest>,
) -> Response {
    let (tenant, warehouse) = match parse_prefix(&prefix) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match cat.create_namespace(tenant, warehouse, req).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_list_tables(
    State(cat): State<PostgresIcebergCatalog>,
    AxumPath((prefix, ns)): AxumPath<(String, String)>,
) -> Response {
    let (tenant, warehouse) = match parse_prefix(&prefix) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match cat.list_tables(tenant, warehouse, &ns).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_create_table(
    State(cat): State<PostgresIcebergCatalog>,
    AxumPath((prefix, ns)): AxumPath<(String, String)>,
    Json(req): Json<CreateTableRequest>,
) -> Response {
    let (tenant, warehouse) = match parse_prefix(&prefix) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match cat.create_table(tenant, warehouse, &ns, req).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_load_table(
    State(cat): State<PostgresIcebergCatalog>,
    AxumPath((prefix, ns, table)): AxumPath<(String, String, String)>,
) -> Response {
    let (tenant, warehouse) = match parse_prefix(&prefix) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match cat.load_table(tenant, warehouse, &ns, &table).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => err_response(e),
    }
}

async fn handle_commit_table(
    State(cat): State<PostgresIcebergCatalog>,
    AxumPath((prefix, ns, table)): AxumPath<(String, String, String)>,
    Json(req): Json<CommitTableRequest>,
) -> Response {
    let (tenant, warehouse) = match parse_prefix(&prefix) {
        Ok(v) => v,
        Err(e) => return err_response(e),
    };
    match cat.commit_table(tenant, warehouse, &ns, &table, req).await {
        Ok(resp) => (StatusCode::OK, Json(resp)).into_response(),
        Err(e) => err_response(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http::Request;
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn validates_endpoints_prefixes_and_sandbox_escapes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            Arc::new(SqliteCatalogStore::open(dir.path().join("cat.sqlite")).expect("open"));
        assert!(PostgresIcebergCatalog::new(store.clone(), "http://insecure:9000").is_err());

        let cat = PostgresIcebergCatalog::new(store, DEFAULT_S3_ENDPOINT).expect("cat");
        let tenant = Uuid::now_v7();
        let other = Uuid::now_v7();
        let wh = Uuid::now_v7();

        // Empty or invalid namespace/table rejected.
        assert!(cat
            .create_namespace(
                tenant,
                wh,
                CreateNamespaceRequest {
                    namespace: vec![],
                    properties: BTreeMap::new()
                }
            )
            .await
            .is_err());
        assert!(cat
            .create_namespace(
                tenant,
                wh,
                CreateNamespaceRequest {
                    namespace: vec!["bad/ns".into()],
                    properties: BTreeMap::new()
                }
            )
            .await
            .is_err());

        cat.create_namespace(
            tenant,
            wh,
            CreateNamespaceRequest {
                namespace: vec!["ns1".into()],
                properties: BTreeMap::new(),
            },
        )
        .await
        .expect("create ns1");
        // Duplicate namespace -> AlreadyExists.
        assert!(matches!(
            cat.create_namespace(
                tenant,
                wh,
                CreateNamespaceRequest {
                    namespace: vec!["ns1".into()],
                    properties: BTreeMap::new(),
                }
            )
            .await,
            Err(LakeError::AlreadyExists(_))
        ));

        let schema = IcebergSchema {
            schema_id: 1,
            fields: vec![],
        };
        // Table in missing namespace -> NotFound.
        assert!(matches!(
            cat.create_table(
                tenant,
                wh,
                "missing",
                CreateTableRequest {
                    name: "t".into(),
                    schema: schema.clone(),
                    location: None,
                }
            )
            .await,
            Err(LakeError::NotFound(_))
        ));
        // Escaping location -> SandboxDenied.
        assert!(matches!(
            cat.create_table(
                tenant,
                wh,
                "ns1",
                CreateTableRequest {
                    name: "t".into(),
                    schema: schema.clone(),
                    location: Some(format!("s3://nest-lake-{other}/{wh}/ns1/t")),
                }
            )
            .await,
            Err(LakeError::SandboxDenied(_))
        ));

        cat.create_table(
            tenant,
            wh,
            "ns1",
            CreateTableRequest {
                name: "t1".into(),
                schema: schema.clone(),
                location: None,
            },
        )
        .await
        .expect("create t1");
        assert_eq!(
            cat.estimate_table_scan_bytes(tenant, wh, "ns1", "t1")
                .await
                .expect("zero bytes"),
            0
        );
        // Duplicate table -> AlreadyExists.
        assert!(matches!(
            cat.create_table(
                tenant,
                wh,
                "ns1",
                CreateTableRequest {
                    name: "t1".into(),
                    schema,
                    location: None,
                }
            )
            .await,
            Err(LakeError::AlreadyExists(_))
        ));
        // Escaping manifest_list -> SandboxDenied.
        assert!(matches!(
            cat.commit_table(
                tenant,
                wh,
                "ns1",
                "t1",
                CommitTableRequest {
                    expected_snapshot_id: None,
                    expected_metadata_version: 1,
                    new_snapshot: IcebergSnapshot {
                        snapshot_id: 1,
                        parent_snapshot_id: None,
                        timestamp_ms: 1,
                        manifest_list: format!("s3://nest-lake-{other}/{wh}/bad.avro"),
                        total_data_bytes: 1,
                        total_data_files: 1,
                        summary: BTreeMap::new(),
                    },
                }
            )
            .await,
            Err(LakeError::SandboxDenied(_))
        ));

        // expire_snapshots no-op when table has <= retain_last snapshots, and NotFound for missing table.
        let (_, expired_none) = cat
            .expire_snapshots(tenant, wh, "ns1", "t1", 1, 0)
            .await
            .expect("expire noop");
        assert!(expired_none.is_empty());
        assert!(matches!(
            cat.expire_snapshots(tenant, wh, "ns1", "missing", 1, 0)
                .await,
            Err(LakeError::NotFound(_))
        ));

        // Bad REST prefixes and error paths across all Iceberg REST handlers.
        let app = cat.into_rest_router();
        for bad_uri in [
            "/v1/not-a-valid-prefix/namespaces",
            "/v1/not-a-valid-prefix/namespaces/ns1/tables",
            "/v1/not-a-valid-prefix/namespaces/ns1/tables/t1",
        ] {
            let resp = app
                .clone()
                .oneshot(Request::get(bad_uri).body(Body::empty()).expect("req"))
                .await
                .expect("resp");
            assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        }

        // POST error paths (bad prefix + missing table).
        let create_ns_bad = app
            .clone()
            .oneshot(
                Request::post("/v1/badprefix/namespaces")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"namespace":["x"]}"#))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(create_ns_bad.status(), StatusCode::BAD_REQUEST);

        let create_tbl_bad = app
            .clone()
            .oneshot(
                Request::post("/v1/badprefix/namespaces/ns1/tables")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"name":"t","schema":{"schema_id":0,"fields":[]}}"#,
                    ))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(create_tbl_bad.status(), StatusCode::BAD_REQUEST);

        let commit_bad = app
            .clone()
            .oneshot(
                Request::post("/v1/badprefix/namespaces/ns1/tables/t1")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"expected_snapshot_id":null,"expected_metadata_version":1,"new_snapshot":{"snapshot_id":1,"timestamp_ms":1,"manifest_list":"s3://x","total_data_bytes":0,"total_data_files":0}}"#,
                    ))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(commit_bad.status(), StatusCode::BAD_REQUEST);

        let missing_tbl = app
            .clone()
            .oneshot(
                Request::get(format!("/v1/{tenant}_{wh}/namespaces/ns1/tables/nope"))
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(missing_tbl.status(), StatusCode::NOT_FOUND);
    }
}

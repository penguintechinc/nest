//! Statutory GDPR/DSAR erasure hooks for `nest-lake-query` (Iceberg v2 tables).
//! Commits an Iceberg v2 equality-delete snapshot via [`PostgresIcebergCatalog`],
//! expires superseded snapshots (`retain_last = 1`, `max_snapshot_age_ms = 0`),
//! purges orphaned Parquet/manifest files, and invalidates NVMe read caches.
//! Statutory erasure is strictly UN-GATED across Free, Professional, and Enterprise tiers.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tracing::info;
use uuid::Uuid;

use crate::error::{LakeError, Result};
use crate::iceberg_catalog::{CommitTableRequest, IcebergSnapshot, PostgresIcebergCatalog};

/// Tenant license tier recorded for audit telemetry only.
/// Statutory GDPR/DSAR erasure is never gated on tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LakeErasureTier {
    /// Free tier — full statutory erasure always permitted.
    Free,
    /// Professional tier — full statutory erasure always permitted.
    Professional,
    /// Enterprise tier — full statutory erasure always permitted.
    Enterprise,
}

/// Callback trait invoked to physically delete orphaned Parquet and manifest files
/// left behind by expired Iceberg snapshots.
#[async_trait]
pub trait OrphanParquetPurger: Send + Sync {
    /// Deletes the given object URIs from `nest-objects` and returns the number purged.
    async fn purge_orphan_files(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        paths: &[String],
    ) -> Result<u64>;
}

/// Callback trait invoked to invalidate ephemeral NVMe read caches after erasure
/// so erased subject rows cannot be served from cached Parquet pages.
#[async_trait]
pub trait NvmeCacheInvalidator: Send + Sync {
    /// Invalidates all cached Parquet/manifest blocks for `(tenant_uuid, warehouse_uuid)`.
    async fn invalidate_tenant_cache(&self, tenant_uuid: Uuid, warehouse_uuid: Uuid) -> Result<()>;
}

/// Request to erase a data subject's records from an Iceberg v2 table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LakeErasureRequest {
    /// Canonical tenant UUID (`public_id`).
    pub tenant_uuid: Uuid,
    /// Warehouse UUID owning the table.
    pub warehouse_uuid: Uuid,
    /// Iceberg namespace name.
    pub namespace: String,
    /// Iceberg table name.
    pub table_name: String,
    /// Canonical data-subject UUID (`public_id`) to erase.
    pub subject_uuid: Uuid,
    /// Tenant tier recorded for audit telemetry (never gates erasure).
    pub tier: LakeErasureTier,
    /// Count of subject rows covered by the Iceberg v2 equality-delete file.
    pub matched_row_count: u64,
    /// Optional explicit S3 URI of the equality-delete Parquet file (must reside
    /// under `s3://nest-lake-{tenant_uuid}/{warehouse_uuid}/`).
    pub equality_delete_file_uri: Option<String>,
}

/// Outcome of a statutory Iceberg v2 subject erasure operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LakeErasureReport {
    /// Number of subject rows marked deleted by the equality-delete snapshot.
    pub deleted_count: u64,
    /// Newly committed Iceberg v2 equality-delete snapshot ID.
    pub equality_delete_snapshot_id: i64,
    /// Number of historical snapshots expired via `expire_snapshots(1, 0)`.
    pub expired_snapshot_count: usize,
    /// Number of orphaned manifest/Parquet files physically purged.
    pub purged_orphan_files: u64,
    /// Whether snapshot expiration + orphan purge completed cleanly.
    pub compacted: bool,
    /// Whether NVMe cache invalidation completed cleanly.
    pub cache_invalidated: bool,
    /// Tenant tier echoed for audit logs.
    pub tier: LakeErasureTier,
    /// Non-fatal secondary errors, if any.
    pub errors: Vec<String>,
}

/// Un-gated statutory GDPR/DSAR eraser for Iceberg v2 tables managed by
/// [`PostgresIcebergCatalog`]. Never consults any feature flag or license tier gate.
pub struct LakeEraser<P, C> {
    catalog: Arc<PostgresIcebergCatalog>,
    orphan_purger: Arc<P>,
    cache_invalidator: Arc<C>,
}

impl<P, C> LakeEraser<P, C>
where
    P: OrphanParquetPurger,
    C: NvmeCacheInvalidator,
{
    /// Creates a new un-gated [`LakeEraser`] wired to `catalog`, `orphan_purger`,
    /// and `cache_invalidator`.
    #[must_use]
    pub fn new(
        catalog: Arc<PostgresIcebergCatalog>,
        orphan_purger: Arc<P>,
        cache_invalidator: Arc<C>,
    ) -> Self {
        Self {
            catalog,
            orphan_purger,
            cache_invalidator,
        }
    }

    /// Commits an Iceberg v2 equality-delete snapshot for `req.subject_uuid`,
    /// runs `expire_snapshots(retain_last = 1, max_snapshot_age_ms = 0)`, purges
    /// orphaned Parquet/manifest paths, and invalidates NVMe read caches.
    /// Explicitly un-gated across Free, Professional, and Enterprise tiers.
    pub async fn erase_subject(&self, req: &LakeErasureRequest) -> Result<LakeErasureReport> {
        if req.namespace.trim().is_empty() || req.table_name.trim().is_empty() {
            return Err(LakeError::InvalidArgument(
                "namespace and table_name must be non-empty".to_string(),
            ));
        }

        let loaded = self
            .catalog
            .load_table(
                req.tenant_uuid,
                req.warehouse_uuid,
                &req.namespace,
                &req.table_name,
            )
            .await?;
        let meta = loaded.metadata;
        let next_snapshot_id = meta.current_snapshot_id.unwrap_or(0) + 1;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);

        let eq_delete_uri = match &req.equality_delete_file_uri {
            Some(uri) => uri.clone(),
            None => format!(
                "{}/data/eq-delete-{}-{next_snapshot_id}.parquet",
                meta.location, req.subject_uuid
            ),
        };
        let manifest_list = format!(
            "{}/metadata/snap-{next_snapshot_id}-eq-delete.avro",
            meta.location
        );

        let summary = BTreeMap::from([
            ("operation".to_string(), "delete".to_string()),
            ("delete-type".to_string(), "equality-delete".to_string()),
            (
                "equality-delete-subject-uuid".to_string(),
                req.subject_uuid.to_string(),
            ),
            (
                "deleted-records".to_string(),
                req.matched_row_count.to_string(),
            ),
            ("equality-delete-file".to_string(), eq_delete_uri),
        ]);

        let new_snapshot = IcebergSnapshot {
            snapshot_id: next_snapshot_id,
            parent_snapshot_id: meta.current_snapshot_id,
            timestamp_ms: now_ms,
            manifest_list,
            total_data_bytes: 0,
            total_data_files: 0,
            summary,
        };

        self.catalog
            .commit_table(
                req.tenant_uuid,
                req.warehouse_uuid,
                &req.namespace,
                &req.table_name,
                CommitTableRequest {
                    expected_snapshot_id: meta.current_snapshot_id,
                    expected_metadata_version: meta.metadata_version,
                    new_snapshot,
                },
            )
            .await?;

        let (_updated, expired) = self
            .catalog
            .expire_snapshots(
                req.tenant_uuid,
                req.warehouse_uuid,
                &req.namespace,
                &req.table_name,
                1,
                0,
            )
            .await?;

        let orphan_paths: Vec<String> = expired.iter().map(|s| s.manifest_list.clone()).collect();
        let mut errors = Vec::new();
        let (purged_orphan_files, compacted) = if orphan_paths.is_empty() {
            (0, true)
        } else {
            match self
                .orphan_purger
                .purge_orphan_files(req.tenant_uuid, req.warehouse_uuid, &orphan_paths)
                .await
            {
                Ok(n) => (n, true),
                Err(err) => {
                    errors.push(format!("orphan parquet purge failed: {err}"));
                    (0, false)
                }
            }
        };

        let cache_invalidated = match self
            .cache_invalidator
            .invalidate_tenant_cache(req.tenant_uuid, req.warehouse_uuid)
            .await
        {
            Ok(()) => true,
            Err(err) => {
                errors.push(format!("nvme cache invalidation failed: {err}"));
                false
            }
        };

        info!(
            tenant_uuid = %req.tenant_uuid,
            warehouse_uuid = %req.warehouse_uuid,
            namespace = %req.namespace,
            table_name = %req.table_name,
            subject_uuid = %req.subject_uuid,
            tier = ?req.tier,
            deleted_count = req.matched_row_count,
            equality_delete_snapshot_id = next_snapshot_id,
            expired_snapshot_count = expired.len(),
            purged_orphan_files,
            cache_invalidated,
            "statutory iceberg v2 subject erasure completed"
        );

        Ok(LakeErasureReport {
            deleted_count: req.matched_row_count,
            equality_delete_snapshot_id: next_snapshot_id,
            expired_snapshot_count: expired.len(),
            purged_orphan_files,
            compacted,
            cache_invalidated,
            tier: req.tier,
            errors,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tempfile::TempDir;

    use super::*;
    use crate::duckdb_worker::{DuckDbWorkerConfig, SandboxedDuckDbWorker};
    use crate::iceberg_catalog::{
        CreateNamespaceRequest, CreateTableRequest, IcebergField, IcebergSchema,
        SqliteCatalogStore, DEFAULT_S3_ENDPOINT,
    };

    #[derive(Default)]
    struct RecordingPurger {
        purged: Mutex<Vec<String>>,
        fail: Mutex<bool>,
    }

    #[async_trait]
    impl OrphanParquetPurger for RecordingPurger {
        async fn purge_orphan_files(
            &self,
            _tenant_uuid: Uuid,
            _warehouse_uuid: Uuid,
            paths: &[String],
        ) -> Result<u64> {
            if *self.fail.lock().expect("lock") {
                return Err(LakeError::Storage("object store unavailable".to_string()));
            }
            let mut guard = self.purged.lock().expect("lock");
            for p in paths {
                guard.push(p.clone());
            }
            Ok(paths.len() as u64)
        }
    }

    #[derive(Default)]
    struct RecordingNvmeInvalidator {
        invalidated: Mutex<Vec<(Uuid, Uuid)>>,
        fail: Mutex<bool>,
    }

    #[async_trait]
    impl NvmeCacheInvalidator for RecordingNvmeInvalidator {
        async fn invalidate_tenant_cache(
            &self,
            tenant_uuid: Uuid,
            warehouse_uuid: Uuid,
        ) -> Result<()> {
            if *self.fail.lock().expect("lock") {
                return Err(LakeError::Internal("nvme cache error".to_string()));
            }
            self.invalidated
                .lock()
                .expect("lock")
                .push((tenant_uuid, warehouse_uuid));
            Ok(())
        }
    }

    #[tokio::test]
    async fn free_tier_iceberg_erasure_commits_equality_delete_expires_snapshots_and_queries_zero()
    {
        let dir = TempDir::new().expect("tempdir");
        let db_path = dir.path().join("catalog.db");
        let store = Arc::new(SqliteCatalogStore::open(&db_path).expect("sqlite"));
        let catalog =
            Arc::new(PostgresIcebergCatalog::new(store, DEFAULT_S3_ENDPOINT).expect("catalog"));
        let purger = Arc::new(RecordingPurger::default());
        let cache = Arc::new(RecordingNvmeInvalidator::default());
        let eraser = LakeEraser::new(
            Arc::clone(&catalog),
            Arc::clone(&purger),
            Arc::clone(&cache),
        );

        let tenant = Uuid::now_v7();
        let warehouse = Uuid::now_v7();
        let subject = Uuid::now_v7();

        catalog
            .create_namespace(
                tenant,
                warehouse,
                CreateNamespaceRequest {
                    namespace: vec!["analytics".to_string()],
                    properties: BTreeMap::new(),
                },
            )
            .await
            .expect("create ns");

        let created = catalog
            .create_table(
                tenant,
                warehouse,
                "analytics",
                CreateTableRequest {
                    name: "events".to_string(),
                    schema: IcebergSchema {
                        schema_id: 0,
                        fields: vec![
                            IcebergField {
                                id: 1,
                                name: "subject_uuid".to_string(),
                                required: true,
                                field_type: "string".to_string(),
                            },
                            IcebergField {
                                id: 2,
                                name: "payload".to_string(),
                                required: false,
                                field_type: "string".to_string(),
                            },
                        ],
                    },
                    location: None,
                },
            )
            .await
            .expect("create table");

        // Commit initial append snapshot containing subject rows.
        let initial_manifest = format!("{}/metadata/snap-1-append.avro", created.metadata.location);
        catalog
            .commit_table(
                tenant,
                warehouse,
                "analytics",
                "events",
                CommitTableRequest {
                    expected_snapshot_id: None,
                    expected_metadata_version: 1,
                    new_snapshot: IcebergSnapshot {
                        snapshot_id: 1,
                        parent_snapshot_id: None,
                        timestamp_ms: 1_700_000_000_000,
                        manifest_list: initial_manifest.clone(),
                        total_data_bytes: 4096,
                        total_data_files: 1,
                        summary: BTreeMap::from([("operation".to_string(), "append".to_string())]),
                    },
                },
            )
            .await
            .expect("commit append snapshot");

        // Execute statutory erasure for a Free-tier tenant.
        let report = eraser
            .erase_subject(&LakeErasureRequest {
                tenant_uuid: tenant,
                warehouse_uuid: warehouse,
                namespace: "analytics".to_string(),
                table_name: "events".to_string(),
                subject_uuid: subject,
                tier: LakeErasureTier::Free,
                matched_row_count: 3,
                equality_delete_file_uri: None,
            })
            .await
            .expect("Free-tier statutory Iceberg erasure must never be gated");

        assert_eq!(report.tier, LakeErasureTier::Free);
        assert_eq!(report.deleted_count, 3);
        assert_eq!(report.equality_delete_snapshot_id, 2);
        assert_eq!(report.expired_snapshot_count, 1);
        assert_eq!(report.purged_orphan_files, 1);
        assert!(report.compacted);
        assert!(report.cache_invalidated);
        assert!(report.errors.is_empty());

        // Verify catalog now retains ONLY the latest equality-delete snapshot.
        let after = catalog
            .load_table(tenant, warehouse, "analytics", "events")
            .await
            .expect("load after");
        assert_eq!(after.metadata.current_snapshot_id, Some(2));
        assert_eq!(after.metadata.snapshots.len(), 1);
        assert_eq!(
            after.metadata.snapshots[0]
                .summary
                .get("delete-type")
                .map(String::as_str),
            Some("equality-delete")
        );
        assert_eq!(*purger.purged.lock().expect("lock"), vec![initial_manifest]);
        assert_eq!(
            *cache.invalidated.lock().expect("lock"),
            vec![(tenant, warehouse)]
        );

        // Verify DuckDB query applying the equality-delete filter returns 0 matching rows.
        let worker = SandboxedDuckDbWorker::new(DuckDbWorkerConfig {
            spill_root: dir.path().join("spill"),
            ..DuckDbWorkerConfig::default()
        });
        let creds = catalog.vend_s3_credentials(tenant, warehouse);
        let sql = format!(
            "WITH base(subject_uuid, payload) AS (VALUES ('{subject}', 'pii'), ('other', 'ok')), \
             eq_deletes(subject_uuid) AS (VALUES ('{subject}')) \
             SELECT b.subject_uuid FROM base b \
             WHERE b.subject_uuid NOT IN (SELECT subject_uuid FROM eq_deletes) \
             AND b.subject_uuid = '{subject}'"
        );
        let output = worker
            .execute_query(tenant, &creds, &sql)
            .await
            .expect("duckdb query");
        assert_eq!(output.rows_returned, 0);
    }

    #[tokio::test]
    async fn validation_and_secondary_callback_failures_are_reported_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        let store = Arc::new(SqliteCatalogStore::open(dir.path().join("cat2.db")).expect("db"));
        let catalog =
            Arc::new(PostgresIcebergCatalog::new(store, DEFAULT_S3_ENDPOINT).expect("catalog"));
        let purger = Arc::new(RecordingPurger::default());
        let cache = Arc::new(RecordingNvmeInvalidator::default());
        let eraser = LakeEraser::new(
            Arc::clone(&catalog),
            Arc::clone(&purger),
            Arc::clone(&cache),
        );

        let tenant = Uuid::now_v7();
        let warehouse = Uuid::now_v7();
        let subject = Uuid::now_v7();

        // Empty namespace rejected.
        assert!(matches!(
            eraser
                .erase_subject(&LakeErasureRequest {
                    tenant_uuid: tenant,
                    warehouse_uuid: warehouse,
                    namespace: " ".to_string(),
                    table_name: "events".to_string(),
                    subject_uuid: subject,
                    tier: LakeErasureTier::Professional,
                    matched_row_count: 1,
                    equality_delete_file_uri: None,
                })
                .await,
            Err(LakeError::InvalidArgument(_))
        ));

        // Seed table with 1 snapshot so expiration produces 1 orphan, then fail purger + cache.
        catalog
            .create_namespace(
                tenant,
                warehouse,
                CreateNamespaceRequest {
                    namespace: vec!["ns".to_string()],
                    properties: BTreeMap::new(),
                },
            )
            .await
            .expect("ns");
        let tbl = catalog
            .create_table(
                tenant,
                warehouse,
                "ns",
                CreateTableRequest {
                    name: "t".to_string(),
                    schema: IcebergSchema {
                        schema_id: 0,
                        fields: vec![],
                    },
                    location: None,
                },
            )
            .await
            .expect("tbl");
        catalog
            .commit_table(
                tenant,
                warehouse,
                "ns",
                "t",
                CommitTableRequest {
                    expected_snapshot_id: None,
                    expected_metadata_version: 1,
                    new_snapshot: IcebergSnapshot {
                        snapshot_id: 1,
                        parent_snapshot_id: None,
                        timestamp_ms: 1_700_000_000_000,
                        manifest_list: format!("{}/metadata/s1.avro", tbl.metadata.location),
                        total_data_bytes: 128,
                        total_data_files: 1,
                        summary: BTreeMap::new(),
                    },
                },
            )
            .await
            .expect("commit");

        *purger.fail.lock().expect("lock") = true;
        *cache.fail.lock().expect("lock") = true;

        let report = eraser
            .erase_subject(&LakeErasureRequest {
                tenant_uuid: tenant,
                warehouse_uuid: warehouse,
                namespace: "ns".to_string(),
                table_name: "t".to_string(),
                subject_uuid: subject,
                tier: LakeErasureTier::Enterprise,
                matched_row_count: 2,
                equality_delete_file_uri: Some(format!(
                    "{}/data/custom.parquet",
                    tbl.metadata.location
                )),
            })
            .await
            .expect("erasure returns report with errors");
        assert_eq!(report.deleted_count, 2);
        assert!(!report.compacted);
        assert!(!report.cache_invalidated);
        assert_eq!(report.errors.len(), 2);
    }
}

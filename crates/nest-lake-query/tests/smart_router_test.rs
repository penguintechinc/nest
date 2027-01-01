//! Smart `<100 GiB` vs `>=100 GiB` router, cross-catalog join, and quota tests (Task 19).

use std::collections::BTreeMap;
use std::sync::Arc;

use nest_lake_query::duckdb_worker::{DuckDbWorkerConfig, SandboxedDuckDbWorker};
use nest_lake_query::error::LakeError;
use nest_lake_query::iceberg_catalog::{
    CommitTableRequest, CreateNamespaceRequest, CreateTableRequest, IcebergField, IcebergSchema,
    IcebergSnapshot, PostgresIcebergCatalog, SqliteCatalogStore, DEFAULT_S3_ENDPOINT,
};
use nest_lake_query::metering::{LakeEngineLabel, LakeMetering, QuotaSpec};
use nest_lake_query::router::{SmartLakeRouter, LAKE_DUCKDB_MAX_SCAN_BYTES};
use nest_lake_query::trino_client::InMemoryTrinoExecutor;
use uuid::Uuid;

const GIB: u64 = 1_073_741_824;

async fn seed_table(
    catalog: &PostgresIcebergCatalog,
    tenant: Uuid,
    warehouse: Uuid,
    ns: &str,
    table: &str,
    bytes: u64,
) {
    let wh_prefix = PostgresIcebergCatalog::warehouse_prefix(tenant, warehouse);
    let _ = catalog
        .create_namespace(
            tenant,
            warehouse,
            CreateNamespaceRequest {
                namespace: vec![ns.to_string()],
                properties: BTreeMap::new(),
            },
        )
        .await;
    catalog
        .create_table(
            tenant,
            warehouse,
            ns,
            CreateTableRequest {
                name: table.to_string(),
                schema: IcebergSchema {
                    schema_id: 1,
                    fields: vec![IcebergField {
                        id: 1,
                        name: "id".to_string(),
                        required: true,
                        field_type: "long".to_string(),
                    }],
                },
                location: None,
            },
        )
        .await
        .expect("create table");
    catalog
        .commit_table(
            tenant,
            warehouse,
            ns,
            table,
            CommitTableRequest {
                expected_snapshot_id: None,
                expected_metadata_version: 1,
                new_snapshot: IcebergSnapshot {
                    snapshot_id: 100,
                    parent_snapshot_id: None,
                    timestamp_ms: 1_735_000_000_000,
                    manifest_list: format!("{wh_prefix}/{ns}/{table}/metadata/snap-100.avro"),
                    total_data_bytes: bytes,
                    total_data_files: 8,
                    summary: BTreeMap::new(),
                },
            },
        )
        .await
        .expect("commit snapshot");
}

#[tokio::test]
async fn smart_router_boundary_10gib_duckdb_150gib_trino_and_cross_catalog_trino() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteCatalogStore::open(dir.path().join("router.sqlite")).expect("open"));
    let catalog = PostgresIcebergCatalog::new(store, DEFAULT_S3_ENDPOINT).expect("catalog");
    let duckdb = SandboxedDuckDbWorker::new(DuckDbWorkerConfig {
        spill_root: dir.path().join("spill"),
        ..Default::default()
    });
    let trino = Arc::new(InMemoryTrinoExecutor::new());
    let metering = LakeMetering::local();

    let tenant = Uuid::now_v7();
    let warehouse = Uuid::now_v7();

    seed_table(
        &catalog,
        tenant,
        warehouse,
        "analytics",
        "small_orders",
        10 * GIB,
    )
    .await;
    seed_table(
        &catalog,
        tenant,
        warehouse,
        "analytics",
        "large_events",
        150 * GIB,
    )
    .await;
    seed_table(
        &catalog,
        tenant,
        warehouse,
        "analytics",
        "exact_boundary",
        LAKE_DUCKDB_MAX_SCAN_BYTES,
    )
    .await;

    let router = SmartLakeRouter::new(catalog, duckdb, trino.clone(), metering.clone());

    // 1. 10 GiB single-warehouse scan -> DuckDB
    let d10 = router
        .plan(
            tenant,
            warehouse,
            "analytics",
            "SELECT count(*) FROM analytics.small_orders",
        )
        .await
        .expect("plan 10 GiB");
    assert_eq!(d10.engine, LakeEngineLabel::DuckDb);
    assert_eq!(d10.estimated_scan_bytes, 10 * GIB);
    assert!(!d10.is_multi_catalog);

    // 2. 150 GiB single-warehouse scan -> Trino
    let d150 = router
        .plan(
            tenant,
            warehouse,
            "analytics",
            "SELECT count(*) FROM analytics.large_events",
        )
        .await
        .expect("plan 150 GiB");
    assert_eq!(d150.engine, LakeEngineLabel::Trino);
    assert_eq!(d150.estimated_scan_bytes, 150 * GIB);
    assert!(!d150.is_multi_catalog);

    // 3. Exact 100 GiB boundary -> Trino (>= 100 GiB)
    let d100 = router
        .plan(
            tenant,
            warehouse,
            "analytics",
            "SELECT count(*) FROM analytics.exact_boundary",
        )
        .await
        .expect("plan 100 GiB");
    assert_eq!(d100.engine, LakeEngineLabel::Trino);
    assert_eq!(d100.estimated_scan_bytes, LAKE_DUCKDB_MAX_SCAN_BYTES);

    // 4. Cross-catalog federated join -> Trino even when scan bytes < 100 GiB
    let d_cross = router
        .plan(
            tenant,
            warehouse,
            "analytics",
            "SELECT o.id FROM catalog_a.analytics.small_orders o \
             JOIN catalog_b.billing.invoices i ON o.id = i.id",
        )
        .await
        .expect("plan cross-catalog");
    assert_eq!(d_cross.engine, LakeEngineLabel::Trino);
    assert!(d_cross.is_multi_catalog);

    // 5. Execute 150 GiB query on Trino and verify metering + Trino dispatch
    let generous_quota = QuotaSpec {
        monthly_scan_bytes_limit: 500 * GIB,
        max_single_query_bytes: 200 * GIB,
    };
    let trino_res = router
        .execute(
            tenant,
            warehouse,
            "analytics",
            "SELECT count(*) FROM analytics.large_events",
            &generous_quota,
        )
        .await
        .expect("execute trino");
    assert_eq!(trino_res.decision.engine, LakeEngineLabel::Trino);
    assert!(!trino_res.arrow_ipc_bytes.is_empty());
    assert_eq!(trino.recorded_requests().len(), 1);
    assert_eq!(
        metering.tenant_bytes_scanned(tenant).expect("total"),
        150 * GIB
    );

    // 6. Execute lightweight scalar query on DuckDB path
    let duck_res = router
        .execute(
            tenant,
            warehouse,
            "analytics",
            "SELECT 42 AS answer",
            &generous_quota,
        )
        .await
        .expect("execute duckdb");
    assert_eq!(duck_res.decision.engine, LakeEngineLabel::DuckDb);
    assert_eq!(duck_res.rows_returned, 1);

    // 7. QuotaSpec blocks execution when budget is exhausted
    let tight_quota = QuotaSpec {
        monthly_scan_bytes_limit: 160 * GIB,
        max_single_query_bytes: 200 * GIB,
    };
    let quota_err = router
        .execute(
            tenant,
            warehouse,
            "analytics",
            "SELECT count(*) FROM analytics.large_events",
            &tight_quota,
        )
        .await
        .expect_err("quota must block");
    assert!(matches!(quota_err, LakeError::QuotaExceeded(_)));
}

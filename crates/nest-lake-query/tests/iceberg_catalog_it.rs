//! Integration tests for `PostgresIcebergCatalog` (Task 16):
//! 1. Real drop-and-restart persistence test against a temp-file SQLite store.
//! 2. Full Iceberg REST OpenAPI v1 HTTP route & optimistic-concurrency test.
//! 3. Live PostgreSQL 17 integration test (ignored in no-docker sandbox).

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Body;
use http::{Request, StatusCode};
use nest_lake_query::error::LakeError;
use nest_lake_query::iceberg_catalog::{
    CommitTableRequest, CreateNamespaceRequest, CreateTableRequest, IcebergField, IcebergSchema,
    IcebergSnapshot, PostgresCatalogStore, PostgresIcebergCatalog, SqliteCatalogStore,
    DEFAULT_S3_ENDPOINT,
};
use tower::ServiceExt as _;
use uuid::Uuid;

fn orders_schema() -> IcebergSchema {
    IcebergSchema {
        schema_id: 1,
        fields: vec![
            IcebergField {
                id: 1,
                name: "order_id".to_string(),
                required: true,
                field_type: "long".to_string(),
            },
            IcebergField {
                id: 2,
                name: "amount".to_string(),
                required: true,
                field_type: "double".to_string(),
            },
        ],
    }
}

#[tokio::test]
async fn catalog_persists_namespace_table_and_two_snapshots_across_restart() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("iceberg_catalog.sqlite");
    let tenant = Uuid::now_v7();
    let warehouse = Uuid::now_v7();
    let wh_prefix = PostgresIcebergCatalog::warehouse_prefix(tenant, warehouse);

    // Phase 1: Create namespace, table, and commit 2 Parquet snapshots, then DROP catalog.
    {
        let store = Arc::new(SqliteCatalogStore::open(&db_path).expect("open sqlite"));
        let catalog =
            PostgresIcebergCatalog::new(store, DEFAULT_S3_ENDPOINT).expect("create catalog");

        catalog
            .create_namespace(
                tenant,
                warehouse,
                CreateNamespaceRequest {
                    namespace: vec!["analytics".to_string()],
                    properties: BTreeMap::from([("owner".to_string(), "nest".to_string())]),
                },
            )
            .await
            .expect("create namespace");

        let created = catalog
            .create_table(
                tenant,
                warehouse,
                "analytics",
                CreateTableRequest {
                    name: "orders".to_string(),
                    schema: orders_schema(),
                    location: None,
                },
            )
            .await
            .expect("create table");
        assert_eq!(created.metadata.metadata_version, 1);
        assert_eq!(
            created.vended_credentials.scope_prefix,
            format!("s3://nest-lake-{tenant}/{warehouse}/*")
        );
        assert_eq!(created.vended_credentials.s3_endpoint, DEFAULT_S3_ENDPOINT);

        // Snapshot 1
        let snap1 = catalog
            .commit_table(
                tenant,
                warehouse,
                "analytics",
                "orders",
                CommitTableRequest {
                    expected_snapshot_id: None,
                    expected_metadata_version: 1,
                    new_snapshot: IcebergSnapshot {
                        snapshot_id: 1001,
                        parent_snapshot_id: None,
                        timestamp_ms: 1_735_000_000_000,
                        manifest_list: format!(
                            "{wh_prefix}/analytics/orders/metadata/snap-1001.avro"
                        ),
                        total_data_bytes: 5_000_000_000,
                        total_data_files: 12,
                        summary: BTreeMap::from([("operation".to_string(), "append".to_string())]),
                    },
                },
            )
            .await
            .expect("commit snap 1");
        assert_eq!(snap1.metadata.metadata_version, 2);

        // Stale optimistic-concurrency commit must fail with CommitConflict.
        let conflict = catalog
            .commit_table(
                tenant,
                warehouse,
                "analytics",
                "orders",
                CommitTableRequest {
                    expected_snapshot_id: None,
                    expected_metadata_version: 1,
                    new_snapshot: IcebergSnapshot {
                        snapshot_id: 9999,
                        parent_snapshot_id: None,
                        timestamp_ms: 1_735_000_000_500,
                        manifest_list: format!(
                            "{wh_prefix}/analytics/orders/metadata/snap-9999.avro"
                        ),
                        total_data_bytes: 1_000,
                        total_data_files: 1,
                        summary: BTreeMap::new(),
                    },
                },
            )
            .await
            .expect_err("stale commit must conflict");
        assert!(matches!(conflict, LakeError::CommitConflict(_)));

        // Snapshot 2
        let snap2 = catalog
            .commit_table(
                tenant,
                warehouse,
                "analytics",
                "orders",
                CommitTableRequest {
                    expected_snapshot_id: Some(1001),
                    expected_metadata_version: 2,
                    new_snapshot: IcebergSnapshot {
                        snapshot_id: 1002,
                        parent_snapshot_id: Some(1001),
                        timestamp_ms: 1_735_000_001_000,
                        manifest_list: format!(
                            "{wh_prefix}/analytics/orders/metadata/snap-1002.avro"
                        ),
                        total_data_bytes: 10_737_418_240,
                        total_data_files: 25,
                        summary: BTreeMap::from([("operation".to_string(), "append".to_string())]),
                    },
                },
            )
            .await
            .expect("commit snap 2");
        assert_eq!(snap2.metadata.metadata_version, 3);
    }

    // Phase 2: Re-open catalog from disk after full drop (simulates pod restart).
    let reopened_store = Arc::new(SqliteCatalogStore::open(&db_path).expect("reopen sqlite"));
    let reopened =
        PostgresIcebergCatalog::new(reopened_store, DEFAULT_S3_ENDPOINT).expect("reopen catalog");

    let namespaces = reopened
        .list_namespaces(tenant, warehouse)
        .await
        .expect("list ns");
    assert_eq!(namespaces.namespaces, vec![vec!["analytics".to_string()]]);

    let tables = reopened
        .list_tables(tenant, warehouse, "analytics")
        .await
        .expect("list tables");
    assert_eq!(tables.identifiers.len(), 1);
    assert_eq!(tables.identifiers[0].name, "orders");

    let loaded = reopened
        .load_table(tenant, warehouse, "analytics", "orders")
        .await
        .expect("load table");
    assert_eq!(loaded.metadata.schema, orders_schema());
    assert_eq!(loaded.metadata.current_snapshot_id, Some(1002));
    assert_eq!(loaded.metadata.snapshots.len(), 2);
    assert_eq!(loaded.metadata.snapshots[0].snapshot_id, 1001);
    assert_eq!(loaded.metadata.snapshots[1].snapshot_id, 1002);

    let scan_bytes = reopened
        .estimate_table_scan_bytes(tenant, warehouse, "analytics", "orders")
        .await
        .expect("estimate bytes");
    assert_eq!(scan_bytes, 10_737_418_240);
}

#[tokio::test]
async fn iceberg_rest_openapi_v1_routes_and_vended_credentials() {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(SqliteCatalogStore::open(dir.path().join("rest.sqlite")).expect("open"));
    let catalog = PostgresIcebergCatalog::new(store, DEFAULT_S3_ENDPOINT).expect("catalog");
    let app = catalog.into_rest_router();

    let tenant = Uuid::now_v7();
    let warehouse = Uuid::now_v7();
    let prefix = format!("{tenant}_{warehouse}");

    // 1. GET /v1/config
    let resp = app
        .clone()
        .oneshot(Request::get("/v1/config").body(Body::empty()).expect("req"))
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);

    // 2. POST /v1/{prefix}/namespaces
    let ns_body = serde_json::to_vec(&CreateNamespaceRequest {
        namespace: vec!["lake".to_string()],
        properties: BTreeMap::new(),
    })
    .expect("json");
    let resp = app
        .clone()
        .oneshot(
            Request::post(format!("/v1/{prefix}/namespaces"))
                .header("content-type", "application/json")
                .body(Body::from(ns_body))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);

    // 3. GET /v1/{prefix}/namespaces
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/{prefix}/namespaces"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);

    // 4. POST /v1/{prefix}/namespaces/lake/tables
    let tbl_body = serde_json::to_vec(&CreateTableRequest {
        name: "events".to_string(),
        schema: orders_schema(),
        location: None,
    })
    .expect("json");
    let resp = app
        .clone()
        .oneshot(
            Request::post(format!("/v1/{prefix}/namespaces/lake/tables"))
                .header("content-type", "application/json")
                .body(Body::from(tbl_body))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);

    // 5. GET /v1/{prefix}/namespaces/lake/tables & LoadTable
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/{prefix}/namespaces/lake/tables"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);

    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/{prefix}/namespaces/lake/tables/events"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);

    // 6. POST CommitTable + conflict check -> 409 Conflict
    let commit = CommitTableRequest {
        expected_snapshot_id: None,
        expected_metadata_version: 1,
        new_snapshot: IcebergSnapshot {
            snapshot_id: 42,
            parent_snapshot_id: None,
            timestamp_ms: 1_735_000_000_000,
            manifest_list: format!("s3://nest-lake-{tenant}/{warehouse}/lake/events/snap-42.avro"),
            total_data_bytes: 1_048_576,
            total_data_files: 1,
            summary: BTreeMap::new(),
        },
    };
    let resp = app
        .clone()
        .oneshot(
            Request::post(format!("/v1/{prefix}/namespaces/lake/tables/events"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&commit).expect("json")))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::OK);

    // Repeating same commit version returns 409 Conflict.
    let resp = app
        .clone()
        .oneshot(
            Request::post(format!("/v1/{prefix}/namespaces/lake/tables/events"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&commit).expect("json")))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(resp.status(), StatusCode::CONFLICT);
}

#[tokio::test]
#[ignore = "requires live PG17 container (no docker in sandbox)"]
async fn postgres17_catalog_persists_across_restart() {
    let dsn = std::env::var("NEST_TEST_PG17_DSN")
        .unwrap_or_else(|_| "postgres://postgres:postgres@127.0.0.1:5432/nest_lake_test".into());
    let tenant = Uuid::now_v7();
    let warehouse = Uuid::now_v7();
    let wh_prefix = PostgresIcebergCatalog::warehouse_prefix(tenant, warehouse);

    {
        let store = Arc::new(
            PostgresCatalogStore::connect_no_tls(&dsn)
                .await
                .expect("connect pg17"),
        );
        let catalog = PostgresIcebergCatalog::new(store, DEFAULT_S3_ENDPOINT).expect("catalog");
        catalog
            .create_namespace(
                tenant,
                warehouse,
                CreateNamespaceRequest {
                    namespace: vec!["pg17_ns".to_string()],
                    properties: BTreeMap::new(),
                },
            )
            .await
            .expect("create ns");
        catalog
            .create_table(
                tenant,
                warehouse,
                "pg17_ns",
                CreateTableRequest {
                    name: "orders".to_string(),
                    schema: orders_schema(),
                    location: None,
                },
            )
            .await
            .expect("create table");
        for (idx, snap_id) in [(1_i64, 501_i64), (2_i64, 502_i64)] {
            catalog
                .commit_table(
                    tenant,
                    warehouse,
                    "pg17_ns",
                    "orders",
                    CommitTableRequest {
                        expected_snapshot_id: if idx == 1 { None } else { Some(501) },
                        expected_metadata_version: idx,
                        new_snapshot: IcebergSnapshot {
                            snapshot_id: snap_id,
                            parent_snapshot_id: if idx == 1 { None } else { Some(501) },
                            timestamp_ms: 1_735_000_000_000 + idx * 1000,
                            manifest_list: format!(
                                "{wh_prefix}/pg17_ns/orders/metadata/snap-{snap_id}.avro"
                            ),
                            total_data_bytes: 1_000_000 * (idx as u64),
                            total_data_files: idx as u64,
                            summary: BTreeMap::new(),
                        },
                    },
                )
                .await
                .expect("commit snap");
        }
    }

    let store2 = Arc::new(
        PostgresCatalogStore::connect_no_tls(&dsn)
            .await
            .expect("reconnect pg17"),
    );
    let catalog2 = PostgresIcebergCatalog::new(store2, DEFAULT_S3_ENDPOINT).expect("catalog2");
    let loaded = catalog2
        .load_table(tenant, warehouse, "pg17_ns", "orders")
        .await
        .expect("reload from pg17");
    assert_eq!(loaded.metadata.snapshots.len(), 2);
    assert_eq!(loaded.metadata.current_snapshot_id, Some(502));
}

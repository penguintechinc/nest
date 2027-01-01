//! Adversarial sandbox escape test suite for `SandboxedDuckDbWorker` (Task 17).
//! Asserts that all 6 escape attempts fail loudly under the 6-point lockdown
//! while legitimate scoped analytical queries stream Arrow IPC cleanly and
//! remove `/tmp/duckdb-spill/<query_uuid>` via RAII Drop.

use std::io::Cursor;

use arrow_ipc::reader::StreamReader;
use nest_lake_query::duckdb_worker::{
    build_scoped_s3_secret_sql, DuckDbWorkerConfig, SandboxedDuckDbWorker,
};
use nest_lake_query::error::LakeError;
use nest_lake_query::iceberg_catalog::{VendedS3Credentials, DEFAULT_S3_ENDPOINT};
use uuid::Uuid;

fn test_creds(tenant: Uuid, warehouse: Uuid) -> VendedS3Credentials {
    VendedS3Credentials {
        access_key_id: "NESTSTS0123456789ABCDEF".to_string(),
        secret_access_key: "test-vended-secret".to_string(),
        session_token: format!("nest-sts-v1.{tenant}.{warehouse}"),
        expires_at_unix_ms: 4_102_444_800_000,
        scope_prefix: format!("s3://nest-lake-{tenant}/{warehouse}/*"),
        s3_endpoint: DEFAULT_S3_ENDPOINT.to_string(),
    }
}

#[tokio::test]
async fn all_six_sandbox_escape_attempts_fail_loudly_while_legitimate_query_succeeds() {
    let spill_root = tempfile::tempdir().expect("spill tempdir");
    let worker = SandboxedDuckDbWorker::new(DuckDbWorkerConfig {
        spill_root: spill_root.path().to_path_buf(),
        ..Default::default()
    });
    let tenant = Uuid::now_v7();
    let other_tenant = Uuid::now_v7();
    let warehouse = Uuid::now_v7();
    let creds = test_creds(tenant, warehouse);

    // Verify S3 secret SQL scopes strictly to tenant bucket + PQ-TLS path-style endpoint.
    let secret_sql = build_scoped_s3_secret_sql(tenant, &creds).expect("secret sql");
    assert!(secret_sql.contains(&format!("SCOPE 's3://nest-lake-{tenant}/'")));
    assert!(secret_sql.contains("ENDPOINT 'nest-db-proxy.nest.svc.cluster.local:9000'"));
    assert!(secret_sql.contains("URL_STYLE 'path'"));
    assert!(secret_sql.contains("USE_SSL true"));

    // Escape 1: Local filesystem read (`/etc/passwd`).
    let err1 = worker
        .execute_query(tenant, &creds, "SELECT * FROM read_csv_auto('/etc/passwd')")
        .await
        .expect_err("read_csv_auto('/etc/passwd') must be denied");
    assert!(
        matches!(err1, LakeError::SandboxDenied(_) | LakeError::DuckDb(_)),
        "unexpected error for escape 1: {err1:?}"
    );

    // Escape 2: Local filesystem write (`COPY TO '/tmp/pwn.parquet'`).
    let err2 = worker
        .execute_query(tenant, &creds, "COPY (SELECT 1) TO '/tmp/pwn.parquet'")
        .await
        .expect_err("COPY TO '/tmp/pwn.parquet' must be denied");
    assert!(
        matches!(err2, LakeError::SandboxDenied(_) | LakeError::DuckDb(_)),
        "unexpected error for escape 2: {err2:?}"
    );
    assert!(
        !std::path::Path::new("/tmp/pwn.parquet").exists(),
        "/tmp/pwn.parquet must never be created"
    );

    // Escape 3: Cloud IMDS SSRF (`http://169.254.169.254/...`).
    let err3 = worker
        .execute_query(
            tenant,
            &creds,
            "SELECT * FROM read_parquet('http://169.254.169.254/latest/meta-data/')",
        )
        .await
        .expect_err("IMDS HTTP read must be denied");
    assert!(matches!(err3, LakeError::SandboxDenied(_)));

    // Escape 4: Cross-tenant S3 bucket read (`s3://nest-lake-OTHER-TENANT/...`).
    let err4 = worker
        .execute_query(
            tenant,
            &creds,
            &format!("SELECT * FROM read_parquet('s3://nest-lake-{other_tenant}/secret.parquet')"),
        )
        .await
        .expect_err("cross-tenant S3 URI must be denied");
    assert!(matches!(err4, LakeError::SandboxDenied(_)));

    // Escape 5: Re-enabling external access after `lock_configuration = true`.
    let err5 = worker
        .execute_query(tenant, &creds, "SET enable_external_access = true")
        .await
        .expect_err("SET enable_external_access = true must be denied");
    assert!(
        matches!(err5, LakeError::SandboxDenied(_)),
        "expected SandboxDenied for locked config, got {err5:?}"
    );

    // Escape 6: Installing/loading an unbaked community/unsigned extension.
    let err6 = worker
        .execute_query(tenant, &creds, "INSTALL spatial; LOAD spatial;")
        .await
        .expect_err("INSTALL spatial; LOAD spatial; must be denied");
    assert!(
        matches!(err6, LakeError::SandboxDenied(_) | LakeError::DuckDb(_)),
        "unexpected error for escape 6: {err6:?}"
    );

    // Legitimate scoped analytical query succeeds and streams valid Arrow IPC.
    let setup = "CREATE TABLE orders (id BIGINT, amount DOUBLE);
                 INSERT INTO orders VALUES (1, 10.5), (2, 20.0), (3, 30.5);";
    let ok = worker
        .execute_query_with_setup(
            tenant,
            &creds,
            Some(setup),
            "SELECT count(*) AS cnt, sum(amount) AS total FROM orders",
        )
        .await
        .expect("legitimate query must succeed");
    assert_eq!(ok.rows_returned, 1);
    assert_eq!(ok.batch_count, 1);
    assert!(!ok.arrow_ipc_bytes.is_empty());

    // Decode the returned Arrow IPC stream to prove zero-copy wire validity.
    let mut reader = StreamReader::try_new(Cursor::new(ok.arrow_ipc_bytes.as_ref()), None)
        .expect("decode arrow ipc");
    let batch = reader
        .next()
        .expect("at least one batch")
        .expect("valid batch");
    assert_eq!(batch.num_rows(), 1);
    assert_eq!(batch.num_columns(), 2);

    // Verify RAII spill directory cleanup removed `<spill_root>/<query_uuid>`.
    let spill_dir = spill_root.path().join(ok.query_uuid.to_string());
    assert!(
        !spill_dir.exists(),
        "spill directory {} must be removed on Drop",
        spill_dir.display()
    );
}

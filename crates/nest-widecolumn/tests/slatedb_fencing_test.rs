//! Real dual-writer split-brain fencing integration test for `WideColumnShardEngine`
//! backed by a live in-process `nest-objects` S3 HTTP server (`S3TestServer`)
//! enforcing atomic `If-None-Match: *` conditional PUTs.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use nest_objects::s3_http::sigv4_streaming::{InMemoryCredentialStore, TenantCredential};
use nest_objects::{start_s3_server, CallerContext, ObjectPipeline, S3HttpState, TenantPk};
use nest_widecolumn::{ShardEngineConfig, WideColumnError, WideColumnShardEngine};
use tempfile::TempDir;
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dual_writer_split_brain_fences_stale_writer_via_nest_objects_if_none_match() {
    let pipeline = Arc::new(ObjectPipeline::new_default_in_memory().expect("pipeline"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let tenant_uuid = Uuid::new_v4();
    let ak = "AKIAWIDECOLUMNFENCE";
    let sk = "secret-widecolumn-fencing-test-key";
    creds.insert(TenantCredential {
        access_key_id: ak.to_string(),
        secret_access_key: sk.to_string(),
        session_token: None,
        tenant_uuid,
        tenant_pk: 700,
        team_uuid: None,
        principal_uuid: Uuid::new_v4(),
    });
    let caller = CallerContext::tier1(tenant_uuid, TenantPk(700));

    let server = start_s3_server(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        S3HttpState::new_loopback_test(pipeline, creds, caller),
    )
    .await
    .expect("start nest-objects S3TestServer");

    let cache_dir_1 = TempDir::new().expect("temp cache dir 1");
    let cache_dir_2 = TempDir::new().expect("temp cache dir 2");

    let make_cfg = |cache_path: std::path::PathBuf| ShardEngineConfig {
        shard_id: 0,
        s3_endpoint: server.endpoint_url(),
        bucket: "nest-widecolumn".to_string(),
        region: "us-east-1".to_string(),
        access_key_id: Some(ak.to_string()),
        secret_access_key: Some(sk.to_string()),
        allow_http: true,
        db_path: "shard-00".to_string(),
        l1_ram_cache_bytes: 16 * 1024 * 1024,
        nvme_cache_dir: Some(cache_path),
        l2_nvme_cache_bytes: 64 * 1024 * 1024,
        await_durable: true,
        flush_interval: Duration::from_millis(5),
        manifest_poll_interval: Duration::from_millis(50),
    };

    // 1. Writer 1 opens shard 0 and durably writes k1 = v1.
    let writer1 = WideColumnShardEngine::open_s3(make_cfg(cache_dir_1.path().to_path_buf()))
        .await
        .expect("writer 1 open shard 0");
    writer1
        .put(b"k1", b"v1")
        .await
        .expect("writer 1 durable put k1=v1");

    // 2. Writer 2 opens shard 0 — bumps manifest epoch via If-None-Match: *.
    let writer2 = WideColumnShardEngine::open_s3(make_cfg(cache_dir_2.path().to_path_buf()))
        .await
        .expect("writer 2 open shard 0 and fence writer 1");

    // 3. Stale Writer 1 attempts put(k2=v2) -> MUST fail loudly with ShardFenced.
    let stale_err = writer1
        .put(b"k2", b"v2")
        .await
        .expect_err("stale writer 1 must be fenced");
    assert!(
        matches!(stale_err, WideColumnError::ShardFenced { shard_id: 0, .. }),
        "expected WideColumnError::ShardFenced for shard 0, got: {stale_err:?}"
    );

    // 4. Writer 2 reads k1=v1 (zero data loss) and confirms k2 is absent.
    let got_k1 = writer2.get(b"k1").await.expect("writer 2 get k1");
    assert_eq!(got_k1.as_deref(), Some(b"v1".as_slice()));

    let got_k2 = writer2.get(b"k2").await.expect("writer 2 get k2");
    assert_eq!(got_k2, None, "fenced writer's k2 must not be visible");

    // Writer 2 remains healthy and can continue writing.
    writer2.put(b"k3", b"v3").await.expect("writer 2 put k3=v3");
    assert_eq!(
        writer2.get(b"k3").await.expect("get k3").as_deref(),
        Some(b"v3".as_slice())
    );

    let _ = writer2.close().await;
    server.shutdown();
}

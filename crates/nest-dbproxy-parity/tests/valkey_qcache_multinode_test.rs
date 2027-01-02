//! Task 27 verification: 2 independent `nest-db-proxy` instances sharing 1 Valkey 8
//! store proving cross-pod cache hit (`0` DB queries), atomic Lua write invalidation
//! (`0` stale reads on Pod B after Pod A `UPDATE`), replica lag `6000 ms > 5000 ms`
//! Primary redirect, tx/`FOR UPDATE`/volatile/RYW bypasses, graceful outage degradation,
//! and real RESP3 TCP wire framing.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nest_dbproxy_parity::authz_cache::{derive_route_pk, derive_tenant_pk, CacheKey};
use nest_dbproxy_parity::cache::valkey_store::{
    encode_resp3_command, parse_resp3_reply, CachedQueryResult, QueryCacheBypassReason,
    Resp3ValkeyClient, SharedValkeyFake, ValkeyBackend as _, ValkeyCacheConfig,
    ValkeyQueryCacheStore, LUA_INVALIDATE_TAG_SCRIPT,
};
use nest_dbproxy_parity::metrics::ProxyMetrics;
use nest_dbproxy_parity::routing::lag_monitor::{
    CachedReadWriteRouter, LagGatedReplicaSelector, ReplicaStatus, RoutedBackendTarget,
    RoutedSqlExecutor, TargetRole, DEFAULT_MAX_REPLICA_LAG_MS,
};
use nest_dbproxy_parity::sql_rbac::{AstSqlRbacExtractor, SqlDialectKind};
use parking_lot::Mutex;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use uuid::Uuid;

struct SharedPostgresState {
    balances: Mutex<HashMap<u64, i64>>,
    primary_queries: AtomicU64,
    replica_queries: AtomicU64,
}

impl SharedPostgresState {
    fn new(initial_balance: i64) -> Self {
        Self {
            balances: Mutex::new(HashMap::from([(1, initial_balance)])),
            primary_queries: AtomicU64::new(0),
            replica_queries: AtomicU64::new(0),
        }
    }

    fn total_db_queries(&self) -> u64 {
        self.primary_queries.load(Ordering::SeqCst) + self.replica_queries.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl RoutedSqlExecutor for SharedPostgresState {
    async fn execute_on(
        &self,
        target: &RoutedBackendTarget,
        sql: &str,
        _bind_params: &[u8],
    ) -> nest_dbproxy_parity::Result<CachedQueryResult> {
        match target.role {
            TargetRole::Primary => {
                self.primary_queries.fetch_add(1, Ordering::SeqCst);
            }
            TargetRole::Replica => {
                self.replica_queries.fetch_add(1, Ordering::SeqCst);
            }
        }

        let upper = sql.trim().to_ascii_uppercase();
        if upper.starts_with("UPDATE ACCOUNTS SET BALANCE = 500") {
            self.balances.lock().insert(1, 500);
            return Ok(CachedQueryResult {
                payload: b"UPDATE 1".to_vec(),
                row_count: 1,
            });
        }

        let bal = self.balances.lock().get(&1).copied().unwrap_or(0);
        Ok(CachedQueryResult {
            payload: bal.to_string().into_bytes(),
            row_count: 1,
        })
    }
}

#[tokio::test]
async fn two_pods_share_valkey_qcache_invalidate_on_write_and_redirect_on_high_lag() {
    let valkey = Arc::new(SharedValkeyFake::new());
    let mut inv_rx = valkey.subscribe_invalidations();
    let db = Arc::new(SharedPostgresState::new(100));

    let tenant_uuid = Uuid::now_v7();
    let key = CacheKey::new(
        derive_tenant_pk(tenant_uuid),
        derive_route_pk(tenant_uuid, "accounts-db"),
    );

    let selector_a = Arc::new(LagGatedReplicaSelector::new(
        "pg-primary",
        "10.0.0.1:5432",
        vec![ReplicaStatus {
            name: "pg-replica-1".to_string(),
            endpoint: "10.0.0.2:5432".to_string(),
            healthy: true,
            lag_ms: 50,
        }],
        DEFAULT_MAX_REPLICA_LAG_MS,
    ));
    let selector_b = Arc::new(LagGatedReplicaSelector::new(
        "pg-primary",
        "10.0.0.1:5432",
        vec![ReplicaStatus {
            name: "pg-replica-1".to_string(),
            endpoint: "10.0.0.2:5432".to_string(),
            healthy: true,
            lag_ms: 50,
        }],
        DEFAULT_MAX_REPLICA_LAG_MS,
    ));

    let metrics_a = ProxyMetrics::local();
    let metrics_b = ProxyMetrics::local();

    let cache_a = Arc::new(ValkeyQueryCacheStore::new(
        valkey.clone(),
        ValkeyCacheConfig {
            ttl_secs: 60,
            ryw_window_ms: 500,
        },
        metrics_a.clone(),
    ));
    let cache_b = Arc::new(ValkeyQueryCacheStore::new(
        valkey.clone(),
        ValkeyCacheConfig {
            ttl_secs: 60,
            ryw_window_ms: 500,
        },
        metrics_b.clone(),
    ));

    let pod_a = CachedReadWriteRouter::new(
        cache_a.clone(),
        selector_a.clone(),
        db.clone(),
        SqlDialectKind::Postgres,
        "public",
    );
    let pod_b = CachedReadWriteRouter::new(
        cache_b.clone(),
        selector_b.clone(),
        db.clone(),
        SqlDialectKind::Postgres,
        "public",
    );

    let select_sql = "SELECT balance FROM accounts WHERE id = $1";
    let bind = b"id=1";

    // 1. Pod A executes SELECT -> cache miss -> routed to Replica -> populates Valkey.
    let res_a1 = pod_a
        .execute(
            10,
            false,
            key.tenant_pk,
            key.route_pk,
            "rbac-v1",
            select_sql,
            bind,
        )
        .await
        .expect("pod A miss");
    assert!(!res_a1.from_cache);
    assert_eq!(res_a1.result.payload, b"100");
    assert_eq!(
        res_a1.target_used.as_ref().expect("target").role,
        TargetRole::Replica
    );
    assert_eq!(db.replica_queries.load(Ordering::SeqCst), 1);
    assert_eq!(metrics_a.qcache_misses_total(), 1);
    assert_eq!(valkey.key_count(), 1);

    // 2. Pod B executes the identical SELECT -> distributed cache HIT with 0 additional DB queries!
    let queries_before_pod_b = db.total_db_queries();
    let res_b1 = pod_b
        .execute(
            20,
            false,
            key.tenant_pk,
            key.route_pk,
            "rbac-v1",
            select_sql,
            bind,
        )
        .await
        .expect("pod B hit");
    assert!(res_b1.from_cache, "Pod B MUST hit shared Valkey cache");
    assert!(res_b1.target_used.is_none());
    assert_eq!(res_b1.result.payload, b"100");
    assert_eq!(metrics_b.qcache_hits_total(), 1);
    assert_eq!(
        db.total_db_queries(),
        queries_before_pod_b,
        "cache hit must execute 0 DB queries"
    );

    // 3. Pod A executes UPDATE -> Primary + atomic Lua tag invalidation + Pub/Sub broadcast.
    let upd = pod_a
        .execute(
            10,
            false,
            key.tenant_pk,
            key.route_pk,
            "rbac-v1",
            "UPDATE accounts SET balance = 500 WHERE id = $1",
            bind,
        )
        .await
        .expect("pod A update");
    assert!(!upd.from_cache);
    assert_eq!(
        upd.target_used.as_ref().expect("target").role,
        TargetRole::Primary
    );
    assert_eq!(valkey.evictions_total(), 1);
    assert_eq!(valkey.key_count(), 0);
    let evicted_tag = inv_rx.try_recv().expect("must publish invalidation event");
    assert!(evicted_tag.ends_with(":public.accounts"));

    // 4. Pod B immediately re-runs SELECT -> MUST return fresh value 500 (0 stale reads).
    let res_b2 = pod_b
        .execute(
            20,
            false,
            key.tenant_pk,
            key.route_pk,
            "rbac-v1",
            select_sql,
            bind,
        )
        .await
        .expect("pod B fresh read");
    assert!(!res_b2.from_cache);
    assert_eq!(
        res_b2.result.payload, b"500",
        "Pod B must see fresh value 500 with 0 stale reads"
    );

    // 5. Inject 6000 ms replica lag (> 5000 ms threshold) -> automatically redirects to Primary.
    assert!(selector_b.update_replica_lag("pg-replica-1", 6_000, true));
    let res_b_lag = pod_b
        .execute(
            21,
            false,
            key.tenant_pk,
            key.route_pk,
            "rbac-v1",
            "SELECT balance FROM accounts WHERE id = $1 AND 1 = 1",
            bind,
        )
        .await
        .expect("lagged read");
    assert_eq!(
        res_b_lag.target_used.as_ref().expect("target").role,
        TargetRole::Primary,
        "lag 6000 ms > 5000 ms must redirect reads to Primary"
    );

    // Zero-replica (single-node Free tier) selector also falls back cleanly to Primary.
    let free_selector =
        LagGatedReplicaSelector::new("pg-free-primary", "10.0.0.9:5432", vec![], 5_000);
    assert_eq!(free_selector.select_read_target().role, TargetRole::Primary);

    // 6. Valkey outage -> graceful degradation to DB + nest_dbproxy_qcache_errors_total increments.
    valkey.set_outage(true);
    let degraded = pod_b
        .execute(
            22,
            false,
            key.tenant_pk,
            key.route_pk,
            "rbac-v1",
            select_sql,
            bind,
        )
        .await
        .expect("cache outage must degrade gracefully to DB");
    assert!(!degraded.from_cache);
    assert_eq!(degraded.result.payload, b"500");
    assert!(metrics_b.qcache_errors_total() >= 1);
    valkey.set_outage(false);
}

#[tokio::test]
async fn query_cache_bypasses_tx_locking_volatile_ryw_and_resp3_tcp_roundtrip() {
    let valkey = Arc::new(SharedValkeyFake::new());
    let metrics = ProxyMetrics::local();
    let store = ValkeyQueryCacheStore::new(
        valkey,
        ValkeyCacheConfig {
            ttl_secs: 60,
            ryw_window_ms: 500,
        },
        metrics,
    );

    // Bypass rules: transaction, FOR UPDATE, volatile functions, RYW window.
    let plain =
        AstSqlRbacExtractor::extract("SELECT id FROM orders", SqlDialectKind::Postgres, "public")
            .expect("plain");
    assert_eq!(
        store.check_bypass(1, true, &plain),
        Some(QueryCacheBypassReason::InsideTransaction)
    );

    let for_update = AstSqlRbacExtractor::extract(
        "SELECT id FROM orders FOR UPDATE",
        SqlDialectKind::Postgres,
        "public",
    )
    .expect("for update");
    assert_eq!(
        store.check_bypass(1, false, &for_update),
        Some(QueryCacheBypassReason::LockingClause)
    );

    for volatile_sql in [
        "SELECT now() FROM orders",
        "SELECT random() FROM orders",
        "SELECT nextval('ord_seq') FROM orders",
        "SELECT currval('ord_seq') FROM orders",
    ] {
        let ext = AstSqlRbacExtractor::extract(volatile_sql, SqlDialectKind::Postgres, "public")
            .expect("volatile");
        assert_eq!(
            store.check_bypass(1, false, &ext),
            Some(QueryCacheBypassReason::VolatileExpression),
            "{volatile_sql} must bypass cache"
        );
    }

    // RYW window bypass for writing session.
    store.mark_session_write(99);
    assert_eq!(
        store.check_bypass(99, false, &plain),
        Some(QueryCacheBypassReason::ReadYourWritesWindow)
    );
    assert_eq!(store.check_bypass(100, false, &plain), None);

    // Verify Lua invalidation script text contains SMEMBERS, UNLINK, DEL, and PUBLISH.
    assert!(LUA_INVALIDATE_TAG_SCRIPT.contains("SMEMBERS"));
    assert!(LUA_INVALIDATE_TAG_SCRIPT.contains("UNLINK"));
    assert!(LUA_INVALIDATE_TAG_SCRIPT.contains("DEL"));
    assert!(LUA_INVALIDATE_TAG_SCRIPT.contains("PUBLISH"));

    // RESP3 encoder/decoder + loopback TCP Resp3ValkeyClient round-trip.
    let encoded = encode_resp3_command(&[b"GET", b"k1"]);
    assert_eq!(encoded, b"*2\r\n$3\r\nGET\r\n$2\r\nk1\r\n");
    assert_eq!(
        parse_resp3_reply("+OK\r\n", None).expect("ok"),
        Some(b"OK".to_vec())
    );
    assert_eq!(parse_resp3_reply("_\r\n", None).expect("null"), None);
    assert!(parse_resp3_reply("-ERR boom\r\n", None).is_err());

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        for reply in [
            b"$5\r\nhello\r\n".as_slice(),
            b"+OK\r\n".as_slice(),
            b":1\r\n".as_slice(),
            b":1\r\n".as_slice(),
            b":3\r\n".as_slice(),
        ] {
            let (stream, _) = listener.accept().await.expect("accept");
            let (r, mut w) = stream.into_split();
            let mut br = BufReader::new(r);
            let mut first = String::new();
            let _ = br.read_line(&mut first).await;
            let _ = w.write_all(reply).await;
        }
    });

    let client = Resp3ValkeyClient::new(addr.to_string(), Duration::from_secs(2));
    assert_eq!(client.get("k").await.expect("get"), Some(b"hello".to_vec()));
    client
        .set_with_tags("k", b"v", 30, &["tag:t".to_string()])
        .await
        .expect("set_with_tags");
    assert_eq!(
        client.invalidate_tag_atomic("tag:t").await.expect("eval"),
        3
    );
    srv.await.expect("server done");
}

//! Task 25 verification: AWS RDS Proxy / GCP Cloud SQL Auth Proxy parity:
//! (a) 500 concurrent clients multiplexing onto 5 backend sockets with 0 53300 errors
//!     + CREATE TEMP TABLE pinning counter == 1 + all 6 pin triggers + benign startup SETs;
//! (b) Passwordless OIDC/STS/SPIFFE auth + mid-session SCRAM-SHA-256 hot rotation with 0 drops;
//! (c) 450 ms simulated primary promotion holding 50/50 queries with 0 disconnects.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use nest_dbproxy_parity::metrics::ProxyMetrics;
use nest_dbproxy_parity::rds_proxy::{
    build_mysql_ok_packet, build_pg_ready_for_query, decode_mysql_status_flags,
    decode_pg_ready_for_query, verify_scram_sha256_proof, BackendConnection, BackendFactory,
    ClientAuthCredential, ClientSessionHandle, DbEngine, FailoverShield, FailoverShieldConfig,
    HotRotatingSecretProvider, IamCredentialExchanger, MultiplexerConfig, PgTxStatus, PinReason,
    PinningInspector, PoolPhase, QueryOutcome, SecretProvider as _, SessionPinState,
    StartupParamNormalizer, StaticPrimaryProber, TopologyEvent, TransactionMultiplexer,
    MYSQL_COM_RESET_CONNECTION, PG_RESET_SQL,
};
use nest_dbproxy_parity::sts::{sign_oidc_jwt, OidcJwtClaims, StsConfig, StsServiceImpl};
use tokio::sync::Barrier;
use uuid::Uuid;

struct MockWireBackend {
    id: u64,
    engine: DbEngine,
    in_tx: bool,
    failed_tx: bool,
    resets: Arc<AtomicU64>,
}

#[async_trait]
impl BackendConnection for MockWireBackend {
    fn id(&self) -> u64 {
        self.id
    }

    async fn execute(&mut self, sql: &str) -> nest_dbproxy_parity::Result<QueryOutcome> {
        let upper = sql.trim().to_ascii_uppercase();
        if upper.starts_with("BEGIN") {
            self.in_tx = true;
            self.failed_tx = false;
        } else if upper.starts_with("COMMIT") || upper.starts_with("ROLLBACK") {
            self.in_tx = false;
            self.failed_tx = false;
        } else if upper.contains("FAIL_TX") && self.in_tx {
            self.failed_tx = true;
        }

        // Yield briefly to create real concurrency overlap across 500 tasks.
        tokio::task::yield_now().await;

        let wire_trailer = match self.engine {
            DbEngine::Postgres => {
                let status = if self.failed_tx {
                    PgTxStatus::FailedTransaction
                } else if self.in_tx {
                    PgTxStatus::InTransaction
                } else {
                    PgTxStatus::Idle
                };
                build_pg_ready_for_query(status).to_vec()
            }
            DbEngine::Mysql => build_mysql_ok_packet(self.in_tx),
        };

        Ok(QueryOutcome {
            wire_trailer,
            payload: format!("ok:{sql}").into_bytes(),
            backend_conn_id: self.id,
        })
    }

    async fn reset_session(&mut self, reset_cmd: &[u8]) -> nest_dbproxy_parity::Result<()> {
        match self.engine {
            DbEngine::Postgres => assert_eq!(reset_cmd, PG_RESET_SQL.as_bytes()),
            DbEngine::Mysql => assert_eq!(reset_cmd, &[MYSQL_COM_RESET_CONNECTION]),
        }
        self.in_tx = false;
        self.failed_tx = false;
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct MockBackendFactory {
    engine: DbEngine,
    next_id: AtomicU64,
    resets: Arc<AtomicU64>,
}

#[async_trait]
impl BackendFactory for MockBackendFactory {
    async fn connect(&self) -> nest_dbproxy_parity::Result<Box<dyn BackendConnection>> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(Box::new(MockWireBackend {
            id,
            engine: self.engine,
            in_tx: false,
            failed_tx: false,
            resets: Arc::clone(&self.resets),
        }))
    }
}

#[tokio::test]
async fn multiplex_500_concurrent_clients_onto_5_backends_and_track_temp_table_pinning() {
    let metrics = ProxyMetrics::local();
    let resets = Arc::new(AtomicU64::new(0));
    let factory = Arc::new(MockBackendFactory {
        engine: DbEngine::Postgres,
        next_id: AtomicU64::new(0),
        resets: Arc::clone(&resets),
    });
    let mux = Arc::new(TransactionMultiplexer::new(
        MultiplexerConfig {
            engine: DbEngine::Postgres,
            max_connections: 5,
            checkout_timeout: Duration::from_secs(5),
        },
        factory,
        metrics.clone(),
    ));

    // (a) 500 concurrent client tasks running full transactions over 5 backend sockets.
    let mut handles = Vec::with_capacity(500);
    for idx in 0..500usize {
        let m = Arc::clone(&mux);
        handles.push(tokio::spawn(async move {
            let mut session = ClientSessionHandle::new();
            // Benign startup SET must be absorbed without pinning.
            m.execute_query(&mut session, "SET application_name = 'loadgen'")
                .await
                .expect("benign set");
            assert_eq!(session.pin_state(), SessionPinState::Multiplexed);
            assert!(!session.has_bound_backend());

            // BEGIN keeps backend socket bound ('T').
            let b = m.execute_query(&mut session, "BEGIN").await.expect("begin");
            assert!(session.has_bound_backend());

            // Statement inside transaction uses the exact same backend socket.
            let q = m
                .execute_query(&mut session, &format!("SELECT {idx}"))
                .await
                .expect("select");
            assert_eq!(q.backend_conn_id, b.backend_conn_id);

            // COMMIT yields ReadyForQuery('I') -> immediately reclaims backend socket.
            m.execute_query(&mut session, "COMMIT")
                .await
                .expect("commit");
            assert!(!session.has_bound_backend());
            m.disconnect_session(&mut session).await.expect("disc");
        }));
    }

    for h in handles {
        h.await
            .expect("client task must complete with 0 53300 errors");
    }

    assert!(
        mux.peak_backend_connections() <= 5,
        "peak backend connections {} exceeded cap 5",
        mux.peak_backend_connections()
    );
    assert!(mux.total_backend_connections_created() <= 5);
    assert_eq!(metrics.pinned_count("postgres", "temp_table"), 0);

    // Pinning test: CREATE TEMP TABLE pins session and increments counter == 1.
    let mut pin_session = ClientSessionHandle::new();
    mux.execute_query(&mut pin_session, "CREATE TEMP TABLE t_pin(x int)")
        .await
        .expect("create temp");
    assert_eq!(
        pin_session.pin_state(),
        SessionPinState::Pinned(PinReason::TempTable)
    );
    assert!(pin_session.has_bound_backend());
    assert_eq!(metrics.pinned_count("postgres", "temp_table"), 1);
    assert_eq!(metrics.active_pinned_count(), 1);

    // Disconnect issues DISCARD ALL and returns socket to warm pool.
    mux.disconnect_session(&mut pin_session)
        .await
        .expect("disconnect pinned");
    assert_eq!(metrics.active_pinned_count(), 0);
    assert_eq!(resets.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn pinning_inspector_covers_all_six_triggers_benign_sets_and_mysql_protocol() {
    let metrics = ProxyMetrics::local();
    let pg_inspector = PinningInspector::new(DbEngine::Postgres, metrics.clone());
    let mut norm = StartupParamNormalizer::new();

    // All 5 benign startup parameters absorbed without pinning.
    for benign in [
        "SET application_name = 'svc-api'",
        "SET client_encoding = 'UTF8'",
        "SET DateStyle = 'ISO, MDY'",
        "SET TimeZone = 'UTC'",
        "SET extra_float_digits = 3",
        "SET LOCAL work_mem = '64MB'",
        "SELECT pg_advisory_xact_lock(42)",
    ] {
        assert_eq!(
            pg_inspector.inspect_sql(benign, &mut norm),
            None,
            "{benign} must NOT pin"
        );
    }
    assert!(norm.absorbed_params().contains_key("application_name"));
    assert!(norm.absorbed_params().contains_key("timezone"));

    // All 6 pinning triggers detected accurately.
    assert_eq!(
        pg_inspector.inspect_sql("CREATE TEMPORARY TABLE scratch(a int)", &mut norm),
        Some(PinReason::TempTable)
    );
    assert_eq!(
        pg_inspector.inspect_sql("SELECT pg_advisory_lock(99)", &mut norm),
        Some(PinReason::AdvisoryLock)
    );
    assert_eq!(
        pg_inspector.inspect_sql("SELECT GET_LOCK('k', 5)", &mut norm),
        Some(PinReason::AdvisoryLock)
    );
    assert_eq!(
        pg_inspector.inspect_sql("LISTEN order_events", &mut norm),
        Some(PinReason::ListenNotify)
    );
    assert_eq!(
        pg_inspector.inspect_sql("SET search_path = custom_schema", &mut norm),
        Some(PinReason::SessionVariable)
    );
    assert_eq!(
        pg_inspector.inspect_sql("PREPARE p1 (int) AS SELECT $1", &mut norm),
        Some(PinReason::NamedPreparedStatement)
    );
    assert_eq!(
        pg_inspector.inspect_pg_parse("stmt_named"),
        Some(PinReason::NamedPreparedStatement)
    );
    assert_eq!(pg_inspector.inspect_pg_parse(""), None);
    assert_eq!(
        pg_inspector.inspect_sql("DECLARE cur1 CURSOR WITH HOLD FOR SELECT 1", &mut norm),
        Some(PinReason::WithHoldCursor)
    );

    // Wire codec round-trips for PG ReadyForQuery and MySQL OK/EOF.
    assert_eq!(
        decode_pg_ready_for_query(&build_pg_ready_for_query(PgTxStatus::Idle)).expect("I"),
        PgTxStatus::Idle
    );
    assert_eq!(
        decode_pg_ready_for_query(&build_pg_ready_for_query(PgTxStatus::InTransaction)).expect("T"),
        PgTxStatus::InTransaction
    );
    assert_eq!(
        decode_pg_ready_for_query(&build_pg_ready_for_query(PgTxStatus::FailedTransaction))
            .expect("E"),
        PgTxStatus::FailedTransaction
    );
    assert_eq!(
        decode_mysql_status_flags(&build_mysql_ok_packet(true)).expect("mysql tx"),
        (0x0001, true)
    );
    assert_eq!(
        decode_mysql_status_flags(&build_mysql_ok_packet(false)).expect("mysql idle"),
        (0x0002, false)
    );

    // MySQL multiplexer reclaims on in_trans == 0 and resets with COM_RESET_CONNECTION.
    let resets = Arc::new(AtomicU64::new(0));
    let mysql_mux = TransactionMultiplexer::new(
        MultiplexerConfig {
            engine: DbEngine::Mysql,
            max_connections: 2,
            checkout_timeout: Duration::from_secs(2),
        },
        Arc::new(MockBackendFactory {
            engine: DbEngine::Mysql,
            next_id: AtomicU64::new(0),
            resets: Arc::clone(&resets),
        }),
        metrics,
    );
    let mut s = ClientSessionHandle::new();
    mysql_mux.execute_query(&mut s, "BEGIN").await.expect("beg");
    assert!(s.has_bound_backend());
    mysql_mux
        .execute_query(&mut s, "COMMIT")
        .await
        .expect("com");
    assert!(!s.has_bound_backend());
    mysql_mux.observe_pg_parse(&mut s, "p_named");
    mysql_mux
        .execute_query(&mut s, "SELECT 1")
        .await
        .expect("pinned sel");
    assert!(s.has_bound_backend());
    mysql_mux.disconnect_session(&mut s).await.expect("disc");
    assert_eq!(resets.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn passwordless_oidc_auth_and_mid_session_scram_rotation_zero_reconnect() {
    let oidc_key = b"rds-proxy-oidc-test-secret-32byte".to_vec();
    let sts_key = b"rds-proxy-sts-test-secret-32bytes".to_vec();
    let sts = StsServiceImpl::new(StsConfig::new(
        "https://auth.penguintech.io",
        "nest-dataplane",
        oidc_key.clone(),
        sts_key,
    ));

    let secrets = Arc::new(HotRotatingSecretProvider::new(
        "r_tenant_slice",
        "initial-scram-pass-v1",
        b"salt-generation-01".to_vec(),
    ));
    let exchanger = IamCredentialExchanger::new(sts.clone(), secrets.clone());

    let tenant = Uuid::now_v7().hyphenated().to_string();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let jwt = sign_oidc_jwt(
        &OidcJwtClaims {
            sub: Uuid::now_v7().hyphenated().to_string(),
            iss: "https://auth.penguintech.io".to_string(),
            aud: "nest-dataplane".to_string(),
            iat: now,
            exp: now + 600,
            scope: "database:read database:write".to_string(),
            tenant: tenant.clone(),
            teams: vec![],
            roles: vec![],
        },
        &oidc_key,
    )
    .expect("sign jwt");

    // 1. Client authenticates with OIDC JWT (zero DB password knowledge).
    let auth = exchanger
        .authenticate_client(
            &ClientAuthCredential::OidcJwt {
                jwt: jwt.clone(),
                expected_tenant_uuid: tenant.clone(),
            },
            "database:write",
        )
        .expect("OIDC auth must succeed");
    assert_eq!(auth.tenant_uuid, tenant);

    // 2. First transaction checks out gen-1 SCRAM socket and verifies cryptographic proof.
    let auth_msg = "n=r_tenant_slice,r=nonce1,r=nonce1srv,s=c2FsdA==,i=4096,c=biws,r=nonce1srv";
    let sock_v1 = exchanger
        .checkout_upstream_socket(auth_msg)
        .expect("gen-1 socket");
    assert_eq!(sock_v1.secret_generation, 1);
    assert!(verify_scram_sha256_proof(
        &secrets.current_secret(),
        auth_msg,
        &sock_v1.proof.client_proof_b64
    )
    .expect("verify gen-1"));
    exchanger.release_upstream_socket(sock_v1);
    assert_eq!(exchanger.idle_socket_count(), 1);

    // 3. SkausWatch rotates upstream PG SCRAM password mid-session.
    let new_gen = secrets.rotate("rotated-scram-pass-v2", b"salt-generation-02".to_vec());
    assert_eq!(new_gen, 2);

    // 4. Client's next transaction seamlessly drains gen-1 idle socket and opens gen-2 socket.
    let sock_v2 = exchanger
        .checkout_upstream_socket(auth_msg)
        .expect("gen-2 socket");
    assert_eq!(sock_v2.secret_generation, 2);
    assert_eq!(exchanger.drained_old_gen_sockets_total(), 1);
    assert!(verify_scram_sha256_proof(
        &secrets.current_secret(),
        auth_msg,
        &sock_v2.proof.client_proof_b64
    )
    .expect("verify gen-2"));
    exchanger.release_upstream_socket(sock_v2);

    // 5. Also verify STS token & SPIFFE SVID auth paths + tenant mismatch denial.
    let creds = sts
        .mint_credentials(&tenant, "spiffe-worker", vec!["database:read".into()], 900)
        .expect("mint");
    assert!(exchanger
        .authenticate_client(
            &ClientAuthCredential::StsToken {
                token: creds.session_token,
                expected_tenant_uuid: tenant.clone(),
            },
            "database:read",
        )
        .is_ok());

    assert!(exchanger
        .authenticate_client(
            &ClientAuthCredential::SpiffeSvid {
                spiffe_id: "spiffe://penguintech.io/prod/app".to_string(),
                tenant_uuid: tenant.clone(),
                granted_scopes: vec!["database:read".to_string()],
            },
            "database:read",
        )
        .is_ok());

    assert!(exchanger
        .authenticate_client(
            &ClientAuthCredential::OidcJwt {
                jwt,
                expected_tenant_uuid: Uuid::now_v7().hyphenated().to_string(),
            },
            "database:read",
        )
        .is_err());
}

#[tokio::test]
async fn failover_shield_holds_50_queries_across_450ms_promotion_with_zero_disconnects() {
    let prober = Arc::new(StaticPrimaryProber::new(false));
    let shield = Arc::new(FailoverShield::new(
        "10.0.1.10:5432",
        FailoverShieldConfig::new(1500, 1024),
        prober.clone(),
    ));

    // Trigger failover via SQLSTATE 25006 degradation event.
    shield
        .handle_topology_event(TopologyEvent::PrimaryDegraded {
            reason: "SQLSTATE 25006 read_only_sql_transaction".to_string(),
        })
        .await
        .expect("begin failover");
    assert!(matches!(shield.phase(), PoolPhase::SwitchingOver { .. }));

    // While candidate is still in recovery (pg_is_in_recovery() == true), promotion fails closed.
    assert!(shield.complete_promotion("10.0.1.11:5432").await.is_err());

    // Launch 50 concurrent client queries that pause inside the bounded FIFO hold queue.
    let barrier = Arc::new(Barrier::new(51));
    let mut handles = Vec::with_capacity(50);
    for _ in 0..50 {
        let s = Arc::clone(&shield);
        let b = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            b.wait().await;
            s.acquire_primary_endpoint().await
        }));
    }

    barrier.wait().await;

    // Simulate 450 ms primary promotion outage window, then promote writable new primary.
    tokio::time::sleep(Duration::from_millis(450)).await;
    prober.set_writable(true);
    shield
        .handle_topology_event(TopologyEvent::CnpgCurrentPrimary {
            primary_endpoint: "10.0.1.11:5432".to_string(),
        })
        .await
        .expect("promotion must succeed");

    let mut completed = 0usize;
    for h in handles {
        let endpoint = h.await.expect("join").expect("held query must succeed");
        assert_eq!(endpoint, "10.0.1.11:5432");
        completed += 1;
    }
    assert_eq!(completed, 50, "all 50/50 held queries must complete");
    assert!(shield.held_checkouts_total() > 0);
    assert!(prober.probe_count() >= 2);

    // Bounded overflow test: max_hold_waiters = 2 rejects 3rd waiter with PG 53300 / Unavailable.
    let tiny = Arc::new(FailoverShield::new(
        "10.0.2.10:5432",
        FailoverShieldConfig::new(500, 2),
        Arc::new(StaticPrimaryProber::new(true)),
    ));
    tiny.begin_switchover("overflow-test");
    let t1 = Arc::clone(&tiny);
    let t2 = Arc::clone(&tiny);
    let h1 = tokio::spawn(async move { t1.acquire_primary_endpoint().await });
    let h2 = tokio::spawn(async move { t2.acquire_primary_endpoint().await });
    while tiny.queued_waiters() < 2 {
        tokio::task::yield_now().await;
    }
    let overflow = tiny
        .acquire_primary_endpoint()
        .await
        .expect_err("3rd waiter must fail fast");
    assert_eq!(overflow.pg_sqlstate(), "53300");
    assert_eq!(
        tonic::Status::from(overflow).code(),
        tonic::Code::Unavailable
    );
    assert_eq!(tiny.rejected_overflow_total(), 1);

    tiny.complete_promotion("10.0.2.11:5432")
        .await
        .expect("resume");
    assert_eq!(h1.await.expect("j1").expect("r1"), "10.0.2.11:5432");
    assert_eq!(h2.await.expect("j2").expect("r2"), "10.0.2.11:5432");
}

//! Comprehensive edge-case, wire-codec, and error-path verification across all
//! `nest-dbproxy-parity` modules ensuring fail-closed behavior and >=90% coverage.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use nest_dataplane_proto::nest::dataplane::v1::sts_service_server::StsService as _;
use nest_dataplane_proto::nest::dataplane::v1::{
    AssumeWithSpiffeSvidRequest, AssumeWithWebIdentityRequest, TenantContext,
};
use nest_dataplane_proto::API_VERSION_V1;
use nest_dbproxy_parity::authz_cache::{
    derive_route_pk, derive_tenant_pk, CacheKey, CacheLoader, GenGuardedRouteCache,
};
use nest_dbproxy_parity::cache::valkey_store::{
    parse_resp3_reply, CachedQueryResult, QueryCacheBypassReason, SharedValkeyFake,
    ValkeyBackend as _, ValkeyCacheConfig, ValkeyQueryCacheStore,
};
use nest_dbproxy_parity::config_bus::dbproxy_v1::config_service_server::ConfigService as _;
use nest_dbproxy_parity::config_bus::dbproxy_v1::GetConfigRequest;
use nest_dbproxy_parity::config_bus::{
    ConfigInvalidationSink, ConfigServiceImpl, ConfigUpdateEvent, InMemoryConfigStore,
    ProxyRuntimeStatus, ValkeyPubSubConfigWatcher, CHANNEL_CONFIG_UPDATED, HEADER_OIDC_SCOPES,
    HEADER_PEER_SPIFFE_ID,
};
use nest_dbproxy_parity::error::ParityError;
use nest_dbproxy_parity::graduation::{
    GraduationBackend, GraduationPhase, LiveGraduationController, ReplicationProgress,
};
use nest_dbproxy_parity::metrics::ProxyMetrics;
use nest_dbproxy_parity::protocol::flight_sql::{
    FlightAction, FlightDataFrame, FlightDescriptor, FlightSqlAdapter, FlightSqlExecutor,
    FlightTicket,
};
use nest_dbproxy_parity::protocol::mongo_opmsg::{
    enforce_tenant_db_prefix, MongoAuthMechanism, MongoAuthRequest, MongoOpMsgFrame,
    MongoOpMsgRouter,
};
use nest_dbproxy_parity::rds_proxy::{
    decode_mysql_status_flags, decode_pg_ready_for_query, verify_scram_sha256_proof,
    BackendConnection, BackendFactory, ClientAuthCredential, ClientSessionHandle, DbEngine,
    FailoverShield, FailoverShieldConfig, HotRotatingSecretProvider, IamCredentialExchanger,
    MultiplexerConfig, PinReason, PinningInspector, QueryOutcome, SecretProvider as _,
    SessionPinState, StartupParamNormalizer, StaticPrimaryProber, TopologyEvent,
    TransactionMultiplexer,
};
use nest_dbproxy_parity::routing::lag_monitor::LagGatedReplicaSelector;
use nest_dbproxy_parity::routing::red_green::{
    ActiveColor, ConsistencyPolicy, EndpointTarget, MultiWriteConfig, MultiWriteTarget,
    RedGreenConfig, RedGreenMultiWriteRouter, RedGreenTargetExecutor, RouteV3Config,
};
use nest_dbproxy_parity::sql_rbac::{
    AstSqlRbacExtractor, InMemoryRbacPolicyStore, PolicyRbacEvaluator, QualifiedRelation,
    SqlAuthContext, SqlDialectKind, SqlVerb, TableRbacRule, TenantRbacPolicy,
};
use nest_dbproxy_parity::sts::{sign_oidc_jwt, OidcJwtClaims, StsConfig, StsServiceImpl};
use tonic::{Code, Request, Status};
use uuid::Uuid;

#[test]
fn error_taxonomy_maps_every_variant_to_pg_mysql_and_grpc_codes() {
    let cases = vec![
        (
            ParityError::UnsupportedApiVersion("v9".into()),
            "22023",
            1064,
            Code::Unimplemented,
        ),
        (
            ParityError::Unauthenticated("bad".into()),
            "28P01",
            1045,
            Code::Unauthenticated,
        ),
        (
            ParityError::PermissionDenied("no".into()),
            "42501",
            1142,
            Code::PermissionDenied,
        ),
        (
            ParityError::InvalidArgument("inv".into()),
            "22023",
            1064,
            Code::InvalidArgument,
        ),
        (
            ParityError::NotFound("nf".into()),
            "3D000",
            1146,
            Code::NotFound,
        ),
        (
            ParityError::TooManyConnections("full".into()),
            "53300",
            1040,
            Code::Unavailable,
        ),
        (
            ParityError::FailoverTimeout("to".into()),
            "53300",
            1040,
            Code::Unavailable,
        ),
        (
            ParityError::ReadOnlyPrimary("ro".into()),
            "25006",
            1290,
            Code::Unavailable,
        ),
        (
            ParityError::Protocol("proto".into()),
            "08P01",
            1105,
            Code::Internal,
        ),
        (
            ParityError::Cache("cache".into()),
            "XX000",
            1105,
            Code::Internal,
        ),
        (
            ParityError::Backend("be".into()),
            "XX000",
            1105,
            Code::Internal,
        ),
        (
            ParityError::InvalidState("st".into()),
            "XX000",
            1105,
            Code::FailedPrecondition,
        ),
        (
            ParityError::Crypto("cr".into()),
            "XX000",
            1105,
            Code::Internal,
        ),
    ];

    for (err, pg, mysql, grpc) in cases {
        assert_eq!(err.pg_sqlstate(), pg);
        assert_eq!(err.mysql_error_code(), mysql);
        let pg_frame = err.to_pg_error_response();
        assert_eq!(pg_frame[0], b'E');
        let mysql_pkt = err.to_mysql_err_packet(3);
        assert_eq!(mysql_pkt[3], 3);
        assert_eq!(mysql_pkt[4], 0xFF);
        assert_eq!(Status::from(err).code(), grpc);
    }

    let metrics = ProxyMetrics::local();
    metrics.record_query_duration("postgres", 0.005);
    assert_eq!(metrics.latency_samples_total(), 1);
}

#[tokio::test]
async fn sql_rbac_ast_covers_complex_expressions_ddl_dml_and_deny_column_rules() {
    // Exercise deep AST walking across UPDATE..FROM, DELETE..USING, MERGE, CREATE VIEW/INDEX,
    // TABLE, VALUES, CASE, BETWEEN, IN (list), IS NULL, CAST, EXISTS, QualifiedWildcard,
    // COPY (SELECT ...), NestedJoin, and Generic dialect.
    let queries = [
        "UPDATE orders SET total = COALESCE(total, 0) + 1 FROM discounts d WHERE orders.id = d.order_id AND orders.total BETWEEN 1 AND 100 RETURNING orders.id",
        "UPDATE orders SET (a, b) = (1, 2) WHERE a IS NOT NULL AND b IS NULL",
        "DELETE FROM orders USING archive a WHERE orders.id = a.id AND orders.id IN (1, 2, 3) RETURNING *",
        "MERGE INTO orders o USING staging s ON o.id = s.id WHEN MATCHED THEN UPDATE SET total = s.total",
        "CREATE VIEW v_orders AS SELECT o.*, CASE WHEN o.total > 10 THEN CAST(o.total AS TEXT) ELSE 'low' END FROM (orders o JOIN items i ON o.id = i.order_id) WHERE EXISTS (SELECT 1 FROM flags f WHERE f.id = o.id)",
        "CREATE INDEX idx_orders_id ON public.orders (id)",
        "VALUES (1, 2), (3, 4)",
        "COPY (SELECT id FROM public.orders) TO STDOUT",
        "SHOW TABLES",
        "SET work_mem = '32MB'",
        "CREATE TABLE t_copy AS SELECT id FROM public.orders",
    ];
    for sql in queries {
        let ext = AstSqlRbacExtractor::extract(sql, SqlDialectKind::Postgres, "public").expect(sql);
        assert!(!ext.all_verbs.is_empty());
    }

    assert!(AstSqlRbacExtractor::extract("   ", SqlDialectKind::Generic, "public").is_err());
    assert!(AstSqlRbacExtractor::extract(
        "SELECT id FROM orders",
        SqlDialectKind::Generic,
        "public"
    )
    .is_ok());

    // Deny rule with specific denied_columns + suffix glob + tenant mismatch + invalidate_key.
    let tenant = Uuid::now_v7().hyphenated().to_string();
    let other = Uuid::now_v7().hyphenated().to_string();
    let store = Arc::new(InMemoryRbacPolicyStore::new());
    let key = store
        .upsert(
            &tenant,
            "r1",
            TenantRbacPolicy {
                tenant_uuid: tenant.clone(),
                rules: vec![
                    TableRbacRule {
                        schema: "*".to_string(),
                        table_pattern: "*_pii".to_string(),
                        verbs: BTreeSet::from([SqlVerb::Select]),
                        denied_columns: BTreeSet::from(["ssn".to_string()]),
                        is_deny: true,
                    },
                    TableRbacRule {
                        schema: "*".to_string(),
                        table_pattern: "*_pii".to_string(),
                        verbs: BTreeSet::from([SqlVerb::Select]),
                        denied_columns: BTreeSet::new(),
                        is_deny: false,
                    },
                ],
            },
        )
        .expect("upsert");

    let evaluator = PolicyRbacEvaluator::new(store.clone(), ProxyMetrics::local());
    let ctx = SqlAuthContext {
        tenant_uuid: tenant.clone(),
        route_id: "r1".to_string(),
        oidc_scopes: vec!["database:read".to_string()],
        default_schema: "public".to_string(),
        dialect: SqlDialectKind::Postgres,
    };

    assert!(evaluator
        .authorize_sql(&ctx, "SELECT id FROM users_pii")
        .await
        .is_ok());
    assert!(evaluator
        .authorize_sql(&ctx, "SELECT ssn FROM users_pii")
        .await
        .is_err());
    assert!(evaluator
        .authorize_sql(&ctx, "SELECT * FROM users_pii")
        .await
        .is_err());

    // Policy tenant mismatch fails closed.
    store
        .upsert(
            &tenant,
            "r1",
            TenantRbacPolicy {
                tenant_uuid: other,
                rules: vec![],
            },
        )
        .expect("upsert mismatch");
    evaluator.invalidate_key(&key);
    assert!(evaluator
        .authorize_sql(&ctx, "SELECT id FROM users_pii")
        .await
        .is_err());
}

#[tokio::test]
async fn sts_rejects_all_malformed_expired_tampered_jwt_and_spiffe_edge_cases() {
    let oidc_key = b"edge-oidc-secret-key-32bytes-xxxx".to_vec();
    let sts_key = b"edge-sts-secret-key-32bytes-xxxxx".to_vec();
    let sts = StsServiceImpl::new(StsConfig::new(
        "https://auth.penguintech.io",
        "nest-dataplane",
        oidc_key.clone(),
        sts_key,
    ));
    let tenant = Uuid::now_v7().hyphenated().to_string();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();

    // Malformed JWT forms.
    assert!(sts.validate_oidc_jwt("not.a.jwt.with.four").is_err());
    assert!(sts.validate_oidc_jwt("!!!.e30.e30").is_err());
    let rs256_jwt = format!(
        "{}.{}.{}",
        base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            br#"{"alg":"RS256"}"#
        ),
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, b"{}"),
        base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, b"sig"),
    );
    assert!(sts.validate_oidc_jwt(&rs256_jwt).is_err());

    let mut bad_claims = OidcJwtClaims {
        sub: "sub-1".to_string(),
        iss: "https://wrong.issuer".to_string(),
        aud: "nest-dataplane".to_string(),
        iat: now,
        exp: now + 300,
        scope: "query:read".to_string(),
        tenant: tenant.clone(),
        teams: vec![],
        roles: vec![],
    };
    // Wrong signature.
    let bad_sig = sign_oidc_jwt(&bad_claims, b"wrong-key").expect("sign");
    assert!(sts.validate_oidc_jwt(&bad_sig).is_err());
    // Wrong issuer.
    assert!(sts
        .validate_oidc_jwt(&sign_oidc_jwt(&bad_claims, &oidc_key).expect("s"))
        .is_err());
    // Wrong audience.
    bad_claims.iss = "https://auth.penguintech.io".to_string();
    bad_claims.aud = "wrong-aud".to_string();
    assert!(sts
        .validate_oidc_jwt(&sign_oidc_jwt(&bad_claims, &oidc_key).expect("s"))
        .is_err());
    // Expired.
    bad_claims.aud = "nest-dataplane".to_string();
    bad_claims.exp = now.saturating_sub(5);
    assert!(sts
        .validate_oidc_jwt(&sign_oidc_jwt(&bad_claims, &oidc_key).expect("s"))
        .is_err());
    // Non-canonical tenant.
    bad_claims.exp = now + 300;
    bad_claims.tenant = "not-a-uuid".to_string();
    assert!(sts
        .validate_oidc_jwt(&sign_oidc_jwt(&bad_claims, &oidc_key).expect("s"))
        .is_err());
    // Empty scope.
    bad_claims.tenant = tenant.clone();
    bad_claims.scope = "   ".to_string();
    assert!(sts
        .validate_oidc_jwt(&sign_oidc_jwt(&bad_claims, &oidc_key).expect("s"))
        .is_err());

    // Valid JWT requesting unauthorized resource_scope -> PermissionDenied.
    bad_claims.scope = "object:read".to_string();
    let valid_jwt = sign_oidc_jwt(&bad_claims, &oidc_key).expect("s");
    assert_eq!(
        sts.assume_with_web_identity(Request::new(AssumeWithWebIdentityRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: None,
            web_identity_token: valid_jwt.clone(),
            role_session_name: String::new(),
            ttl_secs: 300,
            resource_scopes: vec!["database:admin".to_string()],
        }))
        .await
        .expect_err("missing scope")
        .code(),
        Code::PermissionDenied
    );
    // Valid JWT with empty role_session_name and empty resource_scopes.
    assert!(sts
        .assume_with_web_identity(Request::new(AssumeWithWebIdentityRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: None,
            web_identity_token: valid_jwt,
            role_session_name: String::new(),
            ttl_secs: 300,
            resource_scopes: vec![],
        }))
        .await
        .is_ok());

    // Session token verification error paths.
    assert!(sts.verify_session_token("wrong_prefix").is_err());
    assert!(sts.verify_session_token("nsts_v1_nodot").is_err());
    assert!(sts.verify_session_token("nsts_v1_abc.!!!").is_err());

    // SPIFFE SVID error paths: missing identity, mismatch, bad trust domain, bad segments, missing tenant.
    assert_eq!(
        sts.assume_with_spiffe_svid(Request::new(AssumeWithSpiffeSvidRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(TenantContext {
                tenant_uuid: tenant.clone(),
                team_uuid: String::new(),
                principal_uuid: String::new(),
            }),
            spiffe_id: String::new(),
            ttl_secs: 600,
            resource_scopes: vec![],
        }))
        .await
        .expect_err("missing spiffe")
        .code(),
        Code::Unauthenticated
    );

    let mut mismatch = Request::new(AssumeWithSpiffeSvidRequest {
        api_version: API_VERSION_V1.to_string(),
        tenant: Some(TenantContext {
            tenant_uuid: tenant.clone(),
            team_uuid: String::new(),
            principal_uuid: String::new(),
        }),
        spiffe_id: "spiffe://penguintech.io/prod/a".to_string(),
        ttl_secs: 600,
        resource_scopes: vec![],
    });
    mismatch.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://penguintech.io/prod/b".parse().expect("h"),
    );
    assert_eq!(
        sts.assume_with_spiffe_svid(mismatch)
            .await
            .expect_err("mismatch")
            .code(),
        Code::PermissionDenied
    );

    // Bad SPIFFE path segments & trust domain.
    assert!(sts
        .assume_with_spiffe_svid(Request::new(AssumeWithSpiffeSvidRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(TenantContext {
                tenant_uuid: tenant.clone(),
                team_uuid: String::new(),
                principal_uuid: String::new(),
            }),
            spiffe_id: "spiffe://penguintech.io/only-one-seg".to_string(),
            ttl_secs: 600,
            resource_scopes: vec![],
        }))
        .await
        .is_err());
    assert!(sts
        .assume_with_spiffe_svid(Request::new(AssumeWithSpiffeSvidRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: None,
            spiffe_id: "spiffe://penguintech.io/prod/svc".to_string(),
            ttl_secs: 600,
            resource_scopes: vec![],
        }))
        .await
        .is_err());
    // Header-only SPIFFE SVID with empty body spiffe_id and default scopes.
    let mut header_only = Request::new(AssumeWithSpiffeSvidRequest {
        api_version: API_VERSION_V1.to_string(),
        tenant: Some(TenantContext {
            tenant_uuid: tenant,
            team_uuid: String::new(),
            principal_uuid: String::new(),
        }),
        spiffe_id: String::new(),
        ttl_secs: 0,
        resource_scopes: vec![],
    });
    header_only.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://penguintech.io/prod/hub-api".parse().expect("h"),
    );
    assert!(sts.assume_with_spiffe_svid(header_only).await.is_ok());
}

#[tokio::test]
async fn rds_proxy_wire_decoders_pinning_scram_and_failover_edge_paths() {
    // PG ReadyForQuery error branches.
    assert!(decode_pg_ready_for_query(&[b'Z', 0, 0]).is_err());
    assert!(decode_pg_ready_for_query(&[b'X', 0, 0, 0, 5, b'I']).is_err());
    assert!(decode_pg_ready_for_query(&[b'Z', 0, 0, 0, 4, b'I']).is_err());
    assert!(decode_pg_ready_for_query(&[b'Z', 0, 0, 0, 5, b'Q']).is_err());

    // MySQL EOF packet (0xFE) + multi-byte lenenc OK packet + malformed markers.
    let eof_in_tx = [5u8, 0, 0, 1, 0xFE, 0, 0, 0x01, 0x00];
    assert_eq!(
        decode_mysql_status_flags(&eof_in_tx).expect("eof"),
        (1, true)
    );
    let ok_2b_lenenc = [
        11u8, 0, 0, 1, 0x00, 0xFC, 0x01, 0x01, 0xFD, 1, 0, 0, 0x02, 0x00, 0,
    ];
    assert_eq!(
        decode_mysql_status_flags(&ok_2b_lenenc).expect("lenenc"),
        (2, false)
    );
    assert!(decode_mysql_status_flags(&[1, 0, 0, 1]).is_err());
    assert!(decode_mysql_status_flags(&[5, 0, 0, 1, 0xFF, 0, 0, 0, 0]).is_err());

    // PinningInspector edge cases.
    let metrics = ProxyMetrics::local();
    let inspector = PinningInspector::new(DbEngine::Postgres, metrics.clone());
    let mut norm = StartupParamNormalizer::new();
    assert_eq!(inspector.inspect_sql("   ", &mut norm), None);
    assert_eq!(
        inspector.inspect_sql("SET SESSION application_name TO 'app1'", &mut norm),
        None
    );
    assert_eq!(
        inspector.inspect_sql("SET TIME ZONE 'UTC'", &mut norm),
        None
    );
    assert_eq!(inspector.inspect_sql("SET NAMES 'utf8'", &mut norm), None);
    assert_eq!(
        inspector.inspect_sql("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE", &mut norm),
        None
    );
    assert_eq!(
        inspector.inspect_sql("DECLARE c1 CURSOR FOR SELECT 1", &mut norm),
        None
    );
    assert_eq!(
        inspector.inspect_sql("CREATE TABLE perm_tbl(id int)", &mut norm),
        None
    );
    assert_eq!(
        inspector.inspect_sql("UNLISTEN *", &mut norm),
        Some(PinReason::ListenNotify)
    );
    assert_eq!(
        inspector.inspect_sql("SET bad syntax ???", &mut norm),
        Some(PinReason::SessionVariable)
    );
    let mut st = SessionPinState::Multiplexed;
    assert_eq!(inspector.release_on_disconnect(&mut st), None);
    assert!(inspector.apply_pin(&mut st, PinReason::TempTable));
    assert!(!inspector.apply_pin(&mut st, PinReason::ListenNotify));
    assert!(inspector.release_on_disconnect(&mut st).is_some());

    // MultiplexerConfig::default, ClientSessionHandle::default, checkout timeout -> 53300.
    let _ = MultiplexerConfig::default();
    let mut sess = ClientSessionHandle::default();
    assert!(sess.normalizer().absorbed_params().is_empty());

    struct SlowBackend;
    #[async_trait]
    impl BackendConnection for SlowBackend {
        fn id(&self) -> u64 {
            1
        }
        async fn execute(&mut self, _sql: &str) -> nest_dbproxy_parity::Result<QueryOutcome> {
            Ok(QueryOutcome {
                wire_trailer: [b'Z', 0, 0, 0, 5, b'T'].to_vec(),
                payload: vec![],
                backend_conn_id: 1,
            })
        }
        async fn reset_session(&mut self, _cmd: &[u8]) -> nest_dbproxy_parity::Result<()> {
            Ok(())
        }
    }
    struct OneFactory;
    #[async_trait]
    impl BackendFactory for OneFactory {
        async fn connect(&self) -> nest_dbproxy_parity::Result<Box<dyn BackendConnection>> {
            Ok(Box::new(SlowBackend))
        }
    }
    let mux = TransactionMultiplexer::new(
        MultiplexerConfig {
            engine: DbEngine::Postgres,
            max_connections: 1,
            checkout_timeout: Duration::from_millis(20),
        },
        Arc::new(OneFactory),
        metrics,
    );
    mux.execute_query(&mut sess, "BEGIN").await.expect("hold 1");
    assert_eq!(mux.idle_backend_connections(), 0);
    let mut sess2 = ClientSessionHandle::new();
    let to_err = mux
        .execute_query(&mut sess2, "SELECT 1")
        .await
        .expect_err("must timeout with 53300");
    assert_eq!(to_err.pg_sqlstate(), "53300");

    // SCRAM & IAM exchanger edge cases.
    let sts = StsServiceImpl::new(StsConfig::new(
        "https://auth.penguintech.io",
        "nest",
        b"k1".to_vec(),
        b"k2".to_vec(),
    ));
    let secrets = Arc::new(HotRotatingSecretProvider::new("u", "p1", b"salt".to_vec()));
    let rx = secrets.subscribe();
    let exchanger = IamCredentialExchanger::new(sts.clone(), secrets.clone());
    assert!(verify_scram_sha256_proof(&secrets.current_secret(), "m", "!!!").is_err());

    let sock = exchanger.checkout_upstream_socket("m").expect("sock");
    secrets.rotate("p2", b"salt2".to_vec());
    assert!(rx.has_changed().expect("changed"));
    // Releasing an in-flight old-gen socket drains it rather than re-pooling.
    exchanger.release_upstream_socket(sock);
    assert_eq!(exchanger.idle_socket_count(), 0);
    assert_eq!(exchanger.drained_old_gen_sockets_total(), 1);
    let sock2 = exchanger.checkout_upstream_socket("m").expect("sock2");
    exchanger.release_upstream_socket(sock2);
    secrets.rotate("p3", b"salt3".to_vec());
    assert_eq!(exchanger.drain_stale_idle_sockets(), 1);

    let t = Uuid::now_v7().hyphenated().to_string();
    assert!(exchanger
        .authenticate_client(
            &ClientAuthCredential::SpiffeSvid {
                spiffe_id: "spiffe://evil/a/b".to_string(),
                tenant_uuid: t.clone(),
                granted_scopes: vec!["database:read".to_string()],
            },
            "database:read",
        )
        .is_err());
    assert!(exchanger
        .authenticate_client(
            &ClientAuthCredential::SpiffeSvid {
                spiffe_id: "spiffe://penguintech.io/prod/app".to_string(),
                tenant_uuid: t.clone(),
                granted_scopes: vec!["database:read".to_string()],
            },
            "database:write",
        )
        .is_err());

    // FailoverShield default/from_env, timeout, and EndpointSliceUpdate / ConfigPrimarySwitch.
    let _ = FailoverShieldConfig::default();
    let _ = FailoverShieldConfig::from_env();
    let shield = FailoverShield::new(
        "10.0.0.1:5432",
        FailoverShieldConfig::new(500, 16),
        Arc::new(StaticPrimaryProber::new(true)),
    );
    assert_eq!(shield.current_primary().as_deref(), Some("10.0.0.1:5432"));
    shield
        .handle_topology_event(TopologyEvent::EndpointSliceUpdate {
            primary_endpoint: "10.0.0.2:5432".to_string(),
        })
        .await
        .expect("es update");
    shield
        .handle_topology_event(TopologyEvent::ConfigPrimarySwitch {
            primary_endpoint: "10.0.0.3:5432".to_string(),
        })
        .await
        .expect("cfg switch");
    assert_eq!(shield.current_primary().as_deref(), Some("10.0.0.3:5432"));
    shield.begin_switchover("timeout-test");
    assert!(shield.current_primary().is_none());
    let timeout_err = shield
        .acquire_primary_endpoint()
        .await
        .expect_err("must timeout after 500ms");
    assert_eq!(timeout_err.pg_sqlstate(), "53300");
}

#[tokio::test]
async fn cache_config_bus_red_green_graduation_and_protocol_edge_paths() {
    // CacheKey + GenGuardedRouteCache capacity eviction & scope_denied predicate.
    struct MapLoader(HashMap<CacheKey, bool>);
    #[async_trait]
    impl CacheLoader<CacheKey, bool> for MapLoader {
        async fn load(&self, key: &CacheKey) -> nest_dbproxy_parity::Result<Option<bool>> {
            Ok(self.0.get(key).copied())
        }
    }
    let _ = GenGuardedRouteCache::<CacheKey, bool>::seed_limit_from_env();
    let u = Uuid::now_v7();
    let mut m = HashMap::new();
    let mut keys = Vec::new();
    for i in 0..40 {
        let k = CacheKey::new(derive_tenant_pk(u), derive_route_pk(u, &format!("r-{i}")));
        m.insert(k, i == 0);
        keys.push(k);
    }
    let cache = GenGuardedRouteCache::new(Arc::new(MapLoader(m)), 16, 16, ProxyMetrics::local());
    for k in &keys {
        let _ = cache.ensure_loaded(k).await.expect("load");
    }
    // Memo hit path and scope_denied path.
    assert_eq!(
        cache.ensure_loaded(&keys[0]).await.expect("hit"),
        Some(true)
    );
    assert!(cache.authorize(&keys[1], |&v| v).await.is_err());

    // ConfigBus edge paths.
    let store = Arc::new(InMemoryConfigStore::default());
    let mut sub = store.subscribe();
    store.publish_event(ConfigUpdateEvent {
        channel: CHANNEL_CONFIG_UPDATED.to_string(),
        config_key: "routes".to_string(),
        tenant_uuid: None,
    });
    assert!(sub.try_recv().is_ok());

    let runtime = Arc::new(ProxyRuntimeStatus::default());
    let cfg_svc = ConfigServiceImpl::new(store.clone(), runtime);
    let mut req = Request::new(GetConfigRequest {
        api_version: API_VERSION_V1.to_string(),
        config_key: "cache".to_string(),
    });
    req.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://penguintech.io/prod/hub-api".parse().expect("h"),
    );
    req.metadata_mut()
        .insert(HEADER_OIDC_SCOPES, "*:admin".parse().expect("h"));
    let missing = cfg_svc.get_config(req).await.expect("ok").into_inner();
    assert_eq!(missing.status, "error");

    struct NoopSink;
    impl ConfigInvalidationSink for NoopSink {
        fn on_config_event(&self, _event: &ConfigUpdateEvent) {}
    }
    let watcher = ValkeyPubSubConfigWatcher::new(
        "nest:dbproxy",
        store,
        Arc::new(NoopSink),
        Duration::from_millis(10),
    );
    assert_eq!(watcher.poll_interval(), Duration::from_millis(50));
    assert!(watcher.handle_pubsub_message(CHANNEL_CONFIG_UPDATED, "  "));

    // Valkey store edge paths: corrupt JSON, outage on store/invalidate, RESP3 error replies.
    assert!(parse_resp3_reply("", None).is_err());
    assert_eq!(parse_resp3_reply("$-1\r\n", None).expect("nil"), None);
    assert!(parse_resp3_reply("$bad\r\n", None).is_err());
    assert!(parse_resp3_reply("?bad\r\n", None).is_err());
    let fake = Arc::new(SharedValkeyFake::default());
    let vmetrics = ProxyMetrics::local();
    let vstore =
        ValkeyQueryCacheStore::new(fake.clone(), ValkeyCacheConfig::default(), vmetrics.clone());
    let rel = QualifiedRelation {
        catalog: None,
        schema: "public".to_string(),
        table: "orders".to_string(),
    };
    let k = CacheKey::new(derive_tenant_pk(u), derive_route_pk(u, "v"));
    let raw_key =
        nest_dbproxy_parity::build_query_cache_key(k.tenant_pk, k.route_pk, "SELECT 1", "h", b"");
    fake.set_with_tags(&raw_key, b"{corrupt", 60, &[])
        .await
        .expect("set corrupt");
    assert!(vstore
        .lookup(k.tenant_pk, k.route_pk, "SELECT 1", "h", b"")
        .await
        .is_none());
    fake.set_outage(true);
    vstore
        .store(
            k.tenant_pk,
            k.route_pk,
            "SELECT 1",
            "h",
            b"",
            std::slice::from_ref(&rel),
            &CachedQueryResult {
                payload: vec![1],
                row_count: 1,
            },
        )
        .await;
    assert_eq!(
        vstore
            .invalidate_on_write(1, k.tenant_pk, k.route_pk, &[rel])
            .await,
        0
    );
    assert!(vmetrics.qcache_errors_total() >= 3);
    let parsed_upd = vstore
        .parse_sql("DELETE FROM orders", SqlDialectKind::Postgres, "public")
        .await
        .expect("parse");
    assert_eq!(
        vstore.check_bypass(1, false, &parsed_upd),
        Some(QueryCacheBypassReason::WriteStatement)
    );
    let _ = LagGatedReplicaSelector::max_lag_ms_from_env();
    let sel = LagGatedReplicaSelector::new("p", "10.0.0.1:5432", vec![], 5000);
    assert!(!sel.update_replica_lag("missing", 10, true));

    // RedGreen & Graduation error branches.
    assert_eq!(ActiveColor::Blue.opposite(), ActiveColor::Green);
    assert_eq!(ActiveColor::Green.opposite(), ActiveColor::Blue);

    struct DummyExec;
    #[async_trait]
    impl RedGreenTargetExecutor for DummyExec {
        async fn execute_read(&self, _: &str, _: &str) -> nest_dbproxy_parity::Result<Vec<u8>> {
            Ok(b"ok".to_vec())
        }
        async fn execute_write(&self, _: &str, _: &str) -> nest_dbproxy_parity::Result<Vec<u8>> {
            Ok(b"ok".to_vec())
        }
    }
    let legacy_cfg = RouteV3Config {
        route_id: "legacy".to_string(),
        protocol: "postgresql".to_string(),
        tenant: u.hyphenated().to_string(),
        primary: EndpointTarget {
            name: "p".to_string(),
            backend: "10.0.0.1".to_string(),
            port: 5432,
            max_connections: 10,
        },
        blue_green: None,
        multi_write: Some(MultiWriteConfig {
            enabled: true,
            write_targets: vec![MultiWriteTarget {
                name: "t1".to_string(),
                backend: "10.0.0.1".to_string(),
                port: 5432,
                max_connections: 10,
                authoritative: false,
            }],
            consistency_policy: ConsistencyPolicy::BestEffort,
        }),
    };
    let shield = Arc::new(FailoverShield::new(
        "10.0.0.1:5432",
        FailoverShieldConfig::new(500, 8),
        Arc::new(StaticPrimaryProber::new(false)),
    ));
    let rg = Arc::new(RedGreenMultiWriteRouter::new(
        legacy_cfg,
        shield.clone(),
        Arc::new(DummyExec),
        ProxyMetrics::local(),
    ));
    assert_eq!(rg.active_primary_endpoint().addr(), "10.0.0.1:5432");
    assert!(rg.standby_endpoint().is_none());
    assert_eq!(rg.execute_read("SELECT 1").await.expect("r"), b"ok");
    // 0 authoritative targets -> InvalidState.
    assert!(rg.execute_write("INSERT 1").await.is_err());
    // switch_active_color without blue_green -> InvalidState.
    assert!(rg.switch_active_color(ActiveColor::Green).await.is_err());

    // Graduation without blue_green & lag timeout rollback.
    struct HighLagGrad;
    #[async_trait]
    impl GraduationBackend for HighLagGrad {
        async fn start_replication(&self, _: &str, _: &str) -> nest_dbproxy_parity::Result<()> {
            Ok(())
        }
        async fn poll_progress(&self) -> nest_dbproxy_parity::Result<ReplicationProgress> {
            Ok(ReplicationProgress {
                sent_lsn: 10,
                replay_lsn: 1,
                lag_bytes: 999_999,
            })
        }
        async fn set_blue_read_only(&self, _: bool) -> nest_dbproxy_parity::Result<()> {
            Ok(())
        }
        async fn drain_lsn_and_sync_sequences(
            &self,
        ) -> nest_dbproxy_parity::Result<ReplicationProgress> {
            Ok(ReplicationProgress {
                sent_lsn: 10,
                replay_lsn: 10,
                lag_bytes: 0,
            })
        }
    }
    let grad_no_bg = LiveGraduationController::new(
        rg.clone(),
        shield.clone(),
        Arc::new(HighLagGrad),
        Duration::from_millis(1),
        2,
    );
    assert!(grad_no_bg.graduate_to_dedicated().await.is_err());

    let bg_cfg = RouteV3Config {
        blue_green: Some(RedGreenConfig {
            blue: EndpointTarget {
                name: "b".to_string(),
                backend: "10.0.0.1".to_string(),
                port: 5432,
                max_connections: 10,
            },
            green: EndpointTarget {
                name: "g".to_string(),
                backend: "10.0.0.2".to_string(),
                port: 5432,
                max_connections: 10,
            },
            active: ActiveColor::Blue,
            shadow_read_diff: false,
        }),
        multi_write: None,
        ..rg.current_config()
    };
    let rg2 = Arc::new(RedGreenMultiWriteRouter::new(
        bg_cfg,
        shield.clone(),
        Arc::new(DummyExec),
        ProxyMetrics::local(),
    ));
    // Switch fails because StaticPrimaryProber::new(false) rejects green.
    assert!(rg2.switch_active_color(ActiveColor::Green).await.is_err());
    let grad_high_lag = LiveGraduationController::new(
        rg2,
        shield,
        Arc::new(HighLagGrad),
        Duration::from_millis(1),
        2,
    );
    assert!(grad_high_lag.graduate_to_dedicated().await.is_err());
    assert_eq!(grad_high_lag.phase(), GraduationPhase::RolledBack);

    // Mongo OP_MSG & Flight SQL error paths.
    assert!(MongoOpMsgFrame::decode(&[0u8; 4]).is_err());
    let mut bad_len = MongoOpMsgFrame::encode(1, 0, 0, b"{}");
    bad_len[0] = 99;
    assert!(MongoOpMsgFrame::decode(&bad_len).is_err());
    let mut bad_sec = MongoOpMsgFrame::encode(1, 0, 0, b"{}");
    bad_sec[20] = 2;
    assert!(MongoOpMsgFrame::decode(&bad_sec).is_err());
    let t_str = u.hyphenated().to_string();
    assert!(enforce_tenant_db_prefix(&t_str, &format!("t_{}_bad!db", u.simple())).is_err());

    let sts2 = StsServiceImpl::new(StsConfig::new(
        "https://auth.penguintech.io",
        "nest",
        b"k1".to_vec(),
        b"k2".to_vec(),
    ));
    let mrouter = MongoOpMsgRouter::new(
        sts2,
        nest_dbproxy_parity::UpstreamSecret {
            generation: 1,
            username: "u".to_string(),
            password: zeroize::Zeroizing::new("p".to_string()),
            salt: b"s".to_vec(),
            iterations: 4096,
        },
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let no_doc_jwt = sign_oidc_jwt(
        &OidcJwtClaims {
            sub: "s".to_string(),
            iss: "https://auth.penguintech.io".to_string(),
            aud: "nest".to_string(),
            iat: now,
            exp: now + 300,
            scope: "object:read".to_string(),
            tenant: t_str.clone(),
            teams: vec![],
            roles: vec![],
        },
        b"k1",
    )
    .expect("jwt");
    assert!(mrouter
        .authorize_request(&MongoAuthRequest {
            tenant_uuid: t_str.clone(),
            target_db: format!("t_{}_app", u.simple()),
            mechanism: MongoAuthMechanism::MongoDbOidc { jwt: no_doc_jwt },
        })
        .is_err());

    struct NoopFlight;
    #[async_trait]
    impl FlightSqlExecutor for NoopFlight {
        async fn plan_flight(
            &self,
            _: &FlightDescriptor,
        ) -> nest_dbproxy_parity::Result<(Bytes, i64, i64)> {
            Ok((Bytes::new(), 0, 0))
        }
        async fn execute_flight(
            &self,
            _: &FlightDescriptor,
        ) -> nest_dbproxy_parity::Result<Vec<FlightDataFrame>> {
            Ok(vec![])
        }
    }
    let flight = FlightSqlAdapter::new(Arc::new(NoopFlight));
    assert!(flight
        .get_flight_info(FlightDescriptor {
            tenant_uuid: t_str.clone(),
            resource_uuid: "r".to_string(),
            sql: "  ".to_string(),
        })
        .await
        .is_err());
    assert!(flight
        .do_get(
            &t_str,
            &FlightTicket {
                ticket_bytes: b"bad-json".to_vec(),
            },
        )
        .await
        .is_err());
    assert!(flight
        .do_action(FlightAction::CreatePreparedStatement {
            tenant_uuid: t_str,
            resource_uuid: "r".to_string(),
            sql: "".to_string(),
        })
        .is_err());
    assert!(flight
        .do_action(FlightAction::ClosePreparedStatement {
            handle: "  ".to_string(),
        })
        .is_err());
}

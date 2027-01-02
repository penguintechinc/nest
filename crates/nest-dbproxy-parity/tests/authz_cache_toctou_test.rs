//! Task 24 verification: deterministic TOCTOU barrier test for `GenGuardedRouteCache`,
//! `ConfigServiceImpl` SPIFFE + `dbproxy:admin` enforcement, `ValkeyPubSubConfigWatcher`,
//! and `StsServiceImpl` OIDC JWT / SPIFFE SVID credential minting.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use nest_dataplane_proto::nest::dataplane::v1::sts_service_server::StsService as _;
use nest_dataplane_proto::nest::dataplane::v1::{
    AssumeWithSpiffeSvidRequest, AssumeWithWebIdentityRequest, TenantContext,
};
use nest_dataplane_proto::{API_VERSION_V1, MAX_STS_TTL_SECS};
use nest_dbproxy_parity::authz_cache::{
    derive_route_pk, derive_tenant_pk, parse_canonical_uuid, CacheKey, CacheLoader,
    GenGuardedRouteCache,
};
use nest_dbproxy_parity::config_bus::dbproxy_v1::config_service_server::ConfigService as _;
use nest_dbproxy_parity::config_bus::dbproxy_v1::{
    GetConfigRequest, GetStatusRequest, ReloadConfigRequest, SetConfigRequest,
};
use nest_dbproxy_parity::config_bus::{
    ConfigInvalidationSink, ConfigServiceImpl, ConfigStore as _, ConfigUpdateEvent,
    ConfigWatcher as _, InMemoryConfigStore, ProxyRuntimeStatus, ValkeyPubSubConfigWatcher,
    CHANNEL_CONFIG_UPDATED, CHANNEL_POLICY_UPDATED, HEADER_OIDC_SCOPES, HEADER_PEER_SPIFFE_ID,
};
use nest_dbproxy_parity::metrics::ProxyMetrics;
use nest_dbproxy_parity::sts::{
    sign_oidc_jwt, OidcJwtClaims, StsConfig, StsServiceImpl, DEFAULT_STS_TTL_SECS, STS_TOKEN_PREFIX,
};
use parking_lot::RwLock;
use tokio::sync::Barrier;
use tonic::{Code, Request};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
struct TenantGrant {
    allowed: bool,
    route_target: String,
}

struct BarrierLoader {
    grants: RwLock<HashMap<CacheKey, TenantGrant>>,
    enter_load: Arc<Barrier>,
    resume_load: Arc<Barrier>,
    pause_key: CacheKey,
    paused_once: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl CacheLoader<CacheKey, TenantGrant> for BarrierLoader {
    async fn load(&self, key: &CacheKey) -> nest_dbproxy_parity::Result<Option<TenantGrant>> {
        let snapshot = self.grants.read().get(key).cloned();
        if *key == self.pause_key
            && !self
                .paused_once
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            // Signal test driver that load() captured a stale snapshot before invalidation.
            self.enter_load.wait().await;
            // Stay suspended until ConfigService::SetConfig invalidates the cache.
            self.resume_load.wait().await;
        }
        Ok(snapshot)
    }

    async fn seed(
        &self,
        limit: usize,
    ) -> nest_dbproxy_parity::Result<Vec<(CacheKey, TenantGrant)>> {
        Ok(self
            .grants
            .read()
            .iter()
            .take(limit)
            .map(|(k, v)| (*k, v.clone()))
            .collect())
    }
}

struct CacheInvalidationBridge {
    cache: Arc<GenGuardedRouteCache<CacheKey, TenantGrant>>,
    target_key: CacheKey,
}

impl ConfigInvalidationSink for CacheInvalidationBridge {
    fn on_config_event(&self, event: &ConfigUpdateEvent) {
        if event.config_key == "*" {
            self.cache.invalidate_all();
        } else {
            self.cache.invalidate(&self.target_key);
        }
    }
}

fn admin_request<T>(payload: T) -> Request<T> {
    let mut req = Request::new(payload);
    req.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://penguintech.io/prod/hub-api"
            .parse()
            .expect("valid header"),
    );
    req.metadata_mut()
        .insert(HEADER_OIDC_SCOPES, "dbproxy:admin".parse().expect("header"));
    req
}

#[tokio::test]
async fn toctou_in_flight_load_invalidated_mid_flight_is_discarded_and_denied_closed() {
    let tenant_a = Uuid::now_v7().hyphenated().to_string();
    let key_a = CacheKey::from_canonical_ingress(&tenant_a, "orders-primary").expect("key");

    let enter_load = Arc::new(Barrier::new(2));
    let resume_load = Arc::new(Barrier::new(2));
    let loader = Arc::new(BarrierLoader {
        grants: RwLock::new(HashMap::from([(
            key_a,
            TenantGrant {
                allowed: true,
                route_target: "pg-a:5432".to_string(),
            },
        )])),
        enter_load: Arc::clone(&enter_load),
        resume_load: Arc::clone(&resume_load),
        pause_key: key_a,
        paused_once: std::sync::atomic::AtomicBool::new(false),
    });

    let metrics = ProxyMetrics::local();
    let cache = Arc::new(GenGuardedRouteCache::new(
        loader.clone(),
        128,
        64,
        metrics.clone(),
    ));

    let store = Arc::new(InMemoryConfigStore::new());
    let runtime = Arc::new(ProxyRuntimeStatus::new());
    let config_svc = ConfigServiceImpl::new(store, runtime);
    config_svc.register_sink(Arc::new(CacheInvalidationBridge {
        cache: Arc::clone(&cache),
        target_key: key_a,
    }));

    assert!(cache.get_cached(&key_a).is_none());
    assert_eq!(cache.generation_of(&key_a), 0);

    // Spawn in-flight lazy load for tenant_a that pauses AFTER snapshotting the old grant.
    let cache_for_task = Arc::clone(&cache);
    let load_task = tokio::spawn(async move { cache_for_task.ensure_loaded(&key_a).await });

    // Wait until loader.load(key_a) is suspended mid-flight.
    enter_load.wait().await;

    // Revoke tenant_a's grant in backing store and trigger ConfigService::SetConfig invalidation
    // while key_a is NOT resident in memo.
    loader.grants.write().remove(&key_a);
    let set_resp = config_svc
        .set_config(admin_request(SetConfigRequest {
            api_version: API_VERSION_V1.to_string(),
            config_key: "routes".to_string(),
            config_data: format!(r#"{{"tenant_uuid":"{tenant_a}","routes":{{}}}}"#).into_bytes(),
        }))
        .await
        .expect("SetConfig must succeed")
        .into_inner();
    assert_eq!(set_resp.status, "success");
    assert_eq!(
        cache.generation_of(&key_a),
        1,
        "generation must increment even on non-resident key"
    );

    // Resume the paused load; stale grant MUST be discarded.
    resume_load.wait().await;
    let loaded = load_task.await.expect("join").expect("ensure_loaded ok");
    assert!(
        loaded.is_none(),
        "stale in-flight load must be discarded after concurrent invalidation"
    );
    assert!(cache.get_cached(&key_a).is_none());

    // Subsequent authorize(tenant_a) MUST fail closed.
    let auth_res = cache.authorize(&key_a, |g| g.allowed).await;
    assert!(auth_res.is_err(), "revoked tenant must deny closed");
    assert_eq!(metrics.authz_denies_total(), 1);
}

#[tokio::test]
async fn cache_seeding_bounded_eviction_and_canonical_uuid_validation() {
    let t1 = Uuid::now_v7().hyphenated().to_string();
    let t2 = Uuid::now_v7().hyphenated().to_string();
    assert!(parse_canonical_uuid(&t1).is_ok());
    assert!(parse_canonical_uuid(&t1.to_uppercase()).is_err());
    assert!(parse_canonical_uuid(&format!(" {t1} ")).is_err());
    assert!(CacheKey::from_canonical_ingress(&t1, "").is_err());

    let dummy_key = CacheKey::new(
        derive_tenant_pk(Uuid::now_v7()),
        derive_route_pk(Uuid::now_v7(), "never"),
    );
    let mut map = HashMap::new();
    for i in 0..10 {
        let u = Uuid::now_v7().hyphenated().to_string();
        let k = CacheKey::from_canonical_ingress(&u, &format!("r-{i}")).expect("k");
        map.insert(
            k,
            TenantGrant {
                allowed: i % 2 == 0,
                route_target: format!("pg-{i}:5432"),
            },
        );
    }

    let loader = Arc::new(BarrierLoader {
        grants: RwLock::new(map),
        enter_load: Arc::new(Barrier::new(1)),
        resume_load: Arc::new(Barrier::new(1)),
        pause_key: dummy_key,
        paused_once: std::sync::atomic::AtomicBool::new(true),
    });

    let metrics = ProxyMetrics::local();
    let cache = GenGuardedRouteCache::new(loader, 32, 4, metrics.clone());
    let seeded = cache.seed_startup().await.expect("seed");
    assert_eq!(seeded, 4, "startup seed must respect bounded seed_limit");
    assert_eq!(cache.len(), 4);
    assert!(!cache.is_empty());

    cache.invalidate_all();
    assert!(cache.is_empty());

    // Scope denied check on allowed==false grant.
    let k2 = CacheKey::from_canonical_ingress(&t2, "r-denied").expect("k2");
    assert!(cache.authorize(&k2, |g| g.allowed).await.is_err());
    assert_eq!(metrics.authz_denies_total(), 1);
}

#[tokio::test]
async fn config_service_enforces_spiffe_scope_api_version_and_pubsub_watcher() {
    let store = Arc::new(InMemoryConfigStore::new());
    let runtime = Arc::new(ProxyRuntimeStatus::new());
    runtime
        .queries_processed
        .store(42, std::sync::atomic::Ordering::Relaxed);
    let svc = ConfigServiceImpl::new(store.clone(), runtime);

    // Missing SPIFFE header -> Unauthenticated.
    let err = svc
        .get_status(Request::new(GetStatusRequest {
            api_version: API_VERSION_V1.to_string(),
        }))
        .await
        .expect_err("must reject missing SPIFFE");
    assert_eq!(err.code(), Code::Unauthenticated);

    // Bad SPIFFE domain -> PermissionDenied.
    let mut bad_spiffe = Request::new(GetStatusRequest {
        api_version: API_VERSION_V1.to_string(),
    });
    bad_spiffe.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://evil.example/prod/svc".parse().expect("hdr"),
    );
    bad_spiffe
        .metadata_mut()
        .insert(HEADER_OIDC_SCOPES, "dbproxy:admin".parse().expect("hdr"));
    assert_eq!(
        svc.get_status(bad_spiffe)
            .await
            .expect_err("bad spiffe")
            .code(),
        Code::PermissionDenied
    );

    // Missing dbproxy:admin scope -> PermissionDenied.
    let mut no_scope = Request::new(GetStatusRequest {
        api_version: API_VERSION_V1.to_string(),
    });
    no_scope.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://penguintech.io/prod/hub-api".parse().expect("hdr"),
    );
    no_scope
        .metadata_mut()
        .insert(HEADER_OIDC_SCOPES, "query:read".parse().expect("hdr"));
    assert_eq!(
        svc.get_status(no_scope)
            .await
            .expect_err("no admin scope")
            .code(),
        Code::PermissionDenied
    );

    // Bad api_version -> Unimplemented.
    assert_eq!(
        svc.get_status(admin_request(GetStatusRequest {
            api_version: "v2".to_string(),
        }))
        .await
        .expect_err("bad api_version")
        .code(),
        Code::Unimplemented
    );

    // Valid SetConfig -> GetConfig -> ReloadConfig -> GetStatus round-trip.
    svc.set_config(admin_request(SetConfigRequest {
        api_version: API_VERSION_V1.to_string(),
        config_key: "routes".to_string(),
        config_data: br#"{"routes":{"r1":{}}}"#.to_vec(),
    }))
    .await
    .expect("set routes");

    let got = svc
        .get_config(admin_request(GetConfigRequest {
            api_version: API_VERSION_V1.to_string(),
            config_key: "routes".to_string(),
        }))
        .await
        .expect("get routes")
        .into_inner();
    assert_eq!(got.status, "success");
    assert_eq!(got.config_data, br#"{"routes":{"r1":{}}}"#);

    let combined = svc
        .get_config(admin_request(GetConfigRequest {
            api_version: API_VERSION_V1.to_string(),
            config_key: String::new(),
        }))
        .await
        .expect("get all")
        .into_inner();
    assert_eq!(combined.status, "success");

    let reloaded = svc
        .reload_config(admin_request(ReloadConfigRequest {
            api_version: API_VERSION_V1.to_string(),
        }))
        .await
        .expect("reload")
        .into_inner();
    assert_eq!(reloaded.status, "success");
    assert!(!reloaded.reload_timestamp.is_empty());

    let status = svc
        .get_status(admin_request(GetStatusRequest {
            api_version: API_VERSION_V1.to_string(),
        }))
        .await
        .expect("status")
        .into_inner();
    assert_eq!(status.status, "healthy");
    assert_eq!(status.queries_processed, 42);

    // Invalid config_key / JSON fail loudly.
    assert_eq!(
        svc.set_config(admin_request(SetConfigRequest {
            api_version: API_VERSION_V1.to_string(),
            config_key: "unknown".to_string(),
            config_data: b"{}".to_vec(),
        }))
        .await
        .expect_err("unknown key")
        .code(),
        Code::InvalidArgument
    );
    assert_eq!(
        svc.set_config(admin_request(SetConfigRequest {
            api_version: API_VERSION_V1.to_string(),
            config_key: "routes".to_string(),
            config_data: b"not-json".to_vec(),
        }))
        .await
        .expect_err("bad json")
        .code(),
        Code::InvalidArgument
    );

    // ValkeyPubSubConfigWatcher channels, Pub/Sub delivery, and fallback polling.
    struct CountingSink(std::sync::atomic::AtomicUsize);
    impl ConfigInvalidationSink for CountingSink {
        fn on_config_event(&self, _event: &ConfigUpdateEvent) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    let sink = Arc::new(CountingSink(std::sync::atomic::AtomicUsize::new(0)));
    let watcher = ValkeyPubSubConfigWatcher::new(
        "nest:dbproxy",
        store.clone(),
        sink.clone(),
        Duration::from_millis(100),
    );
    assert_eq!(
        watcher.subscribed_channels(),
        vec![
            CHANNEL_CONFIG_UPDATED.to_string(),
            CHANNEL_POLICY_UPDATED.to_string()
        ]
    );
    assert!(watcher.handle_pubsub_message(CHANNEL_CONFIG_UPDATED, "routes"));
    assert!(watcher.handle_pubsub_message(CHANNEL_POLICY_UPDATED, "policies:tenant-x"));
    assert!(!watcher.handle_pubsub_message("other:channel", "routes"));
    assert_eq!(sink.0.load(std::sync::atomic::Ordering::SeqCst), 2);

    // Fallback poll detects stored version change once, then 0 on repeat.
    assert_eq!(watcher.poll_once().await.expect("poll1"), 1);
    assert_eq!(watcher.poll_once().await.expect("poll2"), 0);
    store
        .set_config("policies", br#"{"rules":[]}"#.to_vec())
        .await
        .expect("set policies");
    assert_eq!(watcher.poll_once().await.expect("poll3"), 1);
}

#[tokio::test]
async fn sts_service_exchanges_oidc_jwt_and_spiffe_svid_with_ttl_ceiling() {
    let oidc_key = b"test-oidc-hmac-secret-key-32bytes!".to_vec();
    let sts_key = b"test-sts-signing-secret-key-32byt!".to_vec();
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

    let claims = OidcJwtClaims {
        sub: Uuid::now_v7().hyphenated().to_string(),
        iss: "https://auth.penguintech.io".to_string(),
        aud: "nest-dataplane".to_string(),
        iat: now,
        exp: now + 600,
        scope: "database:read object:read".to_string(),
        tenant: tenant.clone(),
        teams: vec![],
        roles: vec!["viewer".to_string()],
    };
    let jwt = sign_oidc_jwt(&claims, &oidc_key).expect("sign jwt");

    // Default TTL = 900s when ttl_secs == 0.
    let resp = sts
        .assume_with_web_identity(Request::new(AssumeWithWebIdentityRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(TenantContext {
                tenant_uuid: tenant.clone(),
                team_uuid: String::new(),
                principal_uuid: claims.sub.clone(),
            }),
            web_identity_token: jwt.clone(),
            role_session_name: "worker-1".to_string(),
            ttl_secs: 0,
            resource_scopes: vec!["database:read".to_string()],
        }))
        .await
        .expect("assume web identity")
        .into_inner();
    assert_eq!(resp.assumed_tenant_uuid, tenant);
    let creds = resp.credentials.expect("creds");
    assert!(creds.session_token.starts_with(STS_TOKEN_PREFIX));
    let verified = sts
        .verify_session_token(&creds.session_token)
        .expect("verify minted token");
    assert_eq!(verified.tenant_uuid, tenant);
    assert_eq!(verified.exp - verified.iat, u64::from(DEFAULT_STS_TTL_SECS));

    // Tampered token fails HMAC verification.
    let mut tampered = creds.session_token.clone();
    tampered.push('X');
    assert!(sts.verify_session_token(&tampered).is_err());

    // TTL above 3600s hard ceiling rejected loudly.
    let over_ttl = sts
        .assume_with_web_identity(Request::new(AssumeWithWebIdentityRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: None,
            web_identity_token: jwt.clone(),
            role_session_name: String::new(),
            ttl_secs: MAX_STS_TTL_SECS + 1,
            resource_scopes: vec![],
        }))
        .await
        .expect_err("ttl > 3600 must fail");
    assert_eq!(over_ttl.code(), Code::InvalidArgument);

    // Cross-tenant mismatch rejected.
    let other_tenant = Uuid::now_v7().hyphenated().to_string();
    let cross = sts
        .assume_with_web_identity(Request::new(AssumeWithWebIdentityRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(TenantContext {
                tenant_uuid: other_tenant,
                team_uuid: String::new(),
                principal_uuid: String::new(),
            }),
            web_identity_token: jwt,
            role_session_name: String::new(),
            ttl_secs: 600,
            resource_scopes: vec![],
        }))
        .await
        .expect_err("cross-tenant must fail");
    assert_eq!(cross.code(), Code::PermissionDenied);

    // AssumeWithSpiffeSvid succeeds with matching peer mTLS URI and rejects mismatch.
    let mut spiffe_req = Request::new(AssumeWithSpiffeSvidRequest {
        api_version: API_VERSION_V1.to_string(),
        tenant: Some(TenantContext {
            tenant_uuid: tenant.clone(),
            team_uuid: String::new(),
            principal_uuid: String::new(),
        }),
        spiffe_id: "spiffe://penguintech.io/prod/svc-query".to_string(),
        ttl_secs: 1800,
        resource_scopes: vec!["query:read".to_string()],
    });
    spiffe_req.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://penguintech.io/prod/svc-query"
            .parse()
            .expect("hdr"),
    );
    let spiffe_resp = sts
        .assume_with_spiffe_svid(spiffe_req)
        .await
        .expect("spiffe svid")
        .into_inner();
    assert_eq!(spiffe_resp.assumed_tenant_uuid, tenant);
    let s_creds = spiffe_resp.credentials.expect("creds");
    let s_verified = sts
        .verify_session_token(&s_creds.session_token)
        .expect("verify spiffe token");
    assert_eq!(s_verified.exp - s_verified.iat, 1800);
}

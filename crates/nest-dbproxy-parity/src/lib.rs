//! Composable Milestone 6 parity modules for `nest-db-proxy`:
//! dynamic `ConfigService` + Valkey Pub/Sub bus, generation-guarded authz/route
//! cache, `StsService`, AWS RDS Proxy parity (transaction multiplexing, pinning
//! telemetry, OIDC/SPIFFE-to-SCRAM exchange, DNS-bypass failover shielding),
//! AST-level SQL RBAC, Valkey 8 distributed query cache + lag-gated replica
//! routing, V3 Red/Green + `multi_write`, live `shared -> dedicated` graduation,
//! MongoDB `OP_MSG` & Arrow Flight SQL protocol adapters, and unified `FrontDoorRouter`.

#![forbid(unsafe_code)]

pub mod authz_cache;
pub mod cache;
pub mod config_bus;
pub mod error;
pub mod frontdoor;
pub mod graduation;
pub mod metrics;
pub mod protocol;
pub mod rds_proxy;
pub mod routing;
pub mod sql_rbac;
pub mod sts;

pub use authz_cache::{
    derive_route_pk, derive_tenant_pk, parse_canonical_uuid, CacheKey, CacheLoader,
    GenGuardedRouteCache, RoutePk, TenantPk, DEFAULT_CACHE_SEED_LIMIT,
};
pub use cache::{
    build_query_cache_key, build_table_tag_key, CachedQueryResult, QueryCacheBypassReason,
    Resp3ValkeyClient, SharedValkeyFake, ValkeyBackend, ValkeyCacheConfig, ValkeyQueryCacheStore,
    CHANNEL_QCACHE_INVALIDATE, DEFAULT_RYW_WINDOW_MS, LUA_INVALIDATE_TAG_SCRIPT,
};
pub use config_bus::{
    dbproxy_v1, ConfigInvalidationSink, ConfigServiceImpl, ConfigStore, ConfigUpdateEvent,
    ConfigWatcher, InMemoryConfigStore, ProxyRuntimeStatus, ValkeyPubSubConfigWatcher,
    CHANNEL_CONFIG_UPDATED, CHANNEL_POLICY_UPDATED,
};
pub use error::{
    ParityError, Result, MYSQL_ERR_TABLEACCESS_DENIED, MYSQL_ERR_TOO_MANY_CONNECTIONS,
    PG_SQLSTATE_INSUFFICIENT_PRIVILEGE, PG_SQLSTATE_READ_ONLY_TRANSACTION,
    PG_SQLSTATE_TOO_MANY_CONNECTIONS,
};
pub use frontdoor::{
    ports, FrontDoorDocumentService, FrontDoorQueryBackend, FrontDoorQueryService, FrontDoorRouter,
    InMemoryPgmqExecutor, InMemoryQueryBackend, PgmqExecutor, PgmqQueueAttributes,
    PgmqQueueService, SurfaceRegistration,
};
pub use graduation::{
    GraduationBackend, GraduationPhase, GraduationReport, LiveGraduationController,
    ReplicationProgress, GRADUATION_HOLD_LAG_BYTES,
};
pub use metrics::ProxyMetrics;
pub use protocol::{
    enforce_tenant_db_prefix, FlightAction, FlightDataFrame, FlightDescriptor, FlightInfo,
    FlightSqlAdapter, FlightSqlExecutor, FlightTicket, MongoAuthMechanism, MongoAuthRequest,
    MongoMsgHeader, MongoOpMsgFrame, MongoOpMsgRouter, FLIGHT_SQL_PORT, MONGO_OP_MSG_CODE,
    MONGO_WIRE_PORT,
};
pub use rds_proxy::{
    compute_scram_sha256_proof, verify_scram_sha256_proof, BackendConnection, BackendFactory,
    ClientAuthCredential, ClientSessionHandle, DbEngine, FailoverShield, FailoverShieldConfig,
    HotRotatingSecretProvider, IamCredentialExchanger, MultiplexerConfig, PgTxStatus, PinReason,
    PinningInspector, PoolPhase, PoolSocketLease, PrimaryProber, QueryOutcome, ScramProof,
    SecretProvider, SessionPinState, StartupParamNormalizer, StaticPrimaryProber, TopologyEvent,
    TransactionMultiplexer, UpstreamSecret, VerifiedClientAuth,
};
pub use routing::{
    ActiveColor, CachedReadWriteRouter, ConsistencyPolicy, EndpointTarget, LagGatedReplicaSelector,
    MultiWriteConfig, MultiWriteTarget, RedGreenConfig, RedGreenMultiWriteRouter,
    RedGreenTargetExecutor, ReplicaStatus, RouteV3Config, RoutedBackendTarget, TargetRole,
    WriteExecutionReport, DEFAULT_MAX_REPLICA_LAG_MS,
};
pub use sql_rbac::{
    oidc_scopes_permit_verb, AstSqlRbacExtractor, ColumnRef, ExtractedSqlRbac,
    InMemoryRbacPolicyStore, PolicyRbacEvaluator, QualifiedRelation, RbacPolicyStore,
    SqlAuthContext, SqlDialectKind, SqlVerb, TableRbacRule, TenantRbacPolicy,
};
pub use sts::{
    resolve_ttl, sign_oidc_jwt, OidcJwtClaims, StsConfig, StsServiceImpl, StsTokenPayload,
    DEFAULT_STS_TTL_SECS, STS_TOKEN_PREFIX,
};

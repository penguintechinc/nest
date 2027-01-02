//! AWS RDS Proxy & GCP Cloud SQL Auth Proxy parity components:
//! transaction-level connection multiplexing, session-pinning detection,
//! passwordless OIDC/SPIFFE-to-SCRAM exchange, and DNS-bypass failover shielding.

pub mod failover_shield;
pub mod iam_scram_exchange;
pub mod multiplexer;
pub mod pinning;

pub use failover_shield::{
    FailoverShield, FailoverShieldConfig, PoolPhase, PrimaryProber, StaticPrimaryProber,
    TopologyEvent, DEFAULT_FAILOVER_HOLD_MS, DEFAULT_MAX_HOLD_WAITERS, MAX_FAILOVER_HOLD_MS,
    MIN_FAILOVER_HOLD_MS,
};
pub use iam_scram_exchange::{
    compute_scram_sha256_proof, verify_scram_sha256_proof, ClientAuthCredential,
    HotRotatingSecretProvider, IamCredentialExchanger, PoolSocketLease, ScramProof, SecretProvider,
    UpstreamSecret, VerifiedClientAuth,
};
pub use multiplexer::{
    build_mysql_ok_packet, build_pg_ready_for_query, decode_mysql_status_flags,
    decode_pg_ready_for_query, BackendConnection, BackendFactory, ClientSessionHandle,
    MultiplexEngine, MultiplexerConfig, PgTxStatus, QueryOutcome, TransactionMultiplexer,
    MYSQL_SERVER_STATUS_IN_TRANS,
};
pub use pinning::{
    DbEngine, PinReason, PinningInspector, SessionPinState, StartupParamNormalizer,
    BENIGN_STARTUP_PARAMS, MYSQL_COM_RESET_CONNECTION, PG_RESET_SQL,
};

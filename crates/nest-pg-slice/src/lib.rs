//! Shared CNPG PostgreSQL 17 slice provisioner (`<200 ms` role + database
//! isolation) and FerretDB v2 reconciler (`sslmode=verify-full`, `secretKeyRef`).

#![forbid(unsafe_code)]

pub mod erasure;
pub mod error;
pub mod executor;
pub mod ferretdb;
pub mod provisioner;

pub use erasure::{
    build_documentdb_delete_command, build_documentdb_delete_sql, build_pgmq_purge_sql,
    build_postgres_delete_sql, validate_pg_identifier, ErasureCacheInvalidator, PgErasureExecutor,
    PgErasureReport, PgErasureRequest, PgSliceEraser, TokioPostgresErasureExecutor,
};
pub use error::PgSliceError;
pub use executor::{PgAdminExecutor, TokioPostgresAdminConfig, TokioPostgresAdminExecutor};
pub use ferretdb::{
    EnvVarSource, EnvVarSpec, FerretDbDeploymentSpec, FerretDbReconcileInput,
    FerretDbReconcileSlice, FerretDbRenderedSlice, FERRETDB_V2_IMAGE,
};
pub use provisioner::{
    DeletionPolicy, DeprovisionOutcome, InMemorySliceSecretStore, PostgresSliceProvisioner,
    ProvisionedSlice, SliceDeprovisionRequest, SliceEngine, SliceProvisionRequest,
    SliceSecretStore, TierLimits,
};

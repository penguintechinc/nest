//! Shared CNPG PostgreSQL 17 slice provisioner (`<200 ms` role + database
//! isolation) and FerretDB v2 reconciler (`sslmode=verify-full`, `secretKeyRef`).

#![forbid(unsafe_code)]

pub mod error;
pub mod executor;
pub mod ferretdb;
pub mod provisioner;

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

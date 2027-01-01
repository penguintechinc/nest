//! Shared DataPool CRD types, integer enum mappings, and consumption-mode
//! resolution for Nest's two-mode PaaS (`shared` vs `dedicated`).

#![forbid(unsafe_code)]

pub mod crd;
pub mod enums;
pub mod error;
pub mod mode;

pub use crd::{
    DataPool, DataPoolCondition, DataPoolSpec, DataPoolStatus, DataResourceModeView,
    ObjectMetaSummary, SearchSpec,
};
pub use enums::{ConsumptionMode, EngineKind, PoolPhase, PoolTier};
pub use error::DataPoolError;
pub use mode::{
    resolve_consumption_mode, resolve_pool_ref, validate_pool_ref, LEGACY_MODE_ANNOTATION,
};

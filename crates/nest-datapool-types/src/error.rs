//! Error types for DataPool validation, integer enum conversion, and
//! consumption-mode resolution.

use thiserror::Error;

/// Errors returned by `nest-datapool-types` validation and parsing helpers.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DataPoolError {
    /// Unknown string representation for `PoolTier`.
    #[error("unknown pool tier: {0:?}")]
    UnknownPoolTier(String),
    /// Unknown integer code for `PoolTier`.
    #[error("unknown pool tier code: {0}")]
    UnknownPoolTierCode(u16),
    /// Unknown string representation for `EngineKind`.
    #[error("unknown pool engine kind: {0:?}")]
    UnknownEngineKind(String),
    /// Unknown integer code for `EngineKind`.
    #[error("unknown pool engine kind code: {0}")]
    UnknownEngineKindCode(u16),
    /// Unknown string representation for `ConsumptionMode`.
    #[error("unknown consumption mode: {0:?}")]
    UnknownConsumptionMode(String),
    /// Unknown integer code for `ConsumptionMode`.
    #[error("unknown consumption mode code: {0}")]
    UnknownConsumptionModeCode(u16),
    /// Unknown string representation for `PoolPhase`.
    #[error("unknown pool phase: {0:?}")]
    UnknownPoolPhase(String),
    /// Unknown integer code for `PoolPhase`.
    #[error("unknown pool phase code: {0}")]
    UnknownPoolPhaseCode(u16),
    /// `DataResource.spec.type` does not map to a `DataPool` engine kind.
    #[error("resource type {0:?} does not map to a DataPool engine")]
    UnsupportedResourceType(String),
    /// Invalid `nest.penguintech.io/legacy-mode` annotation value.
    #[error("invalid legacy-mode annotation value {0:?}; expected 'shared' or 'dedicated'")]
    InvalidLegacyModeAnnotation(String),
    /// `poolRef` violates RFC 1123 DNS label constraints.
    #[error("invalid poolRef {0:?}: must be 1..=63 lowercase alphanumeric or '-' chars")]
    InvalidPoolRef(String),
    /// `DataPoolSpec` failed invariant validation.
    #[error("invalid DataPool spec: {0}")]
    Validation(String),
}

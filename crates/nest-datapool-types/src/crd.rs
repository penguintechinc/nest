//! Serde structures mirroring the `DataPool` CRD and `DataResource` mode fields.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::enums::{ConsumptionMode, EngineKind, PoolPhase, PoolTier};
use crate::error::DataPoolError;

/// Minimal Kubernetes `ObjectMeta` projection needed for CRD parsing and mode resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectMetaSummary {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// Top-level `DataPool` custom resource (`nest.penguintech.io/v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataPool {
    pub api_version: String,
    pub kind: String,
    pub metadata: ObjectMetaSummary,
    pub spec: DataPoolSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<DataPoolStatus>,
}

/// Desired specification of a shared `DataPool`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataPoolSpec {
    pub engine_type: EngineKind,
    pub tier: PoolTier,
    #[serde(default = "default_replicas")]
    pub replicas: i32,
    #[serde(default = "default_disk_size_gi")]
    pub disk_size_gi: i64,
    #[serde(default = "default_storage_class")]
    pub storage_class: String,
    #[serde(default = "default_namespace")]
    pub namespace: String,
    #[serde(default = "default_max_tenants")]
    pub max_tenants: i32,
    #[serde(default = "default_max_slice_storage_gi")]
    pub max_slice_storage_gi: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
}

const fn default_replicas() -> i32 {
    3
}

const fn default_disk_size_gi() -> i64 {
    1000
}

fn default_storage_class() -> String {
    "nest-block".to_string()
}

fn default_namespace() -> String {
    "nest-pools".to_string()
}

const fn default_max_tenants() -> i32 {
    250
}

const fn default_max_slice_storage_gi() -> i64 {
    50
}

impl DataPoolSpec {
    /// Validates CRD invariants on `DataPoolSpec`.
    pub fn validate(&self) -> Result<(), DataPoolError> {
        if self.replicas < 1 {
            return Err(DataPoolError::Validation(format!(
                "replicas must be >= 1, got {}",
                self.replicas
            )));
        }
        if self.max_tenants < 1 {
            return Err(DataPoolError::Validation(format!(
                "maxTenants must be >= 1, got {}",
                self.max_tenants
            )));
        }
        if self.disk_size_gi < 10 {
            return Err(DataPoolError::Validation(format!(
                "diskSizeGi must be >= 10, got {}",
                self.disk_size_gi
            )));
        }
        if self.max_slice_storage_gi < 1 {
            return Err(DataPoolError::Validation(format!(
                "maxSliceStorageGi must be >= 1, got {}",
                self.max_slice_storage_gi
            )));
        }
        if let Some(digest) = &self.image_digest {
            if !digest.is_empty() && !digest.contains("@sha256:") {
                return Err(DataPoolError::Validation(format!(
                    "imageDigest must include '@sha256:' digest pin, got {digest:?}"
                )));
            }
        }
        Ok(())
    }
}

/// Observed status of a `DataPool`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataPoolStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<PoolPhase>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_count: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allocated_storage_gi: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admin_credentials_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<DataPoolCondition>,
}

/// Standard Kubernetes condition entry on `DataPoolStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataPoolCondition {
    #[serde(rename = "type")]
    pub condition_type: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_transition_time: Option<String>,
}

/// Legacy `SearchSpec` fields retained for backwards-compatible mode/poolRef fallback.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ConsumptionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Projection of `DataResource.spec` fields relevant to consumption-mode resolution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataResourceModeView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ConsumptionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_ref: Option<String>,
    #[serde(default)]
    pub ha: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<SearchSpec>,
}

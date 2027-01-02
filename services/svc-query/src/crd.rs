//! Rust mirror of the `DataResource` CRD (`nest.penguintech.io/v1`) scoped to
//! analytics workloads (`warehouse/trino`, `warehouse/duckdb`,
//! `lakehouse/iceberg`, `clickhouse`, `search`) with `mode: shared | dedicated`.

use std::collections::BTreeMap;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::CustomResource;
use serde::{Deserialize, Serialize};

/// Consumption mode for a `DataResource`: shared multi-tenant pool slice or
/// dedicated per-tenant cluster.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConsumptionMode {
    /// Multi-tenant shared `DataPool` slice (available across all tiers).
    #[default]
    Shared,
    /// Dedicated per-tenant deployment/cluster (Professional+ tier).
    Dedicated,
}

/// Optional replica configuration for analytics worker pools.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaGroup {
    /// Desired replica count.
    #[serde(default)]
    pub default: i32,
}

/// Replica counts mirroring `DataResourceSpec.replicas`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicasSpec {
    /// Worker/write replica configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<ReplicaGroup>,
}

/// `DataResource.spec` subset reconciled by `svc-query`.
#[derive(CustomResource, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[kube(
    group = "nest.penguintech.io",
    version = "v1",
    kind = "DataResource",
    namespaced,
    status = "DataResourceStatus",
    schema = "disabled"
)]
#[serde(rename_all = "camelCase")]
pub struct DataResourceSpec {
    /// Analytics engine type (`warehouse/trino`, `warehouse/duckdb`,
    /// `lakehouse/iceberg`, `clickhouse`, `search`).
    #[serde(rename = "type")]
    pub r#type: String,
    /// Optional module category; gating derives category from `type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Owning tenant UUID (mandatory).
    pub tenant: String,
    /// Consumption mode (`shared` or `dedicated`). Defaults to `shared`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ConsumptionMode>,
    /// Shared `DataPool` name when `mode == shared`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_ref: Option<String>,
    /// Name of the Kubernetes `Secret` holding vended/S3 credentials (never plaintext).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_secret: Option<String>,
    /// Worker replica sizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<ReplicasSpec>,
    /// Optional annotations map on the spec (e.g. `nest.penguintech.io/iceberg-endpoint`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
}

impl DataResourceSpec {
    /// Resolves effective consumption mode, defaulting to [`ConsumptionMode::Shared`].
    pub fn effective_mode(&self) -> ConsumptionMode {
        self.mode.unwrap_or(ConsumptionMode::Shared)
    }

    /// Resolves Trino worker replica count, clamping to at least `1` and defaulting to `2`.
    pub fn worker_replicas(&self) -> i32 {
        self.replicas
            .as_ref()
            .and_then(|r| r.write.as_ref())
            .map(|w| w.default)
            .filter(|&n| n > 0)
            .unwrap_or(2)
    }
}

/// `DataResource.status` written back by `svc-query`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataResourceStatus {
    /// Lifecycle phase (`Pending`, `Provisioning`, `Ready`, `Failed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Standard Kubernetes status conditions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    /// Connection endpoints advertised once Ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<ResourceEndpoints>,
    /// Generation most recently reconciled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

/// Connection endpoints advertised on `DataResource.status.endpoints`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceEndpoints {
    /// Native protocol endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<String>,
    /// Internal gRPC endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc: Option<String>,
    /// HTTP/REST endpoint (only via `nest-db-proxy` client edge).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest: Option<String>,
}

/// Test fixtures for constructing `DataResource` instances.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// Builds a `DataResource` for analytics tests with deterministic metadata.
    pub fn dr(ty: &str, tenant: &str, mode: Option<ConsumptionMode>) -> DataResource {
        let mut r = DataResource::new(
            "lake-1",
            DataResourceSpec {
                r#type: ty.to_string(),
                category: None,
                tenant: tenant.to_string(),
                mode,
                pool_ref: Some("nest-trino-shared".to_string()),
                credential_secret: Some("tenant-s3-creds".to_string()),
                replicas: None,
                annotations: BTreeMap::new(),
            },
        );
        r.metadata.namespace = Some("tenant-a".to_string());
        r.metadata.uid = Some("0193f8a2-7c11-7000-8000-4a91c0ffee01".to_string());
        r.metadata.generation = Some(1);
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_serialization_roundtrip() {
        let dr = fixtures::dr(
            "warehouse/trino",
            "0193f8a2-7c11-7000-8000-4a91c0ffee01",
            None,
        );
        assert_eq!(dr.spec.effective_mode(), ConsumptionMode::Shared);
        assert_eq!(dr.spec.worker_replicas(), 2);

        let json = serde_json::to_value(&dr.spec).expect("serialize");
        assert_eq!(json["type"], "warehouse/trino");
        assert_eq!(json["poolRef"], "nest-trino-shared");
        let parsed: DataResourceSpec = serde_json::from_value(json).expect("deserialize");
        assert_eq!(parsed, dr.spec);
    }

    #[test]
    fn worker_replicas_respects_positive_override() {
        let mut dr = fixtures::dr("warehouse/trino", "t1", Some(ConsumptionMode::Dedicated));
        dr.spec.replicas = Some(ReplicasSpec {
            write: Some(ReplicaGroup { default: 5 }),
        });
        assert_eq!(dr.spec.effective_mode(), ConsumptionMode::Dedicated);
        assert_eq!(dr.spec.worker_replicas(), 5);
    }
}

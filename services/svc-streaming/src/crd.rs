//! Rust mirror of the Go `DataResource` CRD (`apis/v1/dataresource_types.go`).
//! The Go `apis/v1` package + kustomize own the real `CustomResourceDefinition`
//! installed into the cluster — this type exists only so `svc-streaming`'s
//! reconciler (added in a later task) can watch/patch the same resource via
//! `kube-rs` without re-deriving or re-installing the schema (`schema =
//! "disabled"` below opts out of CRD-schema generation for exactly that
//! reason).
//!
//! Only the fields the reconciler actually reads/writes are modeled here
//! (YAGNI) — see the Go type for the full spec surface.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition;
use kube::CustomResource;
use serde::{Deserialize, Serialize};

/// `DataResource.spec` — mirrors `DataResourceSpec` in
/// `apis/v1/dataresource_types.go`. The root `DataResource` type (generated
/// by `#[derive(CustomResource)]`) wraps this spec plus standard K8s
/// metadata and an optional [`DataResourceStatus`].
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
    /// Resource type: `postgres`, `object`, `pvc/block`, `pvc/file`,
    /// `keyvalue`, `valkey-stream`, etc. `type` is a Rust keyword, hence
    /// `r#type` + the explicit `rename`.
    #[serde(rename = "type")]
    pub r#type: String,
    /// Coarse module category this resource belongs to (e.g. `streaming`).
    /// Optional during Phase 0 backfill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Tenant ID that owns this resource (mandatory).
    pub tenant: String,
    /// Capacity requirements (storage size, IOPS target).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<ResourceSize>,
    /// Read/write replica sizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<ReplicaConfig>,
}

/// Capacity requirements for a `DataResource` — mirrors `ResourceSize` in
/// `apis/v1/dataresource_types.go`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceSize {
    /// Storage capacity, e.g. `"200Gi"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<String>,
    /// IOPS target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iops: Option<i64>,
}

/// Read/write replica sizing for a `DataResource` — mirrors `ReplicaConfig`
/// in `apis/v1/dataresource_types.go`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaConfig {
    /// Write-replica sizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write: Option<ReplicaCountSpec>,
    /// Read-replica sizing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<ReplicaCountSpec>,
}

/// Min/max/default/current replica counts for one replica role (write or
/// read) — mirrors `ReplicaCountSpec` in `apis/v1/dataresource_types.go`.
/// Plain `i32` (not `Option`), matching the Go type's non-pointer int32
/// fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplicaCountSpec {
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub min: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub max: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub default: i32,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub count: i32,
}

/// `DataResource.status` — mirrors `DataResourceStatus` in
/// `apis/v1/dataresource_types.go`. `phase` is stored as a plain
/// `Option<String>` rather than a Rust enum because the Go reconciler writes
/// arbitrary string phases; this type never validates or constrains them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataResourceStatus {
    /// Current lifecycle phase, e.g. `"Ready"`, `"Provisioning"`, `"Failed"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Standard K8s conditions reported by the reconciler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conditions: Option<Vec<Condition>>,
    /// Connection endpoints exposed by the provisioned resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<ResourceEndpoints>,
    /// Generation of `spec` most recently observed by the controller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

/// Connection endpoints for a provisioned `DataResource` — mirrors
/// `ResourceEndpoints` in `apis/v1/dataresource_types.go`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceEndpoints {
    /// Native wire-protocol endpoint, e.g. `postgres://host:5432/db`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<String>,
    /// gRPC endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpc: Option<String>,
    /// REST endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rest: Option<String>,
}

/// `skip_serializing_if` helper matching Go's `,omitempty` on a non-pointer
/// `int32` — only the zero value is omitted.
fn is_zero_i32(value: &i32) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `valkey-stream` `DataResource` YAML sample, shaped like what the Go
    /// `apis/v1` CRD + kustomize would accept, deserialized into the Rust
    /// mirror type end-to-end (apiVersion/kind/metadata/spec).
    const SAMPLE_YAML: &str = r#"
apiVersion: nest.penguintech.io/v1
kind: DataResource
metadata:
  name: events-t1
  namespace: nest
spec:
  type: valkey-stream
  category: streaming
  tenant: t1
  size:
    storage: 2Gi
  replicas:
    write:
      default: 1
"#;

    #[test]
    fn deserializes_sample_valkey_stream_yaml() {
        let resource: DataResource =
            serde_yaml_ng::from_str(SAMPLE_YAML).expect("sample YAML should deserialize");

        assert_eq!(resource.spec.r#type, "valkey-stream");
        assert_eq!(resource.spec.category, Some("streaming".to_string()));
        assert_eq!(resource.spec.tenant, "t1");
        assert_eq!(
            resource.spec.size,
            Some(ResourceSize {
                storage: Some("2Gi".to_string()),
                iops: None,
            })
        );
        assert_eq!(
            resource.spec.replicas,
            Some(ReplicaConfig {
                write: Some(ReplicaCountSpec {
                    default: 1,
                    ..Default::default()
                }),
                read: None,
            })
        );
    }

    #[test]
    fn serializes_status_with_camel_case_keys() {
        let status = DataResourceStatus {
            phase: Some("Ready".to_string()),
            conditions: None,
            endpoints: Some(ResourceEndpoints {
                native: Some("valkey://events-t1.nest.svc:6379".to_string()),
                grpc: None,
                rest: None,
            }),
            observed_generation: Some(3),
        };

        let json = serde_json::to_value(&status).expect("status should serialize");

        assert_eq!(json["phase"], "Ready");
        assert_eq!(json["observedGeneration"], 3);
        assert_eq!(
            json["endpoints"]["native"],
            "valkey://events-t1.nest.svc:6379"
        );
        // omitted (None) fields must not appear as explicit `null` keys.
        assert!(json.get("conditions").is_none());
        assert!(json["endpoints"].get("grpc").is_none());
    }
}

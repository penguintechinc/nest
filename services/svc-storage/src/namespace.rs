//! Tenant-namespace guard for `svc-storage`: ensures the tenant namespace
//! exists with the PSA-restricted baseline and a default-deny
//! `CiliumNetworkPolicy`, and enforces the Tenant quota gate.
//!
//! The Go controller skips Rust-owned types, so a tenant whose only
//! DataResources are Rust-owned would otherwise never get a namespace. Every
//! write here is Server-Side-Apply under the single dedicated
//! [`crate::store::TENANT_BOOTSTRAP_FIELD_MANAGER`] (distinct from the reconcile manager) so
//! svc-streaming and svc-storage converge on one owner instead of
//! split-braining the namespace/policy/PSA labels. Interim: issue #46 tracks
//! consolidating tenant-namespace provisioning into one central owner.

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::Namespace;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::DynamicObject;
use kube::core::TypeMeta;
use serde_json::json;

use crate::config::{is_dns1123_label, RgwConfig};
use crate::crd::DataResource;
use crate::error::{Error, Result};
use crate::store::Store;

/// Label marking a namespace/policy as managed by Nest.
const LABEL_MANAGED: &str = "nest.penguintech.io/managed";
/// Label carrying the tenant ID on a tenant namespace.
const LABEL_TENANT: &str = "nest.penguintech.io/tenant";
/// Label naming the kind of baseline policy.
const LABEL_TYPE: &str = "nest.penguintech.io/type";
/// Name of the default-deny policy (same as the Go controller's).
const POLICY_NAME: &str = "nest-default-deny";
/// Pod Security Admission level applied (enforce/audit/warn) to tenant namespaces.
const PSA_LEVEL: &str = "restricted";
/// Namespaces a tenant ID may never name: applying the baseline to them would
/// lock down or label cluster/infra namespaces. `kube-*` is rejected by prefix.
const RESERVED: [&str; 3] = ["default", "nest-controller", "rook-ceph"];

/// Rejects tenant IDs that are not a DNS-1123 label or that name a
/// cluster/infra namespace. The tenant ID becomes a namespace name that we
/// label and network-isolate, so a hostile `spec.tenant` such as `kube-system`
/// must never reach the apiserver. Permanent: the spec must change.
fn validate_tenant(tenant: &str) -> Result<()> {
    if !is_dns1123_label(tenant) {
        return Err(Error::InvalidSpec(format!(
            "tenant {tenant:?} is not a valid namespace name (DNS-1123 label)"
        )));
    }
    if tenant.starts_with("kube-") || RESERVED.contains(&tenant) {
        return Err(Error::InvalidSpec(format!(
            "tenant {tenant:?} names a reserved namespace"
        )));
    }
    Ok(())
}

/// Builds the tenant namespace: Nest managed/tenant labels (so cross-namespace
/// policies select it by label) plus PSA `restricted` enforce/audit/warn.
pub fn build_namespace(tenant: &str) -> Namespace {
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    labels.insert(LABEL_MANAGED.into(), "true".into());
    labels.insert(LABEL_TENANT.into(), tenant.into());
    for mode in ["enforce", "audit", "warn"] {
        labels.insert(
            format!("pod-security.kubernetes.io/{mode}"),
            PSA_LEVEL.into(),
        );
    }
    Namespace {
        metadata: ObjectMeta {
            name: Some(tenant.into()),
            labels: Some(labels),
            ..ObjectMeta::default()
        },
        ..Namespace::default()
    }
}

/// Builds the default-deny `CiliumNetworkPolicy` for tenant namespace `ns`,
/// porting the Go controller's `ensureTenantNetworkPolicies` rule-for-rule:
/// same-namespace ingress/egress, DNS to kube-system (53 udp/tcp) and egress to
/// the controller's gateway services (8080/8082/8083). Defining ingress and
/// egress sections makes Cilium deny everything else. Cilium selectors in a
/// namespaced policy are scoped to the policy's own namespace, so `{}` means
/// "pods in this namespace".
pub fn build_default_deny(ns: &str) -> DynamicObject {
    let mut labels: BTreeMap<String, String> = BTreeMap::new();
    labels.insert(LABEL_MANAGED.into(), "true".into());
    labels.insert(LABEL_TYPE.into(), "default-deny".into());
    DynamicObject {
        types: Some(TypeMeta {
            api_version: "cilium.io/v2".into(),
            kind: "CiliumNetworkPolicy".into(),
        }),
        metadata: ObjectMeta {
            name: Some(POLICY_NAME.into()),
            namespace: Some(ns.into()),
            labels: Some(labels),
            ..ObjectMeta::default()
        },
        data: json!({
            "spec": {
                "endpointSelector": {},
                "ingress": [{"fromEndpoints": [{}]}],
                "egress": [
                    {"toEndpoints": [{}]},
                    {
                        "toEndpoints": [{"matchLabels": {
                            "k8s:io.kubernetes.pod.namespace": "kube-system"
                        }}],
                        "toPorts": [{"ports": [
                            {"port": "53", "protocol": "UDP"},
                            {"port": "53", "protocol": "TCP"}
                        ]}]
                    },
                    {
                        "toEndpoints": [{
                            "matchLabels": {
                                "k8s:io.kubernetes.pod.namespace": "nest-controller"
                            },
                            "matchExpressions": [{
                                "key": "app.kubernetes.io/name",
                                "operator": "In",
                                "values": ["nest-gateway", "nest-iscsi-gateway", "nest-nfs-gateway"]
                            }]
                        }],
                        "toPorts": [{"ports": [
                            {"port": "8080", "protocol": "TCP"},
                            {"port": "8082", "protocol": "TCP"},
                            {"port": "8083", "protocol": "TCP"}
                        ]}]
                    }
                ]
            }
        }),
    }
}

/// Ensures tenant namespace `tenant` exists with the baseline, converging
/// idempotently: validates the ID, refuses a Terminating namespace
/// ([`Error::NamespaceNotReady`], transient), then Server-Side-Applies the
/// Namespace (labels + PSA) and the default-deny policy under
/// [`crate::store::TENANT_BOOTSTRAP_FIELD_MANAGER`]. The namespace apply is fatal on failure
/// (including [`Error::SsaConflict`] when another manager owns a conflicting
/// label, which is never forced); the policy apply is logged, not fatal, for
/// Go parity (e.g. clusters without the Cilium CRD).
pub async fn ensure_tenant<S: Store>(tenant: &str, store: &S) -> Result<()> {
    validate_tenant(tenant)?;
    if let Some(existing) = store.get_namespace(tenant).await? {
        let terminating = existing.metadata.deletion_timestamp.is_some()
            || existing.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Terminating");
        if terminating {
            return Err(Error::NamespaceNotReady(format!(
                "namespace {tenant} is terminating"
            )));
        }
    }
    store
        .apply_tenant_namespace(&build_namespace(tenant))
        .await?;
    if let Err(e) = store
        .apply_tenant_network_policy(tenant, &build_default_deny(tenant))
        .await
    {
        tracing::warn!(
            namespace = tenant,
            error = %e,
            "failed to apply default-deny CiliumNetworkPolicy for tenant namespace; continuing"
        );
    }
    Ok(())
}

/// Blocks provisioning when the Tenant CR reports `QuotaExceeded=True`
/// ([`Error::QuotaExceeded`], permanent). A lookup failure propagates.
pub async fn check_quota<S: Store>(dr_ns: &str, tenant: &str, store: &S) -> Result<()> {
    match store.tenant_quota_exceeded(dr_ns, tenant).await? {
        Some(msg) => Err(Error::QuotaExceeded(msg)),
        None => Ok(()),
    }
}

/// The only namespaces a DataResource's reconciler may write into: the
/// tenant's own and the RGW namespace (follow-up #39 consumes this).
pub fn allowed_write_namespaces(dr: &DataResource, rgw: &RgwConfig) -> [String; 2] {
    [dr.spec.tenant.clone(), rgw.namespace.clone()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::fixtures::dr;
    use crate::store::testing::FakeStore;
    use crate::store::TENANT_BOOTSTRAP_FIELD_MANAGER;
    use k8s_openapi::api::core::v1::NamespaceStatus;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;

    const L_TENANT: &str = "nest.penguintech.io/tenant";

    fn rgw() -> RgwConfig {
        RgwConfig {
            store: "nest-store".into(),
            namespace: "rook-ceph".into(),
            endpoint: "http://rgw".into(),
        }
    }

    fn seeded(name: &str, phase: Option<&str>, labels: &[(&str, &str)]) -> FakeStore {
        let s = FakeStore::new();
        s.seed_namespace(Namespace {
            metadata: ObjectMeta {
                name: Some(name.into()),
                labels: Some(
                    labels
                        .iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ),
                ..ObjectMeta::default()
            },
            status: phase.map(|p| NamespaceStatus {
                phase: Some(p.into()),
                ..NamespaceStatus::default()
            }),
            ..Namespace::default()
        });
        s
    }

    fn manager_entries(meta: &ObjectMeta, m: &str) -> usize {
        meta.managed_fields
            .iter()
            .flatten()
            .filter(|e| e.manager.as_deref() == Some(m) && e.operation.as_deref() == Some("Apply"))
            .count()
    }

    #[tokio::test]
    async fn creates_missing_namespace_with_labels_psa_and_default_deny() {
        let s = FakeStore::new();
        ensure_tenant("t1", &s).await.unwrap();
        let ns = s.namespace("t1").unwrap();
        let l = ns.metadata.labels.as_ref().unwrap();
        assert_eq!(l[L_TENANT], "t1");
        assert_eq!(l["nest.penguintech.io/managed"], "true");
        for mode in ["enforce", "audit", "warn"] {
            assert_eq!(
                l[&format!("pod-security.kubernetes.io/{mode}")],
                "restricted"
            );
        }
        let np = s.network_policy("t1", "nest-default-deny").unwrap();
        assert_eq!(np.metadata.namespace.as_deref(), Some("t1"));
    }

    #[tokio::test]
    async fn every_write_is_ssa_under_the_dedicated_bootstrap_manager() {
        let s = FakeStore::new();
        ensure_tenant("t1", &s).await.unwrap();
        let kinds: Vec<_> = s.writes().iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            ["apply_tenant_namespace", "apply_tenant_network_policy"]
        );
        let ns = s.namespace("t1").unwrap();
        let np = s.network_policy("t1", "nest-default-deny").unwrap();
        assert_eq!(manager_entries(&ns.metadata, "nest-tenant-bootstrap"), 1);
        assert_eq!(manager_entries(&np.metadata, "nest-tenant-bootstrap"), 1);
        // Never the reconcile manager.
        assert_eq!(manager_entries(&ns.metadata, "nest-svc-storage"), 0);
        assert_eq!(TENANT_BOOTSTRAP_FIELD_MANAGER, "nest-tenant-bootstrap");
    }

    #[tokio::test]
    async fn existing_namespace_converges_idempotently_and_keeps_operator_labels() {
        let s = seeded(
            "t1",
            Some("Active"),
            &[("team", "platform"), (L_TENANT, "t1")],
        );
        ensure_tenant("t1", &s).await.unwrap();
        ensure_tenant("t1", &s).await.unwrap();
        let ns = s.namespace("t1").unwrap();
        let l = ns.metadata.labels.as_ref().unwrap();
        assert_eq!(l["team"], "platform", "operator label must survive");
        assert_eq!(l["pod-security.kubernetes.io/enforce"], "restricted");
        // Re-applying never duplicates the manager entry.
        assert_eq!(manager_entries(&ns.metadata, "nest-tenant-bootstrap"), 1);
        let np = s.network_policy("t1", "nest-default-deny").unwrap();
        assert_eq!(manager_entries(&np.metadata, "nest-tenant-bootstrap"), 1);
    }

    #[tokio::test]
    async fn terminating_namespace_is_namespace_not_ready_and_writes_nothing() {
        let s = seeded("t1", Some("Terminating"), &[]);
        let e = ensure_tenant("t1", &s).await.unwrap_err();
        assert!(matches!(e, Error::NamespaceNotReady(_)), "{e:?}");
        assert!(!e.is_permanent());
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn namespace_with_deletion_timestamp_is_not_ready() {
        let s = FakeStore::new();
        s.seed_namespace(Namespace {
            metadata: ObjectMeta {
                name: Some("t1".into()),
                deletion_timestamp: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
                )),
                ..ObjectMeta::default()
            },
            ..Namespace::default()
        });
        assert!(matches!(
            ensure_tenant("t1", &s).await,
            Err(Error::NamespaceNotReady(_))
        ));
    }

    #[tokio::test]
    async fn network_policy_failure_is_not_fatal() {
        let s = FakeStore::new();
        s.fail_next_on("apply_tenant_network_policy", Error::Other("boom".into()));
        ensure_tenant("t1", &s).await.unwrap();
        assert!(s.namespace("t1").is_some());
        assert!(s.network_policy("t1", "nest-default-deny").is_none());
    }

    #[tokio::test]
    async fn namespace_apply_failure_is_fatal_and_skips_the_policy() {
        let s = FakeStore::new();
        s.fail_next_on(
            "apply_tenant_namespace",
            Error::SsaConflict {
                kind: "Namespace".into(),
                name: "t1".into(),
            },
        );
        assert!(matches!(
            ensure_tenant("t1", &s).await,
            Err(Error::SsaConflict { .. })
        ));
        assert!(s.network_policy("t1", "nest-default-deny").is_none());
    }

    #[tokio::test]
    async fn get_namespace_failure_propagates() {
        let s = FakeStore::new();
        s.fail_next_on("get_namespace", Error::Other("api down".into()));
        assert!(ensure_tenant("t1", &s).await.is_err());
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn reserved_and_invalid_tenants_are_refused_before_any_call() {
        for bad in [
            "kube-system",
            "kube-public",
            "kube-node-lease",
            "default",
            "nest-controller",
            "rook-ceph",
            "",
            "Has_Upper",
            "-lead",
            "trail-",
            &"a".repeat(64),
        ] {
            let s = FakeStore::new();
            let e = ensure_tenant(bad, &s).await.unwrap_err();
            assert!(matches!(e, Error::InvalidSpec(_)), "{bad}: {e:?}");
            assert!(e.is_permanent());
            assert!(s.writes().is_empty(), "{bad}");
        }
    }

    #[tokio::test]
    async fn quota_exceeded_condition_blocks() {
        let s = FakeStore::new();
        s.set_quota_exceeded("tenant-a", "t1", "pods");
        let e = check_quota("tenant-a", "t1", &s).await.unwrap_err();
        assert!(
            matches!(&e, Error::QuotaExceeded(m) if m == "pods"),
            "{e:?}"
        );
        assert!(e.is_permanent());
        check_quota("tenant-a", "t2", &s).await.unwrap();
    }

    #[tokio::test]
    async fn quota_lookup_failure_propagates() {
        let s = FakeStore::new();
        s.fail_next_on("tenant_quota_exceeded", Error::Other("x".into()));
        assert!(check_quota("tenant-a", "t1", &s).await.is_err());
    }

    #[test]
    fn namespace_shape() {
        let ns = build_namespace("t1");
        assert_eq!(ns.metadata.name.as_deref(), Some("t1"));
        assert_eq!(ns.metadata.labels.as_ref().unwrap().len(), 5);
    }

    #[test]
    fn default_deny_matches_go_policy_shape() {
        let p = build_default_deny("t1");
        assert_eq!(p.metadata.name.as_deref(), Some("nest-default-deny"));
        assert_eq!(p.metadata.namespace.as_deref(), Some("t1"));
        let t = p.types.as_ref().unwrap();
        assert_eq!(
            (t.api_version.as_str(), t.kind.as_str()),
            ("cilium.io/v2", "CiliumNetworkPolicy")
        );
        let l = p.metadata.labels.as_ref().unwrap();
        assert_eq!(l["nest.penguintech.io/managed"], "true");
        assert_eq!(l["nest.penguintech.io/type"], "default-deny");
        let spec = &p.data["spec"];
        // Empty endpointSelector selects every pod in the namespace.
        assert_eq!(spec["endpointSelector"], serde_json::json!({}));
        // Same-namespace ingress only.
        assert_eq!(
            spec["ingress"],
            serde_json::json!([{"fromEndpoints": [{}]}])
        );
        let eg = spec["egress"].as_array().unwrap();
        assert!(eg.len() >= 3);
        // Same-namespace egress.
        assert_eq!(eg[0], serde_json::json!({"toEndpoints": [{}]}));
        // kube-system DNS udp+tcp/53.
        let dns = eg
            .iter()
            .find(|r| {
                r["toEndpoints"][0]["matchLabels"]["k8s:io.kubernetes.pod.namespace"]
                    == "kube-system"
            })
            .unwrap();
        let ports: Vec<_> = dns["toPorts"][0]["ports"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["port"].as_str().unwrap(), p["protocol"].as_str().unwrap()))
            .collect();
        assert_eq!(ports, [("53", "UDP"), ("53", "TCP")]);
        // Controller/gateway egress: exact Go ports and gateway names.
        let gw = eg
            .iter()
            .find(|r| {
                r["toEndpoints"][0]["matchLabels"]["k8s:io.kubernetes.pod.namespace"]
                    == "nest-controller"
            })
            .unwrap();
        let gports: Vec<_> = gw["toPorts"][0]["ports"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["port"].as_str().unwrap(), p["protocol"].as_str().unwrap()))
            .collect();
        assert_eq!(gports, [("8080", "TCP"), ("8082", "TCP"), ("8083", "TCP")]);
        let expr = &gw["toEndpoints"][0]["matchExpressions"][0];
        assert_eq!(expr["key"], "app.kubernetes.io/name");
        assert_eq!(expr["operator"], "In");
        assert_eq!(
            expr["values"],
            serde_json::json!(["nest-gateway", "nest-iscsi-gateway", "nest-nfs-gateway"])
        );
        // No world/entity egress or ingress.
        let all = p.data.to_string();
        assert!(
            !all.contains("toEntities") && !all.contains("toCIDR") && !all.contains("fromEntities")
        );
    }

    #[test]
    fn write_namespaces_are_only_tenant_and_rgw() {
        // follow-up #39
        let d = dr("object/s3", "t1");
        assert_eq!(
            allowed_write_namespaces(&d, &rgw()),
            ["t1".to_string(), "rook-ceph".to_string()]
        );
    }
}

//! Tenant-namespace guard for `svc-storage`: ensures the tenant namespace
//! exists with the PSA-restricted baseline and a default-deny
//! `CiliumNetworkPolicy`, and enforces the Tenant quota gate. Fail-closed:
//! foreign namespaces are never touched, and nothing is provisioned without
//! network isolation or a verifiable quota.
//!
//! The Go controller skips Rust-owned types, so a tenant whose only
//! DataResources are Rust-owned would otherwise never get a namespace. Every
//! update here is Server-Side-Apply under the single dedicated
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

use crate::config::{is_dns1123_label, Config, RgwConfig};
use crate::crd::DataResource;
use crate::error::{Error, Result};
use crate::store::{Store, TenantQuota};

/// Label marking a namespace/policy as managed by Nest.
pub const NAMESPACE_OWNER: &str = "nest.penguintech.io/namespace-owner";
/// Admission-protected attestation issued only on trusted namespace creation.
pub const NAMESPACE_OWNER_VALUE: &str = "control-plane-v1";

const LABEL_MANAGED: &str = "nest.penguintech.io/managed";
/// Label carrying the tenant ID on a tenant namespace.
const LABEL_TENANT: &str = "nest.penguintech.io/tenant";
/// Label naming the kind of baseline policy.
const LABEL_TYPE: &str = "nest.penguintech.io/type";
/// Name of the default-deny policy (same as the Go controller's).
const POLICY_NAME: &str = "nest-default-deny";
/// Pod Security Admission level applied (enforce/audit/warn) to tenant namespaces.
const PSA_LEVEL: &str = "restricted";
/// Namespaces a tenant ID may never name, regardless of dynamic config:
/// applying the baseline to them would lock down or label cluster/infra
/// namespaces. `kube-*` is rejected by prefix. This is defence in depth; the
/// positive ownership proof in [`ensure_tenant`] is the real gate.
const RESERVED: [&str; 5] = ["default", "nest", "nest-controller", "rook-ceph", "system"];

/// Namespaces that must never be treated as a tenant namespace: the static
/// [`RESERVED`] set plus this deployment's lease and RGW namespaces.
pub fn reserved_namespaces(cfg: &Config) -> Vec<String> {
    let mut v: Vec<String> = RESERVED.iter().map(|s| s.to_string()).collect();
    v.push(cfg.lease_namespace.clone());
    v.push(cfg.rgw.namespace.clone());
    v
}

/// Rejects tenant IDs that are not a DNS-1123 label or that name a
/// cluster/infra namespace (static or `reserved`). The tenant ID becomes a
/// namespace name that we label and network-isolate, so a hostile `spec.tenant`
/// such as `kube-system` must never reach the apiserver. Permanent.
fn validate_tenant(tenant: &str, reserved: &[String]) -> Result<()> {
    if !is_dns1123_label(tenant) {
        return Err(Error::InvalidSpec(format!(
            "tenant {tenant:?} is not a valid namespace name (DNS-1123 label)"
        )));
    }
    if tenant.starts_with("kube-")
        || RESERVED.contains(&tenant)
        || reserved.iter().any(|r| r == tenant)
    {
        return Err(Error::InvalidSpec(format!(
            "tenant {tenant:?} names a reserved namespace"
        )));
    }
    Ok(())
}

/// Requires the admission-protected control-plane attestation as well as tenant
/// labels. Legacy Go labels alone are not ownership proof. The admission policy
/// is a deployment prerequisite: metadata alone cannot authenticate its writer.
fn owned_by_tenant(ns: &Namespace, tenant: &str) -> bool {
    let Some(l) = ns.metadata.labels.as_ref() else {
        return false;
    };
    ns.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(NAMESPACE_OWNER))
        .map(String::as_str)
        == Some(NAMESPACE_OWNER_VALUE)
        && l.get(LABEL_MANAGED).map(String::as_str) == Some("true")
        && l.get(LABEL_TENANT).map(String::as_str) == Some(tenant)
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
            annotations: Some(BTreeMap::from([(
                NAMESPACE_OWNER.into(),
                NAMESPACE_OWNER_VALUE.into(),
            )])),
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
/// idempotently. Fails closed at every step:
/// 1. the ID must be a valid, non-reserved namespace name;
/// 2. an EXISTING namespace must prove it is this tenant's Nest-managed
///    namespace (admission-protected attestation plus matching tenant labels), else
///    [`Error::NamespaceNotOwned`] (permanent) and NOTHING is applied — this
///    blocks a hostile `spec.tenant=<victim ns>` from locking down or
///    relabelling a foreign namespace (non-forced SSA alone cannot, since
///    unset/equal fields adopt silently);
/// 3. a Terminating namespace is [`Error::NamespaceNotReady`] (transient);
/// 4. absent namespaces are POST-created (AlreadyExists fails); existing
///    Namespace updates carry UID/resourceVersion preconditions and are applied under
///    [`crate::store::TENANT_BOOTSTRAP_FIELD_MANAGER`], never forced (conflict
///    => [`Error::SsaConflict`]);
/// 5. the default-deny `CiliumNetworkPolicy` is applied; ANY failure (e.g. the
///    Cilium CRD is absent) is [`Error::NetworkIsolationUnavailable`]
///    (transient, requeue) so no data is provisioned without isolation.
pub async fn ensure_tenant<S: Store>(tenant: &str, store: &S, reserved: &[String]) -> Result<()> {
    validate_tenant(tenant, reserved)?;
    let mut desired = build_namespace(tenant);
    if let Some(existing) = store.get_namespace(tenant).await? {
        if !owned_by_tenant(&existing, tenant) {
            tracing::error!(
                namespace = tenant,
                "refusing to apply tenant baseline to a namespace not owned by this tenant"
            );
            return Err(Error::NamespaceNotOwned(format!(
                "namespace {tenant} exists but is not a Nest-managed namespace for tenant \
                 {tenant} (needs control-plane attestation and matching tenant labels)"
            )));
        }
        let terminating = existing.metadata.deletion_timestamp.is_some()
            || existing.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Terminating");
        if terminating {
            return Err(Error::NamespaceNotReady(format!(
                "namespace {tenant} is terminating"
            )));
        }
        desired.metadata.uid = existing.metadata.uid;
        desired.metadata.resource_version = existing.metadata.resource_version;
        if desired.metadata.uid.is_none() || desired.metadata.resource_version.is_none() {
            return Err(Error::NamespaceNotReady(format!(
                "namespace {tenant} lacks API identity"
            )));
        }
        store.apply_tenant_namespace(&desired).await?;
    } else {
        // POST must not adopt a namespace created between the read and write.
        // AlreadyExists propagates and the next reconciliation reauthorizes it.
        store.create_tenant_namespace(&desired).await?;
    }
    if let Err(e) = store
        .apply_tenant_network_policy(tenant, &build_default_deny(tenant))
        .await
    {
        tracing::error!(
            namespace = tenant,
            error = %e,
            "default-deny CiliumNetworkPolicy not applied; refusing to provision without network isolation"
        );
        return Err(Error::NetworkIsolationUnavailable(format!(
            "default-deny CiliumNetworkPolicy not applied in {tenant} (no network isolation): {e}"
        )));
    }
    Ok(())
}

/// Quota gate, read from the tenant's OWN namespace. Only a current explicit
/// False quota condition permits provisioning. `QuotaExceeded=True` is
/// [`Error::QuotaExceeded`] (permanent); a missing `Tenant` CR is
/// [`Error::QuotaUnverifiable`] (transient, fail closed — never "not
/// exceeded"); a lookup failure propagates.
pub async fn check_quota<S: Store>(tenant: &str, store: &S) -> Result<()> {
    match store.tenant_quota(tenant).await? {
        TenantQuota::Exceeded(msg) => Err(Error::QuotaExceeded(msg)),
        TenantQuota::Missing => Err(Error::QuotaUnverifiable(format!(
            "no Tenant CR {tenant} in namespace {tenant}"
        ))),
        TenantQuota::Within => Ok(()),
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
                uid: Some("namespace-uid".into()),
                resource_version: Some("1".into()),
                annotations: Some(BTreeMap::from([(
                    NAMESPACE_OWNER.into(),
                    NAMESPACE_OWNER_VALUE.into(),
                )])),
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

    fn res() -> Vec<String> {
        vec!["nest-lease".into(), "rook-ceph".into()]
    }

    const OWN: [(&str, &str); 2] = [("nest.penguintech.io/managed", "true"), (L_TENANT, "t1")];

    #[tokio::test]
    async fn creates_missing_namespace_with_labels_psa_and_default_deny() {
        let s = FakeStore::new();
        ensure_tenant("t1", &s, &res()).await.unwrap();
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
    async fn namespace_create_and_policy_apply_use_the_dedicated_bootstrap_manager() {
        let s = FakeStore::new();
        ensure_tenant("t1", &s, &res()).await.unwrap();
        let kinds: Vec<_> = s.writes().iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            ["create_tenant_namespace", "apply_tenant_network_policy"]
        );
        let ns = s.namespace("t1").unwrap();
        let np = s.network_policy("t1", "nest-default-deny").unwrap();
        assert_eq!(manager_entries(&ns.metadata, "nest-tenant-bootstrap"), 0);
        assert_eq!(manager_entries(&np.metadata, "nest-tenant-bootstrap"), 1);
        // Never the reconcile manager.
        assert_eq!(manager_entries(&ns.metadata, "nest-svc-storage"), 0);
        assert_eq!(TENANT_BOOTSTRAP_FIELD_MANAGER, "nest-tenant-bootstrap");
    }

    #[test]
    fn apply_bodies_carry_no_server_managed_metadata() {
        // A real apiserver rejects managedFields in an apply body; the fake
        // enforces the same, and this pins the builders.
        let ns = build_namespace("t1");
        assert!(ns.metadata.managed_fields.is_none());
        assert!(ns.metadata.resource_version.is_none());
        let np = build_default_deny("t1");
        assert!(np.metadata.managed_fields.is_none());
        assert!(np.metadata.resource_version.is_none());
    }

    #[tokio::test]
    async fn owned_existing_namespace_converges_idempotently_and_keeps_operator_labels() {
        let mut labels = OWN.to_vec();
        labels.push(("team", "platform"));
        let s = seeded("t1", Some("Active"), &labels);
        ensure_tenant("t1", &s, &res()).await.unwrap();
        let first = s.namespace("t1").unwrap();
        ensure_tenant("t1", &s, &res()).await.unwrap();
        let second = s.namespace("t1").unwrap();
        let l = second.metadata.labels.as_ref().unwrap();
        assert_eq!(l["team"], "platform", "operator label must survive");
        assert_eq!(l["pod-security.kubernetes.io/enforce"], "restricted");
        // Converged: a re-apply changes nothing observable.
        assert_eq!(first, second);
        // The fake only records one apply entry per manager; two applies must
        // have been sent (both under the dedicated manager) for it to matter.
        let apply_writes = s
            .writes()
            .iter()
            .filter(|w| w.kind == "apply_tenant_namespace")
            .count();
        assert_eq!(apply_writes, 2);
        assert_eq!(
            manager_entries(&second.metadata, "nest-tenant-bootstrap"),
            1
        );
    }

    #[tokio::test]
    async fn legacy_labels_alone_are_not_control_plane_attestation() {
        let s = FakeStore::new();
        let mut ns = build_namespace("t1");
        ns.metadata.annotations = None;
        s.seed_namespace(ns);
        assert!(matches!(
            ensure_tenant("t1", &s, &res()).await,
            Err(Error::NamespaceNotOwned(_))
        ));
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn api_create_race_does_not_apply_to_the_winner() {
        use crate::store::{testing::MockApi, KubeStore};
        let api = MockApi::ok_all();
        api.script(
            "GET",
            "/namespaces/t1",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        api.script(
            "POST",
            "/namespaces",
            409,
            MockApi::status_body(409, "AlreadyExists"),
        );
        let store = KubeStore::new(api.client());
        assert!(ensure_tenant("t1", &store, &res()).await.is_err());
        let writes = api.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].method, "POST");
        assert_eq!(
            writes[0].body["metadata"]["annotations"][NAMESPACE_OWNER],
            NAMESPACE_OWNER_VALUE
        );
    }

    #[tokio::test]
    async fn api_existing_namespace_update_carries_identity_preconditions() {
        use crate::store::{testing::MockApi, KubeStore};
        let api = MockApi::ok_all();
        let mut ns = build_namespace("t1");
        ns.metadata.uid = Some("original-uid".into());
        ns.metadata.resource_version = Some("42".into());
        api.script(
            "GET",
            "/namespaces/t1",
            200,
            serde_json::to_value(ns).unwrap(),
        );
        api.script(
            "PATCH",
            "/namespaces/t1",
            409,
            MockApi::status_body(409, "Conflict"),
        );
        let store = KubeStore::new(api.client());
        assert!(ensure_tenant("t1", &store, &res()).await.is_err());
        let writes = api.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].body["metadata"]["uid"], "original-uid");
        assert_eq!(writes[0].body["metadata"]["resourceVersion"], "42");
    }

    #[tokio::test]
    async fn hijack_unowned_existing_namespace_is_permanent_error_with_zero_applies() {
        // spec.tenant=monitoring, namespace exists with no nest labels.
        for victim in ["monitoring", "argocd", "cert-manager", "ingress-nginx"] {
            let s = seeded(victim, Some("Active"), &[("team", "ops")]);
            let e = ensure_tenant(victim, &s, &res()).await.unwrap_err();
            assert!(matches!(e, Error::NamespaceNotOwned(_)), "{victim}: {e:?}");
            assert!(e.is_permanent());
            assert!(s.writes().is_empty(), "{victim}: {:?}", s.writes());
            assert!(s.network_policy(victim, "nest-default-deny").is_none());
            // The victim is byte-for-byte untouched.
            let ns = s.namespace(victim).unwrap();
            assert_eq!(ns.metadata.labels.as_ref().unwrap().len(), 1);
            assert!(ns.metadata.managed_fields.is_none());
        }
    }

    #[tokio::test]
    async fn namespace_without_any_labels_is_not_owned() {
        let s = FakeStore::new();
        s.seed_namespace(Namespace {
            metadata: ObjectMeta {
                name: Some("bare".into()),
                ..ObjectMeta::default()
            },
            ..Namespace::default()
        });
        assert!(matches!(
            ensure_tenant("bare", &s, &res()).await,
            Err(Error::NamespaceNotOwned(_))
        ));
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn namespace_owned_by_a_different_tenant_is_permanent_error() {
        // Labelled managed=true but for tenant "other": spec.tenant=t1 must not adopt it.
        let s = seeded(
            "t1",
            Some("Active"),
            &[("nest.penguintech.io/managed", "true"), (L_TENANT, "other")],
        );
        let e = ensure_tenant("t1", &s, &res()).await.unwrap_err();
        assert!(matches!(e, Error::NamespaceNotOwned(_)), "{e:?}");
        assert!(e.is_permanent());
        assert!(s.writes().is_empty());
        // Tenant label alone (no managed=true) is also insufficient.
        let s = seeded("t1", Some("Active"), &[(L_TENANT, "t1")]);
        assert!(matches!(
            ensure_tenant("t1", &s, &res()).await,
            Err(Error::NamespaceNotOwned(_))
        ));
        // managed=false is insufficient.
        let s = seeded(
            "t1",
            Some("Active"),
            &[("nest.penguintech.io/managed", "false"), (L_TENANT, "t1")],
        );
        assert!(matches!(
            ensure_tenant("t1", &s, &res()).await,
            Err(Error::NamespaceNotOwned(_))
        ));
    }

    #[tokio::test]
    async fn conflicting_psa_label_set_by_another_manager_is_ssa_conflict_not_overwrite() {
        let mut labels = OWN.to_vec();
        labels.push(("pod-security.kubernetes.io/enforce", "privileged"));
        let s = seeded("t1", Some("Active"), &labels);
        let e = ensure_tenant("t1", &s, &res()).await.unwrap_err();
        assert!(matches!(e, Error::SsaConflict { .. }), "{e:?}");
        assert!(!e.is_permanent());
        // Not overwritten, policy not applied.
        let ns = s.namespace("t1").unwrap();
        assert_eq!(
            ns.metadata.labels.as_ref().unwrap()["pod-security.kubernetes.io/enforce"],
            "privileged"
        );
        assert!(s.network_policy("t1", "nest-default-deny").is_none());
    }

    #[tokio::test]
    async fn our_own_previously_applied_labels_never_conflict_with_ourselves() {
        let s = FakeStore::new();
        ensure_tenant("t1", &s, &res()).await.unwrap();
        // Same manager re-applies even if a value was drifted by hand later.
        ensure_tenant("t1", &s, &res()).await.unwrap();
    }

    #[tokio::test]
    async fn terminating_namespace_is_namespace_not_ready_and_writes_nothing() {
        let s = seeded("t1", Some("Terminating"), &OWN);
        let e = ensure_tenant("t1", &s, &res()).await.unwrap_err();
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
                uid: Some("namespace-uid".into()),
                resource_version: Some("1".into()),
                annotations: Some(BTreeMap::from([(
                    NAMESPACE_OWNER.into(),
                    NAMESPACE_OWNER_VALUE.into(),
                )])),
                labels: Some(
                    OWN.iter()
                        .map(|(k, v)| (k.to_string(), v.to_string()))
                        .collect(),
                ),
                deletion_timestamp: Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                    k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
                )),
                ..ObjectMeta::default()
            },
            ..Namespace::default()
        });
        assert!(matches!(
            ensure_tenant("t1", &s, &res()).await,
            Err(Error::NamespaceNotReady(_))
        ));
    }

    #[tokio::test]
    async fn network_policy_failure_fails_closed_with_network_isolation_unavailable() {
        for err in [
            Error::Other("boom".into()),
            // CRD absent (404): loud error, never a silent Ok.
            Error::Kube(kube::Error::Api(
                kube::core::Status::failure(
                    "the server could not find the requested resource",
                    "NotFound",
                )
                .with_code(404)
                .boxed(),
            )),
        ] {
            let s = FakeStore::new();
            s.fail_next_on("apply_tenant_network_policy", err);
            let e = ensure_tenant("t1", &s, &res()).await.unwrap_err();
            assert!(matches!(e, Error::NetworkIsolationUnavailable(_)), "{e:?}");
            assert!(!e.is_permanent(), "must requeue");
            assert!(e.to_string().contains("no network isolation"));
            assert!(s.network_policy("t1", "nest-default-deny").is_none());
        }
    }

    #[tokio::test]
    async fn namespace_apply_failure_is_fatal_and_skips_the_policy() {
        let s = FakeStore::new();
        s.fail_next_on(
            "create_tenant_namespace",
            Error::SsaConflict {
                kind: "Namespace".into(),
                name: "t1".into(),
            },
        );
        assert!(matches!(
            ensure_tenant("t1", &s, &res()).await,
            Err(Error::SsaConflict { .. })
        ));
        assert!(s.network_policy("t1", "nest-default-deny").is_none());
    }

    #[tokio::test]
    async fn get_namespace_failure_propagates() {
        let s = FakeStore::new();
        s.fail_next_on("get_namespace", Error::Other("api down".into()));
        assert!(ensure_tenant("t1", &s, &res()).await.is_err());
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn reserved_and_invalid_tenants_are_refused_before_any_call() {
        for bad in [
            "kube-system",
            "kube-public",
            "kube-node-lease",
            "default",
            "nest",
            "nest-controller",
            "rook-ceph",
            "system",
            // dynamic: from `res()` (lease namespace)
            "nest-lease",
            "",
            "Has_Upper",
            "-lead",
            "trail-",
            &"a".repeat(64),
        ] {
            let s = FakeStore::new();
            let e = ensure_tenant(bad, &s, &res()).await.unwrap_err();
            assert!(matches!(e, Error::InvalidSpec(_)), "{bad}: {e:?}");
            assert!(e.is_permanent());
            assert!(s.writes().is_empty(), "{bad}");
        }
    }

    #[test]
    fn reserved_namespaces_include_configured_lease_and_rgw_namespaces() {
        let cfg = Config {
            owned_types: Default::default(),
            rgw: RgwConfig {
                store: "s".into(),
                namespace: "ceph-custom".into(),
                endpoint: "http://rgw".into(),
            },
            lease_namespace: "lease-ns".into(),
            provider_timeout: std::time::Duration::from_secs(1),
            provision_timeout: std::time::Duration::from_secs(1),
        };
        let r = reserved_namespaces(&cfg);
        for want in ["lease-ns", "ceph-custom", "system", "nest", "default"] {
            assert!(r.iter().any(|x| x == want), "{want} missing from {r:?}");
        }
    }

    #[tokio::test]
    async fn dynamic_reserved_namespaces_are_enforced() {
        let s = FakeStore::new();
        let r = vec!["ceph-custom".to_string(), "lease-ns".to_string()];
        for bad in ["ceph-custom", "lease-ns"] {
            assert!(matches!(
                ensure_tenant(bad, &s, &r).await,
                Err(Error::InvalidSpec(_))
            ));
        }
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn quota_exceeded_condition_blocks() {
        let s = FakeStore::new();
        s.set_quota_exceeded("t1", "pods");
        let e = check_quota("t1", &s).await.unwrap_err();
        assert!(
            matches!(&e, Error::QuotaExceeded(m) if m == "pods"),
            "{e:?}"
        );
        assert!(e.is_permanent());
        s.seed_tenant_within_quota("t2");
        check_quota("t2", &s).await.unwrap();
    }

    #[tokio::test]
    async fn missing_tenant_cr_fails_closed() {
        // An absent Tenant CR is NOT "not exceeded".
        let s = FakeStore::new();
        let e = check_quota("ghost", &s).await.unwrap_err();
        assert!(matches!(e, Error::QuotaUnverifiable(_)), "{e:?}");
        assert!(!e.is_permanent(), "requeue until the Tenant CR exists");
    }

    #[tokio::test]
    async fn quota_is_read_from_the_tenants_own_namespace_only() {
        // The Tenant CR for t1 is exceeded; an attacker DataResource in some
        // other namespace cannot redirect the lookup (no dr_ns parameter).
        let s = FakeStore::new();
        s.set_quota_exceeded("t1", "full");
        assert!(check_quota("t1", &s).await.is_err());
        assert!(matches!(
            check_quota("t1-lookalike", &s).await,
            Err(Error::QuotaUnverifiable(_))
        ));
    }

    #[tokio::test]
    async fn quota_lookup_failure_propagates() {
        let s = FakeStore::new();
        s.fail_next_on("tenant_quota", Error::Other("x".into()));
        let e = check_quota("t1", &s).await.unwrap_err();
        assert!(matches!(e, Error::Other(_)));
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

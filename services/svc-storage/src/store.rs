//! The `Store` seam between `svc-storage` reconcilers and the Kubernetes API,
//! plus the Server-Side-Apply (SSA) ownership core: every write carries the
//! `nest-svc-storage` field manager so a stray write by the Go controller
//! surfaces as an SSA conflict instead of a silent split-brain (program §5.7).
//!
//! Reconcilers depend on the [`Store`] trait only; [`KubeStore`] is the real
//! `kube::Client` implementation and `testing::{FakeStore, MockApi}` are the
//! test doubles.

use std::future::Future;

use k8s_openapi::api::core::v1::{Namespace, PersistentVolumeClaim, Secret};
use k8s_openapi::api::storage::v1::StorageClass;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, DynamicObject, Patch, PatchParams, PostParams};
use kube::core::{ApiResource, GroupVersionKind};
use kube::Client;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;

use crate::crd::{DataResource, DataResourceStatus};
use crate::error::{Error, Result};

/// SSA field manager for every write this controller makes. The Go controller
/// uses a different manager, so the two controllers cannot silently fight.
pub const FIELD_MANAGER: &str = "nest-svc-storage";

/// SSA field manager for the tenant-namespace baseline (Namespace + PSA labels +
/// default-deny `CiliumNetworkPolicy`). Deliberately distinct from
/// [`FIELD_MANAGER`] and shared by every Rust controller that ensures a tenant
/// namespace, so they converge on one owner instead of split-braining it
/// (interim until issue #46 centralises tenant-namespace provisioning).
pub const TENANT_BOOTSTRAP_FIELD_MANAGER: &str = "nest-tenant-bootstrap";

/// Label naming the owning `DataResource` on every child object.
pub const LABEL_DATARESOURCE: &str = "nest.penguintech.io/dataresource";
/// Label naming the owning `DataResource`'s namespace (absent on legacy
/// Go-created children).
pub const LABEL_DATARESOURCE_NS: &str = "nest.penguintech.io/dataresource-namespace";

/// Quota state read from a tenant's own `Tenant` CR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TenantQuota {
    /// No `Tenant` CR exists in the tenant's namespace: quota cannot be
    /// verified, so callers must fail closed (never treat as "not exceeded").
    Missing,
    /// The Tenant has an explicit False decision observing its current generation.
    Within,
    /// The `Tenant` CR reports `QuotaExceeded=True` with this message.
    Exceeded(String),
}

/// How an apply treats field-manager conflicts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyMode {
    /// Plain SSA apply: a conflict with another manager is an error
    /// ([`Error::SsaConflict`]).
    Normal,
    /// One-time adoption of an object created by another manager (the Go
    /// controller): forced SSA apply that takes over conflicting fields.
    Adopt,
}

/// Child kinds whose `ownerReferences` can be stripped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChildKind {
    /// `PersistentVolumeClaim`.
    Pvc,
    /// `Secret`.
    Secret,
}

impl ChildKind {
    /// Kubernetes kind name, for logs and errors.
    pub fn as_str(self) -> &'static str {
        match self {
            ChildKind::Pvc => "PersistentVolumeClaim",
            ChildKind::Secret => "Secret",
        }
    }
}

/// Chooses the apply mode for an object fetched from the cluster. We own an
/// object only when `managedFields` has an `operation: Apply` entry for
/// [`FIELD_MANAGER`]. An entry of ours with operation `Update`/`Create` (left by
/// our JSON patch in `strip_owner_refs` or a create POST on a Go-created
/// object) does NOT count: the Go-owned fields are still unclaimed, so it must
/// be adopted (forced) or a non-forced apply would conflict forever. An absent
/// object applies normally.
pub fn mode_for(existing: Option<&ObjectMeta>) -> ApplyMode {
    match existing {
        None => ApplyMode::Normal,
        Some(meta) => {
            let ours = meta
                .managed_fields
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|e| {
                    e.manager.as_deref() == Some(FIELD_MANAGER)
                        && e.operation.as_deref() == Some("Apply")
                });
            if ours {
                ApplyMode::Normal
            } else {
                ApplyMode::Adopt
            }
        }
    }
}

/// True when `meta` is a child of DataResource `dr_ns/dr_name`: the
/// `dataresource` label matches and the `dataresource-namespace` label either
/// matches or is absent (legacy Go-created children carry no namespace label).
pub fn owned_by(meta: &ObjectMeta, dr_ns: &str, dr_name: &str) -> bool {
    let Some(labels) = meta.labels.as_ref() else {
        return false;
    };
    if labels.get(LABEL_DATARESOURCE).map(String::as_str) != Some(dr_name) {
        return false;
    }
    labels
        .get(LABEL_DATARESOURCE_NS)
        .is_none_or(|ns| ns == dr_ns)
}

/// Every cluster interaction `svc-storage` reconcilers need. Object-returning
/// methods yield `None` for 404; delete methods treat 404 as success; apply
/// methods are Server-Side-Apply under [`FIELD_MANAGER`].
pub trait Store: Send + Sync {
    /// Gets a Namespace.
    fn get_namespace(&self, name: &str) -> impl Future<Output = Result<Option<Namespace>>> + Send;
    /// Creates only; an existing namespace is never adopted by this operation.
    fn create_tenant_namespace(&self, ns: &Namespace) -> impl Future<Output = Result<()>> + Send;
    /// Server-Side-Applies a tenant Namespace under
    /// [`TENANT_BOOTSTRAP_FIELD_MANAGER`] (never forced: a conflicting field set
    /// by another manager is [`Error::SsaConflict`], not silently overwritten).
    fn apply_tenant_namespace(&self, ns: &Namespace) -> impl Future<Output = Result<()>> + Send;
    /// Server-Side-Applies the default-deny `CiliumNetworkPolicy` `cnp` in `ns`
    /// under [`TENANT_BOOTSTRAP_FIELD_MANAGER`] (never forced).
    fn apply_tenant_network_policy(
        &self,
        ns: &str,
        cnp: &DynamicObject,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Gets a PVC.
    fn get_pvc(
        &self,
        ns: &str,
        name: &str,
    ) -> impl Future<Output = Result<Option<PersistentVolumeClaim>>> + Send;
    /// SSA-applies a PVC (namespace/name from its metadata).
    fn apply_pvc(
        &self,
        pvc: &PersistentVolumeClaim,
        mode: ApplyMode,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Deletes a PVC; 404 is success.
    fn delete_pvc(&self, ns: &str, name: &str) -> impl Future<Output = Result<()>> + Send;
    /// Gets a (cluster-scoped) StorageClass.
    fn get_storage_class(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<StorageClass>>> + Send;
    /// Gets a Secret.
    fn get_secret(
        &self,
        ns: &str,
        name: &str,
    ) -> impl Future<Output = Result<Option<Secret>>> + Send;
    /// SSA-applies a Secret.
    fn apply_secret(&self, s: &Secret, mode: ApplyMode) -> impl Future<Output = Result<()>> + Send;
    /// Deletes a Secret; 404 is success.
    fn delete_secret(&self, ns: &str, name: &str) -> impl Future<Output = Result<()>> + Send;
    /// Gets a `ceph.rook.io/v1` `CephObjectStoreUser`.
    fn get_object_store_user(
        &self,
        ns: &str,
        name: &str,
    ) -> impl Future<Output = Result<Option<DynamicObject>>> + Send;
    /// SSA-applies a `CephObjectStoreUser`.
    fn apply_object_store_user(
        &self,
        o: &DynamicObject,
        mode: ApplyMode,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Deletes a `CephObjectStoreUser`; 404 is success.
    fn delete_object_store_user(
        &self,
        ns: &str,
        name: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Removes the `ownerReferences` entry with UID `owner_uid` from a child
    /// (JSON patch guarded by a `resourceVersion` test); other owners are kept.
    fn strip_owner_refs(
        &self,
        kind: ChildKind,
        ns: &str,
        name: &str,
        owner_uid: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Reads Tenant CR `tenant` from the TENANT'S OWN namespace `tenant` (never
    /// the attacker-chosen DataResource namespace). An absent CR is
    /// [`TenantQuota::Missing`], not "within quota".
    fn tenant_quota(&self, tenant: &str) -> impl Future<Output = Result<TenantQuota>> + Send;
    /// Merge-patches the `/status` subresource of a DataResource.
    fn patch_status(
        &self,
        dr_ns: &str,
        dr_name: &str,
        status: &DataResourceStatus,
    ) -> impl Future<Output = Result<()>> + Send;
    /// SSA metadata-only apply of one annotation on a DataResource.
    fn apply_dr_annotation(
        &self,
        dr_ns: &str,
        dr_name: &str,
        key: &str,
        value: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Replaces a DataResource's finalizers via merge patch guarded by a
    /// `metadata.resourceVersion` precondition; a stale version (409) is
    /// [`Error::Kube`] so the caller requeues.
    fn replace_finalizers(
        &self,
        dr_ns: &str,
        dr_name: &str,
        resource_version: &str,
        finalizers: &[String],
    ) -> impl Future<Output = Result<()>> + Send;
}

/// Returns the HTTP status code of a `kube::Error::Api`, if it is one.
fn api_code(e: &kube::Error) -> Option<u16> {
    match e {
        kube::Error::Api(s) => Some(s.code),
        _ => None,
    }
}

/// Converts a `get_opt` result (404 is already `Ok(None)` there) into the
/// crate `Result`, mapping any error to [`Error::Kube`].
fn opt<T>(r: std::result::Result<Option<T>, kube::Error>) -> Result<Option<T>> {
    r.map_err(Error::from)
}

/// Maps a delete/create result, treating `tolerated` (404 for delete, 409 for
/// create) as success.
fn tolerate<T>(r: std::result::Result<T, kube::Error>, tolerated: u16) -> Result<()> {
    match r {
        Ok(_) => Ok(()),
        Err(e) if api_code(&e) == Some(tolerated) => Ok(()),
        Err(e) => Err(Error::Kube(e)),
    }
}

/// Maps an SSA apply result: a 409 Conflict becomes [`Error::SsaConflict`].
fn map_apply<T>(r: std::result::Result<T, kube::Error>, kind: &str, name: &str) -> Result<()> {
    match r {
        Ok(_) => Ok(()),
        Err(e) if api_code(&e) == Some(409) => Err(Error::SsaConflict {
            kind: kind.to_string(),
            name: name.to_string(),
        }),
        Err(e) => Err(Error::Kube(e)),
    }
}

/// Builds apply params under [`FIELD_MANAGER`]; `Adopt` forces and logs.
fn apply_params(mode: ApplyMode, kind: &str, ns: &str, name: &str) -> PatchParams {
    let pp = PatchParams::apply(FIELD_MANAGER);
    match mode {
        ApplyMode::Normal => pp,
        ApplyMode::Adopt => {
            tracing::warn!(
                adopting = true,
                kind,
                namespace = ns,
                name,
                "forced SSA apply to adopt an object created by another field manager"
            );
            pp.force()
        }
    }
}

/// Plain (never forced) SSA params under [`TENANT_BOOTSTRAP_FIELD_MANAGER`].
fn bootstrap_params() -> PatchParams {
    PatchParams::apply(TENANT_BOOTSTRAP_FIELD_MANAGER)
}

/// Non-apply write params (merge/JSON patch) under [`FIELD_MANAGER`].
fn write_params() -> PatchParams {
    PatchParams {
        field_manager: Some(FIELD_MANAGER.to_string()),
        ..PatchParams::default()
    }
}

/// Extracts `(namespace, name)` from object metadata or errors.
fn ns_name(meta: &ObjectMeta) -> Result<(&str, &str)> {
    let ns = meta.namespace.as_deref().ok_or(Error::MissingNamespace)?;
    let name = meta.name.as_deref().ok_or(Error::MissingName)?;
    Ok((ns, name))
}

/// `ApiResource` for Rook's `CephObjectStoreUser`.
fn osu_resource() -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(
        "ceph.rook.io",
        "v1",
        "CephObjectStoreUser",
    ))
}

/// `ApiResource` for Cilium's `CiliumNetworkPolicy`.
fn cilium_policy_resource() -> ApiResource {
    ApiResource::from_gvk_with_plural(
        &GroupVersionKind::gvk("cilium.io", "v2", "CiliumNetworkPolicy"),
        "ciliumnetworkpolicies",
    )
}

/// `ApiResource` for the Go-owned `Tenant` CR.
fn tenant_resource() -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(
        "nest.penguintech.io",
        "v1",
        "Tenant",
    ))
}

/// The real [`Store`], backed by a `kube::Client`.
#[derive(Clone)]
pub struct KubeStore {
    client: Client,
}

impl KubeStore {
    /// Wraps a `kube::Client`.
    pub fn new(client: Client) -> Self {
        Self { client }
    }

    /// Namespaced typed API.
    fn ns_api<K>(&self, ns: &str) -> Api<K>
    where
        K: kube::Resource<Scope = kube::core::NamespaceResourceScope>,
        K::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), ns)
    }

    /// Gets a child's `(resourceVersion, ownerReferences)` and JSON-patches the
    /// owner list minus `owner_uid`, guarded by a `resourceVersion` test.
    async fn strip_refs<K>(&self, ns: &str, name: &str, owner_uid: &str) -> Result<()>
    where
        K: kube::Resource<Scope = kube::core::NamespaceResourceScope>
            + Clone
            + DeserializeOwned
            + Serialize
            + std::fmt::Debug,
        K::DynamicType: Default,
    {
        let api: Api<K> = self.ns_api(ns);
        let Some(obj) = opt(api.get_opt(name).await)? else {
            return Ok(());
        };
        let meta = obj.meta();
        let refs = meta.owner_references.clone().unwrap_or_default();
        let kept: Vec<_> = refs.iter().filter(|r| r.uid != owner_uid).collect();
        if kept.len() == refs.len() {
            return Ok(());
        }
        let rv = meta.resource_version.clone().unwrap_or_default();
        let patch: json_patch::Patch = serde_json::from_value(json!([
            {"op": "test", "path": "/metadata/resourceVersion", "value": rv},
            {"op": "replace", "path": "/metadata/ownerReferences", "value": kept},
        ]))?;
        api.patch(name, &write_params(), &Patch::Json::<()>(patch))
            .await?;
        Ok(())
    }
}

impl Store for KubeStore {
    async fn get_namespace(&self, name: &str) -> Result<Option<Namespace>> {
        let api: Api<Namespace> = Api::all(self.client.clone());
        opt(api.get_opt(name).await)
    }

    async fn create_tenant_namespace(&self, ns: &Namespace) -> Result<()> {
        Api::<Namespace>::all(self.client.clone())
            .create(
                &PostParams {
                    field_manager: Some(TENANT_BOOTSTRAP_FIELD_MANAGER.into()),
                    ..PostParams::default()
                },
                ns,
            )
            .await?;
        Ok(())
    }

    async fn apply_tenant_namespace(&self, ns: &Namespace) -> Result<()> {
        let name = ns.metadata.name.as_deref().ok_or(Error::MissingName)?;
        let api: Api<Namespace> = Api::all(self.client.clone());
        let r = api
            .patch(name, &bootstrap_params(), &Patch::Apply(ns))
            .await;
        map_apply(r, "Namespace", name)
    }

    async fn apply_tenant_network_policy(&self, ns: &str, cnp: &DynamicObject) -> Result<()> {
        let name = cnp.metadata.name.as_deref().ok_or(Error::MissingName)?;
        let ar = cilium_policy_resource();
        // SSA needs apiVersion/kind in the body; stamp them if the caller did not.
        let mut body = cnp.clone();
        if body.types.is_none() {
            body.types = Some(kube::core::TypeMeta {
                api_version: ar.api_version.clone(),
                kind: ar.kind.clone(),
            });
        }
        let api = Api::<DynamicObject>::namespaced_with(self.client.clone(), ns, &ar);
        let r = api
            .patch(name, &bootstrap_params(), &Patch::Apply(&body))
            .await;
        map_apply(r, "CiliumNetworkPolicy", name)
    }

    async fn get_pvc(&self, ns: &str, name: &str) -> Result<Option<PersistentVolumeClaim>> {
        opt(self.ns_api::<PersistentVolumeClaim>(ns).get_opt(name).await)
    }

    async fn apply_pvc(&self, pvc: &PersistentVolumeClaim, mode: ApplyMode) -> Result<()> {
        let (ns, name) = ns_name(&pvc.metadata)?;
        let pp = apply_params(mode, "PersistentVolumeClaim", ns, name);
        let r = self
            .ns_api::<PersistentVolumeClaim>(ns)
            .patch(name, &pp, &Patch::Apply(pvc))
            .await;
        map_apply(r, "PersistentVolumeClaim", name)
    }

    async fn delete_pvc(&self, ns: &str, name: &str) -> Result<()> {
        let api: Api<PersistentVolumeClaim> = self.ns_api(ns);
        tolerate(api.delete(name, &DeleteParams::default()).await, 404)
    }

    async fn get_storage_class(&self, name: &str) -> Result<Option<StorageClass>> {
        let api: Api<StorageClass> = Api::all(self.client.clone());
        opt(api.get_opt(name).await)
    }

    async fn get_secret(&self, ns: &str, name: &str) -> Result<Option<Secret>> {
        opt(self.ns_api::<Secret>(ns).get_opt(name).await)
    }

    async fn apply_secret(&self, s: &Secret, mode: ApplyMode) -> Result<()> {
        let (ns, name) = ns_name(&s.metadata)?;
        let pp = apply_params(mode, "Secret", ns, name);
        let r = self
            .ns_api::<Secret>(ns)
            .patch(name, &pp, &Patch::Apply(s))
            .await;
        map_apply(r, "Secret", name)
    }

    async fn delete_secret(&self, ns: &str, name: &str) -> Result<()> {
        let api: Api<Secret> = self.ns_api(ns);
        tolerate(api.delete(name, &DeleteParams::default()).await, 404)
    }

    async fn get_object_store_user(&self, ns: &str, name: &str) -> Result<Option<DynamicObject>> {
        let api = Api::<DynamicObject>::namespaced_with(self.client.clone(), ns, &osu_resource());
        opt(api.get_opt(name).await)
    }

    async fn apply_object_store_user(&self, o: &DynamicObject, mode: ApplyMode) -> Result<()> {
        let (ns, name) = ns_name(&o.metadata)?;
        let ar = osu_resource();
        // SSA needs apiVersion/kind in the body; stamp them if the caller did not.
        let mut body = o.clone();
        if body.types.is_none() {
            body.types = Some(kube::core::TypeMeta {
                api_version: ar.api_version.clone(),
                kind: ar.kind.clone(),
            });
        }
        let pp = apply_params(mode, "CephObjectStoreUser", ns, name);
        let api = Api::<DynamicObject>::namespaced_with(self.client.clone(), ns, &ar);
        let r = api.patch(name, &pp, &Patch::Apply(&body)).await;
        map_apply(r, "CephObjectStoreUser", name)
    }

    async fn delete_object_store_user(&self, ns: &str, name: &str) -> Result<()> {
        let api = Api::<DynamicObject>::namespaced_with(self.client.clone(), ns, &osu_resource());
        tolerate(api.delete(name, &DeleteParams::default()).await, 404)
    }

    async fn strip_owner_refs(
        &self,
        kind: ChildKind,
        ns: &str,
        name: &str,
        owner_uid: &str,
    ) -> Result<()> {
        match kind {
            ChildKind::Pvc => {
                self.strip_refs::<PersistentVolumeClaim>(ns, name, owner_uid)
                    .await
            }
            ChildKind::Secret => self.strip_refs::<Secret>(ns, name, owner_uid).await,
        }
    }

    async fn tenant_quota(&self, tenant: &str) -> Result<TenantQuota> {
        let api =
            Api::<DynamicObject>::namespaced_with(self.client.clone(), tenant, &tenant_resource());
        let Some(obj) = opt(api.get_opt(tenant).await)? else {
            return Ok(TenantQuota::Missing);
        };
        let unverifiable = || {
            Error::QuotaUnverifiable(format!(
                "Tenant {tenant} has no current, explicit quota decision"
            ))
        };
        let conditions = obj
            .data
            .pointer("/status/conditions")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(unverifiable)?;
        let mut matching = conditions
            .iter()
            .filter(|c| c.get("type").and_then(serde_json::Value::as_str) == Some("QuotaExceeded"));
        let condition = matching.next().ok_or_else(unverifiable)?;
        if matching.next().is_some() {
            return Err(unverifiable());
        }
        match condition.get("status").and_then(serde_json::Value::as_str) {
            Some("True") => Ok(TenantQuota::Exceeded(
                condition
                    .get("message")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("quota exceeded")
                    .to_string(),
            )),
            Some("False")
                if obj.metadata.generation.is_some_and(|generation| {
                    generation > 0
                        && condition
                            .get("observedGeneration")
                            .and_then(serde_json::Value::as_i64)
                            == Some(generation)
                }) =>
            {
                Ok(TenantQuota::Within)
            }
            _ => Err(unverifiable()),
        }
    }

    async fn patch_status(
        &self,
        dr_ns: &str,
        dr_name: &str,
        status: &DataResourceStatus,
    ) -> Result<()> {
        let patch = Patch::Merge(json!({ "status": status }));
        self.ns_api::<DataResource>(dr_ns)
            .patch_status(dr_name, &write_params(), &patch)
            .await?;
        Ok(())
    }

    async fn apply_dr_annotation(
        &self,
        dr_ns: &str,
        dr_name: &str,
        key: &str,
        value: &str,
    ) -> Result<()> {
        let body = json!({
            "apiVersion": "nest.penguintech.io/v1",
            "kind": "DataResource",
            "metadata": {"name": dr_name, "annotations": {key: value}},
        });
        let r = self
            .ns_api::<DataResource>(dr_ns)
            .patch(
                dr_name,
                &PatchParams::apply(FIELD_MANAGER),
                &Patch::Apply(body),
            )
            .await;
        map_apply(r, "DataResource", dr_name)
    }

    async fn replace_finalizers(
        &self,
        dr_ns: &str,
        dr_name: &str,
        resource_version: &str,
        finalizers: &[String],
    ) -> Result<()> {
        let patch = Patch::Merge(json!({
            "metadata": {"resourceVersion": resource_version, "finalizers": finalizers}
        }));
        self.ns_api::<DataResource>(dr_ns)
            .patch(dr_name, &write_params(), &patch)
            .await?;
        Ok(())
    }
}

/// Test doubles consumed by the reconciler tests (T11-T17, T30).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod testing {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::{Arc, Mutex};

    use k8s_openapi::apimachinery::pkg::apis::meta::v1::ManagedFieldsEntry;

    use super::*;

    /// One recorded request seen by [`MockApi`].
    #[derive(Clone, Debug)]
    pub struct Req {
        /// HTTP method.
        pub method: String,
        /// URL path.
        pub path: String,
        /// Raw query string (empty if none).
        pub query: String,
        /// Parsed JSON body (`Null` when empty).
        pub body: serde_json::Value,
    }

    /// A scripted response rule: first rule whose method and path-substring
    /// match wins.
    struct Rule {
        method: &'static str,
        path_contains: String,
        status: u16,
        body: serde_json::Value,
    }

    /// A `kube::Client` backed by `tower::service_fn` that records every
    /// request and answers from scripted rules, else a per-resource default.
    #[derive(Clone)]
    pub struct MockApi {
        reqs: Arc<Mutex<Vec<Req>>>,
        rules: Arc<Mutex<Vec<Rule>>>,
    }

    impl MockApi {
        /// Every request succeeds with a minimal valid object for its path.
        pub fn ok_all() -> Self {
            Self {
                reqs: Arc::new(Mutex::new(Vec::new())),
                rules: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// Scripts `(status, body)` for requests with `method` whose path
        /// contains `path_contains`.
        pub fn script(
            &self,
            method: &'static str,
            path_contains: &str,
            status: u16,
            body: serde_json::Value,
        ) -> &Self {
            self.rules.lock().unwrap().push(Rule {
                method,
                path_contains: path_contains.to_string(),
                status,
                body,
            });
            self
        }

        /// A K8s `Status` failure body.
        pub fn status_body(code: u16, reason: &str) -> serde_json::Value {
            json!({"kind":"Status","apiVersion":"v1","status":"Failure",
                   "message":reason,"reason":reason,"code":code})
        }

        /// All recorded requests.
        pub fn requests(&self) -> Vec<Req> {
            self.reqs.lock().unwrap().clone()
        }

        /// Recorded non-GET requests.
        pub fn writes(&self) -> Vec<Req> {
            self.requests()
                .into_iter()
                .filter(|r| r.method != "GET")
                .collect()
        }

        /// Default success body for a request, derived from its path.
        fn canned(method: &str, path: &str) -> serde_json::Value {
            if method == "DELETE" {
                return json!({"kind":"Status","apiVersion":"v1","status":"Success","code":200});
            }
            let (api_version, kind) = if path.contains("/dataresources") {
                ("nest.penguintech.io/v1", "DataResource")
            } else if path.contains("/persistentvolumeclaims") {
                ("v1", "PersistentVolumeClaim")
            } else if path.contains("/secrets") {
                ("v1", "Secret")
            } else if path.contains("/ciliumnetworkpolicies") {
                ("cilium.io/v2", "CiliumNetworkPolicy")
            } else if path.contains("/cephobjectstoreusers") {
                ("ceph.rook.io/v1", "CephObjectStoreUser")
            } else if path.contains("/tenants") {
                ("nest.penguintech.io/v1", "Tenant")
            } else {
                ("v1", "Namespace")
            };
            let mut v = json!({"apiVersion":api_version,"kind":kind,"metadata":{"name":"x"}});
            if kind == "DataResource" {
                v["spec"] = json!({"type":"pvc/block","tenant":"t"});
            }
            v
        }

        /// Builds the `kube::Client` over this mock.
        pub fn client(&self) -> Client {
            let reqs = self.reqs.clone();
            let rules = self.rules.clone();
            let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
                let reqs = reqs.clone();
                let rules = rules.clone();
                async move {
                    let method = req.method().to_string();
                    let path = req.uri().path().to_string();
                    let query = req.uri().query().unwrap_or("").to_string();
                    let bytes = req
                        .into_body()
                        .collect_bytes()
                        .await
                        .map_err(|e| std::io::Error::other(e.to_string()))?;
                    let body = if bytes.is_empty() {
                        serde_json::Value::Null
                    } else {
                        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
                    };
                    reqs.lock().unwrap().push(Req {
                        method: method.clone(),
                        path: path.clone(),
                        query,
                        body,
                    });
                    let scripted = rules
                        .lock()
                        .unwrap()
                        .iter()
                        .find(|r| r.method == method && path.contains(&r.path_contains))
                        .map(|r| (r.status, r.body.clone()));
                    let (code, out) =
                        scripted.unwrap_or_else(|| (200, Self::canned(&method, &path)));
                    let resp = http::Response::builder()
                        .status(code)
                        .header("content-type", "application/json")
                        .body(kube::client::Body::from(serde_json::to_vec(&out).unwrap()))
                        .unwrap();
                    Ok::<_, std::io::Error>(resp)
                }
            });
            Client::new(svc, "default")
        }
    }

    /// One recorded write made through [`FakeStore`].
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Write {
        /// Operation / kind, e.g. `"apply_pvc"`, `"delete_secret"`.
        pub kind: &'static str,
        /// Target namespace (empty for cluster-scoped).
        pub ns: String,
        /// Target name.
        pub name: String,
        /// Apply mode for apply operations, `None` otherwise.
        pub mode: Option<ApplyMode>,
    }

    /// Mutable state behind [`FakeStore`].
    #[derive(Default)]
    struct State {
        namespaces: BTreeMap<String, Namespace>,
        netpols: BTreeMap<(String, String), DynamicObject>,
        pvcs: BTreeMap<(String, String), PersistentVolumeClaim>,
        secrets: BTreeMap<(String, String), Secret>,
        classes: BTreeMap<String, StorageClass>,
        osus: BTreeMap<(String, String), DynamicObject>,
        quota: BTreeMap<String, Option<String>>,
        bootstrap_labels: BTreeMap<String, std::collections::BTreeSet<String>>,
        statuses: BTreeMap<(String, String), DataResourceStatus>,
        annotations: BTreeMap<(String, String, String), String>,
        finalizers: BTreeMap<(String, String), Vec<String>>,
        finalizer_log: Vec<Vec<String>>,
        writes: Vec<Write>,
        failures: VecDeque<(Option<&'static str>, Error)>,
    }

    /// In-memory [`Store`] for reconciler tests. Records every write, models
    /// SSA ownership (a `Normal` apply over an object we do not manage is an
    /// [`Error::SsaConflict`]), and can be scripted to fail.
    #[derive(Default, Clone)]
    pub struct FakeStore {
        st: Arc<Mutex<State>>,
    }

    /// True when `meta.managedFields` has an entry for `manager` with `operation`.
    fn has_entry(meta: &ObjectMeta, manager: &str, operation: &str) -> bool {
        meta.managed_fields.iter().flatten().any(|e| {
            e.manager.as_deref() == Some(manager) && e.operation.as_deref() == Some(operation)
        })
    }

    /// Records a `managedFields` entry for our manager with `operation` unless
    /// one exists (what the apiserver does: `Apply` for SSA, `Update` for a
    /// patch/create carrying `fieldManager`).
    fn stamp(meta: &mut ObjectMeta, operation: &str) {
        stamp_as(meta, FIELD_MANAGER, operation);
    }

    /// [`stamp`] for an explicit field `manager`.
    fn stamp_as(meta: &mut ObjectMeta, manager: &str, operation: &str) {
        if has_entry(meta, manager, operation) {
            return;
        }
        meta.managed_fields
            .get_or_insert_with(Vec::new)
            .push(ManagedFieldsEntry {
                manager: Some(manager.to_string()),
                operation: Some(operation.to_string()),
                ..ManagedFieldsEntry::default()
            });
    }

    impl FakeStore {
        /// Empty store.
        pub fn new() -> Self {
            Self::default()
        }

        /// Makes the next call to any method fail with `err`.
        pub fn fail_next(&self, err: Error) {
            self.st.lock().unwrap().failures.push_back((None, err));
        }

        /// Makes the next call to method `op` (e.g. `"apply_pvc"`) fail with `err`.
        pub fn fail_next_on(&self, op: &'static str, err: Error) {
            self.st.lock().unwrap().failures.push_back((Some(op), err));
        }

        /// All recorded writes, in order.
        pub fn writes(&self) -> Vec<Write> {
            self.st.lock().unwrap().writes.clone()
        }

        /// Seeds a PVC (as if pre-existing, e.g. Go-created).
        pub fn seed_pvc(&self, pvc: PersistentVolumeClaim) {
            let k = key(&pvc.metadata);
            self.st.lock().unwrap().pvcs.insert(k, pvc);
        }

        /// Seeds a Secret.
        pub fn seed_secret(&self, s: Secret) {
            let k = key(&s.metadata);
            self.st.lock().unwrap().secrets.insert(k, s);
        }

        /// Seeds a Namespace.
        pub fn seed_namespace(&self, ns: Namespace) {
            let n = ns.metadata.name.clone().unwrap_or_default();
            self.st.lock().unwrap().namespaces.insert(n, ns);
        }

        /// The stored Namespace `name`, if any.
        pub fn namespace(&self, name: &str) -> Option<Namespace> {
            self.st.lock().unwrap().namespaces.get(name).cloned()
        }

        /// The stored default-deny policy `name` in `ns`, if any.
        pub fn network_policy(&self, ns: &str, name: &str) -> Option<DynamicObject> {
            self.st
                .lock()
                .unwrap()
                .netpols
                .get(&(ns.to_string(), name.to_string()))
                .cloned()
        }

        /// Seeds a StorageClass.
        pub fn seed_storage_class(&self, sc: StorageClass) {
            let n = sc.metadata.name.clone().unwrap_or_default();
            self.st.lock().unwrap().classes.insert(n, sc);
        }

        /// Seeds a `CephObjectStoreUser`.
        pub fn seed_object_store_user(&self, o: DynamicObject) {
            let k = key(&o.metadata);
            self.st.lock().unwrap().osus.insert(k, o);
        }

        /// Marks Tenant `tenant` (in its own namespace) quota-exceeded with `message`.
        pub fn set_quota_exceeded(&self, tenant: &str, message: &str) {
            self.st
                .lock()
                .unwrap()
                .quota
                .insert(tenant.into(), Some(message.into()));
        }

        /// Seeds a Tenant CR for `tenant` that is within quota.
        pub fn seed_tenant_within_quota(&self, tenant: &str) {
            self.st.lock().unwrap().quota.insert(tenant.into(), None);
        }

        /// Last status patched onto `dr_ns/dr_name`.
        pub fn status(&self, dr_ns: &str, dr_name: &str) -> Option<DataResourceStatus> {
            self.st
                .lock()
                .unwrap()
                .statuses
                .get(&(dr_ns.into(), dr_name.into()))
                .cloned()
        }

        /// Annotation applied to `dr_ns/dr_name` under `key`.
        pub fn annotation(&self, dr_ns: &str, dr_name: &str, key: &str) -> Option<String> {
            self.st
                .lock()
                .unwrap()
                .annotations
                .get(&(dr_ns.into(), dr_name.into(), key.into()))
                .cloned()
        }

        /// Every finalizer list passed to `replace_finalizers`, in call order.
        pub fn finalizer_writes(&self) -> Vec<Vec<String>> {
            self.st.lock().unwrap().finalizer_log.clone()
        }

        /// Finalizers last replaced on `dr_ns/dr_name`.
        pub fn finalizers(&self, dr_ns: &str, dr_name: &str) -> Option<Vec<String>> {
            self.st
                .lock()
                .unwrap()
                .finalizers
                .get(&(dr_ns.into(), dr_name.into()))
                .cloned()
        }

        /// Consumes a scripted failure for `op`, if any, then records the write.
        fn enter(
            &self,
            op: &'static str,
            ns: &str,
            name: &str,
            mode: Option<ApplyMode>,
            is_write: bool,
        ) -> Result<std::sync::MutexGuard<'_, State>> {
            let mut st = self.st.lock().unwrap();
            if let Some(i) = st
                .failures
                .iter()
                .position(|(o, _)| o.is_none() || *o == Some(op))
            {
                if let Some((_, err)) = st.failures.remove(i) {
                    return Err(err);
                }
            }
            if is_write {
                st.writes.push(Write {
                    kind: op,
                    ns: ns.into(),
                    name: name.into(),
                    mode,
                });
            }
            Ok(st)
        }
    }

    /// `(namespace, name)` key of an object's metadata.
    fn key(meta: &ObjectMeta) -> (String, String) {
        (
            meta.namespace.clone().unwrap_or_default(),
            meta.name.clone().unwrap_or_default(),
        )
    }

    /// Fake SSA: applies `obj` into `map`, erroring on a `Normal` apply over an
    /// object another manager owns, and stamping our manager on success.
    fn fake_apply<T: Clone>(
        map: &mut BTreeMap<(String, String), T>,
        obj: &T,
        meta: impl Fn(&mut T) -> &mut ObjectMeta,
        kind: &str,
        mode: ApplyMode,
    ) -> Result<()> {
        let mut obj = obj.clone();
        let k = key(meta(&mut obj));
        if mode == ApplyMode::Normal {
            if let Some(existing) = map.get_mut(&k) {
                // Decided straight from managedFields, independent of `mode_for`,
                // so tests of `mode_for` are not circular: only an `Apply` entry
                // of ours means the fields are ours.
                if !has_entry(meta(existing), FIELD_MANAGER, "Apply") {
                    return Err(Error::SsaConflict {
                        kind: kind.to_string(),
                        name: k.1,
                    });
                }
            }
        }
        // A real apply keeps previously recorded managers; carry them over.
        if let Some(existing) = map.get_mut(&k) {
            let prior = meta(existing).managed_fields.clone().unwrap_or_default();
            let m = meta(&mut obj);
            let mut mf = prior;
            mf.extend(m.managed_fields.take().unwrap_or_default());
            m.managed_fields = Some(mf);
        }
        stamp(meta(&mut obj), "Apply");
        map.insert(k, obj);
        Ok(())
    }

    impl Store for FakeStore {
        async fn get_namespace(&self, name: &str) -> Result<Option<Namespace>> {
            let st = self.enter("get_namespace", "", name, None, false)?;
            Ok(st.namespaces.get(name).cloned())
        }

        async fn create_tenant_namespace(&self, ns: &Namespace) -> Result<()> {
            let name = ns.metadata.name.clone().ok_or(Error::MissingName)?;
            let mut st = self.enter("create_tenant_namespace", "", &name, None, true)?;
            if st.namespaces.contains_key(&name) {
                return Err(Error::NamespaceNotReady(
                    "namespace appeared during creation".into(),
                ));
            }
            let mut obj = ns.clone();
            obj.metadata.uid = Some(format!("uid-{name}"));
            obj.metadata.resource_version = Some("1".into());
            st.namespaces.insert(name, obj);
            Ok(())
        }

        async fn apply_tenant_namespace(&self, ns: &Namespace) -> Result<()> {
            let name = ns.metadata.name.clone().unwrap_or_default();
            let mut st = self.enter("apply_tenant_namespace", "", &name, None, true)?;
            // The apiserver rejects an apply body that carries managedFields.
            if ns.metadata.managed_fields.is_some() {
                return Err(Error::Other(
                    "apply body must not carry metadata.managedFields".into(),
                ));
            }
            let mut obj = ns.clone();
            let want = obj.metadata.labels.take().unwrap_or_default();
            let mut labels = BTreeMap::new();
            if let Some(existing) = st.namespaces.get(&name) {
                labels = existing.metadata.labels.clone().unwrap_or_default();
                // Non-forced SSA: a label another manager set to a different
                // value (one we never applied ourselves) is a conflict.
                let mine = st.bootstrap_labels.get(&name).cloned().unwrap_or_default();
                for (k, v) in &want {
                    if labels.get(k).is_some_and(|cur| cur != v) && !mine.contains(k) {
                        return Err(Error::SsaConflict {
                            kind: "Namespace".into(),
                            name: name.clone(),
                        });
                    }
                }
                obj.metadata.managed_fields = existing.metadata.managed_fields.clone();
                obj.metadata.uid = existing.metadata.uid.clone();
                obj.metadata.resource_version = existing.metadata.resource_version.clone();
                obj.status = existing.status.clone();
            }
            st.bootstrap_labels
                .entry(name.clone())
                .or_default()
                .extend(want.keys().cloned());
            labels.extend(want);
            obj.metadata.labels = Some(labels);
            stamp_as(&mut obj.metadata, TENANT_BOOTSTRAP_FIELD_MANAGER, "Apply");
            st.namespaces.insert(name, obj);
            Ok(())
        }

        async fn apply_tenant_network_policy(&self, ns: &str, cnp: &DynamicObject) -> Result<()> {
            let name = cnp.metadata.name.clone().unwrap_or_default();
            let mut st = self.enter("apply_tenant_network_policy", ns, &name, None, true)?;
            let mut obj = cnp.clone();
            if let Some(existing) = st.netpols.get(&(ns.to_string(), name.clone())) {
                obj.metadata.managed_fields = existing.metadata.managed_fields.clone();
            }
            stamp_as(&mut obj.metadata, TENANT_BOOTSTRAP_FIELD_MANAGER, "Apply");
            st.netpols.insert((ns.to_string(), name), obj);
            Ok(())
        }

        async fn get_pvc(&self, ns: &str, name: &str) -> Result<Option<PersistentVolumeClaim>> {
            let st = self.enter("get_pvc", ns, name, None, false)?;
            Ok(st.pvcs.get(&(ns.into(), name.into())).cloned())
        }

        async fn apply_pvc(&self, pvc: &PersistentVolumeClaim, mode: ApplyMode) -> Result<()> {
            let (ns, name) = ns_name(&pvc.metadata)?;
            let mut st = self.enter("apply_pvc", ns, name, Some(mode), true)?;
            fake_apply(
                &mut st.pvcs,
                pvc,
                |o| &mut o.metadata,
                "PersistentVolumeClaim",
                mode,
            )
        }

        async fn delete_pvc(&self, ns: &str, name: &str) -> Result<()> {
            let mut st = self.enter("delete_pvc", ns, name, None, true)?;
            st.pvcs.remove(&(ns.into(), name.into()));
            Ok(())
        }

        async fn get_storage_class(&self, name: &str) -> Result<Option<StorageClass>> {
            let st = self.enter("get_storage_class", "", name, None, false)?;
            Ok(st.classes.get(name).cloned())
        }

        async fn get_secret(&self, ns: &str, name: &str) -> Result<Option<Secret>> {
            let st = self.enter("get_secret", ns, name, None, false)?;
            Ok(st.secrets.get(&(ns.into(), name.into())).cloned())
        }

        async fn apply_secret(&self, s: &Secret, mode: ApplyMode) -> Result<()> {
            let (ns, name) = ns_name(&s.metadata)?;
            let mut st = self.enter("apply_secret", ns, name, Some(mode), true)?;
            fake_apply(&mut st.secrets, s, |o| &mut o.metadata, "Secret", mode)
        }

        async fn delete_secret(&self, ns: &str, name: &str) -> Result<()> {
            let mut st = self.enter("delete_secret", ns, name, None, true)?;
            st.secrets.remove(&(ns.into(), name.into()));
            Ok(())
        }

        async fn get_object_store_user(
            &self,
            ns: &str,
            name: &str,
        ) -> Result<Option<DynamicObject>> {
            let st = self.enter("get_object_store_user", ns, name, None, false)?;
            Ok(st.osus.get(&(ns.into(), name.into())).cloned())
        }

        async fn apply_object_store_user(&self, o: &DynamicObject, mode: ApplyMode) -> Result<()> {
            let (ns, name) = ns_name(&o.metadata)?;
            let mut st = self.enter("apply_object_store_user", ns, name, Some(mode), true)?;
            fake_apply(
                &mut st.osus,
                o,
                |o| &mut o.metadata,
                "CephObjectStoreUser",
                mode,
            )
        }

        async fn delete_object_store_user(&self, ns: &str, name: &str) -> Result<()> {
            let mut st = self.enter("delete_object_store_user", ns, name, None, true)?;
            st.osus.remove(&(ns.into(), name.into()));
            Ok(())
        }

        async fn strip_owner_refs(
            &self,
            kind: ChildKind,
            ns: &str,
            name: &str,
            owner_uid: &str,
        ) -> Result<()> {
            let mut st = self.enter("strip_owner_refs", ns, name, None, false)?;
            let k = (ns.to_string(), name.to_string());
            let meta = match kind {
                ChildKind::Pvc => st.pvcs.get_mut(&k).map(|o| &mut o.metadata),
                ChildKind::Secret => st.secrets.get_mut(&k).map(|o| &mut o.metadata),
            };
            let Some(meta) = meta else {
                return Ok(());
            };
            let before = meta.owner_references.as_ref().map_or(0, Vec::len);
            if let Some(refs) = meta.owner_references.as_mut() {
                refs.retain(|r| r.uid != owner_uid);
            }
            if meta.owner_references.as_ref().map_or(0, Vec::len) == before {
                // Like KubeStore: nothing to strip => no write.
                return Ok(());
            }
            // The JSON patch carries fieldManager, so the apiserver records an
            // `Update` entry for us -- which must NOT read as "we own it".
            stamp(meta, "Update");
            st.writes.push(Write {
                kind: "strip_owner_refs",
                ns: ns.into(),
                name: name.into(),
                mode: None,
            });
            Ok(())
        }

        async fn tenant_quota(&self, tenant: &str) -> Result<TenantQuota> {
            let st = self.enter("tenant_quota", tenant, tenant, None, false)?;
            Ok(match st.quota.get(tenant) {
                None => TenantQuota::Missing,
                Some(None) => TenantQuota::Within,
                Some(Some(m)) => TenantQuota::Exceeded(m.clone()),
            })
        }

        async fn patch_status(
            &self,
            dr_ns: &str,
            dr_name: &str,
            status: &DataResourceStatus,
        ) -> Result<()> {
            let mut st = self.enter("patch_status", dr_ns, dr_name, None, true)?;
            st.statuses
                .insert((dr_ns.into(), dr_name.into()), status.clone());
            Ok(())
        }

        async fn apply_dr_annotation(
            &self,
            dr_ns: &str,
            dr_name: &str,
            key: &str,
            value: &str,
        ) -> Result<()> {
            let mut st = self.enter(
                "apply_dr_annotation",
                dr_ns,
                dr_name,
                Some(ApplyMode::Normal),
                true,
            )?;
            st.annotations
                .insert((dr_ns.into(), dr_name.into(), key.into()), value.into());
            Ok(())
        }

        async fn replace_finalizers(
            &self,
            dr_ns: &str,
            dr_name: &str,
            _resource_version: &str,
            finalizers: &[String],
        ) -> Result<()> {
            let mut st = self.enter("replace_finalizers", dr_ns, dr_name, None, true)?;
            st.finalizer_log.push(finalizers.to_vec());
            st.finalizers
                .insert((dr_ns.into(), dr_name.into()), finalizers.to_vec());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ManagedFieldsEntry, OwnerReference};

    use super::testing::{FakeStore, MockApi};
    use super::*;

    /// Metadata whose `managedFields` lists exactly `(manager, operation)` entries.
    fn meta_with_entries(entries: &[(&str, &str)]) -> ObjectMeta {
        ObjectMeta {
            managed_fields: Some(
                entries
                    .iter()
                    .map(|(m, op)| ManagedFieldsEntry {
                        manager: Some((*m).to_string()),
                        operation: Some((*op).to_string()),
                        ..ManagedFieldsEntry::default()
                    })
                    .collect(),
            ),
            ..ObjectMeta::default()
        }
    }

    /// Metadata whose managers are listed by name: ours as `Apply`, others as
    /// `Update` (how Go's Create/Update shows up).
    fn meta_with_managers(managers: &[&str]) -> ObjectMeta {
        let entries: Vec<(&str, &str)> = managers
            .iter()
            .map(|m| {
                (
                    *m,
                    if *m == FIELD_MANAGER {
                        "Apply"
                    } else {
                        "Update"
                    },
                )
            })
            .collect();
        meta_with_entries(&entries)
    }

    /// Metadata carrying exactly `pairs` as labels.
    fn labels(pairs: &[(&str, &str)]) -> ObjectMeta {
        ObjectMeta {
            labels: Some(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect::<BTreeMap<_, _>>(),
            ),
            ..ObjectMeta::default()
        }
    }

    /// A minimal PVC `ns/p1`.
    fn pvc() -> PersistentVolumeClaim {
        PersistentVolumeClaim {
            metadata: ObjectMeta {
                name: Some("p1".into()),
                namespace: Some("ns".into()),
                ..ObjectMeta::default()
            },
            ..PersistentVolumeClaim::default()
        }
    }

    /// A minimal Secret `ns/s1`.
    fn secret() -> Secret {
        Secret {
            metadata: ObjectMeta {
                name: Some("s1".into()),
                namespace: Some("ns".into()),
                ..ObjectMeta::default()
            },
            ..Secret::default()
        }
    }

    /// A minimal CephObjectStoreUser `ns/u1`.
    fn osu() -> DynamicObject {
        DynamicObject {
            types: None,
            metadata: ObjectMeta {
                name: Some("u1".into()),
                namespace: Some("ns".into()),
                ..ObjectMeta::default()
            },
            data: json!({"spec": {"store": "s"}}),
        }
    }

    #[test]
    fn mode_is_adopt_only_when_object_exists_without_our_manager() {
        assert!(matches!(mode_for(None), ApplyMode::Normal));
        let go_made = meta_with_managers(&["manager"]);
        assert!(matches!(mode_for(Some(&go_made)), ApplyMode::Adopt));
        let ours = meta_with_managers(&["nest-svc-storage"]);
        assert!(matches!(mode_for(Some(&ours)), ApplyMode::Normal));
        let both = meta_with_managers(&["manager", "nest-svc-storage"]);
        assert!(matches!(mode_for(Some(&both)), ApplyMode::Normal));
        // Regression (adoption livelock): our manager with operation Update/Create
        // (left by our JSON patch / create POST on a Go-created object) is NOT
        // ownership -- it must still Adopt so the forced apply proceeds.
        for op in ["Update", "Create"] {
            let ours_but_update = meta_with_entries(&[("nest-svc-storage", op)]);
            assert!(matches!(mode_for(Some(&ours_but_update)), ApplyMode::Adopt));
            let go_plus = meta_with_entries(&[("manager", "Update"), ("nest-svc-storage", op)]);
            assert!(matches!(mode_for(Some(&go_plus)), ApplyMode::Adopt));
        }
        let applied = meta_with_entries(&[
            ("nest-svc-storage", "Update"),
            ("nest-svc-storage", "Apply"),
        ]);
        assert!(matches!(mode_for(Some(&applied)), ApplyMode::Normal));
        // No managedFields at all => no entry for us => adopt.
        assert!(matches!(
            mode_for(Some(&ObjectMeta::default())),
            ApplyMode::Adopt
        ));
    }

    #[test]
    fn owned_by_requires_matching_labels_and_tolerates_legacy() {
        assert!(owned_by(
            &labels(&[
                ("nest.penguintech.io/dataresource", "d1"),
                ("nest.penguintech.io/dataresource-namespace", "ns")
            ]),
            "ns",
            "d1"
        ));
        // legacy (Go-created) object: no namespace label
        assert!(owned_by(
            &labels(&[("nest.penguintech.io/dataresource", "d1")]),
            "ns",
            "d1"
        ));
        assert!(!owned_by(
            &labels(&[
                ("nest.penguintech.io/dataresource", "d1"),
                ("nest.penguintech.io/dataresource-namespace", "other")
            ]),
            "ns",
            "d1"
        ));
        assert!(!owned_by(
            &labels(&[("nest.penguintech.io/dataresource", "d2")]),
            "ns",
            "d1"
        ));
        assert!(!owned_by(&ObjectMeta::default(), "ns", "d1"));
    }

    #[tokio::test]
    async fn every_write_carries_field_manager() {
        let api = MockApi::ok_all();
        let store = KubeStore::new(api.client());
        store.apply_pvc(&pvc(), ApplyMode::Normal).await.unwrap();
        store
            .patch_status("ns", "d1", &DataResourceStatus::default())
            .await
            .unwrap();
        store
            .replace_finalizers("ns", "d1", "7", &["nest.penguintech.io/svc-storage".into()])
            .await
            .unwrap();
        for r in api.writes() {
            assert!(r.query.contains("fieldManager=nest-svc-storage"), "{r:?}");
        }
        assert_eq!(api.writes().len(), 3);
    }

    #[tokio::test]
    async fn remaining_non_delete_writes_carry_field_manager() {
        let api = MockApi::ok_all();
        let store = KubeStore::new(api.client());
        store
            .apply_secret(&secret(), ApplyMode::Normal)
            .await
            .unwrap();
        store
            .apply_object_store_user(&osu(), ApplyMode::Normal)
            .await
            .unwrap();
        store
            .apply_dr_annotation("ns", "d1", "k", "v")
            .await
            .unwrap();
        let w = api.writes();
        assert_eq!(w.len(), 3);
        for r in &w {
            assert!(r.query.contains("fieldManager=nest-svc-storage"), "{r:?}");
        }
        // SSA body for the CephObjectStoreUser carries apiVersion/kind.
        assert_eq!(w[1].body["apiVersion"], "ceph.rook.io/v1");
        assert_eq!(w[1].body["kind"], "CephObjectStoreUser");
        assert!(w[1]
            .path
            .contains("/apis/ceph.rook.io/v1/namespaces/ns/cephobjectstoreusers/u1"));
        // Annotation apply is metadata-only SSA.
        assert_eq!(w[2].body["metadata"]["annotations"]["k"], "v");
        assert!(w[2].body.get("spec").is_none());
    }

    #[tokio::test]
    async fn normal_apply_never_forces_and_adopt_always_forces() {
        let api = MockApi::ok_all();
        let store = KubeStore::new(api.client());
        store.apply_pvc(&pvc(), ApplyMode::Normal).await.unwrap();
        store.apply_pvc(&pvc(), ApplyMode::Adopt).await.unwrap();
        store
            .apply_secret(&secret(), ApplyMode::Normal)
            .await
            .unwrap();
        store
            .apply_secret(&secret(), ApplyMode::Adopt)
            .await
            .unwrap();
        store
            .apply_object_store_user(&osu(), ApplyMode::Normal)
            .await
            .unwrap();
        store
            .apply_object_store_user(&osu(), ApplyMode::Adopt)
            .await
            .unwrap();
        let forced: Vec<bool> = api
            .writes()
            .iter()
            .map(|r| r.query.contains("force=true"))
            .collect();
        assert_eq!(forced, [false, true, false, true, false, true]);
        for r in api.writes() {
            assert_eq!(r.method, "PATCH");
        }
    }

    #[tokio::test]
    async fn ssa_409_maps_to_ssa_conflict() {
        let api = MockApi::ok_all();
        api.script(
            "PATCH",
            "/persistentvolumeclaims/",
            409,
            MockApi::status_body(409, "Conflict"),
        );
        api.script(
            "PATCH",
            "/secrets/",
            409,
            MockApi::status_body(409, "Conflict"),
        );
        api.script(
            "PATCH",
            "/cephobjectstoreusers/",
            409,
            MockApi::status_body(409, "Conflict"),
        );
        api.script(
            "PATCH",
            "/dataresources/",
            409,
            MockApi::status_body(409, "Conflict"),
        );
        let store = KubeStore::new(api.client());
        let e = store
            .apply_pvc(&pvc(), ApplyMode::Normal)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, Error::SsaConflict { kind, name } if kind == "PersistentVolumeClaim" && name == "p1"),
            "{e}"
        );
        let e = store
            .apply_secret(&secret(), ApplyMode::Normal)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::SsaConflict { .. }), "{e}");
        let e = store
            .apply_object_store_user(&osu(), ApplyMode::Normal)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::SsaConflict { .. }), "{e}");
        let e = store
            .apply_dr_annotation("ns", "d1", "k", "v")
            .await
            .unwrap_err();
        assert!(matches!(e, Error::SsaConflict { .. }), "{e}");
        // Non-apply 409 (stale finalizer resourceVersion) stays a plain Kube error => requeue.
        let e = store
            .replace_finalizers("ns", "d1", "7", &[])
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Kube(_)), "{e}");
    }

    #[tokio::test]
    async fn non_conflict_apply_errors_stay_kube_errors() {
        let api = MockApi::ok_all();
        api.script(
            "PATCH",
            "/persistentvolumeclaims/",
            500,
            MockApi::status_body(500, "InternalError"),
        );
        let store = KubeStore::new(api.client());
        let e = store
            .apply_pvc(&pvc(), ApplyMode::Normal)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Kube(_)), "{e}");
    }

    #[tokio::test]
    async fn apply_without_namespace_or_name_errors() {
        let store = KubeStore::new(MockApi::ok_all().client());
        let mut p = pvc();
        p.metadata.namespace = None;
        assert!(matches!(
            store.apply_pvc(&p, ApplyMode::Normal).await,
            Err(Error::MissingNamespace)
        ));
        let mut p = pvc();
        p.metadata.name = None;
        assert!(matches!(
            store.apply_pvc(&p, ApplyMode::Normal).await,
            Err(Error::MissingName)
        ));
    }

    #[tokio::test]
    async fn delete_404_is_ok() {
        let api = MockApi::ok_all();
        api.script("DELETE", "/", 404, MockApi::status_body(404, "NotFound"));
        let store = KubeStore::new(api.client());
        store.delete_pvc("ns", "p1").await.unwrap();
        store.delete_secret("ns", "s1").await.unwrap();
        store.delete_object_store_user("ns", "u1").await.unwrap();
        assert_eq!(api.writes().len(), 3);
    }

    #[tokio::test]
    async fn delete_other_errors_propagate_and_success_is_ok() {
        let api = MockApi::ok_all();
        let store = KubeStore::new(api.client());
        store.delete_pvc("ns", "p1").await.unwrap();
        api.script(
            "DELETE",
            "/secrets/",
            500,
            MockApi::status_body(500, "InternalError"),
        );
        assert!(matches!(
            store.delete_secret("ns", "s1").await,
            Err(Error::Kube(_))
        ));
    }

    /// A tenant Namespace named `n` for the bootstrap-apply tests.
    fn tenant_ns(n: &str) -> Namespace {
        Namespace {
            metadata: ObjectMeta {
                name: Some(n.into()),
                ..ObjectMeta::default()
            },
            ..Namespace::default()
        }
    }

    /// A minimal `CiliumNetworkPolicy` named `p` in `ns`.
    fn cnp(ns: &str, p: &str) -> DynamicObject {
        DynamicObject {
            types: None,
            metadata: ObjectMeta {
                name: Some(p.into()),
                namespace: Some(ns.into()),
                ..ObjectMeta::default()
            },
            data: json!({"spec": {"endpointSelector": {}}}),
        }
    }

    #[tokio::test]
    async fn tenant_bootstrap_applies_under_dedicated_manager_never_forced() {
        let api = MockApi::ok_all();
        let store = KubeStore::new(api.client());
        store
            .apply_tenant_namespace(&tenant_ns("t1"))
            .await
            .unwrap();
        store
            .apply_tenant_network_policy("t1", &cnp("t1", "nest-default-deny"))
            .await
            .unwrap();
        let w = api.writes();
        assert_eq!(w.len(), 2);
        for r in &w {
            assert_eq!(r.method, "PATCH", "{r:?}");
            assert!(
                r.query.contains("fieldManager=nest-tenant-bootstrap"),
                "{r:?}"
            );
            assert!(!r.query.contains("nest-svc-storage"), "{r:?}");
            assert!(!r.query.contains("force=true"), "{r:?}");
        }
        assert!(w[0].path.ends_with("/api/v1/namespaces/t1"), "{:?}", w[0]);
        assert_eq!(w[0].body["kind"], "Namespace");
        assert!(
            w[1].path.ends_with(
                "/apis/cilium.io/v2/namespaces/t1/ciliumnetworkpolicies/nest-default-deny"
            ),
            "{:?}",
            w[1]
        );
        assert_eq!(w[1].body["apiVersion"], "cilium.io/v2");
        assert_eq!(w[1].body["kind"], "CiliumNetworkPolicy");
    }

    #[tokio::test]
    async fn tenant_bootstrap_409_is_ssa_conflict_and_other_errors_are_kube() {
        let api = MockApi::ok_all();
        api.script(
            "PATCH",
            "/api/v1/namespaces/t1",
            409,
            MockApi::status_body(409, "Conflict"),
        );
        let store = KubeStore::new(api.client());
        assert!(matches!(
            store.apply_tenant_namespace(&tenant_ns("t1")).await,
            Err(Error::SsaConflict { .. })
        ));
        let api = MockApi::ok_all();
        api.script(
            "PATCH",
            "/ciliumnetworkpolicies",
            403,
            MockApi::status_body(403, "Forbidden"),
        );
        let store = KubeStore::new(api.client());
        assert!(matches!(
            store
                .apply_tenant_network_policy("t1", &cnp("t1", "nest-default-deny"))
                .await,
            Err(Error::Kube(_))
        ));
        // Nameless objects are rejected before any request is made.
        assert!(matches!(
            store.apply_tenant_namespace(&Namespace::default()).await,
            Err(Error::MissingName)
        ));
        assert!(matches!(
            store
                .apply_tenant_network_policy(
                    "t1",
                    &DynamicObject {
                        types: None,
                        metadata: ObjectMeta::default(),
                        data: json!({})
                    }
                )
                .await,
            Err(Error::MissingName)
        ));
    }

    #[tokio::test]
    async fn status_patch_targets_status_subresource() {
        let api = MockApi::ok_all();
        let store = KubeStore::new(api.client());
        let status = DataResourceStatus {
            phase: Some("Ready".into()),
            ..DataResourceStatus::default()
        };
        store.patch_status("ns", "d1", &status).await.unwrap();
        let w = api.writes();
        assert_eq!(w.len(), 1);
        assert!(
            w[0].path.ends_with("/dataresources/d1/status"),
            "{}",
            w[0].path
        );
        assert_eq!(w[0].method, "PATCH");
        assert_eq!(w[0].body["status"]["phase"], "Ready");
    }

    #[tokio::test]
    async fn replace_finalizers_sends_resource_version_precondition() {
        let api = MockApi::ok_all();
        let store = KubeStore::new(api.client());
        store
            .replace_finalizers("ns", "d1", "7", &["f".into()])
            .await
            .unwrap();
        let w = api.writes();
        assert!(
            w[0].path.ends_with("/namespaces/ns/dataresources/d1"),
            "{}",
            w[0].path
        );
        assert_eq!(w[0].body["metadata"]["resourceVersion"], "7");
        assert_eq!(w[0].body["metadata"]["finalizers"], json!(["f"]));
    }

    /// A PVC/Secret JSON with two owners and resourceVersion `rv9`.
    fn owned_json(kind: &str, api_version: &str) -> serde_json::Value {
        json!({"apiVersion":api_version,"kind":kind,
            "metadata":{"name":"p1","namespace":"ns","resourceVersion":"rv9",
                "ownerReferences":[
                    {"apiVersion":"nest.penguintech.io/v1","kind":"DataResource","name":"d1","uid":"u-1"},
                    {"apiVersion":"v1","kind":"Other","name":"o","uid":"u-2"}]}})
    }

    #[tokio::test]
    async fn strip_owner_refs_keeps_other_owners() {
        let api = MockApi::ok_all();
        api.script(
            "GET",
            "/persistentvolumeclaims/p1",
            200,
            owned_json("PersistentVolumeClaim", "v1"),
        );
        let store = KubeStore::new(api.client());
        store
            .strip_owner_refs(ChildKind::Pvc, "ns", "p1", "u-1")
            .await
            .unwrap();
        let w = api.writes();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0].method, "PATCH");
        assert!(w[0].query.contains("fieldManager=nest-svc-storage"));
        let ops = w[0].body.as_array().unwrap();
        assert_eq!(ops[0]["op"], "test");
        assert_eq!(ops[0]["path"], "/metadata/resourceVersion");
        assert_eq!(ops[0]["value"], "rv9");
        assert_eq!(ops[1]["op"], "replace");
        assert_eq!(ops[1]["path"], "/metadata/ownerReferences");
        let kept = ops[1]["value"].as_array().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["uid"], "u-2");
    }

    #[tokio::test]
    async fn strip_owner_refs_is_noop_when_owner_absent_or_object_missing() {
        let api = MockApi::ok_all();
        api.script("GET", "/secrets/s1", 200, owned_json("Secret", "v1"));
        api.script(
            "GET",
            "/persistentvolumeclaims/gone",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        let store = KubeStore::new(api.client());
        store
            .strip_owner_refs(ChildKind::Secret, "ns", "s1", "not-an-owner")
            .await
            .unwrap();
        store
            .strip_owner_refs(ChildKind::Pvc, "ns", "gone", "u-1")
            .await
            .unwrap();
        assert!(api.writes().is_empty());
    }

    #[tokio::test]
    async fn tenant_quota_reads_condition_from_the_tenants_own_namespace() {
        let api = MockApi::ok_all();
        api.script(
            "GET",
            "/namespaces/t-over/tenants/t-over",
            200,
            json!({"apiVersion":"nest.penguintech.io/v1","kind":"Tenant","metadata":{"name":"t-over"},
                "status":{"conditions":[
                    {"type":"Ready","status":"True"},
                    {"type":"QuotaExceeded","status":"True","message":"at limit"}]}}),
        );
        api.script(
            "GET",
            "/namespaces/t-ok/tenants/t-ok",
            200,
            json!({"apiVersion":"nest.penguintech.io/v1","kind":"Tenant","metadata":{"name":"t-ok","generation":2},
                "status":{"conditions":[{"type":"QuotaExceeded","status":"False","observedGeneration":2,"message":"x"}]}}),
        );
        api.script(
            "GET",
            "/namespaces/t-none/tenants/t-none",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        let store = KubeStore::new(api.client());
        assert_eq!(
            store.tenant_quota("t-over").await.unwrap(),
            TenantQuota::Exceeded("at limit".to_string())
        );
        assert_eq!(
            store.tenant_quota("t-ok").await.unwrap(),
            TenantQuota::Within
        );
        // Absent CR is Missing (callers fail closed), never Within.
        assert_eq!(
            store.tenant_quota("t-none").await.unwrap(),
            TenantQuota::Missing
        );
        // Every lookup targeted the tenant's own namespace, never a DR namespace.
        for r in api.requests() {
            assert!(r.path.contains("/namespaces/t-"), "{r:?}");
        }
    }

    #[tokio::test]
    async fn quota_requires_an_explicit_current_decision_at_the_api_boundary() {
        for conditions in [
            json!(null),
            json!([]),
            json!([{"type":"QuotaExceeded","status":"Unknown","observedGeneration":2}]),
            json!([{"type":"QuotaExceeded","status":"False","observedGeneration":1}]),
            json!([{"type":"QuotaExceeded","status":"False"}]),
            json!([{"type":"QuotaExceeded","status":false,"observedGeneration":2}]),
            json!([{"type":"QuotaExceeded","status":"False","observedGeneration":2},
                {"type":"QuotaExceeded","status":"False","observedGeneration":2}]),
        ] {
            let api = MockApi::ok_all();
            api.script(
                "GET",
                "/namespaces/t/tenants/t",
                200,
                json!({"apiVersion":"nest.penguintech.io/v1","kind":"Tenant",
                    "metadata":{"name":"t","generation":2},"status":{"conditions":conditions}}),
            );
            let store = KubeStore::new(api.client());
            assert!(matches!(
                store.tenant_quota("t").await,
                Err(Error::QuotaUnverifiable(_))
            ));
            assert!(api.writes().is_empty());
        }
    }

    #[tokio::test]
    async fn gets_return_none_on_404_and_some_on_200() {
        let api = MockApi::ok_all();
        api.script(
            "GET",
            "/persistentvolumeclaims/missing",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        api.script(
            "GET",
            "/secrets/missing",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        api.script(
            "GET",
            "/cephobjectstoreusers/missing",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        api.script(
            "GET",
            "/storageclasses/missing",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        api.script(
            "GET",
            "/namespaces/missing",
            404,
            MockApi::status_body(404, "NotFound"),
        );
        let store = KubeStore::new(api.client());
        assert!(store.get_pvc("ns", "missing").await.unwrap().is_none());
        assert!(store.get_secret("ns", "missing").await.unwrap().is_none());
        assert!(store
            .get_object_store_user("ns", "missing")
            .await
            .unwrap()
            .is_none());
        assert!(store.get_storage_class("missing").await.unwrap().is_none());
        assert!(store.get_namespace("missing").await.unwrap().is_none());
        assert!(store.get_pvc("ns", "p1").await.unwrap().is_some());
        assert!(store.get_secret("ns", "s1").await.unwrap().is_some());
        assert!(store
            .get_object_store_user("ns", "u1")
            .await
            .unwrap()
            .is_some());
        assert!(api.writes().is_empty());
    }

    #[tokio::test]
    async fn fake_store_models_ssa_ownership_and_records_writes() {
        let fake = FakeStore::new();
        // Go-created PVC (foreign manager): Normal apply conflicts, Adopt succeeds.
        let mut go = pvc();
        go.metadata.managed_fields = meta_with_managers(&["manager"]).managed_fields;
        fake.seed_pvc(go);
        let existing = fake.get_pvc("ns", "p1").await.unwrap();
        assert_eq!(
            mode_for(existing.as_ref().map(|p| &p.metadata)),
            ApplyMode::Adopt
        );
        let e = fake.apply_pvc(&pvc(), ApplyMode::Normal).await.unwrap_err();
        assert!(matches!(e, Error::SsaConflict { .. }));
        fake.apply_pvc(&pvc(), ApplyMode::Adopt).await.unwrap();
        // After adoption we own it: Normal now works.
        let existing = fake.get_pvc("ns", "p1").await.unwrap();
        assert_eq!(
            mode_for(existing.as_ref().map(|p| &p.metadata)),
            ApplyMode::Normal
        );
        fake.apply_pvc(&pvc(), ApplyMode::Normal).await.unwrap();
        let modes: Vec<_> = fake.writes().iter().map(|w| w.mode).collect();
        assert_eq!(
            modes,
            [
                Some(ApplyMode::Normal),
                Some(ApplyMode::Adopt),
                Some(ApplyMode::Normal)
            ]
        );
    }

    #[tokio::test]
    async fn fake_store_scripted_failures_and_round_trips() {
        let fake = FakeStore::new();
        fake.fail_next_on("apply_secret", Error::Other("boom".into()));
        // A different op is unaffected.
        fake.apply_pvc(&pvc(), ApplyMode::Normal).await.unwrap();
        assert!(fake
            .apply_secret(&secret(), ApplyMode::Normal)
            .await
            .is_err());
        fake.apply_secret(&secret(), ApplyMode::Normal)
            .await
            .unwrap();
        fake.fail_next(Error::Other("any".into()));
        assert!(fake.get_namespace("n").await.is_err());
        assert!(fake.get_namespace("n").await.unwrap().is_none());

        fake.apply_object_store_user(&osu(), ApplyMode::Normal)
            .await
            .unwrap();
        assert!(fake
            .get_object_store_user("ns", "u1")
            .await
            .unwrap()
            .is_some());
        fake.delete_object_store_user("ns", "u1").await.unwrap();
        assert!(fake
            .get_object_store_user("ns", "u1")
            .await
            .unwrap()
            .is_none());
        fake.delete_pvc("ns", "p1").await.unwrap();
        fake.delete_secret("ns", "s1").await.unwrap();
        assert!(fake.get_pvc("ns", "p1").await.unwrap().is_none());

        fake.apply_tenant_namespace(&tenant_ns("n")).await.unwrap();
        assert!(fake.get_namespace("n").await.unwrap().is_some());
        fake.seed_namespace(Namespace::default());
        fake.seed_storage_class(StorageClass::default());
        fake.seed_secret(secret());
        fake.seed_object_store_user(osu());
        fake.apply_tenant_network_policy("ns", &cnp("ns", "p"))
            .await
            .unwrap();
        assert!(fake.network_policy("ns", "p").is_some());
        assert!(fake.get_storage_class("nope").await.unwrap().is_none());
        assert!(fake.get_secret("ns", "s1").await.unwrap().is_some());

        fake.set_quota_exceeded("t", "full");
        assert_eq!(
            fake.tenant_quota("t").await.unwrap(),
            TenantQuota::Exceeded("full".into())
        );
        assert_eq!(
            fake.tenant_quota("none").await.unwrap(),
            TenantQuota::Missing
        );
        fake.patch_status("ns", "d1", &DataResourceStatus::default())
            .await
            .unwrap();
        assert!(fake.status("ns", "d1").is_some());
        fake.apply_dr_annotation("ns", "d1", "k", "v")
            .await
            .unwrap();
        assert_eq!(fake.annotation("ns", "d1", "k").as_deref(), Some("v"));
        fake.replace_finalizers("ns", "d1", "1", &["f".into()])
            .await
            .unwrap();
        assert_eq!(fake.finalizers("ns", "d1"), Some(vec!["f".to_string()]));
    }

    #[tokio::test]
    async fn fake_store_strip_owner_refs_keeps_other_owners() {
        let fake = FakeStore::new();
        let mut p = pvc();
        p.metadata.owner_references = Some(vec![
            OwnerReference {
                uid: "u-1".into(),
                ..OwnerReference::default()
            },
            OwnerReference {
                uid: "u-2".into(),
                ..OwnerReference::default()
            },
        ]);
        fake.seed_pvc(p);
        fake.strip_owner_refs(ChildKind::Pvc, "ns", "p1", "u-1")
            .await
            .unwrap();
        let refs = fake
            .get_pvc("ns", "p1")
            .await
            .unwrap()
            .unwrap()
            .metadata
            .owner_references
            .unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].uid, "u-2");
        assert_eq!(ChildKind::Pvc.as_str(), "PersistentVolumeClaim");
        assert_eq!(ChildKind::Secret.as_str(), "Secret");
        // The strip is a write; a repeat (owner already gone) is a no-op, no write.
        assert_eq!(fake.writes().len(), 1);
        fake.strip_owner_refs(ChildKind::Pvc, "ns", "p1", "u-1")
            .await
            .unwrap();
        fake.strip_owner_refs(ChildKind::Secret, "ns", "missing", "u-1")
            .await
            .unwrap();
        assert_eq!(fake.writes().len(), 1);
    }

    /// Regression (adoption livelock): after our JSON patch strips owner refs
    /// from a Go-created object, the apiserver records an `Update` entry for
    /// our manager. `mode_for` must still say Adopt, and the (independent) fake
    /// SSA decision must agree that a non-forced apply would conflict.
    #[tokio::test]
    async fn strip_then_apply_still_adopts_go_created_object() {
        let fake = FakeStore::new();
        let mut p = pvc();
        p.metadata.managed_fields = meta_with_managers(&["manager"]).managed_fields;
        p.metadata.owner_references = Some(vec![OwnerReference {
            uid: "u-1".into(),
            ..OwnerReference::default()
        }]);
        fake.seed_pvc(p);
        fake.strip_owner_refs(ChildKind::Pvc, "ns", "p1", "u-1")
            .await
            .unwrap();
        let existing = fake.get_pvc("ns", "p1").await.unwrap().unwrap();
        assert!(existing
            .metadata
            .managed_fields
            .iter()
            .flatten()
            .any(|e| e.manager.as_deref() == Some(FIELD_MANAGER)
                && e.operation.as_deref() == Some("Update")));
        assert_eq!(mode_for(Some(&existing.metadata)), ApplyMode::Adopt);
        assert!(matches!(
            fake.apply_pvc(&pvc(), ApplyMode::Normal).await,
            Err(Error::SsaConflict { .. })
        ));
        fake.apply_pvc(&pvc(), ApplyMode::Adopt).await.unwrap();
        let after = fake.get_pvc("ns", "p1").await.unwrap().unwrap();
        assert_eq!(mode_for(Some(&after.metadata)), ApplyMode::Normal);
        fake.apply_pvc(&pvc(), ApplyMode::Normal).await.unwrap();
    }
}

//! `valkey-stream` reconciler: object builders, status transitions, and the
//! finalizer-driven apply/cleanup lifecycle for `DataResource`s of
//! `spec.type = "valkey-stream"`.
//!
//! `svc-streaming` is the **sole** owner of this type's lifecycle — the Go
//! `k8s-controller` strangler (`dataresource_controller.go`) skips
//! `valkey-stream` entirely (no finalizer, no reconcile, no delete-cleanup),
//! so this module owns both provisioning *and* teardown. The five managed
//! objects (Secret, ConfigMap, headless Service, StatefulSet,
//! PodDisruptionBudget) are created in `spec.tenant`'s namespace — a
//! different namespace than the `DataResource` itself — so Kubernetes
//! owner-reference garbage collection does not reliably cascade on delete.
//! A dedicated finalizer (`FINALIZER_NAME`, distinct from the Go
//! controller's `nest.penguintech.io/dataresource`) drives explicit cleanup
//! instead; see [`reconcile_inner`].
//!
//! Object/field shapes and the replicaof init-container script are ported
//! from `services/k8s-controller/controllers/keyvalue_reconciler.go`,
//! stream-profiled per the task brief: `maxmemory-policy noeviction`
//! (never `allkeys-lru` — streams must not be evicted) and no forced
//! `maxmemory` directive. The replicaof script and the multi-replica
//! `endpoint()` format are ported byte-for-byte, **including** an existing
//! quirk in the Go source: both interpolate `{service_name}-0.{namespace}`
//! directly, omitting the service-name DNS segment a real per-pod headless
//! hostname needs (`pod.service.namespace.svc.cluster.local`). This reconciler
//! intentionally mirrors that rather than silently diverging from the
//! documented port target; see the task report for a flagged follow-up.
//!
//! Object names additionally suffix `-stream` (`valkey-stream-auth`,
//! `valkey-stream-config`, ...) rather than reusing the Go reconciler's bare
//! `valkey-*` suffixes — both reconcilers build object names from only
//! `<tenant>-<dataresource-name>`, which never includes `spec.type`, so a
//! tenant with both a `keyvalue` and a `valkey-stream` `DataResource` of the
//! same name would otherwise collide on identical Secret/ConfigMap/
//! Service/StatefulSet names in the same tenant namespace.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use k8s_openapi::api::apps::v1::{
    StatefulSet, StatefulSetPersistentVolumeClaimRetentionPolicy, StatefulSetSpec,
};
use k8s_openapi::api::core::v1::{
    ConfigMap, ConfigMapVolumeSource, Container, ContainerPort, EmptyDirVolumeSource, ExecAction,
    PersistentVolumeClaim, PersistentVolumeClaimSpec, PodSecurityContext, PodSpec, PodTemplateSpec,
    Probe, ResourceRequirements, Secret, SecretVolumeSource, Service, ServicePort, ServiceSpec,
    Volume, VolumeMount, VolumeResourceRequirements,
};
use k8s_openapi::api::policy::v1::{PodDisruptionBudget, PodDisruptionBudgetSpec};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{
    Condition, LabelSelector, ObjectMeta, OwnerReference, Time,
};
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use k8s_openapi::ByteString;
use kube::api::{DeleteParams, Patch, PatchParams};
use kube::core::NamespaceResourceScope;
use kube::runtime::controller::Action;
use kube::runtime::finalizer::{finalizer, Event as FinalizerEvent};
use kube::{Api, Client, Resource};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::crd::{DataResource, DataResourceSpec, DataResourceStatus, ResourceEndpoints};
use crate::error::{Error, Result};
use crate::gate;

/// Finalizer added to every `valkey-stream` `DataResource` this reconciler
/// manages. Deliberately distinct from the Go controller's
/// `nest.penguintech.io/dataresource` — the two reconcilers must never
/// contend over the same finalizer entry on a resource type only one of
/// them owns.
pub const FINALIZER_NAME: &str = "streaming.nest.penguintech.io/finalizer";

/// Server-side-apply field manager for every object this reconciler writes.
const FIELD_MANAGER: &str = "svc-streaming";

/// Alphanumeric charset for the generated Valkey auth password — avoids
/// shell/config escaping concerns in `requirepass`/`masterauth` directives.
/// Mirrors the Go reconciler's `generateRandomPassword` charset exactly.
const PASSWORD_CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Largest multiple of `PASSWORD_CHARSET.len()` (62) that fits in a `u8`
/// (`4 * 62 = 248`). Bytes `>= REJECT_BOUND` are discarded and resampled so
/// `byte % 62` is uniform over the charset rather than slightly favoring
/// the first `256 % 62 = 8` characters (rejection sampling, matching the
/// unbiased selection `crypto/rand.Int` gives the Go implementation).
const REJECT_BOUND: u8 = 248;

// ---------------------------------------------------------------------
// Object naming (all suffixed `-stream`; see module doc for why).
// ---------------------------------------------------------------------

fn secret_name(tenant: &str, dr_name: &str) -> String {
    format!("{tenant}-{dr_name}-valkey-stream-auth")
}

fn config_map_name(tenant: &str, dr_name: &str) -> String {
    format!("{tenant}-{dr_name}-valkey-stream-config")
}

fn service_name(tenant: &str, dr_name: &str) -> String {
    format!("{tenant}-{dr_name}-valkey-stream-headless")
}

fn stateful_set_name(tenant: &str, dr_name: &str) -> String {
    format!("{tenant}-{dr_name}-valkey-stream")
}

fn pdb_name(tenant: &str, dr_name: &str) -> String {
    format!("{tenant}-{dr_name}-valkey-stream-pdb")
}

fn dr_name_of(dr: &DataResource) -> String {
    dr.metadata.name.clone().unwrap_or_default()
}

/// `{nest.penguintech.io/tenant, nest.penguintech.io/dataresource}` —
/// applied to the Secret (which, per the Go port target, does not also
/// carry `app: valkey`).
fn base_labels(tenant: &str, dr_name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("nest.penguintech.io/tenant".to_string(), tenant.to_string()),
        (
            "nest.penguintech.io/dataresource".to_string(),
            dr_name.to_string(),
        ),
    ])
}

/// [`base_labels`] plus `app: valkey` — applied to the ConfigMap, Service,
/// StatefulSet (and its pod template), and PodDisruptionBudget.
fn valkey_labels(tenant: &str, dr_name: &str) -> BTreeMap<String, String> {
    let mut labels = base_labels(tenant, dr_name);
    labels.insert("app".to_string(), "valkey".to_string());
    labels
}

/// `{nest.penguintech.io/dataresource, app: valkey}` — the Service
/// selector and StatefulSet/PodDisruptionBudget pod selector. Deliberately
/// excludes `tenant`, matching the Go port target.
fn selector_labels(dr_name: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "nest.penguintech.io/dataresource".to_string(),
            dr_name.to_string(),
        ),
        ("app".to_string(), "valkey".to_string()),
    ])
}

fn owner_reference(dr: &DataResource) -> OwnerReference {
    OwnerReference {
        api_version: "nest.penguintech.io/v1".to_string(),
        kind: "DataResource".to_string(),
        name: dr_name_of(dr),
        uid: dr.metadata.uid.clone().unwrap_or_default(),
        block_owner_deletion: Some(true),
        controller: None,
    }
}

// ---------------------------------------------------------------------
// Pure sizing/content helpers.
// ---------------------------------------------------------------------

/// Desired StatefulSet replica count — `spec.replicas.write.default` when
/// `write` is present, else `1`. Returns [`Error::InvalidReplicaCount`]
/// (rather than the brief's plain `i32`) when `write` is present but
/// `default <= 0`, so the caller can set `phase=Failed` and bail without
/// creating any objects — mirrors the Go reconciler's
/// `invalid replica count: %d (must be > 0)` guard, which is itself
/// fallible.
pub fn desired_replicas(spec: &DataResourceSpec) -> Result<i32> {
    match spec.replicas.as_ref().and_then(|r| r.write.as_ref()) {
        Some(write) => {
            if write.default <= 0 {
                return Err(Error::InvalidReplicaCount(write.default));
            }
            Ok(write.default)
        }
        None => Ok(1),
    }
}

/// Desired PVC storage request — `spec.size.storage` when set and
/// non-empty, else `"1Gi"`.
pub fn storage_size(spec: &DataResourceSpec) -> String {
    spec.size
        .as_ref()
        .and_then(|size| size.storage.clone())
        .filter(|storage| !storage.is_empty())
        .unwrap_or_else(|| "1Gi".to_string())
}

/// Formats the Valkey endpoint string. For a single replica, the plain
/// headless-service DNS name; for multiple, `primary: ...; replicas: ...`
/// addressing each pod individually. Ported byte-for-byte from the Go
/// `keyvalueEndpoints` — see the module doc for the DNS-segment quirk this
/// intentionally preserves.
pub fn endpoint(service_name: &str, namespace: &str, replicas: i32) -> String {
    if replicas == 1 {
        return format!("{service_name}.{namespace}.svc.cluster.local:6379");
    }
    let primary = format!("{service_name}-0.{namespace}.svc.cluster.local:6379");
    let mut replica_endpoints = String::new();
    for i in 1..replicas {
        if !replica_endpoints.is_empty() {
            replica_endpoints.push_str(", ");
        }
        replica_endpoints.push_str(&format!(
            "{service_name}-{i}.{namespace}.svc.cluster.local:6379"
        ));
    }
    format!("primary: {primary}; replicas: {replica_endpoints}")
}

/// Shell script run by the `configure-replicaof` init container. Ordinal 0
/// is the primary (no `replicaof`); ordinals 1+ replicate from ordinal 0
/// and pull `masterauth` from the mounted auth Secret. Ported byte-for-byte
/// from the Go `keyvalueReplicaofScript` — see the module doc for the
/// DNS-segment quirk this intentionally preserves.
fn replicaof_script(service_name: &str, namespace: &str) -> String {
    format!(
        "set -e\n\
cp /etc/valkey/valkey.conf /etc/valkey-work/valkey.conf\n\
POD_ORDINAL=$(hostname | rev | cut -d'-' -f1 | rev)\n\
if [ \"$POD_ORDINAL\" != \"0\" ]; then\n  \
echo \"replicaof {service_name}-0.{namespace}.svc.cluster.local 6379\" >> /etc/valkey-work/valkey.conf\n  \
PW=$(grep '^requirepass ' /etc/valkey-auth/auth.conf | awk '{{print $2}}')\n  \
if [ -n \"$PW\" ]; then\n    \
echo \"masterauth $PW\" >> /etc/valkey-work/valkey.conf\n  \
fi\n\
fi\n"
    )
}

/// `valkey.conf` content — the stream profile: `noeviction` (never
/// `allkeys-lru`), AOF persistence, and the auth Secret `include`. No
/// forced `maxmemory` directive — streams must not be evicted.
fn configmap_content(tenant: &str, dr_name: &str) -> String {
    format!(
        "# Valkey stream configuration for {tenant}/{dr_name}\n\
maxmemory-policy noeviction\n\
appendonly yes\n\
appendfsync everysec\n\
include /etc/valkey-auth/auth.conf\n"
    )
}

/// Generates a cryptographically-random alphanumeric password of
/// `length` characters via the OS CSPRNG (`getrandom::fill`). Fails closed
/// (`Err`) on an RNG error rather than falling back to a weaker source —
/// mirrors the Go reconciler's `generateRandomPassword`.
pub fn generate_password(length: usize) -> Result<String> {
    let mut password = String::with_capacity(length);
    let mut buf = [0u8; 1];
    // Each draw has a >=96% (248/256) acceptance chance, so this is
    // expected to loop ~`length` times; the cap is a defensive backstop,
    // never expected to trigger.
    let max_draws = length.saturating_mul(1000).max(1000);
    let mut draws = 0usize;
    while password.len() < length {
        if draws >= max_draws {
            return Err(Error::Config(
                "CSPRNG produced too many rejected samples generating password".to_string(),
            ));
        }
        draws += 1;
        getrandom::fill(&mut buf)?;
        let byte = buf[0];
        if byte < REJECT_BOUND {
            let idx = usize::from(byte % PASSWORD_CHARSET.len() as u8);
            password.push(PASSWORD_CHARSET[idx] as char);
        }
    }
    Ok(password)
}

// ---------------------------------------------------------------------
// Object builders.
// ---------------------------------------------------------------------

/// Builds the Valkey auth Secret: `password` (the CSPRNG-generated or
/// reused value the caller passes in) and `auth.conf` (`requirepass
/// <password>\n`, mounted and `include`d by the ConfigMap so the password
/// never appears there).
pub fn build_secret(dr: &DataResource, password: &str) -> Secret {
    let tenant = dr.spec.tenant.as_str();
    let dr_name = dr_name_of(dr);
    let mut data = BTreeMap::new();
    data.insert(
        "password".to_string(),
        ByteString(password.as_bytes().to_vec()),
    );
    data.insert(
        "auth.conf".to_string(),
        ByteString(format!("requirepass {password}\n").into_bytes()),
    );
    Secret {
        metadata: ObjectMeta {
            name: Some(secret_name(tenant, &dr_name)),
            namespace: Some(tenant.to_string()),
            labels: Some(base_labels(tenant, &dr_name)),
            owner_references: Some(vec![owner_reference(dr)]),
            ..Default::default()
        },
        type_: Some("Opaque".to_string()),
        data: Some(data),
        string_data: None,
        immutable: None,
    }
}

/// Builds the `valkey.conf` ConfigMap (stream profile — see
/// [`configmap_content`]).
pub fn build_configmap(dr: &DataResource) -> ConfigMap {
    let tenant = dr.spec.tenant.as_str();
    let dr_name = dr_name_of(dr);
    let mut data = BTreeMap::new();
    data.insert(
        "valkey.conf".to_string(),
        configmap_content(tenant, &dr_name),
    );
    ConfigMap {
        metadata: ObjectMeta {
            name: Some(config_map_name(tenant, &dr_name)),
            namespace: Some(tenant.to_string()),
            labels: Some(valkey_labels(tenant, &dr_name)),
            owner_references: Some(vec![owner_reference(dr)]),
            ..Default::default()
        },
        data: Some(data),
        binary_data: None,
        immutable: None,
    }
}

/// Builds the headless Service (`ClusterIP: None`) fronting the
/// StatefulSet's pods, port `valkey` 6379/TCP.
pub fn build_service(dr: &DataResource) -> Service {
    let tenant = dr.spec.tenant.as_str();
    let dr_name = dr_name_of(dr);
    Service {
        metadata: ObjectMeta {
            name: Some(service_name(tenant, &dr_name)),
            namespace: Some(tenant.to_string()),
            labels: Some(valkey_labels(tenant, &dr_name)),
            owner_references: Some(vec![owner_reference(dr)]),
            ..Default::default()
        },
        spec: Some(ServiceSpec {
            type_: Some("ClusterIP".to_string()),
            cluster_ip: Some("None".to_string()),
            selector: Some(selector_labels(&dr_name)),
            ports: Some(vec![ServicePort {
                name: Some("valkey".to_string()),
                port: 6379,
                target_port: Some(IntOrString::Int(6379)),
                protocol: Some("TCP".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        status: None,
    }
}

/// Builds the Valkey StatefulSet: `valkey/valkey:8-bookworm`, a
/// `busybox:latest` `configure-replicaof` init container, a `data` PVC
/// template sized from `storage` with **no** `storageClassName` (cluster
/// default, matching the Go port target), and
/// `runAsNonRoot/runAsUser/fsGroup = 999`.
pub fn build_statefulset(dr: &DataResource, replicas: i32, storage: &str) -> StatefulSet {
    let tenant = dr.spec.tenant.as_str();
    let dr_name = dr_name_of(dr);
    let svc_name = service_name(tenant, &dr_name);
    let secret_nm = secret_name(tenant, &dr_name);
    let config_map_nm = config_map_name(tenant, &dr_name);

    let init_container = Container {
        name: "configure-replicaof".to_string(),
        image: Some("busybox:latest".to_string()),
        command: Some(vec![
            "sh".to_string(),
            "-c".to_string(),
            replicaof_script(&svc_name, tenant),
        ]),
        volume_mounts: Some(vec![
            VolumeMount {
                name: "config-work".to_string(),
                mount_path: "/etc/valkey-work".to_string(),
                ..Default::default()
            },
            VolumeMount {
                name: "config".to_string(),
                mount_path: "/etc/valkey".to_string(),
                read_only: Some(true),
                ..Default::default()
            },
            VolumeMount {
                name: "auth".to_string(),
                mount_path: "/etc/valkey-auth".to_string(),
                read_only: Some(true),
                ..Default::default()
            },
        ]),
        ..Default::default()
    };

    let ping_probe = |initial_delay: i32, period: i32| Probe {
        exec: Some(ExecAction {
            command: Some(vec!["valkey-cli".to_string(), "ping".to_string()]),
        }),
        initial_delay_seconds: Some(initial_delay),
        period_seconds: Some(period),
        timeout_seconds: Some(1),
        success_threshold: Some(1),
        failure_threshold: Some(3),
        ..Default::default()
    };

    let main_container = Container {
        name: "valkey".to_string(),
        image: Some("docker.io/valkey/valkey:8-bookworm".to_string()),
        command: Some(vec![
            "valkey-server".to_string(),
            "/etc/valkey-work/valkey.conf".to_string(),
        ]),
        ports: Some(vec![ContainerPort {
            name: Some("valkey".to_string()),
            container_port: 6379,
            protocol: Some("TCP".to_string()),
            ..Default::default()
        }]),
        volume_mounts: Some(vec![
            VolumeMount {
                name: "config-work".to_string(),
                mount_path: "/etc/valkey-work".to_string(),
                read_only: Some(false),
                ..Default::default()
            },
            VolumeMount {
                name: "auth".to_string(),
                mount_path: "/etc/valkey-auth".to_string(),
                read_only: Some(true),
                ..Default::default()
            },
            VolumeMount {
                name: "data".to_string(),
                mount_path: "/data".to_string(),
                ..Default::default()
            },
        ]),
        readiness_probe: Some(ping_probe(5, 5)),
        liveness_probe: Some(ping_probe(10, 10)),
        resources: Some(ResourceRequirements {
            requests: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("100m".to_string())),
                ("memory".to_string(), Quantity("128Mi".to_string())),
            ])),
            limits: Some(BTreeMap::from([
                ("cpu".to_string(), Quantity("500m".to_string())),
                ("memory".to_string(), Quantity("512Mi".to_string())),
            ])),
            ..Default::default()
        }),
        ..Default::default()
    };

    let volumes = vec![
        Volume {
            name: "config".to_string(),
            config_map: Some(ConfigMapVolumeSource {
                name: config_map_nm,
                default_mode: Some(0o644),
                ..Default::default()
            }),
            ..Default::default()
        },
        Volume {
            name: "config-work".to_string(),
            empty_dir: Some(EmptyDirVolumeSource::default()),
            ..Default::default()
        },
        Volume {
            name: "auth".to_string(),
            secret: Some(SecretVolumeSource {
                secret_name: Some(secret_nm),
                default_mode: Some(0o400),
                ..Default::default()
            }),
            ..Default::default()
        },
    ];

    let pvc = PersistentVolumeClaim {
        metadata: ObjectMeta {
            name: Some("data".to_string()),
            ..Default::default()
        },
        spec: Some(PersistentVolumeClaimSpec {
            access_modes: Some(vec!["ReadWriteOnce".to_string()]),
            resources: Some(VolumeResourceRequirements {
                requests: Some(BTreeMap::from([(
                    "storage".to_string(),
                    Quantity(storage.to_string()),
                )])),
                ..Default::default()
            }),
            // Deliberately omitted: matches the Go port target, which
            // relies on the cluster default `StorageClass` rather than
            // pinning one here.
            storage_class_name: None,
            ..Default::default()
        }),
        status: None,
    };

    StatefulSet {
        metadata: ObjectMeta {
            name: Some(stateful_set_name(tenant, &dr_name)),
            namespace: Some(tenant.to_string()),
            labels: Some(valkey_labels(tenant, &dr_name)),
            owner_references: Some(vec![owner_reference(dr)]),
            ..Default::default()
        },
        spec: Some(StatefulSetSpec {
            service_name: Some(svc_name),
            replicas: Some(replicas),
            // Deprovisioning a DataResource deletes its data PVCs (the
            // StatefulSet controller does not otherwise GC them); scale-down
            // retains them so replicas can rejoin without data loss.
            persistent_volume_claim_retention_policy: Some(
                StatefulSetPersistentVolumeClaimRetentionPolicy {
                    when_deleted: Some("Delete".to_string()),
                    when_scaled: Some("Retain".to_string()),
                },
            ),
            selector: LabelSelector {
                match_labels: Some(selector_labels(&dr_name)),
                ..Default::default()
            },
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(valkey_labels(tenant, &dr_name)),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    init_containers: Some(vec![init_container]),
                    containers: vec![main_container],
                    security_context: Some(PodSecurityContext {
                        run_as_non_root: Some(true),
                        run_as_user: Some(999),
                        fs_group: Some(999),
                        ..Default::default()
                    }),
                    volumes: Some(volumes),
                    ..Default::default()
                }),
            },
            volume_claim_templates: Some(vec![pvc]),
            ..Default::default()
        }),
        status: None,
    }
}

/// Builds the PodDisruptionBudget (`minAvailable: 1`) when `replicas > 1`,
/// else `None` — a single-replica Valkey has nothing to keep available
/// across a voluntary disruption.
pub fn build_pdb(dr: &DataResource, replicas: i32) -> Option<PodDisruptionBudget> {
    if replicas <= 1 {
        return None;
    }
    let tenant = dr.spec.tenant.as_str();
    let dr_name = dr_name_of(dr);
    Some(PodDisruptionBudget {
        metadata: ObjectMeta {
            name: Some(pdb_name(tenant, &dr_name)),
            namespace: Some(tenant.to_string()),
            labels: Some(valkey_labels(tenant, &dr_name)),
            owner_references: Some(vec![owner_reference(dr)]),
            ..Default::default()
        },
        spec: Some(PodDisruptionBudgetSpec {
            min_available: Some(IntOrString::Int(1)),
            selector: Some(LabelSelector {
                match_labels: Some(selector_labels(&dr_name)),
                ..Default::default()
            }),
            ..Default::default()
        }),
        status: None,
    })
}

// ---------------------------------------------------------------------
// Status helpers.
// ---------------------------------------------------------------------

/// Current wall-clock time as a `k8s_openapi` [`Time`], for
/// `Condition.last_transition_time`.
fn now() -> Time {
    Time(k8s_openapi::jiff::Timestamp::now())
}

/// Upserts `new` into `conditions` by `type_` (replacing an existing entry
/// of the same type in place, or appending) — mirrors Kubernetes'
/// `meta.SetStatusCondition` upsert-by-type semantics, so a status patch
/// that necessarily replaces the whole `conditions` array (a JSON merge
/// patch cannot merge arrays element-wise) never drops a condition set on
/// a previous, unrelated reconcile.
pub(crate) fn upsert_condition(conditions: &mut Vec<Condition>, new: Condition) {
    if let Some(existing) = conditions.iter_mut().find(|c| c.type_ == new.type_) {
        *existing = new;
    } else {
        conditions.push(new);
    }
}

// ---------------------------------------------------------------------
// Store: Kubernetes I/O factored behind a trait for testability.
// ---------------------------------------------------------------------

/// Every Kubernetes read/write [`reconcile_inner`] needs for a single
/// `valkey-stream` `DataResource`, factored out so unit tests exercise the
/// full gate/apply/cleanup/finalizer flow against a fake implementation —
/// no live cluster, no `tower-test` HTTP mocking required. [`KubeStore`] is
/// the production implementation backed by [`kube::Client`].
pub trait Store: Send + Sync {
    /// Returns the existing Valkey auth Secret's `password` field, or
    /// `None` if the Secret does not exist yet — so the caller reuses the
    /// password across reconciles instead of rotating it every call.
    fn get_secret_password(
        &self,
        namespace: &str,
        name: &str,
    ) -> impl Future<Output = Result<Option<String>>> + Send;
    /// Server-side-applies the Secret.
    fn apply_secret(
        &self,
        namespace: &str,
        obj: &Secret,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Server-side-applies the ConfigMap.
    fn apply_config_map(
        &self,
        namespace: &str,
        obj: &ConfigMap,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Server-side-applies the Service.
    fn apply_service(
        &self,
        namespace: &str,
        obj: &Service,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Returns the StatefulSet's `status.readyReplicas` (`0` if absent),
    /// or `None` if the StatefulSet does not exist yet — distinguishes the
    /// Go reconciler's "just created" `Provisioning` transition from a
    /// readiness recheck on a StatefulSet that already existed.
    fn get_stateful_set_ready_replicas(
        &self,
        namespace: &str,
        name: &str,
    ) -> impl Future<Output = Result<Option<i32>>> + Send;
    /// Server-side-applies the StatefulSet.
    fn apply_stateful_set(
        &self,
        namespace: &str,
        obj: &StatefulSet,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Server-side-applies the PodDisruptionBudget.
    fn apply_pdb(
        &self,
        namespace: &str,
        obj: &PodDisruptionBudget,
    ) -> impl Future<Output = Result<()>> + Send;
    /// JSON-merge-patches `DataResource.status` (status subresource only —
    /// never a full-object replace, which would drop the Rust
    /// [`DataResourceSpec`](crate::crd::DataResourceSpec)'s un-mirrored Go
    /// fields).
    fn patch_status(
        &self,
        dr_namespace: &str,
        dr_name: &str,
        status: &DataResourceStatus,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Replaces `DataResource.metadata.finalizers` with `finalizers`.
    /// Test-only: production uses `kube::runtime::finalizer` (safe JSON patch).
    #[cfg(test)]
    fn set_finalizers(
        &self,
        dr_namespace: &str,
        dr_name: &str,
        finalizers: Vec<String>,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Deletes the Secret; a `404` is treated as success (idempotent).
    fn delete_secret(&self, namespace: &str, name: &str)
        -> impl Future<Output = Result<()>> + Send;
    /// Deletes the ConfigMap; a `404` is treated as success (idempotent).
    fn delete_config_map(
        &self,
        namespace: &str,
        name: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Deletes the Service; a `404` is treated as success (idempotent).
    fn delete_service(
        &self,
        namespace: &str,
        name: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Deletes the StatefulSet; a `404` is treated as success (idempotent).
    fn delete_stateful_set(
        &self,
        namespace: &str,
        name: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Deletes the PodDisruptionBudget; a `404` is treated as success
    /// (idempotent).
    fn delete_pdb(&self, namespace: &str, name: &str) -> impl Future<Output = Result<()>> + Send;
}

/// Production [`Store`] backed by a real [`kube::Client`]. Every
/// object-shaped method delegates to [`KubeStore::apply_object`] /
/// [`KubeStore::delete_object`] so there is exactly one place that talks to
/// the Kubernetes API per verb, regardless of object kind.
#[derive(Clone)]
pub struct KubeStore {
    client: Client,
}

impl KubeStore {
    /// Builds a [`KubeStore`] backed by `client`.
    pub fn new(client: Client) -> Self {
        Self { client }
    }

    fn api<K>(&self, namespace: &str) -> Api<K>
    where
        K: Resource<Scope = NamespaceResourceScope, DynamicType = ()>,
    {
        Api::namespaced(self.client.clone(), namespace)
    }

    /// Server-side-applies `obj` (create-or-update, idempotent) under
    /// [`FIELD_MANAGER`].
    async fn apply_object<K>(&self, namespace: &str, obj: &K) -> Result<()>
    where
        K: Resource<Scope = NamespaceResourceScope, DynamicType = ()>
            + Clone
            + Serialize
            + DeserializeOwned
            + Debug,
    {
        let name = obj.meta().name.clone().ok_or(Error::MissingName)?;
        self.api::<K>(namespace)
            .patch(
                &name,
                &PatchParams::apply(FIELD_MANAGER).force(),
                &Patch::Apply(obj),
            )
            .await?;
        Ok(())
    }

    /// Deletes the named object, treating `404 Not Found` as success.
    async fn delete_object<K>(&self, namespace: &str, name: &str) -> Result<()>
    where
        K: Resource<Scope = NamespaceResourceScope, DynamicType = ()>
            + Clone
            + Serialize
            + DeserializeOwned
            + Debug,
    {
        match self
            .api::<K>(namespace)
            .delete(name, &DeleteParams::default())
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ref status)) if status.code == 404 => Ok(()),
            Err(err) => Err(err.into()),
        }
    }
}

impl Store for KubeStore {
    async fn get_secret_password(&self, namespace: &str, name: &str) -> Result<Option<String>> {
        let secret = self.api::<Secret>(namespace).get_opt(name).await?;
        Ok(secret.and_then(|s| s.data).and_then(|data| {
            data.get("password")
                .map(|bytes| String::from_utf8_lossy(&bytes.0).into_owned())
        }))
    }

    async fn apply_secret(&self, namespace: &str, obj: &Secret) -> Result<()> {
        self.apply_object(namespace, obj).await
    }

    async fn apply_config_map(&self, namespace: &str, obj: &ConfigMap) -> Result<()> {
        self.apply_object(namespace, obj).await
    }

    async fn apply_service(&self, namespace: &str, obj: &Service) -> Result<()> {
        self.apply_object(namespace, obj).await
    }

    async fn get_stateful_set_ready_replicas(
        &self,
        namespace: &str,
        name: &str,
    ) -> Result<Option<i32>> {
        let ss = self.api::<StatefulSet>(namespace).get_opt(name).await?;
        Ok(ss.map(|ss| ss.status.and_then(|s| s.ready_replicas).unwrap_or(0)))
    }

    async fn apply_stateful_set(&self, namespace: &str, obj: &StatefulSet) -> Result<()> {
        self.apply_object(namespace, obj).await
    }

    async fn apply_pdb(&self, namespace: &str, obj: &PodDisruptionBudget) -> Result<()> {
        self.apply_object(namespace, obj).await
    }

    async fn patch_status(
        &self,
        dr_namespace: &str,
        dr_name: &str,
        status: &DataResourceStatus,
    ) -> Result<()> {
        let patch = serde_json::json!({ "status": status });
        self.api::<DataResource>(dr_namespace)
            .patch_status(dr_name, &PatchParams::default(), &Patch::Merge(patch))
            .await?;
        Ok(())
    }

    #[cfg(test)]
    async fn set_finalizers(
        &self,
        dr_namespace: &str,
        dr_name: &str,
        finalizers: Vec<String>,
    ) -> Result<()> {
        let patch = serde_json::json!({ "metadata": { "finalizers": finalizers } });
        self.api::<DataResource>(dr_namespace)
            .patch(dr_name, &PatchParams::default(), &Patch::Merge(patch))
            .await?;
        Ok(())
    }

    async fn delete_secret(&self, namespace: &str, name: &str) -> Result<()> {
        self.delete_object::<Secret>(namespace, name).await
    }

    async fn delete_config_map(&self, namespace: &str, name: &str) -> Result<()> {
        self.delete_object::<ConfigMap>(namespace, name).await
    }

    async fn delete_service(&self, namespace: &str, name: &str) -> Result<()> {
        self.delete_object::<Service>(namespace, name).await
    }

    async fn delete_stateful_set(&self, namespace: &str, name: &str) -> Result<()> {
        self.delete_object::<StatefulSet>(namespace, name).await
    }

    async fn delete_pdb(&self, namespace: &str, name: &str) -> Result<()> {
        self.delete_object::<PodDisruptionBudget>(namespace, name)
            .await
    }
}

// ---------------------------------------------------------------------
// Reconcile orchestration.
// ---------------------------------------------------------------------

/// Shared state handed to every [`reconcile`] call by the controller
/// runtime (wired up in a later task).
pub struct Context {
    /// Kubernetes client backing the production [`KubeStore`].
    pub client: Client,
    /// `streaming` category gate (PostHog flag + license tier).
    pub gate: nest_gating::Gate,
}

/// Deletes the five managed Valkey objects for `dr_name` in `tenant`'s
/// namespace — mirrors `reconcileKeyvalueDelete` in the Go port target,
/// plus the Secret and PodDisruptionBudget this Rust reconciler
/// additionally owns. Each delete already tolerates `404`, so calling this
/// more than once (e.g. after a prior cleanup attempt failed partway
/// through) is safe.
async fn cleanup<S: Store>(
    dr_namespace: &str,
    tenant: &str,
    dr_name: &str,
    store: &S,
) -> Result<()> {
    if tenant != dr_namespace {
        // Tenant-isolation guard: a mismatched resource never created
        // objects (see `apply`), so there is nothing to clean — and we must
        // never delete in a foreign namespace.
        tracing::warn!("skipping cleanup: spec.tenant != resource namespace");
        return Ok(());
    }
    store
        .delete_stateful_set(tenant, &stateful_set_name(tenant, dr_name))
        .await?;
    store
        .delete_service(tenant, &service_name(tenant, dr_name))
        .await?;
    store
        .delete_config_map(tenant, &config_map_name(tenant, dr_name))
        .await?;
    store
        .delete_secret(tenant, &secret_name(tenant, dr_name))
        .await?;
    store.delete_pdb(tenant, &pdb_name(tenant, dr_name)).await?;
    Ok(())
}

/// Gate-checks, then builds/applies the five managed Valkey objects for
/// `dr` and writes the resulting `DataResourceStatus` — mirrors
/// `reconcileKeyvalue` in the Go port target (stream-profiled).
async fn apply<S: Store>(
    dr: &DataResource,
    dr_namespace: &str,
    dr_name: &str,
    gate: &nest_gating::Gate,
    store: &S,
) -> Result<Action> {
    let tenant = dr.spec.tenant.as_str();
    let generation = dr.metadata.generation;
    let existing_conditions = dr
        .status
        .as_ref()
        .and_then(|s| s.conditions.clone())
        .unwrap_or_default();

    if tenant != dr_namespace {
        // Tenant isolation: objects are written/deleted in `spec.tenant`'s
        // namespace, so it must be the resource's own namespace — otherwise
        // a crafted DataResource could overwrite another tenant's objects.
        let mut conditions = existing_conditions;
        upsert_condition(
            &mut conditions,
            Condition {
                type_: "Validated".to_string(),
                status: "False".to_string(),
                reason: "TenantNamespaceMismatch".to_string(),
                message: "spec.tenant must equal the resource namespace".to_string(),
                observed_generation: generation,
                last_transition_time: now(),
            },
        );
        let status = DataResourceStatus {
            phase: Some("Failed".to_string()),
            conditions: Some(conditions),
            endpoints: None,
            observed_generation: None,
        };
        store.patch_status(dr_namespace, dr_name, &status).await?;
        // Permanent spec error: only a spec edit can fix it.
        return Ok(Action::await_change());
    }

    match gate::check(
        gate,
        dr_namespace,
        tenant,
        generation,
        existing_conditions.clone(),
        now(),
    ) {
        gate::Decision::Denied(status) => {
            store.patch_status(dr_namespace, dr_name, &status).await?;
            return Ok(Action::requeue(Duration::from_secs(60)));
        }
        gate::Decision::Allowed => {}
    }

    let replicas = match desired_replicas(&dr.spec) {
        Ok(replicas) => replicas,
        Err(err) => {
            let mut conditions = existing_conditions;
            upsert_condition(
                &mut conditions,
                Condition {
                    type_: "Failed".to_string(),
                    status: "True".to_string(),
                    reason: "Failed".to_string(),
                    message: err.to_string(),
                    observed_generation: generation,
                    last_transition_time: now(),
                },
            );
            let status = DataResourceStatus {
                phase: Some("Failed".to_string()),
                conditions: Some(conditions),
                endpoints: None,
                observed_generation: None,
            };
            store.patch_status(dr_namespace, dr_name, &status).await?;
            return Err(err);
        }
    };

    let storage = storage_size(&dr.spec);
    let secret_nm = secret_name(tenant, dr_name);
    let password = match store.get_secret_password(tenant, &secret_nm).await? {
        Some(pw) => pw,
        None => generate_password(32)?,
    };
    store
        .apply_secret(tenant, &build_secret(dr, &password))
        .await?;
    store.apply_config_map(tenant, &build_configmap(dr)).await?;
    store.apply_service(tenant, &build_service(dr)).await?;

    let ss_name = stateful_set_name(tenant, dr_name);
    let existing_ready = store
        .get_stateful_set_ready_replicas(tenant, &ss_name)
        .await?;
    store
        .apply_stateful_set(tenant, &build_statefulset(dr, replicas, &storage))
        .await?;
    if let Some(pdb) = build_pdb(dr, replicas) {
        store.apply_pdb(tenant, &pdb).await?;
    }

    let mut conditions = existing_conditions;
    let status = match existing_ready {
        None => {
            upsert_condition(
                &mut conditions,
                Condition {
                    type_: "Provisioning".to_string(),
                    status: "True".to_string(),
                    reason: "Provisioning".to_string(),
                    message: "Valkey StatefulSet created".to_string(),
                    observed_generation: generation,
                    last_transition_time: now(),
                },
            );
            DataResourceStatus {
                phase: Some("Provisioning".to_string()),
                conditions: Some(conditions),
                endpoints: None,
                observed_generation: None,
            }
        }
        Some(ready) if ready >= replicas => {
            let svc_name = service_name(tenant, dr_name);
            upsert_condition(
                &mut conditions,
                Condition {
                    type_: "Ready".to_string(),
                    status: "True".to_string(),
                    reason: "Ready".to_string(),
                    message: format!("Valkey ready ({ready}/{replicas} replicas)"),
                    observed_generation: generation,
                    last_transition_time: now(),
                },
            );
            DataResourceStatus {
                phase: Some("Ready".to_string()),
                conditions: Some(conditions),
                endpoints: Some(ResourceEndpoints {
                    native: Some(endpoint(&svc_name, tenant, replicas)),
                    grpc: None,
                    rest: None,
                }),
                observed_generation: generation,
            }
        }
        Some(ready) => {
            upsert_condition(
                &mut conditions,
                Condition {
                    type_: "Provisioning".to_string(),
                    status: "True".to_string(),
                    reason: "Provisioning".to_string(),
                    message: format!("Waiting for Valkey replicas ({ready}/{replicas} ready)"),
                    observed_generation: generation,
                    last_transition_time: now(),
                },
            );
            DataResourceStatus {
                phase: Some("Provisioning".to_string()),
                conditions: Some(conditions),
                endpoints: None,
                observed_generation: None,
            }
        }
    };

    let is_ready = status.phase.as_deref() == Some("Ready");
    store.patch_status(dr_namespace, dr_name, &status).await?;
    let requeue_secs = if is_ready { 300 } else { 15 };
    Ok(Action::requeue(Duration::from_secs(requeue_secs)))
}

/// Core reconcile logic for a single `valkey-stream` `DataResource`,
/// factored out from [`reconcile`] so unit tests exercise the full
/// gate/apply/cleanup/finalizer flow against a fake [`Store`] without a
/// live cluster.
///
/// Dispatch mirrors `kube::runtime::finalizer`'s state machine (used by the
/// production [`reconcile`]; hand-rolled here only so the add/remove patch
/// is factored behind [`Store`] for cluster-free tests):
/// - deleting + finalizer present → [`cleanup`], then remove the
///   finalizer.
/// - deleting + finalizer absent → nothing to do.
/// - not deleting + finalizer absent → add the finalizer and wait for the
///   patch to trigger a fresh reconcile (no apply yet).
/// - not deleting + finalizer present → [`apply`].
#[cfg(test)]
pub async fn reconcile_inner<S: Store>(
    dr: &DataResource,
    gate: &nest_gating::Gate,
    store: &S,
) -> Result<Action> {
    let dr_name = dr.metadata.name.clone().ok_or(Error::MissingName)?;
    let dr_namespace = dr
        .metadata
        .namespace
        .clone()
        .ok_or(Error::MissingNamespace)?;
    let finalizers = dr.metadata.finalizers.clone().unwrap_or_default();
    let has_finalizer = finalizers.iter().any(|f| f == FINALIZER_NAME);
    let deleting = dr.metadata.deletion_timestamp.is_some();

    if deleting {
        if !has_finalizer {
            // Nothing to clean up (finalizer already removed, or never
            // added) — mirrors `kube::runtime::finalizer`'s
            // `finalizer_index: None, is_deleting: true` branch.
            return Ok(Action::await_change());
        }
        cleanup(&dr_namespace, dr.spec.tenant.as_str(), &dr_name, store).await?;
        let remaining: Vec<String> = finalizers
            .into_iter()
            .filter(|f| f != FINALIZER_NAME)
            .collect();
        store
            .set_finalizers(&dr_namespace, &dr_name, remaining)
            .await?;
        return Ok(Action::await_change());
    }

    if !has_finalizer {
        let mut updated = finalizers;
        updated.push(FINALIZER_NAME.to_string());
        store
            .set_finalizers(&dr_namespace, &dr_name, updated)
            .await?;
        // No point applying yet — the finalizer patch triggers a fresh
        // reconcile, mirroring `kube::runtime::finalizer`'s behavior.
        return Ok(Action::await_change());
    }

    apply(dr, &dr_namespace, &dr_name, gate, store).await
}

/// Controller entry point for `valkey-stream` `DataResource`s — the
/// function wired into `kube::runtime::Controller::run` in a later task.
/// Wraps [`apply`]/[`cleanup`] in `kube::runtime::finalizer` (safe
/// JSON-patch add/remove of [`FINALIZER_NAME`]) over the production
/// [`KubeStore`]; [`reconcile_inner`] is the equivalent dispatch used by
/// unit tests against a fake store.
pub async fn reconcile(dr: Arc<DataResource>, ctx: Arc<Context>) -> Result<Action> {
    let dr_name = dr.metadata.name.clone().ok_or(Error::MissingName)?;
    let dr_namespace = dr
        .metadata
        .namespace
        .clone()
        .ok_or(Error::MissingNamespace)?;
    let store = KubeStore::new(ctx.client.clone());
    let api: Api<DataResource> = Api::namespaced(ctx.client.clone(), &dr_namespace);
    finalizer(&api, FINALIZER_NAME, dr, |event| async {
        match event {
            FinalizerEvent::Apply(dr) => {
                apply(&dr, &dr_namespace, &dr_name, &ctx.gate, &store).await
            }
            FinalizerEvent::Cleanup(dr) => {
                cleanup(&dr_namespace, dr.spec.tenant.as_str(), &dr_name, &store).await?;
                Ok(Action::await_change())
            }
        }
    })
    .await
    .map_err(|e| Error::Finalizer(Box::new(e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::{ReplicaConfig, ReplicaCountSpec, ResourceSize};
    use anyhow::Result as AnyResult;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use std::sync::Mutex;

    // -------------------------------------------------------------
    // Test fixtures.
    // -------------------------------------------------------------

    fn sample_dr(name: &str, tenant: &str) -> DataResource {
        DataResource::new(
            name,
            DataResourceSpec {
                r#type: "valkey-stream".to_string(),
                category: Some("streaming".to_string()),
                tenant: tenant.to_string(),
                size: None,
                replicas: None,
            },
        )
    }

    fn with_namespace(mut dr: DataResource, namespace: &str) -> DataResource {
        dr.metadata.namespace = Some(namespace.to_string());
        dr.metadata.generation = Some(3);
        dr
    }

    fn with_finalizer(mut dr: DataResource) -> DataResource {
        dr.metadata.finalizers = Some(vec![FINALIZER_NAME.to_string()]);
        dr
    }

    fn with_deletion_timestamp(mut dr: DataResource) -> DataResource {
        dr.metadata.deletion_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::now()));
        dr
    }

    struct AlwaysFlag(bool);
    impl nest_gating::FlagProvider for AlwaysFlag {
        fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> AnyResult<bool> {
            Ok(self.0)
        }
    }
    struct FreeTier;
    impl nest_gating::TierProvider for FreeTier {
        fn tier(&self, _namespace: &str, _tenant: &str) -> AnyResult<String> {
            Ok("free".to_string())
        }
    }

    fn gate_on() -> nest_gating::Gate {
        nest_gating::Gate::new(AlwaysFlag(true), FreeTier)
    }
    fn gate_off() -> nest_gating::Gate {
        nest_gating::Gate::new(AlwaysFlag(false), FreeTier)
    }

    /// In-memory [`Store`] fake: records every call so reconcile-level
    /// tests assert on *intended* Kubernetes operations without a live
    /// cluster or HTTP mocking.
    #[derive(Default)]
    struct FakeStore {
        state: Mutex<FakeState>,
    }

    #[derive(Default)]
    struct FakeState {
        existing_password: Option<String>,
        /// `None` => StatefulSet not found yet (first apply). `Some(n)` =>
        /// found, with `status.readyReplicas = n`.
        existing_stateful_set_ready: Option<i32>,
        applied_secrets: Vec<Secret>,
        applied_configmaps: Vec<ConfigMap>,
        applied_services: Vec<Service>,
        applied_statefulsets: Vec<StatefulSet>,
        applied_pdbs: Vec<PodDisruptionBudget>,
        deleted: Vec<(&'static str, String, String)>,
        patched_statuses: Vec<DataResourceStatus>,
        finalizer_patches: Vec<Vec<String>>,
    }

    impl FakeStore {
        fn with_password(password: &str) -> Self {
            let store = Self::default();
            store.state.lock().unwrap().existing_password = Some(password.to_string());
            store
        }

        fn with_stateful_set_ready(ready: i32) -> Self {
            let store = Self::default();
            store.state.lock().unwrap().existing_stateful_set_ready = Some(ready);
            store
        }

        fn total_applied(&self) -> usize {
            let s = self.state.lock().unwrap();
            s.applied_secrets.len()
                + s.applied_configmaps.len()
                + s.applied_services.len()
                + s.applied_statefulsets.len()
                + s.applied_pdbs.len()
        }
    }

    impl Store for FakeStore {
        async fn get_secret_password(
            &self,
            _namespace: &str,
            _name: &str,
        ) -> Result<Option<String>> {
            Ok(self.state.lock().unwrap().existing_password.clone())
        }

        async fn apply_secret(&self, _namespace: &str, obj: &Secret) -> Result<()> {
            self.state.lock().unwrap().applied_secrets.push(obj.clone());
            Ok(())
        }

        async fn apply_config_map(&self, _namespace: &str, obj: &ConfigMap) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .applied_configmaps
                .push(obj.clone());
            Ok(())
        }

        async fn apply_service(&self, _namespace: &str, obj: &Service) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .applied_services
                .push(obj.clone());
            Ok(())
        }

        async fn get_stateful_set_ready_replicas(
            &self,
            _namespace: &str,
            _name: &str,
        ) -> Result<Option<i32>> {
            Ok(self.state.lock().unwrap().existing_stateful_set_ready)
        }

        async fn apply_stateful_set(&self, _namespace: &str, obj: &StatefulSet) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .applied_statefulsets
                .push(obj.clone());
            Ok(())
        }

        async fn apply_pdb(&self, _namespace: &str, obj: &PodDisruptionBudget) -> Result<()> {
            self.state.lock().unwrap().applied_pdbs.push(obj.clone());
            Ok(())
        }

        async fn patch_status(
            &self,
            _dr_namespace: &str,
            _dr_name: &str,
            status: &DataResourceStatus,
        ) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .patched_statuses
                .push(status.clone());
            Ok(())
        }

        async fn set_finalizers(
            &self,
            _dr_namespace: &str,
            _dr_name: &str,
            finalizers: Vec<String>,
        ) -> Result<()> {
            self.state
                .lock()
                .unwrap()
                .finalizer_patches
                .push(finalizers);
            Ok(())
        }

        async fn delete_secret(&self, namespace: &str, name: &str) -> Result<()> {
            self.state.lock().unwrap().deleted.push((
                "Secret",
                namespace.to_string(),
                name.to_string(),
            ));
            Ok(())
        }

        async fn delete_config_map(&self, namespace: &str, name: &str) -> Result<()> {
            self.state.lock().unwrap().deleted.push((
                "ConfigMap",
                namespace.to_string(),
                name.to_string(),
            ));
            Ok(())
        }

        async fn delete_service(&self, namespace: &str, name: &str) -> Result<()> {
            self.state.lock().unwrap().deleted.push((
                "Service",
                namespace.to_string(),
                name.to_string(),
            ));
            Ok(())
        }

        async fn delete_stateful_set(&self, namespace: &str, name: &str) -> Result<()> {
            self.state.lock().unwrap().deleted.push((
                "StatefulSet",
                namespace.to_string(),
                name.to_string(),
            ));
            Ok(())
        }

        async fn delete_pdb(&self, namespace: &str, name: &str) -> Result<()> {
            self.state.lock().unwrap().deleted.push((
                "PodDisruptionBudget",
                namespace.to_string(),
                name.to_string(),
            ));
            Ok(())
        }
    }

    // -------------------------------------------------------------
    // Builder tests.
    // -------------------------------------------------------------

    #[test]
    fn build_configmap_is_noeviction_not_allkeys_lru() {
        let dr = sample_dr("events", "t1");
        let cm = build_configmap(&dr);
        let content = cm.data.unwrap().remove("valkey.conf").unwrap();
        assert!(content.contains("maxmemory-policy noeviction"));
        assert!(content.contains("appendonly yes"));
        assert!(content.contains("appendfsync everysec"));
        assert!(content.contains("include /etc/valkey-auth/auth.conf"));
        assert!(!content.contains("allkeys-lru"));
        assert!(
            !content.contains("maxmemory "),
            "stream profile must not force a maxmemory directive"
        );
    }

    #[test]
    fn build_statefulset_matches_port_target_shape() {
        let dr = sample_dr("events", "t1");
        let ss = build_statefulset(&dr, 1, "1Gi");
        let spec = ss.spec.unwrap();
        let pod_spec = spec.template.spec.unwrap();

        let main = &pod_spec.containers[0];
        assert_eq!(
            main.image.as_deref(),
            Some("docker.io/valkey/valkey:8-bookworm")
        );
        assert_eq!(spec.replicas, Some(1));

        let pvc = &spec.volume_claim_templates.unwrap()[0];
        let pvc_spec = pvc.spec.as_ref().unwrap();
        assert!(
            pvc_spec.storage_class_name.is_none(),
            "must not pin a storageClassName"
        );
        let requested = pvc_spec
            .resources
            .as_ref()
            .unwrap()
            .requests
            .as_ref()
            .unwrap()
            .get("storage")
            .unwrap();
        assert_eq!(requested.0, "1Gi");

        let sc = pod_spec.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_user, Some(999));
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.fs_group, Some(999));

        let init_containers = pod_spec.init_containers.unwrap();
        assert_eq!(init_containers.len(), 1);
        assert_eq!(init_containers[0].name, "configure-replicaof");
        assert_eq!(init_containers[0].image.as_deref(), Some("busybox:latest"));
    }

    #[test]
    fn build_statefulset_replicas_follow_spec() {
        let dr = sample_dr("events", "t1");
        let ss = build_statefulset(&dr, 3, "5Gi");
        assert_eq!(ss.spec.unwrap().replicas, Some(3));
    }

    #[test]
    fn build_service_is_headless_on_port_6379() {
        let dr = sample_dr("events", "t1");
        let svc = build_service(&dr);
        let spec = svc.spec.unwrap();
        assert_eq!(spec.cluster_ip.as_deref(), Some("None"));
        let port = &spec.ports.unwrap()[0];
        assert_eq!(port.port, 6379);
        assert_eq!(port.protocol.as_deref(), Some("TCP"));
    }

    #[test]
    fn build_secret_has_32_char_password_and_auth_conf() {
        let dr = sample_dr("events", "t1");
        let password = generate_password(32).expect("CSPRNG must succeed in a test environment");
        assert_eq!(password.len(), 32);
        assert!(password.chars().all(|c| c.is_ascii_alphanumeric()));

        let secret = build_secret(&dr, &password);
        let data = secret.data.unwrap();
        assert_eq!(
            String::from_utf8(data.get("password").unwrap().0.clone()).unwrap(),
            password
        );
        assert_eq!(
            String::from_utf8(data.get("auth.conf").unwrap().0.clone()).unwrap(),
            format!("requirepass {password}\n")
        );
    }

    #[test]
    fn build_pdb_none_at_one_replica_some_above() {
        let dr = sample_dr("events", "t1");
        assert!(build_pdb(&dr, 1).is_none());
        let pdb = build_pdb(&dr, 2).expect("replicas > 1 must build a PDB");
        let spec = pdb.spec.unwrap();
        assert_eq!(spec.min_available, Some(IntOrString::Int(1)));
    }

    #[test]
    fn desired_replicas_defaults_to_one() {
        let spec = DataResourceSpec {
            r#type: "valkey-stream".to_string(),
            category: None,
            tenant: "t1".to_string(),
            size: None,
            replicas: None,
        };
        assert_eq!(desired_replicas(&spec).unwrap(), 1);
    }

    #[test]
    fn desired_replicas_uses_write_default_when_positive() {
        let spec = DataResourceSpec {
            r#type: "valkey-stream".to_string(),
            category: None,
            tenant: "t1".to_string(),
            size: None,
            replicas: Some(ReplicaConfig {
                write: Some(ReplicaCountSpec {
                    default: 3,
                    ..Default::default()
                }),
                read: None,
            }),
        };
        assert_eq!(desired_replicas(&spec).unwrap(), 3);
    }

    #[test]
    fn desired_replicas_errors_when_write_default_not_positive() {
        let spec = DataResourceSpec {
            r#type: "valkey-stream".to_string(),
            category: None,
            tenant: "t1".to_string(),
            size: None,
            replicas: Some(ReplicaConfig {
                write: Some(ReplicaCountSpec::default()),
                read: None,
            }),
        };
        let err = desired_replicas(&spec).expect_err("default=0 must be rejected");
        assert!(matches!(err, Error::InvalidReplicaCount(0)));
    }

    #[test]
    fn storage_size_defaults_to_1gi() {
        let spec = DataResourceSpec {
            r#type: "valkey-stream".to_string(),
            category: None,
            tenant: "t1".to_string(),
            size: None,
            replicas: None,
        };
        assert_eq!(storage_size(&spec), "1Gi");
    }

    #[test]
    fn storage_size_uses_spec_value() {
        let spec = DataResourceSpec {
            r#type: "valkey-stream".to_string(),
            category: None,
            tenant: "t1".to_string(),
            size: Some(ResourceSize {
                storage: Some("10Gi".to_string()),
                iops: None,
            }),
            replicas: None,
        };
        assert_eq!(storage_size(&spec), "10Gi");
    }

    #[test]
    fn endpoint_single_replica() {
        assert_eq!(endpoint("svc", "ns", 1), "svc.ns.svc.cluster.local:6379");
    }

    #[test]
    fn endpoint_multi_replica() {
        assert_eq!(
            endpoint("svc", "ns", 3),
            "primary: svc-0.ns.svc.cluster.local:6379; replicas: svc-1.ns.svc.cluster.local:6379, svc-2.ns.svc.cluster.local:6379"
        );
    }

    #[test]
    fn upsert_condition_appends_new_type_and_replaces_existing() {
        let mut conditions = vec![Condition {
            type_: "Ready".to_string(),
            status: "True".to_string(),
            reason: "Ready".to_string(),
            message: "old".to_string(),
            observed_generation: Some(1),
            last_transition_time: now(),
        }];
        upsert_condition(
            &mut conditions,
            Condition {
                type_: "Provisioning".to_string(),
                status: "True".to_string(),
                reason: "Provisioning".to_string(),
                message: "new".to_string(),
                observed_generation: Some(2),
                last_transition_time: now(),
            },
        );
        assert_eq!(conditions.len(), 2);

        upsert_condition(
            &mut conditions,
            Condition {
                type_: "Ready".to_string(),
                status: "True".to_string(),
                reason: "Ready".to_string(),
                message: "updated".to_string(),
                observed_generation: Some(3),
                last_transition_time: now(),
            },
        );
        assert_eq!(conditions.len(), 2, "must replace in place, not duplicate");
        assert_eq!(
            conditions
                .iter()
                .find(|c| c.type_ == "Ready")
                .unwrap()
                .message,
            "updated"
        );
    }

    // -------------------------------------------------------------
    // reconcile_inner tests (gate / apply / cleanup / finalizer).
    // -------------------------------------------------------------

    #[tokio::test]
    async fn gate_denied_sets_pending_and_builds_zero_objects() {
        let dr = with_finalizer(with_namespace(sample_dr("events", "t1"), "t1"));
        let store = FakeStore::default();
        let action = reconcile_inner(&dr, &gate_off(), &store).await.unwrap();
        assert_eq!(action, Action::requeue(Duration::from_secs(60)));

        assert_eq!(
            store.total_applied(),
            0,
            "no objects built when the gate denies"
        );
        let patched = store.state.lock().unwrap().patched_statuses.clone();
        assert_eq!(patched.len(), 1);
        assert_eq!(patched[0].phase, Some("Pending".to_string()));
        let conditions = patched[0].conditions.clone().unwrap();
        assert_eq!(conditions[0].type_, "Gated");
        assert_eq!(conditions[0].status, "False");
    }

    // regression: security review T4 (HIGH) — spec.tenant is unvalidated and
    // used as the write/delete namespace; it must equal the resource's own.
    #[tokio::test]
    async fn tenant_namespace_mismatch_fails_and_creates_zero_objects() {
        let dr = with_finalizer(with_namespace(sample_dr("events", "victim"), "attacker"));
        let store = FakeStore::default();
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(
            action,
            Action::await_change(),
            "permanent error: no requeue"
        );
        assert_eq!(store.total_applied(), 0, "no objects in any namespace");
        let state = store.state.lock().unwrap();
        assert!(state.deleted.is_empty());
        assert_eq!(state.patched_statuses.len(), 1);
        let status = &state.patched_statuses[0];
        assert_eq!(status.phase, Some("Failed".to_string()));
        let c = &status.conditions.as_ref().unwrap()[0];
        assert_eq!(c.type_, "Validated");
        assert_eq!(c.status, "False");
        assert_eq!(c.reason, "TenantNamespaceMismatch");
        assert_eq!(c.message, "spec.tenant must equal the resource namespace");
    }

    // regression: security review T4 (HIGH) — cleanup must never delete in a
    // foreign namespace; it only drops the finalizer.
    #[tokio::test]
    async fn tenant_namespace_mismatch_cleanup_deletes_nothing_and_removes_finalizer() {
        let dr = with_deletion_timestamp(with_finalizer(with_namespace(
            sample_dr("events", "victim"),
            "attacker",
        )));
        let store = FakeStore::default();
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(action, Action::await_change());
        let state = store.state.lock().unwrap();
        assert!(state.deleted.is_empty(), "foreign namespace untouched");
        assert_eq!(state.finalizer_patches, vec![Vec::<String>::new()]);
    }

    #[test]
    fn statefulset_deletes_pvcs_on_delete_and_retains_on_scale() {
        let dr = with_namespace(sample_dr("events", "t1"), "t1");
        let ss = build_statefulset(&dr, 3, "1Gi");
        let policy = ss
            .spec
            .unwrap()
            .persistent_volume_claim_retention_policy
            .unwrap();
        assert_eq!(policy.when_deleted.as_deref(), Some("Delete"));
        assert_eq!(policy.when_scaled.as_deref(), Some("Retain"));
    }

    #[tokio::test]
    async fn missing_finalizer_adds_it_and_defers_apply() {
        let dr = with_namespace(sample_dr("events", "t1"), "t1");
        let store = FakeStore::default();
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(action, Action::await_change());

        let patches = store.state.lock().unwrap().finalizer_patches.clone();
        assert_eq!(patches, vec![vec![FINALIZER_NAME.to_string()]]);
        assert_eq!(
            store.total_applied(),
            0,
            "must not apply objects before the finalizer lands"
        );
    }

    #[tokio::test]
    async fn first_apply_creates_objects_and_sets_provisioning() {
        let dr = with_finalizer(with_namespace(sample_dr("events", "t1"), "t1"));
        let store = FakeStore::default(); // existing_stateful_set_ready = None => "not found yet"
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(action, Action::requeue(Duration::from_secs(15)));

        let state = store.state.lock().unwrap();
        assert_eq!(state.applied_secrets.len(), 1);
        assert_eq!(state.applied_configmaps.len(), 1);
        assert_eq!(state.applied_services.len(), 1);
        assert_eq!(state.applied_statefulsets.len(), 1);
        assert_eq!(
            state.applied_pdbs.len(),
            0,
            "single replica must not build a PDB"
        );
        assert_eq!(state.patched_statuses.len(), 1);
        assert_eq!(
            state.patched_statuses[0].phase,
            Some("Provisioning".to_string())
        );
        assert_eq!(
            state.patched_statuses[0].conditions.as_ref().unwrap()[0].message,
            "Valkey StatefulSet created"
        );
    }

    #[tokio::test]
    async fn ready_statefulset_sets_ready_phase_and_endpoint() {
        let dr = with_finalizer(with_namespace(sample_dr("events", "t1"), "t1"));
        let store = FakeStore::with_stateful_set_ready(1); // 1/1 ready
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(action, Action::requeue(Duration::from_secs(300)));

        let state = store.state.lock().unwrap();
        let status = &state.patched_statuses[0];
        assert_eq!(status.phase, Some("Ready".to_string()));
        assert_eq!(status.observed_generation, Some(3));
        let endpoint = status.endpoints.as_ref().unwrap().native.as_ref().unwrap();
        assert_eq!(
            endpoint,
            "t1-events-valkey-stream-headless.t1.svc.cluster.local:6379"
        );
    }

    #[tokio::test]
    async fn not_yet_ready_statefulset_stays_provisioning() {
        let dr = with_finalizer(with_namespace(sample_dr("events", "t1"), "t1"));
        let store = FakeStore::with_stateful_set_ready(0); // exists, 0/1 ready
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(action, Action::requeue(Duration::from_secs(15)));

        let state = store.state.lock().unwrap();
        let status = &state.patched_statuses[0];
        assert_eq!(status.phase, Some("Provisioning".to_string()));
        assert_eq!(
            status.conditions.as_ref().unwrap()[0].message,
            "Waiting for Valkey replicas (0/1 ready)"
        );
        assert!(status.endpoints.is_none());
    }

    #[tokio::test]
    async fn invalid_replica_count_sets_failed_and_returns_err() {
        let mut dr = with_finalizer(with_namespace(sample_dr("events", "t1"), "t1"));
        dr.spec.replicas = Some(ReplicaConfig {
            write: Some(ReplicaCountSpec::default()), // default=0 => invalid
            read: None,
        });
        let store = FakeStore::default();
        let err = reconcile_inner(&dr, &gate_on(), &store).await.unwrap_err();
        assert!(matches!(err, Error::InvalidReplicaCount(0)));

        let state = store.state.lock().unwrap();
        assert_eq!(state.patched_statuses[0].phase, Some("Failed".to_string()));
        assert_eq!(
            state.applied_secrets.len(),
            0,
            "must not build objects on invalid spec"
        );
    }

    #[tokio::test]
    async fn existing_password_is_reused_not_rotated() {
        let dr = with_finalizer(with_namespace(sample_dr("events", "t1"), "t1"));
        let store = FakeStore::with_password("existing-pw-0123456789012345678901");
        reconcile_inner(&dr, &gate_on(), &store).await.unwrap();

        let state = store.state.lock().unwrap();
        let data = state.applied_secrets[0].data.as_ref().unwrap();
        assert_eq!(
            String::from_utf8(data.get("password").unwrap().0.clone()).unwrap(),
            "existing-pw-0123456789012345678901"
        );
    }

    #[tokio::test]
    async fn delete_without_finalizer_is_a_noop() {
        let dr = with_deletion_timestamp(with_namespace(sample_dr("events", "t1"), "t1"));
        let store = FakeStore::default();
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(action, Action::await_change());

        let state = store.state.lock().unwrap();
        assert!(
            state.deleted.is_empty(),
            "nothing to clean up without the finalizer"
        );
        assert!(state.finalizer_patches.is_empty());
    }

    #[tokio::test]
    async fn delete_with_finalizer_cleans_up_all_five_objects_and_removes_finalizer() {
        let dr = with_deletion_timestamp(with_finalizer(with_namespace(
            sample_dr("events", "t1"),
            "t1",
        )));
        let store = FakeStore::default();
        let action = reconcile_inner(&dr, &gate_on(), &store).await.unwrap();
        assert_eq!(action, Action::await_change());

        let state = store.state.lock().unwrap();
        let kinds: Vec<&str> = state.deleted.iter().map(|(kind, _, _)| *kind).collect();
        assert_eq!(
            kinds,
            vec![
                "StatefulSet",
                "Service",
                "ConfigMap",
                "Secret",
                "PodDisruptionBudget"
            ]
        );
        for (_, namespace, _) in &state.deleted {
            assert_eq!(
                namespace, "t1",
                "objects live in the tenant namespace, not the DataResource's own"
            );
        }
        assert_eq!(state.finalizer_patches, vec![Vec::<String>::new()]);
    }

    // -------------------------------------------------------------
    // KubeStore / production reconcile() against a mock kube::Client.
    // -------------------------------------------------------------

    type Calls = Arc<Mutex<Vec<(String, String)>>>;

    fn not_found() -> (u16, serde_json::Value) {
        (
            404,
            serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Failure",
                "message":"not found","reason":"NotFound","code":404}),
        )
    }

    /// Canned API-server response for `(method, path)` — enough shape for
    /// kube's typed deserialization; `secret_present` toggles GET hits.
    fn canned(method: &str, path: &str, secret_present: bool) -> (u16, serde_json::Value) {
        if path.contains("/dataresources/") {
            let dr = with_namespace(sample_dr("events", "t1"), "t1");
            return (200, serde_json::to_value(dr).unwrap());
        }
        if method == "DELETE" {
            return (
                200,
                serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Success"}),
            );
        }
        if method == "GET" && path.contains("/secrets/") {
            return if secret_present {
                (
                    200,
                    serde_json::json!({"apiVersion":"v1","kind":"Secret",
                        "metadata":{"name":"s"},"data":{"password":"aHVudGVyMg=="}}),
                )
            } else {
                not_found()
            };
        }
        if method == "GET" && path.contains("/statefulsets/") {
            return if secret_present {
                (
                    200,
                    serde_json::json!({"apiVersion":"apps/v1","kind":"StatefulSet",
                        "metadata":{"name":"ss"},"status":{"replicas":2,"readyReplicas":2}}),
                )
            } else {
                not_found()
            };
        }
        let (api_version, kind) = if path.contains("/secrets/") {
            ("v1", "Secret")
        } else if path.contains("/configmaps/") {
            ("v1", "ConfigMap")
        } else if path.contains("/services/") {
            ("v1", "Service")
        } else if path.contains("/statefulsets/") {
            ("apps/v1", "StatefulSet")
        } else {
            ("policy/v1", "PodDisruptionBudget")
        };
        (
            200,
            serde_json::json!({"apiVersion":api_version,"kind":kind,"metadata":{"name":"x"}}),
        )
    }

    fn mock_client(secret_present: bool, delete_status: Option<u16>) -> (Client, Calls) {
        let calls: Calls = Arc::new(Mutex::new(Vec::new()));
        let recorded = calls.clone();
        let svc = tower::service_fn(move |req: http::Request<kube::client::Body>| {
            let method = req.method().to_string();
            let path = req.uri().path().to_string();
            recorded
                .lock()
                .unwrap()
                .push((method.clone(), path.clone()));
            let (mut code, mut body) = canned(&method, &path, secret_present);
            if method == "DELETE" {
                if let Some(c) = delete_status {
                    code = c;
                    body = serde_json::json!({"kind":"Status","apiVersion":"v1",
                        "status":"Failure","message":"boom","code":c});
                }
            }
            let resp = http::Response::builder()
                .status(code)
                .header("content-type", "application/json")
                .body(kube::client::Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap();
            async move { Ok::<_, std::convert::Infallible>(resp) }
        });
        (Client::new(svc, "default"), calls)
    }

    #[tokio::test]
    async fn kube_store_applies_each_kind_in_tenant_namespace() {
        let (client, calls) = mock_client(true, None);
        let store = KubeStore::new(client);
        let dr = with_namespace(sample_dr("events", "t1"), "t1");
        let password = "p".repeat(32);
        store
            .apply_secret("t1", &build_secret(&dr, &password))
            .await
            .unwrap();
        store
            .apply_config_map("t1", &build_configmap(&dr))
            .await
            .unwrap();
        store
            .apply_service("t1", &build_service(&dr))
            .await
            .unwrap();
        store
            .apply_stateful_set("t1", &build_statefulset(&dr, 1, "1Gi"))
            .await
            .unwrap();
        store
            .apply_pdb("t1", &build_pdb(&dr, 2).unwrap())
            .await
            .unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        for (method, path) in calls.iter() {
            assert_eq!(method, "PATCH", "server-side apply is a PATCH");
            assert!(path.contains("/namespaces/t1/"), "{path}");
        }
    }

    #[tokio::test]
    async fn kube_store_reads_secret_password_and_ready_replicas() {
        let (client, _) = mock_client(true, None);
        let store = KubeStore::new(client);
        assert_eq!(
            store.get_secret_password("t1", "s").await.unwrap(),
            Some("hunter2".to_string())
        );
        assert_eq!(
            store
                .get_stateful_set_ready_replicas("t1", "ss")
                .await
                .unwrap(),
            Some(2)
        );
        let (client, _) = mock_client(false, None);
        let store = KubeStore::new(client);
        assert_eq!(store.get_secret_password("t1", "s").await.unwrap(), None);
        assert_eq!(
            store
                .get_stateful_set_ready_replicas("t1", "ss")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn kube_store_patches_status_subresource_only() {
        let (client, calls) = mock_client(true, None);
        let store = KubeStore::new(client);
        store
            .patch_status("nest", "events", &DataResourceStatus::default())
            .await
            .unwrap();
        store
            .set_finalizers("nest", "events", vec![FINALIZER_NAME.to_string()])
            .await
            .unwrap();
        let calls = calls.lock().unwrap();
        assert!(
            calls[0].1.ends_with("/dataresources/events/status"),
            "{}",
            calls[0].1
        );
        assert!(
            calls[1].1.ends_with("/dataresources/events"),
            "{}",
            calls[1].1
        );
        assert!(calls.iter().all(|(m, _)| m == "PATCH"), "never a PUT");
    }

    #[tokio::test]
    async fn kube_store_delete_tolerates_404_but_surfaces_other_errors() {
        let (client, calls) = mock_client(true, Some(404));
        let store = KubeStore::new(client);
        store.delete_secret("t1", "a").await.unwrap();
        store.delete_config_map("t1", "a").await.unwrap();
        store.delete_service("t1", "a").await.unwrap();
        store.delete_stateful_set("t1", "a").await.unwrap();
        store.delete_pdb("t1", "a").await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 5);

        let (client, _) = mock_client(true, Some(500));
        let store = KubeStore::new(client);
        assert!(store.delete_secret("t1", "a").await.is_err());
    }

    #[tokio::test]
    async fn production_reconcile_adds_finalizer_when_missing() {
        let (client, calls) = mock_client(true, None);
        let ctx = Arc::new(Context {
            client,
            gate: gate_on(),
        });
        let dr = Arc::new(with_namespace(sample_dr("events", "t1"), "t1"));
        let action = reconcile(dr, ctx).await.unwrap();
        assert_eq!(action, Action::await_change());
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "only the finalizer patch, no objects yet");
        assert_eq!(calls[0].0, "PATCH");
    }

    #[tokio::test]
    async fn production_reconcile_deleting_removes_five_objects_in_tenant_ns() {
        let (client, calls) = mock_client(true, None);
        let ctx = Arc::new(Context {
            client,
            gate: gate_on(),
        });
        let dr = Arc::new(with_deletion_timestamp(with_finalizer(with_namespace(
            sample_dr("events", "t1"),
            "t1",
        ))));
        let action = reconcile(dr, ctx).await.unwrap();
        assert_eq!(action, Action::await_change());
        let calls = calls.lock().unwrap();
        let deletes: Vec<&String> = calls
            .iter()
            .filter(|(m, _)| m == "DELETE")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(deletes.len(), 5, "{calls:?}");
        assert!(deletes.iter().all(|p| p.contains("/namespaces/t1/")));
        assert_eq!(calls.last().unwrap().0, "PATCH", "finalizer removed last");
    }

    #[tokio::test]
    async fn production_reconcile_applies_when_finalizer_present() {
        let (client, calls) = mock_client(false, None);
        let ctx = Arc::new(Context {
            client,
            gate: gate_on(),
        });
        let dr = Arc::new(with_finalizer(with_namespace(
            sample_dr("events", "t1"),
            "t1",
        )));
        reconcile(dr, ctx).await.unwrap();
        let calls = calls.lock().unwrap();
        assert!(calls
            .iter()
            .any(|(m, p)| m == "PATCH" && p.contains("/statefulsets/")));
        assert!(calls
            .iter()
            .any(|(m, p)| m == "PATCH" && p.ends_with("/status")));
    }
}

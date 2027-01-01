//! `DarkDrive` `PatchCephCluster` Server-Side Apply reconciler for Rook-Ceph
//! (`ceph.rook.io/v1` `CephCluster` + `CephBlockPool` CRUSH placement rules).
//! Replaces the unapplied placeholder in legacy `darkdrive_adopter.go:212-243`.

use std::sync::Arc;

use kube::api::{Api, DynamicObject, Patch, PatchParams};
use kube::core::{ApiResource, GroupVersionKind};
use kube::Client;
use nest_gating::{FlagProvider, TierProvider, FLAG_DISABLED_CODE, TIER_REQUIRED_CODE};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{Error, Result};
use crate::store::FIELD_MANAGER;

/// Rook-Ceph cluster namespace and default `CephCluster` resource name.
pub const ROOK_CEPH_NAMESPACE: &str = "rook-ceph";
/// Default Rook-Ceph `CephCluster` CR name.
pub const ROOK_CEPH_CLUSTER_NAME: &str = "rook-ceph";
/// Feature flag gating PQC 3-tier Ceph object/CRUSH placement.
pub const OBJECTS_PQC_FLAG: &str = "nest.objects-pqc";

/// Operational state of a discovered physical block device in `HardwareInventory`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceState {
    /// Unclaimed, adoptable drive.
    Dark,
    /// Currently mounted or active in an OSD — adoption is strictly forbidden.
    Active,
    /// OS / root system drive — adoption is strictly forbidden.
    System,
    /// Hardware failure detected.
    Failed,
    /// Operator rejected adoption.
    Rejected,
}

/// Physical drive media class controlling default Ceph CRUSH `deviceClass`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveMediaClass {
    /// High-density spinning HDD (`deviceClass: hdd-archive`).
    Rotational,
    /// Shared NVMe / SSD flash (`deviceClass: nvme-shared`).
    Flash,
}

/// Single block device entry inside a node's `HardwareInventory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSpec {
    /// Linux block device path (must match `^/dev/[a-zA-Z0-9/_-]+$`).
    pub name: String,
    /// Current device lifecycle state.
    pub state: DeviceState,
    /// Detected filesystem signature (`""`, `"blank"`, `"nest-previous"`, or `"foreign-fs:<fs>"`).
    #[serde(default)]
    pub signature: String,
    /// Drive physical media type.
    pub media_class: DriveMediaClass,
}

/// Node-level `HardwareInventory` snapshot validated prior to Ceph enrollment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareInventory {
    /// Kubernetes node name (must match `^[a-zA-Z0-9.-]+$`).
    pub node: String,
    /// Discovered physical block devices on `node`.
    pub devices: Vec<DeviceSpec>,
}

/// Desired enrollment specification for one `DarkDrive` CR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DarkDriveSpec {
    /// Target Kubernetes worker node name (`^[a-zA-Z0-9.-]+$`).
    pub node: String,
    /// Target block device path (`^/dev/[a-zA-Z0-9/_-]+$`).
    pub device: String,
    /// Filesystem signature recorded on the CR (`foreign-fs:*` requires `erase_confirmed = true`).
    #[serde(default)]
    pub signature: String,
    /// Explicit operator confirmation to wipe a `foreign-fs:*` device.
    #[serde(default)]
    pub erase_confirmed: bool,
    /// Optional Enterprise-only dedicated tenant short label (`deviceClass: ent-<tenant_short>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedicated_tenant: Option<String>,
    /// Optional Kubernetes namespace holding the `Tenant` CR when verifying Enterprise entitlement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_namespace: Option<String>,
    /// Optional canonical tenant UUID used for license-tier verification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_uuid: Option<String>,
    /// Optional Ceph pool name whose CRUSH `deviceClass` metadata should be reconciled alongside.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool_name: Option<String>,
}

/// Result returned by [`DarkDriveAdopter::patch_ceph_cluster`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchCephOutcome {
    /// Assigned Ceph CRUSH `deviceClass` (`hdd-archive`, `nvme-shared`, or `ent-<tenant_short>`).
    pub device_class: String,
    /// Target `CephCluster` name patched via Server-Side Apply.
    pub cluster_name: String,
    /// Optional `CephBlockPool` / RGW placement pool CR reconciled with the CRUSH rule.
    pub reconciled_pool: Option<String>,
}

/// Validates Kubernetes node name strictly against `^[a-zA-Z0-9.-]+$`.
pub fn validate_node_name(node: &str) -> Result<()> {
    if node.is_empty()
        || !node
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(Error::InvalidSpec(format!(
            "invalid node name {node:?}: must match ^[a-zA-Z0-9.-]+$"
        )));
    }
    Ok(())
}

/// Validates Linux block device path strictly against `^/dev/[a-zA-Z0-9/_-]+$`
/// while rejecting directory traversal (`..`) and whitespace.
pub fn validate_device_path(device: &str) -> Result<()> {
    let Some(suffix) = device.strip_prefix("/dev/") else {
        return Err(Error::InvalidSpec(format!(
            "invalid device path {device:?}: must match ^/dev/[a-zA-Z0-9/_-]+$"
        )));
    };
    if suffix.is_empty()
        || device.contains("..")
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-'))
    {
        return Err(Error::InvalidSpec(format!(
            "invalid device path {device:?}: must match ^/dev/[a-zA-Z0-9/_-]+$"
        )));
    }
    Ok(())
}

/// Validates an Enterprise dedicated tenant short label (`^[a-z0-9-]+$`, 1..=24 chars).
pub fn validate_tenant_short(short: &str) -> Result<()> {
    if short.is_empty()
        || short.len() > 24
        || !short
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(Error::InvalidSpec(format!(
            "invalid dedicatedTenant {short:?}: must be 1..=24 lowercase alphanumeric/hyphen chars"
        )));
    }
    Ok(())
}

/// Resolves the target Ceph CRUSH `deviceClass` (`ent-<tenant_short>`, `hdd-archive`,
/// or `nvme-shared`) after verifying safety against `inventory` and Enterprise gating.
pub fn resolve_device_class(
    spec: &DarkDriveSpec,
    inventory: &HardwareInventory,
    flags: Option<&Arc<dyn FlagProvider>>,
    tiers: Option<&Arc<dyn TierProvider>>,
) -> Result<String> {
    validate_node_name(&spec.node)?;
    validate_device_path(&spec.device)?;

    if inventory.node != spec.node {
        return Err(Error::InvalidSpec(format!(
            "HardwareInventory node {:?} does not match DarkDrive node {:?}",
            inventory.node, spec.node
        )));
    }

    let inv_dev = inventory
        .devices
        .iter()
        .find(|d| d.name == spec.device)
        .ok_or_else(|| {
            Error::InvalidSpec(format!(
                "device {:?} not found in HardwareInventory for node {:?}",
                spec.device, spec.node
            ))
        })?;

    match inv_dev.state {
        DeviceState::Dark => {}
        DeviceState::Active => {
            return Err(Error::InvalidSpec(format!(
                "device {:?} on node {:?} is Active and cannot be adopted",
                spec.device, spec.node
            )));
        }
        other => {
            return Err(Error::InvalidSpec(format!(
                "device {:?} on node {:?} is in unsafe state {other:?}",
                spec.device, spec.node
            )));
        }
    }

    if inv_dev.signature.starts_with("foreign-fs:") && !spec.erase_confirmed {
        return Err(Error::InvalidSpec(format!(
            "device {:?} carries foreign filesystem ({}); eraseConfirmed=true required",
            spec.device, inv_dev.signature
        )));
    }
    if spec.signature.starts_with("foreign-fs:") && !spec.erase_confirmed {
        return Err(Error::InvalidSpec(format!(
            "DarkDrive spec reports foreign filesystem ({}); eraseConfirmed=true required",
            spec.signature
        )));
    }

    if let Some(ref tenant_short) = spec.dedicated_tenant {
        validate_tenant_short(tenant_short)?;
        enforce_enterprise_crush_gate(spec, flags, tiers)?;
        return Ok(format!("ent-{tenant_short}"));
    }

    match inv_dev.media_class {
        DriveMediaClass::Rotational => Ok("hdd-archive".to_string()),
        DriveMediaClass::Flash => Ok("nvme-shared".to_string()),
    }
}

fn enforce_enterprise_crush_gate(
    spec: &DarkDriveSpec,
    flags: Option<&Arc<dyn FlagProvider>>,
    tiers: Option<&Arc<dyn TierProvider>>,
) -> Result<()> {
    let tenant_id = spec
        .tenant_uuid
        .as_deref()
        .or(spec.dedicated_tenant.as_deref())
        .unwrap_or("unknown");
    let namespace = spec.tenant_namespace.as_deref().unwrap_or("default");

    if let Some(fp) = flags {
        let enabled = fp
            .flag_enabled(OBJECTS_PQC_FLAG, tenant_id)
            .unwrap_or(false);
        if !enabled {
            return Err(Error::InvalidSpec(format!(
                "Gated=False ({FLAG_DISABLED_CODE}): Tier-3 CRUSH pinning requires flag {OBJECTS_PQC_FLAG}"
            )));
        }
    }
    if let Some(tp) = tiers {
        let tier = tp.tier(namespace, tenant_id).map_err(|e| {
            Error::InvalidSpec(format!(
                "Gated=False ({TIER_REQUIRED_CODE}): unable to verify Enterprise tier ({e})"
            ))
        })?;
        if !tier.eq_ignore_ascii_case("enterprise") {
            return Err(Error::InvalidSpec(format!(
                "Gated=False ({TIER_REQUIRED_CODE}): HTTP 402 — Tier-3 dedicated CRUSH pinning requires Enterprise tier (got {tier:?})"
            )));
        }
    }
    Ok(())
}

/// Applies real `kube::api::Patch::Apply` Server-Side Apply patches to `ceph.rook.io/v1`
/// `CephCluster` and pool CRUSH metadata under `fieldManager = "nest-svc-storage"`.
pub struct DarkDriveAdopter {
    client: Client,
    namespace: String,
    cluster_name: String,
    flags: Option<Arc<dyn FlagProvider>>,
    tiers: Option<Arc<dyn TierProvider>>,
}

impl DarkDriveAdopter {
    /// Creates a [`DarkDriveAdopter`] targeting `rook-ceph/rook-ceph`.
    #[must_use]
    pub fn new(client: Client) -> Self {
        Self {
            client,
            namespace: ROOK_CEPH_NAMESPACE.to_string(),
            cluster_name: ROOK_CEPH_CLUSTER_NAME.to_string(),
            flags: None,
            tiers: None,
        }
    }

    /// Attaches `nest-gating` providers to enforce Enterprise entitlement for Tier-3 CRUSH pinning.
    #[must_use]
    pub fn with_gating(
        mut self,
        flags: Arc<dyn FlagProvider>,
        tiers: Arc<dyn TierProvider>,
    ) -> Self {
        self.flags = Some(flags);
        self.tiers = Some(tiers);
        self
    }

    /// Validates `spec` against `inventory`, assigns `deviceClass`, applies an SSA
    /// `Patch::Apply` to `ceph.rook.io/v1` `CephCluster`, and reconciles pool CRUSH
    /// rule metadata when `spec.pool_name` is set.
    pub async fn patch_ceph_cluster(
        &self,
        spec: &DarkDriveSpec,
        inventory: &HardwareInventory,
    ) -> Result<PatchCephOutcome> {
        let device_class =
            resolve_device_class(spec, inventory, self.flags.as_ref(), self.tiers.as_ref())?;

        let cluster_ar =
            ApiResource::from_gvk(&GroupVersionKind::gvk("ceph.rook.io", "v1", "CephCluster"));
        let cluster_api: Api<DynamicObject> =
            Api::namespaced_with(self.client.clone(), &self.namespace, &cluster_ar);

        let cluster_patch = json!({
            "apiVersion": "ceph.rook.io/v1",
            "kind": "CephCluster",
            "metadata": {
                "name": self.cluster_name,
                "namespace": self.namespace,
            },
            "spec": {
                "storage": {
                    "nodes": [{
                        "name": spec.node,
                        "devices": [{
                            "name": spec.device,
                            "config": {
                                "allowInUse": "true",
                                "osdsPerDevice": "1",
                                "deviceClass": device_class,
                            }
                        }]
                    }]
                }
            }
        });

        let pp = PatchParams::apply(FIELD_MANAGER);
        cluster_api
            .patch(&self.cluster_name, &pp, &Patch::Apply(&cluster_patch))
            .await?;

        tracing::info!(
            node = %spec.node,
            device = %spec.device,
            device_class = %device_class,
            cluster = %self.cluster_name,
            field_manager = FIELD_MANAGER,
            "applied CephCluster SSA patch for DarkDrive adoption"
        );

        let mut reconciled_pool = None;
        if let Some(ref pool_name) = spec.pool_name {
            let pool_ar = ApiResource::from_gvk(&GroupVersionKind::gvk(
                "ceph.rook.io",
                "v1",
                "CephBlockPool",
            ));
            let pool_api: Api<DynamicObject> =
                Api::namespaced_with(self.client.clone(), &self.namespace, &pool_ar);

            let pool_patch = json!({
                "apiVersion": "ceph.rook.io/v1",
                "kind": "CephBlockPool",
                "metadata": {
                    "name": pool_name,
                    "namespace": self.namespace,
                    "labels": {
                        "nest.penguintech.io/crush-device-class": device_class,
                    }
                },
                "spec": {
                    "failureDomain": "host",
                    "deviceClass": device_class,
                    "replicated": {
                        "size": 3,
                        "requireSafeReplicaSize": true
                    }
                }
            });
            pool_api
                .patch(pool_name, &pp, &Patch::Apply(&pool_patch))
                .await?;
            reconciled_pool = Some(pool_name.clone());
        }

        Ok(PatchCephOutcome {
            device_class,
            cluster_name: self.cluster_name.clone(),
            reconciled_pool,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use http::{Method, Request, Response, StatusCode};
    use kube::client::Body;
    use tower::service_fn;

    struct StaticFlag(bool);
    impl FlagProvider for StaticFlag {
        fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
            Ok(self.0)
        }
    }

    struct StaticTier(&'static str);
    impl TierProvider for StaticTier {
        fn tier(&self, _namespace: &str, _tenant: &str) -> anyhow::Result<String> {
            Ok(self.0.to_string())
        }
    }

    #[derive(Debug, Clone)]
    struct CapturedPatch {
        method: Method,
        uri: String,
        body: serde_json::Value,
    }

    fn mock_kube_client() -> (Client, Arc<Mutex<Vec<CapturedPatch>>>) {
        let recorded = Arc::new(Mutex::new(Vec::<CapturedPatch>::new()));
        let rec_clone = Arc::clone(&recorded);

        let svc = service_fn(move |req: Request<Body>| {
            let rec = Arc::clone(&rec_clone);
            async move {
                let method = req.method().clone();
                let uri = req.uri().to_string();
                let bytes = req
                    .into_body()
                    .collect_bytes()
                    .await
                    .expect("collect mock body");
                let body: serde_json::Value =
                    serde_json::from_slice(&bytes).expect("json patch body");
                rec.lock().expect("lock").push(CapturedPatch {
                    method,
                    uri,
                    body: body.clone(),
                });
                let resp_bytes = serde_json::to_vec(&body).expect("serialize resp");
                let resp = Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "application/json")
                    .body(Body::from(resp_bytes))
                    .expect("response");
                Ok::<_, std::convert::Infallible>(resp)
            }
        });
        let client = Client::new(svc, ROOK_CEPH_NAMESPACE);
        (client, recorded)
    }

    fn sample_inventory(
        state: DeviceState,
        signature: &str,
        media: DriveMediaClass,
    ) -> HardwareInventory {
        HardwareInventory {
            node: "k8s-worker-01.dal2".into(),
            devices: vec![DeviceSpec {
                name: "/dev/nvme1n1".into(),
                state,
                signature: signature.into(),
                media_class: media,
            }],
        }
    }

    #[tokio::test]
    async fn patch_ceph_cluster_emits_ssa_for_hdd_nvme_and_enterprise_crush() {
        let (client, recorded) = mock_kube_client();
        let adopter = DarkDriveAdopter::new(client).with_gating(
            Arc::new(StaticFlag(true)),
            Arc::new(StaticTier("enterprise")),
        );

        // 1. Enterprise dedicated drive -> ent-acme + CephBlockPool reconciliation.
        let spec = DarkDriveSpec {
            node: "k8s-worker-01.dal2".into(),
            device: "/dev/nvme1n1".into(),
            signature: "blank".into(),
            erase_confirmed: false,
            dedicated_tenant: Some("acme".into()),
            tenant_namespace: Some("tenant-acme".into()),
            tenant_uuid: Some("0193f8a2-7c11-7000-8000-4a91c0ffee01".into()),
            pool_name: Some("nest-ent-acme-pool".into()),
        };
        let inv = sample_inventory(DeviceState::Dark, "blank", DriveMediaClass::Flash);
        let out = adopter
            .patch_ceph_cluster(&spec, &inv)
            .await
            .expect("SSA patch succeeds");
        assert_eq!(out.device_class, "ent-acme");
        assert_eq!(out.reconciled_pool.as_deref(), Some("nest-ent-acme-pool"));

        let calls = recorded.lock().expect("lock").clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].method, Method::PATCH);
        assert!(calls[0]
            .uri
            .contains("/apis/ceph.rook.io/v1/namespaces/rook-ceph/cephclusters/rook-ceph"));
        assert!(calls[0].uri.contains("fieldManager=nest-svc-storage"));
        assert_eq!(
            calls[0].body["spec"]["storage"]["nodes"][0]["devices"][0]["config"]["deviceClass"],
            "ent-acme"
        );
        assert!(calls[1].uri.contains(
            "/apis/ceph.rook.io/v1/namespaces/rook-ceph/cephblockpools/nest-ent-acme-pool"
        ));
        assert_eq!(calls[1].body["spec"]["deviceClass"], "ent-acme");

        // 2. Shared rotational HDD -> hdd-archive.
        let hdd_spec = DarkDriveSpec {
            node: "k8s-worker-01.dal2".into(),
            device: "/dev/nvme1n1".into(),
            signature: "blank".into(),
            erase_confirmed: false,
            dedicated_tenant: None,
            tenant_namespace: None,
            tenant_uuid: None,
            pool_name: None,
        };
        let hdd_inv = sample_inventory(DeviceState::Dark, "blank", DriveMediaClass::Rotational);
        let hdd_out = adopter
            .patch_ceph_cluster(&hdd_spec, &hdd_inv)
            .await
            .expect("hdd patch");
        assert_eq!(hdd_out.device_class, "hdd-archive");

        // 3. Shared flash -> nvme-shared.
        let flash_inv = sample_inventory(DeviceState::Dark, "blank", DriveMediaClass::Flash);
        let flash_out = adopter
            .patch_ceph_cluster(&hdd_spec, &flash_inv)
            .await
            .expect("flash patch");
        assert_eq!(flash_out.device_class, "nvme-shared");
    }

    #[tokio::test]
    async fn rejects_active_devices_unconfirmed_foreign_fs_bad_regex_and_free_tier_crush() {
        let (client, recorded) = mock_kube_client();
        let free_adopter = DarkDriveAdopter::new(client)
            .with_gating(Arc::new(StaticFlag(true)), Arc::new(StaticTier("free")));

        let base = DarkDriveSpec {
            node: "k8s-worker-01.dal2".into(),
            device: "/dev/nvme1n1".into(),
            signature: "blank".into(),
            erase_confirmed: false,
            dedicated_tenant: None,
            tenant_namespace: None,
            tenant_uuid: None,
            pool_name: None,
        };

        // Active device rejected.
        let active_inv = sample_inventory(DeviceState::Active, "blank", DriveMediaClass::Flash);
        assert!(free_adopter
            .patch_ceph_cluster(&base, &active_inv)
            .await
            .is_err());

        // foreign-fs without eraseConfirmed rejected.
        let foreign_inv = sample_inventory(
            DeviceState::Dark,
            "foreign-fs:ext4",
            DriveMediaClass::Rotational,
        );
        assert!(free_adopter
            .patch_ceph_cluster(&base, &foreign_inv)
            .await
            .is_err());

        // Invalid node / device path rejected.
        let mut bad_node = base.clone();
        bad_node.node = "node;rm -rf /".into();
        assert!(free_adopter
            .patch_ceph_cluster(
                &bad_node,
                &sample_inventory(DeviceState::Dark, "", DriveMediaClass::Flash)
            )
            .await
            .is_err());
        let mut bad_dev = base.clone();
        bad_dev.device = "/dev/../etc/passwd".into();
        assert!(free_adopter
            .patch_ceph_cluster(
                &bad_dev,
                &sample_inventory(DeviceState::Dark, "", DriveMediaClass::Flash)
            )
            .await
            .is_err());

        // Free tenant requesting Tier-3 CRUSH pinning fails with Gated=False / 402.
        let mut ent_req = base;
        ent_req.dedicated_tenant = Some("freebie".into());
        let err = free_adopter
            .patch_ceph_cluster(
                &ent_req,
                &sample_inventory(DeviceState::Dark, "", DriveMediaClass::Flash),
            )
            .await
            .expect_err("free tenant must be denied Tier-3 CRUSH pinning");
        let msg = err.to_string();
        assert!(
            msg.contains("Gated=False") && msg.contains("402"),
            "got: {msg}"
        );

        // Zero K8s patches were emitted for any rejected call!
        assert!(recorded.lock().expect("lock").is_empty());
    }
}

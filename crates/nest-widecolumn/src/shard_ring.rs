//! Consistent-hash virtual shard ring (`64` shards: `nest-widecolumn-shard-00..63`)
//! backed by Kubernetes `coordination.k8s.io/v1` `Lease` renewals
//! (`leaseDurationSeconds: 10`, `renewDeadlineSeconds: 6`).

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{MicroTime, ObjectMeta};
use k8s_openapi::jiff::Timestamp;
use kube::api::{Api, ListParams, Patch, PatchParams, PostParams};
use parking_lot::RwLock;
use tracing::{debug, info, warn};
use twox_hash::XxHash3_64;

use crate::error::{Result, WideColumnError};

/// Default number of virtual shards across the `nest-widecolumn` consistent-hash ring.
pub const DEFAULT_VIRTUAL_SHARDS: u16 = 64;
/// Default Kubernetes `Lease` duration in seconds (`leaseDurationSeconds`).
pub const DEFAULT_LEASE_DURATION_SECS: i32 = 10;
/// Default Kubernetes `Lease` renewal deadline in seconds (`renewDeadlineSeconds`).
pub const DEFAULT_RENEW_DEADLINE_SECS: u64 = 6;
/// Annotation storing the owning pod's internal Tonic gRPC endpoint (`http://<pod-ip>:50051`).
pub const SHARD_ENDPOINT_ANNOTATION: &str = "nest.penguintech.io/shard-endpoint";

/// Numeric internal tenant surrogate primary key (`critical-rules.md` Entity Identity & Typing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TenantPk(pub u64);

/// Formats the canonical Kubernetes `Lease` name (`nest-widecolumn-shard-00..63`).
#[must_use]
pub fn shard_lease_name(shard_id: u16) -> String {
    format!("nest-widecolumn-shard-{shard_id:02}")
}

/// Deterministically maps `(TenantPk, partition_key_bytes)` onto `[0, shard_count)`
/// via `xxh3_64` (`twox-hash`, MIT) so partitions distribute uniformly across shards.
#[must_use]
pub fn hash_partition_to_shard(
    tenant_pk: TenantPk,
    partition_key_bytes: &[u8],
    shard_count: u16,
) -> u16 {
    let count = u64::from(shard_count.max(1));
    let mut buf = Vec::with_capacity(8 + partition_key_bytes.len());
    buf.extend_from_slice(&tenant_pk.0.to_be_bytes());
    buf.extend_from_slice(partition_key_bytes);
    let h = XxHash3_64::oneshot(&buf);
    (h % count) as u16
}

/// Configuration for [`LeaseShardRing`].
#[derive(Debug, Clone)]
pub struct LeaseRingConfig {
    /// Kubernetes namespace holding `nest-widecolumn-shard-*` Leases.
    pub namespace: String,
    /// Unique pod identity (e.g. `POD_NAME`) recorded in `Lease.spec.holderIdentity`.
    pub pod_identity: String,
    /// Internal Tonic gRPC forwarding endpoint for this pod (e.g. `http://10.42.0.18:50051`).
    pub pod_endpoint: String,
    /// Total virtual shard count (default `64`).
    pub shard_count: u16,
    /// Lease duration in seconds (`leaseDurationSeconds`, default `10`).
    pub lease_duration_secs: i32,
    /// Renewal deadline in seconds (`renewDeadlineSeconds`, default `6`).
    pub renew_deadline_secs: u64,
}

impl LeaseRingConfig {
    /// Creates a config with standard Nest defaults (`64` shards, `10s` lease, `6s` renew).
    #[must_use]
    pub fn new(
        namespace: impl Into<String>,
        pod_identity: impl Into<String>,
        pod_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            pod_identity: pod_identity.into(),
            pod_endpoint: pod_endpoint.into(),
            shard_count: DEFAULT_VIRTUAL_SHARDS,
            lease_duration_secs: DEFAULT_LEASE_DURATION_SECS,
            renew_deadline_secs: DEFAULT_RENEW_DEADLINE_SECS,
        }
    }
}

/// Snapshot of a shard Lease's ownership state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRecord {
    /// Virtual shard ID (`0..64`).
    pub shard_id: u16,
    /// Pod identity currently holding the Lease.
    pub holder_identity: String,
    /// Internal Tonic gRPC endpoint of the holding pod.
    pub holder_endpoint: String,
    /// Number of leadership transitions observed on this Lease.
    pub lease_transitions: i32,
    /// Unix epoch milliseconds when this Lease was last renewed.
    pub renew_time_unix_ms: i64,
    /// Configured `leaseDurationSeconds`.
    pub lease_duration_secs: i32,
}

impl LeaseRecord {
    /// Returns `true` when the Lease has expired relative to `now_unix_ms`.
    #[must_use]
    pub fn is_expired(&self, now_unix_ms: i64) -> bool {
        let ttl_ms = i64::from(self.lease_duration_secs.max(1)).saturating_mul(1000);
        now_unix_ms.saturating_sub(self.renew_time_unix_ms) >= ttl_ms
    }
}

/// Routing resolution for a `(TenantPk, PartitionKey)` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShardRoute {
    /// Current pod holds an active Lease for `shard_id`; execute locally.
    Local {
        /// Virtual shard ID.
        shard_id: u16,
    },
    /// A peer pod holds the active Lease for `shard_id`; forward over internal Tonic gRPC
    /// or return a [`WideColumnError::ShardMoved`] hint to `nest-db-proxy`.
    Peer {
        /// Virtual shard ID.
        shard_id: u16,
        /// Owning peer pod identity.
        owner_identity: String,
        /// Owning peer internal Tonic gRPC endpoint.
        owner_endpoint: String,
    },
}

/// Abstraction over Kubernetes `coordination.k8s.io/v1` `Lease` storage so unit tests
/// can exercise acquisition, renewal, expiration, and failover deterministically.
#[async_trait]
pub trait LeaseStore: Send + Sync {
    /// Fetches the current Lease record for `shard_id`, if present.
    async fn get_lease(&self, shard_id: u16) -> Result<Option<LeaseRecord>>;

    /// Atomically acquires an unowned/expired Lease or renews an owned Lease for `identity`.
    /// Returns `Ok(Some(record))` if `identity` now owns the Lease, or `Ok(None)` if
    /// another active holder owns it.
    async fn try_acquire_or_renew(
        &self,
        shard_id: u16,
        identity: &str,
        endpoint: &str,
        duration_secs: i32,
        now_unix_ms: i64,
    ) -> Result<Option<LeaseRecord>>;

    /// Releases a Lease currently held by `identity` (no-op if held by someone else).
    async fn release(&self, shard_id: u16, identity: &str) -> Result<()>;

    /// Lists all existing shard Leases in the ring namespace.
    async fn list_leases(&self) -> Result<Vec<LeaseRecord>>;
}

/// Production [`LeaseStore`] backed by `kube::Api<Lease>` (`coordination.k8s.io/v1`).
pub struct KubeLeaseStore {
    api: Api<Lease>,
}

impl KubeLeaseStore {
    /// Constructs a [`KubeLeaseStore`] targeting `namespace` using `client`.
    #[must_use]
    pub fn new(client: kube::Client, namespace: &str) -> Self {
        Self {
            api: Api::namespaced(client, namespace),
        }
    }

    fn lease_to_record(shard_id: u16, lease: &Lease) -> Option<LeaseRecord> {
        let spec = lease.spec.as_ref()?;
        let holder_identity = spec.holder_identity.clone()?;
        if holder_identity.is_empty() {
            return None;
        }
        let holder_endpoint = lease
            .metadata
            .annotations
            .as_ref()
            .and_then(|a| a.get(SHARD_ENDPOINT_ANNOTATION))
            .cloned()
            .unwrap_or_default();
        let renew_time_unix_ms = spec
            .renew_time
            .as_ref()
            .map(|t| t.0.as_millisecond())
            .unwrap_or(0);
        Some(LeaseRecord {
            shard_id,
            holder_identity,
            holder_endpoint,
            lease_transitions: spec.lease_transitions.unwrap_or(0),
            renew_time_unix_ms,
            lease_duration_secs: spec
                .lease_duration_seconds
                .unwrap_or(DEFAULT_LEASE_DURATION_SECS),
        })
    }

    fn build_lease_object(
        shard_id: u16,
        identity: &str,
        endpoint: &str,
        duration_secs: i32,
        transitions: i32,
        now_unix_ms: i64,
    ) -> Lease {
        let ts = Timestamp::from_millisecond(now_unix_ms).unwrap_or(Timestamp::UNIX_EPOCH);
        let mut annotations = std::collections::BTreeMap::new();
        annotations.insert(SHARD_ENDPOINT_ANNOTATION.to_string(), endpoint.to_string());
        Lease {
            metadata: ObjectMeta {
                name: Some(shard_lease_name(shard_id)),
                annotations: Some(annotations),
                ..Default::default()
            },
            spec: Some(LeaseSpec {
                holder_identity: Some(identity.to_string()),
                lease_duration_seconds: Some(duration_secs),
                lease_transitions: Some(transitions),
                renew_time: Some(MicroTime(ts)),
                acquire_time: Some(MicroTime(ts)),
                ..Default::default()
            }),
        }
    }
}

#[async_trait]
impl LeaseStore for KubeLeaseStore {
    async fn get_lease(&self, shard_id: u16) -> Result<Option<LeaseRecord>> {
        let name = shard_lease_name(shard_id);
        match self.api.get_opt(&name).await {
            Ok(Some(lease)) => Ok(Self::lease_to_record(shard_id, &lease)),
            Ok(None) => Ok(None),
            Err(e) => Err(WideColumnError::Storage {
                detail: format!("get k8s Lease {name}: {e}"),
            }),
        }
    }

    async fn try_acquire_or_renew(
        &self,
        shard_id: u16,
        identity: &str,
        endpoint: &str,
        duration_secs: i32,
        now_unix_ms: i64,
    ) -> Result<Option<LeaseRecord>> {
        let name = shard_lease_name(shard_id);
        let existing = self
            .api
            .get_opt(&name)
            .await
            .map_err(|e| WideColumnError::Storage {
                detail: format!("get k8s Lease {name}: {e}"),
            })?;

        match existing {
            None => {
                let lease = Self::build_lease_object(
                    shard_id,
                    identity,
                    endpoint,
                    duration_secs,
                    1,
                    now_unix_ms,
                );
                let created = self
                    .api
                    .create(&PostParams::default(), &lease)
                    .await
                    .map_err(|e| WideColumnError::Storage {
                        detail: format!("create k8s Lease {name}: {e}"),
                    })?;
                Ok(Self::lease_to_record(shard_id, &created))
            }
            Some(cur) => {
                let rec = Self::lease_to_record(shard_id, &cur);
                if let Some(ref active) = rec {
                    if active.holder_identity != identity && !active.is_expired(now_unix_ms) {
                        return Ok(None);
                    }
                }
                let transitions = match rec {
                    Some(ref r) if r.holder_identity == identity => r.lease_transitions,
                    Some(ref r) => r.lease_transitions.saturating_add(1),
                    None => 1,
                };
                let mut updated = Self::build_lease_object(
                    shard_id,
                    identity,
                    endpoint,
                    duration_secs,
                    transitions,
                    now_unix_ms,
                );
                updated.metadata.resource_version = cur.metadata.resource_version;
                let patched = self
                    .api
                    .patch(
                        &name,
                        &PatchParams::apply("nest-widecolumn").force(),
                        &Patch::Apply(&updated),
                    )
                    .await
                    .map_err(|e| WideColumnError::Storage {
                        detail: format!("patch k8s Lease {name}: {e}"),
                    })?;
                Ok(Self::lease_to_record(shard_id, &patched))
            }
        }
    }

    async fn release(&self, shard_id: u16, identity: &str) -> Result<()> {
        let name = shard_lease_name(shard_id);
        let Some(cur) = self
            .api
            .get_opt(&name)
            .await
            .map_err(|e| WideColumnError::Storage {
                detail: format!("get k8s Lease {name}: {e}"),
            })?
        else {
            return Ok(());
        };
        if let Some(rec) = Self::lease_to_record(shard_id, &cur) {
            if rec.holder_identity != identity {
                return Ok(());
            }
        }
        let mut cleared = cur;
        if let Some(spec) = cleared.spec.as_mut() {
            spec.holder_identity = Some(String::new());
        }
        let _ = self
            .api
            .patch(
                &name,
                &PatchParams::apply("nest-widecolumn").force(),
                &Patch::Apply(&cleared),
            )
            .await
            .map_err(|e| WideColumnError::Storage {
                detail: format!("release k8s Lease {name}: {e}"),
            })?;
        Ok(())
    }

    async fn list_leases(&self) -> Result<Vec<LeaseRecord>> {
        let list =
            self.api
                .list(&ListParams::default())
                .await
                .map_err(|e| WideColumnError::Storage {
                    detail: format!("list k8s Leases: {e}"),
                })?;
        let mut out = Vec::new();
        for lease in list.items {
            if let Some(name) = lease.metadata.name.as_deref() {
                if let Some(suffix) = name.strip_prefix("nest-widecolumn-shard-") {
                    if let Ok(shard_id) = suffix.parse::<u16>() {
                        if let Some(rec) = Self::lease_to_record(shard_id, &lease) {
                            out.push(rec);
                        }
                    }
                }
            }
        }
        Ok(out)
    }
}

/// Thread-safe in-memory [`LeaseStore`] for deterministic unit & failover testing.
#[derive(Default)]
pub struct InMemoryLeaseStore {
    leases: RwLock<HashMap<u16, LeaseRecord>>,
}

impl InMemoryLeaseStore {
    /// Creates an empty in-memory Lease store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl LeaseStore for InMemoryLeaseStore {
    async fn get_lease(&self, shard_id: u16) -> Result<Option<LeaseRecord>> {
        Ok(self.leases.read().get(&shard_id).cloned())
    }

    async fn try_acquire_or_renew(
        &self,
        shard_id: u16,
        identity: &str,
        endpoint: &str,
        duration_secs: i32,
        now_unix_ms: i64,
    ) -> Result<Option<LeaseRecord>> {
        let mut map = self.leases.write();
        if let Some(existing) = map.get(&shard_id) {
            if existing.holder_identity != identity && !existing.is_expired(now_unix_ms) {
                return Ok(None);
            }
            let transitions = if existing.holder_identity == identity {
                existing.lease_transitions
            } else {
                existing.lease_transitions.saturating_add(1)
            };
            let rec = LeaseRecord {
                shard_id,
                holder_identity: identity.to_string(),
                holder_endpoint: endpoint.to_string(),
                lease_transitions: transitions,
                renew_time_unix_ms: now_unix_ms,
                lease_duration_secs: duration_secs,
            };
            map.insert(shard_id, rec.clone());
            return Ok(Some(rec));
        }
        let rec = LeaseRecord {
            shard_id,
            holder_identity: identity.to_string(),
            holder_endpoint: endpoint.to_string(),
            lease_transitions: 1,
            renew_time_unix_ms: now_unix_ms,
            lease_duration_secs: duration_secs,
        };
        map.insert(shard_id, rec.clone());
        Ok(Some(rec))
    }

    async fn release(&self, shard_id: u16, identity: &str) -> Result<()> {
        let mut map = self.leases.write();
        if let Some(existing) = map.get(&shard_id) {
            if existing.holder_identity == identity {
                map.remove(&shard_id);
            }
        }
        Ok(())
    }

    async fn list_leases(&self) -> Result<Vec<LeaseRecord>> {
        Ok(self.leases.read().values().cloned().collect())
    }
}

/// Consistent-hash shard ring managing `coordination.k8s.io/v1` Lease ownership
/// and peer routing hints for `nest-widecolumn` worker pods.
pub struct LeaseShardRing {
    config: LeaseRingConfig,
    store: Arc<dyn LeaseStore>,
    owned: RwLock<BTreeSet<u16>>,
    peer_cache: RwLock<HashMap<u16, LeaseRecord>>,
}

impl LeaseShardRing {
    /// Creates a new [`LeaseShardRing`] backed by `store`.
    #[must_use]
    pub fn new(config: LeaseRingConfig, store: Arc<dyn LeaseStore>) -> Self {
        Self {
            config,
            store,
            owned: RwLock::new(BTreeSet::new()),
            peer_cache: RwLock::new(HashMap::new()),
        }
    }

    /// Returns this ring's configuration.
    #[must_use]
    pub const fn config(&self) -> &LeaseRingConfig {
        &self.config
    }

    /// Hashes `(tenant_pk, partition_key_bytes)` onto a virtual shard ID in `0..shard_count`.
    #[must_use]
    pub fn shard_for(&self, tenant_pk: TenantPk, partition_key_bytes: &[u8]) -> u16 {
        hash_partition_to_shard(tenant_pk, partition_key_bytes, self.config.shard_count)
    }

    /// Returns the sorted list of virtual shard IDs currently owned by this pod.
    #[must_use]
    pub fn owned_shards(&self) -> Vec<u16> {
        self.owned.read().iter().copied().collect()
    }

    /// Attempts to claim ownership of `shard_id` at `now_unix_ms`.
    pub async fn try_claim_shard_at(&self, shard_id: u16, now_unix_ms: i64) -> Result<bool> {
        if shard_id >= self.config.shard_count {
            return Err(WideColumnError::Validation {
                message: format!(
                    "shard_id {shard_id} out of range (shard_count={})",
                    self.config.shard_count
                ),
            });
        }
        let acquired = self
            .store
            .try_acquire_or_renew(
                shard_id,
                &self.config.pod_identity,
                &self.config.pod_endpoint,
                self.config.lease_duration_secs,
                now_unix_ms,
            )
            .await?;

        if let Some(rec) = acquired {
            self.owned.write().insert(shard_id);
            self.peer_cache.write().insert(shard_id, rec);
            info!(
                shard_id,
                pod = %self.config.pod_identity,
                "acquired wide-column shard Lease"
            );
            Ok(true)
        } else {
            self.owned.write().remove(&shard_id);
            Ok(false)
        }
    }

    /// Attempts to claim ownership of `shard_id` using the current wall clock.
    pub async fn try_claim_shard(&self, shard_id: u16) -> Result<bool> {
        self.try_claim_shard_at(shard_id, current_unix_ms()).await
    }

    /// Renews every Lease currently owned by this pod; returns the list of shard IDs
    /// whose Leases were lost (so callers can close fenced `SlateDB` instances immediately).
    pub async fn renew_owned_at(&self, now_unix_ms: i64) -> Result<Vec<u16>> {
        let snapshot: Vec<u16> = self.owned.read().iter().copied().collect();
        let mut lost = Vec::new();
        for shard_id in snapshot {
            let renewed = self
                .store
                .try_acquire_or_renew(
                    shard_id,
                    &self.config.pod_identity,
                    &self.config.pod_endpoint,
                    self.config.lease_duration_secs,
                    now_unix_ms,
                )
                .await?;
            match renewed {
                Some(rec) => {
                    self.peer_cache.write().insert(shard_id, rec);
                    debug!(shard_id, pod = %self.config.pod_identity, "renewed shard Lease");
                }
                None => {
                    self.owned.write().remove(&shard_id);
                    warn!(shard_id, pod = %self.config.pod_identity, "lost shard Lease on renew");
                    lost.push(shard_id);
                }
            }
        }
        Ok(lost)
    }

    /// Renews all owned Leases using the current wall clock.
    pub async fn renew_owned(&self) -> Result<Vec<u16>> {
        self.renew_owned_at(current_unix_ms()).await
    }

    /// Releases a single owned shard Lease cleanly during shutdown or scale-down.
    pub async fn release_shard(&self, shard_id: u16) -> Result<()> {
        self.owned.write().remove(&shard_id);
        self.peer_cache.write().remove(&shard_id);
        self.store
            .release(shard_id, &self.config.pod_identity)
            .await
    }

    /// Refreshes the local peer routing table from the Lease store.
    pub async fn refresh_ring(&self) -> Result<usize> {
        let records = self.store.list_leases().await?;
        let count = records.len();
        let mut cache = self.peer_cache.write();
        cache.clear();
        for rec in records {
            cache.insert(rec.shard_id, rec);
        }
        Ok(count)
    }

    /// Resolves whether `(tenant_pk, partition_key_bytes)` should execute locally or
    /// be forwarded to a peer Lease holder.
    pub async fn route_partition_at(
        &self,
        tenant_pk: TenantPk,
        partition_key_bytes: &[u8],
        now_unix_ms: i64,
    ) -> Result<ShardRoute> {
        let shard_id = self.shard_for(tenant_pk, partition_key_bytes);
        if self.owned.read().contains(&shard_id) {
            return Ok(ShardRoute::Local { shard_id });
        }
        // Check cache first, then consult LeaseStore on miss or expiry.
        let cached = self.peer_cache.read().get(&shard_id).cloned();
        let record = match cached {
            Some(ref r) if !r.is_expired(now_unix_ms) => Some(r.clone()),
            _ => {
                let fresh = self.store.get_lease(shard_id).await?;
                if let Some(ref r) = fresh {
                    self.peer_cache.write().insert(shard_id, r.clone());
                }
                fresh
            }
        };
        match record {
            Some(r)
                if r.holder_identity == self.config.pod_identity && !r.is_expired(now_unix_ms) =>
            {
                self.owned.write().insert(shard_id);
                Ok(ShardRoute::Local { shard_id })
            }
            Some(r) if !r.is_expired(now_unix_ms) => Ok(ShardRoute::Peer {
                shard_id,
                owner_identity: r.holder_identity,
                owner_endpoint: r.holder_endpoint,
            }),
            _ => Err(WideColumnError::Storage {
                detail: format!("shard {shard_id} has no active Lease holder"),
            }),
        }
    }

    /// Resolves routing using the current wall clock.
    pub async fn route_partition(
        &self,
        tenant_pk: TenantPk,
        partition_key_bytes: &[u8],
    ) -> Result<ShardRoute> {
        self.route_partition_at(tenant_pk, partition_key_bytes, current_unix_ms())
            .await
    }

    /// Ensures this pod owns the shard for `(tenant_pk, partition_key_bytes)`,
    /// returning `Ok(shard_id)` when local or `Err(WideColumnError::ShardMoved)` with
    /// the peer forwarding endpoint when owned by another pod.
    pub async fn ensure_local_or_moved(
        &self,
        tenant_pk: TenantPk,
        partition_key_bytes: &[u8],
    ) -> Result<u16> {
        match self.route_partition(tenant_pk, partition_key_bytes).await? {
            ShardRoute::Local { shard_id } => Ok(shard_id),
            ShardRoute::Peer {
                shard_id,
                owner_endpoint,
                ..
            } => Err(WideColumnError::ShardMoved {
                shard_id,
                owner_endpoint,
            }),
        }
    }
}

/// Returns current wall-clock Unix epoch time in milliseconds.
#[must_use]
pub fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http::{Method, Request, Response, StatusCode};
    use http_body_util::{BodyExt, Full};
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::TokioIo;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn kube_lease_store_exercises_real_kube_client_crud_renew_list_and_release() {
        let leases: Arc<RwLock<HashMap<String, Lease>>> = Arc::new(RwLock::new(HashMap::new()));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::clone(&leases);

        let srv = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let io = TokioIo::new(stream);
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let st = Arc::clone(&st);
                        async move {
                            let method = req.method().clone();
                            let path = req.uri().path().to_string();
                            let body = req
                                .into_body()
                                .collect()
                                .await
                                .map(|c| c.to_bytes())
                                .unwrap_or_default();

                            // Path shape: /apis/coordination.k8s.io/v1/namespaces/{ns}/leases[/{name}]
                            let name_opt = path
                                .split("/leases/")
                                .nth(1)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);

                            let (status, json_body) = match (method, name_opt) {
                                (Method::GET, Some(name)) => match st.read().get(&name) {
                                    Some(l) => (
                                        StatusCode::OK,
                                        serde_json::to_vec(l).unwrap_or_default(),
                                    ),
                                    None => (
                                        StatusCode::NOT_FOUND,
                                        br#"{"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404}"#.to_vec(),
                                    ),
                                },
                                (Method::GET, None) => {
                                    let items: Vec<Lease> = st.read().values().cloned().collect();
                                    let list = serde_json::json!({
                                        "apiVersion": "coordination.k8s.io/v1",
                                        "kind": "LeaseList",
                                        "metadata": {},
                                        "items": items
                                    });
                                    (
                                        StatusCode::OK,
                                        serde_json::to_vec(&list).unwrap_or_default(),
                                    )
                                }
                                (Method::POST, None) => {
                                    let mut lease: Lease =
                                        serde_json::from_slice(&body).expect("parse lease");
                                    lease.metadata.resource_version = Some("1".to_string());
                                    let name = lease
                                        .metadata
                                        .name
                                        .clone()
                                        .unwrap_or_default();
                                    st.write().insert(name, lease.clone());
                                    (
                                        StatusCode::CREATED,
                                        serde_json::to_vec(&lease).unwrap_or_default(),
                                    )
                                }
                                (Method::PATCH, Some(name)) => {
                                    let mut lease: Lease =
                                        serde_json::from_slice(&body).expect("parse patch");
                                    lease.metadata.name = Some(name.clone());
                                    lease.metadata.resource_version = Some("2".to_string());
                                    st.write().insert(name, lease.clone());
                                    (
                                        StatusCode::OK,
                                        serde_json::to_vec(&lease).unwrap_or_default(),
                                    )
                                }
                                _ => (StatusCode::METHOD_NOT_ALLOWED, Vec::new()),
                            };

                            Ok::<_, std::convert::Infallible>(
                                Response::builder()
                                    .status(status)
                                    .header(http::header::CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(json_body)))
                                    .expect("resp"),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });

        let uri: http::Uri = format!("http://{addr}").parse().expect("uri");
        let cfg = kube::Config::new(uri);
        let client = kube::Client::try_from(cfg).expect("kube client");
        let store = KubeLeaseStore::new(client, "nest");

        assert!(store.get_lease(3).await.expect("get none").is_none());
        let t0 = 1_700_000_000_000i64;
        let created = store
            .try_acquire_or_renew(3, "pod-1", "http://10.0.0.1:50051", 10, t0)
            .await
            .expect("create")
            .expect("acquired");
        assert_eq!(created.holder_identity, "pod-1");
        assert_eq!(created.lease_transitions, 1);

        // Active holder blocks peer pod-2.
        assert!(store
            .try_acquire_or_renew(3, "pod-2", "http://10.0.0.2:50051", 10, t0 + 3_000)
            .await
            .expect("blocked")
            .is_none());

        // Same holder renews cleanly without bumping transitions.
        let renewed = store
            .try_acquire_or_renew(3, "pod-1", "http://10.0.0.1:50051", 10, t0 + 5_000)
            .await
            .expect("renew")
            .expect("renewed");
        assert_eq!(renewed.lease_transitions, 1);

        // List leases returns shard 3.
        let listed = store.list_leases().await.expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].shard_id, 3);

        // Peer takes over after expiration.
        let stolen = store
            .try_acquire_or_renew(3, "pod-2", "http://10.0.0.2:50051", 10, t0 + 20_000)
            .await
            .expect("steal")
            .expect("stolen");
        assert_eq!(stolen.holder_identity, "pod-2");
        assert_eq!(stolen.lease_transitions, 2);

        // Release by non-holder is no-op; release by holder clears holder_identity.
        store.release(3, "pod-1").await.expect("noop release");
        assert_eq!(
            store
                .get_lease(3)
                .await
                .expect("still pod-2")
                .expect("rec")
                .holder_identity,
            "pod-2"
        );
        store.release(3, "pod-2").await.expect("release");
        assert!(store.get_lease(3).await.expect("cleared").is_none());

        srv.abort();
    }

    #[tokio::test]
    async fn lease_shard_ring_validation_and_unowned_shard_errors() {
        let store = Arc::new(InMemoryLeaseStore::new());
        let ring = LeaseShardRing::new(
            LeaseRingConfig::new("nest", "pod-x", "http://10.0.0.9:50051"),
            store,
        );
        assert_eq!(ring.config().shard_count, DEFAULT_VIRTUAL_SHARDS);
        assert!(ring.try_claim_shard(99).await.is_err());
        assert!(ring.route_partition(TenantPk(1), b"unowned").await.is_err());
        assert!(ring.try_claim_shard(0).await.expect("claim 0"));
        assert!(ring.renew_owned().await.expect("renew").is_empty());
    }
}

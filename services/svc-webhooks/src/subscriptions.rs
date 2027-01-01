//! Tenant-keyed subscription cache with startup seeding, lazy loading on miss,
//! per-tenant generation compare-and-set (closing TOCTOU across `.await`), and
//! canonical event-name normalization. Never holds a lock across `.await`.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::contract::WebhookEvent;
use crate::crd::WebhookSubscription;

/// Canonicalizes an event name at ingestion and lookup boundaries.
pub fn canonical_event_name(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

/// Computes a stable UUID identifier for a CR that lacks `spec.publicId`, so
/// cache maps are keyed strictly by UUID on the hot path.
pub fn deterministic_record_id(namespace: &str, cr_name: &str) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(namespace.as_bytes());
    hasher.update(b"/");
    hasher.update(cr_name.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    // Set RFC 9562 custom/deterministic version 8 and variant 10xx.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Runtime representation of an active `WebhookSubscription` CR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionRecord {
    pub namespace: String,
    pub cr_name: String,
    pub public_id: Option<Uuid>,
    pub tenant_id: Uuid,
    pub url: String,
    pub events: HashSet<String>,
    pub secret_ref: Option<String>,
    pub signing_key: Option<Vec<u8>>,
    pub enabled: bool,
    pub failure_count: i32,
    pub suspended: bool,
}

impl SubscriptionRecord {
    /// Returns the UUID key used to store this subscription in the cache.
    pub fn record_id(&self) -> Uuid {
        self.public_id
            .unwrap_or_else(|| deterministic_record_id(&self.namespace, &self.cr_name))
    }

    /// Returns true if this subscription should receive `event`.
    pub fn matches(&self, event: &WebhookEvent) -> bool {
        self.enabled
            && !self.suspended
            && self.tenant_id == event.tenant_id
            && self
                .events
                .contains(canonical_event_name(&event.event_name).as_str())
    }

    /// Build a `SubscriptionRecord` from a Kubernetes `WebhookSubscription` CR.
    pub fn from_cr(cr: &WebhookSubscription, signing_key: Option<Vec<u8>>) -> Option<Self> {
        let tenant_id = Uuid::parse_str(cr.spec.tenant.trim()).ok()?;
        if tenant_id.is_nil() {
            return None;
        }
        let public_id = cr
            .spec
            .public_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s.trim()).ok())
            .filter(|u| !u.is_nil());
        let cr_name = cr.metadata.name.clone()?;
        let namespace = cr
            .metadata
            .namespace
            .clone()
            .unwrap_or_else(|| "default".to_string());
        let status = cr.status.as_ref();
        let suspended = status
            .and_then(|s| s.state.as_deref())
            .is_some_and(|st| st == "suspended");
        let failure_count = status.map_or(0, |s| s.failure_count);
        let enabled = cr.spec.enabled.unwrap_or(true);
        let events = cr
            .spec
            .events
            .iter()
            .map(|e| canonical_event_name(e))
            .filter(|e| !e.is_empty())
            .collect();

        Some(Self {
            namespace,
            cr_name,
            public_id,
            tenant_id,
            url: cr.spec.url.clone(),
            events,
            secret_ref: cr.spec.secret_ref.clone(),
            signing_key,
            enabled,
            failure_count,
            suspended,
        })
    }
}

/// Async loader invoked on cache miss to hydrate one tenant's subscriptions.
pub trait SubscriptionLoader: Send + Sync {
    /// Loads all active subscriptions belonging to `tenant_id`.
    fn load_tenant<'a>(
        &'a self,
        tenant_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<SubscriptionRecord>>> + Send + 'a>>;
}

/// Empty loader used in standalone mode when no backing K8s client exists.
#[derive(Debug, Default)]
pub struct NoopSubscriptionLoader;

impl SubscriptionLoader for NoopSubscriptionLoader {
    fn load_tenant<'a>(
        &'a self,
        _tenant_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<SubscriptionRecord>>> + Send + 'a>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

#[derive(Default)]
struct CacheState {
    by_tenant: HashMap<Uuid, HashMap<Uuid, SubscriptionRecord>>,
    record_index: HashMap<Uuid, Uuid>,
    loaded_tenants: HashSet<Uuid>,
    generations: HashMap<Uuid, u64>,
}

/// Thread-safe, UUID-keyed subscription cache supporting startup seeding,
/// lazy-load on miss, and per-tenant generation CAS invalidation.
#[derive(Clone)]
pub struct SubscriptionCache {
    state: Arc<RwLock<CacheState>>,
    loader: Arc<dyn SubscriptionLoader>,
}

impl Default for SubscriptionCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SubscriptionCache {
    /// Creates an empty cache backed by [`NoopSubscriptionLoader`].
    pub fn new() -> Self {
        Self::with_loader(Arc::new(NoopSubscriptionLoader))
    }

    /// Creates an empty cache backed by a custom [`SubscriptionLoader`].
    pub fn with_loader(loader: Arc<dyn SubscriptionLoader>) -> Self {
        Self {
            state: Arc::new(RwLock::new(CacheState::default())),
            loader,
        }
    }

    /// Seeds the cache at startup with an initial snapshot of active records.
    pub fn seed(&self, records: Vec<SubscriptionRecord>) {
        let mut st = self
            .state
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        for mut rec in records {
            rec.events = rec
                .events
                .into_iter()
                .map(|e| canonical_event_name(&e))
                .collect();
            let tenant = rec.tenant_id;
            let id = rec.record_id();
            st.record_index.insert(id, tenant);
            st.by_tenant.entry(tenant).or_default().insert(id, rec);
            st.loaded_tenants.insert(tenant);
            let gen = st.generations.entry(tenant).or_insert(0);
            *gen = gen.wrapping_add(1);
        }
    }

    /// Inserts or replaces one subscription record and bumps its tenant generation.
    pub fn upsert(&self, mut record: SubscriptionRecord) {
        record.events = record
            .events
            .into_iter()
            .map(|e| canonical_event_name(&e))
            .collect();
        let tenant = record.tenant_id;
        let id = record.record_id();
        let mut st = self
            .state
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(prev_tenant) = st.record_index.insert(id, tenant) {
            if prev_tenant != tenant {
                if let Some(prev_map) = st.by_tenant.get_mut(&prev_tenant) {
                    prev_map.remove(&id);
                }
                let prev_gen = st.generations.entry(prev_tenant).or_insert(0);
                *prev_gen = prev_gen.wrapping_add(1);
            }
        }
        st.by_tenant.entry(tenant).or_default().insert(id, record);
        st.loaded_tenants.insert(tenant);
        let gen = st.generations.entry(tenant).or_insert(0);
        *gen = gen.wrapping_add(1);
    }

    /// Removes a subscription identified by CR namespace/name (or explicit UUID).
    pub fn remove_by_cr(&self, namespace: &str, cr_name: &str, public_id: Option<Uuid>) {
        let id = public_id.unwrap_or_else(|| deterministic_record_id(namespace, cr_name));
        let mut st = self
            .state
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(tenant) = st.record_index.remove(&id) {
            if let Some(map) = st.by_tenant.get_mut(&tenant) {
                map.remove(&id);
            }
            let gen = st.generations.entry(tenant).or_insert(0);
            *gen = gen.wrapping_add(1);
        }
    }

    /// Invalidates `tenant_id` and bumps its generation even when non-resident,
    /// preventing an in-flight lazy load from writing stale subscriptions back.
    pub fn invalidate(&self, tenant_id: Uuid) {
        let mut st = self
            .state
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        st.loaded_tenants.remove(&tenant_id);
        if let Some(removed) = st.by_tenant.remove(&tenant_id) {
            for id in removed.keys() {
                st.record_index.remove(id);
            }
        }
        let gen = st.generations.entry(tenant_id).or_insert(0);
        *gen = gen.wrapping_add(1);
    }

    /// Lazily loads `tenant_id` if absent, applying the result only if the
    /// tenant's generation is unchanged after the async load finishes.
    pub async fn ensure_loaded(&self, tenant_id: Uuid) -> anyhow::Result<()> {
        let gen_before = {
            let st = self
                .state
                .read()
                .unwrap_or_else(|poison| poison.into_inner());
            if st.loaded_tenants.contains(&tenant_id) {
                return Ok(());
            }
            st.generations.get(&tenant_id).copied().unwrap_or(0)
        };

        // No lock held across .await.
        let loaded = self.loader.load_tenant(tenant_id).await?;

        let mut st = self
            .state
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        let current_gen = st.generations.get(&tenant_id).copied().unwrap_or(0);
        if current_gen != gen_before {
            return Ok(());
        }
        let mut map = HashMap::new();
        for mut rec in loaded {
            if rec.tenant_id != tenant_id {
                continue;
            }
            rec.events = rec
                .events
                .into_iter()
                .map(|e| canonical_event_name(&e))
                .collect();
            let id = rec.record_id();
            st.record_index.insert(id, tenant_id);
            map.insert(id, rec);
        }
        st.by_tenant.insert(tenant_id, map);
        st.loaded_tenants.insert(tenant_id);
        Ok(())
    }

    /// Returns all active subscriptions matching `event`, lazy-loading on miss.
    pub async fn matching(&self, event: &WebhookEvent) -> Vec<SubscriptionRecord> {
        if let Err(err) = self.ensure_loaded(event.tenant_id).await {
            tracing::warn!(tenant = %event.tenant_id, error = %err, "subscription lazy-load failed");
            return Vec::new();
        }
        let st = self
            .state
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        st.by_tenant
            .get(&event.tenant_id)
            .map(|map| {
                map.values()
                    .filter(|sub| sub.matches(event))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns the total number of cached subscription records across tenants.
    pub fn len(&self) -> usize {
        let st = self
            .state
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        st.record_index.len()
    }

    /// Returns true if the cache currently holds no subscription records.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Notify;

    fn sample_event(tenant_id: Uuid, event_name: &str) -> WebhookEvent {
        WebhookEvent {
            actor_id: None,
            container_id: None,
            correlation_id: None,
            event_id: Uuid::new_v4(),
            event_name: event_name.to_string(),
            event_type: 201,
            occurred_at: "2026-11-06T12:00:00.000000Z".to_string(),
            resource_id: Uuid::new_v4(),
            resource_kind: 2,
            schema_version: 1,
            tenant_id,
        }
    }

    fn sample_record(tenant_id: Uuid, event_name: &str) -> SubscriptionRecord {
        SubscriptionRecord {
            namespace: "nest".to_string(),
            cr_name: "sub-a".to_string(),
            public_id: Some(Uuid::new_v4()),
            tenant_id,
            url: "https://hooks.example.com/hook".to_string(),
            events: [event_name.to_string()].into_iter().collect(),
            secret_ref: None,
            signing_key: None,
            enabled: true,
            failure_count: 0,
            suspended: false,
        }
    }

    struct GateLoader {
        record: SubscriptionRecord,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        calls: Arc<AtomicUsize>,
    }

    impl SubscriptionLoader for GateLoader {
        fn load_tenant<'a>(
            &'a self,
            _tenant_id: Uuid,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<SubscriptionRecord>>> + Send + 'a>>
        {
            let rec = self.record.clone();
            let entered = Arc::clone(&self.entered);
            let release = Arc::clone(&self.release);
            let calls = Arc::clone(&self.calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                entered.notify_one();
                release.notified().await;
                Ok(vec![rec])
            })
        }
    }

    #[tokio::test]
    async fn seed_and_canonical_event_matching() {
        let tenant = Uuid::new_v4();
        let cache = SubscriptionCache::new();
        cache.seed(vec![sample_record(tenant, "  Database.Created  ")]);
        assert_eq!(cache.len(), 1);
        let hits = cache
            .matching(&sample_event(tenant, "DATABASE.CREATED"))
            .await;
        assert_eq!(hits.len(), 1);
        let other = cache
            .matching(&sample_event(Uuid::new_v4(), "database.created"))
            .await;
        assert!(other.is_empty());
    }

    #[tokio::test]
    async fn lazy_loads_on_first_miss() {
        let tenant = Uuid::new_v4();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let loader = Arc::new(GateLoader {
            record: sample_record(tenant, "database.created"),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            calls: Arc::clone(&calls),
        });
        release.notify_waiters();
        let cache = SubscriptionCache::with_loader(loader);
        let task = {
            let cache = cache.clone();
            tokio::spawn(async move {
                cache
                    .matching(&sample_event(tenant, "database.created"))
                    .await
            })
        };
        entered.notified().await;
        release.notify_one();
        let hits = task.await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // Second call serves from cache without hitting loader again.
        let hits2 = cache
            .matching(&sample_event(tenant, "database.created"))
            .await;
        assert_eq!(hits2.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn invalidate_non_resident_key_discards_inflight_stale_load() {
        let tenant = Uuid::new_v4();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let loader = Arc::new(GateLoader {
            record: sample_record(tenant, "database.created"),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            calls,
        });
        let cache = SubscriptionCache::with_loader(loader);
        let load_task = {
            let cache = cache.clone();
            tokio::spawn(async move { cache.ensure_loaded(tenant).await })
        };
        // Wait until loader has captured generation 0 and suspended across .await.
        entered.notified().await;
        // Invalidate while tenant is still non-resident.
        cache.invalidate(tenant);
        release.notify_one();
        load_task.await.unwrap().unwrap();
        assert!(
            cache.is_empty(),
            "stale load must be discarded after invalidate"
        );
    }
}

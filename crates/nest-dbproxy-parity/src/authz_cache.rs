//! Generation-guarded route and authorization grant cache (`GenGuardedRouteCache`).
//! Normalizes external UUIDs once at ingress into numeric `TenantPk(u64)` / `RoutePk(u64)`
//! hot-path keys, enforces bounded startup seeding, and eliminates TOCTOU races without
//! holding any synchronous lock across `.await`.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;

use async_trait::async_trait;
use aws_lc_rs::digest::{self, SHA256};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ParityError, Result};
use crate::metrics::ProxyMetrics;

/// Default maximum number of active route/grant entries seeded at startup.
pub const DEFAULT_CACHE_SEED_LIMIT: usize = 4096;

/// Environment variable overriding [`DEFAULT_CACHE_SEED_LIMIT`].
pub const ENV_DBPROXY_CACHE_SEED_LIMIT: &str = "DBPROXY_CACHE_SEED_LIMIT";

/// Internal numeric surrogate identifier for a tenant on the hot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TenantPk(pub u64);

/// Internal numeric surrogate identifier for a route on the hot path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RoutePk(pub u64);

/// Canonicalizes an incoming tenant or resource UUID string strictly (rejecting
/// whitespace, uppercase, non-hyphenated, or prefixed strings) and returns its [`Uuid`].
pub fn parse_canonical_uuid(raw: &str) -> Result<Uuid> {
    let parsed = Uuid::parse_str(raw)
        .map_err(|_| ParityError::InvalidArgument(format!("invalid canonical uuid: {raw:?}")))?;
    if parsed.hyphenated().to_string() != raw {
        return Err(ParityError::InvalidArgument(format!(
            "uuid must be canonical lowercase hyphenated: {raw:?}"
        )));
    }
    Ok(parsed)
}

/// Derives a deterministic 64-bit numeric [`TenantPk`] from a canonical tenant [`Uuid`].
#[must_use]
pub fn derive_tenant_pk(tenant_uuid: Uuid) -> TenantPk {
    let d = digest::digest(&SHA256, tenant_uuid.as_bytes());
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&d.as_ref()[..8]);
    TenantPk(u64::from_be_bytes(buf))
}

/// Derives a deterministic 64-bit numeric [`RoutePk`] from a canonical tenant UUID and route ID.
#[must_use]
pub fn derive_route_pk(tenant_uuid: Uuid, route_id: &str) -> RoutePk {
    let mut ctx = digest::Context::new(&SHA256);
    ctx.update(tenant_uuid.as_bytes());
    ctx.update(b":");
    ctx.update(route_id.as_bytes());
    let d = ctx.finish();
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&d.as_ref()[..8]);
    RoutePk(u64::from_be_bytes(buf))
}

/// Composite hot-path key indexing a tenant's route or authorization grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CacheKey {
    /// Numeric tenant primary key derived once at ingress.
    pub tenant_pk: TenantPk,
    /// Numeric route primary key derived once at ingress.
    pub route_pk: RoutePk,
}

impl CacheKey {
    /// Constructs a [`CacheKey`] from numeric `(tenant_pk, route_pk)` surrogates.
    #[must_use]
    pub const fn new(tenant_pk: TenantPk, route_pk: RoutePk) -> Self {
        Self {
            tenant_pk,
            route_pk,
        }
    }

    /// Normalizes canonical UUID inputs at ingress into a numeric [`CacheKey`].
    pub fn from_canonical_ingress(tenant_uuid_str: &str, route_id: &str) -> Result<Self> {
        let uuid = parse_canonical_uuid(tenant_uuid_str)?;
        if route_id.trim().is_empty() {
            return Err(ParityError::InvalidArgument(
                "route_id must not be empty".to_string(),
            ));
        }
        Ok(Self {
            tenant_pk: derive_tenant_pk(uuid),
            route_pk: derive_route_pk(uuid, route_id),
        })
    }
}

/// Async backing loader used by [`GenGuardedRouteCache`] on cache miss and startup seed.
#[async_trait]
pub trait CacheLoader<K, V>: Send + Sync {
    /// Loads the latest value for `key`; returns `Ok(None)` when absent or revoked.
    async fn load(&self, key: &K) -> Result<Option<V>>;

    /// Seeds up to `limit` active entries at startup.
    async fn seed(&self, limit: usize) -> Result<Vec<(K, V)>> {
        let _ = limit;
        Ok(Vec::new())
    }
}

struct ShardState<K, V> {
    memo: HashMap<K, V>,
    fifo_order: VecDeque<K>,
    generations: HashMap<K, u64>,
}

impl<K, V> Default for ShardState<K, V> {
    fn default() -> Self {
        Self {
            memo: HashMap::new(),
            fifo_order: VecDeque::new(),
            generations: HashMap::new(),
        }
    }
}

/// Lock-free-across-await, generation-guarded bounded cache preventing stale
/// authorization resurrection during concurrent invalidations.
pub struct GenGuardedRouteCache<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    shards: Vec<RwLock<ShardState<K, V>>>,
    loader: Arc<dyn CacheLoader<K, V>>,
    max_capacity: usize,
    seed_limit: usize,
    metrics: ProxyMetrics,
}

impl<K, V> GenGuardedRouteCache<K, V>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    /// Creates a new [`GenGuardedRouteCache`] with 16 shards and the configured
    /// `max_capacity` and startup `seed_limit`.
    #[must_use]
    pub fn new(
        loader: Arc<dyn CacheLoader<K, V>>,
        max_capacity: usize,
        seed_limit: usize,
        metrics: ProxyMetrics,
    ) -> Self {
        let effective_cap = max_capacity.max(1);
        let effective_seed = seed_limit.min(effective_cap);
        let shards = (0..16)
            .map(|_| RwLock::new(ShardState::default()))
            .collect();
        Self {
            shards,
            loader,
            max_capacity: effective_cap,
            seed_limit: effective_seed,
            metrics,
        }
    }

    /// Reads `DBPROXY_CACHE_SEED_LIMIT` from the environment (default `4096`).
    #[must_use]
    pub fn seed_limit_from_env() -> usize {
        std::env::var(ENV_DBPROXY_CACHE_SEED_LIMIT)
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(DEFAULT_CACHE_SEED_LIMIT)
    }

    fn shard_for(&self, key: &K) -> &RwLock<ShardState<K, V>> {
        use std::hash::Hasher as _;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        key.hash(&mut hasher);
        let idx = (hasher.finish() as usize) % self.shards.len();
        &self.shards[idx]
    }

    /// Seeds up to `self.seed_limit` active entries from the backing loader at startup.
    pub async fn seed_startup(&self) -> Result<usize> {
        let entries = self.loader.seed(self.seed_limit).await?;
        let mut inserted = 0usize;
        for (key, val) in entries.into_iter().take(self.seed_limit) {
            let shard = self.shard_for(&key);
            let mut guard = shard.write();
            let gen_now = *guard.generations.get(&key).unwrap_or(&0);
            if gen_now == 0 {
                self.insert_locked(&mut guard, key, val);
                inserted += 1;
            }
        }
        Ok(inserted)
    }

    /// Returns a cached value without awaiting the loader.
    #[must_use]
    pub fn get_cached(&self, key: &K) -> Option<V> {
        let guard = self.shard_for(key).read();
        guard.memo.get(key).cloned()
    }

    /// Returns the current monotonic generation counter for `key` (0 if never invalidated).
    #[must_use]
    pub fn generation_of(&self, key: &K) -> u64 {
        let guard = self.shard_for(key).read();
        guard.generations.get(key).copied().unwrap_or(0)
    }

    /// Ensures `key` is loaded using generation-guarded compare-and-set.
    /// No synchronous lock is ever held across `loader.load(key).await`; if
    /// `invalidate(key)` ran while the load was in flight, the stale result is discarded.
    pub async fn ensure_loaded(&self, key: &K) -> Result<Option<V>> {
        let gen_before = {
            let guard = self.shard_for(key).read();
            if let Some(val) = guard.memo.get(key) {
                return Ok(Some(val.clone()));
            }
            guard.generations.get(key).copied().unwrap_or(0)
        };

        let loaded = self.loader.load(key).await?;

        let mut guard = self.shard_for(key).write();
        let gen_after = guard.generations.get(key).copied().unwrap_or(0);
        if gen_after != gen_before {
            tracing::debug!(
                gen_before,
                gen_after,
                "discarding stale cache load after concurrent invalidation"
            );
            return Ok(None);
        }

        if let Some(val) = loaded {
            self.insert_locked(&mut guard, key.clone(), val.clone());
            Ok(Some(val))
        } else {
            guard.memo.remove(key);
            Ok(None)
        }
    }

    /// Evaluates authorization for `key` by ensuring it is loaded and applying `predicate`.
    /// Fails closed on cache miss or predicate rejection, incrementing `nest_dbproxy_authz_denies_total`.
    pub async fn authorize<F>(&self, key: &K, predicate: F) -> Result<V>
    where
        F: FnOnce(&V) -> bool,
    {
        match self.ensure_loaded(key).await? {
            Some(val) if predicate(&val) => Ok(val),
            Some(_) => {
                self.metrics.record_authz_deny("scope_denied");
                Err(ParityError::PermissionDenied(
                    "authorization policy denied access".to_string(),
                ))
            }
            None => {
                self.metrics.record_authz_deny("route_not_found");
                Err(ParityError::PermissionDenied(
                    "route or grant not found (fail-closed)".to_string(),
                ))
            }
        }
    }

    /// Invalidates `key` and increments its monotonic generation counter **even when
    /// `key` is not currently resident in `memo`**, defeating in-flight load TOCTOU races.
    pub fn invalidate(&self, key: &K) -> u64 {
        let mut guard = self.shard_for(key).write();
        guard.memo.remove(key);
        let entry = guard.generations.entry(key.clone()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// Invalidates every resident entry across all shards and bumps all tracked generations.
    pub fn invalidate_all(&self) {
        for shard in &self.shards {
            let mut guard = shard.write();
            let keys: Vec<K> = guard.memo.keys().cloned().collect();
            guard.memo.clear();
            guard.fifo_order.clear();
            for k in keys {
                let entry = guard.generations.entry(k).or_insert(0);
                *entry = entry.saturating_add(1);
            }
            for v in guard.generations.values_mut() {
                *v = v.saturating_add(1);
            }
        }
    }

    /// Returns total resident entries across all shards.
    #[must_use]
    pub fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().memo.len()).sum()
    }

    /// Returns `true` when zero entries are resident across all shards.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn insert_locked(&self, guard: &mut ShardState<K, V>, key: K, val: V) {
        let per_shard_cap = (self.max_capacity / self.shards.len()).max(1);
        if !guard.memo.contains_key(&key) {
            while guard.memo.len() >= per_shard_cap {
                if let Some(oldest) = guard.fifo_order.pop_front() {
                    guard.memo.remove(&oldest);
                } else {
                    break;
                }
            }
            guard.fifo_order.push_back(key.clone());
        }
        guard.memo.insert(key, val);
    }
}

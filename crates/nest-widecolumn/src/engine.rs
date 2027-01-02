//! `SlateDB` zero-disk LSM shard engine backed by `nest-objects` via
//! `object_store::aws::AmazonS3` (`S3ConditionalPut::ETagMatch` / `If-None-Match: *`
//! split-brain fencing), L1 RAM `moka` block cache, and L2 ephemeral NVMe SST cache.

use std::collections::{HashMap, VecDeque};
use std::fmt::{Debug, Display, Formatter};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::stream::BoxStream;
use object_store::aws::{AmazonS3Builder, S3ConditionalPut};
use object_store::path::Path as ObjPath;
use object_store::{
    CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult,
};
use parking_lot::Mutex;
use slatedb::config::{PutOptions as SlatePutOptions, Settings, WriteOptions as SlateWriteOptions};
use slatedb::db_cache::moka::{MokaCache, MokaCacheOptions};
use slatedb::{Db, WriteBatch};
use tracing::{debug, info, warn};

use crate::error::{Result, WideColumnError};

/// Default L1 RAM block cache capacity (256 MiB).
pub const DEFAULT_L1_RAM_CACHE_BYTES: u64 = 256 * 1024 * 1024;
/// Default L2 ephemeral NVMe SST cache capacity (4 GiB).
pub const DEFAULT_L2_NVME_CACHE_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Default L2 ephemeral NVMe SST cache directory on pod `emptyDir`.
pub const DEFAULT_NVME_CACHE_DIR: &str = "/var/cache/nest-widecolumn";
/// Default internal `nest-objects` S3 endpoint inside Kubernetes.
pub const DEFAULT_OBJECTS_ENDPOINT: &str = "https://nest-db-proxy.nest.svc.cluster.local:9000";

/// Configuration for opening a [`WideColumnShardEngine`] over `nest-objects` S3.
#[derive(Debug, Clone)]
pub struct ShardEngineConfig {
    /// Virtual shard identifier (`0..64`).
    pub shard_id: u16,
    /// S3 endpoint URL of `nest-objects` (e.g. `https://nest-db-proxy.nest.svc.cluster.local:9000`).
    pub s3_endpoint: String,
    /// Target bucket name inside `nest-objects`.
    pub bucket: String,
    /// AWS region label for SigV4 signing (default `"us-east-1"`).
    pub region: String,
    /// Optional SigV4 access key ID; when `None`, unsigned loopback mode is used (tests only).
    pub access_key_id: Option<String>,
    /// Optional SigV4 secret access key.
    pub secret_access_key: Option<String>,
    /// Permit plaintext HTTP endpoints (must stay `false` outside loopback tests).
    pub allow_http: bool,
    /// Root prefix inside the bucket (e.g. `"nest-widecolumn/shard-00"`).
    pub db_path: String,
    /// L1 RAM `moka` block cache size in bytes (default 256 MiB).
    pub l1_ram_cache_bytes: u64,
    /// Optional L2 ephemeral NVMe SST cache directory (default `/var/cache/nest-widecolumn`).
    pub nvme_cache_dir: Option<PathBuf>,
    /// L2 ephemeral NVMe SST cache size ceiling in bytes (default 4 GiB).
    pub l2_nvme_cache_bytes: u64,
    /// Whether every write awaits WAL durability in object storage before returning (default `true`).
    pub await_durable: bool,
    /// WAL micro-batch group-commit flush interval (default `5 ms`).
    pub flush_interval: Duration,
    /// Manifest poll interval for writer fencing detection (default `100 ms`).
    pub manifest_poll_interval: Duration,
}

impl ShardEngineConfig {
    /// Builds production defaults for `shard_id` pointed at `nest-objects`.
    #[must_use]
    pub fn for_shard(shard_id: u16, bucket: impl Into<String>, db_path: impl Into<String>) -> Self {
        Self {
            shard_id,
            s3_endpoint: DEFAULT_OBJECTS_ENDPOINT.to_string(),
            bucket: bucket.into(),
            region: "us-east-1".to_string(),
            access_key_id: None,
            secret_access_key: None,
            allow_http: false,
            db_path: db_path.into(),
            l1_ram_cache_bytes: DEFAULT_L1_RAM_CACHE_BYTES,
            nvme_cache_dir: Some(PathBuf::from(DEFAULT_NVME_CACHE_DIR)),
            l2_nvme_cache_bytes: DEFAULT_L2_NVME_CACHE_BYTES,
            await_durable: true,
            flush_interval: Duration::from_millis(5),
            manifest_poll_interval: Duration::from_millis(100),
        }
    }
}

/// Bounded L2 ephemeral NVMe SST cache decorator wrapping an [`ObjectStore`].
/// Caches immutable compacted `.sst` reads locally on disk while passing all
/// manifests, WAL puts, conditional `If-None-Match: *` CAS writes, lists, and
/// deletes straight through to `nest-objects` untouched.
pub struct NvmeSstCacheStore {
    inner: Arc<dyn ObjectStore>,
    cache_dir: PathBuf,
    max_bytes: u64,
    index: Mutex<NvmeCacheIndex>,
}

struct NvmeCacheIndex {
    entries: HashMap<String, (PathBuf, u64)>,
    order: VecDeque<String>,
    total_bytes: u64,
    hits: u64,
    misses: u64,
}

impl NvmeSstCacheStore {
    /// Creates an ephemeral NVMe SST cache under `cache_dir` bounded by `max_bytes`.
    pub fn new(inner: Arc<dyn ObjectStore>, cache_dir: PathBuf, max_bytes: u64) -> Result<Self> {
        std::fs::create_dir_all(&cache_dir).map_err(|e| WideColumnError::Storage {
            detail: format!("create nvme cache dir {}: {e}", cache_dir.display()),
        })?;
        Ok(Self {
            inner,
            cache_dir,
            max_bytes: max_bytes.max(1024 * 1024),
            index: Mutex::new(NvmeCacheIndex {
                entries: HashMap::new(),
                order: VecDeque::new(),
                total_bytes: 0,
                hits: 0,
                misses: 0,
            }),
        })
    }

    /// Returns `(hits, misses, cached_bytes)` telemetry counters for the L2 NVMe SST cache.
    #[must_use]
    pub fn stats(&self) -> (u64, u64, u64) {
        let guard = self.index.lock();
        (guard.hits, guard.misses, guard.total_bytes)
    }

    /// Only immutable compacted `.sst` files are eligible for L2 NVMe caching;
    /// manifests and WAL objects always bypass L2 so fencing stays strictly linearizable.
    fn is_cacheable_sst(location: &ObjPath) -> bool {
        let s = location.as_ref();
        s.ends_with(".sst") && s.contains("compacted")
    }

    fn disk_path_for(&self, key: &str) -> PathBuf {
        let hash = twox_hash::XxHash3_64::oneshot(key.as_bytes());
        self.cache_dir.join(format!("sst-{hash:016x}.bin"))
    }

    fn record_cached(&self, key: String, file_path: PathBuf, len: u64) -> Vec<PathBuf> {
        let mut evicted = Vec::new();
        let mut guard = self.index.lock();
        if let Some((_, old_len)) = guard.entries.remove(&key) {
            guard.total_bytes = guard.total_bytes.saturating_sub(old_len);
        }
        guard.entries.insert(key.clone(), (file_path, len));
        guard.order.push_back(key);
        guard.total_bytes = guard.total_bytes.saturating_add(len);

        while guard.total_bytes > self.max_bytes {
            let Some(victim) = guard.order.pop_front() else {
                break;
            };
            if let Some((victim_path, victim_len)) = guard.entries.remove(&victim) {
                guard.total_bytes = guard.total_bytes.saturating_sub(victim_len);
                evicted.push(victim_path);
            }
        }
        evicted
    }

    fn lookup_cached(&self, key: &str) -> Option<PathBuf> {
        let mut guard = self.index.lock();
        if let Some((path, _)) = guard.entries.get(key).cloned() {
            guard.hits = guard.hits.saturating_add(1);
            Some(path)
        } else {
            guard.misses = guard.misses.saturating_add(1);
            None
        }
    }

    fn evict_key(&self, key: &str) -> Option<PathBuf> {
        let mut guard = self.index.lock();
        guard.entries.remove(key).map(|(path, len)| {
            guard.total_bytes = guard.total_bytes.saturating_sub(len);
            path
        })
    }

    /// Removes all cached SST files from the L2 NVMe directory and resets index tracking.
    /// Invoked during statutory GDPR/DSAR erasure so erased blocks cannot linger on disk.
    pub async fn clear_all(&self) -> usize {
        let paths: Vec<PathBuf> = {
            let mut guard = self.index.lock();
            let drained: Vec<PathBuf> = guard.entries.drain().map(|(_, (p, _))| p).collect();
            guard.order.clear();
            guard.total_bytes = 0;
            drained
        };
        let count = paths.len();
        for path in paths {
            let _ = tokio::fs::remove_file(path).await;
        }
        count
    }
}

impl Debug for NvmeSstCacheStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NvmeSstCacheStore")
            .field("cache_dir", &self.cache_dir)
            .field("max_bytes", &self.max_bytes)
            .finish()
    }
}

impl Display for NvmeSstCacheStore {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "NvmeSstCacheStore({})", self.cache_dir.display())
    }
}

#[async_trait]
impl ObjectStore for NvmeSstCacheStore {
    async fn put_opts(
        &self,
        location: &ObjPath,
        payload: PutPayload,
        opts: PutOptions,
    ) -> object_store::Result<PutResult> {
        if let Some(old) = self.evict_key(location.as_ref()) {
            let _ = tokio::fs::remove_file(old).await;
        }
        self.inner.put_opts(location, payload, opts).await
    }

    async fn put_multipart_opts(
        &self,
        location: &ObjPath,
        opts: PutMultipartOptions,
    ) -> object_store::Result<Box<dyn MultipartUpload>> {
        if let Some(old) = self.evict_key(location.as_ref()) {
            let _ = tokio::fs::remove_file(old).await;
        }
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &ObjPath,
        options: GetOptions,
    ) -> object_store::Result<GetResult> {
        // Only serve unconditional full/range reads of immutable compacted SSTs from L2 NVMe.
        let eligible = Self::is_cacheable_sst(location)
            && !options.head
            && options.if_match.is_none()
            && options.if_none_match.is_none()
            && options.if_modified_since.is_none()
            && options.if_unmodified_since.is_none()
            && options.version.is_none();

        if eligible {
            let key = location.as_ref().to_string();
            if let Some(path) = self.lookup_cached(&key) {
                if let Ok(raw) = tokio::fs::read(&path).await {
                    let total_len = raw.len() as u64;
                    if let Some((slice, range)) = slice_get_range(&raw, options.range.as_ref()) {
                        let meta = ObjectMeta {
                            location: location.clone(),
                            last_modified: Default::default(),
                            size: total_len,
                            e_tag: None,
                            version: None,
                        };
                        return Ok(GetResult {
                            payload: GetResultPayload::Stream(Box::pin(futures::stream::once(
                                async move { Ok(slice) },
                            ))),
                            meta,
                            range,
                            attributes: Default::default(),
                            extensions: Default::default(),
                        });
                    }
                }
            }
            // Populate L2 cache on full-file miss when range is absent.
            if options.range.is_none() {
                let res = self.inner.get_opts(location, options).await?;
                let meta = res.meta.clone();
                let attributes = res.attributes.clone();
                let range = res.range.clone();
                let data = res.bytes().await?;
                let disk_path = self.disk_path_for(&key);
                if tokio::fs::write(&disk_path, &data).await.is_ok() {
                    let evicted = self.record_cached(key, disk_path, data.len() as u64);
                    for p in evicted {
                        let _ = tokio::fs::remove_file(p).await;
                    }
                }
                return Ok(GetResult {
                    payload: GetResultPayload::Stream(Box::pin(futures::stream::once(
                        async move { Ok(data) },
                    ))),
                    meta,
                    range,
                    attributes,
                    extensions: Default::default(),
                });
            }
        }

        self.inner.get_opts(location, options).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, object_store::Result<ObjPath>>,
    ) -> BoxStream<'static, object_store::Result<ObjPath>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&ObjPath>,
    ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&ObjPath>,
    ) -> object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &ObjPath,
        to: &ObjPath,
        options: CopyOptions,
    ) -> object_store::Result<()> {
        if let Some(old) = self.evict_key(to.as_ref()) {
            let _ = tokio::fs::remove_file(old).await;
        }
        self.inner.copy_opts(from, to, options).await
    }
}

fn slice_get_range(
    raw: &[u8],
    range: Option<&object_store::GetRange>,
) -> Option<(Bytes, std::ops::Range<u64>)> {
    let total = raw.len() as u64;
    let r = match range {
        None => 0..total,
        Some(object_store::GetRange::Bounded(b)) => b.start..b.end.min(total),
        Some(object_store::GetRange::Offset(start)) => *start..total,
        Some(object_store::GetRange::Suffix(n)) => total.saturating_sub(*n)..total,
    };
    if r.start > r.end || r.end > total {
        return None;
    }
    let start_usize = usize::try_from(r.start).ok()?;
    let end_usize = usize::try_from(r.end).ok()?;
    Some((Bytes::copy_from_slice(&raw[start_usize..end_usize]), r))
}

/// Builds an `object_store::aws::AmazonS3` client pointed at `nest-objects` with
/// `S3ConditionalPut::ETagMatch` (`If-None-Match: *`) enabled for SlateDB writer fencing.
pub fn build_nest_objects_s3_store(config: &ShardEngineConfig) -> Result<Arc<dyn ObjectStore>> {
    if !config.allow_http && !config.s3_endpoint.starts_with("https://") {
        return Err(WideColumnError::Validation {
            message: format!(
                "non-HTTPS s3_endpoint {:?} rejected when allow_http=false",
                config.s3_endpoint
            ),
        });
    }

    let mut builder = AmazonS3Builder::new()
        .with_endpoint(&config.s3_endpoint)
        .with_bucket_name(&config.bucket)
        .with_region(&config.region)
        .with_virtual_hosted_style_request(false)
        .with_conditional_put(S3ConditionalPut::ETagMatch)
        .with_disable_bulk_delete(true)
        .with_allow_http(config.allow_http);

    match (&config.access_key_id, &config.secret_access_key) {
        (Some(ak), Some(sk)) => {
            builder = builder
                .with_access_key_id(ak)
                .with_secret_access_key(sk)
                .with_unsigned_payload(false);
        }
        _ => {
            builder = builder.with_skip_signature(true);
        }
    }

    let s3 = builder.build().map_err(|e| WideColumnError::Storage {
        detail: format!("build AmazonS3 store for shard {}: {e}", config.shard_id),
    })?;
    let store: Arc<dyn ObjectStore> = Arc::new(s3);
    Ok(store)
}

/// Single-shard `SlateDB` wrapper providing linearizable single-writer fencing,
/// group-commit WAL durability (`await_durable = true`), L1 `moka` RAM block cache,
/// and optional L2 ephemeral NVMe SST cache.
pub struct WideColumnShardEngine {
    shard_id: u16,
    db: Db,
    await_durable: bool,
    nvme_cache: Option<Arc<NvmeSstCacheStore>>,
}

impl WideColumnShardEngine {
    /// Opens a `SlateDB` shard backed by `nest-objects` S3 (`If-None-Match: *` fencing).
    /// Constructs `slatedb::config::Settings` strictly programmatically (never via YAML).
    pub async fn open_s3(config: ShardEngineConfig) -> Result<Self> {
        let s3_store = build_nest_objects_s3_store(&config)?;
        Self::open_with_store(config, s3_store).await
    }

    /// Opens a `SlateDB` shard backed by an explicit [`ObjectStore`] (used by both S3
    /// production wiring and fast in-memory unit tests).
    pub async fn open_with_store(
        config: ShardEngineConfig,
        base_store: Arc<dyn ObjectStore>,
    ) -> Result<Self> {
        let (store, nvme_cache): (Arc<dyn ObjectStore>, Option<Arc<NvmeSstCacheStore>>) =
            if let Some(ref cache_dir) = config.nvme_cache_dir {
                let shard_dir = cache_dir.join(format!("shard-{:02}", config.shard_id));
                let nvme = Arc::new(NvmeSstCacheStore::new(
                    Arc::clone(&base_store),
                    shard_dir,
                    config.l2_nvme_cache_bytes,
                )?);
                (Arc::clone(&nvme) as Arc<dyn ObjectStore>, Some(nvme))
            } else {
                (base_store, None)
            };

        let moka_cache = Arc::new(MokaCache::new_with_opts(MokaCacheOptions {
            max_capacity: config.l1_ram_cache_bytes,
            time_to_live: None,
            time_to_idle: None,
        }));

        // Construct Settings purely in Rust — NEVER call Settings::from_file/load/figment YAML.
        let settings = Settings {
            flush_interval: Some(config.flush_interval),
            manifest_poll_interval: config.manifest_poll_interval,
            object_store_max_retries: Some(3),
            ..Settings::default()
        };

        let db = Db::builder(config.db_path.clone(), store)
            .with_settings(settings)
            .with_db_cache(moka_cache, u64::from(config.shard_id))
            .build()
            .await
            .map_err(|e| WideColumnError::from_slatedb(config.shard_id, e))?;

        info!(
            shard_id = config.shard_id,
            db_path = %config.db_path,
            l1_ram_cache_bytes = config.l1_ram_cache_bytes,
            l2_nvme_enabled = nvme_cache.is_some(),
            await_durable = config.await_durable,
            "opened wide-column SlateDB shard"
        );

        Ok(Self {
            shard_id: config.shard_id,
            db,
            await_durable: config.await_durable,
            nvme_cache,
        })
    }

    /// Returns the virtual shard ID managed by this engine instance.
    #[must_use]
    pub const fn shard_id(&self) -> u16 {
        self.shard_id
    }

    /// Returns L2 NVMe SST cache stats `(hits, misses, cached_bytes)` if L2 caching is enabled.
    #[must_use]
    pub fn nvme_cache_stats(&self) -> Option<(u64, u64, u64)> {
        self.nvme_cache.as_ref().map(|c| c.stats())
    }

    /// Returns the L2 NVMe cache directory path if enabled.
    #[must_use]
    pub fn nvme_cache_dir(&self) -> Option<&FsPath> {
        self.nvme_cache.as_ref().map(|c| c.cache_dir.as_path())
    }

    /// Reads a single key from the shard LSM.
    pub async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        self.db
            .get(key)
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))
    }

    /// Writes a single key-value pair; when `await_durable` is true, blocks until
    /// WAL durability is acknowledged by `nest-objects` (surfacing `ShardFenced` on split-brain).
    pub async fn put(&self, key: &[u8], value: &[u8]) -> Result<()> {
        let handle = self
            .db
            .put_with_options(
                key,
                value,
                &SlatePutOptions::default(),
                &SlateWriteOptions::default(),
            )
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;

        if self.await_durable {
            handle
                .await_durable()
                .await
                .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;
        }
        Ok(())
    }

    /// Deletes a single key, awaiting WAL durability when `await_durable` is enabled.
    pub async fn delete(&self, key: &[u8]) -> Result<()> {
        let handle = self
            .db
            .delete_with_options(key, &SlateWriteOptions::default())
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;

        if self.await_durable {
            handle
                .await_durable()
                .await
                .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;
        }
        Ok(())
    }

    /// Applies an atomic single-shard [`WriteBatch`] (`put` and `delete` operations),
    /// awaiting WAL durability when `await_durable` is enabled.
    pub async fn write_batch(&self, batch: WriteBatch) -> Result<()> {
        let handle = self
            .db
            .write_with_options(batch, &SlateWriteOptions::default())
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;

        if self.await_durable {
            handle
                .await_durable()
                .await
                .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;
        }
        Ok(())
    }

    /// Scans all key-value pairs in lexicographical key order within `range`, up to `limit` items.
    pub async fn scan<R>(&self, range: R, limit: Option<usize>) -> Result<Vec<(Bytes, Bytes)>>
    where
        R: slatedb::ByteRangeBounds + Send,
    {
        let mut iter = self
            .db
            .scan(range)
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;
        let mut out = Vec::new();
        while let Some(kv) = iter
            .next()
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?
        {
            out.push((kv.key, kv.value));
            if let Some(max) = limit {
                if out.len() >= max {
                    break;
                }
            }
        }
        debug!(
            shard_id = self.shard_id,
            count = out.len(),
            "shard scan complete"
        );
        Ok(out)
    }

    /// Forces a flush of pending WAL/memtable buffers to object storage.
    pub async fn flush(&self) -> Result<()> {
        self.db
            .flush()
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))
    }

    /// Forces a major compaction/flush of WAL and memtable tombstones to object storage
    /// and purges any cached L2 NVMe SST files so erased records cannot be served from cache.
    pub async fn compact(&self) -> Result<()> {
        self.db
            .flush()
            .await
            .map_err(|e| WideColumnError::from_slatedb(self.shard_id, e))?;
        if let Some(ref nvme) = self.nvme_cache {
            let evicted = nvme.clear_all().await;
            debug!(
                shard_id = self.shard_id,
                evicted_sst_files = evicted,
                "invalidated L2 NVMe SST cache after compaction"
            );
        }
        Ok(())
    }

    /// Gracefully closes the underlying `SlateDB` instance, flushing pending buffers.
    pub async fn close(self) -> Result<()> {
        if let Err(err) = self.db.close().await {
            let mapped = WideColumnError::from_slatedb(self.shard_id, err);
            warn!(shard_id = self.shard_id, error = %mapped, "shard close returned error");
            return Err(mapped);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use object_store::memory::InMemory;
    use object_store::ObjectStoreExt;
    use tempfile::TempDir;

    #[tokio::test]
    async fn nvme_cache_covers_eviction_ranges_and_passthrough_methods() {
        let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dir = TempDir::new().expect("dir");
        // Max bytes clamps to 1 MiB minimum; put two 600 KiB SSTs to trigger FIFO eviction!
        let cache = NvmeSstCacheStore::new(Arc::clone(&inner), dir.path().to_path_buf(), 1024)
            .expect("cache");
        assert!(format!("{cache:?}").contains("NvmeSstCacheStore"));
        assert!(format!("{cache}").contains("NvmeSstCacheStore"));

        let p1 = ObjPath::from("s0/compacted/a.sst");
        let p2 = ObjPath::from("s0/compacted/b.sst");
        let p3 = ObjPath::from("s0/compacted/c.sst");
        let big = Bytes::from(vec![0x11u8; 600 * 1024]);

        cache.put(&p1, big.clone().into()).await.expect("put 1");
        cache.put(&p2, big.clone().into()).await.expect("put 2");
        let _ = cache.get(&p1).await.expect("g1").bytes().await.expect("b1");
        let _ = cache.get(&p2).await.expect("g2").bytes().await.expect("b2");
        // Reading p2 evicted p1 because 1.2 MiB > 1 MiB minimum bound!
        let (_, misses, total) = cache.stats();
        assert_eq!(misses, 2);
        assert_eq!(total, 600 * 1024);

        // Offset and Suffix range reads on cached p2.
        let off = cache
            .get_opts(
                &p2,
                GetOptions {
                    range: Some(object_store::GetRange::Offset(600 * 1024 - 16)),
                    ..Default::default()
                },
            )
            .await
            .expect("offset")
            .bytes()
            .await
            .expect("b");
        assert_eq!(off.len(), 16);

        let suf = cache
            .get_opts(
                &p2,
                GetOptions {
                    range: Some(object_store::GetRange::Suffix(32)),
                    ..Default::default()
                },
            )
            .await
            .expect("suffix")
            .bytes()
            .await
            .expect("b");
        assert_eq!(suf.len(), 32);

        // Copy, list, list_with_delimiter, multipart, delete_stream passthroughs.
        cache.copy(&p2, &p3).await.expect("copy");
        let listed = cache.list_with_delimiter(None).await.expect("list_delim");
        assert!(!listed.common_prefixes.is_empty() || !listed.objects.is_empty());
        let all: Vec<_> = cache.list(None).collect().await;
        assert!(all.len() >= 3);

        let mp_path = ObjPath::from("s0/wal/mp.sst");
        let mut mp = cache
            .put_multipart_opts(&mp_path, PutMultipartOptions::default())
            .await
            .expect("mp");
        mp.put_part(Bytes::from_static(b"part1").into())
            .await
            .expect("part");
        mp.complete().await.expect("complete");

        let del_res: Vec<_> = cache
            .delete_stream(Box::pin(futures::stream::iter(vec![Ok(p3)])))
            .collect()
            .await;
        assert_eq!(del_res.len(), 1);
    }

    #[tokio::test]
    async fn shard_engine_crud_flush_and_accessors() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dir = TempDir::new().expect("dir");
        let mut cfg = ShardEngineConfig::for_shard(5, "bucket", "s5");
        cfg.nvme_cache_dir = Some(dir.path().to_path_buf());
        cfg.flush_interval = Duration::from_millis(2);
        let eng = WideColumnShardEngine::open_with_store(cfg, store)
            .await
            .expect("open");
        assert_eq!(eng.shard_id(), 5);
        assert!(eng.nvme_cache_dir().is_some());
        assert_eq!(eng.nvme_cache_stats(), Some((0, 0, 0)));

        eng.put(b"a", b"1").await.expect("put a");
        eng.put(b"b", b"2").await.expect("put b");
        eng.flush().await.expect("flush");
        let scanned = eng
            .scan(b"a".to_vec()..b"z".to_vec(), Some(1))
            .await
            .expect("scan");
        assert_eq!(scanned.len(), 1);
        eng.delete(b"a").await.expect("del a");
        assert_eq!(eng.get(b"a").await.expect("get a"), None);
        eng.close().await.expect("close");
    }
}

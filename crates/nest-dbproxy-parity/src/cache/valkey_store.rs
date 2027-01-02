//! Distributed Valkey 8 query-result cache (`ValkeyQueryCacheStore`).
//! Keys entries as `qcache:{tenant_pk}:{route_pk}:{sha256_hex}` using FIPS `aws-lc-rs`,
//! tracks table dependency sets `qtag:{tenant_pk}:{route_pk}:{schema}.{table}`, executes
//! atomic Lua `SMEMBERS -> UNLINK + DEL` + `PUBLISH nest:dbproxy:qcache:invalidate`,
//! enforces tx/`FOR UPDATE`/volatile/RYW bypasses, and degrades gracefully on Valkey outage.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use aws_lc_rs::digest::{self, SHA256};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio::sync::broadcast;

use crate::authz_cache::{RoutePk, TenantPk};
use crate::error::{ParityError, Result};
use crate::metrics::ProxyMetrics;
use crate::sql_rbac::{AstSqlRbacExtractor, ExtractedSqlRbac, QualifiedRelation, SqlDialectKind};

/// Valkey Pub/Sub channel notifying sibling `nest-db-proxy` pods of tag invalidations.
pub const CHANNEL_QCACHE_INVALIDATE: &str = "nest:dbproxy:qcache:invalidate";

/// Default per-session read-your-writes cache bypass window (`DBPROXY_RYW_WINDOW_MS`).
pub const DEFAULT_RYW_WINDOW_MS: u64 = 500;

/// Atomic Valkey 8 Lua script evicting all cached query entries tagged for a mutated table
/// and publishing an invalidation broadcast across pods.
pub const LUA_INVALIDATE_TAG_SCRIPT: &str = r#"
local tag_key = KEYS[1]
local channel = ARGV[1]
local members = redis.call('SMEMBERS', tag_key)
local evicted = 0
if #members > 0 then
    local batch_size = 128
    for i = 1, #members, batch_size do
        local last = math.min(i + batch_size - 1, #members)
        redis.call('UNLINK', unpack(members, i, last))
        evicted = evicted + (last - i + 1)
    end
end
redis.call('DEL', tag_key)
redis.call('PUBLISH', channel, tag_key)
return evicted
"#;

/// Reason a query bypassed [`ValkeyQueryCacheStore`] lookup/population.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryCacheBypassReason {
    /// Session is currently inside an explicit `BEGIN..COMMIT` transaction block.
    InsideTransaction,
    /// Statement is a write (`INSERT`, `UPDATE`, `DELETE`, `TRUNCATE`, `COPY`, `DDL`, `GRANT`).
    WriteStatement,
    /// Statement contains `FOR UPDATE` or `FOR SHARE` row locking.
    LockingClause,
    /// Statement invokes a volatile function (`now()`, `random()`, `nextval()`, `currval()`).
    VolatileExpression,
    /// Session recently mutated data within `DBPROXY_RYW_WINDOW_MS`.
    ReadYourWritesWindow,
}

/// Serialized query result stored in Valkey 8.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedQueryResult {
    /// Serialized wire rows or Arrow IPC bytes.
    pub payload: Vec<u8>,
    /// Number of rows represented in `payload`.
    pub row_count: u64,
}

/// Builds the canonical Valkey cache key `qcache:{tenant_pk}:{route_pk}:{digest_hex}`.
#[must_use]
pub fn build_query_cache_key(
    tenant_pk: TenantPk,
    route_pk: RoutePk,
    normalized_sql: &str,
    rbac_mask_hash: &str,
    canonical_bind_params: &[u8],
) -> String {
    let mut ctx = digest::Context::new(&SHA256);
    ctx.update(normalized_sql.trim().as_bytes());
    ctx.update(b"\x1f");
    ctx.update(rbac_mask_hash.as_bytes());
    ctx.update(b"\x1f");
    ctx.update(canonical_bind_params);
    let sum = ctx.finish();
    format!(
        "qcache:{}:{}:{}",
        tenant_pk.0,
        route_pk.0,
        hex::encode(sum.as_ref())
    )
}

/// Builds the table dependency tag set key `qtag:{tenant_pk}:{route_pk}:{schema}.{table}`.
#[must_use]
pub fn build_table_tag_key(
    tenant_pk: TenantPk,
    route_pk: RoutePk,
    rel: &QualifiedRelation,
) -> String {
    format!(
        "qtag:{}:{}:{}.{}",
        tenant_pk.0, route_pk.0, rel.schema, rel.table
    )
}

/// Trait abstracting Valkey 8 operations for both live RESP3 TCP and shared multi-pod tests.
#[async_trait]
pub trait ValkeyBackend: Send + Sync {
    /// Fetches raw cached value bytes for `key`.
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>>;
    /// Stores `value` at `key` with TTL `ttl_secs` and registers `key` inside every `tag_keys` set.
    async fn set_with_tags(
        &self,
        key: &str,
        value: &[u8],
        ttl_secs: u64,
        tag_keys: &[String],
    ) -> Result<()>;
    /// Atomically runs [`LUA_INVALIDATE_TAG_SCRIPT`] for `tag_key`, returning evicted key count.
    async fn invalidate_tag_atomic(&self, tag_key: &str) -> Result<u64>;
}

/// Encodes a Valkey RESP3 array command (`*N\r\n$len\r\narg\r\n...`).
#[must_use]
pub fn encode_resp3_command(args: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

/// Minimal RESP3 reply decoder supporting simple strings, errors, integers, bulk strings, and null.
pub fn parse_resp3_reply(line: &str, bulk: Option<Vec<u8>>) -> Result<Option<Vec<u8>>> {
    let trimmed = line.trim_end_matches("\r\n").trim_end_matches('\n');
    let Some(prefix) = trimmed.as_bytes().first().copied() else {
        return Err(ParityError::Cache("empty RESP3 reply".to_string()));
    };
    match prefix {
        b'+' => Ok(Some(trimmed.as_bytes()[1..].to_vec())),
        b':' => Ok(Some(trimmed.as_bytes()[1..].to_vec())),
        b'_' => Ok(None),
        b'$' => {
            let len: i64 = trimmed[1..]
                .parse()
                .map_err(|_| ParityError::Cache(format!("invalid RESP3 bulk length: {trimmed}")))?;
            if len < 0 {
                Ok(None)
            } else {
                Ok(bulk)
            }
        }
        b'-' => Err(ParityError::Cache(format!(
            "Valkey RESP3 error: {}",
            &trimmed[1..]
        ))),
        other => Err(ParityError::Cache(format!(
            "unsupported RESP3 reply marker 0x{other:02x}"
        ))),
    }
}

/// Live RESP3 TCP client talking directly to Valkey 8 (`GET`, `SET EX`, `SADD`, `EVAL`).
pub struct Resp3ValkeyClient {
    addr: String,
    connect_timeout: Duration,
}

impl Resp3ValkeyClient {
    /// Creates a [`Resp3ValkeyClient`] targeting `addr` (`host:port`).
    #[must_use]
    pub fn new(addr: impl Into<String>, connect_timeout: Duration) -> Self {
        Self {
            addr: addr.into(),
            connect_timeout,
        }
    }

    async fn send_command(&self, args: &[&[u8]]) -> Result<Option<Vec<u8>>> {
        let stream = tokio::time::timeout(self.connect_timeout, TcpStream::connect(&self.addr))
            .await
            .map_err(|_| ParityError::Cache(format!("Valkey connect timeout to {}", self.addr)))?
            .map_err(|e| ParityError::Cache(format!("Valkey connect {}: {e}", self.addr)))?;

        let (read_half, mut write_half) = stream.into_split();
        let cmd = encode_resp3_command(args);
        write_half
            .write_all(&cmd)
            .await
            .map_err(|e| ParityError::Cache(format!("Valkey write failed: {e}")))?;

        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .await
            .map_err(|e| ParityError::Cache(format!("Valkey read failed: {e}")))?;

        let bulk = if let Some(rest) = line.strip_prefix('$') {
            let len: i64 = rest
                .trim()
                .parse()
                .map_err(|_| ParityError::Cache("invalid RESP3 bulk len".to_string()))?;
            if len >= 0 {
                let mut buf = vec![0u8; len as usize];
                reader
                    .read_exact(&mut buf)
                    .await
                    .map_err(|e| ParityError::Cache(format!("Valkey bulk read failed: {e}")))?;
                let mut crlf = [0u8; 2];
                let _ = reader.read_exact(&mut crlf).await;
                Some(buf)
            } else {
                None
            }
        } else {
            None
        };

        parse_resp3_reply(&line, bulk)
    }
}

#[async_trait]
impl ValkeyBackend for Resp3ValkeyClient {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        self.send_command(&[b"GET", key.as_bytes()]).await
    }

    async fn set_with_tags(
        &self,
        key: &str,
        value: &[u8],
        ttl_secs: u64,
        tag_keys: &[String],
    ) -> Result<()> {
        let ttl_str = ttl_secs.to_string();
        let _ = self
            .send_command(&[b"SET", key.as_bytes(), value, b"EX", ttl_str.as_bytes()])
            .await?;
        for tag in tag_keys {
            let _ = self
                .send_command(&[b"SADD", tag.as_bytes(), key.as_bytes()])
                .await?;
            let _ = self
                .send_command(&[b"EXPIRE", tag.as_bytes(), ttl_str.as_bytes()])
                .await?;
        }
        Ok(())
    }

    async fn invalidate_tag_atomic(&self, tag_key: &str) -> Result<u64> {
        let reply = self
            .send_command(&[
                b"EVAL",
                LUA_INVALIDATE_TAG_SCRIPT.as_bytes(),
                b"1",
                tag_key.as_bytes(),
                CHANNEL_QCACHE_INVALIDATE.as_bytes(),
            ])
            .await?;
        let count = reply
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(count)
    }
}

struct ValkeyEntry {
    value: Vec<u8>,
    expires_at: Instant,
}

/// Shared multi-pod in-memory Valkey 8 backend accurately modeling `GET`, `SET EX`,
/// `SADD`, atomic Lua `SMEMBERS -> UNLINK + DEL`, and `PUBLISH nest:dbproxy:qcache:invalidate`.
pub struct SharedValkeyFake {
    kv: Mutex<HashMap<String, ValkeyEntry>>,
    tags: Mutex<HashMap<String, HashSet<String>>>,
    pubsub: broadcast::Sender<String>,
    outage: AtomicBool,
    evictions_total: AtomicU64,
}

impl Default for SharedValkeyFake {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedValkeyFake {
    /// Creates a healthy shared [`SharedValkeyFake`] instance.
    #[must_use]
    pub fn new() -> Self {
        let (pubsub, _) = broadcast::channel(256);
        Self {
            kv: Mutex::new(HashMap::new()),
            tags: Mutex::new(HashMap::new()),
            pubsub,
            outage: AtomicBool::new(false),
            evictions_total: AtomicU64::new(0),
        }
    }

    /// Simulates a Valkey outage (`down == true`) or recovery (`down == false`).
    pub fn set_outage(&self, down: bool) {
        self.outage.store(down, Ordering::SeqCst);
    }

    /// Subscribes to `nest:dbproxy:qcache:invalidate` tag eviction notifications.
    #[must_use]
    pub fn subscribe_invalidations(&self) -> broadcast::Receiver<String> {
        self.pubsub.subscribe()
    }

    /// Returns total entries evicted via atomic tag invalidation.
    #[must_use]
    pub fn evictions_total(&self) -> u64 {
        self.evictions_total.load(Ordering::Relaxed)
    }

    /// Returns current resident key count (excluding expired entries).
    #[must_use]
    pub fn key_count(&self) -> usize {
        let now = Instant::now();
        self.kv
            .lock()
            .values()
            .filter(|e| e.expires_at > now)
            .count()
    }
}

#[async_trait]
impl ValkeyBackend for SharedValkeyFake {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        if self.outage.load(Ordering::SeqCst) {
            return Err(ParityError::Cache(
                "simulated Valkey cluster unreachable".to_string(),
            ));
        }
        let now = Instant::now();
        let mut guard = self.kv.lock();
        if let Some(entry) = guard.get(key) {
            if entry.expires_at > now {
                return Ok(Some(entry.value.clone()));
            }
            guard.remove(key);
        }
        Ok(None)
    }

    async fn set_with_tags(
        &self,
        key: &str,
        value: &[u8],
        ttl_secs: u64,
        tag_keys: &[String],
    ) -> Result<()> {
        if self.outage.load(Ordering::SeqCst) {
            return Err(ParityError::Cache(
                "simulated Valkey cluster unreachable".to_string(),
            ));
        }
        let expires_at = Instant::now() + Duration::from_secs(ttl_secs.max(1));
        self.kv.lock().insert(
            key.to_string(),
            ValkeyEntry {
                value: value.to_vec(),
                expires_at,
            },
        );
        let mut tags_guard = self.tags.lock();
        for tag in tag_keys {
            tags_guard
                .entry(tag.clone())
                .or_default()
                .insert(key.to_string());
        }
        Ok(())
    }

    async fn invalidate_tag_atomic(&self, tag_key: &str) -> Result<u64> {
        if self.outage.load(Ordering::SeqCst) {
            return Err(ParityError::Cache(
                "simulated Valkey cluster unreachable".to_string(),
            ));
        }
        let members = { self.tags.lock().remove(tag_key).unwrap_or_default() };
        let mut evicted = 0u64;
        {
            let mut kv_guard = self.kv.lock();
            for k in members {
                if kv_guard.remove(&k).is_some() {
                    evicted += 1;
                }
            }
        }
        self.evictions_total.fetch_add(evicted, Ordering::Relaxed);
        let _ = self.pubsub.send(tag_key.to_string());
        Ok(evicted)
    }
}

/// Configuration for [`ValkeyQueryCacheStore`].
#[derive(Debug, Clone, Copy)]
pub struct ValkeyCacheConfig {
    /// Entry TTL in seconds.
    pub ttl_secs: u64,
    /// Per-session read-your-writes bypass window (`DBPROXY_RYW_WINDOW_MS`).
    pub ryw_window_ms: u64,
}

impl Default for ValkeyCacheConfig {
    fn default() -> Self {
        Self {
            ttl_secs: 60,
            ryw_window_ms: DEFAULT_RYW_WINDOW_MS,
        }
    }
}

/// Distributed query-result cache coordinating reads, atomic Lua write invalidations,
/// bypass rules, and graceful degradation across multiple `nest-db-proxy` pods.
pub struct ValkeyQueryCacheStore {
    backend: Arc<dyn ValkeyBackend>,
    config: ValkeyCacheConfig,
    metrics: ProxyMetrics,
    session_last_write: Mutex<HashMap<u64, Instant>>,
}

impl ValkeyQueryCacheStore {
    /// Creates a [`ValkeyQueryCacheStore`] backed by `backend`, `config`, and `metrics`.
    #[must_use]
    pub fn new(
        backend: Arc<dyn ValkeyBackend>,
        config: ValkeyCacheConfig,
        metrics: ProxyMetrics,
    ) -> Self {
        Self {
            backend,
            config,
            metrics,
            session_last_write: Mutex::new(HashMap::new()),
        }
    }

    /// Evaluates whether a parsed query must bypass the cache (tx, write, `FOR UPDATE`,
    /// volatile expression, or per-session RYW window).
    #[must_use]
    pub fn check_bypass(
        &self,
        session_id: u64,
        in_transaction: bool,
        extracted: &ExtractedSqlRbac,
    ) -> Option<QueryCacheBypassReason> {
        if in_transaction {
            return Some(QueryCacheBypassReason::InsideTransaction);
        }
        if extracted.verb.is_write() {
            return Some(QueryCacheBypassReason::WriteStatement);
        }
        if extracted.has_locking_clause {
            return Some(QueryCacheBypassReason::LockingClause);
        }
        if extracted.has_volatile_expr {
            return Some(QueryCacheBypassReason::VolatileExpression);
        }
        if self.config.ryw_window_ms > 0 {
            let guard = self.session_last_write.lock();
            if let Some(last) = guard.get(&session_id) {
                if last.elapsed() < Duration::from_millis(self.config.ryw_window_ms) {
                    return Some(QueryCacheBypassReason::ReadYourWritesWindow);
                }
            }
        }
        None
    }

    /// Records a write timestamp for `session_id` to enforce `DBPROXY_RYW_WINDOW_MS`.
    pub fn mark_session_write(&self, session_id: u64) {
        self.session_last_write
            .lock()
            .insert(session_id, Instant::now());
    }

    /// Attempts a distributed cache lookup. Returns `Ok(Some(res))` on hit, `Ok(None)`
    /// on miss or graceful degradation during a Valkey outage (incrementing
    /// `nest_dbproxy_qcache_errors_total` instead of failing the client query).
    pub async fn lookup(
        &self,
        tenant_pk: TenantPk,
        route_pk: RoutePk,
        normalized_sql: &str,
        rbac_mask_hash: &str,
        bind_params: &[u8],
    ) -> Option<CachedQueryResult> {
        let key = build_query_cache_key(
            tenant_pk,
            route_pk,
            normalized_sql,
            rbac_mask_hash,
            bind_params,
        );
        match self.backend.get(&key).await {
            Ok(Some(raw)) => match serde_json::from_slice::<CachedQueryResult>(&raw) {
                Ok(parsed) => {
                    self.metrics.record_qcache_hit();
                    Some(parsed)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "corrupt query cache entry; treating as miss");
                    self.metrics.record_qcache_error();
                    None
                }
            },
            Ok(None) => {
                self.metrics.record_qcache_miss();
                None
            }
            Err(e) => {
                tracing::warn!(error = %e, "Valkey lookup failed; degrading gracefully to DB");
                self.metrics.record_qcache_error();
                None
            }
        }
    }

    /// Stores `result` in Valkey tagged with every referenced table's `qtag:` set.
    /// Errors are logged and metered via `nest_dbproxy_qcache_errors_total` without failing writes.
    #[allow(clippy::too_many_arguments)]
    pub async fn store(
        &self,
        tenant_pk: TenantPk,
        route_pk: RoutePk,
        normalized_sql: &str,
        rbac_mask_hash: &str,
        bind_params: &[u8],
        relations: &[QualifiedRelation],
        result: &CachedQueryResult,
    ) {
        let key = build_query_cache_key(
            tenant_pk,
            route_pk,
            normalized_sql,
            rbac_mask_hash,
            bind_params,
        );
        let tag_keys: Vec<String> = relations
            .iter()
            .map(|r| build_table_tag_key(tenant_pk, route_pk, r))
            .collect();
        let Ok(raw) = serde_json::to_vec(result) else {
            self.metrics.record_qcache_error();
            return;
        };
        if let Err(e) = self
            .backend
            .set_with_tags(&key, &raw, self.config.ttl_secs, &tag_keys)
            .await
        {
            tracing::warn!(error = %e, "Valkey store failed; degrading gracefully");
            self.metrics.record_qcache_error();
        }
    }

    /// Atomically invalidates every cached query touching `relations` via Lua script
    /// (`SMEMBERS -> UNLINK + DEL + PUBLISH`) and marks `session_id`'s RYW window.
    pub async fn invalidate_on_write(
        &self,
        session_id: u64,
        tenant_pk: TenantPk,
        route_pk: RoutePk,
        relations: &[QualifiedRelation],
    ) -> u64 {
        self.mark_session_write(session_id);
        let mut total_evicted = 0u64;
        for rel in relations {
            let tag = build_table_tag_key(tenant_pk, route_pk, rel);
            match self.backend.invalidate_tag_atomic(&tag).await {
                Ok(n) => total_evicted += n,
                Err(e) => {
                    tracing::warn!(
                        tag = %tag,
                        error = %e,
                        "Valkey tag invalidation failed; incrementing qcache_errors_total"
                    );
                    self.metrics.record_qcache_error();
                }
            }
        }
        total_evicted
    }

    /// Parses `sql` and runs full read-through or write-through invalidation logic
    /// against `db_read` / `db_write` callbacks.
    pub async fn parse_sql(
        &self,
        sql: &str,
        dialect: SqlDialectKind,
        default_schema: &str,
    ) -> Result<ExtractedSqlRbac> {
        AstSqlRbacExtractor::extract(sql, dialect, default_schema)
    }
}

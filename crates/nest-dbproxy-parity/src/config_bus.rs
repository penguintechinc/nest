//! Dynamic configuration bus implementing `nest.dbproxy.v1.ConfigService` and
//! Valkey Pub/Sub + bounded fallback key polling (`ConfigWatcher`) to drive
//! generation-guarded cache invalidations across proxy pods.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use nest_dataplane_proto::{require_api_version_v1, API_VERSION_V1};
use parking_lot::RwLock;
use tokio::sync::broadcast;
use tonic::{Request, Response, Status};

use crate::error::{ParityError, Result};

/// Generated Protobuf and Tonic gRPC types for `nest.dbproxy.v1.ConfigService`.
pub mod dbproxy_v1 {
    tonic::include_proto!("nest.dbproxy.v1");
}

use dbproxy_v1::config_service_server::{ConfigService, ConfigServiceServer};
use dbproxy_v1::{
    GetConfigRequest, GetConfigResponse, GetStatusRequest, GetStatusResponse, ReloadConfigRequest,
    ReloadConfigResponse, SetConfigRequest, SetConfigResponse,
};

/// Default Valkey key prefix matching `DBPROXY_REDIS_PREFIX`.
pub const DEFAULT_REDIS_PREFIX: &str = "nest:dbproxy";

/// Valkey Pub/Sub channel carrying route/security/cache configuration updates.
pub const CHANNEL_CONFIG_UPDATED: &str = "nest:dbproxy:config:updated";

/// Valkey Pub/Sub channel carrying fine-grained SQL RBAC policy updates.
pub const CHANNEL_POLICY_UPDATED: &str = "nest:dbproxy:policy:updated";

/// Required OIDC scope for mutating or reading `ConfigService`.
pub const REQUIRED_CONFIG_SCOPE: &str = "dbproxy:admin";

/// Allowed SPIFFE URI prefix for control-plane callers (`hub-api` / `svc-database`).
pub const ALLOWED_SPIFFE_PREFIX: &str = "spiffe://penguintech.io/";

/// Metadata header carrying verified peer SPIFFE URI (populated by mTLS layer).
pub const HEADER_PEER_SPIFFE_ID: &str = "x-nest-spiffe-id";

/// Metadata header carrying space-delimited verified OIDC scopes.
pub const HEADER_OIDC_SCOPES: &str = "x-nest-oidc-scopes";

/// Allowed top-level `config_key` values per `CONFIG_CONTRACT.md`.
pub const VALID_CONFIG_KEYS: &[&str] = &["routes", "security", "blocking", "cache", "policies"];

/// Configuration change event broadcast over Pub/Sub or emitted by `SetConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigUpdateEvent {
    /// Channel name (`nest:dbproxy:config:updated` or `nest:dbproxy:policy:updated`).
    pub channel: String,
    /// Section or key updated (e.g. `"routes"`, `"security"`, `"policies"`, or `"*"`).
    pub config_key: String,
    /// Optional canonical tenant UUID targeted by this update (if scoped).
    pub tenant_uuid: Option<String>,
}

/// Callback invoked whenever configuration or RBAC policy changes occur.
pub trait ConfigInvalidationSink: Send + Sync {
    /// Handles a configuration or policy invalidation event synchronously.
    fn on_config_event(&self, event: &ConfigUpdateEvent);
}

/// Backing store for proxy configuration blobs (`routes`, `security`, `blocking`, `cache`, `policies`).
#[async_trait]
pub trait ConfigStore: Send + Sync {
    /// Reads raw JSON bytes for `config_key` (or combined snapshot when `config_key` is empty).
    async fn get_config(&self, config_key: &str) -> Result<Vec<u8>>;
    /// Writes validated JSON bytes for `config_key` and returns the new monotonic version.
    async fn set_config(&self, config_key: &str, data: Vec<u8>) -> Result<u64>;
    /// Lists current monotonic versions of all stored keys for bounded fallback polling.
    async fn key_versions(&self) -> Result<HashMap<String, u64>>;
}

/// In-memory thread-safe [`ConfigStore`] paired with a Pub/Sub broadcast channel.
pub struct InMemoryConfigStore {
    inner: RwLock<HashMap<String, (u64, Vec<u8>)>>,
    events: broadcast::Sender<ConfigUpdateEvent>,
}

impl Default for InMemoryConfigStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryConfigStore {
    /// Creates an empty [`InMemoryConfigStore`] with a 256-slot event channel.
    #[must_use]
    pub fn new() -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            inner: RwLock::new(HashMap::new()),
            events,
        }
    }

    /// Subscribes to configuration/policy invalidation events emitted on writes.
    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<ConfigUpdateEvent> {
        self.events.subscribe()
    }

    /// Publishes an explicit [`ConfigUpdateEvent`] (e.g. `nest:dbproxy:policy:updated`).
    pub fn publish_event(&self, event: ConfigUpdateEvent) {
        let _ = self.events.send(event);
    }
}

#[async_trait]
impl ConfigStore for InMemoryConfigStore {
    async fn get_config(&self, config_key: &str) -> Result<Vec<u8>> {
        let guard = self.inner.read();
        if config_key.is_empty() {
            let mut combined = serde_json::Map::new();
            for (k, (_, v)) in guard.iter() {
                let val: serde_json::Value =
                    serde_json::from_slice(v).unwrap_or(serde_json::Value::Null);
                combined.insert(k.clone(), val);
            }
            serde_json::to_vec(&serde_json::Value::Object(combined))
                .map_err(|e| ParityError::Backend(format!("config json serialize: {e}")))
        } else {
            guard
                .get(config_key)
                .map(|(_, v)| v.clone())
                .ok_or_else(|| ParityError::NotFound(format!("config_key {config_key:?} not set")))
        }
    }

    async fn set_config(&self, config_key: &str, data: Vec<u8>) -> Result<u64> {
        let next_ver = {
            let mut guard = self.inner.write();
            let ver = guard
                .get(config_key)
                .map(|(v, _)| v.saturating_add(1))
                .unwrap_or(1);
            guard.insert(config_key.to_string(), (ver, data));
            ver
        };
        let channel = if config_key == "policies" {
            CHANNEL_POLICY_UPDATED
        } else {
            CHANNEL_CONFIG_UPDATED
        };
        let _ = self.events.send(ConfigUpdateEvent {
            channel: channel.to_string(),
            config_key: config_key.to_string(),
            tenant_uuid: None,
        });
        Ok(next_ver)
    }

    async fn key_versions(&self) -> Result<HashMap<String, u64>> {
        let guard = self.inner.read();
        Ok(guard.iter().map(|(k, (v, _))| (k.clone(), *v)).collect())
    }
}

/// Live runtime counters exposed via `ConfigService::GetStatus`.
#[derive(Debug)]
pub struct ProxyRuntimeStatus {
    /// Currently open client connections.
    pub active_connections: AtomicI64,
    /// Total client connections accepted since boot.
    pub total_connections: AtomicI64,
    /// Total queries processed by the proxy.
    pub queries_processed: AtomicI64,
    /// Total queries blocked by RBAC or security guards.
    pub queries_blocked: AtomicI64,
    started_at: Instant,
}

impl Default for ProxyRuntimeStatus {
    fn default() -> Self {
        Self::new()
    }
}

impl ProxyRuntimeStatus {
    /// Creates zeroed runtime status counters anchored to the current instant.
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_connections: AtomicI64::new(0),
            total_connections: AtomicI64::new(0),
            queries_processed: AtomicI64::new(0),
            queries_blocked: AtomicI64::new(0),
            started_at: Instant::now(),
        }
    }

    /// Returns elapsed uptime in whole seconds.
    #[must_use]
    pub fn uptime_secs(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }
}

/// Tonic gRPC implementation of `nest.dbproxy.v1.ConfigService`.
/// Enforces `api_version == "v1"`, SPIFFE mTLS identity prefix, and `dbproxy:admin` scope.
pub struct ConfigServiceImpl {
    store: Arc<dyn ConfigStore>,
    sinks: RwLock<Vec<Arc<dyn ConfigInvalidationSink>>>,
    runtime: Arc<ProxyRuntimeStatus>,
    spiffe_prefix: String,
}

impl ConfigServiceImpl {
    /// Creates a new [`ConfigServiceImpl`] backed by `store` and `runtime`.
    #[must_use]
    pub fn new(store: Arc<dyn ConfigStore>, runtime: Arc<ProxyRuntimeStatus>) -> Self {
        Self {
            store,
            sinks: RwLock::new(Vec::new()),
            runtime,
            spiffe_prefix: ALLOWED_SPIFFE_PREFIX.to_string(),
        }
    }

    /// Registers an invalidation sink notified synchronously on `SetConfig` and `ReloadConfig`.
    pub fn register_sink(&self, sink: Arc<dyn ConfigInvalidationSink>) {
        self.sinks.write().push(sink);
    }

    /// Wraps this service into a Tonic [`ConfigServiceServer`].
    #[must_use]
    pub fn into_server(self) -> ConfigServiceServer<Self> {
        ConfigServiceServer::new(self)
    }

    fn verify_admin_caller<T>(&self, req: &Request<T>) -> std::result::Result<(), Status> {
        let spiffe = req
            .metadata()
            .get(HEADER_PEER_SPIFFE_ID)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                Status::unauthenticated("missing verified SPIFFE mTLS identity header")
            })?;
        if !spiffe.starts_with(&self.spiffe_prefix) || spiffe.len() <= self.spiffe_prefix.len() {
            return Err(Status::permission_denied(format!(
                "SPIFFE identity {spiffe:?} not permitted for ConfigService"
            )));
        }

        let scopes_raw = req
            .metadata()
            .get(HEADER_OIDC_SCOPES)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| Status::permission_denied("missing OIDC scopes metadata"))?;
        let has_admin = scopes_raw
            .split_whitespace()
            .any(|s| s == REQUIRED_CONFIG_SCOPE || s == "*:admin");
        if !has_admin {
            return Err(Status::permission_denied(format!(
                "ConfigService requires scope {REQUIRED_CONFIG_SCOPE:?}"
            )));
        }
        Ok(())
    }

    fn notify_sinks(&self, event: &ConfigUpdateEvent) {
        let sinks: Vec<Arc<dyn ConfigInvalidationSink>> = self.sinks.read().clone();
        for sink in sinks {
            sink.on_config_event(event);
        }
    }
}

#[tonic::async_trait]
impl ConfigService for ConfigServiceImpl {
    async fn get_config(
        &self,
        request: Request<GetConfigRequest>,
    ) -> std::result::Result<Response<GetConfigResponse>, Status> {
        self.verify_admin_caller(&request)?;
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;

        if !req.config_key.is_empty() && !VALID_CONFIG_KEYS.contains(&req.config_key.as_str()) {
            return Err(Status::invalid_argument(format!(
                "unknown config_key {:?}",
                req.config_key
            )));
        }

        match self.store.get_config(&req.config_key).await {
            Ok(data) => Ok(Response::new(GetConfigResponse {
                api_version: API_VERSION_V1.to_string(),
                status: "success".to_string(),
                error_message: String::new(),
                config_data: data,
            })),
            Err(ParityError::NotFound(msg)) => Ok(Response::new(GetConfigResponse {
                api_version: API_VERSION_V1.to_string(),
                status: "error".to_string(),
                error_message: msg,
                config_data: Vec::new(),
            })),
            Err(err) => Err(err.into()),
        }
    }

    async fn set_config(
        &self,
        request: Request<SetConfigRequest>,
    ) -> std::result::Result<Response<SetConfigResponse>, Status> {
        self.verify_admin_caller(&request)?;
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;

        if !VALID_CONFIG_KEYS.contains(&req.config_key.as_str()) {
            return Err(Status::invalid_argument(format!(
                "unsupported config_key {:?}",
                req.config_key
            )));
        }
        let parsed: serde_json::Value = serde_json::from_slice(&req.config_data)
            .map_err(|e| Status::invalid_argument(format!("invalid JSON config_data: {e}")))?;

        let scoped_tenant = parsed
            .get("tenant_uuid")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);

        self.store
            .set_config(&req.config_key, req.config_data)
            .await
            .map_err(Status::from)?;

        let channel = if req.config_key == "policies" {
            CHANNEL_POLICY_UPDATED
        } else {
            CHANNEL_CONFIG_UPDATED
        };
        let event = ConfigUpdateEvent {
            channel: channel.to_string(),
            config_key: req.config_key,
            tenant_uuid: scoped_tenant,
        };
        self.notify_sinks(&event);

        tracing::info!(
            channel = %event.channel,
            config_key = %event.config_key,
            "ConfigService::SetConfig applied and cache invalidated"
        );

        Ok(Response::new(SetConfigResponse {
            api_version: API_VERSION_V1.to_string(),
            status: "success".to_string(),
            error_message: String::new(),
        }))
    }

    async fn reload_config(
        &self,
        request: Request<ReloadConfigRequest>,
    ) -> std::result::Result<Response<ReloadConfigResponse>, Status> {
        self.verify_admin_caller(&request)?;
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;

        let event = ConfigUpdateEvent {
            channel: CHANNEL_CONFIG_UPDATED.to_string(),
            config_key: "*".to_string(),
            tenant_uuid: None,
        };
        self.notify_sinks(&event);

        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        Ok(Response::new(ReloadConfigResponse {
            api_version: API_VERSION_V1.to_string(),
            status: "success".to_string(),
            error_message: String::new(),
            reload_timestamp: ts.to_string(),
        }))
    }

    async fn get_status(
        &self,
        request: Request<GetStatusRequest>,
    ) -> std::result::Result<Response<GetStatusResponse>, Status> {
        self.verify_admin_caller(&request)?;
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;

        Ok(Response::new(GetStatusResponse {
            api_version: API_VERSION_V1.to_string(),
            status: "healthy".to_string(),
            active_connections: self.runtime.active_connections.load(Ordering::Relaxed),
            total_connections: self.runtime.total_connections.load(Ordering::Relaxed),
            queries_processed: self.runtime.queries_processed.load(Ordering::Relaxed),
            queries_blocked: self.runtime.queries_blocked.load(Ordering::Relaxed),
            uptime_seconds: self.runtime.uptime_secs().to_string(),
        }))
    }
}

/// Dynamic Valkey Pub/Sub + bounded fallback key watcher driving cache invalidations.
#[async_trait]
pub trait ConfigWatcher: Send + Sync {
    /// Returns the Pub/Sub channels subscribed by this watcher.
    fn subscribed_channels(&self) -> Vec<String>;
    /// Runs one bounded poll pass checking stored key versions and emitting invalidations.
    async fn poll_once(&self) -> Result<usize>;
}

/// Watcher combining Valkey Pub/Sub channels (`nest:dbproxy:config:updated`,
/// `nest:dbproxy:policy:updated`) with bounded fallback key-version polling.
pub struct ValkeyPubSubConfigWatcher {
    prefix: String,
    store: Arc<dyn ConfigStore>,
    sink: Arc<dyn ConfigInvalidationSink>,
    last_versions: RwLock<HashMap<String, u64>>,
    poll_interval: Duration,
}

impl ValkeyPubSubConfigWatcher {
    /// Creates a watcher using `prefix` (default `nest:dbproxy`) and bounded `poll_interval`.
    #[must_use]
    pub fn new(
        prefix: impl Into<String>,
        store: Arc<dyn ConfigStore>,
        sink: Arc<dyn ConfigInvalidationSink>,
        poll_interval: Duration,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            store,
            sink,
            last_versions: RwLock::new(HashMap::new()),
            poll_interval: poll_interval.max(Duration::from_millis(50)),
        }
    }

    /// Returns the configured fallback poll interval.
    #[must_use]
    pub fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    /// Processes a single incoming Pub/Sub message, forwarding matching channel
    /// events to the registered invalidation sink.
    pub fn handle_pubsub_message(&self, channel: &str, payload: &str) -> bool {
        let config_ch = format!("{}:config:updated", self.prefix);
        let policy_ch = format!("{}:policy:updated", self.prefix);
        if channel != config_ch && channel != policy_ch {
            return false;
        }
        let (config_key, tenant_uuid) = if let Some((k, t)) = payload.split_once(':') {
            (k.to_string(), Some(t.to_string()))
        } else if payload.trim().is_empty() {
            ("*".to_string(), None)
        } else {
            (payload.trim().to_string(), None)
        };
        self.sink.on_config_event(&ConfigUpdateEvent {
            channel: channel.to_string(),
            config_key,
            tenant_uuid,
        });
        true
    }
}

#[async_trait]
impl ConfigWatcher for ValkeyPubSubConfigWatcher {
    fn subscribed_channels(&self) -> Vec<String> {
        vec![
            format!("{}:config:updated", self.prefix),
            format!("{}:policy:updated", self.prefix),
        ]
    }

    async fn poll_once(&self) -> Result<usize> {
        let versions = self.store.key_versions().await?;
        let changed: Vec<String> = {
            let mut prev = self.last_versions.write();
            let mut diff = Vec::new();
            for (k, v) in versions {
                let old = prev.get(&k).copied().unwrap_or(0);
                if v != old {
                    prev.insert(k.clone(), v);
                    diff.push(k);
                }
            }
            diff
        };

        let count = changed.len();
        for key in changed {
            let channel = if key == "policies" {
                format!("{}:policy:updated", self.prefix)
            } else {
                format!("{}:config:updated", self.prefix)
            };
            self.sink.on_config_event(&ConfigUpdateEvent {
                channel,
                config_key: key,
                tenant_uuid: None,
            });
        }
        Ok(count)
    }
}

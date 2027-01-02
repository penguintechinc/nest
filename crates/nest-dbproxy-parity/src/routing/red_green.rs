//! V3 Red/Green (`blue_green`) and dual-write (`multi_write`) deployment router.
//! Ports and extends Go MarchProxy's `CONFIG_CONTRACT.md` V3 schema with
//! `#[serde(alias = "red")]` on `blue`, non-blocking shadow read-diffing,
//! `best-effort` / `strict` multi-write fanout, and `FailoverShield`-guarded
//! atomic switchover plus one-command rollback.

use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};

use crate::error::{ParityError, Result};
use crate::metrics::ProxyMetrics;
use crate::rds_proxy::failover_shield::FailoverShield;

/// Active endpoint color for Red/Green (`blue_green`) routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActiveColor {
    /// Primary/legacy slot (`"blue"` or `"red"` alias).
    #[serde(alias = "red")]
    Blue,
    /// Candidate/upgrade slot (`"green"`).
    Green,
}

impl ActiveColor {
    /// Returns the opposite color for switchover or rollback.
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Self::Blue => Self::Green,
            Self::Green => Self::Blue,
        }
    }

    /// Stable label string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blue => "blue",
            Self::Green => "green",
        }
    }
}

/// Consistency policy for `multi_write` dual-write fanout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ConsistencyPolicy {
    /// Secondary write errors are logged and metered without failing the client write.
    #[default]
    BestEffort,
    /// Any secondary target failure fails the client write immediately.
    Strict,
}

/// Single backend endpoint descriptor matching `CONFIG_CONTRACT.md`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointTarget {
    /// Logical target name (`"blue"`, `"red"`, `"green"`, `"primary"`).
    pub name: String,
    /// Hostname or direct IP address.
    pub backend: String,
    /// TCP port.
    pub port: u16,
    /// Maximum pool connections for this target.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
}

impl EndpointTarget {
    /// Formats `backend:port`.
    #[must_use]
    pub fn addr(&self) -> String {
        format!("{}:{}", self.backend, self.port)
    }
}

fn default_max_connections() -> u32 {
    20
}

/// V3 Red/Green (`blue_green`) candidate primary configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedGreenConfig {
    /// Primary ("blue" or "red") endpoint target.
    #[serde(alias = "red")]
    pub blue: EndpointTarget,
    /// Candidate ("green") endpoint target.
    pub green: EndpointTarget,
    /// Currently active endpoint (`"blue"`, `"red"`, or `"green"`).
    pub active: ActiveColor,
    /// When `true`, reads execute asynchronously against the standby color and diff responses.
    #[serde(default)]
    pub shadow_read_diff: bool,
}

/// Single write target participating in `multi_write` fanout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiWriteTarget {
    /// Target logical name.
    pub name: String,
    /// Hostname or IP.
    pub backend: String,
    /// TCP port.
    pub port: u16,
    /// Connection pool cap.
    #[serde(default = "default_max_connections")]
    pub max_connections: u32,
    /// Exactly one target must be authoritative (its response is relayed to the client).
    pub authoritative: bool,
}

impl MultiWriteTarget {
    /// Formats `backend:port`.
    #[must_use]
    pub fn addr(&self) -> String {
        format!("{}:{}", self.backend, self.port)
    }
}

/// V3 `multi_write` fanout configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiWriteConfig {
    /// Whether multi-write fanout is enabled.
    pub enabled: bool,
    /// Ordered list of write targets (one authoritative, >=0 secondaries).
    pub write_targets: Vec<MultiWriteTarget>,
    /// Failure handling policy (`best-effort` or `strict`).
    #[serde(default)]
    pub consistency_policy: ConsistencyPolicy,
}

/// Top-level V3 route entry supporting backward-compatible `primary` plus optional
/// `blue_green` (alias `red_green`) and `multi_write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteV3Config {
    /// Route identifier.
    pub route_id: String,
    /// Wire protocol (`"postgresql"` or `"mysql"`).
    pub protocol: String,
    /// Canonical tenant UUID.
    pub tenant: String,
    /// Legacy single primary target (used when `blue_green` is absent).
    pub primary: EndpointTarget,
    /// Optional V3 Red/Green (`blue_green` / `red_green`) pair.
    #[serde(default, alias = "red_green")]
    pub blue_green: Option<RedGreenConfig>,
    /// Optional V3 `multi_write` fanout configuration.
    #[serde(default)]
    pub multi_write: Option<MultiWriteConfig>,
}

/// Result of executing a write across single or multi-write targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteExecutionReport {
    /// Payload returned by the authoritative write target.
    pub authoritative_response: Vec<u8>,
    /// Target name that produced the authoritative response.
    pub authoritative_target: String,
    /// Number of secondary targets that succeeded.
    pub secondaries_succeeded: usize,
    /// Number of secondary targets that failed (non-zero only under `best-effort`).
    pub secondaries_failed: usize,
}

/// Backend executor trait invoked by [`RedGreenMultiWriteRouter`].
#[async_trait]
pub trait RedGreenTargetExecutor: Send + Sync {
    /// Executes a read query on `target_addr` and returns canonical response bytes.
    async fn execute_read(&self, target_addr: &str, sql: &str) -> Result<Vec<u8>>;
    /// Executes a write query on `target_addr` and returns response bytes.
    async fn execute_write(&self, target_addr: &str, sql: &str) -> Result<Vec<u8>>;
}

/// First-class Red/Green + `multi_write` router integrated with [`FailoverShield`].
pub struct RedGreenMultiWriteRouter {
    config: RwLock<RouteV3Config>,
    shield: Arc<FailoverShield>,
    executor: Arc<dyn RedGreenTargetExecutor>,
    metrics: ProxyMetrics,
}

impl RedGreenMultiWriteRouter {
    /// Creates a [`RedGreenMultiWriteRouter`] managing `config`, `shield`, `executor`, and `metrics`.
    #[must_use]
    pub fn new(
        config: RouteV3Config,
        shield: Arc<FailoverShield>,
        executor: Arc<dyn RedGreenTargetExecutor>,
        metrics: ProxyMetrics,
    ) -> Self {
        Self {
            config: RwLock::new(config),
            shield,
            executor,
            metrics,
        }
    }

    /// Returns a snapshot of the current V3 route configuration.
    #[must_use]
    pub fn current_config(&self) -> RouteV3Config {
        self.config.read().clone()
    }

    /// Returns the currently active primary endpoint (`blue_green` active slot or legacy `primary`).
    #[must_use]
    pub fn active_primary_endpoint(&self) -> EndpointTarget {
        let cfg = self.config.read();
        match &cfg.blue_green {
            Some(bg) => match bg.active {
                ActiveColor::Blue => bg.blue.clone(),
                ActiveColor::Green => bg.green.clone(),
            },
            None => cfg.primary.clone(),
        }
    }

    /// Returns the standby endpoint when `blue_green` is configured.
    #[must_use]
    pub fn standby_endpoint(&self) -> Option<EndpointTarget> {
        let cfg = self.config.read();
        cfg.blue_green.as_ref().map(|bg| match bg.active {
            ActiveColor::Blue => bg.green.clone(),
            ActiveColor::Green => bg.blue.clone(),
        })
    }

    /// Executes a read query on the active target. When `shadow_read_diff` is enabled
    /// on `blue_green`, spawns a non-blocking shadow read on the standby target and
    /// increments `nest_dbproxy_redgreen_read_diffs_total` on any payload divergence.
    pub async fn execute_read(&self, sql: &str) -> Result<Vec<u8>> {
        let (active_addr, shadow_addr, route_id) = {
            let cfg = self.config.read();
            let active = match &cfg.blue_green {
                Some(bg) => match bg.active {
                    ActiveColor::Blue => bg.blue.addr(),
                    ActiveColor::Green => bg.green.addr(),
                },
                None => cfg.primary.addr(),
            };
            let shadow = cfg.blue_green.as_ref().and_then(|bg| {
                if bg.shadow_read_diff {
                    Some(match bg.active {
                        ActiveColor::Blue => bg.green.addr(),
                        ActiveColor::Green => bg.blue.addr(),
                    })
                } else {
                    None
                }
            });
            (active, shadow, cfg.route_id.clone())
        };

        let active_resp = self.executor.execute_read(&active_addr, sql).await?;

        if let Some(shadow_target) = shadow_addr {
            let exec = Arc::clone(&self.executor);
            let metrics = self.metrics.clone();
            let sql_owned = sql.to_string();
            let expected = active_resp.clone();
            tokio::spawn(async move {
                match exec.execute_read(&shadow_target, &sql_owned).await {
                    Ok(shadow_resp) => {
                        if shadow_resp != expected {
                            metrics.record_redgreen_read_diff(&route_id);
                            tracing::warn!(
                                route_id = %route_id,
                                shadow_target = %shadow_target,
                                "Red/Green shadow read divergence detected"
                            );
                        }
                    }
                    Err(e) => {
                        metrics.record_redgreen_read_diff(&route_id);
                        tracing::warn!(
                            route_id = %route_id,
                            shadow_target = %shadow_target,
                            error = %e,
                            "Red/Green shadow read failed"
                        );
                    }
                }
            });
        }

        Ok(active_resp)
    }

    /// Executes a write query guarded by [`FailoverShield`]. When `multi_write.enabled`
    /// is true, fans out to all targets and relays the authoritative target's response
    /// while enforcing `best-effort` vs `strict` consistency policy.
    pub async fn execute_write(&self, sql: &str) -> Result<WriteExecutionReport> {
        let shielded_primary = self.shield.acquire_primary_endpoint().await?;
        let mw_opt = { self.config.read().multi_write.clone() };

        if let Some(mw) = mw_opt.filter(|m| m.enabled) {
            return self.execute_multi_write(&mw, sql).await;
        }

        let resp = self.executor.execute_write(&shielded_primary, sql).await?;
        Ok(WriteExecutionReport {
            authoritative_response: resp,
            authoritative_target: shielded_primary,
            secondaries_succeeded: 0,
            secondaries_failed: 0,
        })
    }

    async fn execute_multi_write(
        &self,
        mw: &MultiWriteConfig,
        sql: &str,
    ) -> Result<WriteExecutionReport> {
        let auth_targets: Vec<&MultiWriteTarget> = mw
            .write_targets
            .iter()
            .filter(|t| t.authoritative)
            .collect();
        if auth_targets.len() != 1 {
            return Err(ParityError::InvalidState(format!(
                "multi_write requires exactly 1 authoritative target, found {}",
                auth_targets.len()
            )));
        }
        let auth = auth_targets[0];
        let secondaries: Vec<&MultiWriteTarget> = mw
            .write_targets
            .iter()
            .filter(|t| !t.authoritative)
            .collect();

        let auth_addr = auth.addr();
        let sec_addrs: Vec<String> = secondaries.iter().map(|t| t.addr()).collect();
        let auth_future = self.executor.execute_write(&auth_addr, sql);
        let sec_futures = sec_addrs
            .iter()
            .map(|addr| self.executor.execute_write(addr, sql));

        let (auth_res, sec_results) =
            tokio::join!(auth_future, futures::future::join_all(sec_futures));

        let authoritative_response = auth_res?;
        let mut secondaries_succeeded = 0usize;
        let mut secondaries_failed = 0usize;

        for (target, res) in secondaries.iter().zip(sec_results) {
            match res {
                Ok(_) => secondaries_succeeded += 1,
                Err(err) => {
                    secondaries_failed += 1;
                    self.metrics.record_multiwrite_secondary_error(&target.name);
                    match mw.consistency_policy {
                        ConsistencyPolicy::BestEffort => {
                            tracing::warn!(
                                target = %target.name,
                                error = %err,
                                "multi_write best-effort secondary write failed"
                            );
                        }
                        ConsistencyPolicy::Strict => {
                            return Err(ParityError::Backend(format!(
                                "multi_write strict secondary {} failed: {err}",
                                target.name
                            )));
                        }
                    }
                }
            }
        }

        Ok(WriteExecutionReport {
            authoritative_response,
            authoritative_target: auth.name.clone(),
            secondaries_succeeded,
            secondaries_failed,
        })
    }

    /// Performs a [`FailoverShield`]-guarded atomic `red/blue <-> green` switchover
    /// (or 1-command rollback) with zero dropped client connections.
    pub async fn switch_active_color(&self, target_color: ActiveColor) -> Result<EndpointTarget> {
        let new_endpoint = {
            let cfg = self.config.read();
            let bg = cfg.blue_green.as_ref().ok_or_else(|| {
                ParityError::InvalidState("route has no blue_green configuration".to_string())
            })?;
            match target_color {
                ActiveColor::Blue => bg.blue.clone(),
                ActiveColor::Green => bg.green.clone(),
            }
        };

        self.shield
            .begin_switchover(&format!("red_green switch to {}", target_color.as_str()));

        let promote_res = self.shield.complete_promotion(new_endpoint.addr()).await;
        if let Err(err) = promote_res {
            let fallback = self.active_primary_endpoint().addr();
            let _ = self.shield.complete_promotion(fallback).await;
            return Err(err);
        }

        {
            let mut cfg = self.config.write();
            if let Some(bg) = cfg.blue_green.as_mut() {
                bg.active = target_color;
            }
            if let Some(mw) = cfg.multi_write.as_mut() {
                for t in &mut mw.write_targets {
                    t.authoritative = t.addr() == new_endpoint.addr();
                }
            }
        }

        tracing::info!(
            active = target_color.as_str(),
            endpoint = %new_endpoint.addr(),
            "Red/Green atomic switchover completed"
        );
        Ok(new_endpoint)
    }

    /// One-command rollback flipping active color back to `Blue` ("red").
    pub async fn rollback_to_red(&self) -> Result<EndpointTarget> {
        self.switch_active_color(ActiveColor::Blue).await
    }
}

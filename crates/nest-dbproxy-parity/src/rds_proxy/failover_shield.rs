//! DNS-bypass failover shielding (`FailoverShield`) with a bounded FIFO checkout
//! hold queue (`DBPROXY_FAILOVER_HOLD_MS` `500..=3000` default `1500`;
//! `DBPROXY_MAX_HOLD_WAITERS = 1024`) and `pg_is_in_recovery() == false` probing.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::oneshot;

use crate::error::{ParityError, Result};

/// Minimum permitted failover hold duration in milliseconds.
pub const MIN_FAILOVER_HOLD_MS: u64 = 500;

/// Default failover hold duration in milliseconds (`DBPROXY_FAILOVER_HOLD_MS`).
pub const DEFAULT_FAILOVER_HOLD_MS: u64 = 1500;

/// Maximum permitted failover hold duration in milliseconds.
pub const MAX_FAILOVER_HOLD_MS: u64 = 3000;

/// Maximum number of concurrent queued checkout waiters (`DBPROXY_MAX_HOLD_WAITERS`).
pub const DEFAULT_MAX_HOLD_WAITERS: usize = 1024;

/// Configuration for [`FailoverShield`].
#[derive(Debug, Clone, Copy)]
pub struct FailoverShieldConfig {
    /// Hold queue window clamped strictly to `500..=3000` ms.
    pub hold_ms: u64,
    /// Maximum bounded FIFO waiters before failing fast with `PG 53300` / `Status::unavailable`.
    pub max_hold_waiters: usize,
}

impl Default for FailoverShieldConfig {
    fn default() -> Self {
        Self {
            hold_ms: DEFAULT_FAILOVER_HOLD_MS,
            max_hold_waiters: DEFAULT_MAX_HOLD_WAITERS,
        }
    }
}

impl FailoverShieldConfig {
    /// Constructs a validated [`FailoverShieldConfig`] clamping `hold_ms` into `500..=3000`.
    #[must_use]
    pub fn new(hold_ms: u64, max_hold_waiters: usize) -> Self {
        Self {
            hold_ms: hold_ms.clamp(MIN_FAILOVER_HOLD_MS, MAX_FAILOVER_HOLD_MS),
            max_hold_waiters: max_hold_waiters.max(1),
        }
    }

    /// Reads `DBPROXY_FAILOVER_HOLD_MS` and `DBPROXY_MAX_HOLD_WAITERS` from env.
    #[must_use]
    pub fn from_env() -> Self {
        let hold_ms = std::env::var("DBPROXY_FAILOVER_HOLD_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_FAILOVER_HOLD_MS);
        let max_waiters = std::env::var("DBPROXY_MAX_HOLD_WAITERS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_HOLD_WAITERS);
        Self::new(hold_ms, max_waiters)
    }
}

/// Direct topology notification bypassing DNS TTL caches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopologyEvent {
    /// Kubernetes `discovery.k8s.io/v1` `EndpointSlice` ready primary IP update.
    EndpointSliceUpdate {
        /// New direct primary `ip:port` endpoint.
        primary_endpoint: String,
    },
    /// CloudNativePG `Cluster.status.currentPrimary` transition.
    CnpgCurrentPrimary {
        /// Newly promoted primary pod endpoint `ip:port`.
        primary_endpoint: String,
    },
    /// `ConfigService` / Red-Green explicit switchover event.
    ConfigPrimarySwitch {
        /// Target primary endpoint `ip:port`.
        primary_endpoint: String,
    },
    /// Current primary dropped or returned `SQLSTATE 25006` (`read_only_sql_transaction`).
    PrimaryDegraded {
        /// Diagnostic reason (e.g. `SQLSTATE 25006`).
        reason: String,
    },
}

/// Current operational phase of the failover shield.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PoolPhase {
    /// Normal active routing to `primary_endpoint`.
    Active {
        /// Direct IP/port of the writable primary.
        primary_endpoint: String,
    },
    /// Failover or switchover in progress; new checkouts pause in the bounded FIFO queue.
    SwitchingOver {
        /// Deadline after which held waiters fail with [`ParityError::FailoverTimeout`].
        deadline: Instant,
    },
}

/// Probes a candidate primary endpoint (`SELECT pg_is_in_recovery() = false` or `@@read_only = 0`).
#[async_trait]
pub trait PrimaryProber: Send + Sync {
    /// Returns `Ok(true)` only when `endpoint` is reachable and confirmed writable
    /// (`pg_is_in_recovery() == false`).
    async fn is_writable_primary(&self, endpoint: &str) -> Result<bool>;
}

/// Controllable [`PrimaryProber`] implementation for deterministic verification.
pub struct StaticPrimaryProber {
    writable: AtomicBool,
    probe_count: AtomicU64,
}

impl StaticPrimaryProber {
    /// Creates a [`StaticPrimaryProber`] with initial `writable` status.
    #[must_use]
    pub fn new(writable: bool) -> Self {
        Self {
            writable: AtomicBool::new(writable),
            probe_count: AtomicU64::new(0),
        }
    }

    /// Sets whether subsequent probes report `pg_is_in_recovery() == false`.
    pub fn set_writable(&self, writable: bool) {
        self.writable.store(writable, Ordering::SeqCst);
    }

    /// Returns how many times [`PrimaryProber::is_writable_primary`] was called.
    #[must_use]
    pub fn probe_count(&self) -> u64 {
        self.probe_count.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl PrimaryProber for StaticPrimaryProber {
    async fn is_writable_primary(&self, _endpoint: &str) -> Result<bool> {
        self.probe_count.fetch_add(1, Ordering::Relaxed);
        Ok(self.writable.load(Ordering::SeqCst))
    }
}

struct ShieldState {
    phase: PoolPhase,
    waiters: VecDeque<oneshot::Sender<Result<String>>>,
}

/// DNS-bypass failover shield holding incoming transaction checkouts in a bounded
/// FIFO queue during primary promotion or Red/Green switchover.
pub struct FailoverShield {
    config: FailoverShieldConfig,
    prober: Arc<dyn PrimaryProber>,
    state: Mutex<ShieldState>,
    held_total: AtomicU64,
    rejected_overflow_total: AtomicU64,
}

impl FailoverShield {
    /// Creates a [`FailoverShield`] initially active on `initial_primary`.
    #[must_use]
    pub fn new(
        initial_primary: impl Into<String>,
        config: FailoverShieldConfig,
        prober: Arc<dyn PrimaryProber>,
    ) -> Self {
        Self {
            config,
            prober,
            state: Mutex::new(ShieldState {
                phase: PoolPhase::Active {
                    primary_endpoint: initial_primary.into(),
                },
                waiters: VecDeque::new(),
            }),
            held_total: AtomicU64::new(0),
            rejected_overflow_total: AtomicU64::new(0),
        }
    }

    /// Returns the active primary endpoint if currently in [`PoolPhase::Active`].
    #[must_use]
    pub fn current_primary(&self) -> Option<String> {
        let guard = self.state.lock();
        match &guard.phase {
            PoolPhase::Active { primary_endpoint } => Some(primary_endpoint.clone()),
            PoolPhase::SwitchingOver { .. } => None,
        }
    }

    /// Returns the current [`PoolPhase`].
    #[must_use]
    pub fn phase(&self) -> PoolPhase {
        self.state.lock().phase.clone()
    }

    /// Returns total checkouts that waited in the hold queue.
    #[must_use]
    pub fn held_checkouts_total(&self) -> u64 {
        self.held_total.load(Ordering::Relaxed)
    }

    /// Returns total checkouts rejected because the hold queue hit `max_hold_waiters`.
    #[must_use]
    pub fn rejected_overflow_total(&self) -> u64 {
        self.rejected_overflow_total.load(Ordering::Relaxed)
    }

    /// Returns the current number of waiters queued in the hold queue.
    #[must_use]
    pub fn queued_waiters(&self) -> usize {
        self.state.lock().waiters.len()
    }

    /// Transitions the shield into [`PoolPhase::SwitchingOver`], pausing new checkouts
    /// up to `config.hold_ms` while promotion or switchover completes.
    pub fn begin_switchover(&self, reason: &str) {
        let deadline = Instant::now() + Duration::from_millis(self.config.hold_ms);
        let mut guard = self.state.lock();
        guard.phase = PoolPhase::SwitchingOver { deadline };
        tracing::info!(
            reason,
            hold_ms = self.config.hold_ms,
            "FailoverShield engaged bounded checkout hold queue"
        );
    }

    /// Applies a direct [`TopologyEvent`] (EndpointSlice / CNPG / ConfigService / `25006`).
    pub async fn handle_topology_event(&self, event: TopologyEvent) -> Result<()> {
        match event {
            TopologyEvent::PrimaryDegraded { reason } => {
                self.begin_switchover(&reason);
                Ok(())
            }
            TopologyEvent::EndpointSliceUpdate { primary_endpoint }
            | TopologyEvent::CnpgCurrentPrimary { primary_endpoint }
            | TopologyEvent::ConfigPrimarySwitch { primary_endpoint } => {
                self.complete_promotion(primary_endpoint).await
            }
        }
    }

    /// Verifies `new_primary` via [`PrimaryProber::is_writable_primary`]
    /// (`pg_is_in_recovery() == false`), flips the active endpoint atomically,
    /// and wakes all queued waiters in strict FIFO order.
    pub async fn complete_promotion(&self, new_primary: impl Into<String>) -> Result<()> {
        let endpoint = new_primary.into();
        let writable = self.prober.is_writable_primary(&endpoint).await?;
        if !writable {
            return Err(ParityError::ReadOnlyPrimary(format!(
                "candidate primary {endpoint} is still in recovery (pg_is_in_recovery() == true)"
            )));
        }

        let waiters: Vec<oneshot::Sender<Result<String>>> = {
            let mut guard = self.state.lock();
            guard.phase = PoolPhase::Active {
                primary_endpoint: endpoint.clone(),
            };
            guard.waiters.drain(..).collect()
        };

        let woke = waiters.len();
        for tx in waiters {
            let _ = tx.send(Ok(endpoint.clone()));
        }
        tracing::info!(
            primary = %endpoint,
            woke_waiters = woke,
            "FailoverShield promoted verified writable primary and resumed FIFO waiters"
        );
        Ok(())
    }

    /// Resolves the current writable primary endpoint for a transaction checkout.
    /// If a switchover is in progress, pauses in the bounded FIFO queue up to
    /// `hold_ms`, or fails fast with `53300` / `Status::unavailable` when full.
    pub async fn acquire_primary_endpoint(&self) -> Result<String> {
        let (rx, remaining) = {
            let mut guard = self.state.lock();
            match &guard.phase {
                PoolPhase::Active { primary_endpoint } => return Ok(primary_endpoint.clone()),
                PoolPhase::SwitchingOver { deadline } => {
                    if guard.waiters.len() >= self.config.max_hold_waiters {
                        self.rejected_overflow_total.fetch_add(1, Ordering::Relaxed);
                        return Err(ParityError::TooManyConnections(format!(
                            "failover hold queue full ({}/{})",
                            guard.waiters.len(),
                            self.config.max_hold_waiters
                        )));
                    }
                    let rem = deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(ParityError::FailoverTimeout(
                            "failover hold deadline already elapsed".to_string(),
                        ));
                    }
                    let (tx, rx) = oneshot::channel();
                    guard.waiters.push_back(tx);
                    self.held_total.fetch_add(1, Ordering::Relaxed);
                    (rx, rem)
                }
            }
        };

        match tokio::time::timeout(remaining, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(ParityError::FailoverTimeout(
                "failover hold channel closed before promotion".to_string(),
            )),
            Err(_) => Err(ParityError::FailoverTimeout(format!(
                "no writable primary ready within {} ms hold window",
                self.config.hold_ms
            ))),
        }
    }
}

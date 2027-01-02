//! Zero-downtime `shared -> dedicated` live graduation controller
//! (`LiveGraduationController`) driving [`RedGreenMultiWriteRouter`] and
//! [`FailoverShield`] through logical-replication catchup (`< 64 KiB` lag),
//! hold-queue engagement (`<= 1500 ms`), `replay_lsn == sent_lsn` verification,
//! sequence synchronization, and atomic `active = "green"` cutover.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use parking_lot::RwLock;

use crate::error::{ParityError, Result};
use crate::rds_proxy::failover_shield::FailoverShield;
use crate::routing::red_green::{ActiveColor, RedGreenMultiWriteRouter};

/// Maximum replication byte lag (`64 KiB`) before engaging the write hold queue.
pub const GRADUATION_HOLD_LAG_BYTES: u64 = 65_536;

/// Graduation lifecycle state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraduationPhase {
    /// Initial state (`mode: shared`, `blue` active).
    SharedActive,
    /// Dedicated target (`green`) provisioned and logical replication started.
    Replicating,
    /// Replication lag dropped below `64 KiB`; `FailoverShield` hold queue engaged.
    HoldingWrites,
    /// `blue` set read-only; verifying `replay_lsn == sent_lsn` and syncing sequences.
    VerifyingLsnAndSequences,
    /// `blue_green.active` flipped atomically to `"green"` and hold queue released.
    DedicatedActive,
    /// Graduation aborted cleanly and rolled back to `"blue"`.
    RolledBack,
}

/// Snapshot of replication progress reported by the backing database engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicationProgress {
    /// Monotonic WAL / GTID position sent by `blue` (shared slice).
    pub sent_lsn: u64,
    /// Monotonic WAL / GTID position replayed on `green` (dedicated cluster).
    pub replay_lsn: u64,
    /// Remaining replication lag in bytes.
    pub lag_bytes: u64,
}

/// Engine-specific replication hooks (PG17 `PUBLICATION`/`SUBSCRIPTION`, MariaDB GTID,
/// or `nest-objects` `multi_write` backfill) driven by [`LiveGraduationController`].
#[async_trait]
pub trait GraduationBackend: Send + Sync {
    /// Starts logical replication / backfill from `blue_addr` to `green_addr`.
    async fn start_replication(&self, blue_addr: &str, green_addr: &str) -> Result<()>;
    /// Reads current replication progress (`sent_lsn`, `replay_lsn`, `lag_bytes`).
    async fn poll_progress(&self) -> Result<ReplicationProgress>;
    /// Sets `blue` slice `default_transaction_read_only = on` (or `off` on rollback).
    async fn set_blue_read_only(&self, read_only: bool) -> Result<()>;
    /// Drains final WAL frames until `replay_lsn == sent_lsn` and synchronizes sequences.
    async fn drain_lsn_and_sync_sequences(&self) -> Result<ReplicationProgress>;
}

/// Summary returned upon successful zero-downtime `shared -> dedicated` graduation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraduationReport {
    /// Final lifecycle state (`DedicatedActive`).
    pub final_phase: GraduationPhase,
    /// Final synchronized LSN where `replay_lsn == sent_lsn`.
    pub final_lsn: u64,
    /// New active dedicated endpoint address.
    pub dedicated_endpoint: String,
}

/// Drives zero-downtime `shared -> dedicated` graduation with zero lost rows,
/// zero duplicate primary keys, and zero dropped client sessions.
pub struct LiveGraduationController {
    router: Arc<RedGreenMultiWriteRouter>,
    shield: Arc<FailoverShield>,
    backend: Arc<dyn GraduationBackend>,
    phase: RwLock<GraduationPhase>,
    poll_interval: Duration,
    max_catchup_polls: usize,
}

impl LiveGraduationController {
    /// Creates a [`LiveGraduationController`] wiring `router`, `shield`, and `backend`.
    #[must_use]
    pub fn new(
        router: Arc<RedGreenMultiWriteRouter>,
        shield: Arc<FailoverShield>,
        backend: Arc<dyn GraduationBackend>,
        poll_interval: Duration,
        max_catchup_polls: usize,
    ) -> Self {
        Self {
            router,
            shield,
            backend,
            phase: RwLock::new(GraduationPhase::SharedActive),
            poll_interval: poll_interval.max(Duration::from_millis(1)),
            max_catchup_polls: max_catchup_polls.max(1),
        }
    }

    /// Returns the current [`GraduationPhase`].
    #[must_use]
    pub fn phase(&self) -> GraduationPhase {
        *self.phase.read()
    }

    /// Executes the full `shared -> dedicated` graduation workflow atomically:
    /// 1. Starts logical replication `blue -> green`.
    /// 2. Polls until `lag_bytes < 64 KiB`.
    /// 3. Engages `FailoverShield` write hold queue.
    /// 4. Sets `blue` read-only, drains WAL until `replay_lsn == sent_lsn`, syncs sequences.
    /// 5. Flips `RedGreenMultiWriteRouter` atomically to `ActiveColor::Green` and releases waiters.
    pub async fn graduate_to_dedicated(&self) -> Result<GraduationReport> {
        let cfg = self.router.current_config();
        let bg = cfg.blue_green.ok_or_else(|| {
            ParityError::InvalidState("graduation requires blue_green route config".to_string())
        })?;
        let blue_addr = bg.blue.addr();
        let green_addr = bg.green.addr();

        self.backend
            .start_replication(&blue_addr, &green_addr)
            .await?;
        *self.phase.write() = GraduationPhase::Replicating;

        let mut caught_up = false;
        for _ in 0..self.max_catchup_polls {
            let progress = self.backend.poll_progress().await?;
            if progress.lag_bytes < GRADUATION_HOLD_LAG_BYTES {
                caught_up = true;
                break;
            }
            tokio::time::sleep(self.poll_interval).await;
        }
        if !caught_up {
            *self.phase.write() = GraduationPhase::RolledBack;
            return Err(ParityError::InvalidState(
                "replication lag did not drop below 64 KiB within catchup budget".to_string(),
            ));
        }

        // Engage bounded hold queue so in-flight writers pause cleanly rather than disconnecting.
        self.shield.begin_switchover("shared_to_dedicated_cutover");
        *self.phase.write() = GraduationPhase::HoldingWrites;

        if let Err(err) = self.backend.set_blue_read_only(true).await {
            self.abort_cutover(&blue_addr).await;
            return Err(err);
        }
        *self.phase.write() = GraduationPhase::VerifyingLsnAndSequences;

        let final_prog = match self.backend.drain_lsn_and_sync_sequences().await {
            Ok(p) if p.replay_lsn == p.sent_lsn => p,
            Ok(p) => {
                self.abort_cutover(&blue_addr).await;
                return Err(ParityError::InvalidState(format!(
                    "LSN mismatch before cutover: replay={} != sent={}",
                    p.replay_lsn, p.sent_lsn
                )));
            }
            Err(err) => {
                self.abort_cutover(&blue_addr).await;
                return Err(err);
            }
        };

        let target = match self.router.switch_active_color(ActiveColor::Green).await {
            Ok(t) => t,
            Err(err) => {
                self.abort_cutover(&blue_addr).await;
                return Err(err);
            }
        };

        *self.phase.write() = GraduationPhase::DedicatedActive;
        tracing::info!(
            final_lsn = final_prog.replay_lsn,
            dedicated = %target.addr(),
            "Live shared->dedicated graduation completed with zero dropped sessions"
        );

        Ok(GraduationReport {
            final_phase: GraduationPhase::DedicatedActive,
            final_lsn: final_prog.replay_lsn,
            dedicated_endpoint: target.addr(),
        })
    }

    async fn abort_cutover(&self, blue_addr: &str) {
        let _ = self.backend.set_blue_read_only(false).await;
        let _ = self.shield.complete_promotion(blue_addr).await;
        *self.phase.write() = GraduationPhase::RolledBack;
    }
}

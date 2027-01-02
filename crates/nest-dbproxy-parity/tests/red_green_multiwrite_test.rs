//! Task 28 verification: V3 Red/Green (`#[serde(alias = "red")]` on `blue`),
//! non-blocking shadow read-diffing (`nest_dbproxy_redgreen_read_diffs_total`),
//! `multi_write` (`best-effort` & `strict`), `FailoverShield`-guarded atomic
//! `red <-> green` switchover + 1-command rollback, and `LiveGraduationController`
//! 100-write concurrent loop asserting 0 lost rows, 0 duplicate PKs, and 0 dropped sessions.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use nest_dbproxy_parity::graduation::{
    GraduationBackend, GraduationPhase, LiveGraduationController, ReplicationProgress,
};
use nest_dbproxy_parity::metrics::ProxyMetrics;
use nest_dbproxy_parity::rds_proxy::failover_shield::{
    FailoverShield, FailoverShieldConfig, StaticPrimaryProber,
};
use nest_dbproxy_parity::routing::red_green::{
    ActiveColor, ConsistencyPolicy, EndpointTarget, MultiWriteConfig, MultiWriteTarget,
    RedGreenConfig, RedGreenMultiWriteRouter, RedGreenTargetExecutor, RouteV3Config,
};
use parking_lot::Mutex;

struct MockClusterExecutor {
    read_responses: Mutex<HashMap<String, Vec<u8>>>,
    failing_targets: Mutex<BTreeSet<String>>,
    writes_by_target: Mutex<HashMap<String, Vec<String>>>,
}

impl MockClusterExecutor {
    fn new() -> Self {
        Self {
            read_responses: Mutex::new(HashMap::new()),
            failing_targets: Mutex::new(BTreeSet::new()),
            writes_by_target: Mutex::new(HashMap::new()),
        }
    }

    fn set_read(&self, addr: &str, payload: &[u8]) {
        self.read_responses
            .lock()
            .insert(addr.to_string(), payload.to_vec());
    }

    fn set_failing(&self, addr: &str, failing: bool) {
        let mut g = self.failing_targets.lock();
        if failing {
            g.insert(addr.to_string());
        } else {
            g.remove(addr);
        }
    }
}

#[async_trait]
impl RedGreenTargetExecutor for MockClusterExecutor {
    async fn execute_read(
        &self,
        target_addr: &str,
        _sql: &str,
    ) -> nest_dbproxy_parity::Result<Vec<u8>> {
        if self.failing_targets.lock().contains(target_addr) {
            return Err(nest_dbproxy_parity::ParityError::Backend(format!(
                "read target {target_addr} unavailable"
            )));
        }
        Ok(self
            .read_responses
            .lock()
            .get(target_addr)
            .cloned()
            .unwrap_or_default())
    }

    async fn execute_write(
        &self,
        target_addr: &str,
        sql: &str,
    ) -> nest_dbproxy_parity::Result<Vec<u8>> {
        if self.failing_targets.lock().contains(target_addr) {
            return Err(nest_dbproxy_parity::ParityError::Backend(format!(
                "write target {target_addr} unavailable"
            )));
        }
        self.writes_by_target
            .lock()
            .entry(target_addr.to_string())
            .or_default()
            .push(sql.to_string());
        Ok(format!("ACK:{target_addr}:{sql}").into_bytes())
    }
}

#[tokio::test]
async fn v3_red_green_serde_alias_shadow_diff_multiwrite_and_instant_rollback() {
    // Verify V3 JSON deserializes `red` alias on `blue`, `red_green`, and `active: "red"`.
    let raw_json = r#"{
        "route_id": "orders-v3",
        "protocol": "postgresql",
        "tenant": "0193f8a2-7c11-7000-8000-4a91c0ffee99",
        "primary": { "name": "legacy", "backend": "10.0.1.1", "port": 5432, "max_connections": 20 },
        "red_green": {
            "red": { "name": "red", "backend": "10.0.1.10", "port": 5432, "max_connections": 20 },
            "green": { "name": "green", "backend": "10.0.1.20", "port": 5432, "max_connections": 20 },
            "active": "red",
            "shadow_read_diff": true
        },
        "multi_write": {
            "enabled": true,
            "consistency_policy": "best-effort",
            "write_targets": [
                { "name": "red", "backend": "10.0.1.10", "port": 5432, "max_connections": 20, "authoritative": true },
                { "name": "green", "backend": "10.0.1.20", "port": 5432, "max_connections": 20, "authoritative": false }
            ]
        }
    }"#;
    let cfg: RouteV3Config = serde_json::from_str(raw_json).expect("deserialize V3 red/green");
    assert_eq!(
        cfg.blue_green.as_ref().expect("bg").active,
        ActiveColor::Blue
    );
    assert_eq!(
        cfg.blue_green.as_ref().expect("bg").blue.addr(),
        "10.0.1.10:5432"
    );

    let metrics = ProxyMetrics::local();
    let exec = Arc::new(MockClusterExecutor::new());
    exec.set_read("10.0.1.10:5432", b"row=v1");
    exec.set_read("10.0.1.20:5432", b"row=v2-drift");

    let shield = Arc::new(FailoverShield::new(
        "10.0.1.10:5432",
        FailoverShieldConfig::new(1500, 1024),
        Arc::new(StaticPrimaryProber::new(true)),
    ));
    let router = RedGreenMultiWriteRouter::new(cfg, shield.clone(), exec.clone(), metrics.clone());

    // Non-blocking shadow read-diffing detects drift and increments metric.
    let read_val = router.execute_read("SELECT v FROM t").await.expect("read");
    assert_eq!(read_val, b"row=v1");
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        metrics.redgreen_read_diffs_total(),
        1,
        "shadow read drift must increment nest_dbproxy_redgreen_read_diffs_total"
    );

    // multi_write best-effort: secondary failure logged & metered, client write still succeeds.
    exec.set_failing("10.0.1.20:5432", true);
    let report = router
        .execute_write("INSERT INTO t VALUES (1)")
        .await
        .expect("best-effort must survive secondary failure");
    assert_eq!(report.authoritative_target, "red");
    assert_eq!(report.secondaries_failed, 1);
    assert_eq!(metrics.multiwrite_secondary_errors_total(), 1);
    exec.set_failing("10.0.1.20:5432", false);

    // Atomic red -> green switchover and 1-command rollback back to red.
    let promoted = router
        .switch_active_color(ActiveColor::Green)
        .await
        .expect("switch to green");
    assert_eq!(promoted.addr(), "10.0.1.20:5432");
    assert_eq!(router.active_primary_endpoint().addr(), "10.0.1.20:5432");
    assert_eq!(
        router.standby_endpoint().expect("standby").addr(),
        "10.0.1.10:5432"
    );

    let rolled = router.rollback_to_red().await.expect("rollback to red");
    assert_eq!(rolled.addr(), "10.0.1.10:5432");
    assert_eq!(router.active_primary_endpoint().addr(), "10.0.1.10:5432");

    // Strict mode: secondary failure rejects client write immediately.
    let strict_cfg = RouteV3Config {
        route_id: "orders-strict".to_string(),
        protocol: "postgresql".to_string(),
        tenant: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
        primary: EndpointTarget {
            name: "red".to_string(),
            backend: "10.0.2.10".to_string(),
            port: 5432,
            max_connections: 20,
        },
        blue_green: None,
        multi_write: Some(MultiWriteConfig {
            enabled: true,
            consistency_policy: ConsistencyPolicy::Strict,
            write_targets: vec![
                MultiWriteTarget {
                    name: "red".to_string(),
                    backend: "10.0.2.10".to_string(),
                    port: 5432,
                    max_connections: 20,
                    authoritative: true,
                },
                MultiWriteTarget {
                    name: "green".to_string(),
                    backend: "10.0.2.20".to_string(),
                    port: 5432,
                    max_connections: 20,
                    authoritative: false,
                },
            ],
        }),
    };
    let strict_shield = Arc::new(FailoverShield::new(
        "10.0.2.10:5432",
        FailoverShieldConfig::new(1500, 1024),
        Arc::new(StaticPrimaryProber::new(true)),
    ));
    exec.set_failing("10.0.2.20:5432", true);
    let strict_router = RedGreenMultiWriteRouter::new(strict_cfg, strict_shield, exec, metrics);
    assert!(
        strict_router
            .execute_write("INSERT INTO t VALUES (2)")
            .await
            .is_err(),
        "strict mode must reject write when any secondary fails"
    );
}

struct SimulatedPgGraduation {
    blue_addr: String,
    green_addr: String,
    blue_rows: Mutex<Vec<u64>>,
    green_rows: Mutex<Vec<u64>>,
    blue_read_only: AtomicBool,
    polls: AtomicU64,
    force_lsn_mismatch: AtomicBool,
}

impl SimulatedPgGraduation {
    fn new(blue_addr: &str, green_addr: &str) -> Self {
        Self {
            blue_addr: blue_addr.to_string(),
            green_addr: green_addr.to_string(),
            blue_rows: Mutex::new(Vec::new()),
            green_rows: Mutex::new(Vec::new()),
            blue_read_only: AtomicBool::new(false),
            polls: AtomicU64::new(0),
            force_lsn_mismatch: AtomicBool::new(false),
        }
    }

    fn replicate_delta(&self) {
        let blue_snapshot = self.blue_rows.lock().clone();
        let mut green = self.green_rows.lock();
        for pk in blue_snapshot {
            if !green.contains(&pk) {
                green.push(pk);
            }
        }
    }
}

#[async_trait]
impl RedGreenTargetExecutor for SimulatedPgGraduation {
    async fn execute_read(
        &self,
        target_addr: &str,
        _sql: &str,
    ) -> nest_dbproxy_parity::Result<Vec<u8>> {
        let count = if target_addr == self.blue_addr {
            self.blue_rows.lock().len()
        } else {
            self.green_rows.lock().len()
        };
        Ok(count.to_string().into_bytes())
    }

    async fn execute_write(
        &self,
        target_addr: &str,
        sql: &str,
    ) -> nest_dbproxy_parity::Result<Vec<u8>> {
        let pk: u64 = sql
            .strip_prefix("INSERT:")
            .and_then(|s| s.parse().ok())
            .expect("valid test insert pk");

        if target_addr == self.blue_addr {
            if self.blue_read_only.load(Ordering::SeqCst) {
                return Err(nest_dbproxy_parity::ParityError::ReadOnlyPrimary(
                    "blue is read-only during cutover".to_string(),
                ));
            }
            self.blue_rows.lock().push(pk);
        } else if target_addr == self.green_addr {
            self.green_rows.lock().push(pk);
        }
        Ok(b"OK".to_vec())
    }
}

#[async_trait]
impl GraduationBackend for SimulatedPgGraduation {
    async fn start_replication(
        &self,
        _blue_addr: &str,
        _green_addr: &str,
    ) -> nest_dbproxy_parity::Result<()> {
        self.replicate_delta();
        Ok(())
    }

    async fn poll_progress(&self) -> nest_dbproxy_parity::Result<ReplicationProgress> {
        let p = self.polls.fetch_add(1, Ordering::SeqCst);
        self.replicate_delta();
        let lag = if p == 0 { 131_072 } else { 4_096 };
        let sent = self.blue_rows.lock().len() as u64;
        let replay = self.green_rows.lock().len() as u64;
        Ok(ReplicationProgress {
            sent_lsn: sent,
            replay_lsn: replay,
            lag_bytes: lag,
        })
    }

    async fn set_blue_read_only(&self, read_only: bool) -> nest_dbproxy_parity::Result<()> {
        self.blue_read_only.store(read_only, Ordering::SeqCst);
        Ok(())
    }

    async fn drain_lsn_and_sync_sequences(
        &self,
    ) -> nest_dbproxy_parity::Result<ReplicationProgress> {
        // Simulate brief 35 ms WAL drain + sequence sync while writers wait in FailoverShield.
        tokio::time::sleep(Duration::from_millis(35)).await;
        self.replicate_delta();
        let sent = self.blue_rows.lock().len() as u64;
        let replay = if self.force_lsn_mismatch.load(Ordering::SeqCst) {
            sent.saturating_sub(1)
        } else {
            sent
        };
        Ok(ReplicationProgress {
            sent_lsn: sent,
            replay_lsn: replay,
            lag_bytes: 0,
        })
    }
}

#[tokio::test]
async fn live_graduation_100_concurrent_writes_zero_lost_rows_zero_dups_zero_drops() {
    let blue_addr = "10.10.0.1:5432";
    let green_addr = "10.10.0.2:5432";
    let sim = Arc::new(SimulatedPgGraduation::new(blue_addr, green_addr));

    let cfg = RouteV3Config {
        route_id: "grad-tenant-pg".to_string(),
        protocol: "postgresql".to_string(),
        tenant: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
        primary: EndpointTarget {
            name: "blue".to_string(),
            backend: "10.10.0.1".to_string(),
            port: 5432,
            max_connections: 20,
        },
        blue_green: Some(RedGreenConfig {
            blue: EndpointTarget {
                name: "blue".to_string(),
                backend: "10.10.0.1".to_string(),
                port: 5432,
                max_connections: 20,
            },
            green: EndpointTarget {
                name: "green".to_string(),
                backend: "10.10.0.2".to_string(),
                port: 5432,
                max_connections: 20,
            },
            active: ActiveColor::Blue,
            shadow_read_diff: false,
        }),
        multi_write: None,
    };

    let shield = Arc::new(FailoverShield::new(
        blue_addr,
        FailoverShieldConfig::new(1500, 1024),
        Arc::new(StaticPrimaryProber::new(true)),
    ));
    let router = Arc::new(RedGreenMultiWriteRouter::new(
        cfg,
        shield.clone(),
        sim.clone(),
        ProxyMetrics::local(),
    ));
    let controller = Arc::new(LiveGraduationController::new(
        router.clone(),
        shield.clone(),
        sim.clone(),
        Duration::from_millis(10),
        20,
    ));

    assert_eq!(controller.phase(), GraduationPhase::SharedActive);

    // Spawn 100-write continuous writer loop running across the live cutover window.
    let writer_router = Arc::clone(&router);
    let writer_task = tokio::spawn(async move {
        let mut dropped = 0usize;
        for pk in 1u64..=100 {
            if writer_router
                .execute_write(&format!("INSERT:{pk}"))
                .await
                .is_err()
            {
                dropped += 1;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        dropped
    });

    // Give writer a head start on `blue`, then run live graduation mid-flight!
    tokio::time::sleep(Duration::from_millis(20)).await;
    let report = controller
        .graduate_to_dedicated()
        .await
        .expect("live graduation must succeed");
    assert_eq!(report.final_phase, GraduationPhase::DedicatedActive);
    assert_eq!(report.dedicated_endpoint, green_addr);
    assert_eq!(controller.phase(), GraduationPhase::DedicatedActive);

    let dropped_sessions = writer_task.await.expect("writer join");
    assert_eq!(dropped_sessions, 0, "0 dropped client sessions allowed");

    let green_final = sim.green_rows.lock().clone();
    let unique_pks: BTreeSet<u64> = green_final.iter().copied().collect();
    assert_eq!(
        green_final.len(),
        100,
        "dedicated green cluster must hold all 100 rows (0 lost, 0 dups)"
    );
    assert_eq!(
        unique_pks.len(),
        100,
        "0 duplicate primary keys permitted on green cluster"
    );
    assert_eq!(*unique_pks.first().expect("min"), 1);
    assert_eq!(*unique_pks.last().expect("max"), 100);

    // Verify abort + rollback path when LSN mismatch occurs.
    let sim_bad = Arc::new(SimulatedPgGraduation::new(blue_addr, green_addr));
    sim_bad.blue_rows.lock().push(1);
    sim_bad.force_lsn_mismatch.store(true, Ordering::SeqCst);
    let shield_bad = Arc::new(FailoverShield::new(
        blue_addr,
        FailoverShieldConfig::new(1500, 1024),
        Arc::new(StaticPrimaryProber::new(true)),
    ));
    let router_bad = Arc::new(RedGreenMultiWriteRouter::new(
        router.current_config(),
        shield_bad.clone(),
        sim_bad.clone(),
        ProxyMetrics::local(),
    ));
    let ctrl_bad = LiveGraduationController::new(
        router_bad,
        shield_bad,
        sim_bad.clone(),
        Duration::from_millis(5),
        10,
    );
    assert!(ctrl_bad.graduate_to_dedicated().await.is_err());
    assert_eq!(ctrl_bad.phase(), GraduationPhase::RolledBack);
    assert!(!sim_bad.blue_read_only.load(Ordering::SeqCst));
}

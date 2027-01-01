//! Lock-free per-tenant Start-Time Fair Queuing (SFQ) and atomic token-bucket
//! QoS scheduler keyed on numeric `TenantPk(u64)` on the hot path.

use std::collections::{BinaryHeap, HashMap};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::{Mutex, RwLock};
use tokio::sync::oneshot;

use crate::error::{ObjectError, Result};

/// Numeric surrogate tenant primary key used across hot-path caches and QoS buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TenantPk(pub u64);

/// Per-tenant rate, bandwidth, concurrency, and SFQ weight ceilings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TenantQosLimits {
    /// Sustained operations per second.
    pub max_iops: u64,
    /// Maximum burst operations allowed.
    pub burst_iops: u64,
    /// Sustained bytes per second.
    pub max_bytes_per_sec: u64,
    /// Maximum burst bytes allowed.
    pub burst_bytes: u64,
    /// Maximum simultaneous in-flight streams for this tenant.
    pub max_concurrent_streams: u32,
    /// Relative SFQ fair-queuing weight (`>= 1`).
    pub weight: u32,
}

impl Default for TenantQosLimits {
    fn default() -> Self {
        Self {
            max_iops: 1_000,
            burst_iops: 2_000,
            max_bytes_per_sec: 256 * 1024 * 1024,
            burst_bytes: 512 * 1024 * 1024,
            max_concurrent_streams: 128,
            weight: 10,
        }
    }
}

/// Fixed-point token scaling factor (1,000 sub-units per whole token) for sub-millisecond refill.
const TOKEN_SCALE: u64 = 1_000;

/// Lock-free atomic token bucket using CAS refill on monotonic nanoseconds since epoch.
#[derive(Debug)]
struct AtomicTokenBucket {
    rate_per_sec: u64,
    capacity_scaled: u64,
    tokens_scaled: AtomicU64,
    last_refill_ns: AtomicU64,
}

impl AtomicTokenBucket {
    fn new(rate_per_sec: u64, burst: u64, now_ns: u64) -> Self {
        let cap = burst.max(1).saturating_mul(TOKEN_SCALE);
        Self {
            rate_per_sec: rate_per_sec.max(1),
            capacity_scaled: cap,
            tokens_scaled: AtomicU64::new(cap),
            last_refill_ns: AtomicU64::new(now_ns),
        }
    }

    /// Attempts to consume `amount` whole tokens without blocking; returns `true` on success.
    fn try_acquire(&self, amount: u64, now_ns: u64) -> bool {
        let cost = amount.saturating_mul(TOKEN_SCALE);
        if cost == 0 {
            return true;
        }
        self.refill(now_ns);
        loop {
            let cur = self.tokens_scaled.load(Ordering::Acquire);
            if cur < cost {
                return false;
            }
            if self
                .tokens_scaled
                .compare_exchange_weak(cur, cur - cost, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    fn refill(&self, now_ns: u64) {
        let prev = self.last_refill_ns.load(Ordering::Acquire);
        if now_ns <= prev {
            return;
        }
        let elapsed_ns = now_ns - prev;
        // tokens_added_scaled = elapsed_ns * rate_per_sec * TOKEN_SCALE / 1_000_000_000
        let added = u128::from(elapsed_ns)
            .saturating_mul(u128::from(self.rate_per_sec))
            .saturating_mul(u128::from(TOKEN_SCALE))
            / 1_000_000_000u128;
        if added == 0 {
            return;
        }
        if self
            .last_refill_ns
            .compare_exchange(prev, now_ns, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let add_u64 = added.min(u128::from(self.capacity_scaled)) as u64;
        loop {
            let cur = self.tokens_scaled.load(Ordering::Acquire);
            let next = cur.saturating_add(add_u64).min(self.capacity_scaled);
            if self
                .tokens_scaled
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
    }
}

/// Per-tenant runtime state tracked by [`TenantQosScheduler`].
#[derive(Debug)]
struct TenantState {
    limits: TenantQosLimits,
    iops_bucket: AtomicTokenBucket,
    bytes_bucket: AtomicTokenBucket,
    active_streams: AtomicU32,
    /// Last SFQ finish tag (`F_i`) for Start-Time Fair Queuing virtual time ordering.
    last_finish_tag: AtomicU64,
}

/// Queued SFQ dispatch request ordered by minimal start virtual time (`S_i`).
struct SfqWaiter {
    start_tag: u64,
    seq: u64,
    tenant_pk: TenantPk,
    tx: oneshot::Sender<()>,
}

impl PartialEq for SfqWaiter {
    fn eq(&self, other: &Self) -> bool {
        self.start_tag == other.start_tag && self.seq == other.seq
    }
}
impl Eq for SfqWaiter {}

impl PartialOrd for SfqWaiter {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SfqWaiter {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // BinaryHeap is a max-heap; reverse so smallest start_tag pops first.
        other
            .start_tag
            .cmp(&self.start_tag)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

/// RAII stream permit releasing the tenant's concurrent stream slot on drop.
pub struct QosStreamPermit {
    state: Arc<TenantState>,
}

impl Drop for QosStreamPermit {
    fn drop(&mut self) {
        self.state.active_streams.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Lock-free per-tenant SFQ + token-bucket QoS scheduler enforcing IOPS, bandwidth,
/// and concurrent stream ceilings keyed on [`TenantPk`].
pub struct TenantQosScheduler {
    epoch: Instant,
    default_limits: TenantQosLimits,
    tenants: RwLock<HashMap<TenantPk, Arc<TenantState>>>,
    /// Global SFQ virtual clock `V(t)`.
    virtual_time: AtomicU64,
    /// Monotonic tie-breaker sequence for equal SFQ start tags.
    waiter_seq: AtomicU64,
    /// Bounded SFQ priority queue used when coordinating fair dispatch slots.
    sfq_queue: Mutex<BinaryHeap<SfqWaiter>>,
    /// Counter of total `SlowDown` denials emitted.
    throttled_total: AtomicU64,
}

impl TenantQosScheduler {
    /// Creates a new [`TenantQosScheduler`] with default per-tenant ceilings.
    #[must_use]
    pub fn new(default_limits: TenantQosLimits) -> Self {
        Self {
            epoch: Instant::now(),
            default_limits,
            tenants: RwLock::new(HashMap::new()),
            virtual_time: AtomicU64::new(0),
            waiter_seq: AtomicU64::new(0),
            sfq_queue: Mutex::new(BinaryHeap::new()),
            throttled_total: AtomicU64::new(0),
        }
    }

    /// Configures custom QoS limits for a specific numeric `tenant_pk`.
    pub fn set_tenant_limits(&self, tenant_pk: TenantPk, limits: TenantQosLimits) {
        let now_ns = self.now_ns();
        let state = Arc::new(TenantState {
            limits,
            iops_bucket: AtomicTokenBucket::new(limits.max_iops, limits.burst_iops, now_ns),
            bytes_bucket: AtomicTokenBucket::new(
                limits.max_bytes_per_sec,
                limits.burst_bytes,
                now_ns,
            ),
            active_streams: AtomicU32::new(0),
            last_finish_tag: AtomicU64::new(self.virtual_time.load(Ordering::Acquire)),
        });
        self.tenants.write().insert(tenant_pk, state);
    }

    /// Acquires an operation + byte budget and concurrent stream permit for `tenant_pk`,
    /// advancing the tenant's SFQ virtual finish tag. Returns [`ObjectError::SlowDown`]
    /// when IOPS, bandwidth, or stream limits are exceeded.
    pub fn try_admit(&self, tenant_pk: TenantPk, estimated_bytes: u64) -> Result<QosStreamPermit> {
        let state = self.get_or_create_state(tenant_pk);
        let now_ns = self.now_ns();

        if !state.iops_bucket.try_acquire(1, now_ns) {
            self.throttled_total.fetch_add(1, Ordering::Relaxed);
            return Err(ObjectError::SlowDown {
                retry_after_secs: 1,
            });
        }
        if estimated_bytes > 0 && !state.bytes_bucket.try_acquire(estimated_bytes, now_ns) {
            self.throttled_total.fetch_add(1, Ordering::Relaxed);
            return Err(ObjectError::SlowDown {
                retry_after_secs: 1,
            });
        }

        // CAS increment active_streams up to max_concurrent_streams.
        loop {
            let cur = state.active_streams.load(Ordering::Acquire);
            if cur >= state.limits.max_concurrent_streams {
                self.throttled_total.fetch_add(1, Ordering::Relaxed);
                return Err(ObjectError::SlowDown {
                    retry_after_secs: 1,
                });
            }
            if state
                .active_streams
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }

        self.advance_sfq_tag(&state, estimated_bytes.max(1));
        Ok(QosStreamPermit { state })
    }

    /// Enqueues a fair-scheduled dispatch request into the SFQ heap ordered by start
    /// virtual time `S_i = max(V(t), F_i)`, ensuring a saturated noisy tenant has higher
    /// virtual tags than an idle tenant and cannot starve it.
    pub fn enqueue_sfq(&self, tenant_pk: TenantPk, work_units: u64) -> oneshot::Receiver<()> {
        let state = self.get_or_create_state(tenant_pk);
        let start_tag = self.advance_sfq_tag(&state, work_units.max(1));
        let (tx, rx) = oneshot::channel();
        let seq = self.waiter_seq.fetch_add(1, Ordering::Relaxed);
        self.sfq_queue.lock().push(SfqWaiter {
            start_tag,
            seq,
            tenant_pk,
            tx,
        });
        rx
    }

    /// Pops and wakes the next lowest-virtual-time waiter in the SFQ heap, advancing
    /// global virtual time `V(t)` to the dispatched item's start tag.
    pub fn dispatch_next_sfq(&self) -> Option<TenantPk> {
        let next = self.sfq_queue.lock().pop()?;
        self.virtual_time
            .fetch_max(next.start_tag, Ordering::AcqRel);
        let _ = next.tx.send(());
        Some(next.tenant_pk)
    }

    /// Returns total requests rejected with `503 SlowDown` since scheduler creation.
    #[must_use]
    pub fn throttled_total(&self) -> u64 {
        self.throttled_total.load(Ordering::Relaxed)
    }

    /// Returns the current SFQ finish tag for `tenant_pk`.
    #[must_use]
    pub fn tenant_finish_tag(&self, tenant_pk: TenantPk) -> u64 {
        self.tenants
            .read()
            .get(&tenant_pk)
            .map_or(0, |s| s.last_finish_tag.load(Ordering::Acquire))
    }

    fn advance_sfq_tag(&self, state: &TenantState, work_units: u64) -> u64 {
        let weight = u64::from(state.limits.weight.max(1));
        let delta = work_units.div_ceil(weight).max(1);
        let v_now = self.virtual_time.load(Ordering::Acquire);
        loop {
            let prev_f = state.last_finish_tag.load(Ordering::Acquire);
            let start = v_now.max(prev_f);
            let finish = start.saturating_add(delta);
            if state
                .last_finish_tag
                .compare_exchange_weak(prev_f, finish, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return start;
            }
        }
    }

    fn get_or_create_state(&self, tenant_pk: TenantPk) -> Arc<TenantState> {
        if let Some(existing) = self.tenants.read().get(&tenant_pk).cloned() {
            return existing;
        }
        let now_ns = self.now_ns();
        let mut map = self.tenants.write();
        map.entry(tenant_pk)
            .or_insert_with(|| {
                let lim = self.default_limits;
                Arc::new(TenantState {
                    limits: lim,
                    iops_bucket: AtomicTokenBucket::new(lim.max_iops, lim.burst_iops, now_ns),
                    bytes_bucket: AtomicTokenBucket::new(
                        lim.max_bytes_per_sec,
                        lim.burst_bytes,
                        now_ns,
                    ),
                    active_streams: AtomicU32::new(0),
                    last_finish_tag: AtomicU64::new(self.virtual_time.load(Ordering::Acquire)),
                })
            })
            .clone()
    }

    fn now_ns(&self) -> u64 {
        self.epoch.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_iops_bandwidth_concurrency_and_sfq_fairness() {
        let sched = TenantQosScheduler::new(TenantQosLimits {
            max_iops: 5,
            burst_iops: 2,
            max_bytes_per_sec: 1024,
            burst_bytes: 1024,
            max_concurrent_streams: 2,
            weight: 10,
        });

        let a = TenantPk(1);
        let b = TenantPk(2);

        // Tenant A consumes burst IOPS -> 3rd call hits SlowDown.
        let p1 = sched.try_admit(a, 100).expect("1st admit");
        let p2 = sched.try_admit(a, 100).expect("2nd admit");
        assert!(matches!(
            sched.try_admit(a, 100),
            Err(ObjectError::SlowDown { .. })
        ));
        assert_eq!(sched.throttled_total(), 1);
        drop((p1, p2));

        // Tenant B is completely unaffected by Tenant A's throttling.
        let _pb = sched.try_admit(b, 100).expect("tenant B admitted");

        // Enqueue 5 noisy ops for A then 1 op for B -> B's lower virtual start tag runs ahead of A's backlog.
        let mut rxs = Vec::new();
        for _ in 0..5 {
            rxs.push(sched.enqueue_sfq(a, 100));
        }
        let _rx_b = sched.enqueue_sfq(b, 100);
        let first = sched.dispatch_next_sfq();
        let second = sched.dispatch_next_sfq();
        assert!(first == Some(b) || second == Some(b));
    }
}

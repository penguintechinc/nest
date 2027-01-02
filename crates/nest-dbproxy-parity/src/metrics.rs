//! OpenTelemetry metrics registry for `nest-dbproxy-parity`.
//! Emits counters, gauges, and latency histograms via `opentelemetry_sdk` while
//! keeping lightweight lock-free atomic snapshots for deterministic verification.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _, UpDownCounter};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use parking_lot::Mutex;

/// Counter incremented whenever a session transitions into a pinned state.
pub const METRIC_PINNED_SESSIONS_TOTAL: &str = "nest_dbproxy_pinned_sessions_total";

/// Up-down gauge tracking currently active pinned sessions.
pub const METRIC_ACTIVE_PINNED_SESSIONS: &str = "nest_dbproxy_active_pinned_sessions";

/// Counter incremented on every AST SQL RBAC denial (`42501` / `1142` / `PermissionDenied`).
pub const METRIC_RBAC_DENIES_TOTAL: &str = "nest_dbproxy_rbac_denies_total";

/// Counter incremented on every distributed Valkey query-cache hit.
pub const METRIC_QCACHE_HITS_TOTAL: &str = "nest_dbproxy_qcache_hits_total";

/// Counter incremented on every distributed Valkey query-cache miss.
pub const METRIC_QCACHE_MISSES_TOTAL: &str = "nest_dbproxy_qcache_misses_total";

/// Counter incremented when Valkey is unreachable and proxy degrades to DB reads.
pub const METRIC_QCACHE_ERRORS_TOTAL: &str = "nest_dbproxy_qcache_errors_total";

/// Counter incremented when Red/Green shadow read-diffing detects divergent results.
pub const METRIC_REDGREEN_READ_DIFFS_TOTAL: &str = "nest_dbproxy_redgreen_read_diffs_total";

/// Counter incremented when a best-effort secondary target fails in `multi_write`.
pub const METRIC_MULTIWRITE_SECONDARY_ERRORS_TOTAL: &str =
    "nest_dbproxy_multiwrite_secondary_errors_total";

/// Counter incremented on route/authz cache denials.
pub const METRIC_AUTHZ_DENIES_TOTAL: &str = "nest_dbproxy_authz_denies_total";

/// Histogram recording proxy query execution latency in seconds.
pub const METRIC_QUERY_DURATION_SECONDS: &str = "nest_dbproxy_query_duration_seconds";

/// Shared OpenTelemetry metrics handle for all `nest-dbproxy-parity` subsystems.
#[derive(Clone)]
pub struct ProxyMetrics {
    pinned_sessions_total: Counter<u64>,
    active_pinned_sessions: UpDownCounter<i64>,
    rbac_denies_total: Counter<u64>,
    qcache_hits_total: Counter<u64>,
    qcache_misses_total: Counter<u64>,
    qcache_errors_total: Counter<u64>,
    redgreen_read_diffs_total: Counter<u64>,
    multiwrite_secondary_errors_total: Counter<u64>,
    authz_denies_total: Counter<u64>,
    query_duration_seconds: Histogram<f64>,
    inner: Arc<MetricsSnapshotInner>,
}

#[derive(Default)]
struct MetricsSnapshotInner {
    pinned_by_reason: Mutex<BTreeMap<(String, String), u64>>,
    active_pinned: AtomicI64,
    rbac_denies: AtomicU64,
    qcache_hits: AtomicU64,
    qcache_misses: AtomicU64,
    qcache_errors: AtomicU64,
    redgreen_read_diffs: AtomicU64,
    multiwrite_secondary_errors: AtomicU64,
    authz_denies: AtomicU64,
    latency_samples: AtomicU64,
}

impl ProxyMetrics {
    /// Creates a [`ProxyMetrics`] bound to the supplied `SdkMeterProvider`.
    #[must_use]
    pub fn new(provider: &SdkMeterProvider) -> Self {
        let meter = provider.meter("nest-db-proxy");
        Self {
            pinned_sessions_total: meter.u64_counter(METRIC_PINNED_SESSIONS_TOTAL).build(),
            active_pinned_sessions: meter
                .i64_up_down_counter(METRIC_ACTIVE_PINNED_SESSIONS)
                .build(),
            rbac_denies_total: meter.u64_counter(METRIC_RBAC_DENIES_TOTAL).build(),
            qcache_hits_total: meter.u64_counter(METRIC_QCACHE_HITS_TOTAL).build(),
            qcache_misses_total: meter.u64_counter(METRIC_QCACHE_MISSES_TOTAL).build(),
            qcache_errors_total: meter.u64_counter(METRIC_QCACHE_ERRORS_TOTAL).build(),
            redgreen_read_diffs_total: meter.u64_counter(METRIC_REDGREEN_READ_DIFFS_TOTAL).build(),
            multiwrite_secondary_errors_total: meter
                .u64_counter(METRIC_MULTIWRITE_SECONDARY_ERRORS_TOTAL)
                .build(),
            authz_denies_total: meter.u64_counter(METRIC_AUTHZ_DENIES_TOTAL).build(),
            query_duration_seconds: meter
                .f64_histogram(METRIC_QUERY_DURATION_SECONDS)
                .with_unit("s")
                .build(),
            inner: Arc::new(MetricsSnapshotInner::default()),
        }
    }

    /// Creates a standalone local [`ProxyMetrics`] backed by an in-process SDK provider.
    #[must_use]
    pub fn local() -> Self {
        Self::new(&SdkMeterProvider::builder().build())
    }

    /// Records a newly pinned client session for `(engine, reason)`.
    pub fn record_session_pinned(&self, engine: &str, reason: &str) {
        let attrs = [
            KeyValue::new("engine", engine.to_string()),
            KeyValue::new("reason", reason.to_string()),
        ];
        self.pinned_sessions_total.add(1, &attrs);
        self.active_pinned_sessions.add(1, &attrs);
        self.inner.active_pinned.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.inner.pinned_by_reason.lock();
        *guard
            .entry((engine.to_string(), reason.to_string()))
            .or_insert(0) += 1;
    }

    /// Records that a previously pinned session disconnected and was released.
    pub fn record_session_unpinned(&self, engine: &str, reason: &str) {
        let attrs = [
            KeyValue::new("engine", engine.to_string()),
            KeyValue::new("reason", reason.to_string()),
        ];
        self.active_pinned_sessions.add(-1, &attrs);
        self.inner.active_pinned.fetch_sub(1, Ordering::Relaxed);
    }

    /// Returns total pinned sessions recorded for `(engine, reason)`.
    #[must_use]
    pub fn pinned_count(&self, engine: &str, reason: &str) -> u64 {
        let guard = self.inner.pinned_by_reason.lock();
        guard
            .get(&(engine.to_string(), reason.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// Returns the number of currently active pinned sessions.
    #[must_use]
    pub fn active_pinned_count(&self) -> i64 {
        self.inner.active_pinned.load(Ordering::Relaxed)
    }

    /// Records an AST SQL RBAC denial for `(tenant_uuid, verb)`.
    pub fn record_rbac_deny(&self, tenant_uuid: &str, verb: &str) {
        let attrs = [
            KeyValue::new("tenant_id", tenant_uuid.to_string()),
            KeyValue::new("verb", verb.to_string()),
        ];
        self.rbac_denies_total.add(1, &attrs);
        self.inner.rbac_denies.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns total AST SQL RBAC denials observed.
    #[must_use]
    pub fn rbac_denies_total(&self) -> u64 {
        self.inner.rbac_denies.load(Ordering::Relaxed)
    }

    /// Records a distributed query-cache hit.
    pub fn record_qcache_hit(&self) {
        self.qcache_hits_total.add(1, &[]);
        self.inner.qcache_hits.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns total query-cache hits recorded.
    #[must_use]
    pub fn qcache_hits_total(&self) -> u64 {
        self.inner.qcache_hits.load(Ordering::Relaxed)
    }

    /// Records a distributed query-cache miss.
    pub fn record_qcache_miss(&self) {
        self.qcache_misses_total.add(1, &[]);
        self.inner.qcache_misses.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns total query-cache misses recorded.
    #[must_use]
    pub fn qcache_misses_total(&self) -> u64 {
        self.inner.qcache_misses.load(Ordering::Relaxed)
    }

    /// Records a Valkey query-cache error triggering graceful degradation.
    pub fn record_qcache_error(&self) {
        self.qcache_errors_total.add(1, &[]);
        self.inner.qcache_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns total query-cache errors recorded.
    #[must_use]
    pub fn qcache_errors_total(&self) -> u64 {
        self.inner.qcache_errors.load(Ordering::Relaxed)
    }

    /// Records a Red/Green shadow read divergence between active and shadow targets.
    pub fn record_redgreen_read_diff(&self, route_id: &str) {
        self.redgreen_read_diffs_total
            .add(1, &[KeyValue::new("route_id", route_id.to_string())]);
        self.inner
            .redgreen_read_diffs
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Returns total Red/Green shadow read divergences observed.
    #[must_use]
    pub fn redgreen_read_diffs_total(&self) -> u64 {
        self.inner.redgreen_read_diffs.load(Ordering::Relaxed)
    }

    /// Records a secondary target failure under `multi_write` best-effort mode.
    pub fn record_multiwrite_secondary_error(&self, target_name: &str) {
        self.multiwrite_secondary_errors_total
            .add(1, &[KeyValue::new("target", target_name.to_string())]);
        self.inner
            .multiwrite_secondary_errors
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Returns total best-effort secondary write failures observed.
    #[must_use]
    pub fn multiwrite_secondary_errors_total(&self) -> u64 {
        self.inner
            .multiwrite_secondary_errors
            .load(Ordering::Relaxed)
    }

    /// Records a route or scope authorization denial.
    pub fn record_authz_deny(&self, reason: &str) {
        self.authz_denies_total
            .add(1, &[KeyValue::new("reason", reason.to_string())]);
        self.inner.authz_denies.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns total route/authz denials recorded.
    #[must_use]
    pub fn authz_denies_total(&self) -> u64 {
        self.inner.authz_denies.load(Ordering::Relaxed)
    }

    /// Records a query latency sample in seconds on the OTel histogram.
    pub fn record_query_duration(&self, engine: &str, duration_secs: f64) {
        self.query_duration_seconds.record(
            duration_secs,
            &[KeyValue::new("engine", engine.to_string())],
        );
        self.inner.latency_samples.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the count of recorded latency histogram samples.
    #[must_use]
    pub fn latency_samples_total(&self) -> u64 {
        self.inner.latency_samples.load(Ordering::Relaxed)
    }
}

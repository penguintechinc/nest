//! OpenTelemetry scan metering and pre-execution `QuotaSpec` enforcement for
//! `nest-lake-query`. Emits `nest_lake_bytes_scanned_total{tenant_id, engine}`
//! and `nest_lake_query_duration_seconds` histograms without crashing if no OTLP
//! exporter is attached.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{LakeError, Result};

/// OTel counter name for scanned data-lake bytes.
pub const METRIC_BYTES_SCANNED: &str = "nest_lake_bytes_scanned_total";

/// OTel histogram name for data-lake query execution duration in seconds.
pub const METRIC_QUERY_DURATION: &str = "nest_lake_query_duration_seconds";

/// Execution engine label for scan metering (`"duckdb"` or `"trino"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LakeEngineLabel {
    /// Stateless sandboxed DuckDB worker (`< 100 GiB` single-warehouse).
    DuckDb,
    /// Distributed Trino cluster (`>= 100 GiB` or multi-catalog join).
    Trino,
}

impl LakeEngineLabel {
    /// Stable bounded metric label value.
    pub fn as_str(&self) -> &'static str {
        match self {
            LakeEngineLabel::DuckDb => "duckdb",
            LakeEngineLabel::Trino => "trino",
        }
    }
}

/// Per-tenant scan-byte quota enforced prior to executing a query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaSpec {
    /// Maximum cumulative bytes a tenant may scan in the current billing window.
    pub monthly_scan_bytes_limit: u64,
    /// Optional single-query scan ceiling (0 means unlimited up to monthly limit).
    pub max_single_query_bytes: u64,
}

impl QuotaSpec {
    /// Default Free-tier serverless lake scan budget (`1 TiB` monthly, `250 GiB` per query).
    pub fn free_tier_default() -> Self {
        Self {
            monthly_scan_bytes_limit: 1_099_511_627_776,
            max_single_query_bytes: 268_435_456_000,
        }
    }
}

/// Tracks per-tenant cumulative scanned bytes and emits OTel scan/latency telemetry.
#[derive(Clone)]
pub struct LakeMetering {
    bytes_scanned: Counter<u64>,
    query_duration: Histogram<f64>,
    tenant_totals: Arc<Mutex<HashMap<Uuid, u64>>>,
}

impl LakeMetering {
    /// Constructs a [`LakeMetering`] instance bound to `meter_provider`.
    pub fn new(meter_provider: &SdkMeterProvider) -> Self {
        let meter = meter_provider.meter("nest-lake-query");
        Self {
            bytes_scanned: meter
                .u64_counter(METRIC_BYTES_SCANNED)
                .with_unit("By")
                .build(),
            query_duration: meter
                .f64_histogram(METRIC_QUERY_DURATION)
                .with_unit("s")
                .build(),
            tenant_totals: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Builds a local in-process [`LakeMetering`] for unit tests or offline runs.
    pub fn local() -> Self {
        Self::new(&SdkMeterProvider::builder().build())
    }

    /// Enforces `quota` prior to executing a query estimated to scan
    /// `estimated_scan_bytes`. Fails loudly with [`LakeError::QuotaExceeded`]
    /// if the single-query cap or monthly tenant budget would be exceeded.
    pub fn check_quota(
        &self,
        tenant_uuid: Uuid,
        estimated_scan_bytes: u64,
        quota: &QuotaSpec,
    ) -> Result<()> {
        if quota.max_single_query_bytes > 0 && estimated_scan_bytes > quota.max_single_query_bytes {
            return Err(LakeError::QuotaExceeded(format!(
                "estimated scan {estimated_scan_bytes} B exceeds single-query limit {} B",
                quota.max_single_query_bytes
            )));
        }
        let used = self.tenant_bytes_scanned(tenant_uuid)?;
        if used.saturating_add(estimated_scan_bytes) > quota.monthly_scan_bytes_limit {
            return Err(LakeError::QuotaExceeded(format!(
                "tenant {tenant_uuid} used {used} B + estimated {estimated_scan_bytes} B exceeds monthly limit {} B",
                quota.monthly_scan_bytes_limit
            )));
        }
        Ok(())
    }

    /// Records completed scan bytes and query duration to OTel and updates the
    /// tenant's cumulative scanned total.
    pub fn record_scan(
        &self,
        tenant_uuid: Uuid,
        engine: LakeEngineLabel,
        bytes_scanned: u64,
        duration_secs: f64,
    ) -> Result<()> {
        let attrs = [
            KeyValue::new("tenant_id", tenant_uuid.to_string()),
            KeyValue::new("engine", engine.as_str()),
        ];
        self.bytes_scanned.add(bytes_scanned, &attrs);
        self.query_duration.record(duration_secs, &attrs);

        let mut map = self
            .tenant_totals
            .lock()
            .map_err(|_| LakeError::Internal("metering mutex poisoned".to_string()))?;
        let entry = map.entry(tenant_uuid).or_insert(0);
        *entry = entry.saturating_add(bytes_scanned);
        Ok(())
    }

    /// Returns cumulative scanned bytes recorded for `tenant_uuid` in this process.
    pub fn tenant_bytes_scanned(&self, tenant_uuid: Uuid) -> Result<u64> {
        let map = self
            .tenant_totals
            .lock()
            .map_err(|_| LakeError::Internal("metering mutex poisoned".to_string()))?;
        Ok(map.get(&tenant_uuid).copied().unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_enforces_single_query_and_monthly_limits() {
        let metering = LakeMetering::local();
        let tenant = Uuid::now_v7();
        let quota = QuotaSpec {
            monthly_scan_bytes_limit: 1_000,
            max_single_query_bytes: 600,
        };

        assert!(metering.check_quota(tenant, 500, &quota).is_ok());
        assert!(matches!(
            metering.check_quota(tenant, 700, &quota),
            Err(LakeError::QuotaExceeded(_))
        ));

        metering
            .record_scan(tenant, LakeEngineLabel::DuckDb, 600, 0.04)
            .expect("record");
        assert_eq!(metering.tenant_bytes_scanned(tenant).expect("total"), 600);
        assert!(matches!(
            metering.check_quota(tenant, 500, &quota),
            Err(LakeError::QuotaExceeded(_))
        ));
        assert!(metering.check_quota(tenant, 400, &quota).is_ok());

        let def = QuotaSpec::free_tier_default();
        assert!(def.monthly_scan_bytes_limit > def.max_single_query_bytes);
        assert_eq!(LakeEngineLabel::DuckDb.as_str(), "duckdb");
        assert_eq!(LakeEngineLabel::Trino.as_str(), "trino");
    }
}

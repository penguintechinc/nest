//! Observability wiring for `svc-storage`: `tracing` subscriber bridged to
//! OTLP for logs and traces, plus an OTLP metrics pipeline. Endpoint/service
//! name come from standard `OTEL_*` env vars (never hardcoded). Zero HTTP
//! `/metrics` scrape surface is exposed on `svc-storage`.

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Gauge, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;

use crate::error::Result;

/// Default `OTEL_SERVICE_NAME`.
pub const DEFAULT_SERVICE_NAME: &str = "svc-storage";

/// `svc-storage` instruments exported exclusively over OTel (OTLP push).
/// Labels are bounded to resource type / provider / operation / phase / result
/// — never tenant, resource names, or secrets.
pub struct Metrics {
    otel_reconciles: Counter<u64>,
    otel_reconcile_duration: Histogram<f64>,
    otel_provider_calls: Counter<u64>,
    otel_provider_duration: Histogram<f64>,
    otel_active: Gauge<i64>,
}

impl Metrics {
    /// Builds the OTel instruments against `meter_provider`.
    pub fn new(meter_provider: &SdkMeterProvider) -> Result<Self> {
        let meter = meter_provider.meter("svc-storage");
        Ok(Self {
            otel_reconciles: meter.u64_counter("nest_storage.reconciles").build(),
            otel_reconcile_duration: meter
                .f64_histogram("nest_storage.reconcile.duration")
                .with_unit("s")
                .build(),
            otel_provider_calls: meter.u64_counter("nest_storage.provider_calls").build(),
            otel_provider_duration: meter
                .f64_histogram("nest_storage.provider_call.duration")
                .with_unit("s")
                .build(),
            otel_active: meter.i64_gauge("nest_storage.active_resources").build(),
        })
    }

    /// Records one reconcile of resource type `ty` (`ok` / `error`) and its duration.
    pub fn record_reconcile(&self, ty: &str, ok: bool, seconds: f64) {
        let result = result_label(ok);
        self.otel_reconciles.add(
            1,
            &[
                KeyValue::new("type", ty.to_owned()),
                KeyValue::new("result", result),
            ],
        );
        self.otel_reconcile_duration
            .record(seconds, &[KeyValue::new("type", ty.to_owned())]);
    }

    /// Records one storage-provider call (`provider`, `op`) with outcome and latency.
    pub fn record_provider_call(&self, provider: &str, op: &str, ok: bool, seconds: f64) {
        let result = result_label(ok);
        let call_attrs = [
            KeyValue::new("provider", provider.to_owned()),
            KeyValue::new("op", op.to_owned()),
        ];
        self.otel_provider_calls.add(
            1,
            &[
                call_attrs[0].clone(),
                call_attrs[1].clone(),
                KeyValue::new("result", result),
            ],
        );
        self.otel_provider_duration.record(seconds, &call_attrs);
    }

    /// Sets the current count of resources in lifecycle `phase`.
    pub fn set_active(&self, phase: &str, n: i64) {
        self.otel_active
            .record(n, &[KeyValue::new("phase", phase.to_owned())]);
    }
}

/// Maps an outcome flag to its bounded `result` label value.
fn result_label(ok: bool) -> &'static str {
    if ok {
        "ok"
    } else {
        "error"
    }
}

/// Returns the OTLP endpoint only when set and non-empty.
pub fn resolve_endpoint(raw: Option<String>) -> Option<String> {
    raw.filter(|e| !e.is_empty())
}

/// Returns `OTEL_SERVICE_NAME` or [`DEFAULT_SERVICE_NAME`] when unset/empty.
pub fn resolve_service_name(raw: Option<String>) -> String {
    raw.filter(|n| !n.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string())
}

/// Builds a [`Metrics`] with an in-process (no-export) meter provider —
/// used when OTLP is not configured, and by tests.
pub fn local_metrics() -> Result<Arc<Metrics>> {
    Ok(Arc::new(Metrics::new(
        &SdkMeterProvider::builder().build(),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_and_service_name_branching() {
        assert_eq!(resolve_endpoint(None), None);
        assert_eq!(resolve_endpoint(Some(String::new())), None);
        assert_eq!(
            resolve_endpoint(Some("http://c:4317".into())).as_deref(),
            Some("http://c:4317")
        );
        assert_eq!(resolve_service_name(None), "svc-storage");
        assert_eq!(resolve_service_name(Some(String::new())), "svc-storage");
        assert_eq!(resolve_service_name(Some("x".into())), "x");
    }

    #[test]
    fn metrics_record_with_bounded_labels() {
        let m = local_metrics().expect("metrics");
        m.record_reconcile("filesystem", true, 0.02);
        m.record_reconcile("filesystem", false, 1.0);
        m.record_provider_call("aws", "provision_block_volume", false, 1.5);
        m.set_active("Ready", 3);
    }
}

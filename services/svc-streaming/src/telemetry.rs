//! Observability wiring: `tracing` subscriber bridged to OTLP for logs and
//! traces, plus an OTLP metrics pipeline. Endpoint/service name come from
//! standard `OTEL_*` env vars (never hardcoded). Zero HTTP `/metrics` scrape
//! surface is exposed on `svc-streaming`.

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;

use crate::error::Result;

/// Default `OTEL_SERVICE_NAME`.
pub const DEFAULT_SERVICE_NAME: &str = "svc-streaming";

/// Reconcile instruments exported exclusively over OTel (OTLP push).
pub struct Metrics {
    otel_total: Counter<u64>,
    otel_duration: Histogram<f64>,
}

impl Metrics {
    /// Builds the OTel instruments against `meter_provider`.
    pub fn new(meter_provider: &SdkMeterProvider) -> Result<Self> {
        let meter = meter_provider.meter("svc-streaming");
        Ok(Self {
            otel_total: meter.u64_counter("svc_streaming.reconcile.total").build(),
            otel_duration: meter
                .f64_histogram("svc_streaming.reconcile.duration")
                .with_unit("s")
                .build(),
        })
    }

    /// Records one reconcile outcome (`ok` / `error`) and its duration.
    pub fn record_reconcile(&self, ok: bool, seconds: f64) {
        let result = if ok { "ok" } else { "error" };
        let attrs = [KeyValue::new("result", result)];
        self.otel_total.add(1, &attrs);
        self.otel_duration.record(seconds, &attrs);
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
        assert_eq!(resolve_service_name(None), "svc-streaming");
        assert_eq!(resolve_service_name(Some(String::new())), "svc-streaming");
        assert_eq!(resolve_service_name(Some("x".into())), "x");
    }

    #[test]
    fn metrics_record_does_not_panic() {
        let m = local_metrics().expect("metrics");
        m.record_reconcile(true, 0.25);
        m.record_reconcile(false, 1.0);
    }
}

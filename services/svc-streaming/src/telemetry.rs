//! Observability wiring: `tracing` subscriber bridged to OTLP for logs and
//! traces, an OTLP metrics pipeline, and a Prometheus registry backing the
//! secondary `/metrics` scrape surface. Endpoint/service name come from the
//! standard `OTEL_*` env vars (never hardcoded). A dead exporter never
//! breaks the controller: batch processors drop on failure.

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, Opts, Registry, TextEncoder,
};

use crate::error::{Error, Result};

/// Default `OTEL_SERVICE_NAME`.
pub const DEFAULT_SERVICE_NAME: &str = "svc-streaming";

/// Reconcile instruments, recorded to both OTel (OTLP) and Prometheus
/// (`/metrics`) so either transport sees the same signal.
pub struct Metrics {
    registry: Registry,
    prom_total: IntCounterVec,
    prom_duration: HistogramVec,
    otel_total: Counter<u64>,
    otel_duration: Histogram<f64>,
}

impl Metrics {
    /// Builds the instruments against `meter_provider` (OTel) and a fresh
    /// Prometheus registry.
    pub fn new(meter_provider: &SdkMeterProvider) -> Result<Self> {
        let cfg = |e: prometheus::Error| Error::Config(format!("prometheus: {e}"));
        let registry = Registry::new();
        let prom_total = IntCounterVec::new(
            Opts::new(
                "svc_streaming_reconcile_total",
                "Reconcile attempts by result",
            ),
            &["result"],
        )
        .map_err(cfg)?;
        let prom_duration = HistogramVec::new(
            HistogramOpts::new(
                "svc_streaming_reconcile_duration_seconds",
                "Reconcile latency in seconds",
            ),
            &["result"],
        )
        .map_err(cfg)?;
        registry
            .register(Box::new(prom_total.clone()))
            .map_err(cfg)?;
        registry
            .register(Box::new(prom_duration.clone()))
            .map_err(cfg)?;
        let meter = meter_provider.meter("svc-streaming");
        Ok(Self {
            registry,
            prom_total,
            prom_duration,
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
        self.prom_total.with_label_values(&[result]).inc();
        self.prom_duration
            .with_label_values(&[result])
            .observe(seconds);
        let attrs = [KeyValue::new("result", result)];
        self.otel_total.add(1, &attrs);
        self.otel_duration.record(seconds, &attrs);
    }

    /// Renders the Prometheus text exposition format.
    pub fn render(&self) -> Result<String> {
        let mut buf = Vec::new();
        TextEncoder::new()
            .encode(&self.registry.gather(), &mut buf)
            .map_err(|e| Error::Config(format!("prometheus encode: {e}")))?;
        String::from_utf8(buf).map_err(|e| Error::Config(format!("prometheus utf8: {e}")))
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
    fn metrics_record_and_render_prometheus_text() {
        let m = local_metrics().expect("metrics");
        m.record_reconcile(true, 0.25);
        m.record_reconcile(false, 1.0);
        let text = m.render().expect("render");
        assert!(text.contains("svc_streaming_reconcile_total{result=\"ok\"} 1"));
        assert!(text.contains("svc_streaming_reconcile_total{result=\"error\"} 1"));
        assert!(text.contains("svc_streaming_reconcile_duration_seconds_count"));
    }
}

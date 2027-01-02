//! Observability wiring for `svc-query`: OTel counters, histograms, and gauges
//! paired with a Prometheus registry backing `/metrics` on `:9090`. Labels are
//! bounded to resource type, mode, phase, and result — never tenant PII or secrets.

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Gauge, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, IntGaugeVec, Opts, Registry, TextEncoder,
};

use crate::error::{Error, Result};

/// Default `OTEL_SERVICE_NAME` for `svc-query`.
pub const DEFAULT_SERVICE_NAME: &str = "svc-query";

/// Dual OTel + Prometheus metrics for `svc-query` analytics reconciliation.
pub struct Metrics {
    registry: Registry,
    prom_reconciles: IntCounterVec,
    prom_reconcile_duration: HistogramVec,
    prom_active: IntGaugeVec,
    otel_reconciles: Counter<u64>,
    otel_reconcile_duration: Histogram<f64>,
    otel_active: Gauge<i64>,
}

impl Metrics {
    /// Builds all metrics instruments against `meter_provider` and a fresh Prometheus registry.
    pub fn new(meter_provider: &SdkMeterProvider) -> Result<Self> {
        let cfg = |e: prometheus::Error| Error::Config(format!("prometheus: {e}"));
        let registry = Registry::new();

        let prom_reconciles = IntCounterVec::new(
            Opts::new(
                "nest_query_reconciles_total",
                "Analytics DataResource reconcile attempts by type, mode, and result",
            ),
            &["type", "mode", "result"],
        )
        .map_err(cfg)?;
        let prom_reconcile_duration = HistogramVec::new(
            HistogramOpts::new(
                "nest_query_reconcile_duration_seconds",
                "Analytics DataResource reconcile latency in seconds",
            ),
            &["type"],
        )
        .map_err(cfg)?;
        let prom_active = IntGaugeVec::new(
            Opts::new(
                "nest_query_active_resources",
                "Active analytics DataResources by lifecycle phase",
            ),
            &["phase"],
        )
        .map_err(cfg)?;

        registry
            .register(Box::new(prom_reconciles.clone()))
            .map_err(cfg)?;
        registry
            .register(Box::new(prom_reconcile_duration.clone()))
            .map_err(cfg)?;
        registry
            .register(Box::new(prom_active.clone()))
            .map_err(cfg)?;

        let meter = meter_provider.meter("svc-query");
        Ok(Self {
            registry,
            prom_reconciles,
            prom_reconcile_duration,
            prom_active,
            otel_reconciles: meter.u64_counter("nest_query.reconciles").build(),
            otel_reconcile_duration: meter
                .f64_histogram("nest_query.reconcile.duration")
                .with_unit("s")
                .build(),
            otel_active: meter.i64_gauge("nest_query.active_resources").build(),
        })
    }

    /// Records one reconcile outcome and duration in seconds.
    pub fn record_reconcile(&self, ty: &str, mode: &str, ok: bool, seconds: f64) {
        let result = if ok { "ok" } else { "error" };
        self.prom_reconciles
            .with_label_values(&[ty, mode, result])
            .inc();
        self.prom_reconcile_duration
            .with_label_values(&[ty])
            .observe(seconds);
        self.otel_reconciles.add(
            1,
            &[
                KeyValue::new("type", ty.to_owned()),
                KeyValue::new("mode", mode.to_owned()),
                KeyValue::new("result", result),
            ],
        );
        self.otel_reconcile_duration
            .record(seconds, &[KeyValue::new("type", ty.to_owned())]);
    }

    /// Updates the gauge of active resources in lifecycle `phase`.
    pub fn set_active(&self, phase: &str, count: i64) {
        self.prom_active.with_label_values(&[phase]).set(count);
        self.otel_active
            .record(count, &[KeyValue::new("phase", phase.to_owned())]);
    }

    /// Renders Prometheus text exposition output for `/metrics`.
    pub fn render(&self) -> Result<String> {
        let mut buf = Vec::new();
        TextEncoder::new()
            .encode(&self.registry.gather(), &mut buf)
            .map_err(|e| Error::Config(format!("prometheus encode: {e}")))?;
        String::from_utf8(buf).map_err(|e| Error::Config(format!("prometheus utf8: {e}")))
    }
}

/// Returns the OTLP endpoint when set and non-empty.
pub fn resolve_endpoint(raw: Option<String>) -> Option<String> {
    raw.filter(|e| !e.is_empty())
}

/// Returns `OTEL_SERVICE_NAME` or [`DEFAULT_SERVICE_NAME`] when unset/empty.
pub fn resolve_service_name(raw: Option<String>) -> String {
    raw.filter(|n| !n.is_empty())
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string())
}

/// Builds an in-process [`Metrics`] registry without an OTLP exporter.
pub fn local_metrics() -> Result<Arc<Metrics>> {
    Ok(Arc::new(Metrics::new(
        &SdkMeterProvider::builder().build(),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_bounded_prometheus_series() {
        let m = local_metrics().expect("metrics");
        m.record_reconcile("warehouse/trino", "shared", true, 0.05);
        m.record_reconcile("warehouse/duckdb", "shared", false, 0.12);
        m.set_active("Ready", 4);
        let text = m.render().expect("render");
        assert!(text.contains("nest_query_reconciles_total"));
        assert!(text.contains("nest_query_reconcile_duration_seconds_bucket"));
        assert!(text.contains("nest_query_active_resources{phase=\"Ready\"} 4"));
    }

    #[test]
    fn resolves_endpoint_and_service_name() {
        assert_eq!(resolve_endpoint(None), None);
        assert_eq!(resolve_endpoint(Some(String::new())), None);
        assert_eq!(
            resolve_endpoint(Some("http://otel:4317".into())).as_deref(),
            Some("http://otel:4317")
        );
        assert_eq!(resolve_service_name(None), DEFAULT_SERVICE_NAME);
        assert_eq!(resolve_service_name(Some("custom".into())), "custom");
    }
}

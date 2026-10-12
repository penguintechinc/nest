//! Observability wiring for svc-storage: `tracing` subscriber bridged to OTLP for logs and
//! traces, an OTLP metrics pipeline, and a Prometheus registry backing the
//! secondary `/metrics` scrape surface. Endpoint/service name come from the
//! standard `OTEL_*` env vars (never hardcoded). A dead exporter never
//! breaks the controller: batch processors drop on failure.

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Gauge, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, IntGaugeVec, Opts, Registry, TextEncoder,
};

use crate::error::{Error, Result};

/// Default `OTEL_SERVICE_NAME`.
pub const DEFAULT_SERVICE_NAME: &str = "svc-storage";

/// svc-storage instruments, recorded to both OTel (OTLP) and Prometheus
/// (`/metrics`) so either transport sees the same signal. Labels are limited
/// to resource type / provider / operation / phase / result — never tenant,
/// resource names, or secrets.
pub struct Metrics {
    registry: Registry,
    prom_reconciles: IntCounterVec,
    prom_reconcile_duration: HistogramVec,
    prom_provider_calls: IntCounterVec,
    prom_provider_duration: HistogramVec,
    prom_active: IntGaugeVec,
    otel_reconciles: Counter<u64>,
    otel_reconcile_duration: Histogram<f64>,
    otel_provider_calls: Counter<u64>,
    otel_provider_duration: Histogram<f64>,
    otel_active: Gauge<i64>,
}

impl Metrics {
    /// Builds the instruments against `meter_provider` (OTel) and a fresh
    /// Prometheus registry.
    pub fn new(meter_provider: &SdkMeterProvider) -> Result<Self> {
        let cfg = |e: prometheus::Error| Error::Config(format!("prometheus: {e}"));
        let registry = Registry::new();
        let prom_reconciles = IntCounterVec::new(
            Opts::new(
                "nest_storage_reconciles_total",
                "Reconcile attempts by resource type and result",
            ),
            &["type", "result"],
        )
        .map_err(cfg)?;
        let prom_reconcile_duration = HistogramVec::new(
            HistogramOpts::new(
                "nest_storage_reconcile_duration_seconds",
                "Reconcile latency in seconds by resource type",
            ),
            &["type"],
        )
        .map_err(cfg)?;
        let prom_provider_calls = IntCounterVec::new(
            Opts::new(
                "nest_storage_provider_calls_total",
                "Storage provider calls by provider, operation and result",
            ),
            &["provider", "op", "result"],
        )
        .map_err(cfg)?;
        let prom_provider_duration = HistogramVec::new(
            HistogramOpts::new(
                "nest_storage_provider_call_duration_seconds",
                "Storage provider call latency in seconds",
            ),
            &["provider", "op"],
        )
        .map_err(cfg)?;
        let prom_active = IntGaugeVec::new(
            Opts::new(
                "nest_storage_active_resources",
                "Current DataResources by lifecycle phase",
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
            .register(Box::new(prom_provider_calls.clone()))
            .map_err(cfg)?;
        registry
            .register(Box::new(prom_provider_duration.clone()))
            .map_err(cfg)?;
        registry
            .register(Box::new(prom_active.clone()))
            .map_err(cfg)?;
        let meter = meter_provider.meter("svc-storage");
        Ok(Self {
            registry,
            prom_reconciles,
            prom_reconcile_duration,
            prom_provider_calls,
            prom_provider_duration,
            prom_active,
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
        self.prom_reconciles.with_label_values(&[ty, result]).inc();
        self.prom_reconcile_duration
            .with_label_values(&[ty])
            .observe(seconds);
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
        self.prom_provider_calls
            .with_label_values(&[provider, op, result])
            .inc();
        self.prom_provider_duration
            .with_label_values(&[provider, op])
            .observe(seconds);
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
        self.prom_active.with_label_values(&[phase]).set(n);
        self.otel_active
            .record(n, &[KeyValue::new("phase", phase.to_owned())]);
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
    fn metrics_render_includes_storage_series_with_bounded_labels() {
        let m = local_metrics().unwrap();
        m.record_reconcile("filesystem", true, 0.02);
        m.record_provider_call("aws", "provision_block_volume", false, 1.5);
        m.set_active("Ready", 3);
        let out = m.render().unwrap();
        for s in [
            "nest_storage_reconciles_total",
            "nest_storage_reconcile_duration_seconds_bucket",
            "nest_storage_provider_call_duration_seconds_bucket",
            "nest_storage_active_resources",
        ] {
            assert!(out.contains(s), "{s}");
        }
        assert!(!out.contains("tenant"));
    }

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
    fn reconcile_and_provider_series_carry_result_labels() {
        let m = local_metrics().expect("metrics");
        m.record_reconcile("filesystem", true, 0.25);
        m.record_reconcile("filesystem", false, 1.0);
        m.record_provider_call("aws", "provision_block_volume", true, 0.1);
        m.set_active("Ready", 2);
        m.set_active("Ready", 5);
        let text = m.render().expect("render");
        assert!(text.contains("nest_storage_reconciles_total{result=\"ok\",type=\"filesystem\"} 1"));
        assert!(
            text.contains("nest_storage_reconciles_total{result=\"error\",type=\"filesystem\"} 1")
        );
        assert!(text.contains(
            "nest_storage_provider_calls_total{op=\"provision_block_volume\",provider=\"aws\",result=\"ok\"} 1"
        ));
        assert!(text.contains("nest_storage_active_resources{phase=\"Ready\"} 5"));
    }
}

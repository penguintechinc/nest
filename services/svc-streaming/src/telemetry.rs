//! Observability wiring: `tracing` subscriber bridged to OTLP for logs and
//! traces, an OTLP metrics pipeline, and a Prometheus registry backing the
//! secondary `/metrics` scrape surface. Endpoint/service name come from the
//! standard `OTEL_*` env vars (never hardcoded). A dead exporter never
//! breaks the controller: batch processors drop on failure.

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use prometheus::{
    Encoder, HistogramOpts, HistogramVec, IntCounterVec, Opts, Registry, TextEncoder,
};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::EnvFilter;

use crate::error::{Error, Result};

/// Default `OTEL_SERVICE_NAME`.
pub const DEFAULT_SERVICE_NAME: &str = "svc-streaming";

/// Owns the OTel providers so they can be flushed on shutdown.
pub struct Telemetry {
    traces: Option<SdkTracerProvider>,
    logs: Option<SdkLoggerProvider>,
    metrics: Option<SdkMeterProvider>,
}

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

/// Builds a [`Metrics`] with an in-process (no-export) meter provider —
/// used when OTLP is not configured, and by tests.
pub fn local_metrics() -> Result<Arc<Metrics>> {
    Ok(Arc::new(Metrics::new(
        &SdkMeterProvider::builder().build(),
    )?))
}

impl Telemetry {
    /// Initializes the global `tracing` subscriber. When
    /// `OTEL_EXPORTER_OTLP_ENDPOINT` is set, logs/traces/metrics are also
    /// exported over OTLP; otherwise only the stdout fmt layer is active
    /// (the controller still runs; exporter absence is not an error).
    pub fn init() -> Result<(Self, Arc<Metrics>)> {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        let fmt = tracing_subscriber::fmt::layer().with_target(true);
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
            .ok()
            .filter(|e| !e.is_empty());
        let Some(endpoint) = endpoint else {
            tracing_subscriber::registry()
                .with(filter)
                .with(fmt)
                .try_init()
                .map_err(|e| Error::Config(format!("tracing init: {e}")))?;
            tracing::warn!("OTEL_EXPORTER_OTLP_ENDPOINT unset; OTLP export disabled");
            let metrics = local_metrics()?;
            return Ok((
                Self {
                    traces: None,
                    logs: None,
                    metrics: None,
                },
                metrics,
            ));
        };

        let service =
            std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| DEFAULT_SERVICE_NAME.to_string());
        let resource = Resource::builder().with_service_name(service).build();
        let otlp = |e: opentelemetry_otlp::ExporterBuildError| {
            Error::Config(format!("OTLP exporter: {e}"))
        };

        let span_exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint.clone())
            .build()
            .map_err(otlp)?;
        let traces = SdkTracerProvider::builder()
            .with_resource(resource.clone())
            .with_batch_exporter(span_exporter)
            .build();

        let log_exporter = opentelemetry_otlp::LogExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint.clone())
            .build()
            .map_err(otlp)?;
        let logs = SdkLoggerProvider::builder()
            .with_resource(resource.clone())
            .with_batch_exporter(log_exporter)
            .build();

        let metric_exporter = opentelemetry_otlp::MetricExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint)
            .build()
            .map_err(otlp)?;
        let meter = SdkMeterProvider::builder()
            .with_resource(resource)
            .with_periodic_exporter(metric_exporter)
            .build();

        tracing_subscriber::registry()
            .with(filter)
            .with(fmt)
            .with(OpenTelemetryTracingBridge::new(&logs))
            .with(tracing_opentelemetry::layer().with_tracer(traces.tracer("svc-streaming")))
            .try_init()
            .map_err(|e| Error::Config(format!("tracing init: {e}")))?;

        let metrics = Arc::new(Metrics::new(&meter)?);
        Ok((
            Self {
                traces: Some(traces),
                logs: Some(logs),
                metrics: Some(meter),
            },
            metrics,
        ))
    }

    /// Flushes and shuts down all exporters (best-effort, errors logged).
    pub fn shutdown(self) {
        if let Some(p) = self.traces {
            if let Err(e) = p.shutdown() {
                tracing::warn!(error = %e, "trace exporter shutdown failed");
            }
        }
        if let Some(p) = self.logs {
            if let Err(e) = p.shutdown() {
                tracing::warn!(error = %e, "log exporter shutdown failed");
            }
        }
        if let Some(p) = self.metrics {
            if let Err(e) = p.shutdown() {
                tracing::warn!(error = %e, "metric exporter shutdown failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

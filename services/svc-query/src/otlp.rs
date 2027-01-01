//! OTLP/tracing initialization for `svc-query`: wires OTel logs, metrics, and
//! traces over OTLP gRPC using standard `OTEL_EXPORTER_OTLP_*` env vars.
//! A missing or unreachable collector never crashes the controller.

use std::sync::Arc;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::EnvFilter;

use crate::error::{Error, Result};
use crate::telemetry::{local_metrics, resolve_endpoint, resolve_service_name, Metrics};

/// Owns OTel SDK providers for graceful flush on shutdown.
pub struct Telemetry {
    traces: Option<SdkTracerProvider>,
    logs: Option<SdkLoggerProvider>,
    metrics: Option<SdkMeterProvider>,
}

impl Telemetry {
    /// Initializes `tracing` and optional OTLP 3-signal exporters.
    pub fn init() -> Result<(Self, Arc<Metrics>)> {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        let fmt = tracing_subscriber::fmt::layer().with_target(true);
        let endpoint = resolve_endpoint(std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok());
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

        let service = resolve_service_name(std::env::var("OTEL_SERVICE_NAME").ok());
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
            .with(tracing_opentelemetry::layer().with_tracer(traces.tracer("svc-query")))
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

    /// Best-effort flush and shutdown of all OTel providers.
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

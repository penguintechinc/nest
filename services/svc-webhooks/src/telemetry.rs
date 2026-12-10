//! Prometheus metrics and `tracing` initialization for `svc-webhooks`.

use prometheus::{
    Encoder, Histogram, HistogramOpts, IntCounter, IntCounterVec, Opts, Registry, TextEncoder,
};
use std::sync::Arc;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Initializes the structured JSON `tracing` subscriber.
pub fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().json())
        .try_init();
}

/// Service metrics exposed on `/metrics`.
#[derive(Clone)]
pub struct WebhookMetrics {
    registry: Arc<Registry>,
    pub events_received: IntCounter,
    pub deliveries_total: IntCounterVec,
    pub delivery_duration: Histogram,
}

impl WebhookMetrics {
    pub fn new() -> Self {
        let registry = Registry::new();

        let events_received = IntCounter::with_opts(Opts::new(
            "nest_webhooks_events_received_total",
            "Total webhook events accepted on /api/v1/events",
        ))
        .expect("valid counter");

        let deliveries_total = IntCounterVec::new(
            Opts::new(
                "nest_webhooks_deliveries_total",
                "Total outbound webhook delivery attempts by outcome",
            ),
            &["outcome"],
        )
        .expect("valid counter vec");

        let delivery_duration = Histogram::with_opts(
            HistogramOpts::new(
                "nest_webhooks_delivery_duration_seconds",
                "Outbound webhook HTTP delivery latency in seconds",
            )
            .buckets(vec![0.01, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0]),
        )
        .expect("valid histogram");

        registry
            .register(Box::new(events_received.clone()))
            .expect("register events_received");
        registry
            .register(Box::new(deliveries_total.clone()))
            .expect("register deliveries_total");
        registry
            .register(Box::new(delivery_duration.clone()))
            .expect("register delivery_duration");

        Self {
            registry: Arc::new(registry),
            events_received,
            deliveries_total,
            delivery_duration,
        }
    }

    pub fn render_prometheus(&self) -> String {
        let encoder = TextEncoder::new();
        let metric_families = self.registry.gather();
        let mut buf = Vec::new();
        let _ = encoder.encode(&metric_families, &mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }
}

impl Default for WebhookMetrics {
    fn default() -> Self {
        Self::new()
    }
}

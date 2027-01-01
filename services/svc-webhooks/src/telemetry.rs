//! Observability instruments for `svc-webhooks`, exported exclusively over
//! OpenTelemetry (OTLP push). Zero HTTP `/metrics` scrape surface is exposed.
//! Labels are bounded to delivery outcome only — never tenant IDs or secrets.

use std::sync::Arc;

use opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use opentelemetry::KeyValue;
use opentelemetry_sdk::metrics::SdkMeterProvider;

/// Default `OTEL_SERVICE_NAME`.
pub const DEFAULT_SERVICE_NAME: &str = "svc-webhooks";

/// OTel instruments for `svc-webhooks` ingestion and outbound delivery.
#[derive(Clone)]
pub struct WebhookMetrics {
    events_received: Counter<u64>,
    deliveries_total: Counter<u64>,
    delivery_duration: Histogram<f64>,
}

impl WebhookMetrics {
    /// Builds instruments against `meter_provider`.
    pub fn new(meter_provider: &SdkMeterProvider) -> Self {
        let meter = meter_provider.meter("svc-webhooks");
        Self {
            events_received: meter.u64_counter("nest_webhooks.events.received").build(),
            deliveries_total: meter.u64_counter("nest_webhooks.deliveries.total").build(),
            delivery_duration: meter
                .f64_histogram("nest_webhooks.delivery.duration")
                .with_unit("s")
                .build(),
        }
    }

    /// Increments the accepted event counter.
    pub fn record_event_received(&self) {
        self.events_received.add(1, &[]);
    }

    /// Records one outbound delivery attempt outcome and latency in seconds.
    pub fn record_delivery(&self, outcome: &str, seconds: f64) {
        self.deliveries_total
            .add(1, &[KeyValue::new("outcome", outcome.to_owned())]);
        self.delivery_duration
            .record(seconds, &[KeyValue::new("outcome", outcome.to_owned())]);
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

/// Builds a [`WebhookMetrics`] backed by an in-process (no-export) provider.
pub fn local_metrics() -> Arc<WebhookMetrics> {
    Arc::new(WebhookMetrics::new(&SdkMeterProvider::builder().build()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_and_service_name_branching() {
        assert_eq!(resolve_endpoint(None), None);
        assert_eq!(resolve_endpoint(Some(String::new())), None);
        assert_eq!(
            resolve_endpoint(Some("http://otel:4317".into())).as_deref(),
            Some("http://otel:4317")
        );
        assert_eq!(resolve_service_name(None), "svc-webhooks");
        assert_eq!(resolve_service_name(Some(String::new())), "svc-webhooks");
        assert_eq!(resolve_service_name(Some("custom".into())), "custom");
    }

    #[test]
    fn records_received_and_delivery_signals() {
        let m = local_metrics();
        m.record_event_received();
        m.record_delivery("success", 0.12);
        m.record_delivery("failed", 1.5);
    }
}

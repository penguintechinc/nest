//! Native `grpc.health.v1` helper wrapping `tonic-health`. Exposes a thin
//! handle so controllers can flip readiness independently of leadership while
//! keeping liveness (`""`) and service-specific health accurate.

use tonic_health::pb::health_server::{Health, HealthServer};
use tonic_health::server::{health_reporter, HealthReporter};

/// Wrapper around `tonic-health`'s reporter bound to one service name.
#[derive(Clone)]
pub struct HealthHandle {
    reporter: HealthReporter,
    service_name: String,
}

impl HealthHandle {
    /// Creates a `grpc.health.v1.Health` server and handle. Marks the overall
    /// server (`""`) `SERVING` and `service_name` `NOT_SERVING` until
    /// [`HealthHandle::set_ready`] is called.
    pub async fn new(service_name: impl Into<String>) -> (Self, HealthServer<impl Health>) {
        let (reporter, service) = health_reporter();
        let service_name = service_name.into();
        reporter
            .set_service_status("", tonic_health::ServingStatus::Serving)
            .await;
        reporter
            .set_service_status(&service_name, tonic_health::ServingStatus::NotServing)
            .await;
        (
            Self {
                reporter,
                service_name,
            },
            service,
        )
    }

    /// Updates readiness for the configured service name.
    pub async fn set_ready(&self, ready: bool) {
        let status = if ready {
            tonic_health::ServingStatus::Serving
        } else {
            tonic_health::ServingStatus::NotServing
        };
        self.reporter
            .set_service_status(&self.service_name, status)
            .await;
    }

    /// Returns the configured gRPC health service name.
    pub fn service_name(&self) -> &str {
        &self.service_name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Request;
    use tonic_health::pb::HealthCheckRequest;

    #[tokio::test]
    async fn health_handle_toggles_serving_status() {
        let (handle, svc) = HealthHandle::new("nest.streaming.v1.Streaming").await;
        assert_eq!(handle.service_name(), "nest.streaming.v1.Streaming");
        let _ = svc;
        handle.set_ready(true).await;
        handle.set_ready(false).await;
        let _req = Request::new(HealthCheckRequest {
            service: handle.service_name().to_string(),
        });
    }
}

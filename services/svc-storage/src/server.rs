//! svc-storage Axum HTTP surface on `:9090`: `/healthz` (liveness), `/readyz`
//! (readiness — true once the kube client is built and the process is initialized, independent of leadership) and
//! `/metrics` (Prometheus text exposition). No tenant data is served; these
//! endpoints are cluster-internal probe/scrape targets only.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;

use crate::telemetry::Metrics;

/// Shared state for the HTTP handlers.
#[derive(Clone)]
pub struct AppState {
    /// Flipped true once initialized (leadership-independent).
    pub ready: Arc<AtomicBool>,
    /// Metrics registry rendered by `/metrics`.
    pub metrics: Arc<Metrics>,
}

/// Builds the probe/metrics router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .with_state(state)
}

/// Liveness: the process is up and serving.
async fn healthz() -> &'static str {
    "ok"
}

/// Readiness: 200 once initialized; leadership decides who acts, not readiness.
async fn readyz(State(s): State<AppState>) -> impl IntoResponse {
    if s.ready.load(Ordering::SeqCst) {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready")
    }
}

/// Prometheus text exposition of the storage metrics.
async fn metrics(State(s): State<AppState>) -> impl IntoResponse {
    match s.metrics.render() {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
            body,
        ),
        Err(e) => {
            tracing::error!(error = %e, "metrics render failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(header::CONTENT_TYPE, "text/plain")],
                String::from("metrics unavailable"),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    fn state(ready: bool) -> AppState {
        AppState {
            ready: Arc::new(AtomicBool::new(ready)),
            metrics: crate::telemetry::local_metrics().expect("metrics"),
        }
    }

    async fn status(app: Router, path: &str) -> StatusCode {
        app.oneshot(Request::get(path).body(Body::empty()).expect("req"))
            .await
            .expect("resp")
            .status()
    }

    #[tokio::test]
    async fn healthz_always_ok() {
        assert_eq!(
            status(router(state(false)), "/healthz").await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn readyz_follows_flag() {
        assert_eq!(
            status(router(state(false)), "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(status(router(state(true)), "/readyz").await, StatusCode::OK);
    }

    #[tokio::test]
    async fn metrics_serves_text() {
        assert_eq!(
            status(router(state(true)), "/metrics").await,
            StatusCode::OK
        );
    }
}

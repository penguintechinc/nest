//! Cluster-internal probe and metrics HTTP surface on `:9090` (`/healthz`,
//! `/readyz`, `/metrics`). No tenant data or client REST endpoints are served.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;

use crate::telemetry::Metrics;

/// Shared state for `/healthz`, `/readyz`, and `/metrics`.
#[derive(Clone)]
pub struct AppState {
    /// Readiness flag flipped to `true` once initialization completes.
    pub ready: Arc<AtomicBool>,
    /// Metrics registry rendered on `/metrics`.
    pub metrics: Arc<Metrics>,
}

/// Builds the `:9090` health and metrics router.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn readyz(State(s): State<AppState>) -> impl IntoResponse {
    if s.ready.load(Ordering::SeqCst) {
        (StatusCode::OK, "ready")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "not ready")
    }
}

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
    async fn probes_and_metrics_behave_as_expected() {
        assert_eq!(
            status(router(state(false)), "/healthz").await,
            StatusCode::OK
        );
        assert_eq!(
            status(router(state(false)), "/readyz").await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(status(router(state(true)), "/readyz").await, StatusCode::OK);
        assert_eq!(
            status(router(state(true)), "/metrics").await,
            StatusCode::OK
        );
    }
}

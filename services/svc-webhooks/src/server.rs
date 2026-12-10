//! Axum HTTP server for `svc-webhooks`.

use axum::{
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde_json::json;

use crate::contract::{WebhookEvent, MAX_EVENT_BYTES};
use crate::dispatcher::DispatcherHandle;
use crate::telemetry::WebhookMetrics;

#[derive(Clone)]
pub struct AppState {
    pub dispatcher: DispatcherHandle,
    pub metrics: WebhookMetrics,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/v1/events", post(ingest_event))
        .route("/healthz", get(healthz))
        .route("/readyz", get(healthz))
        .route("/metrics", get(metrics))
        .with_state(state)
}

async fn healthz() -> impl IntoResponse {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    (StatusCode::OK, state.metrics.render_prometheus())
}

async fn ingest_event(State(state): State<AppState>, body: Bytes) -> impl IntoResponse {
    if body.is_empty() || body.len() > MAX_EVENT_BYTES {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "payload size out of bounds" })),
        );
    }

    let event = match WebhookEvent::from_bytes(&body) {
        Ok(ev) => ev,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": e.to_string() })),
            );
        }
    };

    state.metrics.events_received.inc();
    if !state.dispatcher.try_enqueue(event.clone(), body.to_vec()) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "dispatcher queue full" })),
        );
    }

    (
        StatusCode::ACCEPTED,
        Json(json!({
            "accepted": true,
            "event_id": event.event_id.hyphenated().to_string()
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Arc;
    use tower::ServiceExt;

    use crate::dispatcher::{Dispatcher, DispatcherConfig, NoopStatusUpdater};
    use crate::subscriptions::SubscriptionCache;

    fn test_app() -> Router {
        let metrics = WebhookMetrics::new();
        let dispatcher = Dispatcher::spawn(
            DispatcherConfig::default(),
            SubscriptionCache::new(),
            metrics.clone(),
            Arc::new(NoopStatusUpdater),
        );
        router(AppState {
            dispatcher,
            metrics,
        })
    }

    #[tokio::test]
    async fn accepts_valid_wh01_event() {
        let app = test_app();
        let raw = br#"{"actor_id":null,"container_id":null,"correlation_id":null,"event_id":"11111111-1111-4111-8111-111111111111","event_name":"database.created","event_type":201,"occurred_at":"2026-11-06T12:00:00.000000Z","resource_id":"33333333-3333-4333-8333-333333333333","resource_kind":2,"schema_version":1,"tenant_id":"22222222-2222-4222-8222-222222222222"}"#;
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/events")
                    .header("content-type", "application/json")
                    .body(Body::from(&raw[..]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    #[tokio::test]
    async fn rejects_invalid_event() {
        let app = test_app();
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/events")
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

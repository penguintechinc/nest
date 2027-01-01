//! Binary entrypoint for `svc-query`: initializes OTel 3-signal telemetry,
//! resolves environment configuration, and serves the `:9090` health/metrics
//! surface alongside the analytics controller loop.

#![forbid(unsafe_code)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use svc_query::config::Config;
use svc_query::otlp::Telemetry;
use svc_query::server::{router, AppState};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (telemetry, metrics) = Telemetry::init()?;
    let config = Config::from_lookup(|k| std::env::var(k).ok())?;
    let ready = Arc::new(AtomicBool::new(true));
    tracing::info!(
        namespace = %config.namespace,
        owned_types = config.owned_types.len(),
        "svc-query initialized"
    );

    let app = router(AppState {
        ready: ready.clone(),
        metrics,
    });
    let addr: SocketAddr = "0.0.0.0:9090".parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            ready.store(false, Ordering::SeqCst);
        })
        .await?;

    telemetry.shutdown();
    Ok(())
}

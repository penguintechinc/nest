//! Shared Tonic gRPC server builder, health-only serving wrapper, and mTLS
//! `grpc.health.v1` probe client.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::sync::watch;
use tonic::transport::{Channel, ClientTlsConfig, Server, ServerTlsConfig};
use tonic_health::pb::health_client::HealthClient;
use tonic_health::pb::{health_check_response::ServingStatus, HealthCheckRequest};

use crate::error::GrpcError;
use crate::health::HealthHandle;
use crate::tls::{ensure_crypto_provider, load_client_tls_from_env};

/// Default RPC timeout applied to Nest Tonic gRPC servers.
pub const DEFAULT_GRPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Configures a Tonic [`Server`] with mandatory mTLS (`ServerTlsConfig`) and
/// a bounded per-request timeout.
pub fn build_grpc_server(tls: ServerTlsConfig, timeout: Duration) -> Result<Server, GrpcError> {
    ensure_crypto_provider();
    Ok(Server::builder().tls_config(tls)?.timeout(timeout))
}

/// Serves only `grpc.health.v1` over ECC P-256 mTLS at `addr`, mirroring
/// `ready_rx` into `service_name`'s serving status until `shutdown` fires.
/// Keeps controller crates free of direct `tonic`/`tower`/`http` dependencies.
pub async fn serve_health_only(
    addr: SocketAddr,
    tls: ServerTlsConfig,
    service_name: &str,
    mut ready_rx: watch::Receiver<bool>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), GrpcError> {
    let (health, health_svc) = HealthHandle::new(service_name).await;
    let initial_ready = *ready_rx.borrow();
    health.set_ready(initial_ready).await;

    let mut ready_stop = shutdown.clone();
    let watcher = tokio::spawn(async move {
        loop {
            let next_ready = tokio::select! {
                res = ready_rx.changed() => {
                    if res.is_err() {
                        None
                    } else {
                        Some(*ready_rx.borrow())
                    }
                }
                _ = ready_stop.changed() => {
                    if *ready_stop.borrow() {
                        None
                    } else {
                        continue;
                    }
                }
            };
            match next_ready {
                Some(is_ready) => health.set_ready(is_ready).await,
                None => break,
            }
        }
    });

    let mut server = build_grpc_server(tls, DEFAULT_GRPC_TIMEOUT)?;
    let served = server
        .add_service(health_svc)
        .serve_with_shutdown(addr, async move {
            let _ = shutdown.wait_for(|stop| *stop).await;
        })
        .await;
    let _ = watcher.await;
    served.map_err(GrpcError::from)
}

/// Executes a native `grpc.health.v1.Health/Check` probe over mTLS against
/// `endpoint` (e.g. `https://127.0.0.1:9090`) for `service`. Returns `Ok(())`
/// only when the peer reports `SERVING`.
pub async fn probe_health(
    endpoint: &str,
    service: &str,
    tls: ClientTlsConfig,
) -> Result<(), GrpcError> {
    ensure_crypto_provider();
    let channel: Channel = Channel::from_shared(endpoint.to_string())
        .map_err(|e| GrpcError::Config(format!("invalid health endpoint: {e}")))?
        .tls_config(tls)?
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(3))
        .connect()
        .await?;
    let mut client = HealthClient::new(channel);
    let resp = client
        .check(HealthCheckRequest {
            service: service.to_string(),
        })
        .await
        .map_err(|e| GrpcError::Config(format!("grpc health check failed: {e}")))?
        .into_inner();
    if resp.status == ServingStatus::Serving as i32 {
        Ok(())
    } else {
        Err(GrpcError::Config(format!(
            "grpc health status not SERVING: {}",
            resp.status
        )))
    }
}

/// Runs the CLI `healthcheck` probe using `NEST_GRPC_HEALTH_ENDPOINT`
/// (falling back to `default_endpoint`), `NEST_GRPC_TLS_SERVER_NAME` (default
/// `localhost`), and mTLS paths from `NEST_GRPC_TLS_*`.
pub async fn run_healthcheck(default_endpoint: &str, service_name: &str) -> Result<(), GrpcError> {
    let endpoint = std::env::var("NEST_GRPC_HEALTH_ENDPOINT")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| default_endpoint.to_string());
    let server_name = std::env::var("NEST_GRPC_TLS_SERVER_NAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "localhost".to_string());
    let tls = load_client_tls_from_env(&server_name)?;
    probe_health(&endpoint, service_name, tls).await
}

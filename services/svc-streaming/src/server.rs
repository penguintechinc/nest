//! `svc-streaming` gRPC health surface on `:9090`: native `grpc.health.v1`
//! served over ECC P-256 mTLS via `nest-grpc`. Zero HTTP/REST endpoints are
//! exposed; metrics push exclusively via OTLP.

use std::net::SocketAddr;

use nest_grpc::{load_server_tls_from_env, run_healthcheck, serve_health_only};
use tokio::sync::watch;

use crate::error::{Error, Result};

/// gRPC health service name reported for `svc-streaming`.
pub const HEALTH_SERVICE_NAME: &str = "nest.streaming.v1.StreamingController";
/// Default local healthcheck endpoint used by the `healthcheck` subcommand.
pub const DEFAULT_HEALTH_ENDPOINT: &str = "https://127.0.0.1:9090";

/// Serves `grpc.health.v1` over ECC P-256 mTLS at `addr` until `shutdown` fires.
pub async fn serve(
    addr: SocketAddr,
    ready_rx: watch::Receiver<bool>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let tls =
        load_server_tls_from_env().map_err(|e| Error::Config(format!("gRPC mTLS config: {e}")))?;
    serve_health_only(addr, tls, HEALTH_SERVICE_NAME, ready_rx, shutdown)
        .await
        .map_err(|e| Error::Config(format!("gRPC server failed: {e}")))
}

/// Runs the native mTLS `grpc.health.v1.Health/Check` CLI probe.
pub async fn healthcheck() -> Result<()> {
    run_healthcheck(DEFAULT_HEALTH_ENDPOINT, HEALTH_SERVICE_NAME)
        .await
        .map_err(|e| Error::Config(format!("healthcheck: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_constants_match_contract() {
        assert_eq!(HEALTH_SERVICE_NAME, "nest.streaming.v1.StreamingController");
        assert_eq!(DEFAULT_HEALTH_ENDPOINT, "https://127.0.0.1:9090");
    }
}

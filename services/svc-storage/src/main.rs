//! Nest `svc-storage`: DataResource storage controller for object/volume
//! categories. Reconciles external cloud storage via `nest-storage-provider`.
//!
//! Binary entrypoint initializes OTel telemetry, serves native `grpc.health.v1`
//! over ECC P-256 mTLS on `:9090` (zero HTTP surface), supports the
//! `healthcheck` subcommand, and shuts down cleanly on SIGTERM/SIGINT.
//! Reconciler loop wiring lands with Phase 2a's remaining controller slice.

pub mod categories;
pub mod config;
pub mod controller;
pub mod crd;
pub mod error;
pub mod finalizer;
pub mod gate;
pub mod lease;
pub mod lease_io;
pub mod namespace;
pub mod otlp;
pub mod server;
pub mod status;
pub mod store;
pub mod telemetry;

use std::net::SocketAddr;

use tokio::sync::watch;

use crate::error::{Error, Result};

/// Default gRPC health listen address (zero HTTP surface).
const LISTEN_ADDR: &str = "0.0.0.0:9090";

/// Resolves on SIGTERM or SIGINT.
async fn termination() -> Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let io = |e: std::io::Error| Error::Config(format!("signal handler: {e}"));
    let mut term = signal(SignalKind::terminate()).map_err(io)?;
    let mut int = signal(SignalKind::interrupt()).map_err(io)?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    Ok(())
}

/// Starts OTel telemetry and the ECC P-256 mTLS `grpc.health.v1` server.
async fn run() -> Result<()> {
    let (telemetry, _metrics) = otlp::Telemetry::init()?;
    let outcome = run_inner().await;
    if let Err(e) = &outcome {
        tracing::error!(error = %e, "svc-storage exiting with error");
    }
    telemetry.shutdown();
    outcome
}

/// Body of [`run`] after telemetry is initialized.
async fn run_inner() -> Result<()> {
    let raw_addr = std::env::var("NEST_GRPC_LISTEN_ADDR")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| LISTEN_ADDR.to_string());
    let addr: SocketAddr = raw_addr
        .parse()
        .map_err(|e| Error::Config(format!("invalid NEST_GRPC_LISTEN_ADDR '{raw_addr}': {e}")))?;

    let (stop_tx, stop_rx) = watch::channel(false);
    let (ready_tx, ready_rx) = watch::channel(false);

    let sig_tx = stop_tx.clone();
    tokio::spawn(async move {
        match termination().await {
            Ok(()) => tracing::info!("termination signal received; shutting down"),
            Err(e) => tracing::error!(error = %e, "signal handling unavailable"),
        }
        let _ = sig_tx.send(true);
    });

    // Readiness flips true once initialized; controller reconcile loop wiring
    // attaches in the remaining Phase 2a slice.
    let _ = ready_tx.send(true);
    let res = server::serve(addr, ready_rx, stop_rx).await;
    let _ = ready_tx.send(false);
    let _ = stop_tx.send(true);
    res
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let outcome = if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        server::healthcheck().await
    } else {
        run().await
    };
    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("svc-storage: fatal: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

//! `svc-streaming`: Nest's Valkey Streams-backed event/strangler service.
//! Binary entrypoint: wires telemetry, a Lease-based leader election, the
//! `kube::runtime::Controller` (filtered to owned `streaming` types) and the
//! Axum probe/metrics server, and shuts everything down on SIGTERM/SIGINT.
//!
//! Service identity (SPIFFE): the Helm chart annotates the pod for SPIFFE
//! SVID issuance (`spiffe://penguintech.io/<env>/svc-streaming`). This
//! controller's only peers are the Kubernetes API (ServiceAccount token) and
//! the PostHog flag endpoint, so no workload-API mTLS is established here
//! yet; any future inter-service listener must accept X.509-SVID mTLS.

pub mod controller;
pub mod crd;
pub mod error;
pub mod gate;
pub mod lease;
pub mod lease_io;
pub mod otlp;
pub mod reconcile;
pub mod server;
pub mod telemetry;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt as _;
use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::coordination::v1::Lease;
use k8s_openapi::api::core::v1::{ConfigMap, Secret, Service};
use k8s_openapi::api::policy::v1::PodDisruptionBudget;
use kube::runtime::controller::Action;
use kube::runtime::{watcher, Controller};
use kube::{Api, Client};
use tokio::sync::watch;

use crate::crd::DataResource;
use crate::error::{Error, Result};

/// Name of the leader-election Lease object.
const LEASE_NAME: &str = "svc-streaming-leader";
/// Probe/metrics listen address (Prometheus scrape port per standards).
const LISTEN_ADDR: &str = "0.0.0.0:9090";

/// Controller context: the reconciler's context plus the strangler set and
/// metrics. Passed to every reconcile call.
struct Runtime {
    inner: Arc<reconcile::Context>,
    owned: BTreeSet<String>,
    metrics: Arc<telemetry::Metrics>,
}

/// Reconcile entry point wired into `Controller::run`. Skips (without
/// adding a finalizer) any resource outside the owned `streaming` set, and
/// records outcome + latency for owned ones.
async fn reconcile_guarded(dr: Arc<DataResource>, rt: Arc<Runtime>) -> Result<Action> {
    if !controller::owns(&dr, &rt.owned) {
        return Ok(Action::await_change());
    }
    let started = Instant::now();
    let result = reconcile::reconcile(dr, rt.inner.clone()).await;
    rt.metrics
        .record_reconcile(result.is_ok(), started.elapsed().as_secs_f64());
    result
}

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

/// Blocks until this replica holds the lease (or shutdown is requested,
/// returning `false`).
async fn acquire_leadership(
    elector: &lease_io::LeaderElector,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<bool> {
    loop {
        if *shutdown.borrow() {
            return Ok(false);
        }
        match elector.try_acquire_or_renew().await {
            Ok(true) => return Ok(true),
            Ok(false) => tracing::info!("lease held by another replica; standing by"),
            Err(e) => tracing::warn!(error = %e, "lease acquire attempt failed"),
        }
        tokio::select! {
            _ = tokio::time::sleep(lease::RENEW_INTERVAL) => {}
            _ = shutdown.changed() => {}
        }
    }
}

/// Renews the lease until shutdown; sends `true` on `lost` if leadership is
/// lost or renewals keep failing past the lease duration.
async fn renew_loop(
    elector: Arc<lease_io::LeaderElector>,
    mut shutdown: watch::Receiver<bool>,
    lost: watch::Sender<bool>,
) {
    let mut last_ok = Instant::now();
    loop {
        tokio::select! {
            _ = tokio::time::sleep(lease::RENEW_INTERVAL) => {}
            _ = shutdown.changed() => return,
        }
        match elector.try_acquire_or_renew().await {
            Ok(true) => last_ok = Instant::now(),
            Ok(false) => {
                tracing::error!("leadership lost");
                let _ = lost.send(true);
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "lease renewal failed");
                if lease::should_step_down(last_ok.elapsed()) {
                    tracing::error!("lease renewals failing past lease duration; stepping down");
                    let _ = lost.send(true);
                    return;
                }
            }
        }
    }
}

/// Runs the controller under the lease until shutdown or leadership loss.
async fn run() -> Result<()> {
    let (telemetry, metrics) = otlp::Telemetry::init()?;
    let outcome = run_inner(metrics).await;
    if let Err(e) = &outcome {
        tracing::error!(error = %e, "svc-streaming exiting with error");
    }
    telemetry.shutdown();
    outcome
}

/// Body of [`run`] after telemetry is up.
async fn run_inner(metrics: Arc<telemetry::Metrics>) -> Result<()> {
    let owned = controller::parse_owned_types(
        &std::env::var(controller::OWNED_TYPES_ENV).unwrap_or_default(),
    );
    if owned.is_empty() {
        return Err(Error::Config(format!(
            "{} is unset or empty; refusing to start with no owned types",
            controller::OWNED_TYPES_ENV
        )));
    }

    let client = Client::try_default()
        .await
        .map_err(|e| Error::Config(format!("cannot build Kubernetes client: {e}")))?;
    // Probe the API server so an unreachable cluster fails fast and clearly.
    client
        .apiserver_version()
        .await
        .map_err(|e| Error::Config(format!("Kubernetes API server unreachable: {e}")))?;

    let flags = nest_gating::PostHogFlagProvider::from_env()
        .map_err(|e| Error::Config(format!("PostHog flag provider: {e:#}")))?;
    let gate = nest_gating::Gate::new(flags, nest_gating::UnconfiguredTierProvider);
    let rt = Arc::new(Runtime {
        inner: Arc::new(reconcile::Context {
            client: client.clone(),
            gate: Arc::new(gate),
        }),
        owned,
        metrics: metrics.clone(),
    });

    let (stop_tx, stop_rx) = watch::channel(false);
    let ready = Arc::new(AtomicBool::new(false));

    let listener = tokio::net::TcpListener::bind(LISTEN_ADDR)
        .await
        .map_err(|e| Error::Config(format!("bind {LISTEN_ADDR}: {e}")))?;
    let app = server::router(server::AppState {
        ready: ready.clone(),
        metrics,
    });
    let mut http_stop = stop_rx.clone();
    let http = tokio::spawn(async move {
        let served = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = http_stop.wait_for(|s| *s).await;
            })
            .await;
        if let Err(e) = served {
            tracing::error!(error = %e, "http server failed");
        }
    });

    let sig_tx = stop_tx.clone();
    tokio::spawn(async move {
        match termination().await {
            Ok(()) => tracing::info!("termination signal received; shutting down"),
            Err(e) => tracing::error!(error = %e, "signal handling unavailable"),
        }
        let _ = sig_tx.send(true);
    });

    let ns = std::env::var("NEST_NAMESPACE").unwrap_or_else(|_| "default".to_string());
    let identity = std::env::var("POD_NAME")
        .unwrap_or_else(|_| format!("svc-streaming-{}", std::process::id()));
    let elector = Arc::new(lease_io::LeaderElector::new(
        Api::<Lease>::namespaced(client.clone(), &ns),
        LEASE_NAME,
        identity,
    ));

    // Readiness is leadership-independent: the kube client is built and the
    // process is up, so standbys are Ready and rollouts never stall on the lease.
    ready.store(true, Ordering::SeqCst);

    let mut wait = stop_rx.clone();
    let result = if acquire_leadership(&elector, &mut wait).await? {
        tracing::info!("leadership acquired; starting controller");
        let (lost_tx, mut lost_rx) = watch::channel(false);
        let renew = tokio::spawn(renew_loop(elector.clone(), stop_rx.clone(), lost_tx));

        let mut ctl_stop = stop_rx.clone();
        let shutdown = async move {
            tokio::select! {
                _ = ctl_stop.wait_for(|s| *s) => {}
                _ = lost_rx.wait_for(|l| *l) => {}
            }
        };
        let cfg = watcher::Config::default();
        Controller::new(Api::<DataResource>::all(client.clone()), cfg.clone())
            .owns(Api::<StatefulSet>::all(client.clone()), cfg.clone())
            .owns(Api::<Service>::all(client.clone()), cfg.clone())
            .owns(Api::<Secret>::all(client.clone()), cfg.clone())
            .owns(Api::<ConfigMap>::all(client.clone()), cfg.clone())
            .owns(Api::<PodDisruptionBudget>::all(client.clone()), cfg)
            .graceful_shutdown_on(shutdown)
            .run(reconcile_guarded, controller::error_policy, rt)
            .for_each(|res| async move {
                if let Err(e) = res {
                    tracing::warn!(error = %e, "controller event error");
                }
            })
            .await;

        ready.store(false, Ordering::SeqCst);
        let _ = stop_tx.send(true);
        let _ = renew.await;
        if let Err(e) = elector.release().await {
            tracing::warn!(error = %e, "lease release failed");
        }
        Ok(())
    } else {
        Ok(())
    };
    let _ = stop_tx.send(true);
    let _ = http.await;
    result
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("svc-streaming: fatal: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

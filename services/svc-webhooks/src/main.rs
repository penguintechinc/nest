//! Entrypoint for `svc-webhooks`. Serves `nest.webhooks.v1.WebhookDispatcherService`
//! and `grpc.health.v1.Health` exclusively over ECC P-256 mTLS gRPC (zero HTTP
//! surface), authenticates inter-service callers via ES256 JWS / nested JWE,
//! supports the `healthcheck` CLI subcommand, and exports OTel 3-signal telemetry.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, ListParams, Patch, PatchParams};
use kube::runtime::watcher::{self, Event};
use kube::Client;
use nest_grpc::jwt::{JwtConfig, JwtVerifier};
use nest_grpc::tls::{
    load_server_tls_from_env, DEFAULT_SPIFFE_TRUST_DOMAIN, SPIFFE_TRUST_DOMAIN_ENV,
};
use nest_grpc::{
    build_grpc_server, run_healthcheck, AuthInterceptor, HealthHandle, DEFAULT_GRPC_TIMEOUT,
};
use serde_json::json;
use tokio::sync::watch;
use tracing::{info, warn};
use uuid::Uuid;

use svc_webhooks::crd::WebhookSubscription;
use svc_webhooks::dispatcher::{
    DeliveryOutcome, Dispatcher, DispatcherConfig, NoopStatusUpdater, StatusUpdater,
};
use svc_webhooks::otlp::Telemetry;
use svc_webhooks::proto::WebhookDispatcherServiceServer;
use svc_webhooks::server::{WebhookGrpcService, WRITE_SCOPE};
use svc_webhooks::subscriptions::{SubscriptionCache, SubscriptionLoader, SubscriptionRecord};

const DEFAULT_GRPC_PORT: u16 = 8088;
const DEFAULT_HEALTH_ENDPOINT: &str = "https://127.0.0.1:8088";
const DEFAULT_ISSUER: &str = "spiffe://penguintech.io/alpha/hub-api";
const DEFAULT_AUDIENCE: &str = "svc-webhooks";

fn unix_to_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

struct KubeStatusUpdater {
    client: Client,
    max_consecutive_failures: i32,
}

impl StatusUpdater for KubeStatusUpdater {
    fn record_outcome<'a>(
        &'a self,
        sub: &'a SubscriptionRecord,
        outcome: &'a DeliveryOutcome,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let api: Api<WebhookSubscription> =
                Api::namespaced(self.client.clone(), &sub.namespace);
            let status_patch = match outcome {
                DeliveryOutcome::Success => {
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    json!({
                        "status": {
                            "lastDeliveredAt": unix_to_rfc3339(ts),
                            "failureCount": 0,
                            "state": "active",
                            "lastError": ""
                        }
                    })
                }
                DeliveryOutcome::Failed { error } => {
                    let new_count = sub.failure_count.saturating_add(1);
                    let state = if new_count >= self.max_consecutive_failures {
                        "suspended"
                    } else {
                        "active"
                    };
                    json!({
                        "status": {
                            "failureCount": new_count,
                            "state": state,
                            "lastError": error.chars().take(256).collect::<String>()
                        }
                    })
                }
            };

            if let Err(e) = api
                .patch_status(
                    &sub.cr_name,
                    &PatchParams::apply("svc-webhooks"),
                    &Patch::Merge(&status_patch),
                )
                .await
            {
                warn!(sub = %sub.cr_name, error = %e, "failed to patch WebhookSubscription status");
            }
        })
    }
}

struct KubeSubscriptionLoader {
    client: Client,
}

impl SubscriptionLoader for KubeSubscriptionLoader {
    fn load_tenant<'a>(
        &'a self,
        tenant_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<Vec<SubscriptionRecord>>> + Send + 'a>> {
        Box::pin(async move {
            let api: Api<WebhookSubscription> = Api::all(self.client.clone());
            let list = api.list(&ListParams::default()).await?;
            let mut records = Vec::new();
            for cr in list.items {
                if Uuid::parse_str(cr.spec.tenant.trim()).ok() != Some(tenant_id) {
                    continue;
                }
                let ns = cr.metadata.namespace.as_deref().unwrap_or("default");
                let key = match cr.spec.secret_ref.as_deref() {
                    Some(secret_ref) => load_signing_key(&self.client, ns, secret_ref).await,
                    None => None,
                };
                if let Some(rec) = SubscriptionRecord::from_cr(&cr, key) {
                    records.push(rec);
                }
            }
            Ok(records)
        })
    }
}

async fn load_signing_key(client: &Client, namespace: &str, secret_ref: &str) -> Option<Vec<u8>> {
    let secrets: Api<Secret> = Api::namespaced(client.clone(), namespace);
    match secrets.get(secret_ref).await {
        Ok(sec) => sec
            .data
            .and_then(|mut d| d.remove("signing-key"))
            .map(|b| b.0),
        Err(e) => {
            warn!(secret = %secret_ref, namespace = %namespace, error = %e, "failed to read signing secret");
            None
        }
    }
}

async fn seed_initial_subscriptions(client: &Client, cache: &SubscriptionCache) {
    let api: Api<WebhookSubscription> = Api::all(client.clone());
    match api.list(&ListParams::default()).await {
        Ok(list) => {
            let mut records = Vec::new();
            for cr in list.items {
                let ns = cr.metadata.namespace.as_deref().unwrap_or("default");
                let key = match cr.spec.secret_ref.as_deref() {
                    Some(secret_ref) => load_signing_key(client, ns, secret_ref).await,
                    None => None,
                };
                if let Some(rec) = SubscriptionRecord::from_cr(&cr, key) {
                    records.push(rec);
                }
            }
            info!(count = records.len(), "seeded WebhookSubscription cache");
            cache.seed(records);
        }
        Err(e) => warn!(error = %e, "initial WebhookSubscription cache seed failed"),
    }
}

async fn run_kube_watcher(
    client: Client,
    cache: SubscriptionCache,
    mut stop_rx: watch::Receiver<bool>,
) {
    let api: Api<WebhookSubscription> = Api::all(client.clone());
    let mut stream = watcher::watcher(api, watcher::Config::default()).boxed();
    loop {
        let item = tokio::select! {
            next = stream.next() => match next {
                Some(it) => it,
                None => break,
            },
            _ = stop_rx.wait_for(|stop| *stop) => break,
        };
        match item {
            Ok(Event::Apply(cr)) | Ok(Event::InitApply(cr)) => {
                let ns = cr.metadata.namespace.as_deref().unwrap_or("default");
                let key = match cr.spec.secret_ref.as_deref() {
                    Some(secret_ref) => load_signing_key(&client, ns, secret_ref).await,
                    None => None,
                };
                if let Some(rec) = SubscriptionRecord::from_cr(&cr, key) {
                    cache.upsert(rec);
                }
            }
            Ok(Event::Delete(cr)) => {
                if let Some(name) = cr.metadata.name.as_deref() {
                    let ns = cr.metadata.namespace.as_deref().unwrap_or("default");
                    let public_id = cr
                        .spec
                        .public_id
                        .as_deref()
                        .and_then(|s| Uuid::parse_str(s.trim()).ok());
                    cache.remove_by_cr(ns, name, public_id);
                    if let Ok(tenant_id) = Uuid::parse_str(cr.spec.tenant.trim()) {
                        cache.invalidate(tenant_id);
                    }
                }
            }
            Ok(Event::Init) | Ok(Event::InitDone) => {}
            Err(e) => {
                warn!(error = %e, "WebhookSubscription watcher error");
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                    _ = stop_rx.wait_for(|stop| *stop) => break,
                }
            }
        }
    }
}

fn load_jwt_verifier() -> anyhow::Result<Arc<JwtVerifier>> {
    let issuer = std::env::var("NEST_GRPC_JWT_ISSUER")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_ISSUER.to_string());
    let audience = std::env::var("NEST_GRPC_JWT_AUDIENCE")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_AUDIENCE.to_string());
    let pub_key_path = std::env::var("NEST_GRPC_JWT_ISSUER_PUBLIC_KEY_PATH")
        .map_err(|_| anyhow::anyhow!("NEST_GRPC_JWT_ISSUER_PUBLIC_KEY_PATH is required"))?;
    let pub_pem = std::fs::read_to_string(&pub_key_path)
        .map_err(|e| anyhow::anyhow!("read {pub_key_path}: {e}"))?;
    let dec_pem = match std::env::var("NEST_GRPC_JWT_DECRYPTION_KEY_PATH") {
        Ok(path) if !path.trim().is_empty() => {
            Some(std::fs::read_to_string(&path).map_err(|e| anyhow::anyhow!("read {path}: {e}"))?)
        }
        _ => None,
    };
    let mut cfg = JwtConfig::from_pems(issuer, audience, &pub_pem, dec_pem.as_deref())?;
    cfg.require_jwe = std::env::var("NEST_GRPC_REQUIRE_JWE").as_deref() == Ok("true");
    Ok(Arc::new(JwtVerifier::new(cfg)))
}

async fn termination() -> anyhow::Result<()> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::select! {
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    Ok(())
}

async fn run() -> anyhow::Result<()> {
    let (telemetry, metrics) = Telemetry::init()?;
    let outcome = run_inner(metrics).await;
    if let Err(e) = &outcome {
        tracing::error!(error = %e, "svc-webhooks exiting with error");
    }
    telemetry.shutdown();
    outcome
}

async fn run_inner(metrics: Arc<svc_webhooks::telemetry::WebhookMetrics>) -> anyhow::Result<()> {
    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_GRPC_PORT);
    let allow_http = std::env::var("ALLOW_INSECURE_WEBHOOKS").as_deref() == Ok("true");
    let allow_private_ips = std::env::var("ALLOW_PRIVATE_WEBHOOK_IPS").as_deref() == Ok("true");
    let trust_domain = std::env::var(SPIFFE_TRUST_DOMAIN_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SPIFFE_TRUST_DOMAIN.to_string());
    let require_spiffe = std::env::var("NEST_GRPC_REQUIRE_SPIFFE").as_deref() != Ok("false");

    let tls = load_server_tls_from_env()?;
    let verifier = load_jwt_verifier()?;
    let interceptor = AuthInterceptor::new(verifier, vec![WRITE_SCOPE.to_string()])
        .with_spiffe_trust_domain(trust_domain, require_spiffe);

    let config = DispatcherConfig {
        allow_http,
        allow_private_ips,
        ..Default::default()
    };

    let (stop_tx, mut stop_rx) = watch::channel(false);
    tokio::spawn(async move {
        if let Err(e) = termination().await {
            tracing::error!(error = %e, "signal handler error");
        }
        let _ = stop_tx.send(true);
    });

    let (cache, status_updater): (SubscriptionCache, Arc<dyn StatusUpdater>) =
        match Client::try_default().await {
            Ok(client) => {
                info!("connected to Kubernetes API; seeding and watching WebhookSubscription");
                let loader = Arc::new(KubeSubscriptionLoader {
                    client: client.clone(),
                });
                let cache = SubscriptionCache::with_loader(loader);
                seed_initial_subscriptions(&client, &cache).await;
                let watch_cache = cache.clone();
                let watch_client = client.clone();
                let watch_stop = stop_rx.clone();
                tokio::spawn(async move {
                    run_kube_watcher(watch_client, watch_cache, watch_stop).await;
                });
                (
                    cache,
                    Arc::new(KubeStatusUpdater {
                        client,
                        max_consecutive_failures: config.max_consecutive_failures,
                    }),
                )
            }
            Err(e) => {
                warn!(error = %e, "Kubernetes client unavailable; running without CRD watcher");
                (SubscriptionCache::new(), Arc::new(NoopStatusUpdater))
            }
        };

    let dispatcher = Dispatcher::spawn(config, cache, Arc::clone(&metrics), status_updater);
    let grpc_svc = WebhookDispatcherServiceServer::with_interceptor(
        WebhookGrpcService::new(dispatcher, metrics),
        interceptor,
    );
    let (health, health_svc) = HealthHandle::new(svc_webhooks::proto::SERVICE_NAME).await;
    health.set_ready(true).await;

    let addr: SocketAddr = match std::env::var("NEST_GRPC_LISTEN_ADDR") {
        Ok(raw) if !raw.trim().is_empty() => raw
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid NEST_GRPC_LISTEN_ADDR '{raw}': {e}"))?,
        _ => SocketAddr::from(([0, 0, 0, 0], port)),
    };
    info!(%addr, "svc-webhooks gRPC mTLS server listening");
    let mut server = build_grpc_server(tls, DEFAULT_GRPC_TIMEOUT)?;
    server
        .add_service(health_svc)
        .add_service(grpc_svc)
        .serve_with_shutdown(addr, async move {
            let _ = stop_rx.wait_for(|stop| *stop).await;
            health.set_ready(false).await;
        })
        .await?;
    Ok(())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    let outcome = if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        run_healthcheck(DEFAULT_HEALTH_ENDPOINT, svc_webhooks::proto::SERVICE_NAME)
            .await
            .map_err(anyhow::Error::from)
    } else {
        run().await
    };
    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("svc-webhooks: fatal: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

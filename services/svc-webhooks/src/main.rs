//! Entrypoint for `svc-webhooks`.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use k8s_openapi::api::core::v1::Secret;
use kube::api::{Api, Patch, PatchParams};
use kube::runtime::watcher::{self, Event};
use kube::Client;
use serde_json::json;
use tokio::net::TcpListener;
use tracing::{info, warn};

use svc_webhooks::crd::WebhookSubscription;
use svc_webhooks::dispatcher::{
    DeliveryOutcome, Dispatcher, DispatcherConfig, NoopStatusUpdater, StatusUpdater,
};
use svc_webhooks::server::{router, AppState};
use svc_webhooks::subscriptions::{SubscriptionCache, SubscriptionRecord};
use svc_webhooks::telemetry::{init_tracing, WebhookMetrics};

fn unix_to_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (epoch 1970-01-01).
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

async fn run_kube_watcher(client: Client, cache: SubscriptionCache) {
    let api: Api<WebhookSubscription> = Api::all(client.clone());
    let mut stream = watcher::watcher(api, watcher::Config::default()).boxed();
    while let Some(item) = stream.next().await {
        match item {
            Ok(Event::Apply(cr)) | Ok(Event::InitApply(cr)) => {
                let ns = cr.metadata.namespace.as_deref().unwrap_or("default");
                let key = match cr.spec.secret_ref.as_deref() {
                    Some(secret_ref) => load_signing_key(&client, ns, secret_ref).await,
                    None => None,
                };
                if let Some(rec) = SubscriptionRecord::from_cr(&cr, key) {
                    cache.upsert(rec).await;
                }
            }
            Ok(Event::Delete(cr)) => {
                if let Some(name) = cr.metadata.name.as_deref() {
                    let ns = cr.metadata.namespace.as_deref().unwrap_or("default");
                    cache.remove(ns, name).await;
                }
            }
            Ok(Event::Init) | Ok(Event::InitDone) => {}
            Err(e) => warn!(error = %e, "WebhookSubscription watcher error"),
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8088);
    let allow_http = std::env::var("ALLOW_INSECURE_WEBHOOKS").as_deref() == Ok("true");
    let allow_private_ips = std::env::var("ALLOW_PRIVATE_WEBHOOK_IPS").as_deref() == Ok("true");

    let config = DispatcherConfig {
        allow_http,
        allow_private_ips,
        ..Default::default()
    };

    let cache = SubscriptionCache::new();
    let metrics = WebhookMetrics::new();

    let status_updater: Arc<dyn StatusUpdater> = match Client::try_default().await {
        Ok(client) => {
            info!("connected to Kubernetes API; starting WebhookSubscription watcher");
            let watch_cache = cache.clone();
            let watch_client = client.clone();
            tokio::spawn(async move {
                run_kube_watcher(watch_client, watch_cache).await;
            });
            Arc::new(KubeStatusUpdater {
                client,
                max_consecutive_failures: config.max_consecutive_failures,
            })
        }
        Err(e) => {
            warn!(error = %e, "Kubernetes client unavailable; running without CRD watcher");
            Arc::new(NoopStatusUpdater)
        }
    };

    let dispatcher = Dispatcher::spawn(config, cache, metrics.clone(), status_updater);
    let app = router(AppState {
        dispatcher,
        metrics,
    });

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!(%addr, "svc-webhooks listening");
    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;

    Ok(())
}

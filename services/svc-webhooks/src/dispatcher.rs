//! Bounded async webhook delivery worker with retries, SSRF checks, and status updates.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::Client;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::contract::WebhookEvent;
use crate::signing::{sign_payload, SIGNATURE_HEADER};
use crate::ssrf::{resolve_and_validate, validate_url};
use crate::subscriptions::{SubscriptionCache, SubscriptionRecord};
use crate::telemetry::WebhookMetrics;

/// Configuration for the outbound webhook dispatcher.
#[derive(Debug, Clone)]
pub struct DispatcherConfig {
    pub allow_http: bool,
    pub allow_private_ips: bool,
    pub max_attempts: u32,
    pub base_backoff: Duration,
    pub request_timeout: Duration,
    pub max_consecutive_failures: i32,
    pub queue_capacity: usize,
}

impl Default for DispatcherConfig {
    fn default() -> Self {
        Self {
            allow_http: false,
            allow_private_ips: false,
            max_attempts: 3,
            base_backoff: Duration::from_millis(250),
            request_timeout: Duration::from_secs(10),
            max_consecutive_failures: 10,
            queue_capacity: 1024,
        }
    }
}

/// Outcome of a single delivery (after retries) for status reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Success,
    Failed { error: String },
}

/// Trait for updating `WebhookSubscription.status` after a delivery attempt.
pub trait StatusUpdater: Send + Sync {
    fn record_outcome<'a>(
        &'a self,
        sub: &'a SubscriptionRecord,
        outcome: &'a DeliveryOutcome,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>>;
}

/// No-op status updater for standalone/non-K8s runs.
#[derive(Debug, Default)]
pub struct NoopStatusUpdater;

impl StatusUpdater for NoopStatusUpdater {
    fn record_outcome<'a>(
        &'a self,
        _sub: &'a SubscriptionRecord,
        _outcome: &'a DeliveryOutcome,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

#[derive(Debug, Clone)]
pub struct DispatchJob {
    pub event: WebhookEvent,
    pub raw_body: Vec<u8>,
}

#[derive(Clone)]
pub struct DispatcherHandle {
    tx: mpsc::Sender<DispatchJob>,
}

impl DispatcherHandle {
    /// Enqueue an event for delivery. Returns false if the bounded queue is full.
    pub fn try_enqueue(&self, event: WebhookEvent, raw_body: Vec<u8>) -> bool {
        self.tx.try_send(DispatchJob { event, raw_body }).is_ok()
    }
}

pub struct Dispatcher {
    config: DispatcherConfig,
    cache: SubscriptionCache,
    client: Client,
    metrics: Arc<WebhookMetrics>,
    status_updater: Arc<dyn StatusUpdater>,
}

impl Dispatcher {
    pub fn spawn(
        config: DispatcherConfig,
        cache: SubscriptionCache,
        metrics: Arc<WebhookMetrics>,
        status_updater: Arc<dyn StatusUpdater>,
    ) -> DispatcherHandle {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(config.request_timeout)
            .build()
            .expect("reqwest client builds");

        let (tx, mut rx) = mpsc::channel::<DispatchJob>(config.queue_capacity);
        let dispatcher = Arc::new(Self {
            config,
            cache,
            client,
            metrics,
            status_updater,
        });

        tokio::spawn(async move {
            while let Some(job) = rx.recv().await {
                let d = Arc::clone(&dispatcher);
                tokio::spawn(async move {
                    d.process_job(job).await;
                });
            }
        });

        DispatcherHandle { tx }
    }

    async fn process_job(&self, job: DispatchJob) {
        let subs = self.cache.matching(&job.event).await;
        if subs.is_empty() {
            return;
        }
        for sub in subs {
            let outcome = self
                .deliver_with_retries(&sub, &job.event, &job.raw_body)
                .await;
            self.status_updater.record_outcome(&sub, &outcome).await;
        }
    }

    pub async fn deliver_with_retries(
        &self,
        sub: &SubscriptionRecord,
        event: &WebhookEvent,
        raw_body: &[u8],
    ) -> DeliveryOutcome {
        let start = Instant::now();
        let url = match validate_url(
            &sub.url,
            self.config.allow_http,
            self.config.allow_private_ips,
        ) {
            Ok(u) => u,
            Err(e) => {
                self.metrics
                    .record_delivery("rejected_ssrf", start.elapsed().as_secs_f64());
                warn!(sub = %sub.cr_name, error = %e, "webhook URL blocked");
                return DeliveryOutcome::Failed {
                    error: e.to_string(),
                };
            }
        };

        if let Err(e) = resolve_and_validate(&url, self.config.allow_private_ips).await {
            self.metrics
                .record_delivery("rejected_ssrf", start.elapsed().as_secs_f64());
            warn!(sub = %sub.cr_name, error = %e, "webhook DNS target blocked");
            return DeliveryOutcome::Failed {
                error: e.to_string(),
            };
        }

        let signing_key = match (&sub.secret_ref, &sub.signing_key) {
            (Some(_), None) => {
                self.metrics
                    .record_delivery("missing_secret", start.elapsed().as_secs_f64());
                return DeliveryOutcome::Failed {
                    error: "referenced signing secret unavailable".to_string(),
                };
            }
            (_, key) => key.as_deref(),
        };

        let mut last_err = String::new();
        for attempt in 1..=self.config.max_attempts.max(1) {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            let mut req = self
                .client
                .post(url.clone())
                .header("Content-Type", "application/json")
                .header("X-Nest-Event", &event.event_name)
                .header("X-Nest-Delivery", event.event_id.hyphenated().to_string());

            if let Some(key) = signing_key {
                match sign_payload(event.event_id, ts, raw_body, key) {
                    Ok(sig) => {
                        req = req.header(SIGNATURE_HEADER, sig);
                    }
                    Err(e) => {
                        self.metrics
                            .record_delivery("sign_error", start.elapsed().as_secs_f64());
                        return DeliveryOutcome::Failed {
                            error: e.to_string(),
                        };
                    }
                }
            }

            match req.body(raw_body.to_vec()).send().await {
                Ok(resp) if resp.status().is_success() => {
                    self.metrics
                        .record_delivery("success", start.elapsed().as_secs_f64());
                    info!(
                        sub = %sub.cr_name,
                        event_id = %event.event_id,
                        status = resp.status().as_u16(),
                        "webhook delivered"
                    );
                    return DeliveryOutcome::Success;
                }
                Ok(resp) => {
                    let status = resp.status();
                    last_err = format!("HTTP {status}");
                    // Retry only on 429 or 5xx.
                    if status.is_client_error() && status.as_u16() != 429 {
                        break;
                    }
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }

            if attempt < self.config.max_attempts {
                let backoff = self.config.base_backoff * (1u32 << (attempt - 1));
                tokio::time::sleep(backoff).await;
            }
        }

        self.metrics
            .record_delivery("failed", start.elapsed().as_secs_f64());
        warn!(
            sub = %sub.cr_name,
            event_id = %event.event_id,
            error = %last_err,
            "webhook delivery failed"
        );
        DeliveryOutcome::Failed { error: last_err }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;
    use uuid::Uuid;

    use crate::telemetry::local_metrics;

    #[derive(Default)]
    struct RecordingStatus {
        outcomes: Mutex<Vec<DeliveryOutcome>>,
    }

    impl StatusUpdater for RecordingStatus {
        fn record_outcome<'a>(
            &'a self,
            _sub: &'a SubscriptionRecord,
            outcome: &'a DeliveryOutcome,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            Box::pin(async move {
                self.outcomes.lock().await.push(outcome.clone());
            })
        }
    }

    /// Reads one HTTP/1.1 request from `stream`, extracts the requested header,
    /// and writes a minimal fixed status response without any HTTP server crate.
    async fn handle_test_http(
        mut stream: tokio::net::TcpStream,
        attempts: Arc<AtomicUsize>,
        sig_out: Arc<Mutex<Option<String>>>,
    ) {
        let mut buf = vec![0u8; 8192];
        let n = stream.read(&mut buf).await.unwrap_or(0);
        let text = String::from_utf8_lossy(&buf[..n]);
        let idx = attempts.fetch_add(1, Ordering::SeqCst);
        if idx == 0 {
            let _ = stream
                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        for line in text.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case(SIGNATURE_HEADER) {
                    *sig_out.lock().await = Some(v.trim().to_string());
                }
            }
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    }

    #[tokio::test]
    async fn delivers_signed_webhook_and_retries_on_500() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let received_sig = Arc::new(Mutex::new(None::<String>));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let attempts_c = Arc::clone(&attempts);
        let sig_c = Arc::clone(&received_sig);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(handle_test_http(
                    stream,
                    Arc::clone(&attempts_c),
                    Arc::clone(&sig_c),
                ));
            }
        });

        let cache = SubscriptionCache::new();
        cache.upsert(SubscriptionRecord {
            namespace: "nest".to_string(),
            cr_name: "test-sub".to_string(),
            public_id: Some(Uuid::new_v4()),
            tenant_id: Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
            url: format!("http://{addr}/hook"),
            events: ["bucket.created".to_string()].into_iter().collect(),
            secret_ref: Some("hook-secret".to_string()),
            signing_key: Some(vec![7u8; 32]),
            enabled: true,
            failure_count: 0,
            suspended: false,
        });

        let status = Arc::new(RecordingStatus::default());
        let handle = Dispatcher::spawn(
            DispatcherConfig {
                allow_http: true,
                allow_private_ips: true,
                base_backoff: Duration::from_millis(10),
                ..Default::default()
            },
            cache,
            local_metrics(),
            status.clone(),
        );

        let raw = br#"{"actor_id":null,"container_id":null,"correlation_id":null,"event_id":"11111111-1111-4111-8111-111111111111","event_name":"bucket.created","event_type":301,"occurred_at":"2026-11-06T12:00:00.000000Z","resource_id":"33333333-3333-4333-8333-333333333333","resource_kind":3,"schema_version":1,"tenant_id":"22222222-2222-4222-8222-222222222222"}"#;
        let ev = WebhookEvent::from_bytes(raw).unwrap();
        assert!(handle.try_enqueue(ev, raw.to_vec()));

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        let sig = received_sig.lock().await.clone().expect("signature header");
        assert!(sig.starts_with("v1,t="));
        assert!(sig.contains(",id=11111111-1111-4111-8111-111111111111,h="));
        assert_eq!(
            status.outcomes.lock().await.as_slice(),
            &[DeliveryOutcome::Success]
        );
    }

    #[tokio::test]
    async fn blocks_ssrf_private_target_when_disallowed() {
        let sub = SubscriptionRecord {
            namespace: "nest".to_string(),
            cr_name: "ssrf-sub".to_string(),
            public_id: None,
            tenant_id: Uuid::new_v4(),
            url: "https://169.254.169.254/latest/meta-data".to_string(),
            events: ["bucket.created".to_string()].into_iter().collect(),
            secret_ref: None,
            signing_key: None,
            enabled: true,
            failure_count: 0,
            suspended: false,
        };
        let dispatcher = Dispatcher {
            config: DispatcherConfig::default(),
            cache: SubscriptionCache::new(),
            client: Client::new(),
            metrics: local_metrics(),
            status_updater: Arc::new(NoopStatusUpdater),
        };
        let raw = br#"{"actor_id":null,"container_id":null,"correlation_id":null,"event_id":"11111111-1111-4111-8111-111111111111","event_name":"bucket.created","event_type":301,"occurred_at":"2026-11-06T12:00:00.000000Z","resource_id":"33333333-3333-4333-8333-333333333333","resource_kind":3,"schema_version":1,"tenant_id":"22222222-2222-4222-8222-222222222222"}"#;
        let ev = WebhookEvent::from_bytes(raw).unwrap();
        let outcome = dispatcher.deliver_with_retries(&sub, &ev, raw).await;
        assert!(matches!(outcome, DeliveryOutcome::Failed { .. }));
    }
}

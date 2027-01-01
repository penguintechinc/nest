//! Non-blocking SkausWatch ClamAV/YARA streaming malware tee and Pro+ ECDSA P-256
//! signed UUID-only outbound Event Webhooks (`nest.event-webhooks`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    EcdsaKeyPair, KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_ASN1,
    ECDSA_P256_SHA256_ASN1_SIGNING,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use bytes::Bytes;
use nest_gating::{FlagProvider, TierProvider};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::error::{ObjectError, Result};
use crate::placement::tier_rank;

/// PostHog flag key gating outbound object Event Webhooks.
pub const EVENT_WEBHOOKS_FLAG: &str = "nest.event-webhooks";

/// Chunk event teed asynchronously to SkausWatch ClamAV/YARA malware scanning workers.
#[derive(Debug, Clone)]
pub struct ScanChunkEvent {
    /// Owning tenant UUID (no raw PII).
    pub tenant_uuid: Uuid,
    /// Owning bucket UUID.
    pub bucket_uuid: Uuid,
    /// Unique object UUID.
    pub object_uuid: Uuid,
    /// Zero-based chunk index.
    pub chunk_index: u64,
    /// Plaintext chunk slice teed for AV/DLP inspection.
    pub payload: Bytes,
    /// True on the final chunk of the object stream.
    pub is_final: bool,
}

/// Malware scanner sink implemented by SkausWatch ClamAV gRPC clients or test doubles.
#[async_trait]
pub trait MalwareScanner: Send + Sync {
    /// Inspects one streamed object chunk.
    async fn scan_chunk(&self, event: ScanChunkEvent) -> Result<()>;
}

/// UUID-only outbound Event Webhook payload (strictly zero PII, zero object keys/filenames).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectEventWebhook {
    /// Unique event UUID.
    pub event_id: Uuid,
    /// Event type (`s3:ObjectCreated:Put`, `s3:ObjectRemoved:Delete`, `s3:ObjectRestore:Completed`).
    pub event_type: String,
    /// Owning tenant UUID (`public_id`).
    pub tenant_uuid: Uuid,
    /// Owning bucket UUID.
    pub bucket_uuid: Uuid,
    /// Unique object UUID.
    pub object_uuid: Uuid,
    /// Object ETag digest.
    pub etag: String,
    /// Storage class (`STANDARD` or `ARCHIVE`).
    pub storage_class: String,
    /// Event timestamp in Unix milliseconds.
    pub occurred_at_unix_ms: i64,
}

/// Signed webhook envelope dispatched to subscriber endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedWebhookDelivery {
    /// Canonical JSON bytes of [`ObjectEventWebhook`].
    pub payload_json: Bytes,
    /// Base64-encoded ASN.1 DER ECDSA P-256 SHA-256 signature (`X-Nest-Signature-P256`).
    pub signature_p256_b64: String,
}

/// Async outbound webhook transport (failures are logged/metered, never failing object writes).
#[async_trait]
pub trait WebhookDispatcher: Send + Sync {
    /// Delivers a signed webhook payload for `tenant_uuid`.
    async fn deliver(&self, tenant_uuid: Uuid, delivery: SignedWebhookDelivery) -> Result<()>;
}

/// Verifies an ECDSA P-256 webhook signature against `public_key_bytes`.
pub fn verify_webhook_signature(
    public_key_bytes: &[u8],
    payload_json: &[u8],
    signature_p256_b64: &str,
) -> Result<()> {
    let sig = BASE64
        .decode(signature_p256_b64)
        .map_err(|e| ObjectError::IntegrityViolation(format!("decode webhook signature: {e}")))?;
    let pk = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, public_key_bytes);
    pk.verify(payload_json, &sig).map_err(|_| {
        ObjectError::IntegrityViolation("webhook ECDSA P-256 signature invalid".into())
    })
}

/// Coordinates non-blocking ClamAV chunk teeing and Pro+ ECDSA P-256 outbound webhooks.
pub struct SecurityTeeAndWebhooks {
    scan_tx: Option<mpsc::Sender<ScanChunkEvent>>,
    webhook_signer: EcdsaKeyPair,
    flags: Arc<dyn FlagProvider>,
    tiers: Arc<dyn TierProvider>,
    dispatcher: Option<Arc<dyn WebhookDispatcher>>,
    scan_dropped_total: AtomicU64,
    webhook_delivered_total: AtomicU64,
    webhook_failures_total: AtomicU64,
    webhook_gated_skips_total: AtomicU64,
}

impl SecurityTeeAndWebhooks {
    /// Builds a [`SecurityTeeAndWebhooks`] coordinator with an optional background
    /// bounded ClamAV tee worker (`channel_capacity`) and optional webhook dispatcher.
    pub fn new(
        scanner: Option<Arc<dyn MalwareScanner>>,
        channel_capacity: usize,
        flags: Arc<dyn FlagProvider>,
        tiers: Arc<dyn TierProvider>,
        dispatcher: Option<Arc<dyn WebhookDispatcher>>,
    ) -> Result<Self> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|e| ObjectError::Crypto(format!("generate webhook ECDSA P-256 key: {e}")))?;
        let webhook_signer =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref())
                .map_err(|e| ObjectError::Crypto(format!("parse webhook ECDSA P-256 key: {e}")))?;

        let scan_tx = scanner.map(|sc| {
            let (tx, mut rx) = mpsc::channel::<ScanChunkEvent>(channel_capacity.max(1));
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    if let Err(err) = sc.scan_chunk(ev).await {
                        tracing::warn!(error = %err, "SkausWatch ClamAV tee scan failed");
                    }
                }
            });
            tx
        });

        Ok(Self {
            scan_tx,
            webhook_signer,
            flags,
            tiers,
            dispatcher,
            scan_dropped_total: AtomicU64::new(0),
            webhook_delivered_total: AtomicU64::new(0),
            webhook_failures_total: AtomicU64::new(0),
            webhook_gated_skips_total: AtomicU64::new(0),
        })
    }

    /// Returns the raw uncompressed ECDSA P-256 public key verifying outbound webhooks.
    #[must_use]
    pub fn webhook_public_key(&self) -> &[u8] {
        self.webhook_signer.public_key().as_ref()
    }

    /// Non-blockingly tees one plaintext chunk to the bounded SkausWatch ClamAV channel.
    /// Never blocks or fails the caller's object write if the scan queue is saturated.
    pub fn try_tee_chunk(&self, event: ScanChunkEvent) {
        let Some(tx) = &self.scan_tx else {
            return;
        };
        if tx.try_send(event).is_err() {
            let dropped = self.scan_dropped_total.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::warn!(
                nest_objects_scan_tee_dropped_total = dropped,
                "SkausWatch ClamAV tee queue full; dropped async scan chunk"
            );
        }
    }

    /// Signs and asynchronously dispatches a UUID-only outbound webhook when gated on
    /// `nest.event-webhooks` AND `get_tier() >= professional`.
    /// Delivery failures are logged and metered, never propagating into object write errors.
    pub async fn emit_event_nonblocking(&self, namespace: &str, event: ObjectEventWebhook) {
        let Some(dispatcher) = &self.dispatcher else {
            return;
        };
        let tenant_str = event.tenant_uuid.to_string();
        let flag_on = self
            .flags
            .flag_enabled(EVENT_WEBHOOKS_FLAG, &tenant_str)
            .unwrap_or(false);
        if !flag_on {
            self.webhook_gated_skips_total
                .fetch_add(1, Ordering::Relaxed);
            return;
        }
        let tier = match self.tiers.tier(namespace, &tenant_str) {
            Ok(t) => t,
            Err(_) => {
                self.webhook_gated_skips_total
                    .fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        if tier_rank(&tier) < tier_rank("professional") {
            self.webhook_gated_skips_total
                .fetch_add(1, Ordering::Relaxed);
            return;
        }

        let Ok(json_vec) = serde_json::to_vec(&event) else {
            self.webhook_failures_total.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let rng = SystemRandom::new();
        let Ok(sig) = self.webhook_signer.sign(&rng, &json_vec) else {
            self.webhook_failures_total.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let delivery = SignedWebhookDelivery {
            payload_json: Bytes::from(json_vec),
            signature_p256_b64: BASE64.encode(sig.as_ref()),
        };

        match dispatcher.deliver(event.tenant_uuid, delivery).await {
            Ok(()) => {
                self.webhook_delivered_total.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                let failures = self.webhook_failures_total.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(
                    tenant_uuid = %event.tenant_uuid,
                    event_id = %event.event_id,
                    nest_objects_webhook_failures_total = failures,
                    error = %err,
                    "outbound event webhook delivery failed (non-fatal to object write)"
                );
            }
        }
    }

    /// Returns `(scan_dropped, webhook_delivered, webhook_failures, webhook_gated_skips)`.
    #[must_use]
    pub fn stats(&self) -> (u64, u64, u64, u64) {
        (
            self.scan_dropped_total.load(Ordering::Relaxed),
            self.webhook_delivered_total.load(Ordering::Relaxed),
            self.webhook_failures_total.load(Ordering::Relaxed),
            self.webhook_gated_skips_total.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::placement::{StaticFlagProvider, StaticTierProvider};
    use parking_lot::Mutex;

    struct RecordingScanner {
        count: AtomicU64,
    }
    #[async_trait]
    impl MalwareScanner for RecordingScanner {
        async fn scan_chunk(&self, _event: ScanChunkEvent) -> Result<()> {
            self.count.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    struct RecordingDispatcher {
        fail: bool,
        deliveries: Mutex<Vec<SignedWebhookDelivery>>,
    }
    #[async_trait]
    impl WebhookDispatcher for RecordingDispatcher {
        async fn deliver(&self, _tenant_uuid: Uuid, delivery: SignedWebhookDelivery) -> Result<()> {
            if self.fail {
                return Err(ObjectError::Upstream("webhook sink 500".into()));
            }
            self.deliveries.lock().push(delivery);
            Ok(())
        }
    }

    fn sample_event() -> ObjectEventWebhook {
        ObjectEventWebhook {
            event_id: Uuid::new_v4(),
            event_type: "s3:ObjectCreated:Put".into(),
            tenant_uuid: Uuid::new_v4(),
            bucket_uuid: Uuid::new_v4(),
            object_uuid: Uuid::new_v4(),
            etag: "deadbeef".into(),
            storage_class: "STANDARD".into(),
            occurred_at_unix_ms: 1_700_000_000_000,
        }
    }

    #[tokio::test]
    async fn tees_chunks_gates_free_tier_and_signs_pro_webhooks() {
        let scanner = Arc::new(RecordingScanner {
            count: AtomicU64::new(0),
        });
        let dispatcher = Arc::new(RecordingDispatcher {
            fail: false,
            deliveries: Mutex::new(Vec::new()),
        });

        let pro_tee = SecurityTeeAndWebhooks::new(
            Some(scanner.clone()),
            8,
            Arc::new(StaticFlagProvider::new(true)),
            Arc::new(StaticTierProvider::new("professional")),
            Some(dispatcher.clone()),
        )
        .expect("init");

        pro_tee.try_tee_chunk(ScanChunkEvent {
            tenant_uuid: Uuid::new_v4(),
            bucket_uuid: Uuid::new_v4(),
            object_uuid: Uuid::new_v4(),
            chunk_index: 0,
            payload: Bytes::from_static(b"clean payload"),
            is_final: true,
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(scanner.count.load(Ordering::Relaxed), 1);

        let ev = sample_event();
        pro_tee.emit_event_nonblocking("tenant-a", ev).await;
        let deliveries = dispatcher.deliveries.lock().clone();
        assert_eq!(deliveries.len(), 1);
        verify_webhook_signature(
            pro_tee.webhook_public_key(),
            &deliveries[0].payload_json,
            &deliveries[0].signature_p256_b64,
        )
        .expect("valid ECDSA P-256 signature");
        let body = std::str::from_utf8(&deliveries[0].payload_json).expect("utf8");
        assert!(!body.contains("key")); // UUID-only payload

        // Free tier skips webhook cleanly.
        let free_tee = SecurityTeeAndWebhooks::new(
            None,
            4,
            Arc::new(StaticFlagProvider::new(true)),
            Arc::new(StaticTierProvider::new("free")),
            Some(dispatcher.clone()),
        )
        .expect("free init");
        free_tee
            .emit_event_nonblocking("tenant-a", sample_event())
            .await;
        assert_eq!(free_tee.stats().3, 1);

        // Failing webhook sink increments failure counter without returning Err.
        let failing = Arc::new(RecordingDispatcher {
            fail: true,
            deliveries: Mutex::new(Vec::new()),
        });
        let fail_tee = SecurityTeeAndWebhooks::new(
            None,
            4,
            Arc::new(StaticFlagProvider::new(true)),
            Arc::new(StaticTierProvider::new("enterprise")),
            Some(failing),
        )
        .expect("fail init");
        fail_tee
            .emit_event_nonblocking("tenant-a", sample_event())
            .await;
        assert_eq!(fail_tee.stats().2, 1);
    }
}

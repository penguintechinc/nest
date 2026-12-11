//! Tenant-indexed subscription cache and matching logic.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::contract::WebhookEvent;
use crate::crd::WebhookSubscription;

/// Runtime representation of an active `WebhookSubscription` CR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionRecord {
    pub namespace: String,
    pub cr_name: String,
    pub public_id: Option<Uuid>,
    pub tenant_id: Uuid,
    pub url: String,
    pub events: HashSet<String>,
    pub secret_ref: Option<String>,
    pub signing_key: Option<Vec<u8>>,
    pub enabled: bool,
    pub failure_count: i32,
    pub suspended: bool,
}

impl SubscriptionRecord {
    /// Returns true if this subscription should receive `event`.
    pub fn matches(&self, event: &WebhookEvent) -> bool {
        self.enabled
            && !self.suspended
            && self.tenant_id == event.tenant_id
            && self.events.contains(event.event_name.as_str())
    }

    /// Build a `SubscriptionRecord` from a Kubernetes `WebhookSubscription` CR.
    pub fn from_cr(cr: &WebhookSubscription, signing_key: Option<Vec<u8>>) -> Option<Self> {
        let tenant_id = Uuid::parse_str(cr.spec.tenant.trim()).ok()?;
        let public_id = cr
            .spec
            .public_id
            .as_deref()
            .and_then(|s| Uuid::parse_str(s.trim()).ok());
        let cr_name = cr.metadata.name.clone()?;
        let namespace = cr
            .metadata
            .namespace
            .clone()
            .unwrap_or_else(|| "default".to_string());
        let status = cr.status.as_ref();
        let suspended = status
            .and_then(|s| s.state.as_deref())
            .is_some_and(|st| st == "suspended");
        let failure_count = status.map_or(0, |s| s.failure_count);
        let enabled = cr.spec.enabled.unwrap_or(true);

        Some(Self {
            namespace,
            cr_name,
            public_id,
            tenant_id,
            url: cr.spec.url.clone(),
            events: cr.spec.events.iter().cloned().collect(),
            secret_ref: cr.spec.secret_ref.clone(),
            signing_key,
            enabled,
            failure_count,
            suspended,
        })
    }
}

/// Thread-safe cache of `WebhookSubscription` records indexed by `tenant_id`.
#[derive(Debug, Clone, Default)]
pub struct SubscriptionCache {
    inner: Arc<RwLock<HashMap<String, SubscriptionRecord>>>,
}

impl SubscriptionCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn key(namespace: &str, name: &str) -> String {
        format!("{namespace}/{name}")
    }

    pub async fn upsert(&self, record: SubscriptionRecord) {
        let key = Self::key(&record.namespace, &record.cr_name);
        self.inner.write().await.insert(key, record);
    }

    pub async fn remove(&self, namespace: &str, name: &str) {
        let key = Self::key(namespace, name);
        self.inner.write().await.remove(&key);
    }

    pub async fn matching(&self, event: &WebhookEvent) -> Vec<SubscriptionRecord> {
        let guard = self.inner.read().await;
        guard
            .values()
            .filter(|sub| sub.matches(event))
            .cloned()
            .collect()
    }

    pub async fn len(&self) -> usize {
        self.inner.read().await.len()
    }

    pub async fn is_empty(&self) -> bool {
        self.inner.read().await.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::WebhookEvent;

    fn sample_event() -> WebhookEvent {
        let raw = br#"{"actor_id":null,"container_id":null,"correlation_id":null,"event_id":"11111111-1111-4111-8111-111111111111","event_name":"database.created","event_type":201,"occurred_at":"2026-11-06T12:00:00.000000Z","resource_id":"33333333-3333-4333-8333-333333333333","resource_kind":2,"schema_version":1,"tenant_id":"22222222-2222-4222-8222-222222222222"}"#;
        WebhookEvent::from_bytes(raw).unwrap()
    }

    fn sample_sub(tenant: &str, events: &[&str]) -> SubscriptionRecord {
        SubscriptionRecord {
            namespace: "nest".to_string(),
            cr_name: "sub-1".to_string(),
            public_id: Some(Uuid::new_v4()),
            tenant_id: Uuid::parse_str(tenant).unwrap(),
            url: "https://hooks.example.com/wh".to_string(),
            events: events.iter().map(|s| (*s).to_string()).collect(),
            secret_ref: None,
            signing_key: Some(vec![1u8; 32]),
            enabled: true,
            failure_count: 0,
            suspended: false,
        }
    }

    #[tokio::test]
    async fn matches_exact_tenant_and_event() {
        let cache = SubscriptionCache::new();
        cache
            .upsert(sample_sub(
                "22222222-2222-4222-8222-222222222222",
                &["database.created", "bucket.created"],
            ))
            .await;

        let ev = sample_event();
        assert_eq!(cache.matching(&ev).await.len(), 1);
    }

    #[tokio::test]
    async fn ignores_disabled_suspended_or_other_tenant() {
        let cache = SubscriptionCache::new();
        let mut s1 = sample_sub(
            "22222222-2222-4222-8222-222222222222",
            &["database.created"],
        );
        s1.enabled = false;
        cache.upsert(s1).await;

        let mut s2 = sample_sub(
            "22222222-2222-4222-8222-222222222222",
            &["database.created"],
        );
        s2.cr_name = "sub-2".to_string();
        s2.suspended = true;
        cache.upsert(s2).await;

        let mut s3 = sample_sub(
            "99999999-9999-4999-8999-999999999999",
            &["database.created"],
        );
        s3.cr_name = "sub-3".to_string();
        cache.upsert(s3).await;

        assert!(cache.matching(&sample_event()).await.is_empty());
    }
}

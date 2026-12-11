//! Default, network-backed [`FlagProvider`] implementation (the PostHog
//! rollout-flag backend). Gated behind the `posthog-client` cargo feature so
//! `cargo test -p nest-gating` never requires network access and consumers
//! supplying their own providers never pull in an HTTP client.
//!
//! No network-backed `TierProvider` lives here: the real per-tenant tier
//! source is the Namespaced `Tenant` CRD's `spec.licenseTier`, read via the
//! Kubernetes API, not an HTTP endpoint — see [`crate::UnconfiguredTierProvider`]
//! for the Phase 1 fail-closed placeholder.

use std::env;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::FlagProvider;

/// Request timeout for the default provider — a gate check must never hang
/// the caller indefinitely when the backend is slow, only fail fast into
/// the existing fail-safe fallback.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Builds the shared `ureq` HTTP agent used by [`PostHogFlagProvider`],
/// pre-configured with [`REQUEST_TIMEOUT`] so a slow backend can never hang
/// a gate check indefinitely.
fn build_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(REQUEST_TIMEOUT))
        .build();
    config.into()
}

/// Default production [`FlagProvider`]: calls the PostHog `/decide` API,
/// configured via the `POSTHOG_API_KEY`/`POSTHOG_HOST` env vars per the
/// `integrating-license-server` skill. Any failure (missing env var,
/// network error, bad response) returns `Err` — [`crate::Gate`] owns the
/// fail-safe fallback to a cached value, mirroring Python's
/// `_flag_or_cached`.
pub struct PostHogFlagProvider {
    agent: ureq::Agent,
    api_key: String,
    host: String,
}

impl PostHogFlagProvider {
    /// Builds a provider from `POSTHOG_API_KEY` (required) and
    /// `POSTHOG_HOST` (defaults to `https://us.i.posthog.com`).
    pub fn from_env() -> Result<Self> {
        let api_key = env::var("POSTHOG_API_KEY").context("POSTHOG_API_KEY is not set")?;
        let host =
            env::var("POSTHOG_HOST").unwrap_or_else(|_| "https://us.i.posthog.com".to_string());
        Ok(Self {
            agent: build_agent(),
            api_key,
            host,
        })
    }
}

/// Shape of a PostHog `/decide` response that this provider cares about —
/// only the `featureFlags` map is read; every other field PostHog returns
/// is ignored.
#[derive(Deserialize, Default)]
struct DecideResponse {
    #[serde(default, rename = "featureFlags")]
    feature_flags: std::collections::HashMap<String, serde_json::Value>,
}

impl FlagProvider for PostHogFlagProvider {
    fn flag_enabled(&self, flag_key: &str, tenant: &str) -> Result<bool> {
        let url = format!("{}/decide/?v=3", self.host.trim_end_matches('/'));
        let request_body = serde_json::json!({
            "api_key": self.api_key,
            "distinct_id": tenant,
        });
        let decoded: DecideResponse = self
            .agent
            .post(&url)
            .send_json(&request_body)
            .context("PostHog /decide request failed")?
            .body_mut()
            .read_json()
            .context("PostHog /decide response was not valid JSON")?;
        let enabled = decoded
            .feature_flags
            .get(flag_key)
            .is_some_and(|value| value.as_bool().unwrap_or(!value.is_null()));
        Ok(enabled)
    }
}

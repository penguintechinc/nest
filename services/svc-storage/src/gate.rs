//! Derived-category gate for `svc-storage`. Wraps the two-layer fail-safe
//! [`nest_gating::Gate`] and turns a deny into the `DataResourceStatus` patch
//! the reconciler writes (`phase=Pending`, `Gated=False`). The gated category
//! is derived from `spec.type` via the SSOT — never from `spec.category`,
//! which is optional and absent on externally-originated resources.

use std::sync::Arc;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

use crate::categories::category_for_type;
use crate::crd::{DataResource, DataResourceStatus};
use crate::error::{Error, Result};
use crate::status::upsert_condition;

/// Condition `type` set on deny, distinct from the phase conditions
/// (`Provisioning`/`Ready`/`Failed`) set on the apply path.
pub const GATED_CONDITION_TYPE: &str = "Gated";

/// Outcome of [`check_blocking`]: proceed, or patch this status and requeue.
#[derive(Debug)]
pub enum Decision {
    /// The category is enabled for this tenant — proceed to provision.
    Allowed,
    /// Denied — patch this status (`phase=Pending`, `Gated=False`) and
    /// requeue without touching any backing resource.
    Denied(DataResourceStatus),
}

/// The category to gate `dr` under, derived from `spec.type` via the SSOT.
/// Deliberately ignores `spec.category` (optional, absent for external
/// origination); `None` means the type is unknown to the SSOT.
pub fn gate_category(dr: &DataResource) -> Option<&'static str> {
    category_for_type(&dr.spec.r#type)
}

/// Runs the category gate for `dr`. `Gate::evaluate` does blocking HTTP
/// (PostHog), so it runs on tokio's blocking pool and a slow flag endpoint
/// can never stall the executor; a join failure is `Error::Other`, never a
/// panic. `existing` conditions are upserted (not replaced) so an unrelated
/// prior condition survives the merge patch. An unknown type is
/// `Error::InvalidSpec`.
pub async fn check_blocking(
    gate: &Arc<nest_gating::Gate>,
    dr: &DataResource,
    existing: Vec<Condition>,
    last_transition: Time,
) -> Result<Decision> {
    let category = gate_category(dr).ok_or_else(|| {
        Error::InvalidSpec(format!(
            "type '{}' does not belong to any known category",
            dr.spec.r#type
        ))
    })?;
    let namespace = dr
        .metadata
        .namespace
        .clone()
        .ok_or(Error::MissingNamespace)?;
    let tenant = dr.spec.tenant.clone();
    let generation = dr.metadata.generation;

    let gate = gate.clone();
    let decision =
        tokio::task::spawn_blocking(move || gate.evaluate(category, &namespace, &tenant))
            .await
            .map_err(|e| Error::Other(format!("gate task failed: {e}")))?;
    if decision.allowed {
        return Ok(Decision::Allowed);
    }

    let mut conditions = existing;
    upsert_condition(
        &mut conditions,
        Condition {
            type_: GATED_CONDITION_TYPE.to_string(),
            status: "False".to_string(),
            reason: decision.code,
            message: decision.message,
            observed_generation: generation,
            last_transition_time: last_transition,
        },
    );
    Ok(Decision::Denied(DataResourceStatus {
        phase: Some("Pending".to_string()),
        conditions: Some(conditions),
        // Left `None` (skipped on serialize): a merge patch with an absent
        // key leaves the field untouched, so a gate flip never wipes an
        // earlier endpoint / observedGeneration.
        endpoints: None,
        observed_generation: None,
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::fixtures;
    use k8s_openapi::jiff::Timestamp;
    use std::sync::Mutex;

    /// Flag provider returning a fixed value and recording every key asked.
    struct OnFlag {
        value: bool,
        seen: Arc<Mutex<Vec<String>>>,
    }
    impl nest_gating::FlagProvider for OnFlag {
        fn flag_enabled(&self, flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
            self.seen.lock().unwrap().push(flag_key.to_string());
            Ok(self.value)
        }
    }

    /// Flag provider whose backend is always unreachable.
    struct ErrFlag;
    impl nest_gating::FlagProvider for ErrFlag {
        fn flag_enabled(&self, _k: &str, _t: &str) -> anyhow::Result<bool> {
            Err(anyhow::anyhow!("posthog unreachable"))
        }
    }

    /// Tier provider that fails the test if consulted (Free short-circuit).
    struct FixedTier;
    impl nest_gating::TierProvider for FixedTier {
        fn tier(&self, _ns: &str, _t: &str) -> anyhow::Result<String> {
            Err(anyhow::anyhow!("must not be called"))
        }
    }

    fn now() -> Time {
        Time(Timestamp::now())
    }

    fn gate(value: bool, seen: Arc<Mutex<Vec<String>>>) -> Arc<nest_gating::Gate> {
        Arc::new(nest_gating::Gate::new(OnFlag { value, seen }, FixedTier))
    }

    #[tokio::test]
    async fn allowed_when_flag_on_free_tier_never_asks_tier_provider() {
        // Free short-circuit; paid-tier resolution stays open under issue #43.
        for ty in ["object", "ebs", "pvc/block", "s3"] {
            let dr = fixtures::dr(ty, "t");
            let g = gate(true, Arc::default());
            let d = check_blocking(&g, &dr, vec![], now()).await.unwrap();
            assert!(matches!(d, Decision::Allowed), "type {ty}");
        }
    }

    #[tokio::test]
    async fn flag_off_denies_with_pending_and_gated_false() {
        let dr = fixtures::dr("ebs", "t");
        let g = gate(false, Arc::default());
        let Decision::Denied(s) = check_blocking(&g, &dr, vec![], now()).await.unwrap() else {
            panic!("expected Denied");
        };
        assert_eq!(s.phase.as_deref(), Some("Pending"));
        let c = &s.conditions.unwrap()[0];
        assert_eq!(c.type_, GATED_CONDITION_TYPE);
        assert_eq!(c.status, "False");
        assert_eq!(c.reason, nest_gating::FLAG_DISABLED_CODE);
        assert!(s.endpoints.is_none());
        assert!(s.observed_generation.is_none());
    }

    #[tokio::test]
    async fn flag_error_with_no_cache_denies_fail_safe() {
        let dr = fixtures::dr("ebs", "t");
        let g = Arc::new(nest_gating::Gate::new(ErrFlag, FixedTier));
        let d = check_blocking(&g, &dr, vec![], now()).await.unwrap();
        assert!(matches!(d, Decision::Denied(_)));
    }

    #[tokio::test]
    async fn gate_uses_derived_category_not_spec_category() {
        // regression Review-Focus #1: external origination leaves
        // spec.category None; the flag key must still be nest.volume.
        let seen = Arc::new(Mutex::new(vec![]));
        let dr = fixtures::dr("ebs", "t");
        assert!(dr.spec.category.is_none());
        check_blocking(&gate(true, seen.clone()), &dr, vec![], now())
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap()[0], "nest.volume");

        let seen = Arc::new(Mutex::new(vec![]));
        let mut dr = fixtures::dr("s3", "t");
        dr.spec.category = Some("volume".to_string()); // wrong on purpose
        check_blocking(&gate(true, seen.clone()), &dr, vec![], now())
            .await
            .unwrap();
        assert_eq!(seen.lock().unwrap()[0], "nest.object");
    }

    #[tokio::test]
    async fn denial_preserves_unrelated_condition() {
        let dr = fixtures::dr("ebs", "t");
        let ready = crate::status::condition("Ready", true, "Ready", "ok", Some(1));
        let g = gate(false, Arc::default());
        let Decision::Denied(s) = check_blocking(&g, &dr, vec![ready], now()).await.unwrap() else {
            panic!("expected Denied");
        };
        let conds = s.conditions.unwrap();
        assert_eq!(conds.len(), 2);
        assert!(conds.iter().any(|c| c.type_ == "Ready"));
        assert!(conds.iter().any(|c| c.type_ == GATED_CONDITION_TYPE));
    }

    #[tokio::test]
    async fn unknown_type_is_invalid_spec() {
        let dr = fixtures::dr("no-such-type", "t");
        let g = gate(true, Arc::default());
        let e = check_blocking(&g, &dr, vec![], now()).await.unwrap_err();
        assert!(matches!(e, Error::InvalidSpec(_)));
    }
}

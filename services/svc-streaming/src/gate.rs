//! `streaming` category gate check for the `valkey-stream` reconciler.
//!
//! Thin, pure wrapper around [`nest_gating::Gate`] that turns a deny
//! decision into the exact `DataResourceStatus` patch
//! [`crate::reconcile`] writes when provisioning is blocked
//! (`phase=Pending`, a `Gated=False` condition). Kept pure (no I/O, no wall
//! clock access — the caller supplies `last_transition_time`) so the
//! deny-path status shape is unit-testable without a `Gate`/provider stack.

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

use crate::crd::DataResourceStatus;

/// Condition `type` set on deny — distinct from the phase-name conditions
/// (`Provisioning`/`Ready`/`Failed`) [`crate::reconcile`] sets on the apply
/// path.
pub const GATED_CONDITION_TYPE: &str = "Gated";

/// Outcome of a [`check`] call: either provisioning may proceed, or the
/// `DataResourceStatus` the reconciler must patch (and then requeue) because
/// the gate denied the category for this tenant.
pub enum Decision {
    /// The `streaming` category is enabled for this tenant — proceed to
    /// build objects.
    Allowed,
    /// Denied — patch this status (`phase=Pending`, `Gated=False`) and
    /// requeue without creating any objects.
    Denied(DataResourceStatus),
}

/// Runs the `streaming` category gate for `namespace`/`tenant` via `gate`.
/// `existing_conditions` is upserted with the new `Gated` entry (rather than
/// replaced wholesale) so an unrelated prior condition (e.g. `Ready` from
/// before the flag was disabled) survives the status patch, since a JSON
/// merge patch replaces the `conditions` array in full.
pub fn check(
    gate: &nest_gating::Gate,
    namespace: &str,
    tenant: &str,
    observed_generation: Option<i64>,
    existing_conditions: Vec<Condition>,
    last_transition_time: Time,
) -> Decision {
    let decision = gate.evaluate("streaming", namespace, tenant);
    if decision.allowed {
        return Decision::Allowed;
    }

    let mut conditions = existing_conditions;
    crate::reconcile::upsert_condition(
        &mut conditions,
        Condition {
            type_: GATED_CONDITION_TYPE.to_string(),
            status: "False".to_string(),
            reason: decision.code,
            message: decision.message,
            observed_generation,
            last_transition_time,
        },
    );

    Decision::Denied(DataResourceStatus {
        phase: Some("Pending".to_string()),
        conditions: Some(conditions),
        // Deliberately omitted (`None` + `skip_serializing_if`): a merge
        // patch with an absent key leaves the field untouched, so a
        // previously-reported endpoint/observedGeneration survives a gate
        // flipping off mid-life rather than being wiped.
        endpoints: None,
        observed_generation: None,
    })
}

/// Async wrapper over [`check`]: `Gate::evaluate` does blocking HTTP
/// (PostHog via `ureq`, up to 5s), so it runs on tokio's blocking pool and a
/// slow/hung flag endpoint can never stall the executor. Behavior (decision
/// and fail-safe) is identical to [`check`].
pub async fn check_blocking(
    gate: &std::sync::Arc<nest_gating::Gate>,
    namespace: &str,
    tenant: &str,
    observed_generation: Option<i64>,
    existing_conditions: Vec<Condition>,
    last_transition_time: Time,
) -> crate::error::Result<Decision> {
    let gate = gate.clone();
    let namespace = namespace.to_owned();
    let tenant = tenant.to_owned();
    tokio::task::spawn_blocking(move || {
        check(
            &gate,
            &namespace,
            &tenant,
            observed_generation,
            existing_conditions,
            last_transition_time,
        )
    })
    .await
    .map_err(|e| crate::error::Error::GateTask(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use k8s_openapi::jiff::Timestamp;

    struct AlwaysFlag(bool);
    impl nest_gating::FlagProvider for AlwaysFlag {
        fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> Result<bool> {
            Ok(self.0)
        }
    }

    struct FreeTier;
    impl nest_gating::TierProvider for FreeTier {
        fn tier(&self, _namespace: &str, _tenant: &str) -> Result<String> {
            Ok("free".to_string())
        }
    }

    fn now() -> Time {
        Time(Timestamp::now())
    }

    #[test]
    fn allowed_when_flag_on() {
        let gate = nest_gating::Gate::new(AlwaysFlag(true), FreeTier);
        let decision = check(&gate, "ns-a", "tenant-a", Some(3), vec![], now());
        assert!(matches!(decision, Decision::Allowed));
    }

    #[test]
    fn denied_sets_pending_phase_and_gated_false_condition() {
        let gate = nest_gating::Gate::new(AlwaysFlag(false), FreeTier);
        let decision = check(&gate, "ns-a", "tenant-a", Some(3), vec![], now());
        let Decision::Denied(status) = decision else {
            panic!("expected Decision::Denied when the flag is off");
        };
        assert_eq!(status.phase, Some("Pending".to_string()));
        let conditions = status.conditions.expect("conditions must be set");
        assert_eq!(conditions.len(), 1);
        assert_eq!(conditions[0].type_, "Gated");
        assert_eq!(conditions[0].status, "False");
        assert_eq!(conditions[0].reason, nest_gating::FLAG_DISABLED_CODE);
        assert!(status.endpoints.is_none());
        assert!(status.observed_generation.is_none());
    }

    #[test]
    fn denied_preserves_unrelated_existing_conditions() {
        let gate = nest_gating::Gate::new(AlwaysFlag(false), FreeTier);
        let existing = vec![Condition {
            type_: "Ready".to_string(),
            status: "True".to_string(),
            reason: "Ready".to_string(),
            message: "previously ready".to_string(),
            observed_generation: Some(1),
            last_transition_time: now(),
        }];
        let decision = check(&gate, "ns-a", "tenant-a", Some(3), existing, now());
        let Decision::Denied(status) = decision else {
            panic!("expected Decision::Denied when the flag is off");
        };
        let conditions = status.conditions.expect("conditions must be set");
        assert_eq!(
            conditions.len(),
            2,
            "Ready condition must survive the merge-patch upsert"
        );
        assert!(conditions.iter().any(|c| c.type_ == "Ready"));
        assert!(conditions.iter().any(|c| c.type_ == "Gated"));
    }

    #[test]
    fn denied_upserts_rather_than_duplicates_gated_condition() {
        let gate = nest_gating::Gate::new(AlwaysFlag(false), FreeTier);
        let existing = vec![Condition {
            type_: "Gated".to_string(),
            status: "False".to_string(),
            reason: "GateDenied".to_string(),
            message: "stale message".to_string(),
            observed_generation: Some(1),
            last_transition_time: now(),
        }];
        let decision = check(&gate, "ns-a", "tenant-a", Some(3), existing, now());
        let Decision::Denied(status) = decision else {
            panic!("expected Decision::Denied when the flag is off");
        };
        let conditions = status.conditions.expect("conditions must be set");
        assert_eq!(conditions.len(), 1, "must upsert in place, not duplicate");
    }

    #[tokio::test]
    async fn check_blocking_matches_check_for_allow_and_deny() {
        let on = std::sync::Arc::new(nest_gating::Gate::new(AlwaysFlag(true), FreeTier));
        let off = std::sync::Arc::new(nest_gating::Gate::new(AlwaysFlag(false), FreeTier));
        let allowed = check_blocking(&on, "ns", "t", None, vec![], now())
            .await
            .expect("join");
        assert!(matches!(allowed, Decision::Allowed));
        let denied = check_blocking(&off, "ns", "t", None, vec![], now())
            .await
            .expect("join");
        assert!(matches!(denied, Decision::Denied(_)));
    }
}

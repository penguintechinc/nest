//! Status helpers for `svc-storage`: condition upsert and the
//! provisioning/ready/failed `DataResourceStatus` builders plus requeue
//! intervals. Centralized so every reconciler path reports status the same way.

use std::time::Duration;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

use crate::crd::{DataResourceStatus, ResourceEndpoints};

/// Requeue interval while a resource is still provisioning.
pub const REQUEUE_PROVISIONING: Duration = Duration::from_secs(15);
/// Requeue interval for a steady-state (Ready) resource.
pub const REQUEUE_READY: Duration = Duration::from_secs(300);
/// Requeue interval while gated (feature flag / license denied).
pub const REQUEUE_GATED: Duration = Duration::from_secs(60);

/// A computed status patch plus when to reconcile again.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// Status to write.
    pub status: DataResourceStatus,
    /// Delay before the next reconcile.
    pub requeue: Duration,
}

/// Upserts `new` into `conds` by `type_`. Like `meta.SetStatusCondition`, the
/// previous `lastTransitionTime` is kept when the status value is unchanged.
pub fn upsert_condition(conds: &mut Vec<Condition>, new: Condition) {
    if let Some(existing) = conds.iter_mut().find(|c| c.type_ == new.type_) {
        let keep = (existing.status == new.status).then(|| existing.last_transition_time.clone());
        *existing = new;
        if let Some(t) = keep {
            existing.last_transition_time = t;
        }
    } else {
        conds.push(new);
    }
}

/// Builds a condition of `type_` with status `True`/`False` per `ok`, stamped
/// with the current time.
pub fn condition(
    type_: &str,
    ok: bool,
    reason: &str,
    message: &str,
    generation: Option<i64>,
) -> Condition {
    Condition {
        type_: type_.to_string(),
        status: if ok { "True" } else { "False" }.to_string(),
        reason: reason.to_string(),
        message: message.to_string(),
        observed_generation: generation,
        last_transition_time: Time(k8s_openapi::jiff::Timestamp::now()),
    }
}

/// Applies `(type, ok, reason, msg)` tuples onto a copy of `existing`.
fn merged(
    existing: &[Condition],
    generation: Option<i64>,
    updates: &[(&str, bool, &str, &str)],
) -> Vec<Condition> {
    let mut conds = existing.to_vec();
    for (t, ok, reason, msg) in updates {
        upsert_condition(&mut conds, condition(t, *ok, reason, msg, generation));
    }
    conds
}

/// Status for a resource being provisioned: phase `Provisioning`,
/// `Provisioning=True`, `Ready=False`, and a previously-set `Failed`
/// condition reset to `False` (a retry must not keep reporting `Failed=True`).
pub fn provisioning(
    existing: &[Condition],
    generation: Option<i64>,
    msg: &str,
) -> DataResourceStatus {
    let mut updates = vec![
        ("Provisioning", true, "Provisioning", msg),
        ("Ready", false, "Provisioning", msg),
    ];
    if existing.iter().any(|c| c.type_ == "Failed") {
        updates.push(("Failed", false, "Provisioning", msg));
    }
    DataResourceStatus {
        phase: Some("Provisioning".to_string()),
        conditions: Some(merged(existing, generation, &updates)),
        observed_generation: generation,
        ..Default::default()
    }
}

/// Status for a ready resource: phase `Ready`, `Ready=True`, and the
/// `Provisioning`/`Failed` conditions cleared to `False`.
pub fn ready(
    existing: &[Condition],
    generation: Option<i64>,
    endpoint: Option<String>,
    volume_id: Option<String>,
) -> DataResourceStatus {
    DataResourceStatus {
        phase: Some("Ready".to_string()),
        conditions: Some(merged(
            existing,
            generation,
            &[
                ("Ready", true, "Ready", "resource is ready"),
                ("Provisioning", false, "Ready", "provisioning complete"),
                ("Failed", false, "Ready", "resource is ready"),
            ],
        )),
        endpoints: endpoint.map(|native| ResourceEndpoints {
            native: Some(native),
            ..Default::default()
        }),
        observed_generation: generation,
        volume_id,
    }
}

/// Status for a failed resource: phase `Failed`, `Failed=True` with `reason`,
/// `Ready=False`, `Provisioning=False`.
pub fn failed(
    existing: &[Condition],
    generation: Option<i64>,
    reason: &str,
    msg: &str,
) -> DataResourceStatus {
    DataResourceStatus {
        phase: Some("Failed".to_string()),
        conditions: Some(merged(
            existing,
            generation,
            &[
                ("Failed", true, reason, msg),
                ("Ready", false, reason, msg),
                ("Provisioning", false, reason, msg),
            ],
        )),
        observed_generation: generation,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(s: &'a DataResourceStatus, t: &str) -> &'a Condition {
        s.conditions
            .as_ref()
            .unwrap()
            .iter()
            .find(|c| c.type_ == t)
            .unwrap()
    }

    #[test]
    fn failed_status_has_failed_condition_and_phase() {
        let s = failed(&[], Some(1), "InvalidSize", "bad");
        assert_eq!(s.phase.as_deref(), Some("Failed"));
        let c = find(&s, "Failed");
        assert_eq!(c.status, "True");
        assert_eq!(c.reason, "InvalidSize");
        assert_eq!(c.message, "bad");
        assert_eq!(find(&s, "Ready").status, "False");
        assert_eq!(s.observed_generation, Some(1));
    }

    #[test]
    fn upsert_replaces_same_type_only() {
        let mut v = vec![];
        upsert_condition(&mut v, condition("A", true, "r", "m1", None));
        upsert_condition(&mut v, condition("B", true, "r", "m1", None));
        assert_eq!(v.len(), 2);
        upsert_condition(&mut v, condition("A", true, "r", "m2", None));
        assert_eq!(v.len(), 2);
        assert_eq!(v.iter().find(|c| c.type_ == "A").unwrap().message, "m2");
    }

    #[test]
    fn upsert_keeps_transition_time_when_status_unchanged() {
        let mut old = condition("A", true, "r", "m1", None);
        old.last_transition_time = Time(k8s_openapi::jiff::Timestamp::UNIX_EPOCH);
        let mut v = vec![old.clone()];
        upsert_condition(&mut v, condition("A", true, "r", "m2", None));
        assert_eq!(v[0].last_transition_time, old.last_transition_time);
        upsert_condition(&mut v, condition("A", false, "r", "m3", None));
        assert_ne!(v[0].last_transition_time, old.last_transition_time);
    }

    #[test]
    fn provisioning_sets_phase_and_conditions() {
        let s = provisioning(&[], Some(3), "creating");
        assert_eq!(s.phase.as_deref(), Some("Provisioning"));
        assert_eq!(find(&s, "Provisioning").status, "True");
        assert_eq!(find(&s, "Ready").status, "False");
        assert_eq!(s.observed_generation, Some(3));
    }

    #[test]
    fn provisioning_after_failure_resets_failed_condition() {
        let prior = failed(&[], Some(1), "InvalidSize", "bad");
        let s = provisioning(prior.conditions.as_deref().unwrap(), Some(2), "retrying");
        assert_eq!(s.phase.as_deref(), Some("Provisioning"));
        assert_eq!(find(&s, "Failed").status, "False");
        assert_eq!(find(&s, "Provisioning").status, "True");
        assert_eq!(find(&s, "Ready").status, "False");
    }

    #[test]
    fn provisioning_from_scratch_does_not_add_failed_condition() {
        let s = provisioning(&[], Some(1), "creating");
        assert!(s.conditions.unwrap().iter().all(|c| c.type_ != "Failed"));
    }

    #[test]
    fn ready_carries_endpoint_volume_and_clears_failed() {
        let prior = failed(&[], Some(1), "InvalidSize", "bad");
        let s = ready(
            prior.conditions.as_deref().unwrap(),
            Some(2),
            Some("s3://b".into()),
            Some("vol-1".into()),
        );
        assert_eq!(s.phase.as_deref(), Some("Ready"));
        assert_eq!(find(&s, "Ready").status, "True");
        assert_eq!(find(&s, "Failed").status, "False");
        assert_eq!(s.conditions.as_ref().unwrap().len(), 3);
        assert_eq!(s.endpoints.unwrap().native.as_deref(), Some("s3://b"));
        assert_eq!(s.volume_id.as_deref(), Some("vol-1"));
    }

    #[test]
    fn ready_without_endpoint_leaves_it_unset() {
        let s = ready(&[], None, None, None);
        assert!(s.endpoints.is_none());
        assert!(s.volume_id.is_none());
    }

    #[test]
    fn requeue_intervals() {
        assert_eq!(REQUEUE_PROVISIONING.as_secs(), 15);
        assert_eq!(REQUEUE_READY.as_secs(), 300);
        assert_eq!(REQUEUE_GATED.as_secs(), 60);
        let o = Outcome {
            status: DataResourceStatus::default(),
            requeue: REQUEUE_GATED,
        };
        assert_eq!(o.requeue, REQUEUE_GATED);
    }
}

//! Status helpers for `svc-query`: condition upsert and `Provisioning`,
//! `Ready`, and `Failed` `DataResourceStatus` builders plus requeue intervals.

use std::time::Duration;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

use crate::crd::{DataResourceStatus, ResourceEndpoints};

/// Requeue interval while provisioning is in progress.
pub const REQUEUE_PROVISIONING: Duration = Duration::from_secs(15);
/// Requeue interval for steady-state Ready resources.
pub const REQUEUE_READY: Duration = Duration::from_secs(300);
/// Requeue interval while gated by feature flag or license tier.
pub const REQUEUE_GATED: Duration = Duration::from_secs(60);

/// Computed status patch and next reconcile delay.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// Status patch to apply to the `DataResource`.
    pub status: DataResourceStatus,
    /// Delay before the next reconcile attempt.
    pub requeue: Duration,
}

/// Upserts `new` into `conds` by `type_`, preserving `last_transition_time`
/// when the condition `status` string is unchanged.
pub fn upsert_condition(conds: &mut Vec<Condition>, new: Condition) {
    if let Some(existing) = conds.iter_mut().find(|c| c.type_ == new.type_) {
        let keep = (existing.status == new.status).then(|| existing.last_transition_time.clone());
        *existing = new;
        if let Some(ts) = keep {
            existing.last_transition_time = ts;
        }
    } else {
        conds.push(new);
    }
}

/// Builds a Kubernetes `Condition` stamped with the current timestamp.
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

/// Builds a `Provisioning` status patch, clearing any prior `Failed=True`.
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

/// Builds a `Ready` status patch carrying the advertised endpoints.
pub fn ready(
    existing: &[Condition],
    generation: Option<i64>,
    endpoints: ResourceEndpoints,
) -> DataResourceStatus {
    DataResourceStatus {
        phase: Some("Ready".to_string()),
        conditions: Some(merged(
            existing,
            generation,
            &[
                ("Ready", true, "Ready", "analytics resource is ready"),
                ("Provisioning", false, "Ready", "provisioning complete"),
                ("Failed", false, "Ready", "analytics resource is ready"),
            ],
        )),
        endpoints: Some(endpoints),
        observed_generation: generation,
    }
}

/// Builds a `Failed` status patch recording `reason` and `msg`.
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

    #[test]
    fn provisioning_ready_and_failed_transitions() {
        let f = failed(&[], Some(1), "InvalidSpec", "bad spec");
        assert_eq!(f.phase.as_deref(), Some("Failed"));

        let p = provisioning(f.conditions.as_deref().unwrap_or(&[]), Some(2), "retrying");
        assert_eq!(p.phase.as_deref(), Some("Provisioning"));
        assert!(p
            .conditions
            .as_ref()
            .unwrap()
            .iter()
            .any(|c| c.type_ == "Failed" && c.status == "False"));

        let r = ready(
            p.conditions.as_deref().unwrap_or(&[]),
            Some(2),
            ResourceEndpoints {
                grpc: Some("grpc://nest-db-proxy.nest.svc.cluster.local:50051".into()),
                ..Default::default()
            },
        );
        assert_eq!(r.phase.as_deref(), Some("Ready"));
        assert_eq!(r.observed_generation, Some(2));
        assert!(r.endpoints.is_some());
    }

    #[test]
    fn upsert_keeps_timestamp_when_status_matches() {
        let mut c = condition("Ready", true, "Ready", "v1", Some(1));
        c.last_transition_time = Time(k8s_openapi::jiff::Timestamp::UNIX_EPOCH);
        let mut list = vec![c.clone()];
        upsert_condition(&mut list, condition("Ready", true, "Ready", "v2", Some(2)));
        assert_eq!(list[0].last_transition_time, c.last_transition_time);
        upsert_condition(
            &mut list,
            condition("Ready", false, "NotReady", "v3", Some(3)),
        );
        assert_ne!(list[0].last_transition_time, c.last_transition_time);
    }
}

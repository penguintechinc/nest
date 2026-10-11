//! Pure leader-election logic for a `coordination.k8s.io/v1` Lease: the
//! acquire/renew decision ([`evaluate`]) and the step-down timing
//! ([`should_step_down`]). The I/O half lives in `lease_io`.

use std::time::Duration;

use k8s_openapi::api::coordination::v1::LeaseSpec;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::{SignedDuration, Timestamp};

/// Lease validity window; a holder that fails to renew within it loses the lease.
pub const LEASE_DURATION: Duration = Duration::from_secs(15);
/// How often the holder renews / a candidate retries.
pub const RENEW_INTERVAL: Duration = Duration::from_secs(5);

/// Step down after this long without a successful renewal: 2/3 of
/// [`LEASE_DURATION`], so we stop reconciling well before another replica can
/// legally take the lease (avoids a split-brain window).
pub const STEP_DOWN_AFTER: Duration = Duration::from_secs(10);

/// True when renewals have been failing for long enough that this replica
/// must stop acting as leader.
pub fn should_step_down(since_last_ok: Duration) -> bool {
    since_last_ok >= STEP_DOWN_AFTER
}

/// What this candidate should do given the observed lease state.
#[derive(Debug, PartialEq, Eq)]
pub enum LeaseAction {
    /// We hold it: bump `renewTime`.
    Renew,
    /// Free or expired: take it over (transitions + 1).
    Acquire,
    /// A live holder other than us exists.
    HeldByOther,
}

/// Pure lease decision. A lease with no holder, no renew time, or a renew
/// time older than its duration is takeable; our own identity always renews.
pub fn evaluate(spec: &LeaseSpec, identity: &str, now: Timestamp) -> LeaseAction {
    match spec.holder_identity.as_deref() {
        Some(h) if h == identity => LeaseAction::Renew,
        None | Some("") => LeaseAction::Acquire,
        Some(_) => {
            let dur = i64::from(spec.lease_duration_seconds.unwrap_or(15));
            match &spec.renew_time {
                Some(MicroTime(t)) if now < *t + SignedDuration::from_secs(dur) => {
                    LeaseAction::HeldByOther
                }
                _ => LeaseAction::Acquire,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(holder: Option<&str>, renew: Option<Timestamp>) -> LeaseSpec {
        LeaseSpec {
            holder_identity: holder.map(str::to_owned),
            renew_time: renew.map(MicroTime),
            lease_duration_seconds: Some(15),
            ..Default::default()
        }
    }

    #[test]
    fn own_identity_renews() {
        let now = Timestamp::now();
        assert_eq!(
            evaluate(&spec(Some("me"), Some(now)), "me", now),
            LeaseAction::Renew
        );
    }

    #[test]
    fn empty_lease_is_acquirable() {
        let now = Timestamp::now();
        assert_eq!(evaluate(&spec(None, None), "me", now), LeaseAction::Acquire);
        assert_eq!(
            evaluate(&spec(Some(""), None), "me", now),
            LeaseAction::Acquire
        );
    }

    #[test]
    fn live_other_holder_blocks_and_expired_is_taken() {
        let now = Timestamp::now();
        let fresh = now - SignedDuration::from_secs(5);
        let stale = now - SignedDuration::from_secs(60);
        assert_eq!(
            evaluate(&spec(Some("other"), Some(fresh)), "me", now),
            LeaseAction::HeldByOther
        );
        assert_eq!(
            evaluate(&spec(Some("other"), Some(stale)), "me", now),
            LeaseAction::Acquire
        );
        assert_eq!(
            evaluate(&spec(Some("other"), None), "me", now),
            LeaseAction::Acquire
        );
    }

    #[test]
    fn step_down_at_two_thirds_of_lease_duration() {
        assert_eq!(STEP_DOWN_AFTER * 3, LEASE_DURATION * 2);
        assert!(!should_step_down(Duration::from_secs(9)));
        assert!(should_step_down(STEP_DOWN_AFTER));
        assert!(should_step_down(LEASE_DURATION));
    }
}

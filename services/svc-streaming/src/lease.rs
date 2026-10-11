//! Leader election over a `coordination.k8s.io/v1` Lease. The decision
//! logic ([`evaluate`]) is pure and unit-tested; [`LeaderElector`] does the
//! get/create/replace I/O with optimistic concurrency (a stale
//! `resourceVersion` yields a 409, i.e. someone else won the race).

use std::time::Duration;

use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::{SignedDuration, Timestamp};
use kube::api::{ObjectMeta, PostParams};
use kube::Api;

use crate::error::Result;

/// Lease validity window; a holder that fails to renew within it loses the lease.
pub const LEASE_DURATION: Duration = Duration::from_secs(15);
/// How often the holder renews / a candidate retries.
pub const RENEW_INTERVAL: Duration = Duration::from_secs(5);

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

/// Lease-backed leader elector for one identity.
pub struct LeaderElector {
    api: Api<Lease>,
    name: String,
    identity: String,
}

impl LeaderElector {
    /// Creates an elector for lease `name` held as `identity` (the pod name).
    pub fn new(api: Api<Lease>, name: impl Into<String>, identity: impl Into<String>) -> Self {
        Self {
            api,
            name: name.into(),
            identity: identity.into(),
        }
    }

    fn spec(&self, acquire: Option<MicroTime>, transitions: i32, now: Timestamp) -> LeaseSpec {
        LeaseSpec {
            holder_identity: Some(self.identity.clone()),
            lease_duration_seconds: Some(LEASE_DURATION.as_secs() as i32),
            acquire_time: acquire,
            renew_time: Some(MicroTime(now)),
            lease_transitions: Some(transitions),
            ..Default::default()
        }
    }

    /// One acquire-or-renew attempt. `Ok(true)` = we hold the lease now;
    /// `Ok(false)` = someone else does (or we lost a write race).
    pub async fn try_acquire_or_renew(&self) -> Result<bool> {
        let now = Timestamp::now();
        let Some(mut lease) = self.api.get_opt(&self.name).await? else {
            let lease = Lease {
                metadata: ObjectMeta {
                    name: Some(self.name.clone()),
                    ..Default::default()
                },
                spec: Some(self.spec(Some(MicroTime(now)), 0, now)),
            };
            return match self.api.create(&PostParams::default(), &lease).await {
                Ok(_) => Ok(true),
                Err(kube::Error::Api(e)) if e.code == 409 => Ok(false),
                Err(e) => Err(e.into()),
            };
        };
        let cur = lease.spec.clone().unwrap_or_default();
        let transitions = cur.lease_transitions.unwrap_or(0);
        let new_spec = match evaluate(&cur, &self.identity, now) {
            LeaseAction::HeldByOther => return Ok(false),
            LeaseAction::Renew => self.spec(cur.acquire_time.clone(), transitions, now),
            LeaseAction::Acquire => self.spec(Some(MicroTime(now)), transitions + 1, now),
        };
        lease.spec = Some(new_spec);
        match self
            .api
            .replace(&self.name, &PostParams::default(), &lease)
            .await
        {
            Ok(_) => Ok(true),
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Releases the lease (clears the holder) so a successor need not wait
    /// out the full duration. Best-effort; only clears if we still hold it.
    pub async fn release(&self) -> Result<()> {
        if let Some(mut lease) = self.api.get_opt(&self.name).await? {
            let mut spec = lease.spec.clone().unwrap_or_default();
            if spec.holder_identity.as_deref() == Some(self.identity.as_str()) {
                spec.holder_identity = None;
                spec.renew_time = None;
                lease.spec = Some(spec);
                self.api
                    .replace(&self.name, &PostParams::default(), &lease)
                    .await?;
            }
        }
        Ok(())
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
}

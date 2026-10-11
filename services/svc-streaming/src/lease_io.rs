//! Lease I/O: [`LeaderElector`] does the get/create/replace calls with
//! optimistic concurrency (a stale `resourceVersion` yields a 409, i.e.
//! someone else won the race). Needs a cluster to exercise, so it is
//! excluded from unit coverage (kind-cluster integration tests: issue #41).

use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::Timestamp;
use kube::api::{ObjectMeta, PostParams};
use kube::Api;

use crate::error::Result;
use crate::lease::{evaluate, LeaseAction, LEASE_DURATION};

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

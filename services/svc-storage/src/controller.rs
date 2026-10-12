//! Controller policy for `svc-storage`: the strangler predicate deciding which
//! `DataResource`s this Rust controller owns, per-object failure backoff, and
//! the kube `error_policy`. Pure logic, testable without a cluster.

use std::collections::{BTreeSet, HashMap};
use std::hash::{BuildHasher, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kube::runtime::controller::Action;

use crate::categories::{category_for_type, P2A_TYPES};
use crate::crd::DataResource;
use crate::error::Error;

/// Env var listing the engine types the Rust controller owns (strangler
/// switch: types move here from the Go controller one at a time).
pub const OWNED_TYPES_ENV: &str = "NEST_RUST_OWNED_TYPES";

/// Base delay for the first retry.
const BACKOFF_BASE: Duration = Duration::from_secs(2);
/// Upper bound before jitter.
const BACKOFF_CAP: Duration = Duration::from_secs(300);

/// Parses a comma-separated owned-types list: trims whitespace, drops empties.
pub fn parse_owned_types(raw: &str) -> BTreeSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// True when `ty` is owned AND a P2a type AND, if `category` is set, it matches
/// the SSOT category for `ty`. An unset category is accepted so such objects
/// are not orphaned between the Go and Rust controllers.
pub fn should_reconcile(category: Option<&str>, ty: &str, owned: &BTreeSet<String>) -> bool {
    if !owned.contains(ty) || !P2A_TYPES.contains(&ty) {
        return false;
    }
    match category {
        None => true,
        Some(c) => category_for_type(ty) == Some(c),
    }
}

/// Applies [`should_reconcile`] to a `DataResource`'s spec.
pub fn owns(dr: &DataResource, owned: &BTreeSet<String>) -> bool {
    should_reconcile(dr.spec.category.as_deref(), &dr.spec.r#type, owned)
}

/// Per-object consecutive-failure counter producing exponential backoff:
/// `min(2^n * 2s, 300s)` plus jitter in `[0, 25%]` of that delay.
#[derive(Debug, Default)]
pub struct Backoff {
    failures: Mutex<HashMap<String, u32>>,
}

impl Backoff {
    /// Creates an empty backoff tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a failure for `key` and returns the delay before the retry.
    pub fn on_error(&self, key: &str) -> Duration {
        let n = {
            // A poisoned lock only means another thread panicked mid-update of
            // a plain counter map; the data is still valid, so recover it.
            let mut map = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            let c = map.entry(key.to_owned()).or_insert(0);
            let n = *c;
            *c = c.saturating_add(1);
            n
        };
        let base = BACKOFF_BASE
            .saturating_mul(1u32.checked_shl(n.min(16)).unwrap_or(u32::MAX))
            .min(BACKOFF_CAP);
        base + base.mul_f64(jitter_fraction() * 0.25)
    }

    /// Clears the failure count for `key` after a successful reconcile.
    pub fn on_success(&self, key: &str) {
        self.failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }
}

/// Uniform-ish value in `[0, 1)` from std's per-process random hasher keys —
/// jitter needs no cryptographic strength, so no RNG dependency.
fn jitter_fraction() -> f64 {
    let h = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    (h >> 11) as f64 / (1u64 << 53) as f64
}

/// Controller context types that carry the shared [`Backoff`] (the `Context`
/// produced in T17), so [`error_policy`] is testable without `main`.
pub trait HasBackoff {
    /// The shared backoff tracker.
    fn backoff(&self) -> &Backoff;
}

/// kube `error_policy`: permanent errors park until the object changes;
/// transient errors requeue after the per-object exponential backoff.
pub fn error_policy<C: HasBackoff>(dr: Arc<DataResource>, err: &Error, ctx: Arc<C>) -> Action {
    if err.is_permanent() {
        tracing::warn!(reason = err.reason(), error = %err, "permanent reconcile error; awaiting change");
        return Action::await_change();
    }
    let key = format!(
        "{}/{}",
        dr.metadata.namespace.as_deref().unwrap_or(""),
        dr.metadata.name.as_deref().unwrap_or("")
    );
    let delay = ctx.backoff().on_error(&key);
    tracing::warn!(reason = err.reason(), error = %err, ?delay, "transient reconcile error; requeueing");
    Action::requeue(delay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::fixtures::dr;

    struct TestCtx(Backoff);
    impl HasBackoff for TestCtx {
        fn backoff(&self) -> &Backoff {
            &self.0
        }
    }

    #[test]
    fn predicate_cases() {
        let owned = parse_owned_types("filesystem,ebs");
        assert!(should_reconcile(None, "filesystem", &owned));
        assert!(should_reconcile(Some("volume"), "ebs", &owned));
        assert!(!should_reconcile(Some("object"), "ebs", &owned));
        assert!(!should_reconcile(Some("volume"), "pvc/file", &owned));
        assert!(!should_reconcile(
            Some("volume"),
            "nfs",
            &parse_owned_types("nfs")
        ));
        assert!(!should_reconcile(None, "filesystem", &BTreeSet::new()));
    }

    #[test]
    fn parse_owned_types_trims_and_drops_empties() {
        let s = parse_owned_types(" a , ,b,,");
        assert_eq!(s.into_iter().collect::<Vec<_>>(), vec!["a", "b"]);
        assert!(parse_owned_types("").is_empty());
    }

    #[test]
    fn owns_uses_spec_category_and_type() {
        let owned = parse_owned_types("ebs");
        let mut r = dr("ebs", "t");
        assert!(owns(&r, &owned));
        r.spec.category = Some("object".into());
        assert!(!owns(&r, &owned));
        r.spec.category = Some("volume".into());
        assert!(owns(&r, &owned));
        assert!(!owns(&dr("s3", "t"), &owned));
    }

    #[test]
    fn backoff_doubles_caps_and_resets() {
        let b = Backoff::new();
        let d1 = b.on_error("k");
        let d2 = b.on_error("k");
        assert!(d1 >= Duration::from_secs(2) && d1 <= Duration::from_millis(2500));
        assert!(d2 >= Duration::from_secs(4) && d2 <= Duration::from_secs(5));
        for _ in 0..20 {
            let d = b.on_error("k");
            assert!(d <= Duration::from_secs(300 + 75));
            assert!(d >= Duration::from_secs(2));
        }
        assert!(b.on_error("k") >= Duration::from_secs(300));
        b.on_success("k");
        assert!(b.on_error("k") <= Duration::from_secs(3));
    }

    #[test]
    fn backoff_is_per_key() {
        let b = Backoff::new();
        for _ in 0..5 {
            b.on_error("a");
        }
        assert!(b.on_error("b") <= Duration::from_secs(3));
    }

    #[test]
    fn error_policy_permanent_awaits_change_transient_requeues() {
        let ctx = Arc::new(TestCtx(Backoff::new()));
        let r = Arc::new(dr("ebs", "t"));
        let perm = error_policy(r.clone(), &Error::InvalidSize("x".into()), ctx.clone());
        assert_eq!(perm, Action::await_change());
        let trans = error_policy(r, &Error::NamespaceNotReady("n".into()), ctx);
        assert_ne!(trans, Action::await_change());
        assert!(
            format!("{trans:?}").contains("requeue_after: Some("),
            "{trans:?}"
        );
    }
}

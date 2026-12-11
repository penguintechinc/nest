//! Pure controller-runtime logic for `svc-streaming`: the strangler
//! predicate (which `DataResource`s this controller owns), env parsing for
//! the owned-type set, and the reconcile error-requeue policy. Kept free of
//! I/O so it is fully unit-testable; `main` only wires it into
//! `kube::runtime::Controller`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use kube::runtime::controller::Action;

use crate::crd::DataResource;
use crate::error::Error;

/// The only category this controller serves.
pub const STREAMING_CATEGORY: &str = "streaming";

/// Env var holding the comma-separated set of `spec.type`s the Rust
/// controller owns (strangler toggle shared with the Go controller).
pub const OWNED_TYPES_ENV: &str = "NEST_RUST_OWNED_TYPES";

/// Requeue delay after a failed reconcile.
pub const ERROR_REQUEUE: Duration = Duration::from_secs(30);

/// Parses a comma-separated owned-type list into a set, trimming
/// whitespace and dropping empty entries.
pub fn parse_owned_types(raw: &str) -> BTreeSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Strangler predicate keyed on type membership in `owned` alone (matching
/// the Go controller's type-only skip, so an unset `category` cannot fall
/// through both controllers). `category` is not required; if present it must
/// be `streaming`, otherwise the resource is foreign. An empty owned set or a
/// non-owned type is false — foreign resources are never touched.
pub fn should_reconcile(
    category: Option<&str>,
    resource_type: &str,
    owned: &BTreeSet<String>,
) -> bool {
    owned.contains(resource_type) && category.is_none_or(|c| c == STREAMING_CATEGORY)
}

/// Convenience wrapper applying [`should_reconcile`] to a `DataResource`.
pub fn owns(dr: &DataResource, owned: &BTreeSet<String>) -> bool {
    should_reconcile(dr.spec.category.as_deref(), &dr.spec.r#type, owned)
}

/// Error policy for `Controller::run`: log and requeue after
/// [`ERROR_REQUEUE`] (the runtime's scheduler dedups repeated requeues).
pub fn error_policy<C>(dr: Arc<DataResource>, err: &Error, _ctx: Arc<C>) -> Action {
    tracing::warn!(
        resource = dr.metadata.name.as_deref().unwrap_or("<unnamed>"),
        error = %err,
        "reconcile failed; requeueing"
    );
    Action::requeue(ERROR_REQUEUE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned() -> BTreeSet<String> {
        parse_owned_types("valkey-stream")
    }

    fn dr() -> DataResource {
        let spec: crate::crd::DataResourceSpec = serde_json::from_value(
            serde_json::json!({"type":"valkey-stream","category":"streaming","tenant":"t"}),
        )
        .expect("spec");
        DataResource::new("x", spec)
    }

    #[test]
    fn should_reconcile_true_only_for_streaming_owned() {
        assert!(should_reconcile(
            Some("streaming"),
            "valkey-stream",
            &owned()
        ));
    }

    #[test]
    fn should_reconcile_true_when_category_unset() {
        // regression: F1 — unset category must not fall through both controllers
        assert!(should_reconcile(None, "valkey-stream", &owned()));
    }

    #[test]
    fn should_reconcile_false_for_other_category_type_or_empty_set() {
        assert!(!should_reconcile(
            Some("database"),
            "valkey-stream",
            &owned()
        ));
        assert!(!should_reconcile(Some("streaming"), "postgres", &owned()));
        assert!(!should_reconcile(
            Some("streaming"),
            "valkey-stream",
            &BTreeSet::new()
        ));
    }

    #[test]
    fn parse_owned_types_trims_and_drops_empties() {
        let s = parse_owned_types(" valkey-stream , ,kafka,");
        assert_eq!(s.len(), 2);
        assert!(s.contains("valkey-stream") && s.contains("kafka"));
        assert!(parse_owned_types("").is_empty());
    }

    #[test]
    fn owns_reads_spec_fields() {
        assert!(owns(&dr(), &owned()));
        assert!(!owns(&dr(), &BTreeSet::new()));
    }

    #[test]
    fn error_policy_requeues() {
        let a = error_policy(Arc::new(dr()), &Error::MissingName, Arc::new(()));
        assert_eq!(a, Action::requeue(ERROR_REQUEUE));
    }
}

//! Dual-finalizer adoption for `svc-storage`. The Rust controller adds its own
//! finalizer BEFORE removing the legacy Go one (two separate patches, each
//! guarded by the object's `resourceVersion`), so a crash between them leaves
//! both finalizers — safe — and never an unguarded window. Deletion is never
//! gated and never adds finalizers: it routes straight to cleanup.

use crate::crd::DataResource;
use crate::error::{Error, Result};
use crate::store::Store;

/// Finalizer owned by this controller.
pub const FINALIZER: &str = "nest.penguintech.io/svc-storage";
/// Legacy finalizer owned by the Go controller, removed after adoption.
pub const GO_FINALIZER: &str = "nest.penguintech.io/dataresource";

/// What the reconcile should do next after [`ensure`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Rust finalizer was just added; requeue to pick up the new object version.
    AddedRust,
    /// Legacy Go finalizer was just removed; requeue to pick up the new version.
    RemovedGo,
    /// Finalizers are settled — provision.
    Proceed,
    /// `deletionTimestamp` is set — run cleanup (never gated).
    Cleanup,
}

/// Returns `(namespace, name, resourceVersion)` for guarded finalizer patches.
/// A missing `resourceVersion` is an error: an unguarded patch could clobber a
/// concurrent finalizer change.
fn ident(dr: &DataResource) -> Result<(&str, &str, &str)> {
    let ns = dr
        .metadata
        .namespace
        .as_deref()
        .ok_or(Error::MissingNamespace)?;
    let name = dr.metadata.name.as_deref().ok_or(Error::MissingName)?;
    let rv = dr
        .metadata
        .resource_version
        .as_deref()
        .ok_or_else(|| Error::Other("DataResource has no metadata.resourceVersion".into()))?;
    Ok((ns, name, rv))
}

/// Ensures the finalizer state for `dr`: deleting → `Cleanup` with no writes;
/// no Rust finalizer → add it (add-first, Go kept); Rust+Go → remove Go;
/// otherwise `Proceed`. Unrelated finalizers are always preserved.
pub async fn ensure<S: Store>(dr: &DataResource, store: &S) -> Result<Step> {
    if dr.metadata.deletion_timestamp.is_some() {
        return Ok(Step::Cleanup);
    }
    let current: Vec<String> = dr.metadata.finalizers.clone().unwrap_or_default();
    let has_rust = current.iter().any(|f| f == FINALIZER);
    let has_go = current.iter().any(|f| f == GO_FINALIZER);

    if !has_rust {
        let (ns, name, rv) = ident(dr)?;
        let mut next = current;
        next.push(FINALIZER.to_string());
        store.replace_finalizers(ns, name, rv, &next).await?;
        return Ok(Step::AddedRust);
    }
    if has_go {
        let (ns, name, rv) = ident(dr)?;
        let next: Vec<String> = current.into_iter().filter(|f| f != GO_FINALIZER).collect();
        store.replace_finalizers(ns, name, rv, &next).await?;
        return Ok(Step::RemovedGo);
    }
    Ok(Step::Proceed)
}

/// Releases `dr` after successful cleanup: removes the Rust finalizer AND any
/// lingering Go finalizer, keeping unrelated ones. No-op when neither is set.
pub async fn release<S: Store>(dr: &DataResource, store: &S) -> Result<()> {
    let current: Vec<String> = dr.metadata.finalizers.clone().unwrap_or_default();
    let next: Vec<String> = current
        .iter()
        .filter(|f| f.as_str() != FINALIZER && f.as_str() != GO_FINALIZER)
        .cloned()
        .collect();
    if next.len() == current.len() {
        return Ok(());
    }
    let (ns, name, rv) = ident(dr)?;
    store.replace_finalizers(ns, name, rv, &next).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::fixtures;
    use crate::store::testing::FakeStore;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    /// Fixture `dr` with the given finalizers and a resourceVersion.
    fn with_finalizers(mut dr: DataResource, f: &[&str]) -> DataResource {
        dr.metadata.finalizers = Some(f.iter().map(|s| s.to_string()).collect());
        dr.metadata.resource_version = Some("5".to_string());
        dr
    }

    fn v(f: &[&str]) -> Vec<String> {
        f.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn adds_rust_finalizer_when_none() {
        let s = FakeStore::new();
        let dr = with_finalizers(fixtures::dr("pvc/file", "t"), &[]);
        assert_eq!(ensure(&dr, &s).await.unwrap(), Step::AddedRust);
        assert_eq!(s.finalizer_writes(), vec![v(&[FINALIZER])]);
    }

    #[tokio::test]
    async fn go_finalized_resource_adds_rust_before_removing_go() {
        let s = FakeStore::new();
        let dr = with_finalizers(fixtures::dr("pvc/file", "t"), &[GO_FINALIZER]);
        assert_eq!(ensure(&dr, &s).await.unwrap(), Step::AddedRust);
        assert_eq!(s.finalizer_writes(), vec![v(&[GO_FINALIZER, FINALIZER])]);
        let dr2 = with_finalizers(fixtures::dr("pvc/file", "t"), &[GO_FINALIZER, FINALIZER]);
        assert_eq!(ensure(&dr2, &s).await.unwrap(), Step::RemovedGo);
        assert_eq!(s.finalizer_writes().last().unwrap(), &v(&[FINALIZER]));
    }

    #[tokio::test]
    async fn only_rust_finalizer_proceeds_without_writes() {
        let s = FakeStore::new();
        let dr = with_finalizers(fixtures::dr("pvc/file", "t"), &[FINALIZER]);
        assert_eq!(ensure(&dr, &s).await.unwrap(), Step::Proceed);
        assert!(s.finalizer_writes().is_empty());
    }

    #[tokio::test]
    async fn unrelated_finalizers_preserved() {
        let s = FakeStore::new();
        let dr = with_finalizers(fixtures::dr("pvc/file", "t"), &["foregroundDeletion"]);
        assert_eq!(ensure(&dr, &s).await.unwrap(), Step::AddedRust);
        let dr2 = with_finalizers(
            fixtures::dr("pvc/file", "t"),
            &["foregroundDeletion", GO_FINALIZER, FINALIZER],
        );
        assert_eq!(ensure(&dr2, &s).await.unwrap(), Step::RemovedGo);
        assert_eq!(
            s.finalizer_writes(),
            vec![
                v(&["foregroundDeletion", FINALIZER]),
                v(&["foregroundDeletion", FINALIZER]),
            ]
        );
    }

    #[tokio::test]
    async fn deleting_resource_is_cleanup_and_writes_nothing() {
        let s = FakeStore::new();
        let mut dr = with_finalizers(fixtures::dr("pvc/file", "t"), &[GO_FINALIZER]);
        dr.metadata.deletion_timestamp = Some(Time(k8s_openapi::jiff::Timestamp::now()));
        assert_eq!(ensure(&dr, &s).await.unwrap(), Step::Cleanup);
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn release_removes_both_rust_and_legacy_go() {
        let s = FakeStore::new();
        let dr = with_finalizers(
            fixtures::dr("pvc/file", "t"),
            &[GO_FINALIZER, FINALIZER, "other"],
        );
        release(&dr, &s).await.unwrap();
        assert_eq!(s.finalizer_writes(), vec![v(&["other"])]);
    }

    #[tokio::test]
    async fn release_is_noop_when_none_present() {
        let s = FakeStore::new();
        let dr = with_finalizers(fixtures::dr("pvc/file", "t"), &["other"]);
        release(&dr, &s).await.unwrap();
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn missing_resource_version_is_an_error_not_an_unguarded_write() {
        let s = FakeStore::new();
        let mut dr = with_finalizers(fixtures::dr("pvc/file", "t"), &[]);
        dr.metadata.resource_version = None;
        assert!(ensure(&dr, &s).await.is_err());
        assert!(s.writes().is_empty());
    }

    #[tokio::test]
    async fn stale_resource_version_conflict_surfaces_for_requeue() {
        let s = FakeStore::new();
        s.fail_next(Error::Kube(kube::Error::Api(Box::new(
            kube::core::Status::failure("conflict", "Conflict").with_code(409),
        ))));
        let dr = with_finalizers(fixtures::dr("pvc/file", "t"), &[]);
        let e = ensure(&dr, &s).await.unwrap_err();
        assert!(matches!(e, Error::Kube(_)), "{e}");
        assert!(!e.is_permanent());
    }
}

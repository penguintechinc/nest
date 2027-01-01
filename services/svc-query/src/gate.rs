//! Feature-flag and license gating for `svc-query`.
//! Evaluates `nest.analytics` (via `nest-gating` category `"analytics"`) and
//! `nest.lake-athena` for data-lake workloads (`warehouse/duckdb`,
//! `lakehouse/iceberg`, `warehouse/trino`) before reconciling backing resources.

use std::sync::Arc;

use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

use crate::crd::{DataResource, DataResourceStatus};
use crate::error::{Error, Result};
use crate::status::upsert_condition;

/// Status condition `type` set when a feature flag or license tier denies reconcile.
pub const GATED_CONDITION_TYPE: &str = "Gated";

/// PostHog feature flag key gating Nest Athena serverless data-lake workloads.
pub const LAKE_ATHENA_FLAG: &str = "nest.lake-athena";

/// Outcome of [`check_blocking`]: allow reconciliation, or patch `Pending` + `Gated=False`.
#[derive(Debug)]
pub enum Decision {
    /// Both category and lake-athena gates passed.
    Allowed,
    /// Denied — write this status patch and requeue without touching backing objects.
    Denied(DataResourceStatus),
}

/// Returns `true` when `ty` is one of the 5 analytics types owned by `svc-query`.
pub fn is_analytics_type(ty: &str) -> bool {
    matches!(
        ty,
        "warehouse/trino" | "warehouse/duckdb" | "lakehouse/iceberg" | "clickhouse" | "search"
    )
}

/// Returns `true` when `ty` additionally requires the `nest.lake-athena` flag.
pub fn requires_lake_athena_flag(ty: &str) -> bool {
    matches!(
        ty,
        "warehouse/trino" | "warehouse/duckdb" | "lakehouse/iceberg"
    )
}

/// Evaluates `nest.analytics` (and `nest.lake-athena` when applicable) on
/// tokio's blocking pool so synchronous HTTP flag lookups never stall the runtime.
pub async fn check_blocking(
    gate: &Arc<nest_gating::Gate>,
    lake_athena_flags: &Arc<dyn nest_gating::FlagProvider>,
    dr: &DataResource,
    existing: Vec<Condition>,
    last_transition: Time,
) -> Result<Decision> {
    if !is_analytics_type(&dr.spec.r#type) {
        return Err(Error::InvalidSpec(format!(
            "type '{}' is not an analytics type owned by svc-query",
            dr.spec.r#type
        )));
    }
    let namespace = dr
        .metadata
        .namespace
        .clone()
        .ok_or(Error::MissingNamespace)?;
    let tenant = dr.spec.tenant.clone();
    let generation = dr.metadata.generation;
    let needs_athena = requires_lake_athena_flag(&dr.spec.r#type);

    let gate = gate.clone();
    let lake_flags = lake_athena_flags.clone();
    let (allowed, code, message) = tokio::task::spawn_blocking(move || {
        let cat_decision = gate.evaluate("analytics", &namespace, &tenant);
        if !cat_decision.allowed {
            return (false, cat_decision.code, cat_decision.message);
        }
        if needs_athena {
            match lake_flags.flag_enabled(LAKE_ATHENA_FLAG, &tenant) {
                Ok(true) => {}
                Ok(false) => {
                    return (
                        false,
                        nest_gating::FLAG_DISABLED_CODE.to_string(),
                        format!("feature flag {LAKE_ATHENA_FLAG} is disabled for tenant"),
                    );
                }
                Err(err) => {
                    return (
                        false,
                        nest_gating::FLAG_DISABLED_CODE.to_string(),
                        format!("feature flag {LAKE_ATHENA_FLAG} unavailable (fail-closed): {err}"),
                    );
                }
            }
        }
        (true, String::new(), String::new())
    })
    .await
    .map_err(|e| Error::Other(format!("gate task failed: {e}")))?;

    if allowed {
        return Ok(Decision::Allowed);
    }

    let mut conditions = existing;
    upsert_condition(
        &mut conditions,
        Condition {
            type_: GATED_CONDITION_TYPE.to_string(),
            status: "False".to_string(),
            reason: code,
            message,
            observed_generation: generation,
            last_transition_time: last_transition,
        },
    );
    Ok(Decision::Denied(DataResourceStatus {
        phase: Some("Pending".to_string()),
        conditions: Some(conditions),
        endpoints: None,
        observed_generation: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::fixtures;
    use k8s_openapi::jiff::Timestamp;

    struct FixedFlag(bool);
    impl nest_gating::FlagProvider for FixedFlag {
        fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
            Ok(self.0)
        }
    }

    struct ErrFlag;
    impl nest_gating::FlagProvider for ErrFlag {
        fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
            Err(anyhow::anyhow!("posthog unreachable"))
        }
    }

    struct ProTier;
    impl nest_gating::TierProvider for ProTier {
        fn tier(&self, _ns: &str, _tenant: &str) -> anyhow::Result<String> {
            Ok("professional".to_string())
        }
    }

    fn now() -> Time {
        Time(Timestamp::now())
    }

    #[tokio::test]
    async fn allows_when_both_analytics_and_lake_athena_flags_enabled() {
        let g = Arc::new(nest_gating::Gate::new(FixedFlag(true), ProTier));
        let f: Arc<dyn nest_gating::FlagProvider> = Arc::new(FixedFlag(true));
        for ty in [
            "warehouse/trino",
            "warehouse/duckdb",
            "lakehouse/iceberg",
            "clickhouse",
            "search",
        ] {
            let dr = fixtures::dr(ty, "0193f8a2-7c11-7000-8000-4a91c0ffee01", None);
            let decision = check_blocking(&g, &f, &dr, vec![], now())
                .await
                .expect("check");
            assert!(
                matches!(decision, Decision::Allowed),
                "expected allowed for {ty}"
            );
        }
    }

    #[tokio::test]
    async fn denies_when_lake_athena_disabled_or_unreachable() {
        let g = Arc::new(nest_gating::Gate::new(FixedFlag(true), ProTier));
        let off: Arc<dyn nest_gating::FlagProvider> = Arc::new(FixedFlag(false));
        let dr = fixtures::dr("warehouse/duckdb", "t1", None);
        let Decision::Denied(status) = check_blocking(&g, &off, &dr, vec![], now())
            .await
            .expect("check")
        else {
            panic!("expected Denied");
        };
        assert_eq!(status.phase.as_deref(), Some("Pending"));
        assert_eq!(
            status.conditions.as_ref().unwrap()[0].type_,
            GATED_CONDITION_TYPE
        );

        let err_flag: Arc<dyn nest_gating::FlagProvider> = Arc::new(ErrFlag);
        let d = check_blocking(&g, &err_flag, &dr, vec![], now())
            .await
            .expect("check");
        assert!(matches!(d, Decision::Denied(_)));
    }

    #[tokio::test]
    async fn denies_when_analytics_category_disabled_and_rejects_unknown_type() {
        let g = Arc::new(nest_gating::Gate::new(FixedFlag(false), ProTier));
        let on: Arc<dyn nest_gating::FlagProvider> = Arc::new(FixedFlag(true));
        let dr = fixtures::dr("clickhouse", "t1", None);
        assert!(matches!(
            check_blocking(&g, &on, &dr, vec![], now())
                .await
                .expect("check"),
            Decision::Denied(_)
        ));

        let bad = fixtures::dr("postgres", "t1", None);
        let err = check_blocking(&g, &on, &bad, vec![], now())
            .await
            .expect_err("unknown type must error");
        assert!(matches!(err, Error::InvalidSpec(_)));
    }
}

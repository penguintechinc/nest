//! Consumption-mode resolution and `poolRef` validation for `DataResource`.

use std::collections::BTreeMap;
use std::str::FromStr;

use crate::crd::DataResourceModeView;
use crate::enums::ConsumptionMode;
use crate::error::DataPoolError;

/// Annotation preserving legacy `dedicated` behavior for pre-migration resources.
pub const LEGACY_MODE_ANNOTATION: &str = "nest.penguintech.io/legacy-mode";

/// Validates that `pool_ref` matches the RFC 1123 DNS label rule enforced by the CRD.
pub fn validate_pool_ref(pool_ref: &str) -> Result<(), DataPoolError> {
    let bytes = pool_ref.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return Err(DataPoolError::InvalidPoolRef(pool_ref.to_string()));
    }
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return Err(DataPoolError::InvalidPoolRef(pool_ref.to_string()));
    }
    if !bytes.iter().all(|&b| is_alnum(b) || b == b'-') {
        return Err(DataPoolError::InvalidPoolRef(pool_ref.to_string()));
    }
    Ok(())
}

/// Resolves the effective `ConsumptionMode` for a `DataResource`:
/// 1. Explicit `spec.mode`
/// 2. Legacy `spec.search.mode` fallback
/// 3. `nest.penguintech.io/legacy-mode` annotation (validated strictly)
/// 4. `spec.ha == true` -> `Dedicated`
/// 5. Default -> `Shared`
pub fn resolve_consumption_mode(
    spec: &DataResourceModeView,
    annotations: &BTreeMap<String, String>,
) -> Result<ConsumptionMode, DataPoolError> {
    if let Some(pool_ref) = spec.pool_ref.as_deref() {
        validate_pool_ref(pool_ref)?;
    }
    if let Some(search) = &spec.search {
        if let Some(pool_ref) = search.pool_ref.as_deref() {
            validate_pool_ref(pool_ref)?;
        }
    }

    if let Some(mode) = spec.mode {
        return Ok(mode);
    }
    if let Some(mode) = spec.search.as_ref().and_then(|s| s.mode) {
        return Ok(mode);
    }
    if let Some(raw_legacy) = annotations.get(LEGACY_MODE_ANNOTATION) {
        return ConsumptionMode::from_str(raw_legacy)
            .map_err(|_| DataPoolError::InvalidLegacyModeAnnotation(raw_legacy.clone()));
    }
    if spec.ha {
        return Ok(ConsumptionMode::Dedicated);
    }
    Ok(ConsumptionMode::Shared)
}

/// Resolves the effective `poolRef`, falling back to `spec.search.poolRef`.
pub fn resolve_pool_ref(spec: &DataResourceModeView) -> Result<Option<&str>, DataPoolError> {
    let candidate = spec
        .pool_ref
        .as_deref()
        .or_else(|| spec.search.as_ref().and_then(|s| s.pool_ref.as_deref()));
    if let Some(pool_ref) = candidate {
        validate_pool_ref(pool_ref)?;
    }
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::{DataPool, DataPoolSpec, SearchSpec};
    use crate::enums::{EngineKind, PoolPhase, PoolTier};

    #[test]
    fn enum_integer_roundtrips_and_errors() {
        for tier in [PoolTier::Free, PoolTier::Professional, PoolTier::Enterprise] {
            assert_eq!(PoolTier::try_from(tier.as_u16()).unwrap(), tier);
            assert_eq!(PoolTier::from_str(tier.as_str()).unwrap(), tier);
            assert_eq!(tier.to_string(), tier.as_str());
            let json = serde_json::to_string(&tier).unwrap();
            assert_eq!(serde_json::from_str::<PoolTier>(&json).unwrap(), tier);
        }
        assert_eq!(
            PoolTier::from_str_lenient("pro").unwrap(),
            PoolTier::Professional
        );
        assert!(PoolTier::try_from(99).is_err());
        assert!(PoolTier::from_str("pro").is_err());
        assert!(PoolTier::from_str_lenient("unknown").is_err());

        for engine in [
            EngineKind::Postgres,
            EngineKind::MariaDb,
            EngineKind::Valkey,
            EngineKind::Object,
            EngineKind::Iceberg,
            EngineKind::WideColumn,
            EngineKind::ClickHouse,
            EngineKind::Kafka,
            EngineKind::Search,
            EngineKind::Trino,
        ] {
            assert_eq!(EngineKind::try_from(engine.as_u16()).unwrap(), engine);
            assert_eq!(EngineKind::from_str(engine.as_str()).unwrap(), engine);
            assert_eq!(engine.to_string(), engine.as_str());
            let json = serde_json::to_string(&engine).unwrap();
            assert_eq!(serde_json::from_str::<EngineKind>(&json).unwrap(), engine);
        }
        assert!(EngineKind::try_from(0).is_err());
        assert!(EngineKind::from_str("couchdb").is_err());

        for mode in [ConsumptionMode::Shared, ConsumptionMode::Dedicated] {
            assert_eq!(ConsumptionMode::try_from(mode.as_u16()).unwrap(), mode);
            assert_eq!(ConsumptionMode::from_str(mode.as_str()).unwrap(), mode);
            assert_eq!(mode.to_string(), mode.as_str());
            let json = serde_json::to_string(&mode).unwrap();
            assert_eq!(
                serde_json::from_str::<ConsumptionMode>(&json).unwrap(),
                mode
            );
        }
        assert!(ConsumptionMode::try_from(3).is_err());
        assert!(ConsumptionMode::from_str("hybrid").is_err());

        for phase in [
            PoolPhase::Provisioning,
            PoolPhase::Running,
            PoolPhase::Draining,
            PoolPhase::Degraded,
            PoolPhase::Failed,
        ] {
            assert_eq!(PoolPhase::try_from(phase.as_u16()).unwrap(), phase);
            assert_eq!(PoolPhase::from_str(phase.as_str()).unwrap(), phase);
            assert_eq!(phase.to_string(), phase.as_str());
            let json = serde_json::to_string(&phase).unwrap();
            assert_eq!(serde_json::from_str::<PoolPhase>(&json).unwrap(), phase);
        }
        assert!(PoolPhase::try_from(9).is_err());
        assert!(PoolPhase::from_str("Unknown").is_err());
    }

    #[test]
    fn resource_type_to_engine_kind_mapping() {
        assert_eq!(
            EngineKind::from_resource_type("postgres").unwrap(),
            EngineKind::Postgres
        );
        assert_eq!(
            EngineKind::from_resource_type("vector").unwrap(),
            EngineKind::Postgres
        );
        assert_eq!(
            EngineKind::from_resource_type("ferretdb").unwrap(),
            EngineKind::Postgres
        );
        assert_eq!(
            EngineKind::from_resource_type("rockfs").unwrap(),
            EngineKind::Postgres
        );
        assert_eq!(
            EngineKind::from_resource_type("queue").unwrap(),
            EngineKind::Postgres
        );
        assert_eq!(
            EngineKind::from_resource_type("timeseries").unwrap(),
            EngineKind::Postgres
        );
        assert_eq!(
            EngineKind::from_resource_type("mariadb").unwrap(),
            EngineKind::MariaDb
        );
        assert_eq!(
            EngineKind::from_resource_type("mysql").unwrap(),
            EngineKind::MariaDb
        );
        assert_eq!(
            EngineKind::from_resource_type("keyvalue").unwrap(),
            EngineKind::Valkey
        );
        assert_eq!(
            EngineKind::from_resource_type("valkey-stream").unwrap(),
            EngineKind::Valkey
        );
        assert_eq!(
            EngineKind::from_resource_type("object").unwrap(),
            EngineKind::Object
        );
        assert_eq!(
            EngineKind::from_resource_type("lakehouse/iceberg").unwrap(),
            EngineKind::Iceberg
        );
        assert_eq!(
            EngineKind::from_resource_type("widecolumn").unwrap(),
            EngineKind::WideColumn
        );
        assert_eq!(
            EngineKind::from_resource_type("clickhouse").unwrap(),
            EngineKind::ClickHouse
        );
        assert_eq!(
            EngineKind::from_resource_type("kafka").unwrap(),
            EngineKind::Kafka
        );
        assert_eq!(
            EngineKind::from_resource_type("search").unwrap(),
            EngineKind::Search
        );
        assert_eq!(
            EngineKind::from_resource_type("warehouse/trino").unwrap(),
            EngineKind::Trino
        );
        assert!(EngineKind::from_resource_type("couchdb").is_err());
    }

    #[test]
    fn resolve_consumption_mode_precedence_and_fallbacks() {
        let empty = BTreeMap::new();

        // Default when nothing is set -> Shared
        let default_spec = DataResourceModeView::default();
        assert_eq!(
            resolve_consumption_mode(&default_spec, &empty).unwrap(),
            ConsumptionMode::Shared
        );

        // ha: true defaults to Dedicated when mode/search/legacy-mode are unset
        let ha_spec = DataResourceModeView {
            ha: true,
            ..Default::default()
        };
        assert_eq!(
            resolve_consumption_mode(&ha_spec, &empty).unwrap(),
            ConsumptionMode::Dedicated
        );

        // Legacy annotation preserved when mode/search.mode unset (even with ha: false)
        let mut legacy_ann = BTreeMap::new();
        legacy_ann.insert(LEGACY_MODE_ANNOTATION.to_string(), "dedicated".to_string());
        assert_eq!(
            resolve_consumption_mode(&default_spec, &legacy_ann).unwrap(),
            ConsumptionMode::Dedicated
        );

        // SearchSpec.mode fallback overrides legacy annotation and ha
        let search_shared = DataResourceModeView {
            ha: true,
            search: Some(SearchSpec {
                mode: Some(ConsumptionMode::Shared),
                pool_ref: Some("nest-search-pool".to_string()),
                version: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            resolve_consumption_mode(&search_shared, &legacy_ann).unwrap(),
            ConsumptionMode::Shared
        );
        assert_eq!(
            resolve_pool_ref(&search_shared).unwrap(),
            Some("nest-search-pool")
        );

        // Top-level mode wins over everything else
        let explicit_dedicated = DataResourceModeView {
            mode: Some(ConsumptionMode::Dedicated),
            pool_ref: Some("nest-pg17-pro-pool-01".to_string()),
            search: Some(SearchSpec {
                mode: Some(ConsumptionMode::Shared),
                pool_ref: Some("nest-search-pool".to_string()),
                version: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            resolve_consumption_mode(&explicit_dedicated, &empty).unwrap(),
            ConsumptionMode::Dedicated
        );
        assert_eq!(
            resolve_pool_ref(&explicit_dedicated).unwrap(),
            Some("nest-pg17-pro-pool-01")
        );

        // Invalid legacy annotation fails loudly
        let mut bad_ann = BTreeMap::new();
        bad_ann.insert(LEGACY_MODE_ANNOTATION.to_string(), "bogus".to_string());
        assert!(matches!(
            resolve_consumption_mode(&default_spec, &bad_ann),
            Err(DataPoolError::InvalidLegacyModeAnnotation(_))
        ));
    }

    #[test]
    fn pool_ref_rfc1123_and_datapool_spec_validation() {
        assert!(validate_pool_ref("nest-pg17-free-01").is_ok());
        assert!(validate_pool_ref("a").is_ok());
        assert!(validate_pool_ref("").is_err());
        assert!(validate_pool_ref("-leading").is_err());
        assert!(validate_pool_ref("trailing-").is_err());
        assert!(validate_pool_ref("UpperCase").is_err());
        assert!(validate_pool_ref(&"a".repeat(64)).is_err());

        let invalid_ref_spec = DataResourceModeView {
            pool_ref: Some("BAD_REF".to_string()),
            ..Default::default()
        };
        assert!(resolve_consumption_mode(&invalid_ref_spec, &BTreeMap::new()).is_err());
        assert!(resolve_pool_ref(&invalid_ref_spec).is_err());

        let invalid_search_ref = DataResourceModeView {
            search: Some(SearchSpec {
                mode: Some(ConsumptionMode::Shared),
                pool_ref: Some("-bad".to_string()),
                version: None,
            }),
            ..Default::default()
        };
        assert!(resolve_consumption_mode(&invalid_search_ref, &BTreeMap::new()).is_err());

        let pool_json = r#"{
            "apiVersion": "nest.penguintech.io/v1",
            "kind": "DataPool",
            "metadata": { "name": "nest-pg17-pro-01", "namespace": "nest-pools" },
            "spec": {
                "engineType": "postgres",
                "tier": "professional",
                "imageDigest": "ghcr.io/penguintechinc/nest/cnpg-postgres17-ext:17.2@sha256:61d2b391e3e324d05edc6c65c555989a7c544ddb72ef271b3abd4a35b57942b1"
            }
        }"#;
        let parsed: DataPool = serde_json::from_str(pool_json).unwrap();
        assert_eq!(parsed.spec.replicas, 3);
        assert_eq!(parsed.spec.max_tenants, 250);
        assert!(parsed.spec.validate().is_ok());

        let mut bad = DataPoolSpec {
            engine_type: EngineKind::Postgres,
            tier: PoolTier::Free,
            replicas: 0,
            disk_size_gi: 100,
            storage_class: "nest-block".to_string(),
            namespace: "nest-pools".to_string(),
            max_tenants: 10,
            max_slice_storage_gi: 10,
            image_digest: None,
        };
        assert!(bad.validate().is_err());
        bad.replicas = 1;
        bad.max_tenants = 0;
        assert!(bad.validate().is_err());
        bad.max_tenants = 10;
        bad.disk_size_gi = 5;
        assert!(bad.validate().is_err());
        bad.disk_size_gi = 10;
        bad.max_slice_storage_gi = 0;
        assert!(bad.validate().is_err());
        bad.max_slice_storage_gi = 10;
        bad.image_digest = Some("ghcr.io/example/pg:latest".to_string());
        assert!(bad.validate().is_err());
    }
}

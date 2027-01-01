//! 3-Tier Ceph data segregation placement resolver gated by `nest-gating`
//! (`nest.objects-pqc` + `get_tier()`).

use std::sync::Arc;

use nest_gating::{FlagProvider, TierProvider, FLAG_DISABLED_CODE, TIER_REQUIRED_CODE};
use uuid::Uuid;

use crate::error::{ObjectError, Result};

/// PostHog rollout flag key gating `nest-objects` PQC & 3-tier placement.
pub const OBJECTS_PQC_FLAG: &str = "nest.objects-pqc";

/// Three-tier Ceph object segregation model represented as integer enum codes.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlacementTier {
    /// Tier 1 (Free+): RGW tenant namespace `t_<tenant_hex>$<bucket>` + tenant PQ KEK.
    #[default]
    Tier1LogicalPqc = 1,
    /// Tier 2 (Professional+): dedicated RADOS placement target `nest-pro-<pool_id>`.
    Tier2RadosPool = 2,
    /// Tier 3 (Enterprise): dedicated physical CRUSH rule `nest-ent-<tenant_short>` + KMS.
    Tier3PhysicalCrush = 3,
}

impl PlacementTier {
    /// Returns the numeric integer enum code stored in control-plane metadata.
    #[must_use]
    pub const fn as_code(self) -> u16 {
        self as u16
    }

    /// Returns the minimum license tier required for this placement level.
    #[must_use]
    pub const fn min_license_tier(self) -> &'static str {
        match self {
            Self::Tier1LogicalPqc => "free",
            Self::Tier2RadosPool => "professional",
            Self::Tier3PhysicalCrush => "enterprise",
        }
    }
}

/// Caller request describing target tenant, bucket, and requested Ceph segregation tier.
#[derive(Debug, Clone)]
pub struct PlacementRequest {
    /// Canonical tenant UUID (`public_id`).
    pub tenant_uuid: Uuid,
    /// Kubernetes namespace holding the tenant's `Tenant` CR (for `TierProvider`).
    pub namespace: String,
    /// Logical bucket identifier (UUID string or normalized bucket name).
    pub bucket: String,
    /// Requested segregation tier.
    pub requested_tier: PlacementTier,
    /// Pool identifier required for Tier 2 (`X-Storage-Policy: nest-pro-<pool_id>`).
    pub pool_id: Option<String>,
    /// Short tenant label required for Tier 3 (`X-Storage-Policy: nest-ent-<tenant_short>`).
    pub tenant_short: Option<String>,
    /// Optional external KMS key ID for Tier 3 Enterprise BYOK wrapping.
    pub external_kms_key_id: Option<String>,
}

/// Resolved Ceph RGW placement parameters emitted by [`PlacementResolver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementDecision {
    /// Approved placement tier.
    pub tier: PlacementTier,
    /// RGW native tenant-namespaced bucket target (`t_<tenant_uuid_hex>$<bucket>`).
    pub rgw_bucket: String,
    /// Optional `X-Storage-Policy` header forwarded to `radosgw` (`None` for Tier 1).
    pub storage_policy_header: Option<String>,
    /// Optional external KMS key ID (Tier 3 Enterprise only).
    pub external_kms_key_id: Option<String>,
}

/// Resolves Ceph placement targets while enforcing `nest.objects-pqc` feature flag
/// and license tier entitlements via `nest-gating` providers.
pub struct PlacementResolver {
    flags: Arc<dyn FlagProvider>,
    tiers: Arc<dyn TierProvider>,
}

impl PlacementResolver {
    /// Builds a [`PlacementResolver`] from `nest-gating` flag and tier providers.
    #[must_use]
    pub fn new(flags: Arc<dyn FlagProvider>, tiers: Arc<dyn TierProvider>) -> Self {
        Self { flags, tiers }
    }

    /// Evaluates `nest.objects-pqc` and `get_tier()` to produce a [`PlacementDecision`],
    /// returning [`ObjectError::TierRequired`] (HTTP `402 PaymentRequired`) on denial.
    pub fn resolve(&self, req: &PlacementRequest) -> Result<PlacementDecision> {
        let tenant_str = req.tenant_uuid.to_string();
        let enabled = self
            .flags
            .flag_enabled(OBJECTS_PQC_FLAG, &tenant_str)
            .unwrap_or(false);
        if !enabled {
            return Err(ObjectError::TierRequired {
                code: FLAG_DISABLED_CODE.to_string(),
                message: format!(
                    "feature flag '{OBJECTS_PQC_FLAG}' is disabled for tenant {tenant_str}"
                ),
            });
        }

        let rgw_bucket = format!("t_{}${}", req.tenant_uuid.simple(), req.bucket);

        match req.requested_tier {
            PlacementTier::Tier1LogicalPqc => Ok(PlacementDecision {
                tier: PlacementTier::Tier1LogicalPqc,
                rgw_bucket,
                storage_policy_header: None,
                external_kms_key_id: None,
            }),
            PlacementTier::Tier2RadosPool => {
                let tier = self.lookup_tier(&req.namespace, &tenant_str, "professional")?;
                if tier_rank(&tier) < tier_rank("professional") {
                    return Err(ObjectError::TierRequired {
                        code: TIER_REQUIRED_CODE.to_string(),
                        message: "Tier 2 dedicated RADOS placement pools require Professional tier or higher".into(),
                    });
                }
                let pool_id = req.pool_id.as_deref().unwrap_or("default");
                validate_policy_token(pool_id, "pool_id")?;
                Ok(PlacementDecision {
                    tier: PlacementTier::Tier2RadosPool,
                    rgw_bucket,
                    storage_policy_header: Some(format!("nest-pro-{pool_id}")),
                    external_kms_key_id: None,
                })
            }
            PlacementTier::Tier3PhysicalCrush => {
                let tier = self.lookup_tier(&req.namespace, &tenant_str, "enterprise")?;
                if tier_rank(&tier) < tier_rank("enterprise") {
                    return Err(ObjectError::TierRequired {
                        code: TIER_REQUIRED_CODE.to_string(),
                        message: "Tier 3 physical CRUSH spindle pinning and external KMS require Enterprise tier".into(),
                    });
                }
                let short = req
                    .tenant_short
                    .clone()
                    .unwrap_or_else(|| req.tenant_uuid.simple().to_string()[..8].to_string());
                validate_policy_token(&short, "tenant_short")?;
                Ok(PlacementDecision {
                    tier: PlacementTier::Tier3PhysicalCrush,
                    rgw_bucket,
                    storage_policy_header: Some(format!("nest-ent-{short}")),
                    external_kms_key_id: req.external_kms_key_id.clone(),
                })
            }
        }
    }

    fn lookup_tier(&self, namespace: &str, tenant: &str, required: &str) -> Result<String> {
        self.tiers.tier(namespace, tenant).map_err(|err| {
            tracing::warn!(
                tenant,
                namespace,
                error = %err,
                "tier provider unavailable; denying placement fail-safe"
            );
            ObjectError::TierRequired {
                code: TIER_REQUIRED_CODE.to_string(),
                message: format!("unable to verify {required} tier entitlement"),
            }
        })
    }
}

fn validate_policy_token(token: &str, field: &str) -> Result<()> {
    if token.is_empty()
        || token.len() > 32
        || !token
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(ObjectError::InvalidArgument(format!(
            "invalid {field} {token:?}: must be 1..=32 lowercase alphanumeric/hyphen chars"
        )));
    }
    Ok(())
}

/// Maps license tier strings to monotonic rank values (`free=0`, `professional=1`, `enterprise=2`).
#[must_use]
pub fn tier_rank(tier: &str) -> u8 {
    match tier.to_ascii_lowercase().as_str() {
        "professional" | "pro" => 1,
        "enterprise" => 2,
        _ => 0,
    }
}

/// Simple static [`FlagProvider`] helper for tests and local configurations.
#[derive(Debug, Clone)]
pub struct StaticFlagProvider {
    enabled: bool,
}

impl StaticFlagProvider {
    /// Creates a provider returning `enabled` for every flag check.
    #[must_use]
    pub const fn new(enabled: bool) -> Self {
        Self { enabled }
    }
}

impl FlagProvider for StaticFlagProvider {
    fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
        Ok(self.enabled)
    }
}

/// Simple static [`TierProvider`] helper returning a fixed tier string.
#[derive(Debug, Clone)]
pub struct StaticTierProvider {
    tier: String,
}

impl StaticTierProvider {
    /// Creates a provider returning `tier` for every tenant lookup.
    #[must_use]
    pub fn new(tier: impl Into<String>) -> Self {
        Self { tier: tier.into() }
    }
}

impl TierProvider for StaticTierProvider {
    fn tier(&self, _namespace: &str, _tenant: &str) -> anyhow::Result<String> {
        Ok(self.tier.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(tier: PlacementTier) -> PlacementRequest {
        PlacementRequest {
            tenant_uuid: Uuid::parse_str("0193f8a2-7c11-7000-8000-4a91c0ffee01").expect("uuid"),
            namespace: "tenant-a".into(),
            bucket: "data".into(),
            requested_tier: tier,
            pool_id: Some("pool01".into()),
            tenant_short: Some("acme".into()),
            external_kms_key_id: Some("vault://kms/acme".into()),
        }
    }

    #[test]
    fn enforces_flag_and_three_tier_placement_gates() {
        let off = PlacementResolver::new(
            Arc::new(StaticFlagProvider::new(false)),
            Arc::new(StaticTierProvider::new("enterprise")),
        );
        assert!(matches!(
            off.resolve(&req(PlacementTier::Tier1LogicalPqc)),
            Err(ObjectError::TierRequired { ref code, .. }) if code == FLAG_DISABLED_CODE
        ));

        let free = PlacementResolver::new(
            Arc::new(StaticFlagProvider::new(true)),
            Arc::new(StaticTierProvider::new("free")),
        );
        let t1 = free
            .resolve(&req(PlacementTier::Tier1LogicalPqc))
            .expect("free gets tier 1");
        assert_eq!(t1.rgw_bucket, "t_0193f8a27c11700080004a91c0ffee01$data");
        assert!(t1.storage_policy_header.is_none());
        assert!(matches!(
            free.resolve(&req(PlacementTier::Tier2RadosPool)),
            Err(ObjectError::TierRequired { ref code, .. }) if code == TIER_REQUIRED_CODE
        ));
        assert!(matches!(
            free.resolve(&req(PlacementTier::Tier3PhysicalCrush)),
            Err(ObjectError::TierRequired { ref code, .. }) if code == TIER_REQUIRED_CODE
        ));

        let pro = PlacementResolver::new(
            Arc::new(StaticFlagProvider::new(true)),
            Arc::new(StaticTierProvider::new("professional")),
        );
        let t2 = pro
            .resolve(&req(PlacementTier::Tier2RadosPool))
            .expect("pro gets tier 2");
        assert_eq!(t2.storage_policy_header.as_deref(), Some("nest-pro-pool01"));
        assert!(pro
            .resolve(&req(PlacementTier::Tier3PhysicalCrush))
            .is_err());

        let ent = PlacementResolver::new(
            Arc::new(StaticFlagProvider::new(true)),
            Arc::new(StaticTierProvider::new("enterprise")),
        );
        let t3 = ent
            .resolve(&req(PlacementTier::Tier3PhysicalCrush))
            .expect("ent gets tier 3");
        assert_eq!(t3.storage_policy_header.as_deref(), Some("nest-ent-acme"));
        assert_eq!(t3.external_kms_key_id.as_deref(), Some("vault://kms/acme"));
        assert_eq!(PlacementTier::Tier3PhysicalCrush.as_code(), 3);
        assert_eq!(
            PlacementTier::Tier2RadosPool.min_license_tier(),
            "professional"
        );
    }
}

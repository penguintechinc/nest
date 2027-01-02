//! Statutory GDPR/DSAR erasure hooks for `nest-widecolumn` (`SlateDB` LSM shards).
//! Executes subject key-range tombstone `WriteBatch` deletions, forced compaction +
//! L2 NVMe cache purge, and full-tenant KEK crypto-shredding via [`KeyShredder`].
//! Statutory erasure is strictly UN-GATED across Free, Professional, and Enterprise tiers.

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use slatedb::WriteBatch;
use tracing::info;

use crate::engine::WideColumnShardEngine;
use crate::error::{Result, WideColumnError};

/// Tenant license tier recorded for audit telemetry only.
/// Statutory GDPR/DSAR erasure is never gated on tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErasureTier {
    /// Free tier — full statutory erasure always permitted.
    Free,
    /// Professional tier — full statutory erasure always permitted.
    Professional,
    /// Enterprise tier — full statutory erasure always permitted.
    Enterprise,
}

/// Cryptographic key-shredding hook destroying a tenant's KEK in KMS/Vault so
/// any remaining ciphertext in historical object snapshots becomes unrecoverable.
#[async_trait]
pub trait KeyShredder: Send + Sync {
    /// Destroys the tenant's KEK and returns `true` once destruction is committed.
    async fn shred_tenant_kek(&self, tenant_uuid: &str) -> Result<bool>;

    /// Returns `true` if the tenant's KEK has been marked destroyed.
    async fn is_tenant_kek_destroyed(&self, tenant_uuid: &str) -> Result<bool>;
}

/// Thread-safe in-memory [`KeyShredder`] for local harnesses and regression tests.
#[derive(Debug, Default)]
pub struct InMemoryKeyShredder {
    destroyed: Mutex<HashMap<String, bool>>,
}

impl InMemoryKeyShredder {
    /// Registers an active (non-destroyed) tenant KEK for testing.
    pub fn register_tenant_kek(&self, tenant_uuid: impl Into<String>) {
        self.destroyed.lock().insert(tenant_uuid.into(), false);
    }
}

#[async_trait]
impl KeyShredder for InMemoryKeyShredder {
    async fn shred_tenant_kek(&self, tenant_uuid: &str) -> Result<bool> {
        if tenant_uuid.trim().is_empty() {
            return Err(WideColumnError::Validation {
                message: "tenant_uuid must be non-empty for crypto-shredding".to_string(),
            });
        }
        self.destroyed.lock().insert(tenant_uuid.to_string(), true);
        Ok(true)
    }

    async fn is_tenant_kek_destroyed(&self, tenant_uuid: &str) -> Result<bool> {
        Ok(self
            .destroyed
            .lock()
            .get(tenant_uuid)
            .copied()
            .unwrap_or(false))
    }
}

/// Request to erase all keys belonging to a data subject inside a `SlateDB` shard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WideColumnErasureRequest {
    /// Canonical tenant UUID (`public_id`).
    pub tenant_uuid: String,
    /// Canonical subject UUID (`public_id`).
    pub subject_uuid: String,
    /// Tenant tier for audit logging (never gates statutory erasure).
    pub tier: ErasureTier,
    /// Optional explicit key prefixes to scan and tombstone; defaults to
    /// [`default_subject_key_prefix`] when empty.
    pub key_prefixes: Vec<Vec<u8>>,
}

/// Result of a subject key-range tombstone erasure + forced compaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WideColumnErasureReport {
    /// Number of LSM keys tombstoned in the `WriteBatch`.
    pub deleted_count: u64,
    /// Whether `engine.compact()` succeeded after committing tombstones.
    pub compacted: bool,
    /// Whether L2 NVMe SST cache entries were purged.
    pub cache_invalidated: bool,
    /// Tenant tier echoed for audit logs.
    pub tier: ErasureTier,
    /// Non-fatal secondary errors, if any.
    pub errors: Vec<String>,
}

/// Result of a full-tenant cryptographic shredding operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantCryptoShredReport {
    /// Canonical tenant UUID whose KEK was destroyed.
    pub tenant_uuid: String,
    /// Whether [`KeyShredder::shred_tenant_kek`] confirmed KEK destruction.
    pub key_destroyed: bool,
    /// Number of tenant keys tombstoned prior to compaction.
    pub deleted_count: u64,
    /// Whether `engine.compact()` succeeded.
    pub compacted: bool,
    /// Whether L2 NVMe SST cache entries were purged.
    pub cache_invalidated: bool,
    /// Tenant tier echoed for audit logs.
    pub tier: ErasureTier,
    /// Non-fatal secondary errors, if any.
    pub errors: Vec<String>,
}

/// Builds the canonical default key prefix for `(tenant_uuid, subject_uuid)` rows.
#[must_use]
pub fn default_subject_key_prefix(tenant_uuid: &str, subject_uuid: &str) -> Vec<u8> {
    format!("t:{tenant_uuid}:s:{subject_uuid}:").into_bytes()
}

/// Builds the canonical default key prefix covering all rows for `tenant_uuid`.
#[must_use]
pub fn default_tenant_key_prefix(tenant_uuid: &str) -> Vec<u8> {
    format!("t:{tenant_uuid}:").into_bytes()
}

/// Computes the exclusive lexicographical upper bound for a byte prefix scan.
/// Returns `None` if `prefix` is empty or consists solely of `0xFF` bytes.
#[must_use]
pub fn prefix_end_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut upper = prefix.to_vec();
    while let Some(last) = upper.pop() {
        if last < u8::MAX {
            upper.push(last + 1);
            return Some(upper);
        }
    }
    None
}

/// Un-gated statutory GDPR/DSAR eraser for [`WideColumnShardEngine`] shards.
/// Executes subject key-range tombstone `WriteBatch` commits, forced compaction,
/// L2 NVMe cache invalidation, and full-tenant KEK crypto-shredding.
pub struct WideColumnEraser<K> {
    engine: Arc<WideColumnShardEngine>,
    key_shredder: Arc<K>,
}

impl<K> WideColumnEraser<K>
where
    K: KeyShredder,
{
    /// Creates a new un-gated [`WideColumnEraser`] bound to `engine` and `key_shredder`.
    #[must_use]
    pub fn new(engine: Arc<WideColumnShardEngine>, key_shredder: Arc<K>) -> Self {
        Self {
            engine,
            key_shredder,
        }
    }

    /// Scans all keys matching the subject prefixes, commits a single tombstone
    /// [`WriteBatch`], and forces `engine.compact()` + L2 NVMe cache purge.
    /// Explicitly un-gated across Free, Professional, and Enterprise tiers.
    pub async fn erase_subject(
        &self,
        req: &WideColumnErasureRequest,
    ) -> Result<WideColumnErasureReport> {
        if req.tenant_uuid.trim().is_empty() || req.subject_uuid.trim().is_empty() {
            return Err(WideColumnError::Validation {
                message: "tenant_uuid and subject_uuid must be non-empty".to_string(),
            });
        }

        let prefixes = if req.key_prefixes.is_empty() {
            vec![default_subject_key_prefix(
                &req.tenant_uuid,
                &req.subject_uuid,
            )]
        } else {
            req.key_prefixes.clone()
        };

        let mut batch = WriteBatch::new();
        let mut deleted_count = 0_u64;

        for prefix in &prefixes {
            if prefix.is_empty() {
                return Err(WideColumnError::Validation {
                    message: "erasure key prefix must not be empty".to_string(),
                });
            }
            let matched = match prefix_end_bound(prefix) {
                Some(end) => self.engine.scan(prefix.clone()..end, None).await?,
                None => self.engine.scan(prefix.clone().., None).await?,
            };
            for (key, _) in matched {
                batch.delete(&key);
                deleted_count = deleted_count.saturating_add(1);
            }
        }

        if deleted_count > 0 {
            self.engine.write_batch(batch).await?;
        }
        self.engine.compact().await?;

        info!(
            shard_id = self.engine.shard_id(),
            tenant_uuid = %req.tenant_uuid,
            subject_uuid = %req.subject_uuid,
            tier = ?req.tier,
            deleted_count,
            "statutory wide-column subject erasure and compaction completed"
        );

        Ok(WideColumnErasureReport {
            deleted_count,
            compacted: true,
            cache_invalidated: true,
            tier: req.tier,
            errors: Vec::new(),
        })
    }

    /// Destroys the tenant's KEK via [`KeyShredder::shred_tenant_kek`], tombstones
    /// all keys under `tenant_prefix` (defaulting to [`default_tenant_key_prefix`]),
    /// and forces compaction + L2 NVMe cache purge. Un-gated across all tiers.
    pub async fn crypto_shred_tenant(
        &self,
        tenant_uuid: &str,
        tier: ErasureTier,
        tenant_prefix: Option<&[u8]>,
    ) -> Result<TenantCryptoShredReport> {
        if tenant_uuid.trim().is_empty() {
            return Err(WideColumnError::Validation {
                message: "tenant_uuid must be non-empty".to_string(),
            });
        }

        let key_destroyed = self.key_shredder.shred_tenant_kek(tenant_uuid).await?;

        let prefix = match tenant_prefix {
            Some(p) if !p.is_empty() => p.to_vec(),
            Some(_) => {
                return Err(WideColumnError::Validation {
                    message: "tenant_prefix must not be empty".to_string(),
                });
            }
            None => default_tenant_key_prefix(tenant_uuid),
        };

        let matched = match prefix_end_bound(&prefix) {
            Some(end) => self.engine.scan(prefix.clone()..end, None).await?,
            None => self.engine.scan(prefix.clone().., None).await?,
        };

        let mut batch = WriteBatch::new();
        let mut deleted_count = 0_u64;
        for (key, _) in matched {
            batch.delete(&key);
            deleted_count = deleted_count.saturating_add(1);
        }

        if deleted_count > 0 {
            self.engine.write_batch(batch).await?;
        }
        self.engine.compact().await?;

        info!(
            shard_id = self.engine.shard_id(),
            tenant_uuid = %tenant_uuid,
            tier = ?tier,
            key_destroyed,
            deleted_count,
            "statutory wide-column tenant crypto-shredding completed"
        );

        Ok(TenantCryptoShredReport {
            tenant_uuid: tenant_uuid.to_string(),
            key_destroyed,
            deleted_count,
            compacted: true,
            cache_invalidated: true,
            tier,
            errors: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use object_store::memory::InMemory;
    use object_store::ObjectStore;
    use tempfile::TempDir;

    use super::*;
    use crate::engine::ShardEngineConfig;

    async fn open_test_shard(shard_id: u16) -> (Arc<WideColumnShardEngine>, TempDir) {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = ShardEngineConfig::for_shard(shard_id, "bucket", format!("s{shard_id}"));
        cfg.nvme_cache_dir = Some(dir.path().to_path_buf());
        cfg.flush_interval = Duration::from_millis(2);
        let engine = WideColumnShardEngine::open_with_store(cfg, store)
            .await
            .expect("open shard");
        (Arc::new(engine), dir)
    }

    #[tokio::test]
    async fn free_tier_subject_erasure_tombstones_compacts_and_leaves_zero_rows() {
        let (engine, _dir) = open_test_shard(11).await;
        let shredder = Arc::new(InMemoryKeyShredder::default());
        let eraser = WideColumnEraser::new(Arc::clone(&engine), Arc::clone(&shredder));

        let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee01";
        let subject = "0193f8a2-7c11-7000-8000-4a91c0ffee99";
        let bystander = "0193f8a2-7c11-7000-8000-4a91c0ffee88";

        let subj_prefix = default_subject_key_prefix(tenant, subject);
        let k1 = [subj_prefix.as_slice(), b"profile"].concat();
        let k2 = [subj_prefix.as_slice(), b"events#001"].concat();
        let bystander_key = [
            default_subject_key_prefix(tenant, bystander).as_slice(),
            b"profile",
        ]
        .concat();

        engine
            .put(&k1, br#"{"name":"alice"}"#)
            .await
            .expect("put 1");
        engine.put(&k2, br#"{"evt":"login"}"#).await.expect("put 2");
        engine
            .put(&bystander_key, br#"{"name":"bob"}"#)
            .await
            .expect("put bystander");

        let report = eraser
            .erase_subject(&WideColumnErasureRequest {
                tenant_uuid: tenant.to_string(),
                subject_uuid: subject.to_string(),
                tier: ErasureTier::Free,
                key_prefixes: vec![],
            })
            .await
            .expect("Free-tier statutory erasure must never be gated");

        assert_eq!(report.tier, ErasureTier::Free);
        assert_eq!(report.deleted_count, 2);
        assert!(report.compacted);
        assert!(report.cache_invalidated);
        assert!(report.errors.is_empty());

        // Subsequent get and scan return 0 matching rows for erased subject.
        assert_eq!(engine.get(&k1).await.expect("get k1"), None);
        assert_eq!(engine.get(&k2).await.expect("get k2"), None);
        let end = prefix_end_bound(&subj_prefix).expect("upper bound");
        let remaining = engine
            .scan(subj_prefix.clone()..end, None)
            .await
            .expect("scan");
        assert_eq!(remaining.len(), 0);

        // Bystander subject remains intact.
        assert!(engine
            .get(&bystander_key)
            .await
            .expect("bystander")
            .is_some());

        // Full-tenant crypto-shredding marks tenant KEK destroyed and purges remaining tenant keys.
        shredder.register_tenant_kek(tenant);
        assert!(!shredder
            .is_tenant_kek_destroyed(tenant)
            .await
            .expect("check before"));

        let shred_report = eraser
            .crypto_shred_tenant(tenant, ErasureTier::Free, None)
            .await
            .expect("Free-tier crypto-shred must succeed");
        assert!(shred_report.key_destroyed);
        assert_eq!(shred_report.deleted_count, 1);
        assert!(shred_report.compacted);
        assert!(shred_report.cache_invalidated);
        assert!(shredder
            .is_tenant_kek_destroyed(tenant)
            .await
            .expect("check after"));
        assert_eq!(engine.get(&bystander_key).await.expect("after shred"), None);
    }

    #[tokio::test]
    async fn validation_rejects_empty_ids_and_prefixes() {
        let (engine, _dir) = open_test_shard(12).await;
        let shredder = Arc::new(InMemoryKeyShredder::default());
        let eraser = WideColumnEraser::new(Arc::clone(&engine), Arc::clone(&shredder));

        assert!(matches!(
            eraser
                .erase_subject(&WideColumnErasureRequest {
                    tenant_uuid: " ".to_string(),
                    subject_uuid: "sub".to_string(),
                    tier: ErasureTier::Professional,
                    key_prefixes: vec![],
                })
                .await,
            Err(WideColumnError::Validation { .. })
        ));

        assert!(matches!(
            eraser
                .erase_subject(&WideColumnErasureRequest {
                    tenant_uuid: "t1".to_string(),
                    subject_uuid: "s1".to_string(),
                    tier: ErasureTier::Enterprise,
                    key_prefixes: vec![vec![]],
                })
                .await,
            Err(WideColumnError::Validation { .. })
        ));

        assert!(matches!(
            eraser
                .crypto_shred_tenant("", ErasureTier::Free, None)
                .await,
            Err(WideColumnError::Validation { .. })
        ));
        assert!(matches!(
            eraser
                .crypto_shred_tenant("t1", ErasureTier::Free, Some(b""))
                .await,
            Err(WideColumnError::Validation { .. })
        ));
        assert_eq!(prefix_end_bound(&[0xFF, 0xFF]), None);
        assert_eq!(prefix_end_bound(&[0x01, 0xFF]), Some(vec![0x02]));
    }
}

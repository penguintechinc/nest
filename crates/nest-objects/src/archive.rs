//! `ARCHIVE` storage class (`8+3` EC HDD pool + fresh-context Zstd-9 pre-encryption
//! compression + WORM `GOVERNANCE`/`COMPLIANCE` retention + async `RestoreArchiveObject`
//! thaw into Tier-0 `CiphertextNvmeCache`).

use std::collections::HashMap;
use std::io::Read;
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cache_nvme::{etag_fingerprint, CacheKey, CiphertextNvmeCache};
use crate::error::{ObjectError, Result};
use crate::pqc::stream_aead::CIPHERTEXT_CHUNK_SIZE;

/// Maximum decompressed output ceiling per single archive stream call (256 MiB)
/// guarding against decompression-bomb OOM attacks.
pub const MAX_ARCHIVE_DECOMPRESS_BYTES: usize = 256 * 1024 * 1024;

/// Rook-Ceph RGW storage policy name targeting the `8+3` EC HDD archive pool.
pub const ARCHIVE_STORAGE_POLICY: &str = "nest-archive-ec83";

/// WORM Object Lock retention mode.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum RetentionMode {
    /// No WORM retention lock.
    #[default]
    None = 0,
    /// Governance lock: deletable before expiry only with explicit `bypass_governance`.
    Governance = 1,
    /// Compliance lock: immutable until `retain_until_unix_ms` even for tenant admins.
    Compliance = 2,
}

/// Per-object WORM retention and legal-hold metadata.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WormRetention {
    /// Retention mode (`None`, `Governance`, or `Compliance`).
    pub mode: RetentionMode,
    /// Retention expiry timestamp in Unix milliseconds.
    pub retain_until_unix_ms: i64,
    /// Indefinite legal hold blocking every overwrite or deletion regardless of expiry.
    pub legal_hold: bool,
}

impl WormRetention {
    /// Validates whether an overwrite or deletion is permitted at `now_unix_ms`.
    /// Returns [`ObjectError::RetentionLocked`] if legal hold or active retention blocks it.
    pub fn check_mutation_allowed(&self, now_unix_ms: i64, bypass_governance: bool) -> Result<()> {
        if self.legal_hold {
            return Err(ObjectError::RetentionLocked(
                "object is under active legal hold".into(),
            ));
        }
        if now_unix_ms < self.retain_until_unix_ms {
            match self.mode {
                RetentionMode::None => {}
                RetentionMode::Compliance => {
                    return Err(ObjectError::RetentionLocked(format!(
                        "COMPLIANCE retention active until {}",
                        self.retain_until_unix_ms
                    )));
                }
                RetentionMode::Governance => {
                    if !bypass_governance {
                        return Err(ObjectError::RetentionLocked(format!(
                            "GOVERNANCE retention active until {} (bypass header not set)",
                            self.retain_until_unix_ms
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Lifecycle state of an `ARCHIVE`-class object's thaw into Tier-0 NVMe cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveRestoreState {
    /// Cold on `nest-archive-ec83` HDD pool — direct `GetObject` fails with `403 InvalidObjectState`.
    Cold,
    /// Background EC reassembly and thaw into NVMe cache is in flight.
    Restoring,
    /// Thawed in NVMe cache until `expires_at_unix_ms`.
    Restored {
        /// Expiration timestamp in Unix milliseconds.
        expires_at_unix_ms: i64,
    },
}

/// Compresses `plaintext` with Zstd level 9 using a brand-new per-object compressor
/// context so zero cross-object or cross-tenant dictionary state can ever leak.
pub fn compress_zstd9_fresh_context(plaintext: &[u8]) -> Result<Bytes> {
    let mut compressor = zstd::bulk::Compressor::new(9)
        .map_err(|e| ObjectError::Internal(format!("create fresh zstd-9 compressor: {e}")))?;
    let compressed = compressor
        .compress(plaintext)
        .map_err(|e| ObjectError::Internal(format!("zstd-9 compression failed: {e}")))?;
    Ok(Bytes::from(compressed))
}

/// Decompresses a Zstd payload using a fresh decoder context with a strict output ceiling.
pub fn decompress_zstd_fresh_context(compressed: &[u8], max_bytes: usize) -> Result<Bytes> {
    let limit = max_bytes.min(MAX_ARCHIVE_DECOMPRESS_BYTES);
    let decoder = zstd::stream::read::Decoder::new(compressed)
        .map_err(|e| ObjectError::IntegrityViolation(format!("invalid zstd stream: {e}")))?;
    let mut limited = decoder.take((limit as u64).saturating_add(1));
    let mut out = Vec::new();
    limited
        .read_to_end(&mut out)
        .map_err(|e| ObjectError::IntegrityViolation(format!("zstd decompression failed: {e}")))?;
    if out.len() > limit {
        return Err(ObjectError::IntegrityViolation(format!(
            "decompressed archive payload exceeds limit {limit}"
        )));
    }
    Ok(Bytes::from(out))
}

/// Manages `ARCHIVE` thaw states, `403 InvalidObjectState` read guards, and background
/// thaw hydration into [`CiphertextNvmeCache`].
#[derive(Default)]
pub struct ArchivePipeline {
    states: RwLock<HashMap<Uuid, ArchiveRestoreState>>,
}

impl ArchivePipeline {
    /// Creates an empty [`ArchivePipeline`] state tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a newly uploaded `ARCHIVE` object in the cold (unthawed) state.
    pub fn mark_cold(&self, object_uuid: Uuid) {
        self.states
            .write()
            .insert(object_uuid, ArchiveRestoreState::Cold);
    }

    /// Returns the current restore state for `object_uuid` (`Cold` if untracked).
    #[must_use]
    pub fn state(&self, object_uuid: Uuid) -> ArchiveRestoreState {
        self.states
            .read()
            .get(&object_uuid)
            .copied()
            .unwrap_or(ArchiveRestoreState::Cold)
    }

    /// Enforces the `403 InvalidObjectState` guard before reading an `ARCHIVE` object.
    /// Returns the restore expiry timestamp when thawed and still unexpired.
    pub fn require_thawed(&self, object_uuid: Uuid, key: &str, now_unix_ms: i64) -> Result<i64> {
        match self.state(object_uuid) {
            ArchiveRestoreState::Restored { expires_at_unix_ms }
                if now_unix_ms < expires_at_unix_ms =>
            {
                Ok(expires_at_unix_ms)
            }
            _ => Err(ObjectError::InvalidObjectState(format!(
                "ARCHIVE object {key:?} is cold; invoke RestoreObject first"
            ))),
        }
    }

    /// Thaws ciphertext chunks of an `ARCHIVE` object into `nvme_cache` for `restore_days`
    /// and transitions its state to [`ArchiveRestoreState::Restored`].
    pub async fn thaw_into_nvme_cache(
        &self,
        object_uuid: Uuid,
        etag: &str,
        ciphertext: &Bytes,
        nvme_cache: Option<&Arc<CiphertextNvmeCache>>,
        restore_days: u32,
        now_unix_ms: i64,
    ) -> Result<(bool, i64)> {
        if restore_days == 0 {
            return Err(ObjectError::InvalidArgument(
                "restore_days must be >= 1".into(),
            ));
        }

        if let ArchiveRestoreState::Restored { expires_at_unix_ms } = self.state(object_uuid) {
            if now_unix_ms < expires_at_unix_ms {
                return Ok((true, expires_at_unix_ms));
            }
        }

        self.states
            .write()
            .insert(object_uuid, ArchiveRestoreState::Restoring);

        if let Some(cache) = nvme_cache {
            let etag_u64 = etag_fingerprint(etag);
            for (idx, chunk) in ciphertext.chunks(CIPHERTEXT_CHUNK_SIZE).enumerate() {
                let key = CacheKey {
                    object_uuid,
                    etag_u64,
                    chunk_idx: idx as u64,
                };
                cache
                    .put_ciphertext_frame(key, Bytes::copy_from_slice(chunk))
                    .await?;
            }
        }

        let ttl_ms = i64::from(restore_days).saturating_mul(86_400_000);
        let expires_at = now_unix_ms.saturating_add(ttl_ms);
        self.states.write().insert(
            object_uuid,
            ArchiveRestoreState::Restored {
                expires_at_unix_ms: expires_at,
            },
        );
        Ok((false, expires_at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd9_fresh_context_roundtrip_and_worm_retention_rules() {
        let payload = b"compressible archive telemetry log line\n".repeat(512);
        let compressed = compress_zstd9_fresh_context(&payload).expect("compress");
        assert!(compressed.len() < payload.len() / 10);
        let decompressed =
            decompress_zstd_fresh_context(&compressed, payload.len() + 64).expect("decompress");
        assert_eq!(decompressed.as_ref(), payload.as_slice());

        // Decompression limit blocks zip-bomb style expansion.
        assert!(decompress_zstd_fresh_context(&compressed, 16).is_err());

        // WORM GOVERNANCE vs COMPLIANCE vs LegalHold.
        let now = 1_000_000;
        let gov = WormRetention {
            mode: RetentionMode::Governance,
            retain_until_unix_ms: now + 60_000,
            legal_hold: false,
        };
        assert!(gov.check_mutation_allowed(now, false).is_err());
        assert!(gov.check_mutation_allowed(now, true).is_ok());
        assert!(gov.check_mutation_allowed(now + 60_000, false).is_ok());

        let comp = WormRetention {
            mode: RetentionMode::Compliance,
            retain_until_unix_ms: now + 60_000,
            legal_hold: false,
        };
        assert!(comp.check_mutation_allowed(now, false).is_err());
        assert!(comp.check_mutation_allowed(now, true).is_err());
        assert!(comp.check_mutation_allowed(now + 60_001, false).is_ok());

        let hold = WormRetention {
            mode: RetentionMode::None,
            retain_until_unix_ms: 0,
            legal_hold: true,
        };
        assert!(hold.check_mutation_allowed(now + 999_999, true).is_err());
    }

    #[tokio::test]
    async fn archive_guard_blocks_cold_reads_and_thaws_into_nvme_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache =
            Arc::new(CiphertextNvmeCache::open(dir.path().join("archive.nvme"), 8).expect("cache"));
        let archive = ArchivePipeline::new();
        let obj = Uuid::new_v4();
        let now = 1_700_000_000_000;

        archive.mark_cold(obj);
        let err = archive
            .require_thawed(obj, "cold.parquet", now)
            .expect_err("cold read must fail");
        assert!(matches!(err, ObjectError::InvalidObjectState(_)));

        let cipher = Bytes::from(vec![0xCCu8; 4096]);
        let (already, exp) = archive
            .thaw_into_nvme_cache(obj, "etag-1", &cipher, Some(&cache), 3, now)
            .await
            .expect("thaw");
        assert!(!already);
        assert_eq!(exp, now + 3 * 86_400_000);
        assert_eq!(
            archive
                .require_thawed(obj, "cold.parquet", now)
                .expect("warm"),
            exp
        );

        let key = CacheKey {
            object_uuid: obj,
            etag_u64: etag_fingerprint("etag-1"),
            chunk_idx: 0,
        };
        assert_eq!(
            cache.get_ciphertext_frame(&key).await.expect("cached"),
            Some(cipher)
        );
    }
}

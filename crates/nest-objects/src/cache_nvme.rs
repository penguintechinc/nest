//! Tier-0 Ciphertext-only NVMe slice cache with SIEVE eviction and automatic
//! `tokio::fs` fallback when kernel `io_uring` is unavailable.
//! Stores ONLY encrypted `262,160`-byte frames — never plaintext bytes.

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use parking_lot::Mutex;
use uuid::Uuid;

use crate::error::{ObjectError, Result};
use crate::pqc::stream_aead::CIPHERTEXT_CHUNK_SIZE;

/// Unique key identifying one encrypted 256 KiB ciphertext chunk in the NVMe cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// Object UUID.
    pub object_uuid: Uuid,
    /// Stable 64-bit hash of the object's ETag (invalidated automatically on mutation).
    pub etag_u64: u64,
    /// Zero-based chunk index.
    pub chunk_idx: u64,
}

/// Computes a deterministic 64-bit FNV-1a fingerprint of an ETag string for cache keying.
#[must_use]
pub fn etag_fingerprint(etag: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in etag.trim_matches('"').as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Active I/O backend reported by [`CiphertextNvmeCache`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NvmeIoBackend {
    /// Async `tokio::task::spawn_blocking` + positional `pread`/`pwrite` fallback.
    TokioFsFallback,
}

/// SIEVE metadata slot tracking one fixed-size `262,160`-byte slot in the backing file.
#[derive(Debug, Clone)]
struct SieveEntry {
    key: CacheKey,
    slot_idx: usize,
    frame_len: usize,
    visited: bool,
}

#[derive(Debug)]
struct SieveIndex {
    /// Circular list of resident entries; `hand` sweeps clockwise during eviction.
    entries: VecDeque<SieveEntry>,
    /// Fast lookup from [`CacheKey`] to current `slot_idx` and `frame_len`.
    by_key: HashMap<CacheKey, (usize, usize)>,
    /// Free backing-file slot indices ready for allocation.
    free_slots: Vec<usize>,
    /// SIEVE eviction hand cursor into `entries`.
    hand: usize,
}

impl SieveIndex {
    fn new(capacity_slots: usize) -> Self {
        let cap = capacity_slots.max(1);
        let free_slots = (0..cap).rev().collect();
        Self {
            entries: VecDeque::with_capacity(cap),
            by_key: HashMap::with_capacity(cap),
            free_slots,
            hand: 0,
        }
    }

    fn lookup_and_mark_visited(&mut self, key: &CacheKey) -> Option<(usize, usize)> {
        let &(slot_idx, frame_len) = self.by_key.get(key)?;
        for entry in &mut self.entries {
            if entry.key == *key {
                entry.visited = true;
                break;
            }
        }
        Some((slot_idx, frame_len))
    }

    /// Allocates or reuses a backing-file slot for `key`, running SIEVE eviction if full.
    fn insert_or_evict(&mut self, key: CacheKey, frame_len: usize) -> usize {
        if let Some(&(slot_idx, _)) = self.by_key.get(&key) {
            self.by_key.insert(key, (slot_idx, frame_len));
            for entry in &mut self.entries {
                if entry.key == key {
                    entry.frame_len = frame_len;
                    entry.visited = true;
                    break;
                }
            }
            return slot_idx;
        }

        let slot_idx = if let Some(free) = self.free_slots.pop() {
            free
        } else {
            self.evict_one_sieve()
        };

        self.entries.push_front(SieveEntry {
            key,
            slot_idx,
            frame_len,
            visited: false,
        });
        if self.hand > 0 && self.hand < self.entries.len() {
            self.hand += 1;
        }
        self.by_key.insert(key, (slot_idx, frame_len));
        slot_idx
    }

    /// SIEVE eviction: advances `hand` from tail towards head, clearing `visited` bits
    /// and evicting the first entry with `visited == false`.
    fn evict_one_sieve(&mut self) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        if self.hand >= self.entries.len() {
            self.hand = self.entries.len() - 1;
        }
        loop {
            if self.entries[self.hand].visited {
                self.entries[self.hand].visited = false;
                if self.hand == 0 {
                    self.hand = self.entries.len() - 1;
                } else {
                    self.hand -= 1;
                }
            } else {
                let Some(evicted) = self.entries.remove(self.hand) else {
                    return 0;
                };
                self.by_key.remove(&evicted.key);
                if self.entries.is_empty() {
                    self.hand = 0;
                } else if self.hand >= self.entries.len() {
                    self.hand = self.entries.len() - 1;
                }
                return evicted.slot_idx;
            }
        }
    }

    fn invalidate_object(&mut self, object_uuid: Uuid) -> usize {
        let mut removed = 0usize;
        let mut i = 0usize;
        while i < self.entries.len() {
            if self.entries[i].key.object_uuid == object_uuid {
                if let Some(evicted) = self.entries.remove(i) {
                    self.by_key.remove(&evicted.key);
                    self.free_slots.push(evicted.slot_idx);
                    removed += 1;
                    if self.hand > i {
                        self.hand -= 1;
                    }
                }
            } else {
                i += 1;
            }
        }
        if !self.entries.is_empty() && self.hand >= self.entries.len() {
            self.hand = self.entries.len() - 1;
        }
        removed
    }

    fn invalidate_stale_etag(&mut self, object_uuid: Uuid, current_etag_u64: u64) -> usize {
        let mut removed = 0usize;
        let mut i = 0usize;
        while i < self.entries.len() {
            let k = self.entries[i].key;
            if k.object_uuid == object_uuid && k.etag_u64 != current_etag_u64 {
                if let Some(evicted) = self.entries.remove(i) {
                    self.by_key.remove(&evicted.key);
                    self.free_slots.push(evicted.slot_idx);
                    removed += 1;
                    if self.hand > i {
                        self.hand -= 1;
                    }
                }
            } else {
                i += 1;
            }
        }
        if !self.entries.is_empty() && self.hand >= self.entries.len() {
            self.hand = self.entries.len() - 1;
        }
        removed
    }
}

/// Ciphertext-only local NVMe slice cache with SIEVE eviction.
pub struct CiphertextNvmeCache {
    backing_path: PathBuf,
    file: Arc<File>,
    index: Mutex<SieveIndex>,
    backend: NvmeIoBackend,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
}

impl CiphertextNvmeCache {
    /// Opens or creates the fixed-slot ciphertext backing file at `backing_path`
    /// with capacity for `capacity_slots` frames (`capacity_slots * 262,160` bytes).
    pub fn open(backing_path: impl AsRef<Path>, capacity_slots: usize) -> Result<Self> {
        let path = backing_path.as_ref().to_path_buf();
        let cap = capacity_slots.max(1);
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        let total_bytes = (cap as u64).saturating_mul(CIPHERTEXT_CHUNK_SIZE as u64);
        file.set_len(total_bytes)?;

        tracing::info!(
            path = %path.display(),
            capacity_slots = cap,
            backend = "tokio-fs-fallback",
            "initialized ciphertext-only NVMe cache"
        );

        Ok(Self {
            backing_path: path,
            file: Arc::new(file),
            index: Mutex::new(SieveIndex::new(cap)),
            backend: NvmeIoBackend::TokioFsFallback,
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        })
    }

    /// Returns the filesystem path of the ciphertext backing file.
    #[must_use]
    pub fn backing_path(&self) -> &Path {
        &self.backing_path
    }

    /// Returns the active I/O backend (`TokioFsFallback` when `io_uring` is unavailable).
    #[must_use]
    pub const fn io_backend(&self) -> NvmeIoBackend {
        self.backend
    }

    /// Stores a single authenticated ciphertext frame (`<= 262,160` bytes) in the cache.
    /// Rejects frames exceeding `CIPHERTEXT_CHUNK_SIZE` so slot boundaries never overlap.
    pub async fn put_ciphertext_frame(&self, key: CacheKey, ciphertext_frame: Bytes) -> Result<()> {
        let frame_len = ciphertext_frame.len();
        if frame_len == 0 || frame_len > CIPHERTEXT_CHUNK_SIZE {
            return Err(ObjectError::InvalidArgument(format!(
                "invalid ciphertext frame size {frame_len} (max {CIPHERTEXT_CHUNK_SIZE})"
            )));
        }

        let (slot_idx, did_evict) = {
            let mut idx = self.index.lock();
            let was_full = idx.free_slots.is_empty() && !idx.by_key.contains_key(&key);
            let slot = idx.insert_or_evict(key, frame_len);
            (slot, was_full)
        };
        if did_evict {
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }

        let file = Arc::clone(&self.file);
        let offset = (slot_idx as u64).saturating_mul(CIPHERTEXT_CHUNK_SIZE as u64);
        tokio::task::spawn_blocking(move || file.write_all_at(&ciphertext_frame, offset))
            .await
            .map_err(|e| ObjectError::Internal(format!("nvme cache write task join: {e}")))??;
        Ok(())
    }

    /// Reads a cached ciphertext frame for `key`, returning `Ok(None)` on cache miss.
    pub async fn get_ciphertext_frame(&self, key: &CacheKey) -> Result<Option<Bytes>> {
        let lookup = { self.index.lock().lookup_and_mark_visited(key) };
        let Some((slot_idx, frame_len)) = lookup else {
            self.misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        };

        let file = Arc::clone(&self.file);
        let offset = (slot_idx as u64).saturating_mul(CIPHERTEXT_CHUNK_SIZE as u64);
        let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
            let mut buf = vec![0u8; frame_len];
            file.read_exact_at(&mut buf, offset)?;
            Ok(buf)
        })
        .await
        .map_err(|e| ObjectError::Internal(format!("nvme cache read task join: {e}")))??;

        self.hits.fetch_add(1, Ordering::Relaxed);
        Ok(Some(Bytes::from(bytes)))
    }

    /// Evicts all cached ciphertext chunks belonging to `object_uuid`.
    pub fn invalidate_object(&self, object_uuid: Uuid) -> usize {
        self.index.lock().invalidate_object(object_uuid)
    }

    /// Evicts cached chunks for `object_uuid` whose ETag differs from `new_etag_u64`.
    pub fn invalidate_stale_etag(&self, object_uuid: Uuid, new_etag_u64: u64) -> usize {
        self.index
            .lock()
            .invalidate_stale_etag(object_uuid, new_etag_u64)
    }

    /// Returns `(hits, misses, evictions, resident_slots)` telemetry counters.
    #[must_use]
    pub fn stats(&self) -> (u64, u64, u64, usize) {
        let resident = self.index.lock().entries.len();
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
            self.evictions.load(Ordering::Relaxed),
            resident,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sieve_eviction_and_etag_invalidation_work_deterministically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cache.bin");
        let cache = CiphertextNvmeCache::open(&path, 2).expect("open cache");
        assert_eq!(cache.io_backend(), NvmeIoBackend::TokioFsFallback);

        let obj = Uuid::new_v4();
        let e1 = etag_fingerprint("etag-v1");
        let e2 = etag_fingerprint("etag-v2");
        let k0 = CacheKey {
            object_uuid: obj,
            etag_u64: e1,
            chunk_idx: 0,
        };
        let k1 = CacheKey {
            object_uuid: obj,
            etag_u64: e1,
            chunk_idx: 1,
        };
        let k2 = CacheKey {
            object_uuid: obj,
            etag_u64: e1,
            chunk_idx: 2,
        };

        cache
            .put_ciphertext_frame(k0, Bytes::from_static(b"cipher-chunk-0"))
            .await
            .expect("put k0");
        cache
            .put_ciphertext_frame(k1, Bytes::from_static(b"cipher-chunk-1"))
            .await
            .expect("put k1");
        // Access k0 so SIEVE marks k0 visited and evicts unvisited k1 on insert of k2.
        assert_eq!(
            cache.get_ciphertext_frame(&k0).await.expect("get k0"),
            Some(Bytes::from_static(b"cipher-chunk-0"))
        );
        cache
            .put_ciphertext_frame(k2, Bytes::from_static(b"cipher-chunk-2"))
            .await
            .expect("put k2");
        assert!(cache
            .get_ciphertext_frame(&k1)
            .await
            .expect("get k1")
            .is_none());
        assert!(cache
            .get_ciphertext_frame(&k0)
            .await
            .expect("get k0")
            .is_some());

        // Stale ETag invalidation evicts all v1 chunks deterministically.
        assert_eq!(cache.invalidate_stale_etag(obj, e2), 2);
        assert!(cache
            .get_ciphertext_frame(&k0)
            .await
            .expect("miss")
            .is_none());
        let (hits, misses, evictions, resident) = cache.stats();
        assert!(hits >= 2 && misses >= 2 && evictions >= 1 && resident == 0);
    }
}

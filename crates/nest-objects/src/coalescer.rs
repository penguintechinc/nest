//! Sub-64 KiB encrypted small-object coalescer packing tenant-isolated
//! ciphertext objects into `4 MiB` immutable RADOS stripes to eliminate
//! Ceph BlueStore `bluestore_min_alloc_size` space amplification.

use std::collections::HashMap;

use bytes::{Bytes, BytesMut};
use parking_lot::Mutex;
use uuid::Uuid;

use crate::error::{ObjectError, Result};

/// Maximum plaintext/ciphertext size eligible for small-object packfile coalescing (`64 KiB`).
pub const SMALL_OBJECT_THRESHOLD: usize = 65_536;

/// Target immutable RADOS packfile stripe size (`4 MiB`).
pub const PACKFILE_STRIPE_BYTES: usize = 4 * 1024 * 1024;

/// Index pointer locating one coalesced encrypted object inside an immutable stripe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StripeEntryRef {
    /// Immutable packfile stripe UUID.
    pub stripe_id: Uuid,
    /// Owning tenant UUID (stripes NEVER mix tenants).
    pub tenant_uuid: Uuid,
    /// Object UUID stored inside the stripe.
    pub object_uuid: Uuid,
    /// Byte offset inside the stripe's concatenated ciphertext payload.
    pub offset: usize,
    /// Exact ciphertext length in bytes.
    pub length: usize,
    /// Object ETag.
    pub etag: String,
}

/// Completed immutable `<= 4 MiB` RADOS stripe ready for single-object flush to Ceph.
#[derive(Debug, Clone)]
pub struct SealedStripe {
    /// Unique stripe UUID.
    pub stripe_id: Uuid,
    /// Owning tenant UUID.
    pub tenant_uuid: Uuid,
    /// Concatenated tenant-encrypted object ciphertexts.
    pub payload: Bytes,
    /// Index of every coalesced object packed in this stripe.
    pub entries: Vec<StripeEntryRef>,
}

/// Active per-tenant open packfile buffer.
struct OpenStripe {
    stripe_id: Uuid,
    tenant_uuid: Uuid,
    buf: BytesMut,
    entries: Vec<StripeEntryRef>,
}

impl OpenStripe {
    fn new(tenant_uuid: Uuid) -> Self {
        Self {
            stripe_id: Uuid::new_v4(),
            tenant_uuid,
            buf: BytesMut::with_capacity(PACKFILE_STRIPE_BYTES.min(64 * 1024)),
            entries: Vec::new(),
        }
    }

    fn seal(self) -> SealedStripe {
        SealedStripe {
            stripe_id: self.stripe_id,
            tenant_uuid: self.tenant_uuid,
            payload: self.buf.freeze(),
            entries: self.entries,
        }
    }
}

/// Packs `< 64 KiB` already-encrypted tenant objects into `4 MiB` per-tenant stripes.
#[derive(Default)]
pub struct SmallObjectCoalescer {
    max_stripe_bytes: usize,
    open_by_tenant: Mutex<HashMap<Uuid, OpenStripe>>,
    sealed: Mutex<HashMap<Uuid, SealedStripe>>,
    index: Mutex<HashMap<Uuid, StripeEntryRef>>,
}

impl SmallObjectCoalescer {
    /// Creates a coalescer with the default `4 MiB` stripe ceiling.
    #[must_use]
    pub fn new() -> Self {
        Self::with_stripe_size(PACKFILE_STRIPE_BYTES)
    }

    /// Creates a coalescer with a custom stripe ceiling (useful in unit tests).
    #[must_use]
    pub fn with_stripe_size(max_stripe_bytes: usize) -> Self {
        Self {
            max_stripe_bytes: max_stripe_bytes.max(SMALL_OBJECT_THRESHOLD),
            open_by_tenant: Mutex::new(HashMap::new()),
            sealed: Mutex::new(HashMap::new()),
            index: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `true` when `size_bytes` qualifies for sub-64 KiB coalescing.
    #[must_use]
    pub const fn is_eligible(size_bytes: usize) -> bool {
        size_bytes < SMALL_OBJECT_THRESHOLD
    }

    /// Appends a tenant-encrypted `< 64 KiB` ciphertext blob into `tenant_uuid`'s active stripe.
    /// Returns the object's [`StripeEntryRef`] and an optional [`SealedStripe`] if adding
    /// this object rolled over the `4 MiB` stripe boundary.
    pub fn append_encrypted(
        &self,
        tenant_uuid: Uuid,
        object_uuid: Uuid,
        etag: String,
        encrypted_bytes: &[u8],
    ) -> Result<(StripeEntryRef, Option<SealedStripe>)> {
        if !Self::is_eligible(encrypted_bytes.len()) {
            return Err(ObjectError::InvalidArgument(format!(
                "object size {} >= {SMALL_OBJECT_THRESHOLD} is not eligible for small-object coalescing",
                encrypted_bytes.len()
            )));
        }

        let mut flushed = None;
        let entry_ref = {
            let mut open = self.open_by_tenant.lock();
            let stripe = open
                .entry(tenant_uuid)
                .or_insert_with(|| OpenStripe::new(tenant_uuid));

            if !stripe.buf.is_empty()
                && stripe.buf.len().saturating_add(encrypted_bytes.len()) > self.max_stripe_bytes
            {
                let old = std::mem::replace(stripe, OpenStripe::new(tenant_uuid));
                flushed = Some(old.seal());
            }

            let offset = stripe.buf.len();
            stripe.buf.extend_from_slice(encrypted_bytes);
            let entry = StripeEntryRef {
                stripe_id: stripe.stripe_id,
                tenant_uuid,
                object_uuid,
                offset,
                length: encrypted_bytes.len(),
                etag,
            };
            stripe.entries.push(entry.clone());
            entry
        };

        if let Some(ref sealed) = flushed {
            self.sealed.lock().insert(sealed.stripe_id, sealed.clone());
        }
        self.index.lock().insert(object_uuid, entry_ref.clone());
        Ok((entry_ref, flushed))
    }

    /// Seals and returns the currently open stripe for `tenant_uuid`, if non-empty.
    pub fn flush_tenant(&self, tenant_uuid: Uuid) -> Option<SealedStripe> {
        let open = self.open_by_tenant.lock().remove(&tenant_uuid)?;
        if open.buf.is_empty() {
            return None;
        }
        let sealed = open.seal();
        self.sealed.lock().insert(sealed.stripe_id, sealed.clone());
        Some(sealed)
    }

    /// Reads an encrypted small object back from either an open or sealed stripe,
    /// enforcing strict `tenant_uuid` ownership.
    pub fn read_encrypted(&self, tenant_uuid: Uuid, object_uuid: Uuid) -> Result<Bytes> {
        let entry = self
            .index
            .lock()
            .get(&object_uuid)
            .cloned()
            .ok_or_else(|| ObjectError::NoSuchKey(object_uuid.to_string()))?;
        if entry.tenant_uuid != tenant_uuid {
            return Err(ObjectError::AccessDenied(
                "cross-tenant coalesced stripe read denied".into(),
            ));
        }

        if let Some(sealed) = self.sealed.lock().get(&entry.stripe_id) {
            return Ok(sealed
                .payload
                .slice(entry.offset..entry.offset + entry.length));
        }
        let open = self.open_by_tenant.lock();
        let active = open
            .get(&tenant_uuid)
            .filter(|s| s.stripe_id == entry.stripe_id)
            .ok_or_else(|| ObjectError::NoSuchKey(object_uuid.to_string()))?;
        Ok(Bytes::copy_from_slice(
            &active.buf[entry.offset..entry.offset + entry.length],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_small_objects_into_4mib_tenant_isolated_stripes() {
        let coalescer = SmallObjectCoalescer::new();
        let tenant_a = Uuid::new_v4();
        let tenant_b = Uuid::new_v4();

        // Rejects >= 64 KiB objects.
        assert!(coalescer
            .append_encrypted(tenant_a, Uuid::new_v4(), "e".into(), &vec![0u8; 65_536])
            .is_err());

        // Pack 70 x 60 KiB = 4.2 MiB -> triggers automatic seal at <= 4 MiB.
        let mut sealed_count = 0usize;
        let mut ids = Vec::new();
        for i in 0..70u8 {
            let id = Uuid::new_v4();
            let blob = vec![i; 60 * 1024];
            let (_, sealed) = coalescer
                .append_encrypted(tenant_a, id, format!("etag-{i}"), &blob)
                .expect("append");
            if let Some(s) = sealed {
                assert!(s.payload.len() <= PACKFILE_STRIPE_BYTES);
                assert_eq!(s.tenant_uuid, tenant_a);
                sealed_count += 1;
            }
            ids.push((id, i));
        }
        assert_eq!(sealed_count, 1);

        // Every object reads back identically for tenant_a and is denied to tenant_b.
        for (id, byte) in &ids {
            let got = coalescer.read_encrypted(tenant_a, *id).expect("read");
            assert_eq!(got.len(), 60 * 1024);
            assert!(got.iter().all(|b| b == byte));
            assert!(matches!(
                coalescer.read_encrypted(tenant_b, *id),
                Err(ObjectError::AccessDenied(_))
            ));
        }

        let tail = coalescer.flush_tenant(tenant_a).expect("tail stripe");
        assert!(!tail.entries.is_empty());
    }
}

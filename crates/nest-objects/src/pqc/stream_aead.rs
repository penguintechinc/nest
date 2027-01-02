//! 256 KiB chunked `AES-256-GCM` streaming AEAD encoder/decoder and aligned
//! byte-range translator for zero-copy Parquet/SSTable random seeks.

use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};

use crate::error::{ObjectError, Result};
use crate::memlock::LockedKeyBuffer;
use crate::pqc::kem::ObjectIds;

/// Plaintext chunk size in bytes (`256 KiB`).
pub const PLAINTEXT_CHUNK_SIZE: usize = 262_144;

/// AES-256-GCM authentication tag size in bytes.
pub const GCM_TAG_SIZE: usize = 16;

/// Ciphertext frame size in bytes (`256 KiB + 16 B` tag = `262,160 B`).
pub const CIPHERTEXT_CHUNK_SIZE: usize = PLAINTEXT_CHUNK_SIZE + GCM_TAG_SIZE;

/// Fixed domain prefix prepended to every chunk's 68-byte GCM AAD.
pub const AAD_PREFIX: &[u8] = b"nest-aad-v1";

/// Exact AAD length: `11 (prefix) + 16 (tenant) + 16 (bucket) + 16 (object) + 8 (chunk_idx) + 1 (is_final)`.
pub const AAD_LEN: usize = 68;

/// Computes the deterministic 96-bit GCM nonce `iv_salt ^ (0u32 || chunk_index_be64)`.
#[must_use]
pub fn chunk_nonce(iv_salt: &[u8; 12], chunk_index: u64) -> [u8; 12] {
    let mut nonce = *iv_salt;
    let idx_bytes = chunk_index.to_be_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= idx_bytes[i];
    }
    nonce
}

/// Constructs the exact 68-byte chunk AAD:
/// `b"nest-aad-v1" || tenant_uuid(16) || bucket_uuid(16) || object_uuid(16) || i_be64(8) || is_final(1)`.
#[must_use]
pub fn chunk_aad(ids: &ObjectIds, chunk_index: u64, is_final: bool) -> [u8; AAD_LEN] {
    let mut aad = [0u8; AAD_LEN];
    aad[0..11].copy_from_slice(AAD_PREFIX);
    aad[11..27].copy_from_slice(ids.tenant_uuid.as_bytes());
    aad[27..43].copy_from_slice(ids.bucket_uuid.as_bytes());
    aad[43..59].copy_from_slice(ids.object_uuid.as_bytes());
    aad[59..67].copy_from_slice(&chunk_index.to_be_bytes());
    aad[67] = u8::from(is_final);
    aad
}

/// Byte-range translation plan mapping a plaintext `[plain_start..plain_end)` slice
/// onto the exact intersecting 256 KiB ciphertext frames on RADOS / NVMe cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CipherRangePlan {
    /// First intersecting chunk index (inclusive).
    pub first_chunk: u64,
    /// Last intersecting chunk index (inclusive).
    pub last_chunk: u64,
    /// Aligned ciphertext byte offset start (inclusive).
    pub cipher_start: u64,
    /// Aligned ciphertext byte offset end (exclusive).
    pub cipher_end_exclusive: u64,
    /// Bytes to skip from the start of the first decrypted chunk.
    pub leading_trim: usize,
    /// Exact number of plaintext bytes requested.
    pub plain_len: u64,
    /// Total number of chunks in the complete object.
    pub total_chunks: u64,
}

impl CipherRangePlan {
    /// Returns the number of 256 KiB ciphertext chunks fetched by this range read.
    #[must_use]
    pub const fn chunk_count(&self) -> u64 {
        self.last_chunk - self.first_chunk + 1
    }

    /// Returns the exact number of ciphertext bytes fetched by this range read.
    #[must_use]
    pub const fn cipher_byte_len(&self) -> u64 {
        self.cipher_end_exclusive - self.cipher_start
    }
}

/// Translates a half-open plaintext range `[plain_start..plain_end_exclusive)` on an
/// object of `total_plaintext_len` bytes into the minimal intersecting ciphertext range.
pub fn translate_byte_range(
    plain_start: u64,
    plain_end_exclusive: u64,
    total_plaintext_len: u64,
) -> Result<CipherRangePlan> {
    if total_plaintext_len == 0 {
        return Err(ObjectError::InvalidRange(
            "cannot read non-empty byte range from empty object".to_string(),
        ));
    }
    if plain_start >= plain_end_exclusive || plain_end_exclusive > total_plaintext_len {
        return Err(ObjectError::InvalidRange(format!(
            "range [{plain_start}..{plain_end_exclusive}) out of bounds for length {total_plaintext_len}"
        )));
    }

    let chunk_plain = PLAINTEXT_CHUNK_SIZE as u64;
    let chunk_cipher = CIPHERTEXT_CHUNK_SIZE as u64;
    let total_chunks = total_plaintext_len.div_ceil(chunk_plain);
    let first_chunk = plain_start / chunk_plain;
    let last_chunk = (plain_end_exclusive - 1) / chunk_plain;
    let cipher_start = first_chunk * chunk_cipher;

    let cipher_end_exclusive = if last_chunk + 1 < total_chunks {
        (last_chunk + 1) * chunk_cipher
    } else {
        let last_plain_len = total_plaintext_len - last_chunk * chunk_plain;
        last_chunk * chunk_cipher + last_plain_len + (GCM_TAG_SIZE as u64)
    };

    let leading_trim = (plain_start - first_chunk * chunk_plain) as usize;
    Ok(CipherRangePlan {
        first_chunk,
        last_chunk,
        cipher_start,
        cipher_end_exclusive,
        leading_trim,
        plain_len: plain_end_exclusive - plain_start,
        total_chunks,
    })
}

/// Computes the exact ciphertext byte length for an object of `plaintext_len` bytes.
#[must_use]
pub const fn ciphertext_len_for_plaintext(plaintext_len: u64) -> u64 {
    if plaintext_len == 0 {
        return GCM_TAG_SIZE as u64;
    }
    let chunk_plain = PLAINTEXT_CHUNK_SIZE as u64;
    let chunks = plaintext_len.div_ceil(chunk_plain);
    plaintext_len + chunks * (GCM_TAG_SIZE as u64)
}

/// Computes the exact number of ciphertext chunks for an object of `plaintext_len` bytes.
/// A zero-byte object emits a single empty final frame carrying its 16-byte GCM tag.
#[must_use]
pub const fn chunk_count_for_plaintext(plaintext_len: u64) -> u64 {
    if plaintext_len == 0 {
        return 1;
    }
    plaintext_len.div_ceil(PLAINTEXT_CHUNK_SIZE as u64)
}

/// Stateless per-chunk `AES-256-GCM` codec bound to a single object's DEK, IV salt, and UUIDs.
pub struct ChunkedAes256GcmStream {
    key: LessSafeKey,
    iv_salt: [u8; 12],
    ids: ObjectIds,
}

impl ChunkedAes256GcmStream {
    /// Creates a chunked `AES-256-GCM` codec from an `mlock`-pinned 32-byte DEK.
    pub fn new(dek: &LockedKeyBuffer<32>, iv_salt: [u8; 12], ids: ObjectIds) -> Result<Self> {
        let unbound = UnboundKey::new(&AES_256_GCM, dek.as_slice())
            .map_err(|e| ObjectError::Crypto(format!("init AES-256-GCM key: {e}")))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
            iv_salt,
            ids,
        })
    }

    /// Encrypts one plaintext chunk (`<= 256 KiB`) into a `plaintext.len() + 16` byte
    /// authenticated ciphertext frame.
    pub fn encrypt_chunk(
        &self,
        chunk_index: u64,
        is_final: bool,
        plaintext: &[u8],
    ) -> Result<Bytes> {
        if plaintext.len() > PLAINTEXT_CHUNK_SIZE {
            return Err(ObjectError::InvalidArgument(format!(
                "plaintext chunk {} exceeds 256 KiB limit",
                plaintext.len()
            )));
        }
        let nonce_bytes = chunk_nonce(&self.iv_salt, chunk_index);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad_bytes = chunk_aad(&self.ids, chunk_index, is_final);

        let mut buf = BytesMut::with_capacity(plaintext.len() + GCM_TAG_SIZE);
        buf.extend_from_slice(plaintext);
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce, Aad::from(&aad_bytes), &mut buf)
            .map_err(|e| ObjectError::Crypto(format!("AES-256-GCM seal failed: {e}")))?;
        buf.extend_from_slice(tag.as_ref());
        Ok(buf.freeze())
    }

    /// Decrypts and authenticates one ciphertext frame for `(chunk_index, is_final)`.
    /// Any cross-tenant AAD mismatch, chunk swap, bit flip, or truncation returns
    /// [`ObjectError::IntegrityViolation`].
    pub fn decrypt_chunk(
        &self,
        chunk_index: u64,
        is_final: bool,
        ciphertext: &[u8],
    ) -> Result<Bytes> {
        if ciphertext.len() < GCM_TAG_SIZE || ciphertext.len() > CIPHERTEXT_CHUNK_SIZE {
            return Err(ObjectError::IntegrityViolation(format!(
                "invalid ciphertext chunk length {} at index {chunk_index}",
                ciphertext.len()
            )));
        }
        let nonce_bytes = chunk_nonce(&self.iv_salt, chunk_index);
        let nonce = Nonce::assume_unique_for_key(nonce_bytes);
        let aad_bytes = chunk_aad(&self.ids, chunk_index, is_final);

        let mut buf = BytesMut::from(ciphertext);
        let plaintext_len = self
            .key
            .open_in_place(nonce, Aad::from(&aad_bytes), &mut buf)
            .map_err(|_| {
                ObjectError::IntegrityViolation(format!(
                    "AES-256-GCM authentication failed at chunk {chunk_index} (is_final={is_final})"
                ))
            })?
            .len();
        buf.truncate(plaintext_len);
        Ok(buf.freeze())
    }

    /// Decrypts the ciphertext bytes returned for a [`CipherRangePlan`] and slices the
    /// exact requested plaintext sub-range zero-copy.
    pub fn decrypt_range(&self, plan: &CipherRangePlan, ciphertext: &[u8]) -> Result<Bytes> {
        let expected_len = plan.cipher_byte_len() as usize;
        if ciphertext.len() != expected_len {
            return Err(ObjectError::IntegrityViolation(format!(
                "ciphertext range length mismatch: expected {expected_len}, got {}",
                ciphertext.len()
            )));
        }
        let mut out = BytesMut::with_capacity(plan.plain_len as usize);
        let mut offset = 0usize;
        let mut remaining = plan.plain_len as usize;

        for chunk_idx in plan.first_chunk..=plan.last_chunk {
            let is_final = chunk_idx + 1 == plan.total_chunks;
            let frame_len = if chunk_idx < plan.last_chunk {
                CIPHERTEXT_CHUNK_SIZE
            } else {
                ciphertext.len().saturating_sub(offset)
            };
            let frame = &ciphertext[offset..offset + frame_len];
            offset += frame_len;

            let plain = self.decrypt_chunk(chunk_idx, is_final, frame)?;
            let slice_start = if chunk_idx == plan.first_chunk {
                plan.leading_trim
            } else {
                0
            };
            let available = plain.len().saturating_sub(slice_start);
            let take = available.min(remaining);
            out.extend_from_slice(&plain[slice_start..slice_start + take]);
            remaining -= take;
        }
        if remaining != 0 {
            return Err(ObjectError::IntegrityViolation(
                "decrypted range shorter than expected plaintext slice".to_string(),
            ));
        }
        Ok(out.freeze())
    }

    /// Encrypts an arbitrary async stream of `Bytes` chunks into bounded 256 KiB frames,
    /// calling `sink` for each emitted ciphertext frame without buffering the whole object.
    pub async fn encrypt_stream_into<S, F, Fut>(
        &self,
        mut input: S,
        mut sink: F,
    ) -> Result<StreamEncryptStats>
    where
        S: Stream<Item = Result<Bytes>> + Unpin,
        F: FnMut(u64, bool, Bytes) -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let mut enc = ChunkEncryptor::new(self);
        let mut total_plain = 0u64;
        let mut total_cipher = 0u64;
        let mut chunk_count = 0u64;

        while let Some(item) = input.next().await {
            let data = item?;
            total_plain = total_plain.saturating_add(data.len() as u64);
            let frames = enc.push(&data)?;
            for (idx, frame) in frames {
                total_cipher = total_cipher.saturating_add(frame.len() as u64);
                chunk_count += 1;
                sink(idx, false, frame).await?;
            }
        }
        let (final_idx, final_frame) = enc.finish()?;
        total_cipher = total_cipher.saturating_add(final_frame.len() as u64);
        chunk_count += 1;
        sink(final_idx, true, final_frame).await?;

        Ok(StreamEncryptStats {
            plaintext_bytes: total_plain,
            ciphertext_bytes: total_cipher,
            chunk_count,
        })
    }
}

/// Summary counters returned after streaming encryption finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamEncryptStats {
    /// Total plaintext bytes consumed.
    pub plaintext_bytes: u64,
    /// Total ciphertext bytes emitted (including 16-byte GCM tags).
    pub ciphertext_bytes: u64,
    /// Total number of authenticated chunks emitted.
    pub chunk_count: u64,
}

/// Incremental bounded-memory streaming encryptor holding at most one pending
/// 256 KiB chunk so the final frame is unambiguously tagged `is_final = true`.
pub struct ChunkEncryptor<'a> {
    codec: &'a ChunkedAes256GcmStream,
    pending: BytesMut,
    next_chunk: u64,
}

impl<'a> ChunkEncryptor<'a> {
    /// Initializes an incremental chunk encryptor bound to `codec`.
    #[must_use]
    pub fn new(codec: &'a ChunkedAes256GcmStream) -> Self {
        Self {
            codec,
            pending: BytesMut::with_capacity(PLAINTEXT_CHUNK_SIZE),
            next_chunk: 0,
        }
    }

    /// Feeds arbitrary plaintext bytes, emitting full non-final 256 KiB ciphertext frames
    /// whenever strictly more than 256 KiB has accumulated (preserving the tail for `finish`).
    pub fn push(&mut self, mut data: &[u8]) -> Result<Vec<(u64, Bytes)>> {
        let mut emitted = Vec::new();
        while !data.is_empty() {
            // If pending already holds a full chunk AND more data arrived, flush it as non-final.
            if self.pending.len() == PLAINTEXT_CHUNK_SIZE {
                let idx = self.next_chunk;
                self.next_chunk += 1;
                let frame = self.codec.encrypt_chunk(idx, false, &self.pending)?;
                self.pending.clear();
                emitted.push((idx, frame));
            }
            let space = PLAINTEXT_CHUNK_SIZE - self.pending.len();
            let take = space.min(data.len());
            self.pending.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        Ok(emitted)
    }

    /// Seals the remaining tail (which may be `0..=256 KiB`) with `is_final = true`.
    pub fn finish(mut self) -> Result<(u64, Bytes)> {
        let idx = self.next_chunk;
        let frame = self.codec.encrypt_chunk(idx, true, &self.pending)?;
        self.pending.clear();
        Ok((idx, frame))
    }
}

/// Incremental bounded-memory streaming decryptor verifying sequential chunk indices
/// and enforcing `is_final == true` on the terminal ciphertext frame.
pub struct ChunkDecryptor<'a> {
    codec: &'a ChunkedAes256GcmStream,
    pending: BytesMut,
    next_chunk: u64,
}

impl<'a> ChunkDecryptor<'a> {
    /// Initializes an incremental chunk decryptor bound to `codec`.
    #[must_use]
    pub fn new(codec: &'a ChunkedAes256GcmStream) -> Self {
        Self {
            codec,
            pending: BytesMut::with_capacity(CIPHERTEXT_CHUNK_SIZE),
            next_chunk: 0,
        }
    }

    /// Feeds arbitrary ciphertext bytes, decrypting complete non-final `262,160`-byte frames
    /// whenever strictly more than one frame is buffered.
    pub fn push(&mut self, mut data: &[u8]) -> Result<Vec<Bytes>> {
        let mut emitted = Vec::new();
        while !data.is_empty() {
            if self.pending.len() == CIPHERTEXT_CHUNK_SIZE {
                let idx = self.next_chunk;
                self.next_chunk += 1;
                let plain = self.codec.decrypt_chunk(idx, false, &self.pending)?;
                self.pending.clear();
                emitted.push(plain);
            }
            let space = CIPHERTEXT_CHUNK_SIZE - self.pending.len();
            let take = space.min(data.len());
            self.pending.extend_from_slice(&data[..take]);
            data = &data[take..];
        }
        Ok(emitted)
    }

    /// Decrypts the final buffered frame requiring `is_final == true`.
    /// Truncated streams missing the real terminal chunk fail with [`ObjectError::IntegrityViolation`].
    pub fn finish(mut self) -> Result<Bytes> {
        let idx = self.next_chunk;
        let plain = self.codec.decrypt_chunk(idx, true, &self.pending)?;
        self.pending.clear();
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memlock::MlockPolicy;
    use uuid::Uuid;

    #[test]
    fn empty_object_roundtrips_with_single_final_frame() {
        let dek =
            LockedKeyBuffer::<32>::from_array([0x42; 32], MlockPolicy::best_effort()).expect("dek");
        let ids = ObjectIds::new(Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let codec = ChunkedAes256GcmStream::new(&dek, [0x11; 12], ids).expect("codec");

        let enc = ChunkEncryptor::new(&codec);
        let (idx, frame) = enc.finish().expect("finish empty");
        assert_eq!(idx, 0);
        assert_eq!(frame.len(), GCM_TAG_SIZE);
        assert_eq!(ciphertext_len_for_plaintext(0), GCM_TAG_SIZE as u64);
        assert_eq!(chunk_count_for_plaintext(0), 1);

        let mut dec = ChunkDecryptor::new(&codec);
        assert!(dec.push(&frame).expect("push").is_empty());
        let plain = dec.finish().expect("finish decrypt");
        assert!(plain.is_empty());
    }

    #[test]
    fn range_plan_rejects_out_of_bounds_ranges() {
        assert!(translate_byte_range(0, 1, 0).is_err());
        assert!(translate_byte_range(10, 10, 100).is_err());
        assert!(translate_byte_range(50, 101, 100).is_err());
    }

    #[tokio::test]
    async fn encrypt_stream_into_and_error_paths() {
        let dek =
            LockedKeyBuffer::<32>::from_array([0x77; 32], MlockPolicy::best_effort()).expect("dek");
        let ids = ObjectIds::new(Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let codec = ChunkedAes256GcmStream::new(&dek, [0x22; 12], ids).expect("codec");

        // Oversized chunk and invalid ciphertext sizes fail loudly.
        assert!(codec
            .encrypt_chunk(0, true, &vec![0u8; PLAINTEXT_CHUNK_SIZE + 1])
            .is_err());
        assert!(codec.decrypt_chunk(0, true, &[0u8; 4]).is_err());

        let payload = vec![0x33u8; PLAINTEXT_CHUNK_SIZE + 512];
        let input = futures::stream::iter(vec![
            Ok(Bytes::copy_from_slice(&payload[..100_000])),
            Ok(Bytes::copy_from_slice(&payload[100_000..])),
        ]);
        let frames = std::sync::Arc::new(parking_lot::Mutex::new(Vec::<(u64, bool, Bytes)>::new()));
        let frames_sink = std::sync::Arc::clone(&frames);
        let stats = codec
            .encrypt_stream_into(input, move |idx, is_final, frame| {
                let sink = std::sync::Arc::clone(&frames_sink);
                async move {
                    sink.lock().push((idx, is_final, frame));
                    Ok(())
                }
            })
            .await
            .expect("encrypt_stream_into");
        assert_eq!(stats.plaintext_bytes, payload.len() as u64);
        assert_eq!(stats.chunk_count, 2);
        assert_eq!(
            stats.ciphertext_bytes,
            ciphertext_len_for_plaintext(payload.len() as u64)
        );

        let all_cipher: Vec<u8> = frames
            .lock()
            .iter()
            .flat_map(|(_, _, b)| b.iter().copied())
            .collect();
        let plan = translate_byte_range(10, 200, payload.len() as u64).expect("plan");
        assert!(codec.decrypt_range(&plan, &all_cipher[..10]).is_err());
        let tail_plan = translate_byte_range(
            PLAINTEXT_CHUNK_SIZE as u64,
            payload.len() as u64,
            payload.len() as u64,
        )
        .expect("tail plan");
        let tail_slice =
            &all_cipher[tail_plan.cipher_start as usize..tail_plan.cipher_end_exclusive as usize];
        let recovered = codec.decrypt_range(&tail_plan, tail_slice).expect("tail");
        assert_eq!(recovered.as_ref(), &payload[PLAINTEXT_CHUNK_SIZE..]);
    }
}

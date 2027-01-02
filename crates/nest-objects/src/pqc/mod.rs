//! Post-quantum cryptographic envelope primitives: hybrid `X25519 + ML-KEM-1024`
//! key encapsulation, 256 KiB chunked `AES-256-GCM` streaming AEAD with range seek,
//! and dual `ECDSA P-256 + ML-DSA-65` manifest signing.

pub mod kem;
pub mod manifest_sig;
pub mod stream_aead;

pub use kem::{
    DerivedObjectKeyMaterial, FakeIceBox, HybridEncapsulatedKey, HybridKem1024, KekProvider,
    ObjectIds, TenantPublicKek,
};
pub use manifest_sig::{
    CompressionMode, HybridManifestSignature, HybridManifestSigner, HybridManifestVerifier,
    ObjectEnvelopeHeaderV1,
};
pub use stream_aead::{
    chunk_aad, chunk_nonce, translate_byte_range, ChunkDecryptor, ChunkEncryptor,
    ChunkedAes256GcmStream, CipherRangePlan, AAD_LEN, AAD_PREFIX, CIPHERTEXT_CHUNK_SIZE,
    GCM_TAG_SIZE, PLAINTEXT_CHUNK_SIZE,
};

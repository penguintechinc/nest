//! Hybrid `ECDSA P-256 + ML-DSA-65` (NIST FIPS 204) envelope manifest signer
//! and verifier protecting `ObjectEnvelopeHeaderV1` metadata integrity.

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{
    EcdsaKeyPair, KeyPair, PqdsaKeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_ASN1,
    ECDSA_P256_SHA256_ASN1_SIGNING, ML_DSA_65, ML_DSA_65_SIGNING,
};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::error::{ObjectError, Result};
use crate::pqc::kem::{HybridEncapsulatedKey, ObjectIds};
use crate::pqc::stream_aead::PLAINTEXT_CHUNK_SIZE;

/// Domain separation prefix signed by both `ECDSA P-256` and `ML-DSA-65`.
const MANIFEST_SIGNING_DOMAIN: &[u8] = b"nest-object-envelope-v1\0";

/// Payload compression applied prior to PQ `AES-256-GCM` encryption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompressionMode {
    /// No compression (`STANDARD` storage class).
    #[default]
    None,
    /// Per-object fresh-context Zstd level 9 (`ARCHIVE` storage class).
    Zstd9,
}

/// Signed envelope header stored alongside every encrypted object (`x-amz-meta-nest-pqc-env`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectEnvelopeHeaderV1 {
    /// Envelope schema version (`1`).
    pub version: u32,
    /// Canonical `(tenant_uuid, bucket_uuid, object_uuid)` bound into AAD and HKDF.
    pub ids: ObjectIds,
    /// Hybrid `X25519 + ML-KEM-1024` encapsulated key material.
    pub encapsulated_key: HybridEncapsulatedKey,
    /// Plaintext chunk size in bytes (`262,144`).
    pub chunk_size: usize,
    /// Total uncompressed plaintext byte length (client-visible `Content-Length`).
    pub plaintext_len: u64,
    /// Byte length of the pre-encryption stream (equals `plaintext_len` unless compressed).
    pub encoded_plain_len: u64,
    /// Total encrypted ciphertext byte length stored in RADOS.
    pub ciphertext_len: u64,
    /// Total number of authenticated ciphertext chunks.
    pub chunk_count: u64,
    /// Storage class label (`STANDARD` or `ARCHIVE`).
    pub storage_class: String,
    /// Pre-encryption compression mode.
    pub compression: CompressionMode,
    /// Hex-encoded SHA-384 digest over the ciphertext stream.
    pub ciphertext_sha384_hex: String,
    /// Optional Merkle root hex for multipart uploads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multipart_merkle_root_hex: Option<String>,
    /// Object creation timestamp in Unix milliseconds.
    pub created_at_unix_ms: i64,
}

impl ObjectEnvelopeHeaderV1 {
    /// Constructs a v1 header with the standard 256 KiB chunk size.
    #[allow(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        ids: ObjectIds,
        encapsulated_key: HybridEncapsulatedKey,
        plaintext_len: u64,
        encoded_plain_len: u64,
        ciphertext_len: u64,
        chunk_count: u64,
        storage_class: impl Into<String>,
        compression: CompressionMode,
        ciphertext_sha384_hex: impl Into<String>,
        created_at_unix_ms: i64,
    ) -> Self {
        Self {
            version: 1,
            ids,
            encapsulated_key,
            chunk_size: PLAINTEXT_CHUNK_SIZE,
            plaintext_len,
            encoded_plain_len,
            ciphertext_len,
            chunk_count,
            storage_class: storage_class.into(),
            compression,
            ciphertext_sha384_hex: ciphertext_sha384_hex.into(),
            multipart_merkle_root_hex: None,
            created_at_unix_ms,
        }
    }

    /// Produces the deterministic byte message authenticated by [`HybridManifestSigner`].
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(self)
            .map_err(|e| ObjectError::Serialization(format!("serialize envelope header: {e}")))?;
        let mut msg = Vec::with_capacity(MANIFEST_SIGNING_DOMAIN.len() + json.len());
        msg.extend_from_slice(MANIFEST_SIGNING_DOMAIN);
        msg.extend_from_slice(&json);
        Ok(msg)
    }
}

/// Dual classical + post-quantum signature (`ECDSA P-256 + ML-DSA-65`) over an envelope header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridManifestSignature {
    /// Base64-encoded ASN.1 DER ECDSA P-256 SHA-256 signature.
    pub ecdsa_p256_b64: String,
    /// Base64-encoded NIST FIPS 204 ML-DSA-65 signature (3309 bytes).
    pub ml_dsa_65_b64: String,
}

/// Envelope header paired with its dual hybrid signature.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedObjectEnvelope {
    /// The signed header payload.
    pub header: ObjectEnvelopeHeaderV1,
    /// Dual `ECDSA P-256 + ML-DSA-65` signature.
    pub signature: HybridManifestSignature,
}

/// Public-key verifier for [`HybridManifestSignature`].
#[derive(Debug, Clone)]
pub struct HybridManifestVerifier {
    ecdsa_p256_pub: Vec<u8>,
    ml_dsa_65_pub: Vec<u8>,
}

impl HybridManifestVerifier {
    /// Creates a verifier from raw uncompressed ECDSA P-256 and raw ML-DSA-65 public keys.
    #[must_use]
    pub fn new(ecdsa_p256_pub: Vec<u8>, ml_dsa_65_pub: Vec<u8>) -> Self {
        Self {
            ecdsa_p256_pub,
            ml_dsa_65_pub,
        }
    }

    /// Verifies BOTH the classical ECDSA P-256 and post-quantum ML-DSA-65 signatures.
    /// Failure of either signature returns [`ObjectError::IntegrityViolation`].
    pub fn verify_header(
        &self,
        header: &ObjectEnvelopeHeaderV1,
        signature: &HybridManifestSignature,
    ) -> Result<()> {
        let msg = header.signing_bytes()?;
        self.verify_raw(&msg, signature)
    }

    /// Verifies BOTH signatures over raw bytes.
    pub fn verify_raw(&self, msg: &[u8], signature: &HybridManifestSignature) -> Result<()> {
        let ecdsa_sig = BASE64
            .decode(&signature.ecdsa_p256_b64)
            .map_err(|e| ObjectError::IntegrityViolation(format!("decode ECDSA signature: {e}")))?;
        let ml_dsa_sig = BASE64.decode(&signature.ml_dsa_65_b64).map_err(|e| {
            ObjectError::IntegrityViolation(format!("decode ML-DSA-65 signature: {e}"))
        })?;

        let ecdsa_pk = UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &self.ecdsa_p256_pub);
        ecdsa_pk.verify(msg, &ecdsa_sig).map_err(|_| {
            ObjectError::IntegrityViolation("ECDSA P-256 verification failed".into())
        })?;

        let pq_pk = UnparsedPublicKey::new(&ML_DSA_65, &self.ml_dsa_65_pub);
        pq_pk
            .verify(msg, &ml_dsa_sig)
            .map_err(|_| ObjectError::IntegrityViolation("ML-DSA-65 verification failed".into()))?;

        Ok(())
    }
}

/// Hybrid `ECDSA P-256 + ML-DSA-65` signer for object envelope headers and manifests.
pub struct HybridManifestSigner {
    ecdsa_kp: EcdsaKeyPair,
    ml_dsa_kp: PqdsaKeyPair,
}

impl std::fmt::Debug for HybridManifestSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HybridManifestSigner")
            .field("ecdsa_pub_len", &self.ecdsa_kp.public_key().as_ref().len())
            .field(
                "ml_dsa_pub_len",
                &self.ml_dsa_kp.public_key().as_ref().len(),
            )
            .finish()
    }
}

impl HybridManifestSigner {
    /// Generates a fresh hybrid `ECDSA P-256 + ML-DSA-65` signing keypair via `aws-lc-rs`.
    pub fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|e| ObjectError::Crypto(format!("generate ECDSA P-256 keypair: {e}")))?;
        let ecdsa_kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref())
            .map_err(|e| ObjectError::Crypto(format!("parse ECDSA P-256 keypair: {e}")))?;
        let ml_dsa_kp = PqdsaKeyPair::generate(&ML_DSA_65_SIGNING)
            .map_err(|e| ObjectError::Crypto(format!("generate ML-DSA-65 keypair: {e}")))?;
        Ok(Self {
            ecdsa_kp,
            ml_dsa_kp,
        })
    }

    /// Returns the public-key [`HybridManifestVerifier`] paired with this signer.
    #[must_use]
    pub fn verifier(&self) -> HybridManifestVerifier {
        HybridManifestVerifier::new(
            self.ecdsa_kp.public_key().as_ref().to_vec(),
            self.ml_dsa_kp.public_key().as_ref().to_vec(),
        )
    }

    /// Produces a dual `ECDSA P-256 + ML-DSA-65` signature over `header`.
    pub fn sign_header(&self, header: &ObjectEnvelopeHeaderV1) -> Result<HybridManifestSignature> {
        let msg = header.signing_bytes()?;
        self.sign_raw(&msg)
    }

    /// Signs arbitrary bytes with both ECDSA P-256 and ML-DSA-65.
    pub fn sign_raw(&self, msg: &[u8]) -> Result<HybridManifestSignature> {
        let rng = SystemRandom::new();
        let ecdsa_sig = self
            .ecdsa_kp
            .sign(&rng, msg)
            .map_err(|e| ObjectError::Crypto(format!("ECDSA P-256 sign failed: {e}")))?;

        let mut ml_dsa_buf = vec![0u8; ML_DSA_65_SIGNING.signature_len()];
        let written = self
            .ml_dsa_kp
            .sign(msg, &mut ml_dsa_buf)
            .map_err(|e| ObjectError::Crypto(format!("ML-DSA-65 sign failed: {e}")))?;
        ml_dsa_buf.truncate(written);

        Ok(HybridManifestSignature {
            ecdsa_p256_b64: BASE64.encode(ecdsa_sig.as_ref()),
            ml_dsa_65_b64: BASE64.encode(&ml_dsa_buf),
        })
    }

    /// Verifies a dual signature against this signer's public keys.
    pub fn verify_header(
        &self,
        header: &ObjectEnvelopeHeaderV1,
        signature: &HybridManifestSignature,
    ) -> Result<()> {
        self.verifier().verify_header(header, signature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn sample_header() -> ObjectEnvelopeHeaderV1 {
        ObjectEnvelopeHeaderV1::new(
            ObjectIds::new(Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()),
            HybridEncapsulatedKey {
                key_id: "kek-v1".into(),
                x25519_ephemeral_public_b64: BASE64.encode([1u8; 32]),
                mlkem1024_ciphertext_b64: BASE64.encode(vec![2u8; 1568]),
            },
            1024,
            1024,
            1040,
            1,
            "STANDARD",
            CompressionMode::None,
            "abcd",
            1_700_000_000_000,
        )
    }

    #[test]
    fn hybrid_manifest_signature_verifies_and_detects_tampering_on_either_algorithm() {
        let signer = HybridManifestSigner::generate().expect("generate signer");
        let header = sample_header();
        let sig = signer.sign_header(&header).expect("sign");
        signer.verify_header(&header, &sig).expect("verify ok");

        // Header tamper fails.
        let mut tampered_header = header.clone();
        tampered_header.plaintext_len = 2048;
        assert!(matches!(
            signer.verify_header(&tampered_header, &sig),
            Err(ObjectError::IntegrityViolation(_))
        ));

        // ECDSA-only tamper fails.
        let mut bad_ecdsa = sig.clone();
        let mut ecdsa_raw = BASE64.decode(&bad_ecdsa.ecdsa_p256_b64).expect("b64");
        ecdsa_raw[0] ^= 0xFF;
        bad_ecdsa.ecdsa_p256_b64 = BASE64.encode(ecdsa_raw);
        assert!(matches!(
            signer.verify_header(&header, &bad_ecdsa),
            Err(ObjectError::IntegrityViolation(_))
        ));

        // ML-DSA-65-only tamper fails.
        let mut bad_pq = sig;
        let mut pq_raw = BASE64.decode(&bad_pq.ml_dsa_65_b64).expect("b64");
        pq_raw[10] ^= 0x01;
        bad_pq.ml_dsa_65_b64 = BASE64.encode(pq_raw);
        assert!(matches!(
            signer.verify_header(&header, &bad_pq),
            Err(ObjectError::IntegrityViolation(_))
        ));
    }
}

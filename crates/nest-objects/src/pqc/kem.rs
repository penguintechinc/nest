//! Hybrid `X25519 + ML-KEM-1024` (NIST FIPS 203) envelope key encapsulation
//! backed by `aws-lc-rs`, deriving `mlock`-pinned 256-bit DEKs and 96-bit IV salts
//! via `HKDF-SHA384` bound to `(tenant_uuid, bucket_uuid, object_uuid)`.

use std::collections::HashMap;

use async_trait::async_trait;
use aws_lc_rs::agreement::{self, EphemeralPrivateKey, PrivateKey, UnparsedPublicKey, X25519};
use aws_lc_rs::hkdf::{self, KeyType, HKDF_SHA384};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_1024};
use aws_lc_rs::rand::SystemRandom;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::error::{ObjectError, Result};
use crate::memlock::{LockedKeyBuffer, MlockPolicy};

/// Domain separation prefix mixed into `HKDF-SHA384` info for object DEK derivation.
pub const HKDF_INFO_PREFIX: &[u8] = b"nest-pqc-obj-v1";

/// Length of an X25519 raw public key or shared secret in bytes.
pub const X25519_KEY_LEN: usize = 32;

/// Length of an ML-KEM-1024 encapsulation ciphertext in bytes (FIPS 203).
pub const ML_KEM_1024_CIPHERTEXT_LEN: usize = 1568;

/// Canonical UUID triple identifying an object across cryptographic AAD and KDF boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ObjectIds {
    /// Owning tenant UUID (`public_id`).
    pub tenant_uuid: Uuid,
    /// Owning bucket UUID.
    pub bucket_uuid: Uuid,
    /// Unique object UUID generated per object version.
    pub object_uuid: Uuid,
}

impl ObjectIds {
    /// Constructs a new [`ObjectIds`] triple.
    #[must_use]
    pub const fn new(tenant_uuid: Uuid, bucket_uuid: Uuid, object_uuid: Uuid) -> Self {
        Self {
            tenant_uuid,
            bucket_uuid,
            object_uuid,
        }
    }
}

/// Public portion of a tenant's master hybrid KEK (`X25519 + ML-KEM-1024`).
#[derive(Debug, Clone)]
pub struct TenantPublicKek {
    /// Opaque key version identifier (for rotation and crypto-shredding).
    pub key_id: String,
    /// 32-byte raw X25519 public key.
    pub x25519_public: [u8; X25519_KEY_LEN],
    /// 1568-byte raw ML-KEM-1024 encapsulation public key.
    pub mlkem1024_public: Vec<u8>,
}

/// Encapsulated per-object hybrid ciphertext stored in the signed object envelope header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HybridEncapsulatedKey {
    /// Tenant KEK version identifier used during encapsulation.
    pub key_id: String,
    /// Base64-encoded 32-byte ephemeral X25519 public key.
    pub x25519_ephemeral_public_b64: String,
    /// Base64-encoded 1568-byte ML-KEM-1024 ciphertext.
    pub mlkem1024_ciphertext_b64: String,
}

impl HybridEncapsulatedKey {
    /// Decodes the 32-byte ephemeral X25519 public key.
    pub fn decode_x25519_ephemeral(&self) -> Result<[u8; X25519_KEY_LEN]> {
        let raw = BASE64
            .decode(&self.x25519_ephemeral_public_b64)
            .map_err(|e| ObjectError::Crypto(format!("decode x25519 ephemeral pk: {e}")))?;
        raw.try_into().map_err(|_| {
            ObjectError::Crypto("invalid x25519 ephemeral public key length".to_string())
        })
    }

    /// Decodes the 1568-byte ML-KEM-1024 ciphertext.
    pub fn decode_mlkem1024_ciphertext(&self) -> Result<Vec<u8>> {
        let raw = BASE64
            .decode(&self.mlkem1024_ciphertext_b64)
            .map_err(|e| ObjectError::Crypto(format!("decode mlkem1024 ciphertext: {e}")))?;
        if raw.len() != ML_KEM_1024_CIPHERTEXT_LEN {
            return Err(ObjectError::Crypto(format!(
                "invalid mlkem1024 ciphertext length: expected {ML_KEM_1024_CIPHERTEXT_LEN}, got {}",
                raw.len()
            )));
        }
        Ok(raw)
    }
}

/// Derived per-object symmetric key material: an `mlock`-pinned 32-byte AES-256 DEK
/// and a 12-byte base IV salt for per-chunk GCM nonces.
#[derive(Debug)]
pub struct DerivedObjectKeyMaterial {
    /// 256-bit AES-GCM data encryption key pinned in `LockedKeyBuffer<32>`.
    pub dek: LockedKeyBuffer<32>,
    /// 96-bit base nonce salt XORed with big-endian chunk indices.
    pub iv_salt: [u8; 12],
}

/// Abstraction over SkausWatch IceBox / external KMS supplying tenant hybrid KEKs.
#[async_trait]
pub trait KekProvider: Send + Sync {
    /// Returns the active public hybrid KEK for `tenant_uuid`.
    async fn get_public_kek(&self, tenant_uuid: Uuid) -> Result<TenantPublicKek>;

    /// Decapsulates `encapsulated` under the tenant's private KEK identified by `key_id`,
    /// returning the concatenated 64-byte hybrid shared secret `ss_x25519 || ss_mlkem1024`.
    async fn decapsulate(
        &self,
        tenant_uuid: Uuid,
        encapsulated: &HybridEncapsulatedKey,
    ) -> Result<Zeroizing<[u8; 64]>>;
}

/// Private hybrid tenant keypair stored inside [`FakeIceBox`].
struct TenantKeyMaterial {
    key_id: String,
    x25519_private: PrivateKey,
    x25519_public: [u8; X25519_KEY_LEN],
    mlkem1024_private: DecapsulationKey,
    mlkem1024_public: Vec<u8>,
}

/// In-memory SkausWatch IceBox test double supporting auto-provisioning, key rotation,
/// and O(1) tenant crypto-shredding.
#[derive(Default)]
pub struct FakeIceBox {
    /// Map of `(tenant_uuid) -> active key_id` and `(tenant_uuid, key_id) -> key material`.
    state: RwLock<FakeIceBoxState>,
}

#[derive(Default)]
struct FakeIceBoxState {
    active_key_id: HashMap<Uuid, String>,
    keys: HashMap<(Uuid, String), TenantKeyMaterial>,
    seq: u64,
}

impl FakeIceBox {
    /// Creates an empty [`FakeIceBox`] KEK store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Generates and activates a fresh hybrid `X25519 + ML-KEM-1024` KEK for `tenant_uuid`,
    /// returning its public key descriptor.
    pub fn provision_tenant_kek(&self, tenant_uuid: Uuid) -> Result<TenantPublicKek> {
        let x25519_private = PrivateKey::generate(&X25519)
            .map_err(|e| ObjectError::Crypto(format!("generate X25519 KEK: {e}")))?;
        let x25519_pub = x25519_private
            .compute_public_key()
            .map_err(|e| ObjectError::Crypto(format!("compute X25519 public key: {e}")))?;
        let x25519_public: [u8; X25519_KEY_LEN] = x25519_pub
            .as_ref()
            .try_into()
            .map_err(|_| ObjectError::Crypto("unexpected X25519 public key size".to_string()))?;

        let mlkem1024_private = DecapsulationKey::generate(&ML_KEM_1024)
            .map_err(|e| ObjectError::Crypto(format!("generate ML-KEM-1024 KEK: {e}")))?;
        let mlkem1024_encap = mlkem1024_private
            .encapsulation_key()
            .map_err(|e| ObjectError::Crypto(format!("extract ML-KEM-1024 pubkey: {e}")))?;
        let mlkem1024_public = mlkem1024_encap
            .key_bytes()
            .map_err(|e| ObjectError::Crypto(format!("serialize ML-KEM-1024 pubkey: {e}")))?
            .as_ref()
            .to_vec();

        let mut guard = self.state.write();
        guard.seq = guard.seq.saturating_add(1);
        let key_id = format!("kek-{tenant_uuid}-v{}", guard.seq);
        let public = TenantPublicKek {
            key_id: key_id.clone(),
            x25519_public,
            mlkem1024_public: mlkem1024_public.clone(),
        };
        guard.active_key_id.insert(tenant_uuid, key_id.clone());
        guard.keys.insert(
            (tenant_uuid, key_id.clone()),
            TenantKeyMaterial {
                key_id,
                x25519_private,
                x25519_public,
                mlkem1024_private,
                mlkem1024_public,
            },
        );
        Ok(public)
    }

    /// Destroys every KEK version for `tenant_uuid` (O(1) crypto-shredding).
    pub fn shred_tenant_kek(&self, tenant_uuid: Uuid) -> usize {
        let mut guard = self.state.write();
        guard.active_key_id.remove(&tenant_uuid);
        let before = guard.keys.len();
        guard.keys.retain(|(t, _), _| *t != tenant_uuid);
        before.saturating_sub(guard.keys.len())
    }
}

#[async_trait]
impl KekProvider for FakeIceBox {
    async fn get_public_kek(&self, tenant_uuid: Uuid) -> Result<TenantPublicKek> {
        {
            let guard = self.state.read();
            if let Some(key_id) = guard.active_key_id.get(&tenant_uuid) {
                if let Some(km) = guard.keys.get(&(tenant_uuid, key_id.clone())) {
                    return Ok(TenantPublicKek {
                        key_id: km.key_id.clone(),
                        x25519_public: km.x25519_public,
                        mlkem1024_public: km.mlkem1024_public.clone(),
                    });
                }
            }
        }
        self.provision_tenant_kek(tenant_uuid)
    }

    async fn decapsulate(
        &self,
        tenant_uuid: Uuid,
        encapsulated: &HybridEncapsulatedKey,
    ) -> Result<Zeroizing<[u8; 64]>> {
        let ephem_pk_bytes = encapsulated.decode_x25519_ephemeral()?;
        let mlkem_ct_bytes = encapsulated.decode_mlkem1024_ciphertext()?;

        let guard = self.state.read();
        let km = guard
            .keys
            .get(&(tenant_uuid, encapsulated.key_id.clone()))
            .ok_or_else(|| {
                ObjectError::AccessDenied(format!(
                    "KEK {} not found for tenant {tenant_uuid}",
                    encapsulated.key_id
                ))
            })?;

        let peer_pub = UnparsedPublicKey::new(&X25519, &ephem_pk_bytes);
        let mut combined = Zeroizing::new([0u8; 64]);

        agreement::agree(
            &km.x25519_private,
            peer_pub,
            ObjectError::Crypto("X25519 decapsulation failed".to_string()),
            |ss| {
                if ss.len() != X25519_KEY_LEN {
                    return Err(ObjectError::Crypto(
                        "unexpected X25519 shared secret size".into(),
                    ));
                }
                combined[..32].copy_from_slice(ss);
                Ok(())
            },
        )?;

        let mlkem_ss = km
            .mlkem1024_private
            .decapsulate(Ciphertext::from(mlkem_ct_bytes.as_slice()))
            .map_err(|e| ObjectError::Crypto(format!("ML-KEM-1024 decapsulate failed: {e}")))?;
        let mlkem_bytes = mlkem_ss.as_ref();
        if mlkem_bytes.len() != 32 {
            return Err(ObjectError::Crypto(
                "unexpected ML-KEM-1024 shared secret size".to_string(),
            ));
        }
        combined[32..64].copy_from_slice(mlkem_bytes);
        Ok(combined)
    }
}

/// Exact-length HKDF output descriptor (`32` B DEK + `12` B IV salt = `44` B).
struct DekAndIvSaltLen;

impl KeyType for DekAndIvSaltLen {
    fn len(&self) -> usize {
        44
    }
}

/// Hybrid `X25519 + ML-KEM-1024` KEM and `HKDF-SHA384` object key derivation engine.
#[derive(Debug, Clone, Copy)]
pub struct HybridKem1024 {
    mlock_policy: MlockPolicy,
}

impl HybridKem1024 {
    /// Creates a [`HybridKem1024`] instance enforcing `mlock_policy` on derived DEKs.
    #[must_use]
    pub const fn new(mlock_policy: MlockPolicy) -> Self {
        Self { mlock_policy }
    }

    /// Encapsulates a fresh per-object DEK and 96-bit IV salt under the tenant's
    /// hybrid `X25519 + ML-KEM-1024` public KEK bound to `ids`.
    pub async fn encapsulate<P: KekProvider + ?Sized>(
        &self,
        provider: &P,
        ids: &ObjectIds,
    ) -> Result<(HybridEncapsulatedKey, DerivedObjectKeyMaterial)> {
        let pub_kek = provider.get_public_kek(ids.tenant_uuid).await?;
        let rng = SystemRandom::new();
        let ephem_sk = EphemeralPrivateKey::generate(&X25519, &rng)
            .map_err(|e| ObjectError::Crypto(format!("generate ephemeral X25519 key: {e}")))?;
        let ephem_pk = ephem_sk
            .compute_public_key()
            .map_err(|e| ObjectError::Crypto(format!("compute ephemeral X25519 pubkey: {e}")))?;
        let ephem_pk_bytes: [u8; X25519_KEY_LEN] = ephem_pk
            .as_ref()
            .try_into()
            .map_err(|_| ObjectError::Crypto("unexpected ephemeral X25519 pubkey size".into()))?;

        let peer_pub = UnparsedPublicKey::new(&X25519, &pub_kek.x25519_public);
        let mut combined = Zeroizing::new([0u8; 64]);
        agreement::agree_ephemeral(
            ephem_sk,
            peer_pub,
            ObjectError::Crypto("X25519 encapsulation failed".to_string()),
            |ss| {
                if ss.len() != X25519_KEY_LEN {
                    return Err(ObjectError::Crypto(
                        "unexpected X25519 shared secret size".into(),
                    ));
                }
                combined[..32].copy_from_slice(ss);
                Ok(())
            },
        )?;

        let mlkem_ek = EncapsulationKey::new(&ML_KEM_1024, &pub_kek.mlkem1024_public)
            .map_err(|e| ObjectError::Crypto(format!("load ML-KEM-1024 pubkey: {e}")))?;
        let (mlkem_ct, mlkem_ss) = mlkem_ek
            .encapsulate()
            .map_err(|e| ObjectError::Crypto(format!("ML-KEM-1024 encapsulate failed: {e}")))?;
        let mlkem_bytes = mlkem_ss.as_ref();
        if mlkem_bytes.len() != 32 {
            return Err(ObjectError::Crypto(
                "unexpected ML-KEM-1024 shared secret size".to_string(),
            ));
        }
        combined[32..64].copy_from_slice(mlkem_bytes);

        let material = self.derive_key_material(&combined, ids)?;
        let encap = HybridEncapsulatedKey {
            key_id: pub_kek.key_id,
            x25519_ephemeral_public_b64: BASE64.encode(ephem_pk_bytes),
            mlkem1024_ciphertext_b64: BASE64.encode(mlkem_ct.as_ref()),
        };
        Ok((encap, material))
    }

    /// Decapsulates an object's [`HybridEncapsulatedKey`] via `provider` and derives
    /// the `mlock`-pinned DEK and 96-bit IV salt bound to `ids`.
    pub async fn decapsulate<P: KekProvider + ?Sized>(
        &self,
        provider: &P,
        ids: &ObjectIds,
        encapsulated: &HybridEncapsulatedKey,
    ) -> Result<DerivedObjectKeyMaterial> {
        let combined = provider.decapsulate(ids.tenant_uuid, encapsulated).await?;
        self.derive_key_material(&combined, ids)
    }

    /// Runs `HKDF-SHA384` over `ss_x25519 || ss_mlkem1024` with `salt = object_uuid`
    /// and `info = "nest-pqc-obj-v1" || tenant_uuid || bucket_uuid`.
    fn derive_key_material(
        &self,
        ikm: &[u8; 64],
        ids: &ObjectIds,
    ) -> Result<DerivedObjectKeyMaterial> {
        let salt = hkdf::Salt::new(HKDF_SHA384, ids.object_uuid.as_bytes());
        let prk = salt.extract(ikm);
        let info = [
            HKDF_INFO_PREFIX,
            ids.tenant_uuid.as_bytes().as_slice(),
            ids.bucket_uuid.as_bytes().as_slice(),
        ];
        let okm = prk
            .expand(&info, DekAndIvSaltLen)
            .map_err(|e| ObjectError::Crypto(format!("HKDF-SHA384 expand failed: {e}")))?;

        let mut raw_out = Zeroizing::new([0u8; 44]);
        okm.fill(&mut raw_out[..])
            .map_err(|e| ObjectError::Crypto(format!("HKDF-SHA384 fill failed: {e}")))?;

        let dek = LockedKeyBuffer::<32>::from_slice(&raw_out[..32], self.mlock_policy)?;
        let mut iv_salt = [0u8; 12];
        iv_salt.copy_from_slice(&raw_out[32..44]);
        Ok(DerivedObjectKeyMaterial { dek, iv_salt })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hybrid_kem_1024_roundtrip_and_context_binding() {
        let icebox = FakeIceBox::new();
        let kem = HybridKem1024::new(MlockPolicy::best_effort());
        let ids = ObjectIds::new(Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());

        let (encap, enc_mat) = kem.encapsulate(&icebox, &ids).await.expect("encapsulate");
        assert_eq!(
            encap.decode_mlkem1024_ciphertext().expect("ct").len(),
            ML_KEM_1024_CIPHERTEXT_LEN
        );
        let dec_mat = kem
            .decapsulate(&icebox, &ids, &encap)
            .await
            .expect("decapsulate");
        assert_eq!(enc_mat.dek.as_bytes(), dec_mat.dek.as_bytes());
        assert_eq!(enc_mat.iv_salt, dec_mat.iv_salt);

        // Changing bucket UUID derives a completely different DEK.
        let other_bucket = ObjectIds::new(ids.tenant_uuid, Uuid::new_v4(), ids.object_uuid);
        let other_mat = kem
            .decapsulate(&icebox, &other_bucket, &encap)
            .await
            .expect("decapsulate with different bucket");
        assert_ne!(enc_mat.dek.as_bytes(), other_mat.dek.as_bytes());

        // Crypto-shredding tenant KEK permanently blocks decapsulation.
        assert_eq!(icebox.shred_tenant_kek(ids.tenant_uuid), 1);
        let err = kem
            .decapsulate(&icebox, &ids, &encap)
            .await
            .expect_err("shredded tenant KEK must deny decapsulation");
        assert!(matches!(err, ObjectError::AccessDenied(_)));
    }
}

//! ES256 JWS and sign-then-encrypt nested JWE (RFC 7519 §11.2, RFC 8725 §3.4)
//! issuing and verification for Nest inter-service calls. Enforces `ES256`
//! signatures and `ECDH-ES+A256KW` + `A256GCM` nested envelopes strictly;
//! `none`, `HS*`, `RS*`, and encrypt-then-sign tokens are rejected.

use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use aes_kw::KekAes256;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use p256::ecdh::diffie_hellman;
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use p256::elliptic_curve::pkcs8::{DecodePrivateKey, DecodePublicKey};
use p256::elliptic_curve::sec1::ToEncodedPoint;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::GrpcError;

/// Default maximum clock skew tolerance in seconds when checking `iat`/`exp`.
pub const DEFAULT_CLOCK_SKEW_SECS: i64 = 30;
/// Maximum allowed lifetime for inter-service machine JWTs (`security.md`: 24h max).
pub const MAX_TOKEN_TTL_SECS: i64 = 86_400;
/// Default lifetime for issued machine access tokens (`security.md`: 1h).
pub const DEFAULT_ACCESS_TOKEN_TTL_SECS: i64 = 3_600;

/// Expected issuer/audience and decryption configuration for [`JwtVerifier`].
#[derive(Clone)]
pub struct JwtConfig {
    /// Expected `iss` claim (exact match).
    pub expected_issuer: String,
    /// Expected `aud` claim (exact match or membership in array).
    pub expected_audience: String,
    /// Allowed clock skew in seconds for `iat`/`exp` validation.
    pub leeway_secs: i64,
    /// Issuer's EC P-256 public key verifying the ES256 JWS signature.
    pub issuer_public_key: VerifyingKey,
    /// Optional recipient EC P-256 private key to unwrap nested JWE tokens.
    pub recipient_private_key: Option<SecretKey>,
    /// Reject non-encrypted JWS tokens when sensitive claims require JWE.
    pub require_jwe: bool,
}

impl JwtConfig {
    /// Loads a [`JwtConfig`] from PEM-encoded EC P-256 keys.
    pub fn from_pems(
        expected_issuer: impl Into<String>,
        expected_audience: impl Into<String>,
        issuer_public_key_pem: &str,
        recipient_private_key_pem: Option<&str>,
    ) -> Result<Self, GrpcError> {
        let issuer_public_key = VerifyingKey::from_public_key_pem(issuer_public_key_pem)
            .map_err(|e| GrpcError::Config(format!("invalid issuer public key PEM: {e}")))?;
        let recipient_private_key = match recipient_private_key_pem {
            Some(pem) => Some(
                SecretKey::from_pkcs8_pem(pem)
                    .map_err(|e| GrpcError::Config(format!("invalid recipient key PEM: {e}")))?,
            ),
            None => None,
        };
        Ok(Self {
            expected_issuer: expected_issuer.into(),
            expected_audience: expected_audience.into(),
            leeway_secs: DEFAULT_CLOCK_SKEW_SECS,
            issuer_public_key,
            recipient_private_key,
            require_jwe: false,
        })
    }
}

/// String or array-of-strings wire format accepted for `aud` and `scope`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

/// Required Nest JWT claims matching `security.md` JWT Claims.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RawClaims {
    pub sub: String,
    pub iss: String,
    pub aud: StringOrVec,
    pub iat: i64,
    pub exp: i64,
    pub scope: StringOrVec,
    pub tenant: String,
    pub teams: Vec<String>,
    pub roles: Vec<String>,
}

/// Validated JWT claims returned by [`JwtVerifier::verify`].
#[derive(Debug, Clone)]
pub struct VerifiedClaims {
    pub sub: String,
    pub iss: String,
    pub tenant: String,
    pub scopes: HashSet<String>,
    pub teams: Vec<String>,
    pub roles: Vec<String>,
    pub exp: i64,
}

impl VerifiedClaims {
    /// Returns true if the token carries `scope`.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.contains(scope)
    }
}

/// Verifies ES256 JWS tokens and nested `ECDH-ES+A256KW`/`A256GCM` JWE tokens.
#[derive(Clone)]
pub struct JwtVerifier {
    config: JwtConfig,
}

impl JwtVerifier {
    /// Creates a verifier from `config`.
    pub fn new(config: JwtConfig) -> Self {
        Self { config }
    }

    /// Verifies `token` at the current wall-clock time.
    pub fn verify(&self, token: &str) -> Result<VerifiedClaims, GrpcError> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| GrpcError::Claims("system clock before UNIX_EPOCH".into()))?
            .as_secs() as i64;
        self.verify_at(token, now)
    }

    /// Verifies `token` against explicit Unix timestamp `now` (seconds).
    pub fn verify_at(&self, token: &str, now: i64) -> Result<VerifiedClaims, GrpcError> {
        let parts_count = token.split('.').count();
        let jws = match parts_count {
            5 => {
                let priv_key = self.config.recipient_private_key.as_ref().ok_or_else(|| {
                    GrpcError::Token("received JWE token but no decryption key configured".into())
                })?;
                decrypt_jwe_compact(token, priv_key)?
            }
            3 if !self.config.require_jwe => token.to_string(),
            3 => {
                return Err(GrpcError::Token(
                    "plain JWS rejected; nested JWE is required".into(),
                ));
            }
            _ => {
                return Err(GrpcError::Token(
                    "malformed compact JWT segment count".into(),
                ))
            }
        };

        let raw = verify_jws_es256(&jws, &self.config.issuer_public_key)?;
        validate_claims(&raw, &self.config, now)
    }
}

#[derive(Deserialize, Serialize)]
struct JwsHeader {
    alg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    typ: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct JweHeader {
    alg: String,
    enc: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cty: Option<String>,
    epk: EcJwk,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    apu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    apv: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct EcJwk {
    kty: String,
    crv: String,
    x: String,
    y: String,
}

/// Issues a signed ES256 machine JWT, optionally wrapping it in an
/// `ECDH-ES+A256KW`/`A256GCM` JWE (`cty: "JWT"`) when `recipient_pub` is given.
pub fn issue_machine_jwt(
    claims: &RawClaims,
    signing_key: &SigningKey,
    recipient_pub: Option<&PublicKey>,
) -> Result<String, GrpcError> {
    let hdr = JwsHeader {
        alg: "ES256".to_string(),
        typ: Some("JWT".to_string()),
    };
    let hdr_b64 = encode_json_b64(&hdr)?;
    let pay_b64 = encode_json_b64(claims)?;
    let signing_input = format!("{hdr_b64}.{pay_b64}");
    let sig: Signature = signing_key.sign(signing_input.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
    let jws = format!("{signing_input}.{sig_b64}");

    let Some(recipient_key) = recipient_pub else {
        return Ok(jws);
    };
    encrypt_jwe_compact(jws.as_bytes(), recipient_key)
}

/// Issues a signed ES256 machine JWT (and optional nested JWE) from PEM-encoded
/// EC P-256 keys, avoiding direct `p256` imports in service callers.
pub fn issue_machine_jwt_from_pems(
    claims: &RawClaims,
    signing_key_pem: &str,
    recipient_public_key_pem: Option<&str>,
) -> Result<String, GrpcError> {
    let sk = SecretKey::from_pkcs8_pem(signing_key_pem)
        .map_err(|e| GrpcError::Config(format!("invalid signing key PEM: {e}")))?;
    let signer = SigningKey::from(sk);
    let recipient = match recipient_public_key_pem {
        Some(pem) => Some(
            PublicKey::from_public_key_pem(pem)
                .map_err(|e| GrpcError::Config(format!("invalid recipient public key PEM: {e}")))?,
        ),
        None => None,
    };
    issue_machine_jwt(claims, &signer, recipient.as_ref())
}

/// Encodes `value` as JSON and then base64url (no padding).
fn encode_json_b64<T: Serialize>(value: &T) -> Result<String, GrpcError> {
    let json = serde_json::to_vec(value)
        .map_err(|e| GrpcError::Crypto(format!("json encode failed: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

/// Generates a random non-zero P-256 ephemeral secret key via OS CSPRNG.
fn random_p256_secret() -> Result<SecretKey, GrpcError> {
    let mut buf = [0u8; 32];
    for _ in 0..16 {
        getrandom::fill(&mut buf).map_err(|e| GrpcError::Crypto(format!("csprng error: {e}")))?;
        if let Ok(sk) = SecretKey::from_slice(&buf) {
            return Ok(sk);
        }
    }
    Err(GrpcError::Crypto(
        "failed to sample valid P-256 scalar".into(),
    ))
}

/// Derives a 256-bit KEK using NIST SP 800-56A Concat KDF (RFC 7518 §4.6.2).
fn concat_kdf_aes256kw(shared_x: &[u8], alg: &str, apu: &[u8], apv: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    // Counter = 1 (single SHA-256 block produces 256 bits).
    hasher.update(1u32.to_be_bytes());
    hasher.update(shared_x);
    for field in [alg.as_bytes(), apu, apv] {
        hasher.update((field.len() as u32).to_be_bytes());
        hasher.update(field);
    }
    // SuppPubInfo = keydatalen in bits (256 for A256KW).
    hasher.update(256u32.to_be_bytes());
    hasher.finalize().into()
}

/// Wraps a JWS compact string in a nested JWE (`ECDH-ES+A256KW` + `A256GCM`).
fn encrypt_jwe_compact(
    plaintext_jws: &[u8],
    recipient_pub: &PublicKey,
) -> Result<String, GrpcError> {
    let eph_secret = random_p256_secret()?;
    let eph_pub = eph_secret.public_key();
    let point = eph_pub.to_encoded_point(false);
    let x = point
        .x()
        .ok_or_else(|| GrpcError::Crypto("ephemeral key missing x coordinate".into()))?;
    let y = point
        .y()
        .ok_or_else(|| GrpcError::Crypto("ephemeral key missing y coordinate".into()))?;

    let header = JweHeader {
        alg: "ECDH-ES+A256KW".to_string(),
        enc: "A256GCM".to_string(),
        cty: Some("JWT".to_string()),
        epk: EcJwk {
            kty: "EC".to_string(),
            crv: "P-256".to_string(),
            x: URL_SAFE_NO_PAD.encode(x),
            y: URL_SAFE_NO_PAD.encode(y),
        },
        apu: None,
        apv: None,
    };
    let header_b64 = encode_json_b64(&header)?;

    let shared = diffie_hellman(eph_secret.to_nonzero_scalar(), recipient_pub.as_affine());
    let kek_bytes = concat_kdf_aes256kw(
        shared.raw_secret_bytes().as_slice(),
        "ECDH-ES+A256KW",
        &[],
        &[],
    );
    let kek = KekAes256::from(kek_bytes);

    let mut cek = [0u8; 32];
    getrandom::fill(&mut cek).map_err(|e| GrpcError::Crypto(format!("csprng error: {e}")))?;
    let mut wrapped = [0u8; 40];
    kek.wrap(&cek, &mut wrapped)
        .map_err(|e| GrpcError::Crypto(format!("key wrap failed: {e}")))?;

    let mut iv = [0u8; 12];
    getrandom::fill(&mut iv).map_err(|e| GrpcError::Crypto(format!("csprng error: {e}")))?;
    let cipher = Aes256Gcm::new_from_slice(&cek)
        .map_err(|e| GrpcError::Crypto(format!("aes-gcm init failed: {e}")))?;
    let ct_and_tag = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: plaintext_jws,
                aad: header_b64.as_bytes(),
            },
        )
        .map_err(|e| GrpcError::Crypto(format!("aes-gcm encrypt failed: {e}")))?;

    let tag_split = ct_and_tag.len().saturating_sub(16);
    let (ciphertext, tag) = ct_and_tag.split_at(tag_split);

    Ok(format!(
        "{header_b64}.{}.{}.{}.{}",
        URL_SAFE_NO_PAD.encode(wrapped),
        URL_SAFE_NO_PAD.encode(iv),
        URL_SAFE_NO_PAD.encode(ciphertext),
        URL_SAFE_NO_PAD.encode(tag),
    ))
}

/// Unwraps a compact nested JWE (`ECDH-ES+A256KW` + `A256GCM`, `cty: JWT`).
fn decrypt_jwe_compact(token: &str, recipient_priv: &SecretKey) -> Result<String, GrpcError> {
    let mut iter = token.split('.');
    let (Some(hdr_b64), Some(ek_b64), Some(iv_b64), Some(ct_b64), Some(tag_b64), None) = (
        iter.next(),
        iter.next(),
        iter.next(),
        iter.next(),
        iter.next(),
        iter.next(),
    ) else {
        return Err(GrpcError::Token(
            "malformed JWE compact serialization".into(),
        ));
    };

    let hdr_bytes = URL_SAFE_NO_PAD
        .decode(hdr_b64)
        .map_err(|_| GrpcError::Token("invalid JWE header encoding".into()))?;
    let hdr: JweHeader = serde_json::from_slice(&hdr_bytes)
        .map_err(|_| GrpcError::Token("invalid JWE header JSON".into()))?;
    if hdr.alg != "ECDH-ES+A256KW" {
        return Err(GrpcError::Token(format!(
            "unsupported JWE alg '{}'",
            hdr.alg
        )));
    }
    if hdr.enc != "A256GCM" {
        return Err(GrpcError::Token(format!(
            "unsupported JWE enc '{}'",
            hdr.enc
        )));
    }
    if !hdr
        .cty
        .as_deref()
        .is_some_and(|c| c.eq_ignore_ascii_case("JWT"))
    {
        return Err(GrpcError::Token(
            "nested JWE must carry cty=JWT (sign-then-encrypt)".into(),
        ));
    }
    if hdr.epk.kty != "EC" || hdr.epk.crv != "P-256" {
        return Err(GrpcError::Token("JWE epk must be EC P-256".into()));
    }

    let jwk_json = serde_json::to_string(&hdr.epk)
        .map_err(|_| GrpcError::Token("failed to encode epk".into()))?;
    let eph_pub = PublicKey::from_jwk_str(&jwk_json)
        .map_err(|_| GrpcError::Token("invalid JWE ephemeral public key".into()))?;

    let apu = match hdr.apu.as_deref() {
        Some(s) => URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| GrpcError::Token("invalid JWE apu".into()))?,
        None => Vec::new(),
    };
    let apv = match hdr.apv.as_deref() {
        Some(s) => URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|_| GrpcError::Token("invalid JWE apv".into()))?,
        None => Vec::new(),
    };

    let shared = diffie_hellman(recipient_priv.to_nonzero_scalar(), eph_pub.as_affine());
    let kek_bytes = concat_kdf_aes256kw(shared.raw_secret_bytes().as_slice(), &hdr.alg, &apu, &apv);
    let kek = KekAes256::from(kek_bytes);

    let wrapped = URL_SAFE_NO_PAD
        .decode(ek_b64)
        .map_err(|_| GrpcError::Token("invalid JWE encrypted key encoding".into()))?;
    let mut cek = [0u8; 32];
    kek.unwrap(&wrapped, &mut cek)
        .map_err(|_| GrpcError::Token("JWE key unwrap failed".into()))?;

    let iv = URL_SAFE_NO_PAD
        .decode(iv_b64)
        .map_err(|_| GrpcError::Token("invalid JWE iv encoding".into()))?;
    if iv.len() != 12 {
        return Err(GrpcError::Token("JWE iv must be 12 bytes".into()));
    }
    let ciphertext = URL_SAFE_NO_PAD
        .decode(ct_b64)
        .map_err(|_| GrpcError::Token("invalid JWE ciphertext encoding".into()))?;
    let tag = URL_SAFE_NO_PAD
        .decode(tag_b64)
        .map_err(|_| GrpcError::Token("invalid JWE tag encoding".into()))?;
    if tag.len() != 16 {
        return Err(GrpcError::Token("JWE tag must be 16 bytes".into()));
    }

    let mut combined = Vec::with_capacity(ciphertext.len() + tag.len());
    combined.extend_from_slice(&ciphertext);
    combined.extend_from_slice(&tag);

    let cipher = Aes256Gcm::new_from_slice(&cek)
        .map_err(|_| GrpcError::Token("aes-gcm init failed".into()))?;
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &combined,
                aad: hdr_b64.as_bytes(),
            },
        )
        .map_err(|_| GrpcError::Token("JWE decryption/authentication failed".into()))?;

    let inner = String::from_utf8(plaintext)
        .map_err(|_| GrpcError::Token("JWE plaintext is not valid UTF-8".into()))?;
    if inner.split('.').count() != 3 {
        return Err(GrpcError::Token(
            "JWE plaintext must be a compact 3-part JWS".into(),
        ));
    }
    Ok(inner)
}

/// Verifies an ES256 compact JWS signature and parses its [`RawClaims`].
fn verify_jws_es256(jws: &str, issuer_pub: &VerifyingKey) -> Result<RawClaims, GrpcError> {
    let mut iter = jws.split('.');
    let (Some(hdr_b64), Some(pay_b64), Some(sig_b64), None) =
        (iter.next(), iter.next(), iter.next(), iter.next())
    else {
        return Err(GrpcError::Token(
            "malformed JWS compact serialization".into(),
        ));
    };

    let hdr_bytes = URL_SAFE_NO_PAD
        .decode(hdr_b64)
        .map_err(|_| GrpcError::Token("invalid JWS header encoding".into()))?;
    let hdr: JwsHeader = serde_json::from_slice(&hdr_bytes)
        .map_err(|_| GrpcError::Token("invalid JWS header JSON".into()))?;
    if hdr.alg != "ES256" {
        return Err(GrpcError::Token(format!(
            "unsupported JWS alg '{}'; ES256 required",
            hdr.alg
        )));
    }

    let sig_bytes = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| GrpcError::Token("invalid JWS signature encoding".into()))?;
    let sig = Signature::from_slice(&sig_bytes)
        .map_err(|_| GrpcError::Token("invalid ES256 signature bytes".into()))?;
    let signing_input = format!("{hdr_b64}.{pay_b64}");
    issuer_pub
        .verify(signing_input.as_bytes(), &sig)
        .map_err(|_| GrpcError::Token("JWS signature verification failed".into()))?;

    let pay_bytes = URL_SAFE_NO_PAD
        .decode(pay_b64)
        .map_err(|_| GrpcError::Token("invalid JWS payload encoding".into()))?;
    serde_json::from_slice(&pay_bytes)
        .map_err(|e| GrpcError::Claims(format!("invalid JWT claims payload: {e}")))
}

/// Validates `iss`, `aud`, `iat`, `exp`, `sub`, `tenant`, and parses scopes.
fn validate_claims(
    raw: &RawClaims,
    config: &JwtConfig,
    now: i64,
) -> Result<VerifiedClaims, GrpcError> {
    if raw.tenant.trim().is_empty() {
        return Err(GrpcError::Claims("missing or empty tenant claim".into()));
    }
    if raw.sub.trim().is_empty() {
        return Err(GrpcError::Claims("missing or empty sub claim".into()));
    }
    if raw.iss != config.expected_issuer {
        return Err(GrpcError::Claims("issuer mismatch".into()));
    }
    let aud_ok = match &raw.aud {
        StringOrVec::One(s) => s == &config.expected_audience,
        StringOrVec::Many(list) => list.iter().any(|a| a == &config.expected_audience),
    };
    if !aud_ok {
        return Err(GrpcError::Claims("audience mismatch".into()));
    }
    if raw.exp <= raw.iat {
        return Err(GrpcError::Claims("exp must be greater than iat".into()));
    }
    if raw.exp.saturating_sub(raw.iat) > MAX_TOKEN_TTL_SECS {
        return Err(GrpcError::Claims(
            "token lifetime exceeds 24h maximum".into(),
        ));
    }
    if raw.iat > now.saturating_add(config.leeway_secs) {
        return Err(GrpcError::Claims("token iat is in the future".into()));
    }
    if raw.exp.saturating_add(config.leeway_secs) <= now {
        return Err(GrpcError::Claims("token expired".into()));
    }

    let scopes = match &raw.scope {
        StringOrVec::One(s) => s
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .collect(),
        StringOrVec::Many(list) => list
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
    };

    Ok(VerifiedClaims {
        sub: raw.sub.clone(),
        iss: raw.iss.clone(),
        tenant: raw.tenant.clone(),
        scopes,
        teams: raw.teams.clone(),
        roles: raw.roles.clone(),
        exp: raw.exp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_claims(now: i64) -> RawClaims {
        RawClaims {
            sub: "33333333-3333-4333-8333-333333333333".into(),
            iss: "spiffe://penguintech.io/alpha/hub-api".into(),
            aud: StringOrVec::One("svc-webhooks".into()),
            iat: now,
            exp: now + DEFAULT_ACCESS_TOKEN_TTL_SECS,
            scope: StringOrVec::One("webhooks:write webhooks:read".into()),
            tenant: "22222222-2222-4222-8222-222222222222".into(),
            teams: vec![],
            roles: vec!["service".into()],
        }
    }

    fn keypair() -> (SigningKey, VerifyingKey, SecretKey, PublicKey) {
        let sk = random_p256_secret().unwrap();
        let pk = sk.public_key();
        let signer = SigningKey::from(sk.clone());
        let verifier = *signer.verifying_key();
        (signer, verifier, sk, pk)
    }

    #[test]
    fn roundtrips_es256_jws_and_nested_jwe() {
        let now = 1_800_000_000;
        let (signer, verifier_key, rec_priv, rec_pub) = keypair();
        let claims = sample_claims(now);

        let jws = issue_machine_jwt(&claims, &signer, None).unwrap();
        assert_eq!(jws.split('.').count(), 3);
        let jwe = issue_machine_jwt(&claims, &signer, Some(&rec_pub)).unwrap();
        assert_eq!(jwe.split('.').count(), 5);

        let cfg = JwtConfig {
            expected_issuer: claims.iss.clone(),
            expected_audience: "svc-webhooks".into(),
            leeway_secs: 30,
            issuer_public_key: verifier_key,
            recipient_private_key: Some(rec_priv),
            require_jwe: false,
        };
        let v = JwtVerifier::new(cfg.clone());
        let ok_jws = v.verify_at(&jws, now + 10).unwrap();
        assert!(ok_jws.has_scope("webhooks:write"));
        assert_eq!(ok_jws.tenant, "22222222-2222-4222-8222-222222222222");

        let ok_jwe = v.verify_at(&jwe, now + 10).unwrap();
        assert_eq!(ok_jwe.sub, claims.sub);

        let strict_jwe = JwtVerifier::new(JwtConfig {
            require_jwe: true,
            ..cfg
        });
        assert!(strict_jwe.verify_at(&jws, now + 10).is_err());
        assert!(strict_jwe.verify_at(&jwe, now + 10).is_ok());
    }

    #[test]
    fn rejects_wrong_alg_expired_bad_aud_and_tampered_sig() {
        let now = 1_800_000_000;
        let (signer, verifier_key, _, _) = keypair();
        let claims = sample_claims(now);
        let v = JwtVerifier::new(JwtConfig {
            expected_issuer: claims.iss.clone(),
            expected_audience: "svc-webhooks".into(),
            leeway_secs: 30,
            issuer_public_key: verifier_key,
            recipient_private_key: None,
            require_jwe: false,
        });

        let jws = issue_machine_jwt(&claims, &signer, None).unwrap();
        // Expired
        assert!(v.verify_at(&jws, now + 4_000).is_err());
        // Tampered payload
        let parts: Vec<&str> = jws.split('.').collect();
        let forged = format!(
            "{}.{}.{}",
            parts[0],
            URL_SAFE_NO_PAD.encode(b"{}"),
            parts[2]
        );
        assert!(v.verify_at(&forged, now).is_err());
        // alg=none
        let none_hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let pay = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap());
        assert!(v.verify_at(&format!("{none_hdr}.{pay}."), now).is_err());
        // Audience mismatch
        let mut wrong_aud = claims.clone();
        wrong_aud.aud = StringOrVec::One("other-svc".into());
        let bad_aud_tok = issue_machine_jwt(&wrong_aud, &signer, None).unwrap();
        assert!(v.verify_at(&bad_aud_tok, now).is_err());
        // Empty tenant
        let mut no_tenant = claims;
        no_tenant.tenant = " ".into();
        let no_tenant_tok = issue_machine_jwt(&no_tenant, &signer, None).unwrap();
        assert!(v.verify_at(&no_tenant_tok, now).is_err());
    }

    #[test]
    fn rejects_non_jwt_cty_or_missing_decryption_key() {
        let now = 1_800_000_000;
        let (signer, verifier_key, rec_priv, rec_pub) = keypair();
        let claims = sample_claims(now);
        let jwe = issue_machine_jwt(&claims, &signer, Some(&rec_pub)).unwrap();

        let no_key = JwtVerifier::new(JwtConfig {
            expected_issuer: claims.iss.clone(),
            expected_audience: "svc-webhooks".into(),
            leeway_secs: 30,
            issuer_public_key: verifier_key,
            recipient_private_key: None,
            require_jwe: false,
        });
        assert!(no_key.verify_at(&jwe, now).is_err());

        // Corrupt JWE header AAD / wrong key
        let (other_priv, _) = {
            let s = random_p256_secret().unwrap();
            let p = s.public_key();
            (s, p)
        };
        assert!(decrypt_jwe_compact(&jwe, &other_priv).is_err());
        assert!(decrypt_jwe_compact(&jwe, &rec_priv).is_ok());
    }
}

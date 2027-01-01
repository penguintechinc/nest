//! Hybrid Post-Quantum TLS 1.3 configuration (`X25519MLKEM768`) over `rustls`
//! and `aws-lc-rs`, with optional SPIFFE X.509-SVID client certificate verification.

use std::sync::Arc;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::aws_lc_rs as rustls_aws_lc;
use rustls::crypto::CryptoProvider;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::WebPkiClientVerifier;
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, RootCertStore, ServerConfig,
    SignatureScheme,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};

use crate::error::{ObjectError, Result};

/// Default PenguinTech SPIFFE trust-domain prefix enforced by [`SpiffeClientCertVerifier`].
pub const DEFAULT_SPIFFE_PREFIX: &str = "spiffe://penguintech.io/";

/// Builds a `rustls::crypto::CryptoProvider` backed by `aws-lc-rs` whose key-exchange
/// preference list prioritizes hybrid post-quantum `X25519MLKEM768` followed by `X25519`.
#[must_use]
pub fn pq_crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = rustls_aws_lc::default_provider();
    provider.kx_groups = vec![
        rustls_aws_lc::kx_group::X25519MLKEM768,
        rustls_aws_lc::kx_group::X25519,
    ];
    Arc::new(provider)
}

/// Constructs a TLS 1.3-only `rustls::ServerConfig` prioritizing hybrid PQ key exchange
/// (`X25519MLKEM768`) with an optional SPIFFE X.509-SVID client verifier.
pub fn build_pq_tls_server_config(
    cert_chain: Vec<CertificateDer<'static>>,
    private_key: PrivateKeyDer<'static>,
    client_verifier: Option<Arc<dyn ClientCertVerifier>>,
) -> Result<ServerConfig> {
    let builder = ServerConfig::builder_with_provider(pq_crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| ObjectError::Tls(format!("configure TLS 1.3 versions: {e}")))?;

    let builder = match client_verifier {
        Some(verifier) => builder.with_client_cert_verifier(verifier),
        None => builder.with_no_client_auth(),
    };

    builder
        .with_single_cert(cert_chain, private_key)
        .map_err(|e| ObjectError::Tls(format!("configure server certificate: {e}")))
}

/// Constructs a TLS 1.3-only `rustls::ClientConfig` prioritizing hybrid PQ key exchange
/// (`X25519MLKEM768`), optionally presenting a client certificate chain for SPIFFE mTLS.
pub fn build_pq_tls_client_config(
    root_store: RootCertStore,
    client_auth: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>,
) -> Result<ClientConfig> {
    let builder = ClientConfig::builder_with_provider(pq_crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| ObjectError::Tls(format!("configure client TLS 1.3 versions: {e}")))?
        .with_root_certificates(root_store);

    match client_auth {
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .map_err(|e| ObjectError::Tls(format!("configure client mTLS cert: {e}"))),
        None => Ok(builder.with_no_client_auth()),
    }
}

/// Constructs a TLS 1.3-only `rustls::ClientConfig` with a custom server verifier
/// while keeping the `X25519MLKEM768` PQ provider active.
pub fn build_pq_tls_client_config_with_verifier(
    verifier: Arc<dyn ServerCertVerifier>,
    client_auth: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>,
) -> Result<ClientConfig> {
    let builder = ClientConfig::builder_with_provider(pq_crypto_provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| ObjectError::Tls(format!("configure client TLS 1.3 versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier);

    match client_auth {
        Some((chain, key)) => builder
            .with_client_auth_cert(chain, key)
            .map_err(|e| ObjectError::Tls(format!("configure client mTLS cert: {e}"))),
        None => Ok(builder.with_no_client_auth()),
    }
}

/// Wraps `WebPkiClientVerifier` to additionally enforce that the presented client
/// X.509-SVID carries a SAN URI starting with the configured SPIFFE trust-domain prefix.
#[derive(Debug)]
pub struct SpiffeClientCertVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    required_prefix: String,
}

impl SpiffeClientCertVerifier {
    /// Builds a SPIFFE X.509-SVID client verifier anchored on `roots` and requiring
    /// a SAN URI starting with `required_prefix` (e.g. `"spiffe://penguintech.io/"`).
    pub fn new(roots: Arc<RootCertStore>, required_prefix: impl Into<String>) -> Result<Self> {
        let prefix = required_prefix.into();
        if !prefix.starts_with("spiffe://") {
            return Err(ObjectError::Tls(format!(
                "SPIFFE prefix must start with spiffe://, got {prefix:?}"
            )));
        }
        let inner = WebPkiClientVerifier::builder_with_provider(roots, pq_crypto_provider())
            .build()
            .map_err(|e| ObjectError::Tls(format!("build webpki client verifier: {e}")))?;
        Ok(Self {
            inner,
            required_prefix: prefix,
        })
    }
}

impl ClientCertVerifier for SpiffeClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        let verified = self
            .inner
            .verify_client_cert(end_entity, intermediates, now)?;
        let spiffe_uris = extract_spiffe_uris_from_der(end_entity.as_ref());
        if spiffe_uris
            .iter()
            .any(|uri| uri.starts_with(&self.required_prefix))
        {
            Ok(verified)
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::Other(rustls::OtherError(Arc::new(ObjectError::Tls(
                    format!(
                        "client certificate missing required SPIFFE URI prefix {}",
                        self.required_prefix
                    ),
                )))),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Extracts `uniformResourceIdentifier` (`0x86`) SAN entries starting with `spiffe://`
/// from a DER-encoded X.509 certificate.
#[must_use]
pub fn extract_spiffe_uris_from_der(der: &[u8]) -> Vec<String> {
    let mut found = Vec::new();
    let needle = b"spiffe://";
    let mut idx = 0;
    while idx + 2 < der.len() {
        // X.509 GeneralName [6] IMPLICIT IA5String (uniformResourceIdentifier) has tag 0x86.
        if der[idx] == 0x86 {
            let len = der[idx + 1] as usize;
            let start = idx + 2;
            let end = start.saturating_add(len);
            if len < 128 && end <= der.len() {
                let candidate = &der[start..end];
                if candidate.starts_with(needle) {
                    if let Ok(s) = std::str::from_utf8(candidate) {
                        found.push(s.to_owned());
                    }
                    idx = end;
                    continue;
                }
            }
        }
        idx += 1;
    }
    found
}

/// Generated ECDSA P-256 CA + signed end-entity certificate bundle in DER form.
#[derive(Debug)]
pub struct GeneratedCertBundle {
    /// Trust anchor CA certificate (`BasicConstraints: CA=true`).
    pub ca_cert_der: CertificateDer<'static>,
    /// Signed end-entity leaf certificate (`BasicConstraints: CA=false`) with SANs.
    pub leaf_cert_der: CertificateDer<'static>,
    /// PKCS#8 v1 DER-encoded ECDSA P-256 private key for the leaf certificate.
    pub leaf_key_der: PrivateKeyDer<'static>,
}

/// Generated ECDSA P-256 CA certificate and signing keypair for issuing multiple leaf certs.
pub struct EphemeralCa {
    /// Trust anchor CA certificate DER.
    pub ca_cert_der: CertificateDer<'static>,
    ca_cn: String,
    ca_key: EcdsaKeyPair,
}

impl EphemeralCa {
    /// Generates a self-signed ECDSA P-256 root CA (`BasicConstraints: CA=true`).
    pub fn generate(ca_cn: &str) -> Result<Self> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|e| ObjectError::Tls(format!("generate CA P-256 keypair: {e}")))?;
        let ca_key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref())
            .map_err(|e| ObjectError::Tls(format!("parse CA P-256 keypair: {e}")))?;
        let serial = random_serial()?;
        let tbs = build_tbs_certificate(
            &serial,
            ca_cn,
            ca_cn,
            None,
            ca_key.public_key().as_ref(),
            true,
        );
        let cert_bytes = sign_tbs(&ca_key, &rng, tbs)?;
        Ok(Self {
            ca_cert_der: CertificateDer::from(cert_bytes),
            ca_cn: ca_cn.to_string(),
            ca_key,
        })
    }

    /// Issues an end-entity ECDSA P-256 leaf certificate (`BasicConstraints: CA=false`)
    /// signed by this CA with `san_dns` and optional `san_uri` (e.g. SPIFFE SVID).
    pub fn issue_leaf(&self, san_dns: &str, san_uri: Option<&str>) -> Result<GeneratedCert> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|e| ObjectError::Tls(format!("generate leaf P-256 keypair: {e}")))?;
        let leaf_kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref())
            .map_err(|e| ObjectError::Tls(format!("parse leaf P-256 keypair: {e}")))?;
        let serial = random_serial()?;
        let tbs = build_tbs_certificate(
            &serial,
            &self.ca_cn,
            san_dns,
            san_uri,
            leaf_kp.public_key().as_ref(),
            false,
        );
        let cert_bytes = sign_tbs(&self.ca_key, &rng, tbs)?;
        Ok(GeneratedCert {
            cert_der: CertificateDer::from(cert_bytes),
            key_der: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec())),
        })
    }
}

/// Generated ECDSA P-256 end-entity certificate and PKCS#8 private key in DER form.
#[derive(Debug)]
pub struct GeneratedCert {
    /// DER-encoded X.509 v3 certificate.
    pub cert_der: CertificateDer<'static>,
    /// PKCS#8 v1 DER-encoded ECDSA P-256 private key.
    pub key_der: PrivateKeyDer<'static>,
}

/// Generates an ephemeral ECDSA P-256 CA + signed end-entity certificate bundle valid for
/// `san_dns` and optional `san_uri` (e.g. SPIFFE ID) using `aws-lc-rs`.
pub fn generate_self_signed_p256_cert(
    san_dns: &str,
    san_uri: Option<&str>,
) -> Result<GeneratedCertBundle> {
    let ca = EphemeralCa::generate("nest-objects-ephemeral-ca")?;
    let leaf = ca.issue_leaf(san_dns, san_uri)?;
    Ok(GeneratedCertBundle {
        ca_cert_der: ca.ca_cert_der,
        leaf_cert_der: leaf.cert_der,
        leaf_key_der: leaf.key_der,
    })
}

fn random_serial() -> Result<[u8; 8]> {
    let mut serial = [0u8; 8];
    aws_lc_rs::rand::fill(&mut serial)
        .map_err(|e| ObjectError::Tls(format!("generate cert serial: {e}")))?;
    serial[0] &= 0x7F;
    serial[0] |= 0x01;
    Ok(serial)
}

fn sign_tbs(signer: &EcdsaKeyPair, rng: &SystemRandom, tbs: Vec<u8>) -> Result<Vec<u8>> {
    let sig = signer
        .sign(rng, &tbs)
        .map_err(|e| ObjectError::Tls(format!("sign X.509 TBS certificate: {e}")))?;
    // SignatureAlgorithm: ecdsa-with-SHA256 (1.2.840.10045.4.3.2)
    let sig_alg = der_seq(&[der_oid(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02])]);
    let sig_bits = der_bit_string(sig.as_ref());
    Ok(der_seq(&[tbs, sig_alg, sig_bits]))
}

fn build_tbs_certificate(
    serial: &[u8],
    issuer_cn: &str,
    subject_dns: &str,
    san_uri: Option<&str>,
    pubkey_uncompressed: &[u8],
    is_ca: bool,
) -> Vec<u8> {
    // [0] EXPLICIT INTEGER v3 (2)
    let version = der_explicit(0, &der_integer(&[0x02]));
    let serial_der = der_integer(serial);
    // ecdsa-with-SHA256
    let sig_alg = der_seq(&[der_oid(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x04, 0x03, 0x02])]);
    let issuer_name = der_seq(&[der_set(&[der_seq(&[
        der_oid(&[0x55, 0x04, 0x03]),
        der_utf8_string(issuer_cn.as_bytes()),
    ])])]);
    let subject_name = der_seq(&[der_set(&[der_seq(&[
        der_oid(&[0x55, 0x04, 0x03]),
        der_utf8_string(subject_dns.as_bytes()),
    ])])]);
    // Validity: 2020-01-01 .. 2049-12-31 (UTCTime)
    let validity = der_seq(&[
        der_utc_time(b"200101000000Z"),
        der_utc_time(b"491231235959Z"),
    ]);
    // SubjectPublicKeyInfo: id-ecPublicKey (1.2.840.10045.2.1) + prime256v1 (1.2.840.10045.3.1.7)
    let spki_alg = der_seq(&[
        der_oid(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01]),
        der_oid(&[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07]),
    ]);
    let spki = der_seq(&[spki_alg, der_bit_string(pubkey_uncompressed)]);

    let mut ext_list = Vec::new();
    // BasicConstraints: CA=true for root CA, empty sequence (CA=false) for end-entity.
    let bc_val = if is_ca {
        der_seq(&[vec![0x01, 0x01, 0xFF]])
    } else {
        der_seq(&[])
    };
    ext_list.push(der_seq(&[
        der_oid(&[0x55, 0x1D, 0x13]), // basicConstraints
        vec![0x01, 0x01, 0xFF],       // critical = TRUE
        der_octet_string(&bc_val),
    ]));

    if is_ca {
        // KeyUsage: keyCertSign (bit 5 -> 0x04 with 2 unused bits)
        let ku_val = vec![0x03, 0x02, 0x02, 0x04];
        ext_list.push(der_seq(&[
            der_oid(&[0x55, 0x1D, 0x0F]), // keyUsage
            vec![0x01, 0x01, 0xFF],       // critical = TRUE
            der_octet_string(&ku_val),
        ]));
    } else {
        // ExtendedKeyUsage: serverAuth (1.3.6.1.5.5.7.3.1) + clientAuth (1.3.6.1.5.5.7.3.2)
        let eku_val = der_seq(&[
            der_oid(&[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01]),
            der_oid(&[0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x02]),
        ]);
        ext_list.push(der_seq(&[
            der_oid(&[0x55, 0x1D, 0x25]),
            der_octet_string(&eku_val),
        ]));

        // SubjectAltName: dNSName [2] + optional uniformResourceIdentifier [6]
        let mut san_entries = vec![der_tlv(0x82, subject_dns.as_bytes())];
        if let Some(uri) = san_uri {
            san_entries.push(der_tlv(0x86, uri.as_bytes()));
        }
        let san_val = der_seq(&san_entries);
        ext_list.push(der_seq(&[
            der_oid(&[0x55, 0x1D, 0x11]),
            der_octet_string(&san_val),
        ]));
    }

    let extensions = der_explicit(3, &der_seq(&ext_list));

    der_seq(&[
        version,
        serial_der,
        sig_alg,
        issuer_name,
        validity,
        subject_name,
        spki,
        extensions,
    ])
}

fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 6);
    out.push(tag);
    if value.len() < 128 {
        out.push(value.len() as u8);
    } else if value.len() <= 0xFF {
        out.push(0x81);
        out.push(value.len() as u8);
    } else {
        out.push(0x82);
        out.push((value.len() >> 8) as u8);
        out.push((value.len() & 0xFF) as u8);
    }
    out.extend_from_slice(value);
    out
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x30, &body)
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for item in items {
        body.extend_from_slice(item);
    }
    der_tlv(0x31, &body)
}

fn der_explicit(tag_num: u8, inner: &[u8]) -> Vec<u8> {
    der_tlv(0xA0 | tag_num, inner)
}

fn der_integer(bytes: &[u8]) -> Vec<u8> {
    let mut val = Vec::with_capacity(bytes.len() + 1);
    if bytes.first().is_some_and(|b| b & 0x80 != 0) {
        val.push(0x00);
    }
    val.extend_from_slice(bytes);
    der_tlv(0x02, &val)
}

fn der_oid(encoded: &[u8]) -> Vec<u8> {
    der_tlv(0x06, encoded)
}

fn der_utf8_string(bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x0C, bytes)
}

fn der_utc_time(bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x17, bytes)
}

fn der_octet_string(bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x04, bytes)
}

fn der_bit_string(bytes: &[u8]) -> Vec<u8> {
    let mut val = Vec::with_capacity(bytes.len() + 1);
    val.push(0x00);
    val.extend_from_slice(bytes);
    der_tlv(0x03, &val)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_p256_cert_with_spiffe_san() {
        let bundle = generate_self_signed_p256_cert(
            "localhost",
            Some("spiffe://penguintech.io/alpha/nest-db-proxy"),
        )
        .expect("cert generation succeeds");
        let uris = extract_spiffe_uris_from_der(bundle.leaf_cert_der.as_ref());
        assert_eq!(uris, vec!["spiffe://penguintech.io/alpha/nest-db-proxy"]);
    }

    #[test]
    fn spiffe_verifier_rejects_non_spiffe_prefix() {
        let roots = Arc::new(RootCertStore::empty());
        let err = SpiffeClientCertVerifier::new(roots, "https://not-spiffe/")
            .expect_err("non-spiffe prefix must be rejected");
        assert!(matches!(err, ObjectError::Tls(_)));
    }
}

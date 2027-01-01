//! ECC P-256 TLS/mTLS configuration and SPIFFE X.509-SVID identity extraction
//! for Tonic gRPC servers and clients. Rejects non-P-256 leaf certificates so
//! RSA or weak curves fail closed at startup rather than at handshake time.

use std::fs;

use tonic::transport::{Certificate, ClientTlsConfig, Identity, ServerTlsConfig};
use x509_parser::oid_registry::{OID_EC_P256, OID_KEY_TYPE_EC_PUBLIC_KEY};
use x509_parser::parse_x509_certificate;
use x509_parser::pem::parse_x509_pem;
use x509_parser::prelude::{GeneralName, ParsedExtension};

use crate::error::GrpcError;

/// Env var holding the PEM server/client certificate chain path.
pub const TLS_CERT_ENV: &str = "NEST_GRPC_TLS_CERT";
/// Env var holding the PEM PKCS#8 EC P-256 private key path.
pub const TLS_KEY_ENV: &str = "NEST_GRPC_TLS_KEY";
/// Env var holding the PEM CA bundle path used to verify peer certificates.
pub const TLS_CLIENT_CA_ENV: &str = "NEST_GRPC_TLS_CLIENT_CA";
/// Optional env var holding the expected SPIFFE trust domain (e.g. `penguintech.io`).
pub const SPIFFE_TRUST_DOMAIN_ENV: &str = "NEST_SPIFFE_TRUST_DOMAIN";
/// Default SPIFFE trust domain for PenguinTech services.
pub const DEFAULT_SPIFFE_TRUST_DOMAIN: &str = "penguintech.io";

/// Filesystem paths for mTLS certificate chain, private key, and peer CA bundle.
#[derive(Debug, Clone)]
pub struct TlsPaths {
    pub cert_path: String,
    pub key_path: String,
    pub ca_path: String,
}

impl TlsPaths {
    /// Reads certificate, key, and CA paths from standard `NEST_GRPC_TLS_*` env vars.
    pub fn from_env() -> Result<Self, GrpcError> {
        let cert_path = required_env(TLS_CERT_ENV)?;
        let key_path = required_env(TLS_KEY_ENV)?;
        let ca_path = required_env(TLS_CLIENT_CA_ENV)?;
        Ok(Self {
            cert_path,
            key_path,
            ca_path,
        })
    }
}

/// Reads a required non-empty environment variable.
fn required_env(name: &str) -> Result<String, GrpcError> {
    match std::env::var(name) {
        Ok(val) if !val.trim().is_empty() => Ok(val),
        _ => Err(GrpcError::Config(format!(
            "required env var {name} is unset or empty"
        ))),
    }
}

/// Reads a UTF-8 file from disk, surfacing path context on I/O errors.
fn read_pem(path: &str) -> Result<Vec<u8>, GrpcError> {
    fs::read(path).map_err(|source| GrpcError::Io {
        path: path.to_string(),
        source,
    })
}

/// Ensures the first PEM certificate in `cert_pem` uses an ECC P-256 public key.
/// Returns the DER bytes of the leaf certificate for optional further checks.
pub fn validate_p256_cert_pem(cert_pem: &[u8]) -> Result<Vec<u8>, GrpcError> {
    let (_, pem) = parse_x509_pem(cert_pem)
        .map_err(|e| GrpcError::Tls(format!("invalid PEM certificate: {e}")))?;
    let (_, cert) = parse_x509_certificate(&pem.contents)
        .map_err(|e| GrpcError::Tls(format!("invalid X.509 certificate: {e}")))?;

    let spki = cert.public_key();
    if spki.algorithm.algorithm != OID_KEY_TYPE_EC_PUBLIC_KEY {
        return Err(GrpcError::Tls(format!(
            "certificate public key must be EC P-256, got OID {}",
            spki.algorithm.algorithm
        )));
    }
    let curve_oid = spki
        .algorithm
        .parameters
        .as_ref()
        .and_then(|p| p.as_oid().ok())
        .ok_or_else(|| GrpcError::Tls("EC certificate missing named curve parameter".into()))?;
    if curve_oid != OID_EC_P256 {
        return Err(GrpcError::Tls(format!(
            "EC curve must be P-256 (prime256v1), got OID {curve_oid}"
        )));
    }
    Ok(pem.contents)
}

/// Installs `ring` as the process-default `rustls` crypto provider. Both `ring`
/// and `aws-lc-rs` appear in the workspace dependency graph, so `rustls` 0.23
/// panics without an explicit choice. Safe to call repeatedly.
pub fn ensure_crypto_provider() {
    #[allow(deprecated)]
    // `ring` is pinned on tonic/rustls in this workspace (no aws-lc-sys build).
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Builds a Tonic [`ServerTlsConfig`] requiring mTLS and ECC P-256 leaf certs.
pub fn server_tls_from_pem(
    cert_pem: &[u8],
    key_pem: &[u8],
    client_ca_pem: &[u8],
) -> Result<ServerTlsConfig, GrpcError> {
    ensure_crypto_provider();
    validate_p256_cert_pem(cert_pem)?;
    let _ = parse_x509_pem(client_ca_pem)
        .map_err(|e| GrpcError::Tls(format!("invalid client CA PEM: {e}")))?;
    let identity = Identity::from_pem(cert_pem, key_pem);
    let client_ca = Certificate::from_pem(client_ca_pem);
    Ok(ServerTlsConfig::new()
        .identity(identity)
        .client_ca_root(client_ca))
}

/// Loads ECC P-256 mTLS [`ServerTlsConfig`] from `NEST_GRPC_TLS_*` env vars.
pub fn load_server_tls_from_env() -> Result<ServerTlsConfig, GrpcError> {
    let paths = TlsPaths::from_env()?;
    let cert = read_pem(&paths.cert_path)?;
    let key = read_pem(&paths.key_path)?;
    let ca = read_pem(&paths.ca_path)?;
    server_tls_from_pem(&cert, &key, &ca)
}

/// Builds a Tonic [`ClientTlsConfig`] with mTLS identity and trusted CA bundle.
pub fn client_tls_from_pem(
    cert_pem: &[u8],
    key_pem: &[u8],
    ca_pem: &[u8],
    domain_name: &str,
) -> Result<ClientTlsConfig, GrpcError> {
    ensure_crypto_provider();
    validate_p256_cert_pem(cert_pem)?;
    let _ = parse_x509_pem(ca_pem)
        .map_err(|e| GrpcError::Tls(format!("invalid server CA PEM: {e}")))?;
    Ok(ClientTlsConfig::new()
        .domain_name(domain_name.to_string())
        .ca_certificate(Certificate::from_pem(ca_pem))
        .identity(Identity::from_pem(cert_pem, key_pem)))
}

/// Loads ECC P-256 mTLS [`ClientTlsConfig`] from `NEST_GRPC_TLS_*` env vars.
pub fn load_client_tls_from_env(domain_name: &str) -> Result<ClientTlsConfig, GrpcError> {
    let paths = TlsPaths::from_env()?;
    let cert = read_pem(&paths.cert_path)?;
    let key = read_pem(&paths.key_path)?;
    let ca = read_pem(&paths.ca_path)?;
    client_tls_from_pem(&cert, &key, &ca, domain_name)
}

/// Extracts and validates a `spiffe://<trust_domain>/...` URI SAN from a DER
/// X.509 certificate. Rejects certs with missing, multiple, or mismatched
/// SPIFFE IDs so peer workload identity is unambiguous.
pub fn extract_spiffe_id(
    cert_der: &[u8],
    expected_trust_domain: &str,
) -> Result<String, GrpcError> {
    let (_, cert) = parse_x509_certificate(cert_der)
        .map_err(|e| GrpcError::Spiffe(format!("failed to parse peer certificate: {e}")))?;
    let expected_prefix = format!("spiffe://{expected_trust_domain}/");
    let mut found: Option<String> = None;

    for ext in cert.extensions() {
        if let ParsedExtension::SubjectAlternativeName(san) = ext.parsed_extension() {
            for name in &san.general_names {
                if let GeneralName::URI(uri) = name {
                    if uri.starts_with("spiffe://") {
                        if !uri.starts_with(&expected_prefix) {
                            return Err(GrpcError::Spiffe(format!(
                                "unexpected SPIFFE trust domain in {uri}"
                            )));
                        }
                        if found.is_some() {
                            return Err(GrpcError::Spiffe(
                                "peer certificate contains multiple SPIFFE URI SANs".into(),
                            ));
                        }
                        found = Some((*uri).to_string());
                    }
                }
            }
        }
    }

    found.ok_or_else(|| GrpcError::Spiffe("peer certificate missing SPIFFE URI SAN".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};

    fn gen_p256_cert(spiffe: Option<&str>) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        if let Some(uri) = spiffe {
            params.subject_alt_names.push(rcgen::SanType::URI(
                uri.to_string().try_into().expect("valid uri"),
            ));
        }
        let kp = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.self_signed(&kp).unwrap();
        (
            cert.pem().into_bytes(),
            kp.serialize_pem().into_bytes(),
            cert.der().to_vec(),
        )
    }

    #[test]
    fn accepts_p256_cert_and_builds_tls_configs() {
        let (cert, key, _) = gen_p256_cert(Some("spiffe://penguintech.io/alpha/svc-webhooks"));
        assert!(server_tls_from_pem(&cert, &key, &cert).is_ok());
        assert!(client_tls_from_pem(&cert, &key, &cert, "localhost").is_ok());
    }

    #[test]
    fn rejects_non_p256_cert() {
        let params = CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        let kp = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384).unwrap();
        let cert = params.self_signed(&kp).unwrap();
        let err = validate_p256_cert_pem(cert.pem().as_bytes()).unwrap_err();
        assert!(err.to_string().contains("P-256"), "unexpected error: {err}");
    }

    #[test]
    fn extracts_and_validates_spiffe_id() {
        let (_, _, der) = gen_p256_cert(Some("spiffe://penguintech.io/prod/hub-api"));
        let id = extract_spiffe_id(&der, "penguintech.io").unwrap();
        assert_eq!(id, "spiffe://penguintech.io/prod/hub-api");

        let err = extract_spiffe_id(&der, "other.example").unwrap_err();
        assert!(err.to_string().contains("trust domain"));

        let (_, _, no_spiffe) = gen_p256_cert(None);
        assert!(extract_spiffe_id(&no_spiffe, "penguintech.io").is_err());
    }

    #[test]
    fn rejects_invalid_pem_inputs() {
        assert!(validate_p256_cert_pem(b"not-a-pem").is_err());
        let (cert, key, _) = gen_p256_cert(None);
        assert!(server_tls_from_pem(&cert, &key, b"bad-ca").is_err());
        assert!(client_tls_from_pem(&cert, &key, b"bad-ca", "localhost").is_err());
    }
}

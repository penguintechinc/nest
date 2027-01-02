//! Passwordless OIDC JWT / STS token / SPIFFE X.509-SVID to hot-rotated
//! SCRAM-SHA-256 credential exchange (`IamCredentialExchanger`).
//! Validates tenant isolation and OIDC scopes first, computes RFC 5802/7677
//! SCRAM-SHA-256 proofs via `aws-lc-rs`, and drains old-generation idle sockets
//! seamlessly whenever SkausWatch/Vault rotates the upstream role secret.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use aws_lc_rs::{digest, hmac, pbkdf2};
use base64::engine::general_purpose::STANDARD as B64_STD;
use base64::Engine as _;
use parking_lot::Mutex;
use subtle::ConstantTimeEq as _;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::authz_cache::parse_canonical_uuid;
use crate::error::{ParityError, Result};
use crate::sts::StsServiceImpl;

/// Upstream database role credential stored in SkausWatch IceBox or Vault.
#[derive(Clone)]
pub struct UpstreamSecret {
    /// Monotonic rotation generation number incremented on every secret rotation.
    pub generation: u64,
    /// Upstream database username (`r_<res_uuid>`).
    pub username: String,
    /// Upstream database SCRAM-SHA-256 password zeroized on drop.
    pub password: Zeroizing<String>,
    /// SCRAM salt bytes used for PBKDF2 key derivation.
    pub salt: Vec<u8>,
    /// PBKDF2-HMAC-SHA256 iteration count (RFC 7677 recommends >= 4096).
    pub iterations: u32,
}

/// Client authentication credential presented over PQ-TLS 1.3 or mTLS.
#[derive(Debug, Clone)]
pub enum ClientAuthCredential {
    /// Raw OIDC JWT presented over TLS (`@iam` / `options=-c nest.auth=oidc`).
    OidcJwt {
        /// Compact JWT string.
        jwt: String,
        /// Expected target tenant UUID from route binding.
        expected_tenant_uuid: String,
    },
    /// Short-lived `StsService` session token (`nsts_v1_...`).
    StsToken {
        /// Signed STS session token.
        token: String,
        /// Expected target tenant UUID from route binding.
        expected_tenant_uuid: String,
    },
    /// Zero-password mTLS SPIFFE X.509-SVID URI mapped to a tenant grant.
    SpiffeSvid {
        /// Peer SPIFFE URI (`spiffe://penguintech.io/<env>/<svc>`).
        spiffe_id: String,
        /// Bound canonical tenant UUID from the route grant table.
        tenant_uuid: String,
        /// Bound OIDC scopes granted to this SPIFFE identity.
        granted_scopes: Vec<String>,
    },
}

/// Verified client identity produced before touching any upstream DB secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedClientAuth {
    /// Canonical tenant UUID verified from the token/SVID.
    pub tenant_uuid: String,
    /// Authenticated caller subject or SPIFFE URI.
    pub subject: String,
    /// Validated OIDC scopes.
    pub scopes: Vec<String>,
}

/// Computed RFC 5802 / RFC 7677 SCRAM-SHA-256 client authentication proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScramProof {
    /// Base64-encoded `ClientProof` (`ClientKey XOR ClientSignature`).
    pub client_proof_b64: String,
    /// Base64-encoded `ServerSignature` used to mutually authenticate the backend.
    pub expected_server_sig_b64: String,
    /// Secret generation used to derive this proof.
    pub generation: u64,
}

/// Computes an RFC 5802 / RFC 7677 SCRAM-SHA-256 `ClientProof` and `ServerSignature`
/// using `aws-lc-rs` PBKDF2-HMAC-SHA256, HMAC-SHA256, and SHA-256.
pub fn compute_scram_sha256_proof(
    secret: &UpstreamSecret,
    auth_message: &str,
) -> Result<ScramProof> {
    let iters = NonZeroU32::new(secret.iterations.max(4096))
        .ok_or_else(|| ParityError::Crypto("invalid SCRAM iteration count".to_string()))?;

    let mut salted_password = Zeroizing::new([0u8; 32]);
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iters,
        &secret.salt,
        secret.password.as_bytes(),
        salted_password.as_mut(),
    );

    let salted_key = hmac::Key::new(hmac::HMAC_SHA256, salted_password.as_ref());
    let client_key = hmac::sign(&salted_key, b"Client Key");
    let server_key = hmac::sign(&salted_key, b"Server Key");

    let stored_key = digest::digest(&digest::SHA256, client_key.as_ref());
    let stored_hmac_key = hmac::Key::new(hmac::HMAC_SHA256, stored_key.as_ref());
    let client_sig = hmac::sign(&stored_hmac_key, auth_message.as_bytes());

    let mut client_proof = [0u8; 32];
    for (i, slot) in client_proof.iter_mut().enumerate() {
        *slot = client_key.as_ref()[i] ^ client_sig.as_ref()[i];
    }

    let server_hmac_key = hmac::Key::new(hmac::HMAC_SHA256, server_key.as_ref());
    let server_sig = hmac::sign(&server_hmac_key, auth_message.as_bytes());

    Ok(ScramProof {
        client_proof_b64: B64_STD.encode(client_proof),
        expected_server_sig_b64: B64_STD.encode(server_sig.as_ref()),
        generation: secret.generation,
    })
}

/// Verifies a SCRAM-SHA-256 `client_proof_b64` against `secret` and `auth_message`
/// in constant time (modeling the upstream PostgreSQL server's SCRAM verifier).
pub fn verify_scram_sha256_proof(
    secret: &UpstreamSecret,
    auth_message: &str,
    client_proof_b64: &str,
) -> Result<bool> {
    let expected = compute_scram_sha256_proof(secret, auth_message)?;
    let lhs = B64_STD
        .decode(client_proof_b64)
        .map_err(|_| ParityError::Unauthenticated("invalid base64 SCRAM proof".to_string()))?;
    let rhs = B64_STD
        .decode(&expected.client_proof_b64)
        .map_err(|_| ParityError::Crypto("invalid internal SCRAM proof".to_string()))?;
    Ok(lhs.len() == rhs.len() && bool::from(lhs.ct_eq(&rhs)))
}

/// Watchable source of hot-rotated upstream SCRAM-SHA-256 credentials (SkausWatch / Vault).
#[async_trait]
pub trait SecretProvider: Send + Sync {
    /// Returns the currently active upstream secret slot.
    fn current_secret(&self) -> UpstreamSecret;
    /// Subscribes to monotonic secret generation updates.
    fn subscribe(&self) -> watch::Receiver<u64>;
}

/// In-process hot-rotating [`SecretProvider`] modeling SkausWatch IceBox / Vault rotation.
pub struct HotRotatingSecretProvider {
    current: Mutex<UpstreamSecret>,
    tx: watch::Sender<u64>,
}

impl HotRotatingSecretProvider {
    /// Creates a [`HotRotatingSecretProvider`] initialized at generation `1`.
    #[must_use]
    pub fn new(
        username: impl Into<String>,
        initial_password: impl Into<String>,
        salt: Vec<u8>,
    ) -> Self {
        let initial = UpstreamSecret {
            generation: 1,
            username: username.into(),
            password: Zeroizing::new(initial_password.into()),
            salt,
            iterations: 4096,
        };
        let (tx, _) = watch::channel(1);
        Self {
            current: Mutex::new(initial),
            tx,
        }
    }

    /// Atomically rotates the upstream password and salt, advancing the generation counter.
    pub fn rotate(&self, new_password: impl Into<String>, new_salt: Vec<u8>) -> u64 {
        let next_gen = {
            let mut guard = self.current.lock();
            guard.generation = guard.generation.saturating_add(1);
            guard.password = Zeroizing::new(new_password.into());
            guard.salt = new_salt;
            guard.generation
        };
        let _ = self.tx.send(next_gen);
        next_gen
    }
}

#[async_trait]
impl SecretProvider for HotRotatingSecretProvider {
    fn current_secret(&self) -> UpstreamSecret {
        self.current.lock().clone()
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }
}

/// Upstream socket lease carrying the SCRAM secret generation it authenticated with.
#[derive(Debug, Clone)]
pub struct PoolSocketLease {
    /// Unique upstream socket identifier.
    pub socket_id: u64,
    /// SCRAM secret generation active when this socket authenticated.
    pub secret_generation: u64,
    /// Computed SCRAM-SHA-256 authentication proof sent during handshake.
    pub proof: ScramProof,
}

/// Authenticates passwordless OIDC/STS/SPIFFE clients, validates `tenant` + scopes,
/// and exchanges them for hot-rotated upstream SCRAM-SHA-256 pool sockets that drain
/// stale-generation idle connections automatically on rotation.
pub struct IamCredentialExchanger {
    sts: StsServiceImpl,
    secrets: Arc<dyn SecretProvider>,
    idle_sockets: Mutex<VecDeque<PoolSocketLease>>,
    next_socket_id: AtomicU64,
    drained_old_gen_sockets: AtomicU64,
}

impl IamCredentialExchanger {
    /// Creates an [`IamCredentialExchanger`] backed by `sts` and `secrets`.
    #[must_use]
    pub fn new(sts: StsServiceImpl, secrets: Arc<dyn SecretProvider>) -> Self {
        Self {
            sts,
            secrets,
            idle_sockets: Mutex::new(VecDeque::new()),
            next_socket_id: AtomicU64::new(1),
            drained_old_gen_sockets: AtomicU64::new(0),
        }
    }

    /// Validates `cred` enforcing tenant isolation first and checking `required_scope`.
    pub fn authenticate_client(
        &self,
        cred: &ClientAuthCredential,
        required_scope: &str,
    ) -> Result<VerifiedClientAuth> {
        let verified = match cred {
            ClientAuthCredential::OidcJwt {
                jwt,
                expected_tenant_uuid,
            } => {
                let claims = self.sts.validate_oidc_jwt(jwt)?;
                if claims.tenant != *expected_tenant_uuid {
                    return Err(ParityError::PermissionDenied(
                        "OIDC JWT tenant claim mismatch".to_string(),
                    ));
                }
                VerifiedClientAuth {
                    tenant_uuid: claims.tenant,
                    subject: claims.sub,
                    scopes: claims
                        .scope
                        .split_whitespace()
                        .map(ToString::to_string)
                        .collect(),
                }
            }
            ClientAuthCredential::StsToken {
                token,
                expected_tenant_uuid,
            } => {
                let payload = self.sts.verify_session_token(token)?;
                if payload.tenant_uuid != *expected_tenant_uuid {
                    return Err(ParityError::PermissionDenied(
                        "STS token tenant mismatch".to_string(),
                    ));
                }
                VerifiedClientAuth {
                    tenant_uuid: payload.tenant_uuid,
                    subject: payload.subject,
                    scopes: payload.scopes,
                }
            }
            ClientAuthCredential::SpiffeSvid {
                spiffe_id,
                tenant_uuid,
                granted_scopes,
            } => {
                if !spiffe_id.starts_with("spiffe://penguintech.io/") {
                    return Err(ParityError::PermissionDenied(format!(
                        "untrusted SPIFFE ID {spiffe_id:?}"
                    )));
                }
                parse_canonical_uuid(tenant_uuid)?;
                VerifiedClientAuth {
                    tenant_uuid: tenant_uuid.clone(),
                    subject: spiffe_id.clone(),
                    scopes: granted_scopes.clone(),
                }
            }
        };

        let has_scope = verified.scopes.iter().any(|s| {
            s == required_scope
                || s == "database:admin"
                || s == "*:admin"
                || (required_scope == "database:read" && s == "database:write")
        });
        if !has_scope {
            return Err(ParityError::PermissionDenied(format!(
                "caller lacks required scope {required_scope:?}"
            )));
        }
        Ok(verified)
    }

    /// Acquires an upstream socket authenticated with the **current** SCRAM-SHA-256
    /// secret generation, automatically draining any idle sockets from older generations.
    pub fn checkout_upstream_socket(&self, auth_message: &str) -> Result<PoolSocketLease> {
        let current = self.secrets.current_secret();
        let current_gen = current.generation;

        let reusable = {
            let mut pool = self.idle_sockets.lock();
            let mut found = None;
            while let Some(sock) = pool.pop_front() {
                if sock.secret_generation == current_gen {
                    found = Some(sock);
                    break;
                }
                self.drained_old_gen_sockets.fetch_add(1, Ordering::Relaxed);
            }
            found
        };

        if let Some(sock) = reusable {
            return Ok(sock);
        }

        let proof = compute_scram_sha256_proof(&current, auth_message)?;
        let socket_id = self.next_socket_id.fetch_add(1, Ordering::Relaxed);
        Ok(PoolSocketLease {
            socket_id,
            secret_generation: current_gen,
            proof,
        })
    }

    /// Returns a socket after a transaction completes. If the upstream secret rotated
    /// while the transaction was in flight, the stale socket is drained immediately
    /// instead of being re-pooled, keeping in-flight clients uninterrupted.
    pub fn release_upstream_socket(&self, lease: PoolSocketLease) {
        let current_gen = self.secrets.current_secret().generation;
        if lease.secret_generation < current_gen {
            self.drained_old_gen_sockets.fetch_add(1, Ordering::Relaxed);
        } else {
            self.idle_sockets.lock().push_back(lease);
        }
    }

    /// Drains all idle sockets belonging to generations older than the active secret.
    pub fn drain_stale_idle_sockets(&self) -> usize {
        let current_gen = self.secrets.current_secret().generation;
        let mut pool = self.idle_sockets.lock();
        let before = pool.len();
        pool.retain(|s| s.secret_generation >= current_gen);
        let drained = before.saturating_sub(pool.len());
        self.drained_old_gen_sockets
            .fetch_add(drained as u64, Ordering::Relaxed);
        drained
    }

    /// Returns the total count of old-generation sockets drained on secret rotation.
    #[must_use]
    pub fn drained_old_gen_sockets_total(&self) -> u64 {
        self.drained_old_gen_sockets.load(Ordering::Relaxed)
    }

    /// Returns the current number of warm idle upstream sockets.
    #[must_use]
    pub fn idle_socket_count(&self) -> usize {
        self.idle_sockets.lock().len()
    }
}

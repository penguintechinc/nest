//! Security Token Service (`nest.dataplane.v1.StsService`) exchanging validated
//! OIDC JWTs or mTLS SPIFFE X.509-SVIDs for short-lived HMAC-SHA256 data-plane
//! credentials (`default_ttl = 900s`, hard ceiling `MAX_STS_TTL_SECS = 3600s`).

use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::{digest, hmac};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use nest_dataplane_proto::nest::dataplane::v1::sts_service_server::{StsService, StsServiceServer};
use nest_dataplane_proto::nest::dataplane::v1::{
    AssumeRoleResponse, AssumeWithSpiffeSvidRequest, AssumeWithWebIdentityRequest,
    TemporaryCredentials,
};
use nest_dataplane_proto::{require_api_version_v1, API_VERSION_V1, MAX_STS_TTL_SECS};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;
use tonic::{Request, Response, Status};
use zeroize::Zeroizing;

use crate::authz_cache::parse_canonical_uuid;
use crate::error::{ParityError, Result};

/// Default temporary credential lifetime in seconds (15 minutes).
pub const DEFAULT_STS_TTL_SECS: u32 = 900;

/// Metadata header carrying the peer SPIFFE URI extracted from the mTLS certificate.
pub const HEADER_MTLS_SPIFFE_URI: &str = "x-nest-spiffe-id";

/// Prefix for issued STS session tokens.
pub const STS_TOKEN_PREFIX: &str = "nsts_v1_";

/// Validated OIDC JWT claims accepted by [`StsServiceImpl::AssumeWithWebIdentity`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OidcJwtClaims {
    /// Subject principal UUID.
    pub sub: String,
    /// Token issuer URI.
    pub iss: String,
    /// Intended audience.
    pub aud: String,
    /// Issued-at Unix timestamp in seconds.
    pub iat: u64,
    /// Expiration Unix timestamp in seconds.
    pub exp: u64,
    /// Space-delimited OIDC scopes (`resource:action`).
    pub scope: String,
    /// Canonical tenant UUID (`tenant` claim — mandatory).
    pub tenant: String,
    /// Optional team/OU UUIDs.
    #[serde(default)]
    pub teams: Vec<String>,
    /// Display-only role labels (never used for authorization).
    #[serde(default)]
    pub roles: Vec<String>,
}

/// Decoded payload carried inside an HMAC-SHA256-signed Nest STS session token.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StsTokenPayload {
    /// Canonical tenant UUID bound to this credential.
    pub tenant_uuid: String,
    /// Authenticated caller principal or SPIFFE ID.
    pub subject: String,
    /// Granted scopes (subset of caller's validated scopes).
    pub scopes: Vec<String>,
    /// Issued-at Unix timestamp in seconds.
    pub iat: u64,
    /// Expiration Unix timestamp in seconds.
    pub exp: u64,
    /// Access key identifier paired with this session token.
    pub access_key_id: String,
}

/// Configuration for [`StsServiceImpl`].
#[derive(Clone)]
pub struct StsConfig {
    /// Expected OIDC `iss` claim.
    pub expected_issuer: String,
    /// Expected OIDC `aud` claim.
    pub expected_audience: String,
    /// Allowed SPIFFE URI prefix (`spiffe://penguintech.io/`).
    pub allowed_spiffe_prefix: String,
    /// HS256 verification key for OIDC JWTs.
    pub oidc_hmac_key: Zeroizing<Vec<u8>>,
    /// Master HMAC-SHA256 key used to sign STS tokens and derive temporary secrets.
    pub sts_signing_key: Zeroizing<Vec<u8>>,
}

impl StsConfig {
    /// Builds an [`StsConfig`] with explicit issuer, audience, and HMAC signing secrets.
    #[must_use]
    pub fn new(
        expected_issuer: impl Into<String>,
        expected_audience: impl Into<String>,
        oidc_hmac_key: Vec<u8>,
        sts_signing_key: Vec<u8>,
    ) -> Self {
        Self {
            expected_issuer: expected_issuer.into(),
            expected_audience: expected_audience.into(),
            allowed_spiffe_prefix: "spiffe://penguintech.io/".to_string(),
            oidc_hmac_key: Zeroizing::new(oidc_hmac_key),
            sts_signing_key: Zeroizing::new(sts_signing_key),
        }
    }
}

/// Tonic gRPC implementation of `nest.dataplane.v1.StsService`.
#[derive(Clone)]
pub struct StsServiceImpl {
    config: StsConfig,
}

impl StsServiceImpl {
    /// Creates a new [`StsServiceImpl`] using `config`.
    #[must_use]
    pub fn new(config: StsConfig) -> Self {
        Self { config }
    }

    /// Wraps this service in a Tonic [`StsServiceServer`].
    #[must_use]
    pub fn into_server(self) -> StsServiceServer<Self> {
        StsServiceServer::new(self)
    }

    /// Validates an HS256-signed OIDC JWT (`iss`, `aud`, `exp`, `tenant`, `scope`)
    /// using constant-time HMAC-SHA256 verification via `aws-lc-rs`.
    pub fn validate_oidc_jwt(&self, token: &str) -> Result<OidcJwtClaims> {
        let mut parts = token.split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(ParityError::Unauthenticated(
                "malformed JWT compact serialization".to_string(),
            ));
        };

        let header_bytes = URL_SAFE_NO_PAD
            .decode(header_b64)
            .map_err(|_| ParityError::Unauthenticated("invalid JWT header encoding".to_string()))?;
        let header: serde_json::Value = serde_json::from_slice(&header_bytes)
            .map_err(|_| ParityError::Unauthenticated("invalid JWT header JSON".to_string()))?;
        if header.get("alg").and_then(|v| v.as_str()) != Some("HS256") {
            return Err(ParityError::Unauthenticated(
                "unsupported JWT algorithm; expected HS256".to_string(),
            ));
        }

        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| {
            ParityError::Unauthenticated("invalid JWT signature encoding".to_string())
        })?;
        let signing_input = format!("{header_b64}.{payload_b64}");
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.config.oidc_hmac_key);
        let expected_tag = hmac::sign(&key, signing_input.as_bytes());
        if sig_bytes.len() != expected_tag.as_ref().len()
            || !bool::from(sig_bytes.ct_eq(expected_tag.as_ref()))
        {
            return Err(ParityError::Unauthenticated(
                "JWT HMAC-SHA256 signature verification failed".to_string(),
            ));
        }

        let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).map_err(|_| {
            ParityError::Unauthenticated("invalid JWT payload encoding".to_string())
        })?;
        let claims: OidcJwtClaims = serde_json::from_slice(&payload_bytes)
            .map_err(|_| ParityError::Unauthenticated("invalid JWT claims JSON".to_string()))?;

        if claims.iss != self.config.expected_issuer {
            return Err(ParityError::Unauthenticated(format!(
                "JWT issuer mismatch: {:?}",
                claims.iss
            )));
        }
        if claims.aud != self.config.expected_audience {
            return Err(ParityError::Unauthenticated(format!(
                "JWT audience mismatch: {:?}",
                claims.aud
            )));
        }
        let now = now_unix_secs();
        if claims.exp <= now {
            return Err(ParityError::Unauthenticated("JWT has expired".to_string()));
        }
        parse_canonical_uuid(&claims.tenant).map_err(|_| {
            ParityError::PermissionDenied("JWT missing canonical tenant claim".to_string())
        })?;
        if claims.scope.trim().is_empty() {
            return Err(ParityError::PermissionDenied(
                "JWT missing required OIDC scope claim".to_string(),
            ));
        }
        Ok(claims)
    }

    /// Verifies a previously issued `nsts_v1_...` session token and returns its claims.
    pub fn verify_session_token(&self, token: &str) -> Result<StsTokenPayload> {
        let body = token.strip_prefix(STS_TOKEN_PREFIX).ok_or_else(|| {
            ParityError::Unauthenticated("invalid STS session token prefix".to_string())
        })?;
        let (payload_b64, sig_b64) = body.split_once('.').ok_or_else(|| {
            ParityError::Unauthenticated("malformed STS session token".to_string())
        })?;
        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| {
            ParityError::Unauthenticated("invalid STS signature encoding".to_string())
        })?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.config.sts_signing_key);
        let expected = hmac::sign(&key, payload_b64.as_bytes());
        if sig_bytes.len() != expected.as_ref().len()
            || !bool::from(sig_bytes.ct_eq(expected.as_ref()))
        {
            return Err(ParityError::Unauthenticated(
                "STS token HMAC verification failed".to_string(),
            ));
        }

        let payload_bytes = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| ParityError::Unauthenticated("invalid STS payload".to_string()))?;
        let payload: StsTokenPayload = serde_json::from_slice(&payload_bytes)
            .map_err(|_| ParityError::Unauthenticated("invalid STS payload JSON".to_string()))?;
        if payload.exp <= now_unix_secs() {
            return Err(ParityError::Unauthenticated(
                "STS session token has expired".to_string(),
            ));
        }
        Ok(payload)
    }

    /// Mints HMAC-SHA256 temporary credentials for `tenant_uuid` and `subject`.
    pub fn mint_credentials(
        &self,
        tenant_uuid: &str,
        subject: &str,
        scopes: Vec<String>,
        requested_ttl: u32,
    ) -> Result<TemporaryCredentials> {
        let ttl = resolve_ttl(requested_ttl)?;
        let now = now_unix_secs();
        let exp = now.saturating_add(u64::from(ttl));

        let ak_hash = digest::digest(
            &digest::SHA256,
            format!("{tenant_uuid}:{subject}:{now}:{exp}").as_bytes(),
        );
        let access_key_id = format!(
            "NESTSTS{}",
            hex::encode(&ak_hash.as_ref()[..8]).to_uppercase()
        );

        let payload = StsTokenPayload {
            tenant_uuid: tenant_uuid.to_string(),
            subject: subject.to_string(),
            scopes,
            iat: now,
            exp,
            access_key_id: access_key_id.clone(),
        };
        let payload_json = serde_json::to_vec(&payload)
            .map_err(|e| ParityError::Crypto(format!("serialize STS payload: {e}")))?;
        let payload_b64 = URL_SAFE_NO_PAD.encode(&payload_json);

        let key = hmac::Key::new(hmac::HMAC_SHA256, &self.config.sts_signing_key);
        let sig = hmac::sign(&key, payload_b64.as_bytes());
        let session_token = format!(
            "{STS_TOKEN_PREFIX}{payload_b64}.{}",
            URL_SAFE_NO_PAD.encode(sig.as_ref())
        );

        let secret_tag = hmac::sign(&key, format!("secret:{access_key_id}:{exp}").as_bytes());
        let secret_access_key = URL_SAFE_NO_PAD.encode(secret_tag.as_ref());

        Ok(TemporaryCredentials {
            access_key_id,
            secret_access_key,
            session_token,
            expires_at_unix_ms: i64::try_from(exp.saturating_mul(1000)).unwrap_or(i64::MAX),
        })
    }
}

/// Validates and resolves `requested_ttl` (`0` -> `900s` default; `> 3600s` rejected).
pub fn resolve_ttl(requested_ttl: u32) -> Result<u32> {
    if requested_ttl == 0 {
        Ok(DEFAULT_STS_TTL_SECS)
    } else if requested_ttl > MAX_STS_TTL_SECS {
        Err(ParityError::InvalidArgument(format!(
            "requested ttl_secs {requested_ttl} exceeds MAX_STS_TTL_SECS ({MAX_STS_TTL_SECS})"
        )))
    } else {
        Ok(requested_ttl)
    }
}

/// Signs an HS256 OIDC JWT using `aws-lc-rs` for integration and unit verification.
pub fn sign_oidc_jwt(claims: &OidcJwtClaims, hmac_key: &[u8]) -> Result<String> {
    let header_b64 = URL_SAFE_NO_PAD.encode(br#"{"alg":"HS256","typ":"JWT"}"#);
    let payload_json = serde_json::to_vec(claims)
        .map_err(|e| ParityError::Crypto(format!("serialize JWT claims: {e}")))?;
    let payload_b64 = URL_SAFE_NO_PAD.encode(&payload_json);
    let signing_input = format!("{header_b64}.{payload_b64}");
    let key = hmac::Key::new(hmac::HMAC_SHA256, hmac_key);
    let sig = hmac::sign(&key, signing_input.as_bytes());
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(sig.as_ref())
    ))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn validate_spiffe_uri(prefix: &str, spiffe_id: &str) -> Result<()> {
    let rest = spiffe_id.strip_prefix(prefix).ok_or_else(|| {
        ParityError::PermissionDenied(format!(
            "SPIFFE ID {spiffe_id:?} outside trust domain {prefix:?}"
        ))
    })?;
    let mut segs = rest.split('/');
    let (Some(env_seg), Some(svc_seg), None) = (segs.next(), segs.next(), segs.next()) else {
        return Err(ParityError::InvalidArgument(format!(
            "SPIFFE ID {spiffe_id:?} must match spiffe://penguintech.io/<env>/<service>"
        )));
    };
    if env_seg.is_empty() || svc_seg.is_empty() {
        return Err(ParityError::InvalidArgument(format!(
            "SPIFFE ID {spiffe_id:?} contains empty path segment"
        )));
    }
    Ok(())
}

#[tonic::async_trait]
impl StsService for StsServiceImpl {
    async fn assume_with_web_identity(
        &self,
        request: Request<AssumeWithWebIdentityRequest>,
    ) -> std::result::Result<Response<AssumeRoleResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;

        let claims = self
            .validate_oidc_jwt(&req.web_identity_token)
            .map_err(Status::from)?;

        if let Some(t) = req.tenant.as_ref() {
            if !t.tenant_uuid.is_empty() && t.tenant_uuid != claims.tenant {
                return Err(Status::permission_denied(
                    "requested TenantContext does not match JWT tenant claim",
                ));
            }
        }

        let token_scopes: Vec<String> = claims
            .scope
            .split_whitespace()
            .map(ToString::to_string)
            .collect();
        let granted_scopes = if req.resource_scopes.is_empty() {
            token_scopes
        } else {
            for wanted in &req.resource_scopes {
                let allowed = token_scopes
                    .iter()
                    .any(|held| held == wanted || held == "*:admin" || held == "*:write");
                if !allowed {
                    return Err(Status::permission_denied(format!(
                        "JWT lacks requested resource_scope {wanted:?}"
                    )));
                }
            }
            req.resource_scopes
        };

        let subject = if req.role_session_name.trim().is_empty() {
            claims.sub
        } else {
            format!("{}:{}", claims.sub, req.role_session_name.trim())
        };
        let creds = self
            .mint_credentials(&claims.tenant, &subject, granted_scopes, req.ttl_secs)
            .map_err(Status::from)?;

        Ok(Response::new(AssumeRoleResponse {
            api_version: API_VERSION_V1.to_string(),
            credentials: Some(creds),
            assumed_tenant_uuid: claims.tenant,
        }))
    }

    async fn assume_with_spiffe_svid(
        &self,
        request: Request<AssumeWithSpiffeSvidRequest>,
    ) -> std::result::Result<Response<AssumeRoleResponse>, Status> {
        let peer_spiffe = request
            .metadata()
            .get(HEADER_MTLS_SPIFFE_URI)
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string);
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;

        let spiffe_id = match (peer_spiffe, req.spiffe_id.trim()) {
            (Some(peer), "") => peer,
            (Some(peer), body_id) if peer == body_id => peer,
            (Some(_), _) => {
                return Err(Status::permission_denied(
                    "mTLS peer SPIFFE URI does not match request spiffe_id",
                ));
            }
            (None, "") => {
                return Err(Status::unauthenticated(
                    "missing SPIFFE X.509-SVID identity",
                ));
            }
            (None, body_id) => body_id.to_string(),
        };

        validate_spiffe_uri(&self.config.allowed_spiffe_prefix, &spiffe_id)
            .map_err(Status::from)?;

        let tenant_uuid = req
            .tenant
            .as_ref()
            .map(|t| t.tenant_uuid.as_str())
            .ok_or_else(|| Status::permission_denied("missing TenantContext"))?;
        parse_canonical_uuid(tenant_uuid).map_err(Status::from)?;

        let scopes = if req.resource_scopes.is_empty() {
            vec!["query:read".to_string(), "object:read".to_string()]
        } else {
            req.resource_scopes
        };

        let creds = self
            .mint_credentials(tenant_uuid, &spiffe_id, scopes, req.ttl_secs)
            .map_err(Status::from)?;

        Ok(Response::new(AssumeRoleResponse {
            api_version: API_VERSION_V1.to_string(),
            credentials: Some(creds),
            assumed_tenant_uuid: tenant_uuid.to_string(),
        }))
    }
}

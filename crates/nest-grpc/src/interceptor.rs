//! Tenant-first Tonic gRPC auth interceptor validating optional SPIFFE
//! X.509-SVID peer identity, ES256 JWS / nested JWE bearer tokens, tenant
//! claim presence (and optional cross-check against `x-nest-tenant` metadata),
//! and required OIDC scopes. Never logs raw tokens or secrets.

use std::collections::HashSet;
use std::sync::Arc;

use tonic::service::Interceptor;
use tonic::transport::server::TlsConnectInfo;
use tonic::{Request, Status};
use uuid::Uuid;

use crate::jwt::{JwtVerifier, VerifiedClaims};
use crate::tls::extract_spiffe_id;

/// Metadata key carrying an optional asserted tenant UUID for mismatch checks.
pub const TENANT_METADATA_KEY: &str = "x-nest-tenant";

/// Authenticated caller context attached to Tonic request extensions by
/// [`AuthInterceptor`]. Downstream handlers read tenant/scopes from here only.
#[derive(Debug, Clone)]
pub struct AuthClaims {
    pub sub: String,
    pub tenant: String,
    pub tenant_id: Option<Uuid>,
    pub scopes: HashSet<String>,
    pub teams: Vec<String>,
    pub roles: Vec<String>,
    pub spiffe_id: Option<String>,
}

impl AuthClaims {
    /// Converts verified JWT claims and optional peer SPIFFE identity into
    /// request-extension claims.
    fn from_verified(v: VerifiedClaims, spiffe_id: Option<String>) -> Self {
        let tenant_id = Uuid::parse_str(v.tenant.trim()).ok();
        Self {
            sub: v.sub,
            tenant: v.tenant,
            tenant_id,
            scopes: v.scopes,
            teams: v.teams,
            roles: v.roles,
            spiffe_id,
        }
    }

    /// Returns true if the caller possesses `scope`.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.contains(scope)
    }
}

/// Tonic [`Interceptor`] enforcing SPIFFE trust domain (when configured + peer
/// cert present), JWT/JWE authentication, tenant check first, and required scopes.
#[derive(Clone)]
pub struct AuthInterceptor {
    verifier: Arc<JwtVerifier>,
    expected_spiffe_trust_domain: Option<String>,
    require_peer_spiffe: bool,
    require_uuid_tenant: bool,
    required_scopes: Vec<String>,
}

impl AuthInterceptor {
    /// Builds an interceptor requiring valid JWTs with a non-nil UUID `tenant`
    /// claim and every scope in `required_scopes`.
    pub fn new(verifier: Arc<JwtVerifier>, required_scopes: Vec<String>) -> Self {
        Self {
            verifier,
            expected_spiffe_trust_domain: None,
            require_peer_spiffe: false,
            require_uuid_tenant: true,
            required_scopes,
        }
    }

    /// Enables peer X.509-SVID trust-domain verification against mTLS certs.
    #[must_use]
    pub fn with_spiffe_trust_domain(
        mut self,
        trust_domain: impl Into<String>,
        required: bool,
    ) -> Self {
        self.expected_spiffe_trust_domain = Some(trust_domain.into());
        self.require_peer_spiffe = required;
        self
    }

    /// Controls whether the `tenant` claim must parse as a non-nil UUID.
    #[must_use]
    pub fn require_uuid_tenant(mut self, required: bool) -> Self {
        self.require_uuid_tenant = required;
        self
    }

    /// Extracts a single `Bearer <token>` value from `authorization` metadata.
    fn extract_bearer(req: &Request<()>) -> Result<&str, Status> {
        let mut values = req.metadata().get_all("authorization").iter();
        let first = values
            .next()
            .ok_or_else(|| Status::unauthenticated("missing authorization metadata"))?;
        if values.next().is_some() {
            return Err(Status::unauthenticated(
                "multiple authorization metadata values rejected",
            ));
        }
        let header = first
            .to_str()
            .map_err(|_| Status::unauthenticated("invalid authorization metadata encoding"))?;
        let token = header
            .strip_prefix("Bearer ")
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                Status::unauthenticated("authorization metadata must be Bearer token")
            })?;
        Ok(token)
    }

    /// Validates optional peer SPIFFE identity from `TlsConnectInfo` if present.
    fn check_spiffe(&self, req: &Request<()>) -> Result<Option<String>, Status> {
        let Some(trust_domain) = self.expected_spiffe_trust_domain.as_deref() else {
            return Ok(None);
        };
        let peer_cert_der = req
            .extensions()
            .get::<TlsConnectInfo<tonic::transport::server::TcpConnectInfo>>()
            .and_then(|info| info.peer_certs())
            .and_then(|certs| certs.first().map(|c| c.as_ref().to_vec()));

        match peer_cert_der {
            Some(der) => extract_spiffe_id(&der, trust_domain)
                .map(Some)
                .map_err(|e| Status::unauthenticated(e.to_string())),
            None if self.require_peer_spiffe => Err(Status::unauthenticated(
                "peer SPIFFE X.509-SVID certificate required",
            )),
            None => Ok(None),
        }
    }
}

impl Interceptor for AuthInterceptor {
    fn call(&mut self, mut req: Request<()>) -> Result<Request<()>, Status> {
        let spiffe_id = self.check_spiffe(&req)?;
        let token = Self::extract_bearer(&req)?;
        let verified = self
            .verifier
            .verify(token)
            .map_err(|e| Status::unauthenticated(e.to_string()))?;

        // Tenant check runs FIRST before any scope check (`security.md`).
        if verified.tenant.trim().is_empty() {
            return Err(Status::permission_denied("missing tenant claim"));
        }
        if self.require_uuid_tenant {
            let parsed = Uuid::parse_str(verified.tenant.trim())
                .map_err(|_| Status::permission_denied("tenant claim must be a valid UUID"))?;
            if parsed.is_nil() {
                return Err(Status::permission_denied("tenant claim must be non-nil"));
            }
        }
        if let Some(hint) = req.metadata().get(TENANT_METADATA_KEY) {
            let hint_str = hint
                .to_str()
                .map_err(|_| Status::permission_denied("invalid tenant metadata encoding"))?;
            if hint_str != verified.tenant {
                return Err(Status::permission_denied("tenant mismatch"));
            }
        }

        for scope in &self.required_scopes {
            if !verified.has_scope(scope) {
                return Err(Status::permission_denied(format!(
                    "missing required scope '{scope}'"
                )));
            }
        }

        req.extensions_mut()
            .insert(AuthClaims::from_verified(verified, spiffe_id));
        Ok(req)
    }
}

/// Helper for service handlers to verify a method-specific OIDC scope after
/// [`AuthInterceptor`] has authenticated the request and attached [`AuthClaims`].
pub fn require_scope<'a, T>(req: &'a Request<T>, scope: &str) -> Result<&'a AuthClaims, Status> {
    let claims = req
        .extensions()
        .get::<AuthClaims>()
        .ok_or_else(|| Status::unauthenticated("missing authenticated claims"))?;
    if !claims.has_scope(scope) {
        return Err(Status::permission_denied(format!(
            "missing required scope '{scope}'"
        )));
    }
    Ok(claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jwt::{
        issue_machine_jwt, JwtConfig, RawClaims, StringOrVec, DEFAULT_ACCESS_TOKEN_TTL_SECS,
    };
    use p256::ecdsa::SigningKey;
    use p256::SecretKey;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tonic::metadata::MetadataValue;

    fn now_secs() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn setup() -> (SigningKey, AuthInterceptor) {
        let mut raw = [0u8; 32];
        raw[31] = 7;
        let sk = SecretKey::from_slice(&raw).unwrap();
        let signer = SigningKey::from(sk);
        let cfg = JwtConfig {
            expected_issuer: "hub-api".into(),
            expected_audience: "svc-webhooks".into(),
            leeway_secs: 30,
            issuer_public_key: *signer.verifying_key(),
            recipient_private_key: None,
            require_jwe: false,
        };
        let interceptor = AuthInterceptor::new(
            Arc::new(JwtVerifier::new(cfg)),
            vec!["webhooks:write".into()],
        );
        (signer, interceptor)
    }

    fn make_token(signer: &SigningKey, tenant: &str, scope: &str) -> String {
        let now = now_secs();
        let claims = RawClaims {
            sub: "33333333-3333-4333-8333-333333333333".into(),
            iss: "hub-api".into(),
            aud: StringOrVec::One("svc-webhooks".into()),
            iat: now,
            exp: now + DEFAULT_ACCESS_TOKEN_TTL_SECS,
            scope: StringOrVec::One(scope.into()),
            tenant: tenant.into(),
            teams: vec![],
            roles: vec!["service".into()],
        };
        issue_machine_jwt(&claims, signer, None).unwrap()
    }

    #[test]
    fn accepts_valid_token_and_attaches_claims() {
        let (signer, mut ic) = setup();
        let tok = make_token(
            &signer,
            "22222222-2222-4222-8222-222222222222",
            "webhooks:write",
        );
        let mut req = Request::new(());
        req.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {tok}")).unwrap(),
        );
        req.metadata_mut().insert(
            TENANT_METADATA_KEY,
            MetadataValue::from_static("22222222-2222-4222-8222-222222222222"),
        );
        let out = ic.call(req).unwrap();
        let claims = require_scope(&out, "webhooks:write").unwrap();
        assert_eq!(claims.tenant, "22222222-2222-4222-8222-222222222222");
        assert!(require_scope(&out, "webhooks:admin").is_err());
    }

    #[test]
    fn rejects_missing_token_tenant_mismatch_and_missing_scope() {
        let (signer, mut ic) = setup();
        // Missing token
        assert_eq!(
            ic.call(Request::new(())).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );

        // Tenant mismatch
        let tok = make_token(
            &signer,
            "22222222-2222-4222-8222-222222222222",
            "webhooks:write",
        );
        let mut req = Request::new(());
        req.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {tok}")).unwrap(),
        );
        req.metadata_mut().insert(
            TENANT_METADATA_KEY,
            MetadataValue::from_static("99999999-9999-4999-8999-999999999999"),
        );
        assert_eq!(
            ic.call(req).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        // Missing scope
        let bad_scope = make_token(
            &signer,
            "22222222-2222-4222-8222-222222222222",
            "webhooks:read",
        );
        let mut req2 = Request::new(());
        req2.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {bad_scope}")).unwrap(),
        );
        assert_eq!(
            ic.call(req2).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        // Nil UUID tenant rejected
        let nil_tok = make_token(
            &signer,
            "00000000-0000-0000-0000-000000000000",
            "webhooks:write",
        );
        let mut req3 = Request::new(());
        req3.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {nil_tok}")).unwrap(),
        );
        assert_eq!(
            ic.call(req3).unwrap_err().code(),
            tonic::Code::PermissionDenied
        );
    }

    #[test]
    fn rejects_missing_peer_spiffe_when_required() {
        let (signer, ic) = setup();
        let mut ic = ic.with_spiffe_trust_domain("penguintech.io", true);
        let tok = make_token(
            &signer,
            "22222222-2222-4222-8222-222222222222",
            "webhooks:write",
        );
        let mut req = Request::new(());
        req.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {tok}")).unwrap(),
        );
        assert_eq!(
            ic.call(req).unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
    }
}

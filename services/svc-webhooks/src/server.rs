//! Tonic gRPC server handler for `nest.webhooks.v1.WebhookDispatcherService`.
//! Enforces `api_version == "v1"`, tenant-first auth via `nest-grpc`'s
//! `AuthInterceptor`, `webhooks:write` scope, payload/claim tenant agreement,
//! WH-01 byte validation, and bounded queue backpressure.

use std::sync::Arc;

use nest_grpc::require_scope;
use tonic::{Request, Response, Status};

use crate::contract::{WebhookEvent, MAX_EVENT_BYTES};
use crate::dispatcher::DispatcherHandle;
use crate::proto::{IngestEventRequest, IngestEventResponse, WebhookDispatcherService};
use crate::telemetry::WebhookMetrics;

/// Expected gRPC API contract version string.
pub const API_VERSION_V1: &str = "v1";
/// Required OIDC scope to submit outbound webhook events.
pub const WRITE_SCOPE: &str = "webhooks:write";

/// Tonic implementation of [`WebhookDispatcherService`].
#[derive(Clone)]
pub struct WebhookGrpcService {
    dispatcher: DispatcherHandle,
    metrics: Arc<WebhookMetrics>,
}

impl WebhookGrpcService {
    /// Creates a new gRPC webhook ingestion service backed by `dispatcher`.
    pub fn new(dispatcher: DispatcherHandle, metrics: Arc<WebhookMetrics>) -> Self {
        Self {
            dispatcher,
            metrics,
        }
    }
}

#[tonic::async_trait]
impl WebhookDispatcherService for WebhookGrpcService {
    async fn ingest_event(
        &self,
        request: Request<IngestEventRequest>,
    ) -> Result<Response<IngestEventResponse>, Status> {
        let claims = require_scope(&request, WRITE_SCOPE)?.clone();
        let req = request.into_inner();

        if req.api_version != API_VERSION_V1 {
            return Err(Status::unimplemented(format!(
                "api_version '{}' not supported",
                req.api_version
            )));
        }

        if req.tenant_id != claims.tenant {
            return Err(Status::permission_denied(
                "request tenant_id does not match authenticated tenant",
            ));
        }

        if req.payload.is_empty() || req.payload.len() > MAX_EVENT_BYTES {
            return Err(Status::invalid_argument("payload size out of bounds"));
        }

        let event = WebhookEvent::from_bytes(&req.payload)
            .map_err(|e| Status::invalid_argument(e.to_string()))?;

        let event_tenant = event.tenant_id.hyphenated().to_string();
        if event_tenant != claims.tenant {
            return Err(Status::permission_denied(
                "payload tenant_id does not match authenticated tenant",
            ));
        }

        let event_id = event.event_id.hyphenated().to_string();
        if !req.event_id.is_empty() && req.event_id != event_id {
            return Err(Status::invalid_argument(
                "request event_id does not match payload event_id",
            ));
        }

        self.metrics.record_event_received();
        if !self.dispatcher.try_enqueue(event, req.payload) {
            return Err(Status::resource_exhausted("dispatcher queue full"));
        }

        Ok(Response::new(IngestEventResponse {
            accepted: true,
            event_id,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nest_grpc::jwt::{
        issue_machine_jwt_from_pems, JwtConfig, JwtVerifier, RawClaims, StringOrVec,
        DEFAULT_ACCESS_TOKEN_TTL_SECS,
    };
    use nest_grpc::tls::{client_tls_from_pem, server_tls_from_pem};
    use nest_grpc::{build_grpc_server, AuthInterceptor, DEFAULT_GRPC_TIMEOUT};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tonic::metadata::MetadataValue;
    use tonic::transport::Channel;
    use tonic_prost::ProstCodec;

    use crate::dispatcher::{Dispatcher, DispatcherConfig, NoopStatusUpdater};
    use crate::proto::{WebhookDispatcherServiceServer, INGEST_EVENT_PATH};
    use crate::subscriptions::SubscriptionCache;
    use crate::telemetry::local_metrics;

    const SAMPLE_RAW: &[u8] = br#"{"actor_id":null,"container_id":null,"correlation_id":null,"event_id":"11111111-1111-4111-8111-111111111111","event_name":"database.created","event_type":201,"occurred_at":"2026-11-06T12:00:00.000000Z","resource_id":"33333333-3333-4333-8333-333333333333","resource_kind":2,"schema_version":1,"tenant_id":"22222222-2222-4222-8222-222222222222"}"#;

    fn test_service() -> WebhookGrpcService {
        let metrics = local_metrics();
        let dispatcher = Dispatcher::spawn(
            DispatcherConfig::default(),
            SubscriptionCache::new(),
            Arc::clone(&metrics),
            Arc::new(NoopStatusUpdater),
        );
        WebhookGrpcService::new(dispatcher, metrics)
    }

    fn attach_claims(req: &mut Request<IngestEventRequest>, tenant: &str, scopes: &[&str]) {
        req.extensions_mut().insert(nest_grpc::AuthClaims {
            sub: "hub-api".into(),
            tenant: tenant.into(),
            tenant_id: uuid::Uuid::parse_str(tenant).ok(),
            scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
            teams: vec![],
            roles: vec!["service".into()],
            spiffe_id: None,
        });
    }

    fn make_spiffe_cert(uri: &str) -> (Vec<u8>, Vec<u8>) {
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
        params.subject_alt_names.push(rcgen::SanType::URI(
            uri.to_string().try_into().expect("valid spiffe uri"),
        ));
        let kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.self_signed(&kp).unwrap();
        (cert.pem().into_bytes(), kp.serialize_pem().into_bytes())
    }

    fn make_claims(tenant: &str, scope: &str) -> RawClaims {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        RawClaims {
            sub: "hub-api".into(),
            iss: "spiffe://penguintech.io/alpha/hub-api".into(),
            aud: StringOrVec::One("svc-webhooks".into()),
            iat: now,
            exp: now + DEFAULT_ACCESS_TOKEN_TTL_SECS,
            scope: StringOrVec::One(scope.into()),
            tenant: tenant.into(),
            teams: vec![],
            roles: vec!["service".into()],
        }
    }

    #[tokio::test]
    async fn accepts_valid_v1_wh01_event() {
        let svc = test_service();
        let mut req = Request::new(IngestEventRequest {
            api_version: "v1".into(),
            payload: SAMPLE_RAW.to_vec(),
            event_id: "11111111-1111-4111-8111-111111111111".into(),
            tenant_id: "22222222-2222-4222-8222-222222222222".into(),
        });
        attach_claims(
            &mut req,
            "22222222-2222-4222-8222-222222222222",
            &[WRITE_SCOPE],
        );
        let resp = svc
            .ingest_event(req)
            .await
            .expect("should accept")
            .into_inner();
        assert!(resp.accepted);
        assert_eq!(resp.event_id, "11111111-1111-4111-8111-111111111111");
    }

    #[tokio::test]
    async fn rejects_bad_version_cross_tenant_wrong_scope_and_invalid_payload() {
        let svc = test_service();

        let mut bad_ver = Request::new(IngestEventRequest {
            api_version: "v2".into(),
            payload: SAMPLE_RAW.to_vec(),
            event_id: "11111111-1111-4111-8111-111111111111".into(),
            tenant_id: "22222222-2222-4222-8222-222222222222".into(),
        });
        attach_claims(
            &mut bad_ver,
            "22222222-2222-4222-8222-222222222222",
            &[WRITE_SCOPE],
        );
        assert_eq!(
            svc.ingest_event(bad_ver).await.unwrap_err().code(),
            tonic::Code::Unimplemented
        );

        let mut bad_scope = Request::new(IngestEventRequest {
            api_version: "v1".into(),
            payload: SAMPLE_RAW.to_vec(),
            event_id: "11111111-1111-4111-8111-111111111111".into(),
            tenant_id: "22222222-2222-4222-8222-222222222222".into(),
        });
        attach_claims(
            &mut bad_scope,
            "22222222-2222-4222-8222-222222222222",
            &["webhooks:read"],
        );
        assert_eq!(
            svc.ingest_event(bad_scope).await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        let mut spoof = Request::new(IngestEventRequest {
            api_version: "v1".into(),
            payload: SAMPLE_RAW.to_vec(),
            event_id: "11111111-1111-4111-8111-111111111111".into(),
            tenant_id: "99999999-9999-4999-8999-999999999999".into(),
        });
        attach_claims(
            &mut spoof,
            "99999999-9999-4999-8999-999999999999",
            &[WRITE_SCOPE],
        );
        assert_eq!(
            svc.ingest_event(spoof).await.unwrap_err().code(),
            tonic::Code::PermissionDenied
        );

        let mut invalid = Request::new(IngestEventRequest {
            api_version: "v1".into(),
            payload: b"{}".to_vec(),
            event_id: String::new(),
            tenant_id: "22222222-2222-4222-8222-222222222222".into(),
        });
        attach_claims(
            &mut invalid,
            "22222222-2222-4222-8222-222222222222",
            &[WRITE_SCOPE],
        );
        assert_eq!(
            svc.ingest_event(invalid).await.unwrap_err().code(),
            tonic::Code::InvalidArgument
        );
    }

    #[tokio::test]
    async fn loopback_mtls_enforces_spiffe_jws_and_jwe() {
        let (cert, key) = make_spiffe_cert("spiffe://penguintech.io/alpha/svc-webhooks");
        let server_tls = server_tls_from_pem(&cert, &key, &cert).unwrap();
        let client_tls = client_tls_from_pem(&cert, &key, &cert, "localhost").unwrap();

        let sign_kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let rec_kp = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let sign_priv = sign_kp.serialize_pem();
        let rec_pub = rec_kp.public_key_pem();
        let cfg = JwtConfig::from_pems(
            "spiffe://penguintech.io/alpha/hub-api",
            "svc-webhooks",
            &sign_kp.public_key_pem(),
            Some(&rec_kp.serialize_pem()),
        )
        .unwrap();
        let interceptor = AuthInterceptor::new(
            Arc::new(JwtVerifier::new(cfg)),
            vec![WRITE_SCOPE.to_string()],
        )
        .with_spiffe_trust_domain("penguintech.io", true);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = futures::stream::unfold(listener, |l| async move {
            let res = l.accept().await.map(|(stream, _)| stream);
            Some((res, l))
        });

        let grpc_svc =
            WebhookDispatcherServiceServer::with_interceptor(test_service(), interceptor);
        let server_task = tokio::spawn(async move {
            build_grpc_server(server_tls, DEFAULT_GRPC_TIMEOUT)
                .unwrap()
                .add_service(grpc_svc)
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });

        let channel = Channel::from_shared(format!("https://127.0.0.1:{}", addr.port()))
            .unwrap()
            .tls_config(client_tls)
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = tonic::client::Grpc::new(channel);
        client.ready().await.unwrap();

        let mk_req = |tenant: &str| IngestEventRequest {
            api_version: "v1".into(),
            payload: SAMPLE_RAW.to_vec(),
            event_id: "11111111-1111-4111-8111-111111111111".into(),
            tenant_id: tenant.into(),
        };

        // Missing token fails Unauthenticated.
        let unauth = client
            .unary::<IngestEventRequest, IngestEventResponse, _>(
                Request::new(mk_req("22222222-2222-4222-8222-222222222222")),
                http::uri::PathAndQuery::from_static(INGEST_EVENT_PATH),
                ProstCodec::default(),
            )
            .await;
        assert_eq!(unauth.unwrap_err().code(), tonic::Code::Unauthenticated);

        // Valid ES256 JWS succeeds.
        client.ready().await.unwrap();
        let claims = make_claims("22222222-2222-4222-8222-222222222222", WRITE_SCOPE);
        let jws = issue_machine_jwt_from_pems(&claims, &sign_priv, None).unwrap();
        let mut jws_req = Request::new(mk_req("22222222-2222-4222-8222-222222222222"));
        jws_req.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {jws}")).unwrap(),
        );
        let resp = client
            .unary::<IngestEventRequest, IngestEventResponse, _>(
                jws_req,
                http::uri::PathAndQuery::from_static(INGEST_EVENT_PATH),
                ProstCodec::default(),
            )
            .await
            .expect("valid JWS must succeed")
            .into_inner();
        assert!(resp.accepted);

        // Valid nested JWS-in-JWE succeeds.
        client.ready().await.unwrap();
        let jwe = issue_machine_jwt_from_pems(&claims, &sign_priv, Some(&rec_pub)).unwrap();
        let mut jwe_req = Request::new(mk_req("22222222-2222-4222-8222-222222222222"));
        jwe_req.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {jwe}")).unwrap(),
        );
        let resp_jwe = client
            .unary::<IngestEventRequest, IngestEventResponse, _>(
                jwe_req,
                http::uri::PathAndQuery::from_static(INGEST_EVENT_PATH),
                ProstCodec::default(),
            )
            .await
            .expect("valid nested JWE must succeed")
            .into_inner();
        assert!(resp_jwe.accepted);

        // Cross-tenant metadata spoof fails PermissionDenied.
        client.ready().await.unwrap();
        let mut spoof_req = Request::new(mk_req("99999999-9999-4999-8999-999999999999"));
        spoof_req.metadata_mut().insert(
            "authorization",
            MetadataValue::try_from(format!("Bearer {jws}")).unwrap(),
        );
        let err = client
            .unary::<IngestEventRequest, IngestEventResponse, _>(
                spoof_req,
                http::uri::PathAndQuery::from_static(INGEST_EVENT_PATH),
                ProstCodec::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        server_task.abort();
    }
}

//! Hand-written `prost` messages and Tonic server/service bindings mirroring
//! `proto/webhooks/v1/webhooks.proto` 1:1 so workspace builds and Docker
//! images require no external `protoc` binary. Wire compatibility with Python
//! `grpcio`/`protobuf` is verified in integration tests.

use std::sync::Arc;

use tonic::codegen::{http, Body, BoxFuture, Context, InterceptedService, Poll, Service};
use tonic::server::{Grpc, NamedService, UnaryService};
use tonic::service::Interceptor;
use tonic::{Request, Response, Status};
use tonic_prost::ProstCodec;

/// Full gRPC service name matching `package nest.webhooks.v1; service WebhookDispatcherService`.
pub const SERVICE_NAME: &str = "nest.webhooks.v1.WebhookDispatcherService";
/// Full gRPC method path for `IngestEvent`.
pub const INGEST_EVENT_PATH: &str = "/nest.webhooks.v1.WebhookDispatcherService/IngestEvent";

/// Protobuf request message matching `nest.webhooks.v1.IngestEventRequest`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct IngestEventRequest {
    /// API contract version; must equal `"v1"`.
    #[prost(string, tag = "1")]
    pub api_version: String,
    /// Exact compact UTF-8 WH-01 JSON bytes authenticated by HMAC-SHA256.
    #[prost(bytes = "vec", tag = "2")]
    pub payload: Vec<u8>,
    /// Canonical lowercase non-nil UUID matching `payload.event_id`.
    #[prost(string, tag = "3")]
    pub event_id: String,
    /// Canonical lowercase non-nil UUID matching `payload.tenant_id` and JWT tenant.
    #[prost(string, tag = "4")]
    pub tenant_id: String,
}

/// Protobuf response message matching `nest.webhooks.v1.IngestEventResponse`.
#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct IngestEventResponse {
    /// True when the event was accepted onto the bounded dispatcher queue.
    #[prost(bool, tag = "1")]
    pub accepted: bool,
    /// Canonical lowercase UUID of the accepted event.
    #[prost(string, tag = "2")]
    pub event_id: String,
}

/// Server trait for `nest.webhooks.v1.WebhookDispatcherService`.
#[tonic::async_trait]
pub trait WebhookDispatcherService: Send + Sync + 'static {
    /// Validates and enqueues an exact WH-01 event payload for async delivery.
    async fn ingest_event(
        &self,
        request: Request<IngestEventRequest>,
    ) -> Result<Response<IngestEventResponse>, Status>;
}

/// Tonic gRPC server wrapper for [`WebhookDispatcherService`].
#[derive(Debug)]
pub struct WebhookDispatcherServiceServer<T> {
    inner: Arc<T>,
}

impl<T> Clone for WebhookDispatcherServiceServer<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T: WebhookDispatcherService> WebhookDispatcherServiceServer<T> {
    /// Wraps a service implementation in a Tonic server.
    pub fn new(inner: T) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Wraps a service implementation with a Tonic [`Interceptor`].
    pub fn with_interceptor<F>(inner: T, interceptor: F) -> InterceptedService<Self, F>
    where
        F: Interceptor,
    {
        InterceptedService::new(Self::new(inner), interceptor)
    }
}

impl<T> NamedService for WebhookDispatcherServiceServer<T> {
    const NAME: &'static str = SERVICE_NAME;
}

impl<T, B> Service<http::Request<B>> for WebhookDispatcherServiceServer<T>
where
    T: WebhookDispatcherService,
    B: Body + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync + 'static>> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        match req.uri().path() {
            INGEST_EVENT_PATH => {
                struct IngestEventSvc<T>(Arc<T>);

                impl<T: WebhookDispatcherService> UnaryService<IngestEventRequest> for IngestEventSvc<T> {
                    type Response = IngestEventResponse;
                    type Future = BoxFuture<Response<Self::Response>, Status>;

                    fn call(&mut self, request: Request<IngestEventRequest>) -> Self::Future {
                        let inner = Arc::clone(&self.0);
                        Box::pin(async move { inner.ingest_event(request).await })
                    }
                }

                let inner = Arc::clone(&self.inner);
                Box::pin(async move {
                    let method = IngestEventSvc(inner);
                    let codec = ProstCodec::default();
                    let mut grpc = Grpc::new(codec);
                    let res = grpc.unary(method, req).await;
                    Ok(res)
                })
            }
            _ => Box::pin(async move {
                Ok(
                    Status::unimplemented(format!("unknown gRPC method for {SERVICE_NAME}"))
                        .into_http(),
                )
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;

    #[test]
    fn request_and_response_prost_roundtrip() {
        let req = IngestEventRequest {
            api_version: "v1".to_string(),
            payload: br#"{"event_id":"11111111-1111-4111-8111-111111111111"}"#.to_vec(),
            event_id: "11111111-1111-4111-8111-111111111111".to_string(),
            tenant_id: "22222222-2222-4222-8222-222222222222".to_string(),
        };
        let encoded = req.encode_to_vec();
        // Verify proto3 field tag 1 (string, wire type 2 -> 0x0a) matches webhooks.proto.
        assert_eq!(encoded[0], 0x0a);
        let decoded = IngestEventRequest::decode(encoded.as_slice()).expect("decode req");
        assert_eq!(decoded, req);

        let resp = IngestEventResponse {
            accepted: true,
            event_id: req.event_id.clone(),
        };
        let resp_bytes = resp.encode_to_vec();
        // Verify proto3 field tag 1 (bool, wire type 0 -> 0x08).
        assert_eq!(resp_bytes[0], 0x08);
        let decoded_resp = IngestEventResponse::decode(resp_bytes.as_slice()).expect("decode resp");
        assert_eq!(decoded_resp, resp);
    }
}

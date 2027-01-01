//! Clean-room S3 REST/XML HTTP/1.1 surface (`PUT`, `GET`, `HEAD`, `DELETE`,
//! `ListObjectsV2`, Multipart Uploads, `RestoreObject`, `If-None-Match: *` CAS)
//! plus a reusable loopback [`S3TestServer`] helper for downstream crates (`nest-widecolumn`).

pub mod conditional;
pub mod sigv4_streaming;
pub mod xml_serde;

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::Arc;

use aws_lc_rs::digest::{self, SHA256};
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use nest_dataplane_proto::nest::dataplane::v1::StorageClass;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use uuid::Uuid;

use crate::archive::{RetentionMode, WormRetention};
use crate::error::{ObjectError, Result};
use crate::pipeline::{CallerContext, ObjectPipeline, PutObjectInput};
use crate::qos::TenantPk;
use crate::s3_http::conditional::ConditionalPreconditions;
use crate::s3_http::sigv4_streaming::{
    verify_request, CredentialStore, StreamingSigV4Decoder, TenantCredential,
};
use crate::s3_http::xml_serde::{
    parse_complete_multipart_xml, parse_restore_request_xml, render_complete_multipart_xml,
    render_error_xml, render_initiate_multipart_xml, render_list_objects_v2_xml, ListObjectEntry,
};

/// Authentication mode for the S3 HTTP gateway.
#[derive(Clone)]
pub enum S3AuthMode {
    /// Enforces AWS SigV4 (`AWS4-HMAC-SHA256` & `STREAMING-AWS4-HMAC-SHA256-PAYLOAD`)
    /// against `creds`.
    SigV4(Arc<dyn CredentialStore>),
    /// Accepts SigV4 when an `Authorization` header is present, or falls back to
    /// `default_caller` on loopback-only test servers (e.g. `SlateDB` local fencing tests).
    SigV4OrDefaultLoopback {
        /// Credential store used when `Authorization` header is provided.
        creds: Arc<dyn CredentialStore>,
        /// Fallback tenant identity for unsigned loopback test calls.
        default_caller: CallerContext,
    },
}

/// Shared state for [`handle_s3_request`] and [`start_s3_server`].
#[derive(Clone)]
pub struct S3HttpState {
    /// Underlying PQC object pipeline.
    pub pipeline: Arc<ObjectPipeline>,
    /// Authentication mode.
    pub auth: S3AuthMode,
}

impl S3HttpState {
    /// Creates an [`S3HttpState`] requiring valid SigV4 on every request.
    #[must_use]
    pub fn new_sigv4(pipeline: Arc<ObjectPipeline>, creds: Arc<dyn CredentialStore>) -> Self {
        Self {
            pipeline,
            auth: S3AuthMode::SigV4(creds),
        }
    }

    /// Creates an [`S3HttpState`] suitable for in-process loopback integration tests
    /// (verifies SigV4 if signed, otherwise uses `default_caller`).
    #[must_use]
    pub fn new_loopback_test(
        pipeline: Arc<ObjectPipeline>,
        creds: Arc<dyn CredentialStore>,
        default_caller: CallerContext,
    ) -> Self {
        Self {
            pipeline,
            auth: S3AuthMode::SigV4OrDefaultLoopback {
                creds,
                default_caller,
            },
        }
    }
}

/// Running loopback S3 HTTP/1.1 server handle with automatic graceful shutdown on drop.
pub struct S3TestServer {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl S3TestServer {
    /// Returns the bound loopback socket address (`127.0.0.1:<port>`).
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Returns the HTTP endpoint URL (`http://127.0.0.1:<port>`).
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Explicitly stops the server background task.
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for S3TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Starts a real in-process loopback S3 HTTP/1.1 server backed by `state`.
/// Reusable by Milestone 5 (`crates/nest-widecolumn`) for `SlateDB` `If-None-Match: *` fencing tests.
pub async fn start_s3_server(bind_addr: SocketAddr, state: S3HttpState) -> Result<S3TestServer> {
    let listener = TcpListener::bind(bind_addr).await?;
    let addr = listener.local_addr()?;
    let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                accepted = listener.accept() => {
                    let Ok((stream, _peer)) = accepted else {
                        break;
                    };
                    let io = TokioIo::new(stream);
                    let st = state.clone();
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let st = st.clone();
                            async move { Ok::<_, std::convert::Infallible>(handle_s3_request(req, &st).await) }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }
    });

    Ok(S3TestServer {
        addr,
        shutdown_tx: Some(shutdown_tx),
    })
}

/// Handles one incoming S3 REST/XML HTTP request and translates domain errors into
/// canonical S3 XML `<Error>` documents with exact HTTP status codes.
pub async fn handle_s3_request(
    req: Request<Incoming>,
    state: &S3HttpState,
) -> Response<Full<Bytes>> {
    let resource = req.uri().path().to_string();
    let request_id = Uuid::new_v4().to_string();
    match dispatch_s3_request(req, state).await {
        Ok(mut resp) => {
            if let Ok(hv) = HeaderValue::from_str(&request_id) {
                resp.headers_mut().insert("x-amz-request-id", hv);
            }
            resp
        }
        Err(err) => {
            let (status, code) = err.s3_status_and_code();
            let xml = render_error_xml(code, &err.to_string(), &resource, &request_id);
            let mut builder = Response::builder()
                .status(status)
                .header(http::header::CONTENT_TYPE, "application/xml")
                .header("x-amz-request-id", request_id);
            if let ObjectError::SlowDown { retry_after_secs } = err {
                builder = builder.header(http::header::RETRY_AFTER, retry_after_secs.to_string());
            }
            builder
                .body(Full::new(Bytes::from(xml)))
                .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
        }
    }
}

async fn dispatch_s3_request(
    req: Request<Incoming>,
    state: &S3HttpState,
) -> Result<Response<Full<Bytes>>> {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();

    let (caller, streaming_verifier) = authenticate_request(&method, &uri, &headers, &state.auth)?;
    let (bucket_name, key) = parse_bucket_and_key(uri.path())?;
    let bucket_uuid = bucket_name_to_uuid(caller.tenant_uuid, &bucket_name);
    let query = parse_query_params(uri.query());

    match (method.clone(), key.is_empty()) {
        (Method::GET, true) => {
            // ListObjectsV2
            let prefix = query.get("prefix").map(String::as_str).unwrap_or("");
            let delimiter = query.get("delimiter").map(String::as_str).unwrap_or("");
            let max_keys = query
                .get("max-keys")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(1000);
            let token = query.get("continuation-token").map(String::as_str);

            let list = state
                .pipeline
                .list_objects_v2(&caller, bucket_uuid, prefix, delimiter, max_keys, token)
                .await?;
            let entries: Vec<ListObjectEntry> = list
                .objects
                .into_iter()
                .map(|o| ListObjectEntry {
                    key: o.key,
                    last_modified: format_rfc3339_ms(o.last_modified_unix_ms),
                    etag: o.etag,
                    size: o.size_bytes,
                    storage_class: crate::pipeline::storage_class_label(o.storage_class)
                        .to_string(),
                })
                .collect();
            let xml = render_list_objects_v2_xml(
                &bucket_name,
                prefix,
                delimiter,
                max_keys,
                list.is_truncated,
                list.next_page_token.as_deref(),
                &entries,
                &list.common_prefixes,
            );
            build_xml_response(StatusCode::OK, xml)
        }
        (Method::POST, false) if query.contains_key("uploads") => {
            let content_type = header_str(&headers, http::header::CONTENT_TYPE)
                .unwrap_or("application/octet-stream")
                .to_string();
            let storage_class = parse_storage_class_header(&headers);
            let retention = parse_worm_headers(&headers)?;
            let user_metadata = extract_user_metadata(&headers);
            let upload_id = state
                .pipeline
                .create_multipart_upload(
                    &caller,
                    bucket_uuid,
                    bucket_name.clone(),
                    key.clone(),
                    content_type,
                    storage_class,
                    user_metadata,
                    retention,
                )
                .await?;
            let xml = render_initiate_multipart_xml(&bucket_name, &key, &upload_id);
            build_xml_response(StatusCode::OK, xml)
        }
        (Method::POST, false) if query.contains_key("restore") => {
            let raw = collect_body(req.into_body(), streaming_verifier).await?;
            let body_str = std::str::from_utf8(&raw)
                .map_err(|_| ObjectError::InvalidArgument("non-UTF8 RestoreRequest".into()))?;
            let days = parse_restore_request_xml(body_str)?;
            let (_, already) = state
                .pipeline
                .restore_archive_object(&caller, bucket_uuid, &key, days)
                .await?;
            let status = if already {
                StatusCode::OK
            } else {
                StatusCode::ACCEPTED
            };
            Response::builder()
                .status(status)
                .body(Full::new(Bytes::new()))
                .map_err(|e| ObjectError::Internal(e.to_string()))
        }
        (Method::POST, false) if query.contains_key("uploadId") => {
            let upload_id = query
                .get("uploadId")
                .cloned()
                .ok_or_else(|| ObjectError::InvalidArgument("missing uploadId".into()))?;
            let raw = collect_body(req.into_body(), streaming_verifier).await?;
            let body_str = std::str::from_utf8(&raw).map_err(|_| {
                ObjectError::InvalidArgument("non-UTF8 CompleteMultipartUpload".into())
            })?;
            let parts = parse_complete_multipart_xml(body_str)?;
            let if_none_match_star = header_str(&headers, http::header::IF_NONE_MATCH) == Some("*");
            let out = state
                .pipeline
                .complete_multipart_upload(&caller, &upload_id, &parts, if_none_match_star)
                .await?;
            let xml = render_complete_multipart_xml(
                &format!("/{bucket_name}/{key}"),
                &bucket_name,
                &key,
                &out.etag,
            );
            build_xml_response(StatusCode::OK, xml)
        }
        (Method::PUT, false)
            if query.contains_key("uploadId") && query.contains_key("partNumber") =>
        {
            let upload_id = query
                .get("uploadId")
                .cloned()
                .ok_or_else(|| ObjectError::InvalidArgument("missing uploadId".into()))?;
            let part_num = query
                .get("partNumber")
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or_else(|| ObjectError::InvalidArgument("invalid partNumber".into()))?;
            let body = collect_body(req.into_body(), streaming_verifier).await?;
            let etag = state
                .pipeline
                .upload_part(&caller, &upload_id, part_num, body)
                .await?;
            Response::builder()
                .status(StatusCode::OK)
                .header(http::header::ETAG, format!("\"{etag}\""))
                .body(Full::new(Bytes::new()))
                .map_err(|e| ObjectError::Internal(e.to_string()))
        }
        (Method::PUT, false) => {
            let content_type = header_str(&headers, http::header::CONTENT_TYPE)
                .unwrap_or("application/octet-stream")
                .to_string();
            let storage_class = parse_storage_class_header(&headers);
            let retention = parse_worm_headers(&headers)?;
            let user_metadata = extract_user_metadata(&headers);
            let expected_size_bytes = header_str(&headers, http::header::CONTENT_LENGTH)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let if_none_match_star = header_str(&headers, http::header::IF_NONE_MATCH) == Some("*");
            let if_match_etag = header_str(&headers, http::header::IF_MATCH)
                .map(|s| s.trim_matches('"').to_string());
            let coalesce_small_objects =
                header_str(&headers, "x-nest-coalesce-small") == Some("true");

            // Stream incoming HTTP body frames directly into ObjectPipeline without buffering whole body!
            let incoming = req.into_body();
            let plain_stream = incoming_to_plain_stream(incoming, streaming_verifier);
            let out = state
                .pipeline
                .put_object_stream(
                    &caller,
                    PutObjectInput {
                        bucket_uuid,
                        bucket_name,
                        key,
                        content_type,
                        user_metadata,
                        storage_class,
                        preconditions: ConditionalPreconditions {
                            if_none_match_star,
                            if_match_etag,
                        },
                        retention,
                        expected_size_bytes,
                        coalesce_small_objects,
                    },
                    plain_stream,
                )
                .await?;

            Response::builder()
                .status(StatusCode::OK)
                .header(http::header::ETAG, format!("\"{}\"", out.etag))
                .header("x-amz-version-id", out.version_id)
                .header(
                    "x-amz-storage-class",
                    crate::pipeline::storage_class_label(out.storage_class),
                )
                .body(Full::new(Bytes::new()))
                .map_err(|e| ObjectError::Internal(e.to_string()))
        }
        (Method::GET, false) => {
            let range = parse_range_header(&headers)?;
            let if_match = header_str(&headers, http::header::IF_MATCH);
            let (head, payload) = state
                .pipeline
                .get_object(&caller, bucket_uuid, &key, range, if_match)
                .await?;
            let status = if range.is_some() {
                StatusCode::PARTIAL_CONTENT
            } else {
                StatusCode::OK
            };
            let mut builder = Response::builder()
                .status(status)
                .header(http::header::ETAG, format!("\"{}\"", head.etag))
                .header(http::header::CONTENT_TYPE, head.content_type)
                .header(http::header::CONTENT_LENGTH, payload.len().to_string())
                .header("x-amz-version-id", head.version_id)
                .header(
                    "x-amz-storage-class",
                    crate::pipeline::storage_class_label(head.storage_class),
                );
            if let Some((start, _)) = range {
                let end_inc = start.saturating_add(payload.len().saturating_sub(1) as u64);
                builder = builder.header(
                    http::header::CONTENT_RANGE,
                    format!("bytes {start}-{end_inc}/{}", head.content_length),
                );
            }
            builder
                .body(Full::new(payload))
                .map_err(|e| ObjectError::Internal(e.to_string()))
        }
        (Method::HEAD, false) => {
            let head = state
                .pipeline
                .head_object(&caller, bucket_uuid, &key)
                .await?;
            Response::builder()
                .status(StatusCode::OK)
                .header(http::header::ETAG, format!("\"{}\"", head.etag))
                .header(http::header::CONTENT_TYPE, head.content_type)
                .header(
                    http::header::CONTENT_LENGTH,
                    head.content_length.to_string(),
                )
                .header("x-amz-version-id", head.version_id)
                .header(
                    "x-amz-storage-class",
                    crate::pipeline::storage_class_label(head.storage_class),
                )
                .body(Full::new(Bytes::new()))
                .map_err(|e| ObjectError::Internal(e.to_string()))
        }
        (Method::DELETE, false) if query.contains_key("uploadId") => {
            let upload_id = query
                .get("uploadId")
                .cloned()
                .ok_or_else(|| ObjectError::InvalidArgument("missing uploadId".into()))?;
            let _ = state
                .pipeline
                .abort_multipart_upload(&caller, &upload_id)
                .await?;
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(Full::new(Bytes::new()))
                .map_err(|e| ObjectError::Internal(e.to_string()))
        }
        (Method::DELETE, false) => {
            let bypass = header_str(&headers, "x-amz-bypass-governance-retention") == Some("true");
            let (_, marker) = state
                .pipeline
                .delete_object(&caller, bucket_uuid, &key, bypass)
                .await?;
            let mut builder = Response::builder().status(StatusCode::NO_CONTENT);
            if !marker.is_empty() {
                builder = builder.header("x-amz-version-id", marker);
            }
            builder
                .body(Full::new(Bytes::new()))
                .map_err(|e| ObjectError::Internal(e.to_string()))
        }
        _ => Err(ObjectError::InvalidArgument(format!(
            "unsupported S3 request {} {}",
            method,
            uri.path()
        ))),
    }
}

fn authenticate_request(
    method: &Method,
    uri: &http::Uri,
    headers: &HeaderMap,
    auth: &S3AuthMode,
) -> Result<(CallerContext, Option<StreamingSigV4Decoder>)> {
    match auth {
        S3AuthMode::SigV4(creds) => {
            let verified = verify_request(method, uri, headers, creds.as_ref())?;
            let dec = if verified.is_streaming_payload {
                Some(StreamingSigV4Decoder::from_verified(&verified))
            } else {
                None
            };
            Ok((caller_from_credential(&verified.credential), dec))
        }
        S3AuthMode::SigV4OrDefaultLoopback {
            creds,
            default_caller,
        } => {
            if headers.contains_key(http::header::AUTHORIZATION) {
                let verified = verify_request(method, uri, headers, creds.as_ref())?;
                let dec = if verified.is_streaming_payload {
                    Some(StreamingSigV4Decoder::from_verified(&verified))
                } else {
                    None
                };
                Ok((caller_from_credential(&verified.credential), dec))
            } else {
                Ok((default_caller.clone(), None))
            }
        }
    }
}

fn caller_from_credential(cred: &TenantCredential) -> CallerContext {
    CallerContext::tier1(cred.tenant_uuid, TenantPk(cred.tenant_pk))
}

fn incoming_to_plain_stream(
    mut incoming: Incoming,
    mut streaming_verifier: Option<StreamingSigV4Decoder>,
) -> crate::pipeline::PlainChunkStream {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes>>(4);
    tokio::spawn(async move {
        while let Some(frame_res) = incoming.frame().await {
            match frame_res {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data() {
                        if let Some(dec) = &mut streaming_verifier {
                            match dec.feed(&data) {
                                Ok(chunks) => {
                                    for c in chunks {
                                        if tx.send(Ok(c)).await.is_err() {
                                            return;
                                        }
                                    }
                                }
                                Err(e) => {
                                    let _ = tx.send(Err(e)).await;
                                    return;
                                }
                            }
                        } else if !data.is_empty() && tx.send(Ok(data)).await.is_err() {
                            return;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx
                        .send(Err(ObjectError::Upstream(format!(
                            "HTTP body stream error: {e}"
                        ))))
                        .await;
                    return;
                }
            }
        }
        if let Some(dec) = streaming_verifier {
            if let Err(e) = dec.finish() {
                let _ = tx.send(Err(e)).await;
            }
        }
    });
    Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
}

async fn collect_body(
    incoming: Incoming,
    streaming_verifier: Option<StreamingSigV4Decoder>,
) -> Result<Bytes> {
    let raw = incoming
        .collect()
        .await
        .map_err(|e| ObjectError::Upstream(format!("read HTTP body: {e}")))?
        .to_bytes();
    if let Some(mut dec) = streaming_verifier {
        let chunks = dec.feed(&raw)?;
        dec.finish()?;
        let mut out = bytes::BytesMut::new();
        for c in chunks {
            out.extend_from_slice(&c);
        }
        Ok(out.freeze())
    } else {
        Ok(raw)
    }
}

/// Deterministically maps an S3 bucket path segment to a `Uuid`: parses directly
/// if already a valid UUID, otherwise derives a stable UUID from `(tenant_uuid, bucket_name)`.
#[must_use]
pub fn bucket_name_to_uuid(tenant_uuid: Uuid, bucket_name: &str) -> Uuid {
    if let Ok(u) = Uuid::parse_str(bucket_name) {
        return u;
    }
    let mut ctx = digest::Context::new(&SHA256);
    ctx.update(b"nest-bucket-uuid-v1\0");
    ctx.update(tenant_uuid.as_bytes());
    ctx.update(bucket_name.as_bytes());
    let d = ctx.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&d.as_ref()[..16]);
    bytes[6] = (bytes[6] & 0x0F) | 0x50;
    bytes[8] = (bytes[8] & 0x3F) | 0x80;
    Uuid::from_bytes(bytes)
}

fn parse_bucket_and_key(path: &str) -> Result<(String, String)> {
    let trimmed = path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(ObjectError::NoSuchBucket("empty bucket path".into()));
    }
    match trimmed.split_once('/') {
        Some((bucket, key)) => Ok((bucket.to_string(), key.to_string())),
        None => Ok((trimmed.to_string(), String::new())),
    }
}

fn parse_query_params(raw: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(q) = raw else {
        return map;
    };
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(
                    sigv4_streaming::percent_decode(k),
                    sigv4_streaming::percent_decode(v),
                );
            }
            None => {
                map.insert(sigv4_streaming::percent_decode(pair), String::new());
            }
        }
    }
    map
}

fn header_str(headers: &HeaderMap, name: impl http::header::AsHeaderName) -> Option<&str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

fn parse_storage_class_header(headers: &HeaderMap) -> StorageClass {
    match header_str(headers, "x-amz-storage-class") {
        Some(v) if v.eq_ignore_ascii_case("ARCHIVE") => StorageClass::Archive,
        _ => StorageClass::Standard,
    }
}

fn parse_worm_headers(headers: &HeaderMap) -> Result<WormRetention> {
    let mode = match header_str(headers, "x-amz-object-lock-mode") {
        Some(v) if v.eq_ignore_ascii_case("GOVERNANCE") => RetentionMode::Governance,
        Some(v) if v.eq_ignore_ascii_case("COMPLIANCE") => RetentionMode::Compliance,
        Some(other) => {
            return Err(ObjectError::InvalidArgument(format!(
                "invalid x-amz-object-lock-mode {other:?}"
            )));
        }
        None => RetentionMode::None,
    };
    let retain_until_unix_ms = match header_str(headers, "x-amz-object-lock-retain-until-date") {
        Some(raw) => raw.parse::<i64>().map_err(|_| {
            ObjectError::InvalidArgument(format!(
                "invalid x-amz-object-lock-retain-until-date {raw:?} (expected unix ms)"
            ))
        })?,
        None => 0,
    };
    let legal_hold = matches!(
        header_str(headers, "x-amz-object-lock-legal-hold"),
        Some(v) if v.eq_ignore_ascii_case("ON") || v.eq_ignore_ascii_case("true")
    );
    Ok(WormRetention {
        mode,
        retain_until_unix_ms,
        legal_hold,
    })
}

fn extract_user_metadata(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if let Some(suffix) = k.as_str().strip_prefix("x-amz-meta-") {
            if let Ok(s) = v.to_str() {
                out.insert(suffix.to_string(), s.to_string());
            }
        }
    }
    out
}

fn parse_range_header(headers: &HeaderMap) -> Result<Option<(u64, Option<u64>)>> {
    let Some(raw) = header_str(headers, http::header::RANGE) else {
        return Ok(None);
    };
    let spec = raw.strip_prefix("bytes=").ok_or_else(|| {
        ObjectError::InvalidRange(format!("Range header must start with bytes=: {raw}"))
    })?;
    let (start_s, end_s) = spec
        .split_once('-')
        .ok_or_else(|| ObjectError::InvalidRange(format!("malformed Range header: {raw}")))?;
    let start = start_s
        .parse::<u64>()
        .map_err(|_| ObjectError::InvalidRange(format!("invalid Range start: {raw}")))?;
    let end = if end_s.is_empty() {
        None
    } else {
        Some(
            end_s
                .parse::<u64>()
                .map_err(|_| ObjectError::InvalidRange(format!("invalid Range end: {raw}")))?,
        )
    };
    Ok(Some((start, end)))
}

fn build_xml_response(status: StatusCode, xml: String) -> Result<Response<Full<Bytes>>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/xml")
        .body(Full::new(Bytes::from(xml)))
        .map_err(|e| ObjectError::Internal(e.to_string()))
}

fn format_rfc3339_ms(unix_ms: i64) -> String {
    let secs = unix_ms / 1000;
    time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|dt| {
            dt.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

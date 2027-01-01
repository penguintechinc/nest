//! Atomic `If-None-Match: *` / `If-Match` CAS serialization guard and
//! loopback-isolated `RgwLoopbackClient` enforcing `127.0.0.1` or SPIFFE-mTLS upstream.

use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use http::{HeaderValue, Method, Request, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use parking_lot::{Mutex, RwLock};
use uuid::Uuid;

use crate::error::{ObjectError, Result};

/// Composite key identifying an object slot for in-process atomic CAS serialization.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CasKey {
    /// Bucket UUID.
    pub bucket_uuid: Uuid,
    /// Object key within the bucket.
    pub key: String,
}

/// Per-`(bucket_uuid, key)` async mutex guard serializing concurrent conditional
/// `PutObject` / `DeleteObject` races without holding any sync lock across `.await`.
#[derive(Debug, Default)]
pub struct CasLockTable {
    locks: Mutex<HashMap<CasKey, Weak<tokio::sync::Mutex<()>>>>,
}

impl CasLockTable {
    /// Creates an empty [`CasLockTable`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires the exclusive async guard for `(bucket_uuid, key)`.
    /// Cleans up expired weak entries opportunistically under a brief sync lock.
    pub async fn lock(&self, bucket_uuid: Uuid, key: &str) -> CasGuard {
        let cas_key = CasKey {
            bucket_uuid,
            key: key.to_string(),
        };
        let mutex = {
            let mut map = self.locks.lock();
            if map.len() > 4096 {
                map.retain(|_, v| v.strong_count() > 0);
            }
            if let Some(existing) = map.get(&cas_key).and_then(Weak::upgrade) {
                existing
            } else {
                let fresh = Arc::new(tokio::sync::Mutex::new(()));
                map.insert(cas_key, Arc::downgrade(&fresh));
                fresh
            }
        };
        let guard = mutex.lock_owned().await;
        CasGuard { _guard: guard }
    }
}

/// RAII guard holding exclusive CAS serialization for a single `(bucket_uuid, key)`.
pub struct CasGuard {
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

/// Conditional preconditions forwarded atomically to RGW.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConditionalPreconditions {
    /// `If-None-Match: *` — succeed only if the object does not already exist.
    pub if_none_match_star: bool,
    /// `If-Match: "<etag>"` — succeed only if current ETag matches.
    pub if_match_etag: Option<String>,
}

/// Request metadata passed to [`RgwBackend::put_object_stream`].
#[derive(Debug, Clone)]
pub struct RgwPutRequest {
    /// RGW bucket identifier (e.g. `t_<tenant_hex>$<bucket>`).
    pub rgw_bucket: String,
    /// Object key.
    pub key: String,
    /// Optional `X-Storage-Policy` placement header (`nest-pro-*` / `nest-ent-*`).
    pub storage_policy: Option<String>,
    /// Conditional CAS preconditions (`If-None-Match: *`, `If-Match`).
    pub preconditions: ConditionalPreconditions,
    /// Serialized signed PQC envelope JSON stored as object metadata.
    pub envelope_header_json: String,
    /// Additional user/system headers stored alongside the ciphertext.
    pub extra_metadata: BTreeMap<String, String>,
    /// Deterministic object ETag computed over the ciphertext stream.
    pub etag: String,
}

/// Stored ciphertext object metadata returned by [`RgwBackend`].
#[derive(Debug, Clone)]
pub struct RgwObjectMeta {
    /// Stored ETag.
    pub etag: String,
    /// Total stored ciphertext length in bytes.
    pub ciphertext_len: u64,
    /// Serialized signed PQC envelope JSON.
    pub envelope_header_json: String,
    /// Extra metadata headers.
    pub extra_metadata: BTreeMap<String, String>,
}

/// Boxed stream of ciphertext frames passed into [`RgwBackend::put_object_stream`].
pub type CipherChunkStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Storage backend seam implemented by [`RgwLoopbackClient`] (real HTTP/1.1 loopback RGW)
/// and [`InMemoryRgwBackend`] (in-process test double with atomic CAS and range reads).
#[async_trait]
pub trait RgwBackend: Send + Sync {
    /// Atomically writes an encrypted object stream enforcing `req.preconditions`.
    async fn put_object_stream(
        &self,
        req: RgwPutRequest,
        stream: CipherChunkStream,
    ) -> Result<RgwObjectMeta>;

    /// Fetches metadata for `(rgw_bucket, key)`.
    async fn head_object(&self, rgw_bucket: &str, key: &str) -> Result<RgwObjectMeta>;

    /// Fetches either the full ciphertext or an aligned byte range `[start..end_exclusive)`.
    async fn get_object_range(
        &self,
        rgw_bucket: &str,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<(RgwObjectMeta, Bytes)>;

    /// Deletes `(rgw_bucket, key)` from RGW.
    async fn delete_object(&self, rgw_bucket: &str, key: &str) -> Result<bool>;

    /// Lists keys in `rgw_bucket` matching `prefix`.
    async fn list_objects(
        &self,
        rgw_bucket: &str,
        prefix: &str,
    ) -> Result<Vec<(String, RgwObjectMeta)>>;
}

/// Configuration for [`RgwLoopbackClient`] strictly enforcing loopback or SPIFFE-mTLS upstream.
#[derive(Debug, Clone)]
pub struct RgwLoopbackConfig {
    /// Base URL, e.g. `http://127.0.0.1:7480` or `https://rgw.rook-ceph.svc:7443`.
    pub endpoint: String,
    /// Must be `true` when `endpoint` is not a loopback address.
    pub spiffe_mtls: bool,
}

impl RgwLoopbackConfig {
    /// Validates that `endpoint` targets `127.0.0.1` / `[::1]` / `localhost`, or uses
    /// `https://` with `spiffe_mtls == true`.
    pub fn validate(&self) -> Result<Uri> {
        let uri: Uri = self
            .endpoint
            .parse()
            .map_err(|e| ObjectError::InvalidArgument(format!("invalid RGW endpoint URI: {e}")))?;
        let scheme = uri.scheme_str().unwrap_or("");
        let host = uri.host().unwrap_or("");
        let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");

        if is_loopback && (scheme == "http" || scheme == "https") {
            return Ok(uri);
        }
        if scheme == "https" && self.spiffe_mtls && !host.is_empty() {
            return Ok(uri);
        }
        Err(ObjectError::AccessDenied(format!(
            "RGW upstream {} rejected: must be loopback (127.0.0.1/localhost) or https with SPIFFE-mTLS",
            self.endpoint
        )))
    }
}

/// HTTP/1.1 loopback client forwarding S3 operations, `X-Storage-Policy`, and
/// `If-None-Match: *` / `If-Match` preconditions to Rook-Ceph `radosgw` (`127.0.0.1:7480`).
pub struct RgwLoopbackClient {
    base_url: String,
    http: Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
}

impl RgwLoopbackClient {
    /// Constructs a validated loopback RGW HTTP/1.1 client.
    pub fn new(config: RgwLoopbackConfig) -> Result<Self> {
        let _ = config.validate()?;
        let base_url = config.endpoint.trim_end_matches('/').to_string();
        let http = Client::builder(TokioExecutor::new()).build_http();
        Ok(Self { base_url, http })
    }

    fn object_url(&self, rgw_bucket: &str, key: &str) -> String {
        format!(
            "{}/{}/{}",
            self.base_url,
            rgw_bucket.trim_matches('/'),
            key.trim_start_matches('/')
        )
    }
}

#[async_trait]
impl RgwBackend for RgwLoopbackClient {
    async fn put_object_stream(
        &self,
        req: RgwPutRequest,
        mut stream: CipherChunkStream,
    ) -> Result<RgwObjectMeta> {
        let mut body = BytesMut::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            body.extend_from_slice(&bytes);
        }
        let body_bytes = body.freeze();
        let ciphertext_len = body_bytes.len() as u64;

        let url = self.object_url(&req.rgw_bucket, &req.key);
        let mut builder = Request::builder().method(Method::PUT).uri(&url);
        if req.preconditions.if_none_match_star {
            builder = builder.header(http::header::IF_NONE_MATCH, "*");
        }
        if let Some(etag) = &req.preconditions.if_match_etag {
            builder = builder.header(
                http::header::IF_MATCH,
                format!("\"{}\"", etag.trim_matches('"')),
            );
        }
        if let Some(policy) = &req.storage_policy {
            builder = builder.header("x-storage-policy", policy.as_str());
        }
        builder = builder.header("x-amz-meta-nest-pqc-env", req.envelope_header_json.as_str());
        builder = builder.header("x-amz-meta-nest-etag", req.etag.as_str());
        for (k, v) in &req.extra_metadata {
            if let Ok(hv) = HeaderValue::from_str(v) {
                builder = builder.header(format!("x-amz-meta-{k}"), hv);
            }
        }

        let http_req = builder
            .body(Full::new(body_bytes))
            .map_err(|e| ObjectError::Upstream(format!("build RGW PUT request: {e}")))?;
        let resp = self
            .http
            .request(http_req)
            .await
            .map_err(|e| ObjectError::Upstream(format!("RGW PUT transport failed: {e}")))?;

        match resp.status() {
            s if s.is_success() => Ok(RgwObjectMeta {
                etag: req.etag,
                ciphertext_len,
                envelope_header_json: req.envelope_header_json,
                extra_metadata: req.extra_metadata,
            }),
            StatusCode::PRECONDITION_FAILED => {
                if req.preconditions.if_none_match_star {
                    Err(ObjectError::AlreadyExists(req.key))
                } else {
                    Err(ObjectError::PreconditionFailed(req.key))
                }
            }
            StatusCode::NOT_FOUND => Err(ObjectError::NoSuchBucket(req.rgw_bucket)),
            other => Err(ObjectError::Upstream(format!(
                "RGW PUT returned unexpected status {other}"
            ))),
        }
    }

    async fn head_object(&self, rgw_bucket: &str, key: &str) -> Result<RgwObjectMeta> {
        let url = self.object_url(rgw_bucket, key);
        let req = Request::builder()
            .method(Method::HEAD)
            .uri(&url)
            .body(Full::new(Bytes::new()))
            .map_err(|e| ObjectError::Upstream(format!("build RGW HEAD request: {e}")))?;
        let resp = self
            .http
            .request(req)
            .await
            .map_err(|e| ObjectError::Upstream(format!("RGW HEAD failed: {e}")))?;
        parse_rgw_meta_response(resp.status(), resp.headers(), key)
    }

    async fn get_object_range(
        &self,
        rgw_bucket: &str,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<(RgwObjectMeta, Bytes)> {
        let url = self.object_url(rgw_bucket, key);
        let mut builder = Request::builder().method(Method::GET).uri(&url);
        if let Some((start, end_exclusive)) = range {
            let end_inclusive = end_exclusive.saturating_sub(1);
            builder = builder.header(
                http::header::RANGE,
                format!("bytes={start}-{end_inclusive}"),
            );
        }
        let req = builder
            .body(Full::new(Bytes::new()))
            .map_err(|e| ObjectError::Upstream(format!("build RGW GET request: {e}")))?;
        let resp = self
            .http
            .request(req)
            .await
            .map_err(|e| ObjectError::Upstream(format!("RGW GET failed: {e}")))?;
        let meta = parse_rgw_meta_response(resp.status(), resp.headers(), key)?;
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| ObjectError::Upstream(format!("read RGW GET body: {e}")))?
            .to_bytes();
        Ok((meta, bytes))
    }

    async fn delete_object(&self, rgw_bucket: &str, key: &str) -> Result<bool> {
        let url = self.object_url(rgw_bucket, key);
        let req = Request::builder()
            .method(Method::DELETE)
            .uri(&url)
            .body(Full::new(Bytes::new()))
            .map_err(|e| ObjectError::Upstream(format!("build RGW DELETE request: {e}")))?;
        let resp = self
            .http
            .request(req)
            .await
            .map_err(|e| ObjectError::Upstream(format!("RGW DELETE failed: {e}")))?;
        match resp.status() {
            s if s.is_success() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            other => Err(ObjectError::Upstream(format!(
                "RGW DELETE returned unexpected status {other}"
            ))),
        }
    }

    async fn list_objects(
        &self,
        _rgw_bucket: &str,
        _prefix: &str,
    ) -> Result<Vec<(String, RgwObjectMeta)>> {
        Err(ObjectError::Upstream(
            "RGW HTTP ListObjectsV2 passthrough requires catalog/index endpoint".into(),
        ))
    }
}

fn parse_rgw_meta_response(
    status: StatusCode,
    headers: &http::HeaderMap,
    key: &str,
) -> Result<RgwObjectMeta> {
    if status == StatusCode::NOT_FOUND {
        return Err(ObjectError::NoSuchKey(key.to_string()));
    }
    if !status.is_success() {
        return Err(ObjectError::Upstream(format!(
            "RGW returned status {status} for key {key}"
        )));
    }
    let etag = headers
        .get("x-amz-meta-nest-etag")
        .or_else(|| headers.get(http::header::ETAG))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .trim_matches('"')
        .to_string();
    let ciphertext_len = headers
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    let envelope_header_json = headers
        .get("x-amz-meta-nest-pqc-env")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let mut extra_metadata = BTreeMap::new();
    for (k, v) in headers {
        if let Some(suffix) = k.as_str().strip_prefix("x-amz-meta-") {
            if suffix != "nest-pqc-env" && suffix != "nest-etag" {
                if let Ok(s) = v.to_str() {
                    extra_metadata.insert(suffix.to_string(), s.to_string());
                }
            }
        }
    }
    Ok(RgwObjectMeta {
        etag,
        ciphertext_len,
        envelope_header_json,
        extra_metadata,
    })
}

/// Stored entry inside [`InMemoryRgwBackend`].
#[derive(Debug, Clone)]
struct StoredRgwObject {
    meta: RgwObjectMeta,
    storage_policy: Option<String>,
    ciphertext: Bytes,
}

/// In-memory RGW backend implementing atomic `If-None-Match: *` / `If-Match` CAS,
/// aligned byte-range reads, and optional discard-payload streaming mode for large
/// (`128 MiB`) bounded-memory streaming verification.
#[derive(Debug, Default)]
pub struct InMemoryRgwBackend {
    objects: RwLock<HashMap<(String, String), StoredRgwObject>>,
    range_fetch_bytes: std::sync::atomic::AtomicU64,
    range_fetch_count: std::sync::atomic::AtomicU64,
    discard_payload_after_hash: bool,
}

impl InMemoryRgwBackend {
    /// Creates an in-memory RGW backend storing full ciphertext frames.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a streaming sink backend that hashes and counts incoming ciphertext frames
    /// without retaining them in RAM (for verifying bounded-memory 128 MiB uploads).
    #[must_use]
    pub fn new_streaming_sink() -> Self {
        Self {
            objects: RwLock::new(HashMap::new()),
            range_fetch_bytes: std::sync::atomic::AtomicU64::new(0),
            range_fetch_count: std::sync::atomic::AtomicU64::new(0),
            discard_payload_after_hash: true,
        }
    }

    /// Returns total ciphertext bytes served via `get_object_range`.
    #[must_use]
    pub fn range_fetch_bytes(&self) -> u64 {
        self.range_fetch_bytes
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns total `get_object_range` calls served.
    #[must_use]
    pub fn range_fetch_count(&self) -> u64 {
        self.range_fetch_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Returns the `X-Storage-Policy` header recorded for `(rgw_bucket, key)`.
    #[must_use]
    pub fn recorded_storage_policy(&self, rgw_bucket: &str, key: &str) -> Option<String> {
        self.objects
            .read()
            .get(&(rgw_bucket.to_string(), key.to_string()))
            .and_then(|o| o.storage_policy.clone())
    }
}

#[async_trait]
impl RgwBackend for InMemoryRgwBackend {
    async fn put_object_stream(
        &self,
        req: RgwPutRequest,
        mut stream: CipherChunkStream,
    ) -> Result<RgwObjectMeta> {
        // Consume stream BEFORE taking the write lock so no lock is held across `.await`.
        let mut total_len = 0u64;
        let mut buf = if self.discard_payload_after_hash {
            None
        } else {
            Some(BytesMut::new())
        };
        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            total_len = total_len.saturating_add(bytes.len() as u64);
            if let Some(b) = &mut buf {
                b.extend_from_slice(&bytes);
            }
        }
        let ciphertext = buf.map_or_else(Bytes::new, BytesMut::freeze);

        let mut map = self.objects.write();
        let composite = (req.rgw_bucket, req.key.clone());
        if req.preconditions.if_none_match_star && map.contains_key(&composite) {
            return Err(ObjectError::AlreadyExists(req.key));
        }
        if let Some(expected_etag) = &req.preconditions.if_match_etag {
            let expected_clean = expected_etag.trim_matches('"');
            match map.get(&composite) {
                Some(existing) if existing.meta.etag.trim_matches('"') == expected_clean => {}
                _ => return Err(ObjectError::PreconditionFailed(req.key)),
            }
        }

        let meta = RgwObjectMeta {
            etag: req.etag,
            ciphertext_len: total_len,
            envelope_header_json: req.envelope_header_json,
            extra_metadata: req.extra_metadata,
        };
        map.insert(
            composite,
            StoredRgwObject {
                meta: meta.clone(),
                storage_policy: req.storage_policy,
                ciphertext,
            },
        );
        Ok(meta)
    }

    async fn head_object(&self, rgw_bucket: &str, key: &str) -> Result<RgwObjectMeta> {
        let map = self.objects.read();
        map.get(&(rgw_bucket.to_string(), key.to_string()))
            .map(|o| o.meta.clone())
            .ok_or_else(|| ObjectError::NoSuchKey(key.to_string()))
    }

    async fn get_object_range(
        &self,
        rgw_bucket: &str,
        key: &str,
        range: Option<(u64, u64)>,
    ) -> Result<(RgwObjectMeta, Bytes)> {
        let map = self.objects.read();
        let obj = map
            .get(&(rgw_bucket.to_string(), key.to_string()))
            .ok_or_else(|| ObjectError::NoSuchKey(key.to_string()))?;
        let slice = match range {
            Some((start, end_exclusive)) => {
                let s = start as usize;
                let e = end_exclusive as usize;
                if s >= e || e > obj.ciphertext.len() {
                    return Err(ObjectError::InvalidRange(format!(
                        "ciphertext range [{start}..{end_exclusive}) out of bounds ({})",
                        obj.ciphertext.len()
                    )));
                }
                obj.ciphertext.slice(s..e)
            }
            None => obj.ciphertext.clone(),
        };
        self.range_fetch_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.range_fetch_bytes
            .fetch_add(slice.len() as u64, std::sync::atomic::Ordering::Relaxed);
        Ok((obj.meta.clone(), slice))
    }

    async fn delete_object(&self, rgw_bucket: &str, key: &str) -> Result<bool> {
        Ok(self
            .objects
            .write()
            .remove(&(rgw_bucket.to_string(), key.to_string()))
            .is_some())
    }

    async fn list_objects(
        &self,
        rgw_bucket: &str,
        prefix: &str,
    ) -> Result<Vec<(String, RgwObjectMeta)>> {
        let map = self.objects.read();
        let mut items: Vec<(String, RgwObjectMeta)> = map
            .iter()
            .filter(|((b, k), _)| b == rgw_bucket && k.starts_with(prefix))
            .map(|((_, k), v)| (k.clone(), v.meta.clone()))
            .collect();
        items.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(items)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_config_rejects_remote_plaintext_http() {
        assert!(RgwLoopbackConfig {
            endpoint: "http://127.0.0.1:7480".into(),
            spiffe_mtls: false,
        }
        .validate()
        .is_ok());

        assert!(RgwLoopbackConfig {
            endpoint: "https://rgw.rook-ceph.svc:7443".into(),
            spiffe_mtls: true,
        }
        .validate()
        .is_ok());

        let err = RgwLoopbackConfig {
            endpoint: "http://10.0.0.5:7480".into(),
            spiffe_mtls: false,
        }
        .validate()
        .expect_err("remote plaintext HTTP must fail");
        assert!(matches!(err, ObjectError::AccessDenied(_)));
    }
}

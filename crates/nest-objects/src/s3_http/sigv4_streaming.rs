//! Clean-room AWS SigV4 (`AWS4-HMAC-SHA256`) and chunked streaming payload
//! (`STREAMING-AWS4-HMAC-SHA256-PAYLOAD`) verifier using constant-time `aws-lc-rs`
//! comparisons. Implemented directly from the public AWS SigV4 specification.

use std::collections::{BTreeMap, HashMap};

use aws_lc_rs::constant_time::verify_slices_are_equal;
use aws_lc_rs::digest::{self, SHA256};
use aws_lc_rs::hmac;
use bytes::{Bytes, BytesMut};
use http::{HeaderMap, Method, Uri};
use parking_lot::RwLock;
use uuid::Uuid;

use crate::error::{ObjectError, Result};

/// Standard SigV4 signing algorithm identifier.
pub const AWS4_ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// Streaming chunked payload algorithm identifier.
pub const AWS4_STREAMING_PAYLOAD: &str = "STREAMING-AWS4-HMAC-SHA256-PAYLOAD";

/// Unsigned payload sentinel header value.
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";

/// Hex-encoded SHA-256 of the empty byte slice.
pub const EMPTY_SHA256_HEX: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Authenticated tenant credential resolved from an S3 access key ID.
#[derive(Debug, Clone)]
pub struct TenantCredential {
    /// S3 access key ID (`AKIA...` or STS `NSTS...`).
    pub access_key_id: String,
    /// Corresponding secret access key.
    pub secret_access_key: String,
    /// Optional STS session token required when present.
    pub session_token: Option<String>,
    /// Canonical tenant UUID (`public_id`).
    pub tenant_uuid: Uuid,
    /// Numeric hot-path tenant PK for QoS scheduling.
    pub tenant_pk: u64,
    /// Optional team/OU UUID.
    pub team_uuid: Option<Uuid>,
    /// Caller principal UUID.
    pub principal_uuid: Uuid,
}

/// Credential resolver mapping S3 access key IDs to [`TenantCredential`] entries.
pub trait CredentialStore: Send + Sync {
    /// Looks up the active credential for `access_key_id`.
    fn resolve(&self, access_key_id: &str) -> Option<TenantCredential>;
}

/// Thread-safe in-memory [`CredentialStore`] for local gateways and integration tests.
#[derive(Debug, Default)]
pub struct InMemoryCredentialStore {
    creds: RwLock<HashMap<String, TenantCredential>>,
}

impl InMemoryCredentialStore {
    /// Creates an empty in-memory credential store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a [`TenantCredential`].
    pub fn insert(&self, cred: TenantCredential) {
        self.creds.write().insert(cred.access_key_id.clone(), cred);
    }
}

impl CredentialStore for InMemoryCredentialStore {
    fn resolve(&self, access_key_id: &str) -> Option<TenantCredential> {
        self.creds.read().get(access_key_id).cloned()
    }
}

/// Parsed fields from an `Authorization: AWS4-HMAC-SHA256 ...` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSigV4Auth {
    /// Access key ID extracted from `Credential=<ak>/<date>/<region>/<service>/aws4_request`.
    pub access_key_id: String,
    /// Eight-digit UTC date (`YYYYMMDD`).
    pub date_stamp: String,
    /// AWS signing region (e.g. `us-east-1`).
    pub region: String,
    /// AWS signing service (e.g. `s3`).
    pub service: String,
    /// Lowercased, semicolon-delimited signed header names in order.
    pub signed_headers: Vec<String>,
    /// Lowercase hex-encoded 32-byte HMAC-SHA256 signature.
    pub signature_hex: String,
}

/// Result of authenticating an incoming S3 HTTP request via SigV4.
#[derive(Debug, Clone)]
pub struct VerifiedSigV4 {
    /// Authenticated tenant identity.
    pub credential: TenantCredential,
    /// Signing timestamp (`x-amz-date`, e.g. `20261224T120000Z`).
    pub amz_date: String,
    /// Credential scope (`<date>/<region>/<service>/aws4_request`).
    pub scope: String,
    /// 32-byte derived signing key for chained chunk verification.
    pub signing_key: [u8; 32],
    /// Verified seed signature hex from the HTTP `Authorization` header.
    pub seed_signature_hex: String,
    /// True when `x-amz-content-sha256 == STREAMING-AWS4-HMAC-SHA256-PAYLOAD`.
    pub is_streaming_payload: bool,
}

/// Computes lowercase hex-encoded SHA-256 of `data`.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(digest::digest(&SHA256, data).as_ref())
}

/// Computes HMAC-SHA256(key, msg) as a 32-byte array.
#[must_use]
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&k, msg);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Derives the SigV4 signing key: `HMAC(HMAC(HMAC(HMAC("AWS4"+secret, date), region), service), "aws4_request")`.
#[must_use]
pub fn derive_signing_key(
    secret_access_key: &str,
    date_stamp: &str,
    region: &str,
    service: &str,
) -> [u8; 32] {
    let mut k_secret = Vec::with_capacity(4 + secret_access_key.len());
    k_secret.extend_from_slice(b"AWS4");
    k_secret.extend_from_slice(secret_access_key.as_bytes());
    let k_date = hmac_sha256(&k_secret, date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, service.as_bytes());
    hmac_sha256(&k_service, b"aws4_request")
}

/// Parses an `Authorization` header carrying `AWS4-HMAC-SHA256`.
pub fn parse_authorization_header(header_value: &str) -> Result<ParsedSigV4Auth> {
    let rest = header_value
        .strip_prefix(AWS4_ALGORITHM)
        .ok_or_else(|| {
            ObjectError::SignatureDoesNotMatch("unsupported authorization scheme".into())
        })?
        .trim();

    let mut credential = None;
    let mut signed_headers = None;
    let mut signature = None;

    for part in rest.split(',') {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("Credential=") {
            credential = Some(val.trim());
        } else if let Some(val) = part.strip_prefix("SignedHeaders=") {
            signed_headers = Some(val.trim());
        } else if let Some(val) = part.strip_prefix("Signature=") {
            signature = Some(val.trim());
        }
    }

    let cred_str = credential.ok_or_else(|| {
        ObjectError::SignatureDoesNotMatch("missing Credential in Authorization header".into())
    })?;
    let sig_headers_str = signed_headers.ok_or_else(|| {
        ObjectError::SignatureDoesNotMatch("missing SignedHeaders in Authorization header".into())
    })?;
    let sig_hex = signature.ok_or_else(|| {
        ObjectError::SignatureDoesNotMatch("missing Signature in Authorization header".into())
    })?;

    let parts: Vec<&str> = cred_str.split('/').collect();
    if parts.len() != 5 || parts[4] != "aws4_request" {
        return Err(ObjectError::SignatureDoesNotMatch(
            "malformed Credential scope".into(),
        ));
    }

    let header_list: Vec<String> = sig_headers_str
        .split(';')
        .filter(|h| !h.is_empty())
        .map(|h| h.to_ascii_lowercase())
        .collect();
    if header_list.is_empty() {
        return Err(ObjectError::SignatureDoesNotMatch(
            "empty SignedHeaders list".into(),
        ));
    }

    Ok(ParsedSigV4Auth {
        access_key_id: parts[0].to_string(),
        date_stamp: parts[1].to_string(),
        region: parts[2].to_string(),
        service: parts[3].to_string(),
        signed_headers: header_list,
        signature_hex: sig_hex.to_ascii_lowercase(),
    })
}

/// Builds the SigV4 canonical query string with sorted URI-encoded `key=value` pairs.
#[must_use]
pub fn canonical_query_string(raw_query: Option<&str>) -> String {
    let Some(q) = raw_query else {
        return String::new();
    };
    if q.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(String, String)> = q
        .split('&')
        .filter(|seg| !seg.is_empty())
        .map(|seg| match seg.split_once('=') {
            Some((k, v)) => (
                aws_uri_encode(&percent_decode(k), true),
                aws_uri_encode(&percent_decode(v), true),
            ),
            None => (aws_uri_encode(&percent_decode(seg), true), String::new()),
        })
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Decodes RFC 3986 `%XX` percent-encoded sequences without altering `+`.
/// Leaves malformed `%` sequences intact so invalid escapes never panic.
#[must_use]
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Percent-encodes a string per AWS SigV4 URI encoding rules (RFC 3986 unreserved set).
#[must_use]
pub fn aws_uri_encode(input: &str, encode_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (!encode_slash && byte == b'/');
        if keep {
            out.push(byte as char);
        } else {
            out.push('%');
            let hi = char::from_digit(u32::from(byte >> 4), 16)
                .unwrap_or('0')
                .to_ascii_uppercase();
            let lo = char::from_digit(u32::from(byte & 0x0F), 16)
                .unwrap_or('0')
                .to_ascii_uppercase();
            out.push(hi);
            out.push(lo);
        }
    }
    out
}

/// Constructs the SigV4 canonical request string for signing or verification.
pub fn build_canonical_request(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    signed_headers: &[String],
    payload_hash: &str,
) -> Result<String> {
    let path = if uri.path().is_empty() {
        "/"
    } else {
        uri.path()
    };
    let canonical_uri = aws_uri_encode(&percent_decode(path), false);
    let canonical_query = canonical_query_string(uri.query());

    let mut header_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, val) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        let val_str = val
            .to_str()
            .map_err(|_| ObjectError::SignatureDoesNotMatch("non-UTF8 header value".into()))?;
        let trimmed = collapse_whitespace(val_str);
        header_map.entry(lower).or_default().push(trimmed);
    }

    let mut canonical_headers = String::new();
    for h in signed_headers {
        let vals = header_map.get(h).ok_or_else(|| {
            ObjectError::SignatureDoesNotMatch(format!("signed header {h:?} missing from request"))
        })?;
        canonical_headers.push_str(h);
        canonical_headers.push(':');
        canonical_headers.push_str(&vals.join(","));
        canonical_headers.push('\n');
    }

    let signed_headers_joined = signed_headers.join(";");
    Ok(format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.as_str(),
        canonical_uri,
        canonical_query,
        canonical_headers,
        signed_headers_joined,
        payload_hash
    ))
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = false;
    for ch in s.trim().chars() {
        if ch == ' ' || ch == '\t' {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

/// Computes an `Authorization` header value for a request (used by clients and tests).
#[allow(clippy::too_many_arguments)]
pub fn sign_request_header(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    signed_headers: &[String],
    payload_hash: &str,
    access_key_id: &str,
    secret_access_key: &str,
    amz_date: &str,
    region: &str,
    service: &str,
) -> Result<(String, String, [u8; 32])> {
    if amz_date.len() < 8 {
        return Err(ObjectError::InvalidArgument(
            "x-amz-date must start with YYYYMMDD".into(),
        ));
    }
    let date_stamp = &amz_date[..8];
    let scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let canonical = build_canonical_request(method, uri, headers, signed_headers, payload_hash)?;
    let string_to_sign = format!(
        "{AWS4_ALGORITHM}\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let signing_key = derive_signing_key(secret_access_key, date_stamp, region, service);
    let sig_hex = hex::encode(hmac_sha256(&signing_key, string_to_sign.as_bytes()));
    let auth_header = format!(
        "{AWS4_ALGORITHM} Credential={access_key_id}/{scope}, SignedHeaders={}, Signature={sig_hex}",
        signed_headers.join(";")
    );
    Ok((auth_header, sig_hex, signing_key))
}

/// Verifies an incoming HTTP request's `AWS4-HMAC-SHA256` signature in constant time.
pub fn verify_request<C: CredentialStore + ?Sized>(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    creds: &C,
) -> Result<VerifiedSigV4> {
    let auth_raw = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ObjectError::SignatureDoesNotMatch("missing Authorization header".into()))?;
    let parsed = parse_authorization_header(auth_raw)?;
    let amz_date = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| ObjectError::SignatureDoesNotMatch("missing x-amz-date header".into()))?
        .to_string();
    if !amz_date.starts_with(&parsed.date_stamp) {
        return Err(ObjectError::SignatureDoesNotMatch(
            "x-amz-date does not match Credential date stamp".into(),
        ));
    }

    let cred = creds
        .resolve(&parsed.access_key_id)
        .ok_or_else(|| ObjectError::SignatureDoesNotMatch("unknown access key ID".into()))?;

    if let Some(expected_tok) = &cred.session_token {
        let provided_tok = headers
            .get("x-amz-security-token")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                ObjectError::SignatureDoesNotMatch("missing x-amz-security-token".into())
            })?;
        verify_slices_are_equal(expected_tok.as_bytes(), provided_tok.as_bytes())
            .map_err(|_| ObjectError::SignatureDoesNotMatch("invalid session token".into()))?;
    }

    let payload_hash = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or(UNSIGNED_PAYLOAD);

    let canonical =
        build_canonical_request(method, uri, headers, &parsed.signed_headers, payload_hash)?;
    let scope = format!(
        "{}/{}/{}/aws4_request",
        parsed.date_stamp, parsed.region, parsed.service
    );
    let string_to_sign = format!(
        "{AWS4_ALGORITHM}\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    );
    let signing_key = derive_signing_key(
        &cred.secret_access_key,
        &parsed.date_stamp,
        &parsed.region,
        &parsed.service,
    );
    let expected_sig_bytes = hmac_sha256(&signing_key, string_to_sign.as_bytes());
    let provided_sig_bytes = hex::decode(&parsed.signature_hex).map_err(|_| {
        ObjectError::SignatureDoesNotMatch("non-hex Signature in Authorization header".into())
    })?;

    verify_slices_are_equal(&expected_sig_bytes, &provided_sig_bytes).map_err(|_| {
        ObjectError::SignatureDoesNotMatch("request signature verification failed".into())
    })?;

    Ok(VerifiedSigV4 {
        credential: cred,
        amz_date,
        scope,
        signing_key,
        seed_signature_hex: parsed.signature_hex,
        is_streaming_payload: payload_hash == AWS4_STREAMING_PAYLOAD,
    })
}

/// Incremental constant-time verifier and decoder for `STREAMING-AWS4-HMAC-SHA256-PAYLOAD`.
pub struct StreamingSigV4Decoder {
    signing_key: [u8; 32],
    amz_date: String,
    scope: String,
    prev_signature_hex: String,
    buf: BytesMut,
    state: ChunkParseState,
    finished: bool,
}

#[derive(Debug, Clone)]
enum ChunkParseState {
    ReadingHeader,
    ReadingPayload {
        expected_len: usize,
        expected_sig_hex: String,
    },
}

impl StreamingSigV4Decoder {
    /// Initializes a chunk verifier chained from a verified request's seed signature.
    #[must_use]
    pub fn from_verified(verified: &VerifiedSigV4) -> Self {
        Self::new(
            verified.signing_key,
            verified.amz_date.clone(),
            verified.scope.clone(),
            verified.seed_signature_hex.clone(),
        )
    }

    /// Initializes a chunk verifier from explicit signing parameters.
    #[must_use]
    pub fn new(
        signing_key: [u8; 32],
        amz_date: String,
        scope: String,
        seed_signature_hex: String,
    ) -> Self {
        Self {
            signing_key,
            amz_date,
            scope,
            prev_signature_hex: seed_signature_hex,
            buf: BytesMut::new(),
            state: ChunkParseState::ReadingHeader,
            finished: false,
        }
    }

    /// Feeds raw HTTP body bytes, returning verified plaintext payload chunks as each
    /// AWS chunk frame completes constant-time signature validation.
    pub fn feed(&mut self, input: &[u8]) -> Result<Vec<Bytes>> {
        if self.finished && !input.is_empty() {
            return Err(ObjectError::SignatureDoesNotMatch(
                "trailing bytes after terminal zero-length SigV4 chunk".into(),
            ));
        }
        self.buf.extend_from_slice(input);
        let mut out = Vec::new();

        loop {
            match self.state.clone() {
                ChunkParseState::ReadingHeader => {
                    let Some(pos) = find_crlf(&self.buf) else {
                        break;
                    };
                    let header_line = self.buf.split_to(pos + 2);
                    let line_str = std::str::from_utf8(&header_line[..pos]).map_err(|_| {
                        ObjectError::SignatureDoesNotMatch("non-UTF8 chunk header".into())
                    })?;
                    let (size_hex, sig_part) =
                        line_str.split_once(";chunk-signature=").ok_or_else(|| {
                            ObjectError::SignatureDoesNotMatch(
                                "malformed chunk header missing ;chunk-signature=".into(),
                            )
                        })?;
                    let chunk_len = usize::from_str_radix(size_hex.trim(), 16).map_err(|_| {
                        ObjectError::SignatureDoesNotMatch("invalid hex chunk length".into())
                    })?;
                    self.state = ChunkParseState::ReadingPayload {
                        expected_len: chunk_len,
                        expected_sig_hex: sig_part.trim().to_ascii_lowercase(),
                    };
                }
                ChunkParseState::ReadingPayload {
                    expected_len,
                    expected_sig_hex,
                } => {
                    if self.buf.len() < expected_len + 2 {
                        break;
                    }
                    let payload = self.buf.split_to(expected_len).freeze();
                    let trailing = self.buf.split_to(2);
                    if &trailing[..] != b"\r\n" {
                        return Err(ObjectError::SignatureDoesNotMatch(
                            "missing CRLF delimiter after chunk payload".into(),
                        ));
                    }

                    self.verify_chunk_signature(&payload, &expected_sig_hex)?;
                    self.prev_signature_hex = expected_sig_hex;

                    if expected_len == 0 {
                        self.finished = true;
                        self.state = ChunkParseState::ReadingHeader;
                        if !self.buf.is_empty() {
                            return Err(ObjectError::SignatureDoesNotMatch(
                                "unexpected data after terminal SigV4 chunk".into(),
                            ));
                        }
                        break;
                    }
                    out.push(payload);
                    self.state = ChunkParseState::ReadingHeader;
                }
            }
        }
        Ok(out)
    }

    /// Asserts the stream terminated cleanly with a verified zero-length final chunk.
    pub fn finish(self) -> Result<()> {
        if self.finished && self.buf.is_empty() {
            Ok(())
        } else {
            Err(ObjectError::SignatureDoesNotMatch(
                "truncated STREAMING-AWS4-HMAC-SHA256-PAYLOAD stream".into(),
            ))
        }
    }

    fn verify_chunk_signature(&self, payload: &[u8], provided_sig_hex: &str) -> Result<()> {
        let expected = compute_chunk_signature(
            &self.signing_key,
            &self.amz_date,
            &self.scope,
            &self.prev_signature_hex,
            payload,
        );
        let provided = hex::decode(provided_sig_hex)
            .map_err(|_| ObjectError::SignatureDoesNotMatch("non-hex chunk-signature".into()))?;
        verify_slices_are_equal(&expected, &provided).map_err(|_| {
            ObjectError::SignatureDoesNotMatch("streaming chunk signature mismatch".into())
        })
    }
}

/// Computes the 32-byte chained SigV4 signature for a single streaming payload chunk.
#[must_use]
pub fn compute_chunk_signature(
    signing_key: &[u8; 32],
    amz_date: &str,
    scope: &str,
    prev_signature_hex: &str,
    chunk_payload: &[u8],
) -> [u8; 32] {
    let chunk_hash = sha256_hex(chunk_payload);
    let sts = format!(
        "AWS4-HMAC-SHA256-PAYLOAD\n{amz_date}\n{scope}\n{prev_signature_hex}\n{EMPTY_SHA256_HEX}\n{chunk_hash}"
    );
    hmac_sha256(signing_key, sts.as_bytes())
}

/// Encodes `payload` into a valid `STREAMING-AWS4-HMAC-SHA256-PAYLOAD` body split
/// into `chunk_size`-byte signed frames terminated by a signed zero-length frame.
#[must_use]
pub fn encode_streaming_payload(
    signing_key: &[u8; 32],
    amz_date: &str,
    scope: &str,
    seed_signature_hex: &str,
    payload: &[u8],
    chunk_size: usize,
) -> Bytes {
    let step = chunk_size.max(1);
    let mut out = BytesMut::new();
    let mut prev_sig = seed_signature_hex.to_string();

    for slice in payload.chunks(step) {
        let sig = hex::encode(compute_chunk_signature(
            signing_key,
            amz_date,
            scope,
            &prev_sig,
            slice,
        ));
        let header = format!("{:x};chunk-signature={sig}\r\n", slice.len());
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(slice);
        out.extend_from_slice(b"\r\n");
        prev_sig = sig;
    }

    let final_sig = hex::encode(compute_chunk_signature(
        signing_key,
        amz_date,
        scope,
        &prev_sig,
        &[],
    ));
    let tail = format!("0;chunk-signature={final_sig}\r\n\r\n");
    out.extend_from_slice(tail.as_bytes());
    out.freeze()
}

fn find_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(2).position(|w| w == b"\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn signs_verifies_and_rejects_tampered_streaming_chunks() {
        let creds = InMemoryCredentialStore::new();
        creds.insert(TenantCredential {
            access_key_id: "AKIAEXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: Some("nsts_v1_tok".into()),
            tenant_uuid: Uuid::new_v4(),
            tenant_pk: 42,
            team_uuid: None,
            principal_uuid: Uuid::new_v4(),
        });

        let method = Method::PUT;
        let uri: Uri = "/my-bucket/path/to/object.bin?partNumber=1&uploadId=abc"
            .parse()
            .expect("uri");
        let amz_date = "20261224T120000Z";
        let mut headers = HeaderMap::new();
        headers.insert("host", HeaderValue::from_static("127.0.0.1:9000"));
        headers.insert("x-amz-date", HeaderValue::from_static(amz_date));
        headers.insert(
            "x-amz-content-sha256",
            HeaderValue::from_static(AWS4_STREAMING_PAYLOAD),
        );
        headers.insert(
            "x-amz-security-token",
            HeaderValue::from_static("nsts_v1_tok"),
        );

        let signed = vec![
            "host".into(),
            "x-amz-content-sha256".into(),
            "x-amz-date".into(),
            "x-amz-security-token".into(),
        ];
        let (auth, seed_sig, key) = sign_request_header(
            &method,
            &uri,
            &headers,
            &signed,
            AWS4_STREAMING_PAYLOAD,
            "AKIAEXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            amz_date,
            "us-east-1",
            "s3",
        )
        .expect("sign");
        headers.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_str(&auth).expect("hdr"),
        );

        let verified = verify_request(&method, &uri, &headers, &creds).expect("verify");
        assert!(verified.is_streaming_payload);
        assert_eq!(verified.credential.tenant_pk, 42);

        let payload = b"hello streaming post-quantum world! ".repeat(500);
        let wire =
            encode_streaming_payload(&key, amz_date, &verified.scope, &seed_sig, &payload, 1024);
        let mut dec = StreamingSigV4Decoder::from_verified(&verified);
        let mut recovered = Vec::new();
        for piece in wire.chunks(333) {
            for frame in dec.feed(piece).expect("feed") {
                recovered.extend_from_slice(&frame);
            }
        }
        dec.finish().expect("finish");
        assert_eq!(recovered, payload);

        // Tamper one byte in the wire stream -> signature mismatch.
        let mut bad_wire = wire.to_vec();
        bad_wire[120] ^= 0x01;
        let mut bad_dec = StreamingSigV4Decoder::from_verified(&verified);
        assert!(bad_dec.feed(&bad_wire).is_err());
    }

    #[test]
    fn rejects_malformed_auth_headers_and_streaming_framing_errors() {
        assert!(parse_authorization_header("Basic abc").is_err());
        assert!(parse_authorization_header("AWS4-HMAC-SHA256 SignedHeaders=host").is_err());
        assert!(parse_authorization_header(
            "AWS4-HMAC-SHA256 Credential=ak/20261224/us-east-1/s3/bad, SignedHeaders=host, Signature=aa"
        )
        .is_err());
        assert!(parse_authorization_header(
            "AWS4-HMAC-SHA256 Credential=ak/20261224/us-east-1/s3/aws4_request, SignedHeaders=, Signature=aa"
        )
        .is_err());

        let creds = InMemoryCredentialStore::new();
        creds.insert(TenantCredential {
            access_key_id: "AK1".into(),
            secret_access_key: "SK1".into(),
            session_token: Some("tok1".into()),
            tenant_uuid: Uuid::new_v4(),
            tenant_pk: 1,
            team_uuid: None,
            principal_uuid: Uuid::new_v4(),
        });
        let uri: Uri = "/b/k?b=2&a=1&flag".parse().expect("uri");
        assert_eq!(canonical_query_string(uri.query()), "a=1&b=2&flag=");
        assert_eq!(canonical_query_string(Some("")), "");
        assert_eq!(aws_uri_encode("a b/c~d", true), "a%20b%2Fc~d");
        assert_eq!(collapse_whitespace("  a   \t  b  "), "a b");

        // Missing auth, missing date, date mismatch, unknown AK, missing/wrong session token.
        let mut h = HeaderMap::new();
        assert!(verify_request(&Method::GET, &uri, &h, &creds).is_err());
        h.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_static(
                "AWS4-HMAC-SHA256 Credential=AK1/20261224/us-east-1/s3/aws4_request, SignedHeaders=host, Signature=zz",
            ),
        );
        assert!(verify_request(&Method::GET, &uri, &h, &creds).is_err());
        h.insert("x-amz-date", HeaderValue::from_static("20261225T000000Z"));
        assert!(verify_request(&Method::GET, &uri, &h, &creds).is_err());
        h.insert("x-amz-date", HeaderValue::from_static("20261224T000000Z"));
        assert!(verify_request(&Method::GET, &uri, &h, &creds).is_err());
        h.insert("x-amz-security-token", HeaderValue::from_static("wrong"));
        assert!(verify_request(&Method::GET, &uri, &h, &creds).is_err());
        h.insert("x-amz-security-token", HeaderValue::from_static("tok1"));
        h.insert("host", HeaderValue::from_static("localhost"));
        assert!(verify_request(&Method::GET, &uri, &h, &creds).is_err());

        assert!(sign_request_header(
            &Method::GET,
            &uri,
            &h,
            &["host".into()],
            UNSIGNED_PAYLOAD,
            "AK1",
            "SK1",
            "short",
            "us-east-1",
            "s3"
        )
        .is_err());

        // Streaming framing errors: bad header, bad hex len, bad CRLF, truncated, trailing data.
        let key = [0u8; 32];
        let mut d1 =
            StreamingSigV4Decoder::new(key, "20261224T000000Z".into(), "s".into(), "00".repeat(32));
        assert!(d1.feed(b"no-sig-header\r\n").is_err());
        let mut d2 =
            StreamingSigV4Decoder::new(key, "20261224T000000Z".into(), "s".into(), "00".repeat(32));
        assert!(d2.feed(b"ZZZ;chunk-signature=aa\r\n").is_err());
        let mut d3 =
            StreamingSigV4Decoder::new(key, "20261224T000000Z".into(), "s".into(), "00".repeat(32));
        assert!(d3.feed(b"3;chunk-signature=aa\r\nabcXX").is_err());
        let d4 =
            StreamingSigV4Decoder::new(key, "20261224T000000Z".into(), "s".into(), "00".repeat(32));
        assert!(d4.finish().is_err());

        let seed = "00".repeat(32);
        let wire = encode_streaming_payload(&key, "20261224T000000Z", "s", &seed, b"hi", 4);
        let mut d5 = StreamingSigV4Decoder::new(key, "20261224T000000Z".into(), "s".into(), seed);
        assert_eq!(d5.feed(&wire).expect("valid").len(), 1);
        assert!(d5.feed(b"extra").is_err());
    }
}

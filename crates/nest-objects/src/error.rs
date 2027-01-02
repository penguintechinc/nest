//! Unified error hierarchy for `nest-objects`, with deterministic mappings to
//! S3 REST/XML error envelopes and Tonic `tonic::Status` codes.

use http::StatusCode;
use thiserror::Error;

/// Crate-wide result alias for `nest-objects`.
pub type Result<T> = std::result::Result<T, ObjectError>;

/// Domain error type returned by every `nest-objects` subsystem.
#[derive(Debug, Error)]
pub enum ObjectError {
    /// Required `CAP_IPC_LOCK` memory lock failed under strict `require_mlock = true`.
    #[error("failed to mlock key buffer (errno={errno})")]
    MemlockRequired {
        /// Raw OS error code returned by `libc::mlock`.
        errno: i32,
    },
    /// Invalid or malformed caller argument (UUID, key, chunk size, header).
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// Requested byte range lies outside the object bounds or is malformed.
    #[error("invalid byte range: {0}")]
    InvalidRange(String),
    /// Cryptographic primitive or key-material failure.
    #[error("cryptographic error: {0}")]
    Crypto(String),
    /// AEAD tag verification, chunk ordering, truncation, or manifest signature failed.
    #[error("integrity verification failed: {0}")]
    IntegrityViolation(String),
    /// TLS configuration, certificate, or SPIFFE SVID verification failure.
    #[error("tls error: {0}")]
    Tls(String),
    /// Caller authentication failed (SigV4 signature mismatch or invalid credentials).
    #[error("authentication failed: {0}")]
    SignatureDoesNotMatch(String),
    /// Caller lacks permission or attempted a cross-tenant operation.
    #[error("access denied: {0}")]
    AccessDenied(String),
    /// Object is in `ARCHIVE` class and has not been thawed to NVMe cache yet.
    #[error("object is archived and must be restored before reading: {0}")]
    InvalidObjectState(String),
    /// Object is protected by WORM `GOVERNANCE` or `COMPLIANCE` retention or legal hold.
    #[error("object is protected by retention lock: {0}")]
    RetentionLocked(String),
    /// Requested bucket does not exist.
    #[error("bucket not found: {0}")]
    NoSuchBucket(String),
    /// Requested object key does not exist.
    #[error("object key not found: {0}")]
    NoSuchKey(String),
    /// Requested multipart upload ID does not exist or already finalized.
    #[error("multipart upload not found: {0}")]
    NoSuchUpload(String),
    /// `If-None-Match: *` failed because the target object already exists.
    #[error("precondition failed (already exists): {0}")]
    AlreadyExists(String),
    /// `If-Match` or conditional precondition failed.
    #[error("precondition failed: {0}")]
    PreconditionFailed(String),
    /// Per-tenant SFQ/token-bucket QoS throttled the request.
    #[error("rate limit exceeded; retry after {retry_after_secs}s")]
    SlowDown {
        /// Suggested retry backoff in seconds.
        retry_after_secs: u64,
    },
    /// Requested tier or feature is gated by `nest-gating` license entitlement.
    #[error("feature or tier not entitled ({code}): {message}")]
    TierRequired {
        /// Machine-readable gate denial code.
        code: String,
        /// Human-readable upgrade guidance.
        message: String,
    },
    /// Upstream loopback RGW or external KMS call failed.
    #[error("upstream storage error: {0}")]
    Upstream(String),
    /// Local storage or NVMe cache I/O error.
    #[error("storage io error: {0}")]
    Io(#[from] std::io::Error),
    /// Serialization or wire-format encoding/decoding failure.
    #[error("serialization error: {0}")]
    Serialization(String),
    /// Unclassified internal failure.
    #[error("internal error: {0}")]
    Internal(String),
}

impl ObjectError {
    /// Returns the S3 REST HTTP status code and canonical S3 XML `<Code>` string.
    #[must_use]
    pub fn s3_status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::InvalidArgument(_) | Self::Serialization(_) => {
                (StatusCode::BAD_REQUEST, "InvalidArgument")
            }
            Self::InvalidRange(_) => (StatusCode::RANGE_NOT_SATISFIABLE, "InvalidRange"),
            Self::SignatureDoesNotMatch(_) => (StatusCode::FORBIDDEN, "SignatureDoesNotMatch"),
            Self::AccessDenied(_) | Self::RetentionLocked(_) => {
                (StatusCode::FORBIDDEN, "AccessDenied")
            }
            Self::InvalidObjectState(_) => (StatusCode::FORBIDDEN, "InvalidObjectState"),
            Self::NoSuchBucket(_) => (StatusCode::NOT_FOUND, "NoSuchBucket"),
            Self::NoSuchKey(_) => (StatusCode::NOT_FOUND, "NoSuchKey"),
            Self::NoSuchUpload(_) => (StatusCode::NOT_FOUND, "NoSuchUpload"),
            Self::AlreadyExists(_) | Self::PreconditionFailed(_) => {
                (StatusCode::PRECONDITION_FAILED, "PreconditionFailed")
            }
            Self::SlowDown { .. } => (StatusCode::SERVICE_UNAVAILABLE, "SlowDown"),
            Self::TierRequired { .. } => (StatusCode::PAYMENT_REQUIRED, "PaymentRequired"),
            Self::IntegrityViolation(_) => (StatusCode::BAD_REQUEST, "BadDigest"),
            Self::Upstream(_) => (StatusCode::BAD_GATEWAY, "ServiceUnavailable"),
            Self::MemlockRequired { .. }
            | Self::Crypto(_)
            | Self::Tls(_)
            | Self::Io(_)
            | Self::Internal(_) => (StatusCode::INTERNAL_SERVER_ERROR, "InternalError"),
        }
    }
}

impl From<ObjectError> for tonic::Status {
    fn from(err: ObjectError) -> Self {
        let msg = err.to_string();
        match err {
            ObjectError::InvalidArgument(_) | ObjectError::Serialization(_) => {
                tonic::Status::invalid_argument(msg)
            }
            ObjectError::InvalidRange(_) => tonic::Status::out_of_range(msg),
            ObjectError::SignatureDoesNotMatch(_) => tonic::Status::unauthenticated(msg),
            ObjectError::AccessDenied(_)
            | ObjectError::RetentionLocked(_)
            | ObjectError::TierRequired { .. } => tonic::Status::permission_denied(msg),
            ObjectError::InvalidObjectState(_) | ObjectError::PreconditionFailed(_) => {
                tonic::Status::failed_precondition(msg)
            }
            ObjectError::AlreadyExists(_) => tonic::Status::already_exists(msg),
            ObjectError::NoSuchBucket(_)
            | ObjectError::NoSuchKey(_)
            | ObjectError::NoSuchUpload(_) => tonic::Status::not_found(msg),
            ObjectError::SlowDown { .. } => tonic::Status::resource_exhausted(msg),
            ObjectError::IntegrityViolation(_) => tonic::Status::data_loss(msg),
            ObjectError::Upstream(_) => tonic::Status::unavailable(msg),
            ObjectError::MemlockRequired { .. }
            | ObjectError::Crypto(_)
            | ObjectError::Tls(_)
            | ObjectError::Io(_)
            | ObjectError::Internal(_) => tonic::Status::internal(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    #[test]
    fn maps_all_variants_to_s3_and_grpc_codes() {
        let cases: Vec<(ObjectError, StatusCode, &str, Code)> = vec![
            (
                ObjectError::MemlockRequired { errno: 1 },
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                Code::Internal,
            ),
            (
                ObjectError::InvalidArgument("bad".into()),
                StatusCode::BAD_REQUEST,
                "InvalidArgument",
                Code::InvalidArgument,
            ),
            (
                ObjectError::InvalidRange("oob".into()),
                StatusCode::RANGE_NOT_SATISFIABLE,
                "InvalidRange",
                Code::OutOfRange,
            ),
            (
                ObjectError::SignatureDoesNotMatch("sig".into()),
                StatusCode::FORBIDDEN,
                "SignatureDoesNotMatch",
                Code::Unauthenticated,
            ),
            (
                ObjectError::AccessDenied("nope".into()),
                StatusCode::FORBIDDEN,
                "AccessDenied",
                Code::PermissionDenied,
            ),
            (
                ObjectError::RetentionLocked("worm".into()),
                StatusCode::FORBIDDEN,
                "AccessDenied",
                Code::PermissionDenied,
            ),
            (
                ObjectError::InvalidObjectState("cold".into()),
                StatusCode::FORBIDDEN,
                "InvalidObjectState",
                Code::FailedPrecondition,
            ),
            (
                ObjectError::NoSuchBucket("b".into()),
                StatusCode::NOT_FOUND,
                "NoSuchBucket",
                Code::NotFound,
            ),
            (
                ObjectError::NoSuchKey("k".into()),
                StatusCode::NOT_FOUND,
                "NoSuchKey",
                Code::NotFound,
            ),
            (
                ObjectError::NoSuchUpload("u".into()),
                StatusCode::NOT_FOUND,
                "NoSuchUpload",
                Code::NotFound,
            ),
            (
                ObjectError::AlreadyExists("k".into()),
                StatusCode::PRECONDITION_FAILED,
                "PreconditionFailed",
                Code::AlreadyExists,
            ),
            (
                ObjectError::PreconditionFailed("etag".into()),
                StatusCode::PRECONDITION_FAILED,
                "PreconditionFailed",
                Code::FailedPrecondition,
            ),
            (
                ObjectError::SlowDown {
                    retry_after_secs: 2,
                },
                StatusCode::SERVICE_UNAVAILABLE,
                "SlowDown",
                Code::ResourceExhausted,
            ),
            (
                ObjectError::TierRequired {
                    code: "nest.gate.tier_required".into(),
                    message: "pro required".into(),
                },
                StatusCode::PAYMENT_REQUIRED,
                "PaymentRequired",
                Code::PermissionDenied,
            ),
            (
                ObjectError::IntegrityViolation("tamper".into()),
                StatusCode::BAD_REQUEST,
                "BadDigest",
                Code::DataLoss,
            ),
            (
                ObjectError::Upstream("502".into()),
                StatusCode::BAD_GATEWAY,
                "ServiceUnavailable",
                Code::Unavailable,
            ),
            (
                ObjectError::Crypto("err".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                Code::Internal,
            ),
            (
                ObjectError::Tls("err".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                Code::Internal,
            ),
            (
                ObjectError::Serialization("err".into()),
                StatusCode::BAD_REQUEST,
                "InvalidArgument",
                Code::InvalidArgument,
            ),
            (
                ObjectError::Internal("err".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                Code::Internal,
            ),
            (
                ObjectError::Io(std::io::Error::other("disk")),
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalError",
                Code::Internal,
            ),
        ];

        for (err, expected_status, expected_s3_code, expected_grpc) in cases {
            let (status, code) = err.s3_status_and_code();
            assert_eq!(status, expected_status);
            assert_eq!(code, expected_s3_code);
            let grpc: tonic::Status = err.into();
            assert_eq!(grpc.code(), expected_grpc);
        }
    }
}

//! Error types for `nest-lake-query`, mapping catalog, sandbox, routing,
//! metering, and engine failures cleanly to HTTP status codes and `tonic::Status`.

use axum::http::StatusCode;
use thiserror::Error;

/// Unified error type for `nest-lake-query`.
#[derive(Debug, Error)]
pub enum LakeError {
    /// Invalid tenant, namespace, table, or SQL request parameter.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// Requested namespace, table, or async job does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// Resource already exists (e.g. duplicate namespace or table).
    #[error("already exists: {0}")]
    AlreadyExists(String),
    /// Optimistic concurrency check failed during Iceberg `CommitTable`.
    #[error("optimistic concurrency conflict: {0}")]
    CommitConflict(String),
    /// Security sandbox violation (cross-tenant S3 scope, local FS, or locked option).
    #[error("sandbox policy denied query: {0}")]
    SandboxDenied(String),
    /// Tenant scan-byte quota exceeded prior to execution.
    #[error("tenant scan quota exceeded: {0}")]
    QuotaExceeded(String),
    /// Query exceeded its execution deadline and was interrupted.
    #[error("query timed out after {0} ms")]
    Timeout(u64),
    /// SQL parsing failed.
    #[error("sql parse error: {0}")]
    SqlParse(String),
    /// DuckDB execution or Arrow IPC serialization failed.
    #[error("duckdb error: {0}")]
    DuckDb(String),
    /// Trino coordinator request failed.
    #[error("trino error: {0}")]
    Trino(String),
    /// Backing SQL store (SQLite or PostgreSQL) failed.
    #[error("catalog storage error: {0}")]
    Storage(String),
    /// Invalid async job state transition.
    #[error("invalid job state transition: {0}")]
    InvalidStateTransition(String),
    /// Internal serialization or I/O error.
    #[error("internal error: {0}")]
    Internal(String),
}

/// Crate-wide result alias over [`LakeError`].
pub type Result<T> = std::result::Result<T, LakeError>;

impl LakeError {
    /// Maps this error to an Iceberg REST OpenAPI v1 HTTP status code.
    pub fn http_status(&self) -> StatusCode {
        match self {
            LakeError::InvalidArgument(_) | LakeError::SqlParse(_) => StatusCode::BAD_REQUEST,
            LakeError::NotFound(_) => StatusCode::NOT_FOUND,
            LakeError::AlreadyExists(_)
            | LakeError::CommitConflict(_)
            | LakeError::InvalidStateTransition(_) => StatusCode::CONFLICT,
            LakeError::SandboxDenied(_) => StatusCode::FORBIDDEN,
            LakeError::QuotaExceeded(_) => StatusCode::TOO_MANY_REQUESTS,
            LakeError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
            LakeError::DuckDb(_)
            | LakeError::Trino(_)
            | LakeError::Storage(_)
            | LakeError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl From<LakeError> for tonic::Status {
    fn from(err: LakeError) -> Self {
        match &err {
            LakeError::InvalidArgument(_) | LakeError::SqlParse(_) => {
                tonic::Status::invalid_argument(err.to_string())
            }
            LakeError::NotFound(_) => tonic::Status::not_found(err.to_string()),
            LakeError::AlreadyExists(_) => tonic::Status::already_exists(err.to_string()),
            LakeError::CommitConflict(_) | LakeError::InvalidStateTransition(_) => {
                tonic::Status::aborted(err.to_string())
            }
            LakeError::SandboxDenied(_) => tonic::Status::permission_denied(err.to_string()),
            LakeError::QuotaExceeded(_) => tonic::Status::resource_exhausted(err.to_string()),
            LakeError::Timeout(_) => tonic::Status::deadline_exceeded(err.to_string()),
            LakeError::DuckDb(_)
            | LakeError::Trino(_)
            | LakeError::Storage(_)
            | LakeError::Internal(_) => tonic::Status::internal(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    #[test]
    fn maps_every_variant_to_http_and_grpc_status() {
        let cases: Vec<(LakeError, StatusCode, Code)> = vec![
            (
                LakeError::InvalidArgument("a".into()),
                StatusCode::BAD_REQUEST,
                Code::InvalidArgument,
            ),
            (
                LakeError::NotFound("n".into()),
                StatusCode::NOT_FOUND,
                Code::NotFound,
            ),
            (
                LakeError::AlreadyExists("e".into()),
                StatusCode::CONFLICT,
                Code::AlreadyExists,
            ),
            (
                LakeError::CommitConflict("c".into()),
                StatusCode::CONFLICT,
                Code::Aborted,
            ),
            (
                LakeError::SandboxDenied("s".into()),
                StatusCode::FORBIDDEN,
                Code::PermissionDenied,
            ),
            (
                LakeError::QuotaExceeded("q".into()),
                StatusCode::TOO_MANY_REQUESTS,
                Code::ResourceExhausted,
            ),
            (
                LakeError::Timeout(100),
                StatusCode::GATEWAY_TIMEOUT,
                Code::DeadlineExceeded,
            ),
            (
                LakeError::SqlParse("p".into()),
                StatusCode::BAD_REQUEST,
                Code::InvalidArgument,
            ),
            (
                LakeError::DuckDb("d".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                Code::Internal,
            ),
            (
                LakeError::Trino("t".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                Code::Internal,
            ),
            (
                LakeError::Storage("st".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                Code::Internal,
            ),
            (
                LakeError::InvalidStateTransition("tr".into()),
                StatusCode::CONFLICT,
                Code::Aborted,
            ),
            (
                LakeError::Internal("i".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                Code::Internal,
            ),
        ];
        assert_eq!(cases.len(), 13);
        for (err, expected_http, expected_grpc) in cases {
            assert_eq!(err.http_status(), expected_http);
            let status: tonic::Status = err.into();
            assert_eq!(status.code(), expected_grpc);
        }
    }
}

//! Domain error types for `crates/nest-widecolumn`, with deterministic mappings
//! to Tonic [`tonic::Status`] and AWS DynamoDB HTTP/JSON (`DynamoDB_20120810`)
//! error envelopes.

use http::StatusCode;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Result alias for `nest-widecolumn` operations.
pub type Result<T> = std::result::Result<T, WideColumnError>;

/// Per-item cancellation reason returned in a DynamoDB `TransactionCanceledException`
/// envelope matching the `DynamoDB_20120810` wire schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CancellationReason {
    /// Machine-readable reason code (e.g. `"None"`, `"ConditionalCheckFailed"`,
    /// `"TransactionConflict"`, `"ValidationError"`).
    #[serde(rename = "Code")]
    pub code: String,
    /// Optional human-readable diagnostic explaining why this transaction item failed.
    #[serde(rename = "Message", skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

impl CancellationReason {
    /// Constructs a `"None"` reason entry for a transaction item that passed its checks.
    #[must_use]
    pub fn none() -> Self {
        Self {
            code: "None".to_string(),
            message: None,
        }
    }

    /// Constructs a `"ConditionalCheckFailed"` reason entry for an item whose condition evaluated false.
    #[must_use]
    pub fn conditional_check_failed(message: impl Into<String>) -> Self {
        Self {
            code: "ConditionalCheckFailed".to_string(),
            message: Some(message.into()),
        }
    }

    /// Constructs a `"TransactionConflict"` reason entry for an item that lost an OCC version race.
    #[must_use]
    pub fn transaction_conflict(message: impl Into<String>) -> Self {
        Self {
            code: "TransactionConflict".to_string(),
            message: Some(message.into()),
        }
    }

    /// Constructs a `"ValidationError"` reason entry for an invalid transaction operation.
    #[must_use]
    pub fn validation_error(message: impl Into<String>) -> Self {
        Self {
            code: "ValidationError".to_string(),
            message: Some(message.into()),
        }
    }
}

/// Canonical error enum for all `nest-widecolumn` subsystems.
#[derive(Debug, Error)]
pub enum WideColumnError {
    /// This worker was fenced by a newer writer epoch via `If-None-Match: *` CAS on object storage.
    #[error("shard {shard_id} was fenced by a newer writer epoch: {detail}")]
    ShardFenced {
        /// Virtual shard ID (`0..64`) that lost writer ownership.
        shard_id: u16,
        /// Underlying SlateDB or object-store diagnostic detail.
        detail: String,
    },

    /// Request targeted a virtual shard currently leased by a peer worker pod.
    #[error("shard {shard_id} is owned by peer {owner_endpoint}")]
    ShardMoved {
        /// Virtual shard ID (`0..64`).
        shard_id: u16,
        /// Internal Tonic gRPC endpoint of the current Lease holder.
        owner_endpoint: String,
    },

    /// A `ConditionExpression` evaluated to `false` for a single-item conditional write.
    #[error("the conditional request failed: {message}")]
    ConditionalCheckFailed {
        /// Diagnostic message describing the failed condition.
        message: String,
    },

    /// An OCC `TransactWriteItems` call aborted due to condition failure or version conflict.
    #[error("transaction cancelled due to {count} failed item(s)", count = .reasons.iter().filter(|r| r.code != "None").count())]
    TransactionCanceled {
        /// Positional per-item cancellation reasons aligned with request `TransactItems`.
        reasons: Vec<CancellationReason>,
    },

    /// Tenant exceeded configured throughput or concurrency capacity limits.
    #[error("provisioned throughput exceeded: {message}")]
    ProvisionedThroughputExceeded {
        /// Throttling diagnostic.
        message: String,
    },

    /// Referenced table, index, or item does not exist.
    #[error("requested resource not found: {message}")]
    ResourceNotFound {
        /// Missing resource diagnostic.
        message: String,
    },

    /// Attempted to create a table or resource that already exists.
    #[error("resource already exists: {message}")]
    ResourceInUse {
        /// Duplicate resource diagnostic.
        message: String,
    },

    /// Caller supplied malformed expressions, keys, attribute types, or arguments.
    #[error("validation error: {message}")]
    Validation {
        /// Validation failure detail.
        message: String,
    },

    /// Caller lacks required tenant/scope authorization.
    #[error("access denied: {message}")]
    AccessDenied {
        /// Authorization failure detail.
        message: String,
    },

    /// AWS SigV4 or OIDC authentication failed.
    #[error("authentication failed: {message}")]
    Unauthenticated {
        /// Authentication failure detail.
        message: String,
    },

    /// Feature flag (`nest.widecolumn`) or license tier gate denied execution.
    #[error("feature gated ({code}): {message}")]
    FeatureGated {
        /// Gate denial code (e.g. `nest.gate.flag_disabled`).
        code: String,
        /// Human-readable gate message.
        message: String,
    },

    /// Underlying SlateDB or object storage backend returned an I/O or availability error.
    #[error("storage backend error: {detail}")]
    Storage {
        /// Storage diagnostic detail.
        detail: String,
    },

    /// Unexpected internal error.
    #[error("internal error: {detail}")]
    Internal {
        /// Internal error diagnostic.
        detail: String,
    },
}

impl WideColumnError {
    /// Classifies a `slatedb::Error` for `shard_id`, mapping fenced writers to
    /// [`WideColumnError::ShardFenced`] so callers drop leases immediately.
    #[must_use]
    pub fn from_slatedb(shard_id: u16, err: slatedb::Error) -> Self {
        match err.kind() {
            slatedb::ErrorKind::Closed(slatedb::CloseReason::Fenced) => Self::ShardFenced {
                shard_id,
                detail: err.to_string(),
            },
            slatedb::ErrorKind::Invalid => Self::Validation {
                message: err.to_string(),
            },
            slatedb::ErrorKind::Transaction => Self::TransactionCanceled {
                reasons: vec![CancellationReason::transaction_conflict(err.to_string())],
            },
            _ => Self::Storage {
                detail: err.to_string(),
            },
        }
    }

    /// Returns the HTTP status code and DynamoDB `__type` string (`com.amazonaws.dynamodb.v20120810#*`)
    /// along with a serialized JSON body for the `DynamoDB_20120810` wire protocol.
    #[must_use]
    pub fn to_dynamodb_json(&self) -> (StatusCode, String) {
        let (status, error_type, reasons) = match self {
            Self::ConditionalCheckFailed { .. } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#ConditionalCheckFailedException",
                None,
            ),
            Self::TransactionCanceled { reasons } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#TransactionCanceledException",
                Some(reasons.as_slice()),
            ),
            Self::ProvisionedThroughputExceeded { .. } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#ProvisionedThroughputExceededException",
                None,
            ),
            Self::ResourceNotFound { .. } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#ResourceNotFoundException",
                None,
            ),
            Self::ResourceInUse { .. } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#ResourceInUseException",
                None,
            ),
            Self::Validation { .. } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#ValidationException",
                None,
            ),
            Self::AccessDenied { .. } | Self::FeatureGated { .. } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#AccessDeniedException",
                None,
            ),
            Self::Unauthenticated { .. } => (
                StatusCode::BAD_REQUEST,
                "com.amazonaws.dynamodb.v20120810#UnrecognizedClientException",
                None,
            ),
            Self::ShardFenced { .. } => (
                StatusCode::CONFLICT,
                "com.amazonaws.dynamodb.v20120810#TransactionConflictException",
                None,
            ),
            Self::ShardMoved { .. } => (
                StatusCode::SERVICE_UNAVAILABLE,
                "com.amazonaws.dynamodb.v20120810#InternalServerError",
                None,
            ),
            Self::Storage { .. } | Self::Internal { .. } => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "com.amazonaws.dynamodb.v20120810#InternalServerError",
                None,
            ),
        };

        let mut obj = serde_json::Map::new();
        obj.insert(
            "__type".to_string(),
            serde_json::Value::String(error_type.to_string()),
        );
        obj.insert(
            "message".to_string(),
            serde_json::Value::String(self.to_string()),
        );
        if let Some(rs) = reasons {
            if let Ok(val) = serde_json::to_value(rs) {
                obj.insert("CancellationReasons".to_string(), val);
            }
        }
        let body = serde_json::Value::Object(obj).to_string();
        (status, body)
    }
}

impl From<WideColumnError> for tonic::Status {
    fn from(err: WideColumnError) -> Self {
        match &err {
            WideColumnError::ShardFenced { .. } | WideColumnError::TransactionCanceled { .. } => {
                tonic::Status::aborted(err.to_string())
            }
            WideColumnError::ShardMoved { .. } | WideColumnError::ConditionalCheckFailed { .. } => {
                tonic::Status::failed_precondition(err.to_string())
            }
            WideColumnError::ProvisionedThroughputExceeded { .. } => {
                tonic::Status::resource_exhausted(err.to_string())
            }
            WideColumnError::ResourceNotFound { .. } => tonic::Status::not_found(err.to_string()),
            WideColumnError::ResourceInUse { .. } => tonic::Status::already_exists(err.to_string()),
            WideColumnError::Validation { .. } => tonic::Status::invalid_argument(err.to_string()),
            WideColumnError::AccessDenied { .. } | WideColumnError::FeatureGated { .. } => {
                tonic::Status::permission_denied(err.to_string())
            }
            WideColumnError::Unauthenticated { .. } => {
                tonic::Status::unauthenticated(err.to_string())
            }
            WideColumnError::Storage { .. } => tonic::Status::unavailable(err.to_string()),
            WideColumnError::Internal { .. } => tonic::Status::internal(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_error_variants_map_to_expected_dynamodb_json_and_tonic_status() {
        let cases: Vec<(WideColumnError, StatusCode, &str, tonic::Code)> = vec![
            (
                WideColumnError::ConditionalCheckFailed {
                    message: "cond".into(),
                },
                StatusCode::BAD_REQUEST,
                "ConditionalCheckFailedException",
                tonic::Code::FailedPrecondition,
            ),
            (
                WideColumnError::TransactionCanceled {
                    reasons: vec![
                        CancellationReason::none(),
                        CancellationReason::conditional_check_failed("cf"),
                        CancellationReason::transaction_conflict("tc"),
                        CancellationReason::validation_error("ve"),
                    ],
                },
                StatusCode::BAD_REQUEST,
                "TransactionCanceledException",
                tonic::Code::Aborted,
            ),
            (
                WideColumnError::ProvisionedThroughputExceeded {
                    message: "throttled".into(),
                },
                StatusCode::BAD_REQUEST,
                "ProvisionedThroughputExceededException",
                tonic::Code::ResourceExhausted,
            ),
            (
                WideColumnError::ResourceNotFound {
                    message: "missing".into(),
                },
                StatusCode::BAD_REQUEST,
                "ResourceNotFoundException",
                tonic::Code::NotFound,
            ),
            (
                WideColumnError::ResourceInUse {
                    message: "dup".into(),
                },
                StatusCode::BAD_REQUEST,
                "ResourceInUseException",
                tonic::Code::AlreadyExists,
            ),
            (
                WideColumnError::Validation {
                    message: "bad".into(),
                },
                StatusCode::BAD_REQUEST,
                "ValidationException",
                tonic::Code::InvalidArgument,
            ),
            (
                WideColumnError::AccessDenied {
                    message: "denied".into(),
                },
                StatusCode::BAD_REQUEST,
                "AccessDeniedException",
                tonic::Code::PermissionDenied,
            ),
            (
                WideColumnError::FeatureGated {
                    code: "nest.gate.flag_disabled".into(),
                    message: "off".into(),
                },
                StatusCode::BAD_REQUEST,
                "AccessDeniedException",
                tonic::Code::PermissionDenied,
            ),
            (
                WideColumnError::Unauthenticated {
                    message: "bad sig".into(),
                },
                StatusCode::BAD_REQUEST,
                "UnrecognizedClientException",
                tonic::Code::Unauthenticated,
            ),
            (
                WideColumnError::ShardFenced {
                    shard_id: 3,
                    detail: "fenced".into(),
                },
                StatusCode::CONFLICT,
                "TransactionConflictException",
                tonic::Code::Aborted,
            ),
            (
                WideColumnError::ShardMoved {
                    shard_id: 7,
                    owner_endpoint: "http://10.0.0.2:50051".into(),
                },
                StatusCode::SERVICE_UNAVAILABLE,
                "InternalServerError",
                tonic::Code::FailedPrecondition,
            ),
            (
                WideColumnError::Storage {
                    detail: "io".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                tonic::Code::Unavailable,
            ),
            (
                WideColumnError::Internal {
                    detail: "bug".into(),
                },
                StatusCode::INTERNAL_SERVER_ERROR,
                "InternalServerError",
                tonic::Code::Internal,
            ),
        ];

        for (err, expected_http, expected_type, expected_grpc) in cases {
            let (status, body) = err.to_dynamodb_json();
            assert_eq!(status, expected_http);
            assert!(
                body.contains(expected_type),
                "expected {expected_type} in {body}"
            );
            let grpc_status: tonic::Status = err.into();
            assert_eq!(grpc_status.code(), expected_grpc);
        }

        // Cover slatedb error mapping kinds.
        let inv = WideColumnError::from_slatedb(1, slatedb::Error::invalid("bad arg".into()));
        assert!(matches!(inv, WideColumnError::Validation { .. }));
        let tx = WideColumnError::from_slatedb(1, slatedb::Error::transaction("conflict".into()));
        assert!(matches!(tx, WideColumnError::TransactionCanceled { .. }));
        let unavail = WideColumnError::from_slatedb(1, slatedb::Error::unavailable("down".into()));
        assert!(matches!(unavail, WideColumnError::Storage { .. }));
    }
}

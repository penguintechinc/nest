//! Unified error taxonomy for `nest-dbproxy-parity` with wire-native mappings
//! to PostgreSQL SQLSTATE codes, MySQL error codes, and Tonic gRPC statuses.

use thiserror::Error;
use tonic::Status;

/// PostgreSQL SQLSTATE for insufficient privilege (`42501`).
pub const PG_SQLSTATE_INSUFFICIENT_PRIVILEGE: &str = "42501";

/// PostgreSQL SQLSTATE for too many connections / hold queue full (`53300`).
pub const PG_SQLSTATE_TOO_MANY_CONNECTIONS: &str = "53300";

/// PostgreSQL SQLSTATE for read-only SQL transaction (`25006`).
pub const PG_SQLSTATE_READ_ONLY_TRANSACTION: &str = "25006";

/// MySQL error code for `ER_TABLEACCESS_DENIED_ERROR` (`1142`).
pub const MYSQL_ERR_TABLEACCESS_DENIED: u16 = 1142;

/// MySQL error code for `ER_CON_COUNT_ERROR` (`1040`).
pub const MYSQL_ERR_TOO_MANY_CONNECTIONS: u16 = 1040;

/// Result alias for `nest-dbproxy-parity` operations.
pub type Result<T> = std::result::Result<T, ParityError>;

/// Errors returned by `nest-dbproxy-parity` components across control and data paths.
#[derive(Debug, Error)]
pub enum ParityError {
    /// Request carried an unsupported or missing `api_version`.
    #[error("unsupported api_version: {0}")]
    UnsupportedApiVersion(String),

    /// Caller failed authentication (invalid/expired JWT, SPIFFE SVID, or SCRAM proof).
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),

    /// Caller lacked tenant alignment, OIDC scope, or table/column RBAC permission.
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    /// Caller supplied malformed parameters, non-canonical UUIDs, or invalid SQL.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Requested route, queue, or tenant configuration entry does not exist.
    #[error("not found: {0}")]
    NotFound(String),

    /// Backend pool or failover hold queue is saturated (`PG 53300` / `Status::unavailable`).
    #[error("too many connections / hold queue saturated: {0}")]
    TooManyConnections(String),

    /// Failover hold window expired before a writable primary became ready.
    #[error("failover hold timeout: {0}")]
    FailoverTimeout(String),

    /// Upstream database reported read-only state (`SQLSTATE 25006`).
    #[error("upstream read-only transaction: {0}")]
    ReadOnlyPrimary(String),

    /// Wire protocol framing or codec error (PostgreSQL, MySQL, Mongo OP_MSG, RESP3, Flight).
    #[error("protocol error: {0}")]
    Protocol(String),

    /// Cache backend failure (Valkey unreachable or protocol fault).
    #[error("cache error: {0}")]
    Cache(String),

    /// Upstream backend execution or I/O failure.
    #[error("backend error: {0}")]
    Backend(String),

    /// Graduation or switchover state-machine precondition failed.
    #[error("state transition failed: {0}")]
    InvalidState(String),

    /// Cryptographic signing, verification, or key derivation error.
    #[error("crypto error: {0}")]
    Crypto(String),
}

impl ParityError {
    /// Returns the PostgreSQL SQLSTATE code corresponding to this error.
    #[must_use]
    pub fn pg_sqlstate(&self) -> &'static str {
        match self {
            Self::PermissionDenied(_) => PG_SQLSTATE_INSUFFICIENT_PRIVILEGE,
            Self::TooManyConnections(_) | Self::FailoverTimeout(_) => {
                PG_SQLSTATE_TOO_MANY_CONNECTIONS
            }
            Self::ReadOnlyPrimary(_) => PG_SQLSTATE_READ_ONLY_TRANSACTION,
            Self::Unauthenticated(_) => "28P01",
            Self::InvalidArgument(_) | Self::UnsupportedApiVersion(_) => "22023",
            Self::NotFound(_) => "3D000",
            Self::Protocol(_) => "08P01",
            Self::Cache(_) | Self::Backend(_) | Self::InvalidState(_) | Self::Crypto(_) => "XX000",
        }
    }

    /// Returns the MySQL wire protocol error number corresponding to this error.
    #[must_use]
    pub fn mysql_error_code(&self) -> u16 {
        match self {
            Self::PermissionDenied(_) => MYSQL_ERR_TABLEACCESS_DENIED,
            Self::TooManyConnections(_) | Self::FailoverTimeout(_) => {
                MYSQL_ERR_TOO_MANY_CONNECTIONS
            }
            Self::Unauthenticated(_) => 1045,
            Self::ReadOnlyPrimary(_) => 1290,
            Self::InvalidArgument(_) | Self::UnsupportedApiVersion(_) => 1064,
            Self::NotFound(_) => 1146,
            Self::Protocol(_)
            | Self::Cache(_)
            | Self::Backend(_)
            | Self::InvalidState(_)
            | Self::Crypto(_) => 1105,
        }
    }

    /// Encodes this error as a PostgreSQL v3.0 `ErrorResponse` (`'E'`) wire frame.
    #[must_use]
    pub fn to_pg_error_response(&self) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(b'S');
        body.extend_from_slice(b"ERROR\0");
        body.push(b'V');
        body.extend_from_slice(b"ERROR\0");
        body.push(b'C');
        body.extend_from_slice(self.pg_sqlstate().as_bytes());
        body.push(0);
        body.push(b'M');
        body.extend_from_slice(self.to_string().as_bytes());
        body.push(0);
        body.push(0);

        let len = (body.len() + 4) as u32;
        let mut frame = Vec::with_capacity(1 + 4 + body.len());
        frame.push(b'E');
        frame.extend_from_slice(&len.to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    /// Encodes this error as a MySQL v10 `ERR_Packet` (`0xFF`) payload (with 4-byte header).
    #[must_use]
    pub fn to_mysql_err_packet(&self, seq_id: u8) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.push(0xFF);
        payload.extend_from_slice(&self.mysql_error_code().to_le_bytes());
        payload.push(b'#');
        let sqlstate = match self {
            Self::PermissionDenied(_) => b"42000",
            Self::Unauthenticated(_) => b"28000",
            Self::TooManyConnections(_) | Self::FailoverTimeout(_) => b"08004",
            _ => b"HY000",
        };
        payload.extend_from_slice(sqlstate);
        payload.extend_from_slice(self.to_string().as_bytes());

        let len = payload.len() as u32;
        let mut packet = Vec::with_capacity(4 + payload.len());
        packet.push((len & 0xFF) as u8);
        packet.push(((len >> 8) & 0xFF) as u8);
        packet.push(((len >> 16) & 0xFF) as u8);
        packet.push(seq_id);
        packet.extend_from_slice(&payload);
        packet
    }
}

impl From<ParityError> for Status {
    fn from(err: ParityError) -> Self {
        match err {
            ParityError::UnsupportedApiVersion(_) => Status::unimplemented(err.to_string()),
            ParityError::Unauthenticated(_) => Status::unauthenticated(err.to_string()),
            ParityError::PermissionDenied(_) => Status::permission_denied(err.to_string()),
            ParityError::InvalidArgument(_) => Status::invalid_argument(err.to_string()),
            ParityError::NotFound(_) => Status::not_found(err.to_string()),
            ParityError::TooManyConnections(_)
            | ParityError::FailoverTimeout(_)
            | ParityError::ReadOnlyPrimary(_) => Status::unavailable(err.to_string()),
            ParityError::InvalidState(_) => Status::failed_precondition(err.to_string()),
            ParityError::Protocol(_)
            | ParityError::Cache(_)
            | ParityError::Backend(_)
            | ParityError::Crypto(_) => Status::internal(err.to_string()),
        }
    }
}

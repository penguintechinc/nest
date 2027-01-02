//! MongoDB `:27017` `OP_MSG` (`0x07dd`) wire protocol framing and authentication
//! router forwarding to FerretDB v2 + `pg_documentdb`.
//! Enforces `t_<tenant_uuid_hex>_<db>` database prefix isolation and authenticates
//! `MONGODB-OIDC` JWTs or `SCRAM-SHA-256` credentials.

use crate::authz_cache::parse_canonical_uuid;
use crate::error::{ParityError, Result};
use crate::rds_proxy::iam_scram_exchange::{verify_scram_sha256_proof, UpstreamSecret};
use crate::sts::StsServiceImpl;

/// Standard MongoDB wire protocol TCP port (`27017`).
pub const MONGO_WIRE_PORT: u16 = 27017;

/// MongoDB `OP_MSG` opcode (`2013` / `0x07dd`).
pub const MONGO_OP_MSG_CODE: i32 = 0x07dd;

/// Minimum MongoDB wire message header length in bytes (`4 * i32 = 16`).
pub const MONGO_HEADER_LEN: usize = 16;

/// `OP_MSG` section kind 0: single BSON body document.
pub const OP_MSG_SECTION_BODY: u8 = 0;

/// Decoded MongoDB 16-byte wire protocol `MsgHeader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MongoMsgHeader {
    /// Total message length in bytes including this 16-byte header.
    pub message_length: i32,
    /// Client-assigned request identifier.
    pub request_id: i32,
    /// Request identifier being replied to (0 for client requests).
    pub response_to: i32,
    /// Wire opcode (must be `0x07dd` for `OP_MSG`).
    pub op_code: i32,
}

/// Decoded MongoDB `OP_MSG` (`0x07dd`) wire frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MongoOpMsgFrame {
    /// Wire header.
    pub header: MongoMsgHeader,
    /// 32-bit `OP_MSG` flag bits.
    pub flag_bits: u32,
    /// Section-0 body bytes (BSON or canonical test payload).
    pub body: Vec<u8>,
}

impl MongoOpMsgFrame {
    /// Encodes a section-0 `OP_MSG` frame with `request_id`, `response_to`, `flag_bits`, and `body`.
    #[must_use]
    pub fn encode(request_id: i32, response_to: i32, flag_bits: u32, body: &[u8]) -> Vec<u8> {
        let total_len = (MONGO_HEADER_LEN + 4 + 1 + body.len()) as i32;
        let mut buf = Vec::with_capacity(total_len as usize);
        buf.extend_from_slice(&total_len.to_le_bytes());
        buf.extend_from_slice(&request_id.to_le_bytes());
        buf.extend_from_slice(&response_to.to_le_bytes());
        buf.extend_from_slice(&MONGO_OP_MSG_CODE.to_le_bytes());
        buf.extend_from_slice(&flag_bits.to_le_bytes());
        buf.push(OP_MSG_SECTION_BODY);
        buf.extend_from_slice(body);
        buf
    }

    /// Decodes and validates a MongoDB `OP_MSG` (`0x07dd`) wire frame from `bytes`.
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < MONGO_HEADER_LEN + 5 {
            return Err(ParityError::Protocol(
                "truncated MongoDB OP_MSG frame".to_string(),
            ));
        }
        let message_length = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let request_id = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let response_to = i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let op_code = i32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);

        if message_length as usize != bytes.len() {
            return Err(ParityError::Protocol(format!(
                "MongoDB message_length {message_length} != buffer length {}",
                bytes.len()
            )));
        }
        if op_code != MONGO_OP_MSG_CODE {
            return Err(ParityError::Protocol(format!(
                "unsupported MongoDB opCode 0x{op_code:04x}; expected OP_MSG (0x07dd)"
            )));
        }

        let flag_bits = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let section_kind = bytes[20];
        if section_kind != OP_MSG_SECTION_BODY {
            return Err(ParityError::Protocol(format!(
                "unsupported OP_MSG section kind {section_kind}; expected 0"
            )));
        }

        Ok(Self {
            header: MongoMsgHeader {
                message_length,
                request_id,
                response_to,
                op_code,
            },
            flag_bits,
            body: bytes[21..].to_vec(),
        })
    }
}

/// Supported MongoDB client authentication mechanisms at `nest-db-proxy :27017`.
#[derive(Debug, Clone)]
pub enum MongoAuthMechanism {
    /// `$external` OIDC JWT (`MONGODB-OIDC`).
    MongoDbOidc {
        /// Compact HS256 OIDC JWT.
        jwt: String,
    },
    /// RFC 5802 / RFC 7677 `SCRAM-SHA-256`.
    ScramSha256 {
        /// Canonical SCRAM `AuthMessage`.
        auth_message: String,
        /// Base64-encoded `ClientProof`.
        client_proof_b64: String,
    },
}

/// MongoDB authentication and target-database routing request.
#[derive(Debug, Clone)]
pub struct MongoAuthRequest {
    /// Canonical tenant UUID bound to this connection.
    pub tenant_uuid: String,
    /// Database name requested in the `OP_MSG` `$db` field.
    pub target_db: String,
    /// Authentication mechanism and credential payload.
    pub mechanism: MongoAuthMechanism,
}

/// Enforces that `target_db` carries the tenant isolation prefix `t_<tenant_uuid_hex>_<db>`,
/// where `<tenant_uuid_hex>` is the lowercase 32-hex-char representation of `tenant_uuid`.
pub fn enforce_tenant_db_prefix(tenant_uuid: &str, target_db: &str) -> Result<String> {
    let parsed = parse_canonical_uuid(tenant_uuid)?;
    let expected_prefix = format!("t_{}_", parsed.simple());
    let logical_db = target_db.strip_prefix(&expected_prefix).ok_or_else(|| {
        ParityError::PermissionDenied(format!(
            "MongoDB database {target_db:?} violates tenant prefix {expected_prefix:?}"
        ))
    })?;
    if logical_db.trim().is_empty()
        || !logical_db
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ParityError::InvalidArgument(format!(
            "invalid logical MongoDB database suffix {logical_db:?}"
        )));
    }
    Ok(logical_db.to_string())
}

/// Authenticates `:27017` `OP_MSG` callers via `MONGODB-OIDC` or `SCRAM-SHA-256`
/// and validates strict `t_<tenant_uuid_hex>_<db>` prefix isolation before FerretDB v2 dispatch.
pub struct MongoOpMsgRouter {
    sts: StsServiceImpl,
    scram_secret: UpstreamSecret,
}

impl MongoOpMsgRouter {
    /// Creates a [`MongoOpMsgRouter`] validating OIDC JWTs via `sts` and SCRAM via `scram_secret`.
    #[must_use]
    pub fn new(sts: StsServiceImpl, scram_secret: UpstreamSecret) -> Self {
        Self { sts, scram_secret }
    }

    /// Authenticates `req`, checks `t_<tenant_uuid_hex>_<db>` prefix isolation, and
    /// returns the stripped logical database name upon success.
    pub fn authorize_request(&self, req: &MongoAuthRequest) -> Result<String> {
        let logical_db = enforce_tenant_db_prefix(&req.tenant_uuid, &req.target_db)?;

        match &req.mechanism {
            MongoAuthMechanism::MongoDbOidc { jwt } => {
                let claims = self.sts.validate_oidc_jwt(jwt)?;
                if claims.tenant != req.tenant_uuid {
                    return Err(ParityError::PermissionDenied(
                        "MONGODB-OIDC JWT tenant claim mismatch".to_string(),
                    ));
                }
                let has_doc_scope = claims.scope.split_whitespace().any(|s| {
                    s == "document:read"
                        || s == "document:write"
                        || s == "document:delete"
                        || s == "*:admin"
                });
                if !has_doc_scope {
                    return Err(ParityError::PermissionDenied(
                        "MONGODB-OIDC JWT lacks document:* scope".to_string(),
                    ));
                }
            }
            MongoAuthMechanism::ScramSha256 {
                auth_message,
                client_proof_b64,
            } => {
                let ok =
                    verify_scram_sha256_proof(&self.scram_secret, auth_message, client_proof_b64)?;
                if !ok {
                    return Err(ParityError::Unauthenticated(
                        "MongoDB SCRAM-SHA-256 client proof verification failed".to_string(),
                    ));
                }
            }
        }

        Ok(logical_db)
    }
}

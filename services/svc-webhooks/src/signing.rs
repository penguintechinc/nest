//! WH-01 HMAC-SHA256 webhook signature generation.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use thiserror::Error;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Header name for WH-01 signatures.
pub const SIGNATURE_HEADER: &str = "Nest-Webhook-Signature";

/// Minimum HMAC key length in bytes (WH-01).
pub const MIN_KEY_BYTES: usize = 32;

/// Maximum HMAC key length in bytes (WH-01).
pub const MAX_KEY_BYTES: usize = 4096;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SignError {
    #[error("signing key must be between {MIN_KEY_BYTES} and {MAX_KEY_BYTES} bytes")]
    InvalidKeyLength,
    #[error("timestamp must be non-negative")]
    NegativeTimestamp,
}

/// Compute `Nest-Webhook-Signature` header value per WH-01:
/// `v1,t=<timestamp>,id=<event_id>,h=<64 lowercase hex digits>`
pub fn sign_payload(
    event_id: Uuid,
    timestamp: i64,
    body: &[u8],
    key: &[u8],
) -> Result<String, SignError> {
    if key.len() < MIN_KEY_BYTES || key.len() > MAX_KEY_BYTES {
        return Err(SignError::InvalidKeyLength);
    }
    if timestamp < 0 {
        return Err(SignError::NegativeTimestamp);
    }

    let mut mac = HmacSha256::new_from_slice(key).map_err(|_| SignError::InvalidKeyLength)?;
    let prefix = format!("{timestamp}.{}.", event_id.hyphenated());
    mac.update(prefix.as_bytes());
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let hex_digest = hex::encode(digest);

    Ok(format!(
        "v1,t={timestamp},id={},h={hex_digest}",
        event_id.hyphenated()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_wh01_test_vector() {
        // Test vector from docs/webhooks-contract.md
        let body = br#"{"actor_id":null,"container_id":null,"correlation_id":null,"event_id":"11111111-1111-4111-8111-111111111111","event_name":"user.created","event_type":101,"occurred_at":"2026-11-06T12:00:00.000000Z","resource_id":"33333333-3333-4333-8333-333333333333","resource_kind":1,"schema_version":1,"tenant_id":"22222222-2222-4222-8222-222222222222"}"#;
        let key: Vec<u8> = (0u8..32).collect();
        let event_id = Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let sig = sign_payload(event_id, 1793966400, body, &key).unwrap();
        assert_eq!(
            sig,
            "v1,t=1793966400,id=11111111-1111-4111-8111-111111111111,h=7de7cf4ab18b713a7c9c75f36722a726f42d26f3cf8ec431c6198b04febd1019"
        );
    }

    #[test]
    fn rejects_short_key_and_negative_timestamp() {
        let id = Uuid::new_v4();
        assert_eq!(
            sign_payload(id, 100, b"{}", &[0u8; 16]),
            Err(SignError::InvalidKeyLength)
        );
        assert_eq!(
            sign_payload(id, -1, b"{}", &[0u8; 32]),
            Err(SignError::NegativeTimestamp)
        );
    }
}

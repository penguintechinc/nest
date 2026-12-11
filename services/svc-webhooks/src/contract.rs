//! WH-01 outbound webhook event contract and validation.

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

/// Maximum serialized WebhookEvent payload size in bytes (WH-01).
pub const MAX_EVENT_BYTES: usize = 4096;

/// Supported WH-01 schema version.
pub const SCHEMA_VERSION: u8 = 1;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ContractError {
    #[error("payload must be between 1 and {MAX_EVENT_BYTES} bytes")]
    InvalidSize,
    #[error("invalid JSON payload: {0}")]
    InvalidJson(String),
    #[error("unsupported schema_version: {0}")]
    UnsupportedVersion(u8),
    #[error("invalid event_type {0} or event_name {1:?}")]
    InvalidEventType(u16, String),
    #[error("invalid resource_kind {0} for event_type {1}")]
    InvalidResourceKind(u16, u16),
    #[error("UUID {field} must be non-nil")]
    NilUuid { field: &'static str },
    #[error("container_id is required for object events and forbidden otherwise")]
    InvalidContainerId,
    #[error("occurred_at must be a non-empty UTC timestamp")]
    InvalidTimestamp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u16)]
pub enum ResourceKind {
    User = 1,
    Database = 2,
    Bucket = 3,
    Object = 4,
}

impl ResourceKind {
    pub fn from_u16(value: u16) -> Option<Self> {
        match value {
            1 => Some(Self::User),
            2 => Some(Self::Database),
            3 => Some(Self::Bucket),
            4 => Some(Self::Object),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum EventType {
    UserCreated = 101,
    UserUpdated = 102,
    UserDeleted = 103,
    UserRead = 104,
    DatabaseCreated = 201,
    DatabaseUpdated = 202,
    DatabaseDeleted = 203,
    DatabaseRead = 204,
    BucketCreated = 301,
    BucketUpdated = 302,
    BucketDeleted = 303,
    BucketRead = 304,
    ObjectCreated = 401,
    ObjectDeleted = 402,
    ObjectRead = 403,
    ObjectMetadataUpdated = 404,
}

impl EventType {
    pub fn from_u16(value: u16) -> Option<Self> {
        match value {
            101 => Some(Self::UserCreated),
            102 => Some(Self::UserUpdated),
            103 => Some(Self::UserDeleted),
            104 => Some(Self::UserRead),
            201 => Some(Self::DatabaseCreated),
            202 => Some(Self::DatabaseUpdated),
            203 => Some(Self::DatabaseDeleted),
            204 => Some(Self::DatabaseRead),
            301 => Some(Self::BucketCreated),
            302 => Some(Self::BucketUpdated),
            303 => Some(Self::BucketDeleted),
            304 => Some(Self::BucketRead),
            401 => Some(Self::ObjectCreated),
            402 => Some(Self::ObjectDeleted),
            403 => Some(Self::ObjectRead),
            404 => Some(Self::ObjectMetadataUpdated),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserCreated => "user.created",
            Self::UserUpdated => "user.updated",
            Self::UserDeleted => "user.deleted",
            Self::UserRead => "user.read",
            Self::DatabaseCreated => "database.created",
            Self::DatabaseUpdated => "database.updated",
            Self::DatabaseDeleted => "database.deleted",
            Self::DatabaseRead => "database.read",
            Self::BucketCreated => "bucket.created",
            Self::BucketUpdated => "bucket.updated",
            Self::BucketDeleted => "bucket.deleted",
            Self::BucketRead => "bucket.read",
            Self::ObjectCreated => "object.created",
            Self::ObjectDeleted => "object.deleted",
            Self::ObjectRead => "object.read",
            Self::ObjectMetadataUpdated => "object.metadata_updated",
        }
    }

    pub fn resource_kind(self) -> ResourceKind {
        match self {
            Self::UserCreated | Self::UserUpdated | Self::UserDeleted | Self::UserRead => {
                ResourceKind::User
            }
            Self::DatabaseCreated
            | Self::DatabaseUpdated
            | Self::DatabaseDeleted
            | Self::DatabaseRead => ResourceKind::Database,
            Self::BucketCreated | Self::BucketUpdated | Self::BucketDeleted | Self::BucketRead => {
                ResourceKind::Bucket
            }
            Self::ObjectCreated
            | Self::ObjectDeleted
            | Self::ObjectRead
            | Self::ObjectMetadataUpdated => ResourceKind::Object,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookEvent {
    pub actor_id: Option<Uuid>,
    pub container_id: Option<Uuid>,
    pub correlation_id: Option<Uuid>,
    pub event_id: Uuid,
    pub event_name: String,
    pub event_type: u16,
    pub occurred_at: String,
    pub resource_id: Uuid,
    pub resource_kind: u16,
    pub schema_version: u8,
    pub tenant_id: Uuid,
}

impl WebhookEvent {
    /// Parse and validate a WH-01 event from raw JSON bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ContractError> {
        if bytes.is_empty() || bytes.len() > MAX_EVENT_BYTES {
            return Err(ContractError::InvalidSize);
        }
        let event: Self =
            serde_json::from_slice(bytes).map_err(|e| ContractError::InvalidJson(e.to_string()))?;
        event.validate()?;
        Ok(event)
    }

    /// Validate all WH-01 invariants on an already-parsed event.
    pub fn validate(&self) -> Result<EventType, ContractError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(ContractError::UnsupportedVersion(self.schema_version));
        }
        let event_type = EventType::from_u16(self.event_type)
            .filter(|et| et.as_str() == self.event_name)
            .ok_or_else(|| {
                ContractError::InvalidEventType(self.event_type, self.event_name.clone())
            })?;

        let expected_kind = event_type.resource_kind() as u16;
        if self.resource_kind != expected_kind {
            return Err(ContractError::InvalidResourceKind(
                self.resource_kind,
                self.event_type,
            ));
        }

        if self.event_id.is_nil() {
            return Err(ContractError::NilUuid { field: "event_id" });
        }
        if self.tenant_id.is_nil() {
            return Err(ContractError::NilUuid { field: "tenant_id" });
        }
        if self.resource_id.is_nil() {
            return Err(ContractError::NilUuid {
                field: "resource_id",
            });
        }
        for (opt, name) in [
            (self.actor_id, "actor_id"),
            (self.container_id, "container_id"),
            (self.correlation_id, "correlation_id"),
        ] {
            if opt.is_some_and(|u| u.is_nil()) {
                return Err(ContractError::NilUuid { field: name });
            }
        }

        let is_object = event_type.resource_kind() == ResourceKind::Object;
        if is_object != self.container_id.is_some() {
            return Err(ContractError::InvalidContainerId);
        }

        if self.occurred_at.is_empty() || !self.occurred_at.ends_with('Z') {
            return Err(ContractError::InvalidTimestamp);
        }

        Ok(event_type)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_JSON: &[u8] = br#"{"actor_id":null,"container_id":null,"correlation_id":null,"event_id":"11111111-1111-4111-8111-111111111111","event_name":"user.created","event_type":101,"occurred_at":"2026-11-06T12:00:00.000000Z","resource_id":"33333333-3333-4333-8333-333333333333","resource_kind":1,"schema_version":1,"tenant_id":"22222222-2222-4222-8222-222222222222"}"#;

    #[test]
    fn valid_sample_parses() {
        let ev = WebhookEvent::from_bytes(SAMPLE_JSON).expect("sample should parse");
        assert_eq!(ev.event_name, "user.created");
        assert_eq!(ev.event_type, 101);
        assert_eq!(ev.resource_kind, 1);
    }

    #[test]
    fn rejects_empty_and_oversized() {
        assert_eq!(
            WebhookEvent::from_bytes(&[]),
            Err(ContractError::InvalidSize)
        );
        let big = vec![b' '; MAX_EVENT_BYTES + 1];
        assert_eq!(
            WebhookEvent::from_bytes(&big),
            Err(ContractError::InvalidSize)
        );
    }

    #[test]
    fn rejects_mismatched_event_name_or_kind() {
        let mut ev = WebhookEvent::from_bytes(SAMPLE_JSON).unwrap();
        ev.event_name = "bucket.created".to_string();
        assert!(matches!(
            ev.validate(),
            Err(ContractError::InvalidEventType(101, _))
        ));

        let mut ev2 = WebhookEvent::from_bytes(SAMPLE_JSON).unwrap();
        ev2.resource_kind = 3;
        assert_eq!(
            ev2.validate(),
            Err(ContractError::InvalidResourceKind(3, 101))
        );
    }

    #[test]
    fn enforces_object_container_id() {
        let mut ev = WebhookEvent::from_bytes(SAMPLE_JSON).unwrap();
        ev.event_type = 401;
        ev.event_name = "object.created".to_string();
        ev.resource_kind = 4;
        assert_eq!(ev.validate(), Err(ContractError::InvalidContainerId));

        ev.container_id = Some(Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap());
        assert_eq!(ev.validate(), Ok(EventType::ObjectCreated));
    }

    #[test]
    fn rejects_nil_uuids() {
        let mut ev = WebhookEvent::from_bytes(SAMPLE_JSON).unwrap();
        ev.tenant_id = Uuid::nil();
        assert_eq!(
            ev.validate(),
            Err(ContractError::NilUuid { field: "tenant_id" })
        );
    }
}

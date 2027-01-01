//! Integer-backed enums for DataPool tier, engine kind, consumption mode, and
//! lifecycle phase (`critical-rules.md` Entity Identity & Typing).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::DataPoolError;

/// License tier assigned to a `DataPool` or slice (`1=free`, `2=professional`, `3=enterprise`).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PoolTier {
    Free = 1,
    Professional = 2,
    Enterprise = 3,
}

impl PoolTier {
    /// Returns the numeric enum code used across storage and internal RPCs.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Returns the canonical lowercase CRD string value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Professional => "professional",
            Self::Enterprise => "enterprise",
        }
    }

    /// Parses a tier string allowing `"pro"` as an alias for `"professional"`.
    pub fn from_str_lenient(s: &str) -> Result<Self, DataPoolError> {
        match s {
            "free" => Ok(Self::Free),
            "professional" | "pro" => Ok(Self::Professional),
            "enterprise" => Ok(Self::Enterprise),
            _ => Err(DataPoolError::UnknownPoolTier(s.to_string())),
        }
    }
}

impl TryFrom<u16> for PoolTier {
    type Error = DataPoolError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Free),
            2 => Ok(Self::Professional),
            3 => Ok(Self::Enterprise),
            _ => Err(DataPoolError::UnknownPoolTierCode(value)),
        }
    }
}

impl FromStr for PoolTier {
    type Err = DataPoolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "free" => Ok(Self::Free),
            "professional" => Ok(Self::Professional),
            "enterprise" => Ok(Self::Enterprise),
            _ => Err(DataPoolError::UnknownPoolTier(s.to_string())),
        }
    }
}

impl fmt::Display for PoolTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for PoolTier {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PoolTier {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Engine family hosted by a `DataPool` (`1..=10`).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineKind {
    Postgres = 1,
    MariaDb = 2,
    Valkey = 3,
    Object = 4,
    Iceberg = 5,
    WideColumn = 6,
    ClickHouse = 7,
    Kafka = 8,
    Search = 9,
    Trino = 10,
}

impl EngineKind {
    /// Returns the numeric enum code used across storage and internal RPCs.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Returns the canonical CRD `spec.engineType` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::MariaDb => "mariadb",
            Self::Valkey => "valkey",
            Self::Object => "object",
            Self::Iceberg => "iceberg",
            Self::WideColumn => "widecolumn",
            Self::ClickHouse => "clickhouse",
            Self::Kafka => "kafka",
            Self::Search => "search",
            Self::Trino => "trino",
        }
    }

    /// Maps a `DataResource.spec.type` value to its backing `DataPool` engine kind.
    pub fn from_resource_type(resource_type: &str) -> Result<Self, DataPoolError> {
        match resource_type {
            "postgres" | "vector" | "ferretdb" | "rockfs" | "queue" | "timeseries" => {
                Ok(Self::Postgres)
            }
            "mariadb" | "mysql" => Ok(Self::MariaDb),
            "keyvalue" | "valkey-stream" => Ok(Self::Valkey),
            "object" => Ok(Self::Object),
            "lakehouse/iceberg" => Ok(Self::Iceberg),
            "widecolumn" => Ok(Self::WideColumn),
            "clickhouse" => Ok(Self::ClickHouse),
            "kafka" => Ok(Self::Kafka),
            "search" => Ok(Self::Search),
            "warehouse/trino" => Ok(Self::Trino),
            _ => Err(DataPoolError::UnsupportedResourceType(
                resource_type.to_string(),
            )),
        }
    }
}

impl TryFrom<u16> for EngineKind {
    type Error = DataPoolError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Postgres),
            2 => Ok(Self::MariaDb),
            3 => Ok(Self::Valkey),
            4 => Ok(Self::Object),
            5 => Ok(Self::Iceberg),
            6 => Ok(Self::WideColumn),
            7 => Ok(Self::ClickHouse),
            8 => Ok(Self::Kafka),
            9 => Ok(Self::Search),
            10 => Ok(Self::Trino),
            _ => Err(DataPoolError::UnknownEngineKindCode(value)),
        }
    }
}

impl FromStr for EngineKind {
    type Err = DataPoolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "postgres" => Ok(Self::Postgres),
            "mariadb" => Ok(Self::MariaDb),
            "valkey" => Ok(Self::Valkey),
            "object" => Ok(Self::Object),
            "iceberg" => Ok(Self::Iceberg),
            "widecolumn" => Ok(Self::WideColumn),
            "clickhouse" => Ok(Self::ClickHouse),
            "kafka" => Ok(Self::Kafka),
            "search" => Ok(Self::Search),
            "trino" => Ok(Self::Trino),
            _ => Err(DataPoolError::UnknownEngineKind(s.to_string())),
        }
    }
}

impl fmt::Display for EngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for EngineKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EngineKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// PaaS consumption mode for a `DataResource` (`1=shared`, `2=dedicated`).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConsumptionMode {
    Shared = 1,
    Dedicated = 2,
}

impl ConsumptionMode {
    /// Returns the numeric enum code used across storage and internal RPCs.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Returns the canonical lowercase CRD string value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Dedicated => "dedicated",
        }
    }
}

impl TryFrom<u16> for ConsumptionMode {
    type Error = DataPoolError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Shared),
            2 => Ok(Self::Dedicated),
            _ => Err(DataPoolError::UnknownConsumptionModeCode(value)),
        }
    }
}

impl FromStr for ConsumptionMode {
    type Err = DataPoolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "shared" => Ok(Self::Shared),
            "dedicated" => Ok(Self::Dedicated),
            _ => Err(DataPoolError::UnknownConsumptionMode(s.to_string())),
        }
    }
}

impl fmt::Display for ConsumptionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ConsumptionMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ConsumptionMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Lifecycle phase of a `DataPool` (`1..=5`).
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PoolPhase {
    Provisioning = 1,
    Running = 2,
    Draining = 3,
    Degraded = 4,
    Failed = 5,
}

impl PoolPhase {
    /// Returns the numeric enum code used across storage and internal RPCs.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self as u16
    }

    /// Returns the canonical CRD `status.phase` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Provisioning => "Provisioning",
            Self::Running => "Running",
            Self::Draining => "Draining",
            Self::Degraded => "Degraded",
            Self::Failed => "Failed",
        }
    }
}

impl TryFrom<u16> for PoolPhase {
    type Error = DataPoolError;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Provisioning),
            2 => Ok(Self::Running),
            3 => Ok(Self::Draining),
            4 => Ok(Self::Degraded),
            5 => Ok(Self::Failed),
            _ => Err(DataPoolError::UnknownPoolPhaseCode(value)),
        }
    }
}

impl FromStr for PoolPhase {
    type Err = DataPoolError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "Provisioning" => Ok(Self::Provisioning),
            "Running" => Ok(Self::Running),
            "Draining" => Ok(Self::Draining),
            "Degraded" => Ok(Self::Degraded),
            "Failed" => Ok(Self::Failed),
            _ => Err(DataPoolError::UnknownPoolPhase(s.to_string())),
        }
    }
}

impl fmt::Display for PoolPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for PoolPhase {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PoolPhase {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

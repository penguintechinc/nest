//! Clean-room Apache Arrow Flight SQL `:32010` framing and streaming adapter.
//! Implements Flight SQL descriptor/ticket/data-frame exchange over trait-abstracted
//! columnar query execution (`DuckDB` / `Trino` / `QueryService`) without pulling
//! external `arrow-flight` crates that carry unapproved `RUSTSEC` advisories.

use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::authz_cache::parse_canonical_uuid;
use crate::error::{ParityError, Result};

/// Default Arrow Flight SQL gRPC port (`32010`).
pub const FLIGHT_SQL_PORT: u16 = 32010;

/// Flight descriptor identifying a SQL statement or prepared handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightDescriptor {
    /// Canonical tenant UUID owning the query.
    pub tenant_uuid: String,
    /// Target warehouse or database resource UUID.
    pub resource_uuid: String,
    /// SQL query string (or prepared statement command).
    pub sql: String,
}

/// Opaque Flight ticket issued by `GetFlightInfo` and presented to `DoGet`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlightTicket {
    /// Encoded JSON payload binding tenant, resource, and SQL query.
    pub ticket_bytes: Vec<u8>,
}

/// Flight metadata returned by `GetFlightInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightInfo {
    /// Arrow IPC schema bytes.
    pub schema_ipc: Bytes,
    /// Ticket passed to `DoGet` to stream columnar batches.
    pub ticket: FlightTicket,
    /// Estimated total rows (`-1` if streaming/unknown).
    pub total_records: i64,
    /// Estimated total bytes (`-1` if streaming/unknown).
    pub total_bytes: i64,
}

/// Single FlightData message streamed back by `DoGet`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlightDataFrame {
    /// True for the leading Arrow IPC schema header frame, false for RecordBatch frames.
    pub is_schema: bool,
    /// Raw Arrow IPC bytes.
    pub data_body: Bytes,
    /// Optional application metadata (e.g. engine used, scan bytes).
    pub app_metadata: Bytes,
}

/// Flight SQL control action (e.g. `CreatePreparedStatement`, `ClosePreparedStatement`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlightAction {
    /// Creates a prepared statement handle for `sql`.
    CreatePreparedStatement {
        /// Canonical tenant UUID.
        tenant_uuid: String,
        /// Resource UUID.
        resource_uuid: String,
        /// Parameterized SQL text.
        sql: String,
    },
    /// Closes a previously issued prepared statement handle.
    ClosePreparedStatement {
        /// Handle identifier returned by `CreatePreparedStatement`.
        handle: String,
    },
}

/// Backing columnar query executor feeding Arrow IPC frames into [`FlightSqlAdapter`].
#[async_trait]
pub trait FlightSqlExecutor: Send + Sync {
    /// Plans `descriptor` and returns Arrow IPC schema bytes + estimated rows/bytes.
    async fn plan_flight(&self, descriptor: &FlightDescriptor) -> Result<(Bytes, i64, i64)>;
    /// Streams Arrow IPC schema + RecordBatch frames for `descriptor`.
    async fn execute_flight(&self, descriptor: &FlightDescriptor) -> Result<Vec<FlightDataFrame>>;
}

/// Clean-room Arrow Flight SQL `:32010` protocol adapter enforcing canonical tenant
/// isolation on `GetFlightInfo`, `DoGet`, and `DoAction`.
pub struct FlightSqlAdapter {
    executor: Arc<dyn FlightSqlExecutor>,
}

impl FlightSqlAdapter {
    /// Creates a [`FlightSqlAdapter`] delegating to `executor`.
    #[must_use]
    pub fn new(executor: Arc<dyn FlightSqlExecutor>) -> Self {
        Self { executor }
    }

    /// Handles Flight SQL `GetFlightInfo`: validates tenant UUID and non-empty SQL,
    /// plans schema metadata, and mints a self-contained [`FlightTicket`].
    pub async fn get_flight_info(&self, descriptor: FlightDescriptor) -> Result<FlightInfo> {
        parse_canonical_uuid(&descriptor.tenant_uuid)?;
        if descriptor.sql.trim().is_empty() {
            return Err(ParityError::InvalidArgument(
                "Flight SQL query must not be empty".to_string(),
            ));
        }

        let (schema_ipc, total_records, total_bytes) =
            self.executor.plan_flight(&descriptor).await?;
        let ticket_bytes = serde_json::to_vec(&descriptor)
            .map_err(|e| ParityError::Protocol(format!("encode flight ticket: {e}")))?;

        Ok(FlightInfo {
            schema_ipc,
            ticket: FlightTicket { ticket_bytes },
            total_records,
            total_bytes,
        })
    }

    /// Handles Flight SQL `DoGet`: decodes `ticket`, enforces caller tenant match,
    /// and streams Arrow IPC [`FlightDataFrame`]s.
    pub async fn do_get(
        &self,
        caller_tenant_uuid: &str,
        ticket: &FlightTicket,
    ) -> Result<Vec<FlightDataFrame>> {
        parse_canonical_uuid(caller_tenant_uuid)?;
        let descriptor: FlightDescriptor = serde_json::from_slice(&ticket.ticket_bytes)
            .map_err(|e| ParityError::Protocol(format!("invalid FlightTicket: {e}")))?;

        if descriptor.tenant_uuid != caller_tenant_uuid {
            return Err(ParityError::PermissionDenied(
                "FlightTicket tenant does not match authenticated caller tenant".to_string(),
            ));
        }
        self.executor.execute_flight(&descriptor).await
    }

    /// Handles Flight SQL `DoAction` for prepared statement lifecycle management.
    pub fn do_action(&self, action: FlightAction) -> Result<Vec<u8>> {
        match action {
            FlightAction::CreatePreparedStatement {
                tenant_uuid,
                resource_uuid,
                sql,
            } => {
                parse_canonical_uuid(&tenant_uuid)?;
                if sql.trim().is_empty() {
                    return Err(ParityError::InvalidArgument(
                        "prepared statement SQL must not be empty".to_string(),
                    ));
                }
                let handle = format!("fstmt:{tenant_uuid}:{resource_uuid}");
                Ok(handle.into_bytes())
            }
            FlightAction::ClosePreparedStatement { handle } => {
                if handle.trim().is_empty() {
                    return Err(ParityError::InvalidArgument(
                        "prepared statement handle must not be empty".to_string(),
                    ));
                }
                Ok(b"closed".to_vec())
            }
        }
    }
}

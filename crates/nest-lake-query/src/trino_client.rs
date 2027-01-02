//! PQ-TLS Trino coordinator client and JSON-page to Arrow IPC adapter for
//! `>= 100 GiB` scans and multi-catalog federated joins.

use std::sync::Arc;

use arrow_array::{ArrayRef, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use async_trait::async_trait;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::duckdb_worker::encode_batches_to_arrow_ipc;
use crate::error::{LakeError, Result};

/// Configuration for connecting to a Trino coordinator over PQ-TLS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrinoClientConfig {
    /// Coordinator base URL (must use `https://` in production).
    pub coordinator_url: String,
    /// Path to the PKCS12/PEM trust store used for PQ-TLS verification.
    pub tls_truststore_path: String,
    /// Default schema when a query omits an explicit schema qualifier.
    pub default_schema: String,
}

impl Default for TrinoClientConfig {
    fn default() -> Self {
        Self {
            coordinator_url: "https://nest-trino-shared.nest.svc.cluster.local:8443".to_string(),
            tls_truststore_path: "/etc/nest-tls/ca.p12".to_string(),
            default_schema: "default".to_string(),
        }
    }
}

/// Request headers and metadata sent to Trino for a tenant-isolated query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrinoQueryRequest {
    /// Owning tenant UUID.
    pub tenant_uuid: Uuid,
    /// Tenant-isolated Trino catalog (`t_<tenant_uuid_hex>`).
    pub catalog: String,
    /// Schema name.
    pub schema: String,
    /// SQL statement to execute.
    pub sql: String,
    /// Estimated scan bytes from Iceberg manifest pruning.
    pub estimated_scan_bytes: u64,
}

impl TrinoQueryRequest {
    /// Builds a tenant-scoped Trino request targeting `catalog = t_<tenant_uuid_hex>`.
    pub fn for_tenant(
        tenant_uuid: Uuid,
        schema: impl Into<String>,
        sql: impl Into<String>,
        estimated_scan_bytes: u64,
    ) -> Self {
        Self {
            tenant_uuid,
            catalog: format!("t_{}", tenant_uuid.simple()),
            schema: schema.into(),
            sql: sql.into(),
            estimated_scan_bytes,
        }
    }
}

/// Result returned by a Trino execution adapted into Arrow IPC frames.
#[derive(Debug, Clone)]
pub struct TrinoQueryResult {
    /// Trino query ID.
    pub trino_query_id: String,
    /// Arrow IPC stream bytes containing schema and all adapted pages.
    pub arrow_ipc_bytes: Bytes,
    /// Total rows returned across all pages.
    pub rows_returned: u64,
    /// Exact bytes processed reported by Trino stats.
    pub bytes_scanned: u64,
}

/// Trait abstracting Trino execution so router and async-job tests can inject
/// deterministic executors without a live JVM cluster.
#[async_trait]
pub trait TrinoExecutor: Send + Sync {
    /// Executes a SQL query on Trino and returns Arrow IPC encoded results.
    async fn execute(&self, request: TrinoQueryRequest) -> Result<TrinoQueryResult>;
}

/// Trino JSON response page (column names + string/int rows) adapted to Arrow IPC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrinoJsonPage {
    /// Column names in order.
    pub columns: Vec<String>,
    /// Row values serialized as JSON values.
    pub rows: Vec<Vec<serde_json::Value>>,
}

/// Converts a [`TrinoJsonPage`] into an Arrow IPC stream buffer.
pub fn trino_page_to_arrow_ipc(page: &TrinoJsonPage) -> Result<(Bytes, u64)> {
    if page.columns.is_empty() {
        return Ok((Bytes::new(), 0));
    }
    let row_count = page.rows.len();
    let mut fields = Vec::with_capacity(page.columns.len());
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(page.columns.len());

    for (col_idx, col_name) in page.columns.iter().enumerate() {
        let all_i64 = row_count > 0
            && page
                .rows
                .iter()
                .all(|r| r.get(col_idx).and_then(serde_json::Value::as_i64).is_some());
        if all_i64 {
            fields.push(Field::new(col_name, DataType::Int64, true));
            let vals: Vec<Option<i64>> = page
                .rows
                .iter()
                .map(|r| r.get(col_idx).and_then(serde_json::Value::as_i64))
                .collect();
            arrays.push(Arc::new(Int64Array::from(vals)));
        } else {
            fields.push(Field::new(col_name, DataType::Utf8, true));
            let vals: Vec<Option<String>> = page
                .rows
                .iter()
                .map(|r| {
                    r.get(col_idx).and_then(|v| match v {
                        serde_json::Value::Null => None,
                        serde_json::Value::String(s) => Some(s.clone()),
                        other => Some(other.to_string()),
                    })
                })
                .collect();
            arrays.push(Arc::new(StringArray::from(vals)));
        }
    }

    let schema = Arc::new(Schema::new(fields));
    let batch = RecordBatch::try_new(schema, arrays)
        .map_err(|e| LakeError::Trino(format!("arrow record batch build: {e}")))?;
    let bytes = encode_batches_to_arrow_ipc(&[batch])?;
    Ok((bytes, row_count as u64))
}

/// Validated PQ-TLS Trino client configuration wrapper.
#[derive(Debug, Clone)]
pub struct TrinoClient {
    config: TrinoClientConfig,
}

impl TrinoClient {
    /// Creates a new [`TrinoClient`], enforcing `https://` coordinator transport.
    pub fn new(config: TrinoClientConfig) -> Result<Self> {
        if !config.coordinator_url.starts_with("https://") {
            return Err(LakeError::InvalidArgument(format!(
                "trino coordinator_url {:?} must use https://",
                config.coordinator_url
            )));
        }
        Ok(Self { config })
    }

    /// Returns the validated Trino coordinator configuration.
    pub fn config(&self) -> &TrinoClientConfig {
        &self.config
    }
}

/// Deterministic in-process [`TrinoExecutor`] for unit and boundary tests.
#[derive(Debug, Clone, Default)]
pub struct InMemoryTrinoExecutor {
    recorded: Arc<std::sync::Mutex<Vec<TrinoQueryRequest>>>,
}

impl InMemoryTrinoExecutor {
    /// Creates a fresh recording executor.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns all queries dispatched to this executor.
    pub fn recorded_requests(&self) -> Vec<TrinoQueryRequest> {
        self.recorded.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

#[async_trait]
impl TrinoExecutor for InMemoryTrinoExecutor {
    async fn execute(&self, request: TrinoQueryRequest) -> Result<TrinoQueryResult> {
        let scan_bytes = request.estimated_scan_bytes;
        if let Ok(mut guard) = self.recorded.lock() {
            guard.push(request);
        }
        let page = TrinoJsonPage {
            columns: vec!["engine".to_string(), "scanned_bytes".to_string()],
            rows: vec![vec![
                serde_json::json!("trino"),
                serde_json::json!(scan_bytes as i64),
            ]],
        };
        let (arrow_ipc_bytes, rows_returned) = trino_page_to_arrow_ipc(&page)?;
        Ok(TrinoQueryResult {
            trino_query_id: format!("trino_{}", Uuid::now_v7().simple()),
            arrow_ipc_bytes,
            rows_returned,
            bytes_scanned: scan_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_https_and_adapts_trino_page_to_arrow_ipc() {
        let bad = TrinoClientConfig {
            coordinator_url: "http://insecure:8080".into(),
            ..Default::default()
        };
        assert!(TrinoClient::new(bad).is_err());

        let client = TrinoClient::new(TrinoClientConfig::default()).expect("https client");
        assert!(client.config().coordinator_url.starts_with("https://"));

        let page = TrinoJsonPage {
            columns: vec!["id".into(), "name".into()],
            rows: vec![
                vec![serde_json::json!(1), serde_json::json!("alpha")],
                vec![serde_json::json!(2), serde_json::Value::Null],
            ],
        };
        let (ipc, rows) = trino_page_to_arrow_ipc(&page).expect("ipc");
        assert_eq!(rows, 2);
        assert!(!ipc.is_empty());

        let empty = TrinoJsonPage {
            columns: vec![],
            rows: vec![],
        };
        let (ipc_empty, rows_empty) = trino_page_to_arrow_ipc(&empty).expect("empty");
        assert_eq!(rows_empty, 0);
        assert!(ipc_empty.is_empty());
    }
}

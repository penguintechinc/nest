//! Smart `<100 GiB` vs `>=100 GiB` SQL query router (`SmartLakeRouter`).
//! Parses tenant SQL with `sqlparser`, prunes Iceberg snapshot manifests via
//! `PostgresIcebergCatalog` to estimate `estimated_scan_bytes`, enforces
//! `QuotaSpec` pre-execution, and dispatches single-warehouse `< 100 GiB` scans
//! to `SandboxedDuckDbWorker` and `>= 100 GiB` or multi-catalog joins to `Trino`.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use sqlparser::ast::{Query, SetExpr, Statement, TableFactor};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;
use uuid::Uuid;

use crate::duckdb_worker::SandboxedDuckDbWorker;
use crate::error::{LakeError, Result};
use crate::iceberg_catalog::PostgresIcebergCatalog;
use crate::metering::{LakeEngineLabel, LakeMetering, QuotaSpec};
use crate::trino_client::{TrinoExecutor, TrinoQueryRequest};

/// Default threshold (`100 GiB`) below which single-warehouse scans route to DuckDB.
pub const LAKE_DUCKDB_MAX_SCAN_BYTES: u64 = 107_374_182_400;

/// Table reference extracted from a parsed SQL AST.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TableReference {
    /// Optional catalog qualifier (e.g. `catalog_a` in `catalog_a.ns.tbl`).
    pub catalog: Option<String>,
    /// Optional schema/namespace qualifier (e.g. `analytics` in `analytics.orders`).
    pub namespace: Option<String>,
    /// Table name.
    pub table: String,
}

/// Engine routing decision computed by [`SmartLakeRouter::plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutingDecision {
    /// Selected execution engine (`DuckDb` or `Trino`).
    pub engine: LakeEngineLabel,
    /// Estimated bytes to scan from Iceberg manifest pruning.
    pub estimated_scan_bytes: u64,
    /// Whether the SQL query spans multiple distinct catalogs.
    pub is_multi_catalog: bool,
    /// Human-readable reason for the routing decision.
    pub reason: String,
    /// Tables discovered in the SQL AST.
    pub tables: Vec<TableReference>,
}

/// Execution result returned by [`SmartLakeRouter::execute`].
#[derive(Debug, Clone)]
pub struct RoutedQueryResult {
    /// Routing decision taken.
    pub decision: RoutingDecision,
    /// Arrow IPC stream bytes produced by the chosen engine.
    pub arrow_ipc_bytes: Bytes,
    /// Total rows returned.
    pub rows_returned: u64,
    /// Execution time in milliseconds.
    pub execution_time_ms: u64,
}

/// Extracts all table references from `sql` using `sqlparser` across `FROM`,
/// `JOIN`, subqueries, and CTE (`WITH`) clauses.
pub fn extract_table_references(sql: &str) -> Result<Vec<TableReference>> {
    let dialect = GenericDialect {};
    let statements =
        Parser::parse_sql(&dialect, sql).map_err(|e| LakeError::SqlParse(e.to_string()))?;
    if statements.is_empty() {
        return Err(LakeError::SqlParse("empty SQL statement".to_string()));
    }
    let mut tables = Vec::new();
    let mut cte_names = BTreeSet::new();
    for stmt in &statements {
        if let Statement::Query(q) = stmt {
            collect_query_tables(q, &mut cte_names, &mut tables);
        }
    }
    tables
        .retain(|t| t.catalog.is_some() || t.namespace.is_some() || !cte_names.contains(&t.table));
    Ok(tables)
}

fn collect_query_tables(
    query: &Query,
    cte_names: &mut BTreeSet<String>,
    out: &mut Vec<TableReference>,
) {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            cte_names.insert(cte.alias.name.value.clone());
            collect_query_tables(&cte.query, cte_names, out);
        }
    }
    collect_set_expr_tables(&query.body, cte_names, out);
}

fn collect_set_expr_tables(
    body: &SetExpr,
    cte_names: &mut BTreeSet<String>,
    out: &mut Vec<TableReference>,
) {
    match body {
        SetExpr::Select(select) => {
            for from in &select.from {
                collect_table_factor(&from.relation, cte_names, out);
                for join in &from.joins {
                    collect_table_factor(&join.relation, cte_names, out);
                }
            }
        }
        SetExpr::Query(sub) => collect_query_tables(sub, cte_names, out),
        SetExpr::SetOperation { left, right, .. } => {
            collect_set_expr_tables(left, cte_names, out);
            collect_set_expr_tables(right, cte_names, out);
        }
        _ => {}
    }
}

fn collect_table_factor(
    factor: &TableFactor,
    cte_names: &mut BTreeSet<String>,
    out: &mut Vec<TableReference>,
) {
    match factor {
        TableFactor::Table { name, .. } => {
            let parts: Vec<String> = name.0.iter().map(|p| p.to_string()).collect();
            let reference = match parts.as_slice() {
                [table] => TableReference {
                    catalog: None,
                    namespace: None,
                    table: table.clone(),
                },
                [ns, table] => TableReference {
                    catalog: None,
                    namespace: Some(ns.clone()),
                    table: table.clone(),
                },
                [cat, ns, table, ..] => TableReference {
                    catalog: Some(cat.clone()),
                    namespace: Some(ns.clone()),
                    table: table.clone(),
                },
                [] => return,
            };
            out.push(reference);
        }
        TableFactor::Derived { subquery, .. } => {
            collect_query_tables(subquery, cte_names, out);
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            collect_table_factor(&table_with_joins.relation, cte_names, out);
            for join in &table_with_joins.joins {
                collect_table_factor(&join.relation, cte_names, out);
            }
        }
        _ => {}
    }
}

/// Cost/byte-aware router dispatching queries between `SandboxedDuckDbWorker` and `Trino`.
#[derive(Clone)]
pub struct SmartLakeRouter {
    catalog: PostgresIcebergCatalog,
    duckdb: SandboxedDuckDbWorker,
    trino: Arc<dyn TrinoExecutor>,
    metering: LakeMetering,
    duckdb_max_scan_bytes: u64,
}

impl SmartLakeRouter {
    /// Creates a [`SmartLakeRouter`] using the default `100 GiB` DuckDB threshold.
    pub fn new(
        catalog: PostgresIcebergCatalog,
        duckdb: SandboxedDuckDbWorker,
        trino: Arc<dyn TrinoExecutor>,
        metering: LakeMetering,
    ) -> Self {
        Self {
            catalog,
            duckdb,
            trino,
            metering,
            duckdb_max_scan_bytes: LAKE_DUCKDB_MAX_SCAN_BYTES,
        }
    }

    /// Overrides the DuckDB byte threshold (default `107_374_182_400` = `100 GiB`).
    pub fn with_duckdb_max_scan_bytes(mut self, max_bytes: u64) -> Self {
        self.duckdb_max_scan_bytes = max_bytes;
        self
    }

    /// Parses `sql`, prunes Iceberg manifests for each referenced table, and
    /// computes the routing decision (`DuckDb` vs `Trino`).
    pub async fn plan(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        default_namespace: &str,
        sql: &str,
    ) -> Result<RoutingDecision> {
        let tables = extract_table_references(sql)?;
        let catalogs: BTreeSet<&str> = tables.iter().filter_map(|t| t.catalog.as_deref()).collect();
        let is_multi_catalog = catalogs.len() > 1;

        let mut estimated_scan_bytes: u64 = 0;
        for tbl in &tables {
            let ns = tbl.namespace.as_deref().unwrap_or(default_namespace);
            match self
                .catalog
                .estimate_table_scan_bytes(tenant_uuid, warehouse_uuid, ns, &tbl.table)
                .await
            {
                Ok(bytes) => {
                    estimated_scan_bytes = estimated_scan_bytes.saturating_add(bytes);
                }
                Err(LakeError::NotFound(_)) => {
                    // External/cross-catalog table not stored in this Iceberg warehouse.
                }
                Err(e) => return Err(e),
            }
        }

        let (engine, reason) = if is_multi_catalog {
            (
                LakeEngineLabel::Trino,
                format!(
                    "multi-catalog federated join across {} catalogs",
                    catalogs.len()
                ),
            )
        } else if estimated_scan_bytes >= self.duckdb_max_scan_bytes {
            (
                LakeEngineLabel::Trino,
                format!(
                    "estimated scan {estimated_scan_bytes} B >= threshold {} B",
                    self.duckdb_max_scan_bytes
                ),
            )
        } else {
            (
                LakeEngineLabel::DuckDb,
                format!(
                    "single-warehouse scan {estimated_scan_bytes} B < threshold {} B",
                    self.duckdb_max_scan_bytes
                ),
            )
        };

        Ok(RoutingDecision {
            engine,
            estimated_scan_bytes,
            is_multi_catalog,
            reason,
            tables,
        })
    }

    /// Plans, checks `quota`, executes on the selected engine, and records OTel
    /// scan-byte and latency metrics.
    pub async fn execute(
        &self,
        tenant_uuid: Uuid,
        warehouse_uuid: Uuid,
        default_namespace: &str,
        sql: &str,
        quota: &QuotaSpec,
    ) -> Result<RoutedQueryResult> {
        let decision = self
            .plan(tenant_uuid, warehouse_uuid, default_namespace, sql)
            .await?;
        self.metering
            .check_quota(tenant_uuid, decision.estimated_scan_bytes, quota)?;

        let started = Instant::now();
        let (arrow_ipc_bytes, rows_returned, actual_bytes) = match decision.engine {
            LakeEngineLabel::DuckDb => {
                let creds = self
                    .catalog
                    .vend_s3_credentials(tenant_uuid, warehouse_uuid);
                let out = self.duckdb.execute_query(tenant_uuid, &creds, sql).await?;
                (
                    out.arrow_ipc_bytes,
                    out.rows_returned,
                    decision.estimated_scan_bytes,
                )
            }
            LakeEngineLabel::Trino => {
                let req = TrinoQueryRequest::for_tenant(
                    tenant_uuid,
                    default_namespace,
                    sql,
                    decision.estimated_scan_bytes,
                );
                let out = self.trino.execute(req).await?;
                (out.arrow_ipc_bytes, out.rows_returned, out.bytes_scanned)
            }
        };

        let elapsed = started.elapsed();
        self.metering.record_scan(
            tenant_uuid,
            decision.engine,
            actual_bytes,
            elapsed.as_secs_f64(),
        )?;

        Ok(RoutedQueryResult {
            decision,
            arrow_ipc_bytes,
            rows_returned,
            execution_time_ms: elapsed.as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_tables_across_cte_subquery_union_and_nested_joins() {
        let sql = "WITH recent AS (SELECT id FROM analytics.orders)
                   SELECT r.id FROM recent r
                   JOIN (SELECT id FROM catalog_b.billing.invoices) b ON r.id = b.id
                   UNION ALL
                   SELECT id FROM bare_table";
        let tables = extract_table_references(sql).expect("extract");
        assert!(tables
            .iter()
            .any(|t| t.table == "orders" && t.namespace.as_deref() == Some("analytics")));
        assert!(tables
            .iter()
            .any(|t| t.table == "invoices" && t.catalog.as_deref() == Some("catalog_b")));
        assert!(tables
            .iter()
            .any(|t| t.table == "bare_table" && t.namespace.is_none()));
        assert!(!tables.iter().any(|t| t.table == "recent"));

        assert!(matches!(
            extract_table_references(""),
            Err(LakeError::SqlParse(_))
        ));
        assert!(matches!(
            extract_table_references("NOT VALID SQL (((("),
            Err(LakeError::SqlParse(_))
        ));
    }
}

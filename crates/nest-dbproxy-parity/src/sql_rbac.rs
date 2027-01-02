//! Fine-grained AST-level SQL RBAC validation (`AstSqlRbacExtractor` +
//! `PolicyRbacEvaluator`) replacing Go `policy-engine`'s live-path enforcement.
//! Parses SQL once with `sqlparser = "=0.64.0"`, recursively walks CTEs (catching
//! data-modifying CTEs), subqueries, joins, DML, COPY, GRANT, and DDL, enforces
//! Layer-A OIDC verb ceilings + Layer-B cached table/column grants, and fails closed
//! with PG `SQLSTATE 42501`, MySQL `1142`, or Tonic `Status::permission_denied`.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sqlparser::ast::{
    AssignmentTarget, CopySource, Expr, FromTable, FunctionArguments, Query, SelectItem, SetExpr,
    Statement, TableFactor, TableObject, TableWithJoins, UpdateTableFromKind,
};
use sqlparser::dialect::{GenericDialect, MySqlDialect, PostgreSqlDialect};
use sqlparser::parser::Parser;

use crate::authz_cache::{
    derive_route_pk, derive_tenant_pk, parse_canonical_uuid, CacheKey, CacheLoader,
    GenGuardedRouteCache,
};
use crate::config_bus::{ConfigInvalidationSink, ConfigUpdateEvent};
use crate::error::{ParityError, Result};
use crate::metrics::ProxyMetrics;

/// SQL dialect selector for AST extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDialectKind {
    /// PostgreSQL Simple `Query('Q')`, Extended `Parse('P')`, or gRPC `QueryService`.
    Postgres,
    /// MySQL / MariaDB `COM_QUERY` or `COM_STMT_PREPARE`.
    Mysql,
    /// Generic ANSI SQL fallback.
    Generic,
}

/// High-level SQL verb extracted from a parsed statement AST.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SqlVerb {
    /// Read-only `SELECT`, `VALUES`, `TABLE`, `EXPLAIN`, `SHOW`.
    Select,
    /// `INSERT` DML.
    Insert,
    /// `UPDATE` / `MERGE` DML.
    Update,
    /// `DELETE` DML.
    Delete,
    /// `TRUNCATE` table wipe.
    Truncate,
    /// `COPY ... FROM/TO` bulk transfer or program execution.
    Copy,
    /// `GRANT`, `REVOKE`, `SET ROLE`, or privilege mutation.
    Grant,
    /// `CREATE`, `ALTER`, `DROP` DDL.
    Ddl,
}

impl SqlVerb {
    /// Stable bounded OTel label value for `nest_dbproxy_rbac_denies_total`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
            Self::Truncate => "TRUNCATE",
            Self::Copy => "COPY",
            Self::Grant => "GRANT",
            Self::Ddl => "DDL",
        }
    }

    /// Severity rank used when combining nested verbs (e.g. a `DELETE` CTE inside a `SELECT`).
    #[must_use]
    pub const fn privilege_rank(self) -> u8 {
        match self {
            Self::Select => 1,
            Self::Insert => 2,
            Self::Update => 3,
            Self::Delete => 4,
            Self::Truncate => 5,
            Self::Copy => 6,
            Self::Ddl => 7,
            Self::Grant => 8,
        }
    }

    /// Returns the minimum OIDC scope required by Layer-A verb ceiling enforcement.
    #[must_use]
    pub const fn required_oidc_scope(self) -> &'static str {
        match self {
            Self::Select => "database:read",
            Self::Insert | Self::Update | Self::Delete => "database:write",
            Self::Truncate | Self::Copy | Self::Grant | Self::Ddl => "database:admin",
        }
    }

    /// Returns `true` for any mutating verb that invalidates query caches.
    #[must_use]
    pub const fn is_write(self) -> bool {
        !matches!(self, Self::Select)
    }
}

/// Qualified database relation `(catalog, schema, table)` extracted from an AST.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct QualifiedRelation {
    /// Optional catalog qualifier.
    pub catalog: Option<String>,
    /// Resolved schema name (defaults to active session schema such as `"public"`).
    pub schema: String,
    /// Table or view identifier (lowercased).
    pub table: String,
}

impl QualifiedRelation {
    /// Formats `schema.table` for policy matching and Valkey cache tag keys.
    #[must_use]
    pub fn schema_table(&self) -> String {
        format!("{}.{}", self.schema, self.table)
    }
}

/// Column reference extracted from projections, filters, joins, assignments, or `RETURNING`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ColumnRef {
    /// Optional qualifier (table name or alias) if explicitly written.
    pub qualifier: Option<String>,
    /// Column name (lowercased, or `"*"` for wildcard projection).
    pub column: String,
}

/// Result of AST-level SQL RBAC extraction for one SQL payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedSqlRbac {
    /// Highest-privilege verb observed anywhere in the statement (including CTEs).
    pub verb: SqlVerb,
    /// All verbs observed across statements and nested data-modifying CTEs.
    pub all_verbs: BTreeSet<SqlVerb>,
    /// All real relations referenced (excluding local CTE aliases).
    pub relations: Vec<QualifiedRelation>,
    /// All column references touched across `SELECT`, `WHERE`, `JOIN`, `SET`, `INSERT`, `RETURNING`.
    pub columns: Vec<ColumnRef>,
    /// True when the query contains `FOR UPDATE` / `FOR SHARE` row locking.
    pub has_locking_clause: bool,
    /// True when the query invokes volatile functions (`now()`, `random()`, `nextval()`, `currval()`).
    pub has_volatile_expr: bool,
}

/// Extracts `(SqlVerb, Vec<QualifiedRelation>, Vec<ColumnRef>)` recursively from SQL ASTs.
pub struct AstSqlRbacExtractor;

impl AstSqlRbacExtractor {
    /// Parses `sql` under `dialect` and extracts verbs, qualified relations, and column refs.
    /// Fails closed with [`ParityError::PermissionDenied`] on empty or unparseable SQL.
    pub fn extract(
        sql: &str,
        dialect: SqlDialectKind,
        default_schema: &str,
    ) -> Result<ExtractedSqlRbac> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return Err(ParityError::InvalidArgument(
                "empty SQL statement".to_string(),
            ));
        }

        let stmts = match dialect {
            SqlDialectKind::Postgres => Parser::parse_sql(&PostgreSqlDialect {}, trimmed),
            SqlDialectKind::Mysql => Parser::parse_sql(&MySqlDialect {}, trimmed),
            SqlDialectKind::Generic => Parser::parse_sql(&GenericDialect {}, trimmed),
        }
        .map_err(|e| {
            ParityError::PermissionDenied(format!("SQL AST parse failed (fail-closed): {e}"))
        })?;

        if stmts.is_empty() {
            return Err(ParityError::InvalidArgument(
                "no SQL statements found".to_string(),
            ));
        }

        let mut acc = WalkAcc {
            default_schema: default_schema.to_ascii_lowercase(),
            all_verbs: BTreeSet::new(),
            relations: BTreeSet::new(),
            columns: BTreeSet::new(),
            cte_names: BTreeSet::new(),
            has_locking_clause: false,
            has_volatile_expr: false,
        };

        for stmt in &stmts {
            walk_statement(stmt, &mut acc);
        }

        let verb = acc
            .all_verbs
            .iter()
            .copied()
            .max_by_key(|v| v.privilege_rank())
            .unwrap_or(SqlVerb::Ddl);

        let relations: Vec<QualifiedRelation> = acc
            .relations
            .into_iter()
            .filter(|r| {
                r.catalog.is_some()
                    || r.schema != acc.default_schema
                    || !acc.cte_names.contains(&r.table)
            })
            .collect();

        Ok(ExtractedSqlRbac {
            verb,
            all_verbs: acc.all_verbs,
            relations,
            columns: acc.columns.into_iter().collect(),
            has_locking_clause: acc.has_locking_clause,
            has_volatile_expr: acc.has_volatile_expr,
        })
    }
}

struct WalkAcc {
    default_schema: String,
    all_verbs: BTreeSet<SqlVerb>,
    relations: BTreeSet<QualifiedRelation>,
    columns: BTreeSet<ColumnRef>,
    cte_names: BTreeSet<String>,
    has_locking_clause: bool,
    has_volatile_expr: bool,
}

impl WalkAcc {
    fn push_object_name(&mut self, name: &sqlparser::ast::ObjectName) {
        let parts: Vec<String> = name
            .0
            .iter()
            .map(|p| {
                p.to_string()
                    .trim_matches('"')
                    .trim_matches('`')
                    .to_ascii_lowercase()
            })
            .collect();
        let rel = match parts.as_slice() {
            [table] => QualifiedRelation {
                catalog: None,
                schema: self.default_schema.clone(),
                table: table.clone(),
            },
            [schema, table] => QualifiedRelation {
                catalog: None,
                schema: schema.clone(),
                table: table.clone(),
            },
            [catalog, schema, table, ..] => QualifiedRelation {
                catalog: Some(catalog.clone()),
                schema: schema.clone(),
                table: table.clone(),
            },
            [] => return,
        };
        self.relations.insert(rel);
    }

    fn push_col(&mut self, qualifier: Option<String>, col: impl Into<String>) {
        self.columns.insert(ColumnRef {
            qualifier: qualifier
                .map(|q| q.trim_matches('"').trim_matches('`').to_ascii_lowercase()),
            column: col
                .into()
                .trim_matches('"')
                .trim_matches('`')
                .to_ascii_lowercase(),
        });
    }
}

fn walk_statement(stmt: &Statement, acc: &mut WalkAcc) {
    match stmt {
        Statement::Query(query) => {
            acc.all_verbs.insert(SqlVerb::Select);
            walk_query(query, acc);
        }
        Statement::Insert(ins) => {
            acc.all_verbs.insert(SqlVerb::Insert);
            if let TableObject::TableName(name) = &ins.table {
                acc.push_object_name(name);
            }
            for col in &ins.columns {
                if let Some(last) = col.0.last() {
                    acc.push_col(None, last.to_string());
                }
            }
            if let Some(src) = &ins.source {
                walk_query(src, acc);
            }
            if let Some(ret) = &ins.returning {
                for item in ret {
                    walk_select_item(item, acc);
                }
            }
        }
        Statement::Update(upd) => {
            acc.all_verbs.insert(SqlVerb::Update);
            walk_table_with_joins(&upd.table, acc);
            if let Some(from) = &upd.from {
                match from {
                    UpdateTableFromKind::BeforeSet(tables)
                    | UpdateTableFromKind::AfterSet(tables) => {
                        for t in tables {
                            walk_table_with_joins(t, acc);
                        }
                    }
                }
            }
            for assign in &upd.assignments {
                match &assign.target {
                    AssignmentTarget::ColumnName(obj) => {
                        if let Some(last) = obj.0.last() {
                            acc.push_col(None, last.to_string());
                        }
                    }
                    AssignmentTarget::Tuple(objs) => {
                        for obj in objs {
                            if let Some(last) = obj.0.last() {
                                acc.push_col(None, last.to_string());
                            }
                        }
                    }
                }
                walk_expr(&assign.value, acc);
            }
            if let Some(sel) = &upd.selection {
                walk_expr(sel, acc);
            }
            if let Some(ret) = &upd.returning {
                for item in ret {
                    walk_select_item(item, acc);
                }
            }
        }
        Statement::Delete(del) => {
            acc.all_verbs.insert(SqlVerb::Delete);
            for t in &del.tables {
                acc.push_object_name(t);
            }
            match &del.from {
                FromTable::WithFromKeyword(tables) | FromTable::WithoutKeyword(tables) => {
                    for t in tables {
                        walk_table_with_joins(t, acc);
                    }
                }
            }
            if let Some(using) = &del.using {
                for t in using {
                    walk_table_with_joins(t, acc);
                }
            }
            if let Some(sel) = &del.selection {
                walk_expr(sel, acc);
            }
            if let Some(ret) = &del.returning {
                for item in ret {
                    walk_select_item(item, acc);
                }
            }
        }
        Statement::Truncate(trunc) => {
            acc.all_verbs.insert(SqlVerb::Truncate);
            for target in &trunc.table_names {
                acc.push_object_name(&target.name);
            }
        }
        Statement::Copy { source, .. } => {
            acc.all_verbs.insert(SqlVerb::Copy);
            match source {
                CopySource::Table {
                    table_name,
                    columns,
                } => {
                    acc.push_object_name(table_name);
                    for c in columns {
                        acc.push_col(None, c.value.clone());
                    }
                }
                CopySource::Query(q) => walk_query(q, acc),
            }
        }
        Statement::Grant(_) | Statement::Revoke(_) => {
            acc.all_verbs.insert(SqlVerb::Grant);
        }
        Statement::Set(set) => {
            let text = set.to_string().to_ascii_uppercase();
            if text.contains("ROLE") || text.contains("SESSION AUTHORIZATION") {
                acc.all_verbs.insert(SqlVerb::Grant);
            } else {
                acc.all_verbs.insert(SqlVerb::Select);
            }
        }
        Statement::CreateTable(ct) => {
            acc.all_verbs.insert(SqlVerb::Ddl);
            acc.push_object_name(&ct.name);
            if let Some(q) = &ct.query {
                walk_query(q, acc);
            }
        }
        Statement::AlterTable(at) => {
            acc.all_verbs.insert(SqlVerb::Ddl);
            acc.push_object_name(&at.name);
        }
        Statement::Drop { names, .. } => {
            acc.all_verbs.insert(SqlVerb::Ddl);
            for name in names {
                acc.push_object_name(name);
            }
        }
        Statement::CreateView(cv) => {
            acc.all_verbs.insert(SqlVerb::Ddl);
            acc.push_object_name(&cv.name);
            walk_query(&cv.query, acc);
        }
        Statement::CreateIndex(ci) => {
            acc.all_verbs.insert(SqlVerb::Ddl);
            acc.push_object_name(&ci.table_name);
        }
        Statement::Merge(m) => {
            acc.all_verbs.insert(SqlVerb::Update);
            walk_table_factor(&m.table, acc);
            walk_table_factor(&m.source, acc);
            walk_expr(&m.on, acc);
        }
        Statement::Explain { statement, .. } => {
            acc.all_verbs.insert(SqlVerb::Select);
            walk_statement(statement, acc);
        }
        Statement::ShowTables { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowStatus { .. } => {
            acc.all_verbs.insert(SqlVerb::Select);
        }
        _ => {
            acc.all_verbs.insert(SqlVerb::Ddl);
        }
    }
}

fn walk_query(query: &Query, acc: &mut WalkAcc) {
    if !query.locks.is_empty() {
        acc.has_locking_clause = true;
    }
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            acc.cte_names
                .insert(cte.alias.name.value.to_ascii_lowercase());
            walk_query(&cte.query, acc);
        }
    }
    walk_set_expr(&query.body, acc);
}

fn walk_set_expr(body: &SetExpr, acc: &mut WalkAcc) {
    match body {
        SetExpr::Select(select) => {
            for item in &select.projection {
                walk_select_item(item, acc);
            }
            for from in &select.from {
                walk_table_with_joins(from, acc);
            }
            if let Some(sel) = &select.selection {
                walk_expr(sel, acc);
            }
            if let Some(hav) = &select.having {
                walk_expr(hav, acc);
            }
        }
        SetExpr::Query(sub) => walk_query(sub, acc),
        SetExpr::SetOperation { left, right, .. } => {
            walk_set_expr(left, acc);
            walk_set_expr(right, acc);
        }
        SetExpr::Insert(stmt)
        | SetExpr::Update(stmt)
        | SetExpr::Delete(stmt)
        | SetExpr::Merge(stmt) => {
            walk_statement(stmt, acc);
        }
        SetExpr::Table(t) => {
            if let Some(name) = &t.table_name {
                let schema = t
                    .schema_name
                    .as_ref()
                    .map(|s| s.value.as_str())
                    .unwrap_or(&acc.default_schema)
                    .to_ascii_lowercase();
                acc.relations.insert(QualifiedRelation {
                    catalog: None,
                    schema,
                    table: name.value.to_ascii_lowercase(),
                });
            }
        }
        SetExpr::Values(v) => {
            for row in &v.rows {
                for expr in &row.content {
                    walk_expr(expr, acc);
                }
            }
        }
    }
}

fn walk_table_with_joins(twj: &TableWithJoins, acc: &mut WalkAcc) {
    walk_table_factor(&twj.relation, acc);
    for join in &twj.joins {
        walk_table_factor(&join.relation, acc);
        match &join.join_operator {
            sqlparser::ast::JoinOperator::Inner(c)
            | sqlparser::ast::JoinOperator::LeftOuter(c)
            | sqlparser::ast::JoinOperator::RightOuter(c)
            | sqlparser::ast::JoinOperator::FullOuter(c)
            | sqlparser::ast::JoinOperator::Join(c)
            | sqlparser::ast::JoinOperator::Left(c)
            | sqlparser::ast::JoinOperator::Right(c)
            | sqlparser::ast::JoinOperator::LeftSemi(c)
            | sqlparser::ast::JoinOperator::RightSemi(c)
            | sqlparser::ast::JoinOperator::LeftAnti(c)
            | sqlparser::ast::JoinOperator::RightAnti(c)
            | sqlparser::ast::JoinOperator::CrossJoin(c)
            | sqlparser::ast::JoinOperator::StraightJoin(c) => {
                if let sqlparser::ast::JoinConstraint::On(expr) = c {
                    walk_expr(expr, acc);
                }
            }
            _ => {}
        }
    }
}

fn walk_table_factor(tf: &TableFactor, acc: &mut WalkAcc) {
    match tf {
        TableFactor::Table { name, .. } => acc.push_object_name(name),
        TableFactor::Derived { subquery, .. } => walk_query(subquery, acc),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => walk_table_with_joins(table_with_joins, acc),
        _ => {}
    }
}

fn walk_select_item(item: &SelectItem, acc: &mut WalkAcc) {
    match item {
        SelectItem::UnnamedExpr(e)
        | SelectItem::ExprWithAlias { expr: e, .. }
        | SelectItem::ExprWithAliases { expr: e, .. } => {
            walk_expr(e, acc);
        }
        SelectItem::Wildcard(_) => {
            acc.push_col(None, "*");
        }
        SelectItem::QualifiedWildcard(kind, _) => {
            let qual = match kind {
                sqlparser::ast::SelectItemQualifiedWildcardKind::ObjectName(o) => {
                    Some(o.to_string())
                }
                sqlparser::ast::SelectItemQualifiedWildcardKind::Expr(e) => {
                    walk_expr(e, acc);
                    None
                }
            };
            acc.push_col(qual, "*");
        }
    }
}

fn walk_expr(expr: &Expr, acc: &mut WalkAcc) {
    match expr {
        Expr::Identifier(id) => acc.push_col(None, id.value.clone()),
        Expr::CompoundIdentifier(ids) => {
            if let Some(last) = ids.last() {
                let qual = if ids.len() >= 2 {
                    Some(ids[ids.len() - 2].value.clone())
                } else {
                    None
                };
                acc.push_col(qual, last.value.clone());
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            walk_expr(left, acc);
            walk_expr(right, acc);
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::Nested(inner)
        | Expr::IsNull(inner)
        | Expr::IsNotNull(inner)
        | Expr::Cast { expr: inner, .. } => walk_expr(inner, acc),
        Expr::Between {
            expr: e, low, high, ..
        } => {
            walk_expr(e, acc);
            walk_expr(low, acc);
            walk_expr(high, acc);
        }
        Expr::In {
            expr: e, target, ..
        } => {
            walk_expr(e, acc);
            match target {
                sqlparser::ast::InTarget::List(list) => {
                    for item in list {
                        walk_expr(item, acc);
                    }
                }
                sqlparser::ast::InTarget::Subquery(subquery) => walk_query(subquery, acc),
                sqlparser::ast::InTarget::Unnest(inner) => walk_expr(inner, acc),
                sqlparser::ast::InTarget::Table { name, .. } => acc.push_object_name(name),
            }
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => walk_query(sub, acc),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            if let Some(op) = operand {
                walk_expr(op, acc);
            }
            for branch in conditions {
                walk_expr(&branch.condition, acc);
                walk_expr(&branch.result, acc);
            }
            if let Some(el) = else_result {
                walk_expr(el, acc);
            }
        }
        Expr::Function(func) => {
            let fname = func.name.to_string().to_ascii_lowercase();
            let base = fname.rsplit('.').next().unwrap_or(&fname);
            if matches!(
                base,
                "now"
                    | "random"
                    | "rand"
                    | "nextval"
                    | "currval"
                    | "clock_timestamp"
                    | "statement_timestamp"
                    | "gen_random_uuid"
                    | "uuid"
            ) {
                acc.has_volatile_expr = true;
            }
            if let FunctionArguments::List(list) = &func.args {
                for arg in &list.args {
                    match arg {
                        sqlparser::ast::FunctionArg::Unnamed(
                            sqlparser::ast::FunctionArgExpr::Expr(e),
                        )
                        | sqlparser::ast::FunctionArg::Named {
                            arg: sqlparser::ast::FunctionArgExpr::Expr(e),
                            ..
                        } => walk_expr(e, acc),
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
}

/// Allow or deny rule evaluated by Layer-B [`PolicyRbacEvaluator`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableRbacRule {
    /// Schema name or `"*"` wildcard.
    pub schema: String,
    /// Table pattern supporting exact match or prefix glob (e.g. `"ledger_*"` or `"*"`).
    pub table_pattern: String,
    /// Verbs covered by this rule.
    pub verbs: BTreeSet<SqlVerb>,
    /// Columns explicitly denied on matching relations (even when table is allowed).
    #[serde(default)]
    pub denied_columns: BTreeSet<String>,
    /// True = deny rule (takes precedence over allow rules); false = allow rule.
    pub is_deny: bool,
}

impl TableRbacRule {
    /// Returns `true` when `rel` matches this rule's `(schema, table_pattern)`.
    #[must_use]
    pub fn matches_relation(&self, rel: &QualifiedRelation) -> bool {
        let schema_ok = self.schema == "*" || self.schema.eq_ignore_ascii_case(&rel.schema);
        if !schema_ok {
            return false;
        }
        glob_match(&self.table_pattern.to_ascii_lowercase(), &rel.table)
    }
}

/// Compiled per-tenant/route RBAC policy matrix loaded from the control-DB read replica.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TenantRbacPolicy {
    /// Canonical tenant UUID owning this policy.
    pub tenant_uuid: String,
    /// Ordered allow/deny table/column rules.
    pub rules: Vec<TableRbacRule>,
}

/// Backing store for tenant RBAC policies (models control-DB read replica with primary fallback).
#[async_trait]
pub trait RbacPolicyStore: Send + Sync {
    /// Loads the compiled [`TenantRbacPolicy`] for `(tenant_pk, route_pk)` filtered by tenant.
    async fn load_policy(&self, key: &CacheKey) -> Result<Option<TenantRbacPolicy>>;
}

/// In-memory [`RbacPolicyStore`] implementing [`CacheLoader`] for deterministic testing.
#[derive(Default)]
pub struct InMemoryRbacPolicyStore {
    policies: RwLock<HashMap<CacheKey, TenantRbacPolicy>>,
}

impl InMemoryRbacPolicyStore {
    /// Creates an empty [`InMemoryRbacPolicyStore`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Upserts a policy for `(tenant_uuid, route_id)` and returns its numeric [`CacheKey`].
    pub fn upsert(
        &self,
        tenant_uuid: &str,
        route_id: &str,
        policy: TenantRbacPolicy,
    ) -> Result<CacheKey> {
        let uuid = parse_canonical_uuid(tenant_uuid)?;
        let key = CacheKey::new(derive_tenant_pk(uuid), derive_route_pk(uuid, route_id));
        self.policies.write().insert(key, policy);
        Ok(key)
    }

    /// Revokes the policy for `key` (subsequent loads return `None` -> fail closed).
    pub fn remove(&self, key: &CacheKey) {
        self.policies.write().remove(key);
    }
}

#[async_trait]
impl RbacPolicyStore for InMemoryRbacPolicyStore {
    async fn load_policy(&self, key: &CacheKey) -> Result<Option<TenantRbacPolicy>> {
        Ok(self.policies.read().get(key).cloned())
    }
}

struct PolicyStoreLoaderAdapter {
    store: Arc<dyn RbacPolicyStore>,
}

#[async_trait]
impl CacheLoader<CacheKey, TenantRbacPolicy> for PolicyStoreLoaderAdapter {
    async fn load(&self, key: &CacheKey) -> Result<Option<TenantRbacPolicy>> {
        self.store.load_policy(key).await
    }
}

/// Caller context supplied to [`PolicyRbacEvaluator::authorize_sql`].
#[derive(Debug, Clone)]
pub struct SqlAuthContext {
    /// Canonical tenant UUID from validated OIDC JWT / SPIFFE SVID.
    pub tenant_uuid: String,
    /// Target route identifier.
    pub route_id: String,
    /// Validated OIDC scopes (`database:read`, `database:write`, `database:admin`, etc.).
    pub oidc_scopes: Vec<String>,
    /// Active default schema (e.g. `"public"`).
    pub default_schema: String,
    /// Wire dialect (`Postgres`, `Mysql`, or `Generic`).
    pub dialect: SqlDialectKind,
}

/// Evaluates Layer-A OIDC verb ceilings and Layer-B table/column RBAC rules cached
/// inside [`GenGuardedRouteCache`], failing closed with wire-native errors and OTel counts.
pub struct PolicyRbacEvaluator {
    cache: Arc<GenGuardedRouteCache<CacheKey, TenantRbacPolicy>>,
    metrics: ProxyMetrics,
}

impl PolicyRbacEvaluator {
    /// Creates a [`PolicyRbacEvaluator`] backed by `store` and `metrics`.
    #[must_use]
    pub fn new(store: Arc<dyn RbacPolicyStore>, metrics: ProxyMetrics) -> Self {
        let loader = Arc::new(PolicyStoreLoaderAdapter { store });
        let cache = Arc::new(GenGuardedRouteCache::new(
            loader,
            4096,
            4096,
            metrics.clone(),
        ));
        Self { cache, metrics }
    }

    /// Invalidates the cached policy for `key` immediately (e.g. on `nest:dbproxy:policy:updated`).
    pub fn invalidate_key(&self, key: &CacheKey) -> u64 {
        self.cache.invalidate(key)
    }

    /// Invalidates every cached RBAC policy across all tenants/routes.
    pub fn invalidate_all(&self) {
        self.cache.invalidate_all();
    }

    /// Authorizes `sql` for `ctx` before any backend pool checkout.
    /// Returns [`ExtractedSqlRbac`] when permitted, or fails closed with
    /// [`ParityError::PermissionDenied`] (PG `42501`, MySQL `1142`, gRPC `PermissionDenied`).
    pub async fn authorize_sql(&self, ctx: &SqlAuthContext, sql: &str) -> Result<ExtractedSqlRbac> {
        let key = CacheKey::from_canonical_ingress(&ctx.tenant_uuid, &ctx.route_id)?;
        let extracted = match AstSqlRbacExtractor::extract(sql, ctx.dialect, &ctx.default_schema) {
            Ok(e) => e,
            Err(err) => {
                self.metrics.record_rbac_deny(&ctx.tenant_uuid, "PARSE");
                return Err(err);
            }
        };

        // Layer A: OIDC JWT scope verb ceiling across EVERY verb present in the AST.
        for verb in &extracted.all_verbs {
            if !oidc_scopes_permit_verb(&ctx.oidc_scopes, *verb) {
                self.metrics
                    .record_rbac_deny(&ctx.tenant_uuid, verb.as_str());
                tracing::warn!(
                    tenant_id = %ctx.tenant_uuid,
                    verb = verb.as_str(),
                    "AST SQL RBAC Layer-A OIDC scope denial"
                );
                return Err(ParityError::PermissionDenied(format!(
                    "OIDC scopes do not permit {} (requires {})",
                    verb.as_str(),
                    verb.required_oidc_scope()
                )));
            }
        }

        // Layer B: fine-grained table/column grant matrix cached in GenGuardedRouteCache.
        let Some(policy) = self.cache.ensure_loaded(&key).await? else {
            self.metrics
                .record_rbac_deny(&ctx.tenant_uuid, extracted.verb.as_str());
            return Err(ParityError::PermissionDenied(
                "no RBAC policy loaded for tenant/route (fail-closed)".to_string(),
            ));
        };

        if policy.tenant_uuid != ctx.tenant_uuid {
            self.metrics
                .record_rbac_deny(&ctx.tenant_uuid, extracted.verb.as_str());
            return Err(ParityError::PermissionDenied(
                "policy tenant mismatch (fail-closed)".to_string(),
            ));
        }

        for rel in &extracted.relations {
            for verb in &extracted.all_verbs {
                if let Err(msg) =
                    evaluate_relation_rules(&policy.rules, rel, *verb, &extracted.columns)
                {
                    self.metrics
                        .record_rbac_deny(&ctx.tenant_uuid, verb.as_str());
                    tracing::warn!(
                        tenant_id = %ctx.tenant_uuid,
                        relation = %rel.schema_table(),
                        verb = verb.as_str(),
                        "AST SQL RBAC Layer-B relation/column denial"
                    );
                    return Err(ParityError::PermissionDenied(msg));
                }
            }
        }

        // Explicit COPY / GRANT without explicit table relation still requires an allow rule.
        if extracted.relations.is_empty()
            && matches!(
                extracted.verb,
                SqlVerb::Copy | SqlVerb::Grant | SqlVerb::Ddl
            )
        {
            let allowed = policy
                .rules
                .iter()
                .any(|r| !r.is_deny && r.schema == "*" && r.verbs.contains(&extracted.verb));
            if !allowed {
                self.metrics
                    .record_rbac_deny(&ctx.tenant_uuid, extracted.verb.as_str());
                return Err(ParityError::PermissionDenied(format!(
                    "permission denied for verb {}",
                    extracted.verb.as_str()
                )));
            }
        }

        Ok(extracted)
    }
}

impl ConfigInvalidationSink for PolicyRbacEvaluator {
    fn on_config_event(&self, event: &ConfigUpdateEvent) {
        if event.channel.ends_with(":policy:updated")
            || event.config_key == "policies"
            || event.config_key == "*"
        {
            self.invalidate_all();
        }
    }
}

fn evaluate_relation_rules(
    rules: &[TableRbacRule],
    rel: &QualifiedRelation,
    verb: SqlVerb,
    columns: &[ColumnRef],
) -> std::result::Result<(), String> {
    let mut explicitly_allowed = false;

    for rule in rules {
        if !rule.matches_relation(rel) || !rule.verbs.contains(&verb) {
            continue;
        }
        if rule.is_deny {
            if rule.denied_columns.is_empty() {
                return Err(format!(
                    "permission denied for relation {} (verb {})",
                    rel.schema_table(),
                    verb.as_str()
                ));
            }
            for col in columns {
                if col.column == "*" || rule.denied_columns.contains(&col.column) {
                    return Err(format!(
                        "permission denied for column {}.{} (verb {})",
                        rel.schema_table(),
                        col.column,
                        verb.as_str()
                    ));
                }
            }
        } else {
            for col in columns {
                if (col.column == "*" && !rule.denied_columns.is_empty())
                    || rule.denied_columns.contains(&col.column)
                {
                    return Err(format!(
                        "permission denied for restricted column {}.{} (verb {})",
                        rel.schema_table(),
                        col.column,
                        verb.as_str()
                    ));
                }
            }
            explicitly_allowed = true;
        }
    }

    if explicitly_allowed {
        Ok(())
    } else {
        Err(format!(
            "permission denied for relation {} (verb {})",
            rel.schema_table(),
            verb.as_str()
        ))
    }
}

/// Checks Layer-A OIDC scopes against `verb`.
#[must_use]
pub fn oidc_scopes_permit_verb(scopes: &[String], verb: SqlVerb) -> bool {
    let has_admin = scopes
        .iter()
        .any(|s| s == "database:admin" || s == "query:admin" || s == "*:admin");
    let has_write = has_admin
        || scopes
            .iter()
            .any(|s| s == "database:write" || s == "query:write" || s == "*:write");
    let has_read = has_write
        || scopes
            .iter()
            .any(|s| s == "database:read" || s == "query:read" || s == "*:read");

    match verb {
        SqlVerb::Select => has_read,
        SqlVerb::Insert | SqlVerb::Update | SqlVerb::Delete => has_write,
        SqlVerb::Truncate | SqlVerb::Copy | SqlVerb::Grant | SqlVerb::Ddl => has_admin,
    }
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        return text.starts_with(prefix);
    }
    if let Some(suffix) = pattern.strip_prefix('*') {
        return text.ends_with(suffix);
    }
    pattern == text
}

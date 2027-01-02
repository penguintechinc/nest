//! Session-pinning detector (`PinningInspector`) and benign startup parameter
//! normalizer (`StartupParamNormalizer`) matching AWS RDS Proxy pinning semantics
//! and emitting OTel pinning counters and gauges.

use std::collections::BTreeMap;

use sqlparser::ast::{Set, Statement};
use sqlparser::dialect::{GenericDialect, PostgreSqlDialect};
use sqlparser::parser::Parser;

use crate::metrics::ProxyMetrics;

/// SQL reset statement issued to PostgreSQL backends before recycling a pinned socket.
pub const PG_RESET_SQL: &str = "DISCARD ALL";

/// MySQL wire command byte for `COM_RESET_CONNECTION` (`0x1F`).
pub const MYSQL_COM_RESET_CONNECTION: u8 = 0x1F;

/// Driver startup session parameters absorbed safely without pinning a backend socket.
pub const BENIGN_STARTUP_PARAMS: &[&str] = &[
    "application_name",
    "client_encoding",
    "datestyle",
    "timezone",
    "extra_float_digits",
];

/// Database engine family for telemetry labels and disconnect reset commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbEngine {
    /// PostgreSQL wire protocol v3.0.
    Postgres,
    /// MySQL / MariaDB wire protocol v10.
    Mysql,
}

impl DbEngine {
    /// Bounded OTel label string for this engine.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
        }
    }

    /// Returns the reset command bytes (`DISCARD ALL` for PG or `[0x1F]` for MySQL).
    #[must_use]
    pub fn disconnect_reset_command(self) -> &'static [u8] {
        match self {
            Self::Postgres => PG_RESET_SQL.as_bytes(),
            Self::Mysql => &[MYSQL_COM_RESET_CONNECTION],
        }
    }
}

/// All six RDS Proxy session-pinning triggers tracked by [`PinningInspector`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PinReason {
    /// `CREATE TEMP TABLE` / `CREATE TEMPORARY TABLE`.
    TempTable,
    /// Session-scoped `pg_advisory_lock*` or MySQL `GET_LOCK()`.
    AdvisoryLock,
    /// PostgreSQL `LISTEN` / `UNLISTEN`.
    ListenNotify,
    /// Non-local, non-benign `SET <param> = ...` / `SET SESSION ...`.
    SessionVariable,
    /// Named `Parse('P')` (`stmt_name != ""`) or SQL `PREPARE`.
    NamedPreparedStatement,
    /// `DECLARE <cursor> CURSOR WITH HOLD`.
    WithHoldCursor,
}

impl PinReason {
    /// Bounded OTel label string matching spec §3.3.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TempTable => "temp_table",
            Self::AdvisoryLock => "advisory_lock",
            Self::ListenNotify => "listen_notify",
            Self::SessionVariable => "session_variable",
            Self::NamedPreparedStatement => "named_prepared_stmt",
            Self::WithHoldCursor => "with_hold_cursor",
        }
    }
}

/// Current multiplexing vs pinning state of a client session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPinState {
    /// Session safely returns its backend socket on every transaction boundary.
    Multiplexed,
    /// Session is pinned to a dedicated backend socket until disconnect.
    Pinned(PinReason),
}

/// Normalizes and remembers benign driver startup `SET` statements so client
/// handshakes do not needlessly pin pooled backend sockets.
#[derive(Debug, Default, Clone)]
pub struct StartupParamNormalizer {
    params: BTreeMap<String, String>,
}

impl StartupParamNormalizer {
    /// Creates an empty [`StartupParamNormalizer`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if `param_name` is in [`BENIGN_STARTUP_PARAMS`] (case-insensitive).
    #[must_use]
    pub fn is_benign_param(param_name: &str) -> bool {
        let lower = param_name.trim().trim_matches('"').to_ascii_lowercase();
        BENIGN_STARTUP_PARAMS.contains(&lower.as_str())
    }

    /// Inspects a `SET` SQL statement; if it sets only a benign startup parameter,
    /// absorbs `(name, value)` and returns `true` (indicating no pin is required).
    pub fn try_absorb_set_sql(&mut self, sql: &str) -> bool {
        let trimmed = sql.trim().trim_end_matches(';').trim();
        let upper = trimmed.to_ascii_uppercase();
        if !upper.starts_with("SET ") {
            return false;
        }
        let rest = trimmed[4..].trim();
        let rest = strip_leading_keyword(rest, "SESSION");
        let rest = strip_leading_keyword(rest, "LOCAL");

        let (raw_key, raw_val) = if let Some((k, v)) = rest.split_once('=') {
            (k.trim(), v.trim())
        } else if let Some((k, v)) = split_case_insensitive(rest, " TO ") {
            (k.trim(), v.trim())
        } else if rest.to_ascii_uppercase().starts_with("TIME ZONE ") {
            ("timezone", rest[10..].trim())
        } else {
            return false;
        };

        let normalized_key = raw_key
            .trim()
            .trim_matches('"')
            .replace(' ', "")
            .to_ascii_lowercase();
        if !Self::is_benign_param(&normalized_key) {
            return false;
        }
        self.params
            .insert(normalized_key, raw_val.trim_matches('\'').to_string());
        true
    }

    /// Returns the absorbed benign startup parameters recorded for this session.
    #[must_use]
    pub fn absorbed_params(&self) -> &BTreeMap<String, String> {
        &self.params
    }
}

/// Evaluates SQL statements and wire protocol frames for session-pinning triggers
/// and reports pin/unpin lifecycle transitions to [`ProxyMetrics`].
#[derive(Clone)]
pub struct PinningInspector {
    engine: DbEngine,
    metrics: ProxyMetrics,
}

impl PinningInspector {
    /// Creates a [`PinningInspector`] for `engine` publishing metrics to `metrics`.
    #[must_use]
    pub fn new(engine: DbEngine, metrics: ProxyMetrics) -> Self {
        Self { engine, metrics }
    }

    /// Inspects a SQL query string, absorbing benign startup `SET` statements via
    /// `normalizer` and returning `Some(PinReason)` if the query requires pinning.
    pub fn inspect_sql(
        &self,
        sql: &str,
        normalizer: &mut StartupParamNormalizer,
    ) -> Option<PinReason> {
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return None;
        }
        if normalizer.try_absorb_set_sql(trimmed) {
            return None;
        }

        let upper = trimmed.to_ascii_uppercase();

        if upper.starts_with("SET LOCAL ") || upper.starts_with("SET TRANSACTION ") {
            return None;
        }
        if upper.starts_with("LISTEN ") || upper.starts_with("UNLISTEN ") || upper == "UNLISTEN *" {
            return Some(PinReason::ListenNotify);
        }
        if upper.starts_with("PREPARE ") {
            return Some(PinReason::NamedPreparedStatement);
        }
        if upper.starts_with("DECLARE ") && upper.contains("WITH HOLD") {
            return Some(PinReason::WithHoldCursor);
        }
        if is_session_advisory_lock(&upper) {
            return Some(PinReason::AdvisoryLock);
        }
        if (upper.starts_with("CREATE TEMP ") || upper.starts_with("CREATE TEMPORARY "))
            && upper.contains("TABLE")
        {
            return Some(PinReason::TempTable);
        }

        let parsed = Parser::parse_sql(&PostgreSqlDialect {}, trimmed)
            .or_else(|_| Parser::parse_sql(&GenericDialect {}, trimmed));
        if let Ok(stmts) = parsed {
            for stmt in stmts {
                if let Some(reason) = inspect_statement_ast(&stmt, normalizer) {
                    return Some(reason);
                }
            }
        } else if upper.starts_with("SET ") && !upper.starts_with("SET LOCAL ") {
            return Some(PinReason::SessionVariable);
        }

        None
    }

    /// Inspects a PostgreSQL Extended Query Protocol `Parse('P')` statement name.
    /// Unnamed statements (`""`) stay multiplexed; named statements pin the session.
    #[must_use]
    pub fn inspect_pg_parse(&self, statement_name: &str) -> Option<PinReason> {
        if statement_name.is_empty() {
            None
        } else {
            Some(PinReason::NamedPreparedStatement)
        }
    }

    /// Transitions `state` to `Pinned(reason)` if not already pinned, emitting OTel metrics.
    pub fn apply_pin(&self, state: &mut SessionPinState, reason: PinReason) -> bool {
        if matches!(state, SessionPinState::Multiplexed) {
            *state = SessionPinState::Pinned(reason);
            self.metrics
                .record_session_pinned(self.engine.as_str(), reason.as_str());
            tracing::debug!(
                engine = self.engine.as_str(),
                reason = reason.as_str(),
                "client session pinned to backend socket"
            );
            true
        } else {
            false
        }
    }

    /// Releases a pinned session on disconnect, decrementing active-pinned OTel gauge
    /// and returning the backend reset command bytes (`DISCARD ALL` / `COM_RESET_CONNECTION`).
    pub fn release_on_disconnect(&self, state: &mut SessionPinState) -> Option<&'static [u8]> {
        if let SessionPinState::Pinned(reason) = *state {
            *state = SessionPinState::Multiplexed;
            self.metrics
                .record_session_unpinned(self.engine.as_str(), reason.as_str());
            Some(self.engine.disconnect_reset_command())
        } else {
            None
        }
    }
}

fn inspect_statement_ast(
    stmt: &Statement,
    normalizer: &mut StartupParamNormalizer,
) -> Option<PinReason> {
    match stmt {
        Statement::CreateTable(ct) if ct.temporary => Some(PinReason::TempTable),
        Statement::Declare { stmts, .. } => {
            for d in stmts {
                let text = d.to_string().to_ascii_uppercase();
                if text.contains("WITH HOLD") {
                    return Some(PinReason::WithHoldCursor);
                }
            }
            None
        }
        Statement::Prepare { .. } => Some(PinReason::NamedPreparedStatement),
        Statement::Set(set) => match set {
            Set::SingleAssignment {
                scope, variable, ..
            } => {
                if scope.as_ref().is_some_and(|s| {
                    s.to_string().eq_ignore_ascii_case("LOCAL")
                        || s.to_string().eq_ignore_ascii_case("TRANSACTION")
                }) {
                    return None;
                }
                let var_name = variable.to_string();
                if StartupParamNormalizer::is_benign_param(&var_name) {
                    normalizer
                        .params
                        .insert(var_name.to_ascii_lowercase(), "absorbed".to_string());
                    None
                } else {
                    Some(PinReason::SessionVariable)
                }
            }
            Set::SetTimeZone { local, .. } => {
                if *local {
                    None
                } else {
                    normalizer
                        .params
                        .insert("timezone".to_string(), "absorbed".to_string());
                    None
                }
            }
            Set::SetNames { .. } | Set::SetNamesDefault {} => {
                normalizer
                    .params
                    .insert("client_encoding".to_string(), "absorbed".to_string());
                None
            }
            Set::SetTransaction { .. } => None,
            _ => Some(PinReason::SessionVariable),
        },
        _ => None,
    }
}

fn is_session_advisory_lock(upper_sql: &str) -> bool {
    if upper_sql.contains("GET_LOCK(") {
        return true;
    }
    let is_pg_advisory = upper_sql.contains("PG_ADVISORY_LOCK")
        || upper_sql.contains("PG_TRY_ADVISORY_LOCK")
        || upper_sql.contains("PG_ADVISORY_UNLOCK");
    let is_xact = upper_sql.contains("PG_ADVISORY_XACT_LOCK")
        || upper_sql.contains("PG_TRY_ADVISORY_XACT_LOCK");
    is_pg_advisory && !is_xact
}

fn strip_leading_keyword<'a>(input: &'a str, kw: &str) -> &'a str {
    let upper = input.to_ascii_uppercase();
    let prefix = format!("{kw} ");
    if upper.starts_with(&prefix) {
        input[prefix.len()..].trim_start()
    } else {
        input
    }
}

fn split_case_insensitive<'a>(input: &'a str, needle: &str) -> Option<(&'a str, &'a str)> {
    let upper = input.to_ascii_uppercase();
    let idx = upper.find(needle)?;
    Some((&input[..idx], &input[idx + needle.len()..]))
}

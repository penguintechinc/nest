//! Transaction-level connection multiplexer (`TransactionMultiplexer`) decoupling
//! thousands of client sessions from a bounded warm pool of upstream database sockets.
//! Decodes PostgreSQL v3.0 `ReadyForQuery('I'|'T'|'E')` and MySQL `OK`/`EOF`
//! `SERVER_STATUS_IN_TRANS` frames to reclaim idle sockets at transaction boundaries.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use parking_lot::Mutex;
use tokio::sync::Semaphore;

use crate::error::{ParityError, Result};
use crate::metrics::ProxyMetrics;
use crate::rds_proxy::pinning::{
    DbEngine, PinningInspector, SessionPinState, StartupParamNormalizer,
};

/// MySQL `SERVER_STATUS_IN_TRANS` bitmask in `OK`/`EOF` `status_flags`.
pub const MYSQL_SERVER_STATUS_IN_TRANS: u16 = 0x0001;

/// PostgreSQL v3.0 transaction status byte carried inside `ReadyForQuery` (`'Z'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgTxStatus {
    /// `'I'`: idle (not in a transaction block) — safe to reclaim socket.
    Idle,
    /// `'T'`: in a transaction block — must keep socket bound to client.
    InTransaction,
    /// `'E'`: in a failed transaction block — must keep socket bound until `ROLLBACK`.
    FailedTransaction,
}

impl PgTxStatus {
    /// Returns `true` when the backend connection is idle outside a transaction.
    #[must_use]
    pub const fn is_idle(self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// Encodes a PostgreSQL v3.0 `ReadyForQuery` (`'Z'`) wire message (6 bytes).
#[must_use]
pub fn build_pg_ready_for_query(status: PgTxStatus) -> [u8; 6] {
    let b = match status {
        PgTxStatus::Idle => b'I',
        PgTxStatus::InTransaction => b'T',
        PgTxStatus::FailedTransaction => b'E',
    };
    [b'Z', 0, 0, 0, 5, b]
}

/// Decodes a PostgreSQL v3.0 `ReadyForQuery` (`'Z'`) wire frame from `frame`.
pub fn decode_pg_ready_for_query(frame: &[u8]) -> Result<PgTxStatus> {
    if frame.len() < 6 {
        return Err(ParityError::Protocol(
            "truncated PG ReadyForQuery frame".to_string(),
        ));
    }
    if frame[0] != b'Z' {
        return Err(ParityError::Protocol(format!(
            "expected PG ReadyForQuery tag 0x5a, got 0x{:02x}",
            frame[0]
        )));
    }
    let len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]);
    if len != 5 {
        return Err(ParityError::Protocol(format!(
            "invalid PG ReadyForQuery length {len}, expected 5"
        )));
    }
    match frame[5] {
        b'I' => Ok(PgTxStatus::Idle),
        b'T' => Ok(PgTxStatus::InTransaction),
        b'E' => Ok(PgTxStatus::FailedTransaction),
        other => Err(ParityError::Protocol(format!(
            "unknown PG ReadyForQuery status byte 0x{other:02x}"
        ))),
    }
}

/// Encodes a minimal MySQL v10 `OK_Packet` (header + payload) with `in_trans` flag.
#[must_use]
pub fn build_mysql_ok_packet(in_trans: bool) -> Vec<u8> {
    let flags: u16 = if in_trans {
        MYSQL_SERVER_STATUS_IN_TRANS
    } else {
        0x0002
    };
    let flags_le = flags.to_le_bytes();
    let payload = [0x00, 0x00, 0x00, flags_le[0], flags_le[1], 0x00, 0x00];
    let mut pkt = Vec::with_capacity(4 + payload.len());
    pkt.push(payload.len() as u8);
    pkt.push(0);
    pkt.push(0);
    pkt.push(1);
    pkt.extend_from_slice(&payload);
    pkt
}

/// Decodes MySQL `OK_Packet` (`0x00`) or `EOF_Packet` (`0xFE`) status flags
/// from a complete MySQL wire packet (4-byte header + payload) and returns
/// `(status_flags, in_transaction)`.
pub fn decode_mysql_status_flags(packet: &[u8]) -> Result<(u16, bool)> {
    if packet.len() < 9 {
        return Err(ParityError::Protocol(
            "truncated MySQL OK/EOF packet".to_string(),
        ));
    }
    let payload = &packet[4..];
    match payload[0] {
        0x00 => {
            // OK_Packet: 0x00 | lenenc affected_rows | lenenc last_insert_id | status_flags (2B)
            let (_, n1) = decode_lenenc_int(&payload[1..])?;
            let (_, n2) = decode_lenenc_int(&payload[1 + n1..])?;
            let pos = 1 + n1 + n2;
            if payload.len() < pos + 2 {
                return Err(ParityError::Protocol(
                    "MySQL OK_Packet missing status_flags".to_string(),
                ));
            }
            let flags = u16::from_le_bytes([payload[pos], payload[pos + 1]]);
            Ok((flags, (flags & MYSQL_SERVER_STATUS_IN_TRANS) != 0))
        }
        0xFE if payload.len() >= 5 && payload.len() < 9 => {
            // EOF_Packet: 0xFE | warnings (2B) | status_flags (2B)
            let flags = u16::from_le_bytes([payload[3], payload[4]]);
            Ok((flags, (flags & MYSQL_SERVER_STATUS_IN_TRANS) != 0))
        }
        other => Err(ParityError::Protocol(format!(
            "unexpected MySQL packet marker 0x{other:02x}"
        ))),
    }
}

fn decode_lenenc_int(buf: &[u8]) -> Result<(u64, usize)> {
    let first = *buf
        .first()
        .ok_or_else(|| ParityError::Protocol("empty lenenc integer".to_string()))?;
    match first {
        0..=0xFA => Ok((u64::from(first), 1)),
        0xFC if buf.len() >= 3 => Ok((u64::from(u16::from_le_bytes([buf[1], buf[2]])), 3)),
        0xFD if buf.len() >= 4 => Ok((
            u64::from(buf[1]) | (u64::from(buf[2]) << 8) | (u64::from(buf[3]) << 16),
            4,
        )),
        0xFE if buf.len() >= 9 => Ok((
            u64::from_le_bytes([
                buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8],
            ]),
            9,
        )),
        _ => Err(ParityError::Protocol("invalid lenenc integer".to_string())),
    }
}

/// Engine wire protocol selected for a [`TransactionMultiplexer`] pool.
pub type MultiplexEngine = DbEngine;

/// Outcome of executing a single statement over a backend connection.
#[derive(Debug, Clone)]
pub struct QueryOutcome {
    /// Raw wire trailer bytes (PG `ReadyForQuery` or MySQL `OK`/`EOF` packet).
    pub wire_trailer: Vec<u8>,
    /// Optional application payload returned by the backend.
    pub payload: Vec<u8>,
    /// Numeric backend socket ID that served the query.
    pub backend_conn_id: u64,
}

/// Async upstream database connection managed by [`TransactionMultiplexer`].
#[async_trait]
pub trait BackendConnection: Send + Sync {
    /// Unique numeric identifier of this physical backend socket.
    fn id(&self) -> u64;
    /// Executes `sql` on this backend socket and returns wire trailer + payload.
    async fn execute(&mut self, sql: &str) -> Result<QueryOutcome>;
    /// Resets backend session state (`DISCARD ALL` or `COM_RESET_CONNECTION`) before reuse.
    async fn reset_session(&mut self, reset_cmd: &[u8]) -> Result<()>;
}

/// Factory creating new upstream [`BackendConnection`] instances up to `max_connections`.
#[async_trait]
pub trait BackendFactory: Send + Sync {
    /// Opens a fresh authenticated backend socket.
    async fn connect(&self) -> Result<Box<dyn BackendConnection>>;
}

/// Configuration for [`TransactionMultiplexer`].
#[derive(Debug, Clone)]
pub struct MultiplexerConfig {
    /// Target database engine (`Postgres` or `Mysql`).
    pub engine: DbEngine,
    /// Hard cap on physical upstream backend connections opened simultaneously.
    pub max_connections: usize,
    /// Maximum time a client waits for a pooled socket before failing with `53300`.
    pub checkout_timeout: Duration,
}

impl Default for MultiplexerConfig {
    fn default() -> Self {
        Self {
            engine: DbEngine::Postgres,
            max_connections: 20,
            checkout_timeout: Duration::from_secs(5),
        }
    }
}

/// Stateful per-client session handle bound to a [`TransactionMultiplexer`].
pub struct ClientSessionHandle {
    pin_state: SessionPinState,
    normalizer: StartupParamNormalizer,
    bound_conn: Option<(
        Box<dyn BackendConnection>,
        tokio::sync::OwnedSemaphorePermit,
    )>,
}

impl Default for ClientSessionHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientSessionHandle {
    /// Creates a new unpinned client session with no bound backend socket.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pin_state: SessionPinState::Multiplexed,
            normalizer: StartupParamNormalizer::new(),
            bound_conn: None,
        }
    }

    /// Returns the current [`SessionPinState`] of this client session.
    #[must_use]
    pub const fn pin_state(&self) -> SessionPinState {
        self.pin_state
    }

    /// Returns `true` when this session currently holds an upstream backend socket.
    #[must_use]
    pub fn has_bound_backend(&self) -> bool {
        self.bound_conn.is_some()
    }

    /// Returns absorbed benign startup parameters recorded for this session.
    #[must_use]
    pub fn normalizer(&self) -> &StartupParamNormalizer {
        &self.normalizer
    }
}

/// Transaction-level connection multiplexer managing a bounded warm pool of
/// upstream backend sockets and enforcing RDS Proxy pinning semantics.
pub struct TransactionMultiplexer {
    config: MultiplexerConfig,
    factory: Arc<dyn BackendFactory>,
    inspector: PinningInspector,
    metrics: ProxyMetrics,
    permits: Arc<Semaphore>,
    idle_pool: Mutex<VecDeque<Box<dyn BackendConnection>>>,
    total_created: AtomicU64,
    active_checked_out: AtomicUsize,
    peak_checked_out: AtomicUsize,
}

impl TransactionMultiplexer {
    /// Creates a [`TransactionMultiplexer`] with `config`, `factory`, and `metrics`.
    #[must_use]
    pub fn new(
        config: MultiplexerConfig,
        factory: Arc<dyn BackendFactory>,
        metrics: ProxyMetrics,
    ) -> Self {
        let cap = config.max_connections.max(1);
        let inspector = PinningInspector::new(config.engine, metrics.clone());
        Self {
            config,
            factory,
            inspector,
            metrics,
            permits: Arc::new(Semaphore::new(cap)),
            idle_pool: Mutex::new(VecDeque::with_capacity(cap)),
            total_created: AtomicU64::new(0),
            active_checked_out: AtomicUsize::new(0),
            peak_checked_out: AtomicUsize::new(0),
        }
    }

    /// Total physical backend connections ever opened by this pool.
    #[must_use]
    pub fn total_backend_connections_created(&self) -> u64 {
        self.total_created.load(Ordering::Relaxed)
    }

    /// Peak simultaneous checked-out backend connections observed.
    #[must_use]
    pub fn peak_backend_connections(&self) -> usize {
        self.peak_checked_out.load(Ordering::Relaxed)
    }

    /// Number of idle warm sockets currently waiting in the pool.
    #[must_use]
    pub fn idle_backend_connections(&self) -> usize {
        self.idle_pool.lock().len()
    }

    /// Inspects a PG Extended Protocol `Parse('P')` statement name and pins `session`
    /// if the statement is named.
    pub fn observe_pg_parse(&self, session: &mut ClientSessionHandle, statement_name: &str) {
        if let Some(reason) = self.inspector.inspect_pg_parse(statement_name) {
            self.inspector.apply_pin(&mut session.pin_state, reason);
        }
    }

    /// Executes `sql` for `session`: checks out a warm backend socket if unbound,
    /// detects pinning triggers, executes `sql`, decodes PG `ReadyForQuery` or MySQL
    /// `SERVER_STATUS_IN_TRANS`, and immediately returns the socket to the warm pool
    /// if the backend is idle and the session is not pinned.
    pub async fn execute_query(
        &self,
        session: &mut ClientSessionHandle,
        sql: &str,
    ) -> Result<QueryOutcome> {
        let start = Instant::now();

        if let Some(reason) = self.inspector.inspect_sql(sql, &mut session.normalizer) {
            self.inspector.apply_pin(&mut session.pin_state, reason);
        }

        if session.bound_conn.is_none() {
            let (conn, permit) = self.checkout().await?;
            session.bound_conn = Some((conn, permit));
        }

        let outcome = {
            let Some((conn, _)) = session.bound_conn.as_mut() else {
                return Err(ParityError::Backend(
                    "bound connection missing after checkout".to_string(),
                ));
            };
            conn.execute(sql).await?
        };

        let backend_idle = match self.config.engine {
            DbEngine::Postgres => decode_pg_ready_for_query(&outcome.wire_trailer)?.is_idle(),
            DbEngine::Mysql => {
                let (_, in_trans) = decode_mysql_status_flags(&outcome.wire_trailer)?;
                !in_trans
            }
        };

        if backend_idle && matches!(session.pin_state, SessionPinState::Multiplexed) {
            if let Some((conn, permit)) = session.bound_conn.take() {
                self.return_to_pool(conn, permit);
            }
        }

        self.metrics
            .record_query_duration(self.config.engine.as_str(), start.elapsed().as_secs_f64());

        Ok(outcome)
    }

    /// Closes a client session: if pinned, sends `DISCARD ALL` / `COM_RESET_CONNECTION`
    /// to clean session state, decrements the active-pinned gauge, and returns the
    /// backend socket to the warm pool.
    pub async fn disconnect_session(&self, session: &mut ClientSessionHandle) -> Result<()> {
        let reset_cmd = self.inspector.release_on_disconnect(&mut session.pin_state);
        if let Some((mut conn, permit)) = session.bound_conn.take() {
            if let Some(cmd) = reset_cmd {
                conn.reset_session(cmd).await?;
            }
            self.return_to_pool(conn, permit);
        }
        Ok(())
    }

    async fn checkout(
        &self,
    ) -> Result<(
        Box<dyn BackendConnection>,
        tokio::sync::OwnedSemaphorePermit,
    )> {
        let permit = tokio::time::timeout(
            self.config.checkout_timeout,
            Arc::clone(&self.permits).acquire_owned(),
        )
        .await
        .map_err(|_| {
            ParityError::TooManyConnections(format!(
                "timed out after {:?} waiting for pooled backend connection (max={})",
                self.config.checkout_timeout, self.config.max_connections
            ))
        })?
        .map_err(|_| ParityError::Backend("pool semaphore closed".to_string()))?;

        let existing = { self.idle_pool.lock().pop_front() };
        let conn = match existing {
            Some(c) => c,
            None => {
                let c = self.factory.connect().await?;
                self.total_created.fetch_add(1, Ordering::Relaxed);
                c
            }
        };

        let active = self.active_checked_out.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak_checked_out.fetch_max(active, Ordering::Relaxed);
        Ok((conn, permit))
    }

    fn return_to_pool(
        &self,
        conn: Box<dyn BackendConnection>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        self.idle_pool.lock().push_back(conn);
        self.active_checked_out.fetch_sub(1, Ordering::Relaxed);
        drop(permit);
    }
}

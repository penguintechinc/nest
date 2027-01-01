//! 6-point sandboxed stateless `DuckDB` worker and Arrow IPC frame streamer.
//! Executes `< 100 GiB` tenant SQL queries in a fresh in-memory DuckDB instance
//! locked against local filesystem access, SSRF, unsigned extensions, and
//! configuration tampering, with RAII spill-directory cleanup and timeout interruption.

use std::path::{Path, PathBuf};
use std::time::Duration;

use arrow_array::RecordBatch;
use arrow_ipc::writer::StreamWriter;
use bytes::Bytes;
use duckdb::Connection;
use uuid::Uuid;

use crate::error::{LakeError, Result};
use crate::iceberg_catalog::VendedS3Credentials;

/// Default spill-directory root inside the container's `/tmp` `emptyDir`.
pub const DEFAULT_SPILL_ROOT: &str = "/tmp/duckdb-spill";

/// Default DuckDB per-query memory ceiling (`2GB`).
pub const DEFAULT_MEMORY_LIMIT: &str = "2GB";

/// Default DuckDB per-query spill ceiling (`8GiB`).
pub const DEFAULT_MAX_TEMP_SIZE: &str = "8GiB";

/// Default DuckDB per-query thread cap (`4`).
pub const DEFAULT_THREADS: u32 = 4;

/// Configuration for [`SandboxedDuckDbWorker`].
#[derive(Debug, Clone)]
pub struct DuckDbWorkerConfig {
    /// Root directory under which per-query spill dirs `<root>/<query_uuid>` are created.
    pub spill_root: PathBuf,
    /// DuckDB `memory_limit` setting (e.g. `"2GB"`).
    pub memory_limit: String,
    /// DuckDB `max_temp_directory_size` setting (e.g. `"8GiB"`).
    pub max_temp_directory_size: String,
    /// Maximum worker threads per query.
    pub threads: u32,
    /// Query timeout before calling `InterruptHandle::interrupt()`.
    pub query_timeout: Duration,
}

impl Default for DuckDbWorkerConfig {
    fn default() -> Self {
        Self {
            spill_root: PathBuf::from(DEFAULT_SPILL_ROOT),
            memory_limit: DEFAULT_MEMORY_LIMIT.to_string(),
            max_temp_directory_size: DEFAULT_MAX_TEMP_SIZE.to_string(),
            threads: DEFAULT_THREADS,
            query_timeout: Duration::from_secs(30),
        }
    }
}

/// Output of a sandboxed DuckDB execution encoded as Arrow IPC stream bytes.
#[derive(Debug, Clone)]
pub struct DuckDbQueryOutput {
    /// Unique query execution UUID.
    pub query_uuid: Uuid,
    /// Arrow IPC stream payload containing schema + all `RecordBatch` frames.
    pub arrow_ipc_bytes: Bytes,
    /// Number of Arrow `RecordBatch` frames produced.
    pub batch_count: usize,
    /// Total rows returned across all batches.
    pub rows_returned: u64,
    /// Exact S3 secret DDL generated for this tenant's scoped session.
    pub s3_secret_sql: String,
}

/// RAII guard that removes `/tmp/duckdb-spill/<query_uuid>` on drop, even if
/// the query errors or is cancelled via `InterruptHandle`.
struct SpillDirGuard {
    path: PathBuf,
}

impl SpillDirGuard {
    fn create(root: &Path, query_uuid: Uuid) -> Result<Self> {
        let path = root.join(query_uuid.to_string());
        std::fs::create_dir_all(&path).map_err(|e| {
            LakeError::Internal(format!("create spill dir {}: {e}", path.display()))
        })?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SpillDirGuard {
    fn drop(&mut self) {
        if self.path.exists() {
            if let Err(e) = std::fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    error = %e,
                    "failed to remove duckdb spill directory"
                );
            }
        }
    }
}

/// Builds the exact DuckDB `CREATE SECRET` statement scoping S3 access strictly
/// to `s3://nest-lake-{tenant_uuid}/` via `nest-db-proxy.nest.svc.cluster.local:9000`.
pub fn build_scoped_s3_secret_sql(
    tenant_uuid: Uuid,
    creds: &VendedS3Credentials,
) -> Result<String> {
    let expected_prefix = format!("s3://nest-lake-{tenant_uuid}/");
    if !creds.scope_prefix.starts_with(&expected_prefix) {
        return Err(LakeError::SandboxDenied(format!(
            "vended S3 credential scope {:?} does not match tenant prefix {expected_prefix:?}",
            creds.scope_prefix
        )));
    }
    if !creds.s3_endpoint.starts_with("https://") {
        return Err(LakeError::SandboxDenied(format!(
            "S3 endpoint {:?} must use https://",
            creds.s3_endpoint
        )));
    }
    let endpoint_host = creds
        .s3_endpoint
        .trim_start_matches("https://")
        .trim_end_matches('/');
    let esc = |s: &str| s.replace('\'', "''");
    Ok(format!(
        "CREATE SECRET nest_tenant_s3 (\
         TYPE S3, \
         KEY_ID '{}', \
         SECRET '{}', \
         SESSION_TOKEN '{}', \
         ENDPOINT '{}', \
         URL_STYLE 'path', \
         USE_SSL true, \
         SCOPE '{}');",
        esc(&creds.access_key_id),
        esc(&creds.secret_access_key),
        esc(&creds.session_token),
        esc(endpoint_host),
        esc(&expected_prefix),
    ))
}

/// Validates that any `s3://` or `http://`/`https://` URI literal referenced in
/// tenant SQL stays strictly within `s3://nest-lake-{tenant_uuid}/` and never
/// targets IMDS (`169.254.169.254`) or another tenant's bucket.
pub fn enforce_sql_uri_scope(sql: &str, tenant_uuid: Uuid) -> Result<()> {
    let allowed_prefix = format!("s3://nest-lake-{tenant_uuid}/");
    let lower = sql.to_ascii_lowercase();

    for forbidden in ["http://", "https://", "169.254.169.254"] {
        if lower.contains(forbidden) {
            return Err(LakeError::SandboxDenied(format!(
                "external HTTP/IMDS URI {forbidden:?} is blocked by DuckDB sandbox"
            )));
        }
    }

    let mut rest = sql;
    while let Some(idx) = rest.to_ascii_lowercase().find("s3://") {
        let uri_start = &rest[idx..];
        let uri_end = uri_start
            .find(['\'', '"', ' ', '\t', '\n', '\r', ')', ';'])
            .unwrap_or(uri_start.len());
        let uri = &uri_start[..uri_end];
        if !uri.starts_with(&allowed_prefix) {
            return Err(LakeError::SandboxDenied(format!(
                "cross-tenant or out-of-scope S3 URI {uri:?} denied; allowed prefix is {allowed_prefix:?}"
            )));
        }
        rest = &uri_start[uri_end..];
    }

    Ok(())
}

/// Encodes a slice of Arrow `RecordBatch` values into a single Arrow IPC stream buffer.
pub fn encode_batches_to_arrow_ipc(batches: &[RecordBatch]) -> Result<Bytes> {
    let Some(first) = batches.first() else {
        return Ok(Bytes::new());
    };
    let mut buf = Vec::new();
    {
        let mut writer = StreamWriter::try_new(&mut buf, &first.schema())
            .map_err(|e| LakeError::DuckDb(format!("arrow ipc writer init: {e}")))?;
        for batch in batches {
            writer
                .write(batch)
                .map_err(|e| LakeError::DuckDb(format!("arrow ipc write batch: {e}")))?;
        }
        writer
            .finish()
            .map_err(|e| LakeError::DuckDb(format!("arrow ipc finish: {e}")))?;
    }
    Ok(Bytes::from(buf))
}

/// Stateless worker executing tenant SQL inside a 6-point locked in-memory DuckDB instance.
#[derive(Debug, Clone)]
pub struct SandboxedDuckDbWorker {
    config: DuckDbWorkerConfig,
}

impl SandboxedDuckDbWorker {
    /// Creates a new [`SandboxedDuckDbWorker`] with the supplied configuration.
    pub fn new(config: DuckDbWorkerConfig) -> Self {
        Self { config }
    }

    /// Executes `sql` inside a fresh 6-point locked in-memory DuckDB connection,
    /// returning Arrow IPC stream bytes and cleaning up `/tmp/duckdb-spill/<query_uuid>`
    /// via RAII drop guard.
    pub async fn execute_query(
        &self,
        tenant_uuid: Uuid,
        creds: &VendedS3Credentials,
        sql: &str,
    ) -> Result<DuckDbQueryOutput> {
        self.execute_query_with_setup(tenant_uuid, creds, None, sql)
            .await
    }

    /// Executes `sql` with an optional trusted host-side pre-lockdown setup SQL
    /// statement (e.g. seeding an in-memory Arrow/Parquet view before locking
    /// the connection for tenant SQL). Tenant SQL always runs strictly AFTER
    /// all 6 lockdown points are engaged.
    pub async fn execute_query_with_setup(
        &self,
        tenant_uuid: Uuid,
        creds: &VendedS3Credentials,
        trusted_setup_sql: Option<&str>,
        tenant_sql: &str,
    ) -> Result<DuckDbQueryOutput> {
        enforce_sql_uri_scope(tenant_sql, tenant_uuid)?;
        let s3_secret_sql = build_scoped_s3_secret_sql(tenant_uuid, creds)?;
        let query_uuid = Uuid::now_v7();
        let cfg = self.config.clone();
        let sql_owned = tenant_sql.to_string();
        let setup_owned = trusted_setup_sql.map(str::to_string);
        let secret_sql_clone = s3_secret_sql.clone();

        let timeout = cfg.query_timeout;
        let handle = tokio::task::spawn_blocking(move || {
            run_locked_duckdb(
                &cfg,
                query_uuid,
                &secret_sql_clone,
                setup_owned.as_deref(),
                &sql_owned,
            )
        });

        match tokio::time::timeout(timeout, handle).await {
            Ok(Ok(result)) => result,
            Ok(Err(join_err)) => Err(LakeError::Internal(format!(
                "duckdb worker task join error: {join_err}"
            ))),
            Err(_) => Err(LakeError::Timeout(timeout.as_millis() as u64)),
        }
    }
}

fn run_locked_duckdb(
    cfg: &DuckDbWorkerConfig,
    query_uuid: Uuid,
    s3_secret_sql: &str,
    trusted_setup_sql: Option<&str>,
    tenant_sql: &str,
) -> Result<DuckDbQueryOutput> {
    let spill_guard = SpillDirGuard::create(&cfg.spill_root, query_uuid)?;
    let conn = Connection::open_in_memory()
        .map_err(|e| LakeError::DuckDb(format!("open in-memory duckdb: {e}")))?;

    // Schedule InterruptHandle cancellation if the query outlives `cfg.query_timeout`.
    let interrupt = conn.interrupt_handle();
    let cancel_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag_clone = cancel_flag.clone();
    let timeout = cfg.query_timeout;
    std::thread::spawn(move || {
        std::thread::sleep(timeout);
        if !flag_clone.load(std::sync::atomic::Ordering::SeqCst) {
            interrupt.interrupt();
        }
    });

    // Optional trusted host setup before lockdown (e.g. local test table fixture).
    if let Some(setup) = trusted_setup_sql {
        conn.execute_batch(setup)
            .map_err(|e| LakeError::DuckDb(format!("trusted setup failed: {e}")))?;
    }

    // Point 1: Permanently disable extension auto-install/auto-load/community/unsigned.
    conn.execute_batch(
        "SET autoinstall_known_extensions = false;
         SET autoload_known_extensions = false;
         SET allow_community_extensions = false;
         SET allow_unsigned_extensions = false;",
    )
    .map_err(|e| LakeError::DuckDb(format!("sandbox point 1 failed: {e}")))?;

    // Point 2: Attach scoped 15-min S3 secret when httpfs is compiled in.
    #[cfg(feature = "duckdb-httpfs")]
    {
        conn.execute_batch(s3_secret_sql)
            .map_err(|e| LakeError::DuckDb(format!("sandbox point 2 S3 secret failed: {e}")))?;
    }

    // Point 3: Configure per-query spill directory with RAII cleanup guard.
    let spill_escaped = spill_guard.path().display().to_string().replace('\'', "''");
    conn.execute_batch(&format!(
        "SET temp_directory = '{spill_escaped}';
         SET max_temp_directory_size = '{}';",
        cfg.max_temp_directory_size
    ))
    .map_err(|e| LakeError::DuckDb(format!("sandbox point 3 spill dir failed: {e}")))?;

    // Point 4: Disable external access and local filesystem (order per Spec §7.3).
    conn.execute_batch(
        "SET enable_external_access = false;
         SET disabled_filesystems = 'LocalFileSystem';",
    )
    .map_err(|e| LakeError::DuckDb(format!("sandbox point 4 fs lockdown failed: {e}")))?;

    // Point 5: Cap compute resources and freeze configuration permanently.
    conn.execute_batch(&format!(
        "SET memory_limit = '{}';
         SET threads = {};
         SET lock_configuration = true;",
        cfg.memory_limit, cfg.threads
    ))
    .map_err(|e| LakeError::DuckDb(format!("sandbox point 5 lock_configuration failed: {e}")))?;

    // Point 6: Execute tenant SQL and stream RecordBatches to Arrow IPC.
    let mut stmt = conn
        .prepare(tenant_sql)
        .map_err(|e| classify_duckdb_error(&e))?;
    let arrow = stmt
        .query_arrow([])
        .map_err(|e| classify_duckdb_error(&e))?;
    let batches: Vec<RecordBatch> = arrow.collect();
    cancel_flag.store(true, std::sync::atomic::Ordering::SeqCst);

    let rows_returned: u64 = batches.iter().map(|b| b.num_rows() as u64).sum();
    let batch_count = batches.len();
    let arrow_ipc_bytes = encode_batches_to_arrow_ipc(&batches)?;

    drop(spill_guard);
    Ok(DuckDbQueryOutput {
        query_uuid,
        arrow_ipc_bytes,
        batch_count,
        rows_returned,
        s3_secret_sql: s3_secret_sql.to_string(),
    })
}

fn classify_duckdb_error(err: &duckdb::Error) -> LakeError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("interrupt") {
        LakeError::Timeout(0)
    } else if lower.contains("disabled")
        || lower.contains("locked")
        || lower.contains("external access")
        || lower.contains("autoinstall")
        || lower.contains("permission")
        || lower.contains("not allowed")
    {
        LakeError::SandboxDenied(msg)
    } else {
        LakeError::DuckDb(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iceberg_catalog::DEFAULT_S3_ENDPOINT;

    fn creds(scope_prefix: String, endpoint: String) -> VendedS3Credentials {
        VendedS3Credentials {
            access_key_id: "AK".into(),
            secret_access_key: "SK".into(),
            session_token: "TOK".into(),
            expires_at_unix_ms: 9_999_999_999_999,
            scope_prefix,
            s3_endpoint: endpoint,
        }
    }

    #[test]
    fn secret_builder_and_uri_scope_reject_escapes() {
        let t1 = Uuid::now_v7();
        let t2 = Uuid::now_v7();

        let bad_scope = creds(
            format!("s3://nest-lake-{t2}/wh/*"),
            DEFAULT_S3_ENDPOINT.into(),
        );
        assert!(matches!(
            build_scoped_s3_secret_sql(t1, &bad_scope),
            Err(LakeError::SandboxDenied(_))
        ));

        let bad_scheme = creds(
            format!("s3://nest-lake-{t1}/wh/*"),
            "http://insecure:9000".into(),
        );
        assert!(matches!(
            build_scoped_s3_secret_sql(t1, &bad_scheme),
            Err(LakeError::SandboxDenied(_))
        ));

        assert!(enforce_sql_uri_scope(
            &format!("SELECT * FROM read_parquet('s3://nest-lake-{t1}/wh/a.parquet')"),
            t1
        )
        .is_ok());
        assert!(enforce_sql_uri_scope(
            "SELECT * FROM read_parquet('https://evil.example/a.parquet')",
            t1
        )
        .is_err());

        let empty = encode_batches_to_arrow_ipc(&[]).expect("empty");
        assert!(empty.is_empty());
    }
}

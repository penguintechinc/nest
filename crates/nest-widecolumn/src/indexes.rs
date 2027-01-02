//! Table schemas, synchronous Local Secondary Index (LSI) batch projection,
//! asynchronous Global Secondary Index (GSI) projection queue, and TTL expiration
//! filtering + compaction sweep.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use slatedb::WriteBatch;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use crate::engine::WideColumnShardEngine;
use crate::error::{Result, WideColumnError};
use crate::expressions::{AttrValue, Item};
use crate::key_codec::{CanonicalDecimal, KeyCodec, KeyNamespace, KeyScalar, TablePk};

/// DynamoDB scalar attribute type (`S`, `N`, `B`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScalarType {
    /// UTF-8 string (`S`).
    S,
    /// Decimal number (`N`).
    N,
    /// Binary (`B`).
    B,
}

/// Secondary index category (LSI = synchronous same-partition, GSI = async cross-partition).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexKind {
    /// Local Secondary Index updated synchronously in the primary `WriteBatch`.
    Local,
    /// Global Secondary Index updated asynchronously via [`GsiProjectionQueue`].
    Global,
}

/// Attribute projection policy for a secondary index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexProjection {
    /// Project all attributes from the base item.
    All,
    /// Project only the base and index key attributes.
    KeysOnly,
    /// Project key attributes plus an explicit allowlist of non-key attributes.
    Include(Vec<String>),
}

/// Schema definition of a Local or Global Secondary Index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecondaryIndexDef {
    /// Compact numeric index identifier (`1..=65535`) encoded into index LSM keys.
    pub index_id: u16,
    /// Human-readable index name (`IndexName`).
    pub name: String,
    /// Local (sync) vs Global (async) index kind.
    pub kind: IndexKind,
    /// Partition key attribute name for this index.
    pub pk_attr: String,
    /// Optional sort key attribute name for this index.
    pub sk_attr: Option<String>,
    /// Attribute projection mode.
    pub projection: IndexProjection,
}

/// Table Time-To-Live (TTL) expiration configuration (`UpdateTimeToLive`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TtlConfig {
    /// Whether TTL expiration is active for reads and compaction sweeps.
    pub enabled: bool,
    /// Numeric attribute storing Unix epoch seconds after which items expire.
    pub attribute_name: String,
}

/// Complete schema metadata for a tenant wide-column table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSchema {
    /// Numeric surrogate table primary key encoded in LSM keys.
    pub table_pk: u64,
    /// Canonical table UUID (`public_id`).
    pub table_uuid: String,
    /// User-facing table name (`TableName`).
    pub table_name: String,
    /// Owning tenant UUID (`public_id`).
    pub tenant_uuid: String,
    /// Base table partition key attribute name (`HASH`).
    pub pk_attr: String,
    /// Optional base table sort key attribute name (`RANGE`).
    pub sk_attr: Option<String>,
    /// Declared key attribute scalar types (`AttributeDefinitions`).
    pub attribute_types: BTreeMap<String, ScalarType>,
    /// Local Secondary Indexes (maintained synchronously).
    pub lsis: Vec<SecondaryIndexDef>,
    /// Global Secondary Indexes (maintained asynchronously).
    pub gsis: Vec<SecondaryIndexDef>,
    /// Optional TTL configuration.
    pub ttl: Option<TtlConfig>,
    /// Table creation timestamp in Unix epoch milliseconds.
    pub created_at_unix_ms: i64,
}

impl TableSchema {
    /// Returns the numeric [`TablePk`] surrogate key for this table.
    #[must_use]
    pub const fn pk(&self) -> TablePk {
        TablePk(self.table_pk)
    }

    /// Extracts `(partition_key, optional_sort_key)` scalars from an [`Item`] or key map,
    /// validating required key attributes and declared scalar types.
    pub fn extract_primary_keys(&self, item: &Item) -> Result<(KeyScalar, Option<KeyScalar>)> {
        let pk_val = item
            .get(&self.pk_attr)
            .ok_or_else(|| WideColumnError::Validation {
                message: format!(
                    "missing required partition key attribute {:?}",
                    self.pk_attr
                ),
            })?;
        let pk = pk_val.to_key_scalar()?;
        self.check_scalar_type(&self.pk_attr, &pk)?;

        let sk = if let Some(ref sk_name) = self.sk_attr {
            let sk_val = item
                .get(sk_name)
                .ok_or_else(|| WideColumnError::Validation {
                    message: format!("missing required sort key attribute {sk_name:?}"),
                })?;
            let sk_scalar = sk_val.to_key_scalar()?;
            self.check_scalar_type(sk_name, &sk_scalar)?;
            Some(sk_scalar)
        } else {
            None
        };
        Ok((pk, sk))
    }

    /// Finds a secondary index (LSI or GSI) by `name`.
    #[must_use]
    pub fn find_index(&self, name: &str) -> Option<&SecondaryIndexDef> {
        self.lsis
            .iter()
            .chain(self.gsis.iter())
            .find(|idx| idx.name == name)
    }

    fn check_scalar_type(&self, attr: &str, scalar: &KeyScalar) -> Result<()> {
        if let Some(&expected) = self.attribute_types.get(attr) {
            let actual = match scalar {
                KeyScalar::String(_) => ScalarType::S,
                KeyScalar::Number(_) => ScalarType::N,
                KeyScalar::Binary(_) => ScalarType::B,
            };
            if actual != expected {
                return Err(WideColumnError::Validation {
                    message: format!(
                        "key attribute {attr:?} expected type {expected:?}, got {actual:?}"
                    ),
                });
            }
        }
        Ok(())
    }
}

/// Persisted LSM value envelope pairing an [`Item`] with its monotonic HLC version stamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRecord {
    /// Hybrid Logical Clock version stamp updated on every write for OCC conflict detection.
    pub version_hlc: u64,
    /// Full item attribute map.
    pub item: Item,
}

impl StoredRecord {
    /// Encodes this record as canonical JSON bytes for storage in `SlateDB`.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        serde_json::to_vec(self).map_err(|e| WideColumnError::Internal {
            detail: format!("serialize StoredRecord: {e}"),
        })
    }

    /// Decodes a persisted `StoredRecord` from raw `SlateDB` value bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).map_err(|e| WideColumnError::Internal {
            detail: format!("deserialize StoredRecord: {e}"),
        })
    }
}

/// Evaluates whether `item` has expired under `ttl` relative to `now_unix_secs`.
/// Matches DynamoDB TTL semantics: items whose numeric TTL attribute `< now_unix_secs`
/// are treated as expired on reads and removed during compaction sweeps.
#[must_use]
pub fn is_item_expired(item: &Item, ttl: Option<&TtlConfig>, now_unix_secs: i64) -> bool {
    let Some(cfg) = ttl else {
        return false;
    };
    if !cfg.enabled {
        return false;
    }
    let Some(AttrValue::N(raw)) = item.get(&cfg.attribute_name) else {
        return false;
    };
    let Ok(dec) = CanonicalDecimal::parse(raw) else {
        return false;
    };
    let now_dec = match CanonicalDecimal::parse(&now_unix_secs.to_string()) {
        Ok(d) => d,
        Err(_) => return false,
    };
    dec.cmp_numeric(&now_dec) == std::cmp::Ordering::Less
}

/// Returns the current Unix epoch timestamp in whole seconds.
#[must_use]
pub fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
        .unwrap_or(0)
}

/// Projects `item` according to `idx.projection` while always retaining base & index key attributes.
#[must_use]
pub fn project_index_item(table: &TableSchema, idx: &SecondaryIndexDef, item: &Item) -> Item {
    match &idx.projection {
        IndexProjection::All => item.clone(),
        IndexProjection::KeysOnly => {
            let mut out = BTreeMap::new();
            copy_attr(&mut out, item, &table.pk_attr);
            if let Some(ref sk) = table.sk_attr {
                copy_attr(&mut out, item, sk);
            }
            copy_attr(&mut out, item, &idx.pk_attr);
            if let Some(ref isk) = idx.sk_attr {
                copy_attr(&mut out, item, isk);
            }
            if let Some(ref ttl) = table.ttl {
                if ttl.enabled {
                    copy_attr(&mut out, item, &ttl.attribute_name);
                }
            }
            out
        }
        IndexProjection::Include(extra) => {
            let mut out = project_index_item(
                table,
                &SecondaryIndexDef {
                    projection: IndexProjection::KeysOnly,
                    ..idx.clone()
                },
                item,
            );
            for attr in extra {
                copy_attr(&mut out, item, attr);
            }
            out
        }
    }
}

fn copy_attr(dst: &mut Item, src: &Item, key: &str) {
    if let Some(v) = src.get(key) {
        dst.insert(key.to_string(), v.clone());
    }
}

/// Extracts the encoded secondary-index LSM key for `item` if all index key attributes
/// are present (sparse index semantics: missing index key attributes omit the item).
pub fn encode_index_entry_key(
    table: &TableSchema,
    idx: &SecondaryIndexDef,
    item: &Item,
) -> Result<Option<Vec<u8>>> {
    let Some(idx_pk_val) = item.get(&idx.pk_attr) else {
        return Ok(None);
    };
    let idx_pk = idx_pk_val.to_key_scalar()?;
    let idx_sk = if let Some(ref sk_name) = idx.sk_attr {
        let Some(sk_val) = item.get(sk_name) else {
            return Ok(None);
        };
        Some(sk_val.to_key_scalar()?)
    } else {
        None
    };

    let (base_pk, base_sk) = table.extract_primary_keys(item)?;
    let ns = match idx.kind {
        IndexKind::Local => KeyNamespace::LocalIndex,
        IndexKind::Global => KeyNamespace::GlobalIndex,
    };
    let key = KeyCodec::encode_index_key(
        ns,
        table.pk(),
        idx.index_id,
        &idx_pk,
        idx_sk.as_ref(),
        &base_pk,
        base_sk.as_ref(),
    )?;
    Ok(Some(key))
}

/// Appends synchronous Local Secondary Index (LSI) delete/put mutations to `batch`
/// so LSI rows commit atomically with the primary table item.
pub fn append_lsi_mutations(
    batch: &mut WriteBatch,
    table: &TableSchema,
    old_item: Option<&Item>,
    new_item: Option<&Item>,
    version_hlc: u64,
) -> Result<()> {
    for lsi in &table.lsis {
        if let Some(old) = old_item {
            if let Some(old_key) = encode_index_entry_key(table, lsi, old)? {
                batch.delete(&old_key);
            }
        }
        if let Some(new) = new_item {
            if let Some(new_key) = encode_index_entry_key(table, lsi, new)? {
                let projected = project_index_item(table, lsi, new);
                let val = StoredRecord {
                    version_hlc,
                    item: projected,
                }
                .to_bytes()?;
                batch.put(&new_key, &val);
            }
        }
    }
    Ok(())
}

/// Asynchronous GSI projection delta queued after a primary table write commits.
#[derive(Debug, Clone)]
pub struct GsiProjectionEvent {
    /// Target table schema snapshot.
    pub table: TableSchema,
    /// Previous item state (for deleting superseded GSI entries).
    pub old_item: Option<Item>,
    /// New item state (for inserting/updating GSI entries).
    pub new_item: Option<Item>,
    /// Commit HLC version stamp.
    pub version_hlc: u64,
}

enum GsiCommand {
    Project(Box<GsiProjectionEvent>),
    Drain(oneshot::Sender<()>),
}

/// Resolver closure returning the target [`WideColumnShardEngine`] for a given GSI partition key.
pub type GsiShardResolver =
    Arc<dyn Fn(&TableSchema, &KeyScalar) -> Arc<WideColumnShardEngine> + Send + Sync>;

/// Asynchronous Global Secondary Index (GSI) projection queue backed by a bounded
/// Tokio channel and background projector task.
pub struct GsiProjectionQueue {
    tx: mpsc::Sender<GsiCommand>,
}

impl GsiProjectionQueue {
    /// Spawns a background GSI projector writing async GSI batches to the shards
    /// resolved by `shard_resolver`.
    #[must_use]
    pub fn spawn(shard_resolver: GsiShardResolver, capacity: usize) -> Self {
        let (tx, mut rx) = mpsc::channel::<GsiCommand>(capacity.max(64));
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                match cmd {
                    GsiCommand::Project(ev) => {
                        if let Err(err) = apply_gsi_event(&shard_resolver, &ev).await {
                            warn!(
                                table = %ev.table.table_name,
                                error = %err,
                                "async GSI projection failed"
                            );
                        }
                    }
                    GsiCommand::Drain(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
        Self { tx }
    }

    /// Enqueues a GSI projection event without blocking the primary write path.
    pub async fn enqueue(&self, event: GsiProjectionEvent) {
        if event.table.gsis.is_empty() {
            return;
        }
        if let Err(err) = self.tx.send(GsiCommand::Project(Box::new(event))).await {
            warn!(error = %err, "failed to enqueue async GSI projection");
        }
    }

    /// Waits until all previously enqueued GSI projections have been durably applied.
    pub async fn flush(&self) -> Result<()> {
        let (ack_tx, ack_rx) = oneshot::channel();
        self.tx
            .send(GsiCommand::Drain(ack_tx))
            .await
            .map_err(|_| WideColumnError::Internal {
                detail: "GSI projection worker channel closed".to_string(),
            })?;
        ack_rx.await.map_err(|_| WideColumnError::Internal {
            detail: "GSI projection worker dropped drain ack".to_string(),
        })
    }
}

async fn apply_gsi_event(shard_resolver: &GsiShardResolver, ev: &GsiProjectionEvent) -> Result<()> {
    for gsi in &ev.table.gsis {
        if let Some(ref old) = ev.old_item {
            if let Some(old_pk_val) = old.get(&gsi.pk_attr) {
                let old_pk = old_pk_val.to_key_scalar()?;
                if let Some(old_key) = encode_index_entry_key(&ev.table, gsi, old)? {
                    let shard = shard_resolver(&ev.table, &old_pk);
                    shard.delete(&old_key).await?;
                }
            }
        }
        if let Some(ref new) = ev.new_item {
            if let Some(new_pk_val) = new.get(&gsi.pk_attr) {
                let new_pk = new_pk_val.to_key_scalar()?;
                if let Some(new_key) = encode_index_entry_key(&ev.table, gsi, new)? {
                    let projected = project_index_item(&ev.table, gsi, new);
                    let val = StoredRecord {
                        version_hlc: ev.version_hlc,
                        item: projected,
                    }
                    .to_bytes()?;
                    let shard = shard_resolver(&ev.table, &new_pk);
                    shard.put(&new_key, &val).await?;
                }
            }
        }
    }
    debug!(table = %ev.table.table_name, "applied async GSI projection");
    Ok(())
}

/// Scans `shard` for primary items belonging to `table` whose TTL has expired at
/// `now_unix_secs` and removes them (plus their LSI entries) in one atomic `WriteBatch`,
/// also queuing async GSI deletions. Returns the number of expired items purged.
pub async fn sweep_expired_items(
    shard: &WideColumnShardEngine,
    table: &TableSchema,
    gsi_queue: Option<&GsiProjectionQueue>,
    now_unix_secs: i64,
    hlc_version: u64,
) -> Result<usize> {
    if table.ttl.as_ref().is_none_or(|t| !t.enabled) {
        return Ok(0);
    }
    let start = KeyCodec::encode_table_prefix(table.pk());
    let end = KeyCodec::prefix_exclusive_end(&start).ok_or_else(|| WideColumnError::Internal {
        detail: "cannot compute exclusive upper bound for table prefix".to_string(),
    })?;
    let rows = shard.scan(start..end, None).await?;
    let mut batch = WriteBatch::new();
    let mut expired_items = Vec::new();

    for (raw_key, raw_val) in rows {
        let rec = StoredRecord::from_bytes(&raw_val)?;
        if is_item_expired(&rec.item, table.ttl.as_ref(), now_unix_secs) {
            batch.delete(&raw_key);
            append_lsi_mutations(&mut batch, table, Some(&rec.item), None, hlc_version)?;
            expired_items.push(rec.item);
        }
    }
    let purged = expired_items.len();
    if purged > 0 {
        shard.write_batch(batch).await?;
        if let Some(q) = gsi_queue {
            for old in expired_items {
                q.enqueue(GsiProjectionEvent {
                    table: table.clone(),
                    old_item: Some(old),
                    new_item: None,
                    version_hlc: hlc_version,
                })
                .await;
            }
        }
    }
    Ok(purged)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_table() -> TableSchema {
        TableSchema {
            table_pk: 5,
            table_uuid: "tbl-uuid-1".into(),
            table_name: "items".into(),
            tenant_uuid: "ten-uuid-1".into(),
            pk_attr: "pk".into(),
            sk_attr: Some("sk".into()),
            attribute_types: BTreeMap::from([
                ("pk".into(), ScalarType::S),
                ("sk".into(), ScalarType::N),
            ]),
            lsis: vec![],
            gsis: vec![],
            ttl: Some(TtlConfig {
                enabled: true,
                attribute_name: "exp".into(),
            }),
            created_at_unix_ms: 1,
        }
    }

    #[test]
    fn ttl_projection_and_key_extraction_edge_cases() {
        let tbl = sample_table();
        let full_item = BTreeMap::from([
            ("pk".into(), AttrValue::S("p1".into())),
            ("sk".into(), AttrValue::N("10".into())),
            ("gpk".into(), AttrValue::S("g1".into())),
            ("gsk".into(), AttrValue::S("gs1".into())),
            ("extra".into(), AttrValue::S("keep".into())),
            ("drop_me".into(), AttrValue::S("drop".into())),
            ("exp".into(), AttrValue::N("100".into())),
        ]);

        // KeysOnly projection keeps base keys, index keys, and enabled TTL attr.
        let idx_keys = SecondaryIndexDef {
            index_id: 1,
            name: "g_keys".into(),
            kind: IndexKind::Global,
            pk_attr: "gpk".into(),
            sk_attr: Some("gsk".into()),
            projection: IndexProjection::KeysOnly,
        };
        let proj_keys = project_index_item(&tbl, &idx_keys, &full_item);
        assert!(proj_keys.contains_key("pk"));
        assert!(proj_keys.contains_key("sk"));
        assert!(proj_keys.contains_key("gpk"));
        assert!(proj_keys.contains_key("gsk"));
        assert!(proj_keys.contains_key("exp"));
        assert!(!proj_keys.contains_key("drop_me"));

        // Sparse index returns None if index pk or sk missing.
        let mut missing_gsk = full_item.clone();
        missing_gsk.remove("gsk");
        assert!(encode_index_entry_key(&tbl, &idx_keys, &missing_gsk)
            .expect("sparse")
            .is_none());
        let mut missing_gpk = full_item.clone();
        missing_gpk.remove("gpk");
        assert!(encode_index_entry_key(&tbl, &idx_keys, &missing_gpk)
            .expect("sparse")
            .is_none());

        // TTL checks: disabled, missing, non-numeric, expired, live.
        assert!(is_item_expired(&full_item, tbl.ttl.as_ref(), 200));
        assert!(!is_item_expired(&full_item, tbl.ttl.as_ref(), 50));
        assert!(!is_item_expired(&full_item, None, 200));
        assert!(!is_item_expired(
            &full_item,
            Some(&TtlConfig {
                enabled: false,
                attribute_name: "exp".into()
            }),
            200
        ));
        let non_num_ttl = BTreeMap::from([("exp".into(), AttrValue::S("not-num".into()))]);
        assert!(!is_item_expired(&non_num_ttl, tbl.ttl.as_ref(), 200));

        // Key validation errors: missing pk, missing sk, wrong scalar type.
        assert!(tbl.extract_primary_keys(&BTreeMap::new()).is_err());
        assert!(tbl
            .extract_primary_keys(&BTreeMap::from([("pk".into(), AttrValue::S("p".into()))]))
            .is_err());
        assert!(tbl
            .extract_primary_keys(&BTreeMap::from([
                ("pk".into(), AttrValue::N("1".into())),
                ("sk".into(), AttrValue::N("2".into())),
            ]))
            .is_err());
        assert!(StoredRecord::from_bytes(b"not-json").is_err());
    }
}

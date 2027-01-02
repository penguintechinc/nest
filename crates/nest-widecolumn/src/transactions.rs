//! Optimistic Concurrency Control (OCC) multi-item `TransactWriteItems`
//! coordinator, Hybrid Logical Clock (HLC) version stamps, and high-level
//! wide-column table/item/query/scan/batch engine over `WideColumnShardEngine`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nest_dataplane_proto::MAX_TRANSACT_WRITE_ITEMS;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use slatedb::WriteBatch;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info};
use uuid::Uuid;

use crate::engine::WideColumnShardEngine;
use crate::error::{CancellationReason, Result, WideColumnError};
use crate::expressions::{
    apply_projection, apply_update, evaluate_condition, parse_condition_expression,
    parse_key_condition, parse_update_expression, ExpressionContext, Item, SortKeyCondition,
};
use crate::indexes::{
    append_lsi_mutations, current_unix_secs, is_item_expired, sweep_expired_items,
    GsiProjectionEvent, GsiProjectionQueue, IndexKind, SecondaryIndexDef, StoredRecord,
    TableSchema, TtlConfig,
};
use crate::key_codec::{KeyCodec, KeyNamespace, KeyScalar};
use crate::shard_ring::{hash_partition_to_shard, TenantPk};

/// Number of striped async OCC locks used to serialize Phase-2 validation/commit per key.
const OCC_LOCK_STRIPES: usize = 256;

/// Monotonic Hybrid Logical Clock (`(physical_ms << 16) | logical_counter`) stamping
/// every item write and OCC transaction intent.
#[derive(Debug)]
pub struct HlcClock {
    state: AtomicU64,
}

impl HlcClock {
    /// Creates a new [`HlcClock`] initialized to the current wall clock.
    #[must_use]
    pub fn new() -> Self {
        let now_ms = current_unix_ms_u64();
        Self {
            state: AtomicU64::new(now_ms << 16),
        }
    }

    /// Generates a strictly greater HLC timestamp (`prev < next`) lock-free.
    #[must_use]
    pub fn tick(&self) -> u64 {
        let now_ms = current_unix_ms_u64();
        loop {
            let prev = self.state.load(Ordering::SeqCst);
            let prev_ms = prev >> 16;
            let next = if now_ms > prev_ms {
                now_ms << 16
            } else {
                prev.saturating_add(1)
            };
            if self
                .state
                .compare_exchange(prev, next, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return next;
            }
        }
    }
}

impl Default for HlcClock {
    fn default() -> Self {
        Self::new()
    }
}

fn current_unix_ms_u64() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

/// Durable two-phase OCC transaction intent record stored on the coordinator shard
/// for cross-shard `TransactWriteItems` commits.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CrossShardTxIntent {
    tx_id: String,
    hlc: u64,
    state: TxIntentState,
    participant_shards: Vec<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TxIntentState {
    Preparing,
    Committed,
}

/// Parameters for `PutItem`.
#[derive(Debug, Clone)]
pub struct PutItemParams {
    /// Table name or UUID.
    pub table_ref: String,
    /// Full item attributes including primary key.
    pub item: Item,
    /// Optional `ConditionExpression`.
    pub condition_expression: Option<String>,
    /// Expression attribute name/value bindings.
    pub expr_ctx: ExpressionContext,
}

/// Parameters for `GetItem`.
#[derive(Debug, Clone)]
pub struct GetItemParams {
    /// Table name or UUID.
    pub table_ref: String,
    /// Primary key attribute map.
    pub key: Item,
    /// Optional `ProjectionExpression`.
    pub projection_expression: Option<String>,
    /// Expression attribute name/value bindings.
    pub expr_ctx: ExpressionContext,
}

/// Parameters for `UpdateItem`.
#[derive(Debug, Clone)]
pub struct UpdateItemParams {
    /// Table name or UUID.
    pub table_ref: String,
    /// Primary key attribute map.
    pub key: Item,
    /// Required `UpdateExpression`.
    pub update_expression: String,
    /// Optional `ConditionExpression`.
    pub condition_expression: Option<String>,
    /// Expression attribute name/value bindings.
    pub expr_ctx: ExpressionContext,
}

/// Parameters for `DeleteItem`.
#[derive(Debug, Clone)]
pub struct DeleteItemParams {
    /// Table name or UUID.
    pub table_ref: String,
    /// Primary key attribute map.
    pub key: Item,
    /// Optional `ConditionExpression`.
    pub condition_expression: Option<String>,
    /// Expression attribute name/value bindings.
    pub expr_ctx: ExpressionContext,
}

/// Parameters for `Query`.
#[derive(Debug, Clone)]
pub struct QueryParams {
    /// Table name or UUID.
    pub table_ref: String,
    /// Optional secondary index name (LSI or GSI).
    pub index_name: Option<String>,
    /// Required `KeyConditionExpression`.
    pub key_condition_expression: String,
    /// Optional `FilterExpression`.
    pub filter_expression: Option<String>,
    /// Optional `ProjectionExpression`.
    pub projection_expression: Option<String>,
    /// Expression attribute name/value bindings.
    pub expr_ctx: ExpressionContext,
    /// Sort order (`true` = ascending, `false` = descending).
    pub scan_index_forward: bool,
    /// Optional page size cap.
    pub limit: Option<usize>,
    /// Optional exclusive start key (encoded LSM key or JSON primary key).
    pub exclusive_start_key: Option<Vec<u8>>,
}

/// Parameters for `Scan`.
#[derive(Debug, Clone)]
pub struct ScanParams {
    /// Table name or UUID.
    pub table_ref: String,
    /// Optional secondary index name (LSI or GSI).
    pub index_name: Option<String>,
    /// Optional `FilterExpression`.
    pub filter_expression: Option<String>,
    /// Optional `ProjectionExpression`.
    pub projection_expression: Option<String>,
    /// Expression attribute name/value bindings.
    pub expr_ctx: ExpressionContext,
    /// Optional page size cap.
    pub limit: Option<usize>,
    /// Optional exclusive start key.
    pub exclusive_start_key: Option<Vec<u8>>,
}

/// Paginated result returned by `Query` and `Scan`.
#[derive(Debug, Clone)]
pub struct QueryPage {
    /// Matching projected items.
    pub items: Vec<Item>,
    /// Total items examined before filter application (`ScannedCount`).
    pub scanned_count: usize,
    /// Opaque encoded continuation token when more items remain.
    pub last_evaluated_key: Option<Vec<u8>>,
    /// Primary key map of the last evaluated item (for DynamoDB JSON `LastEvaluatedKey`).
    pub last_evaluated_item_key: Option<Item>,
}

/// Individual write or condition-check operation inside [`OccTransactionCoordinator::transact_write_items`].
#[derive(Debug, Clone)]
pub enum TransactOp {
    /// `ConditionCheck` verifying a predicate without mutating the item.
    ConditionCheck {
        /// Table name or UUID.
        table_ref: String,
        /// Primary key attribute map.
        key: Item,
        /// Required `ConditionExpression`.
        condition_expression: String,
        /// Expression bindings.
        expr_ctx: ExpressionContext,
    },
    /// `Put` inserting or replacing an item with optional `ConditionExpression`.
    Put {
        /// Table name or UUID.
        table_ref: String,
        /// Full item map.
        item: Item,
        /// Optional `ConditionExpression`.
        condition_expression: Option<String>,
        /// Expression bindings.
        expr_ctx: ExpressionContext,
    },
    /// `Update` mutating an item with `UpdateExpression` and optional `ConditionExpression`.
    Update {
        /// Table name or UUID.
        table_ref: String,
        /// Primary key attribute map.
        key: Item,
        /// Required `UpdateExpression`.
        update_expression: String,
        /// Optional `ConditionExpression`.
        condition_expression: Option<String>,
        /// Expression bindings.
        expr_ctx: ExpressionContext,
    },
    /// `Delete` removing an item with optional `ConditionExpression`.
    Delete {
        /// Table name or UUID.
        table_ref: String,
        /// Primary key attribute map.
        key: Item,
        /// Optional `ConditionExpression`.
        condition_expression: Option<String>,
        /// Expression bindings.
        expr_ctx: ExpressionContext,
    },
}

/// Request entry for `TransactGetItems`.
#[derive(Debug, Clone)]
pub struct TransactGetOp {
    /// Table name or UUID.
    pub table_ref: String,
    /// Primary key attribute map.
    pub key: Item,
    /// Optional `ProjectionExpression`.
    pub projection_expression: Option<String>,
    /// Expression bindings.
    pub expr_ctx: ExpressionContext,
}

/// Single write entry inside `BatchWriteItem`.
#[derive(Debug, Clone)]
pub enum BatchWriteOp {
    /// Put an item unconditionally.
    Put(Item),
    /// Delete an item by primary key unconditionally.
    Delete(Item),
}

struct PreparedTxItem {
    shard_id: u16,
    table: TableSchema,
    encoded_key: Vec<u8>,
    expected_version: Option<u64>,
    old_item: Option<Item>,
    new_item: Option<Item>,
    is_write: bool,
}

/// Multi-shard OCC transaction coordinator and wide-column execution engine
/// supporting DynamoDB CRUD, Queries, Scans, Batches, LSI/GSI, TTL, and up to
/// 100-item ACID `TransactWriteItems`.
pub struct OccTransactionCoordinator {
    shards: Vec<Arc<WideColumnShardEngine>>,
    tables_by_tenant: RwLock<HashMap<String, HashMap<String, TableSchema>>>,
    next_table_pk: AtomicU64,
    hlc: HlcClock,
    occ_stripes: Vec<Arc<AsyncMutex<()>>>,
    idempotency_tokens: RwLock<BTreeSet<String>>,
    gsi_queue: GsiProjectionQueue,
}

impl OccTransactionCoordinator {
    /// Creates an [`OccTransactionCoordinator`] over one or more open `SlateDB` shards.
    pub fn new(shards: Vec<Arc<WideColumnShardEngine>>) -> Result<Self> {
        if shards.is_empty() {
            return Err(WideColumnError::Validation {
                message: "OccTransactionCoordinator requires at least one shard".to_string(),
            });
        }
        let shards_for_gsi = shards.clone();
        let shard_count = u16::try_from(shards.len()).unwrap_or(1);
        let resolver = Arc::new(move |table: &TableSchema, pk: &KeyScalar| {
            let mut pk_bytes = Vec::new();
            let _ = KeyCodec::encode_scalar(pk, &mut pk_bytes);
            let tenant_pk = TenantPk(twox_hash::XxHash3_64::oneshot(table.tenant_uuid.as_bytes()));
            let idx = usize::from(hash_partition_to_shard(tenant_pk, &pk_bytes, shard_count));
            Arc::clone(&shards_for_gsi[idx % shards_for_gsi.len()])
        });
        let gsi_queue = GsiProjectionQueue::spawn(resolver, 1024);
        let occ_stripes = (0..OCC_LOCK_STRIPES)
            .map(|_| Arc::new(AsyncMutex::new(())))
            .collect();

        Ok(Self {
            shards,
            tables_by_tenant: RwLock::new(HashMap::new()),
            next_table_pk: AtomicU64::new(1),
            hlc: HlcClock::new(),
            occ_stripes,
            idempotency_tokens: RwLock::new(BTreeSet::new()),
            gsi_queue,
        })
    }

    /// Waits for all queued asynchronous GSI projections to finish committing.
    pub async fn flush_gsi_projections(&self) -> Result<()> {
        self.gsi_queue.flush().await
    }

    /// Creates a new wide-column table for `tenant_uuid`.
    pub fn create_table(&self, mut schema: TableSchema) -> Result<TableSchema> {
        if schema.table_name.trim().is_empty() {
            return Err(WideColumnError::Validation {
                message: "TableName must not be empty".to_string(),
            });
        }
        if schema.pk_attr.trim().is_empty() {
            return Err(WideColumnError::Validation {
                message: "partition key attribute must not be empty".to_string(),
            });
        }
        let mut guard = self.tables_by_tenant.write();
        let tenant_tables = guard.entry(schema.tenant_uuid.clone()).or_default();
        if tenant_tables.contains_key(&schema.table_name) {
            return Err(WideColumnError::ResourceInUse {
                message: format!("table {:?} already exists", schema.table_name),
            });
        }
        if schema.table_pk == 0 {
            schema.table_pk = self.next_table_pk.fetch_add(1, Ordering::SeqCst);
        }
        if schema.table_uuid.is_empty() {
            schema.table_uuid = Uuid::now_v7().to_string();
        }
        if schema.created_at_unix_ms == 0 {
            schema.created_at_unix_ms = i64::try_from(current_unix_ms_u64()).unwrap_or(0);
        }
        // Assign sequential index IDs if callers left them as 0.
        let mut next_idx_id = 1u16;
        for lsi in &mut schema.lsis {
            lsi.kind = IndexKind::Local;
            if lsi.index_id == 0 {
                lsi.index_id = next_idx_id;
            }
            next_idx_id = next_idx_id.saturating_add(1);
        }
        for gsi in &mut schema.gsis {
            gsi.kind = IndexKind::Global;
            if gsi.index_id == 0 {
                gsi.index_id = next_idx_id;
            }
            next_idx_id = next_idx_id.saturating_add(1);
        }

        tenant_tables.insert(schema.table_name.clone(), schema.clone());
        info!(
            tenant_uuid = %schema.tenant_uuid,
            table_name = %schema.table_name,
            table_uuid = %schema.table_uuid,
            table_pk = schema.table_pk,
            "created wide-column table"
        );
        Ok(schema)
    }

    /// Deletes an existing table metadata entry for `tenant_uuid` and returns its last schema.
    pub fn delete_table(&self, tenant_uuid: &str, table_ref: &str) -> Result<TableSchema> {
        let mut guard = self.tables_by_tenant.write();
        let tenant_tables =
            guard
                .get_mut(tenant_uuid)
                .ok_or_else(|| WideColumnError::ResourceNotFound {
                    message: format!("table {table_ref:?} not found"),
                })?;
        let key_to_remove = tenant_tables
            .iter()
            .find(|(name, s)| name.as_str() == table_ref || s.table_uuid == table_ref)
            .map(|(k, _)| k.clone())
            .ok_or_else(|| WideColumnError::ResourceNotFound {
                message: format!("table {table_ref:?} not found"),
            })?;
        tenant_tables
            .remove(&key_to_remove)
            .ok_or_else(|| WideColumnError::ResourceNotFound {
                message: format!("table {table_ref:?} not found"),
            })
    }

    /// Resolves a table schema by either `table_name` or `table_uuid` scoped strictly to `tenant_uuid`.
    pub fn describe_table(&self, tenant_uuid: &str, table_ref: &str) -> Result<TableSchema> {
        let guard = self.tables_by_tenant.read();
        let tenant_tables =
            guard
                .get(tenant_uuid)
                .ok_or_else(|| WideColumnError::ResourceNotFound {
                    message: format!("table {table_ref:?} not found"),
                })?;
        if let Some(s) = tenant_tables.get(table_ref) {
            return Ok(s.clone());
        }
        tenant_tables
            .values()
            .find(|s| s.table_uuid == table_ref)
            .cloned()
            .ok_or_else(|| WideColumnError::ResourceNotFound {
                message: format!("table {table_ref:?} not found"),
            })
    }

    /// Lists all table names belonging to `tenant_uuid` in sorted order.
    #[must_use]
    pub fn list_tables(&self, tenant_uuid: &str) -> Vec<String> {
        let guard = self.tables_by_tenant.read();
        let mut names: Vec<String> = guard
            .get(tenant_uuid)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Updates a table's TTL specification (`UpdateTimeToLive`).
    pub fn update_time_to_live(
        &self,
        tenant_uuid: &str,
        table_ref: &str,
        ttl: TtlConfig,
    ) -> Result<TtlConfig> {
        let mut guard = self.tables_by_tenant.write();
        let tenant_tables =
            guard
                .get_mut(tenant_uuid)
                .ok_or_else(|| WideColumnError::ResourceNotFound {
                    message: format!("table {table_ref:?} not found"),
                })?;
        let table = tenant_tables
            .values_mut()
            .find(|s| s.table_name == table_ref || s.table_uuid == table_ref)
            .ok_or_else(|| WideColumnError::ResourceNotFound {
                message: format!("table {table_ref:?} not found"),
            })?;
        table.ttl = Some(ttl.clone());
        Ok(ttl)
    }

    /// Triggers an immediate TTL expiration sweep across all shards for `table_ref`.
    pub async fn sweep_ttl(
        &self,
        tenant_uuid: &str,
        table_ref: &str,
        now_unix_secs: Option<i64>,
    ) -> Result<usize> {
        let table = self.describe_table(tenant_uuid, table_ref)?;
        let now = now_unix_secs.unwrap_or_else(current_unix_secs);
        let hlc = self.hlc.tick();
        let mut total = 0usize;
        for shard in &self.shards {
            total += sweep_expired_items(shard, &table, Some(&self.gsi_queue), now, hlc).await?;
        }
        Ok(total)
    }

    /// Reads a single item by primary key, filtering TTL-expired items and applying optional projection.
    pub async fn get_item(&self, tenant_uuid: &str, params: GetItemParams) -> Result<Option<Item>> {
        let table = self.describe_table(tenant_uuid, &params.table_ref)?;
        let (pk, sk) = table.extract_primary_keys(&params.key)?;
        let encoded_key = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
        let shard = self.shard_for_key(tenant_uuid, &pk);
        let now_secs = current_unix_secs();
        let Some(rec) = self
            .read_live_record(&shard, &encoded_key, &table, now_secs)
            .await?
        else {
            return Ok(None);
        };
        let projected = apply_projection(
            &rec.item,
            params.projection_expression.as_deref(),
            &params.expr_ctx,
        )?;
        Ok(Some(projected))
    }

    /// Inserts or replaces a single item, enforcing an optional `ConditionExpression`
    /// atomically under the key's OCC stripe and updating LSIs synchronously + GSIs asynchronously.
    pub async fn put_item(&self, tenant_uuid: &str, params: PutItemParams) -> Result<Option<Item>> {
        let table = self.describe_table(tenant_uuid, &params.table_ref)?;
        let (pk, sk) = table.extract_primary_keys(&params.item)?;
        let encoded_key = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
        let shard = self.shard_for_key(tenant_uuid, &pk);

        let stripe = self.stripe_for(&encoded_key);
        let _guard = stripe.lock().await;

        let now_secs = current_unix_secs();
        let existing = self
            .read_live_record(&shard, &encoded_key, &table, now_secs)
            .await?
            .map(|r| r.item);

        if let Some(ref cond_str) = params.condition_expression {
            if !cond_str.trim().is_empty() {
                let cond = parse_condition_expression(cond_str, &params.expr_ctx)?;
                if !evaluate_condition(&cond, existing.as_ref())? {
                    return Err(WideColumnError::ConditionalCheckFailed {
                        message: format!("ConditionExpression evaluated false: {cond_str}"),
                    });
                }
            }
        }

        let hlc = self.hlc.tick();
        let val = StoredRecord {
            version_hlc: hlc,
            item: params.item.clone(),
        }
        .to_bytes()?;

        let mut batch = WriteBatch::new();
        batch.put(&encoded_key, &val);
        append_lsi_mutations(
            &mut batch,
            &table,
            existing.as_ref(),
            Some(&params.item),
            hlc,
        )?;
        shard.write_batch(batch).await?;

        self.gsi_queue
            .enqueue(GsiProjectionEvent {
                table,
                old_item: existing.clone(),
                new_item: Some(params.item),
                version_hlc: hlc,
            })
            .await;

        Ok(existing)
    }

    /// Updates an item in place using `UpdateExpression` (`SET`, `REMOVE`, `ADD`, `DELETE`)
    /// and an optional `ConditionExpression`. Returns the updated item.
    pub async fn update_item(&self, tenant_uuid: &str, params: UpdateItemParams) -> Result<Item> {
        let table = self.describe_table(tenant_uuid, &params.table_ref)?;
        let (pk, sk) = table.extract_primary_keys(&params.key)?;
        let encoded_key = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
        let shard = self.shard_for_key(tenant_uuid, &pk);

        let update_ast = parse_update_expression(&params.update_expression, &params.expr_ctx)?;
        let cond_ast = match params.condition_expression.as_deref() {
            Some(c) if !c.trim().is_empty() => {
                Some(parse_condition_expression(c, &params.expr_ctx)?)
            }
            _ => None,
        };

        let stripe = self.stripe_for(&encoded_key);
        let _guard = stripe.lock().await;

        let now_secs = current_unix_secs();
        let existing = self
            .read_live_record(&shard, &encoded_key, &table, now_secs)
            .await?
            .map(|r| r.item);

        if let Some(ref cond) = cond_ast {
            if !evaluate_condition(cond, existing.as_ref())? {
                return Err(WideColumnError::ConditionalCheckFailed {
                    message: "UpdateItem ConditionExpression evaluated false".to_string(),
                });
            }
        }

        let mut updated = existing.clone().unwrap_or_else(|| params.key.clone());
        apply_update(&update_ast, &mut updated)?;
        // Ensure primary key attributes remain intact after UpdateExpression.
        for (k, v) in &params.key {
            updated.entry(k.clone()).or_insert_with(|| v.clone());
        }

        let hlc = self.hlc.tick();
        let val = StoredRecord {
            version_hlc: hlc,
            item: updated.clone(),
        }
        .to_bytes()?;

        let mut batch = WriteBatch::new();
        batch.put(&encoded_key, &val);
        append_lsi_mutations(&mut batch, &table, existing.as_ref(), Some(&updated), hlc)?;
        shard.write_batch(batch).await?;

        self.gsi_queue
            .enqueue(GsiProjectionEvent {
                table,
                old_item: existing,
                new_item: Some(updated.clone()),
                version_hlc: hlc,
            })
            .await;

        Ok(updated)
    }

    /// Deletes an item by primary key with an optional `ConditionExpression`.
    /// Returns the previously stored item if one existed.
    pub async fn delete_item(
        &self,
        tenant_uuid: &str,
        params: DeleteItemParams,
    ) -> Result<Option<Item>> {
        let table = self.describe_table(tenant_uuid, &params.table_ref)?;
        let (pk, sk) = table.extract_primary_keys(&params.key)?;
        let encoded_key = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
        let shard = self.shard_for_key(tenant_uuid, &pk);

        let cond_ast = match params.condition_expression.as_deref() {
            Some(c) if !c.trim().is_empty() => {
                Some(parse_condition_expression(c, &params.expr_ctx)?)
            }
            _ => None,
        };

        let stripe = self.stripe_for(&encoded_key);
        let _guard = stripe.lock().await;

        let now_secs = current_unix_secs();
        let existing = self
            .read_live_record(&shard, &encoded_key, &table, now_secs)
            .await?
            .map(|r| r.item);

        if let Some(ref cond) = cond_ast {
            if !evaluate_condition(cond, existing.as_ref())? {
                return Err(WideColumnError::ConditionalCheckFailed {
                    message: "DeleteItem ConditionExpression evaluated false".to_string(),
                });
            }
        }

        let hlc = self.hlc.tick();
        let mut batch = WriteBatch::new();
        batch.delete(&encoded_key);
        append_lsi_mutations(&mut batch, &table, existing.as_ref(), None, hlc)?;
        shard.write_batch(batch).await?;

        self.gsi_queue
            .enqueue(GsiProjectionEvent {
                table,
                old_item: existing.clone(),
                new_item: None,
                version_hlc: hlc,
            })
            .await;

        Ok(existing)
    }

    /// Executes a DynamoDB `Query` against the base table, an LSI, or a GSI using a
    /// contiguous `SlateDB::scan` range derived from `KeyConditionExpression`.
    pub async fn query(&self, tenant_uuid: &str, params: QueryParams) -> Result<QueryPage> {
        let table = self.describe_table(tenant_uuid, &params.table_ref)?;
        let filter_ast = match params.filter_expression.as_deref() {
            Some(f) if !f.trim().is_empty() => {
                Some(parse_condition_expression(f, &params.expr_ctx)?)
            }
            _ => None,
        };
        let now_secs = current_unix_secs();

        let (pk_attr, sk_attr, idx_def): (String, Option<String>, Option<&SecondaryIndexDef>) =
            if let Some(ref idx_name) = params.index_name {
                let def = table.find_index(idx_name).ok_or_else(|| {
                    WideColumnError::ResourceNotFound {
                        message: format!(
                            "index {idx_name:?} not found on table {:?}",
                            table.table_name
                        ),
                    }
                })?;
                (def.pk_attr.clone(), def.sk_attr.clone(), Some(def))
            } else {
                (table.pk_attr.clone(), table.sk_attr.clone(), None)
            };

        let parsed = parse_key_condition(
            &params.key_condition_expression,
            &params.expr_ctx,
            &pk_attr,
            sk_attr.as_deref(),
        )?;

        let shard = self.shard_for_key(tenant_uuid, &parsed.pk_value);
        let prefix = match idx_def {
            None => KeyCodec::encode_partition_prefix(table.pk(), &parsed.pk_value)?,
            Some(def) => {
                let ns = match def.kind {
                    IndexKind::Local => KeyNamespace::LocalIndex,
                    IndexKind::Global => KeyNamespace::GlobalIndex,
                };
                KeyCodec::encode_index_partition_prefix(
                    ns,
                    table.pk(),
                    def.index_id,
                    &parsed.pk_value,
                )?
            }
        };
        let end =
            KeyCodec::prefix_exclusive_end(&prefix).ok_or_else(|| WideColumnError::Internal {
                detail: "failed to compute query exclusive upper bound".to_string(),
            })?;

        let mut rows = shard.scan(prefix..end, None).await?;
        if !params.scan_index_forward {
            rows.reverse();
        }

        self.filter_and_paginate_rows(
            &table,
            rows,
            parsed.sk.as_ref().map(|(attr, cond)| (attr.as_str(), cond)),
            filter_ast.as_ref(),
            params.projection_expression.as_deref(),
            &params.expr_ctx,
            params.limit,
            params.exclusive_start_key.as_deref(),
            params.scan_index_forward,
            now_secs,
        )
    }

    /// Executes a DynamoDB `Scan` across all shards for a table or secondary index.
    pub async fn scan(&self, tenant_uuid: &str, params: ScanParams) -> Result<QueryPage> {
        let table = self.describe_table(tenant_uuid, &params.table_ref)?;
        let filter_ast = match params.filter_expression.as_deref() {
            Some(f) if !f.trim().is_empty() => {
                Some(parse_condition_expression(f, &params.expr_ctx)?)
            }
            _ => None,
        };
        let now_secs = current_unix_secs();

        let prefix = if let Some(ref idx_name) = params.index_name {
            let def =
                table
                    .find_index(idx_name)
                    .ok_or_else(|| WideColumnError::ResourceNotFound {
                        message: format!(
                            "index {idx_name:?} not found on table {:?}",
                            table.table_name
                        ),
                    })?;
            let ns = match def.kind {
                IndexKind::Local => KeyNamespace::LocalIndex,
                IndexKind::Global => KeyNamespace::GlobalIndex,
            };
            KeyCodec::encode_index_table_prefix(ns, table.pk(), def.index_id)
        } else {
            KeyCodec::encode_table_prefix(table.pk())
        };
        let end =
            KeyCodec::prefix_exclusive_end(&prefix).ok_or_else(|| WideColumnError::Internal {
                detail: "failed to compute scan exclusive upper bound".to_string(),
            })?;

        let mut all_rows = Vec::new();
        for shard in &self.shards {
            let part = shard.scan(prefix.clone()..end.clone(), None).await?;
            all_rows.extend(part);
        }
        all_rows.sort_by(|a, b| a.0.cmp(&b.0));

        self.filter_and_paginate_rows(
            &table,
            all_rows,
            None,
            filter_ast.as_ref(),
            params.projection_expression.as_deref(),
            &params.expr_ctx,
            params.limit,
            params.exclusive_start_key.as_deref(),
            true,
            now_secs,
        )
    }

    /// Reads multiple items across one or more tables (`BatchGetItem`).
    pub async fn batch_get_item(
        &self,
        tenant_uuid: &str,
        requests: Vec<(String, Vec<Item>, Option<String>, ExpressionContext)>,
    ) -> Result<Vec<(String, Vec<Item>)>> {
        let mut out = Vec::with_capacity(requests.len());
        for (table_ref, keys, proj, ctx) in requests {
            let mut found = Vec::new();
            for key in keys {
                if let Some(item) = self
                    .get_item(
                        tenant_uuid,
                        GetItemParams {
                            table_ref: table_ref.clone(),
                            key,
                            projection_expression: proj.clone(),
                            expr_ctx: ctx.clone(),
                        },
                    )
                    .await?
                {
                    found.push(item);
                }
            }
            out.push((table_ref, found));
        }
        Ok(out)
    }

    /// Applies unconditional puts and deletes across one or more tables (`BatchWriteItem`).
    pub async fn batch_write_item(
        &self,
        tenant_uuid: &str,
        requests: Vec<(String, Vec<BatchWriteOp>)>,
    ) -> Result<()> {
        for (table_ref, ops) in requests {
            for op in ops {
                match op {
                    BatchWriteOp::Put(item) => {
                        let _ = self
                            .put_item(
                                tenant_uuid,
                                PutItemParams {
                                    table_ref: table_ref.clone(),
                                    item,
                                    condition_expression: None,
                                    expr_ctx: ExpressionContext::default(),
                                },
                            )
                            .await?;
                    }
                    BatchWriteOp::Delete(key) => {
                        let _ = self
                            .delete_item(
                                tenant_uuid,
                                DeleteItemParams {
                                    table_ref: table_ref.clone(),
                                    key,
                                    condition_expression: None,
                                    expr_ctx: ExpressionContext::default(),
                                },
                            )
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Atomically reads a consistent snapshot of up to `100` items (`TransactGetItems`).
    pub async fn transact_get_items(
        &self,
        tenant_uuid: &str,
        ops: Vec<TransactGetOp>,
    ) -> Result<Vec<Option<Item>>> {
        if ops.is_empty() || ops.len() > MAX_TRANSACT_WRITE_ITEMS {
            return Err(WideColumnError::Validation {
                message: format!(
                    "TransactGetItems requires 1..={MAX_TRANSACT_WRITE_ITEMS} items, got {}",
                    ops.len()
                ),
            });
        }
        let mut keys_and_tables = Vec::with_capacity(ops.len());
        for op in &ops {
            let table = self.describe_table(tenant_uuid, &op.table_ref)?;
            let (pk, sk) = table.extract_primary_keys(&op.key)?;
            let encoded = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
            let shard_id = self.shard_index_for(tenant_uuid, &pk);
            keys_and_tables.push((shard_id, table, encoded));
        }

        let stripe_indices =
            self.sorted_stripe_indices(keys_and_tables.iter().map(|(_, _, k)| k.as_slice()));
        let mut guards = Vec::with_capacity(stripe_indices.len());
        for idx in stripe_indices {
            guards.push(self.occ_stripes[idx].lock().await);
        }

        let now_secs = current_unix_secs();
        let mut results = Vec::with_capacity(ops.len());
        for ((shard_id, table, encoded), op) in keys_and_tables.into_iter().zip(ops) {
            let shard = &self.shards[shard_id];
            if let Some(rec) = self
                .read_live_record(shard, &encoded, &table, now_secs)
                .await?
            {
                let projected =
                    apply_projection(&rec.item, op.projection_expression.as_deref(), &op.expr_ctx)?;
                results.push(Some(projected));
            } else {
                results.push(None);
            }
        }
        drop(guards);
        Ok(results)
    }

    /// Executes an atomic all-or-nothing OCC transaction across up to `100` operations
    /// (`ConditionCheck`, `Put`, `Update`, `Delete`).
    ///
    /// Phase 1 reads current item versions + evaluates conditions optimistically without
    /// holding locks; Phase 2 acquires deterministic sorted OCC stripes, re-verifies every
    /// item's HLC version stamp (aborting with `TransactionCanceledException` and exact
    /// per-item `CancellationReasons` on any conflict), and commits via a single atomic
    /// `WriteBatch` (single-shard fast path) or HLC-stamped two-phase intent commit
    /// (cross-shard path).
    pub async fn transact_write_items(
        &self,
        tenant_uuid: &str,
        client_request_token: Option<&str>,
        ops: Vec<TransactOp>,
    ) -> Result<()> {
        if ops.is_empty() || ops.len() > MAX_TRANSACT_WRITE_ITEMS {
            return Err(WideColumnError::Validation {
                message: format!(
                    "TransactWriteItems requires 1..={MAX_TRANSACT_WRITE_ITEMS} items, got {}",
                    ops.len()
                ),
            });
        }
        if let Some(tok) = client_request_token.filter(|t| !t.is_empty()) {
            let scoped = format!("{tenant_uuid}:{tok}");
            if self.idempotency_tokens.read().contains(&scoped) {
                return Ok(());
            }
        }

        let now_secs = current_unix_secs();
        let mut prepared = Vec::with_capacity(ops.len());
        let mut seen_keys = BTreeSet::new();
        let mut reasons = vec![CancellationReason::none(); ops.len()];
        let mut any_failed = false;

        // Phase 1: Optimistic read + condition evaluation + mutation staging (lock-free!).
        for (idx, op) in ops.into_iter().enumerate() {
            match op {
                TransactOp::ConditionCheck {
                    table_ref,
                    key,
                    condition_expression,
                    expr_ctx,
                } => {
                    let table = self.describe_table(tenant_uuid, &table_ref)?;
                    let (pk, sk) = table.extract_primary_keys(&key)?;
                    let encoded = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
                    if !seen_keys.insert(encoded.clone()) {
                        return Err(WideColumnError::Validation {
                            message:
                                "Transaction request cannot include multiple operations on one item"
                                    .to_string(),
                        });
                    }
                    let shard_idx = self.shard_index_for(tenant_uuid, &pk);
                    let existing = self
                        .read_live_record(&self.shards[shard_idx], &encoded, &table, now_secs)
                        .await?;
                    let cond = parse_condition_expression(&condition_expression, &expr_ctx)?;
                    if !evaluate_condition(&cond, existing.as_ref().map(|r| &r.item))? {
                        reasons[idx] = CancellationReason::conditional_check_failed(
                            "ConditionCheck evaluated false",
                        );
                        any_failed = true;
                    }
                    prepared.push(PreparedTxItem {
                        shard_id: u16::try_from(shard_idx).unwrap_or(0),
                        table,
                        encoded_key: encoded,
                        expected_version: existing.as_ref().map(|r| r.version_hlc),
                        old_item: existing.map(|r| r.item),
                        new_item: None,
                        is_write: false,
                    });
                }
                TransactOp::Put {
                    table_ref,
                    item,
                    condition_expression,
                    expr_ctx,
                } => {
                    let table = self.describe_table(tenant_uuid, &table_ref)?;
                    let (pk, sk) = table.extract_primary_keys(&item)?;
                    let encoded = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
                    if !seen_keys.insert(encoded.clone()) {
                        return Err(WideColumnError::Validation {
                            message:
                                "Transaction request cannot include multiple operations on one item"
                                    .to_string(),
                        });
                    }
                    let shard_idx = self.shard_index_for(tenant_uuid, &pk);
                    let existing = self
                        .read_live_record(&self.shards[shard_idx], &encoded, &table, now_secs)
                        .await?;
                    if let Some(ref c) = condition_expression {
                        if !c.trim().is_empty() {
                            let cond = parse_condition_expression(c, &expr_ctx)?;
                            if !evaluate_condition(&cond, existing.as_ref().map(|r| &r.item))? {
                                reasons[idx] = CancellationReason::conditional_check_failed(
                                    "Put ConditionExpression evaluated false",
                                );
                                any_failed = true;
                            }
                        }
                    }
                    prepared.push(PreparedTxItem {
                        shard_id: u16::try_from(shard_idx).unwrap_or(0),
                        table,
                        encoded_key: encoded,
                        expected_version: existing.as_ref().map(|r| r.version_hlc),
                        old_item: existing.map(|r| r.item),
                        new_item: Some(item),
                        is_write: true,
                    });
                }
                TransactOp::Update {
                    table_ref,
                    key,
                    update_expression,
                    condition_expression,
                    expr_ctx,
                } => {
                    let table = self.describe_table(tenant_uuid, &table_ref)?;
                    let (pk, sk) = table.extract_primary_keys(&key)?;
                    let encoded = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
                    if !seen_keys.insert(encoded.clone()) {
                        return Err(WideColumnError::Validation {
                            message:
                                "Transaction request cannot include multiple operations on one item"
                                    .to_string(),
                        });
                    }
                    let shard_idx = self.shard_index_for(tenant_uuid, &pk);
                    let existing = self
                        .read_live_record(&self.shards[shard_idx], &encoded, &table, now_secs)
                        .await?;
                    if let Some(ref c) = condition_expression {
                        if !c.trim().is_empty() {
                            let cond = parse_condition_expression(c, &expr_ctx)?;
                            if !evaluate_condition(&cond, existing.as_ref().map(|r| &r.item))? {
                                reasons[idx] = CancellationReason::conditional_check_failed(
                                    "Update ConditionExpression evaluated false",
                                );
                                any_failed = true;
                            }
                        }
                    }
                    let update_ast = parse_update_expression(&update_expression, &expr_ctx)?;
                    let mut updated = existing
                        .as_ref()
                        .map(|r| r.item.clone())
                        .unwrap_or_else(|| key.clone());
                    if !any_failed {
                        if let Err(err) = apply_update(&update_ast, &mut updated) {
                            reasons[idx] = CancellationReason::validation_error(err.to_string());
                            any_failed = true;
                        }
                    }
                    for (k, v) in &key {
                        updated.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                    prepared.push(PreparedTxItem {
                        shard_id: u16::try_from(shard_idx).unwrap_or(0),
                        table,
                        encoded_key: encoded,
                        expected_version: existing.as_ref().map(|r| r.version_hlc),
                        old_item: existing.map(|r| r.item),
                        new_item: Some(updated),
                        is_write: true,
                    });
                }
                TransactOp::Delete {
                    table_ref,
                    key,
                    condition_expression,
                    expr_ctx,
                } => {
                    let table = self.describe_table(tenant_uuid, &table_ref)?;
                    let (pk, sk) = table.extract_primary_keys(&key)?;
                    let encoded = KeyCodec::encode_primary_key(table.pk(), &pk, sk.as_ref())?;
                    if !seen_keys.insert(encoded.clone()) {
                        return Err(WideColumnError::Validation {
                            message:
                                "Transaction request cannot include multiple operations on one item"
                                    .to_string(),
                        });
                    }
                    let shard_idx = self.shard_index_for(tenant_uuid, &pk);
                    let existing = self
                        .read_live_record(&self.shards[shard_idx], &encoded, &table, now_secs)
                        .await?;
                    if let Some(ref c) = condition_expression {
                        if !c.trim().is_empty() {
                            let cond = parse_condition_expression(c, &expr_ctx)?;
                            if !evaluate_condition(&cond, existing.as_ref().map(|r| &r.item))? {
                                reasons[idx] = CancellationReason::conditional_check_failed(
                                    "Delete ConditionExpression evaluated false",
                                );
                                any_failed = true;
                            }
                        }
                    }
                    prepared.push(PreparedTxItem {
                        shard_id: u16::try_from(shard_idx).unwrap_or(0),
                        table,
                        encoded_key: encoded,
                        expected_version: existing.as_ref().map(|r| r.version_hlc),
                        old_item: existing.map(|r| r.item),
                        new_item: None,
                        is_write: true,
                    });
                }
            }
        }

        if any_failed {
            return Err(WideColumnError::TransactionCanceled { reasons });
        }

        // Phase 2: Acquire OCC stripes in deterministic sorted order & re-verify HLC versions!
        let stripe_indices =
            self.sorted_stripe_indices(prepared.iter().map(|p| p.encoded_key.as_slice()));
        let mut guards = Vec::with_capacity(stripe_indices.len());
        for s_idx in stripe_indices {
            guards.push(self.occ_stripes[s_idx].lock().await);
        }

        let mut conflict_reasons = vec![CancellationReason::none(); prepared.len()];
        let mut any_conflict = false;
        let verify_now = current_unix_secs();
        for (idx, item) in prepared.iter().enumerate() {
            let shard = &self.shards[usize::from(item.shard_id)];
            let current = self
                .read_live_record(shard, &item.encoded_key, &item.table, verify_now)
                .await?;
            let current_ver = current.map(|r| r.version_hlc);
            if current_ver != item.expected_version {
                conflict_reasons[idx] = CancellationReason::transaction_conflict(
                    "OCC HLC version mismatch detected during commit validation",
                );
                any_conflict = true;
            }
        }

        if any_conflict {
            return Err(WideColumnError::TransactionCanceled {
                reasons: conflict_reasons,
            });
        }

        // Group write mutations by shard.
        let commit_hlc = self.hlc.tick();
        let mut batches_by_shard: BTreeMap<u16, WriteBatch> = BTreeMap::new();
        let mut gsi_events = Vec::new();

        for item in prepared {
            if !item.is_write {
                continue;
            }
            let batch = batches_by_shard.entry(item.shard_id).or_default();
            if let Some(ref new_val) = item.new_item {
                let bytes = StoredRecord {
                    version_hlc: commit_hlc,
                    item: new_val.clone(),
                }
                .to_bytes()?;
                batch.put(&item.encoded_key, &bytes);
            } else {
                batch.delete(&item.encoded_key);
            }
            append_lsi_mutations(
                batch,
                &item.table,
                item.old_item.as_ref(),
                item.new_item.as_ref(),
                commit_hlc,
            )?;
            gsi_events.push(GsiProjectionEvent {
                table: item.table,
                old_item: item.old_item,
                new_item: item.new_item,
                version_hlc: commit_hlc,
            });
        }

        if batches_by_shard.len() <= 1 {
            // Single-shard fast path: one atomic SlateDB WriteBatch.
            if let Some((shard_id, batch)) = batches_by_shard.into_iter().next() {
                self.shards[usize::from(shard_id)]
                    .write_batch(batch)
                    .await?;
            }
        } else {
            // Cross-shard two-phase OCC intent commit: persist intent -> commit participants -> finalize.
            let tx_id = Uuid::now_v7().to_string();
            let intent_key = KeyCodec::encode_tx_intent_key(&tx_id);
            let participant_shards: Vec<u16> = batches_by_shard.keys().copied().collect();
            let coord_shard = &self.shards[usize::from(participant_shards[0])];

            let preparing = CrossShardTxIntent {
                tx_id: tx_id.clone(),
                hlc: commit_hlc,
                state: TxIntentState::Preparing,
                participant_shards: participant_shards.clone(),
            };
            let prep_bytes =
                serde_json::to_vec(&preparing).map_err(|e| WideColumnError::Internal {
                    detail: format!("serialize tx intent: {e}"),
                })?;
            coord_shard.put(&intent_key, &prep_bytes).await?;

            for (shard_id, batch) in batches_by_shard {
                self.shards[usize::from(shard_id)]
                    .write_batch(batch)
                    .await?;
            }

            let committed = CrossShardTxIntent {
                tx_id,
                hlc: commit_hlc,
                state: TxIntentState::Committed,
                participant_shards,
            };
            let commit_bytes =
                serde_json::to_vec(&committed).map_err(|e| WideColumnError::Internal {
                    detail: format!("serialize committed tx intent: {e}"),
                })?;
            coord_shard.put(&intent_key, &commit_bytes).await?;
            let _ = coord_shard.delete(&intent_key).await;
        }

        if let Some(tok) = client_request_token.filter(|t| !t.is_empty()) {
            self.idempotency_tokens
                .write()
                .insert(format!("{tenant_uuid}:{tok}"));
        }

        drop(guards);

        for ev in gsi_events {
            self.gsi_queue.enqueue(ev).await;
        }
        debug!(hlc = commit_hlc, "committed OCC TransactWriteItems");
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Internal Helpers
    // -----------------------------------------------------------------------

    fn shard_index_for(&self, tenant_uuid: &str, pk: &KeyScalar) -> usize {
        if self.shards.len() == 1 {
            return 0;
        }
        let mut pk_bytes = Vec::new();
        let _ = KeyCodec::encode_scalar(pk, &mut pk_bytes);
        let tenant_pk = TenantPk(twox_hash::XxHash3_64::oneshot(tenant_uuid.as_bytes()));
        let count = u16::try_from(self.shards.len()).unwrap_or(1);
        usize::from(hash_partition_to_shard(tenant_pk, &pk_bytes, count)) % self.shards.len()
    }

    fn shard_for_key(&self, tenant_uuid: &str, pk: &KeyScalar) -> Arc<WideColumnShardEngine> {
        let idx = self.shard_index_for(tenant_uuid, pk);
        Arc::clone(&self.shards[idx])
    }

    fn stripe_for(&self, encoded_key: &[u8]) -> Arc<AsyncMutex<()>> {
        let h = twox_hash::XxHash3_64::oneshot(encoded_key);
        let idx = (h as usize) % self.occ_stripes.len();
        Arc::clone(&self.occ_stripes[idx])
    }

    fn sorted_stripe_indices<'a, I>(&self, keys: I) -> Vec<usize>
    where
        I: Iterator<Item = &'a [u8]>,
    {
        let mut set = BTreeSet::new();
        for k in keys {
            let h = twox_hash::XxHash3_64::oneshot(k);
            set.insert((h as usize) % self.occ_stripes.len());
        }
        set.into_iter().collect()
    }

    async fn read_live_record(
        &self,
        shard: &WideColumnShardEngine,
        encoded_key: &[u8],
        table: &TableSchema,
        now_unix_secs: i64,
    ) -> Result<Option<StoredRecord>> {
        let Some(raw) = shard.get(encoded_key).await? else {
            return Ok(None);
        };
        let rec = StoredRecord::from_bytes(&raw)?;
        if is_item_expired(&rec.item, table.ttl.as_ref(), now_unix_secs) {
            return Ok(None);
        }
        Ok(Some(rec))
    }

    #[allow(clippy::too_many_arguments)]
    fn filter_and_paginate_rows(
        &self,
        table: &TableSchema,
        rows: Vec<(bytes::Bytes, bytes::Bytes)>,
        sk_filter: Option<(&str, &SortKeyCondition)>,
        filter_ast: Option<&crate::expressions::ConditionExpr>,
        projection: Option<&str>,
        expr_ctx: &ExpressionContext,
        limit: Option<usize>,
        exclusive_start_key: Option<&[u8]>,
        ascending: bool,
        now_secs: i64,
    ) -> Result<QueryPage> {
        let mut items = Vec::new();
        let mut scanned_count = 0usize;
        let mut last_evaluated_key = None;
        let mut last_evaluated_item_key = None;

        for (raw_key, raw_val) in rows {
            if let Some(start_k) = exclusive_start_key {
                let skip = if ascending {
                    raw_key.as_ref() <= start_k
                } else {
                    raw_key.as_ref() >= start_k
                };
                if skip {
                    continue;
                }
            }
            let rec = StoredRecord::from_bytes(&raw_val)?;
            if is_item_expired(&rec.item, table.ttl.as_ref(), now_secs) {
                continue;
            }
            if let Some((sk_attr, sk_cond)) = sk_filter {
                let Some(sk_val) = rec.item.get(sk_attr) else {
                    continue;
                };
                let sk_scalar = sk_val.to_key_scalar()?;
                if !sk_cond.matches(&sk_scalar)? {
                    continue;
                }
            }

            scanned_count += 1;

            let passes_filter = match filter_ast {
                Some(f) => evaluate_condition(f, Some(&rec.item))?,
                None => true,
            };
            if passes_filter {
                let projected = apply_projection(&rec.item, projection, expr_ctx)?;
                items.push(projected);
            }

            if let Some(max) = limit {
                if scanned_count >= max {
                    last_evaluated_key = Some(raw_key.to_vec());
                    last_evaluated_item_key = Some(extract_item_key_map(table, &rec.item));
                    break;
                }
            }
        }

        Ok(QueryPage {
            items,
            scanned_count,
            last_evaluated_key,
            last_evaluated_item_key,
        })
    }
}

fn extract_item_key_map(table: &TableSchema, item: &Item) -> Item {
    let mut out = BTreeMap::new();
    if let Some(v) = item.get(&table.pk_attr) {
        out.insert(table.pk_attr.clone(), v.clone());
    }
    if let Some(ref sk) = table.sk_attr {
        if let Some(v) = item.get(sk) {
            out.insert(sk.clone(), v.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ShardEngineConfig;
    use crate::expressions::AttrValue;
    use crate::indexes::{IndexKind, IndexProjection, ScalarType, SecondaryIndexDef};
    use object_store::memory::InMemory;
    use object_store::ObjectStore;
    use std::time::Duration;

    async fn test_coord() -> OccTransactionCoordinator {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut cfg = ShardEngineConfig::for_shard(0, "m", "t");
        cfg.nvme_cache_dir = None;
        cfg.flush_interval = Duration::from_millis(2);
        let eng = Arc::new(
            WideColumnShardEngine::open_with_store(cfg, store)
                .await
                .expect("eng"),
        );
        OccTransactionCoordinator::new(vec![eng]).expect("coord")
    }

    #[tokio::test]
    async fn coordinator_edge_cases_and_error_paths() {
        assert!(OccTransactionCoordinator::new(vec![]).is_err());
        let coord = test_coord().await;
        let tenant = "ten-unit-1";

        // Validation errors on table creation and missing tables.
        assert!(coord
            .create_table(TableSchema {
                table_pk: 0,
                table_uuid: String::new(),
                table_name: "".into(),
                tenant_uuid: tenant.into(),
                pk_attr: "pk".into(),
                sk_attr: None,
                attribute_types: BTreeMap::new(),
                lsis: vec![],
                gsis: vec![],
                ttl: None,
                created_at_unix_ms: 0,
            })
            .is_err());
        assert!(coord.describe_table(tenant, "nope").is_err());
        assert!(coord.delete_table(tenant, "nope").is_err());
        assert!(coord
            .update_time_to_live(
                tenant,
                "nope",
                TtlConfig {
                    enabled: true,
                    attribute_name: "ttl".into()
                }
            )
            .is_err());

        let schema = coord
            .create_table(TableSchema {
                table_pk: 0,
                table_uuid: String::new(),
                table_name: "t1".into(),
                tenant_uuid: tenant.into(),
                pk_attr: "pk".into(),
                sk_attr: None,
                attribute_types: BTreeMap::from([("pk".into(), ScalarType::S)]),
                lsis: vec![],
                gsis: vec![SecondaryIndexDef {
                    index_id: 0,
                    name: "g1".into(),
                    kind: IndexKind::Global,
                    pk_attr: "gpk".into(),
                    sk_attr: None,
                    projection: IndexProjection::All,
                }],
                ttl: None,
                created_at_unix_ms: 0,
            })
            .expect("create t1");

        // Describe by table_uuid works.
        assert_eq!(
            coord
                .describe_table(tenant, &schema.table_uuid)
                .expect("by uuid")
                .table_name,
            "t1"
        );

        // Conditional failure on UpdateItem and DeleteItem.
        let key = BTreeMap::from([("pk".into(), AttrValue::S("k1".into()))]);
        assert!(coord
            .update_item(
                tenant,
                UpdateItemParams {
                    table_ref: "t1".into(),
                    key: key.clone(),
                    update_expression: "SET v = :v".into(),
                    condition_expression: Some("attribute_exists(pk)".into()),
                    expr_ctx: ExpressionContext::new(
                        BTreeMap::new(),
                        BTreeMap::from([(":v".into(), AttrValue::N("1".into()))]),
                    ),
                }
            )
            .await
            .is_err());
        assert!(coord
            .delete_item(
                tenant,
                DeleteItemParams {
                    table_ref: "t1".into(),
                    key: key.clone(),
                    condition_expression: Some("attribute_exists(pk)".into()),
                    expr_ctx: ExpressionContext::default(),
                }
            )
            .await
            .is_err());

        // TransactWriteItems Put + Delete + validation errors (empty, duplicate item).
        assert!(coord
            .transact_write_items(tenant, None, vec![])
            .await
            .is_err());
        assert!(coord.transact_get_items(tenant, vec![]).await.is_err());
        assert!(coord
            .transact_write_items(
                tenant,
                None,
                vec![
                    TransactOp::Put {
                        table_ref: "t1".into(),
                        item: BTreeMap::from([
                            ("pk".into(), AttrValue::S("k1".into())),
                            ("gpk".into(), AttrValue::S("gp1".into())),
                        ]),
                        condition_expression: None,
                        expr_ctx: ExpressionContext::default(),
                    },
                    TransactOp::Delete {
                        table_ref: "t1".into(),
                        key: key.clone(),
                        condition_expression: None,
                        expr_ctx: ExpressionContext::default(),
                    },
                ]
            )
            .await
            .is_err());

        // Commit Put then Delete in separate transactions; verify TransactGetItems returns None.
        coord
            .transact_write_items(
                tenant,
                None,
                vec![TransactOp::Put {
                    table_ref: "t1".into(),
                    item: BTreeMap::from([
                        ("pk".into(), AttrValue::S("k1".into())),
                        ("gpk".into(), AttrValue::S("gp1".into())),
                    ]),
                    condition_expression: Some("attribute_not_exists(pk)".into()),
                    expr_ctx: ExpressionContext::default(),
                }],
            )
            .await
            .expect("tx put");
        coord.flush_gsi_projections().await.expect("flush gsi");

        // Scan on GSI works; scan on missing index fails.
        let gsi_scan = coord
            .scan(
                tenant,
                ScanParams {
                    table_ref: "t1".into(),
                    index_name: Some("g1".into()),
                    filter_expression: None,
                    projection_expression: None,
                    expr_ctx: ExpressionContext::default(),
                    limit: None,
                    exclusive_start_key: None,
                },
            )
            .await
            .expect("gsi scan");
        assert_eq!(gsi_scan.items.len(), 1);
        assert!(coord
            .scan(
                tenant,
                ScanParams {
                    table_ref: "t1".into(),
                    index_name: Some("missing_idx".into()),
                    filter_expression: None,
                    projection_expression: None,
                    expr_ctx: ExpressionContext::default(),
                    limit: None,
                    exclusive_start_key: None,
                },
            )
            .await
            .is_err());

        // Delete via transaction & verify TransactGetItems returns None.
        coord
            .transact_write_items(
                tenant,
                None,
                vec![TransactOp::Delete {
                    table_ref: "t1".into(),
                    key: key.clone(),
                    condition_expression: Some("attribute_exists(pk)".into()),
                    expr_ctx: ExpressionContext::default(),
                }],
            )
            .await
            .expect("tx delete");

        let got = coord
            .transact_get_items(
                tenant,
                vec![TransactGetOp {
                    table_ref: "t1".into(),
                    key: key.clone(),
                    projection_expression: None,
                    expr_ctx: ExpressionContext::default(),
                }],
            )
            .await
            .expect("tget");
        assert_eq!(got, vec![None]);

        // BatchWriteItem delete path.
        coord
            .batch_write_item(tenant, vec![("t1".into(), vec![BatchWriteOp::Delete(key)])])
            .await
            .expect("batch delete");
    }

    #[tokio::test]
    async fn transaction_cancellation_and_query_edge_paths() {
        let _clock = HlcClock::default();
        let coord = test_coord().await;
        let tenant = "ten-unit-2";

        // Empty partition key attribute rejected.
        assert!(coord
            .create_table(TableSchema {
                table_pk: 0,
                table_uuid: String::new(),
                table_name: "bad_pk".into(),
                tenant_uuid: tenant.into(),
                pk_attr: "".into(),
                sk_attr: None,
                attribute_types: BTreeMap::new(),
                lsis: vec![],
                gsis: vec![],
                ttl: None,
                created_at_unix_ms: 0,
            })
            .is_err());

        coord
            .create_table(TableSchema {
                table_pk: 0,
                table_uuid: String::new(),
                table_name: "acct".into(),
                tenant_uuid: tenant.into(),
                pk_attr: "pk".into(),
                sk_attr: Some("sk".into()),
                attribute_types: BTreeMap::from([
                    ("pk".into(), ScalarType::S),
                    ("sk".into(), ScalarType::N),
                ]),
                lsis: vec![],
                gsis: vec![],
                ttl: None,
                created_at_unix_ms: 0,
            })
            .expect("create acct");

        for sk in ["1", "2", "3"] {
            coord
                .put_item(
                    tenant,
                    PutItemParams {
                        table_ref: "acct".into(),
                        item: BTreeMap::from([
                            ("pk".into(), AttrValue::S("p1".into())),
                            ("sk".into(), AttrValue::N(sk.into())),
                            ("v".into(), AttrValue::N(sk.into())),
                        ]),
                        condition_expression: None,
                        expr_ctx: ExpressionContext::default(),
                    },
                )
                .await
                .expect("put");
        }

        // Missing index on query fails.
        assert!(coord
            .query(
                tenant,
                QueryParams {
                    table_ref: "acct".into(),
                    index_name: Some("no_such_idx".into()),
                    key_condition_expression: "pk = :p".into(),
                    filter_expression: None,
                    projection_expression: None,
                    expr_ctx: ExpressionContext::new(
                        BTreeMap::new(),
                        BTreeMap::from([(":p".into(), AttrValue::S("p1".into()))]),
                    ),
                    scan_index_forward: true,
                    limit: None,
                    exclusive_start_key: None,
                }
            )
            .await
            .is_err());

        // Descending query with pagination (ExclusiveStartKey).
        let p1 = coord
            .query(
                tenant,
                QueryParams {
                    table_ref: "acct".into(),
                    index_name: None,
                    key_condition_expression: "pk = :p".into(),
                    filter_expression: None,
                    projection_expression: None,
                    expr_ctx: ExpressionContext::new(
                        BTreeMap::new(),
                        BTreeMap::from([(":p".into(), AttrValue::S("p1".into()))]),
                    ),
                    scan_index_forward: false,
                    limit: Some(1),
                    exclusive_start_key: None,
                },
            )
            .await
            .expect("desc p1");
        assert_eq!(p1.items.len(), 1);
        assert_eq!(p1.items[0].get("sk"), Some(&AttrValue::N("3".into())));
        let p2 = coord
            .query(
                tenant,
                QueryParams {
                    table_ref: "acct".into(),
                    index_name: None,
                    key_condition_expression: "pk = :p".into(),
                    filter_expression: None,
                    projection_expression: None,
                    expr_ctx: ExpressionContext::new(
                        BTreeMap::new(),
                        BTreeMap::from([(":p".into(), AttrValue::S("p1".into()))]),
                    ),
                    scan_index_forward: false,
                    limit: Some(2),
                    exclusive_start_key: p1.last_evaluated_key,
                },
            )
            .await
            .expect("desc p2");
        assert_eq!(p2.items.len(), 2);
        assert_eq!(p2.items[0].get("sk"), Some(&AttrValue::N("2".into())));

        // TransactWriteItems failing Put, Update, and Delete conditions return exact CancellationReasons!
        let k1 = BTreeMap::from([
            ("pk".into(), AttrValue::S("p1".into())),
            ("sk".into(), AttrValue::N("1".into())),
        ]);
        let k2 = BTreeMap::from([
            ("pk".into(), AttrValue::S("p1".into())),
            ("sk".into(), AttrValue::N("2".into())),
        ]);
        let k3 = BTreeMap::from([
            ("pk".into(), AttrValue::S("p1".into())),
            ("sk".into(), AttrValue::N("3".into())),
        ]);
        let err = coord
            .transact_write_items(
                tenant,
                None,
                vec![
                    TransactOp::Put {
                        table_ref: "acct".into(),
                        item: k1.clone(),
                        condition_expression: Some("attribute_not_exists(pk)".into()),
                        expr_ctx: ExpressionContext::default(),
                    },
                    TransactOp::Update {
                        table_ref: "acct".into(),
                        key: k2.clone(),
                        update_expression: "SET v = :x".into(),
                        condition_expression: Some("attribute_not_exists(pk)".into()),
                        expr_ctx: ExpressionContext::new(
                            BTreeMap::new(),
                            BTreeMap::from([(":x".into(), AttrValue::N("9".into()))]),
                        ),
                    },
                    TransactOp::Delete {
                        table_ref: "acct".into(),
                        key: k3.clone(),
                        condition_expression: Some("attribute_not_exists(pk)".into()),
                        expr_ctx: ExpressionContext::default(),
                    },
                ],
            )
            .await
            .expect_err("all 3 conditions fail");
        match err {
            WideColumnError::TransactionCanceled { reasons } => {
                assert_eq!(reasons.len(), 3);
                assert!(reasons.iter().all(|r| r.code == "ConditionalCheckFailed"));
            }
            other => panic!("expected TransactionCanceled, got {other:?}"),
        }

        // Duplicate key in ConditionCheck & Update rejected.
        assert!(coord
            .transact_write_items(
                tenant,
                None,
                vec![
                    TransactOp::ConditionCheck {
                        table_ref: "acct".into(),
                        key: k1.clone(),
                        condition_expression: "attribute_exists(pk)".into(),
                        expr_ctx: ExpressionContext::default(),
                    },
                    TransactOp::ConditionCheck {
                        table_ref: "acct".into(),
                        key: k1.clone(),
                        condition_expression: "attribute_exists(pk)".into(),
                        expr_ctx: ExpressionContext::default(),
                    },
                ],
            )
            .await
            .is_err());
        assert!(coord
            .transact_write_items(
                tenant,
                None,
                vec![
                    TransactOp::Update {
                        table_ref: "acct".into(),
                        key: k1.clone(),
                        update_expression: "SET v = :x".into(),
                        condition_expression: None,
                        expr_ctx: ExpressionContext::new(
                            BTreeMap::new(),
                            BTreeMap::from([(":x".into(), AttrValue::N("9".into()))]),
                        ),
                    },
                    TransactOp::Update {
                        table_ref: "acct".into(),
                        key: k1,
                        update_expression: "SET v = :x".into(),
                        condition_expression: None,
                        expr_ctx: ExpressionContext::new(
                            BTreeMap::new(),
                            BTreeMap::from([(":x".into(), AttrValue::N("9".into()))]),
                        ),
                    },
                ],
            )
            .await
            .is_err());
    }
}

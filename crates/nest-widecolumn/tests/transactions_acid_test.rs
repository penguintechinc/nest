//! ACID concurrency test for `OccTransactionCoordinator` (`20` concurrent
//! `TransactWriteItems` bank transfers across `10` accounts asserting `100%`
//! sum conservation and exact per-item `CancellationReasons`), plus exhaustive
//! tests for DynamoDB expressions, sync LSI, async GSI, and TTL expiration.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use nest_widecolumn::{
    apply_update, evaluate_condition, parse_condition_expression, parse_update_expression,
    AttrValue, ExpressionContext, IndexKind, IndexProjection, Item, OccTransactionCoordinator,
    PutItemParams, QueryParams, ScalarType, SecondaryIndexDef, ShardEngineConfig, TableSchema,
    TransactGetOp, TransactOp, TtlConfig, UpdateItemParams, WideColumnError, WideColumnShardEngine,
};
use object_store::memory::InMemory;
use object_store::ObjectStore;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tokio::sync::Barrier;

async fn open_in_memory_coordinator(num_shards: u16) -> Arc<OccTransactionCoordinator> {
    let mut shards = Vec::with_capacity(usize::from(num_shards));
    for sid in 0..num_shards {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let mut cfg = ShardEngineConfig::for_shard(sid, "mem", format!("shard-{sid:02}"));
        cfg.nvme_cache_dir = None;
        cfg.l1_ram_cache_bytes = 8 * 1024 * 1024;
        cfg.flush_interval = Duration::from_millis(2);
        let eng = WideColumnShardEngine::open_with_store(cfg, store)
            .await
            .expect("open in-memory shard");
        shards.push(Arc::new(eng));
    }
    Arc::new(OccTransactionCoordinator::new(shards).expect("coordinator"))
}

fn item_kv(pairs: Vec<(&str, AttrValue)>) -> Item {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn ctx_vals(pairs: Vec<(&str, AttrValue)>) -> ExpressionContext {
    ExpressionContext::new(
        BTreeMap::new(),
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn twenty_concurrent_bank_transfers_preserve_total_balance_invariant_100_percent() {
    // Use 4 virtual shards so transfers exercise BOTH single-shard atomic WriteBatch
    // AND cross-shard two-phase OCC intent commit concurrently!
    let coord = open_in_memory_coordinator(4).await;
    let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee01";

    coord
        .create_table(TableSchema {
            table_pk: 0,
            table_uuid: String::new(),
            table_name: "bank_accounts".to_string(),
            tenant_uuid: tenant.to_string(),
            pk_attr: "account_id".to_string(),
            sk_attr: None,
            attribute_types: BTreeMap::from([("account_id".to_string(), ScalarType::S)]),
            lsis: Vec::new(),
            gsis: Vec::new(),
            ttl: None,
            created_at_unix_ms: 0,
        })
        .expect("create bank_accounts");

    const NUM_ACCOUNTS: usize = 10;
    const INITIAL_BALANCE: i64 = 1_000;
    const EXPECTED_TOTAL: i64 = (NUM_ACCOUNTS as i64) * INITIAL_BALANCE;

    for i in 0..NUM_ACCOUNTS {
        coord
            .put_item(
                tenant,
                PutItemParams {
                    table_ref: "bank_accounts".to_string(),
                    item: item_kv(vec![
                        ("account_id", AttrValue::S(format!("acct-{i}"))),
                        ("balance", AttrValue::N(INITIAL_BALANCE.to_string())),
                    ]),
                    condition_expression: Some("attribute_not_exists(account_id)".to_string()),
                    expr_ctx: ExpressionContext::default(),
                },
            )
            .await
            .expect("seed account");
    }

    const WORKERS: usize = 20;
    const TRANSFERS_PER_WORKER: usize = 5;
    let barrier = Arc::new(Barrier::new(WORKERS));
    let committed = Arc::new(AtomicUsize::new(0));
    let canceled = Arc::new(AtomicUsize::new(0));
    let conflict_reasons_seen = Arc::new(AtomicUsize::new(0));

    let mut handles = Vec::with_capacity(WORKERS);
    for worker_id in 0..WORKERS {
        let coord = Arc::clone(&coord);
        let barrier = Arc::clone(&barrier);
        let committed = Arc::clone(&committed);
        let canceled = Arc::clone(&canceled);
        let conflict_reasons_seen = Arc::clone(&conflict_reasons_seen);

        handles.push(tokio::spawn(async move {
            let mut rng = StdRng::seed_from_u64(0xBADC_0FFE + worker_id as u64);
            barrier.wait().await;

            for _ in 0..TRANSFERS_PER_WORKER {
                let src = rng.random_range(0..NUM_ACCOUNTS);
                let mut dst = rng.random_range(0..NUM_ACCOUNTS);
                if dst == src {
                    dst = (dst + 1) % NUM_ACCOUNTS;
                }
                let amount: i64 = rng.random_range(10..=250);

                let ops = vec![
                    TransactOp::Update {
                        table_ref: "bank_accounts".to_string(),
                        key: item_kv(vec![("account_id", AttrValue::S(format!("acct-{src}")))]),
                        update_expression: "SET balance = balance - :amt".to_string(),
                        condition_expression: Some("balance >= :amt".to_string()),
                        expr_ctx: ctx_vals(vec![(":amt", AttrValue::N(amount.to_string()))]),
                    },
                    TransactOp::Update {
                        table_ref: "bank_accounts".to_string(),
                        key: item_kv(vec![("account_id", AttrValue::S(format!("acct-{dst}")))]),
                        update_expression: "SET balance = balance + :amt".to_string(),
                        condition_expression: Some("attribute_exists(account_id)".to_string()),
                        expr_ctx: ctx_vals(vec![(":amt", AttrValue::N(amount.to_string()))]),
                    },
                ];

                match coord.transact_write_items(tenant, None, ops).await {
                    Ok(()) => {
                        committed.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(WideColumnError::TransactionCanceled { reasons }) => {
                        assert_eq!(
                            reasons.len(),
                            2,
                            "CancellationReasons must align 1:1 with TransactItems"
                        );
                        assert!(
                            reasons.iter().any(|r| {
                                r.code == "TransactionConflict"
                                    || r.code == "ConditionalCheckFailed"
                            }),
                            "canceled tx must carry explicit reason code: {reasons:?}"
                        );
                        if reasons.iter().any(|r| r.code == "TransactionConflict") {
                            conflict_reasons_seen.fetch_add(1, Ordering::SeqCst);
                        }
                        canceled.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(other) => panic!("unexpected transaction error: {other:?}"),
                }
            }
        }));
    }

    for h in handles {
        h.await.expect("worker join");
    }

    // Read all 10 accounts atomically via TransactGetItems and verify 100% sum conservation!
    let get_ops: Vec<TransactGetOp> = (0..NUM_ACCOUNTS)
        .map(|i| TransactGetOp {
            table_ref: "bank_accounts".to_string(),
            key: item_kv(vec![("account_id", AttrValue::S(format!("acct-{i}")))]),
            projection_expression: None,
            expr_ctx: ExpressionContext::default(),
        })
        .collect();
    let rows = coord
        .transact_get_items(tenant, get_ops)
        .await
        .expect("transact_get_items");

    let mut total_balance: i64 = 0;
    for (idx, row) in rows.into_iter().enumerate() {
        let it = row.expect("account must exist");
        let bal: i64 = match it.get("balance") {
            Some(AttrValue::N(n)) => n.parse().expect("parse balance"),
            other => panic!("account {idx} invalid balance: {other:?}"),
        };
        assert!(bal >= 0, "account {idx} went negative: {bal}");
        total_balance += bal;
    }

    assert_eq!(
        total_balance,
        EXPECTED_TOTAL,
        "100% sum conservation violated! committed={} canceled={} conflicts={}",
        committed.load(Ordering::SeqCst),
        canceled.load(Ordering::SeqCst),
        conflict_reasons_seen.load(Ordering::SeqCst),
    );
    assert!(
        committed.load(Ordering::SeqCst) > 0,
        "at least one transfer must commit"
    );

    // Explicitly verify ConditionCheck failure produces exact per-item CancellationReasons!
    let err = coord
        .transact_write_items(
            tenant,
            None,
            vec![
                TransactOp::ConditionCheck {
                    table_ref: "bank_accounts".to_string(),
                    key: item_kv(vec![("account_id", AttrValue::S("acct-0".into()))]),
                    condition_expression: "balance >= :huge".to_string(),
                    expr_ctx: ctx_vals(vec![(":huge", AttrValue::N("9999999".into()))]),
                },
                TransactOp::Put {
                    table_ref: "bank_accounts".to_string(),
                    item: item_kv(vec![
                        ("account_id", AttrValue::S("acct-new".into())),
                        ("balance", AttrValue::N("10".into())),
                    ]),
                    condition_expression: None,
                    expr_ctx: ExpressionContext::default(),
                },
            ],
        )
        .await
        .expect_err("insufficient balance ConditionCheck must cancel tx");

    match err {
        WideColumnError::TransactionCanceled { reasons } => {
            assert_eq!(reasons.len(), 2);
            assert_eq!(reasons[0].code, "ConditionalCheckFailed");
            assert_eq!(reasons[1].code, "None");
        }
        other => panic!("expected TransactionCanceled, got {other:?}"),
    }
}

#[tokio::test]
async fn sync_lsi_async_gsi_and_ttl_expiration_work_end_to_end() {
    let coord = open_in_memory_coordinator(2).await;
    let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee02";

    coord
        .create_table(TableSchema {
            table_pk: 0,
            table_uuid: String::new(),
            table_name: "orders".to_string(),
            tenant_uuid: tenant.to_string(),
            pk_attr: "customer_id".to_string(),
            sk_attr: Some("order_id".to_string()),
            attribute_types: BTreeMap::from([
                ("customer_id".to_string(), ScalarType::S),
                ("order_id".to_string(), ScalarType::S),
                ("total_cents".to_string(), ScalarType::N),
                ("status".to_string(), ScalarType::S),
            ]),
            lsis: vec![SecondaryIndexDef {
                index_id: 0,
                name: "lsi_by_total".to_string(),
                kind: IndexKind::Local,
                pk_attr: "customer_id".to_string(),
                sk_attr: Some("total_cents".to_string()),
                projection: IndexProjection::All,
            }],
            gsis: vec![SecondaryIndexDef {
                index_id: 0,
                name: "gsi_by_status".to_string(),
                kind: IndexKind::Global,
                pk_attr: "status".to_string(),
                sk_attr: Some("total_cents".to_string()),
                projection: IndexProjection::Include(vec!["region".to_string()]),
            }],
            ttl: Some(TtlConfig {
                enabled: true,
                attribute_name: "expires_at".to_string(),
            }),
            created_at_unix_ms: 0,
        })
        .expect("create orders");

    let live_ttl = nest_widecolumn::current_unix_secs() + 3600;
    let expired_ttl = nest_widecolumn::current_unix_secs() - 60;

    for (cid, oid, total, status, ttl, region) in [
        ("c1", "ord-1", "500", "PAID", live_ttl, "us-east"),
        ("c1", "ord-2", "1500", "PAID", live_ttl, "us-west"),
        ("c2", "ord-3", "250", "PAID", live_ttl, "eu-central"),
        ("c1", "ord-expired", "9999", "PAID", expired_ttl, "us-east"),
    ] {
        coord
            .put_item(
                tenant,
                PutItemParams {
                    table_ref: "orders".to_string(),
                    item: item_kv(vec![
                        ("customer_id", AttrValue::S(cid.into())),
                        ("order_id", AttrValue::S(oid.into())),
                        ("total_cents", AttrValue::N(total.into())),
                        ("status", AttrValue::S(status.into())),
                        ("region", AttrValue::S(region.into())),
                        ("expires_at", AttrValue::N(ttl.to_string())),
                    ]),
                    condition_expression: None,
                    expr_ctx: ExpressionContext::default(),
                },
            )
            .await
            .expect("put order");
    }

    // 1. Synchronous LSI query works IMMEDIATELY (no GSI flush needed) and filters out expired item!
    let lsi_page = coord
        .query(
            tenant,
            QueryParams {
                table_ref: "orders".to_string(),
                index_name: Some("lsi_by_total".to_string()),
                key_condition_expression: "customer_id = :c AND total_cents >= :min".to_string(),
                filter_expression: None,
                projection_expression: None,
                expr_ctx: ctx_vals(vec![
                    (":c", AttrValue::S("c1".into())),
                    (":min", AttrValue::N("400".into())),
                ]),
                scan_index_forward: true,
                limit: None,
                exclusive_start_key: None,
            },
        )
        .await
        .expect("lsi query");
    assert_eq!(lsi_page.items.len(), 2);
    assert_eq!(
        lsi_page.items[0].get("order_id"),
        Some(&AttrValue::S("ord-1".into()))
    );
    assert_eq!(
        lsi_page.items[1].get("order_id"),
        Some(&AttrValue::S("ord-2".into()))
    );

    // 2. Async GSI query after flush returns cross-partition items sorted numerically by total_cents!
    coord.flush_gsi_projections().await.expect("flush gsi");
    let gsi_page = coord
        .query(
            tenant,
            QueryParams {
                table_ref: "orders".to_string(),
                index_name: Some("gsi_by_status".to_string()),
                key_condition_expression: "#st = :paid AND total_cents BETWEEN :lo AND :hi"
                    .to_string(),
                filter_expression: Some("begins_with(region, :reg)".to_string()),
                projection_expression: Some("order_id, total_cents, region".to_string()),
                expr_ctx: ExpressionContext::new(
                    BTreeMap::from([("#st".to_string(), "status".to_string())]),
                    BTreeMap::from([
                        (":paid".to_string(), AttrValue::S("PAID".into())),
                        (":lo".to_string(), AttrValue::N("100".into())),
                        (":hi".to_string(), AttrValue::N("2000".into())),
                        (":reg".to_string(), AttrValue::S("us-".into())),
                    ]),
                ),
                scan_index_forward: false,
                limit: None,
                exclusive_start_key: None,
            },
        )
        .await
        .expect("gsi query");
    assert_eq!(gsi_page.items.len(), 2);
    // Descending order: 1500 then 500
    assert_eq!(
        gsi_page.items[0].get("order_id"),
        Some(&AttrValue::S("ord-2".into()))
    );
    assert_eq!(
        gsi_page.items[1].get("order_id"),
        Some(&AttrValue::S("ord-1".into()))
    );

    // 3. TTL compaction sweep purges the 1 expired item cleanly.
    let purged = coord
        .sweep_ttl(tenant, "orders", None)
        .await
        .expect("sweep ttl");
    assert_eq!(purged, 1);

    // 4. UpdateItem mutating status moves item out of old GSI partition after flush.
    let _ = coord
        .update_item(
            tenant,
            UpdateItemParams {
                table_ref: "orders".to_string(),
                key: item_kv(vec![
                    ("customer_id", AttrValue::S("c1".into())),
                    ("order_id", AttrValue::S("ord-1".into())),
                ]),
                update_expression: "SET #st = :shipped, total_cents = total_cents + :tax"
                    .to_string(),
                condition_expression: Some("attribute_exists(order_id)".to_string()),
                expr_ctx: ExpressionContext::new(
                    BTreeMap::from([("#st".to_string(), "status".to_string())]),
                    BTreeMap::from([
                        (":shipped".to_string(), AttrValue::S("SHIPPED".into())),
                        (":tax".to_string(), AttrValue::N("50".into())),
                    ]),
                ),
            },
        )
        .await
        .expect("update order");
    coord.flush_gsi_projections().await.expect("flush gsi 2");

    let shipped = coord
        .query(
            tenant,
            QueryParams {
                table_ref: "orders".to_string(),
                index_name: Some("gsi_by_status".to_string()),
                key_condition_expression: "#st = :shipped".to_string(),
                filter_expression: None,
                projection_expression: None,
                expr_ctx: ExpressionContext::new(
                    BTreeMap::from([("#st".to_string(), "status".to_string())]),
                    BTreeMap::from([(":shipped".to_string(), AttrValue::S("SHIPPED".into()))]),
                ),
                scan_index_forward: true,
                limit: None,
                exclusive_start_key: None,
            },
        )
        .await
        .expect("query shipped gsi");
    assert_eq!(shipped.items.len(), 1);
    assert_eq!(
        shipped.items[0].get("total_cents"),
        Some(&AttrValue::N("550".into()))
    );
}

#[test]
fn expression_parser_evaluates_all_condition_and_update_operators() {
    let mut item = item_kv(vec![
        ("pk", AttrValue::S("user-1".into())),
        ("score", AttrValue::N("42.5".into())),
        ("name", AttrValue::S("Alice Penguin".into())),
        ("tags", AttrValue::Ss(vec!["alpha".into(), "beta".into()])),
        ("nums", AttrValue::Ns(vec!["1".into(), "2".into()])),
        ("items", AttrValue::L(vec![AttrValue::S("x".into())])),
        (
            "meta",
            AttrValue::M(BTreeMap::from([(
                "tier".to_string(),
                AttrValue::S("pro".into()),
            )])),
        ),
        ("obsolete", AttrValue::Bool(true)),
    ]);

    let ctx = ExpressionContext::new(
        BTreeMap::from([("#n".to_string(), "name".to_string())]),
        BTreeMap::from([
            (":lo".to_string(), AttrValue::N("40".into())),
            (":hi".to_string(), AttrValue::N("50".into())),
            (":pref".to_string(), AttrValue::S("Alice".into())),
            (":tag".to_string(), AttrValue::S("beta".into())),
            (":str_type".to_string(), AttrValue::S("S".into())),
            (":pro".to_string(), AttrValue::S("pro".into())),
            (":ent".to_string(), AttrValue::S("enterprise".into())),
            (":zero".to_string(), AttrValue::N("0".into())),
            (":min_len".to_string(), AttrValue::N("5".into())),
        ]),
    );

    let cond = parse_condition_expression(
        "attribute_exists(pk) AND attribute_not_exists(missing) AND attribute_type(#n, :str_type) \
         AND begins_with(#n, :pref) AND contains(tags, :tag) AND score BETWEEN :lo AND :hi \
         AND meta.tier IN (:pro, :ent) AND size(#n) > :min_len AND (NOT score < :zero OR score <> :zero)",
        &ctx,
    )
    .expect("parse rich condition");
    assert!(evaluate_condition(&cond, Some(&item)).expect("eval rich condition"));

    let upd_ctx = ExpressionContext::new(
        BTreeMap::new(),
        BTreeMap::from([
            (":delta".to_string(), AttrValue::N("7.5".into())),
            (":fallback".to_string(), AttrValue::S("default-val".into())),
            (
                ":extra_list".to_string(),
                AttrValue::L(vec![AttrValue::S("y".into())]),
            ),
            (":add_tags".to_string(), AttrValue::Ss(vec!["gamma".into()])),
            (":del_tags".to_string(), AttrValue::Ss(vec!["alpha".into()])),
            (":add_num".to_string(), AttrValue::N("10".into())),
        ]),
    );
    let upd = parse_update_expression(
        "SET score = score + :delta, note = if_not_exists(note, :fallback), items = list_append(items, :extra_list) \
         REMOVE obsolete \
         ADD tags :add_tags, counter :add_num \
         DELETE tags :del_tags",
        &upd_ctx,
    )
    .expect("parse full update");
    apply_update(&upd, &mut item).expect("apply full update");

    assert_eq!(item.get("score"), Some(&AttrValue::N("50".into())));
    assert_eq!(item.get("note"), Some(&AttrValue::S("default-val".into())));
    assert_eq!(
        item.get("items"),
        Some(&AttrValue::L(vec![
            AttrValue::S("x".into()),
            AttrValue::S("y".into())
        ]))
    );
    assert!(!item.contains_key("obsolete"));
    assert_eq!(item.get("counter"), Some(&AttrValue::N("10".into())));
    assert_eq!(
        item.get("tags"),
        Some(&AttrValue::Ss(vec!["beta".into(), "gamma".into()]))
    );
}

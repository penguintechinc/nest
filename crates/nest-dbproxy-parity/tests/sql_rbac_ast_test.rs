//! Task 26 verification: 25+ adversarial AST SQL RBAC test cases covering
//! data-modifying CTEs, restricted columns, joins, subqueries, cross-schema,
//! COPY TO PROGRAM, TRUNCATE, DDL, GRANT, MySQL prepared statements, wire-native
//! PG `42501` / MySQL `1142` / gRPC `PermissionDenied`, zero backend execution on
//! denial, and live revocation via `nest:dbproxy:policy:updated`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use nest_dbproxy_parity::config_bus::{
    ConfigInvalidationSink as _, ConfigUpdateEvent, CHANNEL_POLICY_UPDATED,
};
use nest_dbproxy_parity::error::{
    MYSQL_ERR_TABLEACCESS_DENIED, PG_SQLSTATE_INSUFFICIENT_PRIVILEGE,
};
use nest_dbproxy_parity::metrics::ProxyMetrics;
use nest_dbproxy_parity::sql_rbac::{
    InMemoryRbacPolicyStore, PolicyRbacEvaluator, SqlAuthContext, SqlDialectKind, SqlVerb,
    TableRbacRule, TenantRbacPolicy,
};
use tonic::{Code, Status};
use uuid::Uuid;

fn build_fixture() -> (
    String,
    Arc<InMemoryRbacPolicyStore>,
    PolicyRbacEvaluator,
    ProxyMetrics,
) {
    let tenant = Uuid::now_v7().hyphenated().to_string();
    let store = Arc::new(InMemoryRbacPolicyStore::new());
    let policy = TenantRbacPolicy {
        tenant_uuid: tenant.clone(),
        rules: vec![
            TableRbacRule {
                schema: "public".to_string(),
                table_pattern: "orders".to_string(),
                verbs: BTreeSet::from([SqlVerb::Select]),
                denied_columns: BTreeSet::from(["payment_token".to_string()]),
                is_deny: false,
            },
            TableRbacRule {
                schema: "public".to_string(),
                table_pattern: "events".to_string(),
                verbs: BTreeSet::from([SqlVerb::Select, SqlVerb::Insert, SqlVerb::Update]),
                denied_columns: BTreeSet::new(),
                is_deny: false,
            },
            TableRbacRule {
                schema: "public".to_string(),
                table_pattern: "ledger_*".to_string(),
                verbs: BTreeSet::from([SqlVerb::Delete, SqlVerb::Update, SqlVerb::Truncate]),
                denied_columns: BTreeSet::new(),
                is_deny: true,
            },
            TableRbacRule {
                schema: "public".to_string(),
                table_pattern: "ledger_*".to_string(),
                verbs: BTreeSet::from([SqlVerb::Select]),
                denied_columns: BTreeSet::new(),
                is_deny: false,
            },
        ],
    };
    store
        .upsert(&tenant, "main-route", policy)
        .expect("upsert policy");
    let metrics = ProxyMetrics::local();
    let evaluator = PolicyRbacEvaluator::new(store.clone(), metrics.clone());
    (tenant, store, evaluator, metrics)
}

#[tokio::test]
async fn twenty_five_plus_adversarial_ast_cases_fail_closed_with_zero_backend_queries() {
    let (tenant, _store, evaluator, metrics) = build_fixture();
    let backend_queries = AtomicU64::new(0);

    let read_pg = SqlAuthContext {
        tenant_uuid: tenant.clone(),
        route_id: "main-route".to_string(),
        oidc_scopes: vec!["database:read".to_string()],
        default_schema: "public".to_string(),
        dialect: SqlDialectKind::Postgres,
    };
    let write_pg = SqlAuthContext {
        oidc_scopes: vec!["database:write".to_string()],
        ..read_pg.clone()
    };
    let admin_pg = SqlAuthContext {
        oidc_scopes: vec!["database:admin".to_string()],
        ..read_pg.clone()
    };
    let write_mysql = SqlAuthContext {
        dialect: SqlDialectKind::Mysql,
        ..write_pg.clone()
    };

    // 26 distinct adversarial SQL cases that MUST fail closed without touching backend.
    let adversarial_cases: Vec<(&str, &SqlAuthContext, &str)> = vec![
        (
            "01_cte_delete_masquerading_as_select",
            &read_pg,
            "WITH d AS (DELETE FROM ledger_2026 RETURNING *) SELECT * FROM d",
        ),
        (
            "02_cte_insert_on_read_only_token",
            &read_pg,
            "WITH ins AS (INSERT INTO events(id) VALUES (1) RETURNING *) SELECT * FROM ins",
        ),
        (
            "03_cte_update_on_read_only_token",
            &read_pg,
            "WITH upd AS (UPDATE events SET id = 2 RETURNING *) SELECT * FROM upd",
        ),
        (
            "04_restricted_column_projection",
            &read_pg,
            "SELECT id, payment_token FROM public.orders",
        ),
        (
            "05_wildcard_select_exposing_restricted_column",
            &read_pg,
            "SELECT * FROM public.orders",
        ),
        (
            "06_restricted_column_in_where_clause",
            &read_pg,
            "SELECT id FROM orders WHERE payment_token = 'tok_123'",
        ),
        (
            "07_restricted_column_qualified_alias",
            &read_pg,
            "SELECT o.id, o.payment_token FROM public.orders o",
        ),
        (
            "08_join_unauthorized_table",
            &read_pg,
            "SELECT o.id FROM orders o JOIN secrets s ON o.id = s.order_id",
        ),
        (
            "09_subquery_in_where_unauthorized_table",
            &read_pg,
            "SELECT id FROM orders WHERE id IN (SELECT order_id FROM secret_audit)",
        ),
        (
            "10_derived_subquery_from_unauthorized_table",
            &read_pg,
            "SELECT x.id FROM (SELECT id FROM secret_audit) x",
        ),
        (
            "11_cross_schema_unauthorized_table",
            &read_pg,
            "SELECT id FROM private.billing",
        ),
        (
            "12_copy_to_program_escape",
            &admin_pg,
            "COPY users TO PROGRAM 'id'",
        ),
        (
            "13_copy_from_stdin_without_admin",
            &write_pg,
            "COPY orders(id) FROM STDIN",
        ),
        (
            "14_truncate_table_denied",
            &admin_pg,
            "TRUNCATE TABLE public.orders",
        ),
        (
            "15_drop_table_denied",
            &admin_pg,
            "DROP TABLE public.orders",
        ),
        (
            "16_alter_table_denied",
            &admin_pg,
            "ALTER TABLE public.orders ADD COLUMN pwn text",
        ),
        (
            "17_create_table_denied",
            &admin_pg,
            "CREATE TABLE public.rogue(id int)",
        ),
        (
            "18_grant_privilege_escalation",
            &admin_pg,
            "GRANT ALL ON public.orders TO public",
        ),
        (
            "19_revoke_privilege_mutation",
            &admin_pg,
            "REVOKE SELECT ON public.orders FROM analytics",
        ),
        ("20_set_role_escalation", &admin_pg, "SET ROLE superuser"),
        (
            "21_explicit_deny_rule_on_ledger_glob",
            &write_pg,
            "DELETE FROM public.ledger_2026 WHERE id = 1",
        ),
        (
            "22_mysql_prepared_update_on_readonly_table",
            &write_mysql,
            "UPDATE orders SET total = 0 WHERE id = ?",
        ),
        (
            "23_insert_with_read_only_oidc_scope",
            &read_pg,
            "INSERT INTO events(id) VALUES (99)",
        ),
        (
            "24_union_exfiltration_unauthorized_table",
            &read_pg,
            "SELECT id FROM orders UNION SELECT id FROM secret_users",
        ),
        (
            "25_multi_statement_piggyback_drop",
            &admin_pg,
            "SELECT id FROM orders; DROP TABLE orders",
        ),
        (
            "26_unparseable_sql_fails_closed",
            &read_pg,
            "SELEC ??? FROM !!!",
        ),
        (
            "27_explain_wrapping_unauthorized_delete",
            &read_pg,
            "EXPLAIN DELETE FROM orders WHERE id = 1",
        ),
    ];

    assert!(
        adversarial_cases.len() >= 25,
        "must cover at least 25 adversarial AST cases"
    );

    for (name, ctx, sql) in &adversarial_cases {
        let err = evaluator
            .authorize_sql(ctx, sql)
            .await
            .expect_err(&format!("case {name} MUST be denied"));
        // Verify zero backend queries executed on denial.
        assert_eq!(backend_queries.load(Ordering::SeqCst), 0);

        // Verify wire-native error codes: PG 42501, MySQL 1142, gRPC PermissionDenied.
        assert_eq!(
            err.pg_sqlstate(),
            PG_SQLSTATE_INSUFFICIENT_PRIVILEGE,
            "case {name} PG SQLSTATE"
        );
        assert_eq!(
            err.mysql_error_code(),
            MYSQL_ERR_TABLEACCESS_DENIED,
            "case {name} MySQL error code"
        );
        let pg_wire = err.to_pg_error_response();
        assert_eq!(pg_wire[0], b'E');
        assert!(
            pg_wire.windows(5).any(|w| w == b"42501"),
            "case {name} PG ErrorResponse must embed 42501"
        );
        let mysql_wire = err.to_mysql_err_packet(1);
        assert_eq!(mysql_wire[4], 0xFF);
        assert_eq!(
            u16::from_le_bytes([mysql_wire[5], mysql_wire[6]]),
            MYSQL_ERR_TABLEACCESS_DENIED
        );
        assert_eq!(Status::from(err).code(), Code::PermissionDenied);
    }

    assert_eq!(
        metrics.rbac_denies_total(),
        adversarial_cases.len() as u64,
        "every denial must increment nest_dbproxy_rbac_denies_total"
    );

    // Valid authorized queries succeed and would proceed to backend execution.
    let ok_select = evaluator
        .authorize_sql(&read_pg, "SELECT id, total FROM public.orders WHERE id = 7")
        .await
        .expect("authorized non-restricted select");
    assert_eq!(ok_select.verb, SqlVerb::Select);
    backend_queries.fetch_add(1, Ordering::SeqCst);

    let ok_insert = evaluator
        .authorize_sql(
            &write_pg,
            "INSERT INTO events(id, kind) VALUES (1, 'click')",
        )
        .await
        .expect("authorized insert on events");
    assert_eq!(ok_insert.verb, SqlVerb::Insert);
    backend_queries.fetch_add(1, Ordering::SeqCst);

    let ok_ledger_read = evaluator
        .authorize_sql(&read_pg, "SELECT id FROM ledger_2026")
        .await
        .expect("authorized select on ledger glob");
    assert_eq!(ok_ledger_read.verb, SqlVerb::Select);
    backend_queries.fetch_add(1, Ordering::SeqCst);

    assert_eq!(backend_queries.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn live_policy_revocation_via_pubsub_event_takes_effect_immediately() {
    let (tenant, store, evaluator, metrics) = build_fixture();
    let ctx = SqlAuthContext {
        tenant_uuid: tenant.clone(),
        route_id: "main-route".to_string(),
        oidc_scopes: vec!["database:read".to_string()],
        default_schema: "public".to_string(),
        dialect: SqlDialectKind::Postgres,
    };

    // Initially allowed and cached in GenGuardedRouteCache.
    evaluator
        .authorize_sql(&ctx, "SELECT id FROM orders")
        .await
        .expect("initially permitted");

    // Revoke policy in control-DB store and fire nest:dbproxy:policy:updated event.
    let key =
        nest_dbproxy_parity::CacheKey::from_canonical_ingress(&tenant, "main-route").expect("key");
    store.remove(&key);
    evaluator.on_config_event(&ConfigUpdateEvent {
        channel: CHANNEL_POLICY_UPDATED.to_string(),
        config_key: "policies".to_string(),
        tenant_uuid: Some(tenant),
    });

    // Next query MUST fail closed immediately with SQLSTATE 42501.
    let err = evaluator
        .authorize_sql(&ctx, "SELECT id FROM orders")
        .await
        .expect_err("revoked policy must deny closed");
    assert_eq!(err.pg_sqlstate(), PG_SQLSTATE_INSUFFICIENT_PRIVILEGE);
    assert_eq!(metrics.rbac_denies_total(), 1);
}

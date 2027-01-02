//! Wire-compatibility integration tests exercising:
//! 1. All 15 `DynamoDB_20120810` HTTP/JSON operations over a real loopback HTTP
//!    server with constant-time AWS SigV4 verification, exact AWS headers,
//!    status codes, AttributeValue JSON serialization, and error envelopes.
//! 2. All 9 Tonic `nest.dataplane.v1.WideColumnService` RPCs with
//!    `require_api_version_v1` and `nest-gating` (`nest.widecolumn`) checks.
//! 3. `NvmeSstCacheStore` L2 SST cache hits/misses/evictions.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use nest_dataplane_proto::nest::dataplane::v1 as proto;
use nest_dataplane_proto::nest::dataplane::v1::wide_column_service_client::WideColumnServiceClient;
use nest_dataplane_proto::API_VERSION_V1;
use nest_gating::{FlagProvider, Gate, TierProvider};
use nest_widecolumn::{
    build_nest_objects_s3_store, build_signed_dynamodb_headers, start_dynamodb_server, AttrValue,
    DynamoDbCredential, DynamoDbCredentialStore, DynamoDbJsonHandler, NvmeSstCacheStore,
    OccTransactionCoordinator, ShardEngineConfig, WideColumnGrpcService, WideColumnShardEngine,
    DYNAMODB_CONTENT_TYPE,
};
use object_store::memory::InMemory;
use object_store::path::Path as ObjPath;
use object_store::{GetOptions, ObjectStore, ObjectStoreExt};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;
use tonic::Code;

struct ToggleFlagProvider(Arc<AtomicBool>);

impl FlagProvider for ToggleFlagProvider {
    fn flag_enabled(&self, flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
        Ok(flag_key == "nest.widecolumn" && self.0.load(Ordering::SeqCst))
    }
}

struct FreeTierProvider;

impl TierProvider for FreeTierProvider {
    fn tier(&self, _namespace: &str, _tenant: &str) -> anyhow::Result<String> {
        Ok("free".to_string())
    }
}

async fn send_dynamodb_op(
    client: &Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
    addr: SocketAddr,
    op: &str,
    payload: Value,
    ak: &str,
    sk: &str,
    session_token: Option<&str>,
) -> (StatusCode, Value, http::HeaderMap) {
    let body_bytes = payload.to_string().into_bytes();
    let host = addr.to_string();
    let headers = build_signed_dynamodb_headers(
        &host,
        op,
        &body_bytes,
        ak,
        sk,
        session_token,
        "20261224T120000Z",
        "us-east-1",
    )
    .expect("sign dynamodb headers");

    let mut req_builder = Request::builder()
        .method(Method::POST)
        .uri(format!("http://{addr}/"));
    for (k, v) in &headers {
        req_builder = req_builder.header(k, v);
    }
    let req = req_builder
        .body(Full::new(Bytes::from(body_bytes)))
        .expect("build http req");

    let resp = client.request(req).await.expect("http send");
    let status = resp.status();
    let resp_headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    let json_val: Value = serde_json::from_slice(&bytes).expect("parse json response");
    (status, json_val, resp_headers)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dynamodb_20120810_all_15_operations_sigv4_and_error_envelopes() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut cfg = ShardEngineConfig::for_shard(0, "mem", "ddb-compat");
    cfg.nvme_cache_dir = None;
    cfg.flush_interval = Duration::from_millis(2);
    let shard = Arc::new(
        WideColumnShardEngine::open_with_store(cfg, store)
            .await
            .expect("open shard"),
    );
    let coord = Arc::new(OccTransactionCoordinator::new(vec![shard]).expect("coord"));

    let flag_on = Arc::new(AtomicBool::new(true));
    let gate = Arc::new(Gate::new(
        ToggleFlagProvider(Arc::clone(&flag_on)),
        FreeTierProvider,
    ));

    let creds = Arc::new(DynamoDbCredentialStore::new());
    let ak = "AKIADDBCOMPAT01";
    let sk = "super-secret-dynamodb-signing-key";
    let st = "sts-session-token-v1";
    creds.insert(DynamoDbCredential {
        access_key_id: ak.to_string(),
        secret_access_key: sk.to_string(),
        session_token: Some(st.to_string()),
        tenant_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
    });

    let handler = DynamoDbJsonHandler::new(Arc::clone(&coord), creds, gate, "nest");
    let server = start_dynamodb_server(SocketAddr::from(([127, 0, 0, 1], 0)), handler)
        .await
        .expect("start dynamodb server");
    let addr = server.addr();

    let client: Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();

    // 0. Invalid signature is rejected with 400 UnrecognizedClientException!
    let (bad_status, bad_body, _) = send_dynamodb_op(
        &client,
        addr,
        "ListTables",
        json!({}),
        ak,
        "wrong-secret",
        Some(st),
    )
    .await;
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        bad_body["__type"],
        "com.amazonaws.dynamodb.v20120810#UnrecognizedClientException"
    );

    // 1. CreateTable with LSI + GSI
    let (st_code, create_res, hdrs) = send_dynamodb_op(
        &client,
        addr,
        "CreateTable",
        json!({
            "TableName": "invoices",
            "KeySchema": [
                {"AttributeName": "tenant_key", "KeyType": "HASH"},
                {"AttributeName": "invoice_id", "KeyType": "RANGE"}
            ],
            "AttributeDefinitions": [
                {"AttributeName": "tenant_key", "AttributeType": "S"},
                {"AttributeName": "invoice_id", "AttributeType": "S"},
                {"AttributeName": "amount", "AttributeType": "N"},
                {"AttributeName": "state", "AttributeType": "S"}
            ],
            "LocalSecondaryIndexes": [{
                "IndexName": "lsi_amount",
                "KeySchema": [
                    {"AttributeName": "tenant_key", "KeyType": "HASH"},
                    {"AttributeName": "amount", "KeyType": "RANGE"}
                ],
                "Projection": {"ProjectionType": "ALL"}
            }],
            "GlobalSecondaryIndexes": [{
                "IndexName": "gsi_state",
                "KeySchema": [
                    {"AttributeName": "state", "KeyType": "HASH"},
                    {"AttributeName": "amount", "KeyType": "RANGE"}
                ],
                "Projection": {"ProjectionType": "ALL"}
            }]
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(st_code, StatusCode::OK);
    assert_eq!(
        hdrs.get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some(DYNAMODB_CONTENT_TYPE)
    );
    assert!(hdrs.contains_key("x-amzn-requestid"));
    assert_eq!(create_res["TableDescription"]["TableStatus"], "ACTIVE");

    // Duplicate CreateTable -> ResourceInUseException
    let (dup_status, dup_body, _) = send_dynamodb_op(
        &client,
        addr,
        "CreateTable",
        json!({
            "TableName": "invoices",
            "KeySchema": [{"AttributeName": "tenant_key", "KeyType": "HASH"}]
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(dup_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        dup_body["__type"],
        "com.amazonaws.dynamodb.v20120810#ResourceInUseException"
    );

    // 2. DescribeTable
    let (s, desc, _) = send_dynamodb_op(
        &client,
        addr,
        "DescribeTable",
        json!({"TableName": "invoices"}),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(desc["Table"]["TableName"], "invoices");

    // 3. ListTables
    let (s, list, _) =
        send_dynamodb_op(&client, addr, "ListTables", json!({}), ak, sk, Some(st)).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(list["TableNames"], json!(["invoices"]));

    // 4. UpdateTimeToLive
    let (s, ttl_res, _) = send_dynamodb_op(
        &client,
        addr,
        "UpdateTimeToLive",
        json!({
            "TableName": "invoices",
            "TimeToLiveSpecification": {
                "Enabled": true,
                "AttributeName": "ttl_epoch"
            }
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(ttl_res["TimeToLiveSpecification"]["Enabled"], true);

    // 5. PutItem exercising all DynamoDB AttributeValue types (S, N, B, BOOL, NULL, M, L, SS, NS)
    let (s, _, _) = send_dynamodb_op(
        &client,
        addr,
        "PutItem",
        json!({
            "TableName": "invoices",
            "Item": {
                "tenant_key": {"S": "acme"},
                "invoice_id": {"S": "inv-001"},
                "amount": {"N": "125.50"},
                "state": {"S": "OPEN"},
                "raw": {"B": "aGVsbG8="},
                "paid": {"BOOL": false},
                "notes": {"NULL": true},
                "meta": {"M": {"currency": {"S": "USD"}}},
                "lines": {"L": [{"S": "compute"}, {"N": "3"}]},
                "tags": {"SS": ["q4", "priority"]},
                "codes": {"NS": ["10", "20"]}
            },
            "ConditionExpression": "attribute_not_exists(invoice_id)"
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Conditional PutItem fails with exact ConditionalCheckFailedException!
    let (cond_status, cond_body, _) = send_dynamodb_op(
        &client,
        addr,
        "PutItem",
        json!({
            "TableName": "invoices",
            "Item": {
                "tenant_key": {"S": "acme"},
                "invoice_id": {"S": "inv-001"},
                "amount": {"N": "1"},
                "state": {"S": "OPEN"}
            },
            "ConditionExpression": "attribute_not_exists(invoice_id)"
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(cond_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        cond_body["__type"],
        "com.amazonaws.dynamodb.v20120810#ConditionalCheckFailedException"
    );

    // 6. GetItem
    let (s, got, _) = send_dynamodb_op(
        &client,
        addr,
        "GetItem",
        json!({
            "TableName": "invoices",
            "Key": {
                "tenant_key": {"S": "acme"},
                "invoice_id": {"S": "inv-001"}
            }
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(got["Item"]["amount"]["N"], "125.50");
    assert_eq!(got["Item"]["raw"]["B"], "aGVsbG8=");
    assert_eq!(got["Item"]["paid"]["BOOL"], false);
    assert_eq!(got["Item"]["notes"]["NULL"], true);
    assert_eq!(got["Item"]["meta"]["M"]["currency"]["S"], "USD");

    // 7. UpdateItem
    let (s, upd, _) = send_dynamodb_op(
        &client,
        addr,
        "UpdateItem",
        json!({
            "TableName": "invoices",
            "Key": {
                "tenant_key": {"S": "acme"},
                "invoice_id": {"S": "inv-001"}
            },
            "UpdateExpression": "SET amount = amount + :fee, paid = :t",
            "ExpressionAttributeValues": {
                ":fee": {"N": "4.50"},
                ":t": {"BOOL": true}
            },
            "ReturnValues": "ALL_NEW"
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(upd["Attributes"]["amount"]["N"], "130");
    assert_eq!(upd["Attributes"]["paid"]["BOOL"], true);

    // 8. BatchWriteItem
    let (s, _, _) = send_dynamodb_op(
        &client,
        addr,
        "BatchWriteItem",
        json!({
            "RequestItems": {
                "invoices": [
                    {
                        "PutRequest": {
                            "Item": {
                                "tenant_key": {"S": "acme"},
                                "invoice_id": {"S": "inv-002"},
                                "amount": {"N": "450"},
                                "state": {"S": "OPEN"}
                            }
                        }
                    },
                    {
                        "PutRequest": {
                            "Item": {
                                "tenant_key": {"S": "beta"},
                                "invoice_id": {"S": "inv-003"},
                                "amount": {"N": "200"},
                                "state": {"S": "OPEN"}
                            }
                        }
                    }
                ]
            }
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // 9. BatchGetItem
    let (s, bget, _) = send_dynamodb_op(
        &client,
        addr,
        "BatchGetItem",
        json!({
            "RequestItems": {
                "invoices": {
                    "Keys": [
                        {"tenant_key": {"S": "acme"}, "invoice_id": {"S": "inv-001"}},
                        {"tenant_key": {"S": "acme"}, "invoice_id": {"S": "inv-002"}}
                    ]
                }
            }
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        bget["Responses"]["invoices"].as_array().expect("arr").len(),
        2
    );

    // 10. Query with KeyConditionExpression (main table) + GSI query
    let (s, q_res, _) = send_dynamodb_op(
        &client,
        addr,
        "Query",
        json!({
            "TableName": "invoices",
            "KeyConditionExpression": "tenant_key = :tk AND begins_with(invoice_id, :p)",
            "ExpressionAttributeValues": {
                ":tk": {"S": "acme"},
                ":p": {"S": "inv-"}
            }
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(q_res["Count"], 2);

    coord.flush_gsi_projections().await.expect("flush gsi");
    let (s, gsi_res, _) = send_dynamodb_op(
        &client,
        addr,
        "Query",
        json!({
            "TableName": "invoices",
            "IndexName": "gsi_state",
            "KeyConditionExpression": "#s = :open AND amount >= :min",
            "ExpressionAttributeNames": {"#s": "state"},
            "ExpressionAttributeValues": {
                ":open": {"S": "OPEN"},
                ":min": {"N": "150"}
            }
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(gsi_res["Count"], 2);
    assert_eq!(gsi_res["Items"][0]["invoice_id"]["S"], "inv-003"); // 200
    assert_eq!(gsi_res["Items"][1]["invoice_id"]["S"], "inv-002"); // 450

    // 11. Scan with limit + ExclusiveStartKey pagination
    let (s, scan_p1, _) = send_dynamodb_op(
        &client,
        addr,
        "Scan",
        json!({"TableName": "invoices", "Limit": 2}),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(scan_p1["Count"], 2);
    assert!(scan_p1.get("LastEvaluatedKey").is_some());

    let (s, scan_p2, _) = send_dynamodb_op(
        &client,
        addr,
        "Scan",
        json!({
            "TableName": "invoices",
            "Limit": 2,
            "ExclusiveStartKey": scan_p1["LastEvaluatedKey"]
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(scan_p2["Count"], 1);

    // 12. TransactWriteItems + 13. TransactGetItems
    let (s, _, _) = send_dynamodb_op(
        &client,
        addr,
        "TransactWriteItems",
        json!({
            "ClientRequestToken": "tx-tok-1",
            "TransactItems": [
                {
                    "Update": {
                        "TableName": "invoices",
                        "Key": {"tenant_key": {"S": "acme"}, "invoice_id": {"S": "inv-002"}},
                        "UpdateExpression": "SET amount = amount - :d",
                        "ConditionExpression": "amount >= :d",
                        "ExpressionAttributeValues": {":d": {"N": "50"}}
                    }
                },
                {
                    "Update": {
                        "TableName": "invoices",
                        "Key": {"tenant_key": {"S": "beta"}, "invoice_id": {"S": "inv-003"}},
                        "UpdateExpression": "SET amount = amount + :d",
                        "ExpressionAttributeValues": {":d": {"N": "50"}}
                    }
                }
            ]
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    // Idempotent replay with same ClientRequestToken succeeds without double-applying!
    let (s, _, _) = send_dynamodb_op(
        &client,
        addr,
        "TransactWriteItems",
        json!({
            "ClientRequestToken": "tx-tok-1",
            "TransactItems": [{
                "ConditionCheck": {
                    "TableName": "invoices",
                    "Key": {"tenant_key": {"S": "acme"}, "invoice_id": {"S": "inv-002"}},
                    "ConditionExpression": "amount = :never",
                    "ExpressionAttributeValues": {":never": {"N": "999999"}}
                }
            }]
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let (s, tget, _) = send_dynamodb_op(
        &client,
        addr,
        "TransactGetItems",
        json!({
            "TransactItems": [
                {"Get": {"TableName": "invoices", "Key": {"tenant_key": {"S": "acme"}, "invoice_id": {"S": "inv-002"}}}},
                {"Get": {"TableName": "invoices", "Key": {"tenant_key": {"S": "beta"}, "invoice_id": {"S": "inv-003"}}}}
            ]
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(tget["Responses"][0]["Item"]["amount"]["N"], "400");
    assert_eq!(tget["Responses"][1]["Item"]["amount"]["N"], "250");

    // Failed TransactWriteItems returns TransactionCanceledException with CancellationReasons
    let (tx_err_s, tx_err_body, _) = send_dynamodb_op(
        &client,
        addr,
        "TransactWriteItems",
        json!({
            "TransactItems": [{
                "ConditionCheck": {
                    "TableName": "invoices",
                    "Key": {"tenant_key": {"S": "acme"}, "invoice_id": {"S": "inv-002"}},
                    "ConditionExpression": "amount > :too_high",
                    "ExpressionAttributeValues": {":too_high": {"N": "9999"}}
                }
            }]
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(tx_err_s, StatusCode::BAD_REQUEST);
    assert_eq!(
        tx_err_body["__type"],
        "com.amazonaws.dynamodb.v20120810#TransactionCanceledException"
    );
    assert_eq!(
        tx_err_body["CancellationReasons"][0]["Code"],
        "ConditionalCheckFailed"
    );

    // 14. DeleteItem
    let (s, del_res, _) = send_dynamodb_op(
        &client,
        addr,
        "DeleteItem",
        json!({
            "TableName": "invoices",
            "Key": {"tenant_key": {"S": "acme"}, "invoice_id": {"S": "inv-001"}},
            "ReturnValues": "ALL_OLD"
        }),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(del_res["Attributes"]["invoice_id"]["S"], "inv-001");

    // 15. DeleteTable
    let (s, del_tbl, _) = send_dynamodb_op(
        &client,
        addr,
        "DeleteTable",
        json!({"TableName": "invoices"}),
        ak,
        sk,
        Some(st),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(del_tbl["TableDescription"]["TableStatus"], "DELETING");

    // Feature flag OFF denies cleanly with AccessDeniedException!
    flag_on.store(false, Ordering::SeqCst);
    let (gated_s, gated_body, _) =
        send_dynamodb_op(&client, addr, "ListTables", json!({}), ak, sk, Some(st)).await;
    assert_eq!(gated_s, StatusCode::BAD_REQUEST);
    assert_eq!(
        gated_body["__type"],
        "com.amazonaws.dynamodb.v20120810#AccessDeniedException"
    );

    server.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tonic_widecolumn_service_enforces_api_version_gating_and_all_rpcs() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut cfg = ShardEngineConfig::for_shard(0, "mem", "grpc-compat");
    cfg.nvme_cache_dir = None;
    cfg.flush_interval = Duration::from_millis(2);
    let shard = Arc::new(
        WideColumnShardEngine::open_with_store(cfg, store)
            .await
            .expect("open shard"),
    );
    let coord = Arc::new(OccTransactionCoordinator::new(vec![shard]).expect("coord"));
    let tenant = "0193f8a2-7c11-7000-8000-4a91c0ffee77";
    let schema = coord
        .create_table(nest_widecolumn::TableSchema {
            table_pk: 0,
            table_uuid: String::new(),
            table_name: "events".to_string(),
            tenant_uuid: tenant.to_string(),
            pk_attr: "pk".to_string(),
            sk_attr: Some("sk".to_string()),
            attribute_types: std::collections::BTreeMap::from([
                ("pk".to_string(), nest_widecolumn::ScalarType::S),
                ("sk".to_string(), nest_widecolumn::ScalarType::N),
            ]),
            lsis: Vec::new(),
            gsis: Vec::new(),
            ttl: None,
            created_at_unix_ms: 0,
        })
        .expect("create events");

    let flag_on = Arc::new(AtomicBool::new(true));
    let gate = Arc::new(Gate::new(
        ToggleFlagProvider(Arc::clone(&flag_on)),
        FreeTierProvider,
    ));
    let grpc_svc = WideColumnGrpcService::new(Arc::clone(&coord), gate, "nest");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let incoming = TcpListenerStream::new(listener);
    let srv_handle = tokio::spawn(async move {
        let _ = Server::builder()
            .add_service(grpc_svc.into_server())
            .serve_with_incoming(incoming)
            .await;
    });

    let mut client = WideColumnServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("connect tonic");

    let tenant_ctx = proto::TenantContext {
        tenant_uuid: tenant.to_string(),
        team_uuid: String::new(),
        principal_uuid: "0193f8a2-7c11-7000-8000-000000000001".to_string(),
    };

    // Unsupported api_version -> Code::Unimplemented
    let bad_ver = client
        .get_item(proto::GetItemRequest {
            api_version: "v2".to_string(),
            tenant: Some(tenant_ctx.clone()),
            table_uuid: schema.table_uuid.clone(),
            key: HashMap::new(),
            consistent_read: true,
            projection_expression: String::new(),
            expression_attribute_names: HashMap::new(),
        })
        .await
        .expect_err("v2 must fail");
    assert_eq!(bad_ver.code(), Code::Unimplemented);

    // PutItem + GetItem + UpdateItem + Query + Scan + BatchWrite/Get + TransactWrite + DeleteItem
    let mut item_map = HashMap::new();
    item_map.insert("pk".to_string(), AttrValue::S("dev-1".into()).to_proto());
    item_map.insert("sk".to_string(), AttrValue::N("100".into()).to_proto());
    item_map.insert("val".to_string(), AttrValue::N("1".into()).to_proto());

    client
        .put_item(proto::PutItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            table_uuid: schema.table_uuid.clone(),
            item: item_map,
            condition_expression: "attribute_not_exists(pk)".to_string(),
            expression_attribute_names: HashMap::new(),
            expression_attribute_values: HashMap::new(),
        })
        .await
        .expect("put_item");

    let key_map = HashMap::from([
        ("pk".to_string(), AttrValue::S("dev-1".into()).to_proto()),
        ("sk".to_string(), AttrValue::N("100".into()).to_proto()),
    ]);

    let upd = client
        .update_item(proto::UpdateItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            table_uuid: schema.table_uuid.clone(),
            key: key_map.clone(),
            update_expression: "SET val = val + :inc".to_string(),
            condition_expression: String::new(),
            expression_attribute_names: HashMap::new(),
            expression_attribute_values: HashMap::from([(
                ":inc".to_string(),
                AttrValue::N("5".into()).to_proto(),
            )]),
        })
        .await
        .expect("update_item")
        .into_inner();
    assert_eq!(
        AttrValue::from_proto(upd.attributes.get("val").expect("val")).expect("decode"),
        AttrValue::N("6".into())
    );

    let got = client
        .get_item(proto::GetItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            table_uuid: schema.table_uuid.clone(),
            key: key_map.clone(),
            consistent_read: true,
            projection_expression: String::new(),
            expression_attribute_names: HashMap::new(),
        })
        .await
        .expect("get_item")
        .into_inner();
    assert!(got.found);

    // BatchWriteItem + BatchGetItem
    let item2 = HashMap::from([
        ("pk".to_string(), AttrValue::S("dev-1".into()).to_proto()),
        ("sk".to_string(), AttrValue::N("200".into()).to_proto()),
        ("val".to_string(), AttrValue::N("10".into()).to_proto()),
    ]);
    client
        .batch_write_item(proto::BatchWriteItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            request_items: vec![proto::TableWriteBatch {
                table_uuid: schema.table_uuid.clone(),
                writes: vec![proto::WriteRequest {
                    op: Some(proto::write_request::Op::PutItem(proto::AttributeMap {
                        entries: item2,
                    })),
                }],
            }],
        })
        .await
        .expect("batch_write");

    let bget = client
        .batch_get_item(proto::BatchGetItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            request_items: vec![proto::KeysAndAttributes {
                table_uuid: schema.table_uuid.clone(),
                keys: vec![proto::AttributeMap {
                    entries: key_map.clone(),
                }],
                consistent_read: true,
                projection_expression: String::new(),
                expression_attribute_names: HashMap::new(),
            }],
        })
        .await
        .expect("batch_get")
        .into_inner();
    assert_eq!(bget.responses[0].items.len(), 1);

    // Query server-stream
    let mut q_stream = client
        .query(proto::QueryItemsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            table_uuid: schema.table_uuid.clone(),
            index_name: String::new(),
            key_condition_expression: "pk = :p AND sk >= :lo".to_string(),
            filter_expression: String::new(),
            projection_expression: String::new(),
            expression_attribute_names: HashMap::new(),
            expression_attribute_values: HashMap::from([
                (":p".to_string(), AttrValue::S("dev-1".into()).to_proto()),
                (":lo".to_string(), AttrValue::N("100".into()).to_proto()),
            ]),
            scan_index_forward: true,
            consistent_read: true,
            limit: 10,
            exclusive_start_key: Vec::new(),
        })
        .await
        .expect("query")
        .into_inner();
    let page = q_stream.next().await.expect("page").expect("ok page");
    assert_eq!(page.items.len(), 2);

    // Scan server-stream
    let mut s_stream = client
        .scan(proto::ScanItemsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            table_uuid: schema.table_uuid.clone(),
            index_name: String::new(),
            filter_expression: String::new(),
            projection_expression: String::new(),
            expression_attribute_names: HashMap::new(),
            expression_attribute_values: HashMap::new(),
            consistent_read: true,
            limit: 10,
            exclusive_start_key: Vec::new(),
        })
        .await
        .expect("scan")
        .into_inner();
    let spage = s_stream.next().await.expect("spage").expect("ok spage");
    assert_eq!(spage.items.len(), 2);

    // TransactWriteItems
    let tx_resp = client
        .transact_write_items(proto::TransactWriteItemsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            client_request_token: "grpc-tx-1".to_string(),
            items: vec![proto::TransactWriteOp {
                op: Some(proto::transact_write_op::Op::Update(
                    proto::TransactUpdate {
                        table_uuid: schema.table_uuid.clone(),
                        key: key_map.clone(),
                        update_expression: "SET val = val + :one".to_string(),
                        condition_expression: String::new(),
                        expression_attribute_names: HashMap::new(),
                        expression_attribute_values: HashMap::from([(
                            ":one".to_string(),
                            AttrValue::N("1".into()).to_proto(),
                        )]),
                    },
                )),
            }],
        })
        .await
        .expect("transact_write")
        .into_inner();
    assert!(tx_resp.committed);

    // DeleteItem
    let del = client
        .delete_item(proto::DeleteItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            table_uuid: schema.table_uuid.clone(),
            key: key_map.clone(),
            condition_expression: String::new(),
            expression_attribute_names: HashMap::new(),
            expression_attribute_values: HashMap::new(),
        })
        .await
        .expect("delete_item")
        .into_inner();
    assert!(!del.old_attributes.is_empty());

    // Feature flag OFF -> Code::PermissionDenied
    flag_on.store(false, Ordering::SeqCst);
    let denied = client
        .get_item(proto::GetItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx),
            table_uuid: schema.table_uuid,
            key: key_map,
            consistent_read: true,
            projection_expression: String::new(),
            expression_attribute_names: HashMap::new(),
        })
        .await
        .expect_err("flag off must fail");
    assert_eq!(denied.code(), Code::PermissionDenied);

    srv_handle.abort();
}

#[tokio::test]
async fn nvme_l2_sst_cache_caches_compacted_ssts_and_rejects_insecure_http_config() {
    // Reject non-HTTPS endpoint when allow_http=false.
    let mut insecure = ShardEngineConfig::for_shard(0, "b", "p");
    insecure.s3_endpoint = "http://insecure.local:9000".to_string();
    insecure.allow_http = false;
    assert!(build_nest_objects_s3_store(&insecure).is_err());

    let inner: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let dir = TempDir::new().expect("tempdir");
    let cache = NvmeSstCacheStore::new(
        Arc::clone(&inner),
        dir.path().to_path_buf(),
        2 * 1024 * 1024,
    )
    .expect("nvme cache");

    let sst_path = ObjPath::from("shard-00/compacted/0193f8a5.sst");
    let payload = Bytes::from(vec![0xABu8; 4096]);
    cache
        .put(&sst_path, payload.clone().into())
        .await
        .expect("put sst");

    // First full read -> miss, populates L2 NVMe cache.
    let first = cache
        .get(&sst_path)
        .await
        .expect("first get")
        .bytes()
        .await
        .expect("bytes");
    assert_eq!(first, payload);
    assert_eq!(cache.stats(), (0, 1, 4096));

    // Second read (bounded range) -> L2 NVMe hit!
    let ranged = cache
        .get_opts(
            &sst_path,
            GetOptions {
                range: Some(object_store::GetRange::Bounded(10..26)),
                ..Default::default()
            },
        )
        .await
        .expect("ranged get")
        .bytes()
        .await
        .expect("ranged bytes");
    assert_eq!(ranged.len(), 16);
    assert_eq!(cache.stats(), (1, 1, 4096));

    // Manifest paths NEVER get cached in L2 NVMe!
    let man_path = ObjPath::from("shard-00/manifest/00000000000000000001.manifest");
    cache
        .put(&man_path, Bytes::from_static(b"manifest-epoch-1").into())
        .await
        .expect("put manifest");
    let _ = cache
        .get(&man_path)
        .await
        .expect("get manifest")
        .bytes()
        .await
        .expect("bytes");
    assert_eq!(cache.stats(), (1, 1, 4096));
}

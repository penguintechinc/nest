//! Task 29 Step 1 verification: MongoDB `:27017` `OP_MSG` (`0x07dd`) framing +
//! `t_<tenant_uuid_hex>_<db>` prefix + `MONGODB-OIDC` / `SCRAM-SHA-256` auth,
//! Arrow Flight SQL `:32010` adapter, all 9 `pgmq` `QueueService` RPCs, and full
//! `FrontDoorRouter` composition serving all 6 `nest.dataplane.v1` services +
//! `nest.dbproxy.v1.ConfigService` over a real loopback TCP Tonic server.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt as _;
use nest_dataplane_proto::nest::dataplane::v1 as proto;
use nest_dataplane_proto::nest::dataplane::v1::document_service_client::DocumentServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::object_service_client::ObjectServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::query_service_client::QueryServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::queue_service_client::QueueServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::sts_service_client::StsServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::wide_column_service_client::WideColumnServiceClient;
use nest_dataplane_proto::API_VERSION_V1;
use nest_dbproxy_parity::config_bus::dbproxy_v1::config_service_client::ConfigServiceClient;
use nest_dbproxy_parity::config_bus::dbproxy_v1::GetStatusRequest;
use nest_dbproxy_parity::config_bus::{
    ConfigServiceImpl, InMemoryConfigStore, ProxyRuntimeStatus, HEADER_OIDC_SCOPES,
    HEADER_PEER_SPIFFE_ID,
};
use nest_dbproxy_parity::frontdoor::{
    ports, FrontDoorDocumentService, FrontDoorQueryService, FrontDoorRouter, InMemoryPgmqExecutor,
    InMemoryQueryBackend, PgmqQueueService,
};
use nest_dbproxy_parity::protocol::flight_sql::{
    FlightAction, FlightDataFrame, FlightDescriptor, FlightSqlAdapter, FlightSqlExecutor,
};
use nest_dbproxy_parity::protocol::mongo_opmsg::{
    enforce_tenant_db_prefix, MongoAuthMechanism, MongoAuthRequest, MongoOpMsgFrame,
    MongoOpMsgRouter, MONGO_OP_MSG_CODE,
};
use nest_dbproxy_parity::rds_proxy::iam_scram_exchange::{
    compute_scram_sha256_proof, UpstreamSecret,
};
use nest_dbproxy_parity::sts::{sign_oidc_jwt, OidcJwtClaims, StsConfig, StsServiceImpl};
use nest_gating::{FlagProvider, Gate, TierProvider};
use nest_lake_query::iceberg_catalog::{PostgresIcebergCatalog, SqliteCatalogStore};
use nest_objects::s3_http::sigv4_streaming::InMemoryCredentialStore;
use nest_objects::{
    CallerContext, ObjectGrpcService, ObjectPipeline, PlacementTier, S3HttpState, TenantPk,
};
use nest_widecolumn::{
    DynamoDbCredentialStore, DynamoDbJsonHandler, OccTransactionCoordinator, ShardEngineConfig,
    WideColumnGrpcService, WideColumnShardEngine,
};
use object_store::memory::InMemory;
use object_store::ObjectStore;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Code, Request};
use uuid::Uuid;
use zeroize::Zeroizing;

struct AlwaysOnFlags;
impl FlagProvider for AlwaysOnFlags {
    fn flag_enabled(&self, _flag_key: &str, _tenant: &str) -> anyhow::Result<bool> {
        Ok(true)
    }
}

struct EnterpriseTier;
impl TierProvider for EnterpriseTier {
    fn tier(&self, _namespace: &str, _tenant: &str) -> anyhow::Result<String> {
        Ok("enterprise".to_string())
    }
}

struct MockFlightExecutor;

#[async_trait]
impl FlightSqlExecutor for MockFlightExecutor {
    async fn plan_flight(
        &self,
        _descriptor: &FlightDescriptor,
    ) -> nest_dbproxy_parity::Result<(Bytes, i64, i64)> {
        Ok((Bytes::from_static(b"ARROW_SCHEMA_FLIGHT"), 2, 128))
    }

    async fn execute_flight(
        &self,
        descriptor: &FlightDescriptor,
    ) -> nest_dbproxy_parity::Result<Vec<FlightDataFrame>> {
        Ok(vec![
            FlightDataFrame {
                is_schema: true,
                data_body: Bytes::from_static(b"ARROW_SCHEMA_FLIGHT"),
                app_metadata: Bytes::from_static(b"duckdb"),
            },
            FlightDataFrame {
                is_schema: false,
                data_body: Bytes::from(format!("BATCH:{}", descriptor.sql)),
                app_metadata: Bytes::from_static(b"rows=2"),
            },
        ])
    }
}

fn make_sts() -> (StsServiceImpl, Vec<u8>) {
    let oidc_key = b"frontdoor-oidc-secret-key-32bytes".to_vec();
    let sts_key = b"frontdoor-sts-secret-key-32bytes!".to_vec();
    let sts = StsServiceImpl::new(StsConfig::new(
        "https://auth.penguintech.io",
        "nest-dataplane",
        oidc_key.clone(),
        sts_key,
    ));
    (sts, oidc_key)
}

#[tokio::test]
async fn mongo_opmsg_framing_prefix_enforcement_and_oidc_scram_auth() {
    let (sts, oidc_key) = make_sts();
    let scram_secret = UpstreamSecret {
        generation: 1,
        username: "doc_user".to_string(),
        password: Zeroizing::new("mongo-scram-pass-v1".to_string()),
        salt: b"mongo-salt-12345".to_vec(),
        iterations: 4096,
    };
    let router = MongoOpMsgRouter::new(sts, scram_secret.clone());

    // OP_MSG (0x07dd) encode/decode round-trip.
    let encoded = MongoOpMsgFrame::encode(7, 0, 0, b"{find:'orders'}");
    let decoded = MongoOpMsgFrame::decode(&encoded).expect("decode OP_MSG");
    assert_eq!(decoded.header.op_code, MONGO_OP_MSG_CODE);
    assert_eq!(decoded.header.request_id, 7);
    assert_eq!(decoded.body, b"{find:'orders'}");

    // Wrong opcode fails loudly.
    let mut bad_op = encoded.clone();
    bad_op[12..16].copy_from_slice(&2004i32.to_le_bytes());
    assert!(MongoOpMsgFrame::decode(&bad_op).is_err());

    // Prefix enforcement: t_<tenant_uuid_hex>_<db>.
    let tenant_uuid = Uuid::now_v7();
    let tenant_str = tenant_uuid.hyphenated().to_string();
    let valid_db = format!("t_{}_catalog", tenant_uuid.simple());
    assert_eq!(
        enforce_tenant_db_prefix(&tenant_str, &valid_db).expect("valid prefix"),
        "catalog"
    );
    assert!(enforce_tenant_db_prefix(&tenant_str, "other_tenant_catalog").is_err());

    // MONGODB-OIDC auth succeeds for matching tenant + document:read scope.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let jwt = sign_oidc_jwt(
        &OidcJwtClaims {
            sub: Uuid::now_v7().hyphenated().to_string(),
            iss: "https://auth.penguintech.io".to_string(),
            aud: "nest-dataplane".to_string(),
            iat: now,
            exp: now + 600,
            scope: "document:read document:write".to_string(),
            tenant: tenant_str.clone(),
            teams: vec![],
            roles: vec![],
        },
        &oidc_key,
    )
    .expect("jwt");
    let logical = router
        .authorize_request(&MongoAuthRequest {
            tenant_uuid: tenant_str.clone(),
            target_db: valid_db.clone(),
            mechanism: MongoAuthMechanism::MongoDbOidc { jwt },
        })
        .expect("MONGODB-OIDC auth");
    assert_eq!(logical, "catalog");

    // SCRAM-SHA-256 auth succeeds with valid proof and rejects wrong proof.
    let auth_msg = "n=doc_user,r=c1,r=c1s1,s=bW9uZ28=,i=4096,c=biws,r=c1s1";
    let proof = compute_scram_sha256_proof(&scram_secret, auth_msg).expect("proof");
    assert_eq!(
        router
            .authorize_request(&MongoAuthRequest {
                tenant_uuid: tenant_str.clone(),
                target_db: valid_db.clone(),
                mechanism: MongoAuthMechanism::ScramSha256 {
                    auth_message: auth_msg.to_string(),
                    client_proof_b64: proof.client_proof_b64,
                },
            })
            .expect("SCRAM auth"),
        "catalog"
    );
    assert!(router
        .authorize_request(&MongoAuthRequest {
            tenant_uuid: tenant_str,
            target_db: valid_db,
            mechanism: MongoAuthMechanism::ScramSha256 {
                auth_message: auth_msg.to_string(),
                client_proof_b64: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string(),
            },
        })
        .is_err());
}

#[tokio::test]
async fn flight_sql_adapter_plans_streams_and_enforces_tenant_isolation() {
    let adapter = FlightSqlAdapter::new(Arc::new(MockFlightExecutor));
    let tenant = Uuid::now_v7().hyphenated().to_string();
    let other_tenant = Uuid::now_v7().hyphenated().to_string();

    let info = adapter
        .get_flight_info(FlightDescriptor {
            tenant_uuid: tenant.clone(),
            resource_uuid: Uuid::now_v7().hyphenated().to_string(),
            sql: "SELECT count(*) FROM parquet_events".to_string(),
        })
        .await
        .expect("get_flight_info");
    assert_eq!(info.total_records, 2);

    let frames = adapter.do_get(&tenant, &info.ticket).await.expect("do_get");
    assert_eq!(frames.len(), 2);
    assert!(frames[0].is_schema);
    assert!(!frames[1].is_schema);

    // Cross-tenant ticket replay rejected loudly.
    assert!(adapter.do_get(&other_tenant, &info.ticket).await.is_err());

    // Prepared statement DoAction lifecycle.
    let handle = adapter
        .do_action(FlightAction::CreatePreparedStatement {
            tenant_uuid: tenant,
            resource_uuid: "wh-1".to_string(),
            sql: "SELECT $1".to_string(),
        })
        .expect("create prepared");
    let handle_str = String::from_utf8(handle).expect("utf8");
    let closed = adapter
        .do_action(FlightAction::ClosePreparedStatement { handle: handle_str })
        .expect("close prepared");
    assert_eq!(closed, b"closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontdoor_router_composes_all_seven_grpc_services_and_all_9_pgmq_rpcs_over_tcp() {
    let (sts, oidc_key) = make_sts();
    let tenant_uuid = Uuid::now_v7();
    let tenant_str = tenant_uuid.hyphenated().to_string();
    let tenant_ctx = proto::TenantContext {
        tenant_uuid: tenant_str.clone(),
        team_uuid: String::new(),
        principal_uuid: Uuid::now_v7().hyphenated().to_string(),
    };

    // Real nest-objects pipeline + ObjectGrpcService + S3HttpState.
    let obj_pipeline = Arc::new(ObjectPipeline::new_default_in_memory().expect("obj pipeline"));
    let object_service = ObjectGrpcService::new(obj_pipeline.clone());
    let s3_creds = Arc::new(InMemoryCredentialStore::new());
    let s3_http_state = Arc::new(S3HttpState::new_loopback_test(
        obj_pipeline,
        s3_creds,
        CallerContext {
            tenant_pk: TenantPk(1),
            tenant_uuid,
            namespace: "nest".to_string(),
            placement_tier: PlacementTier::Tier1LogicalPqc,
            pool_id: None,
            tenant_short: None,
            external_kms_key_id: None,
        },
    ));

    // Real nest-widecolumn SlateDB engine + WideColumnGrpcService + DynamoDbJsonHandler.
    let obj_store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut wc_cfg = ShardEngineConfig::for_shard(0, "mem", "frontdoor-test");
    wc_cfg.nvme_cache_dir = None;
    let shard = Arc::new(
        WideColumnShardEngine::open_with_store(wc_cfg, obj_store)
            .await
            .expect("open shard"),
    );
    let coord = Arc::new(OccTransactionCoordinator::new(vec![shard]).expect("coord"));
    let gate = Arc::new(Gate::new(AlwaysOnFlags, EnterpriseTier));
    let widecolumn_service = WideColumnGrpcService::new(coord.clone(), gate.clone(), "nest");
    let dynamodb_handler = Arc::new(DynamoDbJsonHandler::new(
        coord,
        Arc::new(DynamoDbCredentialStore::new()),
        gate,
        "nest",
    ));

    // Real nest-lake-query Iceberg REST OpenAPI v1 router.
    let tmp = tempfile::tempdir().expect("tempdir");
    let cat_store = Arc::new(
        SqliteCatalogStore::open(tmp.path().join("iceberg.sqlite")).expect("sqlite catalog"),
    );
    let iceberg_rest_router = PostgresIcebergCatalog::new(cat_store, "https://nest-db-proxy:9000")
        .expect("catalog")
        .into_rest_router();

    // Real pgmq QueueService, QueryService, DocumentService, ConfigService, Mongo, Flight SQL.
    let pgmq_exec = Arc::new(InMemoryPgmqExecutor::new());
    let queue_service = PgmqQueueService::new(pgmq_exec);
    let query_service = FrontDoorQueryService::new(Arc::new(InMemoryQueryBackend::new()));
    let document_service = FrontDoorDocumentService::new();
    let config_service = ConfigServiceImpl::new(
        Arc::new(InMemoryConfigStore::new()),
        Arc::new(ProxyRuntimeStatus::new()),
    );
    let mongo_router = Arc::new(MongoOpMsgRouter::new(
        sts.clone(),
        UpstreamSecret {
            generation: 1,
            username: "doc".to_string(),
            password: Zeroizing::new("secret".to_string()),
            salt: b"salt-1234".to_vec(),
            iterations: 4096,
        },
    ));
    let flight_sql = Arc::new(FlightSqlAdapter::new(Arc::new(MockFlightExecutor)));

    let frontdoor = FrontDoorRouter {
        query_service,
        object_service,
        widecolumn_service,
        document_service,
        queue_service,
        sts_service: sts,
        config_service,
        s3_http_state,
        dynamodb_handler,
        iceberg_rest_router,
        mongo_router,
        flight_sql,
    };

    let surfaces = frontdoor.registered_surfaces();
    assert_eq!(surfaces.len(), 12);
    assert!(surfaces.iter().any(|s| s.port == ports::GRPC));
    assert!(surfaces.iter().any(|s| s.port == ports::S3_HTTP));
    assert!(surfaces.iter().any(|s| s.port == ports::DYNAMODB_HTTP));
    assert!(surfaces
        .iter()
        .any(|s| s.port == ports::ICEBERG_ATHENA_HTTP));
    assert!(surfaces.iter().any(|s| s.port == ports::MONGO));
    assert!(surfaces.iter().any(|s| s.port == ports::FLIGHT_SQL));

    // Serve all 7 Tonic gRPC services on a single real loopback TCP listener.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let incoming = TcpListenerStream::new(listener);
    let server_task = tokio::spawn(async move {
        let _ = frontdoor
            .into_grpc_router()
            .serve_with_incoming(incoming)
            .await;
    });

    let endpoint = format!("http://{addr}");

    // 1. QueueService — exercise ALL 9 pgmq RPCs + api_version guard.
    let mut q_client = QueueServiceClient::connect(endpoint.clone())
        .await
        .expect("connect QueueService");
    let bad_ver = q_client
        .create_queue(proto::CreateQueueRequest {
            api_version: "v99".to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_name: "jobs".to_string(),
            default_visibility_timeout_secs: 30,
            fifo: true,
        })
        .await
        .expect_err("bad api_version");
    assert_eq!(bad_ver.code(), Code::Unimplemented);

    let queue_uuid = q_client
        .create_queue(proto::CreateQueueRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_name: "jobs".to_string(),
            default_visibility_timeout_secs: 30,
            fifo: true,
        })
        .await
        .expect("CreateQueue")
        .into_inner()
        .queue_uuid;

    let msg1_id = q_client
        .send_message(proto::SendMessageRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_uuid: queue_uuid.clone(),
            body: b"job-1".to_vec(),
            delay_secs: 0,
            attributes: HashMap::from([("k".to_string(), "v".to_string())]),
            deduplication_id: "dedup-1".to_string(),
        })
        .await
        .expect("SendMessage")
        .into_inner()
        .message_id;
    // FIFO deduplication returns identical message_id.
    let msg1_dup = q_client
        .send_message(proto::SendMessageRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_uuid: queue_uuid.clone(),
            body: b"job-1".to_vec(),
            delay_secs: 0,
            attributes: HashMap::new(),
            deduplication_id: "dedup-1".to_string(),
        })
        .await
        .expect("SendMessage dup")
        .into_inner()
        .message_id;
    assert_eq!(msg1_id, msg1_dup);

    let batch = q_client
        .send_message_batch(proto::SendMessageBatchRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_uuid: queue_uuid.clone(),
            entries: vec![proto::BatchMessageEntry {
                entry_id: "e1".to_string(),
                body: b"job-2".to_vec(),
                delay_secs: 0,
                attributes: HashMap::new(),
                deduplication_id: "dedup-2".to_string(),
            }],
        })
        .await
        .expect("SendMessageBatch")
        .into_inner();
    assert_eq!(batch.results.len(), 1);
    let msg2_id = batch.results[0].message_id;

    let recv = q_client
        .receive_messages(proto::ReceiveMessagesRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_uuid: queue_uuid.clone(),
            max_messages: 5,
            visibility_timeout_secs: 60,
            wait_time_secs: 0,
        })
        .await
        .expect("ReceiveMessages")
        .into_inner();
    assert_eq!(recv.messages.len(), 2);

    let vt_resp = q_client
        .change_message_visibility(proto::ChangeMessageVisibilityRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_uuid: queue_uuid.clone(),
            message_id: msg1_id,
            visibility_timeout_secs: 120,
        })
        .await
        .expect("ChangeMessageVisibility")
        .into_inner();
    assert!(vt_resp.vt_unix_ms > 0);

    assert!(
        q_client
            .ack_message(proto::AckMessageRequest {
                api_version: API_VERSION_V1.to_string(),
                tenant: Some(tenant_ctx.clone()),
                resource_uuid: "res-1".to_string(),
                queue_uuid: queue_uuid.clone(),
                message_id: msg1_id,
            })
            .await
            .expect("AckMessage")
            .into_inner()
            .acked
    );

    assert!(
        q_client
            .archive_message(proto::ArchiveMessageRequest {
                api_version: API_VERSION_V1.to_string(),
                tenant: Some(tenant_ctx.clone()),
                resource_uuid: "res-1".to_string(),
                queue_uuid: queue_uuid.clone(),
                message_id: msg2_id,
            })
            .await
            .expect("ArchiveMessage")
            .into_inner()
            .archived
    );

    let attrs = q_client
        .get_queue_attributes(proto::GetQueueAttributesRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "res-1".to_string(),
            queue_uuid: queue_uuid.clone(),
        })
        .await
        .expect("GetQueueAttributes")
        .into_inner();
    assert_eq!(attrs.approximate_archived, 1);
    assert!(attrs.fifo);

    assert!(
        q_client
            .delete_queue(proto::DeleteQueueRequest {
                api_version: API_VERSION_V1.to_string(),
                tenant: Some(tenant_ctx.clone()),
                resource_uuid: "res-1".to_string(),
                queue_uuid,
            })
            .await
            .expect("DeleteQueue")
            .into_inner()
            .deleted
    );

    // 2. QueryService unary, stream, and async job lifecycle.
    let mut query_client = QueryServiceClient::connect(endpoint.clone())
        .await
        .expect("QueryService");
    let unary = query_client
        .execute_unary(proto::ExecuteQueryRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "pg-1".to_string(),
            sql: "SELECT 1".to_string(),
            parameters: vec![],
            max_rows: 10,
            timeout_ms: 1000,
            preferred_engine: proto::QueryEngine::Postgres as i32,
        })
        .await
        .expect("ExecuteUnary")
        .into_inner();
    assert_eq!(unary.arrow_ipc_batches.len(), 1);

    let mut stream = query_client
        .execute_stream(proto::ExecuteQueryRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "pg-1".to_string(),
            sql: "SELECT 2".to_string(),
            parameters: vec![],
            max_rows: 10,
            timeout_ms: 1000,
            preferred_engine: proto::QueryEngine::Duckdb as i32,
        })
        .await
        .expect("ExecuteStream")
        .into_inner();
    let mut chunks = 0usize;
    while let Some(item) = stream.next().await {
        item.expect("chunk");
        chunks += 1;
    }
    assert_eq!(chunks, 3);

    let job_id = query_client
        .submit_async_job(proto::SubmitAsyncJobRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "lake-1".to_string(),
            sql: "SELECT 3".to_string(),
            parameters: vec![],
            warehouse_uuid: "wh-1".to_string(),
            output_prefix: "out/".to_string(),
        })
        .await
        .expect("SubmitAsyncJob")
        .into_inner()
        .job_uuid;
    let polled = query_client
        .get_async_job(proto::GetAsyncJobRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            job_uuid: job_id.clone(),
        })
        .await
        .expect("GetAsyncJob")
        .into_inner();
    assert_eq!(polled.state, proto::AsyncJobState::Succeeded as i32);
    let fetched = query_client
        .fetch_async_results(proto::FetchAsyncResultsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            job_uuid: job_id.clone(),
            pagination: None,
        })
        .await
        .expect("FetchAsyncResults")
        .into_inner();
    assert_eq!(fetched.arrow_ipc_batches.len(), 1);
    let cancelled = query_client
        .cancel_async_job(proto::CancelAsyncJobRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            job_uuid: job_id,
        })
        .await
        .expect("CancelAsyncJob")
        .into_inner();
    assert_eq!(cancelled.state, proto::AsyncJobState::Cancelled as i32);

    // 3. DocumentService CRUD + Aggregate.
    let mut doc_client = DocumentServiceClient::connect(endpoint.clone())
        .await
        .expect("DocumentService");
    assert_eq!(
        doc_client
            .insert_documents(proto::InsertDocumentsRequest {
                api_version: API_VERSION_V1.to_string(),
                tenant: Some(tenant_ctx.clone()),
                resource_uuid: "doc-1".to_string(),
                database: "app".to_string(),
                collection: "users".to_string(),
                encoding: proto::DocumentEncoding::Json as i32,
                documents: vec![br#"{"id":1}"#.to_vec()],
                ordered: true,
            })
            .await
            .expect("InsertDocuments")
            .into_inner()
            .inserted_count,
        1
    );
    let mut found = doc_client
        .find_documents(proto::FindDocumentsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "doc-1".to_string(),
            database: "app".to_string(),
            collection: "users".to_string(),
            encoding: proto::DocumentEncoding::Json as i32,
            filter: vec![],
            projection: vec![],
            sort: vec![],
            skip: 0,
            limit: 10,
        })
        .await
        .expect("FindDocuments")
        .into_inner();
    let first_chunk = found.next().await.expect("chunk").expect("ok");
    assert_eq!(first_chunk.documents.len(), 1);
    let _ = doc_client
        .update_documents(proto::UpdateDocumentsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "doc-1".to_string(),
            database: "app".to_string(),
            collection: "users".to_string(),
            encoding: proto::DocumentEncoding::Json as i32,
            filter: vec![],
            update: br#"{"$set":{"ok":true}}"#.to_vec(),
            upsert: false,
            multi: true,
        })
        .await
        .expect("UpdateDocuments");
    let mut agg = doc_client
        .aggregate(proto::AggregateDocumentsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            resource_uuid: "doc-1".to_string(),
            database: "app".to_string(),
            collection: "users".to_string(),
            encoding: proto::DocumentEncoding::Json as i32,
            pipeline_stages: vec![],
        })
        .await
        .expect("Aggregate")
        .into_inner();
    assert!(agg.next().await.expect("agg chunk").is_ok());
    assert_eq!(
        doc_client
            .delete_documents(proto::DeleteDocumentsRequest {
                api_version: API_VERSION_V1.to_string(),
                tenant: Some(tenant_ctx.clone()),
                resource_uuid: "doc-1".to_string(),
                database: "app".to_string(),
                collection: "users".to_string(),
                encoding: proto::DocumentEncoding::Json as i32,
                filter: vec![],
                multi: true,
            })
            .await
            .expect("DeleteDocuments")
            .into_inner()
            .deleted_count,
        1
    );

    // 4. StsService over TCP.
    let mut sts_client = StsServiceClient::connect(endpoint.clone())
        .await
        .expect("StsService");
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs();
    let jwt = sign_oidc_jwt(
        &OidcJwtClaims {
            sub: tenant_ctx.principal_uuid.clone(),
            iss: "https://auth.penguintech.io".to_string(),
            aud: "nest-dataplane".to_string(),
            iat: now,
            exp: now + 600,
            scope: "object:read query:read".to_string(),
            tenant: tenant_str.clone(),
            teams: vec![],
            roles: vec![],
        },
        &oidc_key,
    )
    .expect("jwt");
    let sts_resp = sts_client
        .assume_with_web_identity(proto::AssumeWithWebIdentityRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            web_identity_token: jwt,
            role_session_name: "fd".to_string(),
            ttl_secs: 900,
            resource_scopes: vec!["object:read".to_string()],
        })
        .await
        .expect("StsService")
        .into_inner();
    assert_eq!(sts_resp.assumed_tenant_uuid, tenant_str);

    // 5. ObjectService reachable over the exact same Tonic front door.
    let mut obj_client = ObjectServiceClient::connect(endpoint.clone())
        .await
        .expect("ObjectService");
    let head_err = obj_client
        .head_object(proto::HeadObjectRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx.clone()),
            bucket_uuid: Uuid::now_v7().hyphenated().to_string(),
            key: "nonexistent".to_string(),
            version_id: String::new(),
        })
        .await
        .expect_err("missing key must return NotFound");
    assert_eq!(head_err.code(), Code::NotFound);

    // 6. WideColumnService reachable over the exact same Tonic front door.
    let mut wc_client = WideColumnServiceClient::connect(endpoint.clone())
        .await
        .expect("WideColumnService");
    let wc_err = wc_client
        .get_item(proto::GetItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(tenant_ctx),
            table_uuid: Uuid::now_v7().hyphenated().to_string(),
            key: HashMap::from([(
                "pk".to_string(),
                proto::AttributeValue {
                    kind: Some(proto::attribute_value::Kind::S("pk1".to_string())),
                },
            )]),
            consistent_read: true,
            projection_expression: String::new(),
            expression_attribute_names: HashMap::new(),
        })
        .await
        .expect_err("unregistered table must return NotFound");
    assert_eq!(wc_err.code(), Code::NotFound);

    // 7. nest.dbproxy.v1.ConfigService reachable over the exact same Tonic front door.
    let mut cfg_client = ConfigServiceClient::connect(endpoint)
        .await
        .expect("ConfigService");
    let mut status_req = Request::new(GetStatusRequest {
        api_version: API_VERSION_V1.to_string(),
    });
    status_req.metadata_mut().insert(
        HEADER_PEER_SPIFFE_ID,
        "spiffe://penguintech.io/prod/hub-api".parse().expect("h"),
    );
    status_req
        .metadata_mut()
        .insert(HEADER_OIDC_SCOPES, "dbproxy:admin".parse().expect("h"));
    let cfg_status = cfg_client
        .get_status(status_req)
        .await
        .expect("ConfigService::GetStatus")
        .into_inner();
    assert_eq!(cfg_status.status, "healthy");

    server_task.abort();
}

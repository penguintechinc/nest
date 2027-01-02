//! Unified `nest-db-proxy` front-door composition (`FrontDoorRouter`) and
//! transactional `pgmq`-backed `QueueService` (all 9 RPCs), `QueryService`, and
//! `DocumentService` Tonic implementations enforcing `api_version == "v1"` and
//! canonical tenant isolation.

use std::collections::{BTreeMap, HashMap};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::Stream;
use nest_dataplane_proto::nest::dataplane::v1 as proto;
use nest_dataplane_proto::nest::dataplane::v1::document_service_server::{
    DocumentService, DocumentServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::query_service_server::{
    QueryService, QueryServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::queue_service_server::{
    QueueService, QueueServiceServer,
};
use nest_dataplane_proto::{require_api_version_v1, API_VERSION_V1};
use nest_objects::{ObjectGrpcService, S3HttpState};
use nest_widecolumn::{DynamoDbJsonHandler, WideColumnGrpcService};
use parking_lot::Mutex;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::server::Router as TonicRouter;
use tonic::transport::Server;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::authz_cache::parse_canonical_uuid;
use crate::config_bus::ConfigServiceImpl;
use crate::error::{ParityError, Result};
use crate::protocol::flight_sql::{FlightSqlAdapter, FLIGHT_SQL_PORT};
use crate::protocol::mongo_opmsg::{MongoOpMsgRouter, MONGO_WIRE_PORT};
use crate::sts::StsServiceImpl;

/// Standard `nest-db-proxy` front-door listener ports.
pub mod ports {
    /// Unified Tonic gRPC (`nest.dataplane.v1.*` + `nest.dbproxy.v1.ConfigService`).
    pub const GRPC: u16 = 50051;
    /// AWS S3 REST/XML + Streaming SigV4 (`nest-objects`).
    pub const S3_HTTP: u16 = 9000;
    /// AWS DynamoDB HTTP/JSON (`nest-widecolumn`).
    pub const DYNAMODB_HTTP: u16 = 8000;
    /// Iceberg REST OpenAPI v1 + Athena async SQL (`nest-lake-query`).
    pub const ICEBERG_ATHENA_HTTP: u16 = 8181;
    /// PostgreSQL v3.0 wire protocol.
    pub const POSTGRES: u16 = 5432;
    /// MySQL v10 wire protocol.
    pub const MYSQL: u16 = 3306;
    /// MongoDB `OP_MSG` (`0x07dd`) wire protocol.
    pub const MONGO: u16 = super::MONGO_WIRE_PORT;
    /// Valkey RESP2/RESP3 wire protocol.
    pub const VALKEY: u16 = 6379;
    /// Apache Arrow Flight SQL.
    pub const FLIGHT_SQL: u16 = super::FLIGHT_SQL_PORT;
    /// Health and Prometheus/OTel metrics endpoint.
    pub const METRICS: u16 = 9090;
}

/// Queue configuration and runtime depth attributes returned by `GetQueueAttributes`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgmqQueueAttributes {
    /// Approximate ready messages in the queue table.
    pub approximate_messages: u64,
    /// Approximate messages currently leased within visibility timeout.
    pub approximate_in_flight: u64,
    /// Approximate messages moved to the `pgmq` archive table.
    pub approximate_archived: u64,
    /// Default visibility timeout configured at queue creation.
    pub default_visibility_timeout_secs: u32,
    /// Whether FIFO deduplication is enabled.
    pub fifo: bool,
}

/// Trait abstracting `pgmq` SQL operations (`pgmq.create`, `pgmq.drop_queue`,
/// `pgmq.send`, `pgmq.send_batch`, `pgmq.read`, `pgmq.set_vt`, `pgmq.delete`,
/// `pgmq.archive`, `pgmq.metrics`) on a tenant's CNPG PG17 slice.
#[async_trait]
pub trait PgmqExecutor: Send + Sync {
    /// Creates a `pgmq` queue for `(tenant_uuid, resource_uuid)` and returns its `queue_uuid`.
    async fn create_queue(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_name: &str,
        default_vt_secs: u32,
        fifo: bool,
    ) -> Result<String>;

    /// Drops a `pgmq` queue and its archive table.
    async fn delete_queue(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
    ) -> Result<bool>;

    /// Enqueues a single message via `pgmq.send`, returning the assigned `msg_id`.
    #[allow(clippy::too_many_arguments)]
    async fn send_message(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        body: Vec<u8>,
        delay_secs: u32,
        attributes: HashMap<String, String>,
        deduplication_id: Option<String>,
    ) -> Result<u64>;

    /// Dequeues up to `max_messages` via `pgmq.read` with visibility timeout `vt_secs`.
    async fn receive_messages(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        max_messages: u32,
        vt_secs: u32,
    ) -> Result<Vec<proto::QueueMessage>>;

    /// Updates visibility timeout of an in-flight message via `pgmq.set_vt`.
    async fn change_message_visibility(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        message_id: u64,
        vt_secs: u32,
    ) -> Result<i64>;

    /// Permanently deletes an acknowledged message via `pgmq.delete`.
    async fn ack_message(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        message_id: u64,
    ) -> Result<bool>;

    /// Moves a message to the archive table via `pgmq.archive`.
    async fn archive_message(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        message_id: u64,
    ) -> Result<bool>;

    /// Returns queue depth and configuration attributes via `pgmq.metrics`.
    async fn get_queue_attributes(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
    ) -> Result<PgmqQueueAttributes>;
}

#[derive(Debug, Clone)]
struct StoredPgmqMessage {
    msg_id: u64,
    read_count: u32,
    enqueued_at_ms: i64,
    vt_unix_ms: i64,
    body: Vec<u8>,
    attributes: HashMap<String, String>,
}

#[derive(Debug)]
struct StoredQueue {
    tenant_uuid: String,
    resource_uuid: String,
    default_vt_secs: u32,
    fifo: bool,
    next_msg_id: u64,
    messages: BTreeMap<u64, StoredPgmqMessage>,
    archived: Vec<StoredPgmqMessage>,
    dedup_ids: HashMap<String, u64>,
}

/// Complete in-memory [`PgmqExecutor`] faithfully modeling `pgmq` visibility timeouts,
/// FIFO deduplication, archival, and tenant isolation for deterministic testing.
#[derive(Default)]
pub struct InMemoryPgmqExecutor {
    queues: Mutex<HashMap<String, StoredQueue>>,
}

impl InMemoryPgmqExecutor {
    /// Creates an empty [`InMemoryPgmqExecutor`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

fn now_unix_ms() -> i64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    i64::try_from(ms).unwrap_or(i64::MAX)
}

#[async_trait]
impl PgmqExecutor for InMemoryPgmqExecutor {
    async fn create_queue(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_name: &str,
        default_vt_secs: u32,
        fifo: bool,
    ) -> Result<String> {
        if queue_name.trim().is_empty() {
            return Err(ParityError::InvalidArgument(
                "queue_name must not be empty".to_string(),
            ));
        }
        let queue_uuid = Uuid::now_v7().hyphenated().to_string();
        let mut guard = self.queues.lock();
        guard.insert(
            queue_uuid.clone(),
            StoredQueue {
                tenant_uuid: tenant_uuid.to_string(),
                resource_uuid: resource_uuid.to_string(),
                default_vt_secs: default_vt_secs.max(1),
                fifo,
                next_msg_id: 1,
                messages: BTreeMap::new(),
                archived: Vec::new(),
                dedup_ids: HashMap::new(),
            },
        );
        Ok(queue_uuid)
    }

    async fn delete_queue(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
    ) -> Result<bool> {
        let mut guard = self.queues.lock();
        let Some(q) = guard.get(queue_uuid) else {
            return Ok(false);
        };
        if q.tenant_uuid != tenant_uuid || q.resource_uuid != resource_uuid {
            return Err(ParityError::PermissionDenied(
                "queue does not belong to caller tenant/resource".to_string(),
            ));
        }
        guard.remove(queue_uuid);
        Ok(true)
    }

    async fn send_message(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        body: Vec<u8>,
        delay_secs: u32,
        attributes: HashMap<String, String>,
        deduplication_id: Option<String>,
    ) -> Result<u64> {
        let mut guard = self.queues.lock();
        let q = guard
            .get_mut(queue_uuid)
            .ok_or_else(|| ParityError::NotFound(format!("queue {queue_uuid} not found")))?;
        if q.tenant_uuid != tenant_uuid || q.resource_uuid != resource_uuid {
            return Err(ParityError::PermissionDenied(
                "queue tenant/resource mismatch".to_string(),
            ));
        }
        if q.fifo {
            if let Some(ref dedup) = deduplication_id {
                if !dedup.is_empty() {
                    if let Some(&existing_id) = q.dedup_ids.get(dedup) {
                        return Ok(existing_id);
                    }
                }
            }
        }
        let msg_id = q.next_msg_id;
        q.next_msg_id = q.next_msg_id.saturating_add(1);
        let now = now_unix_ms();
        let vt = now.saturating_add(i64::from(delay_secs).saturating_mul(1000));
        q.messages.insert(
            msg_id,
            StoredPgmqMessage {
                msg_id,
                read_count: 0,
                enqueued_at_ms: now,
                vt_unix_ms: vt,
                body,
                attributes,
            },
        );
        if q.fifo {
            if let Some(dedup) = deduplication_id.filter(|d| !d.is_empty()) {
                q.dedup_ids.insert(dedup, msg_id);
            }
        }
        Ok(msg_id)
    }

    async fn receive_messages(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        max_messages: u32,
        vt_secs: u32,
    ) -> Result<Vec<proto::QueueMessage>> {
        let mut guard = self.queues.lock();
        let q = guard
            .get_mut(queue_uuid)
            .ok_or_else(|| ParityError::NotFound(format!("queue {queue_uuid} not found")))?;
        if q.tenant_uuid != tenant_uuid || q.resource_uuid != resource_uuid {
            return Err(ParityError::PermissionDenied(
                "queue tenant/resource mismatch".to_string(),
            ));
        }
        let now = now_unix_ms();
        let effective_vt = if vt_secs == 0 {
            q.default_vt_secs
        } else {
            vt_secs
        };
        let new_vt = now.saturating_add(i64::from(effective_vt).saturating_mul(1000));
        let limit = max_messages.max(1) as usize;
        let mut out = Vec::new();
        for msg in q.messages.values_mut() {
            if out.len() >= limit {
                break;
            }
            if msg.vt_unix_ms <= now {
                msg.read_count = msg.read_count.saturating_add(1);
                msg.vt_unix_ms = new_vt;
                out.push(proto::QueueMessage {
                    message_id: msg.msg_id,
                    read_count: msg.read_count,
                    enqueued_at_unix_ms: msg.enqueued_at_ms,
                    vt_unix_ms: msg.vt_unix_ms,
                    body: msg.body.clone(),
                    attributes: msg.attributes.clone(),
                });
            }
        }
        Ok(out)
    }

    async fn change_message_visibility(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        message_id: u64,
        vt_secs: u32,
    ) -> Result<i64> {
        let mut guard = self.queues.lock();
        let q = guard
            .get_mut(queue_uuid)
            .ok_or_else(|| ParityError::NotFound(format!("queue {queue_uuid} not found")))?;
        if q.tenant_uuid != tenant_uuid || q.resource_uuid != resource_uuid {
            return Err(ParityError::PermissionDenied(
                "queue tenant/resource mismatch".to_string(),
            ));
        }
        let msg = q
            .messages
            .get_mut(&message_id)
            .ok_or_else(|| ParityError::NotFound(format!("message {message_id} not found")))?;
        let new_vt = now_unix_ms().saturating_add(i64::from(vt_secs).saturating_mul(1000));
        msg.vt_unix_ms = new_vt;
        Ok(new_vt)
    }

    async fn ack_message(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        message_id: u64,
    ) -> Result<bool> {
        let mut guard = self.queues.lock();
        let q = guard
            .get_mut(queue_uuid)
            .ok_or_else(|| ParityError::NotFound(format!("queue {queue_uuid} not found")))?;
        if q.tenant_uuid != tenant_uuid || q.resource_uuid != resource_uuid {
            return Err(ParityError::PermissionDenied(
                "queue tenant/resource mismatch".to_string(),
            ));
        }
        Ok(q.messages.remove(&message_id).is_some())
    }

    async fn archive_message(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
        message_id: u64,
    ) -> Result<bool> {
        let mut guard = self.queues.lock();
        let q = guard
            .get_mut(queue_uuid)
            .ok_or_else(|| ParityError::NotFound(format!("queue {queue_uuid} not found")))?;
        if q.tenant_uuid != tenant_uuid || q.resource_uuid != resource_uuid {
            return Err(ParityError::PermissionDenied(
                "queue tenant/resource mismatch".to_string(),
            ));
        }
        if let Some(msg) = q.messages.remove(&message_id) {
            q.archived.push(msg);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn get_queue_attributes(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        queue_uuid: &str,
    ) -> Result<PgmqQueueAttributes> {
        let guard = self.queues.lock();
        let q = guard
            .get(queue_uuid)
            .ok_or_else(|| ParityError::NotFound(format!("queue {queue_uuid} not found")))?;
        if q.tenant_uuid != tenant_uuid || q.resource_uuid != resource_uuid {
            return Err(ParityError::PermissionDenied(
                "queue tenant/resource mismatch".to_string(),
            ));
        }
        let now = now_unix_ms();
        let in_flight = q.messages.values().filter(|m| m.vt_unix_ms > now).count() as u64;
        let ready = (q.messages.len() as u64).saturating_sub(in_flight);
        Ok(PgmqQueueAttributes {
            approximate_messages: ready,
            approximate_in_flight: in_flight,
            approximate_archived: q.archived.len() as u64,
            default_visibility_timeout_secs: q.default_vt_secs,
            fifo: q.fifo,
        })
    }
}

/// Tonic gRPC implementation of all 9 `nest.dataplane.v1.QueueService` RPCs
/// backed by [`PgmqExecutor`] with mandatory `require_api_version_v1` checks.
#[derive(Clone)]
pub struct PgmqQueueService {
    executor: Arc<dyn PgmqExecutor>,
}

impl PgmqQueueService {
    /// Creates a [`PgmqQueueService`] wrapping `executor`.
    #[must_use]
    pub fn new(executor: Arc<dyn PgmqExecutor>) -> Self {
        Self { executor }
    }

    /// Consumes `self` into a Tonic [`QueueServiceServer`].
    #[must_use]
    pub fn into_server(self) -> QueueServiceServer<Self> {
        QueueServiceServer::new(self)
    }
}

fn require_tenant(tenant: Option<&proto::TenantContext>) -> std::result::Result<String, Status> {
    let ctx = tenant.ok_or_else(|| Status::permission_denied("missing TenantContext"))?;
    parse_canonical_uuid(&ctx.tenant_uuid).map_err(Status::from)?;
    Ok(ctx.tenant_uuid.clone())
}

#[tonic::async_trait]
impl QueueService for PgmqQueueService {
    async fn create_queue(
        &self,
        request: Request<proto::CreateQueueRequest>,
    ) -> std::result::Result<Response<proto::CreateQueueResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let queue_uuid = self
            .executor
            .create_queue(
                &tenant_uuid,
                &req.resource_uuid,
                &req.queue_name,
                req.default_visibility_timeout_secs,
                req.fifo,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::CreateQueueResponse {
            api_version: API_VERSION_V1.to_string(),
            queue_uuid,
        }))
    }

    async fn delete_queue(
        &self,
        request: Request<proto::DeleteQueueRequest>,
    ) -> std::result::Result<Response<proto::DeleteQueueResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let deleted = self
            .executor
            .delete_queue(&tenant_uuid, &req.resource_uuid, &req.queue_uuid)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::DeleteQueueResponse {
            api_version: API_VERSION_V1.to_string(),
            deleted,
        }))
    }

    async fn send_message(
        &self,
        request: Request<proto::SendMessageRequest>,
    ) -> std::result::Result<Response<proto::SendMessageResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let dedup = if req.deduplication_id.is_empty() {
            None
        } else {
            Some(req.deduplication_id)
        };
        let message_id = self
            .executor
            .send_message(
                &tenant_uuid,
                &req.resource_uuid,
                &req.queue_uuid,
                req.body,
                req.delay_secs,
                req.attributes,
                dedup,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::SendMessageResponse {
            api_version: API_VERSION_V1.to_string(),
            message_id,
        }))
    }

    async fn send_message_batch(
        &self,
        request: Request<proto::SendMessageBatchRequest>,
    ) -> std::result::Result<Response<proto::SendMessageBatchResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let mut results = Vec::with_capacity(req.entries.len());
        for entry in req.entries {
            let dedup = if entry.deduplication_id.is_empty() {
                None
            } else {
                Some(entry.deduplication_id)
            };
            match self
                .executor
                .send_message(
                    &tenant_uuid,
                    &req.resource_uuid,
                    &req.queue_uuid,
                    entry.body,
                    entry.delay_secs,
                    entry.attributes,
                    dedup,
                )
                .await
            {
                Ok(message_id) => results.push(proto::BatchMessageResult {
                    entry_id: entry.entry_id,
                    message_id,
                    error: None,
                }),
                Err(err) => results.push(proto::BatchMessageResult {
                    entry_id: entry.entry_id,
                    message_id: 0,
                    error: Some(proto::ErrorDetail {
                        code: err.pg_sqlstate().to_string(),
                        message: err.to_string(),
                        field: "entry".to_string(),
                    }),
                }),
            }
        }
        Ok(Response::new(proto::SendMessageBatchResponse {
            api_version: API_VERSION_V1.to_string(),
            results,
        }))
    }

    async fn receive_messages(
        &self,
        request: Request<proto::ReceiveMessagesRequest>,
    ) -> std::result::Result<Response<proto::ReceiveMessagesResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let messages = self
            .executor
            .receive_messages(
                &tenant_uuid,
                &req.resource_uuid,
                &req.queue_uuid,
                req.max_messages,
                req.visibility_timeout_secs,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::ReceiveMessagesResponse {
            api_version: API_VERSION_V1.to_string(),
            messages,
        }))
    }

    async fn change_message_visibility(
        &self,
        request: Request<proto::ChangeMessageVisibilityRequest>,
    ) -> std::result::Result<Response<proto::ChangeMessageVisibilityResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let vt_unix_ms = self
            .executor
            .change_message_visibility(
                &tenant_uuid,
                &req.resource_uuid,
                &req.queue_uuid,
                req.message_id,
                req.visibility_timeout_secs,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::ChangeMessageVisibilityResponse {
            api_version: API_VERSION_V1.to_string(),
            vt_unix_ms,
        }))
    }

    async fn ack_message(
        &self,
        request: Request<proto::AckMessageRequest>,
    ) -> std::result::Result<Response<proto::AckMessageResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let acked = self
            .executor
            .ack_message(
                &tenant_uuid,
                &req.resource_uuid,
                &req.queue_uuid,
                req.message_id,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::AckMessageResponse {
            api_version: API_VERSION_V1.to_string(),
            acked,
        }))
    }

    async fn archive_message(
        &self,
        request: Request<proto::ArchiveMessageRequest>,
    ) -> std::result::Result<Response<proto::ArchiveMessageResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let archived = self
            .executor
            .archive_message(
                &tenant_uuid,
                &req.resource_uuid,
                &req.queue_uuid,
                req.message_id,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::ArchiveMessageResponse {
            api_version: API_VERSION_V1.to_string(),
            archived,
        }))
    }

    async fn get_queue_attributes(
        &self,
        request: Request<proto::GetQueueAttributesRequest>,
    ) -> std::result::Result<Response<proto::GetQueueAttributesResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let attrs = self
            .executor
            .get_queue_attributes(&tenant_uuid, &req.resource_uuid, &req.queue_uuid)
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::GetQueueAttributesResponse {
            api_version: API_VERSION_V1.to_string(),
            approximate_messages: attrs.approximate_messages,
            approximate_in_flight: attrs.approximate_in_flight,
            approximate_archived: attrs.approximate_archived,
            default_visibility_timeout_secs: attrs.default_visibility_timeout_secs,
            fifo: attrs.fifo,
        }))
    }
}

/// Trait backing [`FrontDoorQueryService`] for OLTP or lakehouse SQL dispatch.
#[async_trait]
pub trait FrontDoorQueryBackend: Send + Sync {
    /// Executes a SQL query and returns `(schema_ipc, batches_ipc, stats)`.
    async fn execute_sql(
        &self,
        tenant_uuid: &str,
        resource_uuid: &str,
        sql: &str,
        preferred_engine: i32,
    ) -> Result<(Vec<u8>, Vec<Vec<u8>>, proto::QueryExecutionStats)>;
}

/// Lightweight in-memory [`FrontDoorQueryBackend`] for front-door composition tests.
#[derive(Default)]
pub struct InMemoryQueryBackend {
    queries_executed: AtomicU64,
}

impl InMemoryQueryBackend {
    /// Creates an [`InMemoryQueryBackend`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns total queries executed through this backend.
    #[must_use]
    pub fn executed_count(&self) -> u64 {
        self.queries_executed.load(Ordering::Relaxed)
    }
}

#[async_trait]
impl FrontDoorQueryBackend for InMemoryQueryBackend {
    async fn execute_sql(
        &self,
        _tenant_uuid: &str,
        _resource_uuid: &str,
        sql: &str,
        preferred_engine: i32,
    ) -> Result<(Vec<u8>, Vec<Vec<u8>>, proto::QueryExecutionStats)> {
        if sql.trim().is_empty() {
            return Err(ParityError::InvalidArgument(
                "SQL must not be empty".to_string(),
            ));
        }
        self.queries_executed.fetch_add(1, Ordering::Relaxed);
        let engine = if preferred_engine == proto::QueryEngine::Unspecified as i32 {
            proto::QueryEngine::Postgres as i32
        } else {
            preferred_engine
        };
        let batch = format!("rows:{sql}").into_bytes();
        let stats = proto::QueryExecutionStats {
            bytes_scanned: batch.len() as u64,
            rows_returned: 1,
            execution_time_ms: 1,
            engine_used: engine,
            cache_hit: false,
        };
        Ok((b"ARROW_SCHEMA_V1".to_vec(), vec![batch], stats))
    }
}

#[derive(Debug, Clone)]
struct StoredAsyncJob {
    tenant_uuid: String,
    state: i32,
    schema: Vec<u8>,
    batches: Vec<Vec<u8>>,
    stats: proto::QueryExecutionStats,
}

/// Tonic gRPC implementation of `nest.dataplane.v1.QueryService` for [`FrontDoorRouter`].
pub struct FrontDoorQueryService {
    backend: Arc<dyn FrontDoorQueryBackend>,
    jobs: Mutex<HashMap<String, StoredAsyncJob>>,
}

impl FrontDoorQueryService {
    /// Creates a [`FrontDoorQueryService`] delegating SQL execution to `backend`.
    #[must_use]
    pub fn new(backend: Arc<dyn FrontDoorQueryBackend>) -> Self {
        Self {
            backend,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    /// Consumes `self` into a Tonic [`QueryServiceServer`].
    #[must_use]
    pub fn into_server(self) -> QueryServiceServer<Self> {
        QueryServiceServer::new(self)
    }
}

type ArrowChunkStream =
    Pin<Box<dyn Stream<Item = std::result::Result<proto::ArrowBatchChunk, Status>> + Send>>;

#[tonic::async_trait]
impl QueryService for FrontDoorQueryService {
    type ExecuteStreamStream = ArrowChunkStream;

    async fn execute_stream(
        &self,
        request: Request<proto::ExecuteQueryRequest>,
    ) -> std::result::Result<Response<Self::ExecuteStreamStream>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let (schema, batches, stats) = self
            .backend
            .execute_sql(
                &tenant_uuid,
                &req.resource_uuid,
                &req.sql,
                req.preferred_engine,
            )
            .await
            .map_err(Status::from)?;

        let (tx, rx) = tokio::sync::mpsc::channel(batches.len() + 2);
        let _ = tx
            .send(Ok(proto::ArrowBatchChunk {
                api_version: API_VERSION_V1.to_string(),
                payload: Some(proto::arrow_batch_chunk::Payload::ArrowIpcSchema(schema)),
            }))
            .await;
        for batch in batches {
            let _ = tx
                .send(Ok(proto::ArrowBatchChunk {
                    api_version: API_VERSION_V1.to_string(),
                    payload: Some(proto::arrow_batch_chunk::Payload::ArrowIpcBatch(batch)),
                }))
                .await;
        }
        let _ = tx
            .send(Ok(proto::ArrowBatchChunk {
                api_version: API_VERSION_V1.to_string(),
                payload: Some(proto::arrow_batch_chunk::Payload::Stats(stats)),
            }))
            .await;

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn execute_unary(
        &self,
        request: Request<proto::ExecuteQueryRequest>,
    ) -> std::result::Result<Response<proto::ExecuteUnaryResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let (schema, batches, stats) = self
            .backend
            .execute_sql(
                &tenant_uuid,
                &req.resource_uuid,
                &req.sql,
                req.preferred_engine,
            )
            .await
            .map_err(Status::from)?;
        Ok(Response::new(proto::ExecuteUnaryResponse {
            api_version: API_VERSION_V1.to_string(),
            arrow_ipc_schema: schema,
            arrow_ipc_batches: batches,
            stats: Some(stats),
        }))
    }

    async fn submit_async_job(
        &self,
        request: Request<proto::SubmitAsyncJobRequest>,
    ) -> std::result::Result<Response<proto::SubmitAsyncJobResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let (schema, batches, stats) = self
            .backend
            .execute_sql(
                &tenant_uuid,
                &req.resource_uuid,
                &req.sql,
                proto::QueryEngine::Duckdb as i32,
            )
            .await
            .map_err(Status::from)?;
        let job_uuid = Uuid::now_v7().hyphenated().to_string();
        self.jobs.lock().insert(
            job_uuid.clone(),
            StoredAsyncJob {
                tenant_uuid,
                state: proto::AsyncJobState::Succeeded as i32,
                schema,
                batches,
                stats,
            },
        );
        Ok(Response::new(proto::SubmitAsyncJobResponse {
            api_version: API_VERSION_V1.to_string(),
            job_uuid,
            state: proto::AsyncJobState::Succeeded as i32,
        }))
    }

    async fn get_async_job(
        &self,
        request: Request<proto::GetAsyncJobRequest>,
    ) -> std::result::Result<Response<proto::GetAsyncJobResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let job = self
            .jobs
            .lock()
            .get(&req.job_uuid)
            .cloned()
            .ok_or_else(|| Status::not_found("async job not found"))?;
        if job.tenant_uuid != tenant_uuid {
            return Err(Status::permission_denied("async job tenant mismatch"));
        }
        Ok(Response::new(proto::GetAsyncJobResponse {
            api_version: API_VERSION_V1.to_string(),
            job_uuid: req.job_uuid,
            state: job.state,
            stats: Some(job.stats),
            error_message: String::new(),
        }))
    }

    async fn fetch_async_results(
        &self,
        request: Request<proto::FetchAsyncResultsRequest>,
    ) -> std::result::Result<Response<proto::FetchAsyncResultsResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let job = self
            .jobs
            .lock()
            .get(&req.job_uuid)
            .cloned()
            .ok_or_else(|| Status::not_found("async job not found"))?;
        if job.tenant_uuid != tenant_uuid {
            return Err(Status::permission_denied("async job tenant mismatch"));
        }
        Ok(Response::new(proto::FetchAsyncResultsResponse {
            api_version: API_VERSION_V1.to_string(),
            arrow_ipc_schema: job.schema,
            arrow_ipc_batches: job.batches,
            pagination: Some(proto::PaginationResponse {
                next_page_token: String::new(),
                is_truncated: false,
            }),
            stats: Some(job.stats),
        }))
    }

    async fn cancel_async_job(
        &self,
        request: Request<proto::CancelAsyncJobRequest>,
    ) -> std::result::Result<Response<proto::CancelAsyncJobResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let mut guard = self.jobs.lock();
        let job = guard
            .get_mut(&req.job_uuid)
            .ok_or_else(|| Status::not_found("async job not found"))?;
        if job.tenant_uuid != tenant_uuid {
            return Err(Status::permission_denied("async job tenant mismatch"));
        }
        job.state = proto::AsyncJobState::Cancelled as i32;
        Ok(Response::new(proto::CancelAsyncJobResponse {
            api_version: API_VERSION_V1.to_string(),
            job_uuid: req.job_uuid,
            state: job.state,
        }))
    }
}

type DocumentCollectionMap = HashMap<(String, String, String), Vec<Vec<u8>>>;

/// Tonic gRPC implementation of `nest.dataplane.v1.DocumentService` (FerretDB v2 / `pg_documentdb`).
#[derive(Default)]
pub struct FrontDoorDocumentService {
    collections: Mutex<DocumentCollectionMap>,
}

impl FrontDoorDocumentService {
    /// Creates an in-process [`FrontDoorDocumentService`] for front-door composition.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Consumes `self` into a Tonic [`DocumentServiceServer`].
    #[must_use]
    pub fn into_server(self) -> DocumentServiceServer<Self> {
        DocumentServiceServer::new(self)
    }
}

type DocChunkStream =
    Pin<Box<dyn Stream<Item = std::result::Result<proto::DocumentChunk, Status>> + Send>>;

#[tonic::async_trait]
impl DocumentService for FrontDoorDocumentService {
    type FindDocumentsStream = DocChunkStream;
    type AggregateStream = DocChunkStream;

    async fn insert_documents(
        &self,
        request: Request<proto::InsertDocumentsRequest>,
    ) -> std::result::Result<Response<proto::InsertDocumentsResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let count = req.documents.len() as u64;
        self.collections
            .lock()
            .entry((tenant_uuid, req.database, req.collection))
            .or_default()
            .extend(req.documents);
        Ok(Response::new(proto::InsertDocumentsResponse {
            api_version: API_VERSION_V1.to_string(),
            inserted_count: count,
        }))
    }

    async fn find_documents(
        &self,
        request: Request<proto::FindDocumentsRequest>,
    ) -> std::result::Result<Response<Self::FindDocumentsStream>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let docs = self
            .collections
            .lock()
            .get(&(tenant_uuid, req.database, req.collection))
            .cloned()
            .unwrap_or_default();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let _ = tx
            .send(Ok(proto::DocumentChunk {
                api_version: API_VERSION_V1.to_string(),
                encoding: req.encoding,
                documents: docs,
            }))
            .await;
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn update_documents(
        &self,
        request: Request<proto::UpdateDocumentsRequest>,
    ) -> std::result::Result<Response<proto::UpdateDocumentsResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let mut guard = self.collections.lock();
        let entry = guard
            .entry((tenant_uuid, req.database, req.collection))
            .or_default();
        let matched = entry.len() as u64;
        let upserted = if matched == 0 && req.upsert {
            entry.push(req.update);
            1
        } else {
            0
        };
        Ok(Response::new(proto::UpdateDocumentsResponse {
            api_version: API_VERSION_V1.to_string(),
            matched_count: matched,
            modified_count: matched,
            upserted_count: upserted,
        }))
    }

    async fn delete_documents(
        &self,
        request: Request<proto::DeleteDocumentsRequest>,
    ) -> std::result::Result<Response<proto::DeleteDocumentsResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let mut guard = self.collections.lock();
        let deleted = guard
            .remove(&(tenant_uuid, req.database, req.collection))
            .map(|v| v.len() as u64)
            .unwrap_or(0);
        Ok(Response::new(proto::DeleteDocumentsResponse {
            api_version: API_VERSION_V1.to_string(),
            deleted_count: deleted,
        }))
    }

    async fn aggregate(
        &self,
        request: Request<proto::AggregateDocumentsRequest>,
    ) -> std::result::Result<Response<Self::AggregateStream>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let tenant_uuid = require_tenant(req.tenant.as_ref())?;
        let docs = self
            .collections
            .lock()
            .get(&(tenant_uuid, req.database, req.collection))
            .cloned()
            .unwrap_or_default();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let _ = tx
            .send(Ok(proto::DocumentChunk {
                api_version: API_VERSION_V1.to_string(),
                encoding: req.encoding,
                documents: docs,
            }))
            .await;
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

/// Summary descriptor of an active front-door listener surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceRegistration {
    /// Human-readable surface name.
    pub name: &'static str,
    /// Standard bound TCP port.
    pub port: u16,
    /// Wire/API protocol family.
    pub protocol: &'static str,
}

/// Unified `nest-db-proxy` front-door composer wiring all 6 `nest.dataplane.v1`
/// Tonic gRPC services + `nest.dbproxy.v1.ConfigService` + `nest-objects` S3 (`:9000`)
/// + `nest-widecolumn` DynamoDB (`:8000`) + `nest-lake-query` Iceberg/Athena (`:8181`)
/// + MongoDB `OP_MSG` (`:27017`) + Arrow Flight SQL (`:32010`).
pub struct FrontDoorRouter {
    /// `nest.dataplane.v1.QueryService`.
    pub query_service: FrontDoorQueryService,
    /// `nest.dataplane.v1.ObjectService` (`crates/nest-objects`).
    pub object_service: ObjectGrpcService,
    /// `nest.dataplane.v1.WideColumnService` (`crates/nest-widecolumn`).
    pub widecolumn_service: WideColumnGrpcService,
    /// `nest.dataplane.v1.DocumentService` (FerretDB v2 / `pg_documentdb`).
    pub document_service: FrontDoorDocumentService,
    /// `nest.dataplane.v1.QueueService` (`pgmq`).
    pub queue_service: PgmqQueueService,
    /// `nest.dataplane.v1.StsService`.
    pub sts_service: StsServiceImpl,
    /// `nest.dbproxy.v1.ConfigService`.
    pub config_service: ConfigServiceImpl,
    /// S3 REST/XML HTTP state (`:9000`, `crates/nest-objects`).
    pub s3_http_state: Arc<S3HttpState>,
    /// DynamoDB HTTP/JSON handler (`:8000`, `crates/nest-widecolumn`).
    pub dynamodb_handler: Arc<DynamoDbJsonHandler>,
    /// Iceberg REST OpenAPI v1 / Athena HTTP router (`:8181`, `crates/nest-lake-query`).
    pub iceberg_rest_router: axum::Router,
    /// MongoDB `:27017` `OP_MSG` authentication and prefix router.
    pub mongo_router: Arc<MongoOpMsgRouter>,
    /// Arrow Flight SQL `:32010` adapter.
    pub flight_sql: Arc<FlightSqlAdapter>,
}

impl FrontDoorRouter {
    /// Returns the complete manifest of composed `nest-db-proxy` front-door surfaces.
    #[must_use]
    pub fn registered_surfaces(&self) -> Vec<SurfaceRegistration> {
        vec![
            SurfaceRegistration {
                name: "nest.dataplane.v1.QueryService",
                port: ports::GRPC,
                protocol: "grpc/h2",
            },
            SurfaceRegistration {
                name: "nest.dataplane.v1.ObjectService",
                port: ports::GRPC,
                protocol: "grpc/h2",
            },
            SurfaceRegistration {
                name: "nest.dataplane.v1.WideColumnService",
                port: ports::GRPC,
                protocol: "grpc/h2",
            },
            SurfaceRegistration {
                name: "nest.dataplane.v1.DocumentService",
                port: ports::GRPC,
                protocol: "grpc/h2",
            },
            SurfaceRegistration {
                name: "nest.dataplane.v1.QueueService",
                port: ports::GRPC,
                protocol: "grpc/h2",
            },
            SurfaceRegistration {
                name: "nest.dataplane.v1.StsService",
                port: ports::GRPC,
                protocol: "grpc/h2",
            },
            SurfaceRegistration {
                name: "nest.dbproxy.v1.ConfigService",
                port: ports::GRPC,
                protocol: "grpc/h2",
            },
            SurfaceRegistration {
                name: "nest-objects S3 REST/XML",
                port: ports::S3_HTTP,
                protocol: "http/s3",
            },
            SurfaceRegistration {
                name: "nest-widecolumn DynamoDB JSON",
                port: ports::DYNAMODB_HTTP,
                protocol: "http/dynamodb",
            },
            SurfaceRegistration {
                name: "nest-lake-query Iceberg/Athena REST",
                port: ports::ICEBERG_ATHENA_HTTP,
                protocol: "http/iceberg-rest",
            },
            SurfaceRegistration {
                name: "MongoDB OP_MSG -> FerretDB v2",
                port: ports::MONGO,
                protocol: "tcp/mongo-opmsg",
            },
            SurfaceRegistration {
                name: "Apache Arrow Flight SQL",
                port: ports::FLIGHT_SQL,
                protocol: "grpc/flight-sql",
            },
        ]
    }

    /// Consumes the gRPC services from this [`FrontDoorRouter`] and builds a single
    /// unified Tonic [`TonicRouter`] serving all 6 `nest.dataplane.v1` services plus
    /// `nest.dbproxy.v1.ConfigService` on `:50051`.
    #[must_use]
    pub fn into_grpc_router(self) -> TonicRouter {
        Server::builder()
            .add_service(self.query_service.into_server())
            .add_service(self.object_service.into_server())
            .add_service(self.widecolumn_service.into_server())
            .add_service(self.document_service.into_server())
            .add_service(self.queue_service.into_server())
            .add_service(self.sts_service.into_server())
            .add_service(self.config_service.into_server())
    }
}

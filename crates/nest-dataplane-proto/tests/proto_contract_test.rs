#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use hyper_util::rt::TokioIo;
use nest_dataplane_proto::nest::dataplane::v1::document_service_client::DocumentServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::document_service_server::{
    DocumentService, DocumentServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::erasure_target_service_client::ErasureTargetServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::erasure_target_service_server::{
    ErasureTargetService, ErasureTargetServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::object_service_client::ObjectServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::object_service_server::{
    ObjectService, ObjectServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::query_service_client::QueryServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::query_service_server::{
    QueryService, QueryServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::queue_service_client::QueueServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::queue_service_server::{
    QueueService, QueueServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::sts_service_client::StsServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::sts_service_server::{StsService, StsServiceServer};
use nest_dataplane_proto::nest::dataplane::v1::wide_column_service_client::WideColumnServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::wide_column_service_server::{
    WideColumnService, WideColumnServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::{
    arrow_batch_chunk, attribute_value, get_object_chunk, put_object_chunk,
    AbortMultipartUploadRequest, AbortMultipartUploadResponse, AckMessageRequest,
    AckMessageResponse, AggregateDocumentsRequest, ArchiveMessageRequest, ArchiveMessageResponse,
    ArrowBatchChunk, AssumeRoleResponse, AssumeWithSpiffeSvidRequest, AssumeWithWebIdentityRequest,
    AsyncJobState, AttributeValue, BatchGetItemRequest, BatchGetItemResponse,
    BatchWriteItemRequest, BatchWriteItemResponse, ByteRange, CancelAsyncJobRequest,
    CancelAsyncJobResponse, ChangeMessageVisibilityRequest, ChangeMessageVisibilityResponse,
    CompleteMultipartUploadRequest, CompleteMultipartUploadResponse, CreateMultipartUploadRequest,
    CreateMultipartUploadResponse, CreateQueueRequest, CreateQueueResponse,
    CryptoShredTenantRequest, CryptoShredTenantResponse, DeleteDocumentsRequest,
    DeleteDocumentsResponse, DeleteItemRequest, DeleteItemResponse, DeleteObjectRequest,
    DeleteObjectResponse, DeleteQueueRequest, DeleteQueueResponse, DocumentChunk, DocumentEncoding,
    EraseSubjectRequest, EraseSubjectResponse, ErasureEngineKind, ExecuteQueryRequest,
    ExecuteUnaryResponse, FetchAsyncResultsRequest, FetchAsyncResultsResponse,
    FindDocumentsRequest, GetAsyncJobRequest, GetAsyncJobResponse, GetItemRequest, GetItemResponse,
    GetObjectChunk, GetObjectRequest, GetQueueAttributesRequest, GetQueueAttributesResponse,
    HeadObjectRequest, HeadObjectResponse, InsertDocumentsRequest, InsertDocumentsResponse,
    ListObjectsV2Request, ListObjectsV2Response, ObjectLockMode, ObjectMetadata, PutItemRequest,
    PutItemResponse, PutObjectChunk, PutObjectMetadata, PutObjectResponse, QueryEngine,
    QueryExecutionStats, QueryItemsRequest, ReceiveMessagesRequest, ReceiveMessagesResponse,
    RestoreArchiveObjectRequest, RestoreArchiveObjectResponse, ScanItemsRequest,
    SendMessageBatchRequest, SendMessageBatchResponse, SendMessageRequest, SendMessageResponse,
    StorageClass, SubmitAsyncJobRequest, SubmitAsyncJobResponse, TemporaryCredentials,
    TenantContext, TransactWriteItemsRequest, TransactWriteItemsResponse, UpdateDocumentsRequest,
    UpdateDocumentsResponse, UpdateItemRequest, UpdateItemResponse, UploadPartChunk,
    UploadPartResponse, WideColumnItemPage,
};
use nest_dataplane_proto::{
    require_api_version_v1, API_VERSION_V1, FILE_DESCRIPTOR_SET, MAX_OBJECT_CHUNK_BYTES,
    MAX_STS_TTL_SECS, MAX_TRANSACT_WRITE_ITEMS,
};
use prost::Message;
use tokio::io::DuplexStream;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::Stream;
use tonic::transport::{Channel, Endpoint, Server};
use tonic::{Code, Request, Response, Status, Streaming};
use tower::service_fn;

type BoxStream<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send + 'static>>;

#[derive(Default)]
struct MockDataplane;

#[tonic::async_trait]
impl QueryService for MockDataplane {
    type ExecuteStreamStream = BoxStream<ArrowBatchChunk>;

    async fn execute_stream(
        &self,
        request: Request<ExecuteQueryRequest>,
    ) -> Result<Response<Self::ExecuteStreamStream>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(ArrowBatchChunk {
                    api_version: API_VERSION_V1.to_string(),
                    payload: Some(arrow_batch_chunk::Payload::ArrowIpcSchema(
                        b"ARROW_SCHEMA".to_vec(),
                    )),
                }))
                .await;
            let _ = tx
                .send(Ok(ArrowBatchChunk {
                    api_version: API_VERSION_V1.to_string(),
                    payload: Some(arrow_batch_chunk::Payload::ArrowIpcBatch(
                        b"ARROW_BATCH_1".to_vec(),
                    )),
                }))
                .await;
            let _ = tx
                .send(Ok(ArrowBatchChunk {
                    api_version: API_VERSION_V1.to_string(),
                    payload: Some(arrow_batch_chunk::Payload::Stats(QueryExecutionStats {
                        bytes_scanned: 4096,
                        rows_returned: 1,
                        execution_time_ms: 12,
                        engine_used: QueryEngine::Duckdb as i32,
                        cache_hit: false,
                    })),
                }))
                .await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn execute_unary(
        &self,
        request: Request<ExecuteQueryRequest>,
    ) -> Result<Response<ExecuteUnaryResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        Ok(Response::new(ExecuteUnaryResponse {
            api_version: API_VERSION_V1.to_string(),
            arrow_ipc_schema: b"SCHEMA".to_vec(),
            arrow_ipc_batches: vec![b"BATCH".to_vec()],
            stats: Some(QueryExecutionStats {
                bytes_scanned: 1024,
                rows_returned: 1,
                execution_time_ms: 3,
                engine_used: QueryEngine::Postgres as i32,
                cache_hit: true,
            }),
        }))
    }

    async fn submit_async_job(
        &self,
        request: Request<SubmitAsyncJobRequest>,
    ) -> Result<Response<SubmitAsyncJobResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        Ok(Response::new(SubmitAsyncJobResponse {
            api_version: API_VERSION_V1.to_string(),
            job_uuid: "0193f8a2-7c11-7000-8000-000000000001".to_string(),
            state: AsyncJobState::Queued as i32,
        }))
    }

    async fn get_async_job(
        &self,
        request: Request<GetAsyncJobRequest>,
    ) -> Result<Response<GetAsyncJobResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        Ok(Response::new(GetAsyncJobResponse {
            api_version: API_VERSION_V1.to_string(),
            job_uuid: req.job_uuid,
            state: AsyncJobState::Succeeded as i32,
            stats: Some(QueryExecutionStats {
                bytes_scanned: 2048,
                rows_returned: 10,
                execution_time_ms: 5,
                engine_used: QueryEngine::Trino as i32,
                cache_hit: false,
            }),
            error_message: String::new(),
        }))
    }

    async fn fetch_async_results(
        &self,
        request: Request<FetchAsyncResultsRequest>,
    ) -> Result<Response<FetchAsyncResultsResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        Ok(Response::new(FetchAsyncResultsResponse {
            api_version: API_VERSION_V1.to_string(),
            arrow_ipc_schema: b"SCHEMA".to_vec(),
            arrow_ipc_batches: vec![],
            pagination: None,
            stats: None,
        }))
    }

    async fn cancel_async_job(
        &self,
        request: Request<CancelAsyncJobRequest>,
    ) -> Result<Response<CancelAsyncJobResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        Ok(Response::new(CancelAsyncJobResponse {
            api_version: API_VERSION_V1.to_string(),
            job_uuid: req.job_uuid,
            state: AsyncJobState::Cancelled as i32,
        }))
    }
}

#[tonic::async_trait]
impl ObjectService for MockDataplane {
    type GetObjectStream = BoxStream<GetObjectChunk>;

    async fn put_object(
        &self,
        request: Request<Streaming<PutObjectChunk>>,
    ) -> Result<Response<PutObjectResponse>, Status> {
        let mut stream = request.into_inner();
        let mut bytes_written = 0_u64;
        let mut storage_class = StorageClass::Standard as i32;
        while let Some(chunk) = stream.message().await? {
            require_api_version_v1(&chunk.api_version)?;
            match chunk.frame {
                Some(put_object_chunk::Frame::Metadata(meta)) => {
                    require_api_version_v1(&meta.api_version)?;
                    storage_class = meta.storage_class;
                }
                Some(put_object_chunk::Frame::Payload(bytes)) => {
                    if bytes.len() > MAX_OBJECT_CHUNK_BYTES {
                        return Err(Status::invalid_argument("chunk exceeds 1 MiB"));
                    }
                    bytes_written += bytes.len() as u64;
                }
                None => return Err(Status::invalid_argument("empty PutObjectChunk frame")),
            }
        }
        Ok(Response::new(PutObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            etag: "\"etag-v1\"".to_string(),
            version_id: "ver-1".to_string(),
            bytes_written,
            storage_class,
        }))
    }

    async fn get_object(
        &self,
        request: Request<GetObjectRequest>,
    ) -> Result<Response<Self::GetObjectStream>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let (tx, rx) = mpsc::channel(2);
        tokio::spawn(async move {
            let _ = tx
                .send(Ok(GetObjectChunk {
                    api_version: API_VERSION_V1.to_string(),
                    frame: Some(get_object_chunk::Frame::Metadata(ObjectMetadata {
                        etag: "\"etag-v1\"".to_string(),
                        content_type: "application/octet-stream".to_string(),
                        content_length: 5,
                        last_modified_unix_ms: 1_700_000_000_000,
                        storage_class: StorageClass::Standard as i32,
                        object_lock_mode: ObjectLockMode::Governance as i32,
                        retain_until_unix_ms: 0,
                        legal_hold: false,
                        user_metadata: HashMap::new(),
                        archive_restored: false,
                        restore_expiry_unix_ms: 0,
                    })),
                }))
                .await;
            let _ = tx
                .send(Ok(GetObjectChunk {
                    api_version: API_VERSION_V1.to_string(),
                    frame: Some(get_object_chunk::Frame::Payload(b"hello".to_vec())),
                }))
                .await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn head_object(
        &self,
        request: Request<HeadObjectRequest>,
    ) -> Result<Response<HeadObjectResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(HeadObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            metadata: Some(ObjectMetadata::default()),
        }))
    }

    async fn delete_object(
        &self,
        request: Request<DeleteObjectRequest>,
    ) -> Result<Response<DeleteObjectResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(DeleteObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            deleted: true,
            delete_marker_version_id: String::new(),
        }))
    }

    async fn list_objects_v2(
        &self,
        request: Request<ListObjectsV2Request>,
    ) -> Result<Response<ListObjectsV2Response>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(ListObjectsV2Response {
            api_version: API_VERSION_V1.to_string(),
            objects: vec![],
            common_prefixes: vec![],
            pagination: None,
        }))
    }

    async fn create_multipart_upload(
        &self,
        request: Request<CreateMultipartUploadRequest>,
    ) -> Result<Response<CreateMultipartUploadResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(CreateMultipartUploadResponse {
            api_version: API_VERSION_V1.to_string(),
            upload_id: "upload-1".to_string(),
        }))
    }

    async fn upload_part(
        &self,
        request: Request<Streaming<UploadPartChunk>>,
    ) -> Result<Response<UploadPartResponse>, Status> {
        let mut stream = request.into_inner();
        if let Some(chunk) = stream.message().await? {
            require_api_version_v1(&chunk.api_version)?;
        }
        Ok(Response::new(UploadPartResponse {
            api_version: API_VERSION_V1.to_string(),
            part_number: 1,
            etag: "\"part-1\"".to_string(),
        }))
    }

    async fn complete_multipart_upload(
        &self,
        request: Request<CompleteMultipartUploadRequest>,
    ) -> Result<Response<CompleteMultipartUploadResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(CompleteMultipartUploadResponse {
            api_version: API_VERSION_V1.to_string(),
            etag: "\"mpu-etag\"".to_string(),
            version_id: "ver-2".to_string(),
            total_bytes: 5,
        }))
    }

    async fn abort_multipart_upload(
        &self,
        request: Request<AbortMultipartUploadRequest>,
    ) -> Result<Response<AbortMultipartUploadResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(AbortMultipartUploadResponse {
            api_version: API_VERSION_V1.to_string(),
            aborted: true,
        }))
    }

    async fn restore_archive_object(
        &self,
        request: Request<RestoreArchiveObjectRequest>,
    ) -> Result<Response<RestoreArchiveObjectResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(RestoreArchiveObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            restore_accepted: true,
            already_restored: false,
        }))
    }
}

#[tonic::async_trait]
impl WideColumnService for MockDataplane {
    type QueryStream = BoxStream<WideColumnItemPage>;
    type ScanStream = BoxStream<WideColumnItemPage>;

    async fn get_item(
        &self,
        request: Request<GetItemRequest>,
    ) -> Result<Response<GetItemResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(GetItemResponse {
            api_version: API_VERSION_V1.to_string(),
            found: true,
            item: HashMap::new(),
        }))
    }

    async fn put_item(
        &self,
        request: Request<PutItemRequest>,
    ) -> Result<Response<PutItemResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(PutItemResponse {
            api_version: API_VERSION_V1.to_string(),
            old_attributes: HashMap::new(),
        }))
    }

    async fn update_item(
        &self,
        request: Request<UpdateItemRequest>,
    ) -> Result<Response<UpdateItemResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(UpdateItemResponse {
            api_version: API_VERSION_V1.to_string(),
            attributes: HashMap::new(),
        }))
    }

    async fn delete_item(
        &self,
        request: Request<DeleteItemRequest>,
    ) -> Result<Response<DeleteItemResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(DeleteItemResponse {
            api_version: API_VERSION_V1.to_string(),
            old_attributes: HashMap::new(),
        }))
    }

    async fn query(
        &self,
        request: Request<QueryItemsRequest>,
    ) -> Result<Response<Self::QueryStream>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        let (tx, rx) = mpsc::channel(1);
        let _ = tx
            .send(Ok(WideColumnItemPage {
                api_version: API_VERSION_V1.to_string(),
                items: vec![],
                last_evaluated_key: vec![],
            }))
            .await;
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn scan(
        &self,
        request: Request<ScanItemsRequest>,
    ) -> Result<Response<Self::ScanStream>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        let (tx, rx) = mpsc::channel(1);
        let _ = tx
            .send(Ok(WideColumnItemPage {
                api_version: API_VERSION_V1.to_string(),
                items: vec![],
                last_evaluated_key: vec![],
            }))
            .await;
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn batch_get_item(
        &self,
        request: Request<BatchGetItemRequest>,
    ) -> Result<Response<BatchGetItemResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(BatchGetItemResponse {
            api_version: API_VERSION_V1.to_string(),
            responses: vec![],
        }))
    }

    async fn batch_write_item(
        &self,
        request: Request<BatchWriteItemRequest>,
    ) -> Result<Response<BatchWriteItemResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(BatchWriteItemResponse {
            api_version: API_VERSION_V1.to_string(),
            unprocessed_items: vec![],
        }))
    }

    async fn transact_write_items(
        &self,
        request: Request<TransactWriteItemsRequest>,
    ) -> Result<Response<TransactWriteItemsResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        if req.items.len() > MAX_TRANSACT_WRITE_ITEMS {
            return Err(Status::invalid_argument("transact batch exceeds 100 items"));
        }
        Ok(Response::new(TransactWriteItemsResponse {
            api_version: API_VERSION_V1.to_string(),
            committed: true,
        }))
    }
}

#[tonic::async_trait]
impl DocumentService for MockDataplane {
    type FindDocumentsStream = BoxStream<DocumentChunk>;
    type AggregateStream = BoxStream<DocumentChunk>;

    async fn insert_documents(
        &self,
        request: Request<InsertDocumentsRequest>,
    ) -> Result<Response<InsertDocumentsResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        Ok(Response::new(InsertDocumentsResponse {
            api_version: API_VERSION_V1.to_string(),
            inserted_count: req.documents.len() as u64,
        }))
    }

    async fn find_documents(
        &self,
        request: Request<FindDocumentsRequest>,
    ) -> Result<Response<Self::FindDocumentsStream>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let (tx, rx) = mpsc::channel(1);
        let _ = tx
            .send(Ok(DocumentChunk {
                api_version: API_VERSION_V1.to_string(),
                encoding: DocumentEncoding::Json as i32,
                documents: vec![br#"{"ok":true}"#.to_vec()],
            }))
            .await;
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn update_documents(
        &self,
        request: Request<UpdateDocumentsRequest>,
    ) -> Result<Response<UpdateDocumentsResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(UpdateDocumentsResponse {
            api_version: API_VERSION_V1.to_string(),
            matched_count: 1,
            modified_count: 1,
            upserted_count: 0,
        }))
    }

    async fn delete_documents(
        &self,
        request: Request<DeleteDocumentsRequest>,
    ) -> Result<Response<DeleteDocumentsResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(DeleteDocumentsResponse {
            api_version: API_VERSION_V1.to_string(),
            deleted_count: 1,
        }))
    }

    async fn aggregate(
        &self,
        request: Request<AggregateDocumentsRequest>,
    ) -> Result<Response<Self::AggregateStream>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        let (tx, rx) = mpsc::channel(1);
        let _ = tx
            .send(Ok(DocumentChunk {
                api_version: API_VERSION_V1.to_string(),
                encoding: DocumentEncoding::Bson as i32,
                documents: vec![],
            }))
            .await;
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

#[tonic::async_trait]
impl QueueService for MockDataplane {
    async fn create_queue(
        &self,
        request: Request<CreateQueueRequest>,
    ) -> Result<Response<CreateQueueResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(CreateQueueResponse {
            api_version: API_VERSION_V1.to_string(),
            queue_uuid: "0193f8a2-7c11-7000-8000-000000000010".to_string(),
        }))
    }

    async fn delete_queue(
        &self,
        request: Request<DeleteQueueRequest>,
    ) -> Result<Response<DeleteQueueResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(DeleteQueueResponse {
            api_version: API_VERSION_V1.to_string(),
            deleted: true,
        }))
    }

    async fn send_message(
        &self,
        request: Request<SendMessageRequest>,
    ) -> Result<Response<SendMessageResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(SendMessageResponse {
            api_version: API_VERSION_V1.to_string(),
            message_id: 42,
        }))
    }

    async fn send_message_batch(
        &self,
        request: Request<SendMessageBatchRequest>,
    ) -> Result<Response<SendMessageBatchResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(SendMessageBatchResponse {
            api_version: API_VERSION_V1.to_string(),
            results: vec![],
        }))
    }

    async fn receive_messages(
        &self,
        request: Request<ReceiveMessagesRequest>,
    ) -> Result<Response<ReceiveMessagesResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(ReceiveMessagesResponse {
            api_version: API_VERSION_V1.to_string(),
            messages: vec![],
        }))
    }

    async fn change_message_visibility(
        &self,
        request: Request<ChangeMessageVisibilityRequest>,
    ) -> Result<Response<ChangeMessageVisibilityResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(ChangeMessageVisibilityResponse {
            api_version: API_VERSION_V1.to_string(),
            vt_unix_ms: 1_700_000_060_000,
        }))
    }

    async fn ack_message(
        &self,
        request: Request<AckMessageRequest>,
    ) -> Result<Response<AckMessageResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(AckMessageResponse {
            api_version: API_VERSION_V1.to_string(),
            acked: true,
        }))
    }

    async fn archive_message(
        &self,
        request: Request<ArchiveMessageRequest>,
    ) -> Result<Response<ArchiveMessageResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(ArchiveMessageResponse {
            api_version: API_VERSION_V1.to_string(),
            archived: true,
        }))
    }

    async fn get_queue_attributes(
        &self,
        request: Request<GetQueueAttributesRequest>,
    ) -> Result<Response<GetQueueAttributesResponse>, Status> {
        require_api_version_v1(&request.into_inner().api_version)?;
        Ok(Response::new(GetQueueAttributesResponse {
            api_version: API_VERSION_V1.to_string(),
            approximate_messages: 0,
            approximate_in_flight: 0,
            approximate_archived: 0,
            default_visibility_timeout_secs: 30,
            fifo: false,
        }))
    }
}

#[tonic::async_trait]
impl StsService for MockDataplane {
    async fn assume_with_web_identity(
        &self,
        request: Request<AssumeWithWebIdentityRequest>,
    ) -> Result<Response<AssumeRoleResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        if req.ttl_secs > MAX_STS_TTL_SECS {
            return Err(Status::invalid_argument("ttl_secs exceeds 3600"));
        }
        Ok(Response::new(AssumeRoleResponse {
            api_version: API_VERSION_V1.to_string(),
            credentials: Some(TemporaryCredentials {
                access_key_id: "NSTSACCESSKEY1".to_string(),
                secret_access_key: "nsts-secret".to_string(),
                session_token: "nsts-token".to_string(),
                expires_at_unix_ms: 1_700_003_600_000,
            }),
            assumed_tenant_uuid: req.tenant.map(|t| t.tenant_uuid).unwrap_or_default(),
        }))
    }

    async fn assume_with_spiffe_svid(
        &self,
        request: Request<AssumeWithSpiffeSvidRequest>,
    ) -> Result<Response<AssumeRoleResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        if req.ttl_secs > MAX_STS_TTL_SECS {
            return Err(Status::invalid_argument("ttl_secs exceeds 3600"));
        }
        Ok(Response::new(AssumeRoleResponse {
            api_version: API_VERSION_V1.to_string(),
            credentials: Some(TemporaryCredentials {
                access_key_id: "NSTSACCESSKEY2".to_string(),
                secret_access_key: "nsts-secret-2".to_string(),
                session_token: "nsts-token-2".to_string(),
                expires_at_unix_ms: 1_700_003_600_000,
            }),
            assumed_tenant_uuid: req.tenant.map(|t| t.tenant_uuid).unwrap_or_default(),
        }))
    }
}

#[tonic::async_trait]
impl ErasureTargetService for MockDataplane {
    async fn erase_subject(
        &self,
        request: Request<EraseSubjectRequest>,
    ) -> Result<Response<EraseSubjectResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        if req.tenant_uuid.is_empty() || req.subject_uuid.is_empty() {
            return Err(Status::invalid_argument(
                "tenant_uuid and subject_uuid are required",
            ));
        }
        Ok(Response::new(EraseSubjectResponse {
            api_version: API_VERSION_V1.to_string(),
            deleted_count: 3,
            compacted: true,
            cache_invalidated: true,
            errors: vec![],
        }))
    }

    async fn crypto_shred_tenant(
        &self,
        request: Request<CryptoShredTenantRequest>,
    ) -> Result<Response<CryptoShredTenantResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        if req.tenant_uuid.is_empty() {
            return Err(Status::invalid_argument("tenant_uuid is required"));
        }
        Ok(Response::new(CryptoShredTenantResponse {
            api_version: API_VERSION_V1.to_string(),
            key_destroyed: true,
            deleted_count: 1,
            compacted: true,
            cache_invalidated: true,
            errors: vec![],
        }))
    }
}

async fn start_duplex_server() -> Result<Channel, Box<dyn std::error::Error>> {
    let (client_io, server_io) = tokio::io::duplex(65_536);
    tokio::spawn(async move {
        let _ = Server::builder()
            .add_service(QueryServiceServer::new(MockDataplane))
            .add_service(ObjectServiceServer::new(MockDataplane))
            .add_service(WideColumnServiceServer::new(MockDataplane))
            .add_service(DocumentServiceServer::new(MockDataplane))
            .add_service(QueueServiceServer::new(MockDataplane))
            .add_service(StsServiceServer::new(MockDataplane))
            .add_service(ErasureTargetServiceServer::new(MockDataplane))
            .serve_with_incoming(tokio_stream::iter(vec![Ok::<_, std::io::Error>(server_io)]))
            .await;
    });

    let shared_client: Arc<Mutex<Option<DuplexStream>>> = Arc::new(Mutex::new(Some(client_io)));
    let channel = Endpoint::try_from("http://[::]:50051")?
        .connect_with_connector(service_fn(move |_: tonic::transport::Uri| {
            let slot = shared_client.clone();
            async move {
                let stream = slot
                    .lock()
                    .map_err(|_| std::io::Error::other("lock poisoned"))?
                    .take()
                    .ok_or_else(|| std::io::Error::other("duplex stream already taken"))?;
                Ok::<_, std::io::Error>(TokioIo::new(stream))
            }
        }))
        .await?;
    Ok(channel)
}

fn sample_tenant() -> TenantContext {
    TenantContext {
        tenant_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee01".to_string(),
        team_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee02".to_string(),
        principal_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee03".to_string(),
    }
}

#[test]
fn descriptor_completeness_covers_all_seven_services_and_request_api_version() {
    let fds = prost_types::FileDescriptorSet::decode(FILE_DESCRIPTOR_SET)
        .expect("file descriptor set must decode");

    let mut methods_by_service: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut messages_by_fqn: HashMap<String, &prost_types::DescriptorProto> = HashMap::new();
    let mut rpc_input_fqns: BTreeSet<String> = BTreeSet::new();

    for file in &fds.file {
        let pkg = file.package.as_deref().unwrap_or("");
        assert_eq!(pkg, "nest.dataplane.v1");
        for msg in &file.message_type {
            if let Some(name) = msg.name.as_deref() {
                messages_by_fqn.insert(format!(".{pkg}.{name}"), msg);
            }
        }
        for svc in &file.service {
            let methods: BTreeSet<String> = svc
                .method
                .iter()
                .filter_map(|m| {
                    if let Some(input_ty) = m.input_type.as_deref() {
                        rpc_input_fqns.insert(input_ty.to_string());
                    }
                    m.name.clone()
                })
                .collect();
            methods_by_service.insert(svc.name.clone().unwrap_or_default(), methods);
        }
    }

    // Also validate initial client-stream metadata frames carry string api_version = 1.
    rpc_input_fqns.insert(".nest.dataplane.v1.PutObjectMetadata".to_string());
    rpc_input_fqns.insert(".nest.dataplane.v1.UploadPartMetadata".to_string());

    assert!(
        rpc_input_fqns.len() >= 30,
        "expected >= 30 distinct RPC input types (denominator check)"
    );
    for fqn in &rpc_input_fqns {
        let msg = messages_by_fqn
            .get(fqn)
            .unwrap_or_else(|| panic!("missing RPC input descriptor {fqn}"));
        let field_1 = msg.field.iter().find(|f| f.number == Some(1));
        assert_eq!(
            field_1.and_then(|f| f.name.as_deref()),
            Some("api_version"),
            "RPC input message {fqn} must declare string api_version = 1"
        );
        assert_eq!(
            field_1.and_then(|f| f.r#type),
            Some(prost_types::field_descriptor_proto::Type::String as i32),
            "RPC input message {fqn}.api_version must be proto string"
        );
    }

    let expected_services = [
        (
            "QueryService",
            &[
                "ExecuteStream",
                "ExecuteUnary",
                "SubmitAsyncJob",
                "GetAsyncJob",
                "FetchAsyncResults",
                "CancelAsyncJob",
            ][..],
        ),
        (
            "ObjectService",
            &[
                "PutObject",
                "GetObject",
                "HeadObject",
                "DeleteObject",
                "ListObjectsV2",
                "CreateMultipartUpload",
                "UploadPart",
                "CompleteMultipartUpload",
                "AbortMultipartUpload",
                "RestoreArchiveObject",
            ][..],
        ),
        (
            "WideColumnService",
            &[
                "GetItem",
                "PutItem",
                "UpdateItem",
                "DeleteItem",
                "Query",
                "Scan",
                "BatchGetItem",
                "BatchWriteItem",
                "TransactWriteItems",
            ][..],
        ),
        (
            "DocumentService",
            &[
                "InsertDocuments",
                "FindDocuments",
                "UpdateDocuments",
                "DeleteDocuments",
                "Aggregate",
            ][..],
        ),
        (
            "QueueService",
            &[
                "CreateQueue",
                "DeleteQueue",
                "SendMessage",
                "SendMessageBatch",
                "ReceiveMessages",
                "ChangeMessageVisibility",
                "AckMessage",
                "ArchiveMessage",
                "GetQueueAttributes",
            ][..],
        ),
        (
            "StsService",
            &["AssumeWithWebIdentity", "AssumeWithSpiffeSvid"][..],
        ),
        (
            "ErasureTargetService",
            &["EraseSubject", "CryptoShredTenant"][..],
        ),
    ];

    for (svc_name, expected_methods) in expected_services {
        let actual = methods_by_service
            .get(svc_name)
            .unwrap_or_else(|| panic!("missing service {svc_name}"));
        for method in expected_methods {
            assert!(
                actual.contains(*method),
                "service {svc_name} missing method {method}"
            );
        }
    }
}

#[tokio::test]
async fn duplex_rpc_exercises_all_seven_services_and_rejects_bad_api_version(
) -> Result<(), Box<dyn std::error::Error>> {
    let channel = start_duplex_server().await?;

    // 1. QueryService: streaming + version rejection
    let mut query_client = QueryServiceClient::new(channel.clone());
    for bad_ver in ["", "v2"] {
        let err = query_client
            .execute_unary(ExecuteQueryRequest {
                api_version: bad_ver.to_string(),
                tenant: Some(sample_tenant()),
                resource_uuid: "res-1".to_string(),
                sql: "SELECT 1".to_string(),
                ..Default::default()
            })
            .await
            .expect_err("non-v1 api_version must be rejected");
        assert_eq!(err.code(), Code::Unimplemented);
    }

    let mut q_stream = query_client
        .execute_stream(ExecuteQueryRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            resource_uuid: "res-1".to_string(),
            sql: "SELECT 1".to_string(),
            ..Default::default()
        })
        .await?
        .into_inner();
    let mut saw_stats = false;
    while let Some(chunk) = q_stream.message().await? {
        if let Some(arrow_batch_chunk::Payload::Stats(stats)) = chunk.payload {
            assert_eq!(stats.bytes_scanned, 4096);
            saw_stats = true;
        }
    }
    assert!(saw_stats);

    // 2. ObjectService: client-stream PutObject + server-stream ByteRange GetObject
    let mut object_client = ObjectServiceClient::new(channel.clone());
    let put_chunks = vec![
        PutObjectChunk {
            api_version: API_VERSION_V1.to_string(),
            frame: Some(put_object_chunk::Frame::Metadata(PutObjectMetadata {
                api_version: API_VERSION_V1.to_string(),
                tenant: Some(sample_tenant()),
                bucket_uuid: "bucket-1".to_string(),
                key: "logs/2026.parquet".to_string(),
                storage_class: StorageClass::Archive as i32,
                if_none_match_star: true,
                object_lock_mode: ObjectLockMode::Compliance as i32,
                ..Default::default()
            })),
        },
        PutObjectChunk {
            api_version: API_VERSION_V1.to_string(),
            frame: Some(put_object_chunk::Frame::Payload(b"hello".to_vec())),
        },
    ];
    let put_resp = object_client
        .put_object(tokio_stream::iter(put_chunks))
        .await?
        .into_inner();
    assert_eq!(put_resp.bytes_written, 5);
    assert_eq!(put_resp.storage_class, StorageClass::Archive as i32);

    let mut get_stream = object_client
        .get_object(GetObjectRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            bucket_uuid: "bucket-1".to_string(),
            key: "logs/2026.parquet".to_string(),
            range: Some(ByteRange {
                start: 0,
                end: Some(4),
            }),
            ..Default::default()
        })
        .await?
        .into_inner();
    assert!(get_stream.message().await?.is_some());

    // 3. WideColumnService: TransactWriteItems + Query stream
    let mut wc_client = WideColumnServiceClient::new(channel.clone());
    let mut pk = HashMap::new();
    pk.insert(
        "pk".to_string(),
        AttributeValue {
            kind: Some(attribute_value::Kind::S("tenant#1".to_string())),
        },
    );
    let get_item = wc_client
        .get_item(GetItemRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            table_uuid: "table-1".to_string(),
            key: pk,
            consistent_read: true,
            ..Default::default()
        })
        .await?
        .into_inner();
    assert!(get_item.found);
    let tx_resp = wc_client
        .transact_write_items(TransactWriteItemsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            client_request_token: "tok-1".to_string(),
            items: vec![],
        })
        .await?
        .into_inner();
    assert!(tx_resp.committed);

    // 4. DocumentService: FindDocuments stream
    let mut doc_client = DocumentServiceClient::new(channel.clone());
    let mut doc_stream = doc_client
        .find_documents(FindDocumentsRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            resource_uuid: "doc-1".to_string(),
            database: "app".to_string(),
            collection: "events".to_string(),
            encoding: DocumentEncoding::Json as i32,
            filter: b"{}".to_vec(),
            ..Default::default()
        })
        .await?
        .into_inner();
    assert!(doc_stream.message().await?.is_some());

    // 5. QueueService: SendMessage + AckMessage
    let mut queue_client = QueueServiceClient::new(channel.clone());
    let send_resp = queue_client
        .send_message(SendMessageRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            resource_uuid: "q-res-1".to_string(),
            queue_uuid: "q-1".to_string(),
            body: br#"{"job":"index"}"#.to_vec(),
            ..Default::default()
        })
        .await?
        .into_inner();
    assert_eq!(send_resp.message_id, 42);
    let ack_resp = queue_client
        .ack_message(AckMessageRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            resource_uuid: "q-res-1".to_string(),
            queue_uuid: "q-1".to_string(),
            message_id: 42,
        })
        .await?
        .into_inner();
    assert!(ack_resp.acked);

    // 6. StsService: AssumeWithSpiffeSvid + AssumeWithWebIdentity
    let mut sts_client = StsServiceClient::new(channel.clone());
    let sts_resp = sts_client
        .assume_with_spiffe_svid(AssumeWithSpiffeSvidRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant: Some(sample_tenant()),
            spiffe_id: "spiffe://penguintech.io/alpha/nest-lake-query".to_string(),
            ttl_secs: 900,
            resource_scopes: vec!["object:read".to_string()],
        })
        .await?
        .into_inner();
    let creds = sts_resp.credentials.ok_or("missing TemporaryCredentials")?;
    assert!(!creds.access_key_id.is_empty());
    assert!(creds.expires_at_unix_ms > 0);

    // 7. ErasureTargetService: EraseSubject + CryptoShredTenant + bad api_version rejection
    let mut erasure_client = ErasureTargetServiceClient::new(channel);
    let bad_erase = erasure_client
        .erase_subject(EraseSubjectRequest {
            api_version: "v2".to_string(),
            tenant_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee01".to_string(),
            subject_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
            engine_kind: ErasureEngineKind::WideColumn as i32,
            tenant: Some(sample_tenant()),
        })
        .await
        .expect_err("non-v1 api_version must be rejected");
    assert_eq!(bad_erase.code(), Code::Unimplemented);

    let erase_resp = erasure_client
        .erase_subject(EraseSubjectRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee01".to_string(),
            subject_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee99".to_string(),
            engine_kind: ErasureEngineKind::WideColumn as i32,
            tenant: Some(sample_tenant()),
        })
        .await?
        .into_inner();
    assert_eq!(erase_resp.deleted_count, 3);
    assert!(erase_resp.compacted);
    assert!(erase_resp.cache_invalidated);
    assert!(erase_resp.errors.is_empty());

    let shred_resp = erasure_client
        .crypto_shred_tenant(CryptoShredTenantRequest {
            api_version: API_VERSION_V1.to_string(),
            tenant_uuid: "0193f8a2-7c11-7000-8000-4a91c0ffee01".to_string(),
            engine_kind: ErasureEngineKind::WideColumn as i32,
            tenant: Some(sample_tenant()),
        })
        .await?
        .into_inner();
    assert!(shred_resp.key_destroyed);
    assert!(shred_resp.compacted);
    assert!(shred_resp.cache_invalidated);

    Ok(())
}

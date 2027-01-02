//! Tonic gRPC implementation of `nest.dataplane.v1.ObjectService` delegating
//! directly to [`ObjectPipeline`] with `require_api_version_v1` enforcement on every RPC.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use nest_dataplane_proto::nest::dataplane::v1::object_service_server::{
    ObjectService, ObjectServiceServer,
};
use nest_dataplane_proto::nest::dataplane::v1::{
    get_object_chunk, put_object_chunk, upload_part_chunk, AbortMultipartUploadRequest,
    AbortMultipartUploadResponse, CompleteMultipartUploadRequest, CompleteMultipartUploadResponse,
    CreateMultipartUploadRequest, CreateMultipartUploadResponse, DeleteObjectRequest,
    DeleteObjectResponse, GetObjectChunk, GetObjectRequest, HeadObjectRequest, HeadObjectResponse,
    ListObjectsV2Request, ListObjectsV2Response, ObjectMetadata, ObjectSummary, PaginationResponse,
    PutObjectChunk, PutObjectResponse, RestoreArchiveObjectRequest, RestoreArchiveObjectResponse,
    StorageClass, TenantContext, UploadPartChunk, UploadPartResponse,
};
use nest_dataplane_proto::{require_api_version_v1, API_VERSION_V1, MAX_OBJECT_CHUNK_BYTES};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;

use crate::archive::WormRetention;
use crate::error::ObjectError;
use crate::pipeline::{
    retention_mode_from_proto, retention_mode_to_proto, CallerContext, ObjectHeadInfo,
    ObjectPipeline, PutObjectInput,
};
use crate::pqc::stream_aead::PLAINTEXT_CHUNK_SIZE;
use crate::qos::TenantPk;
use crate::s3_http::conditional::ConditionalPreconditions;

/// Tonic `nest.dataplane.v1.ObjectService` server implementation.
#[derive(Clone)]
pub struct ObjectGrpcService {
    pipeline: Arc<ObjectPipeline>,
}

impl ObjectGrpcService {
    /// Wraps an [`ObjectPipeline`] in a Tonic gRPC service implementation.
    #[must_use]
    pub fn new(pipeline: Arc<ObjectPipeline>) -> Self {
        Self { pipeline }
    }

    /// Consumes `self` into a Tonic [`ObjectServiceServer`] ready for router registration.
    #[must_use]
    pub fn into_server(self) -> ObjectServiceServer<Self> {
        ObjectServiceServer::new(self)
    }
}

#[tonic::async_trait]
impl ObjectService for ObjectGrpcService {
    async fn put_object(
        &self,
        request: Request<Streaming<PutObjectChunk>>,
    ) -> std::result::Result<Response<PutObjectResponse>, Status> {
        let mut inbound = request.into_inner();
        let first = inbound
            .next()
            .await
            .ok_or_else(|| Status::invalid_argument("PutObject stream closed before metadata"))??;
        require_api_version_v1(&first.api_version)?;

        let meta = match first.frame {
            Some(put_object_chunk::Frame::Metadata(m)) => m,
            _ => {
                return Err(Status::invalid_argument(
                    "first PutObjectChunk frame must carry metadata",
                ));
            }
        };
        require_api_version_v1(&meta.api_version)?;

        let caller = caller_from_proto(meta.tenant.as_ref())?;
        let bucket_uuid = parse_uuid(&meta.bucket_uuid, "bucket_uuid")?;
        let storage_class =
            StorageClass::try_from(meta.storage_class).unwrap_or(StorageClass::Standard);
        let retention = WormRetention {
            mode: retention_mode_from_proto(meta.object_lock_mode),
            retain_until_unix_ms: meta.retain_until_unix_ms,
            legal_hold: meta.legal_hold,
        };
        let preconditions = ConditionalPreconditions {
            if_none_match_star: meta.if_none_match_star,
            if_match_etag: if meta.if_match_etag.is_empty() {
                None
            } else {
                Some(meta.if_match_etag)
            },
        };
        let user_metadata: BTreeMap<String, String> = meta.user_metadata.into_iter().collect();

        // Stream subsequent payload chunks through a bounded channel (<= 4 frames in flight).
        let (tx, rx) = mpsc::channel::<crate::error::Result<Bytes>>(4);
        tokio::spawn(async move {
            while let Some(item) = inbound.next().await {
                match item {
                    Ok(chunk) => {
                        if let Err(st) = require_api_version_v1(&chunk.api_version) {
                            let _ = tx
                                .send(Err(ObjectError::InvalidArgument(st.message().to_string())))
                                .await;
                            return;
                        }
                        match chunk.frame {
                            Some(put_object_chunk::Frame::Payload(bytes)) => {
                                if bytes.len() > MAX_OBJECT_CHUNK_BYTES {
                                    let _ = tx
                                        .send(Err(ObjectError::InvalidArgument(format!(
                                            "chunk size {} exceeds MAX_OBJECT_CHUNK_BYTES ({MAX_OBJECT_CHUNK_BYTES})",
                                            bytes.len()
                                        ))))
                                        .await;
                                    return;
                                }
                                if tx.send(Ok(Bytes::from(bytes))).await.is_err() {
                                    return;
                                }
                            }
                            _ => {
                                let _ = tx
                                    .send(Err(ObjectError::InvalidArgument(
                                        "subsequent PutObjectChunk frames must carry payload"
                                            .into(),
                                    )))
                                    .await;
                                return;
                            }
                        }
                    }
                    Err(st) => {
                        let _ = tx
                            .send(Err(ObjectError::Upstream(format!(
                                "gRPC PutObject stream error: {st}"
                            ))))
                            .await;
                        return;
                    }
                }
            }
        });

        let out = self
            .pipeline
            .put_object_stream(
                &caller,
                PutObjectInput {
                    bucket_uuid,
                    bucket_name: meta.bucket_uuid,
                    key: meta.key,
                    content_type: meta.content_type,
                    user_metadata,
                    storage_class,
                    preconditions,
                    retention,
                    expected_size_bytes: meta.expected_size_bytes,
                    coalesce_small_objects: false,
                },
                Box::pin(ReceiverStream::new(rx)),
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(PutObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            etag: out.etag,
            version_id: out.version_id,
            bytes_written: out.bytes_written,
            storage_class: out.storage_class as i32,
        }))
    }

    type GetObjectStream =
        Pin<Box<dyn Stream<Item = std::result::Result<GetObjectChunk, Status>> + Send>>;

    async fn get_object(
        &self,
        request: Request<GetObjectRequest>,
    ) -> std::result::Result<Response<Self::GetObjectStream>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;
        let bucket_uuid = parse_uuid(&req.bucket_uuid, "bucket_uuid")?;
        let range = req.range.map(|r| (r.start, r.end));
        let if_match = if req.if_match_etag.is_empty() {
            None
        } else {
            Some(req.if_match_etag.as_str())
        };

        let (head, payload) = self
            .pipeline
            .get_object(&caller, bucket_uuid, &req.key, range, if_match)
            .await
            .map_err(Status::from)?;

        let (tx, rx) = mpsc::channel(4);
        tokio::spawn(async move {
            let meta_frame = GetObjectChunk {
                api_version: API_VERSION_V1.to_string(),
                frame: Some(get_object_chunk::Frame::Metadata(head_to_proto(head))),
            };
            if tx.send(Ok(meta_frame)).await.is_err() {
                return;
            }
            for slice in payload.chunks(PLAINTEXT_CHUNK_SIZE) {
                let chunk_frame = GetObjectChunk {
                    api_version: API_VERSION_V1.to_string(),
                    frame: Some(get_object_chunk::Frame::Payload(slice.to_vec())),
                };
                if tx.send(Ok(chunk_frame)).await.is_err() {
                    return;
                }
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    async fn head_object(
        &self,
        request: Request<HeadObjectRequest>,
    ) -> std::result::Result<Response<HeadObjectResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;
        let bucket_uuid = parse_uuid(&req.bucket_uuid, "bucket_uuid")?;

        let head = self
            .pipeline
            .head_object(&caller, bucket_uuid, &req.key)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(HeadObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            metadata: Some(head_to_proto(head)),
        }))
    }

    async fn delete_object(
        &self,
        request: Request<DeleteObjectRequest>,
    ) -> std::result::Result<Response<DeleteObjectResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;
        let bucket_uuid = parse_uuid(&req.bucket_uuid, "bucket_uuid")?;

        let (deleted, marker) = self
            .pipeline
            .delete_object(
                &caller,
                bucket_uuid,
                &req.key,
                req.bypass_governance_retention,
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(DeleteObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            deleted,
            delete_marker_version_id: marker,
        }))
    }

    async fn list_objects_v2(
        &self,
        request: Request<ListObjectsV2Request>,
    ) -> std::result::Result<Response<ListObjectsV2Response>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;
        let bucket_uuid = parse_uuid(&req.bucket_uuid, "bucket_uuid")?;
        let page_size = req.pagination.as_ref().map_or(1000, |p| p.page_size);
        let page_token = req
            .pagination
            .as_ref()
            .filter(|p| !p.page_token.is_empty())
            .map(|p| p.page_token.as_str());

        let out = self
            .pipeline
            .list_objects_v2(
                &caller,
                bucket_uuid,
                &req.prefix,
                &req.delimiter,
                page_size,
                page_token,
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(ListObjectsV2Response {
            api_version: API_VERSION_V1.to_string(),
            objects: out
                .objects
                .into_iter()
                .map(|o| ObjectSummary {
                    key: o.key,
                    etag: o.etag,
                    size_bytes: o.size_bytes,
                    last_modified_unix_ms: o.last_modified_unix_ms,
                    storage_class: o.storage_class as i32,
                })
                .collect(),
            common_prefixes: out.common_prefixes,
            pagination: Some(PaginationResponse {
                next_page_token: out.next_page_token.unwrap_or_default(),
                is_truncated: out.is_truncated,
            }),
        }))
    }

    async fn create_multipart_upload(
        &self,
        request: Request<CreateMultipartUploadRequest>,
    ) -> std::result::Result<Response<CreateMultipartUploadResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;
        let bucket_uuid = parse_uuid(&req.bucket_uuid, "bucket_uuid")?;
        let storage_class =
            StorageClass::try_from(req.storage_class).unwrap_or(StorageClass::Standard);
        let retention = WormRetention {
            mode: retention_mode_from_proto(req.object_lock_mode),
            retain_until_unix_ms: req.retain_until_unix_ms,
            legal_hold: false,
        };

        let upload_id = self
            .pipeline
            .create_multipart_upload(
                &caller,
                bucket_uuid,
                req.bucket_uuid,
                req.key,
                req.content_type,
                storage_class,
                req.user_metadata.into_iter().collect(),
                retention,
            )
            .await
            .map_err(Status::from)?;

        Ok(Response::new(CreateMultipartUploadResponse {
            api_version: API_VERSION_V1.to_string(),
            upload_id,
        }))
    }

    async fn upload_part(
        &self,
        request: Request<Streaming<UploadPartChunk>>,
    ) -> std::result::Result<Response<UploadPartResponse>, Status> {
        let mut inbound = request.into_inner();
        let first = inbound.next().await.ok_or_else(|| {
            Status::invalid_argument("UploadPart stream closed before metadata")
        })??;
        require_api_version_v1(&first.api_version)?;
        let meta = match first.frame {
            Some(upload_part_chunk::Frame::Metadata(m)) => m,
            _ => {
                return Err(Status::invalid_argument(
                    "first UploadPartChunk frame must carry metadata",
                ));
            }
        };
        require_api_version_v1(&meta.api_version)?;
        let caller = caller_from_proto(meta.tenant.as_ref())?;

        let mut buf = BytesMut::new();
        while let Some(item) = inbound.next().await {
            let chunk = item?;
            require_api_version_v1(&chunk.api_version)?;
            match chunk.frame {
                Some(upload_part_chunk::Frame::Payload(bytes)) => {
                    if bytes.len() > MAX_OBJECT_CHUNK_BYTES {
                        return Err(Status::invalid_argument("part chunk exceeds 1 MiB"));
                    }
                    buf.extend_from_slice(&bytes);
                }
                _ => {
                    return Err(Status::invalid_argument(
                        "subsequent UploadPartChunk frames must carry payload",
                    ));
                }
            }
        }

        let etag = self
            .pipeline
            .upload_part(&caller, &meta.upload_id, meta.part_number, buf.freeze())
            .await
            .map_err(Status::from)?;

        Ok(Response::new(UploadPartResponse {
            api_version: API_VERSION_V1.to_string(),
            part_number: meta.part_number,
            etag,
        }))
    }

    async fn complete_multipart_upload(
        &self,
        request: Request<CompleteMultipartUploadRequest>,
    ) -> std::result::Result<Response<CompleteMultipartUploadResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;
        let parts: Vec<(u32, String)> = req
            .parts
            .into_iter()
            .map(|p| (p.part_number, p.etag))
            .collect();

        let out = self
            .pipeline
            .complete_multipart_upload(&caller, &req.upload_id, &parts, req.if_none_match_star)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(CompleteMultipartUploadResponse {
            api_version: API_VERSION_V1.to_string(),
            etag: out.etag,
            version_id: out.version_id,
            total_bytes: out.bytes_written,
        }))
    }

    async fn abort_multipart_upload(
        &self,
        request: Request<AbortMultipartUploadRequest>,
    ) -> std::result::Result<Response<AbortMultipartUploadResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;

        let aborted = self
            .pipeline
            .abort_multipart_upload(&caller, &req.upload_id)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(AbortMultipartUploadResponse {
            api_version: API_VERSION_V1.to_string(),
            aborted,
        }))
    }

    async fn restore_archive_object(
        &self,
        request: Request<RestoreArchiveObjectRequest>,
    ) -> std::result::Result<Response<RestoreArchiveObjectResponse>, Status> {
        let req = request.into_inner();
        require_api_version_v1(&req.api_version)?;
        let caller = caller_from_proto(req.tenant.as_ref())?;
        let bucket_uuid = parse_uuid(&req.bucket_uuid, "bucket_uuid")?;

        let (restore_accepted, already_restored) = self
            .pipeline
            .restore_archive_object(&caller, bucket_uuid, &req.key, req.restore_days)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(RestoreArchiveObjectResponse {
            api_version: API_VERSION_V1.to_string(),
            restore_accepted,
            already_restored,
        }))
    }
}

fn caller_from_proto(ctx: Option<&TenantContext>) -> std::result::Result<CallerContext, Status> {
    let tc = ctx.ok_or_else(|| Status::invalid_argument("missing tenant context"))?;
    let tenant_uuid = parse_uuid(&tc.tenant_uuid, "tenant_uuid")?;
    let pk_bytes = tenant_uuid.as_bytes();
    let tenant_pk = u64::from_be_bytes([
        pk_bytes[0],
        pk_bytes[1],
        pk_bytes[2],
        pk_bytes[3],
        pk_bytes[4],
        pk_bytes[5],
        pk_bytes[6],
        pk_bytes[7],
    ]);
    Ok(CallerContext::tier1(tenant_uuid, TenantPk(tenant_pk)))
}

fn parse_uuid(raw: &str, field: &str) -> std::result::Result<Uuid, Status> {
    Uuid::parse_str(raw)
        .map_err(|_| Status::invalid_argument(format!("invalid UUID for {field}: {raw:?}")))
}

fn head_to_proto(head: ObjectHeadInfo) -> ObjectMetadata {
    ObjectMetadata {
        etag: head.etag,
        content_type: head.content_type,
        content_length: head.content_length,
        last_modified_unix_ms: head.last_modified_unix_ms,
        storage_class: head.storage_class as i32,
        object_lock_mode: retention_mode_to_proto(head.retention.mode),
        retain_until_unix_ms: head.retention.retain_until_unix_ms,
        legal_hold: head.retention.legal_hold,
        user_metadata: head.user_metadata.into_iter().collect(),
        archive_restored: head.archive_restored,
        restore_expiry_unix_ms: head.restore_expiry_unix_ms,
    }
}

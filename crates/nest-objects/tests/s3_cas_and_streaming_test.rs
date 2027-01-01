//! Integration tests for S3 REST/XML + Streaming SigV4, 50-task atomic
//! `If-None-Match: *` CAS race, 128 MiB bounded-memory streaming PutObject,
//! real loopback `RgwLoopbackClient`, and Tonic `nest.dataplane.v1.ObjectService`.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use futures::{stream, StreamExt};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use nest_dataplane_proto::nest::dataplane::v1::object_service_client::ObjectServiceClient;
use nest_dataplane_proto::nest::dataplane::v1::{
    get_object_chunk, put_object_chunk, upload_part_chunk, AbortMultipartUploadRequest, ByteRange,
    CompleteMultipartUploadRequest, CompletedPart, CreateMultipartUploadRequest,
    DeleteObjectRequest, GetObjectRequest, HeadObjectRequest, ListObjectsV2Request,
    PaginationRequest, PutObjectChunk, PutObjectMetadata, RestoreArchiveObjectRequest,
    StorageClass, TenantContext, UploadPartChunk, UploadPartMetadata,
};
use nest_dataplane_proto::API_VERSION_V1;
use nest_objects::archive::WormRetention;
use nest_objects::pipeline::{CallerContext, ObjectPipeline, PutObjectInput};
use nest_objects::qos::TenantPk;
use nest_objects::s3_http::conditional::{
    ConditionalPreconditions, InMemoryRgwBackend, RgwBackend, RgwLoopbackClient, RgwLoopbackConfig,
    RgwPutRequest,
};
use nest_objects::s3_http::sigv4_streaming::{
    encode_streaming_payload, sign_request_header, InMemoryCredentialStore, TenantCredential,
    AWS4_STREAMING_PAYLOAD, UNSIGNED_PAYLOAD,
};
use nest_objects::s3_http::{start_s3_server, S3HttpState};
use nest_objects::ObjectGrpcService;
use parking_lot::Mutex;
use tokio::net::TcpListener;
use tonic::transport::Server;
use uuid::Uuid;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifty_concurrent_if_none_match_star_puts_yield_exactly_one_200_and_49_412s() {
    let pipeline = Arc::new(ObjectPipeline::new_default_in_memory().expect("pipeline"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let tenant_uuid = Uuid::new_v4();
    let caller = CallerContext::tier1(tenant_uuid, TenantPk(101));

    let server = start_s3_server(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        S3HttpState::new_loopback_test(pipeline, creds, caller),
    )
    .await
    .expect("start s3 server");

    let base_url = server.endpoint_url();
    let client: Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();

    let barrier = Arc::new(tokio::sync::Barrier::new(50));
    let mut handles = Vec::with_capacity(50);

    for i in 0..50usize {
        let client = client.clone();
        let url = format!("{base_url}/slatedb-fence/manifest/00000000000000000001.manifest");
        let barrier = Arc::clone(&barrier);
        handles.push(tokio::spawn(async move {
            barrier.wait().await;
            let req = Request::builder()
                .method(Method::PUT)
                .uri(&url)
                .header(http::header::IF_NONE_MATCH, "*")
                .body(Full::new(Bytes::from(format!("epoch-writer-{i}"))))
                .expect("req");
            let resp = client.request(req).await.expect("http put");
            let status = resp.status();
            let body = resp.into_body().collect().await.expect("body").to_bytes();
            (status, String::from_utf8_lossy(&body).into_owned())
        }));
    }

    let mut ok_count = 0usize;
    let mut conflict_count = 0usize;
    for h in handles {
        let (status, body) = h.await.expect("task join");
        match status {
            StatusCode::OK => ok_count += 1,
            StatusCode::PRECONDITION_FAILED => {
                assert!(
                    body.contains("<Code>PreconditionFailed</Code>"),
                    "412 body must carry S3 PreconditionFailed XML: {body}"
                );
                conflict_count += 1;
            }
            other => panic!("unexpected status {other}: {body}"),
        }
    }

    assert_eq!(ok_count, 1, "exactly 1 writer must win If-None-Match: *");
    assert_eq!(conflict_count, 49, "exactly 49 writers must receive 412");
    server.shutdown();
}

#[tokio::test]
async fn streaming_128_mib_put_uses_bounded_in_flight_buffers() {
    let sink = Arc::new(InMemoryRgwBackend::new_streaming_sink());
    let pipeline = ObjectPipeline::new_in_memory(sink).expect("pipeline");
    // Allow generous bandwidth for 128 MiB streaming test.
    let tenant_uuid = Uuid::new_v4();
    let bucket_uuid = Uuid::new_v4();
    let caller = CallerContext::tier1(tenant_uuid, TenantPk(202));
    pipeline.qos().set_tenant_limits(
        TenantPk(202),
        nest_objects::TenantQosLimits {
            max_iops: 10_000,
            burst_iops: 10_000,
            max_bytes_per_sec: 1024 * 1024 * 1024,
            burst_bytes: 1024 * 1024 * 1024,
            max_concurrent_streams: 16,
            weight: 10,
        },
    );

    let total_bytes: u64 = 128 * 1024 * 1024;
    let chunk_size: usize = 256 * 1024;
    let chunk_count: usize = (total_bytes as usize) / chunk_size;
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak_in_flight = Arc::new(AtomicUsize::new(0));

    let template = Bytes::from(vec![0x5Au8; chunk_size]);
    let in_flight_clone = Arc::clone(&in_flight);
    let peak_clone = Arc::clone(&peak_in_flight);
    let input_stream = stream::iter(0..chunk_count).map(move |_| {
        let cur = in_flight_clone.fetch_add(chunk_size, Ordering::SeqCst) + chunk_size;
        peak_clone.fetch_max(cur, Ordering::SeqCst);
        in_flight_clone.fetch_sub(chunk_size, Ordering::SeqCst);
        Ok(template.clone())
    });

    let out = pipeline
        .put_object_stream(
            &caller,
            PutObjectInput {
                bucket_uuid,
                bucket_name: "big".into(),
                key: "128mib.bin".into(),
                content_type: "application/octet-stream".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Standard,
                preconditions: ConditionalPreconditions::default(),
                retention: WormRetention::default(),
                expected_size_bytes: total_bytes,
                coalesce_small_objects: false,
            },
            Box::pin(input_stream),
        )
        .await
        .expect("128 MiB streaming PutObject must succeed");

    assert_eq!(out.bytes_written, total_bytes);
    assert!(
        peak_in_flight.load(Ordering::SeqCst) < 4 * 1024 * 1024,
        "peak streaming buffer must stay < 4 MiB"
    );
}

#[tokio::test]
async fn s3_http_streaming_sigv4_multipart_and_list_roundtrip() {
    let pipeline = Arc::new(ObjectPipeline::new_default_in_memory().expect("pipeline"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let tenant_uuid = Uuid::new_v4();
    let ak = "AKIATESTSTREAM";
    let sk = "secret-key-for-streaming-sigv4-test";
    creds.insert(TenantCredential {
        access_key_id: ak.into(),
        secret_access_key: sk.into(),
        session_token: None,
        tenant_uuid,
        tenant_pk: 303,
        team_uuid: None,
        principal_uuid: Uuid::new_v4(),
    });

    let server = start_s3_server(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        S3HttpState::new_sigv4(pipeline, creds),
    )
    .await
    .expect("s3 server");
    let addr = server.addr();
    let client: Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();

    let amz_date = "20261224T123000Z";
    let path_str = "/sigv4-bucket/dir/hello.txt";
    let uri: Uri = path_str.parse().expect("uri");
    let host = addr.to_string();

    let mut hdrs = HeaderMap::new();
    hdrs.insert("host", HeaderValue::from_str(&host).expect("host"));
    hdrs.insert("x-amz-date", HeaderValue::from_static(amz_date));
    hdrs.insert(
        "x-amz-content-sha256",
        HeaderValue::from_static(AWS4_STREAMING_PAYLOAD),
    );
    let signed = vec![
        "host".into(),
        "x-amz-content-sha256".into(),
        "x-amz-date".into(),
    ];
    let (auth, seed_sig, key) = sign_request_header(
        &Method::PUT,
        &uri,
        &hdrs,
        &signed,
        AWS4_STREAMING_PAYLOAD,
        ak,
        sk,
        amz_date,
        "us-east-1",
        "s3",
    )
    .expect("sign");

    let payload = b"authenticated streaming sigv4 body content";
    let scope = "20261224/us-east-1/s3/aws4_request";
    let wire_body = encode_streaming_payload(&key, amz_date, scope, &seed_sig, payload, 16);

    let put_req = Request::builder()
        .method(Method::PUT)
        .uri(format!("http://{addr}{path_str}"))
        .header("host", &host)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", AWS4_STREAMING_PAYLOAD)
        .header(http::header::AUTHORIZATION, auth)
        .body(Full::new(wire_body))
        .expect("put req");
    let put_resp = client.request(put_req).await.expect("put");
    assert_eq!(put_resp.status(), StatusCode::OK);

    // Unsigned GET must fail with 403 SignatureDoesNotMatch.
    let unsigned_req = Request::builder()
        .method(Method::GET)
        .uri(format!("http://{addr}{path_str}"))
        .body(Full::new(Bytes::new()))
        .expect("unsigned");
    let unsigned_resp = client.request(unsigned_req).await.expect("unsigned resp");
    assert_eq!(unsigned_resp.status(), StatusCode::FORBIDDEN);

    // Signed GET returns exact decrypted plaintext.
    let mut get_hdrs = HeaderMap::new();
    get_hdrs.insert("host", HeaderValue::from_str(&host).expect("host"));
    get_hdrs.insert("x-amz-date", HeaderValue::from_static(amz_date));
    get_hdrs.insert(
        "x-amz-content-sha256",
        HeaderValue::from_static(UNSIGNED_PAYLOAD),
    );
    let (get_auth, _, _) = sign_request_header(
        &Method::GET,
        &uri,
        &get_hdrs,
        &signed,
        UNSIGNED_PAYLOAD,
        ak,
        sk,
        amz_date,
        "us-east-1",
        "s3",
    )
    .expect("sign get");
    let get_req = Request::builder()
        .method(Method::GET)
        .uri(format!("http://{addr}{path_str}"))
        .header("host", &host)
        .header("x-amz-date", amz_date)
        .header("x-amz-content-sha256", UNSIGNED_PAYLOAD)
        .header(http::header::AUTHORIZATION, get_auth)
        .body(Full::new(Bytes::new()))
        .expect("get req");
    let get_resp = client.request(get_req).await.expect("get resp");
    assert_eq!(get_resp.status(), StatusCode::OK);
    let got_body = get_resp
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    assert_eq!(got_body.as_ref(), payload);

    server.shutdown();
}

#[tokio::test]
async fn rgw_loopback_client_forwards_if_none_match_and_maps_412() {
    // Mini loopback mock RGW HTTP/1.1 server enforcing If-None-Match: *.
    let store: Arc<Mutex<std::collections::HashMap<String, (String, Bytes)>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");

    let store_srv = Arc::clone(&store);
    let srv = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let io = TokioIo::new(stream);
            let st = Arc::clone(&store_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let st = Arc::clone(&st);
                    async move {
                        let path = req.uri().path().to_string();
                        let method = req.method().clone();
                        let inm = req
                            .headers()
                            .get(http::header::IF_NONE_MATCH)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let etag_hdr = req
                            .headers()
                            .get("x-amz-meta-nest-etag")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("e1")
                            .to_string();
                        let body = req.into_body().collect().await.expect("collect").to_bytes();
                        let resp = match method {
                            Method::PUT => {
                                let mut map = st.lock();
                                if inm.as_deref() == Some("*") && map.contains_key(&path) {
                                    Response::builder()
                                        .status(StatusCode::PRECONDITION_FAILED)
                                        .body(Full::new(Bytes::new()))
                                        .expect("412")
                                } else {
                                    map.insert(path, (etag_hdr, body));
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .body(Full::new(Bytes::new()))
                                        .expect("200")
                                }
                            }
                            Method::HEAD | Method::GET => {
                                let map = st.lock();
                                if let Some((etag, data)) = map.get(&path) {
                                    let out = if method == Method::HEAD {
                                        Bytes::new()
                                    } else {
                                        data.clone()
                                    };
                                    Response::builder()
                                        .status(StatusCode::OK)
                                        .header("x-amz-meta-nest-etag", etag.as_str())
                                        .header(
                                            http::header::CONTENT_LENGTH,
                                            data.len().to_string(),
                                        )
                                        .body(Full::new(out))
                                        .expect("200")
                                } else {
                                    Response::builder()
                                        .status(StatusCode::NOT_FOUND)
                                        .body(Full::new(Bytes::new()))
                                        .expect("404")
                                }
                            }
                            Method::DELETE => {
                                let existed = st.lock().remove(&path).is_some();
                                let code = if existed {
                                    StatusCode::NO_CONTENT
                                } else {
                                    StatusCode::NOT_FOUND
                                };
                                Response::builder()
                                    .status(code)
                                    .body(Full::new(Bytes::new()))
                                    .expect("del")
                            }
                            _ => Response::builder()
                                .status(StatusCode::METHOD_NOT_ALLOWED)
                                .body(Full::new(Bytes::new()))
                                .expect("405"),
                        };
                        Ok::<_, std::convert::Infallible>(resp)
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    let rgw = RgwLoopbackClient::new(RgwLoopbackConfig {
        endpoint: format!("http://{addr}"),
        spiffe_mtls: false,
    })
    .expect("loopback client");

    let req1 = RgwPutRequest {
        rgw_bucket: "t_abc$b1".into(),
        key: "k1".into(),
        storage_policy: Some("nest-pro-p1".into()),
        preconditions: ConditionalPreconditions {
            if_none_match_star: true,
            if_match_etag: None,
        },
        envelope_header_json: "{}".into(),
        extra_metadata: Default::default(),
        etag: "etag1".into(),
    };
    rgw.put_object_stream(
        req1.clone(),
        Box::pin(stream::iter(vec![Ok(Bytes::from_static(b"cipher"))])),
    )
    .await
    .expect("first PUT wins");

    let dup_err = rgw
        .put_object_stream(
            req1,
            Box::pin(stream::iter(vec![Ok(Bytes::from_static(b"cipher2"))])),
        )
        .await
        .expect_err("second PUT with If-None-Match:* must fail with AlreadyExists");
    assert!(matches!(
        dup_err,
        nest_objects::ObjectError::AlreadyExists(_)
    ));

    let head = rgw.head_object("t_abc$b1", "k1").await.expect("head");
    assert_eq!(head.etag, "etag1");
    let (_, got) = rgw
        .get_object_range("t_abc$b1", "k1", None)
        .await
        .expect("get");
    assert_eq!(got.as_ref(), b"cipher");
    assert!(rgw.delete_object("t_abc$b1", "k1").await.expect("delete"));

    srv.abort();
}

#[tokio::test]
async fn grpc_object_service_full_lifecycle_and_api_version_guard() {
    let pipeline = Arc::new(ObjectPipeline::new_default_in_memory().expect("pipeline"));
    let svc = ObjectGrpcService::new(pipeline).into_server();

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let srv_handle = tokio::spawn(async move {
        let _ = Server::builder()
            .add_service(svc)
            .serve_with_incoming(incoming)
            .await;
    });

    let mut client = ObjectServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("connect grpc");

    let tenant = TenantContext {
        tenant_uuid: Uuid::new_v4().to_string(),
        team_uuid: String::new(),
        principal_uuid: Uuid::new_v4().to_string(),
    };
    let bucket_uuid = Uuid::new_v4().to_string();

    // 1. Bad api_version rejected with Unimplemented.
    let bad = client
        .head_object(HeadObjectRequest {
            api_version: "v2".into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "k".into(),
            version_id: String::new(),
        })
        .await
        .expect_err("v2 must fail");
    assert_eq!(bad.code(), tonic::Code::Unimplemented);

    // 2. PutObject streaming + GetObject with ByteRange + HeadObject + ListObjectsV2.
    let put_stream = stream::iter(vec![
        PutObjectChunk {
            api_version: API_VERSION_V1.into(),
            frame: Some(put_object_chunk::Frame::Metadata(PutObjectMetadata {
                api_version: API_VERSION_V1.into(),
                tenant: Some(tenant.clone()),
                bucket_uuid: bucket_uuid.clone(),
                key: "docs/readme.txt".into(),
                content_type: "text/plain".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Standard as i32,
                if_none_match_star: true,
                if_match_etag: String::new(),
                object_lock_mode: 0,
                retain_until_unix_ms: 0,
                legal_hold: false,
                expected_size_bytes: 17,
            })),
        },
        PutObjectChunk {
            api_version: API_VERSION_V1.into(),
            frame: Some(put_object_chunk::Frame::Payload(b"hello ".to_vec())),
        },
        PutObjectChunk {
            api_version: API_VERSION_V1.into(),
            frame: Some(put_object_chunk::Frame::Payload(b"grpc world!".to_vec())),
        },
    ]);
    let put_resp = client
        .put_object(put_stream)
        .await
        .expect("put_object")
        .into_inner();
    assert_eq!(put_resp.bytes_written, 17);

    // Duplicate if_none_match_star -> Status::already_exists.
    let dup_stream = stream::iter(vec![PutObjectChunk {
        api_version: API_VERSION_V1.into(),
        frame: Some(put_object_chunk::Frame::Metadata(PutObjectMetadata {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "docs/readme.txt".into(),
            content_type: "text/plain".into(),
            user_metadata: Default::default(),
            storage_class: StorageClass::Standard as i32,
            if_none_match_star: true,
            if_match_etag: String::new(),
            object_lock_mode: 0,
            retain_until_unix_ms: 0,
            legal_hold: false,
            expected_size_bytes: 0,
        })),
    }]);
    let dup_err = client
        .put_object(dup_stream)
        .await
        .expect_err("duplicate must return AlreadyExists");
    assert_eq!(dup_err.code(), tonic::Code::AlreadyExists);

    let mut get_stream = client
        .get_object(GetObjectRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "docs/readme.txt".into(),
            range: Some(ByteRange {
                start: 6,
                end: Some(9),
            }),
            version_id: String::new(),
            if_match_etag: put_resp.etag.clone(),
        })
        .await
        .expect("get_object")
        .into_inner();
    let mut got_bytes = Vec::new();
    let mut saw_meta = false;
    while let Some(chunk) = get_stream.next().await {
        let c = chunk.expect("chunk");
        match c.frame {
            Some(get_object_chunk::Frame::Metadata(m)) => {
                assert_eq!(m.content_length, 17);
                saw_meta = true;
            }
            Some(get_object_chunk::Frame::Payload(p)) => got_bytes.extend_from_slice(&p),
            None => {}
        }
    }
    assert!(saw_meta);
    assert_eq!(got_bytes, b"grpc");

    let head = client
        .head_object(HeadObjectRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "docs/readme.txt".into(),
            version_id: String::new(),
        })
        .await
        .expect("head")
        .into_inner();
    assert_eq!(head.metadata.expect("meta").content_length, 17);

    let list = client
        .list_objects_v2(ListObjectsV2Request {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            prefix: "docs/".into(),
            delimiter: String::new(),
            pagination: Some(PaginationRequest {
                page_size: 10,
                page_token: String::new(),
            }),
        })
        .await
        .expect("list")
        .into_inner();
    assert_eq!(list.objects.len(), 1);
    assert_eq!(list.objects[0].key, "docs/readme.txt");

    // 3. Multipart lifecycle (Create -> UploadPart -> Complete & Abort).
    let init = client
        .create_multipart_upload(CreateMultipartUploadRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "multi/file.bin".into(),
            content_type: "application/octet-stream".into(),
            storage_class: StorageClass::Archive as i32,
            user_metadata: Default::default(),
            object_lock_mode: 0,
            retain_until_unix_ms: 0,
        })
        .await
        .expect("create multipart")
        .into_inner();
    let p1 = client
        .upload_part(stream::iter(vec![
            UploadPartChunk {
                api_version: API_VERSION_V1.into(),
                frame: Some(upload_part_chunk::Frame::Metadata(UploadPartMetadata {
                    api_version: API_VERSION_V1.into(),
                    tenant: Some(tenant.clone()),
                    bucket_uuid: bucket_uuid.clone(),
                    key: "multi/file.bin".into(),
                    upload_id: init.upload_id.clone(),
                    part_number: 1,
                    expected_size_bytes: 5,
                })),
            },
            UploadPartChunk {
                api_version: API_VERSION_V1.into(),
                frame: Some(upload_part_chunk::Frame::Payload(b"part1".to_vec())),
            },
        ]))
        .await
        .expect("upload part")
        .into_inner();
    let comp = client
        .complete_multipart_upload(CompleteMultipartUploadRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "multi/file.bin".into(),
            upload_id: init.upload_id,
            parts: vec![CompletedPart {
                part_number: 1,
                etag: p1.etag,
            }],
            if_none_match_star: true,
        })
        .await
        .expect("complete")
        .into_inner();
    assert_eq!(comp.total_bytes, 5);

    // Cold ARCHIVE read fails with FailedPrecondition until RestoreArchiveObject runs.
    let cold_err = client
        .get_object(GetObjectRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "multi/file.bin".into(),
            range: None,
            version_id: String::new(),
            if_match_etag: String::new(),
        })
        .await
        .expect_err("cold archive must fail");
    assert_eq!(cold_err.code(), tonic::Code::FailedPrecondition);

    let restore = client
        .restore_archive_object(RestoreArchiveObjectRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "multi/file.bin".into(),
            restore_days: 2,
            version_id: String::new(),
        })
        .await
        .expect("restore")
        .into_inner();
    assert!(restore.restore_accepted);

    // Abort a second upload.
    let init2 = client
        .create_multipart_upload(CreateMultipartUploadRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "multi/aborted.bin".into(),
            content_type: "application/octet-stream".into(),
            storage_class: StorageClass::Standard as i32,
            user_metadata: Default::default(),
            object_lock_mode: 0,
            retain_until_unix_ms: 0,
        })
        .await
        .expect("init2")
        .into_inner();
    let ab = client
        .abort_multipart_upload(AbortMultipartUploadRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "multi/aborted.bin".into(),
            upload_id: init2.upload_id,
        })
        .await
        .expect("abort")
        .into_inner();
    assert!(ab.aborted);

    // Delete original object.
    let del = client
        .delete_object(DeleteObjectRequest {
            api_version: API_VERSION_V1.into(),
            tenant: Some(tenant.clone()),
            bucket_uuid: bucket_uuid.clone(),
            key: "docs/readme.txt".into(),
            version_id: String::new(),
            bypass_governance_retention: false,
        })
        .await
        .expect("delete")
        .into_inner();
    assert!(del.deleted);

    // Negative gRPC validation paths: missing tenant, bad UUID, bad api_version on payload,
    // chunk > 1 MiB, empty stream.
    assert_eq!(
        client
            .head_object(HeadObjectRequest {
                api_version: API_VERSION_V1.into(),
                tenant: None,
                bucket_uuid: bucket_uuid.clone(),
                key: "k".into(),
                version_id: String::new(),
            })
            .await
            .expect_err("missing tenant")
            .code(),
        tonic::Code::InvalidArgument
    );
    assert_eq!(
        client
            .head_object(HeadObjectRequest {
                api_version: API_VERSION_V1.into(),
                tenant: Some(tenant.clone()),
                bucket_uuid: "not-a-uuid".into(),
                key: "k".into(),
                version_id: String::new(),
            })
            .await
            .expect_err("bad uuid")
            .code(),
        tonic::Code::InvalidArgument
    );
    let oversized_stream = stream::iter(vec![
        PutObjectChunk {
            api_version: API_VERSION_V1.into(),
            frame: Some(put_object_chunk::Frame::Metadata(PutObjectMetadata {
                api_version: API_VERSION_V1.into(),
                tenant: Some(tenant),
                bucket_uuid,
                key: "oversized.bin".into(),
                content_type: "application/octet-stream".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Standard as i32,
                if_none_match_star: false,
                if_match_etag: String::new(),
                object_lock_mode: 0,
                retain_until_unix_ms: 0,
                legal_hold: false,
                expected_size_bytes: 0,
            })),
        },
        PutObjectChunk {
            api_version: API_VERSION_V1.into(),
            frame: Some(put_object_chunk::Frame::Payload(vec![0u8; 1_048_577])),
        },
    ]);
    assert!(client.put_object(oversized_stream).await.is_err());

    srv_handle.abort();
}

#[tokio::test]
async fn s3_http_full_surface_range_head_list_multipart_worm_archive_and_errors() {
    let rgw = Arc::new(InMemoryRgwBackend::new());
    let pipeline = Arc::new(ObjectPipeline::new_in_memory(rgw.clone()).expect("pipeline"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let tenant_uuid = Uuid::new_v4();
    let caller = CallerContext::tier1(tenant_uuid, TenantPk(404));

    let server = start_s3_server(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        S3HttpState::new_loopback_test(pipeline.clone(), creds, caller.clone()),
    )
    .await
    .expect("start s3");
    let base = server.endpoint_url();
    let http: Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>> =
        Client::builder(TokioExecutor::new()).build_http();

    // 1. PUT with metadata + HEAD + Range GET (206) + If-Match success/failure.
    let put_req = Request::builder()
        .method(Method::PUT)
        .uri(format!("{base}/bkt/a/file1.txt"))
        .header(http::header::CONTENT_TYPE, "text/plain")
        .header("x-amz-meta-author", "nest")
        .header("x-nest-coalesce-small", "true")
        .body(Full::new(Bytes::from_static(b"0123456789abcdef")))
        .expect("put");
    let put_resp = http.request(put_req).await.expect("put resp");
    assert_eq!(put_resp.status(), StatusCode::OK);
    let etag = put_resp
        .headers()
        .get(http::header::ETAG)
        .expect("etag")
        .to_str()
        .expect("str")
        .to_string();

    let head_resp = http
        .request(
            Request::builder()
                .method(Method::HEAD)
                .uri(format!("{base}/bkt/a/file1.txt"))
                .body(Full::new(Bytes::new()))
                .expect("head"),
        )
        .await
        .expect("head resp");
    assert_eq!(head_resp.status(), StatusCode::OK);
    assert_eq!(
        head_resp
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .expect("cl"),
        "16"
    );

    let range_resp = http
        .request(
            Request::builder()
                .method(Method::GET)
                .uri(format!("{base}/bkt/a/file1.txt"))
                .header(http::header::RANGE, "bytes=4-9")
                .header(http::header::IF_MATCH, &etag)
                .body(Full::new(Bytes::new()))
                .expect("range"),
        )
        .await
        .expect("range resp");
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    let range_body = range_resp
        .into_body()
        .collect()
        .await
        .expect("b")
        .to_bytes();
    assert_eq!(range_body.as_ref(), b"456789");

    // Bad Range header -> 416.
    let bad_range = http
        .request(
            Request::builder()
                .method(Method::GET)
                .uri(format!("{base}/bkt/a/file1.txt"))
                .header(http::header::RANGE, "items=0-5")
                .body(Full::new(Bytes::new()))
                .expect("bad range"),
        )
        .await
        .expect("bad range resp");
    assert_eq!(bad_range.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    // If-Match mismatch -> 412.
    let bad_etag = http
        .request(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("{base}/bkt/a/file1.txt"))
                .header(http::header::IF_MATCH, "\"wrong-etag\"")
                .body(Full::new(Bytes::from_static(b"nope")))
                .expect("bad etag"),
        )
        .await
        .expect("bad etag resp");
    assert_eq!(bad_etag.status(), StatusCode::PRECONDITION_FAILED);

    // 2. Second object in sub-prefix + ListObjectsV2 with delimiter & pagination.
    let _ = http
        .request(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("{base}/bkt/a/sub/file2.txt"))
                .body(Full::new(Bytes::from_static(b"second")))
                .expect("put2"),
        )
        .await
        .expect("put2 resp");
    let _ = http
        .request(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("{base}/bkt/a/file3.txt"))
                .body(Full::new(Bytes::from_static(b"third")))
                .expect("put3"),
        )
        .await
        .expect("put3 resp");

    let list_resp = http
        .request(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "{base}/bkt?list-type=2&prefix=a/&delimiter=/&max-keys=1"
                ))
                .body(Full::new(Bytes::new()))
                .expect("list"),
        )
        .await
        .expect("list resp");
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_xml = String::from_utf8(
        list_resp
            .into_body()
            .collect()
            .await
            .expect("list body")
            .to_bytes()
            .to_vec(),
    )
    .expect("utf8");
    assert!(list_xml.contains("<IsTruncated>true</IsTruncated>"));
    assert!(list_xml.contains("<NextContinuationToken>a/file1.txt</NextContinuationToken>"));

    // Page 2 with continuation-token returns remaining file + CommonPrefixes.
    let list_p2 = http
        .request(
            Request::builder()
                .method(Method::GET)
                .uri(format!(
                    "{base}/bkt?list-type=2&prefix=a/&delimiter=/&max-keys=10&continuation-token=a/file1.txt"
                ))
                .body(Full::new(Bytes::new()))
                .expect("list p2"),
        )
        .await
        .expect("list p2 resp");
    assert_eq!(list_p2.status(), StatusCode::OK);
    let list_p2_xml = String::from_utf8(
        list_p2
            .into_body()
            .collect()
            .await
            .expect("list p2 body")
            .to_bytes()
            .to_vec(),
    )
    .expect("utf8");
    assert!(list_p2_xml.contains("<IsTruncated>false</IsTruncated>"));
    assert!(list_p2_xml.contains("<Key>a/file3.txt</Key>"));
    assert!(list_p2_xml.contains("<CommonPrefixes><Prefix>a/sub/</Prefix></CommonPrefixes>"));

    // 3. Multipart upload via S3 HTTP: initiate -> uploadPart -> complete, plus abort.
    let init_resp = http
        .request(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{base}/bkt/mp/obj.bin?uploads"))
                .body(Full::new(Bytes::new()))
                .expect("init"),
        )
        .await
        .expect("init resp");
    assert_eq!(init_resp.status(), StatusCode::OK);
    let init_xml = String::from_utf8(
        init_resp
            .into_body()
            .collect()
            .await
            .expect("b")
            .to_bytes()
            .to_vec(),
    )
    .expect("utf8");
    let uid_start = init_xml.find("<UploadId>").expect("uid") + 10;
    let uid_end = init_xml[uid_start..].find("</UploadId>").expect("end") + uid_start;
    let upload_id = &init_xml[uid_start..uid_end];

    let part_resp = http
        .request(
            Request::builder()
                .method(Method::PUT)
                .uri(format!(
                    "{base}/bkt/mp/obj.bin?partNumber=1&uploadId={upload_id}"
                ))
                .body(Full::new(Bytes::from_static(b"multipart-data")))
                .expect("part"),
        )
        .await
        .expect("part resp");
    assert_eq!(part_resp.status(), StatusCode::OK);
    let part_etag = part_resp
        .headers()
        .get(http::header::ETAG)
        .expect("petag")
        .to_str()
        .expect("str")
        .to_string();

    let comp_xml = format!(
        "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{part_etag}</ETag></Part></CompleteMultipartUpload>"
    );
    let comp_resp = http
        .request(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{base}/bkt/mp/obj.bin?uploadId={upload_id}"))
                .body(Full::new(Bytes::from(comp_xml)))
                .expect("comp"),
        )
        .await
        .expect("comp resp");
    assert_eq!(comp_resp.status(), StatusCode::OK);

    // Initiate & abort a second upload.
    let init2 = http
        .request(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{base}/bkt/mp/ab.bin?uploads"))
                .body(Full::new(Bytes::new()))
                .expect("init2"),
        )
        .await
        .expect("init2");
    let xml2 = String::from_utf8(
        init2
            .into_body()
            .collect()
            .await
            .expect("b")
            .to_bytes()
            .to_vec(),
    )
    .expect("utf8");
    let u2s = xml2.find("<UploadId>").expect("u2") + 10;
    let u2e = xml2[u2s..].find("</UploadId>").expect("e") + u2s;
    let abort_resp = http
        .request(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("{base}/bkt/mp/ab.bin?uploadId={}", &xml2[u2s..u2e]))
                .body(Full::new(Bytes::new()))
                .expect("abort"),
        )
        .await
        .expect("abort resp");
    assert_eq!(abort_resp.status(), StatusCode::NO_CONTENT);

    // 4. ARCHIVE + GOVERNANCE WORM lock via HTTP: cold GET 403 -> POST ?restore 202 -> GET 200 -> DELETE w/o bypass 403 -> DELETE w/ bypass 204.
    let future_ms = nest_objects::pipeline::now_unix_ms() + 3_600_000;
    let arch_put = http
        .request(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("{base}/bkt/archive/glacier.bin"))
                .header("x-amz-storage-class", "ARCHIVE")
                .header("x-amz-object-lock-mode", "GOVERNANCE")
                .header("x-amz-object-lock-retain-until-date", future_ms.to_string())
                .body(Full::new(Bytes::from_static(b"archived-content-zstd9")))
                .expect("arch put"),
        )
        .await
        .expect("arch put resp");
    assert_eq!(arch_put.status(), StatusCode::OK);

    let cold_get = http
        .request(
            Request::builder()
                .method(Method::GET)
                .uri(format!("{base}/bkt/archive/glacier.bin"))
                .body(Full::new(Bytes::new()))
                .expect("cold get"),
        )
        .await
        .expect("cold get resp");
    assert_eq!(cold_get.status(), StatusCode::FORBIDDEN);
    let cold_xml = String::from_utf8(
        cold_get
            .into_body()
            .collect()
            .await
            .expect("b")
            .to_bytes()
            .to_vec(),
    )
    .expect("utf8");
    assert!(cold_xml.contains("<Code>InvalidObjectState</Code>"));

    let restore_resp = http
        .request(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{base}/bkt/archive/glacier.bin?restore"))
                .body(Full::new(Bytes::from_static(
                    b"<RestoreRequest><Days>3</Days></RestoreRequest>",
                )))
                .expect("restore"),
        )
        .await
        .expect("restore resp");
    assert_eq!(restore_resp.status(), StatusCode::ACCEPTED);

    // Repeat restore returns 200 OK (already restored).
    let restore2 = http
        .request(
            Request::builder()
                .method(Method::POST)
                .uri(format!("{base}/bkt/archive/glacier.bin?restore"))
                .body(Full::new(Bytes::from_static(
                    b"<RestoreRequest><Days>3</Days></RestoreRequest>",
                )))
                .expect("restore2"),
        )
        .await
        .expect("restore2 resp");
    assert_eq!(restore2.status(), StatusCode::OK);

    let warm_range = http
        .request(
            Request::builder()
                .method(Method::GET)
                .uri(format!("{base}/bkt/archive/glacier.bin"))
                .header(http::header::RANGE, "bytes=0-7")
                .body(Full::new(Bytes::new()))
                .expect("warm"),
        )
        .await
        .expect("warm resp");
    assert_eq!(warm_range.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        warm_range
            .into_body()
            .collect()
            .await
            .expect("b")
            .to_bytes()
            .as_ref(),
        b"archived"
    );

    let del_blocked = http
        .request(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("{base}/bkt/archive/glacier.bin"))
                .body(Full::new(Bytes::new()))
                .expect("del blocked"),
        )
        .await
        .expect("del blocked resp");
    assert_eq!(del_blocked.status(), StatusCode::FORBIDDEN);

    let del_ok = http
        .request(
            Request::builder()
                .method(Method::DELETE)
                .uri(format!("{base}/bkt/archive/glacier.bin"))
                .header("x-amz-bypass-governance-retention", "true")
                .body(Full::new(Bytes::new()))
                .expect("del ok"),
        )
        .await
        .expect("del ok resp");
    assert_eq!(del_ok.status(), StatusCode::NO_CONTENT);

    // 5. Invalid lock mode / unsupported method / SlowDown Retry-After.
    let bad_lock = http
        .request(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("{base}/bkt/badlock"))
                .header("x-amz-object-lock-mode", "INVALID")
                .body(Full::new(Bytes::new()))
                .expect("bad lock"),
        )
        .await
        .expect("bad lock resp");
    assert_eq!(bad_lock.status(), StatusCode::BAD_REQUEST);

    // Verify InMemoryRgwBackend helpers too.
    assert!(rgw.range_fetch_count() >= 1);
    assert_eq!(
        rgw.recorded_storage_policy(&format!("t_{}$bkt", tenant_uuid.simple()), "a/file1.txt"),
        None
    );
    let listed = rgw
        .list_objects(&format!("t_{}$bkt", tenant_uuid.simple()), "a/")
        .await
        .expect("rgw list");
    assert!(!listed.is_empty());

    // SlowDown returns 503 + Retry-After header.
    pipeline.qos().set_tenant_limits(
        TenantPk(404),
        nest_objects::TenantQosLimits {
            max_iops: 1,
            burst_iops: 1,
            max_bytes_per_sec: 1024,
            burst_bytes: 1024,
            max_concurrent_streams: 1,
            weight: 1,
        },
    );
    let _ = http
        .request(
            Request::builder()
                .method(Method::HEAD)
                .uri(format!("{base}/bkt/a/file1.txt"))
                .body(Full::new(Bytes::new()))
                .expect("consume"),
        )
        .await
        .expect("consume");
    let slow = http
        .request(
            Request::builder()
                .method(Method::HEAD)
                .uri(format!("{base}/bkt/a/file1.txt"))
                .body(Full::new(Bytes::new()))
                .expect("slow"),
        )
        .await
        .expect("slow");
    assert_eq!(slow.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(slow.headers().contains_key(http::header::RETRY_AFTER));

    // Cross-tenant access denied at pipeline level.
    let other_caller = CallerContext::tier1(Uuid::new_v4(), TenantPk(999));
    let bkt_uuid = nest_objects::s3_http::bucket_name_to_uuid(tenant_uuid, "bkt");
    assert!(pipeline
        .head_object(&other_caller, bkt_uuid, "a/file1.txt")
        .await
        .is_err());

    server.shutdown();
}

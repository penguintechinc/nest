//! `nest-objects`: Post-Quantum Cryptography (PQC) streaming object storage
//! data plane over loopback-isolated Rook-Ceph RGW.
//!
//! Crate-wide `#![deny(unsafe_code)]` is enforced; only `src/memlock.rs` carries
//! tightly scoped `#[allow(unsafe_code)]` wrappers around `libc::mlock`/`munlock`.

#![deny(unsafe_code)]

pub mod archive;
pub mod cache_nvme;
pub mod coalescer;
pub mod error;
pub mod grpc_service;
pub mod memlock;
pub mod pipeline;
pub mod placement;
pub mod pqc;
pub mod qos;
pub mod s3_http;
pub mod security_tee;
pub mod tls;

pub use archive::{
    compress_zstd9_fresh_context, decompress_zstd_fresh_context, ArchivePipeline,
    ArchiveRestoreState, RetentionMode, WormRetention, ARCHIVE_STORAGE_POLICY,
};
pub use cache_nvme::{etag_fingerprint, CacheKey, CiphertextNvmeCache, NvmeIoBackend};
pub use coalescer::{
    SealedStripe, SmallObjectCoalescer, StripeEntryRef, PACKFILE_STRIPE_BYTES,
    SMALL_OBJECT_THRESHOLD,
};
pub use error::{ObjectError, Result};
pub use grpc_service::ObjectGrpcService;
pub use memlock::{mlock_degraded_total, LockedKeyBuffer, MlockPolicy};
pub use pipeline::{
    CallerContext, ListObjectsOutput, ListedObject, ObjectHeadInfo, ObjectPipeline, PipelineConfig,
    PlainChunkStream, PutObjectInput, PutObjectOutput,
};
pub use placement::{
    PlacementDecision, PlacementRequest, PlacementResolver, PlacementTier, StaticFlagProvider,
    StaticTierProvider, OBJECTS_PQC_FLAG,
};
pub use qos::{QosStreamPermit, TenantPk, TenantQosLimits, TenantQosScheduler};
pub use s3_http::conditional::{
    CasGuard, CasKey, CasLockTable, ConditionalPreconditions, InMemoryRgwBackend, RgwBackend,
    RgwLoopbackClient, RgwLoopbackConfig, RgwObjectMeta, RgwPutRequest,
};
pub use s3_http::{handle_s3_request, start_s3_server, S3AuthMode, S3HttpState, S3TestServer};
pub use security_tee::{
    verify_webhook_signature, MalwareScanner, ObjectEventWebhook, ScanChunkEvent,
    SecurityTeeAndWebhooks, SignedWebhookDelivery, WebhookDispatcher, EVENT_WEBHOOKS_FLAG,
};
pub use tls::{
    build_pq_tls_client_config, build_pq_tls_client_config_with_verifier,
    build_pq_tls_server_config, extract_spiffe_uris_from_der, generate_self_signed_p256_cert,
    pq_crypto_provider, EphemeralCa, GeneratedCert, GeneratedCertBundle, SpiffeClientCertVerifier,
    DEFAULT_SPIFFE_PREFIX,
};

//! Shared streaming `ObjectPipeline` core serving both S3 REST/XML (`s3_http`)
//! and native Tonic gRPC (`grpc_service`) with PQC envelopes, 3-Tier placement,
//! atomic CAS, SFQ QoS, Tier-0 ciphertext NVMe cache, `ARCHIVE` thaw/WORM, and webhooks.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aws_lc_rs::digest::{Context as DigestContext, SHA256, SHA384};
use bytes::{Bytes, BytesMut};
use futures::{Stream, StreamExt};
use nest_dataplane_proto::nest::dataplane::v1::{ObjectLockMode, StorageClass};
use nest_gating::{FlagProvider, TierProvider};
use parking_lot::RwLock;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::archive::{
    compress_zstd9_fresh_context, decompress_zstd_fresh_context, ArchivePipeline,
    ArchiveRestoreState, RetentionMode, WormRetention, ARCHIVE_STORAGE_POLICY,
};
use crate::cache_nvme::{etag_fingerprint, CacheKey, CiphertextNvmeCache};
use crate::coalescer::SmallObjectCoalescer;
use crate::error::{ObjectError, Result};
use crate::memlock::MlockPolicy;
use crate::placement::{
    PlacementDecision, PlacementRequest, PlacementResolver, PlacementTier, StaticFlagProvider,
    StaticTierProvider,
};
use crate::pqc::kem::{FakeIceBox, HybridKem1024, KekProvider, ObjectIds};
use crate::pqc::manifest_sig::{
    CompressionMode, HybridManifestSigner, ObjectEnvelopeHeaderV1, SignedObjectEnvelope,
};
use crate::pqc::stream_aead::{
    translate_byte_range, ChunkDecryptor, ChunkEncryptor, ChunkedAes256GcmStream,
    CIPHERTEXT_CHUNK_SIZE, PLAINTEXT_CHUNK_SIZE,
};
use crate::qos::{TenantPk, TenantQosLimits, TenantQosScheduler};
use crate::s3_http::conditional::{
    CasLockTable, ConditionalPreconditions, InMemoryRgwBackend, RgwBackend, RgwPutRequest,
};
use crate::security_tee::{ObjectEventWebhook, ScanChunkEvent, SecurityTeeAndWebhooks};

/// Caller identity context threaded into every [`ObjectPipeline`] operation.
#[derive(Debug, Clone)]
pub struct CallerContext {
    /// Canonical tenant UUID (`public_id`).
    pub tenant_uuid: Uuid,
    /// Numeric surrogate tenant PK for hot-path QoS buckets.
    pub tenant_pk: TenantPk,
    /// Kubernetes namespace holding the tenant's `Tenant` CR.
    pub namespace: String,
    /// Requested Ceph placement tier (`Tier1LogicalPqc` by default).
    pub placement_tier: PlacementTier,
    /// Optional Tier-2 pool ID.
    pub pool_id: Option<String>,
    /// Optional Tier-3 tenant short label.
    pub tenant_short: Option<String>,
    /// Optional Tier-3 external KMS key ID.
    pub external_kms_key_id: Option<String>,
}

impl CallerContext {
    /// Constructs a default Tier-1 caller context for `tenant_uuid`.
    #[must_use]
    pub fn tier1(tenant_uuid: Uuid, tenant_pk: TenantPk) -> Self {
        Self {
            tenant_uuid,
            tenant_pk,
            namespace: format!("tenant-{tenant_uuid}"),
            placement_tier: PlacementTier::Tier1LogicalPqc,
            pool_id: None,
            tenant_short: None,
            external_kms_key_id: None,
        }
    }
}

/// Input metadata for [`ObjectPipeline::put_object_stream`].
#[derive(Debug, Clone)]
pub struct PutObjectInput {
    /// Bucket UUID.
    pub bucket_uuid: Uuid,
    /// Logical bucket label used in RGW tenant namespacing.
    pub bucket_name: String,
    /// Object key.
    pub key: String,
    /// MIME content type.
    pub content_type: String,
    /// Arbitrary user metadata headers.
    pub user_metadata: BTreeMap<String, String>,
    /// Target storage class (`Standard` or `Archive`).
    pub storage_class: StorageClass,
    /// Conditional CAS preconditions (`If-None-Match: *` / `If-Match`).
    pub preconditions: ConditionalPreconditions,
    /// WORM Object Lock retention metadata.
    pub retention: WormRetention,
    /// Optional hint of incoming payload size for QoS admission.
    pub expected_size_bytes: u64,
    /// When `true`, `< 64 KiB` encrypted payloads are also indexed in the small-object coalescer.
    pub coalesce_small_objects: bool,
}

/// Output metadata returned after [`ObjectPipeline::put_object_stream`] succeeds.
#[derive(Debug, Clone)]
pub struct PutObjectOutput {
    /// Deterministic ETag string (unquoted hex).
    pub etag: String,
    /// Version UUID for this object write.
    pub version_id: String,
    /// Plaintext bytes written.
    pub bytes_written: u64,
    /// Effective storage class.
    pub storage_class: StorageClass,
    /// Approved Ceph placement decision.
    pub placement: PlacementDecision,
}

/// Decrypted object metadata returned by `HeadObject` and `GetObject`.
#[derive(Debug, Clone)]
pub struct ObjectHeadInfo {
    /// Object UUID.
    pub object_uuid: Uuid,
    /// Object ETag (unquoted hex).
    pub etag: String,
    /// Object version ID.
    pub version_id: String,
    /// MIME content type.
    pub content_type: String,
    /// Plaintext content length in bytes.
    pub content_length: u64,
    /// Last modification timestamp in Unix milliseconds.
    pub last_modified_unix_ms: i64,
    /// Storage class (`Standard` or `Archive`).
    pub storage_class: StorageClass,
    /// WORM retention settings.
    pub retention: WormRetention,
    /// Arbitrary user metadata headers.
    pub user_metadata: BTreeMap<String, String>,
    /// True when an `ARCHIVE` object is currently thawed in NVMe cache.
    pub archive_restored: bool,
    /// Thaw expiration timestamp in Unix milliseconds (`0` if not restored).
    pub restore_expiry_unix_ms: i64,
}

/// Listed object summary returned by [`ObjectPipeline::list_objects_v2`].
#[derive(Debug, Clone)]
pub struct ListedObject {
    /// Object key.
    pub key: String,
    /// Object ETag.
    pub etag: String,
    /// Plaintext byte length.
    pub size_bytes: u64,
    /// Last modified timestamp in Unix milliseconds.
    pub last_modified_unix_ms: i64,
    /// Storage class.
    pub storage_class: StorageClass,
}

/// Paginated `ListObjectsV2` output.
#[derive(Debug, Clone)]
pub struct ListObjectsOutput {
    /// Matching object summaries.
    pub objects: Vec<ListedObject>,
    /// Grouped common prefixes when `delimiter` is non-empty.
    pub common_prefixes: Vec<String>,
    /// Next pagination token if truncated.
    pub next_page_token: Option<String>,
    /// True when more entries remain.
    pub is_truncated: bool,
}

/// Stored catalog entry for a committed object version.
#[derive(Debug, Clone)]
struct StoredObjectRecord {
    ids: ObjectIds,
    rgw_bucket: String,
    etag: String,
    version_id: String,
    content_type: String,
    user_metadata: BTreeMap<String, String>,
    storage_class: StorageClass,
    retention: WormRetention,
    last_modified_unix_ms: i64,
    envelope: SignedObjectEnvelope,
    coalesced: bool,
}

/// In-progress multipart upload state.
#[derive(Debug, Clone)]
struct MultipartSession {
    tenant_uuid: Uuid,
    bucket_uuid: Uuid,
    bucket_name: String,
    key: String,
    content_type: String,
    storage_class: StorageClass,
    user_metadata: BTreeMap<String, String>,
    retention: WormRetention,
    parts: BTreeMap<u32, (String, Bytes)>,
}

/// Configuration for constructing an [`ObjectPipeline`].
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// `mlock` enforcement policy for derived DEKs.
    pub mlock_policy: MlockPolicy,
    /// Default per-tenant QoS ceilings.
    pub default_qos_limits: TenantQosLimits,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            mlock_policy: MlockPolicy::best_effort(),
            default_qos_limits: TenantQosLimits::default(),
        }
    }
}

/// Boxed plaintext input stream accepted by [`ObjectPipeline::put_object_stream`].
pub type PlainChunkStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// Unified PQC object storage pipeline shared between S3 REST/XML and Tonic gRPC.
pub struct ObjectPipeline {
    kek_provider: Arc<dyn KekProvider>,
    kem: HybridKem1024,
    manifest_signer: Arc<HybridManifestSigner>,
    rgw: Arc<dyn RgwBackend>,
    cas_locks: CasLockTable,
    placement: PlacementResolver,
    qos: Arc<TenantQosScheduler>,
    nvme_cache: Option<Arc<CiphertextNvmeCache>>,
    coalescer: Arc<SmallObjectCoalescer>,
    archive: Arc<ArchivePipeline>,
    security: Arc<SecurityTeeAndWebhooks>,
    catalog: RwLock<HashMap<(Uuid, String), StoredObjectRecord>>,
    multipart: RwLock<HashMap<String, MultipartSession>>,
}

impl ObjectPipeline {
    /// Builds a production or custom [`ObjectPipeline`] from explicit dependencies.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: PipelineConfig,
        kek_provider: Arc<dyn KekProvider>,
        manifest_signer: Arc<HybridManifestSigner>,
        rgw: Arc<dyn RgwBackend>,
        flags: Arc<dyn FlagProvider>,
        tiers: Arc<dyn TierProvider>,
        nvme_cache: Option<Arc<CiphertextNvmeCache>>,
        security: Arc<SecurityTeeAndWebhooks>,
    ) -> Self {
        Self {
            kek_provider,
            kem: HybridKem1024::new(config.mlock_policy),
            manifest_signer,
            rgw,
            cas_locks: CasLockTable::new(),
            placement: PlacementResolver::new(flags, tiers),
            qos: Arc::new(TenantQosScheduler::new(config.default_qos_limits)),
            nvme_cache,
            coalescer: Arc::new(SmallObjectCoalescer::new()),
            archive: Arc::new(ArchivePipeline::new()),
            security,
            catalog: RwLock::new(HashMap::new()),
            multipart: RwLock::new(HashMap::new()),
        }
    }

    /// Convenience constructor for local loopback / integration tests (e.g. `SlateDB`
    /// `If-None-Match: *` fencing) wired with [`FakeIceBox`], [`InMemoryRgwBackend`],
    /// and enabled `nest.objects-pqc` flags.
    pub fn new_in_memory(rgw: Arc<dyn RgwBackend>) -> Result<Self> {
        let flags: Arc<dyn FlagProvider> = Arc::new(StaticFlagProvider::new(true));
        let tiers: Arc<dyn TierProvider> = Arc::new(StaticTierProvider::new("enterprise"));
        let security = Arc::new(SecurityTeeAndWebhooks::new(
            None,
            64,
            flags.clone(),
            tiers.clone(),
            None,
        )?);
        Ok(Self::new(
            PipelineConfig::default(),
            Arc::new(FakeIceBox::new()),
            Arc::new(HybridManifestSigner::generate()?),
            rgw,
            flags,
            tiers,
            None,
            security,
        ))
    }

    /// Convenience constructor with default [`InMemoryRgwBackend`].
    pub fn new_default_in_memory() -> Result<Self> {
        Self::new_in_memory(Arc::new(InMemoryRgwBackend::new()))
    }

    /// Returns the shared [`TenantQosScheduler`] for tuning per-tenant limits.
    #[must_use]
    pub fn qos(&self) -> &Arc<TenantQosScheduler> {
        &self.qos
    }

    /// Returns the [`SmallObjectCoalescer`] handle.
    #[must_use]
    pub fn coalescer(&self) -> &Arc<SmallObjectCoalescer> {
        &self.coalescer
    }

    /// Returns the [`ArchivePipeline`] handle.
    #[must_use]
    pub fn archive(&self) -> &Arc<ArchivePipeline> {
        &self.archive
    }

    /// Returns the optional Tier-0 [`CiphertextNvmeCache`] handle.
    #[must_use]
    pub fn nvme_cache(&self) -> Option<&Arc<CiphertextNvmeCache>> {
        self.nvme_cache.as_ref()
    }

    /// Streams, PQ-encrypts (256 KiB chunked `AES-256-GCM`), signs (`ECDSA P-256 + ML-DSA-65`),
    /// and atomically commits an object with bounded memory (`<= 2.5 MiB` in flight).
    pub async fn put_object_stream(
        &self,
        caller: &CallerContext,
        input: PutObjectInput,
        stream: PlainChunkStream,
    ) -> Result<PutObjectOutput> {
        if input.key.is_empty() {
            return Err(ObjectError::InvalidArgument(
                "object key must not be empty".into(),
            ));
        }
        let _qos_permit = self
            .qos
            .try_admit(caller.tenant_pk, input.expected_size_bytes)?;

        let placement = self.placement.resolve(&PlacementRequest {
            tenant_uuid: caller.tenant_uuid,
            namespace: caller.namespace.clone(),
            bucket: input.bucket_name.clone(),
            requested_tier: caller.placement_tier,
            pool_id: caller.pool_id.clone(),
            tenant_short: caller.tenant_short.clone(),
            external_kms_key_id: caller.external_kms_key_id.clone(),
        })?;

        // Serialize concurrent CAS operations on the same (bucket_uuid, key).
        let _cas_guard = self.cas_locks.lock(input.bucket_uuid, &input.key).await;

        let now_ms = now_unix_ms();
        let existing_record = self
            .catalog
            .read()
            .get(&(input.bucket_uuid, input.key.clone()))
            .cloned();

        if let Some(ref existing) = existing_record {
            if existing.ids.tenant_uuid != caller.tenant_uuid {
                return Err(ObjectError::AccessDenied(
                    "bucket/key owned by another tenant".into(),
                ));
            }
            if input.preconditions.if_none_match_star {
                return Err(ObjectError::AlreadyExists(input.key.clone()));
            }
            if let Some(ref expected_etag) = input.preconditions.if_match_etag {
                if existing.etag.trim_matches('"') != expected_etag.trim_matches('"') {
                    return Err(ObjectError::PreconditionFailed(input.key.clone()));
                }
            }
            existing.retention.check_mutation_allowed(now_ms, false)?;
        } else if input.preconditions.if_match_etag.is_some() {
            return Err(ObjectError::PreconditionFailed(input.key.clone()));
        }

        let object_uuid = Uuid::new_v4();
        let version_id = object_uuid.to_string();
        let ids = ObjectIds::new(caller.tenant_uuid, input.bucket_uuid, object_uuid);
        let (encap, key_mat) = self
            .kem
            .encapsulate(self.kek_provider.as_ref(), &ids)
            .await?;
        let codec = Arc::new(ChunkedAes256GcmStream::new(
            &key_mat.dek,
            key_mat.iv_salt,
            ids,
        )?);

        let is_archive = input.storage_class == StorageClass::Archive;
        let effective_storage_class = if is_archive {
            StorageClass::Archive
        } else {
            StorageClass::Standard
        };
        let storage_class_str = storage_class_label(effective_storage_class);
        let storage_policy = if is_archive {
            Some(ARCHIVE_STORAGE_POLICY.to_string())
        } else {
            placement.storage_policy_header.clone()
        };

        let (
            plaintext_len,
            encoded_plain_len,
            ciphertext_len,
            chunk_count,
            ciphertext_sha384_hex,
            etag,
            compression,
            coalesced,
        ) = if is_archive {
            // ARCHIVE: collect plaintext, compress with per-object fresh-context Zstd-9, then PQ-encrypt.
            let mut plain_buf = BytesMut::new();
            let mut s = stream;
            let mut idx = 0u64;
            while let Some(chunk) = s.next().await {
                let bytes = chunk?;
                self.security.try_tee_chunk(ScanChunkEvent {
                    tenant_uuid: caller.tenant_uuid,
                    bucket_uuid: input.bucket_uuid,
                    object_uuid,
                    chunk_index: idx,
                    payload: bytes.clone(),
                    is_final: false,
                });
                idx += 1;
                plain_buf.extend_from_slice(&bytes);
            }
            let plain_bytes = plain_buf.freeze();
            let plain_len = plain_bytes.len() as u64;
            let compressed = compress_zstd9_fresh_context(&plain_bytes)?;
            let encoded_len = compressed.len() as u64;

            let mut enc = ChunkEncryptor::new(&codec);
            let mut cipher_frames = Vec::new();
            let mut sha384 = DigestContext::new(&SHA384);
            let mut sha256 = DigestContext::new(&SHA256);
            let mut total_cipher = 0u64;

            for (_, frame) in enc.push(&compressed)? {
                sha384.update(&frame);
                sha256.update(&frame);
                total_cipher += frame.len() as u64;
                cipher_frames.push(Ok(frame));
            }
            let (_, final_frame) = enc.finish()?;
            sha384.update(&final_frame);
            sha256.update(&final_frame);
            total_cipher += final_frame.len() as u64;
            cipher_frames.push(Ok(final_frame));
            let chunks = cipher_frames.len() as u64;

            let sha384_hex = hex::encode(sha384.finish().as_ref());
            let etag = hex::encode(&sha256.finish().as_ref()[..16]);

            let env_header = ObjectEnvelopeHeaderV1::new(
                ids,
                encap.clone(),
                plain_len,
                encoded_len,
                total_cipher,
                chunks,
                storage_class_str,
                CompressionMode::Zstd9,
                sha384_hex.clone(),
                now_ms,
            );
            let env_sig = self.manifest_signer.sign_header(&env_header)?;
            let signed_env = SignedObjectEnvelope {
                header: env_header,
                signature: env_sig,
            };
            let env_json = serde_json::to_string(&signed_env)
                .map_err(|e| ObjectError::Serialization(format!("serialize envelope: {e}")))?;

            let rgw_req = RgwPutRequest {
                rgw_bucket: placement.rgw_bucket.clone(),
                key: input.key.clone(),
                storage_policy: storage_policy.clone(),
                preconditions: input.preconditions.clone(),
                envelope_header_json: env_json,
                extra_metadata: input.user_metadata.clone(),
                etag: etag.clone(),
            };
            self.rgw
                .put_object_stream(rgw_req, Box::pin(futures::stream::iter(cipher_frames)))
                .await?;
            self.archive.mark_cold(object_uuid);
            (
                plain_len,
                encoded_len,
                total_cipher,
                chunks,
                sha384_hex,
                etag,
                CompressionMode::Zstd9,
                false,
            )
        } else {
            // STANDARD: bounded-memory streaming encryption (channel capacity 4 => <= 1 MiB in flight).
            let (tx, rx) = mpsc::channel::<Result<Bytes>>(4);
            let codec_clone = Arc::clone(&codec);
            let security_clone = Arc::clone(&self.security);
            let tenant_uuid = caller.tenant_uuid;
            let bucket_uuid = input.bucket_uuid;
            let coalesce_enabled = input.coalesce_small_objects;

            let producer = tokio::spawn(async move {
                let mut enc = ChunkEncryptor::new(&codec_clone);
                let mut sha384 = DigestContext::new(&SHA384);
                let mut sha256 = DigestContext::new(&SHA256);
                let mut plain_len = 0u64;
                let mut cipher_len = 0u64;
                let mut chunks = 0u64;
                let mut tee_idx = 0u64;
                let mut small_capture = if coalesce_enabled {
                    Some(BytesMut::new())
                } else {
                    None
                };

                let mut s = stream;
                while let Some(item) = s.next().await {
                    let data = match item {
                        Ok(d) => d,
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return Err(ObjectError::Internal("input stream errored".into()));
                        }
                    };
                    plain_len = plain_len.saturating_add(data.len() as u64);
                    security_clone.try_tee_chunk(ScanChunkEvent {
                        tenant_uuid,
                        bucket_uuid,
                        object_uuid,
                        chunk_index: tee_idx,
                        payload: data.clone(),
                        is_final: false,
                    });
                    tee_idx += 1;

                    let frames = enc.push(&data)?;
                    for (_, frame) in frames {
                        sha384.update(&frame);
                        sha256.update(&frame);
                        cipher_len = cipher_len.saturating_add(frame.len() as u64);
                        chunks += 1;
                        if let Some(cap) = &mut small_capture {
                            if cap.len() + frame.len() < crate::coalescer::SMALL_OBJECT_THRESHOLD {
                                cap.extend_from_slice(&frame);
                            } else {
                                small_capture = None;
                            }
                        }
                        if tx.send(Ok(frame)).await.is_err() {
                            return Err(ObjectError::Upstream(
                                "RGW upload consumer dropped stream early".into(),
                            ));
                        }
                    }
                }

                let (_, final_frame) = enc.finish()?;
                sha384.update(&final_frame);
                sha256.update(&final_frame);
                cipher_len = cipher_len.saturating_add(final_frame.len() as u64);
                chunks += 1;
                if let Some(cap) = &mut small_capture {
                    if cap.len() + final_frame.len() < crate::coalescer::SMALL_OBJECT_THRESHOLD {
                        cap.extend_from_slice(&final_frame);
                    } else {
                        small_capture = None;
                    }
                }
                let _ = tx.send(Ok(final_frame)).await;

                Ok((
                    plain_len,
                    cipher_len,
                    chunks,
                    hex::encode(sha384.finish().as_ref()),
                    hex::encode(&sha256.finish().as_ref()[..16]),
                    small_capture.map(BytesMut::freeze),
                ))
            });

            let provisional_etag = version_id.replace('-', "");
            let rgw_req = RgwPutRequest {
                rgw_bucket: placement.rgw_bucket.clone(),
                key: input.key.clone(),
                storage_policy: storage_policy.clone(),
                preconditions: input.preconditions.clone(),
                envelope_header_json: String::new(),
                extra_metadata: input.user_metadata.clone(),
                etag: provisional_etag,
            };

            let rgw_fut = self
                .rgw
                .put_object_stream(rgw_req, Box::pin(ReceiverStream::new(rx)));
            let (prod_join, rgw_res) = tokio::join!(producer, rgw_fut);
            let _rgw_meta = rgw_res?;
            let (plain_len, cipher_len, chunks, sha384_hex, etag, maybe_small) = prod_join
                .map_err(|e| ObjectError::Internal(format!("encrypt producer panicked: {e}")))??;

            let mut coalesced = false;
            if let Some(small_cipher) = maybe_small {
                if SmallObjectCoalescer::is_eligible(small_cipher.len()) {
                    let _ = self.coalescer.append_encrypted(
                        caller.tenant_uuid,
                        object_uuid,
                        etag.clone(),
                        &small_cipher,
                    )?;
                    coalesced = true;
                }
            }
            (
                plain_len,
                plain_len,
                cipher_len,
                chunks,
                sha384_hex,
                etag,
                CompressionMode::None,
                coalesced,
            )
        };

        let header = ObjectEnvelopeHeaderV1::new(
            ids,
            encap,
            plaintext_len,
            encoded_plain_len,
            ciphertext_len,
            chunk_count,
            storage_class_str,
            compression,
            ciphertext_sha384_hex,
            now_ms,
        );
        let signature = self.manifest_signer.sign_header(&header)?;
        let envelope = SignedObjectEnvelope { header, signature };

        // Invalidate any stale NVMe cache entries for the overwritten object version.
        if let (Some(cache), Some(old)) = (&self.nvme_cache, &existing_record) {
            cache.invalidate_object(old.ids.object_uuid);
        }

        let record = StoredObjectRecord {
            ids,
            rgw_bucket: placement.rgw_bucket.clone(),
            etag: etag.clone(),
            version_id: version_id.clone(),
            content_type: if input.content_type.is_empty() {
                "application/octet-stream".to_string()
            } else {
                input.content_type
            },
            user_metadata: input.user_metadata,
            storage_class: effective_storage_class,
            retention: input.retention,
            last_modified_unix_ms: now_ms,
            envelope,
            coalesced,
        };
        self.catalog
            .write()
            .insert((input.bucket_uuid, input.key), record);

        self.security
            .emit_event_nonblocking(
                &caller.namespace,
                ObjectEventWebhook {
                    event_id: Uuid::new_v4(),
                    event_type: "s3:ObjectCreated:Put".to_string(),
                    tenant_uuid: caller.tenant_uuid,
                    bucket_uuid: input.bucket_uuid,
                    object_uuid,
                    etag: etag.clone(),
                    storage_class: storage_class_str.to_string(),
                    occurred_at_unix_ms: now_ms,
                },
            )
            .await;

        Ok(PutObjectOutput {
            etag,
            version_id,
            bytes_written: plaintext_len,
            storage_class: effective_storage_class,
            placement,
        })
    }

    /// Reads and decrypts an object (or inclusive byte range `(start, end_inclusive)`).
    /// Verifies the dual `ECDSA P-256 + ML-DSA-65` envelope signature before streaming,
    /// enforces `403 InvalidObjectState` on cold `ARCHIVE` objects, and uses Tier-0 NVMe
    /// ciphertext cache + aligned chunk range reads on `STANDARD` objects.
    pub async fn get_object(
        &self,
        caller: &CallerContext,
        bucket_uuid: Uuid,
        key: &str,
        range: Option<(u64, Option<u64>)>,
        if_match_etag: Option<&str>,
    ) -> Result<(ObjectHeadInfo, Bytes)> {
        let _qos_permit = self.qos.try_admit(caller.tenant_pk, 0)?;
        let record = self.lookup_record_for_tenant(caller.tenant_uuid, bucket_uuid, key)?;

        if let Some(expected) = if_match_etag {
            if record.etag.trim_matches('"') != expected.trim_matches('"') {
                return Err(ObjectError::PreconditionFailed(key.to_string()));
            }
        }

        // Verify hybrid ECDSA P-256 + ML-DSA-65 manifest signature BEFORE decrypting.
        self.manifest_signer
            .verify_header(&record.envelope.header, &record.envelope.signature)?;

        let now_ms = now_unix_ms();
        let (archive_restored, restore_expiry) = if record.storage_class == StorageClass::Archive {
            let exp = self
                .archive
                .require_thawed(record.ids.object_uuid, key, now_ms)?;
            (true, exp)
        } else {
            (false, 0)
        };

        let header = &record.envelope.header;
        let key_mat = self
            .kem
            .decapsulate(
                self.kek_provider.as_ref(),
                &record.ids,
                &header.encapsulated_key,
            )
            .await?;
        let codec = ChunkedAes256GcmStream::new(&key_mat.dek, key_mat.iv_salt, record.ids)?;

        let head = build_head_info(&record, archive_restored, restore_expiry);

        if record.storage_class == StorageClass::Archive {
            // Read full ciphertext (hitting NVMe cache populated during RestoreArchiveObject).
            let cipher = self.fetch_full_ciphertext_with_cache(&record).await?;
            let encoded_plain = decrypt_all_chunks(&codec, &cipher)?;
            let plain = decompress_zstd_fresh_context(
                &encoded_plain,
                (header.plaintext_len as usize).saturating_add(64),
            )?;
            let sliced = apply_plain_slice(&plain, range)?;
            return Ok((head, sliced));
        }

        // STANDARD object: aligned range read when Range is specified.
        if let Some((start, maybe_end)) = range {
            if header.plaintext_len == 0 {
                return Err(ObjectError::InvalidRange("empty object".into()));
            }
            let end_inclusive = maybe_end
                .unwrap_or_else(|| header.plaintext_len.saturating_sub(1))
                .min(header.plaintext_len.saturating_sub(1));
            if start > end_inclusive {
                return Err(ObjectError::InvalidRange(format!(
                    "range start {start} > end {end_inclusive}"
                )));
            }
            let plan = translate_byte_range(start, end_inclusive + 1, header.plaintext_len)?;
            let cipher = self
                .fetch_range_ciphertext_with_cache(&record, &plan)
                .await?;
            let plain = codec.decrypt_range(&plan, &cipher)?;
            return Ok((head, plain));
        }

        // Full STANDARD read.
        let cipher = if record.coalesced {
            self.coalescer
                .read_encrypted(caller.tenant_uuid, record.ids.object_uuid)?
        } else {
            self.fetch_full_ciphertext_with_cache(&record).await?
        };
        let plain = decrypt_all_chunks(&codec, &cipher)?;
        Ok((head, plain))
    }

    /// Returns object metadata without reading payload bytes.
    pub async fn head_object(
        &self,
        caller: &CallerContext,
        bucket_uuid: Uuid,
        key: &str,
    ) -> Result<ObjectHeadInfo> {
        let _qos_permit = self.qos.try_admit(caller.tenant_pk, 0)?;
        let record = self.lookup_record_for_tenant(caller.tenant_uuid, bucket_uuid, key)?;
        let now_ms = now_unix_ms();
        let (restored, exp) = match self.archive.state(record.ids.object_uuid) {
            ArchiveRestoreState::Restored { expires_at_unix_ms } if now_ms < expires_at_unix_ms => {
                (true, expires_at_unix_ms)
            }
            _ => (false, 0),
        };
        Ok(build_head_info(&record, restored, exp))
    }

    /// Deletes an object after verifying tenant ownership and WORM retention rules,
    /// immediately evicting any NVMe ciphertext cache chunks.
    pub async fn delete_object(
        &self,
        caller: &CallerContext,
        bucket_uuid: Uuid,
        key: &str,
        bypass_governance: bool,
    ) -> Result<(bool, String)> {
        let _qos_permit = self.qos.try_admit(caller.tenant_pk, 0)?;
        let _cas_guard = self.cas_locks.lock(bucket_uuid, key).await;

        let existing = self
            .catalog
            .read()
            .get(&(bucket_uuid, key.to_string()))
            .cloned();
        let Some(record) = existing else {
            return Ok((false, String::new()));
        };
        if record.ids.tenant_uuid != caller.tenant_uuid {
            return Err(ObjectError::AccessDenied(
                "cannot delete object belonging to another tenant".into(),
            ));
        }

        let now_ms = now_unix_ms();
        record
            .retention
            .check_mutation_allowed(now_ms, bypass_governance)?;

        let _ = self.rgw.delete_object(&record.rgw_bucket, key).await?;
        self.catalog.write().remove(&(bucket_uuid, key.to_string()));
        if let Some(cache) = &self.nvme_cache {
            cache.invalidate_object(record.ids.object_uuid);
        }

        let marker = Uuid::new_v4().to_string();
        self.security
            .emit_event_nonblocking(
                &caller.namespace,
                ObjectEventWebhook {
                    event_id: Uuid::new_v4(),
                    event_type: "s3:ObjectRemoved:Delete".to_string(),
                    tenant_uuid: caller.tenant_uuid,
                    bucket_uuid,
                    object_uuid: record.ids.object_uuid,
                    etag: record.etag,
                    storage_class: storage_class_label(record.storage_class).to_string(),
                    occurred_at_unix_ms: now_ms,
                },
            )
            .await;

        Ok((true, marker))
    }

    /// Lists tenant-owned objects in `bucket_uuid` matching `prefix` with optional `delimiter`
    /// and cursor pagination (`page_token`, `max_keys`).
    pub async fn list_objects_v2(
        &self,
        caller: &CallerContext,
        bucket_uuid: Uuid,
        prefix: &str,
        delimiter: &str,
        max_keys: u32,
        page_token: Option<&str>,
    ) -> Result<ListObjectsOutput> {
        let _qos_permit = self.qos.try_admit(caller.tenant_pk, 0)?;
        let limit = if max_keys == 0 {
            1000
        } else {
            max_keys.min(1000)
        } as usize;

        let mut matching: Vec<(String, StoredObjectRecord)> = {
            let map = self.catalog.read();
            map.iter()
                .filter(|((b, k), rec)| {
                    *b == bucket_uuid
                        && rec.ids.tenant_uuid == caller.tenant_uuid
                        && k.starts_with(prefix)
                })
                .map(|((_, k), rec)| (k.clone(), rec.clone()))
                .collect()
        };
        matching.sort_by(|a, b| a.0.cmp(&b.0));

        let mut objects = Vec::new();
        let mut common_prefixes_set = BTreeSet::new();
        let mut next_token = None;
        let mut truncated = false;

        for (key, rec) in matching {
            if let Some(tok) = page_token {
                if key.as_str() <= tok {
                    continue;
                }
            }
            if !delimiter.is_empty() {
                let tail = &key[prefix.len()..];
                if let Some(pos) = tail.find(delimiter) {
                    let cp = format!("{}{}", prefix, &tail[..pos + delimiter.len()]);
                    common_prefixes_set.insert(cp);
                    continue;
                }
            }
            if objects.len() >= limit {
                truncated = true;
                next_token = objects.last().map(|o: &ListedObject| o.key.clone());
                break;
            }
            objects.push(ListedObject {
                key,
                etag: rec.etag,
                size_bytes: rec.envelope.header.plaintext_len,
                last_modified_unix_ms: rec.last_modified_unix_ms,
                storage_class: rec.storage_class,
            });
        }

        Ok(ListObjectsOutput {
            objects,
            common_prefixes: common_prefixes_set.into_iter().collect(),
            next_page_token: next_token,
            is_truncated: truncated,
        })
    }

    /// Initiates a multipart upload session and returns its unique `upload_id`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_multipart_upload(
        &self,
        caller: &CallerContext,
        bucket_uuid: Uuid,
        bucket_name: String,
        key: String,
        content_type: String,
        storage_class: StorageClass,
        user_metadata: BTreeMap<String, String>,
        retention: WormRetention,
    ) -> Result<String> {
        let _qos_permit = self.qos.try_admit(caller.tenant_pk, 0)?;
        if key.is_empty() {
            return Err(ObjectError::InvalidArgument(
                "multipart upload key must not be empty".into(),
            ));
        }
        let upload_id = Uuid::new_v4().to_string();
        self.multipart.write().insert(
            upload_id.clone(),
            MultipartSession {
                tenant_uuid: caller.tenant_uuid,
                bucket_uuid,
                bucket_name,
                key,
                content_type,
                storage_class,
                user_metadata,
                retention,
                parts: BTreeMap::new(),
            },
        );
        Ok(upload_id)
    }

    /// Stages one numbered multipart upload part and returns its deterministic ETag.
    pub async fn upload_part(
        &self,
        caller: &CallerContext,
        upload_id: &str,
        part_number: u32,
        data: Bytes,
    ) -> Result<String> {
        if part_number == 0 || part_number > 10_000 {
            return Err(ObjectError::InvalidArgument(format!(
                "invalid multipart part_number {part_number}"
            )));
        }
        let _qos_permit = self.qos.try_admit(caller.tenant_pk, data.len() as u64)?;
        let part_etag = hex::encode(&aws_lc_rs::digest::digest(&SHA256, &data).as_ref()[..16]);

        let mut sessions = self.multipart.write();
        let sess = sessions
            .get_mut(upload_id)
            .ok_or_else(|| ObjectError::NoSuchUpload(upload_id.to_string()))?;
        if sess.tenant_uuid != caller.tenant_uuid {
            return Err(ObjectError::AccessDenied(
                "multipart upload belongs to another tenant".into(),
            ));
        }
        sess.parts.insert(part_number, (part_etag.clone(), data));
        Ok(part_etag)
    }

    /// Completes a multipart upload by validating ordered part ETags and streaming the
    /// assembled object through [`Self::put_object_stream`] (supporting `if_none_match_star`).
    pub async fn complete_multipart_upload(
        &self,
        caller: &CallerContext,
        upload_id: &str,
        requested_parts: &[(u32, String)],
        if_none_match_star: bool,
    ) -> Result<PutObjectOutput> {
        if requested_parts.is_empty() {
            return Err(ObjectError::InvalidArgument(
                "CompleteMultipartUpload requires at least one part".into(),
            ));
        }
        let session = {
            let sessions = self.multipart.read();
            let sess = sessions
                .get(upload_id)
                .ok_or_else(|| ObjectError::NoSuchUpload(upload_id.to_string()))?;
            if sess.tenant_uuid != caller.tenant_uuid {
                return Err(ObjectError::AccessDenied(
                    "multipart upload belongs to another tenant".into(),
                ));
            }
            sess.clone()
        };

        let mut ordered_chunks = Vec::with_capacity(requested_parts.len());
        let mut total_size = 0u64;
        for (part_num, expected_etag) in requested_parts {
            let (stored_etag, bytes) = session.parts.get(part_num).ok_or_else(|| {
                ObjectError::InvalidArgument(format!("missing part {part_num} in upload"))
            })?;
            if stored_etag.trim_matches('"') != expected_etag.trim_matches('"') {
                return Err(ObjectError::PreconditionFailed(format!(
                    "ETag mismatch for multipart part {part_num}"
                )));
            }
            total_size = total_size.saturating_add(bytes.len() as u64);
            ordered_chunks.push(Ok(bytes.clone()));
        }

        let put_input = PutObjectInput {
            bucket_uuid: session.bucket_uuid,
            bucket_name: session.bucket_name,
            key: session.key,
            content_type: session.content_type,
            user_metadata: session.user_metadata,
            storage_class: session.storage_class,
            preconditions: ConditionalPreconditions {
                if_none_match_star,
                if_match_etag: None,
            },
            retention: session.retention,
            expected_size_bytes: total_size,
            coalesce_small_objects: false,
        };
        let out = self
            .put_object_stream(
                caller,
                put_input,
                Box::pin(futures::stream::iter(ordered_chunks)),
            )
            .await?;

        self.multipart.write().remove(upload_id);
        Ok(out)
    }

    /// Aborts an active multipart upload and discards all staged part buffers.
    pub async fn abort_multipart_upload(
        &self,
        caller: &CallerContext,
        upload_id: &str,
    ) -> Result<bool> {
        let mut sessions = self.multipart.write();
        let Some(sess) = sessions.get(upload_id) else {
            return Err(ObjectError::NoSuchUpload(upload_id.to_string()));
        };
        if sess.tenant_uuid != caller.tenant_uuid {
            return Err(ObjectError::AccessDenied(
                "multipart upload belongs to another tenant".into(),
            ));
        }
        sessions.remove(upload_id);
        Ok(true)
    }

    /// Thaws an `ARCHIVE`-class object into Tier-0 [`CiphertextNvmeCache`] for `restore_days`
    /// and emits a Pro+ `s3:ObjectRestore:Completed` ECDSA P-256 webhook.
    pub async fn restore_archive_object(
        &self,
        caller: &CallerContext,
        bucket_uuid: Uuid,
        key: &str,
        restore_days: u32,
    ) -> Result<(bool, bool)> {
        let _qos_permit = self.qos.try_admit(caller.tenant_pk, 0)?;
        let record = self.lookup_record_for_tenant(caller.tenant_uuid, bucket_uuid, key)?;
        if record.storage_class != StorageClass::Archive {
            return Err(ObjectError::InvalidObjectState(format!(
                "object {key:?} is not in ARCHIVE storage class"
            )));
        }

        let (_, cipher) = self
            .rgw
            .get_object_range(&record.rgw_bucket, key, None)
            .await?;
        let now_ms = now_unix_ms();
        let (already_restored, _) = self
            .archive
            .thaw_into_nvme_cache(
                record.ids.object_uuid,
                &record.etag,
                &cipher,
                self.nvme_cache.as_ref(),
                restore_days,
                now_ms,
            )
            .await?;

        self.security
            .emit_event_nonblocking(
                &caller.namespace,
                ObjectEventWebhook {
                    event_id: Uuid::new_v4(),
                    event_type: "s3:ObjectRestore:Completed".to_string(),
                    tenant_uuid: caller.tenant_uuid,
                    bucket_uuid,
                    object_uuid: record.ids.object_uuid,
                    etag: record.etag,
                    storage_class: "ARCHIVE".to_string(),
                    occurred_at_unix_ms: now_ms,
                },
            )
            .await;

        Ok((true, already_restored))
    }

    fn lookup_record_for_tenant(
        &self,
        tenant_uuid: Uuid,
        bucket_uuid: Uuid,
        key: &str,
    ) -> Result<StoredObjectRecord> {
        let rec = self
            .catalog
            .read()
            .get(&(bucket_uuid, key.to_string()))
            .cloned()
            .ok_or_else(|| ObjectError::NoSuchKey(key.to_string()))?;
        if rec.ids.tenant_uuid != tenant_uuid {
            return Err(ObjectError::AccessDenied(
                "cross-tenant object access denied".into(),
            ));
        }
        Ok(rec)
    }

    async fn fetch_full_ciphertext_with_cache(&self, record: &StoredObjectRecord) -> Result<Bytes> {
        let chunk_count = record.envelope.header.chunk_count;
        let etag_u64 = etag_fingerprint(&record.etag);
        if let Some(cache) = &self.nvme_cache {
            let mut assembled = BytesMut::new();
            let mut all_hit = true;
            for idx in 0..chunk_count {
                let ck = CacheKey {
                    object_uuid: record.ids.object_uuid,
                    etag_u64,
                    chunk_idx: idx,
                };
                if let Some(frame) = cache.get_ciphertext_frame(&ck).await? {
                    assembled.extend_from_slice(&frame);
                } else {
                    all_hit = false;
                    break;
                }
            }
            if all_hit {
                return Ok(assembled.freeze());
            }
        }

        let (_, cipher) = self
            .rgw
            .get_object_range(&record.rgw_bucket, &record.key_from_catalog(self), None)
            .await?;

        if let Some(cache) = &self.nvme_cache {
            for (idx, chunk) in cipher.chunks(CIPHERTEXT_CHUNK_SIZE).enumerate() {
                let ck = CacheKey {
                    object_uuid: record.ids.object_uuid,
                    etag_u64,
                    chunk_idx: idx as u64,
                };
                cache
                    .put_ciphertext_frame(ck, Bytes::copy_from_slice(chunk))
                    .await?;
            }
        }
        Ok(cipher)
    }

    async fn fetch_range_ciphertext_with_cache(
        &self,
        record: &StoredObjectRecord,
        plan: &crate::pqc::stream_aead::CipherRangePlan,
    ) -> Result<Bytes> {
        let etag_u64 = etag_fingerprint(&record.etag);
        if let Some(cache) = &self.nvme_cache {
            let mut assembled = BytesMut::with_capacity(plan.cipher_byte_len() as usize);
            let mut all_hit = true;
            for idx in plan.first_chunk..=plan.last_chunk {
                let ck = CacheKey {
                    object_uuid: record.ids.object_uuid,
                    etag_u64,
                    chunk_idx: idx,
                };
                if let Some(frame) = cache.get_ciphertext_frame(&ck).await? {
                    assembled.extend_from_slice(&frame);
                } else {
                    all_hit = false;
                    break;
                }
            }
            if all_hit {
                return Ok(assembled.freeze());
            }
        }

        let key_name = record.key_from_catalog(self);
        let (_, cipher) = self
            .rgw
            .get_object_range(
                &record.rgw_bucket,
                &key_name,
                Some((plan.cipher_start, plan.cipher_end_exclusive)),
            )
            .await?;

        if let Some(cache) = &self.nvme_cache {
            for (offset_idx, chunk) in cipher.chunks(CIPHERTEXT_CHUNK_SIZE).enumerate() {
                let ck = CacheKey {
                    object_uuid: record.ids.object_uuid,
                    etag_u64,
                    chunk_idx: plan.first_chunk + (offset_idx as u64),
                };
                cache
                    .put_ciphertext_frame(ck, Bytes::copy_from_slice(chunk))
                    .await?;
            }
        }
        Ok(cipher)
    }
}

impl StoredObjectRecord {
    fn key_from_catalog(&self, pipeline: &ObjectPipeline) -> String {
        let map = pipeline.catalog.read();
        map.iter()
            .find(|(_, v)| v.ids.object_uuid == self.ids.object_uuid)
            .map(|((_, k), _)| k.clone())
            .unwrap_or_default()
    }
}

fn decrypt_all_chunks(codec: &ChunkedAes256GcmStream, ciphertext: &[u8]) -> Result<Bytes> {
    let mut dec = ChunkDecryptor::new(codec);
    let mut out = BytesMut::new();
    for piece in ciphertext.chunks(PLAINTEXT_CHUNK_SIZE) {
        for plain in dec.push(piece)? {
            out.extend_from_slice(&plain);
        }
    }
    let tail = dec.finish()?;
    out.extend_from_slice(&tail);
    Ok(out.freeze())
}

fn apply_plain_slice(plain: &Bytes, range: Option<(u64, Option<u64>)>) -> Result<Bytes> {
    let Some((start, maybe_end)) = range else {
        return Ok(plain.clone());
    };
    let len = plain.len() as u64;
    if len == 0 {
        return Err(ObjectError::InvalidRange("empty object".into()));
    }
    let end = maybe_end
        .unwrap_or_else(|| len.saturating_sub(1))
        .min(len.saturating_sub(1));
    if start > end {
        return Err(ObjectError::InvalidRange(format!(
            "invalid range {start}..={end}"
        )));
    }
    Ok(plain.slice(start as usize..=(end as usize)))
}

fn build_head_info(
    record: &StoredObjectRecord,
    archive_restored: bool,
    restore_expiry_unix_ms: i64,
) -> ObjectHeadInfo {
    ObjectHeadInfo {
        object_uuid: record.ids.object_uuid,
        etag: record.etag.clone(),
        version_id: record.version_id.clone(),
        content_type: record.content_type.clone(),
        content_length: record.envelope.header.plaintext_len,
        last_modified_unix_ms: record.last_modified_unix_ms,
        storage_class: record.storage_class,
        retention: record.retention,
        user_metadata: record.user_metadata.clone(),
        archive_restored,
        restore_expiry_unix_ms,
    }
}

/// Converts a proto [`ObjectLockMode`] to [`RetentionMode`].
#[must_use]
pub const fn retention_mode_from_proto(mode: i32) -> RetentionMode {
    match mode {
        x if x == ObjectLockMode::Governance as i32 => RetentionMode::Governance,
        x if x == ObjectLockMode::Compliance as i32 => RetentionMode::Compliance,
        _ => RetentionMode::None,
    }
}

/// Converts [`RetentionMode`] to a proto [`ObjectLockMode`] integer.
#[must_use]
pub const fn retention_mode_to_proto(mode: RetentionMode) -> i32 {
    match mode {
        RetentionMode::None => ObjectLockMode::Unspecified as i32,
        RetentionMode::Governance => ObjectLockMode::Governance as i32,
        RetentionMode::Compliance => ObjectLockMode::Compliance as i32,
    }
}

/// Returns the canonical S3 storage class header value.
#[must_use]
pub const fn storage_class_label(sc: StorageClass) -> &'static str {
    match sc {
        StorageClass::Archive => "ARCHIVE",
        StorageClass::Standard | StorageClass::Unspecified => "STANDARD",
    }
}

/// Returns current wall-clock Unix milliseconds.
#[must_use]
pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

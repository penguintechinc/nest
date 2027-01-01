//! Integration tests for Tier-0 Ciphertext-only NVMe cache (proving zero plaintext
//! substrings in the raw backing file and deterministic ETag eviction), SFQ QoS
//! noisy-neighbor isolation, sub-64 KiB coalescing, and `ARCHIVE` WORM/thaw lifecycle.

use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures::stream;
use nest_dataplane_proto::nest::dataplane::v1::StorageClass;
use nest_gating::{FlagProvider, TierProvider};
use nest_objects::archive::{RetentionMode, WormRetention};
use nest_objects::cache_nvme::{etag_fingerprint, CacheKey, CiphertextNvmeCache};
use nest_objects::pipeline::{
    now_unix_ms, CallerContext, ObjectPipeline, PipelineConfig, PutObjectInput,
};
use nest_objects::placement::{StaticFlagProvider, StaticTierProvider};
use nest_objects::pqc::{FakeIceBox, HybridManifestSigner};
use nest_objects::qos::{TenantPk, TenantQosLimits, TenantQosScheduler};
use nest_objects::s3_http::conditional::{ConditionalPreconditions, InMemoryRgwBackend};
use nest_objects::security_tee::SecurityTeeAndWebhooks;
use nest_objects::ObjectError;
use uuid::Uuid;

#[tokio::test]
async fn nvme_cache_stores_zero_plaintext_substrings_and_evicts_deterministically_on_etag_change() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_path = dir.path().join("tier0-ciphertext.nvme");
    let nvme_cache = Arc::new(CiphertextNvmeCache::open(&cache_path, 16).expect("open cache"));

    let flags: Arc<dyn FlagProvider> = Arc::new(StaticFlagProvider::new(true));
    let tiers: Arc<dyn TierProvider> = Arc::new(StaticTierProvider::new("enterprise"));
    let security = Arc::new(
        SecurityTeeAndWebhooks::new(None, 16, flags.clone(), tiers.clone(), None)
            .expect("security"),
    );
    let pipeline = ObjectPipeline::new(
        PipelineConfig::default(),
        Arc::new(FakeIceBox::new()),
        Arc::new(HybridManifestSigner::generate().expect("signer")),
        Arc::new(InMemoryRgwBackend::new()),
        flags,
        tiers,
        Some(nvme_cache.clone()),
        security,
    );

    let tenant_uuid = Uuid::new_v4();
    let bucket_uuid = Uuid::new_v4();
    let caller = CallerContext::tier1(tenant_uuid, TenantPk(55));
    let secret_marker = b"SUPER_SECRET_PLAINTEXT_SENTINEL_DO_NOT_LEAK_TO_NVME";
    let mut payload = Vec::new();
    for _ in 0..200 {
        payload.extend_from_slice(secret_marker);
    }

    let put1 = pipeline
        .put_object_stream(
            &caller,
            PutObjectInput {
                bucket_uuid,
                bucket_name: "vault".into(),
                key: "classified.bin".into(),
                content_type: "application/octet-stream".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Standard,
                preconditions: ConditionalPreconditions::default(),
                retention: WormRetention::default(),
                expected_size_bytes: payload.len() as u64,
                coalesce_small_objects: false,
            },
            Box::pin(stream::iter(vec![Ok(Bytes::from(payload.clone()))])),
        )
        .await
        .expect("put1");

    // Read twice: first populates NVMe ciphertext cache, second hits cache.
    let (head1, got1) = pipeline
        .get_object(&caller, bucket_uuid, "classified.bin", None, None)
        .await
        .expect("get1");
    assert_eq!(got1.as_ref(), payload.as_slice());
    let (_, got2) = pipeline
        .get_object(&caller, bucket_uuid, "classified.bin", None, None)
        .await
        .expect("get2");
    assert_eq!(got2.as_ref(), payload.as_slice());

    let (hits, _misses, _evictions, resident) = nvme_cache.stats();
    assert!(hits >= 1, "second read must hit NVMe ciphertext cache");
    assert!(resident >= 1, "cache must hold ciphertext frames");

    // Inspect raw backing file on disk -> ZERO occurrences of plaintext sentinel.
    let raw_disk_bytes = std::fs::read(&cache_path).expect("read raw cache file");
    let leak_found = raw_disk_bytes
        .windows(secret_marker.len())
        .any(|w| w == secret_marker);
    assert!(
        !leak_found,
        "raw NVMe backing file MUST contain 0 plaintext substrings"
    );

    // Overwrite key -> old object_uuid + ETag evicted deterministically.
    let updated_payload = b"updated-v2-payload".to_vec();
    let put2 = pipeline
        .put_object_stream(
            &caller,
            PutObjectInput {
                bucket_uuid,
                bucket_name: "vault".into(),
                key: "classified.bin".into(),
                content_type: "application/octet-stream".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Standard,
                preconditions: ConditionalPreconditions::default(),
                retention: WormRetention::default(),
                expected_size_bytes: updated_payload.len() as u64,
                coalesce_small_objects: false,
            },
            Box::pin(stream::iter(vec![Ok(Bytes::from(updated_payload.clone()))])),
        )
        .await
        .expect("put2");
    assert_ne!(put1.etag, put2.etag);

    let old_key = CacheKey {
        object_uuid: head1.object_uuid,
        etag_u64: etag_fingerprint(&put1.etag),
        chunk_idx: 0,
    };
    assert!(
        nvme_cache
            .get_ciphertext_frame(&old_key)
            .await
            .expect("check old key")
            .is_none(),
        "stale cached chunk must be deterministically evicted after overwrite"
    );

    let (_, got_v2) = pipeline
        .get_object(&caller, bucket_uuid, "classified.bin", None, None)
        .await
        .expect("get v2");
    assert_eq!(got_v2.as_ref(), updated_payload.as_slice());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn noisy_tenant_a_saturating_10000_iops_cannot_starve_tenant_b_p99_latency() {
    let sched = Arc::new(TenantQosScheduler::new(TenantQosLimits {
        max_iops: 500,
        burst_iops: 500,
        max_bytes_per_sec: 100 * 1024 * 1024,
        burst_bytes: 100 * 1024 * 1024,
        max_concurrent_streams: 64,
        weight: 10,
    }));

    let tenant_a = TenantPk(1000);
    let tenant_b = TenantPk(2000);

    // Hammer Tenant A with 10,000 concurrent/rapid admission attempts in background tasks.
    let sched_a = Arc::clone(&sched);
    let noisy = tokio::spawn(async move {
        let mut throttled = 0usize;
        for _ in 0..10_000 {
            if sched_a.try_admit(tenant_a, 1024).is_err() {
                throttled += 1;
            }
        }
        throttled
    });

    // Concurrently measure 100 Tenant B admissions and assert p99 < 5 ms.
    let mut latencies_us = Vec::with_capacity(100);
    for _ in 0..100 {
        let t0 = Instant::now();
        let permit = sched
            .try_admit(tenant_b, 1024)
            .expect("tenant B must not be throttled by noisy tenant A");
        latencies_us.push(t0.elapsed().as_micros());
        drop(permit);
    }
    let throttled_a = noisy.await.expect("noisy task");
    assert!(throttled_a > 9_000, "noisy tenant A must be throttled");

    latencies_us.sort_unstable();
    let p99_us = latencies_us[98];
    assert!(
        p99_us < 5_000,
        "Tenant B p99 admission latency {p99_us}us must remain < 5ms (5000us)"
    );
}

#[tokio::test]
async fn archive_worm_compliance_governance_and_small_object_coalescing() {
    let pipeline = ObjectPipeline::new_default_in_memory().expect("pipeline");
    let tenant_uuid = Uuid::new_v4();
    let bucket_uuid = Uuid::new_v4();
    let caller = CallerContext::tier1(tenant_uuid, TenantPk(77));

    // Coalesced small object (<64 KiB) roundtrips cleanly.
    let small = Bytes::from_static(b"tiny coalesced metadata record");
    pipeline
        .put_object_stream(
            &caller,
            PutObjectInput {
                bucket_uuid,
                bucket_name: "small".into(),
                key: "k-small".into(),
                content_type: "application/octet-stream".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Standard,
                preconditions: ConditionalPreconditions::default(),
                retention: WormRetention::default(),
                expected_size_bytes: small.len() as u64,
                coalesce_small_objects: true,
            },
            Box::pin(stream::iter(vec![Ok(small.clone())])),
        )
        .await
        .expect("put small");
    let (_, got_small) = pipeline
        .get_object(&caller, bucket_uuid, "k-small", None, None)
        .await
        .expect("get small");
    assert_eq!(got_small, small);

    // ARCHIVE object with COMPLIANCE retention blocks deletion even with bypass_governance=true.
    let future_ms = now_unix_ms() + 3_600_000;
    pipeline
        .put_object_stream(
            &caller,
            PutObjectInput {
                bucket_uuid,
                bucket_name: "glacier".into(),
                key: "audit-2026.log".into(),
                content_type: "text/plain".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Archive,
                preconditions: ConditionalPreconditions::default(),
                retention: WormRetention {
                    mode: RetentionMode::Compliance,
                    retain_until_unix_ms: future_ms,
                    legal_hold: false,
                },
                expected_size_bytes: 100,
                coalesce_small_objects: false,
            },
            Box::pin(stream::iter(vec![Ok(Bytes::from(
                b"immutable compliance audit log ".repeat(50),
            ))])),
        )
        .await
        .expect("put archive");

    // Unthawed read -> 403 InvalidObjectState.
    let cold_err = pipeline
        .get_object(&caller, bucket_uuid, "audit-2026.log", None, None)
        .await
        .expect_err("cold archive read must fail");
    assert!(matches!(cold_err, ObjectError::InvalidObjectState(_)));

    // Delete under COMPLIANCE retention fails even with bypass_governance=true.
    let del_err = pipeline
        .delete_object(&caller, bucket_uuid, "audit-2026.log", true)
        .await
        .expect_err("COMPLIANCE lock must block delete");
    assert!(matches!(del_err, ObjectError::RetentionLocked(_)));

    // Thaw and read back intact Zstd-9 + PQ encrypted payload.
    let (accepted, already) = pipeline
        .restore_archive_object(&caller, bucket_uuid, "audit-2026.log", 5)
        .await
        .expect("restore");
    assert!(accepted && !already);
    let (_, thawed) = pipeline
        .get_object(&caller, bucket_uuid, "audit-2026.log", None, None)
        .await
        .expect("read thawed");
    assert_eq!(
        thawed.as_ref(),
        b"immutable compliance audit log ".repeat(50).as_slice()
    );
}

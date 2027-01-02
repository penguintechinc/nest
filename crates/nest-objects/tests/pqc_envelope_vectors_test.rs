//! Negative cryptographic vector tests for hybrid `X25519 + ML-KEM-1024`,
//! 256 KiB chunked `AES-256-GCM` AAD/reordering/truncation protection,
//! `ML-DSA-65 + ECDSA P-256` manifest verification, and 10 MiB byte-range reads.

use std::sync::Arc;

use bytes::Bytes;
use nest_dataplane_proto::nest::dataplane::v1::StorageClass;
use nest_objects::archive::WormRetention;
use nest_objects::memlock::MlockPolicy;
use nest_objects::pipeline::{CallerContext, ObjectPipeline, PutObjectInput};
use nest_objects::pqc::{
    translate_byte_range, ChunkDecryptor, ChunkEncryptor, ChunkedAes256GcmStream, CompressionMode,
    FakeIceBox, HybridKem1024, HybridManifestSigner, ObjectEnvelopeHeaderV1, ObjectIds,
    CIPHERTEXT_CHUNK_SIZE, PLAINTEXT_CHUNK_SIZE,
};
use nest_objects::qos::TenantPk;
use nest_objects::s3_http::conditional::{ConditionalPreconditions, InMemoryRgwBackend};
use nest_objects::ObjectError;
use uuid::Uuid;

#[tokio::test]
async fn cross_tenant_aad_mismatch_chunk_swap_and_truncation_all_fail_loudly() {
    let icebox = FakeIceBox::new();
    let kem = HybridKem1024::new(MlockPolicy::best_effort());
    let tenant_a = Uuid::new_v4();
    let tenant_b = Uuid::new_v4();
    let bucket = Uuid::new_v4();
    let object = Uuid::new_v4();
    let ids_a = ObjectIds::new(tenant_a, bucket, object);
    let ids_b = ObjectIds::new(tenant_b, bucket, object);

    let (encap, mat_a) = kem.encapsulate(&icebox, &ids_a).await.expect("encapsulate");
    let codec_a = ChunkedAes256GcmStream::new(&mat_a.dek, mat_a.iv_salt, ids_a).expect("codec_a");

    // Build 3 chunks (~600 KiB total).
    let mut plaintext = vec![0u8; PLAINTEXT_CHUNK_SIZE * 2 + 77_777];
    for (i, b) in plaintext.iter_mut().enumerate() {
        *b = ((i * 31) & 0xFF) as u8;
    }

    let mut enc = ChunkEncryptor::new(&codec_a);
    let mut frames = enc.push(&plaintext).expect("push");
    let final_frame = enc.finish().expect("finish");
    frames.push(final_frame);
    assert_eq!(frames.len(), 3);

    // 1. Cross-tenant AAD tamper fails with IntegrityViolation.
    let wrong_aad_codec =
        ChunkedAes256GcmStream::new(&mat_a.dek, mat_a.iv_salt, ids_b).expect("wrong aad codec");
    let err = wrong_aad_codec
        .decrypt_chunk(0, false, &frames[0].1)
        .expect_err("cross-tenant AAD must fail");
    assert!(matches!(err, ObjectError::IntegrityViolation(_)));

    // 2. Swapping chunk 0 and chunk 1 fails with IntegrityViolation.
    let swap_err = codec_a
        .decrypt_chunk(0, false, &frames[1].1)
        .expect_err("swapped chunk must fail");
    assert!(matches!(swap_err, ObjectError::IntegrityViolation(_)));
    let swap_err2 = codec_a
        .decrypt_chunk(1, false, &frames[0].1)
        .expect_err("swapped chunk 1 must fail");
    assert!(matches!(swap_err2, ObjectError::IntegrityViolation(_)));

    // 3. Truncation (dropping the final chunk so chunk 1 with is_final=0 is treated as EOF) fails.
    let mut trunc_dec = ChunkDecryptor::new(&codec_a);
    let p0 = trunc_dec.push(&frames[0].1).expect("push frame 0");
    assert!(p0.is_empty());
    let p1 = trunc_dec.push(&frames[1].1).expect("push frame 1");
    assert_eq!(p1.len(), 1);
    let trunc_err = trunc_dec
        .finish()
        .expect_err("truncated stream missing is_final=1 must fail");
    assert!(matches!(trunc_err, ObjectError::IntegrityViolation(_)));

    // 4. Hybrid manifest signature (ECDSA P-256 + ML-DSA-65) verifies intact header and fails tampered.
    let signer = HybridManifestSigner::generate().expect("signer");
    let header = ObjectEnvelopeHeaderV1::new(
        ids_a,
        encap,
        plaintext.len() as u64,
        plaintext.len() as u64,
        frames.iter().map(|(_, f)| f.len() as u64).sum(),
        frames.len() as u64,
        "STANDARD",
        CompressionMode::None,
        "00".repeat(48),
        1_700_000_000_000,
    );
    let sig = signer.sign_header(&header).expect("sign");
    signer.verify_header(&header, &sig).expect("verify ok");
    let mut bad_header = header;
    bad_header.ids.tenant_uuid = tenant_b;
    assert!(matches!(
        signer.verify_header(&bad_header, &sig),
        Err(ObjectError::IntegrityViolation(_))
    ));
}

#[tokio::test]
async fn ten_mib_byte_range_read_fetches_only_intersecting_chunks_and_matches_plaintext() {
    let rgw = Arc::new(InMemoryRgwBackend::new());
    let pipeline = ObjectPipeline::new_in_memory(rgw.clone()).expect("pipeline");
    let tenant_uuid = Uuid::new_v4();
    let bucket_uuid = Uuid::new_v4();
    let caller = CallerContext::tier1(tenant_uuid, TenantPk(7));

    // Create deterministic 10 MiB payload.
    let total_len: usize = 10 * 1024 * 1024;
    let mut payload = vec![0u8; total_len];
    for (i, b) in payload.iter_mut().enumerate() {
        *b = ((i.wrapping_mul(131) ^ (i >> 8)) & 0xFF) as u8;
    }

    let chunks: Vec<_> = payload
        .chunks(256 * 1024)
        .map(|s| Ok(Bytes::copy_from_slice(s)))
        .collect();
    let put_out = pipeline
        .put_object_stream(
            &caller,
            PutObjectInput {
                bucket_uuid,
                bucket_name: "lake".into(),
                key: "orders/part-0000.parquet".into(),
                content_type: "application/octet-stream".into(),
                user_metadata: Default::default(),
                storage_class: StorageClass::Standard,
                preconditions: ConditionalPreconditions::default(),
                retention: WormRetention::default(),
                expected_size_bytes: total_len as u64,
                coalesce_small_objects: false,
            },
            Box::pin(futures::stream::iter(chunks)),
        )
        .await
        .expect("put 10 MiB object");
    assert_eq!(put_out.bytes_written, total_len as u64);

    // Case A: [1_000_000..1_016_384] lies strictly inside chunk 3 (786_432..1_048_576) -> 1 chunk (262_160 B).
    let plan_single = translate_byte_range(1_000_000, 1_016_384, total_len as u64).expect("plan");
    assert_eq!(plan_single.chunk_count(), 1);
    assert_eq!(plan_single.cipher_byte_len(), CIPHERTEXT_CHUNK_SIZE as u64);

    let before_bytes_a = rgw.range_fetch_bytes();
    let (_, slice_a) = pipeline
        .get_object(
            &caller,
            bucket_uuid,
            "orders/part-0000.parquet",
            Some((1_000_000, Some(1_016_383))),
            None,
        )
        .await
        .expect("range read A");
    assert_eq!(
        rgw.range_fetch_bytes() - before_bytes_a,
        CIPHERTEXT_CHUNK_SIZE as u64
    );
    assert_eq!(slice_a.as_ref(), &payload[1_000_000..1_016_384]);

    // Case B: [1_040_000..1_056_384] (16 KiB crossing the 1 MiB chunk boundary 1_048_576)
    // fetches EXACTLY 2 chunks (524,320 B) from RGW and matches plaintext byte-for-byte.
    let plan_two = translate_byte_range(1_040_000, 1_056_384, total_len as u64).expect("plan 2");
    assert_eq!(plan_two.chunk_count(), 2);
    assert_eq!(plan_two.cipher_byte_len(), 524_320);

    let before_bytes_b = rgw.range_fetch_bytes();
    let (_, slice_b) = pipeline
        .get_object(
            &caller,
            bucket_uuid,
            "orders/part-0000.parquet",
            Some((1_040_000, Some(1_056_383))),
            None,
        )
        .await
        .expect("range read B");
    assert_eq!(rgw.range_fetch_bytes() - before_bytes_b, 524_320);
    assert_eq!(slice_b.as_ref(), &payload[1_040_000..1_056_384]);
}

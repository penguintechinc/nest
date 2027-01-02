//! Property tests for order-preserving `KeyCodec` across 10,000 random keys
//! and deterministic tests for the 64-shard K8s `LeaseShardRing`.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::Arc;

use nest_widecolumn::{
    hash_partition_to_shard, shard_lease_name, CanonicalDecimal, InMemoryLeaseStore, KeyCodec,
    KeyNamespace, KeyScalar, LeaseRingConfig, LeaseShardRing, ShardRoute, TablePk, TenantPk,
    WideColumnError, DEFAULT_VIRTUAL_SHARDS,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

#[test]
fn key_codec_preserves_order_across_10000_random_numeric_string_and_binary_keys() {
    let mut rng = StdRng::seed_from_u64(0x5EED_2026_1224);
    let table_pk = TablePk(42);
    let shared_pk = KeyScalar::String("tenant-partition-alpha".to_string());

    // 1. 4,000 random decimal numbers spanning negatives, zero, tiny fractions, large integers, scientific notation.
    let mut num_keys: Vec<(CanonicalDecimal, KeyScalar, Vec<u8>)> = Vec::with_capacity(4_000);
    let edge_nums = [
        "-1e20",
        "-999999999999.9999",
        "-100",
        "-10",
        "-9.5",
        "-1.3",
        "-1.23",
        "-1.20001",
        "-1.2",
        "-0.0001",
        "-0.0",
        "0",
        "0.0000",
        "0.0001",
        "1.2",
        "1.20001",
        "1.23",
        "1.3",
        "9.5",
        "10",
        "100",
        "999999999999.9999",
        "1e20",
    ];
    for s in edge_nums {
        let sk = KeyScalar::Number(s.to_string());
        let dec = CanonicalDecimal::parse(s).expect("parse edge decimal");
        let enc = KeyCodec::encode_primary_key(table_pk, &shared_pk, Some(&sk)).expect("encode");
        let dec_pk = KeyCodec::decode_primary_key(&enc).expect("decode");
        assert_eq!(dec_pk.table_pk, table_pk);
        assert_eq!(dec_pk.partition_key, shared_pk);
        let decoded_num = match dec_pk.sort_key.expect("sk") {
            KeyScalar::Number(n) => CanonicalDecimal::parse(&n).expect("reparse"),
            other => panic!("expected Number, got {other:?}"),
        };
        assert_eq!(decoded_num.cmp_numeric(&dec), Ordering::Equal);
        num_keys.push((dec, sk, enc));
    }

    while num_keys.len() < 4_000 {
        let neg: bool = rng.random_bool(0.5);
        let int_part: u64 = rng.random_range(0..1_000_000);
        let frac_digits: usize = rng.random_range(0..8);
        let exp: i32 = rng.random_range(-12..=12);
        let mut s = String::new();
        if neg {
            s.push('-');
        }
        s.push_str(&int_part.to_string());
        if frac_digits > 0 {
            s.push('.');
            for _ in 0..frac_digits {
                let d: u8 = rng.random_range(0..10);
                s.push(char::from(b'0' + d));
            }
        }
        if rng.random_bool(0.25) {
            s.push('e');
            s.push_str(&exp.to_string());
        }
        let dec = CanonicalDecimal::parse(&s).expect("parse random decimal");
        let sk = KeyScalar::Number(s);
        let enc = KeyCodec::encode_primary_key(table_pk, &shared_pk, Some(&sk)).expect("encode");
        num_keys.push((dec, sk, enc));
    }

    num_keys.sort_by(|a, b| a.2.cmp(&b.2));
    for w in num_keys.windows(2) {
        let ord_dec = w[0].0.cmp_numeric(&w[1].0);
        let ord_bytes = w[0].2.cmp(&w[1].2);
        assert_eq!(
            ord_bytes, ord_dec,
            "numeric sort order mismatch between {:?} and {:?}",
            w[0].1, w[1].1
        );
    }

    // 2. 3,000 random variable-length UTF-8 strings (including embedded NUL bytes and unicode).
    let mut str_keys: Vec<(String, Vec<u8>)> = Vec::with_capacity(3_000);
    for edge in [
        "", "\0", "\0\0", "\0\x01", "\x01", "a", "a\0", "a\0b", "ab", "b", "α", "β",
    ] {
        let sk = KeyScalar::String(edge.to_string());
        let enc = KeyCodec::encode_primary_key(table_pk, &shared_pk, Some(&sk)).expect("encode");
        let dec = KeyCodec::decode_primary_key(&enc).expect("decode");
        assert_eq!(dec.sort_key, Some(sk));
        str_keys.push((edge.to_string(), enc));
    }
    let alphabet = ['a', 'b', 'c', '\0', '0', '9', '/', '_', 'é', 'λ'];
    while str_keys.len() < 3_000 {
        let len = rng.random_range(0..24);
        let mut s = String::with_capacity(len);
        for _ in 0..len {
            let idx = rng.random_range(0..alphabet.len());
            s.push(alphabet[idx]);
        }
        let sk = KeyScalar::String(s.clone());
        let enc = KeyCodec::encode_primary_key(table_pk, &shared_pk, Some(&sk)).expect("encode");
        str_keys.push((s, enc));
    }
    str_keys.sort_by(|a, b| a.1.cmp(&b.1));
    for w in str_keys.windows(2) {
        assert_eq!(
            w[0].1.cmp(&w[1].1),
            w[0].0.as_bytes().cmp(w[1].0.as_bytes()),
            "string sort order mismatch between {:?} and {:?}",
            w[0].0,
            w[1].0
        );
    }

    // 3. 3,000 random binary keys (including 0x00 and 0xFF heavy edge cases).
    let mut bin_keys: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(3_000);
    for edge in [
        vec![],
        vec![0x00],
        vec![0x00, 0x00],
        vec![0x00, 0x01],
        vec![0x00, 0xFE],
        vec![0x00, 0xFF],
        vec![0x01],
        vec![0xFF],
    ] {
        let sk = KeyScalar::Binary(edge.clone());
        let enc = KeyCodec::encode_primary_key(table_pk, &shared_pk, Some(&sk)).expect("encode");
        let dec = KeyCodec::decode_primary_key(&enc).expect("decode");
        assert_eq!(dec.sort_key, Some(sk));
        bin_keys.push((edge, enc));
    }
    while bin_keys.len() < 3_000 {
        let len = rng.random_range(0..20);
        let mut bytes = Vec::with_capacity(len);
        for _ in 0..len {
            let b = match rng.random_range(0..6u8) {
                0 => 0x00,
                1 => 0xFF,
                2 => 0x01,
                _ => rng.random::<u8>(),
            };
            bytes.push(b);
        }
        let sk = KeyScalar::Binary(bytes.clone());
        let enc = KeyCodec::encode_primary_key(table_pk, &shared_pk, Some(&sk)).expect("encode");
        bin_keys.push((bytes, enc));
    }
    bin_keys.sort_by(|a, b| a.1.cmp(&b.1));
    for w in bin_keys.windows(2) {
        assert_eq!(
            w[0].1.cmp(&w[1].1),
            w[0].0.cmp(&w[1].0),
            "binary sort order mismatch"
        );
    }

    assert_eq!(num_keys.len() + str_keys.len() + bin_keys.len(), 10_000);
}

#[test]
fn f64_order_preserving_and_index_key_prefixes_are_consistent() {
    let mut rng = StdRng::seed_from_u64(0xF64_9999);
    let mut vals: Vec<f64> = vec![
        f64::NEG_INFINITY,
        -1e100,
        -1.5,
        -f64::MIN_POSITIVE,
        -0.0,
        0.0,
        f64::MIN_POSITIVE,
        1.5,
        1e100,
        f64::INFINITY,
    ];
    for _ in 0..1_000 {
        vals.push(rng.random_range(-1e12..1e12));
    }
    let mut encoded: Vec<(f64, [u8; 8])> = vals
        .into_iter()
        .map(|v| (v, KeyCodec::encode_f64_order_preserving(v).expect("f64")))
        .collect();
    encoded.sort_by_key(|a| a.1);
    for w in encoded.windows(2) {
        let ord = w[0].0.total_cmp(&w[1].0);
        if w[0].0 == 0.0 && w[1].0 == 0.0 {
            assert_eq!(w[0].1, w[1].1);
        } else {
            assert_eq!(w[0].1.cmp(&w[1].1), ord);
        }
    }
    assert!(KeyCodec::encode_f64_order_preserving(f64::NAN).is_err());
    assert!(KeyScalar::from_f64(f64::INFINITY).is_err());
    assert_eq!(
        KeyScalar::from_f64(-0.0).expect("zero"),
        KeyScalar::Number("0".to_string())
    );

    // Index key prefix covers encoded index key cleanly.
    let pk = KeyScalar::String("p1".into());
    let sk = KeyScalar::Number("10".into());
    let idx_prefix =
        KeyCodec::encode_index_partition_prefix(KeyNamespace::GlobalIndex, TablePk(7), 2, &pk)
            .expect("prefix");
    let idx_sk_prefix =
        KeyCodec::encode_index_sort_key_prefix(KeyNamespace::GlobalIndex, TablePk(7), 2, &pk, &sk)
            .expect("sk prefix");
    let full = KeyCodec::encode_index_key(
        KeyNamespace::GlobalIndex,
        TablePk(7),
        2,
        &pk,
        Some(&sk),
        &pk,
        None,
    )
    .expect("full");
    assert!(full.starts_with(&idx_prefix));
    assert!(full.starts_with(&idx_sk_prefix));
    let end = KeyCodec::prefix_exclusive_end(&idx_prefix).expect("end");
    assert!(full < end);
    assert_eq!(KeyCodec::prefix_exclusive_end(&[0xFF, 0xFF]), None);
}

#[tokio::test]
async fn lease_shard_ring_claims_routes_renews_and_fails_over_on_expiry() {
    assert_eq!(shard_lease_name(0), "nest-widecolumn-shard-00");
    assert_eq!(shard_lease_name(63), "nest-widecolumn-shard-63");

    // Verify xxh3_64 hits all 64 virtual shards uniformly across 10,000 keys.
    let mut hit_shards = HashSet::new();
    for i in 0..10_000u64 {
        let shard = hash_partition_to_shard(
            TenantPk(1),
            format!("pk-{i}").as_bytes(),
            DEFAULT_VIRTUAL_SHARDS,
        );
        assert!(shard < DEFAULT_VIRTUAL_SHARDS);
        hit_shards.insert(shard);
    }
    assert_eq!(hit_shards.len(), usize::from(DEFAULT_VIRTUAL_SHARDS));

    let store = Arc::new(InMemoryLeaseStore::new());
    let pod_a = LeaseShardRing::new(
        LeaseRingConfig::new("nest", "widecolumn-pod-a", "http://10.0.0.11:50051"),
        Arc::clone(&store) as Arc<dyn nest_widecolumn::LeaseStore>,
    );
    let pod_b = LeaseShardRing::new(
        LeaseRingConfig::new("nest", "widecolumn-pod-b", "http://10.0.0.12:50051"),
        Arc::clone(&store) as Arc<dyn nest_widecolumn::LeaseStore>,
    );

    let tenant = TenantPk(99);
    let pk = b"customer-42";
    let shard = pod_a.shard_for(tenant, pk);
    let t0 = 1_700_000_000_000i64;

    // Pod A acquires the shard Lease; Pod B cannot steal while active.
    assert!(pod_a.try_claim_shard_at(shard, t0).await.expect("claim a"));
    assert!(!pod_b
        .try_claim_shard_at(shard, t0 + 4_000)
        .await
        .expect("claim b blocked"));

    // Pod A routes locally; Pod B sees Peer route and returns ShardMoved hint.
    assert_eq!(
        pod_a
            .route_partition_at(tenant, pk, t0 + 4_000)
            .await
            .expect("route a"),
        ShardRoute::Local { shard_id: shard }
    );
    assert_eq!(
        pod_b
            .route_partition_at(tenant, pk, t0 + 4_000)
            .await
            .expect("route b"),
        ShardRoute::Peer {
            shard_id: shard,
            owner_identity: "widecolumn-pod-a".to_string(),
            owner_endpoint: "http://10.0.0.11:50051".to_string(),
        }
    );

    // Refresh ring on Pod B sees active lease.
    assert_eq!(pod_b.refresh_ring().await.expect("refresh"), 1);

    // After leaseDurationSeconds (10s) expires without Pod A renewal, Pod B takes over.
    assert!(pod_b
        .try_claim_shard_at(shard, t0 + 11_000)
        .await
        .expect("pod b takeover"));
    assert_eq!(pod_b.owned_shards(), vec![shard]);

    // Stale Pod A attempts renewal and detects lost Lease!
    let lost = pod_a.renew_owned_at(t0 + 12_000).await.expect("renew a");
    assert_eq!(lost, vec![shard]);
    assert!(pod_a.owned_shards().is_empty());

    // Now Pod A routes to Pod B (ShardMoved via ensure_local_or_moved using current time).
    assert!(pod_b.try_claim_shard(shard).await.expect("claim now"));
    let err = pod_a
        .ensure_local_or_moved(tenant, pk)
        .await
        .expect_err("pod a must return ShardMoved");
    assert!(matches!(
        err,
        WideColumnError::ShardMoved {
            shard_id,
            ref owner_endpoint
        } if shard_id == shard && owner_endpoint == "http://10.0.0.12:50051"
    ));

    // Releasing shard clears ownership cleanly.
    pod_b.release_shard(shard).await.expect("release");
    assert!(pod_b.owned_shards().is_empty());
}

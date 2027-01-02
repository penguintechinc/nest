//! `nest-widecolumn`: Zero-disk disaggregated wide-column / DynamoDB-compatible
//! LSM engine backed by `SlateDB` over `nest-objects` (`If-None-Match: *` writer
//! fencing), K8s `Lease` consistent-hash shard ring, OCC multi-item transactions,
//! Tonic `WideColumnService`, and clean-room `DynamoDB_20120810` HTTP/JSON.

#![forbid(unsafe_code)]

pub mod dynamodb_json;
pub mod engine;
pub mod erasure;
pub mod error;
pub mod expressions;
pub mod grpc_service;
pub mod indexes;
pub mod key_codec;
pub mod shard_ring;
pub mod transactions;

pub use dynamodb_json::{
    build_signed_dynamodb_headers, sign_dynamodb_request, start_dynamodb_server,
    verify_sigv4_request, DynamoDbCredential, DynamoDbCredentialStore, DynamoDbJsonHandler,
    DynamoDbTestServer, DYNAMODB_CONTENT_TYPE, DYNAMODB_TARGET_PREFIX,
};
pub use engine::{
    build_nest_objects_s3_store, NvmeSstCacheStore, ShardEngineConfig, WideColumnShardEngine,
    DEFAULT_L1_RAM_CACHE_BYTES, DEFAULT_L2_NVME_CACHE_BYTES, DEFAULT_NVME_CACHE_DIR,
    DEFAULT_OBJECTS_ENDPOINT,
};
pub use erasure::{
    default_subject_key_prefix, default_tenant_key_prefix, prefix_end_bound, ErasureTier,
    InMemoryKeyShredder, KeyShredder, TenantCryptoShredReport, WideColumnEraser,
    WideColumnErasureReport, WideColumnErasureRequest,
};
pub use error::{CancellationReason, Result, WideColumnError};
pub use expressions::{
    apply_projection, apply_update, decimal_add, decimal_sub, evaluate_condition,
    parse_condition_expression, parse_key_condition, parse_update_expression, AttrPath, AttrValue,
    CompOp, ConditionExpr, ExpressionContext, Item, Operand, ParsedKeyCondition, PathSegment,
    SetValueExpr, SortKeyCondition, UpdateAction, UpdateExpr,
};
pub use grpc_service::{WideColumnGrpcService, WIDECOLUMN_GATE_CATEGORY};
pub use indexes::{
    append_lsi_mutations, current_unix_secs, encode_index_entry_key, is_item_expired,
    project_index_item, sweep_expired_items, GsiProjectionEvent, GsiProjectionQueue, IndexKind,
    IndexProjection, ScalarType, SecondaryIndexDef, StoredRecord, TableSchema, TtlConfig,
};
pub use key_codec::{
    CanonicalDecimal, DecodedPrimaryKey, KeyCodec, KeyNamespace, KeyScalar, TablePk,
};
pub use shard_ring::{
    hash_partition_to_shard, shard_lease_name, InMemoryLeaseStore, KubeLeaseStore, LeaseRecord,
    LeaseRingConfig, LeaseShardRing, LeaseStore, ShardRoute, TenantPk, DEFAULT_LEASE_DURATION_SECS,
    DEFAULT_RENEW_DEADLINE_SECS, DEFAULT_VIRTUAL_SHARDS, SHARD_ENDPOINT_ANNOTATION,
};
pub use transactions::{
    BatchWriteOp, DeleteItemParams, GetItemParams, HlcClock, OccTransactionCoordinator,
    PutItemParams, QueryPage, QueryParams, ScanParams, TransactGetOp, TransactOp, UpdateItemParams,
};

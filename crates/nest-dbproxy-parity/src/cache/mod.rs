//! Distributed Valkey 8 query-result cache with tag-based atomic Lua invalidation
//! and graceful degradation on cache outage.

pub mod valkey_store;

pub use valkey_store::{
    build_query_cache_key, build_table_tag_key, encode_resp3_command, parse_resp3_reply,
    CachedQueryResult, QueryCacheBypassReason, Resp3ValkeyClient, SharedValkeyFake, ValkeyBackend,
    ValkeyCacheConfig, ValkeyQueryCacheStore, CHANNEL_QCACHE_INVALIDATE, DEFAULT_RYW_WINDOW_MS,
    LUA_INVALIDATE_TAG_SCRIPT,
};

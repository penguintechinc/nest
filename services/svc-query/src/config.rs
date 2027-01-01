//! Environment-driven configuration for `svc-query`.
//! Resolves owned analytics resource types, PQ-TLS S3 endpoint, Iceberg REST
//! catalog URI, TLS trust-store path, and Trino container image reference.

use std::collections::BTreeSet;

use crate::error::{Error, Result};

/// Default analytics resource types reconciled by `svc-query`.
pub const DEFAULT_OWNED_TYPES: [&str; 5] = [
    "warehouse/trino",
    "warehouse/duckdb",
    "lakehouse/iceberg",
    "clickhouse",
    "search",
];

/// Default PQ-TLS S3 endpoint served by `nest-db-proxy` (`nest-objects`).
pub const DEFAULT_DB_PROXY_S3_ENDPOINT: &str = "https://nest-db-proxy.nest.svc.cluster.local:9000";

/// Default PQ-TLS PKCS12 trust-store mount path inside Trino pods.
pub const DEFAULT_TLS_TRUSTSTORE_PATH: &str = "/etc/nest-tls/ca.p12";

/// Default internal gRPC endpoint for stateless DuckDB/lake queries.
pub const DEFAULT_DB_PROXY_GRPC_ENDPOINT: &str =
    "grpc://nest-db-proxy.nest.svc.cluster.local:50051";

/// Default digest-pinned Trino container image for reconciled clusters.
pub const DEFAULT_TRINO_IMAGE: &str =
    "trinodb/trino:476@sha256:0000000000000000000000000000000000000000000000000000000000000476";

/// Default namespace for leader election leases and shared pools.
pub const DEFAULT_NAMESPACE: &str = "nest";

/// Process configuration resolved from environment variables at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Analytics resource types owned by this controller.
    pub owned_types: BTreeSet<String>,
    /// HTTPS S3 endpoint for `nest-objects` (`nest-db-proxy:9000`).
    pub s3_endpoint: String,
    /// PKCS12 CA trust-store path mounted into Trino containers.
    pub tls_truststore_path: String,
    /// Internal gRPC endpoint advertised for stateless `warehouse/duckdb` slices.
    pub db_proxy_grpc_endpoint: String,
    /// Trino container image reference (must be digest-pinned or explicit).
    pub trino_image: String,
    /// Controller namespace.
    pub namespace: String,
}

impl Config {
    /// Resolves configuration from an injectable lookup function so unit tests
    /// never mutate global process environment variables.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let owned_raw = get("NEST_RUST_OWNED_TYPES")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let owned_types: BTreeSet<String> = match owned_raw {
            Some(raw) => raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            None => DEFAULT_OWNED_TYPES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };

        let s3_endpoint = get("NEST_DB_PROXY_S3_ENDPOINT")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_DB_PROXY_S3_ENDPOINT.to_string());
        if !s3_endpoint.starts_with("https://") {
            return Err(Error::Config(format!(
                "NEST_DB_PROXY_S3_ENDPOINT={s3_endpoint:?} must use https:// (PQ-TLS required)"
            )));
        }

        let tls_truststore_path = get("NEST_TLS_TRUSTSTORE_PATH")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_TLS_TRUSTSTORE_PATH.to_string());
        if !tls_truststore_path.starts_with('/') {
            return Err(Error::Config(format!(
                "NEST_TLS_TRUSTSTORE_PATH={tls_truststore_path:?} must be an absolute path"
            )));
        }

        let db_proxy_grpc_endpoint = get("NEST_DB_PROXY_GRPC_ENDPOINT")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_DB_PROXY_GRPC_ENDPOINT.to_string());

        let trino_image = get("NEST_TRINO_IMAGE")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_TRINO_IMAGE.to_string());

        let namespace = get("NEST_NAMESPACE")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_NAMESPACE.to_string());

        Ok(Self {
            owned_types,
            s3_endpoint,
            tls_truststore_path,
            db_proxy_grpc_endpoint,
            trino_image,
            namespace,
        })
    }

    /// Returns `true` when this controller owns the given `DataResource` type.
    pub fn owns_type(&self, ty: &str) -> bool {
        self.owned_types.contains(ty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn defaults_include_all_five_analytics_types_and_pq_tls_s3() {
        let cfg = Config::from_lookup(|_| None).expect("default config");
        for ty in DEFAULT_OWNED_TYPES {
            assert!(cfg.owns_type(ty), "missing default owned type {ty}");
        }
        assert!(!cfg.owns_type("postgres"));
        assert_eq!(cfg.s3_endpoint, DEFAULT_DB_PROXY_S3_ENDPOINT);
        assert_eq!(cfg.tls_truststore_path, DEFAULT_TLS_TRUSTSTORE_PATH);
        assert_eq!(cfg.namespace, DEFAULT_NAMESPACE);
    }

    #[test]
    fn rejects_plaintext_http_s3_endpoint_and_relative_truststore() {
        let err = Config::from_lookup(|k| {
            (k == "NEST_DB_PROXY_S3_ENDPOINT").then(|| "http://insecure:9000".into())
        })
        .expect_err("http S3 endpoint must fail");
        assert!(err.is_permanent());

        let err = Config::from_lookup(|k| {
            (k == "NEST_TLS_TRUSTSTORE_PATH").then(|| "relative/ca.p12".into())
        })
        .expect_err("relative truststore must fail");
        assert!(err.is_permanent());
    }

    #[test]
    fn custom_overrides_parse_cleanly() {
        let env: HashMap<&str, &str> = [
            ("NEST_RUST_OWNED_TYPES", "warehouse/trino, warehouse/duckdb"),
            ("NEST_DB_PROXY_S3_ENDPOINT", "https://proxy.internal:9000"),
            ("NEST_TLS_TRUSTSTORE_PATH", "/etc/tls/custom.p12"),
            ("NEST_DB_PROXY_GRPC_ENDPOINT", "grpc://proxy.internal:50051"),
            ("NEST_TRINO_IMAGE", "trinodb/trino:476@sha256:abcd"),
            ("NEST_NAMESPACE", "nest-prod"),
        ]
        .into();
        let cfg = Config::from_lookup(|k| env.get(k).map(|v| (*v).to_string())).expect("overrides");
        assert_eq!(cfg.owned_types.len(), 2);
        assert!(cfg.owns_type("warehouse/trino"));
        assert!(cfg.owns_type("warehouse/duckdb"));
        assert!(!cfg.owns_type("search"));
        assert_eq!(cfg.s3_endpoint, "https://proxy.internal:9000");
        assert_eq!(cfg.tls_truststore_path, "/etc/tls/custom.p12");
        assert_eq!(cfg.db_proxy_grpc_endpoint, "grpc://proxy.internal:50051");
        assert_eq!(cfg.trino_image, "trinodb/trino:476@sha256:abcd");
        assert_eq!(cfg.namespace, "nest-prod");
    }
}

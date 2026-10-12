//! Environment-driven configuration for `svc-storage`, including the
//! configurable Ceph RGW store/namespace/endpoint (defaults match the Go
//! controller's hardcoded literal byte-for-byte).

use std::collections::BTreeSet;
use std::time::Duration;

use crate::error::{Error, Result};

const DEFAULT_RGW_STORE: &str = "nest-rgw";
const DEFAULT_RGW_NAMESPACE: &str = "rook-ceph";
const DEFAULT_LEASE_NAMESPACE: &str = "default";
const DEFAULT_PROVIDER_TIMEOUT_SECS: u64 = 5;
const DEFAULT_PROVISION_TIMEOUT_SECS: u64 = 60;
const ALLOWED_ENDPOINT_SCHEMES: [&str; 3] = ["s3", "http", "https"];

/// Ceph RGW (object store) location used to build bucket endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgwConfig {
    /// RGW store name (DNS-1123 label).
    pub store: String,
    /// Namespace hosting the RGW service (DNS-1123 label).
    pub namespace: String,
    /// Endpoint advertised on DataResource status; scheme is s3/http/https.
    pub endpoint: String,
}

/// Process configuration resolved from the environment at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Resource type keys (e.g. `filesystem`, `pvc/file`) this service owns.
    pub owned_types: BTreeSet<String>,
    /// RGW store/namespace/endpoint.
    pub rgw: RgwConfig,
    /// Namespace for the leader-election lease.
    pub lease_namespace: String,
    /// Per-call timeout for provider operations.
    pub provider_timeout: Duration,
    /// Timeout for (slow) provisioning provider operations.
    pub provision_timeout: Duration,
}

/// Returns true if `s` is a valid DNS-1123 label (lowercase alnum / `-`,
/// 1..=63 chars, starting and ending with alnum).
pub(crate) fn is_dns1123_label(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || b.len() > 63 {
        return false;
    }
    let alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    alnum(b[0]) && alnum(b[b.len() - 1]) && b.iter().all(|&c| alnum(c) || c == b'-')
}

/// Reads a DNS-1123 label env var, falling back to `default` when unset/empty.
fn label(get: &impl Fn(&str) -> Option<String>, key: &str, default: &str) -> Result<String> {
    let v = get(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string());
    if is_dns1123_label(&v) {
        Ok(v)
    } else {
        Err(Error::Config(format!(
            "{key}={v:?} is not a valid DNS-1123 label"
        )))
    }
}

/// Reads a positive-seconds env var as a `Duration`, with a default.
fn secs(get: &impl Fn(&str) -> Option<String>, key: &str, default: u64) -> Result<Duration> {
    match get(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        None => Ok(Duration::from_secs(default)),
        Some(v) => match v.parse::<u64>() {
            Ok(n) if n > 0 => Ok(Duration::from_secs(n)),
            _ => Err(Error::Config(format!(
                "{key}={v:?} must be a positive integer"
            ))),
        },
    }
}

impl Config {
    /// Builds a `Config` from an env-style lookup function (injectable so
    /// tests need not mutate process environment). Invalid values fail loudly.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config> {
        let owned_types = get("NEST_RUST_OWNED_TYPES")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();

        let store = label(&get, "NEST_RGW_STORE", DEFAULT_RGW_STORE)?;
        let namespace = label(&get, "NEST_RGW_NAMESPACE", DEFAULT_RGW_NAMESPACE)?;
        let endpoint = match get("NEST_RGW_ENDPOINT")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            Some(e) => {
                let scheme = e.split_once("://").map(|(s, _)| s).unwrap_or("");
                if !ALLOWED_ENDPOINT_SCHEMES.contains(&scheme) {
                    return Err(Error::Config(format!(
                        "NEST_RGW_ENDPOINT={e:?} scheme must be one of s3|http|https"
                    )));
                }
                e
            }
            None => format!("s3://{store}.{namespace}.svc.cluster.local"),
        };

        let lease_namespace = get("NEST_NAMESPACE")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_LEASE_NAMESPACE.to_string());

        Ok(Config {
            owned_types,
            rgw: RgwConfig {
                store,
                namespace,
                endpoint,
            },
            lease_namespace,
            provider_timeout: secs(
                &get,
                "NEST_PROVIDER_TIMEOUT_SECS",
                DEFAULT_PROVIDER_TIMEOUT_SECS,
            )?,
            provision_timeout: secs(
                &get,
                "NEST_PROVIDER_PROVISION_TIMEOUT_SECS",
                DEFAULT_PROVISION_TIMEOUT_SECS,
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn defaults_match_go_literals() {
        let c = Config::from_lookup(|_| None).unwrap();
        assert_eq!(c.rgw.store, "nest-rgw");
        assert_eq!(c.rgw.namespace, "rook-ceph");
        assert_eq!(c.rgw.endpoint, "s3://nest-rgw.rook-ceph.svc.cluster.local");
        assert!(c.owned_types.is_empty());
        assert_eq!(c.lease_namespace, "default");
        assert_eq!(c.provider_timeout, Duration::from_secs(5));
        assert_eq!(c.provision_timeout, Duration::from_secs(60));
    }

    #[test]
    fn overrides_and_owned_types_parse() {
        let env: HashMap<&str, &str> = [
            ("NEST_RGW_STORE", "my-store"),
            ("NEST_RGW_NAMESPACE", "ceph"),
            ("NEST_RUST_OWNED_TYPES", " filesystem , ,pvc/file,"),
        ]
        .into();
        let c = Config::from_lookup(|k| env.get(k).map(|s| s.to_string())).unwrap();
        assert_eq!(c.rgw.endpoint, "s3://my-store.ceph.svc.cluster.local");
        assert_eq!(
            c.owned_types,
            ["filesystem", "pvc/file"]
                .iter()
                .map(|s| s.to_string())
                .collect()
        );
    }

    #[test]
    fn rejects_bad_scheme_and_bad_dns_label() {
        assert!(
            Config::from_lookup(|k| (k == "NEST_RGW_ENDPOINT").then(|| "ftp://x".into())).is_err()
        );
        assert!(
            Config::from_lookup(|k| (k == "NEST_RGW_STORE").then(|| "Bad_Name".into())).is_err()
        );
    }

    #[test]
    fn explicit_endpoint_and_timeouts_parse() {
        let env: HashMap<&str, &str> = [
            ("NEST_RGW_ENDPOINT", "https://rgw.example:8443"),
            ("NEST_NAMESPACE", "nest-system"),
            ("NEST_PROVIDER_TIMEOUT_SECS", "9"),
            ("NEST_PROVIDER_PROVISION_TIMEOUT_SECS", "120"),
        ]
        .into();
        let c = Config::from_lookup(|k| env.get(k).map(|s| s.to_string())).unwrap();
        assert_eq!(c.rgw.endpoint, "https://rgw.example:8443");
        assert_eq!(c.lease_namespace, "nest-system");
        assert_eq!(c.provider_timeout, Duration::from_secs(9));
        assert_eq!(c.provision_timeout, Duration::from_secs(120));
    }

    #[test]
    fn rejects_bad_timeouts_and_schemeless_endpoint() {
        for (k, v) in [
            ("NEST_PROVIDER_TIMEOUT_SECS", "0"),
            ("NEST_PROVIDER_TIMEOUT_SECS", "abc"),
            ("NEST_PROVIDER_PROVISION_TIMEOUT_SECS", "-1"),
            ("NEST_RGW_ENDPOINT", "nest-rgw.local"),
            ("NEST_RGW_NAMESPACE", "-bad"),
            ("NEST_RGW_STORE", "a".repeat(64).leak()),
        ] {
            assert!(
                Config::from_lookup(|key| (key == k).then(|| v.to_string())).is_err(),
                "{k}={v}"
            );
        }
    }
}

//! SSRF protection for outbound webhook URLs and resolved IP addresses.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use thiserror::Error;
use url::Url;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SsrfError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("unsupported URL scheme {0:?}; https is required")]
    UnsupportedScheme(String),
    #[error("URL must include a host")]
    MissingHost,
    #[error("target IP {0} is in a restricted range")]
    RestrictedIp(IpAddr),
    #[error("DNS resolution failed for {0}: {1}")]
    DnsResolution(String, String),
}

/// Validate webhook URL syntax and scheme.
pub fn validate_url(
    raw: &str,
    allow_http: bool,
    allow_private_ips: bool,
) -> Result<Url, SsrfError> {
    let url = Url::parse(raw).map_err(|e| SsrfError::InvalidUrl(e.to_string()))?;
    match url.scheme() {
        "https" => {}
        "http" if allow_http => {}
        other => return Err(SsrfError::UnsupportedScheme(other.to_string())),
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(SsrfError::InvalidUrl(
            "userinfo in webhook URL is forbidden".to_string(),
        ));
    }
    let host = url.host_str().ok_or(SsrfError::MissingHost)?;
    let bare_host = host.trim_start_matches('[').trim_end_matches(']');
    if !allow_private_ips {
        if let Ok(ip) = bare_host.parse::<IpAddr>() {
            if is_forbidden_ip(ip) {
                return Err(SsrfError::RestrictedIp(ip));
            }
        } else if bare_host.eq_ignore_ascii_case("localhost") || bare_host.ends_with(".local") {
            return Err(SsrfError::InvalidUrl(
                "localhost and .local targets are forbidden".to_string(),
            ));
        }
    }
    Ok(url)
}

/// Resolve host via DNS and reject any restricted IP addresses.
pub async fn resolve_and_validate(
    url: &Url,
    allow_private_ips: bool,
) -> Result<Vec<SocketAddr>, SsrfError> {
    let host = url.host_str().ok_or(SsrfError::MissingHost)?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| SsrfError::InvalidUrl("unknown port".to_string()))?;

    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| SsrfError::DnsResolution(host.to_string(), e.to_string()))?
        .collect();

    if addrs.is_empty() {
        return Err(SsrfError::DnsResolution(
            host.to_string(),
            "no addresses returned".to_string(),
        ));
    }

    if !allow_private_ips {
        for addr in &addrs {
            if is_forbidden_ip(addr.ip()) {
                return Err(SsrfError::RestrictedIp(addr.ip()));
            }
        }
    }

    Ok(addrs)
}

/// Returns true if the IP address is loopback, private, link-local, metadata,
/// unspecified, multicast, or otherwise non-routable on the public internet.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_v4(mapped);
            }
            is_forbidden_v6(v6)
        }
    }
}

fn is_forbidden_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        // 100.64.0.0/10 CGNAT / shared address space
        || (octets[0] == 100 && (octets[1] & 0b1100_0000) == 64)
        // 0.0.0.0/8 "this network"
        || octets[0] == 0
}

fn is_forbidden_v6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        // Unique local addresses fc00::/7
        || (segs[0] & 0xfe00) == 0xfc00
        // Link-local fe80::/10
        || (segs[0] & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_http_by_default() {
        assert_eq!(
            validate_url("http://example.com/hook", false, false),
            Err(SsrfError::UnsupportedScheme("http".to_string()))
        );
        assert!(validate_url("http://example.com/hook", true, false).is_ok());
    }

    #[test]
    fn blocks_metadata_and_private_ips() {
        for bad in [
            "https://169.254.169.254/latest/meta-data",
            "https://127.0.0.1/hook",
            "https://10.0.0.1/hook",
            "https://172.16.0.1/hook",
            "https://192.168.1.1/hook",
            "https://[::1]/hook",
            "https://[fe80::1]/hook",
            "https://[fc00::1]/hook",
            "https://localhost/hook",
        ] {
            assert!(
                validate_url(bad, false, false).is_err(),
                "{bad} should be blocked"
            );
        }
    }

    #[test]
    fn allows_public_https_url() {
        assert!(validate_url("https://hooks.example.com/nest", false, false).is_ok());
    }
}

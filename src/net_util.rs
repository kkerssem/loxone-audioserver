//! LAN address helpers for discovery and cover-proxy URLs.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use tracing::warn;

/// TCP port for Loxone Web UI / HTTP (cover proxy, WebSocket).
pub const REMOTE_HTTP_PORT: u16 = 7091;

/// Best-effort LAN IPv4 (UDP connect trick). Returns `None` if detection fails.
pub fn local_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// Host clients should use to reach this audioserver (`--public-host` or auto-detect).
pub fn resolve_public_host(override_host: Option<String>) -> String {
    if let Some(host) = override_host {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(ip) = local_ipv4() {
        return ip.to_string();
    }
    warn!("lan IPv4 not detected; cover proxy using 127.0.0.1");
    "127.0.0.1".to_string()
}

/// Base URL for [`crate::zone_enrich::apply_cover_proxy`] (`http://host:7091`).
pub fn cover_proxy_base_url(host: &str) -> String {
    format!("http://{host}:{REMOTE_HTTP_PORT}")
}

/// The host in a `Host` header (`host[:port]`) or an `Origin` (`scheme://host[:port]`),
/// lowercase, without the port or an IPv6 address's brackets.
pub fn header_host(value: &str) -> String {
    let rest = value
        .trim()
        .split_once("://")
        .map_or(value.trim(), |(_, rest)| rest);
    let rest = rest.split('/').next().unwrap_or(rest);
    let host = match rest.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(v6),
        None => rest.rsplit_once(':').map_or(rest, |(host, _)| host),
    };
    host.to_ascii_lowercase()
}

/// Whether a `Host` or `Origin` names an IP address rather than a DNS name. A web page on the
/// internet, or one that rebinds its name to a LAN address, always has a name.
pub fn is_ip_host(value: &str) -> bool {
    header_host(value).parse::<IpAddr>().is_ok()
}

/// Whether a `Host` or `Origin` names a LAN address: private, loopback or link-local (IPv4),
/// or loopback, unique-local or link-local (IPv6). A public address is a page on the internet.
pub fn is_lan_ip_host(value: &str) -> bool {
    match header_host(value).parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        Ok(IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            ip.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
        Err(_) => false,
    }
}

/// An HTTP client whose every request times out after `timeout`. Building fails only when the
/// TLS backend cannot start, as `reqwest::Client::new` would.
pub fn http_client(timeout: std::time::Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .expect("http client")
}

/// The string at JSON `pointer`, or `""`.
pub fn json_str<'a>(value: &'a serde_json::Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_addresses_are_recognised() {
        for lan in [
            "http://192.168.1.77",
            "http://10.0.0.2:7095",
            "172.16.4.1",
            "127.0.0.1",
            "169.254.1.1",
            "[fd00::1]:80",
            "[fe80::1]",
            "[::1]",
        ] {
            assert!(is_lan_ip_host(lan), "{lan}");
        }
        for other in [
            "http://203.0.113.5",
            "8.8.8.8",
            "[2001:db8::1]",
            "audioserver",
            "null",
        ] {
            assert!(!is_lan_ip_host(other), "{other}");
        }
    }

    #[test]
    fn header_hosts_drop_scheme_port_and_brackets() {
        assert_eq!(header_host("192.168.1.10:7091"), "192.168.1.10");
        assert_eq!(header_host("http://192.168.1.10"), "192.168.1.10");
        assert_eq!(header_host("https://Evil.Example:8443/x"), "evil.example");
        assert_eq!(header_host("[fe80::1]:80"), "fe80::1");
        assert_eq!(header_host("audioserver.local"), "audioserver.local");
        assert!(is_ip_host("http://10.0.0.2:7095"));
        assert!(is_ip_host("[::1]:80"));
        assert!(!is_ip_host("http://rebind.example.com"));
        assert!(!is_ip_host("null"));
    }

    #[test]
    fn cover_proxy_base_url_includes_port() {
        assert_eq!(
            cover_proxy_base_url("192.168.1.10"),
            "http://192.168.1.10:7091"
        );
    }

    #[test]
    fn resolve_public_host_uses_override() {
        assert_eq!(
            resolve_public_host(Some("audioserver.local".into())),
            "audioserver.local"
        );
    }
}

//! Finding a speaker's UPnP renderer: an SSDP `M-SEARCH` for MediaRenderers, answered by
//! unicast, then the device description of the one on the speaker's own address.
//!
//! The GUPnP renderers (LS60, Mu-so, Beoplay M3) listen on a port that changes (e.g. 16500,
//! 35395, 50998), so it cannot be configured. Searching needs no multicast group membership:
//! the request goes to 239.255.255.250:1900 and the replies come back to our own port. A
//! Beoplay M3 in standby does not always answer one search, so a search is repeated.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tracing::debug;

use super::Renderer;

const SSDP_ADDR: &str = "239.255.255.250:1900";
const MEDIA_RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
/// How long one search listens for replies (`MX: 2` lets devices wait up to 2 s).
const SEARCH_WINDOW: Duration = Duration::from_secs(3);
/// Searches before giving up on a renderer.
const ATTEMPTS: u32 = 3;

fn m_search() -> String {
    format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: {SSDP_ADDR}\r\nMAN: \"ssdp:discover\"\r\nMX: 2\r\n\
         ST: {MEDIA_RENDERER}\r\n\r\n"
    )
}

/// The `LOCATION` header of an SSDP reply.
pub fn location(reply: &str) -> Option<String> {
    reply.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("location")
            .then(|| value.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// The host of a URL (`http://10.0.0.5:16500/x.xml` → `10.0.0.5`).
pub fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    Some(match authority.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    })
}

/// Description URLs of the MediaRenderers answering one search.
pub async fn search() -> Vec<String> {
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0").await else {
        return Vec::new();
    };
    if socket
        .send_to(m_search().as_bytes(), SSDP_ADDR)
        .await
        .is_err()
    {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut buf = [0u8; 2048];
    let until = Instant::now() + SEARCH_WINDOW;
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        match tokio::time::timeout(left, socket.recv_from(&mut buf)).await {
            Ok(Ok((n, _))) => {
                if let Some(loc) = location(&String::from_utf8_lossy(&buf[..n])) {
                    if !found.contains(&loc) {
                        found.push(loc);
                    }
                }
            }
            _ => break,
        }
    }
    found
}

/// The renderer on `host` (the speaker's control address: an IP or a name), searched for up to
/// [`ATTEMPTS`] times.
pub async fn find_renderer(http: &reqwest::Client, host: &str) -> Option<Renderer> {
    let wanted = resolve(host).await;
    for attempt in 1..=ATTEMPTS {
        for loc in search().await {
            let Some(loc_host) = url_host(&loc) else {
                continue;
            };
            if !same_host(loc_host, host, &wanted) {
                continue;
            }
            let Ok(response) = http.get(&loc).send().await else {
                continue;
            };
            let Ok(xml) = response.text().await else {
                continue;
            };
            if let Some(renderer) = Renderer::from_description(&loc, &xml) {
                debug!(host, attempt, "upnp renderer found");
                return Some(renderer);
            }
        }
    }
    debug!(host, "no upnp renderer answered");
    None
}

/// The addresses a host name stands for (an IP is itself).
async fn resolve(host: &str) -> Vec<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![ip];
    }
    tokio::net::lookup_host((host, 0))
        .await
        .map(|addrs| addrs.map(|a: SocketAddr| a.ip()).collect())
        .unwrap_or_default()
}

fn same_host(loc_host: &str, host: &str, wanted: &[IpAddr]) -> bool {
    loc_host.eq_ignore_ascii_case(host)
        || loc_host
            .parse::<IpAddr>()
            .is_ok_and(|ip| wanted.contains(&ip))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/speakers/upnp/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn replies_give_their_description_url() {
        // GUPnP spells it `Location`, the LSX `LOCATION`.
        assert_eq!(
            location(&fixture("ls60-wireless.ssdp.txt")).as_deref(),
            Some("http://10.0.0.22:16500/00000000-0000-4000-8000-000000000004.xml")
        );
        assert_eq!(
            location(&fixture("kef-lsx.ssdp.txt")).as_deref(),
            Some("http://10.0.0.21:8080/description.xml")
        );
        assert_eq!(location("HTTP/1.1 200 OK\r\nST: x\r\n"), None);
    }

    #[test]
    fn hosts_are_taken_from_urls() {
        assert_eq!(url_host("http://10.0.0.22:16500/a.xml"), Some("10.0.0.22"));
        assert_eq!(
            url_host("http://kef-lsx.local/d.xml"),
            Some("kef-lsx.local")
        );
        assert_eq!(url_host("not a url"), None);
    }

    #[test]
    fn a_renderer_matches_its_speaker_by_address_or_name() {
        let ip: IpAddr = "10.0.0.22".parse().unwrap();
        assert!(same_host("10.0.0.22", "ls60.local", &[ip]));
        assert!(same_host("ls60.local", "LS60.local", &[]));
        assert!(!same_host("10.0.0.23", "ls60.local", &[ip]));
    }

    #[test]
    fn the_search_asks_for_media_renderers() {
        let request = m_search();
        assert!(request.starts_with("M-SEARCH * HTTP/1.1\r\n"));
        assert!(request.contains("ST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n"));
        assert!(request.ends_with("\r\n\r\n"));
    }
}

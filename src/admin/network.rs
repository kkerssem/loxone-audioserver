//! Network tab: the interface, address, gateway and DNS the audioserver runs with.
//!
//! Read from Linux's `/proc` and `/sys` (the container); on other systems the fields the
//! audioserver cannot read stay empty. The IP setup itself belongs to the host (RouterOS or
//! the container runtime), so this is read-only.

use std::net::Ipv4Addr;

use serde::Serialize;

#[derive(Debug, Default, Serialize, PartialEq)]
pub(crate) struct NetworkInfo {
    pub interface: Option<String>,
    pub mac: Option<String>,
    /// `up`, `down`, … as the kernel reports it.
    pub link: Option<String>,
    pub speed_mbps: Option<u32>,
    pub ip: Option<String>,
    pub subnet_mask: Option<String>,
    pub gateway: Option<String>,
    pub dns: Vec<String>,
}

/// Read everything that is readable right now.
pub(crate) fn gather() -> NetworkInfo {
    let routes = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let resolv = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let ip = crate::net_util::local_ipv4();
    let mut info = from_texts(&routes, &resolv, ip);
    if let Some(iface) = info.interface.clone() {
        let sys = |file: &str| {
            std::fs::read_to_string(format!("/sys/class/net/{iface}/{file}"))
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        info.mac = sys("address");
        info.link = sys("operstate");
        // A virtual interface (VETH) reports -1 or nothing.
        info.speed_mbps = sys("speed")
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|v| u32::try_from(v).ok().filter(|v| *v > 0));
    }
    info
}

/// The parts that come from `/proc/net/route`, `/etc/resolv.conf` and the LAN address.
fn from_texts(routes: &str, resolv: &str, ip: Option<Ipv4Addr>) -> NetworkInfo {
    let rows = route_rows(routes);
    let default = rows.iter().find(|r| r.destination == 0 && r.mask == 0);
    let interface = default.map(|r| r.iface.clone());
    let subnet = ip.and_then(|ip| {
        let ip = u32::from(ip);
        rows.iter()
            .filter(|r| r.mask != 0 && interface.as_deref().is_none_or(|i| i == r.iface))
            .find(|r| ip & r.mask == r.destination)
    });
    NetworkInfo {
        interface,
        ip: ip.map(|ip| ip.to_string()),
        subnet_mask: subnet.map(|r| Ipv4Addr::from(r.mask).to_string()),
        gateway: default
            .filter(|r| r.gateway != 0)
            .map(|r| Ipv4Addr::from(r.gateway).to_string()),
        dns: resolv
            .lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver"))
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .collect(),
        ..Default::default()
    }
}

struct RouteRow {
    iface: String,
    destination: u32,
    gateway: u32,
    mask: u32,
}

/// `/proc/net/route` rows; addresses are hex in the kernel's (little-endian) byte order.
fn route_rows(text: &str) -> Vec<RouteRow> {
    let addr = |hex: &str| u32::from_str_radix(hex, 16).ok().map(u32::from_be);
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 8 {
                return None;
            }
            Some(RouteRow {
                iface: f[0].to_string(),
                destination: addr(f[1])?,
                gateway: addr(f[2])?,
                mask: addr(f[7])?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // A container on a VETH in 10.0.0.0/24 with the router at 10.0.0.1.
    const ROUTES: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t0100000A\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t0000000A\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0
";

    #[test]
    fn reads_the_default_route_mask_and_dns() {
        let resolv = "# generated\nnameserver 10.0.0.1\nnameserver  9.9.9.9 \nsearch home\n";
        let info = from_texts(ROUTES, resolv, Some(Ipv4Addr::new(10, 0, 0, 30)));
        assert_eq!(
            info,
            NetworkInfo {
                interface: Some("eth0".into()),
                ip: Some("10.0.0.30".into()),
                subnet_mask: Some("255.255.255.0".into()),
                gateway: Some("10.0.0.1".into()),
                dns: vec!["10.0.0.1".into(), "9.9.9.9".into()],
                ..Default::default()
            }
        );
    }

    #[test]
    fn nothing_readable_leaves_the_fields_empty() {
        assert_eq!(from_texts("", "", None), NetworkInfo::default());
    }

    #[test]
    fn an_address_outside_every_route_has_no_mask() {
        let info = from_texts(ROUTES, "", Some(Ipv4Addr::new(192, 0, 2, 5)));
        assert_eq!(info.subnet_mask, None);
        assert_eq!(info.gateway.as_deref(), Some("10.0.0.1"));
    }
}

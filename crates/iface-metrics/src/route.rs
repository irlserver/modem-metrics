//! Default-gateway-per-interface, parsed out of `/proc/net/route` and
//! `/proc/net/ipv6_route`.
//!
//! `/proc/net/route` is a fixed-column ASCII table with little-endian
//! hex IPv4 addresses. `/proc/net/ipv6_route` is whitespace-delimited
//! with 32-char hex IPv6 addresses. Containers running in user namespaces
//! sometimes don't expose either — in that case we return an empty map
//! rather than an error so the caller can still report the rest.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use tokio::fs;

const RTF_GATEWAY: u32 = 0x2;

/// Map iface-name -> default-gateway IP. IPv4 wins over IPv6 if both
/// have a default route on the same interface, which matches the
/// kernel's metric-priority ordering for typical client setups.
pub(crate) async fn default_gateways() -> std::io::Result<HashMap<String, IpAddr>> {
    let mut out = HashMap::new();

    if let Ok(text) = fs::read_to_string("/proc/net/route").await {
        for (iface, gw) in parse_v4(&text) {
            out.insert(iface, IpAddr::V4(gw));
        }
    }
    if let Ok(text) = fs::read_to_string("/proc/net/ipv6_route").await {
        for (iface, gw) in parse_v6(&text) {
            // Don't clobber an IPv4 default with an IPv6 one.
            out.entry(iface).or_insert(IpAddr::V6(gw));
        }
    }
    Ok(out)
}

fn parse_v4(text: &str) -> Vec<(String, Ipv4Addr)> {
    let mut out = Vec::new();
    // Header: Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT
    for line in text.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let Some(iface) = cols.next() else { continue };
        let Some(dest_hex) = cols.next() else { continue };
        let Some(gw_hex) = cols.next() else { continue };
        let Some(flags_hex) = cols.next() else { continue };
        // Default route: destination 0.0.0.0 with the GATEWAY flag set.
        if dest_hex != "00000000" {
            continue;
        }
        let Ok(flags) = u32::from_str_radix(flags_hex, 16) else { continue };
        if flags & RTF_GATEWAY == 0 {
            continue;
        }
        // Gateway is little-endian hex u32.
        if let Ok(n) = u32::from_str_radix(gw_hex, 16) {
            let bytes = n.to_le_bytes();
            out.push((iface.to_string(), Ipv4Addr::from(bytes)));
        }
    }
    out
}

fn parse_v6(text: &str) -> Vec<(String, Ipv6Addr)> {
    // Columns: dst dst_prefix src src_prefix next_hop metric refcnt use flags iface
    let mut out = Vec::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 10 {
            continue;
        }
        // Default route = destination prefix 0.
        if cols[1] != "00" {
            continue;
        }
        let Ok(next_hop) = parse_v6_hex(cols[4]) else { continue };
        // ::/0 with no actual gateway is on-link only — skip those.
        if next_hop.is_unspecified() {
            continue;
        }
        out.push((cols[9].to_string(), next_hop));
    }
    out
}

fn parse_v6_hex(s: &str) -> Result<Ipv6Addr, &'static str> {
    if s.len() != 32 {
        return Err("not 32 hex chars");
    }
    let mut bytes = [0u8; 16];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| "bad hex")?;
    }
    Ok(Ipv6Addr::from(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_route_with_gateway_flag() {
        // Real-world /proc/net/route: wlan0 default 192.168.1.1 with GATEWAY flag.
        // 192.168.1.1 in little-endian hex = 0101A8C0.
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                    wlan0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n";
        let v = parse_v4(text);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "wlan0");
        assert_eq!(v[0].1, Ipv4Addr::new(192, 168, 1, 1));
    }

    #[test]
    fn skips_non_default_routes() {
        // Non-zero destination = subnet route, not default.
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                    eth0\t0000A8C0\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n";
        assert!(parse_v4(text).is_empty());
    }

    #[test]
    fn skips_default_without_gateway_flag() {
        // 0x0001 = RTF_UP only, no RTF_GATEWAY.
        let text = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                    eth0\t00000000\t00000000\t0001\t0\t0\t100\t00000000\t0\t0\t0\n";
        assert!(parse_v4(text).is_empty());
    }

    #[test]
    fn parses_ipv6_default_route() {
        // dst, dst_prefix, src, src_prefix, next_hop, metric, refcnt, use, flags, iface
        // Default: dst=::, prefix=00, next_hop=fe80::1.
        let text = "00000000000000000000000000000000 00 \
                    00000000000000000000000000000000 00 \
                    fe800000000000000000000000000001 \
                    00000400 00000001 00000000 00000003 wwan0\n";
        let v = parse_v6(text);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].0, "wwan0");
    }

    #[test]
    fn ipv6_skips_unspecified_next_hop() {
        let text = "00000000000000000000000000000000 00 \
                    00000000000000000000000000000000 00 \
                    00000000000000000000000000000000 \
                    00000400 00000001 00000000 00000003 lo\n";
        assert!(parse_v6(text).is_empty());
    }
}

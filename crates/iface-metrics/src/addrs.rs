//! IPv4/IPv6 addresses per interface.
//!
//! `getifaddrs(3)` is the canonical way to do this on Linux; we use the
//! `if-addrs` crate as a thin wrapper. It's a sync API and called inside
//! `spawn_blocking` so a slow getifaddrs (rare but possible on hosts
//! with thousands of interfaces) doesn't stall the runtime.

use std::collections::HashMap;
use std::net::IpAddr;

/// Map iface-name -> list of bound IPs. Returns an empty map on
/// platforms where `getifaddrs` fails wholesale; per-iface caller code
/// then just sees `addrs: vec![]` for everything, which is the right
/// fallback.
pub(crate) async fn per_interface() -> std::io::Result<HashMap<String, Vec<IpAddr>>> {
    tokio::task::spawn_blocking(|| {
        let mut out: HashMap<String, Vec<IpAddr>> = HashMap::new();
        for iface in if_addrs::get_if_addrs()? {
            out.entry(iface.name).or_default().push(iface.addr.ip());
        }
        Ok::<_, std::io::Error>(out)
    })
    .await
    .map_err(|e| std::io::Error::other(format!("addrs join: {e}")))?
}

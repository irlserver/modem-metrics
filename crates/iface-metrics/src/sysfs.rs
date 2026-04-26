//! Async readers for `/sys/class/net/<iface>/...`.
//!
//! Each read is one tiny ASCII file. We parallelise the six reads
//! (4 stat counters + operstate + address) per interface via
//! `try_join!` so a `collect_all` over 10 interfaces stays well
//! under 10 ms even on slow eMMC.

use std::io;
use std::path::PathBuf;

use tokio::fs;

use crate::OperState;

const NET_ROOT: &str = "/sys/class/net";

pub(crate) struct IfaceStats {
    pub mac: Option<String>,
    pub oper_state: OperState,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
}

pub(crate) async fn list_interfaces() -> io::Result<Vec<String>> {
    let mut entries = fs::read_dir(NET_ROOT).await?;
    let mut out = Vec::new();
    while let Some(e) = entries.next_entry().await? {
        if let Some(name) = e.file_name().to_str() {
            // Skip dotfiles defensively; sysfs shouldn't expose any
            // but be safe across kernel versions.
            if !name.starts_with('.') {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    Ok(out)
}

pub(crate) async fn read_stats(name: &str) -> io::Result<IfaceStats> {
    let base: PathBuf = [NET_ROOT, name].iter().collect();
    let stats: PathBuf = base.join("statistics");

    let (mac, oper, rx_b, tx_b, rx_p, tx_p) = futures::try_join!(
        read_trim(base.join("address")),
        read_trim(base.join("operstate")),
        read_u64(stats.join("rx_bytes")),
        read_u64(stats.join("tx_bytes")),
        read_u64(stats.join("rx_packets")),
        read_u64(stats.join("tx_packets")),
    )?;

    Ok(IfaceStats {
        mac: if mac.is_empty() || mac == "00:00:00:00:00:00" {
            None
        } else {
            Some(mac)
        },
        oper_state: OperState::parse(&oper),
        rx_bytes: rx_b,
        tx_bytes: tx_b,
        rx_packets: rx_p,
        tx_packets: tx_p,
    })
}

async fn read_trim(p: PathBuf) -> io::Result<String> {
    let s = fs::read_to_string(p).await?;
    Ok(s.trim().to_string())
}

async fn read_u64(p: PathBuf) -> io::Result<u64> {
    let s = fs::read_to_string(&p).await?;
    s.trim()
        .parse::<u64>()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", p.display())))
}

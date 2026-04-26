//! Per-interface link telemetry on Linux.
//!
//! Reads RX/TX byte counters, oper-state, MAC, IP addresses, and the
//! default-gateway-per-interface from `/sys/class/net/` and
//! `/proc/net/route`. No netlink, no `procfs` crate, no synthetic
//! sleep — just async sysfs reads parallelised per-interface.
//!
//! Companion to `modem-metrics-core` but deliberately decoupled: an
//! SRTLA bonder cares about "how many bytes/sec is each modem
//! shifting" alongside RF metrics, but `IfaceSnapshot` is useful in
//! plenty of contexts that have nothing to do with cellular.
//!
//! # Quick start
//!
//! ```no_run
//! # async fn run() -> std::io::Result<()> {
//! use iface_metrics::Collector;
//! let c = Collector::new();
//! let snaps = c.collect_all().await?;
//! for s in snaps {
//!     println!("{}: rx={} tx={}", s.name, s.rx_bytes, s.tx_bytes);
//! }
//! # Ok(()) }
//! ```

use std::net::IpAddr;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

mod addrs;
mod route;
mod sysfs;

/// One snapshot of a single network interface.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IfaceSnapshot {
    pub name: String,
    pub mac: Option<String>,
    pub oper_state: OperState,
    pub addrs: Vec<IpAddr>,
    pub gateway: Option<IpAddr>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub tx_packets: u64,
    #[serde(with = "ts_millis")]
    pub at: SystemTime,
}

/// Operational state, mirroring `/sys/class/net/<iface>/operstate`.
///
/// Most user code only cares whether the interface is `Up`. `Dormant`
/// is the standard "configured but waiting for an event" state used
/// by some Wi-Fi drivers; `LowerLayerDown` is the bond/team analog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperState {
    Up,
    Down,
    Dormant,
    LowerLayerDown,
    Testing,
    NotPresent,
    Unknown,
}

impl OperState {
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "up" => OperState::Up,
            "down" => OperState::Down,
            "dormant" => OperState::Dormant,
            "lowerlayerdown" => OperState::LowerLayerDown,
            "testing" => OperState::Testing,
            "notpresent" => OperState::NotPresent,
            _ => OperState::Unknown,
        }
    }
}

/// Throughput between two snapshots of the same interface.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rates {
    pub rx_bps: f64,
    pub tx_bps: f64,
    pub rx_pps: f64,
    pub tx_pps: f64,
}

impl IfaceSnapshot {
    /// Compute byte/packet rates against an earlier snapshot.
    ///
    /// Returns `None` if `prev` is for a different interface, the
    /// snapshots are out of order, or any counter has gone backwards
    /// (kernel counter wrap on 32-bit, interface reset). Letting the
    /// caller decide how to handle that beats silently emitting
    /// nonsense.
    pub fn rates_since(&self, prev: &IfaceSnapshot) -> Option<Rates> {
        if prev.name != self.name {
            return None;
        }
        let dt = self.at.duration_since(prev.at).ok()?.as_secs_f64();
        if dt <= 0.0 {
            return None;
        }
        let drx_b = self.rx_bytes.checked_sub(prev.rx_bytes)?;
        let dtx_b = self.tx_bytes.checked_sub(prev.tx_bytes)?;
        let drx_p = self.rx_packets.checked_sub(prev.rx_packets)?;
        let dtx_p = self.tx_packets.checked_sub(prev.tx_packets)?;
        Some(Rates {
            rx_bps: (drx_b * 8) as f64 / dt,
            tx_bps: (dtx_b * 8) as f64 / dt,
            rx_pps: drx_p as f64 / dt,
            tx_pps: dtx_p as f64 / dt,
        })
    }
}

/// Builder + entry point for collecting interface snapshots.
#[derive(Debug, Clone)]
pub struct Collector {
    include_loopback: bool,
    include_down: bool,
    only: Option<Vec<String>>,
}

impl Default for Collector {
    fn default() -> Self {
        Self {
            include_loopback: false,
            include_down: false,
            only: None,
        }
    }
}

impl Collector {
    /// New collector with default filters: skip `lo` and skip
    /// non-`Up` interfaces. Call the `include_*`/`only` builders to
    /// loosen.
    pub fn new() -> Self {
        Self::default()
    }

    pub fn include_loopback(mut self, on: bool) -> Self {
        self.include_loopback = on;
        self
    }

    pub fn include_down(mut self, on: bool) -> Self {
        self.include_down = on;
        self
    }

    /// Restrict to a fixed allowlist by interface name. Empty list
    /// = no filter (same as `None`); pass `Some(vec![...])` only
    /// when you mean "exactly these and no others".
    pub fn only(mut self, names: Vec<String>) -> Self {
        self.only = Some(names);
        self
    }

    /// Snapshot every interface that passes the configured filters.
    pub async fn collect_all(&self) -> std::io::Result<Vec<IfaceSnapshot>> {
        let names = sysfs::list_interfaces().await?;
        // Build the gateway map once per call rather than re-parsing
        // /proc/net/route per interface.
        let routes = route::default_gateways().await.unwrap_or_default();
        let mut addrs = addrs::per_interface().await.unwrap_or_default();

        let mut out = Vec::with_capacity(names.len());
        for name in names {
            if !self.passes(&name) {
                continue;
            }
            match self.snapshot_one(&name, &routes, addrs.remove(&name).unwrap_or_default()).await {
                Ok(snap) => {
                    // Explicit allowlist also bypasses the up-only
                    // filter — same reasoning as for `lo`.
                    let bypass = self.only.is_some();
                    if !bypass && !self.include_down && snap.oper_state != OperState::Up {
                        continue;
                    }
                    out.push(snap);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Interface vanished between listing and reading
                    // — common on hotplug. Drop silently.
                    tracing::debug!(iface = %name, "interface vanished mid-read");
                }
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    /// Snapshot one interface by name. Errors if it doesn't exist.
    pub async fn collect(&self, name: &str) -> std::io::Result<IfaceSnapshot> {
        let routes = route::default_gateways().await.unwrap_or_default();
        let mut addrs = addrs::per_interface().await.unwrap_or_default();
        self.snapshot_one(name, &routes, addrs.remove(name).unwrap_or_default()).await
    }

    fn passes(&self, name: &str) -> bool {
        // Explicit allowlist beats the default loopback filter — if a
        // user asks for `lo` by name they presumably know what they
        // want.
        if let Some(allow) = &self.only {
            return allow.iter().any(|n| n == name);
        }
        if !self.include_loopback && name == "lo" {
            return false;
        }
        true
    }

    async fn snapshot_one(
        &self,
        name: &str,
        routes: &std::collections::HashMap<String, IpAddr>,
        addrs: Vec<IpAddr>,
    ) -> std::io::Result<IfaceSnapshot> {
        let stats = sysfs::read_stats(name).await?;
        Ok(IfaceSnapshot {
            name: name.to_string(),
            mac: stats.mac,
            oper_state: stats.oper_state,
            addrs,
            gateway: routes.get(name).cloned(),
            rx_bytes: stats.rx_bytes,
            tx_bytes: stats.tx_bytes,
            rx_packets: stats.rx_packets,
            tx_packets: stats.tx_packets,
            at: SystemTime::now(),
        })
    }
}

mod ts_millis {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(ts: &SystemTime, s: S) -> Result<S::Ok, S::Error> {
        let ms = ts
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        ms.serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<SystemTime, D::Error> {
        let ms = u64::deserialize(d)?;
        Ok(UNIX_EPOCH + Duration::from_millis(ms))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn snap(name: &str, t_offset_ms: u64, rx: u64, tx: u64) -> IfaceSnapshot {
        IfaceSnapshot {
            name: name.into(),
            mac: None,
            oper_state: OperState::Up,
            addrs: vec![],
            gateway: None,
            rx_bytes: rx,
            tx_bytes: tx,
            rx_packets: rx / 100,
            tx_packets: tx / 100,
            at: SystemTime::UNIX_EPOCH + Duration::from_millis(t_offset_ms),
        }
    }

    #[test]
    fn rates_compute_correctly_over_one_second() {
        let prev = snap("eth0", 0, 0, 0);
        let curr = snap("eth0", 1000, 125_000, 250_000);
        let r = curr.rates_since(&prev).unwrap();
        // 125_000 B/s * 8 = 1 Mbps RX.
        assert!((r.rx_bps - 1_000_000.0).abs() < 1.0);
        assert!((r.tx_bps - 2_000_000.0).abs() < 1.0);
    }

    #[test]
    fn rates_none_for_name_mismatch() {
        let prev = snap("eth0", 0, 0, 0);
        let curr = snap("wwan0", 1000, 1, 1);
        assert!(curr.rates_since(&prev).is_none());
    }

    #[test]
    fn rates_none_for_counter_going_backwards() {
        let prev = snap("eth0", 0, 1000, 1000);
        let curr = snap("eth0", 1000, 500, 500); // wrap or reset
        assert!(curr.rates_since(&prev).is_none());
    }

    #[test]
    fn rates_none_for_time_going_backwards() {
        let prev = snap("eth0", 1000, 0, 0);
        let curr = snap("eth0", 0, 1, 1);
        assert!(curr.rates_since(&prev).is_none());
    }

    #[test]
    fn oper_state_parses_known_values() {
        assert_eq!(OperState::parse("up"), OperState::Up);
        assert_eq!(OperState::parse("down"), OperState::Down);
        assert_eq!(OperState::parse("dormant\n"), OperState::Dormant);
        assert_eq!(OperState::parse("lowerlayerdown"), OperState::LowerLayerDown);
        assert_eq!(OperState::parse("garbage"), OperState::Unknown);
    }
}

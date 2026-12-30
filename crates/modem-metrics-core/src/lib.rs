//! Pluggable cellular modem RF metrics.
//!
//! A [`ModemProvider`] yields [`ModemSnapshot`]s for one or more modems. Implementations
//! live in provider crates (ModemManager over DBus/mmcli, Huawei HiLink HTTP, Quectel
//! AT-command backends, ...). Consumers register one or more providers and poll them
//! on whatever cadence they need.
//!
//! The design prioritises *plug-ability*:
//! - Providers are trait objects (`dyn ModemProvider`) so runtime lists can be
//!   heterogeneous.
//! - Each snapshot carries a stable [`ModemId`] that survives reconnects.
//! - Unknown fields (vendor-specific) live in [`RfMetrics::extras`] rather than
//!   forcing every provider to fit a rigid schema.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub mod location;
pub mod registry;
pub mod scan;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("provider `{0}` unavailable: {1}")]
    Unavailable(&'static str, String),
    #[error("command `{cmd}` failed ({code}): {stderr}")]
    Command {
        cmd: String,
        code: i32,
        stderr: String,
    },
    #[error("parse error: {0}")]
    Parse(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Stable identifier for a modem within a provider. Prefer IMEI when available,
/// falling back to a provider-specific index or device path.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ModemId(pub String);

impl std::fmt::Display for ModemId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessTech {
    Unknown,
    Gsm,
    Umts,
    Hspa,
    Lte,
    LteA,
    Nr5g,
    Nr5gNsa,
}

impl AccessTech {
    /// Parse a comma-separated tech list as emitted by mmcli's
    /// `access-technologies` array or AT's `+COPS` `<AcT>` field. Picks the
    /// most-advanced tech present so that "lte,5gnr" surfaces as
    /// non-standalone 5G.
    ///
    /// Empty / unrecognised input returns [`AccessTech::Unknown`] rather than
    /// panicking, since string formats vary across vendors.
    pub fn parse_csv(s: &str) -> Self {
        let mut has_5g = false;
        let mut has_lte = false;
        let mut has_hspa = false;
        let mut has_umts = false;
        let mut has_gsm = false;
        for raw in s.split([',', '|', ';']) {
            match raw.trim().to_ascii_lowercase().as_str() {
                "5gnr" | "nr5g" | "nr" | "5g" => has_5g = true,
                "lte" | "lte-a" | "lte_a" | "ltea" | "lte+" => has_lte = true,
                "hspa" | "hspa+" | "hsdpa" | "hsupa" | "hspap" => has_hspa = true,
                "umts" | "wcdma" => has_umts = true,
                "gsm" | "edge" | "gprs" | "gsm-compact" => has_gsm = true,
                _ => {}
            }
        }
        match (has_5g, has_lte, has_hspa, has_umts, has_gsm) {
            (true, true, _, _, _) => AccessTech::Nr5gNsa,
            (true, _, _, _, _) => AccessTech::Nr5g,
            (_, true, _, _, _) => AccessTech::Lte,
            (_, _, true, _, _) => AccessTech::Hspa,
            (_, _, _, true, _) => AccessTech::Umts,
            (_, _, _, _, true) => AccessTech::Gsm,
            _ => AccessTech::Unknown,
        }
    }

    /// Short, generation-style label for UI / logs ("4G", "5G", "4G+5G").
    /// Stable across vendors so dashboards don't flip between "lte" and
    /// "LTE-A".
    pub fn display_label(&self) -> &'static str {
        match self {
            AccessTech::Unknown => "unknown",
            AccessTech::Gsm => "2G",
            AccessTech::Umts => "3G",
            AccessTech::Hspa => "3G+",
            AccessTech::Lte => "4G",
            AccessTech::LteA => "4G+",
            AccessTech::Nr5g => "5G",
            AccessTech::Nr5gNsa => "4G+5G",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationState {
    Unknown,
    Searching,
    Denied,
    Home,
    Roaming,
}

/// Modem lifecycle state, mirroring `MMModemState` in ModemManager.
///
/// Distinct from [`RegistrationState`]: this captures the modem's own
/// power / SIM-lock / connection state ("locked" because the SIM PIN is
/// missing, "disabled" because the radio was powered off, "connecting"
/// during a data session bring-up). Useful telemetry beyond pure 3GPP
/// registration since many failure modes never reach the registration
/// state machine at all.
///
/// AT-only providers that don't expose a comparable concept may leave
/// this `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModemState {
    Failed,
    Unknown,
    Initializing,
    Locked,
    Disabled,
    Disabling,
    Enabling,
    Enabled,
    Searching,
    Registered,
    Disconnecting,
    Connecting,
    Connected,
}

impl ModemState {
    /// Map the int32 returned by ModemManager's `Modem.State` property.
    /// Out-of-range values fall back to [`ModemState::Unknown`] rather
    /// than panicking — the spec evolves and we don't want a new
    /// MMModemState variant to crash the consumer.
    pub fn from_mm_state(n: i32) -> Self {
        match n {
            -1 => ModemState::Failed,
            1 => ModemState::Initializing,
            2 => ModemState::Locked,
            3 => ModemState::Disabled,
            4 => ModemState::Disabling,
            5 => ModemState::Enabling,
            6 => ModemState::Enabled,
            7 => ModemState::Searching,
            8 => ModemState::Registered,
            9 => ModemState::Disconnecting,
            10 => ModemState::Connecting,
            11 => ModemState::Connected,
            _ => ModemState::Unknown,
        }
    }
}

/// Identity + non-varying info for a modem.
///
/// Derives `Default` so providers can build it with `..Default::default()`
/// and only name the fields they know; a new optional field then doesn't
/// touch every provider.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModemInfo {
    pub id: ModemId,
    pub provider: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub imei: Option<String>,
    pub iccid: Option<String>,
    /// The modem's network interface (`wwan0`) when the provider knows it,
    /// else the device or port the provider talks to (AT tty, control port).
    pub interface: Option<String>,
    /// Provider-native object path used to address this modem for control
    /// operations (e.g. the ModemManager DBus path `/org/.../Modem/0`).
    /// `None` for providers that have no such addressing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_path: Option<String>,
    /// IMSI of the active SIM, when the provider can read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imsi: Option<String>,
    /// Firmware (software) revision as the modem reports it. Useful for
    /// keeping a fleet on one version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hardware_revision: Option<String>,
}

/// RF + registration metrics. All numeric fields are optional: providers populate
/// what they can read, consumers treat missing fields as "unknown".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RfMetrics {
    pub tech: Option<AccessTech>,
    pub registration: Option<RegistrationState>,
    /// Modem-level lifecycle state (see [`ModemState`]). Populated by
    /// providers that surface it (ModemManager); left `None` by
    /// providers that don't have an equivalent concept.
    pub state: Option<ModemState>,
    pub operator: Option<String>,
    pub mcc_mnc: Option<String>,
    pub cell_id: Option<u64>,
    pub tac_lac: Option<u32>,

    pub rssi_dbm: Option<f32>,
    pub rsrp_dbm: Option<f32>,
    pub rsrq_db: Option<f32>,
    pub sinr_db: Option<f32>,
    pub snr_db: Option<f32>,
    pub cqi: Option<u8>,

    pub earfcn: Option<u32>,
    pub nr_arfcn: Option<u32>,
    pub band: Option<String>,

    /// Cumulative bytes received on the active data bearer this connection
    /// session, as the provider reports them. Resets when the bearer
    /// reconnects; consumers accumulate. None when the provider can't read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rx_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tx_bytes: Option<u64>,

    /// SIM lock state, when the provider can read it. `None` means the
    /// provider does not expose lock state; `Some(required: None)` means the
    /// SIM is not locked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sim_lock: Option<SimLock>,

    /// Vendor-specific fields that don't fit the common schema.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// Which credential the SIM is waiting on before the modem can register.
/// Mirrors the relevant subset of ModemManager's `MMModemLock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnlockRequired {
    None,
    SimPin,
    SimPin2,
    SimPuk,
    SimPuk2,
    Unknown,
}

/// SIM lock state: what the modem is waiting on, plus remaining attempts per
/// lock type before the next escalation (PIN exhaustion locks to PUK).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimLock {
    pub required: UnlockRequired,
    /// Lock name (`sim_pin`, `sim_puk`, ...) -> attempts remaining.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub retries: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModemSnapshot {
    pub info: ModemInfo,
    pub metrics: RfMetrics,
    #[serde(with = "ts_millis")]
    pub at: SystemTime,
}

pub(crate) mod ts_millis {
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

/// Async provider of modem snapshots. Implementations should be cheap to clone
/// (wrap state in `Arc` internally) so the same provider can be shared across
/// polling tasks.
#[async_trait]
pub trait ModemProvider: Send + Sync + 'static {
    /// Stable provider name, e.g. `"modemmanager"`.
    fn name(&self) -> &'static str;

    /// Best-effort health check. A provider that can't reach its backend at all
    /// (e.g. ModemManager dbus bus missing) should return `false` so the caller
    /// can skip it rather than logging noise on every poll.
    async fn available(&self) -> bool {
        true
    }

    /// Discover currently attached modems.
    async fn list(&self) -> Result<Vec<ModemInfo>>;

    /// Read a fresh snapshot for one modem.
    async fn snapshot(&self, id: &ModemId) -> Result<ModemSnapshot>;

    /// Convenience: snapshot every modem in one call. Default implementation
    /// lists then queries sequentially; providers may override for a single
    /// batched call.
    async fn snapshot_all(&self) -> Result<Vec<ModemSnapshot>> {
        let modems = self.list().await?;
        let mut out = Vec::with_capacity(modems.len());
        for m in modems {
            match self.snapshot(&m.id).await {
                Ok(s) => out.push(s),
                Err(e) => {
                    tracing::warn!(provider = self.name(), modem = %m.id, error = %e, "snapshot failed")
                }
            }
        }
        Ok(out)
    }

    /// Device paths this provider needs exclusive access to. Used by
    /// [`registry::Registry`] to refuse to register two providers that
    /// would fight over the same modem.
    ///
    /// Typical claims: `/dev/cdc-wdm0`, `/dev/ttyUSB2`, `wwan0`. A
    /// provider talking to an HTTP API (HiLink, MiFi) claims nothing —
    /// those don't race with kernel-owned character devices.
    ///
    /// Default returns empty. Providers that do claim devices should
    /// list them at construction time (static over the provider's
    /// lifetime); dynamic claim updates are not supported.
    fn exclusive_claims(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Type-erased handle used by registries.
pub type DynProvider = Arc<dyn ModemProvider>;

/// Default polling cadence recommendation. Cellular RF metrics change on sub-second
/// timescales during handovers; 1 s is a reasonable balance for adaptive bitrate
/// consumers. Providers may document their own recommended floor.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_tech_csv_picks_most_advanced() {
        assert_eq!(AccessTech::parse_csv("lte,5gnr"), AccessTech::Nr5gNsa);
        assert_eq!(AccessTech::parse_csv("5gnr"), AccessTech::Nr5g);
        assert_eq!(AccessTech::parse_csv("lte"), AccessTech::Lte);
        assert_eq!(AccessTech::parse_csv("hsdpa,hsupa"), AccessTech::Hspa);
        assert_eq!(AccessTech::parse_csv("umts"), AccessTech::Umts);
        assert_eq!(AccessTech::parse_csv("gsm,edge"), AccessTech::Gsm);
    }

    #[test]
    fn access_tech_csv_handles_separators_and_case() {
        assert_eq!(AccessTech::parse_csv("LTE | 5GNR"), AccessTech::Nr5gNsa);
        assert_eq!(AccessTech::parse_csv("Lte;5gnr"), AccessTech::Nr5gNsa);
        assert_eq!(AccessTech::parse_csv("  LTE  "), AccessTech::Lte);
    }

    #[test]
    fn access_tech_csv_unknown_for_empty_or_garbage() {
        assert_eq!(AccessTech::parse_csv(""), AccessTech::Unknown);
        assert_eq!(AccessTech::parse_csv("--"), AccessTech::Unknown);
        assert_eq!(AccessTech::parse_csv("nope"), AccessTech::Unknown);
    }

    #[test]
    fn access_tech_display_labels_are_stable() {
        assert_eq!(AccessTech::Lte.display_label(), "4G");
        assert_eq!(AccessTech::Nr5g.display_label(), "5G");
        assert_eq!(AccessTech::Nr5gNsa.display_label(), "4G+5G");
        assert_eq!(AccessTech::Unknown.display_label(), "unknown");
    }

    #[test]
    fn modem_state_maps_mm_int32() {
        assert_eq!(ModemState::from_mm_state(-1), ModemState::Failed);
        assert_eq!(ModemState::from_mm_state(0), ModemState::Unknown);
        assert_eq!(ModemState::from_mm_state(8), ModemState::Registered);
        assert_eq!(ModemState::from_mm_state(11), ModemState::Connected);
        // Future variant — degrade rather than panic.
        assert_eq!(ModemState::from_mm_state(99), ModemState::Unknown);
    }
}

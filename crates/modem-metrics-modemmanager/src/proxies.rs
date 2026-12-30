//! Hand-written zbus proxy traits for the subset of ModemManager 1
//! DBus interfaces we care about. Rolled by hand rather than generated
//! from introspection XML because only a handful of properties matter
//! for RF metrics and the generated code would be 10× larger.
//!
//! ModemManager spec: https://www.freedesktop.org/software/ModemManager/doc/latest/

use std::collections::HashMap;

use zbus::proxy;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

/// Manager root. We need it to enumerate the list of currently-present modems.
#[proxy(
    interface = "org.freedesktop.DBus.ObjectManager",
    default_service = "org.freedesktop.ModemManager1",
    default_path = "/org/freedesktop/ModemManager1"
)]
pub trait ObjectManager {
    fn get_managed_objects(
        &self,
    ) -> zbus::Result<HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>>;
}

/// Core modem properties. IMEI lives on `Modem3gpp`, not here.
#[proxy(
    interface = "org.freedesktop.ModemManager1.Modem",
    default_service = "org.freedesktop.ModemManager1"
)]
pub trait Modem {
    #[zbus(property)]
    fn manufacturer(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn model(&self) -> zbus::Result<String>;
    /// Firmware revision as reported by the modem.
    #[zbus(property)]
    fn revision(&self) -> zbus::Result<String>;
    /// Hardware revision as reported by the modem (MM 1.8+).
    #[zbus(property)]
    fn hardware_revision(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn equipment_identifier(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn primary_port(&self) -> zbus::Result<String>;
    /// Every port as `(name, MMModemPortType)`; type 2 is the network
    /// interface (`wwan0`).
    #[zbus(property)]
    fn ports(&self) -> zbus::Result<Vec<(String, u32)>>;
    /// Bitmask of `MMModemAccessTechnology`. We pick the highest bit that's set.
    #[zbus(property)]
    fn access_technologies(&self) -> zbus::Result<u32>;
    /// `MMModemState` enum — modem lifecycle (failed/locked/disabled/.../connected).
    /// Signed because `failed` is -1.
    #[zbus(property)]
    fn state(&self) -> zbus::Result<i32>;
    /// (quality_0_to_100, recent_bool). Quality is a derived value, not raw RSRP.
    #[zbus(property)]
    fn signal_quality(&self) -> zbus::Result<(u32, bool)>;
    /// List of `MMModemBand` enum values currently in use.
    #[zbus(property)]
    fn current_bands(&self) -> zbus::Result<Vec<u32>>;
    /// `MMModemLock` enum: which credential (if any) the SIM is waiting on
    /// before the modem can register (none / sim-pin / sim-puk / ...).
    #[zbus(property)]
    fn unlock_required(&self) -> zbus::Result<u32>;
    /// Map of `MMModemLock` enum -> remaining attempts before the next
    /// escalation (e.g. sim-pin -> 3, sim-puk -> 10).
    #[zbus(property)]
    fn unlock_retries(&self) -> zbus::Result<HashMap<u32, u32>>;
    /// Array of active bearer object paths for this modem.
    #[zbus(property)]
    fn bearers(&self) -> zbus::Result<Vec<OwnedObjectPath>>;
    /// Path of the primary active SIM object, `/` when there is none.
    #[zbus(property)]
    fn sim(&self) -> zbus::Result<OwnedObjectPath>;
}

/// SIM card. Only identity (ICCID, IMSI) is read; PIN handling stays
/// with the caller.
#[proxy(
    interface = "org.freedesktop.ModemManager1.Sim",
    default_service = "org.freedesktop.ModemManager1"
)]
pub trait Sim {
    /// ICCID. Some devices report it before the PIN is entered, others
    /// only after.
    #[zbus(property)]
    fn sim_identifier(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn imsi(&self) -> zbus::Result<String>;
}

/// Data bearer. Each modem can have zero or more; a bearer is created when
/// ModemManager connects the modem to a packet data network.
#[proxy(
    interface = "org.freedesktop.ModemManager1.Bearer",
    default_service = "org.freedesktop.ModemManager1"
)]
pub trait Bearer {
    /// Whether this bearer is actively transferring data.
    #[zbus(property)]
    fn connected(&self) -> zbus::Result<bool>;
    /// Traffic statistics dict. Keys are hyphenated: `rx-bytes`, `tx-bytes`,
    /// `duration`. Values are uint64. Resets when the bearer reconnects.
    #[zbus(property)]
    fn stats(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
}

/// 3GPP registration + identity (IMEI, operator, MCC-MNC, registration state).
#[proxy(
    interface = "org.freedesktop.ModemManager1.Modem.Modem3gpp",
    default_service = "org.freedesktop.ModemManager1"
)]
pub trait Modem3gpp {
    #[zbus(property)]
    fn imei(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn operator_name(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn operator_code(&self) -> zbus::Result<String>;
    /// `MMModem3gppRegistrationState` enum as u32.
    #[zbus(property)]
    fn registration_state(&self) -> zbus::Result<u32>;
    /// 3GPP network scan. Returns one dict per nearby PLMN with keys
    /// `operator-code`, `operator-long`, `operator-short`,
    /// `access-technology` (u32 bitmask), `status` (u32). Blocks for
    /// 10–40 s on real hardware — caller is responsible for using a
    /// long timeout (`zbus::proxy::Builder::call_timeout` or pass via
    /// the call site).
    fn scan(&self) -> zbus::Result<Vec<HashMap<String, OwnedValue>>>;
}

/// Modem location interface. `Capabilities` is a bitmask of supported
/// sources: 1=3GPP-LAC-CI, 2=GPS-RAW, 4=GPS-NMEA, 8=CDMA-BS, plus higher
/// bits for AGPS variants we don't currently consume. `Setup` must be
/// called once with the desired source mask before `Location` is
/// populated for those sources.
#[proxy(
    interface = "org.freedesktop.ModemManager1.Modem.Location",
    default_service = "org.freedesktop.ModemManager1"
)]
pub trait Location {
    #[zbus(property)]
    fn capabilities(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn enabled(&self) -> zbus::Result<u32>;
    /// Map of source-bit → variant payload. Layout depends on the bit:
    /// 1 → struct of strings/u32s (MCC, MNC, LAC, CID, TAC),
    /// 2 → struct of doubles (lat, lon, alt, ...),
    /// 4 → string (raw NMEA sentences NUL-separated),
    /// 8 → struct of doubles (lat, lon).
    #[zbus(property)]
    fn location(&self) -> zbus::Result<HashMap<u32, OwnedValue>>;
    fn setup(&self, sources: u32, signal_location: bool) -> zbus::Result<()>;
    #[zbus(name = "GetLocation")]
    fn get_location(&self) -> zbus::Result<HashMap<u32, OwnedValue>>;
}

/// Extended signal interface. `Setup(rate)` turns on periodic sampling —
/// without it, `Lte`/`Nr5g`/etc. all read as empty dicts. `rate` is in
/// seconds; 0 disables. Call once per modem with a non-zero value, then
/// just read the property maps.
#[proxy(
    interface = "org.freedesktop.ModemManager1.Modem.Signal",
    default_service = "org.freedesktop.ModemManager1"
)]
pub trait Signal {
    fn setup(&self, rate: u32) -> zbus::Result<()>;
    #[zbus(property)]
    fn rate(&self) -> zbus::Result<u32>;

    // Each tech returns a dict of {"rsrp": f64, "rsrq": f64, "snr": f64, ...}
    // Missing values are simply absent keys; providers that don't support a
    // given tech return an empty dict.
    #[zbus(property)]
    fn lte(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
    #[zbus(property, name = "Nr5g")]
    fn nr5g(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
    #[zbus(property)]
    fn umts(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
    #[zbus(property)]
    fn evdo(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
    #[zbus(property)]
    fn gsm(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
    #[zbus(property, name = "Cdma1x")]
    fn cdma1x(&self) -> zbus::Result<HashMap<String, OwnedValue>>;
}

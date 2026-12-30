//! ModemManager provider.
//!
//! Talks directly to ModemManager's DBus interface via zbus. No fork/exec
//! per poll. The previous shell-out to `mmcli --output-json` worked but
//! spawned a subprocess for every snapshot, which added up fast on
//! devices bonding 4–6 modems.
//!
//! Bootstrap order per modem:
//! 1. Enumerate via the ObjectManager on `/org/freedesktop/ModemManager1`.
//! 2. Resolve `ModemProxy`, `Modem3gppProxy`, and `SignalProxy` for each
//!    modem object.
//! 3. Call `Signal.Setup(rate)` once per modem so the tech-specific
//!    property dicts (`Lte`, `Nr5g`, ...) get refreshed server-side.
//!
//! After bootstrap, each snapshot is a handful of property reads over
//! an already-open DBus connection — effectively free.

pub mod proxies;
mod scan;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use modem_metrics_core::{
    AccessTech, Error, ModemId, ModemInfo, ModemProvider, ModemSnapshot, ModemState,
    RegistrationState, Result, RfMetrics, SimLock, UnlockRequired,
};
use tokio::sync::{Mutex, OnceCell};
use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedValue};

use proxies::{BearerProxy, Modem3gppProxy, ModemProxy, ObjectManagerProxy, SignalProxy, SimProxy};

pub(crate) const PROVIDER: &str = "modemmanager";
const MM_IFACE: &str = "org.freedesktop.ModemManager1.Modem";

/// ModemManager provider (zbus). Cheap to clone — the inner connection
/// and the "already set up Signal polling for this path" cache are both
/// shared via `Arc`s.
#[derive(Clone)]
pub struct ModemManagerProvider {
    /// Lazily-initialised system-bus connection. Re-used across calls.
    conn: Arc<OnceCell<Connection>>,
    /// Set of DBus paths we've already called `Signal.Setup(rate)` on,
    /// so the property dicts (`Lte`, `Nr5g`, ...) are populated when we
    /// read them. Cached per provider instance.
    primed: Arc<Mutex<HashSet<String>>>,
    /// Per-modem-path mutex guarding `Modem3gpp.Scan` calls — keeps two
    /// scans against the same modem from racing inside this provider.
    /// Lives in `lib.rs` rather than `scan.rs` so `Clone` works.
    pub(crate) scan_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    signal_rate_sec: u32,
}

impl Default for ModemManagerProvider {
    fn default() -> Self {
        Self {
            conn: Arc::new(OnceCell::new()),
            primed: Arc::new(Mutex::new(HashSet::new())),
            scan_locks: Arc::new(Mutex::new(HashMap::new())),
            signal_rate_sec: 5,
        }
    }
}

impl ModemManagerProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Change the cadence at which ModemManager refreshes the per-tech
    /// signal property dicts. Lower is more responsive but puts load on
    /// the modem (AT/QMI poll); 5 s is a good default.
    pub fn with_signal_rate(mut self, seconds: u32) -> Self {
        self.signal_rate_sec = seconds.max(1);
        self
    }

    async fn connection(&self) -> Result<&Connection> {
        self.conn
            .get_or_try_init(|| async {
                Connection::system()
                    .await
                    .map_err(|e| Error::Unavailable(PROVIDER, e.to_string()))
            })
            .await
    }

    async fn prime(&self, conn: &Connection, path: &str) {
        {
            let primed = self.primed.lock().await;
            if primed.contains(path) {
                return;
            }
        }
        let owned_path = match ObjectPath::try_from(path) {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(path, error = %e, "invalid modem object path");
                return;
            }
        };
        let builder = match SignalProxy::builder(conn).path(owned_path) {
            Ok(b) => b,
            Err(e) => {
                tracing::debug!(path, error = %e, "Signal proxy path failed");
                return;
            }
        };
        match builder.build().await {
            Ok(sig) => {
                if let Err(e) = sig.setup(self.signal_rate_sec).await {
                    tracing::debug!(path, error = %e, "Signal.Setup failed");
                } else {
                    self.primed.lock().await.insert(path.to_string());
                }
            }
            Err(e) => tracing::debug!(path, error = %e, "Signal proxy build failed"),
        }
    }

    async fn fetch_info(&self, conn: &Connection, path: &str) -> Result<ModemInfo> {
        let owned_path =
            ObjectPath::try_from(path).map_err(|e| Error::Parse(format!("bad path: {e}")))?;
        let modem = ModemProxy::builder(conn)
            .path(owned_path.clone())
            .map_err(map_zbus)?
            .build()
            .await
            .map_err(map_zbus)?;
        let three_gpp = Modem3gppProxy::builder(conn)
            .path(owned_path)
            .map_err(map_zbus)?
            .build()
            .await
            .map_err(map_zbus)?;

        let manufacturer = modem.manufacturer().await.ok().filter(|s| !s.is_empty());
        let model = modem.model().await.ok().filter(|s| !s.is_empty());
        // IMEI from 3GPP path preferred; fall back to Modem.EquipmentIdentifier.
        let imei = match three_gpp.imei().await.ok() {
            Some(s) if !s.is_empty() => Some(s),
            _ => modem
                .equipment_identifier()
                .await
                .ok()
                .filter(|s| !s.is_empty()),
        };
        // The network interface (`wwan0`): what routing, sysfs counters and
        // per-link stats are keyed by. The primary (control) port only while
        // ModemManager lists no network port.
        let interface = match net_port(&modem.ports().await.unwrap_or_default()) {
            Some(net) => Some(net),
            None => modem.primary_port().await.ok().filter(|s| !s.is_empty()),
        };
        let (iccid, imsi) = fetch_sim_identity(conn, &modem).await;
        let firmware_revision = modem.revision().await.ok().filter(|s| !s.is_empty());
        let hardware_revision = modem
            .hardware_revision()
            .await
            .ok()
            .filter(|s| !s.is_empty());

        Ok(ModemInfo {
            id: ModemId(path.to_string()),
            provider: PROVIDER.to_string(),
            manufacturer,
            model,
            imei,
            iccid,
            interface,
            // The DBus path is how irld addresses this modem for SIM unlock.
            object_path: Some(path.to_string()),
            imsi,
            firmware_revision,
            hardware_revision,
        })
    }

    async fn fetch_metrics(&self, conn: &Connection, path: &str) -> Result<RfMetrics> {
        let owned_path =
            ObjectPath::try_from(path).map_err(|e| Error::Parse(format!("bad path: {e}")))?;
        let modem = ModemProxy::builder(conn)
            .path(owned_path.clone())
            .map_err(map_zbus)?
            .build()
            .await
            .map_err(map_zbus)?;
        let three_gpp = Modem3gppProxy::builder(conn)
            .path(owned_path.clone())
            .map_err(map_zbus)?
            .build()
            .await
            .map_err(map_zbus)?;
        let signal = SignalProxy::builder(conn)
            .path(owned_path)
            .map_err(map_zbus)?
            .build()
            .await
            .map_err(map_zbus)?;

        let mut m = RfMetrics::default();

        if let Ok(tech_mask) = modem.access_technologies().await {
            m.tech = Some(bitmask_to_tech(tech_mask));
        }
        if let Ok(s) = modem.state().await {
            m.state = Some(ModemState::from_mm_state(s));
        }
        if let Ok(state) = three_gpp.registration_state().await {
            m.registration = Some(registration_from_u32(state));
        }
        if let Ok(name) = three_gpp.operator_name().await
            && !name.is_empty()
        {
            m.operator = Some(name);
        }
        if let Ok(code) = three_gpp.operator_code().await
            && !code.is_empty()
        {
            m.mcc_mnc = Some(code);
        }
        if let Ok(bands) = modem.current_bands().await
            && !bands.is_empty()
        {
            m.band = Some(
                bands
                    .iter()
                    .map(|b| b.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }

        if let Ok(req) = modem.unlock_required().await {
            let retries = modem
                .unlock_retries()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(lock, count)| lock_name(lock).map(|name| (name.to_string(), count)))
                .collect();
            m.sim_lock = Some(SimLock {
                required: unlock_from_mm(req),
                retries,
            });
        }

        // Walk tech buckets highest-priority first and take the first one
        // with readable numeric values. Signal.Setup must have already
        // been called for the values to be populated.
        for bucket in [
            signal.nr5g().await.ok(),
            signal.lte().await.ok(),
            signal.umts().await.ok(),
            signal.evdo().await.ok(),
            signal.gsm().await.ok(),
            signal.cdma1x().await.ok(),
        ]
        .into_iter()
        .flatten()
        {
            if merge_signal(&mut m, &bucket) {
                break;
            }
        }

        // Read data counters from the first connected bearer. ModemManager
        // resets these when the bearer reconnects; irld accumulates them into
        // a cycle total. If more than one bearer is connected, we take the
        // first one only.
        // TODO: multi-bearer accounting (dual-SIM or bonded) is out of scope
        // for v1; revisit when a device with multiple simultaneous bearers
        // is available for testing.
        if let Ok(bearer_paths) = modem.bearers().await {
            'bearers: for bearer_path in bearer_paths {
                let bearer_result = BearerProxy::builder(conn)
                    .path(bearer_path.clone())
                    .map_err(map_zbus)?
                    .build()
                    .await;
                let bearer = match bearer_result {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::debug!(path = %bearer_path, error = %e, "bearer proxy build failed");
                        continue;
                    }
                };
                match bearer.connected().await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => {
                        tracing::debug!(path = %bearer_path, error = %e, "bearer connected read failed");
                        continue;
                    }
                }
                match bearer.stats().await {
                    Ok(stats) => {
                        m.rx_bytes = value_as_u64(&stats, "rx-bytes");
                        m.tx_bytes = value_as_u64(&stats, "tx-bytes");
                    }
                    Err(e) => {
                        tracing::debug!(path = %bearer_path, error = %e, "bearer stats read failed");
                    }
                }
                // Only read the first connected bearer.
                break 'bearers;
            }
        }

        Ok(m)
    }
}

#[async_trait]
impl ModemProvider for ModemManagerProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn available(&self) -> bool {
        // Connection::system works even when MM isn't running; the real
        // check is whether the service is reachable. A cheap
        // ObjectManager call does both.
        let Ok(conn) = self.connection().await else {
            return false;
        };
        match ObjectManagerProxy::builder(conn).build().await {
            Ok(om) => om.get_managed_objects().await.is_ok(),
            Err(_) => false,
        }
    }

    async fn list(&self) -> Result<Vec<ModemInfo>> {
        let conn = self.connection().await?;
        let om = ObjectManagerProxy::builder(conn)
            .build()
            .await
            .map_err(map_zbus)?;
        let objects = om.get_managed_objects().await.map_err(map_zbus)?;

        let mut out = Vec::new();
        for (path, ifaces) in objects {
            if !ifaces.contains_key(MM_IFACE) {
                continue;
            }
            let path_str = path.as_str().to_string();
            match self.fetch_info(conn, &path_str).await {
                Ok(info) => out.push(info),
                Err(e) => tracing::warn!(path = %path_str, error = %e, "info fetch failed"),
            }
        }
        Ok(out)
    }

    async fn snapshot(&self, id: &ModemId) -> Result<ModemSnapshot> {
        let conn = self.connection().await?;
        self.prime(conn, &id.0).await;
        let info = self.fetch_info(conn, &id.0).await?;
        let metrics = self.fetch_metrics(conn, &id.0).await?;
        Ok(ModemSnapshot {
            info,
            metrics,
            at: SystemTime::now(),
        })
    }
}

fn map_zbus(e: zbus::Error) -> Error {
    Error::Unavailable(PROVIDER, e.to_string())
}

/// Pull numeric RF values out of a ModemManager signal dict. Returns
/// whether any field was applied (used by the caller to stop walking
/// tech buckets after the first populated one).
fn merge_signal(m: &mut RfMetrics, bucket: &std::collections::HashMap<String, OwnedValue>) -> bool {
    let mut any = false;
    if let Some(v) = value_as_f32(bucket, "rssi") {
        m.rssi_dbm = Some(v);
        any = true;
    }
    if let Some(v) = value_as_f32(bucket, "rsrp") {
        m.rsrp_dbm = Some(v);
        any = true;
    }
    if let Some(v) = value_as_f32(bucket, "rsrq") {
        m.rsrq_db = Some(v);
        any = true;
    }
    if let Some(v) = value_as_f32(bucket, "sinr") {
        m.sinr_db = Some(v);
        any = true;
    }
    if let Some(v) = value_as_f32(bucket, "snr") {
        m.snr_db = Some(v);
        any = true;
    }
    // Stash anything else under extras so vendor-specific fields aren't
    // silently dropped.
    for (k, v) in bucket {
        if matches!(k.as_str(), "rssi" | "rsrp" | "rsrq" | "sinr" | "snr") {
            continue;
        }
        if let Some(json) = value_to_json(v) {
            m.extras.insert(k.clone(), json);
        }
    }
    any
}

fn value_as_f32(bucket: &std::collections::HashMap<String, OwnedValue>, key: &str) -> Option<f32> {
    let value = bucket.get(key)?;
    value_to_f64(value).map(|v| v as f32)
}

fn value_as_u64(bucket: &std::collections::HashMap<String, OwnedValue>, key: &str) -> Option<u64> {
    use zbus::zvariant::Value;
    let value = bucket.get(key)?;
    match Value::from(value.clone()) {
        Value::U64(n) => Some(n),
        Value::U32(n) => Some(u64::from(n)),
        Value::U16(n) => Some(u64::from(n)),
        Value::U8(n) => Some(u64::from(n)),
        Value::I64(n) if n >= 0 => Some(n as u64),
        Value::I32(n) if n >= 0 => Some(n as u64),
        _ => None,
    }
}

fn value_to_f64(v: &OwnedValue) -> Option<f64> {
    use zbus::zvariant::Value;
    // ModemManager usually reports floats as a "d" variant; dig through.
    match v.downcast_ref::<f64>() {
        Ok(f) => Some(f),
        Err(_) => match Value::from(v.clone()) {
            Value::I16(i) => Some(i as f64),
            Value::U16(i) => Some(i as f64),
            Value::I32(i) => Some(i as f64),
            Value::U32(i) => Some(i as f64),
            Value::I64(i) => Some(i as f64),
            Value::U64(i) => Some(i as f64),
            Value::F64(f) => Some(f),
            _ => None,
        },
    }
}

fn value_to_json(v: &OwnedValue) -> Option<serde_json::Value> {
    use zbus::zvariant::Value;
    match Value::from(v.clone()) {
        Value::Bool(b) => Some(serde_json::Value::Bool(b)),
        Value::U8(n) => Some(serde_json::json!(n)),
        Value::I16(n) => Some(serde_json::json!(n)),
        Value::U16(n) => Some(serde_json::json!(n)),
        Value::I32(n) => Some(serde_json::json!(n)),
        Value::U32(n) => Some(serde_json::json!(n)),
        Value::I64(n) => Some(serde_json::json!(n)),
        Value::U64(n) => Some(serde_json::json!(n)),
        Value::F64(n) => Some(serde_json::json!(n)),
        Value::Str(s) => Some(serde_json::Value::String(s.to_string())),
        _ => None,
    }
}

/// Pick the most advanced tech bit present in the access-technologies
/// bitmask. Values are `MMModemAccessTechnology` from the MM enum header.
fn bitmask_to_tech(mask: u32) -> AccessTech {
    const LTE: u32 = 0x00004000;
    const HSPA_PLUS: u32 = 0x00000200;
    const HSPA: u32 = 0x00000100;
    const HSUPA: u32 = 0x00000080;
    const HSDPA: u32 = 0x00000040;
    const UMTS: u32 = 0x00000020;
    const EDGE: u32 = 0x00000010;
    const GPRS: u32 = 0x00000008;
    const GSM_COMPACT: u32 = 0x00000004;
    const GSM: u32 = 0x00000002;
    const NR5G: u32 = 0x00008000;

    if mask & NR5G != 0 {
        AccessTech::Nr5g
    } else if mask & LTE != 0 {
        AccessTech::Lte
    } else if mask & (HSPA | HSPA_PLUS | HSDPA | HSUPA) != 0 {
        AccessTech::Hspa
    } else if mask & UMTS != 0 {
        AccessTech::Umts
    } else if mask & (GSM | GSM_COMPACT | GPRS | EDGE) != 0 {
        AccessTech::Gsm
    } else {
        AccessTech::Unknown
    }
}

/// `MMModem3gppRegistrationState` enum.
fn registration_from_u32(n: u32) -> RegistrationState {
    match n {
        1 => RegistrationState::Home,
        2 => RegistrationState::Searching,
        3 => RegistrationState::Denied,
        5..=8 => RegistrationState::Roaming, // roaming + SMS/CS/PS-only variants
        _ => RegistrationState::Unknown,
    }
}

/// `MMModemLock` enum. Values past sim-puk2 are non-SIM locks (PH/NET/CORP)
/// we do not handle, mapped to `Unknown`.
fn unlock_from_mm(n: u32) -> UnlockRequired {
    match n {
        1 => UnlockRequired::None,
        2 => UnlockRequired::SimPin,
        3 => UnlockRequired::SimPin2,
        4 => UnlockRequired::SimPuk,
        5 => UnlockRequired::SimPuk2,
        _ => UnlockRequired::Unknown,
    }
}

/// Stable name for the SIM lock types we report retry counts for. `None`
/// drops non-SIM lock types from the retries map.
fn lock_name(n: u32) -> Option<&'static str> {
    match n {
        2 => Some("sim_pin"),
        3 => Some("sim_pin2"),
        4 => Some("sim_puk"),
        5 => Some("sim_puk2"),
        _ => None,
    }
}

/// ICCID and IMSI of the modem's primary SIM, `None` each when there is
/// no SIM or the value can't be read (yet). Never fails the snapshot.
async fn fetch_sim_identity(
    conn: &Connection,
    modem: &ModemProxy<'_>,
) -> (Option<String>, Option<String>) {
    let Some(path) = modem.sim().await.ok().filter(|p| has_sim(p.as_str())) else {
        return (None, None);
    };
    let sim = match SimProxy::builder(conn).path(path) {
        Ok(b) => b.build().await,
        Err(e) => Err(e),
    };
    match sim {
        Ok(sim) => (
            sim.sim_identifier().await.ok().filter(|s| !s.is_empty()),
            sim.imsi().await.ok().filter(|s| !s.is_empty()),
        ),
        Err(e) => {
            tracing::debug!(error = %e, "Sim proxy build failed");
            (None, None)
        }
    }
}

/// ModemManager reports the root path `/` for "no SIM object".
fn has_sim(path: &str) -> bool {
    path != "/" && !path.is_empty()
}

/// `MMModemPortType` of a network interface.
const PORT_TYPE_NET: u32 = 2;

/// First network port in `Modem.Ports`, e.g. `wwan0`.
fn net_port(ports: &[(String, u32)]) -> Option<String> {
    ports
        .iter()
        .find(|(name, kind)| *kind == PORT_TYPE_NET && !name.is_empty())
        .map(|(name, _)| name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sim_path_root_means_no_sim() {
        assert!(!has_sim("/"));
        assert!(!has_sim(""));
        assert!(has_sim("/org/freedesktop/ModemManager1/SIM/0"));
    }

    #[test]
    fn interface_is_the_net_port() {
        // A Quectel on QMI: control, AT, GPS and net ports.
        let ports = [
            ("cdc-wdm0".to_string(), 6),
            ("ttyUSB2".to_string(), 3),
            ("ttyUSB1".to_string(), 5),
            ("wwan0".to_string(), 2),
        ];
        assert_eq!(net_port(&ports).as_deref(), Some("wwan0"));
        // No net port (yet): the caller falls back to the primary port.
        assert_eq!(net_port(&ports[..3]), None);
        assert_eq!(net_port(&[]), None);
    }

    #[test]
    fn tech_bitmask_picks_highest() {
        // LTE + HSPA set — LTE wins.
        assert_eq!(bitmask_to_tech(0x00004100), AccessTech::Lte);
        // 5GNR set — 5GNR wins over LTE.
        assert_eq!(bitmask_to_tech(0x0000C000), AccessTech::Nr5g);
        // Only GSM bits.
        assert_eq!(bitmask_to_tech(0x00000002), AccessTech::Gsm);
        // Nothing set.
        assert_eq!(bitmask_to_tech(0), AccessTech::Unknown);
    }

    #[test]
    fn registration_mapping() {
        assert_eq!(registration_from_u32(1), RegistrationState::Home);
        assert_eq!(registration_from_u32(2), RegistrationState::Searching);
        assert_eq!(registration_from_u32(3), RegistrationState::Denied);
        assert_eq!(registration_from_u32(5), RegistrationState::Roaming);
        assert_eq!(registration_from_u32(99), RegistrationState::Unknown);
    }
}

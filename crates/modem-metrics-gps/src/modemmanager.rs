//! ModemManager `Modem.Location` backend.
//!
//! Talks to the system DBus directly via zbus. Bootstrap order per
//! modem (mirrors `modem-metrics-modemmanager`'s Signal priming):
//!
//! 1. Enumerate modems via the ObjectManager on
//!    `/org/freedesktop/ModemManager1`.
//! 2. Read each modem's `Modem.Location.Capabilities` bitmask. If
//!    zero, the modem genuinely has no GPS — emit an `Unknown`-source
//!    snapshot so consumers can detect the absence without erroring.
//! 3. Otherwise call `Setup(capabilities & (1|2|4), false)` once per
//!    modem to enable cell + GPS-RAW + GPS-NMEA, skipping CDMA-BS.
//! 4. Per-snapshot: read the `Location` property dict and decode the
//!    sources that are present.
//!
//! Latest-wins source priority: `GpsRaw` > `GpsNmea` > `Gps3gppLacCi`.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use modem_metrics_core::location::{
    CellLocation, Fix, LocationProvider, LocationSnapshot, LocationSource,
};
use modem_metrics_core::{Error, ModemId, ModemInfo, Result};
use tokio::sync::{Mutex, OnceCell};
use zbus::Connection;
use zbus::zvariant::{ObjectPath, OwnedValue, Structure};

use crate::nmea::fuse_nmea;

const PROVIDER: &str = "modemmanager-gps";
const MM_IFACE: &str = "org.freedesktop.ModemManager1.Modem";

// MMModemLocationSource bits we care about.
const SRC_3GPP_LAC_CI: u32 = 1 << 0;
const SRC_GPS_RAW: u32 = 1 << 1;
const SRC_GPS_NMEA: u32 = 1 << 2;
// CDMA-BS (1<<3) skipped: networks are EOL.

#[zbus::proxy(
    interface = "org.freedesktop.DBus.ObjectManager",
    default_service = "org.freedesktop.ModemManager1",
    default_path = "/org/freedesktop/ModemManager1"
)]
trait ObjectManager {
    fn get_managed_objects(
        &self,
    ) -> zbus::Result<
        std::collections::HashMap<
            zbus::zvariant::OwnedObjectPath,
            std::collections::HashMap<
                String,
                std::collections::HashMap<String, OwnedValue>,
            >,
        >,
    >;
}

#[zbus::proxy(
    interface = "org.freedesktop.ModemManager1.Modem.Location",
    default_service = "org.freedesktop.ModemManager1"
)]
trait Location {
    #[zbus(property)]
    fn capabilities(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn enabled(&self) -> zbus::Result<u32>;
    #[zbus(property)]
    fn location(&self) -> zbus::Result<std::collections::HashMap<u32, OwnedValue>>;
    fn setup(&self, sources: u32, signal_location: bool) -> zbus::Result<()>;
}

/// Reads location from ModemManager. Cheap to clone — connection and
/// the "Setup already called for this path" set are shared via `Arc`.
#[derive(Clone)]
pub struct ModemManagerLocationProvider {
    conn: Arc<OnceCell<Connection>>,
    primed: Arc<Mutex<HashSet<String>>>,
    /// Modems we've decided have no GPS at all (Capabilities==0 or
    /// Setup permanently failed). Keyed by DBus path so we don't spam
    /// retries on a known-no-GPS modem every poll.
    no_gps: Arc<Mutex<HashSet<String>>>,
}

impl Default for ModemManagerLocationProvider {
    fn default() -> Self {
        Self {
            conn: Arc::new(OnceCell::new()),
            primed: Arc::new(Mutex::new(HashSet::new())),
            no_gps: Arc::new(Mutex::new(HashSet::new())),
        }
    }
}

impl ModemManagerLocationProvider {
    pub fn new() -> Self {
        Self::default()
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

    /// Enable the location sources we want. Returns the mask actually
    /// requested (could be 0 if the modem has no GPS).
    async fn prime(&self, conn: &Connection, path: &str) -> u32 {
        {
            let primed = self.primed.lock().await;
            if primed.contains(path) {
                return SRC_3GPP_LAC_CI | SRC_GPS_RAW | SRC_GPS_NMEA;
            }
        }
        if self.no_gps.lock().await.contains(path) {
            return 0;
        }

        let owned_path = match ObjectPath::try_from(path) {
            Ok(p) => p,
            Err(e) => {
                tracing::debug!(path, error = %e, "invalid modem object path");
                return 0;
            }
        };
        let proxy = match LocationProxy::builder(conn).path(owned_path) {
            Ok(b) => match b.build().await {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!(path, error = %e, "Location proxy build failed");
                    return 0;
                }
            },
            Err(e) => {
                tracing::debug!(path, error = %e, "Location proxy path failed");
                return 0;
            }
        };

        let caps = proxy.capabilities().await.unwrap_or(0);
        let want = caps & (SRC_3GPP_LAC_CI | SRC_GPS_RAW | SRC_GPS_NMEA);
        if want == 0 {
            self.no_gps.lock().await.insert(path.to_string());
            return 0;
        }
        match proxy.setup(want, false).await {
            Ok(()) => {
                self.primed.lock().await.insert(path.to_string());
                want
            }
            Err(e) => {
                tracing::warn!(path, error = %e, "Location.Setup failed; will not retry");
                self.no_gps.lock().await.insert(path.to_string());
                0
            }
        }
    }
}

#[async_trait]
impl LocationProvider for ModemManagerLocationProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn available(&self) -> bool {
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
            // Bare `ModemInfo` — sibling RF provider gives the
            // detailed identity. Same `id` lets consumers correlate.
            out.push(ModemInfo {
                id: ModemId(path_str.clone()),
                provider: PROVIDER.to_string(),
                manufacturer: None,
                model: None,
                imei: None,
                iccid: None,
                interface: None,
                object_path: Some(path_str.clone()),
            });
        }
        Ok(out)
    }

    async fn snapshot(&self, id: &ModemId) -> Result<LocationSnapshot> {
        let conn = self.connection().await?;
        let want = self.prime(conn, &id.0).await;
        if want == 0 {
            return Ok(LocationSnapshot {
                modem_id: id.clone(),
                fix: None,
                cell: None,
                source: LocationSource::Unknown,
                at: SystemTime::now(),
            });
        }

        let owned_path =
            ObjectPath::try_from(id.0.as_str()).map_err(|e| Error::Parse(format!("bad path: {e}")))?;
        let proxy = LocationProxy::builder(conn)
            .path(owned_path)
            .map_err(map_zbus)?
            .build()
            .await
            .map_err(map_zbus)?;
        let dict = proxy.location().await.map_err(map_zbus)?;

        let mut fix: Option<Fix> = None;
        let mut cell: Option<CellLocation> = None;
        let mut source = LocationSource::Unknown;

        // Iterate in priority order so `latest wins` collapses cleanly.
        if let Some(v) = dict.get(&SRC_GPS_RAW)
            && let Some(f) = decode_gps_raw(v)
        {
            fix = Some(f);
            source = LocationSource::GpsRaw;
        }
        if fix.is_none()
            && let Some(v) = dict.get(&SRC_GPS_NMEA)
            && let Some(s) = string_of(v)
            && let Some(f) = fuse_nmea(&s)
        {
            fix = Some(f);
            source = LocationSource::GpsNmea;
        }
        if let Some(v) = dict.get(&SRC_3GPP_LAC_CI)
            && let Some(c) = decode_3gpp_lac_ci(v)
        {
            cell = Some(c);
            if matches!(source, LocationSource::Unknown) {
                source = LocationSource::Gps3gppLacCi;
            }
        }

        Ok(LocationSnapshot {
            modem_id: id.clone(),
            fix,
            cell,
            source,
            at: SystemTime::now(),
        })
    }
}

/// Decode the GPS-RAW struct: `(udddddts)` = mask + lat + lon + alt +
/// accuracy + speed + utc + heading. Different MM versions order the
/// trailing fields slightly differently; we read positionally and
/// tolerate missing trailing fields.
fn decode_gps_raw(v: &OwnedValue) -> Option<Fix> {
    use zbus::zvariant::Value;
    let value: Value = v.clone().into();
    let s: Structure = value.try_into().ok()?;
    let fields = s.fields();
    // Skip the mask (first u32) — we already know which source bit
    // populated us.
    let mut iter = fields.iter().skip(1);
    let lat = double_of(iter.next()?)?;
    let lon = double_of(iter.next()?)?;
    Some(Fix {
        lat,
        lon,
        alt_m: iter.next().and_then(double_of).map(|f| f as f32),
        accuracy_m: iter.next().and_then(double_of).map(|f| f as f32),
        speed_mps: iter.next().and_then(double_of).map(|f| f as f32),
        utc: None, // u64 epoch follows but format varies — leave to consumer.
        heading_deg: iter.next().and_then(double_of).map(|f| f as f32),
    })
}

fn decode_3gpp_lac_ci(v: &OwnedValue) -> Option<CellLocation> {
    use zbus::zvariant::Value;
    let value: Value = v.clone().into();
    let s: Structure = value.try_into().ok()?;
    let fields = s.fields();
    let mut iter = fields.iter();
    let mcc = iter.next().and_then(string_of_v);
    let mnc = iter.next().and_then(string_of_v);
    let lac = iter.next().and_then(u32_of_v);
    let cid = iter.next().and_then(u32_of_v).map(|n| n as u64);
    let tac = iter.next().and_then(u32_of_v);
    let mcc_mnc = match (mcc, mnc) {
        (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => Some(format!("{a}{b}")),
        _ => None,
    };
    Some(CellLocation {
        mcc_mnc,
        lac,
        cid,
        tac,
    })
}

fn string_of(v: &OwnedValue) -> Option<String> {
    use zbus::zvariant::Value;
    match Value::from(v.clone()) {
        Value::Str(s) => Some(s.to_string()),
        _ => None,
    }
}

fn string_of_v(v: &zbus::zvariant::Value<'_>) -> Option<String> {
    if let zbus::zvariant::Value::Str(s) = v {
        Some(s.to_string())
    } else {
        None
    }
}

fn double_of(v: &zbus::zvariant::Value<'_>) -> Option<f64> {
    if let zbus::zvariant::Value::F64(f) = v {
        Some(*f)
    } else {
        None
    }
}

fn u32_of_v(v: &zbus::zvariant::Value<'_>) -> Option<u32> {
    match v {
        zbus::zvariant::Value::U32(n) => Some(*n),
        zbus::zvariant::Value::I32(n) => Some(*n as u32),
        _ => None,
    }
}

fn map_zbus(e: zbus::Error) -> Error {
    Error::Unavailable(PROVIDER, e.to_string())
}

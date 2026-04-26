//! Location / GPS data from cellular modems.
//!
//! Cellular modems double as GPS receivers and as cell-based location
//! sources (the modem reports the cell tower it's camped on; latitude
//! and longitude are inferred from a cell-tower database). The shape
//! that surfaces both is small enough to share across providers:
//!
//! - [`Fix`] — actual lat/lon from GPS (or from network-assisted A-GPS).
//! - [`CellLocation`] — MCC/MNC/LAC/CID/TAC reported by the radio.
//! - [`LocationSource`] — which of the above produced this snapshot.
//!
//! Like RF metrics, all numeric fields are optional: providers populate
//! what they can read, consumers treat missing fields as "unknown".
//!
//! [`LocationProvider`] is a separate trait from [`crate::ModemProvider`]
//! because many modems have no GPS hardware at all and forcing every
//! modem provider to either implement or stub the methods is wrong.

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{ModemId, ModemInfo, Result};

/// A position fix. Coordinates are in WGS-84 decimal degrees.
///
/// Fields that the modem doesn't report stay `None`. A struct with
/// `lat`/`lon` set but everything else empty is a valid 2D fix.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fix {
    pub lat: f64,
    pub lon: f64,
    pub alt_m: Option<f32>,
    pub accuracy_m: Option<f32>,
    pub speed_mps: Option<f32>,
    pub heading_deg: Option<f32>,
    /// UTC timestamp of the fix as reported by the GNSS receiver,
    /// not the wall-clock at read time. Often lags `at` by a second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utc: Option<SystemTime>,
}

/// Cell-tower identity reported by the modem. None of the fields are
/// individually guaranteed: a modem in coverage with `mcc_mnc` set but
/// `cid` missing is a real, observable state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellLocation {
    pub mcc_mnc: Option<String>,
    pub lac: Option<u32>,
    pub cid: Option<u64>,
    pub tac: Option<u32>,
}

/// Origin of a [`LocationSnapshot`]. Mirrors ModemManager's
/// `MMModemLocationSource` mask plus a catch-all for AT-vendor backends.
///
/// `Unknown` is used when a provider returns an empty snapshot for a
/// modem with no location capability — preferable to erroring per-poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationSource {
    /// `MM_MODEM_LOCATION_SOURCE_3GPP_LAC_CI` — cell-tower identity only.
    Gps3gppLacCi,
    /// `MM_MODEM_LOCATION_SOURCE_GPS_RAW` — structured lat/lon/alt/...
    GpsRaw,
    /// `MM_MODEM_LOCATION_SOURCE_GPS_NMEA` — raw NMEA sentence stream.
    GpsNmea,
    /// `MM_MODEM_LOCATION_SOURCE_CDMA_BS` — base-station triangulation.
    CdmaBs,
    /// AT-vendor command output (Quectel `+QGPSLOC`, SimCom `+CGPSINFO`, ...).
    AtVendor,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocationSnapshot {
    pub modem_id: ModemId,
    pub fix: Option<Fix>,
    pub cell: Option<CellLocation>,
    pub source: LocationSource,
    #[serde(with = "crate::ts_millis")]
    pub at: SystemTime,
}

/// Async provider of [`LocationSnapshot`]s.
///
/// Modeled after [`crate::ModemProvider`] but yields location instead of
/// RF. Implementations that talk to ModemManager and a sibling
/// `ModemManagerProvider` can both be wired into the same process; they
/// share the system bus implicitly through zbus's internal `Arc`-based
/// connection sharing.
#[async_trait]
pub trait LocationProvider: Send + Sync + 'static {
    fn name(&self) -> &'static str;

    /// Health check. Returns `false` if the underlying backend is
    /// missing entirely (ModemManager not running, GPS UART absent).
    async fn available(&self) -> bool {
        true
    }

    /// Discover modems this provider can read location from. The
    /// returned [`ModemInfo`] should match the one a sibling
    /// `ModemProvider` returns for the same physical modem so callers
    /// can correlate by [`ModemId`].
    async fn list(&self) -> Result<Vec<ModemInfo>>;

    /// Read a fresh location snapshot for one modem.
    async fn snapshot(&self, id: &ModemId) -> Result<LocationSnapshot>;

    /// Default impl: list then snapshot per modem, errors logged at warn.
    async fn snapshot_all(&self) -> Result<Vec<LocationSnapshot>> {
        let modems = self.list().await?;
        let mut out = Vec::with_capacity(modems.len());
        for m in modems {
            match self.snapshot(&m.id).await {
                Ok(s) => out.push(s),
                Err(e) => tracing::warn!(provider = self.name(), modem = %m.id, error = %e, "location snapshot failed"),
            }
        }
        Ok(out)
    }

    /// Device paths this provider needs exclusive access to. Same
    /// semantics as [`crate::ModemProvider::exclusive_claims`]: an
    /// AT-GPS provider talking to `/dev/ttyUSB1` claims it; a
    /// ModemManager-backed provider talks DBus and claims nothing.
    fn exclusive_claims(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Type-erased handle for collections of location providers.
pub type DynLocationProvider = Arc<dyn LocationProvider>;

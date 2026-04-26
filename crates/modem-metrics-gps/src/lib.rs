//! Location / GPS providers for `modem-metrics`.
//!
//! Two backends, gated by features:
//!
//! - [`modemmanager::ModemManagerLocationProvider`] — reads location
//!   over the system DBus from `org.freedesktop.ModemManager1.Modem.Location`.
//!   Handles 3GPP-LAC-CI cell identity, GPS-RAW structured fixes, and
//!   GPS-NMEA sentence streams. Skips CDMA-BS by default.
//! - [`at::AtLocationProvider`] — reads location over a serial port using
//!   vendor AT commands. Detects Quectel (`AT+QGPSLOC`), SimCom
//!   (`AT+CGPSINFO`), and Telit (`AT$GPSACP`) on first connect.
//!
//! Both produce [`modem_metrics_core::location::LocationSnapshot`]
//! values so consumers can correlate location with RF metrics by
//! [`modem_metrics_core::ModemId`].

#[cfg(feature = "modemmanager")]
pub mod modemmanager;

#[cfg(feature = "at")]
pub mod at;

#[cfg(any(feature = "at", feature = "modemmanager"))]
pub(crate) mod nmea;

#[cfg(feature = "at")]
pub(crate) mod vendor;

#[cfg(feature = "modemmanager")]
pub use modemmanager::ModemManagerLocationProvider;

#[cfg(feature = "at")]
pub use at::{AtLocationConfig, AtLocationProvider};

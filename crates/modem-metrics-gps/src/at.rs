//! AT-command location backend.
//!
//! One serial port = one modem. The provider claims its device path
//! through [`exclusive_claims`][lp] so a sibling AT modem provider on
//! a different port (e.g. `/dev/ttyUSB2` for control, `/dev/ttyUSB1`
//! for GPS NMEA) doesn't collide.
//!
//! [lp]: modem_metrics_core::location::LocationProvider::exclusive_claims
//!
//! Vendor detection runs once on first connection (`AT+CGMI`); the
//! result is cached so subsequent snapshots are a single command
//! exchange. Unknown vendors → no fix, never error.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use modem_metrics_core::location::{
    Fix, LocationProvider, LocationSnapshot, LocationSource,
};
use modem_metrics_core::{Error, ModemId, ModemInfo, Result};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, OnceCell};
use tokio_serial::{SerialPortBuilderExt, SerialStream};

use crate::nmea::dmm_to_dd;
use crate::vendor::VendorTag;

const PROVIDER: &str = "at-gps";

/// Configuration for an AT-GPS link.
#[derive(Debug, Clone)]
pub struct AtLocationConfig {
    pub device: String,
    pub baud: u32,
    pub response_timeout: Duration,
}

impl AtLocationConfig {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            baud: 115_200,
            response_timeout: Duration::from_millis(800),
        }
    }

    pub fn with_baud(mut self, baud: u32) -> Self {
        self.baud = baud;
        self
    }

    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }
}

#[derive(Clone)]
pub struct AtLocationProvider {
    config: AtLocationConfig,
    port: Arc<Mutex<Option<SerialStream>>>,
    /// Vendor tag detected on first connect. Cached so subsequent
    /// snapshots skip the CGMI round-trip.
    vendor: Arc<OnceCell<VendorTag>>,
    /// Whether we've already issued the per-vendor enable command.
    /// Independent of `vendor` because `Unknown` vendors skip enable.
    enabled: Arc<Mutex<bool>>,
}

impl AtLocationProvider {
    pub fn new(config: AtLocationConfig) -> Self {
        Self {
            config,
            port: Arc::new(Mutex::new(None)),
            vendor: Arc::new(OnceCell::new()),
            enabled: Arc::new(Mutex::new(false)),
        }
    }

    async fn ensure_open(&self) -> Result<tokio::sync::MutexGuard<'_, Option<SerialStream>>> {
        let mut guard = self.port.lock().await;
        if guard.is_none() {
            let port = tokio_serial::new(&self.config.device, self.config.baud)
                .timeout(self.config.response_timeout)
                .open_native_async()
                .map_err(|e| {
                    Error::Unavailable(PROVIDER, format!("open {}: {e}", self.config.device))
                })?;
            *guard = Some(port);
        }
        Ok(guard)
    }

    /// Send one AT command, return the (terminator-stripped) text.
    /// Drops the port and reopens on EOF / IO error so the next call
    /// retries cleanly.
    async fn send(&self, command: &str) -> Result<String> {
        let mut guard = self.ensure_open().await?;
        let port = guard.as_mut().expect("just opened");
        let full = format!("{command}\r\n");
        tokio::time::timeout(
            self.config.response_timeout,
            port.write_all(full.as_bytes()),
        )
        .await
        .map_err(|_| Error::Parse("AT write timeout".into()))?
        .map_err(|e| Error::Unavailable(PROVIDER, format!("write: {e}")))?;

        let port = guard.as_mut().expect("still open");
        let mut reader = BufReader::new(port);
        let mut accumulated = String::new();
        let read_deadline = tokio::time::Instant::now() + self.config.response_timeout;
        loop {
            let mut line = String::new();
            let remaining = read_deadline.saturating_duration_since(tokio::time::Instant::now());
            let read_res = tokio::time::timeout(remaining, reader.read_line(&mut line)).await;
            match read_res {
                Ok(Ok(0)) => {
                    *guard = None;
                    return Err(Error::Unavailable(PROVIDER, "EOF".into()));
                }
                Ok(Ok(_)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if trimmed == "OK" {
                        return Ok(accumulated);
                    }
                    if trimmed.starts_with("ERROR") || trimmed.starts_with("+CME ERROR") {
                        return Err(Error::Parse(format!("AT error: {trimmed}")));
                    }
                    if trimmed == command {
                        continue;
                    }
                    if !accumulated.is_empty() {
                        accumulated.push('\n');
                    }
                    accumulated.push_str(trimmed);
                }
                Ok(Err(e)) => {
                    *guard = None;
                    return Err(Error::Unavailable(PROVIDER, format!("read: {e}")));
                }
                Err(_) => {
                    return Err(Error::Parse(format!("AT read timeout for `{command}`")));
                }
            }
        }
    }

    async fn try_send(&self, command: &str) -> Option<String> {
        self.send(command).await.ok()
    }

    async fn vendor(&self) -> VendorTag {
        if let Some(v) = self.vendor.get() {
            return *v;
        }
        let banner = self.try_send("AT+CGMI").await.unwrap_or_default();
        let v = VendorTag::from_cgmi(&banner);
        let _ = self.vendor.set(v);
        v
    }

    /// Issue the vendor enable command once. Idempotent across calls.
    async fn ensure_enabled(&self, vendor: VendorTag) {
        if vendor == VendorTag::Unknown {
            return;
        }
        let mut already = self.enabled.lock().await;
        if *already {
            return;
        }
        if let Some(cmd) = vendor.enable_command() {
            // "Already on" is the common error here; ignore it.
            let _ = self.send(cmd).await;
        }
        *already = true;
    }
}

#[async_trait]
impl LocationProvider for AtLocationProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn available(&self) -> bool {
        std::path::Path::new(&self.config.device).exists()
    }

    async fn list(&self) -> Result<Vec<ModemInfo>> {
        Ok(vec![ModemInfo {
            id: ModemId(self.config.device.clone()),
            provider: PROVIDER.to_string(),
            manufacturer: None,
            model: None,
            imei: None,
            iccid: None,
            interface: Some(self.config.device.clone()),
            object_path: None,
        }])
    }

    async fn snapshot(&self, id: &ModemId) -> Result<LocationSnapshot> {
        let vendor = self.vendor().await;
        self.ensure_enabled(vendor).await;
        let cmd = match vendor.location_command() {
            Some(c) => c,
            None => {
                return Ok(LocationSnapshot {
                    modem_id: id.clone(),
                    fix: None,
                    cell: None,
                    source: LocationSource::Unknown,
                    at: SystemTime::now(),
                });
            }
        };
        let raw = self.try_send(cmd).await.unwrap_or_default();
        let fix = match vendor {
            VendorTag::Quectel => parse_qgpsloc(&raw),
            VendorTag::SimCom => parse_cgpsinfo(&raw),
            VendorTag::Telit => parse_gpsacp(&raw),
            VendorTag::Unknown => None,
        };
        let source = if fix.is_some() {
            LocationSource::AtVendor
        } else {
            LocationSource::Unknown
        };
        Ok(LocationSnapshot {
            modem_id: id.clone(),
            fix,
            cell: None,
            source,
            at: SystemTime::now(),
        })
    }

    fn exclusive_claims(&self) -> Vec<String> {
        vec![self.config.device.clone()]
    }
}

/// Quectel `+QGPSLOC: <utc>,<lat>,<lon>,<hdop>,<alt>,<fix>,<cog>,<spkm>,<spkn>,<date>,<nsat>`
/// in mode 2 (decimal degrees, hemisphere not separated).
fn parse_qgpsloc(s: &str) -> Option<Fix> {
    let body = s.split_once("+QGPSLOC:")?.1.trim();
    let parts: Vec<&str> = body.split(',').collect();
    // Need at least lat, lon, hdop, alt — that's first 5 fields after the prefix.
    if parts.len() < 5 {
        return None;
    }
    let lat: f64 = parts.get(1)?.trim().parse().ok()?;
    let lon: f64 = parts.get(2)?.trim().parse().ok()?;
    let accuracy_m = parts.get(3).and_then(|s| s.trim().parse::<f32>().ok());
    let alt_m = parts.get(4).and_then(|s| s.trim().parse::<f32>().ok());
    let heading_deg = parts.get(6).and_then(|s| s.trim().parse::<f32>().ok());
    let speed_mps = parts
        .get(7)
        .and_then(|s| s.trim().parse::<f32>().ok())
        .map(|kmh| kmh / 3.6);
    Some(Fix {
        lat,
        lon,
        alt_m,
        accuracy_m,
        speed_mps,
        heading_deg,
        utc: None,
    })
}

/// SimCom `+CGPSINFO: <lat>,<N/S>,<lon>,<E/W>,<date>,<utc>,<alt>,<spd>,<course>`
/// with DDMM.MMMM hemisphere format. An empty `<lat>` field means no fix yet.
fn parse_cgpsinfo(s: &str) -> Option<Fix> {
    let body = s.split_once("+CGPSINFO:")?.1.trim();
    let parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 4 {
        return None;
    }
    let lat = dmm_to_dd(parts[0].trim(), parts[1].trim())?;
    let lon = dmm_to_dd(parts[2].trim(), parts[3].trim())?;
    let alt_m = parts.get(6).and_then(|s| s.trim().parse::<f32>().ok());
    let speed_mps = parts
        .get(7)
        .and_then(|s| s.trim().parse::<f32>().ok())
        .map(|knots| knots * 0.514_444);
    let heading_deg = parts.get(8).and_then(|s| s.trim().parse::<f32>().ok());
    Some(Fix {
        lat,
        lon,
        alt_m,
        accuracy_m: None,
        speed_mps,
        heading_deg,
        utc: None,
    })
}

/// Telit `$GPSACP: <utc>,<lat>,<lon>,<hdop>,<alt>,<fix>,<cog>,<spkm>,<spkn>,<date>,<nsat>`
/// with DDMM.MMMM<hemisphere> in single fields (e.g. `4807.038N`).
fn parse_gpsacp(s: &str) -> Option<Fix> {
    let body = s.split_once("$GPSACP:")?.1.trim();
    let parts: Vec<&str> = body.split(',').collect();
    if parts.len() < 5 {
        return None;
    }
    let lat = parse_telit_dmm(parts.get(1)?.trim())?;
    let lon = parse_telit_dmm(parts.get(2)?.trim())?;
    let accuracy_m = parts.get(3).and_then(|s| s.trim().parse::<f32>().ok());
    let alt_m = parts.get(4).and_then(|s| s.trim().parse::<f32>().ok());
    let heading_deg = parts.get(6).and_then(|s| s.trim().parse::<f32>().ok());
    let speed_mps = parts
        .get(7)
        .and_then(|s| s.trim().parse::<f32>().ok())
        .map(|kmh| kmh / 3.6);
    Some(Fix {
        lat,
        lon,
        alt_m,
        accuracy_m,
        speed_mps,
        heading_deg,
        utc: None,
    })
}

/// Telit fuses the hemisphere onto the end of the DMM string:
/// `4807.038N` → DD = +48.1173. Strip the trailing letter and reuse
/// the shared converter.
fn parse_telit_dmm(s: &str) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let last = s.chars().last()?;
    if !matches!(last, 'N' | 'S' | 'E' | 'W') {
        return None;
    }
    let body = &s[..s.len() - last.len_utf8()];
    let mut hem = [0u8; 4];
    let h = last.encode_utf8(&mut hem);
    dmm_to_dd(body, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quectel_qgpsloc_decimal_degrees() {
        // Mode 2 — decimal degrees, fields in spec order.
        let s = "+QGPSLOC: 092750.000,48.117300,11.516667,1.5,545.4,3,0.0,0.0,0.0,230394,12";
        let f = parse_qgpsloc(s).expect("decode");
        assert!((f.lat - 48.1173).abs() < 1e-3);
        assert!((f.lon - 11.5167).abs() < 1e-3);
        assert!(f.alt_m.is_some());
    }

    #[test]
    fn quectel_qgpsloc_no_fix_returns_none() {
        // Real "no fix" looks like `+CME ERROR: 516` — `send` errors;
        // `try_send` gives us empty string. parse_qgpsloc on empty → None.
        assert!(parse_qgpsloc("").is_none());
    }

    #[test]
    fn simcom_cgpsinfo_parses_dmm() {
        // 48° 07.038' N, 11° 31.0' E
        let s = "+CGPSINFO: 4807.038,N,01131.0,E,230394,092750.0,545.4,1.0,84.4";
        let f = parse_cgpsinfo(s).expect("decode");
        assert!((f.lat - 48.1173).abs() < 1e-3);
        assert!((f.lon - 11.5167).abs() < 1e-3);
    }

    #[test]
    fn simcom_cgpsinfo_no_fix() {
        // Empty fields = "no fix yet" — we want None, not an error.
        let s = "+CGPSINFO: ,,,,,,,,";
        assert!(parse_cgpsinfo(s).is_none());
    }

    #[test]
    fn telit_gpsacp_parses_fused_hemisphere() {
        let s = "$GPSACP: 092750,4807.038N,01131.0E,1.5,545.4,3,84.4,0.0,0.0,230394,12";
        let f = parse_gpsacp(s).expect("decode");
        assert!((f.lat - 48.1173).abs() < 1e-3);
        assert!((f.lon - 11.5167).abs() < 1e-3);
    }
}

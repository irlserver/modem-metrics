//! `NetworkScanProvider` implementation backed by ModemManager.
//!
//! Calls `org.freedesktop.ModemManager1.Modem.Modem3gpp.Scan` over DBus.
//! The wire return is `aa{sv}` — one dict per visible PLMN. We unpack
//! the small set of keys consumers actually want and drop the rest.
//!
//! Two non-obvious details:
//!
//! * zbus 5 has no per-method timeout knob and the system-bus
//!   connection we use is built with no `method_timeout`, so DBus
//!   itself will wait forever for the reply. To bound that we wrap
//!   the call in a `tokio::time::timeout` (90 s) — long enough for
//!   real scans, short enough to recover if ModemManager hangs.
//! * Some firmwares behave erratically when a scan and an attach race.
//!   A per-modem-path mutex serialises scans against snapshots taken
//!   by a sibling `ModemManagerProvider` only insofar as the consumer
//!   shares state — we cannot enforce it across provider instances,
//!   but we do enforce it within this provider so two `scan()` calls
//!   for the same modem queue rather than racing.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use modem_metrics_core::scan::{NetworkScanProvider, OperatorScan, ScanStatus};
use modem_metrics_core::{AccessTech, Error, ModemId, Result};
use tokio::sync::Mutex;
use zbus::zvariant::{ObjectPath, OwnedValue};

use crate::proxies::Modem3gppProxy;
use crate::{ModemManagerProvider, PROVIDER, bitmask_to_tech, map_zbus};

/// 3GPP scans on real hardware can run 30+ seconds. zbus has no method
/// timeout configured by default (waits forever); we cap that here so
/// a hung MM doesn't take the whole consumer down.
const SCAN_TIMEOUT: Duration = Duration::from_secs(90);

#[async_trait]
impl NetworkScanProvider for ModemManagerProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn scan(&self, id: &ModemId) -> Result<Vec<OperatorScan>> {
        let conn = self.connection().await?;
        // Per-modem mutex held across the call. Lazily initialised on
        // first use; survives across calls so two scans against the
        // same modem queue.
        let lock = self.scan_lock_for(&id.0).await;
        let _guard = lock.lock().await;

        let owned_path =
            ObjectPath::try_from(id.0.as_str()).map_err(|e| Error::Parse(format!("bad path: {e}")))?;
        let proxy = Modem3gppProxy::builder(conn)
            .path(owned_path)
            .map_err(map_zbus)?
            .build()
            .await
            .map_err(map_zbus)?;

        let raw = tokio::time::timeout(SCAN_TIMEOUT, proxy.scan())
            .await
            .map_err(|_| {
                Error::Unavailable(PROVIDER, format!("scan timeout after {SCAN_TIMEOUT:?}"))
            })?
            .map_err(map_zbus)?;
        Ok(raw.into_iter().filter_map(decode_entry).collect())
    }
}

/// Decode one operator dict. Returns `None` when `operator-code` is
/// missing — every other field is optional, but without an MCC-MNC
/// the entry is meaningless to consumers.
fn decode_entry(d: HashMap<String, OwnedValue>) -> Option<OperatorScan> {
    let mcc_mnc = d.get("operator-code").and_then(string_of)?;
    let name_long = d.get("operator-long").and_then(string_of);
    let name_short = d.get("operator-short").and_then(string_of);
    let tech = d
        .get("access-technology")
        .and_then(u32_of)
        .map(bitmask_to_tech)
        .filter(|t| !matches!(t, AccessTech::Unknown));
    let status = d
        .get("status")
        .and_then(u32_of)
        .map(ScanStatus::from_mm_u32)
        .unwrap_or(ScanStatus::Unknown);
    Some(OperatorScan {
        mcc_mnc,
        name_long,
        name_short,
        tech,
        status,
    })
}

fn string_of(v: &OwnedValue) -> Option<String> {
    use zbus::zvariant::Value;
    match Value::from(v.clone()) {
        Value::Str(s) => {
            let s = s.to_string();
            if s.is_empty() { None } else { Some(s) }
        }
        _ => None,
    }
}

fn u32_of(v: &OwnedValue) -> Option<u32> {
    use zbus::zvariant::Value;
    match Value::from(v.clone()) {
        Value::U32(n) => Some(n),
        Value::I32(n) => Some(n as u32),
        _ => None,
    }
}

impl ModemManagerProvider {
    async fn scan_lock_for(&self, path: &str) -> Arc<Mutex<()>> {
        let mut guard = self.scan_locks.lock().await;
        guard
            .entry(path.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::zvariant::{Str, Value};

    fn s(v: &str) -> OwnedValue {
        Value::Str(Str::from(v.to_string())).try_into().unwrap()
    }
    fn u(n: u32) -> OwnedValue {
        Value::U32(n).try_into().unwrap()
    }

    #[test]
    fn decode_entry_picks_tech_and_status() {
        // 0x4000 = LTE bit in MMModemAccessTechnology.
        let mut d = HashMap::new();
        d.insert("operator-code".into(), s("24201"));
        d.insert("operator-long".into(), s("Telenor"));
        d.insert("operator-short".into(), s("TNR"));
        d.insert("access-technology".into(), u(0x4000));
        d.insert("status".into(), u(2));
        let e = decode_entry(d).unwrap();
        assert_eq!(e.mcc_mnc, "24201");
        assert_eq!(e.name_long.as_deref(), Some("Telenor"));
        assert_eq!(e.tech, Some(AccessTech::Lte));
        assert_eq!(e.status, ScanStatus::Current);
    }

    #[test]
    fn decode_entry_skips_when_no_operator_code() {
        let mut d = HashMap::new();
        d.insert("operator-long".into(), s("???"));
        d.insert("status".into(), u(1));
        assert!(decode_entry(d).is_none());
    }

    #[test]
    fn decode_entry_unknown_tech_drops_to_none() {
        // Tech=0 → Unknown → filtered.
        let mut d = HashMap::new();
        d.insert("operator-code".into(), s("00101"));
        d.insert("access-technology".into(), u(0));
        d.insert("status".into(), u(1));
        let e = decode_entry(d).unwrap();
        assert!(e.tech.is_none());
        assert_eq!(e.status, ScanStatus::Available);
    }
}

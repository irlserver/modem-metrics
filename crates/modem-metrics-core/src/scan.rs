//! 3GPP network scan results — list of nearby operators visible to a modem.
//!
//! Scans are slow (10–40 s typical) and may briefly stall registration
//! state transitions on the modem. They are deliberately exposed via a
//! separate trait, [`NetworkScanProvider`], rather than as a method on
//! [`crate::ModemProvider`], so a registry's tight `snapshot_all` poll
//! never accidentally triggers one.
//!
//! Implementations should serialise concurrent scans against the same
//! modem internally — some firmwares return inconsistent results when
//! a scan and an attach race.

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::{AccessTech, ModemId, Result};

/// Availability of an operator surfaced by a network scan.
///
/// Mirrors `MMModem3gppNetworkAvailability` (and the QMI NAS equivalent):
/// `Current` is the operator the modem is presently registered with,
/// `Available` is reachable but not in use, `Forbidden` is excluded by
/// SIM rules, `Unknown` is reported by the modem but uninterpretable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanStatus {
    Unknown,
    Available,
    Current,
    Forbidden,
}

impl ScanStatus {
    /// Map the u32 used by ModemManager (and aligned with QMI). Out-of-range
    /// values fall back to [`ScanStatus::Unknown`] rather than panicking.
    pub fn from_mm_u32(n: u32) -> Self {
        match n {
            1 => ScanStatus::Available,
            2 => ScanStatus::Current,
            3 => ScanStatus::Forbidden,
            _ => ScanStatus::Unknown,
        }
    }
}

/// One operator entry from a network scan.
///
/// `mcc_mnc` is always populated (it's the dictionary key on the wire).
/// Names are best-effort: many modems return only one of long/short and
/// some return neither for unknown PLMNs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperatorScan {
    pub mcc_mnc: String,
    pub name_long: Option<String>,
    pub name_short: Option<String>,
    pub tech: Option<AccessTech>,
    pub status: ScanStatus,
}

/// Async provider of 3GPP scan results.
///
/// Separate from [`crate::ModemProvider`] because a scan call has a
/// fundamentally different cost profile (tens of seconds, possibly
/// disruptive) and consumers must opt in explicitly. The default
/// `Registry` does not poll this trait.
#[async_trait]
pub trait NetworkScanProvider: Send + Sync + 'static {
    /// Stable provider name, e.g. `"modemmanager"`.
    fn name(&self) -> &'static str;

    /// Scan for nearby 3GPP operators visible to `id`.
    ///
    /// **Blocking call**, 10–40 s typical. Do not call from a poll loop.
    /// May briefly stall the modem's registration state machine while
    /// the scan runs. Empty result is valid (no signal in range).
    async fn scan(&self, id: &ModemId) -> Result<Vec<OperatorScan>>;
}

/// Type-erased handle for collections of scan providers.
pub type DynScanProvider = Arc<dyn NetworkScanProvider>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_status_maps_mm_u32() {
        assert_eq!(ScanStatus::from_mm_u32(0), ScanStatus::Unknown);
        assert_eq!(ScanStatus::from_mm_u32(1), ScanStatus::Available);
        assert_eq!(ScanStatus::from_mm_u32(2), ScanStatus::Current);
        assert_eq!(ScanStatus::from_mm_u32(3), ScanStatus::Forbidden);
        // Future variant — degrade rather than panic.
        assert_eq!(ScanStatus::from_mm_u32(99), ScanStatus::Unknown);
    }
}

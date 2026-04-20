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

pub mod registry;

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
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegistrationState {
    Unknown,
    Searching,
    Denied,
    Home,
    Roaming,
}

/// Identity + non-varying info for a modem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModemInfo {
    pub id: ModemId,
    pub provider: String,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub imei: Option<String>,
    pub iccid: Option<String>,
    pub interface: Option<String>,
}

/// RF + registration metrics. All numeric fields are optional: providers populate
/// what they can read, consumers treat missing fields as "unknown".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RfMetrics {
    pub tech: Option<AccessTech>,
    pub registration: Option<RegistrationState>,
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

    /// Vendor-specific fields that don't fit the common schema.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extras: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModemSnapshot {
    pub info: ModemInfo,
    pub metrics: RfMetrics,
    #[serde(with = "ts_millis")]
    pub at: SystemTime,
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
                Err(e) => tracing::warn!(provider = self.name(), modem = %m.id, error = %e, "snapshot failed"),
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

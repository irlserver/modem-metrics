//! Huawei HiLink provider (E3372, E5577, B525, B618, B818, 5G CPE, ...).
//!
//! HiLink modems and routers expose a local web API at
//! `http://<device>/api/...` returning XML. We read four endpoints per
//! poll and fold them into [`RfMetrics`]:
//!
//! - `device/signal` — RSRP/RSRQ/SINR/RSSI, cell id, band, EARFCN, plus the
//!   5G NR block (`nrrsrp`, `nrband`, ...) on NSA-capable devices.
//! - `device/information` — IMEI, ICCID, model. Drives [`ModemInfo`] and the
//!   registry's IMEI dedup.
//! - `net/current-plmn` — operator name and numeric MCC/MNC.
//! - `monitoring/status` — connection + network-type, used for registration
//!   and as the tech fallback when the signal block is ambiguous.
//!
//! Unlike the NETGEAR provider, HiLink is stateful and often
//! authenticated; the session and login dance lives in [`client`]. Anything
//! we don't map to the common schema is preserved under
//! [`RfMetrics::extras`] (`huawei_signal`, `huawei_status`) so no field is
//! silently dropped.
//!
//! One provider instance fronts exactly one device. Register several (each
//! with its own [`HuaweiConfig`], including per-device credentials) to cover
//! a fleet of mixed models.

mod client;
mod xml;

use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use modem_metrics_core::{
    AccessTech, Error, ModemId, ModemInfo, ModemProvider, ModemSnapshot, ModemState,
    RegistrationState, Result, RfMetrics,
};
use serde_json::Value;

pub use client::{Credentials, HuaweiConfig};
use client::{HuaweiClient, PROVIDER, RawDevice};

#[derive(Clone)]
pub struct HuaweiProvider {
    client: Arc<HuaweiClient>,
}

impl HuaweiProvider {
    pub fn new(config: HuaweiConfig) -> Self {
        Self {
            client: Arc::new(HuaweiClient::new(config)),
        }
    }

    /// Run the blocking HiLink session on a dedicated thread. `ureq` is sync
    /// and the session holds a `std::sync::Mutex`, so the whole exchange
    /// belongs on `spawn_blocking` to keep the tokio runtime healthy (same
    /// reasoning as the NETGEAR provider).
    async fn fetch(&self) -> Result<RawDevice> {
        let client = self.client.clone();
        tokio::task::spawn_blocking(move || client.fetch())
            .await
            .map_err(|e| Error::Unavailable(PROVIDER, format!("blocking join: {e}")))?
    }
}

#[async_trait]
impl ModemProvider for HuaweiProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn available(&self) -> bool {
        let client = self.client.clone();
        tokio::task::spawn_blocking(move || client.probe())
            .await
            .map(|r| r.is_ok())
            .unwrap_or(false)
    }

    async fn list(&self) -> Result<Vec<ModemInfo>> {
        let raw = self.fetch().await?;
        Ok(vec![info_from(&raw, self.client.base_url())])
    }

    async fn snapshot(&self, _id: &ModemId) -> Result<ModemSnapshot> {
        let raw = self.fetch().await?;
        Ok(snapshot_from(raw, self.client.base_url()))
    }

    /// One HTTP round per device already yields everything; override the
    /// default list-then-snapshot loop so we don't double-fetch.
    async fn snapshot_all(&self) -> Result<Vec<ModemSnapshot>> {
        let raw = self.fetch().await?;
        Ok(vec![snapshot_from(raw, self.client.base_url())])
    }
}

fn snapshot_from(raw: RawDevice, base_url: &str) -> ModemSnapshot {
    ModemSnapshot {
        info: info_from(&raw, base_url),
        metrics: metrics_from(&raw),
        at: SystemTime::now(),
    }
}

fn info_from(raw: &RawDevice, base_url: &str) -> ModemInfo {
    let info = &raw.information;
    let imei = xml::text(info, "Imei");
    ModemInfo {
        // Prefer IMEI so the id survives reconnects and feeds registry
        // dedup; fall back to the device URL otherwise.
        id: ModemId(imei.clone().unwrap_or_else(|| base_url.to_string())),
        provider: PROVIDER.to_string(),
        manufacturer: Some("Huawei".to_string()),
        model: xml::text(info, "DeviceName"),
        imei,
        iccid: xml::text(info, "Iccid"),
        interface: None,
        object_path: None,
    }
}

fn metrics_from(raw: &RawDevice) -> RfMetrics {
    let mut m = RfMetrics::default();
    let sig = &raw.signal;
    let status = &raw.status;
    let plmn = &raw.plmn;

    // RF — values carry unit suffixes ("-95dBm"), stripped by leading_f32.
    m.rssi_dbm = xml::leading_f32(sig, "rssi");
    m.rsrp_dbm = xml::leading_f32(sig, "rsrp");
    m.rsrq_db = xml::leading_f32(sig, "rsrq");
    m.sinr_db = xml::leading_f32(sig, "sinr");
    m.cell_id = xml::first_u64(sig, "cell_id");
    m.earfcn = xml::first_u32(sig, "earfcn");
    m.band = xml::text(sig, "band");

    m.tech = Some(detect_tech(sig, status));
    m.registration = Some(detect_registration(status));
    m.state = detect_state(status);

    // Operator identity from the PLMN endpoint.
    m.operator = xml::text(plmn, "FullName").or_else(|| xml::text(plmn, "ShortName"));
    m.mcc_mnc = xml::text(plmn, "Numeric");

    // Preserve the full vendor blocks rather than forcing the long tail of
    // HiLink fields (pci, enodeb_id, txpower, NR detail, battery, ...) into
    // the common schema.
    if !sig.is_empty() {
        m.extras.insert("huawei_signal".into(), map_to_json(sig));
    }
    if !status.is_empty() {
        m.extras.insert("huawei_status".into(), map_to_json(status));
    }

    m
}

/// Pick the access technology. The signal block's NR fields are the most
/// reliable discriminator (a populated `nrrsrp`/`nrband` alongside LTE means
/// NSA 5G); fall back to `monitoring/status`'s numeric `CurrentNetworkType`
/// when the signal block is sparse.
fn detect_tech(
    sig: &std::collections::BTreeMap<String, String>,
    status: &std::collections::BTreeMap<String, String>,
) -> AccessTech {
    let has_nr = xml::text(sig, "nrrsrp").is_some() || xml::text(sig, "nrband").is_some();
    let has_lte = xml::text(sig, "rsrp").is_some() || xml::text(sig, "earfcn").is_some();
    if has_nr && has_lte {
        return AccessTech::Nr5gNsa;
    }
    if has_nr {
        return AccessTech::Nr5g;
    }
    if let Some(net_type) = status.get("CurrentNetworkType") {
        let t = tech_from_network_type(net_type.trim());
        if t != AccessTech::Unknown {
            return t;
        }
    }
    if has_lte {
        return AccessTech::Lte;
    }
    AccessTech::Unknown
}

/// Map Huawei's numeric `CurrentNetworkType` to a common tech. Codes follow
/// the long-standing HiLink web-UI table; unknown/future codes degrade to
/// `Unknown` rather than guessing.
fn tech_from_network_type(code: &str) -> AccessTech {
    match code {
        "1" | "2" | "3" => AccessTech::Gsm, // GSM / GPRS / EDGE
        "4" | "8" => AccessTech::Umts,      // WCDMA / TD-SCDMA
        "5" | "6" | "7" | "9" | "17" | "18" => AccessTech::Hspa, // HSDPA..HSPA+
        "19" => AccessTech::Lte,
        // HiLink reports NSA 5G as 101 on most firmware.
        "101" => AccessTech::Nr5gNsa,
        _ => AccessTech::Unknown,
    }
}

/// Registration from `monitoring/status`. `ConnectionStatus` 901 == the data
/// session is up; `RoamingStatus` 1 distinguishes roaming from home.
fn detect_registration(status: &std::collections::BTreeMap<String, String>) -> RegistrationState {
    let roaming = status
        .get("RoamingStatus")
        .map(|s| s.trim() == "1")
        .unwrap_or(false);
    match status.get("ConnectionStatus").map(|s| s.trim()) {
        Some("901") => {
            if roaming {
                RegistrationState::Roaming
            } else {
                RegistrationState::Home
            }
        }
        Some("904") => RegistrationState::Searching, // connecting
        _ => RegistrationState::Unknown,
    }
}

/// Surface the data-session lifecycle as [`ModemState`] where HiLink has a
/// clean equivalent; leave `None` otherwise (the convention for providers
/// without a true MM-style state machine).
fn detect_state(status: &std::collections::BTreeMap<String, String>) -> Option<ModemState> {
    match status.get("ConnectionStatus").map(|s| s.trim()) {
        Some("901") => Some(ModemState::Connected),
        Some("902" | "905" | "906" | "907" | "908" | "909") => Some(ModemState::Disabled),
        Some("903") => Some(ModemState::Disconnecting),
        Some("904") => Some(ModemState::Connecting),
        _ => None,
    }
}

fn map_to_json(map: &std::collections::BTreeMap<String, String>) -> Value {
    Value::Object(
        map.iter()
            .map(|(k, v)| (k.clone(), Value::String(v.clone())))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xml::parse_flat;

    fn raw(signal: &str, info: &str, plmn: &str, status: &str) -> RawDevice {
        RawDevice {
            information: parse_flat(info),
            signal: parse_flat(signal),
            plmn: parse_flat(plmn),
            status: parse_flat(status),
        }
    }

    #[test]
    fn maps_lte_signal() {
        let r = raw(
            r#"<response><rsrp>-95dBm</rsrp><rsrq>-10dB</rsrq><sinr>9dB</sinr>
               <rssi>-65dBm</rssi><cell_id>12345678</cell_id><band>3</band>
               <earfcn>1850</earfcn><pci>123</pci></response>"#,
            r#"<response><DeviceName>B525s-23a</DeviceName><Imei>867070010000000</Imei>
               <Iccid>89470000000000000000</Iccid></response>"#,
            r#"<response><FullName>Telenor</FullName><Numeric>24201</Numeric></response>"#,
            r#"<response><ConnectionStatus>901</ConnectionStatus><RoamingStatus>0</RoamingStatus>
               <CurrentNetworkType>19</CurrentNetworkType></response>"#,
        );
        let m = metrics_from(&r);
        assert_eq!(m.tech, Some(AccessTech::Lte));
        assert_eq!(m.rsrp_dbm, Some(-95.0));
        assert_eq!(m.rsrq_db, Some(-10.0));
        assert_eq!(m.sinr_db, Some(9.0));
        assert_eq!(m.cell_id, Some(12345678));
        assert_eq!(m.band.as_deref(), Some("3"));
        assert_eq!(m.earfcn, Some(1850));
        assert_eq!(m.operator.as_deref(), Some("Telenor"));
        assert_eq!(m.mcc_mnc.as_deref(), Some("24201"));
        assert_eq!(m.registration, Some(RegistrationState::Home));
        assert_eq!(m.state, Some(ModemState::Connected));
        assert!(m.extras.contains_key("huawei_signal"));

        let info = info_from(&r, "http://192.168.8.1");
        assert_eq!(info.imei.as_deref(), Some("867070010000000"));
        assert_eq!(info.id.0, "867070010000000");
        assert_eq!(info.model.as_deref(), Some("B525s-23a"));
    }

    #[test]
    fn detects_nsa_5g_from_nr_block() {
        let r = raw(
            r#"<response><rsrp>-90dBm</rsrp><earfcn>1850</earfcn>
               <nrrsrp>-80dBm</nrrsrp><nrband>n78</nrband></response>"#,
            "<response></response>",
            "<response></response>",
            "<response><ConnectionStatus>901</ConnectionStatus></response>",
        );
        assert_eq!(metrics_from(&r).tech, Some(AccessTech::Nr5gNsa));
    }

    #[test]
    fn roaming_flag_changes_registration() {
        let r = raw(
            "<response></response>",
            "<response></response>",
            "<response></response>",
            r#"<response><ConnectionStatus>901</ConnectionStatus>
               <RoamingStatus>1</RoamingStatus></response>"#,
        );
        assert_eq!(
            metrics_from(&r).registration,
            Some(RegistrationState::Roaming)
        );
    }

    #[test]
    fn falls_back_to_url_id_without_imei() {
        let r = raw(
            "<response></response>",
            "<response><DeviceName>E3372</DeviceName></response>",
            "<response></response>",
            "<response></response>",
        );
        let info = info_from(&r, "http://192.168.8.1");
        assert_eq!(info.id.0, "http://192.168.8.1");
        assert!(info.imei.is_none());
    }
}

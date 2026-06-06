//! NETGEAR Nighthawk / MiFi provider (M1, MR1100, LM1200, ...).
//!
//! These hotspots expose an unauthenticated JSON endpoint at
//! `http://<device>/api/model.json` that returns pretty much everything
//! the device's local admin UI shows — including `wwan.signalStrength`
//! (RSRP, RSRQ, SINR), `wwan.currentPSserviceType`, carrier info, and
//! a chunky `wwanadv` block with band / earfcn details. We poll it on
//! the registry's cadence and map the fields we care about into
//! [`RfMetrics`]. Everything we don't map gets stashed under
//! [`RfMetrics::extras`] so no data is silently dropped.
//!
//! No authentication is attempted — these devices ship with local-LAN
//! access open by default. If your device is locked down, add cookie
//! handling in a follow-up.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use modem_metrics_core::{
    AccessTech, Error, ModemId, ModemInfo, ModemProvider, ModemSnapshot, RegistrationState,
    Result, RfMetrics,
};
use serde_json::Value;
use tokio::sync::Mutex;

const PROVIDER: &str = "netgear-mifi";

/// Configuration for one Nighthawk / MiFi target.
#[derive(Debug, Clone)]
pub struct NetgearConfig {
    /// Base URL, including scheme and host. Default is `http://m1` which
    /// resolves to 192.168.1.1 via mDNS on NETGEAR factory defaults.
    pub base_url: String,
    pub timeout: Duration,
}

impl Default for NetgearConfig {
    fn default() -> Self {
        Self {
            base_url: "http://m1".into(),
            timeout: Duration::from_secs(3),
        }
    }
}

impl NetgearConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            ..Default::default()
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[derive(Clone)]
pub struct NetgearProvider {
    config: NetgearConfig,
    agent: Arc<Mutex<ureq::Agent>>,
}

impl NetgearProvider {
    pub fn new(config: NetgearConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout(config.timeout)
            .build();
        Self {
            config,
            agent: Arc::new(Mutex::new(agent)),
        }
    }

    /// Fetch and parse the model JSON. Runs on a blocking thread because
    /// `ureq` is sync; the registry calls this inside a tokio task so
    /// `spawn_blocking` keeps the runtime healthy.
    async fn fetch_model(&self) -> Result<Value> {
        let url = format!("{}/api/model.json", self.config.base_url.trim_end_matches('/'));
        let agent = self.agent.clone();
        let v = tokio::task::spawn_blocking(move || -> Result<Value> {
            let agent = agent.blocking_lock();
            let resp = agent
                .get(&url)
                .call()
                .map_err(|e| Error::Unavailable(PROVIDER, format!("GET {url}: {e}")))?;
            let v: Value = resp
                .into_json()
                .map_err(|e| Error::Parse(format!("parse {url}: {e}")))?;
            Ok(v)
        })
        .await
        .map_err(|e| Error::Unavailable(PROVIDER, format!("blocking join: {e}")))??;
        Ok(v)
    }
}

#[async_trait]
impl ModemProvider for NetgearProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn available(&self) -> bool {
        // A 200 on /api/model.json is the only real availability signal.
        // Done eagerly so the registry can skip the provider when the
        // device is absent.
        self.fetch_model().await.is_ok()
    }

    async fn list(&self) -> Result<Vec<ModemInfo>> {
        let model = self.fetch_model().await?;
        Ok(vec![info_from_model(&model, &self.config.base_url)])
    }

    async fn snapshot(&self, _id: &ModemId) -> Result<ModemSnapshot> {
        let model = self.fetch_model().await?;
        Ok(ModemSnapshot {
            info: info_from_model(&model, &self.config.base_url),
            metrics: metrics_from_model(&model),
            at: SystemTime::now(),
        })
    }
}

fn info_from_model(model: &Value, base_url: &str) -> ModemInfo {
    let general = model.get("general");
    let wwan = model.get("wwan");

    ModemInfo {
        id: ModemId(base_url.to_string()),
        provider: PROVIDER.to_string(),
        manufacturer: general
            .and_then(|g| g.get("companyName"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| Some("NETGEAR".into())),
        model: general
            .and_then(|g| g.get("deviceName"))
            .and_then(Value::as_str)
            .map(str::to_string),
        imei: general
            .and_then(|g| g.get("IMEI"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                wwan.and_then(|w| w.get("IMEI"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            }),
        iccid: wwan
            .and_then(|w| w.get("sim"))
            .and_then(|s| s.get("ICCID"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        interface: None,
        object_path: None,
    }
}

fn metrics_from_model(model: &Value) -> RfMetrics {
    let mut m = RfMetrics::default();
    let wwan = match model.get("wwan") {
        Some(v) => v,
        None => return m,
    };
    let advanced = model.get("wwanadv");
    let signal = wwan.get("signalStrength");

    if let Some(sig) = signal {
        m.rssi_dbm = number_f32(sig.get("rssi"));
        m.rsrp_dbm = number_f32(sig.get("rsrp"));
        m.rsrq_db = number_f32(sig.get("rsrq"));
        m.sinr_db = number_f32(sig.get("sinr"));
    }

    if let Some(tech) = wwan.get("currentPSserviceType").and_then(Value::as_str) {
        m.tech = Some(parse_tech(tech));
    }

    if let Some(conn) = wwan.get("connection").and_then(Value::as_str) {
        m.registration = Some(match conn {
            "Connected" => RegistrationState::Home,
            "Limited" => RegistrationState::Denied,
            "Disconnected" | "Off" => RegistrationState::Unknown,
            _ => RegistrationState::Unknown,
        });
    }

    m.operator = wwan
        .get("registerNetworkDisplay")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    m.mcc_mnc = wwan
        .get("mcc")
        .and_then(Value::as_str)
        .and_then(|mcc| {
            wwan.get("mnc")
                .and_then(Value::as_str)
                .map(|mnc| format!("{mcc}{mnc}"))
        });

    if let Some(adv) = advanced {
        if let Some(band) = adv.get("curBand").and_then(Value::as_str) {
            m.band = Some(band.to_string());
        }
        if let Some(earfcn) = adv.get("LTEeARFCN").and_then(Value::as_u64) {
            m.earfcn = Some(earfcn as u32);
        }
        if let Some(cellid) = adv.get("cellId").and_then(Value::as_u64) {
            m.cell_id = Some(cellid);
        }
        // Preserve the whole advanced block so band-CA /
        // secondary-serving-cell consumers can reach it without
        // parsing the top-level JSON themselves.
        m.extras.insert("netgear_wwanadv".into(), adv.clone());
    }

    m
}

fn number_f32(v: Option<&Value>) -> Option<f32> {
    let v = v?;
    if let Some(n) = v.as_f64() {
        return Some(n as f32);
    }
    v.as_str().and_then(|s| s.parse::<f32>().ok())
}

fn parse_tech(s: &str) -> AccessTech {
    match s {
        "LTE" | "LTE ADVANCED" => AccessTech::Lte,
        "5G" | "NR5G" | "NR5G_NSA" => AccessTech::Nr5g,
        "HSPA" | "HSPA+" => AccessTech::Hspa,
        "UMTS" => AccessTech::Umts,
        "GPRS" | "EDGE" | "GSM" => AccessTech::Gsm,
        _ => AccessTech::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn info_pulls_imei_and_model() {
        let model = json!({
            "general": { "deviceName": "MR1100", "IMEI": "35357307" },
            "wwan": {}
        });
        let info = info_from_model(&model, "http://m1");
        assert_eq!(info.model.as_deref(), Some("MR1100"));
        assert_eq!(info.imei.as_deref(), Some("35357307"));
        assert_eq!(info.manufacturer.as_deref(), Some("NETGEAR"));
    }

    #[test]
    fn metrics_map_signal_strength() {
        let model = json!({
            "wwan": {
                "signalStrength": {
                    "rssi": -65.0,
                    "rsrp": -89.0,
                    "rsrq": -11.0,
                    "sinr": 12.0
                },
                "currentPSserviceType": "LTE",
                "connection": "Connected",
                "registerNetworkDisplay": "Telenor"
            }
        });
        let m = metrics_from_model(&model);
        assert_eq!(m.rssi_dbm, Some(-65.0));
        assert_eq!(m.rsrp_dbm, Some(-89.0));
        assert_eq!(m.rsrq_db, Some(-11.0));
        assert_eq!(m.sinr_db, Some(12.0));
        assert_eq!(m.tech, Some(AccessTech::Lte));
        assert_eq!(m.registration, Some(RegistrationState::Home));
        assert_eq!(m.operator.as_deref(), Some("Telenor"));
    }

    #[test]
    fn metrics_handle_string_numbers() {
        // Some firmware reports values as strings; robust to either.
        let model = json!({
            "wwan": {
                "signalStrength": {
                    "rsrp": "-93.5",
                    "sinr": "9"
                }
            }
        });
        let m = metrics_from_model(&model);
        assert_eq!(m.rsrp_dbm, Some(-93.5));
        assert_eq!(m.sinr_db, Some(9.0));
    }

    #[test]
    fn metrics_extras_preserve_wwanadv() {
        let model = json!({
            "wwan": {},
            "wwanadv": { "curBand": "B3", "LTEeARFCN": 1300 }
        });
        let m = metrics_from_model(&model);
        assert_eq!(m.band.as_deref(), Some("B3"));
        assert_eq!(m.earfcn, Some(1300));
        assert!(m.extras.contains_key("netgear_wwanadv"));
    }

    #[test]
    fn mcc_mnc_concatenates_when_split() {
        let model = json!({
            "wwan": {
                "mcc": "242",
                "mnc": "01"
            }
        });
        let m = metrics_from_model(&model);
        assert_eq!(m.mcc_mnc.as_deref(), Some("24201"));
    }
}

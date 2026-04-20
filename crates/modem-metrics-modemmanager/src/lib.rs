//! ModemManager provider, implemented by shelling out to `mmcli --output-json`.
//!
//! Shelling out instead of talking DBus directly keeps the dependency tree
//! small (no zbus/zvariant pulled into downstream consumers) and matches what
//! ops people already use at the terminal. `mmcli` is packaged alongside
//! ModemManager itself on every distro that ships the daemon.
//!
//! The provider lazily calls `mmcli -m <id> --signal-setup=<rate>` on first
//! use so that `--signal-get` returns live RSRP/RSRQ/SINR instead of dashes.

use std::collections::HashSet;
use std::process::Stdio;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use modem_metrics_core::{
    AccessTech, Error, ModemId, ModemInfo, ModemProvider, ModemSnapshot, RegistrationState,
    Result, RfMetrics,
};
use tokio::process::Command;
use tokio::sync::Mutex;

const PROVIDER: &str = "modemmanager";

pub struct ModemManagerProvider {
    bin: String,
    signal_rate_sec: u32,
    primed: Arc<Mutex<HashSet<String>>>,
}

impl Default for ModemManagerProvider {
    fn default() -> Self {
        Self {
            bin: "mmcli".into(),
            signal_rate_sec: 5,
            primed: Arc::default(),
        }
    }
}

impl ModemManagerProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_binary(mut self, bin: impl Into<String>) -> Self {
        self.bin = bin.into();
        self
    }

    pub fn with_signal_rate(mut self, seconds: u32) -> Self {
        self.signal_rate_sec = seconds.max(1);
        self
    }

    async fn run_json(&self, args: &[&str]) -> Result<serde_json::Value> {
        let out = Command::new(&self.bin)
            .args(args)
            .arg("--output-json")
            .stdin(Stdio::null())
            .output()
            .await?;
        if !out.status.success() {
            return Err(Error::Command {
                cmd: format!("{} {}", self.bin, args.join(" ")),
                code: out.status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
        Ok(serde_json::from_slice(&out.stdout)?)
    }

    async fn prime_signal(&self, id: &str) {
        {
            let primed = self.primed.lock().await;
            if primed.contains(id) {
                return;
            }
        }
        let rate = self.signal_rate_sec.to_string();
        let res = Command::new(&self.bin)
            .args(["-m", id, "--signal-setup"])
            .arg(&rate)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        match res {
            Ok(s) if s.success() => {
                self.primed.lock().await.insert(id.to_string());
            }
            Ok(s) => tracing::debug!(modem = id, code = ?s.code(), "mmcli --signal-setup non-zero"),
            Err(e) => tracing::debug!(modem = id, error = %e, "mmcli --signal-setup failed"),
        }
    }
}

#[async_trait]
impl ModemProvider for ModemManagerProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn available(&self) -> bool {
        // `mmcli --version` is the cheapest reachability check and doesn't
        // require a live DBus session.
        Command::new(&self.bin)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await
            .map(|s| s.success())
            .unwrap_or(false)
    }

    async fn list(&self) -> Result<Vec<ModemInfo>> {
        let v = self.run_json(&["-L"]).await?;
        let list = v
            .get("modem-list")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        let mut infos = Vec::with_capacity(list.len());
        for path in list {
            let Some(path) = path.as_str() else { continue };
            match self.fetch_info(path).await {
                Ok(info) => infos.push(info),
                Err(e) => tracing::warn!(path, error = %e, "info fetch failed"),
            }
        }
        Ok(infos)
    }

    async fn snapshot(&self, id: &ModemId) -> Result<ModemSnapshot> {
        self.prime_signal(&id.0).await;
        let info = self.fetch_info(&id.0).await?;
        let metrics = self.fetch_metrics(&id.0).await?;
        Ok(ModemSnapshot {
            info,
            metrics,
            at: SystemTime::now(),
        })
    }
}

impl ModemManagerProvider {
    async fn fetch_info(&self, id: &str) -> Result<ModemInfo> {
        let v = self.run_json(&["-m", id]).await?;
        let modem = v.get("modem").ok_or_else(|| Error::Parse("no `modem` key".into()))?;
        let generic = modem.get("generic");
        let three_gpp = modem.get("3gpp");
        Ok(ModemInfo {
            id: ModemId(id.to_string()),
            provider: PROVIDER.to_string(),
            manufacturer: generic.and_then(|g| g.get("manufacturer")).and_then(str_opt),
            model: generic.and_then(|g| g.get("model")).and_then(str_opt),
            imei: three_gpp.and_then(|g| g.get("imei")).and_then(str_opt),
            iccid: modem
                .get("sim")
                .and_then(|s| s.get("iccid"))
                .and_then(str_opt),
            interface: generic
                .and_then(|g| g.get("primary-port"))
                .and_then(str_opt),
        })
    }

    async fn fetch_metrics(&self, id: &str) -> Result<RfMetrics> {
        let info = self.run_json(&["-m", id]).await?;
        let signal = self.run_json(&["-m", id, "--signal-get"]).await.ok();

        let mut m = RfMetrics::default();
        if let Some(modem) = info.get("modem") {
            let generic = modem.get("generic");
            let three_gpp = modem.get("3gpp");

            if let Some(tech) = generic
                .and_then(|g| g.get("access-technologies"))
                .and_then(|a| a.as_array())
                .and_then(|a| a.last())
                .and_then(|v| v.as_str())
            {
                m.tech = Some(parse_tech(tech));
            }
            if let Some(r) = three_gpp
                .and_then(|g| g.get("registration-state"))
                .and_then(str_opt)
            {
                m.registration = Some(parse_reg(&r));
            }
            m.operator = three_gpp
                .and_then(|g| g.get("operator-name"))
                .and_then(str_opt);
            m.mcc_mnc = three_gpp
                .and_then(|g| g.get("operator-code"))
                .and_then(str_opt);
            if let Some(bands) = generic
                .and_then(|g| g.get("current-bands"))
                .and_then(|a| a.as_array())
            {
                let joined: Vec<String> = bands
                    .iter()
                    .filter_map(|b| b.as_str().map(str::to_string))
                    .collect();
                if !joined.is_empty() {
                    m.band = Some(joined.join(","));
                }
            }
        }

        if let Some(sig) = signal.as_ref().and_then(|s| s.get("modem").and_then(|m| m.get("signal"))) {
            // Pick the most recent tech bucket that has values. Order matters:
            // 5G preferred, fall back to LTE/UMTS/CDMA.
            for bucket in ["5g", "lte", "umts", "evdo", "gsm", "cdma1x"] {
                if let Some(b) = sig.get(bucket)
                    && merge_signal(&mut m, b)
                {
                    break;
                }
            }
        }
        Ok(m)
    }
}

fn merge_signal(m: &mut RfMetrics, b: &serde_json::Value) -> bool {
    let mut any = false;
    if let Some(v) = num_opt(b.get("rsrp")) {
        m.rsrp_dbm = Some(v);
        any = true;
    }
    if let Some(v) = num_opt(b.get("rsrq")) {
        m.rsrq_db = Some(v);
        any = true;
    }
    if let Some(v) = num_opt(b.get("rssi")) {
        m.rssi_dbm = Some(v);
        any = true;
    }
    if let Some(v) = num_opt(b.get("snr")) {
        m.snr_db = Some(v);
        any = true;
    }
    if let Some(v) = num_opt(b.get("sinr")) {
        m.sinr_db = Some(v);
        any = true;
    }
    any
}

fn str_opt(v: &serde_json::Value) -> Option<String> {
    match v.as_str() {
        Some("--") | Some("") | None => None,
        Some(s) => Some(s.to_string()),
    }
}

/// mmcli often renders numeric fields as strings like `"-88.00"`, `"--"`, or
/// `"unknown"`. Treat all non-numeric forms as missing.
fn num_opt(v: Option<&serde_json::Value>) -> Option<f32> {
    let v = v?;
    if let Some(f) = v.as_f64() {
        return Some(f as f32);
    }
    let s = v.as_str()?;
    if s == "--" || s.eq_ignore_ascii_case("unknown") {
        return None;
    }
    s.parse::<f32>().ok()
}

fn parse_tech(s: &str) -> AccessTech {
    match s.to_ascii_lowercase().as_str() {
        "gsm" | "gprs" | "edge" => AccessTech::Gsm,
        "umts" => AccessTech::Umts,
        "hspa" | "hsdpa" | "hsupa" | "hspa-plus" => AccessTech::Hspa,
        "lte" => AccessTech::Lte,
        "lte-a" | "lte-advanced" => AccessTech::LteA,
        "5gnr" | "nr5g" | "5g" => AccessTech::Nr5g,
        _ => AccessTech::Unknown,
    }
}

fn parse_reg(s: &str) -> RegistrationState {
    match s {
        "home" => RegistrationState::Home,
        "roaming" => RegistrationState::Roaming,
        "searching" => RegistrationState::Searching,
        "denied" => RegistrationState::Denied,
        _ => RegistrationState::Unknown,
    }
}

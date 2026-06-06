//! AT-commands provider for modem-metrics.
//!
//! Talks to a modem directly over a serial port when ModemManager is
//! unavailable or intentionally disabled. One provider instance = one
//! serial port (one modem). For multiple modems, stack multiple
//! providers in the [`registry::Registry`][core::registry::Registry].
//!
//! Claims the configured device path via
//! [`ModemProvider::exclusive_claims`] so the Registry refuses to pair
//! it with another provider trying to own the same port.
//!
//! # Supported commands
//!
//! Core subset that works across Quectel / SimCom / Fibocom / Telit:
//!
//! - `ATI`  — vendor + model banner (fallback when `AT+CGMI`/`CGMM` fail)
//! - `AT+CGMI` — manufacturer
//! - `AT+CGMM` — model
//! - `AT+CGSN` — IMEI
//! - `AT+CSQ` — RSSI / BER
//! - `AT+COPS?` — operator name / MCC-MNC
//! - `AT+CEREG?` — LTE registration state
//!
//! Vendor-specific richer commands (Quectel `AT+QENG="servingcell"`,
//! SimCom `AT+CPSI`, etc.) are stashed in [`RfMetrics::extras`] as
//! raw strings so downstream code can parse them without this crate
//! having to understand every vendor dialect. A future patch can add
//! a small classifier.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use modem_metrics_core::{
    AccessTech, Error, ModemId, ModemInfo, ModemProvider, ModemSnapshot, RegistrationState,
    Result, RfMetrics,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio_serial::{SerialPortBuilderExt, SerialStream};

const PROVIDER: &str = "at";

/// Builder-friendly config for one AT serial link.
#[derive(Debug, Clone)]
pub struct AtProviderConfig {
    pub device: String,
    pub baud: u32,
    /// Friendly label used when the modem itself can't identify well
    /// (cheap dongles often return empty manufacturer/model).
    pub label: Option<String>,
    /// How long to wait for a terminator (`OK` / `ERROR`) per command.
    pub response_timeout: Duration,
}

impl AtProviderConfig {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            baud: 115_200,
            label: None,
            response_timeout: Duration::from_millis(500),
        }
    }

    pub fn with_baud(mut self, baud: u32) -> Self {
        self.baud = baud;
        self
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn with_response_timeout(mut self, timeout: Duration) -> Self {
        self.response_timeout = timeout;
        self
    }
}

/// AT provider. Holds a lazily-opened serial port; reconnects on failure.
#[derive(Clone)]
pub struct AtProvider {
    config: AtProviderConfig,
    /// Persistent port. Cleared on error so the next snapshot reopens.
    port: Arc<Mutex<Option<SerialStream>>>,
}

impl AtProvider {
    pub fn new(config: AtProviderConfig) -> Self {
        Self {
            config,
            port: Arc::new(Mutex::new(None)),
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

        // Read until OK / ERROR / timeout. AT responses are line-based:
        // first an echo of the command, then zero or more data lines,
        // then the terminator.
        let port = guard.as_mut().expect("still open");
        let mut reader = BufReader::new(port);
        let mut accumulated = String::new();
        let read_deadline = tokio::time::Instant::now() + self.config.response_timeout;
        loop {
            let mut line = String::new();
            let remaining = read_deadline.saturating_duration_since(tokio::time::Instant::now());
            let read_res =
                tokio::time::timeout(remaining, reader.read_line(&mut line)).await;
            match read_res {
                Ok(Ok(0)) => {
                    // EOF — drop the port so the next call reopens.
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
                    // Skip the echo of the command we just sent.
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

    /// Shorthand: send and discard errors. Many probe commands are
    /// vendor-optional and failing is normal.
    async fn try_send(&self, command: &str) -> Option<String> {
        self.send(command).await.ok()
    }
}

#[async_trait]
impl ModemProvider for AtProvider {
    fn name(&self) -> &'static str {
        PROVIDER
    }

    async fn available(&self) -> bool {
        // Open the port lazily on first snapshot; don't probe eagerly
        // because that briefly holds the device and can race with
        // whatever owned it before.
        std::path::Path::new(&self.config.device).exists()
    }

    async fn list(&self) -> Result<Vec<ModemInfo>> {
        Ok(vec![self.fetch_info().await?])
    }

    async fn snapshot(&self, _id: &ModemId) -> Result<ModemSnapshot> {
        let info = self.fetch_info().await?;
        let metrics = self.fetch_metrics().await?;
        Ok(ModemSnapshot {
            info,
            metrics,
            at: SystemTime::now(),
        })
    }

    fn exclusive_claims(&self) -> Vec<String> {
        vec![self.config.device.clone()]
    }
}

impl AtProvider {
    async fn fetch_info(&self) -> Result<ModemInfo> {
        let manufacturer = self.try_send("AT+CGMI").await.map(first_non_empty_line);
        let model = self.try_send("AT+CGMM").await.map(first_non_empty_line);
        let imei = self.try_send("AT+CGSN").await.map(first_non_empty_line);

        Ok(ModemInfo {
            id: ModemId(self.config.device.clone()),
            provider: PROVIDER.to_string(),
            manufacturer: manufacturer.filter(|s| !s.is_empty()),
            model: model.filter(|s| !s.is_empty()),
            imei: imei.filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit())),
            iccid: None,
            interface: Some(self.config.device.clone()),
            object_path: None,
        })
    }

    async fn fetch_metrics(&self) -> Result<RfMetrics> {
        let mut m = RfMetrics::default();

        if let Some(csq) = self.try_send("AT+CSQ").await
            && let Some((rssi, _ber)) = parse_csq(&csq)
        {
            m.rssi_dbm = Some(rssi);
        }

        if let Some(cops) = self.try_send("AT+COPS?").await {
            parse_cops(&cops, &mut m);
        }

        if let Some(cereg) = self.try_send("AT+CEREG?").await
            && let Some(state) = parse_reg_state(&cereg)
        {
            m.registration = Some(state);
        }

        // Stash vendor-specific serving-cell output without parsing. A
        // consumer that cares (e.g. a bitrate controller with band
        // awareness) can parse from `extras`.
        if let Some(qeng) = self.try_send("AT+QENG=\"servingcell\"").await {
            m.extras
                .insert("quectel_qeng_servingcell".into(), serde_json::json!(qeng));
        }
        if let Some(cpsi) = self.try_send("AT+CPSI?").await {
            m.extras
                .insert("simcom_cpsi".into(), serde_json::json!(cpsi));
        }

        Ok(m)
    }
}

/// `+CSQ: <rssi>,<ber>` where rssi is 0..31 mapping linearly
/// from -113 dBm (0) to -51 dBm (31). 99 means unknown.
fn parse_csq(response: &str) -> Option<(f32, f32)> {
    let body = response.split_once("+CSQ:")?.1.trim();
    let mut parts = body.split(',');
    let rssi_raw: u32 = parts.next()?.trim().parse().ok()?;
    let ber_raw: u32 = parts.next()?.trim().parse().unwrap_or(99);
    if rssi_raw >= 99 {
        return None;
    }
    let dbm = -113.0 + 2.0 * rssi_raw as f32;
    Some((dbm, ber_raw as f32))
}

/// `+COPS: <mode>,<format>,"<name>",<act>` — `<act>` is the numeric
/// 3GPP TS 27.007 access technology. Values are dense and span several
/// generations including NSA / SA 5G.
fn parse_cops(response: &str, m: &mut RfMetrics) {
    let Some(body) = response.split_once("+COPS:").map(|(_, s)| s.trim()) else {
        return;
    };
    let parts: Vec<&str> = body.split(',').collect();
    if parts.len() >= 3 {
        let name = parts[2].trim().trim_matches('"');
        if !name.is_empty() {
            // Format 0 = long alphanumeric (operator name),
            // format 2 = numeric MCC-MNC. We can't always tell without
            // the format field — heuristic: all-digits -> MCC-MNC.
            let looks_numeric = name.chars().all(|c| c.is_ascii_digit());
            if looks_numeric {
                m.mcc_mnc = Some(name.to_string());
            } else {
                m.operator = Some(name.to_string());
            }
        }
    }
    if let Some(act_raw) = parts.get(3)
        && let Ok(act) = act_raw.trim().parse::<u32>()
    {
        m.tech = Some(act_to_tech(act));
    }
}

/// Map `+COPS` `<AcT>` numeric value to [`AccessTech`]. Values from
/// 3GPP TS 27.007 §7.3 (later revisions added 10..=13 for 5G).
fn act_to_tech(act: u32) -> AccessTech {
    match act {
        0 | 1 | 3 | 8 => AccessTech::Gsm, // GSM, GSM Compact, GSM/EDGE, EC-GSM-IoT
        2 => AccessTech::Umts,
        4 | 5 | 6 => AccessTech::Hspa, // HSDPA / HSUPA / HSPA+
        7 | 9 => AccessTech::Lte,      // E-UTRAN, NB-S1
        10 => AccessTech::Lte,         // E-UTRA connected to a 5GCN
        11 | 12 => AccessTech::Nr5g,   // NR/NG-RAN
        13 => AccessTech::Nr5gNsa,     // E-UTRA-NR dual-connectivity
        _ => AccessTech::Unknown,
    }
}

/// `+CEREG: <n>,<stat>` — <stat> is 0..5 per 3GPP TS 27.007.
fn parse_reg_state(response: &str) -> Option<RegistrationState> {
    let body = response.split_once("+CEREG:")?.1.trim();
    let parts: Vec<&str> = body.split(',').collect();
    let stat_raw: u32 = parts.get(1)?.trim().parse().ok()?;
    Some(match stat_raw {
        1 => RegistrationState::Home,
        2 => RegistrationState::Searching,
        3 => RegistrationState::Denied,
        5 => RegistrationState::Roaming,
        _ => RegistrationState::Unknown,
    })
}

fn first_non_empty_line(s: String) -> String {
    s.lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csq_parses_and_maps_to_dbm() {
        assert_eq!(parse_csq("+CSQ: 31,0"), Some((-51.0, 0.0)));
        assert_eq!(parse_csq("+CSQ: 0,99"), Some((-113.0, 99.0)));
        assert_eq!(parse_csq("+CSQ: 15,7"), Some((-83.0, 7.0)));
    }

    #[test]
    fn csq_unknown_returns_none() {
        assert_eq!(parse_csq("+CSQ: 99,99"), None);
    }

    #[test]
    fn cops_captures_operator_name() {
        let mut m = RfMetrics::default();
        parse_cops(r#"+COPS: 0,0,"Telenor",7"#, &mut m);
        assert_eq!(m.operator.as_deref(), Some("Telenor"));
    }

    #[test]
    fn cops_captures_numeric_plmn() {
        let mut m = RfMetrics::default();
        parse_cops(r#"+COPS: 0,2,"24201",7"#, &mut m);
        assert_eq!(m.mcc_mnc.as_deref(), Some("24201"));
        assert_eq!(m.tech, Some(AccessTech::Lte));
    }

    #[test]
    fn cops_picks_5g_nsa_act() {
        let mut m = RfMetrics::default();
        parse_cops(r#"+COPS: 0,0,"Telenor",13"#, &mut m);
        assert_eq!(m.tech, Some(AccessTech::Nr5gNsa));
    }

    #[test]
    fn cereg_maps_registration_values() {
        assert_eq!(parse_reg_state("+CEREG: 0,1"), Some(RegistrationState::Home));
        assert_eq!(
            parse_reg_state("+CEREG: 0,5"),
            Some(RegistrationState::Roaming)
        );
        assert_eq!(
            parse_reg_state("+CEREG: 0,0"),
            Some(RegistrationState::Unknown)
        );
    }

    #[test]
    fn exclusive_claim_carries_device_path() {
        let p = AtProvider::new(AtProviderConfig::new("/dev/ttyUSB2"));
        assert_eq!(p.exclusive_claims(), vec!["/dev/ttyUSB2".to_string()]);
    }
}

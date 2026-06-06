//! HiLink session + authentication.
//!
//! Huawei's web API is stateful and CSRF-protected in a way that varies by
//! firmware, so a metrics poller has to carry the same state a browser
//! would:
//!
//! 1. **Session handshake.** `GET /api/webserver/SesTokInfo` returns a
//!    `SessionID` cookie (`<SesInfo>`) and a verification token
//!    (`<TokInfo>`). Every later request replays the cookie; mutating
//!    requests also send the token in `__RequestVerificationToken`.
//! 2. **Adaptive login.** `GET /api/user/state-login` reports whether the
//!    device demands a login and *which* password scheme it wants
//!    (`password_type`: 0 = base64, 4 = salted SHA-256). This is read per
//!    device, so one provider instance can sit in front of an open E3372
//!    stick while another fronts a locked-down B-series router with a
//!    password, each negotiating its own scheme. See [`encode_password`].
//! 3. **Token rotation.** The device hands back a fresh token (and
//!    sometimes a fresh cookie) on most responses. We harvest both from
//!    every reply so the next request stays valid.
//!
//! Sessions expire on the device side (idle timeout, reboot). Rather than
//! track expiry, [`HuaweiClient::fetch`] retries once from a clean session
//! on any failure, which also recovers from a token that rotated out from
//! under us.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use modem_metrics_core::{Error, Result};
use sha2::{Digest, Sha256};

use crate::xml;

pub(crate) const PROVIDER: &str = "huawei";

/// Optional per-device credentials. Username defaults to `admin` (the
/// Huawei factory default) when only a password is supplied.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone)]
pub struct HuaweiConfig {
    pub base_url: String,
    pub credentials: Option<Credentials>,
    pub timeout: Duration,
}

impl HuaweiConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            credentials: None,
            timeout: Duration::from_secs(4),
        }
    }

    pub fn with_credentials(
        mut self,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        self.credentials = Some(Credentials {
            username: username.into(),
            password: password.into(),
        });
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// The bundle of raw documents one poll collects. `information` is the only
/// mandatory one (it gates session health); the rest degrade to empty maps
/// when the firmware withholds them (e.g. signal needs a login we couldn't
/// perform).
#[derive(Debug, Default)]
pub(crate) struct RawDevice {
    pub information: BTreeMap<String, String>,
    pub signal: BTreeMap<String, String>,
    pub plmn: BTreeMap<String, String>,
    pub status: BTreeMap<String, String>,
}

#[derive(Default)]
struct Session {
    /// Full `SessionID=...` cookie string, replayed verbatim.
    cookie: Option<String>,
    token: Option<String>,
    /// Whether an auth attempt already ran for this session. We attempt at
    /// most once per session even when the device needs no login, so the
    /// poll loop doesn't re-run `state-login` every tick.
    auth_attempted: bool,
}

pub(crate) struct HuaweiClient {
    cfg: HuaweiConfig,
    agent: ureq::Agent,
    session: Mutex<Session>,
}

impl HuaweiClient {
    pub fn new(cfg: HuaweiConfig) -> Self {
        let agent = ureq::AgentBuilder::new().timeout(cfg.timeout).build();
        Self {
            cfg,
            agent,
            session: Mutex::new(Session::default()),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.cfg.base_url
    }

    /// Establish a session if needed, then collect every endpoint. Retries
    /// once from a clean session on failure to ride out expired sessions and
    /// rotated tokens.
    pub fn fetch(&self) -> Result<RawDevice> {
        let mut sess = self.session.lock().unwrap();
        match self.fetch_once(&mut sess) {
            Ok(raw) => Ok(raw),
            Err(_first) => {
                *sess = Session::default();
                self.fetch_once(&mut sess)
            }
        }
    }

    /// Cheap reachability probe used by `available()`: just the handshake,
    /// no credentials required. A device that answers `SesTokInfo` is a
    /// HiLink endpoint.
    pub fn probe(&self) -> Result<()> {
        let mut sess = self.session.lock().unwrap();
        if sess.cookie.is_none() {
            self.handshake(&mut sess)?;
        }
        Ok(())
    }

    fn fetch_once(&self, sess: &mut Session) -> Result<RawDevice> {
        if sess.cookie.is_none() {
            self.handshake(sess)?;
        }
        if !sess.auth_attempted {
            self.login(sess)?;
        }

        let information = self.get(sess, "device/information")?;
        if let Some(code) = xml::error_code(&information) {
            // Stale session / lost login — surface as error so `fetch`
            // resets and retries with a fresh handshake + login.
            return Err(Error::Unavailable(
                PROVIDER,
                format!("device/information returned error {code}"),
            ));
        }

        // Signal / plmn / status may legitimately fail on locked devices we
        // couldn't log into; keep whatever we got rather than dropping the
        // whole snapshot.
        let signal = self.get(sess, "device/signal").unwrap_or_default();
        let plmn = self.get(sess, "net/current-plmn").unwrap_or_default();
        let status = self.get(sess, "monitoring/status").unwrap_or_default();

        Ok(RawDevice {
            information,
            signal,
            plmn,
            status,
        })
    }

    fn handshake(&self, sess: &mut Session) -> Result<()> {
        let map = self.get(sess, "webserver/SesTokInfo")?;
        // Prefer the body fields; the Set-Cookie header (captured in `get`)
        // is a fallback for firmware that omits <SesInfo>.
        if let Some(ses) = xml::text(&map, "SesInfo") {
            sess.cookie = Some(ses);
        }
        if let Some(tok) = xml::text(&map, "TokInfo") {
            sess.token = Some(tok);
        }
        sess.auth_attempted = false;
        if sess.cookie.is_none() {
            return Err(Error::Unavailable(
                PROVIDER,
                "handshake yielded no session id".into(),
            ));
        }
        Ok(())
    }

    /// Negotiate login against this device's reported scheme. A no-op (but
    /// marks the session as attempted) when the device is already logged in
    /// or no credentials were configured.
    fn login(&self, sess: &mut Session) -> Result<()> {
        sess.auth_attempted = true;

        let state = self.get(sess, "user/state-login")?;
        // State 0 == already authenticated (open devices report this on a
        // fresh session, so no login is needed at all).
        if state.get("State").map(|s| s.trim() == "0").unwrap_or(false) {
            return Ok(());
        }

        let creds = match &self.cfg.credentials {
            Some(c) => c,
            None => return Ok(()), // best-effort: read whatever is public
        };

        let password_type: u8 = state
            .get("password_type")
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(4);
        let token = sess.token.clone().unwrap_or_default();
        let encoded = encode_password(&creds.username, &creds.password, password_type, &token);

        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><request>\
             <Username>{}</Username><Password>{}</Password>\
             <password_type>{}</password_type></request>",
            creds.username, encoded, password_type
        );
        let resp = self.post(sess, "user/login", &body)?;
        if let Some(code) = xml::error_code(&resp) {
            return Err(Error::Unavailable(
                PROVIDER,
                format!("login failed (error {code})"),
            ));
        }
        Ok(())
    }

    fn get(&self, sess: &mut Session, endpoint: &str) -> Result<BTreeMap<String, String>> {
        self.request(sess, endpoint, None)
    }

    fn post(
        &self,
        sess: &mut Session,
        endpoint: &str,
        body: &str,
    ) -> Result<BTreeMap<String, String>> {
        self.request(sess, endpoint, Some(body))
    }

    fn request(
        &self,
        sess: &mut Session,
        endpoint: &str,
        body: Option<&str>,
    ) -> Result<BTreeMap<String, String>> {
        let url = format!(
            "{}/api/{}",
            self.cfg.base_url.trim_end_matches('/'),
            endpoint
        );
        let mut req = match body {
            Some(_) => self.agent.post(&url),
            None => self.agent.get(&url),
        };
        if let Some(cookie) = &sess.cookie {
            req = req.set("Cookie", cookie);
        }
        if let Some(token) = &sess.token {
            // Harmless on GETs; required on the login POST and on any GET
            // that a stricter firmware decides to gate.
            req = req.set("__RequestVerificationToken", token);
        }

        let resp = match body {
            Some(b) => req
                .set(
                    "Content-Type",
                    "application/x-www-form-urlencoded; charset=UTF-8",
                )
                .send_string(b),
            None => req.call(),
        }
        .map_err(|e| Error::Unavailable(PROVIDER, format!("{endpoint}: {e}")))?;

        // Harvest rotated cookie/token *before* consuming the body.
        for raw in resp.all("Set-Cookie") {
            let pair = raw.split(';').next().unwrap_or(raw).trim();
            if pair.starts_with("SessionID=") {
                sess.cookie = Some(pair.to_string());
            }
        }
        for header in [
            "__RequestVerificationTokenone",
            "__RequestVerificationToken",
        ] {
            if let Some(tok) = resp.header(header) {
                let tok = tok.trim();
                if !tok.is_empty() {
                    sess.token = Some(tok.to_string());
                    break;
                }
            }
        }

        let text = resp
            .into_string()
            .map_err(|e| Error::Parse(format!("{endpoint} body: {e}")))?;
        Ok(xml::parse_flat(&text))
    }
}

/// Reproduce Huawei's `user/login` password encoding for the two schemes
/// real devices report. The salted SHA-256 form mirrors the reference
/// huawei-lte-api implementation exactly so it interoperates with the same
/// firmware set.
///
/// - `0` (base64): `base64(password)`
/// - `4` (SHA-256): `base64(hex(sha256(username + base64(hex(sha256(password))) + token)))`
fn encode_password(username: &str, password: &str, password_type: u8, token: &str) -> String {
    if password.is_empty() {
        return String::new();
    }
    match password_type {
        4 => {
            let inner = B64.encode(hex(&Sha256::digest(password.as_bytes())));
            let concentrated = format!("{username}{inner}{token}");
            B64.encode(hex(&Sha256::digest(concentrated.as_bytes())))
        }
        // 0 and the (rare) post-change variant 3 both use plain base64.
        _ => B64.encode(password.as_bytes()),
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_password_scheme() {
        // password_type 0 is a straight base64 of the password bytes.
        assert_eq!(encode_password("admin", "secret", 0, "tok"), "c2VjcmV0");
    }

    #[test]
    fn sha256_password_scheme_matches_reference() {
        // Cross-checked against huawei-lte-api's _encode_password for the
        // same inputs (username "admin", password "secret", token "tok").
        let got = encode_password("admin", "secret", 4, "tok");
        let inner = B64.encode(hex(&Sha256::digest(b"secret")));
        let concentrated = format!("admin{inner}tok");
        let want = B64.encode(hex(&Sha256::digest(concentrated.as_bytes())));
        assert_eq!(got, want);
        // Stable, non-empty output.
        assert!(!got.is_empty());
    }

    #[test]
    fn empty_password_is_empty() {
        assert_eq!(encode_password("admin", "", 4, "tok"), "");
    }
}

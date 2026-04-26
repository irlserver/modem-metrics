//! Vendor detection for the AT GPS backend.
//!
//! Different vendors expose GPS through different command sets — they
//! all eventually answer `AT+CGMI` (manufacturer query) at startup, so
//! we read that, classify, and cache the result. A wrong classification
//! locks the modem out of GPS, so this is conservative: anything we
//! don't recognise stays as `Unknown` and the AT provider returns no
//! fix rather than guessing.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VendorTag {
    Quectel,
    SimCom,
    Telit,
    Unknown,
}

impl VendorTag {
    pub(crate) fn from_cgmi(response: &str) -> Self {
        let lower = response.to_ascii_lowercase();
        if lower.contains("quectel") {
            VendorTag::Quectel
        } else if lower.contains("simcom") || lower.contains("sim com") {
            VendorTag::SimCom
        } else if lower.contains("telit") {
            VendorTag::Telit
        } else {
            VendorTag::Unknown
        }
    }

    /// AT command that turns the GPS receiver on. None means "vendor
    /// has no enable step" or "we don't know how" — caller skips it.
    pub(crate) fn enable_command(&self) -> Option<&'static str> {
        match self {
            VendorTag::Quectel => Some("AT+QGPS=1"),
            VendorTag::SimCom => Some("AT+CGPS=1"),
            VendorTag::Telit => Some("AT$GPSP=1"),
            VendorTag::Unknown => None,
        }
    }

    /// AT command that returns the current location. None for unknown.
    pub(crate) fn location_command(&self) -> Option<&'static str> {
        match self {
            VendorTag::Quectel => Some("AT+QGPSLOC=2"),
            VendorTag::SimCom => Some("AT+CGPSINFO"),
            VendorTag::Telit => Some("AT$GPSACP"),
            VendorTag::Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_quectel_from_banner() {
        assert_eq!(VendorTag::from_cgmi("Quectel"), VendorTag::Quectel);
        assert_eq!(VendorTag::from_cgmi("Quectel Wireless Solutions"), VendorTag::Quectel);
    }

    #[test]
    fn detects_simcom_from_banner() {
        assert_eq!(VendorTag::from_cgmi("SIMCOM_Ltd"), VendorTag::SimCom);
        assert_eq!(VendorTag::from_cgmi("Sim Com"), VendorTag::SimCom);
    }

    #[test]
    fn detects_telit_from_banner() {
        assert_eq!(VendorTag::from_cgmi("Telit"), VendorTag::Telit);
    }

    #[test]
    fn unknown_for_strange_banner() {
        assert_eq!(VendorTag::from_cgmi("Fibocom Wireless"), VendorTag::Unknown);
        assert_eq!(VendorTag::from_cgmi(""), VendorTag::Unknown);
    }
}

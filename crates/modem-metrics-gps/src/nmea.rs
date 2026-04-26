//! Helpers shared between backends:
//!
//! - DDMM.MMMM → decimal-degree conversion (SimCom/Telit/some Quectel
//!   modes emit hemisphere-delimited DDMM, not decimal degrees).
//! - Folding a stream of NMEA sentences into a single `Fix`, picking
//!   the most informative recent message (RMC has speed+heading+date,
//!   GGA has altitude — combine them).
//!
//! Falls back to a no-op when the `nmea-parse` feature is off; in that
//! case [`fuse_nmea`] returns `None` for any input.

use modem_metrics_core::location::Fix;

/// Convert NMEA-style DDMM.MMMM with N/S/E/W indicator into signed
/// decimal degrees. `hemisphere` should be a single ASCII character.
///
/// Returns `None` for malformed input — empty strings, bogus
/// hemisphere, or unparsable numbers — rather than panicking.
pub(crate) fn dmm_to_dd(raw: &str, hemisphere: &str) -> Option<f64> {
    let raw = raw.trim();
    let hem = hemisphere.trim();
    if raw.is_empty() {
        return None;
    }
    let dot = raw.find('.').unwrap_or(raw.len());
    // Degrees = everything before the decimal except the trailing two
    // digits, which are minutes. NMEA latitude has DD before, longitude
    // has DDD; either way we want all-but-last-two as degrees.
    if dot < 2 {
        return None;
    }
    let (deg_part, min_part) = raw.split_at(dot - 2);
    let deg: f64 = deg_part.parse().ok()?;
    let min: f64 = min_part.parse().ok()?;
    let mut dd = deg + min / 60.0;
    match hem.to_ascii_uppercase().as_str() {
        "N" | "E" => {}
        "S" | "W" => dd = -dd,
        _ => return None,
    }
    Some(dd)
}

/// Fold a NUL- or newline-separated NMEA stream into one `Fix`. Returns
/// `None` if the stream contains no usable fix.
///
/// We prefer RMC (recommended minimum: position + speed + heading +
/// time) and overlay altitude from GGA when present. Anything older
/// than the most recent valid sentence is ignored; partial data is OK
/// (a Fix with `lat`/`lon` set and `alt_m` empty is valid).
#[cfg(feature = "nmea-parse")]
pub(crate) fn fuse_nmea(stream: &str) -> Option<Fix> {
    use ::nmea::{Nmea, SentenceType};

    let mut nmea = Nmea::default();
    let mut got_anything = false;
    // ModemManager separates with NUL ('\0'); AT GPS streams might
    // give us '\n'. Either way, `lines` after replacing NUL works.
    for line in stream.replace('\u{0}', "\n").lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // `parse` returns the sentence type that updated the
        // accumulator. Errors are non-fatal — bad-checksum sentences
        // are common on noisy serial.
        if let Ok(kind) = nmea.parse(line)
            && matches!(
                kind,
                SentenceType::RMC | SentenceType::GGA | SentenceType::GLL
            )
        {
            got_anything = true;
        }
    }
    if !got_anything {
        return None;
    }
    let lat = nmea.latitude()?;
    let lon = nmea.longitude()?;
    Some(Fix {
        lat,
        lon,
        alt_m: nmea.altitude(),
        accuracy_m: None, // NMEA doesn't carry a direct accuracy figure.
        speed_mps: nmea.speed_over_ground.map(knots_to_mps),
        heading_deg: nmea.true_course,
        utc: None, // RMC carries date+time but SystemTime conversion
                   // across kernel + serializer is fiddly; leave to
                   // consumers if they need it.
    })
}

#[cfg(not(feature = "nmea-parse"))]
pub(crate) fn fuse_nmea(_stream: &str) -> Option<Fix> {
    None
}

#[cfg(feature = "nmea-parse")]
fn knots_to_mps(knots: f32) -> f32 {
    knots * 0.514_444
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmm_north_positive() {
        let dd = dmm_to_dd("4807.038", "N").unwrap();
        // 48° 07.038' = 48.1173°
        assert!((dd - 48.1173).abs() < 1e-3, "got {dd}");
    }

    #[test]
    fn dmm_south_negative() {
        let dd = dmm_to_dd("3346.0", "S").unwrap();
        // -33° 46.0' = -33.7666...
        assert!(dd < 0.0);
    }

    #[test]
    fn dmm_three_digit_lon() {
        let dd = dmm_to_dd("01130.0", "E").unwrap();
        // 11° 30.0' = 11.5°
        assert!((dd - 11.5).abs() < 1e-6, "got {dd}");
    }

    #[test]
    fn dmm_rejects_bad_hemisphere() {
        assert!(dmm_to_dd("4807.038", "X").is_none());
        assert!(dmm_to_dd("", "N").is_none());
    }

    #[cfg(feature = "nmea-parse")]
    #[test]
    fn nmea_fuse_returns_none_for_no_fix() {
        assert!(fuse_nmea("").is_none());
        assert!(fuse_nmea("garbage").is_none());
    }

    #[cfg(feature = "nmea-parse")]
    #[test]
    fn nmea_fuse_extracts_fix_from_rmc() {
        // Standard RMC sentence — Active fix at 48° 07.038' N, 11° 31.0' E.
        let s = "$GPRMC,123519,A,4807.038,N,01131.0,E,022.4,084.4,230394,003.1,W*6A\n";
        let fix = fuse_nmea(s).expect("RMC should produce a fix");
        assert!((fix.lat - 48.1173).abs() < 1e-3);
        assert!((fix.lon - 11.5167).abs() < 1e-3);
    }
}

//! Minimal flattening parser for Huawei's web API responses.
//!
//! Every endpoint we touch (`device/signal`, `device/information`,
//! `net/current-plmn`, `monitoring/status`) returns a single-level
//! `<response><Key>value</Key>...</response>` document, and error
//! responses are `<error><code>N</code><message/></error>`. Rather than
//! derive a struct per endpoint (the field sets differ across firmware and
//! we want to stash the unmapped remainder in [`extras`]), we collapse the
//! whole document into a flat `name -> text` map and read keys by name.
//!
//! [`extras`]: modem_metrics_core::RfMetrics::extras

use std::collections::BTreeMap;

use quick_xml::Reader;
use quick_xml::events::Event;

/// Parse a flat Huawei XML document into a `tag -> text` map.
///
/// Nested containers collapse to their leaf text, which is fine for the
/// flat documents we read. We keep a `BTreeMap` so the JSON we stash in
/// `extras` has a stable key order across polls (avoids spurious diffs in
/// consumers that snapshot the stream).
pub fn parse_flat(xml: &str) -> BTreeMap<String, String> {
    let mut reader = Reader::from_str(xml);
    let mut map = BTreeMap::new();
    let mut stack: Vec<String> = Vec::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                stack.push(String::from_utf8_lossy(e.name().as_ref()).into_owned());
            }
            Ok(Event::End(_)) => {
                stack.pop();
            }
            Ok(Event::Text(t)) => {
                if let Some(tag) = stack.last() {
                    let text = t.unescape().unwrap_or_default().trim().to_string();
                    if !text.is_empty() {
                        map.insert(tag.clone(), text);
                    }
                }
            }
            Ok(Event::CData(t)) => {
                if let Some(tag) = stack.last() {
                    let text = String::from_utf8_lossy(t.as_ref()).trim().to_string();
                    if !text.is_empty() {
                        map.insert(tag.clone(), text);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

/// True when the document is a Huawei `<error>` envelope. The web API
/// answers 200 OK even for "not logged in" / "no rights", signalling the
/// real outcome only through this body, so callers must inspect it.
pub fn error_code(map: &BTreeMap<String, String>) -> Option<i64> {
    if map.contains_key("code") && !map.contains_key("DeviceName") {
        map.get("code").and_then(|c| c.trim().parse().ok())
    } else {
        None
    }
}

/// Read a measurement that may carry a unit suffix (`-95dBm`, `-10.0dB`,
/// `9dB`) as the leading signed decimal. Returns `None` for empty / `"None"`
/// placeholders that Huawei emits when a field doesn't apply to the current
/// RAT.
pub fn leading_f32(map: &BTreeMap<String, String>, key: &str) -> Option<f32> {
    let raw = clean(map.get(key)?)?;
    let mut end = 0;
    for (i, c) in raw.char_indices() {
        if c.is_ascii_digit() || c == '-' || c == '+' || c == '.' {
            end = i + c.len_utf8();
        } else {
            break;
        }
    }
    raw[..end].parse().ok()
}

/// First unsigned-integer run anywhere in the value. Huawei reports EARFCN
/// either as a bare number or embedded (`DL:1850 UL:19850`); we take the
/// first integer, which is the downlink channel in both shapes.
pub fn first_u32(map: &BTreeMap<String, String>, key: &str) -> Option<u32> {
    let raw = clean(map.get(key)?)?;
    let mut start = None;
    for (i, c) in raw.char_indices() {
        if c.is_ascii_digit() {
            start.get_or_insert(i);
        } else if start.is_some() {
            return raw[start.unwrap()..i].parse().ok();
        }
    }
    start.and_then(|s| raw[s..].parse().ok())
}

pub fn first_u64(map: &BTreeMap<String, String>, key: &str) -> Option<u64> {
    let raw = clean(map.get(key)?)?;
    raw.chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()
}

/// Non-empty, non-placeholder string value.
pub fn text(map: &BTreeMap<String, String>, key: &str) -> Option<String> {
    clean(map.get(key)?).map(str::to_string)
}

fn clean(s: &str) -> Option<&str> {
    let s = s.trim();
    // Huawei uses both empty strings and the literal "None" for N/A fields.
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        None
    } else {
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_signal() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
            <response><rsrp>-95dBm</rsrp><rsrq>-10.0dB</rsrq><sinr>9dB</sinr>
            <cell_id>12345678</cell_id><band>3</band><earfcn>1850</earfcn>
            <pci>123</pci><nrrsrp></nrrsrp></response>"#;
        let m = parse_flat(xml);
        assert_eq!(leading_f32(&m, "rsrp"), Some(-95.0));
        assert_eq!(leading_f32(&m, "rsrq"), Some(-10.0));
        assert_eq!(leading_f32(&m, "sinr"), Some(9.0));
        assert_eq!(first_u64(&m, "cell_id"), Some(12345678));
        assert_eq!(first_u32(&m, "earfcn"), Some(1850));
        assert_eq!(text(&m, "band").as_deref(), Some("3"));
        // empty NR field is treated as absent
        assert_eq!(text(&m, "nrrsrp"), None);
    }

    #[test]
    fn earfcn_embedded_form() {
        let xml = r#"<response><earfcn>DL:1850 UL:19850</earfcn></response>"#;
        let m = parse_flat(xml);
        assert_eq!(first_u32(&m, "earfcn"), Some(1850));
    }

    #[test]
    fn detects_error_envelope() {
        let xml = r#"<error><code>125003</code><message></message></error>"#;
        let m = parse_flat(xml);
        assert_eq!(error_code(&m), Some(125003));
    }

    #[test]
    fn information_is_not_an_error() {
        let xml = r#"<response><DeviceName>B525</DeviceName><code>0</code></response>"#;
        let m = parse_flat(xml);
        assert_eq!(error_code(&m), None);
    }
}

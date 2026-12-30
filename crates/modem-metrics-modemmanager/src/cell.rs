//! `Modem.GetCellInfo()` (ModemManager 1.20+) → [`CellInfo`].
//!
//! ModemManager returns one dict per cell with the mandatory `cell-type`
//! (`MMCellType`) and `serving` keys plus per-technology optional keys.
//! Cell id, TAC/LAC and physical cell id come as upper-case hex strings
//! (`"ci": "D30156"`), ARFCNs as `u`, RSRP/RSRQ/SINR as `d`.

use std::collections::HashMap;

use modem_metrics_core::cell::{CellInfo, lte_band_from_earfcn};
use modem_metrics_core::{AccessTech, RfMetrics};
use zbus::zvariant::{OwnedValue, Value};

/// `MMCellType` values we map. CDMA (1) and unknown (0) cells are skipped.
const CELL_GSM: u32 = 2;
const CELL_UMTS: u32 = 3;
const CELL_TDSCDMA: u32 = 4;
const CELL_LTE: u32 = 5;
const CELL_5GNR: u32 = 6;

/// One `GetCellInfo` dict → [`CellInfo`]; `None` for cell types we don't map.
pub(crate) fn parse_cell(dict: &HashMap<String, OwnedValue>) -> Option<CellInfo> {
    let tech = match get_u32(dict, "cell-type")? {
        CELL_GSM => AccessTech::Gsm,
        CELL_UMTS | CELL_TDSCDMA => AccessTech::Umts,
        CELL_LTE => AccessTech::Lte,
        CELL_5GNR => AccessTech::Nr5g,
        _ => return None,
    };
    let earfcn = get_u32(dict, "earfcn");
    Some(CellInfo {
        tech: Some(tech),
        serving: get_bool(dict, "serving").unwrap_or(false),
        mcc_mnc: get_str(dict, "operator-id"),
        cell_id: get_hex(dict, "ci"),
        // LTE/NR report a TAC, GSM/UMTS a LAC.
        tac_lac: get_hex(dict, "tac")
            .or_else(|| get_hex(dict, "lac"))
            .and_then(|v| u32::try_from(v).ok()),
        pci: get_hex(dict, "physical-ci").and_then(|v| u16::try_from(v).ok()),
        earfcn,
        nr_arfcn: get_u32(dict, "nrarfcn"),
        band: match tech {
            AccessTech::Lte => earfcn.and_then(lte_band_from_earfcn),
            _ => None,
        },
        rsrp_dbm: get_f32(dict, "rsrp"),
        rsrq_db: get_f32(dict, "rsrq"),
        sinr_db: get_f32(dict, "sinr"),
        timing_advance: get_u32(dict, "timing-advance"),
    })
}

/// Puts parsed cells into `m`: the serving cell's identity into the flat
/// fields, the rest into `neighbor_cells` (strongest RSRP first).
///
/// The primary serving cell is the first serving LTE cell, else the first
/// serving NR cell, else any serving cell: on 5G NSA the LTE anchor carries
/// the registration. A serving NR cell next to it only contributes
/// `nr_arfcn`. RSRP/RSRQ/SINR stay with the `Signal` interface values and
/// are not overwritten; `mcc_mnc` only fills a gap.
pub(crate) fn apply_cells(m: &mut RfMetrics, cells: Vec<CellInfo>) {
    let (serving, mut neighbors): (Vec<_>, Vec<_>) = cells.into_iter().partition(|c| c.serving);
    let primary = serving
        .iter()
        .find(|c| c.tech == Some(AccessTech::Lte))
        .or_else(|| serving.iter().find(|c| c.tech == Some(AccessTech::Nr5g)))
        .or_else(|| serving.first());
    if let Some(p) = primary {
        m.cell_id = p.cell_id.or(m.cell_id);
        m.tac_lac = p.tac_lac.or(m.tac_lac);
        m.pci = p.pci.or(m.pci);
        m.earfcn = p.earfcn.or(m.earfcn);
        m.band = p.band.clone().or(m.band.take());
        if m.mcc_mnc.is_none() {
            m.mcc_mnc = p.mcc_mnc.clone();
        }
    }
    m.nr_arfcn = serving
        .iter()
        .find(|c| c.tech == Some(AccessTech::Nr5g))
        .and_then(|c| c.nr_arfcn)
        .or(m.nr_arfcn);
    // Strongest first; cells without RSRP last, in the modem's order.
    neighbors.sort_by(|a, b| match (a.rsrp_dbm, b.rsrp_dbm) {
        (Some(x), Some(y)) => y.total_cmp(&x),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    });
    m.neighbor_cells = neighbors;
}

fn get_u32(dict: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    match Value::from(dict.get(key)?.clone()) {
        Value::U32(n) => Some(n),
        Value::U16(n) => Some(u32::from(n)),
        Value::U8(n) => Some(u32::from(n)),
        Value::I32(n) => u32::try_from(n).ok(),
        _ => None,
    }
}

fn get_f32(dict: &HashMap<String, OwnedValue>, key: &str) -> Option<f32> {
    match Value::from(dict.get(key)?.clone()) {
        Value::F64(f) => Some(f as f32),
        Value::I32(n) => Some(n as f32),
        _ => None,
    }
}

fn get_bool(dict: &HashMap<String, OwnedValue>, key: &str) -> Option<bool> {
    match Value::from(dict.get(key)?.clone()) {
        Value::Bool(b) => Some(b),
        _ => None,
    }
}

fn get_str(dict: &HashMap<String, OwnedValue>, key: &str) -> Option<String> {
    match Value::from(dict.get(key)?.clone()) {
        Value::Str(s) if !s.is_empty() => Some(s.to_string()),
        _ => None,
    }
}

/// Hex string (`"D30156"`, `"1A0"`) → number.
fn get_hex(dict: &HashMap<String, OwnedValue>, key: &str) -> Option<u64> {
    u64::from_str_radix(get_str(dict, key)?.trim(), 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict(entries: &[(&str, Value<'_>)]) -> HashMap<String, OwnedValue> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), OwnedValue::try_from(v.clone()).unwrap()))
            .collect()
    }

    fn lte(
        serving: bool,
        pci: &str,
        earfcn: u32,
        rsrp: Option<f64>,
    ) -> HashMap<String, OwnedValue> {
        let mut entries = vec![
            ("cell-type", Value::U32(CELL_LTE)),
            ("serving", Value::Bool(serving)),
            ("physical-ci", Value::from(pci)),
            ("earfcn", Value::U32(earfcn)),
        ];
        if let Some(r) = rsrp {
            entries.push(("rsrp", Value::F64(r)));
        }
        dict(&entries)
    }

    #[test]
    fn parses_an_lte_serving_cell() {
        let d = dict(&[
            ("cell-type", Value::U32(CELL_LTE)),
            ("serving", Value::Bool(true)),
            ("operator-id", Value::from("23003")),
            ("tac", Value::from("84CD")),
            ("ci", Value::from("D30156")),
            ("physical-ci", Value::from("1A0")),
            ("earfcn", Value::U32(6300)),
            ("rsrp", Value::F64(-97.5)),
            ("rsrq", Value::F64(-11.0)),
            ("timing-advance", Value::U32(3)),
        ]);
        let c = parse_cell(&d).unwrap();
        assert_eq!(c.tech, Some(AccessTech::Lte));
        assert!(c.serving);
        assert_eq!(c.mcc_mnc.as_deref(), Some("23003"));
        assert_eq!(c.tac_lac, Some(0x84CD));
        assert_eq!(c.cell_id, Some(0xD30156));
        assert_eq!(c.pci, Some(0x1A0));
        assert_eq!(c.earfcn, Some(6300));
        assert_eq!(c.band.as_deref(), Some("B20"));
        assert_eq!(c.rsrp_dbm, Some(-97.5));
        assert_eq!(c.rsrq_db, Some(-11.0));
        assert_eq!(c.timing_advance, Some(3));
    }

    #[test]
    fn skips_unmapped_cell_types_and_bad_values() {
        // CDMA
        assert!(parse_cell(&dict(&[("cell-type", Value::U32(1))])).is_none());
        // no cell-type at all
        assert!(parse_cell(&dict(&[("serving", Value::Bool(true))])).is_none());
        // garbage hex and an out-of-range PCI read as unknown, not as an error
        let c = parse_cell(&dict(&[
            ("cell-type", Value::U32(CELL_LTE)),
            ("ci", Value::from("zz")),
            ("physical-ci", Value::from("FFFFF")),
        ]))
        .unwrap();
        assert_eq!((c.cell_id, c.pci, c.serving), (None, None, false));
    }

    #[test]
    fn serving_lte_fills_flat_fields_and_neighbors_are_sorted() {
        let cells = [
            lte(false, "10", 6300, Some(-110.0)),
            lte(true, "1A0", 6300, Some(-95.0)),
            lte(false, "11", 1849, None),
            lte(false, "12", 6300, Some(-101.0)),
        ];
        let mut m = RfMetrics {
            rsrp_dbm: Some(-94.0), // from Signal; must not be overwritten
            ..Default::default()
        };
        apply_cells(&mut m, cells.iter().filter_map(parse_cell).collect());
        assert_eq!(m.pci, Some(0x1A0));
        assert_eq!(m.earfcn, Some(6300));
        assert_eq!(m.band.as_deref(), Some("B20"));
        assert_eq!(m.rsrp_dbm, Some(-94.0));
        let order: Vec<_> = m.neighbor_cells.iter().map(|c| c.pci.unwrap()).collect();
        assert_eq!(order, vec![0x12, 0x10, 0x11]);
    }

    #[test]
    fn nsa_keeps_the_lte_anchor_and_takes_nr_arfcn() {
        let nr = dict(&[
            ("cell-type", Value::U32(CELL_5GNR)),
            ("serving", Value::Bool(true)),
            ("physical-ci", Value::from("2F")),
            ("nrarfcn", Value::U32(636_666)),
        ]);
        let cells = [nr, lte(true, "1A0", 1849, Some(-90.0))];
        let mut m = RfMetrics::default();
        apply_cells(&mut m, cells.iter().filter_map(parse_cell).collect());
        assert_eq!(m.pci, Some(0x1A0));
        assert_eq!(m.band.as_deref(), Some("B3"));
        assert_eq!(m.nr_arfcn, Some(636_666));
        assert!(m.neighbor_cells.is_empty());
    }

    #[test]
    fn no_cells_leaves_metrics_alone() {
        let mut m = RfMetrics {
            band: Some("31,33".into()),
            ..Default::default()
        };
        apply_cells(&mut m, Vec::new());
        assert_eq!(m.band.as_deref(), Some("31,33"));
        assert!(m.neighbor_cells.is_empty());
    }
}

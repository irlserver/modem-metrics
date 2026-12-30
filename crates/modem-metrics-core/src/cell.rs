//! Per-cell radio information: the serving cell and the neighbors a modem
//! reports.
//!
//! The serving cell's identity (cell id, TAC, EARFCN, PCI, band) also lands
//! in the flat [`crate::RfMetrics`] fields, so consumers that only care about
//! "where am I attached" need not walk a list. Neighbours are what handover
//! prediction and coverage mapping need: a neighbor whose RSRP climbs past
//! the serving cell's is the next cell the network will move the modem to.

use serde::{Deserialize, Serialize};

use crate::AccessTech;

/// One cell as reported by the modem, serving or neighbor. Every field is
/// optional: modems report different subsets, and neighbors usually carry
/// less than the serving cell (often just PCI, EARFCN and RSRP/RSRQ).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CellInfo {
    /// Access technology of this cell (`Lte`, `Nr5g`, `Umts`, `Gsm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tech: Option<AccessTech>,
    /// `true` for a serving cell, `false` for a neighbor.
    pub serving: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcc_mnc: Option<String>,
    /// E-UTRAN / NR cell identity (28 / 36 bits). For LTE the eNodeB id is
    /// `cell_id >> 8`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cell_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tac_lac: Option<u32>,
    /// Physical cell id (0–503 LTE, 0–1007 NR). Not unique: tells cells on
    /// the same EARFCN apart within an area.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pci: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earfcn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nr_arfcn: Option<u32>,
    /// 3GPP band name, e.g. `"B20"`. Derived from the EARFCN when the
    /// provider doesn't report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rsrp_dbm: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rsrq_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sinr_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_advance: Option<u32>,
}

/// LTE downlink EARFCN ranges, 3GPP TS 36.101 table 5.7.3-1: `(band, first, last)`.
///
/// A subset: the common European, North American and TDD bands. An EARFCN
/// outside it yields `None` rather than a guess; extend the table as needed.
const LTE_BANDS: &[(u16, u32, u32)] = &[
    (1, 0, 599),
    (2, 600, 1199),
    (3, 1200, 1949),
    (4, 1950, 2399),
    (5, 2400, 2649),
    (7, 2750, 3449),
    (8, 3450, 3799),
    (12, 5010, 5179),
    (13, 5180, 5279),
    (17, 5730, 5849),
    (20, 6150, 6449),
    (25, 8040, 8689),
    (26, 8690, 9039),
    (28, 9210, 9659),
    (32, 9920, 10359),
    (38, 37750, 38249),
    (40, 38650, 39649),
    (41, 39650, 41589),
    (42, 41590, 43589),
    (43, 43590, 45589),
];

/// LTE band name (`"B20"`) for a downlink EARFCN, `None` when it's outside
/// [`LTE_BANDS`].
pub fn lte_band_from_earfcn(earfcn: u32) -> Option<String> {
    LTE_BANDS
        .iter()
        .find(|(_, lo, hi)| (*lo..=*hi).contains(&earfcn))
        .map(|(band, _, _)| format!("B{band}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earfcn_maps_to_band() {
        assert_eq!(lte_band_from_earfcn(6300).as_deref(), Some("B20"));
        assert_eq!(lte_band_from_earfcn(1849).as_deref(), Some("B3"));
        assert_eq!(lte_band_from_earfcn(0).as_deref(), Some("B1"));
        assert_eq!(lte_band_from_earfcn(9659).as_deref(), Some("B28"));
        assert_eq!(lte_band_from_earfcn(38000).as_deref(), Some("B38"));
    }

    #[test]
    fn earfcn_outside_the_table_has_no_band() {
        // Gap between B8 and B12, and far above the table.
        assert_eq!(lte_band_from_earfcn(4000), None);
        assert_eq!(lte_band_from_earfcn(99_999), None);
    }

    #[test]
    fn empty_cell_serialises_compactly() {
        let json = serde_json::to_string(&CellInfo::default()).unwrap();
        assert_eq!(json, r#"{"serving":false}"#);
    }
}

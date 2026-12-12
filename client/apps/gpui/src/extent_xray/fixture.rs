//! Fixture tables for tests and the debug screenshot fixture: a compact
//! JSON form of a result set (`{"columns": [[name, type]], "rows": [[…]]}`)
//! turned into the cells the query service delivers.

use sqlly_core::{CellValue, ResultColumn};

use super::model::RawTable;

/// The debug screenshot fixture's stand-in cluster, database and table:
/// plainly not a real cluster, so a demo X-ray never reads as one.
pub const DEMO_CLUSTER: &str = "demo-cluster.example";
pub const DEMO_DATABASE: &str = "DemoDatabase";
pub const DEMO_TABLE: &str = "DemoStormEvents";

pub const DETAILS: &str = include_str!("../../tests/fixtures/extent_xray/details.json");
#[cfg(test)]
pub const DETAILS_RENAMED: &str =
    include_str!("../../tests/fixtures/extent_xray/details_renamed.json");
pub const EXTENTS_UNHEALTHY: &str =
    include_str!("../../tests/fixtures/extent_xray/extents_unhealthy.json");
#[cfg(test)]
pub const EXTENTS_HEALTHY: &str =
    include_str!("../../tests/fixtures/extent_xray/extents_healthy.json");
#[cfg(test)]
pub const EXTENTS_FEW: &str = include_str!("../../tests/fixtures/extent_xray/extents_few.json");

/// Parse a fixture; panics on malformed fixture text (fixtures are ours).
pub fn raw_table(text: &str) -> RawTable {
    let json: serde_json::Value = serde_json::from_str(text).expect("fixture JSON");
    let columns = json["columns"]
        .as_array()
        .expect("fixture columns")
        .iter()
        .map(|c| ResultColumn {
            name: c[0].as_str().unwrap_or_default().to_string(),
            data_type: c[1].as_str().unwrap_or_default().to_string(),
            nullable: true,
        })
        .collect();
    let rows = json["rows"]
        .as_array()
        .expect("fixture rows")
        .iter()
        .map(|row| {
            row.as_array()
                .map(|cells| cells.iter().map(cell).collect())
                .unwrap_or_default()
        })
        .collect();
    RawTable { columns, rows }
}

fn cell(value: &serde_json::Value) -> CellValue {
    match value {
        serde_json::Value::Null => CellValue::Null,
        serde_json::Value::Bool(b) => CellValue::Bool(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => CellValue::I64(i),
            None => CellValue::F64(n.as_f64().unwrap_or_default()),
        },
        serde_json::Value::String(s) => CellValue::String(s.clone()),
        other => CellValue::String(other.to_string()),
    }
}

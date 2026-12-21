//! XMLA / DAX diagnostic queries and VertiPaq memory analyzer for Microsoft
//! Fabric Semantic Models.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::export::{csv_field, csv_notice, md_cell};
use crate::rest::encode_path_segment;

/// Builds the XMLA endpoint URI for a Fabric / Power BI workspace:
/// `powerbi://api.powerbi.com/v1.0/myorg/<url_encoded_workspace>`.
pub fn xmla_endpoint_uri(workspace_name: &str) -> String {
    format!(
        "powerbi://api.powerbi.com/v1.0/myorg/{}",
        encode_path_segment(workspace_name.trim())
    )
}

/// Language of a Semantic Model diagnostic query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DaxQueryLanguage {
    Dax,
    DmvSql,
}

/// One diagnostic query template for XMLA / DAX Studio-style inspection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaxDiagnosticQuery {
    pub id: String,
    pub title: String,
    pub description: String,
    pub language: DaxQueryLanguage,
    pub query: String,
}

/// Returns standard DAX `INFO.VIEW.*` and VertiPaq `$SYSTEM.DISCOVER_*` DMV
/// query templates.
pub fn dax_diagnostic_queries() -> Vec<DaxDiagnosticQuery> {
    vec![
        DaxDiagnosticQuery {
            id: "info-view-tables".to_string(),
            title: "Model Tables (INFO.VIEW.TABLES)".to_string(),
            description: "List tables, storage modes, and visibility in the semantic model."
                .to_string(),
            language: DaxQueryLanguage::Dax,
            query: "EVALUATE INFO.VIEW.TABLES()".to_string(),
        },
        DaxDiagnosticQuery {
            id: "info-view-columns".to_string(),
            title: "Model Columns (INFO.VIEW.COLUMNS)".to_string(),
            description: "List columns, data types, and display folders across all tables."
                .to_string(),
            language: DaxQueryLanguage::Dax,
            query: "EVALUATE INFO.VIEW.COLUMNS()".to_string(),
        },
        DaxDiagnosticQuery {
            id: "info-view-measures".to_string(),
            title: "Model Measures (INFO.VIEW.MEASURES)".to_string(),
            description: "Inspect all DAX measures, expressions, and format strings.".to_string(),
            language: DaxQueryLanguage::Dax,
            query: "EVALUATE INFO.VIEW.MEASURES()".to_string(),
        },
        DaxDiagnosticQuery {
            id: "info-view-relationships".to_string(),
            title: "Model Relationships (INFO.VIEW.RELATIONSHIPS)".to_string(),
            description: "Inspect cardinality, cross-filter direction, and active relationships."
                .to_string(),
            language: DaxQueryLanguage::Dax,
            query: "EVALUATE INFO.VIEW.RELATIONSHIPS()".to_string(),
        },
        DaxDiagnosticQuery {
            id: "dmv-storage-table-columns".to_string(),
            title: "VertiPaq Column Storage (DISCOVER_STORAGE_TABLE_COLUMNS)".to_string(),
            description: "Inspect dictionary sizes, column types, and encoding metadata."
                .to_string(),
            language: DaxQueryLanguage::DmvSql,
            query: "SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLE_COLUMNS".to_string(),
        },
        DaxDiagnosticQuery {
            id: "dmv-storage-column-segments".to_string(),
            title: "VertiPaq Column Segments (DISCOVER_STORAGE_TABLE_COLUMN_SEGMENTS)".to_string(),
            description: "Inspect segment row counts, compression, and data bytes per column."
                .to_string(),
            language: DaxQueryLanguage::DmvSql,
            query: "SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLE_COLUMN_SEGMENTS".to_string(),
        },
        DaxDiagnosticQuery {
            id: "dmv-storage-tables".to_string(),
            title: "VertiPaq Storage Tables (DISCOVER_STORAGE_TABLES)".to_string(),
            description: "Inspect VertiPaq storage table row counts and partition sizes."
                .to_string(),
            language: DaxQueryLanguage::DmvSql,
            query: "SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLES".to_string(),
        },
    ]
}

fn default_true() -> bool {
    true
}

/// Raw per-column VertiPaq storage input (from DMV output or test fixtures).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertiPaqColumnInput {
    pub table_name: String,
    pub column_name: String,
    pub data_type: String,
    pub cardinality: u64,
    pub data_bytes: u64,
    pub dictionary_bytes: u64,
    pub hierarchy_bytes: u64,
    #[serde(default = "default_true")]
    pub is_referenced: bool,
    #[serde(default)]
    pub encoding: Option<String>,
}

/// Analyzed memory statistics for one VertiPaq column.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VertiPaqColumnStat {
    pub table_name: String,
    pub column_name: String,
    pub data_type: String,
    pub cardinality: u64,
    pub data_bytes: u64,
    pub dictionary_bytes: u64,
    pub hierarchy_bytes: u64,
    pub total_bytes: u64,
    pub pct_of_model: f64,
    pub pct_of_table: f64,
    pub is_referenced: bool,
    pub encoding: Option<String>,
}

/// Aggregated memory statistics for one VertiPaq table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VertiPaqTableStat {
    pub table_name: String,
    pub column_count: usize,
    pub max_cardinality: u64,
    pub data_bytes: u64,
    pub dictionary_bytes: u64,
    pub hierarchy_bytes: u64,
    pub total_bytes: u64,
    pub pct_of_model: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VertiPaqFindingSeverity {
    Info,
    Warning,
    Critical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VertiPaqFindingKind {
    HighCardinality,
    DictionaryBloat,
    UnusedHighMemoryColumn,
}

/// Actionable memory or modeling finding detected by [`analyze_vertipaq`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertiPaqFinding {
    pub kind: VertiPaqFindingKind,
    pub severity: VertiPaqFindingSeverity,
    pub table_name: String,
    pub column_name: String,
    pub message: String,
    pub recommendation: String,
}

/// Complete VertiPaq memory report for a semantic model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VertiPaqModelReport {
    pub model_name: String,
    pub total_bytes: u64,
    pub total_data_bytes: u64,
    pub total_dictionary_bytes: u64,
    pub total_hierarchy_bytes: u64,
    pub tables: Vec<VertiPaqTableStat>,
    pub columns: Vec<VertiPaqColumnStat>,
    pub top_columns: Vec<VertiPaqColumnStat>,
    pub findings: Vec<VertiPaqFinding>,
}

const HIGH_CARDINALITY_WARNING: u64 = 1_000_000;
const HIGH_CARDINALITY_CRITICAL: u64 = 10_000_000;
const DICTIONARY_BLOAT_MODEL_SHARE: f64 = 0.25;
const UNUSED_COLUMN_MIN_BYTES: u64 = 10 * 1024 * 1024;
const UNUSED_COLUMN_MIN_PCT: f64 = 5.0;

fn pct(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        ((part as f64 / whole as f64) * 10_000.0).round() / 100.0
    }
}

/// Aggregates column storage inputs into per-table totals, model percentages,
/// top-N columns, and VertiPaq optimization findings.
pub fn analyze_vertipaq(
    model_name: &str,
    columns: Vec<VertiPaqColumnInput>,
) -> VertiPaqModelReport {
    let mut total_data_bytes: u64 = 0;
    let mut total_dictionary_bytes: u64 = 0;
    let mut total_hierarchy_bytes: u64 = 0;

    #[derive(Default)]
    struct TableAcc {
        column_count: usize,
        max_cardinality: u64,
        data_bytes: u64,
        dictionary_bytes: u64,
        hierarchy_bytes: u64,
    }

    let mut table_map: BTreeMap<String, TableAcc> = BTreeMap::new();
    for col in &columns {
        total_data_bytes = total_data_bytes.saturating_add(col.data_bytes);
        total_dictionary_bytes = total_dictionary_bytes.saturating_add(col.dictionary_bytes);
        total_hierarchy_bytes = total_hierarchy_bytes.saturating_add(col.hierarchy_bytes);

        let entry = table_map.entry(col.table_name.clone()).or_default();
        entry.column_count += 1;
        entry.max_cardinality = entry.max_cardinality.max(col.cardinality);
        entry.data_bytes = entry.data_bytes.saturating_add(col.data_bytes);
        entry.dictionary_bytes = entry.dictionary_bytes.saturating_add(col.dictionary_bytes);
        entry.hierarchy_bytes = entry.hierarchy_bytes.saturating_add(col.hierarchy_bytes);
    }

    let total_bytes = total_data_bytes
        .saturating_add(total_dictionary_bytes)
        .saturating_add(total_hierarchy_bytes);

    let mut table_totals: BTreeMap<String, u64> = BTreeMap::new();
    let mut tables: Vec<VertiPaqTableStat> = table_map
        .into_iter()
        .map(|(table_name, acc)| {
            let t_total = acc
                .data_bytes
                .saturating_add(acc.dictionary_bytes)
                .saturating_add(acc.hierarchy_bytes);
            table_totals.insert(table_name.clone(), t_total);
            VertiPaqTableStat {
                table_name,
                column_count: acc.column_count,
                max_cardinality: acc.max_cardinality,
                data_bytes: acc.data_bytes,
                dictionary_bytes: acc.dictionary_bytes,
                hierarchy_bytes: acc.hierarchy_bytes,
                total_bytes: t_total,
                pct_of_model: pct(t_total, total_bytes),
            }
        })
        .collect();
    tables.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.table_name.cmp(&b.table_name))
    });

    let mut col_stats: Vec<VertiPaqColumnStat> = columns
        .into_iter()
        .map(|col| {
            let col_total = col
                .data_bytes
                .saturating_add(col.dictionary_bytes)
                .saturating_add(col.hierarchy_bytes);
            let t_total = table_totals.get(&col.table_name).copied().unwrap_or(0);
            VertiPaqColumnStat {
                table_name: col.table_name,
                column_name: col.column_name,
                data_type: col.data_type,
                cardinality: col.cardinality,
                data_bytes: col.data_bytes,
                dictionary_bytes: col.dictionary_bytes,
                hierarchy_bytes: col.hierarchy_bytes,
                total_bytes: col_total,
                pct_of_model: pct(col_total, total_bytes),
                pct_of_table: pct(col_total, t_total),
                is_referenced: col.is_referenced,
                encoding: col.encoding,
            }
        })
        .collect();
    col_stats.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.table_name.cmp(&b.table_name))
            .then_with(|| a.column_name.cmp(&b.column_name))
    });

    let mut findings = Vec::new();
    for col in &col_stats {
        if col.cardinality >= HIGH_CARDINALITY_WARNING {
            let severity = if col.cardinality >= HIGH_CARDINALITY_CRITICAL {
                VertiPaqFindingSeverity::Critical
            } else {
                VertiPaqFindingSeverity::Warning
            };
            findings.push(VertiPaqFinding {
                kind: VertiPaqFindingKind::HighCardinality,
                severity,
                table_name: col.table_name.clone(),
                column_name: col.column_name.clone(),
                message: format!(
                    "Column {}.{} has high cardinality ({} distinct values, {:.2}% of model memory).",
                    col.table_name, col.column_name, col.cardinality, col.pct_of_model
                ),
                recommendation: "Split timestamps into date + time columns, remove surrogate/GUID keys not used in relationships, or round high-precision floats.".to_string(),
            });
        }

        if total_bytes > 0
            && (col.dictionary_bytes as f64 / total_bytes as f64) > DICTIONARY_BLOAT_MODEL_SHARE
        {
            let dict_pct = pct(col.dictionary_bytes, total_bytes);
            findings.push(VertiPaqFinding {
                kind: VertiPaqFindingKind::DictionaryBloat,
                severity: VertiPaqFindingSeverity::Critical,
                table_name: col.table_name.clone(),
                column_name: col.column_name.clone(),
                message: format!(
                    "Column {}.{} dictionary alone consumes {} bytes ({:.2}% of total model memory, threshold > 25%).",
                    col.table_name, col.column_name, col.dictionary_bytes, dict_pct
                ),
                recommendation: "Switch high-cardinality numeric columns to Value encoding or remove free-text/GUID columns from the model.".to_string(),
            });
        }

        if !col.is_referenced
            && (col.total_bytes >= UNUSED_COLUMN_MIN_BYTES
                || col.pct_of_model >= UNUSED_COLUMN_MIN_PCT)
        {
            findings.push(VertiPaqFinding {
                kind: VertiPaqFindingKind::UnusedHighMemoryColumn,
                severity: VertiPaqFindingSeverity::Warning,
                table_name: col.table_name.clone(),
                column_name: col.column_name.clone(),
                message: format!(
                    "Unreferenced column {}.{} consumes {} bytes ({:.2}% of model memory).",
                    col.table_name, col.column_name, col.total_bytes, col.pct_of_model
                ),
                recommendation: "Exclude this column from the semantic model / Power Query projection to reclaim memory and speed up refresh.".to_string(),
            });
        }
    }

    let top_columns = col_stats.iter().take(10).cloned().collect();

    VertiPaqModelReport {
        model_name: model_name.to_string(),
        total_bytes,
        total_data_bytes,
        total_dictionary_bytes,
        total_hierarchy_bytes,
        tables,
        columns: col_stats,
        top_columns,
        findings,
    }
}

/// Parses DMV JSON output (either a bare JSON array of row objects or an
/// object wrapping `rows`, `results`, or `value`) into [`VertiPaqColumnInput`].
pub fn parse_vertipaq_dmv_json(json_str: &str) -> Result<Vec<VertiPaqColumnInput>, String> {
    let root: Value = serde_json::from_str(json_str)
        .map_err(|e| format!("VertiPaq DMV output is not valid JSON: {e}"))?;
    let rows = match &root {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(map) => map
            .get("rows")
            .or_else(|| map.get("results"))
            .or_else(|| map.get("value"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| {
                "VertiPaq DMV JSON object must contain a `rows`, `results`, or `value` array"
                    .to_string()
            })?,
        _ => {
            return Err("VertiPaq DMV JSON must be an array or an object with a rows array".into());
        }
    };

    let mut out = Vec::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let Some(obj) = row.as_object() else {
            return Err(format!("DMV row {idx} is not a JSON object"));
        };
        let get_str = |keys: &[&str]| -> Option<String> {
            keys.iter()
                .find_map(|k| {
                    obj.get(*k)
                        .or_else(|| {
                            obj.iter()
                                .find(|(ek, _)| ek.eq_ignore_ascii_case(k))
                                .map(|(_, v)| v)
                        })
                        .and_then(Value::as_str)
                })
                .map(str::to_string)
        };
        let get_u64 = |keys: &[&str]| -> u64 {
            keys.iter()
                .find_map(|k| {
                    let v = obj.get(*k).or_else(|| {
                        obj.iter()
                            .find(|(ek, _)| ek.eq_ignore_ascii_case(k))
                            .map(|(_, v)| v)
                    })?;
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                })
                .unwrap_or(0)
        };
        let get_bool = |keys: &[&str], default: bool| -> bool {
            keys.iter()
                .find_map(|k| {
                    let v = obj.get(*k).or_else(|| {
                        obj.iter()
                            .find(|(ek, _)| ek.eq_ignore_ascii_case(k))
                            .map(|(_, v)| v)
                    })?;
                    v.as_bool()
                })
                .unwrap_or(default)
        };

        let table_name = get_str(&["DIMENSION_NAME", "TABLE_NAME", "table_name", "table"])
            .ok_or_else(|| format!("DMV row {idx} is missing table name"))?;
        let column_name = get_str(&["ATTRIBUTE_NAME", "COLUMN_NAME", "column_name", "column"])
            .ok_or_else(|| format!("DMV row {idx} is missing column name"))?;
        let data_type = get_str(&["DATATYPE", "DATA_TYPE", "data_type", "type"])
            .unwrap_or_else(|| "Unknown".to_string());
        let cardinality = get_u64(&["CARDINALITY", "ROWS_COUNT", "cardinality"]);
        let data_bytes = get_u64(&["USED_SIZE", "DATA_SIZE", "data_bytes", "data_size"]);
        let dictionary_bytes = get_u64(&["DICTIONARY_SIZE", "dictionary_bytes", "dictionary_size"]);
        let hierarchy_bytes = get_u64(&["HIERARCHY_SIZE", "hierarchy_bytes", "hierarchy_size"]);
        let is_referenced = get_bool(&["IS_REFERENCED", "is_referenced", "referenced"], true);
        let encoding = get_str(&["ENCODING", "encoding", "COLUMN_ENCODING"]);

        out.push(VertiPaqColumnInput {
            table_name,
            column_name,
            data_type,
            cardinality,
            data_bytes,
            dictionary_bytes,
            hierarchy_bytes,
            is_referenced,
            encoding,
        });
    }

    Ok(out)
}

/// Sample VertiPaq report for the Larkspur Outfitters semantic model.
pub fn sample_vertipaq_report() -> VertiPaqModelReport {
    analyze_vertipaq(
        "Larkspur Sales",
        vec![
            VertiPaqColumnInput {
                table_name: "fact_orders".to_string(),
                column_name: "order_guid".to_string(),
                data_type: "String".to_string(),
                cardinality: 12_400_000,
                data_bytes: 28_000_000,
                dictionary_bytes: 165_000_000,
                hierarchy_bytes: 14_000_000,
                is_referenced: false,
                encoding: Some("HASH".to_string()),
            },
            VertiPaqColumnInput {
                table_name: "fact_orders".to_string(),
                column_name: "event_timestamp".to_string(),
                data_type: "DateTime".to_string(),
                cardinality: 4_850_000,
                data_bytes: 42_000_000,
                dictionary_bytes: 38_000_000,
                hierarchy_bytes: 12_000_000,
                is_referenced: true,
                encoding: Some("HASH".to_string()),
            },
            VertiPaqColumnInput {
                table_name: "fact_orders".to_string(),
                column_name: "net_amount".to_string(),
                data_type: "Decimal".to_string(),
                cardinality: 84_200,
                data_bytes: 18_500_000,
                dictionary_bytes: 1_200_000,
                hierarchy_bytes: 600_000,
                is_referenced: true,
                encoding: Some("VALUE".to_string()),
            },
            VertiPaqColumnInput {
                table_name: "dim_customer".to_string(),
                column_name: "customer_key".to_string(),
                data_type: "Int64".to_string(),
                cardinality: 620_000,
                data_bytes: 6_400_000,
                dictionary_bytes: 5_100_000,
                hierarchy_bytes: 2_300_000,
                is_referenced: true,
                encoding: Some("VALUE".to_string()),
            },
            VertiPaqColumnInput {
                table_name: "dim_product".to_string(),
                column_name: "sku".to_string(),
                data_type: "String".to_string(),
                cardinality: 18_500,
                data_bytes: 450_000,
                dictionary_bytes: 1_100_000,
                hierarchy_bytes: 180_000,
                is_referenced: true,
                encoding: Some("HASH".to_string()),
            },
        ],
    )
}

/// Exports a [`VertiPaqModelReport`] as pretty-printed JSON.
pub fn vertipaq_to_json(report: &VertiPaqModelReport) -> String {
    let val = json!(report);
    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
}

/// Exports a [`VertiPaqModelReport`] as a Markdown report.
pub fn vertipaq_to_markdown(report: &VertiPaqModelReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# VertiPaq Memory Report: {}\n\n",
        md_cell(&report.model_name)
    ));
    out.push_str(&format!(
        "- **Total memory**: {} bytes (Data: {}, Dictionary: {}, Hierarchy: {})\n\
         - **Tables**: {}\n\
         - **Columns**: {}\n\
         - **Findings**: {}\n\n",
        report.total_bytes,
        report.total_data_bytes,
        report.total_dictionary_bytes,
        report.total_hierarchy_bytes,
        report.tables.len(),
        report.columns.len(),
        report.findings.len(),
    ));

    out.push_str("## Tables\n\n");
    out.push_str("| Table | Columns | Max Cardinality | Total Bytes | % Model |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for t in &report.tables {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {:.2}% |\n",
            md_cell(&t.table_name),
            t.column_count,
            t.max_cardinality,
            t.total_bytes,
            t.pct_of_model
        ));
    }

    out.push_str("\n## Top Columns by Memory\n\n");
    out.push_str(
        "| Table | Column | Type | Cardinality | Data | Dictionary | Hierarchy | Total | % Model |\n",
    );
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for c in &report.top_columns {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {:.2}% |\n",
            md_cell(&c.table_name),
            md_cell(&c.column_name),
            md_cell(&c.data_type),
            c.cardinality,
            c.data_bytes,
            c.dictionary_bytes,
            c.hierarchy_bytes,
            c.total_bytes,
            c.pct_of_model
        ));
    }

    if !report.findings.is_empty() {
        out.push_str("\n## Findings\n\n");
        for f in &report.findings {
            out.push_str(&format!(
                "- **{:?} ({:?})** `{}.{}`: {} *Recommendation:* {}\n",
                f.severity,
                f.kind,
                md_cell(&f.table_name),
                md_cell(&f.column_name),
                md_cell(&f.message),
                md_cell(&f.recommendation)
            ));
        }
    }

    out
}

/// Exports a [`VertiPaqModelReport`] as formula-safe RFC 4180 CSV with CRLF
/// line endings.
pub fn vertipaq_to_csv(report: &VertiPaqModelReport) -> String {
    let mut out = csv_notice(&format!(
        "VertiPaq report for {}; total_bytes={}; {} tables; {} columns; {} findings",
        report.model_name,
        report.total_bytes,
        report.tables.len(),
        report.columns.len(),
        report.findings.len()
    ));
    out.push_str(
        "table_name,column_name,data_type,cardinality,data_bytes,dictionary_bytes,hierarchy_bytes,total_bytes,pct_of_model,pct_of_table,is_referenced,encoding\r\n",
    );
    for c in &report.columns {
        let card = c.cardinality.to_string();
        let data = c.data_bytes.to_string();
        let dict = c.dictionary_bytes.to_string();
        let hier = c.hierarchy_bytes.to_string();
        let tot = c.total_bytes.to_string();
        let pct_m = format!("{:.2}", c.pct_of_model);
        let pct_t = format!("{:.2}", c.pct_of_table);
        let is_ref = c.is_referenced.to_string();
        let enc = c.encoding.as_deref().unwrap_or("");
        let row = [
            c.table_name.as_str(),
            c.column_name.as_str(),
            c.data_type.as_str(),
            card.as_str(),
            data.as_str(),
            dict.as_str(),
            hier.as_str(),
            tot.as_str(),
            pct_m.as_str(),
            pct_t.as_str(),
            is_ref.as_str(),
            enc,
        ];
        out.push_str(
            &row.iter()
                .map(|v| csv_field(v))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xmla_uri_encodes_workspace_name() {
        assert_eq!(
            xmla_endpoint_uri("Larkspur Sales [Prod]"),
            "powerbi://api.powerbi.com/v1.0/myorg/Larkspur%20Sales%20%5BProd%5D"
        );
    }

    #[test]
    fn dax_diagnostic_queries_include_info_views_and_dmvs() {
        let queries = dax_diagnostic_queries();
        assert_eq!(queries.len(), 7);
        let texts: Vec<&str> = queries.iter().map(|q| q.query.as_str()).collect();
        assert!(texts.contains(&"EVALUATE INFO.VIEW.TABLES()"));
        assert!(texts.contains(&"EVALUATE INFO.VIEW.COLUMNS()"));
        assert!(texts.contains(&"EVALUATE INFO.VIEW.MEASURES()"));
        assert!(texts.contains(&"EVALUATE INFO.VIEW.RELATIONSHIPS()"));
        assert!(texts.contains(&"SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLE_COLUMNS"));
        assert!(texts.contains(&"SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLE_COLUMN_SEGMENTS"));
        assert!(texts.contains(&"SELECT * FROM $SYSTEM.DISCOVER_STORAGE_TABLES"));
    }

    #[test]
    fn analyzes_vertipaq_totals_percentages_and_findings() {
        let report = sample_vertipaq_report();
        assert_eq!(report.model_name, "Larkspur Sales");
        assert!(report.total_bytes > 0);
        assert_eq!(report.tables[0].table_name, "fact_orders");
        assert_eq!(report.top_columns[0].column_name, "order_guid");

        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VertiPaqFindingKind::HighCardinality
                    && f.column_name == "order_guid"
                    && f.severity == VertiPaqFindingSeverity::Critical)
        );
        assert!(report.findings.iter().any(
            |f| f.kind == VertiPaqFindingKind::DictionaryBloat && f.column_name == "order_guid"
        ));
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == VertiPaqFindingKind::UnusedHighMemoryColumn
                    && f.column_name == "order_guid")
        );
    }

    #[test]
    fn parses_dmv_json_array_and_wrapped_object() {
        let raw = r#"{
            "rows": [
                {
                    "DIMENSION_NAME": "fact_sales",
                    "ATTRIBUTE_NAME": "sale_id",
                    "DATATYPE": "Int64",
                    "CARDINALITY": 2500000,
                    "USED_SIZE": 12000000,
                    "DICTIONARY_SIZE": 40000000,
                    "HIERARCHY_SIZE": 5000000,
                    "IS_REFERENCED": false,
                    "ENCODING": "HASH"
                }
            ]
        }"#;
        let cols = parse_vertipaq_dmv_json(raw).unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].table_name, "fact_sales");
        assert_eq!(cols[0].column_name, "sale_id");
        assert_eq!(cols[0].cardinality, 2_500_000);
        assert!(!cols[0].is_referenced);

        let report = analyze_vertipaq("TestModel", cols);
        assert_eq!(report.total_bytes, 57_000_000);
        assert_eq!(report.tables.len(), 1);
        assert_eq!(report.findings.len(), 3);
    }

    #[test]
    fn exporters_produce_valid_json_markdown_and_csv() {
        let report = sample_vertipaq_report();
        let json_str = vertipaq_to_json(&report);
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["model_name"], "Larkspur Sales");

        let md = vertipaq_to_markdown(&report).replace("\r\n", "\n");
        assert!(md.contains("# VertiPaq Memory Report: Larkspur Sales"));
        assert!(md.contains("order\\_guid") || md.contains("order_guid"));
        assert!(md.contains("## Findings"));

        let csv = vertipaq_to_csv(&report);
        assert!(csv.contains("fact_orders,order_guid,String"));
    }
}

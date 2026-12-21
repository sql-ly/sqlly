//! Local Semantic Model Best Practice Analyzer (BPA) for Microsoft Fabric.
//!
//! Runs tabular model lint rules locally over a parsed
//! [`crate::tmdl_explorer::SemanticModelGraph`], preserving each finding's
//! `source_path` and 1-based `line` number for jump-to-line navigation in the
//! Definition viewer.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};
use crate::tmdl_explorer::{
    CrossFilterDirection, RelationshipCardinality, SemanticModelGraph, TableMode, TmdlTable,
    build_measure_dependency_graph, sample_semantic_model_graph, strip_dax_comments_and_strings,
};

/// Severity of a Best Practice Analyzer finding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BpaSeverity {
    Info,
    Warning,
    Error,
}

impl BpaSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Warning => "Warning",
            Self::Info => "Info",
        }
    }
}

/// One Best Practice Analyzer lint finding with exact jump-to-line location.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BpaFinding {
    pub rule_id: String,
    pub rule_name: String,
    pub severity: BpaSeverity,
    pub object_type: String,
    pub object_name: String,
    pub message: String,
    pub recommendation: String,
    pub source_path: String,
    /// 1-based line number in `source_path`.
    pub line: usize,
}

/// Complete Best Practice Analyzer report for a Semantic Model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BpaReport {
    pub model_name: String,
    pub tables_checked: usize,
    pub measures_checked: usize,
    pub relationships_checked: usize,
    pub error_count: usize,
    pub warning_count: usize,
    pub info_count: usize,
    pub findings: Vec<BpaFinding>,
}

/// Run all local Best Practice Analyzer rules (`BPA001`..=`BPA008`) over a
/// parsed [`SemanticModelGraph`].
pub fn run_bpa(model: &SemanticModelGraph) -> BpaReport {
    let mut findings = Vec::new();

    let table_map: BTreeMap<String, &TmdlTable> = model
        .tables
        .iter()
        .map(|t| (t.name.to_ascii_lowercase(), t))
        .collect();

    // BPA001: Auto date/time enabled or LocalDateTable_* / DateTableTemplate_* present.
    if model.auto_date_time == Some(true) {
        findings.push(BpaFinding {
            rule_id: "BPA001".into(),
            rule_name: "Auto date/time enabled".into(),
            severity: BpaSeverity::Warning,
            object_type: "Model".into(),
            object_name: model.model_name.clone(),
            message: "Auto date/time (__PBI_TimeIntelligenceEnabled) is enabled on this model."
                .into(),
            recommendation: "Disable Auto date/time and use a dedicated Date dimension table to avoid hidden LocalDateTable bloat.".into(),
            source_path: model.model_source_path.clone(),
            line: model.model_line.max(1),
        });
    }
    for t in &model.tables {
        let lower = t.name.to_ascii_lowercase();
        if lower.starts_with("localdatetable_") || lower.starts_with("datetabletemplate_") {
            findings.push(BpaFinding {
                rule_id: "BPA001".into(),
                rule_name: "Auto date/time table present".into(),
                severity: BpaSeverity::Warning,
                object_type: "Table".into(),
                object_name: t.name.clone(),
                message: format!(
                    "Auto-generated date table `{}` inflates model memory.",
                    t.name
                ),
                recommendation:
                    "Disable Auto date/time in Power BI Desktop and mark a shared Date table."
                        .into(),
                source_path: t.source_path.clone(),
                line: t.line.max(1),
            });
        }
    }

    // Track foreign-key columns for BPA004.
    let mut fk_columns: BTreeSet<(String, String)> = BTreeSet::new();

    for rel in &model.relationships {
        // Record foreign key columns.
        match rel.cardinality {
            RelationshipCardinality::ManyToOne | RelationshipCardinality::ManyToMany => {
                fk_columns.insert((
                    rel.from_table.to_ascii_lowercase(),
                    rel.from_column.to_ascii_lowercase(),
                ));
            }
            RelationshipCardinality::OneToMany => {
                fk_columns.insert((
                    rel.to_table.to_ascii_lowercase(),
                    rel.to_column.to_ascii_lowercase(),
                ));
            }
            _ => {}
        }

        // BPA002: Bi-directional cross-filtering relationship.
        if rel.cross_filter_direction == CrossFilterDirection::Both {
            findings.push(BpaFinding {
                rule_id: "BPA002".into(),
                rule_name: "Bi-directional cross-filtering".into(),
                severity: BpaSeverity::Warning,
                object_type: "Relationship".into(),
                object_name: rel.name.clone(),
                message: format!(
                    "Relationship `{}` ({}.{} -> {}.{}) uses bi-directional cross-filtering.",
                    rel.name, rel.from_table, rel.from_column, rel.to_table, rel.to_column
                ),
                recommendation: "Use single-direction filtering and apply CROSSFILTER() in specific measures only when needed.".into(),
                source_path: rel.source_path.clone(),
                line: rel.line.max(1),
            });
        }

        // BPA003: Floating-point (double/float) column used as a relationship key.
        let check_float_side = |tname: &str, cname: &str| -> Option<String> {
            let tbl = table_map.get(&tname.to_ascii_lowercase())?;
            let col = tbl
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(cname))?;
            let dt = col.data_type.to_ascii_lowercase();
            if matches!(dt.as_str(), "double" | "float" | "single" | "real") {
                Some(col.data_type.clone())
            } else {
                None
            }
        };
        if let Some(dt) = check_float_side(&rel.from_table, &rel.from_column)
            .or_else(|| check_float_side(&rel.to_table, &rel.to_column))
        {
            findings.push(BpaFinding {
                rule_id: "BPA003".into(),
                rule_name: "Floating-point relationship key".into(),
                severity: BpaSeverity::Error,
                object_type: "Relationship".into(),
                object_name: rel.name.clone(),
                message: format!(
                    "Relationship `{}` joins on a floating-point (`{dt}`) column ({}.{} -> {}.{}).",
                    rel.name, rel.from_table, rel.from_column, rel.to_table, rel.to_column
                ),
                recommendation: "Change relationship key columns to whole numbers (`int64`) or fixed-precision keys to avoid rounding mismatches.".into(),
                source_path: rel.source_path.clone(),
                line: rel.line.max(1),
            });
        }

        // BPA005: DirectQuery / Dual mixed-mode relationship pitfalls or many-to-many.
        let from_mode = table_map
            .get(&rel.from_table.to_ascii_lowercase())
            .map(|t| t.mode)
            .unwrap_or(TableMode::Unknown);
        let to_mode = table_map
            .get(&rel.to_table.to_ascii_lowercase())
            .map(|t| t.mode)
            .unwrap_or(TableMode::Unknown);

        let is_dq_mixed = (from_mode == TableMode::DirectQuery
            && matches!(to_mode, TableMode::Import | TableMode::DirectLake))
            || (to_mode == TableMode::DirectQuery
                && matches!(from_mode, TableMode::Import | TableMode::DirectLake));

        if is_dq_mixed || rel.cardinality == RelationshipCardinality::ManyToMany {
            let reason = if is_dq_mixed {
                format!(
                    "Limited relationship between {} ({}) and {} ({}) can force expensive cross-source queries.",
                    rel.from_table,
                    from_mode.label(),
                    rel.to_table,
                    to_mode.label()
                )
            } else {
                format!(
                    "Many-to-many relationship between {} and {} can cause ambiguous totals and slow storage engine queries.",
                    rel.from_table, rel.to_table
                )
            };
            findings.push(BpaFinding {
                rule_id: "BPA005".into(),
                rule_name: "Mixed-mode or many-to-many relationship".into(),
                severity: BpaSeverity::Warning,
                object_type: "Relationship".into(),
                object_name: rel.name.clone(),
                message: reason,
                recommendation: "Set shared dimensions to Dual mode (or unify on Direct Lake) and use a bridge table instead of many-to-many.".into(),
                source_path: rel.source_path.clone(),
                line: rel.line.max(1),
            });
        }
    }

    // BPA004, BPA006, BPA007 across tables, columns, and measures.
    let mut measures_checked = 0usize;
    for t in &model.tables {
        let is_date_table = t.name.to_ascii_lowercase().contains("date")
            || t.name.to_ascii_lowercase().contains("calendar");

        for c in &t.columns {
            if !c.is_hidden {
                let key = (t.name.to_ascii_lowercase(), c.name.to_ascii_lowercase());
                let cname_lower = c.name.to_ascii_lowercase();
                let dt_lower = c.data_type.to_ascii_lowercase();
                let is_fk = fk_columns.contains(&key);
                let is_guid = cname_lower.contains("guid") || cname_lower.contains("uuid");
                let is_fact_datetime = !is_date_table && dt_lower == "datetime";

                if is_fk || is_guid || is_fact_datetime {
                    let why = if is_fk {
                        "Foreign-key column is visible to report authors."
                    } else if is_guid {
                        "High-cardinality GUID/UUID column is visible."
                    } else {
                        "High-cardinality DateTime column on a non-Date table is visible."
                    };
                    findings.push(BpaFinding {
                        rule_id: "BPA004".into(),
                        rule_name: "Visible key or high-cardinality column".into(),
                        severity: BpaSeverity::Warning,
                        object_type: "Column".into(),
                        object_name: format!("{}.{}", t.name, c.name),
                        message: format!("Column `{}.{}`: {why}", t.name, c.name),
                        recommendation: "Set `isHidden` on foreign keys and high-cardinality technical columns, or split DateTime into separate Date and Time columns.".into(),
                        source_path: t.source_path.clone(),
                        line: c.line.max(1),
                    });
                }
            }
        }

        for m in &t.measures {
            measures_checked += 1;

            // BPA006: Measure missing formatString.
            if m.format_string
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                findings.push(BpaFinding {
                    rule_id: "BPA006".into(),
                    rule_name: "Measure missing formatString".into(),
                    severity: BpaSeverity::Info,
                    object_type: "Measure".into(),
                    object_name: format!("{}.[{}]", t.name, m.name),
                    message: format!("Measure `[{}]` on table `{}` has no formatString.", m.name, t.name),
                    recommendation: "Specify an explicit `formatString` (e.g. `#,0`, `$#,0.00`, `0.0%`) for consistent visual rendering.".into(),
                    source_path: t.source_path.clone(),
                    line: m.line.max(1),
                });
            }

            // BPA007: DAX anti-patterns (`IFERROR(` or raw `/` division).
            let clean_dax = strip_dax_comments_and_strings(&m.expression);
            let upper = clean_dax.to_ascii_uppercase();
            let has_iferror = upper.contains("IFERROR(") || upper.contains("IFERROR (");
            let has_raw_div = clean_dax.contains('/');
            if has_iferror || has_raw_div {
                let mut patterns = Vec::new();
                if has_iferror {
                    patterns.push("IFERROR()");
                }
                if has_raw_div {
                    patterns.push("raw `/` division");
                }
                findings.push(BpaFinding {
                    rule_id: "BPA007".into(),
                    rule_name: "DAX anti-pattern".into(),
                    severity: BpaSeverity::Warning,
                    object_type: "Measure".into(),
                    object_name: format!("{}.[{}]", t.name, m.name),
                    message: format!(
                        "Measure `[{}]` uses {} which hurts Formula Engine performance or risks divide-by-zero errors.",
                        m.name,
                        patterns.join(" and ")
                    ),
                    recommendation: "Replace raw `/` with `DIVIDE(numerator, denominator)` and avoid wrapping expressions in `IFERROR()`.".into(),
                    source_path: t.source_path.clone(),
                    line: m.line.max(1),
                });
            }
        }
    }

    // BPA008: Unused columns (from MeasureDependencyGraph).
    let deps = build_measure_dependency_graph(model);
    for unused in &deps.unused_columns {
        let (src_path, col_line) = table_map
            .get(&unused.table.to_ascii_lowercase())
            .map(|t| {
                let l = t
                    .columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&unused.column))
                    .map(|c| c.line)
                    .unwrap_or(t.line);
                (t.source_path.clone(), l.max(1))
            })
            .unwrap_or_else(|| (model.model_source_path.clone(), 1));
        findings.push(BpaFinding {
            rule_id: "BPA008".into(),
            rule_name: "Unused column".into(),
            severity: BpaSeverity::Info,
            object_type: "Column".into(),
            object_name: format!("{}.{}", unused.table, unused.column),
            message: format!(
                "Column `{}.{}` is not referenced by any measure, relationship, sort-by, or RLS rule.",
                unused.table, unused.column
            ),
            recommendation: "Verify whether report visuals use this column; remove unused columns to reduce memory footprint.".into(),
            source_path: src_path,
            line: col_line,
        });
    }

    // Sort: Error -> Warning -> Info, then rule_id, then source_path, then line.
    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.rule_id.cmp(&b.rule_id))
            .then_with(|| a.source_path.cmp(&b.source_path))
            .then_with(|| a.line.cmp(&b.line))
            .then_with(|| a.object_name.cmp(&b.object_name))
    });

    let error_count = findings
        .iter()
        .filter(|f| f.severity == BpaSeverity::Error)
        .count();
    let warning_count = findings
        .iter()
        .filter(|f| f.severity == BpaSeverity::Warning)
        .count();
    let info_count = findings
        .iter()
        .filter(|f| f.severity == BpaSeverity::Info)
        .count();

    BpaReport {
        model_name: model.model_name.clone(),
        tables_checked: model.tables.len(),
        measures_checked,
        relationships_checked: model.relationships.len(),
        error_count,
        warning_count,
        info_count,
        findings,
    }
}

/// Export a [`BpaReport`] as pretty JSON.
pub fn bpa_to_json(report: &BpaReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

/// Export a [`BpaReport`] as a Markdown report.
pub fn bpa_to_markdown(report: &BpaReport) -> String {
    let mut out = format!(
        "# Semantic Model Best Practice Analyzer: `{}`\n\nChecked **{}** table(s), **{}** measure(s), **{}** relationship(s) — **{}** error(s), **{}** warning(s), **{}** info.\n\n",
        report.model_name.replace('`', "'"),
        report.tables_checked,
        report.measures_checked,
        report.relationships_checked,
        report.error_count,
        report.warning_count,
        report.info_count,
    );
    if report.findings.is_empty() {
        out.push_str("No Best Practice Analyzer findings.\n");
        return out;
    }
    out.push_str("| Severity | Rule | Object | Location | Message |\n|---|---|---|---|---|\n");
    for f in &report.findings {
        out.push_str(&format!(
            "| **{}** | {} | {} | {}:{} | {} |\n",
            f.severity.label(),
            md_cell(&f.rule_id),
            md_cell(&f.object_name),
            md_cell(&f.source_path),
            f.line,
            md_cell(&f.message),
        ));
    }
    out
}

/// Export a [`BpaReport`] as RFC 4180 CSV.
pub fn bpa_to_csv(report: &BpaReport) -> String {
    let mut out = String::from(
        "severity,rule_id,rule_name,object_type,object_name,source_path,line,message,recommendation\n",
    );
    for f in &report.findings {
        let cells = [
            csv_field(f.severity.label()),
            csv_field(&f.rule_id),
            csv_field(&f.rule_name),
            csv_field(&f.object_type),
            csv_field(&f.object_name),
            csv_field(&f.source_path),
            f.line.to_string(),
            csv_field(&f.message),
            csv_field(&f.recommendation),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Run the Best Practice Analyzer against [`sample_semantic_model_graph`] for
/// UI previews, demos, and tests.
pub fn sample_bpa_report() -> BpaReport {
    run_bpa(&sample_semantic_model_graph())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::{DecodedDefinition, DecodedPart, PartKind};
    use crate::tmdl_explorer::parse_semantic_model;

    fn tmdl_part(path: &str, text: &str) -> DecodedPart {
        DecodedPart {
            path: path.into(),
            kind: PartKind::Tmdl,
            bytes: text.as_bytes().to_vec(),
            sha256: String::new(),
            text: Some(text.into()),
        }
    }

    #[test]
    fn triggers_all_eight_bpa_rules_with_source_locations() {
        let def = DecodedDefinition {
            format: Some("TMDL".into()),
            parts: vec![
                tmdl_part(
                    "definition/model.tmdl",
                    "model DirtyModel\n\tannotation __PBI_TimeIntelligenceEnabled = 1\n",
                ),
                tmdl_part(
                    "definition/tables/LocalDateTable_abc.tmdl",
                    "table LocalDateTable_abc\n\tcolumn Date\n\t\tdataType: dateTime\n",
                ),
                tmdl_part(
                    "definition/tables/Sales.tmdl",
                    "\
table Sales
\tcolumn CustKey
\t\tdataType: double
\tcolumn EventGuid
\t\tdataType: string
\tcolumn UnusedCol
\t\tdataType: string
\tmeasure 'Bad Ratio' = IFERROR(SUM(Sales[CustKey]) / 10, 0)
\tpartition Sales = entity
\t\tmode: directQuery
",
                ),
                tmdl_part(
                    "definition/tables/Customer.tmdl",
                    "\
table Customer
\tcolumn CustKey
\t\tdataType: double
\tpartition Customer = m
\t\tmode: import
",
                ),
                tmdl_part(
                    "definition/relationships.tmdl",
                    "\
relationship Sales_Customer
\tfromColumn: Sales.CustKey
\ttoColumn: Customer.CustKey
\tfromCardinality: many
\ttoCardinality: many
\tcrossFilteringBehavior: bothDirections
",
                ),
            ],
            rejected: Vec::new(),
        };

        let model = parse_semantic_model(&def);
        let report = run_bpa(&model);

        let rules: BTreeSet<&str> = report.findings.iter().map(|f| f.rule_id.as_str()).collect();
        for expected in [
            "BPA001", "BPA002", "BPA003", "BPA004", "BPA005", "BPA006", "BPA007", "BPA008",
        ] {
            assert!(
                rules.contains(expected),
                "expected rule {expected} to fire; got {rules:?}"
            );
        }
        assert!(report.error_count >= 1);
        assert!(report.warning_count >= 4);
        assert!(report.info_count >= 2);

        // Every finding must carry a non-empty source_path and 1-based line.
        for f in &report.findings {
            assert!(!f.source_path.is_empty(), "missing source_path on {f:?}");
            assert!(f.line >= 1, "line must be >= 1 on {f:?}");
        }

        let json = bpa_to_json(&report).unwrap();
        assert!(json.contains("BPA003"));
        let md = bpa_to_markdown(&report);
        assert!(md.contains("# Semantic Model Best Practice Analyzer: `DirtyModel`"));
        let csv = bpa_to_csv(&report);
        assert!(csv.contains("Error,BPA003"));
    }

    #[test]
    fn sample_bpa_report_runs_cleanly_and_ignores_comments_for_division() {
        let report = sample_bpa_report();
        assert_eq!(report.model_name, "RetailSales");
        assert!(report.findings.iter().any(|f| f.rule_id == "BPA006"));
        assert!(report.findings.iter().any(|f| f.rule_id == "BPA007"));
        assert!(report.findings.iter().any(|f| f.rule_id == "BPA008"));

        // Verify a measure with `//` comment and `DIVIDE(...)` does NOT trigger BPA007.
        let clean_def = DecodedDefinition {
            format: Some("TMDL".into()),
            parts: vec![tmdl_part(
                "definition/tables/Clean.tmdl",
                "\
table Clean
\tcolumn Amount
\t\tdataType: decimal
\tmeasure SafeRatio = DIVIDE(SUM(Clean[Amount]), 100) // safe / comment
\t\tformatString: 0.0%
",
            )],
            rejected: Vec::new(),
        };
        let clean_report = run_bpa(&parse_semantic_model(&clean_def));
        assert!(
            !clean_report.findings.iter().any(|f| f.rule_id == "BPA007"),
            "comment slash should not trigger BPA007: {:?}",
            clean_report.findings
        );
    }
}

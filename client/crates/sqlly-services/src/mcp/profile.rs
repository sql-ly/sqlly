//! One-shot table data profiling and anomaly detection for MCP tools/resources.

use std::fmt::Write as _;

use sqlly_core::{CellValue, ResultColumn};

use crate::analytics::Completeness;
use crate::analytics::profile::{KeyCandidate, ProfileOptions, ResultProfile, profile_rows};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnomalyKind {
    AllNull,
    HighNullRate,
    ConstantValue,
    UniqueCandidateKey,
    EmptyStrings,
    LeadingOrTrailingWhitespace,
}

impl AnomalyKind {
    pub fn label(&self) -> &'static str {
        match self {
            Self::AllNull => "all_null",
            Self::HighNullRate => "high_null_rate",
            Self::ConstantValue => "constant_value",
            Self::UniqueCandidateKey => "candidate_key",
            Self::EmptyStrings => "empty_strings",
            Self::LeadingOrTrailingWhitespace => "surrounding_whitespace",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnAnomaly {
    pub column: String,
    pub kind: AnomalyKind,
    pub detail: String,
}

pub fn build_table_profile(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    completeness: Completeness,
) -> (ResultProfile, Vec<ColumnAnomaly>) {
    let options = ProfileOptions::default();
    let profile = profile_rows(columns, rows, completeness, &options);
    let anomalies = detect_anomalies(&profile, rows);
    (profile, anomalies)
}

pub fn detect_anomalies(profile: &ResultProfile, rows: &[Vec<CellValue>]) -> Vec<ColumnAnomaly> {
    let mut out = Vec::new();
    if profile.row_count == 0 {
        return out;
    }

    for (idx, col) in profile.columns.iter().enumerate() {
        let non_null = col.non_null_count();
        if col.null_count == col.count {
            out.push(ColumnAnomaly {
                column: col.name.clone(),
                kind: AnomalyKind::AllNull,
                detail: "100% NULL across all sampled rows".into(),
            });
            continue;
        }
        if col.null_rate >= 0.5 {
            out.push(ColumnAnomaly {
                column: col.name.clone(),
                kind: AnomalyKind::HighNullRate,
                detail: format!(
                    "{:.1}% NULL ({}/{})",
                    col.null_rate * 100.0,
                    col.null_count,
                    col.count
                ),
            });
        }
        if non_null >= 5 && col.distinct.value == 1 {
            out.push(ColumnAnomaly {
                column: col.name.clone(),
                kind: AnomalyKind::ConstantValue,
                detail: format!("only 1 distinct non-NULL value across {non_null} rows"),
            });
        }
        if matches!(
            col.candidate_key,
            KeyCandidate::Unique | KeyCandidate::LikelyUnique
        ) && col.count >= 2
        {
            out.push(ColumnAnomaly {
                column: col.name.clone(),
                kind: AnomalyKind::UniqueCandidateKey,
                detail: "non-NULL and 100% unique in sample (candidate key)".into(),
            });
        }

        let mut empty_count = 0usize;
        let mut ws_count = 0usize;
        for row in rows {
            if let Some(CellValue::String(s)) = row.get(idx) {
                if s.is_empty() {
                    empty_count += 1;
                } else if s.trim() != s {
                    ws_count += 1;
                }
            }
        }
        if empty_count > 0 {
            out.push(ColumnAnomaly {
                column: col.name.clone(),
                kind: AnomalyKind::EmptyStrings,
                detail: format!("{empty_count} empty string value(s) (distinct from NULL)"),
            });
        }
        if ws_count > 0 {
            out.push(ColumnAnomaly {
                column: col.name.clone(),
                kind: AnomalyKind::LeadingOrTrailingWhitespace,
                detail: format!("{ws_count} value(s) have leading or trailing whitespace"),
            });
        }
    }

    out
}

pub fn format_table_profile(
    connection: &str,
    database: &str,
    table: &str,
    total_row_count: Option<u64>,
    profile: &ResultProfile,
    anomalies: &[ColumnAnomaly],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# Table Profile: `{table}`");
    let _ = writeln!(out, "- Connection: `{connection}` (database `{database}`)");
    match total_row_count {
        Some(total) => {
            let _ = writeln!(
                out,
                "- Sampled rows: {} (total table rows: {})",
                profile.row_count, total
            );
        }
        None => {
            let _ = writeln!(out, "- Sampled rows: {}", profile.row_count);
        }
    }
    let _ = writeln!(
        out,
        "- Completeness: {}\n",
        if profile.completeness.is_complete() {
            "complete"
        } else {
            "sampled / truncated"
        }
    );

    if profile.columns.is_empty() {
        out.push_str("No columns returned.\n");
        return out;
    }

    out.push_str("## Columns\n\n");
    out.push_str("column | type | null% | distinct | range / summary | top values\n");
    for col in &profile.columns {
        let null_pct = format!("{:.1}%", col.null_rate * 100.0);
        let distinct_str = if !col.distinct.approximate {
            col.distinct.value.to_string()
        } else {
            format!("~{}", col.distinct.value)
        };
        let summary = if let Some(n) = &col.numeric {
            format!(
                "min={:.4} max={:.4} mean={:.4} p50={:.4} p95={:.4}",
                n.min, n.max, n.mean, n.percentiles.p50, n.percentiles.p95
            )
        } else if let Some(t) = &col.temporal {
            format!("{} .. {}", t.min, t.max)
        } else if let Some(b) = &col.boolean {
            format!("true={} false={}", b.true_count, b.false_count)
        } else if let Some(tx) = &col.text {
            format!(
                "len {}..{} (empty={})",
                tx.min_length, tx.max_length, tx.empty_count
            )
        } else {
            "—".to_string()
        };

        let top: Vec<String> = col
            .top_values
            .iter()
            .take(3)
            .map(|v| {
                let cleaned = v.value.replace(['\r', '\n', '|'], " ");
                let short: String = cleaned.chars().take(24).collect();
                format!("`{short}` ({})", v.count)
            })
            .collect();
        let top_str = if top.is_empty() {
            "—".to_string()
        } else {
            top.join(", ")
        };

        let _ = writeln!(
            out,
            "{} | {} | {} | {} | {} | {}",
            col.name, col.data_type, null_pct, distinct_str, summary, top_str
        );
    }

    if !anomalies.is_empty() {
        out.push_str("\n## Data Quality & Anomaly Flags\n");
        for a in anomalies {
            let _ = writeln!(
                out,
                "- **{}** (`{}`): {}",
                a.column,
                a.kind.label(),
                a.detail
            );
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rc(name: &str, ty: &str) -> ResultColumn {
        ResultColumn {
            name: name.into(),
            data_type: ty.into(),
            nullable: true,
        }
    }

    #[test]
    fn profiles_columns_and_flags_anomalies() {
        let cols = vec![
            rc("id", "INTEGER"),
            rc("status", "TEXT"),
            rc("notes", "TEXT"),
            rc("amount", "REAL"),
        ];
        let rows = vec![
            vec![
                CellValue::I64(1),
                CellValue::String("active".into()),
                CellValue::Null,
                CellValue::F64(10.0),
            ],
            vec![
                CellValue::I64(2),
                CellValue::String("active".into()),
                CellValue::Null,
                CellValue::F64(20.0),
            ],
            vec![
                CellValue::I64(3),
                CellValue::String("active".into()),
                CellValue::Null,
                CellValue::F64(30.0),
            ],
            vec![
                CellValue::I64(4),
                CellValue::String("active".into()),
                CellValue::Null,
                CellValue::F64(40.0),
            ],
            vec![
                CellValue::I64(5),
                CellValue::String("active".into()),
                CellValue::Null,
                CellValue::F64(50.0),
            ],
        ];

        let (profile, anomalies) = build_table_profile(&cols, &rows, Completeness::Complete);
        assert_eq!(profile.row_count, 5);
        assert!(
            anomalies
                .iter()
                .any(|a| a.column == "notes" && a.kind == AnomalyKind::AllNull)
        );
        assert!(
            anomalies
                .iter()
                .any(|a| a.column == "status" && a.kind == AnomalyKind::ConstantValue)
        );
        assert!(
            anomalies
                .iter()
                .any(|a| a.column == "id" && a.kind == AnomalyKind::UniqueCandidateKey)
        );

        let md = format_table_profile("local", "main", "orders", Some(5), &profile, &anomalies);
        assert!(md.contains("Table Profile: `orders`"));
        assert!(md.contains("all_null"));
        assert!(md.contains("constant_value"));
    }

    #[test]
    fn flags_empty_strings_and_surrounding_whitespace() {
        let cols = vec![rc("name", "TEXT")];
        let rows = vec![
            vec![CellValue::String("".into())],
            vec![CellValue::String(" alice ".into())],
            vec![CellValue::String("bob".into())],
        ];
        let (_, anomalies) = build_table_profile(&cols, &rows, Completeness::Complete);
        assert!(
            anomalies
                .iter()
                .any(|a| a.kind == AnomalyKind::EmptyStrings)
        );
        assert!(
            anomalies
                .iter()
                .any(|a| a.kind == AnomalyKind::LeadingOrTrailingWhitespace)
        );
    }
}

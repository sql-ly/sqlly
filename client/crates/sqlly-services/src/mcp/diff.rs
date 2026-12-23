//! Schema diff and bounded keyed table-data diff formatting for MCP tools.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use sqlly_core::{CellValue, ResultColumn};

use crate::datacompare::DataDiff;
use crate::mcp::windowing::truncate_cell;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSnapshot {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableSnapshotInfo {
    pub columns: Vec<ColumnSnapshot>,
    pub primary_key: Vec<String>,
    pub indexes: BTreeMap<String, Vec<String>>,
    pub foreign_keys: BTreeSet<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SchemaSnapshot {
    pub label: String,
    pub tables: BTreeMap<String, TableSnapshotInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnDiff {
    pub column: String,
    pub left_type: String,
    pub right_type: String,
    pub left_nullable: bool,
    pub right_nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSchemaDiff {
    pub table: String,
    pub columns_only_left: Vec<String>,
    pub columns_only_right: Vec<String>,
    pub column_changes: Vec<ColumnDiff>,
    pub primary_key_changed: Option<(Vec<String>, Vec<String>)>,
    pub indexes_only_left: Vec<String>,
    pub indexes_only_right: Vec<String>,
    pub index_changes: Vec<(String, Vec<String>, Vec<String>)>,
    pub fks_only_left: Vec<String>,
    pub fks_only_right: Vec<String>,
}

impl TableSchemaDiff {
    pub fn is_empty(&self) -> bool {
        self.columns_only_left.is_empty()
            && self.columns_only_right.is_empty()
            && self.column_changes.is_empty()
            && self.primary_key_changed.is_none()
            && self.indexes_only_left.is_empty()
            && self.indexes_only_right.is_empty()
            && self.index_changes.is_empty()
            && self.fks_only_left.is_empty()
            && self.fks_only_right.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDiffReport {
    pub left_label: String,
    pub right_label: String,
    pub tables_only_left: Vec<String>,
    pub tables_only_right: Vec<String>,
    pub table_changes: Vec<TableSchemaDiff>,
    pub identical_tables: usize,
}

impl SchemaDiffReport {
    pub fn is_identical(&self) -> bool {
        self.tables_only_left.is_empty()
            && self.tables_only_right.is_empty()
            && self.table_changes.is_empty()
    }

    pub fn format_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# Schema Diff: `{}` vs `{}`\n",
            self.left_label, self.right_label
        );
        if self.is_identical() {
            let _ = writeln!(
                out,
                "Schemas are identical across {} table(s).",
                self.identical_tables
            );
            return out;
        }
        let _ = writeln!(
            out,
            "- Only in left (`{}`): {} table(s)\n- Only in right (`{}`): {} table(s)\n- Modified tables: {}\n- Identical tables: {}\n",
            self.left_label,
            self.tables_only_left.len(),
            self.right_label,
            self.tables_only_right.len(),
            self.table_changes.len(),
            self.identical_tables
        );

        if !self.tables_only_left.is_empty() {
            let _ = writeln!(out, "## Tables only in `{}`", self.left_label);
            for t in &self.tables_only_left {
                let _ = writeln!(out, "- `{t}`");
            }
            out.push('\n');
        }
        if !self.tables_only_right.is_empty() {
            let _ = writeln!(out, "## Tables only in `{}`", self.right_label);
            for t in &self.tables_only_right {
                let _ = writeln!(out, "- `{t}`");
            }
            out.push('\n');
        }
        if !self.table_changes.is_empty() {
            let _ = writeln!(out, "## Modified Tables");
            for tc in &self.table_changes {
                let _ = writeln!(out, "\n### `{}`", tc.table);
                for c in &tc.columns_only_left {
                    let _ = writeln!(out, "- Column only in left: `{c}`");
                }
                for c in &tc.columns_only_right {
                    let _ = writeln!(out, "- Column only in right: `{c}`");
                }
                for ch in &tc.column_changes {
                    let _ = writeln!(
                        out,
                        "- Column `{}` changed: left `{} ({})` vs right `{} ({})`",
                        ch.column,
                        ch.left_type,
                        if ch.left_nullable { "NULL" } else { "NOT NULL" },
                        ch.right_type,
                        if ch.right_nullable {
                            "NULL"
                        } else {
                            "NOT NULL"
                        },
                    );
                }
                if let Some((lpk, rpk)) = &tc.primary_key_changed {
                    let _ = writeln!(
                        out,
                        "- Primary key changed: left `({})` vs right `({})`",
                        lpk.join(", "),
                        rpk.join(", ")
                    );
                }
                for i in &tc.indexes_only_left {
                    let _ = writeln!(out, "- Index only in left: `{i}`");
                }
                for i in &tc.indexes_only_right {
                    let _ = writeln!(out, "- Index only in right: `{i}`");
                }
                for (name, lcols, rcols) in &tc.index_changes {
                    let _ = writeln!(
                        out,
                        "- Index `{name}` columns changed: left `({})` vs right `({})`",
                        lcols.join(", "),
                        rcols.join(", ")
                    );
                }
                for fk in &tc.fks_only_left {
                    let _ = writeln!(out, "- Foreign key only in left: `{fk}`");
                }
                for fk in &tc.fks_only_right {
                    let _ = writeln!(out, "- Foreign key only in right: `{fk}`");
                }
            }
        }
        out
    }
}

pub fn compute_schema_diff(left: &SchemaSnapshot, right: &SchemaSnapshot) -> SchemaDiffReport {
    let left_keys: BTreeMap<String, &String> = left
        .tables
        .keys()
        .map(|k| (k.to_ascii_lowercase(), k))
        .collect();
    let right_keys: BTreeMap<String, &String> = right
        .tables
        .keys()
        .map(|k| (k.to_ascii_lowercase(), k))
        .collect();

    let mut tables_only_left = Vec::new();
    let mut tables_only_right = Vec::new();
    let mut table_changes = Vec::new();
    let mut identical_tables = 0usize;

    for (norm, orig_left) in &left_keys {
        if !right_keys.contains_key(norm) {
            tables_only_left.push((*orig_left).clone());
        }
    }
    for (norm, orig_right) in &right_keys {
        if !left_keys.contains_key(norm) {
            tables_only_right.push((*orig_right).clone());
        }
    }

    for (norm, orig_left) in &left_keys {
        let Some(orig_right) = right_keys.get(norm) else {
            continue;
        };
        let lt = &left.tables[*orig_left];
        let rt = &right.tables[*orig_right];

        let lcols: BTreeMap<String, &ColumnSnapshot> = lt
            .columns
            .iter()
            .map(|c| (c.name.to_ascii_lowercase(), c))
            .collect();
        let rcols: BTreeMap<String, &ColumnSnapshot> = rt
            .columns
            .iter()
            .map(|c| (c.name.to_ascii_lowercase(), c))
            .collect();

        let columns_only_left: Vec<String> = lcols
            .iter()
            .filter(|(k, _)| !rcols.contains_key(*k))
            .map(|(_, c)| format!("{} {}", c.name, c.data_type))
            .collect();
        let columns_only_right: Vec<String> = rcols
            .iter()
            .filter(|(k, _)| !lcols.contains_key(*k))
            .map(|(_, c)| format!("{} {}", c.name, c.data_type))
            .collect();

        let mut column_changes = Vec::new();
        for (ck, lc) in &lcols {
            if let Some(rc) = rcols.get(ck)
                && (!lc.data_type.eq_ignore_ascii_case(&rc.data_type) || lc.nullable != rc.nullable)
            {
                column_changes.push(ColumnDiff {
                    column: lc.name.clone(),
                    left_type: lc.data_type.clone(),
                    right_type: rc.data_type.clone(),
                    left_nullable: lc.nullable,
                    right_nullable: rc.nullable,
                });
            }
        }

        let lpk_norm: Vec<String> = lt
            .primary_key
            .iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let rpk_norm: Vec<String> = rt
            .primary_key
            .iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let primary_key_changed = if lpk_norm != rpk_norm {
            Some((lt.primary_key.clone(), rt.primary_key.clone()))
        } else {
            None
        };

        let lidx: BTreeMap<String, (&String, &Vec<String>)> = lt
            .indexes
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), (k, v)))
            .collect();
        let ridx: BTreeMap<String, (&String, &Vec<String>)> = rt
            .indexes
            .iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), (k, v)))
            .collect();

        let indexes_only_left: Vec<String> = lidx
            .iter()
            .filter(|(k, _)| !ridx.contains_key(*k))
            .map(|(_, (name, cols))| format!("{name} ({})", cols.join(", ")))
            .collect();
        let indexes_only_right: Vec<String> = ridx
            .iter()
            .filter(|(k, _)| !lidx.contains_key(*k))
            .map(|(_, (name, cols))| format!("{name} ({})", cols.join(", ")))
            .collect();

        let mut index_changes = Vec::new();
        for (ik, (name, lcols_i)) in &lidx {
            if let Some((_, rcols_i)) = ridx.get(ik) {
                let ln: Vec<String> = lcols_i.iter().map(|s| s.to_ascii_lowercase()).collect();
                let rn: Vec<String> = rcols_i.iter().map(|s| s.to_ascii_lowercase()).collect();
                if ln != rn {
                    index_changes.push(((*name).clone(), (*lcols_i).clone(), (*rcols_i).clone()));
                }
            }
        }

        let lfks: BTreeMap<String, &String> = lt
            .foreign_keys
            .iter()
            .map(|f| (f.to_ascii_lowercase(), f))
            .collect();
        let rfks: BTreeMap<String, &String> = rt
            .foreign_keys
            .iter()
            .map(|f| (f.to_ascii_lowercase(), f))
            .collect();
        let fks_only_left: Vec<String> = lfks
            .iter()
            .filter(|(k, _)| !rfks.contains_key(*k))
            .map(|(_, f)| (*f).clone())
            .collect();
        let fks_only_right: Vec<String> = rfks
            .iter()
            .filter(|(k, _)| !lfks.contains_key(*k))
            .map(|(_, f)| (*f).clone())
            .collect();

        let diff = TableSchemaDiff {
            table: (*orig_left).clone(),
            columns_only_left,
            columns_only_right,
            column_changes,
            primary_key_changed,
            indexes_only_left,
            indexes_only_right,
            index_changes,
            fks_only_left,
            fks_only_right,
        };
        if diff.is_empty() {
            identical_tables += 1;
        } else {
            table_changes.push(diff);
        }
    }

    SchemaDiffReport {
        left_label: left.label.clone(),
        right_label: right.label.clone(),
        tables_only_left,
        tables_only_right,
        table_changes,
        identical_tables,
    }
}

fn fmt_cell(cell: &CellValue, max_chars: usize) -> String {
    match cell {
        CellValue::Null => "NULL".to_string(),
        other => {
            let s = crate::metadata::cell_to_string(Some(other.clone())).unwrap_or_default();
            truncate_cell(&s, max_chars).0
        }
    }
}

pub fn format_data_diff(
    left_label: &str,
    right_label: &str,
    columns: &[ResultColumn],
    key_columns: &[String],
    diff: &DataDiff,
    max_examples: usize,
    max_cell_chars: usize,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Table Data Diff: `{left_label}` vs `{right_label}`\n"
    );
    let _ = writeln!(out, "- Key columns: `{}`", key_columns.join(", "));
    let _ = writeln!(
        out,
        "- Rows scanned: left={}, right={}",
        diff.scanned_left, diff.scanned_right
    );
    let _ = writeln!(out, "- Unchanged: {}", diff.unchanged);
    let _ = writeln!(out, "- Only in left: {}", diff.only_left.len());
    let _ = writeln!(out, "- Only in right: {}", diff.only_right.len());
    let _ = writeln!(out, "- Changed: {}", diff.changed.len());
    if let Some(msg) = &diff.truncated {
        let _ = writeln!(out, "- Truncated: {}", msg.fallback());
    }

    if diff.only_left.is_empty() && diff.only_right.is_empty() && diff.changed.is_empty() {
        out.push_str("\nNo row differences found within the scanned window.\n");
        return out;
    }

    let col_names: Vec<&str> = columns.iter().map(|c| c.name.as_str()).collect();

    if !diff.only_left.is_empty() {
        let _ = writeln!(
            out,
            "\n## Rows only in left (showing up to {max_examples} of {})",
            diff.only_left.len()
        );
        let _ = writeln!(out, "{}", col_names.join(" | "));
        for row in diff.only_left.iter().take(max_examples) {
            let line: Vec<String> = row
                .iter()
                .map(|c| fmt_cell(c, max_cell_chars).replace(['\r', '\n'], " "))
                .collect();
            let _ = writeln!(out, "{}", line.join(" | "));
        }
    }

    if !diff.only_right.is_empty() {
        let _ = writeln!(
            out,
            "\n## Rows only in right (showing up to {max_examples} of {})",
            diff.only_right.len()
        );
        let _ = writeln!(out, "{}", col_names.join(" | "));
        for row in diff.only_right.iter().take(max_examples) {
            let line: Vec<String> = row
                .iter()
                .map(|c| fmt_cell(c, max_cell_chars).replace(['\r', '\n'], " "))
                .collect();
            let _ = writeln!(out, "{}", line.join(" | "));
        }
    }

    if !diff.changed.is_empty() {
        let _ = writeln!(
            out,
            "\n## Changed rows (showing up to {max_examples} of {})",
            diff.changed.len()
        );
        for pair in diff.changed.iter().take(max_examples) {
            let key_str: Vec<String> = pair
                .key
                .iter()
                .map(|c| fmt_cell(c, max_cell_chars))
                .collect();
            let diffs: Vec<String> = pair
                .changed_columns
                .iter()
                .filter_map(|&idx| {
                    let name = col_names.get(idx)?;
                    let lv = pair
                        .left
                        .get(idx)
                        .map(|c| fmt_cell(c, max_cell_chars))
                        .unwrap_or_default();
                    let rv = pair
                        .right
                        .get(idx)
                        .map(|c| fmt_cell(c, max_cell_chars))
                        .unwrap_or_default();
                    Some(format!("{name}: `{lv}` -> `{rv}`"))
                })
                .collect();
            let _ = writeln!(out, "- key=({}): {}", key_str.join(", "), diffs.join("; "));
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, ty: &str, nullable: bool) -> ColumnSnapshot {
        ColumnSnapshot {
            name: name.to_string(),
            data_type: ty.to_string(),
            nullable,
        }
    }

    #[test]
    fn identical_schemas_report_no_changes() {
        let mut left = SchemaSnapshot {
            label: "dev".into(),
            tables: BTreeMap::new(),
        };
        left.tables.insert(
            "users".into(),
            TableSnapshotInfo {
                columns: vec![col("id", "INTEGER", false), col("email", "TEXT", false)],
                primary_key: vec!["id".into()],
                indexes: BTreeMap::from([("idx_email".into(), vec!["email".into()])]),
                foreign_keys: BTreeSet::new(),
            },
        );
        let mut right = left.clone();
        right.label = "staging".into();

        let report = compute_schema_diff(&left, &right);
        assert!(report.is_identical());
        assert_eq!(report.identical_tables, 1);
        assert!(report.format_markdown().contains("identical"));
    }

    #[test]
    fn detects_added_removed_tables_and_column_drift() {
        let mut left = SchemaSnapshot {
            label: "dev".into(),
            tables: BTreeMap::new(),
        };
        left.tables.insert(
            "users".into(),
            TableSnapshotInfo {
                columns: vec![
                    col("id", "INTEGER", false),
                    col("email", "VARCHAR(100)", true),
                    col("legacy", "TEXT", true),
                ],
                primary_key: vec!["id".into()],
                indexes: BTreeMap::from([("idx_email".into(), vec!["email".into()])]),
                foreign_keys: BTreeSet::new(),
            },
        );
        left.tables
            .insert("temp_notes".into(), TableSnapshotInfo::default());

        let mut right = SchemaSnapshot {
            label: "staging".into(),
            tables: BTreeMap::new(),
        };
        right.tables.insert(
            "users".into(),
            TableSnapshotInfo {
                columns: vec![
                    col("id", "INTEGER", false),
                    col("email", "VARCHAR(255)", false),
                    col("created_at", "TIMESTAMP", false),
                ],
                primary_key: vec!["id".into()],
                indexes: BTreeMap::from([(
                    "idx_email".into(),
                    vec!["email".into(), "created_at".into()],
                )]),
                foreign_keys: BTreeSet::from(["fk_org(org_id -> orgs.id)".into()]),
            },
        );
        right
            .tables
            .insert("audit_log".into(), TableSnapshotInfo::default());

        let report = compute_schema_diff(&left, &right);
        assert!(!report.is_identical());
        assert_eq!(report.tables_only_left, vec!["temp_notes"]);
        assert_eq!(report.tables_only_right, vec!["audit_log"]);
        assert_eq!(report.table_changes.len(), 1);
        let tc = &report.table_changes[0];
        assert_eq!(tc.columns_only_left, vec!["legacy TEXT"]);
        assert_eq!(tc.columns_only_right, vec!["created_at TIMESTAMP"]);
        assert_eq!(tc.column_changes.len(), 1);
        assert_eq!(tc.index_changes.len(), 1);
        assert_eq!(tc.fks_only_right.len(), 1);
        let md = report.format_markdown();
        assert!(md.contains("VARCHAR(100)"));
        assert!(md.contains("VARCHAR(255)"));
    }
}

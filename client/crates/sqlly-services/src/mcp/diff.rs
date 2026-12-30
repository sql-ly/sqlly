//! Schema diff and bounded keyed table-data diff formatting for MCP tools.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use sqlly_core::{CellValue, ResultColumn};
use sqlly_intel::metadata::column_properties::ColumnProperties;

use crate::alter::script::tds::is_character_type;
use crate::datacompare::DataDiff;
use crate::mcp::windowing::truncate_cell;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnSnapshot {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    /// What SQL Server's catalog says beyond the type. `None` where nobody
    /// asked, as on every other engine.
    pub server: Option<ColumnProperties>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableSnapshotInfo {
    pub columns: Vec<ColumnSnapshot>,
    pub primary_key: Vec<String>,
    pub indexes: BTreeMap<String, Vec<String>>,
    pub foreign_keys: BTreeSet<String>,
}

impl TableSnapshotInfo {
    /// The column with this name. Only a database that ignores case may mean
    /// one written differently, so that counts where there is no doubt which.
    pub fn column(&self, name: &str) -> Option<&ColumnSnapshot> {
        only_match(&self.columns, name, |column| &column.name)
    }
}

/// The item called `name`, or else the only one that differs in case alone.
pub(crate) fn only_match<T>(
    items: impl IntoIterator<Item = T> + Clone,
    name: &str,
    called: impl Fn(&T) -> &str,
) -> Option<T> {
    let exact = items.clone().into_iter().find(|item| called(item) == name);
    exact.or_else(|| {
        let mut alike = items
            .into_iter()
            .filter(|item| called(item).eq_ignore_ascii_case(name));
        let first = alike.next()?;
        alike.next().is_none().then_some(first)
    })
}

#[derive(Debug, Clone, Default)]
pub struct SchemaSnapshot {
    pub label: String,
    pub tables: BTreeMap<String, TableSnapshotInfo>,
    /// Why masks and SPARSE could not be read, without stored values.
    pub unread: Option<String>,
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
    /// SQL Server: columns whose mask, SPARSE setting or collation differs.
    pub column_notes: Vec<String>,
    /// Columns whose names differ only in case, so that it is not known which
    /// one is which. They are in none of the other lists.
    pub ambiguous_columns: Vec<String>,
    /// The names in `ambiguous_columns`, in lower case.
    pub ambiguous_column_keys: BTreeSet<String>,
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
            && self.column_notes.is_empty()
            && self.ambiguous_columns.is_empty()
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
    /// Tables with a column whose mask or SPARSE setting could not be read on
    /// one side at least, so that no difference is shown for it.
    pub unread_tables: usize,
    /// Why, for each side where the query failed.
    pub unread_reasons: Vec<String>,
    /// Tables that were not compared, as [`TableSchemaDiff::ambiguous_columns`].
    pub ambiguous_tables: Vec<String>,
    /// The names in `ambiguous_tables`, in lower case.
    pub ambiguous_table_keys: BTreeSet<String>,
}

/// What belongs together on two sides of a comparison, by name.
struct Paired<T> {
    both: Vec<(T, T)>,
    only_left: Vec<T>,
    only_right: Vec<T>,
    /// Each entry says which names could mean each other.
    ambiguous: Vec<String>,
    /// These names in lower case.
    ambiguous_keys: BTreeSet<String>,
}

/// Pairs items by name as [`only_match`] does, seen from both sides. The order
/// is that of the names.
///
/// The left is the database that a migration changes. Where it has one name
/// and the right has several, it may not tell case apart: what is created or
/// dropped under the other name could be the one it has.
fn pair_up<T: Copy>(
    left: impl IntoIterator<Item = T>,
    right: impl IntoIterator<Item = T>,
    called: impl Fn(&T) -> &str,
) -> Paired<T> {
    let mut alike: BTreeMap<String, (Vec<T>, Vec<T>)> = BTreeMap::new();
    for item in left {
        let key = called(&item).to_ascii_lowercase();
        alike.entry(key).or_default().0.push(item);
    }
    for item in right {
        let key = called(&item).to_ascii_lowercase();
        alike.entry(key).or_default().1.push(item);
    }
    let mut paired = Paired {
        both: Vec::new(),
        only_left: Vec::new(),
        only_right: Vec::new(),
        ambiguous: Vec::new(),
        ambiguous_keys: BTreeSet::new(),
    };
    for (key, (mut left, mut right)) in alike {
        left.sort_by(|a, b| called(a).cmp(called(b)));
        right.sort_by(|a, b| called(a).cmp(called(b)));
        if let ([l], [r]) = (left.as_slice(), right.as_slice()) {
            paired.both.push((*l, *r));
            continue;
        }
        let names = |items: &[T]| {
            let quoted = items.iter().map(|item| format!("`{}`", called(item)));
            quoted.collect::<Vec<_>>().join(", ")
        };
        let ambiguous =
            |left: &[T], right: &[T]| format!("left {}; right {}", names(left), names(right));
        if left.len() == 1 && right.len() > 1 {
            paired.ambiguous.push(ambiguous(&left, &right));
            paired.ambiguous_keys.insert(key);
            continue;
        }
        left.retain(|l| {
            let same = right.iter().position(|r| called(r) == called(l));
            if let Some(at) = same {
                paired.both.push((*l, right.remove(at)));
            }
            same.is_none()
        });
        if left.is_empty() || right.is_empty() {
            paired.only_left.append(&mut left);
            paired.only_right.append(&mut right);
            continue;
        }
        paired.ambiguous.push(ambiguous(&left, &right));
        paired.ambiguous_keys.insert(key);
    }
    paired
}

/// How the same column differs beyond its type and NULL. A property counts
/// only if both sides are known.
fn column_notes(left: &ColumnSnapshot, right: &ColumnSnapshot) -> Vec<String> {
    let (Some(l), Some(r)) = (&left.server, &right.server) else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for (what, in_left, in_right) in [
        ("masked", l.masked, r.masked),
        ("sparse", l.sparse, r.sparse),
    ] {
        let side = match (in_left, in_right) {
            (Some(true), Some(false)) => "left",
            (Some(false), Some(true)) => "right",
            _ => continue,
        };
        notes.push(format!("`{}` is {what} only in {side}", left.name));
    }
    // Without a mask or SPARSE to know about, nothing was read at all.
    let read = |known: &ColumnProperties| known.masked.is_some() || known.sparse.is_some();
    let key = |known: &ColumnProperties| known.collation.as_deref().map(str::to_ascii_lowercase);
    if read(l)
        && read(r)
        && is_character_type(&left.data_type)
        && is_character_type(&right.data_type)
        && key(l) != key(r)
    {
        let name = |known: &ColumnProperties| {
            let own = known.collation.as_deref();
            own.unwrap_or("the database's default").to_string()
        };
        notes.push(format!(
            "`{}` has another collation: left {}, right {}",
            left.name,
            name(l),
            name(r)
        ));
    }
    notes
}

impl SchemaDiffReport {
    pub fn is_identical(&self) -> bool {
        self.tables_only_left.is_empty()
            && self.tables_only_right.is_empty()
            && self.table_changes.is_empty()
            && self.ambiguous_tables.is_empty()
    }

    fn write_unread(&self, out: &mut String) {
        if self.unread_tables == 0 {
            return;
        }
        let _ = writeln!(
            out,
            "\nCould not read in {} table(s) whether every column is masked or sparse; a difference there is not shown.\n",
            self.unread_tables
        );
        for reason in &self.unread_reasons {
            let _ = writeln!(out, "- {reason}");
        }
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
            self.write_unread(&mut out);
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

        self.write_unread(&mut out);

        if !self.ambiguous_tables.is_empty() {
            let _ = writeln!(
                out,
                "## Tables not compared, because their names differ only in case"
            );
            for names in &self.ambiguous_tables {
                let _ = writeln!(out, "- {names}");
            }
            out.push('\n');
        }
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
                for note in &tc.column_notes {
                    let _ = writeln!(out, "- Column {note}");
                }
                for names in &tc.ambiguous_columns {
                    let _ = writeln!(
                        out,
                        "- Columns not compared, because their names differ only in case: {names}"
                    );
                }
            }
        }
        out
    }
}

pub fn compute_schema_diff(left: &SchemaSnapshot, right: &SchemaSnapshot) -> SchemaDiffReport {
    let tables = pair_up(&left.tables, &right.tables, |(name, _)| name.as_str());
    let names = |only: &[(&String, &TableSnapshotInfo)]| -> Vec<String> {
        only.iter().map(|(name, _)| (*name).clone()).collect()
    };
    let tables_only_left = names(&tables.only_left);
    let tables_only_right = names(&tables.only_right);
    let mut table_changes = Vec::new();
    let mut identical_tables = 0usize;
    let mut unread_tables = 0usize;

    for ((orig_left, lt), (_, rt)) in tables.both {
        let columns = pair_up(&lt.columns, &rt.columns, |c| c.name.as_str());
        let named = |only: &[&ColumnSnapshot]| -> Vec<String> {
            let specs = only.iter().map(|c| format!("{} {}", c.name, c.data_type));
            specs.collect()
        };
        let columns_only_left = named(&columns.only_left);
        let columns_only_right = named(&columns.only_right);

        let mut column_changes = Vec::new();
        let mut notes = Vec::new();
        let mut unread = false;
        for (lc, rc) in columns.both {
            notes.extend(column_notes(lc, rc));
            unread |= [&lc.server, &rc.server]
                .into_iter()
                .flatten()
                .any(|known| known.masked.is_none() || known.sparse.is_none());
            if !lc.data_type.eq_ignore_ascii_case(&rc.data_type) || lc.nullable != rc.nullable {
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
            table: orig_left.clone(),
            columns_only_left,
            columns_only_right,
            column_changes,
            primary_key_changed,
            indexes_only_left,
            indexes_only_right,
            index_changes,
            fks_only_left,
            fks_only_right,
            column_notes: notes,
            ambiguous_columns: columns.ambiguous,
            ambiguous_column_keys: columns.ambiguous_keys,
        };
        unread_tables += usize::from(unread);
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
        unread_tables,
        unread_reasons: [left, right]
            .into_iter()
            .filter_map(|side| {
                let reason = side.unread.as_ref()?;
                Some(format!(
                    "Reading masks and SPARSE failed for {}: {reason}",
                    side.label
                ))
            })
            .collect(),
        ambiguous_tables: tables.ambiguous,
        ambiguous_table_keys: tables.ambiguous_keys,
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
            server: None,
        }
    }

    #[test]
    fn columns_that_differ_in_case_only_are_kept_apart() {
        let side = |columns: &[(&str, &str)]| {
            let columns = columns.iter().map(|(name, ty)| col(name, ty, true));
            let info = TableSnapshotInfo {
                columns: columns.collect(),
                ..TableSnapshotInfo::default()
            };
            SchemaSnapshot {
                tables: BTreeMap::from([("dbo.people".into(), info)]),
                ..SchemaSnapshot::default()
            }
        };
        let changes = |left: &[(&str, &str)], right: &[(&str, &str)]| {
            let report = compute_schema_diff(&side(left), &side(right));
            report.table_changes.into_iter().next()
        };
        let both = [("Phone", "int"), ("phone", "bigint")];
        assert_eq!(changes(&both, &both), None);
        assert_eq!(changes(&both, &[both[1], both[0]]), None);

        let found = changes(&both, &[("Phone", "int"), ("phone", "text")]).unwrap();
        assert_eq!(found.column_changes.len(), 1);
        assert_eq!(found.column_changes[0].column, "phone");
        assert_eq!(found.column_changes[0].left_type, "bigint");

        // The other one is no partner of a column that has its own.
        let found = changes(&both, &[("phone", "bigint")]).unwrap();
        assert_eq!(found.columns_only_left, vec!["Phone int"]);
        assert!(found.column_changes.is_empty());

        // Written differently, but there is only one it can be.
        let found = changes(&[("Phone", "int")], &[("PHONE", "bigint")]).unwrap();
        assert_eq!(found.column_changes[0].column, "Phone");

        // It could be either: none of them is changed.
        let found = changes(&both, &[("PHONE", "text")]).unwrap();
        assert!(found.column_changes.is_empty());
        assert!(found.columns_only_left.is_empty());
        assert!(found.columns_only_right.is_empty());
        let names = "left `Phone`, `phone`; right `PHONE`";
        assert_eq!(found.ambiguous_columns, vec![names]);
    }

    #[test]
    fn tables_that_differ_in_case_only_are_kept_apart() {
        let compare = |left: &[(&str, &str)], right: &[(&str, &str)]| {
            let side = |tables: &[(&str, &str)]| SchemaSnapshot {
                tables: tables
                    .iter()
                    .map(|(name, ty)| {
                        let info = TableSnapshotInfo {
                            columns: vec![col("id", ty, false)],
                            ..TableSnapshotInfo::default()
                        };
                        (name.to_string(), info)
                    })
                    .collect(),
                ..SchemaSnapshot::default()
            };
            compute_schema_diff(&side(left), &side(right))
        };
        let both = [("dbo.People", "int"), ("dbo.people", "bigint")];
        let report = compare(&both, &both);
        assert!(report.is_identical());
        assert_eq!(report.identical_tables, 2);

        let report = compare(&both, &[("dbo.People", "int"), ("dbo.people", "text")]);
        assert_eq!(report.table_changes.len(), 1);
        assert_eq!(report.table_changes[0].table, "dbo.people");

        let report = compare(&both, &[("dbo.people", "bigint")]);
        assert_eq!(report.tables_only_left, vec!["dbo.People"]);

        let report = compare(&[("dbo.People", "int")], &[("DBO.PEOPLE", "text")]);
        assert_eq!(report.table_changes[0].table, "dbo.People");

        let report = compare(&both, &[("dbo.PEOPLE", "int")]);
        assert!(report.tables_only_left.is_empty() && report.tables_only_right.is_empty());
        assert!(report.table_changes.is_empty() && !report.is_identical());
        let names = "left `dbo.People`, `dbo.people`; right `dbo.PEOPLE`";
        assert_eq!(report.ambiguous_tables, vec![names]);
        assert!(report.format_markdown().contains(names));
    }

    #[test]
    fn a_mask_sparse_and_a_collation_are_differences() {
        let compare = |left: Option<ColumnProperties>, right: Option<ColumnProperties>| {
            let side = |label: &str, server| {
                let mut phone = col("phone", "varchar(20)", true);
                phone.server = server;
                let info = TableSnapshotInfo {
                    columns: vec![phone],
                    ..TableSnapshotInfo::default()
                };
                SchemaSnapshot {
                    label: label.into(),
                    tables: BTreeMap::from([("dbo.people".into(), info)]),
                    unread: Some("denied".into()),
                }
            };
            compute_schema_diff(&side("dev", left), &side("prod", right))
        };
        let known = |masked, sparse, collation: Option<&str>| {
            Some(ColumnProperties {
                masked: Some(masked),
                sparse: Some(sparse),
                collation: collation.map(Into::into),
                ..ColumnProperties::default()
            })
        };
        let plain = || known(false, false, None);
        for (left, right, note) in [
            (
                known(true, false, None),
                plain(),
                "`phone` is masked only in left",
            ),
            (
                plain(),
                known(false, true, None),
                "`phone` is sparse only in right",
            ),
            (
                known(false, false, Some("Latin1_General_BIN2")),
                plain(),
                "`phone` has another collation: left Latin1_General_BIN2, right the database's default",
            ),
        ] {
            let report = compare(left, right);
            assert!(!report.is_identical());
            assert_eq!(report.table_changes[0].column_notes, vec![note]);
            assert!(report.format_markdown().contains(note));
        }

        let same = known(true, false, Some("Latin1_General_BIN2"));
        let report = compare(same, known(true, false, Some("latin1_general_bin2")));
        assert!(report.is_identical());
        assert_eq!(report.unread_tables, 0);

        // Not read is said once, and is no difference of its own.
        let report = compare(Some(ColumnProperties::default()), plain());
        assert!(report.is_identical());
        assert_eq!(report.unread_tables, 1);
        let told = report.format_markdown();
        assert!(told.contains("Could not read in 1 table(s)"), "{told}");
        assert!(told.contains("SPARSE failed for prod: denied"), "{told}");
        // Other engines have none of it.
        assert_eq!(compare(None, None).unread_tables, 0);
    }

    #[test]
    fn identical_schemas_report_no_changes() {
        let mut left = SchemaSnapshot {
            label: "dev".into(),
            tables: BTreeMap::new(),
            unread: None,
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
            unread: None,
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
            unread: None,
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

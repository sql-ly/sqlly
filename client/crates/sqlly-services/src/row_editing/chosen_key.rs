//! User-picked row keys for tables without a primary key.
//!
//! A table with no primary key cannot be edited, deleted from, or scripted
//! as `UPDATE` safely on its own. Instead of refusing, the open flow reports
//! a [`RowKeyChoice`] (the table's projected columns plus the columns of its
//! first unique index, if any) so the app can ask the user which columns
//! identify a row. The app sends the answer back on later requests as
//! [`ChosenRowKey`]s; [`resolve_row_key`] decides which key a session uses.
//!
//! A user key is only a claim. Every open re-fetches the row by that key and
//! refuses when it matches more than one row, and every write still runs
//! inside a transaction that rolls back unless exactly one row was affected.

use super::types::{RowEditColumn, RowEditOpenOutcome, TableTarget};
use sqlly_core::DisplayMessage;

/// Columns the user picked to identify rows of one table that has no
/// primary key.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChosenRowKey {
    pub target: TableTarget,
    /// Column names in the order the user's key lists them.
    pub columns: Vec<String>,
}

/// One column offered in the key picker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RowKeyChoiceColumn {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
}

/// What the app needs to ask the user for a row key.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RowKeyChoice {
    pub target: TableTarget,
    /// The table's columns that appear in the result, in catalog order.
    /// Only these can identify a grid row.
    pub columns: Vec<RowKeyChoiceColumn>,
    /// Columns of the table's first unique index or constraint, when every
    /// one of them is in the result. Pre-ticked when nothing was chosen yet.
    #[serde(default)]
    pub suggested: Vec<String>,
    /// The key the user chose before, when it was rejected (no longer
    /// valid, or not unique). Empty on a first ask.
    #[serde(default)]
    pub previous: Vec<String>,
}

impl RowKeyChoice {
    /// The columns the picker should tick when it opens: the previous
    /// choice where it still names offered columns, else the suggestion.
    pub fn preselected(&self) -> Vec<String> {
        let offered = |name: &String| self.columns.iter().any(|c| &c.name == name);
        let previous: Vec<String> = self
            .previous
            .iter()
            .filter(|n| offered(n))
            .cloned()
            .collect();
        if !previous.is_empty() {
            return previous;
        }
        self.suggested
            .iter()
            .filter(|n| offered(n))
            .cloned()
            .collect()
    }
}

/// Which columns identify a row of the opened table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyResolution {
    /// The table's own primary key.
    Primary(Vec<String>),
    /// No primary key; the user's choice for this table, all of whose
    /// columns still exist.
    Chosen(Vec<String>),
    /// No primary key and no usable choice: ask the user. `previous` holds a
    /// stale choice (a column was dropped or renamed), empty when none.
    NeedsChoice { previous: Vec<String> },
}

/// Picks the key for `target`: its primary key when it has one, otherwise
/// the user's choice for exactly this table, otherwise a request to ask.
/// A user choice never overrides a real primary key.
pub fn resolve_row_key(
    target: &TableTarget,
    primary_key: &[String],
    table_columns: &[RowEditColumn],
    chosen: &[ChosenRowKey],
) -> KeyResolution {
    if !primary_key.is_empty() {
        return KeyResolution::Primary(primary_key.to_vec());
    }
    let Some(choice) = chosen.iter().find(|c| &c.target == target) else {
        return KeyResolution::NeedsChoice {
            previous: Vec::new(),
        };
    };
    let all_exist = !choice.columns.is_empty()
        && choice
            .columns
            .iter()
            .all(|name| table_columns.iter().any(|c| &c.name == name));
    let mut seen = std::collections::HashSet::new();
    let distinct = choice.columns.iter().all(|name| seen.insert(name));
    if all_exist && distinct {
        KeyResolution::Chosen(choice.columns.clone())
    } else {
        KeyResolution::NeedsChoice {
            previous: choice.columns.clone(),
        }
    }
}

/// Builds the picker payload from loaded table metadata. `columns` must
/// already carry `result_ordinal`s, since only projected columns are offered.
pub fn key_choice_for(
    target: &TableTarget,
    columns: &[RowEditColumn],
    unique_key: &[String],
    previous: Vec<String>,
) -> RowKeyChoice {
    let offered: Vec<RowKeyChoiceColumn> = columns
        .iter()
        .filter(|c| c.result_ordinal.is_some())
        .map(|c| RowKeyChoiceColumn {
            name: c.name.clone(),
            data_type: c.data_type.clone(),
            nullable: c.nullable,
        })
        .collect();
    let suggested = if !unique_key.is_empty()
        && unique_key
            .iter()
            .all(|name| offered.iter().any(|c| &c.name == name))
    {
        unique_key.to_vec()
    } else {
        Vec::new()
    };
    RowKeyChoice {
        target: target.clone(),
        columns: offered,
        suggested,
        previous,
    }
}

/// Takes the first index from `(index name, column name)` rows ordered by
/// index then key position. An index with any `None` column (an expression
/// index) is skipped, since a plain `WHERE col = value` cannot use it.
pub fn first_unique_index(rows: &[(String, Option<String>)]) -> Vec<String> {
    let mut current: Option<&str> = None;
    let mut columns: Vec<String> = Vec::new();
    let mut usable = true;
    for (index, column) in rows {
        if current != Some(index.as_str()) {
            if current.is_some() && usable && !columns.is_empty() {
                return columns;
            }
            current = Some(index.as_str());
            columns.clear();
            usable = true;
        }
        match column {
            Some(name) => columns.push(name.clone()),
            None => usable = false,
        }
    }
    if usable { columns } else { Vec::new() }
}

/// A "not editable" outcome that also asks the app for a row key.
pub(crate) fn needs_key(message: DisplayMessage, choice: RowKeyChoice) -> RowEditOpenOutcome {
    match RowEditOpenOutcome::not_editable(message) {
        RowEditOpenOutcome::NotEditable {
            reason, message, ..
        } => RowEditOpenOutcome::NotEditable {
            reason,
            message,
            key_choice: Some(Box::new(choice)),
        },
        other => other,
    }
}

/// The open flow's key step: the key columns to address the row by and
/// whether the user picked them, or the outcome to return when the user has
/// to pick (no primary key and no usable choice for this table).
/// `columns` must already carry `result_ordinal`s.
pub(crate) fn resolve_or_ask(
    target: &TableTarget,
    quoted_table: &str,
    primary_key: &[String],
    unique_key: &[String],
    columns: &[RowEditColumn],
    chosen: &[ChosenRowKey],
) -> Result<(Vec<String>, bool), RowEditOpenOutcome> {
    match resolve_row_key(target, primary_key, columns, chosen) {
        KeyResolution::Primary(key) => Ok((key, false)),
        KeyResolution::Chosen(key) => Ok((key, true)),
        KeyResolution::NeedsChoice { previous } => {
            let message = if previous.is_empty() {
                super::not_editable::no_primary_key(quoted_table)
            } else {
                super::not_editable::chosen_key_stale(quoted_table)
            };
            Err(needs_key(
                message,
                key_choice_for(target, columns, unique_key, previous),
            ))
        }
    }
}

/// The outcome when the row fetch by key matched `count` rows (more than
/// one). A user-picked key gets the picker again with that warning; a real
/// primary key keeps the plain "metadata is inconsistent" refusal.
pub(crate) fn many_rows_outcome(
    count: usize,
    user_key: bool,
    target: &TableTarget,
    key_columns: &[String],
    unique_key: &[String],
    columns: &[RowEditColumn],
) -> RowEditOpenOutcome {
    if user_key {
        needs_key(
            not_unique_message(count, key_columns),
            key_choice_for(target, columns, unique_key, key_columns.to_vec()),
        )
    } else {
        RowEditOpenOutcome::not_editable(super::not_editable::key_matched_many_rows(count))
    }
}

/// The message shown when a user-picked key matched several rows.
pub(crate) fn not_unique_message(count: usize, columns: &[String]) -> DisplayMessage {
    super::not_editable::chosen_key_not_unique(count, &columns.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(table: &str) -> TableTarget {
        TableTarget {
            schema: "dbo".into(),
            table: table.into(),
        }
    }

    fn column(name: &str, ordinal: Option<usize>) -> RowEditColumn {
        RowEditColumn {
            name: name.into(),
            data_type: "int".into(),
            char_max_length: None,
            precision: None,
            scale: None,
            nullable: false,
            is_primary_key: false,
            is_identity: false,
            is_computed: false,
            is_rowversion: false,
            default_definition: None,
            result_ordinal: ordinal,
            enum_values: Vec::new(),
        }
    }

    fn chosen(table: &str, columns: &[&str]) -> ChosenRowKey {
        ChosenRowKey {
            target: target(table),
            columns: columns.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn primary_key_wins_over_a_user_choice() {
        let columns = vec![column("id", Some(0)), column("code", Some(1))];
        let resolution = resolve_row_key(
            &target("t"),
            &["id".into()],
            &columns,
            &[chosen("t", &["code"])],
        );
        assert_eq!(resolution, KeyResolution::Primary(vec!["id".into()]));
    }

    #[test]
    fn no_primary_key_and_no_choice_asks_the_user() {
        let columns = vec![column("a", Some(0))];
        let resolution = resolve_row_key(&target("t"), &[], &columns, &[chosen("other", &["a"])]);
        assert_eq!(
            resolution,
            KeyResolution::NeedsChoice {
                previous: Vec::new()
            }
        );
    }

    #[test]
    fn no_primary_key_uses_the_choice_for_that_exact_table() {
        let columns = vec![column("a", Some(0)), column("b", Some(1))];
        let resolution = resolve_row_key(
            &target("t"),
            &[],
            &columns,
            &[chosen("other", &["a"]), chosen("t", &["b", "a"])],
        );
        assert_eq!(
            resolution,
            KeyResolution::Chosen(vec!["b".into(), "a".into()])
        );
    }

    #[test]
    fn a_choice_naming_a_dropped_column_asks_again_with_the_old_choice() {
        let columns = vec![column("a", Some(0))];
        let resolution =
            resolve_row_key(&target("t"), &[], &columns, &[chosen("t", &["a", "gone"])]);
        assert_eq!(
            resolution,
            KeyResolution::NeedsChoice {
                previous: vec!["a".into(), "gone".into()]
            }
        );
    }

    #[test]
    fn empty_or_duplicated_choices_are_rejected() {
        let columns = vec![column("a", Some(0))];
        assert!(matches!(
            resolve_row_key(&target("t"), &[], &columns, &[chosen("t", &[])]),
            KeyResolution::NeedsChoice { .. }
        ));
        assert!(matches!(
            resolve_row_key(&target("t"), &[], &columns, &[chosen("t", &["a", "a"])]),
            KeyResolution::NeedsChoice { .. }
        ));
    }

    #[test]
    fn choice_offers_only_projected_columns_and_suggests_a_projected_unique_index() {
        let columns = vec![
            column("a", Some(1)),
            column("b", None),
            column("c", Some(0)),
        ];
        let choice = key_choice_for(&target("t"), &columns, &["c".into()], Vec::new());
        let names: Vec<&str> = choice.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["a", "c"]);
        assert_eq!(choice.suggested, vec!["c".to_string()]);
        assert_eq!(choice.preselected(), vec!["c".to_string()]);

        // A unique index on a column the result does not show cannot key it.
        let hidden = key_choice_for(
            &target("t"),
            &columns,
            &["a".into(), "b".into()],
            Vec::new(),
        );
        assert!(hidden.suggested.is_empty());
        assert!(hidden.preselected().is_empty());
    }

    #[test]
    fn preselection_prefers_the_previous_choice_over_the_suggestion() {
        let columns = vec![column("a", Some(0)), column("c", Some(1))];
        let choice = key_choice_for(
            &target("t"),
            &columns,
            &["c".into()],
            vec!["a".into(), "gone".into()],
        );
        assert_eq!(choice.preselected(), vec!["a".to_string()]);
    }

    #[test]
    fn first_unique_index_takes_the_first_plain_index() {
        let rows = vec![
            ("ix_expr".to_string(), None),
            ("ix_expr".to_string(), Some("a".to_string())),
            ("ux_pair".to_string(), Some("b".to_string())),
            ("ux_pair".to_string(), Some("c".to_string())),
            ("ux_late".to_string(), Some("d".to_string())),
        ];
        assert_eq!(
            first_unique_index(&rows),
            vec!["b".to_string(), "c".to_string()]
        );
        assert!(first_unique_index(&[]).is_empty());
        assert!(first_unique_index(&[("only".into(), None)]).is_empty());
    }

    #[test]
    fn needs_key_keeps_the_reason_and_carries_the_choice() {
        let choice = key_choice_for(&target("t"), &[column("a", Some(0))], &[], Vec::new());
        let outcome = needs_key(
            super::super::not_editable::no_primary_key("[dbo].[t]"),
            choice.clone(),
        );
        let RowEditOpenOutcome::NotEditable {
            reason,
            message,
            key_choice,
        } = outcome
        else {
            panic!("expected NotEditable");
        };
        assert!(reason.contains("no primary key"));
        assert_eq!(
            message.map(|m| m.key),
            Some("services.row_editing.not_editable.no_primary_key".to_string())
        );
        assert_eq!(key_choice.as_deref(), Some(&choice));
    }

    #[test]
    fn older_peers_decode_a_report_with_a_key_choice_and_without_one() {
        let choice = key_choice_for(&target("t"), &[column("a", Some(0))], &[], Vec::new());
        let outcome = needs_key(
            super::super::not_editable::no_primary_key("[dbo].[t]"),
            choice,
        );
        let json = serde_json::to_string(&outcome).unwrap();
        assert!(json.contains("key_choice"));
        // A report from an older peer has no key_choice field at all.
        let old = r#"{"NotEditable":{"reason":"x"}}"#;
        let RowEditOpenOutcome::NotEditable { key_choice, .. } =
            serde_json::from_str::<RowEditOpenOutcome>(old).unwrap()
        else {
            panic!("expected NotEditable");
        };
        assert!(key_choice.is_none());
    }
}

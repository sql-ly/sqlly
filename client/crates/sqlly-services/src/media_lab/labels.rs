//! Label correction for the media review queue: the update predicate built
//! from selected item ids, the `MutationIntent` that carries it through the
//! sqlly-lance preview/approve/commit flow, and the old/new label pairs read
//! back from the preview's before/after samples. Nothing here writes; the
//! caller previews the intent and commits only an approved preview.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sqlly_lance::RecordBatch;
use sqlly_lance::mutation::MutationIntent;

use super::{MAX_GALLERY_LIMIT, MediaLabError, extract_scalar_text};

/// Most ids one correction may touch: one gallery page.
pub const MAX_LABEL_CORRECTION_IDS: usize = MAX_GALLERY_LIMIT;

/// How an id value is written in the predicate. Integer ids are emitted as
/// numbers only after they parse as one; everything else is a string literal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdLiteralKind {
    Text,
    Integer,
}

/// A backtick-quoted column name for Lance and DataFusion filter SQL; an
/// embedded backtick is doubled.
pub fn quote_lance_identifier(name: &str) -> String {
    crate::lance_util::lance_quote_ident(name)
}

/// A single-quoted SQL string literal; an embedded quote is doubled.
pub fn quote_lance_string(value: &str) -> String {
    crate::lance_util::sql_quote_literal(value)
}

/// The selected ids, de-duplicated in first-seen order.
pub fn unique_ids(ids: &[String]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    ids.iter()
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect()
}

fn id_literal(id: &str, kind: IdLiteralKind) -> Result<String, MediaLabError> {
    if id.contains('\0') {
        return Err(MediaLabError::InvalidInput(
            "an id contains a NUL character".into(),
        ));
    }
    match kind {
        IdLiteralKind::Text => Ok(quote_lance_string(id)),
        IdLiteralKind::Integer => {
            let trimmed = id.trim();
            if trimmed.parse::<i64>().is_ok() || trimmed.parse::<u64>().is_ok() {
                Ok(trimmed.to_owned())
            } else {
                Err(MediaLabError::InvalidInput(format!(
                    "id `{id}` is not an integer"
                )))
            }
        }
    }
}

/// `` `id` IN ('a', 'b') `` for the selected ids. Every id goes through
/// literal escaping (or integer parsing); no id text reaches the SQL raw.
pub fn id_in_predicate(
    id_column: &str,
    kind: IdLiteralKind,
    ids: &[String],
) -> Result<String, MediaLabError> {
    if id_column.trim().is_empty() {
        return Err(MediaLabError::InvalidInput(
            "an id column is required".into(),
        ));
    }
    let ids = unique_ids(ids);
    if ids.is_empty() {
        return Err(MediaLabError::InvalidInput(
            "select at least one item".into(),
        ));
    }
    if ids.len() > MAX_LABEL_CORRECTION_IDS {
        return Err(MediaLabError::InvalidInput(format!(
            "select at most {MAX_LABEL_CORRECTION_IDS} items"
        )));
    }
    let literals = ids
        .iter()
        .map(|id| id_literal(id, kind))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(format!(
        "{} IN ({})",
        quote_lance_identifier(id_column),
        literals.join(", ")
    ))
}

/// One reviewed label correction: set `label_column` to `new_label` on the
/// rows whose `id_column` is one of `ids`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelCorrectionRequest {
    pub table: String,
    pub id_column: String,
    pub id_kind: IdLiteralKind,
    pub label_column: String,
    pub new_label: String,
    pub ids: Vec<String>,
}

/// The update intent for a correction. `expected_count` is the number of
/// distinct selected ids, so a preview over non-unique ids is rejected by the
/// row-count check instead of silently touching more rows.
pub fn label_update_intent(
    request: &LabelCorrectionRequest,
) -> Result<MutationIntent, MediaLabError> {
    if request.table.trim().is_empty() {
        return Err(MediaLabError::InvalidInput("a table is required".into()));
    }
    if request.label_column.trim().is_empty() {
        return Err(MediaLabError::InvalidInput(
            "a label column is required".into(),
        ));
    }
    if request.label_column == request.id_column {
        return Err(MediaLabError::InvalidInput(
            "the label column cannot be the id column".into(),
        ));
    }
    if request.new_label.trim().is_empty() {
        return Err(MediaLabError::InvalidInput(
            "a new label is required".into(),
        ));
    }
    if request.new_label.contains('\0') {
        return Err(MediaLabError::InvalidInput(
            "the new label contains a NUL character".into(),
        ));
    }
    let predicate = id_in_predicate(&request.id_column, request.id_kind, &request.ids)?;
    let expected = unique_ids(&request.ids).len() as u64;
    let assignments = BTreeMap::from([(
        request.label_column.clone(),
        quote_lance_string(&request.new_label),
    )]);
    Ok(MutationIntent::update(
        request.table.clone(),
        predicate,
        assignments,
        expected,
    ))
}

/// One record's label before and after the previewed update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelChange {
    pub id: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl LabelChange {
    pub fn changes(&self) -> bool {
        self.before != self.after
    }
}

/// Pairs the preview's before and after sample rows. The update preview keeps
/// row order, so rows pair by position; a pair whose ids disagree is left out
/// rather than shown against the wrong record.
pub fn label_changes(
    before: &[RecordBatch],
    after: &[RecordBatch],
    id_column: &str,
    label_column: &str,
) -> Vec<LabelChange> {
    let rows = |batches: &[RecordBatch]| -> Vec<(Option<String>, Option<String>)> {
        batches
            .iter()
            .flat_map(|batch| {
                (0..batch.num_rows()).map(move |row| {
                    (
                        extract_scalar_text(batch, id_column, row),
                        extract_scalar_text(batch, label_column, row),
                    )
                })
            })
            .collect()
    };
    rows(before)
        .into_iter()
        .zip(rows(after))
        .filter_map(|((before_id, before), (after_id, after))| {
            let id = before_id?;
            (after_id.as_deref() == Some(id.as_str())).then_some(LabelChange { id, before, after })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_array::{Int64Array, StringArray};
    use sqlly_lance::DataType;

    use super::*;

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn identifiers_and_literals_are_escaped() {
        assert_eq!(quote_lance_identifier("item_id"), "`item_id`");
        assert_eq!(quote_lance_identifier("we`ird"), "`we``ird`");
        assert_eq!(quote_lance_string("it's"), "'it''s'");
        assert_eq!(quote_lance_string("a''b"), "'a''''b'");
    }

    #[test]
    fn predicate_quotes_every_id_and_drops_duplicates() {
        let predicate = id_in_predicate(
            "item id",
            IdLiteralKind::Text,
            &ids(&["m1", "o'brien", "m1", "x') OR (1=1"]),
        )
        .unwrap();
        assert_eq!(predicate, "`item id` IN ('m1', 'o''brien', 'x'') OR (1=1')");
    }

    #[test]
    fn integer_ids_must_parse() {
        assert_eq!(
            id_in_predicate("id", IdLiteralKind::Integer, &ids(&["3", " 7 ", "-2"])).unwrap(),
            "`id` IN (3, 7, -2)"
        );
        assert!(id_in_predicate("id", IdLiteralKind::Integer, &ids(&["3 OR 1=1"])).is_err());
        assert!(id_in_predicate("id", IdLiteralKind::Text, &[]).is_err());
        assert!(id_in_predicate("id", IdLiteralKind::Text, &ids(&["a\0"])).is_err());
        let too_many: Vec<String> = (0..=MAX_LABEL_CORRECTION_IDS)
            .map(|index| index.to_string())
            .collect();
        assert!(id_in_predicate("id", IdLiteralKind::Integer, &too_many).is_err());
    }

    #[test]
    fn intent_sets_one_label_column_with_the_distinct_id_count() {
        let request = LabelCorrectionRequest {
            table: "media".into(),
            id_column: "item_id".into(),
            id_kind: IdLiteralKind::Text,
            label_column: "label".into(),
            new_label: "boot's".into(),
            ids: ids(&["m3", "m4", "m3"]),
        };
        let MutationIntent::Update {
            table,
            predicate,
            assignments,
            expected_count,
        } = label_update_intent(&request).unwrap()
        else {
            panic!("expected an update intent");
        };
        assert_eq!(table, "media");
        assert_eq!(predicate, "`item_id` IN ('m3', 'm4')");
        assert_eq!(
            assignments,
            BTreeMap::from([("label".to_owned(), "'boot''s'".to_owned())])
        );
        assert_eq!(expected_count, 2);

        for broken in [
            LabelCorrectionRequest {
                new_label: "  ".into(),
                ..request.clone()
            },
            LabelCorrectionRequest {
                label_column: "item_id".into(),
                ..request.clone()
            },
            LabelCorrectionRequest {
                label_column: String::new(),
                ..request.clone()
            },
            LabelCorrectionRequest {
                ids: Vec::new(),
                ..request.clone()
            },
        ] {
            assert!(label_update_intent(&broken).is_err());
        }
    }

    #[test]
    fn changes_pair_rows_by_position_and_id() {
        let schema = Arc::new(arrow_schema_for());
        let batch = |ids: Vec<&str>, labels: Vec<Option<&str>>, numbers: Vec<i64>| {
            RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(StringArray::from(ids)),
                    Arc::new(StringArray::from(labels)),
                    Arc::new(Int64Array::from(numbers)),
                ],
            )
            .unwrap()
        };
        let before = vec![batch(
            vec!["m3", "m4"],
            vec![Some("shoe"), None],
            vec![1, 2],
        )];
        let after = vec![batch(
            vec!["m3", "zz"],
            vec![Some("boot"), Some("boot")],
            vec![1, 2],
        )];
        let changes = label_changes(&before, &after, "id", "label");
        assert_eq!(
            changes,
            vec![LabelChange {
                id: "m3".into(),
                before: Some("shoe".into()),
                after: Some("boot".into()),
            }]
        );
        assert!(changes[0].changes());
        assert!(label_changes(&before, &[], "id", "label").is_empty());
    }

    fn arrow_schema_for() -> sqlly_lance::Schema {
        sqlly_lance::Schema::new(vec![
            sqlly_lance::Field::new("id", DataType::Utf8, false),
            sqlly_lance::Field::new("label", DataType::Utf8, true),
            sqlly_lance::Field::new("n", DataType::Int64, false),
        ])
    }
}

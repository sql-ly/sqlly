//! Pure form logic for schema evolution, keyed merges and the rename check:
//! the schema editor's line syntax, merge policy choices and the typed
//! table-name confirmation. Rendering and the backend calls live in
//! `evolution.rs`.

use std::collections::BTreeSet;
use std::sync::Arc;

use sqlly_lance::DataType;
use sqlly_lance::mutation::{
    ColumnChange, DuplicateKeyPolicy, MAX_MERGE_KEY_COLUMNS, MAX_SCHEMA_CHANGES, MergeMatched,
    MergeNotMatched, MergeOptions, NewColumn, NullKeyPolicy,
};

use super::super::management_backend::ManagementError;
use super::super::management_model::MutationFormError;

/// The merge form: key columns plus four explicit policy choices. The
/// default is a strict upsert that rejects repeated and null source keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeDraft {
    /// Comma-separated key column names.
    pub key_columns: String,
    pub update_matched: bool,
    pub insert_unmatched: bool,
    /// Keep the first source row for a repeated key instead of rejecting.
    pub keep_first_duplicate: bool,
    /// Treat source rows with a null key as unmatched instead of rejecting.
    pub null_keys_unmatched: bool,
}

impl Default for MergeDraft {
    fn default() -> Self {
        Self {
            key_columns: String::new(),
            update_matched: true,
            insert_unmatched: true,
            keep_first_duplicate: false,
            null_keys_unmatched: false,
        }
    }
}

impl MergeDraft {
    pub fn options(&self) -> Result<MergeOptions, MutationFormError> {
        let mut seen = BTreeSet::new();
        let mut key_columns = Vec::new();
        for key in split_names(&self.key_columns) {
            if !seen.insert(key.clone()) {
                return Err(MutationFormError::MergeKeyDuplicate { column: key });
            }
            key_columns.push(key);
        }
        if key_columns.is_empty() {
            return Err(MutationFormError::MergeKeyRequired);
        }
        if key_columns.len() > MAX_MERGE_KEY_COLUMNS {
            return Err(MutationFormError::MergeTooManyKeys);
        }
        if !self.update_matched && !self.insert_unmatched {
            return Err(MutationFormError::MergeChangesNothing);
        }
        Ok(MergeOptions {
            key_columns,
            when_matched: if self.update_matched {
                MergeMatched::UpdateAll
            } else {
                MergeMatched::DoNothing
            },
            when_not_matched: if self.insert_unmatched {
                MergeNotMatched::InsertAll
            } else {
                MergeNotMatched::DoNothing
            },
            duplicate_keys: if self.keep_first_duplicate {
                DuplicateKeyPolicy::KeepFirst
            } else {
                DuplicateKeyPolicy::Reject
            },
            null_keys: if self.null_keys_unmatched {
                NullKeyPolicy::TreatAsUnmatched
            } else {
                NullKeyPolicy::Reject
            },
        })
    }
}

fn split_names(input: &str) -> impl Iterator<Item = String> + '_ {
    input
        .split([',', '\n'])
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// The Arrow types the schema editor accepts, by case-insensitive name.
/// `vector(N)` is a fixed-size list of N float32 values.
pub fn parse_data_type(name: &str) -> Option<DataType> {
    let name = name.trim().to_ascii_lowercase();
    if let Some(dimensions) = name
        .strip_prefix("vector(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let dimensions = dimensions.trim().parse::<i32>().ok()?;
        if !(1..=65_536).contains(&dimensions) {
            return None;
        }
        let item = Arc::new(sqlly_lance::Field::new("item", DataType::Float32, true));
        return Some(DataType::FixedSizeList(item, dimensions));
    }
    Some(match name.as_str() {
        "bool" | "boolean" => DataType::Boolean,
        "int8" => DataType::Int8,
        "int16" => DataType::Int16,
        "int32" => DataType::Int32,
        "int64" => DataType::Int64,
        "uint8" => DataType::UInt8,
        "uint16" => DataType::UInt16,
        "uint32" => DataType::UInt32,
        "uint64" => DataType::UInt64,
        "float16" => DataType::Float16,
        "float32" => DataType::Float32,
        "float64" | "double" => DataType::Float64,
        "utf8" | "string" | "text" => DataType::Utf8,
        "large_utf8" | "large_string" => DataType::LargeUtf8,
        "binary" => DataType::Binary,
        "large_binary" => DataType::LargeBinary,
        "date32" | "date" => DataType::Date32,
        _ => return None,
    })
}

fn valid_column_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['.', '\0', ',']) && !name.chars().any(char::is_whitespace)
}

fn lines(input: &str) -> impl Iterator<Item = (usize, &str)> {
    input
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim()))
        .filter(|(_, line)| !line.is_empty())
}

/// One new column per line: `name: type` fills existing rows with nulls,
/// `name = expression` computes the value for every row. Both kinds cannot
/// be mixed because the engine commits them as separate versions.
pub fn parse_new_columns(input: &str) -> Result<Vec<NewColumn>, MutationFormError> {
    let mut columns = Vec::new();
    let mut names = BTreeSet::new();
    for (line, text) in lines(input) {
        let colon = text.find(':');
        let equals = text.find('=');
        let column = match (colon, equals) {
            (Some(colon), equals) if equals.is_none_or(|equals| colon < equals) => {
                let (name, type_name) = (text[..colon].trim(), text[colon + 1..].trim());
                if !valid_column_name(name) {
                    return Err(MutationFormError::ColumnNameRequired { line });
                }
                let data_type =
                    parse_data_type(type_name).ok_or_else(|| MutationFormError::UnknownType {
                        line,
                        type_name: type_name.to_owned(),
                    })?;
                NewColumn::nulls(name, data_type)
            }
            (_, Some(equals)) => {
                let (name, expression) = (text[..equals].trim(), text[equals + 1..].trim());
                if !valid_column_name(name) {
                    return Err(MutationFormError::ColumnNameRequired { line });
                }
                if expression.is_empty() || expression.contains('\0') {
                    return Err(MutationFormError::ExpressionRequired { line });
                }
                NewColumn::expression(name, expression)
            }
            _ => return Err(MutationFormError::ColumnDefinitionInvalid { line }),
        };
        if !names.insert(column.name.clone()) {
            return Err(MutationFormError::DuplicateColumn {
                column: column.name,
            });
        }
        columns.push(column);
    }
    let computed = columns
        .iter()
        .filter(|column| {
            matches!(
                column.value,
                sqlly_lance::mutation::NewColumnValue::SqlExpression { .. }
            )
        })
        .count();
    if computed != 0 && computed != columns.len() {
        return Err(MutationFormError::MixedNewColumnKinds);
    }
    bounded(columns)
}

/// Column names separated by commas or new lines.
pub fn parse_drop_columns(input: &str) -> Result<Vec<String>, MutationFormError> {
    let mut seen = BTreeSet::new();
    let mut columns = Vec::new();
    for (line, text) in lines(input) {
        for name in split_names(text) {
            if !valid_column_name(&name) {
                return Err(MutationFormError::ColumnNameRequired { line });
            }
            if !seen.insert(name.clone()) {
                return Err(MutationFormError::DuplicateColumn { column: name });
            }
            columns.push(name);
        }
    }
    bounded(columns)
}

/// One column per line followed by any of `rename <new name>`,
/// `cast <type>`, `nullable` or `required`, for example
/// `price cast float64 nullable`.
pub fn parse_column_changes(input: &str) -> Result<Vec<ColumnChange>, MutationFormError> {
    let mut seen = BTreeSet::new();
    let mut changes = Vec::new();
    for (line, text) in lines(input) {
        let mut words = text.split_whitespace();
        let column = words.next().unwrap_or_default();
        if !valid_column_name(column) {
            return Err(MutationFormError::ColumnNameRequired { line });
        }
        let mut change = ColumnChange {
            column: column.to_owned(),
            ..ColumnChange::default()
        };
        while let Some(word) = words.next() {
            let syntax = || MutationFormError::AlterSyntax {
                line,
                word: word.to_owned(),
            };
            match word.to_ascii_lowercase().as_str() {
                "rename" if change.rename.is_none() => {
                    let new_name = words.next().ok_or_else(syntax)?;
                    if !valid_column_name(new_name) {
                        return Err(MutationFormError::ColumnNameRequired { line });
                    }
                    change.rename = Some(new_name.to_owned());
                }
                "cast" if change.cast_to.is_none() => {
                    let type_name = words.next().ok_or_else(syntax)?;
                    change.cast_to = Some(parse_data_type(type_name).ok_or_else(|| {
                        MutationFormError::UnknownType {
                            line,
                            type_name: type_name.to_owned(),
                        }
                    })?);
                }
                "nullable" if change.nullable.is_none() => change.nullable = Some(true),
                "required" if change.nullable.is_none() => change.nullable = Some(false),
                _ => return Err(syntax()),
            }
        }
        if change.rename.is_none() && change.cast_to.is_none() && change.nullable.is_none() {
            return Err(MutationFormError::AlterChangeRequired { line });
        }
        if !seen.insert(change.column.clone()) {
            return Err(MutationFormError::DuplicateColumn {
                column: change.column,
            });
        }
        changes.push(change);
    }
    bounded(changes)
}

fn bounded<T>(items: Vec<T>) -> Result<Vec<T>, MutationFormError> {
    if items.is_empty() {
        return Err(MutationFormError::SchemaChangesRequired);
    }
    if items.len() > MAX_SCHEMA_CHANGES {
        return Err(MutationFormError::TooManySchemaChanges);
    }
    Ok(items)
}

/// The typed table name a destructive commit needs. Exact match only, so a
/// near miss never confirms the wrong table.
pub fn check_table_name(typed: &str, table: &str) -> Result<(), MutationFormError> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Err(MutationFormError::TableNameConfirmationRequired);
    }
    if typed != table {
        return Err(MutationFormError::TableNameConfirmationMismatch);
    }
    Ok(())
}

/// The new name a rename check is run for.
pub fn rename_target(new_name: &str, table: &str) -> Result<String, MutationFormError> {
    let new_name = new_name.trim();
    if new_name.is_empty() || new_name == table || new_name.contains(['/', '\\', '\0']) {
        return Err(MutationFormError::NewTableNameRequired);
    }
    Ok(new_name.to_owned())
}

/// What the engine said about renaming the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameCheck {
    /// The engine rejected the rename; `reason` is its own explanation.
    Unsupported { reason: String },
    /// The engine accepted a preview. This form still does not commit
    /// renames, so it says the action is not available here.
    NotOfferedHere,
    /// The check itself failed for another reason (permission, I/O).
    Failed(ManagementError),
}

impl RenameCheck {
    /// `None` for a cancelled check, which leaves nothing to show.
    pub fn from_result<T>(result: Result<T, ManagementError>) -> Option<Self> {
        match result {
            Ok(_) => Some(Self::NotOfferedHere),
            Err(ManagementError::Cancelled) => None,
            Err(ManagementError::Unsupported(reason)) => Some(Self::Unsupported { reason }),
            Err(error) => Some(Self::Failed(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlly_lance::mutation::NewColumnValue;

    use super::*;

    #[test]
    fn merge_defaults_to_a_strict_upsert() {
        let draft = MergeDraft {
            key_columns: "id".into(),
            ..MergeDraft::default()
        };
        assert_eq!(
            draft.options().unwrap(),
            MergeOptions::upsert(vec!["id".into()])
        );
    }

    #[test]
    fn merge_policies_follow_each_choice() {
        let draft = MergeDraft {
            key_columns: "tenant, id".into(),
            update_matched: false,
            insert_unmatched: true,
            keep_first_duplicate: true,
            null_keys_unmatched: true,
        };
        let options = draft.options().unwrap();
        assert_eq!(options.key_columns, vec!["tenant", "id"]);
        assert_eq!(options.when_matched, MergeMatched::DoNothing);
        assert_eq!(options.when_not_matched, MergeNotMatched::InsertAll);
        assert_eq!(options.duplicate_keys, DuplicateKeyPolicy::KeepFirst);
        assert_eq!(options.null_keys, NullKeyPolicy::TreatAsUnmatched);
    }

    #[test]
    fn merge_rejects_missing_repeated_keys_and_no_op() {
        assert_eq!(
            MergeDraft::default().options(),
            Err(MutationFormError::MergeKeyRequired)
        );
        let repeated = MergeDraft {
            key_columns: "id, id".into(),
            ..MergeDraft::default()
        };
        assert_eq!(
            repeated.options(),
            Err(MutationFormError::MergeKeyDuplicate {
                column: "id".into()
            })
        );
        let nothing = MergeDraft {
            key_columns: "id".into(),
            update_matched: false,
            insert_unmatched: false,
            ..MergeDraft::default()
        };
        assert_eq!(
            nothing.options(),
            Err(MutationFormError::MergeChangesNothing)
        );
        let many = MergeDraft {
            key_columns: (0..=MAX_MERGE_KEY_COLUMNS)
                .map(|index| format!("k{index}"))
                .collect::<Vec<_>>()
                .join(","),
            ..MergeDraft::default()
        };
        assert_eq!(many.options(), Err(MutationFormError::MergeTooManyKeys));
    }

    #[test]
    fn data_types_parse_by_name_and_vector_width() {
        assert_eq!(parse_data_type("Float64"), Some(DataType::Float64));
        assert_eq!(parse_data_type("string"), Some(DataType::Utf8));
        assert!(matches!(
            parse_data_type("vector(384)"),
            Some(DataType::FixedSizeList(_, 384))
        ));
        assert_eq!(parse_data_type("vector(0)"), None);
        assert_eq!(parse_data_type("decimal"), None);
    }

    #[test]
    fn new_columns_are_nulls_or_expressions_but_never_both() {
        let columns = parse_new_columns("score: float32\n\nlabel: utf8").unwrap();
        assert_eq!(columns.len(), 2);
        assert_eq!(
            columns[0].value,
            NewColumnValue::AllNulls {
                data_type: DataType::Float32
            }
        );
        let computed = parse_new_columns("doubled = price * 2\nslug = lower(title)").unwrap();
        assert!(matches!(
            &computed[1].value,
            NewColumnValue::SqlExpression { expression } if expression == "lower(title)"
        ));
        // An expression may contain a colon after the `=`.
        assert!(parse_new_columns("n = a::int").is_ok());
        assert_eq!(
            parse_new_columns("score: float32\ndoubled = price * 2"),
            Err(MutationFormError::MixedNewColumnKinds)
        );
        assert_eq!(
            parse_new_columns("score: money"),
            Err(MutationFormError::UnknownType {
                line: 1,
                type_name: "money".into()
            })
        );
        assert_eq!(
            parse_new_columns("score float32"),
            Err(MutationFormError::ColumnDefinitionInvalid { line: 1 })
        );
        assert_eq!(
            parse_new_columns("a: int32\na: int64"),
            Err(MutationFormError::DuplicateColumn { column: "a".into() })
        );
        assert_eq!(
            parse_new_columns(" \n"),
            Err(MutationFormError::SchemaChangesRequired)
        );
        assert_eq!(
            parse_new_columns("x ="),
            Err(MutationFormError::ExpressionRequired { line: 1 })
        );
    }

    #[test]
    fn dropped_columns_split_on_commas_and_lines() {
        assert_eq!(
            parse_drop_columns("a, b\nc").unwrap(),
            vec!["a".to_owned(), "b".into(), "c".into()]
        );
        assert_eq!(
            parse_drop_columns("a, a"),
            Err(MutationFormError::DuplicateColumn { column: "a".into() })
        );
        assert_eq!(
            parse_drop_columns("nested.field"),
            Err(MutationFormError::ColumnNameRequired { line: 1 })
        );
        assert_eq!(
            parse_drop_columns(""),
            Err(MutationFormError::SchemaChangesRequired)
        );
    }

    #[test]
    fn column_changes_read_rename_cast_and_nullability() {
        let changes =
            parse_column_changes("price cast float64 nullable\ntitle rename headline").unwrap();
        assert_eq!(changes[0].column, "price");
        assert_eq!(changes[0].cast_to, Some(DataType::Float64));
        assert_eq!(changes[0].nullable, Some(true));
        assert_eq!(changes[1], ColumnChange::rename("title", "headline"));
        assert_eq!(
            parse_column_changes("price"),
            Err(MutationFormError::AlterChangeRequired { line: 1 })
        );
        assert_eq!(
            parse_column_changes("price shrink"),
            Err(MutationFormError::AlterSyntax {
                line: 1,
                word: "shrink".into()
            })
        );
        assert_eq!(
            parse_column_changes("price rename"),
            Err(MutationFormError::AlterSyntax {
                line: 1,
                word: "rename".into()
            })
        );
        assert_eq!(
            parse_column_changes("price nullable required"),
            Err(MutationFormError::AlterSyntax {
                line: 1,
                word: "required".into()
            })
        );
        assert_eq!(
            parse_column_changes("a required\na nullable"),
            Err(MutationFormError::DuplicateColumn { column: "a".into() })
        );
    }

    #[test]
    fn table_name_confirmation_needs_the_exact_name() {
        assert_eq!(
            check_table_name("", "items"),
            Err(MutationFormError::TableNameConfirmationRequired)
        );
        assert_eq!(
            check_table_name("Items", "items"),
            Err(MutationFormError::TableNameConfirmationMismatch)
        );
        assert_eq!(check_table_name(" items ", "items"), Ok(()));
    }

    #[test]
    fn rename_needs_a_different_plain_name() {
        assert_eq!(rename_target("archive", "items"), Ok("archive".into()));
        assert_eq!(
            rename_target("items", "items"),
            Err(MutationFormError::NewTableNameRequired)
        );
        assert_eq!(
            rename_target("../x", "items"),
            Err(MutationFormError::NewTableNameRequired)
        );
    }

    #[test]
    fn rename_check_never_reports_success() {
        assert_eq!(
            RenameCheck::from_result::<()>(Err(ManagementError::Unsupported("no".into()))),
            Some(RenameCheck::Unsupported {
                reason: "no".into()
            })
        );
        assert_eq!(
            RenameCheck::from_result(Ok(())),
            Some(RenameCheck::NotOfferedHere)
        );
        assert_eq!(
            RenameCheck::from_result::<()>(Err(ManagementError::Cancelled)),
            None
        );
        assert!(matches!(
            RenameCheck::from_result::<()>(Err(ManagementError::failed("io"))),
            Some(RenameCheck::Failed(_))
        ));
    }
}

//! Keyed row-editing failures. Each error carries a catalog key and its
//! arguments (plus the English sentence for logs and the CLI), so the GPUI
//! renders it in the user's language through `localization::message`.

use sqlly_core::{ConnectionProfile, DisplayMessage, StudioError};

fn message(key: &'static str, english: String) -> DisplayMessage {
    DisplayMessage::new(key, english)
}

/// Saving the changes ended with `error`, which does not tell whether they
/// were saved.
pub fn save_unsure(error: &StudioError) -> StudioError {
    let detail = error.to_string();
    StudioError::QueryExecutionMessage(
        message(
            SAVE_UNSURE,
            format!("Saving ended with an error, so it is not known whether the changes were saved. Check the data before you save them again. {detail}"),
        )
        .with_arg("detail", detail),
    )
}

const SAVE_UNSURE: &str = "services.row_editing.errors.save_unsure";
const UPDATE_NOT_REFETCHED: &str = "services.row_editing.errors.update_not_refetched";
const COMMIT_NOT_CONFIRMED: &str = "services.query.errors.commit_not_confirmed";

/// Whether the changes may be saved although saving them failed with `error`.
/// Saving them once more could then add new rows twice.
#[must_use]
pub fn may_be_saved(error: &StudioError) -> bool {
    let unsure = [
        SAVE_UNSURE,
        COMMIT_NOT_CONFIRMED,
        "services.query.errors.commit_unknown",
        // It is saved: only its new key, or a trigger, hides the row.
        UPDATE_NOT_REFETCHED,
    ];
    error
        .message()
        .key()
        .is_some_and(|key| unsure.contains(&key))
}

/// The connection policy refuses data changes (SELECT-only or auto-rollback).
pub(crate) fn policy_blocked(profile: &ConnectionProfile) -> Option<StudioError> {
    if profile.block_all_but_select {
        return Some(StudioError::PermissionDeniedMessage(DisplayMessage::new(
            "services.row_editing.errors.select_only_blocked",
            "Permission denied: this connection allows SELECT statements only",
        )));
    }
    if profile.require_approved_changes {
        return Some(StudioError::PermissionDeniedMessage(DisplayMessage::new(
            "services.row_editing.errors.approved_changes_blocked",
            "Permission denied: this connection only accepts data changes through an approved change request",
        )));
    }
    if profile.auto_wrap_rollback {
        return Some(StudioError::PermissionDeniedMessage(DisplayMessage::new(
            "services.row_editing.errors.auto_rollback_blocked",
            "Permission denied: this connection automatically rolls back data changes; row edits would not persist",
        )));
    }
    None
}

pub(crate) fn value_count_mismatch() -> StudioError {
    StudioError::InvalidInputMessage(DisplayMessage::new(
        "services.row_editing.errors.value_count_mismatch",
        "The row's value count does not match its column count",
    ))
}

pub(crate) fn no_key_columns_for_update() -> StudioError {
    StudioError::InvalidInputMessage(DisplayMessage::new(
        "services.row_editing.errors.update_without_key",
        "The update has no key columns to identify the row",
    ))
}

pub(crate) fn no_key_columns_for_delete() -> StudioError {
    StudioError::InvalidInputMessage(DisplayMessage::new(
        "services.row_editing.errors.delete_without_key",
        "The delete has no key columns to identify the row",
    ))
}

pub(crate) fn no_key_columns_for_fk_search() -> StudioError {
    StudioError::InvalidInputMessage(DisplayMessage::new(
        "services.row_editing.errors.fk_search_without_key",
        "Searching the referenced table needs at least one key column",
    ))
}

pub(crate) fn fetched_row_missing_column(column: &str) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.fetched_row_missing_column",
            format!("Query execution error: the fetched row is missing column {column}"),
        )
        .with_arg("column_name", column),
    )
}

pub(crate) fn key_matched_rows(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.key_matched_many_rows",
            format!("Query execution error: the key matched {count} rows; refusing to continue"),
        )
        .with_arg("count", count.to_string()),
    )
}

pub(crate) fn update_not_refetched() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        UPDATE_NOT_REFETCHED,
        "Query execution error: the update succeeded but the row could not be read back",
    ))
}

pub(crate) fn update_affected_rows(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.update_rolled_back",
            format!(
                "Query execution error: the update would have changed {count} rows, so it was rolled back (the key metadata is inconsistent)"
            ),
        )
        .with_arg("count", count.to_string()),
    )
}

pub(crate) fn delete_affected_rows(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.delete_rolled_back",
            format!(
                "Query execution error: the delete would have removed {count} rows, so it was rolled back (the key metadata is inconsistent)"
            ),
        )
        .with_arg("count", count.to_string()),
    )
}

const UPDATE_ROLLED_BACK_KEY: &str = "services.row_editing.errors.update_rolled_back";
const DELETE_ROLLED_BACK_KEY: &str = "services.row_editing.errors.delete_rolled_back";
const UPDATE_ROLLED_BACK_TEXT: (&str, &str) = (
    "the update would have changed ",
    " rows, so it was rolled back (the key metadata is inconsistent)",
);
const DELETE_ROLLED_BACK_TEXT: (&str, &str) = (
    "the delete would have removed ",
    " rows, so it was rolled back (the key metadata is inconsistent)",
);

/// [`update_affected_rows`] for a row addressed by key columns the user
/// picked: the cause is their choice, not the table's metadata.
pub(crate) fn update_affected_rows_chosen_key(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.update_rolled_back_chosen_key",
            format!(
                "Query execution error: the update would have changed {count} rows, so it was rolled back (the key columns you picked matched more than one row; pick columns that identify a single row)"
            ),
        )
        .with_arg("count", count.to_string()),
    )
}

/// [`delete_affected_rows`] for a row addressed by key columns the user
/// picked.
pub(crate) fn delete_affected_rows_chosen_key(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.delete_rolled_back_chosen_key",
            format!(
                "Query execution error: the delete would have removed {count} rows, so it was rolled back (the key columns you picked matched more than one row; pick columns that identify a single row)"
            ),
        )
        .with_arg("count", count.to_string()),
    )
}

/// Rewords a write's "would have touched several rows" refusal for a row
/// addressed by user-picked key columns. Writes carry only key values, so
/// the caller (which knows how the key was chosen) applies this. Matches the
/// keyed error from an in-process service and the English text a remote
/// engine sends back; any other error is returned unchanged.
pub fn for_chosen_key(error: StudioError) -> StudioError {
    let shown = error.message();
    let count_arg = || {
        shown
            .arguments()
            .find(|(name, _)| *name == "count")
            .map(|(_, value)| value.to_string())
    };
    match shown.key() {
        Some(UPDATE_ROLLED_BACK_KEY) => {
            if let Some(count) = count_arg() {
                return update_affected_rows_chosen_key(count);
            }
        }
        Some(DELETE_ROLLED_BACK_KEY) => {
            if let Some(count) = count_arg() {
                return delete_affected_rows_chosen_key(count);
            }
        }
        _ => {}
    }
    let text = error.to_string();
    if let Some(count) = count_between(&text, UPDATE_ROLLED_BACK_TEXT) {
        return update_affected_rows_chosen_key(count);
    }
    if let Some(count) = count_between(&text, DELETE_ROLLED_BACK_TEXT) {
        return delete_affected_rows_chosen_key(count);
    }
    error
}

/// The row count between `prefix` and `suffix` in `text`, when it is a
/// plain number.
fn count_between<'t>(text: &'t str, (prefix, suffix): (&str, &str)) -> Option<&'t str> {
    let start = text.find(prefix)? + prefix.len();
    let rest = &text[start..];
    let count = &rest[..rest.find(suffix)?];
    (!count.is_empty() && count.bytes().all(|b| b.is_ascii_digit())).then_some(count)
}

/// An INSERT … RETURNING / OUTPUT that did not hand back exactly one row.
pub(crate) fn insert_returned_rows(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.insert_returned_rows",
            format!("Query execution error: the insert returned {count} rows; expected exactly 1"),
        )
        .with_arg("count", count.to_string()),
    )
}

/// An INSERT that ran without an error and added no row, or one that cannot
/// be found again.
pub(crate) fn insert_not_saved() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.row_editing.errors.insert_not_saved",
        "The row was not saved: a trigger of the table changed its key or did not add it, or the table skips rows whose key it already has",
    ))
}

/// A table whose trigger may run in place of the INSERT, and nothing that
/// tells whether it added the row.
pub(crate) fn insert_replaced() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.row_editing.errors.insert_replaced",
        "The row was not saved: a trigger may run in place of the insert, and without a value for every key column SQLLY cannot check that the row was added. Enter the key, or insert the row with a query",
    ))
}

/// An INSERT whose affected-row count was not exactly one.
pub(crate) fn insert_affected_rows(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.insert_affected_rows",
            format!("Query execution error: the insert affected {count} rows; expected exactly 1"),
        )
        .with_arg("count", count.to_string()),
    )
}

pub(crate) fn oracle_insert_without_rowid() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.row_editing.errors.oracle_insert_without_rowid",
        "Query execution error: the insert succeeded but Oracle returned no ROWID for the new row",
    ))
}

pub(crate) fn metadata_result_sets(count: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.metadata_result_sets",
            format!(
                "Query execution error: the table metadata query returned {count} result sets; expected 6"
            ),
        )
        .with_arg("count", count.to_string()),
    )
}

pub(crate) fn unsupported_engine(profile: &ConnectionProfile) -> StudioError {
    let engine = profile.database_type.display_name();
    let kind = format!("{:?}", profile.database_type.connection_kind());
    StudioError::CapabilityNotSupportedMessage(
        message(
            "services.row_editing.errors.unsupported_engine",
            format!("Row editing is not supported for {engine} ({kind} connections)"),
        )
        .with_arg("engine_name", engine)
        .with_arg("connection_kind", kind),
    )
}

/// libSQL: COMMIT or ROLLBACK with no transaction open. `statement` is the
/// SQL keyword and stays untranslated.
pub(crate) fn libsql_no_transaction(statement: &str) -> StudioError {
    StudioError::QueryExecutionMessage(
        message(
            "services.row_editing.errors.libsql_no_transaction",
            format!(
                "Query execution error: {statement} was requested but no libSQL transaction is open"
            ),
        )
        .with_arg("statement", statement),
    )
}

pub(crate) fn libsql_transaction_already_open() -> StudioError {
    StudioError::QueryExecutionMessage(DisplayMessage::new(
        "services.row_editing.errors.libsql_transaction_open",
        "Query execution error: a libSQL transaction is already open",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key_and_count(error: &StudioError) -> (Option<&'static str>, Option<String>) {
        let shown = error.message();
        let count = shown
            .arguments()
            .find(|(name, _)| *name == "count")
            .map(|(_, value)| value.to_string());
        (shown.key(), count)
    }

    #[test]
    fn a_primary_key_rollback_keeps_the_metadata_wording() {
        let update = update_affected_rows(3);
        assert_eq!(
            key_and_count(&update),
            (Some(UPDATE_ROLLED_BACK_KEY), Some("3".into()))
        );
        assert!(
            update
                .to_string()
                .ends_with("(the key metadata is inconsistent)"),
            "{update}"
        );
        let delete = delete_affected_rows(2);
        assert_eq!(
            key_and_count(&delete),
            (Some(DELETE_ROLLED_BACK_KEY), Some("2".into()))
        );
        assert!(
            delete
                .to_string()
                .ends_with("(the key metadata is inconsistent)"),
            "{delete}"
        );
    }

    #[test]
    fn a_chosen_key_rollback_blames_the_picked_columns() {
        for (error, key, verb) in [
            (
                for_chosen_key(update_affected_rows(3)),
                "services.row_editing.errors.update_rolled_back_chosen_key",
                "the update would have changed 3 rows",
            ),
            (
                for_chosen_key(delete_affected_rows(3)),
                "services.row_editing.errors.delete_rolled_back_chosen_key",
                "the delete would have removed 3 rows",
            ),
        ] {
            assert_eq!(key_and_count(&error), (Some(key), Some("3".into())));
            let text = error.to_string();
            assert!(text.contains(verb), "{text}");
            assert!(
                text.contains("the key columns you picked matched more than one row"),
                "{text}"
            );
            assert!(!text.contains("metadata"), "{text}");
        }
    }

    #[test]
    fn a_remote_engines_english_rollback_is_reworded_too() {
        // A bridge sends the error back as text inside a plain query error.
        let remote = StudioError::QueryExecution(format!(
            "row_edit update_row: {}",
            update_affected_rows(12)
        ));
        assert_eq!(
            key_and_count(&for_chosen_key(remote)),
            (
                Some("services.row_editing.errors.update_rolled_back_chosen_key"),
                Some("12".into())
            )
        );
        let remote = StudioError::QueryExecution(format!(
            "row_edit delete_row: {}",
            delete_affected_rows(4)
        ));
        assert_eq!(
            key_and_count(&for_chosen_key(remote)),
            (
                Some("services.row_editing.errors.delete_rolled_back_chosen_key"),
                Some("4".into())
            )
        );
    }

    #[test]
    fn other_errors_pass_through_unchanged() {
        let error = for_chosen_key(insert_affected_rows(2));
        assert_eq!(
            key_and_count(&error).0,
            Some("services.row_editing.errors.insert_affected_rows")
        );
        let error = for_chosen_key(StudioError::QueryExecution(
            "the update would have changed many rows, so it was rolled back (the key metadata is inconsistent)"
                .into(),
        ));
        assert_eq!(
            key_and_count(&error).0,
            Some("services.errors.query_execution")
        );
    }

    #[test]
    fn unsupported_engine_displays_the_capability_prefix_once() {
        let mut profile = ConnectionProfile::sql_login(
            "redis",
            "localhost",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = sqlly_core::DatabaseType::Redis;
        let text = unsupported_engine(&profile).to_string();
        assert_eq!(
            text.matches("Server capability not supported: ").count(),
            1,
            "{text}"
        );
        assert!(
            text.starts_with("Server capability not supported: Row editing is not supported for "),
            "{text}"
        );
    }
}

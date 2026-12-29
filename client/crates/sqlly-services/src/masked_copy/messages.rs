//! Every sentence this module shows, by translation key. The English text is
//! the fallback and must equal `en.json`; a test compares the two.

use sqlly_core::{DisplayMessage, StudioError};

use super::schema::TableId;

pub(super) const PREFIX: &str = "services.masked_copy.";

const TEXTS: &[(&str, &str)] = &[
    (
        "services.masked_copy.problems.unknown_table",
        "{table_name}: this table is in the plan but not in the source database.",
    ),
    (
        "services.masked_copy.problems.unplanned_table",
        "{table_name}: this table is not in the plan. Choose whether to copy it.",
    ),
    (
        "services.masked_copy.problems.unknown_column",
        "{table_name}.{column_name}: this column is in the plan but not in the source database.",
    ),
    (
        "services.masked_copy.problems.unplanned_column",
        "{table_name}.{column_name}: this column is not in the plan. Decide how to mask it, or keep it.",
    ),
    (
        "services.masked_copy.problems.undecided_column",
        "{table_name}.{column_name}: no decision yet. Choose a mask, or keep it.",
    ),
    (
        "services.masked_copy.problems.looks_sensitive",
        "{table_name}.{column_name} looks like personal data and is copied unmasked.",
    ),
    (
        "services.masked_copy.problems.mask_type",
        "{table_name}.{column_name}: this mask does not work on the type {type_name}.",
    ),
    (
        "services.masked_copy.problems.mask_length",
        "{table_name}.{column_name}: the masked value would not fit the column.",
    ),
    (
        "services.masked_copy.problems.mask_unique",
        "{table_name}.{column_name}: this mask would repeat values, and the column has to be unique.",
    ),
    (
        "services.masked_copy.problems.mask_value",
        "{table_name}.{column_name}: the fixed value or value list is missing or does not suit the type {type_name}.",
    ),
    (
        "services.masked_copy.problems.mask_not_null",
        "{table_name}.{column_name} cannot be NULL.",
    ),
    (
        "services.masked_copy.problems.mask_check",
        "{table_name}.{column_name} has a check constraint. The database will refuse masked values that break it.",
    ),
    (
        "services.masked_copy.problems.follow_nothing",
        "{table_name}.{column_name} is set to follow its parent, but no relationship uses it.",
    ),
    (
        "services.masked_copy.problems.follow_differs",
        "{table_name}.{column_name} refers to {parent_name}, so it has to follow the parent's mask.",
    ),
    (
        "services.masked_copy.problems.shift_by_missing",
        "{table_name}.{column_name}: the date shift refers to the column {link_name}, which is not in this table.",
    ),
    (
        "services.masked_copy.problems.condition_invalid",
        "{table_name}: the condition must be a single expression without comments, semicolons or statements.",
    ),
    (
        "services.masked_copy.problems.start_only",
        "{table_name}: a row limit, a percentage and an order only work on a starting table.",
    ),
    (
        "services.masked_copy.problems.percent_range",
        "{table_name}: the percentage must be above 0 and at most 100.",
    ),
    (
        "services.masked_copy.problems.no_start",
        "Choose at least one starting table, or a table to copy whole.",
    ),
    (
        "services.masked_copy.problems.relationship_unknown",
        "The plan mentions a relationship that does not exist: {relationship_name}.",
    ),
    (
        "services.masked_copy.problems.relationship_needed",
        "{relationship_name}: the parent rows are not copied and the column cannot be NULL, so this relationship cannot be left out.",
    ),
    (
        "services.masked_copy.problems.unreadable",
        "{table_name}.{column_name}: values of the type {type_name} cannot be copied. Leave the table out.",
    ),
    (
        "services.masked_copy.problems.engine_mismatch",
        "The plan was made for {plan_engine}, and the source is {source_engine}.",
    ),
    (
        "services.masked_copy.problems.version",
        "This plan was written by a newer version of SQLly.",
    ),
    (
        "services.masked_copy.problems.secret_differs",
        "The secret is not the one this plan was used with before. Masked values will not match earlier copies.",
    ),
    (
        "services.masked_copy.problems.no_row_key",
        "{table_name} has no primary or unique key. Its rows are held in memory while copying.",
    ),
    (
        "services.masked_copy.errors.unsupported_engine",
        "Masked Copy works with SQL Server, Azure SQL, PostgreSQL, MySQL, MariaDB and SQLite, not with {engine_name}.",
    ),
    (
        "services.masked_copy.errors.different_engines",
        "The source and the target must be the same kind of database. Use Data Transfer to move data between engines.",
    ),
    (
        "services.masked_copy.errors.same_unknown",
        "SQLly could not confirm that the target is a different database from the source, so it will not delete rows there. Nothing was changed.",
    ),
    (
        "services.masked_copy.errors.script_is_source",
        "This file is the source database. Choose another file for the script.",
    ),
    (
        "services.masked_copy.errors.no_count",
        "The server did not answer a row count, so SQLly stopped.",
    ),
    (
        "services.masked_copy.errors.stopped_structure",
        "The copy was stopped. The tables SQLly created are still in the target, empty and without their triggers. Remove them before you run it again.",
    ),
    (
        "services.masked_copy.warnings.undone_structure",
        "The tables SQLly created are still in the target, empty and without their triggers. Remove them before you run it again.",
    ),
    (
        "services.masked_copy.warnings.rows_gone",
        "{table_name}: {count} chosen rows were deleted from the source before they could be copied.",
    ),
    (
        "services.masked_copy.warnings.looks_personal",
        "{table_name}.{column_name}: {count} values look like an email address, a phone number or similar, and were copied unmasked.",
    ),
    (
        "services.masked_copy.warnings.not_redacted",
        "{table_name}.{column_name}: in {count} values, text around what SQLly recognises was copied as it is. That can include names.",
    ),
    (
        "services.masked_copy.suggestions.binary",
        "Files, photos and other binary data can hold anything. Please decide.",
    ),
    (
        "services.masked_copy.suggestions.large_numbers",
        "Long numbers can be phone or account numbers. Please decide.",
    ),
    (
        "services.masked_copy.errors.same_database",
        "The source and the target are the same database. Nothing was changed.",
    ),
    (
        "services.masked_copy.errors.production_target",
        "{profile_name} is tagged as production. Masked Copy does not write to connections with that tag.",
    ),
    (
        "services.masked_copy.errors.approved_target",
        "{profile_name} only takes changes through an approved request, so it cannot be the target.",
    ),
    (
        "services.masked_copy.errors.read_only_target",
        "{profile_name} only allows reading, so it cannot be the target.",
    ),
    (
        "services.masked_copy.errors.rollback_target",
        "{profile_name} rolls back everything that runs on it, so it cannot be the target.",
    ),
    (
        "services.masked_copy.errors.relay_connection",
        "{profile_name} goes through a relay. Masked Copy needs a direct connection.",
    ),
    (
        "services.masked_copy.errors.plan_blocked",
        "Problems to fix before the plan can run: {count}",
    ),
    (
        "services.masked_copy.errors.plan_unreadable",
        "The plan file could not be read: {detail}",
    ),
    (
        "services.masked_copy.errors.plan_unwritable",
        "The plan file could not be saved: {detail}",
    ),
    (
        "services.masked_copy.errors.secret_short",
        "The secret must have at least {min_length} characters.",
    ),
    (
        "services.masked_copy.errors.too_many_rows",
        "The selection passed the limit of {limit} rows while reading {table_name}. Narrow the starting rows, turn off a relationship, or raise the limit.",
    ),
    (
        "services.masked_copy.errors.orphan_rows",
        "{relationship_name}: {count} source rows refer to parents that do not exist, and the column cannot be NULL. Leave those rows out with a condition.",
    ),
    (
        "services.masked_copy.errors.collision",
        "{table_name}.{column_name}: two different values got the same mask. Use Keep the format for this column.",
    ),
    (
        "services.masked_copy.errors.target_missing_table",
        "The target has no table {table_name}. Create the tables first, or let SQLly create them.",
    ),
    (
        "services.masked_copy.errors.target_missing_column",
        "The target table {table_name} has no column {column_name}.",
    ),
    (
        "services.masked_copy.errors.target_required_column",
        "The target table {table_name} needs a value for {column_name}, which the source does not have.",
    ),
    (
        "services.masked_copy.errors.target_has_rows",
        "The target already has rows in {table_names}. Nothing was changed.",
    ),
    (
        "services.masked_copy.errors.target_has_tables",
        "The target database already has tables, so SQLly will not create the structure there.",
    ),
    (
        "services.masked_copy.errors.target_referenced",
        "{table_name} in the target has rows that refer to tables being replaced. Nothing was changed.",
    ),
    (
        "services.masked_copy.errors.target_triggers",
        "The target table {table_name} has triggers, and this kind of database cannot pause them. Drop them first, or let SQLly create the structure in an empty database.",
    ),
    (
        "services.masked_copy.errors.no_transactions",
        "The MySQL table {table_name} uses a storage engine without transactions, so a failed copy could not be undone. Convert it to InnoDB first.",
    ),
    (
        "services.masked_copy.errors.table_failed",
        "{table_name}: {detail}",
    ),
    (
        "services.masked_copy.errors.rolled_back",
        "The copy failed and the target rows were rolled back. {detail}",
    ),
    (
        "services.masked_copy.errors.rolled_back_structure",
        "The copy failed and the target rows were rolled back. The tables SQLly created are still there, empty and without their triggers. Remove them before you run it again. {detail}",
    ),
    (
        "services.masked_copy.errors.commit_unknown",
        "The connection failed while committing, so the copy may or may not be complete. Check the target before using it. {detail}",
    ),
    (
        "services.masked_copy.errors.structure_failed",
        "The structure could not be created. The target may hold some empty tables. {detail}",
    ),
    (
        "services.masked_copy.errors.mode_refused",
        "The target does not accept the sql_mode it was made under ({sql_mode}). {detail}",
    ),
    (
        "services.masked_copy.errors.orphans_after",
        "{relationship_name}: {count} copied rows have no parent. The copy was rolled back.",
    ),
    (
        "services.masked_copy.errors.file_exists",
        "The file {file_name} already exists.",
    ),
    (
        "services.masked_copy.errors.file_failed",
        "The script could not be written: {detail}",
    ),
    (
        "services.masked_copy.warnings.no_snapshot",
        "Snapshot isolation is off in the source database, so rows changed during the copy may not fit together.",
    ),
    (
        "services.masked_copy.warnings.orphans_nulled",
        "{relationship_name}: {count} references to rows that are not in the copy were set to NULL.",
    ),
    (
        "services.masked_copy.warnings.orphans_kept",
        "{relationship_name}: {count} rows refer to parents that do not exist in the source.",
    ),
    (
        "services.masked_copy.warnings.object_skipped",
        "{object_name} was not created in the target: {detail}",
    ),
    (
        "services.masked_copy.warnings.names_source",
        "{object_name} was left out of the copy because its code names the source database.",
    ),
    (
        "services.masked_copy.warnings.script_triggers",
        "Some source tables have triggers. If the target has them too, drop them before running the script, or they will fire.",
    ),
    (
        "services.masked_copy.warnings.unchanged_values",
        "{table_name}.{column_name}: {count} masked values came out the same as the original by chance.",
    ),
    (
        "services.masked_copy.warnings.kept_values",
        "{table_name}.{column_name}: {count} values matched a keep pattern and were copied unmasked.",
    ),
    (
        "services.masked_copy.suggestions.name_match",
        "The column name suggests personal data.",
    ),
    (
        "services.masked_copy.suggestions.value_match",
        "{percent}% of the sampled values look like personal data.",
    ),
    (
        "services.masked_copy.suggestions.free_text",
        "Free text can hold anything.",
    ),
    (
        "services.masked_copy.suggestions.few_values",
        "Only {count} different values in the sample.",
    ),
    (
        "services.masked_copy.suggestions.structural",
        "Numbers, dates and flags are kept unless the name says otherwise.",
    ),
    (
        "services.masked_copy.suggestions.reference",
        "Follows the column it refers to.",
    ),
    (
        "services.masked_copy.suggestions.unclear",
        "Text with no clear signs. Please decide.",
    ),
    (
        "services.masked_copy.problems.follow_undecided",
        "{table_name}.{column_name} follows {parent_name}, and nobody has decided about that column yet.",
    ),
    (
        "services.masked_copy.problems.not_reviewed",
        "{table_name}: copied unmasked because SQLly suggested it, and not checked by anyone yet: {column_names}",
    ),
    (
        "services.masked_copy.problems.inherited",
        "{table_name}: other tables inherit from this one, so its rows cannot be told apart from theirs. Leave it out and copy the other tables.",
    ),
    (
        "services.masked_copy.errors.script_replace",
        "A script cannot delete rows first: it could be run in the wrong database. Copy into the database directly, or write a script for an empty one.",
    ),
    (
        "services.masked_copy.errors.delete_circle",
        "These tables refer to each other with ON DELETE RESTRICT, so their rows cannot be deleted in any order: {table_names}. Nothing was changed.",
    ),
    (
        "services.masked_copy.warnings.long_numbers",
        "{table_name}.{column_name}: {count} numbers have nine digits or more, like phone, tax and account numbers, and were copied unmasked.",
    ),
    (
        "services.masked_copy.warnings.field_names",
        "{table_name}.{column_name}: {count} JSON field names looked like personal data and were masked.",
    ),
    (
        "services.masked_copy.warnings.names_elsewhere",
        "{object_name} was left out of the copy because its code reaches another database or server.",
    ),
    (
        "services.masked_copy.warnings.holds_password",
        "{object_name} was left out of the copy because its code seems to hold a password or key.",
    ),
    (
        "services.masked_copy.warnings.holds_personal",
        "{object_name} was not copied, because its definition holds text that looks like personal data.",
    ),
    (
        "services.masked_copy.warnings.table_personal",
        "{object_name}: its {kind} holds text that looks like personal data or a password. It was copied with the table’s definition.",
    ),
    (
        "services.masked_copy.warnings.structure_missing",
        "{object_name} is missing from the copy or differs there.",
    ),
    (
        "services.masked_copy.warnings.check_broken",
        "{object_name} was added WITH NOCHECK, because {count} copied rows break it.",
    ),
    (
        "services.masked_copy.warnings.checks_in_script",
        "Some checks can only be tested when the script runs. If rows break one, the script adds it WITH NOCHECK and says so.",
    ),
    (
        "services.masked_copy.warnings.structure_uncompared",
        "SQLly could not check whether the copy has every column, key, constraint, index and trigger: {detail}",
    ),
    (
        "services.masked_copy.warnings.structure_names_only",
        "For a script, SQLly only compares names. It has not checked whether defaults, NOT NULL and definitions are the same as in the source.",
    ),
    (
        "services.masked_copy.warnings.structure_personal",
        "{object_name}: the definition holds text that looks like personal data or a password, and was copied as it is.",
    ),
    (
        "services.masked_copy.problems.condition_writes",
        "{table_name}: the condition or order uses something that can change data or the server. Only reading is allowed on the source.",
    ),
    (
        "services.masked_copy.problems.condition_function",
        "{table_name}: the condition or order calls {function_names}, which this database defines itself. SQLly cannot check what it does. Make sure it only reads, or connect to the source with a login that cannot write.",
    ),
    (
        "services.masked_copy.problems.display_masked",
        "{table_name}.{column_name} is masked in the results grid, but is copied unmasked. Display masks are not applied to copies.",
    ),
    (
        "services.masked_copy.suggestions.display_mask",
        "This column is masked in the results grid.",
    ),
    (
        "services.masked_copy.problems.fields_unapproved",
        "{table_name}.{column_name}: nobody has approved the JSON field names yet. Names that look personal are masked, all others are copied.",
    ),
    (
        "services.masked_copy.errors.no_database",
        "The connection has no database selected, so SQLly cannot tell which code belongs to it. Choose a database.",
    ),
    (
        "services.masked_copy.errors.table_left_out",
        "{table_name} cannot be copied: its definition reaches another server or holds a password. Leave the table out, or create the tables yourself first.",
    ),
    (
        "services.masked_copy.warnings.fields_unapproved",
        "{table_name}.{column_name}: {count} different JSON field names were copied that nobody has approved: {field_names}",
    ),
    (
        "services.masked_copy.warnings.kept_text",
        "{column_name} still holds text that people wrote. A name in it is only found when it was also in a masked column.",
    ),
    (
        "services.masked_copy.warnings.name_words",
        "{table_name}.{column_name}: {count} values hold a word from {origin}. It can be part of a name or an ordinary word.",
    ),
    (
        "services.masked_copy.warnings.structure_original",
        "{object_name}: the definition holds values that were masked in {column_names}, and was copied as it is.",
    ),
    (
        "services.masked_copy.warnings.structure_words",
        "{object_name}: the definition holds a word from {column_names}. It can be part of a name or an ordinary word.",
    ),
    (
        "services.masked_copy.warnings.depends_left_out",
        "{object_name} was left out of the copy because it uses something that was left out.",
    ),
    (
        "services.masked_copy.warnings.text_in_numbers",
        "{table_name}.{column_name}: {count} values in this number column are text and were copied unmasked.",
    ),
    (
        "services.masked_copy.errors.server_refused",
        "The database refused the statement with error {code}. SQLly leaves out the database's own message, because it can quote values from your data.",
    ),
    (
        "services.masked_copy.errors.connection_lost",
        "The connection to the database was lost.",
    ),
    (
        "services.masked_copy.errors.statement_failed",
        "The database driver could not finish the statement. SQLly leaves out its message, because it can quote values from your data.",
    ),
    (
        "services.masked_copy.errors.startup_failed",
        "The startup SQL of this connection failed. SQLly leaves out the database's own message, because it can quote values from your data.",
    ),
    (
        "services.masked_copy.errors.condition_failed",
        "{table_name}: reading rows with this condition or order failed: {condition}. {detail}",
    ),
    (
        "services.masked_copy.errors.structure_unread",
        "The structure of the source could not be read. SQLly leaves out the database's own message, because it can quote values from your data.",
    ),
    (
        "services.masked_copy.warnings.definition_unread",
        "{object_name}: the definition could not be read from the source and was not copied.",
    ),
    (
        "services.masked_copy.warnings.script_triggers_unseen",
        "SQLly cannot tell whether these tables have triggers, because your login may not see them. If the target tables have any, drop them before running the script, or they run for every copied row.",
    ),
    (
        "services.masked_copy.warnings.code_unseen",
        "SQLly cannot tell whether the source has triggers or routines that your login does not see. If it does, the copy lacks them. To let SQLly check, grant the login TRIGGER on the source database, directly and not through a role. For routines it needs another right, which depends on the server version. The documentation lists the exact statements.",
    ),
    (
        "services.masked_copy.errors.target_triggers_unseen",
        "SQLly cannot tell whether the target tables have triggers that your login does not see. They would run for every copied row and could change it. Grant the login the TRIGGER right on the whole target database, directly and not through a role, or let SQLly create the structure in an empty database. Nothing was changed.",
    ),
    (
        "services.masked_copy.warnings.structure_incomplete",
        "A part of the source's structure could not be read, such as sequences, types, foreign keys or triggers. The copy may lack it.",
    ),
    (
        "services.masked_copy.problems.condition_locks",
        "{table_name}: the condition or order asks for locks. That could block other users of the source, so remove the lock hint or clause.",
    ),
    (
        "services.masked_copy.errors.prepare_failed",
        "Starting the load in the target failed. {detail}",
    ),
    (
        "services.masked_copy.errors.pause_failed",
        "{table_name}: {object_name} could not be paused before loading. {detail}",
    ),
    (
        "services.masked_copy.errors.delete_failed",
        "{table_name}: the existing rows could not be deleted. {detail}",
    ),
    (
        "services.masked_copy.errors.write_failed",
        "{table_name}: rows could not be written to the copy. {detail}",
    ),
    (
        "services.masked_copy.errors.identity_failed",
        "{table_name}: the setting for writing identity values could not be changed. {detail}",
    ),
    (
        "services.masked_copy.errors.foreign_key_failed",
        "{table_name}: the foreign key {constraint_name} to {parent_name} could not be checked after loading. A copied row may refer to a row that is not in the copy. {detail}",
    ),
    (
        "services.masked_copy.errors.constraints_failed",
        "The constraints of the copy could not be checked after loading. {detail}",
    ),
    (
        "services.masked_copy.errors.resume_failed",
        "{table_name}: {object_name} could not be put back after loading. {detail}",
    ),
    (
        "services.masked_copy.errors.sequence_failed",
        "{table_name}.{column_name}: the next automatic number could not be set. {detail}",
    ),
    (
        "services.masked_copy.errors.reference_check_failed",
        "{relationship_name}: the references in the copy could not be checked. {detail}",
    ),
    (
        "services.masked_copy.errors.read_back_failed",
        "{table_name}: the copied rows could not be read back for the leak check. {detail}",
    ),
    (
        "services.masked_copy.problems.rows_hidden",
        "Row-level security hides rows of these tables from your login: {table_names}. The copy would lack them without saying so. Connect to the source with a login that sees every row.",
    ),
    (
        "services.masked_copy.problems.values_hidden",
        "SQL Server masks these columns for your login: {column_names}. The copy would hold the masked text as if it were data. Connect to the source with a login that has the UNMASK permission. A column that is not part of a key can also get a fixed value or NULL instead.",
    ),
    (
        "services.masked_copy.problems.row_policy",
        "{table_name}: a security policy in the source filters the rows of this table, and SQL Server does not say whether it hides any from your login. Check that this login sees every row, or the copy may lack some.",
    ),
    (
        "services.masked_copy.problems.hiding_unknown",
        "SQLly cannot tell whether the source hides tables, rows or values from your login. If it does, the copy lacks them or holds masked text. The VIEW DEFINITION permission on the database lets SQLly check.",
    ),
    (
        "services.masked_copy.problems.row_history",
        "{table_name}: the copy gets the current rows of this system-versioned table, but not its row history.",
    ),
    (
        "services.masked_copy.problems.display_masks_unread",
        "The display masks saved for the whole app could not be read. Columns that only they hide get no suggestion and no warning here, so check the columns you keep.",
    ),
    (
        "services.masked_copy.warnings.target_row_policy",
        "{table_name}: a security policy in the target filters the rows of this table. It may already have held rows that your login does not see, and the leak check may have missed copied rows. Look at the table with a login that sees every row.",
    ),
    (
        "services.masked_copy.warnings.target_hiding_unknown",
        "SQLly cannot tell whether the target hides rows from your login. If it does, a table may not have been empty, and the leak check may have missed copied rows. The VIEW DEFINITION permission on the target database lets SQLly check.",
    ),
    (
        "services.masked_copy.errors.target_rows_hidden",
        "Row-level security can hide rows of these tables in the target from your login: {table_names}. SQLly could not see whether they are empty, or check the copied rows. Connect to the target with a login that sees every row.",
    ),
    (
        "services.masked_copy.errors.target_policy_referenced",
        "{table_name} in the target refers to tables being replaced, and a security policy filters its rows. SQL Server does not say whether it hides rows from your login, and replacing those tables could delete such rows. Add this table to the plan, or switch the policy off while you copy. Nothing was changed.",
    ),
    (
        "services.masked_copy.errors.target_references_unseen",
        "SQLly cannot tell whether other tables in the target have rows that refer to the rows being replaced in: {table_names}. Replacing them could delete or change rows that your login does not see. Connect with a login that can read every table that refers to them and sees every definition. On SQL Server that takes the VIEW DEFINITION permission on the whole target database, on MySQL and MariaDB the SELECT right on the whole database, given directly and not through a role. Or empty these tables yourself first. Nothing was changed.",
    ),
    (
        "services.masked_copy.errors.target_values_hidden",
        "SQL Server masks these columns of the target for your login: {column_names}. The leak check could not read what was copied. Connect to the target with a login that has the UNMASK permission.",
    ),
];

/// The message for `key` (without the prefix), with its placeholders filled.
pub(super) fn message(key: &str, args: &[(&'static str, &str)]) -> DisplayMessage {
    let (full, text) = TEXTS
        .iter()
        .find(|(full, _)| full.strip_prefix(PREFIX) == Some(key))
        .copied()
        .unwrap_or_else(|| panic!("no message for {key}"));
    // One pass, so a value containing `{table_name}` is never filled again.
    let mut english = String::with_capacity(text.len() + 32);
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let Some(close) = rest[open..].find('}').map(|at| open + at) else {
            break;
        };
        english.push_str(&rest[..open]);
        let name = &rest[open + 1..close];
        match args.iter().find(|(arg, _)| *arg == name) {
            Some((_, value)) => english.push_str(value),
            None => {
                debug_assert!(false, "{key} needs {name}");
                english.push_str(&rest[open..=close]);
            }
        }
        rest = &rest[close + 1..];
    }
    english.push_str(rest);
    args.iter().fold(
        DisplayMessage::new(full, english),
        |message, (name, value)| message.with_arg(*name, *value),
    )
}

pub(super) fn failure(key: &str, args: &[(&'static str, &str)]) -> StudioError {
    StudioError::QueryExecutionMessage(message(key, args))
}

/// `written` is the condition and order from the plan, never one that SQLly
/// made from key values.
pub(super) fn table_failure(
    table: &TableId,
    written: Option<&str>,
    error: &StudioError,
) -> StudioError {
    if matches!(error, StudioError::QueryCancelled) {
        return StudioError::QueryCancelled;
    }
    let name = table.to_string();
    match written {
        Some(condition) => failure_from(
            "errors.condition_failed",
            &[("table_name", &name), ("condition", condition)],
            error,
        ),
        None => failure_from("errors.table_failed", &[("table_name", &name)], error),
    }
}

/// [`failure`] whose `{detail}` is the message of another error, which stays
/// translatable.
pub(super) fn failure_from(
    key: &str,
    args: &[(&'static str, &str)],
    error: &StudioError,
) -> StudioError {
    StudioError::QueryExecutionMessage(with_detail(key, args, display(error)))
}

pub(super) fn with_detail(
    key: &str,
    args: &[(&'static str, &str)],
    detail: DisplayMessage,
) -> DisplayMessage {
    let mut all = args.to_vec();
    all.push(("detail", detail.fallback()));
    let whole = message(key, &all);
    let mut out = DisplayMessage::new(whole.key().unwrap_or_default(), whole.fallback());
    for (name, value) in args {
        out = out.with_arg(*name, *value);
    }
    out.with_message_arg("detail", detail)
}

/// An error in this module's own words. Everything else may hold what a
/// database said, and that can quote the values a copy is meant to hide.
pub(super) fn own(error: StudioError, otherwise: &str) -> StudioError {
    match &error {
        StudioError::QueryCancelled => error,
        StudioError::QueryExecutionMessage(message)
            if message.key().is_some_and(|key| key.starts_with(PREFIX)) =>
        {
            error
        }
        _ => failure(otherwise, &[]),
    }
}

/// The message inside an error, without losing its translation key.
pub(super) fn display(error: &StudioError) -> DisplayMessage {
    match error {
        StudioError::QueryExecutionMessage(message)
        | StudioError::ConnectionMessage(message)
        | StudioError::AuthenticationMessage(message)
        | StudioError::PermissionDeniedMessage(message)
        | StudioError::CapabilityNotSupportedMessage(message) => message.clone(),
        StudioError::QueryExecution(_) => message("errors.statement_failed", &[]),
        other => DisplayMessage::raw(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_are_filled_once() {
        let text = message(
            "errors.table_failed",
            &[("table_name", "{detail}"), ("detail", "boom")],
        );
        assert_eq!(text.fallback(), "{detail}: boom");
    }

    #[test]
    fn the_english_catalog_says_the_same() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../sqlly-i18n/translations/en.json");
        let catalog: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).expect("en.json")).expect("json");
        for (key, text) in TEXTS {
            let found = key
                .split('.')
                .try_fold(&catalog, |node, part| node.get(part))
                .and_then(|leaf| leaf.get("value"))
                .and_then(|value| value.as_str());
            assert_eq!(found, Some(*text), "{key}");
        }
    }
}

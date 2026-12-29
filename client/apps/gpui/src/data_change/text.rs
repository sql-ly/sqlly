//! Wording shared by the pages, and the SQL the workbench's gates judge.

use chrono::{DateTime, Local, Utc};
use sqlly_core::{DatabaseType, DisplayMessage};
use sqlly_lang::sqlmodel::ConnectionKind;
use sqlly_services::data_change::{
    ApprovalState, Cell, Change, ChangeError, ChangeRequest, EffectKind, EffectRow, RequestBody,
    StatementKind, Target, ValueClass, Warning, display_cell,
    identity::fingerprint,
    statement::{hides_text, visible},
};

use super::jobs::Crew;
use crate::localization::{deferred, deferred_text, format, text};

/// Rows spelled out for the gates and the AI review of an undo.
const GATE_ROWS: usize = 20;

/// Text from a file or a database, safe to show in one line.
pub(super) fn one_line(value: &str) -> String {
    value
        .chars()
        .map(|c| match c {
            '\n' | '\r' | '\t' => ' ',
            c if hides_text(c) => '\u{FFFD}',
            c => c,
        })
        .collect()
}

/// A statement or a reason from a file, keeping its lines.
pub(super) fn many_lines(value: &str) -> String {
    visible(value)
}

pub(super) fn when(at: DateTime<Utc>) -> String {
    at.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M")
        .to_string()
}

/// Who holds `key`, going only by this computer's list of people. A name in
/// a file is a claim and is never shown as a fact.
pub(super) fn holder(key: &str, crew: Option<&Crew>) -> String {
    if let Some(crew) = crew {
        if crew.me.as_ref().is_some_and(|me| me.public_key() == key) {
            return text("data_change.who.you");
        }
        if let Some(name) = crew.people.name_of(key) {
            return one_line(name);
        }
    }
    format(
        "data_change.who.unknown_key",
        &[("fingerprint", &fingerprint(key))],
    )
}

fn known(key: &str, crew: Option<&Crew>) -> bool {
    crew.is_some_and(|crew| {
        crew.people.name_of(key).is_some()
            || crew.me.as_ref().is_some_and(|me| me.public_key() == key)
    })
}

/// `error` without a name the request merely claims.
pub(super) fn safe_error(
    error: &ChangeError,
    request: &ChangeRequest,
    crew: Option<&Crew>,
) -> DisplayMessage {
    match error.key() {
        Some("services.data_change.errors.rejected") => {
            deferred_text("data_change.request.was_rejected")
        }
        Some("services.data_change.errors.unknown_author") => deferred(
            "data_change.request.unknown_author",
            &[("fingerprint", &fingerprint(&request.signed.key))],
        ),
        Some("services.data_change.errors.unknown_approver") => {
            let key = request
                .decisions
                .iter()
                .rev()
                .find(|d| d.approved && !known(&d.signed.key, crew))
                .map_or("", |d| d.signed.key.as_str());
            deferred(
                "data_change.request.unknown_approver",
                &[("fingerprint", &fingerprint(key))],
            )
        }
        _ => error.0.clone(),
    }
}

pub(super) fn refusal(error: &ChangeError, request: &ChangeRequest, crew: Option<&Crew>) -> String {
    one_line(&crate::localization::message(safe_error(
        error, request, crew,
    )))
}

pub(super) fn approval(state: &ApprovalState) -> String {
    match state {
        ApprovalState::NotRequired => text("data_change.request.state_not_required"),
        ApprovalState::Approved { .. } => text("data_change.request.state_approved"),
        ApprovalState::Waiting | ApprovalState::UnknownApprover { .. } => {
            text("data_change.request.state_waiting")
        }
        ApprovalState::Rejected { .. } => text("data_change.request.state_rejected"),
    }
}

pub(super) fn table(target: &Target) -> String {
    if target.schema.is_empty() {
        one_line(&target.table)
    } else {
        one_line(&format!("{}.{}", target.schema, target.table))
    }
}

pub(super) fn place(target: &Target) -> String {
    let engine = target.engine.display_name();
    // A database file is its own address.
    if target.database == target.address {
        one_line(&format!("{engine} · {}", target.address))
    } else {
        one_line(&format!(
            "{engine} · {} · {}",
            target.address, target.database
        ))
    }
}

pub(super) fn row_count(kind: EffectKind, rows: u64) -> String {
    let rows = rows.to_string();
    match kind {
        EffectKind::Update => format("data_change.rows.update", &[("count", &rows)]),
        EffectKind::Delete => format("data_change.rows.delete", &[("count", &rows)]),
        EffectKind::Insert => format("data_change.rows.insert", &[("count", &rows)]),
    }
}

pub(super) fn warning(warning: &Warning, engine: DatabaseType) -> String {
    let told = warning_alone(warning);
    // MySQL and MariaDB fire no triggers for what a foreign key does.
    if matches!(warning, Warning::Cascade { .. })
        && engine.connection_kind() != ConnectionKind::MySqlWire
    {
        return format(
            "data_change.warning.cascade_triggers",
            &[("warning", &told)],
        );
    }
    told
}

fn warning_alone(warning: &Warning) -> String {
    match warning {
        Warning::Trigger { name } => {
            format("data_change.warning.trigger", &[("name", &one_line(name))])
        }
        Warning::Cascade {
            table,
            action,
            rows: Some(rows),
        } => format(
            "data_change.warning.cascade",
            &[
                ("action", &one_line(action)),
                ("count", &rows.to_string()),
                ("table", &one_line(table)),
            ],
        ),
        Warning::Cascade {
            table,
            action,
            rows: None,
        } => format(
            "data_change.warning.cascade_uncounted",
            &[("action", &one_line(action)), ("table", &one_line(table))],
        ),
        Warning::DecidedAtRun { column } => format(
            "data_change.warning.decided_at_run",
            &[("column", &one_line(column))],
        ),
        Warning::FilterDecidedAtRun => text("data_change.warning.filter_decided_at_run"),
        Warning::HiddenTriggers => text("data_change.warning.hidden_triggers"),
        Warning::HiddenForeignKeys => text("data_change.warning.hidden_foreign_keys"),
        Warning::RowPolicy => text("data_change.warning.row_policy"),
        Warning::HiddenRowPolicies => text("data_change.warning.hidden_row_policies"),
        Warning::KeyChecksWereOff => text("data_change.warning.key_checks_were_off"),
        Warning::ReplicaRole => text("data_change.warning.replica_role"),
        Warning::Unrecognized => text("data_change.warning.unrecognized"),
        Warning::AlreadySet { rows } => format(
            "data_change.warning.already_set",
            &[("count", &rows.to_string())],
        ),
        Warning::ServerChanged => text("data_change.warning.server_changed"),
        Warning::Automatic { column } => format(
            "data_change.warning.automatic",
            &[("column", &one_line(column))],
        ),
        Warning::NotRecorded { column } => format(
            "data_change.warning.not_recorded",
            &[("column", &one_line(column))],
        ),
    }
}

/// What the run gates and the AI review are shown. A statement is judged as
/// written; restoring recorded values has no statement, so its first rows
/// are spelled out. This text is never run.
pub(super) fn gate_sql(body: &RequestBody) -> String {
    let undoes = match &body.change {
        Change::Statement { sql } => return sql.clone(),
        Change::Restore { undoes, .. } => *undoes,
    };
    let db = body.target.engine;
    let effect = &body.effect;
    let table = if body.target.schema.is_empty() {
        db.quote_identifier(&body.target.table)
    } else {
        format!(
            "{}.{}",
            db.quote_identifier(&body.target.schema),
            db.quote_identifier(&body.target.table)
        )
    };
    let value = |name: &str, cell: Option<&Cell>| {
        if effect.hidden.iter().any(|h| h == name) {
            "'(hidden)'".to_string()
        } else {
            cell.map_or("NULL".into(), |cell| literal(db, cell))
        }
    };
    let filter = |row: &EffectRow| {
        effect
            .key_columns
            .iter()
            .enumerate()
            .map(|(i, name)| {
                format!(
                    "{} = {}",
                    db.quote_identifier(name),
                    value(name, row.key.get(i))
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let mut lines: Vec<String> = Vec::new();
    for row in effect.rows.iter().take(GATE_ROWS) {
        let after = row.after.as_deref().unwrap_or_default();
        let cells = effect.columns.iter().zip(after);
        lines.push(match undoes {
            StatementKind::Update => {
                let set: Vec<String> = cells
                    .filter(|(name, _)| effect.changed.contains(name))
                    .map(|(name, cell)| {
                        format!(
                            "{} = {}",
                            db.quote_identifier(name),
                            value(name, Some(cell))
                        )
                    })
                    .collect();
                format!(
                    "UPDATE {table} SET {} WHERE {};",
                    set.join(", "),
                    filter(row)
                )
            }
            StatementKind::Delete => {
                let (names, values): (Vec<String>, Vec<String>) = cells
                    .map(|(name, cell)| (db.quote_identifier(name), value(name, Some(cell))))
                    .unzip();
                format!(
                    "INSERT INTO {table} ({}) VALUES ({});",
                    names.join(", "),
                    values.join(", ")
                )
            }
        });
    }
    if lines.is_empty() {
        // The file had no room for a row; the gates must still see a write.
        lines.push(match undoes {
            StatementKind::Update => format!(
                "UPDATE {table} SET {} WHERE {};",
                effect
                    .changed
                    .iter()
                    .map(|name| format!("{} = NULL", db.quote_identifier(name)))
                    .collect::<Vec<_>>()
                    .join(", "),
                effect
                    .key_columns
                    .iter()
                    .map(|name| format!("{} IS NOT NULL", db.quote_identifier(name)))
                    .collect::<Vec<_>>()
                    .join(" AND ")
            ),
            StatementKind::Delete => format!("INSERT INTO {table} DEFAULT VALUES;"),
        });
    }
    let more = effect.row_count.saturating_sub(lines.len() as u64);
    if more > 0 {
        lines.push(format!("-- and {more} more rows in the same way"));
    }
    lines.join("\n")
}

fn literal(db: DatabaseType, cell: &Cell) -> String {
    if cell.is_none() {
        return "NULL".into();
    }
    let class = if db == DatabaseType::Sqlite {
        ValueClass::Dynamic
    } else {
        ValueClass::Text
    };
    let mut value = display_cell(class, cell).replace('\'', "''");
    if db.connection_kind() == ConnectionKind::MySqlWire {
        value = value.replace('\\', "\\\\");
    }
    format!("'{value}'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cascade_runs_triggers_except_on_mysql_and_mariadb() {
        for rows in [Some(3), None] {
            let cascade = Warning::Cascade {
                table: "orders".into(),
                action: "ON DELETE CASCADE".into(),
                rows,
            };
            for (engine, run) in [
                (DatabaseType::SqlServer, true),
                (DatabaseType::Sqlite, true),
                (DatabaseType::MySql, false),
                (DatabaseType::MariaDb, false),
            ] {
                let told = warning(&cascade, engine);
                assert!(told.contains("orders"), "{told}");
                assert_eq!(told.contains("Triggers there"), run, "{engine:?}: {told}");
            }
        }
    }
}

//! Why something could not be compared.
//!
//! A baseline file holds these as English text, because the file is read by
//! people and programs in any language. [`known`] turns SQLly's own sentences
//! back into messages the app can translate; what a server said stays as it
//! is.

use sqlly_lang::DisplayMessage;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

use crate::tool_read::ReadError;

const ENGINE_BEFORE: &str = "SQLly does not know whether ";
const ENGINE_AFTER: &str = " hides objects a login has no rights on.";
const ROWS_BEFORE: &str = "More than ";
const ROWS_AFTER: &str = " rows, so not all were read.";
const CHECK_FAILED: &str = " The check of its rights failed: ";
const CHECK_FAILED_PLAIN: &str = " The check of its rights failed.";

/// The login was not shown to see every object.
pub(super) fn limited(db: DatabaseType) -> DisplayMessage {
    match db.connection_kind() {
        ConnectionKind::Tds => limited_sql_server(),
        ConnectionKind::MySqlWire => limited_mysql(),
        ConnectionKind::OracleNet => limited_oracle(),
        _ => limited_unsure(),
    }
}

fn limited_sql_server() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limited_sql_server",
        "The login has no VIEW DEFINITION on the database or is denied it on a part, so objects may be hidden from it.",
    )
}

fn limited_mysql() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limited_mysql",
        "The account was not found to hold SELECT, SHOW VIEW, TRIGGER and EXECUTE on the database, so objects may be hidden from it.",
    )
}

fn limited_oracle() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limited_oracle",
        "The schema belongs to another user, so objects without a grant are hidden.",
    )
}

fn limited_unsure() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limited_unsure",
        "SQLly could not tell whether the login sees every object.",
    )
}

/// `limited`, because the read that would have told failed with `error`.
pub(super) fn check_failed(limited: DisplayMessage, error: &str) -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limited_check_failed",
        format!("{limited}{CHECK_FAILED}{error}"),
    )
    .with_message_arg("reason", limited)
    .with_arg("error", error)
}

/// The same without what the server said.
fn check_failed_plain(limited: DisplayMessage) -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limited_check_failed_plain",
        format!("{limited}{CHECK_FAILED_PLAIN}"),
    )
    .with_message_arg("reason", limited)
}

fn read_failed() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_read_failed",
        "The read failed. The error is not kept in the file.",
    )
}

/// `text` as a file may hold it. What a server said can name a login or a
/// host, so only that it failed is kept.
pub(super) fn for_file(text: &str) -> String {
    let reason = known(text);
    match reason.key() {
        _ if text.is_empty() => String::new(),
        None => read_failed().into_fallback(),
        Some("workbench.drift.limited_check_failed") => {
            let limited = reason.nested_arguments().next().map(|(_, m)| m.clone());
            limited.map_or_else(
                || read_failed().into_fallback(),
                |limited| check_failed_plain(limited).into_fallback(),
            )
        }
        Some(_) => text.to_string(),
    }
}

pub(super) fn nothing_compared() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limit_nothing_compared",
        "Neither the baseline nor the database has an object to compare.",
    )
}

pub(super) fn empty_schema(schema: &str) -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limit_empty_schema",
        format!("Neither the baseline nor the database has an object in the schema {schema}."),
    )
    .with_arg("schema", schema)
}

/// Nothing is known about what this engine's catalog hides.
pub(super) fn unknown_engine(engine: &str) -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.limited_engine",
        format!("{ENGINE_BEFORE}{engine}{ENGINE_AFTER}"),
    )
    .with_arg("engine", engine)
}

pub(super) fn too_many_rows(count: &str) -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_too_many",
        format!("{ROWS_BEFORE}{count}{ROWS_AFTER}"),
    )
    .with_arg("count", count)
}

fn ended_early() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_ended_early",
        ReadError::EndedEarly.to_string(),
    )
}

/// The message behind `text`, a reason from a baseline or a read. Text SQLly
/// did not write, such as a server's error, is kept as it is.
pub fn known(text: &str) -> DisplayMessage {
    for limited in [
        limited_sql_server(),
        limited_mysql(),
        limited_oracle(),
        limited_unsure(),
    ] {
        let Some(rest) = text.strip_prefix(limited.fallback()) else {
            continue;
        };
        if rest.is_empty() {
            return limited;
        }
        if let Some(error) = rest.strip_prefix(CHECK_FAILED) {
            return check_failed(limited, error);
        }
        if rest == CHECK_FAILED_PLAIN {
            return check_failed_plain(limited);
        }
    }
    let between = |before: &str, after: &str| {
        text.strip_prefix(before)
            .and_then(|rest| rest.strip_suffix(after))
    };
    if let Some(engine) = between(ENGINE_BEFORE, ENGINE_AFTER) {
        return unknown_engine(engine);
    }
    if let Some(count) = between(ROWS_BEFORE, ROWS_AFTER) {
        return too_many_rows(count);
    }
    [ended_early(), read_failed()]
        .into_iter()
        .find(|message| message.fallback() == text)
        .unwrap_or_else(|| DisplayMessage::raw(text))
}

/// `reason` held when the baseline was saved, not now.
pub(super) fn then(reason: DisplayMessage) -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_then",
        format!("When the baseline was saved: {reason}"),
    )
    .with_message_arg("reason", reason)
}

pub(super) fn baseline_skipped() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_baseline_skipped",
        "The baseline did not read them.",
    )
}

pub(super) fn live_skipped() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_live_skipped",
        "This comparison did not read them.",
    )
}

pub(super) fn kind_skipped(kind: &str) -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_kind_skipped",
        format!("Objects of the kind {kind} were not read."),
    )
    .with_arg("kind", kind)
}

pub(super) fn unreadable_now() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_unreadable",
        "This login cannot read its definition.",
    )
}

pub(super) fn unreadable_then() -> DisplayMessage {
    DisplayMessage::new(
        "workbench.drift.why_unreadable_then",
        "Its definition was not readable when the baseline was saved.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sentence_of_a_baseline_becomes_its_message_again() {
        let mut all = vec![
            unknown_engine("CockroachDB"),
            too_many_rows("200000"),
            ended_early(),
            read_failed(),
        ];
        for db in [
            DatabaseType::SqlServer,
            DatabaseType::MySql,
            DatabaseType::Oracle,
            DatabaseType::ClickHouse,
        ] {
            all.push(limited(db));
            all.push(check_failed(limited(db), "no right on {x} (42501)"));
            all.push(check_failed_plain(limited(db)));
        }
        for message in all {
            assert!(message.key().is_some());
            assert_eq!(known(message.fallback()), message);
        }
    }

    #[test]
    fn a_file_keeps_the_reason_and_not_what_the_server_said() {
        let said = "ann was refused by db7.internal";
        assert_eq!(for_file(said), read_failed().fallback());
        let limited = limited(DatabaseType::MySql);
        let kept = for_file(check_failed(limited.clone(), said).fallback());
        assert!(!kept.contains("db7") && kept.starts_with(limited.fallback()));
        for text in ["", limited.fallback(), kept.as_str()] {
            assert_eq!(for_file(text), text);
        }
    }

    #[test]
    fn what_a_server_said_is_not_changed() {
        let said = known("ORA-00942: table or view does not exist");
        assert_eq!(said.key(), None);
        assert_eq!(said, "ORA-00942: table or view does not exist");
    }
}

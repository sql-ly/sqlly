//! Policy for document, wide-column and vector stores. Their text is not
//! SQL: a statement is a read only when the store's own allow-list says so,
//! and everything else is a write.
//!
//! MongoDB's allow-list is here. The other stores' are in their clients in
//! `sqlly-docstore`, which this crate cannot reach, so `sqlly-services` hands
//! them over with [`set_reader`]. Until then nothing in those languages is
//! known to be a read. Every client judges again before it sends anything.

use std::sync::OnceLock;

use sqlly_core::{ConnectionProfile, DatabaseType, StudioError, StudioResult};

use sqlly_lang::docstore::{mongo, statement_spans};

use super::classify::BlockedSpan;

/// Whether one statement is proven to only read, by the store's own client.
pub type Reader = fn(DatabaseType, &str) -> bool;

static READER: OnceLock<Reader> = OnceLock::new();

/// Set once at startup; later calls change nothing.
pub fn set_reader(reader: Reader) {
    let _ = READER.set(reader);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Judgement {
    Read,
    Write {
        /// One-based line the statement starts on.
        line: usize,
        /// The method or operator that makes it a write.
        name: String,
        span: BlockedSpan,
    },
    /// Only the store's client knows this language. Treated as a write by
    /// everything that asks before a run.
    Unjudged,
}

pub fn judge(db: DatabaseType, text: &str) -> Judgement {
    if sqlly_lang::docstore::CatalogRequest::parse(text).is_some() {
        return Judgement::Read;
    }
    match (db, READER.get()) {
        (DatabaseType::MongoDb, _) => judge_mongo(text),
        (_, Some(reader)) if db.is_document_store() => judge_with(db, text, *reader),
        _ => Judgement::Unjudged,
    }
}

fn judge_with(db: DatabaseType, text: &str, reader: Reader) -> Judgement {
    let spans = statement_spans(db, text);
    if spans.is_empty() {
        return Judgement::Unjudged;
    }
    for (start, end) in spans {
        let statement = &text[start..end];
        if !reader(db, statement) {
            return write(text, (start, end), first_word(statement));
        }
    }
    Judgement::Read
}

/// What a statement calls itself, below the comments that lead it.
fn first_word(statement: &str) -> String {
    statement
        .lines()
        .map(str::trim_start)
        .find(|line| !line.is_empty() && !line.starts_with("--"))
        .unwrap_or_default()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn judge_mongo(text: &str) -> Judgement {
    let Ok(statements) = mongo::parse_script(text) else {
        return Judgement::Unjudged;
    };
    if statements.is_empty() {
        return Judgement::Unjudged;
    }
    for (span, statement) in statements {
        if let mongo::Statement::Run(command) = statement
            && let mongo::CommandEffect::Write(name) = mongo::command_effect(&command.body)
        {
            return write(text, span, name);
        }
    }
    Judgement::Read
}

fn write(text: &str, (start, end): (usize, usize), name: String) -> Judgement {
    Judgement::Write {
        line: text[..start].matches('\n').count() + 1,
        name: if name.is_empty() {
            "this statement".to_string()
        } else {
            name
        },
        span: BlockedSpan { start, end },
    }
}

/// The connection policy for a document store. A read-only connection
/// refuses everything that is not proven to read.
/// The rollback wrap is refused for anything that is not a read, because
/// there is nothing to roll back.
pub fn apply_docstore_policy(profile: &ConnectionProfile, text: &str) -> StudioResult<()> {
    if text.trim().is_empty() {
        return Err(StudioError::InvalidInput("Empty query".to_string()));
    }
    let judgement = judge(profile.database_type, text);
    if profile.selects_only() || profile.enforces_read_only() {
        if judgement != Judgement::Read {
            let what = match &judgement {
                Judgement::Write { line, name, .. } => {
                    format!("line {line}: {name} is not known to be a read")
                }
                _ => "the text could not be read, so it is not known to be a read".to_string(),
            };
            let prefix = super::read_only::reads_only_prefix(
                profile,
                "connection policy allows read-only commands only",
            );
            return Err(StudioError::PermissionDenied(format!("{prefix}; {what}")));
        }
        return Ok(());
    }
    if profile.auto_wrap_rollback && judgement != Judgement::Read {
        return Err(StudioError::PermissionDenied(format!(
            "connection policy wraps execution in a rolled-back transaction, but SQLly has no \
             transaction to roll back on {}: changes could not be undone. Disable the rollback \
             wrap for this connection to run it.",
            profile.database_type.display_name()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The client's word is final for each statement, and is asked for the
    /// whole of it.
    #[test]
    fn the_stores_own_client_decides_what_reads() {
        let reader: Reader = |_, statement| {
            statement.starts_with("Scan {") || statement.ends_with("SELECT * FROM c")
        };
        let db = DatabaseType::DynamoDb;
        assert_eq!(judge_with(db, "Scan {\"a\": 1}", reader), Judgement::Read);
        assert!(matches!(
            judge_with(db, "Scan {};\nDeleteItem {}", reader),
            Judgement::Write { line: 2, name, .. } if name == "DeleteItem"
        ));
        assert!(matches!(
            judge_with(db, "{\"x\": 1}", reader),
            Judgement::Write { name, .. } if name == "this statement"
        ));
        assert_eq!(judge_with(db, "  ", reader), Judgement::Unjudged);
        let db = DatabaseType::CosmosDb;
        assert_eq!(
            judge_with(db, "-- container: a\nSELECT * FROM c", reader),
            Judgement::Read
        );
        assert!(matches!(
            judge_with(db, "-- container: a\nReplace {}", reader),
            Judgement::Write { name, .. } if name == "Replace"
        ));
    }

    /// No test of this crate sets a reader.
    #[test]
    fn without_a_client_only_our_own_requests_are_reads() {
        let db = DatabaseType::Cassandra;
        assert_eq!(judge(db, "SELECT 1"), Judgement::Unjudged);
        assert_eq!(judge(db, "SQLLY.CONTAINERS \"ks\""), Judgement::Read);
    }

    #[test]
    fn mongodb_names_the_command_that_writes() {
        let db = DatabaseType::MongoDb;
        assert_eq!(
            judge(db, "use shop\ndb.a.find({}).limit(5)"),
            Judgement::Read
        );
        assert!(matches!(
            judge(db, "db.a.find()\ndb.a.aggregate([{$out: 'b'}])"),
            Judgement::Write { line: 2, name, .. } if name == "$out"
        ));
        assert_eq!(judge(db, "db.a.find(x => 1)"), Judgement::Unjudged);
    }

    #[test]
    fn a_read_only_connection_refuses_what_is_not_proven_to_read() {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "localhost",
            "",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::MongoDb;
        assert!(apply_docstore_policy(&profile, "db.a.drop()").is_ok());
        profile.enforce_read_only = true;
        assert!(apply_docstore_policy(&profile, "db.a.find()").is_ok());
        for text in ["db.a.find(); db.a.drop()", "db.a.find(x => 1)"] {
            assert!(apply_docstore_policy(&profile, text).is_err(), "{text}");
        }
        profile.enforce_read_only = false;
        profile.require_approved_changes = true;
        assert!(apply_docstore_policy(&profile, "db.a.find()").is_ok());
        let error = apply_docstore_policy(&profile, "db.a.drop()").unwrap_err();
        assert!(error.to_string().contains("approved change request"));
        profile.require_approved_changes = false;
        profile.auto_wrap_rollback = true;
        assert!(apply_docstore_policy(&profile, "db.a.find()").is_ok());
        assert!(apply_docstore_policy(&profile, "db.a.drop()").is_err());
    }
}

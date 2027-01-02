//! What a document-store request changes, in the shape the change
//! confirmation reads.

use sqlly_core::DatabaseType;
use sqlly_intel::query::safety::docstore::{Judgement, judge};

use sqlly_lang::docstore::mongo::{self, Extent};

use crate::mutation_review::{Analysis, ChangeType, StatementFinding};

/// The statements of `text` as `db` itself separates them.
pub fn statement_spans(
    db: DatabaseType,
    text: &str,
) -> Vec<crate::editor::statements::StatementSpan> {
    if db.is_document_store() {
        return sqlly_lang::docstore::statement_spans(db, text)
            .into_iter()
            .map(|(start, end)| crate::editor::statements::StatementSpan { start, end })
            .collect();
    }
    crate::editor::statements::statement_spans_for(text, db.family())
}

/// `None` when every statement is a known read. A change whose extent is not
/// known either is confirmed as one that could reach everything.
pub fn analyze(db: DatabaseType, text: &str) -> Option<Analysis> {
    if db == DatabaseType::MongoDb
        && let Some(statements) = mongo_changes(text)
    {
        return (!statements.is_empty()).then_some(Analysis {
            statements,
            ambiguity: None,
            always_confirm: false,
        });
    }
    let ambiguity = match judge(db, text) {
        Judgement::Read => return None,
        Judgement::Write { line, name, .. } => format!("line {line}: {name}"),
        Judgement::Unjudged => format!("{} request", db.display_name()),
    };
    Some(Analysis {
        statements: Vec::new(),
        ambiguity: Some(ambiguity),
        always_confirm: false,
    })
}

/// The changes of a script, or `None` when one of them is of unknown extent.
fn mongo_changes(text: &str) -> Option<Vec<StatementFinding>> {
    let mut found = Vec::new();
    for (_, statement) in mongo::parse_script(text).ok()? {
        let mongo::Statement::Run(command) = statement else {
            continue;
        };
        for extent in mongo::extent(&command.body) {
            let (change_type, has_where_clause) = match extent {
                Extent::Insert => (ChangeType::Insert, false),
                Extent::Update { filtered } => (ChangeType::Update, filtered),
                Extent::Delete { filtered } => (ChangeType::Delete, filtered),
                Extent::Unknown => return None,
            };
            found.push(StatementFinding {
                change_type,
                has_where_clause,
            });
        }
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_nobody_can_judge_is_confirmed_as_a_change() {
        let found = analyze(DatabaseType::Pinecone, "{\"vector\": [1]}").unwrap();
        assert!(found.has_dangerous_unbounded_change());
        assert_eq!(analyze(DatabaseType::Pinecone, "SQLLY.CONTAINERS"), None);
        assert!(analyze(DatabaseType::Cassandra, "DROP TABLE t").is_some());
    }

    #[test]
    fn mongodb_changes_say_whether_they_reach_everything() {
        let of = |text: &str| analyze(DatabaseType::MongoDb, text);
        assert_eq!(of("use shop; db.a.find()"), None);
        let some = of("db.a.deleteMany({x: 1})").unwrap();
        assert!(!some.has_dangerous_unbounded_change());
        assert!(
            of("db.a.deleteMany({})")
                .unwrap()
                .has_dangerous_unbounded_change()
        );
        for text in ["db.a.aggregate([{$out: 'b'}])", "db.a.find(x => 1)"] {
            assert!(of(text).unwrap().ambiguity.is_some(), "{text}");
        }
    }
}

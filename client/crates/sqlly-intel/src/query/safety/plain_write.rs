//! Which change is plain enough for a trial run that is rolled back: exactly
//! one INSERT, UPDATE, DELETE or MERGE that calls nothing but the server's own
//! functions and stays inside its database.
//!
//! It decides by what is allowed. What it does not know is refused, and so is
//! everything the read-only screen names ([`read_only_violation`],
//! [`first_side_effect`]).

use super::outside::check_ai_sql;
use super::read_only::{NOT_CALLS, read_only_violation};
use super::side_effects::{MAX_DEPTH, SideEffect, first_side_effect};
use super::statements::{Destination, unit_views};
use crate::query::tokenizer::{Token, TokenKind};
use sqlly_core::{ConnectionKind, DatabaseType};
use sqlly_lang::seclex::View;
use sqlly_lang::sqlmodel::{builtin_type_names_for_server, is_builtin_function_for_server};

const CHANGES: &[&str] = &["DELETE", "INSERT", "MERGE", "UPDATE"];

/// Words of other statements. None of them belongs into a plain change.
const OTHER_STATEMENTS: &[&str] = &[
    "ALTER",
    "BACKUP",
    "BEGIN",
    "CALL",
    "COMMIT",
    "CREATE",
    "DBCC",
    "DECLARE",
    "DENY",
    "DROP",
    "EXEC",
    "EXECUTE",
    "GRANT",
    "RESTORE",
    "REVOKE",
    "ROLLBACK",
    "SAVEPOINT",
    "TRUNCATE",
];

/// The same for SQL Server. Elsewhere they can be ordinary names.
const TSQL_STATEMENTS: &[&str] = &[
    "BREAK",
    "CHECKPOINT",
    "CLOSE",
    "CONTINUE",
    "DEALLOCATE",
    "GO",
    "GOTO",
    "IF",
    "KILL",
    "LINENO",
    "OPEN",
    "PRINT",
    "RAISERROR",
    "RECONFIGURE",
    "RETURN",
    "SHUTDOWN",
    "THROW",
    "USE",
    "WAITFOR",
    "WHILE",
];

/// SQLite's own functions that load code.
const SQLITE_LOADS: &[&str] = &["FTS3_TOKENIZER", "LOAD_EXTENSION"];

/// Why `sql` is not a plain change on `db`, or `None` if it is one.
pub fn plain_write_violation(db: DatabaseType, sql: &str) -> Option<String> {
    if !super::classify::is_single_statement_for(db, sql) {
        return Some("it is not exactly one statement".into());
    }
    if let Some(found) = read_only_violation(db, sql) {
        return Some(format!("it uses {}", found.name));
    }
    if check_ai_sql(db, false, sql).is_err() {
        return Some("it reaches outside the database".into());
    }
    let units = unit_views(sql, Destination::Engine(db));
    if units.is_empty() {
        return Some("it is empty".into());
    }
    units.iter().find_map(|unit| {
        unit.views.views.iter().find_map(|view| {
            let acts = first_side_effect(&unit.unit.text, view, Destination::Engine(db), MAX_DEPTH);
            if let Some(SideEffect::Verb(found) | SideEffect::Function(found)) = acts {
                return Some(format!("it uses {}", found.name));
            }
            not_plain(db, view)
        })
    })
}

fn is_word(token: &Token<'_>) -> bool {
    matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword)
}

fn is(token: &Token<'_>, words: &[&str]) -> bool {
    is_word(token)
        && words
            .iter()
            .any(|word| token.text.eq_ignore_ascii_case(word))
}

fn not_plain(db: DatabaseType, view: &View) -> Option<String> {
    let all = view.tokens();
    let tokens: Vec<&Token<'_>> = all
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();
    let uses = |token: &Token<'_>| Some(format!("it uses {}", token.text));
    let Some(lead) = lead(&tokens) else {
        return Some("it does not start with INSERT, UPDATE, DELETE or MERGE".into());
    };
    let merges = is(tokens[lead], &["MERGE"]);
    let tds = db.connection_kind() == ConnectionKind::Tds;
    let (mut updates, mut sets, mut dots) = (0_usize, 0_usize, 0_usize);
    for (at, token) in tokens.iter().enumerate() {
        let before = |words: &[&str]| at.checked_sub(1).is_some_and(|p| is(tokens[p], words));
        // `server.database.schema.table`, and `server.database..table`.
        if token.text == "." {
            dots += 1;
        } else if !(is_word(token) && at > 0 && tokens[at - 1].text == ".") {
            dots = 0;
        }
        if dots > 2 && tds {
            return Some("it names a table with four parts".into());
        }
        let other = is(token, OTHER_STATEMENTS)
            || (tds
                && ((is(token, TSQL_STATEMENTS) && !names_hints(&tokens, at))
                    || (is(token, &["STATISTICS"]) && before(&["UPDATE"]))));
        if other {
            return uses(token);
        }
        if db.connection_kind() == ConnectionKind::PostgresWire && locks_rows(&tokens, at) {
            continue;
        }
        if is(token, CHANGES) && at != lead {
            let goes_on = (merges && before(&["THEN"])) || before(&["DO"]);
            if !goes_on {
                return Some(format!("it holds a second change ({})", token.text));
            }
        }
        updates += usize::from(is(token, &["UPDATE"]));
        if is(token, &["SET"]) {
            sets += 1;
            if sets > updates {
                return uses(token);
            }
        }
        if token.text == "(" && at > 0 && calls_unknown(db, &tokens, lead, at - 1) {
            return Some(format!(
                "it calls {}, which is not one of the database's own functions known to SQLly",
                tokens[at - 1].text
            ));
        }
    }
    None
}

/// Whether the word at `at` is the `UPDATE` of `FOR UPDATE` or
/// `FOR NO KEY UPDATE`, with which a query locks the rows it reads.
fn locks_rows(tokens: &[&Token<'_>], at: usize) -> bool {
    let ends_with = |words: &[&str]| {
        at.checked_sub(words.len()).is_some_and(|from| {
            tokens[from..at]
                .iter()
                .zip(words)
                .all(|(token, word)| is(token, &[word]))
        })
    };
    is(tokens[at], &["UPDATE"]) && (ends_with(&["FOR"]) || ends_with(&["FOR", "NO", "KEY"]))
}

/// Whether the word at `at` is the `USE` of `OPTION (USE HINT ('…'))`.
fn names_hints(tokens: &[&Token<'_>], at: usize) -> bool {
    is(tokens[at], &["USE"])
        && at > 0
        && matches!(tokens[at - 1].text, "(" | ",")
        && tokens.get(at + 1).is_some_and(|next| is(next, &["HINT"]))
}

/// Where the change starts, after the queries that a WITH names.
fn lead(tokens: &[&Token<'_>]) -> Option<usize> {
    if is(tokens.first()?, CHANGES) {
        return Some(0);
    }
    if !is(tokens[0], &["WITH"]) {
        return None;
    }
    let mut depth = 0_usize;
    for (at, token) in tokens.iter().enumerate() {
        match token.text {
            "(" => depth += 1,
            ")" => depth = depth.checked_sub(1)?,
            _ if depth == 0 && is(token, CHANGES) => return Some(at),
            _ if depth == 0 && is(token, &["SELECT", "VALUES", "TABLE"]) => return None,
            _ => {}
        }
    }
    None
}

/// Whether the word at `at`, which stands before a parenthesis, may be a
/// function that is not the server's own.
fn calls_unknown(db: DatabaseType, tokens: &[&Token<'_>], lead: usize, at: usize) -> bool {
    let token = tokens[at];
    let tds = db.connection_kind() == ConnectionKind::Tds;
    if !is_word(token) {
        let plain = |c: char| "(),=<>+-*/%|&^~!:;@".contains(c);
        return !(token.kind == TokenKind::Number || token.text.chars().all(plain));
    }
    let previous = at.checked_sub(1).map(|p| tokens[p]);
    let after = |words: &[&str]| previous.is_some_and(|t| is(t, words));
    // The columns of the table that is written: `INSERT INTO a.b (…)`.
    let mut first = at;
    while first >= 2 && tokens[first - 1].text == "." {
        first -= if is_word(tokens[first - 2]) { 2 } else { 1 };
    }
    let target = first > lead
        && is(tokens[lead], &["INSERT"])
        && (first == lead + 1 || is(tokens[first - 1], &["INTO"]))
        && first <= lead + 7;
    let named = after(&["AS", "RECURSIVE"]) || (at == 1 && after(&["WITH"]));
    let a_type = previous.is_some_and(|t| t.text == "::" || t.text == ":")
        && builtin_type_names_for_server(db)
            .iter()
            .any(|own| own.eq_ignore_ascii_case(token.text));
    if target || named || a_type {
        return false;
    }
    if previous.is_some_and(|t| t.text == ".") {
        return true;
    }
    let reserved = is(token, NOT_CALLS)
        || is(token, &["GROUP", "INTO", "SET", "SOME", "VALUES", "WITH"])
        || (is(token, &["LIMIT", "USING"]) && (!tds || is(tokens[lead], &["MERGE"])))
        || (is(token, &["INSERT"]) && after(&["THEN"]))
        || (is(token, &["CONFLICT"]) && after(&["ON"]) && is(tokens[lead], &["INSERT"]))
        || (is(token, &["FILTER"]) && previous.is_some_and(|t| t.text == ")"))
        || (is(token, &["MATERIALIZED"]) && after(&["AS", "NOT"]))
        || (is(token, &["TOP", "OPTION"]) && tds)
        || (is(token, &["HINT"]) && tds && after(&["USE"]))
        || (is(token, &["APPLY"]) && tds && after(&["CROSS", "OUTER"]))
        || (is(token, &["LATERAL"]) && db.connection_kind() == ConnectionKind::PostgresWire);
    if reserved {
        return false;
    }
    if db.connection_kind() == ConnectionKind::SqliteFile && is(token, SQLITE_LOADS) {
        return true;
    }
    let is_type = builtin_type_names_for_server(db)
        .iter()
        .any(|own| own.eq_ignore_ascii_case(token.text));
    !(is_builtin_function_for_server(db, token.text) || is_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_change_is_one_known_change() {
        for db in [
            DatabaseType::Postgres,
            DatabaseType::SqlServer,
            DatabaseType::Sqlite,
        ] {
            for sql in [
                "INSERT INTO t (a) VALUES (1)",
                "UPDATE t SET a = COALESCE(b, 1) WHERE id = 2",
                "DELETE FROM t WHERE id IN (1, 2)",
                "WITH x (id) AS (SELECT id FROM u) DELETE FROM t WHERE id IN (SELECT id FROM x)",
            ] {
                assert_eq!(plain_write_violation(db, sql), None, "{db:?} {sql}");
            }
            for sql in [
                "",
                "SELECT 1",
                "DELETE FROM t; DELETE FROM u",
                "CALL own_procedure()",
                "DROP TABLE t",
            ] {
                assert!(plain_write_violation(db, sql).is_some(), "{db:?} {sql}");
            }
        }
    }
}

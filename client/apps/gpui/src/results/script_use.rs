//! In which database a script reads its rows. The server reports a change only
//! when the whole script is over, and none if it ends where it began, so the
//! text has to say it.

use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind, split_statements};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

use super::ResultsView;

#[derive(Debug, PartialEq, Eq)]
enum ReadsIn {
    /// The database the run began in.
    Same,
    /// Every `USE` comes before the first rows; this is the last one.
    Database(String),
    /// A `USE` comes after a statement that can return rows, or is hidden in
    /// dynamic SQL.
    Unknown,
}

/// Statements before a `USE` that return no rows. Any other may.
const QUIET: [&str; 14] = [
    "set",
    "declare",
    "use",
    "print",
    "drop",
    "create",
    "alter",
    "truncate",
    "grant",
    "revoke",
    "commit",
    "rollback",
    "raiserror",
    "waitfor",
];

/// Inside any of them, rows may be read after all.
const READS: [&str; 5] = ["select", "exec", "execute", "with", "call"];

fn is_one_of(token: &Token<'_>, words: &[&str]) -> bool {
    matches!(token.kind, TokenKind::Keyword | TokenKind::Ident(_))
        && !token.ident_quoted()
        && words
            .iter()
            .any(|word| token.text.eq_ignore_ascii_case(word))
}

fn mentions_use(text: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|word| word.eq_ignore_ascii_case("use"))
}

/// What the names after `USE` do to the database that a connection holds. In
/// doubt nobody knows: a name is never made up.
fn change_by(db: DatabaseType, after: &[Token<'_>]) -> ReadsIn {
    let is = |at: usize, words: &[&str]| after.get(at).is_some_and(|t| is_one_of(t, words));
    let named = after.get(1).is_some_and(Token::is_word);
    let folds = db == DatabaseType::Snowflake;
    let kinds: &[&str] = match db {
        DatabaseType::Snowflake => &["role", "warehouse", "secondary", "database", "schema"],
        DatabaseType::Databricks => &["catalog", "database", "schema", "namespace"],
        _ => &[],
    };
    let kind = if named && is(0, kinds) {
        after[0].text.to_ascii_lowercase()
    } else {
        String::new()
    };
    if matches!(kind.as_str(), "role" | "warehouse" | "secondary") {
        return ReadsIn::Same;
    }
    let mut names = Vec::new();
    let mut at = usize::from(!kind.is_empty());
    while let Some(name) = after.get(at).filter(|t| t.is_word()) {
        names.push(if folds && !name.ident_quoted() {
            name.text.to_uppercase()
        } else {
            name.ident_text().into_owned()
        });
        at += 1;
        if after.get(at).is_none_or(|t| t.kind != TokenKind::Dot) {
            break;
        }
        at += 1;
    }
    if after.get(at).is_some_and(|t| t.kind == TokenKind::LParen) {
        // `USE IDENTIFIER(…)`
        return ReadsIn::Unknown;
    }
    match (db, kind.as_str(), names.as_slice()) {
        (DatabaseType::Snowflake, "schema", [_]) => ReadsIn::Same,
        (DatabaseType::Snowflake, "schema" | "", [database, _]) => {
            ReadsIn::Database(database.clone())
        }
        // The connection holds the catalog.
        (DatabaseType::Databricks, "catalog", [catalog]) => ReadsIn::Database(catalog.clone()),
        (DatabaseType::Databricks, "catalog", _) => ReadsIn::Unknown,
        (DatabaseType::Databricks, _, [_]) => ReadsIn::Same,
        (DatabaseType::Databricks, _, [catalog, _]) => ReadsIn::Database(catalog.clone()),
        // A schema or an attached file.
        (DatabaseType::DuckDb, _, [name]) if name.eq_ignore_ascii_case("main") => ReadsIn::Same,
        (DatabaseType::DuckDb, ..) => ReadsIn::Unknown,
        (_, _, [database]) => ReadsIn::Database(database.clone()),
        _ => ReadsIn::Unknown,
    }
}

fn reads_in(sql: &str, db: DatabaseType) -> ReadsIn {
    let databricks = db == DatabaseType::Databricks;
    if !mentions_use(sql) && !databricks {
        return ReadsIn::Same;
    }
    let dialect = db.family();
    let mut database = None;
    let (mut rows, mut runs_text, mut use_in_text) = (false, false, false);
    for statement in split_statements(sql, dialect) {
        let mut tokens = StrictLexer::tokenize(statement.text, dialect);
        tokens.retain(|t| !matches!(t.kind, TokenKind::Comment(_) | TokenKind::Whitespace));
        let is = |at: usize, words: &[&str]| tokens.get(at).is_some_and(|t| is_one_of(t, words));
        let begins_transaction = is(0, &["begin"]) && is(1, &["tran", "transaction"]);
        let quiet = is(0, &QUIET) || begins_transaction || (tokens.len() == 1 && is(0, &["go"]));
        // SQL Server calls a procedure without EXEC at the start of a batch.
        let calls = tokens
            .first()
            .is_some_and(|t| matches!(t.kind, TokenKind::Ident(_)));
        runs_text |= calls && !quiet && dialect == Dialect::SqlServer;
        let mut depth = 0usize;
        for (at, token) in tokens.iter().enumerate() {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                TokenKind::StringLit(_) => use_in_text |= mentions_use(token.text),
                _ => {}
            }
            runs_text |= is(at, &["exec", "execute", "prepare"]);
            // Not `USE INDEX (…)`, `OPTION (USE HINT (…))` or a column.
            let named = tokens.get(at + 1).is_some_and(Token::is_word);
            let is_use = depth == 0
                && is(at, &["use"])
                && if at == 0 {
                    tokens.len() > 1
                } else {
                    named && matches!(dialect, Dialect::SqlServer | Dialect::MySql)
                }
                && !is(at + 1, &["index", "key", "hint", "plan"]);
            let sets_catalog = databricks && at == 0 && is(0, &["set"]) && is(1, &["catalog"]);
            if is_use || sets_catalog {
                match change_by(db, &tokens[at + 1..]) {
                    ReadsIn::Same => {}
                    ReadsIn::Database(name) if !rows => database = Some(name),
                    _ => return ReadsIn::Unknown,
                }
            }
            rows |= at == 0 && !quiet || is(at, &READS);
        }
    }
    if runs_text && use_in_text {
        return ReadsIn::Unknown;
    }
    database.map_or(ReadsIn::Same, ReadsIn::Database)
}

impl ResultsView {
    fn reads_in(&self) -> ReadsIn {
        match (&self.query_sql, self.source_db_type) {
            (Some(sql), Some(db)) => reads_in(sql, db),
            _ => ReadsIn::Same,
        }
    }

    /// Whether these rows may be from another database than the one the
    /// script ended in.
    pub(crate) fn rows_read_before_use(&self) -> bool {
        self.reads_in() == ReadsIn::Unknown
    }

    /// `USE a; SELECT …`: the rows are from `a`, whether or not the server
    /// says so.
    pub(super) fn note_use_before_rows(&mut self) {
        let ReadsIn::Database(name) = self.reads_in() else {
            return;
        };
        let began_in = self.rows_from_database();
        if !began_in.is_some_and(|began| began.eq_ignore_ascii_case(&name)) {
            self.note_rows_database(name);
        }
    }

    fn rows_from_database(&self) -> Option<&str> {
        self.fk_label_profile.as_ref()?.database.as_deref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_use_counts_where_it_stands() {
        let to = |name: &str| ReadsIn::Database(name.into());
        for (sql, expected) in [
            ("SELECT a FROM t", ReadsIn::Same),
            ("SELECT a FROM t -- use hr", ReadsIn::Same),
            ("SELECT 'please use it' AS a FROM t", ReadsIn::Same),
            ("SELECT a FROM t OPTION (USE HINT('x'))", ReadsIn::Same),
            ("USE hr", to("hr")),
            ("USE hr; SELECT a FROM t", to("hr")),
            ("USE hr\nSELECT a FROM t", to("hr")),
            ("USE [my db];\nGO\nSELECT a FROM t", to("my db")),
            (
                "-- head\nSET NOCOUNT ON;\nDECLARE @a int = 1;\nUSE a;\nUSE hr;\nGO\nSELECT a FROM t",
                to("hr"),
            ),
            ("SET NOCOUNT ON\nUSE hr\nSELECT a FROM t", to("hr")),
            ("BEGIN TRAN; USE hr; SELECT a FROM t", to("hr")),
            ("SELECT a FROM t; USE hr", ReadsIn::Unknown),
            ("SELECT a FROM t\nUSE hr", ReadsIn::Unknown),
            ("SET NOCOUNT ON SELECT a FROM t USE hr", ReadsIn::Unknown),
            ("USE hr; SELECT a FROM t; USE sales", ReadsIn::Unknown),
            (
                "SELECT a FROM t\nGO\nUSE hr\nGO\nSELECT a FROM t",
                ReadsIn::Unknown,
            ),
            ("EXEC p; USE hr", ReadsIn::Unknown),
            ("IF 1 = 1 USE hr; SELECT a FROM t", ReadsIn::Unknown),
            ("EXEC('USE hr; SELECT a FROM t')", ReadsIn::Unknown),
            ("sp_executesql N'USE hr; SELECT a FROM t'", ReadsIn::Unknown),
            ("PRINT 'use it'\nGO\nSELECT a FROM t", ReadsIn::Same),
            (
                "DECLARE @s nvarchar(99) = N'USE hr; SELECT a FROM t'; EXEC(@s)",
                ReadsIn::Unknown,
            ),
        ] {
            assert_eq!(reads_in(sql, DatabaseType::SqlServer), expected, "{sql}");
        }
        let index = "SELECT a FROM t USE INDEX (i)";
        assert_eq!(reads_in(index, DatabaseType::MySql), ReadsIn::Same);
        let after = "SELECT a FROM t; USE hr;";
        assert_eq!(reads_in(after, DatabaseType::MySql), ReadsIn::Unknown);
        let column = "SELECT use FROM t";
        assert_eq!(reads_in(column, DatabaseType::Postgres), ReadsIn::Same);
    }

    #[test]
    fn a_use_means_what_its_engine_says() {
        use DatabaseType::{Databricks, DuckDb, MySql, Snowflake};
        let to = |name: &str| ReadsIn::Database(name.into());
        for (db, change, expected) in [
            (Snowflake, "USE x", to("X")),
            (Snowflake, "USE \"x y\"", to("x y")),
            (Snowflake, "USE DATABASE x", to("X")),
            (Snowflake, "USE SCHEMA a.b", to("A")),
            (Snowflake, "USE a.b", to("A")),
            (Snowflake, "USE SCHEMA b", ReadsIn::Same),
            (Snowflake, "USE ROLE x", ReadsIn::Same),
            (Snowflake, "USE WAREHOUSE x", ReadsIn::Same),
            (Snowflake, "USE SECONDARY ROLES ALL", ReadsIn::Same),
            (Snowflake, "USE IDENTIFIER('x')", ReadsIn::Unknown),
            (Snowflake, "USE a.b.c", ReadsIn::Unknown),
            (Databricks, "USE CATALOG x", to("x")),
            (Databricks, "SET CATALOG x", to("x")),
            (Databricks, "USE a.b", to("a")),
            (Databricks, "USE SCHEMA a.b", to("a")),
            (Databricks, "USE x", ReadsIn::Same),
            (Databricks, "USE SCHEMA x", ReadsIn::Same),
            (Databricks, "USE DATABASE x", ReadsIn::Same),
            (Databricks, "SET x = 1", ReadsIn::Same),
            (DuckDb, "USE main", ReadsIn::Same),
            (DuckDb, "USE attached", ReadsIn::Unknown),
            (MySql, "USE role", to("role")),
        ] {
            let sql = format!("{change};\nSELECT a FROM t");
            assert_eq!(reads_in(&sql, db), expected, "{db:?}: {change}");
            // After the rows, only one that changes nothing leaves them alone.
            let sql = format!("SELECT a FROM t;\n{change}");
            let after = if expected == ReadsIn::Same {
                ReadsIn::Same
            } else {
                ReadsIn::Unknown
            };
            assert_eq!(reads_in(&sql, db), after, "{db:?}: then {change}");
        }
    }
}

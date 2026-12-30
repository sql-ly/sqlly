//! Reads one UPDATE or DELETE into the parts the preview and the run need,
//! and refuses, by name, every shape whose rows SQLLY could not predict.
//!
//! The text is lexed under every reading the destination engine could apply
//! (`sqlly_lang::seclex`). When two readings disagree about what is code the
//! statement is refused: the reviewer and the server might not read the same
//! thing. The approved text itself is never rewritten; only the preview's
//! SELECT is built from its parts.

use sqlly_core::{ConnectionKind, DatabaseType};
use sqlly_intel::query::safety::{find_dangerous_artifact_for, is_single_statement_for};
use sqlly_lang::{
    seclex,
    tokenizer::{Token, TokenKind},
};

use super::row_function::{self, Field};
use super::{ChangeError, ChangeResult, Source, refuse};
use crate::masking::{is_followed_function, same_name};

/// Longest statement accepted.
const MAX_SQL_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementKind {
    Update,
    Delete,
}

/// The result column of [`Source::query`], a name no mask would be written for.
pub(super) const TRACED_NAME: &str = "sqlly_new_value";

/// `column = expression` from the SET list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub reads: Reads,
    /// Column name with its quotes removed.
    pub column: String,
    pub expression: String,
    /// The value is only known when the statement runs (`now()`, `newid()`).
    pub decided_at_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeStatement {
    pub kind: StatementKind,
    /// The statement as it will be sent: trimmed, without a trailing `;`.
    pub sql: String,
    /// Table name as written, for reuse in FROM.
    pub table_sql: String,
    /// The name's parts with quotes removed, `[schema, table]` or `[table]`.
    pub table_parts: Vec<String>,
    pub alias_sql: Option<String>,
    pub assignments: Vec<Assignment>,
    pub where_sql: String,
    /// The WHERE clause depends on the time, the user or chance.
    pub filter_decided_at_run: bool,
    /// Every function called, by its name without schema or quotes.
    pub calls: Vec<String>,
    /// On PostgreSQL, every name after a dot that may be a call as well.
    pub fields: Vec<Field>,
}

pub(super) fn unsupported(what: &str) -> ChangeError {
    refuse(
        "services.data_change.errors.statement_part",
        format!(
            "A change request cannot contain {what}: SQLLY could not show exactly which rows it changes"
        ),
    )
    .with_arg("part", what)
}

fn shape() -> ChangeError {
    refuse(
        "services.data_change.errors.statement_shape",
        "A change request is one UPDATE or DELETE on one table, with a WHERE clause",
    )
}

/// Words that start another statement or a clause that changes which rows are
/// hit, refused outside parentheses.
const TOP_LEVEL_REFUSED: &[&str] = &[
    "ALTER",
    "COMMIT",
    "CREATE",
    "DECLARE",
    "DELETE",
    "DROP",
    "EXCEPT",
    "EXEC",
    "EXECUTE",
    "FETCH",
    "FROM",
    "GRANT",
    "GROUP",
    "HAVING",
    "INSERT",
    "INTERSECT",
    "INTO",
    "JOIN",
    "LIMIT",
    "LOCK",
    "MERGE",
    "OFFSET",
    "ORDER",
    "OUTPUT",
    "PIVOT",
    "REPLACE",
    "RETURNING",
    "REVOKE",
    "ROLLBACK",
    "SAVEPOINT",
    "SELECT",
    "SET",
    "TRUNCATE",
    "UNION",
    "UNPIVOT",
    "UPDATE",
    "USING",
    "VALUES",
    "WHERE",
    "WITH",
];

/// T-SQL runs statements without a separator, so there these count too.
/// Elsewhere they are ordinary column names.
const TSQL_REFUSED: &[&str] = &[
    "ADD",
    "ANALYZE",
    "ATTACH",
    "BACKUP",
    "BEGIN",
    "BREAK",
    "BULK",
    "CALL",
    "CHECKPOINT",
    "CLOSE",
    "CONTINUE",
    "COPY",
    "CURSOR",
    "DBCC",
    "DEALLOCATE",
    "DENY",
    "DETACH",
    "DISABLE",
    "DO",
    "ENABLE",
    "EXPLAIN",
    "GO",
    "GOTO",
    "KILL",
    "LOAD",
    "MOVE",
    "OPEN",
    "OPTION",
    "PRAGMA",
    "PRINT",
    "RAISERROR",
    "READTEXT",
    "RECEIVE",
    "RECONFIGURE",
    "RESTORE",
    "RETURN",
    "REVERT",
    "SAVE",
    "SEND",
    "SETUSER",
    "SHUTDOWN",
    "START",
    "THROW",
    "TRAN",
    "TRANSACTION",
    "UPDATETEXT",
    "USE",
    "VACUUM",
    "WAITFOR",
    "WHILE",
    "WRITETEXT",
];

/// Clauses that pick some of the rows a subquery finds. Which ones can differ
/// each time it is read.
/// `OVER` ranks rows, and `DISTINCT ON` keeps one of several: both settle ties
/// however they like.
const PICKS_ROWS: &[&str] = &[
    "FETCH",
    "LIMIT",
    "OFFSET",
    "OVER",
    "SAMPLE",
    "TABLESAMPLE",
    "TOP",
];

/// Verbs refused at any depth: PostgreSQL runs data changes inside `WITH`.
const NESTED_REFUSED: &[&str] = &[
    "COMMIT", "DELETE", "EXEC", "EXECUTE", "INSERT", "INTO", "MERGE", "ROLLBACK", "TRUNCATE",
    "UPDATE",
];

/// Functions that act rather than compute, or depend on earlier statements in
/// a session. Previewing one could itself change something.
const SIDE_EFFECTS: &[&str] = &[
    "BENCHMARK",
    "CURRVAL",
    "DBLINK",
    "DBLINK_CONNECT",
    "DBLINK_CONNECT_U",
    "DBLINK_EXEC",
    "DBLINK_OPEN",
    "DBLINK_SEND_QUERY",
    "GET_LOCK",
    "IDENT_CURRENT",
    "LAST_INSERT_ID",
    "LAST_INSERT_ROWID",
    "LASTVAL",
    "LO_UNLINK",
    "NEXTVAL",
    "OPENDATASOURCE",
    "OPENQUERY",
    "OPENROWSET",
    "PG_ADVISORY_LOCK",
    "PG_ADVISORY_LOCK_SHARED",
    "PG_CANCEL_BACKEND",
    "PG_LOGICAL_EMIT_MESSAGE",
    "PG_NOTIFY",
    "PG_PROMOTE",
    "PG_RELOAD_CONF",
    "PG_ROTATE_LOGFILE",
    "PG_SLEEP",
    "PG_SLEEP_FOR",
    "PG_SLEEP_UNTIL",
    "PG_SWITCH_WAL",
    "PG_TERMINATE_BACKEND",
    "PG_TRY_ADVISORY_LOCK",
    "PG_TRY_ADVISORY_LOCK_SHARED",
    "RELEASE_ALL_LOCKS",
    "RELEASE_LOCK",
    "ROW_COUNT",
    "SCOPE_IDENTITY",
    "SET_CONFIG",
    "SETVAL",
    "SLEEP",
    "TOTAL_CHANGES",
    "CHANGES",
];

/// Values that differ from one moment, person or call to the next.
const DECIDED_AT_RUN: &[&str] = &[
    "APP_NAME",
    "CLOCK_TIMESTAMP",
    "CURDATE",
    "CURRENT_CATALOG",
    "CURRENT_DATE",
    "CURRENT_ROLE",
    "CURRENT_SCHEMA",
    "CURRENT_SETTING",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_TIMEZONE",
    "CURRENT_USER",
    "CURTIME",
    "GEN_RANDOM_BYTES",
    "GEN_RANDOM_UUID",
    "GETDATE",
    "GETUTCDATE",
    "GET_CURRENT_TIMESTAMP",
    "HOST_NAME",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "NEWID",
    "NEWSEQUENTIALID",
    "NOW",
    "ORIGINAL_LOGIN",
    "RAND",
    "RANDOM",
    "RANDOMBLOB",
    "RANDOM_BYTES",
    "SESSION_CONTEXT",
    "SESSION_USER",
    "STATEMENT_TIMESTAMP",
    "SUSER_NAME",
    "SUSER_SNAME",
    "SYSDATE",
    "SYSDATETIME",
    "SYSDATETIMEOFFSET",
    "SYSTEM_USER",
    "SYSUTCDATETIME",
    "TIMEOFDAY",
    "TODAY",
    "TRANSACTION_TIMESTAMP",
    "UNIX_TIMESTAMP",
    "USER",
    "USER_NAME",
    "UTC_DATE",
    "UTC_TIME",
    "UTC_TIMESTAMP",
    "UUID",
    "UUID_SHORT",
    "UUIDV4",
    "UUIDV7",
    "UUID_GENERATE_V1",
    "UUID_GENERATE_V4",
];

/// Those of them that are written without parentheses.
const WITHOUT_PARENTHESES: &[&str] = &[
    "CURRENT_CATALOG",
    "CURRENT_DATE",
    "CURRENT_ROLE",
    "CURRENT_SCHEMA",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "SESSION_USER",
    "SYSTEM_USER",
    "UTC_DATE",
    "UTC_TIME",
    "UTC_TIMESTAMP",
];

/// String values several engines turn into the current time.
const CLOCK_LITERALS: &[&str] = &["now", "today", "tomorrow", "yesterday"];

struct Reader<'a> {
    sql: &'a str,
    tokens: Vec<Token<'a>>,
    at: usize,
    /// PostgreSQL lower-cases names written without quotes.
    fold: bool,
    wire: ConnectionKind,
    /// A bare carriage return ends a `--` comment.
    cr_ends_line: bool,
}

impl<'a> Reader<'a> {
    fn peek(&self) -> Option<&Token<'a>> {
        self.tokens.get(self.at)
    }

    fn word(&self, offset: usize) -> Option<String> {
        self.tokens.get(self.at + offset).and_then(bare_word)
    }

    fn is_word(&self, word: &str) -> bool {
        self.word(0).is_some_and(|w| w == word)
    }

    fn is_symbol(&self, offset: usize, symbol: &str) -> bool {
        self.tokens
            .get(self.at + offset)
            .is_some_and(|t| t.kind == TokenKind::Symbol && t.text == symbol)
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let hit = self.is_word(word);
        self.at += usize::from(hit);
        hit
    }

    fn eat_symbol(&mut self, symbol: &str) -> bool {
        let hit = self.is_symbol(0, symbol);
        self.at += usize::from(hit);
        hit
    }

    /// One identifier: its spelling and its name without quotes.
    fn identifier(&mut self) -> ChangeResult<(std::ops::Range<usize>, String)> {
        let token = self.peek().ok_or_else(shape)?;
        if !matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword) {
            return Err(shape());
        }
        let span = token.start..token.end;
        let quoted = token.text.starts_with('[');
        let name = if quoted {
            unquote(&self.sql[span.clone()]).ok_or_else(shape)?
        } else if self.fold {
            self.sql[span.clone()].to_ascii_lowercase()
        } else {
            self.sql[span.clone()].to_string()
        };
        self.at += 1;
        Ok((span, name))
    }

    fn refuses(&self, word: &str) -> bool {
        TOP_LEVEL_REFUSED.contains(&word)
            || (self.wire == ConnectionKind::Tds && TSQL_REFUSED.contains(&word))
    }

    /// The text from token `from` up to, not including, token `to`.
    fn slice(&self, from: usize, to: usize) -> ChangeResult<String> {
        if from >= to {
            return Err(shape());
        }
        let (mut start, mut end) = (self.tokens[from].start, self.tokens[to - 1].end);
        // Where `[` quotes no name it is no token, but `['a']` and `tags[1]`
        // begin and end with one.
        let mut depth = 0usize;
        for i in from..=to {
            let gap_start = i.checked_sub(1).map_or(0, |i| self.tokens[i].end);
            let gap_end = self.tokens.get(i).map_or(self.sql.len(), |t| t.start);
            for (at, bracket) in brackets(&self.sql[gap_start..gap_end], self.cr_ends_line) {
                let at = gap_start + at;
                // Only a part of the brackets is in this expression, as in
                // `[1, b = 3]`: it would not be what the server runs.
                let split = || unsupported("[ … , … ]");
                if bracket == '[' && i < to {
                    depth += 1;
                    start = start.min(at);
                } else if bracket == ']' && i > from {
                    depth = depth.checked_sub(1).ok_or_else(split)?;
                    end = end.max(at + 1);
                } else {
                    return Err(split());
                }
            }
        }
        if depth != 0 {
            return Err(unsupported("[ … , … ]"));
        }
        Ok(self.sql[start..end].to_string())
    }
}

/// The square brackets in the text between two tokens, outside comments.
pub(super) fn brackets(gap: &str, cr_ends_line: bool) -> Vec<(usize, char)> {
    let mut found = Vec::new();
    let mut at = 0;
    let mut nested = 0usize;
    while let Some(c) = gap[at..].chars().next() {
        let rest = &gap[at..];
        if rest.starts_with("/*") {
            nested += 1;
            at += 2;
        } else if nested > 0 && rest.starts_with("*/") {
            nested -= 1;
            at += 2;
        } else if nested == 0 && (rest.starts_with("--") || c == '#') {
            let ends = |c: char| c == '\n' || cr_ends_line && c == '\r';
            at += rest.find(ends).unwrap_or(rest.len());
        } else {
            if nested == 0 && matches!(c, '[' | ']') {
                found.push((at, c));
            }
            at += c.len_utf8();
        }
    }
    found
}

/// Upper-cased keyword or unquoted identifier.
fn bare_word(token: &Token<'_>) -> Option<String> {
    (matches!(token.kind, TokenKind::Identifier | TokenKind::Keyword)
        && !token.text.starts_with('['))
    .then(|| token.text.to_ascii_uppercase())
}

/// The function called at token `i`, whether or not its name is quoted.
fn called(sql: &str, tokens: &[Token<'_>], i: usize) -> Option<String> {
    let token = &tokens[i];
    if !tokens.get(i + 1).is_some_and(|t| t.text == "(") {
        return None;
    }
    bare_word(token).or_else(|| {
        (token.kind == TokenKind::Identifier && token.text.starts_with('['))
            .then(|| unquote(&sql[token.start..token.end]))
            .flatten()
            .map(|name| name.to_ascii_uppercase())
    })
}

/// Whether the engine's own function `name` answers differently each time.
pub(super) fn is_known_volatile(name: &str) -> bool {
    DECIDED_AT_RUN.contains(&name.to_ascii_uppercase().as_str())
}

/// Removes one layer of `"…"`, `` `…` `` or `[…]` quoting.
fn unquote(text: &str) -> Option<String> {
    let mut chars = text.chars();
    let close = match chars.next()? {
        '[' => ']',
        quote @ ('"' | '`') => quote,
        _ => return None,
    };
    let inner = chars.as_str().strip_suffix(close)?;
    Some(inner.replace(&format!("{close}{close}"), &close.to_string()))
}

/// Control, text-direction and zero-width characters: with these a reviewer
/// can be shown something other than what the server reads.
pub fn hides_text(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        || matches!(c,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}'
            | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FEFF}' | '\u{FFA0}' | '\u{E0000}'..='\u{E0FFF}')
}

/// `text` with every character replaced that hides text or acts on a terminal.
/// A carriage return on its own would let the rest cover the start of a line.
pub fn visible(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace(|c| c == '\r' || hides_text(c), "\u{FFFD}")
}

/// Parses `sql` as a change request's statement for `db`.
pub fn parse_change(db: DatabaseType, sql: &str) -> ChangeResult<ChangeStatement> {
    let sql = sql.trim();
    let sql = sql.strip_suffix(';').unwrap_or(sql).trim_end();
    if sql.is_empty() {
        return Err(shape());
    }
    if sql.len() > MAX_SQL_BYTES {
        return Err(refuse(
            "services.data_change.errors.statement_too_long",
            "The statement is too long for a change request (256 KB is the most)",
        ));
    }
    if sql.chars().any(hides_text) {
        return Err(refuse(
            "services.data_change.errors.hidden_characters",
            "The statement contains invisible characters that change how it looks on screen. Remove them",
        ));
    }
    let views = seclex::views_for(sql, db);
    let ambiguous = views.ambiguity().is_some()
        || views.overflowed
        || views
            .views
            .iter()
            .any(|v| v.shadow != views.views[0].shadow);
    if ambiguous {
        return Err(refuse(
            "services.data_change.errors.ambiguous",
            "Part of this statement means different things under different server settings (usually a backslash or a double quote inside a value). Write it another way",
        ));
    }
    if !is_single_statement_for(db, sql) {
        return Err(shape());
    }
    if let Some(found) = find_dangerous_artifact_for(db, sql) {
        return Err(unsupported(&found.name));
    }

    let shadow = views.primary().shadow.clone();
    let tokens: Vec<Token<'_>> = sqlly_lang::tokenizer::tokenize(&shadow)
        .into_iter()
        .filter(|t| !matches!(t.kind, TokenKind::Whitespace | TokenKind::Comment))
        .collect();
    let kind_of_wire = db.connection_kind();
    // PostgreSQL reads escapes inside `U&"…"`; SQLLY would look for a column
    // or function spelled with the backslashes.
    if kind_of_wire == ConnectionKind::PostgresWire
        && tokens.windows(3).any(|t| {
            t[0].text.eq_ignore_ascii_case("u")
                && t[1].text == "&"
                && t[0].end == t[1].start
                && t[1].end == t[2].start
                && sql[t[2].start..].starts_with('"')
        })
    {
        return Err(unsupported("U&\"…\""));
    }
    // MySQL runs what is in `/*! … */`, and a part of it would not run alone.
    let first = tokens.first().map_or(0, |t| t.start);
    let last = tokens.last().map_or(sql.len(), |t| t.end);
    let between = tokens.windows(2).map(|t| &sql[t[0].end..t[1].start]);
    if kind_of_wire == ConnectionKind::MySqlWire
        && between.chain([&sql[..first], &sql[last..]]).any(|gap| {
            ["/*!", "/*M!", "/*m!", "/*T!"]
                .iter()
                .any(|own| gap.contains(own))
        })
    {
        return Err(unsupported("/*! … */"));
    }
    let verb = tokens.first().and_then(bare_word);
    if !matches!(verb.as_deref(), Some("UPDATE" | "DELETE" | "WITH")) {
        return Err(shape());
    }
    check_words(sql, &tokens, kind_of_wire)?;
    let calls: Vec<String> = (0..tokens.len())
        .filter_map(|i| called(sql, &tokens, i))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    // As `seclex` reads it.
    let cr_ends_line = kind_of_wire == ConnectionKind::DuckDbFile
        || kind_of_wire == ConnectionKind::PostgresWire && db != DatabaseType::CockroachDb;
    let fields = if kind_of_wire == ConnectionKind::PostgresWire {
        row_function::fields(sql, &tokens, cr_ends_line)
    } else {
        Vec::new()
    };

    let mut reader = Reader {
        sql,
        tokens,
        at: 0,
        fold: kind_of_wire == ConnectionKind::PostgresWire,
        wire: kind_of_wire,
        cr_ends_line,
    };
    let kind = if reader.eat_word("UPDATE") {
        StatementKind::Update
    } else if reader.eat_word("DELETE") {
        let from = reader.eat_word("FROM");
        if !from && kind_of_wire != ConnectionKind::Tds {
            return Err(shape());
        }
        StatementKind::Delete
    } else {
        return Err(shape());
    };
    for modifier in [
        "TOP",
        "ONLY",
        "IGNORE",
        "LOW_PRIORITY",
        "QUICK",
        "OR",
        "STATISTICS",
    ] {
        // `UPDATE only SET …` could name a table; the engine reads it as the
        // modifier too unless SET or WHERE follows.
        if reader.is_word(modifier) && !matches!(reader.word(1).as_deref(), Some("SET" | "WHERE")) {
            return Err(unsupported(modifier));
        }
    }

    let name_from = reader.at;
    let mut table_parts = vec![reader.identifier()?.1];
    while reader.eat_symbol(".") {
        table_parts.push(reader.identifier()?.1);
    }
    if table_parts.len() > 2 {
        return Err(refuse(
            "services.data_change.errors.other_database",
            "Name the table as schema.table. A change request covers the connection's own database only",
        ));
    }
    let table_sql = reader.slice(name_from, reader.at)?;

    let stop = if kind == StatementKind::Update {
        "SET"
    } else {
        "WHERE"
    };
    let mut alias_sql = None;
    let mut alias_name = None;
    if reader.eat_word("AS") || (reader.peek().is_some() && !reader.is_word(stop)) {
        if reader.word(0).is_some_and(|w| reader.refuses(&w)) {
            let word = reader.word(0).unwrap_or_default();
            return Err(unsupported(&word));
        }
        if kind_of_wire == ConnectionKind::Tds {
            // SQL Server only takes an alias through FROM.
            return Err(shape());
        }
        let (span, name) = reader.identifier()?;
        alias_sql = Some(sql[span].to_string());
        alias_name = Some(name);
    }

    let mut assignments: Vec<Assignment> = Vec::new();
    if kind == StatementKind::Update {
        if !reader.eat_word("SET") {
            return Err(next_part_error(&reader));
        }
        loop {
            let assignment = read_assignment(
                &mut reader,
                kind_of_wire,
                &table_parts,
                alias_name.as_deref(),
            )?;
            if assignments
                .iter()
                .any(|a| a.column.eq_ignore_ascii_case(&assignment.column))
            {
                return Err(refuse(
                    "services.data_change.errors.column_twice",
                    format!("The column {} is set twice", assignment.column),
                )
                .with_arg("column", assignment.column));
            }
            assignments.push(assignment);
            if !reader.eat_symbol(",") {
                break;
            }
        }
    }
    if !reader.eat_word("WHERE") {
        return Err(if reader.peek().is_none() {
            refuse(
                "services.data_change.errors.no_where",
                "This statement has no WHERE clause, so it would change every row. A change request needs one",
            )
        } else {
            next_part_error(&reader)
        });
    }
    let where_from = reader.at;
    if reader.is_word("CURRENT") && reader.word(1).as_deref() == Some("OF") {
        return Err(unsupported("CURRENT OF"));
    }
    let end = scan_expression(&reader, where_from, &[])?;
    if end != reader.tokens.len() {
        return Err(shape());
    }
    let where_sql = reader.slice(where_from, end)?;
    let filter = &reader.tokens[where_from..end];
    let filter_decided_at_run = is_decided_at_run(sql, filter, kind_of_wire)
        || filter.iter().enumerate().any(|(i, token)| {
            (i == 0 || filter[i - 1].text != ".")
                && bare_word(token).is_some_and(|w| {
                    PICKS_ROWS.contains(&w.as_str())
                        || (w == "DISTINCT"
                            && filter.get(i + 1).and_then(bare_word).as_deref() == Some("ON"))
                })
        });

    if kind_of_wire == ConnectionKind::MySqlWire {
        refuse_left_to_right(&assignments)?;
    }

    Ok(ChangeStatement {
        kind,
        sql: sql.to_string(),
        table_sql,
        table_parts,
        alias_sql,
        assignments,
        where_sql,
        filter_decided_at_run,
        calls,
        fields,
    })
}

impl ChangeStatement {
    /// Where each new value comes from.
    pub fn sources(&self) -> Vec<Source> {
        let alias = self.alias_sql.as_deref().unwrap_or_default();
        self.assignments
            .iter()
            .map(|a| Source {
                column: a.column.clone(),
                reads: a.reads.names.clone(),
                of_row: a.reads.of_row.clone(),
                query: if a.reads.unclear {
                    Some(String::new())
                } else {
                    a.reads.more.then(|| {
                        format!(
                            "SELECT ({}\n) AS {TRACED_NAME} FROM {} {alias}",
                            a.expression, self.table_sql
                        )
                    })
                },
            })
            .collect()
    }
}

/// What stands where SET or WHERE was expected.
fn next_part_error(reader: &Reader<'_>) -> ChangeError {
    match reader.word(0) {
        Some(word) => unsupported(&word),
        None => shape(),
    }
}

/// Words refused anywhere, session variables and placeholders.
fn check_words(sql: &str, tokens: &[Token<'_>], wire: ConnectionKind) -> ChangeResult<()> {
    for (i, token) in tokens.iter().enumerate() {
        if let Some(name) = called(sql, tokens, i)
            && (SIDE_EFFECTS.contains(&name.as_str())
                || [
                    "DBLINK_",
                    "PG_STAT_RESET",
                    "PG_CREATE_",
                    "PG_DROP_",
                    "PG_BACKUP_",
                ]
                .iter()
                .any(|prefix| name.starts_with(prefix)))
        {
            return Err(unsupported(&name));
        }
        if let Some(word) = bare_word(token) {
            let after_dot = i > 0 && tokens[i - 1].text == ".";
            if i > 0 && !after_dot && NESTED_REFUSED.contains(&word.as_str()) {
                return Err(unsupported(&word));
            }
            if word == "NEXT" && tokens.get(i + 1).and_then(bare_word).as_deref() == Some("VALUE") {
                return Err(unsupported("NEXT VALUE FOR"));
            }
            if word.starts_with('@') {
                return Err(unsupported(token.text));
            }
        }
        let variable = token.kind == TokenKind::Symbol
            && token.text == "@"
            && matches!(wire, ConnectionKind::Tds | ConnectionKind::MySqlWire);
        let placeholder = token.kind == TokenKind::Symbol
            && token.text == "?"
            && wire != ConnectionKind::PostgresWire;
        if variable || placeholder {
            return Err(unsupported(token.text));
        }
    }
    Ok(())
}

fn read_assignment(
    reader: &mut Reader<'_>,
    wire: ConnectionKind,
    table_parts: &[String],
    alias: Option<&str>,
) -> ChangeResult<Assignment> {
    if reader.is_symbol(0, "(") {
        return Err(unsupported("(a, b) = …"));
    }
    let (_, mut column) = reader.identifier()?;
    let mut qualifier = None;
    while reader.eat_symbol(".") {
        qualifier = Some(std::mem::replace(&mut column, reader.identifier()?.1));
    }
    if let Some(qualifier) = qualifier {
        // Elsewhere, and for any other name, `a.b` is a field inside column a.
        let table = alias.or(table_parts.last().map(String::as_str));
        let names_table = matches!(wire, ConnectionKind::Tds | ConnectionKind::MySqlWire)
            && table.is_some_and(|t| t.eq_ignore_ascii_case(&qualifier));
        if !names_table {
            return Err(unsupported(&format!("SET {qualifier}.{column}")));
        }
    }
    if !reader.eat_symbol("=") {
        return Err(refuse(
            "services.data_change.errors.assignment",
            format!("Write the new value of {column} as column = value"),
        )
        .with_arg("column", column));
    }
    let from = reader.at;
    let end = scan_expression(reader, from, &["WHERE"])?;
    let expression = reader.slice(from, end)?;
    if expression.eq_ignore_ascii_case("default") {
        return Err(unsupported("DEFAULT"));
    }
    let decided_at_run = is_decided_at_run(reader.sql, &reader.tokens[from..end], wire);
    reader.at = end;
    let reads = what_it_reads(
        reader.sql,
        &reader.tokens[from..end],
        table_parts.last().map(String::as_str),
        alias,
        wire,
    );
    Ok(Assignment {
        reads,
        column,
        expression,
        decided_at_run,
    })
}

/// What an expression can read, as far as its words tell.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reads {
    /// Every name that may be a column of the table.
    pub names: Vec<String>,
    /// The names written `table.name`. Where that is not a column, PostgreSQL
    /// calls the function `name` with the whole row.
    pub of_row: Vec<String>,
    /// It may read more than `names`, so the tracer has to follow it.
    pub more: bool,
    /// It holds something the tracer would take for something else.
    pub unclear: bool,
}

/// Fails closed: `more` stays false only when every token is one of the few
/// that are known to read nothing but the names collected here.
fn what_it_reads(
    sql: &str,
    tokens: &[Token<'_>],
    table: Option<&str>,
    alias: Option<&str>,
    wire: ConnectionKind,
) -> Reads {
    // `FROM` also starts a query on DuckDB, `TABLE` one on PostgreSQL.
    const QUERIES: &[&str] = &["SELECT", "TABLE", "FROM", "WITH", "DESCRIBE", "SUMMARIZE"];
    // Words that may stand beside a name. Two other words in a row are
    // syntax that is not known here.
    const JOINS: &[&str] = &[
        "AND", "AS", "BETWEEN", "CASE", "COLLATE", "DIV", "ELSE", "END", "ESCAPE", "FALSE", "GLOB",
        "ILIKE", "IN", "IS", "LIKE", "MOD", "NOT", "NULL", "OR", "REGEXP", "RLIKE", "THEN", "TRUE",
        "WHEN", "XOR",
    ];
    let is_name = |t: &Token<'_>| matches!(t.kind, TokenKind::Identifier | TokenKind::Keyword);
    let name_of = |t: &Token<'_>| {
        let text = &sql[t.start..t.end];
        unquote(text).unwrap_or_else(|| text.to_string())
    };
    let is_own = |t: &Token<'_>| {
        let own = [table, alias].into_iter().flatten();
        is_name(t) && own.into_iter().any(|own| same_name(own, &name_of(t)))
    };
    let joins = |t: &Token<'_>| bare_word(t).is_some_and(|word| JOINS.contains(&word.as_str()));
    let mut reads = Reads::default();
    for (i, token) in tokens.iter().enumerate() {
        let next = tokens.get(i + 1).map(|t| t.text);
        let before = i.checked_sub(1).map(|i| &tokens[i]);
        let after = |text: &str| before.is_some_and(|t| t.text == text);
        // What the tokens leave out: the brackets of `data['email']` where
        // they quote no name, and comments.
        reads.more |= before.is_some_and(|t| !sql[t.end..token.start].trim().is_empty());
        // `0--(…)` subtracts on MySQL; the tracer could take it for a comment.
        reads.unclear |= wire == ConnectionKind::MySqlWire
            && token.text == "-"
            && sql[token.start..].starts_with("--");
        match token.kind {
            // Holds no name.
            TokenKind::StringLiteral | TokenKind::Number => continue,
            TokenKind::Symbol => {
                match token.text {
                    // Only combine what stands around them.
                    "(" | ")" | "," | "." | "+" | "-" | "/" | "%" | "=" | "<" | "!" | "|" | "&"
                    | "^" | "~" => {}
                    // `::` casts; `data:password` reads a key.
                    ":" => reads.more |= next != Some(":") && !after(":"),
                    // Multiplies, unless it stands where a value starts.
                    "*" => reads.more |= before.is_none() || ["(", ",", "."].into_iter().any(after),
                    // `data->>'email'` reads a key.
                    ">" => reads.more |= after("-"),
                    // `#3` is the third column on DuckDB, `$IDENTITY` a
                    // column on SQL Server.
                    "#" if wire == ConnectionKind::DuckDbFile => reads.unclear = true,
                    "$" if wire == ConnectionKind::Tds => reads.unclear = true,
                    // Among them the letters of a name outside ASCII, which
                    // this tokenizer takes apart.
                    _ => reads.more = true,
                }
                continue;
            }
            TokenKind::Identifier | TokenKind::Keyword => {}
            _ => {
                reads.more = true;
                continue;
            }
        }
        if bare_word(token).is_some_and(|word| QUERIES.contains(&word.as_str())) {
            reads.more = true;
        }
        if token.text.starts_with(['#', '@', '$']) {
            reads.more = true;
            reads.unclear |= matches!(wire, ConnectionKind::DuckDbFile | ConnectionKind::Tds);
        }
        // Other names for a key column.
        let stands_for: &[&str] = match wire {
            ConnectionKind::Tds => &["IDENTITYCOL", "ROWGUIDCOL"],
            ConnectionKind::MySqlWire => &["_ROWID"],
            ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => &["ROWID", "_ROWID_", "OID"],
            _ => &[],
        };
        reads.more |= before.is_some_and(|t| is_name(t) && !joins(t)) && !joins(token);
        let name = name_of(token);
        if next == Some("(") {
            // What a known function reads is in its arguments, which are
            // walked like the rest. `customers.to_json()` has it in front.
            let lower = name.to_ascii_lowercase();
            reads.more |= after(".") || lower.contains("json") || !is_followed_function(&lower);
            continue;
        }
        reads.unclear |= stands_for
            .iter()
            .any(|word| name.eq_ignore_ascii_case(word));
        let own = is_own(token);
        if own && next == Some(".") {
            // What follows the dot is a name for `of_row`, a call or `*`.
            // A column may have the table's name, though.
            reads.names.push(name);
            continue;
        }
        // The table's name as a value is the whole row.
        reads.more |= own;
        if after(".") && i >= 2 && is_own(&tokens[i - 2]) {
            reads.of_row.push(name.clone());
        }
        reads.names.push(name);
    }
    reads
}

/// Walks one expression from token `from`; returns the index of the first
/// token after it. Outside parentheses the expression ends at a comma or at a
/// word in `until`, and any other clause or statement word is refused.
fn scan_expression(reader: &Reader<'_>, from: usize, until: &[&str]) -> ChangeResult<usize> {
    let mut depth = 0usize;
    for i in from..reader.tokens.len() {
        let token = &reader.tokens[i];
        match (token.kind, token.text) {
            (TokenKind::Symbol, "(") => depth += 1,
            (TokenKind::Symbol, ")") => depth = depth.checked_sub(1).ok_or_else(shape)?,
            (TokenKind::Symbol, ";") => return Err(shape()),
            (TokenKind::Symbol, ",") if depth == 0 => {
                return if until.is_empty() {
                    Err(shape())
                } else {
                    Ok(i)
                };
            }
            _ => {}
        }
        if depth > 0 {
            continue;
        }
        if let Some(word) = bare_word(token) {
            if until.contains(&word.as_str()) {
                return Ok(i);
            }
            let previous = i
                .checked_sub(1)
                .and_then(|p| reader.tokens.get(p))
                .and_then(bare_word);
            // `a IS DISTINCT FROM b` is a comparison.
            let comparison = word == "FROM" && previous.as_deref() == Some("DISTINCT");
            let member = i > 0 && reader.tokens[i - 1].text == ".";
            // `replace(…)` is a string function.
            let function =
                word == "REPLACE" && reader.tokens.get(i + 1).is_some_and(|t| t.text == "(");
            if !comparison && !member && !function && reader.refuses(&word) {
                return Err(unsupported(&word));
            }
            // `IF …` is a statement on SQL Server and a function on MySQL.
            if word == "IF" && !reader.tokens.get(i + 1).is_some_and(|t| t.text == "(") {
                return Err(unsupported("IF"));
            }
        }
    }
    if depth != 0 {
        return Err(shape());
    }
    Ok(reader.tokens.len())
}

fn is_decided_at_run(sql: &str, tokens: &[Token<'_>], wire: ConnectionKind) -> bool {
    tokens.iter().enumerate().any(|(i, token)| {
        if token.kind == TokenKind::StringLiteral {
            let value = sql[token.start..token.end]
                .trim_matches('\'')
                .trim()
                .to_ascii_lowercase();
            return CLOCK_LITERALS.contains(&value.as_str());
        }
        if let Some(name) = called(sql, tokens, i) {
            return is_known_volatile(&name) || assumes_now(&name, &tokens[i + 1..], wire);
        }
        let after_dot = i > 0 && tokens[i - 1].text == ".";
        !after_dot
            && bare_word(token).is_some_and(|word| {
                WITHOUT_PARENTHESES.contains(&word.as_str())
                    || (word == "USER"
                        && !matches!(wire, ConnectionKind::MySqlWire | ConnectionKind::SqliteFile))
            })
    })
}

/// Functions that use the current time when an argument is left out.
/// `rest` starts at the opening parenthesis.
fn assumes_now(name: &str, rest: &[Token<'_>], wire: ConnectionKind) -> bool {
    let mut depth = 0usize;
    let mut arguments = usize::from(rest.get(1).is_some_and(|t| t.text != ")"));
    for token in rest {
        match token.text {
            "(" => depth += 1,
            ")" if depth == 1 => break,
            ")" => depth = depth.saturating_sub(1),
            "," if depth == 1 => arguments += 1,
            _ => {}
        }
    }
    match (wire, name) {
        (ConnectionKind::SqliteFile, "DATE" | "TIME" | "DATETIME" | "JULIANDAY" | "UNIXEPOCH") => {
            arguments == 0
        }
        (ConnectionKind::SqliteFile, "STRFTIME") => arguments == 1,
        (ConnectionKind::PostgresWire | ConnectionKind::DuckDbFile, "AGE") => arguments == 1,
        _ => false,
    }
}

/// MySQL assigns left to right, so `SET a = 1, b = a` stores the new `a` in
/// `b`. A SELECT cannot show that; the statement is refused.
fn refuse_left_to_right(assignments: &[Assignment]) -> ChangeResult<()> {
    for (i, later) in assignments.iter().enumerate().skip(1) {
        let shadow = seclex::views_for(&later.expression, DatabaseType::MySql);
        let tokens = sqlly_lang::tokenizer::tokenize(&shadow.primary().shadow);
        for token in tokens
            .iter()
            .filter(|t| matches!(t.kind, TokenKind::Identifier | TokenKind::Keyword))
        {
            let text = &later.expression[token.start..token.end];
            let name = unquote(text).unwrap_or_else(|| text.to_string());
            if let Some(earlier) = assignments[..i]
                .iter()
                .find(|a| a.column.eq_ignore_ascii_case(&name))
            {
                return Err(refuse(
                    "services.data_change.errors.left_to_right",
                    format!(
                        "{} uses {}, which the same statement changes first. MySQL would use the new value there. Put {} earlier in the SET list or split the change",
                        later.column, earlier.column, later.column
                    ),
                )
                .with_arg("column", later.column.clone())
                .with_arg("used_column", earlier.column.clone()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(db: DatabaseType, sql: &str) -> ChangeStatement {
        parse_change(db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    fn no(db: DatabaseType, sql: &str) -> String {
        match parse_change(db, sql) {
            Ok(parsed) => panic!("accepted {sql}: {parsed:?}"),
            Err(error) => short(&error),
        }
    }

    fn short(error: &ChangeError) -> String {
        let key = error.key().unwrap_or_default();
        key.rsplit('.').next().unwrap().to_string()
    }

    /// A request shows the rows of one change. A second one in parentheses
    /// would run without being shown.
    #[test]
    fn a_change_inside_a_with_is_no_request() {
        for db in [
            DatabaseType::Postgres,
            DatabaseType::SqlServer,
            DatabaseType::Sqlite,
            DatabaseType::DuckDb,
            DatabaseType::MySql,
        ] {
            for sql in [
                "WITH a AS (UPDATE t SET x = 1 WHERE id = 2 RETURNING id) UPDATE t SET x = 2 WHERE id = 1",
                "WITH a AS (DELETE FROM t RETURNING *) DELETE FROM u WHERE id = 1",
                "WITH a AS (DELETE FROM t RETURNING *) SELECT count(*) FROM a",
                "INSERT INTO log SELECT id FROM (DELETE FROM t OUTPUT deleted.id) AS x",
            ] {
                assert!(parse_change(db, sql).is_err(), "{db:?}: {sql}");
            }
            assert!(parse_change(db, "UPDATE t SET x = 2 WHERE id = 1").is_ok());
        }
    }

    #[test]
    fn reads_the_parts_of_an_update() {
        let s = ok(
            DatabaseType::Postgres,
            "update Dbo.\"Order Lines\" as o set \"Qty\" = o.\"Qty\" + 1, Note = 'a, b; WHERE' where o.Id in (select Id from dbo.Bad where x = 1) ;",
        );
        assert_eq!(s.kind, StatementKind::Update);
        assert_eq!(s.table_parts, ["dbo", "Order Lines"]);
        assert_eq!(s.table_sql, "Dbo.\"Order Lines\"");
        assert_eq!(s.alias_sql.as_deref(), Some("o"));
        assert_eq!(s.assignments[0].column, "Qty");
        assert_eq!(s.assignments[0].expression, "o.\"Qty\" + 1");
        assert_eq!(s.assignments[1].expression, "'a, b; WHERE'");
        assert_eq!(s.where_sql, "o.Id in (select Id from dbo.Bad where x = 1)");
        assert!(s.sql.ends_with("x = 1)"));
    }

    /// Snowflake runs every part of a `->>` chain in turn.
    #[test]
    fn a_chain_is_several_statements() {
        for sql in [
            "UPDATE t SET a = 1 WHERE id = 1 ->> DELETE FROM t WHERE 1 = 1",
            "DELETE FROM t WHERE id = 1 ->> SELECT 1",
            "UPDATE t SET a = 1 WHERE id = 1; DELETE FROM t WHERE 1 = 1",
        ] {
            assert_eq!(no(DatabaseType::Snowflake, sql), "statement_shape", "{sql}");
        }
        // It reads a field of a JSON value here.
        let sql = "UPDATE t SET a = 1 WHERE data ->> 'k' = 'x'";
        let read = ok(DatabaseType::Postgres, sql);
        assert_eq!(read.where_sql, "data ->> 'k' = 'x'");
    }

    /// SQL Server and MySQL match `Ñ` and `ñ` in names.
    #[test]
    fn the_own_table_is_known_by_accented_names_in_any_case() {
        for (sql, whole_row) in [
            (r#"UPDATE "señas" SET a = "SEÑAS".b WHERE id = 1"#, false),
            (r#"UPDATE t AS "ñu" SET a = "ÑU".b WHERE id = 1"#, false),
            (r#"UPDATE "señas" SET a = "SEÑAS" WHERE id = 1"#, true),
        ] {
            let read = ok(DatabaseType::Postgres, sql);
            let reads = &read.assignments[0].reads;
            assert_eq!(reads.of_row.len(), usize::from(!whole_row), "{sql}");
            assert_eq!(reads.more, whole_row, "{sql}");
        }
    }

    /// To MySQL and MariaDB `--` is a comment only before a space.
    #[test]
    fn two_minus_signs_hide_nothing_on_mysql() {
        for db in [DatabaseType::MySql, DatabaseType::MariaDb] {
            for (value, wanted) in [
                ("5--1", "5--1"),
                ("5--\t1\n", "5"),
                ("5 -- , c = 3\n", "5"),
                ("5 # , c = 3\n", "5"),
                ("5#--1\n", "5"),
            ] {
                let sql = format!("UPDATE t SET a = {value}, b = password WHERE id = 1--1");
                let s = ok(db, &sql);
                let columns: Vec<_> = s.assignments.iter().map(|a| &a.column).collect();
                assert_eq!(columns, ["a", "b"], "{sql}");
                assert_eq!(s.assignments[0].expression, wanted, "{sql}");
                assert_eq!(s.assignments[1].reads.names, ["password"], "{sql}");
                assert_eq!(s.where_sql, "id = 1--1", "{sql}");
            }
            for (sql, want) in [
                (
                    "UPDATE t SET a = 1 WHERE id = 5--1; DELETE FROM t WHERE 1 = 1",
                    "statement_shape",
                ),
                (
                    "DELETE FROM t WHERE id = 5--1; DROP TABLE t",
                    "statement_shape",
                ),
                (
                    "DELETE FROM t WHERE id = 5 -- x\n; DROP TABLE t",
                    "statement_shape",
                ),
                (
                    "DELETE FROM t WHERE id = 5 # x\n; DROP TABLE t",
                    "statement_shape",
                ),
                ("DELETE FROM t -- WHERE id = 1", "no_where"),
                ("DELETE FROM t # WHERE id = 1", "no_where"),
                (
                    "UPDATE t SET a = 1 /*! + password */ WHERE id = 1",
                    "statement_part",
                ),
                (
                    "UPDATE t SET a = 1 /*! , b = password */ WHERE id = 1",
                    "statement_part",
                ),
                (
                    "DELETE FROM t WHERE id = 1 /*! OR 1 = 1 */",
                    "statement_part",
                ),
                ("/*! DELETE FROM t WHERE id = 1 */", "statement_part"),
                // Not a comment: the server has to see and reject it.
                (
                    "--DELETE FROM a; DELETE FROM t WHERE id = 1",
                    "statement_shape",
                ),
            ] {
                match parse_change(db, sql) {
                    Ok(parsed) => panic!("{db:?} {sql}: accepted {parsed:?}"),
                    Err(error) => assert_eq!(short(&error), want, "{db:?} {sql}"),
                }
            }
            ok(db, "UPDATE t SET a = '/*! x */' WHERE id = 1");
        }
        // Elsewhere it is one.
        let s = ok(
            DatabaseType::Postgres,
            "UPDATE t SET a = 5--1\n WHERE id = 1",
        );
        assert_eq!(s.assignments[0].expression, "5");
    }

    /// Where `[` quotes no name, the tokens leave it out.
    #[test]
    fn an_expression_keeps_its_brackets() {
        for value in [
            "tags[1]",
            "['a'][1]",
            "m['a']['b']",
            "[ 'a' ]",
            "tags[ n[1] ]",
        ] {
            for db in [DatabaseType::Postgres, DatabaseType::DuckDb] {
                let sql = format!("UPDATE t SET a = {value} , b = {value} WHERE tags[1] = tags[2]");
                let s = ok(db, &sql);
                assert_eq!(s.assignments[0].expression, value, "{sql}");
                assert_eq!(s.assignments[1].expression, value, "{sql}");
                assert_eq!(s.where_sql, "tags[1] = tags[2]");
            }
        }
        for db in [DatabaseType::Postgres, DatabaseType::DuckDb] {
            let s = ok(db, "UPDATE t SET a = /* [ */ 1 /* ] */ WHERE id = 1");
            assert_eq!(s.assignments[0].expression, "1");
            // Comments between the brackets and what they hold.
            for value in [
                "[ /*x*/ 1 /*y*/ ]",
                "[/*]*/ 1 -- ]\n]",
                "tags[/*x*/ 1 /*y*/ ]",
                "[/*x*/ [ /* /* ] */ */ 1]/*y*/ ]",
                "[ -- ]\r 1 -- [\r ]",
            ] {
                let sql = format!("UPDATE t SET a = /*c*/ {value} /*d*/ WHERE {value} = {value}");
                let s = ok(db, &sql);
                assert_eq!(s.assignments[0].expression, value, "{sql}");
                assert_eq!(s.where_sql, format!("{value} = {value}"));
            }
            for sql in [
                "UPDATE t SET a = [/*x*/ 1, b = 3 /*y*/ ] WHERE id = 1",
                "UPDATE t SET a = [1, b = 3] WHERE id = 1",
                "UPDATE t SET a = 1 /*x*/ ] WHERE id = 1",
                "UPDATE t SET a = 1 WHERE id = [ /*x*/ 1",
                "UPDATE t SET a = -- x\r[1 WHERE id = 1",
            ] {
                assert_eq!(no(db, sql), "statement_part", "{db:?} {sql}");
            }
        }
    }

    #[test]
    fn reads_the_parts_of_a_delete() {
        let s = ok(
            DatabaseType::Postgres,
            "DELETE FROM public.\"Users\" u WHERE u.id = 4 AND u.a IS DISTINCT FROM u.b -- why\n",
        );
        assert_eq!(s.kind, StatementKind::Delete);
        assert_eq!(s.table_parts, ["public", "Users"]);
        assert_eq!(s.where_sql, "u.id = 4 AND u.a IS DISTINCT FROM u.b");
        assert_eq!(
            ok(DatabaseType::SqlServer, "DELETE t WHERE id = 1").table_sql,
            "t"
        );
        assert_eq!(
            no(DatabaseType::Postgres, "DELETE t WHERE id = 1"),
            "statement_shape"
        );
    }

    #[test]
    fn refuses_what_cannot_be_previewed() {
        use DatabaseType::*;
        let mut wrong = Vec::new();
        for (db, sql, want) in [
            (Postgres, "UPDATE t SET a = 1", "no_where"),
            (Postgres, "DELETE FROM t", "no_where"),
            (Postgres, "INSERT INTO t VALUES (1)", "statement_shape"),
            (
                Postgres,
                "UPDATE t SET a = 1 WHERE id = 1; DELETE FROM t",
                "statement_shape",
            ),
            (
                SqlServer,
                "UPDATE t SET a = 1 WHERE id = 1 DELETE FROM t",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE t SET a = 1 WHERE id = 1 EXEC p",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE t SET a = 1 WHERE id = 1 DROP TABLE t",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE t SET a = 1 WHERE id = 1 COMMIT",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE t SET a = 1 FROM t JOIN u ON 1=1 WHERE id = 1",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE TOP (3) t SET a = 1 WHERE id = 1",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE t SET a = 1 OUTPUT inserted.a WHERE id = 1",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE t SET a = @x WHERE id = 1",
                "statement_part",
            ),
            (
                SqlServer,
                "UPDATE t AS x SET a = 1 WHERE id = 1",
                "statement_shape",
            ),
            (SqlServer, "UPDATE t SET a += 1 WHERE id = 1", "assignment"),
            (
                SqlServer,
                "UPDATE a.b.t SET a = 1 WHERE id = 1",
                "other_database",
            ),
            (
                Postgres,
                "UPDATE t SET a = 1 WHERE id = 1 RETURNING a",
                "statement_part",
            ),
            (
                Postgres,
                "UPDATE t SET (a, b) = (1, 2) WHERE id = 1",
                "statement_part",
            ),
            (
                Postgres,
                "UPDATE t SET a = nextval('s') WHERE id = 1",
                "statement_part",
            ),
            (
                Postgres,
                "UPDATE t SET a = DEFAULT WHERE id = 1",
                "statement_part",
            ),
            (
                Postgres,
                "UPDATE t SET a = 1, A = 2 WHERE id = 1",
                "column_twice",
            ),
            (
                Postgres,
                "WITH x AS (DELETE FROM u RETURNING id) DELETE FROM t WHERE id = 1",
                "statement_part",
            ),
            (
                Postgres,
                "DELETE FROM t USING u WHERE t.id = u.id",
                "statement_part",
            ),
            (
                Postgres,
                "UPDATE t SET a = '\u{202E}1' WHERE id = 1",
                "hidden_characters",
            ),
            (
                Postgres,
                "DELETE FROM t WHERE id = 1 --\u{1b}[2K",
                "hidden_characters",
            ),
            (
                MySql,
                "UPDATE t SET a = 1 WHERE id = 1 LIMIT 5",
                "statement_part",
            ),
            (
                MySql,
                "UPDATE t SET a = 1 /*!50000 , b = 2 */ WHERE id = 1",
                "ambiguous",
            ),
            (
                MySql,
                r"UPDATE t SET a = 'x\' WHERE id = 1 -- ' WHERE id = 1",
                "ambiguous",
            ),
            (MySql, "UPDATE t SET a = \"x\" WHERE id = 1", "ambiguous"),
            (
                MySql,
                "UPDATE t SET a = 1, b = a WHERE id = 1",
                "left_to_right",
            ),
            (
                MySql,
                "UPDATE t SET a = 1, b = `A` WHERE id = 1",
                "left_to_right",
            ),
        ] {
            let got = match parse_change(db, sql) {
                Ok(parsed) => format!("accepted {parsed:?}"),
                Err(error) => short(&error),
            };
            if got != want {
                wrong.push(format!("{db:?} {sql}: {got}, not {want}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
        ok(MySql, "UPDATE t SET b = a, a = 1 WHERE id = 1");
        ok(MySql, "UPDATE t SET a = replace(a, 'x', 'y') WHERE id = 1");
    }

    #[test]
    fn quoting_a_function_does_not_hide_it() {
        use DatabaseType::*;
        for (db, sql) in [
            (
                Postgres,
                r#"UPDATE t SET a = 1 WHERE "dblink_exec"('c', 'q') = 'x'"#,
            ),
            (
                Postgres,
                r#"DELETE FROM t WHERE pg_catalog."pg_terminate_backend"(1)"#,
            ),
            (
                Postgres,
                r#"DELETE FROM t WHERE "set_config"('a', 'b', false) = 'b'"#,
            ),
            (MySql, "DELETE FROM t WHERE `sleep`(5) = 0"),
            // A field inside a column, not a column of the table.
            (Postgres, "UPDATE t SET address.city = 'x' WHERE id = 1"),
            (SqlServer, "UPDATE t SET point.x = 1 WHERE id = 1"),
        ] {
            assert_eq!(no(db, sql), "statement_part", "{sql}");
        }
        assert_eq!(
            no(MySql, "DELETE FROM t WHERE a = 'ad\u{200B}min'"),
            "hidden_characters"
        );
        assert!(ok(Postgres, r#"DELETE FROM t WHERE at < "now"()"#).filter_decided_at_run);
        assert_eq!(
            ok(
                SqlServer,
                "UPDATE dbo.t SET t.a = [dbo].[Fix](a) WHERE id = 1"
            )
            .calls,
            ["FIX"]
        );
    }

    #[test]
    fn tells_a_column_name_from_a_clock_or_a_statement() {
        use DatabaseType::*;
        for (db, sql) in [
            (Postgres, "UPDATE t SET legacy_id = uuid WHERE uuid = 'a'"),
            (MySql, "UPDATE t SET a = user WHERE now > 1 AND random < 2"),
            (
                Postgres,
                "UPDATE t SET a = 1 WHERE open > close AND start < 5",
            ),
            (
                Sqlite,
                "UPDATE t SET a = date(b) WHERE strftime('%Y', b) = '2026'",
            ),
        ] {
            let found = ok(db, sql);
            assert!(!found.filter_decided_at_run, "{sql}");
            assert!(!found.assignments[0].decided_at_run, "{sql}");
        }
        for (db, sql) in [
            (Postgres, "UPDATE t SET a = 1 WHERE b = user"),
            (Sqlite, "UPDATE t SET a = 1 WHERE b < datetime()"),
            (Sqlite, "UPDATE t SET a = 1 WHERE b < strftime('%s')"),
            (Postgres, "UPDATE t SET a = 1 WHERE age(b) > c"),
            // Which hundred rows can differ from one read to the next.
            (
                Postgres,
                "UPDATE t SET a = 1 WHERE id IN (SELECT id FROM t WHERE b = 2 LIMIT 100)",
            ),
            (
                SqlServer,
                "UPDATE t SET a = 1 WHERE id IN (SELECT TOP (100) id FROM t)",
            ),
        ] {
            assert!(ok(db, sql).filter_decided_at_run, "{sql}");
        }
        assert_eq!(
            no(SqlServer, "UPDATE t SET a = 1 WHERE b = 2 OPEN c"),
            "statement_part"
        );
    }

    #[test]
    fn marks_values_only_known_at_run_time() {
        let s = ok(
            DatabaseType::Postgres,
            "UPDATE t SET a = now(), b = 'now', c = t.user, d = 1 WHERE at < CURRENT_DATE",
        );
        let marks: Vec<bool> = s.assignments.iter().map(|a| a.decided_at_run).collect();
        assert_eq!(marks, [true, true, false, false]);
        assert!(s.filter_decided_at_run);
    }

    #[test]
    fn refuses_escaped_identifiers_it_would_read_differently() {
        use DatabaseType::Postgres;
        for sql in [
            r#"UPDATE U&"d\0061ta" SET a = 1 WHERE id = 1"#,
            r#"UPDATE t SET u&"d\0061ta" = 1 WHERE id = 1"#,
            r#"DELETE FROM t WHERE U&"\0069d" = 1"#,
        ] {
            assert_eq!(no(Postgres, sql), "statement_part", "{sql}");
        }
        // Text, and a bitwise AND written with spaces, are no trouble.
        ok(Postgres, r#"DELETE FROM t WHERE u & "n" = 1"#);
    }

    #[test]
    fn a_ranking_can_pick_other_rows_next_time() {
        for sql in [
            "DELETE FROM t WHERE id IN (SELECT id FROM (SELECT id, row_number() OVER (ORDER BY n) r FROM t) x WHERE r = 1)",
            "DELETE FROM t WHERE id IN (SELECT DISTINCT ON (n) id FROM t)",
        ] {
            assert!(
                ok(DatabaseType::Postgres, sql).filter_decided_at_run,
                "{sql}"
            );
        }
    }
}

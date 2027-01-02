//! One statement of a migration as the rules see it. The reader knows the
//! schema changes of each engine and says so when it does not know one:
//! what is not recognised is `NotChecked`, never harmless.

use std::borrow::Cow;

use sqlly_lang::DisplayMessage;
use sqlly_lang::sqllex::{IdentQuote, StrictLexer, Token, TokenKind, oracle_script};
use sqlly_lang::sqllex::{split_statements, unquote_identifier};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

use super::engine::Family;
use super::functions;

/// A name as written, one entry per dotted part, quotes removed.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Default)]
pub struct Name(pub Vec<String>);

impl Name {
    pub fn last(&self) -> &str {
        self.0.last().map_or("", String::as_str)
    }

    pub fn schema(&self) -> Option<&str> {
        let at = self.0.len().checked_sub(2)?;
        Some(self.0[at].as_str()).filter(|s| !s.is_empty())
    }
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.join("."))
    }
}

/// What a `DEFAULT` needs when the column is added.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ColumnDefault {
    #[default]
    None,
    Null,
    /// The same value for every row.
    Constant,
    /// Computed for each row by this function.
    PerRow(String),
    /// A function SQLly does not know: it may differ for each row.
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Column {
    pub name: String,
    /// Empty when the column names no type.
    pub data_type: String,
    pub character_set: Option<String>,
    pub collation: Option<String>,
    pub not_null: bool,
    pub default: ColumnDefault,
    pub stored_generated: bool,
    pub virtual_generated: bool,
    pub identity: bool,
    pub primary_key: bool,
    pub unique: bool,
    /// It has a CHECK of its own.
    pub check: bool,
    /// The table its own foreign key points at.
    pub references: Option<Name>,
}

impl Column {
    /// The type with the character set and collation, as a baseline has it.
    pub fn full_type(&self) -> String {
        let mut out = self.data_type.clone();
        if out.is_empty() {
            return out;
        }
        if let Some(set) = &self.character_set {
            out.push_str(&format!(" CHARACTER SET {set}"));
        }
        if let Some(collation) = &self.collation {
            out.push_str(&format!(" COLLATE {collation}"));
        }
        out
    }

    pub fn names_set(&self) -> bool {
        self.character_set.is_some() || self.collation.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConstraintKind {
    ForeignKey,
    /// The condition's words, upper case, one space between.
    Check(String),
    Unique,
    PrimaryKey,
    Exclude,
    NotNull(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    AddColumn(Column),
    DropColumn(String),
    /// `ALTER COLUMN … TYPE`, `MODIFY`, `CHANGE`: the whole new definition
    /// where the engine wants one.
    ChangeColumn {
        name: String,
        column: Column,
        online: bool,
    },
    SetNotNull(String),
    AddConstraint {
        name: String,
        kind: ConstraintKind,
        not_valid: bool,
        using_index: bool,
        online: bool,
    },
    ValidateConstraint(String),
    AddIndex {
        name: String,
        special: bool,
    },
    DropPrimaryKey,
    RenameColumn(String),
    RenameTable,
    /// Moves or rewrites the whole table; the words that say so.
    Rewrite(String),
    ConvertCharset,
    DetachPartition {
        concurrently: bool,
    },
    DropPartition(String),
    /// ClickHouse `ALTER TABLE … UPDATE|DELETE`.
    Mutation(String),
    /// Known, and none of the rules is about it.
    Harmless,
    /// Not recognised, from this word on.
    Unknown(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Statement {
    CreateTable {
        table: Name,
        columns: Vec<Column>,
        /// The PostgreSQL table it becomes a partition of.
        partition_of: Option<Name>,
        /// Why the query that fills it was not checked.
        query: Option<Why>,
    },
    AlterTable {
        table: Name,
        actions: Vec<Action>,
        /// `LOCK=NONE` or `ALGORITHM=INSTANT`: the server refuses the change
        /// instead of blocking writes.
        refuses_to_lock: bool,
    },
    CreateIndex {
        name: String,
        table: Name,
        concurrently: bool,
        online: bool,
        /// FULLTEXT or SPATIAL.
        special: bool,
    },
    DropIndex {
        name: Name,
        concurrently: bool,
    },
    DropTable(Vec<Name>),
    /// A schema or database, with what it holds.
    DropSchema(Name),
    Truncate(Vec<Name>),
    RenameTable(Name),
    /// `sp_rename` of a column.
    RenameColumn(String),
    AddEnumValue(Name),
    /// Blocks the table while it runs; the words that name it.
    LocksTable {
        what: String,
        concurrently: bool,
    },
    /// UPDATE or DELETE without WHERE.
    AllRows(Name),
    /// A MERGE that deletes rows of this table.
    MergeDeletes(Name),
    SetLockTimeout,
    Begin,
    End,
    Harmless,
    NotChecked(Why),
}

/// Why a statement was not checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Why {
    /// Not recognised from this word on.
    NotRecognised(String),
    /// It runs code whose statements are only known when it runs.
    RunsCode(String),
    /// A query calls a function that is not one of the engine's own.
    UnknownFunction(String),
    /// Known, but there are no rules for it.
    NoRule(String),
    /// A migration written in the tool's own language instead of SQL.
    NotSql(String),
}

impl Why {
    pub fn message(&self) -> DisplayMessage {
        match self {
            Self::NotRecognised(near) => DisplayMessage::new(
                "workbench.drift.why_not_recognised",
                format!("SQLly does not recognise this statement near \"{near}\"."),
            )
            .with_arg("text", near.clone()),
            Self::RunsCode(what) => DisplayMessage::new(
                "workbench.drift.why_runs_code",
                format!("{what} runs code whose statements are only known when it runs. Review it by hand."),
            )
            .with_arg("command", what.clone()),
            Self::UnknownFunction(name) => DisplayMessage::new(
                "workbench.drift.why_unknown_function",
                format!("This calls {name}(), a function SQLly does not know, so it cannot tell what the statement does. Review it by hand."),
            )
            .with_arg("function", name.clone()),
            Self::NoRule(what) => DisplayMessage::new(
                "workbench.drift.why_no_rule",
                format!("SQLly has no rule for {what}. Review it by hand."),
            )
            .with_arg("command", what.clone()),
            Self::NotSql(what) => DisplayMessage::new(
                "workbench.drift.why_not_sql",
                format!("{what} is not SQL, so it was not checked."),
            )
            .with_arg("command", what.clone()),
        }
    }
}

/// A statement and where it stands in the text it was read from.
#[derive(Clone, Debug, PartialEq)]
pub struct Located {
    pub start: usize,
    pub end: usize,
    pub statement: Statement,
}

/// Every statement of `sql`, in order.
pub fn read(db: DatabaseType, sql: &str) -> Vec<Located> {
    let dialect = db.family();
    let family = Family::of(db);
    if dialect == Dialect::Oracle {
        let units = oracle_script::script_units(sql);
        let mut out: Vec<Located> = units
            .iter()
            .filter_map(|unit| {
                let (first, last) = (unit.tokens.first()?, unit.tokens.last()?);
                let statement = if unit.plsql && !creates(&unit.tokens) {
                    Statement::NotChecked(Why::RunsCode("PL/SQL".into()))
                } else {
                    classify(family, &unit.tokens)
                };
                Some(Located {
                    start: first.span.start,
                    end: last.span.end,
                    statement,
                })
            })
            .collect();
        // The splitter leaves out the lines of SQL*Plus.
        let mut from = 0;
        let mut lines = Vec::new();
        for (start, end) in out
            .iter()
            .map(|l| (l.start, l.end))
            .chain([(sql.len(), sql.len())])
        {
            lines.extend(sqlplus_runs(&sql[from..start], from));
            from = end;
        }
        out.extend(lines);
        out.sort_by_key(|l| l.start);
        return out;
    }
    let sql = &*run_comments(family, sql);
    let mut out = Vec::new();
    for (from, to) in whole_statements(sql, dialect) {
        let text = &sql[from..to];
        let tokens: Vec<Token<'_>> = StrictLexer::tokenize(text, dialect)
            .into_iter()
            .filter(|t| !t.is_trivia() && t.kind != TokenKind::Semicolon)
            .collect();
        for run in tsql_runs(dialect, text, &tokens) {
            let (Some(first), Some(last)) = (run.first(), run.last()) else {
                continue;
            };
            out.push(Located {
                start: from + first.span.start,
                end: from + last.span.end,
                statement: classify(family, run),
            });
        }
    }
    out
}

/// The lines of SQL*Plus that run another file or a command, in the text
/// between two statements, which begins at `offset`.
fn sqlplus_runs(text: &str, offset: usize) -> Vec<Located> {
    let mut out = Vec::new();
    let mut line_starts = offset == 0;
    let mut at = 0;
    while let Some(first) = text[at..].chars().next() {
        let rest = &text[at..];
        if let Some(comment) = rest.strip_prefix("/*") {
            at += comment.find("*/").map_or(rest.len(), |end| end + 4);
            line_starts = false;
        } else if first.is_whitespace() || matches!(first, ';' | '/') {
            line_starts = first == '\n' || line_starts && first.is_whitespace();
            at += first.len_utf8();
        } else {
            let line = &rest[..rest.find('\n').unwrap_or(rest.len())];
            let word = line.split_whitespace().next().unwrap_or_default();
            let what = if line.starts_with('@') {
                Some(excerpt(line, 40))
            } else {
                ["START", "HOST"]
                    .iter()
                    .find(|command| word.eq_ignore_ascii_case(command))
                    .map(|command| command.to_string())
            };
            if let Some(what) = what.filter(|_| line_starts) {
                out.push(Located {
                    start: offset + at,
                    end: offset + at + line.trim_end().len(),
                    statement: Statement::NotChecked(Why::RunsCode(what)),
                });
            }
            at += line.len();
        }
    }
    out
}

/// The statements of `sql`. The splitter serves half-typed text and cuts
/// before `SELECT` or `DELETE` even without a `;`; in a list of rights and in
/// a common table expression those words belong to the statement.
fn whole_statements(sql: &str, dialect: Dialect) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    // Looked at once for each statement; again for each part that joins it
    // would take quadratic time.
    let mut goes_on = false;
    for slice in split_statements(sql, dialect) {
        let (start, end) = (slice.span.start, slice.span.end);
        match out.last_mut() {
            Some((_, to)) if goes_on && sql[*to..start].trim().is_empty() => *to = end,
            _ => {
                goes_on = StrictLexer::tokenize(&sql[start..end], dialect)
                    .iter()
                    .find(|t| !t.is_trivia())
                    .is_some_and(|t| any_word(t, &["GRANT", "REVOKE", "DENY", "WITH"]));
                out.push((start, end));
            }
        }
    }
    out
}

/// MySQL runs what stands in `/*!50001 … */`. The marks become spaces, so the
/// text is read and every offset stays true.
fn run_comments(family: Family, sql: &str) -> Cow<'_, str> {
    let runs = |t: &Token<'_>| {
        matches!(t.kind, TokenKind::Comment(_))
            && t.text.ends_with("*/")
            && (t.text.starts_with("/*!") || t.text.starts_with("/*M!"))
    };
    if !family.is_mysql_like() || !(sql.contains("/*!") || sql.contains("/*M!")) {
        return Cow::Borrowed(sql);
    }
    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for token in StrictLexer::tokenize(sql, Dialect::MySql)
        .iter()
        .filter(|t| runs(t))
    {
        let open = if token.text.starts_with("/*M!") { 4 } else { 3 };
        let body = token.text[open..].trim_start_matches(|c: char| c.is_ascii_digit());
        let body = &body[..body.len().saturating_sub(2)];
        out.push_str(&sql[at..token.span.start]);
        out.push_str(&" ".repeat(token.text.len() - body.len() - 2));
        out.push_str(body);
        out.push_str("  ");
        at = token.span.end;
    }
    out.push_str(&sql[at..]);
    Cow::Owned(out)
}

/// `CREATE [OR REPLACE] …`: a stored definition, which runs nothing now.
fn creates(tokens: &[Token<'_>]) -> bool {
    tokens.first().is_some_and(|t| is_word(t, "CREATE"))
}

fn is_word(token: &Token<'_>, word: &str) -> bool {
    token.is_word() && !token.ident_quoted() && token.text.eq_ignore_ascii_case(word)
}

fn any_word(token: &Token<'_>, words: &[&str]) -> bool {
    words.iter().any(|word| is_word(token, word))
}

/// T-SQL needs no `;` between statements. Cut where a word that only begins
/// statements stands first on its line, right after `BEGIN`, `ELSE` or an
/// `IF` condition, or where `DROP TABLE` and its like can only be a new
/// statement.
fn tsql_runs<'t, 'a>(
    dialect: Dialect,
    text: &str,
    tokens: &'t [Token<'a>],
) -> Vec<&'t [Token<'a>]> {
    const HEADS: [&str; 19] = [
        "ALTER", "CREATE", "DROP", "TRUNCATE", "UPDATE", "DELETE", "INSERT", "MERGE", "EXEC",
        "EXECUTE", "IF", "WHILE", "DECLARE", "PRINT", "GRANT", "REVOKE", "BEGIN", "COMMIT",
        "ROLLBACK",
    ];
    let stored = |run: &[Token<'_>]| {
        let words = match run.first() {
            Some(t) if is_word(t, "CREATE") => 5,
            Some(t) if is_word(t, "ALTER") => 2,
            _ => 0,
        };
        run.iter()
            .take(words)
            .any(|t| any_word(t, &["PROCEDURE", "PROC", "FUNCTION", "TRIGGER", "VIEW"]))
    };
    if dialect != Dialect::SqlServer || stored(tokens) {
        return vec![tokens];
    }
    let mut runs = Vec::new();
    let (mut from, mut depth) = (0usize, 0i32);
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        if i == from || depth != 0 {
            continue;
        }
        // `… END` and `… ELSE` close what came before, unless it is a CASE.
        if any_word(token, &["END", "ELSE"]) && !tokens[from..i].iter().any(|t| is_word(t, "CASE"))
        {
            runs.push(&tokens[from..i]);
            from = i;
            continue;
        }
        if !any_word(token, &HEADS) {
            continue;
        }
        let head = &tokens[from];
        let before = &tokens[i - 1];
        let first_on_line = text[before.span.end..token.span.start].contains('\n');
        let after_control = any_word(before, &["BEGIN", "ELSE", "END"])
            || any_word(head, &["IF", "WHILE", "SET", "DECLARE", "PRINT"]);
        let next = tokens.get(i + 1);
        // `ALTER TABLE t` with `DROP COLUMN c` or `ALTER COLUMN c` below it.
        let continues = (is_word(token, "DROP") || is_word(token, "ALTER"))
            && next.is_some_and(|t| any_word(t, &["COLUMN", "CONSTRAINT"]))
            || is_word(token, "BEGIN") && any_word(before, &["AS"])
            || any_word(before, &["FOR", "AFTER", "OF", "WITH", "THEN"])
            // `ON DELETE CASCADE`, but not `SET NOCOUNT ON` and a new statement.
            || is_word(before, "ON")
                && any_word(token, &["UPDATE", "DELETE"])
                && !is_word(head, "SET")
            // `GRANT SELECT, DELETE ON t`.
            || before.kind == TokenKind::Comma
            || any_word(before, &["GRANT", "REVOKE", "DENY"])
            // The statement a list of common table expressions belongs to.
            || is_word(head, "WITH")
                && before.kind == TokenKind::RParen
                && !has_verb(&tokens[from..i]);
        // Two such words side by side only ever begin a statement, except in a
        // list of rights.
        let certain = any_word(token, &["DROP", "TRUNCATE", "ALTER", "CREATE"])
            && next.is_some_and(|t| any_word(t, &["TABLE", "INDEX", "SCHEMA", "DATABASE"]))
            && !any_word(head, &["GRANT", "REVOKE", "DENY"]);
        if (first_on_line || after_control || certain) && !continues {
            runs.push(&tokens[from..i]);
            from = i;
        }
    }
    runs.push(&tokens[from..]);
    runs
}

/// Whether the statement behind a list of common table expressions began.
fn has_verb(tokens: &[Token<'_>]) -> bool {
    let mut depth = 0i32;
    tokens.iter().any(|token| {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        depth == 0 && any_word(token, &["SELECT", "INSERT", "UPDATE", "DELETE", "MERGE"])
    })
}

/// Reads tokens left to right.
struct Cursor<'t, 'a> {
    tokens: &'t [Token<'a>],
    at: usize,
}

/// The word the reader stopped at.
type Stop = String;

impl<'t, 'a> Cursor<'t, 'a> {
    fn new(tokens: &'t [Token<'a>]) -> Self {
        Self { tokens, at: 0 }
    }

    fn peek(&self) -> Option<&'t Token<'a>> {
        self.tokens.get(self.at)
    }

    fn peek_at(&self, ahead: usize) -> Option<&'t Token<'a>> {
        self.tokens.get(self.at + ahead)
    }

    fn done(&self) -> bool {
        self.at >= self.tokens.len()
    }

    fn sees(&self, words: &[&str]) -> bool {
        words
            .iter()
            .enumerate()
            .all(|(i, word)| self.peek_at(i).is_some_and(|t| is_word(t, word)))
    }

    fn eat(&mut self, words: &[&str]) -> bool {
        let seen = self.sees(words);
        if seen {
            self.at += words.len();
        }
        seen
    }

    fn eat_any(&mut self, words: &[&str]) -> bool {
        words.iter().any(|word| self.eat(&[word]))
    }

    fn eat_symbol(&mut self, symbol: &str) -> bool {
        let seen = self.peek().is_some_and(|t| t.text == symbol);
        if seen {
            self.at += 1;
        }
        seen
    }

    fn stop(&self) -> Stop {
        self.peek()
            .map_or_else(|| "the end".into(), |t| excerpt(t.text, 40))
    }

    fn finished(&self) -> Result<(), Stop> {
        if self.done() {
            Ok(())
        } else {
            Err(self.stop())
        }
    }

    fn ident(&mut self) -> Result<String, Stop> {
        let token = self.peek().ok_or_else(|| self.stop())?;
        // MySQL and SQLite read a double-quoted name as a name here.
        let name = match token.kind {
            TokenKind::Ident(_) | TokenKind::Keyword => token.ident_text().into_owned(),
            TokenKind::StringLit(_) if token.text.starts_with('"') => {
                unquote_identifier(token.text).into_owned()
            }
            _ => return Err(self.stop()),
        };
        self.at += 1;
        Ok(name)
    }

    fn name(&mut self) -> Result<Name, Stop> {
        let mut parts = vec![self.ident()?];
        while self.peek().is_some_and(|t| t.kind == TokenKind::Dot) {
            self.at += 1;
            // SQL Server's `db..table`.
            if self.peek().is_some_and(|t| t.kind == TokenKind::Dot) {
                parts.push(String::new());
                continue;
            }
            parts.push(self.ident()?);
        }
        Ok(Name(parts))
    }

    fn names(&mut self) -> Result<Vec<Name>, Stop> {
        let mut names = vec![self.name()?];
        while self.eat_symbol(",") {
            names.push(self.name()?);
        }
        Ok(names)
    }

    /// The tokens between a `(` here and the `)` that closes it.
    fn group(&mut self) -> Result<&'t [Token<'a>], Stop> {
        if !self.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
            return Err(self.stop());
        }
        let from = self.at + 1;
        let mut depth = 0;
        while let Some(token) = self.peek() {
            self.at += 1;
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(&self.tokens[from..self.at - 1]);
                    }
                }
                _ => {}
            }
        }
        Err("(".into())
    }

    fn skip_group(&mut self) -> bool {
        self.group().is_ok()
    }

    fn rest(&mut self) -> &'t [Token<'a>] {
        let rest = &self.tokens[self.at.min(self.tokens.len())..];
        self.at = self.tokens.len();
        rest
    }

    /// Whether an UPDATE or DELETE has a WHERE of its own: not one in a
    /// subquery, and not one of a query that follows without a `;`.
    fn filters_rows(&self) -> bool {
        let mut depth = 0i32;
        for token in &self.tokens[self.at.min(self.tokens.len())..] {
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth -= 1,
                _ if depth > 0 => {}
                _ if is_word(token, "WHERE") => return true,
                _ if is_word(token, "SELECT") => return false,
                _ => {}
            }
        }
        false
    }

    fn rest_has(&self, word: &str) -> bool {
        self.tokens[self.at.min(self.tokens.len())..]
            .iter()
            .any(|t| is_word(t, word))
    }
}

pub(super) fn excerpt(text: &str, limit: usize) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= limit {
        return one_line;
    }
    let cut: String = one_line.chars().take(limit).collect();
    format!("{}…", cut.trim_end())
}

fn join(tokens: &[Token<'_>]) -> String {
    let mut out = String::new();
    for token in tokens {
        let tight = matches!(
            token.kind,
            TokenKind::LParen | TokenKind::RParen | TokenKind::Comma | TokenKind::Dot
        ) || out.ends_with(['(', ',', '.']);
        if !out.is_empty() && !tight {
            out.push(' ');
        }
        out.push_str(token.text);
    }
    out
}

/// The parts of `tokens` between commas outside parentheses.
fn at_commas<'t, 'a>(tokens: &'t [Token<'a>]) -> Vec<&'t [Token<'a>]> {
    let (mut out, mut from, mut depth) = (Vec::new(), 0, 0i32);
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            TokenKind::Comma if depth == 0 => {
                out.push(&tokens[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(&tokens[from..]);
    out
}

pub fn classify(family: Family, tokens: &[Token<'_>]) -> Statement {
    if let Some(broken) = tokens
        .iter()
        .find(|t| matches!(t.kind, TokenKind::Error(_)))
    {
        return Statement::NotChecked(Why::NotRecognised(excerpt(broken.text, 40)));
    }
    statement(family, &mut Cursor::new(tokens))
        .unwrap_or_else(|near| Statement::NotChecked(Why::NotRecognised(near)))
}

fn statement(family: Family, c: &mut Cursor<'_, '_>) -> Result<Statement, Stop> {
    let Some(first) = c.peek() else {
        return Ok(Statement::Harmless);
    };
    let head = first.text.to_ascii_uppercase();
    if !first.is_word() || first.ident_quoted() {
        // `(SELECT …)`.
        return if first.kind == TokenKind::LParen
            && c.peek_at(1).is_some_and(|t| is_word(t, "SELECT"))
        {
            Ok(query(family, c.tokens, 0))
        } else {
            Err(c.stop())
        };
    }
    c.at += 1;
    match head.as_str() {
        "CREATE" => create(family, c),
        "ALTER" => alter(family, c),
        "DROP" => drop(family, c),
        "TRUNCATE" => {
            c.eat(&["TABLE"]);
            c.eat(&["IF", "EXISTS"]);
            c.eat(&["ONLY"]);
            Ok(Statement::Truncate(c.names()?))
        }
        "RENAME" => {
            // MySQL and ClickHouse; Oracle leaves out TABLE.
            c.eat(&["TABLE"]);
            Ok(Statement::RenameTable(c.name()?))
        }
        "UPDATE" => {
            c.eat(&["ONLY"]);
            if family == Family::SqlServer && c.eat(&["TOP"]) {
                c.skip_group();
            }
            let table = c.name()?;
            Ok(if c.filters_rows() {
                query(family, c.tokens, 0)
            } else {
                Statement::AllRows(table)
            })
        }
        "DELETE" => {
            c.eat(&["FROM"]);
            c.eat(&["ONLY"]);
            let table = c.name()?;
            Ok(if c.filters_rows() {
                query(family, c.tokens, 0)
            } else {
                Statement::AllRows(table)
            })
        }
        "WITH" => {
            // The verb after the list of common table expressions.
            let mut depth = 0i32;
            for (i, token) in c.tokens.iter().enumerate().skip(1) {
                match token.kind {
                    TokenKind::LParen => {
                        depth += 1;
                        // PostgreSQL: `WITH gone AS (DELETE FROM t RETURNING *)`.
                        if c.tokens
                            .get(i + 1)
                            .is_some_and(|t| any_word(t, &["UPDATE", "DELETE", "MERGE"]))
                        {
                            let body = Cursor {
                                tokens: c.tokens,
                                at: i,
                            }
                            .group()?;
                            let changes = statement(family, &mut Cursor::new(body))?;
                            if changes != Statement::Harmless {
                                return Ok(changes);
                            }
                        }
                    }
                    TokenKind::RParen => depth -= 1,
                    _ if depth > 0 => {}
                    _ if any_word(token, &["UPDATE", "DELETE", "INSERT", "MERGE", "SELECT"]) => {
                        let main = statement(family, &mut Cursor::new(&c.tokens[i..]))?;
                        return Ok(if main == Statement::Harmless {
                            query(family, c.tokens, i)
                        } else {
                            main
                        });
                    }
                    _ => {}
                }
            }
            Err("WITH".into())
        }
        "REINDEX" => {
            let options = c.group().map(|g| g.to_vec()).unwrap_or_default();
            let system = c.eat_any(&["SYSTEM", "DATABASE"]);
            let concurrently =
                c.rest_has("CONCURRENTLY") || options.iter().any(|t| is_word(t, "CONCURRENTLY"));
            Ok(Statement::LocksTable {
                what: if system {
                    "REINDEX DATABASE"
                } else {
                    "REINDEX"
                }
                .into(),
                concurrently,
            })
        }
        "REFRESH" if c.eat(&["MATERIALIZED", "VIEW"]) => Ok(Statement::LocksTable {
            what: "REFRESH MATERIALIZED VIEW".into(),
            concurrently: c.eat(&["CONCURRENTLY"]),
        }),
        "VACUUM" => {
            let full = c.rest_has("FULL");
            Ok(if full {
                Statement::LocksTable {
                    what: "VACUUM FULL".into(),
                    concurrently: false,
                }
            } else {
                Statement::Harmless
            })
        }
        "CLUSTER" => Ok(Statement::LocksTable {
            what: "CLUSTER".into(),
            concurrently: false,
        }),
        "LOCK" => Ok(Statement::LocksTable {
            what: "LOCK TABLE".into(),
            concurrently: false,
        }),
        "OPTIMIZE" if family.is_mysql_like() => {
            c.eat(&["TABLE"]);
            Ok(Statement::AlterTable {
                table: c.name()?,
                actions: vec![Action::Rewrite("OPTIMIZE TABLE".into())],
                refuses_to_lock: false,
            })
        }
        "SET" => {
            // 0 and DEFAULT wait without a limit.
            let limits = c.rest_has("LOCK_TIMEOUT")
                && !c.rest().last().is_some_and(|t| {
                    let value = t.text.trim_matches('\'').trim().to_ascii_lowercase();
                    matches!(value.as_str(), "0" | "0s" | "0ms" | "default")
                });
            Ok(if limits {
                Statement::SetLockTimeout
            } else {
                Statement::Harmless
            })
        }
        "BEGIN" | "START" => Ok(match c.peek() {
            // T-SQL's bare BEGIN opens a block, not a transaction.
            None if family == Family::SqlServer => Statement::Harmless,
            None => Statement::Begin,
            Some(t)
                if any_word(
                    t,
                    &[
                        "TRANSACTION",
                        "TRAN",
                        "WORK",
                        "ISOLATION",
                        "READ",
                        "IMMEDIATE",
                        "EXCLUSIVE",
                        "DEFERRED",
                    ],
                ) =>
            {
                Statement::Begin
            }
            _ if family == Family::SqlServer => Statement::Harmless,
            _ => Statement::NotChecked(Why::RunsCode("BEGIN … END".into())),
        }),
        "COMMIT" | "ROLLBACK" | "ABORT" => Ok(Statement::End),
        "END" => Ok(if family == Family::SqlServer {
            Statement::Harmless
        } else {
            Statement::End
        }),
        "EXEC" | "EXECUTE" | "CALL" | "PERFORM" => {
            if let Some(renamed) = sp_rename(c) {
                return Ok(renamed);
            }
            Ok(Statement::NotChecked(Why::RunsCode(head)))
        }
        "DO" => Ok(Statement::NotChecked(Why::RunsCode("DO".into()))),
        // ClickHouse: the old table is gone afterwards.
        "REPLACE" if family == Family::ClickHouse && c.eat(&["TABLE"]) => {
            Ok(Statement::DropTable(vec![c.name()?]))
        }
        // ClickHouse: the table can no longer be read, or is there again.
        "DETACH" | "ATTACH" if family == Family::ClickHouse => {
            Ok(Statement::NotChecked(Why::NoRule(head)))
        }
        // The statement after the condition is read on its own.
        "IF" | "WHILE" | "ELSE" | "DECLARE" | "PRINT" | "GO" | "RETURN" | "RAISERROR" | "THROW"
        | "WAITFOR"
            if family == Family::SqlServer =>
        {
            Ok(Statement::Harmless)
        }
        // T-SQL: `INSERT INTO t EXEC p`.
        "INSERT"
            if family == Family::SqlServer
                && c.tokens.iter().any(|t| any_word(t, &["EXEC", "EXECUTE"])) =>
        {
            Ok(Statement::NotChecked(Why::RunsCode("EXEC".into())))
        }
        "SELECT" | "INSERT" | "REPLACE" | "UPSERT" | "VALUES" => Ok(query(family, c.tokens, 0)),
        "MERGE" => merge(family, c),
        "EXPLAIN" | "DESCRIBE" => explained(family, c),
        // MariaDB runs the statement and reports on it. `ANALYZE TABLE` only
        // counts.
        "ANALYZE" if family.is_mysql_like() => {
            if c.eat(&["FORMAT"]) {
                c.eat_symbol("=");
                c.at += 1;
            }
            match c.peek() {
                Some(t)
                    if t.kind == TokenKind::LParen
                        || any_word(
                            t,
                            &["SELECT", "INSERT", "REPLACE", "UPDATE", "DELETE", "WITH"],
                        ) =>
                {
                    statement(family, &mut Cursor::new(c.rest()))
                }
                _ => Ok(Statement::Harmless),
            }
        }
        // `COPY (SELECT …) TO …`.
        "COPY" if c.peek().is_some_and(|t| t.kind == TokenKind::LParen) => {
            Ok(query(family, c.group()?, 0))
        }
        "TABLE" | "SHOW" | "USE" | "GRANT" | "REVOKE" | "DENY" | "COMMENT" | "ANALYZE"
        | "SAVEPOINT" | "SAVE" | "RELEASE" | "RESET" | "NOTIFY" | "LISTEN" | "COPY" | "PRAGMA"
        | "UNLOCK" | "SECURITY" | "DISCARD" | "DELIMITER" | "ATTACH" | "DETACH" | "LOAD"
        | "IMPORT" => Ok(Statement::Harmless),
        _ => Err(excerpt(first.text, 40)),
    }
}

/// A statement that only reads, or changes the rows it names: harmless unless
/// it calls a function nobody has read here.
fn query(family: Family, tokens: &[Token<'_>], main: usize) -> Statement {
    match unknown_function(family, tokens, main) {
        Some(name) => Statement::NotChecked(Why::UnknownFunction(name)),
        None => Statement::Harmless,
    }
}

/// What `EXPLAIN` does. With ANALYZE the statement behind it runs.
fn explained(family: Family, c: &mut Cursor<'_, '_>) -> Result<Statement, Stop> {
    let mut runs = false;
    if let Ok(options) = c.group() {
        for option in at_commas(options) {
            let mut option = Cursor::new(option);
            if option.eat_any(&["ANALYZE", "ANALYSE"]) {
                runs = !option.peek().is_some_and(|t| {
                    let value = t.text.trim_matches('\'').to_ascii_lowercase();
                    matches!(value.as_str(), "false" | "off" | "0")
                });
            }
        }
    }
    loop {
        if c.eat_any(&["ANALYZE", "ANALYSE"]) {
            runs = true;
        } else if c.eat(&["FORMAT"]) {
            c.eat_symbol("=");
            c.at += 1;
        } else if !c.eat_any(&["VERBOSE", "EXTENDED", "PARTITIONS"]) {
            break;
        }
    }
    if !runs || c.done() {
        return Ok(Statement::Harmless);
    }
    statement(family, &mut Cursor::new(c.rest()))
}

fn merge(family: Family, c: &mut Cursor<'_, '_>) -> Result<Statement, Stop> {
    if family == Family::SqlServer && c.eat(&["TOP"]) {
        c.skip_group();
        c.eat(&["PERCENT"]);
    }
    c.eat(&["INTO"]);
    c.eat(&["ONLY"]);
    let table = c.name()?;
    let mut depth = 0i32;
    let deletes = c.rest().iter().any(|token| {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        depth == 0 && is_word(token, "DELETE")
    });
    Ok(if deletes {
        Statement::MergeDeletes(table)
    } else {
        query(family, c.tokens, 0)
    })
}

/// Words with a parenthesis behind them that are never a call.
fn is_syntax(family: Family, token: &Token<'_>, before: Option<&Token<'_>>) -> bool {
    const ALWAYS: [&str; 39] = [
        "ALL",
        "AND",
        "ANY",
        "AS",
        "BETWEEN",
        "BY",
        "CASE",
        "DEFAULT",
        "DISTINCT",
        "ELSE",
        "EXCEPT",
        "EXISTS",
        "FETCH",
        "FROM",
        "HAVING",
        "IN",
        "INSERT",
        "INTERSECT",
        "INTO",
        "IS",
        "JOIN",
        "LATERAL",
        "LIKE",
        "LIMIT",
        "NOT",
        "NULL",
        "ON",
        "OR",
        "RETURNING",
        "SELECT",
        "SET",
        "SOME",
        "THEN",
        "UNION",
        "USING",
        "VALUES",
        "WHEN",
        "WHERE",
        "WITH",
    ];
    // Ordinary names elsewhere, so what stands before decides.
    const BEHIND: [(&str, &[&str]); 9] = [
        ("APPLY", &["CROSS", "OUTER"]),
        ("CONFLICT", &["ON"]),
        ("GROUP", &["WITHIN"]),
        ("INDEX", &["USE", "FORCE", "IGNORE", "FOR"]),
        ("KEY", &["USE", "FORCE", "IGNORE"]),
        ("MATERIALIZED", &["AS", "NOT"]),
        ("OVER", &["NULLS"]),
        ("SETS", &["GROUPING"]),
        ("VARYING", &["CHARACTER", "CHAR", "BIT"]),
    ];
    let own: &[&str] = match family {
        Family::Postgres => &["ILIKE"],
        Family::MySql | Family::MariaDb => &["DIV", "PARTITION", "REGEXP", "RLIKE", "XOR"],
        Family::SqlServer => &["OPTION", "PIVOT", "TOP", "UNPIVOT"],
        Family::Oracle => &["MINUS"],
        _ => &[],
    };
    any_word(token, &ALWAYS)
        || any_word(token, own)
        || any_word(token, &["OVER", "FILTER"])
            && before.is_some_and(|t| t.kind == TokenKind::RParen)
        || BEHIND
            .iter()
            .any(|(word, words)| is_word(token, word) && before.is_some_and(|t| any_word(t, words)))
}

/// The first function called in `tokens` that is not one of the engine's own.
/// `main` is where the verb behind a list of common table expressions stands.
fn unknown_function(family: Family, tokens: &[Token<'_>], main: usize) -> Option<String> {
    let mut open: Vec<usize> = Vec::new();
    // Where the parenthesis closed last was opened.
    let mut closed = 0;
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        let here = at;
        at += 1;
        match token.kind {
            TokenKind::LParen => open.push(here),
            TokenKind::RParen => closed = open.pop().unwrap_or_default(),
            _ => {}
        }
        let called = tokens.get(at).is_some_and(|t| t.kind == TokenKind::LParen);
        if !token.is_word() || !called {
            continue;
        }
        let mut first = here;
        while first >= 2 && tokens[first - 1].kind == TokenKind::Dot && tokens[first - 2].is_word()
        {
            first -= 2;
        }
        let before = first.checked_sub(1).map(|i| &tokens[i]);
        let behind = |words: &[&str]| before.is_some_and(|t| any_word(t, words));
        let single = first == here && before.is_none_or(|t| t.kind != TokenKind::Dot);
        if single && is_syntax(family, token, before) {
            continue;
        }
        // `x::numeric(10, 2)`, `CAST(x AS varchar(9))`, `… AS v(a, b)`.
        if behind(&["AS"]) || before.is_some_and(|t| t.text == "::") {
            let mut group = Cursor { tokens, at };
            if group.skip_group() {
                at = group.at;
            }
            continue;
        }
        // `WITH x(a) AS (…)`.
        if single && open.is_empty() && here < main {
            continue;
        }
        // `(VALUES (1, 2)) v(a, b)`.
        let after_rows = before.is_some_and(|t| t.kind == TokenKind::RParen)
            && tokens
                .get(closed + 1)
                .is_some_and(|t| any_word(t, &["VALUES", "SELECT"]));
        if single && after_rows {
            continue;
        }
        let name = token.ident_text().to_ascii_lowercase();
        // The column list of an INSERT; these two name another server.
        let target = behind(&["INTO", "INSERT", "REPLACE"])
            || behind(&["TABLE"]) && first >= 2 && is_word(&tokens[first - 2], "INTO");
        if target && !["openquery", "openrowset"].contains(&name.as_str()) {
            continue;
        }
        let own = single
            || here == first + 2
                && functions::is_system_schema(
                    family,
                    &tokens[first].ident_text().to_ascii_lowercase(),
                );
        if !own || token.ident_quoted() || !functions::built_in(family, &name) {
            return Some(join(&tokens[first..=here]));
        }
    }
    None
}

/// `EXEC sp_rename 'dbo.t.c', 'd', 'COLUMN'`.
fn sp_rename(c: &mut Cursor<'_, '_>) -> Option<Statement> {
    let name = c.name().ok()?;
    if !name.last().eq_ignore_ascii_case("sp_rename") {
        return None;
    }
    let strings: Vec<String> = c
        .rest()
        .iter()
        .filter(|t| matches!(t.kind, TokenKind::StringLit(_)))
        .map(|t| {
            t.text
                .trim_start_matches(['N', 'n'])
                .trim_matches('\'')
                .to_string()
        })
        .collect();
    let old: Vec<String> = strings
        .first()?
        .split('.')
        .map(|part| part.trim_matches(['[', ']', '"']).to_string())
        .collect();
    let kind = strings
        .get(2)
        .map(|kind| kind.to_ascii_uppercase())
        .unwrap_or_default();
    Some(match kind.as_str() {
        "COLUMN" => Statement::RenameColumn(old.join(".")),
        "INDEX" | "STATISTICS" => Statement::Harmless,
        _ => Statement::RenameTable(Name(old)),
    })
}

/// Objects that hold no rows: creating or dropping one locks no table.
const OBJECTS: [&str; 42] = [
    "VIEW",
    "MATERIALIZED",
    "RECURSIVE",
    "FUNCTION",
    "PROCEDURE",
    "PROC",
    "TRIGGER",
    "SEQUENCE",
    "SCHEMA",
    "DATABASE",
    "ROLE",
    "USER",
    "LOGIN",
    "POLICY",
    "PUBLICATION",
    "SUBSCRIPTION",
    "EXTENSION",
    "TYPE",
    "DOMAIN",
    "ROUTINE",
    "AGGREGATE",
    "SERVER",
    "EVENT",
    "PACKAGE",
    "GROUP",
    "STATISTICS",
    "SYNONYM",
    "PUBLIC",
    "CAST",
    "COLLATION",
    "OPERATOR",
    "RULE",
    "CONSTRAINT",
    "DEFINER",
    "ACCESS",
    "FORCE",
    "EDITIONABLE",
    "NONEDITIONABLE",
    "DICTIONARY",
    "MACRO",
    "SECURITY",
    "SQL",
];

fn create(family: Family, c: &mut Cursor<'_, '_>) -> Result<Statement, Stop> {
    let mut replaces = c.eat(&["OR", "REPLACE"]);
    c.eat(&["OR", "ALTER"]);
    let mut special = false;
    while let Some(token) = c.peek() {
        if any_word(token, &["TEMP", "TEMPORARY"]) {
            replaces = false;
        }
        if any_word(token, &["FULLTEXT", "SPATIAL"]) {
            special = true;
        } else if !any_word(
            token,
            &[
                "UNIQUE",
                "CLUSTERED",
                "NONCLUSTERED",
                "BITMAP",
                "TEMP",
                "TEMPORARY",
                "GLOBAL",
                "LOCAL",
                "UNLOGGED",
                "COLUMNSTORE",
                "PRIVATE",
            ],
        ) {
            break;
        }
        c.at += 1;
    }
    if c.eat(&["INDEX"]) {
        let concurrently = c.eat(&["CONCURRENTLY"]);
        c.eat(&["IF", "NOT", "EXISTS"]);
        // PostgreSQL names the index itself when no name is given.
        let name = if c.sees(&["ON"]) {
            String::new()
        } else {
            c.name()?.to_string()
        };
        if c.eat(&["USING"]) {
            c.ident()?;
        }
        if !c.eat(&["ON"]) {
            return Err(c.stop());
        }
        c.eat(&["ONLY"]);
        let table = c.name()?;
        let rest = c.rest();
        return Ok(Statement::CreateIndex {
            name,
            table,
            concurrently,
            online: online(rest),
            special,
        });
    }
    if c.eat(&["TABLE"]) {
        c.eat(&["IF", "NOT", "EXISTS"]);
        let table = c.name()?;
        if replaces {
            // The table that has the name is dropped with its rows first.
            return Ok(Statement::DropTable(vec![table]));
        }
        let partition_of = if c.eat(&["PARTITION", "OF"]) {
            Some(c.name()?)
        } else {
            None
        };
        let (mut columns, mut query) = (Vec::new(), None);
        if let Ok(body) = c.group() {
            // MySQL: `CREATE TABLE t (SELECT …)`.
            if body.first().is_some_and(begins_query) {
                query = unread_query(family, body);
            } else {
                columns = table_columns(family, body);
            }
        }
        if query.is_none() {
            query = filled_by(family, c.rest());
        }
        return Ok(Statement::CreateTable {
            table,
            columns,
            partition_of,
            query,
        });
    }
    // The one that has the name is dropped with everything in it first.
    if replaces && c.eat_any(&["SCHEMA", "DATABASE"]) {
        c.eat(&["IF", "NOT", "EXISTS"]);
        return Ok(Statement::DropSchema(c.name()?));
    }
    // A stored definition or a new object: nothing that exists changes.
    match c.peek() {
        Some(token)
            if any_word(token, &OBJECTS)
                || any_word(token, &["EXTERNAL", "FOREIGN", "VIRTUAL"]) =>
        {
            Ok(Statement::Harmless)
        }
        Some(token) if token.is_word() => Ok(Statement::NotChecked(Why::NoRule(format!(
            "CREATE {}",
            token.text.to_ascii_uppercase()
        )))),
        _ => Err(c.stop()),
    }
}

fn begins_query(token: &Token<'_>) -> bool {
    token.kind == TokenKind::LParen
        || any_word(token, &["SELECT", "WITH", "VALUES", "TABLE", "EXECUTE"])
}

/// Why a query was not checked, if it was not.
fn unread_query(family: Family, tokens: &[Token<'_>]) -> Option<Why> {
    match classify(family, tokens) {
        Statement::Harmless => None,
        Statement::NotChecked(why) => Some(why),
        _ => Some(Why::NotRecognised("AS".into())),
    }
}

/// The same for the query of `CREATE TABLE … AS`, found behind the table's
/// name, columns and options. MySQL can leave out the AS.
fn filled_by(family: Family, tokens: &[Token<'_>]) -> Option<Why> {
    let mut depth = 0i32;
    let from = tokens.iter().enumerate().find_map(|(i, token)| {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ if depth == 0 && is_word(token, "AS") => return Some(i + 1),
            _ if is_word(token, "SELECT") => return Some(i),
            _ => {}
        }
        None
    })?;
    let query = &tokens[from..];
    if query.first().is_some_and(begins_query) {
        return unread_query(family, query);
    }
    // ClickHouse: `AS other ENGINE = Log()`, or `AS` and a table function.
    let source = query.split(|t| is_word(t, "ENGINE")).next()?;
    unknown_function(family, source, 0).map(Why::UnknownFunction)
}

/// `ONLINE`, `ONLINE = ON`, `ONLINE = ON (…)`; not `ONLINE = OFF`.
fn online(tokens: &[Token<'_>]) -> bool {
    tokens.iter().enumerate().any(|(i, token)| {
        is_word(token, "ONLINE")
            && !(tokens.get(i + 1).is_some_and(|t| t.text == "=")
                && tokens.get(i + 2).is_some_and(|t| is_word(t, "OFF")))
    })
}

fn table_columns(family: Family, body: &[Token<'_>]) -> Vec<Column> {
    const NOT_A_COLUMN: [&str; 13] = [
        "CONSTRAINT",
        "PRIMARY",
        "UNIQUE",
        "CHECK",
        "FOREIGN",
        "EXCLUDE",
        "LIKE",
        "INDEX",
        "KEY",
        "FULLTEXT",
        "SPATIAL",
        "PERIOD",
        "PROJECTION",
    ];
    let mut columns: Vec<Column> = at_commas(body)
        .into_iter()
        .filter(|part| !part.first().is_some_and(|t| any_word(t, &NOT_A_COLUMN)))
        .filter_map(|part| {
            let mut c = Cursor::new(part);
            let name = c.ident().ok()?;
            let mut column = column(family, name.clone(), &mut c).unwrap_or(Column {
                name,
                ..Column::default()
            });
            // The definition may not have been understood to its end.
            if column.references.is_none() && part.iter().any(|t| is_word(t, "REFERENCES")) {
                column.references = Some(Name::default());
            }
            Some(column)
        })
        .collect();
    // The columns of `PRIMARY KEY (a, b)` are NOT NULL too.
    for part in at_commas(body) {
        let mut c = Cursor::new(part);
        if c.eat(&["CONSTRAINT"]) && c.ident().is_err() || !c.eat(&["PRIMARY", "KEY"]) {
            continue;
        }
        c.eat_any(&["CLUSTERED", "NONCLUSTERED"]);
        for key in c.group().map(at_commas).unwrap_or_default() {
            let Ok(key) = Cursor::new(key).ident() else {
                continue;
            };
            for column in &mut columns {
                column.not_null |= column.name.eq_ignore_ascii_case(&key);
            }
        }
    }
    columns
}

fn drop(family: Family, c: &mut Cursor<'_, '_>) -> Result<Statement, Stop> {
    let external = c.eat_any(&["TEMPORARY", "TEMP", "FOREIGN", "EXTERNAL"]);
    if c.eat(&["TABLE"]) {
        c.eat(&["IF", "EXISTS"]);
        let names = c.names()?;
        return Ok(if external {
            Statement::Harmless
        } else {
            Statement::DropTable(names)
        });
    }
    if c.eat_any(&["SCHEMA", "DATABASE"]) {
        c.eat(&["IF", "EXISTS"]);
        return Ok(Statement::DropSchema(c.name()?));
    }
    if c.eat(&["INDEX"]) {
        let concurrently = c.eat(&["CONCURRENTLY"]);
        c.eat(&["IF", "EXISTS"]);
        return Ok(Statement::DropIndex {
            name: c.name()?,
            concurrently,
        });
    }
    if c.eat(&["MATERIALIZED", "VIEW"]) {
        c.rest();
        // In ClickHouse it can hold the only copy of its rows.
        return Ok(if family == Family::ClickHouse {
            Statement::NotChecked(Why::NoRule("DROP MATERIALIZED VIEW".into()))
        } else {
            Statement::Harmless
        });
    }
    if c.eat_any(&["OWNED", "TABLESPACE", "PARTITION"]) {
        return Ok(Statement::NotChecked(Why::NoRule(format!(
            "DROP {}",
            c.tokens
                .get(1)
                .map_or(String::new(), |t| t.text.to_ascii_uppercase())
        ))));
    }
    match c.peek() {
        // A type takes the columns that use it along, a user its tables.
        Some(token)
            if any_word(token, &OBJECTS) && !is_word(token, "VIEW") && c.rest_has("CASCADE") =>
        {
            Ok(Statement::NotChecked(Why::NoRule(format!(
                "DROP {} CASCADE",
                token.text.to_ascii_uppercase()
            ))))
        }
        Some(token) if any_word(token, &OBJECTS) => Ok(Statement::Harmless),
        Some(token) if token.is_word() => Ok(Statement::NotChecked(Why::NoRule(format!(
            "DROP {}",
            token.text.to_ascii_uppercase()
        )))),
        _ => Err(c.stop()),
    }
}

fn alter(family: Family, c: &mut Cursor<'_, '_>) -> Result<Statement, Stop> {
    if c.eat(&["TABLE"]) {
        return alter_table(family, c);
    }
    if c.eat(&["TYPE"]) {
        let name = c.name()?;
        return Ok(if c.eat(&["ADD", "VALUE"]) {
            Statement::AddEnumValue(name)
        } else if c.eat_any(&["OWNER", "RENAME"]) || c.eat(&["SET", "SCHEMA"]) {
            Statement::Harmless
        } else {
            Statement::NotChecked(Why::NoRule("ALTER TYPE".into()))
        });
    }
    if c.eat(&["VIEW"]) {
        c.eat(&["IF", "EXISTS"]);
        let name = c.name()?;
        if c.eat(&["SET", "SCHEMA"]) || c.eat(&["RENAME", "TO"]) {
            return Ok(Statement::RenameTable(name));
        }
        if c.eat(&["RENAME"]) {
            c.eat(&["COLUMN"]);
            return Ok(Statement::RenameColumn(format!("{name}.{}", c.ident()?)));
        }
        return Ok(Statement::Harmless);
    }
    if c.eat(&["SCHEMA"]) {
        let name = c.name()?;
        if c.eat(&["RENAME"]) {
            return Ok(Statement::RenameTable(name));
        }
        // SQL Server: `ALTER SCHEMA new TRANSFER [OBJECT::]old.t`.
        if c.eat(&["TRANSFER"]) {
            c.eat_any(&["OBJECT", "TYPE"]);
            while c.eat_symbol("::") || c.eat_symbol(":") {}
            return Ok(Statement::RenameTable(c.name()?));
        }
        return Ok(Statement::Harmless);
    }
    const HARMLESS: [&str; 22] = [
        "FUNCTION",
        "PROCEDURE",
        "PROC",
        "TRIGGER",
        "SEQUENCE",
        "ROLE",
        "USER",
        "LOGIN",
        "POLICY",
        "PUBLICATION",
        "SUBSCRIPTION",
        "EXTENSION",
        "DEFAULT",
        "AUTHORIZATION",
        "SESSION",
        "ROUTINE",
        "AGGREGATE",
        "SERVER",
        "EVENT",
        "PACKAGE",
        "GROUP",
        "STATISTICS",
    ];
    match c.peek() {
        Some(token) if any_word(token, &HARMLESS) => Ok(Statement::Harmless),
        Some(token) if token.is_word() => Ok(Statement::NotChecked(Why::NoRule(format!(
            "ALTER {}",
            token.text.to_ascii_uppercase()
        )))),
        _ => Err(c.stop()),
    }
}

fn alter_table(family: Family, c: &mut Cursor<'_, '_>) -> Result<Statement, Stop> {
    c.eat(&["IF", "EXISTS"]);
    c.eat(&["ONLY"]);
    let table = c.name()?;
    c.eat_symbol("*");
    if family == Family::ClickHouse && c.eat(&["ON", "CLUSTER"]) {
        c.ident()?;
    }
    let mut unchecked_rows = false;
    if c.eat(&["WITH", "NOCHECK"]) {
        unchecked_rows = true;
    } else {
        c.eat(&["WITH", "CHECK"]);
    }
    let rest = c.rest();
    if rest.is_empty() {
        return Err("the end".into());
    }
    let mut actions = Vec::new();
    let mut refuses_to_lock = false;
    let mut before = Verb::Other;
    for part in at_commas(rest) {
        let mut c = Cursor::new(part);
        if family.is_mysql_like()
            && let Some(option) = online_option(&mut c)
        {
            refuses_to_lock |= option;
            continue;
        }
        let read = actions_of(family, &mut c, &mut before, unchecked_rows);
        match read.and_then(|read| c.finished().map(|()| read)) {
            Ok(read) => actions.extend(read),
            Err(near) => actions.push(Action::Unknown(near)),
        }
    }
    Ok(Statement::AlterTable {
        table,
        actions,
        refuses_to_lock,
    })
}

/// MySQL's `ALGORITHM=…` and `LOCK=…`: whether it makes the server refuse
/// rather than block writes.
fn online_option(c: &mut Cursor<'_, '_>) -> Option<bool> {
    let algorithm = c.sees(&["ALGORITHM"]);
    if !algorithm && !c.sees(&["LOCK"]) {
        return None;
    }
    c.at += 1;
    c.eat_symbol("=");
    Some(if algorithm {
        c.eat(&["INSTANT"])
    } else {
        c.eat(&["NONE"])
    })
}

/// What the part before the last comma did: SQL Server lets the next part
/// leave the verb out (`ADD a int, b int`).
#[derive(Clone, Copy, PartialEq)]
enum Verb {
    Add,
    DropColumn,
    DropConstraint,
    Other,
}

fn actions_of(
    family: Family,
    c: &mut Cursor<'_, '_>,
    before: &mut Verb,
    unchecked_rows: bool,
) -> Result<Vec<Action>, Stop> {
    const VERBS: [&str; 26] = [
        "ADD", "DROP", "ALTER", "MODIFY", "CHANGE", "RENAME", "SET", "RESET", "OWNER", "ENABLE",
        "DISABLE", "VALIDATE", "ATTACH", "DETACH", "CONVERT", "ENGINE", "FORCE", "CLUSTER",
        "INHERIT", "REPLICA", "CHECK", "NOCHECK", "COMMENT", "UPDATE", "DELETE", "NO",
    ];
    // After a comma SQL Server goes on with the same verb, so a word there is
    // a name: `ADD a int, comment varchar(9)`.
    let goes_on = family == Family::SqlServer && *before != Verb::Other;
    let verb = !goes_on && c.peek().is_some_and(|t| any_word(t, &VERBS));
    if !verb && family == Family::SqlServer {
        return match *before {
            Verb::Add => added(family, c, unchecked_rows),
            Verb::DropColumn => {
                c.eat(&["COLUMN"]);
                Ok(vec![Action::DropColumn(c.ident()?)])
            }
            Verb::DropConstraint if c.eat(&["COLUMN"]) => {
                *before = Verb::DropColumn;
                Ok(vec![Action::DropColumn(c.ident()?)])
            }
            Verb::DropConstraint => {
                c.eat(&["CONSTRAINT"]);
                c.ident()?;
                Ok(vec![Action::Harmless])
            }
            Verb::Other => Err(c.stop()),
        };
    }
    *before = Verb::Other;
    if c.eat(&["ADD"]) {
        *before = Verb::Add;
        return added(family, c, unchecked_rows);
    }
    if c.eat(&["DROP"]) {
        return dropped(family, c, before);
    }
    if c.eat(&["ALTER"]) {
        return altered(family, c).map(|action| vec![action]);
    }
    if c.eat(&["MODIFY"]) {
        c.eat(&["COLUMN"]);
        c.eat(&["IF", "EXISTS"]);
        // Oracle: `MODIFY (a NUMBER, b DATE)`.
        if c.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
            let group = c.group()?;
            return at_commas(group)
                .into_iter()
                .map(|part| {
                    let mut c = Cursor::new(part);
                    let action = changed(family, &mut c)?;
                    c.finished().map(|()| action)
                })
                .collect();
        }
        // Rows that are too old by the new rule are deleted.
        if family == Family::ClickHouse && c.eat(&["TTL"]) {
            c.rest();
            return Ok(vec![Action::Mutation("MODIFY TTL".into())]);
        }
        if c.eat_any(&["ORDER", "SETTING", "COMMENT", "QUERY"]) {
            c.rest();
            return Ok(vec![Action::Harmless]);
        }
        return changed(family, c).map(|action| vec![action]);
    }
    if c.eat(&["CHANGE"]) {
        c.eat(&["COLUMN"]);
        c.eat(&["IF", "EXISTS"]);
        let old = c.ident()?;
        let new = c.ident()?;
        let column = column(family, new.clone(), c)?;
        let mut actions = vec![Action::ChangeColumn {
            name: old.clone(),
            column,
            online: false,
        }];
        if !old.eq_ignore_ascii_case(&new) {
            actions.push(Action::RenameColumn(old));
        }
        return Ok(actions);
    }
    if c.eat(&["RENAME"]) {
        if c.eat_any(&["CONSTRAINT", "INDEX", "KEY", "PARTITION"]) {
            c.rest();
            return Ok(vec![Action::Harmless]);
        }
        if c.eat_any(&["TO", "AS"]) {
            c.name()?;
            return Ok(vec![Action::RenameTable]);
        }
        c.eat(&["COLUMN"]);
        c.eat(&["IF", "EXISTS"]);
        let old = c.ident()?;
        if c.done() {
            // MySQL: `RENAME new_name`.
            return Ok(vec![Action::RenameTable]);
        }
        if !c.eat(&["TO"]) {
            return Err(c.stop());
        }
        c.ident()?;
        return Ok(vec![Action::RenameColumn(old)]);
    }
    if c.eat(&["SET"]) {
        return Ok(vec![set_action(c)?]);
    }
    if c.eat(&["VALIDATE", "CONSTRAINT"]) {
        return Ok(vec![Action::ValidateConstraint(c.ident()?)]);
    }
    if c.eat(&["ATTACH", "PARTITION"]) {
        c.rest();
        return Ok(vec![Action::Unknown("ATTACH PARTITION".into())]);
    }
    if c.eat(&["DETACH", "PARTITION"]) {
        c.name()?;
        let concurrently = c.eat(&["CONCURRENTLY"]);
        c.eat(&["FINALIZE"]);
        return Ok(vec![Action::DetachPartition { concurrently }]);
    }
    if c.eat(&["CONVERT", "TO"]) {
        c.rest();
        return Ok(vec![Action::ConvertCharset]);
    }
    if c.eat(&["ENGINE"]) {
        c.rest();
        return Ok(vec![Action::Rewrite("ENGINE".into())]);
    }
    if c.sees(&["FORCE", "ROW"]) || c.sees(&["NO", "FORCE"]) || c.sees(&["NO", "INHERIT"]) {
        c.rest();
        return Ok(vec![Action::Harmless]);
    }
    if c.eat(&["FORCE"]) {
        return Ok(vec![Action::Rewrite("FORCE".into())]);
    }
    if family == Family::ClickHouse && (c.sees(&["UPDATE"]) || c.sees(&["DELETE"])) {
        let what = c.peek().map_or("", |t| t.text).to_ascii_uppercase();
        c.rest();
        return Ok(vec![Action::Mutation(what)]);
    }
    if c.eat_any(&[
        "OWNER", "ENABLE", "DISABLE", "RESET", "REPLICA", "INHERIT", "CLUSTER", "COMMENT",
        "NOCHECK",
    ]) || c.eat(&["AUTO_INCREMENT"])
    {
        c.rest();
        return Ok(vec![Action::Harmless]);
    }
    // SQL Server: `[WITH CHECK] CHECK CONSTRAINT name` trusts it again.
    if c.eat(&["CHECK", "CONSTRAINT"]) {
        return Ok(vec![Action::ValidateConstraint(c.ident()?)]);
    }
    Err(c.stop())
}

fn set_action(c: &mut Cursor<'_, '_>) -> Result<Action, Stop> {
    if c.eat_any(&["LOGGED", "UNLOGGED"]) {
        return Ok(Action::Rewrite("SET LOGGED".into()));
    }
    if c.eat(&["TABLESPACE"]) {
        c.rest();
        return Ok(Action::Rewrite("SET TABLESPACE".into()));
    }
    if c.eat(&["ACCESS", "METHOD"]) {
        c.rest();
        return Ok(Action::Rewrite("SET ACCESS METHOD".into()));
    }
    if c.eat(&["SCHEMA"]) {
        c.ident()?;
        return Ok(Action::RenameTable);
    }
    if c.eat(&["UNUSED"]) {
        c.eat(&["COLUMN"]);
        let name = match c.group() {
            Ok(group) => join(group),
            Err(_) => c.ident()?,
        };
        c.rest();
        return Ok(Action::DropColumn(name));
    }
    if c.eat(&["WITHOUT"]) || c.skip_group() {
        c.rest();
        return Ok(Action::Harmless);
    }
    Err(c.stop())
}

fn added(
    family: Family,
    c: &mut Cursor<'_, '_>,
    unchecked_rows: bool,
) -> Result<Vec<Action>, Stop> {
    if c.sees(&["PARTITION"]) || c.sees(&["PROJECTION"]) {
        c.rest();
        return Ok(vec![Action::Harmless]);
    }
    let name = if c.eat(&["CONSTRAINT"]) {
        // MySQL allows `ADD CONSTRAINT FOREIGN KEY`.
        match c.peek() {
            Some(t) if any_word(t, &["FOREIGN", "CHECK", "PRIMARY", "UNIQUE"]) => String::new(),
            _ => c.ident()?,
        }
    } else {
        String::new()
    };
    if c.peek()
        .is_some_and(|t| any_word(t, &["FOREIGN", "CHECK", "PRIMARY", "UNIQUE", "EXCLUDE"]))
        || !name.is_empty()
    {
        return Ok(vec![constraint(name, c, unchecked_rows)?]);
    }
    let special = c.eat_any(&["FULLTEXT", "SPATIAL"]);
    if c.eat_any(&["INDEX", "KEY"]) || special {
        let name = c.ident().unwrap_or_default();
        c.rest();
        return Ok(vec![Action::AddIndex { name, special }]);
    }
    let named = c.eat(&["COLUMN"]);
    c.eat(&["IF", "NOT", "EXISTS"]);
    if !named || c.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
        // MySQL and Oracle: `ADD (a int, b int)`.
        if let Ok(group) = c.group() {
            return at_commas(group)
                .into_iter()
                .map(|part| {
                    let mut c = Cursor::new(part);
                    let name = c.ident()?;
                    let column = column(family, name, &mut c)?;
                    c.finished().map(|()| Action::AddColumn(column))
                })
                .collect();
        }
    }
    let name = c.ident()?;
    Ok(vec![Action::AddColumn(column(family, name, c)?)])
}

fn constraint(name: String, c: &mut Cursor<'_, '_>, unchecked_rows: bool) -> Result<Action, Stop> {
    let mut using_index = false;
    let kind = if c.eat(&["FOREIGN", "KEY"]) {
        ConstraintKind::ForeignKey
    } else if c.eat(&["CHECK"]) {
        ConstraintKind::Check(join(c.group()?).to_ascii_uppercase())
    } else if c.eat(&["PRIMARY", "KEY"]) {
        ConstraintKind::PrimaryKey
    } else if c.eat(&["UNIQUE"]) {
        ConstraintKind::Unique
    } else if c.eat(&["EXCLUDE"]) {
        ConstraintKind::Exclude
    } else if c.eat(&["NOT", "NULL"]) {
        ConstraintKind::NotNull(c.ident()?)
    } else if c.eat(&["DEFAULT"]) {
        // SQL Server: a default for later rows.
        c.rest();
        return Ok(Action::Harmless);
    } else {
        return Err(c.stop());
    };
    let rest = c.rest();
    let mut words = Cursor::new(rest);
    let mut not_valid = unchecked_rows;
    while !words.done() {
        if words.eat(&["USING", "INDEX"]) {
            using_index = !words.sees(&["TABLESPACE"]);
        } else if words.eat(&["NOT", "VALID"])
            || words.eat(&["NOT", "ENFORCED"])
            || words.eat(&["NOVALIDATE"])
        {
            not_valid = true;
        } else {
            words.at += 1;
        }
    }
    Ok(Action::AddConstraint {
        name,
        kind,
        not_valid,
        using_index,
        online: online(rest),
    })
}

fn dropped(family: Family, c: &mut Cursor<'_, '_>, before: &mut Verb) -> Result<Vec<Action>, Stop> {
    if c.eat(&["PRIMARY", "KEY"]) {
        c.rest();
        return Ok(vec![Action::DropPrimaryKey]);
    }
    if c.eat(&["PARTITION"]) || c.eat(&["PART"]) {
        return Ok(vec![Action::DropPartition(join(c.rest()))]);
    }
    if c.eat(&["UNUSED"]) {
        c.rest();
        return Ok(vec![Action::DropColumn("the unused columns".into())]);
    }
    if c.eat(&["CONSTRAINT"]) {
        *before = Verb::DropConstraint;
        c.eat(&["IF", "EXISTS"]);
        c.ident()?;
        // SQL Server: `WITH (ONLINE = ON)`.
        if !c.sees(&["COLUMN"]) {
            c.rest();
        }
        return Ok(vec![Action::Harmless]);
    }
    if c.eat(&["FOREIGN", "KEY"]) || c.eat_any(&["INDEX", "KEY", "CHECK", "PROJECTION"]) {
        c.eat(&["IF", "EXISTS"]);
        c.ident()?;
        c.rest();
        return Ok(vec![Action::Harmless]);
    }
    let named = c.eat(&["COLUMN"]);
    if named {
        *before = Verb::DropColumn;
    }
    c.eat(&["IF", "EXISTS"]);
    // Oracle: `DROP (a, b)`.
    if family == Family::Oracle
        && let Ok(group) = c.group()
    {
        c.rest();
        return at_commas(group)
            .into_iter()
            .map(|part| Ok(Action::DropColumn(Cursor::new(part).ident()?)))
            .collect();
    }
    let name = c.ident()?;
    if !named && family == Family::SqlServer {
        // SQL Server drops a constraint when neither word is given.
        *before = Verb::DropConstraint;
        return Ok(vec![Action::Harmless]);
    }
    c.eat(&["CASCADE", "CONSTRAINTS"]);
    c.eat_any(&["CASCADE", "RESTRICT", "INVALIDATE"]);
    if c.eat(&["CHECKPOINT"]) {
        c.rest();
    }
    Ok(vec![Action::DropColumn(name)])
}

fn altered(family: Family, c: &mut Cursor<'_, '_>) -> Result<Action, Stop> {
    if c.eat_any(&["CONSTRAINT", "INDEX", "CHECK"]) {
        c.rest();
        return Ok(Action::Harmless);
    }
    c.eat(&["COLUMN"]);
    let name = c.ident()?;
    if family == Family::SqlServer {
        if c.eat_any(&["ADD", "DROP"]) {
            c.rest();
            return Ok(Action::Harmless);
        }
        let mut column = column(family, name.clone(), c)?;
        // Left out, the column becomes nullable; that is not our question.
        column.default = ColumnDefault::None;
        let online = online(c.rest());
        return Ok(Action::ChangeColumn {
            name,
            column,
            online,
        });
    }
    if c.eat(&["SET", "DATA", "TYPE"]) || c.eat(&["TYPE"]) {
        let mut column = Column {
            name: name.clone(),
            data_type: data_type(c),
            ..Column::default()
        };
        if column.data_type.is_empty() {
            return Err(c.stop());
        }
        if c.eat(&["COLLATE"]) {
            column.collation = Some(c.name()?.to_string());
        }
        if c.eat(&["USING"]) {
            c.rest();
        }
        column.default = ColumnDefault::None;
        return Ok(Action::ChangeColumn {
            name,
            column,
            online: false,
        });
    }
    if c.eat(&["SET", "NOT", "NULL"]) {
        return Ok(Action::SetNotNull(name));
    }
    if c.eat(&["SET", "EXPRESSION"]) {
        c.rest();
        return Ok(Action::Rewrite("SET EXPRESSION".into()));
    }
    // DEFAULT, STATISTICS, STORAGE, COMPRESSION, GENERATED, NOT NULL and the
    // rest only change what the catalog says.
    if c.eat_any(&["SET", "DROP", "RESET", "ADD", "RESTART"]) {
        c.rest();
        return Ok(Action::Harmless);
    }
    Err(c.stop())
}

/// `MODIFY`: the new definition of a column.
fn changed(family: Family, c: &mut Cursor<'_, '_>) -> Result<Action, Stop> {
    let name = c.ident()?;
    // ClickHouse: `MODIFY COLUMN c REMOVE TTL`, `c COMMENT '…'`.
    if family == Family::ClickHouse && c.eat_any(&["REMOVE", "MODIFY", "RESET"]) {
        c.rest();
        return Ok(Action::Harmless);
    }
    let column = column(family, name.clone(), c)?;
    let online = online(c.rest());
    Ok(Action::ChangeColumn {
        name,
        column,
        online,
    })
}

const AFTER_TYPE: [&str; 40] = [
    "NOT",
    "NULL",
    "DEFAULT",
    "PRIMARY",
    "UNIQUE",
    "REFERENCES",
    "CHECK",
    "CONSTRAINT",
    "GENERATED",
    "AS",
    "IDENTITY",
    "AUTO_INCREMENT",
    "AUTOINCREMENT",
    "COMMENT",
    "COLLATE",
    "FIRST",
    "AFTER",
    "CODEC",
    "TTL",
    "MATERIALIZED",
    "ALIAS",
    "EPHEMERAL",
    "ON",
    "VIRTUAL",
    "STORED",
    "PERSISTED",
    "ENABLE",
    "DISABLE",
    "USING",
    "CHARSET",
    "SPARSE",
    "INVISIBLE",
    "VISIBLE",
    "KEY",
    "ROWGUIDCOL",
    "COMPRESSION",
    "STORAGE",
    "MASKED",
    "ENCRYPTED",
    "SETTINGS",
];

/// Words that may follow the first word of a type.
const IN_TYPE: [&str; 21] = [
    "PRECISION",
    "VARYING",
    "UNSIGNED",
    "SIGNED",
    "ZEROFILL",
    "WITH",
    "WITHOUT",
    "TIME",
    "LOCAL",
    "ZONE",
    "ARRAY",
    "LARGE",
    "OBJECT",
    "CHARACTER",
    "CHAR",
    "RAW",
    "YEAR",
    "MONTH",
    "DAY",
    "TO",
    "SECOND",
];

/// The words of a type, as written; empty when a clause stands there.
fn data_type(c: &mut Cursor<'_, '_>) -> String {
    let from = c.at;
    if c.peek().is_none_or(|t| any_word(t, &AFTER_TYPE)) || c.name().is_err() {
        return String::new();
    }
    while let Some(token) = c.peek() {
        // `CHARACTER SET utf8mb4`, and SQL Server's `WITH (ONLINE = ON)`.
        let next_is = |words: &[&str]| c.peek_at(1).is_some_and(|t| any_word(t, words));
        if is_word(token, "CHARACTER") && next_is(&["SET"])
            || is_word(token, "WITH") && !next_is(&["TIME", "LOCAL"])
        {
            break;
        }
        if token.kind == TokenKind::LParen {
            if !c.skip_group() {
                break;
            }
        } else if any_word(token, &IN_TYPE) || matches!(token.text, "[" | "]" | "[]") {
            c.at += 1;
        } else {
            break;
        }
    }
    join(&c.tokens[from..c.at])
}

/// What follows a column's name.
fn column(family: Family, name: String, c: &mut Cursor<'_, '_>) -> Result<Column, Stop> {
    let mut column = Column {
        name,
        data_type: data_type(c),
        ..Column::default()
    };
    if ["serial", "bigserial", "smallserial"]
        .iter()
        .any(|serial| column.data_type.eq_ignore_ascii_case(serial))
    {
        column.default = ColumnDefault::PerRow("nextval".into());
        column.not_null = true;
        // MySQL: BIGINT UNSIGNED NOT NULL AUTO_INCREMENT UNIQUE.
        column.identity = family.is_mysql_like();
        column.unique = family.is_mysql_like();
    }
    while let Some(token) = c.peek() {
        if c.eat(&["NOT", "NULL"]) {
            column.not_null = true;
            // PostgreSQL 18: `NOT NULL NOT VALID`; SQLite: `ON CONFLICT x`.
            c.eat(&["NOT", "VALID"]);
        } else if c.eat(&["NULL"]) {
        } else if c.eat(&["DEFAULT"]) {
            // Oracle: `DEFAULT ON NULL [FOR INSERT ONLY] expression`.
            if c.eat(&["ON", "NULL"]) {
                c.eat(&["FOR", "INSERT", "ONLY"]);
            }
            column.default = default_value(c)?;
        } else if c.eat(&["GENERATED", "ALWAYS", "AS", "IDENTITY"])
            || c.eat(&["GENERATED", "BY", "DEFAULT", "AS", "IDENTITY"])
            || c.eat(&["GENERATED", "BY", "DEFAULT", "ON", "NULL", "AS", "IDENTITY"])
            || c.eat_any(&["IDENTITY", "AUTO_INCREMENT", "AUTOINCREMENT"])
        {
            column.identity = true;
            c.skip_group();
        } else if c.eat(&["GENERATED", "ALWAYS", "AS"]) || c.eat(&["AS"]) {
            c.group()?;
            if c.eat_any(&["STORED", "PERSISTED"]) {
                column.stored_generated = true;
            } else {
                c.eat(&["VIRTUAL"]);
                column.virtual_generated = true;
            }
        } else if c.eat(&["PRIMARY", "KEY"]) {
            column.primary_key = true;
            c.eat_any(&["ASC", "DESC", "CLUSTERED", "NONCLUSTERED"]);
        } else if c.eat(&["UNIQUE"]) {
            column.unique = true;
            c.eat_any(&["KEY", "CLUSTERED", "NONCLUSTERED"]);
        } else if c.eat(&["KEY"]) {
            column.primary_key = true;
        } else if c.eat(&["REFERENCES"]) {
            column.references = Some(c.name()?);
            c.skip_group();
            while c.eat(&["ON", "DELETE"]) || c.eat(&["ON", "UPDATE"]) {
                if !(c.eat(&["SET", "NULL"])
                    || c.eat(&["SET", "DEFAULT"])
                    || c.eat(&["NO", "ACTION"]))
                {
                    c.ident()?;
                }
            }
            c.eat(&["NOT", "VALID"]);
            c.eat(&["NOT", "DEFERRABLE"]);
            c.eat(&["DEFERRABLE"]);
            if c.eat(&["INITIALLY"]) {
                c.ident()?;
            }
        } else if c.eat(&["CHECK"]) {
            c.group()?;
            column.check = true;
        } else if c.eat_any(&["CONSTRAINT", "AFTER"]) {
            c.name()?;
        } else if c.eat(&["CHARSET"]) || c.eat(&["CHARACTER", "SET"]) {
            c.eat_symbol("=");
            column.character_set = Some(c.name()?.to_string());
        } else if c.eat(&["COLLATE"]) {
            c.eat_symbol("=");
            column.collation = Some(c.name()?.to_string());
        } else if c.eat(&["COMMENT"]) {
            c.at += 1;
        } else if c.eat(&["ON", "UPDATE"]) {
            c.ident()?;
            c.skip_group();
        } else if c.eat(&["ON", "CONFLICT"]) {
            c.ident()?;
        } else if c.eat_any(&["CODEC"]) {
            c.group()?;
        } else if family == Family::SqlServer && c.sees(&["WITH"]) {
            // `WITH VALUES`, `WITH (ONLINE = ON)`: the caller reads the rest.
            if c.eat(&["WITH", "VALUES"]) {
                continue;
            }
            break;
        } else if c.eat_any(&[
            "FIRST",
            "ENABLE",
            "DISABLE",
            "VALIDATE",
            "NOVALIDATE",
            "SPARSE",
            "INVISIBLE",
            "VISIBLE",
            "ROWGUIDCOL",
            "VIRTUAL",
            "STORED",
        ]) {
        } else {
            return Err(excerpt(token.text, 40));
        }
    }
    Ok(column)
}

/// Functions that give a new value for each row.
const PER_ROW: [&str; 14] = [
    "random",
    "gen_random_uuid",
    "uuid_generate_v1",
    "uuid_generate_v1mc",
    "uuid_generate_v4",
    "uuidv4",
    "uuidv7",
    "clock_timestamp",
    "timeofday",
    "nextval",
    "newid",
    "newsequentialid",
    "rand",
    "uuid",
];

/// Functions that give one value for the whole statement.
const PER_STATEMENT: [&str; 22] = [
    "now",
    "current_timestamp",
    "current_date",
    "current_time",
    "localtimestamp",
    "localtime",
    "transaction_timestamp",
    "statement_timestamp",
    "getdate",
    "getutcdate",
    "sysdatetime",
    "sysutcdatetime",
    "sysdatetimeoffset",
    "current_user",
    "session_user",
    "user",
    "sysdate",
    "systimestamp",
    "timezone",
    "to_timestamp",
    "make_interval",
    "convert",
];

fn default_value(c: &mut Cursor<'_, '_>) -> Result<ColumnDefault, Stop> {
    let from = c.at;
    let mut value = ColumnDefault::Constant;
    while let Some(token) = c.peek() {
        let first = c.at == from;
        // `NULL` and `NOT` begin the next clause unless they are the value.
        if !first && (any_word(token, &AFTER_TYPE) || is_word(token, "WITH")) {
            break;
        }
        if token.kind == TokenKind::LParen {
            let group = c.group()?;
            value = worse(value, function_in(group));
            continue;
        }
        let call = function_at(c.tokens, c.at);
        value = worse(value, call);
        c.at += 1;
    }
    match &c.tokens[from..c.at] {
        [] => Err(c.stop()),
        [only] if is_word(only, "NULL") => Ok(ColumnDefault::Null),
        [null, cast, ..] if is_word(null, "NULL") && cast.text.starts_with(':') => {
            Ok(ColumnDefault::Null)
        }
        _ => Ok(value),
    }
}

fn function_in(tokens: &[Token<'_>]) -> ColumnDefault {
    (0..tokens.len()).fold(ColumnDefault::Constant, |value, at| {
        worse(value, function_at(tokens, at))
    })
}

/// The function called at `at`, unless it is the name of a type in a cast.
fn function_at(tokens: &[Token<'_>], at: usize) -> ColumnDefault {
    let token = &tokens[at];
    let called = tokens
        .get(at + 1)
        .is_some_and(|t| t.kind == TokenKind::LParen);
    let cast = at > 0 && (tokens[at - 1].text.ends_with(':') || is_word(&tokens[at - 1], "AS"));
    if !token.is_word() || !called || cast {
        return ColumnDefault::Constant;
    }
    let name = token.ident_text().to_ascii_lowercase();
    if PER_ROW.contains(&name.as_str()) {
        ColumnDefault::PerRow(name)
    } else if PER_STATEMENT.contains(&name.as_str())
        || matches!(
            token.kind,
            TokenKind::Ident(IdentQuote::None) | TokenKind::Keyword
        ) && [
            "cast",
            "json_object",
            "json_array",
            "coalesce",
            "array",
            "concat",
            "varchar",
            "char",
            "numeric",
            "decimal",
            "row",
            "interval",
        ]
        .contains(&name.as_str())
    {
        ColumnDefault::Constant
    } else {
        ColumnDefault::Unknown(name)
    }
}

fn worse(a: ColumnDefault, b: ColumnDefault) -> ColumnDefault {
    match (&a, &b) {
        (ColumnDefault::PerRow(_), _) => a,
        (_, ColumnDefault::PerRow(_)) => b,
        (ColumnDefault::Unknown(_), _) => a,
        _ => b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(db: DatabaseType, sql: &str) -> Statement {
        let mut all = read(db, sql);
        assert_eq!(all.len(), 1, "{sql}: {all:?}");
        all.remove(0).statement
    }

    fn actions(db: DatabaseType, sql: &str) -> Vec<Action> {
        match one(db, sql) {
            Statement::AlterTable { actions, .. } => actions,
            other => panic!("{sql}: {other:?}"),
        }
    }

    const PG: DatabaseType = DatabaseType::Postgres;

    #[test]
    fn what_is_not_recognised_is_never_harmless() {
        for (db, sql) in [
            (PG, "FROBNICATE TABLE t"),
            (PG, "DO $$ BEGIN DROP TABLE t; END $$"),
            (PG, "ALTER DOMAIN d ADD CHECK (VALUE > 0)"),
            (PG, "CALL do_migration()"),
            (PG, "ALTER TABLE"),
            (PG, "DROP TABLE 'unterminated"),
            (
                DatabaseType::Oracle,
                "BEGIN EXECUTE IMMEDIATE 'DROP TABLE t'; END;\n/",
            ),
            (DatabaseType::SqlServer, "EXEC('DROP TABLE t')"),
        ] {
            for found in read(db, sql) {
                assert!(
                    matches!(found.statement, Statement::NotChecked(_)),
                    "{sql}: {:?}",
                    found.statement
                );
            }
        }
        for sql in [
            "ALTER TABLE t FLUMMOX x",
            "ALTER TABLE t ADD COLUMN a int WIBBLE",
            "ALTER TABLE t ATTACH PARTITION p FOR VALUES IN (1)",
        ] {
            assert!(
                matches!(actions(PG, sql)[..], [Action::Unknown(_)]),
                "{sql}: {:?}",
                actions(PG, sql)
            );
        }
    }

    #[test]
    fn a_column_is_read_with_its_type_and_clauses() {
        let sql = "ALTER TABLE public.t ADD COLUMN IF NOT EXISTS \"Na me\" numeric(12, 2) NOT NULL DEFAULT 0 CHECK (a > 0), ADD b timestamp with time zone";
        let found = actions(PG, sql);
        let [Action::AddColumn(a), Action::AddColumn(b)] = &found[..] else {
            panic!("{found:?}");
        };
        assert_eq!(
            (a.name.as_str(), a.data_type.as_str()),
            ("Na me", "numeric(12,2)")
        );
        assert!(a.not_null);
        assert_eq!(a.default, ColumnDefault::Constant);
        assert_eq!(b.data_type, "timestamp with time zone");
        assert_eq!(b.default, ColumnDefault::None);
    }

    #[test]
    fn defaults_are_told_apart_by_their_functions() {
        let of = |default: &str| {
            let sql = format!("ALTER TABLE t ADD c text DEFAULT {default} NOT NULL");
            match actions(PG, &sql).remove(0) {
                Action::AddColumn(c) => {
                    assert!(c.not_null, "{sql}");
                    c.default
                }
                other => panic!("{other:?}"),
            }
        };
        assert_eq!(of("'x'::varchar(10)"), ColumnDefault::Constant);
        assert_eq!(of("now()"), ColumnDefault::Constant);
        assert_eq!(of("NULL"), ColumnDefault::Null);
        assert_eq!(
            of("gen_random_uuid()"),
            ColumnDefault::PerRow("gen_random_uuid".into())
        );
        assert_eq!(
            of("(random() * 10)"),
            ColumnDefault::PerRow("random".into())
        );
        assert_eq!(of("my_id()"), ColumnDefault::Unknown("my_id".into()));
    }

    #[test]
    fn sql_server_needs_no_semicolons_and_no_repeated_verbs() {
        let db = DatabaseType::SqlServer;
        let sql = "IF COL_LENGTH('t', 'a') IS NULL\n  ALTER TABLE dbo.t ADD a int NULL, b int NOT NULL\nALTER TABLE t\n  DROP COLUMN c, d\nGO\nEXEC sp_rename 'dbo.t.x', 'y', 'COLUMN'";
        let found: Vec<Statement> = read(db, sql).into_iter().map(|l| l.statement).collect();
        assert_eq!(found[0], Statement::Harmless);
        assert!(
            matches!(&found[1], Statement::AlterTable { actions, .. }
                if matches!(&actions[..], [Action::AddColumn(_), Action::AddColumn(b)] if b.not_null)),
            "{found:?}"
        );
        assert!(
            matches!(&found[2], Statement::AlterTable { actions, .. }
                if *actions == [Action::DropColumn("c".into()), Action::DropColumn("d".into())]),
            "{found:?}"
        );
        assert_eq!(found[3], Statement::RenameColumn("dbo.t.x".into()));
    }

    #[test]
    fn mysql_options_say_whether_the_server_may_lock() {
        let db = DatabaseType::MySql;
        let sql = "ALTER TABLE `t` MODIFY COLUMN `c` varchar(50) CHARACTER SET utf8mb4 NOT NULL DEFAULT '' COMMENT 'a, b' AFTER `x`, ALGORITHM=INPLACE, LOCK=NONE";
        let Statement::AlterTable {
            actions,
            refuses_to_lock,
            ..
        } = one(db, sql)
        else {
            panic!();
        };
        assert!(refuses_to_lock);
        assert!(
            matches!(&actions[..], [Action::ChangeColumn { column, .. }] if column.data_type == "varchar(50)")
        );
    }

    #[test]
    fn oracle_lists_in_parentheses_are_read() {
        let db = DatabaseType::Oracle;
        assert_eq!(
            actions(db, "ALTER TABLE t DROP (a, b)"),
            [
                Action::DropColumn("a".into()),
                Action::DropColumn("b".into())
            ]
        );
        assert!(matches!(
            &actions(
                db,
                "ALTER TABLE t MODIFY (a VARCHAR2(20 CHAR), b NUMBER(10))"
            )[..],
            [Action::ChangeColumn { .. }, Action::ChangeColumn { .. }]
        ));
    }

    #[test]
    fn sql_plus_lines_that_run_a_file_are_not_passed_over() {
        let sql = "PROMPT it's time\n@drop_all.sql\nCREATE TABLE a (b NUMBER);\n  @@more.sql x\n/* @not.sql\n@nor.sql */\n-- @this.sql\nstart last.sql\nHOST rm x\n";
        let found = read(DatabaseType::Oracle, sql);
        let texts: Vec<&str> = found.iter().map(|l| &sql[l.start..l.end]).collect();
        assert_eq!(
            texts,
            [
                "@drop_all.sql",
                "CREATE TABLE a (b NUMBER)",
                "@@more.sql x",
                "start last.sql",
                "HOST rm x"
            ]
        );
        let unchecked = found
            .iter()
            .filter(|l| matches!(l.statement, Statement::NotChecked(Why::RunsCode(_))));
        assert_eq!(unchecked.count(), 4);
        let query = "SELECT a FROM t\nSTART WITH a = 1 CONNECT BY PRIOR a = b;";
        assert_eq!(read(DatabaseType::Oracle, query).len(), 1);
    }

    #[test]
    fn spans_point_at_the_statement_without_the_comment_above() {
        let sql = "-- why\nDROP TABLE a;\n\n/* x */ TRUNCATE b;";
        let found = read(PG, sql);
        assert_eq!(&sql[found[0].start..found[0].end], "DROP TABLE a");
        assert_eq!(&sql[found[1].start..found[1].end], "TRUNCATE b");
    }

    #[test]
    fn rows_are_all_changed_only_without_a_where() {
        assert!(matches!(
            one(PG, "UPDATE t SET a = 1"),
            Statement::AllRows(_)
        ));
        assert_eq!(one(PG, "UPDATE t SET a = 1 WHERE b"), Statement::Harmless);
        assert!(matches!(
            one(PG, "WITH x AS (SELECT 1 WHERE true) DELETE FROM t"),
            Statement::AllRows(_)
        ));
        // The WHERE belongs to the subquery, and the CTE deletes.
        for sql in [
            "UPDATE t SET a = (SELECT b FROM u WHERE u.id = 1)",
            "WITH x AS (DELETE FROM t RETURNING *) INSERT INTO u SELECT * FROM x",
        ] {
            assert!(matches!(one(PG, sql), Statement::AllRows(_)), "{sql}");
        }
    }

    #[test]
    fn a_dangerous_statement_does_not_hide_behind_another() {
        let db = DatabaseType::SqlServer;
        for sql in [
            "SET NOCOUNT ON\nDROP TABLE t",
            "SET XACT_ABORT ON DROP TABLE t",
            "DECLARE @x int DROP TABLE t",
            "SELECT 1 DROP TABLE t",
            "IF 1 = 1\nBEGIN\n  DROP TABLE t\nEND",
            "WITH x AS (SELECT 1 a) SELECT * FROM x WHERE a IN (1)\nDROP TABLE t",
            "WITH x AS (SELECT 1 a) INSERT INTO u (a) VALUES (1)\nDROP TABLE t",
        ] {
            let found = read(db, sql);
            assert!(
                found
                    .iter()
                    .any(|l| l.statement == Statement::DropTable(vec![Name(vec!["t".into()])])),
                "{sql}: {found:?}"
            );
        }
        let found = read(db, "SET IDENTITY_INSERT t ON\nDELETE FROM t");
        assert!(matches!(found[1].statement, Statement::AllRows(_)));
        // MySQL runs this comment.
        let sql = "/*!50001 DROP TABLE t */;";
        let found = read(DatabaseType::MySql, sql);
        assert!(matches!(found[0].statement, Statement::DropTable(_)));
        assert_eq!(&sql[found[0].start..found[0].end], "DROP TABLE t");
        assert!(read(PG, sql).is_empty());
    }

    #[test]
    fn t_sql_that_goes_on_is_not_cut() {
        let db = DatabaseType::SqlServer;
        for sql in [
            "ALTER TABLE t ADD CONSTRAINT f FOREIGN KEY (a) REFERENCES u (id)\n  ON\n  DELETE CASCADE",
            "MERGE t USING s ON t.id = s.id\nWHEN MATCHED THEN\n  UPDATE SET a = 1;",
            "GRANT SELECT,\n  DELETE ON t TO r",
            "WITH x (a) AS (SELECT 1)\nDELETE FROM t WHERE a IN (SELECT a FROM x)",
            "ALTER PROCEDURE p AS\nBEGIN\n  DROP TABLE t\nEND",
            "UPDATE t SET a = CASE WHEN b = 1 THEN 1 ELSE 2 END WHERE c = 1",
        ] {
            let found = read(db, sql);
            assert_eq!(found.len(), 1, "{sql}: {found:?}");
            assert!(
                !matches!(found[0].statement, Statement::NotChecked(_)),
                "{sql}"
            );
        }
        let long = format!(
            "GRANT {}SELECT ON t TO app",
            "SELECT, DELETE, ".repeat(5_000)
        );
        assert_eq!(
            whole_statements(&long, Dialect::SqlServer),
            [(0, long.len())]
        );
        let sql = "GRANT SELECT, INSERT, UPDATE, DELETE ON t TO app";
        assert_eq!(one(db, sql), Statement::Harmless);
        assert_eq!(one(PG, sql), Statement::Harmless);
        // The column list ends where the block does.
        let found = read(db, "IF 1 = 1 BEGIN ALTER TABLE t ADD a int NULL END");
        assert!(
            found.iter().all(|l| match &l.statement {
                Statement::AlterTable { actions, .. } =>
                    matches!(&actions[..], [Action::AddColumn(_)]),
                other => *other == Statement::Harmless,
            }),
            "{found:?}"
        );
    }

    #[test]
    fn replacing_cascading_and_renaming_are_not_harmless() {
        for (db, sql) in [
            (
                DatabaseType::ClickHouse,
                "CREATE OR REPLACE TABLE t (a Int8) ENGINE = Memory",
            ),
            (DatabaseType::ClickHouse, "REPLACE TABLE t (a Int8)"),
            (DatabaseType::MariaDb, "CREATE OR REPLACE TABLE t (a int)"),
        ] {
            assert!(matches!(one(db, sql), Statement::DropTable(_)), "{sql}");
        }
        for sql in [
            "CREATE OR REPLACE SCHEMA app",
            "CREATE OR REPLACE DATABASE app",
        ] {
            let app = Statement::DropSchema(Name(vec!["app".into()]));
            assert_eq!(one(DatabaseType::MariaDb, sql), app, "{sql}");
        }
        for (db, sql) in [
            (DatabaseType::ClickHouse, "DROP MATERIALIZED VIEW v"),
            (PG, "DROP TYPE mood CASCADE"),
            (PG, "DROP EXTENSION hstore CASCADE"),
            (DatabaseType::Oracle, "DROP USER app CASCADE"),
            (DatabaseType::ClickHouse, "DETACH TABLE t"),
        ] {
            assert!(matches!(one(db, sql), Statement::NotChecked(_)), "{sql}");
        }
        let old = |name: &str| Statement::RenameTable(Name(vec![name.into()]));
        assert_eq!(one(PG, "ALTER SCHEMA a RENAME TO b"), old("a"));
        assert_eq!(one(PG, "ALTER VIEW v RENAME TO w"), old("v"));
        let db = DatabaseType::SqlServer;
        assert_eq!(
            one(db, "ALTER SCHEMA new TRANSFER OBJECT::dbo.t"),
            Statement::RenameTable(Name(vec!["dbo".into(), "t".into()]))
        );
        assert_eq!(
            one(db, "EXEC sp_rename N'[dbo].[t]', N'u'"),
            Statement::RenameTable(Name(vec!["dbo".into(), "t".into()]))
        );
        assert_eq!(
            one(db, "EXEC sp_rename 'dbo.t.i', 'j', 'INDEX'"),
            Statement::Harmless
        );
    }

    #[test]
    fn a_word_after_a_comma_is_a_column_in_sql_server() {
        let found = actions(
            DatabaseType::SqlServer,
            "ALTER TABLE t ADD a int NULL, comment varchar(9) NOT NULL",
        );
        assert!(
            matches!(&found[..], [_, Action::AddColumn(c)] if c.name == "comment" && c.not_null),
            "{found:?}"
        );
    }

    #[test]
    fn a_lock_timeout_of_zero_is_no_limit() {
        assert_eq!(
            one(PG, "SET lock_timeout = '5s'"),
            Statement::SetLockTimeout
        );
        for sql in ["SET lock_timeout = 0", "SET LOCAL lock_timeout TO DEFAULT"] {
            assert_eq!(one(PG, sql), Statement::Harmless, "{sql}");
        }
    }

    #[test]
    fn a_name_before_a_parenthesis_is_not_always_a_call() {
        for (db, sql) in [
            (
                PG,
                "INSERT INTO app.t (a, b) VALUES (1, 2) ON CONFLICT (a) DO NOTHING",
            ),
            (
                PG,
                "WITH x(a) AS (VALUES (1)), y (b) AS MATERIALIZED (SELECT 2) SELECT * FROM x, y",
            ),
            (
                PG,
                "UPDATE t SET a = v.b FROM (VALUES (1, 2)) v(id, b) WHERE t.id = v.id",
            ),
            (
                PG,
                "SELECT a::numeric(10, 2), b::character varying(9) FROM f AS g (a, b)",
            ),
            (
                PG,
                "SELECT count(*) FILTER (WHERE a > 1), rank() OVER (ORDER BY a) FROM t",
            ),
            (PG, "EXPLAIN (ANALYZE false) DELETE FROM t"),
            (
                DatabaseType::MySql,
                "INSERT INTO t (a) VALUES (1) ON DUPLICATE KEY UPDATE a = VALUES(a)",
            ),
            (
                DatabaseType::SqlServer,
                "INSERT [dbo].[t] ([a]) SELECT TOP (5) [a] FROM [u]",
            ),
        ] {
            assert_eq!(one(db, sql), Statement::Harmless, "{sql}");
        }
        for (db, sql, name) in [
            (PG, "SELECT app.max(a) FROM t", "app.max"),
            (PG, "SELECT \"max\"(a) FROM t", "\"max\""),
            (PG, "UPDATE t SET a = clean(a) WHERE b = 1", "clean"),
            (PG, "SELECT getdate()", "getdate"),
            (DatabaseType::SqlServer, "SELECT dbo.total(1)", "dbo.total"),
        ] {
            let unknown = Statement::NotChecked(Why::UnknownFunction(name.into()));
            assert_eq!(one(db, sql), unknown, "{sql}");
        }
        let run = one(DatabaseType::SqlServer, "INSERT INTO t EXEC dbo.p");
        assert!(matches!(run, Statement::NotChecked(Why::RunsCode(_))));
    }
}

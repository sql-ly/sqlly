//! Which tables, columns and routines a dataset's SQL uses.
//!
//! Tables and `EXEC` targets come from SQLly's SQL parser. Columns are read
//! from the token stream, because the parser records unqualified columns only
//! in predicates. Anything that cannot be settled without the database is
//! reported as one of several owners, never dropped and never claimed.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind, split_statement_token_ranges};
use sqlly_lang::sqlmodel::Dialect;
use sqlly_lang::sqlparse::{UseKind, parse};

use crate::rdl::CommandType;

/// An object as written, without quotes. Missing parts stay missing.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectName {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub name: String,
}

impl std::fmt::Display for ObjectName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for part in [&self.database, &self.schema].into_iter().flatten() {
            write!(f, "{part}.")?;
        }
        f.write_str(&self.name)
    }
}

impl ObjectName {
    /// Splits `db.schema.name`, `[a].[b]` and `db..name`; a leading linked
    /// server is ignored.
    pub fn parse(text: &str) -> Option<Self> {
        let parts = split_name(text.trim())?;
        let mut parts = parts.into_iter().rev();
        let name = parts.next().filter(|n| !n.is_empty())?;
        let mut next = || parts.next().filter(|p| !p.is_empty());
        Some(Self {
            name,
            schema: next(),
            database: next(),
        })
    }

    pub fn display(&self) -> String {
        let mut out = String::new();
        if let Some(database) = &self.database {
            out.push_str(database);
            out.push('.');
        }
        match &self.schema {
            Some(schema) => {
                out.push_str(schema);
                out.push('.');
            }
            None if self.database.is_some() => out.push('.'),
            None => {}
        }
        out.push_str(&self.name);
        out
    }

    fn key(&self) -> (Option<String>, Option<String>, String) {
        let low = |s: &Option<String>| s.as_ref().map(|s| s.to_lowercase());
        (
            low(&self.database),
            low(&self.schema),
            self.name.to_lowercase(),
        )
    }
}

fn split_name(text: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '[' | '"' => {
                let close = if c == '[' { ']' } else { '"' };
                loop {
                    match chars.next() {
                        Some(q) if q == close => {
                            if chars.peek() == Some(&close) {
                                chars.next();
                                part.push(close);
                            } else {
                                break;
                            }
                        }
                        Some(q) => part.push(q),
                        None => return None,
                    }
                }
            }
            '.' => parts.push(std::mem::take(&mut part)),
            // `proc;2` picks a numbered procedure.
            ';' => break,
            c if c.is_whitespace() => {}
            c => part.push(c),
        }
    }
    parts.push(part);
    Some(parts)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ObjectUse {
    Table,
    Routine,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObjectReference {
    pub object: ObjectName,
    pub use_kind: ObjectUse,
    /// False when it was found inside a string that becomes SQL at run time.
    pub certain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnReference {
    /// `*` for a star.
    pub column: String,
    /// The tables it can belong to. One entry and `certain` is a definite use.
    pub owners: Vec<ObjectName>,
    pub certain: bool,
}

/// Why the SQL cannot be read completely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Uncertainty {
    /// The command text is an expression the report evaluates.
    Expression,
    /// The SQL runs a string.
    DynamicSql,
    /// MDX, DAX, XML and other languages that are not SQL.
    NotSql,
    /// The definition itself could not be read.
    Unreadable,
    /// The SQL has parts the parser did not understand.
    NotParsed,
    /// ODBC, OLE DB and other providers that do not say which SQL they take.
    UnknownDialect,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlUsage {
    pub objects: Vec<ObjectReference>,
    pub columns: Vec<ColumnReference>,
    pub uncertain: Option<Uncertainty>,
}

/// The dialect to read a data provider's queries in; `None` for non-SQL.
pub fn dialect_for_provider(provider: &str) -> Option<Dialect> {
    match provider.trim().to_ascii_uppercase().as_str() {
        "ORACLE" => Some(Dialect::Oracle),
        "MYSQL" => Some(Dialect::MySql),
        "POSTGRESQL" => Some(Dialect::Postgres),
        "OLEDB-MD" | "XML" | "SHAREPOINTLIST" | "SAPBW" | "ESSBASE" | "ERSERVICES" | "DAX" => None,
        // SQL Server, and the best guess for providers that can reach any
        // database; see `names_dialect`.
        _ => Some(Dialect::SqlServer),
    }
}

/// Whether the provider alone says which SQL its queries are in.
fn names_dialect(provider: &str) -> bool {
    matches!(
        provider.trim().to_ascii_uppercase().as_str(),
        "SQL" | "SQLAZURE" | "SQLPDW" | "ORACLE" | "MYSQL" | "POSTGRESQL"
    )
}

pub fn analyze(command: &str, kind: CommandType, provider: &str) -> SqlUsage {
    let Some(dialect) = dialect_for_provider(provider) else {
        return SqlUsage {
            uncertain: Some(Uncertainty::NotSql),
            ..SqlUsage::default()
        };
    };
    let mut usage = analyze_command(command.trim(), kind, dialect);
    if !names_dialect(provider) {
        usage.uncertain.get_or_insert(Uncertainty::UnknownDialect);
    }
    usage
}

fn analyze_command(trimmed: &str, kind: CommandType, dialect: Dialect) -> SqlUsage {
    if let Some(expression) = trimmed.strip_prefix('=') {
        return analyze_expression(expression, kind, dialect);
    }
    let mut usage = match kind {
        CommandType::Text => analyze_text(trimmed, dialect, true),
        CommandType::StoredProcedure => named(trimmed, ObjectUse::Routine, true),
        CommandType::TableDirect => {
            let mut usage = named(trimmed, ObjectUse::Table, true);
            if let Some(table) = usage.objects.first() {
                usage.columns.push(ColumnReference {
                    column: "*".into(),
                    owners: vec![table.object.clone()],
                    certain: true,
                });
            }
            usage
        }
    };
    if usage.objects.is_empty() && (trimmed.is_empty() || kind != CommandType::Text) {
        usage.uncertain.get_or_insert(Uncertainty::NotParsed);
    }
    finish(usage)
}

fn named(text: &str, use_kind: ObjectUse, certain: bool) -> SqlUsage {
    SqlUsage {
        objects: ObjectName::parse(text)
            .map(|object| ObjectReference {
                object,
                use_kind,
                certain,
            })
            .into_iter()
            .collect(),
        ..SqlUsage::default()
    }
}

/// A Visual Basic expression. Only its string literals can be read. Literals
/// joined with nothing in between are still a fixed text.
fn analyze_expression(expression: &str, kind: CommandType, dialect: Dialect) -> SqlUsage {
    let mut literals: Vec<String> = Vec::new();
    let mut outside = String::new();
    let mut chars = expression.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' {
            outside.push(c);
            continue;
        }
        let mut literal = String::new();
        while let Some(c) = chars.next() {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    break;
                }
            }
            literal.push(c);
        }
        literals.push(literal);
    }
    let fixed = !literals.is_empty()
        && outside
            .split(|c: char| c.is_whitespace() || matches!(c, '&' | '+' | '_'))
            .filter(|w| !w.is_empty())
            .all(|w| {
                ["vbcrlf", "vblf", "vbcr", "environment.newline"]
                    .contains(&w.to_ascii_lowercase().as_str())
            });
    let text = literals.join(if fixed && !outside.to_ascii_lowercase().contains("vb") {
        ""
    } else {
        " "
    });
    let usage = match kind {
        CommandType::StoredProcedure if fixed => named(&text, ObjectUse::Routine, true),
        // Each literal may be a whole procedure name: IIf(x, "dbo.A", "dbo.B").
        CommandType::StoredProcedure => SqlUsage {
            objects: literals
                .iter()
                .flat_map(|l| named(l, ObjectUse::Routine, false).objects)
                .collect(),
            ..SqlUsage::default()
        },
        _ => analyze_text(&text, dialect, fixed),
    };
    finish(SqlUsage {
        uncertain: if fixed {
            usage.uncertain
        } else {
            Some(Uncertainty::Expression)
        },
        ..usage
    })
}

fn analyze_text(sql: &str, dialect: Dialect, certain: bool) -> SqlUsage {
    if let Some(call) = odbc_call(sql) {
        return named(call, ObjectUse::Routine, certain);
    }
    let mut usage = SqlUsage::default();
    let tokens = StrictLexer::tokenize(sql, dialect);
    for range in split_statement_token_ranges(&tokens, sql.len(), dialect) {
        let tokens: Vec<Token<'_>> = tokens[range]
            .iter()
            .copied()
            .filter(|t| !t.is_trivia())
            .collect();
        if let (Some(first), Some(last)) = (tokens.first(), tokens.last()) {
            let text = &sql[first.span.start..last.span.end];
            statement(
                text,
                first.span.start,
                &tokens,
                dialect,
                certain,
                &mut usage,
            );
        }
    }
    if dialect != Dialect::SqlServer && prepares_strings(&tokens) {
        usage.uncertain = Some(Uncertainty::DynamicSql);
    }
    if dialect == Dialect::SqlServer && runs_strings(&tokens) {
        usage.uncertain = Some(Uncertainty::DynamicSql);
        for token in &tokens {
            if matches!(token.kind, TokenKind::StringLit(_)) {
                let inner = token
                    .text
                    .trim_start_matches(['N', 'n'])
                    .trim_matches('\'')
                    .replace("''", "'");
                // One level is enough: strings inside strings are rare and the
                // whole result is already marked uncertain.
                if inner.contains(char::is_whitespace) && !inner.contains('\'') {
                    let nested = analyze_text(&inner, dialect, false);
                    usage.objects.extend(nested.objects);
                    usage.columns.extend(nested.columns);
                }
            }
        }
    }
    usage
}

/// `{call dbo.Proc(?)}` and `{? = call dbo.Proc(?)}`.
fn odbc_call(sql: &str) -> Option<&str> {
    let inner = sql.strip_prefix('{')?.strip_suffix('}')?.trim();
    let inner = inner
        .strip_prefix('?')
        .and_then(|rest| rest.trim_start().strip_prefix('='))
        .unwrap_or(inner)
        .trim_start();
    let rest = inner
        .get(..4)
        .filter(|w| w.eq_ignore_ascii_case("call"))
        .map(|_| &inner[4..])?;
    Some(rest.split('(').next().unwrap_or(rest).trim())
}

/// `EXECUTE IMMEDIATE` and `PREPARE`.
fn prepares_strings(tokens: &[Token<'_>]) -> bool {
    tokens
        .iter()
        .any(|t| t.is_word() && any_of(t.text, &["immediate", "prepare"]))
}

fn runs_strings(tokens: &[Token<'_>]) -> bool {
    let tokens: Vec<_> = tokens.iter().filter(|t| !t.is_trivia()).collect();
    tokens.iter().enumerate().any(|(i, t)| {
        if t.text.eq_ignore_ascii_case("sp_executesql") {
            return true;
        }
        // Another server runs the string, or has the table.
        if any_of(t.text, &["openquery", "openrowset", "opendatasource"])
            && tokens
                .get(i + 1)
                .is_some_and(|next| next.kind == TokenKind::LParen)
        {
            return true;
        }
        if !t.is_word()
            || !["exec", "execute"]
                .iter()
                .any(|w| t.text.eq_ignore_ascii_case(w))
        {
            return false;
        }
        match tokens.get(i + 1) {
            Some(next) if next.kind == TokenKind::LParen => true,
            // EXEC @sql, but not EXEC @result = dbo.Proc.
            Some(next) if next.text.starts_with('@') => {
                tokens.get(i + 2).is_none_or(|t| t.text != "=")
            }
            _ => false,
        }
    })
}

/// Words that can never be an unquoted column name in T-SQL. Words the lexer
/// calls keywords but T-SQL allows as names (Name, Status, Type, Date) are
/// not here, because reports are full of columns called that.
const RESERVED: &[&str] = &[
    "add",
    "all",
    "alter",
    "and",
    "any",
    "as",
    "asc",
    "begin",
    "between",
    "break",
    "by",
    "case",
    "check",
    "close",
    "collate",
    "column",
    "constraint",
    "continue",
    "create",
    "cross",
    "cursor",
    "declare",
    "default",
    "delete",
    "deny",
    "desc",
    "distinct",
    "drop",
    "else",
    "end",
    "escape",
    "except",
    "exec",
    "execute",
    "exists",
    "fetch",
    "for",
    "foreign",
    "from",
    "full",
    "function",
    "go",
    "goto",
    "grant",
    "group",
    "having",
    "holdlock",
    "identity",
    "if",
    "in",
    "index",
    "inner",
    "insert",
    "intersect",
    "into",
    "is",
    "join",
    "key",
    "kill",
    "left",
    "like",
    "merge",
    "not",
    "null",
    "of",
    "off",
    "on",
    "open",
    "option",
    "or",
    "order",
    "outer",
    "over",
    "percent",
    "pivot",
    "plan",
    "primary",
    "print",
    "proc",
    "procedure",
    "raiserror",
    "read",
    "return",
    "revert",
    "revoke",
    "right",
    "rowcount",
    "select",
    "set",
    "some",
    "table",
    "tablesample",
    "then",
    "to",
    "top",
    "tran",
    "transaction",
    "trigger",
    "truncate",
    "union",
    "unique",
    "unpivot",
    "update",
    "use",
    "values",
    "view",
    "waitfor",
    "when",
    "where",
    "while",
    "with",
    "within",
    "apply",
    "partition",
    "rows",
    "range",
    "preceding",
    "following",
    "unbounded",
    "offset",
    "next",
    "only",
    "limit",
    "nulls",
    "first",
    "last",
    "ties",
    "nocount",
    "output",
    "try",
    "catch",
    "call",
];

const TABLE_HINTS: &[&str] = &[
    "nolock",
    "readuncommitted",
    "readcommitted",
    "readpast",
    "holdlock",
    "serializable",
    "repeatableread",
    "rowlock",
    "paglock",
    "tablock",
    "tablockx",
    "updlock",
    "xlock",
    "snapshot",
    "nowait",
    "index",
    "forceseek",
    "forcescan",
    "noexpand",
];

const DATE_PART_FUNCTIONS: &[&str] = &[
    "dateadd",
    "datediff",
    "datediff_big",
    "datepart",
    "datename",
    "datetrunc",
    "date_bucket",
];

/// Words a statement can begin with.
const STATEMENTS: &[&str] = &[
    "select",
    "with",
    "exec",
    "execute",
    "insert",
    "update",
    "delete",
    "merge",
    "declare",
    "set",
    "if",
    "begin",
    "end",
    "else",
    "while",
    "return",
    "print",
    "use",
    "go",
    "create",
    "alter",
    "drop",
    "truncate",
    "raiserror",
    "throw",
    "waitfor",
    "commit",
    "rollback",
    "save",
    "open",
    "close",
    "fetch",
    "deallocate",
    "grant",
    "revoke",
    "deny",
    "call",
    "values",
    "table",
    "show",
    "explain",
    "describe",
    "analyze",
    "do",
    "goto",
    "break",
    "continue",
    "checkpoint",
    "reconfigure",
    "dbcc",
    "bulk",
    "enable",
    "disable",
    "lock",
    "comment",
    "loop",
    "for",
    "null",
    "exception",
];

/// Values that look like a column and are none.
const NO_COLUMN: &[&str] = &[
    "current_timestamp",
    "current_date",
    "current_time",
    "current_user",
    "session_user",
    "system_user",
    "user",
    "sysdate",
    "systimestamp",
    "localtime",
    "localtimestamp",
    "true",
    "false",
    "dual",
    "rownum",
];

fn any_of(word: &str, list: &[&str]) -> bool {
    list.iter().any(|w| w.eq_ignore_ascii_case(word))
}

fn is_name(token: &Token<'_>) -> bool {
    match token.kind {
        TokenKind::Ident(_) => {
            token.ident_quoted()
                || !(token.text.starts_with(['@', '#', ':']) || any_of(token.text, RESERVED))
        }
        TokenKind::Keyword => !any_of(token.text, RESERVED),
        _ => false,
    }
}

/// True for a token that ends a value, so a name right after it is an alias.
fn ends_value(token: &Token<'_>) -> bool {
    is_name(token)
        || token.text.eq_ignore_ascii_case("end")
        || token.text.starts_with('@')
        || matches!(
            token.kind,
            TokenKind::RParen | TokenKind::Number(_) | TokenKind::StringLit(_)
        )
}

fn statement(
    text: &str,
    base: usize,
    tokens: &[Token<'_>],
    dialect: Dialect,
    certain: bool,
    usage: &mut SqlUsage,
) {
    let tree = parse(text, dialect);
    let ctes: BTreeSet<String> = tree
        .cte_definitions
        .iter()
        .map(|c| c.name.to_lowercase())
        .collect();
    let mut understood = tree.recovery.is_empty();
    let mut depth = 0i32;
    for token in tokens {
        match token.kind {
            TokenKind::Error(_) => understood = false,
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        understood &= depth >= 0;
    }
    understood &= depth == 0;
    let has_derived = !tree.derived_sources.is_empty() || !ctes.is_empty();

    // Where the parser saw tables, by offset in the whole command.
    let mut sources: BTreeMap<usize, (ObjectName, Option<String>)> = BTreeMap::new();
    let mut routines: BTreeSet<usize> = BTreeSet::new();
    for reference in &tree.references {
        let part = |n: &Option<sqlly_lang::sqlmodel::SqlName>| {
            n.as_ref()
                .map(|n| n.spelling().to_owned())
                .filter(|n| !n.is_empty())
        };
        let object = ObjectName {
            database: part(&reference.reference.catalog),
            schema: part(&reference.reference.namespace),
            name: reference.reference.name.spelling().to_owned(),
        };
        let at = base + reference.span.start;
        match reference.use_kind {
            UseKind::TableSource => {
                sources.insert(at, (object, reference.via_alias.clone()));
            }
            UseKind::RoutineCall if !object.name.starts_with('@') => {
                routines.insert(at);
                if !object.name.eq_ignore_ascii_case("sp_executesql") {
                    usage.objects.push(ObjectReference {
                        object,
                        use_kind: ObjectUse::Routine,
                        certain,
                    });
                }
            }
            _ => {}
        }
    }

    // A dotted name, where it starts and what surrounds it.
    struct Chain {
        start: usize,
        first: usize,
        after: usize,
        parts: Vec<String>,
    }
    let mut chains: Vec<Chain> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let quoted_or_name = is_name(&tokens[i]);
        if !quoted_or_name {
            i += 1;
            continue;
        }
        let first = i;
        let mut parts = vec![tokens[i].ident_text().into_owned()];
        i += 1;
        while i < tokens.len() && tokens[i].kind == TokenKind::Dot {
            match tokens.get(i + 1) {
                Some(t) if t.is_word() => {
                    parts.push(t.ident_text().into_owned());
                    i += 2;
                }
                Some(t) if t.text == "*" => {
                    parts.push("*".into());
                    i += 2;
                }
                // `db..table`
                Some(t) if t.kind == TokenKind::Dot => {
                    parts.push(String::new());
                    i += 1;
                }
                _ => {
                    i += 1;
                    break;
                }
            }
        }
        chains.push(Chain {
            start: tokens[first].span.start,
            first,
            after: i,
            parts,
        });
    }

    let text_at = |i: Option<usize>| i.and_then(|i| tokens.get(i)).map_or("", |t| t.text);
    let is_kind = |i: usize, kind: TokenKind| tokens.get(i).is_some_and(|t| t.kind == kind);
    // The parser passes over tables in some places: `EXISTS (SELECT …)`, both
    // sides of `IF … ELSE`, and the query of an INSERT.
    for (i, token) in tokens.iter().enumerate() {
        if !token.is_word()
            || !any_of(token.text, &["from", "join", "using", "into"])
            || from_is_no_clause(tokens, i)
        {
            continue;
        }
        let mut at = i + 1;
        while let Some(chain) = chains.iter().find(|c| c.first == at) {
            let builtin = chain.parts.len() == 1
                && is_kind(chain.after, TokenKind::LParen)
                && !token.text.eq_ignore_ascii_case("into");
            let end = tokens[chain.after.saturating_sub(1)].span.end;
            let known = sources.range(chain.start..end).next().is_some();
            let mut next = chain.after;
            if text_at(Some(next)).eq_ignore_ascii_case("as") {
                next += 1;
            }
            let alias = tokens.get(next).filter(|t| is_name(t));
            if !builtin
                && !known
                && let Some(object) = object_from_parts(&chain.parts)
            {
                sources.insert(chain.start, (object, alias.map(|t| t.text.to_owned())));
            }
            // `FROM a, b`
            next += usize::from(alias.is_some());
            if !token.text.eq_ignore_ascii_case("from") || !is_kind(next, TokenKind::Comma) {
                break;
            }
            at = next + 1;
        }
    }
    let source_at = |chain: &Chain| {
        let end = tokens[chain.after.saturating_sub(1)].span.end;
        sources
            .range(chain.start..end)
            .next()
            .map(|(_, source)| source)
    };

    // Every FROM and JOIN has to lead to something the parser took for a source.
    let mut reads_something = !sources.is_empty() || !tree.derived_sources.is_empty();
    for (i, token) in tokens.iter().enumerate() {
        if !token.is_word() || !any_of(token.text, &["from", "join"]) {
            continue;
        }
        let begins_source = tokens.get(i + 1).is_some_and(|next| {
            next.kind == TokenKind::LParen
                || next.text.starts_with(['@', '#'])
                || any_of(next.text, &["lateral", "only", "unnest", "table"])
                || chains
                    .iter()
                    .find(|c| c.first == i + 1)
                    .is_some_and(|c| source_at(c).is_some() || is_kind(c.after, TokenKind::LParen))
        });
        reads_something |= begins_source;
        if !begins_source && !from_is_no_clause(tokens, i) {
            understood = false;
        }
    }
    let first = tokens.iter().find(|t| t.kind != TokenKind::Semicolon);
    let is_call = dialect == Dialect::SqlServer && is_bare_call(tokens);
    if let Some(first) = first {
        understood &= first.kind == TokenKind::LParen || any_of(first.text, STATEMENTS) || is_call;
    }
    // Columns need a table. With none in sight, one was not recognized.
    if !reads_something && tokens.iter().any(|t| t.text.eq_ignore_ascii_case("select")) {
        let stray = chains.iter().any(|chain| {
            let previous = chain.first.checked_sub(1);
            let before = text_at(previous);
            let function = text_at(chain.first.checked_sub(2));
            !(is_kind(chain.after, TokenKind::LParen)
                || routines.contains(&chain.start)
                || any_of(before, &["as", "collate"])
                || previous.is_some_and(|p| ends_value(&tokens[p]))
                || text_at(Some(chain.after)) == "="
                    && (before == "," || before.eq_ignore_ascii_case("select"))
                || chain.parts.len() == 1 && any_of(&chain.parts[0], NO_COLUMN)
                || before == "("
                    && (any_of(function, DATE_PART_FUNCTIONS)
                        || any_of(function, &["convert", "try_convert"])))
        });
        understood &= !stray;
    }
    if !understood {
        usage.uncertain.get_or_insert(Uncertainty::NotParsed);
    }

    // First pass: tables and their aliases, functions, defined aliases.
    let mut tables: Vec<ObjectName> = Vec::new();
    let mut by_alias: BTreeMap<String, Option<ObjectName>> = BTreeMap::new();
    let mut aliases: BTreeSet<String> = BTreeSet::new();
    let mut table_chains: BTreeSet<usize> = BTreeSet::new();
    for source in &tree.derived_sources {
        by_alias.insert(source.alias.to_lowercase(), None);
    }
    for chain in &chains {
        let previous = chain.first.checked_sub(1);
        let before = text_at(previous);
        if before.eq_ignore_ascii_case("as") {
            aliases.insert(chain.parts[0].to_lowercase());
        }
        let called = is_kind(chain.after, TokenKind::LParen);
        let hinted = called && any_of(text_at(Some(chain.after + 1)), TABLE_HINTS);
        let filled = any_of(before, &["into", "insert", "table"]);
        if let Some((object, alias)) = source_at(chain) {
            table_chains.insert(chain.first);
            if object.name.starts_with(['#', '@']) {
                continue;
            }
            if called && !hinted && !filled {
                // A table-valued function.
                if chain.parts.len() > 1 {
                    usage.objects.push(ObjectReference {
                        object: object.clone(),
                        use_kind: ObjectUse::Routine,
                        certain,
                    });
                }
                if let Some(alias) = alias {
                    by_alias.insert(alias.to_lowercase(), None);
                }
                continue;
            }
            let local = object.schema.is_none() && ctes.contains(&object.name.to_lowercase());
            let resolved = (!local).then(|| object.clone());
            if let Some(alias) = alias {
                by_alias.insert(alias.to_lowercase(), resolved.clone());
            }
            if let Some(object) = resolved {
                by_alias
                    .entry(object.name.to_lowercase())
                    .or_insert_with(|| Some(object.clone()));
                if !tables.iter().any(|t| t.key() == object.key()) {
                    tables.push(object.clone());
                }
                usage.objects.push(ObjectReference {
                    object,
                    use_kind: ObjectUse::Table,
                    certain,
                });
            } else {
                by_alias.entry(object.name.to_lowercase()).or_insert(None);
            }
        } else if called
            && chain.parts.len() > 1
            && !routines.contains(&chain.start)
            && !before.eq_ignore_ascii_case("as")
        {
            // `dbo.Fn(x)`. `alias.column.method()` on xml and spatial types has
            // an alias in front.
            let schema_like = !by_alias.contains_key(&chain.parts[0].to_lowercase());
            if schema_like && let Some(object) = object_from_parts(&chain.parts) {
                usage.objects.push(ObjectReference {
                    object,
                    use_kind: ObjectUse::Routine,
                    certain,
                });
            }
        }
    }

    // `EXEC @result = dbo.Proc`, which the parser takes for a string to run.
    for chain in &chains {
        let assigned = chain.first >= 3
            && tokens[chain.first - 1].text == "="
            && tokens[chain.first - 2].text.starts_with('@')
            && ["exec", "execute"]
                .iter()
                .any(|w| tokens[chain.first - 3].text.eq_ignore_ascii_case(w));
        if assigned
            && !routines.contains(&chain.start)
            && let Some(object) = object_from_parts(&chain.parts)
        {
            usage.objects.push(ObjectReference {
                object,
                use_kind: ObjectUse::Routine,
                certain,
            });
        }
    }

    // A procedure call written without EXEC, which T-SQL allows first.
    if is_call
        && base == tokens[0].span.start
        && tree.references.is_empty()
        && let Some(chain) = chains.first()
        && chain.first == 0
        && !is_kind(chain.after, TokenKind::LParen)
        && matches!(tokens[0].kind, TokenKind::Ident(_))
        && (chain.after == tokens.len() || !is_kind(chain.after, TokenKind::Operator))
        && let Some(object) = object_from_parts(&chain.parts)
    {
        usage.objects.push(ObjectReference {
            object,
            use_kind: ObjectUse::Routine,
            certain,
        });
        return;
    }
    if tables.is_empty() {
        return;
    }

    // Second pass: columns.
    let mut push = |column: &str, owners: Vec<ObjectName>, sure: bool| {
        if !owners.is_empty() {
            usage.columns.push(ColumnReference {
                column: column.to_owned(),
                certain: certain && sure && owners.len() == 1,
                owners,
            });
        }
    };
    let mut in_select_list = vec![false];
    let mut chain_at = chains.iter().peekable();
    let mut i = 0;
    while i < tokens.len() {
        if let Some(chain) = chain_at.peek()
            && chain.first == i
        {
            let chain = chain_at.next().expect("peeked");
            i = chain.after;
            let previous = chain.first.checked_sub(1);
            let before = text_at(previous);
            let next = text_at(Some(chain.after));
            if table_chains.contains(&chain.first)
                || routines.contains(&chain.start)
                || before.eq_ignore_ascii_case("as")
                || before.starts_with('@') && next == "="
            {
                continue;
            }
            let called = is_kind(chain.after, TokenKind::LParen);
            if chain.parts.len() == 1 {
                let name = &chain.parts[0];
                let alias_position = previous.is_some_and(|p| ends_value(&tokens[p]));
                let date_part = before == "("
                    && any_of(text_at(chain.first.checked_sub(2)), DATE_PART_FUNCTIONS);
                let assigned = next == "="
                    && in_select_list.last() == Some(&true)
                    && (before == "," || any_of(before, &["select", "distinct", "all"]));
                if assigned {
                    aliases.insert(name.to_lowercase());
                }
                if called || alias_position || date_part || assigned {
                    continue;
                }
                let sure = !has_derived && !aliases.contains(&name.to_lowercase());
                push(
                    name,
                    tables.clone(),
                    sure || (tables.len() == 1 && !aliases.contains(&name.to_lowercase())),
                );
            } else {
                // `alias.column`, `schema.table.column`, `t.xmlcol.value()`.
                let qualifier = &chain.parts[0].to_lowercase();
                if let Some(owner) = by_alias.get(qualifier) {
                    if called && chain.parts.len() == 2 {
                        continue;
                    }
                    match owner {
                        Some(owner) => push(&chain.parts[1], vec![owner.clone()], true),
                        // From a derived table or CTE: the name may pass
                        // through from any table underneath.
                        None => push(&chain.parts[1], tables.clone(), false),
                    }
                } else if !called && chain.parts.len() > 2 {
                    let (column, table) = chain.parts.split_last().expect("not empty");
                    if let Some(table) = object_from_parts(table)
                        && let Some(owner) = tables.iter().find(|t| same_object(t, &table))
                    {
                        push(column, vec![owner.clone()], true);
                    }
                }
            }
            continue;
        }
        let token = &tokens[i];
        match token.kind {
            TokenKind::LParen => in_select_list.push(false),
            TokenKind::RParen if in_select_list.len() > 1 => {
                in_select_list.pop();
            }
            _ if token.is_word() => {
                if let Some(top) = in_select_list.last_mut() {
                    if token.text.eq_ignore_ascii_case("select") {
                        *top = true;
                    } else if token.text.eq_ignore_ascii_case("from") {
                        *top = false;
                    }
                }
            }
            _ if token.text == "*" => {
                let before = text_at(i.checked_sub(1));
                // Not multiplication and not COUNT(*).
                let after_top = i >= 2 && ends_value(&tokens[i - 1]) && {
                    let two = text_at(i.checked_sub(2));
                    two.eq_ignore_ascii_case("top") || before == ")" && has_top_before(tokens, i)
                };
                if before == "," || any_of(before, &["select", "distinct", "all"]) || after_top {
                    push("*", tables.clone(), tables.len() == 1 && !has_derived);
                }
            }
            _ => {}
        }
        i += 1;
    }
}

/// `dbo.Proc 1, @from`: a call without EXEC is a name and then nothing, or
/// values. Anything else that starts with a name is not SQL we know.
fn is_bare_call(tokens: &[Token<'_>]) -> bool {
    if !matches!(tokens[0].kind, TokenKind::Ident(_)) {
        return false;
    }
    let mut i = 1;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Dot) {
        i += 1;
        if tokens.get(i).is_some_and(Token::is_word) {
            i += 1;
        }
    }
    tokens.get(i).is_none_or(|t| {
        matches!(
            t.kind,
            TokenKind::StringLit(_) | TokenKind::Number(_) | TokenKind::Semicolon
        ) || t.text.starts_with('@')
            || any_of(t.text, &["null", "default"])
            || t.text == "-"
    })
}

/// `TRIM(x FROM y)`, `IS DISTINCT FROM` and `FETCH NEXT FROM cursor`.
fn from_is_no_clause(tokens: &[Token<'_>], at: usize) -> bool {
    if tokens[0].text.eq_ignore_ascii_case("fetch")
        || at > 0 && tokens[at - 1].text.eq_ignore_ascii_case("distinct")
    {
        return true;
    }
    let mut depth = 0;
    for i in (0..at).rev() {
        match tokens[i].kind {
            TokenKind::RParen => depth += 1,
            TokenKind::LParen if depth == 0 => {
                return i.checked_sub(1).is_some_and(|i| {
                    any_of(tokens[i].text, &["trim", "extract", "substring", "overlay"])
                });
            }
            TokenKind::LParen => depth -= 1,
            _ => {}
        }
    }
    false
}

/// `TOP (10) *`: walks back over the parenthesis.
fn has_top_before(tokens: &[Token<'_>], star: usize) -> bool {
    let mut depth = 0;
    for i in (0..star).rev() {
        match tokens[i].kind {
            TokenKind::RParen => depth += 1,
            TokenKind::LParen => {
                depth -= 1;
                if depth == 0 {
                    return i
                        .checked_sub(1)
                        .is_some_and(|i| tokens[i].text.eq_ignore_ascii_case("top"));
                }
            }
            _ => {}
        }
    }
    false
}

fn object_from_parts(parts: &[String]) -> Option<ObjectName> {
    let mut parts = parts.iter().rev();
    let name = parts.next().filter(|n| !n.is_empty() && *n != "*")?.clone();
    let mut next = || parts.next().filter(|p| !p.is_empty()).cloned();
    Some(ObjectName {
        name,
        schema: next(),
        database: next(),
    })
}

/// Same object as far as both spell it out.
pub fn same_object(a: &ObjectName, b: &ObjectName) -> bool {
    let agree = |a: &Option<String>, b: &Option<String>| match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b) || a.to_lowercase() == b.to_lowercase(),
        _ => true,
    };
    a.name.to_lowercase() == b.name.to_lowercase()
        && agree(&a.schema, &b.schema)
        && agree(&a.database, &b.database)
}

/// Removes repeats, keeping the surest one.
fn finish(mut usage: SqlUsage) -> SqlUsage {
    usage
        .objects
        .sort_by_key(|o| (o.object.key(), o.use_kind, !o.certain));
    usage
        .objects
        .dedup_by(|b, a| a.object.key() == b.object.key() && a.use_kind == b.use_kind);
    let owners = |c: &ColumnReference| c.owners.iter().map(ObjectName::key).collect::<Vec<_>>();
    usage
        .columns
        .sort_by_key(|c| (c.column.to_lowercase(), owners(c), !c.certain));
    usage.columns.dedup_by(|b, a| {
        a.column.to_lowercase() == b.column.to_lowercase() && owners(a) == owners(b)
    });
    usage
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_tables_the_parser_passes_over() {
        for text in [
            "SELECT Id FROM dbo.X x WHERE EXISTS (SELECT 1 FROM dbo.Y y WHERE y.Id = x.Id)",
            "SELECT Id FROM dbo.X x WHERE Id IN (SELECT q.Id FROM dbo.Z AS q, dbo.Y y)",
            "IF @All = 1 SELECT Id FROM dbo.X ELSE SELECT Id FROM dbo.Y",
            "DECLARE @t TABLE (Id int); INSERT INTO @t SELECT Id FROM dbo.Y; SELECT * FROM @t",
        ] {
            let usage = sql(text);
            assert!(
                objects(&usage, ObjectUse::Table).contains(&"dbo.Y".to_owned()),
                "{text}: {usage:?}"
            );
        }
    }

    #[test]
    fn sql_that_is_not_understood_is_never_called_unused() {
        for text in [
            "SELCT Id FROM dbo.Orders",
            "SELECT Id FRM dbo.Orders",
            "SELECT Id FROM",
            "SELECT Id FROM WHERE Id = 1",
            "SELECT o.Id FROM dbo.X x JOIN ON x.Id = 1",
            "SELECT Id FROM dbo.X WHERE Name = 'open",
            "SELECT Id FROM dbo.X WHERE (Id = 1",
            "SELECT Id FROM dbo.X x JOIN ? o ON 1 = 1",
            "",
        ] {
            assert_eq!(
                sql(text).uncertain,
                Some(Uncertainty::NotParsed),
                "{text}: {:?}",
                sql(text)
            );
        }
        for provider in ["ODBC", "OLEDB", "TERADATA", ""] {
            let usage = analyze("SELECT Id FROM dbo.X", CommandType::Text, provider);
            assert_eq!(
                usage.uncertain,
                Some(Uncertainty::UnknownDialect),
                "{provider}"
            );
            assert_eq!(objects(&usage, ObjectUse::Table), ["dbo.X"]);
        }
        let empty = analyze("  ", CommandType::StoredProcedure, "SQL");
        assert_eq!(empty.uncertain, Some(Uncertainty::NotParsed));
        let oracle = "BEGIN EXECUTE IMMEDIATE 'select 1 from orders'; END;";
        assert!(
            analyze(oracle, CommandType::Text, "ORACLE")
                .uncertain
                .is_some()
        );
    }

    /// Doubt about ordinary queries would make the search useless.
    #[test]
    fn ordinary_sql_leaves_no_doubt() {
        for text in [
            "SELECT Id FROM dbo.X",
            "SELECT a.Id, b.Id FROM dbo.A a, dbo.B AS b WHERE a.Id = b.Id",
            "SELECT 1 AS One, GETDATE() AS Now, CONVERT(date, GETDATE()) d, CURRENT_TIMESTAMP",
            "SELECT DATEADD(day, 1, @From) AS NextDay",
            "SELECT Label = 'All', Value = NULL",
            "SELECT TRIM('x' FROM Name) FROM dbo.X WHERE A IS DISTINCT FROM B",
            ";WITH c AS (SELECT Id FROM dbo.X) SELECT Id FROM c JOIN dbo.Y y ON y.Id = c.Id",
            "SELECT * FROM (SELECT Id FROM dbo.X) q CROSS APPLY dbo.F(q.Id) f",
            "SELECT value FROM STRING_SPLIT(@Ids, ',')",
            "SELECT Id FROM dbo.X x LEFT JOIN Other.dbo.Y y ON y.Id = x.Id WHERE x.Id IN (@Ids)",
            "DECLARE @t TABLE (Id int); INSERT INTO @t SELECT Id FROM dbo.X; SELECT * FROM @t",
            "SELECT Id INTO #a FROM dbo.X; SELECT a.Id FROM #a a; DROP TABLE #a",
            "SET NOCOUNT ON; EXEC dbo.P @From = @From, @To = 3",
            "dbo.P 1, 'x'",
            "dbo.P",
            "IF @All = 1 SELECT Id FROM dbo.X ELSE SELECT Id FROM dbo.Y",
            "SELECT Id FROM dbo.X UNION ALL SELECT NULL ORDER BY Id",
            "SELECT Id FROM dbo.X WITH (NOLOCK) ORDER BY Id OFFSET 0 ROWS FETCH NEXT 5 ROWS ONLY",
            "SELECT p.[1] FROM dbo.X PIVOT (SUM(Total) FOR M IN ([1])) p",
            "SELECT CASE WHEN Id > 1 THEN 'a' ELSE 'b' END AS K, COUNT(*) FROM dbo.X GROUP BY Id HAVING COUNT(*) > 1",
            "SELECT Id FROM dbo.X x WHERE EXISTS (SELECT 1 FROM dbo.Y y WHERE y.Id = x.Id) OPTION (RECOMPILE)",
            "DELETE FROM dbo.Log; UPDATE x SET x.A = 1 FROM dbo.X x JOIN dbo.Y y ON y.Id = x.Id",
        ] {
            assert_eq!(sql(text).uncertain, None, "{text}");
        }
        for (provider, text) in [
            (
                "ORACLE",
                "SELECT id, sysdate FROM sales.orders o, sales.customer c WHERE o.cid = c.id(+)",
            ),
            ("ORACLE", "SELECT 1 FROM dual"),
            (
                "POSTGRESQL",
                "SELECT o.id::text FROM public.orders o LEFT JOIN LATERAL (SELECT 1) l ON true LIMIT 5",
            ),
            ("MYSQL", "SELECT `id` FROM `shop`.`orders` LIMIT 5, 10"),
        ] {
            let usage = analyze(text, CommandType::Text, provider);
            assert_eq!(usage.uncertain, None, "{text}");
        }
    }

    fn sql(text: &str) -> SqlUsage {
        analyze(text, CommandType::Text, "SQL")
    }

    fn objects(usage: &SqlUsage, kind: ObjectUse) -> Vec<String> {
        usage
            .objects
            .iter()
            .filter(|o| o.use_kind == kind)
            .map(|o| format!("{}{}", o.object.display(), if o.certain { "" } else { "?" }))
            .collect()
    }

    fn column(usage: &SqlUsage, name: &str) -> Option<(Vec<String>, bool)> {
        usage
            .columns
            .iter()
            .find(|c| c.column.eq_ignore_ascii_case(name))
            .map(|c| {
                (
                    c.owners.iter().map(ObjectName::display).collect(),
                    c.certain,
                )
            })
    }

    #[test]
    fn qualified_columns_belong_to_their_alias() {
        let u = sql(
            "SELECT o.Id, c.Name AS Customer FROM dbo.Orders o JOIN Sales.Customer AS c ON c.Id = o.CustomerId WHERE o.Status = 1",
        );
        assert_eq!(
            objects(&u, ObjectUse::Table),
            ["dbo.Orders", "Sales.Customer"]
        );
        assert_eq!(
            column(&u, "Name"),
            Some((vec!["Sales.Customer".into()], true))
        );
        assert_eq!(
            column(&u, "Status"),
            Some((vec!["dbo.Orders".into()], true))
        );
        assert_eq!(column(&u, "Customer"), None, "an alias is not a column");
    }

    #[test]
    fn unqualified_columns_are_sure_only_with_one_table() {
        let one = sql("SELECT Total, Status FROM dbo.Orders ORDER BY Placed");
        for name in ["Total", "Status", "Placed"] {
            assert_eq!(
                column(&one, name),
                Some((vec!["dbo.Orders".into()], true)),
                "{name}"
            );
        }
        let two = sql("SELECT Total FROM dbo.Orders o JOIN dbo.Lines l ON l.OrderId = o.Id");
        assert_eq!(
            column(&two, "Total"),
            Some((vec!["dbo.Orders".into(), "dbo.Lines".into()], false))
        );
    }

    #[test]
    fn comments_strings_and_aliases_are_not_uses() {
        let u = sql(
            "-- FROM dbo.Old\nSELECT 'dbo.Secret' AS Note, Net = Total * 2, COUNT(*) n /* Legacy */ FROM dbo.Orders",
        );
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders"]);
        for name in ["Note", "Net", "n", "Legacy", "*", "COUNT"] {
            assert_eq!(column(&u, name), None, "{name}");
        }
        assert!(column(&u, "Total").is_some());
        assert_eq!(u.uncertain, None);
    }

    #[test]
    fn stars() {
        assert_eq!(
            column(&sql("SELECT * FROM T"), "*"),
            Some((vec!["T".into()], true))
        );
        assert_eq!(
            column(&sql("SELECT TOP (5) * FROM T"), "*"),
            Some((vec!["T".into()], true))
        );
        assert_eq!(
            column(&sql("SELECT TOP 5 * FROM T"), "*"),
            Some((vec!["T".into()], true))
        );
        let u = sql("SELECT a.* FROM dbo.A a JOIN dbo.B b ON a.x = b.x");
        assert_eq!(column(&u, "*"), Some((vec!["dbo.A".into()], true)));
        assert_eq!(column(&sql("SELECT a * b FROM T"), "*"), None);
    }

    #[test]
    fn ctes_temp_tables_and_derived_tables_are_not_objects() {
        let u = sql(
            "WITH recent AS (SELECT Id, Total FROM dbo.Orders) SELECT r.Total FROM recent r JOIN #tmp t ON t.Id = r.Id",
        );
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders"]);
        let (owners, _) = column(&u, "Total").unwrap();
        assert_eq!(owners, ["dbo.Orders"]);
        let u = sql("SELECT d.Total FROM (SELECT Total FROM dbo.Orders) d");
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders"]);
    }

    #[test]
    fn procedures() {
        let u = analyze("[dbo].[Get Totals];1", CommandType::StoredProcedure, "SQL");
        assert_eq!(objects(&u, ObjectUse::Routine), ["dbo.Get Totals"]);
        for text in [
            "EXEC dbo.GetTotals @from, @to",
            "exec dbo.GetTotals",
            "dbo.GetTotals @from",
            "{call dbo.GetTotals(?)}",
            "DECLARE @r int; EXEC @r = dbo.GetTotals @from",
        ] {
            let u = sql(text);
            assert_eq!(objects(&u, ObjectUse::Routine), ["dbo.GetTotals"], "{text}");
            assert_eq!(u.uncertain, None, "{text}");
        }
    }

    #[test]
    fn functions() {
        let u = sql("SELECT dbo.Tax(o.Total) FROM dbo.Orders o CROSS APPLY dbo.Split(o.Tags) s");
        assert_eq!(objects(&u, ObjectUse::Routine), ["dbo.Split", "dbo.Tax"]);
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders"]);
        let u = sql("SELECT Id FROM dbo.Orders (NOLOCK)");
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders"]);
    }

    #[test]
    fn dynamic_sql_is_flagged_and_read_as_a_guess() {
        let u = sql("DECLARE @s nvarchar(max) = N'SELECT Id FROM dbo.Orders'; EXEC(@s)");
        assert_eq!(u.uncertain, Some(Uncertainty::DynamicSql));
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders?"]);
        assert_eq!(column(&u, "Id"), Some((vec!["dbo.Orders".into()], false)));
        assert_eq!(
            sql("EXEC sp_executesql @s").uncertain,
            Some(Uncertainty::DynamicSql)
        );
        assert_eq!(sql("EXEC @s").uncertain, Some(Uncertainty::DynamicSql));
        for text in [
            "SELECT q.Id FROM OPENQUERY(Remote, 'SELECT Id FROM dbo.Orders') q",
            "SELECT Id FROM OPENROWSET('MSOLEDBSQL', 'Server=r;', 'SELECT Id FROM dbo.Orders') q",
            "SELECT q.Id FROM dbo.X x JOIN openquery ( Remote , 'SELECT Id FROM dbo.Orders' ) q ON 1 = 1",
        ] {
            let u = sql(text);
            assert_eq!(u.uncertain, Some(Uncertainty::DynamicSql), "{text}");
            let read = objects(&u, ObjectUse::Table);
            assert!(read.contains(&"dbo.Orders?".to_owned()), "{text}: {read:?}");
        }
        let far = sql("SELECT Id FROM OPENDATASOURCE('MSOLEDBSQL', 'Server=r;').Sales.dbo.Orders");
        assert_eq!(far.uncertain, Some(Uncertainty::DynamicSql));
    }

    #[test]
    fn expressions() {
        let u = sql("=\"SELECT Id FROM dbo.Orders WHERE Region = '\" & Parameters!R.Value & \"'\"");
        assert_eq!(u.uncertain, Some(Uncertainty::Expression));
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders?"]);
        // Nothing but joined literals is a fixed text.
        let u = sql("=\"SELECT Id \" & \"FROM dbo.Orders\"");
        assert_eq!(u.uncertain, None);
        assert_eq!(objects(&u, ObjectUse::Table), ["dbo.Orders"]);
        let u = analyze(
            "=IIf(Parameters!X.Value, \"dbo.A\", \"dbo.B\")",
            CommandType::StoredProcedure,
            "SQL",
        );
        assert_eq!(objects(&u, ObjectUse::Routine), ["dbo.A?", "dbo.B?"]);
    }

    #[test]
    fn other_languages_are_not_guessed_at() {
        let u = analyze(
            "SELECT [Measures].[x] ON 0 FROM [Cube]",
            CommandType::Text,
            "OLEDB-MD",
        );
        assert_eq!(u.uncertain, Some(Uncertainty::NotSql));
        assert!(u.objects.is_empty());
    }

    #[test]
    fn names() {
        let n = ObjectName::parse("[My Db]..[a]]b]").unwrap();
        assert_eq!(n.display(), "My Db..a]b");
        assert_eq!(
            ObjectName::parse("srv.db.dbo.t").unwrap().display(),
            "db.dbo.t"
        );
        assert_eq!(ObjectName::parse(""), None);
        assert!(same_object(
            &ObjectName::parse("dbo.T").unwrap(),
            &ObjectName::parse("db.DBO.t").unwrap()
        ));
    }

    #[test]
    fn arbitrary_text_does_not_panic() {
        for text in [
            "",
            ";",
            "''",
            "SELECT",
            "SELECT * FROM",
            "((((",
            "a.b.c.d.e",
            "EXEC",
            "=\"",
            "é.ü",
            "TOP *",
            ")*",
        ] {
            sql(text);
            analyze(text, CommandType::StoredProcedure, "ORACLE");
        }
    }
}

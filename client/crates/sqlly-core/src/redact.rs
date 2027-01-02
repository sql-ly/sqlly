use sqlly_lang::kql::lexer as kql;
use sqlly_lang::seclex::{ConstructKind, LexEngine, Piece, TextReading, text_readings};
use sqlly_lang::sqlmodel::DatabaseType;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

const REDACTED_STRING_LITERAL: &str = "'<redacted>'";
const REDACTED_COMMENT: &str = "<redacted comment>";
const REDACTED_TOKEN: &str = "<redacted>";

const SENSITIVE_KEYWORDS: &[&str] = &["IDENTITY_VALUE", "KEY_SOURCE", "PASSWORD", "SECRET"];

/// Masks secret-bearing content in a SQL buffer before it leaves the machine:
/// - single-quoted string literals ('...' with '' escapes) -> `'<redacted>'`
/// - binary literals (0x[0-9A-Fa-f]+) -> `0x0`
/// - the value after PASSWORD/SECRET/IDENTITY-style keywords even when unquoted
///
/// Identifiers, keywords, numbers, and structure are preserved so reviewers
/// can still reproduce the completion context. Comment delimiters stay; bodies
/// become `<redacted comment>`.
///
/// Text that reads like DAX or KQL is redacted by those rules, under which a
/// double-quoted text is a value too. A caller that knows the database should
/// use [`redact_query`], which need not guess.
pub fn redact_sql(sql: &str) -> String {
    if looks_like_dax(sql) {
        return redact_statement(&redact_dax(sql, false), Quoting::UNKNOWN);
    }
    if looks_like_kql(sql) {
        return redact_statement(&redact_kql(sql, false), Quoting::UNKNOWN);
    }
    redact_statement(sql, Quoting::UNKNOWN)
}

/// [`redact_sql`] by the quoting rules of the database the text was written
/// for. DAX writes its values as `"text"` and its tables as `'Table'`, and
/// KQL takes both quotes for values; read as SQL, the values would stay and
/// the names would go.
pub fn redact_query(text: &str, engine: Option<DatabaseType>) -> String {
    match engine {
        // MDX and `$SYSTEM` queries put values in single quotes.
        Some(engine) if engine.is_dax() => {
            redact_dax(text, !matches!(first_word(text), "SELECT" | "WITH"))
        }
        // A cluster also takes T-SQL.
        Some(engine) if engine.is_kql() && !sqlly_lang::kql::request::is_tsql(text) => {
            redact_kql(text, true)
        }
        Some(engine) => redact_statement(text, Quoting::of(engine)),
        None => redact_sql(text),
    }
}

/// [`redact_query`] for a text in two parts, as around a cursor. Each part on
/// its own could start or end inside a value, so the whole is redacted and
/// then divided. Where the two do not line up, the second part is left out.
pub fn redact_query_split(text: &str, at: usize, engine: Option<DatabaseType>) -> (String, String) {
    let before = redact_query(&text[..at], engine);
    let whole = redact_query(text, engine);
    match whole.strip_prefix(&before) {
        Some(after) => {
            let after = after.to_string();
            (before, after)
        }
        None => (before, REDACTED_TOKEN.to_string()),
    }
}

/// How a database reads the quotes in a statement.
#[derive(Clone, Copy)]
struct Quoting {
    /// `"…"` is a value and not a name.
    double_is_value: bool,
    /// Whether a backslash escapes a quote; `None` when not known.
    backslash: Option<bool>,
}

impl Quoting {
    /// The database is not known: `"…"` counts as a value.
    const UNKNOWN: Quoting = Quoting {
        double_is_value: true,
        backslash: None,
    };

    fn of(engine: DatabaseType) -> Quoting {
        use LexEngine::{BigQuery, ClickHouse, Databricks, MySql, Snowflake};
        let engine = LexEngine::for_database(engine);
        Quoting {
            double_is_value: matches!(engine, Some(MySql | BigQuery | Databricks)),
            backslash: Some(matches!(
                engine,
                Some(MySql | BigQuery | Databricks | ClickHouse | Snowflake)
            )),
        }
    }

    /// Where the value that starts at `at` with a quote ends, and whether the
    /// text after it can be read. It cannot when a backslash stands before
    /// the closing quote and nobody knows whether it escapes it.
    fn value_end(self, bytes: &[u8], at: usize) -> (usize, bool) {
        let quote = bytes[at];
        let mut i = at + 1;
        while i < bytes.len() {
            if bytes[i] == b'\\' && self.backslash != Some(false) {
                if self.backslash.is_none() && bytes.get(i + 1) == Some(&quote) {
                    return (bytes.len(), false);
                }
                i += 2;
            } else if bytes[i] != quote {
                i += 1;
            } else if bytes.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return (i + 1, true);
            }
        }
        (bytes.len(), true)
    }
}

/// The first word of a query in upper case, past spaces and comments, when it
/// is one of the words told apart here; empty otherwise.
fn first_word(text: &str) -> &'static str {
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == ';');
        if rest.starts_with("--") || rest.starts_with("//") {
            rest = rest.find('\n').map_or("", |end| &rest[end..]);
        } else if let Some(body) = rest.strip_prefix("/*") {
            rest = body.find("*/").map_or("", |end| &body[end + 2..]);
        } else {
            break;
        }
    }
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    ["EVALUATE", "DEFINE", "SELECT", "WITH"]
        .into_iter()
        .find(|word| rest[..end].eq_ignore_ascii_case(word))
        .unwrap_or("")
}

fn looks_like_dax(text: &str) -> bool {
    match first_word(text) {
        "EVALUATE" => true,
        // SQL*Plus has a DEFINE as well.
        "DEFINE" => text
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .any(|word| word.eq_ignore_ascii_case("EVALUATE")),
        _ => false,
    }
}

/// Whether a pipe leads to a KQL operator, or the text starts as KQL or as a
/// management command does. SQL that also fits (a bitwise `|` before a column
/// with such a name, `PRINT` in T-SQL) only loses more.
fn looks_like_kql(text: &str) -> bool {
    const OPERATORS: &[&str] = &[
        "as",
        "consume",
        "count",
        "distinct",
        "evaluate",
        "extend",
        "filter",
        "invoke",
        "join",
        "limit",
        "lookup",
        "make-series",
        "mv-apply",
        "mv-expand",
        "order",
        "parse",
        "parse-kv",
        "parse-where",
        "partition",
        "project",
        "project-away",
        "project-keep",
        "project-rename",
        "project-reorder",
        "render",
        "sample",
        "sample-distinct",
        "scan",
        "search",
        "serialize",
        "sort",
        "summarize",
        "take",
        "top",
        "top-nested",
        "union",
        "where",
    ];
    let start = text.trim_start();
    let command = start
        .strip_prefix('.')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()));
    let opening = start.split_whitespace().next().unwrap_or("");
    if command
        || ["let", "print"]
            .iter()
            .any(|word| opening.eq_ignore_ascii_case(word))
    {
        return true;
    }
    text.split('|').skip(1).any(|part| {
        let part = part.trim_start();
        let end = part
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(part.len());
        OPERATORS
            .iter()
            .any(|operator| part[..end].eq_ignore_ascii_case(operator))
    })
}

/// Hides `"values"` and comments, and `'names'` too unless `keep_names`.
/// Also reads prose, as in a chat: an apostrophe that closes nothing on its
/// line is only an apostrophe.
fn redact_dax(text: &str, keep_names: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let taken = if rest.starts_with("--") || rest.starts_with("//") {
            out.push_str(&rest[..2]);
            out.push_str(REDACTED_COMMENT);
            line_end(rest)
        } else if let Some(body) = rest.strip_prefix("/*") {
            out.push_str("/*");
            out.push_str(REDACTED_COMMENT);
            match body.find("*/") {
                Some(end) => {
                    out.push_str("*/");
                    end + 4
                }
                None => rest.len(),
            }
        } else if c == '"' {
            out.push_str("\"<redacted>\"");
            quoted_end(rest, '"').unwrap_or_else(|| line_end(rest))
        } else if c == '\'' {
            match quoted_end(rest, '\'') {
                Some(end) if !keep_names => {
                    out.push_str(REDACTED_STRING_LITERAL);
                    end
                }
                // `it's "x", isn't it` holds a value, not a name.
                Some(end) if !rest[..end].contains('"') => {
                    out.push_str(&rest[..end]);
                    end
                }
                _ => {
                    out.push('\'');
                    1
                }
            }
        } else {
            out.push(c);
            c.len_utf8()
        };
        rest = &rest[taken..];
    }
    out
}

fn line_end(text: &str) -> usize {
    text.find(['\n', '\r']).unwrap_or(text.len())
}

/// Where the quoted text at the start of `text` ends, on the same line, with
/// a doubled quote inside it for the quote itself.
fn quoted_end(text: &str, quote: char) -> Option<usize> {
    let mut chars = text.char_indices().skip(1).peekable();
    while let Some((at, c)) = chars.next() {
        if c == quote {
            if chars.peek().is_some_and(|(_, next)| *next == quote) {
                chars.next();
            } else {
                return Some(at + 1);
            }
        } else if matches!(c, '\n' | '\r') {
            return None;
        }
    }
    None
}

/// Hides strings of every kind and comments. With `keep_names`, a column or
/// table written as `["Name"]` stays, except inside `dynamic(…)`, where it is
/// a list of values.
fn redact_kql(text: &str, keep_names: bool) -> String {
    let tokens = kql::lex(text);
    let is = |at: Option<usize>, sign: &str| {
        at.and_then(|at| tokens.get(at))
            .is_some_and(|token| &text[token.start..token.end] == sign)
    };
    let ingests = text
        .trim_start()
        .get(..7)
        .is_some_and(|start| start.eq_ignore_ascii_case(".ingest"));
    let mut out = String::with_capacity(text.len());
    // Open brackets since `dynamic(`, or 0 outside of it.
    let mut in_dynamic = 0usize;
    let mut last_word_is_dynamic = false;
    for (at, token) in tokens.iter().enumerate() {
        let part = &text[token.start..token.end];
        // What follows here are rows, not a query.
        if ingests && token.kind != kql::TokenKind::String && text[token.start..].starts_with("<|")
        {
            out.push_str("<| ");
            out.push_str(REDACTED_TOKEN);
            break;
        }
        match token.kind {
            kql::TokenKind::Whitespace => {
                out.push_str(part);
                continue;
            }
            kql::TokenKind::LParen if in_dynamic > 0 || last_word_is_dynamic => in_dynamic += 1,
            kql::TokenKind::RParen => in_dynamic = in_dynamic.saturating_sub(1),
            _ => {}
        }
        last_word_is_dynamic =
            token.kind == kql::TokenKind::Ident && part.eq_ignore_ascii_case("dynamic");
        match token.kind {
            kql::TokenKind::String
                if keep_names
                    && in_dynamic == 0
                    && part.starts_with(['"', '\''])
                    && is(at.checked_sub(1), "[")
                    && is(Some(at + 1), "]") =>
            {
                out.push_str(part);
            }
            kql::TokenKind::String => out.push_str("\"<redacted>\""),
            // A string with no end.
            kql::TokenKind::Unknown if part.len() > 1 => out.push_str("\"<redacted>\""),
            kql::TokenKind::Comment => {
                out.push_str("//");
                out.push_str(REDACTED_COMMENT);
            }
            _ => out.push_str(part),
        }
    }
    out
}

fn redact_statement(sql: &str, quoting: Quoting) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            out.push_str("/*");
            out.push_str(REDACTED_COMMENT);
            i += 2;
            while i + 1 < bytes.len() {
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    out.push_str("*/");
                    i += 2;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            out.push_str("--");
            out.push_str(REDACTED_COMMENT);
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'\'' || (bytes[i] == b'"' && quoting.double_is_value) {
            out.push_str(if bytes[i] == b'"' {
                "\"<redacted>\""
            } else {
                REDACTED_STRING_LITERAL
            });
            let (end, readable) = quoting.value_end(bytes, i);
            if !readable {
                out.push(' ');
                out.push_str(REDACTED_TOKEN);
            }
            i = end;
            continue;
        }
        if bytes[i] == b'[' {
            out.push('[');
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                out.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() {
                out.push(']');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'"' {
            out.push('"');
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                out.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() {
                out.push('"');
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'0' && i + 1 < bytes.len() && (bytes[i + 1] == b'x' || bytes[i + 1] == b'X')
        {
            out.push_str("0x0");
            i += 2;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            continue;
        }
        if let Some(keyword_len) = sensitive_keyword_len(sql, i) {
            out.push_str(&sql[i..i + keyword_len]);
            i += keyword_len;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                out.push(bytes[i] as char);
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'=' {
                out.push('=');
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    out.push(bytes[i] as char);
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'\'' || bytes[i] == b'"') {
                    // Read as any other value or name.
                    continue;
                } else {
                    out.push_str(REDACTED_TOKEN);
                    while i < bytes.len() && is_unquoted_secret_char(bytes[i]) {
                        i += 1;
                    }
                }
            }
            continue;
        }

        let ch = sql[i..].chars().next().expect("byte index on valid utf-8");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_unquoted_secret_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'$' | b'/')
}

fn sensitive_keyword_len(sql: &str, start: usize) -> Option<usize> {
    if start > 0 {
        let prev = sql.as_bytes()[start - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return None;
        }
    }
    let tail = &sql[start..];
    for keyword in SENSITIVE_KEYWORDS {
        if tail.len() >= keyword.len()
            && tail.as_bytes()[..keyword.len()].eq_ignore_ascii_case(keyword.as_bytes())
            && !keyword_continues(tail, keyword.len())
        {
            return Some(keyword.len());
        }
    }
    None
}

fn keyword_continues(tail: &str, len: usize) -> bool {
    tail.as_bytes()
        .get(len)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// The PowerShell command that takes a password as plain text.
const SECURE_STRING: &str = "convertto-securestring";

/// What replaces a secret in [`mask_statement_secrets`].
const MASKED: &str = "***";

/// Text times readings that is still read under every reading its engine
/// could apply. Larger text is read under the default one only, or not kept.
const MAX_READ: usize = 64 * 1024 * 1024;

/// How deep SQL held as text inside SQL is read. What lies deeper is hidden
/// whole when it holds a word that can name a secret.
const MAX_INSIDE: usize = 4;

/// What reading the text inside literals may cost: this many times the whole
/// text, and [`FREE_INSIDE`] bytes on top so that short text never runs out.
/// Literals left over are treated as too deep.
const WORK_INSIDE: usize = 64;
const FREE_INSIDE: usize = 256 * 1024;

/// Hide the secrets a statement hands to the server while keeping everything
/// else readable: the audit log's "full text" setting still must not keep
/// passwords.
///
/// Unlike [`redact_sql`], which drops every literal before text leaves the
/// machine, this touches only values that follow a word that names a secret
/// (`PASSWORD 'x'`, `IDENTIFIED BY x`, `SECRET => 'x'`, `CREDENTIALS '…'`),
/// the arguments of the login procedures and other functions that take one by
/// position, and `password=…`, `"password": …` or `user:pass@` inside a
/// literal. A literal is also read as SQL in its own right, for `EXEC('…')`
/// and the commands of Agent jobs, and as a command line (`sqlcmd -P x`,
/// `-Password x`). One that names a secret and cannot be read is hidden
/// whole. On a command
/// engine (Redis and its relatives) the text is read as commands and the
/// arguments of `AUTH`, `ACL SETUSER` and the password settings are hidden.
///
/// A password in ordinary prose is not found: nothing marks it as one.
///
/// Where literals begin and end comes from the security lexer, under every
/// reading `engine` could apply: reading a quote wrong would shift every
/// literal after it and print a password as code. Text that ends inside a
/// literal is hidden from the word that names a secret up to the next `;`.
///
/// Takes time in proportion to the text, whatever it holds.
#[must_use]
pub fn mask_statement_secrets(text: &str, engine: DatabaseType) -> String {
    if engine.is_document_store() {
        return mask_document_secrets(text);
    }
    if engine.is_command_engine() {
        return text
            .split_inclusive('\n')
            .map(mask_redis_line)
            .collect::<String>();
    }
    let hidden = merged(secret_spans(text, engine));
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (start, end, _) in hidden {
        out.push_str(&text[done..start]);
        out.push_str(MASKED);
        done = end;
    }
    out.push_str(&text[done..]);
    out
}

/// The value after every `pwd`, `password`, `secret`, `token` or `apiKey`
/// field of a document-store request, up to the next `,`, `}`, `)` or line
/// break outside its quotes.
fn mask_document_secrets(text: &str) -> String {
    const NAMES: [&str; 7] = [
        "pwd", "password", "passwd", "secret", "token", "apikey", "api_key",
    ];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !(bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
        let word = text[start..i].to_ascii_lowercase();
        // `db.auth(user, password)`: the arguments have no names.
        let call = matches!(word.as_str(), "auth" | "changeuserpassword");
        if !call && !NAMES.iter().any(|name| word.ends_with(name)) {
            continue;
        }
        let mut at = i;
        while at < bytes.len() && matches!(bytes[at], b'"' | b'\'' | b' ' | b'\t') {
            at += 1;
        }
        let opens = if call { b"(" as &[u8] } else { b":=" };
        if !bytes.get(at).is_some_and(|b| opens.contains(b)) {
            continue;
        }
        at += 1;
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let value = at;
        let mut quote = None;
        while at < bytes.len() {
            match (quote, bytes[at]) {
                (Some(_), b'\\') => at += 1,
                (Some(q), b) if b == q => quote = None,
                (None, b @ (b'"' | b'\'' | b'`')) => quote = Some(b),
                (None, b')') => break,
                (None, b',' | b'}' | b'\n') if !call => break,
                _ => {}
            }
            at += 1;
        }
        let at = at.min(bytes.len());
        if at > value {
            out.push_str(&text[done..value]);
            out.push_str(MASKED);
            done = at;
        }
        i = at;
    }
    out.push_str(&text[done..]);
    out
}

/// `text` without its values: every string, comment and binary literal is
/// replaced and names, keywords and numbers stay. On a command engine only
/// the names of the commands are left, since a key can say as much as a
/// value.
///
/// `None` when the text cannot be read with certainty (it ends inside a
/// literal, holds a NUL, or SQLly does not know the engine's grammar) or
/// carries rows that are no SQL ([`sends_rows`]), so that nothing is kept
/// that might be a value.
#[must_use]
pub fn strip_statement_values(text: &str, engine: DatabaseType) -> Option<String> {
    // Field names and values look alike in a document, so nothing of a
    // request is certain to be only structure.
    if engine.is_document_store() {
        return None;
    }
    if engine.is_command_engine() {
        let commands = sqlly_lang::redis::parse_script(text).ok()?;
        let names: Vec<String> = commands
            .iter()
            .map(|command| {
                let name = command.effective_name();
                let known = !name.is_empty()
                    && name.len() <= 40
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
                if known {
                    name
                } else {
                    REDACTED_TOKEN.to_string()
                }
            })
            .collect();
        return Some(names.join("\n"));
    }
    let readers = readers(text, engine);
    if !readers.certain {
        return None;
    }
    if readers.list.iter().any(|r| sends_rows(r, text, engine)) {
        return None;
    }
    let mut spans = secret_spans(text, engine);
    for reader in &readers.list {
        let clean = reader.walk(text, &mut |start, end, part| match part {
            Part::Text { .. } => spans.push((start, end, Kind::Value)),
            Part::Name { quote: b'"', .. } if readers.double_quotes_may_be_text => {
                spans.push((start, end, Kind::Value));
            }
            Part::Comment => spans.push((start, end, Kind::Comment)),
            Part::Number if matches!(text.as_bytes().get(start + 1), Some(b'x' | b'X' | b'b')) => {
                spans.push((start, end, Kind::Binary));
            }
            // SQLite takes `$name(anything)` as one parameter.
            Part::Variable => {
                if let Some(at) = text[start..end].find('(') {
                    spans.push((start + at, end, Kind::Value));
                }
            }
            _ => {}
        });
        if !clean && reader.is_primary() {
            return None;
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (start, end, kind) in merged(spans) {
        out.push_str(&text[done..start]);
        match kind {
            Kind::Value => out.push_str(REDACTED_STRING_LITERAL),
            Kind::Binary => out.push_str("0x0"),
            Kind::Comment => {
                out.push_str("/*");
                out.push_str(REDACTED_COMMENT);
                out.push_str("*/");
            }
        }
        done = end;
    }
    out.push_str(&text[done..]);
    Some(out)
}

/// `text` with nothing left that can be a stored value, for a statement of
/// somebody else's that goes to an AI provider: [`strip_statement_values`]
/// also without its numbers and whatever is in double quotes, which some
/// servers read as text. On a command engine only the command names stay.
///
/// `None` when the engine is not known or the text cannot be read with
/// certainty: then nothing of it may be sent.
#[must_use]
pub fn statement_outline(text: &str, engine: Option<DatabaseType>) -> Option<String> {
    let engine = engine?;
    let stripped = strip_statement_values(text, engine)?;
    if engine.is_command_engine() {
        return Some(stripped);
    }
    let mut out = String::with_capacity(stripped.len());
    let mut chars = stripped.chars().peekable();
    let mut in_word = false;
    while let Some(c) = chars.next() {
        if c == '"' {
            // Cut off in the middle: what is quoted is not certain.
            while chars.next()? != '"' {}
            out.push_str("\"<redacted>\"");
            in_word = false;
        } else if c.is_numeric() && !in_word {
            while chars
                .next_if(|c| c.is_alphanumeric() || matches!(c, '.' | '_'))
                .is_some()
            {}
            out.push('0');
        } else {
            in_word = c.is_alphanumeric() || c == '_';
            out.push(c);
        }
    }
    Some(out)
}

/// Whether data follows the statement in the same text: `COPY … FROM STDIN`,
/// ClickHouse's `INSERT … FORMAT CSV`, Kusto's `.ingest inline`.
fn sends_rows(reader: &Reader, text: &str, engine: DatabaseType) -> bool {
    let clickhouse = LexEngine::for_database(engine) == Some(LexEngine::ClickHouse);
    let mut first = String::new();
    let mut previous = String::new();
    let mut found = false;
    reader.walk(text, &mut |start, end, part| match part {
        Part::Space | Part::Comment => {}
        Part::Word => {
            let word = text[start..end].to_ascii_uppercase();
            // `WITH … INSERT INTO t FORMAT CSV`
            if first.is_empty() || (first == "WITH" && word == "INSERT") {
                first.clone_from(&word);
            }
            found |= match first.as_str() {
                "INSERT" => clickhouse && previous == "FORMAT",
                "COPY" => previous == "FROM" && word == "STDIN",
                // Whatever stands between: `.ingest /**/ inline`.
                "INGEST" => engine.is_kql() && word == "INLINE",
                _ => false,
            };
            previous = word;
        }
        _ => {
            previous.clear();
            if matches!(part, Part::Symbol) && text[start..].starts_with(';') {
                first.clear();
            }
        }
    });
    found
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Value,
    Binary,
    Comment,
}

/// Bytes to hide, by offset.
type Spans = Vec<(usize, usize, Kind)>;

/// `spans` in order with overlaps joined; a join is a value if any part is.
fn merged(mut spans: Spans) -> Spans {
    spans.retain(|(start, end, _)| start < end);
    spans.sort_unstable();
    let mut out: Spans = Vec::with_capacity(spans.len());
    for (start, end, kind) in spans {
        match out.last_mut() {
            Some(last) if start < last.1 => {
                last.1 = last.1.max(end);
                last.2 = last.2.min(kind);
            }
            _ => out.push((start, end, kind)),
        }
    }
    out
}

/// What the maskers need to know about a stretch of text.
#[derive(Clone, Copy)]
enum Part {
    /// A string literal; its contents without quotes and prefix.
    Text {
        from: usize,
        to: usize,
    },
    /// A KQL `h"…"` string, which its author marked as secret.
    Obfuscated {
        from: usize,
        to: usize,
    },
    /// A quoted name and the quote it opens with.
    Name {
        quote: u8,
        from: usize,
        to: usize,
    },
    Comment,
    Variable,
    Word,
    Number,
    Symbol,
    /// Whitespace, and the marks around a comment the server runs.
    Space,
}

enum Reader {
    Sql(TextReading),
    Kql,
}

struct Readers {
    list: Vec<Reader>,
    /// Whether these are all the readings the engine could apply.
    certain: bool,
    /// Whether the engine can be set to read `"…"` as text without SQLly
    /// knowing (T-SQL's QUOTED_IDENTIFIER, SQLite's fallback).
    double_quotes_may_be_text: bool,
}

fn readers(text: &str, engine: DatabaseType) -> Readers {
    if engine.is_kql() {
        return Readers {
            list: vec![Reader::Kql],
            certain: !text.contains('\0'),
            double_quotes_may_be_text: false,
        };
    }
    let Some(grammar) = LexEngine::for_database(engine) else {
        let list = LexEngine::ALL
            .into_iter()
            .filter_map(|e| text_readings(text, e).0.into_iter().next())
            .map(Reader::Sql)
            .collect();
        return Readers {
            list,
            certain: false,
            double_quotes_may_be_text: true,
        };
    };
    let (mut readings, overflowed) = text_readings(text, grammar);
    let too_large = readings.len().saturating_mul(text.len()) > MAX_READ;
    if too_large {
        readings.truncate(1);
    }
    Readers {
        list: readings.into_iter().map(Reader::Sql).collect(),
        certain: !overflowed && !too_large && !text.contains('\0'),
        double_quotes_may_be_text: matches!(grammar, LexEngine::TSql | LexEngine::Sqlite),
    }
}

impl Reader {
    fn is_primary(&self) -> bool {
        match self {
            Self::Sql(reading) => reading.primary,
            Self::Kql => true,
        }
    }

    /// Hand out `text` part by part; false when it ends inside a construct.
    fn walk(&self, text: &str, part: &mut dyn FnMut(usize, usize, Part)) -> bool {
        match self {
            Self::Sql(reading) => reading
                .walk(text, |start, end, piece| {
                    part(start, end, sql_part(start, end, piece));
                })
                .is_none(),
            Self::Kql => {
                let mut clean = true;
                for token in sqlly_lang::kql::lexer::lex(text) {
                    let (start, end) = (token.start, token.end);
                    let kind = kql_part(&text[start..end], start, token.kind);
                    clean &= !(token.kind == kql::TokenKind::Unknown
                        && text[start..end].contains(['\'', '"', '`', '~']));
                    part(start, end, kind);
                }
                clean
            }
        }
    }
}

fn sql_part(start: usize, end: usize, piece: Piece) -> Part {
    let inside = |open: usize, close: usize| {
        let from = (start + open).min(end);
        (from, end.saturating_sub(close).max(from))
    };
    match piece {
        Piece::Space | Piece::ExecOpen | Piece::ExecClose => Part::Space,
        Piece::Word => Part::Word,
        Piece::Number => Part::Number,
        Piece::Symbol | Piece::Unclosed(_) => Part::Symbol,
        Piece::Construct(c) => match c.kind {
            ConstructKind::Str { prefix_len } => {
                let (from, to) = inside(c.opener_len, c.opener_len - prefix_len);
                Part::Text { from, to }
            }
            ConstructKind::DollarQuoted => {
                let (from, to) = inside(c.opener_len, c.opener_len);
                Part::Text { from, to }
            }
            ConstructKind::QuotedIdent { open } => {
                let (from, to) = inside(1, 1);
                Part::Name {
                    quote: open,
                    from,
                    to,
                }
            }
            ConstructKind::LineComment | ConstructKind::BlockComment => Part::Comment,
            ConstructKind::Variable | ConstructKind::ExecOpen { .. } => Part::Variable,
        },
    }
}

fn kql_part(text: &str, start: usize, kind: kql::TokenKind) -> Part {
    match kind {
        kql::TokenKind::Ident => Part::Word,
        kql::TokenKind::Number => Part::Number,
        kql::TokenKind::Comment => Part::Comment,
        kql::TokenKind::Whitespace => Part::Space,
        kql::TokenKind::String => {
            let prefix = text.find(['\'', '"', '`', '~']).unwrap_or(0);
            let quote = if text[prefix..].starts_with("```") || text[prefix..].starts_with("~~~") {
                3
            } else {
                1
            };
            let from = start + (prefix + quote).min(text.len());
            let to = (start + text.len().saturating_sub(quote)).max(from);
            if text[..prefix].contains(['h', 'H']) {
                Part::Obfuscated { from, to }
            } else {
                Part::Text { from, to }
            }
        }
        _ => Part::Symbol,
    }
}

/// Everything in `text` that is a secret under any reading of it.
fn secret_spans(text: &str, engine: DatabaseType) -> Spans {
    let readers = readers(text, engine);
    let budget = Cell::new(
        text.len()
            .saturating_mul(WORK_INSIDE)
            .saturating_add(FREE_INSIDE),
    );
    let (mut spans, certain) = find_secrets(
        text,
        &readers,
        &Inside {
            engine,
            depth: 0,
            tool: names_a_tool(text),
            double_quotes_may_be_text: readers.double_quotes_may_be_text,
            budget: &budget,
            read: RefCell::default(),
        },
    );
    if !certain {
        after_secret_words(text, &mut spans);
    }
    spans
}

/// The secrets in `text`, and whether it could be read with certainty.
fn find_secrets(text: &str, readers: &Readers, inside: &Inside<'_>) -> (Spans, bool) {
    let mut spans = Vec::new();
    let mut certain = readers.certain;
    for reader in &readers.list {
        let mut finder = SecretFinder::new(text, &mut spans, inside, reader.is_primary());
        let clean = reader.walk(text, &mut |start, end, part| finder.part(start, end, part));
        finder.finish();
        certain &= clean || !reader.is_primary();
    }
    (spans, certain)
}

/// How the literals of one text are read.
struct Inside<'a> {
    engine: DatabaseType,
    /// How many literals surround the text.
    depth: usize,
    /// The whole statement names a tool whose `-P` is a password.
    tool: bool,
    double_quotes_may_be_text: bool,
    /// Bytes that may still be read inside literals.
    budget: &'a Cell<usize>,
    /// Literals read already, by offset, and whether each was hidden whole:
    /// most readings of a text find the same ones.
    read: RefCell<HashMap<(usize, usize), bool>>,
}

/// The text a literal stands for, as far as its own quotes go: `''` is one
/// quote, and so is `\'`.
struct Unquoted {
    text: String,
    /// Where in `text` a quote stands for two bytes of the literal.
    doubled: Vec<usize>,
}

impl Unquoted {
    fn new(raw: &str, quote: u8) -> Self {
        let bytes = raw.as_bytes();
        let mut text = String::with_capacity(raw.len());
        let mut doubled = Vec::new();
        let mut done = 0;
        let mut i = 0;
        while matches!(quote, b'\'' | b'"') && i < bytes.len() {
            if bytes[i] != quote {
                i += 1;
                continue;
            }
            let end = skip(bytes, i, |b| b == quote);
            let mut left = end - i;
            // An odd one after a backslash is escaped by it.
            if left % 2 == 1 && i > done && bytes[i - 1] == b'\\' {
                text.push_str(&raw[done..i - 1]);
                doubled.push(text.len());
                text.push(char::from(quote));
                left -= 1;
            } else {
                text.push_str(&raw[done..i]);
            }
            for _ in 0..left / 2 {
                doubled.push(text.len());
                text.push(char::from(quote));
            }
            if left % 2 == 1 {
                text.push(char::from(quote));
            }
            done = end;
            i = end;
        }
        text.push_str(&raw[done..]);
        Self { text, doubled }
    }

    /// Where the byte at `at` of the text is in the literal.
    fn original(&self, at: usize) -> usize {
        at + self.doubled.partition_point(|quote| *quote < at)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    Nothing,
    /// The next string literal is a secret.
    Literal,
    /// The next literal, quoted name or bare word is a secret.
    Anything,
    /// Every argument up to the end of the statement is.
    EveryArgument,
    /// The next string literal after an equals sign is.
    Equals,
}

fn names_a_secret(word: &str) -> bool {
    // `api_key`, `apiKey` and `x-api-key` are one name.
    let joined;
    let word = if word.contains(['_', '-']) {
        joined = word.replace(['_', '-'], "");
        &joined
    } else {
        word
    };
    [
        "PASSWORD",
        "PASSWD",
        "PWD",
        "SECRET",
        "TOKEN",
        "ACCESSKEY",
        "SECRETKEY",
        "ACCOUNTKEY",
        "APIKEY",
        "ENCRYPTIONKEY",
        "MASTERKEY",
        "PRIVATEKEY",
        "PASSPHRASE",
        "CREDENTIALS",
        "KEYSOURCE",
        "IDENTITYVALUE",
        "CONNECTIONSTRING",
        "SECRETSTRING",
        "AUTHORIZATION",
    ]
    .iter()
    .any(|suffix| word.ends_with(suffix))
}

/// SQL Server procedures that take a password by position.
fn is_login_procedure(word: &str) -> bool {
    matches!(
        word,
        "SP_ADDLOGIN" | "SP_PASSWORD" | "SP_ADDLINKEDSRVLOGIN" | "SP_ADDAPPROLE" | "SP_SETAPPROLE"
    )
}

/// Words that start another T-SQL statement and so are no argument.
fn starts_a_statement(word: &str) -> bool {
    matches!(
        word,
        "ALTER"
            | "BACKUP"
            | "BEGIN"
            | "CREATE"
            | "DECLARE"
            | "DELETE"
            | "DENY"
            | "DROP"
            | "EXEC"
            | "EXECUTE"
            | "GO"
            | "GRANT"
            | "IF"
            | "INSERT"
            | "KILL"
            | "MERGE"
            | "PRINT"
            | "RESTORE"
            | "REVOKE"
            | "SELECT"
            | "SET"
            | "TRUNCATE"
            | "UPDATE"
            | "USE"
            | "WITH"
    )
}

/// SQLite's encryption settings, and DuckDB's for Parquet.
fn is_key_pragma(word: &str) -> bool {
    matches!(
        word,
        "KEY" | "REKEY" | "HEXKEY" | "HEXREKEY" | "TEXTKEY" | "TEXTREKEY" | "ADD_PARQUET_KEY"
    )
}

/// The statements in which a word means a secret that means none elsewhere.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lead {
    /// No word of the statement came yet.
    Start,
    /// How many words came after it.
    Pragma(usize),
    Attach,
    /// `CONNECT user/password@db`
    Connect,
    Declare,
    Other,
}

/// A call that takes a secret by position and is still open.
struct Call {
    /// Parentheses open inside it.
    depth: usize,
    argument: usize,
    secret: std::ops::Range<usize>,
}

/// More such calls than this inside each other are read as all secret.
const MAX_CALLS: usize = 16;

/// Reads one text part by part and notes the secrets in it.
struct SecretFinder<'a> {
    text: &'a str,
    spans: &'a mut Spans,
    inside: &'a Inside<'a>,
    /// This is the engine's default reading.
    primary: bool,
    expect: Expect,
    /// Words since IDENTIFIED (`IDENTIFIED WITH plugin BY 'x'`), if any.
    since_identified: Option<usize>,
    /// Past a hidden secret, `REPLACE` names the one before it (Oracle, MySQL).
    hid_one: bool,
    last_was_password: bool,
    /// An equals sign came since the word that names a secret.
    equals: bool,
    /// Nothing but space came since a hidden literal; the next one is more
    /// of the same value (`'abc' 'def'`).
    continues: bool,
    /// Where an unquoted secret that is still going on starts.
    bare: Option<usize>,
    /// The literal before asked for the secret, across `,` and `+`.
    asked_by_text: bool,
    lead: Lead,
    /// Open parentheses.
    depth: usize,
    /// The word just read takes secrets as arguments if a call follows.
    called: Option<std::ops::Range<usize>>,
    calls: Vec<Call>,
}

impl<'a> SecretFinder<'a> {
    fn new(text: &'a str, spans: &'a mut Spans, inside: &'a Inside<'a>, primary: bool) -> Self {
        Self {
            text,
            spans,
            inside,
            primary,
            expect: Expect::Nothing,
            since_identified: None,
            hid_one: false,
            last_was_password: false,
            equals: false,
            continues: false,
            bare: None,
            asked_by_text: false,
            lead: Lead::Start,
            depth: 0,
            called: None,
            calls: Vec::new(),
        }
    }

    fn open_call(&mut self, argument: usize, secret: std::ops::Range<usize>) {
        if self.calls.len() == MAX_CALLS {
            self.calls[0].secret = 0..usize::MAX;
            return;
        }
        self.calls.push(Call {
            depth: self.depth,
            argument,
            secret,
        });
    }

    fn hide(&mut self, start: usize, end: usize) {
        self.spans.push((start, end, Kind::Value));
        self.hid_one = true;
    }

    fn finish(&mut self) {
        if let Some(start) = self.bare.take() {
            self.hide(start, self.text.len());
        }
    }

    /// Note the secrets in a literal that nothing around it marks as one.
    /// True when it was hidden whole. That takes a literal of the default
    /// reading: under another one half the statement can look like a literal
    /// (`'C:\'; … '`), and there only the secrets found in it are hidden.
    fn look_inside(&mut self, from: usize, to: usize) -> bool {
        // Too short for a secret and its name. A statement can hold millions
        // of these, so they are not remembered; `-Pab` still counts.
        if to - from < 5 {
            command_line_secrets(&self.text[from..to], from, self.inside.tool, self.spans);
            return false;
        }
        if let Some(whole) = self.inside.read.borrow().get(&(from, to)) {
            return *whole;
        }
        let text = &self.text[from..to];
        connection_string_secrets(text, from, self.spans);
        command_line_secrets(text, from, self.inside.tool, self.spans);
        secure_string_secrets(text, from, self.spans);
        net_secrets(text, from, self.spans);
        let unread = mentions_a_secret(text) && !self.read_as_sql(from, to);
        let whole = unread && self.primary;
        if whole {
            self.spans.push((from, to, Kind::Value));
        }
        self.inside.read.borrow_mut().insert((from, to), whole);
        whole
    }

    /// Find the secrets in a literal by reading it as SQL. False when it
    /// cannot be read, lies too deep or would take too long.
    fn read_as_sql(&mut self, from: usize, to: usize) -> bool {
        let inside = self.inside;
        if inside.depth == MAX_INSIDE {
            return false;
        }
        let quote = from.checked_sub(1).map_or(0, |at| self.text.as_bytes()[at]);
        let sql = Unquoted::new(&self.text[from..to], quote);
        let readers = readers(&sql.text, inside.engine);
        let work = sql.text.len().saturating_mul(readers.list.len() + 1);
        let Some(left) = inside.budget.get().checked_sub(work) else {
            return false;
        };
        inside.budget.set(left);
        let (spans, certain) = find_secrets(
            &sql.text,
            &readers,
            &Inside {
                engine: inside.engine,
                depth: inside.depth + 1,
                tool: inside.tool,
                double_quotes_may_be_text: readers.double_quotes_may_be_text,
                budget: inside.budget,
                read: RefCell::default(),
            },
        );
        for (start, end, kind) in spans {
            let start = from + sql.original(start);
            self.spans.push((start, from + sql.original(end), kind));
        }
        certain
    }

    fn part(&mut self, start: usize, end: usize, part: Part) {
        let text = &self.text[start..];
        if let Some(from) = self.bare {
            // An unquoted secret runs up to a space or a mark that ends it.
            let ends = match part {
                Part::Space | Part::Comment => true,
                Part::Symbol => text.starts_with([';', ',', ')']),
                _ => false,
            };
            if !ends {
                return;
            }
            self.bare = None;
            self.hide(from, start);
        }
        match part {
            Part::Space | Part::Comment => {}
            Part::Obfuscated { from, to } => {
                self.hide(from, to);
                self.expect = Expect::Nothing;
            }
            Part::Text { from, to } => {
                let hide = self.continues
                    || self.calls.iter().any(|c| c.secret.contains(&c.argument))
                    || matches!(
                        self.expect,
                        Expect::Literal | Expect::Anything | Expect::EveryArgument
                    );
                // Hidden for what the literal before it says, this one can
                // still be what names the next: `'…, ' + 'db_password', 'x'`.
                let may_ask = !hide || self.continues || self.asked_by_text;
                // One that could not be read may end in the middle of a
                // secret: `'… PASSWORD = ''hun' + 'ter2'''`.
                self.continues = if hide {
                    self.hide(from, to);
                    true
                } else {
                    self.look_inside(from, to)
                };
                if may_ask && self.depth > 0 && is_a_pattern_for_a_secret(&self.text[from..to]) {
                    self.open_call(0, 1..usize::MAX);
                }
                if !matches!(self.expect, Expect::EveryArgument | Expect::Equals) {
                    self.asked_by_text = may_ask && asks_for_a_secret(&self.text[from..to]);
                    self.equals = false;
                    self.expect = if self.asked_by_text {
                        Expect::Literal
                    } else {
                        Expect::Nothing
                    };
                }
            }
            Part::Name { quote, from, to } => {
                self.continues = false;
                let hide = match self.expect {
                    Expect::Nothing | Expect::Equals => false,
                    // `PASSWORD = "x"` is a value wherever the server is set
                    // to read it so, and an odd way to name a column.
                    Expect::Literal => quote == b'"' && self.equals,
                    Expect::Anything | Expect::EveryArgument => true,
                };
                if hide {
                    self.hide(from, to);
                } else if quote == b'"' && self.inside.double_quotes_may_be_text {
                    self.look_inside(from, to);
                }
                if matches!(self.expect, Expect::EveryArgument | Expect::Equals) {
                    return;
                }
                self.expect = Expect::Nothing;
                if !hide && to - from <= 64 {
                    let name = self.text[from..to].to_ascii_uppercase();
                    self.called = secret_arguments(&name);
                    if is_login_procedure(&name) {
                        self.expect = Expect::EveryArgument;
                    } else if names_a_secret(&name) {
                        self.expect = Expect::Literal;
                        self.equals = false;
                    }
                }
            }
            Part::Word | Part::Number | Part::Variable => self.word(start, end),
            Part::Symbol => self.symbol(start),
        }
    }

    fn word(&mut self, start: usize, end: usize) {
        let word = &self.text[start..end];
        // `N'…'` and `_utf8'…'` are prefixes of the literal that follows.
        let touches = self.text[end..].starts_with(['\'', '"', '&']);
        if touches && (word.len() == 1 || word.starts_with('_')) {
            return;
        }
        let word = if word.len() <= 128 {
            word.to_ascii_uppercase()
        } else {
            String::new()
        };
        self.continues = false;
        self.asked_by_text = false;
        self.called = secret_arguments(&word);
        self.lead = match (self.lead, word.as_str()) {
            (_, "DECLARE") => Lead::Declare,
            (Lead::Start, "PRAGMA") => Lead::Pragma(0),
            (Lead::Start, "ATTACH") => Lead::Attach,
            (Lead::Start, "CONNECT" | "CONN") => Lead::Connect,
            (Lead::Start, _) => Lead::Other,
            (Lead::Pragma(n), _) => Lead::Pragma(n + 1),
            (Lead::Declare, w) if starts_a_statement(w) => {
                self.expect = Expect::Nothing;
                Lead::Other
            }
            (lead, _) => lead,
        };
        match self.expect {
            Expect::Equals => return,
            Expect::EveryArgument => {
                if !starts_a_statement(&word) {
                    if !word.starts_with('@') && !self.text[..start].ends_with('@') {
                        self.bare = Some(start);
                    }
                    return;
                }
                self.expect = Expect::Nothing;
            }
            Expect::Anything if !matches!(word.as_str(), "VALUES" | "PASSWORD") => {
                self.bare = Some(start);
                self.expect = Expect::Nothing;
                self.since_identified = None;
                return;
            }
            // `PASSWORD = 0x0200… HASHED`
            Expect::Literal if word.starts_with("0X") => {
                self.hide(start, end);
                self.expect = Expect::Nothing;
                return;
            }
            _ => {}
        }
        self.since_identified = match (word.as_str(), self.since_identified) {
            ("IDENTIFIED", _) => Some(0),
            (_, Some(n)) if n < 4 => Some(n + 1),
            _ => None,
        };
        let variable = word.starts_with('@') || self.text[..start].ends_with('@');
        let after_password = std::mem::replace(&mut self.last_was_password, word == "PASSWORD");
        self.equals = false;
        self.expect = match word.as_str() {
            "VALUES" | "PASSWORD" if self.expect == Expect::Anything => Expect::Anything,
            // `SET PASSWORD FOR 'bob'@'%' = 'x'`: the account first.
            "FOR" if after_password => Expect::Equals,
            "REPLACE" if self.hid_one => Expect::Anything,
            "BY" if self.since_identified.is_some() => Expect::Anything,
            // `IDENTIFIED WITH plugin AS 'hash'`
            "AS" if self.since_identified.is_some() => Expect::Literal,
            w if is_login_procedure(w) => Expect::EveryArgument,
            w if matches!(self.lead, Lead::Pragma(1 | 2)) && is_key_pragma(w) => {
                Expect::EveryArgument
            }
            "KEY" if self.lead == Lead::Attach => Expect::Literal,
            w if names_a_secret(w) || (variable && names_a_secret_variable(w)) => {
                if self.lead == Lead::Declare {
                    // `DECLARE @password nvarchar(50) = 'x'`: the type first.
                    Expect::Equals
                } else {
                    Expect::Literal
                }
            }
            _ => Expect::Nothing,
        };
    }

    fn symbol(&mut self, start: usize) {
        let ch = self.text.as_bytes()[start];
        let called = self.called.take();
        match ch {
            b'(' => {
                self.depth += 1;
                if let Some(secret) = called {
                    self.open_call(0, secret);
                }
            }
            b')' => {
                self.depth = self.depth.saturating_sub(1);
                while self.calls.last().is_some_and(|c| c.depth > self.depth) {
                    self.calls.pop();
                }
            }
            // `OPENROWSET('provider', 'server';'user';'password', …)`
            b',' | b';' => {
                let depth = self.depth;
                for call in self.calls.iter_mut().filter(|c| c.depth == depth) {
                    call.argument += 1;
                }
                if ch == b',' && self.lead == Lead::Declare && self.expect == Expect::Equals {
                    self.expect = Expect::Nothing;
                }
            }
            b'/' if self.lead == Lead::Connect => {
                self.bare = Some(start + 1);
                self.lead = Lead::Other;
            }
            _ => {}
        }
        // `'abc' || 'def'` goes on; anything else ends the value.
        self.continues &= matches!(ch, b'|' | b'+');
        // `U&'…'`
        if ch == b'&' && self.text[start + 1..].starts_with(['\'', '"']) {
            return;
        }
        if ch == b';' {
            self.expect = Expect::Nothing;
            self.since_identified = None;
            self.hid_one = false;
            if self.calls.is_empty() {
                self.lead = Lead::Start;
                self.depth = 0;
            }
        } else if self.expect == Expect::Equals {
            if ch == b'=' {
                self.expect = Expect::Literal;
                self.equals = true;
            }
        } else if ch == b'=' {
            self.equals = true;
        } else if matches!(ch, b'>' | b':' | b'(' | b'@')
            || self.expect == Expect::EveryArgument
            || (self.asked_by_text && matches!(ch, b',' | b'+' | b'|'))
        {
        } else if self.expect == Expect::Anything {
            self.bare = Some(start);
            self.expect = Expect::Nothing;
        } else {
            self.expect = Expect::Nothing;
        }
    }
}

/// Whether the variable `word`, with or without its `@`, is named like a
/// password by a name too short to mean one elsewhere.
fn names_a_secret_variable(word: &str) -> bool {
    matches!(word.trim_start_matches('@'), "PASS" | "PW")
}

/// Whether a secret can follow `word` in SQL.
fn may_mark_a_secret(word: &str) -> bool {
    let word = word.to_ascii_uppercase();
    names_a_secret(&word)
        || is_login_procedure(&word)
        || is_key_pragma(&word)
        || secret_arguments(&word).is_some()
        || word == "IDENTIFIED"
}

/// Whether `text` has a word that a secret can follow. Without one there is
/// nothing to find by reading it as SQL.
fn mentions_a_secret(text: &str) -> bool {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '@')))
        .any(|words| {
            words.split('@').enumerate().any(|(at, word)| {
                (1..=128).contains(&word.len())
                    && (may_mark_a_secret(word)
                        || (at > 0 && names_a_secret_variable(&word.to_ascii_uppercase())))
            })
        })
}

/// For text that cannot be read with certainty: hide what follows any word
/// that names a secret up to the next `;`, quotes or not. A quote that never
/// closes swaps what is inside and outside of every literal.
fn after_secret_words(text: &str, spans: &mut Spans) {
    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < bytes.len() {
        if !is_word(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && is_word(bytes[i]) {
            i += 1;
        }
        if i - start > 128 {
            continue;
        }
        let word = &text[start..i];
        let variable = text[..start].ends_with('@');
        let known = may_mark_a_secret(word)
            || (variable && names_a_secret_variable(&word.to_ascii_uppercase()));
        if !known {
            continue;
        }
        let end = text[i..].find(';').map_or(text.len(), |at| i + at);
        while i < end && (bytes[i].is_ascii_whitespace() || matches!(bytes[i], b'=' | b'(')) {
            i += 1;
        }
        if text[i..end].starts_with("$$") {
            i += 2;
        } else if text[i..end].starts_with(['\'', '"']) {
            i += 1;
        }
        spans.push((i, end, Kind::Value));
        i = end;
    }
}

/// Note the secrets inside one literal: `password=…` settings and
/// `user:pass@` of a connection string, `"password": "…"` of a document, and
/// passwords in SQL held as text. `text` starts at `offset`. Every search
/// goes on where the value it found ends, so the whole takes a few passes.
///
/// Where a value has no clear end, too much is hidden rather than too little.
fn connection_string_secrets(text: &str, offset: usize, spans: &mut Spans) {
    // The shortest text with a secret in it is longer than this.
    if text.len() < 5 {
        return;
    }
    let bytes = text.as_bytes();
    let mut hide = |start: usize, end: usize| {
        spans.push((offset + start, offset + end, Kind::Value));
    };
    let has_settings = text.contains(';');
    let mut from = 0;
    while let Some(at) = bytes[from..].iter().position(|b| matches!(b, b'=' | b':')) {
        let sign = from + at;
        from = sign + 1;
        // `password::text` is a cast.
        if bytes[sign] == b':' && bytes.get(from) == Some(&b':') {
            from += 1;
            continue;
        }
        if !setting_is_secret(&bytes[..sign]) {
            continue;
        }
        let start = skip(bytes, from, |b| {
            b.is_ascii_whitespace() || matches!(b, b'=' | b'>')
        });
        let (start, end) = if let Some(found) = quoted_value(text, start, bytes[sign] == b':') {
            found
        } else if bytes[sign] == b':' {
            let line = text[start..].find('\n');
            (start, line.map_or(text.len(), |n| start + n))
        } else if bytes.get(start) == Some(&b'{') {
            (start, braced_end(bytes, start))
        } else if has_settings {
            let next = text[start..].find(';');
            (start, next.map_or(text.len(), |n| start + n))
        } else {
            (start, next_setting(bytes, start))
        };
        hide(start, end);
        from = end.max(from);
    }

    let lower = text.to_ascii_lowercase();
    for key in ["password", "identified by"] {
        let mut from = 0;
        while let Some(at) = lower[from..].find(key) {
            from += at + key.len();
            let start = skip(bytes, from, |b| b.is_ascii_whitespace());
            let found = quoted_value(text, start, false).or_else(|| {
                (key == "identified by").then(|| {
                    let end = skip(bytes, start, |b| !b.is_ascii_whitespace() && b != b';');
                    (start, end)
                })
            });
            // `format('… PASSWORD %L', 'x')` inside a block of code.
            let found = found.or_else(|| {
                (bytes.get(start) == Some(&b'%')).then(|| {
                    let next = text[start..].find(';');
                    (start, next.map_or(text.len(), |n| start + n))
                })
            });
            if let Some((start, end)) = found {
                hide(start, end);
                from = end;
            }
        }
    }
    // These take their secrets by position, which text alone does not show.
    for name in ["openrowset", "sp_add", "sp_password", "sp_setapprole"] {
        if let Some(at) = lower.find(name) {
            hide(at + name.len(), text.len());
        }
    }
    // Kusto's `https://…;key`.
    if lower.starts_with("http")
        && let Some(at) = lower.find(';')
    {
        hide(at + 1, text.len());
    }
    let mut from = 0;
    while let Some(at) = lower[from..].find("://") {
        let start = from + at + 3;
        let end = lower[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?'))
            .map_or(lower.len(), |n| start + n);
        if let Some(host) = lower[start..end].rfind('@')
            && let Some(colon) = lower[start..start + host].find(':')
        {
            hide(start + colon + 1, start + host);
        }
        from = end;
    }
}

/// Whether `text` names a command-line tool that takes a password as `-P`,
/// also written against it (`-Psecret`). PowerShell's `Invoke-Sqlcmd` does
/// not, and its neighbours have options like `-Path`.
fn names_a_tool(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for tool in ["sqlcmd", "bcp", "osql", "isql"] {
        for (at, _) in lower.match_indices(tool) {
            let next = lower.as_bytes().get(at + tool.len());
            let whole = next.is_none_or(|b| !b.is_ascii_alphanumeric());
            if whole && !lower[..at].ends_with("invoke-") {
                return true;
            }
        }
    }
    false
}

/// Note the passwords a command line inside a literal gives by option:
/// `-P x`, `-Px` when `tool` is set, and `-Password x` or any other option
/// that names a secret. The one-letter option is a capital: sqlcmd's `-p`
/// prints statistics. `-P` means other things to other programs, and their
/// values are hidden too.
fn command_line_secrets(text: &str, offset: usize, tool: bool, spans: &mut Spans) {
    let bytes = text.as_bytes();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < bytes.len() {
        let dash = match bytes[i] {
            b'-' | b'/' => 1,
            // PowerShell takes the dashes of a word processor.
            0xE2 if matches!(bytes.get(i + 1..i + 3), Some([0x80, 0x93..=0x95])) => 3,
            _ => 0,
        };
        if dash == 0 || (i > 0 && is_word(bytes[i - 1])) {
            i += 1;
            continue;
        }
        let name = i + dash;
        let end = skip(bytes, name, |b| is_word(b) || b == b'-');
        let word = if end - name <= 64 {
            text[name..end].to_ascii_uppercase()
        } else {
            String::new()
        };
        let word = word.trim_start_matches('-');
        let whole_name = matches!(word, "PASSWORD" | "PASS" | "PWD");
        let attached = bytes
            .get(name + 1)
            .is_some_and(|b| is_word(*b) || *b == b'-');
        let letter = bytes.get(name) == Some(&b'P') && !whole_name && (tool || !attached);
        i = end;
        let mut hide = |value: Option<(usize, usize)>| {
            if let Some((from, to)) = value {
                spans.push((offset + from, offset + to, Kind::Value));
                i = i.max(to);
            }
        };
        if letter {
            hide(option_value(text, name + 1, false));
        }
        if whole_name || names_a_secret(word) {
            hide(option_value(text, end, true));
        }
    }
}

/// The value of a command-line option whose name ends at `at`. After a whole
/// name (`named`) a colon or equals sign may come first.
fn option_value(text: &str, at: usize, named: bool) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut start = at;
    // `'-P', 'x'`: arguments as a list.
    let quotes = skip(bytes, at, |b| matches!(b, b'\'' | b'"'));
    let comma = skip(bytes, quotes, |b| b.is_ascii_whitespace());
    if quotes > at && bytes.get(comma) == Some(&b',') {
        start = comma + 1;
    }
    start = skip_space(bytes, start);
    while named && matches!(bytes.get(start), Some(b':' | b'=')) {
        start = skip_space(bytes, start + 1);
    }
    let first = *bytes.get(start)?;
    // `-Password (ConvertTo-SecureString 'x' -AsPlainText)`
    if first == b'(' || (matches!(first, b'$' | b'@') && bytes.get(start + 1) == Some(&b'(')) {
        return Some((start, skip(bytes, start, |b| b != b'\n')));
    }
    let Some((from, to)) = quoted_value(text, start, false) else {
        return Some((start, argument_end(bytes, start)));
    };
    // `"my "secret` is one argument.
    let after = skip(bytes, to, |b| matches!(b, b'\'' | b'"' | b'\\'));
    let ends = bytes.get(after).is_none_or(|b| {
        b.is_ascii_whitespace() || matches!(b, b',' | b';' | b')' | b'|' | b'&' | b']' | b'}')
    });
    if ends {
        return Some((from, to));
    }
    Some((from, argument_end(bytes, after)))
}

/// The first position from `at` on that is no space and no mark that carries
/// a command on to the next line.
fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while let Some(b) = bytes.get(at) {
        let carries_on = matches!(b, b'^' | b'`' | b'\\');
        let line_ends = matches!(bytes.get(at + 1), Some(b'\r' | b'\n'));
        if !(b.is_ascii_whitespace() || (carries_on && line_ends)) {
            break;
        }
        at += 1;
    }
    at
}

/// Note what PowerShell's `ConvertTo-SecureString` is given:
/// `ConvertTo-SecureString 'x' -AsPlainText`, `… -AsPlainText -String x`.
fn secure_string_secrets(text: &str, offset: usize, spans: &mut Spans) {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let mut from = 0;
    while let Some(at) = lower[from..].find(SECURE_STRING) {
        from += at + SECURE_STRING.len();
        // Options come first or last; what is none is the value.
        let mut start = skip_space(bytes, from);
        while bytes.get(start) == Some(&b'-') {
            let end = skip(bytes, start + 1, |b| b.is_ascii_alphanumeric());
            let colon = usize::from(bytes.get(end) == Some(&b':'));
            start = skip_space(bytes, end + colon);
        }
        // No value is left before the end of the text, for later matches either.
        let Some((start, end)) = option_value(text, start, false) else {
            break;
        };
        spans.push((offset + start, offset + end, Kind::Value));
        from = from.max(end);
    }
}

/// Note the passwords of `net use Z: \\srv\share x /user:bob` and
/// `net user bob x /add`: what is no option, drive or share, and after the
/// name of a user. `net use` is ordinary English too, and counts only with a
/// share or a user; `.NET user` is something else.
fn net_secrets(text: &str, offset: usize, spans: &mut Spans) {
    let bytes = text.as_bytes();
    let lower = text.to_ascii_lowercase();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut done = 0;
    for (at, name) in lower.match_indices("net") {
        if at < done || (at > 0 && (is_word(bytes[at - 1]) || bytes[at - 1] == b'.')) {
            continue;
        }
        let mut end = at + name.len();
        end += usize::from(bytes.get(end) == Some(&b'1'));
        if lower[end..].starts_with(".exe") {
            end += ".exe".len();
        }
        let verb = skip(bytes, end, |b| matches!(b, b' ' | b'\t'));
        let mut i = skip(bytes, verb, is_word);
        let user = match &lower[verb..i] {
            "use" if verb > end => false,
            "user" if verb > end => true,
            _ => continue,
        };
        // A user's name comes first, and is no secret.
        let mut names = usize::from(user);
        let mut sure = user;
        let mut found = Vec::new();
        loop {
            i = skip(bytes, i, |b| matches!(b, b' ' | b'\t'));
            if matches!(
                bytes.get(i),
                None | Some(b'\r' | b'\n' | b'&' | b'|' | b';')
            ) {
                break;
            }
            let (from, mut to) = quoted_value(text, i, false).unwrap_or((i, i));
            let quotes = skip(bytes, to, |b| to > i && matches!(b, b'\'' | b'"'));
            i = skip(bytes, quotes, |b| !b.is_ascii_whitespace());
            if i > quotes || to < from {
                to = i;
            }
            let argument = &lower[from..to];
            let share = argument.starts_with(r"\\");
            sure |= share || argument.starts_with("/user");
            let drive = argument == "*" || (argument.len() == 2 && argument.ends_with(':'));
            if share || argument.starts_with('/') || (!user && drive) {
                continue;
            }
            if names > 0 {
                names -= 1;
            } else {
                found.push((offset + from, offset + to, Kind::Value));
            }
        }
        done = i;
        if sure {
            spans.append(&mut found);
        }
    }
}

/// Where a bare argument ends: at a space that nothing escapes.
fn argument_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len()
        && !(bytes[i].is_ascii_whitespace()
            && (i == start || !matches!(bytes[i - 1], b'\\' | b'^' | b'`')))
    {
        i += 1;
    }
    i
}

/// The first position from `at` on whose byte `keep` is false for.
fn skip(bytes: &[u8], at: usize, keep: impl Fn(u8) -> bool) -> usize {
    bytes[at..]
        .iter()
        .position(|b| !keep(*b))
        .map_or(bytes.len(), |n| at + n)
}

/// The word `text` ends with, upper-cased, past the space and quotes after
/// it. Only the last 64 bytes of a longer one.
fn last_word(text: &[u8]) -> String {
    let end = text
        .iter()
        .rposition(|b| !(b.is_ascii_whitespace() || matches!(b, b'\'' | b'"' | b'\\' | b']')))
        .map_or(0, |n| n + 1);
    let word = &text[end.saturating_sub(64)..end];
    let start = word
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')))
        .map_or(0, |n| n + 1);
    String::from_utf8_lossy(&word[start..]).to_ascii_uppercase()
}

/// Whether the setting whose name `before` ends with holds a secret.
fn setting_is_secret(before: &[u8]) -> bool {
    let name = last_word(before);
    // `sig` is the signature of an Azure storage link.
    names_a_secret(&name) || matches!(name.as_str(), "PASS" | "SIG")
}

/// The inside of the quotes that open at `at`, if any do. Inside SQL text
/// they come doubled (`''x''`), and in a document with a backslash.
fn quoted_value(text: &str, at: usize, backslash: bool) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut at = at;
    if matches!(bytes.get(at), Some(b'n' | b'N' | b'e' | b'E'))
        && matches!(bytes.get(at + 1), Some(b'\'' | b'"'))
    {
        at += 1;
    }
    let slashes = skip(bytes, at, |b| b == b'\\');
    let quote = *bytes.get(slashes)?;
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    let start = skip(bytes, slashes, |b| b == quote);
    if slashes > at {
        let end = text[start..].find(&text[at..start]);
        return Some((start, end.map_or(text.len(), |n| start + n)));
    }
    let level = start - at;
    let mut i = start;
    while i < bytes.len() {
        if backslash && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] != quote {
            i += 1;
            continue;
        }
        // Twice as many are one quote that belongs to the value.
        let after = skip(bytes, i, |b| b == quote);
        let over = (after - i) % (2 * level);
        if over > 0 {
            return Some((start, after - over));
        }
        i = after;
    }
    Some((start, text.len()))
}

/// Where the `{…}` value that opens at `start` ends; `}}` is a brace in it.
fn braced_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'}' {
            if bytes.get(i + 1) != Some(&b'}') {
                return i + 1;
            }
            i += 1;
        }
        i += 1;
    }
    bytes.len()
}

/// Where a bare value ends in text without `;`: before the next `name=`
/// (`password=a b user=c`, `?password=a&b=c`).
fn next_setting(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() || matches!(bytes[i], b'&' | b',') {
            let name = skip(bytes, i + 1, |b| b.is_ascii_alphanumeric() || b == b'_');
            if name > i + 1 {
                let sign = skip(bytes, name, |b| b.is_ascii_whitespace());
                if bytes.get(sign) == Some(&b'=') {
                    return i;
                }
                i = name;
                continue;
            }
        }
        i += 1;
    }
    bytes.len()
}

/// Whether a literal ends with a word that names a secret, so that the next
/// one is it: `('password', 'x')`, `'… PASSWORD=''' + 'x'`.
fn asks_for_a_secret(text: &str) -> bool {
    let bytes = text.as_bytes();
    let end = bytes
        .iter()
        .rposition(|b| !(b.is_ascii_whitespace() || matches!(b, b'\'' | b'"' | b'=' | b':')))
        .map_or(0, |n| n + 1);
    let option = bytes[..end]
        .strip_suffix(b"-P")
        .or_else(|| bytes[..end].strip_suffix(b"/P"));
    let word = last_word(&bytes[..end]);
    names_a_secret(&word)
        || word.eq_ignore_ascii_case(SECURE_STRING)
        // `'sqlcmd -P ' + 'x'`
        || option.is_some_and(|before| {
            before
                .last()
                .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        })
}

/// Whether a literal is a pattern that a secret is put into:
/// `format('ALTER ROLE a PASSWORD %L', 'x')`.
fn is_a_pattern_for_a_secret(text: &str) -> bool {
    text.contains('%') && {
        let lower = text.to_ascii_lowercase();
        ["password", "passwd", "pwd", "secret", "identified by"]
            .iter()
            .any(|word| lower.contains(word))
    }
}

/// Which arguments of a call are secrets, for functions and table engines
/// that take them by position. Some take more in another form, so what comes
/// after counts too.
fn secret_arguments(name: &str) -> Option<std::ops::Range<usize>> {
    let from = match name {
        "OPENROWSET" => return Some(3..4),
        "HEADERS" | "CRYPT" | "PWDCOMPARE" => 0,
        "GCS" | "OSS" | "COSN" | "REDIS" => 2,
        "EXTERNALDISTRIBUTED" | "MONGODB" | "MYSQL" | "POSTGRESQL" | "REMOTE" | "REMOTESECURE" => 3,
        _ if name.contains("ENCRYPT") || name.contains("DECRYPT") || name.starts_with("AES_") => 0,
        _ if ["S3", "ICEBERG", "DELTALAKE", "HUDI"]
            .iter()
            .any(|p| name.starts_with(p)) =>
        {
            2
        }
        _ if name.starts_with("AZUREBLOB") || name.starts_with("MATERIALIZED") => 3,
        _ => return None,
    };
    Some(from..usize::MAX)
}

/// One line of a Redis script with its credentials hidden. The commands are
/// read with the parser that runs them, so `"AUTH"`, `A\x55TH` in quotes and
/// the JSON form are the command they are to the server.
fn mask_redis_line(line: &str) -> String {
    use sqlly_lang::redis::{is_comment_or_blank, parse_script, tokenize_line_spans};
    if is_comment_or_blank(line) {
        return line.to_string();
    }
    let trimmed = line.trim();
    let newline = if line.ends_with('\n') { "\n" } else { "" };
    // A line that cannot be read stops the whole script before it runs.
    let Ok(commands) = parse_script(line) else {
        return format!("{MASKED}{newline}");
    };
    let Some(command) = commands.first() else {
        return line.to_string();
    };
    let hide = redis_secrets(&command.args);
    if !hide.contains(&true) {
        return line.to_string();
    }
    if trimmed.starts_with(['[', '{']) {
        let shown: Vec<String> = command
            .args
            .iter()
            .zip(&hide)
            .map(|(arg, hide)| {
                if *hide {
                    MASKED.to_string()
                } else {
                    String::from_utf8_lossy(arg).into_owned()
                }
            })
            .collect();
        return format!("{}{newline}", serde_json::json!(shown));
    }
    let Ok((_, spans)) = tokenize_line_spans(trimmed, 1) else {
        return format!("{MASKED}{newline}");
    };
    let mut out = String::with_capacity(line.len());
    let mut done = 0;
    for ((start, end), hide) in spans.into_iter().zip(hide) {
        if hide {
            out.push_str(&trimmed[done..start]);
            out.push_str(MASKED);
            done = end;
        }
    }
    out.push_str(&trimmed[done..]);
    out.push_str(newline);
    out
}

/// Which arguments of a Redis command are credentials.
fn redis_secrets(args: &[Vec<u8>]) -> Vec<bool> {
    let upper: Vec<String> = args
        .iter()
        .map(|a| String::from_utf8_lossy(&a[..a.len().min(64)]).to_ascii_uppercase())
        .collect();
    let mut hide = vec![false; args.len()];
    // `SQLLY.ON <target> <command …>` wraps another command, more than once
    // if someone writes it so.
    let mut first = 0;
    while upper.get(first).map(String::as_str) == Some(sqlly_lang::redis::ON_NODE_COMMAND) {
        first += 2;
    }
    let Some(command) = upper.get(first) else {
        return hide;
    };
    let is = |at: usize, word: &str| upper.get(first + at).is_some_and(|w| w == word);
    match command.as_str() {
        "AUTH" => hide[first + 1..].fill(true),
        "ACL" if is(1, "SETUSER") => {
            for (at, arg) in args.iter().enumerate().skip(first + 3) {
                // A selector `(~k >secret)` can come as one argument.
                let selector = arg.first() == Some(&b'(');
                hide[at] = matches!(arg.first(), Some(b'>' | b'<' | b'#' | b'!'))
                    || (selector && arg.iter().any(|b| matches!(b, b'>' | b'<' | b'#' | b'!')));
            }
        }
        "CONFIG" | "SENTINEL" if is(1, "SET") || is(2, "SET") => {
            for at in first + 2..args.len().saturating_sub(1) {
                if upper[at].contains("PASS") || upper[at] == "MASTERAUTH" {
                    hide[at + 1] = true;
                }
            }
        }
        "HELLO" | "MIGRATE" => {
            for at in first + 1..args.len() {
                let count = match (upper[at].as_str(), command.as_str()) {
                    ("AUTH", "HELLO") | ("AUTH2", _) => 2,
                    ("AUTH", _) => 1,
                    _ => continue,
                };
                let end = (at + 1 + count).min(args.len());
                hide[at + 1..end].fill(true);
            }
        }
        // A script that signs in holds the password as its own literal.
        "EVAL" | "EVAL_RO" | "FUNCTION" | "SCRIPT" => {
            for (at, arg) in args.iter().enumerate().skip(first + 1) {
                hide[at] = arg.windows(4).any(|w| w.eq_ignore_ascii_case(b"auth"));
            }
        }
        _ => {}
    }
    // Two commands on one line: the server takes the second for arguments.
    for at in first + 1..args.len() {
        if upper[at] == "AUTH" && upper[at - 1].ends_with(';') {
            hide[at + 1..].fill(true);
        }
    }
    hide
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outline_of_a_statement_holds_no_value() {
        use DatabaseType::{Kusto, MySql, Postgres, Redis, SqlServer};
        let outline = |sql: &str, engine| statement_outline(sql, Some(engine));
        for (sql, engine) in [
            ("SELECT a FROM t WHERE x = 'ann' AND n = 4711", Postgres),
            (
                "SELECT a FROM t WHERE x = $$ann$$ AND n > 4711.5e3",
                Postgres,
            ),
            (
                "SELECT a FROM t WHERE x = E'it\\'s ann' AND n=-4711",
                Postgres,
            ),
            (
                "SELECT a FROM t WHERE x = \"ann\" AND n IN (4711,0x4711)",
                MySql,
            ),
            ("SELECT a FROM t WHERE x = 'it\\' ann' AND n = 4711", MySql),
            ("SELECT a FROM t WHERE \"ann\" = N'ann' -- 4711", SqlServer),
            ("t | where x == \"ann\" and n == 4711", Kusto),
        ] {
            let out = outline(sql, engine).unwrap();
            assert!(!out.contains("ann") && !out.contains("4711"), "{out}");
            assert!(
                out.contains("where") || out.contains("FROM t WHERE"),
                "{out}"
            );
        }
        assert_eq!(
            outline("SELECT col1, t2.c FROM t2", Postgres).unwrap(),
            "SELECT col1, t2.c FROM t2"
        );
        assert_eq!(outline("SET user:4711 ann", Redis).unwrap(), "SET");
        assert_eq!(outline("SELECT a FROM t WHERE x = 'an", Postgres), None);
        assert_eq!(statement_outline("SELECT 4711", None), None);
    }

    fn masked(sql: &str) -> String {
        mask_statement_secrets(sql, DatabaseType::Postgres)
    }

    #[test]
    fn statement_secrets_are_masked_and_the_rest_is_kept() {
        for (sql, expected) in [
            (
                "CREATE LOGIN app WITH PASSWORD = N'hunter2', CHECK_POLICY = ON",
                "CREATE LOGIN app WITH PASSWORD = N'***', CHECK_POLICY = ON",
            ),
            (
                "ALTER ROLE app ENCRYPTED PASSWORD 'it''s' VALID UNTIL '2030-01-01'",
                "ALTER ROLE app ENCRYPTED PASSWORD '***' VALID UNTIL '2030-01-01'",
            ),
            (
                "ALTER USER a IDENTIFIED BY \"Pa ss\" REPLACE x",
                "ALTER USER a IDENTIFIED BY \"***\" REPLACE ***",
            ),
            (
                "ALTER USER a IDENTIFIED BY new REPLACE old; SELECT REPLACE('a', 'b', 'c')",
                "ALTER USER a IDENTIFIED BY *** REPLACE ***; SELECT REPLACE('a', 'b', 'c')",
            ),
            (
                "SET PASSWORD FOR 'bob'@'%' = 'hunter2' REPLACE 'old'",
                "SET PASSWORD FOR 'bob'@'%' = '***' REPLACE '***'",
            ),
            (
                "SET PASSWORD FOR bob@localhost = PASSWORD('hunter2')",
                "SET PASSWORD FOR bob@localhost = PASSWORD('***')",
            ),
            (
                "CREATE USER a IDENTIFIED BY tiger QUOTA 1 ON users",
                "CREATE USER a IDENTIFIED BY *** QUOTA 1 ON users",
            ),
            (
                "CREATE SECRET s (TYPE s3, KEY_ID 'AK', SECRET 'zz')",
                "CREATE SECRET s (TYPE s3, KEY_ID 'AK', SECRET '***')",
            ),
            (
                "EXEC sp_addlogin 'bob', 'pw'; SELECT 'kept'",
                "EXEC sp_addlogin '***', '***'; SELECT 'kept'",
            ),
            (
                "ALTER ROLE a PASSWORD $x$pw$x$; SELECT $$ok$$",
                "ALTER ROLE a PASSWORD $x$***$x$; SELECT $$ok$$",
            ),
            (
                "SELECT * FROM dblink('host=db password=pw user=a', 'SELECT 1')",
                "SELECT * FROM dblink('host=db password=*** user=a', 'SELECT 1')",
            ),
            (
                "SELECT mysql('mysql://root:pw@db/x')",
                "SELECT mysql('mysql://root:***@db/x')",
            ),
        ] {
            assert_eq!(masked(sql), expected);
        }
    }

    #[test]
    fn a_double_quoted_password_is_text_in_mysql_only() {
        let sql = r#"SET PASSWORD = "hunter2""#;
        assert_eq!(
            mask_statement_secrets(sql, DatabaseType::MySql),
            r#"SET PASSWORD = "***""#
        );
        assert_eq!(
            masked(r#"SELECT password "p" FROM t"#),
            r#"SELECT password "p" FROM t"#
        );
    }

    #[test]
    fn a_backslash_escapes_a_quote_only_where_the_engine_says_so() {
        assert_eq!(
            mask_statement_secrets(
                r"CREATE USER a IDENTIFIED WITH caching_sha2_password BY 'x\'y' ACCOUNT LOCK",
                DatabaseType::MySql
            ),
            "CREATE USER a IDENTIFIED WITH caching_sha2_password BY '***' ACCOUNT LOCK"
        );
        assert_eq!(
            masked(r"SELECT 'C:\'; ALTER ROLE a PASSWORD 'pw'"),
            r"SELECT 'C:\'; ALTER ROLE a PASSWORD '***'"
        );
        assert_eq!(
            masked(r"SELECT E'it\'s'; ALTER ROLE a PASSWORD E'p\'w'"),
            r"SELECT E'it\'s'; ALTER ROLE a PASSWORD E'***'"
        );
    }

    #[test]
    fn ordinary_statements_are_untouched() {
        for sql in [
            "SELECT id, password_changed_at FROM users WHERE name = 'ana' -- it's fine",
            "SELECT password FROM t WHERE id = 5 /* 'x' */",
            "UPDATE t SET note = 'by hand' WHERE a = $1 AND b = '日本'",
            "GRANT SELECT ON t TO app",
            "",
        ] {
            assert_eq!(masked(sql), sql);
        }
    }

    #[test]
    fn unterminated_text_never_panics_or_leaks() {
        assert_eq!(
            masked("ALTER ROLE a PASSWORD 'pw"),
            "ALTER ROLE a PASSWORD '***"
        );
        assert_eq!(
            masked("ALTER ROLE a PASSWORD $$pw"),
            "ALTER ROLE a PASSWORD $$***"
        );
        assert_eq!(masked("/* open"), "/* open");
        assert_eq!(masked("é'"), "é'");
    }

    #[test]
    fn redis_credentials_are_masked() {
        let m = |text| mask_statement_secrets(text, DatabaseType::Redis);
        assert_eq!(
            m("GET a\nAUTH ana pw\nSET k v"),
            "GET a\nAUTH *** ***\nSET k v"
        );
        assert_eq!(
            m("ACL SETUSER ana on >pw ~* +@read"),
            "ACL SETUSER ana on *** ~* +@read"
        );
        assert_eq!(
            m("CONFIG SET requirepass \"a b c\" maxmemory 1"),
            "CONFIG SET requirepass *** maxmemory 1"
        );
        assert_eq!(
            m("HELLO 3 AUTH u p SETNAME x"),
            "HELLO 3 AUTH *** *** SETNAME x"
        );
    }

    #[test]
    fn dax_values_are_hidden_and_table_names_stay() {
        let dax = Some(DatabaseType::AnalysisServices);
        let query =
            "EVALUATE FILTER('Sales Orders', 'Sales Orders'[Mail] = \"ann \"\"x\"\" b\") // Ann";
        assert_eq!(
            redact_query(query, dax),
            "EVALUATE FILTER('Sales Orders', 'Sales Orders'[Mail] = \"<redacted>\") //<redacted comment>"
        );
        // MDX and $SYSTEM queries hold values in single quotes.
        let dmv = "SELECT * FROM $SYSTEM.TMSCHEMA_TABLES WHERE [Name] = 'Ann'";
        assert!(!redact_query(dmv, dax).contains("Ann"));
        // Without the database: the values are hidden all the same.
        for query in [query, "-- x\nDEFINE VAR a = \"ann\" EVALUATE {a}"] {
            let out = redact_sql(query);
            assert!(!out.to_lowercase().contains("ann"), "{out}");
        }
    }

    #[test]
    fn dax_in_a_chat_message_is_hidden_past_an_apostrophe() {
        let dax = Some(DatabaseType::AnalysisServices);
        for text in [
            "What's in \"Secret\"?",
            "it's \"Secret\", isn't it",
            "Run EVALUATE FILTER('T', [a] = \"Secret\")",
            "an open \"Secret",
        ] {
            let out = redact_query(text, dax);
            assert!(!out.contains("Secret"), "{out}");
        }
        assert_eq!(
            redact_query("What's in 'Sales'?", dax),
            "What's in 'Sales'?"
        );
    }

    #[test]
    fn kql_values_in_either_quote_are_hidden() {
        let query =
            "Logins | where User == \"ann\" or Mail in ('ann@x', @\"c:\\ann\", h\"ann\") // ann";
        for out in [
            redact_query(query, Some(DatabaseType::Kusto)),
            redact_sql(query),
        ] {
            assert!(!out.contains("ann"), "{out}");
            assert!(out.starts_with("Logins | where User == "), "{out}");
        }
    }

    #[test]
    fn kql_names_stay_and_ingested_rows_go() {
        let kusto = Some(DatabaseType::Kusto);
        assert_eq!(
            redact_query(
                "T | where [\"First Name\"] == 'x' and k in (dynamic([\"ann\"])) | project [\"B\"]",
                kusto
            ),
            "T | where [\"First Name\"] == \"<redacted>\" and k in (dynamic([\"<redacted>\"])) | project [\"B\"]"
        );
        assert_eq!(
            redact_query(".ingest inline into table T <|\nann,4711\n\"bob\",3", kusto),
            ".ingest inline into table T <| <redacted>"
        );
        let copy = redact_query(".set-or-append T <| S | where a == 'ann'", kusto);
        assert_eq!(copy, ".set-or-append T <| S | where a == \"<redacted>\"");
        for open in [
            "T | where a == \"ann",
            "print ```ann\nann```",
            "print h'ann'",
        ] {
            assert!(!redact_query(open, kusto).contains("ann"), "{open}");
        }
    }

    #[test]
    fn a_double_quoted_text_is_a_name_or_a_value_by_database() {
        use DatabaseType::{BigQuery, Databricks, MySql, Postgres, SqlServer};
        let sql = "SELECT \"First Name\" FROM t WHERE a = 'x'";
        for engine in [Postgres, SqlServer] {
            assert_eq!(
                redact_query(sql, Some(engine)),
                "SELECT \"First Name\" FROM t WHERE a = '<redacted>'"
            );
        }
        let hidden = "SELECT \"<redacted>\" FROM t WHERE a = '<redacted>'";
        for engine in [MySql, BigQuery, Databricks] {
            assert_eq!(redact_query(sql, Some(engine)), hidden);
        }
        // Not known: rather too much than too little.
        assert_eq!(redact_sql(sql), hidden);
        assert_eq!(redact_query(sql, None), hidden);
        assert_eq!(
            redact_sql("DEFINE who = 'ann'"),
            "DEFINE who = '<redacted>'"
        );
    }

    #[test]
    fn a_backslash_before_a_quote_is_read_by_database() {
        use DatabaseType::{MySql, Postgres};
        let sql = r"SELECT 'a\' , 'ann', b";
        assert_eq!(
            redact_query(sql, Some(Postgres)),
            "SELECT '<redacted>' , '<redacted>', b"
        );
        for out in [redact_query(sql, Some(MySql)), redact_sql(sql)] {
            assert!(!out.contains(", b"), "{out}");
        }
        let escaped = r"SELECT 'a\'ann', b";
        assert_eq!(redact_query(escaped, Some(MySql)), "SELECT '<redacted>', b");
        assert!(!redact_sql(escaped).contains("ann"));
    }

    #[test]
    fn a_text_divided_at_any_place_keeps_no_part_of_a_value() {
        use DatabaseType::{AnalysisServices, Kusto, MySql, Postgres};
        for (text, engine) in [
            (
                "SELECT a FROM t WHERE x = 'ännü' AND y = 'nnn' -- nn\nORDER BY a",
                Some(Postgres),
            ),
            (
                "SELECT a FROM t WHERE x = \"nnn\" /* nn */ AND y = 'it''s nn'",
                Some(MySql),
            ),
            (
                "EVALUATE FILTER('Sales', 'Sales'[a] = \"nnn\") // nn",
                Some(AnalysisServices),
            ),
            ("T | where a == \"nnn\" and b == 'nn' // nn", Some(Kusto)),
            ("SELECT \"nn\" FROM t WHERE x = 'nn'", None),
        ] {
            for at in (0..=text.len()).filter(|at| text.is_char_boundary(*at)) {
                let (before, after) = redact_query_split(text, at, engine);
                assert!(
                    !before.contains("nn") && !after.contains("nn"),
                    "at {at}: {before} | {after}"
                );
            }
        }
        // Between two words both parts stay whole.
        assert_eq!(
            redact_query_split("SELECT a FROM t", 9, Some(Postgres)),
            ("SELECT a ".to_string(), "FROM t".to_string())
        );
    }

    #[test]
    fn redact_sql_masks_password_literals_and_preserves_structure() {
        let input = "CREATE LOGIN x WITH PASSWORD = 'hunter2'";
        let redacted = redact_sql(input);
        assert!(!redacted.contains("hunter2"));
        assert!(redacted.contains(REDACTED_STRING_LITERAL));
        assert!(redacted.contains("CREATE LOGIN x WITH PASSWORD"));
    }

    /// Runs `work` on 64 KB and on sixteen times that; linear work takes about
    /// sixteen times as long, quadratic work 256. Past about 1 MB the memory
    /// for the text costs up to three times more per byte, which the limit
    /// allows for. The fastest of three runs of each keeps a busy machine out
    /// of it, and small times are not judged.
    fn assert_linear(what: &str, work: impl Fn(usize)) {
        let best = |bytes: usize| {
            (0..3)
                .map(|_| {
                    let started = std::time::Instant::now();
                    work(bytes);
                    started.elapsed()
                })
                .min()
                .unwrap()
        };
        let small = best(64 * 1024);
        let large = best(1024 * 1024);
        assert!(
            large < std::time::Duration::from_millis(50) || large < small * 100,
            "{what}: 64 KB took {small:?}, 1 MB took {large:?}"
        );
    }

    #[test]
    fn masking_takes_time_in_proportion_to_the_text() {
        for (engine, piece) in [
            (DatabaseType::Postgres, "password="),
            (DatabaseType::Postgres, "://"),
            (DatabaseType::Postgres, "pwd "),
            (DatabaseType::SqlServer, "-P "),
            (DatabaseType::SqlServer, "-P''"),
            (DatabaseType::SqlServer, "sqlcmd -Px "),
            (DatabaseType::SqlServer, "-Password "),
            (DatabaseType::SqlServer, "DECLARE @password int = ''x'' "),
            (DatabaseType::SqlServer, "encryptbypassphrase("),
            (DatabaseType::SqlServer, "net use x "),
            (DatabaseType::SqlServer, "net user "),
            (DatabaseType::SqlServer, "ConvertTo-SecureString -a "),
            (DatabaseType::SqlServer, "ConvertTo-SecureString-"),
            (DatabaseType::SqlServer, "ConvertTo-SecureString -"),
            (
                DatabaseType::SqlServer,
                "EXEC(''DECLARE @pwd int = ''''x'''''') ",
            ),
            (DatabaseType::MySql, r"password \'x\' /*!50003 "),
            (DatabaseType::Lance, "password ''x'' "),
            (DatabaseType::Redis, "AUTH "),
        ] {
            assert_linear(piece, |bytes| {
                let text = format!("SELECT '{}'", piece.repeat(bytes / piece.len()));
                assert!(!mask_statement_secrets(&text, engine).is_empty());
            });
        }
        for (engine, piece) in [
            (DatabaseType::Postgres, "$a$ "),
            (DatabaseType::Postgres, "$b "),
            (DatabaseType::SqlServer, "[ "),
            (DatabaseType::SqlServer, "'',"),
            (DatabaseType::SqlServer, "'pwd',"),
            (DatabaseType::SqlServer, "/* "),
            (DatabaseType::MySql, r"'\"),
        ] {
            assert_linear(piece, |bytes| {
                let text = piece.repeat(bytes / piece.len());
                assert!(!mask_statement_secrets(&text, engine).is_empty());
            });
        }
    }

    #[test]
    fn a_quote_in_a_name_or_comment_does_not_hide_the_password_after_it() {
        for (engine, sql) in [
            (
                DatabaseType::SqlServer,
                "ALTER LOGIN [O'Brien] WITH PASSWORD='hunter2'",
            ),
            (
                DatabaseType::MySql,
                "# don't\nALTER USER a IDENTIFIED BY 'hunter2'",
            ),
        ] {
            let masked = mask_statement_secrets(sql, engine);
            assert_eq!(masked, sql.replace("hunter2", "***"));
        }
    }

    #[test]
    fn every_mysql_kind_reads_double_quotes_as_text() {
        for engine in DatabaseType::ALL {
            if engine.connection_kind() == sqlly_lang::sqlmodel::ConnectionKind::MySqlWire {
                assert_eq!(
                    mask_statement_secrets(r#"SET PASSWORD = "hunter2""#, engine),
                    r#"SET PASSWORD = "***""#,
                    "{engine:?}"
                );
            }
        }
    }

    #[test]
    fn document_requests_lose_their_passwords_and_are_never_an_outline() {
        let db = DatabaseType::MongoDb;
        for (text, masked) in [
            (
                "db.createUser({user: \"a\", pwd: \"hun}ter\\\"2\", roles: []})",
                "db.createUser({user: \"a\", pwd: ***, roles: []})",
            ),
            ("{\"apiKey\" : 'hunter2'}", "{\"apiKey\" : ***}"),
            ("db.users.find({tokens: 1})", "db.users.find({tokens: 1})"),
            ("db.auth('ana', 'hunter)2')", "db.auth(***)"),
            (
                "db.x.find({a: {password: \"é",
                "db.x.find({a: {password: ***",
            ),
        ] {
            assert_eq!(mask_statement_secrets(text, db), masked);
        }
        assert_eq!(strip_statement_values("db.a.find({ssn: 1})", db), None);
        assert_eq!(statement_outline("db.a.find({ssn: 1})", Some(db)), None);
    }

    #[test]
    fn redis_credentials_are_masked_however_the_command_is_written() {
        for text in [
            r#"["AUTH","ana","hunter2"]"#,
            r#""AUTH" ana hunter2"#,
            r#"{"command":"AUTH","args":["ana","hunter2"]}"#,
            r#""A\x55TH" hunter2"#,
            "SQLLY.ON all CONFIG SET requirepass hunter2",
            "SENTINEL SET main auth-pass hunter2",
            "AUTH \"hunter2",
        ] {
            let masked = mask_statement_secrets(text, DatabaseType::Redis);
            assert!(!masked.contains("hunter2"), "{text} -> {masked}");
        }
    }

    #[test]
    fn unusual_ways_to_write_a_password_are_masked_too() {
        use DatabaseType::*;
        for (engine, sql) in [
            (Postgres, "ALTER ROLE a PASSWORD 'hunter2'\n'hunter2'"),
            (Postgres, "ALTER ROLE a PASSWORD U&'hunter2'"),
            (Postgres, "ALTER ROLE a PASSWORD'hunter2'"),
            (Postgres, "UPDATE t SET \"password\" = 'hunter2'"),
            (
                Postgres,
                "DO $$ BEGIN EXECUTE 'ALTER ROLE a PASSWORD ''hunter2'''; END $$",
            ),
            (SqlServer, "EXEC sp_addlogin bob, hunter2"),
            (SqlServer, "EXEC [sp_addlogin] 'bob', 'hunter2'"),
            (
                SqlServer,
                "EXEC sp_password @old = NULL, @new = \"hunter2\"",
            ),
            (SqlServer, "ALTER LOGIN a WITH PASSWORD = \"hunter2\""),
            (
                SqlServer,
                "ALTER LOGIN a WITH PASSWORD = 0x0200hunter2 HASHED",
            ),
            (
                SqlServer,
                "EXEC('ALTER LOGIN a WITH PASSWORD = ''hunter2''')",
            ),
            (MySql, "CREATE USER a IDENTIFIED WITH x AS 'hunter2'"),
            (MySql, "CREATE USER a /*!50003 IDENTIFIED BY 'hunter2' */"),
            (MySql, "CREATE USER a IDENTIFIED BY _utf8mb4'hunter2'"),
            (Oracle, "ALTER USER a IDENTIFIED BY p@ss!hunter2"),
            (Oracle, "ALTER USER a IDENTIFIED BY 1hunter2"),
            (Kusto, "externaldata(x:string) [h@'https://x/;hunter2']"),
            // A quote that never closes turns every literal inside out.
            (MySql, "SELECT 'it; ALTER USER a IDENTIFIED BY 'hunter2'"),
        ] {
            let masked = mask_statement_secrets(sql, engine);
            assert!(!masked.contains("hunter2"), "{sql} -> {masked}");
        }
        // Hiding stops where the next statement starts.
        assert_eq!(
            mask_statement_secrets("EXEC sp_password a, b DROP TABLE t", SqlServer),
            "EXEC sp_password ***, *** DROP TABLE t"
        );
        assert_eq!(
            mask_statement_secrets("DROP TABLE t; SELECT 'password", MySql),
            "DROP TABLE t; SELECT 'password"
        );
    }

    /// Every punctuation character repeated, and every pair of them, on every
    /// grammar. A shape is tried small first and judged by how it grows only
    /// when that is slow, so a busy machine cannot fail it.
    #[test]
    fn no_run_of_punctuation_takes_quadratic_time() {
        const MARKS: &str = "!\"#$%&'()*+,-./:;<=>?@[\\]^_`{|}~ \na1x";
        let mut pieces: Vec<String> = MARKS.chars().map(String::from).collect();
        for a in MARKS.chars() {
            pieces.extend(MARKS.chars().filter(|b| *b > a).map(|b| format!("{a}{b}")));
        }
        let read = |engine, piece: &str, before: &str, bytes: usize| {
            let text = format!("{before}{}", piece.repeat(bytes / piece.len()));
            let started = std::time::Instant::now();
            // Stripping masks too, unless it gives up on the text first.
            if strip_statement_values(&text, engine).is_none() {
                std::hint::black_box(mask_statement_secrets(&text, engine));
            }
            started.elapsed()
        };
        let best = |engine, piece: &str, before: &str, bytes: usize| {
            (0..3)
                .map(|_| read(engine, piece, before, bytes))
                .min()
                .unwrap()
        };
        let engines = [
            DatabaseType::Sqlite,
            DatabaseType::LibSql,
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::CockroachDb,
            DatabaseType::Redshift,
            DatabaseType::MySql,
            DatabaseType::DuckDb,
            DatabaseType::ClickHouse,
            DatabaseType::Oracle,
            DatabaseType::Snowflake,
            DatabaseType::BigQuery,
            DatabaseType::Databricks,
            DatabaseType::Kusto,
            DatabaseType::Redis,
            DatabaseType::Lance,
        ];
        // A few at a time, not to take the machine from the other tests.
        std::thread::scope(|scope| {
            for engines in engines.chunks(4) {
                let pieces = &pieces;
                scope.spawn(move || {
                    for (engine, piece) in engines
                        .iter()
                        .flat_map(|e| pieces.iter().map(move |p| (*e, p)))
                    {
                        for before in ["", "SELECT '"] {
                            // Inside a literal the marks do not pair up, and
                            // Lance is read as all the others in turn.
                            let single = !before.is_empty() || engine == DatabaseType::Lance;
                            if single && piece.len() > 1 {
                                continue;
                            }
                            if read(engine, piece, before, 2048).as_millis() < 8
                                || best(engine, piece, before, 2048).as_millis() < 8
                            {
                                continue;
                            }
                            let small = best(engine, piece, before, 8 * 1024);
                            let large = best(engine, piece, before, 32 * 1024);
                            assert!(
                                large.as_millis() < 250 || large < small * 12,
                                "{engine:?} {before}{piece:?}: 8 KB {small:?}, 32 KB {large:?}"
                            );
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn credentials_given_by_position_or_other_names_are_masked() {
        use DatabaseType::*;
        for (engine, sql) in [
            (
                ClickHouse,
                "SELECT * FROM s3('https://b/x', 'AKIA', 'hunter2')",
            ),
            (
                ClickHouse,
                "SELECT * FROM s3('https://b/x', 'AKIA', concat('a', 'hunter2'))",
            ),
            (
                ClickHouse,
                "SELECT * FROM s3Cluster('c', 'https://b/x', 'AKIA', 'hunter2')",
            ),
            (
                ClickHouse,
                "SELECT * FROM postgresql('h:5432', 'd', 't', 'u', 'hunter2')",
            ),
            (
                ClickHouse,
                "SELECT * FROM mysql('h:3306', 'd', 't', 'u', 'hunter2')",
            ),
            (
                ClickHouse,
                "SELECT * FROM remoteSecure('h', 'd', 't', 'u', 'hunter2')",
            ),
            (ClickHouse, "SELECT * FROM remote('h', d.t, 'u', 'hunter2')"),
            (
                ClickHouse,
                "SELECT * FROM mongodb('h', 'd', 'c', 'u', 'hunter2')",
            ),
            (
                ClickHouse,
                "SELECT * FROM azureBlobStorage('u', 'c', 'b', 'acct', 'hunter2')",
            ),
            (
                ClickHouse,
                "SELECT * FROM url('https://h', headers('Authorization'='hunter2'))",
            ),
            (
                ClickHouse,
                "CREATE TABLE t (a Int) ENGINE = PostgreSQL('h', 'd', 't', 'u', 'hunter2')",
            ),
            (
                ClickHouse,
                "CREATE DATABASE d ENGINE = MySQL('h', 'd', 'u', 'hunter2')",
            ),
            (
                ClickHouse,
                "CREATE TABLE t (a Int) ENGINE = S3('https://b', 'AKIA', 'hunter2')",
            ),
            (ClickHouse, "SELECT encrypt('aes-256-gcm', a, 'hunter2')"),
            (
                SqlServer,
                "SELECT * FROM OPENROWSET('SQLNCLI', 'srv';'sa';'hunter2', 'SELECT 1')",
            ),
            (
                SqlServer,
                "SELECT * FROM OPENROWSET('X', 'UID=sa;PWD={a;hunter2};', 'SELECT 1')",
            ),
            (
                SqlServer,
                "SELECT * FROM OPENROWSET('X', 'PWD={a}};hunter2};', 'SELECT 1')",
            ),
            (
                SqlServer,
                "SELECT * FROM OPENDATASOURCE('X', 'UID=sa;Password=my hunter2;').a.b.c",
            ),
            (
                SqlServer,
                "SELECT * FROM OPENDATASOURCE('X', 'Password=a,&hunter2;').a.b.c",
            ),
            (
                SqlServer,
                "SELECT * FROM OPENDATASOURCE('X', 'Password=\"a\"\"hunter2\";').a.b.c",
            ),
            (
                SqlServer,
                "EXEC('SELECT * FROM OPENDATASOURCE(''X'', ''Password=my hunter2;'').a.b.c')",
            ),
            (
                SqlServer,
                "EXEC('ALTER LOGIN x WITH PASSWORD=N''my hunter2''')",
            ),
            (
                SqlServer,
                "EXEC('ALTER LOGIN x WITH PASSWORD=''' + 'hunter2' + '''')",
            ),
            (SqlServer, "DECLARE @password nvarchar(50) = 'hunter2'"),
            (
                SqlServer,
                "SELECT PWDCOMPARE('hunter2', password_hash) FROM t",
            ),
            (SqlServer, "SELECT PWDCOMPARE(N'hunter2', h, 0) FROM t"),
            (
                ClickHouse,
                "SELECT * FROM `mysql`('h', 'd', 't', 'u', 'hunter2')",
            ),
            (
                ClickHouse,
                "SELECT * FROM \"s3\"('https://b/x', 'AKIA', 'hunter2')",
            ),
            (
                ClickHouse,
                "CREATE TABLE t (a Int) ENGINE = `PostgreSQL`('h', 'd', 't', 'u', 'hunter2')",
            ),
            (
                Snowflake,
                "CREATE SECRET s TYPE = GENERIC_STRING SECRET_STRING = 'hunter2'",
            ),
            (
                Snowflake,
                "CREATE STAGE s ENCRYPTION = (MASTER_KEY = 'hunter2')",
            ),
            (Sqlite, "PRAGMA key = 'hunter2'"),
            (Sqlite, "PRAGMA main.key(\"hunter2\")"),
            (Sqlite, "PRAGMA hexkey = 'hunter2'"),
            (Sqlite, "ATTACH 'x' AS y KEY 'hunter2'"),
            (DuckDb, "ATTACH 'x.db' (ENCRYPTION_KEY 'hunter2')"),
            (DuckDb, "PRAGMA add_parquet_key('k', 'hunter2')"),
            (
                Kusto,
                ".ingest into table t ('https://a.blob/x?sv=1&sig=hunter2')",
            ),
            (Kusto, ".ingest into table t ('https://a.blob/x;hunter2')"),
            (Postgres, "SELECT f('{\"password\":\"hunter2\"}')"),
            (Postgres, "SELECT f('{\"api_key\" : \"a \\\" hunter2\"}')"),
            (
                Postgres,
                "SELECT set_config('app.password', 'hunter2', false)",
            ),
            (Postgres, "SELECT json_build_object('password', 'hunter2')"),
            (Postgres, "SET app.api_key = 'hunter2'"),
            (Postgres, "SELECT pgp_sym_encrypt(a, 'hunter2')"),
            (
                Postgres,
                "DO $$ BEGIN EXECUTE format('ALTER ROLE a PASSWORD %L', 'hunter2'); END $$",
            ),
            (MySql, "SELECT AES_DECRYPT(c, 'hunter2')"),
            (Databricks, "SELECT aes_encrypt(a, 'hunter2')"),
            (Oracle, "CONNECT scott/hunter2@db"),
        ] {
            let masked = mask_statement_secrets(sql, engine);
            assert!(!masked.contains("hunter2"), "{sql} -> {masked}");
        }
        // What is no credential stays readable.
        for (engine, sql) in [
            (Postgres, "SELECT dblink_connect('host=h user=u dbname=d')"),
            (
                Postgres,
                "SELECT * FROM t WHERE a = 'key: value' AND b = 'x:y'",
            ),
            (Postgres, "INSERT INTO t VALUES ('a', 'b;c')"),
            (Sqlite, "SELECT a FROM t WHERE key = 'x' OR sig = 'y'"),
            (Sqlite, "CREATE TABLE t (a TEXT PRIMARY KEY DEFAULT 'x')"),
            (
                ClickHouse,
                "SELECT * FROM remote('h', 'd', 't') WHERE f('a', 'b', 'c', 'd') = 'e'",
            ),
            (Oracle, "SELECT a/b FROM t CONNECT BY PRIOR a/2 = b"),
        ] {
            assert_eq!(mask_statement_secrets(sql, engine), sql);
        }
        assert_eq!(
            mask_statement_secrets("SELECT f('host=h password=a user=u')", Postgres),
            "SELECT f('host=h password=*** user=u')"
        );
    }

    #[test]
    fn sql_inside_a_literal_is_read_like_sql_outside() {
        use DatabaseType::*;
        for (engine, sql, expected) in [
            (
                SqlServer,
                "EXEC('DECLARE @password nvarchar(50) = ''hunter2''; SELECT ''kept''')",
                "EXEC('DECLARE @password nvarchar(50) = ''***''; SELECT ''kept''')",
            ),
            (
                SqlServer,
                "EXEC('DECLARE @a sysname = ''kept'', @pwd varchar(max) = N''hunter2'', @b int')",
                "EXEC('DECLARE @a sysname = ''kept'', @pwd varchar(max) = N''***'', @b int')",
            ),
            (
                SqlServer,
                "EXEC sp_executesql N'SELECT ENCRYPTBYPASSPHRASE(N''hunter2'', c) FROM t'",
                "EXEC sp_executesql N'SELECT ENCRYPTBYPASSPHRASE(N''***'', c) FROM t'",
            ),
            (
                SqlServer,
                "EXEC('SELECT PWDCOMPARE(''hunter2'', h), ''kept''')",
                "EXEC('SELECT PWDCOMPARE(''***'', h), ''kept''')",
            ),
            (
                SqlServer,
                "EXEC('EXEC(''DECLARE @password sysname = ''''hunter2'''''')')",
                "EXEC('EXEC(''DECLARE @password sysname = ''''***'''''')')",
            ),
            (
                SqlServer,
                "EXEC(\"SELECT DECRYPTBYPASSPHRASE('hunter2', c) FROM t\")",
                "EXEC(\"SELECT DECRYPTBYPASSPHRASE('***', c) FROM t\")",
            ),
            (
                MySql,
                r"PREPARE s FROM 'SELECT AES_DECRYPT(c, \'hunter2\') FROM t'",
                r"PREPARE s FROM 'SELECT AES_DECRYPT(c, \'***\') FROM t'",
            ),
        ] {
            assert_eq!(mask_statement_secrets(sql, engine), expected);
        }
    }

    #[test]
    fn a_literal_that_names_a_secret_and_cannot_be_read_is_hidden_whole() {
        let masked = |sql: &str| mask_statement_secrets(sql, DatabaseType::SqlServer);
        assert_eq!(
            masked("SELECT 'the user''s password is hunter2', 'the user''s name'"),
            "SELECT '***', 'the user''s name'"
        );
        // A value cut in two.
        let cut = masked("EXEC('ALTER LOGIN a WITH PASSWORD = ''hun' + 'ter2''')");
        assert!(!cut.contains("hun") && !cut.contains("ter2"), "{cut}");
        // Deeper than it is read.
        let mut sql = "DECLARE @password nvarchar(50) = 'hunter2'".to_string();
        for _ in 0..MAX_INSIDE + 3 {
            sql = format!("EXEC('{}')", sql.replace('\'', "''"));
            assert!(!masked(&sql).contains("hunter2"), "{sql}");
        }
    }

    /// With nothing left of the budget a literal is hidden, not kept.
    #[test]
    fn a_literal_too_costly_to_read_is_hidden_whole() {
        let sql = "EXEC('SELECT PWDCOMPARE(''hunter2'', h)')";
        let budget = Cell::new(10);
        let readers = readers(sql, DatabaseType::SqlServer);
        let (spans, certain) = find_secrets(
            sql,
            &readers,
            &Inside {
                engine: DatabaseType::SqlServer,
                depth: 0,
                tool: false,
                double_quotes_may_be_text: true,
                budget: &budget,
                read: RefCell::default(),
            },
        );
        assert!(certain);
        let from = "EXEC('".len();
        assert!(spans.contains(&(from, sql.len() - "')".len(), Kind::Value)));
    }

    #[test]
    fn passwords_on_a_command_line_are_masked() {
        for (command, expected) in [
            (
                "sqlcmd -S srv -P hunter2 -i a.sql",
                "sqlcmd -S srv -P *** -i a.sql",
            ),
            (
                "sqlcmd -S srv -Phunter2 -i a.sql",
                "sqlcmd -S srv -P*** -i a.sql",
            ),
            (
                "sqlcmd.exe /P hunter2 /i a.sql",
                "sqlcmd.exe /P *** /i a.sql",
            ),
            (
                "bcp t out f -P \"my hunter2\" -c",
                "bcp t out f -P \"***\" -c",
            ),
            (
                "bcp t out f -P\"my hunter2\" -c",
                "bcp t out f -P\"***\" -c",
            ),
            ("osql -P 'my hunter2' -n", "osql -P '***' -n"),
            ("isql -P \"a\"\"hunter2\" -n", "isql -P \"***\" -n"),
            ("isql -P \"a\"hunter2 -n", "isql -P \"*** -n"),
            ("sqlcmd -P ^\r\n hunter2 -n", "sqlcmd -P ^\r\n *** -n"),
            (
                "Invoke-Sqlcmd -Password hunter2 -Query x",
                "Invoke-Sqlcmd -Password *** -Query x",
            ),
            (
                "x \u{2013}Password hunter2 -Query x",
                "x \u{2013}Password *** -Query x",
            ),
            (
                "x -Password (ConvertTo-SecureString \"hunter2\" -AsPlainText)\ny",
                "x -Password ***\ny",
            ),
            (
                "tool --client-secret 'hunter2' --all",
                "tool --client-secret '***' --all",
            ),
        ] {
            // Both as typed and as SQL one level down.
            for level in 1..=2 {
                let quoted = |text: &str| {
                    let mut sql = text.to_string();
                    for _ in 0..level {
                        sql = format!("EXEC x '{}'", sql.replace('\'', "''"));
                    }
                    sql
                };
                assert_eq!(
                    mask_statement_secrets(&quoted(command), DatabaseType::SqlServer),
                    quoted(expected)
                );
            }
        }
        for sql in [
            "EXEC x 'Invoke-Sqlcmd -Password:hunter2 -Query x'",
            "EXEC x 'sqlcmd -P ' + 'hunter2' + ' -n'",
            "EXEC x 'sqlcmd ' + '-Phunter2'",
            "EXEC x '& sqlcmd @(''-P'', ''hunter2'')'",
        ] {
            let masked = mask_statement_secrets(sql, DatabaseType::SqlServer);
            assert!(!masked.contains("hunter2"), "{sql} -> {masked}");
        }
        for command in [
            "sqlcmd -S srv -E -p1 -i load.sql",
            "Get-ChildItem -Path /load -Property Name; Invoke-Sqlcmd -Query x",
            "SELECT password_changed_at FROM users",
        ] {
            let sql = format!("EXEC x '{command}'");
            assert_eq!(mask_statement_secrets(&sql, DatabaseType::SqlServer), sql);
        }
    }

    #[test]
    fn a_hidden_literal_can_still_name_the_next_secret() {
        for sql in [
            "EXEC dbo.add_setting 'Bob''s password store, ' + 'db_password', 'hunter2'",
            "SELECT FORMATMESSAGE('Bob''s password change: ' + \
             'ALTER LOGIN bob WITH PASSWORD = ''%s''', 'hunter2')",
            "EXEC x '-P ', 'token', 'hunter2'",
        ] {
            let masked = mask_statement_secrets(sql, DatabaseType::SqlServer);
            assert!(!masked.contains("hunter2"), "{sql} -> {masked}");
        }
        // A password that ends in such a word names nothing.
        assert_eq!(
            mask_statement_secrets(
                "ALTER LOGIN a WITH PASSWORD = 'my password', DEFAULT_DATABASE = [b]; \
                 SELECT 'password', 'x', 'kept'",
                DatabaseType::SqlServer
            ),
            "ALTER LOGIN a WITH PASSWORD = '***', DEFAULT_DATABASE = [b]; \
             SELECT 'password', '***', 'kept'"
        );
    }

    /// Literals too short to hold a secret are not remembered one by one.
    #[test]
    fn short_literals_are_not_remembered() {
        let sql = "SELECT '', 'pwd', 'long enough', '-Pab'";
        let budget = Cell::new(FREE_INSIDE);
        let readers = readers(sql, DatabaseType::SqlServer);
        let inside = Inside {
            engine: DatabaseType::SqlServer,
            depth: 0,
            tool: true,
            double_quotes_may_be_text: true,
            budget: &budget,
            read: RefCell::default(),
        };
        let (spans, _) = find_secrets(sql, &readers, &inside);
        // 'long enough' follows 'pwd' and is hidden without a look.
        assert!(inside.read.borrow().is_empty());
        let from = sql.find("ab'").unwrap();
        assert!(spans.contains(&(from, from + 2, Kind::Value)), "{spans:?}");
    }

    #[test]
    fn variables_named_like_a_password_are_masked() {
        for (sql, expected) in [
            (
                "DECLARE @pass nvarchar(50) = 'hunter2', @b int = 1",
                "DECLARE @pass nvarchar(50) = '***', @b int = 1",
            ),
            (
                "DECLARE @PW sysname = N'hunter2'",
                "DECLARE @PW sysname = N'***'",
            ),
            ("SET @pwd = 'hunter2'", "SET @pwd = '***'"),
            ("SET @pw = N'hunter2'", "SET @pw = N'***'"),
            (
                "EXEC dbo.p @pass = 'hunter2', @b = 'kept'",
                "EXEC dbo.p @pass = '***', @b = 'kept'",
            ),
            ("EXEC('SET @pw = ''hunter2''')", "EXEC('SET @pw = ''***''')"),
            (
                "DECLARE @passenger sysname = 'kept', @pwidth sysname = 'kept'",
                "DECLARE @passenger sysname = 'kept', @pwidth sysname = 'kept'",
            ),
            (
                "SELECT 1 FROM t WHERE pass = 'kept' AND pw = 'kept'",
                "SELECT 1 FROM t WHERE pass = 'kept' AND pw = 'kept'",
            ),
        ] {
            let masked = mask_statement_secrets(sql, DatabaseType::SqlServer);
            assert_eq!(masked, expected);
        }
    }

    #[test]
    fn windows_commands_that_take_a_password_are_masked() {
        for (command, expected) in [
            (
                "$p = ConvertTo-SecureString 'hunter2' -AsPlainText -Force",
                "$p = ConvertTo-SecureString '***' -AsPlainText -Force",
            ),
            (
                "$p = ConvertTo-SecureString -AsPlainText -Force -String \"my hunter2\"",
                "$p = ConvertTo-SecureString -AsPlainText -Force -String \"***\"",
            ),
            (
                "New-Object PSCredential('bob', (ConvertTo-SecureString 'hunter2' -AsPlainText))",
                "New-Object PSCredential('bob', (ConvertTo-SecureString '***' -AsPlainText))",
            ),
            (
                r"net use Z: \\srv\share hunter2 /user:dom\bob",
                r"net use Z: \\srv\share *** /user:dom\bob",
            ),
            (
                "net use Z: \"\\\\srv\\my share\" /user:bob \"my hunter2\" /persistent:no",
                "net use Z: \"\\\\srv\\my share\" /user:bob \"***\" /persistent:no",
            ),
            ("net user bob hunter2 /add", "net user bob *** /add"),
            (
                "net.exe user /add bob hunter2 & dir c",
                "net.exe user /add bob *** & dir c",
            ),
            ("net use Z: /delete", "net use Z: /delete"),
            ("net user bob /delete", "net user bob /delete"),
            ("the net use of funds", "the net use of funds"),
            ("a .NET user guide", "a .NET user guide"),
            ("the .NET user guide says", "the .NET user guide says"),
        ] {
            let quoted = |text: &str| format!("EXEC x '{}'", text.replace('\'', "''"));
            assert_eq!(
                mask_statement_secrets(&quoted(command), DatabaseType::SqlServer),
                quoted(expected)
            );
        }
        let split = "EXEC x 'ConvertTo-SecureString ''' + 'hunter2' + ''' -AsPlainText'";
        let masked = mask_statement_secrets(split, DatabaseType::SqlServer);
        assert!(!masked.contains("hunter2"), "{masked}");
    }

    #[test]
    fn rows_sent_with_a_statement_leave_nothing_to_keep() {
        use DatabaseType::*;
        for (engine, sql) in [
            (ClickHouse, "INSERT INTO t FORMAT CSV hunter2,1"),
            (
                ClickHouse,
                "INSERT INTO t (a, b) FORMAT TabSeparated\nhunter2\t1",
            ),
            (
                ClickHouse,
                "insert into t settings a=1 format JSONEachRow {\"a\":\"hunter2\"}",
            ),
            (
                ClickHouse,
                "INSERT INTO t FORMAT JSONCompactEachRow [\"hunter2\"]",
            ),
            (
                ClickHouse,
                "INSERT INTO t FORMAT TabSeparatedWithNames\nhunter2\t1",
            ),
            (
                ClickHouse,
                "INSERT INTO t FORMAT CSVWithNamesAndTypes hunter2,1",
            ),
            (ClickHouse, "WITH 1 AS x INSERT INTO t FORMAT CSV hunter2,1"),
            (Kusto, ".ingest /**/ inline into table t <| hunter2,1"),
            (Kusto, ".ingest inline into table t <|\nhunter2,1"),
            (Kusto, ".ingest\n  inline into table t <|\nhunter2,1"),
            (Postgres, "COPY t FROM stdin;\n1\thunter2\n\\."),
            (
                Postgres,
                "SELECT 1; copy t (a) from STDIN with (format csv);\nhunter2,2",
            ),
        ] {
            assert_eq!(strip_statement_values(sql, engine), None, "{sql}");
        }
        for (engine, sql) in [
            (ClickHouse, "INSERT INTO t (format, a) SELECT b, c FROM d"),
            (ClickHouse, "SELECT a FROM b FORMAT JSON"),
            (Postgres, "SELECT stdin FROM copy"),
        ] {
            assert_eq!(strip_statement_values(sql, engine).as_deref(), Some(sql));
        }
    }
}

//! What a table's stored `CREATE TABLE` text says, for the SQLite rebuild.
//!
//! The rebuild writes the table anew and drops the old one, so anything the
//! new text leaves out is gone. This reads the stored text piece by piece and
//! hands back a table only when it understood every piece and the catalog
//! read says the same. Whatever else is in the text is named instead.

use std::collections::BTreeSet;

use sqlly_lang::sqllex::{StrictLexer, Token, TokenKind};
use sqlly_lang::sqlmodel::Dialect;

use crate::alter::snapshot::{ForeignKeyDef, TableSnapshot};

/// One column as the stored text spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredColumn {
    pub name: String,
    pub data_type: String,
    pub not_null: bool,
    pub default: Option<String>,
}

#[derive(Debug, Default)]
struct Parsed {
    columns: Vec<StoredColumn>,
    primary_key: Vec<String>,
    foreign_keys: Vec<ForeignKeyDef>,
    /// The pieces nothing here can restate.
    unknown: BTreeSet<String>,
}

/// The table's columns, or the names of what a rebuild would lose.
pub(super) fn read(snapshot: &TableSnapshot, ddl: &str) -> Result<Vec<StoredColumn>, String> {
    let mut parsed = parse(ddl);
    if parsed.unknown.is_empty() {
        disagreements(snapshot, &mut parsed);
    }
    if parsed.unknown.is_empty() {
        return Ok(parsed.columns);
    }
    Err(parsed.unknown.into_iter().collect::<Vec<_>>().join(", "))
}

/// Whether an index's stored text has nothing but its name and columns.
pub(super) fn is_plain_index(ddl: &str) -> bool {
    let tokens = significant(ddl);
    let mut at = Cursor::new(ddl, &tokens);
    at.take_word("CREATE");
    at.take_word("UNIQUE");
    let head = at.take_word("INDEX")
        && at.name().is_some()
        && at.take_word("ON")
        && at.name().is_some()
        && at.names().is_some();
    at.take(TokenKind::Semicolon);
    head && at.peek().is_none()
}

/// The index name in its stored text.
pub(super) fn index_name(ddl: &str) -> Option<String> {
    let tokens = significant(ddl);
    let mut at = Cursor::new(ddl, &tokens);
    at.take_word("CREATE");
    at.take_word("UNIQUE");
    if !at.take_word("INDEX") {
        return None;
    }
    at.name()
}

fn significant(sql: &str) -> Vec<Token<'_>> {
    StrictLexer::tokenize(sql, Dialect::Sqlite)
        .into_iter()
        .filter(|token| token.kind != TokenKind::Whitespace)
        .collect()
}

const COLUMN_RULES: [&str; 11] = [
    "CONSTRAINT",
    "PRIMARY",
    "NOT",
    "NULL",
    "UNIQUE",
    "CHECK",
    "DEFAULT",
    "COLLATE",
    "REFERENCES",
    "GENERATED",
    "AS",
];
const TABLE_RULES: [&str; 5] = ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN"];

struct Cursor<'a, 't> {
    sql: &'a str,
    tokens: &'t [Token<'a>],
    at: usize,
}

impl<'a, 't> Cursor<'a, 't> {
    fn new(sql: &'a str, tokens: &'t [Token<'a>]) -> Self {
        Self { sql, tokens, at: 0 }
    }

    fn peek(&self) -> Option<&'t Token<'a>> {
        self.tokens.get(self.at)
    }

    fn take(&mut self, kind: TokenKind) -> bool {
        let found = self.peek().is_some_and(|token| token.kind == kind);
        self.at += usize::from(found);
        found
    }

    fn at_word(&self, word: &str) -> bool {
        self.peek().is_some_and(|token| is_word(token, word))
    }

    fn take_word(&mut self, word: &str) -> bool {
        let found = self.at_word(word);
        self.at += usize::from(found);
        found
    }

    fn name(&mut self) -> Option<String> {
        let token = self.peek().filter(|token| token.is_word())?;
        self.at += 1;
        Some(token.ident_text().into_owned())
    }

    /// `(a, b)`: names and nothing else. Stays put otherwise.
    fn names(&mut self) -> Option<Vec<String>> {
        let start = self.at;
        let names = self.names_or_partial();
        if names.is_none() {
            self.at = start;
        }
        names
    }

    fn names_or_partial(&mut self) -> Option<Vec<String>> {
        if !self.take(TokenKind::LParen) {
            return None;
        }
        let mut names = vec![self.name()?];
        while self.take(TokenKind::Comma) {
            names.push(self.name()?);
        }
        self.take(TokenKind::RParen).then_some(names)
    }

    /// Steps over one token, or over a whole pair of parentheses.
    fn step(&mut self) {
        let mut depth = 0usize;
        while let Some(token) = self.peek() {
            self.at += 1;
            match token.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth == 0 {
                return;
            }
        }
    }

    fn text_since(&self, start: usize) -> String {
        match (self.tokens.get(start), self.at.checked_sub(1)) {
            (Some(first), Some(last)) if last >= start => {
                self.sql[first.span.start..self.tokens[last].span.end].to_owned()
            }
            _ => String::new(),
        }
    }

    fn ends_part(&self) -> bool {
        self.peek()
            .is_none_or(|token| matches!(token.kind, TokenKind::Comma | TokenKind::RParen))
    }

    /// Names the piece at the cursor and steps over it.
    fn refuse(&mut self, unknown: &mut BTreeSet<String>) {
        // The parentheses of a piece already named say nothing new.
        let named = self.peek().is_some_and(|t| t.kind == TokenKind::LParen) && !unknown.is_empty();
        if let Some(token) = self.peek().filter(|_| !named) {
            unknown.insert(match token.kind {
                TokenKind::Comment(_) => "comments".to_owned(),
                _ if token.is_word() && !token.ident_quoted() => token.text.to_ascii_uppercase(),
                _ => token.text.chars().take(40).collect(),
            });
        }
        self.step();
    }
}

fn is_word(token: &Token<'_>, word: &str) -> bool {
    token.is_word() && !token.ident_quoted() && token.text.eq_ignore_ascii_case(word)
}

fn parse(ddl: &str) -> Parsed {
    let tokens = significant(ddl);
    let mut at = Cursor::new(ddl, &tokens);
    let mut out = Parsed::default();
    let head = at.take_word("CREATE") && at.take_word("TABLE") && at.name().is_some();
    if !head || !at.take(TokenKind::LParen) {
        at.refuse(&mut out.unknown);
        out.unknown.insert("CREATE TABLE".to_owned());
        return out;
    }
    loop {
        let table_rule = TABLE_RULES.iter().any(|word| at.at_word(word));
        if table_rule {
            table_part(&mut at, &mut out);
        } else {
            column_part(&mut at, &mut out);
        }
        while !at.ends_part() {
            at.refuse(&mut out.unknown);
        }
        if !at.take(TokenKind::Comma) {
            break;
        }
    }
    if !at.take(TokenKind::RParen) {
        out.unknown.insert("CREATE TABLE".to_owned());
    }
    at.take(TokenKind::Semicolon);
    while at.peek().is_some() {
        at.refuse(&mut out.unknown);
    }
    out
}

fn set_primary_key(out: &mut Parsed, columns: Vec<String>) {
    if !out.primary_key.is_empty() {
        out.unknown.insert("PRIMARY KEY".to_owned());
    }
    out.primary_key = columns;
}

fn table_part(at: &mut Cursor<'_, '_>, out: &mut Parsed) {
    if at.take_word("PRIMARY") {
        match at.take_word("KEY").then(|| at.names()).flatten() {
            Some(columns) => set_primary_key(out, columns),
            None => {
                out.unknown.insert("PRIMARY KEY".to_owned());
            }
        }
    } else if at.take_word("FOREIGN") {
        let columns = at.take_word("KEY").then(|| at.names()).flatten();
        match columns {
            Some(columns) if at.take_word("REFERENCES") => reference(at, out, columns),
            _ => {
                out.unknown.insert("FOREIGN KEY".to_owned());
            }
        }
    }
}

fn column_part(at: &mut Cursor<'_, '_>, out: &mut Parsed) {
    let Some(name) = at.name() else {
        at.refuse(&mut out.unknown);
        return;
    };
    let start = at.at;
    while !at.ends_part()
        && at.peek().is_some_and(|token| {
            token.is_word() && !COLUMN_RULES.iter().any(|word| is_word(token, word))
        })
    {
        at.step();
    }
    if at.at > start && at.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
        at.step();
    }
    let mut column = StoredColumn {
        name,
        data_type: at.text_since(start),
        not_null: false,
        default: None,
    };
    while !at.ends_part() {
        if at.take_word("NOT") {
            if at.take_word("NULL") {
                column.not_null = true;
            } else {
                out.unknown.insert("NOT".to_owned());
            }
        } else if at.take_word("NULL") {
        } else if at.take_word("PRIMARY") {
            if at.take_word("KEY") {
                set_primary_key(out, vec![column.name.clone()]);
            } else {
                out.unknown.insert("PRIMARY".to_owned());
            }
        } else if at.at_word("DEFAULT") && column.default.is_none() {
            at.at += 1;
            let value = at.at;
            if at
                .peek()
                .is_some_and(|t| t.kind == TokenKind::Operator && matches!(t.text, "-" | "+"))
            {
                at.at += 1;
            }
            if at.ends_part() {
                out.unknown.insert("DEFAULT".to_owned());
            } else {
                at.step();
                column.default = Some(at.text_since(value));
            }
        } else if at.take_word("REFERENCES") {
            reference(at, out, vec![column.name.clone()]);
        } else {
            at.refuse(&mut out.unknown);
        }
    }
    out.columns.push(column);
}

/// `REFERENCES t (a) ON DELETE … ON UPDATE …`, past its first word.
fn reference(at: &mut Cursor<'_, '_>, out: &mut Parsed, columns: Vec<String>) {
    let Some(ref_table) = at.name() else {
        out.unknown.insert("REFERENCES".to_owned());
        return;
    };
    let mut key = ForeignKeyDef {
        name: String::new(),
        columns,
        ref_schema: None,
        ref_table,
        ref_columns: at.names().unwrap_or_default(),
        on_delete: None,
        on_update: None,
    };
    while at.at_word("ON") {
        at.at += 1;
        let deletes = at.take_word("DELETE");
        let known = deletes || at.take_word("UPDATE");
        let start = at.at;
        let complete = if at.take_word("SET") {
            at.take_word("NULL") || at.take_word("DEFAULT")
        } else if at.take_word("NO") {
            at.take_word("ACTION")
        } else {
            at.take_word("CASCADE") || at.take_word("RESTRICT")
        };
        if !known || !complete {
            out.unknown.insert("ON".to_owned());
            return;
        }
        let words: Vec<String> = at.tokens[start..at.at]
            .iter()
            .map(|token| token.text.to_ascii_uppercase())
            .collect();
        let action = Some(words.join(" ")).filter(|action| action != "NO ACTION");
        if deletes {
            key.on_delete = action;
        } else {
            key.on_update = action;
        }
    }
    out.foreign_keys.push(key);
}

/// The catalog read and the text have to tell the same story; a rebuild from
/// either one alone would write down its mistake.
fn disagreements(snapshot: &TableSnapshot, parsed: &mut Parsed) {
    let squeeze = |text: &str| -> String {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_uppercase()
    };
    if parsed.columns.len() != snapshot.columns.len() {
        parsed.unknown.insert("a column list".to_owned());
        return;
    }
    for (stored, live) in parsed.columns.iter().zip(&snapshot.columns) {
        let key = parsed.primary_key.contains(&stored.name)
            && stored.data_type.eq_ignore_ascii_case("INTEGER");
        let same = stored.name == live.name
            && squeeze(&stored.data_type) == squeeze(&live.data_type)
            && live.nullable != (stored.not_null || key)
            && stored.default.as_deref().map(bare) == live.default.as_deref().map(bare);
        if !same {
            parsed.unknown.insert(stored.name.clone());
        }
    }
    if parsed.primary_key != snapshot.primary_key {
        parsed.unknown.insert("PRIMARY KEY".to_owned());
    }
    let mut stored: Vec<_> = parsed.foreign_keys.iter().map(key_parts).collect();
    let mut live: Vec<_> = snapshot.foreign_keys.iter().map(key_parts).collect();
    stored.sort();
    live.sort();
    if stored != live {
        parsed.unknown.insert("FOREIGN KEY".to_owned());
    }
}

type KeyParts<'a> = (
    &'a [String],
    &'a str,
    Vec<&'a str>,
    Option<&'a str>,
    Option<&'a str>,
);

fn key_parts(key: &ForeignKeyDef) -> KeyParts<'_> {
    (
        &key.columns,
        &key.ref_table,
        named(&key.ref_columns),
        key.on_delete.as_deref(),
        key.on_update.as_deref(),
    )
}

/// The catalog reports a reference without a column list as blank names.
pub(super) fn named(columns: &[String]) -> Vec<&str> {
    columns
        .iter()
        .map(String::as_str)
        .filter(|name| !name.is_empty())
        .collect()
}

/// A default without the parentheses around all of it, which the catalog
/// leaves out.
fn bare(text: &str) -> &str {
    let mut text = text.trim();
    while wrapped(text) {
        text = text[1..text.len() - 1].trim();
    }
    text
}

/// Whether one pair of parentheses holds all of `text`.
fn wrapped(text: &str) -> bool {
    let tokens = significant(text);
    let mut at = Cursor::new(text, &tokens);
    tokens
        .first()
        .is_some_and(|token| token.kind == TokenKind::LParen)
        && tokens
            .last()
            .is_some_and(|token| token.kind == TokenKind::RParen)
        && {
            at.step();
            at.peek().is_none()
        }
}

/// `DEFAULT` takes one value as it is and anything longer in parentheses.
pub(crate) fn default_sql(text: &str) -> String {
    let text = text.trim();
    let tokens = significant(text);
    let value = match tokens.as_slice() {
        [sign, rest @ ..] if matches!(sign.text, "-" | "+") => rest,
        all => all,
    };
    if value.len() <= 1 || wrapped(text) {
        text.to_owned()
    } else {
        format!("({text})")
    }
}

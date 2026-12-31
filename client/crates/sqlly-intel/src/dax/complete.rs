//! DAX completion. The text before the caret decides what is offered: tables
//! after `'`, columns after `Table[`, measures after a bare `[`, and
//! otherwise variables, measures, columns, tables, functions and the
//! keywords that can come next, each inserted with the quoting DAX needs.

use std::collections::HashSet;

use sqlly_lang::dax::lexer::{TokenKind, lex};
use sqlly_lang::dax::{quote_column, quote_table, unquote};

use super::analysis::Script;
use super::functions::functions;
use super::schema::{DaxColumn, DaxSchema};
use crate::intellisense::{
    AcceptHistory, CompletionItem, CompletionKind, CompletionSource, MatchTier, object_match_tier,
};

/// Most items one popup carries.
const MAX_ITEMS: usize = 300;

/// Rowsets worth offering after `$SYSTEM.`, from Microsoft's DMV reference.
const ROWSETS: &[&str] = &[
    "DBSCHEMA_CATALOGS",
    "DISCOVER_CALC_DEPENDENCY",
    "DISCOVER_COMMANDS",
    "DISCOVER_CONNECTIONS",
    "DISCOVER_OBJECT_MEMORY_USAGE",
    "DISCOVER_SCHEMA_ROWSETS",
    "DISCOVER_SESSIONS",
    "DISCOVER_STORAGE_TABLES",
    "DISCOVER_STORAGE_TABLE_COLUMNS",
    "DISCOVER_STORAGE_TABLE_COLUMN_SEGMENTS",
    "MDSCHEMA_CUBES",
    "MDSCHEMA_DIMENSIONS",
    "MDSCHEMA_HIERARCHIES",
    "MDSCHEMA_LEVELS",
    "MDSCHEMA_MEASURES",
    "TMSCHEMA_COLUMNS",
    "TMSCHEMA_HIERARCHIES",
    "TMSCHEMA_LEVELS",
    "TMSCHEMA_MEASURES",
    "TMSCHEMA_MODEL",
    "TMSCHEMA_PARTITIONS",
    "TMSCHEMA_RELATIONSHIPS",
    "TMSCHEMA_ROLES",
    "TMSCHEMA_TABLES",
];

/// The popup's items and where they replace from.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DaxCompletion {
    pub items: Vec<CompletionItem>,
    pub replace_start: usize,
}

struct Builder<'a> {
    prefix: String,
    span: (usize, usize),
    history: Option<&'a AcceptHistory>,
    items: Vec<CompletionItem>,
    seen: HashSet<String>,
    /// Something matched at a word start, so mid-word matches are noise.
    strong: bool,
    weak: HashSet<String>,
}

impl Builder<'_> {
    fn add(
        &mut self,
        label: String,
        insert_text: String,
        kind: CompletionKind,
        base: i32,
        detail: String,
    ) {
        // `Sales[Amount]` matches on either part.
        let bonus = if self.prefix.is_empty() {
            0
        } else {
            let name = label.rsplit_once('[').map(|(_, n)| n.trim_end_matches(']'));
            let tier = [Some(label.as_str()), name]
                .into_iter()
                .flatten()
                .filter_map(|text| object_match_tier(&self.prefix, text))
                .min_by_key(|tier| *tier as u8);
            match tier {
                None => return,
                Some(MatchTier::Substring) => {
                    self.weak.insert(label.clone());
                    20
                }
                Some(tier) => {
                    self.strong = true;
                    match tier {
                        MatchTier::Exact => 400,
                        MatchTier::Prefix => 300,
                        MatchTier::WordPrefix => 200,
                        _ => 60,
                    }
                }
            }
        };
        if !self.seen.insert(insert_text.clone()) {
            return;
        }
        let recent = self.history.map_or(0, |h| h.boost(&label));
        let source = match kind {
            CompletionKind::Function => CompletionSource::Builtin,
            CompletionKind::Keyword => CompletionSource::Keyword,
            CompletionKind::Parameter => CompletionSource::Inferred,
            _ => CompletionSource::LiveMetadata,
        };
        self.items.push(CompletionItem {
            label,
            insert_text,
            kind,
            source,
            score: base + bonus + recent,
            detail,
            replace_span: Some(self.span),
        });
    }

    fn finish(mut self) -> DaxCompletion {
        if self.strong {
            let weak = std::mem::take(&mut self.weak);
            self.items.retain(|item| !weak.contains(&item.label));
        }
        self.items.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        });
        self.items.truncate(MAX_ITEMS);
        DaxCompletion {
            replace_start: self.span.0,
            items: self.items,
        }
    }
}

fn column_detail(table: &str, column: &DaxColumn) -> String {
    match (column.measure, column.data_type.is_empty()) {
        (true, _) => format!("measure in {table}"),
        (false, true) => format!("column in {table}"),
        (false, false) => format!("{} column in {table}", column.data_type),
    }
}

/// The completions at `cursor`.
pub fn complete(
    text: &str,
    cursor: usize,
    schema: &DaxSchema,
    history: Option<&AcceptHistory>,
) -> DaxCompletion {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    let before = &text[..cursor];
    let tokens = lex(before);
    let last = tokens.last().copied();
    let nothing = DaxCompletion {
        replace_start: cursor,
        ..Default::default()
    };
    // Whether an auto-closed quote or bracket follows, to be replaced too.
    let end_past = |close: char| cursor + usize::from(text[cursor..].starts_with(close));
    let start_with = |start: usize, end: usize, prefix: String| Builder {
        prefix,
        span: (start, end),
        history,
        items: Vec::new(),
        seen: HashSet::new(),
        strong: false,
        weak: HashSet::new(),
    };
    let script = Script::new(text);

    if let Some(open) = last.filter(|t| t.kind == TokenKind::Unterminated) {
        let typed = &before[open.start..];
        if typed.contains('\n') {
            return nothing;
        }
        if typed.starts_with('\'') {
            let mut b = start_with(open.start, end_past('\''), unquote(typed));
            for table in &schema.tables {
                b.add(
                    table.name.clone(),
                    quote_table(&table.name),
                    CompletionKind::Table,
                    700,
                    "table".to_string(),
                );
            }
            for table in &script.tables {
                b.add(
                    table.clone(),
                    quote_table(table),
                    CompletionKind::Table,
                    710,
                    "table defined in this query".to_string(),
                );
            }
            return b.finish();
        }
        if typed.starts_with('[') {
            let mut b = start_with(open.start, end_past(']'), unquote(typed));
            let owner = tokens
                .len()
                .checked_sub(2)
                .map(|i| tokens[i])
                .filter(|t| matches!(t.kind, TokenKind::QuotedName | TokenKind::Ident))
                .map(|t| unquote(t.text(before)));
            let table = owner.as_deref().and_then(|name| schema.table(name));
            if let Some(table) = table {
                for c in &table.columns {
                    b.add(
                        c.name.clone(),
                        quote_column(&c.name),
                        CompletionKind::Column,
                        if c.measure { 700 } else { 720 },
                        column_detail(&table.name, c),
                    );
                }
            } else {
                for (table, c) in schema.measures() {
                    b.add(
                        c.name.clone(),
                        quote_column(&c.name),
                        CompletionKind::Column,
                        720,
                        column_detail(&table.name, c),
                    );
                }
                for (_, name) in &script.measures {
                    b.add(
                        name.clone(),
                        quote_column(name),
                        CompletionKind::Column,
                        730,
                        "measure defined in this query".to_string(),
                    );
                }
            }
            return b.finish();
        }
        return nothing;
    }
    if last.is_some_and(|t| t.kind.is_comment() || t.kind == TokenKind::Number) {
        return nothing;
    }

    let word = last.filter(|t| t.kind == TokenKind::Ident);
    let start = word.map_or(cursor, |t| t.start);
    let prefix = word.map(|t| t.text(before)).unwrap_or_default().to_string();
    if let Some(rowset) = prefix
        .get(..8)
        .filter(|p| p.eq_ignore_ascii_case("$SYSTEM."))
        .map(|p| prefix[p.len()..].to_string())
        .or_else(|| prefix.eq_ignore_ascii_case("$SYSTEM").then(String::new))
    {
        let mut b = start_with(start, cursor, rowset);
        for name in ROWSETS {
            b.add(
                (*name).to_string(),
                format!("$SYSTEM.{name}"),
                CompletionKind::Table,
                700,
                "metadata rowset".to_string(),
            );
        }
        return b.finish();
    }
    let mut b = start_with(start, cursor, prefix);
    let significant: Vec<_> = tokens
        .iter()
        .filter(|t| !t.kind.is_trivia() && t.start < start)
        .collect();
    let previous = significant.last().copied();
    let after =
        |words: &[&str]| previous.is_some_and(|t| words.iter().any(|w| t.is_word(before, w)));
    // A name being made up here has nothing to complete.
    if after(&["VAR", "FUNCTION"]) {
        return nothing;
    }
    let in_metadata = significant.iter().any(|t| t.is_word(before, "SELECT"));
    if in_metadata {
        for word in ["FROM", "WHERE", "ORDER BY", "ON COLUMNS", "ON ROWS"] {
            b.add(
                word.into(),
                format!("{word} "),
                CompletionKind::Keyword,
                500,
                String::new(),
            );
        }
        b.add(
            "$SYSTEM".into(),
            "$SYSTEM.".into(),
            CompletionKind::Keyword,
            520,
            "metadata rowsets".into(),
        );
        return b.finish();
    }
    let mut depth = 0i32;
    for t in &significant {
        match t.kind {
            TokenKind::LParen | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBrace => depth -= 1,
            _ => {}
        }
    }
    let defining = significant
        .iter()
        .rev()
        .find(|t| t.is_word(before, "DEFINE") || t.is_word(before, "EVALUATE"))
        .is_some_and(|t| t.is_word(before, "DEFINE"));
    let keywords: &[&str] = if previous.is_none() {
        &["EVALUATE", "DEFINE", "SELECT"]
    } else if depth > 0 {
        &["IN", "NOT", "VAR", "RETURN", "ASC", "DESC"]
    } else if defining {
        &[
            "MEASURE", "VAR", "COLUMN", "TABLE", "FUNCTION", "RETURN", "EVALUATE",
        ]
    } else {
        &["ORDER BY", "START AT", "EVALUATE", "DEFINE", "ASC", "DESC"]
    };
    let starting = previous.is_none();
    for word in keywords {
        b.add(
            (*word).to_string(),
            format!("{word} "),
            CompletionKind::Keyword,
            if starting { 900 } else { 520 },
            String::new(),
        );
    }
    if starting || after(&["DEFINE"]) {
        return b.finish();
    }
    // A table is wanted after EVALUATE, MEASURE and COLUMN.
    let wants_table = after(&["EVALUATE", "MEASURE", "COLUMN"]);
    for table in &schema.tables {
        b.add(
            table.name.clone(),
            quote_table(&table.name),
            CompletionKind::Table,
            if wants_table { 800 } else { 620 },
            "table".to_string(),
        );
    }
    if after(&["MEASURE", "COLUMN"]) {
        return b.finish();
    }
    for name in &script.variables {
        b.add(
            name.clone(),
            name.clone(),
            CompletionKind::Parameter,
            760,
            "variable".to_string(),
        );
    }
    for name in &script.functions {
        b.add(
            name.clone(),
            format!("{name}("),
            CompletionKind::Function,
            700,
            "function defined in this query".to_string(),
        );
    }
    if !wants_table {
        for (_, name) in &script.measures {
            b.add(
                quote_column(name),
                quote_column(name),
                CompletionKind::Column,
                720,
                "measure defined in this query".to_string(),
            );
        }
        for table in &schema.tables {
            for c in &table.columns {
                let label = if c.measure {
                    quote_column(&c.name)
                } else {
                    format!("{}{}", quote_table(&table.name), quote_column(&c.name))
                };
                b.add(
                    label.clone(),
                    label,
                    CompletionKind::Column,
                    if c.measure { 700 } else { 640 },
                    column_detail(&table.name, c),
                );
            }
        }
    }
    for f in functions() {
        let common = matches!(
            f.name.as_str(),
            "CALCULATE"
                | "SUM"
                | "SUMX"
                | "FILTER"
                | "DIVIDE"
                | "SUMMARIZECOLUMNS"
                | "ALL"
                | "VALUES"
                | "COUNTROWS"
                | "DISTINCTCOUNT"
                | "TOPN"
                | "IF"
                | "SWITCH"
                | "SELECTEDVALUE"
                | "ADDCOLUMNS"
                | "CALCULATETABLE"
                | "RELATED"
                | "FORMAT"
        );
        b.add(
            f.name.clone(),
            format!("{}(", f.name),
            CompletionKind::Function,
            600 + if common { 40 } else { 0 } - if f.category == "INFO" { 60 } else { 0 },
            f.summary.clone(),
        );
    }
    b.finish()
}

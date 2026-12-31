//! Completion inside a query written in T-SQL. A Kusto cluster runs a subset
//! of it: `SELECT` statements only, no `INSERT`, DDL or cursors
//! (<https://learn.microsoft.com/en-us/kusto/query/t-sql>). The rules of KQL
//! say nothing about such a query, so it gets its own small completion:
//! clause words, the loaded tables, and the columns of the tables it names.

use sqlly_lang::kql::lexer::{Token, TokenKind, lex};

use super::analysis::unquote;
use super::complete::{
    KqlCompletion, KqlCompletionOptions, MAX_ITEMS, cmp_label_ignore_case, tier_bonus,
};
use super::schema::{KqlEntityKind, KqlSchema, KqlTable};
use crate::intellisense::{CompletionItem, CompletionKind, CompletionSource, object_match_tier};

/// Clause and operator words of a `SELECT`.
const WORDS: &[&str] = &[
    "SELECT",
    "TOP",
    "DISTINCT",
    "FROM",
    "WHERE",
    "GROUP BY",
    "ORDER BY",
    "HAVING",
    "INNER JOIN",
    "LEFT JOIN",
    "JOIN",
    "ON",
    "AS",
    "AND",
    "OR",
    "NOT",
    "IN",
    "LIKE",
    "BETWEEN",
    "IS NULL",
    "IS NOT NULL",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "UNION ALL",
    "ASC",
    "DESC",
    "EXPLAIN",
];

const FUNCTIONS: &[&str] = &["COUNT", "SUM", "AVG", "MIN", "MAX"];

/// Completion when the query at `cursor` is T-SQL; `None` when it is KQL.
pub(super) fn complete(
    text: &str,
    cursor: usize,
    options: KqlCompletionOptions<'_>,
) -> Option<KqlCompletion> {
    if !text.lines().any(|line| line.trim() == "--") {
        return None;
    }
    let (start, end) = super::query_range_at(text, cursor)?;
    let query = &text[start..end];
    if cursor < start || !sqlly_lang::kql::request::is_tsql(query) {
        return None;
    }
    let toks: Vec<Token> = lex(query)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    let word_start = text[..cursor]
        .rfind(|c: char| !(c.is_alphanumeric() || c == '_'))
        .map_or(0, |at| {
            at + text[at..].chars().next().map_or(1, char::len_utf8)
        });
    let prefix = &text[word_start..cursor];
    let mut out = KqlCompletion {
        replace_start: word_start,
        exact_scope: false,
        reason: "T-SQL query".into(),
        ..KqlCompletion::default()
    };
    // The caret may stand behind the query, on the blank lines after it.
    if inside_literal(&text[start..cursor]) {
        return Some(out);
    }
    let mut items: Vec<CompletionItem> = Vec::new();
    let mut push = |label: &str, insert: String, kind, source, base: i32, detail: String| {
        let bonus = if prefix.is_empty() {
            0
        } else {
            match object_match_tier(prefix, label) {
                Some(tier) => tier_bonus(tier),
                None => return,
            }
        };
        let recent = options.history.map_or(0, |h| h.boost(label));
        items.push(CompletionItem {
            label: label.to_string(),
            insert_text: insert,
            kind,
            source,
            score: base + bonus + recent,
            detail,
            replace_span: Some((word_start, cursor)),
        });
    };
    let named = named_tables(query, &toks, options.schema);
    let qualifier = text[..word_start]
        .strip_suffix('.')
        .map(|before| last_name(&before[start.min(before.len())..]));
    for (table, alias) in &named {
        if qualifier
            .as_deref()
            .is_some_and(|q| !q.eq_ignore_ascii_case(&table.name) && Some(q) != alias.as_deref())
        {
            continue;
        }
        for column in &table.columns {
            push(
                &column.name,
                bracket(&column.name),
                CompletionKind::Column,
                CompletionSource::LiveMetadata,
                100,
                format!("{} · {}", column.ty.name(), table.name),
            );
        }
    }
    if qualifier.is_none() {
        for table in &options.schema.tables {
            if table.kind == KqlEntityKind::Function {
                continue;
            }
            push(
                &table.name,
                bracket(&table.name),
                CompletionKind::Table,
                CompletionSource::LiveMetadata,
                90,
                table.kind.label().to_string(),
            );
        }
        for (i, word) in WORDS.iter().enumerate() {
            push(
                word,
                format!("{word} "),
                CompletionKind::Keyword,
                CompletionSource::Keyword,
                70 - i as i32,
                String::new(),
            );
        }
        for name in FUNCTIONS {
            push(
                name,
                format!("{name}("),
                CompletionKind::Function,
                CompletionSource::Builtin,
                60,
                String::new(),
            );
        }
    }
    items.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| cmp_label_ignore_case(&a.label, &b.label))
    });
    items.dedup_by(|a, b| a.label == b.label && a.kind == b.kind);
    items.truncate(MAX_ITEMS);
    out.items = items;
    Some(out)
}

/// Whether `before` ends in a string or after a `--` on its line.
fn inside_literal(before: &str) -> bool {
    let line = before.rsplit('\n').next().unwrap_or_default();
    let mut quoted = false;
    let mut last = ' ';
    for c in line.chars() {
        match c {
            '\'' => quoted = !quoted,
            '-' if last == '-' && !quoted => return true,
            _ => {}
        }
        last = c;
    }
    quoted
}

/// The name that ends `text`: `x` in `… AND x`, `my table` in `[my table]`.
fn last_name(text: &str) -> String {
    if let Some(body) = text.strip_suffix(']') {
        return body.rsplit('[').next().unwrap_or_default().to_string();
    }
    text.rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or_default()
        .to_string()
}

/// The known tables after `FROM`, `JOIN` or a comma, with their aliases.
fn named_tables<'a>(
    query: &str,
    toks: &[Token],
    schema: &'a KqlSchema,
) -> Vec<(&'a KqlTable, Option<String>)> {
    let word = |i: usize| {
        toks.get(i)
            .filter(|t| t.kind == TokenKind::Ident)
            .map(|t| t.text(query))
    };
    let is = |i: usize, w: &str| word(i).is_some_and(|x| x.eq_ignore_ascii_case(w));
    let mut out = Vec::new();
    for i in 0..toks.len() {
        if !(is(i, "from") || is(i, "join") || toks[i].kind == TokenKind::Comma) {
            continue;
        }
        let (name, mut next) = match toks.get(i + 1).map(|t| t.kind) {
            Some(TokenKind::Ident) => (toks[i + 1].text(query).to_string(), i + 2),
            // `[my table]`, or `['my table']` as KQL writes it.
            Some(TokenKind::LBracket) => {
                let Some(close) =
                    (i + 2..toks.len()).find(|&k| toks[k].kind == TokenKind::RBracket)
                else {
                    continue;
                };
                let inside = &query[toks[i + 1].end..toks[close].start];
                (unquote(inside), close + 1)
            }
            _ => continue,
        };
        let Some(table) = schema.table(&name) else {
            continue;
        };
        if is(next, "as") {
            next += 1;
        }
        let alias = word(next)
            .filter(|w| {
                !WORDS
                    .iter()
                    .any(|k| k.split(' ').any(|part| part.eq_ignore_ascii_case(w)))
            })
            .map(str::to_string);
        out.push((table, alias));
    }
    out
}

/// `name` as T-SQL needs it: bare, or in brackets.
fn bracket(name: &str) -> String {
    let plain = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !WORDS
            .iter()
            .any(|k| k.split(' ').any(|part| part.eq_ignore_ascii_case(name)));
    if plain {
        name.to_string()
    } else {
        format!("[{}]", name.replace(']', "]]"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kql::tests::{at, schema};

    fn labels(marked: &str) -> Vec<String> {
        let schema = schema();
        let (text, cursor) = at(marked);
        crate::kql::complete(&text, cursor, KqlCompletionOptions::new(&schema))
            .items
            .into_iter()
            .map(|i| i.label)
            .collect()
    }

    #[test]
    fn tsql_offers_columns_of_the_tables_it_names() {
        let found = labels("--\nSELECT p.{c} FROM StormEvents s JOIN PopulationData AS p ON 1 = 1");
        assert_eq!(found, ["Population", "State"]);
        let found = labels("--\nSELECT Ev{c} FROM StormEvents");
        assert_eq!(found[..2], ["Event Narrative", "EventType"]);
        assert!(labels("--\nSELECT * FROM Pop{c}").contains(&"PopulationData".to_string()));
        assert!(labels("--\nSELECT 'Pop{c}'").is_empty());
        assert!(labels("--{c}").is_empty());
        // Behind the query, on a line that is still empty.
        assert!(labels("--\n{c}").contains(&"SELECT".to_string()));
        // A KQL query in the same script keeps KQL completion.
        assert!(labels("--\nSELECT 1\n\nStormEvents | whe{c}").contains(&"where".to_string()));
    }

    #[test]
    fn tsql_is_out_of_reach_of_the_kql_rules() {
        let text = "--\nSELECT Stat FROM Storms\n\nStorms | take 1";
        let found = crate::kql::diagnostics(text, &schema());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].start, text.rfind("Storms").unwrap());
    }

    #[test]
    fn odd_names_are_bracketed() {
        assert_eq!(bracket("State"), "State");
        assert_eq!(bracket("Event Type"), "[Event Type]");
        assert_eq!(bracket("a]b"), "[a]]b]");
        assert_eq!(bracket("Order"), "[Order]");
    }
}

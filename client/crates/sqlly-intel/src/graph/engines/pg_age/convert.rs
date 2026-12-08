//! Apache AGE `cypher()` ↔ SQL/PGQ `GRAPH_TABLE` (feature 15, AGE side).
//!
//! [`age_to_pgq`] rewrites the first `cypher('g', $$ MATCH … RETURN … $$)
//! AS (…)` in a statement as `GRAPH_TABLE (g MATCH … COLUMNS (…)) AS g`,
//! keeping the AS-list column names so the rest of the statement still
//! reads; [`pgq_to_age`] goes the other way. Both handle one read-only
//! `MATCH [WHERE] RETURN [DISTINCT] … [ORDER BY] [SKIP] [LIMIT]` query and
//! refuse writes (`CREATE`, `MERGE`, `SET`, `DELETE`) and multi-part
//! queries (`WITH`, `UNWIND`, `OPTIONAL MATCH`, a second `MATCH`) with a
//! [`ConvertError`] naming the clause. What converts only approximately is
//! listed as [`ConvertWarning`]s for the UI to show beside the draft; the
//! user always reviews the result before running it.
//!
//! Patterns go through the shared AST (`parse_cypher_pattern` /
//! `render_pattern`), so labels, directions, quantifiers and property maps
//! convert exactly as the generic translator does; expressions get a light
//! token rewrite ([`cypher_expr_to_sql`], [`sql_expr_to_cypher`]).

use serde::Serialize;
use sqlly_lang::graph::PatternSyntax;
use sqlly_lang::graph::locate::{find_age_cypher_calls, find_graph_table_calls};
use sqlly_lang::graph::pattern::{
    ElementFiller, GraphPattern, Ident, LabelExpr, PathElement, Span, parse_cypher_pattern,
    render_pattern,
};
use sqlly_lang::graph::{PropertyGraph, TableRef};

use crate::graph::sqlgen::quote_ident;
use sqlly_lang::sqlmodel::Dialect;

/// The converted statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Converted {
    /// The whole statement with the call replaced.
    pub sql: String,
    /// The span of the input that was replaced (call plus its `AS …`).
    pub replaced: Span,
    /// What replaced it.
    pub replacement: String,
    pub warnings: Vec<ConvertWarning>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ConvertWarning {
    /// `RETURN n` of a whole vertex/edge: SQL/PGQ columns are properties,
    /// so the element's `id` property is used instead.
    ElementReturned(String),
    /// A query parameter (`$name`) was kept as written.
    ParameterKept(String),
    /// An operator or function with no direct equivalent, kept as written.
    ExpressionKept(String),
    /// An ORDER BY term that is not one of the returned columns.
    OrderByDropped(String),
    /// The pattern renderer could not express something exactly.
    Pattern(String),
    /// A label the target property graph does not have, kept as written.
    UnknownLabel(String),
    /// A pattern predicate (`NOT EXISTS((a)-[:L]->(b))`) that could not be
    /// rewritten without the target graph's edge tables; it was left out.
    PatternPredicate(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
pub enum ConvertError {
    #[error("no cypher() call found")]
    NoCypherCall,
    #[error("no GRAPH_TABLE call found")]
    NoGraphTable,
    #[error("the graph name is missing")]
    MissingGraphName,
    #[error("the query has no MATCH clause")]
    NoMatch,
    #[error("the query has no RETURN clause")]
    NoReturn,
    #[error("the query has no COLUMNS clause")]
    NoColumns,
    #[error("`{0}` cannot be converted")]
    UnsupportedClause(String),
    #[error("the pattern does not parse")]
    Pattern,
}

// ---------------------------------------------------------------------------
// Lexing helpers shared by both directions.

/// Byte classes of a Cypher/SQL text: `true` where the byte is code (not in
/// a string, quoted name or comment).
fn code_mask(text: &str) -> Vec<bool> {
    let b = text.as_bytes();
    let mut mask = vec![true; b.len()];
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let end = match c {
            b'\'' | b'"' | b'`' => {
                let mut j = i + 1;
                while j < b.len() && b[j] != c {
                    // A doubled quote (`'it''s'`) reads as two adjacent
                    // strings, which masks the same bytes.
                    if b[j] == b'\\' && c != b'`' {
                        j += 1;
                    }
                    j += 1;
                }
                (j + 1).min(b.len())
            }
            b'/' if b.get(i + 1) == Some(&b'/') => text[i..].find('\n').map_or(b.len(), |p| i + p),
            b'-' if b.get(i + 1) == Some(&b'-') && b.get(i + 2) != Some(&b'>') => {
                text[i..].find('\n').map_or(b.len(), |p| i + p)
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                text[i + 2..].find("*/").map_or(b.len(), |p| i + 2 + p + 2)
            }
            _ => {
                i += 1;
                continue;
            }
        };
        for m in &mut mask[i..end] {
            *m = false;
        }
        i = end;
    }
    mask
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Offsets of top-level (bracket depth 0, code) occurrences of `word`.
fn top_level_words(text: &str, mask: &[bool], words: &[&str]) -> Vec<(usize, String)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < b.len() {
        if !mask[i] {
            i += 1;
            continue;
        }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            c if depth == 0 && is_word(c) && (i == 0 || !is_word(b[i - 1])) => {
                let mut j = i;
                while j < b.len() && is_word(b[j]) {
                    j += 1;
                }
                let w = &text[i..j];
                if let Some(k) = words.iter().find(|k| k.eq_ignore_ascii_case(w)) {
                    out.push((i, k.to_ascii_uppercase()));
                }
                i = j;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// Split at top-level commas.
fn split_top_level(text: &str) -> Vec<String> {
    let mask = code_mask(text);
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for i in 0..b.len() {
        if !mask[i] {
            continue;
        }
        match b[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b',' if depth == 0 => {
                out.push(text[start..i].trim().to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = text[start..].trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    out
}

/// `expr AS alias` → (expr, Some(alias)), at top level only.
fn split_alias(item: &str) -> (String, Option<String>) {
    let mask = code_mask(item);
    if let Some((pos, _)) = top_level_words(item, &mask, &["as"]).last() {
        let alias = item[pos + 2..].trim();
        if !alias.is_empty() {
            return (item[..*pos].trim().to_string(), Some(unquote_name(alias)));
        }
    }
    (item.trim().to_string(), None)
}

fn unquote_name(s: &str) -> String {
    let t = s.trim();
    for q in ['"', '`'] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return t[1..t.len() - 1].to_string();
        }
    }
    t.to_string()
}

fn pg_ident(name: &str) -> String {
    quote_ident(Some(Dialect::Postgres), name)
}

/// A column alias from an expression: `a.name` → `a_name`, `n` → `n`.
fn derive_alias(expr: &str, n: usize) -> String {
    let s: String = expr
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    let s = s.trim_matches('_').to_string();
    let mut collapsed = String::with_capacity(s.len());
    for c in s.chars() {
        if !(c == '_' && collapsed.ends_with('_')) {
            collapsed.push(c);
        }
    }
    if collapsed.is_empty() || collapsed.starts_with(|c: char| c.is_ascii_digit()) {
        format!("col{}", n + 1)
    } else {
        collapsed.to_ascii_lowercase()
    }
}

// ---------------------------------------------------------------------------
// Expression rewriting.

fn cypher_string_to_sql(lit: &str) -> String {
    // `lit` includes its quotes.
    let inner = &lit[1..lit.len().saturating_sub(1).max(1)];
    let mut out = String::from("'");
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('\'') => out.push_str("''"),
                Some(other) => out.push(other),
                None => {}
            },
            '\'' => out.push_str("''"),
            other => out.push(other),
        }
    }
    out.push('\'');
    out
}

fn sql_string_to_cypher(lit: &str) -> String {
    let inner = &lit[1..lit.len().saturating_sub(1).max(1)];
    let unescaped = inner.replace("''", "'");
    format!("'{}'", unescaped.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

const CYPHER_TO_SQL_FUNCTIONS: &[(&str, &str)] = &[
    ("tolower", "lower"),
    ("toupper", "upper"),
    ("trim", "trim"),
    ("ltrim", "ltrim"),
    ("rtrim", "rtrim"),
    ("abs", "abs"),
    ("ceil", "ceil"),
    ("floor", "floor"),
    ("round", "round"),
    ("sqrt", "sqrt"),
    ("coalesce", "coalesce"),
    ("count", "count"),
    ("sum", "sum"),
    ("avg", "avg"),
    ("min", "min"),
    ("max", "max"),
    ("collect", "array_agg"),
    ("substring", "substr"),
    ("replace", "replace"),
    ("reverse", "reverse"),
    ("left", "left"),
    ("right", "right"),
];

/// Rewrite a Cypher expression as PostgreSQL SQL: string literals to
/// single-quoted SQL strings, backtick names to double quotes, `=~` to `~`,
/// `STARTS WITH` / `ENDS WITH` / `CONTAINS` with a literal to `LIKE`,
/// `IN [ … ]` to `IN ( … )`, and common functions to their SQL names.
pub fn cypher_expr_to_sql(expr: &str, warnings: &mut Vec<ConvertWarning>) -> String {
    let b = expr.as_bytes();
    let mut out = String::with_capacity(expr.len() + 8);
    let mut i = 0;
    // Stack of open brackets: true when a `[` was turned into `(`.
    let mut brackets: Vec<bool> = Vec::new();
    let mut last_word = String::new();
    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' | b'"' => {
                let mut j = i + 1;
                while j < b.len() && b[j] != c {
                    j += if b[j] == b'\\' { 2 } else { 1 };
                }
                let end = (j + 1).min(b.len());
                out.push_str(&cypher_string_to_sql(&expr[i..end]));
                i = end;
                last_word.clear();
            }
            b'`' => {
                let end = expr[i + 1..].find('`').map_or(b.len(), |p| i + 1 + p + 1);
                let name = expr[i + 1..end.saturating_sub(1).max(i + 1)].to_string();
                out.push_str(&format!("\"{}\"", name.replace('"', "\"\"")));
                i = end;
                last_word.clear();
            }
            b'=' if b.get(i + 1) == Some(&b'~') => {
                out.push('~');
                i += 2;
            }
            b'$' if b.get(i + 1).is_some_and(|n| is_word(*n)) => {
                let mut j = i + 1;
                while j < b.len() && is_word(b[j]) {
                    j += 1;
                }
                warnings.push(ConvertWarning::ParameterKept(expr[i..j].to_string()));
                out.push_str(&expr[i..j]);
                i = j;
            }
            b'[' => {
                let after_in = last_word.eq_ignore_ascii_case("in");
                brackets.push(after_in);
                out.push(if after_in { '(' } else { '[' });
                i += 1;
            }
            b']' => {
                let was_in = brackets.pop().unwrap_or(false);
                out.push(if was_in { ')' } else { ']' });
                i += 1;
            }
            _ if is_word(c) && (i == 0 || !is_word(b[i - 1])) => {
                let mut j = i;
                while j < b.len() && is_word(b[j]) {
                    j += 1;
                }
                let word = &expr[i..j];
                let lower = word.to_ascii_lowercase();
                let after_dot = i > 0 && b[i - 1] == b'.';
                let rest = &expr[j..];
                let next_word = |s: &str| -> Option<(String, usize)> {
                    let t = s.trim_start();
                    let skip = s.len() - t.len();
                    let n = t.bytes().take_while(|x| is_word(*x)).count();
                    (n > 0).then(|| (t[..n].to_ascii_lowercase(), skip + n))
                };
                // STARTS WITH / ENDS WITH / CONTAINS followed by a literal.
                let like = match lower.as_str() {
                    "starts" | "ends" if !after_dot => match next_word(rest) {
                        Some((w, n)) if w == "with" => Some((lower.clone(), j + n)),
                        _ => None,
                    },
                    "contains" if !after_dot => Some((lower.clone(), j)),
                    _ => None,
                };
                if let Some((op, operand_at)) = like {
                    let t = expr[operand_at..].trim_start();
                    let at = expr.len() - t.len();
                    let q = t.as_bytes().first().copied();
                    if matches!(q, Some(b'\'') | Some(b'"')) {
                        let qc = q.unwrap_or(b'\'');
                        let tb = t.as_bytes();
                        let mut k = 1;
                        while k < tb.len() && tb[k] != qc {
                            k += if tb[k] == b'\\' { 2 } else { 1 };
                        }
                        let end = (k + 1).min(tb.len());
                        let sql = cypher_string_to_sql(&t[..end]);
                        let body = like_escape(&sql[1..sql.len() - 1]);
                        let pattern = match op.as_str() {
                            "starts" => format!("'{body}%'"),
                            "ends" => format!("'%{body}'"),
                            _ => format!("'%{body}%'"),
                        };
                        out.push_str("LIKE ");
                        out.push_str(&pattern);
                        i = at + end;
                        last_word.clear();
                        continue;
                    }
                    warnings.push(ConvertWarning::ExpressionKept(
                        expr[i..operand_at].trim().to_string(),
                    ));
                }
                let is_call = rest.trim_start().starts_with('(');
                if is_call && !after_dot {
                    match CYPHER_TO_SQL_FUNCTIONS.iter().find(|(c, _)| *c == lower) {
                        Some((_, sql)) => out.push_str(sql),
                        None => {
                            warnings.push(ConvertWarning::ExpressionKept(format!("{word}()")));
                            out.push_str(word);
                        }
                    }
                } else if lower == "xor" && !after_dot {
                    warnings.push(ConvertWarning::ExpressionKept(word.to_string()));
                    out.push_str(word);
                } else {
                    out.push_str(word);
                }
                last_word = lower;
                i = j;
            }
            _ => {
                if !c.is_ascii_whitespace() {
                    last_word.clear();
                }
                // Copy whole UTF-8 sequences.
                let mut j = i + 1;
                while j < b.len() && !expr.is_char_boundary(j) {
                    j += 1;
                }
                out.push_str(&expr[i..j]);
                i = j;
            }
        }
    }
    out
}

/// Rewrite a PostgreSQL SQL expression as Cypher: SQL strings to Cypher
/// strings, `"name"` to backticks, `||` to `+`, `IN ( … )` to `IN [ … ]`.
/// `LIKE`, `ILIKE` and `::` casts are kept and reported.
pub fn sql_expr_to_cypher(expr: &str, warnings: &mut Vec<ConvertWarning>) -> String {
    let b = expr.as_bytes();
    let mut out = String::with_capacity(expr.len());
    let mut i = 0;
    let mut parens: Vec<bool> = Vec::new();
    let mut last_word = String::new();
    while i < b.len() {
        let c = b[i];
        match c {
            b'\'' => {
                let mut j = i + 1;
                while j < b.len() {
                    if b[j] == b'\'' {
                        if b.get(j + 1) == Some(&b'\'') {
                            j += 2;
                            continue;
                        }
                        break;
                    }
                    j += 1;
                }
                let end = (j + 1).min(b.len());
                out.push_str(&sql_string_to_cypher(&expr[i..end]));
                i = end;
                last_word.clear();
            }
            b'"' => {
                let end = expr[i + 1..].find('"').map_or(b.len(), |p| i + 1 + p + 1);
                let name = &expr[i + 1..end.saturating_sub(1).max(i + 1)];
                if name.bytes().all(is_word) && !name.is_empty() {
                    out.push_str(name);
                } else {
                    out.push_str(&format!("`{}`", name.replace('`', "``")));
                }
                i = end;
                last_word.clear();
            }
            b'|' if b.get(i + 1) == Some(&b'|') => {
                out.push('+');
                i += 2;
            }
            b':' if b.get(i + 1) == Some(&b':') => {
                warnings.push(ConvertWarning::ExpressionKept("::".into()));
                out.push_str("::");
                i += 2;
            }
            b'(' => {
                let after_in = last_word == "in";
                parens.push(after_in);
                out.push(if after_in { '[' } else { '(' });
                i += 1;
                last_word.clear();
            }
            b')' => {
                out.push(if parens.pop().unwrap_or(false) {
                    ']'
                } else {
                    ')'
                });
                i += 1;
            }
            _ if is_word(c) && (i == 0 || !is_word(b[i - 1])) => {
                let mut j = i;
                while j < b.len() && is_word(b[j]) {
                    j += 1;
                }
                let word = &expr[i..j];
                let lower = word.to_ascii_lowercase();
                if matches!(lower.as_str(), "like" | "ilike" | "similar") {
                    warnings.push(ConvertWarning::ExpressionKept(word.to_string()));
                }
                let is_call = expr[j..].trim_start().starts_with('(');
                match (is_call, lower.as_str()) {
                    (true, "lower") => out.push_str("toLower"),
                    (true, "upper") => out.push_str("toUpper"),
                    (true, "array_agg") => out.push_str("collect"),
                    _ => out.push_str(word),
                }
                last_word = lower;
                i = j;
            }
            _ => {
                if !c.is_ascii_whitespace() {
                    last_word.clear();
                }
                let mut j = i + 1;
                while j < b.len() && !expr.is_char_boundary(j) {
                    j += 1;
                }
                out.push_str(&expr[i..j]);
                i = j;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// AGE → SQL/PGQ.

/// The `AS [alias] (col type, …)` after a `cypher()` call: (end offset,
/// table alias, column names).
fn age_column_list(sql: &str, after: usize) -> (usize, Option<String>, Vec<String>) {
    let rest = &sql[after..];
    let t = rest.trim_start();
    let mut at = after + (rest.len() - t.len());
    if !(t.len() >= 2
        && t.as_bytes()[..2].eq_ignore_ascii_case(b"as")
        && !t.as_bytes().get(2).is_some_and(|c| is_word(*c)))
    {
        return (after, None, Vec::new());
    }
    at += 2;
    let rest = &sql[at..];
    let t = rest.trim_start();
    at += rest.len() - t.len();
    let mut alias = None;
    let n = t.bytes().take_while(|c| is_word(*c) || *c == b'"').count();
    if n > 0 {
        alias = Some(unquote_name(&t[..n]));
        at += n;
    }
    let rest = &sql[at..];
    let t = rest.trim_start();
    if !t.starts_with('(') {
        return (at, alias, Vec::new());
    }
    let open = at + (rest.len() - t.len());
    let mut depth = 0;
    let mut close = sql.len();
    for (k, c) in sql[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    close = open + k;
                    break;
                }
            }
            _ => {}
        }
    }
    let cols = split_top_level(&sql[open + 1..close.min(sql.len())])
        .iter()
        .filter_map(|c| c.split_whitespace().next().map(unquote_name))
        .collect();
    ((close + 1).min(sql.len()), alias, cols)
}

/// Visit every element filler of a pattern, telling the visitor whether it
/// is an edge.
fn for_each_filler(pattern: &mut GraphPattern, f: &mut dyn FnMut(&mut ElementFiller, bool)) {
    fn walk(els: &mut [PathElement], f: &mut dyn FnMut(&mut ElementFiller, bool)) {
        for el in els {
            match el {
                PathElement::Vertex(v) => f(&mut v.filler, false),
                PathElement::Edge(e) => f(&mut e.filler, true),
                PathElement::Group(g) => {
                    for alt in &mut g.alternatives {
                        walk(alt, f);
                    }
                }
            }
        }
    }
    for path in &mut pattern.paths {
        walk(&mut path.elements, f);
    }
}

/// Give anonymous elements that carry a property map a variable, so the
/// map can become an element WHERE in SQL/PGQ.
fn name_anonymous(pattern: &mut GraphPattern) {
    let mut taken: Vec<String> = pattern
        .variables()
        .iter()
        .map(|d| d.name.to_ascii_lowercase())
        .collect();
    let mut n = 0;
    for_each_filler(pattern, &mut |filler, _| {
        if filler.variable.is_none() && !filler.properties.is_empty() {
            let name = loop {
                n += 1;
                let name = format!("_e{n}");
                if !taken.contains(&name) {
                    break name;
                }
            };
            taken.push(name.clone());
            filler.variable = Some(Ident::new(&name));
        }
    });
}

fn rename_labels(expr: &mut LabelExpr, names: &[&str], unknown: &mut Vec<String>) {
    match expr {
        LabelExpr::Label(id) => match names.iter().find(|n| n.eq_ignore_ascii_case(&id.name)) {
            Some(n) => id.name = (*n).to_string(),
            None => unknown.push(id.name.clone()),
        },
        LabelExpr::Wildcard(_) => {}
        LabelExpr::Not(e) => rename_labels(e, names, unknown),
        LabelExpr::And(v) | LabelExpr::Or(v) => {
            for e in v {
                rename_labels(e, names, unknown);
            }
        }
    }
}

/// Spell every label the way the target property graph does (Cypher
/// `KNOWS` → `Knows`), reporting labels the graph does not have.
fn map_labels(
    pattern: &mut GraphPattern,
    graph: &PropertyGraph,
    warnings: &mut Vec<ConvertWarning>,
) {
    let vertex = graph.vertex_labels();
    let edge = graph.edge_labels();
    let mut unknown = Vec::new();
    for_each_filler(pattern, &mut |filler, is_edge| {
        if let Some(slot) = filler.label.as_mut()
            && let Some(expr) = slot.expr.as_mut()
        {
            rename_labels(expr, if is_edge { &edge } else { &vertex }, &mut unknown);
        }
    });
    warnings.extend(unknown.into_iter().map(ConvertWarning::UnknownLabel));
}

const AGGREGATES: &[&str] = &["count", "sum", "avg", "min", "max", "collect"];

/// `count(x.p)` → Some(("count", "x.p")).
fn aggregate_call(expr: &str) -> Option<(String, String)> {
    let open = expr.find('(')?;
    let name = expr[..open].trim().to_ascii_lowercase();
    if !AGGREGATES.contains(&name.as_str()) || !expr.trim_end().ends_with(')') {
        return None;
    }
    let arg = expr[open + 1..expr.trim_end().len() - 1].trim().to_string();
    Some((name, arg))
}

/// What the converter knows about the pattern's variables.
struct Vars<'a> {
    /// (variable, single label, is edge)
    decls: Vec<(String, Option<String>, bool)>,
    graph: Option<&'a PropertyGraph>,
}

impl Vars<'_> {
    fn is_var(&self, name: &str) -> bool {
        self.decls.iter().any(|(v, _, _)| v == name)
    }

    /// The key columns of a vertex/edge variable's element table, when the
    /// target graph is known and the variable has one label on one table.
    fn key(&self, name: &str) -> Option<Vec<String>> {
        let (_, label, is_edge) = self.decls.iter().find(|(v, _, _)| v == name)?;
        let g = self.graph?;
        let label = label.as_deref()?;
        if *is_edge {
            match g.edge_tables_with_label(label)[..] {
                [e] if !e.key.is_empty() => Some(e.key.clone()),
                _ => None,
            }
        } else {
            match g.vertex_tables_with_label(label)[..] {
                [v] if !v.key.is_empty() => Some(v.key.clone()),
                _ => None,
            }
        }
    }

    /// `v.key` for a bare element variable (the first key column; the
    /// element's `id` when the graph is unknown, with a warning).
    fn element_ref(&self, name: &str, warnings: &mut Vec<ConvertWarning>) -> String {
        match self.key(name).as_deref() {
            Some([k]) => format!("{}.{}", pg_ident(name), pg_ident(k)),
            Some(keys) => {
                warnings.push(ConvertWarning::ElementReturned(name.to_string()));
                format!("{}.{}", pg_ident(name), pg_ident(&keys[0]))
            }
            None => {
                warnings.push(ConvertWarning::ElementReturned(name.to_string()));
                format!("{}.id", pg_ident(name))
            }
        }
    }
}

/// One RETURN expression as a COLUMNS expression.
fn element_column(expr: &str, vars: &Vars<'_>, warnings: &mut Vec<ConvertWarning>) -> String {
    let e = expr.trim();
    if vars.is_var(e) {
        return vars.element_ref(e, warnings);
    }
    cypher_expr_to_sql(e, warnings)
}

/// A `NOT EXISTS((a)-[:L]->(b))` / `NOT (a)-[:L]->(b)` conjunct: (negated,
/// source var, edge label, destination var).
fn pattern_predicate(conjunct: &str) -> Option<(bool, String, Option<String>, String)> {
    let mut t = conjunct.trim();
    let mut negated = false;
    if t.len() > 3 && t.as_bytes()[..3].eq_ignore_ascii_case(b"not") && !is_word(t.as_bytes()[3]) {
        negated = true;
        t = t[3..].trim_start();
    }
    if t.len() > 6 && t.as_bytes()[..6].eq_ignore_ascii_case(b"exists") {
        t = t[6..].trim_start();
        if t.starts_with('(') && t.ends_with(')') {
            t = t[1..t.len() - 1].trim();
        }
    }
    if !t.starts_with('(') {
        return None;
    }
    let parsed = parse_cypher_pattern(t);
    if !parsed.is_ok() || !t[parsed.end.min(t.len())..].trim().is_empty() {
        return None;
    }
    if parsed.pattern.paths.len() != 1 {
        return None;
    }
    let hops = parsed.pattern.hops();
    let [hop] = &hops[..] else {
        return None;
    };
    let (src, dst) = hop.oriented();
    let var = |v: Option<&sqlly_lang::graph::pattern::VertexPattern>| {
        v.and_then(|v| v.filler.variable.as_ref().map(|i| i.name.clone()))
    };
    let label = hop
        .edge
        .filler
        .label_expr()
        .and_then(|l| l.single())
        .map(str::to_string);
    if hop.edge.quantifier.is_some() {
        return None;
    }
    Some((negated, var(src)?, label, var(dst)?))
}

fn table_sql(t: &TableRef) -> String {
    match &t.schema {
        Some(s) => format!("{}.{}", pg_ident(s), pg_ident(&t.name)),
        None => pg_ident(&t.name),
    }
}

/// Rewrite the first AGE `cypher()` call in `sql` as SQL/PGQ, without
/// knowing the target property graph: labels keep the Cypher spelling and
/// whole elements become their `id`.
pub fn age_to_pgq(sql: &str) -> Result<Converted, ConvertError> {
    age_to_pgq_for(sql, None)
}

/// [`age_to_pgq`] against a known SQL/PGQ property graph: labels are
/// matched case-insensitively and spelled as the graph does, element
/// comparisons and whole-element returns use the element table's key, and
/// one-hop pattern predicates (`NOT EXISTS((a)-[:L]->(b))`) become
/// `NOT EXISTS` over the edge table outside `GRAPH_TABLE`.
pub fn age_to_pgq_for(sql: &str, graph: Option<&PropertyGraph>) -> Result<Converted, ConvertError> {
    let call = find_age_cypher_calls(sql)
        .into_iter()
        .next()
        .ok_or(ConvertError::NoCypherCall)?;
    let (age_graph, _) = call
        .graph_name
        .clone()
        .ok_or(ConvertError::MissingGraphName)?;
    let body = call.query_span.slice(sql);
    let (list_end, table_alias, as_columns) = age_column_list(sql, call.span.end);

    let mask = code_mask(body);
    let clauses = top_level_words(
        body,
        &mask,
        &[
            "match", "optional", "where", "return", "order", "skip", "limit", "with", "unwind",
            "create", "merge", "set", "delete", "detach", "remove", "call", "union", "foreach",
        ],
    );
    let mut match_at = None;
    let mut where_at: Option<usize> = None;
    let mut with_at = None;
    let mut return_at = None;
    let mut order_at = None;
    let mut skip_at = None;
    let mut limit_at = None;
    for (pos, word) in &clauses {
        // `STARTS WITH` / `ENDS WITH` are operators, not the WITH clause.
        let before = body[..*pos].trim_end().to_ascii_lowercase();
        if word == "WITH" && (before.ends_with("starts") || before.ends_with("ends")) {
            continue;
        }
        match word.as_str() {
            "MATCH" if match_at.is_none() && with_at.is_none() && return_at.is_none() => {
                match_at = Some(*pos)
            }
            "WHERE" if with_at.is_none() && return_at.is_none() && where_at.is_none() => {
                where_at = Some(*pos)
            }
            // A projection-only WITH right before RETURN (AGE needs it to
            // ORDER BY an aggregate).
            "WITH" if match_at.is_some() && with_at.is_none() && return_at.is_none() => {
                with_at = Some(*pos)
            }
            "RETURN" if return_at.is_none() => return_at = Some(*pos),
            "ORDER" if return_at.is_some() && order_at.is_none() => order_at = Some(*pos),
            "SKIP" if return_at.is_some() && skip_at.is_none() => skip_at = Some(*pos),
            "LIMIT" if return_at.is_some() && limit_at.is_none() => limit_at = Some(*pos),
            other => return Err(ConvertError::UnsupportedClause(other.to_string())),
        }
    }
    let match_at = match_at.ok_or(ConvertError::NoMatch)?;
    let return_at = return_at.ok_or(ConvertError::NoReturn)?;
    if match_at > return_at {
        return Err(ConvertError::NoMatch);
    }
    let pattern_end = where_at.or(with_at).unwrap_or(return_at);
    // `WHERE … MATCH …` (a WHERE before the MATCH) has no pattern between.
    if pattern_end < match_at + 5 {
        return Err(ConvertError::Pattern);
    }

    let mut warnings = Vec::new();
    // The top-level WHERE is split off here rather than left to the
    // pattern parser, which stops at `WITH` inside `STARTS WITH`.
    let pattern_text = &body[match_at + 5..pattern_end];
    let mut parsed = parse_cypher_pattern(pattern_text);
    if !parsed.is_ok()
        || parsed.pattern.paths.is_empty()
        || !pattern_text[parsed.end.min(pattern_text.len())..]
            .trim()
            .is_empty()
    {
        return Err(ConvertError::Pattern);
    }
    name_anonymous(&mut parsed.pattern);
    if let Some(g) = graph {
        map_labels(&mut parsed.pattern, g, &mut warnings);
    }
    let vars = Vars {
        decls: parsed
            .pattern
            .variables()
            .iter()
            .map(|d| {
                (
                    d.name.clone(),
                    (d.labels.len() == 1).then(|| d.labels[0].clone()),
                    d.kind == sqlly_lang::graph::pattern::VariableKind::Edge,
                )
            })
            .collect(),
        graph,
    };

    // WHERE: element comparisons and pattern predicates need rewriting.
    let mut hidden: Vec<String> = Vec::new(); // extra COLUMNS entries
    let mut outer_where: Vec<String> = Vec::new();
    if let Some(w) = where_at {
        let text = body[w + 5..with_at.unwrap_or(return_at)].trim();
        if text.is_empty() {
            return Err(ConvertError::Pattern);
        }
        let mut kept = Vec::new();
        for conjunct in split_conjuncts(text) {
            if let Some((negated, a, label, b)) = pattern_predicate(&conjunct) {
                match pattern_predicate_sql(
                    graph,
                    &vars,
                    negated,
                    &a,
                    label.as_deref(),
                    &b,
                    &mut hidden,
                ) {
                    Some(p) => outer_where.push(p),
                    None => warnings.push(ConvertWarning::PatternPredicate(conjunct.clone())),
                }
                continue;
            }
            if let Some((l, op, r)) = element_comparison(&conjunct, &vars) {
                kept.push(format!(
                    "{} {op} {}",
                    vars.element_ref(&l, &mut warnings),
                    vars.element_ref(&r, &mut warnings)
                ));
                continue;
            }
            kept.push(conjunct);
        }
        if !kept.is_empty() {
            parsed.pattern.where_clause = Some(sqlly_lang::graph::pattern::Snippet {
                text: kept.join(" AND "),
                span: Span::default(),
            });
        }
    }
    let rendered = render_pattern(&parsed.pattern, PatternSyntax::SqlPgq);
    warnings.extend(
        rendered
            .warnings
            .iter()
            .map(|w| ConvertWarning::Pattern(format!("{w:?}"))),
    );
    let pattern_sql = cypher_expr_to_sql(&rendered.text, &mut warnings);

    // RETURN [DISTINCT] items, or the WITH items it names.
    let return_end = [order_at, skip_at, limit_at]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(body.len());
    let strip_distinct = |t: &str| -> (bool, String) {
        let t = t.trim();
        let d = t.len() >= 8
            && t.as_bytes()[..8].eq_ignore_ascii_case(b"distinct")
            && !t.as_bytes().get(8).is_some_and(|c| is_word(*c));
        (
            d,
            if d {
                t[8..].trim().to_string()
            } else {
                t.to_string()
            },
        )
    };
    let (ret_distinct, ret) = strip_distinct(&body[return_at + 6..return_end]);
    let mut distinct = ret_distinct;
    let mut items = split_top_level(&ret);
    if let Some(wa) = with_at {
        let (with_distinct, with_text) = strip_distinct(&body[wa + 4..return_at]);
        distinct |= with_distinct;
        let with_items = split_top_level(&with_text);
        let named: Vec<(String, String)> = with_items
            .iter()
            .map(|i| {
                let (e, a) = split_alias(i);
                let a = a.unwrap_or_else(|| e.clone());
                (e, a)
            })
            .collect();
        if items.len() == 1 && items[0] == "*" {
            items = with_items;
        } else {
            let mut picked = Vec::new();
            for item in &items {
                let (e, alias) = split_alias(item);
                let Some((we, wa)) = named.iter().find(|(_, a)| *a == e) else {
                    return Err(ConvertError::UnsupportedClause("WITH".into()));
                };
                picked.push(format!("{we} AS {}", alias.unwrap_or_else(|| wa.clone())));
            }
            items = picked;
        }
    }
    if items.is_empty() {
        return Err(ConvertError::NoReturn);
    }
    let use_as_list = as_columns.len() == items.len();
    let mut columns: Vec<String> = Vec::new(); // inner COLUMNS entries
    let mut outer: Vec<String> = Vec::new(); // outer select list
    let mut group_by: Vec<String> = Vec::new();
    let mut aliases: Vec<(String, String)> = Vec::new(); // (cypher expr, alias)
    let mut has_aggregate = false;
    for (n, item) in items.iter().enumerate() {
        let (expr, explicit) = split_alias(item);
        let alias = explicit
            .clone()
            .or_else(|| use_as_list.then(|| as_columns[n].clone()))
            .unwrap_or_else(|| derive_alias(&expr, n));
        aliases.push((expr.clone(), alias.clone()));
        if let Some((agg, arg)) = aggregate_call(&expr) {
            has_aggregate = true;
            let sql_fn = CYPHER_TO_SQL_FUNCTIONS
                .iter()
                .find(|(c, _)| *c == agg)
                .map_or(agg.as_str(), |(_, s)| s);
            let arg_trim = arg.trim();
            if arg_trim == "*" {
                outer.push(format!("{sql_fn}(*) AS {}", pg_ident(&alias)));
            } else {
                let distinct_arg = arg_trim.len() > 9
                    && arg_trim.as_bytes()[..9].eq_ignore_ascii_case(b"distinct ");
                let inner_expr = if distinct_arg {
                    arg_trim[9..].trim()
                } else {
                    arg_trim
                };
                let inner_alias = format!("{alias}_arg");
                columns.push(format!(
                    "{} AS {}",
                    element_column(inner_expr, &vars, &mut warnings),
                    pg_ident(&inner_alias)
                ));
                outer.push(format!(
                    "{sql_fn}({}{}) AS {}",
                    if distinct_arg { "DISTINCT " } else { "" },
                    pg_ident(&inner_alias),
                    pg_ident(&alias)
                ));
            }
            continue;
        }
        columns.push(format!(
            "{} AS {}",
            element_column(&expr, &vars, &mut warnings),
            pg_ident(&alias)
        ));
        outer.push(pg_ident(&alias));
        group_by.push(pg_ident(&alias));
    }
    columns.extend(hidden);
    if columns.is_empty() {
        // Only count(*): COLUMNS needs at least one entry.
        let v = vars
            .decls
            .first()
            .map(|d| d.0.clone())
            .unwrap_or_else(|| "n".into());
        columns.push(format!("{} AS _row", vars.element_ref(&v, &mut Vec::new())));
    }

    // ORDER BY / SKIP / LIMIT.
    let mut order_sql = Vec::new();
    if let Some(o) = order_at {
        let end = [skip_at, limit_at]
            .into_iter()
            .flatten()
            .filter(|p| *p > o)
            .min()
            .unwrap_or(body.len());
        let text = body[o + 5..end].trim();
        let text = match text.get(..2) {
            Some(by) if by.eq_ignore_ascii_case("by") => &text[2..],
            _ => text,
        };
        for term in split_top_level(text) {
            let mut parts = term.rsplitn(2, char::is_whitespace);
            let last = parts.next().unwrap_or("");
            let (expr, dir) =
                if last.eq_ignore_ascii_case("desc") || last.eq_ignore_ascii_case("asc") {
                    (
                        parts.next().unwrap_or("").trim().to_string(),
                        format!(" {}", last.to_ascii_uppercase()),
                    )
                } else {
                    (term.trim().to_string(), String::new())
                };
            let norm = |s: &str| {
                s.split_whitespace()
                    .collect::<String>()
                    .to_ascii_lowercase()
            };
            match aliases
                .iter()
                .find(|(e, a)| norm(e) == norm(&expr) || norm(a) == norm(&expr))
            {
                Some((_, a)) => order_sql.push(format!("{}{dir}", pg_ident(a))),
                None => warnings.push(ConvertWarning::OrderByDropped(expr)),
            }
        }
    }
    let number_after = |at: Option<usize>, kw: usize| -> Option<String> {
        let at = at?;
        let end = [order_at, skip_at, limit_at]
            .into_iter()
            .flatten()
            .filter(|p| *p > at)
            .min()
            .unwrap_or(body.len());
        let v = body[at + kw..end].trim();
        (!v.is_empty()).then(|| cypher_expr_to_sql(v, &mut Vec::new()))
    };
    let skip = number_after(skip_at, 4);
    let limit = number_after(limit_at, 5);

    let graph_name = match graph {
        Some(g) => match &g.schema {
            Some(s) => format!("{}.{}", pg_ident(s), pg_ident(&g.name)),
            None => pg_ident(&g.name),
        },
        None => pg_ident(&age_graph),
    };
    let graph_table = format!(
        "GRAPH_TABLE ({graph_name}\n    MATCH {pattern_sql}\n    COLUMNS ({})\n)",
        columns.join(", ")
    );
    let needs_subquery = distinct
        || has_aggregate
        || !order_sql.is_empty()
        || skip.is_some()
        || limit.is_some()
        || !outer_where.is_empty();
    let alias = table_alias.unwrap_or_else(|| "g".to_string());
    let replacement = if needs_subquery {
        let mut q = format!(
            "(SELECT {}{} FROM {graph_table} AS {}",
            if distinct { "DISTINCT " } else { "" },
            outer.join(", "),
            pg_ident(&format!("{alias}_inner"))
        );
        if !outer_where.is_empty() {
            q.push_str(&format!(" WHERE {}", outer_where.join(" AND ")));
        }
        if has_aggregate && !group_by.is_empty() {
            q.push_str(&format!(" GROUP BY {}", group_by.join(", ")));
        }
        if !order_sql.is_empty() {
            q.push_str(&format!(" ORDER BY {}", order_sql.join(", ")));
        }
        if let Some(l) = &limit {
            q.push_str(&format!(" LIMIT {l}"));
        }
        if let Some(s) = &skip {
            q.push_str(&format!(" OFFSET {s}"));
        }
        q.push_str(&format!(") AS {}", pg_ident(&alias)));
        q
    } else {
        format!("{graph_table} AS {}", pg_ident(&alias))
    };
    // `ag_catalog.cypher(` → the schema qualifier goes too.
    let mut start = call.span.start;
    let prefix = "ag_catalog.";
    if start >= prefix.len()
        && sql
            .get(start - prefix.len()..start)
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
    {
        start -= prefix.len();
    }
    let replaced = Span::new(start, list_end.max(call.span.end));
    let mut sql_out = String::with_capacity(sql.len() + replacement.len());
    sql_out.push_str(&sql[..replaced.start]);
    sql_out.push_str(&replacement);
    sql_out.push_str(&sql[replaced.end..]);
    dedup(&mut warnings);
    Ok(Converted {
        sql: sql_out,
        replaced,
        replacement,
        warnings,
    })
}

/// Split a WHERE at top-level ANDs.
fn split_conjuncts(text: &str) -> Vec<String> {
    let mask = code_mask(text);
    let mut out = Vec::new();
    let mut start = 0;
    for (pos, _) in top_level_words(text, &mask, &["and"]) {
        out.push(text[start..pos].trim().to_string());
        start = pos + 3;
    }
    out.push(text[start..].trim().to_string());
    out.retain(|c| !c.is_empty());
    out
}

/// `a <> b` / `a = b` between two element variables.
fn element_comparison(conjunct: &str, vars: &Vars<'_>) -> Option<(String, &'static str, String)> {
    for op in ["<>", "="] {
        if let Some((l, r)) = conjunct.split_once(op) {
            let (l, r) = (l.trim(), r.trim());
            if vars.is_var(l) && vars.is_var(r) {
                return Some((l.to_string(), op, r.to_string()));
            }
        }
    }
    None
}

/// `[NOT] EXISTS (SELECT 1 FROM edge AS x WHERE x.src = g.a_key AND …)`
/// for a one-hop pattern predicate, adding the endpoint keys it needs to
/// `hidden` COLUMNS. `None` without a graph or when the edge label is not
/// on exactly one edge table with one connection.
fn pattern_predicate_sql(
    graph: Option<&PropertyGraph>,
    vars: &Vars<'_>,
    negated: bool,
    a: &str,
    label: Option<&str>,
    b: &str,
    hidden: &mut Vec<String>,
) -> Option<String> {
    let g = graph?;
    let label = label?;
    let [edge] = g.edge_tables_with_label(label)[..] else {
        return None;
    };
    let [conn] = &edge.connections[..] else {
        return None;
    };
    let a_key = vars.key(a)?;
    let b_key = vars.key(b)?;
    let src_cols = &conn.source.edge_columns;
    let dst_cols = &conn.destination.edge_columns;
    if src_cols.len() != a_key.len() || dst_cols.len() != b_key.len() || src_cols.is_empty() {
        return None;
    }
    let mut conds = Vec::new();
    for (var, key, cols) in [(a, &a_key, src_cols), (b, &b_key, dst_cols)] {
        for (k, c) in key.iter().zip(cols) {
            let hidden_alias = format!("_{var}_{k}");
            let entry = format!(
                "{}.{} AS {}",
                pg_ident(var),
                pg_ident(k),
                pg_ident(&hidden_alias)
            );
            if !hidden.contains(&entry) {
                hidden.push(entry);
            }
            conds.push(format!("x.{} = {}", pg_ident(c), pg_ident(&hidden_alias)));
        }
    }
    Some(format!(
        "{}EXISTS (SELECT 1 FROM {} AS x WHERE {})",
        if negated { "NOT " } else { "" },
        table_sql(&edge.table),
        conds.join(" AND ")
    ))
}

fn dedup(w: &mut Vec<ConvertWarning>) {
    let mut seen = Vec::new();
    w.retain(|x| {
        if seen.contains(x) {
            false
        } else {
            seen.push(x.clone());
            true
        }
    });
}

// ---------------------------------------------------------------------------
// SQL/PGQ → AGE.

/// Rewrite the first `GRAPH_TABLE` call in `sql` as an AGE `cypher()` call.
pub fn pgq_to_age(sql: &str) -> Result<Converted, ConvertError> {
    let call = find_graph_table_calls(sql)
        .into_iter()
        .next()
        .ok_or(ConvertError::NoGraphTable)?;
    let (graph, _) = call
        .graph_name
        .clone()
        .ok_or(ConvertError::MissingGraphName)?;
    if call.match_span.is_none() {
        return Err(ConvertError::NoMatch);
    }
    if !call.pattern.is_ok() || call.pattern.pattern.paths.is_empty() {
        return Err(ConvertError::Pattern);
    }
    let columns_span = call.columns_span.ok_or(ConvertError::NoColumns)?;
    let mut warnings = Vec::new();
    let rendered = render_pattern(&call.pattern.pattern, PatternSyntax::Cypher);
    warnings.extend(
        rendered
            .warnings
            .iter()
            .map(|w| ConvertWarning::Pattern(format!("{w:?}"))),
    );
    let pattern = sql_expr_to_cypher(&rendered.text, &mut warnings);
    let mut returns = Vec::new();
    let mut names = Vec::new();
    for (n, item) in split_top_level(columns_span.slice(sql)).iter().enumerate() {
        let (expr, alias) = split_alias(item);
        let alias = alias.unwrap_or_else(|| derive_alias(&expr, n));
        returns.push(format!(
            "{} AS {}",
            sql_expr_to_cypher(&expr, &mut warnings),
            cypher_name(&alias)
        ));
        names.push(alias);
    }
    if returns.is_empty() {
        return Err(ConvertError::NoColumns);
    }
    let body = format!("MATCH {pattern} RETURN {}", returns.join(", "));
    let graph_name = unquote_name(&graph);
    let cols: Vec<String> = names
        .iter()
        .map(|n| format!("{} ag_catalog.agtype", pg_ident(n)))
        .collect();

    // A table alias after the call (`) AS g` / `) g`) is kept.
    let after = &sql[call.span.end..];
    let t = after.trim_start();
    let mut end = call.span.end;
    let mut alias = None;
    let mut rest = t;
    if t.len() >= 2
        && t.as_bytes()[..2].eq_ignore_ascii_case(b"as")
        && !t.as_bytes().get(2).is_some_and(|c| is_word(*c))
    {
        rest = t[2..].trim_start();
    }
    let n = rest.bytes().take_while(|c| is_word(*c)).count();
    let reserved = [
        "where", "order", "group", "limit", "join", "on", "union", "having",
    ];
    if n > 0 && !reserved.iter().any(|r| r.eq_ignore_ascii_case(&rest[..n])) {
        alias = Some(rest[..n].to_string());
        end = sql.len() - rest.len() + n;
    }
    let mut dollar = "$$".to_string();
    let mut k = 0;
    while body.contains(&dollar) {
        k += 1;
        dollar = format!("$q{k}$");
    }
    let replacement = format!(
        "ag_catalog.cypher('{}', {dollar} {body} {dollar}) AS {}({})",
        graph_name.replace('\'', "''"),
        alias.as_deref().unwrap_or("g"),
        cols.join(", ")
    );
    let replaced = Span::new(call.span.start, end);
    let mut sql_out = String::with_capacity(sql.len() + replacement.len());
    sql_out.push_str(&sql[..replaced.start]);
    sql_out.push_str(&replacement);
    sql_out.push_str(&sql[replaced.end..]);
    dedup(&mut warnings);
    Ok(Converted {
        sql: sql_out,
        replaced,
        replacement,
        warnings,
    })
}

fn cypher_name(name: &str) -> String {
    if !name.is_empty() && name.bytes().all(is_word) && !name.as_bytes()[0].is_ascii_digit() {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', "``"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_pgq(sql: &str) -> Converted {
        age_to_pgq(sql).unwrap_or_else(|e| panic!("{e}: {sql}"))
    }

    #[test]
    fn simple_match_return_keeps_the_as_list_names() {
        let c = to_pgq(
            "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[k:KNOWS]->(b:Person) WHERE a.name = \"Ann\" RETURN a.name, b.name $$) AS (who agtype, friend agtype);",
        );
        assert_eq!(
            c.sql,
            "SELECT * FROM GRAPH_TABLE (social\n    MATCH (a IS Person)-[k IS KNOWS]->(b IS Person) WHERE a.name = 'Ann'\n    COLUMNS (a.name AS who, b.name AS friend)\n) AS g;"
        );
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
    }

    #[test]
    fn property_maps_on_anonymous_elements_get_variables() {
        let c = to_pgq(
            "SELECT * FROM ag_catalog.cypher('social', $$ MATCH (:Person {name: 'Ann'})-[:KNOWS]->(b) RETURN b.name AS name $$) AS (name agtype)",
        );
        assert!(
            c.sql
                .contains("MATCH (_e1 IS Person WHERE _e1.name = 'Ann')-[IS KNOWS]->(b)"),
            "{}",
            c.sql
        );
        assert!(c.sql.starts_with("SELECT * FROM GRAPH_TABLE (social"));
    }

    #[test]
    fn order_limit_distinct_and_aggregates_use_a_subquery() {
        let c = to_pgq(
            "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:WORKS_AT]->(c:Company) RETURN c.name AS company, count(*) AS staff, count(DISTINCT a.city) AS cities ORDER BY staff DESC SKIP 1 LIMIT 5 $$) AS (company agtype, staff agtype, cities agtype);",
        );
        assert_eq!(
            c.replacement,
            "(SELECT company, count(*) AS staff, count(DISTINCT cities_arg) AS cities FROM GRAPH_TABLE (social\n    MATCH (a IS Person)-[IS WORKS_AT]->(c IS Company)\n    COLUMNS (c.name AS company, a.city AS cities_arg)\n) AS g_inner GROUP BY company ORDER BY staff DESC LIMIT 5 OFFSET 1) AS g"
        );
        let d = to_pgq(
            "SELECT * FROM cypher('g', $$ MATCH (a)-[e]->(b) RETURN DISTINCT b.city $$) AS (city agtype)",
        );
        assert!(
            d.replacement
                .starts_with("(SELECT DISTINCT city FROM GRAPH_TABLE"),
            "{}",
            d.replacement
        );
    }

    #[test]
    fn element_returns_quantifiers_and_operators_warn_or_convert() {
        let c = to_pgq(
            "SELECT * FROM cypher('g', $$ MATCH (a:Person)-[:KNOWS*1..3]->(b) WHERE b.name STARTS WITH 'A' AND b.city IN ['Austin', \"Osaka\"] AND a.name =~ 'A.*' AND b.age > $min RETURN a, toLower(b.name) $$) AS (a agtype, n agtype)",
        );
        assert!(c.sql.contains("-[IS KNOWS]->{1,3}"), "{}", c.sql);
        assert!(
            c.sql.contains("WHERE b.name LIKE 'A%' AND b.city IN ('Austin', 'Osaka') AND a.name ~ 'A.*' AND b.age > $min"),
            "{}",
            c.sql
        );
        assert!(
            c.sql.contains("COLUMNS (a.id AS a, lower(b.name) AS n)"),
            "{}",
            c.sql
        );
        assert!(
            c.warnings
                .contains(&ConvertWarning::ElementReturned("a".into()))
        );
        assert!(
            c.warnings
                .contains(&ConvertWarning::ParameterKept("$min".into()))
        );
    }

    #[test]
    fn refuses_writes_and_multi_part_queries() {
        for (body, clause) in [
            ("CREATE (n:Person) RETURN n", "CREATE"),
            ("MATCH (n) SET n.x = 1 RETURN n", "SET"),
            ("MATCH (n) WITH n MATCH (n)-[]->(m) RETURN m", "MATCH"),
            ("MATCH (n) UNWIND n.tags AS t RETURN t", "UNWIND"),
            ("OPTIONAL MATCH (n) RETURN n", "OPTIONAL"),
            ("MATCH (n) DETACH DELETE n", "DETACH"),
        ] {
            let sql = format!("SELECT * FROM cypher('g', $$ {body} $$) AS (n agtype)");
            assert_eq!(
                age_to_pgq(&sql),
                Err(ConvertError::UnsupportedClause(clause.into())),
                "{body}"
            );
        }
        assert_eq!(age_to_pgq("SELECT 1"), Err(ConvertError::NoCypherCall));
        assert_eq!(
            age_to_pgq("SELECT * FROM cypher('g', $$ MATCH (n) $$) AS (n agtype)"),
            Err(ConvertError::NoReturn)
        );
        assert_eq!(
            age_to_pgq("SELECT * FROM cypher('g', $$ MATCH n RETURN n $$) AS (n agtype)"),
            Err(ConvertError::Pattern)
        );
    }

    #[test]
    fn graph_table_to_cypher() {
        let c = pgq_to_age(
            "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[k IS KNOWS]->(b IS Person) WHERE a.name = 'O''Neil' COLUMNS (a.name AS who, upper(b.name) AS friend, k.since)) AS t ORDER BY who;",
        )
        .unwrap();
        assert_eq!(
            c.sql,
            "SELECT * FROM ag_catalog.cypher('social', $$ MATCH (a:Person)-[k:KNOWS]->(b:Person) WHERE a.name = 'O\\'Neil' RETURN a.name AS who, toUpper(b.name) AS friend, k.since AS k_since $$) AS t(who ag_catalog.agtype, friend ag_catalog.agtype, k_since ag_catalog.agtype) ORDER BY who;"
        );
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);
        assert_eq!(
            pgq_to_age("SELECT 1").unwrap_err(),
            ConvertError::NoGraphTable
        );
    }

    #[test]
    fn round_trip_preserves_the_pattern() {
        let pgq = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[k IS KNOWS]->(b IS Person) WHERE b.age > 30 COLUMNS (a.name AS who, b.name AS friend)) AS g";
        let age = pgq_to_age(pgq).unwrap();
        let back = age_to_pgq(&age.sql).unwrap();
        assert!(
            back.sql
                .contains("MATCH (a IS Person)-[k IS KNOWS]->(b IS Person) WHERE b.age > 30"),
            "{}",
            back.sql
        );
        assert!(
            back.sql
                .contains("COLUMNS (a.name AS who, b.name AS friend)"),
            "{}",
            back.sql
        );
    }

    #[test]
    fn expression_rewrites() {
        let mut w = Vec::new();
        assert_eq!(
            cypher_expr_to_sql(
                "n.name ENDS WITH 'x_%' OR n.name CONTAINS \"it's\" OR `odd name`.v = 1",
                &mut w
            ),
            "n.name LIKE '%x\\_\\%' OR n.name LIKE '%it''s%' OR \"odd name\".v = 1"
        );
        assert!(w.is_empty());
        assert_eq!(
            sql_expr_to_cypher("a.x || 'y' IN ('a', 'b') AND \"Odd\".v LIKE 'z%'", &mut w),
            "a.x + 'y' IN ['a', 'b'] AND Odd.v LIKE 'z%'"
        );
        assert_eq!(w, vec![ConvertWarning::ExpressionKept("LIKE".into())]);
        // Never panics on fragments.
        let s = "MATCH (a {n: 'x\\'y'})-[:K]->(b) WHERE b.v STARTS WITH \"q\" RETURN a";
        for i in 0..=s.len() {
            let _ = cypher_expr_to_sql(&s[..i], &mut Vec::new());
            let _ = sql_expr_to_cypher(&s[..i], &mut Vec::new());
            let _ = age_to_pgq(&format!(
                "SELECT * FROM cypher('g', $$ {} $$) AS (a agtype)",
                &s[..i]
            ));
        }
    }

    /// The D3 demo graph: `social.network` over `person` / `follows`.
    fn network() -> PropertyGraph {
        use sqlly_lang::graph::{EdgeConnection, EdgeEndpoint, EdgeTable, LabelDef, VertexTable};
        let ep = |col: &str| EdgeEndpoint {
            vertex: "person".into(),
            edge_columns: vec![col.into()],
            vertex_columns: vec!["person_id".into()],
        };
        PropertyGraph {
            schema: Some("social".into()),
            name: "network".into(),
            dialect: None,
            vertex_tables: vec![VertexTable {
                alias: "person".into(),
                table: TableRef::new(Some("social"), "person"),
                key: vec!["person_id".into()],
                labels: vec![LabelDef::new("person", &["person_id", "name", "city"])],
            }],
            edge_tables: vec![EdgeTable {
                alias: "follows".into(),
                table: TableRef::new(Some("social"), "follows"),
                key: vec!["follower_id".into(), "followee_id".into()],
                connections: vec![EdgeConnection {
                    source: ep("follower_id"),
                    destination: ep("followee_id"),
                }],
                labels: vec![LabelDef::new("follows", &["since"])],
            }],
        }
    }

    #[test]
    fn the_d3_age_query_converts_against_the_property_graph() {
        let age = "SELECT * FROM cypher('social', $$
  MATCH (me:Person {name: 'Ada'})-[:FOLLOWS]->(friend:Person)-[:FOLLOWS]->(fof:Person)
  WHERE fof <> me AND NOT EXISTS((me)-[:FOLLOWS]->(fof))
  WITH fof.name AS suggestion, count(DISTINCT friend) AS mutuals
  RETURN suggestion, mutuals
  ORDER BY mutuals DESC, suggestion
  LIMIT 5
$$) AS (suggestion agtype, mutuals agtype);";
        let g = network();
        let c = age_to_pgq_for(age, Some(&g)).unwrap();
        assert_eq!(
            c.sql,
            "SELECT * FROM (SELECT suggestion, count(DISTINCT mutuals_arg) AS mutuals FROM GRAPH_TABLE (social.network\n    MATCH (me IS person WHERE me.name = 'Ada')-[IS follows]->(friend IS person)-[IS follows]->(fof IS person) WHERE fof.person_id <> me.person_id\n    COLUMNS (fof.name AS suggestion, friend.person_id AS mutuals_arg, me.person_id AS _me_person_id, fof.person_id AS _fof_person_id)\n) AS g_inner WHERE NOT EXISTS (SELECT 1 FROM social.follows AS x WHERE x.follower_id = _me_person_id AND x.followee_id = _fof_person_id) GROUP BY suggestion ORDER BY mutuals DESC, suggestion LIMIT 5) AS g;"
        );
        assert!(c.warnings.is_empty(), "{:?}", c.warnings);

        // Without the graph the pattern predicate cannot be rewritten: it is
        // reported, and elements fall back to their `id`.
        let bare = age_to_pgq(age).unwrap();
        assert!(bare.warnings.contains(&ConvertWarning::PatternPredicate(
            "NOT EXISTS((me)-[:FOLLOWS]->(fof))".into()
        )));
        assert!(bare.sql.contains("WHERE fof.id <> me.id"), "{}", bare.sql);
        assert!(
            bare.warnings
                .contains(&ConvertWarning::ElementReturned("fof".into()))
        );
    }

    #[test]
    fn unknown_labels_and_bad_with_are_reported() {
        let g = network();
        let c = age_to_pgq_for(
            "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:LIKES]->(b:Post) RETURN b.title $$) AS (t agtype)",
            Some(&g),
        )
        .unwrap();
        assert!(
            c.warnings
                .contains(&ConvertWarning::UnknownLabel("LIKES".into()))
        );
        assert!(
            c.warnings
                .contains(&ConvertWarning::UnknownLabel("Post".into()))
        );
        assert!(c.sql.contains("(a IS person)"), "{}", c.sql);
        assert_eq!(
            age_to_pgq(
                "SELECT * FROM cypher('g', $$ MATCH (a) WITH a.x AS x RETURN y $$) AS (y agtype)"
            ),
            Err(ConvertError::UnsupportedClause("WITH".into()))
        );
        let star = age_to_pgq(
            "SELECT * FROM cypher('g', $$ MATCH (a) WITH DISTINCT a.x AS x RETURN * $$) AS (x agtype)",
        )
        .unwrap();
        assert!(
            star.replacement.starts_with("(SELECT DISTINCT x FROM"),
            "{}",
            star.replacement
        );
    }

    #[test]
    fn non_ascii_next_to_keywords_never_panics() {
        // Keyword prefix checks (`AS`, `NOT`, `EXISTS`, `DISTINCT`) used to
        // slice by byte count and panicked when a multi-byte character
        // straddled the cut.
        for sql in [
            "SELECT * FROM cypher('g', $$ MATCH (a) RETURN a $$)\u{200b}S (a agtype)",
            "SELECT * FROM cypher('g', $$ MATCH (a) RETURN a $$) 日本 AS (a agtype)",
            "SELECT * FROM cypher('g', $$ MATCH (a)-[:K]->(b) WHERE b😀.age > 1 RETURN a $$) AS (a agtype)",
            "SELECT * FROM cypher('g', $$ MATCH (a)-[:K]->(b) WHERE 😀b.age > 1 RETURN a $$) AS (a agtype)",
            "SELECT * FROM cypher('g', $$ MATCH (a) RETURN distinc日本 $$) AS (a agtype)",
            "SELECT * FROM cypher('g', $$ MATCH (a) RETURN count(distinc日本) $$) AS (a agtype)",
        ] {
            let _ = age_to_pgq(sql);
        }
        let _ = pgq_to_age("SELECT * FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.x)) 日 x");
    }

    #[test]
    fn where_before_match_is_an_error_not_a_panic() {
        assert_eq!(
            age_to_pgq(
                "SELECT * FROM cypher('g', $$ WHERE a.x > 1 MATCH (a) RETURN a $$) AS (a agtype)"
            ),
            Err(ConvertError::Pattern)
        );
    }
}

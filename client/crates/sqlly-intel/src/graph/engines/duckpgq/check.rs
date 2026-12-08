//! DuckPGQ grammar checks (feature 1 on DuckDB) and the row-id gap guard.
//!
//! DuckPGQ accepts a subset of ISO SQL/PGQ with its own DDL order. These
//! checks name the forms it rejects, so a parse failure can say what to
//! write instead of DuckDB's bare `syntax error at or near "KEY"`:
//!
//! | Form | DuckPGQ (2.0.1) |
//! |---|---|
//! | `ALTER PROPERTY GRAPH` | not supported |
//! | `KEY (…)` on an element table | syntax error |
//! | `LABEL x PROPERTIES (…)` | syntax error; it wants `PROPERTIES (…) LABEL x` |
//! | two `LABEL`s on one element table | syntax error |
//! | `DEFAULT LABEL` | syntax error |
//! | `PROPERTIES (expr AS name)` | syntax error unless `expr` is a column |
//! | label expressions `A\|B`, `A&B`, `!A`, `%` | syntax error |
//! | abbreviated edges `->`, `<-`, `-` | syntax error |
//! | `ALL SHORTEST`, `SHORTEST k`, `ANY k` | not implemented |
//! | `<-[e]->` | parses, matches nothing |
//! | `COLUMNS (p)` for a path variable | "never registered" |
//! | `element_id(a)` / `vertices(a)` on a vertex or edge | function does not exist / fails to bind |
//! | `COLUMNS (e.x)` for a quantified edge `e` | "table e not found" |

use super::session::GRAPH_CATALOG_TABLE;
use super::{quote_ident, sql_string};
use crate::graph::catalog::{CatalogQuery, CatalogResult};
use sqlly_lang::graph::locate::{GraphTableCall, find_graph_table_calls};
use sqlly_lang::graph::name_eq;
use sqlly_lang::graph::pattern::{
    EdgeDirection, GraphPattern, LabelExpr, PathElement, PathSearch, Span, VariableKind, walk,
};

// ---- tokens ------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// Unquoted word, lowercased in `text`.
    Word,
    /// `"quoted"` identifier, unescaped, case kept.
    Quoted,
    /// Numeric literal.
    Number,
    /// `'string'` literal (text is the raw literal).
    String,
    /// Any other single character.
    Punct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub text: String,
    pub span: Span,
}

impl Token {
    fn is(&self, word: &str) -> bool {
        self.kind == TokenKind::Word && self.text == word
    }

    fn is_punct(&self, c: char) -> bool {
        self.kind == TokenKind::Punct && self.text.len() == 1 && self.text.starts_with(c)
    }

    fn is_name(&self) -> bool {
        matches!(self.kind, TokenKind::Word | TokenKind::Quoted)
    }
}

/// Tokens of `sql` outside comments, with byte spans. Strings become one
/// [`TokenKind::String`] token; `$tag$…$tag$` bodies are skipped.
pub fn code_words(sql: &str) -> Vec<Token> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if c == b'-' && b.get(i + 1) == Some(&b'-') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else if c == b'\'' {
            let start = i;
            i += 1;
            while i < b.len() {
                if b[i] == b'\'' {
                    if b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push(Token {
                kind: TokenKind::String,
                text: sql[start..i].to_string(),
                span: Span::new(start, i),
            });
        } else if c == b'"' {
            let start = i;
            i += 1;
            let mut text = String::new();
            let mut seg = i;
            while i < b.len() {
                if b[i] == b'"' {
                    text.push_str(&sql[seg..i]);
                    if b.get(i + 1) == Some(&b'"') {
                        text.push('"');
                        i += 2;
                        seg = i;
                        continue;
                    }
                    i += 1;
                    seg = i;
                    break;
                }
                i += 1;
            }
            if seg < i {
                text.push_str(&sql[seg..i]);
            }
            out.push(Token {
                kind: TokenKind::Quoted,
                text,
                span: Span::new(start, i),
            });
        } else if c == b'$'
            && let Some(end) = dollar_quote_end(sql, i)
        {
            i = end;
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            out.push(Token {
                kind: TokenKind::Word,
                text: sql[start..i].to_ascii_lowercase(),
                span: Span::new(start, i),
            });
        } else if c.is_ascii_digit() {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_') {
                i += 1;
            }
            out.push(Token {
                kind: TokenKind::Number,
                text: sql[start..i].to_string(),
                span: Span::new(start, i),
            });
        } else {
            let len = sql[i..].chars().next().map_or(1, char::len_utf8);
            out.push(Token {
                kind: TokenKind::Punct,
                text: sql[i..i + len].to_string(),
                span: Span::new(i, i + len),
            });
            i += len;
        }
    }
    out
}

/// End of a `$tag$ … $tag$` literal starting at `i`, if it is one.
fn dollar_quote_end(sql: &str, i: usize) -> Option<usize> {
    let b = sql.as_bytes();
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        j += 1;
    }
    if b.get(j) != Some(&b'$') {
        return None;
    }
    let tag = &sql[i..=j];
    let body = j + 1;
    Some(
        sql[body..]
            .find(tag)
            .map_or(sql.len(), |p| body + p + tag.len()),
    )
}

// ---- locating GRAPH_TABLE ----------------------------------------------

/// `GRAPH_TABLE(…)` calls, including DuckPGQ's two-word `GRAPH TABLE (…)`
/// spelling. Spans refer to `sql`.
pub fn graph_table_calls(sql: &str) -> Vec<GraphTableCall> {
    let tokens = code_words(sql);
    let mut normalized: Option<String> = None;
    for pair in tokens.windows(3) {
        if pair[0].is("graph") && pair[1].is("table") && pair[2].is_punct('(') {
            let text = normalized.get_or_insert_with(|| sql.to_string());
            let (start, end) = (pair[0].span.start, pair[1].span.end);
            // Same byte length, so every span after it stays valid.
            let replacement = format!("graph_table{}", " ".repeat(end - start - 11));
            text.replace_range(start..end, &replacement);
        }
    }
    find_graph_table_calls(normalized.as_deref().unwrap_or(sql))
}

// ---- issues ------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IssueKind {
    AlterUnsupported,
    KeyClause,
    LabelBeforeProperties,
    MultipleLabels,
    DefaultLabel,
    PropertyExpression,
    LabelExpression,
    AbbreviatedEdge,
    SearchUnsupported,
    BothArrowsMatchNothing,
    PathVariableColumn,
    PathFunctionOnElement,
    QuantifiedEdgeColumn,
}

impl IssueKind {
    /// Translation key (resolved by the app like every `services.*` key).
    pub fn key(self) -> &'static str {
        match self {
            IssueKind::AlterUnsupported => "services.duckdb.graph.issue.alter_unsupported",
            IssueKind::KeyClause => "services.duckdb.graph.issue.key_clause",
            IssueKind::LabelBeforeProperties => {
                "services.duckdb.graph.issue.label_before_properties"
            }
            IssueKind::MultipleLabels => "services.duckdb.graph.issue.multiple_labels",
            IssueKind::DefaultLabel => "services.duckdb.graph.issue.default_label",
            IssueKind::PropertyExpression => "services.duckdb.graph.issue.property_expression",
            IssueKind::LabelExpression => "services.duckdb.graph.issue.label_expression",
            IssueKind::AbbreviatedEdge => "services.duckdb.graph.issue.abbreviated_edge",
            IssueKind::SearchUnsupported => "services.duckdb.graph.issue.search_unsupported",
            IssueKind::BothArrowsMatchNothing => "services.duckdb.graph.issue.both_arrows",
            IssueKind::PathVariableColumn => "services.duckdb.graph.issue.path_variable_column",
            IssueKind::PathFunctionOnElement => {
                "services.duckdb.graph.issue.path_function_on_element"
            }
            IssueKind::QuantifiedEdgeColumn => "services.duckdb.graph.issue.quantified_edge_column",
        }
    }

    /// English text (the fallback for the translation key).
    pub fn english(self) -> &'static str {
        match self {
            IssueKind::AlterUnsupported => {
                "DuckPGQ has no ALTER PROPERTY GRAPH. Use CREATE OR REPLACE PROPERTY GRAPH with the full definition instead."
            }
            IssueKind::KeyClause => {
                "DuckPGQ doesn't accept KEY (…) on vertex or edge tables. Remove it; DuckPGQ uses the columns named in SOURCE KEY … REFERENCES … instead."
            }
            IssueKind::LabelBeforeProperties => {
                "DuckPGQ wants PROPERTIES (…) before LABEL, as in: person PROPERTIES (id, name) LABEL Person."
            }
            IssueKind::MultipleLabels => "DuckPGQ allows one LABEL per vertex or edge table.",
            IssueKind::DefaultLabel => {
                "DuckPGQ doesn't support DEFAULT LABEL. Name the label with LABEL <name>, or leave it out to use the table name."
            }
            IssueKind::PropertyExpression => {
                "DuckPGQ properties must be plain columns. Compute the value in a view and use the view as the element table."
            }
            IssueKind::LabelExpression => {
                "DuckPGQ patterns take a single label per element; label expressions with |, &, ! or % aren't supported."
            }
            IssueKind::AbbreviatedEdge => {
                "DuckPGQ needs brackets on every edge, as in -[e:Knows]-> or -[]->."
            }
            IssueKind::SearchUnsupported => {
                "DuckPGQ only implements ANY SHORTEST path searches; ALL SHORTEST, SHORTEST k and ANY k aren't available."
            }
            IssueKind::BothArrowsMatchNothing => {
                "In DuckPGQ, <-[…]-> matches no rows. Use -[…]- to follow an edge in either direction."
            }
            IssueKind::PathVariableColumn => {
                "DuckPGQ can't return a path variable as a column. Use path_length(p), vertices(p), edges(p) or element_id(p)."
            }
            IssueKind::PathFunctionOnElement => {
                "element_id, vertices, edges and path_length take the path variable (p = ANY SHORTEST …), not a vertex or edge variable."
            }
            IssueKind::QuantifiedEdgeColumn => {
                "DuckPGQ can't return properties of an edge inside a variable-length path. Use edges(p) to get the edge row ids."
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub kind: IssueKind,
    pub span: Span,
}

/// Every DuckPGQ-specific problem in `sql`. Pure and cheap: a token pass
/// plus the shared pattern parser for each `GRAPH_TABLE`.
pub fn check_statement(sql: &str) -> Vec<Issue> {
    let mut out = Vec::new();
    let tokens = code_words(sql);
    for stmt in tokens.split(|t| t.is_punct(';')) {
        check_ddl(stmt, &mut out);
    }
    for call in graph_table_calls(sql) {
        check_graph_table(sql, &call, &mut out);
    }
    out.sort_by_key(|i| (i.span.start, i.span.end));
    out.dedup();
    out
}

fn check_ddl(stmt: &[Token], out: &mut Vec<Issue>) {
    let w = |i: usize| {
        stmt.get(i)
            .filter(|t| t.kind == TokenKind::Word)
            .map(|t| t.text.as_str())
    };
    if w(0) == Some("alter") && w(1) == Some("property") && w(2) == Some("graph") {
        out.push(Issue {
            kind: IssueKind::AlterUnsupported,
            span: stmt[0].span.cover(stmt[2].span),
        });
        return;
    }
    if w(0) != Some("create") {
        return;
    }
    let mut i = 1;
    if w(1) == Some("or") && w(2) == Some("replace") {
        i = 3;
    }
    if !(w(i) == Some("property") && w(i + 1) == Some("graph")) {
        return;
    }
    // Each `VERTEX TABLES (…)` / `EDGE TABLES (…)` list.
    let mut k = i + 2;
    while k < stmt.len() {
        if (stmt[k].is("vertex") || stmt[k].is("edge"))
            && stmt.get(k + 1).is_some_and(|t| t.is("tables"))
            && stmt.get(k + 2).is_some_and(|t| t.is_punct('('))
        {
            let open = k + 2;
            let close = matching(stmt, open).unwrap_or(stmt.len());
            for element in split_top_level(&stmt[open + 1..close]) {
                check_element(element, out);
            }
            k = close + 1;
        } else {
            k += 1;
        }
    }
}

/// Index of the `)` matching the `(` at `open`.
fn matching(tokens: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in tokens.iter().enumerate().skip(open) {
        if t.is_punct('(') {
            depth += 1;
        } else if t.is_punct(')') {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

/// Split on commas at paren depth 0.
fn split_top_level(tokens: &[Token]) -> Vec<&[Token]> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, t) in tokens.iter().enumerate() {
        if t.is_punct('(') {
            depth += 1;
        } else if t.is_punct(')') {
            depth = depth.saturating_sub(1);
        } else if t.is_punct(',') && depth == 0 {
            out.push(&tokens[start..i]);
            start = i + 1;
        }
    }
    if start < tokens.len() {
        out.push(&tokens[start..]);
    }
    out
}

fn check_element(element: &[Token], out: &mut Vec<Issue>) {
    let mut depth = 0usize;
    let mut labels = 0;
    let mut label_seen = false;
    for (i, t) in element.iter().enumerate() {
        if t.is_punct('(') {
            depth += 1;
            continue;
        }
        if t.is_punct(')') {
            depth = depth.saturating_sub(1);
            continue;
        }
        if depth > 0 || t.kind != TokenKind::Word {
            continue;
        }
        let prev = i.checked_sub(1).map(|p| &element[p]);
        let next = element.get(i + 1);
        match t.text.as_str() {
            "key" if !prev.is_some_and(|p| p.is("source") || p.is("destination")) => {
                out.push(Issue {
                    kind: IssueKind::KeyClause,
                    span: t.span,
                });
            }
            "label" => {
                labels += 1;
                if prev.is_some_and(|p| p.is("default")) {
                    out.push(Issue {
                        kind: IssueKind::DefaultLabel,
                        span: prev.map_or(t.span, |p| p.span.cover(t.span)),
                    });
                } else if labels == 2 {
                    out.push(Issue {
                        kind: IssueKind::MultipleLabels,
                        span: t.span,
                    });
                }
                label_seen = true;
            }
            "properties" | "no" if label_seen => {
                let after_no = t.is("properties") && prev.is_some_and(|p| p.is("no"));
                if !after_no && (t.is("properties") || next.is_some_and(|n| n.is("properties"))) {
                    out.push(Issue {
                        kind: IssueKind::LabelBeforeProperties,
                        span: t.span,
                    });
                }
            }
            "properties" if next.is_some_and(|n| n.is_punct('(')) => {
                let open = i + 1;
                let close = matching(element, open).unwrap_or(element.len());
                for item in split_top_level(&element[open + 1..close]) {
                    let plain = match item {
                        [c] => c.is_name(),
                        [c, as_, a] => c.is_name() && as_.is("as") && a.is_name(),
                        _ => false,
                    };
                    if !plain && let (Some(first), Some(last)) = (item.first(), item.last()) {
                        out.push(Issue {
                            kind: IssueKind::PropertyExpression,
                            span: first.span.cover(last.span),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

fn check_graph_table(sql: &str, call: &GraphTableCall, out: &mut Vec<Issue>) {
    let base = call.pattern_span.start;
    let pattern = &call.pattern.pattern;
    let abs = |s: Span| s.shifted(base);
    for path in &pattern.paths {
        if let Some(search) = path.search
            && matches!(
                search,
                PathSearch::AllShortest
                    | PathSearch::ShortestK(_)
                    | PathSearch::ShortestKGroups(_)
                    | PathSearch::Any(_)
            )
        {
            let end = path
                .elements
                .first()
                .map_or(path.span.end, |e| e.span().start);
            out.push(Issue {
                kind: IssueKind::SearchUnsupported,
                span: abs(Span::new(path.span.start, end.max(path.span.start))),
            });
        }
        walk(&path.elements, &mut |e| {
            let filler = match e {
                PathElement::Vertex(v) => &v.filler,
                PathElement::Edge(ed) => {
                    if !ed.full {
                        out.push(Issue {
                            kind: IssueKind::AbbreviatedEdge,
                            span: abs(ed.span),
                        });
                    } else if ed.direction == EdgeDirection::Any {
                        let text = abs(ed.span).slice(sql).trim();
                        if text.starts_with("<-")
                            && text.trim_end_matches(is_quant_char).ends_with("->")
                        {
                            out.push(Issue {
                                kind: IssueKind::BothArrowsMatchNothing,
                                span: abs(ed.span),
                            });
                        }
                    }
                    &ed.filler
                }
                PathElement::Group(_) => return,
            };
            if let Some(slot) = &filler.label
                && let Some(expr) = &slot.expr
                && !matches!(expr, LabelExpr::Label(_))
            {
                out.push(Issue {
                    kind: IssueKind::LabelExpression,
                    span: abs(slot.span),
                });
            }
        });
    }
    if let Some(cols) = call.columns_span {
        check_columns(sql, cols, pattern, out);
    }
}

fn is_quant_char(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, '{' | '}' | ',' | '*' | '+' | '?' | ' ')
}

/// One `COLUMNS (…)` item: its text, span and output name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnItem {
    /// Expression text (without `AS name`).
    pub expr: String,
    pub span: Span,
    /// `AS` alias, if any.
    pub alias: Option<String>,
}

impl ColumnItem {
    /// The result column name DuckDB gives this item: the alias, else the
    /// property name for `v.prop`, else the expression text.
    pub fn output_name(&self) -> String {
        if let Some(a) = &self.alias {
            return a.clone();
        }
        match self.expr.split_once('.') {
            Some((_, prop)) if is_plain(prop) => unquote(prop),
            _ => self.expr.clone(),
        }
    }

    /// `f(x)` → (`f` lowercased, `x`), for single-argument calls.
    pub fn call(&self) -> Option<(String, String)> {
        let (f, rest) = self.expr.split_once('(')?;
        let arg = rest.strip_suffix(')')?.trim();
        let f = f.trim();
        (is_plain(f) && is_plain(arg)).then(|| (f.to_ascii_lowercase(), unquote(arg)))
    }
}

fn is_plain(s: &str) -> bool {
    let s = s.trim();
    (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
        || (!s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80))
}

fn unquote(s: &str) -> String {
    let s = s.trim();
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        s[1..s.len() - 1].replace("\"\"", "\"")
    } else {
        s.to_string()
    }
}

/// Split the inside of `COLUMNS (…)` into items. `span` is the inner span.
pub fn column_items(sql: &str, span: Span) -> Vec<ColumnItem> {
    let inner = span.slice(sql);
    let tokens = code_words(inner);
    split_top_level(&tokens)
        .into_iter()
        .filter_map(|item| {
            let first = item.first()?;
            let last = item.last()?;
            let (expr_end, alias) = match item {
                [.., as_, a] if as_.is("as") && a.is_name() && item.len() > 2 => {
                    (item[item.len() - 3].span.end, Some(a.text.clone()))
                }
                _ => (last.span.end, None),
            };
            let alias = alias.map(|a| {
                // Words were lowercased; take the original spelling.
                let t = &item[item.len() - 1];
                if t.kind == TokenKind::Word {
                    inner[t.span.start..t.span.end].to_string()
                } else {
                    a
                }
            });
            Some(ColumnItem {
                expr: inner[first.span.start..expr_end].trim().to_string(),
                span: Span::new(first.span.start, last.span.end).shifted(span.start),
                alias,
            })
        })
        .collect()
}

fn check_columns(sql: &str, cols: Span, pattern: &GraphPattern, out: &mut Vec<Issue>) {
    let decls = pattern.variables();
    let kind_of = |name: &str| {
        decls
            .iter()
            .find(|d| name_eq(&d.name, name))
            .map(|d| d.kind)
    };
    let quantified_edges: Vec<String> = pattern
        .edges()
        .into_iter()
        .filter(|e| e.quantifier.is_some())
        .filter_map(|e| e.filler.variable.as_ref().map(|v| v.name.clone()))
        .collect();
    for item in column_items(sql, cols) {
        let expr = item.expr.trim();
        if is_plain(expr) && kind_of(&unquote(expr)) == Some(VariableKind::Path) {
            out.push(Issue {
                kind: IssueKind::PathVariableColumn,
                span: item.span,
            });
            continue;
        }
        if let Some((f, arg)) = item.call()
            && matches!(
                f.as_str(),
                "element_id" | "vertices" | "edges" | "path_length"
            )
            && matches!(
                kind_of(&arg),
                Some(VariableKind::Vertex | VariableKind::Edge)
            )
        {
            out.push(Issue {
                kind: IssueKind::PathFunctionOnElement,
                span: item.span,
            });
            continue;
        }
        if let Some((var, _)) = expr.split_once('.')
            && quantified_edges.iter().any(|q| name_eq(q, &unquote(var)))
        {
            out.push(Issue {
                kind: IssueKind::QuantifiedEdgeColumn,
                span: item.span,
            });
        }
    }
}

// ---- row-id gap guard ----------------------------------------------------

/// A graph a variable-length pattern runs over, and the vertex labels the
/// pattern names (`None`: an unlabelled vertex, so every vertex table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuantifiedUse {
    pub graph: String,
    pub vertex_labels: Option<Vec<String>>,
}

/// The `GRAPH_TABLE` calls in `sql` whose pattern has a quantifier.
pub fn quantified_uses(sql: &str) -> Vec<QuantifiedUse> {
    let mut out: Vec<QuantifiedUse> = Vec::new();
    for call in graph_table_calls(sql) {
        let Some((graph, _)) = &call.graph_name else {
            continue;
        };
        let pattern = &call.pattern.pattern;
        if !has_quantifier(pattern) {
            continue;
        }
        let mut labels: Option<Vec<String>> = Some(Vec::new());
        for v in pattern.vertices() {
            let names = v
                .filler
                .label_expr()
                .map(|l| l.positive_names())
                .unwrap_or_default();
            match (&mut labels, names.is_empty()) {
                (_, true) => labels = None,
                (Some(ls), false) => {
                    for n in names {
                        if !ls.iter().any(|x| name_eq(x, n)) {
                            ls.push(n.to_string());
                        }
                    }
                }
                (None, false) => {}
            }
        }
        let graph = graph_base_name(graph);
        match out.iter_mut().find(|u| name_eq(&u.graph, &graph)) {
            Some(existing) => match (&mut existing.vertex_labels, labels) {
                (Some(a), Some(b)) => {
                    for l in b {
                        if !a.iter().any(|x| name_eq(x, &l)) {
                            a.push(l);
                        }
                    }
                }
                (slot, _) => *slot = None,
            },
            None => out.push(QuantifiedUse {
                graph,
                vertex_labels: labels,
            }),
        }
    }
    out
}

/// `soc.g` / `"G"` → the stored graph name (`g` / `G`).
fn graph_base_name(name: &str) -> String {
    let last = name.rsplit('.').next().unwrap_or(name);
    unquote(last)
}

pub fn has_quantifier(pattern: &GraphPattern) -> bool {
    let mut found = false;
    for p in &pattern.paths {
        walk(&p.elements, &mut |e| match e {
            PathElement::Edge(ed) if ed.quantifier.is_some() => found = true,
            PathElement::Group(g) if g.quantifier.is_some() => found = true,
            _ => {}
        });
    }
    found
}

pub const GAP_TABLES_ID: &str = "duckpgq.gap_tables";
pub const GAP_COUNTS_ID: &str = "duckpgq.gap_counts";

/// Vertex tables (with labels) of the graphs in `uses`. Run only when the
/// probe found the graph catalog.
pub fn gap_tables_query(uses: &[QuantifiedUse]) -> Option<CatalogQuery> {
    if uses.is_empty() {
        return None;
    }
    let names: Vec<String> = uses
        .iter()
        .map(|u| sql_string(&u.graph.to_lowercase()))
        .collect();
    Some(CatalogQuery::new(
        GAP_TABLES_ID,
        format!(
            "SELECT DISTINCT property_graph, table_name, \"label\", \"schema\" FROM {GRAPH_CATALOG_TABLE} \
             WHERE is_vertex_table AND lower(property_graph) IN ({})",
            names.join(", ")
        ),
    ))
}

/// `(schema, table)` pairs a quantified pattern walks, from the
/// [`gap_tables_query`] result.
pub fn parse_gap_tables(
    result: &CatalogResult<'_>,
    uses: &[QuantifiedUse],
) -> Vec<(Option<String>, String)> {
    let mut out: Vec<(Option<String>, String)> = Vec::new();
    for row in result.rows {
        let (Some(graph), Some(table)) = (
            result.text(row, "property_graph"),
            result.text(row, "table_name"),
        ) else {
            continue;
        };
        let Some(u) = uses.iter().find(|u| name_eq(&u.graph, &graph)) else {
            continue;
        };
        let label = result.text(row, "label").unwrap_or_default();
        let wanted = match &u.vertex_labels {
            None => true,
            Some(ls) => ls.iter().any(|l| name_eq(l, &label)),
        };
        let schema = result
            .text(row, "schema")
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("main"));
        if wanted
            && !out
                .iter()
                .any(|(s, t)| name_eq(t, &table) && s.as_deref() == schema.as_deref())
        {
            out.push((schema, table));
        }
    }
    out
}

/// One row per table: its row count and its row-id span.
pub fn gap_counts_query(tables: &[(Option<String>, String)]) -> Option<CatalogQuery> {
    if tables.is_empty() {
        return None;
    }
    let parts: Vec<String> = tables
        .iter()
        .map(|(schema, table)| {
            let display = match schema {
                Some(s) => format!("{s}.{table}"),
                None => table.clone(),
            };
            let qualified = match schema {
                Some(s) => format!("{}.{}", quote_ident(s), quote_ident(table)),
                None => quote_ident(table),
            };
            format!(
                "SELECT {} AS table_name, count(*) AS row_count, coalesce(max(rowid) + 1, 0) AS rowid_span FROM {qualified}",
                sql_string(&display)
            )
        })
        .collect();
    Some(CatalogQuery::new(GAP_COUNTS_ID, parts.join(" UNION ALL ")))
}

/// A vertex table whose row ids have holes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowidGap {
    pub table: String,
    pub rows: i64,
    pub rowid_span: i64,
}

impl RowidGap {
    pub const KEY: &'static str = "services.duckdb.graph.rowid_gap";

    pub fn english(&self) -> String {
        format!(
            "This variable-length path query would crash DuckPGQ: table {} has gaps in its row ids left by deleted rows, and DuckPGQ invalidates the database when it walks paths over such a table. Rebuild the table so its rows are stored contiguously (for example, copy it into a new table and swap the names), then run the query again.",
            self.table
        )
    }
}

pub fn parse_gap_counts(result: &CatalogResult<'_>) -> Vec<RowidGap> {
    result
        .rows
        .iter()
        .filter_map(|row| {
            let table = result.text(row, "table_name")?;
            let rows: i64 = result.text(row, "row_count")?.parse().ok()?;
            let span: i64 = result.text(row, "rowid_span")?.parse().ok()?;
            (span > rows).then_some(RowidGap {
                table,
                rows,
                rowid_span: span,
            })
        })
        .collect()
}

//! Graph sites: every place in editor text where graph syntax lives, found
//! once and shared by the grammar diagnostics (feature 1), IntelliSense (2,
//! 3), the pattern lint (4) and the app's highlighter.
//!
//! A site is one of:
//! - a SQL/PGQ `GRAPH_TABLE ( g MATCH … COLUMNS (…) )` call,
//! - an Apache AGE `cypher('g', $$ … $$)` call (PostgreSQL hosts),
//! - a SQL Server `MATCH ( … )` predicate (SQL Server hosts),
//! - a bare Cypher statement (`MATCH (a:Person)-[:KNOWS]->(b) RETURN b`),
//! - a FalkorDB `GRAPH.QUERY g "…"` command line (command editors),
//! - a `CREATE / ALTER / DROP PROPERTY GRAPH` statement.
//!
//! Everything here is pure, allocation-light and never panics on half-typed
//! text. Spans are absolute byte offsets into the text passed in; pattern
//! spans inside [`SitePattern::parse`] are relative to [`SitePattern::base`].

use sqlly_lang::graph::PatternSyntax;
use sqlly_lang::graph::locate::{
    find_age_cypher_calls, find_graph_table_calls, find_sqlserver_match_calls, parse_falkor_command,
};
use sqlly_lang::graph::pattern::{PatternParse, Span, parse_cypher_pattern, parse_sqlserver_match};
use sqlly_lang::sqlmodel::Dialect;

/// What kind of editor the text comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    /// A SQL editor on an engine of this dialect family.
    Sql(Dialect),
    /// A command editor (Redis, where FalkorDB lives): one command per line.
    Commands,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SiteKind {
    GraphTable,
    AgeCypher,
    SqlServerMatch,
    BareCypher,
    FalkorQuery,
    Ddl,
}

/// One parsed path pattern inside a site.
#[derive(Debug, Clone)]
pub struct SitePattern {
    /// Absolute offset the parse's spans are relative to.
    pub base: usize,
    pub parse: PatternParse,
}

impl SitePattern {
    /// Absolute span of the pattern text the parser consumed.
    pub fn span(&self) -> Span {
        Span::new(self.base, self.base + self.parse.end)
    }
}

#[derive(Debug, Clone)]
pub struct GraphSite {
    pub kind: SiteKind,
    /// The whole site (call, statement or command line).
    pub span: Span,
    /// The statement the site sits in.
    pub statement: Span,
    pub syntax: PatternSyntax,
    /// The graph the site names, unquoted (`GRAPH_TABLE(social …`,
    /// `cypher('social', …)`, `GRAPH.QUERY social …`).
    pub graph_name: Option<String>,
    pub graph_name_span: Option<Span>,
    /// `GRAPH_TABLE` body / Cypher query text / MATCH body.
    pub body: Span,
    /// The `MATCH` keyword of a `GRAPH_TABLE` call.
    pub match_span: Option<Span>,
    /// Inside `COLUMNS ( … )` of a `GRAPH_TABLE` call.
    pub columns: Option<Span>,
    pub patterns: Vec<SitePattern>,
    /// Text outside the patterns where their variables may be referenced
    /// (the COLUMNS list, Cypher's WHERE / WITH / RETURN clauses).
    pub references: Vec<Span>,
    /// SQL Server: FROM-clause `(alias, table)` pairs the MATCH labels come
    /// from.
    pub aliases: Vec<(String, String)>,
}

impl GraphSite {
    fn new(kind: SiteKind, span: Span, statement: Span, syntax: PatternSyntax) -> Self {
        Self {
            kind,
            span,
            statement,
            syntax,
            graph_name: None,
            graph_name_span: None,
            body: span,
            match_span: None,
            columns: None,
            patterns: Vec::new(),
            references: Vec::new(),
            aliases: Vec::new(),
        }
    }

    /// The pattern whose text covers `offset` (caret just after counts).
    pub fn pattern_at(&self, offset: usize) -> Option<&SitePattern> {
        self.patterns.iter().find(|p| p.span().touches(offset))
    }
}

/// Cheap pre-check: can `text` contain a graph site at all? Lets callers on
/// hot paths skip statement splitting for ordinary SQL (including `WHEN
/// MATCHED`, `match_id`, or `property_id` without `graph`).
pub fn may_contain_graph(text: &str, host: Host) -> bool {
    match host {
        Host::Commands => contains_ci(text.as_bytes(), b"graph."),
        Host::Sql(dialect) => may_contain_sql_graph(text.as_bytes(), Some(dialect)),
    }
}

/// Cheap pre-check across all SQL dialects when the dialect is not yet known.
pub(crate) fn may_contain_any_sql_graph(text: &str) -> bool {
    may_contain_sql_graph(text.as_bytes(), None)
}

/// Single-pass whole-word scan for SQL graph triggers:
/// - `graph_table` (any dialect)
/// - both `property` and `graph` (DDL, any dialect)
/// - `cypher` (PostgreSQL AGE, or unknown dialect)
/// - whole-word `match` (SQL Server `MATCH(...)` or bare Cypher `MATCH`)
fn may_contain_sql_graph(b: &[u8], dialect: Option<Dialect>) -> bool {
    let check_cypher = dialect.is_none() || dialect == Some(Dialect::Postgres);
    let mut saw_property = false;
    let mut saw_graph = false;
    let mut i = 0usize;
    while i < b.len() {
        if !is_word_byte(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < b.len() && is_word_byte(b[i]) {
            i += 1;
        }
        let word = &b[start..i];
        match word.len() {
            5 => {
                if word.eq_ignore_ascii_case(b"match") {
                    return true;
                }
                if word.eq_ignore_ascii_case(b"graph") {
                    if saw_property {
                        return true;
                    }
                    saw_graph = true;
                }
            }
            6 if check_cypher && word.eq_ignore_ascii_case(b"cypher") => return true,
            8 if word.eq_ignore_ascii_case(b"property") => {
                if saw_graph {
                    return true;
                }
                saw_property = true;
            }
            11 if word.eq_ignore_ascii_case(b"graph_table") => return true,
            _ => {}
        }
    }
    false
}

/// Every graph site in `text`.
pub fn find_graph_sites(text: &str, host: Host) -> Vec<GraphSite> {
    if !may_contain_graph(text, host) {
        return Vec::new();
    }
    match host {
        Host::Commands => falkor_sites(text, None),
        Host::Sql(dialect) => split_statements(text, dialect)
            .into_iter()
            .flat_map(|stmt| statement_sites(text, stmt, dialect))
            .collect(),
    }
}

/// The site under the caret, scanning only the caret's statement (or line,
/// in a command editor). This is what IntelliSense calls per keystroke.
pub fn site_at(text: &str, cursor: usize, host: Host) -> Option<GraphSite> {
    let cursor = text.floor_char_boundary(cursor);
    match host {
        Host::Commands => {
            let start = text[..cursor].rfind('\n').map_or(0, |i| i + 1);
            let end = text[cursor..].find('\n').map_or(text.len(), |i| cursor + i);
            falkor_sites(text, Some(Span::new(start, end)))
                .into_iter()
                .find(|s| s.span.touches(cursor))
        }
        Host::Sql(dialect) => {
            if !may_contain_graph(text, host) {
                return None;
            }
            let stmt = statement_at(text, cursor, dialect)?;
            if !may_contain_graph(stmt.slice(text), host) {
                return None;
            }
            statement_sites(text, stmt, dialect)
                .into_iter()
                .filter(|s| s.span.touches(cursor))
                // Innermost first: a GRAPH_TABLE inside a CTE statement.
                .min_by_key(|s| s.span.len())
        }
    }
}

/// The statement span containing `cursor` (touching counts).
pub fn statement_at(text: &str, cursor: usize, dialect: Dialect) -> Option<Span> {
    let stmts = split_statements(text, dialect);
    stmts
        .iter()
        .copied()
        .find(|s| s.touches(cursor))
        .or_else(|| stmts.last().copied().filter(|s| s.end <= cursor))
}

fn falkor_sites(text: &str, only: Option<Span>) -> Vec<GraphSite> {
    let mut out = Vec::new();
    let mut start = only.map_or(0, |s| s.start);
    let limit = only.map_or(text.len(), |s| s.end);
    while start <= limit {
        let end = text[start..limit].find('\n').map_or(limit, |i| start + i);
        let line = &text[start..end];
        if let Some(cmd) = parse_falkor_command(line) {
            let span = Span::new(start, end);
            let mut site = GraphSite::new(SiteKind::FalkorQuery, span, span, PatternSyntax::Cypher);
            if let Some((name, s)) = cmd.graph_name {
                site.graph_name = Some(name);
                site.graph_name_span = Some(s.shifted(start));
            }
            if let Some(q) = cmd.query_span {
                let q = q.shifted(start);
                site.body = q;
                let (patterns, refs) = cypher_patterns(text, q);
                site.patterns = patterns;
                site.references = refs;
            }
            out.push(site);
        }
        if end >= limit {
            break;
        }
        start = end + 1;
    }
    out
}

/// Spans of the `CREATE / ALTER / DROP PROPERTY GRAPH` statements in
/// `text`, without running the other locators.
pub fn ddl_sites(text: &str, dialect: Dialect) -> Vec<Span> {
    split_statements(text, dialect)
        .into_iter()
        .filter_map(|stmt| {
            ddl_start(stmt.slice(text)).map(|at| Span::new(stmt.start + at, stmt.end))
        })
        .collect()
}

/// Offset of the first word when `s` is a property graph DDL statement.
fn ddl_start(s: &str) -> Option<usize> {
    let words = leading_words(s, 6);
    let w = |i: usize| words.get(i).map(|(w, _)| w.as_str()).unwrap_or("");
    let is = |i: usize, kw: &str| w(i).eq_ignore_ascii_case(kw);
    let mut k = 0;
    if is(0, "create") {
        k = 1;
        if is(1, "or") && is(2, "replace") {
            k = 3;
        }
        if is(k, "temp") || is(k, "temporary") {
            k += 1;
        }
    } else if is(0, "alter") || is(0, "drop") {
        k = 1;
    }
    (k > 0 && is(k, "property") && is(k + 1, "graph")).then(|| words[0].1)
}

fn statement_sites(text: &str, stmt: Span, dialect: Dialect) -> Vec<GraphSite> {
    let s = stmt.slice(text);
    if let Some(at) = ddl_start(s) {
        let span = Span::new(stmt.start + at, stmt.end);
        return vec![GraphSite::new(
            SiteKind::Ddl,
            span,
            stmt,
            PatternSyntax::SqlPgq,
        )];
    }
    let words = leading_words(s, 2);
    let w = |i: usize| words.get(i).map(|(w, _)| w.as_str()).unwrap_or("");
    let is = |i: usize, kw: &str| w(i).eq_ignore_ascii_case(kw);
    if is(0, "match") || (is(0, "optional") && is(1, "match")) {
        let start = stmt.start + words[0].1;
        let span = Span::new(start, stmt.end);
        let mut site = GraphSite::new(SiteKind::BareCypher, span, stmt, PatternSyntax::Cypher);
        let (patterns, refs) = cypher_patterns(text, span);
        site.patterns = patterns;
        site.references = refs;
        return vec![site];
    }

    let bytes = s.as_bytes();
    let mut out = Vec::new();
    if contains_ci(bytes, b"graph_table") {
        for call in find_graph_table_calls(s) {
            let at = stmt.start;
            let mut site = GraphSite::new(
                SiteKind::GraphTable,
                call.span.shifted(at),
                stmt,
                PatternSyntax::SqlPgq,
            );
            site.body = call.body_span.shifted(at);
            if let Some((name, span)) = call.graph_name {
                site.graph_name = Some(unquote_last(&name));
                site.graph_name_span = Some(span.shifted(at));
            }
            site.match_span = call.match_span.map(|m| m.shifted(at));
            site.columns = call.columns_span.map(|c| c.shifted(at));
            if let Some(c) = site.columns {
                site.references.push(c);
            }
            if site.match_span.is_some() {
                site.patterns.push(SitePattern {
                    base: call.pattern_span.start + at,
                    parse: call.pattern,
                });
            }
            out.push(site);
        }
    }
    if dialect == Dialect::Postgres && contains_ci(bytes, b"cypher") {
        for call in find_age_cypher_calls(s) {
            let at = stmt.start;
            let mut site = GraphSite::new(
                SiteKind::AgeCypher,
                call.span.shifted(at),
                stmt,
                PatternSyntax::Cypher,
            );
            if let Some((name, span)) = call.graph_name {
                site.graph_name = Some(name);
                site.graph_name_span = Some(span.shifted(at));
            }
            let q = call.query_span.shifted(at);
            site.body = q;
            let (patterns, refs) = cypher_patterns(text, q);
            site.patterns = patterns;
            site.references = refs;
            out.push(site);
        }
    }
    if dialect == Dialect::SqlServer && contains_ci(bytes, b"match") {
        let calls = find_sqlserver_match_calls(s);
        for call in calls {
            // The FROM list of the (sub)query the MATCH sits in.
            let aliases = from_aliases(enclosing_scope(s, call.span.start));
            let pairs: Vec<(&str, &str)> = aliases
                .iter()
                .map(|(a, t)| (a.as_str(), t.as_str()))
                .collect();
            {
                let at = stmt.start;
                let mut site = GraphSite::new(
                    SiteKind::SqlServerMatch,
                    call.span.shifted(at),
                    stmt,
                    PatternSyntax::SqlServerMatch,
                );
                site.body = call.body_span.shifted(at);
                site.patterns.push(SitePattern {
                    base: site.body.start,
                    parse: parse_sqlserver_match(call.body_span.slice(s), &pairs),
                });
                site.aliases = aliases.clone();
                out.push(site);
            }
        }
    }
    out
}

/// Parse every `MATCH` clause of a Cypher query in `text[body]`; the rest of
/// the body is reference text.
pub(crate) fn cypher_patterns(text: &str, body: Span) -> (Vec<SitePattern>, Vec<Span>) {
    let q = body.slice(text);
    let b = q.as_bytes();
    let mut patterns = Vec::new();
    let mut refs = Vec::new();
    let mut i = 0;
    while i <= b.len() {
        let Some(m) = find_word(q, i, "match") else {
            if i < b.len() {
                refs.push(Span::new(body.start + i, body.end));
            }
            break;
        };
        if m > i {
            refs.push(Span::new(body.start + i, body.start + m));
        }
        let after = m + 5;
        let parse = parse_cypher_pattern(&q[after..]);
        let end = after + parse.end;
        patterns.push(SitePattern {
            base: body.start + after,
            parse,
        });
        i = end.max(after);
        if i >= b.len() {
            break;
        }
    }
    (patterns, refs)
}

/// Byte offset of the next whole-word, case-insensitive `word` at or after
/// `from` that is outside strings and comments.
fn find_word(text: &str, from: usize, word: &str) -> Option<usize> {
    let b = text.as_bytes();
    let w = word.len();
    let mut i = from;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                i = skip_quoted(b, i, b[i]);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'/') || b.get(i + 1) == Some(&b'*') => {
                i = skip_comment(b, i);
                continue;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = skip_comment(b, i);
                continue;
            }
            _ => {}
        }
        if i + w <= b.len()
            && b[i..i + w].eq_ignore_ascii_case(word.as_bytes())
            && (i == 0 || !is_word_byte(b[i - 1]))
            && b.get(i + w).is_none_or(|c| !is_word_byte(*c))
        {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn skip_quoted(b: &[u8], i: usize, q: u8) -> usize {
    let mut j = i + 1;
    while j < b.len() {
        if b[j] == b'\\' && q != b'`' {
            j += 2;
            continue;
        }
        if b[j] == q {
            if b.get(j + 1) == Some(&q) {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    b.len()
}

fn skip_comment(b: &[u8], i: usize) -> usize {
    if b.get(i + 1) == Some(&b'*') {
        let mut j = i + 2;
        while j + 1 < b.len() {
            if b[j] == b'*' && b[j + 1] == b'/' {
                return j + 2;
            }
            j += 1;
        }
        return b.len();
    }
    let mut j = i;
    while j < b.len() && b[j] != b'\n' {
        j += 1;
    }
    j
}

pub(crate) fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    hay.len() >= needle.len()
        && hay
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

/// Strip one level of quoting from the last part of a dotted name
/// (`"Social"` → `Social`, `s.g` → `g`).
pub(crate) fn unquote_last(name: &str) -> String {
    let last = name.rsplit('.').next().unwrap_or(name).trim();
    let t = last
        .strip_prefix(['"', '`', '['])
        .unwrap_or(last)
        .trim_end_matches(['"', '`', ']']);
    t.to_string()
}

/// The first `n` words of `s` with their offsets, skipping whitespace and
/// comments. Stops at the first non-word byte that is not a separator.
fn leading_words(s: &str, n: usize) -> Vec<(String, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() && out.len() < n {
        if b[i].is_ascii_whitespace() {
            i += 1;
        } else if (b[i] == b'-' && b.get(i + 1) == Some(&b'-'))
            || (b[i] == b'/' && b.get(i + 1) == Some(&b'*'))
        {
            i = skip_comment(b, i);
        } else if is_word_byte(b[i]) {
            let start = i;
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            out.push((s[start..i].to_string(), start));
        } else {
            break;
        }
    }
    out
}

/// Split `text` into statements: `;` at paren depth 0 and SQL Server `GO`
/// lines end one. Strings, quoted names, comments and PostgreSQL dollar
/// quotes never split. Empty statements are dropped; each span excludes the
/// separator.
pub fn split_statements(text: &str, dialect: Dialect) -> Vec<Span> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth: i32 = 0;
    let mut i = 0;
    let mut line_start = true;
    let push = |out: &mut Vec<Span>, s: usize, e: usize| {
        if text[s..e].trim().is_empty() {
            return;
        }
        out.push(Span::new(s, e));
    };
    while i < b.len() {
        let c = b[i];
        if line_start && dialect == Dialect::SqlServer {
            // `GO` alone on a line (optionally with a count).
            let mut j = i;
            while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                j += 1;
            }
            if j + 2 <= b.len()
                && b[j..j + 2].eq_ignore_ascii_case(b"go")
                && b.get(j + 2).is_none_or(|c| !is_word_byte(*c))
            {
                let mut k = j + 2;
                while k < b.len()
                    && b[k] != b'\n'
                    && (b[k].is_ascii_whitespace() || b[k].is_ascii_digit())
                {
                    k += 1;
                }
                if k >= b.len() || b[k] == b'\n' {
                    push(&mut out, start, i);
                    start = k.min(b.len());
                    i = k;
                    depth = 0;
                    continue;
                }
            }
        }
        line_start = false;
        match c {
            b'\n' => {
                line_start = true;
                i += 1;
            }
            b'\'' => i = skip_quoted(b, i, b'\''),
            b'"' => i = skip_quoted(b, i, b'"'),
            b'`' if dialect == Dialect::MySql || dialect == Dialect::Sqlite => {
                i = skip_quoted(b, i, b'`')
            }
            b'[' if dialect == Dialect::SqlServer => {
                i = b[i..]
                    .iter()
                    .position(|&x| x == b']' || x == b'\n')
                    .map_or(b.len(), |p| i + p + 1)
            }
            b'-' if b.get(i + 1) == Some(&b'-') => i = skip_comment(b, i),
            b'/' if b.get(i + 1) == Some(&b'*') => i = skip_comment(b, i),
            b'#' if dialect == Dialect::MySql => i = skip_comment(b, i),
            b'$' if dialect == Dialect::Postgres => match dollar_tag(b, i) {
                Some(len) => {
                    let tag = &b[i..i + len];
                    let body = i + len;
                    i = b[body..]
                        .windows(len)
                        .position(|w| w == tag)
                        .map_or(b.len(), |p| body + p + len);
                }
                None => i += 1,
            },
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = (depth - 1).max(0);
                i += 1;
            }
            b';' if depth == 0 => {
                push(&mut out, start, i);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    push(&mut out, start, b.len());
    out
}

fn dollar_tag(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
        if j == i + 1 && b[j].is_ascii_digit() {
            return None;
        }
        j += 1;
    }
    (b.get(j) == Some(&b'$')).then_some(j + 1 - i)
}

/// The text of the innermost parenthesised scope around `offset` (the whole
/// text at depth 0), so a MATCH in a derived table reads its own FROM list.
fn enclosing_scope(s: &str, offset: usize) -> &str {
    let b = s.as_bytes();
    let mut stack: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < offset.min(b.len()) {
        match b[i] {
            b'\'' => {
                i = skip_quoted(b, i, b'\'');
                continue;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = skip_comment(b, i);
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = skip_comment(b, i);
                continue;
            }
            b'(' => stack.push(i),
            b')' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    let Some(open) = stack.pop() else {
        return s;
    };
    let mut depth = 0i32;
    let mut j = open;
    while j < b.len() {
        match b[j] {
            b'\'' => {
                j = skip_quoted(b, j, b'\'');
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return &s[open + 1..j];
                }
            }
            _ => {}
        }
        j += 1;
    }
    &s[open + 1..]
}

/// `(alias, table)` pairs from a statement's FROM / JOIN list; a table with
/// no alias maps to itself. Good enough for SQL Server graph queries, which
/// list their node and edge tables comma-separated.
pub(crate) fn from_aliases(stmt: &str) -> Vec<(String, String)> {
    const STOP: &[&str] = &[
        "where",
        "group",
        "order",
        "having",
        "option",
        "union",
        "except",
        "intersect",
        "for",
    ];
    const JOINS: &[&str] = &[
        "join", "inner", "left", "right", "full", "outer", "cross", "apply",
    ];
    let mut out: Vec<(String, String)> = Vec::new();
    let Some(from) = find_word(stmt, 0, "from") else {
        return out;
    };
    let b = stmt.as_bytes();
    let mut i = from + 4;
    // Words of the current item.
    let mut item: Vec<String> = Vec::new();
    let mut in_on = false;
    let flush = |item: &mut Vec<String>, out: &mut Vec<(String, String)>| {
        if let Some(table) = item.first() {
            let table_name = unquote_last(table);
            let alias = item
                .iter()
                .skip(1)
                .find(|w| !w.eq_ignore_ascii_case("as"))
                .map(|a| unquote_last(a))
                .unwrap_or_else(|| table_name.clone());
            out.push((alias, table_name));
        }
        item.clear();
    };
    let mut depth = 0i32;
    while i < b.len() {
        let c = b[i];
        if c == b'(' {
            depth += 1;
            i += 1;
            continue;
        }
        if c == b')' {
            depth -= 1;
            i += 1;
            if depth < 0 {
                break;
            }
            continue;
        }
        if depth > 0 {
            i += 1;
            continue;
        }
        if c == b'\'' {
            i = skip_quoted(b, i, b'\'');
            continue;
        }
        if c == b'-' && b.get(i + 1) == Some(&b'-') || c == b'/' && b.get(i + 1) == Some(&b'*') {
            i = skip_comment(b, i);
            continue;
        }
        if c == b',' {
            flush(&mut item, &mut out);
            in_on = false;
            i += 1;
            continue;
        }
        if is_word_byte(c) || c == b'[' || c == b'"' || c == b'#' || c == b'@' {
            let start = i;
            loop {
                if i < b.len() && (b[i] == b'[' || b[i] == b'"') {
                    let close = if b[i] == b'[' { b']' } else { b'"' };
                    i += 1;
                    while i < b.len() && b[i] != close {
                        i += 1;
                    }
                    i = (i + 1).min(b.len());
                } else {
                    while i < b.len() && (is_word_byte(b[i]) || b[i] == b'#' || b[i] == b'@') {
                        i += 1;
                    }
                }
                if i < b.len() && b[i] == b'.' {
                    i += 1;
                    continue;
                }
                break;
            }
            let word = &stmt[start..i];
            let lower = word.to_ascii_lowercase();
            // `Knows FOR PATH AS e` (SQL Server SHORTEST_PATH tables).
            if lower == "for"
                && stmt[i..]
                    .trim_start()
                    .get(..4)
                    .is_some_and(|w| w.eq_ignore_ascii_case("path"))
            {
                i = stmt.len() - stmt[i..].trim_start().len() + 4;
                continue;
            }
            if STOP.contains(&lower.as_str()) {
                break;
            }
            if JOINS.contains(&lower.as_str()) {
                flush(&mut item, &mut out);
                in_on = false;
                continue;
            }
            if lower == "on" {
                flush(&mut item, &mut out);
                in_on = true;
                continue;
            }
            if !in_on && item.len() < 3 {
                item.push(word.to_string());
            }
            if i == start {
                i += 1;
            }
            continue;
        }
        if c == b';' {
            break;
        }
        i += 1;
    }
    flush(&mut item, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PG: Host = Host::Sql(Dialect::Postgres);

    #[test]
    fn finds_each_site_kind() {
        let sql = "CREATE PROPERTY GRAPH social VERTEX TABLES (person);\n\
                   SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[e IS Knows]->(b) COLUMNS (a.name)) g;\n\
                   SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:KNOWS]->(b) RETURN b $$) AS (b agtype);\n\
                   MATCH (n:Person) RETURN n.name;\n\
                   DROP PROPERTY GRAPH IF EXISTS social;";
        let sites = find_graph_sites(sql, PG);
        let kinds: Vec<_> = sites.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            vec![
                SiteKind::Ddl,
                SiteKind::GraphTable,
                SiteKind::AgeCypher,
                SiteKind::BareCypher,
                SiteKind::Ddl
            ]
        );
        let gt = &sites[1];
        assert_eq!(gt.graph_name.as_deref(), Some("social"));
        assert_eq!(gt.patterns.len(), 1);
        assert_eq!(gt.columns.unwrap().slice(sql), "a.name");
        let p = &gt.patterns[0];
        let v = p.parse.pattern.vertices()[0];
        assert_eq!(v.span.shifted(p.base).slice(sql), "(a IS Person)");
        let age = &sites[2];
        assert_eq!(age.graph_name.as_deref(), Some("social"));
        assert_eq!(age.patterns.len(), 1);
        assert!(
            age.references
                .iter()
                .any(|r| r.slice(sql).contains("RETURN b"))
        );
        assert!(sites[3].references[0].slice(sql).contains("n.name"));
    }

    #[test]
    fn cypher_with_several_match_clauses() {
        let q =
            "MATCH (a:Person)-[:KNOWS]->(b) MATCH (b)-[:KNOWS]->(c) WHERE c.age > 3 RETURN a, c";
        let (pats, refs) = cypher_patterns(q, Span::new(0, q.len()));
        assert_eq!(pats.len(), 2);
        assert!(refs.iter().any(|r| r.slice(q).contains("RETURN a, c")));
        let where_in_pattern = pats[1]
            .parse
            .pattern
            .where_clause
            .as_ref()
            .is_some_and(|w| w.text.contains("c.age"));
        assert!(where_in_pattern || refs.iter().any(|r| r.slice(q).contains("c.age")));
    }

    #[test]
    fn sqlserver_match_gets_from_aliases() {
        let sql = "SELECT p2.name FROM Person p1, friendOf AS f, Person p2, Likes WHERE MATCH(p1-(f)->p2-(Likes)->p1)";
        let sites = find_graph_sites(sql, Host::Sql(Dialect::SqlServer));
        assert_eq!(sites.len(), 1);
        let s = &sites[0];
        assert_eq!(
            s.aliases,
            vec![
                ("p1".into(), "Person".into()),
                ("f".into(), "friendOf".into()),
                ("p2".into(), "Person".into()),
                ("Likes".into(), "Likes".into()),
            ]
        );
        assert!(
            s.patterns[0].parse.is_ok(),
            "{:?}",
            s.patterns[0].parse.errors
        );
        // MySQL full-text MATCH is never a graph site.
        assert!(
            find_graph_sites(
                "SELECT * FROM t WHERE MATCH(title) AGAINST ('x')",
                Host::Sql(Dialect::MySql)
            )
            .is_empty()
        );
    }

    #[test]
    fn join_syntax_aliases() {
        let a = from_aliases("SELECT 1 FROM Person AS x, Knows FOR PATH AS e WHERE 1=1");
        assert_eq!(
            a,
            vec![("x".into(), "Person".into()), ("e".into(), "Knows".into())]
        );
        let a = from_aliases(
            "SELECT * FROM dbo.Person AS p JOIN [dbo].[Knows] k ON k.a = p.id LEFT OUTER JOIN Person q ON 1=1 WHERE x",
        );
        assert_eq!(
            a,
            vec![
                ("p".into(), "Person".into()),
                ("k".into(), "Knows".into()),
                ("q".into(), "Person".into())
            ]
        );
    }

    #[test]
    fn statement_split_respects_quotes_and_go() {
        let sql = "select ';' ; select $$ ; $$; select (1;2)\nGO\nselect 3";
        let pg: Vec<_> = split_statements(sql, Dialect::Postgres)
            .iter()
            .map(|s| s.slice(sql).trim().to_string())
            .collect();
        assert_eq!(pg[0], "select ';'");
        assert_eq!(pg[1], "select $$ ; $$");
        let ms: Vec<_> = split_statements("select 1\nGO\nselect 2", Dialect::SqlServer)
            .iter()
            .map(|s| s.slice("select 1\nGO\nselect 2").trim().to_string())
            .collect();
        assert_eq!(ms, vec!["select 1", "select 2"]);
    }

    #[test]
    fn site_at_caret_and_falkor_lines() {
        let sql = "select 1;\nselect * from graph_table(g match (a is ";
        let s = site_at(sql, sql.len(), PG).unwrap();
        assert_eq!(s.kind, SiteKind::GraphTable);
        assert!(site_at(sql, 3, PG).is_none());
        let cmds = "SET a 1\nGRAPH.QUERY social \"MATCH (a:Person) RETURN a.name\"\n";
        let caret = cmds.find("RETURN").unwrap();
        let f = site_at(cmds, caret, Host::Commands).unwrap();
        assert_eq!(f.kind, SiteKind::FalkorQuery);
        assert_eq!(f.graph_name.as_deref(), Some("social"));
        assert_eq!(f.patterns.len(), 1);
        assert!(site_at(cmds, 2, Host::Commands).is_none());
    }

    #[test]
    fn garbage_never_panics() {
        for s in [
            "",
            ";",
            "graph_table(",
            "match",
            "match (",
            "create property",
            "cypher('",
            "GRAPH.",
            "select * from x where match(",
            "é match (é)",
            "$$",
            "'",
            "/*",
            "--",
            "go\n",
        ] {
            for host in [PG, Host::Sql(Dialect::SqlServer), Host::Commands] {
                let _ = find_graph_sites(s, host);
                for c in 0..=s.len() {
                    if s.is_char_boundary(c) {
                        let _ = site_at(s, c, host);
                    }
                }
            }
        }
    }

    #[test]
    fn site_at_tolerates_a_caret_inside_a_char() {
        let s = "GRAPH.QUERY g \"MATCH (a:日本) RETURN a\"\nSELECT 'é' FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.x))";
        for host in [PG, Host::Commands] {
            for c in 0..=s.len() + 1 {
                let _ = site_at(s, c, host);
            }
        }
    }

    #[test]
    fn may_contain_graph_skips_ordinary_sql_lookalikes() {
        let merge_sql = "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET match_id = s.property_id";
        for d in [
            Dialect::Postgres,
            Dialect::SqlServer,
            Dialect::MySql,
            Dialect::Oracle,
            Dialect::Sqlite,
        ] {
            assert!(!may_contain_graph(merge_sql, Host::Sql(d)), "{d:?}");
        }
        assert!(!may_contain_any_sql_graph(merge_sql));
        assert!(!may_contain_graph(
            "SELECT cypher FROM notes",
            Host::Sql(Dialect::SqlServer)
        ));
        assert!(may_contain_graph(
            "SELECT * FROM cypher('g', $$ MATCH (n) RETURN n $$)",
            Host::Sql(Dialect::Postgres)
        ));
        assert!(may_contain_graph(
            "CREATE PROPERTY GRAPH g VERTEX TABLES (t)",
            PG
        ));
        assert!(may_contain_graph(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id))",
            PG
        ));
        assert!(may_contain_graph(
            "SELECT 1 FROM a, b WHERE MATCH(a-(e)->b)",
            Host::Sql(Dialect::SqlServer)
        ));
    }
}

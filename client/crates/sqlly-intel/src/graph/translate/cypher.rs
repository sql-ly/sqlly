//! Cypher to SQL/PGQ and SQL Server MATCH (feature 15).
//!
//! Input is one statement: a plain Cypher read query (`MATCH … [WHERE …]
//! [WITH …] RETURN … [ORDER BY …] [SKIP …] [LIMIT …]`), an Apache AGE
//! `SELECT * FROM cypher('g', $$ … $$) AS (…)` call, or a FalkorDB
//! `GRAPH.QUERY g "…"` line. Output is a SQL/PGQ `GRAPH_TABLE` query
//! (PostgreSQL 19, Oracle 23ai, DuckPGQ) or a SQL Server `MATCH` query.
//!
//! The rules, in the order a reader of the output meets them:
//! - Labels and relationship types resolve case-insensitively against the
//!   property graph (picked by name, else the only one, else by labels
//!   used); the header comment lists every spelling that changed.
//! - `{name: 'Ada'}` maps and element `WHERE`s become element predicates.
//! - `WHERE` conjuncts go inside `GRAPH_TABLE` when they only touch the
//!   pattern, so the engine can push them into the match.
//! - A node compared with a node (`a <> b`, `count(DISTINCT a)`) compares
//!   the vertex KEY: SQL/PGQ cannot return an element reference.
//! - A pattern predicate (`NOT (a)-[:X]->(b)`, `exists(…)`, `EXISTS {…}`)
//!   becomes `EXISTS` over the edge table outside `GRAPH_TABLE`, with a
//!   comment saying why.
//! - Aggregates group by the other projected expressions, as Cypher does
//!   implicitly. One `WITH` stage becomes a derived table.
//! - Anything with no faithful SQL form (`OPTIONAL MATCH`, writes, `UNWIND`,
//!   path functions, regexes outside PostgreSQL…) is not guessed: it is left
//!   out and named in a `NOT CONVERTED` comment and a [`TranslateNote`].

use super::{
    NoteSeverity, TranslateNote, graph_sql_name, ident, native_path_quantifiers, pick_graph,
    qualified_sql_name, sql_tokens,
};
use serde::Serialize;
use sqlly_lang::graph::locate::{find_age_cypher_calls, parse_falkor_command};
use sqlly_lang::graph::pattern::{
    EdgeDirection, ElementFiller, GraphPattern, Ident, LabelExpr, PathElement, RenderWarning,
    Snippet, parse_cypher_pattern, render_pattern,
};
use sqlly_lang::graph::{GraphDialect, PatternSyntax, PropertyGraph, name_eq};
use sqlly_lang::sqlmodel::Dialect;
use std::collections::BTreeMap;

/// What the converter produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum CypherTarget {
    /// SQL/PGQ `GRAPH_TABLE` in the given dialect's SQL (PgPgq, OraclePgq or
    /// DuckPgq; anything else is treated as PostgreSQL SQL/PGQ).
    Pgq(GraphDialect),
    /// SQL Server graph tables: `FROM node, edge … WHERE MATCH(…)`.
    SqlServerMatch,
}

impl CypherTarget {
    fn dialect(self) -> Dialect {
        match self {
            CypherTarget::Pgq(GraphDialect::OraclePgq) => Dialect::Oracle,
            CypherTarget::Pgq(_) => Dialect::Postgres,
            CypherTarget::SqlServerMatch => Dialect::SqlServer,
        }
    }

    fn graph_dialect(self) -> GraphDialect {
        match self {
            CypherTarget::Pgq(d @ (GraphDialect::OraclePgq | GraphDialect::DuckPgq)) => d,
            CypherTarget::Pgq(_) => GraphDialect::PgPgq,
            CypherTarget::SqlServerMatch => GraphDialect::SqlServer,
        }
    }

    /// The target that fits a connection's graph dialect.
    pub fn for_dialect(d: GraphDialect) -> CypherTarget {
        match d {
            GraphDialect::SqlServer => CypherTarget::SqlServerMatch,
            GraphDialect::OraclePgq | GraphDialect::DuckPgq => CypherTarget::Pgq(d),
            _ => CypherTarget::Pgq(GraphDialect::PgPgq),
        }
    }
}

/// Where the Cypher came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum CypherSource {
    Plain,
    /// Apache AGE `cypher('graph', $$ … $$) AS (col agtype, …)`.
    Age {
        graph: Option<String>,
        columns: Vec<String>,
    },
    /// FalkorDB `GRAPH.QUERY graph "…"`.
    Falkor {
        graph: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CypherConversion {
    pub sql: String,
    pub notes: Vec<TranslateNote>,
    pub source: CypherSource,
    /// Display name of the property graph the labels were checked against.
    pub graph: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, thiserror::Error)]
pub enum CypherError {
    #[error("the text is not a Cypher query")]
    NotCypher,
    #[error("the query has no MATCH clause")]
    NoMatch,
    #[error("the query has no RETURN clause")]
    NoReturn,
    #[error("the MATCH pattern does not parse: {0}")]
    Pattern(String),
    #[error("SQL Server needs a node or edge table for every element; {0} has no label")]
    MissingTable(String),
}

impl CypherError {
    /// Stable key for `graph.convert.error.<key>`.
    pub fn key(&self) -> &'static str {
        match self {
            CypherError::NotCypher => "not_cypher",
            CypherError::NoMatch => "no_match",
            CypherError::NoReturn => "no_return",
            CypherError::Pattern(_) => "pattern",
            CypherError::MissingTable(_) => "missing_table",
        }
    }
}

// ---- detection --------------------------------------------------------

/// Cheap check for menus: does the statement look like Cypher (plain, AGE
/// or FalkorDB)?
pub fn looks_like_cypher(statement: &str) -> bool {
    let t = skip_leading_comments(statement);
    let lower_start = |w: &str| {
        t.len() >= w.len()
            && t.as_bytes()[..w.len()].eq_ignore_ascii_case(w.as_bytes())
            && t.as_bytes()
                .get(w.len())
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
    };
    if lower_start("match") || lower_start("optional") {
        return t.contains('(');
    }
    if lower_start("graph.query") || lower_start("graph.ro_query") {
        return true;
    }
    !find_age_cypher_calls(statement).is_empty()
}

fn skip_leading_comments(s: &str) -> &str {
    let mut t = s.trim_start();
    loop {
        if let Some(rest) = t.strip_prefix("--").or_else(|| t.strip_prefix("//")) {
            t = rest
                .split_once('\n')
                .map(|x| x.1)
                .unwrap_or("")
                .trim_start();
        } else if let Some(rest) = t.strip_prefix("/*") {
            t = rest
                .split_once("*/")
                .map(|x| x.1)
                .unwrap_or("")
                .trim_start();
        } else {
            return t;
        }
    }
}

/// Split the statement into the Cypher text and where it came from.
fn unwrap_source(statement: &str) -> Result<(String, CypherSource), CypherError> {
    if let Some(call) = find_age_cypher_calls(statement).into_iter().next() {
        let body = call.query_span.slice(statement).to_string();
        let columns = age_columns(&statement[call.span.end.min(statement.len())..]);
        return Ok((
            body,
            CypherSource::Age {
                graph: call.graph_name.map(|(n, _)| unquote_name(&n)),
                columns,
            },
        ));
    }
    let trimmed = skip_leading_comments(statement).trim_end();
    let trimmed = trimmed.trim_end_matches(';').trim_end();
    if let Some(cmd) = parse_falkor_command(trimmed)
        && (cmd.command == "GRAPH.QUERY" || cmd.command == "GRAPH.RO_QUERY")
    {
        let q = cmd.query_span.map(|s| s.slice(trimmed)).unwrap_or_default();
        return Ok((
            q.replace("\\\"", "\"").replace("\\\\", "\\"),
            CypherSource::Falkor {
                graph: cmd.graph_name.map(|(n, _)| unquote_name(&n)),
            },
        ));
    }
    if looks_like_cypher(trimmed) {
        return Ok((trimmed.to_string(), CypherSource::Plain));
    }
    Err(CypherError::NotCypher)
}

fn unquote_name(n: &str) -> String {
    n.trim_matches(|c| c == '\'' || c == '"' || c == '`')
        .to_string()
}

/// Column names from `AS (a agtype, b agtype)` after an AGE call.
fn age_columns(rest: &str) -> Vec<String> {
    let toks = sql_tokens(rest, Dialect::Postgres);
    if !(toks.first().is_some_and(|t| t.is_word("as"))
        && toks.get(1).is_some_and(|t| t.is_punct("(")))
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut expect_name = true;
    let mut depth = 0usize;
    for t in &toks[2..] {
        if t.is_punct("(") {
            depth += 1;
        } else if t.is_punct(")") {
            if depth == 0 {
                break;
            }
            depth -= 1;
        } else if t.is_punct(",") && depth == 0 {
            expect_name = true;
        } else if expect_name && t.is_name() {
            out.push(t.value.clone());
            expect_name = false;
        }
    }
    out
}

// ---- Cypher tokens ----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CK {
    Word,
    /// Backtick-quoted name.
    QName,
    Str,
    Num,
    Param,
    Punct,
}

#[derive(Debug, Clone)]
struct CTok {
    kind: CK,
    start: usize,
    end: usize,
    /// Decoded value: the name, the string contents, `$` stripped, or the
    /// punctuation itself.
    text: String,
    space_before: bool,
}

impl CTok {
    fn is_kw(&self, w: &str) -> bool {
        self.kind == CK::Word && self.text.eq_ignore_ascii_case(w)
    }

    fn is_p(&self, p: &str) -> bool {
        self.kind == CK::Punct && self.text == p
    }

    fn is_name(&self) -> bool {
        matches!(self.kind, CK::Word | CK::QName)
    }
}

const MULTI_PUNCT: &[&str] = &["<>", "<=", ">=", "=~", "->", "<-", "..", "+=", "!="];

fn ctokens(text: &str) -> Vec<CTok> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut space = false;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            space = true;
            i += 1;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            space = true;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i = text[i + 2..]
                .find("*/")
                .map(|k| i + 2 + k + 2)
                .unwrap_or(b.len());
            space = true;
            continue;
        }
        let start = i;
        let (kind, value) = if c == b'\'' || c == b'"' {
            let mut v = String::new();
            i += 1;
            while i < b.len() && b[i] != c {
                if b[i] == b'\\' && i + 1 < b.len() {
                    let e = b[i + 1];
                    v.push(match e {
                        b'n' => '\n',
                        b't' => '\t',
                        _ => e as char,
                    });
                    i += 2;
                    continue;
                }
                let ch = text[i..].chars().next().unwrap_or('\0');
                v.push(ch);
                i += ch.len_utf8().max(1);
            }
            i = (i + 1).min(b.len());
            (CK::Str, v)
        } else if c == b'`' {
            let mut v = String::new();
            i += 1;
            while i < b.len() {
                if b[i] == b'`' {
                    if b.get(i + 1) == Some(&b'`') {
                        v.push('`');
                        i += 2;
                        continue;
                    }
                    break;
                }
                let ch = text[i..].chars().next().unwrap_or('\0');
                v.push(ch);
                i += ch.len_utf8().max(1);
            }
            i = (i + 1).min(b.len());
            (CK::QName, v)
        } else if c == b'$' {
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            (CK::Param, text[start + 1..i].to_string())
        } else if c.is_ascii_digit() {
            while i < b.len()
                && (b[i].is_ascii_digit()
                    || (b[i] == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit))
                    || b[i] == b'e'
                    || b[i] == b'E')
            {
                i += 1;
            }
            (CK::Num, text[start..i].to_string())
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                i += 1;
            }
            (CK::Word, text[start..i].to_string())
        } else {
            let two = text.get(i..i + 2).unwrap_or("");
            if MULTI_PUNCT.contains(&two) {
                i += 2;
                (CK::Punct, two.to_string())
            } else {
                let ch = text[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8().max(1);
                (CK::Punct, ch.to_string())
            }
        };
        out.push(CTok {
            kind,
            start,
            end: i,
            text: value,
            space_before: space,
        });
        space = false;
    }
    out
}

/// Index of the bracket closing the one at `open`, or `toks.len()`.
fn matching(toks: &[CTok], open: usize) -> usize {
    let (o, c) = match toks[open].text.as_str() {
        "(" => ("(", ")"),
        "[" => ("[", "]"),
        _ => ("{", "}"),
    };
    let mut depth = 0usize;
    for (k, t) in toks.iter().enumerate().skip(open) {
        if t.is_p(o) {
            depth += 1;
        } else if t.is_p(c) {
            depth -= 1;
            if depth == 0 {
                return k;
            }
        }
    }
    toks.len()
}

// ---- clauses ----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClauseKind {
    Match,
    OptionalMatch,
    Where,
    With,
    Return,
    OrderBy,
    Skip,
    Limit,
    Other,
}

#[derive(Debug, Clone)]
struct Clause {
    kind: ClauseKind,
    /// The keyword(s) as written, for notes.
    keyword: String,
    /// Token range of the body (after the keyword).
    body: std::ops::Range<usize>,
    /// Byte range of the whole clause including its keyword.
    bytes: std::ops::Range<usize>,
}

const OTHER_CLAUSES: &[&str] = &[
    "unwind", "create", "merge", "set", "delete", "detach", "remove", "call", "union", "foreach",
    "load", "using", "yield",
];

fn split_clauses(toks: &[CTok]) -> Vec<Clause> {
    let mut heads: Vec<(usize, usize, ClauseKind, String)> = Vec::new();
    let mut depth = 0i32;
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        if t.is_p("(") || t.is_p("[") || t.is_p("{") {
            depth += 1;
        } else if t.is_p(")") || t.is_p("]") || t.is_p("}") {
            depth -= 1;
        }
        if depth == 0 && t.kind == CK::Word {
            let next_is = |w: &str| toks.get(i + 1).is_some_and(|n| n.is_kw(w));
            let head = if t.is_kw("optional") && next_is("match") {
                Some((2, ClauseKind::OptionalMatch, "OPTIONAL MATCH"))
            } else if t.is_kw("order") && next_is("by") {
                Some((2, ClauseKind::OrderBy, "ORDER BY"))
            } else if t.is_kw("match") {
                Some((1, ClauseKind::Match, "MATCH"))
            } else if t.is_kw("where") {
                Some((1, ClauseKind::Where, "WHERE"))
            } else if t.is_kw("with")
                && !(i > 0 && (toks[i - 1].is_kw("starts") || toks[i - 1].is_kw("ends")))
            {
                Some((1, ClauseKind::With, "WITH"))
            } else if t.is_kw("return") {
                Some((1, ClauseKind::Return, "RETURN"))
            } else if t.is_kw("skip") || t.is_kw("offset") {
                Some((1, ClauseKind::Skip, "SKIP"))
            } else if t.is_kw("limit") {
                Some((1, ClauseKind::Limit, "LIMIT"))
            } else if OTHER_CLAUSES.iter().any(|w| t.is_kw(w)) {
                Some((1, ClauseKind::Other, ""))
            } else {
                None
            };
            if let Some((n, kind, kw)) = head {
                let kw = if kw.is_empty() {
                    t.text.to_ascii_uppercase()
                } else {
                    kw.to_string()
                };
                heads.push((i, i + n, kind, kw));
                i += n;
                continue;
            }
        }
        i += 1;
    }
    let mut out = Vec::new();
    for (k, (at, body_start, kind, keyword)) in heads.iter().enumerate() {
        let end = heads.get(k + 1).map(|h| h.0).unwrap_or(toks.len());
        let mut body_end = end;
        // A trailing `;` ends the statement.
        while body_end > *body_start && toks[body_end - 1].is_p(";") {
            body_end -= 1;
        }
        let byte_end = if body_end > *at {
            toks[body_end - 1].end
        } else {
            toks[*at].end
        };
        out.push(Clause {
            kind: *kind,
            keyword: keyword.clone(),
            body: *body_start..body_end,
            bytes: toks[*at].start..byte_end,
        });
    }
    out
}

/// Split a token range at depth-0 occurrences of `sep` (a punct or word).
fn split_top(
    toks: &[CTok],
    range: std::ops::Range<usize>,
    sep: &str,
) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = range.start;
    let mut case_depth = 0i32;
    for k in range.clone() {
        let t = &toks[k];
        if t.is_p("(") || t.is_p("[") || t.is_p("{") {
            depth += 1;
        } else if t.is_p(")") || t.is_p("]") || t.is_p("}") {
            depth -= 1;
        } else if t.is_kw("case") {
            case_depth += 1;
        } else if t.is_kw("end") {
            case_depth -= 1;
        }
        let hit = depth == 0
            && case_depth == 0
            && (t.is_p(sep) || (t.kind == CK::Word && t.text.eq_ignore_ascii_case(sep)));
        if hit {
            out.push(start..k);
            start = k + 1;
        }
    }
    out.push(start..range.end);
    out.retain(|r| r.start < r.end);
    out
}

/// One projection item: `expr [AS alias]`.
#[derive(Debug, Clone)]
struct Item {
    expr: std::ops::Range<usize>,
    alias: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct Projection {
    distinct: bool,
    star: bool,
    items: Vec<Item>,
}

fn projection(toks: &[CTok], body: std::ops::Range<usize>) -> Projection {
    let mut p = Projection::default();
    let mut range = body;
    if range.start < range.end && toks[range.start].is_kw("distinct") {
        p.distinct = true;
        range.start += 1;
    }
    for r in split_top(toks, range, ",") {
        if r.len() == 1 && toks[r.start].is_p("*") {
            p.star = true;
            continue;
        }
        let n = r.end;
        if r.len() >= 3 && toks[n - 2].is_kw("as") && toks[n - 1].is_name() {
            p.items.push(Item {
                expr: r.start..n - 2,
                alias: Some(toks[n - 1].text.clone()),
            });
        } else {
            p.items.push(Item {
                expr: r,
                alias: None,
            });
        }
    }
    p
}

// ---- variables and the model -------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VarKind {
    Vertex,
    Edge,
    Path,
}

#[derive(Debug, Clone)]
struct Var {
    kind: VarKind,
    labels: Vec<String>,
    key: Vec<String>,
    /// Underlying table (model, or the label for SQL Server without one).
    table: Option<(Option<String>, String)>,
    /// Model element alias (vertex/edge table alias), when resolved.
    element: Option<String>,
    /// Under a quantifier: a group variable SQL cannot project.
    quantified: bool,
}

struct Ctx<'a> {
    target: CypherTarget,
    dialect: Dialect,
    model: Option<&'a PropertyGraph>,
    vars: BTreeMap<String, Var>,
    notes: Vec<TranslateNote>,
    /// GRAPH_TABLE COLUMNS: (inner expression, alias).
    columns: Vec<(String, String)>,
    /// Extra projections the WITH stage must carry for the RETURN stage:
    /// (outer expression, alias).
    carried: Vec<(String, String)>,
    /// WITH aliases visible after WITH.
    with_aliases: Vec<String>,
    /// Variables passed through WITH.
    with_vars: Vec<String>,
    warned_keys: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Inside GRAPH_TABLE (pattern WHERE, element predicates).
    Inner,
    /// Outside GRAPH_TABLE, reading its COLUMNS (SQL/PGQ) or the FROM
    /// aliases directly (SQL Server).
    Outer,
    /// After a WITH stage.
    PostWith,
}

fn var_key(map: &BTreeMap<String, Var>, name: &str) -> Option<String> {
    map.keys().find(|k| name_eq(k, name)).cloned()
}

impl Ctx<'_> {
    fn var(&self, name: &str) -> Option<&Var> {
        var_key(&self.vars, name).and_then(|k| self.vars.get(&k))
    }

    fn id(&self, name: &str) -> String {
        ident(self.dialect, name)
    }

    fn note(&mut self, n: TranslateNote) {
        if !self.notes.contains(&n) {
            self.notes.push(n);
        }
    }

    /// The column alias carrying `var.prop` out of GRAPH_TABLE.
    fn column(&mut self, var: &str, prop: &str) -> String {
        let inner = format!("{}.{}", self.id(var), self.id(prop));
        if let Some((_, a)) = self.columns.iter().find(|(e, _)| *e == inner) {
            return a.clone();
        }
        let base: String = format!("{var}_{prop}")
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let mut alias = base.clone();
        let mut n = 2;
        while self.columns.iter().any(|(_, a)| name_eq(a, &alias)) {
            alias = format!("{base}_{n}");
            n += 1;
        }
        self.columns.push((inner, alias.clone()));
        alias
    }

    /// Key columns of a variable, noting an assumed `id` once.
    fn key_of(&mut self, var: &str) -> Vec<String> {
        let Some(v) = self.var(var) else {
            return vec!["id".into()];
        };
        if !v.key.is_empty() {
            return v.key.clone();
        }
        if !self.warned_keys.iter().any(|k| name_eq(k, var)) {
            self.warned_keys.push(var.to_string());
            self.note(TranslateNote::warning(
                "assumed_key",
                format!(
                    "{var} is compared by its key; no property graph says what the key is, so id was assumed."
                ),
            ));
        }
        vec!["id".into()]
    }

    /// `var.prop` in `mode`.
    fn property(&mut self, var: &str, prop: &str, mode: Mode) -> String {
        if self.target == CypherTarget::SqlServerMatch {
            return format!("{}.{}", self.id(var), self.id(prop));
        }
        match mode {
            Mode::Inner => format!("{}.{}", self.id(var), self.id(prop)),
            Mode::Outer => {
                let c = self.column(var, prop);
                format!("g.{}", self.id(&c))
            }
            Mode::PostWith => {
                let c = self.column(var, prop);
                let outer = format!("g.{}", self.id(&c));
                if !self.carried.iter().any(|(_, a)| name_eq(a, &c)) {
                    self.carried.push((outer, c.clone()));
                }
                self.id(&c)
            }
        }
    }

    /// A bare element variable: its key (a row value for composite keys).
    fn element(&mut self, var: &str, mode: Mode) -> String {
        if self.target == CypherTarget::SqlServerMatch {
            let col = match self.var(var).map(|v| v.kind) {
                Some(VarKind::Edge) => "$edge_id",
                _ => "$node_id",
            };
            return format!("{}.{col}", self.id(var));
        }
        if mode == Mode::PostWith && self.with_vars.iter().any(|v| name_eq(v, var)) {
            return self.id(var);
        }
        let key = self.key_of(var);
        let parts: Vec<String> = key.iter().map(|k| self.property(var, k, mode)).collect();
        if parts.len() == 1 {
            parts.into_iter().next().unwrap_or_default()
        } else {
            format!("({})", parts.join(", "))
        }
    }
}

// ---- expressions ------------------------------------------------------

const AGGREGATES: &[&str] = &[
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "collect",
    "stdev",
    "stdevp",
    "percentilecont",
    "percentiledisc",
];

fn is_aggregate(toks: &[CTok], range: std::ops::Range<usize>) -> bool {
    range.clone().any(|k| {
        toks[k].kind == CK::Word
            && AGGREGATES
                .iter()
                .any(|a| toks[k].text.eq_ignore_ascii_case(a))
            && toks.get(k + 1).is_some_and(|n| n.is_p("("))
    })
}

/// Does the range hold a pattern predicate (`(a)-[…]->(b)`, `exists(…)`,
/// `EXISTS {…}`)?
fn has_pattern_predicate(toks: &[CTok], range: std::ops::Range<usize>) -> bool {
    let mut k = range.start;
    while k < range.end {
        if pattern_at(toks, k, range.end).is_some() {
            return true;
        }
        k += 1;
    }
    false
}

/// A pattern predicate starting at `k`: returns (token range of the
/// pattern text, index after the whole construct).
fn pattern_at(toks: &[CTok], k: usize, end: usize) -> Option<(std::ops::Range<usize>, usize)> {
    let t = &toks[k];
    if t.is_kw("exists") {
        let open = k + 1;
        if open >= end {
            return None;
        }
        if toks[open].is_p("{") {
            let close = matching(toks, open);
            let mut body = open + 1..close.min(end);
            if body.start < body.end && toks[body.start].is_kw("match") {
                body.start += 1;
            }
            // `EXISTS {}` has no pattern to translate.
            return (body.start < body.end).then_some((body, (close + 1).min(end)));
        }
        if toks[open].is_p("(") {
            let close = matching(toks, open);
            let inner = open + 1..close.min(end);
            // exists(n.prop) is a property test, not a pattern.
            if inner.start < inner.end && toks[inner.start].is_p("(") {
                return Some((inner, (close + 1).min(end)));
            }
        }
        return None;
    }
    if !t.is_p("(") {
        return None;
    }
    // `(name[:Label…])` followed by an arrow.
    let close = matching(toks, k);
    if close >= end {
        return None;
    }
    let inside_ok = toks[k + 1..close]
        .iter()
        .all(|x| x.is_name() || x.is_p(":") || x.is_p("|"));
    if !inside_ok {
        return None;
    }
    let next = toks.get(close + 1)?;
    if !(next.is_p("-") || next.is_p("<-") || next.is_p("<") || next.is_p("->")) {
        return None;
    }
    // Consume `-[...]->(...)` hops.
    let mut j = close + 1;
    let mut last = close;
    while j < end {
        let x = &toks[j];
        if x.is_p("-") || x.is_p("<-") || x.is_p("->") || x.is_p("<") || x.is_p(">") {
            j += 1;
        } else if x.is_p("[") {
            j = matching(toks, j) + 1;
        } else if x.is_p("(") {
            // An unclosed `(` ends the pattern at the last whole vertex.
            let close = matching(toks, j);
            if close >= end {
                break;
            }
            last = close;
            j = last + 1;
            if !toks
                .get(j)
                .is_some_and(|n| n.is_p("-") || n.is_p("<-") || n.is_p("<"))
            {
                break;
            }
        } else {
            break;
        }
    }
    (last > close).then_some((k..last + 1, last + 1))
}

/// SQL string literal for `s`.
fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Translate tokens `range` into SQL. `Err` carries the note explaining
/// why the expression has no faithful SQL form.
fn expr(
    ctx: &mut Ctx<'_>,
    toks: &[CTok],
    src: &str,
    range: std::ops::Range<usize>,
    mode: Mode,
) -> Result<String, TranslateNote> {
    let mut out = String::new();
    let mut k = range.start;
    let not_conv = |what: &str| {
        TranslateNote::not_converted(
            "expression",
            format!("{what} has no SQL form here; this part was left out."),
        )
    };
    let push = |out: &mut String, t: &CTok, s: &str| {
        if !out.is_empty() && t.space_before {
            out.push(' ');
        }
        out.push_str(s);
    };
    while k < range.end {
        let t = &toks[k];
        // Pattern predicates.
        if let Some((pat, after)) = pattern_at(toks, k, range.end) {
            let text = &src[toks[pat.start].start..toks[pat.end - 1].end];
            let sql = pattern_predicate(ctx, text, mode)?;
            push(&mut out, t, &sql);
            k = after;
            continue;
        }
        match t.kind {
            CK::Str => push(&mut out, t, &sql_string(&t.text)),
            CK::Num => push(&mut out, t, &t.text),
            CK::Param => {
                let p = if t.text.is_empty() {
                    "?".to_string()
                } else if t.text.bytes().all(|b| b.is_ascii_digit()) {
                    format!(":p{}", t.text)
                } else {
                    format!(":{}", t.text)
                };
                push(&mut out, t, &p);
            }
            CK::Word | CK::QName => {
                let next = toks.get(k + 1).filter(|_| k + 1 < range.end);
                let is_var = t.kind == CK::QName || !is_reserved(&t.text);
                // var.prop
                if next.is_some_and(|n| n.is_p("."))
                    && toks
                        .get(k + 2)
                        .is_some_and(|n| n.is_name() && k + 2 < range.end)
                    && ctx.var(&t.text).is_some()
                {
                    let var = t.text.clone();
                    if ctx.var(&var).is_some_and(|v| v.kind == VarKind::Path) {
                        return Err(not_conv(&format!("The path variable {var}")));
                    }
                    if ctx.var(&var).is_some_and(|v| v.quantified) && mode != Mode::Inner {
                        return Err(not_conv(&format!(
                            "{var} repeats under a quantifier, so {var}.{}",
                            toks[k + 2].text
                        )));
                    }
                    let prop = toks[k + 2].text.clone();
                    let s = ctx.property(&var, &prop, mode);
                    push(&mut out, t, &s);
                    k += 3;
                    continue;
                }
                // function call
                if next.is_some_and(|n| n.is_p("("))
                    && t.kind == CK::Word
                    && (!is_reserved(&t.text) || t.is_kw("exists"))
                {
                    let close = matching(toks, k + 1).min(range.end);
                    if let Some(s) = special_function(ctx, toks, src, k, close, mode)? {
                        push(&mut out, t, &s);
                        k = close + 1;
                        continue;
                    }
                    let name = function_name(ctx, &t.text)?;
                    push(&mut out, t, &name);
                    k += 1;
                    continue;
                }
                // bare variable
                if is_var && let Some(v) = ctx.var(&t.text) {
                    if v.kind == VarKind::Path {
                        return Err(not_conv(&format!("The path variable {}", t.text)));
                    }
                    if v.quantified && mode != Mode::Inner {
                        return Err(not_conv(&format!(
                            "{} repeats under a quantifier, so it",
                            t.text
                        )));
                    }
                    let name = t.text.clone();
                    let s = ctx.element(&name, mode);
                    push(&mut out, t, &s);
                    k += 1;
                    continue;
                }
                // keywords and aliases
                let w = t.text.to_ascii_lowercase();
                match w.as_str() {
                    "xor" => return Err(not_conv("XOR")),
                    "true" | "false" => {
                        let v = match (ctx.target, w.as_str()) {
                            (CypherTarget::SqlServerMatch, "true") => "1",
                            (CypherTarget::SqlServerMatch, _) => "0",
                            (_, "true") => "TRUE",
                            _ => "FALSE",
                        };
                        push(&mut out, t, v);
                    }
                    "starts" | "ends" if toks.get(k + 1).is_some_and(|n| n.is_kw("with")) => {
                        let (s, used) = like(ctx, toks, src, k + 2, range.end, &w, mode)?;
                        push(&mut out, t, &s);
                        k = used;
                        continue;
                    }
                    "contains" => {
                        let (s, used) = like(ctx, toks, src, k + 1, range.end, &w, mode)?;
                        push(&mut out, t, &s);
                        k = used;
                        continue;
                    }
                    _ if t.kind == CK::QName => {
                        let s = ctx.id(&t.text);
                        push(&mut out, t, &s);
                    }
                    _ if is_reserved(&t.text) => push(&mut out, t, &t.text.to_ascii_uppercase()),
                    _ => {
                        let s = ctx.id(&t.text);
                        push(&mut out, t, &s);
                    }
                }
            }
            CK::Punct => match t.text.as_str() {
                "=~" => {
                    if !matches!(
                        ctx.target,
                        CypherTarget::Pgq(GraphDialect::PgPgq | GraphDialect::DuckPgq)
                    ) {
                        return Err(not_conv("A regular expression match (=~)"));
                    }
                    // Cypher regexes match the whole string.
                    match toks.get(k + 1).filter(|n| n.kind == CK::Str) {
                        Some(lit) => {
                            push(
                                &mut out,
                                t,
                                &format!("~ {}", sql_string(&format!("^(?:{})$", lit.text))),
                            );
                            k += 2;
                            continue;
                        }
                        None => {
                            return Err(not_conv(
                                "A regular expression match against a non-literal",
                            ));
                        }
                    }
                }
                "!=" => push(&mut out, t, "<>"),
                "[" => {
                    let prev_in = k > range.start && toks[k - 1].is_kw("in");
                    if !prev_in {
                        return Err(not_conv("A list literal"));
                    }
                    let close = matching(toks, k).min(range.end);
                    let inner = expr(ctx, toks, src, k + 1..close, mode)?;
                    push(&mut out, t, &format!("({inner})"));
                    k = close + 1;
                    continue;
                }
                "{" => return Err(not_conv("A map literal")),
                "^" => return Err(not_conv("The ^ operator")),
                "+" if ctx.target == CypherTarget::SqlServerMatch => push(&mut out, t, "+"),
                "," => out.push_str(", "),
                p => {
                    if !out.is_empty() && t.space_before && p != ")" && p != "." {
                        out.push(' ');
                    }
                    out.push_str(p);
                }
            },
        }
        k += 1;
    }
    Ok(tidy(&out))
}

/// Normalise spacing from token joining (`f( x )`, double spaces).
fn tidy(s: &str) -> String {
    let mut out = s.replace("  ", " ").replace("( ", "(").replace(" )", ")");
    while out.contains("  ") {
        out = out.replace("  ", " ");
    }
    out.trim().to_string()
}

const RESERVED: &[&str] = &[
    "and",
    "or",
    "not",
    "xor",
    "is",
    "null",
    "in",
    "true",
    "false",
    "case",
    "when",
    "then",
    "else",
    "end",
    "distinct",
    "as",
    "starts",
    "ends",
    "with",
    "contains",
    "asc",
    "desc",
    "ascending",
    "descending",
    "exists",
];

fn is_reserved(w: &str) -> bool {
    RESERVED.iter().any(|r| w.eq_ignore_ascii_case(r))
}

/// `STARTS WITH x` / `ENDS WITH x` / `CONTAINS x` from the operand at `k`.
fn like(
    ctx: &mut Ctx<'_>,
    toks: &[CTok],
    src: &str,
    k: usize,
    end: usize,
    op: &str,
    mode: Mode,
) -> Result<(String, usize), TranslateNote> {
    let Some(t) = toks.get(k).filter(|_| k < end) else {
        return Err(TranslateNote::not_converted(
            "expression",
            "A string match with no operand was left out.",
        ));
    };
    if t.kind == CK::Str {
        let mut needs_escape = false;
        let body: String = t
            .text
            .chars()
            .flat_map(|c| {
                if matches!(c, '%' | '_' | '\\') {
                    needs_escape = true;
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect();
        let pat = match op {
            "starts" => format!("{body}%"),
            "ends" => format!("%{body}"),
            _ => format!("%{body}%"),
        };
        let esc = if needs_escape { " ESCAPE '\\'" } else { "" };
        return Ok((format!("LIKE {}{esc}", sql_string(&pat)), k + 1));
    }
    // A property, parameter or name: concatenate the wildcards.
    let used = if toks.get(k + 1).is_some_and(|n| n.is_p(".")) && k + 3 <= end {
        k + 3
    } else {
        k + 1
    };
    let operand = expr(ctx, toks, src, k..used, mode)?;
    let cat = |a: &str, b: &str| match ctx.target {
        CypherTarget::SqlServerMatch => format!("{a} + {b}"),
        _ => format!("{a} || {b}"),
    };
    let pat = match op {
        "starts" => cat(&operand, "'%'"),
        "ends" => cat("'%'", &operand),
        _ => cat(&cat("'%'", &operand), "'%'"),
    };
    Ok((format!("LIKE {pat}"), used))
}

/// Functions that need their arguments: `id`, `elementId`, `type`,
/// `labels`, `exists(n.prop)`, path functions.
fn special_function(
    ctx: &mut Ctx<'_>,
    toks: &[CTok],
    src: &str,
    k: usize,
    close: usize,
    mode: Mode,
) -> Result<Option<String>, TranslateNote> {
    let name = toks[k].text.to_ascii_lowercase();
    let args = k + 2..close;
    let single_var = (args.len() == 1 && toks[args.start].is_name())
        .then(|| toks[args.start].text.clone())
        .filter(|v| ctx.var(v).is_some());
    match name.as_str() {
        "id" | "elementid" => match single_var {
            Some(v) => Ok(Some(ctx.element(&v, mode))),
            None => Ok(None),
        },
        "type" => {
            let label = single_var
                .as_deref()
                .and_then(|v| ctx.var(v))
                .filter(|v| v.labels.len() == 1)
                .map(|v| v.labels[0].clone());
            match label {
                Some(l) => Ok(Some(sql_string(&l))),
                None => Err(TranslateNote::not_converted(
                    "expression",
                    "type() of a relationship without exactly one type was left out.",
                )),
            }
        }
        "labels" => Err(TranslateNote::not_converted(
            "expression",
            "labels() has no SQL form; this part was left out.",
        )),
        "exists" => {
            let inner = expr(ctx, toks, src, args, mode)?;
            Ok(Some(format!("({inner} IS NOT NULL)")))
        }
        "length" | "nodes" | "relationships" | "rels"
            if single_var
                .as_deref()
                .and_then(|v| ctx.var(v))
                .is_some_and(|v| v.kind == VarKind::Path) =>
        {
            Err(TranslateNote::not_converted(
                "path_function",
                format!("{name}() on a path has no SQL/PGQ form yet; this part was left out."),
            ))
        }
        _ => Ok(None),
    }
}

/// Cypher function name to SQL.
fn function_name(ctx: &mut Ctx<'_>, name: &str) -> Result<String, TranslateNote> {
    let lower = name.to_ascii_lowercase();
    let mapped = match lower.as_str() {
        "count" | "sum" | "avg" | "min" | "max" | "abs" | "ceil" | "floor" | "round" | "sqrt"
        | "coalesce" | "trim" | "ltrim" | "rtrim" | "replace" | "sign" | "exp" | "log"
        | "log10" | "lower" | "upper" => lower.clone(),
        "tolower" => "lower".into(),
        "toupper" => "upper".into(),
        "collect" => match ctx.target {
            CypherTarget::Pgq(GraphDialect::OraclePgq) | CypherTarget::SqlServerMatch => {
                return Err(TranslateNote::not_converted(
                    "expression",
                    "collect() builds a list, which this database has no aggregate for; this part was left out.",
                ));
            }
            _ => "array_agg".into(),
        },
        "size" => {
            ctx.note(TranslateNote::warning(
                "size_string",
                "size() was read as the length of a string; if it measured a list, change it by hand.",
            ));
            match ctx.target {
                CypherTarget::SqlServerMatch => "LEN".into(),
                CypherTarget::Pgq(GraphDialect::OraclePgq) => "LENGTH".into(),
                _ => "char_length".into(),
            }
        }
        _ => {
            ctx.note(TranslateNote::warning(
                "function_passed",
                format!("{name}() was copied as is; check that this database has it."),
            ));
            name.to_string()
        }
    };
    Ok(mapped)
}

/// `(a)-[:X]->(b)` as `EXISTS (SELECT 1 FROM edge …)`.
fn pattern_predicate(ctx: &mut Ctx<'_>, text: &str, mode: Mode) -> Result<String, TranslateNote> {
    let fail = |why: &str| {
        TranslateNote::not_converted(
            "pattern_predicate",
            format!(
                "The pattern predicate {} {why}; it was left out.",
                text.trim()
            ),
        )
    };
    if mode == Mode::Inner {
        return Err(fail("cannot sit inside GRAPH_TABLE"));
    }
    let parsed = parse_cypher_pattern(text);
    if !parsed.is_ok() || parsed.pattern.paths.len() != 1 {
        return Err(fail("does not parse as one path"));
    }
    let els = &parsed.pattern.paths[0].elements;
    let (Some(PathElement::Vertex(a)), Some(PathElement::Edge(e)), Some(PathElement::Vertex(b)), 3) =
        (els.first(), els.get(1), els.get(2), els.len())
    else {
        return Err(fail("is longer than one hop"));
    };
    if e.quantifier.is_some() {
        return Err(fail("repeats a hop"));
    }
    let bound = |v: &ElementFiller| -> Option<String> {
        let name = v.variable.as_ref()?.name.clone();
        ctx.var(&name)
            .filter(|x| x.kind == VarKind::Vertex)
            .map(|_| name)
    };
    let (Some(an), Some(bn)) = (bound(&a.filler), bound(&b.filler)) else {
        return Err(fail("needs both ends to be nodes from the MATCH"));
    };
    let edge_label = e
        .filler
        .label_expr()
        .and_then(LabelExpr::single)
        .map(str::to_string);
    let (src, dst) = match e.direction {
        EdgeDirection::Left => (bn.clone(), an.clone()),
        _ => (an.clone(), bn.clone()),
    };
    let either = matches!(e.direction, EdgeDirection::Any | EdgeDirection::Undirected);

    if ctx.target == CypherTarget::SqlServerMatch {
        let Some(label) = edge_label else {
            return Err(fail(
                "has no relationship type, so the edge table is unknown",
            ));
        };
        let table = ctx
            .model
            .and_then(|m| {
                m.edge_tables_with_label(&label)
                    .first()
                    .map(|t| t.table.clone())
            })
            .map(|t| qualified_sql_name(t.schema.as_deref(), &t.name, ctx.dialect))
            .unwrap_or_else(|| ctx.id(&label));
        let cond = |s: &str, d: &str, ctx: &Ctx<'_>| {
            format!(
                "x.$from_id = {}.$node_id AND x.$to_id = {}.$node_id",
                ctx.id(s),
                ctx.id(d)
            )
        };
        let mut w = cond(&src, &dst, ctx);
        if either {
            w = format!("({w}) OR ({})", cond(&dst, &src, ctx));
        }
        note_exists(ctx, text);
        return Ok(format!("EXISTS (SELECT 1 FROM {table} AS x WHERE {w})"));
    }

    let Some(model) = ctx.model else {
        return Err(fail(
            "needs the property graph's edge table, and no graph was found",
        ));
    };
    let src_el = ctx.var(&src).and_then(|v| v.element.clone());
    let dst_el = ctx.var(&dst).and_then(|v| v.element.clone());
    let candidates: Vec<_> = model
        .edge_tables
        .iter()
        .filter(|t| {
            edge_label
                .as_ref()
                .is_none_or(|l| t.labels.iter().any(|x| name_eq(&x.name, l)))
        })
        .flat_map(|t| t.connections.iter().map(move |c| (t, c)))
        .filter(|(_, c)| {
            let ok = |el: &Option<String>, v: &str| el.as_ref().is_none_or(|e| name_eq(e, v));
            (ok(&src_el, &c.source.vertex) && ok(&dst_el, &c.destination.vertex))
                || (either && ok(&dst_el, &c.source.vertex) && ok(&src_el, &c.destination.vertex))
        })
        .collect();
    let [(table, conn)] = candidates.as_slice() else {
        return Err(fail(if candidates.is_empty() {
            "matches no edge table in the graph"
        } else {
            "matches more than one edge table"
        }));
    };
    if conn.source.edge_columns.is_empty() || conn.destination.edge_columns.is_empty() {
        return Err(fail(
            "uses an edge table whose endpoint columns are not known",
        ));
    }
    let vertex_cols = |ep: &sqlly_lang::graph::EdgeEndpoint| -> Vec<String> {
        if !ep.vertex_columns.is_empty() {
            return ep.vertex_columns.clone();
        }
        model
            .vertex(&ep.vertex)
            .map(|v| v.key.clone())
            .unwrap_or_default()
    };
    let src_vcols = vertex_cols(&conn.source);
    let dst_vcols = vertex_cols(&conn.destination);
    if src_vcols.len() != conn.source.edge_columns.len()
        || dst_vcols.len() != conn.destination.edge_columns.len()
    {
        return Err(fail("uses an edge table whose keys do not line up"));
    }
    let side = |ctx: &mut Ctx<'_>, from: &str, to: &str| {
        let mut parts = Vec::new();
        for (ec, vc) in conn.source.edge_columns.iter().zip(&src_vcols) {
            let rhs = ctx.property(from, vc, mode);
            parts.push(format!("x.{} = {rhs}", ctx.id(ec)));
        }
        for (ec, vc) in conn.destination.edge_columns.iter().zip(&dst_vcols) {
            let rhs = ctx.property(to, vc, mode);
            parts.push(format!("x.{} = {rhs}", ctx.id(ec)));
        }
        parts.join(" AND ")
    };
    let mut w = side(ctx, &src, &dst);
    if either {
        let back = side(ctx, &dst, &src);
        w = format!("({w}) OR ({back})");
    }
    let tname = qualified_sql_name(
        table.table.schema.as_deref(),
        &table.table.name,
        ctx.dialect,
    );
    note_exists(ctx, text);
    Ok(format!("EXISTS (SELECT 1 FROM {tname} AS x WHERE {w})"))
}

fn note_exists(ctx: &mut Ctx<'_>, text: &str) {
    ctx.note(TranslateNote::info(
        "pattern_predicate_exists",
        format!(
            "{} has no GRAPH_TABLE form yet: it is checked with EXISTS against the edge table instead.",
            text.trim()
        ),
    ));
}

// ---- the conversion ---------------------------------------------------

/// Convert one statement of Cypher (plain, AGE or FalkorDB) to SQL.
pub fn convert_cypher(
    statement: &str,
    target: CypherTarget,
    graphs: &[PropertyGraph],
) -> Result<CypherConversion, CypherError> {
    let (query, source) = unwrap_source(statement)?;
    let toks = ctokens(&query);
    let clauses = split_clauses(&toks);
    let mut notes: Vec<TranslateNote> = Vec::new();

    // Collect the read pipeline: MATCH+ [WHERE] [WITH …] RETURN ….
    let mut patterns: Vec<String> = Vec::new();
    let mut where_ranges: Vec<std::ops::Range<usize>> = Vec::new();
    let mut with: Option<(Projection, Stage)> = None;
    let mut ret: Option<(Projection, Stage)> = None;
    let mut stage = Stage::default();
    let mut in_with = false;
    let mut last_match_ok = false;
    for c in &clauses {
        let clause_text = &query[c.bytes.clone()];
        match c.kind {
            ClauseKind::Match if with.is_none() && ret.is_none() => {
                if c.body.start >= c.body.end {
                    return Err(CypherError::Pattern("empty MATCH".into()));
                }
                let (s, e) = (toks[c.body.start].start, toks[c.body.end - 1].end);
                patterns.push(query[s..e].to_string());
                last_match_ok = true;
            }
            ClauseKind::Where if last_match_ok && with.is_none() && !in_with => {
                where_ranges.push(c.body.clone());
            }
            ClauseKind::With if ret.is_none() && with.is_none() && !patterns.is_empty() => {
                in_with = true;
                last_match_ok = false;
                with = Some((projection(&toks, c.body.clone()), Stage::default()));
            }
            ClauseKind::Where if in_with && ret.is_none() => {
                if let Some((_, st)) = with.as_mut() {
                    st.filter = Some(c.body.clone());
                }
            }
            ClauseKind::Return if ret.is_none() => {
                last_match_ok = false;
                in_with = false;
                ret = Some((projection(&toks, c.body.clone()), Stage::default()));
            }
            ClauseKind::OrderBy | ClauseKind::Skip | ClauseKind::Limit
                if ret.is_some() || with.is_some() =>
            {
                let st = match (ret.as_mut(), with.as_mut()) {
                    (Some((_, st)), _) => st,
                    (None, Some((_, st))) => st,
                    _ => &mut stage,
                };
                match c.kind {
                    ClauseKind::OrderBy => st.order = Some(c.body.clone()),
                    ClauseKind::Skip => st.skip = Some(c.body.clone()),
                    _ => st.limit = Some(c.body.clone()),
                }
            }
            _ => {
                last_match_ok = false;
                let what = if c.kind == ClauseKind::OptionalMatch {
                    "OPTIONAL MATCH keeps rows with no match, which GRAPH_TABLE cannot express"
                        .to_string()
                } else {
                    format!("{} is not a read SQL can express here", c.keyword)
                };
                notes.push(TranslateNote::not_converted(
                    "clause",
                    format!("{what}: {}", one_line(clause_text)),
                ));
            }
        }
    }
    if patterns.is_empty() {
        return Err(CypherError::NoMatch);
    }
    let Some((ret_proj, ret_stage)) = ret else {
        return Err(CypherError::NoReturn);
    };

    // Parse and merge the MATCH patterns.
    let mut pattern = GraphPattern::default();
    for p in &patterns {
        let parsed = parse_cypher_pattern(p);
        if let Some(err) = parsed.errors.first() {
            let at = err.span.slice(p);
            return Err(CypherError::Pattern(format!(
                "{} at '{}'",
                err.kind.key(),
                if at.is_empty() { p.trim() } else { at }
            )));
        }
        if parsed.pattern.where_clause.is_some() {
            // parse stops before WHERE; anything left here is unexpected.
            return Err(CypherError::Pattern("unexpected WHERE".into()));
        }
        pattern.paths.extend(parsed.pattern.paths);
    }

    // Pick the graph.
    let label_names: Vec<String> = collect_labels(&pattern);
    let label_refs: Vec<&str> = label_names.iter().map(String::as_str).collect();
    let source_graph = match &source {
        CypherSource::Age { graph, .. } | CypherSource::Falkor { graph } => graph.clone(),
        CypherSource::Plain => None,
    };
    let picked = pick_graph(graphs, source_graph.as_deref(), &label_refs);
    let dialect = target.dialect();
    let model = picked.map(|(g, _)| g);
    if let Some((g, true)) = picked {
        notes.push(TranslateNote::info(
            "graph_guessed",
            format!(
                "{} property graphs are open; {} was picked because its labels match best.",
                graphs.len(),
                g.qualified_name().display()
            ),
        ));
    }

    // Map labels onto the model and name anonymous elements that need it.
    let mut mappings: Vec<(String, String)> = Vec::new();
    let mut used: Vec<String> = pattern.variables().iter().map(|v| v.name.clone()).collect();
    let name_all = target == CypherTarget::SqlServerMatch;
    let mut counter = Counter::default();
    for path in &mut pattern.paths {
        if let Some(pv) = path.variable.take() {
            notes.push(TranslateNote::info(
                "path_variable",
                format!(
                    "The path variable {} was dropped; SQL returns rows, not paths.",
                    pv.name
                ),
            ));
            used.retain(|u| !name_eq(u, &pv.name));
        }
        prepare_elements(
            &mut path.elements,
            model,
            &mut mappings,
            &mut notes,
            &mut used,
            &mut counter,
            name_all,
        );
    }
    // GRAPH_TABLE needs a column, which needs a named vertex.
    let has_vertex_var = pattern
        .variables()
        .iter()
        .any(|v| v.kind == sqlly_lang::graph::pattern::VariableKind::Vertex);
    if !has_vertex_var
        && let Some(PathElement::Vertex(v)) = pattern
            .paths
            .first_mut()
            .and_then(|p| p.elements.first_mut())
    {
        v.filler.variable = Some(Ident::new(&fresh("v", &mut used, &mut counter.v)));
    }

    // Variables.
    let mut vars: BTreeMap<String, Var> = BTreeMap::new();
    collect_vars(&pattern, model, &mut vars);

    let mut ctx = Ctx {
        target,
        dialect,
        model,
        vars,
        notes,
        columns: Vec::new(),
        carried: Vec::new(),
        with_aliases: Vec::new(),
        with_vars: Vec::new(),
        warned_keys: Vec::new(),
    };

    // Element predicates (property maps, element WHERE) in SQL.
    let mut element_preds: Vec<String> = Vec::new();
    translate_element_predicates(&mut ctx, &mut pattern, &mut element_preds);

    // WHERE conjuncts: pattern-only ones inside, the rest outside.
    let mut inner_where: Vec<String> = Vec::new();
    let mut outer_where: Vec<String> = Vec::new();
    for r in &where_ranges {
        for conj in split_top(&toks, r.clone(), "and") {
            let outside = target == CypherTarget::SqlServerMatch
                || has_pattern_predicate(&toks, conj.clone());
            let mode = if outside { Mode::Outer } else { Mode::Inner };
            match expr(&mut ctx, &toks, &query, conj.clone(), mode) {
                Ok(s) if outside => outer_where.push(s),
                Ok(s) => inner_where.push(s),
                Err(n) => {
                    let text = one_line(&query[toks[conj.start].start..toks[conj.end - 1].end]);
                    ctx.note(TranslateNote {
                        text: format!("{} ({text})", n.text),
                        ..n
                    });
                }
            }
        }
    }

    // Projections.
    let age_columns = match &source {
        CypherSource::Age { columns, .. } => columns.clone(),
        _ => Vec::new(),
    };
    let sql = if let Some((with_proj, with_stage)) = with {
        // Stage 1: the WITH projection over the match.
        let with_items = project(&mut ctx, &toks, &query, &with_proj, Mode::Outer, &[], false);
        for it in &with_items {
            ctx.with_aliases.push(it.alias.clone());
        }
        let ret_items = project(
            &mut ctx,
            &toks,
            &query,
            &ret_proj,
            Mode::PostWith,
            &age_columns,
            false,
        );
        let mut inner_items = with_items.clone();
        for (e, a) in ctx.carried.clone() {
            inner_items.push(SqlItem {
                expr: e,
                alias: a,
                aggregate: false,
            });
        }
        let with_order = stage_order(&mut ctx, &toks, &query, &with_stage, Mode::Outer);
        let with_filter = with_stage.filter.clone().and_then(|r| {
            match expr(&mut ctx, &toks, &query, r.clone(), Mode::PostWith) {
                Ok(s) => Some(s),
                Err(n) => {
                    ctx.note(n);
                    None
                }
            }
        });
        let ret_order = stage_order(&mut ctx, &toks, &query, &ret_stage, Mode::PostWith);
        let from = from_clause(&mut ctx, &pattern, &inner_where, &element_preds);
        let inner = select_sql(
            &ctx,
            with_proj.distinct,
            &inner_items,
            &from,
            &outer_where,
            &with_order,
            limits(&toks, &query, &with_stage),
            "  ",
        );
        let mut filters = Vec::new();
        filters.extend(with_filter);
        select_sql(
            &ctx,
            ret_proj.distinct,
            &ret_items,
            &format!("(\n{inner}\n) {}w", alias_kw(dialect)),
            &filters,
            &ret_order,
            limits(&toks, &query, &ret_stage),
            "",
        )
    } else {
        let mut items = project(
            &mut ctx,
            &toks,
            &query,
            &ret_proj,
            Mode::Outer,
            &age_columns,
            true,
        );
        if ret_proj.star {
            ctx.note(TranslateNote::warning(
                "return_star",
                "RETURN * returns the key of every named node and relationship.",
            ));
            let names: Vec<String> = ctx.vars.keys().cloned().collect();
            for n in names {
                if ctx
                    .var(&n)
                    .is_some_and(|v| v.kind != VarKind::Path && !v.quantified)
                {
                    let e = ctx.element(&n, Mode::Outer);
                    items.push(SqlItem {
                        expr: e,
                        alias: n.clone(),
                        aggregate: false,
                    });
                }
            }
        }
        let order = stage_order(&mut ctx, &toks, &query, &ret_stage, Mode::Outer);
        let from = from_clause(&mut ctx, &pattern, &inner_where, &element_preds);
        select_sql(
            &ctx,
            ret_proj.distinct,
            &items,
            &from,
            &outer_where,
            &order,
            limits(&toks, &query, &ret_stage),
            "",
        )
    };

    // Quantifier support on the target.
    if pattern_has_quantifier(&pattern) && !native_path_quantifiers(target.graph_dialect()) {
        let n = if target == CypherTarget::SqlServerMatch {
            "SQL Server runs repeated hops only inside SHORTEST_PATH; use Rewrite Graph Pattern as Recursive CTE instead."
        } else {
            "PostgreSQL 19 beta can't run path quantifiers yet; use Rewrite Graph Pattern as Recursive CTE to run this pattern there."
        };
        ctx.note(TranslateNote::warning("quantifier_fallback", n));
    }

    let graph_display = model
        .map(|g| g.qualified_name().display())
        .or(source_graph.clone());
    let mut header = String::from("-- Converted from ");
    header.push_str(match source {
        CypherSource::Plain => "Cypher",
        CypherSource::Age { .. } => "an Apache AGE cypher() call",
        CypherSource::Falkor { .. } => "a FalkorDB GRAPH.QUERY",
    });
    header.push_str(" by SQLly");
    if !mappings.is_empty() {
        header.push_str(". ");
        let m: Vec<String> = mappings
            .iter()
            .map(|(a, b)| format!("{a} -> {b}"))
            .collect();
        header.push_str(&m.join(", "));
    }
    match (&graph_display, model) {
        (Some(g), Some(_)) => header.push_str(&format!(" (graph {g}).")),
        _ => header.push('.'),
    }
    let mut lines = vec![header];
    let mut notes = ctx.notes;
    notes.sort_by_key(|n| std::cmp::Reverse(n.severity));
    for n in &notes {
        lines.push(n.comment());
    }
    lines.push(sql);
    let mut sql = lines.join("\n");
    sql.push(';');
    Ok(CypherConversion {
        sql,
        notes,
        source,
        graph: graph_display,
    })
}

#[derive(Debug, Clone, Default)]
struct Stage {
    filter: Option<std::ops::Range<usize>>,
    order: Option<std::ops::Range<usize>>,
    skip: Option<std::ops::Range<usize>>,
    limit: Option<std::ops::Range<usize>>,
}

#[derive(Debug, Clone)]
struct SqlItem {
    expr: String,
    alias: String,
    aggregate: bool,
}

#[derive(Default)]
struct Counter {
    v: usize,
    e: usize,
}

fn fresh(prefix: &str, used: &mut Vec<String>, n: &mut usize) -> String {
    loop {
        *n += 1;
        let cand = format!("{prefix}{n}");
        if !used.iter().any(|u| name_eq(u, &cand)) {
            used.push(cand.clone());
            return cand;
        }
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn alias_kw(d: Dialect) -> &'static str {
    if d == Dialect::Oracle { "" } else { "AS " }
}

fn collect_labels(p: &GraphPattern) -> Vec<String> {
    let mut out = Vec::new();
    for v in p.vertices() {
        if let Some(l) = v.filler.label_expr() {
            out.extend(l.names().into_iter().map(|i| i.name.clone()));
        }
    }
    for e in p.edges() {
        if let Some(l) = e.filler.label_expr() {
            out.extend(l.names().into_iter().map(|i| i.name.clone()));
        }
    }
    out
}

fn pattern_has_quantifier(p: &GraphPattern) -> bool {
    p.edges().iter().any(|e| e.quantifier.is_some())
        || p.paths.iter().any(|path| {
            path.elements
                .iter()
                .any(|e| matches!(e, PathElement::Group(g) if g.quantifier.is_some()))
        })
}

fn map_label_expr(
    expr: &mut LabelExpr,
    known: &[&str],
    mappings: &mut Vec<(String, String)>,
    unknown: &mut Vec<String>,
) {
    match expr {
        LabelExpr::Label(i) => match known.iter().find(|k| name_eq(k, &i.name)) {
            Some(k) => {
                if *k != i.name && !mappings.iter().any(|(a, _)| *a == i.name) {
                    mappings.push((i.name.clone(), (*k).to_string()));
                }
                i.name = (*k).to_string();
            }
            None => unknown.push(i.name.clone()),
        },
        LabelExpr::Not(inner) => map_label_expr(inner, known, mappings, unknown),
        LabelExpr::And(v) | LabelExpr::Or(v) => {
            for e in v {
                map_label_expr(e, known, mappings, unknown);
            }
        }
        LabelExpr::Wildcard(_) => {}
    }
}

fn prepare_elements(
    elements: &mut [PathElement],
    model: Option<&PropertyGraph>,
    mappings: &mut Vec<(String, String)>,
    notes: &mut Vec<TranslateNote>,
    used: &mut Vec<String>,
    counter: &mut Counter,
    name_all: bool,
) {
    for el in elements {
        let (filler, vertex) = match el {
            PathElement::Vertex(v) => (&mut v.filler, true),
            PathElement::Edge(e) => (&mut e.filler, false),
            PathElement::Group(g) => {
                for alt in &mut g.alternatives {
                    prepare_elements(alt, model, mappings, notes, used, counter, name_all);
                }
                continue;
            }
        };
        if let (Some(m), Some(slot)) = (model, filler.label.as_mut())
            && let Some(expr) = slot.expr.as_mut()
        {
            let known = if vertex {
                m.vertex_labels()
            } else {
                m.edge_labels()
            };
            let mut unknown = Vec::new();
            map_label_expr(expr, &known, mappings, &mut unknown);
            for u in unknown {
                let n = TranslateNote::warning(
                    "unknown_label",
                    format!(
                        "{} {u} is not in graph {}; it was kept as written.",
                        if vertex { "Label" } else { "Relationship type" },
                        m.qualified_name().display()
                    ),
                );
                if !notes.contains(&n) {
                    notes.push(n);
                }
            }
        }
        let needs_name = filler.variable.is_none()
            && (name_all || !filler.properties.is_empty() || filler.where_clause.is_some());
        if needs_name {
            let name = if vertex {
                fresh("v", used, &mut counter.v)
            } else {
                fresh("e", used, &mut counter.e)
            };
            filler.variable = Some(Ident::new(&name));
        }
    }
}

fn collect_vars(p: &GraphPattern, model: Option<&PropertyGraph>, out: &mut BTreeMap<String, Var>) {
    fn walk(els: &[PathElement], quantified: bool, out: &mut BTreeMap<String, Var>) {
        for el in els {
            let (filler, kind, q) = match el {
                PathElement::Vertex(v) => (&v.filler, VarKind::Vertex, quantified),
                PathElement::Edge(e) => (
                    &e.filler,
                    VarKind::Edge,
                    quantified || e.quantifier.is_some(),
                ),
                PathElement::Group(g) => {
                    for alt in &g.alternatives {
                        walk(alt, quantified || g.quantifier.is_some(), out);
                    }
                    continue;
                }
            };
            let Some(var) = &filler.variable else {
                continue;
            };
            let labels: Vec<String> = filler
                .label_expr()
                .map(|l| l.positive_names().into_iter().map(str::to_string).collect())
                .unwrap_or_default();
            let existing = var_key(out, &var.name);
            let entry = out
                .entry(existing.unwrap_or_else(|| var.name.clone()))
                .or_insert(Var {
                    kind,
                    labels: Vec::new(),
                    key: Vec::new(),
                    table: None,
                    element: None,
                    quantified: q,
                });
            for l in labels {
                if !entry.labels.iter().any(|x| name_eq(x, &l)) {
                    entry.labels.push(l);
                }
            }
            entry.quantified |= q;
        }
    }
    for path in &p.paths {
        walk(&path.elements, false, out);
    }
    for v in out.values_mut() {
        let Some(label) = v.labels.first().cloned() else {
            continue;
        };
        match (v.kind, model) {
            (VarKind::Vertex, Some(m)) => {
                if let [t] = m.vertex_tables_with_label(&label).as_slice() {
                    v.key = t.key.clone();
                    v.table = Some((t.table.schema.clone(), t.table.name.clone()));
                    v.element = Some(t.alias.clone());
                }
            }
            (VarKind::Edge, Some(m)) => {
                if let [t] = m.edge_tables_with_label(&label).as_slice() {
                    v.key = t.key.clone();
                    v.table = Some((t.table.schema.clone(), t.table.name.clone()));
                    v.element = Some(t.alias.clone());
                }
            }
            _ => {}
        }
        if v.table.is_none() && v.labels.len() == 1 {
            v.table = Some((None, label));
        }
    }
}

/// Translate property maps and element WHEREs. For SQL/PGQ they stay on the
/// element (rendered by `render_pattern`); for SQL Server they move to the
/// statement WHERE.
fn translate_element_predicates(
    ctx: &mut Ctx<'_>,
    pattern: &mut GraphPattern,
    out_preds: &mut Vec<String>,
) {
    fn walk(ctx: &mut Ctx<'_>, els: &mut [PathElement], out: &mut Vec<String>) {
        for el in els {
            let filler = match el {
                PathElement::Vertex(v) => &mut v.filler,
                PathElement::Edge(e) => &mut e.filler,
                PathElement::Group(g) => {
                    for alt in &mut g.alternatives {
                        walk(ctx, alt, out);
                    }
                    continue;
                }
            };
            let var = filler.variable.as_ref().map(|v| v.name.clone());
            let mut keep_props = Vec::new();
            for p in std::mem::take(&mut filler.properties) {
                let toks = ctokens(&p.value.text);
                match expr(ctx, &toks, &p.value.text, 0..toks.len(), Mode::Inner) {
                    Ok(v) => {
                        if ctx.target == CypherTarget::SqlServerMatch {
                            if let Some(var) = &var {
                                out.push(format!("{}.{} = {v}", ctx.id(var), ctx.id(&p.key.name)));
                            }
                        } else {
                            let mut p = p;
                            p.value.text = v;
                            keep_props.push(p);
                        }
                    }
                    Err(n) => ctx.note(n),
                }
            }
            filler.properties = keep_props;
            if let Some(w) = filler.where_clause.take() {
                let toks = ctokens(&w.text);
                match expr(ctx, &toks, &w.text, 0..toks.len(), Mode::Inner) {
                    Ok(v) if ctx.target == CypherTarget::SqlServerMatch => out.push(v),
                    Ok(v) => {
                        filler.where_clause = Some(Snippet {
                            text: v,
                            span: w.span,
                        })
                    }
                    Err(n) => ctx.note(n),
                }
            }
        }
    }
    for path in &mut pattern.paths {
        walk(ctx, &mut path.elements, out_preds);
    }
}

fn project(
    ctx: &mut Ctx<'_>,
    toks: &[CTok],
    src: &str,
    proj: &Projection,
    mode: Mode,
    names: &[String],
    expand_nodes: bool,
) -> Vec<SqlItem> {
    let mut out: Vec<SqlItem> = Vec::new();
    for (idx, item) in proj.items.iter().enumerate() {
        let r = item.expr.clone();
        let aggregate = is_aggregate(toks, r.clone());
        // A bare node with no alias in a plain RETURN: its properties.
        let bare = (r.len() == 1)
            .then(|| toks[r.start].text.clone())
            .filter(|v| ctx.var(v).is_some_and(|x| x.kind != VarKind::Path));
        let default_alias = item.alias.clone().or_else(|| names.get(idx).cloned());
        if let (Some(v), None, true) = (&bare, &default_alias, expand_nodes)
            && !ctx.with_vars.iter().any(|w| name_eq(w, v))
            && proj_expands(ctx, v)
        {
            let props = vertex_properties(ctx, v);
            for p in props {
                let e = ctx.property(v, &p, mode);
                out.push(SqlItem {
                    expr: e,
                    alias: format!("{v}_{p}"),
                    aggregate: false,
                });
            }
            continue;
        }
        let alias = default_alias.unwrap_or_else(|| default_name(toks, r.clone(), src));
        match expr(ctx, toks, src, r.clone(), mode) {
            Ok(e) => {
                if let Some(v) = &bare
                    && mode == Mode::Outer
                    && !expand_nodes
                    && !ctx.with_vars.iter().any(|w| name_eq(w, v))
                    && ctx.target != CypherTarget::SqlServerMatch
                {
                    // WITH a: later stages read `a` as the key column.
                    ctx.with_vars.push(v.clone());
                }
                out.push(SqlItem {
                    expr: e,
                    alias,
                    aggregate,
                })
            }
            Err(n) => {
                let text = one_line(&src[toks[r.start].start..toks[r.end - 1].end]);
                ctx.note(TranslateNote {
                    text: format!("{} ({text})", n.text),
                    ..n
                });
                out.push(SqlItem {
                    expr: "NULL".into(),
                    alias,
                    aggregate: false,
                });
            }
        }
    }
    out
}

/// Whether a bare RETURN variable should expand to its properties (only
/// when the graph lists them).
fn proj_expands(ctx: &Ctx<'_>, v: &str) -> bool {
    !vertex_properties(ctx, v).is_empty()
}

fn vertex_properties(ctx: &Ctx<'_>, v: &str) -> Vec<String> {
    let (Some(m), Some(var)) = (ctx.model, ctx.var(v)) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for l in &var.labels {
        for p in m.properties_of_label(l) {
            if !out.iter().any(|x| name_eq(x, &p.name)) {
                out.push(p.name.clone());
            }
        }
    }
    out
}

/// Column name for an unaliased item: `a.name` → `name`, `count(*)` →
/// `count`.
fn default_name(toks: &[CTok], r: std::ops::Range<usize>, _src: &str) -> String {
    if r.len() == 3 && toks[r.start + 1].is_p(".") {
        return toks[r.start + 2].text.clone();
    }
    if let Some(t) = toks.get(r.start).filter(|t| t.is_name()) {
        return t.text.clone();
    }
    "expr".to_string()
}

fn stage_order(ctx: &mut Ctx<'_>, toks: &[CTok], src: &str, st: &Stage, mode: Mode) -> Vec<String> {
    let Some(r) = st.order.clone() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in split_top(toks, r, ",") {
        let mut e = item.clone();
        let mut dir = "";
        if let Some(last) = toks.get(e.end - 1) {
            if last.is_kw("desc") || last.is_kw("descending") {
                dir = " DESC";
                e.end -= 1;
            } else if last.is_kw("asc") || last.is_kw("ascending") {
                e.end -= 1;
            }
        }
        if e.start >= e.end {
            continue;
        }
        match expr(ctx, toks, src, e, mode) {
            Ok(s) => out.push(format!("{s}{dir}")),
            Err(n) => ctx.note(n),
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
struct Limits {
    skip: Option<String>,
    limit: Option<String>,
}

fn limits(toks: &[CTok], src: &str, st: &Stage) -> Limits {
    let text = |r: &Option<std::ops::Range<usize>>| {
        r.clone().filter(|r| r.start < r.end).map(|r| {
            let t = &src[toks[r.start].start..toks[r.end - 1].end];
            match t.strip_prefix('$') {
                Some(p) => format!(":{p}"),
                None => t.to_string(),
            }
        })
    };
    Limits {
        skip: text(&st.skip),
        limit: text(&st.limit),
    }
}

/// FROM text: the GRAPH_TABLE call (SQL/PGQ) or the node/edge tables plus
/// the MATCH predicate (SQL Server, returned with a leading marker the
/// caller splits off).
fn from_clause(
    ctx: &mut Ctx<'_>,
    pattern: &GraphPattern,
    inner_where: &[String],
    element_preds: &[String],
) -> String {
    let dialect = ctx.dialect;
    if ctx.target == CypherTarget::SqlServerMatch {
        let mut tables: Vec<String> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let mut order: Vec<String> = Vec::new();
        for path in &pattern.paths {
            sqlly_lang::graph::pattern::walk(&path.elements, &mut |e| {
                let f = match e {
                    PathElement::Vertex(v) => &v.filler,
                    PathElement::Edge(ed) => &ed.filler,
                    PathElement::Group(_) => return,
                };
                if let Some(v) = &f.variable
                    && !seen.iter().any(|s| name_eq(s, &v.name))
                {
                    seen.push(v.name.clone());
                    order.push(v.name.clone());
                }
            });
        }
        for name in order {
            let table = ctx.var(&name).and_then(|v| v.table.clone());
            match table {
                Some((schema, t)) => tables.push(format!(
                    "{} AS {}",
                    qualified_sql_name(schema.as_deref(), &t, dialect),
                    ctx.id(&name)
                )),
                None => {
                    ctx.note(TranslateNote::not_converted(
                        "missing_table",
                        format!(
                            "{name} has no single label, so its node or edge table is unknown."
                        ),
                    ));
                    tables.push(format!("/* table for {name} */ {}", ctx.id(&name)));
                }
            }
        }
        // Render MATCH with labels and predicates stripped (they are
        // tables and WHERE conjuncts here).
        let mut bare = pattern.clone();
        for path in &mut bare.paths {
            strip_for_tsql(&mut path.elements);
        }
        let rendered = render_pattern(&bare, PatternSyntax::SqlServerMatch);
        for w in &rendered.warnings {
            let n = match w {
                RenderWarning::DirectionNotSupported(_) => TranslateNote::warning(
                    "direction",
                    "SQL Server edges always have a direction; an undirected hop was written left to right.",
                ),
                RenderWarning::QuantifierNotSupported(_) | RenderWarning::SearchNotSupported(_) => {
                    TranslateNote::not_converted(
                        "quantifier",
                        "SQL Server repeats hops only inside SHORTEST_PATH with FOR PATH tables; the repetition was left out.",
                    )
                }
                _ => continue,
            };
            ctx.note(n);
        }
        let mut conds = vec![format!("MATCH({})", rendered.text)];
        conds.extend(element_preds.iter().cloned());
        conds.extend(inner_where.iter().cloned());
        return format!("{}\u{1}{}", tables.join(", "), conds.join("\n  AND "));
    }
    let graph = match ctx.model.map(|g| graph_sql_name(g, dialect)) {
        Some(g) => g,
        None => {
            ctx.note(TranslateNote::not_converted(
                "no_graph",
                "No property graph was found for this query; replace my_graph with the graph's name.",
            ));
            "my_graph".to_string()
        }
    };
    let rendered = render_pattern(pattern, PatternSyntax::SqlPgq);
    if ctx.columns.is_empty() {
        // GRAPH_TABLE needs at least one column.
        if let Some(first) = pattern
            .vertices()
            .iter()
            .find_map(|v| v.filler.variable.clone())
        {
            let k = ctx.key_of(&first.name);
            ctx.column(&first.name, &k[0]);
        }
    }
    let cols: Vec<String> = ctx
        .columns
        .iter()
        .map(|(e, a)| format!("{e} AS {}", ident(dialect, a)))
        .collect();
    let mut s = format!("GRAPH_TABLE ({graph}\n  MATCH {}", rendered.text);
    if !inner_where.is_empty() {
        s.push_str("\n  WHERE ");
        s.push_str(&inner_where.join(" AND "));
    }
    s.push_str(&format!(
        "\n  COLUMNS ({})\n) {}g",
        cols.join(", "),
        alias_kw(dialect)
    ));
    s
}

fn strip_for_tsql(els: &mut [PathElement]) {
    for el in els {
        match el {
            PathElement::Vertex(v) => {
                v.filler.label = None;
                v.filler.properties.clear();
                v.filler.where_clause = None;
            }
            PathElement::Edge(e) => {
                e.filler.label = None;
                e.filler.properties.clear();
                e.filler.where_clause = None;
            }
            PathElement::Group(g) => {
                for alt in &mut g.alternatives {
                    strip_for_tsql(alt);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn select_sql(
    ctx: &Ctx<'_>,
    distinct: bool,
    items: &[SqlItem],
    from: &str,
    filters: &[String],
    order: &[String],
    lim: Limits,
    indent: &str,
) -> String {
    let dialect = ctx.dialect;
    let tsql = dialect == Dialect::SqlServer;
    let (from, match_conds) = match from.split_once('\u{1}') {
        Some((f, m)) => (f.to_string(), Some(m.to_string())),
        None => (from.to_string(), None),
    };
    let mut head = String::from("SELECT ");
    if distinct {
        head.push_str("DISTINCT ");
    }
    if tsql
        && lim.skip.is_none()
        && let Some(l) = &lim.limit
    {
        head.push_str(&format!("TOP ({l}) "));
    }
    let list: Vec<String> = items
        .iter()
        .map(|i| {
            let plain_same = i.expr == ident(dialect, &i.alias);
            if plain_same {
                i.expr.clone()
            } else {
                format!("{} AS {}", i.expr, ident(dialect, &i.alias))
            }
        })
        .collect();
    head.push_str(&list.join(", "));
    let mut lines = vec![head, format!("FROM {from}")];
    let mut conds: Vec<String> = Vec::new();
    if let Some(m) = match_conds {
        conds.push(m);
    }
    conds.extend(filters.iter().cloned());
    if !conds.is_empty() {
        lines.push(format!("WHERE {}", conds.join("\n  AND ")));
    }
    if items.iter().any(|i| i.aggregate) {
        let groups: Vec<String> = items
            .iter()
            .filter(|i| !i.aggregate)
            .map(|i| i.expr.clone())
            .collect();
        if !groups.is_empty() {
            lines.push(format!("GROUP BY {}", groups.join(", ")));
        }
    }
    let mut order = order.to_vec();
    if tsql && lim.skip.is_some() && order.is_empty() {
        order.push("(SELECT NULL)".into());
    }
    if !order.is_empty() {
        lines.push(format!("ORDER BY {}", order.join(", ")));
    }
    match dialect {
        Dialect::SqlServer => {
            if let Some(s) = &lim.skip {
                let mut l = format!("OFFSET {s} ROWS");
                if let Some(n) = &lim.limit {
                    l.push_str(&format!(" FETCH NEXT {n} ROWS ONLY"));
                }
                lines.push(l);
            }
        }
        Dialect::Oracle => {
            if let Some(s) = &lim.skip {
                lines.push(format!("OFFSET {s} ROWS"));
            }
            if let Some(n) = &lim.limit {
                lines.push(format!("FETCH FIRST {n} ROWS ONLY"));
            }
        }
        _ => {
            if let Some(n) = &lim.limit {
                lines.push(format!("LIMIT {n}"));
            }
            if let Some(s) = &lim.skip {
                lines.push(format!("OFFSET {s}"));
            }
        }
    }
    lines
        .into_iter()
        .flat_map(|l| {
            l.lines()
                .map(|x| format!("{indent}{x}"))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Summary for a status line: how many notes need attention.
pub fn attention_count(c: &CypherConversion) -> usize {
    super::count_at_least(&c.notes, NoteSeverity::Warning)
}

#[cfg(test)]
#[path = "cypher_tests.rs"]
mod tests;

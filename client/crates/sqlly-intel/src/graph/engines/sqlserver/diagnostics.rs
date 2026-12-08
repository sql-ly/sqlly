//! SQL Server graph diagnostics: parse errors (feature 1) and pattern lint
//! (feature 4) for `MATCH`, `SHORTEST_PATH`, `FOR PATH`, `LAST_NODE`,
//! `CREATE TABLE … AS NODE/EDGE` and edge `CONNECTION` constraints.
//!
//! Errors mirror what the server would raise (the SQL Server message number
//! is in [`SqlServerGraphDiagnostic::server_error`]), so the editor can say
//! it before the query runs. Warnings are the queries SQL Server accepts but
//! that almost never mean what was written: an edge its `CONNECTION`
//! constraint rules out (always zero rows), a graph table in FROM that the
//! MATCH never mentions (a cross join), an unbounded SHORTEST_PATH.
//!
//! `graph` is the database's implicit graph from the catalog; without it the
//! checks that need to know which tables are nodes or edges are skipped.
//! Nodes and edges created earlier in the same script count too.

use super::lex::{Tok, TokKind, lex};
use super::resolve::{GraphTableKind, match_hops, match_names, node_names, table_kind};
use super::statement::{QueryBlock, SelectExpr, query_blocks};
use serde::Serialize;
use sqlly_lang::graph::pattern::{PatternErrorKind, Span};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphFeature, LabelDef, PropertyGraph, TableRef,
    VertexTable, name_eq,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Severity {
    Error,
    Warning,
    Hint,
}

/// Stable diagnostic codes. `key()` is the i18n suffix
/// (`graph.engines.sqlserver.diag.<key>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Code {
    /// The MATCH pattern does not parse (detail: the pattern error key).
    MatchSyntax(PatternErrorKind),
    UnknownAlias,
    MatchCombinedWithOrNot,
    MatchWithJoin,
    NotANodeTable,
    NotAnEdgeTable,
    EdgeReused,
    MustBeForPath,
    ForPathUnused,
    ForPathColumnWithoutAggregate,
    ImpossibleEdge,
    ReversedEdge,
    UnboundedShortestPath,
    UnusedGraphTable,
    ExpectedNodeOrEdge,
    ConnectionOnNonEdge,
    ConnectionUnknownNode,
    ConnectionSyntax,
    EdgeWithoutConnection,
}

impl Code {
    pub fn key(self) -> &'static str {
        match self {
            Code::MatchSyntax(_) => "match_syntax",
            Code::UnknownAlias => "unknown_alias",
            Code::MatchCombinedWithOrNot => "match_or_not",
            Code::MatchWithJoin => "match_with_join",
            Code::NotANodeTable => "not_a_node_table",
            Code::NotAnEdgeTable => "not_an_edge_table",
            Code::EdgeReused => "edge_reused",
            Code::MustBeForPath => "must_be_for_path",
            Code::ForPathUnused => "for_path_unused",
            Code::ForPathColumnWithoutAggregate => "for_path_column_without_aggregate",
            Code::ImpossibleEdge => "impossible_edge",
            Code::ReversedEdge => "reversed_edge",
            Code::UnboundedShortestPath => "unbounded_shortest_path",
            Code::UnusedGraphTable => "unused_graph_table",
            Code::ExpectedNodeOrEdge => "expected_node_or_edge",
            Code::ConnectionOnNonEdge => "connection_on_non_edge",
            Code::ConnectionUnknownNode => "connection_unknown_node",
            Code::ConnectionSyntax => "connection_syntax",
            Code::EdgeWithoutConnection => "edge_without_connection",
        }
    }

    /// The error SQL Server raises for the same mistake, when it raises one.
    pub fn server_error(self) -> Option<u32> {
        match self {
            Code::MatchCombinedWithOrNot => Some(13905),
            Code::MatchWithJoin => Some(13920),
            Code::NotANodeTable => Some(13901),
            Code::NotAnEdgeTable => Some(13902),
            Code::EdgeReused => Some(13903),
            Code::MustBeForPath => Some(13948),
            Code::ForPathUnused => Some(13949),
            Code::ForPathColumnWithoutAggregate => Some(13961),
            Code::UnknownAlias => Some(4104),
            _ => None,
        }
    }

    pub fn severity(self) -> Severity {
        match self {
            Code::ImpossibleEdge | Code::ReversedEdge | Code::UnusedGraphTable => Severity::Warning,
            Code::UnboundedShortestPath | Code::EdgeWithoutConnection => Severity::Hint,
            _ => Severity::Error,
        }
    }

    /// Feature 1 (grammar) or 4 (pattern lint).
    pub fn feature(self) -> GraphFeature {
        match self {
            Code::MatchSyntax(_)
            | Code::ExpectedNodeOrEdge
            | Code::ConnectionSyntax
            | Code::MatchCombinedWithOrNot
            | Code::MatchWithJoin => GraphFeature::Grammar,
            _ => GraphFeature::PatternLint,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SqlServerGraphDiagnostic {
    pub code: Code,
    pub severity: Severity,
    /// Byte span in the analysed text.
    pub span: Span,
    /// Message arguments in order (names, tables).
    pub args: Vec<String>,
    /// English message; the UI may translate by `code.key()` + `args`.
    pub message: String,
}

impl SqlServerGraphDiagnostic {
    pub fn server_error(&self) -> Option<u32> {
        self.code.server_error()
    }
}

fn message(code: Code, a: &[String]) -> String {
    let g = |i: usize| a.get(i).map(String::as_str).unwrap_or("?");
    match code {
        Code::MatchSyntax(k) => format!("MATCH pattern: {}", pattern_error_text(k)),
        Code::UnknownAlias => format!(
            "'{}' is not a table or alias in this query's FROM clause",
            g(0)
        ),
        Code::MatchCombinedWithOrNot => {
            "MATCH can't be combined with OR or NOT; combine MATCH clauses with AND".to_string()
        }
        Code::MatchWithJoin => format!(
            "'{}' is used in MATCH but joined with JOIN/APPLY; list graph tables with commas in FROM",
            g(0)
        ),
        Code::NotANodeTable => format!(
            "'{}' is in a node position but {} is not a node table",
            g(0),
            g(1)
        ),
        Code::NotAnEdgeTable => format!(
            "'{}' is in an edge position but {} is not an edge table",
            g(0),
            g(1)
        ),
        Code::EdgeReused => format!(
            "edge '{}' is used in more than one MATCH pattern; give each use its own alias",
            g(0)
        ),
        Code::MustBeForPath => format!(
            "'{}' is in the recursive part of SHORTEST_PATH and must be marked FOR PATH in FROM",
            g(0)
        ),
        Code::ForPathUnused => format!(
            "'{}' is marked FOR PATH but not used in the recursive part of a SHORTEST_PATH",
            g(0)
        ),
        Code::ForPathColumnWithoutAggregate => format!(
            "'{}.{}' is a FOR PATH column; read it with an aggregate such as STRING_AGG(…) WITHIN GROUP (GRAPH PATH)",
            g(0),
            g(1)
        ),
        Code::ImpossibleEdge => format!(
            "{} only connects {}; {} to {} always returns no rows",
            g(0),
            g(3),
            g(1),
            g(2)
        ),
        Code::ReversedEdge => format!(
            "{} connects {} to {}, not the other way round; flip the arrow",
            g(0),
            g(2),
            g(1)
        ),
        Code::UnboundedShortestPath => {
            "SHORTEST_PATH with + walks the whole graph; bound it with {1,n} if you know the depth"
                .to_string()
        }
        Code::UnusedGraphTable => format!(
            "{} '{}' is in FROM but not in MATCH, so every row is repeated for each of its rows",
            g(1),
            g(0)
        ),
        Code::ExpectedNodeOrEdge => "expected NODE or EDGE after AS".to_string(),
        Code::ConnectionOnNonEdge => format!(
            "CONNECTION constraints only go on edge tables; {} is not AS EDGE",
            g(0)
        ),
        Code::ConnectionUnknownNode => format!("{} is not a node table", g(0)),
        Code::ConnectionSyntax => "expected CONNECTION (node_table TO node_table, …)".to_string(),
        Code::EdgeWithoutConnection => format!(
            "edge table {} has no CONNECTION constraint, so it can link any node to any node",
            g(0)
        ),
    }
}

fn pattern_error_text(k: PatternErrorKind) -> String {
    match k {
        PatternErrorKind::Expected(what) => format!("expected {what}"),
        PatternErrorKind::UnexpectedToken => "unexpected token".into(),
        PatternErrorKind::UnclosedVertex => "unclosed node".into(),
        PatternErrorKind::UnclosedEdge => "unclosed edge; write -(edge)->".into(),
        PatternErrorKind::UnclosedGroup => "unclosed group".into(),
        PatternErrorKind::BadArrow => "bad arrow; write a-(e)->b or a<-(e)-b".into(),
        PatternErrorKind::EmptyPattern => "empty pattern".into(),
        PatternErrorKind::BadQuantifier => "bad quantifier; use + or {1,n}".into(),
        PatternErrorKind::NestingTooDeep => "nested too deeply".into(),
        PatternErrorKind::UnterminatedString => "unterminated string".into(),
        PatternErrorKind::UnterminatedComment => "unterminated comment".into(),
        PatternErrorKind::UnknownAlias => "unknown alias".into(),
    }
}

fn diag(code: Code, span: Span, args: Vec<String>) -> SqlServerGraphDiagnostic {
    SqlServerGraphDiagnostic {
        code,
        severity: code.severity(),
        span,
        message: message(code, &args),
        args,
    }
}

/// All graph diagnostics for `sql`, sorted by position.
pub fn diagnostics(sql: &str, graph: Option<&PropertyGraph>) -> Vec<SqlServerGraphDiagnostic> {
    let toks = lex(sql);
    let ddl = scan_ddl(sql, &toks);
    let catalog_given = graph.is_some();
    let mut out = ddl.diagnostics;
    // The graph the queries see: the catalog plus tables this script creates.
    let merged;
    let graph = match graph {
        Some(g) if !ddl.created.vertex_tables.is_empty() || !ddl.created.edge_tables.is_empty() => {
            let mut g = g.clone();
            for v in ddl.created.vertex_tables {
                if !g.vertex_tables.iter().any(|x| x.table == v.table) {
                    g.vertex_tables.push(v);
                }
            }
            for e in ddl.created.edge_tables {
                if !g.edge_tables.iter().any(|x| x.table == e.table) {
                    g.edge_tables.push(e);
                }
            }
            merged = g;
            Some(&merged)
        }
        Some(g) => Some(g),
        None if !ddl.created.vertex_tables.is_empty() => {
            merged = ddl.created;
            Some(&merged)
        }
        None => None,
    };
    // CONNECTION endpoints must be node tables. Without the catalog only a
    // table this script made an edge (or plain) table is known to be wrong.
    if let Some(g) = graph {
        for (t, span) in &ddl.connection_refs {
            let bad = match table_kind(g, t) {
                GraphTableKind::Node(_) => false,
                GraphTableKind::Edge(_) => true,
                GraphTableKind::Other => catalog_given,
            };
            if bad {
                out.push(diag(Code::ConnectionUnknownNode, *span, vec![t.display()]));
            }
        }
    }
    for block in query_blocks(sql) {
        if block.matches.is_empty() {
            continue;
        }
        check_block(sql, &block, graph, &mut out);
    }
    out.sort_by_key(|d| (d.span.start, d.span.end));
    out.dedup();
    out
}

fn check_block(
    _sql: &str,
    block: &QueryBlock,
    graph: Option<&PropertyGraph>,
    out: &mut Vec<SqlServerGraphDiagnostic>,
) {
    // 1. Syntax.
    for m in &block.matches {
        for e in &m.parse.errors {
            let span = e.span.shifted(m.body_span.start);
            if e.kind == PatternErrorKind::UnknownAlias {
                let name = m
                    .parse
                    .pattern
                    .variables()
                    .into_iter()
                    .find(|v| v.span == e.span)
                    .map(|v| v.name)
                    .unwrap_or_default();
                out.push(diag(Code::UnknownAlias, span, vec![name]));
            } else {
                out.push(diag(Code::MatchSyntax(e.kind), span, vec![]));
            }
        }
        if let Some(s) = m.combined_with {
            out.push(diag(Code::MatchCombinedWithOrNot, s, vec![]));
        }
    }
    let names = match_names(block);
    // 2. JOIN/APPLY.
    let mut joined_seen: Vec<&str> = Vec::new();
    for (name, span, _) in &names {
        if let Some(item) = block.item(name)
            && item.joined.is_some()
            && !joined_seen.iter().any(|n| n.eq_ignore_ascii_case(name))
        {
            joined_seen.push(name);
            out.push(diag(Code::MatchWithJoin, *span, vec![name.clone()]));
        }
    }
    // 3. Edge reuse across patterns.
    let hops = match_hops(block);
    let mut edges_seen: Vec<String> = Vec::new();
    for h in &hops {
        let Some(e) = &h.edge else { continue };
        if edges_seen.iter().any(|x| x.eq_ignore_ascii_case(e)) {
            out.push(diag(Code::EdgeReused, h.edge_span, vec![e.clone()]));
        } else {
            edges_seen.push(e.clone());
        }
    }
    // 4. FOR PATH.
    let shortest_present = hops.iter().any(|h| h.shortest);
    for (name, span, recursive) in &names {
        let Some(item) = block.item(name) else {
            continue;
        };
        if *recursive && item.for_path.is_none() {
            out.push(diag(Code::MustBeForPath, *span, vec![name.clone()]));
        }
    }
    for item in &block.from {
        if let Some(fp) = item.for_path {
            let used_recursively = names
                .iter()
                .any(|(n, _, rec)| *rec && n.eq_ignore_ascii_case(item.name()));
            if !used_recursively {
                out.push(diag(Code::ForPathUnused, fp, vec![item.name().to_string()]));
            }
        }
    }
    if shortest_present {
        for s in &block.select {
            if let SelectExpr::Column {
                qualifier: Some(q),
                column,
            } = &s.expr
                && block.item(q).is_some_and(|i| i.for_path.is_some())
            {
                out.push(diag(
                    Code::ForPathColumnWithoutAggregate,
                    s.span,
                    vec![q.clone(), column.clone()],
                ));
            }
        }
        for m in &block.matches {
            for p in &m.parse.pattern.paths {
                if p.search.is_some() {
                    let mut unbounded = None;
                    sqlly_lang::graph::pattern::walk(&p.elements, &mut |e| {
                        if let sqlly_lang::graph::pattern::PathElement::Group(g) = e
                            && let Some(q) = g.quantifier
                            && q.is_unbounded()
                        {
                            unbounded = Some(q.span);
                        }
                    });
                    if let Some(q) = unbounded {
                        out.push(diag(
                            Code::UnboundedShortestPath,
                            q.shifted(m.body_span.start),
                            vec![],
                        ));
                    }
                }
            }
        }
    }
    let Some(g) = graph else { return };
    // 5. Node/edge positions.
    let kind_of = |name: &str| {
        block
            .item(name)
            .map(|i| (table_kind(g, &i.table), i.table.display()))
    };
    for (name, span) in node_names(block) {
        if let Some((k, table)) = kind_of(&name)
            && !matches!(k, GraphTableKind::Node(_))
            && block.item(&name).is_some_and(|i| !i.table.name.is_empty())
        {
            out.push(diag(Code::NotANodeTable, span, vec![name, table]));
        }
    }
    for h in &hops {
        if let Some(e) = &h.edge
            && let Some((k, table)) = kind_of(e)
            && !matches!(k, GraphTableKind::Edge(_))
        {
            out.push(diag(
                Code::NotAnEdgeTable,
                h.edge_span,
                vec![e.clone(), table],
            ));
        }
    }
    // 6. Impossible / reversed edges.
    for h in &hops {
        let (Some(e), Some(f), Some(t)) = (&h.edge, &h.from, &h.to) else {
            continue;
        };
        let (
            Some((GraphTableKind::Edge(et), _)),
            Some((GraphTableKind::Node(fv), _)),
            Some((GraphTableKind::Node(tv), _)),
        ) = (kind_of(e), kind_of(f), kind_of(t))
        else {
            continue;
        };
        if et.is_unconstrained() {
            continue;
        }
        let allows = |a: &VertexTable, b: &VertexTable| {
            et.connections.iter().any(|c| {
                name_eq(&c.source.vertex, &a.alias) && name_eq(&c.destination.vertex, &b.alias)
            })
        };
        if allows(fv, tv) {
            continue;
        }
        let edge_name = et.table.display();
        if allows(tv, fv) {
            out.push(diag(
                Code::ReversedEdge,
                h.edge_span,
                vec![edge_name, fv.table.display(), tv.table.display()],
            ));
        } else {
            let allowed: Vec<String> = et
                .connections
                .iter()
                .map(|c| format!("{} to {}", c.source.vertex, c.destination.vertex))
                .collect();
            out.push(diag(
                Code::ImpossibleEdge,
                h.edge_span,
                vec![
                    edge_name,
                    fv.table.display(),
                    tv.table.display(),
                    allowed.join(", "),
                ],
            ));
        }
    }
    // 7. Graph tables in FROM that MATCH never mentions.
    for item in &block.from {
        let used = names
            .iter()
            .any(|(n, _, _)| n.eq_ignore_ascii_case(item.name()));
        if used || item.table.name.is_empty() {
            continue;
        }
        let what = match table_kind(g, &item.table) {
            GraphTableKind::Node(_) => "node table",
            GraphTableKind::Edge(_) => "edge table",
            GraphTableKind::Other => continue,
        };
        out.push(diag(
            Code::UnusedGraphTable,
            item.name_span(),
            vec![item.name().to_string(), what.to_string()],
        ));
    }
}

// ---------------------------------------------------------------------------
// DDL
// ---------------------------------------------------------------------------

struct DdlScan {
    diagnostics: Vec<SqlServerGraphDiagnostic>,
    /// Node/edge tables the script creates (with their CONNECTION clauses).
    created: PropertyGraph,
    /// Every table a CONNECTION clause names.
    connection_refs: Vec<(TableRef, Span)>,
}

/// `a TO b` in a CONNECTION clause, with the two names' spans.
type ConnPair = (TableRef, Span, TableRef, Span);

/// A dotted name starting at `i`; returns (TableRef, span, next index).
fn dotted(sql: &str, toks: &[Tok], mut i: usize) -> Option<(TableRef, Span, usize)> {
    let first = toks.get(i)?;
    if !first.is_ident() {
        return None;
    }
    let mut parts = vec![first.ident(sql)];
    let start = first.span.start;
    let mut end = first.span.end;
    i += 1;
    while toks.get(i).is_some_and(|t| t.is_punct(b'.'))
        && toks.get(i + 1).is_some_and(Tok::is_ident)
    {
        parts.push(toks[i + 1].ident(sql));
        end = toks[i + 1].span.end;
        i += 2;
    }
    let name = parts.pop().unwrap_or_default();
    let schema = parts.pop();
    Some((
        TableRef::new(schema.as_deref(), &name),
        Span::new(start, end),
        i,
    ))
}

/// Parse `CONNECTION ( a TO b , … )` starting at the `(` token index.
/// Returns pairs, the index after `)` and a syntax error span.
fn connection_pairs(sql: &str, toks: &[Tok], open: usize) -> (Vec<ConnPair>, usize, Option<Span>) {
    let mut pairs = Vec::new();
    if !toks.get(open).is_some_and(|t| t.is_punct(b'(')) {
        let span = toks
            .get(open)
            .map_or(Span::new(sql.len(), sql.len()), |t| t.span);
        return (pairs, open, Some(span));
    }
    let depth = toks[open].depth;
    let mut i = open + 1;
    loop {
        let Some((a, sa, next)) = dotted(sql, toks, i) else {
            let span = toks
                .get(i)
                .map_or(Span::new(sql.len(), sql.len()), |t| t.span);
            let close = (i..toks.len()).find(|&k| toks[k].is_punct(b')') && toks[k].depth == depth);
            return (pairs, close.map_or(toks.len(), |c| c + 1), Some(span));
        };
        if !toks.get(next).is_some_and(|t| t.is_word(sql, "to")) {
            let span = toks.get(next).map_or(sa, |t| t.span);
            let close =
                (next..toks.len()).find(|&k| toks[k].is_punct(b')') && toks[k].depth == depth);
            return (pairs, close.map_or(toks.len(), |c| c + 1), Some(span));
        }
        let Some((b, sb, after)) = dotted(sql, toks, next + 1) else {
            let span = toks.get(next + 1).map_or(toks[next].span, |t| t.span);
            let close =
                (next..toks.len()).find(|&k| toks[k].is_punct(b')') && toks[k].depth == depth);
            return (pairs, close.map_or(toks.len(), |c| c + 1), Some(span));
        };
        pairs.push((a, sa, b, sb));
        match toks.get(after) {
            Some(t) if t.is_punct(b',') => i = after + 1,
            Some(t) if t.is_punct(b')') => return (pairs, after + 1, None),
            Some(t) => return (pairs, after + 1, Some(t.span)),
            None => return (pairs, after, Some(Span::new(sql.len(), sql.len()))),
        }
    }
}

fn scan_ddl(sql: &str, toks: &[Tok]) -> DdlScan {
    let mut diagnostics = Vec::new();
    let mut created = PropertyGraph::new(super::IMPLICIT_GRAPH_NAME);
    // (edge table, its pairs, span) collected first, checked once every
    // created node table is known.
    let mut connections: Vec<(TableRef, Vec<ConnPair>)> = Vec::new();
    let mut edges_without: Vec<(TableRef, Span)> = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i];
        let is_create =
            t.is_word(sql, "create") && toks.get(i + 1).is_some_and(|n| n.is_word(sql, "table"));
        let is_alter =
            t.is_word(sql, "alter") && toks.get(i + 1).is_some_and(|n| n.is_word(sql, "table"));
        if !(is_create || is_alter) {
            i += 1;
            continue;
        }
        let Some((table, tspan, after_name)) = dotted(sql, toks, i + 2) else {
            i += 2;
            continue;
        };
        if is_alter {
            // ALTER TABLE e ADD CONSTRAINT c CONNECTION (…)
            let mut j = after_name;
            let stop = (after_name..toks.len())
                .find(|&k| {
                    toks[k].is_punct(b';')
                        || toks[k].is_word(sql, "go")
                        || (k > after_name
                            && (toks[k].is_word(sql, "create") || toks[k].is_word(sql, "alter")))
                })
                .unwrap_or(toks.len());
            while j < stop {
                if toks[j].is_word(sql, "connection") {
                    let (pairs, next, err) = connection_pairs(sql, toks, j + 1);
                    if let Some(s) = err {
                        diagnostics.push(diag(Code::ConnectionSyntax, s, vec![]));
                    }
                    connections.push((table.clone(), pairs));
                    j = next;
                    continue;
                }
                j += 1;
            }
            i = stop.max(i + 1);
            continue;
        }
        // CREATE TABLE name ( … ) [AS NODE|EDGE]
        let open = after_name;
        if !toks.get(open).is_some_and(|t| t.is_punct(b'(')) {
            // `CREATE TABLE e AS EDGE` (no columns) is legal for edges.
            if toks.get(open).is_some_and(|t| t.is_word(sql, "as")) {
                let kind_tok = toks.get(open + 1);
                record_kind(
                    sql,
                    &table,
                    tspan,
                    kind_tok,
                    &[],
                    &mut created,
                    &mut diagnostics,
                    &mut edges_without,
                    toks.get(open),
                );
            }
            i = open.max(i + 1);
            continue;
        }
        let depth = toks[open].depth;
        let close = (open + 1..toks.len())
            .find(|&k| toks[k].is_punct(b')') && toks[k].depth == depth)
            .unwrap_or(toks.len());
        // Columns (for properties) and inline CONNECTION constraints.
        let mut cols: Vec<String> = Vec::new();
        let mut inline: Vec<(Vec<ConnPair>, Span)> = Vec::new();
        let mut item_start = true;
        let mut k = open + 1;
        while k < close {
            let c = &toks[k];
            if c.depth == depth + 1 && c.is_punct(b',') {
                item_start = true;
                k += 1;
                continue;
            }
            if c.is_word(sql, "connection") && c.depth == depth + 1 {
                let (pairs, next, err) = connection_pairs(sql, toks, k + 1);
                if let Some(s) = err {
                    diagnostics.push(diag(Code::ConnectionSyntax, s, vec![]));
                }
                inline.push((pairs, c.span));
                k = next;
                item_start = false;
                continue;
            }
            if item_start && c.is_ident() && c.depth == depth + 1 {
                let w = c.text(sql);
                if ![
                    "constraint",
                    "primary",
                    "unique",
                    "index",
                    "foreign",
                    "check",
                    "period",
                ]
                .iter()
                .any(|x| w.eq_ignore_ascii_case(x))
                {
                    cols.push(c.ident(sql));
                }
            }
            item_start = false;
            k += 1;
        }
        let as_tok = toks.get(close + 1).filter(|t| t.is_word(sql, "as"));
        let kind_tok = as_tok.and_then(|_| toks.get(close + 2));
        let is_edge = kind_tok.is_some_and(|t| t.is_word(sql, "edge"));
        if !inline.is_empty() && !is_edge {
            for (_, s) in &inline {
                diagnostics.push(diag(Code::ConnectionOnNonEdge, *s, vec![table.display()]));
            }
        }
        if is_edge {
            for (pairs, _) in inline {
                connections.push((table.clone(), pairs));
            }
        }
        if as_tok.is_some() {
            record_kind(
                sql,
                &table,
                tspan,
                kind_tok,
                &cols,
                &mut created,
                &mut diagnostics,
                &mut edges_without,
                as_tok,
            );
        }
        i = close + 1;
    }
    // Check CONNECTION endpoints and attach them to created edges.
    let alias_of = |t: &TableRef| t.name.clone();
    let mut connection_refs = Vec::new();
    for (edge, pairs) in &connections {
        for (a, sa, b, sb) in pairs {
            connection_refs.push((a.clone(), *sa));
            connection_refs.push((b.clone(), *sb));
            if let Some(e) = created
                .edge_tables
                .iter_mut()
                .find(|e| name_eq(&e.table.name, &edge.name))
            {
                let ep = |v: String| EdgeEndpoint {
                    vertex: v,
                    edge_columns: Vec::new(),
                    vertex_columns: Vec::new(),
                };
                e.connections.push(EdgeConnection {
                    source: ep(alias_of(a)),
                    destination: ep(alias_of(b)),
                });
            }
        }
    }
    for (edge, span) in edges_without {
        let has = connections
            .iter()
            .any(|(e, p)| name_eq(&e.name, &edge.name) && !p.is_empty());
        if !has {
            diagnostics.push(diag(
                Code::EdgeWithoutConnection,
                span,
                vec![edge.display()],
            ));
        }
    }
    DdlScan {
        diagnostics,
        created,
        connection_refs,
    }
}

#[allow(clippy::too_many_arguments)]
fn record_kind(
    sql: &str,
    table: &TableRef,
    tspan: Span,
    kind_tok: Option<&Tok>,
    cols: &[String],
    created: &mut PropertyGraph,
    diagnostics: &mut Vec<SqlServerGraphDiagnostic>,
    edges_without: &mut Vec<(TableRef, Span)>,
    as_tok: Option<&Tok>,
) {
    let label = LabelDef::new(
        &table.name,
        &cols.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    match kind_tok {
        Some(k) if k.is_word(sql, "node") => created.vertex_tables.push(VertexTable {
            alias: table.name.clone(),
            table: table.clone(),
            key: Vec::new(),
            labels: vec![label],
        }),
        Some(k) if k.is_word(sql, "edge") => {
            created.edge_tables.push(EdgeTable {
                alias: table.name.clone(),
                table: table.clone(),
                key: Vec::new(),
                connections: Vec::new(),
                labels: vec![label],
            });
            edges_without.push((table.clone(), tspan));
        }
        Some(k) if k.is_word(sql, "filetable") => {}
        Some(k) if k.kind == TokKind::Word || k.kind == TokKind::Quoted => {
            diagnostics.push(diag(Code::ExpectedNodeOrEdge, k.span, vec![]));
        }
        _ => {
            let span = as_tok.map_or(tspan, |t| t.span);
            diagnostics.push(diag(Code::ExpectedNodeOrEdge, span, vec![]));
        }
    }
}

#[cfg(test)]
#[path = "diagnostics_tests.rs"]
mod tests;

//! Resolving the names a query uses against the database's implicit graph
//! (the [`PropertyGraph`] [`super::SqlServerGraph`] loads from the catalog),
//! and walking a MATCH pattern hop by hop with SHORTEST_PATH context.

use super::statement::{FromItem, MatchClause, QueryBlock};
use sqlly_lang::graph::pattern::{
    EdgePattern, GraphPattern, PathElement, PathSearch, Span, VertexPattern, walk,
};
use sqlly_lang::graph::{EdgeTable, PropertyGraph, TableRef, VertexTable, name_eq};

/// What a FROM-clause table is in the graph.
#[derive(Debug, Clone, Copy)]
pub enum GraphTableKind<'g> {
    Node(&'g VertexTable),
    Edge(&'g EdgeTable),
    /// A table the graph does not list (an ordinary relational table, or
    /// one the catalog has not loaded).
    Other,
}

fn schema_matches(want: Option<&str>, have: Option<&str>) -> bool {
    match (want, have) {
        (None, None) => true,
        (None, Some(h)) => h.eq_ignore_ascii_case("dbo"),
        (Some(w), None) => w.eq_ignore_ascii_case("dbo"),
        (Some(w), Some(h)) => name_eq(w, h),
    }
}

/// Find a node or edge table by table reference. A reference without a
/// schema matches `dbo` first, then any schema.
pub fn table_kind<'g>(g: &'g PropertyGraph, t: &TableRef) -> GraphTableKind<'g> {
    let find_v = |exact: bool| {
        g.vertex_tables.iter().find(|v| {
            name_eq(&v.table.name, &t.name)
                && (!exact || schema_matches(t.schema.as_deref(), v.table.schema.as_deref()))
        })
    };
    let find_e = |exact: bool| {
        g.edge_tables.iter().find(|e| {
            name_eq(&e.table.name, &t.name)
                && (!exact || schema_matches(t.schema.as_deref(), e.table.schema.as_deref()))
        })
    };
    if let Some(v) = find_v(true) {
        return GraphTableKind::Node(v);
    }
    if let Some(e) = find_e(true) {
        return GraphTableKind::Edge(e);
    }
    if t.schema.is_none() {
        if let Some(v) = find_v(false) {
            return GraphTableKind::Node(v);
        }
        if let Some(e) = find_e(false) {
            return GraphTableKind::Edge(e);
        }
    }
    GraphTableKind::Other
}

/// Kind of the FROM item a MATCH name refers to.
pub fn item_kind<'g>(
    g: &'g PropertyGraph,
    block: &QueryBlock,
    name: &str,
) -> Option<(GraphTableKind<'g>, FromItem)> {
    let item = block.item(name)?;
    Some((table_kind(g, &item.table), item.clone()))
}

/// One edge of a MATCH pattern with its neighbours, absolute spans and
/// whether it sits in a SHORTEST_PATH's recursive (quantified) section.
#[derive(Debug, Clone)]
pub struct MatchHop {
    /// Index of the MATCH clause in the block.
    pub clause: usize,
    /// Index of the AND-separated path inside the clause.
    pub path: usize,
    pub source: Option<String>,
    pub edge: Option<String>,
    pub destination: Option<String>,
    /// Source and destination in edge direction.
    pub from: Option<String>,
    pub to: Option<String>,
    pub edge_span: Span,
    pub span: Span,
    pub recursive: bool,
    pub shortest: bool,
}

fn var(v: Option<&VertexPattern>) -> Option<String> {
    v.and_then(|v| v.filler.variable.as_ref())
        .map(|i| i.name.clone())
}

fn quantified_spans(elements: &[PathElement]) -> Vec<Span> {
    let mut out = Vec::new();
    walk(elements, &mut |e| {
        if let PathElement::Group(g) = e
            && g.quantifier.is_some()
        {
            out.push(g.span);
        }
    });
    out
}

/// Every hop of every MATCH clause in the block, in source order.
pub fn match_hops(block: &QueryBlock) -> Vec<MatchHop> {
    let mut out = Vec::new();
    for (ci, m) in block.matches.iter().enumerate() {
        out.extend(clause_hops(ci, m));
    }
    out
}

pub fn clause_hops(ci: usize, m: &MatchClause) -> Vec<MatchHop> {
    let base = m.body_span.start;
    let mut out = Vec::new();
    for (pi, p) in m.parse.pattern.paths.iter().enumerate() {
        let groups = quantified_spans(&p.elements);
        let single = GraphPattern {
            paths: vec![p.clone()],
            where_clause: None,
            span: p.span,
        };
        for h in single.hops() {
            let (from, to) = h.oriented();
            let edge: &EdgePattern = h.edge;
            let start = h
                .source
                .map_or(edge.span.start, |s| s.span.start.min(edge.span.start));
            let end = h
                .destination
                .map_or(edge.span.end, |d| d.span.end.max(edge.span.end));
            out.push(MatchHop {
                clause: ci,
                path: pi,
                source: var(h.source),
                edge: edge.filler.variable.as_ref().map(|i| i.name.clone()),
                destination: var(h.destination),
                from: var(from),
                to: var(to),
                edge_span: edge.span.shifted(base),
                span: Span::new(start, end).shifted(base),
                recursive: groups
                    .iter()
                    .any(|g| g.start <= edge.span.start && edge.span.end <= g.end),
                shortest: p.search == Some(PathSearch::AnyShortest),
            });
        }
    }
    out
}

/// Every alias the MATCH clauses of a block use, with absolute spans and
/// whether the use is inside a recursive section.
pub fn match_names(block: &QueryBlock) -> Vec<(String, Span, bool)> {
    let mut out = Vec::new();
    for m in &block.matches {
        let base = m.body_span.start;
        for p in &m.parse.pattern.paths {
            let groups = quantified_spans(&p.elements);
            walk(&p.elements, &mut |e| {
                let filler = match e {
                    PathElement::Vertex(v) => &v.filler,
                    PathElement::Edge(ed) => &ed.filler,
                    PathElement::Group(_) => return,
                };
                if let Some(v) = &filler.variable {
                    let rec = groups
                        .iter()
                        .any(|g| g.start <= v.span.start && v.span.end <= g.end);
                    out.push((v.name.clone(), v.span.shifted(base), rec));
                }
            });
        }
    }
    out
}

/// Vertex variables in node positions of the block's MATCH clauses.
pub fn node_names(block: &QueryBlock) -> Vec<(String, Span)> {
    let mut out = Vec::new();
    for m in &block.matches {
        let base = m.body_span.start;
        for v in m.parse.pattern.vertices() {
            if let Some(i) = &v.filler.variable {
                out.push((i.name.clone(), i.span.shifted(base)));
            }
        }
    }
    out
}

//! The dialect-neutral path-pattern AST.
//!
//! SQL/PGQ `(a IS Person)-[e IS Knows]->(b)`, SQL Server
//! `MATCH(a-(e)->b)` and Cypher `(a:Person)-[e:KNOWS]->(b)` all parse into
//! the same [`GraphPattern`]. Every node carries a byte [`Span`] into the
//! text the parser was given, so the editor can map completion, lint and
//! plan-annotation results back to the buffer.

use serde::{Deserialize, Serialize};

/// Half-open byte range `[start, end)` into the parsed text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self {
            start,
            end: end.max(start),
        }
    }

    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn contains(&self, offset: usize) -> bool {
        self.start <= offset && offset < self.end
    }

    /// Like [`Span::contains`] but also true at `end` (a caret just after).
    pub fn touches(&self, offset: usize) -> bool {
        self.start <= offset && offset <= self.end
    }

    #[must_use]
    pub fn shifted(self, by: usize) -> Span {
        Span::new(self.start + by, self.end + by)
    }

    #[must_use]
    pub fn cover(self, other: Span) -> Span {
        Span::new(self.start.min(other.start), self.end.max(other.end))
    }

    /// The covered text, or `""` when the span does not fit `text`.
    pub fn slice(self, text: &str) -> &str {
        text.get(self.start..self.end).unwrap_or("")
    }
}

/// An identifier as written: `name` is unquoted/unescaped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ident {
    pub name: String,
    pub quoted: bool,
    pub span: Span,
}

impl Ident {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            quoted: false,
            span: Span::default(),
        }
    }
}

/// Raw source text of an expression the pattern parser does not interpret
/// (element `WHERE` bodies, Cypher property values).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snippet {
    pub text: String,
    pub span: Span,
}

/// How a label was introduced, so rendering can keep the user's spelling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LabelSyntax {
    #[default]
    Is,
    Colon,
    /// Implied (SQL Server: the alias's table is the label).
    Implied,
}

/// A label expression: `Person`, `Person | Company`, `!Tag`, `%`, `A & B`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LabelExpr {
    Label(Ident),
    /// `%`: any label.
    Wildcard(Span),
    Not(Box<LabelExpr>),
    And(Vec<LabelExpr>),
    Or(Vec<LabelExpr>),
}

impl LabelExpr {
    /// Every label name mentioned, in order (including under `!`).
    pub fn names(&self) -> Vec<&Ident> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    fn collect<'a>(&'a self, out: &mut Vec<&'a Ident>) {
        match self {
            LabelExpr::Label(i) => out.push(i),
            LabelExpr::Wildcard(_) => {}
            LabelExpr::Not(e) => e.collect(out),
            LabelExpr::And(v) | LabelExpr::Or(v) => v.iter().for_each(|e| e.collect(out)),
        }
    }

    /// The single positive label when the expression is just `Label`.
    pub fn single(&self) -> Option<&str> {
        match self {
            LabelExpr::Label(i) => Some(&i.name),
            _ => None,
        }
    }

    /// Labels an element could carry: `A|B` → [A, B], `A&B` → [A, B],
    /// `!A`/`%` → [] (unknown/any).
    pub fn positive_names(&self) -> Vec<&str> {
        match self {
            LabelExpr::Label(i) => vec![i.name.as_str()],
            LabelExpr::Or(v) | LabelExpr::And(v) => {
                v.iter().flat_map(|e| e.positive_names()).collect()
            }
            LabelExpr::Not(_) | LabelExpr::Wildcard(_) => vec![],
        }
    }
}

/// A Cypher inline property map entry `{name: 'x'}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyPredicate {
    pub key: Ident,
    pub value: Snippet,
}

/// The label slot of an element, with the span between the delimiters so
/// IntelliSense can tell `(a IS |)` from `(a| IS X)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LabelSlot {
    pub syntax: LabelSyntax,
    /// `None` when the user typed `IS`/`:` but no label yet.
    pub expr: Option<LabelExpr>,
    /// From the `IS`/`:` keyword to the end of the expression.
    pub span: Span,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementFiller {
    pub variable: Option<Ident>,
    pub label: Option<LabelSlot>,
    pub properties: Vec<PropertyPredicate>,
    pub where_clause: Option<Snippet>,
    /// Interior span (between the delimiters).
    pub inner_span: Span,
}

impl ElementFiller {
    pub fn label_expr(&self) -> Option<&LabelExpr> {
        self.label.as_ref().and_then(|l| l.expr.as_ref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VertexPattern {
    pub filler: ElementFiller,
    pub span: Span,
}

/// Edge direction. `Any` is "either direction" (`-[]-`, `<-[]->`, Cypher
/// `-[]-`); `Undirected` is SQL/PGQ's undirected edge (`~[]~`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EdgeDirection {
    Right,
    Left,
    Any,
    Undirected,
}

/// `{min, max}` repetition. `max: None` is unbounded (feature 4 flags it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quantifier {
    pub min: u32,
    pub max: Option<u32>,
    pub span: Span,
}

impl Quantifier {
    pub fn is_unbounded(&self) -> bool {
        self.max.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgePattern {
    pub filler: ElementFiller,
    pub direction: EdgeDirection,
    /// `false` for abbreviated edges (`->`, `<-`, `-`) with no filler.
    pub full: bool,
    pub quantifier: Option<Quantifier>,
    pub span: Span,
}

/// A parenthesised sub-path (`((a)-[e]->(b)){1,3}`), or top-level/inner
/// alternation (`… | …`). Each alternative is a concatenation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupPattern {
    pub alternatives: Vec<Vec<PathElement>>,
    pub where_clause: Option<Snippet>,
    pub quantifier: Option<Quantifier>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathElement {
    Vertex(VertexPattern),
    Edge(EdgePattern),
    Group(GroupPattern),
}

impl PathElement {
    pub fn span(&self) -> Span {
        match self {
            PathElement::Vertex(v) => v.span,
            PathElement::Edge(e) => e.span,
            PathElement::Group(g) => g.span,
        }
    }
}

/// The path search prefix (`ANY SHORTEST`, Cypher `shortestPath(…)`, SQL
/// Server `SHORTEST_PATH(…)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathSearch {
    All,
    Any(u32),
    AnyShortest,
    AllShortest,
    ShortestK(u32),
    ShortestKGroups(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathMode {
    Walk,
    Trail,
    Acyclic,
    Simple,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathPattern {
    /// `p = …`.
    pub variable: Option<Ident>,
    pub search: Option<PathSearch>,
    pub mode: Option<PathMode>,
    pub elements: Vec<PathElement>,
    pub span: Span,
}

/// A whole graph pattern: comma-separated paths plus an optional trailing
/// `WHERE` (SQL/PGQ graph-pattern WHERE; not Cypher's clause WHERE, which
/// the Cypher front-end leaves to the caller).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphPattern {
    pub paths: Vec<PathPattern>,
    pub where_clause: Option<Snippet>,
    pub span: Span,
}

/// One edge with the vertex patterns immediately before and after it.
#[derive(Debug, Clone, Copy)]
pub struct Hop<'a> {
    pub source: Option<&'a VertexPattern>,
    pub edge: &'a EdgePattern,
    pub destination: Option<&'a VertexPattern>,
}

impl Hop<'_> {
    /// Source/destination in edge direction order: for `<-[]-` the vertex
    /// written on the right is the source.
    pub fn oriented(&self) -> (Option<&VertexPattern>, Option<&VertexPattern>) {
        match self.edge.direction {
            EdgeDirection::Left => (self.destination, self.source),
            _ => (self.source, self.destination),
        }
    }
}

/// Where a variable is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VariableKind {
    Vertex,
    Edge,
    Path,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableDecl {
    pub name: String,
    pub kind: VariableKind,
    /// Labels from the declaring element's label expression.
    pub labels: Vec<String>,
    pub span: Span,
}

impl GraphPattern {
    /// Every vertex pattern, depth-first in source order.
    pub fn vertices(&self) -> Vec<&VertexPattern> {
        let mut out = Vec::new();
        for p in &self.paths {
            walk(&p.elements, &mut |e| {
                if let PathElement::Vertex(v) = e {
                    out.push(v);
                }
            });
        }
        out
    }

    /// Every edge pattern, depth-first in source order.
    pub fn edges(&self) -> Vec<&EdgePattern> {
        let mut out = Vec::new();
        for p in &self.paths {
            walk(&p.elements, &mut |e| {
                if let PathElement::Edge(ed) = e {
                    out.push(ed);
                }
            });
        }
        out
    }

    /// Every edge with its neighbouring vertex patterns. Across a group
    /// boundary the neighbour is the vertex just outside the group.
    pub fn hops(&self) -> Vec<Hop<'_>> {
        let mut out = Vec::new();
        for p in &self.paths {
            collect_hops(&p.elements, None, None, &mut out);
        }
        out
    }

    /// Variable declarations in source order. Repeated names (a join on the
    /// same vertex) appear once, with the union of their labels.
    pub fn variables(&self) -> Vec<VariableDecl> {
        let mut out: Vec<VariableDecl> = Vec::new();
        let mut add = |name: &Ident, kind: VariableKind, labels: Vec<String>| {
            if let Some(existing) = out
                .iter_mut()
                .find(|d| d.name.eq_ignore_ascii_case(&name.name))
            {
                for l in labels {
                    if !existing.labels.iter().any(|x| x.eq_ignore_ascii_case(&l)) {
                        existing.labels.push(l);
                    }
                }
            } else {
                out.push(VariableDecl {
                    name: name.name.clone(),
                    kind,
                    labels,
                    span: name.span,
                });
            }
        };
        for p in &self.paths {
            if let Some(v) = &p.variable {
                add(v, VariableKind::Path, vec![]);
            }
            walk(&p.elements, &mut |e| {
                let (filler, kind) = match e {
                    PathElement::Vertex(v) => (&v.filler, VariableKind::Vertex),
                    PathElement::Edge(ed) => (&ed.filler, VariableKind::Edge),
                    PathElement::Group(_) => return,
                };
                if let Some(var) = &filler.variable {
                    let labels = filler
                        .label_expr()
                        .map(|l| l.positive_names().into_iter().map(str::to_string).collect())
                        .unwrap_or_default();
                    add(var, kind, labels);
                }
            });
        }
        out
    }

    /// The innermost element whose span contains `offset`.
    pub fn element_at(&self, offset: usize) -> Option<&PathElement> {
        fn find(elements: &[PathElement], offset: usize) -> Option<&PathElement> {
            for e in elements {
                if e.span().touches(offset) {
                    if let PathElement::Group(g) = e {
                        for alt in &g.alternatives {
                            if let Some(inner) = find(alt, offset) {
                                return Some(inner);
                            }
                        }
                    }
                    return Some(e);
                }
            }
            None
        }
        self.paths.iter().find_map(|p| find(&p.elements, offset))
    }

    /// True when any quantifier anywhere has no upper bound.
    pub fn has_unbounded_quantifier(&self) -> bool {
        let mut found = false;
        for p in &self.paths {
            walk(&p.elements, &mut |e| match e {
                PathElement::Edge(ed) if ed.quantifier.is_some_and(|q| q.is_unbounded()) => {
                    found = true
                }
                PathElement::Group(g) if g.quantifier.is_some_and(|q| q.is_unbounded()) => {
                    found = true
                }
                _ => {}
            });
        }
        found
    }
}

/// Pre-order walk over elements, descending into groups.
pub fn walk<'a>(elements: &'a [PathElement], f: &mut dyn FnMut(&'a PathElement)) {
    for e in elements {
        f(e);
        if let PathElement::Group(g) = e {
            for alt in &g.alternatives {
                walk(alt, f);
            }
        }
    }
}

fn first_vertex(elements: &[PathElement]) -> Option<&VertexPattern> {
    match elements.first()? {
        PathElement::Vertex(v) => Some(v),
        PathElement::Group(g) => g.alternatives.first().and_then(|a| first_vertex(a)),
        PathElement::Edge(_) => None,
    }
}

fn last_vertex(elements: &[PathElement]) -> Option<&VertexPattern> {
    match elements.last()? {
        PathElement::Vertex(v) => Some(v),
        PathElement::Group(g) => g.alternatives.first().and_then(|a| last_vertex(a)),
        PathElement::Edge(_) => None,
    }
}

fn collect_hops<'a>(
    elements: &'a [PathElement],
    before: Option<&'a VertexPattern>,
    after: Option<&'a VertexPattern>,
    out: &mut Vec<Hop<'a>>,
) {
    for (i, e) in elements.iter().enumerate() {
        let prev = if i == 0 {
            before
        } else {
            last_vertex(&elements[i - 1..i])
        };
        let next = if i + 1 == elements.len() {
            after
        } else {
            first_vertex(&elements[i + 1..])
        };
        match e {
            PathElement::Edge(edge) => out.push(Hop {
                source: prev,
                edge,
                destination: next,
            }),
            PathElement::Group(g) => {
                for alt in &g.alternatives {
                    collect_hops(alt, prev, next, out);
                }
            }
            PathElement::Vertex(_) => {}
        }
    }
}

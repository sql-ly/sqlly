//! Pattern-aware IntelliSense.
//!
//! Feature 2: vertex labels inside `(a IS ▏)` / `(a:▏)`, and edge labels
//! inside `-[IS ▏]->` filtered to the labels that can connect the adjacent
//! vertex labels ([`PropertyGraph::edge_labels_between`], direction-aware).
//! Feature 3: properties after `a.` for pattern variables, and Cypher
//! property-map keys (`(a:Person {▏`). Plus the small things around them:
//! graph names in `GRAPH_TABLE(▏` / `cypher('▏`, `MATCH` / `COLUMNS` /
//! `IS` keywords, pattern variables in COLUMNS / RETURN, SQL Server `MATCH`
//! node and edge aliases, and vertex tables after `SOURCE` / `REFERENCES`
//! in property graph DDL. Owner: see `docs/graph/ownership.md`.
//!
//! [`complete_graph`] returns `None` when the caret is not in a graph
//! context, so the caller falls through to ordinary SQL completion, and
//! `Some` (possibly empty) when it is — a graph pattern is not SQL, and SQL
//! suggestions there are noise. One statement is scanned and one pattern
//! parsed per call; no catalog-wide scans.

use sqlly_lang::graph::keywords::graph_functions;
use sqlly_lang::graph::pattern::{
    EdgeDirection, GraphPattern, PathElement, VariableKind, VertexPattern, walk,
};
use sqlly_lang::graph::{GraphDialect, PatternSyntax, PropertyGraph, name_eq};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

use super::ddl::scripted_graphs;
use super::lint::{allowed_edge_labels, resolve_graph, vertex_labels};
use super::sites::{GraphSite, Host, SiteKind, is_word_byte, site_at};
use crate::intellisense::{
    CompletionItem, CompletionKind, CompletionSource, qualified_object_score,
};

/// What the caller knows about the connection.
#[derive(Debug, Clone, Copy)]
pub struct GraphCompletionInput<'a> {
    /// Graphs loaded from the connection (schema tree / catalog). Graphs the
    /// script itself creates are added automatically.
    pub graphs: &'a [PropertyGraph],
    pub host: Host,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphCompletions {
    pub items: Vec<CompletionItem>,
    /// Start of the text an accepted item replaces (the caret is the end).
    pub replace_start: usize,
}

/// Score bands. Labels that fit the surrounding pattern outrank the rest.
const FIT_SCORE: i32 = 100;
const OTHER_SCORE: i32 = 70;
const KEYWORD_SCORE: i32 = 60;

/// Completions for the caret, or `None` outside graph text.
pub fn complete_graph(
    text: &str,
    cursor: usize,
    input: GraphCompletionInput<'_>,
) -> Option<GraphCompletions> {
    let mut cursor = cursor.min(text.len());
    while !text.is_char_boundary(cursor) {
        cursor -= 1;
    }
    if let Some(quoted) = complete_in_open_quote(text, cursor, input) {
        return Some(quoted);
    }
    complete_at(text, cursor, input).map(|(c, _)| c)
}

/// The caret sits in a name the user opened a quote for (`IS "Ar▏`,
/// `a."na▏`, `` (a:`Pe▏ ``): complete on the text without the quote, then
/// write every name quoted in the syntax's style, replacing from the
/// opening quote through an already-typed (or auto-paired) closer.
fn complete_in_open_quote(
    text: &str,
    cursor: usize,
    input: GraphCompletionInput<'_>,
) -> Option<GraphCompletions> {
    let b = text.as_bytes();
    let quote_at = word_start(text, cursor).checked_sub(1)?;
    let quote = b[quote_at];
    if !matches!(quote, b'"' | b'`') {
        return None;
    }
    // A closing quote (`"Artist"▏`) or an escaped one (`""`) is not an opener.
    if quote_at > 0 && (is_word_byte(b[quote_at - 1]) || b[quote_at - 1] == quote) {
        return None;
    }
    let rest = text[cursor..]
        .bytes()
        .take_while(|c| is_word_byte(*c))
        .count();
    let closer = b.get(cursor + rest) == Some(&quote);
    let end = if closer { cursor + rest + 1 } else { cursor };
    let plain = format!(
        "{}{}{}",
        &text[..quote_at],
        &text[quote_at + 1..cursor],
        &text[end..]
    );
    let (completions, syntax) = complete_at(&plain, cursor - 1, input)?;
    let expected = match syntax {
        PatternSyntax::SqlPgq => b'"',
        PatternSyntax::Cypher => b'`',
        PatternSyntax::SqlServerMatch => return None,
    };
    if quote != expected {
        return None;
    }
    let items = completions
        .items
        .into_iter()
        .filter(|i| {
            matches!(
                i.kind,
                CompletionKind::Type | CompletionKind::Column | CompletionKind::Table
            )
        })
        .map(|mut item| {
            let suffix = if item.insert_text.ends_with(": ") {
                ": "
            } else {
                ""
            };
            item.insert_text = format!("{}{suffix}", quote_always(syntax, &item.label));
            item.replace_span = Some((quote_at, end));
            item
        })
        .collect();
    Some(GraphCompletions {
        items,
        replace_start: quote_at,
    })
}

/// `name` in the syntax's quotes, embedded quotes doubled.
fn quote_always(syntax: PatternSyntax, name: &str) -> String {
    match syntax {
        PatternSyntax::Cypher => format!("`{}`", name.replace('`', "``")),
        PatternSyntax::SqlServerMatch => format!("[{}]", name.replace(']', "]]")),
        PatternSyntax::SqlPgq => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

fn complete_at(
    text: &str,
    cursor: usize,
    input: GraphCompletionInput<'_>,
) -> Option<(GraphCompletions, PatternSyntax)> {
    let site = site_at(text, cursor, input.host)?;
    let syntax = site.syntax;
    let prefix_start = word_start(text, cursor);
    let prefix = &text[prefix_start..cursor];
    let mut c = Ctx {
        text,
        cursor,
        prefix,
        site: &site,
        host: input.host,
        items: Vec::new(),
    };
    if in_literal_or_comment(text, site.body.start.min(cursor), cursor) && !c.in_graph_name() {
        return Some((c.finish(prefix_start), syntax));
    }
    let scripted;
    let graphs: Vec<&PropertyGraph> = {
        let mut v: Vec<&PropertyGraph> = Vec::new();
        scripted = if text.len() < 4_000_000 {
            scripted_graphs(text, input.host)
        } else {
            Vec::new()
        };
        for g in scripted.iter().chain(input.graphs.iter()) {
            if !v.iter().any(|o| name_eq(&o.name, &g.name)) {
                v.push(g);
            }
        }
        v
    };
    let owned: Vec<PropertyGraph>;
    let graph_slice: &[PropertyGraph] = if graphs.len() == input.graphs.len()
        && graphs
            .iter()
            .zip(input.graphs)
            .all(|(a, b)| std::ptr::eq(*a, b))
    {
        input.graphs
    } else {
        owned = graphs.into_iter().cloned().collect();
        &owned
    };
    let handled = match site.kind {
        SiteKind::Ddl => c.ddl(),
        SiteKind::SqlServerMatch => c.sqlserver(resolve_graph(&site, graph_slice)),
        _ => c.query_site(graph_slice),
    };
    if !handled {
        return None;
    }
    Some((c.finish(prefix_start), syntax))
}

struct Ctx<'a> {
    text: &'a str,
    cursor: usize,
    prefix: &'a str,
    site: &'a GraphSite,
    host: Host,
    items: Vec<CompletionItem>,
}

impl Ctx<'_> {
    fn finish(mut self, replace_start: usize) -> GraphCompletions {
        self.items.sort_by(|a, b| {
            b.score.cmp(&a.score).then_with(|| {
                a.label
                    .to_ascii_lowercase()
                    .cmp(&b.label.to_ascii_lowercase())
            })
        });
        let mut seen: Vec<(String, CompletionKind)> = Vec::new();
        self.items.retain(|i| {
            let key = (i.label.to_ascii_lowercase(), i.kind);
            if seen.contains(&key) {
                false
            } else {
                seen.push(key);
                true
            }
        });
        GraphCompletions {
            items: self.items,
            replace_start,
        }
    }

    fn push(
        &mut self,
        label: &str,
        insert: String,
        kind: CompletionKind,
        score: i32,
        detail: String,
    ) {
        let bonus = if self.prefix.is_empty() {
            0
        } else {
            match qualified_object_score(self.prefix, label) {
                Some(s) => s,
                None => return,
            }
        };
        // The word already typed in full is not a suggestion.
        if !self.prefix.is_empty() && label == self.prefix && kind == CompletionKind::Keyword {
            return;
        }
        self.items.push(CompletionItem {
            label: label.to_string(),
            insert_text: insert,
            kind,
            source: CompletionSource::LiveMetadata,
            score: score + bonus,
            detail,
            replace_span: None,
        });
    }

    fn keyword(&mut self, kw: &str) {
        self.push(
            kw,
            kw.to_string(),
            CompletionKind::Keyword,
            KEYWORD_SCORE,
            String::new(),
        );
    }

    fn in_graph_name(&self) -> bool {
        self.site
            .graph_name_span
            .is_some_and(|s| s.touches(self.cursor))
    }

    /// `name` as it must be written to reach the stored name: quoted when
    /// it has characters a bare name cannot, or — in SQL/PGQ — when the
    /// engine would fold its case (`"Artist"` on PostgreSQL, `"Person"` on
    /// Oracle) or it is a reserved word. Cypher names are case-sensitive and
    /// never folded.
    fn quote(&self, name: &str) -> String {
        if self.site.syntax == PatternSyntax::SqlPgq
            && let Host::Sql(dialect) = self.host
        {
            return engine_for(dialect)
                .quote_identifier_if_needed(name)
                .into_owned();
        }
        let plain =
            name.bytes().enumerate().all(|(i, b)| {
                b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit())
            }) && !name.is_empty();
        if plain {
            return name.to_string();
        }
        match self.site.syntax {
            PatternSyntax::Cypher => format!("`{}`", name.replace('`', "``")),
            PatternSyntax::SqlServerMatch => format!("[{}]", name.replace(']', "]]")),
            PatternSyntax::SqlPgq => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }

    fn graph_names(&mut self, graphs: &[PropertyGraph]) {
        for g in graphs {
            let insert = if self.site.kind == SiteKind::GraphTable {
                self.quote(&g.name)
            } else {
                g.name.clone()
            };
            let detail = format!(
                "property graph · {} vertex labels, {} edge labels",
                g.vertex_labels().len(),
                g.edge_labels().len()
            );
            self.push(&g.name, insert, CompletionKind::Table, FIT_SCORE, detail);
        }
    }

    // ---- GRAPH_TABLE, cypher(), bare Cypher, FalkorDB ------------------

    fn query_site(&mut self, graphs: &[PropertyGraph]) -> bool {
        let site = self.site;
        let cursor = self.cursor;
        // Graph name slot.
        if self.in_graph_name()
            || (site.kind == SiteKind::GraphTable
                && site.graph_name.is_none()
                && cursor >= site.body.start
                && site.match_span.is_none_or(|m| cursor <= m.start))
        {
            self.graph_names(graphs);
            return true;
        }
        let graph = resolve_graph(site, graphs);
        if site.kind == SiteKind::GraphTable {
            if let Some(name) = site.graph_name_span
                && cursor > name.end
                && site.match_span.is_none_or(|m| cursor <= m.end)
            {
                self.keyword("MATCH");
                return true;
            }
            if let Some(cols) = site.columns
                && cols.touches(cursor)
            {
                self.references(graph, graphs);
                return true;
            }
        }
        let prefix_start = cursor - self.prefix.len();
        if let Some(p) = site.patterns.iter().find(|p| {
            let end = p.base + p.parse.end;
            prefix_start >= p.base && cursor <= end + trailing_ws(self.text, end)
        }) && (cursor > p.base || site.kind != SiteKind::GraphTable)
            && self.in_pattern(p.base, &p.parse.pattern, graph, graphs)
        {
            return true;
        }
        if site.references.iter().any(|r| r.touches(cursor)) {
            self.references(graph, graphs);
            return true;
        }
        if site.kind == SiteKind::GraphTable {
            // Between the pattern and COLUMNS / the closing paren.
            if cursor <= site.body.end {
                if site.columns.is_none() {
                    self.push(
                        "COLUMNS",
                        "COLUMNS ($1)".to_string(),
                        CompletionKind::Snippet,
                        FIT_SCORE,
                        String::new(),
                    );
                    self.keyword("WHERE");
                }
                return true;
            }
            return false;
        }
        if cursor >= site.body.start && cursor <= site.body.end {
            for kw in CYPHER_CLAUSES {
                self.keyword(kw);
            }
            return true;
        }
        false
    }

    /// The caret is in the pattern text starting at `base`. Returns false
    /// when the position is not one graph completion answers (the caller
    /// then tries the reference context).
    fn in_pattern(
        &mut self,
        base: usize,
        pattern: &GraphPattern,
        graph: Option<&PropertyGraph>,
        graphs: &[PropertyGraph],
    ) -> bool {
        let rel = self.cursor - base;
        let ptext = &self.text[base..self.cursor];
        let prefix_rel = rel - self.prefix.len();
        let before = ptext[..prefix_rel].trim_end();
        let opener = innermost_opener(ptext);

        // `x.prop` inside an element or pattern WHERE.
        if before.ends_with('.') && before.len() == prefix_rel {
            let var = word_before(before, before.len() - 1);
            return self.properties_of_variable(var, graph, graphs);
        }
        match opener {
            Some((b'{', brace_at)) => {
                // Cypher property map `{name: …, ▏` (keys only), or a
                // quantifier.
                let inside = ptext[brace_at + 1..prefix_rel].trim_end();
                let key_slot = inside.is_empty() || inside.ends_with(',');
                let element = innermost_opener(&ptext[..brace_at]);
                if key_slot && let Some((open, at)) = element {
                    let labels = self.element_labels_at(pattern, at, open == b'[');
                    let kind = if open == b'[' {
                        VariableKind::Edge
                    } else {
                        VariableKind::Vertex
                    };
                    self.property_items(&labels, kind, graph, graphs, ": ");
                }
                true
            }
            Some((open @ (b'(' | b'['), at)) => {
                let edge = open == b'[';
                let inner = &ptext[at + 1..prefix_rel];
                let label_slot = ends_with_word(before, "is")
                    || (before.ends_with(':') && !before.ends_with("::"))
                    || ((before.ends_with('|') || before.ends_with('&') || before.ends_with('!'))
                        && has_label_intro(inner));
                if label_slot {
                    // `(a IS ▏`: a group's `(` is never a label position,
                    // but the parser tells us the element kind anyway.
                    if edge {
                        self.edge_labels(pattern, base + at, graph, graphs);
                    } else {
                        self.vertex_label_items(pattern, base + at, graph, graphs);
                    }
                    return true;
                }
                let trimmed = inner.trim();
                // `(a ▏` after a variable: IS / WHERE (SQL/PGQ), `:` is
                // punctuation in Cypher so nothing to offer there.
                if !trimmed.is_empty()
                    && trimmed.bytes().all(is_word_byte)
                    && inner.ends_with(|c: char| c.is_whitespace())
                {
                    if self.site.syntax == PatternSyntax::SqlPgq {
                        self.keyword("IS");
                    }
                    self.keyword("WHERE");
                    return true;
                }
                // Inside an element WHERE: variables of the pattern.
                if contains_word(inner, "where") {
                    self.variables(graph, graphs);
                    return true;
                }
                // Variable name being declared, or a label expression in
                // progress: nothing sensible to offer, but stay out of SQL.
                true
            }
            _ => {
                // Between elements: after `)` the pattern continues with an
                // edge or ends; after a top-level WHERE we are in an
                // expression.
                if contains_word(before, "where") {
                    self.variables(graph, graphs);
                    return true;
                }
                // At the very start of a pattern (after MATCH) offer path
                // search prefixes in SQL/PGQ.
                if before.trim().is_empty() && self.site.syntax == PatternSyntax::SqlPgq {
                    for kw in ["ANY SHORTEST", "ALL SHORTEST", "ANY", "SHORTEST"] {
                        self.keyword(kw);
                    }
                    return true;
                }
                if before.ends_with(')') && self.site.kind == SiteKind::GraphTable {
                    self.keyword("WHERE");
                    self.push(
                        "COLUMNS",
                        "COLUMNS ($1)".to_string(),
                        CompletionKind::Snippet,
                        FIT_SCORE,
                        String::new(),
                    );
                    return true;
                }
                !self.prefix.is_empty() || before.ends_with(')')
            }
        }
    }

    /// Base offset of the pattern the caret is in.
    fn pattern_base(&self) -> usize {
        self.site
            .patterns
            .iter()
            .filter(|p| p.base <= self.cursor)
            .map(|p| p.base)
            .max()
            .unwrap_or(0)
    }

    /// Labels of the element whose opener is at pattern-relative `at`.
    fn element_labels_at(&self, pattern: &GraphPattern, at: usize, edge: bool) -> Vec<String> {
        let mut out = Vec::new();
        for p in &pattern.paths {
            walk(&p.elements, &mut |e| match e {
                PathElement::Vertex(v) if !edge && v.span.start == at => {
                    out = vertex_labels(v, pattern);
                }
                PathElement::Edge(ed) if edge && ed.span.touches(at) => {
                    if let Some(expr) = ed.filler.label_expr() {
                        out = expr
                            .positive_names()
                            .into_iter()
                            .map(str::to_string)
                            .collect();
                    } else if let Some(var) = &ed.filler.variable {
                        out = pattern
                            .variables()
                            .into_iter()
                            .find(|d| name_eq(&d.name, &var.name))
                            .map(|d| d.labels)
                            .unwrap_or_default();
                    }
                }
                _ => {}
            });
        }
        out
    }

    fn vertex_label_items(
        &mut self,
        pattern: &GraphPattern,
        abs_open: usize,
        graph: Option<&PropertyGraph>,
        graphs: &[PropertyGraph],
    ) {
        let base = self.pattern_base();
        let at = abs_open.saturating_sub(base);
        // Labels this vertex can carry given an adjacent edge's label and
        // the vertex on its other side.
        let mut fitting: Vec<String> = Vec::new();
        let mut constrained = false;
        if let Some(g) = graph {
            for hop in pattern.hops() {
                let (src, dst) = hop.oriented();
                let (me_src, other) = match (src, dst) {
                    (Some(s), o) if s.span.start == at => (true, o),
                    (o, Some(d)) if d.span.start == at => (false, o),
                    _ => continue,
                };
                let edge_names: Vec<String> = hop
                    .edge
                    .filler
                    .label_expr()
                    .map(|e| e.positive_names().into_iter().map(str::to_string).collect())
                    .unwrap_or_default();
                let other_labels = other.map(|v| vertex_labels(v, pattern)).unwrap_or_default();
                if edge_names.is_empty() && other_labels.is_empty() {
                    continue;
                }
                constrained = true;
                for v in g.vertex_labels() {
                    let mine = vec![v.to_string()];
                    let (s, d) = if me_src {
                        (&mine, &other_labels)
                    } else {
                        (&other_labels, &mine)
                    };
                    let allowed = allowed_edge_labels(g, s, d, hop.edge.direction);
                    let ok = if edge_names.is_empty() {
                        !allowed.is_empty()
                    } else {
                        edge_names
                            .iter()
                            .any(|n| allowed.iter().any(|a| name_eq(a, n)))
                    };
                    if ok && !fitting.iter().any(|f| name_eq(f, v)) {
                        fitting.push(v.to_string());
                    }
                }
            }
        }
        let candidates: Vec<&PropertyGraph> = match graph {
            Some(g) => vec![g],
            None => graphs.iter().collect(),
        };
        let mut any = false;
        for g in candidates {
            for label in g.vertex_labels() {
                any = true;
                let fits = !constrained || fitting.iter().any(|f| name_eq(f, label));
                let props = g
                    .properties_of_label(label)
                    .iter()
                    .map(|p| p.name.as_str())
                    .take(4)
                    .collect::<Vec<_>>()
                    .join(", ");
                let detail = if props.is_empty() {
                    "vertex label".to_string()
                } else {
                    format!("vertex label · {props}")
                };
                let insert = self.quote(label);
                self.push(
                    label,
                    insert,
                    CompletionKind::Type,
                    if fits { FIT_SCORE } else { OTHER_SCORE },
                    detail,
                );
            }
        }
        if !any {
            self.labels_used_in_text(false);
        }
    }

    fn edge_labels(
        &mut self,
        pattern: &GraphPattern,
        abs_open: usize,
        graph: Option<&PropertyGraph>,
        graphs: &[PropertyGraph],
    ) {
        let base = self.pattern_base();
        let at = abs_open.saturating_sub(base);
        let hop = pattern
            .hops()
            .into_iter()
            .find(|h| h.edge.span.contains(at));
        let (src, dst, direction) = match &hop {
            Some(h) => {
                let (s, d) = h.oriented();
                let lab = |v: Option<&VertexPattern>| {
                    v.map(|v| vertex_labels(v, pattern)).unwrap_or_default()
                };
                (lab(s), lab(d), h.edge.direction)
            }
            None => (Vec::new(), Vec::new(), EdgeDirection::Any),
        };
        let candidates: Vec<&PropertyGraph> = match graph {
            Some(g) => vec![g],
            None => graphs.iter().collect(),
        };
        let mut any = false;
        for g in candidates {
            let allowed = allowed_edge_labels(g, &src, &dst, direction);
            // Nothing fits (the lint will say so): offer everything rather
            // than an empty list.
            let filter = !allowed.is_empty();
            for label in g.edge_labels() {
                any = true;
                let fits = allowed.iter().any(|a| name_eq(a, label));
                if filter && !fits {
                    continue;
                }
                let ends = endpoint_summary(g, label);
                let detail = if ends.is_empty() {
                    "edge label".to_string()
                } else {
                    format!("edge label · {ends}")
                };
                let insert = self.quote(label);
                self.push(
                    label,
                    insert,
                    CompletionKind::Type,
                    if fits { FIT_SCORE } else { OTHER_SCORE },
                    detail,
                );
            }
        }
        if !any {
            self.labels_used_in_text(true);
        }
    }

    /// No graph model at all: offer the labels the site's own patterns
    /// already use, so a repeated label is one keystroke away.
    fn labels_used_in_text(&mut self, edge: bool) {
        // (name, spelling in the text): a label the user already wrote is
        // offered exactly as written, quotes and all.
        let mut names: Vec<(String, String)> = Vec::new();
        for p in &self.site.patterns {
            for path in &p.parse.pattern.paths {
                walk(&path.elements, &mut |e| {
                    let filler = match (e, edge) {
                        (PathElement::Vertex(v), false) => &v.filler,
                        (PathElement::Edge(ed), true) => &ed.filler,
                        _ => return,
                    };
                    if let Some(expr) = filler.label_expr() {
                        for n in expr.names() {
                            let span = n.span.shifted(p.base);
                            if !span.touches(self.cursor)
                                && !names.iter().any(|(x, _)| name_eq(x, &n.name))
                            {
                                let written = self
                                    .text
                                    .get(span.start..span.end)
                                    .filter(|w| !w.trim().is_empty())
                                    .map_or_else(|| self.quote(&n.name), |w| w.trim().to_string());
                                names.push((n.name.clone(), written));
                            }
                        }
                    }
                });
            }
        }
        for (n, written) in names {
            self.push(
                &n,
                written,
                CompletionKind::Type,
                OTHER_SCORE,
                String::new(),
            );
        }
    }

    /// Pattern variables declared anywhere in the site.
    fn declared(&self) -> Vec<(String, VariableKind, Vec<String>)> {
        let mut out: Vec<(String, VariableKind, Vec<String>)> = Vec::new();
        for p in &self.site.patterns {
            for d in p.parse.pattern.variables() {
                if d.span.shifted(p.base).touches(self.cursor) {
                    continue;
                }
                match out.iter_mut().find(|o| name_eq(&o.0, &d.name)) {
                    Some(o) => {
                        for l in d.labels {
                            if !o.2.iter().any(|x| name_eq(x, &l)) {
                                o.2.push(l);
                            }
                        }
                    }
                    None => out.push((d.name, d.kind, d.labels)),
                }
            }
        }
        out
    }

    fn variables(&mut self, _graph: Option<&PropertyGraph>, _graphs: &[PropertyGraph]) {
        for (name, kind, labels) in self.declared() {
            let what = match kind {
                VariableKind::Vertex => "vertex",
                VariableKind::Edge => "edge",
                VariableKind::Path => "path",
            };
            let detail = if labels.is_empty() {
                format!("{what} variable")
            } else {
                format!("{what} variable · {}", labels.join("|"))
            };
            self.push(
                &name,
                name.clone(),
                CompletionKind::Column,
                FIT_SCORE,
                detail,
            );
        }
    }

    /// COLUMNS list, Cypher WHERE / RETURN / WITH: `a.▏` → properties,
    /// otherwise variables (+ Cypher clause words and functions).
    fn references(&mut self, graph: Option<&PropertyGraph>, graphs: &[PropertyGraph]) {
        let prefix_start = self.cursor - self.prefix.len();
        let before = &self.text[..prefix_start];
        if before.ends_with('.') {
            let var = word_before(before, before.len() - 1);
            if !self.properties_of_variable(var, graph, graphs) {
                // Not a pattern variable: leave `x.` to SQL completion's
                // alias handling by offering nothing graph-specific.
            }
            return;
        }
        self.variables(graph, graphs);
        let dialect = match (self.site.kind, self.site.syntax) {
            (SiteKind::AgeCypher, _) => GraphDialect::PgAge,
            (SiteKind::FalkorQuery, _) => GraphDialect::FalkorDb,
            (_, PatternSyntax::Cypher) => GraphDialect::FalkorDb,
            (_, PatternSyntax::SqlServerMatch) => GraphDialect::SqlServer,
            (_, PatternSyntax::SqlPgq) => GraphDialect::PgPgq,
        };
        if self.site.syntax == PatternSyntax::Cypher {
            for kw in CYPHER_CLAUSES {
                self.keyword(kw);
            }
            for f in graph_functions(dialect) {
                if f == "cypher" {
                    continue;
                }
                self.push(
                    f,
                    format!("{f}($1)"),
                    CompletionKind::Function,
                    KEYWORD_SCORE - 5,
                    String::new(),
                );
            }
        } else {
            self.keyword("AS");
        }
    }

    fn properties_of_variable(
        &mut self,
        var: &str,
        graph: Option<&PropertyGraph>,
        graphs: &[PropertyGraph],
    ) -> bool {
        if var.is_empty() {
            return false;
        }
        let Some((_, kind, labels)) = self
            .declared_all()
            .into_iter()
            .find(|(n, _, _)| name_eq(n, var))
        else {
            return false;
        };
        if kind == VariableKind::Path {
            return true;
        }
        let labels = if labels.is_empty() && kind == VariableKind::Vertex {
            graph
                .map(|g| self.infer_vertex_labels(var, g))
                .unwrap_or_default()
        } else {
            labels
        };
        self.property_items(&labels, kind, graph, graphs, "");
        true
    }

    /// Labels an unlabelled vertex variable must carry because a labelled
    /// edge touches it: `(a:Person)-[:Knows]->(b)` makes `b` a Person.
    /// Empty when nothing narrows it (or an unconstrained edge touches it).
    fn infer_vertex_labels(&self, var: &str, g: &PropertyGraph) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for p in &self.site.patterns {
            for hop in p.parse.pattern.hops() {
                let (src, dst) = hop.oriented();
                let is_var = |v: Option<&VertexPattern>| {
                    v.and_then(|v| v.filler.variable.as_ref())
                        .is_some_and(|i| name_eq(&i.name, var))
                };
                let (as_src, as_dst) = (is_var(src), is_var(dst));
                if !as_src && !as_dst {
                    continue;
                }
                let Some(expr) = hop.edge.filler.label_expr() else {
                    continue;
                };
                let undirected = matches!(
                    hop.edge.direction,
                    EdgeDirection::Any | EdgeDirection::Undirected
                );
                for label in expr.positive_names() {
                    for e in g.edge_tables_with_label(label) {
                        if e.is_unconstrained() {
                            return Vec::new();
                        }
                        for c in &e.connections {
                            let mut ends = Vec::new();
                            if as_src || undirected {
                                ends.push(&c.source.vertex);
                            }
                            if as_dst || undirected {
                                ends.push(&c.destination.vertex);
                            }
                            for alias in ends {
                                for l in g.vertex(alias).map(|v| &v.labels[..]).unwrap_or(&[]) {
                                    if !out.iter().any(|o| name_eq(o, &l.name)) {
                                        out.push(l.name.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// Like [`Self::declared`] but including the declaration under the
    /// caret (property access never sits on a declaration).
    fn declared_all(&self) -> Vec<(String, VariableKind, Vec<String>)> {
        let mut out: Vec<(String, VariableKind, Vec<String>)> = Vec::new();
        for p in &self.site.patterns {
            for d in p.parse.pattern.variables() {
                match out.iter_mut().find(|o| name_eq(&o.0, &d.name)) {
                    Some(o) => o.2.extend(d.labels),
                    None => out.push((d.name, d.kind, d.labels)),
                }
            }
        }
        out
    }

    fn property_items(
        &mut self,
        labels: &[String],
        kind: VariableKind,
        graph: Option<&PropertyGraph>,
        graphs: &[PropertyGraph],
        suffix: &str,
    ) {
        let candidates: Vec<&PropertyGraph> = match graph {
            Some(g) => vec![g],
            None => graphs.iter().collect(),
        };
        for g in candidates {
            let label_set: Vec<String> = if labels.is_empty() {
                // Unlabelled variable: every label of its kind.
                match kind {
                    VariableKind::Edge => g.edge_labels(),
                    _ => g.vertex_labels(),
                }
                .into_iter()
                .map(str::to_string)
                .collect()
            } else {
                labels.to_vec()
            };
            for label in &label_set {
                for prop in g.properties_of_label(label) {
                    let detail = match &prop.data_type {
                        Some(t) => format!("property of {label} · {t}"),
                        None => format!("property of {label}"),
                    };
                    let insert = format!("{}{suffix}", self.quote(&prop.name));
                    let score = if labels.is_empty() {
                        OTHER_SCORE
                    } else {
                        FIT_SCORE
                    };
                    self.push(
                        &prop.name.clone(),
                        insert,
                        CompletionKind::Column,
                        score,
                        detail,
                    );
                }
            }
        }
    }

    // ---- SQL Server MATCH ---------------------------------------------

    fn sqlserver(&mut self, graph: Option<&PropertyGraph>) -> bool {
        let site = self.site;
        if !site.body.touches(self.cursor) {
            return false;
        }
        let prefix_start = self.cursor - self.prefix.len();
        let before = self.text[site.body.start..prefix_start].trim_end();
        // `p1.` inside MATCH is not valid T-SQL; leave dotted access to SQL.
        if before.ends_with('.') {
            return false;
        }
        let is_edge_slot = before.ends_with("-(")
            || (before.ends_with('(') && {
                let b = before[..before.len() - 1].trim_end();
                b.ends_with('-') || b.ends_with("<-")
            });
        let node_slot = !is_edge_slot
            && (before.is_empty()
                || before.ends_with("->")
                || before.ends_with(")-")
                || before.ends_with('(')
                || ends_with_word(before, "and")
                || ends_with_word(before, "shortest_path")
                || ends_with_word(before, "last_node"));
        if !is_edge_slot && !node_slot {
            return true;
        }
        // The node alias on the left of the edge being typed.
        let left_alias = if is_edge_slot {
            let b = before.trim_end_matches('(').trim_end();
            let left = b
                .strip_suffix("<-")
                .map(|s| (s, true))
                .or_else(|| b.strip_suffix('-').map(|s| (s, false)));
            left.map(|(s, rev)| (word_before(s.trim_end(), s.trim_end().len()), rev))
        } else {
            None
        };
        let aliases = site.aliases.clone();
        for (alias, table) in aliases {
            let (is_vertex, is_edge) = match graph {
                Some(g) => (g.vertex(&table).is_some(), g.edge(&table).is_some()),
                None => (true, true),
            };
            if (is_edge_slot && !is_edge) || (node_slot && !is_vertex) {
                continue;
            }
            let mut score = FIT_SCORE;
            if is_edge_slot
                && let (Some(g), Some((left, reversed))) = (graph, &left_alias)
                && let Some((_, left_table)) = site.aliases.iter().find(|(a, _)| name_eq(a, left))
            {
                let left_labels = vec![left_table.clone()];
                let allowed = if *reversed {
                    allowed_edge_labels(g, &[], &left_labels, EdgeDirection::Right)
                } else {
                    allowed_edge_labels(g, &left_labels, &[], EdgeDirection::Right)
                };
                if !allowed.iter().any(|l| name_eq(l, &table)) {
                    score = OTHER_SCORE;
                }
            }
            let kind = if is_edge_slot {
                "edge table"
            } else {
                "node table"
            };
            let insert = self.quote(&alias);
            self.push(
                &alias,
                insert,
                CompletionKind::Table,
                score,
                format!("{kind} · {table}"),
            );
        }
        true
    }

    // ---- CREATE / ALTER PROPERTY GRAPH --------------------------------

    fn ddl(&mut self) -> bool {
        let stmt = self.site.span;
        let prefix_start = self.cursor - self.prefix.len();
        let before = self.text[stmt.start..prefix_start].trim_end();
        let vertex_ref = ends_with_word(before, "references")
            || ((ends_with_word(before, "source") || ends_with_word(before, "destination"))
                && !before.to_ascii_lowercase().ends_with("key"));
        if !vertex_ref {
            return false;
        }
        let fold = match self.host {
            Host::Sql(dialect) => dialect.identifier_fold(),
            Host::Commands => sqlly_lang::sqlmodel::IdentifierFold::Exact,
        };
        let parsed = super::ddl::parse_graph_ddl_folded(stmt.slice(self.text), fold);
        for v in &parsed.graph.vertex_tables {
            let insert = self.quote(&v.alias);
            self.push(
                &v.alias,
                insert,
                CompletionKind::Table,
                FIT_SCORE,
                format!("vertex table · {}", v.table.display()),
            );
        }
        true
    }
}

const CYPHER_CLAUSES: &[&str] = &[
    "MATCH",
    "OPTIONAL MATCH",
    "WHERE",
    "WITH",
    "RETURN",
    "ORDER BY",
    "LIMIT",
    "SKIP",
    "UNWIND",
    "DISTINCT",
    "AS",
];

/// Which vertex labels each end of `label` joins, for the detail line
/// (`Person → Company`).
fn endpoint_summary(g: &PropertyGraph, label: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    for e in g.edge_tables_with_label(label) {
        for c in &e.connections {
            let name = |alias: &str| {
                g.vertex(alias)
                    .and_then(|v| v.labels.first())
                    .map_or(alias.to_string(), |l| l.name.clone())
            };
            let s = format!(
                "{} → {}",
                name(&c.source.vertex),
                name(&c.destination.vertex)
            );
            if !parts.contains(&s) {
                parts.push(s);
            }
        }
    }
    if parts.len() > 2 {
        parts.truncate(2);
        parts.push("…".into());
    }
    parts.join(", ")
}

fn word_start(text: &str, cursor: usize) -> usize {
    let b = text.as_bytes();
    let mut i = cursor;
    while i > 0 && is_word_byte(b[i - 1]) {
        i -= 1;
    }
    // Do not split a UTF-8 sequence.
    while !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn word_before(text: &str, end: usize) -> &str {
    let end = end.min(text.len());
    let b = text.as_bytes();
    let mut i = end;
    while i > 0 && is_word_byte(b[i - 1]) {
        i -= 1;
    }
    let w = &text[i..end];
    w.trim_matches(['"', '`', '[', ']'])
}

fn ends_with_word(text: &str, word: &str) -> bool {
    let t = text.as_bytes();
    let w = word.len();
    t.len() >= w
        && t[t.len() - w..].eq_ignore_ascii_case(word.as_bytes())
        && (t.len() == w || !is_word_byte(t[t.len() - w - 1]))
}

fn contains_word(text: &str, word: &str) -> bool {
    let t = text.as_bytes();
    let w = word.len();
    (0..t.len().saturating_sub(w - 1)).any(|i| {
        t[i..i + w].eq_ignore_ascii_case(word.as_bytes())
            && (i == 0 || !is_word_byte(t[i - 1]))
            && t.get(i + w).is_none_or(|c| !is_word_byte(*c))
    })
}

/// True when the element text so far has opened a label expression
/// (`IS` or `:`) that a `|` / `&` / `!` continues.
fn has_label_intro(inner: &str) -> bool {
    (contains_word(inner, "is") || inner.contains(':')) && !contains_word(inner, "where")
}

fn trailing_ws(text: &str, from: usize) -> usize {
    text[from.min(text.len())..]
        .bytes()
        .take_while(|b| b.is_ascii_whitespace())
        .count()
}

/// The innermost unclosed `(`, `[` or `{` in `text`, with its offset;
/// strings and comments skipped.
fn innermost_opener(text: &str) -> Option<(u8, usize)> {
    let b = text.as_bytes();
    let mut stack: Vec<(u8, usize)> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' && q != b'`' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-')
                && b.get(i + 2) != Some(&b'>')
                && !matches!(b.get(i + 2), Some(b'(' | b'[')) =>
            {
                // `--` comment in SQL/PGQ; Cypher's `--` edge is followed by
                // `(` / `>` and stays code.
                if b.get(i + 2).is_none_or(|c| c.is_ascii_whitespace()) {
                    while i < b.len() && b[i] != b'\n' {
                        i += 1;
                    }
                }
            }
            c @ (b'(' | b'[' | b'{') => stack.push((c, i)),
            b')' | b']' | b'}' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }
    stack.pop()
}

/// Is the caret inside a string literal or comment of `text[from..cursor]`?
fn in_literal_or_comment(text: &str, from: usize, cursor: usize) -> bool {
    let b = &text.as_bytes()[from..cursor];
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' => {
                let mut j = i + 1;
                loop {
                    if j >= b.len() {
                        return true;
                    }
                    if b[j] == b'\'' {
                        if b.get(j + 1) == Some(&b'\'') {
                            j += 2;
                            continue;
                        }
                        break;
                    }
                    if b[j] == b'\\' {
                        j += 1;
                    }
                    j += 1;
                }
                i = j + 1;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => match text[from + i + 2..cursor].find("*/") {
                Some(k) => i += k + 4,
                None => return true,
            },
            b'/' if b.get(i + 1) == Some(&b'/') => match b[i..].iter().position(|c| *c == b'\n') {
                Some(k) => i += k + 1,
                None => return true,
            },
            _ => i += 1,
        }
    }
    false
}

/// The engine whose identifier rules stand for a dialect family when
/// deciding whether a graph name must be quoted.
fn engine_for(dialect: Dialect) -> DatabaseType {
    match dialect {
        Dialect::Postgres => DatabaseType::Postgres,
        Dialect::Oracle => DatabaseType::Oracle,
        Dialect::SqlServer => DatabaseType::SqlServer,
        Dialect::MySql => DatabaseType::MySql,
        Dialect::Sqlite => DatabaseType::Sqlite,
    }
}

/// Convenience for callers that only know the editor's dialect family.
pub fn host_for(dialect: Option<Dialect>) -> Host {
    match dialect {
        Some(d) => Host::Sql(d),
        None => Host::Commands,
    }
}

#[cfg(test)]
mod tests;

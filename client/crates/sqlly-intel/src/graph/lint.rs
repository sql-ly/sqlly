//! Pattern linting.
//!
//! Feature 4: impossible edges (no edge table connects the adjacent labels),
//! unknown labels, unbounded quantifiers, quantifiers the connected engine
//! cannot run, and unused variables (declared in the pattern but never
//! referenced in WHERE / COLUMNS / RETURN). Owner: see
//! `docs/graph/ownership.md`.
//!
//! Findings are [`GraphDiagnostic`]s with absolute spans and `graph.lint.*`
//! i18n keys. Label checks need the graph's [`PropertyGraph`] (from the
//! server, or from a `CREATE PROPERTY GRAPH` in the same script); without
//! one only the model-free checks run.

use sqlly_lang::graph::pattern::{
    EdgeDirection, ElementFiller, GraphPattern, PathElement, PathMode, PathSearch, Span,
    VertexPattern, walk,
};
use sqlly_lang::graph::{PatternSyntax, PropertyGraph, name_eq};

use super::diagnostics::{GraphDiagnostic, GraphSeverity};
use super::sites::{GraphSite, Host, SiteKind, find_graph_sites, is_word_byte};

/// Engine facts the lint can use. All optional: `None` means unknown, and
/// unknown never produces a finding.
#[derive(Debug, Clone, Copy, Default)]
pub struct LintOptions {
    /// `Some(false)` when the connected engine cannot run path quantifiers
    /// (PostgreSQL 19 beta rejects `-[…]->{1,3}`).
    pub quantifiers_supported: Option<bool>,
}

/// Every i18n key the lint can produce.
pub const LINT_KEYS: &[&str] = &[
    "graph.lint.unknown_vertex_label",
    "graph.lint.unknown_edge_label",
    "graph.lint.impossible_edge",
    "graph.lint.no_edge_between",
    "graph.lint.unbounded_quantifier",
    "graph.lint.unbounded_quantifier_bounded_by_search",
    "graph.lint.quantifier_unsupported",
    "graph.lint.unused_variable",
];

/// Lint every graph site in `text`.
pub fn lint(
    text: &str,
    host: Host,
    graphs: &[PropertyGraph],
    options: LintOptions,
) -> Vec<GraphDiagnostic> {
    let sites = find_graph_sites(text, host);
    lint_sites(text, &sites, graphs, options)
}

/// [`lint`] over sites the caller already found.
pub fn lint_sites(
    text: &str,
    sites: &[GraphSite],
    graphs: &[PropertyGraph],
    options: LintOptions,
) -> Vec<GraphDiagnostic> {
    let mut out = Vec::new();
    for site in sites {
        if site.kind == SiteKind::Ddl {
            continue;
        }
        let graph = resolve_graph(site, graphs);
        for p in &site.patterns {
            let pattern = &p.parse.pattern;
            let base = p.base;
            if let Some(g) = graph {
                label_lints(pattern, g, base, &mut out);
            }
            quantifier_lints(pattern, base, options, &mut out);
        }
        if site.kind != SiteKind::SqlServerMatch {
            unused_variable_lints(text, site, &mut out);
        }
    }
    out.sort_by_key(|d| (d.span.start, d.span.end));
    out
}

/// The graph a site queries: by name when it names one, else the only
/// graph, else (SQL Server, one implicit graph per database) the first.
pub fn resolve_graph<'g>(
    site: &GraphSite,
    graphs: &'g [PropertyGraph],
) -> Option<&'g PropertyGraph> {
    if let Some(name) = &site.graph_name {
        return graphs.iter().find(|g| name_eq(&g.name, name));
    }
    match site.kind {
        SiteKind::SqlServerMatch => graphs.first(),
        _ if graphs.len() == 1 => graphs.first(),
        _ => None,
    }
}

/// Positive label names of a vertex: its own label expression, else the
/// labels its variable carries elsewhere in the pattern.
pub(crate) fn vertex_labels<'a>(v: &'a VertexPattern, pattern: &'a GraphPattern) -> Vec<String> {
    if let Some(expr) = v.filler.label_expr() {
        let names = expr.positive_names();
        if !names.is_empty() {
            return names.into_iter().map(str::to_string).collect();
        }
    }
    if let Some(var) = &v.filler.variable {
        return pattern
            .variables()
            .into_iter()
            .find(|d| name_eq(&d.name, &var.name))
            .map(|d| d.labels)
            .unwrap_or_default();
    }
    Vec::new()
}

/// Edge labels the model allows between any of `src` and any of `dst`
/// (empty side = any), in the given direction; `Any` / `Undirected` take
/// both orientations.
pub(crate) fn allowed_edge_labels<'g>(
    g: &'g PropertyGraph,
    src: &[String],
    dst: &[String],
    direction: EdgeDirection,
) -> Vec<&'g str> {
    let side = |v: &[String]| -> Vec<Option<String>> {
        if v.is_empty() {
            vec![None]
        } else {
            v.iter().cloned().map(Some).collect()
        }
    };
    let (s, d) = (side(src), side(dst));
    let mut out: Vec<&str> = Vec::new();
    let mut add = |labels: Vec<&'g str>| {
        for l in labels {
            if !out.iter().any(|o| name_eq(o, l)) {
                out.push(l);
            }
        }
    };
    for a in &s {
        for b in &d {
            add(g.edge_labels_between(a.as_deref(), b.as_deref()));
            if matches!(direction, EdgeDirection::Any | EdgeDirection::Undirected) {
                add(g.edge_labels_between(b.as_deref(), a.as_deref()));
            }
        }
    }
    out
}

fn label_lints(
    pattern: &GraphPattern,
    g: &PropertyGraph,
    base: usize,
    out: &mut Vec<GraphDiagnostic>,
) {
    let vertex_labels_known = g.vertex_labels();
    let edge_labels_known = g.edge_labels();
    let mut unknown = |filler: &ElementFiller, known: &[&str], key: &str| -> bool {
        let mut any_unknown = false;
        if let Some(expr) = filler.label_expr() {
            for ident in expr.names() {
                if ident.name.is_empty() || known.iter().any(|k| name_eq(k, &ident.name)) {
                    continue;
                }
                any_unknown = true;
                out.push(
                    GraphDiagnostic::new(GraphSeverity::Warning, ident.span.shifted(base), key)
                        .arg("label", ident.name.clone())
                        .arg("graph", g.name.clone()),
                );
            }
        }
        any_unknown
    };
    let mut bad_vertices: Vec<Span> = Vec::new();
    for v in pattern.vertices() {
        if unknown(
            &v.filler,
            &vertex_labels_known,
            "graph.lint.unknown_vertex_label",
        ) {
            bad_vertices.push(v.span);
        }
    }
    let mut bad_edges: Vec<Span> = Vec::new();
    for e in pattern.edges() {
        if unknown(
            &e.filler,
            &edge_labels_known,
            "graph.lint.unknown_edge_label",
        ) {
            bad_edges.push(e.span);
        }
    }
    for hop in pattern.hops() {
        if bad_edges.contains(&hop.edge.span) {
            continue;
        }
        // Zero repetitions allowed: the endpoints may be the same vertex.
        if hop.edge.quantifier.is_some_and(|q| q.min == 0) {
            continue;
        }
        let (src, dst) = hop.oriented();
        if [src, dst]
            .iter()
            .flatten()
            .any(|v| bad_vertices.contains(&v.span))
        {
            continue;
        }
        let src_labels = src.map(|v| vertex_labels(v, pattern)).unwrap_or_default();
        let dst_labels = dst.map(|v| vertex_labels(v, pattern)).unwrap_or_default();
        // Negated / wildcard labels say nothing definite.
        let definite = |v: Option<&VertexPattern>| {
            v.and_then(|v| v.filler.label_expr())
                .is_none_or(|e| !e.positive_names().is_empty())
        };
        if !definite(src) || !definite(dst) {
            continue;
        }
        if src_labels.is_empty() && dst_labels.is_empty() {
            continue;
        }
        let allowed = allowed_edge_labels(g, &src_labels, &dst_labels, hop.edge.direction);
        let edge_names = hop
            .edge
            .filler
            .label_expr()
            .map(|e| e.positive_names())
            .unwrap_or_default();
        let describe = |l: &[String]| {
            if l.is_empty() {
                "*".to_string()
            } else {
                l.join("|")
            }
        };
        if edge_names.is_empty() {
            if allowed.is_empty() && hop.edge.filler.label_expr().is_none() {
                out.push(
                    GraphDiagnostic::new(
                        GraphSeverity::Warning,
                        hop.edge.span.shifted(base),
                        "graph.lint.no_edge_between",
                    )
                    .arg("source", describe(&src_labels))
                    .arg("destination", describe(&dst_labels)),
                );
            }
            continue;
        }
        // `A|B`: impossible only when every alternative is.
        let possible = edge_names
            .iter()
            .any(|n| allowed.iter().any(|a| name_eq(a, n)));
        if !possible {
            let span = hop
                .edge
                .filler
                .label
                .as_ref()
                .map_or(hop.edge.span, |l| l.span);
            out.push(
                GraphDiagnostic::new(
                    GraphSeverity::Warning,
                    span.shifted(base),
                    "graph.lint.impossible_edge",
                )
                .arg("label", edge_names.join("|"))
                .arg("source", describe(&src_labels))
                .arg("destination", describe(&dst_labels)),
            );
        }
    }
}

fn quantifier_lints(
    pattern: &GraphPattern,
    base: usize,
    options: LintOptions,
    out: &mut Vec<GraphDiagnostic>,
) {
    for path in &pattern.paths {
        // A selector (`ANY SHORTEST`, `shortestPath`) or a restrictive mode
        // (`TRAIL`, `ACYCLIC`, `SIMPLE`) keeps an unbounded quantifier
        // finite.
        let bounded = path.search.is_some_and(|s| s != PathSearch::All)
            || path.mode.is_some_and(|m| {
                matches!(m, PathMode::Trail | PathMode::Acyclic | PathMode::Simple)
            });
        let mut quants = Vec::new();
        walk(&path.elements, &mut |e| match e {
            PathElement::Edge(ed) => quants.extend(ed.quantifier),
            PathElement::Group(g) => quants.extend(g.quantifier),
            PathElement::Vertex(_) => {}
        });
        for q in quants {
            let span = q.span.shifted(base);
            if q.is_unbounded() {
                let (sev, key) = if bounded {
                    (
                        GraphSeverity::Info,
                        "graph.lint.unbounded_quantifier_bounded_by_search",
                    )
                } else {
                    (GraphSeverity::Warning, "graph.lint.unbounded_quantifier")
                };
                out.push(GraphDiagnostic::new(sev, span, key).arg("min", q.min.to_string()));
            }
            if options.quantifiers_supported == Some(false) {
                out.push(GraphDiagnostic::new(
                    GraphSeverity::Info,
                    span,
                    "graph.lint.quantifier_unsupported",
                ));
            }
        }
    }
}

/// A variable declared once in the site's patterns and never mentioned in
/// its reference text (COLUMNS, WHERE, RETURN…) or in any element / pattern
/// WHERE or property value.
fn unused_variable_lints(text: &str, site: &GraphSite, out: &mut Vec<GraphDiagnostic>) {
    // (name, first span, declarations)
    let mut decls: Vec<(String, Span, usize)> = Vec::new();
    let mut ref_texts: Vec<&str> = Vec::new();
    let mut add_decl = |name: &str, span: Span| {
        if let Some(d) = decls.iter_mut().find(|d| name_eq(&d.0, name)) {
            d.2 += 1;
        } else {
            decls.push((name.to_string(), span, 1));
        }
    };
    let mut snippet_texts: Vec<String> = Vec::new();
    for p in &site.patterns {
        let pat = &p.parse.pattern;
        if let Some(w) = &pat.where_clause {
            snippet_texts.push(w.text.clone());
        }
        for path in &pat.paths {
            if let Some(v) = &path.variable {
                add_decl(&v.name, v.span.shifted(p.base));
            }
            walk(&path.elements, &mut |e| {
                let filler = match e {
                    PathElement::Vertex(v) => &v.filler,
                    PathElement::Edge(ed) => &ed.filler,
                    PathElement::Group(g) => {
                        if let Some(w) = &g.where_clause {
                            snippet_texts.push(w.text.clone());
                        }
                        return;
                    }
                };
                if let Some(var) = &filler.variable {
                    add_decl(&var.name, var.span.shifted(p.base));
                }
                if let Some(w) = &filler.where_clause {
                    snippet_texts.push(w.text.clone());
                }
                for prop in &filler.properties {
                    snippet_texts.push(prop.value.text.clone());
                }
            });
        }
    }
    if decls.is_empty() {
        return;
    }
    for r in &site.references {
        ref_texts.push(r.slice(text));
    }
    // `RETURN *` / `COLUMNS (*)` uses everything.
    if ref_texts.iter().any(|t| star_projection(t)) {
        return;
    }
    let mut used: Vec<String> = Vec::new();
    for t in ref_texts
        .iter()
        .copied()
        .chain(snippet_texts.iter().map(String::as_str))
    {
        for_each_identifier(t, |w| {
            if !used.iter().any(|u| name_eq(u, w)) {
                used.push(w.to_string());
            }
        });
    }
    for (name, span, count) in decls {
        if count > 1 || used.iter().any(|u| name_eq(u, &name)) {
            continue;
        }
        out.push(
            GraphDiagnostic::new(GraphSeverity::Info, span, "graph.lint.unused_variable")
                .arg("name", name),
        );
    }
}

fn star_projection(t: &str) -> bool {
    t.bytes().enumerate().any(|(i, c)| {
        if c != b'*' {
            return false;
        }
        let before = t[..i].trim_end();
        let lower = before.to_ascii_lowercase();
        before.is_empty()
            || before.ends_with(',')
            || ["return", "with", "distinct"].iter().any(|k| {
                lower.ends_with(k)
                    && lower[..lower.len() - k.len()]
                        .bytes()
                        .last()
                        .is_none_or(|b| !is_word_byte(b))
            })
    })
}

/// Call `f` for each identifier in `t` that is not a property name after
/// `.` and not inside a string literal.
fn for_each_identifier(t: &str, mut f: impl FnMut(&str)) {
    let b = t.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'\'' || c == b'"' {
            let q = c;
            i += 1;
            while i < b.len() && b[i] != q {
                if b[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        if c == b'`' {
            let s = i + 1;
            i = s;
            while i < b.len() && b[i] != b'`' {
                i += 1;
            }
            if i > s && (s < 2 || b[s - 2] != b'.') {
                f(&t[s..i]);
            }
            i += 1;
            continue;
        }
        if is_word_byte(c) && !c.is_ascii_digit() {
            let s = i;
            while i < b.len() && is_word_byte(b[i]) {
                i += 1;
            }
            let after_dot = s > 0 && b[s - 1] == b'.';
            if !after_dot {
                f(&t[s..i]);
            }
            continue;
        }
        i += 1;
    }
}

/// The pattern syntax label used in messages (not translated: syntax
/// names).
pub fn syntax_name(syntax: PatternSyntax) -> &'static str {
    match syntax {
        PatternSyntax::SqlPgq => "SQL/PGQ",
        PatternSyntax::SqlServerMatch => "SQL Server MATCH",
        PatternSyntax::Cypher => "Cypher",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::model::sample_social_graph;
    use sqlly_lang::sqlmodel::Dialect;

    const PG: Host = Host::Sql(Dialect::Postgres);

    fn keys(text: &str, graphs: &[PropertyGraph]) -> Vec<(String, String)> {
        lint(text, PG, graphs, LintOptions::default())
            .into_iter()
            .map(|d| (d.key, d.span.slice(text).to_string()))
            .collect()
    }

    fn gt(pattern: &str, columns: &str) -> String {
        format!("SELECT * FROM GRAPH_TABLE (social MATCH {pattern} COLUMNS ({columns})) g")
    }

    #[test]
    fn clean_pattern_has_no_findings() {
        let g = vec![sample_social_graph()];
        let sql = gt(
            "(a IS Person)-[k IS Knows]->(b IS Person)-[w IS WorksAt]->(c IS Company)",
            "a.name, b.name, c.name, k.since, w.role",
        );
        assert!(keys(&sql, &g).is_empty(), "{:?}", keys(&sql, &g));
    }

    #[test]
    fn impossible_and_unknown_labels() {
        let g = vec![sample_social_graph()];
        let sql = gt(
            "(a IS Person)-[e IS Tagged]->(b IS Company)",
            "a.id, e.id, b.id",
        );
        assert_eq!(
            keys(&sql, &g),
            vec![("graph.lint.impossible_edge".into(), "IS Tagged".into())]
        );
        let sql = gt("(a IS Tag)-[e]->(b IS Person)", "a.id, e.id, b.id");
        assert_eq!(
            keys(&sql, &g),
            vec![("graph.lint.no_edge_between".into(), "-[e]->".into())]
        );
        // Reversed arrow makes it legal: Person -Knows-> ... read leftwards.
        let sql = gt(
            "(c IS Company)<-[e IS WorksAt]-(p IS Person)",
            "c.id, e.id, p.id",
        );
        assert!(keys(&sql, &g).is_empty(), "{:?}", keys(&sql, &g));
        // Undirected takes both orientations.
        let sql = gt(
            "(c IS Company)-[e IS WorksAt]-(p IS Person)",
            "c.id, e.id, p.id",
        );
        assert!(keys(&sql, &g).is_empty());
        let sql = gt("(a IS Persn)-[e IS Knowz]->(b)", "a.id, e.id, b.id");
        assert_eq!(
            keys(&sql, &g),
            vec![
                ("graph.lint.unknown_vertex_label".into(), "Persn".into()),
                ("graph.lint.unknown_edge_label".into(), "Knowz".into())
            ]
        );
        // A variable's label carries to its other occurrences.
        let sql = gt("(a IS Tag), (a)-[e IS Knows]->(b)", "a.id, e.id, b.id");
        assert_eq!(keys(&sql, &g)[0].0, "graph.lint.impossible_edge");
        // No graph → no label findings.
        assert!(keys(&gt("(a IS Persn)", "a.id"), &[]).is_empty());
    }

    #[test]
    fn quantifiers() {
        let sql = gt("(a IS Person)-[e IS Knows]->+(b IS Person)", "a.id, b.id");
        let k = keys(&sql, &[]);
        assert!(
            k.contains(&("graph.lint.unbounded_quantifier".into(), "+".into())),
            "{k:?}"
        );
        let sql = gt(
            "ANY SHORTEST (a IS Person)-[e IS Knows]->*(b IS Person)",
            "a.id, b.id",
        );
        let k = keys(&sql, &[]);
        assert!(
            k.iter()
                .any(|(k, _)| k == "graph.lint.unbounded_quantifier_bounded_by_search")
        );
        let sql = gt("(a)-[e]->{1,3}(b)", "a.id, e.id, b.id");
        let d = lint(
            &sql,
            PG,
            &[],
            LintOptions {
                quantifiers_supported: Some(false),
            },
        );
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].key, "graph.lint.quantifier_unsupported");
        assert_eq!(d[0].span.slice(&sql), "{1,3}");
        assert_eq!(d[0].severity, GraphSeverity::Info);
        let cy = "MATCH (a:Person)-[:KNOWS*]->(b) RETURN a, b";
        assert!(
            keys(cy, &[])
                .iter()
                .any(|(k, s)| k == "graph.lint.unbounded_quantifier" && s == "*")
        );
    }

    #[test]
    fn unused_variables() {
        let sql = gt("(a IS Person)-[e IS Knows]->(b IS Person)", "a.name");
        let k = keys(&sql, &[]);
        assert_eq!(
            k,
            vec![
                ("graph.lint.unused_variable".into(), "e".into()),
                ("graph.lint.unused_variable".into(), "b".into())
            ]
        );
        // Used in the pattern WHERE, in an element WHERE, or twice declared.
        let sql = gt(
            "(a IS Person WHERE a.age > 3)-[e IS Knows]->(b IS Person), (b)-[f]->(c) WHERE e.since > 2000",
            "a.name, f.since, c.id",
        );
        assert!(keys(&sql, &[]).is_empty(), "{:?}", keys(&sql, &[]));
        // Cypher: RETURN, WHERE and later MATCH clauses all count.
        let cy = "MATCH (me:Person)-[:FOLLOWS]->(f)-[:FOLLOWS]->(fof) WHERE NOT (me)-[:FOLLOWS]->(fof) RETURN fof.name";
        assert_eq!(
            keys(cy, &[]),
            vec![("graph.lint.unused_variable".into(), "f".into())]
        );
        assert!(keys("MATCH (a)-[r]->(b) RETURN *", &[]).is_empty());
        assert_eq!(keys("MATCH (a)-[r]->(b) RETURN count(*)", &[]).len(), 3);
        // A property name equal to a variable is not a use.
        let sql = gt(
            "(a IS Person)-[e IS Knows]->(b IS Person)",
            "a.name, a.b, e.id",
        );
        assert_eq!(
            keys(&sql, &[]),
            vec![("graph.lint.unused_variable".into(), "b".into())]
        );
        // String literals do not count.
        let cy = "MATCH (a)-[r]->(b) RETURN a, 'b r'";
        assert_eq!(keys(cy, &[]).len(), 2);
    }

    #[test]
    fn sql_server_and_falkor() {
        let mut g = sample_social_graph();
        g.name = "graph".into();
        for v in &mut g.vertex_tables {
            v.labels[0].name = v.alias.clone();
        }
        for e in &mut g.edge_tables {
            e.labels[0].name = e.alias.clone();
        }
        let ms = "SELECT 1 FROM person p, tagged t, company c WHERE MATCH(p-(t)->c)";
        let d = lint(
            ms,
            Host::Sql(Dialect::SqlServer),
            &[g],
            LintOptions::default(),
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].key, "graph.lint.impossible_edge");
        let falkor = "GRAPH.QUERY social \"MATCH (a:Person)-[:WorksAt]->(b:Tag) RETURN a, b\"";
        let d = lint(
            falkor,
            Host::Commands,
            &[sample_social_graph()],
            LintOptions::default(),
        );
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].key, "graph.lint.impossible_edge");
    }
}

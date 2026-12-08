//! Graph grammar diagnostics.
//!
//! Feature 1: parse errors for `CREATE / ALTER / DROP PROPERTY GRAPH`,
//! `GRAPH_TABLE`, SQL Server `MATCH`, AGE `cypher()` bodies, bare Cypher
//! statements and FalkorDB `GRAPH.QUERY` lines, from the pattern parser's
//! [`PatternError`]s and the DDL parser's [`DdlError`]s. Owner: see
//! `docs/graph/ownership.md`.
//!
//! Messages are i18n keys, never English: `graph.pattern.error.<key>` for
//! pattern errors ([`PatternErrorKind::key`]), `graph.grammar.ddl.<key>` for
//! DDL errors ([`DdlErrorKind::key`]) and `graph.grammar.<key>` for the few
//! call-level checks here. The lint (feature 4, [`super::lint`]) produces the
//! same [`GraphDiagnostic`] shape with `graph.lint.<key>` keys.

use serde::Serialize;
use sqlly_lang::graph::pattern::{PatternErrorKind, Span};

use super::ddl::{DdlErrorKind, parse_graph_ddl};
use super::sites::{GraphSite, Host, SiteKind, find_graph_sites};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum GraphSeverity {
    Info,
    Warning,
    Error,
}

/// One grammar error or lint finding, with an absolute span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GraphDiagnostic {
    pub severity: GraphSeverity,
    pub span: Span,
    /// Full i18n key of the message.
    pub key: String,
    /// Named message arguments (`{token}`, `{label}`, …).
    pub args: Vec<(&'static str, String)>,
}

impl GraphDiagnostic {
    pub fn new(severity: GraphSeverity, span: Span, key: impl Into<String>) -> Self {
        Self {
            severity,
            span,
            key: key.into(),
            args: Vec::new(),
        }
    }

    #[must_use]
    pub fn arg(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.args.push((name, value.into()));
        self
    }

    /// The value of argument `name`, if set.
    pub fn arg_value(&self, name: &str) -> Option<&str> {
        self.args
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Every i18n key this module can produce, for translation-coverage tests
/// and the app's message table.
pub const GRAMMAR_KEYS: &[&str] = &[
    "graph.pattern.error.expected",
    "graph.pattern.error.unexpected_token",
    "graph.pattern.error.unclosed_vertex",
    "graph.pattern.error.unclosed_edge",
    "graph.pattern.error.unclosed_group",
    "graph.pattern.error.bad_arrow",
    "graph.pattern.error.empty_pattern",
    "graph.pattern.error.bad_quantifier",
    "graph.pattern.error.nesting_too_deep",
    "graph.pattern.error.unterminated_string",
    "graph.pattern.error.unterminated_comment",
    "graph.pattern.error.unknown_alias",
    "graph.grammar.ddl.expected",
    "graph.grammar.ddl.unexpected_token",
    "graph.grammar.ddl.missing_graph_name",
    "graph.grammar.ddl.missing_vertex_tables",
    "graph.grammar.ddl.empty_element_list",
    "graph.grammar.ddl.unclosed_paren",
    "graph.grammar.ddl.property_needs_name",
    "graph.grammar.ddl.unknown_vertex_table",
    "graph.grammar.ddl.duplicate_element_alias",
    "graph.grammar.ddl.key_arity",
    "graph.grammar.ddl.misplaced_endpoint",
    "graph.grammar.missing_match",
    "graph.grammar.missing_graph_name",
    "graph.grammar.missing_columns",
];

/// Grammar diagnostics for all of `text`. `caret`, when given, drops errors
/// at or after the caret inside the statement being typed, so half-typed
/// patterns (`(a IS `) do not flash red on every keystroke.
pub fn grammar_diagnostics(text: &str, host: Host, caret: Option<usize>) -> Vec<GraphDiagnostic> {
    let sites = find_graph_sites(text, host);
    grammar_diagnostics_for_sites(text, &sites, caret)
}

/// [`grammar_diagnostics`] over sites the caller already found.
pub fn grammar_diagnostics_for_sites(
    text: &str,
    sites: &[GraphSite],
    caret: Option<usize>,
) -> Vec<GraphDiagnostic> {
    let mut out = Vec::new();
    for site in sites {
        // Measure from the last typed character: `(a IS ▏` has a space
        // between the error's end and the caret.
        let typing = caret
            .filter(|c| site.statement.touches(*c))
            .map(|c| text.floor_char_boundary(c))
            .map(|c| text[..c].trim_end().len());
        let keep = |span: Span| typing.is_none_or(|c| span.end < c);
        match site.kind {
            SiteKind::Ddl => {
                let parsed = parse_graph_ddl(site.span.slice(text));
                for e in parsed.errors {
                    let span = e.span.shifted(site.span.start);
                    if !keep(span) {
                        continue;
                    }
                    let severity = match e.kind {
                        DdlErrorKind::KeyArity => GraphSeverity::Warning,
                        _ => GraphSeverity::Error,
                    };
                    let mut d = GraphDiagnostic::new(
                        severity,
                        nonempty(span, text),
                        format!("graph.grammar.ddl.{}", e.kind.key()),
                    );
                    if let DdlErrorKind::Expected(tok) = e.kind {
                        d = d.arg("token", tok);
                    }
                    if let Some(n) = e.name {
                        d = d.arg("name", n);
                    }
                    out.push(d);
                }
            }
            _ => {
                if site.kind == SiteKind::GraphTable {
                    if site.graph_name.is_none() && keep(site.body) {
                        out.push(GraphDiagnostic::new(
                            GraphSeverity::Error,
                            nonempty(Span::new(site.span.start, site.body.start), text),
                            "graph.grammar.missing_graph_name",
                        ));
                    } else if site.match_span.is_none() && keep(site.body) {
                        let at = site.graph_name_span.map_or(site.body.start, |s| s.end);
                        out.push(GraphDiagnostic::new(
                            GraphSeverity::Error,
                            nonempty(Span::new(at, at), text),
                            "graph.grammar.missing_match",
                        ));
                    } else if site.columns.is_none() && site.match_span.is_some() && keep(site.span)
                    {
                        // PostgreSQL and Oracle require COLUMNS; DuckPGQ
                        // allows it to be left out, so this is a warning.
                        let end = site.body.end;
                        out.push(GraphDiagnostic::new(
                            GraphSeverity::Warning,
                            nonempty(Span::new(end, end), text),
                            "graph.grammar.missing_columns",
                        ));
                    }
                }
                for p in &site.patterns {
                    for e in &p.parse.errors {
                        let span = e.span.shifted(p.base);
                        if !keep(span) {
                            continue;
                        }
                        let severity = match e.kind {
                            // The FROM-list reader is heuristic; never block
                            // on it.
                            PatternErrorKind::UnknownAlias => GraphSeverity::Warning,
                            _ => GraphSeverity::Error,
                        };
                        let mut d = GraphDiagnostic::new(
                            severity,
                            nonempty(span, text),
                            format!("graph.pattern.error.{}", e.kind.key()),
                        );
                        if let PatternErrorKind::Expected(tok) = e.kind {
                            d = d.arg("token", tok);
                        }
                        if e.kind == PatternErrorKind::UnknownAlias {
                            d = d.arg("name", span.slice(text));
                        }
                        out.push(d);
                    }
                }
            }
        }
    }
    out.sort_by_key(|d| (d.span.start, d.span.end));
    out.dedup_by(|a, b| a.span == b.span && a.key == b.key);
    out
}

/// Widen an empty span to the next character so the editor has something
/// to underline.
pub(crate) fn nonempty(span: Span, text: &str) -> Span {
    if !span.is_empty() {
        return span;
    }
    let start = span.start.min(text.len());
    let end = text[start..]
        .chars()
        .next()
        .map_or(start, |c| start + c.len_utf8());
    if end > start {
        Span::new(start, end)
    } else {
        // At the very end: underline the previous character instead.
        let prev = text[..start]
            .chars()
            .next_back()
            .map_or(start, |c| start - c.len_utf8());
        Span::new(prev, start)
    }
}

/// True when `offset` lies inside any graph site of `sites`. The app uses it
/// to drop relational-parser errors on graph text (Cypher pasted into a SQL
/// editor is not a wall of red).
pub fn inside_graph_site(sites: &[GraphSite], offset: usize) -> bool {
    sites.iter().any(|s| s.span.touches(offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::sqlmodel::Dialect;

    const PG: Host = Host::Sql(Dialect::Postgres);

    #[test]
    fn valid_graph_text_has_no_errors() {
        let sql = "CREATE PROPERTY GRAPH social VERTEX TABLES (person KEY (id) LABEL Person) EDGE TABLES (knows SOURCE KEY (a) REFERENCES person (id) DESTINATION KEY (b) REFERENCES person (id) LABEL Knows);
SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[e IS Knows]->{1,3}(b IS Person) WHERE a.id <> b.id COLUMNS (a.name AS a_name, b.name AS b_name)) AS g;
SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:KNOWS*1..2]->(b) RETURN b $$) AS (b agtype);
MATCH (me:Person {name: 'Ana'})-[:FOLLOWS]->(f)-[:FOLLOWS]->(fof) WHERE NOT (me)-[:FOLLOWS]->(fof) RETURN fof.name, count(*) AS n ORDER BY n DESC LIMIT 5;";
        let d = grammar_diagnostics(sql, PG, None);
        assert!(d.is_empty(), "{d:#?}");
        let ms = "SELECT p2.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))";
        assert!(grammar_diagnostics(ms, Host::Sql(Dialect::SqlServer), None).is_empty());
        let falkor = "GRAPH.QUERY social \"MATCH (a:Person)-[:KNOWS]->(b) RETURN b.name\"";
        assert!(grammar_diagnostics(falkor, Host::Commands, None).is_empty());
    }

    #[test]
    fn pattern_errors_map_to_keys_and_absolute_spans() {
        let sql = "SELECT * FROM GRAPH_TABLE (g MATCH (a IS Person-[e]->(b) COLUMNS (a.id)) x";
        let d = grammar_diagnostics(sql, PG, None);
        assert!(!d.is_empty());
        assert!(d.iter().all(|d| d.key.starts_with("graph.pattern.error.")));
        assert!(
            d.iter()
                .all(|d| d.span.end <= sql.len() && !d.span.is_empty())
        );
        let sql = "SELECT * FROM GRAPH_TABLE (g COLUMNS (a.id)) x";
        let d = grammar_diagnostics(sql, PG, None);
        assert_eq!(d[0].key, "graph.grammar.missing_match");
        let sql = "SELECT * FROM GRAPH_TABLE (g MATCH (a)) x";
        let d = grammar_diagnostics(sql, PG, None);
        assert_eq!(d[0].key, "graph.grammar.missing_columns");
        assert_eq!(d[0].severity, GraphSeverity::Warning);
    }

    #[test]
    fn ddl_errors_map_to_keys() {
        let sql =
            "CREATE PROPERTY GRAPH g VERTEX TABLES (a) EDGE TABLES (e SOURCE a DESTINATION nope);";
        let d = grammar_diagnostics(sql, PG, None);
        assert_eq!(d.len(), 1, "{d:#?}");
        assert_eq!(d[0].key, "graph.grammar.ddl.unknown_vertex_table");
        assert_eq!(d[0].span.slice(sql), "nope");
        assert_eq!(d[0].arg_value("name"), Some("nope"));
    }

    #[test]
    fn caret_suppresses_errors_while_typing() {
        let sql = "SELECT * FROM GRAPH_TABLE (g MATCH (a IS ";
        assert!(!grammar_diagnostics(sql, PG, None).is_empty());
        assert!(grammar_diagnostics(sql, PG, Some(sql.len())).is_empty());
        // Another statement's errors still show.
        let two = format!("{sql});\nSELECT 1");
        assert!(!grammar_diagnostics(&two, PG, Some(two.len())).is_empty());
    }

    #[test]
    fn every_key_is_listed() {
        for k in [
            PatternErrorKind::Expected(")"),
            PatternErrorKind::UnexpectedToken,
            PatternErrorKind::UnclosedVertex,
            PatternErrorKind::UnclosedEdge,
            PatternErrorKind::UnclosedGroup,
            PatternErrorKind::BadArrow,
            PatternErrorKind::EmptyPattern,
            PatternErrorKind::BadQuantifier,
            PatternErrorKind::NestingTooDeep,
            PatternErrorKind::UnterminatedString,
            PatternErrorKind::UnterminatedComment,
            PatternErrorKind::UnknownAlias,
        ] {
            let key = format!("graph.pattern.error.{}", k.key());
            assert!(GRAMMAR_KEYS.contains(&key.as_str()), "{key}");
        }
        for k in [
            DdlErrorKind::Expected("x"),
            DdlErrorKind::UnexpectedToken,
            DdlErrorKind::MissingGraphName,
            DdlErrorKind::MissingVertexTables,
            DdlErrorKind::EmptyElementList,
            DdlErrorKind::UnclosedParen,
            DdlErrorKind::PropertyNeedsName,
            DdlErrorKind::UnknownVertexTable,
            DdlErrorKind::DuplicateElementAlias,
            DdlErrorKind::KeyArity,
            DdlErrorKind::MisplacedEndpoint,
        ] {
            let key = format!("graph.grammar.ddl.{}", k.key());
            assert!(GRAMMAR_KEYS.contains(&key.as_str()), "{key}");
        }
    }

    #[test]
    fn caret_inside_a_multibyte_char_never_panics() {
        let sql = "SELECT * FROM GRAPH_TABLE (g MATCH (a IS 日本)-[e]->(b) COLUMNS (a.x))";
        for c in 0..=sql.len() + 1 {
            let _ = grammar_diagnostics(sql, PG, Some(c));
        }
    }
}

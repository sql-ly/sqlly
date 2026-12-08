//! Live SQL Server graph lint in the editor (features 1 and 4 on SQL
//! Server): `MATCH`, `SHORTEST_PATH`, `FOR PATH` and `AS NODE` / `AS EDGE`
//! mistakes underlined as you type. The analysis is
//! [`sqlly_intel::graph::engines::sqlserver::diagnostics`]; this maps its
//! findings to editor diagnostics with translated messages. Pure, so the
//! debounced lint task runs it off the main thread.
//!
//! Without the connection's graph only the checks that need no catalog run
//! (plus the node and edge tables the script itself creates); the catalog
//! checks (impossible edges, node/edge positions, unused graph tables) light
//! up once a graph is passed in.

use crate::editor::{DiagnosticSeverity, DiagnosticSource, ValidationDiagnostic};
use sqlly_intel::graph::engines::sqlserver::diagnostics::{
    Code, Severity, SqlServerGraphDiagnostic, diagnostics,
};
use sqlly_lang::graph::PropertyGraph;
use sqlly_lang::sqlmodel::Dialect;

/// Cheap gate: only scripts that mention graph syntax are analysed.
fn mentions_graph(content: &str) -> bool {
    let lower = content.to_ascii_lowercase();
    lower.contains("match")
        || lower.contains("as node")
        || lower.contains("as edge")
        || lower.contains("connection")
}

fn arg(d: &SqlServerGraphDiagnostic, i: usize) -> &str {
    d.args.get(i).map(String::as_str).unwrap_or("")
}

fn message(d: &SqlServerGraphDiagnostic) -> String {
    use crate::localization::{format, text};
    match d.code {
        Code::MatchSyntax(_) => text("graph.engines.sqlserver.diag.match_syntax"),
        Code::UnknownAlias => format(
            "graph.engines.sqlserver.diag.unknown_alias",
            &[("name", arg(d, 0))],
        ),
        Code::MatchCombinedWithOrNot => text("graph.engines.sqlserver.diag.match_or_not"),
        Code::MatchWithJoin => format(
            "graph.engines.sqlserver.diag.match_with_join",
            &[("name", arg(d, 0))],
        ),
        Code::NotANodeTable => format(
            "graph.engines.sqlserver.diag.not_a_node_table",
            &[("name", arg(d, 0)), ("table", arg(d, 1))],
        ),
        Code::NotAnEdgeTable => format(
            "graph.engines.sqlserver.diag.not_an_edge_table",
            &[("name", arg(d, 0)), ("table", arg(d, 1))],
        ),
        Code::EdgeReused => format(
            "graph.engines.sqlserver.diag.edge_reused",
            &[("name", arg(d, 0))],
        ),
        Code::MustBeForPath => format(
            "graph.engines.sqlserver.diag.must_be_for_path",
            &[("name", arg(d, 0))],
        ),
        Code::ForPathUnused => format(
            "graph.engines.sqlserver.diag.for_path_unused",
            &[("name", arg(d, 0))],
        ),
        Code::ForPathColumnWithoutAggregate => format(
            "graph.engines.sqlserver.diag.for_path_column_without_aggregate",
            &[("name", arg(d, 0)), ("column", arg(d, 1))],
        ),
        Code::ImpossibleEdge => format(
            "graph.engines.sqlserver.diag.impossible_edge",
            &[
                ("edge", arg(d, 0)),
                ("from", arg(d, 1)),
                ("to", arg(d, 2)),
                ("allowed", arg(d, 3)),
            ],
        ),
        Code::ReversedEdge => format(
            "graph.engines.sqlserver.diag.reversed_edge",
            &[("edge", arg(d, 0)), ("from", arg(d, 1)), ("to", arg(d, 2))],
        ),
        Code::UnboundedShortestPath => text("graph.engines.sqlserver.diag.unbounded_shortest_path"),
        Code::UnusedGraphTable => {
            if arg(d, 1) == "edge table" {
                format(
                    "graph.engines.sqlserver.diag.unused_edge_table",
                    &[("name", arg(d, 0))],
                )
            } else {
                format(
                    "graph.engines.sqlserver.diag.unused_node_table",
                    &[("name", arg(d, 0))],
                )
            }
        }
        Code::ExpectedNodeOrEdge => text("graph.engines.sqlserver.diag.expected_node_or_edge"),
        Code::ConnectionOnNonEdge => format(
            "graph.engines.sqlserver.diag.connection_on_non_edge",
            &[("table", arg(d, 0))],
        ),
        Code::ConnectionUnknownNode => format(
            "graph.engines.sqlserver.diag.connection_unknown_node",
            &[("table", arg(d, 0))],
        ),
        Code::ConnectionSyntax => text("graph.engines.sqlserver.diag.connection_syntax"),
        Code::EdgeWithoutConnection => format(
            "graph.engines.sqlserver.diag.edge_without_connection",
            &[("table", arg(d, 0))],
        ),
    }
}

/// Editor diagnostics for SQL Server graph syntax in `content`. Empty for
/// other dialects.
pub(crate) fn sqlserver_graph_lint(
    content: &str,
    dialect: Dialect,
    graph: Option<&PropertyGraph>,
) -> Vec<ValidationDiagnostic> {
    if dialect != Dialect::SqlServer || !mentions_graph(content) {
        return Vec::new();
    }
    diagnostics(content, graph)
        .into_iter()
        .map(|d| ValidationDiagnostic {
            severity: match d.severity {
                Severity::Error => DiagnosticSeverity::Error,
                Severity::Warning => DiagnosticSeverity::Warning,
                Severity::Hint => DiagnosticSeverity::Info,
            },
            source: DiagnosticSource::Lint,
            message: message(&d),
            line: content[..d.span.start.min(content.len())]
                .matches('\n')
                .count(),
            identifier: d.args.first().cloned(),
            start_byte: d.span.start,
            end_byte: d.span.end.max(d.span.start),
            explainer: d.server_error().map(|n| {
                crate::localization::format(
                    "graph.engines.sqlserver.diag.server_error",
                    &[("number", &n.to_string())],
                )
            }),
            fix: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlserver_only_and_mapped() {
        let sql = "SELECT 1 FROM Person p1, friendOf f, Person p2 WHERE NOT MATCH(p1-(f)->p2)";
        assert!(sqlserver_graph_lint(sql, Dialect::Postgres, None).is_empty());
        let d = sqlserver_graph_lint(sql, Dialect::SqlServer, None);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, DiagnosticSeverity::Error);
        assert_eq!(d[0].source, DiagnosticSource::Lint);
        assert_eq!(&sql[d[0].start_byte..d[0].end_byte], "NOT");
        assert!(d[0].explainer.as_deref().unwrap_or("").contains("13905"));
        assert!(!d[0].message.is_empty());
    }

    #[test]
    fn plain_sql_is_skipped_cheaply() {
        assert!(sqlserver_graph_lint("SELECT * FROM t", Dialect::SqlServer, None).is_empty());
    }

    #[test]
    fn every_code_has_a_message() {
        // One script that trips every graph-independent code.
        let sql = "CREATE TABLE A (id int) AS NODES; CREATE TABLE P (id int, CONSTRAINT c CONNECTION (X TO Y)); CREATE TABLE e AS EDGE; ALTER TABLE e ADD CONSTRAINT k CONNECTION (A B);\nSELECT p1.x, p2.y FROM Person p1 JOIN friendOf FOR PATH f ON 1=1, Person FOR PATH p2, Person q WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+)) OR MATCH(q-(f)->zz) AND MATCH(p1-(";
        for d in sqlserver_graph_lint(sql, Dialect::SqlServer, None) {
            assert!(!d.message.is_empty());
            assert!(
                !d.message.contains("graph.engines"),
                "untranslated: {}",
                d.message
            );
        }
    }
}

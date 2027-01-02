//! Editor wiring for the graph language features: pattern IntelliSense
//! (features 2, 3), grammar diagnostics and pattern lint (1, 4), graph
//! snippets (5) and graph-aware formatting (1). The logic is in
//! `sqlly_intel::graph::{intellisense, diagnostics, lint, snippets, format}`;
//! this file only adapts it to the editor's types and translates messages.
//! Owner: see `docs/graph/ownership.md` (slices A–C).
//!
//! The editor holds one [`GraphEditorContext`] per buffer. Whoever loads
//! property graphs for the connection (schema tree, engine probe) hands them
//! over with `SqlEditor::set_graph_context`; graphs the script itself
//! creates with `CREATE PROPERTY GRAPH` work without it.

use std::sync::Arc;

use sqlly_intel::graph::diagnostics::{
    GraphDiagnostic, GraphSeverity, grammar_diagnostics_for_sites,
};
use sqlly_intel::graph::intellisense::{GraphCompletionInput, complete_graph};
use sqlly_intel::graph::lint::{LintOptions, lint_sites};
use sqlly_intel::graph::sites::{Host, find_graph_sites};
use sqlly_intel::graph::snippets::{SnippetKind, SnippetTarget, graph_snippets, targets_for};
use sqlly_intel::intellisense::{
    CompletionItem, CompletionKind, CompletionSource, qualified_object_score,
};
use sqlly_lang::graph::PropertyGraph;
use sqlly_lang::sqlmodel::DatabaseType;

use crate::directive_completion::DirectiveCompletions;
use crate::editor::{DiagnosticSeverity, DiagnosticSource, ValidationDiagnostic};

/// What the editor knows about the connection's property graphs.
#[derive(Debug, Clone, Default)]
pub struct GraphEditorContext {
    /// Graphs loaded from the server.
    pub graphs: Vec<PropertyGraph>,
    /// Engine facts for the lint (quantifier support).
    pub lint: LintOptions,
}

pub fn host_for(database_type: DatabaseType) -> Host {
    if database_type.is_command_engine() || database_type.is_document_store() {
        Host::Commands
    } else {
        Host::Sql(database_type.family())
    }
}

/// Graph completions for the caret, or `None` when the caret is not in
/// graph text (the SQL engine answers instead).
pub fn completions(
    content: &str,
    cursor: usize,
    database_type: DatabaseType,
    context: &GraphEditorContext,
) -> Option<DirectiveCompletions> {
    let result = complete_graph(
        content,
        cursor,
        GraphCompletionInput {
            graphs: &context.graphs,
            host: host_for(database_type),
        },
    )?;
    Some(DirectiveCompletions {
        items: result.items,
        replace_start: result.replace_start,
    })
}

/// Grammar errors and lint findings for the whole buffer, as editor
/// diagnostics. `caret` hides errors in the statement being typed.
pub fn diagnostics(
    content: &str,
    database_type: DatabaseType,
    context: &GraphEditorContext,
    caret: Option<usize>,
) -> Vec<ValidationDiagnostic> {
    let host = host_for(database_type);
    let sites = find_graph_sites(content, host);
    if sites.is_empty() {
        return Vec::new();
    }
    let mut graphs = sqlly_intel::graph::ddl::scripted_graphs(content, host);
    for g in &context.graphs {
        if !graphs
            .iter()
            .any(|s| sqlly_lang::graph::name_eq(&s.name, &g.name))
        {
            graphs.push(g.clone());
        }
    }
    let mut found = grammar_diagnostics_for_sites(content, &sites, caret);
    found.extend(lint_sites(content, &sites, &graphs, context.lint));
    found
        .into_iter()
        .map(|d| ValidationDiagnostic {
            severity: match d.severity {
                GraphSeverity::Error => DiagnosticSeverity::Error,
                GraphSeverity::Warning => DiagnosticSeverity::Warning,
                GraphSeverity::Info => DiagnosticSeverity::Info,
            },
            source: DiagnosticSource::Lint,
            message: message(&d),
            line: content[..d.span.start.min(content.len())]
                .matches('\n')
                .count(),
            identifier: d
                .arg_value("label")
                .or(d.arg_value("name"))
                .map(str::to_string),
            start_byte: d.span.start,
            end_byte: d.span.end,
            explainer: None,
            fix: None,
        })
        .collect()
}

/// Drop relational-parser findings that sit on graph text: the SQL
/// validator does not know Cypher or path patterns, and graph text has its
/// own diagnostics above.
pub fn retain_outside_graph_sites(
    content: &str,
    database_type: DatabaseType,
    diagnostics: &mut Vec<ValidationDiagnostic>,
) {
    let host = host_for(database_type);
    let sites = find_graph_sites(content, host);
    if sites.is_empty() {
        return;
    }
    diagnostics.retain(|d| {
        d.source != DiagnosticSource::Validation
            || !sqlly_intel::graph::diagnostics::inside_graph_site(&sites, d.start_byte)
    });
}

/// The graph snippets matching the word being typed, for the editor's SQL
/// completion list. Only offered once the prefix reads like `gr…`, so they
/// never crowd ordinary completion.
pub fn snippet_items(
    prefix: &str,
    database_type: DatabaseType,
    context: &GraphEditorContext,
) -> Vec<CompletionItem> {
    if database_type.is_document_store() {
        return Vec::new();
    }
    let lower = prefix.to_ascii_lowercase();
    if lower.len() < 2 || !(lower.starts_with("graph") || "graph".starts_with(lower.as_str())) {
        return Vec::new();
    }
    let dialect = (!database_type.is_command_engine()).then(|| database_type.family());
    let graph = context.graphs.first();
    let mut out = Vec::new();
    for target in targets_for(dialect) {
        for s in graph_snippets(target, graph) {
            let Some(score) = qualified_object_score(prefix, &s.prefix) else {
                continue;
            };
            out.push(CompletionItem {
                label: s.prefix.clone(),
                insert_text: s.body,
                kind: CompletionKind::Snippet,
                source: CompletionSource::Snippet,
                score: 40 + score,
                detail: snippet_title(s.kind, target),
                replace_span: None,
            });
        }
    }
    out
}

fn snippet_title(kind: SnippetKind, target: SnippetTarget) -> String {
    let target = match target {
        SnippetTarget::SqlPgq => "SQL/PGQ".to_string(),
        SnippetTarget::AgeCypher => "Apache AGE".to_string(),
        SnippetTarget::Cypher => "Cypher".to_string(),
        SnippetTarget::FalkorDb => "FalkorDB".to_string(),
        SnippetTarget::SqlServer => "SQL Server MATCH".to_string(),
        SnippetTarget::RecursiveCte(_) => crate::localization::text("graph.snippets.target_cte"),
    };
    match kind {
        SnippetKind::OneHop => {
            crate::localization::format("graph.snippets.one_hop", &[("target", &target)])
        }
        SnippetKind::TwoHop => {
            crate::localization::format("graph.snippets.two_hop", &[("target", &target)])
        }
        SnippetKind::FriendsOfFriends => {
            crate::localization::format("graph.snippets.friends_of_friends", &[("target", &target)])
        }
        SnippetKind::Cycle => {
            crate::localization::format("graph.snippets.cycle", &[("target", &target)])
        }
        SnippetKind::PathXToY => {
            crate::localization::format("graph.snippets.path", &[("target", &target)])
        }
    }
}

/// Graph-aware formatting for the editor's Format SQL command and format on
/// paste, with the reason the text came back unchanged when it did (a lex
/// error, a formatter limit, a caught formatter bug) so the editor can say
/// why. Never panics.
pub fn format_sql_report(
    text: &str,
    prefs: &crate::preferences::SqlFormattingPreferences,
    editor_indent: Option<crate::sql_formatter::EditorIndent>,
    database_type: DatabaseType,
) -> crate::sql_formatter::FormatReport {
    sqlly_intel::graph::format::format_sql_with_graphs_report(
        text,
        prefs,
        editor_indent,
        Some(database_type.family()),
    )
}

/// The translated message of a graph diagnostic.
pub fn message(d: &GraphDiagnostic) -> String {
    let a = |name: &str| d.arg_value(name).unwrap_or("").to_string();
    match d.key.as_str() {
        "graph.pattern.error.expected" => {
            crate::localization::format("graph.pattern.error.expected", &[("token", &a("token"))])
        }
        "graph.pattern.error.unexpected_token" => {
            crate::localization::text("graph.pattern.error.unexpected_token")
        }
        "graph.pattern.error.unclosed_vertex" => {
            crate::localization::text("graph.pattern.error.unclosed_vertex")
        }
        "graph.pattern.error.unclosed_edge" => {
            crate::localization::text("graph.pattern.error.unclosed_edge")
        }
        "graph.pattern.error.unclosed_group" => {
            crate::localization::text("graph.pattern.error.unclosed_group")
        }
        "graph.pattern.error.bad_arrow" => {
            crate::localization::text("graph.pattern.error.bad_arrow")
        }
        "graph.pattern.error.empty_pattern" => {
            crate::localization::text("graph.pattern.error.empty_pattern")
        }
        "graph.pattern.error.bad_quantifier" => {
            crate::localization::text("graph.pattern.error.bad_quantifier")
        }
        "graph.pattern.error.nesting_too_deep" => {
            crate::localization::text("graph.pattern.error.nesting_too_deep")
        }
        "graph.pattern.error.unterminated_string" => {
            crate::localization::text("graph.pattern.error.unterminated_string")
        }
        "graph.pattern.error.unterminated_comment" => {
            crate::localization::text("graph.pattern.error.unterminated_comment")
        }
        "graph.pattern.error.unknown_alias" => crate::localization::format(
            "graph.pattern.error.unknown_alias",
            &[("name", &a("name"))],
        ),
        "graph.grammar.ddl.expected" => {
            crate::localization::format("graph.grammar.ddl.expected", &[("token", &a("token"))])
        }
        "graph.grammar.ddl.unexpected_token" => {
            crate::localization::text("graph.grammar.ddl.unexpected_token")
        }
        "graph.grammar.ddl.missing_graph_name" => {
            crate::localization::text("graph.grammar.ddl.missing_graph_name")
        }
        "graph.grammar.ddl.missing_vertex_tables" => {
            crate::localization::text("graph.grammar.ddl.missing_vertex_tables")
        }
        "graph.grammar.ddl.empty_element_list" => {
            crate::localization::text("graph.grammar.ddl.empty_element_list")
        }
        "graph.grammar.ddl.unclosed_paren" => {
            crate::localization::text("graph.grammar.ddl.unclosed_paren")
        }
        "graph.grammar.ddl.property_needs_name" => {
            crate::localization::text("graph.grammar.ddl.property_needs_name")
        }
        "graph.grammar.ddl.unknown_vertex_table" => crate::localization::format(
            "graph.grammar.ddl.unknown_vertex_table",
            &[("name", &a("name"))],
        ),
        "graph.grammar.ddl.duplicate_element_alias" => crate::localization::format(
            "graph.grammar.ddl.duplicate_element_alias",
            &[("name", &a("name"))],
        ),
        "graph.grammar.ddl.key_arity" => {
            crate::localization::format("graph.grammar.ddl.key_arity", &[("name", &a("name"))])
        }
        "graph.grammar.ddl.misplaced_endpoint" => {
            crate::localization::text("graph.grammar.ddl.misplaced_endpoint")
        }
        "graph.grammar.missing_match" => crate::localization::text("graph.grammar.missing_match"),
        "graph.grammar.missing_graph_name" => {
            crate::localization::text("graph.grammar.missing_graph_name")
        }
        "graph.grammar.missing_columns" => {
            crate::localization::text("graph.grammar.missing_columns")
        }
        "graph.lint.unknown_vertex_label" => crate::localization::format(
            "graph.lint.unknown_vertex_label",
            &[("label", &a("label")), ("graph", &a("graph"))],
        ),
        "graph.lint.unknown_edge_label" => crate::localization::format(
            "graph.lint.unknown_edge_label",
            &[("label", &a("label")), ("graph", &a("graph"))],
        ),
        "graph.lint.impossible_edge" => crate::localization::format(
            "graph.lint.impossible_edge",
            &[
                ("label", &a("label")),
                ("source", &a("source")),
                ("destination", &a("destination")),
            ],
        ),
        "graph.lint.no_edge_between" => crate::localization::format(
            "graph.lint.no_edge_between",
            &[("source", &a("source")), ("destination", &a("destination"))],
        ),
        "graph.lint.unbounded_quantifier" => {
            crate::localization::text("graph.lint.unbounded_quantifier")
        }
        "graph.lint.unbounded_quantifier_bounded_by_search" => {
            crate::localization::text("graph.lint.unbounded_quantifier_bounded_by_search")
        }
        "graph.lint.quantifier_unsupported" => {
            crate::localization::text("graph.lint.quantifier_unsupported")
        }
        "graph.lint.unused_variable" => {
            crate::localization::format("graph.lint.unused_variable", &[("name", &a("name"))])
        }
        // Every key the crates emit is listed above (see the test below);
        // an unknown one shows its key rather than nothing.
        other => other.to_string(),
    }
}

/// Convenience for the editor: an empty shared context.
pub fn empty_context() -> Arc<GraphEditorContext> {
    static EMPTY: std::sync::OnceLock<Arc<GraphEditorContext>> = std::sync::OnceLock::new();
    EMPTY
        .get_or_init(|| Arc::new(GraphEditorContext::default()))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::model::sample_social_graph;

    #[test]
    fn every_emitted_key_has_a_message_arm() {
        for key in sqlly_intel::graph::diagnostics::GRAMMAR_KEYS
            .iter()
            .chain(sqlly_intel::graph::lint::LINT_KEYS)
        {
            let d = GraphDiagnostic::new(GraphSeverity::Error, Default::default(), *key);
            assert_ne!(message(&d), *key, "no message arm for {key}");
        }
    }

    #[test]
    fn completions_and_diagnostics_reach_the_editor_types() {
        let ctx = GraphEditorContext {
            graphs: vec![sample_social_graph()],
            ..Default::default()
        };
        let sql = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS ";
        let c = completions(sql, sql.len(), DatabaseType::Postgres, &ctx).unwrap();
        assert_eq!(c.items.len(), 4);
        assert_eq!(c.replace_start, sql.len());
        let sql = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[e IS Tagged]->(b IS Company) COLUMNS (a.id, e.id, b.id)) g";
        let d = diagnostics(sql, DatabaseType::Postgres, &ctx, None);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].severity, DiagnosticSeverity::Warning);
        assert_eq!(d[0].source, DiagnosticSource::Lint);
        assert!(!d[0].message.starts_with("graph."), "{}", d[0].message);
        assert!(completions("SELECT 1", 8, DatabaseType::Postgres, &ctx).is_none());
    }

    /// The editor routes a caret inside a pattern to graph completion, with
    /// the graphs handed over through `set_graph_context`, and accepting an
    /// edge label writes it into the brackets.
    #[gpui::test]
    fn editor_offers_edge_labels_that_fit(cx: &mut gpui::TestAppContext) {
        use crate::editor::SqlEditor;
        let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        view.update(cx, |editor, cx| {
            editor.set_database_type(DatabaseType::Postgres, cx);
            editor.set_graph_context(
                Arc::new(GraphEditorContext {
                    graphs: vec![sample_social_graph()],
                    ..Default::default()
                }),
                cx,
            );
            let sql = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[e IS ";
            editor.set_text(sql, cx);
            editor.place_cursor(sql.len(), cx);
            editor.request_completions_for_test(cx);
            assert_eq!(
                editor.completion_labels_for_test(),
                vec!["Knows", "Likes", "WorksAt"]
            );
            editor.accept_completion_for_test(cx);
            // PostgreSQL would fold a bare `Knows` to `knows`: quoted.
            assert!(
                editor.content().ends_with("-[e IS \"Knows\""),
                "{}",
                editor.content()
            );
        });
    }

    /// Typing the opening quote yourself still gets the labels, and
    /// accepting one closes the quote instead of doubling it.
    #[gpui::test]
    fn editor_completes_inside_an_opened_quote(cx: &mut gpui::TestAppContext) {
        use crate::editor::SqlEditor;
        let (view, cx) = cx.add_window_view(|_window, cx| SqlEditor::new(cx));
        view.update(cx, |editor, cx| {
            editor.set_database_type(DatabaseType::Postgres, cx);
            editor.set_graph_context(
                Arc::new(GraphEditorContext {
                    graphs: vec![sample_social_graph()],
                    ..Default::default()
                }),
                cx,
            );
            let head = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS \"Pe";
            editor.set_text(format!("{head}\")"), cx);
            editor.place_cursor(head.len(), cx);
            editor.request_completions_for_test(cx);
            assert_eq!(editor.completion_labels_for_test(), vec!["Person"]);
            editor.accept_completion_for_test(cx);
            assert_eq!(
                editor.content().as_ref(),
                "SELECT * FROM GRAPH_TABLE (social MATCH (a IS \"Person\")"
            );
        });
    }

    #[test]
    fn snippets_need_a_graph_prefix() {
        let ctx = GraphEditorContext::default();
        assert!(snippet_items("se", DatabaseType::Postgres, &ctx).is_empty());
        let items = snippet_items("graph-p", DatabaseType::Postgres, &ctx);
        assert!(items.iter().any(|i| i.label == "graph-path"), "{items:?}");
        assert!(items.iter().all(|i| i.kind == CompletionKind::Snippet));
        let ms = snippet_items("gr", DatabaseType::SqlServer, &ctx);
        assert!(ms.iter().any(|i| i.label == "graph-one-hop"));
    }
}

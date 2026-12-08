//! Convert graph query editor actions.
//!
//! Features: 15 (Cypher → SQL/PGQ / SQL Server MATCH), 16 (recursive CTE ⇄
//! graph pattern, and running a pattern through the recursive-CTE fallback).
//! Owner: see `docs/graph/ownership.md`.
//!
//! The translators in `sqlly_intel::graph::translate` do the work; this
//! module picks the text to convert (the selection, else the statement under
//! the caret), the target that fits the connection, and the property graphs
//! in reach, and returns what the caller should do with the result. It is
//! pure so the command palette, the editor context menu and the tests share
//! it; the app applies the [`ConvertEdit`] and shows the message.
//!
//! Graphs in reach: every `CREATE PROPERTY GRAPH` in the editor buffer, plus
//! any the caller passes (the connection's catalog, once a slice loads it).

use std::ops::Range;

use sqlly_intel::graph::translate::cte::{
    CteRewriteError, FallbackOptions, looks_like_graph_table, looks_like_recursive_cte,
    lower_graph_tables, rewrite_recursive_cte,
};
use sqlly_intel::graph::translate::cypher::{
    CypherError, CypherTarget, attention_count, convert_cypher, looks_like_cypher,
};
use sqlly_intel::graph::translate::parse_create_property_graphs;
use sqlly_lang::graph::{GraphDialect, PropertyGraph};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

pub(crate) const CONVERT_CYPHER: &str = "graph.convertCypher";
pub(crate) const CONVERT_CYPHER_NEW_TAB: &str = "graph.convertCypherNewTab";
pub(crate) const REWRITE_CTE_AS_PATTERN: &str = "graph.rewriteCteAsPattern";
pub(crate) const REWRITE_PATTERN_AS_CTE: &str = "graph.rewritePatternAsCte";
pub(crate) const RUN_PATTERN_AS_CTE: &str = "graph.runPatternAsCte";

/// Every command id this module handles (palette dispatch).
pub(crate) fn is_command(id: &str) -> bool {
    matches!(
        id,
        CONVERT_CYPHER
            | CONVERT_CYPHER_NEW_TAB
            | REWRITE_CTE_AS_PATTERN
            | REWRITE_PATTERN_AS_CTE
            | RUN_PATTERN_AS_CTE
    )
}

/// What the app should do with a conversion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConvertEdit {
    /// Replace the whole editor document (one undo step).
    ReplaceDocument(String),
    /// Open the SQL in a new query tab.
    NewTab(String),
    /// Open the SQL in a new query tab and run it there.
    RunInNewTab(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutcomeLevel {
    Success,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConvertOutcome {
    pub(crate) edit: Option<ConvertEdit>,
    pub(crate) message: String,
    pub(crate) level: OutcomeLevel,
}

/// The editor state a conversion reads.
#[derive(Debug, Clone)]
pub(crate) struct EditorText<'a> {
    pub(crate) text: &'a str,
    pub(crate) cursor: usize,
    pub(crate) selection: Option<Range<usize>>,
    pub(crate) database: DatabaseType,
}

impl EditorText<'_> {
    /// The selection (when not empty) or the statement under the caret,
    /// trimmed of surrounding whitespace.
    fn region(&self) -> Range<usize> {
        let len = self.text.len();
        let raw = match &self.selection {
            Some(r) if r.start < r.end && r.end <= len => r.clone(),
            _ => {
                let (s, e) = crate::mutation_review::statement_span_at_for(
                    self.text,
                    self.cursor.min(len),
                    self.database.family(),
                );
                s.min(len)..e.min(len)
            }
        };
        let slice = &self.text[raw.clone()];
        let lead = slice.len() - slice.trim_start().len();
        let trail = slice.len() - slice.trim_end().len();
        let start = raw.start + lead;
        let end = (raw.end - trail).max(start);
        start..end
    }

    fn dialect(&self) -> Dialect {
        self.database.family()
    }
}

/// The Cypher conversion target that fits a connection.
pub(crate) fn cypher_target(db: DatabaseType) -> CypherTarget {
    match db {
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => CypherTarget::SqlServerMatch,
        DatabaseType::Oracle => CypherTarget::Pgq(GraphDialect::OraclePgq),
        DatabaseType::DuckDb => CypherTarget::Pgq(GraphDialect::DuckPgq),
        _ => CypherTarget::Pgq(GraphDialect::PgPgq),
    }
}

/// Product names of the targets (not translated).
fn target_name(t: CypherTarget) -> &'static str {
    match t {
        CypherTarget::SqlServerMatch => "SQL Server MATCH",
        CypherTarget::Pgq(_) => "SQL/PGQ",
    }
}

/// Graphs in reach: DDL in the buffer first, then the caller's.
fn graphs_in_reach(text: &str, extra: &[PropertyGraph]) -> Vec<PropertyGraph> {
    let mut graphs = if text.to_ascii_lowercase().contains("property graph") {
        parse_create_property_graphs(text, Dialect::Postgres)
    } else {
        Vec::new()
    };
    for g in extra {
        if !graphs
            .iter()
            .any(|x| x.qualified_name() == g.qualified_name())
        {
            graphs.push(g.clone());
        }
    }
    graphs
}

fn splice(text: &str, region: &Range<usize>, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(&text[..region.start]);
    out.push_str(replacement);
    out.push_str(&text[region.end..]);
    out
}

fn cypher_error_message(e: &CypherError) -> String {
    use crate::localization::{format, text};
    match e {
        CypherError::NotCypher => text("graph.convert.error.not_cypher"),
        CypherError::NoMatch => text("graph.convert.error.no_match"),
        CypherError::NoReturn => text("graph.convert.error.no_return"),
        CypherError::Pattern(_) | CypherError::MissingTable(_) => format(
            "graph.convert.error.cypher_detail",
            &[("detail", e.to_string())],
        ),
    }
}

fn cte_error_message(e: &CteRewriteError) -> String {
    use crate::localization::{format, text};
    match e {
        CteRewriteError::NoGraphTable => text("graph.convert.error.no_graph_table"),
        CteRewriteError::NoRecursiveCte => text("graph.convert.error.no_recursive_cte"),
        CteRewriteError::NoGraph(name) => {
            format("graph.convert.error.no_graph", &[("name", name.as_str())])
        }
        CteRewriteError::Unsupported(detail) => format(
            "graph.convert.error.rewrite_detail",
            &[("detail", detail.as_str())],
        ),
    }
}

fn error(message: String) -> ConvertOutcome {
    ConvertOutcome {
        edit: None,
        message,
        level: OutcomeLevel::Error,
    }
}

/// Run one palette command against the editor.
pub(crate) fn run_command(
    id: &str,
    editor: EditorText<'_>,
    extra_graphs: &[PropertyGraph],
) -> ConvertOutcome {
    let region = editor.region();
    if region.is_empty() {
        return error(crate::localization::text("graph.convert.error.empty"));
    }
    let statement = &editor.text[region.clone()];
    let graphs = graphs_in_reach(editor.text, extra_graphs);
    match id {
        CONVERT_CYPHER | CONVERT_CYPHER_NEW_TAB => {
            let target = cypher_target(editor.database);
            match convert_cypher(statement, target, &graphs) {
                Ok(c) => {
                    let notes = attention_count(&c);
                    let message = if notes == 0 {
                        crate::localization::format(
                            "graph.convert.status.cypher_converted",
                            &[("target", target_name(target))],
                        )
                    } else {
                        crate::localization::format(
                            "graph.convert.status.cypher_converted_with_notes",
                            &[
                                ("target", target_name(target).to_string()),
                                ("count", notes.to_string()),
                            ],
                        )
                    };
                    let edit = if id == CONVERT_CYPHER {
                        ConvertEdit::ReplaceDocument(splice(editor.text, &region, &c.sql))
                    } else {
                        ConvertEdit::NewTab(c.sql)
                    };
                    ConvertOutcome {
                        edit: Some(edit),
                        message,
                        level: if notes == 0 {
                            OutcomeLevel::Success
                        } else {
                            OutcomeLevel::Warning
                        },
                    }
                }
                Err(e) => error(cypher_error_message(&e)),
            }
        }
        REWRITE_CTE_AS_PATTERN => {
            match rewrite_recursive_cte(statement, &graphs, editor.dialect()) {
                Ok(r) => ConvertOutcome {
                    edit: Some(ConvertEdit::ReplaceDocument(splice(
                        editor.text,
                        &region,
                        &r.sql,
                    ))),
                    message: crate::localization::format(
                        "graph.convert.status.cte_rewritten",
                        &[
                            ("graph", r.graph.clone()),
                            ("before", r.lines_before.to_string()),
                            ("after", r.lines_after.to_string()),
                        ],
                    ),
                    level: OutcomeLevel::Success,
                },
                Err(e) => error(cte_error_message(&e)),
            }
        }
        REWRITE_PATTERN_AS_CTE | RUN_PATTERN_AS_CTE => {
            match lower_graph_tables(
                statement,
                &graphs,
                editor.dialect(),
                FallbackOptions::default(),
            ) {
                Ok(l) => {
                    if id == RUN_PATTERN_AS_CTE {
                        ConvertOutcome {
                            edit: Some(ConvertEdit::RunInNewTab(l.sql)),
                            message: crate::localization::text(
                                "graph.convert.status.pattern_running",
                            ),
                            level: OutcomeLevel::Success,
                        }
                    } else {
                        ConvertOutcome {
                            edit: Some(ConvertEdit::ReplaceDocument(splice(
                                editor.text,
                                &region,
                                &l.sql,
                            ))),
                            message: crate::localization::format(
                                "graph.convert.status.pattern_lowered",
                                &[("graph", l.graphs.join(", "))],
                            ),
                            level: OutcomeLevel::Success,
                        }
                    }
                }
                Err(e) => error(cte_error_message(&e)),
            }
        }
        _ => ConvertOutcome {
            edit: None,
            message: String::new(),
            level: OutcomeLevel::Error,
        },
    }
}

/// Context-menu entries for the text under the caret: (label, what to do).
/// In-place entries carry the whole document after the conversion; Cypher
/// is also offered into a new tab, as the palette's "in New Tab" command
/// does. Only conversions that succeed are offered, so a menu item never
/// leads to an error.
pub(crate) fn context_actions(
    editor: EditorText<'_>,
    extra_graphs: &[PropertyGraph],
) -> Vec<(String, ConvertEdit)> {
    let region = editor.region();
    if region.is_empty() {
        return Vec::new();
    }
    let statement = &editor.text[region.clone()];
    let mut out = Vec::new();
    let cypher = looks_like_cypher(statement);
    let cte = !cypher && looks_like_recursive_cte(statement, editor.dialect());
    let pattern = !cypher && looks_like_graph_table(statement);
    if !(cypher || cte || pattern) {
        return out;
    }
    let graphs = graphs_in_reach(editor.text, extra_graphs);
    if cypher {
        let target = cypher_target(editor.database);
        if let Ok(c) = convert_cypher(statement, target, &graphs) {
            out.push((
                crate::localization::format(
                    "graph.convert.menu.convert_cypher",
                    &[("target", target_name(target))],
                ),
                ConvertEdit::ReplaceDocument(splice(editor.text, &region, &c.sql)),
            ));
            out.push((
                crate::localization::format(
                    "graph.convert.menu.convert_cypher_new_tab",
                    &[("target", target_name(target))],
                ),
                ConvertEdit::NewTab(c.sql),
            ));
        }
    }
    if cte && let Ok(r) = rewrite_recursive_cte(statement, &graphs, editor.dialect()) {
        out.push((
            crate::localization::text("graph.convert.menu.cte_to_pattern"),
            ConvertEdit::ReplaceDocument(splice(editor.text, &region, &r.sql)),
        ));
    }
    if pattern
        && let Ok(l) = lower_graph_tables(
            statement,
            &graphs,
            editor.dialect(),
            FallbackOptions::default(),
        )
    {
        out.push((
            crate::localization::text("graph.convert.menu.pattern_to_cte"),
            ConvertEdit::ReplaceDocument(splice(editor.text, &region, &l.sql)),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRAPH: &str = "CREATE PROPERTY GRAPH org.chart
  VERTEX TABLES (org.employee KEY (emp_id) LABEL employee PROPERTIES (emp_id, name, title, dept))
  EDGE TABLES (org.employee AS reports KEY (emp_id)
    SOURCE KEY (emp_id) REFERENCES employee (emp_id)
    DESTINATION KEY (manager_id) REFERENCES employee (emp_id)
    LABEL reports_to NO PROPERTIES);
";

    const PATTERN: &str = "SELECT name FROM GRAPH_TABLE (org.chart
  MATCH (boss IS employee WHERE boss.name = 'Priya Nair')<-[IS reports_to]-{1,10}(e IS employee)
  COLUMNS (e.name))
ORDER BY name;";

    const CTE: &str = "WITH RECURSIVE chain AS (
  SELECT e.emp_id, e.name, 1 AS depth FROM org.employee AS e
  JOIN org.employee AS boss ON boss.emp_id = e.manager_id WHERE boss.name = 'Priya Nair'
  UNION ALL
  SELECT e.emp_id, e.name, c.depth + 1 FROM org.employee AS e JOIN chain AS c ON e.manager_id = c.emp_id
  WHERE c.depth < 10
)
SELECT name FROM chain ORDER BY name;";

    fn editor(text: &str, cursor: usize, db: DatabaseType) -> EditorText<'_> {
        EditorText {
            text,
            cursor,
            selection: None,
            database: db,
        }
    }

    #[test]
    fn commands_are_known() {
        for id in [
            CONVERT_CYPHER,
            CONVERT_CYPHER_NEW_TAB,
            REWRITE_CTE_AS_PATTERN,
            REWRITE_PATTERN_AS_CTE,
            RUN_PATTERN_AS_CTE,
        ] {
            assert!(is_command(id));
        }
        assert!(!is_command("query.formatSql"));
        assert_eq!(
            cypher_target(DatabaseType::SqlServer),
            CypherTarget::SqlServerMatch
        );
        assert_eq!(
            cypher_target(DatabaseType::Neon),
            CypherTarget::Pgq(GraphDialect::PgPgq)
        );
    }

    #[test]
    fn converts_the_cypher_statement_under_the_caret_only() {
        let text = "SELECT 1;\n\nMATCH (a:Person)-[:KNOWS]->(b) RETURN b.name;\n\nSELECT 2;";
        let at = text.find("MATCH").unwrap() + 3;
        let out = run_command(
            CONVERT_CYPHER,
            editor(text, at, DatabaseType::Postgres),
            &[],
        );
        let Some(ConvertEdit::ReplaceDocument(doc)) = out.edit else {
            panic!("{out:?}");
        };
        assert!(doc.starts_with("SELECT 1;\n\n-- Converted from Cypher by SQLly."));
        assert!(doc.contains("FROM GRAPH_TABLE (my_graph"));
        assert!(doc.ends_with("\n\nSELECT 2;"), "{doc}");
        // No graph in reach: a note to look at.
        assert_eq!(out.level, OutcomeLevel::Warning);

        let out = run_command(
            CONVERT_CYPHER_NEW_TAB,
            editor(text, at, DatabaseType::SqlServer),
            &[],
        );
        let Some(ConvertEdit::NewTab(sql)) = out.edit else {
            panic!("{out:?}");
        };
        assert!(sql.contains("MATCH(a-(e1)->b)"), "{sql}");
    }

    #[test]
    fn pattern_and_cte_commands_use_graphs_from_the_buffer() {
        let text = format!("{GRAPH}\n{PATTERN}");
        let at = text.find("GRAPH_TABLE").unwrap();
        let out = run_command(
            RUN_PATTERN_AS_CTE,
            editor(&text, at, DatabaseType::Postgres),
            &[],
        );
        let Some(ConvertEdit::RunInNewTab(sql)) = out.edit else {
            panic!("{out:?}");
        };
        assert!(sql.contains("WITH RECURSIVE hop1"), "{sql}");

        let text = format!("{GRAPH}\n{CTE}");
        let at = text.find("WITH RECURSIVE").unwrap() + 2;
        let out = run_command(
            REWRITE_CTE_AS_PATTERN,
            editor(&text, at, DatabaseType::Postgres),
            &[],
        );
        let Some(ConvertEdit::ReplaceDocument(doc)) = out.edit else {
            panic!("{out:?}");
        };
        assert!(doc.starts_with(GRAPH.trim_end()), "DDL kept");
        assert!(
            doc.contains("<-[IS reports_to]-{1,10}(e IS employee)"),
            "{doc}"
        );
    }

    #[test]
    fn failures_are_errors_without_edits() {
        let out = run_command(
            REWRITE_PATTERN_AS_CTE,
            editor(PATTERN, 5, DatabaseType::Postgres),
            &[],
        );
        assert_eq!(out.edit, None);
        assert_eq!(out.level, OutcomeLevel::Error);
        let out = run_command(
            CONVERT_CYPHER,
            editor("   ", 1, DatabaseType::Postgres),
            &[],
        );
        assert_eq!(out.level, OutcomeLevel::Error);
    }

    #[test]
    fn context_menu_offers_only_what_converts() {
        let text = format!("{GRAPH}\n{PATTERN}");
        let at = text.find("GRAPH_TABLE").unwrap();
        let actions = context_actions(editor(&text, at, DatabaseType::Postgres), &[]);
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(&actions[0].1, ConvertEdit::ReplaceDocument(doc) if doc.contains("WITH RECURSIVE hop1"))
        );
        // Without the graph the lowering fails, so nothing is offered.
        assert!(context_actions(editor(PATTERN, 5, DatabaseType::Postgres), &[]).is_empty());
        assert!(context_actions(editor("SELECT 1", 3, DatabaseType::Postgres), &[]).is_empty());
    }

    // Graph demo reel: "in New Tab" was palette-only. The right-click menu
    // offers it next to the in-place conversion, on the same Cypher, with
    // the same result the palette command opens.
    #[test]
    fn context_menu_offers_cypher_conversion_in_place_and_in_a_new_tab() {
        let text = "SELECT 1;\n\nMATCH (a)-[:R]->(b) RETURN b;\n\nSELECT 2;";
        let at = text.find("MATCH").unwrap() + 2;
        let actions = context_actions(editor(text, at, DatabaseType::Postgres), &[]);
        assert_eq!(actions.len(), 2, "{actions:?}");
        let ConvertEdit::ReplaceDocument(doc) = &actions[0].1 else {
            panic!("first entry converts in place: {actions:?}");
        };
        assert!(doc.starts_with("SELECT 1;") && doc.ends_with("SELECT 2;"));
        assert!(!doc.contains("MATCH (a)-[:R]->(b) RETURN b"));
        let palette = run_command(
            CONVERT_CYPHER_NEW_TAB,
            editor(text, at, DatabaseType::Postgres),
            &[],
        );
        assert_eq!(Some(&actions[1].1), palette.edit.as_ref());
        assert!(matches!(&actions[1].1, ConvertEdit::NewTab(sql) if !sql.contains("SELECT 2")));
        assert_ne!(actions[0].0, actions[1].0);
        // Not offered where the in-place one is not.
        assert!(context_actions(editor(text, 3, DatabaseType::Postgres), &[]).is_empty());
    }
}

//! FalkorDB on Redis connections: the gpui side of the engine slice.
//!
//! - Schema tree (feature 6): a "Graphs" folder under each logical
//!   database of a server that answers `GRAPH.LIST`, one node per graph,
//!   and under each graph its node labels and relationship types with their
//!   sampled properties. The schema comes from the catalog queries in
//!   `sqlly_intel::graph::engines::falkordb` (all `GRAPH.RO_QUERY`).
//! - Highlighting (feature 1): [`syntax_tokens`] colours a `GRAPH.*` line's
//!   command, graph name and Cypher body; [`lint_findings`] reports its
//!   parse errors.
//! - Completion: the sampled graphs feed Redis IntelliSense
//!   (`redis_intellisense.rs`) so `GRAPH.QUERY` lines complete labels,
//!   relationship types and properties.
//!
//! Results (features 10-13) need nothing here: the driver decodes nodes,
//! edges and paths into the JSON element cells the graph result view reads.

use sqlly_core::ConnectionProfile;
use sqlly_intel::graph::engines::falkordb::{
    self as falkor, FalkorDbGraph,
    cypher::{CypherTokenKind, falkor_line_tokens},
};
use sqlly_intel::graph::{CatalogResult, GraphCatalog};
use sqlly_lang::graph::PropertyGraph;
use sqlly_services::Services;

use crate::schema_tree::redis::{escape_id_segment, extract_db_from_id};
use crate::schema_tree::{LoadState, NodeKind, TreeNode};
use crate::sql_syntax::{SyntaxToken, SyntaxTokenKind};
use crate::tool_dialog::ToolQueryOutcome;

/// Graphs sampled for completion per connection; later ones are listed in
/// the tree but load their schema only when expanded.
pub(crate) const MAX_GRAPHS_SAMPLED: usize = 25;

// ---------------------------------------------------------------------------
// Highlighting and parse errors
// ---------------------------------------------------------------------------

fn syntax_kind(kind: CypherTokenKind) -> Option<SyntaxTokenKind> {
    Some(match kind {
        CypherTokenKind::Command | CypherTokenKind::Keyword | CypherTokenKind::Option => {
            SyntaxTokenKind::Keyword
        }
        CypherTokenKind::Function => SyntaxTokenKind::Function,
        CypherTokenKind::Label | CypherTokenKind::RelType => SyntaxTokenKind::Type,
        CypherTokenKind::GraphName | CypherTokenKind::Constant => SyntaxTokenKind::Constant,
        CypherTokenKind::Property | CypherTokenKind::Parameter => SyntaxTokenKind::Variable,
        CypherTokenKind::String => SyntaxTokenKind::String,
        CypherTokenKind::Number => SyntaxTokenKind::Number,
        CypherTokenKind::Comment => SyntaxTokenKind::Comment,
        CypherTokenKind::Variable => return None,
    })
}

/// Syntax tokens for a FalkorDB command line, or `None` for any other line
/// (which keeps its normal highlighting). Tokens are ordered, never
/// overlap, and stay inside the line.
pub(crate) fn syntax_tokens(line: &str) -> Option<Vec<SyntaxToken>> {
    // Cheap reject before the parse: every FalkorDB command starts `GRAPH.`.
    let head = line.trim_start().as_bytes();
    if head.len() < 6 || !head[..6].eq_ignore_ascii_case(b"GRAPH.") {
        return None;
    }
    let tokens = falkor_line_tokens(line)?;
    let mut out: Vec<SyntaxToken> = Vec::with_capacity(tokens.len());
    for t in tokens {
        let Some(kind) = syntax_kind(t.kind) else {
            continue;
        };
        let start = t.start.max(out.last().map_or(0, |p| p.end));
        let end = t.end.min(line.len());
        if start < end && line.is_char_boundary(start) && line.is_char_boundary(end) {
            out.push(SyntaxToken { start, end, kind });
        }
    }
    Some(out)
}

/// One parse problem in a Redis script: absolute byte range, line, and the
/// localized message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LintFinding {
    pub start: usize,
    pub end: usize,
    pub line: usize,
    pub message: String,
}

fn lint_message(key: &str, detail: Option<&str>) -> String {
    let bracket = detail.unwrap_or("");
    match key {
        "missing_graph" => crate::localization::text("graph.engines.falkordb.lint_missing_graph"),
        "missing_query" => crate::localization::text("graph.engines.falkordb.lint_missing_query"),
        "unterminated_query" => {
            crate::localization::text("graph.engines.falkordb.lint_unterminated_query")
        }
        "unbalanced_bracket" => crate::localization::format(
            "graph.engines.falkordb.lint_unbalanced_bracket",
            &[("bracket", bracket)],
        ),
        "unclosed_bracket" => crate::localization::format(
            "graph.engines.falkordb.lint_unclosed_bracket",
            &[("bracket", bracket)],
        ),
        "unterminated_string" => {
            crate::localization::text("graph.engines.falkordb.lint_unterminated_string")
        }
        _ => crate::localization::text("graph.engines.falkordb.lint_pattern"),
    }
}

/// Parse problems on every `GRAPH.*` line of a Redis script.
pub(crate) fn lint_findings(content: &str) -> Vec<LintFinding> {
    let mut out = Vec::new();
    let mut offset = 0;
    for (n, line) in content.split('\n').enumerate() {
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        for d in falkor::lint::check_line(trimmed) {
            out.push(LintFinding {
                start: offset + d.start.min(trimmed.len()),
                end: offset + d.end.min(trimmed.len()).max(d.start.min(trimmed.len())),
                line: n,
                message: lint_message(&d.key, d.detail.as_deref()),
            });
        }
        offset += line.len() + 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Schema loading
// ---------------------------------------------------------------------------

/// Graph names from a `GRAPH.LIST` outcome.
pub(crate) fn graphs_from_list(outcome: &ToolQueryOutcome) -> Vec<PropertyGraph> {
    let Some(set) = outcome.sets.first() else {
        return Vec::new();
    };
    FalkorDbGraph
        .parse_graphs(&[CatalogResult {
            id: falkor::LIST_QUERY_ID,
            columns: &set.columns,
            rows: &set.rows,
        }])
        .unwrap_or_default()
}

/// The sample commands for `graph` as one script (one result set each).
pub(crate) fn sample_script(graph: &PropertyGraph) -> String {
    FalkorDbGraph
        .sample_properties_queries(graph)
        .into_iter()
        .map(|q| q.text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Fold a [`sample_script`] outcome (result sets in query order) into
/// `graph`.
pub(crate) fn apply_sample_outcome(graph: &mut PropertyGraph, outcome: &ToolQueryOutcome) {
    let queries = FalkorDbGraph.sample_properties_queries(graph);
    let results: Vec<CatalogResult<'_>> = queries
        .iter()
        .zip(&outcome.sets)
        .map(|(q, set)| CatalogResult {
            id: &q.id,
            columns: &set.columns,
            rows: &set.rows,
        })
        .collect();
    let _ = FalkorDbGraph.apply_property_samples(graph, &results);
}

fn on_database(profile: &ConnectionProfile, database: &str) -> ConnectionProfile {
    let mut profile = profile.clone();
    if !database.is_empty() {
        profile.database = Some(database.to_string());
    }
    profile
}

/// `GRAPH.LIST` in `database`. An error means the server has no graph
/// module (or refuses it); the folder is then absent.
pub(crate) async fn list_graphs(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
) -> Result<Vec<PropertyGraph>, String> {
    let profile = on_database(profile, database);
    let outcome = crate::tool_dialog::execute_collect(services, &profile, "GRAPH.LIST").await;
    if let Some(error) = outcome.error {
        return Err(error);
    }
    Ok(graphs_from_list(&outcome))
}

/// One graph with its sampled schema.
pub(crate) async fn load_graph(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
    name: &str,
) -> Result<PropertyGraph, String> {
    let profile = on_database(profile, database);
    let mut graph = PropertyGraph::new(name);
    let outcome =
        crate::tool_dialog::execute_collect(services, &profile, &sample_script(&graph)).await;
    if let Some(error) = outcome.error {
        return Err(error);
    }
    apply_sample_outcome(&mut graph, &outcome);
    Ok(graph)
}

/// Every graph in the profile's database with its schema (the first
/// [`MAX_GRAPHS_SAMPLED`]), for completion. Empty on a server without the
/// module.
pub(crate) async fn load_graphs(
    services: &Services,
    profile: &ConnectionProfile,
) -> Vec<PropertyGraph> {
    let database = profile.database.clone().unwrap_or_default();
    let Ok(graphs) = list_graphs(services, profile, &database).await else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(graphs.len().min(MAX_GRAPHS_SAMPLED));
    for g in graphs.into_iter().take(MAX_GRAPHS_SAMPLED) {
        match load_graph(services, profile, &database, &g.name).await {
            Ok(loaded) => out.push(loaded),
            Err(_) => out.push(g),
        }
    }
    out
}

/// [`load_graphs`] for a gpui background task: on native the query runs to
/// completion on the app's tokio runtime from the background thread (the
/// same pattern as `tool_dialog::run_query`), so the foreground wake stays
/// on a gpui thread.
pub(crate) async fn load_graphs_on_background(
    services: Services,
    profile: ConnectionProfile,
) -> Vec<PropertyGraph> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::tokio_handle().block_on(load_graphs(&services, &profile))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::tokio_handle()
            .spawn(async move { load_graphs(&services, &profile).await })
            .await
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Schema tree nodes
// ---------------------------------------------------------------------------

/// Which servers answered `GRAPH.LIST` this session, by profile id: a
/// refusal hides the folder for the rest of the session.
static GRAPH_MODULE_PROBE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<sqlly_core::ConnectionId, bool>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn probe_result(profile: &ConnectionProfile) -> Option<bool> {
    GRAPH_MODULE_PROBE
        .lock()
        .ok()
        .and_then(|map| map.get(&profile.id).copied())
}

fn record_probe(profile: &ConnectionProfile, available: bool) {
    if let Ok(mut map) = GRAPH_MODULE_PROBE.lock() {
        map.insert(profile.id, available);
    }
}

/// The "Graphs" folder for a database node, or `None` on a server without
/// the module (or with no graphs in this database).
pub(crate) async fn graphs_folder(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
    node_id: &str,
    depth: usize,
) -> Option<TreeNode> {
    if probe_result(profile) == Some(false) {
        return None;
    }
    match list_graphs(services, profile, database).await {
        Ok(graphs) => {
            record_probe(profile, true);
            (!graphs.is_empty()).then(|| graphs_folder_node(node_id, depth, graphs.len()))
        }
        Err(_) => {
            record_probe(profile, false);
            None
        }
    }
}

pub(crate) fn graphs_folder_node(parent_id: &str, depth: usize, count: usize) -> TreeNode {
    let mut node = TreeNode::new(
        format!("{parent_id}:graphs"),
        crate::localization::text("graph.engines.falkordb.graphs_folder"),
        NodeKind::RedisGraphsFolder,
        depth,
    );
    node.set_localized_detail(move || match count {
        1 => crate::localization::text("graph.engines.falkordb.graphs_one"),
        n => crate::localization::format(
            "graph.engines.falkordb.graphs_count",
            &[("count", &n.to_string())],
        ),
    });
    node
}

pub(crate) fn graph_nodes(
    parent_id: &str,
    depth: usize,
    graphs: &[PropertyGraph],
) -> Vec<TreeNode> {
    graphs
        .iter()
        .map(|g| {
            TreeNode::new(
                format!("{parent_id}:g:{}", escape_id_segment(&g.name)),
                g.name.clone(),
                NodeKind::RedisGraph {
                    name: g.name.clone(),
                },
                depth,
            )
        })
        .collect()
}

fn property_list(g: &PropertyGraph, label: &str) -> String {
    g.properties_of_label(label)
        .iter()
        .map(|p| match &p.data_type {
            Some(t) => format!("{} {}", p.name, t),
            None => p.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A graph's children: node labels, then relationship types, each with its
/// properties (and a type's sampled endpoints) as the detail.
pub(crate) fn graph_children(parent_id: &str, depth: usize, g: &PropertyGraph) -> Vec<TreeNode> {
    let mut out = Vec::new();
    for label in g.vertex_labels() {
        let mut node = TreeNode::new(
            format!("{parent_id}:l:{}", escape_id_segment(label)),
            label.to_string(),
            NodeKind::RedisGraphLabel {
                graph: g.name.clone(),
                label: label.to_string(),
                relationship: false,
            },
            depth,
        );
        node.load_state = LoadState::Loaded;
        let props = property_list(g, label);
        node.set_localized_detail(move || {
            if props.is_empty() {
                crate::localization::text("graph.engines.falkordb.label_detail_empty")
            } else {
                props.clone()
            }
        });
        out.push(node);
    }
    for e in &g.edge_tables {
        let Some(label) = e.labels.first().map(|l| l.name.clone()) else {
            continue;
        };
        let mut node = TreeNode::new(
            format!("{parent_id}:r:{}", escape_id_segment(&label)),
            format!(":{label}"),
            NodeKind::RedisGraphLabel {
                graph: g.name.clone(),
                label: label.clone(),
                relationship: true,
            },
            depth,
        );
        node.load_state = LoadState::Loaded;
        let ends: Vec<String> = e
            .connections
            .iter()
            .map(|c| format!("{} → {}", c.source.vertex, c.destination.vertex))
            .collect();
        let ends = ends.join(", ");
        let props = property_list(g, &label);
        node.set_localized_detail(move || match (ends.is_empty(), props.is_empty()) {
            (false, false) => format!("{ends} · {props}"),
            (false, true) => ends.clone(),
            (true, false) => props.clone(),
            (true, true) => crate::localization::text("graph.engines.falkordb.label_detail_empty"),
        });
        out.push(node);
    }
    out
}

/// The script a double-click or Open runs for a graph-tree node.
pub(crate) fn open_command(kind: &NodeKind) -> Option<String> {
    match kind {
        NodeKind::RedisGraph { name } => Some(falkor::sample_graph_script(name)),
        NodeKind::RedisGraphLabel {
            graph,
            label,
            relationship: false,
        } => Some(falkor::label_script(graph, label)),
        NodeKind::RedisGraphLabel {
            graph,
            label,
            relationship: true,
        } => Some(falkor::relationship_script(graph, label)),
        _ => None,
    }
}

/// Children of a graph-tree node (the folder lists graphs; a graph loads
/// its sampled schema).
pub(crate) async fn load_children(
    services: &Services,
    profile: &ConnectionProfile,
    kind: &NodeKind,
    node_id: &str,
    child_depth: usize,
) -> Result<Vec<TreeNode>, String> {
    let database = extract_db_from_id(node_id);
    match kind {
        NodeKind::RedisGraphsFolder => {
            let graphs = list_graphs(services, profile, &database).await?;
            Ok(graph_nodes(node_id, child_depth, &graphs))
        }
        NodeKind::RedisGraph { name } => {
            let g = load_graph(services, profile, &database, name).await?;
            Ok(graph_children(node_id, child_depth, &g))
        }
        _ => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_dialog::ToolQuerySet;
    use sqlly_core::{CellValue, ResultColumn};

    fn col(n: &str) -> ResultColumn {
        ResultColumn {
            name: n.into(),
            data_type: "string".into(),
            nullable: true,
        }
    }

    fn s(v: &str) -> CellValue {
        CellValue::String(v.into())
    }

    fn set(cols: &[&str], rows: Vec<Vec<CellValue>>) -> ToolQuerySet {
        ToolQuerySet {
            columns: cols.iter().map(|c| col(c)).collect(),
            rows,
        }
    }

    fn sampled() -> PropertyGraph {
        let mut g = PropertyGraph::new("social");
        let outcome = ToolQueryOutcome {
            sets: vec![
                set(&["label"], vec![vec![s("Person")], vec![s("Company")]]),
                set(&["relationshipType"], vec![vec![s("WORKS_AT")]]),
                set(
                    &["label", "key", "type", "seen"],
                    vec![vec![s("Person"), s("name"), s("String"), CellValue::I64(2)]],
                ),
                set(&["rel", "key", "type", "seen"], vec![]),
                set(
                    &["src", "rel", "dst", "edges"],
                    vec![vec![
                        s("Person"),
                        s("WORKS_AT"),
                        s("Company"),
                        CellValue::I64(1),
                    ]],
                ),
            ],
            error: None,
        };
        apply_sample_outcome(&mut g, &outcome);
        g
    }

    #[test]
    fn sampled_outcome_becomes_tree_nodes() {
        let g = sampled();
        assert_eq!(sample_script(&g).lines().count(), 5);
        let nodes = graph_children("srv:db:0:graphs:g:social", 3, &g);
        let titles: Vec<&str> = nodes.iter().map(|n| n.title.as_str()).collect();
        assert_eq!(titles, ["Person", "Company", ":WORKS_AT"]);
        assert_eq!(
            nodes[0].detail.as_deref().unwrap_or_default(),
            "name String"
        );
        assert_eq!(
            nodes[1].detail.as_deref().unwrap_or_default(),
            "no properties sampled"
        );
        assert_eq!(
            nodes[2].detail.as_deref().unwrap_or_default(),
            "Person → Company"
        );
        assert_eq!(
            open_command(&nodes[0].kind).unwrap(),
            "GRAPH.RO_QUERY \"social\" \"MATCH (n:Person) RETURN n LIMIT 100\""
        );
        assert!(
            open_command(&nodes[2].kind)
                .unwrap()
                .contains("[e:WORKS_AT]")
        );
        let list = ToolQueryOutcome {
            sets: vec![set(&["graph"], vec![vec![s("social")], vec![s("roads")]])],
            error: None,
        };
        let graphs = graphs_from_list(&list);
        let nodes = graph_nodes("srv:db:0:graphs", 2, &graphs);
        assert_eq!(nodes.len(), 2);
        assert!(matches!(&nodes[1].kind, NodeKind::RedisGraph { name } if name == "roads"));
        assert!(
            open_command(&nodes[0].kind)
                .unwrap()
                .contains("OPTIONAL MATCH")
        );
        let folder = graphs_folder_node("srv:db:0", 2, 2);
        assert_eq!(folder.title, "Graphs");
        assert_eq!(folder.detail.as_deref().unwrap_or_default(), "2 graphs");
    }

    #[test]
    fn graph_lines_get_cypher_tokens_and_other_lines_do_not() {
        let line = r#"GRAPH.QUERY social "MATCH (a:Person) RETURN a.name""#;
        let tokens = syntax_tokens(line).unwrap();
        let kind_of = |text: &str| {
            tokens
                .iter()
                .find(|t| &line[t.start..t.end] == text)
                .map(|t| t.kind)
        };
        assert_eq!(kind_of("GRAPH.QUERY"), Some(SyntaxTokenKind::Keyword));
        assert_eq!(kind_of("social"), Some(SyntaxTokenKind::Constant));
        assert_eq!(kind_of("Person"), Some(SyntaxTokenKind::Type));
        assert_eq!(kind_of("MATCH"), Some(SyntaxTokenKind::Keyword));
        assert_eq!(kind_of("name"), Some(SyntaxTokenKind::Variable));
        for w in tokens.windows(2) {
            assert!(w[0].end <= w[1].start);
        }
        assert!(syntax_tokens("GET key").is_none());
        assert!(syntax_tokens("SELECT 1").is_none());
        assert!(syntax_tokens("GRAPH").is_none());
    }

    #[test]
    fn lint_findings_are_absolute_and_localized() {
        let script = "PING\r\nGRAPH.QUERY social \"MATCH (a RETURN a\"\nGRAPH.QUERY";
        let findings = lint_findings(script);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].line, 1);
        assert_eq!(&script[findings[0].start..findings[0].end], "(");
        assert!(findings[0].message.contains('('), "{}", findings[0].message);
        assert_eq!(findings[1].line, 2);
        assert!(!findings[1].message.is_empty());
        assert!(lint_findings("GET a\nSET b 1").is_empty());
    }
}

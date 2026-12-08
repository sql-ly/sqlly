//! Property graphs in the schema tree (feature 6), plus the host plumbing the
//! graph schema dialogs share (features 7, 8, 9).
//!
//! A database on an engine that can hold property graphs gets a lazily loaded
//! **Property Graphs** folder. Expanding it probes the server (version and
//! installed extensions → [`resolve_graph_profile`]), asks each detected
//! dialect's [`GraphCatalog`] for its catalog queries, runs them, and builds
//! a preloaded subtree per graph: Vertex tables / Edge tables, each element
//! with its labels and properties. The pure halves (which dialects to probe,
//! reading probe rows, building nodes, menu entries) are unit tested here;
//! the tree itself only calls [`load_graph_folder`] and the menu builders.
//!
//! [`GraphOverlay`] / [`GraphDialogEvent`] are the one overlay slot and event
//! type `AppView` hosts for the schema diagram, the designer and the
//! generate-from-foreign-keys review.

use std::sync::Arc;

use gpui::{AnyElement, Entity, IntoElement as _};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_intel::graph::{CatalogQuery, CatalogResult, GraphTarget, graph_engine};
use sqlly_lang::graph::{
    GraphDialect, GraphEngineProfile, GraphProbe, PropertyGraph, resolve_graph_profile,
};
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::Services;

use crate::app::StatusLevel;
use crate::schema_tree::{
    ExplorerMenuAction, LoadState, MenuAvailability, MenuEntry, NodeKind, TreeNode,
};

// ---- what to probe ------------------------------------------------------------

/// Graph dialects a database type could speak, most preferred first. Empty
/// means the engine never holds property graphs (no Property Graphs folder).
pub fn candidate_dialects(db: DatabaseType) -> Vec<GraphDialect> {
    use DatabaseType::*;
    let probe = |dialects: &[&str]| resolve_graph_profile(db, &probe_for(dialects)).dialects;
    // Ask the shared resolver what a fully equipped server of this type
    // would speak, so new engine mappings show up here without a second
    // table to keep in step.
    let mut out = probe(&["age", "duckpgq", "falkordb", "graph"]);
    if matches!(
        db,
        Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb
    ) {
        // The Redis key browser has its own tree; FalkorDB graphs are keys.
        out.clear();
    }
    out
}

fn probe_for<'a>(extensions: &'a [&'a str]) -> GraphProbe<'a> {
    GraphProbe {
        server_version: Some("99.0"),
        extensions,
    }
}

pub fn shows_graph_folder(db: DatabaseType) -> bool {
    !candidate_dialects(db).is_empty()
}

/// The probe queries for a database type, one per distinct query id.
pub fn probe_queries(db: DatabaseType) -> Vec<CatalogQuery> {
    let mut out: Vec<CatalogQuery> = Vec::new();
    for d in candidate_dialects(db) {
        for q in graph_engine(GraphTarget::Native(d)).probe_queries() {
            if !out.iter().any(|o| o.id == q.id) {
                out.push(q);
            }
        }
    }
    out
}

/// What the probe rows say: the server version and installed extensions.
/// Every engine's probe returns a `server_version` column and, where it
/// applies, a comma-separated `extensions` column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeFacts {
    pub server_version: Option<String>,
    pub extensions: Vec<String>,
    /// PostgreSQL only: whether the `pg_propgraph_*` catalogs exist (`None`
    /// when the probe had no `has_sql_pgq` column). PostgreSQL 19.0 shipped
    /// without SQL/PGQ, so this beats the version number.
    pub has_sql_pgq: Option<bool>,
}

/// One named cell of a catalog row as text.
fn cell(r: &CatalogResult<'_>, row: &[CellValue], column: &str) -> Option<String> {
    r.column(column)
        .and_then(|i| row.get(i))
        .and_then(sqlly_intel::graph::catalog::cell_text)
}

pub fn parse_probe(results: &[CatalogResult<'_>]) -> ProbeFacts {
    let mut facts = ProbeFacts::default();
    for r in results {
        for row in r.rows {
            if facts.server_version.is_none() {
                facts.server_version = cell(r, row, "server_version");
            }
            if r.column("has_sql_pgq").is_some() {
                facts.has_sql_pgq =
                    Some(facts.has_sql_pgq == Some(true) || r.flag(row, "has_sql_pgq"));
            }
            if let Some(list) = cell(r, row, "extensions") {
                for e in list.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                    if !facts.extensions.iter().any(|x| x.eq_ignore_ascii_case(e)) {
                        facts.extensions.push(e.to_string());
                    }
                }
            }
        }
    }
    facts
}

pub fn profile_from_facts(db: DatabaseType, facts: &ProbeFacts) -> GraphEngineProfile {
    use sqlly_intel::graph::engines::pg_pgq::{
        PgServerProbe, is_postgres_server, resolve_postgres_graph_profile,
    };
    if is_postgres_server(db) {
        return resolve_postgres_graph_profile(
            db,
            &PgServerProbe {
                server_version: facts.server_version.clone(),
                server_version_num: None,
                extensions: facts.extensions.clone(),
                has_sql_pgq: facts.has_sql_pgq,
            },
        );
    }
    let extensions: Vec<&str> = facts.extensions.iter().map(String::as_str).collect();
    resolve_graph_profile(
        db,
        &GraphProbe {
            server_version: facts.server_version.as_deref(),
            extensions: &extensions,
        },
    )
}

// ---- running catalog queries ----------------------------------------------------

/// One executed catalog query's rows, owned so [`CatalogResult`]s can borrow.
#[derive(Debug, Clone, Default)]
pub struct OwnedCatalogResult {
    pub id: String,
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

impl OwnedCatalogResult {
    pub fn as_result(&self) -> CatalogResult<'_> {
        CatalogResult {
            id: &self.id,
            columns: &self.columns,
            rows: &self.rows,
        }
    }
}

pub(crate) fn profile_for_database(
    profile: &ConnectionProfile,
    database: &str,
) -> ConnectionProfile {
    let mut p = profile.clone();
    if !database.is_empty() {
        p.database = Some(database.to_string());
    }
    p
}

pub(crate) async fn run_catalog_queries(
    services: &Services,
    profile: &ConnectionProfile,
    queries: &[CatalogQuery],
) -> Result<Vec<OwnedCatalogResult>, String> {
    let mut out = Vec::new();
    for q in queries {
        let outcome = crate::tool_dialog::execute_collect(services, profile, &q.text).await;
        if let Some(error) = outcome.error {
            return Err(error);
        }
        let set = outcome.sets.into_iter().next().unwrap_or_default();
        out.push(OwnedCatalogResult {
            id: q.id.clone(),
            columns: set.columns,
            rows: set.rows,
        });
    }
    Ok(out)
}

/// Probe the server. A failed probe means "no graph support detected"
/// rather than an error: the probe touches catalogs some roles cannot read.
pub async fn detect_graph_profile(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
) -> GraphEngineProfile {
    let db = profile.database_type;
    let p = profile_for_database(profile, database);
    match run_catalog_queries(services, &p, &probe_queries(db)).await {
        Ok(owned) => {
            let results: Vec<CatalogResult<'_>> =
                owned.iter().map(OwnedCatalogResult::as_result).collect();
            profile_from_facts(db, &parse_probe(&results))
        }
        Err(_) => resolve_graph_profile(db, &GraphProbe::default()),
    }
}

/// Every property graph the detected dialects list, with sampled properties
/// for the schemaless ones (AGE).
pub async fn load_property_graphs(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
    graph_profile: &GraphEngineProfile,
) -> Result<Vec<PropertyGraph>, String> {
    let p = profile_for_database(profile, database);
    let mut graphs = Vec::new();
    for d in &graph_profile.dialects {
        let engine = graph_engine(GraphTarget::Native(*d));
        let queries = engine.list_graphs_queries();
        if queries.is_empty() {
            continue;
        }
        let owned = run_catalog_queries(services, &p, &queries).await?;
        let results: Vec<CatalogResult<'_>> =
            owned.iter().map(OwnedCatalogResult::as_result).collect();
        let parsed = engine.parse_graphs(&results).map_err(|e| e.to_string())?;
        for mut g in parsed {
            let samples = engine.sample_properties_queries(&g);
            if !samples.is_empty()
                && let Ok(owned) = run_catalog_queries(services, &p, &samples).await
            {
                let results: Vec<CatalogResult<'_>> =
                    owned.iter().map(OwnedCatalogResult::as_result).collect();
                let _ = engine.apply_property_samples(&mut g, &results);
            }
            if g.dialect.is_none() {
                g.dialect = Some(*d);
            }
            graphs.push(g);
        }
    }
    Ok(graphs)
}

/// The Property Graphs folder's children (the schema tree's lazy load).
pub async fn load_graph_folder(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
    folder_id: &str,
    child_depth: usize,
) -> Result<Vec<TreeNode>, String> {
    let graph_profile = detect_graph_profile(services, profile, database).await;
    if !graph_profile.has_native_graph() {
        return Ok(vec![note_node(
            folder_id,
            child_depth,
            crate::localization::text("graph.schema_tree.not_detected"),
        )]);
    }
    let graphs = load_property_graphs(services, profile, database, &graph_profile).await?;
    if graphs.is_empty() {
        return Ok(vec![note_node(
            folder_id,
            child_depth,
            crate::localization::text("graph.schema_tree.no_graphs"),
        )]);
    }
    Ok(graph_nodes(graphs, folder_id, child_depth))
}

/// The editor's graph context for a connection: the property graphs the
/// server has, plus whether it can run path quantifiers (PostgreSQL 19 beta
/// and SQL Server cannot). Feeds graph IntelliSense, lint, the converters
/// and the SQL Server graph checks. Failures give an empty context.
pub async fn load_editor_graph_context(
    services: &Services,
    profile: &ConnectionProfile,
    database: &str,
) -> crate::graph::editor_intel::GraphEditorContext {
    let mut context = crate::graph::editor_intel::GraphEditorContext::default();
    if !shows_graph_folder(profile.database_type) {
        return context;
    }
    let graph_profile = detect_graph_profile(services, profile, database).await;
    if !graph_profile.has_native_graph() {
        return context;
    }
    context.lint.quantifiers_supported = Some(quantifiers_supported(&graph_profile));
    if let Ok(graphs) = load_property_graphs(services, profile, database, &graph_profile).await {
        context.graphs = graphs;
    }
    context
}

/// Whether every native dialect of the profile runs `{m,n}` path
/// quantifiers natively.
pub fn quantifiers_supported(profile: &GraphEngineProfile) -> bool {
    profile
        .dialects
        .iter()
        .all(|d| sqlly_intel::graph::translate::native_path_quantifiers(*d))
}

// ---- tree nodes -------------------------------------------------------------------

/// Which part of a graph a [`NodeKind::PropertyGraphPart`] row shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphPart {
    VertexTables,
    EdgeTables,
    Vertex {
        alias: String,
    },
    Edge {
        alias: String,
    },
    Property {
        name: String,
    },
    /// An informational row (nothing detected, no graphs).
    Note,
}

impl GraphPart {
    pub fn is_expandable(&self) -> bool {
        matches!(
            self,
            GraphPart::VertexTables
                | GraphPart::EdgeTables
                | GraphPart::Vertex { .. }
                | GraphPart::Edge { .. }
        )
    }

    pub fn glyph_icon(&self) -> Option<&'static str> {
        use crate::icon_catalog::AppIcon;
        match self {
            GraphPart::Vertex { .. } => Some(AppIcon::Table.path()),
            GraphPart::Edge { .. } => Some(AppIcon::Constraint.path()),
            GraphPart::Property { .. } => Some(AppIcon::Column.path()),
            GraphPart::Note => Some(AppIcon::Info.path()),
            GraphPart::VertexTables | GraphPart::EdgeTables => None,
        }
    }

    /// The raw name "Copy Name" copies.
    pub fn copy_name(&self) -> Option<String> {
        match self {
            GraphPart::Vertex { alias } | GraphPart::Edge { alias } => Some(alias.clone()),
            GraphPart::Property { name } => Some(name.clone()),
            _ => None,
        }
    }
}

/// Id segment encoding shared with the schema tree (`%` then `:`), so graph
/// and element names containing colons cannot break id parsing.
fn id_segment(s: &str) -> String {
    s.replace('%', "%25").replace(':', "%3A")
}

pub fn folder_node(db_node_id: &str, depth: usize) -> TreeNode {
    TreeNode::new(
        format!("{db_node_id}:pgraphs"),
        crate::localization::text("graph.schema_tree.folder"),
        NodeKind::PropertyGraphsFolder,
        depth,
    )
}

fn note_node(folder_id: &str, depth: usize, text: String) -> TreeNode {
    let mut n = TreeNode::new(
        format!("{folder_id}:note"),
        text,
        NodeKind::PropertyGraphPart {
            graph: Arc::new(PropertyGraph::default()),
            part: GraphPart::Note,
        },
        depth,
    );
    n.load_state = LoadState::Loaded;
    n
}

fn loaded(mut n: TreeNode, children: Vec<TreeNode>) -> TreeNode {
    n.children = children;
    n.load_state = LoadState::Loaded;
    n
}

pub fn graph_title(g: &PropertyGraph) -> String {
    match &g.schema {
        Some(s) if !s.is_empty() => format!("{s}.{}", g.name),
        _ => g.name.clone(),
    }
}

/// `Person, Employee` for an element's labels.
fn label_list(labels: &[sqlly_lang::graph::LabelDef]) -> String {
    labels
        .iter()
        .map(|l| l.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// `person → company` for an edge's connections; `any → any` when the edge
/// is unconstrained.
pub fn connection_text(e: &sqlly_lang::graph::EdgeTable) -> String {
    if e.connections.is_empty() {
        return crate::localization::text("graph.schema_tree.any_to_any");
    }
    e.connections
        .iter()
        .map(|c| format!("{} → {}", c.source.vertex, c.destination.vertex))
        .collect::<Vec<_>>()
        .join(", ")
}

fn property_nodes(
    graph: &Arc<PropertyGraph>,
    parent_id: &str,
    depth: usize,
    labels: &[sqlly_lang::graph::LabelDef],
) -> Vec<TreeNode> {
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for p in labels.iter().flat_map(|l| &l.properties) {
        if seen.iter().any(|s| s.eq_ignore_ascii_case(&p.name)) {
            continue;
        }
        seen.push(&p.name);
        let mut n = TreeNode::new(
            format!("{parent_id}:p:{}", id_segment(&p.name)),
            p.name.clone(),
            NodeKind::PropertyGraphPart {
                graph: graph.clone(),
                part: GraphPart::Property {
                    name: p.name.clone(),
                },
            },
            depth,
        );
        n.detail = p.data_type.clone().or_else(|| p.expression.clone());
        n.load_state = LoadState::Loaded;
        out.push(n);
    }
    out
}

/// One preloaded subtree per graph.
pub fn graph_nodes(graphs: Vec<PropertyGraph>, folder_id: &str, depth: usize) -> Vec<TreeNode> {
    graphs
        .into_iter()
        .map(|g| {
            let graph = Arc::new(g);
            let gid = format!(
                "{folder_id}:pg:{}:{}",
                id_segment(graph.schema.as_deref().unwrap_or_default()),
                id_segment(&graph.name)
            );
            let part = |part: GraphPart| NodeKind::PropertyGraphPart {
                graph: graph.clone(),
                part,
            };
            let vertices: Vec<TreeNode> = graph
                .vertex_tables
                .iter()
                .map(|v| {
                    let id = format!("{gid}:v:{}", id_segment(&v.alias));
                    let mut n = TreeNode::new(
                        id.clone(),
                        v.alias.clone(),
                        part(GraphPart::Vertex {
                            alias: v.alias.clone(),
                        }),
                        depth + 2,
                    );
                    n.detail = Some(label_list(&v.labels));
                    let children = property_nodes(&graph, &id, depth + 3, &v.labels);
                    loaded(n, children)
                })
                .collect();
            let edges: Vec<TreeNode> = graph
                .edge_tables
                .iter()
                .map(|e| {
                    let id = format!("{gid}:e:{}", id_segment(&e.alias));
                    let mut n = TreeNode::new(
                        id.clone(),
                        e.alias.clone(),
                        part(GraphPart::Edge {
                            alias: e.alias.clone(),
                        }),
                        depth + 2,
                    );
                    n.detail = Some(format!("{}: {}", label_list(&e.labels), connection_text(e)));
                    let children = property_nodes(&graph, &id, depth + 3, &e.labels);
                    loaded(n, children)
                })
                .collect();
            let mut vfolder = TreeNode::new(
                format!("{gid}:vertices"),
                crate::localization::text("graph.schema_tree.vertex_tables"),
                part(GraphPart::VertexTables),
                depth + 1,
            );
            vfolder.detail = Some(vertices.len().to_string());
            let mut efolder = TreeNode::new(
                format!("{gid}:edges"),
                crate::localization::text("graph.schema_tree.edge_tables"),
                part(GraphPart::EdgeTables),
                depth + 1,
            );
            efolder.detail = Some(edges.len().to_string());
            let mut node = TreeNode::new(
                gid,
                graph_title(&graph),
                NodeKind::PropertyGraph {
                    graph: graph.clone(),
                },
                depth,
            );
            // The short tag: the full engine name squeezed the graph name to a few letters.
            node.detail = graph.dialect.map(|d| d.short_name().to_string());
            loaded(
                node,
                vec![loaded(vfolder, vertices), loaded(efolder, edges)],
            )
        })
        .collect()
}

// ---- context menus -----------------------------------------------------------------

/// The graph actions the explorer offers (routed to `AppView` through
/// `ExplorerMenuAction::Graph`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphAction {
    GenerateFromForeignKeys,
    NewGraph,
    ShowSchemaDiagram,
    EditInDesigner,
    ScriptCreate,
    ScriptDrop,
    /// Graph Statistics on this graph (feature 20).
    Statistics,
    /// Graph Index Advisor on this graph (feature 19).
    IndexAdvisor,
}

fn action(key: &'static str, a: GraphAction, enabled: bool) -> MenuEntry {
    MenuEntry::ActionOwned {
        label: crate::localization::text(key),
        action: ExplorerMenuAction::Graph(a),
        enabled,
    }
}

fn generate_entries(availability: &MenuAvailability) -> Vec<MenuEntry> {
    vec![
        action(
            "graph.schema_tree.menu.generate_from_foreign_keys",
            GraphAction::GenerateFromForeignKeys,
            availability.has_connection,
        ),
        action(
            "graph.schema_tree.menu.new_graph",
            GraphAction::NewGraph,
            availability.has_connection,
        ),
    ]
}

/// Extra entries for a database node's Schema group.
pub fn database_menu_entries(availability: &MenuAvailability) -> Vec<MenuEntry> {
    if shows_graph_folder(availability.db) {
        generate_entries(availability)
    } else {
        Vec::new()
    }
}

/// The menu for graph-related kinds; `None` for every other kind.
pub fn menu_entries(kind: &NodeKind, availability: &MenuAvailability) -> Option<Vec<MenuEntry>> {
    let copy = || MenuEntry::ActionOwned {
        label: crate::localization::text("explorer.menus.copy_name"),
        action: ExplorerMenuAction::CopyName,
        enabled: true,
    };
    let refresh = || MenuEntry::ActionOwned {
        label: crate::localization::text("explorer.menus.refresh"),
        action: ExplorerMenuAction::Refresh,
        enabled: !availability.is_loading,
    };
    Some(match kind {
        NodeKind::PropertyGraphsFolder => {
            let mut entries = generate_entries(availability);
            entries.push(MenuEntry::Separator);
            entries.push(refresh());
            entries
        }
        NodeKind::PropertyGraph { graph } => {
            let dialect = graph.dialect;
            let scriptable = dialect.is_some_and(|d| d != GraphDialect::FalkorDb);
            vec![
                copy(),
                MenuEntry::Separator,
                action(
                    "graph.schema_tree.menu.show_schema_diagram",
                    GraphAction::ShowSchemaDiagram,
                    true,
                ),
                action(
                    "graph.schema_tree.menu.edit_in_designer",
                    GraphAction::EditInDesigner,
                    availability.has_connection && scriptable,
                ),
                MenuEntry::Separator,
                action(
                    "graph.schema_tree.menu.script_create",
                    GraphAction::ScriptCreate,
                    scriptable,
                ),
                action(
                    "graph.schema_tree.menu.script_drop",
                    GraphAction::ScriptDrop,
                    dialect.is_some(),
                ),
                MenuEntry::Separator,
                action(
                    "command_palette.command.graph.stats",
                    GraphAction::Statistics,
                    availability.has_connection && dialect.is_some(),
                ),
                action(
                    "command_palette.command.graph.index_advisor",
                    GraphAction::IndexAdvisor,
                    availability.has_connection && dialect.is_some(),
                ),
            ]
        }
        NodeKind::PropertyGraphPart { part, .. } => {
            if part.copy_name().is_some() {
                vec![copy()]
            } else {
                Vec::new()
            }
        }
        _ => return None,
    })
}

/// Reviewed CREATE / DROP text for a loaded graph (Script as… on its node).
pub fn script_for(graph: &PropertyGraph, drop: bool) -> Result<String, String> {
    let dialect = graph
        .dialect
        .ok_or_else(|| crate::localization::text("graph.capability.reason_not_detected"))?;
    let engine = graph_engine(GraphTarget::Native(dialect));
    let text = if drop {
        engine.drop_graph_ddl(graph)
    } else {
        engine.create_graph_ddl(graph)
    }
    .map_err(|e| e.to_string())?;
    let text = text.trim_end().to_string();
    Ok(if text.ends_with(';') {
        format!("{text}\n")
    } else {
        format!("{text};\n")
    })
}

// ---- host plumbing ---------------------------------------------------------------

/// What the graph schema dialogs ask of `AppView`.
#[derive(Clone)]
pub enum GraphDialogEvent {
    Close,
    Status {
        level: StatusLevel,
        message: String,
    },
    /// Open reviewed SQL in a new editor tab bound to the dialog's own
    /// connection and database.
    ScriptToEditor {
        sql: String,
        profile: Box<ConnectionProfile>,
    },
    /// Hand a graph over to the designer (from the generate review).
    OpenDesigner(Box<crate::graph::designer::DesignerSeed>),
}

/// The one overlay slot `AppView` keeps for the graph schema dialogs.
pub enum GraphOverlay {
    SchemaDiagram(Entity<crate::graph::schema_diagram::GraphSchemaDiagramView>),
    Designer(Entity<crate::graph::designer::GraphDesignerView>),
    Generate(Entity<crate::graph::fk_generate_dialog::FkGenerateDialog>),
}

impl GraphOverlay {
    pub fn element(&self) -> AnyElement {
        match self {
            GraphOverlay::SchemaDiagram(v) => v.clone().into_any_element(),
            GraphOverlay::Designer(v) => v.clone().into_any_element(),
            GraphOverlay::Generate(v) => v.clone().into_any_element(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::model::sample_social_graph;

    fn col(name: &str) -> ResultColumn {
        ResultColumn {
            name: name.to_string(),
            data_type: String::new(),
            nullable: true,
        }
    }

    #[test]
    fn graph_capable_engines_get_the_folder() {
        assert_eq!(
            candidate_dialects(DatabaseType::Postgres),
            vec![GraphDialect::PgPgq, GraphDialect::PgAge]
        );
        assert_eq!(
            candidate_dialects(DatabaseType::SqlServer),
            vec![GraphDialect::SqlServer]
        );
        assert!(shows_graph_folder(DatabaseType::Oracle));
        assert!(shows_graph_folder(DatabaseType::DuckDb));
        assert!(!shows_graph_folder(DatabaseType::MySql));
        assert!(!shows_graph_folder(DatabaseType::Sqlite));
        // Redis browses keys; FalkorDB graphs are not a folder there.
        assert!(!shows_graph_folder(DatabaseType::Redis));
    }

    #[test]
    fn postgres_probes_once_for_both_dialects() {
        let ids: Vec<String> = probe_queries(DatabaseType::Postgres)
            .into_iter()
            .map(|q| q.id)
            .collect();
        assert_eq!(ids, vec!["pg.probe"]);
        assert_eq!(probe_queries(DatabaseType::MySql), Vec::new());
    }

    #[test]
    fn probe_rows_resolve_the_profile() {
        let columns = vec![
            col("server_version"),
            col("server_version_num"),
            col("extensions"),
        ];
        let rows = vec![vec![
            CellValue::String("16.4".into()),
            CellValue::I64(160004),
            CellValue::String("plpgsql, age".into()),
        ]];
        let results = [CatalogResult {
            id: "pg.probe",
            columns: &columns,
            rows: &rows,
        }];
        let facts = parse_probe(&results);
        assert_eq!(facts.server_version.as_deref(), Some("16.4"));
        assert_eq!(facts.extensions, vec!["plpgsql", "age"]);
        let profile = profile_from_facts(DatabaseType::Postgres, &facts);
        assert_eq!(profile.dialects, vec![GraphDialect::PgAge]);

        let facts = ProbeFacts {
            server_version: Some("19.0".into()),
            extensions: Vec::new(),
            has_sql_pgq: None,
        };
        assert_eq!(
            profile_from_facts(DatabaseType::Postgres, &facts).dialects,
            vec![GraphDialect::PgPgq]
        );
        // 19.0 shipped without SQL/PGQ: the catalog check wins.
        let released = ProbeFacts {
            has_sql_pgq: Some(false),
            ..facts.clone()
        };
        assert!(!profile_from_facts(DatabaseType::Postgres, &released).has_native_graph());
        let beta = ProbeFacts {
            server_version: Some("19beta3".into()),
            has_sql_pgq: Some(true),
            ..ProbeFacts::default()
        };
        assert_eq!(
            profile_from_facts(DatabaseType::Postgres, &beta).dialects,
            vec![GraphDialect::PgPgq]
        );
        assert!(
            !profile_from_facts(DatabaseType::Postgres, &ProbeFacts::default()).has_native_graph()
        );
    }

    #[test]
    fn quantifier_support_follows_the_dialects() {
        let beta = profile_from_facts(
            DatabaseType::Postgres,
            &ProbeFacts {
                server_version: Some("19beta3".into()),
                has_sql_pgq: Some(true),
                ..ProbeFacts::default()
            },
        );
        assert!(
            !quantifiers_supported(&beta),
            "PostgreSQL 19 beta rejects quantifiers"
        );
        let age = profile_from_facts(
            DatabaseType::Postgres,
            &ProbeFacts {
                server_version: Some("16.4".into()),
                extensions: vec!["age".into()],
                has_sql_pgq: Some(false),
            },
        );
        assert!(quantifiers_supported(&age));
    }

    #[test]
    fn graph_subtree_lists_elements_labels_and_properties() {
        let mut g = sample_social_graph();
        g.dialect = Some(GraphDialect::PgPgq);
        g.schema = Some("pub:lic".into());
        let nodes = graph_nodes(vec![g], "srv:1:db:x:pgraphs", 3);
        assert_eq!(nodes.len(), 1);
        let root = &nodes[0];
        assert_eq!(root.title, "pub:lic.social");
        assert_eq!(root.id, "srv:1:db:x:pgraphs:pg:pub%3Alic:social");
        assert_eq!(root.detail.as_deref(), Some("SQL/PGQ"));
        assert_eq!(root.load_state, LoadState::Loaded);
        assert_eq!(root.depth, 3);
        let (vertices, edges) = (&root.children[0], &root.children[1]);
        assert_eq!(vertices.detail.as_deref(), Some("4"));
        assert_eq!(vertices.depth, 4);
        let person = &vertices.children[0];
        assert_eq!(person.title, "person");
        assert_eq!(person.detail.as_deref(), Some("Person"));
        assert_eq!(
            person
                .children
                .iter()
                .map(|c| c.title.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "name", "age"]
        );
        assert_eq!(person.children[0].depth, 6);
        let knows = &edges.children[0];
        assert_eq!(knows.detail.as_deref(), Some("Knows: person → person"));
        assert!(matches!(
            &knows.kind,
            NodeKind::PropertyGraphPart { part: GraphPart::Edge { alias }, .. } if alias == "knows"
        ));
    }

    #[test]
    fn graph_menus_offer_diagram_designer_and_scripts() {
        let availability = MenuAvailability {
            has_connection: true,
            db: DatabaseType::Postgres,
            ..MenuAvailability::default()
        };
        let actions = |entries: Vec<MenuEntry>| -> Vec<ExplorerMenuAction> {
            entries
                .into_iter()
                .filter_map(|e| match e {
                    MenuEntry::ActionOwned { action, .. } | MenuEntry::Action { action, .. } => {
                        Some(action)
                    }
                    _ => None,
                })
                .collect()
        };
        let mut g = sample_social_graph();
        g.dialect = Some(GraphDialect::PgPgq);
        let kind = NodeKind::PropertyGraph { graph: Arc::new(g) };
        let got = actions(menu_entries(&kind, &availability).unwrap());
        for a in [
            GraphAction::ShowSchemaDiagram,
            GraphAction::EditInDesigner,
            GraphAction::ScriptCreate,
            GraphAction::ScriptDrop,
        ] {
            assert!(got.contains(&ExplorerMenuAction::Graph(a)), "{a:?}");
        }
        let folder = actions(menu_entries(&NodeKind::PropertyGraphsFolder, &availability).unwrap());
        assert!(folder.contains(&ExplorerMenuAction::Graph(
            GraphAction::GenerateFromForeignKeys
        )));
        assert!(folder.contains(&ExplorerMenuAction::Refresh));
        assert_eq!(database_menu_entries(&availability).len(), 2);
        let mysql = MenuAvailability {
            db: DatabaseType::MySql,
            ..availability.clone()
        };
        assert!(database_menu_entries(&mysql).is_empty());
        assert!(menu_entries(&NodeKind::TablesFolder, &availability).is_none());
    }

    #[test]
    fn scripts_for_loaded_graphs() {
        let mut g = sample_social_graph();
        assert!(script_for(&g, false).is_err());
        g.dialect = Some(GraphDialect::PgPgq);
        let create = script_for(&g, false).unwrap();
        assert!(create.starts_with("CREATE PROPERTY GRAPH social"));
        assert!(create.ends_with(";\n"));
        assert_eq!(
            script_for(&g, true).unwrap(),
            "DROP PROPERTY GRAPH social;\n"
        );
    }
}

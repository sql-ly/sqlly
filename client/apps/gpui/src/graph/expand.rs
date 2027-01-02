//! Expand on double-click (feature 11), the execution half.
//!
//! Double-clicking a node builds an `ExpandRequest`
//! (`sqlly_intel::graph::view::expand`), asks the connection's graph engine
//! for its expand queries (`GraphSqlGen::expand_queries`), runs them
//! read-only through the connection's normal query executor, and turns the
//! rows into graphs with the generated bindings. The caller merges them
//! with `merge_expansion`. Relational targets need the graph's definition,
//! loaded once per connection and graph from the engine's catalog queries.
//!
//! Everything here is async and off the UI thread.

use std::cell::RefCell;
use std::collections::HashMap;

use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_intel::graph::view::expand::pick_graph;
use sqlly_intel::graph::{
    CatalogResult, ExpandRequest, GraphResult, GraphTarget, extract_graph, graph_engine,
};
use sqlly_lang::graph::{GraphDialect, PropertyGraph};
use sqlly_services::Services;
use sqlly_services::query::QueryEvent;

/// Rows a catalog query may return before reading stops.
const CATALOG_ROW_CAP: usize = 50_000;

#[derive(Debug, Clone, Default)]
pub struct Rows {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

/// The profile graph queries run under: the connection's own, made
/// read-only (SELECT-only gate) for SQL engines. FalkorDB commands are not
/// SQL, and Apache AGE needs a `SET search_path` first (see
/// [`session_prelude`]), so those two run under the connection's own
/// settings; their generated queries only read (`MATCH … RETURN`).
fn query_profile(profile: &ConnectionProfile, target: GraphTarget) -> ConnectionProfile {
    let mut p = profile.clone();
    if !matches!(
        target,
        GraphTarget::Native(GraphDialect::FalkorDb | GraphDialect::PgAge)
    ) {
        p.block_all_but_select = true;
    }
    p
}

/// Warm-connection lane for graph queries, so the AGE prelude never changes
/// the search path of the connection a query tab uses.
const GRAPH_SESSION: &str = "sqlly-graph-view";

/// Statements to run before a generated query. AGE's `cypher()` rewrites to
/// SQL that resolves `graphid` operators through the search path, so
/// `ag_catalog` must be on it even when every name is qualified.
fn session_prelude(target: GraphTarget) -> &'static str {
    match target {
        GraphTarget::Native(GraphDialect::PgAge) => {
            "SET search_path = ag_catalog, \"$user\", public;\n"
        }
        _ => "",
    }
}

/// Run a statement (after the target's prelude) and collect up to
/// `max_rows` rows of the last result set that has columns.
pub async fn run_rows(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    max_rows: usize,
) -> Result<Rows, String> {
    let handle = services
        .queries
        .execute_full_values(profile, Some(GRAPH_SESSION), sql, 256)
        .await
        .map_err(|e| e.to_string())?;
    let task_id = handle.task_id.clone();
    let mut events = handle.events;
    let mut out = Rows::default();
    let mut current: Option<usize> = None;
    loop {
        match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
            QueryEvent::ResultSet { index, columns } if !columns.is_empty() => {
                current = Some(index);
                out = Rows {
                    columns,
                    rows: Vec::new(),
                };
            }
            QueryEvent::Rows { index, rows } if Some(index) == current => {
                let room = max_rows.saturating_sub(out.rows.len());
                let full = rows.len() >= room;
                out.rows.extend(rows.into_iter().take(room));
                if full {
                    let _ = services.queries.cancel(&task_id).await;
                    break;
                }
            }
            QueryEvent::Error { message } => return Err(message),
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => return Err(sqlly_services::query::STOPPED_EARLY.to_string()),
            _ => {}
        }
    }
    Ok(out)
}

type ModelKey = (String, GraphTarget, Option<String>);

thread_local! {
    /// Loaded graph definitions by (connection, target, graph name), so a
    /// second graph view on the same connection does not reload the catalog.
    static MODELS: RefCell<HashMap<ModelKey, Option<PropertyGraph>>> = RefCell::new(HashMap::new());
}

fn cache_key(profile: &ConnectionProfile, target: GraphTarget, name: Option<&str>) -> ModelKey {
    (
        format!(
            "{}|{}",
            profile.id.0,
            profile.database.as_deref().unwrap_or("")
        ),
        target,
        name.map(str::to_lowercase),
    )
}

/// A definition loaded earlier (UI thread only). `Some(None)` means the
/// catalog was read and has no such graph.
pub fn cached_model(
    profile: &ConnectionProfile,
    target: GraphTarget,
    name: Option<&str>,
) -> Option<Option<PropertyGraph>> {
    MODELS.with(|m| m.borrow().get(&cache_key(profile, target, name)).cloned())
}

pub fn remember_model(
    profile: &ConnectionProfile,
    target: GraphTarget,
    name: Option<&str>,
    model: Option<PropertyGraph>,
) {
    MODELS.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > 64 {
            m.clear();
        }
        m.insert(cache_key(profile, target, name), model);
    });
}

/// Whether the target has catalog queries at all (relational targets and
/// engines whose catalog is not implemented yet have none).
pub fn has_catalog(target: GraphTarget) -> bool {
    !graph_engine(target).list_graphs_queries().is_empty()
}

/// Read the graph named `name` (or the only graph) from the catalog.
pub async fn load_model(
    services: Services,
    profile: ConnectionProfile,
    target: GraphTarget,
    name: Option<String>,
) -> Result<Option<PropertyGraph>, String> {
    let engine = graph_engine(target);
    let profile = query_profile(&profile, target);
    let mut results: Vec<(String, Rows)> = Vec::new();
    for q in engine.list_graphs_queries() {
        let rows = run_rows(&services, &profile, &q.text, CATALOG_ROW_CAP).await?;
        results.push((q.id, rows));
    }
    if results.is_empty() {
        return Ok(None);
    }
    let views: Vec<CatalogResult<'_>> = results
        .iter()
        .map(|(id, r)| CatalogResult {
            id,
            columns: &r.columns,
            rows: &r.rows,
        })
        .collect();
    let graphs = engine.parse_graphs(&views).map_err(|e| e.to_string())?;
    Ok(pick_graph(graphs, name.as_deref()))
}

/// Run the expand queries for `req` and read each result as a graph, with
/// its row count. Fails only when every query failed.
pub async fn run_expand(
    services: Services,
    profile: ConnectionProfile,
    target: GraphTarget,
    model: PropertyGraph,
    req: ExpandRequest,
) -> Result<Vec<(GraphResult, usize)>, String> {
    let queries = graph_engine(target)
        .expand_queries(&model, &req)
        .map_err(|e| e.to_string())?;
    let profile = query_profile(&profile, target);
    let mut parts = Vec::new();
    let mut first_error = None;
    for q in queries {
        let sql = format!("{}{}", session_prelude(target), q.sql);
        match run_rows(&services, &profile, &sql, req.limit.max(1) as usize).await {
            Ok(rows) => {
                let n = rows.rows.len();
                parts.push((extract_graph(&rows.columns, &rows.rows, &q.bindings), n));
            }
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }
    match (parts.is_empty(), first_error) {
        (true, Some(e)) => Err(e),
        _ => Ok(parts),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};
    use sqlly_lang::sqlmodel::Dialect;

    fn profile() -> ConnectionProfile {
        ConnectionProfile::sql_login(
            "graph",
            "localhost",
            "sa",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".to_string(),
            },
        )
    }

    #[test]
    fn graph_queries_are_read_only_except_falkordb_and_age() {
        let profile = profile();
        assert!(
            query_profile(&profile, GraphTarget::Native(GraphDialect::PgPgq)).block_all_but_select
        );
        assert!(
            !query_profile(&profile, GraphTarget::Native(GraphDialect::PgAge)).block_all_but_select
        );
        assert!(session_prelude(GraphTarget::Native(GraphDialect::PgAge)).contains("ag_catalog"));
        assert!(session_prelude(GraphTarget::Native(GraphDialect::SqlServer)).is_empty());
        assert!(
            query_profile(&profile, GraphTarget::Relational(Dialect::MySql)).block_all_but_select
        );
        assert_eq!(
            query_profile(&profile, GraphTarget::Native(GraphDialect::FalkorDb))
                .block_all_but_select,
            profile.block_all_but_select
        );
    }

    #[test]
    fn model_cache_is_per_connection_and_graph() {
        let profile = profile();
        let t = GraphTarget::Native(GraphDialect::SqlServer);
        assert!(cached_model(&profile, t, Some("graph")).is_none());
        remember_model(&profile, t, Some("Graph"), None);
        assert_eq!(cached_model(&profile, t, Some("graph")), Some(None));
        assert!(cached_model(&profile, t, Some("other")).is_none());
    }

    #[test]
    fn catalog_presence_follows_the_engine() {
        assert!(has_catalog(GraphTarget::Native(GraphDialect::SqlServer)));
        assert!(!has_catalog(GraphTarget::Relational(Dialect::MySql)));
    }
}

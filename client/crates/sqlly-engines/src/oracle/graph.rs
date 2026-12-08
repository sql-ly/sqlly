//! Native Oracle 23ai/26ai SQL/PGQ graph support (feature 17 engine slice).
//!
//! The pure catalog/SQL contract lives in
//! `sqlly_intel::graph::engines::oracle_pgq`; this module runs it over an
//! open [`OracleClient`]: the connect-time probe, the property-graph
//! catalog (schema tree, IntelliSense), expand (double-click in the graph
//! view), stats, index advice and the foreign-key draft. Nothing here runs
//! DDL: drafts and index advice come back as text for the user to review.
//! Owner: see `docs/graph/ownership.md`.

use super::{OracleClient, query_rows_on_client};
use sqlly_core::{MaterializedResultSet, StudioError, StudioResult};
use sqlly_intel::graph::engines::oracle_pgq::{self, OraclePgqGraph, OracleProbe, fk, results};
use sqlly_intel::graph::{
    CatalogQuery, CatalogResult, ExistingIndex, ExpandRequest, GraphCatalog, GraphResult,
    GraphSqlGen, IndexAdvice, StatsQuery, extract_graph,
};
use sqlly_lang::graph::{GraphEngineProfile, GraphProbe, PropertyGraph, resolve_graph_profile};
use sqlly_lang::sqlmodel::DatabaseType;

/// One catalog query's answer.
#[derive(Debug, Clone)]
pub struct CatalogAnswer {
    pub id: String,
    pub set: MaterializedResultSet,
}

/// Borrow answers as the `CatalogResult`s the pure parsers read.
pub fn as_catalog_results(answers: &[CatalogAnswer]) -> Vec<CatalogResult<'_>> {
    answers
        .iter()
        .map(|a| CatalogResult {
            id: &a.id,
            columns: &a.set.columns,
            rows: &a.set.rows,
        })
        .collect()
}

async fn first_set(client: &OracleClient, sql: &str) -> StudioResult<MaterializedResultSet> {
    query_rows_on_client(client, sql, &[])
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| StudioError::QueryExecution(format!("no result set for: {sql}")))
}

/// Run catalog queries in order; the first failure ends the batch.
pub async fn run_catalog_queries(
    client: &OracleClient,
    queries: &[CatalogQuery],
) -> StudioResult<Vec<CatalogAnswer>> {
    let mut out = Vec::with_capacity(queries.len());
    for q in queries {
        out.push(CatalogAnswer {
            id: q.id.clone(),
            set: first_set(client, &q.text).await?,
        });
    }
    Ok(out)
}

/// The connect-time probe: version and privilege, plus the resolved
/// profile that gates every graph surface.
pub async fn probe(
    client: &OracleClient,
    db: DatabaseType,
) -> StudioResult<(OracleProbe, GraphEngineProfile)> {
    let answers = run_catalog_queries(client, &OraclePgqGraph.probe_queries()).await?;
    let probe = oracle_pgq::parse_probe(&as_catalog_results(&answers));
    let profile = resolve_graph_profile(
        db,
        &GraphProbe {
            server_version: probe.server_version.as_deref(),
            extensions: &[],
        },
    );
    Ok((probe, profile))
}

/// Property graphs owned by `owner` (the session's current schema when
/// `None`). Callers gate on the probe: the views do not exist before 23ai.
pub async fn load_graphs(
    client: &OracleClient,
    owner: Option<&str>,
) -> StudioResult<Vec<PropertyGraph>> {
    let answers =
        run_catalog_queries(client, &oracle_pgq::list_graphs_queries_for_owner(owner)).await?;
    OraclePgqGraph
        .parse_graphs(&as_catalog_results(&answers))
        .map_err(|e| StudioError::QueryExecution(e.to_string()))
}

/// Indexes on the graph's element tables.
pub async fn existing_indexes(
    client: &OracleClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<ExistingIndex>> {
    let answers = run_catalog_queries(
        client,
        &[oracle_pgq::catalog::existing_indexes_query(graph)],
    )
    .await?;
    Ok(oracle_pgq::catalog::parse_existing_indexes(
        &as_catalog_results(&answers),
    ))
}

/// Index advice against the indexes that exist now (feature 19).
pub async fn index_advice(
    client: &OracleClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<IndexAdvice>> {
    let existing = existing_indexes(client, graph).await?;
    Ok(OraclePgqGraph.index_advice(graph, &existing))
}

/// Run every stats query (feature 20).
pub async fn stats(
    client: &OracleClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<(StatsQuery, MaterializedResultSet)>> {
    let mut out = Vec::new();
    for q in OraclePgqGraph.stats_queries(graph) {
        let set = first_set(client, &q.sql).await?;
        out.push((q, set));
    }
    Ok(out)
}

/// Neighbours of one vertex as a graph to merge into the view (feature 11).
pub async fn expand(
    client: &OracleClient,
    graph: &PropertyGraph,
    req: &ExpandRequest,
) -> StudioResult<GraphResult> {
    let queries = OraclePgqGraph
        .expand_queries(graph, req)
        .map_err(|e| StudioError::QueryExecution(e.to_string()))?;
    let mut out = GraphResult::default();
    let mut offset = 0;
    for q in queries {
        let set = first_set(client, &q.sql).await?;
        let part = extract_graph(&set.columns, &set.rows, &q.bindings);
        out.merge(part, offset);
        offset += set.rows.len();
    }
    Ok(out)
}

/// Run a `GRAPH_TABLE` query with element-id columns added and return the
/// result set plus its graph (feature 10). Queries without a `GRAPH_TABLE`
/// … `COLUMNS` run unchanged and yield an empty graph.
pub async fn graph_table_as_graph(
    client: &OracleClient,
    sql: &str,
    graph: Option<&PropertyGraph>,
) -> StudioResult<(MaterializedResultSet, GraphResult)> {
    let rewritten = results::with_element_ids(sql);
    let text = rewritten.as_deref().unwrap_or(sql);
    let set = first_set(client, text).await?;
    let call = sqlly_lang::graph::locate::find_graph_table_calls(text)
        .into_iter()
        .next();
    let graph_result = match call {
        Some(call) => results::extract_graph(&set.columns, &set.rows, &call.pattern.pattern, graph),
        None => GraphResult::default(),
    };
    Ok((set, graph_result))
}

/// Draft a property graph from `owner`'s foreign keys (feature 7). Returns
/// the model and its `CREATE PROPERTY GRAPH` text; nothing is executed.
pub async fn draft_from_foreign_keys(
    client: &OracleClient,
    owner: Option<&str>,
    graph_name: &str,
    tables: &[String],
) -> StudioResult<(PropertyGraph, String)> {
    let answers = run_catalog_queries(client, &fk::fk_catalog_queries(owner)).await?;
    let cat = fk::parse_fk_catalog(&as_catalog_results(&answers));
    let graph = fk::draft_graph(&cat, owner, graph_name, tables);
    let ddl = OraclePgqGraph
        .create_graph_ddl(&graph)
        .map_err(|e| StudioError::QueryExecution(e.to_string()))?;
    Ok((graph, ddl))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{CellValue, ResultColumn};

    #[test]
    fn answers_borrow_as_catalog_results() {
        let answers = vec![CatalogAnswer {
            id: oracle_pgq::catalog::PROBE_QUERY_ID.to_string(),
            set: MaterializedResultSet {
                columns: vec![ResultColumn {
                    name: "SERVER_VERSION".into(),
                    data_type: "varchar2(160)".into(),
                    nullable: true,
                }],
                rows: vec![vec![CellValue::String("23.26.4.0.0".into())]],
            },
        }];
        let results = as_catalog_results(&answers);
        let probe = oracle_pgq::parse_probe(&results);
        assert_eq!(probe.major, Some(23));
        assert!(!probe.can_create_graph);
    }
}

//! PostgreSQL SQL/PGQ over a live connection: run the probe and catalog
//! queries from `sqlly_intel::graph::engines::pg_pgq` through a [`PgClient`]
//! and hand the rows to its pure parsers.
//!
//! Every query goes through the simple-query protocol, so every cell
//! arrives as text (`json`, `"char"`, `name` and arrays included) and the
//! column list is known even when a catalog query returns no rows.

use crate::pg::{PgClient, to_query_error};
use sqlly_core::{CellValue, MaterializedResultSet, ResultColumn, StudioError, StudioResult};
use sqlly_intel::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalog};
use sqlly_intel::graph::engines::pg_pgq::explain::{PgqPlanMapping, map_plan};
use sqlly_intel::graph::engines::pg_pgq::{
    PgPgqGraph, PgServerProbe, existing_indexes_query, parse_existing_indexes,
    parse_postgres_probe, postgres_probe_query, resolve_postgres_graph_profile,
};
use sqlly_intel::graph::sqlgen::ExistingIndex;
use sqlly_intel::plans::parse_pg_explain_json;
use sqlly_lang::graph::locate::find_graph_table_calls;
use sqlly_lang::graph::{GraphEngineProfile, PropertyGraph};
use sqlly_lang::sqlmodel::DatabaseType;

use tokio_postgres::SimpleQueryMessage;

/// Run one statement with the simple-query protocol; every cell is text.
pub async fn simple_rows(client: &PgClient, sql: &str) -> StudioResult<MaterializedResultSet> {
    let messages = client
        .client
        .simple_query(sql)
        .await
        .map_err(to_query_error)?;
    let mut out = MaterializedResultSet::default();
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(cols) => {
                out.columns = describe(&cols);
            }
            SimpleQueryMessage::Row(row) => {
                if out.columns.is_empty() {
                    out.columns = describe(row.columns());
                }
                out.rows.push(
                    (0..row.len())
                        .map(|i| match row.get(i) {
                            Some(s) => CellValue::String(s.to_string()),
                            None => CellValue::Null,
                        })
                        .collect(),
                );
            }
            _ => {}
        }
    }
    Ok(out)
}

fn describe(cols: &[tokio_postgres::SimpleColumn]) -> Vec<ResultColumn> {
    cols.iter()
        .map(|c| ResultColumn {
            name: c.name().to_string(),
            data_type: "text".to_string(),
            nullable: true,
        })
        .collect()
}

/// Run catalog queries in order; results pair with the query ids.
pub async fn run_catalog_queries(
    client: &PgClient,
    queries: &[CatalogQuery],
) -> StudioResult<Vec<(String, MaterializedResultSet)>> {
    let mut out = Vec::with_capacity(queries.len());
    for q in queries {
        out.push((q.id.clone(), simple_rows(client, &q.text).await?));
    }
    Ok(out)
}

fn as_results(sets: &[(String, MaterializedResultSet)]) -> Vec<CatalogResult<'_>> {
    sets.iter()
        .map(|(id, set)| CatalogResult {
            id,
            columns: &set.columns,
            rows: &set.rows,
        })
        .collect()
}

fn catalog_error(e: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecution(format!("property graph catalog: {e}"))
}

/// Probe the server and resolve what it can do with graphs. A server
/// without the SQL/PGQ catalogs (including PostgreSQL 19.0) resolves to the
/// recursive-CTE fallback.
pub async fn probe_profile(
    client: &PgClient,
    db: DatabaseType,
) -> StudioResult<(PgServerProbe, GraphEngineProfile)> {
    let sets = run_catalog_queries(client, &[postgres_probe_query()]).await?;
    let probe = parse_postgres_probe(&as_results(&sets)).map_err(catalog_error)?;
    let profile = resolve_postgres_graph_profile(db, &probe);
    Ok((probe, profile))
}

/// Every property graph in the database (call only when the probe found
/// SQL/PGQ; the catalog tables do not exist otherwise).
pub async fn load_graphs(client: &PgClient) -> StudioResult<Vec<PropertyGraph>> {
    let sets = run_catalog_queries(client, &PgPgqGraph.list_graphs_queries()).await?;
    PgPgqGraph
        .parse_graphs(&as_results(&sets))
        .map_err(catalog_error)
}

/// Indexes on the graph's tables, for the index advisor.
pub async fn existing_indexes(
    client: &PgClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<ExistingIndex>> {
    let Some(q) = existing_indexes_query(graph) else {
        return Ok(Vec::new());
    };
    let sets = run_catalog_queries(client, &[q]).await?;
    parse_existing_indexes(graph, &as_results(&sets)).map_err(catalog_error)
}

/// `EXPLAIN (FORMAT JSON[, ANALYZE])` of a statement holding one
/// `GRAPH_TABLE` call, mapped back to its pattern. `analyze` runs the
/// statement; the caller decides whether that is safe. `None` when the
/// statement has no `GRAPH_TABLE`.
pub async fn explain_graph_query(
    client: &PgClient,
    sql: &str,
    graph: &PropertyGraph,
    analyze: bool,
) -> StudioResult<Option<PgqPlanMapping>> {
    let Some(call) = find_graph_table_calls(sql).into_iter().next() else {
        return Ok(None);
    };
    let options = if analyze {
        "FORMAT JSON, ANALYZE"
    } else {
        "FORMAT JSON"
    };
    let body = sql.trim().trim_end_matches(';');
    let set = simple_rows(client, &format!("EXPLAIN ({options}) {body}")).await?;
    let doc: String = set
        .rows
        .iter()
        .filter_map(|r| match r.first() {
            Some(CellValue::String(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let plan = parse_pg_explain_json(&doc).map_err(catalog_error)?;
    Ok(Some(map_plan(&plan, &call.pattern.pattern, graph)))
}

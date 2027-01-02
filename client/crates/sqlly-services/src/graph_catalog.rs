//! Property-graph probe and catalog loading through the [`QueryExecutor`]
//! port, so every route (direct, relay, browser) can detect graph support
//! and list graphs with the pure queries/parsers in
//! `sqlly_intel::graph`.
//!
//! - [`run_catalog_queries`] runs any engine's [`CatalogQuery`]s and returns
//!   their first result sets, for [`as_catalog_results`] to hand to
//!   `GraphCatalog::parse_graphs`.
//! - [`probe_graph_profile`] resolves a connection's
//!   [`GraphEngineProfile`]. PostgreSQL-family servers are probed (version,
//!   extensions, and whether the SQL/PGQ catalogs exist: PostgreSQL 19.0
//!   ships without them); other engines return `None` here until their
//!   engine slice adds a probe.
//! - [`load_property_graphs`] lists the graphs for a [`GraphTarget`].

use sqlly_core::{
    CellValue, ConnectionProfile, MaterializedResultSet, ResultColumn, StudioError, StudioResult,
};
use sqlly_intel::graph::engines::pg_pgq::{
    is_postgres_server, parse_postgres_probe, postgres_probe_query, resolve_postgres_graph_profile,
};
use sqlly_intel::graph::{CatalogQuery, CatalogResult, GraphTarget, graph_engine};
use sqlly_lang::graph::{GraphEngineProfile, PropertyGraph};
#[cfg(test)]
use sqlly_lang::sqlmodel::Dialect;

use crate::query::{QueryEvent, QueryExecutor};

/// Run one read-only catalog query; returns its first result set.
pub async fn run_catalog_query(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    query: &CatalogQuery,
) -> StudioResult<MaterializedResultSet> {
    let sql = sqlly_intel::query::safety::apply_connection_policy_for(profile, &query.text)?;
    let handle = queries.execute(profile, &sql, 256).await?;
    let mut events = handle.events;
    let mut columns: Vec<ResultColumn> = Vec::new();
    let mut rows: Vec<Vec<CellValue>> = Vec::new();
    loop {
        match events.recv().await.unwrap_or(QueryEvent::Cancelled) {
            QueryEvent::ResultSet {
                index: 0,
                columns: c,
            } => columns = c,
            QueryEvent::Rows { index: 0, rows: r } => rows.extend(r),
            QueryEvent::Error { message } => return Err(StudioError::QueryExecution(message)),
            QueryEvent::Completed { .. } => break,
            QueryEvent::Cancelled => {
                return Err(StudioError::Connection(crate::query::STOPPED_EARLY.into()));
            }
            _ => {}
        }
    }
    Ok(MaterializedResultSet { columns, rows })
}

/// Run catalog queries in order, pairing each result with its query id.
pub async fn run_catalog_queries(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    catalog: &[CatalogQuery],
) -> StudioResult<Vec<(String, MaterializedResultSet)>> {
    let mut out = Vec::with_capacity(catalog.len());
    for q in catalog {
        out.push((q.id.clone(), run_catalog_query(queries, profile, q).await?));
    }
    Ok(out)
}

/// Borrow [`run_catalog_queries`]' output as parser input.
pub fn as_catalog_results(sets: &[(String, MaterializedResultSet)]) -> Vec<CatalogResult<'_>> {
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

/// What the connected server can do with graphs, or `None` when this
/// engine family has no probe here yet.
pub async fn probe_graph_profile(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
) -> StudioResult<Option<GraphEngineProfile>> {
    let db = profile.database_type;
    if !is_postgres_server(db) {
        return Ok(None);
    }
    let sets = run_catalog_queries(queries, profile, &[postgres_probe_query()]).await?;
    let probe = parse_postgres_probe(&as_catalog_results(&sets)).map_err(catalog_error)?;
    Ok(Some(resolve_postgres_graph_profile(db, &probe)))
}

/// Every property graph `target` can see on this connection.
pub async fn load_property_graphs(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    target: GraphTarget,
) -> StudioResult<Vec<PropertyGraph>> {
    let engine = graph_engine(target);
    let catalog = engine.list_graphs_queries();
    if catalog.is_empty() {
        return Ok(Vec::new());
    }
    let sets = run_catalog_queries(queries, profile, &catalog).await?;
    engine
        .parse_graphs(&as_catalog_results(&sets))
        .map_err(catalog_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use sqlly_core::{SecretProvider, SecretRef};
    use sqlly_lang::graph::GraphDialect;
    use sqlly_lang::sqlmodel::DatabaseType;
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    type Response = Result<(Vec<&'static str>, Vec<Vec<&'static str>>), String>;

    /// Answers each query with the next canned (columns, rows) or error.
    struct Canned {
        executed: Mutex<Vec<String>>,
        responses: Mutex<Vec<Response>>,
    }

    #[async_trait]
    impl QueryExecutor for Canned {
        async fn execute(
            &self,
            _profile: &ConnectionProfile,
            sql: &str,
            _row_buffer: usize,
        ) -> StudioResult<crate::query::QueryHandle> {
            self.executed.lock().unwrap().push(sql.to_string());
            let response = self.responses.lock().unwrap().remove(0);
            let (tx, rx) = mpsc::channel(8);
            tokio::spawn(async move {
                match response {
                    Ok((cols, rows)) => {
                        let columns = cols
                            .iter()
                            .map(|c| ResultColumn {
                                name: c.to_string(),
                                data_type: "text".into(),
                                nullable: true,
                            })
                            .collect();
                        let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
                        let rows = rows
                            .into_iter()
                            .map(|r| {
                                r.into_iter()
                                    .map(|c| {
                                        if c.is_empty() {
                                            CellValue::Null
                                        } else {
                                            CellValue::String(c.to_string())
                                        }
                                    })
                                    .collect()
                            })
                            .collect();
                        let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
                        let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                    }
                    Err(message) => {
                        let _ = tx.send(QueryEvent::Error { message }).await;
                    }
                }
            });
            Ok(crate::query::QueryHandle {
                task_id: "graph-catalog-test".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    fn canned(responses: Vec<Response>) -> Canned {
        Canned {
            executed: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
        }
    }

    fn profile(db: DatabaseType) -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "graph-catalog-test",
            "localhost",
            "postgres",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        p.database_type = db;
        p
    }

    const PROBE_COLS: [&str; 4] = [
        "server_version",
        "server_version_num",
        "extensions",
        "has_sql_pgq",
    ];

    #[tokio::test]
    async fn postgres_with_catalogs_resolves_to_sql_pgq() {
        let q = canned(vec![Ok((
            PROBE_COLS.to_vec(),
            vec![vec!["19beta3", "190000", "plpgsql", "t"]],
        ))]);
        let p = probe_graph_profile(&q, &profile(DatabaseType::Postgres))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.primary(), Some(GraphDialect::PgPgq));
        assert!(q.executed.lock().unwrap()[0].contains("has_sql_pgq"));
    }

    #[tokio::test]
    async fn postgres_19_release_without_catalogs_falls_back() {
        let q = canned(vec![Ok((
            PROBE_COLS.to_vec(),
            vec![vec!["19.0", "190000", "plpgsql", "f"]],
        ))]);
        let p = probe_graph_profile(&q, &profile(DatabaseType::Postgres))
            .await
            .unwrap()
            .unwrap();
        assert!(p.dialects.is_empty());
        assert!(p.cte_fallback);
    }

    #[tokio::test]
    async fn other_engines_are_not_probed_here() {
        let q = canned(vec![]);
        assert!(
            probe_graph_profile(&q, &profile(DatabaseType::MySql))
                .await
                .unwrap()
                .is_none()
        );
        // CockroachDB speaks the wire protocol but is not PostgreSQL.
        assert!(
            probe_graph_profile(&q, &profile(DatabaseType::CockroachDb))
                .await
                .unwrap()
                .is_none()
        );
        assert!(q.executed.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn graphs_load_through_the_port_and_errors_surface() {
        let q = canned(vec![
            Ok((
                vec![
                    "graph_schema",
                    "graph_name",
                    "alias",
                    "kind",
                    "table_schema",
                    "table_name",
                    "key_columns",
                    "source_vertex",
                    "source_key",
                    "source_ref",
                    "destination_vertex",
                    "destination_key",
                    "destination_ref",
                ],
                vec![
                    vec![
                        "public", "g", "person", "v", "public", "person", "[\"id\"]", "", "[]",
                        "[]", "", "[]", "[]",
                    ],
                    vec![
                        "public", "g", "knows", "e", "public", "knows", "[\"id\"]", "person",
                        "[\"a\"]", "[\"id\"]", "person", "[\"b\"]", "[\"id\"]",
                    ],
                ],
            )),
            Ok((
                vec![
                    "graph_schema",
                    "graph_name",
                    "alias",
                    "label",
                    "property",
                    "expression",
                    "data_type",
                ],
                vec![
                    vec!["public", "g", "person", "Person", "id", "", "integer"],
                    vec!["public", "g", "knows", "Knows", "", "", ""],
                ],
            )),
        ]);
        let graphs = load_property_graphs(
            &q,
            &profile(DatabaseType::Postgres),
            GraphTarget::Native(GraphDialect::PgPgq),
        )
        .await
        .unwrap();
        assert_eq!(graphs.len(), 1);
        assert_eq!(
            graphs[0].edge_labels_between(Some("Person"), Some("Person")),
            vec!["Knows"]
        );

        let q = canned(vec![Err(
            "permission denied for table pg_propgraph_element".into(),
        )]);
        let err = load_property_graphs(
            &q,
            &profile(DatabaseType::Postgres),
            GraphTarget::Native(GraphDialect::PgPgq),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:?}").contains("permission denied"));

        // Relational targets have no catalog: nothing runs.
        let q = canned(vec![]);
        assert!(
            load_property_graphs(
                &q,
                &profile(DatabaseType::MySql),
                GraphTarget::Relational(Dialect::MySql)
            )
            .await
            .unwrap()
            .is_empty()
        );
    }
}

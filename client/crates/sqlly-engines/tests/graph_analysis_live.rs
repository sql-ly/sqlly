//! Live tests for the graph analysis slice (features 18, 19, 20): plan hop
//! annotations, the edge-table index advisor and the stats aggregator, run
//! against real servers. Opt-in: every test skips silently unless its
//! variable is set, so a plain `cargo test` never touches a server.
//!
//! - `SQLLY_GRAPH_PG_URL=postgres://user:password@host:port/database`:
//!   a PostgreSQL server. The relational test needs nothing installed; the
//!   AGE test skips unless the `age` extension is available (the
//!   `apache/age` image has it).
//! - `SQLLY_GRAPH_SQLSERVER_URL=sqlserver://user:password@host:port/database`:
//!   SQL Server 2017 or later (node/edge tables).
//!
//! Each test creates its own objects (schema `sqlly_graph_analysis`, AGE
//! graph `sqlly_graph_analysis`, tables `gx_person`/`gx_knows`), drops them
//! first so runs are repeatable, and drops them again at the end.
//!
//! `cargo test -p sqlly-engines --test graph_analysis_live -- --nocapture`

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_intel::graph::catalog::CatalogResult;
use sqlly_intel::graph::index_advisor::{
    AdvisorInput, EXISTING_INDEXES_QUERY_ID, advise, existing_indexes_query, parse_existing_indexes,
};
use sqlly_intel::graph::plan_annotations::{PatternSource, annotate_statement};
use sqlly_intel::graph::stats::{StatsInsight, StatsResult, StatsRows, aggregate_stats};
use sqlly_intel::graph::{GraphSqlGen, GraphTarget, IndexReason, graph_engine};
use sqlly_intel::plans::{PlanDialect, parse_captured_plan};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyGraph, TableRef,
    VertexTable,
};
use sqlly_lang::sqlmodel::Dialect;

/// `%XX` escapes in a URL's user or password (`SqllyGraph%232026`).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `scheme://user:password@host:port/database` → profile.
fn profile_from_url(url: &str, db: DatabaseType, default_port: u16) -> ConnectionProfile {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let (auth, hostpart) = rest.rsplit_once('@').expect("URL needs user@host");
    let (user, password) = auth.split_once(':').unwrap_or((auth, ""));
    let (user, password) = (percent_decode(user), percent_decode(password));
    let (hostport, database) = hostpart.split_once('/').unwrap_or((hostpart, ""));
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().expect("port")),
        None => (hostport, default_port),
    };
    let mut p = ConnectionProfile::sql_login(
        "graph-analysis-live",
        host,
        &user,
        SecretRef {
            provider: SecretProvider::InMemory,
            key: password,
        },
    );
    p.port = port;
    p.database = (!database.is_empty()).then(|| database.to_string());
    p.database_type = db;
    p.encrypt = false;
    p.trust_server_certificate = true;
    p
}

fn env_url(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn n(cell: &CellValue) -> i64 {
    match cell {
        CellValue::I64(v) => *v,
        CellValue::F64(v) => *v as i64,
        CellValue::String(s) => s.trim().parse().unwrap_or(-1),
        other => panic!("expected a number, got {other:?}"),
    }
}

fn person_knows_graph(schema: Option<&str>, person: &str, knows: &str) -> PropertyGraph {
    PropertyGraph {
        schema: schema.map(str::to_string),
        name: "people".into(),
        dialect: None,
        vertex_tables: vec![VertexTable {
            alias: person.into(),
            table: TableRef::new(schema, person),
            key: vec!["id".into()],
            labels: vec![LabelDef::new("Person", &["id", "name"])],
        }],
        edge_tables: vec![EdgeTable {
            alias: knows.into(),
            table: TableRef::new(schema, knows),
            key: vec!["id".into()],
            connections: vec![EdgeConnection {
                source: EdgeEndpoint {
                    vertex: person.into(),
                    edge_columns: vec!["src".into()],
                    vertex_columns: vec!["id".into()],
                },
                destination: EdgeEndpoint {
                    vertex: person.into(),
                    edge_columns: vec!["dst".into()],
                    vertex_columns: vec!["id".into()],
                },
            }],
            labels: vec![LabelDef::new("Knows", &[])],
        }],
    }
}

// ---- PostgreSQL ------------------------------------------------------------------

mod pg {
    use super::*;
    use sqlly_engines::pg::{PgClient, execute_batch_on_client, open_client, query_rows_on_client};

    pub async fn connect() -> Option<PgClient> {
        let url = env_url("SQLLY_GRAPH_PG_URL")?;
        let profile = profile_from_url(&url, DatabaseType::Postgres, 5432);
        Some(
            open_client(&profile)
                .await
                .expect("connect to SQLLY_GRAPH_PG_URL"),
        )
    }

    pub async fn batch(c: &PgClient, sql: &str) {
        execute_batch_on_client(c, sql)
            .await
            .unwrap_or_else(|e| panic!("{e:?}\nsql: {sql}"));
    }

    pub async fn rows(c: &PgClient, sql: &str) -> Result<StatsRows, String> {
        query_rows_on_client(c, sql, &[])
            .await
            .map(|mut sets| {
                let set = sets.drain(..).next().unwrap_or_default();
                StatsRows {
                    columns: set.columns,
                    rows: set.rows,
                }
            })
            .map_err(|e| format!("{e:?}"))
    }

    pub async fn stats(
        c: &PgClient,
        engine: &dyn GraphSqlGen,
        g: &PropertyGraph,
    ) -> Vec<StatsResult> {
        let mut out = Vec::new();
        for q in engine.stats_queries(g) {
            out.push(StatsResult {
                kind: q.kind.clone(),
                outcome: rows(c, &q.sql).await,
            });
        }
        out
    }

    pub async fn existing(
        c: &PgClient,
        target: GraphTarget,
        g: &PropertyGraph,
    ) -> Vec<sqlly_intel::graph::index_advisor::CatalogIndex> {
        let q = existing_indexes_query(target, g).expect("catalog query");
        let r = rows(c, &q.text).await.expect("index catalog query runs");
        parse_existing_indexes(&CatalogResult {
            id: EXISTING_INDEXES_QUERY_ID,
            columns: &r.columns,
            rows: &r.rows,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_relational_graph_stats_and_index_advice() {
    let Some(c) = pg::connect().await else {
        eprintln!("skipping: SQLLY_GRAPH_PG_URL not set");
        return;
    };
    // 50 people; person 1 knows 2..41 (a hub), 2..10 each know the next
    // one; 42..50 know nobody and nobody knows them.
    pg::batch(
        &c,
        "DROP SCHEMA IF EXISTS sqlly_graph_analysis CASCADE;
         CREATE SCHEMA sqlly_graph_analysis;
         CREATE TABLE sqlly_graph_analysis.person (id int PRIMARY KEY, name text NOT NULL);
         CREATE TABLE sqlly_graph_analysis.knows (
             id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
             src int NOT NULL REFERENCES sqlly_graph_analysis.person (id),
             dst int NOT NULL REFERENCES sqlly_graph_analysis.person (id));
         CREATE INDEX knows_src_idx ON sqlly_graph_analysis.knows (src);
         INSERT INTO sqlly_graph_analysis.person SELECT i, 'p' || i FROM generate_series(1, 50) i;
         INSERT INTO sqlly_graph_analysis.knows (src, dst) SELECT 1, i FROM generate_series(2, 41) i;
         INSERT INTO sqlly_graph_analysis.knows (src, dst) SELECT i, i + 1 FROM generate_series(2, 10) i;
         ANALYZE sqlly_graph_analysis.person, sqlly_graph_analysis.knows;",
    )
    .await;
    let g = person_knows_graph(Some("sqlly_graph_analysis"), "person", "knows");
    let target = GraphTarget::Relational(Dialect::Postgres);
    let engine = graph_engine(target);

    // Feature 20: the stats queries run and aggregate.
    let results = pg::stats(&c, engine, &g).await;
    let s = aggregate_stats(&g, &results);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!(s.totals.vertices, Some(50));
    assert_eq!(s.totals.edges, Some(49));
    assert_eq!(s.vertex_tables[0].orphans, Some(9));
    assert_eq!(s.top_hubs[0].key, "1");
    assert_eq!(s.top_hubs[0].degree, 40);
    let d = s.edge_tables[0].degree.expect("degree summary");
    assert_eq!((d.sources, d.max, d.zero_out), (10, 40, Some(40)));
    assert!(
        s.insights
            .iter()
            .any(|i| matches!(i, StatsInsight::HubConcentration { percent: 82, .. })),
        "{:?}",
        s.insights
    );

    // Feature 19: the catalog query reads the real indexes.
    let existing = pg::existing(&c, target, &g).await;
    assert!(
        existing
            .iter()
            .any(|ix| ix.name == "knows_src_idx" && ix.columns == ["src"]),
        "{existing:?}"
    );
    assert!(
        existing
            .iter()
            .any(|ix| ix.name == "person_pkey" && ix.primary)
    );
    let counts: Vec<(String, u64)> = vec![("knows".into(), 49), ("person".into(), 50)];
    let report = advise(
        engine,
        AdvisorInput {
            graph: &g,
            existing: Some(&existing),
            row_counts: &counts,
            plan_evidence: &[],
        },
    );
    assert!(report.covered.iter().any(
        |c| c.reason == IndexReason::EdgeSource && c.index.as_deref() == Some("knows_src_idx")
    ));
    assert_eq!(report.suggestions.len(), 1, "{:#?}", report.suggestions);
    let ddl = report.suggestions[0].advice.ddl.clone();
    assert_eq!(
        ddl,
        "CREATE INDEX ix_knows_dst_src ON sqlly_graph_analysis.knows (dst, src)"
    );
    // The advice is valid DDL, and once it exists nothing is left to advise.
    pg::batch(&c, &ddl).await;
    let existing = pg::existing(&c, target, &g).await;
    let report = advise(
        engine,
        AdvisorInput {
            graph: &g,
            existing: Some(&existing),
            row_counts: &counts,
            plan_evidence: &[],
        },
    );
    assert!(report.suggestions.is_empty(), "{:#?}", report.suggestions);

    pg::batch(&c, "DROP SCHEMA sqlly_graph_analysis CASCADE").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_age_plan_hops_catalog_stats_and_advice() {
    let Some(c) = pg::connect().await else {
        eprintln!("skipping: SQLLY_GRAPH_PG_URL not set");
        return;
    };
    let available = pg::rows(
        &c,
        "SELECT 1 FROM pg_available_extensions WHERE name = 'age'",
    )
    .await
    .map(|r| !r.rows.is_empty())
    .unwrap_or(false);
    if !available {
        eprintln!("skipping: the age extension is not available on this server");
        return;
    }
    pg::batch(
        &c,
        "CREATE EXTENSION IF NOT EXISTS age;
         LOAD 'age';
         SET search_path = ag_catalog, \"$user\", public;",
    )
    .await;
    let exists = pg::rows(
        &c,
        "SELECT count(*) FROM ag_catalog.ag_graph WHERE name = 'sqlly_graph_analysis'",
    )
    .await
    .expect("ag_graph");
    if n(&exists.rows[0][0]) > 0 {
        pg::batch(&c, "SELECT drop_graph('sqlly_graph_analysis', true)").await;
    }
    pg::batch(
        &c,
        "SELECT create_graph('sqlly_graph_analysis');
         SELECT * FROM cypher('sqlly_graph_analysis', $$ UNWIND range(1, 30) AS i CREATE (:Person {pid: i}) $$) AS (v agtype);
         SELECT * FROM cypher('sqlly_graph_analysis', $$ MATCH (a:Person), (b:Person) WHERE b.pid = a.pid + 1 CREATE (a)-[:KNOWS]->(b) $$) AS (e agtype);",
    )
    .await;

    // Feature 18: an AGE plan maps onto the cypher() pattern.
    let sql = "SELECT * FROM cypher('sqlly_graph_analysis', $$ MATCH (a:Person)-[k:KNOWS]->(b:Person) WHERE a.pid = 3 RETURN b $$) AS (b agtype)";
    // The simple-query protocol hands EXPLAIN's `json` column back as text,
    // the way the app's Explain Query reads it.
    let doc = sqlly_engines::pg::graph::pgq::simple_rows(
        &c,
        &format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}"),
    )
    .await
    .expect("explain");
    let text = sqlly_intel::graph::catalog::cell_text(&doc.rows[0][0])
        .expect("EXPLAIN returns one JSON document");
    let plans = parse_captured_plan(PlanDialect::Postgres, &text)
        .unwrap_or_else(|e| panic!("plan parses: {e:?}\n{:?}\n{text}", doc.rows[0][0]));
    let ann = annotate_statement(&plans[0], sql, None).expect("cypher() call found");
    assert_eq!(ann.source, PatternSource::AgeCypher);
    assert!(ann.has_mapping(), "{ann:#?}\n{}", plans[0].text_tree());
    let hop = &ann.hops[0];
    let edge_rel = plans[0]
        .nodes
        .iter()
        .find(|n| Some(n.id) == hop.edge_reads.first().copied())
        .and_then(|n| n.relation.clone())
        .unwrap_or_default();
    assert!(edge_rel.eq_ignore_ascii_case("KNOWS"), "{edge_rel}");
    assert!(hop.completing_node.is_some());
    assert!(hop.actual_rows.is_some(), "ANALYZE gives actual rows");

    // Features 19 and 20 through the AGE engine's own catalog.
    let target = GraphTarget::Native(GraphDialect::PgAge);
    let engine = graph_engine(target);
    let mut sets = Vec::new();
    for q in engine.list_graphs_queries() {
        sets.push((
            q.id.clone(),
            pg::rows(&c, &q.text).await.expect("AGE catalog"),
        ));
    }
    let results: Vec<CatalogResult<'_>> = sets
        .iter()
        .map(|(id, r)| CatalogResult {
            id,
            columns: &r.columns,
            rows: &r.rows,
        })
        .collect();
    let graphs = engine.parse_graphs(&results).expect("AGE graphs parse");
    let g = graphs
        .into_iter()
        .find(|g| g.name == "sqlly_graph_analysis")
        .expect("the test graph is listed");
    let s = aggregate_stats(&g, &pg::stats(&c, engine, &g).await);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    let count_of = |name: &str| {
        s.vertex_tables
            .iter()
            .map(|v| (&v.alias, v.count))
            .chain(s.edge_tables.iter().map(|e| (&e.alias, e.count)))
            .find(|(a, _)| a.eq_ignore_ascii_case(name))
            .and_then(|(_, c)| c)
    };
    assert_eq!(count_of("Person"), Some(30), "{s:#?}");
    assert_eq!(count_of("KNOWS"), Some(29), "{s:#?}");

    let q = existing_indexes_query(target, &g).expect("AGE uses the PostgreSQL catalog");
    let r = pg::rows(&c, &q.text).await.expect("index catalog");
    let existing = parse_existing_indexes(&CatalogResult {
        id: &q.id,
        columns: &r.columns,
        rows: &r.rows,
    });
    let report = advise(
        engine,
        AdvisorInput {
            graph: &g,
            existing: Some(&existing),
            row_counts: &[],
            plan_evidence: &ann.index_evidence(&plans[0]),
        },
    );
    let knows_columns: Vec<String> = report
        .suggestions
        .iter()
        .filter(|s| s.advice.table.name.eq_ignore_ascii_case("KNOWS"))
        .flat_map(|s| s.advice.columns.clone())
        .chain(
            report
                .covered
                .iter()
                .filter(|c| c.table.name.eq_ignore_ascii_case("KNOWS"))
                .flat_map(|c| c.columns.clone()),
        )
        .collect();
    for col in ["start_id", "end_id"] {
        assert!(knows_columns.iter().any(|c| c == col), "{report:#?}");
    }
    // Every suggestion is valid DDL on this server.
    for s in &report.suggestions {
        pg::batch(&c, &s.advice.ddl).await;
    }

    pg::batch(&c, "SELECT drop_graph('sqlly_graph_analysis', true)").await;
}

// ---- SQL Server ------------------------------------------------------------------

mod tds {
    use super::*;
    use sqlly_engines::tds::{
        TdsClient, execute_batch_on_client, open_client, query_rows_on_client,
    };

    pub async fn connect() -> Option<TdsClient> {
        let url = env_url("SQLLY_GRAPH_SQLSERVER_URL")?;
        let profile = profile_from_url(&url, DatabaseType::SqlServer, 1433);
        Some(
            open_client(&profile)
                .await
                .expect("connect to SQLLY_GRAPH_SQLSERVER_URL"),
        )
    }

    pub async fn batch(c: &mut TdsClient, sql: &str) {
        execute_batch_on_client(c, sql)
            .await
            .unwrap_or_else(|e| panic!("{e:?}\nsql: {sql}"));
    }

    pub async fn rows(c: &mut TdsClient, sql: &str) -> Result<StatsRows, String> {
        query_rows_on_client(c, sql, &[])
            .await
            .map(|mut sets| {
                let set = sets.drain(..).next().unwrap_or_default();
                StatsRows {
                    columns: set.columns,
                    rows: set.rows,
                }
            })
            .map_err(|e| format!("{e:?}"))
    }

    /// The estimated plan XML for `sql` (`SET SHOWPLAN_XML` must be alone in
    /// its batch, so it brackets the statement in batches of its own).
    pub async fn showplan(c: &mut TdsClient, sql: &str) -> String {
        batch(c, "SET SHOWPLAN_XML ON").await;
        let results = c
            .simple_query(sql)
            .await
            .expect("showplan query")
            .into_results()
            .await
            .expect("showplan rows");
        batch(c, "SET SHOWPLAN_XML OFF").await;
        let row = results
            .into_iter()
            .flatten()
            .next()
            .expect("one showplan row");
        match row.into_iter().next() {
            Some(tiberius::ColumnData::Xml(Some(x))) => x.into_owned().into_string(),
            Some(tiberius::ColumnData::String(Some(s))) => s.into_owned(),
            other => panic!("showplan cell was {other:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlserver_graph_tables_plan_hops_stats_and_advice() {
    let Some(mut c) = tds::connect().await else {
        eprintln!("skipping: SQLLY_GRAPH_SQLSERVER_URL not set");
        return;
    };
    tds::batch(
        &mut c,
        "DROP TABLE IF EXISTS dbo.gx_knows; DROP TABLE IF EXISTS dbo.gx_person;
         CREATE TABLE dbo.gx_person (id INT PRIMARY KEY, name NVARCHAR(50) NOT NULL) AS NODE;
         CREATE TABLE dbo.gx_knows (since INT NOT NULL) AS EDGE;",
    )
    .await;
    tds::batch(
        &mut c,
        "INSERT INTO dbo.gx_person (id, name)
         SELECT n, CONCAT(N'p', n) FROM (SELECT TOP (20) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)) AS n FROM sys.all_objects) AS s;",
    )
    .await;
    tds::batch(
        &mut c,
        "INSERT INTO dbo.gx_knows ($from_id, $to_id, since)
         SELECT p1.$node_id, p2.$node_id, 2020 FROM dbo.gx_person p1 JOIN dbo.gx_person p2 ON p2.id = p1.id + 1;
         CREATE INDEX ix_gx_knows_from ON dbo.gx_knows ($from_id, $to_id);",
    )
    .await;

    // The engine's own catalog finds the node/edge tables.
    let target = GraphTarget::Native(GraphDialect::SqlServer);
    let engine = graph_engine(target);
    let mut sets = Vec::new();
    for q in engine.list_graphs_queries() {
        sets.push((
            q.id.clone(),
            tds::rows(&mut c, &q.text).await.expect("catalog"),
        ));
    }
    let results: Vec<CatalogResult<'_>> = sets
        .iter()
        .map(|(id, r)| CatalogResult {
            id,
            columns: &r.columns,
            rows: &r.rows,
        })
        .collect();
    let mut g = engine
        .parse_graphs(&results)
        .expect("graph parses")
        .into_iter()
        .next()
        .expect("implicit graph");
    g.vertex_tables.retain(|v| v.table.name == "gx_person");
    g.edge_tables.retain(|e| e.table.name == "gx_knows");
    assert_eq!((g.vertex_tables.len(), g.edge_tables.len()), (1, 1));

    // Feature 19: the hidden graph columns read back as $from_id/$to_id.
    let q = existing_indexes_query(target, &g).expect("catalog query");
    let r = tds::rows(&mut c, &q.text)
        .await
        .expect("index catalog runs");
    let existing = parse_existing_indexes(&CatalogResult {
        id: &q.id,
        columns: &r.columns,
        rows: &r.rows,
    });
    let from = existing
        .iter()
        .find(|ix| ix.name == "ix_gx_knows_from")
        .unwrap_or_else(|| panic!("{existing:#?}"));
    assert_eq!(from.columns, ["$from_id", "$to_id"]);
    let report = advise(
        engine,
        AdvisorInput {
            graph: &g,
            existing: Some(&existing),
            row_counts: &[],
            plan_evidence: &[],
        },
    );
    assert!(
        report
            .covered
            .iter()
            .any(|c| c.reason == IndexReason::EdgeSource
                && c.index.as_deref() == Some("ix_gx_knows_from"))
    );
    assert_eq!(report.suggestions.len(), 1, "{:#?}", report.suggestions);
    assert_eq!(
        report.suggestions[0].advice.reason,
        IndexReason::EdgeDestination
    );
    tds::batch(&mut c, &report.suggestions[0].advice.ddl).await;

    // Feature 20.
    let mut stats = Vec::new();
    for q in engine.stats_queries(&g) {
        stats.push(StatsResult {
            kind: q.kind.clone(),
            outcome: tds::rows(&mut c, &q.sql).await,
        });
    }
    let s = aggregate_stats(&g, &stats);
    assert!(s.errors.is_empty(), "{:?}", s.errors);
    assert_eq!(s.totals.vertices, Some(20));
    assert_eq!(s.totals.edges, Some(19));
    assert_eq!(s.edge_tables[0].degree.expect("degrees").max, 1);
    assert!(
        s.top_hubs[0].key.starts_with("gx_person #"),
        "{:?}",
        s.top_hubs
    );

    // Feature 18: the MATCH aliases tie the plan's reads to the pattern.
    let sql = "SELECT p2.name FROM dbo.gx_person p1, dbo.gx_knows k, dbo.gx_person p2 WHERE MATCH(p1-(k)->p2) AND p1.id = 3";
    let xml = tds::showplan(&mut c, sql).await;
    let plans = parse_captured_plan(PlanDialect::SqlServer, &xml).expect("showplan parses");
    let ann = annotate_statement(&plans[0], sql, None).expect("MATCH found");
    assert_eq!(ann.source, PatternSource::SqlServerMatch);
    assert!(ann.has_mapping(), "{ann:#?}\n{}", plans[0].text_tree());
    let hop = &ann.hops[0];
    assert_eq!(hop.text, "(p1:gx_person)-[k:gx_knows]->(p2:gx_person)");
    assert!(!hop.joins.is_empty(), "{hop:#?}\n{}", plans[0].text_tree());

    tds::batch(&mut c, "DROP TABLE dbo.gx_knows; DROP TABLE dbo.gx_person;").await;
}

#[test]
fn urls_parse_into_profiles() {
    let p = profile_from_url(
        "postgres://postgres:s3cret@10.211.55.2:5544/graphs",
        DatabaseType::Postgres,
        5432,
    );
    assert_eq!(p.server, "10.211.55.2");
    assert_eq!(p.port, 5544);
    assert_eq!(p.database.as_deref(), Some("graphs"));
    let p = profile_from_url(
        "sqlserver://sa:Pa:ss@host/master",
        DatabaseType::SqlServer,
        1433,
    );
    assert_eq!(p.port, 1433);
    assert_eq!(p.database.as_deref(), Some("master"));
    let p = profile_from_url(
        "sqlserver://sa:SqllyGraph%232026@host:55640/master",
        DatabaseType::SqlServer,
        1433,
    );
    let key = p.authentication.secret_ref().map(|r| r.key.as_str());
    assert_eq!(key, Some("SqllyGraph#2026"));
}

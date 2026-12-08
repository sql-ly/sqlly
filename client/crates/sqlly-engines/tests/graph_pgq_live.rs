//! Live PostgreSQL SQL/PGQ tests (features 1, 2, 6, 7, 10, 11, 17, 18, 19,
//! 20 on PostgreSQL). Opt-in through `SQLLY_GRAPH_PGQ_URL`, a server whose
//! build has SQL/PGQ (`postgres:19beta3`; the `postgres:19` release image
//! does not have it). Every test skips silently when the variable is
//! absent, so a plain `cargo test` never touches a server.
//!
//! ```text
//! docker run -d --name sqlly-graph-pgq -e POSTGRES_PASSWORD=sqlly \
//!   -p 0.0.0.0:55619:5432 postgres:19beta3
//! SQLLY_GRAPH_PGQ_URL='postgres://postgres:sqlly@<host>:55619/postgres?sslmode=disable' \
//!   cargo test -p sqlly-engines --test graph_pgq_live -- --test-threads=1
//! ```
//!
//! `SQLLY_GRAPH_PG19GA_URL` (optional) points at a `postgres:19` release
//! server and checks that it falls back to recursive CTEs.
//!
//! Each test works in its own schema (`sqlly_graph_pgq_<test>`), dropped and
//! recreated at the start, so reruns are idempotent and nothing else in the
//! database is touched.

#![cfg(not(target_arch = "wasm32"))]

use serde_json::json;
use sqlly_core::connect_url::unsaved_profile;
use sqlly_core::{ConnectionProfile, DatabaseType, parse_connection_url};
use sqlly_engines::pg::graph::pgq::{
    existing_indexes, explain_graph_query, load_graphs, probe_profile, simple_rows,
};
use sqlly_engines::pg::{PgClient, execute_batch_on_client, open_client};
use sqlly_intel::graph::engines::pg_pgq::{pgq_sample_query, pgq_unsupported};
use sqlly_intel::graph::sqlgen::{ExpandDirection, ExpandRequest};
use sqlly_intel::graph::{GraphTarget, extract_graph, graph_engine};
use sqlly_lang::graph::model::sample_social_graph;
use sqlly_lang::graph::pattern::parse_pgq_pattern;
use sqlly_lang::graph::{GraphDialect, PropertyGraph, TableRef};

fn profile_from(var: &str) -> Option<ConnectionProfile> {
    let url = std::env::var(var).ok().filter(|v| !v.is_empty())?;
    let parsed = parse_connection_url(&url).expect("connection URL");
    let mut p = unsaved_profile(&parsed).expect("profile from URL");
    p.database_type = DatabaseType::Postgres;
    Some(p)
}

macro_rules! live_or_skip {
    () => {
        match profile_from("SQLLY_GRAPH_PGQ_URL") {
            Some(p) => open_client(&p).await.expect("connect"),
            None => {
                eprintln!("skipping: SQLLY_GRAPH_PGQ_URL not set");
                return;
            }
        }
    };
}

fn pgq() -> &'static dyn sqlly_intel::graph::GraphEngine {
    graph_engine(GraphTarget::Native(GraphDialect::PgPgq))
}

/// The shared social fixture placed in `schema`.
fn social_in(schema: &str) -> PropertyGraph {
    let mut g = sample_social_graph();
    g.schema = Some(schema.to_string());
    for v in &mut g.vertex_tables {
        v.table.schema = Some(schema.to_string());
    }
    for e in &mut g.edge_tables {
        e.table.schema = Some(schema.to_string());
    }
    g
}

/// Fresh schema with the social tables, some data, and the property graph
/// created from the generator's own DDL (feature 7's output path).
async fn setup(client: &PgClient, schema: &str) -> PropertyGraph {
    let s = schema;
    execute_batch_on_client(
        client,
        &format!(
            "DROP SCHEMA IF EXISTS {s} CASCADE; CREATE SCHEMA {s};
             CREATE TABLE {s}.person(id int PRIMARY KEY, name text, age int);
             CREATE TABLE {s}.company(id int PRIMARY KEY, name text);
             CREATE TABLE {s}.post(id int PRIMARY KEY, title text, created_at timestamptz DEFAULT now());
             CREATE TABLE {s}.tag(id int PRIMARY KEY, name text);
             CREATE TABLE {s}.knows(id int PRIMARY KEY, person_id int REFERENCES {s}.person, other_person_id int REFERENCES {s}.person, since date);
             CREATE TABLE {s}.works_at(id int PRIMARY KEY, person_id int REFERENCES {s}.person, company_id int REFERENCES {s}.company, role text);
             CREATE TABLE {s}.likes(id int PRIMARY KEY, person_id int REFERENCES {s}.person, post_id int REFERENCES {s}.post, at timestamptz);
             CREATE TABLE {s}.tagged(id int PRIMARY KEY, post_id int REFERENCES {s}.post, tag_id int REFERENCES {s}.tag);
             INSERT INTO {s}.person SELECT g, 'p' || g, 20 + g % 40 FROM generate_series(1, 200) g;
             INSERT INTO {s}.company SELECT g, 'c' || g FROM generate_series(1, 10) g;
             INSERT INTO {s}.post SELECT g, 't' || g FROM generate_series(1, 50) g;
             INSERT INTO {s}.tag SELECT g, 'tag' || g FROM generate_series(1, 5) g;
             INSERT INTO {s}.knows SELECT g, 1 + g % 200, 1 + (g * 7) % 200, date '2020-01-01' + g FROM generate_series(1, 800) g;
             INSERT INTO {s}.works_at SELECT g, g, 1 + g % 10, 'dev' FROM generate_series(1, 150) g;
             INSERT INTO {s}.likes SELECT g, 1 + g % 200, 1 + g % 50, now() FROM generate_series(1, 300) g;
             INSERT INTO {s}.tagged SELECT g, 1 + g % 50, 1 + g % 5 FROM generate_series(1, 60) g;
             ANALYZE {s}.person, {s}.company, {s}.post, {s}.tag, {s}.knows, {s}.works_at, {s}.likes, {s}.tagged;"
        ),
    )
    .await
    .expect("create tables");
    let g = social_in(schema);
    let ddl = pgq().create_graph_ddl(&g).expect("generated DDL");
    execute_batch_on_client(client, &ddl)
        .await
        .unwrap_or_else(|e| panic!("server rejected generated DDL: {e:?}\n{ddl}"));
    g
}

async fn loaded(client: &PgClient, schema: &str) -> PropertyGraph {
    load_graphs(client)
        .await
        .expect("load graphs")
        .into_iter()
        .find(|g| g.schema.as_deref() == Some(schema) && g.name == "social")
        .expect("graph in catalog")
}

#[tokio::test]
async fn live_pgq_probe_reports_sql_pgq() {
    let client = live_or_skip!();
    let (probe, profile) = probe_profile(&client, DatabaseType::Postgres)
        .await
        .unwrap();
    assert_eq!(probe.has_sql_pgq, Some(true), "{probe:?}");
    assert_eq!(profile.primary(), Some(GraphDialect::PgPgq));
}

#[tokio::test]
async fn live_pg19_release_falls_back_to_ctes() {
    let Some(p) = profile_from("SQLLY_GRAPH_PG19GA_URL") else {
        eprintln!("skipping: SQLLY_GRAPH_PG19GA_URL not set");
        return;
    };
    let client = open_client(&p).await.expect("connect");
    let (probe, profile) = probe_profile(&client, DatabaseType::Postgres)
        .await
        .unwrap();
    assert_eq!(probe.has_sql_pgq, Some(false), "{probe:?}");
    assert!(profile.dialects.is_empty());
    assert!(profile.cte_fallback);
}

#[tokio::test]
async fn live_pgq_catalog_round_trips_generated_ddl() {
    let client = live_or_skip!();
    let schema = "sqlly_graph_pgq_catalog";
    let created = setup(&client, schema).await;
    let mut got = loaded(&client, schema).await;
    assert!(got.validate().is_empty());
    // Same shape as what we created, once catalog-only detail is dropped.
    got.dialect = None;
    for l in got
        .vertex_tables
        .iter_mut()
        .flat_map(|v| &mut v.labels)
        .chain(got.edge_tables.iter_mut().flat_map(|e| &mut e.labels))
    {
        for p in &mut l.properties {
            p.data_type = None;
        }
    }
    assert_eq!(got, created);
    // Feature 2 on the loaded graph.
    assert_eq!(
        got.edge_labels_between(Some("Person"), Some("Company")),
        vec!["WorksAt"]
    );

    // Expression properties and DEFAULT LABEL come back too.
    execute_batch_on_client(
        &client,
        &format!(
            "CREATE TABLE {schema}.emp(id int PRIMARY KEY, dept text, salary int);
             INSERT INTO {schema}.emp VALUES (1, 'a', 10), (2, 'b', 20);
             CREATE PROPERTY GRAPH {schema}.staff VERTEX TABLES ({schema}.emp AS \"Staff Member\" KEY (id)
               LABEL worker PROPERTIES (id, salary * 12 AS pay, dept) LABEL \"Person\" DEFAULT LABEL)"
        ),
    )
    .await
    .unwrap();
    let staff = load_graphs(&client)
        .await
        .unwrap()
        .into_iter()
        .find(|g| g.schema.as_deref() == Some(schema) && g.name == "staff")
        .unwrap();
    let v = staff.vertex("Staff Member").unwrap();
    assert_eq!(v.table, TableRef::new(Some(schema), "emp"));
    let pay = &v.labels[0].properties[1];
    assert_eq!(pay.expression.as_deref(), Some("(salary * 12)"));
    // Regenerated DDL is accepted as a new graph.
    let mut copy = staff.clone();
    copy.name = "staff_copy".into();
    let ddl = pgq().create_graph_ddl(&copy).unwrap();
    execute_batch_on_client(&client, &ddl)
        .await
        .unwrap_or_else(|e| panic!("{e:?}\n{ddl}"));
    // Expand over the expression property reads the computed value.
    let rows = simple_rows(
        &client,
        &format!(
            "SELECT * FROM GRAPH_TABLE ({schema}.staff MATCH (s IS worker) COLUMNS (s.pay)) ORDER BY 1"
        ),
    )
    .await
    .unwrap();
    assert_eq!(rows.rows.len(), 2);
    execute_batch_on_client(&client, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn live_pgq_grammar_subset_matches_the_server() {
    let client = live_or_skip!();
    let schema = "sqlly_graph_pgq_grammar";
    setup(&client, schema).await;
    let patterns = [
        "(a IS \"Person\")<-[e]-(b)",
        "(a IS \"Person\"|\"Company\")",
        "(a)->(b)",
        "(a)-[e]-(b)",
        "(a)-[e WHERE e.since > date '2020-02-01']->(b)",
        "(a)-[e]->(b)-[f]->(c)<-[g]-(d)",
        "(a)-[e IS \"Knows\"]->{1,2}(b)",
        "p = (a)-[e]->(b)",
        "ANY SHORTEST (a)-[e]->(b)",
        "WALK (a)-[e]->(b)",
        "(a)-[e]->(b), (b)-[f]->(c)",
        "((a)-[e]->(b))",
        "(a IS !\"Person\")",
        "(a IS \"Person\" & \"Person\")",
        "(a IS %)",
        "(a)~[e]~(b)",
        "(a)<-[e]->(b)",
    ];
    for pattern in patterns {
        let flagged = !pgq_unsupported(&parse_pgq_pattern(pattern).pattern, pattern).is_empty();
        let sql = format!(
            "SELECT count(*) FROM GRAPH_TABLE ({schema}.social MATCH {pattern} COLUMNS (1 AS one))"
        );
        let ran = simple_rows(&client, &sql).await.is_ok();
        assert_eq!(flagged, !ran, "{pattern}: flagged={flagged} ran={ran}");
    }
    execute_batch_on_client(&client, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn live_pgq_sample_and_expand_build_one_graph() {
    let client = live_or_skip!();
    let schema = "sqlly_graph_pgq_result";
    setup(&client, schema).await;
    let g = loaded(&client, schema).await;

    // Feature 10: a GRAPH_TABLE result becomes nodes and edges.
    let sample = pgq_sample_query(&g, "knows", 20).expect("sample query");
    let rows = simple_rows(&client, &sample.sql).await.unwrap();
    assert_eq!(rows.rows.len(), 20);
    let mut graph = extract_graph(&rows.columns, &rows.rows, &sample.bindings);
    assert!(!graph.nodes.is_empty());
    assert_eq!(graph.edges.len(), 20);

    // Feature 11: expand a node from the sample; results merge onto it.
    let start = graph.nodes[0].id.clone();
    let key: i64 = start.split(':').nth(1).unwrap().parse().unwrap();
    let before = graph.nodes.len();
    let queries = pgq()
        .expand_queries(
            &g,
            &ExpandRequest {
                vertex_table: "person".into(),
                key: vec![json!(key)],
                direction: ExpandDirection::Both,
                edge_labels: vec![],
                limit: 50,
            },
        )
        .unwrap();
    assert!(queries.len() >= 4, "{queries:?}");
    let mut offset = rows.rows.len();
    for q in &queries {
        let r = simple_rows(&client, &q.sql)
            .await
            .unwrap_or_else(|e| panic!("{e:?}\n{}", q.sql));
        let part = extract_graph(&r.columns, &r.rows, &q.bindings);
        graph.merge(part, offset);
        offset += r.rows.len();
    }
    assert!(graph.nodes.len() > before);
    let (out_deg, in_deg) = graph.degree(&start);
    assert!(out_deg + in_deg > 0);
    assert!(graph.node(&start).is_some());
    execute_batch_on_client(&client, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn live_pgq_stats_and_index_advice() {
    let client = live_or_skip!();
    let schema = "sqlly_graph_pgq_stats";
    setup(&client, schema).await;
    let g = loaded(&client, schema).await;

    // Feature 20: every stats query runs; counts match the data.
    for q in pgq().stats_queries(&g) {
        let r = simple_rows(&client, &q.sql)
            .await
            .unwrap_or_else(|e| panic!("{e:?}\n{}", q.sql));
        if q.sql.ends_with(&format!("FROM {schema}.knows")) {
            assert_eq!(r.rows[0][0], sqlly_core::CellValue::String("800".into()));
        }
    }

    // Feature 19: advice for every edge endpoint, gone once applied.
    let existing = existing_indexes(&client, &g).await.unwrap();
    assert_eq!(existing.len(), 8);
    let advice = pgq().index_advice(&g, &existing);
    assert_eq!(advice.len(), 8);
    for a in &advice {
        execute_batch_on_client(&client, &a.ddl)
            .await
            .unwrap_or_else(|e| panic!("{e:?}\n{}", a.ddl));
    }
    let existing = existing_indexes(&client, &g).await.unwrap();
    assert_eq!(existing.len(), 16);
    assert!(pgq().index_advice(&g, &existing).is_empty());
    execute_batch_on_client(&client, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn live_pgq_explain_maps_joins_to_hops() {
    let client = live_or_skip!();
    let schema = "sqlly_graph_pgq_plan";
    setup(&client, schema).await;
    let g = loaded(&client, schema).await;

    let sql = format!(
        "SELECT * FROM GRAPH_TABLE ({schema}.social MATCH (a IS \"Person\" WHERE a.id = 1)-[k IS \"Knows\"]->(b IS \"Person\")-[w IS \"WorksAt\"]->(c IS \"Company\") COLUMNS (a.name AS a_name, c.name AS c_name))"
    );
    let m = explain_graph_query(&client, &sql, &g, true)
        .await
        .unwrap()
        .expect("mapping");
    assert_eq!(m.branches.len(), 1);
    let b = &m.branches[0];
    assert_eq!(b.scans.len(), 5, "{m:#?}");
    assert_eq!(b.hops.len(), 2);
    assert!(b.hops.iter().all(|h| !h.joins.is_empty()));
    assert!(b.hops.iter().all(|h| h.actual_rows.is_some()));
    assert!(m.unmatched_scans.is_empty());

    // Unlabelled: one branch per edge table.
    let sql = format!(
        "SELECT * FROM GRAPH_TABLE ({schema}.social MATCH (a)-[e]->(b) COLUMNS (a.id AS x))"
    );
    let m = explain_graph_query(&client, &sql, &g, false)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.branches.len(), 4, "{m:#?}");
    assert!(m.unmatched_scans.is_empty());
    assert!(
        explain_graph_query(&client, "SELECT 1", &g, false)
            .await
            .unwrap()
            .is_none()
    );
    execute_batch_on_client(&client, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

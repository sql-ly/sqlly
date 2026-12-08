//! Live Apache AGE graph tests (feature 17, AGE engine slice). Opt-in
//! through `SQLLY_GRAPH_AGE_URL` (`postgres://user@host:port/db`) plus
//! `SQLLY_GRAPH_AGE_PASSWORD`; every test skips silently when the URL is
//! absent, so a plain `cargo test` never touches a server. The VM stage
//! runs them against the `sqlly-graph-age` docker container seeded with
//! `tests/fixtures/graph_age/seed.sql`:
//!
//! ```text
//! SQLLY_GRAPH_AGE_URL=postgres://postgres@<host>:55650/graphs \
//! SQLLY_GRAPH_AGE_PASSWORD=sqllyage \
//! cargo test -p sqlly-engines --test graph_age_live -- --test-threads=1
//! ```
//!
//! Each test (re)seeds the `social` graph first, so they are independent
//! of earlier runs. Run them one at a time (`--test-threads=1`): they share
//! the graph.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_engines::pg::graph::{
    load_age_graphs, prepare_age_session, probe_graph_profile, run_age_stats, simple_query_text,
};
use sqlly_engines::pg::{PgClient, open_client};
use sqlly_intel::graph::engines::pg_age::agtype::extract_age_graph;
use sqlly_intel::graph::engines::pg_age::convert::{age_to_pgq, pgq_to_age};
use sqlly_intel::graph::engines::pg_age::{AgeGraph, expand_request_for_node};
use sqlly_intel::graph::sqlgen::{ExpandDirection, GraphSqlGen, StatsKind};
use sqlly_lang::graph::GraphDialect;

const SEED: &str = include_str!("fixtures/graph_age/seed.sql");

fn live_profile() -> Option<ConnectionProfile> {
    let url = std::env::var("SQLLY_GRAPH_AGE_URL")
        .ok()
        .filter(|v| !v.is_empty())?;
    let rest = url.split_once("://").map_or(url.as_str(), |(_, r)| r);
    let (auth, rest) = rest.split_once('@').unwrap_or(("postgres", rest));
    let user = auth.split(':').next().unwrap_or("postgres");
    let (host_port, db) = rest.split_once('/').unwrap_or((rest, "postgres"));
    let (host, port) = host_port.split_once(':').unwrap_or((host_port, "5432"));
    let mut p = ConnectionProfile::sql_login(
        "graph-age-live",
        host.to_string(),
        user.to_string(),
        SecretRef {
            provider: SecretProvider::Environment,
            key: "SQLLY_GRAPH_AGE_PASSWORD".into(),
        },
    );
    p.port = port.parse().unwrap_or(5432);
    p.database = Some(db.to_string());
    p.database_type = DatabaseType::Postgres;
    p.encrypt = false;
    Some(p)
}

async fn seeded() -> Option<PgClient> {
    let profile = live_profile()?;
    let client = open_client(&profile).await.expect("connect to AGE");
    for stmt in split_statements(SEED) {
        simple_query_text(&client, &stmt)
            .await
            .unwrap_or_else(|e| panic!("seed failed: {e}\n{stmt}"));
    }
    // The seed puts ag_catalog first; go back to what connecting gave us.
    simple_query_text(&client, "RESET search_path")
        .await
        .unwrap();
    assert!(prepare_age_session(&client).await);
    Some(client)
}

/// The seed file's statements (`;` at line end, outside `$$` bodies).
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_dollar = false;
    for line in sql.lines() {
        if line.trim_start().starts_with("--") && !in_dollar {
            continue;
        }
        in_dollar ^= line.matches("$$").count() % 2 == 1;
        cur.push_str(line);
        cur.push('\n');
        if !in_dollar && line.trim_end().ends_with(';') {
            out.push(std::mem::take(&mut cur));
        }
    }
    out
}

fn text(c: &CellValue) -> String {
    match c {
        CellValue::String(s) => s.clone(),
        CellValue::I64(n) => n.to_string(),
        other => format!("{other:?}"),
    }
}

#[tokio::test]
async fn connect_prepares_the_session_and_probe_finds_age() {
    let Some(client) = seeded().await else {
        return;
    };
    assert!(prepare_age_session(&client).await);
    let path = simple_query_text(&client, "SHOW search_path")
        .await
        .unwrap();
    let path = text(&path.rows[0][0]);
    assert!(path.ends_with("ag_catalog"), "{path}");
    assert_eq!(path.matches("ag_catalog").count(), 1, "idempotent: {path}");
    let profile = probe_graph_profile(&client, DatabaseType::Postgres)
        .await
        .unwrap();
    assert!(
        profile.dialects.contains(&GraphDialect::PgAge),
        "{profile:?}"
    );
    // An unqualified cypher() call works with no setup by the user.
    let r = simple_query_text(
        &client,
        "SELECT * FROM cypher('social', $$ MATCH (n:Person) RETURN count(n) $$) AS (c agtype)",
    )
    .await
    .unwrap();
    assert_eq!(text(&r.rows[0][0]), "24");
}

#[tokio::test]
async fn catalog_lists_labels_properties_and_connections() {
    let Some(client) = seeded().await else {
        return;
    };
    let graphs = load_age_graphs(&client, true).await.unwrap();
    let g = graphs
        .iter()
        .find(|g| g.name == "social")
        .expect("social graph");
    assert_eq!(g.vertex_labels(), vec!["Company", "Person"]);
    assert_eq!(g.edge_labels(), vec!["KNOWS", "WORKS_AT"]);
    let person = g
        .vertex_tables
        .iter()
        .find(|v| v.alias == "Person")
        .unwrap();
    let mut props: Vec<&str> = person.labels[0]
        .properties
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    props.sort();
    assert_eq!(props, vec!["age", "city", "name"]);
    assert_eq!(
        g.edge_labels_between(Some("Person"), Some("Company")),
        vec!["WORKS_AT"]
    );
    assert_eq!(
        g.edge_labels_between(Some("Person"), Some("Person")),
        vec!["KNOWS"]
    );
    assert!(
        g.edge_labels_between(Some("Company"), Some("Person"))
            .is_empty()
    );
}

#[tokio::test]
async fn results_become_graphs_and_expand_merges() {
    let Some(client) = seeded().await else {
        return;
    };
    let r = simple_query_text(
        &client,
        "SELECT * FROM cypher('social', $$ MATCH p = (a:Person {name: 'Ann'})-[k:KNOWS]->(b:Person) RETURN a, k, b, p $$) AS (a agtype, k agtype, b agtype, p agtype)",
    )
    .await
    .unwrap();
    let mut g = extract_age_graph(&r.columns, &r.rows);
    assert_eq!(g.nodes.len(), 12, "Ann and the 11 people she knows");
    assert_eq!(g.edges.len(), 11);
    assert_eq!(g.paths.len(), 11);
    let bob = g
        .nodes
        .iter()
        .find(|n| n.properties.get("name").and_then(|v| v.as_str()) == Some("Bob"))
        .unwrap()
        .clone();
    let req = expand_request_for_node(&bob, ExpandDirection::Both, &[], 50).unwrap();
    let sqlgraph = sqlly_lang::graph::PropertyGraph::new("social");
    let q = AgeGraph.expand_queries(&sqlgraph, &req).unwrap();
    let er = simple_query_text(&client, &q[0].sql).await.unwrap();
    assert!(!er.rows.is_empty());
    let before = g.nodes.len();
    let expanded = extract_age_graph(&er.columns, &er.rows);
    g.merge(expanded, r.rows.len());
    assert!(g.nodes.len() > before, "Bob's other neighbours were added");
    assert!(g.node(&bob.id).is_some());
    assert!(g.degree(&bob.id).0 + g.degree(&bob.id).1 >= 2);
}

#[tokio::test]
async fn stats_and_index_advice_run() {
    let Some(client) = seeded().await else {
        return;
    };
    let graphs = load_age_graphs(&client, false).await.unwrap();
    let g = graphs.iter().find(|g| g.name == "social").unwrap();
    let stats = run_age_stats(&client, g).await.unwrap();
    let value = |kind: StatsKind| {
        stats
            .iter()
            .find(|(q, _)| q.kind == kind)
            .map(|(_, r)| text(&r.rows[0][0]))
            .unwrap()
    };
    assert_eq!(
        value(StatsKind::VertexCount {
            vertex_table: "Person".into()
        }),
        "24"
    );
    assert_eq!(
        value(StatsKind::EdgeCount {
            edge_table: "KNOWS".into()
        }),
        "30"
    );
    assert_eq!(
        value(StatsKind::OrphanCount {
            vertex_table: "Person".into()
        }),
        "4"
    );
    let hubs = stats
        .iter()
        .find(|(q, _)| {
            q.kind
                == StatsKind::TopHubs {
                    edge_table: "KNOWS".into(),
                }
        })
        .unwrap();
    assert_eq!(text(&hubs.1.rows[0][1]), "11", "Ann is the hub");
    for advice in AgeGraph.index_advice(g, &[]) {
        // The advice is valid DDL on this server (rolled back).
        simple_query_text(&client, "BEGIN").await.unwrap();
        simple_query_text(&client, &advice.ddl)
            .await
            .unwrap_or_else(|e| panic!("{e}: {}", advice.ddl));
        simple_query_text(&client, "ROLLBACK").await.unwrap();
    }
}

#[tokio::test]
async fn converted_queries_run() {
    let Some(client) = seeded().await else {
        return;
    };
    let age = "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:WORKS_AT]->(c:Company) WHERE a.city STARTS WITH 'A' RETURN c.name AS company, count(*) AS staff $$) AS (company agtype, staff agtype)";
    let original = simple_query_text(&client, age).await.unwrap();
    assert!(!original.rows.is_empty());
    // The SQL/PGQ form needs PostgreSQL 19; AGE servers are older, so only
    // check that the reverse conversion of the PGQ text runs on AGE and
    // returns the same rows.
    let pgq = age_to_pgq(age).unwrap();
    assert!(pgq.sql.contains("GRAPH_TABLE (social"), "{}", pgq.sql);
    let simple_pgq = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[k IS KNOWS]->(b IS Person) WHERE a.name = 'Ann' COLUMNS (b.name AS friend, k.since AS since)) AS g";
    let back = pgq_to_age(simple_pgq).unwrap();
    let r = simple_query_text(&client, &back.sql)
        .await
        .unwrap_or_else(|e| panic!("{e}: {}", back.sql));
    assert_eq!(r.rows.len(), 11);
    assert_eq!(r.columns[0].name, "friend");
}

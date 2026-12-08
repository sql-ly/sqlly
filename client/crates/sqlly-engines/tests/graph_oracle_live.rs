//! Live Oracle 23ai/26ai SQL/PGQ graph tests (feature 17 engine slice).
//! Opt-in through `SQLLY_GRAPH_ORACLE_URL`; every test skips silently when
//! it is absent, so a plain `cargo test` on a developer Mac never touches a
//! server. Needs the Oracle Instant Client on the machine running the tests
//! (`SQLLY_ORACLE_CLIENT_DIR` if it is not on the loader path).
//!
//! `SQLLY_GRAPH_ORACLE_URL=oracle://USER:PASSWORD@HOST:PORT/SERVICE`, e.g.
//! `oracle://graph:SqllyGraph1@10.211.55.2:55621/FREEPDB1` against
//!
//! ```text
//! docker run -d --name sqlly-graph-oracle -p 0.0.0.0:55621:1521 \
//!   -e ORACLE_PASSWORD=SqllyGraph1 -e APP_USER=graph -e APP_USER_PASSWORD=SqllyGraph1 \
//!   gvenzl/oracle-free:23-slim
//! docker exec sqlly-graph-oracle bash -c \
//!   "echo 'GRANT CREATE PROPERTY GRAPH TO graph;' | sqlplus -s system/SqllyGraph1@localhost/FREEPDB1"
//! ```
//!
//! Each test creates its own `SQLLY_GO_<test>_*` tables and graph and drops
//! them at the end (and at the start, in case an earlier run died), so the
//! tests can run in parallel against one schema.

#![cfg(not(target_arch = "wasm32"))]

use serde_json::Value;
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, SecretProvider, SecretRef};
use sqlly_engines::oracle::graph as og;
use sqlly_engines::oracle::{OracleClient, execute_batch_on_client, open_client};
use sqlly_intel::graph::engines::oracle_pgq::compat::graph_table_issues;
use sqlly_intel::graph::{ExpandDirection, ExpandRequest, IndexReason, StatsKind};
use sqlly_lang::graph::GraphFeature;

struct Target {
    user: String,
    password: String,
    host: String,
    port: u16,
    service: String,
}

fn parse_url(url: &str) -> Option<Target> {
    let rest = url.strip_prefix("oracle://")?;
    let (auth, rest) = rest.rsplit_once('@')?;
    let (user, password) = auth.split_once(':')?;
    let (hostport, service) = rest.split_once('/')?;
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, p.parse().ok()?),
        None => (hostport, 1521),
    };
    Some(Target {
        user: user.to_string(),
        password: password.to_string(),
        host: host.to_string(),
        port,
        service: service.to_string(),
    })
}

fn live_profile() -> Option<ConnectionProfile> {
    let url = std::env::var("SQLLY_GRAPH_ORACLE_URL")
        .ok()
        .filter(|v| !v.is_empty())?;
    let t = parse_url(&url).expect("SQLLY_GRAPH_ORACLE_URL=oracle://user:pass@host:port/service");
    let mut p = ConnectionProfile::sql_login(
        "oracle-graph-live",
        t.host,
        t.user,
        SecretRef {
            provider: SecretProvider::InMemory,
            key: t.password,
        },
    );
    p.port = t.port;
    p.database = Some(t.service);
    p.database_type = DatabaseType::Oracle;
    p.encrypt = false;
    Some(p)
}

macro_rules! live {
    () => {
        match live_profile() {
            Some(p) => open_client(&p)
                .await
                .expect("connect to SQLLY_GRAPH_ORACLE_URL"),
            None => {
                eprintln!("skipping: SQLLY_GRAPH_ORACLE_URL not set");
                return;
            }
        }
    };
}

/// Run statements one by one, ignoring failures (cleanup).
async fn try_run(client: &OracleClient, statements: &[String]) {
    for s in statements {
        let _ = execute_batch_on_client(client, s).await;
    }
}

async fn run(client: &OracleClient, statements: &[String]) {
    for s in statements {
        execute_batch_on_client(client, s)
            .await
            .unwrap_or_else(|e| panic!("{s}: {e}"));
    }
}

/// A social schema prefixed `p`: persons, companies, knows, works_at and a
/// property graph `{p}_SOCIAL` with a computed property and two labels.
fn social_schema(p: &str) -> (Vec<String>, Vec<String>) {
    let create = vec![
        format!("CREATE TABLE {p}_PERSONS (id NUMBER PRIMARY KEY, name VARCHAR2(50), age NUMBER)"),
        format!("CREATE TABLE {p}_COMPANIES (cid NUMBER PRIMARY KEY, cname VARCHAR2(50))"),
        format!(
            "CREATE TABLE {p}_KNOWS (kid NUMBER PRIMARY KEY, src NUMBER REFERENCES {p}_PERSONS(id), \
             dst NUMBER REFERENCES {p}_PERSONS(id), since NUMBER)"
        ),
        format!(
            "CREATE TABLE {p}_WORKS_AT (wid NUMBER PRIMARY KEY, pid NUMBER REFERENCES {p}_PERSONS(id), \
             cid NUMBER REFERENCES {p}_COMPANIES(cid), \"Role\" VARCHAR2(20))"
        ),
        format!(
            "INSERT INTO {p}_PERSONS SELECT 1, 'Ann', 30 FROM dual UNION ALL SELECT 2, 'Bob', 40 FROM dual \
             UNION ALL SELECT 3, 'Cy', 25 FROM dual UNION ALL SELECT 4, 'Dee', 50 FROM dual"
        ),
        format!("INSERT INTO {p}_COMPANIES VALUES (10, 'Acme')"),
        format!(
            "INSERT INTO {p}_KNOWS SELECT 100, 1, 2, 2020 FROM dual UNION ALL SELECT 101, 1, 3, 2021 FROM dual \
             UNION ALL SELECT 102, 2, 3, 2022 FROM dual"
        ),
        format!("INSERT INTO {p}_WORKS_AT VALUES (200, 1, 10, 'dev')"),
        "COMMIT".to_string(),
        format!(
            "CREATE PROPERTY GRAPH {p}_SOCIAL VERTEX TABLES (\
             {p}_PERSONS AS PERSONS KEY (id) LABEL person PROPERTIES (id, name, age) LABEL human PROPERTIES (name), \
             {p}_COMPANIES AS ORG KEY (cid) LABEL company PROPERTIES (cid, cname AS title, UPPER(cname) AS loud)) \
             EDGE TABLES (\
             {p}_KNOWS AS KNOWS KEY (kid) SOURCE KEY (src) REFERENCES PERSONS (id) DESTINATION KEY (dst) REFERENCES PERSONS (id) LABEL knows PROPERTIES (since), \
             {p}_WORKS_AT AS WORKS_AT KEY (wid) SOURCE KEY (pid) REFERENCES PERSONS (id) DESTINATION KEY (cid) REFERENCES ORG (cid) LABEL works_at PROPERTIES (\"Role\"))"
        ),
    ];
    let drop = vec![
        format!("DROP PROPERTY GRAPH {p}_SOCIAL"),
        format!("DROP TABLE {p}_WORKS_AT PURGE"),
        format!("DROP TABLE {p}_KNOWS PURGE"),
        format!("DROP TABLE {p}_COMPANIES PURGE"),
        format!("DROP TABLE {p}_PERSONS PURGE"),
    ];
    (create, drop)
}

async fn with_social(client: &OracleClient, p: &str) -> sqlly_lang::graph::PropertyGraph {
    let (create, drop) = social_schema(p);
    try_run(client, &drop).await;
    run(client, &create).await;
    let graphs = og::load_graphs(client, None).await.expect("load graphs");
    graphs
        .into_iter()
        .find(|g| g.name == format!("{p}_SOCIAL"))
        .expect("graph listed")
}

#[tokio::test]
async fn live_probe_detects_sql_pgq() {
    let client = live!();
    let (probe, profile) = og::probe(&client, DatabaseType::Oracle).await.unwrap();
    assert!(probe.supports_sql_pgq(), "{probe:?}");
    assert!(
        probe.can_create_graph,
        "grant CREATE PROPERTY GRAPH to the test user"
    );
    for f in [
        GraphFeature::SchemaTree,
        GraphFeature::GenerateFromForeignKeys,
        GraphFeature::ResultGraphView,
        GraphFeature::ExpandOnDoubleClick,
        GraphFeature::IndexAdvisor,
        GraphFeature::StatsPanel,
    ] {
        assert!(profile.supports(f), "{f:?}");
    }
}

#[tokio::test]
async fn live_catalog_loads_graph_model() {
    let client = live!();
    let p = "SQLLY_GO_CAT";
    let g = with_social(&client, p).await;
    assert!(g.validate().is_empty(), "{:?}", g.validate());
    let persons = g.vertex("PERSONS").unwrap();
    assert_eq!(persons.key, vec!["ID"]);
    assert_eq!(persons.table.name, format!("{p}_PERSONS"));
    let mut labels: Vec<_> = persons.labels.iter().map(|l| l.name.clone()).collect();
    labels.sort();
    assert_eq!(labels, vec!["HUMAN", "PERSON"]);
    let org = g.vertex("ORG").unwrap();
    let props = &org.labels[0].properties;
    let title = props.iter().find(|p| p.name == "TITLE").unwrap();
    assert_eq!(title.expression.as_deref(), Some("CNAME"));
    let loud = props.iter().find(|p| p.name == "LOUD").unwrap();
    assert!(
        loud.expression.as_deref().unwrap().contains("UPPER"),
        "{loud:?}"
    );
    let works = g.edge("WORKS_AT").unwrap();
    assert_eq!(works.connections[0].destination.vertex, "ORG");
    assert_eq!(works.labels[0].properties[0].name, "Role");
    assert_eq!(
        g.edge_labels_between(Some("PERSON"), Some("COMPANY")),
        vec!["WORKS_AT"]
    );
    try_run(&client, &social_schema(p).1).await;
}

#[tokio::test]
async fn live_composite_keys_keep_order() {
    let client = live!();
    let p = "SQLLY_GO_CK";
    let drop = vec![
        format!("DROP PROPERTY GRAPH {p}_G"),
        format!("DROP TABLE {p}_E PURGE"),
        format!("DROP TABLE {p}_V PURGE"),
    ];
    try_run(&client, &drop).await;
    run(
        &client,
        &[
            format!("CREATE TABLE {p}_V (zb NUMBER, ya NUMBER, nm VARCHAR2(9), PRIMARY KEY (zb, ya))"),
            format!("CREATE TABLE {p}_E (eid NUMBER PRIMARY KEY, s2 NUMBER, s1 NUMBER, d2 NUMBER, d1 NUMBER)"),
            format!("INSERT INTO {p}_V VALUES (1, 2, 'a')"),
            format!("INSERT INTO {p}_V VALUES (3, 4, 'b')"),
            format!("INSERT INTO {p}_E VALUES (9, 1, 2, 3, 4)"),
            "COMMIT".into(),
            format!(
                "CREATE PROPERTY GRAPH {p}_G VERTEX TABLES ({p}_V AS V KEY (ya, zb) PROPERTIES (nm, UPPER(nm) AS unm)) \
                 EDGE TABLES ({p}_E AS E KEY (eid) SOURCE KEY (s1, s2) REFERENCES V (ya, zb) \
                 DESTINATION KEY (d1, d2) REFERENCES V (ya, zb) NO PROPERTIES)"
            ),
        ],
    )
    .await;
    let g = og::load_graphs(&client, None)
        .await
        .unwrap()
        .into_iter()
        .find(|g| g.name == format!("{p}_G"))
        .unwrap();
    assert_eq!(g.vertex("V").unwrap().key, vec!["YA", "ZB"]);
    let c = &g.edge("E").unwrap().connections[0];
    assert_eq!(c.source.edge_columns, vec!["S1", "S2"]);
    assert_eq!(c.source.vertex_columns, vec!["YA", "ZB"]);

    // Expand over the composite key, with a computed property on the far side.
    let req = ExpandRequest {
        vertex_table: "V".into(),
        key: vec![Value::from(2), Value::from(1)],
        direction: ExpandDirection::Outgoing,
        edge_labels: vec![],
        limit: 10,
    };
    let res = og::expand(&client, &g, &req).await.unwrap();
    let ids: Vec<_> = res.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, vec!["V:2|1", "V:4|3"]);
    assert_eq!(res.nodes[1].properties["UNM"], Value::from("B"));

    // VERTEX_ID ids agree with expand ids.
    let sql =
        format!("SELECT * FROM GRAPH_TABLE ({p}_G MATCH (a)-[e]->(b) COLUMNS (a.nm AS a_nm))");
    let (_, gr) = og::graph_table_as_graph(&client, &sql, Some(&g))
        .await
        .unwrap();
    let ids: Vec<_> = gr.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, vec!["V:2|1", "V:4|3"]);
    assert_eq!(gr.edges[0].id, "E:9");
    try_run(&client, &drop).await;
}

#[tokio::test]
async fn live_create_ddl_round_trips() {
    let client = live!();
    let p = "SQLLY_GO_DDL";
    let mut g = with_social(&client, p).await;
    g.name = format!("{p}_COPY");
    let ddl = sqlly_intel::graph::graph_engine(sqlly_intel::graph::GraphTarget::Native(
        sqlly_lang::graph::GraphDialect::OraclePgq,
    ))
    .create_graph_ddl(&g)
    .unwrap();
    let _ = execute_batch_on_client(&client, &format!("DROP PROPERTY GRAPH {p}_COPY")).await;
    run(&client, &[ddl]).await;
    let copy = og::load_graphs(&client, None)
        .await
        .unwrap()
        .into_iter()
        .find(|x| x.name == format!("{p}_COPY"))
        .unwrap();
    assert_eq!(copy.vertex_tables.len(), 2);
    assert_eq!(copy.edge_tables.len(), 2);
    assert_eq!(
        copy.vertex("ORG").unwrap().labels[0].properties,
        g.vertex("ORG").unwrap().labels[0].properties
    );
    try_run(&client, &[format!("DROP PROPERTY GRAPH {p}_COPY")]).await;
    try_run(&client, &social_schema(p).1).await;
}

#[tokio::test]
async fn live_expand_stats_and_index_advice() {
    let client = live!();
    let p = "SQLLY_GO_EXP";
    let g = with_social(&client, p).await;

    let req = ExpandRequest {
        vertex_table: "PERSONS".into(),
        key: vec![Value::from(1)],
        direction: ExpandDirection::Both,
        edge_labels: vec![],
        limit: 25,
    };
    let res = og::expand(&client, &g, &req).await.unwrap();
    let mut ids: Vec<_> = res.nodes.iter().map(|n| n.id.clone()).collect();
    ids.sort();
    assert_eq!(ids, vec!["ORG:10", "PERSONS:1", "PERSONS:2", "PERSONS:3"]);
    let org = res.node("ORG:10").unwrap();
    assert_eq!(org.properties["TITLE"], Value::from("Acme"));
    assert_eq!(org.properties["LOUD"], Value::from("ACME"));
    assert_eq!(res.edges.len(), 3);

    let stats = og::stats(&client, &g).await.unwrap();
    let count = |k: StatsKind| {
        stats
            .iter()
            .find(|(q, _)| q.kind == k)
            .map(|(_, s)| s.rows[0][0].clone())
    };
    assert_eq!(
        count(StatsKind::VertexCount {
            vertex_table: "PERSONS".into()
        }),
        Some(CellValue::I64(4))
    );
    assert_eq!(
        count(StatsKind::EdgeCount {
            edge_table: "KNOWS".into()
        }),
        Some(CellValue::I64(3))
    );
    // Dee (4) knows nobody and works nowhere.
    assert_eq!(
        count(StatsKind::OrphanCount {
            vertex_table: "PERSONS".into()
        }),
        Some(CellValue::I64(1))
    );

    let advice = og::index_advice(&client, &g).await.unwrap();
    assert!(
        advice.iter().all(|a| a.reason != IndexReason::VertexKey),
        "primary keys are indexed: {advice:?}"
    );
    assert_eq!(advice.len(), 4, "{advice:?}");
    // The advice is valid Oracle DDL: run it, then nothing is left to advise.
    run(
        &client,
        &advice.iter().map(|a| a.ddl.clone()).collect::<Vec<_>>(),
    )
    .await;
    assert!(og::index_advice(&client, &g).await.unwrap().is_empty());
    try_run(&client, &social_schema(p).1).await;
}

#[tokio::test]
async fn live_graph_table_result_as_graph() {
    let client = live!();
    let p = "SQLLY_GO_RES";
    let g = with_social(&client, p).await;
    let sql = format!(
        "SELECT * FROM GRAPH_TABLE ({p}_SOCIAL MATCH (a IS person)-[e IS knows]->(b IS person) \
         COLUMNS (a.name AS a_name, b.name AS b_name, e.since AS e_since))"
    );
    let (set, gr) = og::graph_table_as_graph(&client, &sql, Some(&g))
        .await
        .unwrap();
    assert_eq!(set.rows.len(), 3);
    assert_eq!(gr.nodes.len(), 3);
    assert_eq!(gr.edges.len(), 3);
    let ann = gr.node("PERSONS:1").unwrap();
    assert_eq!(ann.properties["NAME"], Value::from("Ann"));
    assert!(
        gr.edges
            .iter()
            .any(|e| e.id == "KNOWS:100" && e.source == "PERSONS:1" && e.target == "PERSONS:2")
    );
    try_run(&client, &social_schema(p).1).await;
}

#[tokio::test]
async fn live_foreign_key_draft_runs() {
    let client = live!();
    let p = "SQLLY_GO_FK";
    let drop = vec![
        format!("DROP PROPERTY GRAPH {p}_DRAFT"),
        format!("DROP TABLE {p}_ITEMS PURGE"),
        format!("DROP TABLE {p}_ORDERS PURGE"),
        format!("DROP TABLE {p}_PRODUCTS PURGE"),
        format!("DROP TABLE {p}_CUSTOMERS PURGE"),
    ];
    try_run(&client, &drop).await;
    run(
        &client,
        &[
            format!("CREATE TABLE {p}_CUSTOMERS (id NUMBER PRIMARY KEY, name VARCHAR2(50))"),
            format!("CREATE TABLE {p}_PRODUCTS (id NUMBER PRIMARY KEY, title VARCHAR2(50))"),
            format!(
                "CREATE TABLE {p}_ORDERS (id NUMBER PRIMARY KEY, customer_id NUMBER REFERENCES {p}_CUSTOMERS(id), total NUMBER)"
            ),
            format!(
                "CREATE TABLE {p}_ITEMS (order_id NUMBER REFERENCES {p}_ORDERS(id), product_id NUMBER REFERENCES {p}_PRODUCTS(id), \
                 PRIMARY KEY (order_id, product_id))"
            ),
            format!("INSERT INTO {p}_CUSTOMERS VALUES (1, 'Ann')"),
            format!("INSERT INTO {p}_PRODUCTS VALUES (5, 'Pen')"),
            format!("INSERT INTO {p}_ORDERS VALUES (7, 1, 9)"),
            format!("INSERT INTO {p}_ITEMS VALUES (7, 5)"),
            "COMMIT".into(),
        ],
    )
    .await;
    let tables: Vec<String> = ["CUSTOMERS", "PRODUCTS", "ORDERS", "ITEMS"]
        .iter()
        .map(|t| format!("{p}_{t}"))
        .collect();
    let (g, ddl) = og::draft_from_foreign_keys(&client, None, &format!("{p}_DRAFT"), &tables)
        .await
        .unwrap();
    assert_eq!(g.vertex_tables.len(), 3, "{ddl}");
    assert_eq!(g.edge_tables.len(), 2, "{ddl}");
    run(&client, &[ddl]).await;
    let sql = format!(
        "SELECT COUNT(*) AS n FROM GRAPH_TABLE ({p}_DRAFT MATCH (c IS {p}_CUSTOMERS)<-[r]-(o IS {p}_ORDERS)-[i IS {p}_ITEMS]->(x) COLUMNS (o.id AS oid))"
    );
    let rows = sqlly_engines::oracle::query_rows_on_client(&client, &sql, &[])
        .await
        .unwrap();
    assert_eq!(rows[0].rows[0][0], CellValue::I64(1));
    try_run(&client, &drop).await;
}

#[tokio::test]
async fn live_compat_issues_match_server_errors() {
    let client = live!();
    let p = "SQLLY_GO_CMP";
    let _ = with_social(&client, p).await;
    let g = format!("{p}_SOCIAL");
    let bad = [
        "(a:person)",
        "(a IS !company)",
        "(a IS person)-[e IS knows]->+(b)",
        "(a IS person)-[e IS knows]->{1,}(b)",
        "(a IS person)-[e IS knows]->?(b)",
        "(a IS person {name: 'Ann'})",
        "ANY SHORTEST (a IS person)-[e IS knows]->{1,3}(b)",
        "TRAIL (a IS person)-[e IS knows]->{1,3}(b)",
        "(a IS person)-[e IS knows]->(b) | (a IS person)-[f IS works_at]->(b)",
    ];
    for pattern in bad {
        let sql = format!(
            "SELECT COUNT(*) FROM GRAPH_TABLE ({g} MATCH {pattern} COLUMNS (JSON_SERIALIZE(VERTEX_ID(a)) AS aid))"
        );
        let issues = graph_table_issues(&sql);
        assert!(!issues.is_empty(), "not flagged: {pattern}");
        let err = sqlly_engines::oracle::query_rows_on_client(&client, &sql, &[])
            .await
            .expect_err(pattern)
            .to_string();
        assert!(err.contains("ORA-"), "{pattern}: {err}");
    }
    let good = [
        "(a IS person|company)",
        "(a IS person)-[e IS knows]-(b IS person)",
        "(a IS person)-[e IS knows]->{1,3}(b IS person)",
        "(a IS person)-[e IS knows]->{0,1}(b IS person)",
        "p = (a IS person)-[e IS knows]->(b IS person)",
    ];
    for pattern in good {
        let sql = format!(
            "SELECT COUNT(*) FROM GRAPH_TABLE ({g} MATCH {pattern} COLUMNS (JSON_SERIALIZE(VERTEX_ID(a)) AS aid))"
        );
        assert!(graph_table_issues(&sql).is_empty(), "flagged: {pattern}");
        sqlly_engines::oracle::query_rows_on_client(&client, &sql, &[])
            .await
            .unwrap_or_else(|e| panic!("{pattern}: {e}"));
    }
    try_run(&client, &social_schema(p).1).await;
}

#[test]
fn url_parsing() {
    let t = parse_url("oracle://graph:p@ss:w@10.0.0.2:55621/FREEPDB1").unwrap();
    assert_eq!(t.user, "graph");
    assert_eq!(t.password, "p@ss:w");
    assert_eq!(t.host, "10.0.0.2");
    assert_eq!(t.port, 55621);
    assert_eq!(t.service, "FREEPDB1");
    assert_eq!(parse_url("oracle://u:p@h/S").unwrap().port, 1521);
    assert!(parse_url("postgres://u:p@h/S").is_none());
}

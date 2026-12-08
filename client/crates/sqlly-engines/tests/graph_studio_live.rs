//! Live differential tests for the Graph Studio compiler: every compiled
//! query runs on a real server through the app's own drivers
//! (`open_client` + `query_rows_on_client`), its rows go through
//! `apply_mapping`, and the resulting graph is compared with a hand-written
//! reference query's answer.
//!
//! Server tests skip unless their variable is set (the same names as the
//! core graph live tests where they exist):
//! - `SQLLY_GRAPH_SQLSERVER_URL` `sqlserver://sa:pw@host:port` (native graph
//!   and relational, database `studio_s1`)
//! - `SQLLY_GRAPH_PG_URL` `postgres://user:pw@host:port` (PostgreSQL 19
//!   SQL/PGQ and relational, database `studio_s1`)
//! - `SQLLY_GRAPH_AGE_URL` `postgres://user:pw@host:port/db` (Apache AGE,
//!   graph `studio_s1`)
//! - `SQLLY_GRAPH_ORACLE_URL` `oracle://user:pw@host:port/service` (Oracle
//!   23ai SQL/PGQ, the user's own schema)
//! - `SQLLY_GRAPH_FALKORDB_URL` `redis://host:port` (graph key `studio_s1`)
//! - `SQLLY_STUDIO_MYSQL_URL` `mysql://user:pw@host:port/studio_s1`
//!
//! SQLite and DuckDB use temporary files and always run. Fixtures only
//! ever touch databases, schemas, users and graphs named `studio_s1`.

#![cfg(not(target_arch = "wasm32"))]
#![recursion_limit = "256"]

use serde_json::{Value, json};
use sqlly_core::{
    ConnectionProfile, DatabaseType, MaterializedResultSet, SecretProvider, SecretRef,
};
use sqlly_engines::{duckdb, mysql, oracle, pg, redis, sqlite, tds};
use sqlly_intel::graph::catalog::CatalogResult;
use sqlly_intel::graph::result::cell_to_value;
use sqlly_intel::graph::studio::compile::{CompiledQuery, apply_mapping, compile};
use sqlly_intel::graph::studio::identity::{KeyValue, NodeIdentity, SourceScope};
use sqlly_intel::graph::studio::ir::{
    CompareOp, Direction, ExpandSpec, FetchSpec, Limits, PathSpec, PatternEdge, PatternNode,
    PatternSpec, Predicate, Projection, SearchSpec, StudioQuery,
};
use sqlly_intel::graph::studio::native::{
    from_property_graph, parse_sqlserver_schema, sqlserver_catalog_queries,
};
use sqlly_intel::graph::studio::probe::{probe_queries, target_from_probe};
use sqlly_intel::graph::studio::scene::GraphDelta;
use sqlly_intel::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, StudioSchema, TypeId,
};
use sqlly_intel::graph::studio::target::{StudioCapabilities, StudioTarget};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable,
};
use std::collections::{BTreeMap, BTreeSet};

// ---- connections ----------------------------------------------------------

/// One catalog result set: query id, columns, rows.
type RawResult = (
    String,
    Vec<sqlly_core::ResultColumn>,
    Vec<Vec<sqlly_core::CellValue>>,
);

enum Conn {
    Tds(Box<tokio::sync::Mutex<tds::TdsClient>>),
    Pg(pg::PgClient),
    My(mysql::MySqlClient),
    Lite(sqlite::SqliteClient),
    Duck(duckdb::DuckDbClient),
    Ora(oracle::OracleClient),
    Redis(redis::RedisClient),
}

struct Rows {
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
}

fn rows_of(set: MaterializedResultSet) -> Rows {
    Rows {
        columns: set.columns.iter().map(|c| c.name.clone()).collect(),
        rows: set
            .rows
            .iter()
            .map(|r| r.iter().map(cell_to_value).collect())
            .collect(),
    }
}

impl Conn {
    async fn query(&self, sql: &str) -> Result<Rows, String> {
        let sets = match self {
            Conn::Tds(c) => tds::query_rows_on_client(&mut *c.lock().await, sql, &[]).await,
            Conn::Pg(c) => pg::query_rows_on_client(c, sql, &[]).await,
            Conn::My(c) => mysql::query_rows_on_client(c, sql, &[]).await,
            Conn::Lite(c) => sqlite::query_rows_on_client(c, sql, &[]).await,
            Conn::Duck(c) => duckdb::query_rows_on_client(c, sql, &[]).await,
            Conn::Ora(c) => oracle::query_rows_on_client(c, sql, &[]).await,
            Conn::Redis(c) => redis::query_rows_on_client(c, sql).await.map(|s| vec![s]),
        }
        .map_err(|e| format!("{e}\n--- SQL ---\n{sql}"))?;
        Ok(sets.into_iter().last().map(rows_of).unwrap_or(Rows {
            columns: vec![],
            rows: vec![],
        }))
    }

    async fn exec(&self, sql: &str) {
        let r = match self {
            Conn::Tds(c) => tds::execute_batch_on_client(&mut *c.lock().await, sql).await,
            Conn::Pg(c) => pg::execute_batch_on_client(c, sql).await,
            Conn::My(c) => mysql::execute_batch_on_client(c, sql).await,
            Conn::Lite(c) => sqlite::execute_batch_on_client(c, sql).await,
            Conn::Duck(c) => duckdb::execute_batch_on_client(c, sql).await,
            Conn::Ora(c) => oracle::execute_batch_on_client(c, sql).await,
            Conn::Redis(c) => redis::query_rows_on_client(c, sql).await.map(|_| ()),
        };
        r.unwrap_or_else(|e| panic!("fixture statement failed: {e}\n{sql}"));
    }
}

fn url_env(var: &str) -> Option<url::Url> {
    let v = std::env::var(var).ok().filter(|v| !v.is_empty())?;
    url::Url::parse(&v).ok()
}

fn decode(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={s}").as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
}

fn profile(
    u: &url::Url,
    db: DatabaseType,
    default_port: u16,
    database: Option<&str>,
) -> ConnectionProfile {
    let mut p = ConnectionProfile::sql_login(
        "studio-live",
        u.host_str().unwrap_or("localhost"),
        decode(u.username()),
        SecretRef {
            provider: SecretProvider::InMemory,
            key: decode(u.password().unwrap_or("")),
        },
    );
    p.port = u.port().unwrap_or(default_port);
    p.database_type = db;
    p.database = database
        .map(str::to_string)
        .or_else(|| Some(u.path().trim_start_matches('/').to_string()).filter(|s| !s.is_empty()));
    p.encrypt = false;
    p.trust_server_certificate = true;
    p
}

async fn sqlserver(database: &str) -> Option<Conn> {
    let u = url_env("SQLLY_GRAPH_SQLSERVER_URL")?;
    let p = profile(&u, DatabaseType::SqlServer, 1433, Some(database));
    Some(Conn::Tds(Box::new(tokio::sync::Mutex::new(
        tds::open_client(&p).await.expect("SQL Server"),
    ))))
}

async fn postgres(var: &str, database: Option<&str>) -> Option<Conn> {
    let u = url_env(var)?;
    let p = profile(&u, DatabaseType::Postgres, 5432, database);
    Some(Conn::Pg(pg::open_client(&p).await.expect("PostgreSQL")))
}

// ---- schema helpers ---------------------------------------------------------

fn scope() -> SourceScope {
    SourceScope::new("live", "studio_s1")
}

fn prop(name: &str, ty: &str, nullable: bool) -> PropertyInfo {
    PropertyInfo {
        name: name.into(),
        data_type: Some(ty.into()),
        nullable,
        wide: false,
        indexed: false,
    }
}

fn limits(rows: u32) -> Limits {
    Limits {
        rows,
        offset: 0,
        timeout_secs: 30,
    }
}

fn nid(t: &str, key: Vec<KeyValue>) -> NodeIdentity {
    NodeIdentity::new(scope(), t, key)
}

fn int(i: i64) -> KeyValue {
    KeyValue::Int(i)
}

/// Run every statement of a compiled request and merge the deltas.
async fn run(conn: &Conn, compiled: &[CompiledQuery]) -> GraphDelta {
    let mut delta = GraphDelta::default();
    for q in compiled {
        let rows = conn.query(&q.sql).await.unwrap_or_else(|e| panic!("{e}"));
        delta.merge(apply_mapping(
            &q.mapping,
            &scope(),
            &rows.columns,
            &rows.rows,
        ));
    }
    delta
}

async fn run_q(
    conn: &Conn,
    q: &StudioQuery,
    schema: &StudioSchema,
    target: &StudioTarget,
) -> GraphDelta {
    let compiled = compile(q, schema, target).unwrap_or_else(|e| panic!("compile {q:?}: {e}"));
    run(conn, &compiled).await
}

fn key_text(k: &[KeyValue]) -> String {
    k.iter()
        .map(KeyValue::display)
        .collect::<Vec<_>>()
        .join("|")
}

fn node_keys(d: &GraphDelta, type_id: &str) -> BTreeSet<String> {
    d.nodes
        .iter()
        .filter(|n| n.id.type_id == type_id)
        .map(|n| key_text(&n.id.key))
        .collect()
}

/// (edge type, source key, target key, edge key) of every edge.
fn edge_set(d: &GraphDelta) -> BTreeSet<(String, String, String, String)> {
    d.edges
        .iter()
        .map(|e| {
            let key = match &e.id {
                sqlly_intel::graph::studio::identity::EdgeIdentity::Native { key, .. } => {
                    key_text(key)
                }
                sqlly_intel::graph::studio::identity::EdgeIdentity::Virtual { row, .. } => {
                    key_text(row)
                }
                sqlly_intel::graph::studio::identity::EdgeIdentity::Mapped { key, .. } => {
                    key_text(key)
                }
            };
            (
                e.type_id.0.clone(),
                key_text(&e.id.source().key),
                key_text(&e.id.target().key),
                key,
            )
        })
        .collect()
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Reference rows as tuples of text.
async fn reference(conn: &Conn, sql: &str) -> BTreeSet<Vec<String>> {
    let r = conn
        .query(sql)
        .await
        .unwrap_or_else(|e| panic!("reference: {e}"));
    r.rows
        .iter()
        .map(|row| row.iter().map(text).collect())
        .collect()
}

fn tuples(
    edges: &BTreeSet<(String, String, String, String)>,
    ty: &str,
    with_key: bool,
) -> BTreeSet<Vec<String>> {
    edges
        .iter()
        .filter(|e| e.0 == ty)
        .map(|e| {
            let mut v = vec![e.1.clone(), e.2.clone()];
            if with_key {
                v.push(e.3.clone());
            }
            v
        })
        .collect()
}

/// Every simple path from `from` to `to` with `min..=max` edges over
/// `edges` (src, dst, edge key), optionally ignoring direction. The
/// hand-written reference for path queries.
fn simple_paths(
    edges: &[(String, String, String)],
    from: &str,
    to: &str,
    min: usize,
    max: usize,
    both: bool,
) -> BTreeSet<(Vec<String>, Vec<String>)> {
    let mut adj: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for (s, d, k) in edges {
        adj.entry(s).or_default().push((d, k));
        if both && s != d {
            adj.entry(d).or_default().push((s, k));
        }
    }
    let mut out = BTreeSet::new();
    let mut stack = vec![(vec![from.to_string()], Vec::<String>::new())];
    while let Some((nodes, es)) = stack.pop() {
        let last = nodes.last().unwrap().clone();
        if last == to && es.len() >= min && !es.is_empty() {
            out.insert((nodes.clone(), es.clone()));
            continue;
        }
        if es.len() >= max {
            continue;
        }
        for (d, k) in adj.get(last.as_str()).cloned().unwrap_or_default() {
            if nodes.iter().any(|n| n == d) && !(d == to && to == from) {
                continue;
            }
            let mut n2 = nodes.clone();
            n2.push(d.to_string());
            let mut e2 = es.clone();
            e2.push(k.to_string());
            stack.push((n2, e2));
        }
    }
    out
}

fn delta_paths(d: &GraphDelta) -> BTreeSet<(Vec<String>, Vec<String>)> {
    d.paths
        .iter()
        .map(|p| {
            (
                p.nodes.iter().map(|n| key_text(&n.key)).collect(),
                p.edges
                    .iter()
                    .map(|e| match e {
                        sqlly_intel::graph::studio::identity::EdgeIdentity::Native {
                            key, ..
                        } => key_text(key),
                        sqlly_intel::graph::studio::identity::EdgeIdentity::Virtual {
                            row,
                            source,
                            target,
                            ..
                        } => {
                            if row.is_empty() {
                                format!("{}>{}", key_text(&source.key), key_text(&target.key))
                            } else {
                                key_text(row)
                            }
                        }
                        sqlly_intel::graph::studio::identity::EdgeIdentity::Mapped {
                            key, ..
                        } => key_text(key),
                    })
                    .collect(),
            )
        })
        .collect()
}

// ---- relational fixture -----------------------------------------------------

/// DDL for the relational fixture in one dialect. `q` quotes identifiers.
fn relational_ddl(db: DatabaseType, prefix: &str) -> Vec<String> {
    let q = |s: &str| match db {
        DatabaseType::SqlServer => format!("[{}]", s.replace(']', "]]")),
        DatabaseType::MySql => format!("`{}`", s.replace('`', "``")),
        _ => format!("\"{}\"", s.replace('"', "\"\"")),
    };
    let t = |s: &str| format!("{prefix}{}", q(s));
    let vc = if db == DatabaseType::SqlServer {
        "nvarchar"
    } else {
        "varchar"
    };
    let weird = "we]ird \"T\"";
    let mut out = vec![
        format!(
            "CREATE TABLE {} (CustomerId int NOT NULL PRIMARY KEY, Name {vc}(50) NOT NULL)",
            t("Customer")
        ),
        format!(
            "CREATE TABLE {} (RegionCode {vc}(10) NOT NULL, CountryCode {vc}(10) NOT NULL, Name {vc}(50) NULL, PRIMARY KEY (RegionCode, CountryCode))",
            t("Region")
        ),
        format!(
            "CREATE TABLE {} (OrderId int NOT NULL PRIMARY KEY, CustomerId int NULL, ShipRegion {vc}(10) NULL, ShipCountry {vc}(10) NULL, \
             CONSTRAINT FK_Order_Customer FOREIGN KEY (CustomerId) REFERENCES {} (CustomerId), \
             CONSTRAINT FK_Order_Region FOREIGN KEY (ShipRegion, ShipCountry) REFERENCES {} (RegionCode, CountryCode))",
            t("Order"),
            t("Customer"),
            t("Region")
        ),
        format!(
            "CREATE TABLE {} (ProductId int NOT NULL PRIMARY KEY, Name {vc}(50) NOT NULL)",
            t("Product")
        ),
        format!(
            "CREATE TABLE {} (LineId int NOT NULL PRIMARY KEY, OrderId int NOT NULL, ProductId int NOT NULL, Qty int NULL, \
             FOREIGN KEY (OrderId) REFERENCES {} (OrderId), FOREIGN KEY (ProductId) REFERENCES {} (ProductId))",
            t("OrderLine"),
            t("Order"),
            t("Product")
        ),
        format!(
            "CREATE TABLE {} (EmpId int NOT NULL PRIMARY KEY, Name {vc}(50) NOT NULL, ManagerId int NULL, MentorId int NULL, \
             FOREIGN KEY (ManagerId) REFERENCES {} (EmpId), FOREIGN KEY (MentorId) REFERENCES {} (EmpId))",
            t("Employee"),
            t("Employee"),
            t("Employee")
        ),
        format!(
            "CREATE TABLE {} ({} int NOT NULL PRIMARY KEY, {} {vc}(50) NULL)",
            t(weird),
            q("Id ]x"),
            q("Col \"q\"")
        ),
        format!(
            "INSERT INTO {} VALUES (1, 'Ann'), (2, 'Bob'), (3, 'O''Brien_50%')",
            t("Customer")
        ),
        format!(
            "INSERT INTO {} VALUES ('WA', 'US', 'Washington'), ('BC', 'CA', 'British Columbia'), ('WA', 'AU', 'Western Australia')",
            t("Region")
        ),
        format!(
            "INSERT INTO {} VALUES (10, 1, 'WA', 'US'), (11, 1, 'BC', 'CA'), (12, 2, NULL, NULL), (13, NULL, 'WA', NULL), (14, 2, 'WA', 'AU')",
            t("Order")
        ),
        format!(
            "INSERT INTO {} VALUES (100, 'Widget'), (101, 'Gadget')",
            t("Product")
        ),
        format!(
            "INSERT INTO {} VALUES (1, 10, 100, 3), (2, 10, 100, 7), (3, 11, 101, 1), (4, 14, 100, 9)",
            t("OrderLine")
        ),
        format!(
            "INSERT INTO {} VALUES (1, 'Root', NULL, NULL)",
            t("Employee")
        ),
        format!("INSERT INTO {} VALUES (2, 'Mid', 1, 1)", t("Employee")),
        format!("INSERT INTO {} VALUES (3, 'Leaf', 2, 1)", t("Employee")),
        format!("INSERT INTO {} VALUES (4, 'Leaf2', 2, 3)", t("Employee")),
        format!("INSERT INTO {} VALUES (9, 'Deep', 3, NULL)", t("Employee")),
        format!(
            "INSERT INTO {} VALUES (1, '''; DROP TABLE x; --'), (2, 'ok')",
            t(weird)
        ),
    ];
    // A dangling composite reference where the engine lets one exist (G35).
    match db {
        DatabaseType::SqlServer => {
            out.push(format!(
                "ALTER TABLE {} NOCHECK CONSTRAINT FK_Order_Region",
                t("Order")
            ));
            out.push(format!(
                "INSERT INTO {} VALUES (15, 3, 'ZZ', 'ZZ')",
                t("Order")
            ));
        }
        DatabaseType::MySql => {
            out.push("SET FOREIGN_KEY_CHECKS = 0".into());
            out.push(format!(
                "INSERT INTO {} VALUES (15, 3, 'ZZ', 'ZZ')",
                t("Order")
            ));
            out.push("SET FOREIGN_KEY_CHECKS = 1".into());
        }
        DatabaseType::Sqlite => {
            out.push("PRAGMA foreign_keys = OFF".into());
            out.push(format!(
                "INSERT INTO {} VALUES (15, 3, 'ZZ', 'ZZ')",
                t("Order")
            ));
            out.push("PRAGMA foreign_keys = ON".into());
        }
        _ => {}
    }
    out
}

fn fk(id: &str, from: &str, to: &str, fc: &[&str], tc: &[&str], trusted: bool) -> EdgeTypeDef {
    EdgeTypeDef {
        id: TypeId::new(id),
        name: id.into(),
        kind: EdgeTypeKind::ForeignKey {
            constraint: id.into(),
            from_columns: fc.iter().map(|c| c.to_string()).collect(),
            to_columns: tc.iter().map(|c| c.to_string()).collect(),
            nullable: true,
            trusted,
        },
        endpoints: vec![(TypeId::new(from), TypeId::new(to))],
        observed_endpoints: vec![],
        properties: vec![],
        key: vec![],
    }
}

fn relational_schema(
    schema: Option<&str>,
    case: fn(&str) -> String,
    region_trusted: bool,
) -> StudioSchema {
    let tref = |n: &str| TableRef::new(schema, n);
    let id = |n: &str| format!("rel.{n}");
    let c = |n: &str| case(n);
    let node = |n: &str, key: &[&str], cap: Option<&str>, props: Vec<PropertyInfo>| NodeTypeDef {
        id: TypeId::new(id(n)),
        name: n.into(),
        source: NodeSource::Table { table: tref(n) },
        key: key.iter().map(|k| c(k)).collect(),
        caption: cap.map(&c),
        properties: props,
        estimated_rows: None,
        editable: true,
    };
    let p = |n: &str, ty: &str, null: bool| prop(&c(n), ty, null);
    StudioSchema {
        node_types: vec![
            node(
                "Customer",
                &["CustomerId"],
                Some("Name"),
                vec![p("CustomerId", "int", false), p("Name", "varchar", false)],
            ),
            node(
                "Region",
                &["RegionCode", "CountryCode"],
                Some("Name"),
                vec![
                    p("RegionCode", "varchar", false),
                    p("CountryCode", "varchar", false),
                    p("Name", "varchar", true),
                ],
            ),
            node(
                "Order",
                &["OrderId"],
                None,
                vec![
                    p("OrderId", "int", false),
                    p("CustomerId", "int", true),
                    p("ShipRegion", "varchar", true),
                    p("ShipCountry", "varchar", true),
                ],
            ),
            node(
                "Product",
                &["ProductId"],
                Some("Name"),
                vec![p("ProductId", "int", false), p("Name", "varchar", false)],
            ),
            node(
                "Employee",
                &["EmpId"],
                Some("Name"),
                vec![
                    p("EmpId", "int", false),
                    p("Name", "varchar", false),
                    p("ManagerId", "int", true),
                    p("MentorId", "int", true),
                ],
            ),
            node(
                "we]ird \"T\"",
                &["Id ]x"],
                None,
                vec![p("Id ]x", "int", false), p("Col \"q\"", "varchar", true)],
            ),
        ],
        edge_types: vec![
            fk(
                "fk:Order.Customer",
                &id("Order"),
                &id("Customer"),
                &[&c("CustomerId")],
                &[&c("CustomerId")],
                true,
            ),
            fk(
                "fk:Order.Region",
                &id("Order"),
                &id("Region"),
                &[&c("ShipRegion"), &c("ShipCountry")],
                &[&c("RegionCode"), &c("CountryCode")],
                region_trusted,
            ),
            fk(
                "fk:Employee.Manager",
                &id("Employee"),
                &id("Employee"),
                &[&c("ManagerId")],
                &[&c("EmpId")],
                true,
            ),
            fk(
                "fk:Employee.Mentor",
                &id("Employee"),
                &id("Employee"),
                &[&c("MentorId")],
                &[&c("EmpId")],
                true,
            ),
            EdgeTypeDef {
                id: TypeId::new("jn:OrderLine"),
                name: "OrderLine".into(),
                kind: EdgeTypeKind::Junction {
                    table: tref("OrderLine"),
                    source_columns: vec![(c("OrderId"), c("OrderId"))],
                    target_columns: vec![(c("ProductId"), c("ProductId"))],
                    row_key: vec![c("LineId")],
                },
                endpoints: vec![(TypeId::new(id("Order")), TypeId::new(id("Product")))],
                observed_endpoints: vec![],
                properties: vec![p("LineId", "int", false), p("Qty", "int", true)],
                key: vec![],
            },
        ],
        ..StudioSchema::default()
    }
}

fn same(s: &str) -> String {
    s.to_string()
}

fn lower(s: &str) -> String {
    if s.contains(' ') {
        s.to_string()
    } else {
        s.to_ascii_lowercase()
    }
}

/// The relational differential suite, identical for every engine. `t`
/// renders a fixture table reference for hand-written reference SQL.
async fn relational_suite(
    conn: &Conn,
    schema: &StudioSchema,
    target: &StudioTarget,
    t: &dyn Fn(&str) -> String,
    c: fn(&str) -> String,
    dangling: bool,
) {
    let id = |n: &str| format!("rel.{n}");
    let col = |n: &str| match target.db {
        DatabaseType::SqlServer => format!("[{}]", c(n)),
        DatabaseType::MySql => format!("`{}`", c(n)),
        _ => format!("\"{}\"", c(n)),
    };

    // Search by key and by an escaped LIKE prefix.
    let d = run_q(
        conn,
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new(id("Customer")),
            key: Some(vec![int(1)]),
            filter: None,
            limits: limits(10),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(
        node_keys(&d, &id("Customer")),
        BTreeSet::from(["1".to_string()])
    );
    let d = run_q(
        conn,
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new(id("Customer")),
            key: None,
            filter: Some(Predicate::Compare {
                alias: String::new(),
                property: c("Name"),
                op: CompareOp::StartsWith,
                value: json!("o'brien_5"),
            }),
            limits: limits(10),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(
        node_keys(&d, &id("Customer")),
        BTreeSet::from(["3".to_string()]),
        "LIKE prefix with escaped _ and %"
    );
    // G16/G17: odd identifiers, malicious literal.
    let d = run_q(
        conn,
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new(id("we]ird \"T\"")),
            key: None,
            filter: Some(Predicate::eq(
                "",
                &c("Col \"q\""),
                json!("'; DROP TABLE x; --"),
            )),
            limits: limits(10),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(
        node_keys(&d, &id("we]ird \"T\"")),
        BTreeSet::from(["1".to_string()])
    );
    // Truncation: two customers asked, three exist.
    let d = run_q(
        conn,
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new(id("Customer")),
            key: None,
            filter: None,
            limits: limits(2),
        }),
        schema,
        target,
    )
    .await;
    assert!(d.truncated);
    assert_eq!(d.nodes.len(), 2);

    // Expand outgoing from orders 10, 13, 15: FK to customer, composite FK
    // to region (13 has a NULL component: no edge, G12), junction rows.
    for (order, region, products) in [
        (10, Some("WA|US"), vec!["1", "2"]),
        (13, None, vec![]),
        (14, Some("WA|AU"), vec!["4"]),
    ] {
        let d = run_q(
            conn,
            &StudioQuery::Expand(ExpandSpec {
                from: vec![nid(&id("Order"), vec![int(order)])],
                direction: Direction::Outgoing,
                edge_types: vec![],
                target_types: vec![],
                filter: None,
                limits: limits(50),
            }),
            schema,
            target,
        )
        .await;
        let edges = edge_set(&d);
        let regions: BTreeSet<String> = edges
            .iter()
            .filter(|e| e.0 == "fk:Order.Region")
            .map(|e| e.2.clone())
            .collect();
        assert_eq!(
            regions,
            region
                .map(|r| BTreeSet::from([r.to_string()]))
                .unwrap_or_default(),
            "order {order}"
        );
        let lines: BTreeSet<String> = edges
            .iter()
            .filter(|e| e.0 == "jn:OrderLine")
            .map(|e| e.3.clone())
            .collect();
        let want: BTreeSet<String> = reference(
            conn,
            &format!(
                "SELECT {} FROM {} WHERE {} = {order}",
                col("LineId"),
                t("OrderLine"),
                col("OrderId")
            ),
        )
        .await
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
        assert_eq!(
            lines, want,
            "junction rows of order {order} stay distinct (G15)"
        );
        assert_eq!(lines, products.iter().map(|s| s.to_string()).collect());
        assert!(d.unresolved_endpoints.is_empty());
    }
    if dangling {
        let d = run_q(
            conn,
            &StudioQuery::Expand(ExpandSpec {
                from: vec![nid(&id("Order"), vec![int(15)])],
                direction: Direction::Outgoing,
                edge_types: vec![TypeId::new("fk:Order.Region")],
                target_types: vec![],
                filter: None,
                limits: limits(50),
            }),
            schema,
            target,
        )
        .await;
        assert!(
            d.edges.is_empty() && d.nodes.len() == 1,
            "no fabricated region (G35)"
        );
        assert_eq!(
            d.unresolved_endpoints.len(),
            1,
            "{:?}",
            d.unresolved_endpoints
        );
    }

    // Expand incoming to two customers, per-node limit 1 → truncated.
    let q = StudioQuery::Expand(ExpandSpec {
        from: vec![
            nid(&id("Customer"), vec![int(1)]),
            nid(&id("Customer"), vec![int(2)]),
        ],
        direction: Direction::Incoming,
        edge_types: vec![TypeId::new("fk:Order.Customer")],
        target_types: vec![],
        filter: None,
        limits: limits(5),
    });
    let d = run_q(conn, &q, schema, target).await;
    let want = reference(
        conn,
        &format!(
            "SELECT {}, {} FROM {} WHERE {} IN (1, 2)",
            col("OrderId"),
            col("CustomerId"),
            t("Order"),
            col("CustomerId")
        ),
    )
    .await;
    assert_eq!(tuples(&edge_set(&d), "fk:Order.Customer", false), want);
    let mut one = q.clone();
    if let StudioQuery::Expand(e) = &mut one {
        e.limits = limits(1);
    }
    let d = run_q(conn, &one, schema, target).await;
    assert!(d.truncated);
    assert_eq!(d.edges.len(), 2, "one per customer");

    // Both directions over two FKs between the same tables (G13).
    let d = run_q(
        conn,
        &StudioQuery::Expand(ExpandSpec {
            from: vec![nid(&id("Employee"), vec![int(2)])],
            direction: Direction::Both,
            edge_types: vec![],
            target_types: vec![],
            filter: None,
            limits: limits(50),
        }),
        schema,
        target,
    )
    .await;
    let edges = edge_set(&d);
    for (ty, column) in [
        ("fk:Employee.Manager", "ManagerId"),
        ("fk:Employee.Mentor", "MentorId"),
    ] {
        let want = reference(
            conn,
            &format!(
                "SELECT {e}, {m} FROM {t} WHERE {m} IS NOT NULL AND ({e} = 2 OR {m} = 2)",
                e = col("EmpId"),
                m = col(column),
                t = t("Employee")
            ),
        )
        .await;
        assert_eq!(tuples(&edges, ty, false), want, "{ty}");
    }

    // Pattern: customer <- order -> product, filtered on junction payload.
    let d = run_q(
        conn,
        &StudioQuery::Pattern(PatternSpec {
            nodes: vec![
                PatternNode {
                    alias: "c".into(),
                    node_type: TypeId::new(id("Customer")),
                    identity: None,
                },
                PatternNode {
                    alias: "o".into(),
                    node_type: TypeId::new(id("Order")),
                    identity: None,
                },
                PatternNode {
                    alias: "p".into(),
                    node_type: TypeId::new(id("Product")),
                    identity: None,
                },
            ],
            edges: vec![
                PatternEdge {
                    alias: "placed".into(),
                    edge_type: TypeId::new("fk:Order.Customer"),
                    from: "o".into(),
                    to: "c".into(),
                    direction: Direction::Outgoing,
                },
                PatternEdge {
                    alias: "line".into(),
                    edge_type: TypeId::new("jn:OrderLine"),
                    from: "o".into(),
                    to: "p".into(),
                    direction: Direction::Outgoing,
                },
            ],
            filter: Some(Predicate::Or(vec![
                Predicate::Compare {
                    alias: "line".into(),
                    property: c("Qty"),
                    op: CompareOp::Gt,
                    value: json!(5),
                },
                Predicate::Not(Box::new(Predicate::Compare {
                    alias: "p".into(),
                    property: c("Name"),
                    op: CompareOp::Eq,
                    value: json!("Widget"),
                })),
            ])),
            projection: Projection::Properties(vec![("c".into(), c("Name"))]),
            limits: limits(100),
        }),
        schema,
        target,
    )
    .await;
    let want = reference(conn, &format!(
        "SELECT o.{oid}, l.{lid} FROM {o} o, {l} l, {p} p WHERE o.{cid} IS NOT NULL AND l.{oid} = o.{oid} AND p.{pid} = l.{pid} AND (l.{qty} > 5 OR NOT (p.{name} = 'Widget'))",
        oid = col("OrderId"), lid = col("LineId"), cid = col("CustomerId"), pid = col("ProductId"), qty = col("Qty"), name = col("Name"),
        o = t("Order"), l = t("OrderLine"), p = t("Product")
    )).await;
    let got: BTreeSet<Vec<String>> = edge_set(&d)
        .into_iter()
        .filter(|e| e.0 == "jn:OrderLine")
        .map(|e| vec![e.1, e.3])
        .collect();
    assert_eq!(got, want);

    // Paths: the management chain (shortest) and every simple path from
    // customer 1 to product 100 over all relationships, either direction.
    let d = run_q(
        conn,
        &StudioQuery::Path(PathSpec {
            from: nid(&id("Employee"), vec![int(9)]),
            to: nid(&id("Employee"), vec![int(1)]),
            edge_types: vec![TypeId::new("fk:Employee.Manager")],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 6,
            shortest: true,
            limits: limits(10),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(d.paths.len(), 1);
    assert_eq!(
        d.paths[0]
            .nodes
            .iter()
            .map(|n| key_text(&n.key))
            .collect::<Vec<_>>(),
        vec!["9", "3", "2", "1"]
    );
    let mut all_edges: Vec<(String, String, String)> = Vec::new();
    for (ty, from_t, from_c, to_t, to_c) in [("C", "Order", "CustomerId", "Customer", "")] {
        let _ = (ty, to_c);
        for r in reference(
            conn,
            &format!(
                "SELECT {}, {} FROM {} WHERE {} IS NOT NULL",
                col("OrderId"),
                col(from_c),
                t(from_t),
                col(from_c)
            ),
        )
        .await
        {
            all_edges.push((
                format!("rel.{from_t}#{}", r[0]),
                format!("rel.{to_t}#{}", r[1]),
                format!("{}>{}", r[0], r[1]),
            ));
        }
    }
    for r in reference(
        conn,
        &format!(
            "SELECT {}, {}, {} FROM {}",
            col("OrderId"),
            col("ProductId"),
            col("LineId"),
            t("OrderLine")
        ),
    )
    .await
    {
        all_edges.push((
            format!("rel.Order#{}", r[0]),
            format!("rel.Product#{}", r[1]),
            r[2].clone(),
        ));
    }
    for r in reference(
        conn,
        &format!(
            "SELECT o.{}, o.{}, o.{} FROM {} o, {} g WHERE g.{} = o.{} AND g.{} = o.{}",
            col("OrderId"),
            col("ShipRegion"),
            col("ShipCountry"),
            t("Order"),
            t("Region"),
            col("RegionCode"),
            col("ShipRegion"),
            col("CountryCode"),
            col("ShipCountry")
        ),
    )
    .await
    {
        all_edges.push((
            format!("rel.Order#{}", r[0]),
            format!("rel.Region#{}|{}", r[1], r[2]),
            format!("{}>{}|{}", r[0], r[1], r[2]),
        ));
    }
    let want: BTreeSet<(Vec<String>, Vec<String>)> =
        simple_paths(&all_edges, "rel.Customer#1", "rel.Product#100", 1, 4, true)
            .into_iter()
            .map(|(n, e)| {
                (
                    n.iter()
                        .map(|x| x.split('#').nth(1).unwrap().to_string())
                        .collect(),
                    e,
                )
            })
            .collect();
    let d = run_q(
        conn,
        &StudioQuery::Path(PathSpec {
            from: nid(&id("Customer"), vec![int(1)]),
            to: nid(&id("Product"), vec![int(100)]),
            edge_types: vec![
                TypeId::new("fk:Order.Customer"),
                TypeId::new("jn:OrderLine"),
                TypeId::new("fk:Order.Region"),
            ],
            direction: Direction::Both,
            min_hops: 1,
            max_hops: 4,
            shortest: false,
            limits: limits(50),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(
        delta_paths(&d),
        want,
        "simple paths match the reference enumeration"
    );
    assert!(!want.is_empty());

    // Counts.
    let d = run_q(
        conn,
        &StudioQuery::CountNeighbors {
            node: nid(&id("Employee"), vec![int(2)]),
            direction: Direction::Both,
        },
        schema,
        target,
    )
    .await;
    let counts: BTreeMap<String, u64> = d.counts.iter().map(|(t, n)| (t.0.clone(), *n)).collect();
    // Manager: 2→1 out, 3→2 and 4→2 in. Mentor: 2→1 out, nothing in.
    assert_eq!(counts.get("fk:Employee.Manager"), Some(&3));
    assert_eq!(counts.get("fk:Employee.Mentor"), Some(&1));

    // Fetch composite keys.
    let d = run_q(
        conn,
        &StudioQuery::Fetch(FetchSpec {
            nodes: vec![
                nid(
                    &id("Region"),
                    vec![KeyValue::Text("WA".into()), KeyValue::Text("US".into())],
                ),
                nid(
                    &id("Region"),
                    vec![KeyValue::Text("WA".into()), KeyValue::Text("AU".into())],
                ),
            ],
            wide: true,
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(
        node_keys(&d, &id("Region")),
        BTreeSet::from(["WA|AU".to_string(), "WA|US".to_string()])
    );
    let wa = d
        .nodes
        .iter()
        .find(|n| key_text(&n.id.key) == "WA|US")
        .unwrap();
    assert_eq!(wa.caption, "Washington");
}

fn relational_target(db: DatabaseType) -> StudioTarget {
    StudioTarget::new(
        db,
        StudioCapabilities {
            recursive_cte: true,
            ..StudioCapabilities::default()
        },
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relational_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = ConnectionProfile::sql_login(
        "studio",
        dir.path().join("s1.sqlite").to_string_lossy(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    p.database_type = DatabaseType::Sqlite;
    let conn = Conn::Lite(sqlite::open_client(&p).await.unwrap());
    for s in relational_ddl(DatabaseType::Sqlite, "") {
        conn.exec(&s).await;
    }
    let schema = relational_schema(None, same, false);
    relational_suite(
        &conn,
        &schema,
        &relational_target(DatabaseType::Sqlite),
        &|n| format!("\"{n}\""),
        same,
        true,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relational_duckdb() {
    let dir = tempfile::tempdir().unwrap();
    let mut p = ConnectionProfile::sql_login(
        "studio",
        dir.path().join("s1.duckdb").to_string_lossy(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    p.database_type = DatabaseType::DuckDb;
    let conn = Conn::Duck(duckdb::open_client(&p).await.unwrap());
    for s in relational_ddl(DatabaseType::DuckDb, "") {
        conn.exec(&s).await;
    }
    let schema = relational_schema(None, same, true);
    relational_suite(
        &conn,
        &schema,
        &relational_target(DatabaseType::DuckDb),
        &|n| format!("\"{n}\""),
        same,
        false,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relational_sqlserver() {
    let Some(master) = sqlserver("master").await else {
        return;
    };
    master
        .exec("IF DB_ID('studio_s1') IS NULL CREATE DATABASE studio_s1")
        .await;
    let conn = sqlserver("studio_s1").await.unwrap();
    conn.exec("IF SCHEMA_ID('rel') IS NOT NULL BEGIN \
        DECLARE @s nvarchar(max) = N''; \
        SELECT @s += N'ALTER TABLE ' + QUOTENAME(SCHEMA_NAME(t.schema_id)) + N'.' + QUOTENAME(t.name) + N' DROP CONSTRAINT ' + QUOTENAME(f.name) + N'; ' FROM sys.foreign_keys f JOIN sys.tables t ON t.object_id = f.parent_object_id WHERE t.schema_id = SCHEMA_ID('rel'); \
        SELECT @s += N'DROP TABLE [rel].' + QUOTENAME(name) + N'; ' FROM sys.tables WHERE schema_id = SCHEMA_ID('rel'); \
        EXEC (@s); END").await;
    conn.exec("IF SCHEMA_ID('rel') IS NULL EXEC('CREATE SCHEMA rel')")
        .await;
    for s in relational_ddl(DatabaseType::SqlServer, "[rel].") {
        conn.exec(&s).await;
    }
    let schema = relational_schema(Some("rel"), same, false);
    relational_suite(
        &conn,
        &schema,
        &relational_target(DatabaseType::SqlServer),
        &|n| format!("[rel].[{}]", n.replace(']', "]]")),
        same,
        true,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relational_postgres() {
    let Some(admin) = postgres("SQLLY_GRAPH_PG_URL", Some("postgres")).await else {
        return;
    };
    let exists = admin
        .query("SELECT 1 FROM pg_database WHERE datname = 'studio_s1'")
        .await
        .unwrap();
    if exists.rows.is_empty() {
        admin.exec("CREATE DATABASE studio_s1").await;
    }
    let conn = postgres("SQLLY_GRAPH_PG_URL", Some("studio_s1"))
        .await
        .unwrap();
    conn.exec("DROP SCHEMA IF EXISTS rel CASCADE").await;
    conn.exec("CREATE SCHEMA rel").await;
    for s in relational_ddl(DatabaseType::Postgres, "rel.") {
        // Unquoted column names fold to lower case in PostgreSQL.
        conn.exec(&s).await;
    }
    let schema = relational_schema(Some("rel"), lower, true);
    relational_suite(
        &conn,
        &schema,
        &relational_target(DatabaseType::Postgres),
        &|n| format!("rel.\"{}\"", n.replace('"', "\"\"")),
        lower,
        false,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relational_mysql() {
    let Some(u) = url_env("SQLLY_STUDIO_MYSQL_URL") else {
        return;
    };
    let p = profile(&u, DatabaseType::MySql, 3306, None);
    let conn = Conn::My(mysql::open_client(&p).await.expect("MySQL"));
    conn.exec("SET FOREIGN_KEY_CHECKS = 0").await;
    for t in [
        "OrderLine",
        "Order",
        "Region",
        "Customer",
        "Product",
        "Employee",
        "we]ird \"T\"",
    ] {
        conn.exec(&format!("DROP TABLE IF EXISTS `{t}`")).await;
    }
    conn.exec("SET FOREIGN_KEY_CHECKS = 1").await;
    for s in relational_ddl(DatabaseType::MySql, "") {
        conn.exec(&s).await;
    }
    let schema = relational_schema(None, same, false);
    relational_suite(
        &conn,
        &schema,
        &relational_target(DatabaseType::MySql),
        &|n| format!("`{}`", n.replace('`', "``")),
        same,
        true,
    )
    .await;
}

// ---- SQL Server native graph -------------------------------------------------

const MSSQL_GRAPH_FIXTURE: &[&str] = &[
    "IF OBJECT_ID('g.Account') IS NOT NULL DROP TABLE g.Account",
    "IF OBJECT_ID('g.Knows') IS NOT NULL DROP TABLE g.Knows",
    "IF OBJECT_ID('g.Likes') IS NOT NULL DROP TABLE g.Likes",
    "IF OBJECT_ID('g.Person') IS NOT NULL DROP TABLE g.Person",
    "IF OBJECT_ID('g.Tag') IS NOT NULL DROP TABLE g.Tag",
    "IF SCHEMA_ID('g') IS NULL EXEC('CREATE SCHEMA g')",
    "CREATE TABLE g.Person (PersonId int NOT NULL PRIMARY KEY, Name nvarchar(100) NOT NULL, Nick nvarchar(50) NULL) AS NODE",
    "CREATE TABLE g.Tag (TagName nvarchar(50) NULL) AS NODE",
    "CREATE TABLE g.Knows (SinceYear int NULL, CONSTRAINT EC_Studio_Knows CONNECTION (g.Person TO g.Person)) AS EDGE",
    "CREATE TABLE g.Likes (Weight int NULL) AS EDGE",
    "CREATE TABLE g.Account (AccountId int NOT NULL PRIMARY KEY, OwnerPersonId int NULL REFERENCES g.Person (PersonId))",
    "INSERT INTO g.Person (PersonId, Name, Nick) VALUES (1, N'Alice', N'al'), (2, N'Bob', NULL), (3, N'Carol', N'c''x'), (4, N'Dave', NULL), (5, N'Eve', N'e;v|e')",
    "INSERT INTO g.Tag (TagName) VALUES (N'red'), (N'blue'), (NULL)",
    "INSERT INTO g.Knows ($from_id, $to_id, SinceYear) SELECT a.$node_id, b.$node_id, v.y \
     FROM (VALUES (1, 2, 2001), (2, 3, 2002), (3, 1, NULL), (1, 2, 2010), (4, 4, 2004), (1, 4, NULL), (4, 3, 2005)) v (f, t, y) \
     JOIN g.Person a ON a.PersonId = v.f JOIN g.Person b ON b.PersonId = v.t",
    "INSERT INTO g.Likes ($from_id, $to_id, Weight) SELECT a.$node_id, t.$node_id, 5 FROM g.Person a, g.Tag t WHERE a.PersonId = 1 AND t.TagName = N'red'",
    "INSERT INTO g.Likes ($from_id, $to_id, Weight) SELECT a.$node_id, b.$node_id, 7 FROM g.Person a, g.Person b WHERE a.PersonId = 2 AND b.PersonId = 5",
    "INSERT INTO g.Likes ($from_id, $to_id, Weight) SELECT a.$node_id, t.$node_id, 1 FROM g.Person a, g.Tag t WHERE a.PersonId = 3 AND t.TagName = N'blue'",
    // Unconstrained edge left dangling (G35).
    "DELETE FROM g.Tag WHERE TagName = N'blue'",
    "INSERT INTO g.Account VALUES (100, 2), (101, 3), (102, NULL)",
];

async fn catalog_results(
    conn: &Conn,
    queries: &[sqlly_intel::graph::catalog::CatalogQuery],
) -> Vec<RawResult> {
    let mut out = Vec::new();
    for q in queries {
        let set = match conn {
            Conn::Tds(c) => tds::query_rows_on_client(&mut *c.lock().await, &q.text, &[]).await,
            Conn::Pg(c) => pg::query_rows_on_client(c, &q.text, &[]).await,
            Conn::Ora(c) => oracle::query_rows_on_client(c, &q.text, &[]).await,
            Conn::Redis(c) => redis::query_rows_on_client(c, &q.text)
                .await
                .map(|s| vec![s]),
            _ => unreachable!(),
        }
        .unwrap_or_else(|e| panic!("catalog {}: {e}", q.id))
        .into_iter()
        .last()
        .unwrap();
        out.push((q.id.clone(), set.columns, set.rows));
    }
    out
}

fn as_results(raw: &[RawResult]) -> Vec<CatalogResult<'_>> {
    raw.iter()
        .map(|(id, c, r)| CatalogResult {
            id,
            columns: c,
            rows: r,
        })
        .collect()
}

/// Load one native graph through the shared catalog, the way the Studio
/// window does (`backend::load_native_schema`): list graphs, sample
/// schemaless labels, convert.
async fn catalog_graph(conn: &Conn, dialect: GraphDialect, name: &str) -> PropertyGraph {
    use sqlly_intel::graph::registry::graph_engine;
    use sqlly_intel::graph::target::GraphTarget;
    let engine = graph_engine(GraphTarget::Native(dialect));
    let raw = catalog_results(conn, &engine.list_graphs_queries()).await;
    let graphs = engine
        .parse_graphs(&as_results(&raw))
        .unwrap_or_else(|e| panic!("{dialect:?} graphs: {e}"));
    let mut graph = graphs
        .into_iter()
        .find(|g| g.name.eq_ignore_ascii_case(name))
        .unwrap_or_else(|| panic!("{dialect:?}: graph {name} not in the catalog"));
    let samples = engine.sample_properties_queries(&graph);
    if !samples.is_empty() {
        let raw = catalog_results(conn, &samples).await;
        engine
            .apply_property_samples(&mut graph, &as_results(&raw))
            .unwrap_or_else(|e| panic!("{dialect:?} samples: {e}"));
    }
    graph
}

fn type_ids(s: &StudioSchema) -> (BTreeSet<String>, BTreeSet<String>) {
    (
        s.node_types.iter().map(|n| n.id.0.to_lowercase()).collect(),
        s.edge_types.iter().map(|e| e.id.0.to_lowercase()).collect(),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_sqlserver_graph() {
    let Some(master) = sqlserver("master").await else {
        return;
    };
    master
        .exec("IF DB_ID('studio_s1') IS NULL CREATE DATABASE studio_s1")
        .await;
    let conn = sqlserver("studio_s1").await.unwrap();
    for s in MSSQL_GRAPH_FIXTURE {
        conn.exec(s).await;
    }
    // Probe + catalog → schema, as the app does.
    let raw = catalog_results(&conn, &probe_queries(DatabaseType::SqlServer)).await;
    let target = target_from_probe(DatabaseType::SqlServer, &as_results(&raw));
    assert!(
        target.caps.sqlserver_shortest_path && target.caps.sqlserver_edge_constraints,
        "{target:?}"
    );
    let raw = catalog_results(&conn, &sqlserver_catalog_queries(&target.caps)).await;
    let mut schema = parse_sqlserver_schema(&as_results(&raw)).unwrap();
    schema.node_types.retain(|n| n.id.0.starts_with("g."));
    schema.edge_types.retain(|e| e.id.0.starts_with("g."));
    let person = schema
        .node_type(&TypeId::new("g.Person"))
        .expect("g.Person")
        .clone();
    assert_eq!(person.key, vec!["PersonId".to_string()]);
    assert!(
        schema
            .node_type(&TypeId::new("g.Tag"))
            .unwrap()
            .key
            .is_empty()
    );
    let knows = schema.edge_type(&TypeId::new("g.Knows")).unwrap();
    assert!(
        knows.connects(&person.id, &person.id),
        "edge constraint read (G01)"
    );
    assert!(
        !schema
            .edge_type(&TypeId::new("g.Likes"))
            .unwrap()
            .endpoints_known()
    );
    // Hybrid: the relational FK onto the node table.
    schema.node_types.push(NodeTypeDef {
        id: TypeId::new("g.Account"),
        name: "Account".into(),
        source: NodeSource::Table {
            table: TableRef::new(Some("g"), "Account"),
        },
        key: vec!["AccountId".into()],
        caption: None,
        properties: vec![
            prop("AccountId", "int", false),
            prop("OwnerPersonId", "int", true),
        ],
        estimated_rows: None,
        editable: true,
    });
    schema.edge_types.push(fk(
        "fk:Account.Owner",
        "g.Account",
        "g.Person",
        &["OwnerPersonId"],
        &["PersonId"],
        true,
    ));
    let p = |i: i64| nid("g.Person", vec![int(i)]);

    // Every Knows/Likes edge with endpoint keys: the reference.
    let knows_ref: Vec<(String, String, String)> = reference(&conn,
        "SELECT a.PersonId, b.PersonId, GRAPH_ID_FROM_EDGE_ID(e.$edge_id) FROM g.Person a, g.Knows e, g.Person b WHERE MATCH(a-(e)->b)").await
        .into_iter().map(|r| (r[0].clone(), r[1].clone(), r[2].clone())).collect();

    // Expand out of 1: Knows ×3 (two parallel to 2, G07), Likes → Tag red.
    let d = run_q(
        &conn,
        &StudioQuery::Expand(ExpandSpec {
            from: vec![p(1)],
            direction: Direction::Outgoing,
            edge_types: vec![],
            target_types: vec![],
            filter: None,
            limits: limits(50),
        }),
        &schema,
        &target,
    )
    .await;
    let edges = edge_set(&d);
    let want: BTreeSet<Vec<String>> = knows_ref
        .iter()
        .filter(|r| r.0 == "1")
        .map(|r| vec![r.0.clone(), r.1.clone(), r.2.clone()])
        .collect();
    assert_eq!(tuples(&edges, "g.Knows", true), want);
    assert_eq!(want.len(), 3);
    let likes: Vec<_> = edges.iter().filter(|e| e.0 == "g.Likes").collect();
    assert_eq!(likes.len(), 1);
    let red = reference(
        &conn,
        "SELECT GRAPH_ID_FROM_NODE_ID($node_id) FROM g.Tag WHERE TagName = N'red'",
    )
    .await;
    assert_eq!(
        likes[0].2,
        red.into_iter().next().unwrap()[0],
        "keyless node table: graph id identity"
    );
    // Unconstrained edge to another node table (Person 2 → Person 5) and a
    // dangling one (Person 3 → deleted tag).
    let d = run_q(
        &conn,
        &StudioQuery::Expand(ExpandSpec {
            from: vec![p(2), p(3)],
            direction: Direction::Outgoing,
            edge_types: vec![TypeId::new("g.Likes")],
            target_types: vec![],
            filter: None,
            limits: limits(50),
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(
        tuples(&edge_set(&d), "g.Likes", false),
        BTreeSet::from([vec!["2".to_string(), "5".to_string()]])
    );
    assert_eq!(
        d.unresolved_endpoints.len(),
        1,
        "{:?}",
        d.unresolved_endpoints
    );
    // Incoming with a neighbour filter; self-loop (G07).
    let d = run_q(
        &conn,
        &StudioQuery::Expand(ExpandSpec {
            from: vec![p(4), p(1)],
            direction: Direction::Incoming,
            edge_types: vec![TypeId::new("g.Knows")],
            target_types: vec![],
            filter: Some(Predicate::Compare {
                alias: String::new(),
                property: "Nick".into(),
                op: CompareOp::IsNull,
                value: json!(null),
            }),
            limits: limits(50),
        }),
        &schema,
        &target,
    )
    .await;
    let nick_null = ["2", "4"];
    let want: BTreeSet<Vec<String>> = knows_ref
        .iter()
        .filter(|r| (r.1 == "4" || r.1 == "1") && nick_null.contains(&r.0.as_str()))
        .map(|r| vec![r.0.clone(), r.1.clone(), r.2.clone()])
        .collect();
    assert_eq!(tuples(&edge_set(&d), "g.Knows", true), want);
    assert!(d.edges.iter().any(|e| e.id.is_self_loop()));

    // Hybrid pattern: native MATCH + FK join in one statement.
    let d = run_q(
        &conn,
        &StudioQuery::Pattern(PatternSpec {
            nodes: vec![
                PatternNode {
                    alias: "a".into(),
                    node_type: TypeId::new("g.Person"),
                    identity: Some(p(1)),
                },
                PatternNode {
                    alias: "b".into(),
                    node_type: TypeId::new("g.Person"),
                    identity: None,
                },
                PatternNode {
                    alias: "acct".into(),
                    node_type: TypeId::new("g.Account"),
                    identity: None,
                },
            ],
            edges: vec![
                PatternEdge {
                    alias: "k".into(),
                    edge_type: TypeId::new("g.Knows"),
                    from: "a".into(),
                    to: "b".into(),
                    direction: Direction::Outgoing,
                },
                PatternEdge {
                    alias: "own".into(),
                    edge_type: TypeId::new("fk:Account.Owner"),
                    from: "acct".into(),
                    to: "b".into(),
                    direction: Direction::Outgoing,
                },
            ],
            filter: Some(Predicate::Compare {
                alias: "k".into(),
                property: "SinceYear".into(),
                op: CompareOp::Gt,
                value: json!(2005),
            }),
            projection: Projection::Elements,
            limits: limits(100),
        }),
        &schema,
        &target,
    )
    .await;
    let want = reference(&conn, "SELECT x.AccountId, GRAPH_ID_FROM_EDGE_ID(e.$edge_id) FROM g.Person a, g.Knows e, g.Person b, g.Account x \
        WHERE MATCH(a-(e)->b) AND a.PersonId = 1 AND x.OwnerPersonId = b.PersonId AND e.SinceYear > 2005").await;
    let got: BTreeSet<Vec<String>> = d
        .edges
        .iter()
        .filter(|e| e.type_id.0 == "g.Knows")
        .flat_map(|k| {
            let ek = match &k.id {
                sqlly_intel::graph::studio::identity::EdgeIdentity::Native { key, .. } => {
                    key_text(key)
                }
                _ => String::new(),
            };
            d.edges
                .iter()
                .filter(|o| o.type_id.0 == "fk:Account.Owner" && o.id.target() == k.id.target())
                .map(move |o| vec![key_text(&o.id.source().key), ek.clone()])
        })
        .collect();
    assert_eq!(got, want);
    // Undirected pattern hop: two directed statements.
    let compiled = compile(
        &StudioQuery::Pattern(PatternSpec {
            nodes: vec![
                PatternNode {
                    alias: "a".into(),
                    node_type: TypeId::new("g.Person"),
                    identity: Some(p(4)),
                },
                PatternNode {
                    alias: "b".into(),
                    node_type: TypeId::new("g.Person"),
                    identity: None,
                },
            ],
            edges: vec![PatternEdge {
                alias: "k".into(),
                edge_type: TypeId::new("g.Knows"),
                from: "a".into(),
                to: "b".into(),
                direction: Direction::Both,
            }],
            filter: None,
            projection: Projection::Elements,
            limits: limits(100),
        }),
        &schema,
        &target,
    )
    .unwrap();
    assert_eq!(compiled.len(), 2);
    let d = run(&conn, &compiled).await;
    let want: BTreeSet<String> = knows_ref
        .iter()
        .filter(|r| r.0 == "4" || r.1 == "4")
        .map(|r| r.2.clone())
        .collect();
    assert_eq!(
        edge_set(&d)
            .iter()
            .map(|e| e.3.clone())
            .collect::<BTreeSet<_>>(),
        want
    );

    // SHORTEST_PATH 1 → 3 (two tied 2-hop paths, G20): one of them, with
    // real edges in order.
    let sp = compile(
        &StudioQuery::Path(PathSpec {
            from: p(1),
            to: p(3),
            edge_types: vec![TypeId::new("g.Knows")],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 4,
            shortest: true,
            limits: limits(10),
        }),
        &schema,
        &target,
    )
    .unwrap();
    assert!(sp[0].sql.contains("SHORTEST_PATH"));
    let d = run(&conn, &sp).await;
    assert_eq!(d.paths.len(), 1);
    let path = &d.paths[0];
    assert_eq!(path.nodes.len(), 3);
    for (i, e) in path.edges.iter().enumerate() {
        let ek = match e {
            sqlly_intel::graph::studio::identity::EdgeIdentity::Native { key, .. } => key_text(key),
            _ => panic!(),
        };
        let s = key_text(&path.nodes[i].key);
        let t = key_text(&path.nodes[i + 1].key);
        assert!(
            knows_ref.contains(&(s, t, ek)),
            "path edge {i} is a real edge between its nodes"
        );
    }
    // Recursive all-simple-paths over native + FK hops (SQL Server 2017 style).
    let all_ref = simple_paths(&knows_ref, "1", "3", 1, 3, false);
    let d = run_q(
        &conn,
        &StudioQuery::Path(PathSpec {
            from: p(1),
            to: p(3),
            edge_types: vec![TypeId::new("g.Knows")],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 3,
            shortest: false,
            limits: limits(50),
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(delta_paths(&d), all_ref);
    let t17 = StudioTarget::new(
        DatabaseType::SqlServer,
        StudioCapabilities {
            sqlserver_shortest_path: false,
            ..target.caps.clone()
        },
    );
    let d = run_q(
        &conn,
        &StudioQuery::Path(PathSpec {
            from: p(1),
            to: p(3),
            edge_types: vec![TypeId::new("g.Knows")],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 4,
            shortest: true,
            limits: limits(10),
        }),
        &schema,
        &t17,
    )
    .await;
    assert_eq!(d.paths.len(), 1);
    assert_eq!(d.paths[0].edges.len(), 2);
    // Both directions mixing the native edge and the FK (Account → Person).
    let d = run_q(
        &conn,
        &StudioQuery::Path(PathSpec {
            from: nid("g.Account", vec![int(100)]),
            to: p(4),
            edge_types: vec![],
            direction: Direction::Both,
            min_hops: 1,
            max_hops: 3,
            shortest: true,
            limits: limits(10),
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(d.paths.len(), 1);
    assert_eq!(
        d.paths[0]
            .nodes
            .iter()
            .map(|n| key_text(&n.key))
            .collect::<Vec<_>>(),
        vec!["100", "2", "1", "4"]
    );

    // Counts: Person 4, both directions: out 4→4, 4→3; in 1→4 (self-loop once).
    let d = run_q(
        &conn,
        &StudioQuery::CountNeighbors {
            node: p(4),
            direction: Direction::Both,
        },
        &schema,
        &target,
    )
    .await;
    let counts: BTreeMap<String, u64> = d.counts.iter().map(|(t, n)| (t.0.clone(), *n)).collect();
    let distinct = reference(&conn, "SELECT COUNT(*) FROM g.Knows e WHERE e.$from_id = (SELECT $node_id FROM g.Person WHERE PersonId = 4) OR e.$to_id = (SELECT $node_id FROM g.Person WHERE PersonId = 4)").await;
    assert_eq!(
        counts.get("g.Knows").map(|n| n.to_string()),
        distinct.into_iter().next().map(|r| r[0].clone())
    );
    // Search & fetch.
    let d = run_q(
        &conn,
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new("g.Person"),
            key: None,
            filter: Some(Predicate::Compare {
                alias: String::new(),
                property: "Nick".into(),
                op: CompareOp::Contains,
                value: json!(";v|"),
            }),
            limits: limits(10),
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(node_keys(&d, "g.Person"), BTreeSet::from(["5".to_string()]));
    let d = run_q(
        &conn,
        &StudioQuery::Fetch(FetchSpec {
            nodes: vec![p(3), p(5)],
            wide: true,
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(
        d.nodes
            .iter()
            .map(|n| n.caption.clone())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from(["Carol".to_string(), "Eve".to_string()])
    );
}

// ---- SQL/PGQ -----------------------------------------------------------------

fn pgq_graph(dialect: GraphDialect, upper: bool) -> PropertyGraph {
    let c = |s: &str| {
        if upper {
            s.to_ascii_uppercase()
        } else {
            s.to_string()
        }
    };
    let props = |ps: &[(&str, &str)]| {
        ps.iter()
            .map(|(n, t)| PropertyDef {
                name: c(n),
                expression: None,
                data_type: Some(t.to_string()),
            })
            .collect()
    };
    let v = |alias: &str, key: &str, ps: &[(&str, &str)]| VertexTable {
        alias: c(alias),
        table: TableRef::new(None, &c(alias)),
        key: vec![c(key)],
        labels: vec![LabelDef {
            name: c(alias),
            properties: props(ps),
        }],
    };
    let e = |alias: &str, key: &str, s: &str, d: &str, ps: &[(&str, &str)]| EdgeTable {
        alias: c(alias),
        table: TableRef::new(None, &c(alias)),
        key: vec![c(key)],
        connections: vec![EdgeConnection {
            source: EdgeEndpoint {
                vertex: c(s),
                edge_columns: vec![],
                vertex_columns: vec![],
            },
            destination: EdgeEndpoint {
                vertex: c(d),
                edge_columns: vec![],
                vertex_columns: vec![],
            },
        }],
        labels: vec![LabelDef {
            name: c(alias),
            properties: props(ps),
        }],
    };
    let num = if upper { "number" } else { "integer" };
    PropertyGraph {
        schema: None,
        name: c("studio_social"),
        dialect: Some(dialect),
        vertex_tables: vec![
            v(
                "person",
                "person_id",
                &[("person_id", num), ("name", "text"), ("nick", "text")],
            ),
            v("tag", "tag_id", &[("tag_id", num), ("tag_name", "text")]),
        ],
        edge_tables: vec![
            e(
                "knows",
                "knows_id",
                "person",
                "person",
                &[
                    ("knows_id", num),
                    ("src", num),
                    ("dst", num),
                    ("since_year", num),
                ],
            ),
            e(
                "likes",
                "likes_id",
                "person",
                "tag",
                &[
                    ("likes_id", num),
                    ("person_id", num),
                    ("tag_id", num),
                    ("weight", num),
                ],
            ),
        ],
    }
}

const PGQ_DATA: &[&str] = &[
    "INSERT INTO person VALUES (1, 'Alice', 'al')",
    "INSERT INTO person VALUES (2, 'Bob', NULL)",
    "INSERT INTO person VALUES (3, 'Carol', 'c''x')",
    "INSERT INTO person VALUES (4, 'Dave', NULL)",
    "INSERT INTO person VALUES (5, 'Eve', 'e;v|e')",
    "INSERT INTO tag VALUES (1, 'red')",
    "INSERT INTO tag VALUES (2, 'blue')",
    "INSERT INTO knows VALUES (1, 1, 2, 2001)",
    "INSERT INTO knows VALUES (2, 2, 3, 2002)",
    "INSERT INTO knows VALUES (3, 3, 1, NULL)",
    "INSERT INTO knows VALUES (4, 1, 2, 2010)",
    "INSERT INTO knows VALUES (5, 4, 4, 2004)",
    "INSERT INTO knows VALUES (6, 1, 4, NULL)",
    "INSERT INTO knows VALUES (7, 4, 3, 2005)",
    "INSERT INTO likes VALUES (1, 1, 1, 5)",
    "INSERT INTO likes VALUES (2, 3, 2, 8)",
];

const PGQ_CREATE: &str = "CREATE PROPERTY GRAPH studio_social VERTEX TABLES (person KEY (person_id), tag KEY (tag_id)) EDGE TABLES (\
    knows KEY (knows_id) SOURCE KEY (src) REFERENCES person (person_id) DESTINATION KEY (dst) REFERENCES person (person_id), \
    likes KEY (likes_id) SOURCE KEY (person_id) REFERENCES person (person_id) DESTINATION KEY (tag_id) REFERENCES tag (tag_id))";

/// The SQL/PGQ differential suite (PostgreSQL 19, Oracle).
async fn pgq_suite(conn: &Conn, schema: &StudioSchema, target: &StudioTarget, knows_table: &str) {
    let ty = |s: &str| format!("pgq:{}", s);
    let names: Vec<String> = schema.node_types.iter().map(|n| n.id.0.clone()).collect();
    let person = names
        .iter()
        .find(|n| n.to_ascii_lowercase().ends_with(".person"))
        .unwrap()
        .clone();
    let tag = names
        .iter()
        .find(|n| n.to_ascii_lowercase().ends_with(".tag"))
        .unwrap()
        .clone();
    let enames: Vec<String> = schema.edge_types.iter().map(|n| n.id.0.clone()).collect();
    let knows = enames
        .iter()
        .find(|n| n.to_ascii_lowercase().ends_with(".knows"))
        .unwrap()
        .clone();
    let likes = enames
        .iter()
        .find(|n| n.to_ascii_lowercase().ends_with(".likes"))
        .unwrap()
        .clone();
    let _ = ty;
    let col = |n: &str| {
        if target.db == DatabaseType::Oracle {
            n.to_ascii_uppercase()
        } else {
            n.to_string()
        }
    };
    let p = |i: i64| nid(&person, vec![int(i)]);
    let knows_ref: Vec<(String, String, String)> = reference(
        conn,
        &format!("SELECT src, dst, knows_id FROM {knows_table}"),
    )
    .await
    .into_iter()
    .map(|r| (r[0].clone(), r[1].clone(), r[2].clone()))
    .collect();

    let d = run_q(
        conn,
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new(&person),
            key: None,
            filter: Some(Predicate::Or(vec![
                Predicate::Compare {
                    alias: String::new(),
                    property: col("name"),
                    op: CompareOp::StartsWith,
                    value: json!("a"),
                },
                Predicate::Not(Box::new(Predicate::Compare {
                    alias: String::new(),
                    property: col("nick"),
                    op: CompareOp::IsNull,
                    value: json!(null),
                })),
            ])),
            limits: limits(10),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(
        node_keys(&d, &person),
        ["1", "3", "5"].iter().map(|s| s.to_string()).collect()
    );
    let d = run_q(
        conn,
        &StudioQuery::Fetch(FetchSpec {
            nodes: vec![p(3)],
            wide: true,
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(d.nodes[0].caption, "Carol");

    for dir in [Direction::Outgoing, Direction::Incoming] {
        let d = run_q(
            conn,
            &StudioQuery::Expand(ExpandSpec {
                from: vec![p(1), p(4)],
                direction: dir,
                edge_types: vec![TypeId::new(&knows)],
                target_types: vec![],
                filter: None,
                limits: limits(50),
            }),
            schema,
            target,
        )
        .await;
        let want: BTreeSet<Vec<String>> = knows_ref
            .iter()
            .filter(|r| {
                if dir == Direction::Outgoing {
                    r.0 == "1" || r.0 == "4"
                } else {
                    r.1 == "1" || r.1 == "4"
                }
            })
            .map(|r| vec![r.0.clone(), r.1.clone(), r.2.clone()])
            .collect();
        assert_eq!(tuples(&edge_set(&d), &knows, true), want, "{dir:?}");
    }
    let d = run_q(
        conn,
        &StudioQuery::Expand(ExpandSpec {
            from: vec![p(1)],
            direction: Direction::Outgoing,
            edge_types: vec![],
            target_types: vec![],
            filter: None,
            limits: limits(1),
        }),
        schema,
        target,
    )
    .await;
    assert!(d.truncated);

    // Chain pattern and a branching (star) pattern.
    let d = run_q(
        conn,
        &StudioQuery::Pattern(PatternSpec {
            nodes: vec![
                PatternNode {
                    alias: "a".into(),
                    node_type: TypeId::new(&person),
                    identity: None,
                },
                PatternNode {
                    alias: "b".into(),
                    node_type: TypeId::new(&person),
                    identity: None,
                },
                PatternNode {
                    alias: "t".into(),
                    node_type: TypeId::new(&tag),
                    identity: None,
                },
            ],
            edges: vec![
                PatternEdge {
                    alias: "k".into(),
                    edge_type: TypeId::new(&knows),
                    from: "a".into(),
                    to: "b".into(),
                    direction: Direction::Outgoing,
                },
                PatternEdge {
                    alias: "l".into(),
                    edge_type: TypeId::new(&likes),
                    from: "b".into(),
                    to: "t".into(),
                    direction: Direction::Outgoing,
                },
            ],
            filter: Some(Predicate::Not(Box::new(Predicate::Compare {
                alias: "a".into(),
                property: col("name"),
                op: CompareOp::Eq,
                value: json!("Bob"),
            }))),
            projection: Projection::Elements,
            limits: limits(100),
        }),
        schema,
        target,
    )
    .await;
    let got: BTreeSet<String> = edge_set(&d)
        .into_iter()
        .filter(|e| e.0 == knows)
        .map(|e| e.3)
        .collect();
    // knows into a person who likes something (1 and 3), source not Bob.
    let want: BTreeSet<String> = knows_ref
        .iter()
        .filter(|r| (r.1 == "1" || r.1 == "3") && r.0 != "2")
        .map(|r| r.2.clone())
        .collect();
    assert_eq!(got, want);
    let star = StudioQuery::Pattern(PatternSpec {
        nodes: vec![
            PatternNode {
                alias: "a".into(),
                node_type: TypeId::new(&person),
                identity: None,
            },
            PatternNode {
                alias: "b".into(),
                node_type: TypeId::new(&person),
                identity: None,
            },
            PatternNode {
                alias: "t".into(),
                node_type: TypeId::new(&tag),
                identity: None,
            },
            PatternNode {
                alias: "c".into(),
                node_type: TypeId::new(&person),
                identity: None,
            },
        ],
        edges: vec![
            PatternEdge {
                alias: "k".into(),
                edge_type: TypeId::new(&knows),
                from: "a".into(),
                to: "b".into(),
                direction: Direction::Outgoing,
            },
            PatternEdge {
                alias: "l".into(),
                edge_type: TypeId::new(&likes),
                from: "a".into(),
                to: "t".into(),
                direction: Direction::Outgoing,
            },
            PatternEdge {
                alias: "k2".into(),
                edge_type: TypeId::new(&knows),
                from: "c".into(),
                to: "a".into(),
                direction: Direction::Outgoing,
            },
        ],
        filter: None,
        projection: Projection::Properties(vec![("a".into(), col("name"))]),
        limits: limits(100),
    });
    let d = run_q(conn, &star, schema, target).await;
    // a likes something and knows someone and is known: only 1 and 3.
    let a_keys: BTreeSet<String> = edge_set(&d)
        .into_iter()
        .filter(|e| e.0 == likes)
        .map(|e| e.1)
        .collect();
    assert_eq!(a_keys, BTreeSet::from(["1".to_string(), "3".to_string()]));

    // Paths.
    let shortest = run_q(
        conn,
        &StudioQuery::Path(PathSpec {
            from: p(1),
            to: p(3),
            edge_types: vec![TypeId::new(&knows)],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 4,
            shortest: true,
            limits: limits(10),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(shortest.paths.len(), 1);
    assert_eq!(shortest.paths[0].edges.len(), 2);
    let all_ref = simple_paths(&knows_ref, "1", "3", 1, 3, true);
    let d = run_q(
        conn,
        &StudioQuery::Path(PathSpec {
            from: p(1),
            to: p(3),
            edge_types: vec![TypeId::new(&knows)],
            direction: Direction::Both,
            min_hops: 1,
            max_hops: 3,
            shortest: false,
            limits: limits(100),
        }),
        schema,
        target,
    )
    .await;
    assert_eq!(delta_paths(&d), all_ref);

    let d = run_q(
        conn,
        &StudioQuery::CountNeighbors {
            node: p(4),
            direction: Direction::Both,
        },
        schema,
        target,
    )
    .await;
    let counts: BTreeMap<String, u64> = d.counts.iter().map(|(t, n)| (t.0.clone(), *n)).collect();
    assert_eq!(counts.get(&knows), Some(&3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pgq_postgres19() {
    let Some(admin) = postgres("SQLLY_GRAPH_PG_URL", Some("postgres")).await else {
        return;
    };
    if admin
        .query("SELECT 1 FROM pg_database WHERE datname = 'studio_s1'")
        .await
        .unwrap()
        .rows
        .is_empty()
    {
        admin.exec("CREATE DATABASE studio_s1").await;
    }
    let conn = postgres("SQLLY_GRAPH_PG_URL", Some("studio_s1"))
        .await
        .unwrap();
    let raw = catalog_results(&conn, &probe_queries(DatabaseType::Postgres)).await;
    let target = target_from_probe(DatabaseType::Postgres, &as_results(&raw));
    assert!(target.has_native(GraphDialect::PgPgq), "{target:?}");
    conn.exec("DROP SCHEMA IF EXISTS pgq CASCADE").await;
    conn.exec("CREATE SCHEMA pgq").await;
    conn.exec("SET search_path = pgq").await;
    for s in [
        "CREATE TABLE pgq.person (person_id int PRIMARY KEY, name text NOT NULL, nick text)",
        "CREATE TABLE pgq.tag (tag_id int PRIMARY KEY, tag_name text)",
        "CREATE TABLE pgq.knows (knows_id int PRIMARY KEY, src int NOT NULL REFERENCES pgq.person, dst int NOT NULL REFERENCES pgq.person, since_year int)",
        "CREATE TABLE pgq.likes (likes_id int PRIMARY KEY, person_id int NOT NULL REFERENCES pgq.person, tag_id int NOT NULL REFERENCES pgq.tag, weight int)",
    ] {
        conn.exec(s).await;
    }
    for s in PGQ_DATA {
        conn.exec(&s.replace("INTO ", "INTO pgq.")).await;
    }
    conn.exec(
        &PGQ_CREATE
            .replace("GRAPH studio_social", "GRAPH pgq.studio_social")
            .replace("(person ", "(pgq.person ")
            .replace(", tag ", ", pgq.tag ")
            .replace("(\n    knows", "(pgq.knows")
            .replace("(    knows", "(pgq.knows")
            .replace("TABLES (knows", "TABLES (pgq.knows")
            .replace(", likes KEY", ", pgq.likes KEY")
            .replace("    likes KEY", "    pgq.likes KEY"),
    )
    .await;
    let mut g = pgq_graph(GraphDialect::PgPgq, false);
    g.schema = Some("pgq".into());
    for v in &mut g.vertex_tables {
        v.table.schema = Some("pgq".into());
    }
    for e in &mut g.edge_tables {
        e.table.schema = Some("pgq".into());
    }
    let expected = from_property_graph(&g);
    // The window reads the graph from pg_propgraph_*, not a hand-built one.
    let loaded =
        from_property_graph(&catalog_graph(&conn, GraphDialect::PgPgq, "studio_social").await);
    assert_eq!(type_ids(&loaded), type_ids(&expected));
    pgq_suite(&conn, &loaded, &target, "pgq.knows").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pgq_oracle() {
    let Some(u) = url_env("SQLLY_GRAPH_ORACLE_URL") else {
        return;
    };
    let p = profile(&u, DatabaseType::Oracle, 1521, None);
    let conn = Conn::Ora(oracle::open_client(&p).await.expect("Oracle"));
    let raw = catalog_results(&conn, &probe_queries(DatabaseType::Oracle)).await;
    let target = target_from_probe(DatabaseType::Oracle, &as_results(&raw));
    assert!(
        target.has_native(GraphDialect::OraclePgq) && target.caps.pgq_quantifiers,
        "{target:?}"
    );
    conn.exec("BEGIN EXECUTE IMMEDIATE 'DROP PROPERTY GRAPH studio_social'; EXCEPTION WHEN OTHERS THEN NULL; END;").await;
    for t in ["likes", "knows", "tag", "person"] {
        conn.exec(&format!("BEGIN EXECUTE IMMEDIATE 'DROP TABLE {t} CASCADE CONSTRAINTS PURGE'; EXCEPTION WHEN OTHERS THEN NULL; END;")).await;
    }
    for s in [
        "CREATE TABLE person (person_id NUMBER(10) PRIMARY KEY, name VARCHAR2(100) NOT NULL, nick VARCHAR2(50))",
        "CREATE TABLE tag (tag_id NUMBER(10) PRIMARY KEY, tag_name VARCHAR2(50))",
        "CREATE TABLE knows (knows_id NUMBER(10) PRIMARY KEY, src NUMBER(10) NOT NULL REFERENCES person, dst NUMBER(10) NOT NULL REFERENCES person, since_year NUMBER(4))",
        "CREATE TABLE likes (likes_id NUMBER(10) PRIMARY KEY, person_id NUMBER(10) NOT NULL REFERENCES person, tag_id NUMBER(10) NOT NULL REFERENCES tag, weight NUMBER(4))",
    ] {
        conn.exec(s).await;
    }
    for s in PGQ_DATA {
        conn.exec(s).await;
    }
    conn.exec("COMMIT").await;
    conn.exec(PGQ_CREATE).await;
    let schema = from_property_graph(&pgq_graph(GraphDialect::OraclePgq, true));
    pgq_suite(&conn, &schema, &target, "knows").await;
}

// ---- Cypher: Apache AGE and FalkorDB -----------------------------------------

const CYPHER_CREATE: &str = "CREATE (a:Person {person_id: 1, name: 'Alice', nick: 'al'}), (b:Person {person_id: 2, name: 'Bob'}), \
    (c:Person {person_id: 3, name: 'Carol', nick: 'c\\'x'}), (d:Person {person_id: 4, name: 'Dave'}), \
    (e:Person {person_id: 5, name: 'Eve', nick: 'e;v|e'}), (t:Tag {name: 'red'}), \
    (a)-[:KNOWS {since: 2001}]->(b), (b)-[:KNOWS {since: 2002}]->(c), (c)-[:KNOWS]->(a), (a)-[:KNOWS {since: 2010}]->(b), \
    (d)-[:KNOWS {since: 2004}]->(d), (a)-[:KNOWS]->(d), (d)-[:KNOWS {since: 2005}]->(c), (a)-[:LIKES {weight: 5}]->(t)";

fn cypher_graph(dialect: GraphDialect) -> PropertyGraph {
    let label = |n: &str, ps: &[&str]| LabelDef::new(n, ps);
    PropertyGraph {
        schema: None,
        name: "studio_s1".into(),
        dialect: Some(dialect),
        vertex_tables: vec![
            VertexTable {
                alias: "Person".into(),
                table: TableRef::new(None, "Person"),
                key: vec![],
                labels: vec![label("Person", &["person_id", "name", "nick"])],
            },
            VertexTable {
                alias: "Tag".into(),
                table: TableRef::new(None, "Tag"),
                key: vec![],
                labels: vec![label("Tag", &["name"])],
            },
        ],
        edge_tables: vec![
            EdgeTable {
                alias: "KNOWS".into(),
                table: TableRef::new(None, "KNOWS"),
                key: vec![],
                connections: vec![],
                labels: vec![label("KNOWS", &["since"])],
            },
            EdgeTable {
                alias: "LIKES".into(),
                table: TableRef::new(None, "LIKES"),
                key: vec![],
                connections: vec![],
                labels: vec![label("LIKES", &["weight"])],
            },
        ],
    }
}

/// `(person_id → graph id)` and every KNOWS edge `(src pid, dst pid, rel id)`.
async fn cypher_reference(
    conn: &Conn,
    age: bool,
) -> (BTreeMap<String, String>, Vec<(String, String, String)>) {
    let q = |body: &str, cols: &[&str]| {
        if age {
            let outer: Vec<String> = cols.iter().map(|c| format!("q.{c}::text AS {c}")).collect();
            format!(
                "SELECT {} FROM ({}) q",
                outer.join(", "),
                sqlly_intel::graph::engines::pg_age::cypher_call("studio_s1", body, cols)
            )
        } else {
            sqlly_intel::graph::engines::falkordb::graph_query("studio_s1", body)
        }
    };
    let ids = conn
        .query(&q(
            "MATCH (n:Person) RETURN n.person_id AS pid, id(n) AS gid",
            &["pid", "gid"],
        ))
        .await
        .unwrap();
    let ids: BTreeMap<String, String> = ids
        .rows
        .iter()
        .map(|r| (text(&r[0]), text(&r[1])))
        .collect();
    let rels = conn
        .query(&q(
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN id(a) AS a, id(b) AS b, id(r) AS r",
            &["a", "b", "r"],
        ))
        .await
        .unwrap();
    let rels = rels
        .rows
        .iter()
        .map(|r| (text(&r[0]), text(&r[1]), text(&r[2])))
        .collect();
    (ids, rels)
}

async fn cypher_suite(conn: &Conn, dialect: GraphDialect) {
    let age = dialect == GraphDialect::PgAge;
    let schema = from_property_graph(&cypher_graph(dialect));
    let target = StudioTarget::new(
        if age {
            DatabaseType::Postgres
        } else {
            DatabaseType::Redis
        },
        StudioCapabilities {
            native: vec![dialect],
            ..StudioCapabilities::default()
        },
    );
    let (ids, knows_ref) = cypher_reference(conn, age).await;
    let p = |pid: i64| {
        nid(
            "Person",
            vec![KeyValue::Opaque(ids[&pid.to_string()].clone())],
        )
    };
    let pid_of: BTreeMap<String, String> =
        ids.iter().map(|(k, v)| (v.clone(), k.clone())).collect();

    let d = run_q(
        conn,
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new("Person"),
            key: None,
            filter: Some(Predicate::Or(vec![
                Predicate::Compare {
                    alias: String::new(),
                    property: "name".into(),
                    op: CompareOp::StartsWith,
                    value: json!("a"),
                },
                Predicate::Compare {
                    alias: String::new(),
                    property: "nick".into(),
                    op: CompareOp::Contains,
                    value: json!("'x"),
                },
            ])),
            limits: limits(10),
        }),
        &schema,
        &target,
    )
    .await;
    let found: BTreeSet<String> = d
        .nodes
        .iter()
        .map(|n| pid_of[&key_text(&n.id.key)].clone())
        .collect();
    assert_eq!(found, BTreeSet::from(["1".to_string(), "3".to_string()]));
    assert!(d.nodes.iter().any(|n| n.caption == "Carol"));

    let d = run_q(
        conn,
        &StudioQuery::Fetch(FetchSpec {
            nodes: vec![p(5)],
            wide: true,
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(d.nodes[0].caption, "Eve");

    for dir in [Direction::Outgoing, Direction::Incoming] {
        let d = run_q(
            conn,
            &StudioQuery::Expand(ExpandSpec {
                from: vec![p(1), p(4)],
                direction: dir,
                edge_types: vec![TypeId::new("KNOWS")],
                target_types: vec![],
                filter: None,
                limits: limits(50),
            }),
            &schema,
            &target,
        )
        .await;
        let roots = [ids["1"].clone(), ids["4"].clone()];
        let want: BTreeSet<Vec<String>> = knows_ref
            .iter()
            .filter(|r| {
                if dir == Direction::Outgoing {
                    roots.contains(&r.0)
                } else {
                    roots.contains(&r.1)
                }
            })
            .map(|r| vec![r.0.clone(), r.1.clone(), r.2.clone()])
            .collect();
        assert_eq!(tuples(&edge_set(&d), "KNOWS", true), want, "{dir:?}");
    }
    // Any relationship, any label: the neighbour's label becomes its type.
    let d = run_q(
        conn,
        &StudioQuery::Expand(ExpandSpec {
            from: vec![p(1)],
            direction: Direction::Outgoing,
            edge_types: vec![],
            target_types: vec![],
            filter: None,
            limits: limits(50),
        }),
        &schema,
        &target,
    )
    .await;
    assert!(d.nodes.iter().any(|n| n.type_id.0 == "Tag"));
    assert!(d.edges.iter().any(|e| e.type_id.0 == "LIKES"));

    let d = run_q(
        conn,
        &StudioQuery::Pattern(PatternSpec {
            nodes: vec![
                PatternNode {
                    alias: "a".into(),
                    node_type: TypeId::new("Person"),
                    identity: Some(p(1)),
                },
                PatternNode {
                    alias: "b".into(),
                    node_type: TypeId::new("Person"),
                    identity: None,
                },
                PatternNode {
                    alias: "c".into(),
                    node_type: TypeId::new("Person"),
                    identity: None,
                },
            ],
            edges: vec![
                PatternEdge {
                    alias: "k1".into(),
                    edge_type: TypeId::new("KNOWS"),
                    from: "a".into(),
                    to: "b".into(),
                    direction: Direction::Outgoing,
                },
                PatternEdge {
                    alias: "k2".into(),
                    edge_type: TypeId::new("KNOWS"),
                    from: "b".into(),
                    to: "c".into(),
                    direction: Direction::Outgoing,
                },
            ],
            filter: Some(Predicate::Compare {
                alias: "c".into(),
                property: "name".into(),
                op: CompareOp::Eq,
                value: json!("Carol"),
            }),
            projection: Projection::Elements,
            limits: limits(100),
        }),
        &schema,
        &target,
    )
    .await;
    // 1→2→3 (twice, parallel first hops) and 1→4→3.
    assert_eq!(
        d.edges
            .iter()
            .filter(|e| e.id.target().key == vec![KeyValue::Opaque(ids["3"].clone())])
            .count(),
        2
    );

    let sp = run_q(
        conn,
        &StudioQuery::Path(PathSpec {
            from: p(1),
            to: p(3),
            edge_types: vec![TypeId::new("KNOWS")],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 4,
            shortest: true,
            limits: limits(10),
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(sp.paths.len(), 1);
    assert_eq!(sp.paths[0].edges.len(), 2);
    let all_ref = simple_paths(&knows_ref, &ids["1"], &ids["3"], 1, 3, true);
    let d = run_q(
        conn,
        &StudioQuery::Path(PathSpec {
            from: p(1),
            to: p(3),
            edge_types: vec![TypeId::new("KNOWS")],
            direction: Direction::Both,
            min_hops: 1,
            max_hops: 3,
            shortest: false,
            limits: limits(100),
        }),
        &schema,
        &target,
    )
    .await;
    assert_eq!(delta_paths(&d), all_ref);

    let d = run_q(
        conn,
        &StudioQuery::CountNeighbors {
            node: p(4),
            direction: Direction::Both,
        },
        &schema,
        &target,
    )
    .await;
    let counts: BTreeMap<String, u64> = d.counts.iter().map(|(t, n)| (t.0.clone(), *n)).collect();
    assert_eq!(counts.get("KNOWS"), Some(&3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cypher_age() {
    let Some(conn) = postgres("SQLLY_GRAPH_AGE_URL", None).await else {
        return;
    };
    conn.exec("LOAD 'age'").await;
    conn.exec("SET search_path = ag_catalog, \"$user\", public")
        .await;
    let exists = conn
        .query("SELECT 1 FROM ag_catalog.ag_graph WHERE name = 'studio_s1'")
        .await
        .unwrap();
    if !exists.rows.is_empty() {
        conn.query("SELECT * FROM ag_catalog.drop_graph('studio_s1', true)")
            .await
            .unwrap();
    }
    conn.query("SELECT * FROM ag_catalog.create_graph('studio_s1')")
        .await
        .unwrap();
    conn.query(&sqlly_intel::graph::engines::pg_age::cypher_call(
        "studio_s1",
        CYPHER_CREATE,
        &["x"],
    ))
    .await
    .unwrap();
    cypher_suite(&conn, GraphDialect::PgAge).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cypher_falkordb() {
    let Ok(url) = std::env::var("SQLLY_GRAPH_FALKORDB_URL") else {
        return;
    };
    let p = redis::profile_from_url("studio-live", &url).expect("redis url");
    let conn = Conn::Redis(redis::open_client(&p).await.expect("FalkorDB"));
    let _ = conn.query("GRAPH.DELETE studio_s1").await;
    conn.query(&sqlly_intel::graph::engines::falkordb::graph_query(
        "studio_s1",
        CYPHER_CREATE,
    ))
    .await
    .unwrap();
    let raw = catalog_results(&conn, &probe_queries(DatabaseType::Redis)).await;
    let target = target_from_probe(DatabaseType::Redis, &as_results(&raw));
    assert!(target.has_native(GraphDialect::FalkorDb), "{target:?}");
    let loaded =
        from_property_graph(&catalog_graph(&conn, GraphDialect::FalkorDb, "studio_s1").await);
    let expected = from_property_graph(&cypher_graph(GraphDialect::FalkorDb));
    assert_eq!(type_ids(&loaded), type_ids(&expected));
    cypher_suite(&conn, GraphDialect::FalkorDb).await;
}

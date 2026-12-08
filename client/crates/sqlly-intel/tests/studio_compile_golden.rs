//! Golden SQL for the Graph Studio compiler: every query kind on every
//! target (relational SQL on each engine family, SQL Server native graph,
//! SQL/PGQ on PostgreSQL 19 / Oracle / DuckPGQ, Apache AGE, FalkorDB).
//! One file per target under `tests/studio_compile_golden/`; re-run with
//! `SQLLY_UPDATE_GOLDEN=1` after an intended change and review the diff.

use serde_json::json;
use sqlly_intel::graph::studio::compile::{CompileError, CompiledQuery, compile};
use sqlly_intel::graph::studio::identity::{KeyValue, NodeIdentity, SourceScope};
use sqlly_intel::graph::studio::ir::{
    CompareOp, Direction, ExpandSpec, FetchSpec, Limits, PathSpec, PatternEdge, PatternNode,
    PatternSpec, Predicate, Projection, SearchSpec, StudioQuery,
};
use sqlly_intel::graph::studio::native::from_property_graph;
use sqlly_intel::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, StudioSchema, TypeId,
};
use sqlly_intel::graph::studio::target::{StudioCapabilities, StudioTarget};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable,
};
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_testkit::GoldenTest;
use std::path::PathBuf;

fn scope() -> SourceScope {
    SourceScope::new("conn", "db")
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

fn node(
    id: &str,
    source: NodeSource,
    key: &[&str],
    caption: Option<&str>,
    props: Vec<PropertyInfo>,
) -> NodeTypeDef {
    NodeTypeDef {
        id: TypeId::new(id),
        name: id.rsplit('.').next().unwrap_or(id).into(),
        source,
        key: key.iter().map(|k| k.to_string()).collect(),
        caption: caption.map(str::to_string),
        properties: props,
        estimated_rows: None,
        editable: true,
    }
}

fn table(schema: &str, name: &str) -> NodeSource {
    NodeSource::Table {
        table: TableRef::new(Some(schema), name),
    }
}

fn fk(
    id: &str,
    from: &str,
    to: &str,
    fc: &[&str],
    tc: &[&str],
    nullable: bool,
    trusted: bool,
) -> EdgeTypeDef {
    EdgeTypeDef {
        id: TypeId::new(id),
        name: id.into(),
        kind: EdgeTypeKind::ForeignKey {
            constraint: id.into(),
            from_columns: fc.iter().map(|c| c.to_string()).collect(),
            to_columns: tc.iter().map(|c| c.to_string()).collect(),
            nullable,
            trusted,
        },
        endpoints: vec![(TypeId::new(from), TypeId::new(to))],
        observed_endpoints: vec![],
        properties: vec![],
        key: vec![],
    }
}

/// A sales schema: composite + nullable + several FKs, a junction with
/// payload, a self-referencing hierarchy and an awkwardly named table.
fn relational_schema(schema_name: &str) -> StudioSchema {
    let s = schema_name;
    let id = |t: &str| format!("{s}.{t}");
    StudioSchema {
        node_types: vec![
            node(
                &id("Customer"),
                table(s, "Customer"),
                &["CustomerId"],
                Some("Name"),
                vec![
                    prop("CustomerId", "int", false),
                    prop("Name", "varchar", false),
                ],
            ),
            node(
                &id("Region"),
                table(s, "Region"),
                &["RegionCode", "CountryCode"],
                Some("Name"),
                vec![
                    prop("RegionCode", "varchar", false),
                    prop("CountryCode", "varchar", false),
                    prop("Name", "varchar", true),
                ],
            ),
            node(
                &id("Order"),
                table(s, "Order"),
                &["OrderId"],
                None,
                vec![
                    prop("OrderId", "int", false),
                    prop("CustomerId", "int", true),
                    prop("ShipRegion", "varchar", true),
                    prop("ShipCountry", "varchar", true),
                ],
            ),
            node(
                &id("Product"),
                table(s, "Product"),
                &["ProductId"],
                Some("Name"),
                vec![
                    prop("ProductId", "int", false),
                    prop("Name", "varchar", false),
                ],
            ),
            node(
                &id("Employee"),
                table(s, "Employee"),
                &["EmpId"],
                Some("Name"),
                vec![
                    prop("EmpId", "int", false),
                    prop("Name", "varchar", false),
                    prop("ManagerId", "int", true),
                    prop("MentorId", "int", true),
                ],
            ),
            node(
                &id("we]ird \"T\""),
                table(s, "we]ird \"T\""),
                &["Id ]x"],
                None,
                vec![
                    prop("Id ]x", "int", false),
                    prop("Col \"q\"", "varchar", true),
                ],
            ),
        ],
        edge_types: vec![
            fk(
                "fk:Order.Customer",
                &id("Order"),
                &id("Customer"),
                &["CustomerId"],
                &["CustomerId"],
                true,
                true,
            ),
            fk(
                "fk:Order.Region",
                &id("Order"),
                &id("Region"),
                &["ShipRegion", "ShipCountry"],
                &["RegionCode", "CountryCode"],
                true,
                false,
            ),
            fk(
                "fk:Employee.Manager",
                &id("Employee"),
                &id("Employee"),
                &["ManagerId"],
                &["EmpId"],
                true,
                true,
            ),
            fk(
                "fk:Employee.Mentor",
                &id("Employee"),
                &id("Employee"),
                &["MentorId"],
                &["EmpId"],
                true,
                true,
            ),
            EdgeTypeDef {
                id: TypeId::new("jn:OrderLine"),
                name: "OrderLine".into(),
                kind: EdgeTypeKind::Junction {
                    table: TableRef::new(Some(s), "OrderLine"),
                    source_columns: vec![("OrderId".into(), "OrderId".into())],
                    target_columns: vec![("ProductId".into(), "ProductId".into())],
                    row_key: vec!["LineId".into()],
                },
                endpoints: vec![(TypeId::new(id("Order")), TypeId::new(id("Product")))],
                observed_endpoints: vec![],
                properties: vec![prop("LineId", "int", false), prop("Qty", "int", true)],
                key: vec![],
            },
        ],
        ..StudioSchema::default()
    }
}

fn nid(t: &str, key: Vec<KeyValue>) -> NodeIdentity {
    NodeIdentity::new(scope(), t, key)
}

fn limits(rows: u32) -> Limits {
    Limits {
        rows,
        offset: 0,
        timeout_secs: 30,
    }
}

fn relational_queries(s: &str) -> Vec<(&'static str, StudioQuery)> {
    let id = |t: &str| format!("{s}.{t}");
    vec![
        (
            "search: key lookup",
            StudioQuery::Search(SearchSpec {
                node_type: TypeId::new(id("Customer")),
                key: Some(vec![KeyValue::Int(42)]),
                filter: None,
                limits: limits(25),
            }),
        ),
        (
            "search: AND/OR/NOT filter with prefix and contains",
            StudioQuery::Search(SearchSpec {
                node_type: TypeId::new(id("Customer")),
                key: None,
                filter: Some(Predicate::And(vec![
                    Predicate::Or(vec![
                        Predicate::Compare {
                            alias: String::new(),
                            property: "Name".into(),
                            op: CompareOp::StartsWith,
                            value: json!("O'Brien_50%"),
                        },
                        Predicate::Compare {
                            alias: String::new(),
                            property: "Name".into(),
                            op: CompareOp::Contains,
                            value: json!("x\\y"),
                        },
                    ]),
                    Predicate::Not(Box::new(Predicate::Compare {
                        alias: String::new(),
                        property: "CustomerId".into(),
                        op: CompareOp::GtEq,
                        value: json!(100),
                    })),
                ])),
                limits: Limits {
                    rows: 25,
                    offset: 50,
                    timeout_secs: 30,
                },
            }),
        ),
        (
            "search: quoted identifiers",
            StudioQuery::Search(SearchSpec {
                node_type: TypeId::new(id("we]ird \"T\"")),
                key: None,
                filter: Some(Predicate::eq("", "Col \"q\"", json!("'; DROP TABLE x; --"))),
                limits: limits(10),
            }),
        ),
        (
            "fetch: composite keys, wide",
            StudioQuery::Fetch(FetchSpec {
                nodes: vec![
                    nid(
                        &id("Region"),
                        vec![KeyValue::Text("WA".into()), KeyValue::Text("US".into())],
                    ),
                    nid(
                        &id("Region"),
                        vec![KeyValue::Text("BC".into()), KeyValue::Text("CA".into())],
                    ),
                ],
                wide: true,
            }),
        ),
        (
            "expand: outgoing from an order (nullable FK, untrusted composite FK, junction)",
            StudioQuery::Expand(ExpandSpec {
                from: vec![nid(&id("Order"), vec![KeyValue::Int(7)])],
                direction: Direction::Outgoing,
                edge_types: vec![],
                target_types: vec![],
                filter: None,
                limits: limits(50),
            }),
        ),
        (
            "expand: incoming to two customers, filtered",
            StudioQuery::Expand(ExpandSpec {
                from: vec![
                    nid(&id("Customer"), vec![KeyValue::Int(1)]),
                    nid(&id("Customer"), vec![KeyValue::Int(2)]),
                ],
                direction: Direction::Incoming,
                edge_types: vec![TypeId::new("fk:Order.Customer")],
                target_types: vec![TypeId::new(id("Order"))],
                filter: Some(Predicate::Compare {
                    alias: String::new(),
                    property: "ShipCountry".into(),
                    op: CompareOp::IsNotNull,
                    value: json!(null),
                }),
                limits: limits(50),
            }),
        ),
        (
            "expand: both directions over two FKs between the same tables",
            StudioQuery::Expand(ExpandSpec {
                from: vec![nid(&id("Employee"), vec![KeyValue::Int(3)])],
                direction: Direction::Both,
                edge_types: vec![],
                target_types: vec![],
                filter: None,
                limits: limits(20),
            }),
        ),
        (
            "pattern: customer <- order -> product, filtered, projected",
            StudioQuery::Pattern(PatternSpec {
                nodes: vec![
                    PatternNode {
                        alias: "c".into(),
                        node_type: TypeId::new(id("Customer")),
                        identity: Some(nid(&id("Customer"), vec![KeyValue::Int(42)])),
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
                        property: "Qty".into(),
                        op: CompareOp::Gt,
                        value: json!(5),
                    },
                    Predicate::Compare {
                        alias: "p".into(),
                        property: "Name".into(),
                        op: CompareOp::Eq,
                        value: json!("Widget"),
                    },
                ])),
                projection: Projection::Properties(vec![
                    ("c".into(), "Name".into()),
                    ("p".into(), "Name".into()),
                    ("line".into(), "Qty".into()),
                ]),
                limits: limits(100),
            }),
        ),
        (
            "path: shortest management chain",
            StudioQuery::Path(PathSpec {
                from: nid(&id("Employee"), vec![KeyValue::Int(9)]),
                to: nid(&id("Employee"), vec![KeyValue::Int(1)]),
                edge_types: vec![TypeId::new("fk:Employee.Manager")],
                direction: Direction::Outgoing,
                min_hops: 1,
                max_hops: 6,
                shortest: true,
                limits: limits(10),
            }),
        ),
        (
            "path: all simple paths over every relationship, either direction",
            StudioQuery::Path(PathSpec {
                from: nid(&id("Customer"), vec![KeyValue::Int(1)]),
                to: nid(&id("Product"), vec![KeyValue::Int(5)]),
                edge_types: vec![],
                direction: Direction::Both,
                min_hops: 1,
                max_hops: 4,
                shortest: false,
                limits: limits(10),
            }),
        ),
        (
            "count neighbours",
            StudioQuery::CountNeighbors {
                node: nid(&id("Employee"), vec![KeyValue::Int(3)]),
                direction: Direction::Both,
            },
        ),
    ]
}

fn render(
    target_name: &str,
    schema: &StudioSchema,
    target: &StudioTarget,
    queries: &[(&str, StudioQuery)],
) -> String {
    let mut out = format!("-- Studio compiler golden: {target_name}\n");
    for (label, q) in queries {
        out.push_str(&format!("\n-- ==== {label}\n"));
        match compile(q, schema, target) {
            Ok(list) => {
                for (i, c) in list.iter().enumerate() {
                    out.push_str(&describe(i, c));
                }
            }
            Err(e) => out.push_str(&format!("-- error: {}\n", error_text(&e))),
        }
    }
    out
}

fn error_text(e: &CompileError) -> String {
    format!("{e} ({e:?})").replace('\n', " ")
}

fn describe(i: usize, c: &CompiledQuery) -> String {
    let mut s = format!(
        "-- statement {} (probe {:?})\n{}\n",
        i + 1,
        c.probe_limit,
        c.sql
    );
    for p in &c.params {
        s.push_str(&format!(
            "-- param {} = {} ({})\n",
            p.name, p.value, p.sql_type
        ));
    }
    for n in &c.notes {
        s.push_str(&format!("-- note: {n}\n"));
    }
    s
}

fn caps_relational(db: DatabaseType) -> StudioCapabilities {
    StudioCapabilities {
        recursive_cte: sqlly_intel::graph::studio::target::engine_has_recursive_cte(db),
        ..StudioCapabilities::default()
    }
}

fn assert_golden(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/studio_compile_golden")
        .join(format!("{name}.sql"));
    let ok = GoldenTest::compare(actual, &path)
        .unwrap_or_else(|e| panic!("golden read failed for {}: {e}", path.display()));
    assert!(
        ok,
        "golden mismatch for {} — re-run with SQLLY_UPDATE_GOLDEN=1",
        path.display()
    );
}

#[test]
fn relational_every_engine_family() {
    let cases = [
        ("relational_sqlserver", DatabaseType::SqlServer, "dbo"),
        ("relational_postgres", DatabaseType::Postgres, "sales"),
        ("relational_mysql", DatabaseType::MySql, "sales"),
        ("relational_mariadb", DatabaseType::MariaDb, "sales"),
        ("relational_sqlite", DatabaseType::Sqlite, "main"),
        ("relational_duckdb", DatabaseType::DuckDb, "main"),
        ("relational_oracle", DatabaseType::Oracle, "SALES"),
        ("relational_db2", DatabaseType::Db2, "SALES"),
        ("relational_snowflake", DatabaseType::Snowflake, "SALES"),
        ("relational_clickhouse", DatabaseType::ClickHouse, "sales"),
        ("relational_spanner", DatabaseType::Spanner, "sales"),
        ("relational_access", DatabaseType::Access, "dbo"),
    ];
    for (name, db, s) in cases {
        let schema = relational_schema(s);
        let target = StudioTarget::new(db, caps_relational(db));
        assert_golden(
            name,
            &render(name, &schema, &target, &relational_queries(s)),
        );
    }
}

// ---- SQL Server native graph -------------------------------------------

fn sqlserver_native_schema() -> StudioSchema {
    let t = |n: &str| TableRef::new(Some("dbo"), n);
    let mut s = StudioSchema {
        dialect: Some(GraphDialect::SqlServer),
        node_types: vec![
            node(
                "dbo.Person",
                NodeSource::SqlServerNode { table: t("Person") },
                &["PersonId"],
                Some("Name"),
                vec![
                    prop("PersonId", "int", false),
                    prop("Name", "nvarchar", false),
                    prop("Nick", "nvarchar", true),
                ],
            ),
            node(
                "dbo.Tag",
                NodeSource::SqlServerNode { table: t("Tag") },
                &[],
                Some("TagName"),
                vec![prop("TagName", "nvarchar", true)],
            ),
        ],
        edge_types: vec![
            EdgeTypeDef {
                id: TypeId::new("dbo.Knows"),
                name: "Knows".into(),
                kind: EdgeTypeKind::SqlServerEdge { table: t("Knows") },
                endpoints: vec![(TypeId::new("dbo.Person"), TypeId::new("dbo.Person"))],
                observed_endpoints: vec![],
                properties: vec![prop("SinceYear", "int", true)],
                key: vec![],
            },
            EdgeTypeDef {
                id: TypeId::new("dbo.Likes"),
                name: "Likes".into(),
                kind: EdgeTypeKind::SqlServerEdge { table: t("Likes") },
                endpoints: vec![],
                observed_endpoints: vec![],
                properties: vec![prop("Weight", "int", true)],
                key: vec![],
            },
        ],
        ..StudioSchema::default()
    };
    // Hybrid: a relational table with an FK to the node table.
    s.node_types.push(node(
        "dbo.Account",
        table("dbo", "Account"),
        &["AccountId"],
        None,
        vec![
            prop("AccountId", "int", false),
            prop("OwnerPersonId", "int", true),
        ],
    ));
    s.edge_types.push(fk(
        "fk:Account.Owner",
        "dbo.Account",
        "dbo.Person",
        &["OwnerPersonId"],
        &["PersonId"],
        true,
        true,
    ));
    s
}

fn native_queries() -> Vec<(&'static str, StudioQuery)> {
    let p = |i: i64| nid("dbo.Person", vec![KeyValue::Int(i)]);
    vec![
        (
            "search: person by name prefix",
            StudioQuery::Search(SearchSpec {
                node_type: TypeId::new("dbo.Person"),
                key: None,
                filter: Some(Predicate::Compare {
                    alias: String::new(),
                    property: "Name".into(),
                    op: CompareOp::StartsWith,
                    value: json!("Al"),
                }),
                limits: limits(25),
            }),
        ),
        (
            "search: keyless node table by graph id",
            StudioQuery::Search(SearchSpec {
                node_type: TypeId::new("dbo.Tag"),
                key: Some(vec![KeyValue::Opaque("2".into())]),
                filter: None,
                limits: limits(25),
            }),
        ),
        (
            "fetch",
            StudioQuery::Fetch(FetchSpec {
                nodes: vec![p(1), p(2)],
                wide: false,
            }),
        ),
        (
            "expand: outgoing (constrained MATCH, unconstrained probe, hybrid FK)",
            StudioQuery::Expand(ExpandSpec {
                from: vec![p(1)],
                direction: Direction::Outgoing,
                edge_types: vec![],
                target_types: vec![],
                filter: None,
                limits: limits(50),
            }),
        ),
        (
            "expand: incoming to two people",
            StudioQuery::Expand(ExpandSpec {
                from: vec![p(1), p(3)],
                direction: Direction::Incoming,
                edge_types: vec![TypeId::new("dbo.Knows")],
                target_types: vec![],
                filter: Some(Predicate::Compare {
                    alias: String::new(),
                    property: "Nick".into(),
                    op: CompareOp::IsNull,
                    value: json!(null),
                }),
                limits: limits(10),
            }),
        ),
        (
            "pattern: native + relational in one MATCH",
            StudioQuery::Pattern(PatternSpec {
                nodes: vec![
                    PatternNode {
                        alias: "a".into(),
                        node_type: TypeId::new("dbo.Person"),
                        identity: Some(p(1)),
                    },
                    PatternNode {
                        alias: "b".into(),
                        node_type: TypeId::new("dbo.Person"),
                        identity: None,
                    },
                    PatternNode {
                        alias: "acct".into(),
                        node_type: TypeId::new("dbo.Account"),
                        identity: None,
                    },
                ],
                edges: vec![
                    PatternEdge {
                        alias: "k".into(),
                        edge_type: TypeId::new("dbo.Knows"),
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
                    value: json!(2000),
                }),
                projection: Projection::Elements,
                limits: limits(100),
            }),
        ),
        (
            "pattern: undirected hop",
            StudioQuery::Pattern(PatternSpec {
                nodes: vec![
                    PatternNode {
                        alias: "a".into(),
                        node_type: TypeId::new("dbo.Person"),
                        identity: Some(p(4)),
                    },
                    PatternNode {
                        alias: "b".into(),
                        node_type: TypeId::new("dbo.Person"),
                        identity: None,
                    },
                ],
                edges: vec![PatternEdge {
                    alias: "k".into(),
                    edge_type: TypeId::new("dbo.Knows"),
                    from: "a".into(),
                    to: "b".into(),
                    direction: Direction::Both,
                }],
                filter: None,
                projection: Projection::Elements,
                limits: limits(100),
            }),
        ),
        (
            "path: SHORTEST_PATH",
            StudioQuery::Path(PathSpec {
                from: p(1),
                to: p(3),
                edge_types: vec![TypeId::new("dbo.Knows")],
                direction: Direction::Outgoing,
                min_hops: 1,
                max_hops: 4,
                shortest: true,
                limits: limits(10),
            }),
        ),
        (
            "path: all simple paths over native + FK hops",
            StudioQuery::Path(PathSpec {
                from: p(1),
                to: p(3),
                edge_types: vec![],
                direction: Direction::Outgoing,
                min_hops: 1,
                max_hops: 3,
                shortest: false,
                limits: limits(10),
            }),
        ),
        (
            "count neighbours",
            StudioQuery::CountNeighbors {
                node: p(4),
                direction: Direction::Both,
            },
        ),
    ]
}

#[test]
fn sqlserver_native_2019_and_2017() {
    let schema = sqlserver_native_schema();
    let caps19 = StudioCapabilities {
        native: vec![GraphDialect::SqlServer],
        sqlserver_shortest_path: true,
        sqlserver_edge_constraints: true,
        recursive_cte: true,
        ..StudioCapabilities::default()
    };
    let t19 = StudioTarget::new(DatabaseType::SqlServer, caps19.clone());
    assert_golden(
        "native_sqlserver_2019",
        &render("SQL Server 2019+ graph", &schema, &t19, &native_queries()),
    );
    let t17 = StudioTarget::new(
        DatabaseType::SqlServer,
        StudioCapabilities {
            sqlserver_shortest_path: false,
            sqlserver_edge_constraints: false,
            ..caps19
        },
    );
    assert_golden(
        "native_sqlserver_2017",
        &render("SQL Server 2017 graph", &schema, &t17, &native_queries()),
    );
    let t16 = StudioTarget::new(
        DatabaseType::SqlServer,
        StudioCapabilities {
            recursive_cte: true,
            ..StudioCapabilities::default()
        },
    );
    assert_golden(
        "native_sqlserver_2016",
        &render(
            "SQL Server 2016 (no graph)",
            &schema,
            &t16,
            &native_queries(),
        ),
    );
}

// ---- SQL/PGQ -------------------------------------------------------------

pub fn social_graph(dialect: GraphDialect) -> PropertyGraph {
    let v = |alias: &str, key: &str, props: &[(&str, &str)]| VertexTable {
        alias: alias.into(),
        table: TableRef::new(None, alias),
        key: vec![key.into()],
        labels: vec![LabelDef {
            name: alias.into(),
            properties: props
                .iter()
                .map(|(n, t)| PropertyDef {
                    name: n.to_string(),
                    expression: None,
                    data_type: Some(t.to_string()),
                })
                .collect(),
        }],
    };
    let e = |alias: &str, key: &str, s: &str, d: &str, props: &[(&str, &str)]| EdgeTable {
        alias: alias.into(),
        table: TableRef::new(None, alias),
        key: vec![key.into()],
        connections: vec![EdgeConnection {
            source: EdgeEndpoint {
                vertex: s.into(),
                edge_columns: vec![],
                vertex_columns: vec![],
            },
            destination: EdgeEndpoint {
                vertex: d.into(),
                edge_columns: vec![],
                vertex_columns: vec![],
            },
        }],
        labels: vec![LabelDef {
            name: alias.into(),
            properties: props
                .iter()
                .map(|(n, t)| PropertyDef {
                    name: n.to_string(),
                    expression: None,
                    data_type: Some(t.to_string()),
                })
                .collect(),
        }],
    };
    PropertyGraph {
        schema: None,
        name: "social".into(),
        dialect: Some(dialect),
        vertex_tables: vec![
            v(
                "person",
                "person_id",
                &[("person_id", "integer"), ("name", "text"), ("nick", "text")],
            ),
            v(
                "tag",
                "tag_id",
                &[("tag_id", "integer"), ("tag_name", "text")],
            ),
        ],
        edge_tables: vec![
            e(
                "knows",
                "knows_id",
                "person",
                "person",
                &[("knows_id", "integer"), ("since_year", "integer")],
            ),
            e(
                "likes",
                "likes_id",
                "person",
                "tag",
                &[("likes_id", "integer"), ("weight", "integer")],
            ),
        ],
    }
}

fn graph_queries(
    person: &str,
    tag: &str,
    knows: &str,
    likes: &str,
    key: KeyValue,
    other: KeyValue,
) -> Vec<(&'static str, StudioQuery)> {
    let p = |k: KeyValue| nid(person, vec![k]);
    vec![
        (
            "search: filter",
            StudioQuery::Search(SearchSpec {
                node_type: TypeId::new(person),
                key: None,
                filter: Some(Predicate::Or(vec![
                    Predicate::Compare {
                        alias: String::new(),
                        property: "name".into(),
                        op: CompareOp::StartsWith,
                        value: json!("A"),
                    },
                    Predicate::Not(Box::new(Predicate::Compare {
                        alias: String::new(),
                        property: "nick".into(),
                        op: CompareOp::IsNull,
                        value: json!(null),
                    })),
                ])),
                limits: limits(25),
            }),
        ),
        (
            "search: key",
            StudioQuery::Search(SearchSpec {
                node_type: TypeId::new(person),
                key: Some(vec![key.clone()]),
                filter: None,
                limits: limits(25),
            }),
        ),
        (
            "fetch",
            StudioQuery::Fetch(FetchSpec {
                nodes: vec![p(key.clone()), p(other.clone())],
                wide: false,
            }),
        ),
        (
            "expand: outgoing knows",
            StudioQuery::Expand(ExpandSpec {
                from: vec![p(key.clone())],
                direction: Direction::Outgoing,
                edge_types: vec![TypeId::new(knows)],
                target_types: vec![],
                filter: None,
                limits: limits(50),
            }),
        ),
        (
            "expand: both, two roots, all edge types",
            StudioQuery::Expand(ExpandSpec {
                from: vec![p(key.clone()), p(other.clone())],
                direction: Direction::Both,
                edge_types: vec![],
                target_types: vec![],
                filter: None,
                limits: limits(5),
            }),
        ),
        (
            "pattern: chain with filter",
            StudioQuery::Pattern(PatternSpec {
                nodes: vec![
                    PatternNode {
                        alias: "a".into(),
                        node_type: TypeId::new(person),
                        identity: Some(p(key.clone())),
                    },
                    PatternNode {
                        alias: "b".into(),
                        node_type: TypeId::new(person),
                        identity: None,
                    },
                    PatternNode {
                        alias: "t".into(),
                        node_type: TypeId::new(tag),
                        identity: None,
                    },
                ],
                edges: vec![
                    PatternEdge {
                        alias: "k".into(),
                        edge_type: TypeId::new(knows),
                        from: "a".into(),
                        to: "b".into(),
                        direction: Direction::Outgoing,
                    },
                    PatternEdge {
                        alias: "l".into(),
                        edge_type: TypeId::new(likes),
                        from: "b".into(),
                        to: "t".into(),
                        direction: Direction::Outgoing,
                    },
                ],
                filter: Some(Predicate::Not(Box::new(Predicate::Compare {
                    alias: "b".into(),
                    property: "name".into(),
                    op: CompareOp::Eq,
                    value: json!("Bob"),
                }))),
                projection: Projection::Elements,
                limits: limits(100),
            }),
        ),
        (
            "pattern: branching (star)",
            StudioQuery::Pattern(PatternSpec {
                nodes: vec![
                    PatternNode {
                        alias: "a".into(),
                        node_type: TypeId::new(person),
                        identity: None,
                    },
                    PatternNode {
                        alias: "b".into(),
                        node_type: TypeId::new(person),
                        identity: None,
                    },
                    PatternNode {
                        alias: "c".into(),
                        node_type: TypeId::new(person),
                        identity: None,
                    },
                    PatternNode {
                        alias: "t".into(),
                        node_type: TypeId::new(tag),
                        identity: None,
                    },
                ],
                edges: vec![
                    PatternEdge {
                        alias: "k1".into(),
                        edge_type: TypeId::new(knows),
                        from: "a".into(),
                        to: "b".into(),
                        direction: Direction::Outgoing,
                    },
                    PatternEdge {
                        alias: "k2".into(),
                        edge_type: TypeId::new(knows),
                        from: "a".into(),
                        to: "c".into(),
                        direction: Direction::Outgoing,
                    },
                    PatternEdge {
                        alias: "l".into(),
                        edge_type: TypeId::new(likes),
                        from: "a".into(),
                        to: "t".into(),
                        direction: Direction::Outgoing,
                    },
                ],
                filter: None,
                projection: Projection::Properties(vec![("a".into(), "name".into())]),
                limits: limits(100),
            }),
        ),
        (
            "path: shortest",
            StudioQuery::Path(PathSpec {
                from: p(key.clone()),
                to: p(other.clone()),
                edge_types: vec![TypeId::new(knows)],
                direction: Direction::Outgoing,
                min_hops: 1,
                max_hops: 4,
                shortest: true,
                limits: limits(10),
            }),
        ),
        (
            "path: all simple paths",
            StudioQuery::Path(PathSpec {
                from: p(key.clone()),
                to: p(other.clone()),
                edge_types: vec![TypeId::new(knows)],
                direction: Direction::Both,
                min_hops: 1,
                max_hops: 3,
                shortest: false,
                limits: limits(10),
            }),
        ),
        (
            "count neighbours",
            StudioQuery::CountNeighbors {
                node: p(key),
                direction: Direction::Both,
            },
        ),
    ]
}

#[test]
fn sql_pgq_postgres_oracle_duckpgq() {
    let cases = [
        (
            "pgq_postgres19",
            DatabaseType::Postgres,
            GraphDialect::PgPgq,
            false,
            false,
        ),
        (
            "pgq_oracle",
            DatabaseType::Oracle,
            GraphDialect::OraclePgq,
            true,
            false,
        ),
        (
            "pgq_duckdb",
            DatabaseType::DuckDb,
            GraphDialect::DuckPgq,
            false,
            true,
        ),
    ];
    for (name, db, d, quant, shortest) in cases {
        let schema = from_property_graph(&social_graph(d));
        let target = StudioTarget::new(
            db,
            StudioCapabilities {
                native: vec![d],
                pgq_quantifiers: quant,
                pgq_shortest: shortest,
                recursive_cte: true,
                ..StudioCapabilities::default()
            },
        );
        let q = graph_queries(
            "pgq:social.person",
            "pgq:social.tag",
            "pgq:social.knows",
            "pgq:social.likes",
            KeyValue::Int(1),
            KeyValue::Int(3),
        );
        assert_golden(name, &render(name, &schema, &target, &q));
    }
}

#[test]
fn cypher_age_and_falkordb() {
    for (name, db, d) in [
        ("cypher_age", DatabaseType::Postgres, GraphDialect::PgAge),
        (
            "cypher_falkordb",
            DatabaseType::Redis,
            GraphDialect::FalkorDb,
        ),
    ] {
        let schema = from_property_graph(&social_graph(d));
        let target = StudioTarget::new(
            db,
            StudioCapabilities {
                native: vec![d],
                ..StudioCapabilities::default()
            },
        );
        let q = graph_queries(
            "person",
            "tag",
            "knows",
            "likes",
            KeyValue::Opaque("844424930131969".into()),
            KeyValue::Opaque("844424930131971".into()),
        );
        assert_golden(name, &render(name, &schema, &target, &q));
        // Every generated read passes the read-only gate the Studio runs
        // before executing (FalkorDB: GRAPH.RO_QUERY, not GRAPH.QUERY).
        for (label, query) in &q {
            for c in compile(query, &schema, &target).unwrap_or_default() {
                let verdict = sqlly_intel::query::safety::classify_select_only_for(db, &c.sql);
                assert!(verdict.select_only, "{name} {label}: {}", c.sql);
            }
        }
    }
}

//! Unit tests for the Studio compiler and row mapping (G02, G05, G07,
//! G12-G17, G20, G34, G35).

use super::*;
use crate::graph::studio::identity::{EdgeIdentity, NodeIdentity};
use crate::graph::studio::ir::{
    CompareOp, Direction, ExpandSpec, Limits, PathSpec, PatternEdge, PatternNode, PatternSpec,
    Predicate, Projection, SearchSpec,
};
use crate::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo,
};
use crate::graph::studio::target::StudioCapabilities;
use serde_json::json;
use sqlly_lang::graph::{GraphDialect, TableRef};
use sqlly_lang::sqlmodel::DatabaseType;

fn scope() -> SourceScope {
    SourceScope::new("c", "d")
}

fn prop(name: &str, ty: &str) -> PropertyInfo {
    PropertyInfo {
        name: name.into(),
        data_type: Some(ty.into()),
        nullable: true,
        wide: false,
        indexed: false,
    }
}

fn node(id: &str, source: NodeSource, key: &[&str], props: Vec<PropertyInfo>) -> NodeTypeDef {
    NodeTypeDef {
        id: TypeId::new(id),
        name: id.into(),
        source,
        key: key.iter().map(|s| s.to_string()).collect(),
        caption: None,
        properties: props,
        estimated_rows: None,
        editable: true,
    }
}

fn tbl(name: &str) -> NodeSource {
    NodeSource::Table {
        table: TableRef::new(Some("s"), name),
    }
}

fn fk(id: &str, from: &str, to: &str, fc: &[&str], tc: &[&str], trusted: bool) -> EdgeTypeDef {
    EdgeTypeDef {
        id: TypeId::new(id),
        name: id.into(),
        kind: EdgeTypeKind::ForeignKey {
            constraint: id.into(),
            from_columns: fc.iter().map(|s| s.to_string()).collect(),
            to_columns: tc.iter().map(|s| s.to_string()).collect(),
            nullable: true,
            trusted,
        },
        endpoints: vec![(TypeId::new(from), TypeId::new(to))],
        observed_endpoints: vec![],
        properties: vec![],
        key: vec![],
    }
}

fn relational() -> StudioSchema {
    StudioSchema {
        node_types: vec![
            node(
                "s.Order",
                tbl("Order"),
                &["OrderId"],
                vec![
                    prop("OrderId", "int"),
                    prop("ShipRegion", "varchar"),
                    prop("ShipCountry", "varchar"),
                ],
            ),
            node(
                "s.Region",
                tbl("Region"),
                &["Code", "Country"],
                vec![prop("Code", "varchar"), prop("Country", "varchar")],
            ),
            node(
                "s.Emp",
                tbl("Emp"),
                &["Id"],
                vec![
                    prop("Id", "int"),
                    prop("Boss", "int"),
                    prop("Mentor", "int"),
                ],
            ),
            node(
                "s.Odd",
                tbl("Od]d \"T\" x"),
                &["K ]\""],
                vec![prop("K ]\"", "int"), prop("V'x", "varchar")],
            ),
        ],
        edge_types: vec![
            fk(
                "fk:Order.Region",
                "s.Order",
                "s.Region",
                &["ShipRegion", "ShipCountry"],
                &["Code", "Country"],
                false,
            ),
            fk("fk:Emp.Boss", "s.Emp", "s.Emp", &["Boss"], &["Id"], true),
            fk(
                "fk:Emp.Mentor",
                "s.Emp",
                "s.Emp",
                &["Mentor"],
                &["Id"],
                true,
            ),
        ],
        ..StudioSchema::default()
    }
}

fn native() -> StudioSchema {
    let t = |n: &str| TableRef::new(Some("dbo"), n);
    StudioSchema {
        node_types: vec![node(
            "dbo.Person",
            NodeSource::SqlServerNode { table: t("Person") },
            &["PersonId"],
            vec![prop("PersonId", "int"), prop("Name", "nvarchar")],
        )],
        edge_types: vec![EdgeTypeDef {
            id: TypeId::new("dbo.Knows"),
            name: "Knows".into(),
            kind: EdgeTypeKind::SqlServerEdge { table: t("Knows") },
            endpoints: vec![(TypeId::new("dbo.Person"), TypeId::new("dbo.Person"))],
            observed_endpoints: vec![],
            properties: vec![],
            key: vec![],
        }],
        ..StudioSchema::default()
    }
}

fn target(db: DatabaseType, native: &[GraphDialect], shortest: bool) -> StudioTarget {
    StudioTarget::new(
        db,
        StudioCapabilities {
            native: native.to_vec(),
            sqlserver_shortest_path: shortest,
            recursive_cte: true,
            ..StudioCapabilities::default()
        },
    )
}

fn sqlserver19() -> StudioTarget {
    target(DatabaseType::SqlServer, &[GraphDialect::SqlServer], true)
}

fn pid(i: i64) -> NodeIdentity {
    NodeIdentity::new(scope(), "dbo.Person", vec![KeyValue::Int(i)])
}

fn expand(from: Vec<NodeIdentity>, dir: Direction, edges: &[&str]) -> StudioQuery {
    StudioQuery::Expand(ExpandSpec {
        from,
        direction: dir,
        edge_types: edges.iter().map(|e| TypeId::new(*e)).collect(),
        target_types: vec![],
        filter: None,
        limits: Limits {
            rows: 2,
            ..Limits::default()
        },
    })
}

fn cols(names: &[&str]) -> Vec<String> {
    names.iter().map(|s| s.to_string()).collect()
}

#[test]
fn g05_outgoing_and_incoming_keep_stored_direction() {
    let s = native();
    let out = compile(
        &expand(vec![pid(1)], Direction::Outgoing, &[]),
        &s,
        &sqlserver19(),
    )
    .unwrap();
    let inc = compile(
        &expand(vec![pid(1)], Direction::Incoming, &[]),
        &s,
        &sqlserver19(),
    )
    .unwrap();
    assert!(out[0].sql.contains("MATCH(n0-(e0)->n1)"), "{}", out[0].sql);
    assert!(inc[0].sql.contains("MATCH(n1-(e0)->n0)"), "{}", inc[0].sql);
    let columns = cols(&["n0_k0", "n1_k0", "n1_p0", "n1_p1", "e0_k0"]);
    let rows = vec![vec![json!(1), json!(2), json!(2), json!("Bob"), json!(7)]];
    let d_out = apply_mapping(&out[0].mapping, &scope(), &columns, &rows);
    let d_in = apply_mapping(&inc[0].mapping, &scope(), &columns, &rows);
    assert_eq!(d_out.edges[0].id.source(), &pid(1));
    assert_eq!(d_out.edges[0].id.target(), &pid(2));
    assert_eq!(d_in.edges[0].id.source(), &pid(2));
    assert_eq!(d_in.edges[0].id.target(), &pid(1));
}

#[test]
fn g07_parallel_edges_and_self_loops_stay_distinct() {
    let s = native();
    let q = compile(
        &expand(vec![pid(1)], Direction::Outgoing, &[]),
        &s,
        &sqlserver19(),
    )
    .unwrap();
    let columns = cols(&["n0_k0", "n1_k0", "n1_p0", "n1_p1", "e0_k0"]);
    let rows = vec![
        vec![json!(1), json!(2), json!(2), json!("Bob"), json!(0)],
        vec![json!(1), json!(2), json!(2), json!("Bob"), json!(3)],
    ];
    let d = apply_mapping(&q[0].mapping, &scope(), &columns, &rows);
    assert_eq!(d.edges.len(), 2);
    assert_eq!(d.nodes.len(), 2, "Bob once, plus the root");
    let looped = apply_mapping(
        &q[0].mapping,
        &scope(),
        &columns,
        &[vec![json!(1), json!(1), json!(1), json!("Al"), json!(4)]],
    );
    assert!(looped.edges[0].id.is_self_loop());
}

#[test]
fn g12_composite_nullable_fk_uses_every_column_and_never_fabricates() {
    let s = relational();
    let q = compile(
        &expand(
            vec![NodeIdentity::new(
                scope(),
                "s.Order",
                vec![KeyValue::Int(7)],
            )],
            Direction::Outgoing,
            &["fk:Order.Region"],
        ),
        &s,
        &target(DatabaseType::Postgres, &[], false),
    )
    .unwrap();
    let sql = &q[0].sql;
    assert!(sql.contains("LEFT JOIN \"s\".\"Region\" n1 ON n1.\"Code\" = n0.\"ShipRegion\" AND n1.\"Country\" = n0.\"ShipCountry\""), "{sql}");
    assert!(
        sql.contains("n0.\"ShipRegion\" IS NOT NULL")
            && sql.contains("n0.\"ShipCountry\" IS NOT NULL"),
        "{sql}"
    );
    // The referenced row is missing (untrusted FK): listed, not drawn.
    let columns = cols(&[
        "n0_k0", "n1_k0", "n1_k1", "n1_p0", "n1_p1", "e0_r0", "e0_r1",
    ]);
    let rows = vec![vec![
        json!(7),
        json!(null),
        json!(null),
        json!(null),
        json!(null),
        json!("WA"),
        json!("US"),
    ]];
    let d = apply_mapping(&q[0].mapping, &scope(), &columns, &rows);
    assert!(d.edges.is_empty());
    assert_eq!(d.nodes.len(), 1);
    assert_eq!(
        d.unresolved_endpoints.len(),
        1,
        "{:?}",
        d.unresolved_endpoints
    );
    assert!(d.unresolved_endpoints[0].contains("ShipRegion = WA"));
}

#[test]
fn g13_two_fks_between_the_same_tables_are_two_relationships() {
    let s = relational();
    let q = compile(
        &expand(
            vec![NodeIdentity::new(scope(), "s.Emp", vec![KeyValue::Int(3)])],
            Direction::Outgoing,
            &[],
        ),
        &s,
        &target(DatabaseType::Sqlite, &[], false),
    )
    .unwrap();
    assert_eq!(q.len(), 2);
    assert!(q[0].sql.contains("n1.\"Id\" = n0.\"Boss\""));
    assert!(q[1].sql.contains("n1.\"Id\" = n0.\"Mentor\""));
    let columns = cols(&["n0_k0", "n1_k0", "n1_p0", "n1_p1", "n1_p2", "e0_r0"]);
    let rows = vec![vec![
        json!(3),
        json!(1),
        json!(1),
        json!(null),
        json!(null),
        json!(1),
    ]];
    let a = apply_mapping(&q[0].mapping, &scope(), &columns, &rows);
    let b = apply_mapping(&q[1].mapping, &scope(), &columns, &rows);
    assert_ne!(a.edges[0].id, b.edges[0].id);
    assert!(matches!(a.edges[0].id, EdgeIdentity::Virtual { .. }));
}

#[test]
fn g14_same_key_in_two_tables_is_two_nodes() {
    let m = RowMapping {
        nodes: vec![
            NodeColumns {
                alias: "a".into(),
                type_id: Some(TypeId::new("s.Order")),
                type_column: None,
                key_columns: cols(&["a"]),
                opaque_key: false,
                caption_column: None,
                properties: vec![],
            },
            NodeColumns {
                alias: "b".into(),
                type_id: Some(TypeId::new("s.Emp")),
                type_column: None,
                key_columns: cols(&["b"]),
                opaque_key: false,
                caption_column: None,
                properties: vec![],
            },
        ],
        ..RowMapping::default()
    };
    let d = apply_mapping(
        &m,
        &scope(),
        &cols(&["a", "b"]),
        &[vec![json!(42), json!(42)]],
    );
    assert_eq!(d.nodes.len(), 2);
    assert_ne!(d.nodes[0].id.canonical(), d.nodes[1].id.canonical());
}

#[test]
fn g16_identifiers_are_validated_and_quoted() {
    let s = relational();
    let search = |db: DatabaseType, property: &str| {
        compile(
            &StudioQuery::Search(SearchSpec {
                node_type: TypeId::new("s.Odd"),
                key: None,
                filter: Some(Predicate::eq("", property, json!(1))),
                limits: Limits::default(),
            }),
            &s,
            &target(db, &[], false),
        )
    };
    let ms = search(DatabaseType::SqlServer, "V'x").unwrap();
    assert!(
        ms[0].sql.contains("FROM [s].[Od]]d \"T\" x] n0"),
        "{}",
        ms[0].sql
    );
    assert!(ms[0].sql.contains("n0.[K ]]\"]"), "{}", ms[0].sql);
    let pg = search(DatabaseType::Postgres, "V'x").unwrap();
    assert!(
        pg[0].sql.contains("\"s\".\"Od]d \"\"T\"\" x\""),
        "{}",
        pg[0].sql
    );
    let my = search(DatabaseType::MySql, "V'x").unwrap();
    assert!(my[0].sql.contains("`Od]d \"T\" x`"), "{}", my[0].sql);
    // An unknown property never reaches SQL.
    assert!(matches!(
        search(DatabaseType::Postgres, "V'x\"; DROP TABLE t; --"),
        Err(CompileError::UnknownProperty { .. })
    ));
}

#[test]
fn g17_malicious_filter_text_stays_a_literal() {
    let s = relational();
    let evil = "x'); DROP TABLE \"s\".\"Order\"; --\n\\'";
    for db in [
        DatabaseType::SqlServer,
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::Sqlite,
        DatabaseType::Oracle,
        DatabaseType::ClickHouse,
    ] {
        let q = compile(
            &StudioQuery::Search(SearchSpec {
                node_type: TypeId::new("s.Odd"),
                key: None,
                filter: Some(Predicate::eq("", "V'x", json!(evil))),
                limits: Limits::default(),
            }),
            &s,
            &target(db, &[], false),
        )
        .unwrap();
        let lit = flavor::render_literal(Flavor::for_db(db).unwrap(), &json!(evil)).unwrap();
        assert!(q[0].sql.contains(&lit), "{db:?}: {}", q[0].sql);
        assert!(!q[0].sql.contains(evil), "{db:?} spliced raw text");
        assert_eq!(q[0].params[0].value, json!(evil));
        assert_eq!(q[0].param_style, ParamStyle::Inline);
    }
    let lit = cypher::cypher_literal(&json!(evil)).unwrap();
    assert_eq!(lit, "'x\\'); DROP TABLE \"s\".\"Order\"; --\\n\\\\\\''");
}

#[test]
fn g20_shortest_path_is_labelled_as_one_of_the_ties() {
    let q = compile(
        &StudioQuery::Path(PathSpec {
            from: pid(1),
            to: pid(3),
            edge_types: vec![TypeId::new("dbo.Knows")],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 4,
            shortest: true,
            limits: Limits::default(),
        }),
        &native(),
        &sqlserver19(),
    )
    .unwrap();
    assert!(
        q[0].sql.contains("SHORTEST_PATH(n0(-(e0)->n1){1,4})"),
        "{}",
        q[0].sql
    );
    assert!(q[0].notes.iter().any(|n| n.contains("one path per pair")));
    // 2017: no SHORTEST_PATH, a recursive search instead (G03).
    let q17 = compile(
        &StudioQuery::Path(PathSpec {
            from: pid(1),
            to: pid(3),
            edge_types: vec![TypeId::new("dbo.Knows")],
            direction: Direction::Outgoing,
            min_hops: 1,
            max_hops: 4,
            shortest: true,
            limits: Limits::default(),
        }),
        &native(),
        &target(DatabaseType::SqlServer, &[GraphDialect::SqlServer], false),
    )
    .unwrap();
    assert!(!q17[0].sql.contains("SHORTEST_PATH"));
    assert!(q17[0].sql.contains("MATCH(a-(e)->b)"));
}

#[test]
fn g34_preview_is_what_runs() {
    let s = relational();
    let q = expand(
        vec![NodeIdentity::new(scope(), "s.Emp", vec![KeyValue::Int(3)])],
        Direction::Both,
        &[],
    );
    let t = target(DatabaseType::Postgres, &[], false);
    let preview = compile(&q, &s, &t).unwrap();
    // The IR round-trips through JSON (saved scenes, the worker thread) and
    // compiles to the identical statements, parameters and mapping.
    let back: StudioQuery = serde_json::from_str(&serde_json::to_string(&q).unwrap()).unwrap();
    assert_eq!(compile(&back, &s, &t).unwrap(), preview);
}

#[test]
fn g02_native_edges_need_native_support() {
    let err = compile(
        &expand(vec![pid(1)], Direction::Outgoing, &["dbo.Knows"]),
        &native(),
        &target(DatabaseType::SqlServer, &[], false),
    )
    .unwrap_err();
    assert!(matches!(err, CompileError::Unsupported(..)), "{err:?}");
}

#[test]
fn probe_row_marks_truncation_per_node() {
    let s = native();
    let q = compile(
        &expand(vec![pid(1), pid(2)], Direction::Outgoing, &[]),
        &s,
        &sqlserver19(),
    )
    .unwrap();
    assert!(
        q[0].sql
            .contains("ROW_NUMBER() OVER (PARTITION BY n0.[PersonId]"),
        "{}",
        q[0].sql
    );
    let columns = cols(&["n0_k0", "n1_k0", "n1_p0", "n1_p1", "e0_k0"]);
    let row = |r: i64, n: i64, e: i64| vec![json!(r), json!(n), json!(n), json!("x"), json!(e)];
    // Limit 2: root 1 has 3 rows (the third is the probe), root 2 has 1.
    let rows = vec![row(1, 5, 1), row(1, 6, 2), row(1, 7, 3), row(2, 5, 4)];
    let d = apply_mapping(&q[0].mapping, &scope(), &columns, &rows);
    assert!(d.truncated);
    assert_eq!(d.edges.len(), 3);
    let fine = apply_mapping(&q[0].mapping, &scope(), &columns, &rows[..2]);
    assert!(!fine.truncated);
}

#[test]
fn path_tokens_round_trip_with_escapes() {
    let text = "s.Emp=i:1;we%3Bird=s:a%3Bb%7Cc%25|i:-4;dbo.Tag=x:7";
    let els = split_path_elements(text);
    assert_eq!(els.len(), 3);
    assert_eq!(els[1].type_id.as_deref(), Some("we;ird"));
    assert_eq!(
        els[1].key,
        vec![KeyValue::Text("a;b|c%".into()), KeyValue::Int(-4)]
    );
    assert_eq!(els[2].key, vec![KeyValue::Opaque("7".into())]);
    assert_eq!(split_path_keys(text)[0], vec![KeyValue::Int(1)]);
    let edges = split_path_elements(">fk%3AEmp.Boss=;<dbo.Knows=x:3");
    assert!(edges[0].is_edge && !edges[0].reversed && edges[0].key.is_empty());
    assert!(edges[1].reversed);
    // The Rust token matches what the SQL builds for the same key.
    assert_eq!(
        plan::literal_token("we;ird", &[KeyValue::Text("a;b".into())]),
        "we%3Bird=s:a%3Bb"
    );
}

#[test]
fn path_rows_become_ordered_paths() {
    let q = compile(
        &StudioQuery::Path(PathSpec {
            from: NodeIdentity::new(scope(), "s.Emp", vec![KeyValue::Int(9)]),
            to: NodeIdentity::new(scope(), "s.Emp", vec![KeyValue::Int(1)]),
            edge_types: vec![TypeId::new("fk:Emp.Boss")],
            direction: Direction::Both,
            min_hops: 1,
            max_hops: 3,
            shortest: false,
            limits: Limits::default(),
        }),
        &relational(),
        &target(DatabaseType::MySql, &[], false),
    )
    .unwrap();
    assert!(q[0].sql.starts_with("WITH RECURSIVE hops"), "{}", q[0].sql);
    let d = apply_mapping(
        &q[0].mapping,
        &scope(),
        &cols(&["path_nodes", "path_edges", "hops"]),
        &[vec![
            json!("s.Emp=i:9;s.Emp=i:4;s.Emp=i:1"),
            json!(">fk%3AEmp.Boss=;<fk%3AEmp.Boss="),
            json!(2),
        ]],
    );
    assert_eq!(d.paths.len(), 1);
    let p = &d.paths[0];
    assert_eq!(p.nodes.len(), 3);
    // Second hop was walked against the FK: stored source is node 1 (key 1).
    assert_eq!(p.edges[1].source().key, vec![KeyValue::Int(1)]);
    assert!(matches!(p.edges[0], EdgeIdentity::Virtual { .. }));
    assert_eq!(d.nodes.len(), 3);
}

#[test]
fn mixed_native_and_relational_patterns() {
    // SQL/PGQ vertex + FK edge cannot share one statement.
    let mut s = relational();
    s.node_types.push(node(
        "pgq:g.person",
        NodeSource::PgqVertex {
            graph: TableRef::new(None, "g"),
            alias: "person".into(),
            label: "person".into(),
            table: TableRef::new(None, "person"),
        },
        &["id"],
        vec![prop("id", "int")],
    ));
    let mut e = fk("fk:x", "s.Emp", "pgq:g.person", &["Boss"], &["id"], true);
    e.endpoints = vec![(TypeId::new("s.Emp"), TypeId::new("pgq:g.person"))];
    s.edge_types.push(e);
    let pat = StudioQuery::Pattern(PatternSpec {
        nodes: vec![
            PatternNode {
                alias: "a".into(),
                node_type: TypeId::new("s.Emp"),
                identity: None,
            },
            PatternNode {
                alias: "b".into(),
                node_type: TypeId::new("pgq:g.person"),
                identity: None,
            },
        ],
        edges: vec![PatternEdge {
            alias: "e".into(),
            edge_type: TypeId::new("fk:x"),
            from: "a".into(),
            to: "b".into(),
            direction: Direction::Outgoing,
        }],
        filter: None,
        projection: Projection::Elements,
        limits: Limits::default(),
    });
    let err = compile(
        &pat,
        &s,
        &target(DatabaseType::Postgres, &[GraphDialect::PgPgq], false),
    )
    .unwrap_err();
    assert!(matches!(err, CompileError::MixedPattern(_)), "{err:?}");
}

#[test]
fn limits_and_depth_are_enforced() {
    let deep = StudioQuery::Path(PathSpec {
        from: pid(1),
        to: pid(2),
        edge_types: vec![],
        direction: Direction::Outgoing,
        min_hops: 1,
        max_hops: 9,
        shortest: false,
        limits: Limits::default(),
    });
    assert_eq!(
        compile(&deep, &native(), &sqlserver19()).unwrap_err(),
        CompileError::TooDeep(8)
    );
    let q = compile(
        &StudioQuery::Search(SearchSpec {
            node_type: TypeId::new("dbo.Person"),
            key: None,
            filter: Some(Predicate::Compare {
                alias: String::new(),
                property: "Name".into(),
                op: CompareOp::Contains,
                value: json!("50%_off"),
            }),
            limits: Limits {
                rows: 10,
                ..Limits::default()
            },
        }),
        &native(),
        &sqlserver19(),
    )
    .unwrap();
    assert!(q[0].sql.starts_with("SELECT TOP (11)"), "{}", q[0].sql);
    assert!(
        q[0].sql.contains("LIKE N'%50!%!_off%' ESCAPE '!'"),
        "{}",
        q[0].sql
    );
    assert_eq!(q[0].probe_limit, Some(11));
    assert!(q[0].notes.iter().any(|n| n.contains("scans")));
}

#[test]
fn age_cells_are_decoded() {
    let m = RowMapping {
        json_cells: true,
        nodes: vec![NodeColumns {
            alias: "n".into(),
            type_id: Some(TypeId::new("Person")),
            type_column: None,
            key_columns: cols(&["k"]),
            opaque_key: true,
            caption_column: Some("c".into()),
            properties: vec![("*".into(), "p".into())],
        }],
        ..RowMapping::default()
    };
    let d = apply_mapping(
        &m,
        &scope(),
        &cols(&["k", "c", "p"]),
        &[vec![
            json!("844424930131969"),
            json!("\"Alice\""),
            json!("{\"name\": \"Alice\", \"age\": 3}"),
        ]],
    );
    assert_eq!(d.nodes[0].caption, "Alice");
    assert_eq!(
        d.nodes[0].id.key,
        vec![KeyValue::Opaque("844424930131969".into())]
    );
    assert_eq!(d.nodes[0].properties["age"], json!(3));
}

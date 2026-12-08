use super::*;
use crate::graph::studio::identity::SourceScope;
use crate::graph::studio::relational::tests::{Catalog, sales};
use crate::graph::studio::schema::PropertyInfo;
use crate::graph::studio::target::StudioCapabilities;
use proptest::prelude::*;
use serde_json::json;
use sqlly_lang::sqlmodel::DatabaseType;

fn scope() -> SourceScope {
    SourceScope::new("c1", "Sales")
}

fn nid(t: &str, key: &[i64]) -> NodeIdentity {
    NodeIdentity::new(scope(), t, key.iter().map(|k| KeyValue::Int(*k)).collect())
}

fn target(db: DatabaseType, native: &[GraphDialect]) -> StudioTarget {
    StudioTarget::new(
        db,
        StudioCapabilities {
            native: native.to_vec(),
            writes_enabled: true,
            ..StudioCapabilities::default()
        },
    )
}

fn mssql() -> StudioTarget {
    target(DatabaseType::SqlServer, &[])
}

fn plan(changes: &[StagedChange], schema: &StudioSchema, t: &StudioTarget) -> WritePlan {
    plan_writes(changes, schema, t, false).unwrap_or_else(|e| panic!("{e}"))
}

fn sqls(p: &WritePlan) -> Vec<&str> {
    p.statements.iter().map(|s| s.sql.as_str()).collect()
}

fn fk_edge(ty: &str, s: NodeIdentity, t: NodeIdentity) -> EdgeIdentity {
    EdgeIdentity::Virtual {
        type_id: ty.into(),
        source: s,
        target: t,
        row: vec![],
    }
}

fn prop(name: &str, ty: &str) -> PropertyInfo {
    PropertyInfo {
        name: name.into(),
        data_type: Some(ty.into()),
        ..Default::default()
    }
}

/// SQL Server graph tables: Customer -[Placed]-> Order, plus an
/// unconstrained Likes edge.
fn native_schema() -> StudioSchema {
    let node = |name: &str, key: &str| NodeTypeDef {
        id: TypeId::new(format!("dbo.{name}")),
        name: name.into(),
        source: NodeSource::SqlServerNode {
            table: TableRef::new(Some("dbo"), name),
        },
        key: vec![key.into()],
        caption: None,
        properties: vec![prop(key, "int")],
        estimated_rows: None,
        editable: true,
    };
    let edge = |name: &str, endpoints: Vec<(TypeId, TypeId)>| EdgeTypeDef {
        id: TypeId::new(format!("dbo.{name}")),
        name: name.into(),
        kind: EdgeTypeKind::SqlServerEdge {
            table: TableRef::new(Some("dbo"), name),
        },
        endpoints,
        observed_endpoints: vec![],
        key: vec![],
        properties: vec![prop("PlacedOn", "date")],
    };
    StudioSchema {
        node_types: vec![node("Customer", "CustomerId"), node("Order", "OrderId")],
        edge_types: vec![
            edge(
                "Placed",
                vec![(TypeId::new("dbo.Customer"), TypeId::new("dbo.Order"))],
            ),
            edge("Likes", vec![]),
        ],
        ..StudioSchema::default()
    }
}

/// An AGE / FalkorDB graph with an opaque-id Person label.
fn cypher_schema() -> StudioSchema {
    StudioSchema {
        node_types: vec![NodeTypeDef {
            id: TypeId::new("age:Person"),
            name: "Person".into(),
            source: NodeSource::CypherLabel {
                graph: "social".into(),
                label: "Person".into(),
            },
            key: vec![],
            caption: None,
            properties: vec![prop("name", "string")],
            estimated_rows: None,
            editable: false,
        }],
        edge_types: vec![EdgeTypeDef {
            id: TypeId::new("age:KNOWS"),
            name: "KNOWS".into(),
            kind: EdgeTypeKind::CypherRel {
                graph: "social".into(),
                rel_type: "KNOWS".into(),
            },
            endpoints: vec![],
            observed_endpoints: vec![],
            key: vec![],
            properties: vec![],
        }],
        ..StudioSchema::default()
    }
}

fn person(id: &str) -> NodeIdentity {
    NodeIdentity::new(scope(), "age:Person", vec![KeyValue::Opaque(id.into())])
}

// ---- G25 --------------------------------------------------------------

#[test]
fn read_only_connections_refuse_everything_g25() {
    let s = sales().build();
    let change = StagedChange::DeleteEdge {
        edge: fk_edge(
            "fk:dbo.Order.FK_Order_ShipTo",
            nid("dbo.Order", &[7]),
            nid("dbo.Address", &[3]),
        ),
    };
    let e = plan_writes(std::slice::from_ref(&change), &s, &mssql(), true).unwrap_err();
    assert!(matches!(e, WriteError::ReadOnly(_)), "{e}");
    let mut off = mssql();
    off.caps.writes_enabled = false;
    let e = plan_writes(&[change], &s, &off, false).unwrap_err();
    assert!(matches!(e, WriteError::ReadOnly(m) if m.contains("write mode is off")));
}

#[test]
fn views_keyless_tables_and_mapped_edges_are_read_only() {
    let s = Catalog::new(Dialect::SqlServer)
        .table("dbo", "Log", &[("Msg", "nvarchar(10)", true)])
        .build();
    let e = plan_writes(
        &[StagedChange::CreateNode {
            type_id: TypeId::new("dbo.Log"),
            values: vec![("Msg".into(), json!("x"))],
        }],
        &s,
        &mssql(),
        false,
    )
    .unwrap_err();
    assert!(matches!(e, WriteError::NotEditable(..)), "{e}");
    let mapped = EdgeIdentity::Mapped {
        mapping: "m".into(),
        type_id: "map:m:R".into(),
        key: vec![],
        source: nid("map:m:A", &[1]),
        target: nid("map:m:B", &[2]),
    };
    let e = plan_writes(
        &[StagedChange::DeleteEdge { edge: mapped }],
        &sales().build(),
        &mssql(),
        false,
    )
    .unwrap_err();
    assert!(matches!(e, WriteError::ReadOnlyEdge(_)), "{e}");
}

// ---- G26 --------------------------------------------------------------

#[test]
fn update_with_rowversion_conflicts_instead_of_overwriting_g26() {
    let s = sales().build();
    let p = plan(
        &[StagedChange::UpdateProperties {
            node: nid("dbo.Order", &[7]),
            changes: vec![("status".into(), json!("Shipped"))],
            check: ConcurrencyCheck::RowVersion {
                column: "RowVer".into(),
                value: "0x00000000000007D1".into(),
            },
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "UPDATE [dbo].[Order] SET [Status] = N'Shipped' WHERE [OrderId] = 7 AND [RowVer] = 0x00000000000007d1"
        ]
    );
    assert_eq!(p.statements[0].expect, Expect::AffectedRows(1));
    assert_eq!(p.statements[0].on_mismatch, Mismatch::Conflict);
    assert_eq!(p.summary, vec!["Update dbo.Order #7: Status"]);
    assert_eq!(
        p.transaction.begin.as_deref(),
        Some("SET XACT_ABORT ON; BEGIN TRANSACTION")
    );
    assert!(p.script().ends_with("COMMIT TRANSACTION;\n"));
}

#[test]
fn concurrency_tokens_per_dialect() {
    let pg = sales();
    let mut pg_input = pg.0.clone();
    pg_input.dialect = Dialect::Postgres;
    let s = crate::graph::studio::relational::build_schema(&pg_input);
    let up = |check: ConcurrencyCheck| StagedChange::UpdateProperties {
        node: nid("dbo.Customer", &[1]),
        changes: vec![("Region".into(), json!("West"))],
        check,
    };
    let p = plan(
        &[up(ConcurrencyCheck::Xmin("4711".into()))],
        &s,
        &target(DatabaseType::Postgres, &[]),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "UPDATE \"dbo\".\"Customer\" SET \"Region\" = 'West' WHERE \"CustomerId\" = 1 AND xmin = '4711'::xid"
        ]
    );
    assert_eq!(p.transaction.begin.as_deref(), Some("BEGIN"));
    let p = plan(
        &[up(ConcurrencyCheck::OraRowscn("99".into()))],
        &s,
        &target(DatabaseType::Oracle, &[]),
    );
    assert!(sqls(&p)[0].ends_with("AND ORA_ROWSCN = 99"));
    assert_eq!(
        p.transaction.begin, None,
        "Oracle opens transactions implicitly"
    );
    // Wrong token for the engine, or a non-numeric one, is refused.
    for (check, t) in [
        (ConcurrencyCheck::Xmin("1".into()), mssql()),
        (
            ConcurrencyCheck::Xmin("1 OR 1=1".into()),
            target(DatabaseType::Postgres, &[]),
        ),
        (
            ConcurrencyCheck::RowVersion {
                column: "Region".into(),
                value: "00".into(),
            },
            mssql(),
        ),
    ] {
        assert!(plan_writes(&[up(check)], &s, &t, false).is_err());
    }
}

#[test]
fn original_values_compare_null_safely_and_cover_the_change() {
    let s = sales().build();
    let p = plan(
        &[StagedChange::UpdateProperties {
            node: nid("dbo.Customer", &[1]),
            changes: vec![("Region".into(), json!("West"))],
            check: ConcurrencyCheck::OriginalValues(vec![
                ("Region".into(), Value::Null),
                ("CustomerName".into(), json!("Acme")),
            ]),
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "UPDATE [dbo].[Customer] SET [Region] = N'West' WHERE [CustomerId] = 1 AND [Region] IS NULL AND [CustomerName] = N'Acme'"
        ]
    );
    let missing = StagedChange::UpdateProperties {
        node: nid("dbo.Customer", &[1]),
        changes: vec![("Region".into(), json!("West"))],
        check: ConcurrencyCheck::OriginalValues(vec![("CustomerName".into(), json!("Acme"))]),
    };
    assert!(plan_writes(&[missing], &s, &mssql(), false).is_err());
    let wide = StagedChange::UpdateProperties {
        node: nid("dbo.Customer", &[1]),
        changes: vec![("Notes".into(), json!("x"))],
        check: ConcurrencyCheck::OriginalValues(vec![("Notes".into(), json!("old"))]),
    };
    let e = plan_writes(&[wide], &s, &mssql(), false).unwrap_err();
    assert!(e.to_string().contains("wide column"), "{e}");
    let key = StagedChange::UpdateProperties {
        node: nid("dbo.Customer", &[1]),
        changes: vec![("CustomerId".into(), json!(2))],
        check: ConcurrencyCheck::OriginalValues(vec![("CustomerId".into(), json!(1))]),
    };
    assert!(matches!(
        plan_writes(&[key], &s, &mssql(), false),
        Err(WriteError::NotEditable(..))
    ));
}

// ---- G27: SQL Server edge insert -------------------------------------

#[test]
fn sql_server_edge_insert_resolves_exactly_one_endpoint_each_g27() {
    let s = native_schema();
    let p = plan(
        &[StagedChange::CreateEdge {
            edge_type: TypeId::new("dbo.Placed"),
            source: nid("dbo.Customer", &[42]),
            target: nid("dbo.Order", &[7]),
            properties: vec![("placedon".into(), json!("2024-11-01"))],
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "SELECT 1 AS [ok] WHERE (SELECT COUNT(*) FROM [dbo].[Customer] WHERE [CustomerId] = 42) = 1 AND (SELECT COUNT(*) FROM [dbo].[Order] WHERE [OrderId] = 7) = 1",
            "INSERT INTO [dbo].[Placed] ($from_id, $to_id, [PlacedOn])\n\
             SELECT [s].$node_id, [t].$node_id, N'2024-11-01'\n\
             FROM [dbo].[Customer] AS [s]\n\
             CROSS JOIN [dbo].[Order] AS [t]\n\
             WHERE [s].[CustomerId] = 42\n  AND [t].[OrderId] = 7",
        ]
    );
    assert_eq!(p.statements[0].expect, Expect::ResultRows(1));
    assert_eq!(p.statements[0].on_mismatch, Mismatch::EndpointNotResolved);
    assert_eq!(p.statements[1].expect, Expect::AffectedRows(1));
    assert_eq!(
        p.summary,
        vec!["Link dbo.Customer #42 → dbo.Order #7 (Placed)"]
    );
}

#[test]
fn edge_endpoints_must_match_the_declared_types() {
    let s = native_schema();
    let wrong = StagedChange::CreateEdge {
        edge_type: TypeId::new("dbo.Placed"),
        source: nid("dbo.Order", &[7]),
        target: nid("dbo.Customer", &[42]),
        properties: vec![],
    };
    assert!(matches!(
        plan_writes(&[wrong], &s, &mssql(), false),
        Err(WriteError::InvalidEndpoints { .. })
    ));
    // Unconstrained edges accept any pair, with a note.
    let p = plan(
        &[StagedChange::CreateEdge {
            edge_type: TypeId::new("dbo.Likes"),
            source: nid("dbo.Order", &[7]),
            target: nid("dbo.Customer", &[42]),
            properties: vec![],
        }],
        &s,
        &mssql(),
    );
    assert!(p.notes[0].contains("no edge constraint"));
    let unknown_prop = StagedChange::CreateEdge {
        edge_type: TypeId::new("dbo.Placed"),
        source: nid("dbo.Customer", &[42]),
        target: nid("dbo.Order", &[7]),
        properties: vec![("Evil]; DROP TABLE x;--".into(), json!(1))],
    };
    assert!(matches!(
        plan_writes(&[unknown_prop], &s, &mssql(), false),
        Err(WriteError::UnknownProperty { .. })
    ));
}

#[test]
fn server_errors_are_explained_g27() {
    let e = explain_write_error(
        "Msg 547: The INSERT statement conflicted with the EDGE constraint \"EC_Placed\".",
    );
    assert!(e.contains("edge table's constraint"), "{e}");
    assert!(
        explain_write_error("insert or update on table \"order\" violates foreign key constraint")
            .contains("foreign key")
    );
    assert!(explain_write_error("ORA-00001: unique constraint violated").contains("same key"));
    assert!(explain_write_error("boom").contains("rolled back"));
}

// ---- FK and junction edges -------------------------------------------

#[test]
fn fk_edges_are_explicit_fk_column_updates() {
    let s = sales().build();
    let order = nid("dbo.Order", &[7]);
    let p = plan(
        &[StagedChange::CreateEdge {
            edge_type: TypeId::new("fk:dbo.Order.FK_Order_ShipTo"),
            source: order.clone(),
            target: nid("dbo.Address", &[3]),
            properties: vec![],
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "SELECT 1 AS [ok] WHERE (SELECT COUNT(*) FROM [dbo].[Address] WHERE [AddressId] = 3) = 1",
            "UPDATE [dbo].[Order] SET [ShipToId] = 3 WHERE [OrderId] = 7 AND [ShipToId] IS NULL",
        ]
    );
    assert_eq!(p.statements[1].on_mismatch, Mismatch::Conflict);

    let p = plan(
        &[StagedChange::DeleteEdge {
            edge: fk_edge(
                "fk:dbo.Order.FK_Order_ShipTo",
                order.clone(),
                nid("dbo.Address", &[3]),
            ),
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec!["UPDATE [dbo].[Order] SET [ShipToId] = NULL WHERE [OrderId] = 7 AND [ShipToId] = 3"]
    );

    // BillToId is NOT NULL: the edge cannot just be removed...
    let bill = fk_edge(
        "fk:dbo.Order.FK_Order_BillTo",
        order.clone(),
        nid("dbo.Address", &[3]),
    );
    let e = plan_writes(
        &[StagedChange::DeleteEdge { edge: bill.clone() }],
        &s,
        &mssql(),
        false,
    )
    .unwrap_err();
    assert!(e.to_string().contains("NOT NULL"), "{e}");
    // ...but it can be re-pointed in one update.
    let p = plan(
        &[StagedChange::ChangeEdgeEndpoint {
            edge: bill,
            source: order,
            target: nid("dbo.Address", &[9]),
            properties: vec![],
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "SELECT 1 AS [ok] WHERE (SELECT COUNT(*) FROM [dbo].[Address] WHERE [AddressId] = 9) = 1",
            "UPDATE [dbo].[Order] SET [BillToId] = 9 WHERE [OrderId] = 7 AND [BillToId] = 3",
        ]
    );
    assert_eq!(
        p.summary,
        vec![
            "Move dbo.Order #7 → dbo.Address #3 to dbo.Order #7 → dbo.Address #9 (Order → Address (FK_Order_BillTo))"
        ]
    );
}

#[test]
fn fk_edge_direction_is_checked() {
    let s = sales().build();
    let backwards = StagedChange::CreateEdge {
        edge_type: TypeId::new("fk:dbo.Order.FK_Order_Customer"),
        source: nid("dbo.Customer", &[1]),
        target: nid("dbo.Order", &[7]),
        properties: vec![],
    };
    assert!(matches!(
        plan_writes(&[backwards], &s, &mssql(), false),
        Err(WriteError::InvalidEndpoints { .. })
    ));
}

#[test]
fn junction_edges_insert_delete_and_move_rows_g15() {
    let s = sales().build();
    let ty = TypeId::new("jx:dbo.OrderLine");
    let p = plan(
        &[StagedChange::CreateEdge {
            edge_type: ty.clone(),
            source: nid("dbo.Order", &[7]),
            target: nid("dbo.Product", &[5]),
            properties: vec![("quantity".into(), json!(2))],
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p)[1],
        "INSERT INTO [dbo].[OrderLine] ([OrderId], [ProductId], [Quantity]) VALUES (7, 5, 2)"
    );
    let line = EdgeIdentity::Virtual {
        type_id: ty.as_str().into(),
        source: nid("dbo.Order", &[7]),
        target: nid("dbo.Product", &[5]),
        row: vec![KeyValue::Int(7), KeyValue::Int(5)],
    };
    let p = plan(
        &[StagedChange::DeleteEdge { edge: line.clone() }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec!["DELETE FROM [dbo].[OrderLine] WHERE [OrderId] = 7 AND [ProductId] = 5"]
    );
    let p = plan(
        &[StagedChange::ChangeEdgeEndpoint {
            edge: line,
            source: nid("dbo.Order", &[7]),
            target: nid("dbo.Product", &[6]),
            properties: vec![],
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p)[1],
        "UPDATE [dbo].[OrderLine] SET [OrderId] = 7, [ProductId] = 6 WHERE [OrderId] = 7 AND [ProductId] = 5",
        "the payload stays on the row"
    );
}

// ---- G28 --------------------------------------------------------------

fn delete(node: NodeIdentity, dependents: DeleteConfirmation) -> StagedChange {
    StagedChange::DeleteNode { node, dependents }
}

#[test]
fn node_delete_requires_a_dependent_review_g28() {
    let s = sales().build();
    let e = plan_writes(
        &[delete(
            nid("dbo.Customer", &[42]),
            DeleteConfirmation::NotReviewed,
        )],
        &s,
        &mssql(),
        false,
    )
    .unwrap_err();
    let WriteError::DependentReviewRequired { node, queries } = e else {
        panic!("{e:?}");
    };
    assert_eq!(node, "dbo.Customer #42");
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].sql,
        "SELECT TOP (1001) [OrderId] FROM [dbo].[Order] WHERE [CustomerId] = 42 ORDER BY [OrderId]"
    );
    assert_eq!(queries[0].key_columns, vec!["OrderId"]);
    let deps = dependents_from_rows(
        &queries[0],
        &["OrderId".into()],
        &[vec![json!(7)], vec![json!(8)]],
    );
    assert_eq!(deps.edges.len(), 2);
    assert!(!deps.truncated);

    // The FK is NOT NULL: confirming those orders cannot cascade, it is
    // refused with an explanation.
    let e = plan_writes(
        &[delete(
            nid("dbo.Customer", &[42]),
            DeleteConfirmation::Confirmed(deps.edges),
        )],
        &s,
        &mssql(),
        false,
    )
    .unwrap_err();
    assert!(matches!(e, WriteError::DependentBlocksDelete(_)), "{e}");
}

#[test]
fn confirmed_dependents_are_removed_explicitly_then_guarded_g28() {
    let s = sales().build();
    let dep = |k: i64| DependentEdge {
        edge_type: TypeId::new("fk:dbo.Employee.FK_Employee_Manager"),
        key: vec![KeyValue::Int(k)],
    };
    let p = plan(
        &[delete(
            nid("dbo.Employee", &[1]),
            DeleteConfirmation::Confirmed(vec![dep(2), dep(3)]),
        )],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "UPDATE [dbo].[Employee] SET [ManagerId] = NULL WHERE [EmployeeId] = 2 AND [ManagerId] = 1",
            "UPDATE [dbo].[Employee] SET [ManagerId] = NULL WHERE [EmployeeId] = 3 AND [ManagerId] = 1",
            "SELECT TOP (1001) [EmployeeId] FROM [dbo].[Employee] WHERE [ManagerId] = 1 ORDER BY [EmployeeId]",
            "DELETE FROM [dbo].[Employee] WHERE [EmployeeId] = 1",
        ]
    );
    assert_eq!(p.statements[2].expect, Expect::ResultRows(0));
    assert_eq!(p.statements[2].on_mismatch, Mismatch::UnconfirmedDependents);
    assert_eq!(
        p.summary,
        vec!["Delete dbo.Employee #1 after removing 2 confirmed relationships"]
    );
    assert!(!p.script().to_ascii_uppercase().contains("CASCADE"));
}

#[test]
fn junction_dependents_are_deleted_rows() {
    let s = sales().build();
    let p = plan(
        &[delete(
            nid("dbo.Product", &[5]),
            DeleteConfirmation::Confirmed(vec![DependentEdge {
                edge_type: TypeId::new("fk:dbo.OrderLine.FK_Line_Product"),
                key: vec![KeyValue::Int(7), KeyValue::Int(5)],
            }]),
        )],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p)[0],
        "DELETE FROM [dbo].[OrderLine] WHERE [OrderId] = 7 AND [ProductId] = 5"
    );
    assert_eq!(
        sqls(&p).last().unwrap(),
        &"DELETE FROM [dbo].[Product] WHERE [ProductId] = 5"
    );
}

#[test]
fn nodes_without_dependent_edge_types_delete_directly() {
    let s = sales().build();
    // OrderLine is referenced by nothing.
    let p = plan(
        &[delete(
            nid("dbo.OrderLine", &[7, 5]),
            DeleteConfirmation::NotReviewed,
        )],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec!["DELETE FROM [dbo].[OrderLine] WHERE [OrderId] = 7 AND [ProductId] = 5"]
    );
    // Confirming an unrelated edge type is an error, not ignored.
    let e = plan_writes(
        &[delete(
            nid("dbo.OrderLine", &[7, 5]),
            DeleteConfirmation::Confirmed(vec![DependentEdge {
                edge_type: TypeId::new("fk:dbo.Order.FK_Order_Customer"),
                key: vec![KeyValue::Int(1)],
            }]),
        )],
        &s,
        &mssql(),
        false,
    )
    .unwrap_err();
    assert!(matches!(e, WriteError::Invalid(_)));
}

#[test]
fn native_node_delete_reviews_edges_from_and_to_it() {
    let s = native_schema();
    let e = plan_writes(
        &[delete(
            nid("dbo.Order", &[7]),
            DeleteConfirmation::NotReviewed,
        )],
        &s,
        &mssql(),
        false,
    )
    .unwrap_err();
    let WriteError::DependentReviewRequired { queries, .. } = e else {
        panic!("{e:?}");
    };
    // Placed (declared Customer → Order) and the unconstrained Likes.
    assert_eq!(queries.len(), 2);
    assert_eq!(
        queries[0].sql,
        "SELECT TOP (1001) CAST($edge_id AS nvarchar(1000)) AS [edge_id] FROM [dbo].[Placed] \
         WHERE $from_id = (SELECT $node_id FROM [dbo].[Order] WHERE [OrderId] = 7) \
         OR $to_id = (SELECT $node_id FROM [dbo].[Order] WHERE [OrderId] = 7) ORDER BY [edge_id]"
    );
    let edge_id = r#"{"type":"edge","schema":"dbo","table":"Placed","id":0}"#;
    let p = plan(
        &[delete(
            nid("dbo.Order", &[7]),
            DeleteConfirmation::Confirmed(vec![DependentEdge {
                edge_type: TypeId::new("dbo.Placed"),
                key: vec![KeyValue::Text(edge_id.into())],
            }]),
        )],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p)[0],
        format!("DELETE FROM [dbo].[Placed] WHERE $edge_id = N'{edge_id}'")
    );
    assert_eq!(p.statements.len(), 4, "remove, two guards, delete");
}

// ---- Cypher targets ---------------------------------------------------

#[test]
fn age_writes_are_cypher_inside_a_transaction() {
    let s = cypher_schema();
    let t = target(DatabaseType::Postgres, &[GraphDialect::PgAge]);
    let p = plan(
        &[
            StagedChange::CreateNode {
                type_id: TypeId::new("age:Person"),
                values: vec![("name".into(), json!("O'Brien $$"))],
            },
            StagedChange::CreateEdge {
                edge_type: TypeId::new("age:KNOWS"),
                source: person("844424930131969"),
                target: person("844424930131970"),
                properties: vec![("since".into(), json!(2020))],
            },
        ],
        &s,
        &t,
    );
    assert_eq!(p.transaction.begin.as_deref(), Some("BEGIN"));
    assert!(p.transaction.atomic);
    let q = sqls(&p);
    assert_eq!(
        q[0],
        "SELECT * FROM ag_catalog.cypher('social', $q1$ CREATE (n:`Person` {`name`: 'O\\'Brien $$'}) RETURN id(n) $q1$) AS (v ag_catalog.agtype)"
    );
    assert!(
        q[1].contains("WHERE ca = 1 AND cb = 1 RETURN 1"),
        "{}",
        q[1]
    );
    assert!(q[2].contains(
        "MATCH (a:`Person`), (b:`Person`) WHERE id(a) = 844424930131969 AND id(b) = 844424930131970 CREATE (a)-[r:`KNOWS` {`since`: 2020}]->(b) RETURN id(r)"
    ));
}

#[test]
fn falkordb_writes_are_graph_queries_and_not_atomic() {
    let s = cypher_schema();
    let t = target(DatabaseType::Redis, &[GraphDialect::FalkorDb]);
    let p = plan(
        &[delete(
            person("3"),
            DeleteConfirmation::Confirmed(vec![DependentEdge {
                edge_type: TypeId::new("age:KNOWS"),
                key: vec![KeyValue::Int(11)],
            }]),
        )],
        &s,
        &t,
    );
    assert!(!p.transaction.atomic);
    assert!(p.notes[0].contains("FalkorDB"));
    let q = sqls(&p);
    assert_eq!(
        q[0],
        "GRAPH.QUERY \"social\" \"MATCH ()-[r:`KNOWS`]->() WHERE id(r) = 11 WITH r, id(r) AS rid DELETE r RETURN rid\""
    );
    assert!(
        q[1].starts_with(
            "GRAPH.QUERY \"social\" \"MATCH (n:`Person`)-[r:`KNOWS`]-() WHERE id(n) = 3"
        )
    );
    assert_eq!(p.statements[1].expect, Expect::ResultRows(0));
    assert!(
        q[2].contains("OPTIONAL MATCH (n)-[r]-() WITH n, count(r) AS deps WHERE deps = 0 DELETE n"),
        "never DETACH DELETE: {}",
        q[2]
    );
    assert!(!q[2].contains("DETACH"));
    // A FalkorDB connection has no SQL tables to write.
    assert!(
        plan_writes(
            &[StagedChange::DeleteEdge {
                edge: fk_edge(
                    "fk:dbo.Order.FK_Order_ShipTo",
                    nid("dbo.Order", &[7]),
                    nid("dbo.Address", &[3]),
                ),
            }],
            &sales().build(),
            &t,
            false
        )
        .is_err()
    );
}

#[test]
fn transactions_per_dialect() {
    assert_eq!(
        transaction_for(Dialect::MySql).begin.as_deref(),
        Some("START TRANSACTION")
    );
    assert_eq!(
        transaction_for(Dialect::Sqlite).begin.as_deref(),
        Some("BEGIN")
    );
    assert_eq!(
        transaction_for(Dialect::SqlServer).rollback.as_deref(),
        Some("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
    );
    assert_eq!(transaction_for(Dialect::Oracle).begin, None);
}

#[test]
fn mysql_and_oracle_prechecks_select_from_dual() {
    let mut c = sales();
    c.0.dialect = Dialect::MySql;
    let s = c.build();
    let p = plan(
        &[StagedChange::CreateEdge {
            edge_type: TypeId::new("fk:dbo.Order.FK_Order_ShipTo"),
            source: nid("dbo.Order", &[7]),
            target: nid("dbo.Address", &[3]),
            properties: vec![],
        }],
        &s,
        &target(DatabaseType::MySql, &[]),
    );
    assert_eq!(
        sqls(&p)[0],
        "SELECT 1 AS `ok` FROM DUAL WHERE (SELECT COUNT(*) FROM `dbo`.`Address` WHERE `AddressId` = 3) = 1"
    );
}

// ---- G16 / G17 ----------------------------------------------------------

#[test]
fn identifiers_with_brackets_and_spaces_are_quoted_g16() {
    let s = Catalog::new(Dialect::SqlServer)
        .table(
            "my schema",
            "Order]Line",
            &[("Id", "int", false), ("Note [x]", "nvarchar(10)", true)],
        )
        .pk("my schema", "Order]Line", &["Id"])
        .build();
    let p = plan(
        &[StagedChange::UpdateProperties {
            node: nid("my schema.Order]Line", &[1]),
            changes: vec![("note [x]".into(), json!("y"))],
            check: ConcurrencyCheck::OriginalValues(vec![("Note [x]".into(), Value::Null)]),
        }],
        &s,
        &mssql(),
    );
    assert_eq!(
        sqls(&p),
        vec![
            "UPDATE [my schema].[Order]]Line] SET [Note [x]]] = N'y' WHERE [Id] = 1 AND [Note [x]]] IS NULL"
        ]
    );
}

proptest! {
    /// Any value text renders as one literal: swapping it for a benign
    /// value changes nothing else in the statement (G17).
    #[test]
    fn values_never_become_sql(v in ".{0,24}") {
        let s = sales().build();
        let mk = |value: &str| StagedChange::UpdateProperties {
            node: nid("dbo.Customer", &[1]),
            changes: vec![("Region".into(), json!(value))],
            check: ConcurrencyCheck::OriginalValues(vec![("Region".into(), json!(value))]),
        };
        for t in [mssql(), target(DatabaseType::Postgres, &[]), target(DatabaseType::MySql, &[])] {
            let d = t.family();
            let evil = plan(&[mk(&v)], &s, &t);
            let benign = plan(&[mk("X")], &s, &t);
            let lit = value_literal(d, &json!(v));
            let x = value_literal(d, &json!("X"));
            prop_assert_eq!(evil.statements[0].sql.replace(&lit, &x), benign.statements[0].sql.clone());
        }
    }

    /// Arbitrary table and column names stay inside their quotes (G16).
    #[test]
    fn identifiers_never_escape(table in "[a-z\\]\\[\"` ;'-]{1,8}", col in "[a-z\\]\\[\"` ;'-]{1,8}") {
        prop_assume!(!col.eq_ignore_ascii_case("id"));
        for d in [Dialect::SqlServer, Dialect::Postgres, Dialect::MySql] {
            let s = Catalog::new(d)
                .table("s", &table, &[("id", "int", false), (col.as_str(), "int", true)])
                .pk("s", &table, &["id"])
                .build();
            let t = match d {
                Dialect::SqlServer => mssql(),
                Dialect::MySql => target(DatabaseType::MySql, &[]),
                _ => target(DatabaseType::Postgres, &[]),
            };
            let p = plan(&[StagedChange::UpdateProperties {
                node: nid(&format!("s.{table}"), &[1]),
                changes: vec![(col.clone(), json!(5))],
                check: ConcurrencyCheck::OriginalValues(vec![(col.clone(), json!(4))]),
            }], &s, &t);
            let q = |n: &str| quote_ident(d, n);
            let expected = format!(
                "UPDATE {}.{} SET {} = 5 WHERE {} = 1 AND {} = 4",
                q("s"), q(&table), q(&col), q("id"), q(&col)
            );
            prop_assert_eq!(p.statements[0].sql.clone(), expected);
        }
    }
}

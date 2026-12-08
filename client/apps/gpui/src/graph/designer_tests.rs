use super::*;
use sqlly_intel::graph::fk_generate::{FkColumnRow, FkForeignKeyRow, FkPrimaryKeyRow};
use sqlly_lang::graph::model::sample_social_graph;

fn col(table: &str, column: &str) -> FkColumnRow {
    FkColumnRow {
        schema: "public".into(),
        table: table.into(),
        column: column.into(),
        data_type: Some("integer".into()),
        nullable: Some(false),
    }
}

fn pk(table: &str) -> FkPrimaryKeyRow {
    FkPrimaryKeyRow {
        schema: "public".into(),
        table: table.into(),
        column: "id".into(),
        ordinal: 1,
    }
}

fn fk(name: &str, from: (&str, &str), to: &str) -> FkForeignKeyRow {
    FkForeignKeyRow {
        constraint: name.into(),
        from_schema: "public".into(),
        from_table: from.0.into(),
        from_column: from.1.into(),
        to_schema: "public".into(),
        to_table: to.into(),
        to_column: "id".into(),
    }
}

/// customers, orders (→ customers), products, order_items (orders ×
/// products link table).
fn catalog() -> FkSchema {
    let columns = vec![
        col("customers", "id"),
        col("customers", "name"),
        col("orders", "id"),
        col("orders", "customer_id"),
        col("products", "id"),
        col("order_items", "order_id"),
        col("order_items", "product_id"),
        col("order_items", "qty"),
    ];
    let pks = vec![pk("customers"), pk("orders"), pk("products")];
    let fks = vec![
        fk("fk_order_customer", ("orders", "customer_id"), "customers"),
        fk("fk_item_order", ("order_items", "order_id"), "orders"),
        fk("fk_item_product", ("order_items", "product_id"), "products"),
    ];
    FkSchema::from_rows(&columns, &pks, &fks)
}

fn t(name: &str) -> TableRef {
    TableRef::new(Some("public"), name)
}

fn empty_design() -> GraphDesign {
    GraphDesign::new(PropertyGraph::new("shop"), Some(catalog()))
}

#[test]
fn build_a_graph_from_nothing() {
    let mut d = empty_design();
    assert_eq!(
        d.available_tables(),
        vec![t("customers"), t("orders"), t("products")]
    );
    assert!(d.available_foreign_keys().is_empty());

    let sel = d.apply(DesignOp::AddVertexTable(t("customers"))).unwrap();
    assert_eq!(sel, Some(Selection::Vertex("customers".into())));
    d.apply(DesignOp::AddVertexTable(t("orders"))).unwrap();
    d.apply(DesignOp::AddVertexTable(t("products"))).unwrap();
    assert!(d.available_tables().is_empty());

    let fks = d.available_foreign_keys();
    assert_eq!(fks.len(), 1);
    assert_eq!(fks[0].constraint.name, "fk_order_customer");
    let sel = d
        .apply(DesignOp::AddForeignKeyEdge {
            table: t("orders"),
            constraint: "fk_order_customer".into(),
        })
        .unwrap();
    assert_eq!(sel, Some(Selection::Edge("orders_customer".into())));
    let e = d.graph.edge("orders_customer").unwrap();
    assert_eq!(e.labels[0].name, "HasCustomer");
    assert_eq!(e.connections[0].source.vertex, "orders");
    assert_eq!(e.connections[0].destination.vertex, "customers");
    assert!(d.available_foreign_keys().is_empty());

    assert_eq!(d.available_link_tables(), vec![t("order_items")]);
    d.apply(DesignOp::AddLinkTableEdge(t("order_items")))
        .unwrap();
    let items = d.graph.edge("order_items").unwrap();
    assert_eq!(items.connections[0].source.vertex, "orders");
    assert_eq!(items.connections[0].destination.vertex, "products");
    assert!(d.available_link_tables().is_empty());
    assert!(d.issues().is_empty());

    let sql = d
        .script(
            GraphTarget::Native(GraphDialect::PgPgq),
            ScriptMode::Migration,
            &ScriptOptions::default(),
        )
        .unwrap();
    assert!(sql.contains("CREATE PROPERTY GRAPH shop"));
    assert!(
        sql.contains("public.order_items AS order_items") || sql.contains("public.order_items KEY")
    );
}

#[test]
fn renaming_a_vertex_follows_its_edges_and_rejects_duplicates() {
    let mut d = GraphDesign::new(sample_social_graph(), None);
    d.apply(DesignOp::RenameElement {
        from: Selection::Vertex("person".into()),
        to: "people".into(),
    })
    .unwrap();
    assert!(d.graph.vertex("people").is_some());
    assert_eq!(
        d.graph.edge("knows").unwrap().connections[0].source.vertex,
        "people"
    );
    assert_eq!(
        d.graph.edge("works_at").unwrap().connections[0]
            .source
            .vertex,
        "people"
    );
    assert!(d.issues().is_empty());

    assert_eq!(
        d.apply(DesignOp::RenameElement {
            from: Selection::Vertex("people".into()),
            to: "COMPANY".into(),
        }),
        Err(DesignError::DuplicateAlias("COMPANY".into()))
    );
    assert_eq!(
        d.apply(DesignOp::RenameElement {
            from: Selection::Edge("knows".into()),
            to: "  ".into(),
        }),
        Err(DesignError::EmptyName)
    );
    assert_eq!(
        d.apply(DesignOp::RenameGraph("social".into())),
        Err(DesignError::NoChange)
    );
}

#[test]
fn labels_properties_and_direction_edit_in_place() {
    let mut d = GraphDesign::new(PropertyGraph::new("shop"), Some(catalog()));
    d.apply(DesignOp::AddVertexTable(t("customers"))).unwrap();
    let c = Selection::Vertex("customers".into());
    d.apply(DesignOp::RenameLabel {
        element: c.clone(),
        to: "Client".into(),
    })
    .unwrap();
    assert_eq!(d.graph.vertex_labels(), vec!["Client"]);

    assert_eq!(
        d.property_choices(&c),
        vec![("id".to_string(), true), ("name".to_string(), true)]
    );
    d.apply(DesignOp::SetProperty {
        element: c.clone(),
        name: "id".into(),
        on: false,
    })
    .unwrap();
    assert_eq!(
        d.property_choices(&c),
        vec![("id".to_string(), false), ("name".to_string(), true)]
    );
    // Re-adding keeps the table's column order and its type.
    d.apply(DesignOp::SetProperty {
        element: c.clone(),
        name: "id".into(),
        on: true,
    })
    .unwrap();
    let props = &d.graph.vertex("customers").unwrap().labels[0].properties;
    assert_eq!(props[0].name, "id");
    assert_eq!(props[0].data_type.as_deref(), Some("integer"));

    let mut s = GraphDesign::new(sample_social_graph(), None);
    s.apply(DesignOp::ReverseEdge("works_at".into())).unwrap();
    let c = &s.graph.edge("works_at").unwrap().connections[0];
    assert_eq!(
        (c.source.vertex.as_str(), c.destination.vertex.as_str()),
        ("company", "person")
    );
    assert_eq!(c.source.edge_columns, vec!["company_id"]);
}

#[test]
fn removing_a_vertex_removes_its_edges_and_undo_restores() {
    let mut d = GraphDesign::new(sample_social_graph(), None);
    assert!(!d.can_undo());
    d.apply(DesignOp::Remove(Selection::Vertex("post".into())))
        .unwrap();
    assert!(d.graph.vertex("post").is_none());
    assert!(d.graph.edge("likes").is_none());
    assert!(d.graph.edge("tagged").is_none());
    assert!(d.graph.edge("knows").is_some());
    assert!(d.issues().is_empty());
    assert!(d.can_undo());
    assert!(d.undo());
    assert_eq!(d.graph, sample_social_graph());
    assert!(!d.undo());
    assert_eq!(
        d.apply(DesignOp::Remove(Selection::Edge("nope".into()))),
        Err(DesignError::UnknownElement)
    );
}

#[test]
fn catalog_ops_without_a_catalog_are_refused() {
    let mut d = GraphDesign::new(PropertyGraph::new("g"), None);
    assert_eq!(
        d.apply(DesignOp::AddVertexTable(t("customers"))),
        Err(DesignError::NotInCatalog)
    );
    assert!(d.available_tables().is_empty());
    assert!(!d.can_undo());
}

#[test]
fn canvas_graph_names_boxes_and_arrows() {
    let d = GraphDesign::new(sample_social_graph(), None);
    let (er, aliases) = d.to_er();
    assert_eq!(aliases, vec!["person", "company", "post", "tag"]);
    // Label and alias differ only in case: the box shows the alias alone.
    assert_eq!(er.nodes[0].table, "person");
    assert!(er.nodes[0].columns[0].in_key);
    assert_eq!(er.edges.len(), 4);
    assert_eq!(er.edges[0].label, "Knows");
    assert_eq!((er.edges[0].from, er.edges[0].to), (0, 0));
    assert_eq!(
        er.edges[1].pairs,
        vec![("person_id".to_string(), "company_id".to_string())]
    );
}

#[test]
fn replace_scripts_recreate_pgq_definitions_only() {
    let mut g = sample_social_graph();
    g.dialect = Some(GraphDialect::PgPgq);
    let d = GraphDesign::new(g, None);
    let pgq = d
        .script(
            GraphTarget::Native(GraphDialect::PgPgq),
            ScriptMode::Replace,
            &ScriptOptions::default(),
        )
        .unwrap();
    assert!(pgq.starts_with("DROP PROPERTY GRAPH social;\nCREATE PROPERTY GRAPH social"));
    let tsql = d
        .script(
            GraphTarget::Native(GraphDialect::SqlServer),
            ScriptMode::Replace,
            &ScriptOptions::default(),
        )
        .unwrap();
    assert!(!tsql.contains("DROP"));
    assert!(tsql.contains("AS NODE"));
    assert_eq!(
        d.script(
            GraphTarget::Native(GraphDialect::FalkorDb),
            ScriptMode::Replace,
            &ScriptOptions::default(),
        ),
        Err(GraphGenError::Unsupported)
    );
}

#[test]
fn replace_scripts_rename_same_named_properties_whose_types_differ() {
    // PostgreSQL 19 wants one type per property name across the graph.
    let mut g = PropertyGraph::new("people");
    for (table, ty) in [
        ("customer", "character varying(40)"),
        ("employee", "character varying(20)"),
    ] {
        g.vertex_tables.push(VertexTable {
            alias: table.into(),
            table: t(table),
            key: vec!["id".into()],
            labels: vec![sqlly_lang::graph::LabelDef {
                name: table.into(),
                properties: vec![
                    PropertyDef::column("id"),
                    PropertyDef {
                        name: "first_name".into(),
                        expression: None,
                        data_type: Some(ty.into()),
                    },
                ],
            }],
        });
    }
    let d = GraphDesign::new(g, None);
    let pgq = d
        .script(
            GraphTarget::Native(GraphDialect::PgPgq),
            ScriptMode::Replace,
            &ScriptOptions::default(),
        )
        .unwrap();
    assert!(
        pgq.contains("LABEL customer PROPERTIES (id, first_name)"),
        "{pgq}"
    );
    assert!(
        pgq.contains("LABEL employee PROPERTIES (id, first_name AS employee_first_name)"),
        "{pgq}"
    );
    let tsql = d
        .script(
            GraphTarget::Native(GraphDialect::SqlServer),
            ScriptMode::Replace,
            &ScriptOptions::default(),
        )
        .unwrap();
    assert!(!tsql.contains("employee_first_name"), "{tsql}");
}

#[test]
fn error_and_issue_texts_are_localized() {
    assert!(!design_error_text(&DesignError::EmptyName).is_empty());
    assert!(design_error_text(&DesignError::DuplicateAlias("x".into())).contains('x'));
    assert!(issue_text(&ModelIssue::ElementWithoutLabel("e".into())).contains('e'));
    assert!(
        issue_text(&ModelIssue::UnknownEndpointVertex {
            edge: "knows".into(),
            vertex: "ghost".into()
        })
        .contains("ghost")
    );
}

#[test]
fn boxes_name_their_label_when_it_differs_from_the_alias() {
    let mut d = GraphDesign::new(PropertyGraph::new("shop"), Some(catalog()));
    d.apply(DesignOp::AddVertexTable(t("orders"))).unwrap();
    let (er, aliases) = d.to_er();
    assert_eq!(aliases, vec!["orders"]);
    assert_eq!(er.nodes[0].table, "orders : Order");
}

fn test_context() -> ToolDialogContext {
    let secret = sqlly_core::SecretRef {
        provider: sqlly_core::SecretProvider::InMemory,
        key: "k".to_string(),
    };
    let profile = sqlly_core::ConnectionProfile::sql_login("test", "host", "sa", secret);
    ToolDialogContext::new(profile, sqlly_services::Services::new())
}

#[gpui::test]
fn designer_view_edits_redraw_and_script(cx: &mut gpui::TestAppContext) {
    crate::ensure_test_tokio_runtime();
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
    cx.dispatcher.allow_parking();
    let seed = DesignerSeed {
        graph: PropertyGraph::new("shop"),
        target: Some(GraphTarget::Native(GraphDialect::PgPgq)),
        catalog: Some(catalog()),
        mode: ScriptMode::Migration,
        database: "shop".into(),
    };
    let (view, cx) =
        cx.add_window_view(|window, cx| GraphDesignerView::new(test_context(), seed, window, cx));
    view.update_in(cx, |v, window, cx| {
        v.apply(DesignOp::AddVertexTable(t("customers")), window, cx);
        v.apply(DesignOp::AddVertexTable(t("orders")), window, cx);
        v.apply(
            DesignOp::AddForeignKeyEdge {
                table: t("orders"),
                constraint: "fk_order_customer".into(),
            },
            window,
            cx,
        );
        // The new edge is selected and its name is in the editor.
        assert_eq!(v.selected, Some(Selection::Edge("orders_customer".into())));
        assert_eq!(v.alias_input.read(cx).value().as_ref(), "orders_customer");
        assert_eq!(v.node_aliases, vec!["customers", "orders"]);
    });
    cx.run_until_parked();
    view.update_in(cx, |v, window, cx| {
        // Renaming through the input commits on Enter.
        v.alias_input
            .update(cx, |s, cx| s.set_value("placed_by", window, cx));
        v.commit_field(Field::Alias, window, cx);
        assert!(v.design.graph.edge("placed_by").is_some());
        let sql = v.script().unwrap();
        assert!(sql.contains("public.orders AS placed_by"), "{sql}");
        v.undo(window, cx);
        assert!(v.design.graph.edge("orders_customer").is_some());
    });
}

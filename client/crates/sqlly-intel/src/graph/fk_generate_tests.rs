use super::*;
use sqlly_lang::sqlmodel::Dialect;

fn col(table: &str, column: &str, ty: &str) -> FkColumnRow {
    FkColumnRow {
        schema: "public".into(),
        table: table.into(),
        column: column.into(),
        data_type: Some(ty.into()),
        nullable: Some(false),
    }
}

fn pk(table: &str, column: &str, ordinal: i64) -> FkPrimaryKeyRow {
    FkPrimaryKeyRow {
        schema: "public".into(),
        table: table.into(),
        column: column.into(),
        ordinal,
    }
}

fn fk(name: &str, from: (&str, &str), to: (&str, &str)) -> FkForeignKeyRow {
    FkForeignKeyRow {
        constraint: name.into(),
        from_schema: "public".into(),
        from_table: from.0.into(),
        from_column: from.1.into(),
        to_schema: "public".into(),
        to_table: to.0.into(),
        to_column: to.1.into(),
    }
}

/// customers, employees (self-referencing manager), orders (two FKs, but
/// referenced by order_items), products, order_items (classic junction),
/// audit_log (no key).
fn shop() -> FkSchema {
    let columns = vec![
        col("customers", "id", "integer"),
        col("customers", "name", "text"),
        col("employees", "id", "integer"),
        col("employees", "name", "text"),
        col("employees", "manager_id", "integer"),
        col("orders", "id", "integer"),
        col("orders", "customer_id", "integer"),
        col("orders", "employee_id", "integer"),
        col("orders", "placed_at", "timestamp"),
        col("products", "id", "integer"),
        col("products", "name", "text"),
        col("products", "price", "numeric"),
        col("order_items", "order_id", "integer"),
        col("order_items", "product_id", "integer"),
        col("order_items", "qty", "integer"),
        col("audit_log", "message", "text"),
    ];
    let pks = vec![
        pk("customers", "id", 1),
        pk("employees", "id", 1),
        pk("orders", "id", 1),
        pk("products", "id", 1),
        // Out of order on purpose: the key follows the ordinal.
        pk("order_items", "product_id", 2),
        pk("order_items", "order_id", 1),
    ];
    let fks = vec![
        fk(
            "fk_emp_mgr",
            ("employees", "manager_id"),
            ("employees", "id"),
        ),
        fk(
            "fk_order_customer",
            ("orders", "customer_id"),
            ("customers", "id"),
        ),
        fk(
            "fk_order_employee",
            ("orders", "employee_id"),
            ("employees", "id"),
        ),
        fk(
            "fk_item_product",
            ("order_items", "product_id"),
            ("products", "id"),
        ),
        fk(
            "fk_item_order",
            ("order_items", "order_id"),
            ("orders", "id"),
        ),
    ];
    FkSchema::from_rows(&columns, &pks, &fks)
}

fn shop_draft() -> FkGraphDraft {
    infer_graph(
        &shop(),
        &FkGenerateOptions {
            graph_name: "shop".into(),
            ..FkGenerateOptions::default()
        },
    )
}

fn t(name: &str) -> TableRef {
    TableRef::new(Some("public"), name)
}

#[test]
fn rows_fold_into_tables_keys_and_constraints() {
    let s = shop();
    let items = s.table(&t("order_items")).unwrap();
    assert_eq!(items.primary_key, vec!["order_id", "product_id"]);
    assert_eq!(items.foreign_keys.len(), 2);
    assert_eq!(
        items
            .columns
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["order_id", "product_id", "qty"]
    );
    let audit = s.table(&t("audit_log")).unwrap();
    assert!(audit.primary_key.is_empty());
}

#[test]
fn compound_foreign_keys_fold_into_one_constraint() {
    let fks = vec![
        fk("fk_line_order", ("lines", "order_id"), ("orders", "id")),
        fk("fk_line_order", ("lines", "order_rev"), ("orders", "rev")),
    ];
    let s = FkSchema::from_rows(&[], &[], &fks);
    let lines = s.table(&t("lines")).unwrap();
    assert_eq!(lines.foreign_keys.len(), 1);
    assert_eq!(lines.foreign_keys[0].columns, vec!["order_id", "order_rev"]);
    assert_eq!(lines.foreign_keys[0].referenced_columns, vec!["id", "rev"]);
    assert!(s.table(&t("orders")).is_some());
}

#[test]
fn entities_become_vertices_and_link_tables_edges() {
    let d = shop_draft();
    let g = &d.graph;
    let vertices: Vec<(&str, &str)> = g
        .vertex_tables
        .iter()
        .map(|v| (v.alias.as_str(), v.labels[0].name.as_str()))
        .collect();
    assert_eq!(
        vertices,
        vec![
            ("customers", "Customer"),
            ("employees", "Employee"),
            ("orders", "Order"),
            ("products", "Product"),
        ]
    );
    // Every column is a vertex property, with its type.
    let order = g.vertex("orders").unwrap();
    assert_eq!(order.key, vec!["id"]);
    assert_eq!(order.labels[0].properties.len(), 4);
    assert_eq!(
        order.labels[0].properties[3].data_type.as_deref(),
        Some("timestamp")
    );

    let items = g.edge("order_items").unwrap();
    assert_eq!(items.labels[0].name, "OrderItem");
    assert_eq!(items.key, vec!["order_id", "product_id"]);
    let c = &items.connections[0];
    // Source is the foreign key whose column comes first in the table.
    assert_eq!(c.source.vertex, "orders");
    assert_eq!(c.source.edge_columns, vec!["order_id"]);
    assert_eq!(c.destination.vertex, "products");
    assert_eq!(
        items.labels[0]
            .properties
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["qty"]
    );
    assert!(matches!(
        d.origin("order_items"),
        Some(ElementOrigin::JunctionEdge { .. })
    ));
    assert!(g.validate().is_empty(), "{:?}", g.validate());
}

#[test]
fn foreign_keys_on_entities_become_edges_over_the_same_table() {
    let d = shop_draft();
    let g = &d.graph;
    let edge = |alias: &str| g.edge(alias).unwrap_or_else(|| panic!("no edge {alias}"));

    let oc = edge("orders_customer");
    // `Customer` is already a vertex label, so the edge label gets `Has`.
    assert_eq!(oc.labels[0].name, "HasCustomer");
    assert!(oc.labels[0].properties.is_empty());
    assert_eq!(oc.table, t("orders"));
    assert_eq!(oc.key, vec!["id"]);
    let c = &oc.connections[0];
    assert_eq!(c.source.vertex, "orders");
    assert_eq!(c.source.edge_columns, vec!["id"]);
    assert_eq!(c.destination.vertex, "customers");
    assert_eq!(c.destination.edge_columns, vec!["customer_id"]);
    assert_eq!(c.destination.vertex_columns, vec!["id"]);

    // Self-reference: the stem is not a vertex label, so it stays plain.
    let mgr = edge("employees_manager");
    assert_eq!(mgr.labels[0].name, "Manager");
    assert_eq!(mgr.connections[0].source.vertex, "employees");
    assert_eq!(mgr.connections[0].destination.vertex, "employees");

    assert_eq!(edge("orders_employee").labels[0].name, "HasEmployee");
    assert!(matches!(
        d.origin("employees_manager"),
        Some(ElementOrigin::ForeignKeyEdge { constraint, .. }) if constraint == "fk_emp_mgr"
    ));
    assert_eq!(
        g.edge_labels_between(Some("Order"), Some("Customer")),
        vec!["HasCustomer"]
    );
}

#[test]
fn keyless_tables_are_reported_not_guessed() {
    let d = shop_draft();
    assert!(d.warnings.contains(&FkWarning::NoPrimaryKey {
        table: t("audit_log")
    }));
    assert!(d.graph.vertex("audit_log").is_none());
    assert_eq!(d.warnings[0].key(), "no_primary_key");
}

#[test]
fn surrogate_keyed_and_keyless_link_tables_are_edges() {
    let columns = vec![
        col("users", "id", "integer"),
        col("follows", "id", "integer"),
        col("follows", "follower_id", "integer"),
        col("follows", "followee_id", "integer"),
        col("follows", "since", "date"),
        col("likes", "user_id", "integer"),
        col("likes", "post_id", "integer"),
        col("posts", "id", "integer"),
    ];
    let pks = vec![
        pk("users", "id", 1),
        pk("follows", "id", 1),
        pk("posts", "id", 1),
    ];
    let fks = vec![
        fk("f1", ("follows", "follower_id"), ("users", "id")),
        fk("f2", ("follows", "followee_id"), ("users", "id")),
        fk("l1", ("likes", "user_id"), ("users", "id")),
        fk("l2", ("likes", "post_id"), ("posts", "id")),
    ];
    let d = infer_graph(
        &FkSchema::from_rows(&columns, &pks, &fks),
        &FkGenerateOptions::default(),
    );
    let follows = d.graph.edge("follows").unwrap();
    assert_eq!(follows.labels[0].name, "Follow");
    assert_eq!(
        follows.connections[0].source.edge_columns,
        vec!["follower_id"]
    );
    assert_eq!(
        follows.labels[0]
            .properties
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>(),
        vec!["id", "since"]
    );
    let likes = d.graph.edge("likes").unwrap();
    assert_eq!(likes.key, vec!["user_id", "post_id"]);
    assert!(
        d.warnings
            .contains(&FkWarning::JunctionWithoutKey { table: t("likes") })
    );
    assert!(d.graph.validate().is_empty());
}

#[test]
fn wide_tables_with_two_parents_stay_entities() {
    let mut columns = vec![
        col("a", "id", "integer"),
        col("b", "id", "integer"),
        col("ab", "id", "integer"),
        col("ab", "a_id", "integer"),
        col("ab", "b_id", "integer"),
    ];
    for c in ["c1", "c2", "c3", "c4"] {
        columns.push(col("ab", c, "text"));
    }
    let pks = vec![pk("a", "id", 1), pk("b", "id", 1), pk("ab", "id", 1)];
    let fks = vec![
        fk("x", ("ab", "a_id"), ("a", "id")),
        fk("y", ("ab", "b_id"), ("b", "id")),
    ];
    let schema = FkSchema::from_rows(&columns, &pks, &fks);
    let d = infer_graph(&schema, &FkGenerateOptions::default());
    assert!(d.graph.vertex("ab").is_some());
    assert_eq!(d.graph.edge_tables.len(), 2);

    // Junction detection off: even the classic shape stays a vertex.
    let d = infer_graph(
        &shop(),
        &FkGenerateOptions {
            detect_junctions: false,
            ..FkGenerateOptions::default()
        },
    );
    assert!(d.graph.vertex("order_items").is_some());
}

#[test]
fn overrides_force_roles_and_demote_broken_junctions() {
    let opts = FkGenerateOptions {
        overrides: vec![
            (t("orders"), TableRole::Edge),
            (t("audit_log"), TableRole::Skip),
        ],
        ..FkGenerateOptions::default()
    };
    let d = infer_graph(&shop(), &opts);
    let orders = d.graph.edge("orders").unwrap();
    assert_eq!(orders.connections[0].source.vertex, "customers");
    assert_eq!(orders.connections[0].destination.vertex, "employees");
    // order_items points at orders, which is no longer a vertex.
    assert!(d.warnings.contains(&FkWarning::JunctionDemoted {
        table: t("order_items")
    }));
    assert!(d.warnings.contains(&FkWarning::ReferencedTableNotVertex {
        table: t("order_items"),
        constraint: "fk_item_order".into(),
        references: t("orders"),
    }));
    assert!(d.graph.vertex("order_items").is_some());
    // Skipped tables are silent.
    assert!(!d.warnings.iter().any(|w| w.table() == &t("audit_log")));

    let d = infer_graph(
        &shop(),
        &FkGenerateOptions {
            overrides: vec![(t("products"), TableRole::Edge)],
            ..FkGenerateOptions::default()
        },
    );
    assert!(d.warnings.contains(&FkWarning::CannotBeEdge {
        table: t("products")
    }));
    assert!(d.graph.vertex("products").is_some());
}

#[test]
fn include_list_limits_the_graph_and_reports_dangling_keys() {
    let d = infer_graph(
        &shop(),
        &FkGenerateOptions {
            include: Some(vec![t("customers"), t("orders")]),
            ..FkGenerateOptions::default()
        },
    );
    assert_eq!(d.graph.vertex_tables.len(), 2);
    assert_eq!(d.graph.edge_tables.len(), 1);
    assert!(d.warnings.contains(&FkWarning::ReferencedTableNotVertex {
        table: t("orders"),
        constraint: "fk_order_employee".into(),
        references: t("employees"),
    }));
}

#[test]
fn same_table_name_in_two_schemas_gets_distinct_aliases_and_labels() {
    let columns = vec![
        FkColumnRow {
            schema: "sales".into(),
            table: "customers".into(),
            column: "id".into(),
            ..FkColumnRow::default()
        },
        FkColumnRow {
            schema: "crm".into(),
            table: "customers".into(),
            column: "id".into(),
            ..FkColumnRow::default()
        },
    ];
    let pks = vec![
        FkPrimaryKeyRow {
            schema: "sales".into(),
            table: "customers".into(),
            column: "id".into(),
            ordinal: 1,
        },
        FkPrimaryKeyRow {
            schema: "crm".into(),
            table: "customers".into(),
            column: "id".into(),
            ordinal: 1,
        },
    ];
    let d = infer_graph(
        &FkSchema::from_rows(&columns, &pks, &[]),
        &FkGenerateOptions::default(),
    );
    let aliases: Vec<&str> = d
        .graph
        .vertex_tables
        .iter()
        .map(|v| v.alias.as_str())
        .collect();
    assert_eq!(aliases, vec!["customers", "crm_customers"]);
    assert_eq!(d.graph.vertex_labels(), vec!["Customer", "Customer2"]);
    assert!(d.graph.validate().is_empty());
}

#[test]
fn naming_helpers() {
    for (plural, singular) in [
        ("orders", "order"),
        ("categories", "category"),
        ("people", "person"),
        ("addresses", "address"),
        ("boxes", "box"),
        ("statuses", "status"),
        ("matches", "match"),
        ("bus", "bus"),
        ("data", "data"),
        ("movies", "movie"),
    ] {
        assert_eq!(singularize(plural), singular, "{plural}");
    }
    assert_eq!(
        label_for_table("order_items", LabelStyle::Singular),
        "OrderItem"
    );
    assert_eq!(
        label_for_table("OrderItems", LabelStyle::Singular),
        "OrderItem"
    );
    assert_eq!(label_for_table("HTTPLogs", LabelStyle::Singular), "HttpLog");
    assert_eq!(
        label_for_table("order_items", LabelStyle::TableName),
        "order_items"
    );
    assert_eq!(column_stem("customer_id").as_deref(), Some("customer"));
    assert_eq!(column_stem("ManagerID").as_deref(), Some("Manager"));
    assert_eq!(column_stem("ship_via").as_deref(), Some("ship_via"));
    assert_eq!(column_stem("paid").as_deref(), Some("paid"));
    assert_eq!(column_stem("id"), None);
}

#[test]
fn table_name_labels_keep_spelling() {
    let d = infer_graph(
        &shop(),
        &FkGenerateOptions {
            label_style: LabelStyle::TableName,
            ..FkGenerateOptions::default()
        },
    );
    assert_eq!(d.graph.vertex("orders").unwrap().labels[0].name, "orders");
    assert_eq!(
        d.graph.edge("order_items").unwrap().labels[0].name,
        "order_items"
    );
    // Foreign-key edges are named after the column, not a table, so they
    // read as with the default style.
    assert_eq!(
        d.graph.edge("employees_manager").unwrap().labels[0].name,
        "Manager"
    );
    assert_eq!(
        d.graph.edge("orders_customer").unwrap().labels[0].name,
        "HasCustomer"
    );
}

#[test]
fn sql_pgq_script_is_create_property_graph() {
    let d = shop_draft();
    let sql = draft_script(
        GraphTarget::Native(GraphDialect::PgPgq),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    assert!(sql.starts_with("-- Draft property graph"));
    assert!(sql.contains("CREATE PROPERTY GRAPH shop"));
    assert!(
        sql.contains("public.orders AS orders_customer KEY (id)"),
        "{sql}"
    );
    assert!(sql.contains(
        "SOURCE KEY (id) REFERENCES orders (id)\n      DESTINATION KEY (customer_id) REFERENCES customers (id)"
    ));
    assert!(
        sql.contains("LABEL \"OrderItem\" PROPERTIES (qty)"),
        "{sql}"
    );
    assert!(sql.contains("LABEL \"HasCustomer\" NO PROPERTIES"));
    assert!(sql.trim_end().ends_with(';'));

    // Oracle folds to upper case, so lower-case names are quoted.
    let oracle = draft_script(
        GraphTarget::Native(GraphDialect::OraclePgq),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    assert!(oracle.contains("CREATE PROPERTY GRAPH \"shop\""));
}

#[test]
fn sqlserver_script_creates_node_and_edge_tables_and_copies_rows() {
    let d = shop_draft();
    let sql = draft_script(
        GraphTarget::Native(GraphDialect::SqlServer),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    assert!(sql.contains("IF SCHEMA_ID(N'graph') IS NULL EXEC(N'CREATE SCHEMA graph');"));
    assert!(sql.contains("CREATE TABLE graph.customers (id integer NOT NULL, name nvarchar(max), PRIMARY KEY (id)) AS NODE;"), "{sql}");
    assert!(
        sql.contains("CREATE TABLE graph.order_items (qty integer) AS EDGE;"),
        "{sql}"
    );
    assert!(sql.contains(
        "ALTER TABLE graph.order_items ADD CONSTRAINT EC_order_items CONNECTION (graph.orders TO graph.products);"
    ));
    assert!(
        sql.contains("CREATE TABLE graph.orders_customer AS EDGE;"),
        "{sql}"
    );
    assert!(
        sql.contains(
            "INSERT INTO graph.customers (id, name) SELECT id, name FROM public.customers;"
        )
    );
    assert!(sql.contains(
        "INSERT INTO graph.order_items ($from_id, $to_id, qty) SELECT s.$node_id, d.$node_id, e.qty FROM public.order_items AS e JOIN graph.orders AS s ON s.id = e.order_id JOIN graph.products AS d ON d.id = e.product_id;"
    ), "{sql}");
    assert!(sql.contains(
        "INSERT INTO graph.employees_manager ($from_id, $to_id) SELECT s.$node_id, d.$node_id FROM public.employees AS e JOIN graph.employees AS s ON s.id = e.id JOIN graph.employees AS d ON d.id = e.manager_id;"
    ), "{sql}");

    let no_copy = draft_script(
        GraphTarget::Native(GraphDialect::SqlServer),
        &d.graph,
        &ScriptOptions {
            sqlserver_schema: String::new(),
            copy_data: false,
        },
    )
    .unwrap();
    assert!(!no_copy.contains("INSERT"));
    assert!(!no_copy.contains("CREATE SCHEMA"));
    assert!(no_copy.contains("CREATE TABLE customers"));
}

#[test]
fn sqlserver_types_get_safe_lengths() {
    assert_eq!(sqlserver_column_type(Some("nvarchar")), "nvarchar(max)");
    assert_eq!(sqlserver_column_type(Some("nvarchar(50)")), "nvarchar(50)");
    assert_eq!(sqlserver_column_type(Some("decimal")), "decimal(38, 6)");
    assert_eq!(sqlserver_column_type(Some("int")), "int");
    assert_eq!(sqlserver_column_type(Some("char")), "varchar(max)");
    assert_eq!(sqlserver_column_type(None), "nvarchar(4000)");
}

/// SQL Server's column listing gives `nvarchar` with no length; a key of
/// that type became `nvarchar(max)`, which SQL Server refuses as a primary
/// key (Msg 1919), so the whole migration script failed.
#[test]
fn sqlserver_string_keys_get_an_indexable_length() {
    let cols = vec![
        col("countries", "code", "nvarchar"),
        col("countries", "name", "nvarchar"),
        col("tags", "slug", "varchar"),
        col("blobs", "hash", "varbinary"),
    ];
    let pks = vec![
        pk("countries", "code", 1),
        pk("tags", "slug", 1),
        pk("blobs", "hash", 1),
    ];
    let d = infer_graph(
        &FkSchema::from_rows(&cols, &pks, &[]),
        &FkGenerateOptions {
            graph_name: "g".into(),
            ..FkGenerateOptions::default()
        },
    );
    let sql = draft_script(
        GraphTarget::Native(GraphDialect::SqlServer),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    assert!(
        sql.contains("(code nvarchar(450) NOT NULL, name nvarchar(max), PRIMARY KEY (code))"),
        "{sql}"
    );
    assert!(sql.contains("(slug varchar(900) NOT NULL"), "{sql}");
    assert!(sql.contains("(hash varbinary(900) NOT NULL"), "{sql}");
    assert!(!sql.contains("(max) NOT NULL"), "{sql}");
    assert_eq!(
        sqlserver_key_column_type(Some("nvarchar(20)")),
        "nvarchar(20)"
    );
    assert_eq!(sqlserver_key_column_type(Some("int")), "int");
}

#[test]
fn age_script_creates_labels_once_and_loads_by_key() {
    let mut d = shop_draft();
    // Two edge tables sharing a label must create it once.
    d.graph.edge_tables[2].labels[0].name = "HasCustomer".into();
    let sql = draft_script(
        GraphTarget::Native(GraphDialect::PgAge),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    assert!(sql.contains("LOAD 'age';"));
    assert!(sql.contains("SELECT * FROM ag_catalog.create_graph('shop');"));
    assert_eq!(
        sql.matches("create_elabel('shop', 'HasCustomer')").count(),
        1,
        "{sql}"
    );
    assert!(sql.contains(
        "INSERT INTO \"shop\".\"Customer\" (properties) SELECT ag_catalog.agtype_build_map('id', t.id, 'name', t.name) FROM public.customers AS t;"
    ), "{sql}");
    assert!(sql.contains(
        "INSERT INTO \"shop\".\"OrderItem\" (start_id, end_id, properties) SELECT s.id, d.id, ag_catalog.agtype_build_map('qty', e.qty) FROM public.order_items AS e JOIN \"shop\".\"Order\" AS s ON s.properties @> ag_catalog.agtype_build_map('id', e.order_id) JOIN \"shop\".\"Product\" AS d ON d.properties @> ag_catalog.agtype_build_map('id', e.product_id);"
    ), "{sql}");
    assert!(sql.contains("ag_catalog.agtype_build_map() FROM public.orders AS e"));
}

#[test]
fn engines_without_graph_ddl_are_unsupported() {
    let d = shop_draft();
    for target in [
        GraphTarget::Native(GraphDialect::FalkorDb),
        GraphTarget::Relational(Dialect::MySql),
        GraphTarget::Relational(Dialect::Sqlite),
    ] {
        assert!(!script_supported(target));
        assert_eq!(
            draft_script(target, &d.graph, &ScriptOptions::default()),
            Err(GraphGenError::Unsupported)
        );
    }
    for d in [
        GraphDialect::PgPgq,
        GraphDialect::PgAge,
        GraphDialect::SqlServer,
        GraphDialect::OraclePgq,
        GraphDialect::DuckPgq,
    ] {
        assert!(script_supported(GraphTarget::Native(d)));
    }
}

#[test]
fn invalid_graphs_are_refused_before_scripting() {
    let mut d = shop_draft();
    d.graph.edge_tables[0].connections[0].destination.vertex = "nope".into();
    for dialect in [
        GraphDialect::SqlServer,
        GraphDialect::PgAge,
        GraphDialect::PgPgq,
    ] {
        assert!(matches!(
            draft_script(
                GraphTarget::Native(dialect),
                &d.graph,
                &ScriptOptions::default()
            ),
            Err(GraphGenError::InvalidModel(_))
        ));
    }
}

#[test]
fn empty_schema_gives_an_empty_valid_draft() {
    let d = infer_graph(&FkSchema::default(), &FkGenerateOptions::default());
    assert!(d.graph.vertex_tables.is_empty());
    assert!(d.warnings.is_empty());
}

// ---- Chinook (PostgreSQL types as format_type spells them) ------------------

/// Chinook 1.4.5 as loaded by scripts/docs-shots/fixtures/graph/
/// load-chinook-db.sh, with the column types PostgreSQL 19 reports.
/// `first_name`, `title` and `name` have different types on different
/// tables; `unit_price` and the address columns agree.
fn chinook() -> FkSchema {
    let vc = |n: u32| format!("character varying({n})");
    let ts = "timestamp without time zone".to_string();
    let int = "integer".to_string();
    let money = "numeric(10,2)".to_string();
    let spec: Vec<(&str, Vec<(&str, String)>)> = vec![
        (
            "album",
            vec![
                ("album_id", int.clone()),
                ("title", vc(160)),
                ("artist_id", int.clone()),
            ],
        ),
        (
            "artist",
            vec![("artist_id", int.clone()), ("name", vc(120))],
        ),
        (
            "customer",
            vec![
                ("customer_id", int.clone()),
                ("first_name", vc(40)),
                ("last_name", vc(20)),
                ("company", vc(80)),
                ("address", vc(70)),
                ("city", vc(40)),
                ("state", vc(40)),
                ("country", vc(40)),
                ("postal_code", vc(10)),
                ("phone", vc(24)),
                ("fax", vc(24)),
                ("email", vc(60)),
                ("support_rep_id", int.clone()),
            ],
        ),
        (
            "employee",
            vec![
                ("employee_id", int.clone()),
                ("last_name", vc(20)),
                ("first_name", vc(20)),
                ("title", vc(30)),
                ("reports_to", int.clone()),
                ("birth_date", ts.clone()),
                ("hire_date", ts.clone()),
                ("address", vc(70)),
                ("city", vc(40)),
                ("state", vc(40)),
                ("country", vc(40)),
                ("postal_code", vc(10)),
                ("phone", vc(24)),
                ("fax", vc(24)),
                ("email", vc(60)),
            ],
        ),
        ("genre", vec![("genre_id", int.clone()), ("name", vc(120))]),
        (
            "invoice",
            vec![
                ("invoice_id", int.clone()),
                ("customer_id", int.clone()),
                ("invoice_date", ts.clone()),
                ("billing_address", vc(70)),
                ("billing_city", vc(40)),
                ("billing_state", vc(40)),
                ("billing_country", vc(40)),
                ("billing_postal_code", vc(10)),
                ("total", money.clone()),
            ],
        ),
        (
            "invoice_line",
            vec![
                ("invoice_line_id", int.clone()),
                ("invoice_id", int.clone()),
                ("track_id", int.clone()),
                ("unit_price", money.clone()),
                ("quantity", int.clone()),
            ],
        ),
        (
            "media_type",
            vec![("media_type_id", int.clone()), ("name", vc(120))],
        ),
        (
            "playlist",
            vec![("playlist_id", int.clone()), ("name", vc(120))],
        ),
        (
            "playlist_track",
            vec![("playlist_id", int.clone()), ("track_id", int.clone())],
        ),
        (
            "track",
            vec![
                ("track_id", int.clone()),
                ("name", vc(200)),
                ("album_id", int.clone()),
                ("media_type_id", int.clone()),
                ("genre_id", int.clone()),
                ("composer", vc(220)),
                ("milliseconds", int.clone()),
                ("bytes", int.clone()),
                ("unit_price", money.clone()),
            ],
        ),
    ];
    let columns: Vec<FkColumnRow> = spec
        .iter()
        .flat_map(|(table, cols)| cols.iter().map(move |(c, ty)| col(table, c, ty)))
        .collect();
    let mut pks: Vec<FkPrimaryKeyRow> = spec
        .iter()
        .filter(|(t, _)| *t != "playlist_track")
        .map(|(t, cols)| pk(t, cols[0].0, 1))
        .collect();
    pks.push(pk("playlist_track", "playlist_id", 1));
    pks.push(pk("playlist_track", "track_id", 2));
    let fks = vec![
        fk(
            "album_artist_id_fkey",
            ("album", "artist_id"),
            ("artist", "artist_id"),
        ),
        fk(
            "customer_support_rep_id_fkey",
            ("customer", "support_rep_id"),
            ("employee", "employee_id"),
        ),
        fk(
            "employee_reports_to_fkey",
            ("employee", "reports_to"),
            ("employee", "employee_id"),
        ),
        fk(
            "invoice_customer_id_fkey",
            ("invoice", "customer_id"),
            ("customer", "customer_id"),
        ),
        fk(
            "invoice_line_invoice_id_fkey",
            ("invoice_line", "invoice_id"),
            ("invoice", "invoice_id"),
        ),
        fk(
            "invoice_line_track_id_fkey",
            ("invoice_line", "track_id"),
            ("track", "track_id"),
        ),
        fk(
            "playlist_track_playlist_id_fkey",
            ("playlist_track", "playlist_id"),
            ("playlist", "playlist_id"),
        ),
        fk(
            "playlist_track_track_id_fkey",
            ("playlist_track", "track_id"),
            ("track", "track_id"),
        ),
        fk(
            "track_album_id_fkey",
            ("track", "album_id"),
            ("album", "album_id"),
        ),
        fk(
            "track_genre_id_fkey",
            ("track", "genre_id"),
            ("genre", "genre_id"),
        ),
        fk(
            "track_media_type_id_fkey",
            ("track", "media_type_id"),
            ("media_type", "media_type_id"),
        ),
    ];
    FkSchema::from_rows(&columns, &pks, &fks)
}

fn chinook_draft(style: LabelStyle) -> FkGraphDraft {
    infer_graph(
        &chinook(),
        &FkGenerateOptions {
            graph_name: "chinook_graph".into(),
            label_style: style,
            ..FkGenerateOptions::default()
        },
    )
}

/// Each property name in `g` with the types it carries across the graph.
fn property_types(g: &PropertyGraph) -> Vec<(String, Vec<String>)> {
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    let labels = g
        .vertex_tables
        .iter()
        .flat_map(|v| &v.labels)
        .chain(g.edge_tables.iter().flat_map(|e| &e.labels));
    for p in labels.flat_map(|l| &l.properties) {
        let Some(ty) = &p.data_type else { continue };
        match out.iter_mut().find(|(n, _)| name_eq(n, &p.name)) {
            Some((_, types)) => {
                if !types.contains(ty) {
                    types.push(ty.clone());
                }
            }
            None => out.push((p.name.clone(), vec![ty.clone()])),
        }
    }
    out
}

#[test]
fn chinook_draft_has_clashing_property_types() {
    // The reproduction: the draft model carries three names with two types.
    let d = chinook_draft(LabelStyle::Singular);
    let clashes: Vec<String> = property_types(&d.graph)
        .into_iter()
        .filter(|(_, t)| t.len() > 1)
        .map(|(n, _)| n)
        .collect();
    assert_eq!(clashes, ["title", "name", "first_name"]);
}

#[test]
fn sql_pgq_scripts_rename_properties_whose_types_differ() {
    let d = chinook_draft(LabelStyle::Singular);
    let renamed = rename_clashing_properties(&d.graph, |s| s.to_string());
    // One type per property name across the whole graph.
    for (name, types) in property_types(&renamed) {
        assert_eq!(types.len(), 1, "{name}: {types:?}");
    }
    let sql = draft_script(
        GraphTarget::Native(GraphDialect::PgPgq),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    // The type most tables share keeps the name (ties: the first table);
    // the others are prefixed with their element's alias.
    assert!(
        sql.contains("LABEL \"Customer\" PROPERTIES (customer_id, first_name, last_name"),
        "{sql}"
    );
    assert!(sql.contains("LABEL \"Employee\" PROPERTIES (employee_id, last_name, first_name AS employee_first_name, title AS employee_title, reports_to"), "{sql}");
    assert!(
        sql.contains("LABEL \"Album\" PROPERTIES (album_id, title, artist_id)"),
        "{sql}"
    );
    assert!(
        sql.contains("LABEL \"Artist\" PROPERTIES (artist_id, name)"),
        "{sql}"
    );
    assert!(
        sql.contains("LABEL \"Track\" PROPERTIES (track_id, name AS track_name, album_id"),
        "{sql}"
    );
    // Same-typed names (address, email, unit_price on an edge and a vertex)
    // are left alone.
    let mut renamed_props: Vec<(&str, &str)> = renamed
        .vertex_tables
        .iter()
        .flat_map(|v| &v.labels)
        .chain(renamed.edge_tables.iter().flat_map(|e| &e.labels))
        .flat_map(|l| &l.properties)
        .filter_map(|p| Some((p.expression.as_deref()?, p.name.as_str())))
        .collect();
    renamed_props.sort();
    assert_eq!(
        renamed_props,
        [
            ("first_name", "employee_first_name"),
            ("name", "track_name"),
            ("title", "employee_title"),
        ]
    );
    assert!(
        sql.contains("LABEL \"InvoiceLine\" PROPERTIES (invoice_line_id, unit_price, quantity)"),
        "{sql}"
    );

    // Oracle gets the same names, quoted for its upper-case folding.
    let oracle = draft_script(
        GraphTarget::Native(GraphDialect::OraclePgq),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    assert!(
        oracle.contains("\"first_name\" AS \"employee_first_name\""),
        "{oracle}"
    );
    let duck = draft_script(
        GraphTarget::Native(GraphDialect::DuckPgq),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    // DuckPGQ takes plain columns only, so its draft cannot rename.
    assert!(!duck.contains(" AS track_name"), "{duck}");
    assert!(!renames_clashing_properties(GraphDialect::DuckPgq));
}

#[test]
fn table_based_targets_keep_column_names() {
    // SQL Server node tables and AGE labels are separate per table, so a
    // shared name with two types is fine there and stays as it is.
    let d = chinook_draft(LabelStyle::Singular);
    for dialect in [GraphDialect::SqlServer, GraphDialect::PgAge] {
        let sql = draft_script(
            GraphTarget::Native(dialect),
            &d.graph,
            &ScriptOptions::default(),
        )
        .unwrap();
        assert!(!sql.contains("employee_first_name"), "{dialect:?}: {sql}");
        assert!(!sql.contains("track_name"), "{dialect:?}: {sql}");
    }
}

#[test]
fn property_renames_avoid_taken_names_and_ignore_unknown_types() {
    // a.x and b.x clash; a_x is already a property, so the rename moves on.
    let columns = vec![
        col("a", "id", "integer"),
        col("a", "x", "integer"),
        col("b", "id", "integer"),
        col("b", "x", "text"),
        col("b", "b_x", "text"),
        col("c", "id", "integer"),
        FkColumnRow {
            data_type: None,
            ..col("c", "x", "")
        },
    ];
    let pks = vec![pk("a", "id", 1), pk("b", "id", 1), pk("c", "id", 1)];
    let d = infer_graph(
        &FkSchema::from_rows(&columns, &pks, &[]),
        &FkGenerateOptions::default(),
    );
    let g = rename_clashing_properties(&d.graph, |s| format!("\"{s}\""));
    let b = &g.vertex("b").unwrap().labels[0].properties;
    assert_eq!(b[1].name, "b_x_2");
    assert_eq!(b[1].expression.as_deref(), Some("\"x\""));
    // a (first seen) keeps x; c's untyped x is not part of the clash.
    assert_eq!(g.vertex("a").unwrap().labels[0].properties[1].name, "x");
    assert_eq!(g.vertex("c").unwrap().labels[0].properties[1].name, "x");
    // Spelling differences in a type are not a clash.
    assert!(same_sql_type("numeric(10, 2)", "NUMERIC(10,2)"));
    assert!(!same_sql_type(
        "character varying(20)",
        "character varying(40)"
    ));
}

#[test]
fn exact_column_types_replace_bare_catalog_types() {
    use sqlly_core::event::{CellValue, ResultColumn};
    // information_schema.data_type drops the length; the exact-type query
    // restores it so the clash can be seen.
    let mut schema = FkSchema::from_rows(
        &[
            col("employee", "first_name", "character varying"),
            col("customer", "first_name", "character varying"),
        ],
        &[],
        &[],
    );
    let queries = exact_column_type_queries(sqlly_lang::sqlmodel::DatabaseType::Postgres);
    assert_eq!(queries.len(), 1);
    assert!(queries[0].text.contains("format_type"));
    assert!(exact_column_type_queries(sqlly_lang::sqlmodel::DatabaseType::SqlServer).is_empty());
    let columns: Vec<ResultColumn> = ["schema_name", "table_name", "column_name", "data_type"]
        .iter()
        .map(|n| ResultColumn {
            name: (*n).into(),
            data_type: "text".into(),
            nullable: false,
        })
        .collect();
    let row = |t: &str, ty: &str| {
        vec![
            CellValue::String("public".into()),
            CellValue::String(t.into()),
            CellValue::String("first_name".into()),
            CellValue::String(ty.into()),
        ]
    };
    let rows = vec![
        row("employee", "character varying(20)"),
        row("customer", "character varying(40)"),
    ];
    schema.apply_exact_types(&[CatalogResult {
        id: &queries[0].id,
        columns: &columns,
        rows: &rows,
    }]);
    assert_eq!(
        schema.table(&t("employee")).unwrap().columns[0]
            .data_type
            .as_deref(),
        Some("character varying(20)")
    );
    assert_eq!(
        schema.table(&t("customer")).unwrap().columns[0]
            .data_type
            .as_deref(),
        Some("character varying(40)")
    );
}

fn edge_label(d: &FkGraphDraft, alias: &str) -> String {
    d.graph.edge(alias).unwrap().labels[0].name.clone()
}

#[test]
fn foreign_key_edge_labels_read_the_same_with_table_name_labels() {
    for style in [LabelStyle::Singular, LabelStyle::TableName] {
        let d = chinook_draft(style);
        assert_eq!(edge_label(&d, "album_artist"), "HasArtist", "{style:?}");
        assert_eq!(
            edge_label(&d, "track_media_type"),
            "HasMediaType",
            "{style:?}"
        );
        assert_eq!(edge_label(&d, "track_album"), "HasAlbum", "{style:?}");
        assert_eq!(edge_label(&d, "track_genre"), "HasGenre", "{style:?}");
        assert_eq!(
            edge_label(&d, "invoice_customer"),
            "HasCustomer",
            "{style:?}"
        );
        assert_eq!(
            edge_label(&d, "customer_support_rep"),
            "SupportRep",
            "{style:?}"
        );
        assert_eq!(
            edge_label(&d, "employee_reports_to"),
            "ReportsTo",
            "{style:?}"
        );
    }
    // Table-name labels still apply to tables: vertices and link tables.
    let d = chinook_draft(LabelStyle::TableName);
    assert_eq!(
        d.graph.vertex("media_type").unwrap().labels[0].name,
        "media_type"
    );
    assert_eq!(edge_label(&d, "playlist_track"), "playlist_track");
    // Mixed case is quoted so PostgreSQL keeps it.
    let sql = draft_script(
        GraphTarget::Native(GraphDialect::PgPgq),
        &d.graph,
        &ScriptOptions::default(),
    )
    .unwrap();
    assert!(sql.contains("LABEL media_type PROPERTIES"), "{sql}");
    assert!(
        sql.contains("LABEL \"HasMediaType\" NO PROPERTIES"),
        "{sql}"
    );
    assert!(sql.contains("LABEL \"HasArtist\" NO PROPERTIES"), "{sql}");
    assert!(!sql.to_lowercase().contains("hasmedia_type"), "{sql}");
}

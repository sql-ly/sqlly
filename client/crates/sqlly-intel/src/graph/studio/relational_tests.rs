use super::*;

/// A small catalog builder: `table("dbo", "Order", &[("OrderId", "int", false), ...])`.
pub(crate) struct Catalog(pub RelationalInput);

impl Catalog {
    pub fn new(dialect: Dialect) -> Self {
        Self(RelationalInput::new(dialect))
    }

    pub fn table(mut self, schema: &str, name: &str, cols: &[(&str, &str, bool)]) -> Self {
        self.0.tables.push(TableInput {
            schema: schema.into(),
            name: name.into(),
            is_view: false,
            estimated_rows: None,
        });
        for (c, ty, nullable) in cols {
            self.0.columns.push(ColumnInput {
                schema: schema.into(),
                table: name.into(),
                column: (*c).into(),
                type_name: Some((*ty).into()),
                nullable: Some(*nullable),
                is_identity: false,
            });
        }
        self
    }

    pub fn view(mut self, schema: &str, name: &str, cols: &[(&str, &str, bool)]) -> Self {
        self = self.table(schema, name, cols);
        self.0.tables.last_mut().unwrap().is_view = true;
        self
    }

    pub fn pk(mut self, schema: &str, table: &str, cols: &[&str]) -> Self {
        for (i, c) in cols.iter().enumerate() {
            self.0.primary_keys.push(PrimaryKeyInput {
                schema: schema.into(),
                table: table.into(),
                column: (*c).into(),
                key_ordinal: i as i64 + 1,
            });
        }
        self
    }

    /// `fk("dbo", "Order", "FK_x", &["CustomerId"], "dbo", "Customer", &["CustomerId"])`.
    #[allow(clippy::too_many_arguments)]
    pub fn fk(
        mut self,
        schema: &str,
        table: &str,
        name: &str,
        from: &[&str],
        to_schema: &str,
        to_table: &str,
        to: &[&str],
    ) -> Self {
        for (f, t) in from.iter().zip(to) {
            self.0.foreign_keys.push(ForeignKeyInput {
                constraint_name: name.into(),
                from_schema: schema.into(),
                from_table: table.into(),
                from_column: (*f).into(),
                to_schema: to_schema.into(),
                to_table: to_table.into(),
                to_column: (*t).into(),
                ordinal: None,
            });
        }
        self
    }

    pub fn index(
        mut self,
        schema: &str,
        table: &str,
        name: &str,
        cols: &[&str],
        unique: bool,
    ) -> Self {
        self.0.indexes.push(IndexInput {
            schema: schema.into(),
            table: table.into(),
            name: name.into(),
            columns: cols.iter().map(|c| (*c).into()).collect(),
            unique,
        });
        self
    }

    pub fn build(&self) -> StudioSchema {
        build_schema(&self.0)
    }
}

/// The sales sample the other studio tests share: customers, addresses,
/// orders with two FKs to Address, order lines as a junction with payload,
/// products, and a self-referencing employee hierarchy.
pub(crate) fn sales() -> Catalog {
    Catalog::new(Dialect::SqlServer)
        .table(
            "dbo",
            "Customer",
            &[
                ("CustomerId", "int", false),
                ("CustomerName", "nvarchar(100)", false),
                ("Notes", "nvarchar(max)", true),
                ("Region", "nvarchar(20)", true),
            ],
        )
        .pk("dbo", "Customer", &["CustomerId"])
        .index(
            "dbo",
            "Customer",
            "IX_Customer_Name",
            &["CustomerName"],
            false,
        )
        .table(
            "dbo",
            "Address",
            &[("AddressId", "int", false), ("City", "nvarchar(50)", false)],
        )
        .pk("dbo", "Address", &["AddressId"])
        .table(
            "dbo",
            "Order",
            &[
                ("OrderId", "int", false),
                ("CustomerId", "int", false),
                ("BillToId", "int", false),
                ("ShipToId", "int", true),
                ("Total", "decimal(10,2)", false),
                ("Status", "varchar(10)", false),
                ("PlacedAt", "datetime2", false),
                ("RowVer", "rowversion", false),
            ],
        )
        .pk("dbo", "Order", &["OrderId"])
        .fk(
            "dbo",
            "Order",
            "FK_Order_Customer",
            &["CustomerId"],
            "dbo",
            "Customer",
            &["CustomerId"],
        )
        .fk(
            "dbo",
            "Order",
            "FK_Order_BillTo",
            &["BillToId"],
            "dbo",
            "Address",
            &["AddressId"],
        )
        .fk(
            "dbo",
            "Order",
            "FK_Order_ShipTo",
            &["ShipToId"],
            "dbo",
            "Address",
            &["AddressId"],
        )
        .table(
            "dbo",
            "Product",
            &[("ProductId", "int", false), ("Name", "nvarchar(80)", false)],
        )
        .pk("dbo", "Product", &["ProductId"])
        .table(
            "dbo",
            "OrderLine",
            &[
                ("OrderId", "int", false),
                ("ProductId", "int", false),
                ("Quantity", "int", false),
            ],
        )
        .pk("dbo", "OrderLine", &["OrderId", "ProductId"])
        .fk(
            "dbo",
            "OrderLine",
            "FK_Line_Order",
            &["OrderId"],
            "dbo",
            "Order",
            &["OrderId"],
        )
        .fk(
            "dbo",
            "OrderLine",
            "FK_Line_Product",
            &["ProductId"],
            "dbo",
            "Product",
            &["ProductId"],
        )
        .table(
            "dbo",
            "Employee",
            &[
                ("EmployeeId", "int", false),
                ("FullName", "nvarchar(100)", false),
                ("Department", "nvarchar(50)", true),
                ("ManagerId", "int", true),
            ],
        )
        .pk("dbo", "Employee", &["EmployeeId"])
        .fk(
            "dbo",
            "Employee",
            "FK_Employee_Manager",
            &["ManagerId"],
            "dbo",
            "Employee",
            &["EmployeeId"],
        )
}

fn fk_kind(s: &StudioSchema, id: &str) -> EdgeTypeKind {
    s.edge_type(&TypeId::new(id)).expect(id).kind.clone()
}

#[test]
fn tables_become_node_types_keyed_by_primary_key() {
    let s = sales().build();
    let order = s.node_type(&TypeId::new("dbo.Order")).unwrap();
    assert_eq!(order.name, "Order");
    assert_eq!(order.key, vec!["OrderId"]);
    assert!(order.editable);
    assert_eq!(
        order.source,
        NodeSource::Table {
            table: TableRef::new(Some("dbo"), "Order")
        }
    );
    assert!(s.warnings.is_empty(), "{:?}", s.warnings);
}

#[test]
fn composite_fk_keeps_every_column_in_order_g12() {
    let s = Catalog::new(Dialect::Postgres)
        .table(
            "public",
            "region",
            &[("country", "text", false), ("code", "text", false)],
        )
        .pk("public", "region", &["country", "code"])
        .table(
            "public",
            "store",
            &[
                ("id", "integer", false),
                ("country", "text", false),
                ("region_code", "text", true),
            ],
        )
        .pk("public", "store", &["id"])
        .fk(
            "public",
            "store",
            "store_region_fk",
            &["country", "region_code"],
            "public",
            "region",
            &["country", "code"],
        )
        .build();
    match fk_kind(&s, "fk:public.store.store_region_fk") {
        EdgeTypeKind::ForeignKey {
            from_columns,
            to_columns,
            nullable,
            trusted,
            ..
        } => {
            assert_eq!(from_columns, vec!["country", "region_code"]);
            assert_eq!(to_columns, vec!["country", "code"]);
            assert!(nullable, "a nullable component must be flagged");
            assert!(trusted);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn fk_ordinal_overrides_arrival_order() {
    let mut c = Catalog::new(Dialect::Postgres)
        .table("", "a", &[("x", "int", false), ("y", "int", false)])
        .pk("", "a", &["x", "y"])
        .table(
            "",
            "b",
            &[
                ("id", "int", false),
                ("ax", "int", false),
                ("ay", "int", false),
            ],
        )
        .pk("", "b", &["id"])
        .fk("", "b", "b_a", &["ay", "ax"], "", "a", &["y", "x"]);
    c.0.foreign_keys[0].ordinal = Some(2);
    c.0.foreign_keys[1].ordinal = Some(1);
    let s = c.build();
    match fk_kind(&s, "fk:b.b_a") {
        EdgeTypeKind::ForeignKey {
            from_columns,
            to_columns,
            nullable,
            ..
        } => {
            assert_eq!(from_columns, vec!["ax", "ay"]);
            assert_eq!(to_columns, vec!["x", "y"]);
            assert!(!nullable);
        }
        other => panic!("{other:?}"),
    }
    // No schema → bare table ids.
    assert!(s.node_type(&TypeId::new("a")).is_some());
}

#[test]
fn two_fks_to_the_same_table_are_two_edge_types_g13() {
    let s = sales().build();
    let bill = s
        .edge_type(&TypeId::new("fk:dbo.Order.FK_Order_BillTo"))
        .unwrap();
    let ship = s
        .edge_type(&TypeId::new("fk:dbo.Order.FK_Order_ShipTo"))
        .unwrap();
    assert_ne!(bill.id, ship.id);
    assert_eq!(bill.endpoints, ship.endpoints);
    assert_eq!(bill.name, "Order → Address (FK_Order_BillTo)");
    assert_eq!(ship.name, "Order → Address (FK_Order_ShipTo)");
    match (&bill.kind, &ship.kind) {
        (
            EdgeTypeKind::ForeignKey { nullable: a, .. },
            EdgeTypeKind::ForeignKey { nullable: b, .. },
        ) => {
            assert!(!a);
            assert!(*b);
        }
        other => panic!("{other:?}"),
    }
    let from_order: Vec<_> = s
        .edge_types_touching(&TypeId::new("dbo.Address"))
        .into_iter()
        .map(|e| e.id.as_str().to_string())
        .collect();
    assert_eq!(
        from_order,
        vec![
            "fk:dbo.Order.FK_Order_BillTo",
            "fk:dbo.Order.FK_Order_ShipTo"
        ]
    );
}

#[test]
fn no_key_means_read_only_with_warning() {
    let s = Catalog::new(Dialect::SqlServer)
        .table(
            "dbo",
            "Log",
            &[("At", "datetime", false), ("Msg", "nvarchar(200)", true)],
        )
        .view("dbo", "vCustomer", &[("Id", "int", false)])
        .build();
    let log = s.node_type(&TypeId::new("dbo.Log")).unwrap();
    assert!(log.key.is_empty());
    assert!(!log.editable);
    assert!(s.warnings.contains(&SchemaWarning::NoStableKey {
        type_id: TypeId::new("dbo.Log")
    }));
    assert!(s.warnings.contains(&SchemaWarning::NoStableKey {
        type_id: TypeId::new("dbo.vCustomer")
    }));
}

#[test]
fn unique_not_null_index_is_the_fallback_key() {
    let s = Catalog::new(Dialect::MySql)
        .table(
            "shop",
            "sku",
            &[("code", "varchar(20)", false), ("alt", "varchar(20)", true)],
        )
        .index("shop", "sku", "ux_alt", &["alt"], true)
        .index("shop", "sku", "ux_code", &["code"], true)
        .view("shop", "v", &[("id", "int", false)])
        .index("shop", "v", "ux", &["id"], true)
        .build();
    let sku = s.node_type(&TypeId::new("shop.sku")).unwrap();
    assert_eq!(sku.key, vec!["code"], "nullable unique index is not a key");
    assert!(sku.editable);
    assert!(sku.property("code").unwrap().indexed);
    let v = s.node_type(&TypeId::new("shop.v")).unwrap();
    assert_eq!(v.key, vec!["id"]);
    assert!(!v.editable, "views are never editable");
}

#[test]
fn untrusted_fk_is_flagged() {
    let mut c = sales();
    c.0.untrusted_foreign_keys.push(ConstraintRef {
        schema: "dbo".into(),
        table: "Order".into(),
        constraint: "fk_order_customer".into(),
    });
    let s = c.build();
    let id = TypeId::new("fk:dbo.Order.FK_Order_Customer");
    assert!(matches!(
        fk_kind(&s, id.as_str()),
        EdgeTypeKind::ForeignKey { trusted: false, .. }
    ));
    assert!(
        s.warnings
            .contains(&SchemaWarning::UntrustedForeignKey { type_id: id })
    );
    assert!(matches!(
        fk_kind(&s, "fk:dbo.Order.FK_Order_BillTo"),
        EdgeTypeKind::ForeignKey { trusted: true, .. }
    ));
}

#[test]
fn junction_with_payload_is_offered_as_edge_and_kept_as_node_g15() {
    let s = sales().build();
    assert!(s.node_type(&TypeId::new("dbo.OrderLine")).is_some());
    let jx = s.edge_type(&TypeId::new("jx:dbo.OrderLine")).unwrap();
    assert_eq!(jx.name, "Order → Product (OrderLine)");
    assert_eq!(
        jx.endpoints,
        vec![(TypeId::new("dbo.Order"), TypeId::new("dbo.Product"))]
    );
    assert_eq!(jx.properties.len(), 1);
    assert_eq!(jx.properties[0].name, "Quantity");
    match &jx.kind {
        EdgeTypeKind::Junction {
            source_columns,
            target_columns,
            row_key,
            ..
        } => {
            assert_eq!(source_columns, &vec![("OrderId".into(), "OrderId".into())]);
            assert_eq!(
                target_columns,
                &vec![("ProductId".into(), "ProductId".into())]
            );
            assert_eq!(
                row_key,
                &vec!["OrderId".to_string(), "ProductId".to_string()]
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn junction_legs_are_skipped_from_the_ends_only() {
    let s = sales().build();
    let leg = s
        .edge_type(&TypeId::new("fk:dbo.OrderLine.FK_Line_Order"))
        .unwrap();
    assert!(s.is_junction_leg(leg, &TypeId::new("dbo.Order")));
    assert!(!s.is_junction_leg(leg, &TypeId::new("dbo.OrderLine")));
    let bill_to = s
        .edge_type(&TypeId::new("fk:dbo.Order.FK_Order_BillTo"))
        .unwrap();
    assert!(!s.is_junction_leg(bill_to, &TypeId::new("dbo.Address")));
}

#[test]
fn key_wider_than_two_fks_is_not_a_junction() {
    let s = Catalog::new(Dialect::Postgres)
        .table("", "a", &[("id", "int", false)])
        .pk("", "a", &["id"])
        .table("", "b", &[("id", "int", false)])
        .pk("", "b", &["id"])
        .table(
            "",
            "ab",
            &[
                ("a_id", "int", false),
                ("b_id", "int", false),
                ("seq", "int", false),
            ],
        )
        .pk("", "ab", &["a_id", "b_id", "seq"])
        .fk("", "ab", "ab_a", &["a_id"], "", "a", &["id"])
        .fk("", "ab", "ab_b", &["b_id"], "", "b", &["id"])
        .build();
    assert!(s.edge_type(&TypeId::new("jx:ab")).is_none());
}

#[test]
fn self_referencing_junction_and_fk() {
    let s = Catalog::new(Dialect::Sqlite)
        .table(
            "",
            "person",
            &[("id", "INTEGER", false), ("name", "TEXT", false)],
        )
        .pk("", "person", &["id"])
        .table(
            "",
            "friend",
            &[
                ("a", "INTEGER", false),
                ("b", "INTEGER", false),
                ("since", "TEXT", true),
            ],
        )
        .pk("", "friend", &["a", "b"])
        .fk("", "friend", "fa", &["a"], "", "person", &["id"])
        .fk("", "friend", "fb", &["b"], "", "person", &["id"])
        .build();
    let jx = s.edge_type(&TypeId::new("jx:friend")).unwrap();
    assert_eq!(
        jx.endpoints,
        vec![(TypeId::new("person"), TypeId::new("person"))]
    );
    // SQLite TEXT is light, so it is the caption.
    let person = s.node_type(&TypeId::new("person")).unwrap();
    assert_eq!(person.caption.as_deref(), Some("name"));
    assert!(!person.property("name").unwrap().wide);
}

#[test]
fn org_chart_self_reference() {
    let s = sales().build();
    let fk = s
        .edge_type(&TypeId::new("fk:dbo.Employee.FK_Employee_Manager"))
        .unwrap();
    assert_eq!(
        fk.endpoints,
        vec![(TypeId::new("dbo.Employee"), TypeId::new("dbo.Employee"))]
    );
    assert_eq!(fk.name, "Employee → Employee (FK_Employee_Manager)");
}

#[test]
fn captions_prefer_name_columns_then_key() {
    let s = sales().build();
    let cap = |id: &str| s.node_type(&TypeId::new(id)).unwrap().caption.clone();
    assert_eq!(cap("dbo.Customer").as_deref(), Some("CustomerName"));
    assert_eq!(cap("dbo.Product").as_deref(), Some("Name"));
    assert_eq!(cap("dbo.Employee").as_deref(), Some("FullName"));
    assert_eq!(cap("dbo.OrderLine"), None);
    let props = vec![PropertyInfo {
        name: "name".into(),
        data_type: Some("int".into()),
        ..Default::default()
    }];
    assert_eq!(
        caption_column("t", &props),
        None,
        "a numeric `name` is no caption"
    );
}

#[test]
fn wide_types_across_dialects() {
    use Dialect::*;
    for (d, ty) in [
        (SqlServer, "nvarchar(max)"),
        (SqlServer, "varbinary(MAX)"),
        (SqlServer, "text"),
        (SqlServer, "ntext"),
        (SqlServer, "xml"),
        (SqlServer, "image"),
        (MySql, "longtext"),
        (MySql, "json"),
        (MySql, "blob"),
        (Postgres, "jsonb"),
        (Postgres, "bytea"),
        (Postgres, "integer[]"),
        (Oracle, "CLOB"),
        (Oracle, "LONG RAW"),
        (Sqlite, "BLOB"),
    ] {
        assert!(is_wide_type(d, ty), "{d:?} {ty}");
    }
    for (d, ty) in [
        (Postgres, "text"),
        (Sqlite, "TEXT"),
        (SqlServer, "nvarchar(100)"),
        (Oracle, "VARCHAR2(50)"),
        (MySql, "varchar(255)"),
    ] {
        assert!(!is_wide_type(d, ty), "{d:?} {ty}");
    }
    let s = sales().build();
    let c = s.node_type(&TypeId::new("dbo.Customer")).unwrap();
    assert!(c.property("Notes").unwrap().wide);
    assert!(c.property("CustomerName").unwrap().indexed);
    assert!(c.property("CustomerId").unwrap().indexed);
    assert!(!c.property("Region").unwrap().indexed);
}

#[test]
fn input_order_does_not_change_the_schema() {
    let a = sales();
    let mut b = sales();
    b.0.tables.reverse();
    b.0.primary_keys.reverse();
    // Every FK here has one column, so reversing reorders whole FKs only.
    b.0.foreign_keys.reverse();
    assert_eq!(a.build(), b.build());
}

#[test]
fn fk_to_hidden_table_marks_schema_partial() {
    let s = Catalog::new(Dialect::Postgres)
        .table("app", "t", &[("id", "int", false), ("u", "int", true)])
        .pk("app", "t", &["id"])
        .fk("app", "t", "t_u", &["u"], "secret", "users", &["id"])
        .build();
    assert!(s.partial);
    assert!(s.edge_types.is_empty());
    assert!(matches!(
        s.warnings[0],
        SchemaWarning::PartialMetadata { .. }
    ));
}

#[test]
fn value_kinds_and_typed_keys() {
    assert_eq!(value_kind("nvarchar(50)"), ValueKind::Text);
    assert_eq!(value_kind("Nullable(Int64)"), ValueKind::Int);
    assert_eq!(value_kind("NUMBER(10,2)"), ValueKind::Decimal);
    assert_eq!(value_kind("timestamp with time zone"), ValueKind::Temporal);
    assert_eq!(value_kind("uniqueidentifier"), ValueKind::Uuid);
    assert_eq!(value_kind("bit"), ValueKind::Bool);
    assert_eq!(key_value_for(ValueKind::Int, "42"), Some(KeyValue::Int(42)));
    assert_eq!(key_value_for(ValueKind::Int, "4x"), None);
    assert_eq!(
        key_value_for(ValueKind::Uuid, "{3F2504E0-4F89-11D3-9A0C-0305E82C3301}"),
        Some(KeyValue::Uuid(
            "3f2504e0-4f89-11d3-9a0c-0305e82c3301".into()
        ))
    );
    assert_eq!(
        key_value_for(ValueKind::Decimal, "1e5"),
        None,
        "exponents are not decimal literals"
    );
    assert!(looks_temporal("2024-11-01"));
    assert!(looks_temporal("2024-11-01T10:30:00Z"));
    assert!(!looks_temporal("2024-11"));
}

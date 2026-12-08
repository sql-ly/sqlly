//! Shared test fixtures for the scene tools (perspectives, export,
//! persistence): a small sales schema and a scene over it with awkward
//! values (quotes, commas, newlines, markup, formula prefixes, sensitive
//! columns).

use crate::graph::studio::identity::{EdgeIdentity, KeyValue, NodeIdentity, SourceScope};
use crate::graph::studio::scene::{DeltaEdge, DeltaNode, ExpansionKind, GraphDelta, Scene};
use crate::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, StudioSchema, TypeId,
};
use serde_json::{Map, Value, json};
use sqlly_lang::graph::TableRef;

pub fn scope() -> SourceScope {
    SourceScope::new("profile-7", "Sales")
}

fn prop(name: &str, data_type: &str, wide: bool) -> PropertyInfo {
    PropertyInfo {
        name: name.into(),
        data_type: Some(data_type.into()),
        nullable: true,
        wide,
        indexed: false,
    }
}

fn table(id: &str, name: &str, key: &[&str], props: Vec<PropertyInfo>) -> NodeTypeDef {
    NodeTypeDef {
        id: TypeId::new(id),
        name: name.into(),
        source: NodeSource::Table {
            table: TableRef::new(Some("dbo"), name),
        },
        key: key.iter().map(|k| k.to_string()).collect(),
        caption: props
            .iter()
            .any(|p| p.name == "Name")
            .then(|| "Name".to_string()),
        properties: props,
        estimated_rows: None,
        editable: true,
    }
}

fn fk(id: &str, from: &str, to: &str, from_cols: &[&str], to_cols: &[&str]) -> EdgeTypeDef {
    EdgeTypeDef {
        id: TypeId::new(id),
        name: id.into(),
        kind: EdgeTypeKind::ForeignKey {
            constraint: id.into(),
            from_columns: from_cols.iter().map(|c| c.to_string()).collect(),
            to_columns: to_cols.iter().map(|c| c.to_string()).collect(),
            nullable: false,
            trusted: true,
        },
        endpoints: vec![(TypeId::new(from), TypeId::new(to))],
        observed_endpoints: Vec::new(),
        properties: Vec::new(),
        key: Vec::new(),
    }
}

/// Customer, Order, Product, and the OrderLine junction (key = both FKs).
pub fn sales_schema() -> StudioSchema {
    StudioSchema {
        node_types: vec![
            table(
                "dbo.Customer",
                "Customer",
                &["CustomerId"],
                vec![
                    prop("CustomerId", "int", false),
                    prop("Name", "nvarchar(100)", false),
                    prop("Email", "nvarchar(200)", false),
                    prop("PasswordHash", "varbinary(64)", false),
                    prop("Notes", "nvarchar(max)", true),
                ],
            ),
            table(
                "dbo.Order",
                "Order",
                &["OrderId"],
                vec![
                    prop("OrderId", "int", false),
                    prop("CustomerId", "int", false),
                    prop("Total", "decimal(10,2)", false),
                    prop("Status", "varchar(20)", false),
                ],
            ),
            table(
                "dbo.Product",
                "Product",
                &["ProductId"],
                vec![
                    prop("ProductId", "int", false),
                    prop("Name", "nvarchar(100)", false),
                ],
            ),
            table(
                "dbo.OrderLine",
                "OrderLine",
                &["OrderId", "ProductId"],
                vec![
                    prop("OrderId", "int", false),
                    prop("ProductId", "int", false),
                    prop("Qty", "int", false),
                ],
            ),
        ],
        edge_types: vec![
            fk(
                "fk:dbo.Order.FK_Order_Customer",
                "dbo.Order",
                "dbo.Customer",
                &["CustomerId"],
                &["CustomerId"],
            ),
            fk(
                "fk:dbo.OrderLine.FK_Line_Order",
                "dbo.OrderLine",
                "dbo.Order",
                &["OrderId"],
                &["OrderId"],
            ),
            fk(
                "fk:dbo.OrderLine.FK_Line_Product",
                "dbo.OrderLine",
                "dbo.Product",
                &["ProductId"],
                &["ProductId"],
            ),
        ],
        ..StudioSchema::default()
    }
}

/// The sales schema plus a native SQL Server node/edge pair.
pub fn hybrid_schema() -> StudioSchema {
    let mut s = sales_schema();
    s.node_types.push(NodeTypeDef {
        id: TypeId::new("dbo.Person"),
        name: "Person".into(),
        source: NodeSource::SqlServerNode {
            table: TableRef::new(Some("dbo"), "Person"),
        },
        key: vec!["PersonId".into()],
        caption: Some("Name".into()),
        properties: vec![prop("PersonId", "int", false)],
        estimated_rows: None,
        editable: false,
    });
    s.edge_types.push(EdgeTypeDef {
        id: TypeId::new("dbo.FriendOf"),
        name: "FriendOf".into(),
        kind: EdgeTypeKind::SqlServerEdge {
            table: TableRef::new(Some("dbo"), "FriendOf"),
        },
        endpoints: vec![(TypeId::new("dbo.Person"), TypeId::new("dbo.Person"))],
        observed_endpoints: Vec::new(),
        properties: Vec::new(),
        key: Vec::new(),
    });
    s
}

pub fn customer(k: i64) -> NodeIdentity {
    NodeIdentity::new(scope(), "dbo.Customer", vec![KeyValue::Int(k)])
}

pub fn order(k: i64) -> NodeIdentity {
    NodeIdentity::new(scope(), "dbo.Order", vec![KeyValue::Int(k)])
}

fn props(v: Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

pub fn placed(o: i64, c: i64) -> EdgeIdentity {
    EdgeIdentity::Virtual {
        type_id: "fk:dbo.Order.FK_Order_Customer".into(),
        source: order(o),
        target: customer(c),
        row: Vec::new(),
    }
}

/// Two customers, three orders (two for customer 1, one parallel-free),
/// positions set, customer 2 hidden, order 10 selected.
pub fn sales_scene() -> Scene {
    let mut s = Scene::new(scope());
    let t = s.begin(ExpansionKind::Search, "Customer search", vec![]);
    let mut d = GraphDelta::default();
    d.nodes.push(DeltaNode {
        id: customer(1),
        type_id: TypeId::new("dbo.Customer"),
        caption: "Ada \"The\" Lovelace, Ltd.".into(),
        properties: props(json!({
            "CustomerId": 1,
            "Name": "Ada \"The\" Lovelace, Ltd.",
            "Email": "ada@example.com",
            "PasswordHash": "0xDEADBEEF",
            "Notes": "line one\nline two <b>bold</b> & more"
        })),
    });
    d.nodes.push(DeltaNode {
        id: customer(2),
        type_id: TypeId::new("dbo.Customer"),
        caption: "=HYPERLINK(\"http://x\")".into(),
        properties: props(json!({
            "CustomerId": 2,
            "Name": "=HYPERLINK(\"http://x\")",
            "Email": "@evil",
            "PasswordHash": "0xFEED",
            "Notes": null
        })),
    });
    s.apply(&t, d, true).unwrap();

    let t = s.begin(
        ExpansionKind::Expand,
        "Expand Customer #1",
        vec![customer(1)],
    );
    let mut d = GraphDelta::default();
    for (o, c, total, status) in [
        (10, 1, json!(125.5), "shipped"),
        (11, 1, json!(-3), "+refund"),
        (12, 2, json!(9), "open"),
    ] {
        d.nodes.push(DeltaNode {
            id: order(o),
            type_id: TypeId::new("dbo.Order"),
            caption: format!("Order {o}"),
            properties: props(json!({
                "OrderId": o,
                "CustomerId": c,
                "Total": total,
                "Status": status
            })),
        });
        d.edges.push(DeltaEdge {
            id: placed(o, c),
            type_id: TypeId::new("fk:dbo.Order.FK_Order_Customer"),
            properties: Map::new(),
        });
    }
    d.truncated = true;
    s.apply(&t, d, false).unwrap();

    let positions = [
        (customer(1), (0.0, 0.0)),
        (customer(2), (200.0, 0.0)),
        (order(10), (-80.0, 90.0)),
        (order(11), (80.0, 90.0)),
        (order(12), (200.0, 120.0)),
    ];
    let positions: Vec<(String, (f32, f32))> = positions
        .into_iter()
        .map(|(id, p)| (id.canonical(), p))
        .collect();
    s.set_positions(&positions, false);
    s.set_pinned(&[customer(1).canonical()], true);
    s.set_hidden(&[customer(2).canonical()], true);
    s.selection.insert(customer(1).canonical());
    s.selection.insert(order(10).canonical());
    s
}

use super::fixtures::{customer, hybrid_schema, order, sales_scene, sales_schema};
use super::*;
use serde_json::json;

#[test]
fn palette_index_is_stable_and_in_range() {
    let t = TypeId::new("dbo.Customer");
    assert_eq!(
        palette_index(&t),
        palette_index(&TypeId::new("dbo.Customer"))
    );
    assert!(palette_index(&t) < PALETTE_SIZE);
    // Pinned value: changing the hash would recolor every saved scene.
    assert_eq!(
        palette_index(&TypeId::new("")),
        0xcbf2_9ce4_8422_2325u64 as usize % PALETTE_SIZE
    );
}

#[test]
fn assign_palette_avoids_collisions_and_keeps_existing_slots() {
    let types: Vec<TypeId> = (0..PALETTE_SIZE)
        .map(|i| TypeId::new(format!("t{i}")))
        .collect();
    let mut p = Perspective::default();
    p.assign_palette(&types);
    let slots: BTreeSet<usize> = types.iter().map(|t| p.palette_slot(t)).collect();
    assert_eq!(slots.len(), PALETTE_SIZE, "all distinct");
    let before = p.palette.clone();
    p.assign_palette([&TypeId::new("late")]);
    for (t, s) in before {
        assert_eq!(p.palette[&t], s);
    }
}

#[test]
fn property_rules_color_and_size_matching_nodes() {
    let scene = sales_scene();
    let mut p = Perspective::default();
    p.node_styles.insert(
        TypeId::new("dbo.Order"),
        NodeStyle {
            color: Some("javascript:alert(1)".into()),
            ..NodeStyle::default()
        },
    );
    p.property_rules = vec![
        PropertyRule {
            type_id: TypeId::new("dbo.Order"),
            property: "Total".into(),
            when: RuleMatch::Range {
                min: Some(100.0),
                max: None,
            },
            color: Some("#CC0000".into()),
            size: Some(2.0),
            label: Some(">= 100".into()),
        },
        PropertyRule {
            type_id: TypeId::new("dbo.Order"),
            property: "Status".into(),
            when: RuleMatch::Equals(json!("open")),
            color: Some("#00aa00".into()),
            size: None,
            label: None,
        },
    ];
    let big = p.resolve_node(scene.node(&order(10).canonical()).unwrap());
    assert_eq!(big.color, StyleColor::Hex("#cc0000".into()));
    assert_eq!(big.size, 2.0);
    assert_eq!(big.color_rule, Some(0));
    let open = p.resolve_node(scene.node(&order(12).canonical()).unwrap());
    assert_eq!(open.color, StyleColor::Hex("#00aa00".into()));
    assert_eq!(open.size, 1.0);
    // An invalid explicit color falls back to the palette slot.
    let plain = p.resolve_node(scene.node(&order(11).canonical()).unwrap());
    assert_eq!(
        plain.color,
        StyleColor::Palette(palette_index(&TypeId::new("dbo.Order")))
    );
    assert!(RuleMatch::Missing.matches(None));
    assert!(RuleMatch::Missing.matches(Some(&json!(null))));
    assert!(
        !RuleMatch::Range {
            min: None,
            max: Some(1.0)
        }
        .matches(Some(&json!("x")))
    );
    let c = scene.node(&customer(1).canonical()).unwrap();
    assert_eq!(p.resolve_node(c).color_rule, None);
}

#[test]
fn traversal_rules_limit_expandable_edges() {
    let schema = sales_schema();
    let order_t = TypeId::new("dbo.Order");
    let mut p = Perspective::default();
    assert_eq!(p.expandable_edge_types(&schema, &order_t).len(), 2);
    p.traversal.insert(
        order_t.clone(),
        TraversalRule {
            allowed_edge_types: vec![TypeId::new("fk:dbo.Order.FK_Order_Customer")],
            default_direction: Direction::Outgoing,
            per_node_limit: Some(10),
        },
    );
    assert_eq!(
        p.expandable_edge_types(&schema, &order_t),
        vec![TypeId::new("fk:dbo.Order.FK_Order_Customer")]
    );
    assert_eq!(p.traversal_rule(&order_t).per_node_limit, Some(10));
    assert_eq!(
        p.traversal_rule(&TypeId::new("dbo.Customer"))
            .default_direction,
        Direction::Both
    );
}

#[test]
fn older_perspective_json_still_loads() {
    // A perspective saved before the additive fields existed.
    let old = r#"{"name":"Old","node_types":[],"edge_types":[],"node_styles":{},
        "edge_styles":{},"hidden_properties":{"dbo.Customer":["Email"]}}"#;
    let p: Perspective = serde_json::from_str(old).unwrap();
    assert!(!p.shows_property(&TypeId::new("dbo.Customer"), "Email"));
    assert!(p.saved_searches.is_empty());
    let mut p2 = p.clone();
    p2.default_filters.insert(
        TypeId::new("dbo.Order"),
        Predicate::eq("", "Status", json!("open")),
    );
    p2.saved_searches.push(SavedSearch {
        name: "Open orders".into(),
        text: "Order Status:open".into(),
        spec: None,
    });
    let back: Perspective = serde_json::from_str(&serde_json::to_string(&p2).unwrap()).unwrap();
    assert_eq!(back, p2);
    assert!(back.default_filter(&TypeId::new("dbo.Order")).is_some());
}

#[test]
fn templates_hide_junctions_and_split_hybrid_schemas() {
    let schema = sales_schema();
    assert_eq!(
        junction_node_types(&schema),
        vec![TypeId::new("dbo.OrderLine")]
    );
    let ts = templates(&schema);
    let names: Vec<&str> = ts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, vec!["All types", "Hide junction tables"]);
    assert!(ts[0].node_types.is_empty());
    assert!(!ts[1].allows_node(&TypeId::new("dbo.OrderLine")));
    assert!(ts[1].allows_node(&TypeId::new("dbo.Order")));
    assert_eq!(ts[0].palette, ts[1].palette);

    let hybrid = templates(&hybrid_schema());
    let names: Vec<&str> = hybrid.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "All types",
            "Hide junction tables",
            "Native graph",
            "Relational tables"
        ]
    );
    assert_eq!(hybrid[2].node_types, vec![TypeId::new("dbo.Person")]);
    assert_eq!(hybrid[2].edge_types, vec![TypeId::new("dbo.FriendOf")]);
    assert!(!hybrid[3].allows_node(&TypeId::new("dbo.Person")));
}

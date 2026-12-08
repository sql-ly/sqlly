use super::*;
use crate::graph::studio::ir::{Direction, ExpandSpec, Limits, SearchSpec};
use crate::graph::studio::perspective::fixtures::{
    customer, order, placed, sales_scene, sales_schema, scope,
};
use crate::graph::studio::perspective::{NodeStyle, PropertyRule, RuleMatch};

const V0_FIXTURE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/studio/project_v0.json"
));

fn connection() -> ConnectionRef {
    ConnectionRef {
        profile_id: "profile-7".into(),
        display_name: "Sales (prod)".into(),
        database: "Sales".into(),
    }
}

fn capture(snapshot: bool) -> SavedScene {
    let scene = sales_scene();
    SavedScene::capture(
        &scene,
        CaptureOptions {
            name: "Fraud".into(),
            perspective: Some("Customers".into()),
            camera: Camera {
                x: 5.0,
                y: 6.0,
                zoom: 2.0,
            },
            groups: vec![Group {
                id: "g1".into(),
                name: "Ada's orders".into(),
                members: vec![order(10).canonical(), order(11).canonical()],
                collapsed: false,
            }],
            annotations: vec![Annotation {
                id: "a1".into(),
                text: "Check this one".into(),
                anchor: AnnotationAnchor::Node(customer(1).canonical()),
            }],
            queries: vec![SavedQuery {
                kind: ExpansionKind::Expand,
                description: "Expand Customer #1".into(),
                query: Some(StudioQuery::Expand(ExpandSpec {
                    from: vec![customer(1)],
                    direction: Direction::Incoming,
                    edge_types: vec![TypeId::new("fk:dbo.Order.FK_Order_Customer")],
                    target_types: vec![],
                    filter: None,
                    limits: Limits::default(),
                })),
            }],
            offline_snapshot: snapshot,
        },
    )
}

fn project(snapshot: bool) -> StudioProject {
    let mut p = StudioProject::new("Fraud review", connection());
    p.scenes.push(capture(snapshot));
    let mut persp = Perspective {
        name: "Customers".into(),
        ..Perspective::default()
    };
    persp.node_styles.insert(
        TypeId::new("dbo.Customer"),
        NodeStyle {
            caption: Some("Name".into()),
            ..NodeStyle::default()
        },
    );
    p.perspectives.push(persp);
    p
}

#[test]
fn round_trip_keeps_identities_layout_and_no_data_by_default() {
    let p = project(false);
    let text = p.to_json();
    assert!(!text.contains("ada@example.com"), "no property data");
    assert!(!text.contains("Lovelace"), "no captions");
    let (back, report) = StudioProject::from_json(&text).unwrap();
    assert_eq!(back, p);
    assert_eq!(report.from_version, 1);
    assert!(report.notes.is_empty());

    let saved = &back.scenes[0];
    assert_eq!(saved.nodes.len(), 5);
    assert_eq!(saved.edges.len(), 3);
    assert!(saved.nodes[0].pinned);
    assert!(saved.nodes[1].hidden);
    assert_eq!(saved.nodes[2].position, Some((-80.0, 90.0)));
}

#[test]
fn offline_snapshot_is_explicit_and_skips_sensitive_columns() {
    let text = project(true).to_json();
    assert!(text.contains("ada@example.com"));
    assert!(text.contains("Lovelace"));
    assert!(!text.contains("DEADBEEF"), "password hash never stored");
}

#[test]
fn restore_rebuilds_the_scene() {
    let saved = capture(false);
    let mut scene = Scene::new(scope());
    let report = saved.restore(&mut scene).unwrap();
    assert_eq!(report.nodes, 5);
    assert_eq!(report.edges, 3);
    assert_eq!(report.needs_fetch.len(), 5);
    let c1 = scene.node(&customer(1).canonical()).unwrap();
    assert!(c1.pinned && c1.root);
    assert_eq!(c1.caption, "dbo.Customer #1");
    assert!(scene.node(&customer(2).canonical()).unwrap().hidden);
    assert!(scene.edge(&placed(10, 1).canonical()).is_some());
    assert_eq!(
        scene.node(&order(10).canonical()).unwrap().position,
        Some((-80.0, 90.0))
    );

    let snap = capture(true);
    let mut scene = Scene::new(scope());
    let report = snap.restore(&mut scene).unwrap();
    assert!(report.needs_fetch.is_empty());
    assert_eq!(
        scene.node(&customer(1).canonical()).unwrap().caption,
        "Ada \"The\" Lovelace, Ltd."
    );
}

#[test]
fn restore_refuses_another_database_until_rebound() {
    let saved = capture(false);
    let other = SourceScope::new("profile-7", "Sales_Staging");
    let mut scene = Scene::new(other.clone());
    assert!(matches!(
        saved.restore(&mut scene),
        Err(PersistError::ScopeMismatch { .. })
    ));
    assert!(scene.is_empty());

    let rebound = saved.rebind(&other);
    let report = rebound.restore(&mut scene).unwrap();
    assert_eq!(report.nodes, 5);
    // Groups, annotations and query identities follow the rebind.
    let moved = NodeIdentity::new(other.clone(), "dbo.Order", vec![KeyValue::Int(10)]);
    assert!(rebound.groups[0].members.contains(&moved.canonical()));
    let moved_c1 = NodeIdentity::new(other.clone(), "dbo.Customer", vec![KeyValue::Int(1)]);
    assert_eq!(
        rebound.annotations[0].anchor,
        AnnotationAnchor::Node(moved_c1.canonical())
    );
    let Some(StudioQuery::Expand(spec)) = &rebound.queries[0].query else {
        panic!("query kept");
    };
    assert_eq!(spec.from[0].scope, other);
}

#[test]
fn v0_fixture_migrates_and_drops_credentials() {
    assert!(V0_FIXTURE.contains("hunter2"), "fixture carries a secret");
    let (p, report) = StudioProject::from_json(V0_FIXTURE).unwrap();
    assert_eq!(report.from_version, 0);
    assert!(
        report.notes.iter().any(|n| n.contains("connection_string")),
        "{:?}",
        report.notes
    );
    assert_eq!(p.version, PROJECT_VERSION);
    assert_eq!(p.connection, connection());
    assert_eq!(p.perspectives.len(), 1);
    assert!(!p.perspectives[0].shows_property(&TypeId::new("dbo.Customer"), "Email"));
    let s = &p.scenes[0];
    assert_eq!(s.scope, scope());
    assert_eq!(s.perspective.as_deref(), Some("Customers"));
    assert_eq!(s.nodes.len(), 2);
    assert_eq!(s.nodes[0].id, customer(1));
    assert!(s.nodes[0].pinned);
    assert_eq!(s.nodes[0].position, Some((10.5, -20.0)));
    assert_eq!(s.nodes[1].position, None);
    assert_eq!(s.camera.zoom, 1.5);
    assert_eq!(s.camera.x, 120.0);
    let saved = p.to_json();
    assert!(!saved.contains("hunter2"));
    assert!(!saved.contains("connection_string"));
    // The migrated project reopens cleanly against the current schema.
    assert!(reopen_check(&p, &sales_schema(), &scope()).is_clean());
}

#[test]
fn unknown_fields_and_versions_are_handled() {
    let mut doc: Value = serde_json::from_str(&project(false).to_json()).unwrap();
    doc["connection"]["password"] = json!("hunter2");
    let (p, _) = StudioProject::from_json(&doc.to_string()).unwrap();
    assert!(
        !p.to_json().contains("hunter2"),
        "unknown fields are dropped"
    );
    doc["version"] = json!(99);
    assert_eq!(
        StudioProject::from_json(&doc.to_string()),
        Err(PersistError::UnsupportedVersion(99))
    );
    assert_eq!(
        StudioProject::from_json(r#"{"format":"something-else","version":1}"#),
        Err(PersistError::NotAProject)
    );
    assert!(matches!(
        StudioProject::from_json("not json"),
        Err(PersistError::Invalid(_))
    ));
}

#[test]
fn reopen_check_is_clean_on_the_same_schema() {
    let report = reopen_check(&project(true), &sales_schema(), &scope());
    assert!(report.is_clean(), "{report:?}");
}

#[test]
fn reopen_check_flags_drift_and_recovers_what_it_can() {
    // G23: schema changed since the scene was saved.
    let mut schema = sales_schema();
    // Customer renamed to Client; Order gained a second key column; the
    // FK was dropped; Status was dropped from Order.
    schema.node_types[0].id = TypeId::new("sales.Client");
    schema.node_types[0].name = "Customer".into();
    schema.node_types[1].key = vec!["OrderId".into(), "CustomerId".into()];
    schema.node_types[1]
        .properties
        .retain(|p| p.name != "Status");
    schema
        .edge_types
        .retain(|e| !e.id.as_str().contains("FK_Order_Customer"));

    let mut p = project(true);
    p.perspectives[0].property_rules.push(PropertyRule {
        type_id: TypeId::new("dbo.Order"),
        property: "Status".into(),
        when: RuleMatch::Equals(json!("open")),
        color: Some("#00aa00".into()),
        size: None,
        label: None,
    });
    let report = reopen_check(&p, &schema, &scope());
    let find = |pred: &dyn Fn(&DriftProblem) -> bool| {
        report
            .items
            .iter()
            .find(|i| pred(&i.problem))
            .unwrap_or_else(|| panic!("{report:#?}"))
    };
    let renamed =
        find(&|p| matches!(p, DriftProblem::MissingNodeType(t) if t.as_str() == "dbo.Customer"));
    assert_eq!(
        renamed.recovery,
        Recovery::Remap {
            to: TypeId::new("sales.Client")
        }
    );
    assert_eq!(renamed.records, 2);
    let key = find(&|p| matches!(p, DriftProblem::KeyChanged { .. }));
    assert_eq!(key.recovery, Recovery::FromSnapshot);
    let fk = find(&|p| matches!(p, DriftProblem::MissingEdgeType(_)));
    assert_eq!(fk.recovery, Recovery::Lost);
    assert_eq!(fk.records, 3);
    assert!(report.lost().count() >= 1);
    assert!(report.recoverable().count() >= 3);
    assert!(report.items.iter().any(|i| i.perspective.is_some()
        && matches!(&i.problem, DriftProblem::MissingProperty { property, .. } if property == "Status")));

    let applied = apply_recoveries(&mut p, &report, &schema);
    assert!(applied >= 3);
    let s = &p.scenes[0];
    let client = NodeIdentity::new(scope(), "sales.Client", vec![KeyValue::Int(1)]);
    assert_eq!(s.nodes[0].id, client);
    assert_eq!(
        s.annotations[0].anchor,
        AnnotationAnchor::Node(client.canonical())
    );
    let o10 = s
        .nodes
        .iter()
        .find(|n| n.type_id.as_str() == "dbo.Order")
        .unwrap();
    assert_eq!(o10.id.key, vec![KeyValue::Int(10), KeyValue::Int(1)]);
    assert!(s.groups[0].members.contains(&o10.id.canonical()));
    assert!(
        p.perspectives[0]
            .node_styles
            .contains_key(&TypeId::new("sales.Client"))
    );
    assert!(p.perspectives[0].property_rules.is_empty());

    // After recovery only the lost FK edges remain.
    let again = reopen_check(&p, &schema, &scope());
    assert!(again.recoverable().next().is_none(), "{again:#?}");
    assert_eq!(again.lost().count(), 1);
}

#[test]
fn reopen_check_flags_a_different_database() {
    let report = reopen_check(
        &project(false),
        &sales_schema(),
        &SourceScope::new("profile-9", "Sales"),
    );
    assert_eq!(report.items.len(), 1);
    assert_eq!(report.items[0].recovery, Recovery::Rebind);
}

#[test]
fn stale_query_history_can_be_dropped() {
    let mut p = project(false);
    p.scenes[0].queries.push(SavedQuery {
        kind: ExpansionKind::Search,
        description: "Search Invoice".into(),
        query: Some(StudioQuery::Search(SearchSpec {
            node_type: TypeId::new("dbo.Invoice"),
            key: None,
            filter: None,
            limits: Limits::default(),
        })),
    });
    let schema = sales_schema();
    let report = reopen_check(&p, &schema, &scope());
    assert_eq!(report.items.len(), 1);
    assert_eq!(report.items[0].recovery, Recovery::Drop);
    apply_recoveries(&mut p, &report, &schema);
    assert!(p.scenes[0].queries.last().unwrap().query.is_none());
    assert!(reopen_check(&p, &schema, &scope()).is_clean());
}

use super::*;
use crate::graph::studio::perspective::fixtures::{customer, order, sales_scene, sales_schema};
use crate::graph::studio::perspective::{EdgeStyle, NodeShape, NodeStyle};
use sqlly_testkit::GoldenTest;
use std::path::PathBuf;

fn assert_golden(name: &str, actual: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/studio_export")
        .join(name);
    // CSV is CRLF by RFC 4180; goldens are stored with LF (CRLF is
    // asserted separately).
    let actual = actual.replace("\r\n", "\n");
    let ok = GoldenTest::compare(&actual, &path)
        .unwrap_or_else(|e| panic!("golden read failed for {}: {e}", path.display()));
    assert!(
        ok,
        "golden mismatch for {} — re-run with SQLLY_UPDATE_GOLDEN=1",
        path.display()
    );
}

fn perspective() -> Perspective {
    let mut p = Perspective::default();
    p.node_styles.insert(
        TypeId::new("dbo.Order"),
        NodeStyle {
            shape: NodeShape::RoundedRect,
            ..NodeStyle::default()
        },
    );
    p.edge_styles.insert(
        TypeId::new("fk:dbo.Order.FK_Order_Customer"),
        EdgeStyle {
            color: Some("#336699".into()),
            show_label: true,
            width_by: None,
        },
    );
    p
}

#[test]
fn sensitive_names_are_recognised() {
    for name in [
        "PasswordHash",
        "api_key",
        "SSN",
        "credit-card-number",
        "AccessToken",
        "CVV",
    ] {
        assert!(is_sensitive_name(name), "{name}");
    }
    for name in ["Name", "Email", "ShippingAddress", "Total"] {
        assert!(!is_sensitive_name(name), "{name}");
    }
}

#[test]
fn csv_cells_quote_and_guard_formulas() {
    assert_eq!(csv_cell("plain"), "plain");
    assert_eq!(csv_cell("a,b"), "\"a,b\"");
    assert_eq!(csv_cell("say \"hi\""), "\"say \"\"hi\"\"\"");
    assert_eq!(csv_cell("two\nlines"), "\"two\nlines\"");
    assert_eq!(csv_cell("=1+1"), "'=1+1");
    assert_eq!(csv_cell("+refund"), "'+refund");
    assert_eq!(csv_cell("-3"), "'-3");
    assert_eq!(csv_cell("@evil"), "'@evil");
    assert_eq!(csv_cell("=A1,\"x\""), "\"'=A1,\"\"x\"\"\"");
    assert_eq!(csv_cell(" padded"), "\" padded\"");
}

#[test]
fn xml_escape_handles_markup_and_control_chars() {
    assert_eq!(
        xml_escape("<a href=\"x\">&'</a>\u{1}"),
        "&lt;a href=&quot;x&quot;&gt;&amp;&apos;&lt;/a&gt;\u{FFFD}"
    );
}

#[test]
fn scope_selects_the_right_records() {
    let scene = sales_scene();
    let policy = FieldPolicy::default();
    let loaded = Export::new(&scene, ExportScope::Loaded, &policy);
    assert_eq!((loaded.node_count(), loaded.edge_count()), (5, 3));
    // Customer 2 is hidden: it and its edge are not visible.
    let visible = Export::new(&scene, ExportScope::Visible, &policy);
    assert_eq!((visible.node_count(), visible.edge_count()), (4, 2));
    // Customer 1 and order 10 are selected: their edge comes along.
    let selected = Export::new(&scene, ExportScope::Selected, &policy);
    assert_eq!((selected.node_count(), selected.edge_count()), (2, 1));
    let csv = selected.nodes_csv();
    assert!(!csv.contains(&order(11).canonical()));
}

#[test]
fn sensitive_and_wide_fields_are_opt_in() {
    // G24: export respects scope and field selection.
    let scene = sales_scene();
    let schema = sales_schema();
    let policy = FieldPolicy::default();
    let export = Export::new(&scene, ExportScope::Loaded, &policy).with_schema(&schema);
    for text in [export.nodes_csv(), export.json(), export.graphml()] {
        assert!(!text.contains("DEADBEEF"), "password hash leaked");
        assert!(!text.contains("line one"), "wide Notes leaked");
    }
    let excluded = export.excluded_fields();
    assert!(
        excluded
            .iter()
            .any(|f| f.property == "PasswordHash" && f.reason == "sensitive")
    );
    assert!(
        excluded
            .iter()
            .any(|f| f.property == "Notes" && f.reason == "wide")
    );

    let opt_in = FieldPolicy {
        include_sensitive: true,
        include_wide: true,
        ..FieldPolicy::default()
    };
    let all = Export::new(&scene, ExportScope::Loaded, &opt_in).with_schema(&schema);
    assert!(all.nodes_csv().contains("0xDEADBEEF"));
    assert!(all.excluded_fields().is_empty());
}

#[test]
fn excluded_caption_column_falls_back_to_the_key() {
    let scene = sales_scene();
    let schema = sales_schema();
    let mut policy = FieldPolicy::default();
    policy
        .exclude
        .insert(TypeId::new("dbo.Customer"), vec!["Name".into()]);
    let export = Export::new(&scene, ExportScope::Loaded, &policy).with_schema(&schema);
    for text in [
        export.nodes_csv(),
        export.json(),
        export.graphml(),
        export.svg(&SvgOptions::default()),
    ] {
        assert!(!text.contains("Lovelace"), "excluded caption column leaked");
    }
    let mut include_only = FieldPolicy::default();
    include_only
        .include
        .insert(TypeId::new("dbo.Order"), vec!["Total".into()]);
    let csv = Export::new(&scene, ExportScope::Loaded, &include_only)
        .with_schema(&schema)
        .nodes_csv();
    assert!(
        !csv.contains("shipped"),
        "Status was not in the include list"
    );
    assert!(csv.contains("125.5"));
}

#[test]
fn csv_uses_crlf_rows() {
    let scene = sales_scene();
    let policy = FieldPolicy::default();
    let csv = Export::new(&scene, ExportScope::Loaded, &policy).edges_csv();
    assert!(csv.ends_with("\r\n"));
    assert_eq!(csv.matches("\r\n").count(), 4);
}

#[test]
fn json_is_versioned_and_never_carries_credentials() {
    let scene = sales_scene();
    let schema = sales_schema();
    let policy = FieldPolicy::default();
    let text = Export::new(&scene, ExportScope::Visible, &policy)
        .with_schema(&schema)
        .json();
    let doc: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(doc["format"], "sqlly-graph");
    assert_eq!(doc["version"], 1);
    assert_eq!(doc["scope"], "visible");
    assert_eq!(doc["source"]["connection"], "profile-7");
    assert_eq!(doc["completeness"]["partial"], true);
    assert_eq!(
        doc["completeness"]["incomplete_expansions"][0]["truncated"],
        true
    );
    let lower = text.to_lowercase();
    for word in ["password\"", "connection_string", "pwd="] {
        assert!(!lower.contains(word), "{word}");
    }
    assert_eq!(doc["nodes"][0]["id"], customer(1).canonical());
    assert_eq!(doc["nodes"][0]["key"][0]["t"], "Int");
}

#[test]
fn svg_draws_parallel_edges_and_self_loops_distinctly() {
    use crate::graph::studio::identity::{EdgeIdentity, KeyValue};
    use crate::graph::studio::scene::{DeltaEdge, ExpansionKind, GraphDelta};
    let mut scene = sales_scene();
    let t = scene.begin(ExpansionKind::Expand, "extra", vec![]);
    let mut d = GraphDelta::default();
    for row in 0..2 {
        d.edges.push(DeltaEdge {
            id: EdgeIdentity::Virtual {
                type_id: "dup".into(),
                source: order(10),
                target: customer(1),
                row: vec![KeyValue::Int(row)],
            },
            type_id: TypeId::new("dup"),
            properties: Map::new(),
        });
    }
    d.edges.push(DeltaEdge {
        id: EdgeIdentity::Virtual {
            type_id: "self".into(),
            source: customer(1),
            target: customer(1),
            row: vec![],
        },
        type_id: TypeId::new("self"),
        properties: Map::new(),
    });
    scene.apply(&t, d, false).unwrap();
    let policy = FieldPolicy::default();
    let svg = Export::new(&scene, ExportScope::Selected, &policy).svg(&SvgOptions::default());
    // Three edges between order 10 and customer 1: one straight, two curves
    // (`Q`), plus one cubic self-loop (`C`).
    let paths: Vec<&str> = svg
        .lines()
        .filter(|l| l.trim_start().starts_with("<path d=\"M"))
        .filter(|l| !l.contains("M0,0"))
        .collect();
    let count = |op: &str| paths.iter().filter(|l| l.contains(op)).count();
    assert_eq!(paths.len(), 4, "{svg}");
    assert_eq!(count(" Q"), 2, "{svg}");
    assert_eq!(count(" C"), 1);
    assert_eq!(count(" L"), 1);
}

#[test]
fn hostile_style_values_never_reach_the_svg() {
    let scene = sales_scene();
    let mut p = perspective();
    p.node_styles.insert(
        TypeId::new("dbo.Customer"),
        NodeStyle {
            color: Some("red\" onload=\"alert(1)".into()),
            ..NodeStyle::default()
        },
    );
    let opts = SvgOptions {
        text_color: "</svg><script>".into(),
        ..SvgOptions::default()
    };
    let policy = FieldPolicy::default();
    let svg = Export::new(&scene, ExportScope::Loaded, &policy)
        .with_perspective(&p)
        .svg(&opts);
    assert!(!svg.contains("onload"));
    assert!(!svg.contains("<script"));
}

#[test]
fn golden_exports() {
    let scene = sales_scene();
    let schema = sales_schema();
    let p = perspective();
    let policy = FieldPolicy::default();
    let loaded = Export::new(&scene, ExportScope::Loaded, &policy)
        .with_schema(&schema)
        .with_perspective(&p);
    assert_golden("loaded_nodes.csv", &loaded.nodes_csv());
    assert_golden("loaded_edges.csv", &loaded.edges_csv());
    assert_golden("loaded.json", &loaded.json());
    assert_golden("loaded.graphml", &loaded.graphml());
    assert_golden("loaded.svg", &loaded.svg(&SvgOptions::default()));
    let visible = Export::new(&scene, ExportScope::Visible, &policy)
        .with_schema(&schema)
        .with_perspective(&p);
    assert_golden(
        "visible.svg",
        &visible.svg(&SvgOptions {
            title: Some("Sales <visible>".into()),
            background: None,
            ..SvgOptions::default()
        }),
    );
    let selected = Export::new(&scene, ExportScope::Selected, &policy).with_schema(&schema);
    assert_golden("selected.json", &selected.json());
}

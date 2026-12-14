//! SVG export tests: golden files (via `sqlly_testkit::golden::GoldenTest`,
//! regenerable with `SQLLY_UPDATE_GOLDEN=1`), determinism, escaping, bounds
//! and layout-error handling.
//!
//! Run `SQLLY_UPDATE_GOLDEN=1 cargo test -p sqlly-diagram-io --test svg_tests`
//! to refresh `tests/golden/*.svg` after an intentional rendering change;
//! the golden diff is then the review artifact.

use sqlly_diagram_io::{IoError, SvgExportOptions, export_svg};
use sqlly_diagram_model::{
    Area, Cardinality, Column, Diagram, DiagramId, Dialect, DisplayMode, Entity, EntityKind,
    LogicalPx, Note, NoteStyle, Point, Provenance, Rect, Relationship, RelationshipKind, Rgba8,
    Schema, Size,
};

/// A diagram with one of everything: schema, one expanded entity (two
/// columns) plus one compact entity, two relationships (one with waypoints,
/// one without), an area, a note, an entity color and an XML-hostile name.
fn sample_diagram() -> Diagram {
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(0xA100)),
        "Sample \"Diagram\" <&>",
        Dialect::Postgres,
    );

    let schema_id = sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(0xB200));
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: "public".to_string(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::CaseInsensitive,
        },
    );

    let users_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC300));
    let orders_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC301));
    let col_a = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(0xC400));
    let col_b = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(0xC500));

    let mut users = Entity {
        id: users_id,
        schema: schema_id,
        kind: EntityKind::Table,
        name: "users".to_string(),
        columns: vec![col_a, col_b],
        column_data: std::collections::BTreeMap::new(),
        constraints: std::collections::BTreeMap::new(),
        indexes: std::collections::BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    users.column_data.insert(
        col_a,
        Column {
            id: col_a,
            name: "id".to_string(),
            ordinal: 0,
            normalized_type: "bigint".to_string(),
            raw_type: "bigint".to_string(),
            length: None,
            precision: None,
            scale: None,
            nullable: false,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        },
    );
    users.column_data.insert(
        col_b,
        Column {
            id: col_b,
            name: "email".to_string(),
            ordinal: 1,
            normalized_type: "character varying".to_string(),
            raw_type: "varchar(255)".to_string(),
            length: Some(255),
            precision: None,
            scale: None,
            nullable: true,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        },
    );
    diagram.entities.insert(users_id, users);

    diagram.entities.insert(
        orders_id,
        Entity {
            id: orders_id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: "orders".to_string(),
            columns: Vec::new(),
            column_data: std::collections::BTreeMap::new(),
            constraints: std::collections::BTreeMap::new(),
            indexes: std::collections::BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        },
    );

    let self_rel = sqlly_diagram_model::RelationshipId::from(uuid::Uuid::from_u128(0xD600));
    let cross_rel = sqlly_diagram_model::RelationshipId::from(uuid::Uuid::from_u128(0xD601));
    diagram.relationships.insert(
        self_rel,
        Relationship {
            id: self_rel,
            source_entity: users_id,
            target_entity: users_id,
            column_pairs: Vec::new(),
            kind: RelationshipKind::Logical,
            cardinality: Cardinality::OneToMany,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        },
    );
    diagram.relationships.insert(
        cross_rel,
        Relationship {
            id: cross_rel,
            source_entity: orders_id,
            target_entity: users_id,
            column_pairs: Vec::new(),
            kind: RelationshipKind::ForeignKey,
            cardinality: Cardinality::ManyToOne,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: None,
        },
    );

    diagram.layout.positions.insert(
        users_id,
        Point {
            x: LogicalPx(100 * 16),
            y: LogicalPx(50 * 16),
        },
    );
    diagram.layout.positions.insert(
        orders_id,
        Point {
            x: LogicalPx(400 * 16),
            y: LogicalPx(50 * 16),
        },
    );
    let users_size = Size {
        w: LogicalPx(180 * 16),
        h: LogicalPx(72 * 16),
    };
    diagram.layout.sizes.insert(users_id, users_size);
    diagram.layout.sizes.insert(orders_id, users_size);
    diagram
        .layout
        .display_modes
        .insert(orders_id, DisplayMode::Compact);
    diagram.layout.edge_waypoints.insert(
        self_rel,
        vec![Point {
            x: LogicalPx(206 * 16),
            y: LogicalPx(0),
        }],
    );
    diagram
        .layout
        .entity_colors
        .insert(users_id, Rgba8::new(37, 99, 235, 255));
    diagram.layout.z_order = vec![orders_id, users_id];

    let area_id = sqlly_diagram_model::AreaId::from(uuid::Uuid::from_u128(0xE700));
    diagram.areas.insert(
        area_id,
        Area {
            id: area_id,
            parent: None,
            name: "Core".to_string(),
            color: Rgba8::new(16, 185, 129, 255),
            members: vec![users_id],
            rect: Rect {
                origin: Point {
                    x: LogicalPx(20 * 16),
                    y: LogicalPx(10 * 16),
                },
                size: Size {
                    w: LogicalPx(400 * 16),
                    h: LogicalPx(300 * 16),
                },
            },
            collapsed: false,
        },
    );

    let note_id = sqlly_diagram_model::NoteId::from(uuid::Uuid::from_u128(0xF800));
    diagram.notes.insert(
        note_id,
        Note {
            id: note_id,
            text: "check the index\nbefore shipping".to_string(),
            anchor: None,
            style: NoteStyle {
                color: Rgba8::new(250, 204, 21, 200),
                font_size: LogicalPx(12 * 16),
            },
            rect: Rect {
                origin: Point {
                    x: LogicalPx(250 * 16),
                    y: LogicalPx(180 * 16),
                },
                size: Size {
                    w: LogicalPx(100 * 16),
                    h: LogicalPx(50 * 16),
                },
            },
        },
    );

    diagram
}

fn golden_dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden")
}

#[test]
fn export_matches_the_golden_file() {
    let svg = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    assert!(
        sqlly_testkit::golden::GoldenTest::compare(&svg, golden_dir().join("sample_diagram.svg"))
            .unwrap(),
        "SVG output changed; diff tests/golden/sample_diagram.svg"
    );
}

#[test]
fn empty_diagram_matches_the_golden_file() {
    let diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(9)),
        "empty",
        Dialect::Sqlite,
    );
    let svg = export_svg(&diagram, &SvgExportOptions::default()).unwrap();
    assert!(
        sqlly_testkit::golden::GoldenTest::compare(&svg, golden_dir().join("empty_diagram.svg"))
            .unwrap(),
        "SVG output changed; diff tests/golden/empty_diagram.svg"
    );
}

#[test]
fn export_is_deterministic() {
    let a = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    let b = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    assert_eq!(a, b);
}

#[test]
fn empty_diagram_renders_a_zero_viewbox() {
    let diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(9)),
        "empty",
        Dialect::Sqlite,
    );
    let svg = export_svg(&diagram, &SvgExportOptions::default()).unwrap();
    assert!(svg.contains("viewBox=\"0 0 0 0\""), "empty diagram: {svg}");
    assert!(svg.contains("</svg>"), "still well-formed");
}

#[test]
fn text_is_xml_escaped() {
    let svg = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    assert!(
        svg.contains("<title>Sample &quot;Diagram&quot; &lt;&amp;&gt;</title>"),
        "diagram name is escaped"
    );
    assert!(!svg.contains("<&"), "no raw angle brackets survive");
}

#[test]
fn record_ids_stay_stable_in_the_output() {
    let svg = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    assert!(
        svg.contains("id=\"entity-00000000-0000-0000-0000-00000000c300\""),
        "entity id in the id attribute"
    );
    assert!(
        svg.contains("id=\"relationship-00000000-0000-0000-0000-00000000d600\""),
        "relationship id in the id attribute"
    );
    assert!(
        svg.contains("id=\"area-00000000-0000-0000-0000-00000000e700\""),
        "area id in the id attribute"
    );
    assert!(
        svg.contains("id=\"note-00000000-0000-0000-0000-00000000f800\""),
        "note id in the id attribute"
    );
}

/// The content bounds cover entities, edges and their waypoints, areas and
/// notes. Hand-computed for this sample, in logical pixels (the SVG unit):
/// - min: the area origin (20, 10) px minus 24 px padding; the self-loop
///   waypoint spike reaches y=0 px, so min y is 0 - 24 = -24
/// - max: the orders entity's right edge (400+180=580) plus 24 = 604 px on
///   x; the area's bottom (10+300=310) plus 24 = 334 px on y
#[test]
fn view_box_covers_all_content_plus_padding() {
    let svg = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    let expected = "viewBox=\"-4 -24 608 358\"";
    assert!(svg.contains(expected), "expected {expected} in: {}", {
        let start = svg.find("viewBox").unwrap_or(0);
        svg[start..].chars().take(60).collect::<String>()
    });
}

#[test]
fn missing_layout_positions_fail_the_export() {
    let mut diagram = sample_diagram();
    let entity_id = *diagram.entities.keys().next().unwrap();
    diagram.layout.positions.remove(&entity_id);
    assert!(matches!(
        export_svg(&diagram, &SvgExportOptions::default()),
        Err(IoError::MissingLayoutPosition { kind: "entity", .. })
    ));

    let mut diagram = sample_diagram();
    let entity_id = *diagram.entities.keys().next().unwrap();
    diagram.layout.sizes.remove(&entity_id);
    assert!(matches!(
        export_svg(&diagram, &SvgExportOptions::default()),
        Err(IoError::MissingLayoutSize { .. })
    ));
}

#[test]
fn no_scripts_no_external_references_no_embedded_fonts() {
    let svg = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    for forbidden in [
        "<script",
        "href",
        "<image",
        "font-face",
        "url(http",
        "onload",
    ] {
        assert!(
            !svg.contains(forbidden),
            "SVG must not contain `{forbidden}`"
        );
    }
    assert!(svg.contains("<text"), "text is real <text> elements");
}

#[test]
fn background_option_paints_a_rect() {
    let options = SvgExportOptions {
        background: Some(Rgba8::new(255, 255, 255, 255)),
        ..SvgExportOptions::default()
    };
    let svg = export_svg(&sample_diagram(), &options).unwrap();
    assert!(
        svg.contains("fill=\"#ffffff\""),
        "background rect present: {svg}"
    );

    let plain = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    assert_eq!(
        plain.matches("fill=\"#ffffff\"").count(),
        2,
        "card bodies only"
    );
}

#[test]
fn cardinality_markers_toggle() {
    let with = export_svg(&sample_diagram(), &SvgExportOptions::default()).unwrap();
    assert!(with.contains("marker-start=\"url(#card-one)\""));
    assert!(with.contains("marker-end=\"url(#card-many)\""));

    let options = SvgExportOptions {
        cardinality_markers: false,
        ..SvgExportOptions::default()
    };
    let without = export_svg(&sample_diagram(), &options).unwrap();
    assert!(!without.contains("marker-start"), "markers removed");
    assert!(
        without.contains("markerWidth"),
        "marker defs remain (ids stay stable)"
    );
}

#[test]
fn excluding_notes_and_areas_shrinks_the_output() {
    let options = SvgExportOptions {
        include_notes: false,
        include_areas: false,
        ..SvgExportOptions::default()
    };
    let svg = export_svg(&sample_diagram(), &options).unwrap();
    assert!(!svg.contains("id=\"area-"), "no areas");
    assert!(!svg.contains("id=\"note-"), "no notes");
    assert!(!svg.contains("Core"), "area labels gone");
}

#[test]
fn selection_only_exports_selected_entities_and_internal_relationships() {
    let diagram = sample_diagram();
    let users_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC300));
    let orders_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC301));
    let self_rel = sqlly_diagram_model::RelationshipId::from(uuid::Uuid::from_u128(0xD600));
    let cross_rel = sqlly_diagram_model::RelationshipId::from(uuid::Uuid::from_u128(0xD601));

    let mut selection = std::collections::BTreeSet::new();
    selection.insert(users_id);

    let options = SvgExportOptions {
        selection: Some(selection),
        ..SvgExportOptions::default()
    };
    let svg = export_svg(&diagram, &options).unwrap();

    assert!(svg.contains(&format!("id=\"entity-{users_id}\"")));
    assert!(!svg.contains(&format!("id=\"entity-{orders_id}\"")));
    assert!(
        svg.contains(&format!("id=\"relationship-{self_rel}\"")),
        "internal self-relationship should be kept"
    );
    assert!(
        !svg.contains(&format!("id=\"relationship-{cross_rel}\"")),
        "cross-selection relationship must be excluded"
    );
    assert!(
        !svg.contains("id=\"area-"),
        "areas excluded in selection-only export"
    );
    assert!(
        !svg.contains("id=\"note-"),
        "notes excluded in selection-only export"
    );
}

#[test]
fn selection_only_ignores_unselected_entities_missing_layout() {
    let mut diagram = sample_diagram();
    let users_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC300));
    let orders_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC301));
    diagram.layout.positions.remove(&orders_id);

    let mut selection = std::collections::BTreeSet::new();
    selection.insert(users_id);

    let options = SvgExportOptions {
        selection: Some(selection),
        ..SvgExportOptions::default()
    };
    let svg = export_svg(&diagram, &options).unwrap();
    assert!(svg.contains(&format!("id=\"entity-{users_id}\"")));
}

#[test]
fn empty_selection_produces_degenerate_svg() {
    let options = SvgExportOptions {
        selection: Some(std::collections::BTreeSet::new()),
        ..SvgExportOptions::default()
    };
    let svg = export_svg(&sample_diagram(), &options).unwrap();
    assert!(svg.contains("viewBox=\"0 0 0 0\""));
    assert!(!svg.contains("id=\"entity-"));
}

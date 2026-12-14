//! Dangling references, area cycles, coordinate bounds and unknown-type
//! diagnostics (Spec §14: "cyclic groups, missing endpoints, unknown types,
//! overflow").

mod support;

use sqlly_diagram_model::coords::LogicalPx;
use sqlly_diagram_model::dialect::NameComparison;
use sqlly_diagram_model::document::{NoteAnchor, SourceDescriptor};
use sqlly_diagram_model::ids::SourceId;
use sqlly_diagram_model::validation::{Severity, SubjectId, codes, validate};
use support::*;

fn codes_of(diagram: &sqlly_diagram_model::Diagram) -> Vec<&'static str> {
    validate(diagram).iter().map(|d| d.code).collect()
}

#[test]
fn entity_pointing_at_missing_schema_is_an_error() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    diagram.schemas.remove(&schema);
    assert!(codes_of(&diagram).contains(&codes::DANGLING_SCHEMA_REFERENCE));
    let _ = entity;
}

#[test]
fn schema_pointing_at_missing_source_is_an_error() {
    let mut diagram = empty_diagram();
    let dialect_policy = NameComparison::from_dialect(diagram.dialect);
    add_schema_scoped(
        &mut diagram,
        10,
        "public",
        Some(SourceId::from(uuid(99))),
        dialect_policy,
    );
    assert!(codes_of(&diagram).contains(&codes::DANGLING_SOURCE_REFERENCE));
}

#[test]
fn unlisted_column_records_warn_but_dangling_listings_error() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    add_column(&mut diagram, entity, 12, "id", "integer", 0);

    // A record without an entry in the ordered list: warning.
    let orphan = column_id(13);
    let record = diagram.entities[&entity].column_data[&column_id(12)].clone();
    diagram
        .entities
        .get_mut(&entity)
        .expect("exists")
        .column_data
        .insert(orphan, record);
    assert!(codes_of(&diagram).contains(&codes::UNLISTED_COLUMN));

    // A listing without a record: error.
    diagram
        .entities
        .get_mut(&entity)
        .expect("exists")
        .columns
        .push(column_id(14));
    assert!(codes_of(&diagram).contains(&codes::DANGLING_COLUMN_REFERENCE));
}

#[test]
fn stale_layout_entries_warn_rather_than_error() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    place_entity(&mut diagram, entity, 0.0, 0.0, 220.0, 140.0);

    // Remove the entity but keep its layout state and z-order entry.
    diagram.entities.remove(&entity);
    diagram.layout.z_order.push(entity);
    let stale: Vec<_> = validate(&diagram)
        .into_iter()
        .filter(|d| d.code == codes::STALE_LAYOUT_ENTRY)
        .collect();
    assert_eq!(
        stale.len(),
        4,
        "positions, sizes, display modes and z-order all linger"
    );
    assert!(stale.iter().all(|d| d.severity == Severity::Warning));
}

#[test]
fn cyclic_area_parents_are_errors() {
    let mut diagram = empty_diagram();
    let a = add_area(&mut diagram, 10, "a", None, vec![]);
    let b = add_area(&mut diagram, 11, "b", Some(a), vec![]);
    let c = add_area(&mut diagram, 12, "c", Some(b), vec![]);
    diagram.areas.get_mut(&a).expect("exists").parent = Some(c); // a → c → b → a

    let cycles: Vec<_> = validate(&diagram)
        .into_iter()
        .filter(|d| d.code == codes::AREA_CYCLE)
        .collect();
    assert_eq!(cycles.len(), 1, "one report per cycle");
    assert_eq!(cycles[0].severity, Severity::Error);

    // A self-parent is a cycle too.
    let mut diagram = empty_diagram();
    let self_parent = add_area(&mut diagram, 10, "loop", None, vec![]);
    diagram.areas.get_mut(&self_parent).expect("exists").parent = Some(self_parent);
    assert!(codes_of(&diagram).contains(&codes::AREA_CYCLE));
}

#[test]
fn acyclic_nesting_is_clean() {
    let mut diagram = empty_diagram();
    let a = add_area(&mut diagram, 10, "a", None, vec![]);
    let b = add_area(&mut diagram, 11, "b", Some(a), vec![]);
    let c = add_area(&mut diagram, 12, "c", Some(b), vec![]);
    let _ = c;
    assert!(!codes_of(&diagram).contains(&codes::AREA_CYCLE));
}

#[test]
fn area_membership_policy_and_dangling_members() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");

    let first = add_area(&mut diagram, 12, "one", None, vec![entity]);
    let _second = add_area(&mut diagram, 13, "two", None, vec![entity, entity]);
    let _ = first;
    let found = codes_of(&diagram);
    assert!(found.contains(&codes::ENTITY_MULTIPLE_AREA_MEMBERSHIP));
    assert!(found.contains(&codes::DUPLICATE_AREA_MEMBER));

    add_area(&mut diagram, 14, "broken", None, vec![entity_id(99)]);
    assert!(codes_of(&diagram).contains(&codes::DANGLING_ENTITY_REFERENCE));

    add_area(&mut diagram, 15, "orphan child", Some(area_id(98)), vec![]);
    assert!(codes_of(&diagram).contains(&codes::DANGLING_AREA_PARENT));
}

#[test]
fn dangling_note_anchors_are_errors() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    add_column(&mut diagram, entity, 12, "id", "integer", 0);

    add_note(
        &mut diagram,
        13,
        "hello",
        Some(NoteAnchor::Entity(entity_id(97))),
    );
    add_note(
        &mut diagram,
        14,
        "world",
        Some(NoteAnchor::Column(entity_id(11), column_id(97))),
    );
    assert_eq!(
        validate(&diagram)
            .iter()
            .filter(|d| d.code == codes::DANGLING_NOTE_ANCHOR)
            .count(),
        2
    );
    add_note(
        &mut diagram,
        15,
        "fine",
        Some(NoteAnchor::Column(entity_id(11), column_id(12))),
    );
    assert_eq!(
        validate(&diagram)
            .iter()
            .filter(|d| d.code == codes::DANGLING_NOTE_ANCHOR)
            .count(),
        2,
        "the well-anchored note adds nothing"
    );
}

#[test]
fn dangling_custom_type_dependencies_are_errors() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    diagram.custom_types.insert(
        type_id(11),
        sqlly_diagram_model::CustomType {
            id: type_id(11),
            schema: Some(schema),
            name: "mood".to_string(),
            kind: sqlly_diagram_model::document::CustomTypeKind::Enum,
            definition: None,
            dependencies: vec![type_id(12)],
        },
    );
    assert!(codes_of(&diagram).contains(&codes::DANGLING_TYPE_REFERENCE));
}

#[test]
fn out_of_range_coordinates_are_errors() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");

    // Beyond ±2^43 logical px, built through the raw unit constructor.
    let over = LogicalPx(LogicalPx::MAX_UNITS + 1);
    diagram
        .layout
        .positions
        .insert(entity, sqlly_diagram_model::Point::new(over, LogicalPx(0)));
    assert!(codes_of(&diagram).contains(&codes::COORDINATE_OUT_OF_RANGE));

    // The boundary itself is fine.
    diagram.layout.positions.insert(
        entity,
        sqlly_diagram_model::Point::new(LogicalPx(LogicalPx::MAX_UNITS), LogicalPx(0)),
    );
    assert!(!codes_of(&diagram).contains(&codes::COORDINATE_OUT_OF_RANGE));
}

#[test]
fn negative_sizes_are_errors_but_zero_is_tolerated() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");

    diagram.layout.sizes.insert(
        entity,
        sqlly_diagram_model::Size::new(LogicalPx(-16), LogicalPx(100)),
    );
    assert!(codes_of(&diagram).contains(&codes::NEGATIVE_SIZE));

    diagram.layout.sizes.insert(
        entity,
        sqlly_diagram_model::Size::new(LogicalPx(0), LogicalPx(100)),
    );
    assert!(!codes_of(&diagram).contains(&codes::NEGATIVE_SIZE));
}

#[test]
fn area_and_note_rectangles_are_checked() {
    let mut diagram = empty_diagram();
    add_area(&mut diagram, 10, "zone", None, vec![]);
    let area = area_id(10);
    diagram.areas.get_mut(&area).expect("exists").rect = sqlly_diagram_model::Rect {
        origin: sqlly_diagram_model::Point::new(LogicalPx(0), LogicalPx(0)),
        size: sqlly_diagram_model::Size::new(LogicalPx(1), LogicalPx(-1600)),
    };
    assert!(codes_of(&diagram).contains(&codes::NEGATIVE_SIZE));

    let mut diagram = empty_diagram();
    add_note(&mut diagram, 10, "note", None);
    let note = note_id(10);
    diagram.notes.get_mut(&note).expect("exists").rect = sqlly_diagram_model::Rect {
        origin: sqlly_diagram_model::Point::new(LogicalPx(LogicalPx::MAX_UNITS + 1), LogicalPx(0)),
        size: sqlly_diagram_model::Size::new(LogicalPx(100), LogicalPx(50)),
    };
    assert!(codes_of(&diagram).contains(&codes::COORDINATE_OUT_OF_RANGE));
}

#[test]
fn unknown_type_names_warn_but_declared_custom_types_do_not() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    add_column(&mut diagram, entity, 12, "a", "integer", 0);
    add_column(&mut diagram, entity, 13, "b", "weird_vendor_type(10)", 1);
    add_column(&mut diagram, entity, 14, "c", "character varying", 2);

    let unknown: Vec<_> = validate(&diagram)
        .into_iter()
        .filter(|d| d.code == codes::UNKNOWN_TYPE)
        .collect();
    assert_eq!(unknown.len(), 1, "only the unresolvable type");
    assert_eq!(unknown[0].severity, Severity::Warning);
    assert_eq!(unknown[0].subject, Some(SubjectId::Column(column_id(13))));

    // Declaring the custom type resolves the warning.
    diagram.custom_types.insert(
        type_id(15),
        sqlly_diagram_model::CustomType {
            id: type_id(15),
            schema: Some(schema),
            name: "weird_vendor_type".to_string(),
            kind: sqlly_diagram_model::document::CustomTypeKind::Opaque,
            definition: None,
            dependencies: Vec::new(),
        },
    );
    assert!(!codes_of(&diagram).contains(&codes::UNKNOWN_TYPE));
}

#[test]
fn nil_ids_and_bad_format_versions_are_errors() {
    let mut diagram = empty_diagram();
    diagram.format_version = 999;
    assert!(codes_of(&diagram).contains(&codes::UNSUPPORTED_FORMAT_VERSION));

    let mut diagram = empty_diagram();
    diagram.id = sqlly_diagram_model::DiagramId::NIL;
    assert!(codes_of(&diagram).contains(&codes::NIL_ID));

    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    add_entity(&mut diagram, schema, 11, "users");
    assert!(
        !codes_of(&diagram).contains(&codes::NIL_ID),
        "well-built fixtures carry no nil ids"
    );
}

#[test]
fn empty_diagram_is_clean() {
    let mut diagram = empty_diagram();
    diagram.sources.insert(
        SourceId::from(uuid(20)),
        SourceDescriptor {
            engine: "postgres".to_string(),
            catalog: "app".to_string(),
            connection_ref: None,
            snapshot_fingerprint: [0_u8; 32],
            capabilities: Default::default(),
        },
    );
    let diagnostics = validate(&diagram);
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[test]
fn text_bounds_are_enforced() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    add_note(
        &mut diagram,
        12,
        "x".repeat(sqlly_diagram_model::validation::MAX_NOTE_TEXT_BYTES + 1)
            .as_str(),
        None,
    );
    diagram.entities.get_mut(&entity).expect("exists").name =
        "y".repeat(sqlly_diagram_model::validation::MAX_NAME_BYTES + 1);
    let found = codes_of(&diagram);
    assert!(found.contains(&codes::TEXT_TOO_LARGE));
    assert!(found.contains(&codes::NAME_TOO_LONG));
}

#[test]
fn new_validation_invariants_catch_structural_and_bounds_defects() {
    use sqlly_diagram_model::document::{
        CustomType, CustomTypeKind, DefaultExpr, Index, IndexKey, Provenance, SourceIdentity,
    };

    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    add_column(&mut diagram, entity, 12, "id", "integer", 0);

    // Duplicate column ID in entity.columns + duplicate entity ID in z_order.
    diagram
        .entities
        .get_mut(&entity)
        .expect("exists")
        .columns
        .push(column_id(12));
    diagram.layout.z_order = vec![entity, entity];

    // Map-key != embedded .id on column, constraint, index + nil constraint ID.
    let bad_col = diagram.entities[&entity].column_data[&column_id(12)].clone();
    diagram
        .entities
        .get_mut(&entity)
        .expect("exists")
        .column_data
        .insert(column_id(13), bad_col);
    diagram
        .entities
        .get_mut(&entity)
        .expect("exists")
        .indexes
        .insert(
            index_id(14),
            Index {
                id: index_id(15), // mismatch
                name: "idx_bad".into(),
                method: Some("m".repeat(300)),
                keys: vec![IndexKey {
                    column: Some(column_id(12)),
                    direction: None,
                    expression: Some("lower(id)".into()), // ambiguous: both set!
                }],
                includes: vec![],
                predicate: None,
                unique: false,
                vendor_properties: Default::default(),
            },
        );

    // Dangling source on entity.source_identity & relationship provenance.
    diagram
        .entities
        .get_mut(&entity)
        .expect("exists")
        .source_identity = Some(SourceIdentity {
        source: SourceId::from(uuid(77)),
        qualified_name: "q".repeat(2000),
        object_ref: None,
        fingerprint: [0u8; 32],
    });
    add_relationship(
        &mut diagram,
        20,
        entity,
        entity,
        vec![(column_id(12), column_id(12))],
    );
    diagram
        .relationships
        .get_mut(&relationship_id(20))
        .expect("exists")
        .provenance = Provenance::Imported {
        source: SourceId::from(uuid(78)),
        constraint: None,
    };

    // Custom type cycle: t1 -> t2 -> t1.
    diagram.custom_types.insert(
        type_id(30),
        CustomType {
            id: type_id(30),
            schema: Some(schema),
            name: "t1".into(),
            kind: CustomTypeKind::Composite,
            definition: None,
            dependencies: vec![type_id(31)],
        },
    );
    diagram.custom_types.insert(
        type_id(31),
        CustomType {
            id: type_id(31),
            schema: Some(schema),
            name: "t2".into(),
            kind: CustomTypeKind::Composite,
            definition: None,
            dependencies: vec![type_id(30)],
        },
    );

    // Non-positive note font_size + oversized column default.
    add_note(&mut diagram, 40, "hi", None);
    diagram
        .notes
        .get_mut(&note_id(40))
        .expect("exists")
        .style
        .font_size = LogicalPx(0);
    diagram
        .entities
        .get_mut(&entity)
        .expect("exists")
        .column_data
        .get_mut(&column_id(12))
        .expect("exists")
        .default = Some(DefaultExpr::Expression(
        "x".repeat(sqlly_diagram_model::validation::MAX_EXPRESSION_BYTES + 1),
    ));

    let found = codes_of(&diagram);
    assert!(found.contains(&codes::DUPLICATE_COLUMN_ID));
    assert!(found.contains(&codes::DUPLICATE_Z_ORDER_ENTRY));
    assert!(found.contains(&codes::ID_MISMATCH));
    assert!(found.contains(&codes::INDEX_KEY_AMBIGUOUS_TARGET));
    assert!(found.contains(&codes::DANGLING_SOURCE_REFERENCE));
    assert!(found.contains(&codes::CUSTOM_TYPE_CYCLE));
    assert!(found.contains(&codes::INVALID_FONT_SIZE));
    assert!(found.contains(&codes::TEXT_TOO_LARGE));
}

//! Serde round trips over generated diagrams, plus the loud-rejection
//! guarantees for unknown enum values and malformed geometry (Spec §14:
//! proptest "round trip serde" and "unknown types").

mod support;

use proptest::prelude::*;
use sqlly_diagram_model::canonical::{canonical_hash, to_json};
use sqlly_diagram_model::coords::{LogicalPx, Point, Size};
use sqlly_diagram_model::dialect::Dialect;
use sqlly_diagram_model::document::{
    Cardinality, Constraint, ConstraintKind, CustomType, CustomTypeKind, DefaultExpr, Diagram,
    DisplayMode, EnforcementMeta, Entity, EntityKind, GenerationKind, Index, IndexKey, Note,
    NoteAnchor, NoteStyle, Provenance, ReferentialAction, Relationship, RelationshipKind, Rgba8,
    SortDirection, SourceCapabilities, SourceDescriptor, SourceIdentity,
};
use sqlly_diagram_model::extensions::ExtensionBag;
use sqlly_diagram_model::ids::{
    AreaId, ColumnId, ConstraintId, DiagramId, EntityId, IndexId, NoteId, RelationshipId, SchemaId,
    SourceId, TypeId,
};
use sqlly_diagram_model::view::{CameraState, PersonalView, ThemePreference, ViewFilters};
use std::collections::BTreeMap;

/// A diagram-shaped strategy: a few schemas, entities with columns, a
/// relationship, a custom type, an area, a note, layout state and one
/// extension namespace. Content need not satisfy validation — serde round
/// trips must hold for *any* structurally typed document.
fn arb_diagram() -> impl Strategy<Value = Diagram> {
    let id = prop::num::u128::ANY.prop_map(|n| DiagramId::from(uuid::Uuid::from_u128(n)));
    let dialect = prop::sample::select(Dialect::ALL.to_vec());
    let source_count = 0..3_usize;
    let entity_count = 1..5_usize;
    (
        id,
        dialect,
        prop::collection::vec("[a-z][a-z0-9_]{0,10}", 1..4),
        source_count,
        entity_count,
        prop::collection::vec(prop::num::u32::ANY, 0..4),
    )
        .prop_map(|(id, dialect, names, source_count, entity_count, ordinals)| {
            let mut diagram = Diagram::new(id, "Generated diagram", dialect);
            for n in 0..source_count {
                diagram.sources.insert(
                    SourceId::from(uuid::Uuid::from_u128(1000 + n as u128)),
                    SourceDescriptor {
                        engine: "postgres".to_string(),
                        catalog: format!("catalog_{n}"),
                        connection_ref: None,
                        snapshot_fingerprint: [n as u8; 32],
                        capabilities: SourceCapabilities::default(),
                    },
                );
            }
            let mut schema_ids = Vec::new();
            for (n, name) in names.iter().enumerate() {
                let schema_id = SchemaId::from(uuid::Uuid::from_u128(100 + n as u128));
                diagram.schemas.insert(
                    schema_id,
                    sqlly_diagram_model::Schema {
                        id: schema_id,
                        source: None,
                        name: name.clone(),
                        comment: None,
                        comparison: sqlly_diagram_model::NameComparison::from_dialect(dialect),
                    },
                );
                schema_ids.push(schema_id);
            }
            for n in 0..entity_count {
                let entity_id = EntityId::from(uuid::Uuid::from_u128(n as u128));
                let schema_id = schema_ids[n % schema_ids.len()];
                let mut entity = Entity {
                    id: entity_id,
                    schema: schema_id,
                    kind: match n % 4 {
                        0 => EntityKind::Table,
                        1 => EntityKind::View,
                        2 => EntityKind::MaterializedView,
                        _ => EntityKind::ExternalPlaceholder,
                    },
                    name: format!("entity_{n}_{}", names[n % names.len()]),
                    columns: Vec::new(),
                    column_data: BTreeMap::new(),
                    constraints: BTreeMap::new(),
                    indexes: BTreeMap::new(),
                    comment: Some("comment".to_string()),
                    definition: None,
                    source_identity: Some(SourceIdentity {
                        source: SourceId::from(uuid::Uuid::from_u128(1000)),
                        qualified_name: "public.entity".to_string(),
                        object_ref: None,
                        fingerprint: [7_u8; 32],
                    }),
                };
                for (k, ordinal) in ordinals.iter().enumerate() {
                    let column_id = ColumnId::from(uuid::Uuid::from_u128(10_000 + (n as u128) * 100 + k as u128));
                    entity.columns.push(column_id);
                    entity.column_data.insert(
                        column_id,
                        sqlly_diagram_model::Column {
                            id: column_id,
                            name: format!("col_{k}"),
                            ordinal: *ordinal,
                            normalized_type: "integer".to_string(),
                            raw_type: "int4".to_string(),
                            length: None,
                            precision: Some(10),
                            scale: Some(0),
                            nullable: k % 2 == 0,
                            default: if k % 3 == 0 { Some(DefaultExpr::Literal("0".to_string())) } else { None },
                            generation: if k == 0 { Some(GenerationKind::Identity) } else { None },
                            collation: None,
                            comment: None,
                        },
                    );
                }
                let constraint_id = ConstraintId::from(uuid::Uuid::from_u128(20_000 + n as u128));
                let pk_columns = entity.columns.clone();
                entity.constraints.insert(
                    constraint_id,
                    Constraint {
                        id: constraint_id,
                        kind: ConstraintKind::PrimaryKey,
                        columns: pk_columns,
                        name: Some(format!("pk_{n}")),
                        expression: None,
                        enforcement: EnforcementMeta::default(),
                    },
                );
                let index_id = IndexId::from(uuid::Uuid::from_u128(30_000 + n as u128));
                entity.indexes.insert(
                    index_id,
                    Index {
                        id: index_id,
                        name: format!("idx_{n}"),
                        method: Some("btree".to_string()),
                        keys: entity
                            .columns
                            .first()
                            .map(|column| vec![IndexKey {
                                column: Some(*column),
                                direction: Some(SortDirection::Desc),
                                expression: None,
                            }])
                            .unwrap_or_default(),
                        includes: Vec::new(),
                        predicate: None,
                        unique: true,
                        vendor_properties: BTreeMap::from([("fillfactor".to_string(), "90".to_string())]),
                    },
                );
                diagram
                    .layout
                    .positions
                    .insert(entity_id, Point::new(LogicalPx(n as i64 * 16), LogicalPx(-(n as i64))));
                diagram.layout.sizes.insert(entity_id, Size::new(LogicalPx(220 * 16), LogicalPx(140 * 16)));
                diagram.layout.display_modes.insert(entity_id, DisplayMode::Expanded);
                diagram.layout.entity_colors.insert(entity_id, Rgba8::new(n as u8, 0, 0, 255));
                diagram.layout.z_order.push(entity_id);
                diagram.entities.insert(entity_id, entity);
            }
            let first = *diagram.entities.keys().next().expect("at least one entity");
            let second = *diagram.entities.keys().nth(1).unwrap_or(&first);
            let relationship_id = RelationshipId::from(uuid::Uuid::from_u128(40_000));
            diagram.relationships.insert(
                relationship_id,
                Relationship {
                    id: relationship_id,
                    source_entity: first,
                    target_entity: second,
                    column_pairs: Vec::new(),
                    kind: RelationshipKind::Logical,
                    cardinality: Cardinality::OneToMany,
                    on_delete: Some(ReferentialAction::Cascade),
                    on_update: Some(ReferentialAction::NoAction),
                    provenance: Provenance::UserCreated,
                    constraint_name: None,
                },
            );
            diagram.layout.edge_waypoints.insert(
                relationship_id,
                vec![Point::new(LogicalPx(160), LogicalPx(-160))],
            );
            let custom_type_id = TypeId::from(uuid::Uuid::from_u128(50_000));
            diagram.custom_types.insert(
                custom_type_id,
                CustomType {
                    id: custom_type_id,
                    schema: schema_ids.first().copied(),
                    name: "mood".to_string(),
                    kind: CustomTypeKind::Enum,
                    definition: Some("('happy','unhappy')".to_string()),
                    dependencies: Vec::new(),
                },
            );
            let area_id = AreaId::from(uuid::Uuid::from_u128(60_000));
            diagram.areas.insert(
                area_id,
                sqlly_diagram_model::Area {
                    id: area_id,
                    parent: None,
                    name: "zone".to_string(),
                    color: Rgba8::NEUTRAL,
                    members: vec![first],
                    rect: sqlly_diagram_model::Rect::new(Point::ORIGIN, Size::new(LogicalPx(100 * 16), LogicalPx(80 * 16))),
                    collapsed: true,
                },
            );
            let note_id = NoteId::from(uuid::Uuid::from_u128(70_000));
            diagram.notes.insert(
                note_id,
                Note {
                    id: note_id,
                    text: "a note ✓ with unicode".to_string(),
                    anchor: Some(NoteAnchor::Entity(first)),
                    style: NoteStyle::default(),
                    rect: sqlly_diagram_model::Rect::new(Point::ORIGIN, Size::new(LogicalPx(120 * 16), LogicalPx(60 * 16))),
                },
            );
            diagram
                .extensions
                .insert("com.example", "state", serde_json::json!({"zoomLevel": 3, "tags": ["a", null, true, 1.25, "中文"]}))
                .expect("small value");
            diagram
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn diagrams_round_trip_through_json(diagram in arb_diagram()) {
        let json = to_json(&diagram);
        let back: Diagram = serde_json::from_str(&json).expect("deserialize");
        prop_assert_eq!(&back, &diagram);
        // The encoding is idempotent: re-serializing the parsed copy gives
        // the same bytes, and the canonical hash follows.
        prop_assert_eq!(to_json(&back), json);
        prop_assert_eq!(canonical_hash(&back), canonical_hash(&diagram));
    }

    #[test]
    fn extension_values_survive_verbatim(
        payload in prop::collection::vec(
            prop_oneof![
                Just(serde_json::Value::Null),
                any::<bool>().prop_map(serde_json::Value::Bool),
                prop::num::i64::ANY.prop_map(|v| serde_json::json!(v)),
                "[a-z ]{0,40}".prop_map(serde_json::Value::String),
                prop::collection::vec(0_i64..1000, 0..5).prop_map(|v| serde_json::json!(v)),
            ],
            0..4,
        ),
        key in "[a-z][a-z0-9_.-]{0,20}",
    ) {
        let mut bag = ExtensionBag::new();
        for (n, value) in payload.iter().enumerate() {
            bag.insert("com.example", &format!("{key}{n}"), value.clone())
                .or_else(|e| if matches!(e, sqlly_diagram_model::ExtensionError::TotalSizeExceeded { .. }) { Ok(None) } else { Err(e) })
                .expect("insert within limits");
        }
        let text = serde_json::to_string(&bag).expect("serialize");
        let back: ExtensionBag = serde_json::from_str(&text).expect("deserialize");
        prop_assert_eq!(&back, &bag);
        for (n, value) in payload.iter().enumerate() {
            prop_assert_eq!(bag.get("com.example", &format!("{key}{n}")), Some(value));
        }
    }

    #[test]
    fn personal_view_normalizes_unsafe_values(
        zoom in prop::option::of(prop::num::f64::ANY),
        panel_width in prop::num::i64::ANY,
    ) {
        let mut view = PersonalView::default_view();
        view.camera = CameraState { pan: Point::ORIGIN, zoom: zoom.unwrap_or(f64::NAN) };
        view.panel_widths.insert("inspector".to_string(), LogicalPx(panel_width));
        let normalized = view.normalized();
        prop_assert!(normalized.camera.is_valid());
        prop_assert!(normalized.panel_widths.values().all(|w| w.is_in_range() && w.0 >= 0));
    }
}

#[test]
fn unknown_enum_variants_are_rejected_loudly() {
    // The canonical JSON cannot smuggle an unknown display mode: it must
    // fail to deserialize, never silently default.
    let diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(1)),
        "d",
        Dialect::Postgres,
    );
    let entity_id = EntityId::from(uuid::Uuid::from_u128(2));
    let mut patched = serde_json::to_value(&diagram).expect("serialize");
    patched["layout"]["display_modes"]
        [serde_json::to_string(&entity_id).unwrap().trim_matches('"')] =
        serde_json::json!("holographic");
    let back: Result<Diagram, _> = serde_json::from_value(patched);
    assert!(
        back.is_err(),
        "unknown enum variants must be rejected at the boundary"
    );
}

#[test]
fn unknown_extension_namespaces_round_trip_verbatim() {
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(1)),
        "d",
        Dialect::Postgres,
    );
    diagram
        .extensions
        .insert(
            "com.third-party.tool",
            "secret_sauce",
            serde_json::json!({"deep": {"deeper": [1, 2, 3]}}),
        )
        .expect("small value");
    let json = to_json(&diagram);
    let back: Diagram = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(
        back.extensions.get("com.third-party.tool", "secret_sauce"),
        Some(&serde_json::json!({"deep": {"deeper": [1, 2, 3]}}))
    );
}

#[test]
fn view_filters_and_theme_round_trip() {
    let mut view = PersonalView::default_view();
    view.theme = ThemePreference::Dark;
    view.filters = ViewFilters {
        hidden_schemas: vec![SchemaId::from(uuid::Uuid::from_u128(1))],
        hidden_areas: vec![],
        hidden_entities: vec![EntityId::from(uuid::Uuid::from_u128(2))],
        hide_relationships: true,
    };
    view.camera = CameraState {
        pan: Point::new(LogicalPx(64), LogicalPx(-64)),
        zoom: 2.5,
    };
    let json = serde_json::to_string(&view).expect("serialize");
    let back: PersonalView = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(back, view);
    assert_eq!(back.theme, ThemePreference::Dark);
    assert_eq!(back.camera.zoom, 2.5);
}

#[test]
fn with_fresh_identity_remaps_all_ids_cleanly() {
    use sqlly_diagram_model::document::{
        Area, Cardinality, Column, Constraint, ConstraintKind, CustomType, CustomTypeKind,
        DisplayMode, EnforcementMeta, Entity, EntityKind, Index, IndexKey, Note, NoteAnchor,
        NoteStyle, Provenance, Relationship, RelationshipKind, Rgba8, Schema, SortDirection,
        SourceCapabilities, SourceDescriptor, SourceIdentity,
    };
    use sqlly_diagram_model::{
        AreaId, ColumnId, ConstraintId, IndexId, NameComparison, NoteId, Rect, RelationshipId,
        Size, SourceId, TypeId, validate,
    };
    use std::collections::BTreeMap;

    let id = |n: u128| uuid::Uuid::from_u128(0x1000 + n);
    let old_diagram_id = DiagramId::from(id(1));
    let old_source_id = SourceId::from(id(2));
    let old_schema_id = SchemaId::from(id(3));
    let old_e1 = EntityId::from(id(4));
    let old_e2 = EntityId::from(id(5));
    let old_c1 = ColumnId::from(id(6));
    let old_c2 = ColumnId::from(id(7));
    let old_c3 = ColumnId::from(id(8));
    let old_pk = ConstraintId::from(id(9));
    let old_fk = ConstraintId::from(id(10));
    let old_idx = IndexId::from(id(11));
    let old_rel = RelationshipId::from(id(12));
    let old_t1 = TypeId::from(id(13));
    let old_t2 = TypeId::from(id(14));
    let old_a1 = AreaId::from(id(15));
    let old_a2 = AreaId::from(id(16));
    let old_n1 = NoteId::from(id(17));
    let old_n2 = NoteId::from(id(18));

    let mut diagram = Diagram::new(old_diagram_id, "orig", Dialect::Postgres);
    diagram.sources.insert(
        old_source_id,
        SourceDescriptor {
            engine: "postgres".into(),
            catalog: "db".into(),
            connection_ref: None,
            snapshot_fingerprint: [1u8; 32],
            capabilities: SourceCapabilities::default(),
        },
    );
    diagram.schemas.insert(
        old_schema_id,
        Schema {
            id: old_schema_id,
            source: Some(old_source_id),
            name: "public".into(),
            comment: None,
            comparison: NameComparison::CaseSensitive,
        },
    );

    let col = |cid: ColumnId, name: &str, ordinal: u32| Column {
        id: cid,
        name: name.into(),
        ordinal,
        normalized_type: "integer".into(),
        raw_type: "int4".into(),
        length: None,
        precision: None,
        scale: None,
        nullable: false,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    };

    let mut e1 = Entity {
        id: old_e1,
        schema: old_schema_id,
        kind: EntityKind::Table,
        name: "customers".into(),
        columns: vec![old_c1],
        column_data: BTreeMap::from([(old_c1, col(old_c1, "id", 0))]),
        constraints: BTreeMap::from([(
            old_pk,
            Constraint {
                id: old_pk,
                kind: ConstraintKind::PrimaryKey,
                columns: vec![old_c1],
                name: Some("pk_customers".into()),
                expression: None,
                enforcement: EnforcementMeta::default(),
            },
        )]),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: Some(SourceIdentity {
            source: old_source_id,
            qualified_name: "public.customers".into(),
            object_ref: None,
            fingerprint: [2u8; 32],
        }),
    };
    let e2 = Entity {
        id: old_e2,
        schema: old_schema_id,
        kind: EntityKind::Table,
        name: "orders".into(),
        columns: vec![old_c2, old_c3],
        column_data: BTreeMap::from([
            (old_c2, col(old_c2, "id", 0)),
            (old_c3, col(old_c3, "customer_id", 1)),
        ]),
        constraints: BTreeMap::from([(
            old_fk,
            Constraint {
                id: old_fk,
                kind: ConstraintKind::ForeignKey {
                    ref_entity: old_e1,
                    ref_columns: vec![old_c1],
                    on_delete: None,
                    on_update: None,
                },
                columns: vec![old_c3],
                name: Some("fk_orders_customer".into()),
                expression: None,
                enforcement: EnforcementMeta::default(),
            },
        )]),
        indexes: BTreeMap::from([(
            old_idx,
            Index {
                id: old_idx,
                name: "idx_orders_customer".into(),
                method: Some("btree".into()),
                keys: vec![IndexKey {
                    column: Some(old_c3),
                    direction: Some(SortDirection::Asc),
                    expression: None,
                }],
                includes: vec![old_c2],
                predicate: None,
                unique: false,
                vendor_properties: BTreeMap::new(),
            },
        )]),
        comment: None,
        definition: None,
        source_identity: None,
    };
    let _ = &mut e1;
    diagram.entities.insert(old_e1, e1);
    diagram.entities.insert(old_e2, e2);
    diagram.relationships.insert(
        old_rel,
        Relationship {
            id: old_rel,
            source_entity: old_e2,
            target_entity: old_e1,
            column_pairs: vec![(old_c3, old_c1)],
            kind: RelationshipKind::ForeignKey,
            cardinality: Cardinality::ManyToOne,
            on_delete: None,
            on_update: None,
            provenance: Provenance::Imported {
                source: old_source_id,
                constraint: Some(old_fk),
            },
            constraint_name: Some("fk_orders_customer".into()),
        },
    );
    diagram.custom_types.insert(
        old_t1,
        CustomType {
            id: old_t1,
            schema: Some(old_schema_id),
            name: "base_t".into(),
            kind: CustomTypeKind::Domain,
            definition: Some("int".into()),
            dependencies: vec![],
        },
    );
    diagram.custom_types.insert(
        old_t2,
        CustomType {
            id: old_t2,
            schema: Some(old_schema_id),
            name: "comp_t".into(),
            kind: CustomTypeKind::Composite,
            definition: Some("x base_t".into()),
            dependencies: vec![old_t1],
        },
    );
    let rect = Rect::new(Point::ORIGIN, Size::new(LogicalPx(1600), LogicalPx(1600)));
    diagram.areas.insert(
        old_a1,
        Area {
            id: old_a1,
            parent: None,
            name: "outer".into(),
            color: Rgba8::NEUTRAL,
            members: vec![old_e1],
            rect,
            collapsed: false,
        },
    );
    diagram.areas.insert(
        old_a2,
        Area {
            id: old_a2,
            parent: Some(old_a1),
            name: "inner".into(),
            color: Rgba8::NEUTRAL,
            members: vec![old_e2],
            rect,
            collapsed: false,
        },
    );
    diagram.notes.insert(
        old_n1,
        Note {
            id: old_n1,
            text: "on entity".into(),
            anchor: Some(NoteAnchor::Entity(old_e1)),
            style: NoteStyle::default(),
            rect,
        },
    );
    diagram.notes.insert(
        old_n2,
        Note {
            id: old_n2,
            text: "on col".into(),
            anchor: Some(NoteAnchor::Column(old_e2, old_c3)),
            style: NoteStyle::default(),
            rect,
        },
    );
    diagram.layout.positions.insert(old_e1, Point::ORIGIN);
    diagram
        .layout
        .sizes
        .insert(old_e1, Size::new(LogicalPx(1600), LogicalPx(800)));
    diagram
        .layout
        .display_modes
        .insert(old_e1, DisplayMode::Expanded);
    diagram.layout.entity_colors.insert(old_e1, Rgba8::NEUTRAL);
    diagram
        .layout
        .edge_waypoints
        .insert(old_rel, vec![Point::new(LogicalPx(16), LogicalPx(32))]);
    diagram.layout.z_order = vec![old_e1, old_e2];

    assert!(
        validate(&diagram).is_empty(),
        "original must validate cleanly"
    );

    let new_diagram_id = DiagramId::from(uuid::Uuid::from_u128(0x9999));
    let fresh = diagram.with_fresh_identity(new_diagram_id, uuid::Uuid::NAMESPACE_OID);
    let diagnostics = validate(&fresh);
    assert!(
        diagnostics.is_empty(),
        "fresh clone must have zero validation diagnostics, got: {diagnostics:?}"
    );

    let fresh_json = to_json(&fresh);
    for n in 1..=18u128 {
        let old_str = id(n).hyphenated().to_string();
        assert!(
            !fresh_json.contains(&old_str),
            "old UUID {old_str} leaked into cloned diagram"
        );
    }
}

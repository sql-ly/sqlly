//! Canonical serialization and hash determinism (Spec §14: proptest
//! "canonical hash determinism across BTreeMap insertion orders").

use proptest::prelude::*;
use sqlly_diagram_model::canonical::{canonical_hash, canonical_hash_hex, to_json};
use sqlly_diagram_model::coords::{LogicalPx, Point, Size};
use sqlly_diagram_model::dialect::Dialect;
use sqlly_diagram_model::document::{Diagram, DiagramLayout, Entity};
use sqlly_diagram_model::extensions::ExtensionBag;
use sqlly_diagram_model::ids::{DiagramId, EntityId};
use std::collections::BTreeMap;

/// Builds a diagram by inserting generated entities into the maps in the
/// given iteration order — proving the canonical encoding depends only on
/// the final content, never on construction order.
fn diagram_from_entities(
    id: DiagramId,
    dialect: Dialect,
    entities: &[(EntityId, Entity)],
    z_order: &[EntityId],
) -> Diagram {
    let mut diagram = Diagram::new(id, "Order determinism", dialect);
    for (entity_id, entity) in entities {
        diagram.entities.insert(*entity_id, entity.clone());
        diagram
            .layout
            .positions
            .insert(*entity_id, Point::new(LogicalPx(16), LogicalPx(32)));
        diagram
            .layout
            .sizes
            .insert(*entity_id, Size::new(LogicalPx(220), LogicalPx(140)));
    }
    diagram.layout = DiagramLayout {
        z_order: z_order.to_vec(),
        ..diagram.layout
    };
    diagram
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn canonical_hash_ignores_insertion_order(
        ids in prop::collection::vec(0_u128..=u64::MAX as u128, 1..12),
        names in prop::collection::vec("[a-zA-Z_][a-zA-Z0-9_]{0,20}", 1..12),
        dialect in prop::sample::select(Dialect::ALL.to_vec()),
        reverse in proptest::bool::ANY,
    ) {
        let count = ids.len().min(names.len());
        let entities: Vec<(EntityId, Entity)> = (0..count)
            .map(|i| {
                let entity_id = EntityId::from(uuid::Uuid::from_u128(ids[i]));
                let mut entity = Entity {
                    id: entity_id,
                    schema: sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(1)),
                    kind: sqlly_diagram_model::EntityKind::Table,
                    name: names[i].clone(),
                    columns: Vec::new(),
                    column_data: BTreeMap::new(),
                    constraints: BTreeMap::new(),
                    indexes: BTreeMap::new(),
                    comment: None,
                    definition: None,
                    source_identity: None,
                };
                // Give every entity one column so the interiors vary too.
                let column = sqlly_diagram_model::Column {
                    id: sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(ids[i].wrapping_mul(3))),
                    name: format!("col_{}", names[i]),
                    ordinal: 0,
                    normalized_type: "integer".to_string(),
                    raw_type: "integer".to_string(),
                    length: None,
                    precision: None,
                    scale: None,
                    nullable: false,
                    default: None,
                    generation: None,
                    collation: None,
                    comment: None,
                };
                let real_column_id = column.id;
                entity.columns.push(real_column_id);
                entity.column_data.insert(real_column_id, column);
                (entity_id, entity)
            })
            .collect();
        let z_order: Vec<EntityId> = entities.iter().map(|(id, _)| *id).collect();

        let forward = diagram_from_entities(
            DiagramId::from(uuid::Uuid::from_u128(0x_d1a6)),
            dialect,
            &entities,
            &z_order,
        );
        let mut backward_entities = entities.clone();
        if reverse {
            backward_entities.reverse();
        }
        let backward = diagram_from_entities(
            DiagramId::from(uuid::Uuid::from_u128(0x_d1a6)),
            dialect,
            &backward_entities,
            &z_order,
        );

        prop_assert_eq!(to_json(&forward), to_json(&backward));
        prop_assert_eq!(canonical_hash(&forward), canonical_hash(&backward));
        prop_assert_eq!(canonical_hash_hex(&forward), canonical_hash_hex(&backward));
    }

    #[test]
    fn hash_is_stable_across_repeated_calls(
        id in 0_u128..u64::MAX as u128,
        name in "[a-z]{1,15}",
    ) {
        let mut diagram = Diagram::new(DiagramId::from(uuid::Uuid::from_u128(id)), name, Dialect::Postgres);
        diagram.extensions.insert(
            "com.example",
            "key",
            serde_json::json!({"nested": [1, 2, {"deep": true}]}),
        ).expect("small value");
        let first = canonical_hash(&diagram);
        let second = canonical_hash(&diagram);
        prop_assert_eq!(first, second);
    }
}

#[test]
fn canonical_json_carries_explicit_defaults_and_sorted_extensions() {
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(1)),
        "d",
        Dialect::Postgres,
    );
    diagram.schemas.insert(
        sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(2)),
        sqlly_diagram_model::Schema {
            id: sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(2)),
            source: None,
            name: "public".to_string(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::CaseSensitive,
        },
    );
    diagram
        .extensions
        .insert("z.vendor", "second", serde_json::json!(1))
        .expect("small");
    diagram
        .extensions
        .insert("a.vendor", "first", serde_json::json!({"b": null}))
        .expect("small");

    let json = to_json(&diagram);
    // Field order is declaration order; extension namespaces sort by name.
    let expected_order = [
        r#""id""#,
        r#""format_version""#,
        r#""name""#,
        r#""dialect""#,
        r#""sources""#,
        r#""schemas""#,
        r#""entities""#,
        r#""relationships""#,
        r#""custom_types""#,
        r#""areas""#,
        r#""notes""#,
        r#""layout""#,
        r#""extensions""#,
    ];
    let mut last = 0;
    for field in expected_order {
        let at = json
            .find(field)
            .unwrap_or_else(|| panic!("{field} missing from {json}"));
        assert!(at > last, "{field} out of order in {json}");
        last = at;
    }
    assert!(json.contains(r#""a.vendor""#), "namespaces sorted: {json}");
    assert!(json.find(r#""a.vendor""#).unwrap() < json.find(r#""z.vendor""#).unwrap());
    assert!(
        json.contains(r#""comment":null"#),
        "absent fields are explicit nulls: {json}"
    );
}

#[test]
fn empty_extension_bag_serializes_as_an_empty_object() {
    let diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(1)),
        "d",
        Dialect::Sqlite,
    );
    assert_eq!(diagram.extensions, ExtensionBag::new());
    assert!(to_json(&diagram).contains(r#""extensions":{}"#));
}

#[test]
fn coordinates_serialize_as_decimal_strings_in_the_canonical_form() {
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(1)),
        "d",
        Dialect::Postgres,
    );
    let entity = EntityId::from(uuid::Uuid::from_u128(2));
    diagram
        .layout
        .positions
        .insert(entity, Point::from_f64s(13.4375, -2.0).expect("in range"));
    assert!(to_json(&diagram).contains(r#""x":"13.4375""#));
}

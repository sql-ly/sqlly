//! Tests for the `.sqllydiagram.json` interchange file (Spec §11):
//! pretty-format stability, explicit-null/absent tolerance, strict
//! rejection rules and golden files.

use std::collections::BTreeMap;

use sqlly_diagram_io::IoError;
use sqlly_diagram_io::json::{from_pretty_json, to_pretty_json};
use sqlly_diagram_model::{
    Column, Diagram, DiagramId, Dialect, Entity, EntityKind, LogicalPx, Point, Size, canonical_hash,
};

/// A compact diagram: one schema, one entity with two columns, one null
/// comment (so explicit-null writing is observable) and one extension.
fn sample_diagram() -> Diagram {
    let mut diagram = Diagram::new(
        DiagramId::from(uuid::Uuid::from_u128(0xA100)),
        "json interchange <sample>",
        Dialect::Postgres,
    );
    let schema_id = sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(0xB200));
    diagram.schemas.insert(
        schema_id,
        sqlly_diagram_model::Schema {
            id: schema_id,
            source: None,
            name: "public".to_string(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::CaseInsensitive,
        },
    );
    let entity_id = sqlly_diagram_model::EntityId::from(uuid::Uuid::from_u128(0xC300));
    let col_a = sqlly_diagram_model::ColumnId::from(uuid::Uuid::from_u128(0xC400));
    let mut entity = Entity {
        id: entity_id,
        schema: schema_id,
        kind: EntityKind::Table,
        name: "users".to_string(),
        columns: vec![col_a],
        column_data: BTreeMap::new(),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    };
    entity.column_data.insert(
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
    diagram.entities.insert(entity_id, entity);
    diagram.layout.positions.insert(
        entity_id,
        Point {
            x: LogicalPx(100 * 16 + 8), // 100.5 px: fractional fixed point
            y: LogicalPx(50 * 16),
        },
    );
    diagram.layout.sizes.insert(
        entity_id,
        Size {
            w: LogicalPx(180 * 16),
            h: LogicalPx(72 * 16),
        },
    );
    diagram
        .extensions
        .insert("com.example", "kept", serde_json::json!(true))
        .expect("extension entry is valid");
    diagram
}

/// Removes every `"key": null` entry from every object in the value tree —
/// the "hand-edited file" shape where optional fields are simply absent.
fn strip_nulls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(strip_nulls);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_nulls),
        _ => {}
    }
}

#[test]
fn pretty_format_is_two_space_lf_and_deterministic() {
    let text = to_pretty_json(&sample_diagram());

    assert!(text.starts_with("{\n  \""), "two-space indent at the top");
    assert!(text.ends_with("\n}\n"), "exactly one trailing newline");
    assert!(!text.contains('\r'), "LF line endings only");
    assert_eq!(
        text,
        to_pretty_json(&sample_diagram()),
        "byte-stable output"
    );
}

#[test]
fn round_trips_through_the_pretty_form() {
    let diagram = sample_diagram();
    let text = to_pretty_json(&diagram);
    let reloaded = from_pretty_json(&text).unwrap();
    assert_eq!(reloaded, diagram);
    assert_eq!(canonical_hash(&reloaded), canonical_hash(&diagram));
    // Reproducing the text from the reloaded diagram is byte-identical.
    assert_eq!(to_pretty_json(&reloaded), text);
}

#[test]
fn accepts_the_compact_canonical_form() {
    let diagram = sample_diagram();
    let compact = sqlly_diagram_model::canonical::to_json(&diagram);
    let reloaded = from_pretty_json(&compact).unwrap();
    assert_eq!(reloaded, diagram);
}

#[test]
fn writes_explicit_nulls_and_decimal_string_coordinates() {
    let text = to_pretty_json(&sample_diagram());

    // Optional fields the sample leaves unset are explicit nulls...
    assert!(
        text.contains("\"comment\": null"),
        "explicit null for Option fields"
    );
    // ...and fixed-point coordinates are exact decimal strings, fractional
    // values included (100.5 px = 1608 fixed-point units).
    assert!(
        text.contains("\"x\": \"100.5\""),
        "coordinate as decimal string"
    );
}

#[test]
fn absent_optional_fields_load_as_null() {
    let diagram = sample_diagram();
    let mut value: serde_json::Value = serde_json::from_str(&to_pretty_json(&diagram)).unwrap();
    strip_nulls(&mut value);
    let stripped = serde_json::to_string_pretty(&value).unwrap() + "\n";

    assert!(
        !stripped.contains(": null"),
        "fixture must have removed every null"
    );
    let reloaded = from_pretty_json(&stripped).unwrap();
    assert_eq!(reloaded, diagram, "absent Option fields load as None");
}

#[test]
fn rejects_unknown_top_level_fields() {
    let diagram = sample_diagram();
    let mut value: serde_json::Value = serde_json::from_str(&to_pretty_json(&diagram)).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .insert("mystery_field".to_string(), serde_json::json!(1));
    let text = serde_json::to_string_pretty(&value).unwrap();

    match from_pretty_json(&text) {
        Err(IoError::UnknownTopLevelField { field }) => assert_eq!(field, "mystery_field"),
        other => panic!("expected UnknownTopLevelField, got {other:?}"),
    }
}

#[test]
fn rejects_wrong_format_versions() {
    let diagram = sample_diagram();

    let bump = |version: serde_json::Value| {
        let mut value: serde_json::Value = serde_json::from_str(&to_pretty_json(&diagram)).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("format_version".to_string(), version);
        serde_json::to_string_pretty(&value).unwrap()
    };

    match from_pretty_json(&bump(serde_json::json!(2))) {
        Err(IoError::UnsupportedFormatVersion { found, supported }) => {
            assert_eq!(found, 2);
            assert_eq!(supported, sqlly_diagram_model::FORMAT_VERSION);
        }
        other => panic!("expected UnsupportedFormatVersion, got {other:?}"),
    }
    match from_pretty_json(&bump(serde_json::json!(4_294_967_296_u64))) {
        Err(IoError::UnsupportedFormatVersion { .. }) => {}
        other => panic!("expected UnsupportedFormatVersion for 2^32, got {other:?}"),
    }
    match from_pretty_json(&bump(serde_json::json!("1"))) {
        Err(IoError::JsonSemantic { path, .. }) => assert_eq!(path, "format_version"),
        other => panic!("expected JsonSemantic for a string version, got {other:?}"),
    }

    let missing = to_pretty_json(&diagram)
        .lines()
        .filter(|line| !line.contains("\"format_version\""))
        .collect::<Vec<_>>()
        .join("\n");
    match from_pretty_json(&missing) {
        Err(IoError::JsonSemantic { path, message }) => {
            assert_eq!(path, "format_version");
            assert!(message.contains("absent"));
        }
        other => panic!("expected JsonSemantic for a missing version, got {other:?}"),
    }
}

#[test]
fn numeric_coordinates_are_tolerated_on_load() {
    // The model's serde deliberately accepts JSON numbers for coordinates
    // (JS interop; quantized onto the 1/16 px grid). Strictness applies to
    // structure, not to this documented tolerance — and 100.5 is exactly on
    // the grid, so the reloaded document keeps the canonical hash. The
    // canonical writer itself still emits decimal strings only.
    let diagram = sample_diagram();
    let text = to_pretty_json(&diagram);
    let as_number = text.replace("\"x\": \"100.5\"", "\"x\": 100.5");
    assert_ne!(
        as_number, text,
        "fixture must have rewritten the coordinate"
    );
    let reloaded = from_pretty_json(&as_number).unwrap();
    assert_eq!(canonical_hash(&reloaded), canonical_hash(&diagram));
}

#[test]
fn syntax_errors_carry_line_and_column() {
    match from_pretty_json("{\n  \"id\":") {
        Err(IoError::JsonSyntax { line, column, .. }) => {
            assert_eq!(line, 2, "error is on the second line");
            assert!(column > 0, "column is 1-based");
        }
        other => panic!("expected JsonSyntax, got {other:?}"),
    }
}

#[test]
fn rejects_non_object_documents() {
    match from_pretty_json("[]") {
        Err(IoError::JsonNotAnObject { found }) => assert_eq!(found, "an array"),
        other => panic!("expected JsonNotAnObject, got {other:?}"),
    }
    match from_pretty_json("null") {
        Err(IoError::JsonNotAnObject { found }) => assert_eq!(found, "null"),
        other => panic!("expected JsonNotAnObject, got {other:?}"),
    }
}

#[test]
fn pretty_json_golden() {
    let text = to_pretty_json(&sample_diagram());
    let golden = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/interchange_sample.json");
    assert!(
        sqlly_testkit::golden::GoldenTest::compare(&text, &golden).unwrap(),
        "interchange JSON changed; diff tests/golden/interchange_sample.json"
    );
}

#[test]
fn strips_connection_ref_on_portable_json_export() {
    let mut diagram = sample_diagram();
    let source_id = sqlly_diagram_model::SourceId::from(uuid::Uuid::from_u128(0x5000));
    diagram.sources.insert(
        source_id,
        sqlly_diagram_model::SourceDescriptor {
            engine: "postgres".to_string(),
            catalog: "analytics".to_string(),
            connection_ref: Some("local-connection-ref-42".to_string()),
            snapshot_fingerprint: [0x11; 32],
            capabilities: sqlly_diagram_model::SourceCapabilities::default(),
        },
    );

    let text = to_pretty_json(&diagram);
    assert!(
        !text.contains("local-connection-ref-42"),
        "connection_ref must not appear in portable JSON"
    );
    let reloaded = from_pretty_json(&text).unwrap();
    assert_eq!(reloaded.sources[&source_id].connection_ref, None);
    assert_eq!(reloaded.sources[&source_id].catalog, "analytics");
}

#[test]
fn enforces_json_input_size_cap() {
    let text = to_pretty_json(&sample_diagram());
    match sqlly_diagram_io::json::from_pretty_json_with_limit(&text, 64) {
        Err(IoError::PayloadTooLarge { len, max }) => {
            assert_eq!(len, text.len() as u64);
            assert_eq!(max, 64);
        }
        other => panic!("expected PayloadTooLarge, got {other:?}"),
    }
}

#[test]
fn rejects_model_invalid_json_documents() {
    let mut invalid = sample_diagram();
    let bogus_schema = sqlly_diagram_model::SchemaId::from(uuid::Uuid::from_u128(0x9999));
    invalid.entities.values_mut().next().unwrap().schema = bogus_schema;
    let text = to_pretty_json(&invalid);
    assert!(matches!(
        from_pretty_json(&text),
        Err(IoError::ModelValidation { count, .. }) if count >= 1
    ));
}

#[test]
fn sequential_migrations_and_future_major_rejection() {
    use sqlly_diagram_io::migrations::{
        MigrationRegistry, MigrationStep, inspect_future_document, migrate_document_value,
        migrate_document_value_with_registry,
    };

    let diagram = sample_diagram();
    let base_value: serde_json::Value = serde_json::from_str(&to_pretty_json(&diagram)).unwrap();

    // Same version is a no-op with no backup required.
    let noop = migrate_document_value(1, 1, base_value.clone()).unwrap();
    assert!(!noop.migrated);
    assert!(!noop.backup_required);
    assert!(noop.steps_applied.is_empty());

    // Future major is rejected explicitly, and inspect_future_document provides read-only preview.
    let mut future_val = base_value.clone();
    future_val["format_version"] = serde_json::json!(2);
    assert!(matches!(
        migrate_document_value(2, 1, future_val.clone()),
        Err(IoError::UnsupportedFormatVersion {
            found: 2,
            supported: 1
        })
    ));
    let preview = inspect_future_document(&future_val).expect("future preview");
    assert_eq!(preview.format_version, 2);
    assert_eq!(preview.name.as_deref(), Some("json interchange <sample>"));
    assert!(preview.read_only);

    // Sequential multi-step migration v1 -> v2 -> v3 via registry.
    let mut registry = MigrationRegistry::new();
    registry
        .register(MigrationStep {
            from_version: 1,
            to_version: 2,
            description: "v1 to v2: rename diagram marker",
            apply: |mut v| {
                v["name"] = serde_json::json!(format!("{}-v2", v["name"].as_str().unwrap_or("")));
                Ok(v)
            },
        })
        .unwrap();
    registry
        .register(MigrationStep {
            from_version: 2,
            to_version: 3,
            description: "v2 to v3: append v3 suffix",
            apply: |mut v| {
                v["name"] = serde_json::json!(format!("{}-v3", v["name"].as_str().unwrap_or("")));
                Ok(v)
            },
        })
        .unwrap();

    let migrated =
        migrate_document_value_with_registry(&registry, 1, 3, base_value.clone()).unwrap();
    assert!(migrated.migrated);
    assert!(migrated.backup_required);
    assert!(migrated.read_only_recommended);
    assert_eq!(migrated.original_version, 1);
    assert_eq!(migrated.target_version, 3);
    assert_eq!(migrated.steps_applied.len(), 2);
    assert_eq!(migrated.value["format_version"], 3);
    assert_eq!(migrated.value["name"], "json interchange <sample>-v2-v3");

    // Wired end-to-end through json::from_pretty_json_with_migrations (synthetic v0 -> v1).
    let mut v0_registry = MigrationRegistry::new();
    v0_registry
        .register(MigrationStep {
            from_version: 0,
            to_version: 1,
            description: "upgrade legacy v0 document to v1",
            apply: |mut v| {
                if v.get("notes").is_none() {
                    v["notes"] = serde_json::json!({});
                }
                Ok(v)
            },
        })
        .unwrap();
    let mut v0_value = base_value;
    v0_value["format_version"] = serde_json::json!(0);
    let v0_text = serde_json::to_string_pretty(&v0_value).unwrap();
    let (decoded, outcome) = sqlly_diagram_io::json::from_pretty_json_with_migrations(
        &v0_text,
        sqlly_diagram_io::json::MAX_JSON_BYTES,
        &v0_registry,
    )
    .unwrap();
    assert_eq!(decoded, diagram);
    assert!(outcome.migrated);
    assert!(outcome.backup_required);
    assert_eq!(outcome.original_version, 0);
    assert_eq!(outcome.target_version, 1);
}

use std::collections::HashMap;

use super::*;
use crate::model::VectorColumn;

#[test]
fn exports_schema_across_all_supported_formats() {
    let schema = build_arrow_schema(&[
        ColumnSpec::new("doc_id", ColumnTypeSpec::Utf8, false),
        ColumnSpec::new(
            "embedding",
            ColumnTypeSpec::FixedFloat32Vector { dimensions: 4 },
            false,
        ),
    ])
    .unwrap();
    let meta = SchemaMetadata {
        table: "chunks".to_owned(),
        resolved_version: 3,
        arrow_schema: schema,
        vector_candidates: vec![VectorColumn {
            path: "embedding".to_owned(),
            dimensions: 4,
            element_type: DataType::Float32,
            nullable: false,
            metadata: HashMap::new(),
        }],
    };

    let arrow = export_schema_code(&meta, SchemaExportFormat::ArrowText);
    assert!(arrow.contains("doc_id"));
    assert!(arrow.contains("FixedSizeList"));

    let json = export_schema_code(&meta, SchemaExportFormat::JsonSchema);
    assert!(json.contains("\"resolved_version\": 3"));
    assert!(json.contains("\"dimensions\": 4"));

    let py = export_schema_code(&meta, SchemaExportFormat::PythonLanceDb);
    assert!(py.contains("pa.list_(pa.float32(), 4)"));
    assert!(py.contains("db.create_table(\"chunks\""));

    let rust = export_schema_code(&meta, SchemaExportFormat::RustLanceDb);
    assert!(rust.contains("create_empty_table(\"chunks\""));
}

/// Pinned before the hand-rolled SHA-256 was replaced by `sha2`.
#[test]
fn catalog_token_matches_digest_pinned_before_the_sha2_switch() {
    let hash = catalog_operation_hash(
        BackendKind::EmbeddedLanceDb,
        std::path::Path::new("/pinned/db"),
        Some(3),
        &CatalogIntent::DropTable {
            table: "t".to_owned(),
        },
    );
    assert_eq!(
        hash,
        "1c2e0e908de7c0e4f3ac75fec0c10bfba5766d8b2154ed3839fbfebb5c022ad9"
    );
}

#[test]
fn rejects_empty_or_duplicate_column_specs() {
    assert!(build_arrow_schema(&[]).is_err());
    assert!(
        build_table_schema(&[], &BTreeMap::new())
            .unwrap()
            .fields()
            .is_empty()
    );
    assert!(
        build_arrow_schema(&[
            ColumnSpec::new("id", ColumnTypeSpec::Utf8, false),
            ColumnSpec::new("id", ColumnTypeSpec::Int64, true),
        ])
        .is_err()
    );
    assert!(
        build_arrow_schema(&[ColumnSpec::new(
            "vec",
            ColumnTypeSpec::FixedFloat32Vector { dimensions: 0 },
            false,
        )])
        .is_err()
    );
}

#[test]
fn schema_export_escapes_timezones_and_maps_extended_arrow_types() {
    let schema = Arc::new(Schema::new(vec![
        Field::new(
            "ts",
            DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC\"\\n".into())),
            true,
        ),
        Field::new(
            "ts_naive",
            DataType::Timestamp(TimeUnit::Second, None),
            false,
        ),
        Field::new("day", DataType::Date32, true),
        Field::new("dec", DataType::Decimal128(18, 4), false),
        Field::new("small", DataType::Int16, true),
        Field::new("blob", DataType::LargeBinary, true),
    ]));
    let meta = SchemaMetadata {
        table: "events".to_owned(),
        resolved_version: 1,
        arrow_schema: schema,
        vector_candidates: Vec::new(),
    };
    let py = export_schema_code(&meta, SchemaExportFormat::PythonLanceDb);
    assert!(py.contains(r#"pa.timestamp("ns", tz="UTC\"\\n")"#), "{py}");
    assert!(py.contains(r#"pa.timestamp("s")"#), "{py}");
    assert!(py.contains("pa.date32()"), "{py}");
    assert!(py.contains("pa.decimal128(18, 4)"), "{py}");
    assert!(!py.contains("exported as string"), "{py}");

    let rust = export_schema_code(&meta, SchemaExportFormat::RustLanceDb);
    assert!(rust.contains("DataType::Date32"), "{rust}");
    assert!(rust.contains("DataType::Decimal128(18, 4)"), "{rust}");
    assert!(rust.contains("DataType::Int16"), "{rust}");
    assert!(rust.contains("DataType::LargeBinary"), "{rust}");
    assert!(rust.contains("TimeUnit::Nanosecond"), "{rust}");
}

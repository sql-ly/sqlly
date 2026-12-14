//! Smart-query interchange tests (Spec §2 F03): read-only catalog queries per
//! dialect, native envelope & flat metadata JSON import, version checks, size
//! bounds, and malformed/unknown-field diagnostics.

use sqlly_diagram_io::sql::{DiagnosticSeverity, SeededIds};
use sqlly_diagram_io::{
    IoError, MAX_SMART_QUERY_BYTES, SMART_QUERY_FORMAT_VERSION, import_smart_query_json,
    import_smart_query_json_with_ids, smart_query_sql,
};
use sqlly_diagram_model::{
    ConstraintKind, CustomTypeKind, DiagramId, Dialect, EntityKind, ReferentialAction,
};

#[test]
fn smart_query_sql_covers_all_dialects_and_is_read_only() {
    let forbidden_tokens = [
        "INSERT ",
        "UPDATE ",
        "DELETE ",
        "DROP ",
        "CREATE ",
        "ALTER ",
        "TRUNCATE ",
        "GRANT ",
        "REVOKE ",
        "EXEC ",
    ];

    for dialect in Dialect::ALL {
        let sql = smart_query_sql(dialect)
            .unwrap_or_else(|| panic!("missing smart_query_sql for {dialect:?}"));
        let upper = sql.trim().to_ascii_uppercase();
        assert!(
            upper.starts_with("SELECT") || upper.starts_with("WITH"),
            "{dialect:?} query must start with SELECT or WITH"
        );
        for token in forbidden_tokens {
            assert!(
                !upper.contains(token),
                "{dialect:?} query must be strictly read-only, found `{token}`"
            );
        }
    }
}

#[test]
fn imports_native_versioned_envelope_with_all_object_kinds() {
    let payload = r#"{
  "format_version": 1,
  "dialect": "postgres",
  "database": "shop",
  "tables": [
    { "schema": "public", "name": "users", "kind": "BASE TABLE", "comment": "Account holders" },
    { "schema": "public", "name": "orders", "kind": "BASE TABLE" }
  ],
  "columns": [
    { "schema": "public", "table": "users", "name": "id", "ordinal": 1, "data_type": "bigint", "nullable": false, "identity": true },
    { "schema": "public", "table": "users", "name": "email", "ordinal": 2, "data_type": "varchar(255)", "nullable": false, "unique": true },
    { "schema": "public", "table": "orders", "name": "id", "ordinal": 1, "data_type": "bigint", "nullable": false },
    { "schema": "public", "table": "orders", "name": "user_id", "ordinal": 2, "data_type": "bigint", "nullable": false },
    { "schema": "public", "table": "orders", "name": "total", "ordinal": 3, "data_type": "numeric(12,2)", "nullable": false, "default": "0" }
  ],
  "primary_keys": [
    { "schema": "public", "table": "users", "name": "users_pkey", "column": "id" },
    { "schema": "public", "table": "orders", "name": "orders_pkey", "column": "id" }
  ],
  "foreign_keys": [
    {
      "name": "orders_user_fk",
      "source_schema": "public", "source_table": "orders", "source_column": "user_id",
      "target_schema": "public", "target_table": "users", "target_column": "id",
      "on_delete": "CASCADE", "on_update": "NO ACTION"
    }
  ],
  "indexes": [
    { "schema": "public", "table": "orders", "name": "idx_orders_user", "column": "user_id", "unique": false, "method": "btree" }
  ],
  "views": [
    { "schema": "public", "name": "recent_orders", "definition": "SELECT id FROM orders", "materialized": true }
  ],
  "enums": [
    { "schema": "public", "name": "order_status", "values": ["draft", "paid", "shipped"] }
  ]
}"#;

    let mut ids = SeededIds::new(uuid::Uuid::from_u128(0x5001));
    let res = import_smart_query_json_with_ids(
        payload,
        Dialect::Postgres,
        DiagramId::from(uuid::Uuid::from_u128(0x5002)),
        "Fallback",
        &mut ids,
    )
    .expect("valid native envelope");

    assert_eq!(res.detected_version, Some(SMART_QUERY_FORMAT_VERSION));
    assert!(
        res.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        res.diagnostics
    );
    assert_eq!(res.diagram.name, "shop");
    assert_eq!(res.diagram.entities.len(), 3);
    assert_eq!(res.diagram.relationships.len(), 1);
    assert_eq!(res.diagram.custom_types.len(), 1);

    // Portable source descriptor never carries a connection_ref.
    assert_eq!(res.diagram.sources.len(), 1);
    let src = res.diagram.sources.values().next().expect("source");
    assert!(src.connection_ref.is_none());

    let orders = res
        .diagram
        .entities
        .values()
        .find(|e| e.name == "orders")
        .expect("orders");
    assert_eq!(orders.columns.len(), 3);
    assert_eq!(orders.indexes.len(), 1);
    assert!(
        orders
            .constraints
            .values()
            .any(|c| matches!(c.kind, ConstraintKind::PrimaryKey))
    );
    assert!(orders.constraints.values().any(|c| matches!(
        c.kind,
        ConstraintKind::ForeignKey {
            on_delete: Some(ReferentialAction::Cascade),
            on_update: Some(ReferentialAction::NoAction),
            ..
        }
    )));

    let view = res
        .diagram
        .entities
        .values()
        .find(|e| e.name == "recent_orders")
        .expect("view");
    assert_eq!(view.kind, EntityKind::MaterializedView);

    let enum_ty = res.diagram.custom_types.values().next().expect("enum");
    assert_eq!(enum_ty.name, "order_status");
    assert_eq!(enum_ty.kind, CustomTypeKind::Enum);
    assert_eq!(
        enum_ty.definition.as_deref(),
        Some("AS ENUM ('draft', 'paid', 'shipped')")
    );
}

#[test]
fn imports_flat_unversioned_and_nested_table_column_shapes() {
    let flat = r#"{
  "tables": [
    {
      "table_name": "authors",
      "columns": [
        { "column_name": "id", "data_type": "int", "is_nullable": "NO", "is_primary_key": true },
        { "column_name": "name", "data_type": "varchar(100)", "is_nullable": "NO" }
      ]
    },
    {
      "table_name": "books",
      "columns": [
        { "column_name": "id", "data_type": "int", "is_nullable": "NO", "is_primary_key": true },
        { "column_name": "author_id", "data_type": "int", "is_nullable": "NO" }
      ]
    }
  ],
  "fk_info": [
    {
      "fk_name": "fk_books_author",
      "fk_table": "books",
      "fk_column": "author_id",
      "reference_table": "authors",
      "reference_column": "id"
    }
  ]
}"#;

    let res = import_smart_query_json(flat, Dialect::MySql).expect("flat import");
    assert_eq!(res.detected_version, None);
    assert!(res.diagnostics.is_empty());
    assert_eq!(res.diagram.entities.len(), 2);
    assert_eq!(res.diagram.relationships.len(), 1);
}

#[test]
fn rejects_unsupported_format_version_and_oversized_input() {
    let future = r#"{ "format_version": 99, "tables": [] }"#;
    let err = import_smart_query_json(future, Dialect::Postgres).expect_err("future version");
    assert!(matches!(
        err,
        IoError::UnsupportedFormatVersion {
            found: 99,
            supported: SMART_QUERY_FORMAT_VERSION
        }
    ));

    let zero = r#"{ "format_version": 0, "tables": [] }"#;
    let err = import_smart_query_json(zero, Dialect::Postgres).expect_err("version 0");
    assert!(matches!(
        err,
        IoError::UnsupportedFormatVersion { found: 0, .. }
    ));

    let huge = " ".repeat(MAX_SMART_QUERY_BYTES + 1);
    let err = import_smart_query_json(&huge, Dialect::Postgres).expect_err("oversized");
    assert!(matches!(err, IoError::PayloadTooLarge { .. }));
}

#[test]
fn reports_unknown_fields_malformed_entries_and_unresolved_fks_as_diagnostics() {
    let messy = r#"{
  "format_version": 1,
  "extra_unknown_key": true,
  "tables": [
    "not_an_object",
    { "name": "valid_tbl" }
  ],
  "columns": [
    { "table": "valid_tbl", "name": "id", "data_type": "integer", "nullable": false }
  ],
  "foreign_keys": [
    {
      "source_table": "valid_tbl", "source_column": "id",
      "target_table": "missing_tbl", "target_column": "id"
    }
  ]
}"#;

    let res = import_smart_query_json(messy, Dialect::Sqlite).expect("tolerant import");
    assert_eq!(res.diagram.entities.len(), 1);
    assert!(res.diagnostics.iter().any(
        |d| d.code == "smart_query_unknown_field" && d.severity == DiagnosticSeverity::Warning
    ));
    assert!(
        res.diagnostics
            .iter()
            .any(|d| d.code == "smart_query_malformed_entry"
                && d.severity == DiagnosticSeverity::Warning)
    );
    assert!(res.diagnostics.iter().any(
        |d| d.code == "smart_query_unresolved_fk" && d.severity == DiagnosticSeverity::Warning
    ));
}

#[test]
fn rejects_non_object_and_invalid_json_syntax() {
    let arr = import_smart_query_json("[]", Dialect::Postgres).expect_err("array rejected");
    assert!(matches!(arr, IoError::JsonNotAnObject { .. }));

    let bad = import_smart_query_json("{bad json", Dialect::Postgres).expect_err("syntax rejected");
    assert!(matches!(bad, IoError::JsonSyntax { .. }));
}

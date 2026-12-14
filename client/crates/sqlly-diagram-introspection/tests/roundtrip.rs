//! DTO round trips and the no-credential guarantee.

use std::collections::BTreeMap;

use sqlly_diagram_introspection::{
    CatalogRef, DiagnosticSeverity, ImportDiagnostic, ImportDiagnostics, ImportResult,
    ImportedColumn, ImportedConstraint, ImportedConstraintKind, ImportedCustomType, ImportedIndex,
    ImportedIndexKey, ImportedPlaceholder, ImportedReference, ImportedTable, ImportedView,
    MetadataArea, MetadataCoverage, MetadataGapCause, SourceProvenance,
};
use sqlly_diagram_model::{
    CustomTypeKind, DefaultExpr, Dialect, EnforcementMeta, GenerationKind, ReferentialAction,
    SortDirection,
};

fn customers() -> ImportedTable {
    let columns = vec![
        ImportedColumn {
            name: "id".to_owned(),
            ordinal: 1,
            normalized_type: "integer".to_owned(),
            raw_type: "int4".to_owned(),
            length: None,
            precision: None,
            scale: None,
            nullable: false,
            default: None,
            generation: Some(GenerationKind::Identity),
            collation: None,
            comment: Some("primary key".to_owned()),
            source_line: Some(3),
        },
        ImportedColumn {
            name: "rate".to_owned(),
            ordinal: 2,
            normalized_type: "numeric".to_owned(),
            raw_type: "numeric(10,2)".to_owned(),
            length: None,
            precision: Some(10),
            scale: Some(2),
            nullable: true,
            default: Some(DefaultExpr::Literal("0.00".to_owned())),
            generation: None,
            collation: None,
            comment: None,
            source_line: Some(4),
        },
        ImportedColumn {
            name: "slug".to_owned(),
            ordinal: 3,
            normalized_type: "text".to_owned(),
            raw_type: "text".to_owned(),
            length: None,
            precision: None,
            scale: None,
            nullable: true,
            default: Some(DefaultExpr::Expression("lower(name)".to_owned())),
            generation: Some(GenerationKind::Computed { stored: true }),
            collation: Some("\"C\"".to_owned()),
            comment: None,
            source_line: Some(5),
        },
    ];
    let constraints = vec![ImportedConstraint {
        name: Some("customers_pkey".to_owned()),
        kind: ImportedConstraintKind::PrimaryKey,
        columns: vec!["id".to_owned()],
        references: None,
        expression: None,
        on_delete: None,
        on_update: None,
        enforcement: EnforcementMeta::default(),
        source_line: Some(7),
    }];
    ImportedTable {
        schema: Some("public".to_owned()),
        name: "customers".to_owned(),
        provenance: SourceProvenance {
            provider_id: Some("pg-16384".to_owned()),
            qualified_name: "public.customers".to_owned(),
            fingerprint: [1u8; 32],
            source_line: None,
        },
        columns,
        constraints,
        indexes: Vec::new(),
        comment: Some("core entity".to_owned()),
        coverage: MetadataCoverage::Complete,
    }
}

fn full_result() -> ImportResult {
    let views = vec![ImportedView {
        schema: Some("public".to_owned()),
        name: "active_customers".to_owned(),
        materialized: true,
        definition: Some("SELECT * FROM public.customers WHERE active".to_owned()),
        columns: Vec::new(),
        dependencies: vec!["public.customers".to_owned()],
        comment: None,
        provenance: SourceProvenance {
            provider_id: Some("pg-16400".to_owned()),
            qualified_name: "public.active_customers".to_owned(),
            fingerprint: [2u8; 32],
            source_line: Some(12),
        },
        coverage: MetadataCoverage::Partial {
            missing: [MetadataArea::Comments].into_iter().collect(),
            cause: MetadataGapCause::PermissionDenied,
        },
    }];
    let types = vec![ImportedCustomType {
        schema: Some("public".to_owned()),
        name: "order_state".to_owned(),
        kind: CustomTypeKind::Enum,
        definition: Some("('open', 'paid', 'shipped')".to_owned()),
        dependencies: Vec::new(),
        provenance: SourceProvenance {
            provider_id: Some("pg-16500".to_owned()),
            qualified_name: "public.order_state".to_owned(),
            fingerprint: [3u8; 32],
            source_line: None,
        },
    }];
    let placeholders = vec![ImportedPlaceholder {
        schema: Some("billing".to_owned()),
        name: "invoices".to_owned(),
        referenced_by: vec!["public.customers".to_owned()],
        hop: 0,
        provenance: SourceProvenance {
            provider_id: None,
            qualified_name: "billing.invoices".to_owned(),
            fingerprint: [4u8; 32],
            source_line: None,
        },
    }];
    let mut diagnostics = ImportDiagnostics::default();
    diagnostics.push(
        ImportDiagnostic::new(
            DiagnosticSeverity::Warning,
            "permission-denied",
            "comments could not be read: permission denied",
        )
        .about("public.active_customers")
        .at_line(12),
    );
    ImportResult::new(
        CatalogRef::new(Dialect::Postgres, "shop").with_connection_ref(Some("conn-7".to_owned())),
        vec![customers()],
        views,
        types,
        placeholders,
        diagnostics,
    )
}

#[test]
fn every_dto_round_trips_through_json() {
    let result = full_result();
    let encoded = serde_json::to_string_pretty(&result).unwrap();
    let decoded: ImportResult = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, result);

    // The decoded copy re-fingerprints identically: canonical encoding.
    let reencoded = serde_json::to_string(&decoded).unwrap();
    let again = ImportResult::new(
        decoded.source.clone(),
        decoded.tables.clone(),
        decoded.views.clone(),
        decoded.custom_types.clone(),
        decoded.placeholders.clone(),
        decoded.diagnostics.clone(),
    );
    assert_eq!(again.snapshot_fingerprint, result.snapshot_fingerprint);
    assert_eq!(serde_json::to_string(&again).unwrap(), reencoded);
}

#[test]
fn the_snapshot_fingerprint_is_stable_across_insertion_order() {
    let result = full_result();
    let reversed = ImportResult::new(
        result.source.clone(),
        result.tables.iter().rev().cloned().collect(),
        result.views.iter().rev().cloned().collect(),
        result.custom_types.iter().rev().cloned().collect(),
        result.placeholders.iter().rev().cloned().collect(),
        result.diagnostics.clone(),
    );
    assert_eq!(reversed.snapshot_fingerprint, result.snapshot_fingerprint);
}

#[test]
fn no_credentials_appear_in_any_serialization() {
    let result = full_result();
    let encoded = serde_json::to_string(&result).unwrap();
    for forbidden in ["password", "secret", "token", "credential_value", "api_key"] {
        assert!(
            !encoded.to_ascii_lowercase().contains(forbidden),
            "serialized import result must never contain {forbidden}"
        );
    }
    // connection_ref is a reference to the local store, not a secret: it
    // survives, and the serialized JSON names it as a reference.
    assert!(encoded.contains("conn-7"));
}

#[test]
fn diagnostics_sort_and_dedupe_deterministically() {
    let mut diagnostics = ImportDiagnostics::default();
    diagnostics.push(
        ImportDiagnostic::new(DiagnosticSeverity::Warning, "b-code", "second")
            .about("x")
            .at_line(2),
    );
    diagnostics.push(ImportDiagnostic::new(DiagnosticSeverity::Info, "a-code", "first").about("x"));
    diagnostics.push(
        ImportDiagnostic::new(DiagnosticSeverity::Warning, "b-code", "second")
            .about("x")
            .at_line(2),
    );
    diagnostics.normalize();
    assert_eq!(diagnostics.len(), 2);
    assert_eq!(diagnostics.entries[0].severity, DiagnosticSeverity::Info);
    assert_eq!(diagnostics.error_count(), 0);
}

#[test]
fn referential_actions_and_enforcement_round_trip() {
    let constraint = ImportedConstraint {
        name: Some("fk_orders_customers".to_owned()),
        kind: ImportedConstraintKind::ForeignKey,
        columns: vec!["customer_id".to_owned()],
        references: Some(ImportedReference {
            table: "public.customers".to_owned(),
            columns: vec!["id".to_owned()],
        }),
        expression: None,
        on_delete: Some(ReferentialAction::Cascade),
        on_update: Some(ReferentialAction::SetNull),
        enforcement: EnforcementMeta {
            enforced: false,
            validated: false,
        },
        source_line: None,
    };
    let encoded = serde_json::to_string(&constraint).unwrap();
    assert!(encoded.contains("set_null"));
    assert!(encoded.contains("enforced\":false"));
    let decoded: ImportedConstraint = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, constraint);
}

#[test]
fn index_keys_carry_direction_and_expressions() {
    let index = ImportedIndex {
        name: "ix_lower_email".to_owned(),
        primary: false,
        method: Some("btree".to_owned()),
        keys: vec![
            ImportedIndexKey {
                column: Some("email".to_owned()),
                direction: Some(SortDirection::Desc),
                expression: None,
            },
            ImportedIndexKey {
                column: None,
                direction: None,
                expression: Some("lower(email)".to_owned()),
            },
        ],
        includes: vec!["name".to_owned()],
        predicate: Some("deleted_at IS NULL".to_owned()),
        unique: false,
        vendor_properties: BTreeMap::new(),
        source_line: Some(20),
    };
    let encoded = serde_json::to_string(&index).unwrap();
    let decoded: ImportedIndex = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, index);
    assert_eq!(decoded.keys[1].expression.as_deref(), Some("lower(email)"));
}

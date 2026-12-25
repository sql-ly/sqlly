use super::*;

#[test]
fn operation_text_follows_running_cancel_requested_and_cancelled_phases() {
    assert_eq!(
        operation_message_key(OperationPhase::Running, LanceSection::Data),
        "lance.table.operation_loading"
    );
    assert_eq!(
        operation_message_key(OperationPhase::CancelRequested, LanceSection::Data),
        "lance.table.cancel_requested"
    );
    assert_eq!(
        operation_message_key(OperationPhase::Cancelled, LanceSection::Data),
        "lance.table.cancelled"
    );
    assert_ne!(
        crate::localization::text("lance.table.operation_loading"),
        crate::localization::text("lance.table.cancel_requested")
    );
    assert_ne!(
        crate::localization::text("lance.table.cancel_requested"),
        crate::localization::text("lance.table.cancelled")
    );
}

#[test]
fn version_breadcrumb_uses_resolved_and_unknown_catalog_entries() {
    assert_eq!(
        resolved_version_text(Some(7)),
        crate::localization::format(
            "lance.table.resolved_version",
            &[("version", &"7".to_string())],
        )
    );
    assert_eq!(
        resolved_version_text(None),
        crate::localization::text("lance.table.unknown_version")
    );
}

#[test]
fn top_k_validation_uses_the_complete_parameterized_message() {
    assert_eq!(
        search_validation_text(&SearchValidationError::TopK),
        crate::localization::format(
            "lance.search.invalid_top_k",
            &[("max", &MAX_SEARCH_RESULTS.to_string())],
        )
    );
}

#[test]
fn schema_roles_and_empty_fields_use_catalog_entries() {
    let candidate = VectorEvidence::Candidate {
        dimensions: 3,
        element_type: "Float32".into(),
    };
    assert_eq!(
        schema_role_text(&candidate),
        crate::localization::format(
            "lance.schema.vector_candidate",
            &[
                ("element_type", &"Float32".to_string()),
                ("dimensions", &"3".to_string()),
            ],
        )
    );
    assert_eq!(
        schema_role_text(&VectorEvidence::Unknown),
        crate::localization::text("lance.schema.vector_unknown")
    );
    let empty = SchemaViewModel {
        resolved_version: 1,
        fields: Vec::new(),
        search_vectors: Vec::new(),
        vector_descriptors: Vec::new(),
    };
    assert!(schema_has_no_fields(Some(&empty)));
    let populated = SchemaViewModel::from_metadata(&crate::lance::backend::fake::schema_metadata());
    assert!(!schema_has_no_fields(Some(&populated)));
    assert!(!crate::localization::text("lance.schema.no_fields").is_empty());
}

#[test]
fn schema_role_cell_is_blank_for_scalar_columns() {
    let row = |full_type: &str| super::super::view_model::SchemaFieldRow {
        path: "c".into(),
        name: "c".into(),
        depth: 0,
        full_type: full_type.into(),
        nullable: true,
        metadata: String::new(),
        vector: VectorEvidence::Unknown,
    };
    assert_eq!(super::grids::schema_role_cell(&row("Utf8")), "");
    assert_eq!(super::grids::schema_role_cell(&row("Int64")), "");
    assert_eq!(
        super::grids::schema_role_cell(&row("List<Float32>")),
        crate::localization::text("lance.schema.vector_unknown")
    );
}

#[test]
fn capability_names_are_readable_not_enum_ids() {
    let name = super::overview::capability_name(sqlly_lance::CapabilityKind::ApproximateSearch);
    assert_ne!(name, "ApproximateSearch");
    assert!(
        name.chars().next().is_some_and(char::is_uppercase),
        "{name}"
    );
}

#[test]
fn branch_tabs_name_the_branch() {
    let checkout = LanceCheckout {
        label: LanceRefLabel::Branch("exp".into()),
        branch: Some("exp".into()),
        version: None,
    };
    let title = super::text::tab_title_text("chunks", Some(&checkout));
    assert!(title.starts_with("chunks"), "{title}");
    assert!(title.contains("exp"), "{title}");
    assert_ne!(title, "chunks");
    assert_eq!(super::text::tab_title_text("chunks", None), "chunks");
}

#[test]
fn score_semantics_names_the_column_once() {
    let distance = super::render_search::score_semantics_text("_distance", true);
    assert_eq!(distance.matches("_distance").count(), 1);
    assert!(!distance.contains("{column}"));
    let score = super::render_search::score_semantics_text("_score", false);
    assert_eq!(score.matches("_score").count(), 1);
    assert_ne!(
        distance.replace("_distance", ""),
        score.replace("_score", "")
    );
}

#[test]
fn raw_vector_placeholder_reads_as_a_hint_not_a_value() {
    let placeholder = crate::localization::text("lance.search.raw_vector_placeholder");
    assert!(!placeholder.trim_start().starts_with('['));
}

#[test]
fn example_placeholders_read_as_hints_not_values() {
    for key in [
        "lance.detective.vector_placeholder",
        "lance.traces.vector_placeholder",
        "lance.search_lab.hybrid_vector_placeholder",
        "lance.search.playground.filter_placeholder",
        "lance.detective.filter_value_placeholder",
        "lance.export.scope_text_placeholder",
        "lance.management.predicate_placeholder",
        "lance.management.assignments_placeholder",
        "lance.time_machine.impact_k_placeholder",
        "lance.catalog.metadata_placeholder",
    ] {
        let placeholder = crate::localization::text(key);
        assert!(
            placeholder.starts_with("e.g. ") || placeholder.starts_with("Paste"),
            "{key}: {placeholder}"
        );
    }
}

#[test]
fn the_export_query_placeholder_is_a_select_hint() {
    let _english = crate::localization::test_language(sqlly_i18n::Language::English);
    let placeholder = crate::localization::format(
        "lance.export.scope_query_placeholder",
        &[("table", "chunks")],
    );
    assert_eq!(placeholder, "e.g. SELECT * FROM chunks LIMIT 100");
}

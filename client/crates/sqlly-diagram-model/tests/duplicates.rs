//! Duplicate-name detection under collation scopes (Spec §14: "duplicate
//! names under collation").

mod support;

use sqlly_diagram_model::dialect::Dialect;
use sqlly_diagram_model::dialect::NameComparison;
use sqlly_diagram_model::validation::{Severity, codes, validate};
use support::*;

fn codes_of(diagram: &sqlly_diagram_model::document::Diagram) -> Vec<&'static str> {
    validate(diagram).iter().map(|d| d.code).collect()
}

#[test]
fn case_sensitive_dialects_treat_cased_names_as_distinct() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    add_entity(&mut diagram, schema, 11, "Users");
    add_entity(&mut diagram, schema, 12, "users");
    assert!(!codes_of(&diagram).contains(&codes::DUPLICATE_ENTITY_NAME));
}

#[test]
fn case_insensitive_dialects_flag_cased_names_as_duplicates() {
    let mut diagram = empty_diagram();
    diagram.dialect = Dialect::SqlServer;
    let schema = add_schema(&mut diagram, 10, "dbo");
    add_entity(&mut diagram, schema, 11, "Users");
    add_entity(&mut diagram, schema, 12, "users");
    let duplicates: Vec<_> = validate(&diagram)
        .into_iter()
        .filter(|d| d.code == codes::DUPLICATE_ENTITY_NAME)
        .collect();
    assert_eq!(duplicates.len(), 1);
    assert_eq!(duplicates[0].severity, Severity::Error);
    // The reported subject is the later duplicate.
    assert_eq!(
        duplicates[0].subject,
        Some(sqlly_diagram_model::SubjectId::Entity(entity_id(12)))
    );
}

#[test]
fn per_schema_comparison_policy_overrides_the_dialect_default() {
    let mut diagram = empty_diagram();
    diagram.dialect = Dialect::SqlServer;
    // This schema opts into exact comparison despite the CI dialect.
    let strict = add_schema_scoped(
        &mut diagram,
        10,
        "strict",
        None,
        NameComparison::CaseSensitive,
    );
    add_entity(&mut diagram, strict, 11, "Users");
    add_entity(&mut diagram, strict, 12, "users");
    assert!(!codes_of(&diagram).contains(&codes::DUPLICATE_ENTITY_NAME));

    // The default scope of the same diagram still folds case.
    let loose = add_schema(&mut diagram, 13, "dbo");
    add_entity(&mut diagram, loose, 14, "Roles");
    add_entity(&mut diagram, loose, 15, "roles");
    assert!(codes_of(&diagram).contains(&codes::DUPLICATE_ENTITY_NAME));
}

#[test]
fn same_entity_name_in_different_schemas_is_fine() {
    let mut diagram = empty_diagram();
    diagram.dialect = Dialect::SqlServer;
    let first = add_schema(&mut diagram, 10, "sales");
    let second = add_schema(&mut diagram, 11, "staging");
    add_entity(&mut diagram, first, 12, "orders");
    add_entity(&mut diagram, second, 13, "ORDERS");
    assert!(!codes_of(&diagram).contains(&codes::DUPLICATE_ENTITY_NAME));
}

#[test]
fn same_schema_name_under_different_sources_is_fine() {
    let mut diagram = empty_diagram();
    diagram.dialect = Dialect::SqlServer;
    let source_a = support::source_id(20);
    let source_b = support::source_id(21);
    add_schema_scoped(
        &mut diagram,
        10,
        "sales",
        Some(source_a),
        NameComparison::CaseInsensitive,
    );
    add_schema_scoped(
        &mut diagram,
        11,
        "SALES",
        Some(source_b),
        NameComparison::CaseInsensitive,
    );
    // Same source scope still collides.
    add_schema_scoped(
        &mut diagram,
        12,
        "SaLeS",
        Some(source_a),
        NameComparison::CaseInsensitive,
    );
    let duplicates: Vec<_> = validate(&diagram)
        .into_iter()
        .filter(|d| d.code == codes::DUPLICATE_SCHEMA_NAME)
        .collect();
    assert_eq!(duplicates.len(), 1, "only the same-source schema collides");
}

#[test]
fn duplicate_column_names_under_collation() {
    let build = |dialect| {
        let mut diagram = empty_diagram();
        diagram.dialect = dialect;
        let schema = add_schema(&mut diagram, 10, "public");
        let entity = add_entity(&mut diagram, schema, 11, "users");
        add_column(&mut diagram, entity, 12, "email", "text", 0);
        add_column(&mut diagram, entity, 13, "EMAIL", "text", 1);
        diagram
    };
    // Postgres quoted identifiers keep case: both columns can coexist.
    assert!(!codes_of(&build(Dialect::Postgres)).contains(&codes::DUPLICATE_COLUMN_NAME));
    // MySQL folds ASCII case: they collide.
    assert!(codes_of(&build(Dialect::MySql)).contains(&codes::DUPLICATE_COLUMN_NAME));
}

#[test]
fn duplicate_custom_type_constraint_index_and_area_names() {
    use sqlly_diagram_model::document::ConstraintKind;
    use sqlly_diagram_model::document::CustomTypeKind;
    use sqlly_diagram_model::{Constraint, SubjectId, TypeId};

    let mut diagram = empty_diagram();
    diagram.dialect = Dialect::SqlServer;
    let schema = add_schema(&mut diagram, 10, "dbo");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    add_column(&mut diagram, entity, 12, "id", "int", 0);

    for n in [20_u128, 21] {
        diagram.custom_types.insert(
            type_id(n),
            sqlly_diagram_model::CustomType {
                id: type_id(n),
                schema: Some(schema),
                name: "mood".to_string(),
                kind: CustomTypeKind::Enum,
                definition: Some("('a','b')".to_string()),
                dependencies: Vec::new(),
            },
        );
    }

    for (n, name) in [(30_u128, "pk_users"), (31, "PK_USERS")] {
        add_constraint(
            &mut diagram,
            entity,
            Constraint {
                id: constraint_id(n),
                kind: ConstraintKind::PrimaryKey,
                columns: vec![column_id(12)],
                name: Some(name.to_string()),
                expression: None,
                enforcement: Default::default(),
            },
        );
    }

    let index_a = add_index(
        &mut diagram,
        entity,
        40,
        "by_email",
        vec![column_key(column_id(12))],
    );
    let index_b = add_index(
        &mut diagram,
        entity,
        41,
        "BY_EMAIL",
        vec![column_key(column_id(12))],
    );
    assert_ne!(index_a, index_b);

    add_area(&mut diagram, 50, "billing", None, vec![]);
    add_area(&mut diagram, 51, "Billing", None, vec![]);

    let diagnostics = validate(&diagram);
    let found: Vec<&'static str> = diagnostics.iter().map(|d| d.code).collect();
    assert!(found.contains(&codes::DUPLICATE_TYPE_NAME));
    assert!(found.contains(&codes::DUPLICATE_CONSTRAINT_NAME));
    assert!(found.contains(&codes::DUPLICATE_INDEX_NAME));
    assert!(found.contains(&codes::DUPLICATE_AREA_NAME));
    // Every duplicate points at the later occurrence of its kind.
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == codes::DUPLICATE_AREA_NAME
                && d.subject == Some(SubjectId::Area(area_id(51))))
    );
    let _ = TypeId::from(uuid(0));
}

#[test]
fn anonymous_constraints_never_collide() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let entity = add_entity(&mut diagram, schema, 11, "users");
    let a = add_fk_constraint(
        &mut diagram,
        entity,
        20,
        vec![column_id(12)],
        entity,
        vec![column_id(12)],
    );
    let b = add_fk_constraint(
        &mut diagram,
        entity,
        21,
        vec![column_id(12)],
        entity,
        vec![column_id(12)],
    );
    let _ = (a, b);
    assert!(!codes_of(&diagram).contains(&codes::DUPLICATE_CONSTRAINT_NAME));
}

#[test]
fn accent_insensitive_scope_folds_accents() {
    let mut diagram = empty_diagram();
    let schema = add_schema_scoped(
        &mut diagram,
        10,
        "french",
        None,
        NameComparison::CaseInsensitiveAccentInsensitive,
    );
    add_entity(&mut diagram, schema, 11, "café");
    add_entity(&mut diagram, schema, 12, "cafe");
    assert!(codes_of(&diagram).contains(&codes::DUPLICATE_ENTITY_NAME));
}

#[test]
fn diagnostics_are_deterministic_across_runs() {
    let mut diagram = empty_diagram();
    diagram.dialect = Dialect::SqlServer;
    let schema = add_schema(&mut diagram, 10, "dbo");
    add_entity(&mut diagram, schema, 11, "users");
    add_entity(&mut diagram, schema, 12, "USERS");
    let first: Vec<_> = validate(&diagram);
    let second: Vec<_> = validate(&diagram);
    assert_eq!(first, second);
}

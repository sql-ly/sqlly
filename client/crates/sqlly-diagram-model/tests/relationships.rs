//! Composite foreign-key checks (Spec §14: "composite FK ordering") and
//! relationship endpoint resolution (Spec §14: "missing endpoints").

mod support;

use sqlly_diagram_model::document::{Cardinality, Provenance, RelationshipKind};
use sqlly_diagram_model::validation::{Severity, codes, validate};
use support::*;

fn diagnostics_with_code(
    diagram: &sqlly_diagram_model::Diagram,
    code: &'static str,
) -> Vec<String> {
    validate(diagram)
        .into_iter()
        .filter(|d| d.code == code)
        .map(|d| d.message)
        .collect()
}

/// Builds `orders` (id, customer_id, region_id) and `customers`
/// (id, region_id) in one schema.
fn diagram_with_entities() -> (
    sqlly_diagram_model::Diagram,
    sqlly_diagram_model::EntityId,
    sqlly_diagram_model::EntityId,
) {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let customers = add_entity(&mut diagram, schema, 11, "customers");
    add_column(&mut diagram, customers, 12, "id", "integer", 0);
    add_column(&mut diagram, customers, 13, "region_id", "integer", 1);
    let orders = add_entity(&mut diagram, schema, 14, "orders");
    add_column(&mut diagram, orders, 15, "id", "integer", 0);
    add_column(&mut diagram, orders, 16, "customer_id", "integer", 1);
    add_column(&mut diagram, orders, 17, "region_id", "integer", 2);
    (diagram, customers, orders)
}

#[test]
fn matching_composite_fk_arity_is_clean() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    add_fk_constraint(
        &mut diagram,
        orders,
        20,
        vec![column_id(16), column_id(17)],
        customers,
        vec![column_id(12), column_id(13)],
    );
    add_relationship(
        &mut diagram,
        21,
        orders,
        customers,
        vec![
            (column_id(16), column_id(12)),
            (column_id(17), column_id(13)),
        ],
    );
    assert!(diagnostics_with_code(&diagram, codes::CONSTRAINT_FK_ARITY_MISMATCH).is_empty());
    assert!(diagnostics_with_code(&diagram, codes::FK_UNKNOWN_SOURCE_COLUMN).is_empty());
    assert!(diagnostics_with_code(&diagram, codes::FK_UNKNOWN_TARGET_COLUMN).is_empty());
}

#[test]
fn composite_fk_arity_mismatch_is_an_error() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    add_fk_constraint(
        &mut diagram,
        orders,
        20,
        vec![column_id(16), column_id(17)],
        customers,
        vec![column_id(12)], // one column for a two-column FK
    );
    let messages = diagnostics_with_code(&diagram, codes::CONSTRAINT_FK_ARITY_MISMATCH);
    assert_eq!(messages.len(), 1);
    assert_eq!(
        validate(&diagram)
            .iter()
            .find(|d| d.code == codes::CONSTRAINT_FK_ARITY_MISMATCH)
            .map(|d| d.severity),
        Some(Severity::Error)
    );
}

#[test]
fn composite_fk_pair_order_is_explicit_and_checked() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    // Pairs in the wrong order against (id, region_id): (region_id, id) —
    // still resolvable columns, so no unknown-column errors, but the
    // swapped pairing is the *model's* semantic order and simply round
    // trips. The unknown-column and arity checks are what validation owns.
    add_relationship(
        &mut diagram,
        21,
        orders,
        customers,
        vec![
            (column_id(17), column_id(13)),
            (column_id(16), column_id(12)),
        ],
    );
    assert!(diagnostics_with_code(&diagram, codes::FK_UNKNOWN_SOURCE_COLUMN).is_empty());
    assert!(diagnostics_with_code(&diagram, codes::FK_UNKNOWN_TARGET_COLUMN).is_empty());
}

#[test]
fn fk_relationship_with_empty_pairs_is_an_error_but_dependency_edges_may_be_empty() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    add_relationship(&mut diagram, 21, orders, customers, vec![]);
    assert_eq!(
        diagnostics_with_code(&diagram, codes::FK_EMPTY_COLUMN_PAIRS).len(),
        1
    );

    let relationship = diagram
        .relationships
        .get_mut(&relationship_id(21))
        .expect("exists");
    relationship.kind = RelationshipKind::Dependency;
    assert!(diagnostics_with_code(&diagram, codes::FK_EMPTY_COLUMN_PAIRS).is_empty());
}

#[test]
fn relationship_pairs_resolving_to_missing_columns_are_flagged() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    add_relationship(
        &mut diagram,
        21,
        orders,
        customers,
        vec![(column_id(99), column_id(12))],
    );
    assert_eq!(
        diagnostics_with_code(&diagram, codes::FK_UNKNOWN_SOURCE_COLUMN).len(),
        1
    );
    add_relationship(
        &mut diagram,
        22,
        orders,
        customers,
        vec![(column_id(16), column_id(98))],
    );
    assert_eq!(
        diagnostics_with_code(&diagram, codes::FK_UNKNOWN_TARGET_COLUMN).len(),
        1
    );
}

#[test]
fn duplicate_columns_within_composite_pairs_are_flagged() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    add_relationship(
        &mut diagram,
        21,
        orders,
        customers,
        vec![
            (column_id(16), column_id(12)),
            (column_id(16), column_id(13)),
        ],
    );
    assert!(!diagnostics_with_code(&diagram, codes::FK_DUPLICATE_COLUMN).is_empty());
}

#[test]
fn self_referencing_fk_is_valid() {
    let (mut diagram, customers, _orders) = diagram_with_entities();
    add_column(&mut diagram, customers, 18, "parent_id", "integer", 2);
    add_fk_constraint(
        &mut diagram,
        customers,
        20,
        vec![column_id(18)],
        customers,
        vec![column_id(12)],
    );
    add_relationship(
        &mut diagram,
        21,
        customers,
        customers,
        vec![(column_id(18), column_id(12))],
    );
    assert_eq!(
        diagnostics_with_code(&diagram, codes::FK_UNKNOWN_SOURCE_COLUMN).len(),
        0
    );
    assert_eq!(
        diagnostics_with_code(&diagram, codes::FK_UNKNOWN_TARGET_COLUMN).len(),
        0
    );
}

#[test]
fn relationship_and_backing_constraint_disagreeing_arity_is_flagged() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    let constraint = add_fk_constraint(
        &mut diagram,
        orders,
        20,
        vec![column_id(16), column_id(17)],
        customers,
        vec![column_id(12), column_id(13)],
    );
    add_relationship(
        &mut diagram,
        21,
        orders,
        customers,
        vec![(column_id(16), column_id(12))],
    );
    let relationship = diagram
        .relationships
        .get_mut(&relationship_id(21))
        .expect("exists");
    relationship.provenance = Provenance::Imported {
        source: source_id(30),
        constraint: Some(constraint),
    };
    let messages = diagnostics_with_code(&diagram, codes::RELATIONSHIP_CONSTRAINT_ARITY_MISMATCH);
    assert_eq!(messages.len(), 1, "1 pair vs a 2-column constraint");
    let _ = Cardinality::OneToMany;
}

#[test]
fn missing_relationship_endpoints_are_errors() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    diagram.entities.remove(&customers);
    add_relationship(&mut diagram, 21, orders, customers, vec![]);
    assert_eq!(
        diagnostics_with_code(&diagram, codes::DANGLING_ENTITY_REFERENCE).len(),
        1
    );
}

#[test]
fn external_placeholder_exempts_missing_columns_on_fk_and_relationship() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    let placeholder = diagram.entities.get_mut(&customers).expect("exists");
    placeholder.kind = sqlly_diagram_model::document::EntityKind::ExternalPlaceholder;
    placeholder.columns.clear();
    placeholder.column_data.clear();

    add_fk_constraint(
        &mut diagram,
        orders,
        20,
        vec![column_id(16)],
        customers,
        vec![column_id(99)],
    );
    add_relationship(
        &mut diagram,
        21,
        orders,
        customers,
        vec![(column_id(16), column_id(99))],
    );
    assert!(diagnostics_with_code(&diagram, codes::DANGLING_COLUMN_REFERENCE).is_empty());
    assert!(diagnostics_with_code(&diagram, codes::FK_UNKNOWN_TARGET_COLUMN).is_empty());
}

#[test]
fn fk_type_incompatibility_and_backing_pair_order_mismatch_warn() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    // Change orders.customer_id to text while customers.id is integer.
    diagram
        .entities
        .get_mut(&orders)
        .expect("exists")
        .column_data
        .get_mut(&column_id(16))
        .expect("exists")
        .normalized_type = "text".into();

    let constraint = add_fk_constraint(
        &mut diagram,
        orders,
        20,
        vec![column_id(16), column_id(17)],
        customers,
        vec![column_id(12), column_id(13)],
    );
    // Swapped pair order compared to backing constraint.
    add_relationship(
        &mut diagram,
        21,
        orders,
        customers,
        vec![
            (column_id(17), column_id(13)),
            (column_id(16), column_id(12)),
        ],
    );
    diagram
        .relationships
        .get_mut(&relationship_id(21))
        .expect("exists")
        .provenance = Provenance::Imported {
        source: source_id(30),
        constraint: Some(constraint),
    };

    let diags = validate(&diagram);
    let incompat: Vec<_> = diags
        .iter()
        .filter(|d| d.code == codes::FK_INCOMPATIBLE_COLUMN_TYPES)
        .collect();
    assert!(!incompat.is_empty());
    assert!(incompat.iter().all(|d| d.severity == Severity::Warning));

    let pair_mismatch: Vec<_> = diags
        .iter()
        .filter(|d| d.code == codes::RELATIONSHIP_CONSTRAINT_PAIR_MISMATCH)
        .collect();
    assert_eq!(pair_mismatch.len(), 1);
    assert_eq!(pair_mismatch[0].severity, Severity::Warning);
}

#[test]
fn empty_and_duplicate_fk_constraint_columns_and_empty_check_expression_are_errors() {
    let (mut diagram, customers, orders) = diagram_with_entities();
    add_fk_constraint(&mut diagram, orders, 20, vec![], customers, vec![]);
    add_fk_constraint(
        &mut diagram,
        orders,
        21,
        vec![column_id(16), column_id(16)],
        customers,
        vec![column_id(12), column_id(13)],
    );
    diagram
        .entities
        .get_mut(&orders)
        .expect("exists")
        .constraints
        .insert(
            constraint_id(22),
            sqlly_diagram_model::Constraint {
                id: constraint_id(22),
                kind: sqlly_diagram_model::ConstraintKind::Check,
                columns: vec![column_id(16)],
                name: Some("chk_empty".into()),
                expression: Some("   ".into()),
                enforcement: Default::default(),
            },
        );
    assert!(!diagnostics_with_code(&diagram, codes::FK_EMPTY_COLUMN_PAIRS).is_empty());
    assert!(!diagnostics_with_code(&diagram, codes::FK_DUPLICATE_COLUMN).is_empty());
    assert_eq!(
        diagnostics_with_code(&diagram, codes::CHECK_CONSTRAINT_MISSING_EXPRESSION).len(),
        1
    );
}

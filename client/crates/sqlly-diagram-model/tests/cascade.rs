//! Deletion cascade previews (Spec §14: "cascading deletion").

mod support;

use sqlly_diagram_model::cascade::{CascadeRemoval, preview_cascade};
use sqlly_diagram_model::document::NoteAnchor;
use support::*;

/// One schema, two entities: customers (id, region_id) and orders
/// (id, customer_id, region_id, total), with a composite FK from orders to
/// customers, an index on orders, a relationship, a note and an area.
fn fixture() -> sqlly_diagram_model::Diagram {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let customers = add_entity(&mut diagram, schema, 11, "customers");
    add_column(&mut diagram, customers, 12, "id", "integer", 0);
    add_column(&mut diagram, customers, 13, "region_id", "integer", 1);

    let orders = add_entity(&mut diagram, schema, 14, "orders");
    add_column(&mut diagram, orders, 15, "id", "integer", 0);
    add_column(&mut diagram, orders, 16, "customer_id", "integer", 1);
    add_column(&mut diagram, orders, 17, "region_id", "integer", 2);
    add_column(&mut diagram, orders, 18, "total", "numeric", 3);

    add_fk_constraint(
        &mut diagram,
        orders,
        20,
        vec![column_id(16), column_id(17)],
        customers,
        vec![column_id(12), column_id(13)],
    );
    add_index(
        &mut diagram,
        orders,
        21,
        "by_customer",
        vec![column_key(column_id(16))],
    );
    add_index(
        &mut diagram,
        orders,
        22,
        "by_total",
        vec![column_key(column_id(18))],
    );
    add_relationship(
        &mut diagram,
        23,
        orders,
        customers,
        vec![
            (column_id(16), column_id(12)),
            (column_id(17), column_id(13)),
        ],
    );
    add_note(
        &mut diagram,
        24,
        "hard delete",
        Some(NoteAnchor::Entity(customers)),
    );
    add_note(
        &mut diagram,
        25,
        "on orders",
        Some(NoteAnchor::Column(orders, column_id(16))),
    );
    add_area(&mut diagram, 26, "sales", None, vec![customers, orders]);
    place_entity(&mut diagram, customers, 0.0, 0.0, 220.0, 120.0);
    place_entity(&mut diagram, orders, 300.0, 0.0, 240.0, 160.0);
    diagram
}

#[test]
fn removing_an_entity_previews_everything_attached_to_it() {
    let diagram = fixture();
    let customers = entity_id(11);
    let preview = preview_cascade(&diagram, &[CascadeRemoval::Entity(customers)]);

    assert_eq!(preview.entities.get(&customers).map(Vec::len), Some(2));
    assert!(
        preview.columns.is_empty(),
        "customers is removed whole, not column-by-column"
    );
    // The FK lives on orders but targets the removed entity.
    assert_eq!(
        preview.constraints.get(&entity_id(14)).map(Vec::len),
        Some(1)
    );
    assert_eq!(preview.relationships, vec![relationship_id(23)]);
    assert_eq!(preview.notes, vec![note_id(24)]);
    assert!(
        preview.areas.is_empty(),
        "sales still has `orders` as a member"
    );
    assert!(!preview.is_empty());
}

#[test]
fn removing_a_column_previews_its_dependents() {
    let diagram = fixture();
    let orders = entity_id(14);
    // Drop `customer_id`: the composite FK and the customer index go, the
    // total index and the total column survive.
    let preview = preview_cascade(
        &diagram,
        &[CascadeRemoval::Column {
            entity: orders,
            column: column_id(16),
        }],
    );

    assert_eq!(
        preview.columns.get(&orders).map(|cols| cols.as_slice()),
        Some([column_id(16)].as_slice())
    );
    assert_eq!(preview.constraints.get(&orders).map(Vec::len), Some(1));
    assert_eq!(
        preview.indexes.get(&orders).map(|ids| ids.as_slice()),
        Some([index_id(21)].as_slice())
    );
    assert_eq!(preview.relationships, vec![relationship_id(23)]);
    assert_eq!(
        preview.notes,
        vec![note_id(25)],
        "the note anchors the removed column"
    );
    assert!(preview.areas.is_empty());
}

#[test]
fn removing_a_referenced_column_drops_the_foreign_key_pointing_at_it() {
    let diagram = fixture();
    let customers = entity_id(11);
    let orders = entity_id(14);
    // customers.id (12) is a target of the composite FK on orders; the FK
    // record lives on the surviving entity, so the preview must drop it.
    let preview = preview_cascade(
        &diagram,
        &[CascadeRemoval::Column {
            entity: customers,
            column: column_id(12),
        }],
    );

    assert_eq!(
        preview.constraints.get(&orders).map(|ids| ids.as_slice()),
        Some([constraint_id(20)].as_slice()),
        "the FK on orders references the removed column"
    );
    assert_eq!(preview.relationships, vec![relationship_id(23)]);
    assert!(
        !preview.columns.contains_key(&orders),
        "orders keeps its own columns"
    );
}

#[test]
fn removing_the_last_members_empties_their_area() {
    let mut diagram = fixture();
    // Isolate an area around a single throwaway entity.
    let schema = *diagram.schemas.keys().next().expect("schema");
    let lonely = add_entity(&mut diagram, schema, 30, "lonely");
    let area = add_area(&mut diagram, 31, "temporary", None, vec![lonely]);

    let preview = preview_cascade(&diagram, &[CascadeRemoval::Entity(lonely)]);
    assert_eq!(preview.areas, vec![area]);

    // An area that keeps any member survives the same removal.
    let mut diagram = fixture();
    let schema = *diagram.schemas.keys().next().expect("schema");
    let a = add_entity(&mut diagram, schema, 30, "a");
    let b = add_entity(&mut diagram, schema, 31, "b");
    let _shared = add_area(&mut diagram, 32, "shared", None, vec![a, b]);
    let preview = preview_cascade(&diagram, &[CascadeRemoval::Entity(a)]);
    assert!(preview.areas.is_empty(), "b still anchors the area");
}

#[test]
fn removals_of_unknown_ids_are_ignored() {
    let diagram = fixture();
    let preview = preview_cascade(
        &diagram,
        &[
            CascadeRemoval::Entity(entity_id(99)),
            CascadeRemoval::Column {
                entity: entity_id(99),
                column: column_id(12),
            },
            CascadeRemoval::Column {
                entity: entity_id(11),
                column: column_id(99),
            },
        ],
    );
    assert!(preview.is_empty());
}

#[test]
fn combined_removals_deduplicate() {
    let diagram = fixture();
    let customers = entity_id(11);
    let preview = preview_cascade(
        &diagram,
        &[
            CascadeRemoval::Entity(customers),
            CascadeRemoval::Entity(customers),
            CascadeRemoval::Column {
                entity: entity_id(14),
                column: column_id(18),
            },
        ],
    );
    // The whole-entity removal wins; the column removal on a surviving
    // entity still applies.
    assert!(preview.entities.contains_key(&customers));
    assert_eq!(preview.columns.get(&entity_id(14)).map(Vec::len), Some(1));
    assert!(preview.constraints.contains_key(&entity_id(14)));
}

#[test]
fn preview_is_idempotent_and_pure() {
    let diagram = fixture();
    let removals = [CascadeRemoval::Column {
        entity: entity_id(14),
        column: column_id(17),
    }];
    let first = preview_cascade(&diagram, &removals);
    let second = preview_cascade(&diagram, &removals);
    assert_eq!(first, second, "previewing never mutates the document");
}

#[test]
fn emptying_parent_area_reparents_surviving_child_areas() {
    let mut diagram = empty_diagram();
    let schema = add_schema(&mut diagram, 10, "public");
    let e_gp = add_entity(&mut diagram, schema, 11, "gp_tbl");
    let e_parent = add_entity(&mut diagram, schema, 12, "parent_tbl");
    let e_child = add_entity(&mut diagram, schema, 13, "child_tbl");

    let gp_area = add_area(&mut diagram, 20, "grandparent", None, vec![e_gp]);
    let parent_area = add_area(&mut diagram, 21, "parent", Some(gp_area), vec![e_parent]);
    let child_area = add_area(&mut diagram, 22, "child", Some(parent_area), vec![e_child]);

    // Emptying `parent_area` reparents `child_area` to `gp_area`.
    let preview = preview_cascade(&diagram, &[CascadeRemoval::Entity(e_parent)]);
    assert_eq!(preview.areas, vec![parent_area]);
    assert_eq!(
        preview.reparented_areas.get(&child_area),
        Some(&Some(gp_area))
    );

    // Emptying both `gp_area` and `parent_area` reparents `child_area` to `None`.
    let preview_both = preview_cascade(
        &diagram,
        &[
            CascadeRemoval::Entity(e_gp),
            CascadeRemoval::Entity(e_parent),
        ],
    );
    assert_eq!(preview_both.areas, vec![gp_area, parent_area]);
    assert_eq!(preview_both.reparented_areas.get(&child_area), Some(&None));
}

//! Foreign keys, matched by the columns they join.

use std::collections::BTreeMap;

use sqlly_diagram_model::{
    ColumnId, Diagram, EntityId, ReferentialAction, Relationship, RelationshipKind,
};

use super::{Pairing, SchemaChange, Side, What, column_names, label};

/// A foreign key by what it joins, not by its name: names of imported keys
/// are the server's, names of drawn ones are ours.
pub(super) type KeyShape = (EntityId, Vec<(ColumnId, ColumnId)>, EntityId);

/// Whether the design changed a rule. An import does not read the rules, so
/// none in the base means "not known", and any rule the design has is a
/// change. Over a known rule, none means NO ACTION.
fn rule_changed(before: Option<ReferentialAction>, now: Option<ReferentialAction>) -> bool {
    match before {
        None => now.is_some(),
        Some(before) => now.unwrap_or(ReferentialAction::NoAction) != before,
    }
}

pub(super) fn foreign_keys<'a>(
    diagram: &'a Diagram,
    pairing: Option<&Pairing>,
) -> BTreeMap<KeyShape, &'a Relationship> {
    let table = |id: EntityId| {
        pairing
            .and_then(|p| p.tables.get(&id).copied())
            .unwrap_or(id)
    };
    let column = |id: ColumnId| {
        pairing
            .and_then(|p| p.columns.get(&id).copied())
            .unwrap_or(id)
    };
    let mut out = BTreeMap::new();
    for relationship in diagram.relationships.values() {
        if relationship.kind != RelationshipKind::ForeignKey || relationship.column_pairs.is_empty()
        {
            continue;
        }
        let mut pairs: Vec<(ColumnId, ColumnId)> = relationship
            .column_pairs
            .iter()
            .map(|(a, b)| (column(*a), column(*b)))
            .collect();
        pairs.sort();
        out.entry((
            table(relationship.source_entity),
            pairs,
            table(relationship.target_entity),
        ))
        .or_insert(relationship);
    }
    out
}

pub(super) fn compare_foreign_keys(
    base: Option<&Diagram>,
    design: &Diagram,
    live: &Diagram,
    pairing: &Pairing,
    out: &mut Vec<SchemaChange>,
) {
    let in_design = foreign_keys(design, Some(pairing));
    let in_live = foreign_keys(live, None);
    let in_base = base
        .map(|b| foreign_keys(b, Some(pairing)))
        .unwrap_or_default();
    let live_to_design: BTreeMap<EntityId, EntityId> = pairing
        .tables
        .iter()
        .filter(|(id, _)| design.entities.contains_key(id))
        .map(|(a, b)| (*b, *a))
        .collect();

    for (shape, relationship) in &in_design {
        // A table only the design has is created with its own foreign keys.
        let Some(live_table) = pairing.tables.get(&relationship.source_entity) else {
            continue;
        };
        if in_live.contains_key(shape) {
            let Some(before) = in_base.get(shape) else {
                continue;
            };
            let on_delete = rule_changed(before.on_delete, relationship.on_delete);
            let on_update = rule_changed(before.on_update, relationship.on_update);
            if on_delete || on_update {
                out.push(SchemaChange {
                    table: Some(relationship.source_entity),
                    live_table: Some(*live_table),
                    label: design
                        .entities
                        .get(&relationship.source_entity)
                        .map(|e| label(design, e))
                        .unwrap_or_default(),
                    side: Side::Design,
                    what: What::ForeignKeyRules {
                        relationship: relationship.id,
                        before: before.id,
                        on_delete,
                        on_update,
                        label: foreign_key_label(design, relationship),
                    },
                });
            }
            continue;
        }
        let side = match (base, in_base.contains_key(shape)) {
            (None, _) => Side::Conflict,
            (Some(_), true) => Side::Database,
            (Some(_), false) => Side::Design,
        };
        out.push(SchemaChange {
            table: Some(relationship.source_entity),
            live_table: Some(*live_table),
            label: design
                .entities
                .get(&relationship.source_entity)
                .map(|e| label(design, e))
                .unwrap_or_default(),
            side,
            what: What::ForeignKey {
                in_design: true,
                relationship: relationship.id,
                label: foreign_key_label(design, relationship),
            },
        });
    }
    for (shape, relationship) in &in_live {
        let Some(table) = live_to_design.get(&relationship.source_entity) else {
            continue;
        };
        if in_design.contains_key(shape) {
            continue;
        }
        let side = if in_base.contains_key(shape) {
            Side::Design
        } else {
            Side::Database
        };
        out.push(SchemaChange {
            table: Some(*table),
            live_table: Some(relationship.source_entity),
            label: design
                .entities
                .get(table)
                .map(|e| label(design, e))
                .unwrap_or_default(),
            side,
            what: What::ForeignKey {
                in_design: false,
                relationship: relationship.id,
                label: foreign_key_label(live, relationship),
            },
        });
    }
}

pub(super) fn foreign_key_label(diagram: &Diagram, relationship: &Relationship) -> String {
    let child = diagram.entities.get(&relationship.source_entity);
    let parent = diagram.entities.get(&relationship.target_entity);
    let columns: Vec<ColumnId> = relationship.column_pairs.iter().map(|(a, _)| *a).collect();
    format!(
        "{} ({}) -> {}",
        child.map_or("?", |e| e.name.as_str()),
        child
            .map(|e| column_names(e, &columns).join(", "))
            .unwrap_or_default(),
        parent.map_or("?", |e| e.name.as_str()),
    )
}

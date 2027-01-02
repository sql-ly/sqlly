//! Taking changes: the next design and the next base.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_diagram_model::{
    Column, ColumnId, ConstraintKind, Diagram, Entity, EntityId, NoteAnchor, Relationship,
    RelationshipId, RelationshipKind,
};
use uuid::Uuid;

use super::{
    Comparison, Decision, Pairing, SchemaChange, Side, What, accepts_null, keys::KeyShape,
    keys::foreign_keys, primary_key, same_name, schema_name, tables, types::same_live_type,
};

/// The outcome of [`resolve`].
#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    /// The design with the accepted database changes.
    pub design: Diagram,
    /// What to compare against next time.
    pub base: Diagram,
    /// Tables the database brought in; they have no position yet.
    pub added: Vec<EntityId>,
}

/// Applies `decisions` (by index into `comparison.changes`) and works out the
/// next base. A database change without a decision stays in the comparison.
/// The design's own changes, layout, notes and areas are kept.
#[must_use]
pub fn resolve(
    base: Option<&Diagram>,
    design: &Diagram,
    live: &Diagram,
    comparison: &Comparison,
    decisions: &BTreeMap<usize, Decision>,
) -> Resolved {
    let ids = LiveIds::new(base, design, live, &comparison.pairing);
    let mut next_design = design.clone();
    let mut next_base = base.map_or_else(
        || first_base(design, live, comparison, &ids),
        Diagram::clone,
    );
    let mut added = Vec::new();
    for (index, change) in comparison.changes.iter().enumerate() {
        let Some(decision) = decisions.get(&index) else {
            continue;
        };
        // Recording a one-sided database change as known without taking it
        // would make it look like something the design dropped.
        if change.side == Side::Design
            || (change.side == Side::Database && *decision == Decision::KeepDesign)
        {
            continue;
        }
        make_live(&mut next_base, change, live, &ids);
        if *decision == Decision::TakeDatabase {
            if let (What::Table { in_design: false }, Some(live_table)) =
                (&change.what, change.live_table)
            {
                added.push(ids.table(live_table));
            }
            make_live(&mut next_design, change, live, &ids);
        }
    }
    let open: Vec<&SchemaChange> = comparison
        .changes
        .iter()
        .enumerate()
        .filter(|(index, change)| change.side == Side::Conflict && !decisions.contains_key(index))
        .map(|(_, change)| change)
        .collect();
    settle(
        &mut next_base,
        &next_design,
        live,
        &comparison.pairing,
        &open,
    );
    Resolved {
        design: next_design,
        base: next_base,
        added,
    }
}

/// Records that the database already has a design-only change (a default, an
/// index, a unique constraint, a foreign key's rules, a type's length) after its own catalog entry
/// was read.
pub fn mark_applied(base: &mut Diagram, design: &Diagram, change: &SchemaChange) {
    if let What::ForeignKeyRules {
        relationship,
        before,
        ..
    } = &change.what
    {
        if let (Some(before), Some(now)) = (
            base.relationships.get_mut(before),
            design.relationships.get(relationship),
        ) {
            before.on_delete = now.on_delete;
            before.on_update = now.on_update;
        }
        return;
    }
    let Some(table) = change.table else { return };
    let Some(before) = base.entities.get_mut(&table) else {
        return;
    };
    let now = design.entities.get(&table);
    match &change.what {
        What::ColumnDefault { column, .. } => {
            if let (Some(before), Some(now)) = (
                before.column_data.get_mut(column),
                now.and_then(|t| t.column_data.get(column)),
            ) {
                before.default.clone_from(&now.default);
            }
        }
        What::ColumnType { column, .. } => {
            if let (Some(before), Some(now)) = (
                before.column_data.get_mut(column),
                now.and_then(|t| t.column_data.get(column)),
            ) {
                before.raw_type.clone_from(&now.raw_type);
                before.normalized_type.clone_from(&now.normalized_type);
            }
        }
        What::Index { index, .. } => match now.and_then(|t| t.indexes.get(index)) {
            Some(now) => {
                before.indexes.insert(*index, now.clone());
            }
            None => {
                before.indexes.remove(index);
            }
        },
        What::Unique { constraint, .. } => match now.and_then(|t| t.constraints.get(constraint)) {
            Some(now) => {
                before.constraints.insert(*constraint, now.clone());
            }
            None => {
                before.constraints.remove(constraint);
            }
        },
        _ => {}
    }
}

/// Live ids to the ids the design and base use.
struct LiveIds {
    tables: BTreeMap<EntityId, EntityId>,
    columns: BTreeMap<ColumnId, ColumnId>,
}

impl LiveIds {
    fn new(base: Option<&Diagram>, design: &Diagram, live: &Diagram, pairing: &Pairing) -> Self {
        let mut tables: BTreeMap<EntityId, EntityId> = BTreeMap::new();
        for (id, live_id) in &pairing.tables {
            // A design id wins over a base-only one for the same live table.
            if design.entities.contains_key(id) || !tables.contains_key(live_id) {
                tables.insert(*live_id, *id);
            }
        }
        let mut columns: BTreeMap<ColumnId, ColumnId> = BTreeMap::new();
        for (id, live_id) in &pairing.columns {
            columns.insert(*live_id, *id);
        }
        // Everything else keeps its derived id, unless a renamed table or
        // column still owns that id.
        let documents = || std::iter::once(design).chain(base);
        let table_ids: BTreeSet<Uuid> = documents()
            .flat_map(|d| d.entities.keys())
            .map(|id| id.as_uuid())
            .collect();
        let column_ids: BTreeSet<Uuid> = documents()
            .flat_map(|d| d.entities.values())
            .flat_map(|e| e.column_data.keys())
            .map(|id| id.as_uuid())
            .collect();
        for entity in tables_of(live) {
            tables.entry(entity.id).or_insert_with(|| {
                EntityId::new(free_id(entity.id.as_uuid(), &|id| table_ids.contains(&id)))
            });
            for column in entity.column_data.keys() {
                columns.entry(*column).or_insert_with(|| {
                    ColumnId::new(free_id(column.as_uuid(), &|id| column_ids.contains(&id)))
                });
            }
        }
        Self { tables, columns }
    }

    fn table(&self, live: EntityId) -> EntityId {
        self.tables.get(&live).copied().unwrap_or(live)
    }

    fn column(&self, live: ColumnId) -> ColumnId {
        self.columns.get(&live).copied().unwrap_or(live)
    }
}

fn tables_of(diagram: &Diagram) -> impl Iterator<Item = &Entity> {
    tables(diagram)
}

fn free_id(id: Uuid, taken: &dyn Fn(Uuid) -> bool) -> Uuid {
    let mut id = id;
    while taken(id) {
        id = Uuid::new_v5(&id, b"sqlly-design-again");
    }
    id
}

/// The base for a diagram that never had one: the database's side of every
/// pair, and nothing about what is on one side only, so that nothing can be
/// mistaken for a drop.
fn first_base(design: &Diagram, live: &Diagram, comparison: &Comparison, ids: &LiveIds) -> Diagram {
    let mut base = Diagram::new(design.id, design.name.clone(), design.dialect);
    base.sources.clone_from(&design.sources);
    base.schemas.clone_from(&design.schemas);
    let paired: BTreeSet<ColumnId> = comparison.pairing.columns.values().copied().collect();
    for live_id in comparison.pairing.tables.values() {
        insert_table(&mut base, live, *live_id, ids, Some(&paired));
    }
    // A foreign key only the database has is not in the design by choice or by
    // omission; nobody knows which, so it must not count as dropped.
    let shapes = foreign_keys(design, Some(&comparison.pairing));
    for (shape, relationship) in foreign_keys(live, None) {
        if shapes.contains_key(&shape) {
            insert_foreign_key(&mut base, live, relationship, ids);
        }
    }
    base
}

/// Makes `target` agree with the database about `change`.
fn make_live(target: &mut Diagram, change: &SchemaChange, live: &Diagram, ids: &LiveIds) {
    let live_table = change.live_table.and_then(|id| live.entities.get(&id));
    match &change.what {
        What::Table { in_design: true } => {
            if let Some(table) = change.table {
                remove_table(target, table);
            }
        }
        What::Table { in_design: false } => {
            if let Some(live_table) = live_table {
                insert_table(target, live, live_table.id, ids, None);
                for relationship in live.relationships.values() {
                    if relationship.source_entity == live_table.id
                        || relationship.target_entity == live_table.id
                    {
                        insert_foreign_key(target, live, relationship, ids);
                    }
                }
            }
        }
        What::Column {
            in_design: true,
            column,
            ..
        } => {
            if let Some(table) = change.table {
                remove_column(target, table, *column);
            }
        }
        What::Column {
            in_design: false,
            name,
            ..
        } => {
            let found = live_table.and_then(|t| {
                t.columns
                    .iter()
                    .position(|id| t.column_data.get(id).is_some_and(|c| c.name == *name))
                    .and_then(|at| t.column_data.get(&t.columns[at]).map(|c| (at, c)))
            });
            if let (Some((at, column)), Some(table)) = (
                found,
                change.table.and_then(|id| target.entities.get_mut(&id)),
            ) {
                let mut column = column.clone();
                column.id = ids.column(column.id);
                if table
                    .column_data
                    .insert(column.id, column.clone())
                    .is_none()
                {
                    table.columns.insert(at.min(table.columns.len()), column.id);
                }
                renumber(table);
            }
        }
        What::TableName { live, .. } => {
            if let Some(table) = change.table.and_then(|id| target.entities.get_mut(&id)) {
                table.name.clone_from(live);
            }
        }
        What::ColumnName { column, live, .. } => {
            if let Some(column) = column_mut(target, change.table, *column) {
                column.name.clone_from(live);
            }
        }
        What::ColumnType { column, .. } | What::ColumnNull { column, .. } => {
            let source = live_table
                .and_then(|t| t.column_data.values().find(|c| ids.column(c.id) == *column));
            if let (Some(source), Some(column)) =
                (source, column_mut(target, change.table, *column))
            {
                if matches!(change.what, What::ColumnNull { .. }) {
                    column.nullable = source.nullable;
                } else {
                    column.raw_type.clone_from(&source.raw_type);
                    column.normalized_type.clone_from(&source.normalized_type);
                    column.length = source.length;
                    column.precision = source.precision;
                    column.scale = source.scale;
                }
            }
        }
        What::PrimaryKey { .. } => {
            if let (Some(live_table), Some(table)) = (
                live_table,
                change.table.and_then(|id| target.entities.get_mut(&id)),
            ) {
                set_primary_key(table, live_table, ids);
            }
        }
        What::ForeignKey {
            in_design: true,
            relationship,
            ..
        } => {
            // The base holds the same key under the same id.
            remove_relationship(target, *relationship);
        }
        What::ForeignKey {
            in_design: false,
            relationship,
            ..
        } => {
            if let Some(relationship) = live.relationships.get(relationship) {
                insert_foreign_key(target, live, relationship, ids);
            }
        }
        // Always on the design's side.
        What::ColumnDefault { .. }
        | What::Index { .. }
        | What::Unique { .. }
        | What::ForeignKeyRules { .. } => {}
    }
}

fn column_mut(
    target: &mut Diagram,
    table: Option<EntityId>,
    column: ColumnId,
) -> Option<&mut Column> {
    target
        .entities
        .get_mut(&table?)?
        .column_data
        .get_mut(&column)
}

fn renumber(table: &mut Entity) {
    for (index, id) in table.columns.iter().enumerate() {
        if let Some(column) = table.column_data.get_mut(id) {
            column.ordinal = u32::try_from(index + 1).unwrap_or(u32::MAX);
        }
    }
}

fn set_primary_key(table: &mut Entity, live_table: &Entity, ids: &LiveIds) {
    table
        .constraints
        .retain(|_, c| c.kind != ConstraintKind::PrimaryKey);
    let Some(key) = live_table
        .constraints
        .values()
        .find(|c| c.kind == ConstraintKind::PrimaryKey)
    else {
        return;
    };
    let columns: Vec<ColumnId> = key.columns.iter().map(|id| ids.column(*id)).collect();
    // A key over a column the user chose not to take cannot be represented.
    if columns.iter().all(|id| table.column_data.contains_key(id)) {
        let mut key = key.clone();
        key.columns = columns;
        table.constraints.insert(key.id, key);
    }
}

/// Copies a live table under the design's ids. `only` limits the columns.
fn insert_table(
    target: &mut Diagram,
    live: &Diagram,
    live_id: EntityId,
    ids: &LiveIds,
    only: Option<&BTreeSet<ColumnId>>,
) {
    let Some(source) = live.entities.get(&live_id) else {
        return;
    };
    let mut entity = source.clone();
    entity.id = ids.table(live_id);
    entity.columns = source
        .columns
        .iter()
        .filter(|id| only.is_none_or(|only| only.contains(id)))
        .map(|id| ids.column(*id))
        .collect();
    entity.column_data = source
        .column_data
        .values()
        .filter(|c| only.is_none_or(|only| only.contains(&c.id)))
        .map(|c| {
            let mut column = c.clone();
            column.id = ids.column(c.id);
            (column.id, column)
        })
        .collect();
    entity.constraints.clear();
    entity.indexes.clear();
    set_primary_key(&mut entity, source, ids);
    renumber(&mut entity);

    // Reuse the target's schema of that name; imported schema ids agree, a
    // hand-made one does not.
    let name = schema_name(live, source.schema);
    let existing = target
        .schemas
        .values()
        .find(|s| same_name(live, &s.name, name))
        .map(|s| s.id);
    match (existing, live.schemas.get(&source.schema)) {
        (Some(id), _) => entity.schema = id,
        (None, Some(schema)) => {
            let mut schema = schema.clone();
            schema.source = schema.source.filter(|id| target.sources.contains_key(id));
            target.schemas.insert(schema.id, schema);
        }
        (None, None) => {}
    }
    entity.source_identity = entity
        .source_identity
        .filter(|identity| target.sources.contains_key(&identity.source));
    target.entities.insert(entity.id, entity);
}

fn insert_foreign_key(target: &mut Diagram, live: &Diagram, source: &Relationship, ids: &LiveIds) {
    if source.kind != RelationshipKind::ForeignKey {
        return;
    }
    let mut relationship = source.clone();
    relationship.source_entity = ids.table(source.source_entity);
    relationship.target_entity = ids.table(source.target_entity);
    relationship.column_pairs = source
        .column_pairs
        .iter()
        .map(|(a, b)| (ids.column(*a), ids.column(*b)))
        .collect();
    let has = |table: EntityId, column: ColumnId| {
        target
            .entities
            .get(&table)
            .is_some_and(|e| e.column_data.contains_key(&column))
    };
    let complete = relationship
        .column_pairs
        .iter()
        .all(|(a, b)| has(relationship.source_entity, *a) && has(relationship.target_entity, *b));
    if !complete {
        return;
    }
    let mut same = relationship.column_pairs.clone();
    same.sort();
    let already = target
        .relationships
        .values()
        .filter(|r| {
            r.kind == RelationshipKind::ForeignKey
                && r.source_entity == relationship.source_entity
                && r.target_entity == relationship.target_entity
        })
        .any(|r| {
            let mut pairs = r.column_pairs.clone();
            pairs.sort();
            pairs == same
        });
    if already {
        return;
    }
    relationship.id = RelationshipId::new(free_id(relationship.id.as_uuid(), &|id| {
        target.relationships.contains_key(&RelationshipId::new(id))
    }));
    // The table's own record of the key, which DDL export reads.
    let constraint = live
        .entities
        .get(&source.source_entity)
        .into_iter()
        .flat_map(|e| e.constraints.values())
        .find(|c| {
            matches!(&c.kind, ConstraintKind::ForeignKey { ref_entity, ref_columns, .. }
                if *ref_entity == source.target_entity
                    && c.columns.len() == source.column_pairs.len()
                    && c.columns
                        .iter()
                        .zip(ref_columns)
                        .all(|(a, b)| source.column_pairs.contains(&(*a, *b))))
        })
        .cloned();
    if let (Some(mut constraint), Some(table)) = (
        constraint,
        target.entities.get_mut(&relationship.source_entity),
    ) {
        for id in &mut constraint.columns {
            *id = ids.column(*id);
        }
        if let ConstraintKind::ForeignKey {
            ref_entity,
            ref_columns,
            ..
        } = &mut constraint.kind
        {
            *ref_entity = relationship.target_entity;
            for id in ref_columns {
                *id = ids.column(*id);
            }
        }
        table.constraints.insert(constraint.id, constraint);
    }
    target.relationships.insert(relationship.id, relationship);
}

fn remove_relationship(target: &mut Diagram, id: RelationshipId) {
    let Some(relationship) = target.relationships.remove(&id) else {
        return;
    };
    target.layout.edge_waypoints.remove(&id);
    if relationship.kind != RelationshipKind::ForeignKey {
        return;
    }
    if let Some(table) = target.entities.get_mut(&relationship.source_entity) {
        table.constraints.retain(|_, c| {
            !matches!(&c.kind, ConstraintKind::ForeignKey { ref_entity, ref_columns, .. }
                if *ref_entity == relationship.target_entity
                    && c.columns.len() == relationship.column_pairs.len()
                    && c.columns
                        .iter()
                        .zip(ref_columns)
                        .all(|(a, b)| relationship.column_pairs.contains(&(*a, *b))))
        });
    }
}

pub(super) fn remove_table(target: &mut Diagram, id: EntityId) {
    let related: Vec<RelationshipId> = target
        .relationships
        .values()
        .filter(|r| r.source_entity == id || r.target_entity == id)
        .map(|r| r.id)
        .collect();
    for relationship in related {
        remove_relationship(target, relationship);
    }
    target.entities.remove(&id);
    target.layout.positions.remove(&id);
    target.layout.sizes.remove(&id);
    target.layout.display_modes.remove(&id);
    target.layout.entity_colors.remove(&id);
    target.layout.z_order.retain(|entity| *entity != id);
    for area in target.areas.values_mut() {
        area.members.retain(|member| *member != id);
    }
    for note in target.notes.values_mut() {
        // The note is the user's; only its pin goes.
        if matches!(note.anchor, Some(NoteAnchor::Entity(e) | NoteAnchor::Column(e, _)) if e == id)
        {
            note.anchor = None;
        }
    }
}

pub(super) fn remove_column(target: &mut Diagram, table_id: EntityId, column: ColumnId) {
    let related: Vec<RelationshipId> = target
        .relationships
        .values()
        .filter(|r| {
            r.column_pairs.iter().any(|(a, b)| {
                (r.source_entity == table_id && *a == column)
                    || (r.target_entity == table_id && *b == column)
            })
        })
        .map(|r| r.id)
        .collect();
    for relationship in related {
        remove_relationship(target, relationship);
    }
    let Some(table) = target.entities.get_mut(&table_id) else {
        return;
    };
    table.columns.retain(|id| *id != column);
    table.column_data.remove(&column);
    table
        .constraints
        .retain(|_, c| !c.columns.contains(&column));
    table.indexes.retain(|_, index| {
        !index.includes.contains(&column)
            && !index.keys.iter().any(|key| key.column == Some(column))
    });
    renumber(table);
    for note in target.notes.values_mut() {
        if note.anchor == Some(NoteAnchor::Column(table_id, column)) {
            note.anchor = Some(NoteAnchor::Entity(table_id));
        }
    }
}

/// Where design and database already agree, the base follows them, so a
/// script that was run or a change made on both sides stops being news.
/// `open` are the conflicts nobody has decided: a table or column the base does
/// not know stays unknown while it has one, or the conflict would come back as
/// the design's own change.
fn settle(
    base: &mut Diagram,
    design: &Diagram,
    live: &Diagram,
    pairing: &Pairing,
    open: &[&SchemaChange],
) {
    let gone: Vec<EntityId> = tables(base)
        .filter(|e| {
            !design.entities.contains_key(&e.id)
                && !pairing
                    .tables
                    .get(&e.id)
                    .is_some_and(|id| live.entities.contains_key(id))
        })
        .map(|e| e.id)
        .collect();
    for id in gone {
        remove_table(base, id);
    }
    for table in tables(design) {
        let Some(live_table) = pairing
            .tables
            .get(&table.id)
            .and_then(|id| live.entities.get(id))
        else {
            continue;
        };
        if !base.entities.contains_key(&table.id) {
            if open.iter().any(|change| change.table == Some(table.id)) {
                continue;
            }
            // On both sides now. Start from what the bulk read can vouch for.
            let mut entity = table.clone();
            entity.columns.clear();
            entity.column_data.clear();
            entity.constraints.clear();
            entity.indexes.clear();
            if let (false, Some(schema)) = (
                base.schemas.contains_key(&entity.schema),
                design.schemas.get(&entity.schema),
            ) {
                base.schemas.insert(schema.id, schema.clone());
            }
            base.entities.insert(entity.id, entity);
        }
        let Some(before) = base.entities.get_mut(&table.id) else {
            continue;
        };
        if same_name(live, &table.name, &live_table.name) {
            before.name.clone_from(&table.name);
        }
        for column in table
            .columns
            .iter()
            .filter_map(|id| table.column_data.get(id))
        {
            let Some(live_column) = pairing
                .columns
                .get(&column.id)
                .and_then(|id| live_table.column_data.get(id))
            else {
                continue;
            };
            let Some(known) = before.column_data.get_mut(&column.id) else {
                if open.iter().any(|change| names_column(change, column.id)) {
                    continue;
                }
                let mut known = live_column.clone();
                known.id = column.id;
                known.default = None;
                if same_live_type(&column.raw_type, &live_column.raw_type) {
                    known.raw_type.clone_from(&column.raw_type);
                }
                before.columns.push(column.id);
                before.column_data.insert(column.id, known);
                continue;
            };
            if same_name(live, &column.name, &live_column.name) {
                known.name.clone_from(&column.name);
            }
            if accepts_null(table, column) == accepts_null(live_table, live_column) {
                known.nullable = column.nullable;
            }
            // Only when the type's name moved: a length the bulk read cannot
            // see is not agreement.
            if same_live_type(&column.raw_type, &live_column.raw_type)
                && !same_live_type(&known.raw_type, &live_column.raw_type)
            {
                known.raw_type.clone_from(&column.raw_type);
                known.normalized_type.clone_from(&column.normalized_type);
            }
        }
        let lost: Vec<ColumnId> = before
            .column_data
            .keys()
            .filter(|id| !table.column_data.contains_key(id) && !pairing.columns.contains_key(id))
            .copied()
            .collect();
        for column in lost {
            remove_column(base, table.id, column);
        }
        if let Some(before) = base.entities.get_mut(&table.id) {
            let token = |id: &ColumnId| pairing.columns.get(id).copied().unwrap_or(*id);
            let key: Vec<ColumnId> = primary_key(table).iter().map(token).collect();
            if key == primary_key(live_table) {
                before
                    .constraints
                    .retain(|_, c| c.kind != ConstraintKind::PrimaryKey);
                before.constraints.extend(
                    table
                        .constraints
                        .iter()
                        .filter(|(_, c)| c.kind == ConstraintKind::PrimaryKey)
                        .map(|(id, c)| (*id, c.clone())),
                );
            }
            renumber(before);
        }
    }
    settle_foreign_keys(base, design, live, pairing);
}

fn names_column(change: &SchemaChange, id: ColumnId) -> bool {
    match &change.what {
        What::ColumnName { column, .. }
        | What::ColumnType { column, .. }
        | What::ColumnNull { column, .. } => *column == id,
        _ => false,
    }
}

fn settle_foreign_keys(base: &mut Diagram, design: &Diagram, live: &Diagram, pairing: &Pairing) {
    let in_design = foreign_keys(design, Some(pairing));
    let in_live = foreign_keys(live, None);
    let stale: Vec<RelationshipId> = foreign_keys(base, Some(pairing))
        .iter()
        .filter(|(shape, _)| !in_design.contains_key(*shape) && !in_live.contains_key(*shape))
        .map(|(_, r)| r.id)
        .collect();
    for id in stale {
        remove_relationship(base, id);
    }
    let known: BTreeSet<KeyShape> = foreign_keys(base, Some(pairing)).into_keys().collect();
    for (shape, relationship) in in_design {
        if in_live.contains_key(&shape)
            && !known.contains(&shape)
            && base.entities.contains_key(&relationship.source_entity)
            && base.entities.contains_key(&relationship.target_entity)
        {
            base.relationships
                .insert(relationship.id, relationship.clone());
        }
    }
}

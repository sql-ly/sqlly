//! Three-way comparison of a design, the live database, and the database as
//! it looked at the last import (the *base*).
//!
//! With the base in hand a difference has a side: the design changed it, the
//! database changed it, or both did. Without one the comparison says so
//! instead of guessing, because a guess is what turns a refresh into a lost
//! edit and a migration script into a dropped column.
//!
//! Tables and columns are paired by identity first: a renamed column keeps
//! its id in the design and its old name in the base, so it is found under
//! its old name in the database. A name that merely exists in the database
//! and not in the design is only called dropped when the base proves the
//! design once had it.
//!
//! The live side is a bulk catalog read: tables, columns (type name, NULL,
//! identity), primary keys and foreign keys. Indexes, unique constraints and
//! defaults are not in it, so for those the comparison is design against base
//! and the script builder settles them against the table's own catalog entry.
//!
//! Pure: no clock, no random ids, no IO.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_diagram_model::{
    Column, ColumnId, Constraint, ConstraintId, ConstraintKind, DefaultExpr, Diagram, Entity,
    EntityId, EntityKind, GenerationKind, IndexId, RelationshipId, SchemaId,
};
use uuid::Uuid;

use crate::materialize::materialize_diagram;
use crate::result::ImportResult;

mod keys;
mod resolve;
mod types;

use keys::compare_foreign_keys;
pub use resolve::{Resolved, mark_applied, resolve};
pub use types::{is_widening, plain_type, same_type};
use types::{same_column, same_live_column, same_live_table, same_live_type, same_table};

/// Who made a difference.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    /// The design changed since the last import; the database did not.
    Design,
    /// The database changed since the last import; the design did not.
    Database,
    /// Both changed, or there is no import to decide with. A person decides.
    Conflict,
}

/// What a person decided about one difference.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Decision {
    /// Make the design equal to the database.
    TakeDatabase,
    /// Keep the design; the difference becomes a change to script.
    KeepDesign,
}

/// One difference. `in_design` means the thing exists in the design and not
/// in the database; otherwise it is the other way round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum What {
    /// A whole table exists on one side only.
    Table {
        /// True when only the design has it.
        in_design: bool,
    },
    /// The same table has two names.
    TableName {
        /// Its name in the database.
        live: String,
        /// Its name in the design.
        design: String,
    },
    /// A column exists on one side only.
    Column {
        /// True when only the design has it.
        in_design: bool,
        /// The column, in the design (or base) or in the live diagram.
        column: ColumnId,
        /// Its name.
        name: String,
    },
    /// The same column has two names.
    ColumnName {
        /// The design column.
        column: ColumnId,
        /// Its name in the database.
        live: String,
        /// Its name in the design.
        design: String,
    },
    /// The same column has two types.
    ColumnType {
        /// The design column.
        column: ColumnId,
        /// Its type in the database.
        live: String,
        /// Its type in the design.
        design: String,
    },
    /// The same column accepts NULL on one side only.
    ColumnNull {
        /// The design column.
        column: ColumnId,
        /// Whether the design accepts NULL.
        design_nullable: bool,
    },
    /// The design set, changed or cleared a default.
    ColumnDefault {
        /// The design column.
        column: ColumnId,
        /// The default in the design.
        design: Option<String>,
    },
    /// The primary keys differ. Column names, in key order.
    PrimaryKey {
        /// Key columns in the database.
        live: Vec<String>,
        /// Key columns in the design.
        design: Vec<String>,
    },
    /// A foreign key exists on one side only.
    ForeignKey {
        /// True when only the design has it.
        in_design: bool,
        /// The relationship, in the design (or base) or in the live diagram.
        relationship: RelationshipId,
        /// `child (columns) -> parent`.
        label: String,
    },
    /// The design changed what a foreign key does on delete or update. The
    /// bulk read does not carry the rules, so this is design against base,
    /// and a rule neither of them has is not known.
    ForeignKeyRules {
        /// The relationship in the design.
        relationship: RelationshipId,
        /// The same key in the base.
        before: RelationshipId,
        /// Whether the design changed the rule for delete.
        on_delete: bool,
        /// Whether the design changed the rule for update.
        on_update: bool,
        /// `child (columns) -> parent`.
        label: String,
    },
    /// The design added, changed or dropped an index.
    Index {
        /// True for an added or changed index, false for a dropped one.
        in_design: bool,
        /// The index in the design, or in the base when dropped.
        index: IndexId,
        /// Its name.
        name: String,
        /// The name of the index it replaces, when it changed.
        replaces: Option<String>,
    },
    /// The design added, changed or dropped a unique constraint.
    Unique {
        /// True for an added or changed constraint, false for a dropped one.
        in_design: bool,
        /// The constraint in the design, or in the base when dropped.
        constraint: ConstraintId,
        /// Its name, or its columns when it has none.
        name: String,
        /// The name of the constraint it replaces, when it changed.
        replaces: Option<String>,
    },
}

/// One difference between the design and the database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemaChange {
    /// The table in the design, or in the base when the design dropped it.
    pub table: Option<EntityId>,
    /// The table in the live diagram.
    pub live_table: Option<EntityId>,
    /// `schema.table`, as the design names it when it has the table.
    pub label: String,
    /// Who made the difference.
    pub side: Side,
    /// What differs.
    pub what: What,
}

impl SchemaChange {
    /// True when scripting this design change removes stored data.
    #[must_use]
    pub fn drops_data(&self) -> bool {
        match &self.what {
            What::Table { in_design } | What::Column { in_design, .. } => !in_design,
            What::ColumnType { live, design, .. } => !is_widening(live, design),
            _ => false,
        }
    }
}

/// A difference this module sees but will not turn into a statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ByHand {
    /// The design moved a table to another schema.
    SchemaMoved {
        /// The table's name.
        table: String,
        /// Schema in the database.
        from: String,
        /// Schema in the design.
        to: String,
    },
    /// The design turned identity on or off for a column.
    Identity {
        /// `schema.table`.
        table: String,
        /// The column's name.
        column: String,
    },
}

/// Which table and column of the live diagram is which in the design.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pairing {
    /// Design or base table to live table.
    pub tables: BTreeMap<EntityId, EntityId>,
    /// Design or base column to live column.
    pub columns: BTreeMap<ColumnId, ColumnId>,
}

/// Everything [`compare`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Comparison {
    /// The differences, tables first, in a stable order.
    pub changes: Vec<SchemaChange>,
    /// Differences to settle by hand.
    pub by_hand: Vec<ByHand>,
    /// How tables and columns were matched.
    pub pairing: Pairing,
    /// False when there was no earlier import to decide sides with.
    pub had_base: bool,
}

impl Comparison {
    /// How many changes are on `side`.
    #[must_use]
    pub fn count(&self, side: Side) -> usize {
        self.changes.iter().filter(|c| c.side == side).count()
    }
}

/// Why a design cannot be compared with a database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompareError {
    /// The design is written for another engine family.
    DialectMismatch,
}

/// The database as a diagram whose ids line up with `design`'s: the ids are
/// derived from the diagram id, the engine and the catalog name, so a renamed
/// database would otherwise share none of them.
///
/// # Errors
///
/// [`CompareError::DialectMismatch`] when the engines differ.
pub fn live_diagram(fresh: &ImportResult, design: &Diagram) -> Result<Diagram, CompareError> {
    if fresh.source.dialect != design.dialect {
        return Err(CompareError::DialectMismatch);
    }
    let mut fresh = fresh.clone();
    if let Some(source) = design.sources.values().next() {
        fresh.source.catalog.clone_from(&source.catalog);
    }
    Ok(materialize_diagram(&fresh, design.id, design.name.clone()).diagram)
}

/// Compares `design` with `live`, using `base` to decide who changed what.
#[must_use]
pub fn compare(base: Option<&Diagram>, design: &Diagram, live: &Diagram) -> Comparison {
    let pairing = pair(base, design, live);
    let mut out = Comparison {
        had_base: base.is_some(),
        ..Comparison::default()
    };
    let paired_live: BTreeSet<EntityId> = pairing.tables.values().copied().collect();

    for table in tables(design) {
        let base_table = base.and_then(|b| b.entities.get(&table.id));
        let label = label(design, table);
        let Some(live_table) = pairing
            .tables
            .get(&table.id)
            .and_then(|id| live.entities.get(id))
        else {
            let side = match (base, base_table) {
                (Some(_), None) => Side::Design,
                (Some(b), Some(before)) if same_table(design, table, b, before) => Side::Database,
                _ => Side::Conflict,
            };
            out.changes.push(SchemaChange {
                table: Some(table.id),
                live_table: None,
                label,
                side,
                what: What::Table { in_design: true },
            });
            continue;
        };
        let mut sink = Sink {
            out: &mut out.changes,
            table: Some(table.id),
            live_table: Some(live_table.id),
            label: &label,
        };
        if !same_name(live, &table.name, &live_table.name) {
            // Without a base only the derived id can pair two names, and that
            // proves the design did the renaming.
            let side = if base.is_none() {
                Side::Design
            } else {
                side_of(
                    base_table.map(|b| b.name == table.name),
                    base_table.map(|b| same_name(live, &b.name, &live_table.name)),
                )
            };
            sink.push(
                side,
                What::TableName {
                    live: live_table.name.clone(),
                    design: table.name.clone(),
                },
            );
        }
        compare_columns(
            base, base_table, table, live_table, &pairing, live, &mut sink,
        );
        compare_primary_key(base_table, table, live_table, &pairing, &mut sink);
        compare_design_only(base_table, table, &mut sink);

        let (design_schema, live_schema) = (
            schema_name(design, table.schema),
            schema_name(live, live_table.schema),
        );
        if !same_name(live, design_schema, live_schema) {
            out.by_hand.push(ByHand::SchemaMoved {
                table: table.name.clone(),
                from: live_schema.to_owned(),
                to: design_schema.to_owned(),
            });
        }
        for column in table.column_data.values() {
            let before = base_table.and_then(|b| b.column_data.get(&column.id));
            if before.is_some_and(|b| is_identity(b) != is_identity(column)) {
                out.by_hand.push(ByHand::Identity {
                    table: label.clone(),
                    column: column.name.clone(),
                });
            }
        }
    }

    for live_table in tables(live) {
        let dropped = base.and_then(|b| {
            pairing
                .tables
                .iter()
                .filter(|(id, to)| **to == live_table.id && !design.entities.contains_key(id))
                .find_map(|(id, _)| b.entities.get(id))
                .map(|before| (b, before))
        });
        let (table, side) = match dropped {
            Some((b, before)) if same_live_table(b, before, live, live_table) => {
                (Some(before.id), Side::Design)
            }
            Some((_, before)) => (Some(before.id), Side::Conflict),
            None if paired_live.contains(&live_table.id) => continue,
            None => (None, Side::Database),
        };
        out.changes.push(SchemaChange {
            table,
            live_table: Some(live_table.id),
            label: self::label(live, live_table),
            side,
            what: What::Table { in_design: false },
        });
    }

    compare_foreign_keys(base, design, live, &pairing, &mut out.changes);
    out.changes
        .sort_by(|a, b| (rank(&a.what), &a.label).cmp(&(rank(&b.what), &b.label)));
    out.pairing = pairing;
    out
}

/// Tables before their columns, columns before the keys that need them.
fn rank(what: &What) -> u8 {
    match what {
        What::Table { .. } => 0,
        What::TableName { .. } => 1,
        What::Column { .. } => 2,
        What::ColumnName { .. } => 3,
        What::ColumnType { .. } => 4,
        What::ColumnNull { .. } => 5,
        What::ColumnDefault { .. } => 6,
        What::PrimaryKey { .. } => 7,
        What::Unique { .. } => 8,
        What::Index { .. } => 9,
        What::ForeignKey { .. } | What::ForeignKeyRules { .. } => 10,
    }
}

struct Sink<'a> {
    out: &'a mut Vec<SchemaChange>,
    table: Option<EntityId>,
    live_table: Option<EntityId>,
    label: &'a str,
}

impl Sink<'_> {
    fn push(&mut self, side: Side, what: What) {
        self.out.push(SchemaChange {
            table: self.table,
            live_table: self.live_table,
            label: self.label.to_owned(),
            side,
            what,
        });
    }
}

/// The side of a value that differs, from whether each side still equals the
/// base. `None` is "the base does not have it".
fn side_of(design_unchanged: Option<bool>, live_unchanged: Option<bool>) -> Side {
    match (design_unchanged, live_unchanged) {
        (Some(true), Some(false)) => Side::Database,
        (Some(false), Some(true)) => Side::Design,
        _ => Side::Conflict,
    }
}

fn tables(diagram: &Diagram) -> impl Iterator<Item = &Entity> {
    diagram
        .entities
        .values()
        .filter(|entity| entity.kind == EntityKind::Table)
}

fn schema_name(diagram: &Diagram, id: SchemaId) -> &str {
    diagram.schemas.get(&id).map_or("", |s| s.name.as_str())
}

fn label(diagram: &Diagram, entity: &Entity) -> String {
    match schema_name(diagram, entity.schema) {
        "" => entity.name.clone(),
        schema => format!("{schema}.{}", entity.name),
    }
}

fn fold(diagram: &Diagram, name: &str) -> String {
    diagram.dialect.identifier_policy().fold(name)
}

fn same_name(diagram: &Diagram, a: &str, b: &str) -> bool {
    a == b || fold(diagram, a) == fold(diagram, b)
}

fn table_key(diagram: &Diagram, entity: &Entity) -> (String, String) {
    (
        fold(diagram, schema_name(diagram, entity.schema)),
        fold(diagram, &entity.name),
    )
}

fn is_identity(column: &Column) -> bool {
    matches!(
        column.generation,
        Some(GenerationKind::Identity | GenerationKind::GeneratedAlways)
    )
}

fn default_text(column: &Column) -> Option<String> {
    match &column.default {
        Some(DefaultExpr::Literal(text) | DefaultExpr::Expression(text)) => Some(text.clone()),
        None => None,
    }
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

fn pair(base: Option<&Diagram>, design: &Diagram, live: &Diagram) -> Pairing {
    let by_name: BTreeMap<(String, String), EntityId> = tables(live)
        .map(|entity| (table_key(live, entity), entity.id))
        .collect();
    let before: BTreeMap<EntityId, (String, String)> = match base {
        Some(base) => tables(base)
            .map(|table| (table.id, table_key(base, table)))
            .collect(),
        None => tables(design)
            .filter_map(|table| live.entities.get(&table.id))
            .filter(|table| table.kind == EntityKind::Table)
            .map(|table| (table.id, table_key(live, table)))
            .collect(),
    };
    let now = tables(design)
        .map(|table| (table.id, table_key(design, table)))
        .collect();
    let renamed = already_renamed(&before, &now, |name| by_name.contains_key(name));
    let mut used: BTreeSet<EntityId> = BTreeSet::new();
    let mut out = Pairing::default();
    let mut claim = |table: EntityId, found: Option<EntityId>| {
        if let Some(live_id) = found
            && !out.tables.contains_key(&table)
            && used.insert(live_id)
        {
            out.tables.insert(table, live_id);
        }
    };

    for table in &renamed {
        let found = now.get(table).and_then(|name| by_name.get(name)).copied();
        claim(*table, found);
    }
    if let Some(base) = base {
        // Everything the last import saw, under the name it had then. This
        // includes tables the design has since dropped, except where the
        // design put a new table under the same name: that is one table to
        // compare, not one to drop and one to create.
        let reused: BTreeSet<(String, String)> = tables(design)
            .filter(|table| !base.entities.contains_key(&table.id))
            .map(|table| table_key(design, table))
            .collect();
        for before in tables(base) {
            if !design.entities.contains_key(&before.id)
                && reused.contains(&table_key(base, before))
            {
                continue;
            }
            let found = by_name.get(&table_key(base, before)).copied();
            claim(before.id, found);
        }
    } else {
        // No import to go by, but an imported table's id is derived from the
        // name it was imported under, so a rename is still known.
        for table in tables(design) {
            let found = live
                .entities
                .get(&table.id)
                .filter(|e| e.kind == EntityKind::Table)
                .map(|e| e.id);
            claim(table.id, found);
        }
    }
    // Then by the name the design uses now: a table added on both sides, or a
    // rename that has already been run.
    for table in tables(design) {
        let found = by_name.get(&table_key(design, table)).copied();
        claim(table.id, found);
    }

    let pairs: Vec<(EntityId, EntityId)> = out.tables.iter().map(|(a, b)| (*a, *b)).collect();
    for (table, live_table) in pairs {
        let Some(live_table) = live.entities.get(&live_table) else {
            continue;
        };
        pair_columns(
            base.map(|b| b.entities.get(&table)),
            design.entities.get(&table),
            live_table,
            live,
            &mut out.columns,
        );
    }
    out
}

/// What the design renamed and the database has under the new name already,
/// while something else in the design took the old name: that name now finds
/// the other one. `before` holds the names the database had, by design id. A
/// new name that was somebody else's before proves nothing until that one is
/// known to have moved on.
fn already_renamed<I: Copy + Ord, N: Ord>(
    before: &BTreeMap<I, N>,
    now: &BTreeMap<I, N>,
    in_live: impl Fn(&N) -> bool,
) -> BTreeSet<I> {
    let owners: BTreeMap<&N, I> = before.iter().map(|(id, name)| (name, *id)).collect();
    let taken: BTreeSet<&N> = now.values().collect();
    let mut found = BTreeSet::new();
    loop {
        let more: Vec<I> = before
            .iter()
            .filter(|(id, old)| {
                !found.contains(*id)
                    && taken.contains(old)
                    && now.get(*id).is_some_and(|new| {
                        new != *old
                            && in_live(new)
                            && owners.get(&new).is_none_or(|owner| found.contains(owner))
                    })
            })
            .map(|(id, _)| *id)
            .collect();
        if more.is_empty() {
            return found;
        }
        found.extend(more);
    }
}

/// `base` is `None` without a base and `Some(None)` when the base exists but
/// never had this table.
fn pair_columns(
    base: Option<Option<&Entity>>,
    design: Option<&Entity>,
    live_table: &Entity,
    live: &Diagram,
    out: &mut BTreeMap<ColumnId, ColumnId>,
) {
    let by_name: BTreeMap<String, ColumnId> = live_table
        .column_data
        .values()
        .map(|c| (fold(live, &c.name), c.id))
        .collect();
    let before: BTreeMap<ColumnId, String> = match base {
        Some(before) => before
            .iter()
            .flat_map(|t| t.column_data.values())
            .map(|c| (c.id, fold(live, &c.name)))
            .collect(),
        None => design
            .iter()
            .flat_map(|t| t.column_data.keys())
            .filter_map(|id| live_table.column_data.get(id))
            .map(|c| (c.id, fold(live, &c.name)))
            .collect(),
    };
    let now: BTreeMap<ColumnId, String> = design
        .iter()
        .flat_map(|t| t.column_data.values())
        .map(|c| (c.id, fold(live, &c.name)))
        .collect();
    let renamed = already_renamed(&before, &now, |name| by_name.contains_key(name));
    let mut used: BTreeSet<ColumnId> = BTreeSet::new();
    let mut claim = |column: ColumnId, found: Option<ColumnId>| {
        if let Some(live_id) = found
            && !out.contains_key(&column)
            && used.insert(live_id)
        {
            out.insert(column, live_id);
        }
    };
    for column in &renamed {
        let found = now.get(column).and_then(|name| by_name.get(name));
        claim(*column, found.copied());
    }
    match base {
        Some(Some(before)) => {
            // As for tables: a new column under a dropped one's name is the
            // same column to compare.
            let reused: BTreeSet<String> = design
                .iter()
                .flat_map(|t| t.column_data.values())
                .filter(|c| !before.column_data.contains_key(&c.id))
                .map(|c| fold(live, &c.name))
                .collect();
            for column in before.column_data.values() {
                let kept = design.is_some_and(|t| t.column_data.contains_key(&column.id));
                if !kept && reused.contains(&fold(live, &column.name)) {
                    continue;
                }
                claim(column.id, by_name.get(&fold(live, &column.name)).copied());
            }
        }
        Some(None) => {}
        None => {
            for column in design.iter().flat_map(|t| t.column_data.values()) {
                claim(
                    column.id,
                    live_table.column_data.get(&column.id).map(|c| c.id),
                );
            }
        }
    }
    for column in design.iter().flat_map(|t| t.column_data.values()) {
        claim(column.id, by_name.get(&fold(live, &column.name)).copied());
    }
}

// ---------------------------------------------------------------------------
// Columns, keys and the design-only parts
// ---------------------------------------------------------------------------

fn compare_columns(
    base: Option<&Diagram>,
    base_table: Option<&Entity>,
    table: &Entity,
    live_table: &Entity,
    pairing: &Pairing,
    live: &Diagram,
    sink: &mut Sink<'_>,
) {
    let mut paired_live: BTreeSet<ColumnId> = BTreeSet::new();
    for column in table
        .columns
        .iter()
        .filter_map(|id| table.column_data.get(id))
    {
        let before = base_table.and_then(|b| b.column_data.get(&column.id));
        let Some(live_column) = pairing
            .columns
            .get(&column.id)
            .and_then(|id| live_table.column_data.get(id))
        else {
            let side = match (base_table, before) {
                (Some(_), None) => Side::Design,
                (Some(_), Some(before)) if same_column(column, before) => Side::Database,
                _ => Side::Conflict,
            };
            sink.push(
                side,
                What::Column {
                    in_design: true,
                    column: column.id,
                    name: column.name.clone(),
                },
            );
            continue;
        };
        paired_live.insert(live_column.id);
        if !same_name(live, &column.name, &live_column.name) {
            let side = if base.is_none() {
                Side::Design
            } else {
                side_of(
                    before.map(|b| b.name == column.name),
                    before.map(|b| same_name(live, &b.name, &live_column.name)),
                )
            };
            sink.push(
                side,
                What::ColumnName {
                    column: column.id,
                    live: live_column.name.clone(),
                    design: column.name.clone(),
                },
            );
        }
        let design_kept = before.map(|b| same_type(&column.raw_type, &b.raw_type));
        let live_kept = before.map(|b| same_live_type(&b.raw_type, &live_column.raw_type));
        let differs = !same_live_type(&column.raw_type, &live_column.raw_type)
            || (design_kept == Some(false) && live_kept == Some(true));
        if differs {
            sink.push(
                side_of(design_kept, live_kept),
                What::ColumnType {
                    column: column.id,
                    live: live_column.raw_type.clone(),
                    design: column.raw_type.clone(),
                },
            );
        }
        let design_nullable = accepts_null(table, column);
        let live_nullable = accepts_null(live_table, live_column);
        if design_nullable != live_nullable {
            let before = base_table
                .zip(before)
                .map(|(table, column)| accepts_null(table, column));
            sink.push(
                side_of(
                    before.map(|b| b == design_nullable),
                    before.map(|b| b == live_nullable),
                ),
                What::ColumnNull {
                    column: column.id,
                    design_nullable,
                },
            );
        }
    }
    for live_column in live_table
        .columns
        .iter()
        .filter_map(|id| live_table.column_data.get(id))
        .filter(|c| !paired_live.contains(&c.id))
    {
        let dropped = base_table.and_then(|b| {
            b.column_data.values().find(|before| {
                pairing.columns.get(&before.id) == Some(&live_column.id)
                    && !table.column_data.contains_key(&before.id)
            })
        });
        let (column, side) = match dropped {
            Some(before) if same_live_column(before, live_column) => (before.id, Side::Design),
            Some(before) => (before.id, Side::Conflict),
            None => (live_column.id, Side::Database),
        };
        sink.push(
            side,
            What::Column {
                in_design: false,
                column,
                name: live_column.name.clone(),
            },
        );
    }
}

fn primary_key(table: &Entity) -> &[ColumnId] {
    table
        .constraints
        .values()
        .find(|c| c.kind == ConstraintKind::PrimaryKey)
        .map_or(&[], |c| c.columns.as_slice())
}

/// Whether a column can hold NULL. A primary key column cannot, whatever a
/// drawn one says.
#[must_use]
pub fn accepts_null(table: &Entity, column: &Column) -> bool {
    column.nullable && !primary_key(table).contains(&column.id)
}

fn column_names(table: &Entity, ids: &[ColumnId]) -> Vec<String> {
    ids.iter()
        .filter_map(|id| table.column_data.get(id))
        .map(|c| c.name.clone())
        .collect()
}

fn compare_primary_key(
    base_table: Option<&Entity>,
    table: &Entity,
    live_table: &Entity,
    pairing: &Pairing,
    sink: &mut Sink<'_>,
) {
    let token = |id: &ColumnId| pairing.columns.get(id).copied().unwrap_or(*id);
    let design_key: Vec<ColumnId> = primary_key(table).iter().map(token).collect();
    let live_key = primary_key(live_table).to_vec();
    if design_key == live_key {
        return;
    }
    let base_key: Option<Vec<ColumnId>> =
        base_table.map(|b| primary_key(b).iter().map(token).collect());
    sink.push(
        side_of(
            base_key.as_ref().map(|b| *b == design_key),
            base_key.as_ref().map(|b| *b == live_key),
        ),
        What::PrimaryKey {
            live: column_names(live_table, primary_key(live_table)),
            design: column_names(table, primary_key(table)),
        },
    );
}

/// Defaults, unique constraints and indexes: the bulk read does not carry
/// them, so the only evidence is what the design changed since the base.
fn compare_design_only(base_table: Option<&Entity>, table: &Entity, sink: &mut Sink<'_>) {
    for column in table
        .columns
        .iter()
        .filter_map(|id| table.column_data.get(id))
    {
        let before = base_table.and_then(|b| b.column_data.get(&column.id));
        let design = default_text(column);
        // A column the base never had is created whole, default included.
        if let Some(before) = before
            && default_text(before) != design
        {
            sink.push(
                Side::Design,
                What::ColumnDefault {
                    column: column.id,
                    design,
                },
            );
        }
    }
    let unique = |entity: &Entity| -> BTreeMap<ConstraintId, Constraint> {
        entity
            .constraints
            .iter()
            .filter(|(_, c)| c.kind == ConstraintKind::Unique)
            .map(|(id, c)| (*id, c.clone()))
            .collect()
    };
    let now = unique(table);
    let then = base_table.map(unique).unwrap_or_default();
    for (id, constraint) in &now {
        let before = then.get(id);
        if before != Some(constraint) {
            sink.push(
                Side::Design,
                What::Unique {
                    in_design: true,
                    constraint: *id,
                    name: unique_name(table, constraint),
                    replaces: before
                        .zip(base_table)
                        .map(|(before, entity)| unique_name(entity, before)),
                },
            );
        }
    }
    for (id, before) in then.iter().filter(|(id, _)| !now.contains_key(id)) {
        sink.push(
            Side::Design,
            What::Unique {
                in_design: false,
                constraint: *id,
                name: base_table.map_or_else(String::new, |entity| unique_name(entity, before)),
                replaces: None,
            },
        );
    }
    for (id, index) in &table.indexes {
        let before = base_table.and_then(|b| b.indexes.get(id));
        if before != Some(index) {
            sink.push(
                Side::Design,
                What::Index {
                    in_design: true,
                    index: *id,
                    name: index.name.clone(),
                    replaces: before.map(|b| b.name.clone()),
                },
            );
        }
    }
    for (id, before) in base_table.iter().flat_map(|b| &b.indexes) {
        if !table.indexes.contains_key(id) {
            sink.push(
                Side::Design,
                What::Index {
                    in_design: false,
                    index: *id,
                    name: before.name.clone(),
                    replaces: None,
                },
            );
        }
    }
}

/// The name a unique constraint is scripted under.
#[must_use]
pub fn unique_name(table: &Entity, constraint: &Constraint) -> String {
    match constraint.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => short_name(&format!(
            "UQ_{}_{}",
            table.name,
            column_names(table, &constraint.columns).join("_")
        )),
    }
}

/// `name` cut to a length every engine accepts, with a stable suffix so two
/// long names that share a start stay different.
#[must_use]
pub fn short_name(name: &str) -> String {
    const MAX: usize = 60;
    if name.len() <= MAX {
        return name.to_owned();
    }
    let mut end = MAX - 9;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    let tag = Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes())
        .simple()
        .to_string();
    format!("{}_{}", &name[..end], &tag[..8])
}

#[cfg(test)]
mod tests;

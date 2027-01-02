//! The migration script for a diagram's own changes.
//!
//! Every statement about an existing table comes from `sqlly_services::alter`
//! over that table's own catalog entry, with only the design's changes laid
//! on top. What a diagram does not hold is therefore never in the difference
//! and never in the script. Renames run first, under the old names, so a
//! renamed thing is the same thing for every later step.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use sqlly_core::DatabaseType;
use sqlly_diagram_introspection::design_diff::{
    Comparison, SchemaChange, Side, What, accepts_null, is_widening, same_type, short_name,
    unique_name,
};
use sqlly_diagram_model::{
    Column, ColumnId, ConstraintKind, Diagram, Entity, EntityId, EntityKind, GenerationKind, Index,
    Relationship, RelationshipId, RelationshipKind, SortDirection,
};
use sqlly_lang::sqlmodel::{ConnectionKind, Dialect as Family};
use sqlly_services::alter::{
    ColumnDef, DraftColumn, ForeignKeyDef, IndexDef, RenderOptions, TableDraft, TableSnapshot,
    column_default_sql, diff, mysql_restating_loses, render, render_create_tables,
    renders_from_snapshot,
};

mod last_steps;
mod parts;
pub(super) use parts::moved_since;
use parts::*;

/// What a migration script is made from.
pub(super) struct ScriptInput<'a> {
    pub db: DatabaseType,
    pub database: &'a str,
    pub design: &'a Diagram,
    pub live: &'a Diagram,
    pub comparison: &'a Comparison,
    /// Conflicts (by index) the user settled in favour of the design.
    pub keep_design: &'a BTreeSet<usize>,
    /// The catalog entry of every table in [`tables_to_read`].
    pub snapshots: &'a BTreeMap<EntityId, TableSnapshot>,
    /// Write the steps that lose data as statements instead of comments.
    pub include_destructive: bool,
}

#[derive(Debug, Default)]
pub(super) struct MigrationScript {
    pub sql: String,
    /// Changes (by index) the database turned out to have already.
    pub applied: Vec<usize>,
    /// Steps that lose data.
    pub destructive: usize,
    /// Changes the script leaves to a person.
    pub by_hand: usize,
    /// True when there is at least one statement, commented or not.
    pub has_steps: bool,
}

/// The changes a script covers.
pub(super) fn scripted<'a>(
    comparison: &'a Comparison,
    keep_design: &'a BTreeSet<usize>,
) -> impl Iterator<Item = (usize, &'a SchemaChange)> {
    comparison
        .changes
        .iter()
        .enumerate()
        .filter(move |(index, change)| match change.side {
            Side::Design => true,
            Side::Conflict => keep_design.contains(index),
            Side::Database => false,
        })
}

/// The live tables whose catalog entries the script needs, as
/// `(live id, schema, table)`.
pub(super) fn tables_to_read(
    db: DatabaseType,
    live: &Diagram,
    comparison: &Comparison,
    keep_design: &BTreeSet<usize>,
) -> Vec<(EntityId, Option<String>, String)> {
    let ids: BTreeSet<EntityId> = scripted(comparison, keep_design)
        .filter_map(|(_, change)| change.live_table)
        .collect();
    ids.into_iter()
        .filter_map(|id| {
            let table = live.entities.get(&id)?;
            Some((id, schema_of(db, live, table), table.name.clone()))
        })
        .collect()
}

/// One existing (or just created) table while the script is being built.
/// `now` is the table as the statements written so far leave it.
struct Work<'a> {
    now: TableSnapshot,
    changes: Vec<(usize, &'a SchemaChange)>,
    renamed: bool,
}

struct Builder<'a> {
    input: &'a ScriptInput<'a>,
    options: RenderOptions,
    work: BTreeMap<EntityId, Work<'a>>,
    /// Names in force after the rename steps, by design id.
    tables: BTreeMap<EntityId, (Option<String>, String)>,
    columns: BTreeMap<ColumnId, String>,
    /// Tables this script creates, by design id.
    created: BTreeSet<EntityId>,
    safe: String,
    destructive: String,
    by_hand: Vec<String>,
    warnings: Vec<String>,
    applied: Vec<usize>,
    /// What a dropped key does on delete and update when it comes back.
    rules: BTreeMap<RelationshipId, [Option<String>; 2]>,
    lossy_steps: usize,
}

pub(super) fn build(input: &ScriptInput<'_>) -> MigrationScript {
    let mut work: BTreeMap<EntityId, Work<'_>> = BTreeMap::new();
    for (index, change) in scripted(input.comparison, input.keep_design) {
        let Some(live) = change.live_table else {
            continue;
        };
        if let Some(entry) = work.get_mut(&live) {
            entry.changes.push((index, change));
        } else if let Some(snapshot) = input.snapshots.get(&live) {
            let mut now = snapshot.clone();
            // Views are left alone. Dropping and recreating them would lose
            // their grants; an engine that needs it refuses the statement.
            now.dependent_views.clear();
            work.insert(
                live,
                Work {
                    now,
                    changes: vec![(index, change)],
                    renamed: false,
                },
            );
        }
    }
    let mut builder = Builder {
        input,
        options: RenderOptions::default(),
        work,
        tables: BTreeMap::new(),
        columns: BTreeMap::new(),
        created: BTreeSet::new(),
        safe: String::new(),
        destructive: String::new(),
        by_hand: Vec::new(),
        warnings: Vec::new(),
        applied: Vec::new(),
        rules: BTreeMap::new(),
        lossy_steps: 0,
    };
    builder.name_everything();
    builder.leave_out_unrenamable();
    if !builder.rebuilds() {
        builder.drop_foreign_keys();
    }
    builder.rename();
    builder.create_tables();
    builder.alter_tables();
    if !builder.rebuilds() {
        builder.add_foreign_keys();
    }
    builder.lose_data();
    builder.finish()
}

impl<'a> Builder<'a> {
    fn db(&self) -> DatabaseType {
        self.input.db
    }

    /// SQLite changes keys and types by rebuilding the table.
    fn rebuilds(&self) -> bool {
        self.db().family() == Family::Sqlite
    }

    /// The names every design table and column has once the renames ran. A
    /// rename that is not scripted keeps the server's name throughout.
    fn name_everything(&mut self) {
        let input = self.input;
        for table in input.design.entities.values() {
            let live = input
                .comparison
                .pairing
                .tables
                .get(&table.id)
                .and_then(|id| input.live.entities.get(id));
            let name = match live {
                Some(live) => (schema_of(input.db, input.live, live), live.name.clone()),
                None => (schema_of(input.db, input.design, table), table.name.clone()),
            };
            self.tables.insert(table.id, name);
            for column in table.column_data.values() {
                let live = live.and_then(|t| {
                    let id = input.comparison.pairing.columns.get(&column.id)?;
                    t.column_data.get(id)
                });
                self.columns
                    .insert(column.id, live.unwrap_or(column).name.clone());
            }
        }
        for (_, change) in scripted(input.comparison, input.keep_design) {
            match &change.what {
                What::TableName { live, design } => {
                    let schema = change
                        .table
                        .and_then(|id| self.tables.get(&id))
                        .and_then(|(schema, _)| schema.clone());
                    let taken = input.live.entities.values().any(|e| {
                        Some(e.id) != change.live_table
                            && e.name.eq_ignore_ascii_case(design)
                            && schema_of(input.db, input.live, e) == schema
                    });
                    if taken {
                        self.by_hand.push(format!(
                            "Table {live} cannot be renamed to {design}: that name is in use. Rename or drop the other table first."
                        ));
                    } else if let Some(entry) = change.table.and_then(|id| self.tables.get_mut(&id))
                    {
                        entry.1.clone_from(design);
                    }
                }
                What::ColumnName {
                    column,
                    live,
                    design,
                } => {
                    let taken = change
                        .live_table
                        .and_then(|id| input.live.entities.get(&id))
                        .is_some_and(|t| {
                            t.column_data
                                .values()
                                .any(|c| c.name != *live && c.name.eq_ignore_ascii_case(design))
                        });
                    if taken {
                        self.by_hand.push(format!(
                            "Column {}.{live} cannot be renamed to {design}: that name is in use. Rename or drop the other column first.",
                            change.label
                        ));
                    } else {
                        self.columns.insert(*column, design.clone());
                    }
                }
                _ => {}
            }
        }
    }

    fn names(&self, ids: &[ColumnId]) -> Vec<String> {
        ids.iter()
            .filter_map(|id| self.columns.get(id).cloned())
            .collect()
    }

    fn live_ids(&self) -> Vec<EntityId> {
        self.work.keys().copied().collect()
    }

    fn changes(&self, live: EntityId) -> Vec<(usize, &'a SchemaChange)> {
        self.work
            .get(&live)
            .map(|w| w.changes.clone())
            .unwrap_or_default()
    }

    /// The statements that turn `live` into `draft`, or `None` when there is
    /// nothing to do or the engine cannot do it.
    fn step(&mut self, live: EntityId, draft: &TableDraft) -> Option<String> {
        let db = self.db();
        let rebuilds = self.rebuilds();
        let work = self.work.get_mut(&live)?;
        let mut set = diff(&work.now, draft);
        let name = qualified_plain(&work.now);
        self.by_hand.extend(
            std::mem::take(&mut set.manual_review)
                .into_iter()
                .map(|text| format!("{name}: {text}")),
        );
        if set.changes.is_empty() {
            return None;
        }
        if rebuilds && set.changes.iter().any(needs_rebuild) {
            // Writing the table anew needs settings that only work outside
            // this script's transaction.
            self.by_hand.push(format!(
                "{name}: SQLite has to write this table anew for the remaining changes, which is not scripted here. Use Edit Structure for them."
            ));
            return None;
        }
        match render(db, &work.now, draft, &set, &self.options) {
            Ok(script) => {
                work.now = snapshot_after(&work.now, draft);
                // Most renderers print their warnings above the statements.
                self.warnings.extend(
                    script
                        .warnings
                        .iter()
                        .filter(|w| !script.sql.contains(w.as_str()))
                        .map(|w| format!("{name}: {w}")),
                );
                Some(strip_header(&script.sql))
            }
            Err(error) => {
                self.by_hand.push(format!("{name}: {error}"));
                None
            }
        }
    }

    fn safe_step(&mut self, live: EntityId, draft: &TableDraft) {
        if let Some(sql) = self.step(live, draft) {
            self.safe.push_str(&sql);
            self.safe.push('\n');
        }
    }

    // -- the steps, in the order they run ----------------------------------

    fn drop_foreign_keys(&mut self) {
        for live in self.live_ids() {
            let Some(work) = self.work.get(&live) else {
                continue;
            };
            let mut draft = draft_of(&work.now);
            self.leave_out_foreign_keys(live, &mut draft);
            // Other rules mean another key: no engine changes them in place.
            let unread = work.now.foreign_key_rules_unread;
            for (index, change) in self.changes(live) {
                let What::ForeignKeyRules {
                    relationship,
                    label,
                    ..
                } = &change.what
                else {
                    continue;
                };
                match self.wanted_rules(&draft, &change.what) {
                    _ if unread => self.unread_rules_by_hand(label),
                    Some((at, wanted)) if same_rules(&draft.foreign_keys[at], &wanted) => {
                        self.applied.push(index);
                    }
                    Some((at, wanted)) => {
                        draft.foreign_keys.remove(at);
                        self.rules
                            .insert(*relationship, [wanted.on_delete, wanted.on_update]);
                    }
                    None => self.rules_by_hand(label),
                }
            }
            self.safe_step(live, &draft);
        }
    }

    fn rules_by_hand(&mut self, label: &str) {
        self.by_hand.push(format!(
            "Foreign key {label}: change what it does on delete and update by hand."
        ));
    }

    fn unread_rules_by_hand(&mut self, label: &str) {
        self.by_hand.push(format!(
            "Foreign key {label}: change what it does on delete and update by hand; what it does now could not be read from the database."
        ));
    }

    /// Where the database's copy of a changed key is in `draft`, and that key
    /// with the changed rules. A rule nobody changed stays as it is there.
    fn wanted_rules(&self, draft: &TableDraft, change: &What) -> Option<(usize, ForeignKeyDef)> {
        let What::ForeignKeyRules {
            relationship,
            on_delete,
            on_update,
            ..
        } = change
        else {
            return None;
        };
        let input = self.input;
        let pairing = &input.comparison.pairing;
        let mut twin = input.design.relationships.get(relationship)?.clone();
        twin.source_entity = *pairing.tables.get(&twin.source_entity)?;
        twin.target_entity = *pairing.tables.get(&twin.target_entity)?;
        for (child, parent) in &mut twin.column_pairs {
            *child = *pairing.columns.get(&*child)?;
            *parent = *pairing.columns.get(&*parent)?;
        }
        let key = live_foreign_key(input.db, input.live, &twin)?;
        let at = draft.foreign_keys.iter().position(|k| same_key(k, &key))?;
        let mut wanted = draft.foreign_keys[at].clone();
        if *on_delete {
            wanted.on_delete = twin.on_delete.and_then(action);
        }
        if *on_update {
            wanted.on_update = twin.on_update.and_then(action);
        }
        Some((at, wanted))
    }

    fn leave_out_foreign_keys(&self, live: EntityId, draft: &mut TableDraft) {
        for (_, change) in self.changes(live) {
            if let What::ForeignKey {
                in_design: false,
                relationship,
                ..
            } = &change.what
                && let Some(gone) = self
                    .input
                    .live
                    .relationships
                    .get(relationship)
                    .and_then(|r| live_foreign_key(self.input.db, self.input.live, r))
            {
                draft.foreign_keys.retain(|fk| !same_key(fk, &gone));
            }
        }
    }

    fn column_renames(&self, live: EntityId) -> Vec<(String, String)> {
        self.changes(live)
            .into_iter()
            .filter_map(|(_, change)| match &change.what {
                What::ColumnName { column, live, .. } => {
                    let to = self.columns.get(column).filter(|to| *to != live)?;
                    Some((live.clone(), to.clone()))
                }
                _ => None,
            })
            .collect()
    }

    /// A table whose columns cannot be renamed keeps its names and gets no
    /// other step: every later one would go by names that are not there. This
    /// comes before anything is written, so nothing is left half done.
    fn leave_out_unrenamable(&mut self) {
        let db = self.db();
        for live in self.live_ids() {
            let renames = self.column_renames(live);
            let Some(now) = self.work.get(&live).map(|work| &work.now) else {
                continue;
            };
            if renames.is_empty() {
                continue;
            }
            let loses = |(from, _): &&(String, String)| {
                db.connection_kind() == ConnectionKind::MySqlWire
                    && mysql_restating_loses(now, from)
            };
            let reason = if let Some((from, _)) = renames.iter().find(loses) {
                format!(
                    "the script would restate all of {from}, and part of its definition would get lost or could not be read"
                )
            } else {
                let draft = renamed_draft(now, &renames);
                match render(db, now, &draft, &diff(now, &draft), &self.options) {
                    Ok(script) if writes_something(&script.sql) => continue,
                    Ok(_) => "no statement for it is known".to_owned(),
                    Err(error) => error.to_string(),
                }
            };
            let wanted: Vec<String> = renames
                .iter()
                .map(|(from, to)| format!("{from} to {to}"))
                .collect();
            self.by_hand.push(format!(
                "{}: rename {} by hand and compare again; {reason}. The other changes of this table are left out.",
                qualified_plain(now),
                wanted.join(", ")
            ));
            for (_, change) in self.changes(live) {
                match &change.what {
                    What::ColumnName { column, live, .. } => {
                        self.columns.insert(*column, live.clone());
                    }
                    What::TableName { live, .. } => {
                        if let Some(entry) = change.table.and_then(|id| self.tables.get_mut(&id)) {
                            entry.1.clone_from(live);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(work) = self.work.get_mut(&live) {
                work.changes.clear();
            }
        }
    }

    /// Whether changing `name` in place could cost the column part of its
    /// definition. It is then left to a person.
    fn cannot_restate(&mut self, change: &SchemaChange, name: &str) -> bool {
        let Some(work) = change.live_table.and_then(|id| self.work.get(&id)) else {
            return false;
        };
        if self.db().connection_kind() != ConnectionKind::MySqlWire
            || !mysql_restating_loses(&work.now, name)
        {
            return false;
        }
        let first = if work.renamed {
            " Run this script and compare again, or change it by hand"
        } else {
            " Change it by hand"
        };
        self.by_hand.push(format!(
            "{}.{name}: MySQL restates a whole column to change it, and part of its definition would get lost or could not be read.{first}.",
            change.label
        ));
        true
    }

    fn rename(&mut self) {
        for live in self.live_ids() {
            let renames = self.column_renames(live);
            let mut table_to: Option<String> = None;
            for (_, change) in self.changes(live) {
                if let What::TableName { live, .. } = &change.what {
                    table_to = change
                        .table
                        .and_then(|id| self.tables.get(&id))
                        .map(|(_, name)| name.clone())
                        .filter(|name| name != live);
                }
            }
            if !renames.is_empty() {
                self.rename_columns(live, &renames);
            }
            if let Some(to) = table_to {
                self.rename_table(live, &to);
            }
        }
    }

    fn rename_columns(&mut self, live: EntityId, renames: &[(String, String)]) {
        let Some(work) = self.work.get(&live) else {
            return;
        };
        let draft = renamed_draft(&work.now, renames);
        let (schema, table) = (work.now.schema.clone(), work.now.table.clone());
        let mut after = work.now.clone();
        self.safe_step(live, &draft);
        // The draft kept the old names in its key and index lists so that the
        // difference is the rename alone; the server follows it everywhere.
        for column in &mut after.columns {
            if let Some((_, to)) = renames.iter().find(|(from, _)| *from == column.name) {
                column.name.clone_from(to);
            }
        }
        let follow = |names: &mut Vec<String>| {
            for name in names {
                if let Some((_, to)) = renames.iter().find(|(from, _)| *from == *name) {
                    name.clone_from(to);
                }
            }
        };
        follow(&mut after.primary_key);
        for index in &mut after.indexes {
            follow(&mut index.columns);
            follow(&mut index.include);
        }
        for key in &mut after.foreign_keys {
            follow(&mut key.columns);
        }
        rename_keys(&mut after.column_comments, renames);
        rename_keys(&mut after.column_extras, renames);
        // The engine's own text still has the old names.
        after.stored_table_ddl = None;
        if let Some(work) = self.work.get_mut(&live) {
            work.now = after;
            work.renamed = true;
        }
        for work in self.work.values_mut() {
            for key in &mut work.now.foreign_keys {
                if key.ref_table == table && key.ref_schema == schema {
                    follow(&mut key.ref_columns);
                }
            }
        }
    }

    fn rename_table(&mut self, live: EntityId, to: &str) {
        let db = self.db();
        let Some(work) = self.work.get_mut(&live) else {
            return;
        };
        let (schema, from) = (work.now.schema.clone(), work.now.table.clone());
        let Some(sql) = rename_table_sql(db, schema.as_deref(), &from, to) else {
            self.by_hand.push(format!(
                "Table {from} is called {to} in the diagram; renaming a table is not scripted for {}.",
                db.display_name()
            ));
            // Later steps still find the table under its old name.
            if let Some(entry) = self
                .tables
                .values_mut()
                .find(|(s, name)| *s == schema && name == to)
            {
                entry.1 = from;
            }
            return;
        };
        work.now.table = to.to_owned();
        work.now.stored_table_ddl = None;
        work.renamed = true;
        self.safe.push_str(&sql);
        self.safe.push('\n');
        for work in self.work.values_mut() {
            for key in &mut work.now.foreign_keys {
                if key.ref_table == from && key.ref_schema == schema {
                    key.ref_table = to.to_owned();
                }
            }
        }
    }

    /// The names of the database's tables once the renames ran.
    fn names_in_use(&self) -> Vec<(Option<String>, String)> {
        let input = self.input;
        let pairs = &input.comparison.pairing.tables;
        input
            .live
            .entities
            .values()
            .map(|table| {
                pairs
                    .iter()
                    .filter(|(_, live)| **live == table.id)
                    .find_map(|(id, _)| self.tables.get(id).cloned())
                    .unwrap_or_else(|| (schema_of(input.db, input.live, table), table.name.clone()))
            })
            .collect()
    }

    /// Creates the tables only the design has, without their foreign keys.
    fn create_tables(&mut self) {
        let input = self.input;
        let mut created: Vec<EntityId> = scripted(input.comparison, input.keep_design)
            .filter(|(_, c)| c.what == What::Table { in_design: true })
            .filter_map(|(_, c)| c.table)
            .collect();
        let in_use = self.names_in_use();
        created.retain(|id| {
            let Some((schema, name)) = self.tables.get(id) else {
                return true;
            };
            let taken = in_use
                .iter()
                .any(|(s, n)| s == schema && n.eq_ignore_ascii_case(name));
            if taken {
                self.by_hand.push(format!(
                    "Table {name} is not created: that name is in use. Rename or drop the other table first."
                ));
            }
            !taken
        });
        self.created = created.iter().copied().collect();
        let entities: Vec<&Entity> = created
            .iter()
            .filter_map(|id| input.design.entities.get(id))
            .collect();
        if entities.is_empty() {
            return;
        }
        let known: BTreeSet<Option<String>> = input
            .live
            .entities
            .values()
            .map(|table| schema_of(input.db, input.live, table))
            .collect();
        let unknown: BTreeSet<String> = entities
            .iter()
            .map(|table| schema_of(input.db, input.design, table))
            .filter(|schema| !known.contains(schema))
            .flatten()
            .collect();
        for schema in unknown {
            self.warnings.push(format!(
                "No table that was read is in schema {schema}. Create the schema first if it is not there"
            ));
        }
        if renders_from_snapshot(input.db) {
            let mut snapshots = Vec::new();
            for table in &entities {
                let snapshot = self.new_table(table);
                self.work.insert(
                    table.id,
                    Work {
                        now: snapshot.clone(),
                        changes: Vec::new(),
                        renamed: false,
                    },
                );
                snapshots.push(snapshot);
            }
            let script = render_create_tables(input.db, &snapshots, &HashSet::new());
            // One batch: a failure must stop everything after it, and
            // SET XACT_ABORT ends the batch it is in, not the script.
            let tds = input.db.connection_kind() == ConnectionKind::Tds;
            for line in script.sql.lines().filter(|l| !(tds && *l == "GO")) {
                self.safe.push_str(line);
                self.safe.push('\n');
            }
            self.warnings.extend(script.warnings);
        } else {
            // Engines without a catalog renderer use the diagram's own DDL,
            // which writes foreign keys inline.
            let mut left_out = BTreeSet::new();
            for relationship in input.design.relationships.values() {
                if self.created.contains(&relationship.source_entity)
                    && relationship.kind == RelationshipKind::ForeignKey
                    && !relationship.column_pairs.is_empty()
                    && !self.parent_is_there(relationship)
                {
                    left_out.insert(relationship.id);
                    self.foreign_key_by_hand(relationship);
                }
            }
            let part = part_of(
                input.db,
                input.design,
                &entities,
                &left_out,
                &self.tables,
                &self.columns,
            );
            let emitted = sqlly_diagram_io::sql::emit_ddl(&part, part.dialect);
            self.safe.push_str(&emitted.sql);
            self.safe.push('\n');
            self.warnings
                .extend(emitted.diagnostics.into_iter().map(|d| d.message));
        }
    }

    fn new_table(&mut self, table: &Entity) -> TableSnapshot {
        let (schema, name) = self
            .tables
            .get(&table.id)
            .cloned()
            .unwrap_or_else(|| (None, table.name.clone()));
        let key = table
            .constraints
            .values()
            .find(|c| c.kind == ConstraintKind::PrimaryKey);
        let mut indexes = Vec::new();
        for constraint in table.constraints.values() {
            match constraint.kind {
                ConstraintKind::Unique => indexes.push(unique_index(
                    unique_name(table, constraint),
                    self.names(&constraint.columns),
                )),
                ConstraintKind::Check => self.by_hand.push(format!(
                    "New table {name}: add the check constraint {} by hand.",
                    constraint.expression.as_deref().unwrap_or_default()
                )),
                ConstraintKind::PrimaryKey | ConstraintKind::ForeignKey { .. } => {}
            }
        }
        for index in table.indexes.values() {
            match self.index_def(index) {
                Ok(index) => indexes.push(index),
                Err(reason) => self.by_hand.push(format!("New table {name}: {reason}")),
            }
        }
        let columns = table
            .columns
            .iter()
            .filter_map(|id| table.column_data.get(id))
            .collect::<Vec<_>>();
        for column in columns.iter().filter(|c| is_computed(c)) {
            self.by_hand.push(format!(
                "New table {name}: {} is a computed column in the diagram and is created as a plain one.",
                column.name
            ));
        }
        let mut defs = Vec::with_capacity(columns.len());
        for column in &columns {
            let mut def = self.column_def(column);
            def.nullable = accepts_null(table, column);
            self.warn_about_size(&name, &def);
            defs.push(def);
        }
        TableSnapshot {
            schema,
            table: name,
            columns: defs,
            primary_key: key.map(|k| self.names(&k.columns)).unwrap_or_default(),
            pk_constraint_name: key.and_then(|k| k.name.clone()),
            indexes,
            ..TableSnapshot::default()
        }
    }

    fn column_def(&self, column: &Column) -> ColumnDef {
        ColumnDef {
            name: self
                .columns
                .get(&column.id)
                .cloned()
                .unwrap_or_else(|| column.name.clone()),
            data_type: type_text(column),
            nullable: column.nullable,
            identity: column.generation == Some(GenerationKind::Identity),
            default: if is_computed(column) {
                None
            } else {
                default_text(self.db(), column)
            },
            default_constraint_name: None,
        }
    }

    fn warn_about_size(&mut self, table: &str, def: &ColumnDef) {
        if lacks_size(self.db(), &def.data_type) {
            self.warnings.push(format!(
                "{table}.{}: the diagram has {} without a length. Write the length before running, or the column holds one character, whole numbers only, or is refused",
                def.name, def.data_type
            ));
        }
    }

    fn index_def(&self, index: &Index) -> Result<IndexDef, String> {
        let mut columns = Vec::new();
        for key in &index.keys {
            match key.column.and_then(|id| self.columns.get(&id)) {
                Some(name) if key.direction != Some(SortDirection::Desc) => {
                    columns.push(name.clone());
                }
                _ => {
                    return Err(format!(
                        "create index {} by hand; it has a descending or expression key.",
                        index.name
                    ));
                }
            }
        }
        if columns.is_empty() {
            return Err(format!("index {} has no columns.", index.name));
        }
        Ok(IndexDef {
            name: index.name.clone(),
            columns,
            unique: index.unique,
            include: self.names(&index.includes),
            filter: index.predicate.clone(),
            method: index.method.clone(),
            fillfactor: None,
        })
    }

    fn alter_tables(&mut self) {
        for live in self.live_ids() {
            let changes = self.changes(live);
            let Some(work) = self.work.get(&live) else {
                continue;
            };
            let mut draft = draft_of(&work.now);
            for (index, change) in changes {
                self.lay_on(&mut draft, index, change);
            }
            if self.rebuilds() {
                self.leave_out_foreign_keys(live, &mut draft);
                for relationship in self.wanted_foreign_keys(live) {
                    self.lay_on_foreign_key(&mut draft, relationship);
                }
            }
            self.safe_step(live, &draft);
        }
    }

    /// Lays one design change on `draft`, unless it can lose data.
    fn lay_on(&mut self, draft: &mut TableDraft, index: usize, change: &SchemaChange) {
        let input = self.input;
        let design = change.table.and_then(|id| input.design.entities.get(&id));
        let design_column = |id: &ColumnId| design.and_then(|t| t.column_data.get(id));
        match &change.what {
            What::Column {
                in_design: true,
                column,
                ..
            } => {
                let Some(column) = design_column(column) else {
                    return;
                };
                let mut def = self.column_def(column);
                def.nullable = design.is_some_and(|t| accepts_null(t, column));
                if find(draft, &def.name).is_some() {
                    self.by_hand.push(format!(
                        "{}: a column called {} is there already.",
                        change.label, def.name
                    ));
                    return;
                }
                if is_computed(column) {
                    self.by_hand.push(format!(
                        "{}: add the computed column {} by hand.",
                        change.label, def.name
                    ));
                    return;
                }
                if def.identity {
                    self.by_hand.push(format!(
                        "{}: add the identity column {} by hand.",
                        change.label, def.name
                    ));
                    return;
                }
                self.warn_about_size(&change.label, &def);
                if !def.nullable && def.default.is_none() {
                    self.warnings.push(format!(
                        "{}: {} is NOT NULL without a default, so adding it fails when the table has rows",
                        change.label, def.name
                    ));
                }
                draft.columns.push(DraftColumn { origin: None, def });
            }
            What::ColumnType { column, .. } => {
                let Some(column) = design_column(column) else {
                    return;
                };
                let name = self.column_def(column).name;
                let Some(target) = find(draft, &name) else {
                    return;
                };
                if same_type(&target.def.data_type, &column.raw_type) {
                    self.applied.push(index);
                } else if is_widening(&target.def.data_type, &column.raw_type)
                    && !self.cannot_restate(change, &name)
                {
                    target.def.data_type = type_text(column);
                }
                // The rest is in `lose_data`.
            }
            What::ColumnNull {
                column,
                design_nullable,
            } => {
                let Some(name) = self.columns.get(column).cloned() else {
                    return;
                };
                if let Some(target) = find(draft, &name) {
                    if self.cannot_restate(change, &name) {
                        return;
                    }
                    if target.def.nullable && !design_nullable {
                        self.warnings.push(format!(
                            "{}: setting {name} to NOT NULL fails when it holds NULLs",
                            change.label
                        ));
                    }
                    target.def.nullable = *design_nullable;
                }
            }
            What::ColumnDefault { column, design } => {
                let Some(name) = self.columns.get(column).cloned() else {
                    return;
                };
                if let Some(target) = find(draft, &name) {
                    let wanted = design
                        .as_deref()
                        .map(|text| column_default_sql(input.db, &target.def.data_type, text));
                    if same_default(target.def.default.as_deref(), wanted.as_deref()) {
                        self.applied.push(index);
                    } else if !self.cannot_restate(change, &name) {
                        target.def.default = wanted;
                    }
                }
            }
            What::PrimaryKey { .. } => {
                let key = design.and_then(|t| {
                    t.constraints
                        .values()
                        .find(|c| c.kind == ConstraintKind::PrimaryKey)
                });
                let key = key.map(|k| self.names(&k.columns)).unwrap_or_default();
                if let Some(column) = not_there(draft, &key) {
                    self.by_hand.push(format!(
                        "{}: set the primary key by hand; column {column} is not in the table yet.",
                        change.label
                    ));
                    return;
                }
                draft.primary_key = key;
            }
            What::Unique {
                in_design,
                constraint,
                name,
                replaces,
            } => {
                let wanted = design
                    .filter(|_| *in_design)
                    .and_then(|t| t.constraints.get(constraint))
                    .map(|c| unique_index(name.clone(), self.names(&c.columns)));
                self.lay_on_index(draft, index, change, name, replaces.as_deref(), wanted);
            }
            What::Index {
                in_design,
                index: id,
                name,
                replaces,
            } => {
                let wanted = match design
                    .filter(|_| *in_design)
                    .and_then(|t| t.indexes.get(id))
                    .map(|i| self.index_def(i))
                {
                    Some(Ok(wanted)) => Some(wanted),
                    Some(Err(reason)) => {
                        self.by_hand.push(format!("{}: {reason}", change.label));
                        return;
                    }
                    None => None,
                };
                self.lay_on_index(draft, index, change, name, replaces.as_deref(), wanted);
            }
            What::ForeignKeyRules { label, .. } => {
                // Elsewhere the key was dropped before this and comes back later.
                if self.rebuilds() {
                    let unread = change
                        .live_table
                        .and_then(|id| self.input.snapshots.get(&id))
                        .is_some_and(|now| now.foreign_key_rules_unread);
                    match self.wanted_rules(draft, &change.what) {
                        _ if unread => self.unread_rules_by_hand(label),
                        Some((at, wanted)) if same_rules(&draft.foreign_keys[at], &wanted) => {
                            self.applied.push(index);
                        }
                        _ => self.rules_by_hand(label),
                    }
                }
            }
            What::Table { .. }
            | What::TableName { .. }
            | What::ColumnName { .. }
            | What::Column {
                in_design: false, ..
            }
            | What::ForeignKey { .. } => {}
        }
    }

    /// `wanted` is `None` for a dropped index.
    fn lay_on_index(
        &mut self,
        draft: &mut TableDraft,
        index: usize,
        change: &SchemaChange,
        name: &str,
        replaces: Option<&str>,
        wanted: Option<IndexDef>,
    ) {
        if let Some(column) = wanted
            .as_ref()
            .and_then(|index| not_there(draft, &index.columns).or(not_there(draft, &index.include)))
        {
            self.by_hand.push(format!(
                "{}: create index {name} by hand; column {column} is not in the table yet.",
                change.label
            ));
            return;
        }
        let there = draft.indexes.iter().find(|i| i.name == name).cloned();
        match (wanted, there) {
            (None, None) => self.applied.push(index),
            (None, Some(_)) => draft.indexes.retain(|i| i.name != name),
            (Some(wanted), Some(there)) if same_index(&wanted, &there) => {
                self.applied.push(index);
            }
            (Some(_), Some(_)) if replaces != Some(name) => self.by_hand.push(format!(
                "{}: an index called {name} is there already and differs from the diagram's.",
                change.label
            )),
            (Some(wanted), _) => {
                draft
                    .indexes
                    .retain(|i| i.name != name && Some(i.name.as_str()) != replaces);
                draft.indexes.push(wanted);
            }
        }
    }

    fn wanted_foreign_keys(&self, live: EntityId) -> Vec<&'a Relationship> {
        let input = self.input;
        self.changes(live)
            .into_iter()
            .filter_map(|(_, change)| match &change.what {
                What::ForeignKey {
                    in_design: true,
                    relationship,
                    ..
                } => input.design.relationships.get(relationship),
                // Only a key that was dropped for it comes back.
                What::ForeignKeyRules { relationship, .. }
                    if self.rules.contains_key(relationship) =>
                {
                    input.design.relationships.get(relationship)
                }
                _ => None,
            })
            .collect()
    }

    fn add_foreign_keys(&mut self) {
        let input = self.input;
        for live in self.live_ids() {
            let mut wanted = self.wanted_foreign_keys(live);
            if self.created.contains(&live) {
                wanted.extend(input.design.relationships.values().filter(|r| {
                    r.source_entity == live
                        && r.kind == RelationshipKind::ForeignKey
                        && !r.column_pairs.is_empty()
                }));
            }
            let Some(work) = self.work.get(&live) else {
                continue;
            };
            let mut draft = draft_of(&work.now);
            for relationship in wanted {
                self.lay_on_foreign_key(&mut draft, relationship);
            }
            self.safe_step(live, &draft);
        }
    }

    fn lay_on_foreign_key(&mut self, draft: &mut TableDraft, relationship: &Relationship) {
        match self.foreign_key(relationship) {
            Some(key) if not_there(draft, &key.columns).is_none() => {
                let name = key.name.clone();
                if !push_foreign_key(draft, key) {
                    self.by_hand.push(format!(
                        "{}: another foreign key is called {name}. Give the one in the diagram a name of its own.",
                        draft.table
                    ));
                }
            }
            _ => self.foreign_key_by_hand(relationship),
        }
    }

    fn foreign_key_by_hand(&mut self, relationship: &Relationship) {
        let name = |id: &EntityId| self.tables.get(id).map_or("?", |(_, name)| name.as_str());
        let text = format!(
            "Add the foreign key from {} to {} by hand; one of its columns or tables is not in the database.",
            name(&relationship.source_entity),
            name(&relationship.target_entity)
        );
        self.by_hand.push(text);
    }

    /// Whether the table a key points at, with the columns it needs, is in the
    /// database by now or made by this script.
    fn parent_is_there(&self, relationship: &Relationship) -> bool {
        let parent = relationship.target_entity;
        if self.created.contains(&parent) {
            return true;
        }
        let pairing = &self.input.comparison.pairing;
        let Some(live) = pairing.tables.get(&parent) else {
            return false;
        };
        let mut columns = relationship.column_pairs.iter().map(|(_, column)| column);
        match self.work.get(live) {
            Some(work) => columns.all(|id| {
                self.columns
                    .get(id)
                    .is_some_and(|name| work.now.columns.iter().any(|c| c.name == *name))
            }),
            None => columns.all(|id| pairing.columns.contains_key(id)),
        }
    }

    fn foreign_key(&self, relationship: &Relationship) -> Option<ForeignKeyDef> {
        let design = self.input.design;
        let child = design.entities.get(&relationship.source_entity)?;
        let (ref_schema, ref_table) = self.tables.get(&relationship.target_entity)?.clone();
        if design.entities.get(&relationship.target_entity)?.kind != EntityKind::Table {
            return None;
        }
        if !self.parent_is_there(relationship) {
            return None;
        }
        let (columns, parents): (Vec<ColumnId>, Vec<ColumnId>) =
            relationship.column_pairs.iter().copied().unzip();
        let columns = self.names(&columns);
        let ref_columns = self.names(&parents);
        if columns.is_empty() || columns.len() != ref_columns.len() {
            return None;
        }
        let name = relationship
            .constraint_name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| {
                short_name(&format!(
                    "FK_{}_{ref_table}_{}",
                    child.name,
                    columns.join("_")
                ))
            });
        let [on_delete, on_update] = self.rules.get(&relationship.id).cloned().unwrap_or([
            relationship.on_delete.and_then(action),
            relationship.on_update.and_then(action),
        ]);
        Some(ForeignKeyDef {
            name,
            columns,
            ref_schema,
            ref_table,
            ref_columns,
            on_delete,
            on_update,
        })
    }
}

#[cfg(test)]
mod tests;

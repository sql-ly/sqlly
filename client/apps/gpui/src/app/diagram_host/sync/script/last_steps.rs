//! The end of the script: the steps that lose data, and the text around it.

use std::collections::BTreeSet;

use sqlly_diagram_introspection::design_diff::{ByHand, Side, What, is_widening, same_type};
use sqlly_lang::sqlmodel::ConnectionKind;

use super::parts::*;
use super::{Builder, MigrationScript};

impl Builder<'_> {
    /// Type changes that may not fit, dropped columns and dropped tables.
    pub(super) fn lose_data(&mut self) {
        let input = self.input;
        for live in self.live_ids() {
            let changes = self.changes(live);
            let Some(work) = self.work.get(&live) else {
                continue;
            };
            let table = qualified(self.db(), work.now.schema.as_deref(), &work.now.table);
            let plain = qualified_plain(&work.now);
            let mut draft = draft_of(&work.now);
            let mut notes = Vec::new();
            let mut lost: Vec<String> = Vec::new();
            for (_, change) in &changes {
                match &change.what {
                    What::Column {
                        in_design: false,
                        name,
                        ..
                    } => {
                        // The rename steps never touch a dropped column.
                        let at = draft.columns.iter().position(|c| c.def.name == *name);
                        let Some(at) = at else { continue };
                        draft.columns.remove(at);
                        draft.column_comments.remove(name);
                        lost.push(name.clone());
                        let quoted = self.db().quote_identifier(name);
                        notes.push(format!("Drops column {plain}.{name} and every value in it. Check what is there:"));
                        notes.push(format!(
                            "SELECT COUNT(*) FROM {table} WHERE {quoted} IS NOT NULL;"
                        ));
                    }
                    What::ColumnType { column, .. } => {
                        let Some(design) = change
                            .table
                            .and_then(|id| input.design.entities.get(&id))
                            .and_then(|t| t.column_data.get(column))
                        else {
                            continue;
                        };
                        let Some(name) = self.columns.get(column).cloned() else {
                            continue;
                        };
                        let Some(target) = find(&mut draft, &name) else {
                            continue;
                        };
                        // What widens was dealt with before this.
                        if same_type(&target.def.data_type, &design.raw_type)
                            || is_widening(&target.def.data_type, &design.raw_type)
                            || self.cannot_restate(change, &name)
                        {
                            continue;
                        }
                        if lacks_size(self.db(), &type_text(design)) {
                            notes.push(format!(
                                "WARNING: {} has no length in the diagram. Write it in before running this step.",
                                design.raw_type
                            ));
                        }
                        notes.push(format!(
                            "Changes {plain}.{name} from {} to {}. Values that do not fit are cut short, rounded, or make the step fail.",
                            target.def.data_type, design.raw_type
                        ));
                        target.def.data_type = type_text(design);
                    }
                    _ => {}
                }
            }
            if !lost.is_empty() {
                // PostgreSQL drops what hangs on a column with it; others
                // refuse until it is gone.
                let follows = self.db().connection_kind() == ConnectionKind::PostgresWire;
                let uses = |names: &[String]| names.iter().any(|n| lost.contains(n));
                for index in draft
                    .indexes
                    .iter()
                    .filter(|i| uses(&i.columns) || uses(&i.include))
                {
                    notes.push(format!("Index {} goes with it.", index.name));
                }
                for key in draft.foreign_keys.iter().filter(|k| uses(&k.columns)) {
                    notes.push(format!("Foreign key {} goes with it.", key.name));
                }
                if !follows {
                    draft
                        .indexes
                        .retain(|i| !uses(&i.columns) && !uses(&i.include));
                    draft.foreign_keys.retain(|k| !uses(&k.columns));
                }
            }
            if !notes.is_empty()
                && let Some(sql) = self.step(live, &draft)
            {
                self.lossy_steps += notes.iter().filter(|n| is_step(n)).count();
                self.write_lossy(&notes, &sql);
            }
        }
        // Children before parents is the server's to enforce: a table that is
        // still referenced refuses to go, which is the safe way to fail.
        for live in self.live_ids() {
            if !self
                .changes(live)
                .iter()
                .any(|(_, c)| c.what == What::Table { in_design: false })
            {
                continue;
            }
            let Some(work) = self.work.get(&live) else {
                continue;
            };
            let table = qualified(self.db(), work.now.schema.as_deref(), &work.now.table);
            let mut notes = vec![
                format!(
                    "Drops table {} with every row, index and trigger. Check what is there:",
                    qualified_plain(&work.now)
                ),
                format!("SELECT COUNT(*) FROM {table};"),
            ];
            if !work.now.referenced_by.is_empty() {
                notes.push(format!(
                    "Still referenced by {}; the drop fails until those foreign keys are gone.",
                    work.now.referenced_by.join(", ")
                ));
            }
            self.lossy_steps += 1;
            self.write_lossy(&notes, &format!("DROP TABLE {table};\n"));
        }
    }

    fn write_lossy(&mut self, notes: &[String], sql: &str) {
        for note in notes {
            self.destructive.push_str(&comment(note));
        }
        if self.input.include_destructive {
            self.destructive.push_str(sql);
        } else {
            self.destructive.push_str(&commented(sql));
        }
        self.destructive.push('\n');
    }

    pub(super) fn finish(mut self) -> MigrationScript {
        let input = self.input;
        for item in &input.comparison.by_hand {
            self.by_hand.push(match item {
                ByHand::SchemaMoved { table, from, to } => format!(
                    "Table {table} moved from schema {from} to {to} in the diagram; move it by hand."
                ),
                ByHand::Identity { table, column } => format!(
                    "{table}.{column}: identity was switched in the diagram; no engine changes that in place."
                ),
            });
        }
        let undecided = input
            .comparison
            .changes
            .iter()
            .enumerate()
            .filter(|(index, c)| c.side == Side::Conflict && !input.keep_design.contains(index))
            .count();
        let mut sql = comment(&format!(
            "Migration script for {}, from the diagram {}. Review it before running.",
            input.database, input.design.name
        ));
        sql.push_str(&comment(
            "Not compared and not touched: triggers, check constraints, partitions, comments, storage options, permissions, views, custom types and column order.",
        ));
        for snapshot in input.snapshots.values() {
            let mut kept = Vec::new();
            if !snapshot.check_constraints.is_empty() {
                kept.push(format!(
                    "{} check constraint(s)",
                    snapshot.check_constraints.len()
                ));
            }
            if !snapshot.stored_trigger_ddl.is_empty() {
                kept.push(format!("{} trigger(s)", snapshot.stored_trigger_ddl.len()));
            }
            if snapshot.storage.partition_key.is_some() || !snapshot.storage.partitions.is_empty() {
                kept.push("partitions".to_owned());
            }
            if !snapshot.opaque_index_ddl.is_empty() {
                kept.push(format!(
                    "{} index(es) with expressions or descending keys",
                    snapshot.opaque_index_ddl.len()
                ));
            }
            kept.extend(snapshot.storage.unscripted.iter().map(ToString::to_string));
            if !kept.is_empty() {
                sql.push_str(&comment(&format!(
                    "{} has {}, which a diagram does not hold.",
                    qualified_plain(snapshot),
                    kept.join(", ")
                )));
            }
            if !snapshot.dependent_views.is_empty() {
                // The catalog names a view once per column it reads.
                let views: BTreeSet<&str> = snapshot
                    .dependent_views
                    .iter()
                    .map(|v| v.name.as_str())
                    .collect();
                sql.push_str(&comment(&format!(
                    "Views read {}: {}. They are not changed; a step may be refused because of them, or break them.",
                    qualified_plain(snapshot),
                    views.into_iter().collect::<Vec<_>>().join(", ")
                )));
            }
            for warning in &snapshot.load_warnings {
                sql.push_str(&comment(&format!(
                    "{}: {warning}",
                    qualified_plain(snapshot)
                )));
            }
        }
        if undecided > 0 {
            sql.push_str(&comment(&format!(
                "Left out: {undecided} change(s) made on both sides that nobody has decided yet."
            )));
        }
        for warning in &self.warnings {
            sql.push_str(&comment(&format!("WARNING: {warning}")));
        }
        for item in &self.by_hand {
            sql.push_str(&comment(&format!("BY HAND: {item}")));
        }
        sql.push('\n');
        let has_steps = !self.safe.trim().is_empty() || !self.destructive.is_empty();
        if input.db.connection_kind() == ConnectionKind::Tds && has_steps {
            sql.push_str("SET XACT_ABORT ON;\n\n");
        }
        sql.push_str(&self.safe);
        if !self.destructive.is_empty() {
            sql.push_str(&comment(if input.include_destructive {
                "Steps that lose data. Take a backup first."
            } else {
                "Steps that lose data. They are commented out; remove the dashes to run them, after a backup."
            }));
            sql.push('\n');
            sql.push_str(&self.destructive);
        }
        MigrationScript {
            sql,
            applied: self.applied,
            destructive: self.lossy_steps,
            by_hand: self.by_hand.len(),
            has_steps,
        }
    }
}

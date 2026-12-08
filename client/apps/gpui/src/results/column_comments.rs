//! Column descriptions for [`ResultsView`]: one catalog lookup per source
//! table per run, folded into header tooltips, the record form, and the
//! transposed grid. Repaints never query; a new run starts a fresh lookup.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui::Context;

use crate::result_column_comments::{
    SourceTable, TableComments, column_comments_for, source_tables, table_comments_from_rows,
};

use super::ResultsView;

/// Lookups and per-slot descriptions for the current run.
#[derive(Default)]
pub(super) struct ColumnCommentState {
    /// Bumped by [`Self::reset`] so a lookup that outlives its run applies
    /// nothing.
    generation: u64,
    /// Finished lookups by [`SourceTable::key`] (a failed lookup stores an
    /// empty set so it is not retried within the run).
    tables: HashMap<SourceTable, Arc<TableComments>>,
    /// Lookups already started this run.
    requested: HashSet<SourceTable>,
    /// Per result slot, each column's description.
    by_slot: Vec<Option<Vec<Option<String>>>>,
}

impl ColumnCommentState {
    pub(super) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.tables.clear();
        self.requested.clear();
        self.by_slot.clear();
    }

    /// Record a finished lookup without a server (tests).
    #[cfg(test)]
    pub(super) fn insert_table(&mut self, table: &SourceTable, comments: TableComments) {
        self.requested.insert(table.key());
        self.tables.insert(table.key(), Arc::new(comments));
    }

    /// The description of each column of `slot`, when any is known.
    pub(super) fn for_slot(&self, slot: usize) -> Option<&[Option<String>]> {
        self.by_slot.get(slot)?.as_deref()
    }
}

impl ResultsView {
    /// Start the description lookups for `slot`'s source tables, unless this
    /// run already has them. Called when the slot's grid is built.
    pub(super) fn maybe_start_column_comments(&mut self, slot: usize, cx: &mut Context<Self>) {
        let (Some(profile), Some(services)) = (
            self.fk_label_profile.clone(),
            self.fk_label_services.clone(),
        ) else {
            return;
        };
        let Some(columns) = self.result_sets.get(slot).map(|rs| rs.columns.clone()) else {
            return;
        };
        let sources = crate::grid_bridge::column_sources(&columns, self.query_sql.as_deref());
        let pending: Vec<SourceTable> = source_tables(&sources)
            .into_iter()
            .filter(|table| self.column_comments.requested.insert(table.key()))
            .collect();
        if pending.is_empty() {
            // Another slot of this run may already have looked the tables up.
            self.refresh_column_comments(slot, cx);
            return;
        }
        let generation = self.column_comments.generation;
        let db = profile.database_type;
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            let looked_up = crate::tokio_handle()
                .spawn(async move {
                    let mut out = Vec::with_capacity(pending.len());
                    for table in pending {
                        let database = table.database.clone().unwrap_or_default();
                        let rows = sqlly_services::load_object_comments(
                            &*services.metadata,
                            &profile,
                            &database,
                            table.schema.as_deref(),
                            Some(&table.table),
                            None,
                        )
                        .await
                        .unwrap_or_else(|e| {
                            tracing::debug!("column descriptions unavailable: {e}");
                            Vec::new()
                        });
                        let comments = table_comments_from_rows(&rows, &table, db);
                        out.push((table.key(), comments));
                    }
                    out
                })
                .await
                .unwrap_or_default();
            let mut cx = async_cx.clone();
            let _ = weak.update(&mut cx, |this, cx| {
                if this.column_comments.generation != generation {
                    return;
                }
                for (key, comments) in looked_up {
                    this.column_comments.tables.insert(key, Arc::new(comments));
                }
                for slot in 0..this.result_sets.len() {
                    this.refresh_column_comments(slot, cx);
                }
            });
        })
        .detach();
    }

    /// `slot`'s column descriptions for the record form and the transposed
    /// grid (empty when none are known).
    pub(super) fn slot_column_comments(&self, slot: usize) -> Vec<Option<String>> {
        self.column_comments
            .for_slot(slot)
            .map(<[Option<String>]>::to_vec)
            .unwrap_or_default()
    }

    /// Recompute `slot`'s column descriptions from the finished lookups and
    /// repaint its grid when they changed.
    pub(super) fn refresh_column_comments(&mut self, slot: usize, cx: &mut Context<Self>) {
        let Some(columns) = self.result_sets.get(slot).map(|rs| rs.columns.clone()) else {
            return;
        };
        let sources = crate::grid_bridge::column_sources(&columns, self.query_sql.as_deref());
        let comments = column_comments_for(&sources, &self.column_comments.tables);
        let next = comments.iter().any(Option::is_some).then_some(comments);
        let state = &mut self.column_comments;
        while state.by_slot.len() <= slot {
            state.by_slot.push(None);
        }
        if state.by_slot[slot] == next {
            return;
        }
        state.by_slot[slot] = next;
        self.refresh_fk_label_paint(slot, cx);
        cx.notify();
    }
}

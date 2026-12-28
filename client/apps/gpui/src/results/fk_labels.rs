//! Foreign-key label discovery, fetch, and grid paint wiring for [`ResultsView`].

use std::collections::HashMap;

use gpui::{Context, Entity};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_services::Services;
use sqlly_services::row_editing::{RowEditOpenOutcome, RowEditOpenRequest};

use crate::column_layout;
use crate::fk_labels::{LabelledFk, labelled_fks, plan_requests};
use crate::grid_bridge::apply_fk_value_labels;
use sqlly_datatable::SqllyDataTable;

use super::ResultsView;

const LAYOUT_VERSION: u32 = 1;

/// Per-column FK label menu state captured when the grid provider is built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FkLabelHeaderMenuInfo {
    pub local_column: String,
    pub display_column: String,
    pub column_label_on: bool,
    pub show_fk_labels: bool,
}

#[derive(Debug, Clone)]
pub(super) struct FkSlotState {
    /// FK columns currently painted (per-column off entries removed).
    pub fks: Vec<LabelledFk>,
    /// All resolvable FKs before the per-column off filter — used by the header menu.
    pub discovered_fks: Vec<LabelledFk>,
    pub generation: u64,
}

impl ResultsView {
    pub fn set_fk_label_context(
        &mut self,
        profile: Option<ConnectionProfile>,
        services: Option<Services>,
    ) {
        self.fk_label_profile = profile;
        self.fk_label_services = services;
    }

    /// The connection this result came from, for graph expand queries.
    pub(crate) fn graph_connection(&self) -> (Option<ConnectionProfile>, Option<Services>) {
        (
            self.fk_label_profile.clone(),
            self.fk_label_services.clone(),
        )
    }

    pub fn clear_fk_label_cache(&mut self) {
        self.fk_label_cache.clear();
        self.fk_labels_by_slot.clear();
    }

    pub(super) fn fk_labels_enabled(&self) -> bool {
        self.formatting_ref().show_fk_labels
    }

    pub(super) fn fk_label_mode(&self) -> crate::preferences::FkLabelMode {
        self.formatting_ref().fk_label_mode
    }

    fn fk_label_overrides(&self, slot: usize) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let Some(layout) = self.applied_layouts.get(slot).and_then(|l| l.as_ref()) else {
            return out;
        };
        for (column, display) in &layout.fk_labels {
            if let Some(display) = display {
                out.insert(column.clone(), display.clone());
            }
        }
        out
    }

    /// Snapshot for the result-grid header menu (`menu_items` has no `&App`).
    pub(super) fn fk_label_header_snapshot(
        &self,
        slot: usize,
    ) -> std::collections::HashMap<usize, FkLabelHeaderMenuInfo> {
        let mut out = std::collections::HashMap::new();
        let Some(state) = self.fk_labels_by_slot.get(slot).and_then(|s| s.as_ref()) else {
            return out;
        };
        let Some(rs) = self.result_sets.get(slot) else {
            return out;
        };
        let show_fk_labels = self.fk_labels_enabled();
        for fk in &state.discovered_fks {
            let Some(col) = rs.columns.get(fk.column_index) else {
                continue;
            };
            let column_label_on = state
                .fks
                .iter()
                .any(|active| active.column_index == fk.column_index);
            out.insert(
                fk.column_index,
                FkLabelHeaderMenuInfo {
                    local_column: col.name.clone(),
                    display_column: fk.display_column.clone(),
                    column_label_on,
                    show_fk_labels,
                },
            );
        }
        out
    }

    pub fn set_fk_label_column(
        &mut self,
        slot: usize,
        local_column: &str,
        display_column: Option<String>,
        cx: &mut Context<Self>,
    ) {
        // Guard the slot like every sibling layout method (e.g.
        // `reset_column_layout`); the direct `result_sets[slot]` indexes below
        // would otherwise panic if the slot were ever stale.
        if slot >= self.result_sets.len() {
            return;
        }
        while self.applied_layouts.len() <= slot {
            self.applied_layouts.push(None);
        }
        let sig = self.column_signature_for_slot(slot);
        let mut layout = self
            .applied_layouts
            .get(slot)
            .and_then(|l| l.clone())
            .unwrap_or_else(|| column_layout::ColumnLayout {
                version: LAYOUT_VERSION,
                signature: sig.clone(),
                widths: self.result_sets[slot]
                    .columns
                    .iter()
                    .map(|_| 120.0)
                    .collect(),
                order: (0..self.result_sets[slot].columns.len()).collect(),
                hidden: vec![],
                frozen: 0,
                // Layouts store result columns; the view's spec follows the
                // grid, which leads with the marker column while edits are
                // staged.
                sort: column_layout::shift_sort_spec(
                    &self.sort_spec_for_slot(slot),
                    -(self.marker_offset(slot) as isize),
                ),
                fk_labels: Vec::new(),
            });
        if let Some(entry) = layout.fk_labels.iter_mut().find(|(c, _)| c == local_column) {
            entry.1 = display_column.clone();
        } else {
            layout
                .fk_labels
                .push((local_column.to_string(), display_column));
        }
        self.applied_layouts[slot] = Some(layout.clone());
        if let Some(key) = self.layout_key_for_slot(slot) {
            self.update_layout_store(|store| store.upsert(key, layout));
        }
        self.rediscover_fk_labels(slot, cx);
        self.note_possible_layout_change(slot, cx);
    }

    pub fn set_show_fk_labels(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let mut prefs = self.formatting_or_load();
        prefs.show_fk_labels = enabled;
        self.formatting = Some(prefs.clone());
        self.invalidate_mask_cache();
        crate::preferences::PreferencesStore::new().set_result_formatting(prefs);
        if enabled {
            for slot in 0..self.result_sets.len() {
                self.rediscover_fk_labels(slot, cx);
            }
        } else {
            self.clear_fk_label_cache();
            self.refresh_all_fk_label_paint(cx);
        }
    }

    /// Whether it started the metadata read (see [`Self::rediscover_fk_labels`]).
    pub(super) fn maybe_start_fk_labels(&mut self, slot: usize, cx: &mut Context<Self>) -> bool {
        if !self.fk_labels_enabled() || self.layout_scope.is_none() {
            return false;
        }
        if !self.query_meta_has_single_table() {
            return false;
        }
        let Some(rs) = self.result_sets.get(slot) else {
            return false;
        };
        if rs.rows.is_empty() {
            return false;
        }
        self.rediscover_fk_labels(slot, cx)
    }

    /// Re-read the slot's FK metadata; `true` when the read started. Its
    /// session also fills the slot's Edit Cell ▸ Set Value choices.
    pub(super) fn rediscover_fk_labels(&mut self, slot: usize, cx: &mut Context<Self>) -> bool {
        if !self.fk_labels_enabled() || self.layout_scope.is_none() {
            return false;
        }
        if !self.query_meta_has_single_table() {
            return false;
        }
        let Some(sql) = self.query_sql.clone() else {
            return false;
        };
        let Some(profile) = self.fk_label_profile.clone() else {
            return false;
        };
        let Some(services) = self.fk_label_services.clone() else {
            return false;
        };
        let Some(rs) = self.result_sets.get(slot) else {
            return false;
        };
        if rs.rows.is_empty() {
            return false;
        }
        while self.fk_label_fetch_generation.len() <= slot {
            self.fk_label_fetch_generation.push(0);
        }
        self.fk_label_fetch_generation[slot] = self.fk_label_fetch_generation[slot].wrapping_add(1);
        let generation = self.fk_label_fetch_generation[slot];
        while self.fk_labels_by_slot.len() <= slot {
            self.fk_labels_by_slot.push(None);
        }
        self.fk_labels_by_slot[slot] = None;

        let columns = rs.columns.clone();
        let row = rs.rows[0].clone();
        let request = RowEditOpenRequest {
            sql,
            result_set_index: slot,
            columns: columns.clone(),
            row,
            chosen_keys: Vec::new(),
        };
        let db = profile.database_type;
        let run_generation = self.run_generation;
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            let outcome = crate::tokio_handle()
                .spawn(async move {
                    services
                        .row_editing
                        .open_insert_session(&profile, request)
                        .await
                })
                .await;
            let mut cx = async_cx.clone();
            let _ = weak.update(&mut cx, |this, cx| {
                if this.fk_label_fetch_generation.get(slot) != Some(&generation) {
                    return;
                }
                let session = match &outcome {
                    Ok(Ok(RowEditOpenOutcome::Editable(session))) => Some(session.as_ref()),
                    _ => None,
                };
                this.fill_enum_values_from_session(slot, run_generation, db, session);
                let overrides = this.fk_label_overrides(slot);
                let mut fks = match outcome {
                    Ok(Ok(RowEditOpenOutcome::Editable(session))) => {
                        labelled_fks(&session.foreign_keys, &columns, &overrides)
                    }
                    _ => Vec::new(),
                };
                let discovered_fks = fks.clone();
                if let Some(layout) = this.applied_layouts.get(slot).and_then(|l| l.as_ref()) {
                    let disabled: std::collections::HashSet<&str> = layout
                        .fk_labels
                        .iter()
                        .filter(|(_, display)| display.is_none())
                        .map(|(column, _)| column.as_str())
                        .collect();
                    fks.retain(|fk| {
                        columns
                            .get(fk.column_index)
                            .is_some_and(|c| !disabled.contains(c.name.as_str()))
                    });
                }
                this.fk_labels_by_slot[slot] = Some(FkSlotState {
                    fks,
                    discovered_fks,
                    generation,
                });
                this.fetch_fk_labels(slot, generation, cx);
            });
        })
        .detach();
        true
    }

    fn fetch_fk_labels(&mut self, slot: usize, generation: u64, cx: &mut Context<Self>) {
        let Some(profile) = self.fk_label_profile.clone() else {
            return;
        };
        let Some(services) = self.fk_label_services.clone() else {
            return;
        };
        let Some(state) = self.fk_labels_by_slot.get(slot).and_then(|s| s.as_ref()) else {
            return;
        };
        if state.generation != generation {
            return;
        }
        let rows: &[Vec<CellValue>] = self
            .result_sets
            .get(slot)
            .map(|rs| rs.rows.as_slice())
            .unwrap_or(&[]);
        let mut batches = Vec::new();
        for fk in &state.fks {
            let prefix = format!(
                "{}|{}|{}",
                fk.referenced.schema, fk.referenced.table, fk.key_column
            );
            for request in plan_requests(fk, rows, &self.fk_label_cache) {
                batches.push((prefix.clone(), request));
            }
        }
        if batches.is_empty() {
            self.refresh_fk_label_paint(slot, cx);
            return;
        }
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            let mut collected = Vec::new();
            for (prefix, request) in batches {
                let result = crate::tokio_handle()
                    .spawn({
                        let profile = profile.clone();
                        let services = services.clone();
                        async move { services.row_editing.fk_labels(&profile, request).await }
                    })
                    .await;
                if let Ok(Ok(result)) = result {
                    collected.push((prefix, result.labels));
                }
            }
            let mut cx = async_cx.clone();
            let _ = weak.update(&mut cx, |this, cx| {
                if this.fk_label_fetch_generation.get(slot) != Some(&generation) {
                    return;
                }
                for (prefix, labels) in collected {
                    this.fk_label_cache.insert_all(&prefix, labels);
                }
                this.refresh_fk_label_paint(slot, cx);
            });
        })
        .detach();
    }

    pub(super) fn apply_fk_labels_to_config(
        &mut self,
        config: &mut sqlly_datatable::GridConfig,
        slot: usize,
        rows: &[Vec<CellValue>],
    ) {
        let Some(state) = self.fk_labels_by_slot.get(slot).and_then(|s| s.as_ref()) else {
            return;
        };
        let fks = self.unmasked_fks(slot, &state.fks);
        if fks.is_empty() {
            return;
        }
        let mode = self.fk_label_mode().to_datatable();
        apply_fk_value_labels(config, &fks, rows, &mut self.fk_label_cache, mode);
    }

    /// `fks` without those of masked columns, whose label tells the value, and
    /// those whose label is itself a masked column of the other table.
    pub(super) fn unmasked_fks(
        &self,
        slot: usize,
        fks: &[crate::fk_labels::LabelledFk],
    ) -> Vec<crate::fk_labels::LabelledFk> {
        let masked = self.masked_columns(slot);
        let rules = self.masking_rules_or_load();
        let overrides = self.masking_overrides();
        let label_is_masked = |fk: &crate::fk_labels::LabelledFk| {
            let schema = Some(fk.referenced.schema.as_str()).filter(|schema| !schema.is_empty());
            sqlly_services::masking::table_column_is_masked(
                &rules,
                &overrides,
                schema,
                &fk.referenced.table,
                &fk.display_column,
            )
        };
        let shown = |fk: &&crate::fk_labels::LabelledFk| {
            !masked.contains(&fk.column_index) && !label_is_masked(fk)
        };
        fks.iter().filter(shown).cloned().collect()
    }

    pub(super) fn apply_fk_labels_to_config_from_slot(
        &mut self,
        config: &mut sqlly_datatable::GridConfig,
        slot: usize,
    ) {
        let mode = self.fk_label_mode().to_datatable();
        let Some(state) = self.fk_labels_by_slot.get(slot).and_then(|s| s.as_ref()) else {
            return;
        };
        let fks = self.unmasked_fks(slot, &state.fks);
        if fks.is_empty() {
            return;
        }
        let Some(rs) = self.result_sets.get(slot) else {
            return;
        };
        apply_fk_value_labels(config, &fks, &rs.rows, &mut self.fk_label_cache, mode);
    }

    /// Rebuild `slot`'s grid config (FK labels, header tooltips, ...) and
    /// push it to the live grid.
    pub(super) fn refresh_fk_label_paint(&mut self, slot: usize, cx: &mut Context<Self>) {
        let Some(Some(grid)) = self.grid_views.get(slot).cloned() else {
            return;
        };
        self.refresh_fk_label_paint_on_grid(slot, grid, cx);
    }

    #[allow(dead_code)]
    fn refresh_all_fk_label_paint(&mut self, cx: &mut Context<Self>) {
        for slot in 0..self.grid_views.len() {
            if let Some(Some(grid)) = self.grid_views.get(slot).cloned() {
                self.refresh_fk_label_paint_on_grid(slot, grid, cx);
            }
        }
    }

    fn refresh_fk_label_paint_on_grid(
        &mut self,
        slot: usize,
        grid: Entity<SqllyDataTable>,
        cx: &mut Context<Self>,
    ) {
        let Some(columns) = self.result_sets.get(slot).map(|rs| rs.columns.clone()) else {
            return;
        };
        let has_active_fks = self
            .fk_labels_by_slot
            .get(slot)
            .and_then(|s| s.as_ref())
            .is_some_and(|s| !s.fks.is_empty());
        let mut config = self.grid_config_for_columns(slot, &columns);
        if has_active_fks {
            self.apply_fk_labels_to_config_from_slot(&mut config, slot);
        }
        let state = grid.read(cx).state.clone();
        let marker = self.grid_marker_width_of(slot, state.read(cx));
        super::align_config_to_marker(&mut config, marker);
        state.update(cx, |s, cx| {
            s.config = config;
            s.resolved_formats = std::sync::Arc::new(s.config.resolve_all(&s.data.columns));
            cx.notify();
        });
    }
}

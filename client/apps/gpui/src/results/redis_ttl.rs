//! A Redis key table's TTL column, edited where it is read: double-clicking
//! a TTL or expiry-time cell opens the Set TTL dialog for that key with its
//! current TTL filled in (the same write, confirmation and read-only lock
//! as the Redis Keys menu's Set TTL), and once the change runs the row's
//! TTL and expiry cells are rewritten in place instead of rescanning.

use super::*;

impl ResultsView {
    /// The key and current TTL behind the single selected cell, when that
    /// cell is the TTL or expiry-time column of a Redis key listing.
    #[cfg(not(target_arch = "wasm32"))]
    fn focused_ttl_edit_target(
        &self,
        slot: usize,
        cx: &App,
    ) -> Option<(Vec<u8>, Option<i64>, Option<bool>)> {
        let state = self.grid_state_for_slot(slot, cx)?;
        let (selection, display_indices, window_offset) = {
            let s = state.read(cx);
            let marker = self.grid_marker_width_of(slot, s);
            (
                selection_in_result_columns(&s.selection, marker),
                s.display_indices.clone(),
                s.window.map(|w| w.offset),
            )
        };
        if !matches!(selection, sqlly_datatable::Selection::Cell(..)) {
            return None;
        }
        let focus = crate::cell_detail_model::focused_cell(&selection, &display_indices)?;
        let source_row = window_offset.map_or(focus.source_row, |offset| {
            offset.saturating_add(focus.source_row)
        });
        let columns = &self.result_set_at(slot)?.columns;
        let row = self.source_row_for_slot(slot, source_row, cx)?;
        let (key, ttl) = crate::result_grid_menu::ttl_edit_target(
            self.classification_db(),
            columns,
            &row,
            focus.column,
        )?;
        Some((key, ttl, crate::result_grid_menu::listing_cluster(columns)))
    }

    /// Double-click on a key table's TTL or expiry cell: open the Set TTL
    /// dialog for that key instead of copying the value. Returns whether
    /// the click was taken.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn open_redis_ttl_edit(&mut self, slot: usize, cx: &mut Context<Self>) -> bool {
        let Some((key, ttl, cluster)) = self.focused_ttl_edit_target(slot, cx) else {
            return false;
        };
        let results = cx.weak_entity();
        cx.defer(move |cx| {
            crate::app::AppView::update_active_app_view(cx, move |app, window, cx| {
                app.open_redis_ttl_editor(&results, key, cluster, ttl, window, cx);
            });
        });
        true
    }

    /// After an expiry change on `keys` from this view's key table: rewrite
    /// their TTL and expiry-time cells to `ttl` (`None` = no expiry) as of
    /// `now`, in every resident key listing. A spilled listing is left as
    /// it is — its rows live on disk, and the next run reads them fresh.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn patch_redis_key_ttls(
        &mut self,
        keys: &[Vec<u8>],
        ttl: Option<i64>,
        now: chrono::DateTime<chrono::Utc>,
        cx: &mut Context<Self>,
    ) -> usize {
        let db = self.classification_db();
        let mut changed_slots = Vec::new();
        let mut changed = 0;
        for slot in 0..self.result_sets.len() {
            if matches!(self.spill_backings.get(slot), Some(Some(_))) {
                continue;
            }
            let set = &mut self.result_sets[slot];
            let rows = crate::result_grid_menu::patch_ttl_rows(
                db,
                &set.columns,
                &mut set.rows,
                keys,
                ttl,
                now,
            );
            if rows > 0 {
                changed += rows;
                changed_slots.push(slot);
            }
        }
        for slot in changed_slots {
            self.rebuild_slot_from_source(slot, cx);
        }
        cx.notify();
        changed
    }
}

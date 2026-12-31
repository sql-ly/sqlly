//! The one way into the staged edits. They are saved together, in one table of
//! one place, so each must be of rows that are shown now and come from there.

use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::row_editing::RowEditSession;

use super::ResultsView;
use crate::localization::{format, text};

/// The cell of an edit that is ready later: its row with the values it had, not
/// its position. A sort, a filter or a scroll moves rows, and then another one
/// is there.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldCell {
    run: u64,
    slot: usize,
    result_set_index: usize,
    columns: Vec<ResultColumn>,
    row: Vec<CellValue>,
    /// Which row of the result it is.
    row_number: usize,
    sql: String,
    column_name: String,
    column: usize,
}

/// A cell of the result itself, however the grid shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellPlace {
    pub slot: usize,
    pub row: usize,
    pub column: usize,
}

impl HeldCell {
    pub(crate) fn place(&self) -> CellPlace {
        CellPlace {
            slot: self.slot,
            row: self.row_number,
            column: self.column,
        }
    }

    /// Whether this is of the rows that `run` brought.
    pub fn is_of_run(&self, run: u64) -> bool {
        self.run == run
    }

    /// Whether this is of the rows of `run`, but not the one with the values
    /// of `row`.
    pub(super) fn is_another_row_of(&self, run: u64, row: Option<&[CellValue]>) -> bool {
        // As text, because NaN is not equal to itself.
        let same = |row: &[CellValue]| {
            row == &self.row[..] || format!("{row:?}") == format!("{:?}", self.row)
        };
        self.run == run && !row.is_some_and(same)
    }
}

/// Leave to stage edits in `session`, which only [`ResultsView::may_stage`]
/// gives.
#[derive(Clone)]
pub(crate) struct Staging {
    pub(crate) session: RowEditSession,
    pub(crate) run: u64,
    _checked: (),
}

impl std::ops::Deref for Staging {
    type Target = RowEditSession;

    fn deref(&self) -> &RowEditSession {
        &self.session
    }
}

/// The tests of the batch itself need no rows.
#[cfg(test)]
impl From<RowEditSession> for Staging {
    fn from(session: RowEditSession) -> Self {
        Self {
            session,
            run: 0,
            _checked: (),
        }
    }
}

/// Why nothing more is sent while a save is running.
pub(crate) fn already_saving_text() -> String {
    text("shell.staged_save.already_saving")
}

#[cfg(test)]
impl ResultsView {
    /// Replace All in the find bar of the grid.
    pub(crate) fn replaces_all(&mut self, find: &str, with: &str, cx: &mut gpui::Context<Self>) {
        self.grid_find.query = find.into();
        self.grid_find.replace = with.into();
        self.apply_grid_find(cx);
        self.grid_find_replace(true, cx);
    }

    pub(crate) fn said(&self) -> &[String] {
        &self.messages
    }
}

impl ResultsView {
    /// Whether edits in `session`, opened for the rows of `run`, can be staged
    /// now. If not, the person reads why.
    pub(super) fn may_stage(
        &mut self,
        session: RowEditSession,
        run: u64,
        cx: &mut gpui::Context<Self>,
    ) -> Option<Staging> {
        if let Some(reason) = self.why_not_staged(Some(run), Some(&session)) {
            self.messages.push(reason);
            self.show_messages = true;
            cx.notify();
            return None;
        }
        let place = self.rows_came_from().cloned();
        self.pending.begin_in(place.as_ref());
        Some(Staging {
            session,
            run,
            _checked: (),
        })
    }

    /// Why an edit can't be staged: its rows are gone, nobody knows where they
    /// are from, or it can't join the edits staged already.
    pub(crate) fn why_not_staged(
        &self,
        run: Option<u64>,
        session: Option<&RowEditSession>,
    ) -> Option<String> {
        if run.is_some_and(|run| run != self.run_generation) {
            return Some(text("shell.cells.results_changed_before_staging"));
        }
        if self.fk_label_profile.is_some() && self.rows_came_from().is_none() {
            return Some(text("shell.execute.rows_of_earlier_run"));
        }
        if self.rows_read_before_use() {
            return Some(text("shell.execute.rows_read_before_use"));
        }
        if self.names_may_differ() {
            return Some(text("shell.execute.rows_of_session_names"));
        }
        self.why_not_together(session)
    }

    /// Why the rows shown now, or those of `session`, have nothing to do with
    /// what is staged. Those edits can still be saved where they belong.
    pub(crate) fn why_not_together(&self, session: Option<&RowEditSession>) -> Option<String> {
        let staged = self.pending.current();
        if staged.is_empty() {
            return None;
        }
        let elsewhere =
            crate::app::why_not_staged_together(staged.place.as_deref(), self.rows_came_from());
        if elsewhere.is_some() {
            return elsewhere;
        }
        let table = &staged.session.as_ref()?.target;
        (*table != session?.target).then(|| {
            let table = table.quoted_for(self.staged_db_type());
            format("shell.staged_save.other_table", &[("table", &table)])
        })
    }

    /// The result set the staged edits are of, if anything is staged.
    pub(crate) fn slot_of_staged(&self) -> Option<usize> {
        self.pending_slot.filter(|_| !self.pending.is_empty())
    }

    /// Whether staged edits were sent and there is no answer yet.
    pub(crate) fn is_saving_staged(&self) -> bool {
        self.pending.is_saving()
    }

    /// The number of the last save of what is staged, if nobody knows how it
    /// ended: it may be saved already.
    pub(crate) fn staged_may_be_saved(&self) -> Option<u64> {
        self.pending.may_be_saved()
    }

    /// `batch` is sent now. Not if a save is running already, or if other
    /// edits are staged by now than when it was asked for, or if it may be
    /// saved already and the person was not `asked` about that very save.
    pub(crate) fn begin_staged_save(
        &mut self,
        batch: &sqlly_services::row_editing::StagedBatch,
        asked: Option<u64>,
        cx: &mut gpui::Context<Self>,
    ) -> Result<(), String> {
        if self.is_saving_staged() {
            return Err(already_saving_text());
        }
        let unclear = self.staged_may_be_saved();
        if unclear.is_some() && unclear != asked {
            return Err(text("shell.staged_save.maybe_saved"));
        }
        // As text, because NaN is not equal to itself.
        let staged = self.pending.to_batch(self.staged_db_type());
        if format!("{staged:?}") != format!("{batch:?}") || !self.pending.begin_save() {
            return Err(text("shell.staged_save.changed_since"));
        }
        cx.notify();
        Ok(())
    }

    /// The save that began last is over. What was saved is not staged any
    /// more, edits made since are.
    pub(crate) fn end_staged_save(
        &mut self,
        end: crate::pending_changes::SaveEnd,
        cx: &mut gpui::Context<Self>,
    ) {
        self.pending.end_save(end);
        if end != crate::pending_changes::SaveEnd::Unknown {
            if let Some(slot) = self.pending_slot {
                self.rebuild_slot_with_pending_markers(slot, cx);
            }
            self.leave_preview_sql_when_nothing_staged(cx);
            self.schedule_preview_sql_refresh(cx);
        }
        cx.notify();
    }

    /// Column `column` of the row at `grid_row`, as the grid counts both, for
    /// an edit that is ready later. In a paged grid `grid_row` counts from the
    /// start of the result.
    pub(crate) fn hold_grid_cell(
        &self,
        slot: usize,
        grid_row: usize,
        column: usize,
        cx: &gpui::App,
    ) -> Option<HeldCell> {
        let column = column.checked_sub(self.marker_offset(slot))?;
        let row = self.result_row_of(slot, grid_row)?;
        self.hold_cell(slot, row, column, cx)
    }

    /// Whether the grid masks the cell that [`Self::hold_grid_cell`] holds.
    pub(crate) fn hides_grid_cell(&self, slot: usize, grid_row: usize, column: usize) -> bool {
        let row = self.result_row_of(slot, grid_row);
        let column = column.checked_sub(self.marker_offset(slot));
        row.zip(column)
            .is_some_and(|(row, column)| self.source_cell_is_hidden(slot, row, column))
    }

    /// Column `column` of row `row` of the result itself.
    pub(super) fn hold_cell(
        &self,
        slot: usize,
        row: usize,
        column: usize,
        cx: &gpui::App,
    ) -> Option<HeldCell> {
        let rs = self.result_sets.get(slot)?;
        let column_name = rs.columns.get(column)?.name.clone();
        Some(HeldCell {
            run: self.run_generation,
            slot,
            result_set_index: rs.index,
            columns: rs.columns.clone(),
            row: self.row_of_result(slot, row, cx)?,
            row_number: row,
            sql: self.query_sql.clone()?,
            column_name,
            column,
        })
    }

    /// Asks the host for `action` on `cell`, wherever its row is shown by now.
    /// After another run it is not, and the person reads that.
    pub(crate) fn act_on_cell(
        &mut self,
        cell: HeldCell,
        action: crate::cell_actions::CellAction,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.historical_banner.is_some() {
            return;
        }
        if cell.run != self.run_generation {
            self.messages.push(action.results_changed_text());
            self.show_messages = true;
            cx.notify();
            return;
        }
        self.staging_slot = Some(cell.slot);
        cx.emit(super::ResultsViewEvent::CellActionRequested {
            result_set_index: cell.result_set_index,
            columns: cell.columns,
            row: cell.row,
            sql: cell.sql,
            column_name: cell.column_name,
            result_column: cell.column,
            action,
        });
    }

    /// The row of the result at `grid_row` of the grid, which a filter or a
    /// further sort column rebuilds from some of the rows. `None` for a new
    /// row that is only staged.
    pub(super) fn result_row_of(&self, slot: usize, grid_row: usize) -> Option<usize> {
        match self.source_index_map.get(slot).and_then(Option::as_ref) {
            Some(map) => map.get(grid_row).copied(),
            None => Some(grid_row),
        }
    }

    /// Whether the grid shows a staged new row at `grid_row`, which is not in
    /// the result yet.
    pub(crate) fn is_new_row(&self, slot: usize, grid_row: usize) -> bool {
        let rows = match (self.spill_backings.get(slot), self.result_sets.get(slot)) {
            (Some(Some(backing)), _) => backing.total,
            (_, Some(result)) if !result.rows.is_empty() => result.rows.len(),
            _ => return false,
        };
        self.result_row_of(slot, grid_row)
            .is_none_or(|row| row >= rows)
    }

    /// Row `row` of the result itself, however the grid shows it.
    pub(super) fn row_of_result(
        &self,
        slot: usize,
        row: usize,
        cx: &gpui::App,
    ) -> Option<Vec<CellValue>> {
        if let Some(Some(backing)) = self.spill_backings.get(slot) {
            return (row < backing.total)
                .then(|| backing.pager.borrow_mut().row(row))
                .flatten();
        }
        let rs = self.result_sets.get(slot)?;
        if rs.rows.is_empty() {
            self.grid_source_row(slot, row, cx)
        } else {
            rs.rows.get(row).cloned()
        }
    }

    /// The row of the result at `display_row` of the grid. Staged new rows are
    /// counted after the last one.
    pub(super) fn result_row_shown_at(
        &self,
        slot: usize,
        grid: &sqlly_datatable::GridState,
        display_row: usize,
    ) -> Option<usize> {
        if let Some(window) = grid.window {
            let backing = self.spill_backings.get(slot).and_then(Option::as_ref);
            let committed = backing.map_or(window.total_rows, |backing| backing.total);
            return (display_row < window.total_rows).then(|| {
                match display_row.checked_sub(committed) {
                    Some(new_row) => self.row_count_for_slot(slot) + new_row,
                    None => display_row,
                }
            });
        }
        let grid_row = grid.resident_row_for_display(display_row)?;
        let new_rows = if self.grid_marker_width_of(slot, grid) > 0 {
            self.pending.current().new_rows.len()
        } else {
            0
        };
        let committed = grid.data.rows.len().saturating_sub(new_rows);
        match grid_row.checked_sub(committed) {
            Some(new_row) => Some(self.row_count_for_slot(slot) + new_row),
            None => self.result_row_of(slot, grid_row),
        }
    }

    /// The session of the staged edits, if it was opened for the rows shown
    /// now. After another run it can be of another table, or find the key in
    /// another column.
    pub(super) fn session_of_this_run(&self) -> Option<(RowEditSession, u64)> {
        let staged = self.pending.current();
        let session = staged.session.clone()?;
        (staged.run == self.run_generation).then_some((session, staged.run))
    }

    /// Where the staged edits are saved, if anything is staged.
    pub(crate) fn staged_place(&self) -> Option<&ConnectionProfile> {
        self.pending.current().place.as_deref()
    }

    /// The engine of the staged edits: the rows may be another's by now.
    pub(super) fn staged_db_type(&self) -> DatabaseType {
        match self.staged_place() {
            Some(place) if self.why_not_together(None).is_some() => place.database_type,
            _ => self.source_db_type(),
        }
    }
}

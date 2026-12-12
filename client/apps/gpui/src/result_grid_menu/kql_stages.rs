//! Kusto results: the cell menu's Add to Query submenu (Filter to This
//! Value, Exclude This Value, Group by This Column, Distinct Values). Each
//! appends one stage to the statement that produced the results; the host
//! makes the edit and nothing runs.

use gpui::App;
use sqlly_datatable::{ContextMenuItem, ContextMenuRequest, ContextMenuTarget, GridState};

use super::ResultGridMenuProvider;
use crate::kql_productivity::{GridStage, grid_stage, grid_stage_in, grid_stage_refusal};
use crate::results::ResultsViewEvent;

pub(crate) const FILTER_TO: &str = "kql_filter_to_value";
pub(crate) const EXCLUDE: &str = "kql_exclude_value";
pub(crate) const GROUP_BY: &str = "kql_group_by_column";
pub(crate) const DISTINCT: &str = "kql_distinct_values";

pub(crate) fn action(id: &str) -> Option<GridStage> {
    Some(match id {
        FILTER_TO => GridStage::FilterTo,
        EXCLUDE => GridStage::Exclude,
        GROUP_BY => GridStage::GroupBy,
        DISTINCT => GridStage::Distinct,
        _ => return None,
    })
}

/// The submenu, on a cell of Kusto results only.
pub(crate) fn menu_items(
    source_db: Option<sqlly_lang::sqlmodel::DatabaseType>,
    request: &ContextMenuRequest,
) -> Vec<ContextMenuItem> {
    if !source_db.is_some_and(|db| db.is_kql())
        || !matches!(request.target, ContextMenuTarget::Cell { .. })
    {
        return Vec::new();
    }
    use crate::localization::text;
    // Several cells of the clicked column selected: the filter takes all of
    // them (`in (…)`), so the labels say "These Values".
    let several = selected_in_column(request).len() > 1;
    let (filter_to, exclude) = if several {
        (
            text("kql_pack.grid.filter_to_values"),
            text("kql_pack.grid.exclude_values"),
        )
    } else {
        (
            text("kql_pack.grid.filter_to_value"),
            text("kql_pack.grid.exclude_value"),
        )
    };
    vec![ContextMenuItem::submenu(
        text("kql_pack.grid.submenu"),
        vec![
            ContextMenuItem::action(FILTER_TO, filter_to),
            ContextMenuItem::action(EXCLUDE, exclude),
            ContextMenuItem::action(GROUP_BY, text("kql_pack.grid.group_by_column")),
            ContextMenuItem::action(DISTINCT, text("kql_pack.grid.distinct_values")),
        ],
    )]
}

/// The selected cells in the clicked cell's column (capped), in grid order.
fn selected_in_column(request: &ContextMenuRequest) -> Vec<sqlly_datatable::SelectedCellContext> {
    let Some(clicked) = request.clicked_cell() else {
        return Vec::new();
    };
    let mut cells: Vec<_> = request
        .selected_cells()
        .into_iter()
        .filter(|c| c.column_index == clicked.column_index)
        .collect();
    cells.truncate(MAX_IN_VALUES);
    cells
}

/// More values than this and the `in (…)` list stops being readable.
const MAX_IN_VALUES: usize = 100;

impl ResultGridMenuProvider {
    /// Build the clicked cell's stage and hand it to the host.
    pub(super) fn kql_stage_action(
        &self,
        stage: GridStage,
        request: &ContextMenuRequest,
        state: &GridState,
        cx: &mut App,
    ) {
        let Some(clicked) = request.clicked_cell() else {
            return;
        };
        let window_offset = state.window.map(|w| w.offset);
        let Some(column_index) = self.result_column(clicked.column_index, state, cx) else {
            return;
        };
        let Some(column) = self.results.upgrade().and_then(|rv| {
            rv.read(cx)
                .result_set_at(self.slot_index)
                .and_then(|rs| rs.columns.get(column_index).cloned())
        }) else {
            return;
        };
        let several = selected_in_column(request);
        if several.len() > 1 {
            let values: Option<Vec<_>> = several
                .iter()
                .map(|cell| {
                    let row = crate::results::backing_row_for_grid_row(
                        window_offset,
                        cell.source_row_index,
                    );
                    self.raw_cell(row, cell.column_index, window_offset.is_some(), cx)
                })
                .collect();
            if let Some(text) = values
                .and_then(|values| grid_stage_in(stage, &column.name, &column.data_type, &values))
            {
                self.defer_host(cx, move |_view, cx| {
                    cx.emit(ResultsViewEvent::KqlStageRequested(text));
                });
                return;
            }
        }
        let row = crate::results::backing_row_for_grid_row(window_offset, clicked.source_row_index);
        let value = match self.raw_cell(row, clicked.column_index, window_offset.is_some(), cx) {
            Some(value) => value,
            // Grouping and distinct need only the column.
            None if matches!(stage, GridStage::GroupBy | GridStage::Distinct) => {
                sqlly_core::CellValue::Null
            }
            None => return,
        };
        let Some(text) = grid_stage(stage, &column.name, &column.data_type, &value) else {
            // Say why nothing was written (bytes, text in a number column,
            // a value too long for a query) rather than ignoring the click.
            if let Some(refusal) = grid_stage_refusal(stage, &column.data_type, &value) {
                self.defer_host(cx, move |_view, cx| {
                    cx.emit(ResultsViewEvent::KqlStageRefused(refusal));
                });
            }
            return;
        };
        self.defer_host(cx, move |_view, cx| {
            cx.emit(ResultsViewEvent::KqlStageRequested(text));
        });
    }
}

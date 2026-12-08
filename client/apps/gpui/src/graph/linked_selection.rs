//! Grid ↔ graph linked selection (feature 14), the grid side.
//!
//! The graph side lives in `sqlly_intel::graph::view::selection`; this file
//! turns the grid's selection into result rows (grid → graph) and selects a
//! result row in the grid (graph → grid, through the same row selector the
//! map view uses). Selection sync never re-runs queries or re-lays out.

use gpui::{App, WeakEntity};
use sqlly_datatable::Selection;

use crate::results::ResultsView;

/// Result-set rows covered by a grid selection. Grid selections are in
/// display rows (after sort/filter) over the resident window; whole rows,
/// row ranges and the rows of selected cells all count. Column selections
/// select no rows.
pub fn result_rows(
    selection: &Selection,
    display_indices: &[usize],
    window_offset: usize,
) -> Vec<usize> {
    let display: Vec<usize> = match selection {
        Selection::None | Selection::Column(_) | Selection::Columns(_) => Vec::new(),
        Selection::Cell(r, _) | Selection::Row(r) => vec![*r],
        Selection::CellRange(r1, _, r2, _) | Selection::RowRange(r1, r2) => {
            let (a, b) = (*r1.min(r2), *r1.max(r2));
            // A select-all over a huge grid: cap what the graph highlights.
            (a..=b).take(MAX_LINKED_ROWS).collect()
        }
        Selection::Rows(rows) => rows.iter().copied().take(MAX_LINKED_ROWS).collect(),
        Selection::Cells(cells) => {
            let mut rows: Vec<usize> = cells.iter().map(|(r, _)| *r).collect();
            rows.sort_unstable();
            rows.dedup();
            rows.truncate(MAX_LINKED_ROWS);
            rows
        }
    };
    let mut out: Vec<usize> = display
        .into_iter()
        .filter_map(|d| display_indices.get(d).map(|&r| r + window_offset))
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Rows past this are not highlighted (select-all on a large result).
pub const MAX_LINKED_ROWS: usize = 10_000;

/// The grid's current selection for result `slot`, as result rows.
pub fn selected_result_rows(
    results: &WeakEntity<ResultsView>,
    slot: usize,
    cx: &App,
) -> Vec<usize> {
    let Some(rv) = results.upgrade() else {
        return Vec::new();
    };
    let Some(state) = rv.read(cx).grid_state_for_slot(slot, cx) else {
        return Vec::new();
    };
    let s = state.read(cx);
    result_rows(
        &s.selection,
        &s.display_indices,
        s.window.map(|w| w.offset).unwrap_or(0),
    )
}

/// Select and scroll to result row `row` in the grid for `slot`.
pub fn select_grid_row(results: WeakEntity<ResultsView>, slot: usize, row: usize, cx: &mut App) {
    let select = crate::map_view::grid_row_selector(move |cx| {
        results
            .upgrade()
            .and_then(|rv| rv.read(cx).grid_state_for_slot(slot, cx))
    });
    select(row, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selections_map_to_result_rows() {
        // Display order is a sort: display row 0 is result row 2, etc.
        let order = [2, 0, 1, 3];
        assert_eq!(result_rows(&Selection::Row(0), &order, 0), vec![2]);
        assert_eq!(result_rows(&Selection::Cell(1, 4), &order, 0), vec![0]);
        assert_eq!(
            result_rows(&Selection::RowRange(2, 0), &order, 0),
            vec![0, 1, 2]
        );
        assert_eq!(
            result_rows(&Selection::Cells(vec![(3, 0), (3, 1), (0, 0)]), &order, 0),
            vec![2, 3]
        );
        assert_eq!(
            result_rows(&Selection::Rows(vec![1, 9]), &order, 0),
            vec![0]
        );
        assert!(result_rows(&Selection::Column(0), &order, 0).is_empty());
        assert!(result_rows(&Selection::None, &order, 0).is_empty());
        // A windowed grid: resident row 0 is result row 500.
        assert_eq!(result_rows(&Selection::Row(1), &order, 500), vec![500]);
    }

    #[test]
    fn huge_ranges_are_capped() {
        let order: Vec<usize> = (0..50_000).collect();
        let rows = result_rows(&Selection::CellRange(0, 0, 49_999, 3), &order, 0);
        assert_eq!(rows.len(), MAX_LINKED_ROWS);
    }
}

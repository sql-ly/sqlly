//! Search result grids: the rank and score columns first and frozen, with
//! headers that say which way is better.

use gpui::{App, Entity};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;

/// The rank and score columns a Lance search adds, best-first, with which
/// way is better: `Some(true)` lower, `Some(false)` higher, `None` for the
/// view's own 1-based `_rank`, which needs no label.
const RANK_COLUMNS: [(&str, Option<bool>); 8] = [
    ("_rank", None),
    ("_relevance_score", Some(false)),
    ("_distance", Some(true)),
    ("_score", Some(false)),
    ("_vector_rank", Some(true)),
    ("_fts_rank", Some(true)),
    ("_vector_distance", Some(true)),
    ("_fts_score", Some(false)),
];

/// A hybrid search's per-side ranks and scores, null when that side did
/// not return the record.
const COMPONENT_COLUMNS: [&str; 4] = [
    "_vector_rank",
    "_fts_rank",
    "_vector_distance",
    "_fts_score",
];

/// What a [`COMPONENT_COLUMNS`] cell shows when that side did not return
/// the record.
const NOT_IN_LIST_MARK: &str = "—";

/// Distance and score columns, shown at one shared precision.
const SCORE_COLUMNS: [&str; 5] = [
    "_distance",
    "_relevance_score",
    "_score",
    "_vector_distance",
    "_fts_score",
];

/// The score a search ranked by: the fused relevance of a hybrid search,
/// the distance of a vector search, or the full-text score. The hybrid
/// component columns (`_vector_rank`, `_fts_score`, …) are secondary.
const PRIMARY_SCORES: [&str; 3] = ["_relevance_score", "_distance", "_score"];

/// Display order that puts the rank and score columns first (in
/// [`RANK_COLUMNS`] order) and every other column after them in source
/// order, plus how many leading columns to freeze: `_rank` and the primary
/// score only, so a hybrid search's component columns scroll with the rest
/// and the ID and text stay on screen.
pub(in crate::lance) fn ranked_column_order(names: &[&str]) -> (Vec<usize>, usize) {
    let mut order: Vec<usize> = RANK_COLUMNS
        .iter()
        .filter_map(|(rank, _)| names.iter().position(|name| name == rank))
        .collect();
    let frozen = order
        .iter()
        .take_while(|&&index| names[index] == "_rank" || PRIMARY_SCORES.contains(&names[index]))
        .count();
    let rest: Vec<usize> = (0..names.len())
        .filter(|index| !order.contains(index))
        .collect();
    order.extend(rest);
    (order, frozen)
}

/// The readable title of a rank or score column a Lance search adds
/// ("Vector rank" for `_vector_rank`), or `None` for any other column. The
/// raw name stays available as the header tooltip.
pub(in crate::lance) fn rank_column_title(name: &str) -> Option<String> {
    let key = match name {
        "_rank" => "lance.search.column_rank",
        "_relevance_score" => "lance.search.column_relevance",
        "_distance" => "lance.search.column_distance",
        "_score" => "lance.search.column_score",
        "_vector_rank" => "lance.search.column_vector_rank",
        "_fts_rank" => "lance.search.column_text_rank",
        "_vector_distance" => "lance.search.column_vector_distance",
        "_fts_score" => "lance.search.column_text_score",
        _ => return None,
    };
    Some(crate::localization::text(key))
}

/// The header a rank or score column shows: its readable title, plus which
/// way is better for the primary score ("Distance (lower is better)").
/// Secondary component columns get the short title only, so they do not
/// push the record's own columns off screen. Other columns keep their name.
pub(in crate::lance) fn ranked_header(name: &str) -> String {
    let Some(title) = rank_column_title(name) else {
        return name.to_string();
    };
    if !PRIMARY_SCORES.contains(&name) {
        return title;
    }
    match RANK_COLUMNS.iter().find(|(rank, _)| *rank == name) {
        Some((_, Some(true))) => {
            crate::localization::format("lance.search.header_lower_better", &[("column", &title)])
        }
        Some((_, Some(false))) => {
            crate::localization::format("lance.search.header_higher_better", &[("column", &title)])
        }
        _ => title,
    }
}

/// A search-result grid: rank and score columns frozen right after the
/// row numbers with headers that say which way is better, so the reason
/// for the order stays on screen however wide the rows are. Selections and
/// the cell inspector keep using source column indices.
pub(in crate::lance) fn search_result_grid(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    ranked_grid(
        columns,
        rows,
        crate::tool_dialog::build_result_grid_from_slices,
        cx,
    )
}

/// [`search_result_grid`] with `menu` as its right-click menu.
pub(in crate::lance) fn search_result_grid_with_menu(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    menu: impl sqlly_datatable::ContextMenuProvider,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    ranked_grid(
        columns,
        rows,
        move |columns, rows, cx| {
            crate::tool_dialog::build_result_grid_with_menu_from_slices(columns, rows, menu, cx)
        },
        cx,
    )
}

fn ranked_grid(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    build: impl FnOnce(&[ResultColumn], &[Vec<CellValue>], &mut App) -> Option<Entity<SqllyDataTable>>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    let names: Vec<&str> = columns.iter().map(|column| column.name.as_str()).collect();
    let (mut order, mut frozen) = ranked_column_order(&names);
    // A `_rank` of 1, 2, 3, … only repeats the row numbers beside it.
    if let Some(rank) = names.iter().position(|name| *name == "_rank")
        && rank_repeats_row_numbers(rank, rows)
        && let Some(display) = order.iter().position(|&index| index == rank)
    {
        order.remove(display);
        if display < frozen {
            frozen -= 1;
        }
    }
    let labelled: Vec<ResultColumn> = columns
        .iter()
        .map(|column| ResultColumn {
            name: ranked_header(&column.name),
            ..column.clone()
        })
        .collect();
    let grid = build(&labelled, rows, cx)?;
    // A hybrid hit found by only one side has no rank or score from the
    // other: a dash instead of NULL, which keeps the numeric columns
    // numbers; the column's header tooltip says what the dash means.
    let component_columns: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| COMPONENT_COLUMNS.contains(&column.name.as_str()))
        .map(|(index, _)| index)
        .collect();
    super::null_text_for_columns(&grid, &component_columns, NOT_IN_LIST_MARK, cx);
    let scored: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| SCORE_COLUMNS.contains(&column.name.as_str()))
        .map(|(index, _)| index)
        .collect();
    super::score_columns(&grid, &scored, cx);
    // The readable titles hide the engine's column names; hovering a
    // header leads with the readable title, then what a dash means, then
    // the raw name (what an export or a query would use).
    for (index, column) in columns.iter().enumerate() {
        if let Some(title) = rank_column_title(&column.name) {
            let mut lines = vec![title];
            if component_columns.contains(&index) {
                lines.push(crate::localization::text("lance.search.not_in_list_legend"));
            }
            lines.push(crate::localization::format(
                "lance.search.engine_column_name",
                &[("name", &column.name)],
            ));
            super::header_tooltip(&grid, index, lines.join("\n"), cx);
        }
    }
    if frozen > 0 || order.len() < columns.len() {
        let state = grid.read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.set_column_order(&order);
            state.set_frozen_columns(frozen);
            cx.notify();
        });
    }
    Some(grid)
}

/// Whether source column `rank` holds exactly 1, 2, 3, … down the rows,
/// which the grid's own row numbers already show.
pub(in crate::lance) fn rank_repeats_row_numbers(rank: usize, rows: &[Vec<CellValue>]) -> bool {
    !rows.is_empty()
        && rows.iter().enumerate().all(|(index, row)| {
            let expected = index as i64 + 1;
            match row.get(rank) {
                Some(CellValue::I64(value)) => *value == expected,
                Some(CellValue::F64(value)) => *value == expected as f64,
                Some(CellValue::String(value)) => value.trim().parse::<i64>() == Ok(expected),
                _ => false,
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_equal_to_row_numbers_is_a_duplicate() {
        let rows = vec![
            vec![CellValue::I64(1), CellValue::String("a".into())],
            vec![CellValue::I64(2), CellValue::String("b".into())],
        ];
        assert!(rank_repeats_row_numbers(0, &rows));
        let gapped = vec![vec![CellValue::I64(1)], vec![CellValue::I64(3)]];
        assert!(!rank_repeats_row_numbers(0, &gapped));
        assert!(!rank_repeats_row_numbers(0, &[]));
        assert!(!rank_repeats_row_numbers(1, &rows));
    }

    #[test]
    fn rank_and_score_columns_lead_and_freeze() {
        let names = ["chunk_id", "text", "_distance", "region", "_rank"];
        assert_eq!(ranked_column_order(&names), (vec![4, 2, 0, 1, 3], 2));
        // Hybrid: only the fused score is frozen; its components follow
        // unfrozen, so the record's own columns can scroll into view.
        let hybrid = ["id", "_vector_rank", "_relevance_score", "_fts_rank"];
        assert_eq!(ranked_column_order(&hybrid), (vec![2, 1, 3, 0], 1));
        let with_rank = ["_fts_score", "_rank", "_score"];
        assert_eq!(ranked_column_order(&with_rank), (vec![1, 2, 0], 2));
        assert_eq!(ranked_column_order(&["a", "b"]), (vec![0, 1], 0));
    }

    #[test]
    fn only_scored_columns_get_a_direction_label() {
        assert_eq!(ranked_header("region"), "region");
        assert_eq!(ranked_header("_rank"), "Rank");
        assert_eq!(ranked_header("_distance"), "Distance (lower is better)");
        assert_eq!(
            ranked_header("_relevance_score"),
            "Relevance (higher is better)"
        );
        assert_eq!(ranked_header("_vector_rank"), "Vector rank");
        assert_eq!(ranked_header("_fts_score"), "Text score");
        // No engine column name reaches a header.
        for (name, _) in RANK_COLUMNS {
            assert!(!ranked_header(name).contains('_'), "{name}");
        }
    }
}

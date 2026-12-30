//! Render primitives shared by the Lance Studio panels.

use std::collections::HashMap;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, Entity, EntityId, Global, Hsla, IntoElement,
    ParentElement, SharedString, Styled, TextAlign, TextRun, WeakEntity, Window, canvas, div,
    point, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_datatable::grid::{GridState, SCROLLBAR_SIZE};

use crate::lance::theme::Theme;

mod header_slot;
mod readable;
mod search_grid;
mod type_label;
mod units;
mod verdict;

pub(super) use header_slot::{HEADER_SLOT_HEIGHT, header_slot, tab_bar_status_slot, text_line_box};
pub(super) use readable::{readable_inline, readable_lines, readable_map_split, readable_split};
pub(super) use search_grid::{search_result_grid, search_result_grid_with_menu};
pub(super) use type_label::arrow_type_label;
pub(super) use units::{
    SCORE_DECIMALS, bytes, distance as format_score, grid_count, grid_decimal, grid_distance,
    grid_ms, grid_trimmed,
};
pub(super) use verdict::*;

pub(super) fn text_column(name: &str, data_type: &str) -> ResultColumn {
    ResultColumn {
        name: name.to_string(),
        data_type: data_type.to_string(),
        nullable: true,
    }
}

pub(super) fn field(label_key: &'static str, control: AnyElement) -> AnyElement {
    use gpui::InteractiveElement as _;
    div()
        .debug_selector(move || format!("lance-field-{label_key}"))
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(2.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(label_key)),
        )
        .child(control)
        .into_any_element()
}

/// A labelled grid as tall as its rows need, at most 190 points, whose last
/// column fills the pane. With no grid it collapses to the label and one
/// dim line ("The columns are the same in both versions."), not an empty
/// box.
pub(super) fn grid_pane(
    label_key: &'static str,
    grid: Option<&Entity<SqllyDataTable>>,
    empty_key: &'static str,
    cx: &App,
) -> AnyElement {
    let label = div()
        .text_size(px(Theme::font_size_ratio(0.82)))
        .text_color(Theme::text_dim())
        .child(crate::localization::text(label_key));
    let Some(grid) = grid else {
        return div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .min_w_0()
            .child(label)
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(empty_key)),
            )
            .into_any_element();
    };
    let height = content_height(grid, Theme::scaled(190.0), cx);
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .flex_shrink_0()
        .child(label)
        .child(div().h(px(height)).child(filling_grid(grid)))
        .into_any_element()
}

/// A finished write's receipt: one line in the success colour saying what
/// happened, then its details (operation hash, fingerprint, tag) in dim
/// monospace, so a 64-character hash does not read as a second success.
pub(super) fn receipt_lines(
    success: String,
    details: impl IntoIterator<Item = String>,
) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(3.0)))
        .child(div().text_color(Theme::success()).child(success))
        .children(details.into_iter().map(|detail| {
            div()
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::font_size_ratio(0.78)))
                .text_color(Theme::text_dim())
                .child(detail)
        }))
}

pub(super) fn note(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

pub(super) fn note_text(key: &'static str) -> AnyElement {
    note(crate::localization::text(key))
}

pub(super) fn warning_text(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::warning())
        .child(text)
        .into_any_element()
}

pub(super) fn error_text(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::error())
        .child(text)
        .into_any_element()
}

pub(super) fn empty_text(key: &'static str) -> AnyElement {
    div()
        .py(px(Theme::scaled(16.0)))
        .text_color(Theme::text_dim())
        .child(crate::localization::text(key))
        .into_any_element()
}

/// A labelled grid sharing its row with other panes. With `max_height`
/// above zero it is as tall as its rows need, at most that many points (a
/// 2-row grid is 2 rows tall, not a tall box with a scrollbar); with zero it
/// fills the space its parent leaves, for the panel's main grid.
pub(super) fn resizable_pane(
    label_key: &'static str,
    grid: Option<&Entity<SqllyDataTable>>,
    empty_key: &'static str,
    max_height: f32,
    cx: &App,
) -> AnyElement {
    let pane = div().flex().flex_col().flex_1().min_w_0();
    let Some(grid) = grid else {
        return pane
            .child(section_label(label_key))
            .child(empty_text(empty_key))
            .into_any_element();
    };
    if max_height > 0.0 {
        let height = content_height(grid, Theme::scaled(max_height), cx);
        return pane
            .flex_shrink_0()
            .child(section_label(label_key))
            .child(div().h(px(height)).child(filling_grid(grid)))
            .into_any_element();
    }
    pane.min_h_0()
        .child(section_label(label_key))
        .child(div().flex_1().min_h_0().child(filling_grid(grid)))
        .into_any_element()
}

/// A labelled grid as tall as its rows need, at most `max_height` points
/// (a 2-row grid is 2 rows tall, not a tall box with a scrollbar), as wide
/// as its parent with the last column filling. With no grid it collapses
/// to the label and one dim line, like [`grid_pane`].
pub(super) fn sized_grid_pane(
    label_key: &'static str,
    grid: Option<&Entity<SqllyDataTable>>,
    empty_key: &'static str,
    max_height: f32,
    cx: &App,
) -> AnyElement {
    let Some(grid) = grid else {
        return grid_pane(label_key, None, empty_key, cx);
    };
    let height = content_height(grid, Theme::scaled(max_height), cx);
    div()
        .flex()
        .flex_col()
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .child(section_label(label_key))
        .child(div().h(px(height)).child(filling_grid(grid)))
        .into_any_element()
}

/// A panel's main grid, unlabelled: as tall as its rows need and at most
/// the space its parent leaves, so an 11-row schema ends under its last row
/// instead of drawing an empty grid down to the bottom of the window, and a
/// long one still scrolls inside the panel.
pub(super) fn rows_sized_grid(grid: &Entity<SqllyDataTable>, cx: &App) -> AnyElement {
    let height = content_height(grid, f32::MAX, cx);
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(
            // Shrinks (never grows) to the space left: the default flex
            // shrink, with the minimum height released.
            div()
                .w_full()
                .h(px(height))
                .min_h_0()
                .child(filling_grid(grid)),
        )
        .into_any_element()
}

/// Header plus every row (and a horizontal scrollbar when the columns
/// overflow is left to the grid), capped at `max`.
pub(super) fn content_height(grid: &Entity<SqllyDataTable>, max: f32, cx: &App) -> f32 {
    let state = grid.read(cx).state.read(cx);
    let rows = state.data.rows.len().max(1) as f32;
    capped_height(state.header_height, state.row_height, rows, max)
}

fn capped_height(header: f32, row: f32, rows: f32, max: f32) -> f32 {
    // Two points for the border lines, and room for a horizontal
    // scrollbar so the last row is never hidden under it. Whole points, so
    // the controls under the grid stay on the point grid (see
    // `lance::theme`).
    (header + row * rows + 2.0 + sqlly_datatable::grid::SCROLLBAR_SIZE)
        .min(max)
        .ceil()
}

/// Pixel height that shows a grid's header plus whole rows, at most
/// `max_rows` of them, so the bottom edge never cuts a row in half.
pub(super) fn grid_rows_height(grid: &Entity<SqllyDataTable>, max_rows: usize, cx: &App) -> f32 {
    let state = grid.read(cx).state.read(cx);
    whole_rows_height(
        state.header_height,
        state.row_height,
        state.data.rows.len(),
        max_rows,
    )
}

fn whole_rows_height(header: f32, row: f32, rows: usize, max_rows: usize) -> f32 {
    // Two points for the grid's top and bottom border lines, rounded up to
    // whole points like `capped_height`.
    (header + row * rows.clamp(1, max_rows.max(1)) as f32 + 2.0).ceil()
}

/// Pixel width of a grid's row numbers plus its columns, for a pane that
/// should end where the grid's columns end (its header strip spans the
/// whole pane otherwise).
pub(super) fn grid_content_width(grid: &Entity<SqllyDataTable>, cx: &App) -> f32 {
    let state = grid.read(cx).state.read(cx);
    state.row_header_width
        + state
            .data
            .columns
            .iter()
            .map(|column| column.width)
            .sum::<f32>()
        + 2.0
}

/// Like [`grid_content_width`], but with the last column at the width its
/// content needs rather than the width a filling pane stretched it to (see
/// `fill_to`), so a pane sized from it can shrink back.
pub(super) fn grid_natural_width(grid: &Entity<SqllyDataTable>, cx: &App) -> f32 {
    let state = grid.read(cx).state.clone();
    let id = state.entity_id();
    let state = state.read(cx);
    let Some((last, rest)) = state.data.columns.split_last() else {
        return state.row_header_width + 2.0;
    };
    let last_width = cx
        .try_global::<FillMemory>()
        .and_then(|memory| memory.0.get(&id))
        .filter(|entry| (last.width - entry.applied).abs() <= 0.5)
        .map_or(last.width, |entry| entry.natural);
    state.row_header_width + rest.iter().map(|column| column.width).sum::<f32>() + last_width + 2.0
}

/// A labelled grid sized to its content: whole rows (see
/// [`grid_rows_height`]) and, with `fit_width`, no wider than its columns.
pub(super) fn fitted_grid_pane(
    label_key: &'static str,
    grid: &Entity<SqllyDataTable>,
    max_rows: usize,
    fit_width: bool,
    cx: &App,
) -> AnyElement {
    let pane = div().flex().flex_col().min_w_0();
    let pane = if fit_width {
        pane.flex_shrink_0()
            .max_w_full()
            .w(px(grid_content_width(grid, cx)))
    } else {
        // Shares its row with other panes and fills its share, but starts
        // from the width its columns need: when the row has no room for
        // that (a long German statistic name on a narrow window), the pane
        // beside it wraps under it instead of the Value column hiding
        // behind a horizontal scrollbar.
        pane.flex_grow(1.0)
            .flex_shrink(1.0)
            .flex_basis(px(grid_natural_width(grid, cx).max(Theme::scaled(240.0))))
    };
    pane.child(section_label(label_key))
        .child(
            div()
                .h(px(grid_rows_height(grid, max_rows, cx)))
                .child(if fit_width {
                    grid.clone().into_any_element()
                } else {
                    filling_grid(grid)
                }),
        )
        .into_any_element()
}

/// A section heading: full-contrast semibold text, so it reads as a heading
/// and not as one more dim field label (see [`field`]).
pub(super) fn section_label(key: &'static str) -> AnyElement {
    section_text(crate::localization::text(key))
}

/// [`section_label`] for text that names something on screen.
pub(super) fn section_text(text: String) -> AnyElement {
    div()
        .pt(px(Theme::scaled(4.0)))
        .text_size(px(Theme::font_size_ratio(0.92)))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
        .into_any_element()
}

/// A slot one status line tall that transient messages ("Judgment saved.",
/// "Tick Allow changes…") render into, so a message appearing or clearing
/// never moves the controls below it. More than one line still grows it.
pub(super) fn status_slot(lines: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .justify_center()
        .min_h(px(Theme::scaled(26.0)))
        .children(lines)
        .into_any_element()
}

/// Transient status lines for the right end of a sub-tab bar (pass to
/// `TabBar::suffix`). The bar already has height, so a message appearing or
/// clearing moves nothing and no blank band is reserved under the tabs.
/// A message too long for the space wraps, which grows the bar.
pub(super) fn tab_bar_status(lines: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .items_end()
        .flex_shrink_0()
        .max_w(gpui::relative(0.6))
        .text_size(px(Theme::font_size_ratio(0.85)))
        .children(lines)
        .into_any_element()
}

pub(super) fn status_line(key: &'static str, color: Hsla) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(color)
        .child(crate::localization::text(key))
        .into_any_element()
}

pub(super) fn path_status_line(key: &'static str, value: &str, color: Hsla) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(color)
        .child(crate::localization::format(key, &[("path", value)]))
        .into_any_element()
}

pub(super) fn column(name_key: &'static str, data_type: &str) -> ResultColumn {
    text_column(&crate::localization::text(name_key), data_type)
}

/// Builds a standard read-only metadata grid shared across Lance Studio panels.
pub(crate) fn metadata_grid(
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<CellValue>>,
    cx: &mut App,
) -> Option<Entity<SqllyDataTable>> {
    crate::tool_dialog::build_result_grid(&crate::tool_dialog::ToolQuerySet { columns, rows }, cx)
}

/// Parses a trimmed integer in `min..=max`, returning `None` if empty,
/// non-numeric, or out of range.
#[allow(dead_code)]
pub(in crate::lance) fn parse_bounded_u64(raw: &str, min: u64, max: u64) -> Option<u64> {
    raw.trim()
        .parse::<u64>()
        .ok()
        .filter(|&value| value >= min && value <= max)
}

/// Parses a trimmed `usize` in `min..=max`, returning `None` if empty,
/// non-numeric, or out of range.
#[allow(dead_code)]
pub(in crate::lance) fn parse_bounded_usize(raw: &str, min: usize, max: usize) -> Option<usize> {
    raw.trim()
        .parse::<usize>()
        .ok()
        .filter(|&value| value >= min && value <= max)
}

/// Shared distance-metric ordering for Lance Studio select controls.
const DISTANCE_METRICS: [sqlly_lance::DistanceMetric; 3] = [
    sqlly_lance::DistanceMetric::L2,
    sqlly_lance::DistanceMetric::Cosine,
    sqlly_lance::DistanceMetric::Dot,
];

/// Index Autopsy's distance-metric select, in [`DISTANCE_METRICS`] order.
pub(in crate::lance) fn metric_items() -> Vec<String> {
    vec![
        "L2".to_string(),
        crate::localization::text("lance.maintenance.metric_cosine"),
        crate::localization::text("lance.maintenance.metric_dot"),
    ]
}

/// The search screens' distance-metric select, in [`DISTANCE_METRICS`] order.
pub(in crate::lance) fn search_metric_items() -> Vec<String> {
    DISTANCE_METRICS.into_iter().map(metric_label).collect()
}

/// A search's distance metric in the interface language. L2 and Hamming are
/// written the same in every language.
pub(in crate::lance) fn metric_label(metric: sqlly_lance::DistanceMetric) -> String {
    use sqlly_lance::DistanceMetric;
    match metric {
        DistanceMetric::L2 => "L2".to_string(),
        DistanceMetric::Cosine => crate::localization::text("lance.search.metric_cosine"),
        DistanceMetric::Dot => crate::localization::text("lance.search.metric_dot"),
        DistanceMetric::Hamming => "Hamming".to_string(),
    }
}

/// [`metric_label`] for the metric names retrieval runs record.
pub(in crate::lance) fn vector_metric_label(metric: sqlly_retrieval::VectorMetric) -> String {
    use sqlly_lance::DistanceMetric;
    use sqlly_retrieval::VectorMetric;
    metric_label(match metric {
        VectorMetric::Euclidean => DistanceMetric::L2,
        VectorMetric::Cosine => DistanceMetric::Cosine,
        VectorMetric::DotProduct => DistanceMetric::Dot,
        VectorMetric::Hamming => DistanceMetric::Hamming,
    })
}

/// Maps a select row index back to a [`sqlly_lance::DistanceMetric`].
pub(in crate::lance) fn metric_at(index: usize) -> Option<sqlly_lance::DistanceMetric> {
    DISTANCE_METRICS.get(index).copied()
}

/// Maps a [`sqlly_lance::DistanceMetric`] to its select row index.
pub(in crate::lance) fn metric_index(metric: sqlly_lance::DistanceMetric) -> usize {
    DISTANCE_METRICS
        .iter()
        .position(|&candidate| candidate == metric)
        .unwrap_or(0)
}

pub(super) fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
                character
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "table".into()
    } else {
        cleaned
    }
}

/// `value` with at most `places` decimals and no trailing zeros, so a count
/// reads `3`, not `3.000000`.
pub(super) fn trimmed_decimal(value: f64, places: usize) -> String {
    let text = format!("{value:.places$}");
    let text = if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text.as_str()
    };
    if text == "-0" {
        "0".into()
    } else {
        text.into()
    }
}

pub(super) fn optional_f64(value: Option<f64>) -> CellValue {
    value.map_or(CellValue::Null, CellValue::F64)
}

pub(super) fn shape_label(
    window: &Window,
    text: &str,
    font_size: f32,
    color: Hsla,
) -> gpui::ShapedLine {
    window.text_system().shape_line(
        SharedString::from(text.to_owned()),
        px(font_size),
        &[TextRun {
            len: text.len(),
            color,
            font: Theme::ui_font(),
            background_color: None,
            underline: None,
            strikethrough: None,
        }],
        None,
    )
}

/// Space around a painted chart's plot area (Index Autopsy Pareto chart,
/// Embedding Observatory norm histogram). The y-axis title sits in its own
/// band above the plot, so it never shares a line with the top tick label,
/// and the bottom band holds the x tick labels inside the canvas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ChartInsets {
    pub left: f32,
    pub right: f32,
    pub top: f32,
    pub bottom: f32,
    pub title_top: f32,
}

impl ChartInsets {
    /// `unit` is one scaled point (`Theme::scaled(1.0)`).
    pub fn for_font(font_size: f32, unit: f32) -> Self {
        let title_top = 3.0 * unit;
        let title_bottom = title_top + font_size * 1.3;
        // Tick labels are centred on their grid line and reach
        // `0.65 * font_size` above it.
        let top = title_bottom + 4.0 * unit + font_size * 0.65;
        Self {
            left: 48.0 * unit,
            right: 14.0 * unit,
            top,
            bottom: 12.0 * unit + font_size * 1.3,
            title_top,
        }
    }
}

pub(super) fn paint_label(
    window: &mut Window,
    cx: &mut App,
    text: &str,
    origin: (f32, f32),
    font_size: f32,
    color: Hsla,
) {
    let line = shape_label(window, text, font_size, color);
    let _ = line.paint(
        point(px(origin.0), px(origin.1)),
        px(font_size * 1.3),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

pub(super) fn paint_line(
    window: &mut Window,
    from: (f32, f32),
    to: (f32, f32),
    color: Hsla,
    width: f32,
) {
    let mut path = gpui::PathBuilder::stroke(px(width));
    path.move_to(point(px(from.0), px(from.1)));
    path.line_to(point(px(to.0), px(to.1)));
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

/// A primary button labeled from the catalog entry `label_key`, at normal
/// (input) height so it lines up with the inputs and selects it shares a
/// row with; a small button there sits 8px shorter than its neighbours.
pub(super) fn primary_row_button(
    id: impl Into<ElementId>,
    label_key: &'static str,
    disabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    disabled_edge(Button::new(id).primary(), disabled)
        .label(crate::localization::text(label_key))
        .on_click(on_click)
        .into_any_element()
}

/// Disables `button` and says why on hover when `reason` is set; leaves it
/// untouched otherwise. A disabled control should always say what it is
/// waiting for.
pub(super) fn disabled_because(button: Button, reason: Option<String>) -> Button {
    match reason {
        Some(reason) => disabled_edge(button, true).tooltip(reason),
        None => button,
    }
}

/// [`disabled_because`] for a ghost button, which has no edge or fill to
/// restyle: painting the disabled fill would draw a box inside the field
/// or row the ghost button sits on. Its label keeps [`Theme::disabled_label`].
pub(super) fn ghost_disabled_because(button: Button, reason: Option<String>) -> Button {
    match reason {
        Some(reason) => button
            .disabled(true)
            .text_color(Theme::disabled_label())
            .tooltip(reason),
        None => button,
    }
}

/// `button`, disabled when `disabled` is set, with an edge and a label that
/// can still be found: gpui-component fades a disabled button's border to
/// half the control border (about 1.7:1), so Back, First or Run and write
/// nearly vanish, and its label to half the muted ink (about 2.5:1).
/// [`Theme::disabled_control_border`] and [`Theme::disabled_label`] keep
/// 3:1. Its stock fill is tinted from the control border, which on dark
/// palettes is lighter than an enabled button and makes the disabled one
/// look raised; [`Theme::disabled_control_fill`] keeps it flat. A primary
/// button draws no border at all, so a disabled one is outlined to get the
/// same edge (the border sits inside its height).
pub(super) fn disabled_edge(button: Button, disabled: bool) -> Button {
    let button = button.disabled(disabled);
    if disabled {
        button
            .outline()
            .border_color(Theme::disabled_control_border())
            .text_color(Theme::disabled_label())
            .bg(Theme::disabled_control_fill())
    } else {
        button
    }
}

/// The catalog sentence `key` when `when` holds: one disabled-button
/// reason, chained with `or_else` so the first that applies is shown.
pub(super) fn reason(when: bool, key: &'static str) -> Option<String> {
    when.then(|| crate::localization::text(key))
}

/// The Close button of the panels above a table's rows (Find, SQL).
pub(super) fn panel_close_button(id: impl Into<ElementId>) -> Button {
    Button::new(id).label(crate::localization::text("lance.data.find_close_button"))
}

/// The Cancel button shown while a search or SQL query runs.
pub(super) fn query_cancel_button(id: impl Into<ElementId>) -> Button {
    Button::new(id).label(crate::localization::text("lance.table.cancel_button"))
}

/// The button that saves an embedding profile.
pub(super) fn save_profile_button(id: impl Into<ElementId>) -> Button {
    Button::new(id).label(crate::localization::text(
        "lance.search.embedding_profile_save_button",
    ))
}

/// The button that deletes the selected embedding profile.
pub(super) fn delete_profile_button(id: impl Into<ElementId>) -> Button {
    Button::new(id).label(crate::localization::text(
        "lance.search.embedding_profile_delete_button",
    ))
}

/// The sentence that replaces a profile read-only gate's "allow writes in
/// the connection settings" advice on a cloud connection, which can't be
/// made writable; `None` for any other gate or a local connection.
pub(super) fn cloud_gate_text(
    gate: crate::lance::management_model::PreviewGate,
    cloud: bool,
) -> Option<String> {
    (cloud && gate == crate::lance::management_model::PreviewGate::ProfileReadOnly)
        .then(|| crate::localization::text("lance.disabled_reason.cloud_read_only"))
}

/// Catalog key for why a write control is off on a read-only connection. A
/// cloud connection is read-only for good, so it is not sent to a setting.
pub(super) fn writes_off_key(cloud: bool) -> &'static str {
    if cloud {
        "lance.disabled_reason.cloud_read_only"
    } else {
        "lance.disabled_reason.writes_off"
    }
}

/// [`disabled_because`] as a builder step, so a button chain can say why
/// it is disabled where it used to say only that it is.
pub(super) trait DisabledWhy: Sized {
    fn disabled_why(self, reason: Option<String>) -> Self;
}

impl DisabledWhy for Button {
    fn disabled_why(self, reason: Option<String>) -> Self {
        disabled_because(self, reason)
    }
}

/// [`disabled_edge`] as a builder step: `.disabled(x)` for a button, with
/// a disabled border that stays findable (3:1 against the page).
pub(super) trait DisabledEdge: Sized {
    fn disabled_edged(self, disabled: bool) -> Self;
}

impl DisabledEdge for Button {
    fn disabled_edged(self, disabled: bool) -> Self {
        disabled_edge(self, disabled)
    }
}

/// `button` with the reason it cannot run shown beside it in dim text, so
/// the reason is visible without hovering (and repeated as its tooltip).
/// With no reason the button is left as the caller built it. Use
/// [`disabled_because`] where a row has no room for the line.
pub(super) fn action_with_reason(button: Button, reason: Option<String>) -> AnyElement {
    let note_text = reason.clone();
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
        .child(disabled_because(button, reason))
        // Takes the rest of the row and wraps inside it; with less than a
        // readable width left it moves under the button instead of running
        // off a narrow window's edge.
        .children(note_text.map(|text| {
            div()
                .flex_grow(1.0)
                .flex_shrink(1.0)
                .flex_basis(px(Theme::scaled(240.0)))
                .min_w_0()
                .child(note(text))
        }))
        .into_any_element()
}

/// The Cancel that replaces a running action: never filled (a Cancel is
/// not the primary action), at input height, and disabled once
/// cancellation was requested.
pub(super) fn cancel_button(
    id: impl Into<ElementId>,
    label_key: &'static str,
    requested: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    Button::new(id)
        .label(crate::localization::text(label_key))
        .disabled_why(reason(requested, "lance.disabled_reason.cancelling"))
        .on_click(on_click)
        .into_any_element()
}

/// A panel's sub-tab strip (Setup / Results / …): underline style one
/// size smaller than the section strip above it, so the tiers read as a
/// hierarchy, lined up with the content's 12-point inset. Tabs it has no
/// room for move into a "More" menu at its end. Returns the bar so the
/// caller can add a `suffix` (see [`tab_bar_status`]).
pub(super) fn sub_tab_bar(
    id: impl Into<SharedString>,
    labels: impl IntoIterator<Item = String>,
    selected: usize,
    on_click: impl Fn(&usize, &mut Window, &mut App) + 'static,
) -> crate::lance::tab_fit::FitTabBar {
    crate::lance::tab_fit::FitTabBar::new(
        id,
        labels,
        selected,
        crate::localization::text("lance.table.more_subtabs"),
        on_click,
    )
    .small()
}

/// A tool's header band with its sub-tab strip where the tool's name used
/// to be (the section strip right above already names the tool), so the
/// sub-tabs sit directly under the section tabs instead of a band lower.
/// The tabs take the left and keep their underline on the band's bottom
/// rule; the tool's own controls (`controls`, the header row it built,
/// minus its name) keep the right and wrap inside their slot on a narrow
/// window rather than pushing the tabs onto a line of their own.
pub(super) fn tabbed_header(tabs: AnyElement, controls: gpui::Div) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_end()
        .flex_shrink_0()
        .border_b_1()
        .border_color(Theme::border())
        .child(
            div()
                .flex_1()
                .min_w(px(Theme::scaled(180.0)))
                // Over the band's rule, so the strip's own bottom line and
                // the rule read as one line.
                .mb(px(-1.0))
                .child(tabs),
        )
        .child(
            controls
                .flex_wrap()
                .flex_shrink(1.0)
                .min_w_0()
                .justify_end()
                .self_center()
                // Whole points, so the panel under the band starts on one
                // (see `lance::theme`).
                .py(px(Theme::scaled(4.0).round()))
                .border_b_0(),
        )
        .into_any_element()
}

/// A quiet "About …" disclosure toggle (ghost chevron button) for the
/// explanations and caveats a panel keeps collapsed by default. The caller
/// owns the open flag and renders the body under it when `open`.
pub(super) fn disclosure_toggle(
    id: impl Into<ElementId>,
    label_key: &'static str,
    open: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    natural_width(
        Button::new(id)
            .ghost()
            // An xsmall button is 18.5 points tall, which leaves everything
            // under a disclosure on a half point (see `lance::theme`).
            .xsmall_whole()
            .icon(crate::icons::disclosure_chevron(open))
            .label(crate::localization::text(label_key))
            .on_click(on_click),
    )
}

/// Whole-point sizes for Lance's compact buttons. gpui-component sizes a
/// `.small()` button at 1.5 rem and an `.xsmall()` one at 1.25 rem, which
/// at the app's interface font come out 22.4 and 18.7 points tall, so the
/// button and everything under it land on a fractional point (see
/// `lance::theme`). Use these in place of `.small()` and `.xsmall()` for a
/// button that is genuinely compact (a row's inline action, a disclosure,
/// a Cancel in a status line); a row's main action or a button beside
/// input-height controls stays at the normal size.
pub(super) trait WholePointSize: Sized {
    /// `.small()`, 24 points tall.
    fn small_whole(self) -> Self;
    /// `.xsmall()`, 20 points tall.
    fn xsmall_whole(self) -> Self;
    /// An icon-only `.small()` button, 24 points square.
    fn small_icon_whole(self) -> Self;
    /// An icon-only `.xsmall()` button, 20 points square.
    fn xsmall_icon_whole(self) -> Self;
}

/// [`WholePointSize::small_whole`]'s height in points.
pub(super) const SMALL_BUTTON_HEIGHT: f32 = 24.0;
/// [`WholePointSize::xsmall_whole`]'s height in points.
pub(super) const XSMALL_BUTTON_HEIGHT: f32 = 20.0;

impl WholePointSize for Button {
    fn small_whole(self) -> Self {
        self.small().h(px(SMALL_BUTTON_HEIGHT))
    }

    fn xsmall_whole(self) -> Self {
        self.xsmall().h(px(XSMALL_BUTTON_HEIGHT))
    }

    fn small_icon_whole(self) -> Self {
        self.small().size(px(SMALL_BUTTON_HEIGHT))
    }

    fn xsmall_icon_whole(self) -> Self {
        self.xsmall().size(px(XSMALL_BUTTON_HEIGHT))
    }
}

/// [`disclosure_toggle`] with a label built at render time (one that
/// carries numbers, say).
pub(super) fn disclosure_toggle_text(
    id: impl Into<ElementId>,
    label: String,
    open: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    natural_width(
        Button::new(id)
            .ghost()
            .xsmall()
            .h(px(20.0))
            .icon(crate::icons::disclosure_chevron(open))
            .label(label)
            .on_click(on_click),
    )
}

/// A segmented control in a slot of whole points: its track is
/// 22 + 2 × 3 points scaled by 1.15 (32.2), which would leave the
/// controls under or beside it on a fractional point (see `lance::theme`).
pub(super) fn whole_point_segments(control: impl IntoElement) -> gpui::Div {
    let s = crate::theme::Theme::scaled;
    div()
        .flex()
        .flex_row()
        .flex_shrink_0()
        // Top-aligned, not centred: centring the unrounded track in the
        // whole-point slot put its edges on a half point.
        .items_start()
        .h(px((s(22.0) + 2.0 * s(3.0)).ceil()))
        .child(control)
}

/// Keeps a button at its natural width inside a column, which would
/// otherwise stretch it across the whole panel.
pub(super) fn natural_width(button: impl IntoElement) -> AnyElement {
    div().flex().flex_row().child(button).into_any_element()
}

/// The width of a select showing `labels`: its natural width, wide enough
/// for the longest label plus the padding and chevron, between `min` and
/// `max` (unscaled points), so a translated label is not cut off and a
/// short one does not sit in a wide empty box.
pub(super) fn select_width<S: AsRef<str>>(
    labels: impl IntoIterator<Item = S>,
    min: f32,
    max: f32,
) -> gpui::Pixels {
    px(Theme::scaled(select_width_points(labels, min, max)))
}

/// [`select_width`] before scaling. Text width is estimated per character
/// (wide East Asian characters count double) for the 14 pt UI font.
fn select_width_points<S: AsRef<str>>(
    labels: impl IntoIterator<Item = S>,
    min: f32,
    max: f32,
) -> f32 {
    const NARROW: f32 = 7.6;
    const WIDE: f32 = 14.0;
    // Left and right padding, the chevron and the gap before it.
    const CHROME: f32 = 46.0;
    let text = labels
        .into_iter()
        .map(|label| {
            label
                .as_ref()
                .chars()
                .map(|c| if is_wide_char(c) { WIDE } else { NARROW })
                .sum::<f32>()
        })
        .fold(0.0_f32, f32::max);
    (text + CHROME).clamp(min, max).ceil()
}

fn is_wide_char(c: char) -> bool {
    matches!(c as u32,
        0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6)
}

/// Centres a small button in a slot as tall as a medium input, for rows
/// that bottom-align labelled fields (`items_end`): a bare small button
/// sits on the fields' baseline and its middle ends up below theirs.
pub(super) fn beside_inputs(button: impl IntoElement) -> AnyElement {
    div()
        .flex_shrink_0()
        .h_8()
        .flex()
        .items_center()
        .child(button)
        .into_any_element()
}

/// A status line whose catalog message takes one `{detail}` placeholder.
pub(super) fn status_detail(key: &'static str, detail: &str, color: Hsla) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(color)
        .child(crate::localization::format(key, &[("detail", detail)]))
        .into_any_element()
}

/// Shows `text` (upright, no NULL tint) instead of "NULL" in the given
/// source columns: the words carry the meaning, not a slant. Display only, the cells stay null for sorting, copying
/// and export. Used for ranks a lane did not return ("not in list").
pub(super) fn null_text_for_columns(
    grid: &Entity<SqllyDataTable>,
    columns: &[usize],
    text: &str,
    cx: &mut App,
) {
    let text = text.to_string();
    edit_column_overrides(grid, columns, cx, move |column| {
        column.null = Some(sqlly_datatable::config::NullFormat {
            text: text.clone(),
            italic: false,
            background: false,
        });
    });
}

/// Shows the given source columns with [`SCORE_DECIMALS`] decimals, the
/// same precision [`distance`] uses in text.
pub(super) fn score_columns(grid: &Entity<SqllyDataTable>, columns: &[usize], cx: &mut App) {
    decimal_columns(grid, columns, SCORE_DECIMALS, cx);
}

/// Shows the given source columns with exactly `decimals` digits after the
/// point (recall to 3, milliseconds to 2), instead of the grid's default.
pub(super) fn decimal_columns(
    grid: &Entity<SqllyDataTable>,
    columns: &[usize],
    decimals: usize,
    cx: &mut App,
) {
    let default_number = grid.read(cx).state.read(cx).config.default_number;
    edit_column_overrides(grid, columns, cx, |column| {
        column.number = Some(with_decimals(column.number, default_number, decimals));
    });
}

/// Right-aligns the given text source columns, for columns that hold
/// already-localized numbers as text (a count beside decimals) so the
/// values line up like the grid's numeric columns.
pub(super) fn right_aligned_text_columns(
    grid: &Entity<SqllyDataTable>,
    columns: &[usize],
    cx: &mut App,
) {
    let default_string = grid.read(cx).state.read(cx).config.default_string.clone();
    edit_column_overrides(grid, columns, cx, |column| {
        let mut string = column
            .string
            .clone()
            .unwrap_or_else(|| default_string.clone());
        string.alignment = sqlly_datatable::config::TextAlignment::Right;
        column.string = Some(string);
    });
}

/// A column's number format with `decimals` places, built on the grid's
/// own default (the app-wide decimal and grouping characters) rather than
/// the grid crate's English one, so only the precision changes.
fn with_decimals(
    current: Option<sqlly_datatable::config::NumberFormat>,
    default_number: sqlly_datatable::config::NumberFormat,
    decimals: usize,
) -> sqlly_datatable::config::NumberFormat {
    let mut number = current.unwrap_or(default_number);
    number.decimals = decimals;
    number
}

/// Shows `text` when the pointer rests on the header of source column
/// `column`.
pub(super) fn header_tooltip(
    grid: &Entity<SqllyDataTable>,
    column: usize,
    text: String,
    cx: &mut App,
) {
    edit_column_overrides(grid, &[column], cx, move |override_| {
        override_.header_tooltip = Some(text.clone());
    });
}

fn edit_column_overrides(
    grid: &Entity<SqllyDataTable>,
    columns: &[usize],
    cx: &mut App,
    edit: impl Fn(&mut sqlly_datatable::config::ColumnOverride),
) {
    if columns.is_empty() {
        return;
    }
    let state = grid.read(cx).state.clone();
    state.update(cx, |state, cx| {
        let mut config = state.config.clone();
        let needed = columns.iter().max().map_or(0, |max| max + 1);
        if config.column_overrides.len() < needed {
            config
                .column_overrides
                .resize_with(needed, Default::default);
        }
        for &column in columns {
            edit(&mut config.column_overrides[column]);
        }
        state.set_config(config);
        cx.notify();
    });
}

/// A millisecond figure as every Lance tool writes it in prose: two
/// decimals with trailing zeros dropped ("15", "15.5", "1.85"), whole
/// numbers from 100 ms up, in the active language's number format
/// ("1,85" in German). The caller's text supplies the unit.
pub(in crate::lance) fn ms_text(ms: f64) -> String {
    if !ms.is_finite() {
        return ms.to_string();
    }
    if ms.abs() >= 100.0 {
        return crate::localization::decimal(ms, 0);
    }
    let fixed = format!("{ms:.2}");
    let trimmed = fixed.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        return "0".to_string();
    }
    let decimals = trimmed.split_once('.').map_or(0, |(_, frac)| frac.len());
    crate::localization::decimal(ms, decimals)
}

/// "not in list": what a rank or score cell shows when that lane did not
/// return the record (instead of NULL).
pub(super) fn not_in_list_text() -> String {
    crate::localization::text("lance.search.not_in_list")
}

/// Pins the first `count` columns of `grid` beside the row numbers, so a
/// wide grid keeps its identifying column on screen while it scrolls.
pub(super) fn freeze_leading_columns(grid: &Entity<SqllyDataTable>, count: usize, cx: &mut App) {
    let state = grid.read(cx).state.clone();
    state.update(cx, |state, cx| {
        state.set_frozen_columns(count);
        cx.notify();
    });
}

// --- Grids that fill their pane -------------------------------------------
//
// Lets a grid's last column take the width its pane has left over, so a
// narrow result set ends at the pane's right edge instead of leaving an
// empty header band beside its columns, and a long last column (a note,
// a caveat) gets the room it needs before it is cut short.

/// `grid`, sized to its parent, with its last column widened to fill the
/// grid's viewport. The column never shrinks below the width it was built
/// with (or the width the user dragged it to), so a narrow pane scrolls
/// instead of squeezing it.
pub(super) fn filling_grid(grid: &Entity<SqllyDataTable>) -> AnyElement {
    // Held weakly: a rebuilt grid drops the old table.
    let table = grid.downgrade();
    div()
        .relative()
        .size_full()
        // Painted under the grid: it only measures, and the width it sets
        // shows on the next frame.
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), _window, cx| {
                    let Some(table) = table.upgrade() else {
                        return;
                    };
                    let state = table.read(cx).state.clone();
                    fill_to(
                        &state,
                        f32::from(bounds.size.width),
                        f32::from(bounds.size.height),
                        cx,
                    );
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
        .child(grid.clone())
        .into_any_element()
}

/// The last column's width before filling, and the width the fill set, per
/// grid state. A current width that differs from `applied` means something
/// else (the user's drag, a rebuild) set it, and it becomes the new floor.
#[derive(Default)]
struct FillMemory(HashMap<EntityId, FillEntry>);

struct FillEntry {
    state: WeakEntity<GridState>,
    natural: f32,
    applied: f32,
}

impl Global for FillMemory {}

fn fill_to(state: &Entity<GridState>, width: f32, height: f32, cx: &mut App) {
    let state = state.clone();
    let (current, others, viewport) = {
        let grid = state.read(cx);
        let Some((last, rest)) = grid.data.columns.split_last() else {
            return;
        };
        if grid.resizing_col.is_some() || width <= 0.0 {
            return;
        }
        let rows_height = grid.display_row_count() as f32 * grid.row_height;
        let rows_viewport = height - grid.header_height - grid.status_bar_height;
        (
            last.width,
            rest.iter().map(|column| column.width).sum::<f32>(),
            viewport_width(width, grid.row_header_width, rows_height > rows_viewport),
        )
    };
    let id = state.entity_id();
    let memory = cx.default_global::<FillMemory>();
    let remembered = memory
        .0
        .get(&id)
        .map(|entry| (entry.natural, entry.applied));
    let (natural, target) = next_fill(remembered, current, others, viewport);
    if let Some(entry) = memory.0.get_mut(&id) {
        entry.natural = natural;
        entry.applied = target;
    } else {
        memory.0.retain(|_, entry| entry.state.upgrade().is_some());
        memory.0.insert(
            id,
            FillEntry {
                state: state.downgrade(),
                natural,
                applied: target,
            },
        );
    }
    if (target - current).abs() > 0.5 {
        cx.defer(move |cx| {
            state.update(cx, |grid, cx| {
                if let Some(last) = grid.data.columns.last_mut() {
                    last.width = target;
                    grid.recompute();
                    cx.notify();
                }
            });
        });
    }
}

/// Width the columns can use without a horizontal scrollbar: the pane less
/// the row numbers, the vertical scrollbar when rows overflow, and the
/// grid's border lines.
fn viewport_width(pane: f32, row_header: f32, vertical_scrollbar: bool) -> f32 {
    let scrollbar = if vertical_scrollbar {
        SCROLLBAR_SIZE
    } else {
        0.0
    };
    pane - row_header - scrollbar - 2.0
}

/// The last column's floor and its filled width. `remembered` is the
/// previous (floor, applied width); a `current` width other than the one
/// applied was set by someone else and becomes the floor.
fn next_fill(
    remembered: Option<(f32, f32)>,
    current: f32,
    others: f32,
    viewport: f32,
) -> (f32, f32) {
    let natural = match remembered {
        Some((natural, applied)) if (current - applied).abs() <= 0.5 => natural,
        _ => current,
    };
    (natural, natural.max((viewport - others).floor()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_width_fits_the_longest_label_within_bounds() {
        let short = select_width_points(["Table"], 140.0, 320.0);
        assert_eq!(short, 140.0);
        let german = select_width_points(
            ["Ganze Tabelle", "Zeilen, die einem Filter entsprechen"],
            140.0,
            320.0,
        );
        assert!(german > 300.0 && german <= 320.0, "{german}");
        let current = select_width_points(["Aktuelle Index-Einstellungen"], 140.0, 360.0);
        assert!(current > 250.0, "{current}");
        let japanese = select_width_points(["現在のインデックス設定"], 140.0, 360.0);
        assert!(japanese > 180.0, "{japanese}");
        assert_eq!(select_width_points(["x".repeat(200)], 140.0, 360.0), 360.0);
    }

    #[test]
    fn score_precision_keeps_the_app_decimal_characters() {
        let app = sqlly_datatable::config::NumberFormat {
            decimal_char: ',',
            thousands_char: '.',
            ..Default::default()
        };
        let number = with_decimals(None, app, SCORE_DECIMALS);
        assert_eq!(number.decimals, 4);
        assert_eq!((number.decimal_char, number.thousands_char), (',', '.'));
        let mut own = app;
        own.decimals = 1;
        own.decimal_char = '.';
        assert_eq!(with_decimals(Some(own), app, 3).decimal_char, '.');
    }

    #[test]
    fn milliseconds_read_the_same_in_every_tool() {
        assert_eq!(ms_text(15.0), "15");
        assert_eq!(ms_text(15.000_4), "15");
        assert_eq!(ms_text(15.5), "15.5");
        assert_eq!(ms_text(1.854), "1.85");
        assert_eq!(ms_text(4.166), "4.17");
        assert_eq!(ms_text(0.0), "0");
        assert_eq!(ms_text(-0.001), "0");
        assert_eq!(ms_text(123.6), "124");
    }

    #[test]
    fn the_axis_title_clears_the_top_tick_label() {
        for (font_size, unit) in [(9.0, 1.0), (12.0, 1.25), (18.0, 2.0)] {
            let insets = ChartInsets::for_font(font_size, unit);
            let title_bottom = insets.title_top + font_size * 1.3;
            let top_label_top = insets.top - font_size * 0.65;
            assert!(title_bottom < top_label_top, "{font_size} {unit}");
            // The x tick labels (drawn 6 units under the plot) fit inside.
            assert!(6.0 * unit + font_size * 1.3 <= insets.bottom);
        }
    }

    #[test]
    fn sized_panes_fit_short_grids_and_cap_long_ones() {
        let short = capped_height(30.0, 24.0, 2.0, 400.0);
        assert!(short < 120.0, "{short}");
        assert_eq!(capped_height(30.0, 24.0, 200.0, 400.0), 400.0);
    }

    #[test]
    fn grid_height_holds_only_whole_rows() {
        assert_eq!(
            whole_rows_height(32.0, 24.0, 7, 12),
            32.0 + 7.0 * 24.0 + 2.0
        );
        assert_eq!(
            whole_rows_height(32.0, 24.0, 40, 12),
            32.0 + 12.0 * 24.0 + 2.0
        );
        // An empty grid still shows one row of space under its header.
        assert_eq!(whole_rows_height(32.0, 24.0, 0, 12), 32.0 + 24.0 + 2.0);
    }

    #[test]
    fn sanitize_filename_keeps_safe_characters_and_never_returns_empty() {
        assert_eq!(sanitize_filename("items_2024"), "items_2024");
        assert_eq!(sanitize_filename("my table/v2"), "my_table_v2");
        assert_eq!(sanitize_filename("///"), "___");
        assert_eq!(sanitize_filename(""), "table");
    }

    #[test]
    fn the_last_column_grows_into_the_free_width_and_shrinks_back_to_its_floor() {
        // 300 of columns in a 700-wide viewport: the last (100) takes 400 more.
        let (natural, wide) = next_fill(None, 100.0, 200.0, 700.0);
        assert_eq!((natural, wide), (100.0, 500.0));
        // The pane narrows: back down, but never below the built width.
        assert_eq!(
            next_fill(Some((natural, wide)), wide, 200.0, 250.0),
            (100.0, 100.0)
        );
        assert_eq!(
            next_fill(Some((natural, wide)), wide, 200.0, 450.0),
            (100.0, 250.0)
        );
    }

    #[test]
    fn a_width_set_elsewhere_becomes_the_new_floor() {
        // The user dragged the filled column (500) out to 640.
        assert_eq!(
            next_fill(Some((100.0, 500.0)), 640.0, 200.0, 700.0),
            (640.0, 640.0)
        );
    }

    #[test]
    fn the_viewport_leaves_room_for_row_numbers_and_the_scrollbar() {
        assert_eq!(viewport_width(500.0, 40.0, false), 458.0);
        assert_eq!(viewport_width(500.0, 40.0, true), 458.0 - SCROLLBAR_SIZE);
    }

    #[test]
    fn cloud_connections_are_never_sent_to_the_read_only_setting() {
        use crate::lance::management_model::PreviewGate;
        assert_eq!(writes_off_key(false), "lance.disabled_reason.writes_off");
        assert_eq!(
            writes_off_key(true),
            "lance.disabled_reason.cloud_read_only"
        );
        assert_eq!(
            cloud_gate_text(PreviewGate::ProfileReadOnly, true),
            Some(crate::localization::text(
                "lance.disabled_reason.cloud_read_only"
            ))
        );
        assert_eq!(cloud_gate_text(PreviewGate::ProfileReadOnly, false), None);
        // Other gates keep their own wording on a cloud connection too.
        assert_eq!(cloud_gate_text(PreviewGate::RuntimeReadOnly, true), None);
        assert_eq!(
            cloud_gate_text(PreviewGate::HistoricalCheckout(3), true),
            None
        );
        let cloud = crate::localization::text("lance.disabled_reason.cloud_read_only");
        assert!(
            !cloud.contains("Read-only to") && !cloud.contains("Select"),
            "{cloud}"
        );
    }

    /// ⌘↩ runs a Lance panel's main action. `modifiers.platform` is the
    /// Super/Windows key off macOS, so every panel must ask for the platform
    /// primary modifier (Ctrl there) the way the rest of the app does.
    #[test]
    fn lance_run_shortcuts_use_the_platform_primary_modifier() {
        fn visit(dir: &std::path::Path, offenders: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, offenders);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let text = std::fs::read_to_string(&path)
                        .unwrap()
                        .replace("\r\n", "\n");
                    let squashed: String = text.split_whitespace().collect();
                    if squashed.contains("==\"enter\"&&keystroke.modifiers.platform") {
                        offenders.push(path.display().to_string());
                    }
                }
            }
        }
        let mut offenders = Vec::new();
        visit(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/lance"),
            &mut offenders,
        );
        assert!(
            offenders.is_empty(),
            "Super+Enter off macOS in {offenders:?}"
        );
        let ctrl = gpui::Modifiers {
            control: true,
            ..Default::default()
        };
        let cmd = gpui::Modifiers {
            platform: true,
            ..Default::default()
        };
        assert_eq!(
            crate::keybindings::primary_modifier(&cmd),
            cfg!(target_os = "macos")
        );
        assert_eq!(
            crate::keybindings::primary_modifier(&ctrl),
            !cfg!(target_os = "macos")
        );
    }
}

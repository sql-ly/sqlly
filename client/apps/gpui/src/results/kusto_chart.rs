//! Draws a [`KustoChart`]: the chart a query's `render` asked for, a time
//! line with lanes, or a table of group totals. The mapping from a render
//! instruction to marks lives in `sqlly_kusto::time_views`; this file only
//! paints, labels and handles the pointer. It knows nothing of the results
//! panel, so any view can hold one.

use std::cell::Cell;
use std::rc::Rc;

use base64::Engine as _;
use gpui::{
    AnyElement, Bounds, Context, Div, Entity, FontWeight, Hsla, InteractiveElement as _,
    IntoElement, MouseMoveEvent, ParentElement as _, Pixels, Render,
    StatefulInteractiveElement as _, Styled as _, Window, canvas, div, fill, point,
    prelude::FluentBuilder as _, px, relative, size,
};
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::time_views::{
    self, Category, ChartBody, ChartNote, ChartProblem, KustoChart, Mark, Panel, Points,
    RenderKind, RenderSpec, Slice, Timeline, XAxis,
};

use crate::chosen_button::ChosenButton as _;
use crate::localization;
use crate::result_cell_format::{ResolvedZone, render_in_zone};
use crate::theme::Theme;
use crate::tooltip::AppTooltip as _;

/// Values listed in the hover box.
const HOVER_VALUES: usize = 12;
/// Columns offered as slices or group keys.
const KEY_COLUMNS: usize = 16;

/// What a chart is drawn from.
#[derive(Clone)]
pub(crate) struct ChartData {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
    pub zone: ResolvedZone,
    /// `rows` holds only the first rows of the result.
    pub truncated: bool,
    /// Some values were cut short on their way to the grid, so arrays among
    /// them cannot be read.
    pub cut_values: bool,
    /// The grid's filter left rows out. Reading the values again would bring
    /// those rows back.
    pub filtered: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Mode {
    Chart,
    Timeline { slices: Vec<usize>, tree: bool },
    Groups { by: usize },
}

pub(crate) enum KustoChartEvent {
    /// Go back to the rows.
    ShowGrid,
    /// Run the query again for the values that were cut short.
    ReadFullValues,
}

impl gpui::EventEmitter<KustoChartEvent> for KustoChartView {}

pub(crate) struct KustoChartView {
    data: ChartData,
    /// What the query asked for, if it asked.
    asked: Option<RenderSpec>,
    spec: RenderSpec,
    mode: Mode,
    chart: Result<KustoChart, ChartProblem>,
    panels: Rc<Vec<Panel>>,
    hidden: Vec<usize>,
    /// Panel and the fraction across it under the pointer.
    hover: Option<(usize, f32, f32)>,
    bounds: Vec<Rc<Cell<Option<Bounds<Pixels>>>>>,
    /// The rows are OpenTelemetry spans with parents.
    has_tree: bool,
    /// Lanes whose children are folded away.
    folded: Vec<usize>,
    selected_lane: Option<usize>,
    /// Rows of the selected lane, or the group totals.
    grid: Option<Entity<SqllyDataTable>>,
    /// Whether the host can run the query again for full values.
    can_read_full: bool,
    reading_full: bool,
}

impl KustoChartView {
    pub(crate) fn new(
        data: ChartData,
        asked: Option<RenderSpec>,
        can_read_full: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let spec = asked.clone().unwrap_or_default();
        let mut view = Self {
            data,
            asked,
            spec,
            mode: Mode::Chart,
            chart: Err(ChartProblem::NoRows),
            panels: Rc::default(),
            hidden: Vec::new(),
            hover: None,
            bounds: Vec::new(),
            has_tree: false,
            folded: Vec::new(),
            selected_lane: None,
            grid: None,
            can_read_full,
            reading_full: false,
        };
        view.rebuild(cx);
        view
    }

    /// The columns it was given, without the ones masked at the time.
    pub(super) fn columns(&self) -> &[ResultColumn] {
        &self.data.columns
    }

    pub(crate) fn set_data(&mut self, data: ChartData, cx: &mut Context<Self>) {
        self.data = data;
        self.reading_full = false;
        self.rebuild(cx);
    }

    pub(crate) fn set_reading_full(&mut self, reading: bool, cx: &mut Context<Self>) {
        self.reading_full = reading;
        cx.notify();
    }

    /// The chart as it is set now, for a saved result.
    pub(crate) fn spec(&self) -> &RenderSpec {
        &self.spec
    }

    pub(crate) fn show_kind(&mut self, kind: RenderKind, cx: &mut Context<Self>) {
        self.spec = match &self.asked {
            Some(asked) if asked.kind == kind => asked.clone(),
            // Columns the query named still hold for another kind of chart.
            Some(asked) => RenderSpec {
                kind,
                ..asked.clone()
            },
            None => RenderSpec::new(kind),
        };
        self.mode = Mode::Chart;
        self.hidden.clear();
        self.rebuild(cx);
    }

    pub(crate) fn show_timeline(&mut self, cx: &mut Context<Self>) {
        let first = self.key_columns().first().copied();
        self.mode = Mode::Timeline {
            slices: first.into_iter().collect(),
            tree: time_views::span_tree(&self.data.columns, &self.data.rows).is_some(),
        };
        self.rebuild(cx);
    }

    pub(crate) fn show_groups(&mut self, by: Option<usize>, cx: &mut Context<Self>) {
        let by = by.or_else(|| self.key_columns().first().copied());
        self.mode = Mode::Groups {
            by: by.unwrap_or(0),
        };
        self.rebuild(cx);
    }

    /// Columns to slice or group by: text and booleans, then any other when
    /// there are none.
    fn key_columns(&self) -> Vec<usize> {
        let text = |c: &ResultColumn| matches!(c.data_type.as_str(), "string" | "guid" | "bool");
        let columns = &self.data.columns;
        let keys: Vec<usize> = (0..columns.len()).filter(|i| text(&columns[*i])).collect();
        if keys.is_empty() {
            (0..columns.len()).collect()
        } else {
            keys
        }
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.hover = None;
        self.folded.clear();
        self.selected_lane = None;
        self.grid = None;
        let ChartData { columns, rows, .. } = &self.data;
        self.has_tree = time_views::span_tree(columns, rows).is_some();
        self.chart = match &self.mode {
            Mode::Chart => time_views::build(&self.spec, columns, rows),
            Mode::Timeline { slices, tree } => {
                let found = match time_views::span_tree(columns, rows) {
                    Some(found) if *tree => Ok(found),
                    _ => time_views::time_pivot(columns, rows, slices),
                };
                found.map(|(timeline, notes)| KustoChart {
                    spec: RenderSpec::new(RenderKind::TimePivot),
                    body: ChartBody::Timeline(timeline),
                    notes,
                })
            }
            Mode::Groups { by } => {
                let table = time_views::group_by(columns, rows, *by);
                self.grid = crate::tool_dialog::build_figures_grid(&table.columns, &table.rows, cx);
                Err(ChartProblem::NoRows)
            }
        };
        self.replot(cx);
    }

    fn replot(&mut self, cx: &mut Context<Self>) {
        self.panels = Rc::new(match &self.chart {
            Ok(KustoChart {
                body: ChartBody::Points(points),
                spec,
                ..
            }) => time_views::plot(spec, points, &self.hidden),
            _ => Vec::new(),
        });
        self.bounds = self.panels.iter().map(|_| Rc::default()).collect();
        self.hover = None;
        cx.notify();
    }

    fn select_lane(&mut self, index: usize, cx: &mut Context<Self>) {
        self.selected_lane = Some(index);
        let rows: Vec<Vec<CellValue>> = match &self.chart {
            Ok(KustoChart {
                body: ChartBody::Timeline(timeline),
                ..
            }) => timeline
                .lanes
                .get(index)
                .map(|lane| {
                    lane.spans
                        .iter()
                        .filter_map(|span| self.data.rows.get(span.row).cloned())
                        .collect()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let columns = crate::tool_dialog::figure_columns(&self.data.columns);
        self.grid = crate::tool_dialog::build_result_grid_from_slices(&columns, &rows, cx);
        cx.notify();
    }

    fn time_label(&self, ms: f64, pattern: &str) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms.round() as i64)
            .map(|at| render_in_zone(at, &self.data.zone, pattern))
            .unwrap_or_default()
    }

    /// The display zone's offset at `ms`, so ticks fall on its midnights.
    fn zone_offset(&self, ms: f64) -> f64 {
        time_views::time_ms(&self.time_label(ms, "%Y-%m-%dT%H:%M:%S%.3f"))
            .map_or(0.0, |local| local - ms.round())
    }

    fn x_label(&self, points: &Points, at: f64) -> String {
        match &points.axis {
            XAxis::Time => self.time_label(at, "%Y-%m-%d %H:%M:%S%.f"),
            XAxis::Number => number(at),
            XAxis::Categories(categories) => categories
                .get(at.round().max(0.0) as usize)
                .map(|c| self.category_label(c))
                .unwrap_or_default(),
        }
    }

    fn category_label(&self, category: &Category) -> String {
        match category {
            Category::Text(text) => text.clone(),
            Category::Time(at) => self.time_label(*at, "%Y-%m-%d %H:%M"),
        }
    }

    /// Position (0 to 1) and text of each label on the x axis.
    fn x_ticks(&self, points: &Points, panel: &Panel) -> Vec<(f32, String)> {
        match &points.axis {
            XAxis::Time => {
                let offset = self.zone_offset(panel.x.min);
                let (ticks, pattern) = time_views::time_ticks(panel.x.min, panel.x.max, 7, offset);
                ticks
                    .into_iter()
                    .map(|t| (panel.x.at(t) as f32, self.time_label(t, pattern)))
                    .collect()
            }
            XAxis::Number => panel
                .x
                .ticks(7)
                .into_iter()
                .map(|t| (panel.x.at(t) as f32, number(t)))
                .collect(),
            XAxis::Categories(categories) => {
                let most = if panel.horizontal { 24 } else { 12 };
                let step = categories.len().div_ceil(most).max(1);
                categories
                    .iter()
                    .enumerate()
                    .step_by(step)
                    .map(|(i, c)| (panel.x.at(i as f64) as f32, self.category_label(c)))
                    .collect()
            }
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let entity = cx.entity();
        let current = match &self.mode {
            Mode::Chart => kind_label(self.spec.kind),
            Mode::Timeline { .. } => localization::text("kusto_results.view.timeline"),
            Mode::Groups { .. } => localization::text("kusto_results.view.groups"),
        };
        let asked = self.asked.as_ref().map(|a| a.kind);
        let shown = matches!(self.mode, Mode::Chart).then_some(self.spec.kind);
        let mode = self.mode.clone();
        let picker = Button::new("kusto-chart-kind")
            .small()
            .label(localization::format(
                "kusto_results.chart.kind_button",
                &[("kind", current)],
            ))
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                let mut kinds = vec![
                    RenderKind::Time,
                    RenderKind::Anomaly,
                    RenderKind::Line,
                    RenderKind::Area,
                    RenderKind::Column,
                    RenderKind::Bar,
                    RenderKind::Scatter,
                    RenderKind::Pie,
                    RenderKind::Treemap,
                    RenderKind::Ladder,
                    RenderKind::Card,
                ];
                if let Some(asked) = asked.filter(|k| !kinds.contains(k)) {
                    kinds.push(asked);
                }
                for kind in kinds {
                    let entity = entity.clone();
                    let label = if asked == Some(kind) {
                        localization::format(
                            "kusto_results.chart.kind_asked",
                            &[("kind", kind_label(kind))],
                        )
                    } else {
                        kind_label(kind)
                    };
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(shown == Some(kind))
                            .on_click(move |_, _, app| {
                                entity.update(app, |view, cx| view.show_kind(kind, cx));
                            }),
                    );
                }
                let timeline = entity.clone();
                let groups = entity.clone();
                menu.separator()
                    .item(
                        PopupMenuItem::new(localization::text("kusto_results.view.timeline"))
                            .checked(matches!(mode, Mode::Timeline { .. }))
                            .on_click(move |_, _, app| {
                                timeline.update(app, |view, cx| view.show_timeline(cx));
                            }),
                    )
                    .item(
                        PopupMenuItem::new(localization::text("kusto_results.view.groups"))
                            .checked(matches!(mode, Mode::Groups { .. }))
                            .on_click(move |_, _, app| {
                                groups.update(app, |view, cx| view.show_groups(None, cx));
                            }),
                    )
            });
        let title = match &self.mode {
            Mode::Chart => self.spec.title.clone().unwrap_or_default(),
            _ => String::new(),
        };
        div()
            .flex()
            .flex_row()
            .flex_none()
            .items_center()
            .gap(px(s(8.0)))
            .px(px(s(10.0)))
            .py(px(s(6.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
            )
            .child(picker)
            .child(
                Button::new("kusto-chart-show-grid")
                    .small()
                    .label(localization::text("kusto_results.chart.show_grid"))
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(KustoChartEvent::ShowGrid))),
            )
    }

    pub(super) fn offers_full_values(&self) -> bool {
        self.data.cut_values && self.can_read_full && !self.data.filtered
    }

    /// What the drawing leaves out, in words, above the drawing.
    fn render_notes(&self, cx: &mut Context<Self>) -> Option<Div> {
        let mut lines: Vec<String> = Vec::new();
        if self.data.truncated {
            lines.push(localization::format(
                "kusto_results.note.first_rows",
                &[("rows", localization::count(self.data.rows.len()))],
            ));
        }
        if self.data.cut_values {
            lines.push(localization::text("kusto_results.note.cut_values"));
            if self.can_read_full && self.data.filtered {
                lines.push(localization::text("kusto_results.note.cut_values_filtered"));
            }
        }
        if let Ok(chart) = &self.chart {
            lines.extend(chart.notes.iter().map(note_text));
            if chart.spec.split == time_views::YSplit::Panels
                && let ChartBody::Points(points) = &chart.body
            {
                let more = points
                    .series
                    .len()
                    .saturating_sub(self.hidden.len() + self.panels.len());
                if more > 0 {
                    lines.push(note_text(&ChartNote::SeriesNotShown(more)));
                }
            }
        }
        if lines.is_empty() {
            return None;
        }
        let s = Theme::scaled;
        let button = self.offers_full_values().then(|| {
            Button::new("kusto-chart-full-values")
                .small()
                .label(if self.reading_full {
                    localization::text("kusto_results.chart.reading_full")
                } else {
                    localization::text("kusto_results.chart.read_full")
                })
                .loading(self.reading_full)
                .app_tooltip_text(localization::text("kusto_results.chart.read_full_tooltip"))
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.reading_full {
                        cx.emit(KustoChartEvent::ReadFullValues);
                    }
                }))
        });
        Some(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(s(8.0)))
                .px(px(s(10.0)))
                .pb(px(s(6.0)))
                .text_color(Theme::text_dim())
                .child(div().flex_1().min_w_0().child(lines.join(" ")))
                .children(button),
        )
    }

    fn render_points(&self, points: &Points, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        if self.panels.is_empty() {
            return centered(localization::text("kusto_results.chart.all_hidden"));
        }
        let panels: Vec<Div> = self
            .panels
            .iter()
            .enumerate()
            .map(|(i, panel)| self.render_panel(i, panel, points, cx))
            .collect();
        let legend = (points.series.len() > 1 && !self.spec.hide_legend)
            .then(|| self.render_legend(points, cx));
        div()
            .size_full()
            .flex()
            .flex_row()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .gap(px(s(4.0)))
                    .children(panels),
            )
            .children(legend)
            .into_any_element()
    }

    fn render_legend(&self, points: &Points, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let own_scales = self.panels.first().is_some_and(|p| p.own_scales);
        div()
            .id("kusto-chart-legend")
            .w(px(s(200.0)))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .py(px(s(6.0)))
            .children(points.series.iter().enumerate().map(|(i, series)| {
                let off = self.hidden.contains(&i);
                let mut name = series_name(&series.name);
                if own_scales {
                    let values = || series.points.iter().filter_map(|p| p.1);
                    name = localization::format(
                        "kusto_results.chart.legend_range",
                        &[
                            ("series", name),
                            ("min", number(values().fold(f64::INFINITY, f64::min))),
                            ("max", number(values().fold(f64::NEG_INFINITY, f64::max))),
                        ],
                    );
                }
                div()
                    .id(("kusto-legend", i))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .px(px(s(6.0)))
                    .py(px(s(2.0)))
                    .cursor_pointer()
                    .hover(|d| d.bg(Theme::row_hover()))
                    .when(off, |d| d.opacity(0.45))
                    .app_tooltip_text(name.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match this.hidden.iter().position(|h| *h == i) {
                            Some(at) => {
                                this.hidden.remove(at);
                            }
                            None => this.hidden.push(i),
                        }
                        this.replot(cx);
                    }))
                    .child(swatch(Theme::categorical(i)))
                    .child(div().flex_1().min_w_0().truncate().child(name))
            }))
            .into_any_element()
    }

    fn render_panel(
        &self,
        index: usize,
        panel: &Panel,
        points: &Points,
        cx: &mut Context<Self>,
    ) -> Div {
        let s = Theme::scaled;
        let percent = self.spec.stacking == time_views::Stacking::Stacked100;
        let along = self.x_ticks(points, panel);
        let values: Vec<(f32, String)> = if panel.own_scales {
            Vec::new()
        } else {
            panel
                .y
                .ticks(if self.panels.len() > 2 { 3 } else { 5 })
                .into_iter()
                .map(|t| {
                    let text = number(t);
                    let text = if percent { format!("{text}%") } else { text };
                    (panel.y.at(t) as f32, text)
                })
                .collect()
        };
        let (left, bottom) = if panel.horizontal {
            (along, values)
        } else {
            let left: Vec<_> = values.into_iter().map(|(at, t)| (1.0 - at, t)).collect();
            (left, along)
        };
        let left_width = if panel.horizontal { 150.0 } else { 74.0 };
        let grid_lines: Vec<f32> = if panel.horizontal {
            bottom.iter().map(|(at, _)| *at).collect()
        } else {
            left.iter().map(|(at, _)| *at).collect()
        };

        let paint_panel = PaintPanel {
            panels: self.panels.clone(),
            index,
            grid_lines,
            hover: self.hover.filter(|h| h.0 == index).map(|h| (h.1, h.2)),
        };
        let bounds = self.bounds[index].clone();
        let seen = bounds.clone();
        let surface = div()
            .id(("kusto-chart-surface", index))
            .absolute()
            .inset_0()
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                let Some(area) = bounds.get() else { return };
                if area.size.width <= px(0.0) || area.size.height <= px(0.0) {
                    return;
                }
                let x = (event.position.x - area.origin.x) / area.size.width;
                let y = (event.position.y - area.origin.y) / area.size.height;
                this.hover = Some((index, x, y));
                cx.notify();
            }))
            .on_hover(cx.listener(|this, inside: &bool, _, cx| {
                if !*inside && this.hover.take().is_some() {
                    cx.notify();
                }
            }))
            .child(
                canvas(
                    move |area, _, _| seen.set(Some(area)),
                    move |area, _, window, _| paint_panel.paint(area, window),
                )
                .size_full(),
            );
        let axis_text = |text: String| {
            div()
                .absolute()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .whitespace_nowrap()
                .child(text)
        };
        let plot = div()
            .absolute()
            .left(px(s(left_width)))
            .right(px(s(16.0)))
            .top(px(s(10.0)))
            .bottom(px(s(26.0)))
            .child(surface)
            .children(left.into_iter().map(|(at, text)| {
                axis_text(text)
                    .top(relative(at))
                    .mt(px(s(-8.0)))
                    // A box this far to the right has no room to measure its
                    // text by, so it needs a width of its own.
                    .right(relative(1.0))
                    .mr(px(s(6.0)))
                    .w(px(s(left_width - 10.0)))
                    .text_right()
                    .truncate()
            }))
            .children(bottom.into_iter().map(|(at, text)| {
                axis_text(text)
                    .top(relative(1.0))
                    .mt(px(s(4.0)))
                    .left(relative(at))
                    .ml(px(s(-50.0)))
                    .w(px(s(100.0)))
                    .text_center()
                    .truncate()
            }))
            .children(self.render_hover(index, panel, points));
        let caption = if self.panels.len() > 1 {
            panel
                .series
                .first()
                .map(|i| series_name(&points.series[*i].name))
        } else {
            let (x, y) = (&self.spec.x_title, &self.spec.y_title);
            match (x, y) {
                (None, None) => None,
                (Some(one), None) | (None, Some(one)) => Some(one.clone()),
                (Some(x), Some(y)) => Some(localization::format(
                    "kusto_results.chart.axis_titles",
                    &[("y", y), ("x", x)],
                )),
            }
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .children(caption.map(|text| {
                div()
                    .flex_none()
                    .px(px(s(10.0)))
                    .text_color(Theme::text_dim())
                    .child(text)
            }))
            .child(div().relative().flex_1().min_h_0().child(plot))
    }

    fn render_hover(&self, index: usize, panel: &Panel, points: &Points) -> Option<Div> {
        let (_, x, y) = self.hover.filter(|h| h.0 == index)?;
        let along = if panel.horizontal { y } else { x };
        if !(0.0..=1.0).contains(&along) {
            return None;
        }
        let at = panel.x.value(f64::from(along));
        let (nearest, mut values) = time_views::values_near(points, &panel.series, at)?;
        values.sort_by(|a, b| b.1.total_cmp(&a.1));
        let more = values.len().saturating_sub(HOVER_VALUES);
        let s = Theme::scaled;
        let mut tip = div()
            .absolute()
            .max_w(px(s(320.0)))
            .p(px(s(6.0)))
            .rounded(px(s(4.0)))
            .border_1()
            .border_color(Theme::border())
            .bg(Theme::popup_bg())
            .text_size(px(Theme::font_size_ratio(0.88)))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.x_label(points, nearest)),
            );
        // On the side with more room, and clear of the pointer.
        tip = if x < 0.5 {
            tip.left(relative(x)).ml(px(s(14.0)))
        } else {
            tip.right(relative(1.0 - x)).mr(px(s(14.0)))
        };
        tip = if y < 0.5 {
            tip.top(relative(y.max(0.0)))
        } else {
            tip.bottom(relative((1.0 - y).max(0.0)))
        };
        for (series, value) in values.into_iter().take(HOVER_VALUES) {
            tip = tip.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(swatch(Theme::categorical(series)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(series_name(&points.series[series].name)),
                    )
                    .child(div().flex_none().child(number(value))),
            );
        }
        if more > 0 {
            tip = tip.child(
                div()
                    .text_color(Theme::text_dim())
                    .child(localization::format(
                        "kusto_results.chart.more_values",
                        &[("count", localization::count(more))],
                    )),
            );
        }
        Some(tip)
    }

    fn render_slices(&self, slices: &[Slice]) -> AnyElement {
        let s = Theme::scaled;
        let total: f64 = slices.iter().map(|slice| slice.value).sum();
        let share = |value: f64| localization::decimal(value * 100.0 / total, 1);
        let drawing = if self.spec.kind == RenderKind::Treemap {
            div()
                .relative()
                .size_full()
                .children(
                    slices
                        .iter()
                        .zip(time_views::treemap(slices, 1.6))
                        .enumerate()
                        .map(|(i, (slice, area))| {
                            let label = localization::format(
                                "kusto_results.chart.slice",
                                &[
                                    ("name", series_name(&slice.label)),
                                    ("value", number(slice.value)),
                                    ("percent", share(slice.value)),
                                ],
                            );
                            div()
                                .id(("kusto-treemap", i))
                                .absolute()
                                .left(relative(area.x as f32))
                                .top(relative(area.y as f32))
                                .w(relative(area.w as f32))
                                .h(relative(area.h as f32))
                                .border_1()
                                .border_color(Theme::bg())
                                .bg(Theme::categorical(i).opacity(0.35))
                                .overflow_hidden()
                                .p(px(s(4.0)))
                                .app_tooltip_text(label.clone())
                                .child(label)
                        }),
                )
                .into_any_element()
        } else {
            let parts: Vec<(Hsla, f64)> = slices
                .iter()
                .enumerate()
                .map(|(i, slice)| (Theme::categorical(i), slice.value / total))
                .collect();
            canvas(
                |_, _, _| (),
                move |area, _, window, _| paint_pie(&parts, area, window),
            )
            .size_full()
            .into_any_element()
        };
        let list = (self.spec.kind != RenderKind::Treemap && !self.spec.hide_legend).then(|| {
            div()
                .id("kusto-pie-legend")
                .w(px(s(280.0)))
                .flex_none()
                .h_full()
                .overflow_y_scroll()
                .children(slices.iter().enumerate().map(|(i, slice)| {
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(6.0)))
                        .py(px(s(2.0)))
                        .child(swatch(Theme::categorical(i)))
                        .child(div().flex_1().min_w_0().child(localization::format(
                            "kusto_results.chart.slice",
                            &[
                                ("name", series_name(&slice.label)),
                                ("value", number(slice.value)),
                                ("percent", share(slice.value)),
                            ],
                        )))
                }))
        });
        div()
            .size_full()
            .p(px(s(12.0)))
            .flex()
            .flex_row()
            .gap(px(s(12.0)))
            .child(div().flex_1().min_w_0().h_full().child(drawing))
            .children(list)
            .into_any_element()
    }

    fn render_card(&self, fields: &[(String, String)]) -> AnyElement {
        let s = Theme::scaled;
        div()
            .id("kusto-card")
            .size_full()
            .overflow_y_scroll()
            .p(px(s(16.0)))
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(s(24.0)))
            .children(fields.iter().map(|(name, value)| {
                div()
                    .flex()
                    .flex_col()
                    .max_w_full()
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(2.0)))
                            .child(value.clone()),
                    )
                    .child(div().text_color(Theme::text_dim()).child(name.clone()))
            }))
            .into_any_element()
    }

    fn render_timeline(&self, timeline: &Timeline, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let label_width = 240.0;
        let extent = (timeline.max - timeline.min).max(1.0);
        let (min, max) = (timeline.min, timeline.min + extent);
        let ticks: Vec<(f32, String)> = if timeline.is_time {
            let (ticks, pattern) = time_views::time_ticks(min, max, 6, self.zone_offset(min));
            ticks
                .into_iter()
                .map(|t| (((t - min) / extent) as f32, self.time_label(t, pattern)))
                .collect()
        } else {
            time_views::number_ticks(min, max, 6)
                .into_iter()
                .map(|t| (((t - min) / extent) as f32, number(t)))
                .collect()
        };
        let axis = div()
            .flex_none()
            .flex()
            .flex_row()
            .h(px(s(22.0)))
            .child(div().w(px(s(label_width))).flex_none())
            .child(
                div()
                    .relative()
                    .flex_1()
                    .mr(px(s(40.0)))
                    .children(ticks.into_iter().map(|(at, text)| {
                        div()
                            .absolute()
                            .left(relative(at))
                            .ml(px(s(-50.0)))
                            .w(px(s(100.0)))
                            .text_center()
                            .truncate()
                            .text_size(px(Theme::font_size_ratio(0.8)))
                            .text_color(Theme::text_dim())
                            .child(text)
                    })),
            );
        let mut rows = Vec::new();
        // Depth of the folded lane whose children are being skipped.
        let mut folded_at: Option<usize> = None;
        for (i, lane) in timeline.lanes.iter().enumerate() {
            match folded_at {
                Some(depth) if lane.depth > depth => continue,
                _ => folded_at = None,
            }
            let folded = self.folded.contains(&i);
            if folded {
                folded_at = Some(lane.depth);
            }
            let color = Theme::categorical(lane.depth);
            let spans: Vec<(f32, f32)> = lane
                .spans
                .iter()
                .map(|span| {
                    (
                        ((span.start - min) / extent) as f32,
                        ((span.end - min) / extent) as f32,
                    )
                })
                .collect();
            let range = match (lane.spans.first(), timeline.is_time) {
                (Some(first), true) => {
                    let end = lane.spans.iter().map(|s| s.end).fold(first.end, f64::max);
                    let start = lane
                        .spans
                        .iter()
                        .map(|s| s.start)
                        .fold(first.start, f64::min);
                    localization::format(
                        "kusto_results.timeline.lane_range",
                        &[
                            ("name", series_name(&lane.label)),
                            ("start", self.time_label(start, "%Y-%m-%d %H:%M:%S%.f")),
                            ("end", self.time_label(end, "%Y-%m-%d %H:%M:%S%.f")),
                            ("rows", localization::count(lane.spans.len())),
                        ],
                    )
                }
                _ => series_name(&lane.label),
            };
            let fold = if lane.has_children {
                if folded { "▸" } else { "▾" }
            } else {
                ""
            };
            rows.push(
                div()
                    .id(("kusto-lane", i))
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .h(px(Theme::row_height()))
                    .cursor_pointer()
                    .when(self.selected_lane == Some(i), |d| {
                        d.bg(Theme::selection_fill())
                    })
                    .hover(|d| d.bg(Theme::row_hover()))
                    .app_tooltip_text(range)
                    .on_click(cx.listener(move |this, _, _, cx| this.select_lane(i, cx)))
                    .child(
                        div()
                            .w(px(s(label_width)))
                            .flex_none()
                            .flex()
                            .flex_row()
                            .pl(px(s(6.0 + 14.0 * lane.depth.min(10) as f32)))
                            .child(
                                div()
                                    .id(("kusto-lane-fold", i))
                                    .w(px(s(16.0)))
                                    .flex_none()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        match this.folded.iter().position(|f| *f == i) {
                                            Some(at) => {
                                                this.folded.remove(at);
                                            }
                                            None => this.folded.push(i),
                                        }
                                        cx.stop_propagation();
                                        cx.notify();
                                    }))
                                    .child(fold),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(series_name(&lane.label)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .px(px(s(6.0)))
                                    .text_color(Theme::text_dim())
                                    .child(localization::count(lane.spans.len())),
                            ),
                    )
                    .child(
                        div().flex_1().h_full().mr(px(s(40.0))).child(
                            canvas(
                                |_, _, _| (),
                                move |area, _, window, _| paint_spans(&spans, color, area, window),
                            )
                            .size_full(),
                        ),
                    ),
            );
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(axis)
            .child(
                div()
                    .id("kusto-lanes")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows),
            )
            .children(self.grid.clone().map(|grid| {
                div()
                    .h(relative(0.4))
                    .flex_none()
                    .border_t_1()
                    .border_color(Theme::border())
                    .child(grid)
            }))
            .into_any_element()
    }

    /// The buttons that pick slice levels or the group column.
    fn render_keys(&self, cx: &mut Context<Self>) -> Option<Div> {
        let s = Theme::scaled;
        let (caption, chosen, tree) = match &self.mode {
            Mode::Chart => return None,
            Mode::Timeline { slices, tree } => (
                localization::text("kusto_results.timeline.slice_by"),
                slices.clone(),
                self.has_tree.then_some(*tree),
            ),
            Mode::Groups { by } => (
                localization::text("kusto_results.groups.group_by"),
                vec![*by],
                None,
            ),
        };
        let mut row = div()
            .flex()
            .flex_row()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(10.0)))
            .pb(px(s(6.0)))
            .child(div().text_color(Theme::text_dim()).child(caption));
        if let Some(on) = tree {
            row = row.child(
                Button::new("kusto-span-tree")
                    .small()
                    .chosen(on)
                    .label(localization::text("kusto_results.timeline.span_tree"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Mode::Timeline { tree, .. } = &mut this.mode {
                            *tree = !on;
                        }
                        this.rebuild(cx);
                    })),
            );
        }
        let mut keys = self.key_columns();
        keys.truncate(KEY_COLUMNS);
        // A cell of any column can be grouped by, so the one in use may not
        // be among the usual ones.
        keys.extend(
            chosen
                .iter()
                .filter(|c| !keys.contains(c) && **c < self.data.columns.len())
                .copied()
                .collect::<Vec<_>>(),
        );
        for column in keys {
            let level = chosen.iter().position(|c| *c == column);
            let name = self.data.columns[column].name.clone();
            let label = match level {
                Some(level) if chosen.len() > 1 => format!("{}. {name}", level + 1),
                _ => name,
            };
            row = row.child(
                Button::new(("kusto-key", column))
                    .small()
                    .chosen(level.is_some() && tree != Some(true))
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        match &mut this.mode {
                            Mode::Timeline { slices, tree } => {
                                *tree = false;
                                match slices.iter().position(|c| *c == column) {
                                    Some(at) => {
                                        slices.remove(at);
                                    }
                                    None => slices.push(column),
                                }
                            }
                            Mode::Groups { by } => *by = column,
                            Mode::Chart => {}
                        }
                        this.rebuild(cx);
                    })),
            );
        }
        Some(row)
    }
}

impl Render for KustoChartView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match (&self.mode, &self.chart) {
            (Mode::Groups { .. }, _) => match &self.grid {
                Some(grid) => div().size_full().child(grid.clone()).into_any_element(),
                None => centered(localization::text("kusto_results.problem.no_rows")),
            },
            (_, Ok(chart)) => match &chart.body {
                ChartBody::Points(points) => self.render_points(points, cx),
                ChartBody::Timeline(timeline) => self.render_timeline(timeline, cx),
                ChartBody::Slices(slices) => self.render_slices(slices),
                ChartBody::Card(fields) => self.render_card(fields),
            },
            (_, Err(problem)) => centered(problem_text(problem)),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::panel_bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(self.render_header(cx))
            .children(self.render_notes(cx))
            .children(self.render_keys(cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

struct PaintPanel {
    panels: Rc<Vec<Panel>>,
    index: usize,
    grid_lines: Vec<f32>,
    hover: Option<(f32, f32)>,
}

impl PaintPanel {
    fn paint(&self, area: Bounds<Pixels>, window: &mut Window) {
        let panel = &self.panels[self.index];
        let at = |x: f32, y: f32| {
            point(
                area.origin.x + area.size.width * x,
                area.origin.y + area.size.height * y,
            )
        };
        let line = |x: f32, y: f32, across: bool, color: Hsla, window: &mut Window| {
            let extent = if across {
                size(area.size.width, px(1.0))
            } else {
                size(px(1.0), area.size.height)
            };
            window.paint_quad(fill(Bounds::new(at(x, y), extent), color));
        };
        for place in &self.grid_lines {
            if panel.horizontal {
                line(*place, 0.0, false, Theme::border(), window);
            } else {
                line(0.0, *place, true, Theme::border(), window);
            }
        }
        if let Some((x, y)) = self.hover {
            if panel.horizontal {
                line(0.0, y, true, Theme::text_dim(), window);
            } else {
                line(x, 0.0, false, Theme::text_dim(), window);
            }
        }
        for mark in &panel.marks {
            match mark {
                Mark::Line { series, points } => {
                    let mut path = gpui::PathBuilder::stroke(px(1.75));
                    for (i, (x, y)) in points.iter().enumerate() {
                        if i == 0 {
                            path.move_to(at(*x, *y));
                        } else {
                            path.line_to(at(*x, *y));
                        }
                    }
                    if let Ok(path) = path.build() {
                        window.paint_path(path, Theme::categorical(*series));
                    }
                }
                Mark::Area { series, points } => {
                    let color = Theme::categorical(*series);
                    let mut path = gpui::PathBuilder::fill();
                    let mut edge = gpui::PathBuilder::stroke(px(1.5));
                    for (i, (x, top, _)) in points.iter().enumerate() {
                        if i == 0 {
                            path.move_to(at(*x, *top));
                            edge.move_to(at(*x, *top));
                        } else {
                            path.line_to(at(*x, *top));
                            edge.line_to(at(*x, *top));
                        }
                    }
                    for (x, _, bottom) in points.iter().rev() {
                        path.line_to(at(*x, *bottom));
                    }
                    path.close();
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color.opacity(0.35));
                    }
                    if let Ok(edge) = edge.build() {
                        window.paint_path(edge, color);
                    }
                }
                Mark::Bar { series, area: bar } => {
                    let extent = size(
                        (area.size.width * bar.w as f32).max(px(1.0)),
                        (area.size.height * bar.h as f32).max(px(1.0)),
                    );
                    window.paint_quad(fill(
                        Bounds::new(at(bar.x as f32, bar.y as f32), extent),
                        Theme::categorical(*series),
                    ));
                }
                Mark::Dot { series, x, y } => {
                    paint_dot(at(*x, *y), 3.0, Theme::categorical(*series), window);
                }
                Mark::Anomaly { x, y, up } => {
                    let color = if *up {
                        Theme::error()
                    } else {
                        Theme::warning()
                    };
                    paint_dot(at(*x, *y), 5.0, color, window);
                }
            }
        }
    }
}

fn paint_dot(center: gpui::Point<Pixels>, radius: f32, color: Hsla, window: &mut Window) {
    let r = px(radius);
    window.paint_quad(gpui::quad(
        Bounds::new(point(center.x - r, center.y - r), size(r * 2.0, r * 2.0)),
        r,
        color,
        px(0.0),
        gpui::transparent_black(),
        gpui::BorderStyle::Solid,
    ));
}

fn paint_spans(spans: &[(f32, f32)], color: Hsla, area: Bounds<Pixels>, window: &mut Window) {
    let height = area.size.height * 0.6;
    let top = area.origin.y + area.size.height * 0.2;
    // Spans that would cover the pixels just painted are skipped, so a lane
    // with a hundred thousand events stays cheap.
    let mut last: Option<(i32, i32)> = None;
    let width = f32::from(area.size.width);
    for (start, end) in spans {
        let from = start * width;
        let to = (end * width).max(from + 3.0);
        let pixels = (from as i32, to as i32);
        if last.is_some_and(|l| l.0 <= pixels.0 && pixels.1 <= l.1) {
            continue;
        }
        last = Some(pixels);
        window.paint_quad(fill(
            Bounds::new(
                point(area.origin.x + px(from), top),
                size(px(to - from), height),
            ),
            color,
        ));
    }
}

fn paint_pie(parts: &[(Hsla, f64)], area: Bounds<Pixels>, window: &mut Window) {
    let radius = f32::from(area.size.width).min(f32::from(area.size.height)) / 2.0 - 4.0;
    if radius <= 0.0 {
        return;
    }
    let center = area.center();
    let mut turned = 0.0f64;
    for (color, share) in parts {
        let steps = (share * 120.0).ceil().max(1.0) as usize;
        let mut path = gpui::PathBuilder::fill();
        path.move_to(center);
        for step in 0..=steps {
            let turn = turned + share * step as f64 / steps as f64;
            let angle = (turn - 0.25) * std::f64::consts::TAU;
            path.line_to(point(
                center.x + px(angle.cos() as f32 * radius),
                center.y + px(angle.sin() as f32 * radius),
            ));
        }
        path.close();
        if let Ok(path) = path.build() {
            window.paint_path(path, *color);
        }
        turned += share;
    }
}

fn swatch(color: Hsla) -> Div {
    div()
        .flex_none()
        .size(px(Theme::scaled(10.0)))
        .rounded(px(Theme::scaled(2.0)))
        .bg(color)
}

fn centered(text: String) -> AnyElement {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p(px(Theme::scaled(24.0)))
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

/// A number in the active language, short enough for an axis.
fn number(value: f64) -> String {
    let size = value.abs();
    if value.fract() == 0.0 && size < 9e15 {
        localization::count(value as i64)
    } else if (100.0..9e15).contains(&size) {
        localization::decimal(value, 1)
    } else if (1.0..9e15).contains(&size) {
        localization::decimal(value, 2)
    } else if (1e-4..1.0).contains(&size) {
        localization::decimal(value, 4)
    } else {
        format!("{value:.3e}")
    }
}

fn series_name(name: &str) -> String {
    if name.is_empty() {
        localization::text("kusto_results.chart.empty_name")
    } else {
        name.to_string()
    }
}

pub(crate) fn kind_label(kind: RenderKind) -> String {
    localization::text(match kind {
        RenderKind::Time => "kusto_results.kind.time",
        RenderKind::Anomaly => "kusto_results.kind.anomaly",
        RenderKind::Line => "kusto_results.kind.line",
        RenderKind::Area => "kusto_results.kind.area",
        RenderKind::Bar => "kusto_results.kind.bar",
        RenderKind::Column => "kusto_results.kind.column",
        RenderKind::Scatter => "kusto_results.kind.scatter",
        RenderKind::Pie => "kusto_results.kind.pie",
        RenderKind::Treemap => "kusto_results.kind.treemap",
        RenderKind::Ladder => "kusto_results.kind.ladder",
        RenderKind::TimePivot => "kusto_results.kind.time_pivot",
        RenderKind::Card => "kusto_results.kind.card",
        RenderKind::Pivot => "kusto_results.kind.pivot",
        RenderKind::Map => "kusto_results.kind.map",
    })
}

fn problem_text(problem: &ChartProblem) -> String {
    localization::text(match problem {
        ChartProblem::NoRows => "kusto_results.problem.no_rows",
        ChartProblem::NoTimeColumn => "kusto_results.problem.no_time_column",
        ChartProblem::NoNumericColumn => "kusto_results.problem.no_numeric_column",
        ChartProblem::NoStartAndEnd => "kusto_results.problem.no_start_and_end",
        ChartProblem::NothingToPlot => "kusto_results.problem.nothing_to_plot",
        ChartProblem::OtherView(RenderKind::Map) => "kusto_results.problem.use_map",
        ChartProblem::OtherView(_) => "kusto_results.problem.use_pivot",
        ChartProblem::MissingColumn(name) => {
            return localization::format(
                "kusto_results.problem.missing_column",
                &[("column", name)],
            );
        }
    })
}

fn note_text(note: &ChartNote) -> String {
    let (key, count) = match note {
        ChartNote::SeriesNotShown(n) => ("kusto_results.note.series_not_shown", *n),
        ChartNote::CategoriesNotShown(n) => ("kusto_results.note.categories_not_shown", *n),
        ChartNote::SlicesNotShown(n) => ("kusto_results.note.slices_not_shown", *n),
        ChartNote::LanesNotShown(n) => ("kusto_results.note.lanes_not_shown", *n),
        ChartNote::RowsSkipped(n) => ("kusto_results.note.rows_skipped", *n),
        ChartNote::DotsNotShown(n) => ("kusto_results.note.dots_not_shown", *n),
        ChartNote::PointsNotShown => (
            "kusto_results.note.points_not_shown",
            time_views::MAX_POINTS,
        ),
        ChartNote::RowsAddedUp => {
            return localization::text("kusto_results.note.rows_added_up");
        }
    };
    localization::format(key, &[("count", localization::count(count))])
}

/// `query` as base64 of its gzip form, which a cluster's link also accepts.
pub(crate) fn pack_query(query: &str) -> Option<String> {
    use std::io::Write as _;
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    gzip.write_all(query.as_bytes()).ok()?;
    let packed = gzip.finish().ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(packed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_packed_query_unpacks_to_itself() {
        use std::io::Read as _;
        let query = "StormEvents | where State == 'TEXAS'\n".repeat(200);
        let packed = pack_query(&query).unwrap();
        assert!(packed.len() < query.len());
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(packed)
            .unwrap();
        let mut text = String::new();
        flate2::read::GzDecoder::new(bytes.as_slice())
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, query);
    }
}

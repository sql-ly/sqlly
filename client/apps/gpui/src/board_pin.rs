//! "Pin to board…": which board, what the tile is called and asks, and
//! whether it is a chart, a figure or a table. The same dialog changes a tile
//! that is already pinned.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, EventEmitter, Render, Subscription, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectState};
use gpui_component::{IndexPath, Sizable as _};
use sqlly_core::ConnectionProfile;
use sqlly_services::analytics::kpi::Aggregate;
use sqlly_services::boards::run::{suggest_charts, suggest_view};
use sqlly_services::boards::{Board, BoardStore, Tile, TileView, params};
use sqlly_services::report::ChartSpec;
use sqlly_services::tool_read::ToolTable;
use uuid::Uuid;

use crate::chosen_button::ChosenButton as _;
use crate::dialog::{Dialog, DialogFrame};
use crate::localization::{count, format, input_placeholder, message, select_labels, text};
use crate::notebook::visual::chart::kind_label;
use crate::theme::Theme;

/// Suggested charts to choose from.
const CHARTS: usize = 4;
const ROWS: [usize; 4] = [10, 20, 50, 100];

/// How a figure is worked out from its column.
const AGGREGATES: [(Aggregate, &str); 9] = [
    (Aggregate::First, "notebook.visual.kpi.aggregates.first_row"),
    (Aggregate::Last, "notebook.visual.kpi.aggregates.last"),
    (Aggregate::Sum, "notebook.visual.kpi.aggregates.sum"),
    (Aggregate::Avg, "notebook.visual.kpi.aggregates.avg"),
    (Aggregate::Min, "notebook.visual.kpi.aggregates.min"),
    (Aggregate::Max, "notebook.visual.kpi.aggregates.max"),
    (Aggregate::Median, "notebook.visual.kpi.aggregates.median"),
    (
        Aggregate::CountNonNull,
        "notebook.visual.kpi.aggregates.count",
    ),
    (
        Aggregate::CountDistinct,
        "notebook.visual.kpi.aggregates.count_distinct",
    ),
];

pub enum PinEvent {
    /// The tile is on this board now.
    Pinned {
        name: String,
    },
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    Chart,
    Figure,
    Table,
}

struct Controls {
    title: Entity<InputState>,
    sql: Entity<TextareaState>,
    board: Entity<SelectState<Vec<String>>>,
    new_board: Entity<InputState>,
    column: Entity<SelectState<Vec<String>>>,
    aggregate: Entity<SelectState<Vec<String>>>,
    _subscriptions: Vec<Subscription>,
}

/// Title, statement and new board's name; board, column, aggregate, chart
/// and rows; what the tile shows.
type PinFields = ([String; 3], [usize; 5], Shape);

pub struct PinDialog {
    store: BoardStore,
    profile: ConnectionProfile,
    /// The tile this changes; `None` pins a new one.
    editing: Option<(Uuid, Tile)>,
    sql: String,
    /// Boards of this connection.
    boards: Vec<Board>,
    charts: Vec<TileView>,
    columns: Vec<String>,
    first: TileView,
    /// What the figure's fields start with: a result of one number is that
    /// number, also when it was pinned from the Chart tab.
    figure: TileView,
    shape: Shape,
    chart: usize,
    rows: usize,
    controls: Option<Controls>,
    opened: Option<PinFields>,
    error: Option<String>,
    frame: DialogFrame,
}

impl EventEmitter<PinEvent> for PinDialog {}

fn same_chart(a: &TileView, b: &TileView) -> bool {
    match (a, b) {
        (TileView::Chart { chart: a, .. }, TileView::Chart { chart: b, .. }) => {
            a.kind == b.kind && a.x == b.x && a.y == b.y
        }
        _ => false,
    }
}

impl PinDialog {
    /// Pin what `sql` returns; `table` is the result on screen, and `chart`
    /// the chart the person has open for it.
    pub fn pin(
        store: BoardStore,
        profile: ConnectionProfile,
        sql: String,
        table: &ToolTable,
        chart: Option<TileView>,
    ) -> Self {
        let first = chart.unwrap_or_else(|| suggest_view(table));
        Self::new(store, profile, None, sql, table, first)
    }

    /// Change `tile` of `board`; `table` is what it holds now, or empty.
    pub fn edit(
        store: BoardStore,
        profile: ConnectionProfile,
        board: Uuid,
        tile: Tile,
        table: &ToolTable,
    ) -> Self {
        let (sql, view) = (tile.sql.clone(), tile.view.clone());
        Self::new(store, profile, Some((board, tile)), sql, table, view)
    }

    fn new(
        store: BoardStore,
        profile: ConnectionProfile,
        editing: Option<(Uuid, Tile)>,
        sql: String,
        table: &ToolTable,
        first: TileView,
    ) -> Self {
        let (boards, error) = match store.list() {
            Ok(boards) => (boards, None),
            Err(why) => (Vec::new(), Some(message(why.message()))),
        };
        let mut charts: Vec<TileView> = Vec::new();
        if matches!(first, TileView::Chart { .. }) {
            charts.push(first.clone());
        }
        for chart in suggest_charts(table, CHARTS) {
            let view = TileView::Chart {
                chart,
                grid_directive: None,
            };
            if charts.len() < CHARTS && !charts.iter().any(|c| same_chart(c, &view)) {
                charts.push(view);
            }
        }
        let mut columns: Vec<String> = table.columns.iter().map(|c| c.name.clone()).collect();
        let mut rows = sqlly_services::boards::DEFAULT_TABLE_ROWS;
        let figure = match &first {
            TileView::Figure { .. } => first.clone(),
            _ => suggest_view(table),
        };
        let shape = match &first {
            TileView::Chart { .. } => Shape::Chart,
            TileView::Figure { column, .. } => {
                // A tile that was never read has no columns to offer but its own.
                if let Some(column) = column
                    && !columns.contains(column)
                {
                    columns.push(column.clone());
                }
                Shape::Figure
            }
            TileView::Table { rows: own } => {
                rows = *own;
                Shape::Table
            }
        };
        Self {
            boards: boards
                .into_iter()
                .filter(|b| b.connection_id == Some(profile.id.0))
                .collect(),
            store,
            profile,
            editing,
            sql,
            charts,
            columns,
            first,
            figure,
            shape,
            chart: 0,
            rows,
            controls: None,
            opened: None,
            error,
            frame: DialogFrame::new_auto(Theme::scaled(560.0)),
        }
    }

    /// The inputs need the window, which only drawing has.
    fn ensure_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.controls.is_none() {
            self.controls = Some(self.make_controls(window, cx));
            self.opened = self.fields(cx);
        }
    }

    fn fields(&self, cx: &gpui::App) -> Option<PinFields> {
        let controls = self.controls.as_ref()?;
        Some((
            [
                controls.title.read(cx).value().to_string(),
                controls.sql.read(cx).value().to_string(),
                controls.new_board.read(cx).value().to_string(),
            ],
            [
                selected(&controls.board, cx),
                selected(&controls.column, cx),
                selected(&controls.aggregate, cx),
                self.chart,
                self.rows,
            ],
            self.shape,
        ))
    }

    fn make_controls(&self, window: &mut Window, cx: &mut Context<Self>) -> Controls {
        let title = cx.new(|cx| {
            InputState::new(window, cx).placeholder(input_placeholder(
                window,
                cx,
                "workbench.boards.tile_title_placeholder",
            ))
        });
        let named = match (&self.editing, &self.first) {
            (Some((_, tile)), _) => tile.title.clone(),
            (
                None,
                TileView::Figure {
                    column: Some(column),
                    ..
                },
            ) => column.clone(),
            _ => String::new(),
        };
        title.update(cx, |input, cx| {
            input.set_value(named, window, cx);
            input.focus(window, cx);
        });
        let sql = cx.new(|cx| TextareaState::new(window, cx).soft_wrap(true));
        let statement = self.sql.clone();
        sql.update(cx, |input, cx| input.set_value(statement, window, cx));
        let names: Vec<String> = self.boards.iter().map(|b| b.name.clone()).collect();
        let board = cx.new(|cx| {
            let labels = select_labels(window, cx, move || {
                names
                    .iter()
                    .cloned()
                    .chain(std::iter::once(text("workbench.boards.new_board_choice")))
                    .collect()
            });
            SelectState::new(labels, Some(IndexPath::new(0)), window, cx)
        });
        let new_board = cx.new(|cx| {
            InputState::new(window, cx).placeholder(input_placeholder(
                window,
                cx,
                "workbench.boards.board_name_placeholder",
            ))
        });
        let (chosen, how) = match &self.figure {
            TileView::Figure {
                column, aggregate, ..
            } => (column.clone(), *aggregate),
            _ => (None, Aggregate::First),
        };
        let at = chosen
            .and_then(|name| self.columns.iter().position(|c| *c == name))
            .map_or(0, |at| at + 1);
        let columns = self.columns.clone();
        let column = cx.new(|cx| {
            let labels = select_labels(window, cx, move || {
                std::iter::once(text("workbench.boards.count_of_rows"))
                    .chain(columns.iter().cloned())
                    .collect()
            });
            SelectState::new(labels, Some(IndexPath::new(at)), window, cx)
        });
        let how = AGGREGATES
            .iter()
            .position(|(a, _)| *a == how)
            .unwrap_or_default();
        let aggregate = cx.new(|cx| {
            let labels = select_labels(window, cx, || {
                AGGREGATES.iter().map(|(_, key)| text(key)).collect()
            });
            SelectState::new(labels, Some(IndexPath::new(how)), window, cx)
        });
        let _subscriptions = vec![
            cx.subscribe(&title, |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => this.save(cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
            cx.subscribe(&new_board, |this, _, event: &InputEvent, cx| match event {
                InputEvent::PressEnter { .. } => this.save(cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
            // What else the dialog shows follows from these.
            cx.observe(&sql, |_, _, cx| cx.notify()),
            cx.observe(&board, |_, _, cx| cx.notify()),
            cx.observe(&column, |_, _, cx| cx.notify()),
            cx.observe(&aggregate, |_, _, cx| cx.notify()),
        ];
        Controls {
            title,
            sql,
            board,
            new_board,
            column,
            aggregate,
            _subscriptions,
        }
    }

    fn view(&self, controls: &Controls, cx: &Context<Self>) -> Option<TileView> {
        Some(match self.shape {
            Shape::Chart => self.charts.get(self.chart)?.clone(),
            Shape::Table => TileView::Table { rows: self.rows },
            Shape::Figure => {
                let column = selected(&controls.column, cx)
                    .checked_sub(1)
                    .and_then(|at| self.columns.get(at).cloned());
                let aggregate = match column {
                    // Rows are counted.
                    None => Aggregate::Count,
                    Some(_) => AGGREGATES[selected(&controls.aggregate, cx)].0,
                };
                TileView::Figure {
                    column,
                    aggregate,
                    // A format set elsewhere stays.
                    format: match &self.first {
                        TileView::Figure { format, .. } => format.clone(),
                        _ => Default::default(),
                    },
                }
            }
        })
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let Some(controls) = &self.controls else {
            return;
        };
        let Some(view) = self.view(controls, cx) else {
            self.error = Some(text("workbench.boards.no_chart_fits"));
            cx.notify();
            return;
        };
        let title = controls.title.read(cx).value().to_string();
        let sql = controls.sql.read(cx).value().trim().to_string();
        let name = controls.new_board.read(cx).value().to_string();
        let board = self.boards.get(selected(&controls.board, cx)).map(|b| b.id);
        let engine = self.profile.database_type;
        let saved = match &self.editing {
            Some((board, tile)) => self
                .store
                .change(*board, |b| b.edit_tile(tile.id, &title, &sql, view, engine))
                .map(|(board, ())| board),
            None => Tile::new(&title, &sql, engine, view).and_then(|mut tile| {
                tile.database = self.profile.database.clone().filter(|d| !d.is_empty());
                match board {
                    Some(id) => self
                        .store
                        .change(id, |b| b.pin(tile, engine))
                        .map(|(board, ())| board),
                    None => {
                        let id = Some(self.profile.id.0);
                        let mut board = Board::new(name, id, &self.profile.name);
                        board.pin(tile, engine)?;
                        self.store.add(board)
                    }
                }
            }),
        };
        match saved {
            Ok(board) => {
                cx.emit(PinEvent::Pinned { name: board.name });
                cx.emit(PinEvent::Closed);
            }
            Err(why) => {
                self.error = Some(message(why.message()));
                cx.notify();
            }
        }
    }

    fn shape_button(
        &self,
        id: &'static str,
        shape: Shape,
        label: String,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .small()
            .label(label)
            .chosen(self.shape == shape)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.shape = shape;
                this.error = None;
                cx.notify();
            }))
    }

    /// What the chosen shape still needs to know.
    fn shape_settings(&self, controls: &Controls, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        match self.shape {
            Shape::Chart if self.charts.is_empty() => dim(text("workbench.boards.no_chart_fits")),
            Shape::Chart => div()
                .flex()
                .flex_col()
                .items_start()
                .gap(px(s(4.0)))
                .children(self.charts.iter().enumerate().map(|(at, view)| {
                    Button::new(("pin-chart", at))
                        .small()
                        .label(chart_label(view))
                        .chosen(self.chart == at)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.chart = at;
                            cx.notify();
                        }))
                }))
                .into_any_element(),
            Shape::Figure => div()
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .child(div().flex_1().child(Select::new(&controls.column).w_full()))
                .when(selected(&controls.column, cx) > 0, |d| {
                    d.child(
                        div()
                            .w(px(s(200.0)))
                            .child(Select::new(&controls.aggregate).w_full()),
                    )
                })
                .into_any_element(),
            Shape::Table => div()
                .flex()
                .flex_row()
                .gap(px(s(4.0)))
                .children(ROWS.map(|rows| {
                    Button::new(("pin-rows", rows))
                        .small()
                        .label(format(
                            "workbench.boards.rows_choice",
                            &[("rows", count(rows))],
                        ))
                        .chosen(self.rows == rows)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.rows = rows;
                            cx.notify();
                        }))
                }))
                .into_any_element(),
        }
    }
}

fn selected(select: &Entity<SelectState<Vec<String>>>, cx: &gpui::App) -> usize {
    select
        .read(cx)
        .selected_index(cx)
        .map_or(0, |index| index.row)
}

fn chart_label(view: &TileView) -> String {
    let TileView::Chart { chart, .. } = view else {
        return String::new();
    };
    let ChartSpec { kind, x, y, .. } = chart;
    let values = y.iter().map(|y| y.label()).collect::<Vec<_>>().join(", ");
    match x {
        Some(x) if !values.is_empty() => format(
            "workbench.boards.chart_choice",
            &[
                ("kind", kind_label(*kind)),
                ("values", values),
                ("category", x.label().to_string()),
            ],
        ),
        _ => kind_label(*kind),
    }
}

fn dim(words: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .child(words)
        .into_any_element()
}

fn labelled(label: String, field: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(3.0)))
        .child(dim(label))
        .child(field)
}

impl Render for PinDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        self.ensure_controls(window, cx);
        let controls = self.controls.as_ref().expect("made above");
        let sql = controls.sql.read(cx).value().to_string();
        let asks: Vec<String> = params::undeclared(self.profile.database_type, &sql, &[])
            .into_iter()
            .map(|def| def.name)
            .collect();
        let new_board =
            self.editing.is_none() && selected(&controls.board, cx) >= self.boards.len();
        let settings = self.shape_settings(controls, cx);
        let mut body = div().flex().flex_col().gap(px(s(10.0))).child(labelled(
            text("workbench.boards.tile_title_label"),
            Input::new(&controls.title),
        ));
        if self.editing.is_none() {
            body = body.child(labelled(
                format(
                    "workbench.boards.board_label",
                    &[("connection", self.profile.name.clone())],
                ),
                Select::new(&controls.board).w_full(),
            ));
            if new_board {
                body = body.child(Input::new(&controls.new_board));
            }
        }
        body = body
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(4.0)))
                    .child(self.shape_button(
                        "pin-as-chart",
                        Shape::Chart,
                        text("workbench.boards.shape_chart"),
                        cx,
                    ))
                    .child(self.shape_button(
                        "pin-as-figure",
                        Shape::Figure,
                        text("workbench.boards.shape_figure"),
                        cx,
                    ))
                    .child(self.shape_button(
                        "pin-as-table",
                        Shape::Table,
                        text("workbench.boards.shape_table"),
                        cx,
                    )),
            )
            .child(settings)
            .child(labelled(
                text("workbench.boards.sql_label"),
                div()
                    .h(px(s(130.0)))
                    .font_family(Theme::editor_font_family())
                    .child(Textarea::new(&controls.sql).h_full()),
            ))
            .child(dim(if asks.is_empty() {
                text("workbench.boards.filter_hint")
            } else {
                format(
                    "workbench.boards.filters_found",
                    &[("names", asks.join(", "))],
                )
            }));
        if let Some(error) = &self.error {
            body = body.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .text_color(Theme::error())
                    .child(error.clone()),
            );
        }
        let (title, save) = if self.editing.is_some() {
            (
                text("workbench.boards.edit_tile_title"),
                text("workbench.boards.save"),
            )
        } else {
            (
                text("workbench.boards.pin_title"),
                text("workbench.boards.pin_button"),
            )
        };
        let dirty = self.fields(cx) != self.opened;
        self.frame.set_dirty(dirty);
        Dialog::new("pin-to-board", |this: &mut Self| &mut this.frame)
            .title(title)
            .easy_close(true)
            .on_close(|_, _, cx| cx.emit(PinEvent::Closed))
            .child(body)
            .button(
                Button::new("pin-save")
                    .primary()
                    .label(save)
                    .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
            )
            .build(self, window, cx)
    }
}

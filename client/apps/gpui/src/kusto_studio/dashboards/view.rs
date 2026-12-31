//! Drawing an open dashboard: pages, the grid of tiles, and what each tile
//! says about its own figures.

use std::sync::Arc;

use chrono::{DateTime, Local, Utc};
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render, Window,
    canvas, div, img, px, relative,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, Selectable as _, Sizable as _};
use sqlly_kusto::dashboard::{
    BindError, Place, Reading, Standing, Tile, UnknownReason, Visual, paint,
};

use super::board::{Board, Drag, Failure, FilterMenu, Hold, Target, decimals, tile_name};
use super::tile::{figure, grid, rule_color, stat_column};
use crate::kusto_studio::kit;
use crate::localization;
use crate::theme::Theme;

fn row_height() -> f32 {
    Theme::scaled(44.0)
}

const GAP: f32 = 8.0;

fn clock(at: DateTime<Utc>) -> String {
    let at = at.with_timezone(&Local);
    if at.date_naive() == Local::now().date_naive() {
        at.format("%H:%M:%S").to_string()
    } else {
        at.format("%Y-%m-%d %H:%M").to_string()
    }
}

pub(super) fn dim(text: String) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .child(text)
}

pub(super) fn warn(text: String) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::warning())
        .child(text)
}

/// Why nothing was sent, and what a click would contact. `paid` and `outside`
/// are the two texts.
pub(super) fn hold_text(hold: &Hold, paid: &str, outside: &str) -> String {
    let mut lines = Vec::new();
    if !hold.contacts.is_empty() {
        lines.push(localization::format(
            outside,
            &[("names", hold.contacts.join(", "))],
        ));
    }
    if hold.paid {
        lines.push(localization::text(paid));
    }
    lines.join("\n")
}

fn waiting_text(hold: &Hold) -> String {
    hold_text(
        hold,
        "kusto_studio.dashboards.tile.paid_model_waiting",
        "kusto_studio.dashboards.tile.outside_waiting",
    )
}

pub(super) fn failure_text(failure: &Failure) -> String {
    let name = |key: &str, name: &str| localization::format(key, &[("name", name)]);
    match failure {
        Failure::Fetch(_) => localization::text("kusto_studio.dashboards.failure.query"),
        Failure::OtherCluster(cluster) => {
            name("kusto_studio.dashboards.failure.other_cluster", cluster)
        }
        Failure::NotRead => localization::text("kusto_studio.dashboards.failure.not_read"),
        Failure::Empty => localization::text("kusto_studio.dashboards.failure.empty"),
        Failure::Bind(error) => match error {
            BindError::NoValue { label } => name("kusto_studio.dashboards.failure.no_value", label),
            BindError::NotLoaded { label } => {
                name("kusto_studio.dashboards.failure.not_loaded", label)
            }
            BindError::CutList { label } => name("kusto_studio.dashboards.failure.cut_list", label),
            BindError::BadValue {
                label,
                value,
                value_type,
            } => localization::format(
                "kusto_studio.dashboards.failure.bad_value",
                &[
                    ("name", label.as_str()),
                    ("value", value.as_str()),
                    ("type", value_type.keyword()),
                ],
            ),
            BindError::Command { name: variable } => {
                name("kusto_studio.dashboards.failure.command", variable)
            }
            BindError::Cycle { name: variable } => {
                name("kusto_studio.dashboards.failure.cycle", variable)
            }
            BindError::NoSource => localization::text("kusto_studio.dashboards.failure.no_source"),
        },
    }
}

impl Board {
    fn page_tabs(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.doc.pages.len() < 2 {
            return None;
        }
        let tabs = self.doc.pages.iter().enumerate().map(|(i, page)| {
            let id = page.id.clone();
            Button::new(("kusto-dashboard-page", i))
                .small()
                .ghost()
                .selected(page.id == self.page)
                .label(page_name(&page.name, i))
                .on_click(cx.listener(move |this, _, _, cx| this.show_page(id.clone(), cx)))
        });
        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(4.0))
                .children(tabs)
                .into_any_element(),
        )
    }

    /// The line under a tile: when its figures are from, and every reason
    /// not to take them as today's.
    fn standing_line(&self, tile: &Tile, standing: Standing) -> gpui::Div {
        let run = self.runs.get(&tile.id);
        let mut line = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(8.0)))
            .pb(px(Theme::scaled(4.0)));
        let at = |key: &str, at: DateTime<Utc>| localization::format(key, &[("time", clock(at))]);
        if self.doc.refresh.interval().is_some() && self.calls_paid_model(tile) {
            line = line.child(dim(localization::text(
                "kusto_studio.dashboards.tile.paid_model",
            )));
        }
        // With no result to show, the tile's body says it.
        if run.is_some_and(|r| r.shown.is_some())
            && let Some(hold) = self.waits_for_click(tile)
        {
            line = line.child(warn(waiting_text(&hold)));
        }
        line = match standing {
            Standing::NotRun | Standing::Failed => line,
            Standing::Current { at: time } => {
                line.child(dim(at("kusto_studio.dashboards.tile.updated", time)))
            }
            Standing::Late { at: time } => {
                line.child(warn(at("kusto_studio.dashboards.tile.late", time)))
            }
            Standing::OtherFilters { at: time } => {
                line.child(warn(at("kusto_studio.dashboards.tile.other_filters", time)))
            }
        };
        let Some(run) = run else {
            return line;
        };
        if run.busy() {
            line = line.child(dim(localization::text(
                "kusto_studio.dashboards.tile.running",
            )));
        }
        if run.failed.is_none()
            && let Some(shown) = &run.shown
        {
            if shown.table.truncated {
                line = line.child(warn(localization::format(
                    "kusto_studio.dashboards.tile.truncated",
                    &[("count", localization::count(shown.table.rows.len()))],
                )));
            }
            if tile.visual.is_chart() {
                for (key, count) in [
                    ("kusto_studio.dashboards.tile.folded", shown.drawing.folded),
                    (
                        "kusto_studio.dashboards.tile.left_out",
                        shown.drawing.left_out,
                    ),
                ] {
                    if count > 0 {
                        let count = localization::count(count);
                        line = line.child(dim(localization::format(key, &[("count", count)])));
                    }
                }
                if shown.drawing.added_up {
                    line = line.child(dim(localization::text("kusto_results.note.rows_added_up")));
                }
            }
        }
        if let (Some(alert), Some(reading)) = (&tile.alert, run.reading) {
            let limit = localization::decimal(alert.limit, decimals(alert.limit));
            line = match reading {
                Reading::Over(value) => line.child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(Theme::error())
                        .child(localization::format(
                            "kusto_studio.dashboards.alert.over",
                            &[
                                ("value", localization::decimal(value, decimals(value))),
                                ("compare", alert.compare.symbol().to_string()),
                                ("limit", limit),
                            ],
                        )),
                ),
                Reading::Within(_) => line.child(dim(localization::text(
                    "kusto_studio.dashboards.alert.within",
                ))),
                Reading::Unknown(reason) => line.child(warn(localization::text(match reason {
                    UnknownReason::NoNumber => "kusto_studio.dashboards.alert.no_number",
                    UnknownReason::NoRows => "kusto_studio.dashboards.alert.no_rows",
                    UnknownReason::CutShort => "kusto_studio.dashboards.alert.cut_short",
                }))),
            };
        }
        line
    }

    fn figures(&self, tile: &Tile) -> AnyElement {
        let Some(shown) = self.runs.get(&tile.id).and_then(|r| r.shown.as_ref()) else {
            return div().into_any_element();
        };
        let table = &shown.table;
        let Some(column) = stat_column(tile, table) else {
            return warn(localization::format(
                "kusto_studio.dashboards.tile.no_column",
                &[("name", tile.options.value.clone().unwrap_or_default())],
            ))
            .into_any_element();
        };
        let label_at = match &tile.options.label {
            Some(name) => table.column(&[name]),
            None => (0..table.columns.len()).find(|i| *i != column),
        };
        let many = tile.visual == Visual::MultiStat;
        let rows = if many { table.rows.len().min(60) } else { 1 };
        let mut out = div()
            .id(gpui::ElementId::Name(format!("figures-{}", tile.id).into()))
            .size_full()
            .overflow_y_scroll()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(12.0)))
            .p(px(Theme::scaled(8.0)));
        for row in 0..rows {
            let cells = &table.rows[row];
            let paint = paint(&tile.color_rules, table, row, column);
            let color = paint.as_ref().and_then(|p| p.color).map(rule_color);
            let bold = paint.as_ref().is_some_and(|p| p.bold);
            let label = if many {
                label_at.map(|i| figure(cells.get(i)))
            } else {
                None
            };
            out = out.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .px(px(Theme::scaled(10.0)))
                    .py(px(Theme::scaled(4.0)))
                    .rounded(px(Theme::scaled(6.0)))
                    .when_some(color.filter(|_| bold), |d, c| d.bg(c.opacity(0.3)))
                    .children(label.map(dim))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(if many { 1.7 } else { 2.6 })))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .when_some(color.filter(|_| !bold), |d, c| d.text_color(c))
                            .child(figure(cells.get(column))),
                    )
                    .children(paint.and_then(|p| p.tag).map(dim)),
            );
        }
        if many && table.rows.len() > rows {
            out = out.child(warn(localization::format(
                "kusto_studio.dashboards.tile.first_figures",
                &[
                    ("count", localization::count(rows)),
                    ("total", localization::count(table.rows.len())),
                ],
            )));
        }
        out.into_any_element()
    }

    fn table(&mut self, tile: &Tile, cx: &mut Context<Self>) -> AnyElement {
        let board = cx.entity().downgrade();
        let run = self.runs.get(&tile.id);
        let hides = |column: &str| {
            let shown = run.and_then(|r| r.shown.as_ref());
            shown.is_some_and(|shown| shown.hides(column))
        };
        let filters: Vec<(String, String)> = tile
            .cross_filters
            .iter()
            .filter(|c| !hides(&c.column))
            .filter_map(|c| {
                let parameter = self.doc.parameter(&c.parameter)?;
                Some((c.column.clone(), parameter.label.clone()))
            })
            .collect();
        let Some(shown) = self.runs.get_mut(&tile.id).and_then(|r| r.shown.as_mut()) else {
            return div().into_any_element();
        };
        let key = serde_json::to_string(&(&tile.color_rules, &filters)).unwrap_or_default();
        if shown.drawing.grid.as_ref().is_none_or(|(k, _)| *k != key) {
            let id = tile.id.clone();
            let menu = |table: &sqlly_kusto::RawTable| {
                let columns: Vec<(usize, String, String)> = table
                    .columns
                    .iter()
                    .enumerate()
                    .filter_map(|(i, column)| {
                        let named: Vec<&str> = filters
                            .iter()
                            .filter(|(c, _)| c.eq_ignore_ascii_case(&column.name))
                            .map(|(_, label)| label.as_str())
                            .collect();
                        (!named.is_empty()).then(|| (i, column.name.clone(), named.join(", ")))
                    })
                    .collect();
                (!columns.is_empty()).then_some(FilterMenu {
                    board,
                    tile: id,
                    columns,
                })
            };
            shown.drawing.grid = grid(tile, &shown.table, menu, cx).map(|grid| (key, grid));
        }
        match &shown.drawing.grid {
            Some((_, grid)) => div().size_full().child(grid.clone()).into_any_element(),
            None => div().into_any_element(),
        }
    }

    fn chart(
        &mut self,
        tile: &Tile,
        size: (f32, f32),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(shown) = self.runs.get_mut(&tile.id).and_then(|r| r.shown.as_mut()) else {
            return div().into_any_element();
        };
        let drawn = shown
            .drawing
            .chart(tile, &shown.table, size.0, size.1, window.scale_factor());
        let bounds = shown.drawing.bounds.clone();
        let id = tile.id.clone();
        let clickable = !tile.cross_filters.is_empty() && !self.editing;
        div()
            .relative()
            .size_full()
            .when(clickable, |d| d.cursor_pointer())
            .child(
                canvas(move |b, _, _| bounds.set(b), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    if !this.editing {
                        this.chart_clicked(&id, event.position, cx);
                    }
                }),
            )
            .child(match drawn {
                Ok(image) => img(image)
                    .size_full()
                    .object_fit(gpui::ObjectFit::Contain)
                    .into_any_element(),
                Err(problem) => warn(problem).into_any_element(),
            })
            .into_any_element()
    }

    fn tile_body(
        &mut self,
        tile: &Tile,
        standing: Standing,
        size: (f32, f32),
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if tile.visual == Visual::Markdown {
            // Remote pictures are not fetched: a shared dashboard must not
            // call out to an address its author chose.
            return div()
                .id(gpui::ElementId::Name(format!("text-{}", tile.id).into()))
                .size_full()
                .overflow_y_scroll()
                .p(px(Theme::scaled(8.0)))
                .child(crate::notebook::cells::markdown::markdown_view(
                    gpui::ElementId::Name(format!("markdown-{}", tile.id).into()),
                    tile.text.clone(),
                    None,
                ))
                .into_any_element();
        }
        let pad = || div().p(px(Theme::scaled(8.0)));
        if standing == Standing::Failed {
            let failure = self.runs.get(&tile.id).and_then(|r| r.failed.as_ref());
            return match failure {
                Some(Failure::Fetch(error)) => pad()
                    .id(gpui::ElementId::Name(format!("error-{}", tile.id).into()))
                    .size_full()
                    .overflow_y_scroll()
                    .child(kit::error_block(error))
                    .into_any_element(),
                Some(failure) => pad().child(warn(failure_text(failure))).into_any_element(),
                None => div().into_any_element(),
            };
        }
        let rows = self
            .runs
            .get(&tile.id)
            .and_then(|r| r.shown.as_ref())
            .map(|s| s.table.rows.len());
        let body = match rows {
            None => {
                let body = match self.waits_for_click(tile) {
                    // What it contacts may be a long list.
                    Some(hold) => pad()
                        .id(gpui::ElementId::Name(format!("waits-{}", tile.id).into()))
                        .size_full()
                        .overflow_y_scroll()
                        .child(warn(waiting_text(&hold)))
                        .into_any_element(),
                    None if tile.text.trim().is_empty() => pad()
                        .child(warn(failure_text(&Failure::Empty)))
                        .into_any_element(),
                    None => pad().child(kit::loading()).into_any_element(),
                };
                return body;
            }
            Some(0) => pad()
                .child(dim(localization::text(
                    "kusto_studio.dashboards.tile.no_rows",
                )))
                .into_any_element(),
            Some(_) => match tile.visual {
                Visual::Table => self.table(tile, cx),
                Visual::Stat | Visual::MultiStat => self.figures(tile),
                _ => self.chart(tile, size, window, cx),
            },
        };
        // Figures that are not today's are faded as well as labelled.
        div()
            .size_full()
            .when(!standing.is_current(), |d| d.opacity(0.45))
            .child(body)
            .into_any_element()
    }

    fn tile_frame(
        &mut self,
        tile: &Tile,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let columns = self.doc.grid_columns as f32;
        let place = tile.place;
        let standing = if tile.visual.has_query() {
            self.standing(tile)
        } else {
            Standing::NotRun
        };
        let selected = self.editing && self.target == Target::Tile(tile.id.clone());
        let show_head = self.editing || !tile.hide_title;
        let height = place.height as f32 * row_height() - GAP;
        let body_width = width * place.width as f32 / columns - GAP - 2.0;
        let body_height = height - if show_head { s(56.0) } else { s(28.0) };
        let id = tile.id.clone();

        let mut head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(6.0)))
            .px(px(s(8.0)))
            .h(px(s(28.0)))
            .flex_none()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(if self.editing {
                        tile_name(tile)
                    } else {
                        tile.title.clone()
                    }),
            );
        if tile.visual.has_query() {
            let refresh = id.clone();
            let busy = self.runs.get(&tile.id).is_some_and(|r| r.busy());
            head = head.child(
                Button::new(gpui::ElementId::Name(format!("run-{id}").into()))
                    .xsmall()
                    .outline()
                    .disabled(busy)
                    .label(localization::text(
                        "kusto_studio.dashboards.tile.run_button",
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.refresh_tile(&refresh, cx);
                    })),
            );
        }
        if self.editing {
            let (edit, drag) = (id.clone(), id.clone());
            head = head
                .cursor_move()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        this.begin_drag(&drag, event, false, cx);
                    }),
                )
                .child(
                    Button::new(gpui::ElementId::Name(format!("edit-{id}").into()))
                        .xsmall()
                        .outline()
                        .label(localization::text(
                            "kusto_studio.dashboards.tile.edit_button",
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select(Target::Tile(edit.clone()), cx);
                        })),
                );
        }
        let body = self.tile_body(tile, standing, (body_width, body_height), window, cx);
        let resize = id.clone();
        div()
            .id(gpui::ElementId::Name(format!("tile-{id}").into()))
            .absolute()
            .left(relative(place.x as f32 / columns))
            .top(px(place.y as f32 * row_height()))
            .w(relative(place.width as f32 / columns))
            .h(px(place.height as f32 * row_height()))
            .pr(px(GAP))
            .pb(px(GAP))
            .child(
                div()
                    .relative()
                    .size_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(px(s(6.0)))
                    .border_1()
                    .border_color(if selected {
                        Theme::accent()
                    } else {
                        Theme::border()
                    })
                    .bg(Theme::panel_bg())
                    .when(show_head, |d| d.child(head))
                    .when(!tile.description.trim().is_empty(), |d| {
                        d.child(
                            dim(tile.description.clone())
                                .px(px(s(8.0)))
                                .flex_none()
                                .truncate(),
                        )
                    })
                    .child(div().flex_1().min_h_0().child(body))
                    .when(tile.visual.has_query(), |d| {
                        d.child(self.standing_line(tile, standing).flex_none())
                    })
                    .when(self.editing, |d| {
                        d.child(
                            div()
                                .absolute()
                                .right_0()
                                .bottom_0()
                                .size(px(s(14.0)))
                                .cursor_nwse_resize()
                                .border_r_2()
                                .border_b_2()
                                .border_color(Theme::accent())
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                        this.begin_drag(&resize, event, true, cx);
                                    }),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    fn begin_drag(
        &mut self,
        tile: &str,
        event: &MouseDownEvent,
        resize: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(place) = self.doc.tile(tile).map(|t| t.place) else {
            return;
        };
        self.drag = Some(Drag {
            tile: tile.to_string(),
            from: event.position,
            place,
            resize,
            before: self
                .doc
                .tiles
                .iter()
                .map(|t| (t.id.clone(), t.place))
                .collect(),
        });
        cx.notify();
    }

    fn dragged(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(drag) = &self.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        let cell = (self.width.get() / self.doc.grid_columns as f32).max(1.0);
        let across = (f32::from(event.position.x - drag.from.x) / cell).round() as i64;
        let down = (f32::from(event.position.y - drag.from.y) / row_height()).round() as i64;
        let moved = |from: u32, by: i64, least: i64| {
            u32::try_from((i64::from(from) + by).max(least)).unwrap_or(from)
        };
        let mut place = drag.place;
        if drag.resize {
            place.width = moved(place.width, across, 1);
            place.height = moved(place.height, down, 1);
        } else {
            place.x = moved(place.x, across, 0);
            place.y = moved(place.y, down, 0);
        }
        self.place_tile(place, cx);
    }

    /// Put the dragged tile at `place`, with the others back where they were
    /// before the drag first.
    fn place_tile(&mut self, place: Place, cx: &mut Context<Self>) {
        let Some(drag) = &self.drag else {
            return;
        };
        let (id, before) = (drag.tile.clone(), drag.before.clone());
        self.edit(cx, move |doc| {
            for (tile, place) in before {
                if let Some(tile) = doc.tile_mut(&tile) {
                    tile.place = place;
                }
            }
            doc.set_place(&id, place);
        });
    }

    fn tiles(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tiles: Arc<[Tile]> = self
            .doc
            .tiles
            .iter()
            .filter(|t| t.page == self.page)
            .cloned()
            .collect();
        if tiles.is_empty() {
            return dim(localization::text(if self.editing {
                "kusto_studio.dashboards.board.no_tiles_editing"
            } else {
                "kusto_studio.dashboards.board.no_tiles"
            }))
            .p(px(Theme::scaled(20.0)))
            .into_any_element();
        }
        let bottom = tiles
            .iter()
            .map(|t| t.place.y + t.place.height)
            .max()
            .unwrap_or(0);
        let width = self.width.get();
        let measured = self.width.clone();
        let board = cx.entity().entity_id();
        let frames: Vec<AnyElement> = tiles
            .iter()
            .map(|tile| self.tile_frame(tile, width, window, cx))
            .collect();
        div()
            .relative()
            .w_full()
            .h(px(bottom as f32 * row_height()))
            .child(
                canvas(
                    move |bounds, window, _| {
                        let now = f32::from(bounds.size.width);
                        if (now - measured.replace(now)).abs() >= 1.0 {
                            window.on_next_frame(move |_, cx| cx.notify(board));
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .children(frames)
            .into_any_element()
    }

    fn report_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let report = self.report.as_ref()?;
        let heading = match (report.exported, report.issues.is_empty()) {
            (false, true) => "kusto_studio.dashboards.report.import_complete",
            (false, false) => "kusto_studio.dashboards.report.import_heading",
            (true, true) => "kusto_studio.dashboards.report.export_complete",
            (true, false) => "kusto_studio.dashboards.report.export_heading",
        };
        let s = Theme::scaled;
        Some(
            div()
                .p(px(s(10.0)))
                .rounded(px(s(6.0)))
                .border_1()
                .border_color(Theme::border())
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(localization::text(heading)),
                        )
                        .child(
                            Button::new("kusto-dashboard-report-close")
                                .xsmall()
                                .outline()
                                .label(localization::text(
                                    "kusto_studio.dashboards.report.close_button",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.report = None;
                                    cx.notify();
                                })),
                        ),
                )
                .when(!report.issues.is_empty(), |d| {
                    d.child(
                        div()
                            .id("kusto-dashboard-report")
                            .max_h(px(s(180.0)))
                            .overflow_y_scroll()
                            .children(
                                report
                                    .issues
                                    .iter()
                                    .map(|i| crate::dialog::bullet_item(super::report::line(i))),
                            ),
                    )
                })
                .into_any_element(),
        )
    }
}

pub(super) fn page_name(name: &str, index: usize) -> String {
    if name.trim().is_empty() {
        localization::format(
            "kusto_studio.dashboards.board.page_number",
            &[("number", (index + 1).to_string())],
        )
    } else {
        name.trim().to_string()
    }
}

impl Render for Board {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_masks(cx);
        self.drawn = true;
        let s = Theme::scaled;
        let tabs = self.page_tabs(cx);
        let filters = self.filter_bar(window, cx);
        let report = self.report_panel(cx);
        let tiles = self.tiles(window, cx);
        let editor = self.editing.then(|| self.editor(window, cx));
        div()
            .id("kusto-dashboard")
            .size_full()
            .flex()
            .flex_row()
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .when(self.drag.is_some(), |d| {
                d.on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                    this.dragged(event, cx);
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _, cx| {
                        this.drag = None;
                        cx.notify();
                    }),
                )
            })
            .child(
                div()
                    .id("kusto-dashboard-body")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(s(10.0)))
                    .p(px(s(12.0)))
                    .children(self.notice.clone().map(warn))
                    .children(report)
                    .children(tabs)
                    .child(filters)
                    .child(tiles),
            )
            .children(editor)
    }
}

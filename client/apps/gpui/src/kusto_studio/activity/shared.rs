//! What the Health, Running queries, Operations and Metrics sections share.

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, Entity, Hsla, Render, Window, div, px};
use gpui_component::button::Button;
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_datatable::{Selection, SqllyDataTable};
use sqlly_kusto::RawTable;
use sqlly_kusto::metrics::Home;

use super::super::StudioContext;
use super::super::kit::{self, CancelOnDrop, Load};
use crate::extent_xray::model::{FetchError, kusto_error_code};
use crate::localization;
use crate::segmented::segmented_control;
use crate::theme::Theme;

/// A fixed command of ours that the service cannot parse, or that a Fabric
/// eventhouse rejects as a bad request, is one this service does not have.
/// That is not a failure of the cluster.
pub fn settle(ctx: &StudioContext, error: FetchError) -> FetchError {
    let fabric = Home::of(&ctx.profile.server) == Home::Fabric;
    settle_for(fabric, error)
}

fn settle_for(fabric: bool, error: FetchError) -> FetchError {
    match error {
        FetchError::Failed(message)
            if kusto_error_code(&message).is_some_and(|code| {
                code.contains("SyntaxError") || (fabric && code.contains("BadRequest"))
            }) =>
        {
            FetchError::Unsupported(message)
        }
        other => other,
    }
}

/// Hours, minutes and seconds, as a clock shows them.
pub fn clock(seconds: f64) -> String {
    let whole = seconds.max(0.0) as u64;
    format!("{}:{:02}:{:02}", whole / 3600, whole / 60 % 60, whole % 60)
}

pub fn utc(at: chrono::DateTime<chrono::Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// The row of the grid's source data that is selected, whatever the sort.
pub fn selected_row(grid: &Entity<SqllyDataTable>, cx: &App) -> Option<usize> {
    let state = grid.read(cx).state.read(cx);
    let row = match &state.selection {
        Selection::Cell(row, _) | Selection::Row(row) => *row,
        Selection::CellRange(first, _, last, _) | Selection::RowRange(first, last)
            if first == last =>
        {
            *first
        }
        // Several rows, whole columns or nothing: no one row is meant.
        _ => return None,
    };
    state.resident_row_for_display(row)
}

pub fn heading(text: String) -> Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
}

pub fn dim(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

/// A bordered message with a colored edge.
pub fn notice(edge: Hsla) -> Div {
    let s = Theme::scaled;
    div()
        .p(px(s(10.0)))
        .rounded(px(s(6.0)))
        .border_1()
        .border_color(edge)
        .flex()
        .flex_col()
        .gap(px(s(6.0)))
}

pub fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

/// A switch between a few choices.
pub fn choices<V: 'static, T: Copy + PartialEq + 'static>(
    id: &'static str,
    options: impl IntoIterator<Item = (T, String)>,
    current: T,
    cx: &mut Context<V>,
    pick: fn(&mut V, T, &mut Context<V>),
) -> Div {
    let this = cx.entity().downgrade();
    row().child(segmented_control(
        id,
        options,
        current,
        move |value, _, cx| {
            let _ = this.update(cx, |this, cx| pick(this, value, cx));
        },
    ))
}

/// One read command as a grid. Like [`kit::CommandPane`], but its rows can
/// be selected, the table can be rearranged before it is shown, and a
/// command the service does not have reads as unsupported.
pub struct ReadPane {
    ctx: StudioContext,
    id: &'static str,
    title: String,
    note: Option<String>,
    empty: String,
    command: String,
    arrange: fn(RawTable) -> RawTable,
    height: f32,
    load: Load<RawTable>,
    grid: Option<Entity<SqllyDataTable>>,
    running: Option<CancelOnDrop>,
    /// Goes up with every answer, so a watcher knows when to work again.
    pub answers: usize,
}

impl ReadPane {
    /// The command is sent at once. `empty` is shown when it returns no rows.
    pub fn new(
        ctx: StudioContext,
        id: &'static str,
        title: String,
        empty: String,
        command: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut pane = Self {
            ctx,
            id,
            title,
            note: None,
            empty,
            command,
            arrange: |table| table,
            height: 300.0,
            load: Load::Idle,
            grid: None,
            running: None,
            answers: 0,
        };
        pane.refresh(cx);
        pane
    }

    pub fn with_note(mut self, note: String) -> Self {
        self.note = Some(note);
        self
    }

    pub fn with_height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    pub fn arranged(mut self, arrange: fn(RawTable) -> RawTable) -> Self {
        self.arrange = arrange;
        self
    }

    pub fn table(&self) -> Option<&RawTable> {
        self.load.ready()
    }

    pub fn set_command(&mut self, command: String, cx: &mut Context<Self>) {
        self.command = command;
        self.refresh(cx);
    }

    /// One value of the selected row.
    pub fn selected_text(&self, names: &[&str], cx: &App) -> Option<String> {
        let row = selected_row(self.grid.as_ref()?, cx)?;
        self.table()?.text(row, names)
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load = Load::Loading;
        self.grid = None;
        let ctx = self.ctx.clone();
        self.running = Some(kit::run_read(
            &ctx,
            self.command.clone(),
            cx,
            |this, result, cx| {
                this.running = None;
                this.answers += 1;
                this.load = match result {
                    Ok(table) => {
                        let table = (this.arrange)(table);
                        this.grid = kit::grid(&table, cx);
                        if let Some(grid) = &this.grid {
                            let state = grid.read(cx).state.clone();
                            cx.observe(&state, |_, _, cx| cx.notify()).detach();
                        }
                        Load::Ready(table)
                    }
                    Err(error) => Load::Error(settle(&this.ctx, error)),
                };
            },
        ));
        cx.notify();
    }
}

impl Render for ReadPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let rows = self.load.ready().map(|table| {
            let count = localization::count(table.rows.len());
            if table.truncated {
                localization::format("kusto_studio.activity.pane_first_rows", &[("count", count)])
            } else {
                localization::format("kusto_studio.activity.pane_row_count", &[("count", count)])
            }
        });
        let body = match (&self.load, &self.grid) {
            (Load::Error(error), _) => kit::error_block(error),
            (Load::Ready(table), _) if table.rows.is_empty() => {
                dim(self.empty.clone()).into_any_element()
            }
            (Load::Ready(_), Some(grid)) => div()
                .h(px(s(self.height)))
                .child(grid.clone())
                .into_any_element(),
            _ => kit::loading(),
        };
        div()
            .id(self.id)
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(
                row()
                    .child(heading(self.title.clone()))
                    .children(rows.map(dim))
                    .child(div().flex_1())
                    .child(
                        Button::new((self.id, 1usize))
                            .xsmall()
                            .outline()
                            .label(localization::text("kusto_studio.activity.pane_open_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.ctx
                                    .open_kql(this.title.clone(), this.command.clone(), cx);
                            })),
                    )
                    .child(
                        Button::new((self.id, 2usize))
                            .xsmall()
                            .outline()
                            .disabled(self.load.is_loading())
                            .label(localization::text(
                                "kusto_studio.activity.pane_refresh_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .children(self.note.clone().map(dim))
            .child(body)
    }
}

/// The error of a load, if it has one.
pub fn load_error<T>(load: &Load<T>) -> Option<AnyElement> {
    match load {
        Load::Error(error) => Some(kit::error_block(error)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_the_service_lacks_is_unsupported_not_failed() {
        let failed = |m: &str| FetchError::Failed(m.to_string());
        let syntax = "BadRequest_SyntaxError: Syntax error";
        assert_eq!(
            settle_for(false, failed(syntax)),
            FetchError::Unsupported(syntax.into())
        );
        let bad = "General_BadRequest: Request is invalid";
        assert_eq!(settle_for(false, failed(bad)), failed(bad));
        assert_eq!(
            settle_for(true, failed(bad)),
            FetchError::Unsupported(bad.into())
        );
        // A lost connection and a refusal keep their meaning everywhere.
        assert_eq!(settle_for(true, failed("timed out")), failed("timed out"));
        let denied = FetchError::Denied("Forbidden".into());
        assert_eq!(settle_for(true, denied.clone()), denied);
    }

    #[test]
    fn clock_reads_past_a_day() {
        assert_eq!(clock(3.9), "0:00:03");
        assert_eq!(clock(93_784.0), "26:03:04");
    }
}

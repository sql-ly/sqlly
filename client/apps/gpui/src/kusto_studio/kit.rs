//! Pieces every Kusto Studio section shares: running a command, the load and
//! error states, cards, and a grid over a result.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Div, Entity, Hsla, Render, Window, div, px};
use gpui_component::button::Button;
use gpui_component::{Disableable as _, Icon, IconName, Sizable as _};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_services::{QueryEvent, QueryExecutor};
use tokio_util::sync::CancellationToken;

use super::StudioContext;
use crate::extent_xray::model::{FetchError, classify_error};
use crate::localization;
use crate::theme::Theme;
use crate::tool_dialog::{MASKED_CELL, SavedMasks, masked_in_results_of, saved_masks};

/// Rows a section keeps from one command. Past it the table says so.
pub const ROW_CAP: usize = 5_000;
const ROW_BUFFER: usize = 256;

#[derive(Clone, Debug, Default)]
pub enum Load<T> {
    #[default]
    Idle,
    Loading,
    Ready(T),
    Error(FetchError),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self, Self::Loading)
    }
}

/// Stops its command on the cluster when dropped. Keep it in the view next
/// to the [`Load`] it belongs to, so closing the tab ends the work.
pub struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Run a read and hand its first result set to `done` on the view. Anything
/// that is not a read fails without being sent. Dropping the returned guard
/// cancels the command and `done` is then not called.
#[must_use]
pub fn run_read<V: 'static>(
    ctx: &StudioContext,
    command: impl Into<String>,
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Result<RawTable, FetchError>, &mut Context<V>) + 'static,
) -> CancelOnDrop {
    let command = command.into();
    let refused = sqlly_intel::query::safety::kusto::first_non_read(&command).is_some();
    spawn(ctx, ctx.profile.clone(), command, refused, cx, done)
}

/// Run a command that changes something. Only for an action the user just
/// confirmed; the connection's read-only policy still applies.
#[must_use]
pub fn run_change<V: 'static>(
    ctx: &StudioContext,
    command: impl Into<String>,
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Result<RawTable, FetchError>, &mut Context<V>) + 'static,
) -> CancelOnDrop {
    spawn(
        ctx,
        ctx.profile_for_change(),
        command.into(),
        false,
        cx,
        done,
    )
}

fn spawn<V: 'static>(
    ctx: &StudioContext,
    profile: ConnectionProfile,
    command: String,
    refused: bool,
    cx: &mut Context<V>,
    done: impl FnOnce(&mut V, Result<RawTable, FetchError>, &mut Context<V>) + 'static,
) -> CancelOnDrop {
    let cancel = CancellationToken::new();
    let guard = CancelOnDrop(cancel.clone());
    let task = (!refused).then(|| {
        crate::tokio_handle().spawn(fetch(
            ctx.executor.clone(),
            profile,
            command,
            cancel.clone(),
        ))
    });
    cx.spawn(async move |this, cx| {
        let result = match task {
            Some(task) => task
                .await
                .unwrap_or_else(|e| Err(FetchError::Failed(e.to_string()))),
            None => Err(FetchError::Failed(String::new())),
        };
        if cancel.is_cancelled() {
            return;
        }
        let _ = this.update(cx, |this, cx| {
            done(this, result, cx);
            cx.notify();
        });
    })
    .detach();
    guard
}

async fn fetch(
    executor: Arc<dyn QueryExecutor>,
    profile: ConnectionProfile,
    command: String,
    cancel: CancellationToken,
) -> Result<RawTable, FetchError> {
    let stopped = || Err(FetchError::Failed(String::new()));
    let mut handle = tokio::select! {
        biased;
        _ = cancel.cancelled() => return stopped(),
        handle = executor.execute(&profile, &command, ROW_BUFFER) => {
            handle.map_err(|e| classify_error(&e.to_string()))?
        }
    };
    let mut table = RawTable::default();
    loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let _ = executor.cancel(&handle.task_id).await;
                return stopped();
            }
            event = handle.events.recv() => event,
        };
        match event {
            Some(QueryEvent::ResultSet { index: 0, columns }) => table.columns = columns,
            Some(QueryEvent::Rows { index: 0, rows }) => {
                let room = ROW_CAP.saturating_sub(table.rows.len());
                table.truncated |= rows.len() > room;
                table.rows.extend(rows.into_iter().take(room));
            }
            Some(QueryEvent::Error { message }) => return Err(classify_error(&message)),
            Some(QueryEvent::Cancelled) => return stopped(),
            Some(QueryEvent::Completed { .. }) => return Ok(table),
            Some(_) => {}
            // The stream ended without saying it completed: what arrived may
            // be only part of the answer, so it is not shown as the answer.
            None => {
                return Err(FetchError::Failed(localization::text(
                    "kusto_studio.shared.ended_early",
                )));
            }
        }
    }
}

/// What is masked in the answer to a query over tables. Everything a section
/// makes of such an answer must come after [`Self::hide`].
pub struct AnswerMasks {
    sql: String,
    /// Positions of the columns whose cells hold the mask.
    hidden: Vec<usize>,
    saved: SavedMasks,
}

impl AnswerMasks {
    /// Put the mask in place of the values of masked columns in `table`, the
    /// answer to `sql`.
    pub fn hide(table: &mut RawTable, sql: String, profile: &ConnectionProfile) -> Self {
        let mut masks = Self {
            sql,
            hidden: Vec::new(),
            saved: saved_masks([profile]),
        };
        masks.refresh(table, profile);
        masks
    }

    /// Whether masks were changed anywhere since they were put in.
    pub fn stale(&self, profile: &ConnectionProfile) -> bool {
        self.saved != saved_masks([profile])
    }

    /// Hide what is masked by now. True when a column it hid before no longer
    /// is masked: only a new answer has its values.
    pub fn refresh(&mut self, table: &mut RawTable, profile: &ConnectionProfile) -> bool {
        self.saved = saved_masks([profile]);
        let masked = masked_in_results_of(&table.columns, &self.sql, profile);
        for row in &mut table.rows {
            for at in &masked {
                if let Some(cell) = row.get_mut(*at).filter(|c| **c != CellValue::Null) {
                    *cell = CellValue::String(MASKED_CELL.into());
                }
            }
        }
        let unmasked = self.hidden.iter().any(|at| !masked.contains(at));
        self.hidden.extend(masked);
        unmasked
    }

    pub fn hides(&self, column: usize) -> bool {
        self.hidden.contains(&column)
    }
}

/// A grid over `table`, through the app's shared tool grid (theme, formats,
/// and newlines collapsed: the text shaper panics on one). `None` for a
/// result with no columns.
pub fn grid(table: &RawTable, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    crate::tool_dialog::build_figures_grid(&table.columns, &table.rows, cx)
}

/// The scrolling body of a section: a heading, one line on what it shows,
/// and its content.
pub fn page(id: &'static str, title: String, summary: String) -> gpui::Stateful<Div> {
    let s = Theme::scaled;
    div()
        .id(id)
        .size_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(s(12.0)))
        .p(px(s(14.0)))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(1.2)))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(div().text_color(Theme::text_dim()).child(summary)),
        )
}

/// One figure: a small label over a large value, with an optional note.
pub fn card(label: String, value: String, note: Option<String>, tint: Option<Hsla>) -> Div {
    let s = Theme::scaled;
    div()
        .min_w(px(s(140.0)))
        .p(px(s(10.0)))
        .rounded(px(s(6.0)))
        .border_1()
        .border_color(Theme::border())
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(1.3)))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(tint.unwrap_or_else(Theme::text))
                .child(value),
        )
        .children(note.map(|note| {
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(note)
        }))
}

pub fn card_row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(Theme::scaled(10.0)))
}

/// A button in a row of labelled boxes that is aligned at its top. The empty
/// label line keeps it level with the boxes, whatever note stands under one.
pub fn beside_boxes(button: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(2.0)))
        .child(div().child("\u{a0}"))
        .child(button)
}

pub fn loading() -> AnyElement {
    div()
        .text_color(Theme::text_dim())
        .child(localization::text("kusto_studio.shared.loading"))
        .into_any_element()
}

/// Why a command gave nothing, in the app's words, then the server's own.
pub fn error_block(error: &FetchError) -> AnyElement {
    let s = Theme::scaled;
    let (icon, color, title, server) = match error {
        FetchError::Denied(m) => (
            IconName::Ban,
            Theme::error(),
            "kusto_studio.shared.denied",
            m,
        ),
        FetchError::Unsupported(m) => (
            IconName::CircleAlert,
            Theme::warning(),
            "kusto_studio.shared.unsupported",
            m,
        ),
        FetchError::Failed(m) => (
            IconName::CircleX,
            Theme::error(),
            "kusto_studio.shared.failed",
            m,
        ),
    };
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(s(8.0)))
        .child(
            // Level with the first line of text, not with its top edge.
            Icon::new(icon)
                .mt(px(s(3.0)))
                .flex_none()
                .size(px(Theme::inline_icon_size()))
                .text_color(color),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .gap(px(s(2.0)))
                .child(localization::text(title))
                .when(!server.trim().is_empty(), |d| {
                    d.child(
                        div()
                            .font_family(Theme::editor_font_family())
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(server.trim().to_string()),
                    )
                }),
        )
        .into_any_element()
}

/// One read command and its result as a grid, with Refresh and Open in a
/// query tab. Sections embed as many as they need.
pub struct CommandPane {
    ctx: StudioContext,
    id: &'static str,
    title: String,
    command: String,
    load: Load<RawTable>,
    grid: Option<Entity<SqllyDataTable>>,
    running: Option<CancelOnDrop>,
    height: f32,
}

impl CommandPane {
    /// `id` is unique within the section. The command is sent at once.
    pub fn new(
        ctx: StudioContext,
        id: &'static str,
        title: String,
        command: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut pane = Self {
            ctx,
            id,
            title,
            command: command.into(),
            load: Load::Idle,
            grid: None,
            running: None,
            height: 260.0,
        };
        pane.refresh(cx);
        pane
    }

    pub fn with_height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    pub fn set_command(&mut self, command: impl Into<String>, cx: &mut Context<Self>) {
        self.command = command.into();
        self.refresh(cx);
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load = Load::Loading;
        self.grid = None;
        let ctx = self.ctx.clone();
        self.running = Some(run_read(
            &ctx,
            self.command.clone(),
            cx,
            |this, result, cx| {
                this.running = None;
                this.load = match result {
                    Ok(table) => {
                        this.grid = grid(&table, cx);
                        Load::Ready(table)
                    }
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }
}

impl Render for CommandPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let rows = self.load.ready().map(|table| {
            let count = localization::count(table.rows.len());
            if table.truncated {
                localization::format("kusto_studio.shared.first_rows", &[("count", count)])
            } else {
                localization::format("kusto_studio.shared.row_count", &[("count", count)])
            }
        });
        let body = match (&self.load, &self.grid) {
            (Load::Error(error), _) => error_block(error),
            (Load::Ready(table), _) if table.rows.is_empty() => div()
                .text_color(Theme::text_dim())
                .child(localization::text("kusto_studio.shared.no_rows"))
                .into_any_element(),
            (Load::Ready(_), Some(grid)) => div()
                .h(px(s(self.height)))
                .child(grid.clone())
                .into_any_element(),
            _ => loading(),
        };
        div()
            .id(self.id)
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.title.clone()),
                    )
                    .children(rows.map(|rows| div().text_color(Theme::text_dim()).child(rows)))
                    .child(div().flex_1())
                    .child(
                        Button::new((self.id, 1usize))
                            .xsmall()
                            .outline()
                            .label(localization::text(
                                "kusto_studio.shared.open_command_button",
                            ))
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
                            .label(localization::text("kusto_studio.shared.refresh_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    ),
            )
            .child(body)
    }
}

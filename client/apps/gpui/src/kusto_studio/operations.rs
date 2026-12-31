//! Operations: the cluster's logs. The operations log with what failed and
//! why, the journal of metadata changes, data operations, streaming
//! ingestion failures and materialized view failures, each over a chosen
//! time range.

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Window, div, px};
use gpui_component::button::Button;
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_kusto::health::SHOW_VIEWS;
use sqlly_kusto::operations::{self, FailureGroup, Log, Since};

use super::StudioContext;
use super::activity::shared::{ReadPane, choices, dim, heading, notice, row, utc};
use super::kit;
use crate::localization;
use crate::theme::Theme;

/// Reasons for failure shown above the log.
const TOP_FAILURES: usize = 5;

pub fn build(ctx: StudioContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| OperationsView::new(ctx, cx)).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Log(Log),
    ViewFailures,
}

impl Page {
    const ALL: [Self; 5] = [
        Self::Log(Log::Operations),
        Self::Log(Log::Journal),
        Self::Log(Log::DataOperations),
        Self::Log(Log::StreamingFailures),
        Self::ViewFailures,
    ];

    fn label(self) -> String {
        localization::text(match self {
            Self::Log(Log::Operations) => "kusto_studio.operations.operations_tab",
            Self::Log(Log::Journal) => "kusto_studio.operations.journal_tab",
            Self::Log(Log::DataOperations) => "kusto_studio.operations.data_operations_tab",
            Self::Log(Log::StreamingFailures) => "kusto_studio.operations.streaming_tab",
            Self::ViewFailures => "kusto_studio.operations.view_failures_tab",
        })
    }

    /// What the page holds, how long the service keeps it and who sees what.
    fn note(self) -> String {
        localization::text(match self {
            Self::Log(Log::Operations) => "kusto_studio.operations.operations_note",
            Self::Log(Log::Journal) => "kusto_studio.operations.journal_note",
            Self::Log(Log::DataOperations) => "kusto_studio.operations.data_operations_note",
            Self::Log(Log::StreamingFailures) => "kusto_studio.operations.streaming_note",
            Self::ViewFailures => "kusto_studio.operations.view_failures_note",
        })
    }

    fn empty(self) -> String {
        localization::text(match self {
            Self::Log(Log::Operations) => "kusto_studio.operations.operations_empty",
            Self::Log(Log::Journal) => "kusto_studio.operations.journal_empty",
            Self::Log(Log::DataOperations) => "kusto_studio.operations.data_operations_empty",
            Self::Log(Log::StreamingFailures) => "kusto_studio.operations.streaming_empty",
            Self::ViewFailures => "kusto_studio.operations.views_empty",
        })
    }
}

/// What the operations log adds up to.
struct Totals {
    states: Vec<(String, usize)>,
    failures: Vec<FailureGroup>,
    /// The log was longer than what was read.
    partial: bool,
}

struct OperationsView {
    ctx: StudioContext,
    page: Page,
    since: Since,
    /// The page's log, or the list of views on the view failures page.
    main: Entity<ReadPane>,
    /// `main`'s answer count when `totals` were worked out.
    counted: usize,
    totals: Option<Totals>,
    /// The result of one operation, or the failures of one view, with the
    /// id or name it is for.
    detail: Option<(String, Entity<ReadPane>)>,
}

impl OperationsView {
    fn new(ctx: StudioContext, cx: &mut Context<Self>) -> Self {
        let page = Page::ALL[0];
        let since = Since::Day;
        let main = Self::pane(&ctx, page, since, cx);
        Self {
            ctx,
            page,
            since,
            main,
            counted: 0,
            totals: None,
            detail: None,
        }
    }

    fn pane(
        ctx: &StudioContext,
        page: Page,
        since: Since,
        cx: &mut Context<Self>,
    ) -> Entity<ReadPane> {
        let command = match page {
            Page::Log(log) => log.command(since),
            Page::ViewFailures => SHOW_VIEWS.to_string(),
        };
        let height = match page {
            Page::Log(_) => 420.0,
            Page::ViewFailures => 220.0,
        };
        let pane = cx.new(|cx| {
            ReadPane::new(
                ctx.clone(),
                "kusto-operations-log",
                page.label(),
                page.empty(),
                command,
                cx,
            )
            .with_note(page.note())
            .with_height(height)
        });
        cx.observe(&pane, Self::main_changed).detach();
        pane
    }

    /// A new answer or a new selection in the main grid.
    fn main_changed(&mut self, pane: Entity<ReadPane>, cx: &mut Context<Self>) {
        if pane != self.main {
            return;
        }
        let answers = pane.read(cx).answers;
        if answers != self.counted {
            self.counted = answers;
            self.totals = (self.page == Page::Log(Log::Operations))
                .then(|| pane.read(cx).table())
                .flatten()
                .map(|table| Totals {
                    states: operations::states(table),
                    failures: operations::failure_groups(table),
                    partial: table.truncated,
                });
        }
        if pane.read(cx).table().is_none() {
            // Totals of an older answer must not stand over a new one.
            self.totals = None;
        }
        if self.page == Page::ViewFailures
            && let Some(view) = pane.read(cx).selected_text(&["Name"], cx)
            && self.detail.as_ref().is_none_or(|(name, _)| *name != view)
        {
            self.show_view_failures(view, cx);
        }
        cx.notify();
    }

    fn show_view_failures(&mut self, view: String, cx: &mut Context<Self>) {
        let ctx = self.ctx.clone();
        let command = operations::view_failures_command(&view, self.since);
        let title = localization::format(
            "kusto_studio.operations.failures_of_view",
            &[("view_name", &view)],
        );
        let pane = cx.new(|cx| {
            ReadPane::new(
                ctx,
                "kusto-operations-view-failures",
                title,
                localization::text("kusto_studio.operations.view_failures_empty"),
                command,
                cx,
            )
        });
        self.detail = Some((view, pane));
    }

    fn show_result(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(command) = operations::details_command(&id) else {
            return;
        };
        let ctx = self.ctx.clone();
        let title = localization::format(
            "kusto_studio.operations.result_of_operation",
            &[("operation_id", &id)],
        );
        let pane = cx.new(|cx| {
            ReadPane::new(
                ctx,
                "kusto-operations-result",
                title,
                localization::text("kusto_studio.operations.result_empty"),
                command,
                cx,
            )
            .with_note(localization::text("kusto_studio.operations.result_note"))
        });
        self.detail = Some((id, pane));
        cx.notify();
    }

    fn open(&mut self, page: Page, cx: &mut Context<Self>) {
        if page == self.page {
            return;
        }
        self.page = page;
        self.detail = None;
        self.totals = None;
        self.counted = 0;
        self.main = Self::pane(&self.ctx, page, self.since, cx);
        cx.notify();
    }

    fn set_since(&mut self, since: Since, cx: &mut Context<Self>) {
        self.since = since;
        match self.page {
            Page::Log(log) => {
                self.detail = None;
                self.totals = None;
                self.main
                    .update(cx, |pane, cx| pane.set_command(log.command(since), cx));
            }
            // The list of views has no time; the failures below it do.
            Page::ViewFailures => {
                if let Some((view, pane)) = &self.detail {
                    let command = operations::view_failures_command(view, since);
                    pane.update(cx, |pane, cx| pane.set_command(command, cx));
                }
            }
        }
        cx.notify();
    }

    fn totals_block(&self, totals: &Totals) -> AnyElement {
        let s = Theme::scaled;
        let cards = totals.states.iter().map(|(state, count)| {
            let tint = operations::state_failed(state).then(Theme::warning);
            // The state is the service's own word for it.
            kit::card(state.clone(), localization::count(*count), None, tint)
        });
        let failures = totals.failures.iter().take(TOP_FAILURES).map(|group| {
            let title = localization::format(
                "kusto_studio.operations.failure_line",
                &[
                    ("operation", group.operation.clone()),
                    ("state", group.state.clone()),
                    ("count", localization::count(group.count)),
                ],
            );
            let latest = group.latest.map(|at| {
                dim(localization::format(
                    "kusto_studio.operations.failure_latest",
                    &[("time", utc(at))],
                ))
            });
            let reason = group
                .reason
                .clone()
                .unwrap_or_else(|| localization::text("kusto_studio.operations.failure_no_reason"));
            notice(Theme::warning())
                .child(row().child(heading(title)).children(latest))
                .child(div().font_family(Theme::editor_font_family()).child(reason))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .children(
                totals
                    .partial
                    .then(|| dim(localization::text("kusto_studio.operations.totals_partial"))),
            )
            .child(kit::card_row().children(cards))
            .children((!totals.failures.is_empty()).then(|| {
                heading(localization::text(
                    "kusto_studio.operations.failures_heading",
                ))
            }))
            .children(failures)
            .into_any_element()
    }

    fn result_action(&self, cx: &mut Context<Self>) -> AnyElement {
        let id = self
            .main
            .read(cx)
            .selected_text(&["OperationId"], cx)
            .filter(|id| operations::details_command(id).is_some());
        let hint = match &id {
            Some(id) => id.clone(),
            None => localization::text("kusto_studio.operations.select_hint"),
        };
        row()
            .child(
                Button::new("kusto-operation-result")
                    .small()
                    .disabled(id.is_none())
                    .label(localization::text("kusto_studio.operations.result_button"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(id) = id.clone() {
                            this.show_result(id, cx);
                        }
                    })),
            )
            .child(dim(hint))
            .into_any_element()
    }
}

impl Render for OperationsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let selected = Page::ALL
            .iter()
            .position(|page| *page == self.page)
            .unwrap_or(0);
        let tabs = TabBar::new("kusto-operations-tabs")
            .underline()
            .selected_index(selected)
            .on_click(move |index: &usize, _, cx| {
                if let Some(page) = Page::ALL.get(*index).copied() {
                    this.update(cx, |this, cx| this.open(page, cx));
                }
            })
            .children(Page::ALL.map(|page| Tab::new().label(page.label())));
        let ranges = Since::ALL.map(|since| {
            let label = localization::text(match since {
                Since::Hour => "kusto_studio.operations.range_hour",
                Since::SixHours => "kusto_studio.operations.range_six_hours",
                Since::Day => "kusto_studio.operations.range_day",
                Since::Week => "kusto_studio.operations.range_week",
                Since::TwoWeeks => "kusto_studio.operations.range_two_weeks",
                Since::Month => "kusto_studio.operations.range_month",
            });
            (since, label)
        });
        let totals = self.totals.as_ref().map(|totals| self.totals_block(totals));
        let action = (self.page == Page::Log(Log::Operations)).then(|| self.result_action(cx));
        let view_hint = (self.page == Page::ViewFailures && self.detail.is_none())
            .then(|| dim(localization::text("kusto_studio.operations.view_hint")));
        kit::page(
            "kusto-operations",
            localization::text("kusto_studio.operations.title"),
            localization::text("kusto_studio.operations.summary"),
        )
        .child(tabs)
        .child(choices(
            "kusto-operations-range",
            ranges,
            self.since,
            cx,
            Self::set_since,
        ))
        .children(totals)
        .child(self.main.clone())
        .children(action)
        .children(view_hint)
        .children(self.detail.as_ref().map(|(_, pane)| pane.clone()))
    }
}

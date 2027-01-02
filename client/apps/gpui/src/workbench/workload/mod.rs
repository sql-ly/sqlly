//! Workload: what the server spends its time on, the plans behind it, what
//! got slower, which indexes would help, and who is blocking whom.
//!
//! Nothing runs until the user asks, except that the lock view refreshes
//! while it is on screen.

mod advice;
mod locks;
mod plan;
mod slower;
mod top;
mod words;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Window, div, px};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{IndexPath, Selectable as _, Sizable as _, button::Button};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::masking::MaskingRules;
use sqlly_services::tool_read::{ReadError, ToolTable};
use sqlly_services::workload::Target;
use sqlly_services::workload::advisor::Advice;
use sqlly_services::workload::locks::Session;
use sqlly_services::workload::period::{Comparison, Span, Top};
use sqlly_services::workload::snapshot::{RankBy, Ranked};
use sqlly_services::workload::stats::StatsError;
use sqlly_services::workload::store::Store;
use tokio_util::sync::CancellationToken;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::localization;
use crate::theme::Theme;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| WorkloadView::new(ctx, window, cx)).into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Top,
    Plan,
    Slower,
    Advice,
    Locks,
}

impl Page {
    const ALL: [Self; 5] = [
        Self::Top,
        Self::Plan,
        Self::Slower,
        Self::Advice,
        Self::Locks,
    ];

    fn label(self) -> String {
        localization::text(match self {
            Self::Top => "workbench.workload.page_top",
            Self::Plan => "workbench.workload.page_plan",
            Self::Slower => "workbench.workload.page_slower",
            Self::Advice => "workbench.workload.page_advice",
            Self::Locks => "workbench.workload.page_locks",
        })
    }
}

/// A read that can also find the statistics turned off.
type Answer<T> = Result<T, StatsError>;

struct WorkloadView {
    ctx: WorkbenchContext,
    connections: Vec<ConnectionProfile>,
    connection_select: Entity<SelectState<Vec<String>>>,
    profile: Option<ConnectionProfile>,
    page: Page,
    span: Span,
    by: RankBy,
    /// Why the last action could not be done, or what came of it.
    notice: Option<String>,

    top: Load<Answer<Top>>,
    top_grid: Option<Entity<SqllyDataTable>>,
    top_work: Option<CancelOnDrop>,

    plan: plan::PlanState,

    slower: Load<Answer<Comparison>>,
    slower_grid: Option<Entity<SqllyDataTable>>,
    slower_work: Option<CancelOnDrop>,

    advice: Load<Answer<Advice>>,
    advice_grid: Option<Entity<SqllyDataTable>>,
    advice_work: Option<CancelOnDrop>,

    sessions: Load<Vec<Session>>,
    locks: locks::LockState,
}

impl WorkloadView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut connections: Vec<ConnectionProfile> = ctx
            .connections()
            .into_iter()
            .filter(|c| sqlly_services::workload::Engine::of(c.database_type).is_some())
            .collect();
        // The open tab's connection may not be saved.
        if let Some(active) = &ctx.profile
            && !connections.iter().any(|c| c.id == active.id)
        {
            connections.insert(0, active.clone());
        }
        let profile = ctx.profile.clone().or_else(|| connections.first().cloned());
        let selected = profile
            .as_ref()
            .and_then(|p| connections.iter().position(|c| c.id == p.id))
            .map(IndexPath::new);
        let names: Vec<String> = connections.iter().map(|c| c.name.clone()).collect();
        let connection_select = cx.new(|cx| SelectState::new(names, selected, window, cx));
        cx.subscribe_in(
            &connection_select,
            window,
            |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                // By position: two connections may share a name.
                let SelectEvent::Confirm(value) = event;
                let picked = value
                    .as_ref()
                    .and_then(|_| select.read(cx).selected_index(cx))
                    .and_then(|index| this.connections.get(index.row).cloned());
                if let Some(picked) = picked {
                    this.use_connection(picked, cx);
                }
            },
        )
        .detach();
        locks::keep_fresh(cx);
        Self {
            ctx,
            connections,
            connection_select,
            profile,
            page: Page::Top,
            span: Span::default(),
            by: RankBy::default(),
            notice: None,
            top: Load::Idle,
            top_grid: None,
            top_work: None,
            plan: plan::PlanState::default(),
            slower: Load::Idle,
            slower_grid: None,
            slower_work: None,
            advice: Load::Idle,
            advice_grid: None,
            advice_work: None,
            sessions: Load::Idle,
            locks: locks::LockState::default(),
        }
    }

    /// Everything on screen belongs to one connection, so a new one starts
    /// empty and work for the old one ends.
    fn use_connection(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.profile = Some(profile);
        self.notice = None;
        self.clear_periods();
        self.plan = plan::PlanState::default();
        self.sessions = Load::Idle;
        self.locks = locks::LockState::default();
        cx.notify();
    }

    fn clear_periods(&mut self) {
        self.top = Load::Idle;
        self.top_grid = None;
        self.top_work = None;
        self.slower = Load::Idle;
        self.slower_grid = None;
        self.slower_work = None;
        self.advice = Load::Idle;
        self.advice_grid = None;
        self.advice_work = None;
    }

    fn target(&self) -> Option<Target> {
        let profile = self.profile.as_ref()?;
        let rules = <MaskingRules as crate::preferences::MaskingRulesFile>::load();
        Target::new(self.ctx.services(profile).queries.clone(), profile, rules)
    }

    /// Run `work` on `target` once its sign-in works. `by_itself` when nobody
    /// asked for it just now.
    fn run_on<T, F>(
        &self,
        target: Target,
        by_itself: bool,
        cx: &mut Context<Self>,
        work: impl FnOnce(Target, CancellationToken) -> F + 'static,
        done: impl FnOnce(&mut Self, Result<T, ReadError>, &mut Context<Self>) + 'static,
    ) -> CancelOnDrop
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ReadError>> + Send + 'static,
    {
        let how = kit::How {
            by_itself,
            stop: None,
        };
        kit::run_signed_with(
            &self.ctx,
            [target.profile.clone()],
            how,
            cx,
            move |[profile], cancel| work(Target { profile, ..target }, cancel),
            done,
        )
    }

    fn store(&self) -> Option<Store> {
        self.profile.as_ref().and_then(Store::for_profile)
    }

    /// Read what the page on screen shows.
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        match self.page {
            Page::Top => self.read_top(cx),
            Page::Plan => {
                if let Some(statement) = self.plan.statement.clone() {
                    self.show_plan(statement, cx);
                }
            }
            Page::Slower => self.read_slower(cx),
            Page::Advice => self.read_advice(cx),
            Page::Locks => self.read_locks(false, cx),
        }
        cx.notify();
    }

    fn open_text(&self, title: String, text: String, cx: &mut Context<Self>) {
        if let Some(profile) = &self.profile {
            self.ctx.open_query(profile, title, text, cx);
        }
    }

    fn render_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        // Nothing to press where the page only says that it has nothing.
        let useful = self.target().is_some_and(|target| match self.page {
            Page::Top | Page::Slower => true,
            Page::Plan => self.plan.statement.is_some(),
            Page::Advice | Page::Locks => target.engine.has_indexes_and_locks(),
        });
        let periods = useful && self.page != Page::Plan && self.page != Page::Locks;
        let refresh = match self.page {
            Page::Advice => "workbench.workload.analyze",
            _ => "workbench.workload.refresh",
        };
        let spans = Span::ALL
            .into_iter()
            // "Everything" has no period before it to compare with.
            .filter(|span| self.page != Page::Slower || *span != Span::All)
            .enumerate()
            .map(|(index, span)| {
                Button::new(("workload-span", index))
                    .small()
                    .label(words::span(span))
                    .selected(self.span == span)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.span != span {
                            this.span = span;
                            this.clear_periods();
                            this.refresh(cx);
                        }
                    }))
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(6.0)))
            .child(
                div()
                    .w(px(s(240.0)))
                    .child(Select::new(&self.connection_select)),
            )
            .when(periods, |row| row.children(spans))
            .children(useful.then(|| {
                Button::new("workload-refresh")
                    .small()
                    .label(localization::text(refresh))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
            }))
            .into_any_element()
    }
}

impl Render for WorkloadView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let view = cx.entity();
        let selected = Page::ALL
            .iter()
            .position(|page| *page == self.page)
            .unwrap_or(0);
        let tabs = TabBar::new("workload-pages")
            .underline()
            .selected_index(selected)
            .on_click(move |index: &usize, _, app| {
                let Some(page) = Page::ALL.get(*index).copied() else {
                    return;
                };
                view.update(app, |this, cx| {
                    this.page = page;
                    this.notice = None;
                    // One period cannot be compared with the one before it.
                    if page == Page::Slower && this.span == Span::All {
                        this.span = Span::Week;
                        this.clear_periods();
                    }
                    cx.notify();
                });
            })
            .children(Page::ALL.map(|page| Tab::new().label(page.label())));
        let body = match &self.profile {
            None => hint("workbench.workload.no_connection"),
            Some(_) if self.target().is_none() => hint("workbench.workload.unsupported"),
            Some(_) => match self.page {
                Page::Top => self.render_top(cx),
                Page::Plan => self.render_plan(cx),
                Page::Slower => self.render_slower(cx),
                Page::Advice => self.render_advice(cx),
                Page::Locks => self.render_locks(cx),
            },
        };
        kit::page(
            "workload",
            localization::text("workbench.workload.tab_title"),
            localization::text("workbench.workload.summary"),
        )
        .child(tabs)
        .child(self.render_controls(cx))
        .children(self.notice.clone().map(|notice| {
            div()
                .p(px(s(8.0)))
                .rounded(px(s(5.0)))
                .border_1()
                .border_color(Theme::border())
                .whitespace_normal()
                .child(notice)
        }))
        .child(body)
    }
}

/// One line of help in place of content.
fn hint(key: &str) -> AnyElement {
    div()
        .whitespace_normal()
        .text_color(Theme::text_dim())
        .child(localization::text(key))
        .into_any_element()
}

/// Small lines under the content that say what the numbers leave out.
fn notes(lines: Vec<String>) -> AnyElement {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .text_size(px(Theme::font_size_ratio(0.9)))
        .text_color(Theme::text_dim())
        .children(
            lines
                .into_iter()
                .map(|line| div().w_full().whitespace_normal().child(line)),
        )
        .into_any_element()
}

/// The states every page shares; `ready` draws the rest.
fn loaded<T>(
    load: &Load<Answer<T>>,
    idle: &str,
    ready: impl FnOnce(&T) -> AnyElement,
) -> AnyElement {
    match load {
        Load::Idle => hint(idle),
        Load::Loading => kit::loading(),
        Load::Error(error) => kit::error_block(error),
        Load::Ready(Err(StatsError::ExtensionMissing)) => {
            hint("workbench.workload.extension_missing")
        }
        Load::Ready(Err(StatsError::PerformanceSchemaOff)) => {
            hint("workbench.workload.performance_schema_off")
        }
        Load::Ready(Err(StatsError::Read(error))) => kit::error_block(error),
        Load::Ready(Ok(value)) => ready(value),
    }
}

/// A grid in a box of its own height, inside the scrolling page.
fn grid_box(grid: Option<&Entity<SqllyDataTable>>) -> AnyElement {
    div()
        .w_full()
        .h(px(Theme::scaled(420.0)))
        .flex_shrink_0()
        .border_1()
        .border_color(Theme::border())
        .children(grid.cloned())
        .into_any_element()
}

fn row_of_buttons() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(6.0)))
}

/// Build a grid's rows from (heading, SQL type) and cells.
fn table(columns: &[(&str, &str)], rows: Vec<Vec<CellValue>>) -> ToolTable {
    ToolTable {
        columns: columns
            .iter()
            .map(|(key, data_type)| ResultColumn {
                name: localization::text(key),
                data_type: (*data_type).to_string(),
                nullable: true,
            })
            .collect(),
        rows,
        truncated: false,
    }
}

fn text_cell(text: Option<&str>) -> CellValue {
    text.map_or(CellValue::Null, |text| {
        CellValue::String(text.split_whitespace().collect::<Vec<_>>().join(" "))
    })
}

/// Two decimals; a figure the server does not keep stays empty.
fn number_cell(number: Option<f64>) -> CellValue {
    number.map_or(CellValue::Null, |n| {
        CellValue::F64((n * 100.0).round() / 100.0)
    })
}

/// The statement behind the grid's selected row.
fn picked<'a, T>(grid: Option<&Entity<SqllyDataTable>>, items: &'a [T], cx: &App) -> Option<&'a T> {
    items.get(crate::tool_dialog::selected_source_row(grid?, cx)?)
}

/// The text to open for a statement: the recorded run when there is one.
fn statement_text(statement: &Ranked) -> Option<String> {
    statement.sample.clone().or_else(|| statement.text.clone())
}

/// Only for errors that leave `Load` alone.
fn failure(error: &ReadError) -> String {
    match error {
        ReadError::Failed(why) => why.clone(),
        ReadError::NotARead(_) => localization::text("workbench.shared.not_a_read"),
        ReadError::EndedEarly => localization::text("workbench.shared.ended_early"),
        ReadError::Cancelled => localization::text("workbench.shared.cancelled"),
    }
}

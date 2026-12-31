//! Azure Monitor logs: addresses, time spans, cross-resource queries, the
//! classic names, rule templates and examples. Everything here is worked out
//! in SQLLY; the only command sent is the data-volume query, when its page
//! is opened. Rule templates are shown to copy and never deployed.

mod pages;
mod rules;

use gpui::prelude::*;
use gpui::{
    AnyElement, AnyView, App, ClipboardItem, Context, Div, Entity, Render, Subscription, Window,
    div, px,
};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use sqlly_core::KustoEndpoint;
use sqlly_core::kusto_monitor::{MonitorAddress, MonitorApi};
use sqlly_kusto::monitor::refs::RefKind;
use sqlly_kusto::monitor::rules::Aggregation;
use sqlly_lang::kql::dialect::KqlDialect;

use super::StudioContext;
use super::kit;
use crate::chosen_button::ChosenButton as _;
use crate::localization;
use crate::theme::Theme;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Address,
    TimeSpan,
    Across,
    Classic,
    Rules,
    Examples,
    Volume,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Span {
    None,
    Hour,
    Day,
    Week,
    Month,
    Custom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Azure(RefKind),
    Cluster,
    ResourceGraph,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    Alert,
    Summary,
    Search,
    Export,
}

/// The single-line fields, kept while the user moves between pages.
struct Fields {
    id: Entity<InputState>,
    span: Entity<InputState>,
    table: Entity<InputState>,
    cluster: Entity<InputState>,
    database: Entity<InputState>,
    scope: Entity<InputState>,
    group: Entity<InputState>,
    workspace: Entity<InputState>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    summary_table: Entity<InputState>,
    results_table: Entity<InputState>,
    destination: Entity<InputState>,
    event_hub: Entity<InputState>,
    tables: Entity<InputState>,
    start: Entity<InputState>,
    end: Entity<InputState>,
    limit: Entity<InputState>,
    threshold: Entity<InputState>,
    column: Entity<InputState>,
    window: Entity<InputState>,
    action_group: Entity<InputState>,
}

struct MonitorView {
    ctx: StudioContext,
    /// Set when the studio's own connection is an Azure Monitor one.
    connected: Option<MonitorAddress>,
    page: Page,
    fields: Fields,
    span_query: Entity<TextareaState>,
    ids: Entity<TextareaState>,
    classic: Entity<TextareaState>,
    rule_query: Entity<TextareaState>,
    app_id: bool,
    sentinel: bool,
    span: Span,
    search: bool,
    source: Source,
    rule: Rule,
    /// `None` counts rows.
    aggregation: Option<Aggregation>,
    bin: u32,
    volume: Option<Entity<kit::CommandPane>>,
    _subscriptions: Vec<Subscription>,
}

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| MonitorView::new(ctx, window, cx)).into()
}

impl MonitorView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        // The samples show a format, not a sentence, so they are the same in
        // every language.
        let mut line = |sample: &'static str, value: &'static str| {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(sample)
                    .default_value(value)
            });
            subscriptions.push(cx.observe(&input, |_, _, cx| cx.notify()));
            input
        };
        let fields = Fields {
            id: line("/subscriptions/…/resourceGroups/…/providers/…", ""),
            span: line("P2D", ""),
            table: line("AppRequests", ""),
            cluster: line("https://help.kusto.windows.net", ""),
            database: line("Samples", ""),
            scope: line(
                "/subscriptions/…/providers/Microsoft.OperationalInsights/workspaces/…",
                "",
            ),
            group: line("my-resource-group", ""),
            workspace: line("my-workspace", ""),
            name: line("my-rule", ""),
            description: line("", ""),
            summary_table: line("Hourly_CL", ""),
            results_table: line("Found_SRCH", ""),
            destination: line(
                "/subscriptions/…/providers/Microsoft.Storage/storageAccounts/…",
                "",
            ),
            event_hub: line("", ""),
            tables: line("Heartbeat, Syslog", ""),
            start: line("2026-01-01", ""),
            end: line("2026-01-02T12:00:00Z", ""),
            limit: line("1000", "1000"),
            threshold: line("0", "0"),
            column: line("AvgMs", ""),
            window: line("5", "5"),
            action_group: line(
                "/subscriptions/…/providers/microsoft.insights/actionGroups/…",
                "",
            ),
        };
        let mut area = |rows: usize| {
            let input = cx.new(|cx| TextareaState::new(window, cx).auto_grow(rows, 12));
            subscriptions.push(cx.observe(&input, |_, _, cx| cx.notify()));
            input
        };
        let (span_query, ids, classic, rule_query) = (area(4), area(3), area(5), area(4));
        let connected = KustoEndpoint::parse(&ctx.profile.server)
            .ok()
            .and_then(|endpoint| endpoint.monitor);
        Self {
            ctx,
            connected,
            page: Page::Address,
            fields,
            span_query,
            ids,
            classic,
            rule_query,
            app_id: false,
            sentinel: false,
            span: Span::Day,
            search: false,
            source: Source::Azure(RefKind::Workspace),
            rule: Rule::Alert,
            aggregation: None,
            bin: 60,
            volume: None,
            _subscriptions: subscriptions,
        }
    }

    /// The connection reads a workspace, so `Usage` is there to query.
    fn on_workspace(&self) -> bool {
        self.connected.as_ref().is_some_and(|address| {
            address.host.api != MonitorApi::ResourceGraph
                && matches!(
                    address.dialect(),
                    KqlDialect::LogAnalytics | KqlDialect::Sentinel
                )
        })
    }

    fn open(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        if page == Page::Volume && self.volume.is_none() && self.on_workspace() {
            let ctx = self.ctx.clone();
            self.volume = Some(cx.new(|cx| {
                kit::CommandPane::new(
                    ctx,
                    "kusto-monitor-volume",
                    localization::text("kusto_studio.monitor.volume_title"),
                    sqlly_kusto::monitor::volume_query(30),
                    cx,
                )
                .with_height(420.0)
            }));
        }
        cx.notify();
    }
}

fn read(input: &Entity<InputState>, cx: &App) -> String {
    input.read(cx).value().trim().to_string()
}

fn read_area(input: &Entity<TextareaState>, cx: &App) -> String {
    input.read(cx).value().to_string()
}

fn column() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(10.0)))
}

fn note(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

fn warning(text: String) -> Div {
    div().text_color(Theme::warning()).child(text)
}

fn labelled(label: String, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .max_w(px(Theme::scaled(720.0)))
        .gap(px(Theme::scaled(4.0)))
        .child(div().child(label))
        .child(control)
}

fn field(label: String, input: &Entity<InputState>) -> Div {
    labelled(label, Input::new(input).small())
}

fn area(label: String, input: &Entity<TextareaState>) -> Div {
    labelled(
        label,
        Textarea::new(input).font_family(Theme::editor_font_family()),
    )
}

/// A row of buttons of which one is chosen.
fn choices<T: Copy + PartialEq + 'static>(
    id: &'static str,
    current: T,
    options: Vec<(T, String)>,
    choose: fn(&mut MonitorView, T, &mut Context<MonitorView>),
    cx: &mut Context<MonitorView>,
) -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(Theme::scaled(6.0)))
        .children(
            options
                .into_iter()
                .enumerate()
                .map(|(i, (value, label))| {
                    Button::new((id, i))
                        .small()
                        .chosen(value == current)
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            choose(this, value, cx);
                            cx.notify();
                        }))
                })
                .collect::<Vec<_>>(),
        )
}

/// Text to take along: Copy always, and Open in a query tab when it is KQL.
fn output(
    id: &'static str,
    text: String,
    open_as: Option<String>,
    cx: &mut Context<MonitorView>,
) -> AnyElement {
    let s = Theme::scaled;
    let copied = text.clone();
    let opened = text.clone();
    div()
        .flex()
        .flex_col()
        .max_w(px(s(720.0)))
        .gap(px(s(6.0)))
        .child(
            div()
                .p(px(s(10.0)))
                .rounded(px(s(6.0)))
                .border_1()
                .border_color(Theme::border())
                .font_family(Theme::editor_font_family())
                .children(text.lines().map(|line| {
                    // An empty line would have no height.
                    let line = if line.is_empty() { " " } else { line };
                    div().child(line.to_string())
                })),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(s(6.0)))
                .children(open_as.map(|title| {
                    Button::new((id, 0usize))
                        .small()
                        .primary()
                        .label(localization::text("kusto_studio.monitor.open_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ctx.open_kql(title.clone(), opened.clone(), cx);
                        }))
                }))
                .child(
                    Button::new((id, 1usize))
                        .small()
                        .outline()
                        .label(localization::text("kusto_studio.monitor.copy_button"))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                        }),
                ),
        )
        .into_any_element()
}

impl Render for MonitorView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tabs = vec![
            (
                Page::Address,
                localization::text("kusto_studio.monitor.address_tab"),
            ),
            (
                Page::TimeSpan,
                localization::text("kusto_studio.monitor.timespan_tab"),
            ),
            (
                Page::Across,
                localization::text("kusto_studio.monitor.across_tab"),
            ),
            (
                Page::Classic,
                localization::text("kusto_studio.monitor.classic_tab"),
            ),
            (
                Page::Rules,
                localization::text("kusto_studio.monitor.rules_tab"),
            ),
            (
                Page::Examples,
                localization::text("kusto_studio.monitor.examples_tab"),
            ),
            (
                Page::Volume,
                localization::text("kusto_studio.monitor.volume_tab"),
            ),
        ];
        let tabs = choices("kusto-monitor-page", self.page, tabs, Self::open, cx);
        let body = match self.page {
            Page::Address => self.address_page(cx),
            Page::TimeSpan => self.span_page(cx),
            Page::Across => self.across_page(cx),
            Page::Classic => self.classic_page(cx),
            Page::Rules => self.rules_page(cx),
            Page::Examples => self.examples_page(cx),
            Page::Volume => self.volume_page(),
        };
        kit::page(
            "kusto-monitor",
            localization::text("kusto_studio.monitor.title"),
            localization::text("kusto_studio.monitor.summary"),
        )
        .child(tabs)
        .child(body)
    }
}

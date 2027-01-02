//! Drawing of the Monitor section.

use gpui_component::checkbox::Checkbox;
use sqlly_fabric::capacity::price::{CuPrice, PriceSource};
use sqlly_fabric::monitor::capacity_history::CapacityDay;
use sqlly_fabric::monitor::cost;
use sqlly_fabric::monitor::history::{Freshness, NO_RESULT_CACHE_HINT, RunNote};
use sqlly_fabric::monitor::kql::{self, LogQuery};
use sqlly_fabric::monitor::metrics_app::{self, Caveat};
use sqlly_fabric::monitor::regression::Cause;
use sqlly_fabric::monitor::{INSIGHTS_DELAY_MINUTES, INSIGHTS_KEEP_DAYS};

use super::super::capacity::SectionPrice;
use super::*;
use crate::dialog::Dialog;

/// Tallest a grid grows before it scrolls, in rows.
const GRID_MAX_ROWS: usize = 14;

fn tab_label(tab: Tab) -> &'static str {
    match tab {
        Tab::Live => "fabric_studio.monitor.tabs.live",
        Tab::History => "fabric_studio.monitor.tabs.history",
        Tab::Top => "fabric_studio.monitor.tabs.top",
        Tab::Regressions => "fabric_studio.monitor.tabs.regressions",
        Tab::Pools => "fabric_studio.monitor.tabs.pools",
        Tab::Timeline => "fabric_studio.monitor.tabs.timeline",
        Tab::Logs => "fabric_studio.monitor.tabs.logs",
        Tab::Capacity => "fabric_studio.monitor.tabs.capacity",
    }
}

fn caveat_key(caveat: Caveat) -> &'static str {
    match caveat {
        Caveat::Delay => "fabric_studio.monitor.capacity.caveat_delay",
        Caveat::ShortHistory => "fabric_studio.monitor.capacity.caveat_history",
        Caveat::MovedItems => "fabric_studio.monitor.capacity.caveat_moved",
        Caveat::NamesRefreshDaily => "fabric_studio.monitor.capacity.caveat_names",
        Caveat::NoQueryId => "fabric_studio.monitor.capacity.caveat_query_id",
        Caveat::ModelNotForOtherTools => "fabric_studio.monitor.capacity.caveat_model",
    }
}

fn note_key(note: RunNote) -> &'static str {
    match note {
        RunNote::FromResultCache => "fabric_studio.monitor.history.note_cache_hit",
        RunNote::FilledResultCache => "fabric_studio.monitor.history.note_cache_filled",
        RunNote::ColdRead => "fabric_studio.monitor.history.note_cold",
        RunNote::WarmRead => "fabric_studio.monitor.history.note_warm",
    }
}

fn cause_key(cause: Cause) -> &'static str {
    match cause {
        Cause::MoreWork => "fabric_studio.monitor.regressions.cause_work",
        Cause::Waiting => "fabric_studio.monitor.regressions.cause_waiting",
        Cause::Unknown => "fabric_studio.monitor.regressions.cause_unknown",
    }
}

fn log_title_key(query: &LogQuery) -> String {
    format!("fabric_studio.monitor.logs.query.{}", query.id)
}

enum MonitorPrice {
    Typed(CuPrice),
    Capacity(SectionPrice),
    /// The field holds something that is no price.
    Invalid,
    Unknown,
}

impl MonitorPrice {
    fn price(&self) -> Option<&CuPrice> {
        match self {
            Self::Typed(price) => Some(price),
            Self::Capacity(found) => Some(&found.price),
            Self::Invalid | Self::Unknown => None,
        }
    }
}

/// A price typed as `0.18` or `0,18`.
fn parse_price(text: &str) -> Option<f64> {
    text.trim()
        .replace(',', ".")
        .parse::<f64>()
        .ok()
        .filter(|p| p.is_finite() && *p > 0.0)
}

fn text_cell(text: impl Into<String>) -> CellValue {
    CellValue::String(text.into())
}

fn optional_cell(text: Option<&str>) -> CellValue {
    text.map_or(CellValue::Null, text_cell)
}

fn query_cell(query: Option<&QueryText>) -> CellValue {
    query.map_or(CellValue::Null, |q| text_cell(q.shown()))
}

fn rounded(value: f64, places: i32) -> f64 {
    let unit = 10_f64.powi(places);
    (value * unit).round() / unit
}

/// A grid whose headers are message keys; `true` marks a number column.
fn table(headers: &[(&str, bool)], rows: Vec<Vec<CellValue>>) -> ToolQuerySet {
    ToolQuerySet {
        columns: headers
            .iter()
            .map(|(key, numeric)| result_column(&t(key), *numeric))
            .collect(),
        rows,
    }
}

/// `set` with the columns hidden by the user's masking rules blanked out,
/// as in the results grid.
fn masked(set: &ToolQuerySet) -> ToolQuerySet {
    let (rules, overrides) = masking();
    set.masked_for_display(&hidden_columns(&set.columns, &rules, &overrides))
}

fn masking() -> (
    crate::masking_rules::MaskingRules,
    sqlly_core::MaskingOverrides,
) {
    (
        <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load(),
        crate::connection::ConnectionStore::global().masking_of_any(),
    )
}

/// The names the reads give the `command` column of Query Insights.
const TEXT_ALIASES: [&str; 3] = ["query_text", "sample_command", "last_run_command"];

/// The masked columns of a listing. A rule that hides `command` hides query
/// text under its other names too.
fn hidden_columns(
    columns: &[ResultColumn],
    rules: &crate::masking_rules::MaskingRules,
    overrides: &sqlly_core::MaskingOverrides,
) -> Vec<usize> {
    let by_name = |columns: &[ResultColumn]| {
        crate::tool_dialog::masked_column_indices(
            Some(sqlly_core::DatabaseType::SqlServer),
            columns,
            rules,
            overrides,
            &[],
        )
    };
    let mut hidden = by_name(columns);
    if !by_name(&[result_column("command", false)]).is_empty() {
        hidden.extend(
            columns
                .iter()
                .enumerate()
                .filter(|(_, c)| TEXT_ALIASES.iter().any(|a| c.name.eq_ignore_ascii_case(a)))
                .map(|(i, _)| i),
        );
    }
    hidden
}

/// `set` with a mark on query text that was cut.
fn with_cut_marks(mut set: ToolQuerySet) -> ToolQuerySet {
    for row in &mut set.rows {
        for (cell, column) in row.iter_mut().zip(&set.columns) {
            let shown = match cell {
                CellValue::String(text) => query_text::marked(&column.name, text),
                _ => None,
            };
            if let Some(shown) = shown {
                *cell = CellValue::String(shown);
            }
        }
    }
    set
}

/// The SQL for a new tab. Cut SQL says so on top.
fn sql_to_open(query: &QueryText) -> String {
    if !query.cut {
        return query.text.clone();
    }
    let count = query.text.chars().count().to_string();
    format!(
        "-- {}\n{}",
        tf(
            "fabric_studio.monitor.history.text_cut",
            &[("count", count.as_str())],
        ),
        query.text
    )
}

/// The start of a query for the stop dialog.
fn excerpt(query: &QueryText) -> String {
    let text: String = query.text.chars().take(600).collect();
    let cut = query.cut || text.len() < query.text.len();
    QueryText { text, cut }.shown()
}

/// Whether the user's masking rules hide a query text column.
pub(super) fn masks_command() -> bool {
    let (rules, overrides) = masking();
    !hidden_columns(&[result_column("command", false)], &rules, &overrides).is_empty()
}

impl FabricStudioView {
    pub(in crate::fabric_studio::panels) fn render_monitor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_monitor(cx);
        self.derive_monitor();
        let tab = self.panels.monitor.tab;
        let this = cx.entity();
        let header = self
            .section_header(Section::Monitor, cx)
            .child(segmented_control(
                "fabric-monitor-tab",
                [
                    Tab::Live,
                    Tab::History,
                    Tab::Top,
                    Tab::Regressions,
                    Tab::Pools,
                    Tab::Timeline,
                    Tab::Logs,
                    Tab::Capacity,
                ]
                .map(|tab| (tab, t(tab_label(tab)))),
                tab,
                move |tab, _, app| {
                    this.update(app, |this, cx| {
                        this.panels.monitor.tab = tab;
                        cx.notify();
                    })
                },
            ));
        if self.state.inventory.ready().is_none() {
            return div()
                .size_full()
                .flex()
                .flex_col()
                .child(header)
                .child(self.render_not_loaded(cx))
                .into_any_element();
        }
        let body = match tab {
            Tab::Live => self.monitor_live(cx),
            Tab::History => self.monitor_history(cx),
            Tab::Top => self.monitor_top(cx),
            Tab::Regressions => self.monitor_regressions(cx),
            Tab::Pools => self.monitor_pools(cx),
            Tab::Timeline => self.monitor_timeline(cx),
            Tab::Logs => self.monitor_logs(cx),
            Tab::Capacity => self.monitor_capacity(cx),
        };
        let confirm = self.monitor_confirm(window, cx);
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(self.monitor_controls(cx))
            .child(
                div()
                    .id("fabric-monitor-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body.pb(s(16.0))),
            )
            .children(confirm)
            .into_any_element()
    }

    /// Item, time range and the button that reads.
    fn monitor_controls(&self, cx: &mut Context<Self>) -> Div {
        let m = &self.panels.monitor;
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .py(s(8.0));
        row = match self.state.selected_item() {
            Some(item) => row.child(self.item_scope(item)),
            None => row.child(
                div()
                    .w(s(260.0))
                    .child(Select::new(&self.item_picker).small().menu_width(s(360.0))),
            ),
        };
        let ranged = matches!(
            (m.tab, m.top),
            (
                Tab::History | Tab::Pools | Tab::Timeline | Tab::Logs | Tab::Capacity,
                _
            ) | (Tab::Top, Top::Cpu)
        );
        if ranged {
            let this = cx.entity();
            row = row.child(segmented_control(
                "fabric-monitor-hours",
                [
                    (24, t("fabric_studio.monitor.range_day")),
                    (168, t("fabric_studio.monitor.range_week")),
                    (720, t("fabric_studio.monitor.range_month")),
                ],
                m.hours,
                move |hours, _, app| {
                    this.update(app, |this, cx| {
                        let m = &mut this.panels.monitor;
                        if m.hours != hours {
                            m.hours = hours;
                            // Those answers were for the other range.
                            for read in [Read::History, Read::TopCpu, Read::Pools, Read::Capacity] {
                                m.answers.remove(&read);
                                m.asked.retain(|_, asked| asked.read != read);
                            }
                            m.history = Rc::default();
                            m.capacity.clear();
                            m.hour = None;
                            m.rev += 1;
                        }
                        cx.notify();
                    })
                },
            ));
        }
        let reads = self.monitor_reads();
        if !reads.is_empty() && !self.state.is_sample() {
            let loading = reads
                .iter()
                .any(|r| matches!(m.answers.get(r), Some(Answer::Loading)));
            let loaded = reads.iter().any(|r| m.ready(*r).is_some());
            let no_table =
                m.tab == Tab::Capacity && self.monitor_sql(Read::Capacity, false, cx).is_none();
            row = row.child(div().flex_1()).child(primary_button(
                Button::new("fabric-monitor-load")
                    .small()
                    .label(t(if loading {
                        "fabric_studio.monitor.loading"
                    } else if loaded {
                        "fabric_studio.monitor.reload"
                    } else {
                        "fabric_studio.monitor.load"
                    }))
                    .tooltip(t("fabric_studio.monitor.load_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.reload_monitor(cx))),
                loading || no_table,
            ));
        }
        row
    }

    fn monitor_column(&self) -> Div {
        div().w_full().flex().flex_col().gap(s(8.0))
    }

    fn monitor_line(&self, text: String) -> Div {
        div()
            .px(s(16.0))
            .text_color(Theme::text_dim())
            .whitespace_normal()
            .child(text)
    }

    fn monitor_warning(&self, text: String) -> Div {
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(s(6.0))
            .px(s(16.0))
            .child(
                div()
                    .flex_none()
                    .child(Icon::new(IconName::TriangleAlert).text_color(Theme::warning())),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .whitespace_normal()
                    .text_color(Theme::text())
                    .child(text),
            )
    }

    fn monitor_heading(&self, key: &'static str) -> Div {
        div()
            .px(s(16.0))
            .pt(s(8.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(Theme::text())
            .child(t(key))
    }

    fn monitor_buttons(&self, buttons: Vec<Button>) -> Div {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(s(8.0))
            .px(s(16.0))
            .children(buttons)
    }

    /// Why `read` has no rows to show yet; `None` when it has.
    fn monitor_state(&self, read: Read) -> Option<Div> {
        let m = &self.panels.monitor;
        let col = self.monitor_column();
        if self.state.selected_item().is_none() {
            return Some(col.child(self.render_pane_empty(
                t("fabric_studio.monitor.pick_title"),
                t("fabric_studio.monitor.pick_body"),
            )));
        }
        if !self.monitor_reads().contains(&read) {
            let database = self
                .state
                .selected_item()
                .is_some_and(|i| i.item_type == ItemType::SqlDatabase);
            return Some(col.child(self.render_pane_empty(
                t("fabric_studio.monitor.not_here_title"),
                t(if read == Read::Capacity {
                    "fabric_studio.monitor.capacity.pick_body"
                } else if database {
                    "fabric_studio.monitor.not_here_database"
                } else {
                    "fabric_studio.monitor.not_here_body"
                }),
            )));
        }
        let (title, body) = match m.answers.get(&read) {
            Some(Answer::Ready { .. }) => return None,
            Some(Answer::Loading) => (
                t("fabric_studio.monitor.loading"),
                t("fabric_studio.monitor.loading_body"),
            ),
            None => (
                t("fabric_studio.monitor.not_loaded_title"),
                t("fabric_studio.monitor.not_loaded_body"),
            ),
            Some(Answer::Failed(message)) => {
                let key = match classify_error(message) {
                    ReadProblem::Forbidden => "fabric_studio.monitor.error_forbidden",
                    ReadProblem::Throttled => "fabric_studio.monitor.error_throttled",
                    ReadProblem::MissingObject | ReadProblem::MissingColumn => {
                        "fabric_studio.monitor.error_missing"
                    }
                    ReadProblem::Other => "fabric_studio.monitor.error_other",
                };
                (t(key), message.clone())
            }
        };
        Some(col.child(self.render_pane_empty(title, body)))
    }

    /// The grid kept for `slot`, built again when its data, the language or
    /// `extra` changed. `None` when there are no rows.
    fn monitor_grid(
        &mut self,
        slot: &'static str,
        extra: String,
        build: impl FnOnce(&Self) -> ToolQuerySet,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let kept = self.panels.monitor.grids.entry(slot).or_default().clone();
        let signature = (
            self.panels.monitor.rev,
            crate::localization::chrome_revision(),
            extra,
        );
        let mut built = None;
        let grid = kept.get_or_build(signature, || {
            let set = build(self);
            if set.rows.is_empty() {
                return None;
            }
            // Prices come with up to six decimals.
            let grid = crate::tool_dialog::figures_grid(&set.columns, &set.rows, 6, cx)?;
            built = Some(grid.clone());
            Some(grid)
        })?;
        if let Some(grid) = built {
            // The buttons and notes below a grid follow its selection.
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |_, _, cx| cx.notify()).detach();
        }
        let rows = grid
            .read(cx)
            .state
            .read(cx)
            .display_row_count()
            .min(GRID_MAX_ROWS)
            + 1;
        let height = (rows as f32) * Theme::row_height() * 1.35 + Theme::scaled(12.0);
        Some(
            div()
                .mx(s(16.0))
                .h(px(height))
                .border_1()
                .border_color(Theme::border())
                .rounded(s(4.0))
                .overflow_hidden()
                .child(grid),
        )
    }

    fn monitor_selected(&self, slot: &str, cx: &App) -> Option<usize> {
        let grid = self.panels.monitor.grids.get(slot)?.grid()?;
        crate::tool_dialog::selected_source_row(&grid, cx)
    }

    /// The rows of `read` as Fabric named them, after the masking rules.
    fn monitor_answer(&self, read: Read) -> ToolQuerySet {
        self.panels
            .monitor
            .ready(read)
            // An empty answer is asked for on every frame; skip the rules.
            .filter(|(set, _, _)| !set.rows.is_empty())
            .map(|(set, _, _)| with_cut_marks(masked(set)))
            .unwrap_or_default()
    }

    /// The typed price, or the Capacity section's while the field is empty.
    /// Text that is no price gives none: it must not price in silence.
    fn monitor_price(&self, cx: &App) -> MonitorPrice {
        let m = &self.panels.monitor;
        let typed = m.price.read(cx).value();
        if typed.trim().is_empty() {
            return m
                .item
                .as_ref()
                .and_then(|item| self.workspace_price(&item.workspace_id, cx))
                .map_or(MonitorPrice::Unknown, MonitorPrice::Capacity);
        }
        match parse_price(typed.as_ref()) {
            Some(per_cu_hour) => MonitorPrice::Typed(CuPrice {
                per_cu_hour,
                currency: m.currency.read(cx).value().trim().to_uppercase(),
                region: String::new(),
                source: PriceSource::Entered,
            }),
            None => MonitorPrice::Invalid,
        }
    }

    fn monitor_price_row(&self) -> Div {
        let m = &self.panels.monitor;
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.monitor.cost.price_label")),
            )
            .child(div().w(s(90.0)).child(Input::new(&m.price).small()))
            .child(div().w(s(70.0)).child(Input::new(&m.currency).small()))
    }

    /// The total of the listed queries, and what the figure is.
    fn monitor_cost_lines(&self, cx: &App) -> Vec<Div> {
        let sum = cost::total(self.panels.monitor.history.iter());
        let units = format!("{:.1}", sum.cu_seconds);
        let count = sum.estimated.to_string();
        let found = self.monitor_price(cx);
        let mut out = vec![match found.price() {
            Some(price) => self.monitor_line(tf(
                if matches!(found, MonitorPrice::Typed(_)) {
                    "fabric_studio.monitor.cost.total_priced"
                } else {
                    "fabric_studio.monitor.cost.total_capacity_price"
                },
                &[
                    ("units", units.as_str()),
                    ("count", count.as_str()),
                    (
                        "amount",
                        format!("{:.4}", price.amount_for_cu_seconds(sum.cu_seconds)).as_str(),
                    ),
                    ("currency", price.currency.as_str()),
                    ("price", price.per_cu_hour.to_string().as_str()),
                ],
            )),
            None => self.monitor_line(tf(
                "fabric_studio.monitor.cost.total",
                &[("units", units.as_str()), ("count", count.as_str())],
            )),
        }];
        match &found {
            MonitorPrice::Capacity(p) => {
                out.extend(p.source.iter().map(|text| self.monitor_line(text.clone())));
            }
            MonitorPrice::Unknown => {
                out.push(self.monitor_line(t("fabric_studio.capacity.price_unknown_here")));
            }
            MonitorPrice::Typed(_) | MonitorPrice::Invalid => {}
        }
        if sum.left_out > 0 {
            out.push(self.monitor_line(tf(
                "fabric_studio.monitor.cost.left_out",
                &[("count", sum.left_out.to_string().as_str())],
            )));
        }
        out.push(self.monitor_line(t("fabric_studio.monitor.cost.explain")));
        out
    }

    /// How old the listing is, and what may be missing from it.
    fn monitor_freshness(&self) -> Vec<Div> {
        let m = &self.panels.monitor;
        let Some((_, rows, at)) = m.ready(Read::History) else {
            return Vec::new();
        };
        let delay = INSIGHTS_DELAY_MINUTES.to_string();
        let mut out = vec![match history::freshness(&m.history, at) {
            Freshness::Newest { at, minutes } => self.monitor_line(tf(
                "fabric_studio.monitor.history.newest",
                &[
                    ("time", utc(at).as_str()),
                    ("minutes", minutes.to_string().as_str()),
                    ("delay", delay.as_str()),
                    ("days", INSIGHTS_KEEP_DAYS.to_string().as_str()),
                ],
            )),
            Freshness::Nothing => self.monitor_line(tf(
                "fabric_studio.monitor.history.nothing",
                &[("delay", delay.as_str())],
            )),
        }];
        if rows.rows.len() >= HISTORY_LIMIT as usize {
            out.push(self.monitor_warning(tf(
                "fabric_studio.monitor.history.cut_off",
                &[("count", HISTORY_LIMIT.to_string().as_str())],
            )));
        }
        if !rows.rows.is_empty() && !rows.has("is_accelerated") {
            out.push(self.monitor_line(t("fabric_studio.monitor.cost.no_acceleration_column")));
        }
        out
    }

    fn monitor_live(&mut self, cx: &mut Context<Self>) -> Div {
        if let Some(state) = self.monitor_state(Read::Sessions) {
            return state;
        }
        let mut col = self.monitor_column();
        let visibility = self.panels.monitor.visibility();
        col = match visibility {
            Some(Visibility::AllSessions) => {
                col.child(self.monitor_line(t("fabric_studio.monitor.live.sees_all")))
            }
            Some(Visibility::OwnOnly) => {
                col.child(self.monitor_warning(t("fabric_studio.monitor.live.sees_own")))
            }
            Some(Visibility::Unknown) => {
                col.child(self.monitor_warning(t("fabric_studio.monitor.live.sees_unknown")))
            }
            None => col.child(self.monitor_line(t("fabric_studio.monitor.live.checking"))),
        };
        if let Some((_, _, at)) = self.panels.monitor.ready(Read::Sessions) {
            col = col.child(self.monitor_line(tf(
                "fabric_studio.monitor.read_at",
                &[("time", utc(at).as_str())],
            )));
        }
        let Some(grid) = self.monitor_grid(
            "live",
            String::new(),
            |this| this.monitor_answer(Read::Sessions),
            cx,
        ) else {
            return col.child(self.render_pane_empty(
                t("fabric_studio.monitor.live.empty_title"),
                t(if visibility == Some(Visibility::AllSessions) {
                    "fabric_studio.monitor.live.empty_all"
                } else {
                    "fabric_studio.monitor.live.empty_own"
                }),
            ));
        };
        let selected = self.monitor_selected("live", cx);
        let reason = if self.state.is_sample() {
            Some("fabric_studio.monitor.sample_reason")
        } else if visibility != Some(Visibility::AllSessions) {
            Some("fabric_studio.monitor.live.stop_admin_only")
        } else if selected.is_none() {
            Some("fabric_studio.monitor.select_row")
        } else {
            None
        };
        let mut stop = Button::new("fabric-monitor-stop")
            .small()
            .label(t("fabric_studio.monitor.live.stop"))
            .disabled(reason.is_some())
            .on_click(cx.listener(move |this, _, window, cx| {
                if let Some(row) = selected {
                    this.ask_stop(row, window, cx);
                }
            }));
        if let Some(reason) = reason {
            stop = stop.tooltip(t(reason));
        }
        col.child(grid)
            .child(self.monitor_buttons(vec![stop]))
            .child(self.monitor_line(t("fabric_studio.monitor.live.explain")))
    }

    /// History columns plus the estimate, in the order of the rows.
    fn monitor_history_set(&self, price: Option<&CuPrice>) -> ToolQuerySet {
        let mut set = self.monitor_answer(Read::History);
        set.columns.push(result_column(
            &t("fabric_studio.monitor.cost.col_units"),
            true,
        ));
        if let Some(price) = price {
            set.columns.push(result_column(
                &tf(
                    "fabric_studio.monitor.cost.col_amount",
                    &[("currency", price.currency.as_str())],
                ),
                true,
            ));
        }
        for (cells, row) in set.rows.iter_mut().zip(self.panels.monitor.history.iter()) {
            let units = row.cu_seconds().ok();
            cells.push(units.map_or(CellValue::Null, |u| CellValue::F64(rounded(u, 3))));
            if let Some(price) = price {
                cells.push(units.map_or(CellValue::Null, |u| {
                    CellValue::F64(rounded(price.amount_for_cu_seconds(u), 6))
                }));
            }
        }
        set
    }

    fn monitor_history(&mut self, cx: &mut Context<Self>) -> Div {
        if let Some(state) = self.monitor_state(Read::History) {
            return state;
        }
        let found = self.monitor_price(cx);
        let price = found.price();
        let extra = price
            .map(|p| format!("{} {}", p.per_cu_hour, p.currency))
            .unwrap_or_default();
        let mut col = self.monitor_column().children(self.monitor_freshness());
        let Some(grid) =
            self.monitor_grid("history", extra, |this| this.monitor_history_set(price), cx)
        else {
            return col;
        };
        let cache = history::cache_summary(&self.panels.monitor.history);
        col = col
            .child(self.monitor_price_row())
            .children(self.monitor_cost_lines(cx))
            .child(self.monitor_line(tf(
                "fabric_studio.monitor.history.cache",
                &[
                    ("hits", cache.hits.to_string().as_str()),
                    ("filled", cache.filled.to_string().as_str()),
                    (
                        "other",
                        (cache.not_used + cache.unknown).to_string().as_str(),
                    ),
                ],
            )))
            .child(grid);
        let row = self
            .monitor_selected("history", cx)
            .and_then(|i| self.panels.monitor.history.get(i).cloned());
        match row {
            Some(row) => {
                let notes = history::run_notes(&row);
                if notes.is_empty() {
                    col = col
                        .child(self.monitor_line(t("fabric_studio.monitor.history.note_nothing")));
                }
                for note in notes {
                    col = col.child(self.monitor_line(t(note_key(note))));
                }
                if let Err(reason) = row.cu_seconds() {
                    col = col.child(self.monitor_line(t(match reason {
                        cost::NoEstimate::NoCpu => "fabric_studio.monitor.cost.none_no_cpu",
                        cost::NoEstimate::AccelerationUnknown => {
                            "fabric_studio.monitor.cost.none_acceleration"
                        }
                    })));
                }
                col = col.child(self.monitor_query_buttons(row.command, cx));
            }
            None => col = col.child(self.monitor_line(t("fabric_studio.monitor.select_row"))),
        }
        col
    }

    /// Open a past query in a connected tab, where its plan can be shown,
    /// and copy the hint that keeps it out of the result cache.
    fn monitor_query_buttons(&self, command: Option<QueryText>, cx: &mut Context<Self>) -> Div {
        let item = self.panels.monitor.item.clone();
        let hidden = self.panels.monitor.derived.hide_text;
        let reason = if self.state.is_sample() {
            Some("fabric_studio.monitor.sample_reason")
        } else if command.is_none() || hidden {
            Some("fabric_studio.monitor.history.no_text")
        } else {
            None
        };
        let mut open = Button::new("fabric-monitor-open-query")
            .small()
            .label(t("fabric_studio.monitor.history.open"))
            .disabled(reason.is_some())
            .on_click(cx.listener(move |this, _, _, cx| {
                let (Some(item), Some(command)) = (item.clone(), command.clone()) else {
                    return;
                };
                let sql = sql_to_open(&command);
                this.endpoint_action(item, EndpointAction::OpenSql(sql), cx);
            }));
        if let Some(reason) = reason {
            open = open.tooltip(t(reason));
        }
        let hint = Button::new("fabric-monitor-copy-hint")
            .small()
            .label(t("fabric_studio.monitor.history.copy_hint"))
            .tooltip(t("fabric_studio.monitor.history.copy_hint_tooltip"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.copy(
                    NO_RESULT_CACHE_HINT.to_string(),
                    "fabric_studio.monitor.copied",
                    cx,
                )
            }));
        div()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .child(self.monitor_buttons(vec![open, hint]))
            .child(self.monitor_line(t("fabric_studio.monitor.history.plan_note")))
    }

    fn monitor_top(&mut self, cx: &mut Context<Self>) -> Div {
        let top = self.panels.monitor.top;
        let read = match top {
            Top::Cpu => Read::TopCpu,
            Top::LongRunning => Read::LongRunning,
            Top::Frequent => Read::Frequent,
        };
        let this = cx.entity();
        let mut col = self
            .monitor_column()
            .child(div().px(s(16.0)).child(segmented_control(
                "fabric-monitor-top",
                [
                    (Top::Cpu, t("fabric_studio.monitor.top.cpu")),
                    (
                        Top::LongRunning,
                        t("fabric_studio.monitor.top.long_running"),
                    ),
                    (Top::Frequent, t("fabric_studio.monitor.top.frequent")),
                ],
                top,
                move |top, _, app| {
                    this.update(app, |this, cx| {
                        this.panels.monitor.top = top;
                        cx.notify();
                    })
                },
            )));
        if let Some(state) = self.monitor_state(read) {
            return col.child(state);
        }
        col = col.child(self.monitor_line(t(match top {
            Top::Cpu => "fabric_studio.monitor.top.cpu_note",
            _ => "fabric_studio.monitor.top.shapes_note",
        })));
        let slot = match top {
            Top::Cpu => "top_cpu",
            Top::LongRunning => "top_long",
            Top::Frequent => "top_frequent",
        };
        match self.monitor_grid(slot, String::new(), |this| this.monitor_answer(read), cx) {
            Some(grid) => col.child(grid),
            None => col.child(self.monitor_line(tf(
                "fabric_studio.monitor.history.nothing",
                &[("delay", INSIGHTS_DELAY_MINUTES.to_string().as_str())],
            ))),
        }
    }

    fn monitor_regressions(&mut self, cx: &mut Context<Self>) -> Div {
        let database = self
            .state
            .selected_item()
            .is_some_and(|i| i.item_type == ItemType::SqlDatabase);
        let col = if database {
            self.monitor_plans(cx)
        } else {
            self.monitor_slower(cx)
        };
        if database || self.state.selected_item().is_none() {
            return col;
        }
        col.child(self.monitor_kept(cx))
    }

    fn monitor_slower(&mut self, cx: &mut Context<Self>) -> Div {
        if let Some(state) = self.monitor_state(Read::Regressions) {
            return state;
        }
        let derived = self.panels.monitor.derived.clone();
        let report = &derived.slower;
        let mut col = self
            .monitor_column()
            .child(self.monitor_line(t("fabric_studio.monitor.regressions.explain")))
            .child(self.monitor_line(tf(
                "fabric_studio.monitor.regressions.summary",
                &[
                    ("compared", report.compared.to_string().as_str()),
                    ("slower", report.slower.len().to_string().as_str()),
                    ("skipped", report.too_few_runs.to_string().as_str()),
                    ("runs", regression::MIN_RUNS.to_string().as_str()),
                ],
            )));
        if report.cut_off {
            col = col.child(self.monitor_warning(t("fabric_studio.monitor.regressions.cut_off")));
        }
        let commands: Vec<Option<QueryText>> =
            report.slower.iter().map(|s| s.command.clone()).collect();
        let grid = self.monitor_grid(
            "slower",
            String::new(),
            move |this| {
                let hidden = this.panels.monitor.derived.hide_text;
                let rows = report
                    .slower
                    .iter()
                    .map(|s| {
                        vec![
                            text_cell(&s.query_hash),
                            CellValue::F64(rounded(s.ratio(), 1)),
                            CellValue::F64(rounded(s.baseline_ms, 0)),
                            CellValue::F64(rounded(s.recent_ms, 0)),
                            CellValue::I64(s.baseline_runs as i64),
                            CellValue::I64(s.recent_runs as i64),
                            text_cell(t(cause_key(s.cause))),
                            query_cell(s.command.as_ref().filter(|_| !hidden)),
                        ]
                    })
                    .collect();
                table(
                    &[
                        ("fabric_studio.monitor.regressions.col_query", false),
                        ("fabric_studio.monitor.regressions.col_times", true),
                        ("fabric_studio.monitor.regressions.col_before", true),
                        ("fabric_studio.monitor.regressions.col_recent", true),
                        ("fabric_studio.monitor.regressions.col_runs_before", true),
                        ("fabric_studio.monitor.regressions.col_runs_recent", true),
                        ("fabric_studio.monitor.regressions.col_cause", false),
                        ("fabric_studio.monitor.regressions.col_text", false),
                    ],
                    rows,
                )
            },
            cx,
        );
        if let Some(grid) = grid {
            col = col.child(grid);
            if let Some(command) = self
                .monitor_selected("slower", cx)
                .and_then(|i| commands.get(i).cloned())
            {
                col = col.child(self.monitor_query_buttons(command, cx));
            }
        }
        col
    }

    fn monitor_plans(&mut self, cx: &mut Context<Self>) -> Div {
        if let Some(state) = self.monitor_state(Read::Plans) {
            return state;
        }
        let derived = self.panels.monitor.derived.clone();
        let report = &derived.plans;
        let col = self
            .monitor_column()
            .child(self.monitor_line(t("fabric_studio.monitor.regressions.plans_explain")))
            .child(self.monitor_line(tf(
                "fabric_studio.monitor.regressions.summary",
                &[
                    ("compared", report.compared.to_string().as_str()),
                    ("slower", report.slower.len().to_string().as_str()),
                    ("skipped", report.too_few_runs.to_string().as_str()),
                    ("runs", plan_store::MIN_RUNS.to_string().as_str()),
                ],
            )))
            .children(
                report
                    .cut_off
                    .then(|| self.monitor_warning(t("fabric_studio.monitor.regressions.cut_off"))),
            );
        let commands: Vec<Option<QueryText>> =
            report.slower.iter().map(|s| s.command.clone()).collect();
        let grid = self.monitor_grid(
            "plans",
            String::new(),
            move |this| {
                let hidden = this.panels.monitor.derived.hide_text;
                let rows = report
                    .slower
                    .iter()
                    .map(|r| {
                        vec![
                            CellValue::I64(r.query_id),
                            CellValue::I64(r.better.plan_id),
                            CellValue::F64(rounded(r.better.avg_ms, 1)),
                            CellValue::I64(r.current.plan_id),
                            CellValue::F64(rounded(r.current.avg_ms, 1)),
                            text_cell(utc(r.current.last_run)),
                            query_cell(r.command.as_ref().filter(|_| !hidden)),
                        ]
                    })
                    .collect();
                table(
                    &[
                        ("fabric_studio.monitor.regressions.col_query", true),
                        ("fabric_studio.monitor.regressions.col_better_plan", true),
                        ("fabric_studio.monitor.regressions.col_before", true),
                        ("fabric_studio.monitor.regressions.col_current_plan", true),
                        ("fabric_studio.monitor.regressions.col_recent", true),
                        ("fabric_studio.monitor.regressions.col_last_run", false),
                        ("fabric_studio.monitor.regressions.col_text", false),
                    ],
                    rows,
                )
            },
            cx,
        );
        let Some(grid) = grid else {
            return col;
        };
        let command = self
            .monitor_selected("plans", cx)
            .and_then(|i| commands.get(i).cloned());
        let col = col.child(grid);
        match command {
            Some(command) => col.child(self.monitor_query_buttons(command, cx)),
            None => col,
        }
    }

    /// Daily figures kept on this computer.
    fn monitor_kept(&mut self, cx: &mut Context<Self>) -> Div {
        let mut col = self
            .monitor_column()
            .child(self.monitor_heading("fabric_studio.monitor.kept.title"))
            .child(self.monitor_line(t("fabric_studio.monitor.kept.explain")));
        if self.state.is_sample() {
            return col.child(self.monitor_line(t("fabric_studio.monitor.sample_reason")));
        }
        let m = &self.panels.monitor;
        let Some(archive) = m.archive() else {
            return col.child(self.monitor_line(t(match m.kept {
                Kept::Unavailable => "fabric_studio.monitor.kept.unavailable",
                _ => "fabric_studio.monitor.loading",
            })));
        };
        let keep_text = archive.keep_text;
        let has_any = !archive.queries.is_empty() || !archive.capacity.is_empty();
        let days = m.item.as_ref().and_then(|item| archive.kept_days(item));
        let derived = m.derived.clone();
        let slower = &derived.long_term;
        let reading = matches!(m.answers.get(&Read::Days), Some(Answer::Loading));
        let failed = match m.answers.get(&Read::Days) {
            Some(Answer::Failed(message)) => Some(message.clone()),
            _ => None,
        };
        col = col.child(self.monitor_line(match days {
            Some((count, first, last)) => tf(
                "fabric_studio.monitor.kept.days",
                &[
                    ("count", count.to_string().as_str()),
                    ("first", first.to_string().as_str()),
                    ("last", last.to_string().as_str()),
                ],
            ),
            None => t("fabric_studio.monitor.kept.none"),
        }));
        if let Some(message) = failed {
            col = col.child(self.monitor_warning(message));
        }
        col = self.monitor_keep_failure(col);
        let this = cx.entity();
        let text_box = Checkbox::new("fabric-monitor-keep-text")
            .checked(keep_text)
            .label(t("fabric_studio.monitor.kept.text_toggle"))
            .on_click(move |checked: &bool, _, app| {
                let checked = *checked;
                this.update(app, |this, cx| {
                    if let Kept::Ready(archive) = &mut this.panels.monitor.kept {
                        archive.set_keep_text(checked);
                        this.panels.monitor.rev += 1;
                        this.save_kept(cx);
                        cx.notify();
                    }
                })
            });
        col = col
            .child(div().px(s(16.0)).child(text_box))
            .child(self.monitor_line(t("fabric_studio.monitor.kept.text_note")))
            .child(self.monitor_buttons(vec![
                    Button::new("fabric-monitor-keep")
                        .small()
                        .label(t("fabric_studio.monitor.kept.keep"))
                        .disabled(reading)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.ask_monitor(Read::Days, false, cx);
                            cx.notify();
                        })),
                    self.monitor_delete_button(has_any, cx),
                ]));
        if slower.is_empty() {
            return col;
        }
        col = col.child(self.monitor_line(t("fabric_studio.monitor.kept.slower")));
        let grid = self.monitor_grid(
            "long_term",
            String::new(),
            move |this| {
                let hidden = this.panels.monitor.derived.hide_text;
                let rows = slower
                    .iter()
                    .map(|l| {
                        vec![
                            text_cell(&l.query_hash),
                            CellValue::F64(rounded(l.before_ms, 0)),
                            CellValue::F64(rounded(l.recent_ms, 0)),
                            CellValue::I64(l.before_runs),
                            CellValue::I64(l.recent_runs),
                            optional_cell(l.text.as_deref().filter(|_| !hidden)),
                        ]
                    })
                    .collect();
                table(
                    &[
                        ("fabric_studio.monitor.regressions.col_query", false),
                        ("fabric_studio.monitor.regressions.col_before", true),
                        ("fabric_studio.monitor.regressions.col_recent", true),
                        ("fabric_studio.monitor.regressions.col_runs_before", true),
                        ("fabric_studio.monitor.regressions.col_runs_recent", true),
                        ("fabric_studio.monitor.regressions.col_text", false),
                    ],
                    rows,
                )
            },
            cx,
        );
        col.children(grid)
    }

    fn monitor_keep_failure(&self, col: Div) -> Div {
        if self.panels.monitor.keep_failed {
            col.child(self.monitor_warning(t("fabric_studio.monitor.kept.save_failed")))
        } else {
            col
        }
    }

    fn monitor_delete_button(&self, has_any: bool, cx: &mut Context<Self>) -> Button {
        Button::new("fabric-monitor-delete-kept")
            .small()
            .label(t("fabric_studio.monitor.kept.delete"))
            .disabled(!has_any)
            .on_click(cx.listener(|this, _, window, cx| {
                this.open_confirm(Confirm::DeleteArchive, window, cx)
            }))
    }

    fn monitor_pools(&mut self, cx: &mut Context<Self>) -> Div {
        if let Some(state) = self.monitor_state(Read::Pools) {
            return state;
        }
        let derived = self.panels.monitor.derived.clone();
        let spans = &derived.spans;
        let mut col = self
            .monitor_column()
            .child(self.monitor_line(t("fabric_studio.monitor.pools.explain")));
        let cut = self.monitor_pools_cut();
        if spans.is_empty() && cut.is_none() {
            col = col.child(self.monitor_line(t("fabric_studio.monitor.pools.no_pressure")));
        }
        col = col.children(cut);
        for span in spans.iter().take(20) {
            let from = utc(span.from);
            let text = match (span.to, span.length()) {
                (Some(to), Some(length)) => tf(
                    "fabric_studio.monitor.pools.span",
                    &[
                        ("pool", span.pool.as_str()),
                        ("from", from.as_str()),
                        ("to", utc(to).as_str()),
                        ("minutes", length.num_minutes().max(1).to_string().as_str()),
                    ],
                ),
                _ => tf(
                    "fabric_studio.monitor.pools.span_open",
                    &[("pool", span.pool.as_str()), ("from", from.as_str())],
                ),
            };
            col = col.child(self.monitor_warning(text));
        }
        let grid = self.monitor_grid(
            "pools",
            String::new(),
            |this| this.monitor_answer(Read::Pools),
            cx,
        );
        col.children(grid)
    }

    /// The warning that older pool events were not read.
    fn monitor_pools_cut(&self) -> Option<Div> {
        let (_, rows, _) = self.panels.monitor.ready(Read::Pools)?;
        (rows.rows.len() >= pools::ROW_CAP).then(|| {
            self.monitor_warning(tf(
                "fabric_studio.monitor.pools.cut_off",
                &[("count", pools::ROW_CAP.to_string().as_str())],
            ))
        })
    }

    fn monitor_timeline(&mut self, cx: &mut Context<Self>) -> Div {
        if let Some(state) = self.monitor_state(Read::History) {
            return state;
        }
        let derived = self.panels.monitor.derived.clone();
        let hours = &derived.timeline;
        let mut col = self
            .monitor_column()
            .children(self.monitor_freshness())
            .child(self.monitor_line(t("fabric_studio.monitor.timeline.explain")));
        if self.panels.monitor.hours > TIMELINE_HOURS {
            col = col.child(self.monitor_line(t("fabric_studio.monitor.timeline.week_only")));
        }
        if let Some(Answer::Failed(message)) = self.panels.monitor.answers.get(&Read::Pools) {
            col = col.child(self.monitor_warning(tf(
                "fabric_studio.monitor.timeline.no_pools",
                &[("reason", message.as_str())],
            )));
        }
        col = col.children(self.monitor_pools_cut());
        let most = hours.iter().map(|h| h.cu_seconds).fold(0.0, f64::max);
        let picked = self.panels.monitor.hour;
        let bars = hours
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let start = h.start;
                let color = if h.pressure {
                    Theme::warning()
                } else {
                    Theme::info()
                };
                let tip = tf(
                    "fabric_studio.monitor.timeline.bar_tooltip",
                    &[
                        ("time", utc(start).as_str()),
                        ("units", format!("{:.1}", h.cu_seconds).as_str()),
                        ("queries", h.queries.to_string().as_str()),
                    ],
                );
                bar(
                    ("fabric-monitor-hour", i),
                    if most > 0.0 { h.cu_seconds / most } else { 0.0 },
                    color,
                    picked == Some(start),
                    tip,
                )
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.panels.monitor.hour = Some(start);
                    cx.notify();
                }))
                .into_any_element()
            })
            .collect();
        col = col.child(chart(bars));
        let starts: Vec<DateTime<Utc>> = hours.iter().rev().map(|h| h.start).collect();
        let grid = self.monitor_grid(
            "hours",
            String::new(),
            move |_| {
                let rows = hours
                    .iter()
                    .rev()
                    .map(|h| {
                        vec![
                            text_cell(utc(h.start)),
                            CellValue::F64(rounded(h.cu_seconds, 2)),
                            CellValue::I64(h.queries as i64),
                            CellValue::I64(h.no_estimate as i64),
                            text_cell(t(if h.pressure {
                                "fabric_studio.monitor.yes"
                            } else {
                                "fabric_studio.monitor.timeline.none_reported"
                            })),
                            h.capacity_pct
                                .map_or(CellValue::Null, |p| CellValue::F64(rounded(p, 1))),
                        ]
                    })
                    .collect();
                table(
                    &[
                        ("fabric_studio.monitor.timeline.col_hour", false),
                        ("fabric_studio.monitor.cost.col_units", true),
                        ("fabric_studio.monitor.timeline.col_queries", true),
                        ("fabric_studio.monitor.timeline.col_no_estimate", true),
                        ("fabric_studio.monitor.timeline.col_pressure", false),
                        ("fabric_studio.monitor.timeline.col_capacity", true),
                    ],
                    rows,
                )
            },
            cx,
        );
        col = col.children(grid);
        let row_hour = self
            .monitor_selected("hours", cx)
            .and_then(|i| starts.get(i).copied());
        let use_row = row_hour.is_some() && row_hour != picked;
        if use_row {
            col = col.child(self.monitor_buttons(vec![
                Button::new("fabric-monitor-show-hour")
                    .small()
                    .label(t("fabric_studio.monitor.timeline.show_hour"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.panels.monitor.hour = row_hour;
                        cx.notify();
                    })),
            ]));
        }
        let Some(from) = picked else {
            return col.child(self.monitor_line(t("fabric_studio.monitor.timeline.pick_hour")));
        };
        let order = correlate::overlapping(
            &self.panels.monitor.history,
            from,
            from + chrono::Duration::hours(1),
        );
        col = col.child(self.monitor_line(tf(
            "fabric_studio.monitor.timeline.in_hour",
            &[
                ("time", utc(from).as_str()),
                ("count", order.len().to_string().as_str()),
            ],
        )));
        let grid = self.monitor_grid(
            "in_hour",
            from.to_string(),
            move |this| {
                let mut set = this.monitor_history_set(None);
                set.rows = order
                    .iter()
                    .filter_map(|i| set.rows.get(*i).cloned())
                    .collect();
                set
            },
            cx,
        );
        col.children(grid)
    }

    fn monitor_logs(&mut self, cx: &mut Context<Self>) -> Div {
        let source = self.panels.monitor.source;
        let hours = self.panels.monitor.hours;
        let this = cx.entity();
        let mut col = self
            .monitor_column()
            .child(div().px(s(16.0)).child(segmented_control(
                "fabric-monitor-source",
                [
                    (
                        LogSource::WorkspaceMonitoring,
                        t("fabric_studio.monitor.logs.workspace"),
                    ),
                    (
                        LogSource::LogAnalytics,
                        t("fabric_studio.monitor.logs.log_analytics"),
                    ),
                    (
                        LogSource::AppInsights,
                        t("fabric_studio.monitor.logs.app_insights"),
                    ),
                ],
                source,
                move |source, _, app| {
                    this.update(app, |this, cx| {
                        this.panels.monitor.source = source;
                        cx.notify();
                    })
                },
            )))
            .child(self.monitor_line(t(match source {
                LogSource::WorkspaceMonitoring => "fabric_studio.monitor.logs.workspace_note",
                LogSource::LogAnalytics => "fabric_studio.monitor.logs.log_analytics_note",
                LogSource::AppInsights => "fabric_studio.monitor.logs.app_insights_note",
            })));
        // Workspace monitoring opens on the selected KQL database, the
        // others on the address typed here.
        let reason = if self.state.is_sample() {
            Some("fabric_studio.monitor.sample_reason")
        } else if source == LogSource::WorkspaceMonitoring {
            let kusto = self
                .state
                .selected_item()
                .is_some_and(|i| endpoint_kind(&i.item_type) == Some(EndpointKind::Kusto));
            (!kusto).then_some("fabric_studio.monitor.logs.pick_database")
        } else {
            let address = self.panels.monitor.address.read(cx).value();
            log_connection_spec(address.as_ref())
                .is_none()
                .then_some("fabric_studio.monitor.logs.address_refused")
        };
        if source != LogSource::WorkspaceMonitoring {
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .px(s(16.0))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.monitor.logs.address_label")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .max_w(s(560.0))
                            .child(Input::new(&self.panels.monitor.address).small()),
                    ),
            );
        }
        if let Some(reason) = reason {
            col = col.child(self.monitor_line(t(reason)));
        }
        if source == LogSource::WorkspaceMonitoring
            && let Some(item) = &self.panels.monitor.item
        {
            // Opening looks the database's address up first.
            col = match self.endpoint_state(item) {
                Some(Load::Loading) => {
                    col.child(self.monitor_line(t("fabric_studio.monitor.loading")))
                }
                Some(Load::Failed(failure)) => {
                    col.child(self.monitor_warning(failure_line(&failure)))
                }
                _ => col,
            };
        }
        for query in kql::for_source(source) {
            col = col.child(self.monitor_log_row(query, hours, reason.is_none(), cx));
        }
        let docs = source.docs_url();
        col.child(self.monitor_buttons(vec![
                Button::new("fabric-monitor-log-docs")
                    .small()
                    .ghost()
                    .label(t("fabric_studio.monitor.docs"))
                    .on_click(move |_, _, cx| cx.open_url(docs)),
            ]))
    }

    fn monitor_log_row(
        &self,
        query: &'static LogQuery,
        hours: u32,
        can_open: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .px(s(16.0))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_color(Theme::text())
                            .child(t(&log_title_key(query))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(s(8.0))
                            .text_color(Theme::text_dim())
                            .child(div().font_family(mono()).child(query.table))
                            .when(query.shows_text, |d| {
                                d.child(t("fabric_studio.monitor.logs.shows_text"))
                            }),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!("monitor-open-{}", query.id)))
                    .small()
                    .label(t("fabric_studio.monitor.logs.open"))
                    .disabled(!can_open)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_log_query(query, hours, cx);
                    })),
            )
            .child(
                Button::new(SharedString::from(format!("monitor-copy-{}", query.id)))
                    .small()
                    .ghost()
                    .label(t("fabric_studio.monitor.logs.copy"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy(query.text(hours), "fabric_studio.monitor.copied", cx);
                    })),
            )
    }

    fn open_log_query(&mut self, query: &LogQuery, hours: u32, cx: &mut Context<Self>) {
        let kql = query.text(hours);
        if query.source == LogSource::WorkspaceMonitoring {
            if let Some(item) = self.panels.monitor.item.clone() {
                self.endpoint_action(item, EndpointAction::OpenKql(kql), cx);
            }
            return;
        }
        let address = self.panels.monitor.address.read(cx).value();
        if let (Some(spec), Some(account)) = (
            log_connection_spec(address.as_ref()),
            self.live_account.clone(),
        ) {
            cx.emit(FabricStudioEvent::OpenEndpointKql {
                conn: EndpointConnection { spec, account },
                kql: Some(kql),
            });
        }
    }

    fn monitor_capacity(&mut self, cx: &mut Context<Self>) -> Div {
        let mut col = self
            .monitor_column()
            .child(self.monitor_line(t("fabric_studio.monitor.capacity.explain")))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .px(s(16.0))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.monitor.capacity.table_label")),
                    )
                    .child(
                        div()
                            .w(s(260.0))
                            .child(Input::new(&self.panels.monitor.table).small()),
                    ),
            );
        let derived = self.panels.monitor.derived.clone();
        let hours = &derived.capacity;
        if hours.is_empty() {
            if self.panels.monitor.ready(Read::Capacity).is_some() {
                col = col.child(self.monitor_line(t("fabric_studio.monitor.capacity.no_rows")));
            }
            col = col.children(self.monitor_state(Read::Capacity));
        } else {
            if let Some(Answer::Failed(_)) = self.panels.monitor.answers.get(&Read::Capacity) {
                col = col.children(self.monitor_state(Read::Capacity));
            }
            col = self.monitor_capacity_days(col, hours, cx);
        }
        col = self.monitor_keep_failure(col);
        col.child(self.monitor_metrics_app(cx))
    }

    fn monitor_capacity_days(
        &mut self,
        mut col: Div,
        hours: &[CapacityHour],
        cx: &mut Context<Self>,
    ) -> Div {
        let names = capacity_history::capacities(hours);
        let picked = self
            .panels
            .monitor
            .capacity_id
            .clone()
            .filter(|id| names.iter().any(|(known, _)| known == id))
            .or_else(|| names.first().map(|(id, _)| id.clone()))
            .unwrap_or_default();
        col = col.child(
            self.monitor_buttons(
                names
                    .into_iter()
                    .enumerate()
                    .map(|(i, (id, name))| {
                        Button::new(("fabric-monitor-capacity", i))
                            .small()
                            .label(name)
                            .map(|button| chosen_button(button, id == picked))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.panels.monitor.capacity_id = Some(id.clone());
                                cx.notify();
                            }))
                    })
                    .collect(),
            ),
        );
        let days = capacity_history::by_day(hours, &picked);
        let most = days.iter().map(|d| d.peak_pct).fold(100.0, f64::max);
        let bars = days
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let color = if d.peak_pct > 100.0 {
                    Theme::warning()
                } else {
                    Theme::info()
                };
                bar(
                    ("fabric-monitor-day", i),
                    d.average_pct / most,
                    color,
                    false,
                    day_text(d),
                )
                .into_any_element()
            })
            .collect();
        col = col
            .child(self.monitor_line(t("fabric_studio.monitor.capacity.chart_note")))
            .child(chart(bars));
        let extra = picked.clone();
        let grid = self.monitor_grid(
            "days",
            extra,
            move |_| {
                let rows = days
                    .iter()
                    .rev()
                    .map(|d| {
                        vec![
                            text_cell(d.day.to_string()),
                            CellValue::F64(rounded(d.average_pct, 1)),
                            CellValue::F64(rounded(d.peak_pct, 1)),
                            CellValue::I64(d.hours as i64),
                        ]
                    })
                    .collect();
                table(
                    &[
                        ("fabric_studio.monitor.capacity.col_day", false),
                        ("fabric_studio.monitor.capacity.col_average", true),
                        ("fabric_studio.monitor.capacity.col_peak", true),
                        ("fabric_studio.monitor.capacity.col_hours", true),
                    ],
                    rows,
                )
            },
            cx,
        );
        col = col.children(grid);
        if self.state.is_sample() {
            return col;
        }
        let m = &self.panels.monitor;
        if matches!(m.kept, Kept::Unavailable) {
            return col.child(self.monitor_line(t("fabric_studio.monitor.kept.unavailable")));
        }
        let nothing_new = m.archive().is_none() || m.capacity.is_empty();
        let has_any = m
            .archive()
            .is_some_and(|a| !a.capacity.is_empty() || !a.queries.is_empty());
        col.child(self.monitor_buttons(vec![
                Button::new("fabric-monitor-keep-capacity")
                    .small()
                    .outline()
                    .label(t("fabric_studio.monitor.capacity.keep"))
                    .tooltip(t("fabric_studio.monitor.capacity.keep_tooltip"))
                    .disabled(nothing_new)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let m = &mut this.panels.monitor;
                        let loaded = std::mem::take(&mut m.capacity);
                        if let Kept::Ready(archive) = &mut m.kept {
                            archive.merge_capacity(loaded);
                        }
                        m.rev += 1;
                        this.save_kept(cx);
                        cx.notify();
                    })),
                self.monitor_delete_button(has_any, cx),
            ]))
    }

    /// Links to Microsoft's own app and what its numbers leave out.
    fn monitor_metrics_app(&self, cx: &mut Context<Self>) -> Div {
        let mut buttons = Vec::new();
        if let Some(inv) = self.state.inventory.ready() {
            for (i, ws) in metrics_app::app_workspaces(inv).into_iter().enumerate() {
                let url = sqlly_fabric::portal_workspace_url(&ws.id);
                buttons.push(
                    Button::new(("fabric-monitor-app", i))
                        .small()
                        .outline()
                        .label(tf(
                            "fabric_studio.monitor.capacity.open_app",
                            &[("workspace", ws.display_name.as_str())],
                        ))
                        .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&url))),
                );
            }
            let admin = self
                .state
                .selected_item()
                .and_then(|i| inv.workspace(&i.key.workspace_id))
                .and_then(|ws| ws.capacity_id.as_deref())
                .and_then(metrics_app::capacity_admin_url)
                .filter(|_| !self.state.is_sample());
            if let Some(url) = admin {
                buttons.push(
                    Button::new("fabric-monitor-admin")
                        .small()
                        .outline()
                        .label(t("fabric_studio.monitor.capacity.open_admin"))
                        .tooltip(t("fabric_studio.monitor.capacity.open_admin_tooltip"))
                        .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&url))),
                );
            }
        }
        if buttons.is_empty() || self.state.is_sample() {
            buttons.push(
                Button::new("fabric-monitor-install")
                    .small()
                    .outline()
                    .label(t("fabric_studio.monitor.capacity.install_app"))
                    .on_click(|_, _, cx| cx.open_url(metrics_app::INSTALL_URL)),
            );
        }
        buttons.push(
            Button::new("fabric-monitor-app-docs")
                .small()
                .ghost()
                .label(t("fabric_studio.monitor.docs"))
                .on_click(|_, _, cx| cx.open_url(metrics_app::DOCS_URL)),
        );
        self.monitor_column()
            .child(self.monitor_heading("fabric_studio.monitor.capacity.app_title"))
            .child(self.monitor_buttons(buttons))
            .children(
                metrics_app::CAVEATS
                    .iter()
                    .map(|c| self.monitor_line(t(caveat_key(*c)))),
            )
    }

    fn monitor_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<Div> {
        let confirm = self.panels.monitor.confirm.clone()?;
        let focus = self.panels.monitor.confirm_focus.clone();
        let mut dialog = Dialog::new("fabric-monitor-confirm", |v: &mut Self| {
            &mut v.panels.monitor.confirm_frame
        })
        .danger()
        .track_focus(&focus)
        .on_close(|this, window, cx| this.close_confirm(window, cx))
        .on_reject(|this, window, cx| this.close_confirm(window, cx))
        .on_confirm(|this, window, cx| this.accept_confirm(window, cx));
        match confirm {
            Confirm::Stop {
                session, waiting, ..
            } => {
                let unknown = t("fabric_studio.monitor.live.unknown");
                let hidden = self.panels.monitor.derived.hide_text;
                let query = session.text.as_ref().filter(|_| !hidden).map(excerpt);
                let item = self
                    .panels
                    .monitor
                    .item
                    .as_ref()
                    .map(|key| self.item_name(key))
                    .unwrap_or_default();
                dialog = dialog
                    .title(tf(
                        "fabric_studio.monitor.stop.title",
                        &[("session", session.session_id.to_string().as_str())],
                    ))
                    .confirm(
                        t("fabric_studio.monitor.stop.confirm"),
                        t("fabric_studio.monitor.stop.cancel"),
                    )
                    .child(self.confirm_text(tf(
                        "fabric_studio.monitor.stop.who",
                        &[
                            ("session", session.session_id.to_string().as_str()),
                            ("user", session.login.as_deref().unwrap_or(&unknown)),
                            ("program", session.program.as_deref().unwrap_or(&unknown)),
                            ("item", item.as_str()),
                        ],
                    )))
                    .child(self.confirm_text(t(if session.start_time.is_none() {
                        "fabric_studio.monitor.stop.idle"
                    } else if query.is_some() {
                        "fabric_studio.monitor.stop.query"
                    } else {
                        "fabric_studio.monitor.stop.no_text"
                    })))
                    .children_body(query.map(|text| {
                        div()
                            .p(s(8.0))
                            .rounded(s(4.0))
                            .bg(Theme::input_bg())
                            .font_family(mono())
                            .whitespace_normal()
                            .text_color(Theme::text())
                            .child(text)
                    }))
                    .children_body((waiting > 0).then(|| {
                        self.confirm_text(tf(
                            "fabric_studio.monitor.stop.waiting",
                            &[("count", waiting.to_string().as_str())],
                        ))
                    }))
                    .child(self.confirm_text(t("fabric_studio.monitor.stop.effect")));
            }
            Confirm::DeleteArchive => {
                dialog = dialog
                    .title(t("fabric_studio.monitor.kept.delete"))
                    .confirm(
                        t("fabric_studio.monitor.kept.delete"),
                        t("fabric_studio.monitor.stop.cancel"),
                    )
                    .child(self.confirm_text(t("fabric_studio.monitor.kept.delete_body")));
            }
        }
        Some(dialog.build(self, window, cx))
    }

    fn confirm_text(&self, text: String) -> Div {
        div()
            .py(s(4.0))
            .whitespace_normal()
            .text_color(Theme::text())
            .child(text)
    }
}

fn day_text(day: &CapacityDay) -> String {
    tf(
        "fabric_studio.monitor.capacity.bar_tooltip",
        &[
            ("day", day.day.to_string().as_str()),
            ("average", format!("{:.0}", day.average_pct).as_str()),
            ("peak", format!("{:.0}", day.peak_pct).as_str()),
        ],
    )
}

/// One bar; `share` is its height from 0 to 1.
fn bar(
    id: (&'static str, usize),
    share: f64,
    color: Hsla,
    picked: bool,
    tip: String,
) -> Stateful<Div> {
    let share = if share.is_finite() {
        share.clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    div()
        .id(id)
        .flex_1()
        .h_full()
        .flex()
        .flex_col()
        .justify_end()
        .when(picked, |d| d.bg(Theme::row_hover()))
        .hover(|d| d.bg(Theme::row_hover()))
        .child(div().w_full().h(relative(share)).bg(color))
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
}

fn chart(bars: Vec<AnyElement>) -> Div {
    div()
        .mx(s(16.0))
        .h(s(96.0))
        .flex()
        .flex_row()
        .items_end()
        .gap(px(1.0))
        .border_b_1()
        .border_color(Theme::border())
        .children(bars)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_log_query_has_a_title() {
        for source in [
            LogSource::WorkspaceMonitoring,
            LogSource::LogAnalytics,
            LogSource::AppInsights,
        ] {
            for query in kql::for_source(source) {
                let key = log_title_key(query);
                assert_ne!(t(&key), key);
            }
        }
    }

    #[test]
    fn a_rule_that_hides_command_hides_query_text_under_every_name() {
        let columns: Vec<ResultColumn> = ["query_hash", "command"]
            .into_iter()
            .chain(TEXT_ALIASES)
            .map(|name| result_column(name, false))
            .collect();
        let rules = crate::masking_rules::MaskingRules::default();
        let mut overrides = sqlly_core::MaskingOverrides::default();
        assert!(hidden_columns(&columns, &rules, &overrides).is_empty());
        overrides.include.push(sqlly_core::MaskRule {
            pattern: "command".into(),
            scope: Default::default(),
        });
        assert_eq!(hidden_columns(&columns, &rules, &overrides), [1, 2, 3, 4]);
    }

    #[test]
    fn cut_sql_never_opens_or_shows_as_whole() {
        let query = |cut| QueryText {
            text: "UPDATE t SET a = 1".into(),
            cut,
        };
        assert_eq!(sql_to_open(&query(false)), "UPDATE t SET a = 1");
        let opened = sql_to_open(&query(true));
        assert!(opened.starts_with("-- ") && opened.contains("18"));
        assert_eq!(excerpt(&query(false)), "UPDATE t SET a = 1");
        assert!(excerpt(&query(true)).ends_with('…'));
        let long = QueryText {
            text: "x".repeat(601),
            cut: false,
        };
        assert!(excerpt(&long).ends_with('…'));
        let set = ToolQuerySet {
            columns: vec![result_column("sample_command", false)],
            rows: vec![vec![text_cell("x".repeat(1000))], vec![text_cell("x")]],
        };
        let shown = with_cut_marks(set).rows;
        assert!(matches!(&shown[0][0], CellValue::String(s) if s.ends_with('…')));
        assert_eq!(shown[1][0], text_cell("x"));
    }

    #[test]
    fn a_price_needs_a_positive_number() {
        assert_eq!(parse_price(" 0,18 "), Some(0.18));
        for bad in ["", "free", "0", "-1", "inf", "NaN"] {
            assert_eq!(parse_price(bad), None, "{bad}");
        }
    }

    #[test]
    fn every_message_key_has_a_text() {
        let mut keys: Vec<String> = kql::LOG_QUERIES.iter().map(log_title_key).collect();
        keys.extend(
            metrics_app::CAVEATS
                .iter()
                .map(|c| caveat_key(*c).to_string()),
        );
        for key in keys {
            assert_ne!(t(&key), key);
        }
    }
}

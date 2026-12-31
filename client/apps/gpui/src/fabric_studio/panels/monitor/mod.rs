//! Live requests, query history, query cost and workspace monitoring.
//!
//! Every read runs only when asked for: Fabric bills them like any query.

#[cfg(not(target_arch = "wasm32"))]
mod store;
mod view;

use std::collections::HashMap;

use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_fabric::endpoint::{EndpointConnectionSpec, EndpointKind, EndpointLookup, endpoint_kind};
use sqlly_fabric::monitor::archive::{self, Archive, LongTerm};
use sqlly_fabric::monitor::capacity_history::{self, CapacityHour};
use sqlly_fabric::monitor::correlate::{self, Hour};
use sqlly_fabric::monitor::history::{self, HistoryRow, Window as HistoryWindow};
use sqlly_fabric::monitor::kql::LogSource;
use sqlly_fabric::monitor::live::{self, LiveSession, Visibility};
use sqlly_fabric::monitor::pools::PressureSpan;
use sqlly_fabric::monitor::query_text::{self, QueryText};
use sqlly_fabric::monitor::rows::{ReadProblem, Rows, classify_error};
use sqlly_fabric::monitor::{plan_store, pools, regression, sample};

use super::super::endpoint::{EndpointAction, EndpointConnection};
use super::super::grid_cache::GridCache;
use super::super::*;
use super::{PanelQueryResult, alert_samples};
use crate::dialog::DialogFrame;
use crate::tool_dialog::ToolQuerySet;

pub(super) const ICON: AppIcon = AppIcon::Event;

/// Finished queries one read lists.
const HISTORY_LIMIT: u32 = 5000;
/// The timeline covers at most this many hours.
const TIMELINE_HOURS: u32 = 168;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Tab {
    Live,
    History,
    Top,
    Regressions,
    Pools,
    Timeline,
    Logs,
    Capacity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Top {
    Cpu,
    LongRunning,
    Frequent,
}

/// One query of this section.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Read {
    Sessions,
    Visibility,
    History,
    TopCpu,
    LongRunning,
    Frequent,
    Regressions,
    Plans,
    Pools,
    Days,
    Capacity,
}

#[derive(Clone)]
enum Answer {
    Loading,
    Ready {
        set: Rc<ToolQuerySet>,
        rows: Rc<Rows>,
        at: DateTime<Utc>,
    },
    Failed(String),
}

struct Asked {
    read: Read,
    item: ResourceKey,
    /// The simpler form of the read, tried after the full one failed.
    simple: bool,
}

/// What the open confirmation is about.
#[derive(Clone)]
enum Confirm {
    Stop {
        session: Box<LiveSession>,
        script: String,
        /// Sessions waiting on this one.
        waiting: usize,
    },
    DeleteArchive,
}

/// The kept history of the signed-in account. The browser keeps nothing.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
enum Kept {
    /// Not read yet, or the sample tenant.
    None,
    Loading,
    Ready(Box<Archive>),
    /// This computer has nowhere to keep it.
    Unavailable,
}

/// Findings worked out from the loaded answers, once per `rev` and not per
/// frame: some go through thousands of rows.
#[derive(Default)]
struct Derived {
    rev: u64,
    slower: regression::Report,
    plans: plan_store::PlanReport,
    spans: Vec<PressureSpan>,
    timeline: Vec<Hour>,
    capacity: Vec<CapacityHour>,
    long_term: Vec<LongTerm>,
    /// The user's masking rules hide query text.
    hide_text: bool,
}

type Grid = Rc<GridCache<(u64, u64, String), Entity<SqllyDataTable>>>;

pub(in crate::fabric_studio) struct PanelState {
    tab: Tab,
    top: Top,
    hours: u32,
    source: LogSource,
    /// The item `answers` are about.
    item: Option<ResourceKey>,
    answers: HashMap<Read, Answer>,
    /// Never reset, so an old answer cannot meet a new request's number.
    next_request: u64,
    asked: HashMap<u64, Asked>,
    /// Raised when anything a grid is built from changes.
    rev: u64,
    grids: HashMap<&'static str, Grid>,
    derived: Rc<Derived>,
    /// Typed forms of the loaded answers, made once when they arrive.
    history: Rc<Vec<HistoryRow>>,
    sessions: Rc<Vec<Option<LiveSession>>>,
    /// Loaded capacity use; not bound to `item`.
    capacity: Vec<CapacityHour>,
    capacity_id: Option<String>,
    hour: Option<DateTime<Utc>>,
    kept: Kept,
    keep_failed: bool,
    confirm: Option<Confirm>,
    confirm_frame: DialogFrame,
    confirm_focus: FocusHandle,
    price: Entity<InputState>,
    currency: Entity<InputState>,
    table: Entity<InputState>,
    address: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let price = cx.new(|cx| InputState::new(window, cx).placeholder("0.18"));
        let currency = cx.new(|cx| InputState::new(window, cx).default_value("USD"));
        let table = cx.new(|cx| InputState::new(window, cx).placeholder("CapacityEvents"));
        let address = cx.new(|cx| InputState::new(window, cx).placeholder("https://"));
        let _subscriptions = [&price, &currency, &table, &address]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
            })
            .collect();
        Self {
            tab: Tab::Live,
            top: Top::Cpu,
            hours: 24,
            source: LogSource::WorkspaceMonitoring,
            item: None,
            answers: HashMap::new(),
            next_request: 0,
            asked: HashMap::new(),
            // Ahead of `Derived::default`, so the first render fills it.
            rev: 1,
            grids: HashMap::new(),
            derived: Rc::default(),
            history: Rc::default(),
            sessions: Rc::default(),
            capacity: Vec::new(),
            capacity_id: None,
            hour: None,
            kept: Kept::None,
            keep_failed: false,
            confirm: None,
            confirm_frame: DialogFrame::new_auto(520.0),
            confirm_focus: cx.focus_handle(),
            price,
            currency,
            table,
            address,
            _subscriptions,
        }
    }

    /// Drops everything loaded for the previous account or sample.
    pub(super) fn reset(&mut self) {
        self.clear_item();
        self.item = None;
        self.capacity.clear();
        self.capacity_id = None;
        self.kept = Kept::None;
        self.keep_failed = false;
    }

    /// Drops what was loaded for the previous item.
    fn clear_item(&mut self) {
        self.answers.clear();
        self.asked.clear();
        self.grids.clear();
        self.history = Rc::default();
        self.sessions = Rc::default();
        self.hour = None;
        self.confirm = None;
        self.rev += 1;
    }

    fn ready(&self, read: Read) -> Option<(&Rc<ToolQuerySet>, &Rc<Rows>, DateTime<Utc>)> {
        match self.answers.get(&read)? {
            Answer::Ready { set, rows, at } => Some((set, rows, *at)),
            _ => None,
        }
    }

    /// `None` until the check was made.
    fn visibility(&self) -> Option<Visibility> {
        match self.answers.get(&Read::Visibility)? {
            Answer::Loading => None,
            Answer::Ready { .. } => Some(live::visibility(Ok(()))),
            Answer::Failed(message) => Some(live::visibility(Err(message))),
        }
    }

    fn archive(&self) -> Option<&Archive> {
        match &self.kept {
            Kept::Ready(archive) => Some(archive),
            _ => None,
        }
    }

    /// Kept and loaded capacity use together.
    fn capacity_hours(&self) -> Vec<CapacityHour> {
        let mut all = Archive {
            capacity: self
                .archive()
                .map(|a| a.capacity.clone())
                .unwrap_or_default(),
            ..Archive::default()
        };
        all.merge_capacity(self.capacity.clone());
        all.capacity
    }
}

/// The reads behind a tab, for an item of `item_type`. Empty when the item
/// does not have that information.
fn reads_for(tab: Tab, top: Top, item_type: &ItemType) -> &'static [Read] {
    let kind = endpoint_kind(item_type);
    if tab == Tab::Capacity {
        return match kind {
            Some(EndpointKind::Kusto) => &[Read::Capacity],
            _ => &[],
        };
    }
    if kind != Some(EndpointKind::Sql) {
        return &[];
    }
    // Query Insights exists on warehouses and SQL analytics endpoints; a SQL
    // database has Query Store instead.
    let database = *item_type == ItemType::SqlDatabase;
    match tab {
        Tab::Live => &[Read::Sessions, Read::Visibility],
        Tab::Regressions if database => &[Read::Plans],
        _ if database => &[],
        Tab::History => &[Read::History],
        Tab::Top => match top {
            Top::Cpu => &[Read::TopCpu],
            Top::LongRunning => &[Read::LongRunning],
            Top::Frequent => &[Read::Frequent],
        },
        Tab::Regressions => &[Read::Regressions],
        Tab::Pools => &[Read::Pools],
        Tab::Timeline => &[Read::History, Read::Pools],
        Tab::Logs | Tab::Capacity => &[],
    }
}

/// Whether a failed read is worth asking again in its simpler form.
fn has_simpler_form(read: Read, message: &str) -> bool {
    let problem = classify_error(message);
    match read {
        Read::History => problem == ReadProblem::MissingColumn,
        Read::Sessions => problem != ReadProblem::Throttled,
        _ => false,
    }
}

fn sample_rows(read: Read, now: DateTime<Utc>) -> Rows {
    match read {
        Read::Sessions => sample::live(now),
        Read::Visibility => Rows::new(&["connection_count"], vec![vec![Some("4".into())]]),
        Read::History => sample::history(now),
        Read::TopCpu => sample::top_cpu(),
        Read::LongRunning => sample::long_running(now),
        Read::Frequent => sample::frequent(now),
        Read::Regressions => sample::regression_runs(),
        Read::Pools => sample::pools(now),
        Read::Capacity => sample::capacity(now),
        // The sample tenant has no SQL database, and nothing of it is kept.
        Read::Plans | Read::Days => Rows::default(),
    }
}

fn rows_of(set: &ToolQuerySet) -> Rows {
    Rows {
        columns: set.columns.iter().map(|c| c.name.clone()).collect(),
        rows: set
            .rows
            .iter()
            .map(|row| row.iter().map(cell_text).collect())
            .collect(),
    }
}

fn cell_text(cell: &CellValue) -> Option<String> {
    match cell {
        CellValue::Null | CellValue::Bytes(_) => None,
        CellValue::Bool(b) => Some(b.to_string()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(n) => Some(n.to_string()),
        CellValue::String(s) => Some(s.clone()),
    }
}

/// Sample rows as a result set. A column of numbers sorts as numbers.
fn set_of(rows: &Rows) -> ToolQuerySet {
    let numeric: Vec<bool> = (0..rows.columns.len())
        .map(|i| {
            let mut cells = rows.rows.iter().filter_map(|r| r[i].as_deref()).peekable();
            cells.peek().is_some() && cells.all(|c| c.parse::<f64>().is_ok())
        })
        .collect();
    ToolQuerySet {
        columns: rows
            .columns
            .iter()
            .zip(&numeric)
            .map(|(name, numeric)| result_column(name, *numeric))
            .collect(),
        rows: rows
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .zip(&numeric)
                    .map(|(cell, numeric)| match cell {
                        None => CellValue::Null,
                        Some(c) if *numeric => number_cell(c),
                        Some(c) => CellValue::String(c.clone()),
                    })
                    .collect()
            })
            .collect(),
    }
}

fn number_cell(text: &str) -> CellValue {
    match text.parse::<i64>() {
        Ok(n) => CellValue::I64(n),
        Err(_) => text.parse::<f64>().map_or(CellValue::Null, CellValue::F64),
    }
}

fn result_column(name: &str, numeric: bool) -> ResultColumn {
    ResultColumn {
        name: name.to_string(),
        data_type: if numeric { "float" } else { "nvarchar" }.to_string(),
        nullable: true,
    }
}

/// The connection for a log address the user typed:
/// `https://host/.../<database>`. The last path part is the database, as in
/// the addresses Azure documents for Log Analytics and Application Insights.
/// `None` unless the app may send a sign-in token to the host.
fn log_connection_spec(address: &str) -> Option<EndpointConnectionSpec> {
    let address = address.trim().trim_end_matches('/');
    let endpoint = sqlly_core::kusto_endpoint::KustoEndpoint::parse(address).ok()?;
    if !endpoint.accepts_token() {
        return None;
    }
    let rest = address.strip_prefix("https://")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let database = path.rsplit('/').next().unwrap_or_default().to_string();
    Some(EndpointConnectionSpec {
        name: if database.is_empty() {
            host.to_string()
        } else {
            database.clone()
        },
        host: address.to_string(),
        port: 443,
        database,
        environment: None,
        read_only: false,
    })
}

impl FabricStudioView {
    /// Follows the selected item and starts reading the kept history. Runs
    /// before each render of the section.
    fn sync_monitor(&mut self, cx: &mut Context<Self>) {
        let selected = self.state.selected.clone();
        if self.panels.monitor.item != selected {
            self.panels.monitor.clear_item();
            self.panels.monitor.item = selected;
        }
        self.load_kept(cx);
        if self.state.is_sample() {
            let missing: Vec<Read> = self
                .monitor_reads()
                .iter()
                .copied()
                .filter(|r| !self.panels.monitor.answers.contains_key(r))
                .collect();
            for read in missing {
                self.ask_monitor(read, false, cx);
            }
        }
    }

    /// Brings [`Derived`] up to date with the loaded answers.
    fn derive_monitor(&mut self) {
        let m = &self.panels.monitor;
        if m.derived.rev == m.rev {
            return;
        }
        let rows = |read| m.ready(read).map(|(_, rows, _)| rows);
        let spans = rows(Read::Pools)
            .map(|r| pools::pressure(r))
            .unwrap_or_default();
        let capacity = m.capacity_hours();
        let timeline = match m.ready(Read::History) {
            Some((_, _, at)) => {
                let own = m
                    .item
                    .as_ref()
                    .and_then(|key| {
                        let inv = self.state.inventory.ready()?;
                        inv.workspace(&key.workspace_id)?.capacity_id.clone()
                    })
                    .unwrap_or_default();
                let own: Vec<CapacityHour> = capacity
                    .iter()
                    .filter(|h| h.capacity_id.eq_ignore_ascii_case(&own))
                    .cloned()
                    .collect();
                correlate::timeline(&m.history, &spans, &own, m.hours.min(TIMELINE_HOURS), at)
            }
            None => Vec::new(),
        };
        let derived = Derived {
            rev: m.rev,
            slower: rows(Read::Regressions)
                .map(|r| regression::compare(r, false))
                .unwrap_or_default(),
            plans: rows(Read::Plans)
                .map(|r| plan_store::compare(r, false))
                .unwrap_or_default(),
            spans,
            timeline,
            capacity,
            long_term: match (&m.item, m.archive()) {
                (Some(item), Some(archive)) => archive.long_term_slower(item),
                _ => Vec::new(),
            },
            hide_text: view::masks_command(),
        };
        self.panels.monitor.derived = Rc::new(derived);
    }

    fn monitor_reads(&self) -> &'static [Read] {
        let m = &self.panels.monitor;
        self.state
            .selected_item()
            .map_or(&[], |item| reads_for(m.tab, m.top, &item.item_type))
    }

    pub(super) fn reload_monitor(&mut self, cx: &mut Context<Self>) {
        for read in self.monitor_reads() {
            self.ask_monitor(*read, false, cx);
        }
        cx.notify();
    }

    fn monitor_sql(&self, read: Read, simple: bool, cx: &App) -> Option<String> {
        let m = &self.panels.monitor;
        Some(match read {
            Read::Sessions => live::sessions_sql(1000, !simple),
            Read::Visibility => live::VISIBILITY_SQL.to_string(),
            Read::History => history::history_sql(
                HistoryWindow::LastHours(m.hours),
                HISTORY_LIMIT,
                history::Columns {
                    text: true,
                    acceleration: !simple,
                },
            ),
            Read::TopCpu => history::top_cpu_sql(m.hours, 200),
            Read::LongRunning => sqlly_fabric::insights::long_running_queries_sql(200),
            Read::Frequent => sqlly_fabric::insights::frequently_run_queries_sql(200),
            Read::Regressions => regression::runs_sql(7, 21, true),
            Read::Plans => plan_store::plans_sql(30, true),
            Read::Pools => pools::pools_sql(m.hours),
            Read::Days => {
                let keep = m.archive().is_some_and(|a| a.keep_text);
                archive::daily_sql(keep && !view::masks_command())
            }
            Read::Capacity => {
                capacity_history::hourly_kql(m.table.read(cx).value().as_ref(), m.hours / 24)?
            }
        })
    }

    fn ask_monitor(&mut self, read: Read, simple: bool, cx: &mut Context<Self>) {
        let Some(item) = self.panels.monitor.item.clone() else {
            return;
        };
        if self.state.is_sample() {
            let now = Utc::now();
            let set = set_of(&sample_rows(read, now));
            self.keep_answer(read, set, now, cx);
            return;
        }
        let Some(sql) = self.monitor_sql(read, simple, cx) else {
            return;
        };
        let m = &mut self.panels.monitor;
        m.next_request += 1;
        let request = m.next_request;
        m.answers.insert(read, Answer::Loading);
        m.asked.insert(
            request,
            Asked {
                read,
                item: item.clone(),
                simple,
            },
        );
        let row_cap = match read {
            Read::Regressions | Read::Days => regression::ROW_CAP,
            _ => 10_000,
        };
        let run = move |this: &mut Self,
                        conn: Result<EndpointConnection, String>,
                        cx: &mut Context<Self>| {
            match conn {
                Ok(conn) => cx.emit(FabricStudioEvent::RunPanelQuery {
                    section: Section::Monitor,
                    request,
                    generation: this.generation,
                    conn,
                    sql,
                    row_cap,
                }),
                Err(reason) => this.apply_monitor_query(request, Err(reason), cx),
            }
        };
        if read == Read::Capacity {
            self.resolve_endpoint(item.clone(), cx, move |this, cx| {
                let conn = this.kusto_endpoint_connection(&item).ok_or_else(|| {
                    no_endpoint_reason(this.endpoint_state(&item).unwrap_or(Load::NotLoaded))
                });
                run(this, conn, cx);
            });
        } else {
            self.resolve_endpoint_connection(item, cx, move |this, result, cx| {
                run(this, result.map_err(no_endpoint_reason), cx);
            });
        }
    }

    pub(super) fn apply_monitor_query(
        &mut self,
        request: u64,
        result: PanelQueryResult,
        cx: &mut Context<Self>,
    ) {
        let Some(asked) = self.panels.monitor.asked.remove(&request) else {
            return;
        };
        if self.panels.monitor.item.as_ref() != Some(&asked.item) {
            return;
        }
        match result {
            Ok(set) => self.keep_answer(asked.read, set, Utc::now(), cx),
            Err(message) if !asked.simple && has_simpler_form(asked.read, &message) => {
                self.ask_monitor(asked.read, true, cx);
            }
            Err(message) => {
                let m = &mut self.panels.monitor;
                m.answers.insert(asked.read, Answer::Failed(message));
                m.rev += 1;
            }
        }
        cx.notify();
    }

    fn keep_answer(
        &mut self,
        read: Read,
        set: ToolQuerySet,
        at: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) {
        let rows = rows_of(&set);
        let m = &mut self.panels.monitor;
        match read {
            Read::History => {
                m.history = Rc::new(history::read(&rows));
                m.hour = None;
            }
            Read::Sessions => m.sessions = Rc::new(live::sessions(&rows)),
            Read::Capacity => m.capacity = capacity_history::read(&rows),
            Read::Days => {
                if let (Some(item), Kept::Ready(kept)) = (&m.item, &mut m.kept) {
                    kept.merge_queries(archive::read_days(&rows, item));
                }
            }
            _ => {}
        }
        m.answers.insert(
            read,
            Answer::Ready {
                set: Rc::new(set),
                rows: Rc::new(rows),
                at,
            },
        );
        m.rev += 1;
        if read == Read::Sessions {
            self.push_session_alerts(at, cx);
        }
        if read == Read::Days {
            self.save_kept(cx);
        }
    }

    fn push_session_alerts(&mut self, at: DateTime<Utc>, cx: &mut Context<Self>) {
        let m = &self.panels.monitor;
        let Some(item) = &m.item else {
            return;
        };
        let samples = alert_samples::long_queries(&self.item_name(item), &m.sessions, at);
        self.push_read_samples(&samples, cx);
    }

    /// Opens the confirmation for the session selected in the grid.
    fn ask_stop(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let m = &mut self.panels.monitor;
        let Some((_, _, at)) = m.ready(Read::Sessions) else {
            return;
        };
        let Some(session) = m.sessions.get(row).cloned().flatten() else {
            return;
        };
        let Some(script) = live::stop_script(&session, at) else {
            self.notice = Some("fabric_studio.monitor.live.cannot_check");
            cx.notify();
            return;
        };
        let waiting = live::blocked_by(&m.sessions, session.session_id);
        self.open_confirm(
            Confirm::Stop {
                session: Box::new(session),
                script,
                waiting,
            },
            window,
            cx,
        );
    }

    fn open_confirm(&mut self, confirm: Confirm, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.monitor.confirm = Some(confirm);
        window.focus(&self.panels.monitor.confirm_focus, cx);
        cx.notify();
    }

    fn close_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panels.monitor.confirm = None;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// The stop script goes to a connected tab, not straight to the server,
    /// so the app's write lock for production connections still applies.
    fn accept_confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.panels.monitor.confirm.take() {
            Some(Confirm::Stop { script, .. }) => {
                if let Some(item) = self.panels.monitor.item.clone() {
                    self.endpoint_action(item, EndpointAction::OpenSql(script), cx);
                }
            }
            Some(Confirm::DeleteArchive) => self.delete_kept(cx),
            None => {}
        }
        self.close_confirm(window, cx);
    }

    #[cfg(target_arch = "wasm32")]
    fn load_kept(&mut self, _cx: &mut Context<Self>) {
        self.panels.monitor.kept = Kept::Unavailable;
    }

    #[cfg(target_arch = "wasm32")]
    fn save_kept(&mut self, _cx: &mut Context<Self>) {}

    #[cfg(target_arch = "wasm32")]
    fn delete_kept(&mut self, _cx: &mut Context<Self>) {}

    #[cfg(not(target_arch = "wasm32"))]
    fn load_kept(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.panels.monitor.kept, Kept::None) || self.state.is_sample() {
            return;
        }
        let Some(account) = self.live_account.as_ref().map(|a| a.account_id.clone()) else {
            return;
        };
        let Some(dir) = store::default_dir() else {
            self.panels.monitor.kept = Kept::Unavailable;
            return;
        };
        self.panels.monitor.kept = Kept::Loading;
        let generation = self.generation;
        let load = cx.background_spawn(async move { store::load(&dir, &account) });
        cx.spawn(async move |this, cx| {
            let archive = load.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    let has_text = archive.queries.iter().any(|q| q.text.is_some());
                    this.panels.monitor.kept = Kept::Ready(Box::new(archive));
                    this.panels.monitor.rev += 1;
                    // Kept before the rule that hides it was made.
                    if has_text && view::masks_command() {
                        this.save_kept(cx);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_kept(&mut self, cx: &mut Context<Self>) {
        if self.state.is_sample() {
            return;
        }
        let (Some(dir), Some(account), Some(archive)) = (
            store::default_dir(),
            self.live_account.as_ref().map(|a| a.account_id.clone()),
            self.panels.monitor.archive().cloned(),
        ) else {
            return;
        };
        let archive = store::without_hidden_text(archive, view::masks_command());
        let number = store::next_number();
        let save = cx.background_spawn(async move { store::save(&dir, &account, archive, number) });
        self.watch_kept(save, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn delete_kept(&mut self, cx: &mut Context<Self>) {
        let (Some(dir), Some(account)) = (
            store::default_dir(),
            self.live_account.as_ref().map(|a| a.account_id.clone()),
        ) else {
            return;
        };
        self.panels.monitor.kept = Kept::Ready(Box::default());
        self.panels.monitor.rev += 1;
        let number = store::next_number();
        let delete = cx.background_spawn(async move { store::delete(&dir, &account, number) });
        self.watch_kept(delete, cx);
    }

    /// Shows whether writing the kept history worked.
    #[cfg(not(target_arch = "wasm32"))]
    fn watch_kept(&mut self, work: gpui::Task<std::io::Result<()>>, cx: &mut Context<Self>) {
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let failed = work.await.is_err();
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.panels.monitor.keep_failed = failed;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// Why an item has no connection to run on, in the app's words.
fn no_endpoint_reason(state: Load<EndpointLookup>) -> String {
    match state {
        Load::Failed(failure) => failure_line(&failure),
        _ => t("fabric_studio.monitor.no_endpoint"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tab_reads_only_what_the_item_has() {
        let reads = |tab, item| reads_for(tab, Top::Cpu, &item);
        assert_eq!(
            reads(Tab::Live, ItemType::Warehouse),
            [Read::Sessions, Read::Visibility]
        );
        assert_eq!(
            reads(Tab::Regressions, ItemType::SqlDatabase),
            [Read::Plans]
        );
        assert!(reads(Tab::History, ItemType::SqlDatabase).is_empty());
        assert!(reads(Tab::Live, ItemType::KqlDatabase).is_empty());
        assert_eq!(
            reads(Tab::Capacity, ItemType::KqlDatabase),
            [Read::Capacity]
        );
        assert!(reads(Tab::Capacity, ItemType::Warehouse).is_empty());
        assert!(reads(Tab::Live, ItemType::Notebook).is_empty());
    }

    #[test]
    fn a_throttled_read_is_not_asked_twice() {
        let throttled = "rejected due to current capacity constraints";
        assert!(!has_simpler_form(Read::Sessions, throttled));
        assert!(!has_simpler_form(Read::History, throttled));
        assert!(has_simpler_form(
            Read::History,
            "Invalid column name 'is_accelerated'."
        ));
        assert!(!has_simpler_form(Read::Visibility, "permission denied"));
    }

    #[test]
    fn sample_numbers_sort_as_numbers_and_read_back() {
        let rows = sample::history(Utc::now());
        let set = set_of(&rows);
        let elapsed = rows
            .columns
            .iter()
            .position(|c| c == "total_elapsed_time_ms")
            .unwrap();
        assert!(matches!(set.rows[0][elapsed], CellValue::I64(_)));
        assert_eq!(
            history::read(&rows_of(&set)).len(),
            history::read(&rows).len()
        );
    }

    #[test]
    fn a_log_address_must_be_one_that_may_get_a_token() {
        assert_eq!(
            log_connection_spec("https://example.com/workspaces/x"),
            None
        );
        assert_eq!(log_connection_spec("http://a.kusto.windows.net/db"), None);
        let spec = log_connection_spec("https://a.kusto.windows.net/db/").unwrap();
        assert_eq!(
            (spec.host.as_str(), spec.database.as_str()),
            ("https://a.kusto.windows.net/db", "db")
        );
    }
}

//! Query Profiler: watch what a SQL Server is running, live.
//!
//! The pane sets up one capture at a time. It creates an Extended Events
//! session (after showing the script), polls it off the UI thread, and
//! removes it when the capture ends, the window closes or the app quits. It
//! can also watch a session that is already running, which changes nothing on
//! the server. The capture itself lives in
//! `sqlly_services::admin::query_profiler`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::admin::query_profiler::{
    self as profiler, CaptureBuffer, CaptureCounts, CaptureFile, EventFilter, FilterField,
    PROFILER_SESSION_PREFIX, ProfilerEvent, ProfilerScope, ProfilerTemplate, RunnerError,
    RunningSession, ServerFilter, SessionPlan, SessionPlanError,
};

use crate::app::StatusLevel;
use crate::dialog::{Dialog, DialogFrame};
use crate::localization::{format, text};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent, ToolQuerySet};

/// Pause between two reads of the server's ring.
const POLL_MILLIS: u64 = 1_000;
/// How long to wait before the last read, so events the server is still
/// holding in its buffers arrive.
const LAST_READ_MILLIS: u64 = 1_300;
/// Reads that may fail in a row before the capture ends.
const MAX_FAILED_READS: u32 = 5;
/// Rows the grid holds while a capture is live, newest first.
const LIVE_ROWS: usize = 2_000;
const DEFAULT_MINUTES: u32 = 15;
const MAX_MINUTES: u32 = 240;
/// Statement characters shown in a grid cell; the details show all of it.
const CELL_CHARS: usize = 400;

/// Why this connection may not create a session, if it may not.
pub type StartRefusal =
    std::rc::Rc<dyn Fn(&sqlly_core::ConnectionProfile, &gpui::App) -> Option<String>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Choosing what to capture.
    Setup,
    Starting,
    Live,
    Stopping,
    /// Nothing is running; the events can be read, saved and searched.
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum View {
    Events,
    Statements,
}

/// The session a capture reads.
#[derive(Clone)]
struct Source {
    scope: ProfilerScope,
    session_name: String,
    /// Set when the capture created the session and must remove it.
    own: Option<SessionPlan>,
}

/// The grid's contents, computed off the UI thread.
struct ViewData {
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<CellValue>>,
    /// Stable identity of each row.
    keys: Vec<u64>,
    /// The event behind each row.
    event_ids: Vec<u64>,
    /// Rows that matched before the display limit.
    matched: usize,
    counts: CaptureCounts,
}

struct Inputs {
    database: Entity<InputState>,
    application: Entity<InputState>,
    login: Entity<InputState>,
    host: Entity<InputState>,
    text: Entity<InputState>,
    min_duration: Entity<InputState>,
    minutes: Entity<InputState>,
    keep: Entity<InputState>,
    quick: Entity<InputState>,
}

impl EventEmitter<ToolDialogEvent> for QueryProfilerPane {}

pub struct QueryProfilerPane {
    context: ToolDialogContext,
    refusal: StartRefusal,
    phase: Phase,
    template: ProfilerTemplate,
    inputs: Inputs,
    /// Name the next capture's session will have; on screen in the script.
    next_session: String,

    scope: Option<ProfilerScope>,
    sessions: Vec<RunningSession>,
    sessions_grid: Option<Entity<SqllyDataTable>>,
    sessions_loading: bool,
    sessions_error: Option<RunnerError>,

    source: Option<Source>,
    buffer: Arc<Mutex<CaptureBuffer>>,
    /// Set when the pane goes away while a session is being created.
    abandoned: Arc<AtomicBool>,
    capture_filter: ServerFilter,
    capture_template: Option<ProfilerTemplate>,
    /// Name shown for a capture opened from a file.
    opened_from: Option<String>,
    ends_at: Option<chrono::DateTime<chrono::Utc>>,
    paused: bool,
    reading: bool,
    failed_reads: u32,
    /// Moves with every capture, so a late answer cannot reach the next one.
    generation: u64,
    view_generation: u64,

    view: View,
    grid: Option<Entity<SqllyDataTable>>,
    grid_live: bool,
    grid_observer: Option<Subscription>,
    keys: Vec<u64>,
    event_ids: Vec<u64>,
    matched: usize,
    counts: CaptureCounts,
    /// Something the person should know: an error, or why a capture ended.
    notice: Option<(StatusLevel, String)>,
    /// Removes a session that could not be removed.
    leftover_sql: Option<String>,
    unsaved: bool,

    focus_handle: FocusHandle,
    frame: DialogFrame,
    windowed: bool,
    _subscriptions: Vec<Subscription>,
}

impl QueryProfilerPane {
    pub fn new(
        context: ToolDialogContext,
        refusal: StartRefusal,
        database: Option<String>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let mut input = |placeholder: Option<&'static str>, value: String| {
            cx.new(|cx| {
                let mut state = InputState::new(window, cx).default_value(value);
                if let Some(key) = placeholder {
                    state =
                        state.placeholder(crate::localization::input_placeholder(window, cx, key));
                }
                state
            })
        };
        let inputs = Inputs {
            database: input(
                Some("explorer.query_profiler.any_placeholder"),
                database.unwrap_or_default(),
            ),
            application: input(
                Some("explorer.query_profiler.any_placeholder"),
                String::new(),
            ),
            login: input(
                Some("explorer.query_profiler.any_placeholder"),
                String::new(),
            ),
            host: input(
                Some("explorer.query_profiler.any_placeholder"),
                String::new(),
            ),
            text: input(
                Some("explorer.query_profiler.any_placeholder"),
                String::new(),
            ),
            min_duration: input(None, "0".into()),
            minutes: input(None, DEFAULT_MINUTES.to_string()),
            keep: input(None, profiler::DEFAULT_EVENT_CAP.to_string()),
            quick: input(
                Some("explorer.query_profiler.quick_filter_placeholder"),
                String::new(),
            ),
        };
        let mut subscriptions = vec![cx.subscribe(
            &inputs.quick,
            |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.refresh_view(cx);
                }
            },
        )];
        // The script on screen follows the fields.
        for state in [
            &inputs.database,
            &inputs.application,
            &inputs.login,
            &inputs.host,
            &inputs.text,
            &inputs.min_duration,
            &inputs.minutes,
            &inputs.keep,
        ] {
            subscriptions.push(cx.subscribe(state, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
        subscriptions.push(cx.on_release(|this, _| {
            if let Some(cleanup) = this.abandon() {
                crate::tokio_handle().spawn(cleanup);
            }
        }));
        subscriptions.push(cx.on_app_quit(|this, _| {
            let cleanup = this
                .abandon()
                .map(|cleanup| crate::tokio_handle().spawn(cleanup));
            async move {
                if let Some(cleanup) = cleanup {
                    let _ = cleanup.await;
                }
            }
        }));

        let mut this = Self {
            context,
            refusal,
            phase: Phase::Setup,
            template: ProfilerTemplate::Queries,
            inputs,
            next_session: profiler::new_session_name(),
            scope: None,
            sessions: Vec::new(),
            sessions_grid: None,
            sessions_loading: false,
            sessions_error: None,
            source: None,
            buffer: Arc::new(Mutex::new(CaptureBuffer::new(1, true))),
            abandoned: Arc::new(AtomicBool::new(false)),
            capture_filter: ServerFilter::default(),
            capture_template: None,
            opened_from: None,
            ends_at: None,
            paused: false,
            reading: false,
            failed_reads: 0,
            generation: 0,
            view_generation: 0,
            view: View::Events,
            grid: None,
            grid_live: false,
            grid_observer: None,
            keys: Vec::new(),
            event_ids: Vec::new(),
            matched: 0,
            counts: CaptureCounts::default(),
            notice: None,
            leftover_sql: None,
            unsaved: false,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(1180.0), Theme::scaled(720.0)),
            windowed: false,
            _subscriptions: subscriptions,
        };
        this.load_sessions(cx);
        this
    }

    /// Render for a window of its own rather than a card over the workbench.
    pub fn set_windowed(&mut self) {
        self.windowed = true;
    }

    /// The work left to do on the server when the pane goes away.
    fn abandon(&mut self) -> Option<impl Future<Output = ()> + Send + 'static + use<>> {
        self.abandoned.store(true, Ordering::SeqCst);
        if !matches!(self.phase, Phase::Starting | Phase::Live | Phase::Stopping) {
            return None;
        }
        self.phase = Phase::Finished;
        let plan = self.source.take()?.own?;
        let queries = self.context.services.queries.clone();
        let profile = self.context.profile.clone();
        Some(async move {
            if let Err(error) = profiler::remove(&*queries, &profile, &plan).await {
                tracing::warn!(%error, session = %plan.session_name, "profiler session was not removed");
            }
        })
    }

    fn load_sessions(&mut self, cx: &mut gpui::Context<Self>) {
        if self.sessions_loading {
            return;
        }
        self.sessions_loading = true;
        self.sessions_error = None;
        let queries = self.context.services.queries.clone();
        let profile = self.context.profile.clone();
        crate::tool_dialog::run_async_service(
            cx,
            async move { profiler::running_sessions(&*queries, &profile).await },
            |this, result, cx| {
                this.sessions_loading = false;
                match result {
                    Ok((scope, sessions)) => {
                        this.scope = Some(scope);
                        this.set_sessions(sessions, cx);
                    }
                    Err(error) => {
                        this.sessions_error = Some(error);
                        this.set_sessions(Vec::new(), cx);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn set_sessions(&mut self, sessions: Vec<RunningSession>, cx: &mut gpui::Context<Self>) {
        let set = ToolQuerySet {
            columns: vec![
                column("explorer.query_profiler.column_session_name", "nvarchar"),
                column("explorer.query_profiler.column_started", "nvarchar"),
            ],
            rows: sessions
                .iter()
                .map(|session| {
                    vec![
                        CellValue::String(session.name.clone()),
                        CellValue::String(session.started.clone()),
                    ]
                })
                .collect(),
        };
        self.sessions_grid = (!sessions.is_empty())
            .then(|| crate::tool_dialog::build_result_grid(&set, cx))
            .flatten();
        self.sessions = sessions;
    }

    fn value(input: &Entity<InputState>, cx: &gpui::App) -> String {
        input.read(cx).value().to_string()
    }

    fn server_filter(&self, cx: &gpui::App) -> Result<ServerFilter, String> {
        let min = Self::value(&self.inputs.min_duration, cx);
        let min = min.trim();
        let min_duration_ms = if min.is_empty() {
            None
        } else {
            Some(
                min.parse::<u32>()
                    .map_err(|_| text("explorer.query_profiler.bad_min_duration"))?,
            )
            .filter(|ms| *ms > 0)
        };
        Ok(ServerFilter {
            database: Self::value(&self.inputs.database, cx),
            application: Self::value(&self.inputs.application, cx),
            login: Self::value(&self.inputs.login, cx),
            host: Self::value(&self.inputs.host, cx),
            text: Self::value(&self.inputs.text, cx),
            min_duration_ms,
        })
    }

    /// Minutes until the capture stops itself, and events it keeps.
    fn limits(&self, cx: &gpui::App) -> Result<(u32, usize), String> {
        let minutes = Self::value(&self.inputs.minutes, cx)
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=MAX_MINUTES).contains(n))
            .ok_or_else(|| {
                format(
                    "explorer.query_profiler.bad_minutes",
                    &[("max", &MAX_MINUTES.to_string())],
                )
            })?;
        let keep = Self::value(&self.inputs.keep, cx)
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|n| (100..=profiler::MAX_EVENT_CAP).contains(n))
            .ok_or_else(|| {
                format(
                    "explorer.query_profiler.bad_keep",
                    &[("max", &profiler::MAX_EVENT_CAP.to_string())],
                )
            })?;
        Ok((minutes, keep))
    }

    /// The capture the fields describe, or what is wrong with them.
    fn plan(&self, cx: &gpui::App) -> Result<SessionPlan, String> {
        self.limits(cx)?;
        let filter = self.server_filter(cx)?;
        let scope = self
            .scope
            .unwrap_or_else(|| ProfilerScope::for_database(self.context.profile.database_type));
        SessionPlan::new(self.next_session.clone(), scope, self.template, &filter).map_err(
            |SessionPlanError::BadFilter(field)| {
                format(
                    "explorer.query_profiler.bad_filter",
                    &[("field", &text(filter_label(field)))],
                )
            },
        )
    }

    fn start(&mut self, cx: &mut gpui::Context<Self>) {
        if self.phase != Phase::Setup || self.scope.is_none() {
            return;
        }
        if let Some(reason) = (self.refusal)(&self.context.profile, cx) {
            self.notice = Some((StatusLevel::Error, reason));
            cx.notify();
            return;
        }
        let (plan, filter, limits) = match (self.plan(cx), self.server_filter(cx), self.limits(cx))
        {
            (Ok(plan), Ok(filter), Ok(limits)) => (plan, filter, limits),
            (Err(error), ..) | (_, Err(error), _) | (.., Err(error)) => {
                self.notice = Some((StatusLevel::Error, error));
                cx.notify();
                return;
            }
        };
        self.begin(
            Source {
                scope: plan.scope,
                session_name: plan.session_name.clone(),
                own: Some(plan.clone()),
            },
            limits,
        );
        self.capture_filter = filter;
        self.capture_template = Some(self.template);
        self.phase = Phase::Starting;
        let generation = self.generation;
        let queries = self.context.services.queries.clone();
        let profile = self.context.profile.clone();
        let abandoned = self.abandoned.clone();
        crate::tool_dialog::run_async_service(
            cx,
            async move {
                let result = profiler::start(&*queries, &profile, &plan).await;
                if result.is_ok() && abandoned.load(Ordering::SeqCst) {
                    let _ = profiler::remove(&*queries, &profile, &plan).await;
                }
                result
            },
            move |this, result, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok(()) => {
                        this.phase = Phase::Live;
                        this.poll(cx);
                    }
                    Err(error) => {
                        this.phase = Phase::Setup;
                        this.source = None;
                        this.next_session = profiler::new_session_name();
                        this.notice = Some((
                            StatusLevel::Error,
                            this.explain(&error, "explorer.query_profiler.start_failed"),
                        ));
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    /// Watch the session selected in the list. Only reads.
    fn watch(&mut self, cx: &mut gpui::Context<Self>) {
        let (Phase::Setup, Some(scope), Some(session)) =
            (self.phase, self.scope, self.selected_session(cx))
        else {
            return;
        };
        let limits = match self.limits(cx) {
            Ok(limits) => limits,
            Err(error) => {
                self.notice = Some((StatusLevel::Error, error));
                cx.notify();
                return;
            }
        };
        self.begin(
            Source {
                scope,
                session_name: session,
                own: None,
            },
            limits,
        );
        self.phase = Phase::Live;
        self.poll(cx);
        cx.notify();
    }

    fn begin(&mut self, source: Source, (minutes, keep): (u32, usize)) {
        self.generation += 1;
        self.buffer = Arc::new(Mutex::new(CaptureBuffer::new(keep, source.own.is_some())));
        self.abandoned = Arc::new(AtomicBool::new(false));
        self.source = Some(source);
        self.capture_filter = ServerFilter::default();
        self.capture_template = None;
        self.opened_from = None;
        self.ends_at = Some(chrono::Utc::now() + chrono::Duration::minutes(i64::from(minutes)));
        self.paused = false;
        self.reading = false;
        self.failed_reads = 0;
        self.notice = None;
        self.leftover_sql = None;
        self.unsaved = false;
        self.reset_grid();
        self.counts = CaptureCounts::default();
    }

    fn reset_grid(&mut self) {
        self.view_generation += 1;
        self.grid = None;
        self.grid_observer = None;
        self.keys.clear();
        self.event_ids.clear();
        self.matched = 0;
    }

    fn selected_session(&self, cx: &gpui::App) -> Option<String> {
        let row = crate::tool_dialog::selected_source_row(self.sessions_grid.as_ref()?, cx)?;
        self.sessions.get(row).map(|session| session.name.clone())
    }

    fn poll(&mut self, cx: &mut gpui::Context<Self>) {
        if self.phase != Phase::Live || self.reading {
            return;
        }
        if self.ends_at.is_some_and(|end| chrono::Utc::now() >= end) {
            self.notice = Some((
                StatusLevel::Info,
                text("explorer.query_profiler.time_limit_reached"),
            ));
            self.stop(cx);
            return;
        }
        let generation = self.generation;
        self.read(cx, move |this, result, cx| {
            if this.generation != generation {
                return;
            }
            if this.phase == Phase::Stopping {
                this.finish(cx);
                return;
            }
            match result {
                Ok(true) => this.failed_reads = 0,
                Ok(false) => {
                    this.notice = Some((
                        StatusLevel::Warning,
                        text("explorer.query_profiler.session_ended"),
                    ));
                    // Stopped is not removed: its definition is still there.
                    this.phase = Phase::Stopping;
                    this.remove_own_session(cx);
                    return;
                }
                Err(error) => {
                    this.failed_reads += 1;
                    if this.failed_reads >= MAX_FAILED_READS {
                        this.notice = Some((
                            StatusLevel::Error,
                            this.explain(&error, "explorer.query_profiler.read_failed"),
                        ));
                        this.stop(cx);
                        return;
                    }
                }
            }
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(POLL_MILLIS))
                    .await;
                this.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.poll(cx);
                    }
                })
                .ok();
            })
            .detach();
        });
    }

    /// One read of the ring into the buffer, and the grid's new contents.
    /// `Ok(false)`: the session is gone.
    fn read(
        &mut self,
        cx: &mut gpui::Context<Self>,
        done: impl FnOnce(&mut Self, Result<bool, RunnerError>, &mut gpui::Context<Self>) + 'static,
    ) {
        let Some(source) = self.source.clone() else {
            return;
        };
        self.reading = true;
        self.view_generation += 1;
        let view_generation = self.view_generation;
        let generation = self.generation;
        let queries = self.context.services.queries.clone();
        let profile = self.context.profile.clone();
        let buffer = self.buffer.clone();
        let paused = self.paused;
        let request = self.view_request(cx);
        crate::tool_dialog::run_async_service(
            cx,
            async move {
                let read =
                    profiler::read(&*queries, &profile, source.scope, &source.session_name).await?;
                let Some(document) = read.document else {
                    return Ok(None);
                };
                let fresh = match profiler::read_ring(&document) {
                    Some(ring) => lock(&buffer).ingest(&ring, read.dropped, paused),
                    None => 0,
                };
                Ok(Some((fresh, request.compute(&buffer))))
            },
            move |this, result, cx| {
                if this.generation != generation {
                    return;
                }
                this.reading = false;
                let result = match result {
                    Ok(Some((fresh, view))) => {
                        this.unsaved |= fresh > 0 && view.counts.kept > 0;
                        // A filter typed meanwhile has asked for its own.
                        if this.view_generation == view_generation {
                            this.show(view, cx);
                        }
                        Ok(true)
                    }
                    Ok(None) => Ok(false),
                    Err(error) => Err(error),
                };
                done(this, result, cx);
                cx.notify();
            },
        );
    }

    fn stop(&mut self, cx: &mut gpui::Context<Self>) {
        if self.phase != Phase::Live {
            return;
        }
        self.phase = Phase::Stopping;
        // A read under way finishes the capture when it returns.
        if !self.reading {
            self.finish(cx);
        }
        cx.notify();
    }

    /// Wait for the server's last events, read once more, then remove the
    /// session.
    fn finish(&mut self, cx: &mut gpui::Context<Self>) {
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(LAST_READ_MILLIS))
                .await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.read(cx, move |this, _, cx| this.remove_own_session(cx));
            })
            .ok();
        })
        .detach();
    }

    fn remove_own_session(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(plan) = self.source.as_ref().and_then(|source| source.own.clone()) else {
            self.source = None;
            self.settle(cx);
            return;
        };
        let generation = self.generation;
        let queries = self.context.services.queries.clone();
        let profile = self.context.profile.clone();
        let drop_sql = plan.drop_sql.clone();
        crate::tool_dialog::run_async_service(
            cx,
            async move { profiler::remove(&*queries, &profile, &plan).await },
            move |this, result, cx| {
                if this.generation != generation {
                    return;
                }
                if let Err(error) = result {
                    this.notice = Some((
                        StatusLevel::Error,
                        format(
                            "explorer.query_profiler.remove_failed",
                            &[("error", &error.to_string())],
                        ),
                    ));
                    this.leftover_sql = Some(drop_sql);
                }
                this.source = None;
                this.settle(cx);
            },
        );
    }

    /// The capture is over: show all of it in a grid that sorts.
    fn settle(&mut self, cx: &mut gpui::Context<Self>) {
        self.phase = Phase::Finished;
        self.reading = false;
        self.ends_at = None;
        self.refresh_view(cx);
        cx.notify();
    }

    fn new_capture(&mut self, cx: &mut gpui::Context<Self>) {
        if self.phase != Phase::Finished {
            return;
        }
        self.generation += 1;
        self.phase = Phase::Setup;
        self.next_session = profiler::new_session_name();
        self.buffer = Arc::new(Mutex::new(CaptureBuffer::new(1, true)));
        self.notice = None;
        self.leftover_sql = None;
        self.unsaved = false;
        self.opened_from = None;
        self.reset_grid();
        self.load_sessions(cx);
    }

    fn clear(&mut self, cx: &mut gpui::Context<Self>) {
        lock(&self.buffer).clear();
        self.unsaved = false;
        self.reset_grid();
        self.counts = CaptureCounts::default();
        self.refresh_view(cx);
        cx.notify();
    }

    fn view_request(&self, cx: &gpui::App) -> ViewRequest {
        ViewRequest {
            view: self.view,
            filter: EventFilter::new(&Self::value(&self.inputs.quick, cx)),
            limit: match self.phase {
                Phase::Finished => usize::MAX,
                _ => LIVE_ROWS,
            },
            labels: labels(self.view),
        }
    }

    /// Recompute the grid from what is already captured.
    fn refresh_view(&mut self, cx: &mut gpui::Context<Self>) {
        self.view_generation += 1;
        let view_generation = self.view_generation;
        let request = self.view_request(cx);
        let buffer = self.buffer.clone();
        crate::tool_dialog::run_async_service(
            cx,
            async move { request.compute(&buffer) },
            move |this, view, cx| {
                if this.view_generation == view_generation {
                    this.show(view, cx);
                    cx.notify();
                }
            },
        );
    }

    fn show(&mut self, view: ViewData, cx: &mut gpui::Context<Self>) {
        self.counts = view.counts;
        self.matched = view.matched;
        let live = self.phase != Phase::Finished;
        if view.rows.is_empty() {
            self.grid = None;
            self.grid_observer = None;
        } else if live {
            if !self.grid_live {
                self.grid = None;
            }
            let fresh = self.grid.is_none();
            crate::activity_monitor::apply_live_rows(
                &mut self.grid,
                &self.keys,
                view.columns,
                view.rows,
                &view.keys,
                cx,
            );
            if fresh {
                self.observe_grid(cx);
            }
        } else {
            self.grid = crate::tool_dialog::build_result_grid(
                &ToolQuerySet {
                    columns: view.columns,
                    rows: view.rows,
                },
                cx,
            );
            self.observe_grid(cx);
        }
        self.grid_live = live;
        self.keys = view.keys;
        self.event_ids = view.event_ids;
    }

    /// The details follow the grid's selection.
    fn observe_grid(&mut self, cx: &mut gpui::Context<Self>) {
        self.grid_observer = self.grid.as_ref().map(|grid| {
            let state = grid.read(cx).state.clone();
            cx.observe(&state, |_, _, cx| cx.notify())
        });
    }

    fn set_view(&mut self, view: View, cx: &mut gpui::Context<Self>) {
        if self.view != view {
            self.view = view;
            self.reset_grid();
            self.refresh_view(cx);
            cx.notify();
        }
    }

    fn selected_event(&self, cx: &gpui::App) -> Option<ProfilerEvent> {
        let row = crate::tool_dialog::selected_source_row(self.grid.as_ref()?, cx)?;
        let id = *self.event_ids.get(row)?;
        lock(&self.buffer).event(id).cloned()
    }

    /// An error in words, naming the permissions when one is missing.
    fn explain(&self, error: &RunnerError, key: &'static str) -> String {
        let mut message = format(key, &[("error", &error.to_string())]);
        if error.is_missing_permission() {
            message.push_str("\n\n");
            message.push_str(&text(match self.scope {
                Some(ProfilerScope::Database) => "explorer.query_profiler.permission_database",
                _ => "explorer.query_profiler.permission_server",
            }));
        }
        message
    }

    /// Open a captured statement in a query tab on the database it ran in.
    fn open_in_editor(&mut self, event: &ProfilerEvent, cx: &mut gpui::Context<Self>) {
        let mut profile = self.context.profile.clone();
        if let Some(database) = &event.database {
            profile.database = Some(database.clone());
        }
        cx.emit(ToolDialogEvent::ScriptToEditorForProfile {
            sql: profiler::editable_query(&event.text).unwrap_or_else(|| event.text.clone()),
            profile: Box::new(profile),
        });
    }

    fn script(&mut self, sql: String, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::ScriptToEditorForProfile {
            sql,
            profile: Box::new(self.context.profile.clone()),
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save(&mut self, csv: bool, cx: &mut gpui::Context<Self>) {
        let name = if csv {
            "profiler-capture.csv"
        } else {
            "profiler-capture.json"
        };
        let buffer = self.buffer.clone();
        let connection = self
            .opened_from
            .clone()
            .unwrap_or_else(|| self.context.profile.name.clone());
        let (template, filter) = (self.capture_template, self.capture_filter.clone());
        let counts = self.counts;
        let generation = self.generation;
        let directory = dirs::document_dir().unwrap_or_else(|| ".".into());
        let chosen = cx.prompt_for_new_path(&directory, Some(name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let target = path.clone();
            let written = cx
                .background_spawn(async move {
                    let shared: Vec<Arc<ProfilerEvent>> =
                        lock(&buffer).events().iter().cloned().collect();
                    let events: Vec<ProfilerEvent> =
                        shared.iter().map(|event| (**event).clone()).collect();
                    let body = if csv {
                        profiler::events_to_csv(&events)
                    } else {
                        CaptureFile::new(connection, template, filter, counts.missed, events)
                            .with_counts(counts)
                            .to_json()
                    };
                    crate::fs_safe::write_atomic(&target, body.as_bytes())
                })
                .await;
            this.update(cx, |this, cx| {
                let path = path.display().to_string();
                this.notice = Some(match written {
                    Ok(()) => {
                        if !csv && this.generation == generation && this.phase == Phase::Finished {
                            this.unsaved = false;
                        }
                        (
                            StatusLevel::Info,
                            format("explorer.query_profiler.saved", &[("path", &path)]),
                        )
                    }
                    Err(error) => (
                        StatusLevel::Error,
                        format(
                            "explorer.query_profiler.save_failed",
                            &[("path", &path), ("error", &error.to_string())],
                        ),
                    ),
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_file(&mut self, cx: &mut gpui::Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(text("explorer.query_profiler.open_prompt").into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let opened = cx
                .background_spawn(async move { read_capture_file(&path) })
                .await;
            this.update(cx, |this, cx| {
                match opened {
                    Ok(file) => this.show_file(file, cx),
                    Err(message) => this.notice = Some((StatusLevel::Error, message.text())),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn show_file(&mut self, file: CaptureFile, cx: &mut gpui::Context<Self>) {
        // A capture may have been started while the file was being picked.
        if !matches!(self.phase, Phase::Setup | Phase::Finished) {
            return;
        }
        self.generation += 1;
        self.source = None;
        self.notice = None;
        self.leftover_sql = None;
        self.unsaved = false;
        self.capture_template = file.template;
        self.capture_filter = file.filter;
        self.opened_from = Some(file.connection);
        self.buffer = Arc::new(Mutex::new(CaptureBuffer::from_file(
            file.events,
            CaptureCounts {
                missed: file.missed,
                let_go: file.let_go,
                unreadable: file.unreadable,
                ..Default::default()
            },
        )));
        self.reset_grid();
        self.settle(cx);
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.windowed {
            window.remove_window();
        } else {
            cx.emit(ToolDialogEvent::Close);
        }
    }
}

/// Why a capture file did not open, turned into words on the UI thread.
#[cfg(not(target_arch = "wasm32"))]
enum OpenError {
    Read(String),
    TooLarge,
    File(profiler::CaptureFileError),
}

#[cfg(not(target_arch = "wasm32"))]
impl OpenError {
    fn text(&self) -> String {
        match self {
            Self::Read(error) => format("explorer.query_profiler.open_failed", &[("error", error)]),
            Self::TooLarge => text("explorer.query_profiler.open_too_large"),
            Self::File(profiler::CaptureFileError::NotACapture) => {
                text("explorer.query_profiler.open_not_a_capture")
            }
            Self::File(profiler::CaptureFileError::Newer) => {
                text("explorer.query_profiler.open_newer")
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn read_capture_file(path: &std::path::Path) -> Result<CaptureFile, OpenError> {
    let read_error = |error: std::io::Error| OpenError::Read(error.to_string());
    let size = std::fs::metadata(path).map_err(read_error)?.len();
    if size > profiler::MAX_CAPTURE_FILE_BYTES {
        return Err(OpenError::TooLarge);
    }
    let body = std::fs::read_to_string(path).map_err(read_error)?;
    CaptureFile::from_json(&body).map_err(OpenError::File)
}

fn lock(buffer: &Mutex<CaptureBuffer>) -> std::sync::MutexGuard<'_, CaptureBuffer> {
    buffer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn filter_label(field: FilterField) -> &'static str {
    match field {
        FilterField::Database => "explorer.query_profiler.filter_database",
        FilterField::Application => "explorer.query_profiler.filter_application",
        FilterField::Login => "explorer.query_profiler.filter_login",
        FilterField::Host => "explorer.query_profiler.filter_host",
        FilterField::Text => "explorer.query_profiler.filter_text",
    }
}

fn template_keys(template: ProfilerTemplate) -> (&'static str, &'static str) {
    match template {
        ProfilerTemplate::Queries => (
            "explorer.query_profiler.template_queries",
            "explorer.query_profiler.template_queries_hint",
        ),
        ProfilerTemplate::Statements => (
            "explorer.query_profiler.template_statements",
            "explorer.query_profiler.template_statements_hint",
        ),
        ProfilerTemplate::Problems => (
            "explorer.query_profiler.template_problems",
            "explorer.query_profiler.template_problems_hint",
        ),
    }
}

fn column(key: &'static str, data_type: &str) -> ResultColumn {
    ResultColumn {
        name: text(key),
        data_type: data_type.to_string(),
        nullable: true,
    }
}

/// Column headers, translated on the UI thread before the work leaves it.
fn labels(view: View) -> Vec<ResultColumn> {
    const MILLIS: &str = "decimal(18,3)";
    // The statement comes right after its measurements, in view without
    // scrolling; where it came from follows.
    match view {
        View::Events => vec![
            column("explorer.query_profiler.column_time", "nvarchar"),
            column("explorer.query_profiler.column_event", "nvarchar"),
            column("explorer.query_profiler.column_duration", MILLIS),
            column("explorer.query_profiler.column_cpu", MILLIS),
            column("explorer.query_profiler.column_reads", "bigint"),
            column("explorer.query_profiler.column_rows", "bigint"),
            column("explorer.query_profiler.column_statement", "nvarchar"),
            column("explorer.query_profiler.column_application", "nvarchar"),
            column("explorer.query_profiler.column_database", "nvarchar"),
            column("explorer.query_profiler.column_login", "nvarchar"),
            column("explorer.query_profiler.column_host", "nvarchar"),
            column("explorer.query_profiler.column_session", "bigint"),
            column("explorer.query_profiler.column_writes", "bigint"),
        ],
        View::Statements => vec![
            column("explorer.query_profiler.column_runs", "bigint"),
            column("explorer.query_profiler.column_burst", "bigint"),
            column("explorer.query_profiler.column_total", MILLIS),
            column("explorer.query_profiler.column_average", MILLIS),
            column("explorer.query_profiler.column_statement", "nvarchar"),
            column("explorer.query_profiler.column_longest", MILLIS),
            column("explorer.query_profiler.column_cpu", MILLIS),
            column("explorer.query_profiler.column_reads", "bigint"),
        ],
    }
}

struct ViewRequest {
    view: View,
    filter: EventFilter,
    limit: usize,
    labels: Vec<ResultColumn>,
}

impl ViewRequest {
    fn compute(self, buffer: &Mutex<CaptureBuffer>) -> ViewData {
        // Take the list and let go: filtering and grouping it can take a
        // while, and drawing waits for the same lock.
        let (counts, events) = {
            let buffer = lock(buffer);
            let events: Vec<Arc<ProfilerEvent>> = buffer.events().iter().cloned().collect();
            (buffer.counts(), events)
        };
        let matching = events
            .iter()
            .map(Arc::as_ref)
            .filter(|event| self.filter.matches(event));
        let mut data = ViewData {
            columns: self.labels,
            rows: Vec::new(),
            keys: Vec::new(),
            event_ids: Vec::new(),
            matched: 0,
            counts,
        };
        match self.view {
            View::Events => {
                let matching: Vec<&ProfilerEvent> = matching.collect();
                data.matched = matching.len();
                for event in matching.into_iter().rev().take(self.limit) {
                    data.rows.push(event_row(event));
                    data.keys.push(event.id);
                    data.event_ids.push(event.id);
                }
                drop_unmeasured_columns(&mut data);
            }
            View::Statements => {
                let groups = profiler::group_events(matching);
                data.matched = groups.len();
                for group in groups.into_iter().take(self.limit) {
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    std::hash::Hash::hash(&group.statement, &mut hasher);
                    data.keys.push(std::hash::Hasher::finish(&hasher));
                    data.event_ids.push(group.last_event_id);
                    data.rows.push(vec![
                        CellValue::I64(i64::try_from(group.runs).unwrap_or(i64::MAX)),
                        CellValue::I64(i64::try_from(group.longest_burst).unwrap_or(i64::MAX)),
                        millis(Some(group.total_duration_us)),
                        millis(Some(group.average_duration_us())),
                        CellValue::String(one_line(&group.statement)),
                        millis(Some(group.max_duration_us)),
                        millis(Some(group.total_cpu_us)),
                        CellValue::I64(group.total_reads),
                    ]);
                }
            }
        }
        data
    }
}

fn event_row(event: &ProfilerEvent) -> Vec<CellValue> {
    let number = |value: Option<i64>| value.map_or(CellValue::Null, CellValue::I64);
    let word = |value: &Option<String>| value.clone().map_or(CellValue::Null, CellValue::String);
    vec![
        CellValue::String(clock_time(event)),
        CellValue::String(event.name.clone()),
        millis(event.duration_us),
        millis(event.cpu_us),
        number(event.logical_reads),
        number(event.row_count),
        CellValue::String(headline(event)),
        word(&event.application),
        word(&event.database),
        word(&event.login),
        word(&event.host),
        number(event.session_id),
        number(event.writes),
    ]
}

/// Errors, deadlocks and health events carry no reads or row counts; columns
/// that would hold nothing but NULL only push the text out of view.
fn drop_unmeasured_columns(data: &mut ViewData) {
    let keep: Vec<bool> = data
        .columns
        .iter()
        .enumerate()
        .map(|(index, column)| {
            column.data_type == "nvarchar"
                || data
                    .rows
                    .iter()
                    .any(|row| !matches!(row.get(index), None | Some(CellValue::Null)))
        })
        .collect();
    let mut kept = keep.iter();
    data.columns
        .retain(|_| kept.next().copied().unwrap_or(true));
    for row in &mut data.rows {
        let mut kept = keep.iter();
        row.retain(|_| kept.next().copied().unwrap_or(true));
    }
}

/// What the Statement column shows: an error leads with what went wrong, since
/// the statement alone would make a list of failures unreadable.
fn headline(event: &ProfilerEvent) -> String {
    let message = event
        .fields
        .iter()
        .find(|(name, _)| name == "message")
        .map(|(_, message)| message.as_str());
    match (event.error_number, message) {
        (Some(number), Some(message)) => {
            one_line(&format!("{number}: {message} \u{2014} {}", event.text))
        }
        _ => one_line(&event.text),
    }
}

fn millis(value: Option<i64>) -> CellValue {
    value.map_or(CellValue::Null, |us| CellValue::F64(us as f64 / 1_000.0))
}

/// Local time of day, to the millisecond.
fn clock_time(event: &ProfilerEvent) -> String {
    event.time().map_or_else(
        || event.timestamp.clone(),
        |time| {
            time.with_timezone(&chrono::Local)
                .format("%H:%M:%S%.3f")
                .to_string()
        },
    )
}

fn one_line(text: &str) -> String {
    let mut out = String::new();
    for (count, ch) in text.chars().enumerate() {
        if count >= CELL_CHARS {
            out.push('…');
            break;
        }
        if ch.is_whitespace() {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

impl gpui::Focusable for QueryProfilerPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl QueryProfilerPane {
    fn note(&self, body: impl Into<SharedString>) -> gpui::Div {
        div()
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .whitespace_normal()
            .child(body.into())
    }

    fn code_box(&self, id: &'static str, body: String) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(6.0)))
            .bg(Theme::panel_bg())
            .p(px(Theme::scaled(8.0)))
            .font_family(Theme::editor_font_family())
            .text_size(px(Theme::font_size_ratio(0.85)))
            .whitespace_normal()
            .child(body)
    }

    fn render_notice(&self, cx: &mut gpui::Context<Self>) -> Option<gpui::Div> {
        let (level, message) = self.notice.clone()?;
        let color = match level {
            StatusLevel::Error => Theme::error(),
            StatusLevel::Warning => Theme::warning(),
            _ => Theme::text(),
        };
        let s = Theme::scaled;
        Some(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_color(color)
                        .text_size(px(Theme::font_size_ratio(0.9)))
                        .whitespace_normal()
                        .child(message),
                )
                .children(self.leftover_sql.clone().map(|sql| {
                    Button::new("qp-leftover")
                        .small()
                        .label(text("explorer.query_profiler.script_removal_button"))
                        .on_click(cx.listener(move |this, _, _, cx| this.script(sql.clone(), cx)))
                })),
        )
    }

    fn render_setup(&mut self, cx: &mut gpui::Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let busy = self.phase == Phase::Starting;
        let database_scope = self.scope == Some(ProfilerScope::Database);
        let field = |key: &'static str, input: &Entity<InputState>, disabled: bool| {
            crate::form_controls::labeled_row(
                text(key),
                crate::form_controls::field(
                    div()
                        .w(px(s(220.0)))
                        .child(Input::new(input).small().disabled(disabled)),
                ),
            )
        };
        let templates =
            div()
                .flex()
                .flex_row()
                .gap(px(s(6.0)))
                .children(ProfilerTemplate::ALL.map(|template| {
                    Button::new(SharedString::from(template.id()))
                        .small()
                        .when(self.template == template, |b| b.primary())
                        .label(text(template_keys(template).0))
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.template = template;
                            cx.notify();
                        }))
                }));
        let left = div()
            .id("qp-setup-fields")
            // Room for a label column and a field column.
            .w(px(s(crate::form_controls::LABEL_MIN_W
                + crate::form_controls::LABEL_GAP
                + crate::form_controls::FIELD_MIN_W
                + 12.0)))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(templates)
            .child(self.note(text(template_keys(self.template).1)))
            .children((!database_scope).then(|| {
                field(
                    "explorer.query_profiler.filter_database",
                    &self.inputs.database,
                    busy,
                )
            }))
            .child(field(
                "explorer.query_profiler.filter_application",
                &self.inputs.application,
                busy,
            ))
            .child(field(
                "explorer.query_profiler.filter_login",
                &self.inputs.login,
                busy,
            ))
            .child(field(
                "explorer.query_profiler.filter_host",
                &self.inputs.host,
                busy,
            ))
            .child(field(
                "explorer.query_profiler.filter_text",
                &self.inputs.text,
                busy,
            ))
            .child(field(
                "explorer.query_profiler.filter_min_duration",
                &self.inputs.min_duration,
                busy || self.template == ProfilerTemplate::Problems,
            ))
            .child(field(
                "explorer.query_profiler.stop_after",
                &self.inputs.minutes,
                busy,
            ))
            .child(field(
                "explorer.query_profiler.keep_last",
                &self.inputs.keep,
                busy,
            ));

        let (script, script_error) = match self.plan(cx) {
            Ok(plan) => (plan.start_sql, None),
            Err(error) => (String::new(), Some(error)),
        };
        let script_for_copy = script.clone();
        let script_box = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(text("explorer.query_profiler.script_heading")),
                    )
                    .child(
                        Button::new("qp-copy-script")
                            .small()
                            .ghost()
                            .label(text("explorer.query_profiler.copy_script_button"))
                            .disabled(script.is_empty())
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    script_for_copy.clone(),
                                ));
                            }),
                    ),
            )
            .child(match script_error {
                Some(error) => div()
                    .text_color(Theme::error())
                    .whitespace_normal()
                    .child(error)
                    .into_any_element(),
                None => self.code_box("qp-script", script).into_any_element(),
            })
            .child(self.note(text("explorer.query_profiler.script_note")));

        let selected = self.selected_session(cx);
        let ours = selected
            .as_ref()
            .is_some_and(|name| name.starts_with(PROFILER_SESSION_PREFIX));
        let sessions_body = if let Some(error) = &self.sessions_error {
            div()
                .text_color(Theme::error())
                .whitespace_normal()
                .child(self.explain(error, "explorer.query_profiler.sessions_failed"))
                .into_any_element()
        } else if self.sessions_loading {
            self.note(text("explorer.query_profiler.sessions_loading"))
                .into_any_element()
        } else if let Some(grid) = &self.sessions_grid {
            div()
                .size_full()
                .border_1()
                .border_color(Theme::border())
                .rounded(px(s(6.0)))
                .child(grid.clone())
                .into_any_element()
        } else {
            self.note(text("explorer.query_profiler.sessions_empty"))
                .into_any_element()
        };
        let sessions = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(
                        div()
                            .flex_1()
                            .child(text("explorer.query_profiler.sessions_heading")),
                    )
                    .child(
                        Button::new("qp-refresh-sessions")
                            .small()
                            .label(text("explorer.query_profiler.refresh_sessions_button"))
                            .disabled(self.sessions_loading || busy)
                            .on_click(cx.listener(|this, _, _, cx| this.load_sessions(cx))),
                    )
                    .child(
                        Button::new("qp-remove-session")
                            .small()
                            .label(text("explorer.query_profiler.script_removal_button"))
                            .tooltip(text("explorer.query_profiler.script_removal_hint"))
                            .disabled(!ours || busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let (Some(scope), Some(name)) =
                                    (this.scope, this.selected_session(cx))
                                {
                                    this.script(profiler::drop_session_sql(scope, &name), cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("qp-watch")
                            .small()
                            .label(text("explorer.query_profiler.watch_button"))
                            .disabled(selected.is_none() || busy)
                            .on_click(cx.listener(|this, _, _, cx| this.watch(cx))),
                    ),
            )
            .child(div().flex_1().min_h(px(0.0)).child(sessions_body))
            .child(self.note(text("explorer.query_profiler.watch_note")));

        div()
            .size_full()
            .flex()
            .flex_row()
            .gap(px(s(16.0)))
            .child(left)
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .flex()
                    .flex_col()
                    .gap(px(s(12.0)))
                    .child(script_box)
                    .child(sessions),
            )
    }

    fn status_line(&self) -> String {
        let counts = self.counts;
        let mut parts = vec![match self.phase {
            Phase::Starting => text("explorer.query_profiler.status_starting"),
            Phase::Stopping => text("explorer.query_profiler.status_stopping"),
            Phase::Live if self.failed_reads > 0 => text("explorer.query_profiler.status_retrying"),
            Phase::Live if self.paused => text("explorer.query_profiler.status_paused"),
            Phase::Live => {
                let left = self
                    .ends_at
                    .map_or(0, |end| (end - chrono::Utc::now()).num_seconds().max(0));
                format(
                    "explorer.query_profiler.status_live",
                    &[("time", &std::format!("{}:{:02}", left / 60, left % 60))],
                )
            }
            Phase::Setup | Phase::Finished => match &self.opened_from {
                Some(connection) => format(
                    "explorer.query_profiler.status_opened",
                    &[("connection", connection)],
                ),
                None => text("explorer.query_profiler.status_finished"),
            },
        }];
        parts.push(format(
            "explorer.query_profiler.count_events",
            &[("count", &counts.kept.to_string())],
        ));
        let mut count = |key: &'static str, value: u64| {
            if value > 0 {
                parts.push(format(key, &[("count", &value.to_string())]));
            }
        };
        count("explorer.query_profiler.count_missed", counts.missed);
        count("explorer.query_profiler.count_let_go", counts.let_go);
        count("explorer.query_profiler.count_skipped", counts.skipped);
        count(
            "explorer.query_profiler.count_unreadable",
            counts.unreadable,
        );
        if self.matched > self.keys.len() {
            parts.push(format(
                "explorer.query_profiler.count_shown",
                &[
                    ("shown", &self.keys.len().to_string()),
                    ("matched", &self.matched.to_string()),
                ],
            ));
        }
        parts.join(" · ")
    }

    fn render_capture(&mut self, cx: &mut gpui::Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let live = self.phase == Phase::Live;
        let paused = self.paused;
        let view_button = |view: View, key: &'static str, id: &'static str| {
            Button::new(id)
                .small()
                .when(self.view == view, |b| b.primary())
                .label(text(key))
                .on_click(cx.listener(move |this, _, _, cx| this.set_view(view, cx)))
        };
        let events_button = view_button(
            View::Events,
            "explorer.query_profiler.view_events",
            "qp-view-events",
        );
        let statements_button = view_button(
            View::Statements,
            "explorer.query_profiler.view_statements",
            "qp-view-statements",
        );
        let mut toolbar = div().flex().flex_row().items_center().gap(px(s(6.0)));
        if self.phase != Phase::Finished {
            toolbar = toolbar
                .child(
                    Button::new("qp-stop")
                        .small()
                        .primary()
                        .label(text("explorer.query_profiler.stop_button"))
                        .disabled(!live)
                        .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                )
                .child(
                    Button::new("qp-pause")
                        .small()
                        .label(text(if paused {
                            "explorer.query_profiler.resume_button"
                        } else {
                            "explorer.query_profiler.pause_button"
                        }))
                        .disabled(!live)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.paused = !this.paused;
                            cx.notify();
                        })),
                );
        }
        let toolbar = toolbar
            .child(
                Button::new("qp-clear")
                    .small()
                    .label(text("explorer.query_profiler.clear_button"))
                    .disabled(self.counts.kept == 0 || self.phase == Phase::Stopping)
                    .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
            )
            .child(div().w(px(s(12.0))))
            .child(events_button)
            .child(statements_button)
            .child(div().flex_1())
            .child(
                div()
                    .w(px(s(280.0)))
                    .child(Input::new(&self.inputs.quick).small().cleanable(true)),
            );

        let body = match &self.grid {
            Some(grid) => div().size_full().child(grid.clone()).into_any_element(),
            None => div()
                .p(px(s(12.0)))
                .child(self.note(text(if self.counts.kept > 0 {
                    "explorer.query_profiler.empty_filtered"
                } else if self.phase == Phase::Finished {
                    "explorer.query_profiler.empty_finished"
                } else {
                    "explorer.query_profiler.empty_waiting"
                })))
                .into_any_element(),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(toolbar)
            .child(self.note(self.status_line()))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .child(body),
            )
            .children(
                self.selected_event(cx)
                    .map(|event| self.render_details(event, cx)),
            )
    }

    fn render_details(&self, event: ProfilerEvent, cx: &mut gpui::Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let mut facts: Vec<String> = Vec::new();
        if let Some(object) = &event.object_name {
            facts.push(format(
                "explorer.query_profiler.detail_object",
                &[("name", object)],
            ));
        }
        if let Some(number) = event.error_number {
            facts.push(format(
                "explorer.query_profiler.detail_error",
                &[("number", &number.to_string())],
            ));
        }
        facts.extend(
            event
                .fields
                .iter()
                .map(|(name, value)| std::format!("{name}: {}", one_line(value))),
        );
        let note = if event.text_cut {
            Some("explorer.query_profiler.detail_cut")
        } else if profiler::is_masked_by_server(&event.text) {
            Some("explorer.query_profiler.detail_masked")
        } else {
            None
        };
        let copy = event.text.clone();
        let name = event.name.clone();
        div()
            .flex_none()
            .h(px(s(200.0)))
            .flex()
            .flex_col()
            .gap(px(s(4.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(
                        div()
                            .flex_1()
                            .child(std::format!("{} · {name}", clock_time(&event))),
                    )
                    .child(
                        Button::new("qp-copy-text")
                            .small()
                            .label(text("explorer.query_profiler.copy_text_button"))
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                    copy.clone(),
                                ));
                            }),
                    )
                    .child(
                        Button::new("qp-open-editor")
                            .small()
                            .label(text("explorer.query_profiler.open_editor_button"))
                            .disabled(event.text.is_empty())
                            .on_click({
                                let event = event.clone();
                                cx.listener(move |this, _, _, cx| this.open_in_editor(&event, cx))
                            }),
                    ),
            )
            .children((!facts.is_empty()).then(|| self.note(facts.join(" · "))))
            .children(note.map(|key| self.note(text(key))))
            .child(self.code_box("qp-detail-text", event.text))
    }
}

impl Render for QueryProfilerPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let setup = matches!(self.phase, Phase::Setup | Phase::Starting);
        let body = if setup {
            self.render_setup(cx)
        } else {
            self.render_capture(cx)
        };
        let notice = self.render_notice(cx);
        self.frame.set_dirty(self.unsaved || !setup);
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("query-profiler", |this: &mut Self| &mut this.frame)
            .title(format(
                "explorer.query_profiler.title",
                &[("connection", &self.context.profile.name)],
            ))
            .easy_close(true)
            .windowed(self.windowed)
            .key_context("QueryProfiler")
            .track_focus(&focus_handle)
            .on_close(|this, window, cx| this.close(window, cx))
            .bare_body()
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .p(px(s(14.0)))
                    .child(div().flex_1().min_h(px(0.0)).child(body))
                    // Below the body: a message arriving mid-capture must not
                    // push Stop out from under the pointer.
                    .children(notice),
            );
        #[cfg(not(target_arch = "wasm32"))]
        {
            if matches!(self.phase, Phase::Setup | Phase::Finished) {
                dialog = dialog.leading_button(
                    Button::new("qp-open")
                        .label(text("explorer.query_profiler.open_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.open_file(cx))),
                );
            }
            if !setup {
                let empty = self.counts.kept == 0;
                dialog = dialog
                    .leading_button(
                        Button::new("qp-save")
                            .label(text("explorer.query_profiler.save_button"))
                            .tooltip(text("explorer.query_profiler.save_hint"))
                            .disabled(empty)
                            .on_click(cx.listener(|this, _, _, cx| this.save(false, cx))),
                    )
                    .leading_button(
                        Button::new("qp-save-csv")
                            .label(text("explorer.query_profiler.save_csv_button"))
                            .tooltip(text("explorer.query_profiler.save_hint"))
                            .disabled(empty)
                            .on_click(cx.listener(|this, _, _, cx| this.save(true, cx))),
                    );
            }
        }
        dialog = match self.phase {
            Phase::Setup | Phase::Starting => dialog.button(
                Button::new("qp-start")
                    .primary()
                    .label(text(if self.phase == Phase::Starting {
                        "explorer.query_profiler.starting_button"
                    } else {
                        "explorer.query_profiler.start_button"
                    }))
                    .disabled(
                        self.phase == Phase::Starting
                            || self.scope.is_none()
                            || self.plan(cx).is_err(),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.start(cx))),
            ),
            Phase::Finished => dialog.button(
                Button::new("qp-new")
                    .primary()
                    .label(text("explorer.query_profiler.new_capture_button"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        // A filter typed for the last capture would hide
                        // the next one's events.
                        this.inputs
                            .quick
                            .update(cx, |input, cx| input.set_value("", window, cx));
                        this.new_capture(cx);
                    })),
            ),
            Phase::Live | Phase::Stopping => dialog,
        };
        dialog.build(self, window, cx)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use sqlly_core::{ConnectionProfile, DatabaseType, StudioResult};
    use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle};

    /// A server with one event session at most. Every read of the ring finds
    /// one more event than the last.
    #[derive(Default)]
    struct FakeServer {
        ran: Mutex<Vec<String>>,
        session: AtomicBool,
        reads: std::sync::atomic::AtomicU64,
        refuse_start: bool,
        refuse_drop: bool,
    }

    impl FakeServer {
        fn answer(&self, sql: &str) -> Result<Vec<Vec<CellValue>>, String> {
            self.ran.lock().unwrap().push(sql.to_string());
            if sql.contains("CREATE EVENT SESSION") {
                if self.refuse_start {
                    return Err("User does not have permission to perform this action.".into());
                }
                self.session.store(true, Ordering::SeqCst);
                Ok(Vec::new())
            } else if sql.contains("DROP EVENT SESSION") {
                if self.refuse_drop {
                    return Err("connection lost".into());
                }
                self.session.store(false, Ordering::SeqCst);
                Ok(Vec::new())
            } else if sql.contains("target_data") {
                if !self.session.load(Ordering::SeqCst) {
                    return Ok(Vec::new());
                }
                let count = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
                let events: String = (1..=count)
                    .map(|n| {
                        std::format!(
                            "<event name=\"rpc_completed\" timestamp=\"2026-12-24T09:00:00.{n:03}Z\">\
                             <data name=\"duration\"><value>1500</value></data>\
                             <data name=\"statement\"><value>exec sp_executesql N'SELECT * FROM Orders WHERE Id=@id',N'@id int',@id={n}</value></data>\
                             <action name=\"event_sequence\"><value>{n}</value></action>\
                             <action name=\"session_id\"><value>55</value></action>\
                             <action name=\"database_name\"><value>Shop</value></action></event>"
                        )
                    })
                    .collect();
                Ok(vec![vec![
                    CellValue::String(std::format!(
                        "<RingBufferTarget truncated=\"0\" totalEventsProcessed=\"{count}\">{events}</RingBufferTarget>"
                    )),
                    CellValue::I64(0),
                ]])
            } else {
                Ok(vec![vec![
                    CellValue::String("SQLly_Profiler_old".into()),
                    CellValue::String("2026-12-24 08:00:00".into()),
                ]])
            }
        }

        fn ran(&self, part: &str) -> usize {
            let ran = self.ran.lock().unwrap();
            ran.iter().filter(|sql| sql.contains(part)).count()
        }
    }

    #[async_trait::async_trait]
    impl QueryExecutor for FakeServer {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            sql: &str,
            _: usize,
        ) -> StudioResult<QueryHandle> {
            let (tx, events) = tokio::sync::mpsc::channel(4);
            match self.answer(sql) {
                Ok(rows) => {
                    let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
                    let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
                }
                Err(message) => {
                    let _ = tx.send(QueryEvent::Error { message }).await;
                }
            }
            Ok(QueryHandle {
                task_id: "fake".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    fn open<'a>(
        server: &Arc<FakeServer>,
        refusal: StartRefusal,
        cx: &'a mut gpui::TestAppContext,
    ) -> (Entity<QueryProfilerPane>, &'a mut gpui::VisualTestContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let mut context = crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer);
        context.services.queries = server.clone();
        let (pane, cx) = cx.add_window_view(|window, cx| {
            QueryProfilerPane::new(context, refusal, Some("Shop".into()), window, cx)
        });
        cx.run_until_parked();
        (pane, cx)
    }

    fn allowed() -> StartRefusal {
        std::rc::Rc::new(|_, _| None)
    }

    fn pass(cx: &mut gpui::VisualTestContext, millis: u64) {
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(millis));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_capture_runs_from_start_to_a_removed_session(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer::default());
        let (pane, cx) = open(&server, allowed(), cx);
        pane.update(cx, |pane, cx| {
            let shown = pane.plan(cx).unwrap().start_sql;
            assert!(shown.contains("[database_name],N'Shop'"));
            pane.start(cx);
        });
        cx.run_until_parked();
        // Exactly the script that was on screen ran.
        assert_eq!(server.ran("[database_name],N'Shop'"), 1);
        pass(cx, POLL_MILLIS + 50);
        pane.update(cx, |pane, cx| {
            assert_eq!(pane.phase, Phase::Live);
            assert_eq!(pane.counts.kept, 2);
            assert_eq!(pane.counts.missed, 0);
            assert!(pane.grid.is_some());
            pane.stop(cx);
        });
        pass(cx, LAST_READ_MILLIS + 50);
        pass(cx, POLL_MILLIS + 50);
        pane.update(cx, |pane, cx| {
            assert_eq!(pane.phase, Phase::Finished);
            assert!(pane.counts.kept >= 3, "the last read is kept");
            assert!(pane.unsaved);
            pane.set_view(View::Statements, cx);
        });
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.matched, 1, "one repeated statement")
        });
        assert!(!server.session.load(Ordering::SeqCst));
        let reads = server.ran("target_data");
        pass(cx, POLL_MILLIS * 5);
        assert_eq!(server.ran("target_data"), reads, "polling has ended");
    }

    #[gpui::test]
    fn closing_the_window_mid_capture_removes_the_session(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer::default());
        let (pane, cx) = open(&server, allowed(), cx);
        pane.update(cx, |pane, cx| pane.start(cx));
        cx.run_until_parked();
        assert!(server.session.load(Ordering::SeqCst));
        let cleanup = pane.update(cx, |pane, _| pane.abandon());
        crate::tokio_handle().block_on(cleanup.expect("a session to remove"));
        assert!(!server.session.load(Ordering::SeqCst));
        assert!(
            pane.update(cx, |pane, _| pane.abandon()).is_none(),
            "removed once"
        );
    }

    #[gpui::test]
    fn a_refused_connection_runs_nothing_but_may_watch(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer::default());
        server.session.store(true, Ordering::SeqCst);
        let refusal: StartRefusal = std::rc::Rc::new(|_, _| Some("locked".into()));
        let (pane, cx) = open(&server, refusal, cx);
        pane.update(cx, |pane, cx| {
            pane.start(cx);
            assert_eq!(pane.phase, Phase::Setup);
            assert_eq!(
                pane.notice.as_ref().map(|(_, text)| text.as_str()),
                Some("locked")
            );
            let grid = pane.sessions_grid.clone().expect("a running session");
            let state = grid.read(cx).state.clone();
            state.update(cx, |state, _| {
                state.selection = sqlly_datatable::Selection::Row(0)
            });
            pane.watch(cx);
            assert_eq!(pane.phase, Phase::Live);
        });
        cx.run_until_parked();
        pane.update(cx, |pane, cx| pane.stop(cx));
        pass(cx, LAST_READ_MILLIS + 50);
        pane.read_with(cx, |pane, _| assert_eq!(pane.phase, Phase::Finished));
        assert_eq!(server.ran("CREATE EVENT SESSION"), 0);
        assert_eq!(
            server.ran("DROP EVENT SESSION"),
            0,
            "a watched session stays"
        );
    }

    #[gpui::test]
    fn a_missing_permission_is_named_and_setup_stays(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer {
            refuse_start: true,
            ..Default::default()
        });
        let (pane, cx) = open(&server, allowed(), cx);
        pane.update(cx, |pane, cx| pane.start(cx));
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.phase, Phase::Setup);
            let (_, message) = pane.notice.clone().unwrap();
            assert!(message.contains("ALTER ANY EVENT SESSION"), "{message}");
        });
    }

    #[gpui::test]
    fn a_session_that_cannot_be_removed_is_said_so(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer {
            refuse_drop: true,
            ..Default::default()
        });
        let (pane, cx) = open(&server, allowed(), cx);
        pane.update(cx, |pane, cx| pane.start(cx));
        cx.run_until_parked();
        pane.update(cx, |pane, cx| pane.stop(cx));
        pass(cx, LAST_READ_MILLIS + 50);
        pass(cx, 50);
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.phase, Phase::Finished);
            assert!(
                pane.leftover_sql
                    .as_ref()
                    .is_some_and(|sql| sql.contains("DROP EVENT SESSION"))
            );
        });
    }

    #[gpui::test]
    fn a_session_dropped_by_someone_else_ends_the_capture(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer::default());
        let (pane, cx) = open(&server, allowed(), cx);
        pane.update(cx, |pane, cx| pane.start(cx));
        cx.run_until_parked();
        server.session.store(false, Ordering::SeqCst);
        pass(cx, POLL_MILLIS + 50);
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.phase, Phase::Finished);
            assert!(pane.notice.is_some());
            assert_eq!(pane.counts.kept, 1, "what was captured stays");
            assert!(pane.source.is_none());
        });
        assert_eq!(
            server.ran("DROP EVENT SESSION"),
            1,
            "a stopped session still has a definition to remove"
        );
    }

    #[gpui::test]
    fn bad_fields_block_start_with_a_reason(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer::default());
        let (pane, cx) = open(&server, allowed(), cx);
        pane.update_in(cx, |pane, window, cx| {
            for (input, bad, good) in [
                (pane.inputs.minutes.clone(), "0", "15"),
                (pane.inputs.keep.clone(), "many", "10000"),
                (pane.inputs.min_duration.clone(), "-1", ""),
            ] {
                input.update(cx, |input, cx| input.set_value(bad, window, cx));
                assert!(pane.plan(cx).is_err(), "{bad}");
                input.update(cx, |input, cx| input.set_value(good, window, cx));
                assert!(pane.plan(cx).is_ok(), "{good}");
            }
        });
    }

    #[gpui::test]
    fn a_saved_capture_opens_without_a_server(cx: &mut gpui::TestAppContext) {
        let server = Arc::new(FakeServer::default());
        let (pane, cx) = open(&server, allowed(), cx);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("capture.json");
        let file = CaptureFile::new(
            "Shop Dev".into(),
            Some(ProfilerTemplate::Queries),
            ServerFilter::default(),
            3,
            vec![ProfilerEvent {
                text: "SELECT 1".into(),
                ..Default::default()
            }],
        );
        std::fs::write(&path, file.to_json()).unwrap();
        let Ok(opened) = read_capture_file(&path) else {
            panic!("the capture opens");
        };
        pane.update(cx, |pane, cx| pane.show_file(opened, cx));
        cx.run_until_parked();
        pane.read_with(cx, |pane, _| {
            assert_eq!(pane.phase, Phase::Finished);
            assert_eq!((pane.counts.kept, pane.counts.missed), (1, 3));
            assert!(pane.status_line().contains("Shop Dev"));
        });
        std::fs::write(&path, "[]").unwrap();
        assert!(matches!(
            read_capture_file(&path),
            Err(OpenError::File(profiler::CaptureFileError::NotACapture))
        ));
    }

    #[test]
    fn cells_hold_one_short_line() {
        assert_eq!(one_line("SELECT\n\t 1  ;"), "SELECT 1 ;");
        assert_eq!(one_line(&"é".repeat(1_000)).chars().count(), CELL_CHARS + 1);
    }

    #[test]
    fn failures_lead_with_the_message_and_skip_empty_measurements() {
        let event = ProfilerEvent {
            name: "error_reported".into(),
            text: "SELECT 1/0".into(),
            error_number: Some(8134),
            fields: vec![("message".into(), "Divide by zero".into())],
            ..Default::default()
        };
        assert_eq!(headline(&event), "8134: Divide by zero \u{2014} SELECT 1/0");
        let buffer = CaptureBuffer::from_file(vec![event], CaptureCounts::default());
        let data = ViewRequest {
            view: View::Events,
            filter: EventFilter::new(""),
            limit: 10,
            labels: labels(View::Events),
        }
        .compute(&Mutex::new(buffer));
        assert_eq!(data.columns.len(), data.rows[0].len());
        assert!(data.columns.iter().all(|c| c.data_type == "nvarchar"));
    }
}

//! Run SQL File — stream a script to the captured connection with review and progress.

use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, prelude::*, px, relative,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::{ConnectionProfile, DisplayMessage};
use sqlly_intel::query::safety::classify_select_only;
use sqlly_lang::sqllex::StreamSplitter;
use sqlly_lang::sqlmodel::Dialect;
use sqlly_services::mysql_definer::{DefinerMode, DefinerRewriter};
use sqlly_services::{
    ErrorDecision, OnError, ScriptCancel, ScriptOutcome, ScriptProgress, ScriptRunOptions,
    ScriptTransaction, ScriptUnitFailure, TransactionMode, open_script_file, run_script,
};
use tokio::sync::{mpsc, oneshot};

use crate::app::StatusLevel;
use crate::dialog::{Dialog, DialogFrame};
use crate::mutation_review::SafetyFeatures;
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

const BATCH_SIZE_MIN: usize = 1;
const BATCH_SIZE_MAX: usize = 500;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Setup,
    Review,
    Progress,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum OnErrorChoice {
    #[default]
    Ask,
    Stop,
    Continue,
}

impl OnErrorChoice {
    /// Order of the on-error select's labels.
    const ALL: [Self; 3] = [Self::Ask, Self::Stop, Self::Continue];

    fn from_row(row: Option<usize>) -> Self {
        row.and_then(|row| Self::ALL.get(row).copied())
            .unwrap_or(Self::Ask)
    }

    fn label(self) -> String {
        let key = match self {
            Self::Ask => "tools.run_sql_file.on_error_ask",
            Self::Stop => "tools.run_sql_file.on_error_stop",
            Self::Continue => "tools.run_sql_file.on_error_continue",
        };
        crate::localization::text(key)
    }

    fn to_on_error(self) -> OnError {
        match self {
            Self::Ask => OnError::Ask,
            Self::Stop => OnError::Stop,
            Self::Continue => OnError::Continue,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum TransactionChoice {
    #[default]
    None,
    Single,
}

impl TransactionChoice {
    /// Order of the transaction select's labels.
    const ALL: [Self; 2] = [Self::None, Self::Single];

    fn from_row(row: Option<usize>) -> Self {
        row.and_then(|row| Self::ALL.get(row).copied())
            .unwrap_or(Self::None)
    }

    fn label(self) -> String {
        let key = match self {
            Self::None => "tools.run_sql_file.transaction_none",
            Self::Single => "tools.run_sql_file.transaction_single",
        };
        crate::localization::text(key)
    }

    fn to_mode(self) -> TransactionMode {
        match self {
            Self::None => TransactionMode::None,
            Self::Single => TransactionMode::Single,
        }
    }
}

/// What to do with MySQL / MariaDB `DEFINER=` clauses before running.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum DefinerChoice {
    #[default]
    Keep,
    Strip,
    CurrentUser,
}

impl DefinerChoice {
    /// Order of the DEFINER select's labels.
    const ALL: [Self; 3] = [Self::Keep, Self::Strip, Self::CurrentUser];

    fn from_row(row: Option<usize>) -> Self {
        row.and_then(|row| Self::ALL.get(row).copied())
            .unwrap_or(Self::Keep)
    }

    fn label(self) -> String {
        let key = match self {
            Self::Keep => "tools.run_sql_file.definer_keep",
            Self::Strip => "tools.run_sql_file.definer_strip",
            Self::CurrentUser => "tools.run_sql_file.definer_current_user",
        };
        crate::localization::text(key)
    }

    /// The rewrite to apply; DEFINER clauses only exist in MySQL-family
    /// scripts, so other engines always run the file as written.
    fn to_mode(self, dialect: Dialect) -> Option<DefinerMode> {
        if dialect != Dialect::MySql {
            return None;
        }
        match self {
            Self::Keep => None,
            Self::Strip => Some(DefinerMode::Strip),
            Self::CurrentUser => Some(DefinerMode::CurrentUser),
        }
    }

    /// Review-page line for a script that holds `count` DEFINER clauses.
    fn review_line(self, count: usize) -> Option<String> {
        if count == 0 {
            return None;
        }
        let key = match self {
            Self::Keep => "tools.run_sql_file.review_definer_keep",
            Self::Strip => "tools.run_sql_file.review_definer_strip",
            Self::CurrentUser => "tools.run_sql_file.review_definer_current_user",
        };
        Some(crate::localization::format(
            key,
            &[("count", &count.to_string())],
        ))
    }
}

/// Form state for validation and execution options.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunSqlFileModel {
    pub path: String,
    pub on_error: OnErrorChoice,
    pub transaction: TransactionChoice,
    pub coalesce: bool,
    pub batch_size: usize,
    pub definer: DefinerChoice,
}

impl RunSqlFileModel {
    pub fn validate(&self) -> Result<(), String> {
        if self.path.trim().is_empty() {
            return Err(crate::localization::text(
                "tools.run_sql_file.file_required",
            ));
        }
        if self.batch_size < BATCH_SIZE_MIN || self.batch_size > BATCH_SIZE_MAX {
            return Err(crate::localization::format(
                "tools.run_sql_file.batch_size_invalid",
                &[
                    ("minimum", &BATCH_SIZE_MIN.to_string()),
                    ("maximum", &BATCH_SIZE_MAX.to_string()),
                ],
            ));
        }
        Ok(())
    }

    pub fn to_options(&self, dialect: Dialect, session_key: String) -> ScriptRunOptions {
        ScriptRunOptions {
            dialect,
            on_error: self.on_error.to_on_error(),
            transaction: self.transaction.to_mode(),
            coalesce_inserts: self.coalesce && dialect != Dialect::SqlServer,
            session_key,
            coalesce_max_rows: self.batch_size,
            coalesce_max_bytes: 1024 * 1024,
            definer: self.definer.to_mode(dialect),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct ScanSummary {
    units: usize,
    first_lines: String,
    has_go: bool,
    mutating_units: usize,
    total_bytes: u64,
    /// DEFINER clauses in the script (MySQL family only).
    definer_clauses: usize,
    /// Why the script cannot run as one transaction, if it cannot.
    single_refusal: Option<DisplayMessage>,
}

impl EventEmitter<ToolDialogEvent> for RunSqlFileDialog {}

pub struct RunSqlFileDialog {
    context: ToolDialogContext,
    /// Asked again when the run starts: an unlock can end meanwhile.
    production: crate::tool_dialog::ProductionLock,
    page: Page,
    model: RunSqlFileModel,
    /// The form as opened, or as last run without errors.
    saved_model: RunSqlFileModel,
    path_input: Entity<InputState>,
    on_error_select: Entity<SelectState<Vec<String>>>,
    transaction_select: Entity<SelectState<Vec<String>>>,
    definer_select: Entity<SelectState<Vec<String>>>,
    batch_input: Entity<InputState>,
    scan: Option<ScanSummary>,
    scanning: bool,
    run_blocked_reason: Option<String>,
    /// Why the last scan or run could not start or finish.
    error: Option<String>,
    running: bool,
    progress: Option<ScriptProgress>,
    failures: Vec<ScriptUnitFailure>,
    pending_failure: Option<(ScriptUnitFailure, oneshot::Sender<ErrorDecision>)>,
    last_summary: Option<String>,
    cancel: Option<ScriptCancel>,
    cancel_flag: Option<Arc<AtomicBool>>,
    focus_handle: FocusHandle,
    frame: DialogFrame,
    selects_dirty: bool,
    _subscriptions: Vec<Subscription>,
    _tasks: Vec<gpui::Task<()>>,
}

impl RunSqlFileDialog {
    pub fn new(
        context: ToolDialogContext,
        production: crate::tool_dialog::ProductionLock,
        preselected_path: Option<PathBuf>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let on_error_select = cx.new(|cx| {
            SelectState::new(
                OnErrorChoice::ALL.map(OnErrorChoice::label).to_vec(),
                Some(gpui_component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        let transaction_select = cx.new(|cx| {
            SelectState::new(
                TransactionChoice::ALL
                    .map(TransactionChoice::label)
                    .to_vec(),
                Some(gpui_component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        let definer_select = cx.new(|cx| {
            SelectState::new(
                DefinerChoice::ALL.map(DefinerChoice::label).to_vec(),
                Some(gpui_component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        let path_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/script.sql"));
        let batch_input = cx.new(|cx| InputState::new(window, cx).placeholder("500"));

        let subscriptions = vec![
            cx.subscribe_in(
                &path_input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        this.model.path = state.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &batch_input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        let text = state.read(cx).value().to_string();
                        if let Ok(n) = text.trim().parse::<usize>() {
                            this.model.batch_size = n;
                        }
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &on_error_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    if value.is_some() {
                        this.model.on_error = OnErrorChoice::from_row(
                            select.read(cx).selected_index(cx).map(|ix| ix.row),
                        );
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &transaction_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    if value.is_some() {
                        this.model.transaction = TransactionChoice::from_row(
                            select.read(cx).selected_index(cx).map(|ix| ix.row),
                        );
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &definer_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    if value.is_some() {
                        this.model.definer = DefinerChoice::from_row(
                            select.read(cx).selected_index(cx).map(|ix| ix.row),
                        );
                        cx.notify();
                    }
                },
            ),
        ];

        let mut model = RunSqlFileModel {
            batch_size: 500,
            ..Default::default()
        };
        if let Some(path) = &preselected_path {
            model.path = path.display().to_string();
        }

        let this = Self {
            context,
            production,
            page: Page::Setup,
            saved_model: model.clone(),
            model,
            path_input,
            on_error_select,
            transaction_select,
            definer_select,
            batch_input,
            scan: None,
            scanning: false,
            run_blocked_reason: None,
            error: None,
            running: false,
            progress: None,
            failures: Vec::new(),
            pending_failure: None,
            last_summary: None,
            cancel: None,
            cancel_flag: None,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new_auto(Theme::scaled(520.0)),
            selects_dirty: true,
            _subscriptions: subscriptions,
            _tasks: Vec::new(),
        };
        if let Some(path) = preselected_path {
            this.path_input.update(cx, |state, cx| {
                state.set_value(path.display().to_string(), window, cx);
            });
        }
        this
    }

    #[cfg(test)]
    pub(crate) fn path_input(&self) -> &Entity<InputState> {
        &self.path_input
    }

    pub fn take_last_summary(&mut self) -> Option<String> {
        self.last_summary.take()
    }

    fn close(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
        if let Some(flag) = &self.cancel_flag {
            flag.store(true, Ordering::Relaxed);
        }
        cx.emit(ToolDialogEvent::Close);
    }

    fn choose_file(&mut self, cx: &mut gpui::Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(crate::localization::text("tools.run_sql_file.dialog_title").into()),
        });
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(path) = paths.into_iter().next()
            {
                let mut cx = async_cx.clone();
                weak.update(&mut cx, |this, cx| {
                    this.model.path = path.display().to_string();
                    this.selects_dirty = true;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn start_scan(&mut self, cx: &mut gpui::Context<Self>) {
        if let Err(reason) = self.model.validate() {
            cx.emit(ToolDialogEvent::Status {
                level: StatusLevel::Info,
                message: reason,
            });
            return;
        }
        self.begin_scan();
        let path = PathBuf::from(self.model.path.trim());
        let profile = self.run_profile();
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();

        cx.spawn(async move |_this, _cx| {
            let summary = tokio::task::spawn_blocking(move || scan_file(&path, &profile)).await;
            let mut cx = async_cx.clone();
            weak.update(&mut cx, |this, cx| {
                this.apply_scan_result(
                    summary.unwrap_or_else(|_| {
                        Err(crate::localization::deferred_text(
                            "tools.run_sql_file.scan_failed",
                        ))
                    }),
                    cx,
                );
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn begin_scan(&mut self) {
        self.scanning = true;
        self.scan = None;
        self.run_blocked_reason = None;
        self.error = None;
    }

    fn apply_scan_result(
        &mut self,
        result: Result<ScanSummary, DisplayMessage>,
        cx: &mut gpui::Context<Self>,
    ) {
        self.scanning = false;
        match result {
            Ok(scan) => {
                self.apply_scan_review(scan);
                self.page = Page::Review;
            }
            Err(message) => self.fail(crate::localization::message(message), cx),
        }
    }

    /// Shows the reason in the dialog, which covers the status bar.
    fn fail(&mut self, message: String, cx: &mut gpui::Context<Self>) {
        self.error = Some(message.clone());
        cx.emit(ToolDialogEvent::Status {
            level: StatusLevel::Error,
            message,
        });
        cx.notify();
    }

    fn apply_scan_review(&mut self, scan: ScanSummary) {
        let store = crate::connection::ConnectionStore::global();
        let safety = SafetyFeatures::effective_for_profile(&self.context.profile, store);
        if safety.require_ai_review_for_data_changes && scan.mutating_units > 0 {
            self.run_blocked_reason = Some(crate::localization::text(
                "tools.run_sql_file.ai_review_required",
            ));
        } else if self.model.transaction == TransactionChoice::Single
            && scan.has_go
            && self.context.profile.database_type.family() == Dialect::SqlServer
        {
            self.run_blocked_reason = Some(crate::localization::text(
                "tools.run_sql_file.transaction_go_blocked",
            ));
        } else if self.model.transaction == TransactionChoice::Single
            && let Some(reason) = &scan.single_refusal
        {
            self.run_blocked_reason = Some(crate::localization::message(reason));
        }
        self.scan = Some(scan);
    }

    /// The connection the script runs on, with the rules it inherits.
    fn run_profile(&self) -> ConnectionProfile {
        let held = self.context.profile.clone();
        let mut profile = crate::mutation_review::with_write_rules(held);
        profile.auto_wrap_rollback = crate::mutation_review::rolls_back(&profile);
        profile
    }

    fn start_run(&mut self, cx: &mut gpui::Context<Self>) {
        if self.run_blocked_reason.is_some() {
            return;
        }
        if self.production.is_locked(cx) {
            cx.emit(ToolDialogEvent::Status {
                level: StatusLevel::Error,
                message: crate::localization::text("shell.tools.run_file_production_locked"),
            });
            return;
        }
        if let Err(reason) = self.model.validate() {
            cx.emit(ToolDialogEvent::Status {
                level: StatusLevel::Info,
                message: reason,
            });
            return;
        }
        self.page = Page::Progress;
        self.running = true;
        self.failures.clear();
        self.error = None;
        self.progress = None;
        self.pending_failure = None;

        let cancel = ScriptCancel::new();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.cancel_flag = Some(cancel_flag);

        let profile = self.run_profile();
        let services = self.context.services.clone();
        let path = PathBuf::from(self.model.path.trim());
        let dialect = profile.database_type.family();
        let options = self
            .model
            .to_options(dialect, format!("run-file:{}", uuid::Uuid::new_v4()));
        let (progress_tx, mut progress_rx) = mpsc::channel::<ScriptProgress>(32);
        let (error_tx, mut error_rx) =
            mpsc::channel::<(ScriptUnitFailure, oneshot::Sender<ErrorDecision>)>(4);

        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        let weak_progress = weak.clone();
        let async_cx_progress = async_cx.clone();

        let progress_task = cx.spawn(async move |_this, _cx| {
            while let Some(progress) = progress_rx.recv().await {
                let mut cx = async_cx_progress.clone();
                weak_progress
                    .update(&mut cx, |this, cx| {
                        this.progress = Some(progress);
                        cx.notify();
                    })
                    .ok();
            }
        });

        let weak_run = weak.clone();
        let async_cx_run = async_cx.clone();
        let error_tx_run = error_tx.clone();

        let running = crate::quit_question::begin_job("tools.run_sql_file.dialog_title", cx);
        cx.spawn(async move |_this, _cx| {
            let _running = running;
            let (reader, total_bytes) = match open_script_file(&path) {
                Ok(pair) => pair,
                Err(err) => {
                    let mut cx = async_cx_run.clone();
                    weak_run
                        .update(&mut cx, |this, cx| {
                            this.running = false;
                            this.fail(
                                crate::localization::format(
                                    "tools.run_sql_file.open_failed",
                                    &[("error", &err.to_string())],
                                ),
                                cx,
                            );
                        })
                        .ok();
                    return;
                }
            };

            let outcome = run_script(
                services.queries.as_ref(),
                &profile,
                reader,
                total_bytes,
                &options,
                progress_tx,
                cancel,
                move |failure| {
                    let error_tx = error_tx_run.clone();
                    Box::pin(async move {
                        let (tx, rx) = oneshot::channel();
                        if error_tx.send((failure.clone(), tx)).await.is_err() {
                            return ErrorDecision::Stop;
                        }
                        rx.await.unwrap_or(ErrorDecision::Stop)
                    })
                },
            )
            .await;

            let mut cx = async_cx_run.clone();
            weak_run
                .update(&mut cx, |this, cx| {
                    this.running = false;
                    this.cancel = None;
                    this.cancel_flag = None;
                    match outcome {
                        Ok(outcome) => this.finish_run(outcome, &profile, cx),
                        Err(err) => this.fail(
                            crate::localization::format(
                                "tools.run_sql_file.run_failed",
                                &[("error", &crate::localization::message(err.message()))],
                            ),
                            cx,
                        ),
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();

        let weak_err = weak.clone();
        let async_cx_err = async_cx.clone();
        let error_task = cx.spawn(async move |_this, _cx| {
            while let Some((failure, reply)) = error_rx.recv().await {
                let mut cx = async_cx_err.clone();
                weak_err
                    .update(&mut cx, |this, cx| {
                        this.pending_failure = Some((failure, reply));
                        cx.notify();
                    })
                    .ok();
            }
        });

        self._tasks = vec![progress_task, error_task];
        cx.notify();
    }

    fn resolve_failure(&mut self, decision: ErrorDecision, cx: &mut gpui::Context<Self>) {
        if let Some((failure, reply)) = self.pending_failure.take() {
            self.failures.push(ScriptUnitFailure {
                decision,
                ..failure
            });
            let _ = reply.send(decision);
        }
        cx.notify();
    }

    fn finish_run(
        &mut self,
        outcome: ScriptOutcome,
        ran_on: &ConnectionProfile,
        cx: &mut gpui::Context<Self>,
    ) {
        let rollback = rollback_note(ran_on, &outcome);
        let summary = format_summary(&outcome, rollback.as_deref());
        self.last_summary = Some(summary);
        let level = if outcome.cancelled || outcome.stopped_on_error || outcome.units_failed > 0 {
            StatusLevel::Error
        } else {
            self.saved_model = self.model.clone();
            StatusLevel::Success
        };
        let message = if outcome.cancelled {
            crate::localization::format(
                "tools.run_sql_file.run_cancelled",
                &[
                    ("done", &outcome.units_done.to_string()),
                    ("total", &outcome.units_total.to_string()),
                ],
            )
        } else if outcome.stopped_on_error {
            crate::localization::format(
                "tools.run_sql_file.run_stopped",
                &[
                    ("done", &outcome.units_done.to_string()),
                    ("total", &outcome.units_total.to_string()),
                ],
            )
        } else {
            crate::localization::format(
                "tools.run_sql_file.run_finished",
                &[
                    ("done", &outcome.units_done.to_string()),
                    ("total", &outcome.units_total.to_string()),
                    ("rows", &outcome.rows_affected.to_string()),
                    ("elapsed_ms", &outcome.elapsed_ms.to_string()),
                ],
            )
        };
        let message = match rollback {
            Some(rollback) => format!("{message} · {rollback}"),
            None => message,
        };
        cx.emit(ToolDialogEvent::Status { level, message });
    }

    fn connection_line(&self) -> String {
        let p = &self.context.profile;
        format!("{} — {}", p.name, p.server)
    }

    fn checkbox(
        &self,
        id: &'static str,
        label: String,
        checked: bool,
        set: fn(&mut RunSqlFileModel, bool),
        cx: &mut gpui::Context<Self>,
    ) -> gpui::AnyElement {
        Checkbox::new(id)
            .label(label)
            .checked(checked)
            .on_click(cx.listener(move |this, checked, _window, cx| {
                set(&mut this.model, *checked);
                cx.notify();
            }))
            .into_any_element()
    }
}

/// Runs on a worker thread, which does not know the UI language: every text
/// leaves here as a message that the UI thread translates.
fn scan_file(
    path: &std::path::Path,
    profile: &ConnectionProfile,
) -> Result<ScanSummary, DisplayMessage> {
    let dialect = profile.database_type.family();
    let (mut reader, total_bytes) = open_script_file(path).map_err(|e| {
        crate::localization::deferred("tools.run_sql_file.scan_open_failed", &[("error", &e)])
    })?;
    let mut splitter = StreamSplitter::new(dialect).for_database(profile.database_type);
    let mut units = Vec::new();
    let mut raw = String::new();
    // Counting only: the review reports how many DEFINER clauses the chosen
    // option would touch; the run applies the rewrite itself.
    let mut definers =
        (dialect == Dialect::MySql).then(|| DefinerRewriter::new(DefinerMode::Strip));

    while let Some(chunk) = reader
        .next_chunk()
        .map_err(|e| DisplayMessage::raw(e.to_string()))?
    {
        if raw.len() < 32_000 {
            raw.push_str(&chunk);
        }
        if let Some(counter) = definers.as_mut() {
            counter.push(chunk.as_bytes());
        }
        splitter.push(&chunk, &mut units);
    }
    splitter.finish(&mut units).map_err(DisplayMessage::raw)?;
    let definer_clauses = definers.as_mut().map_or(0, |counter| {
        counter.finish();
        counter.rewrites()
    });

    let mutating_units = units
        .iter()
        .filter(|u| !classify_select_only(&u.text).select_only)
        .count();
    let has_go = raw
        .lines()
        .any(|line| line.trim().eq_ignore_ascii_case("GO"));
    let first_lines = raw.lines().take(200).collect::<Vec<_>>().join("\n");

    Ok(ScanSummary {
        units: units.len(),
        first_lines,
        has_go,
        mutating_units,
        total_bytes,
        definer_clauses,
        single_refusal: sqlly_services::single_transaction_refusal(profile, &units),
    })
}

/// The runner counts statements from 0, people from 1.
fn statement_number(failure: &ScriptUnitFailure) -> String {
    (failure.ordinal + 1).to_string()
}

fn failure_line(failure: &ScriptUnitFailure) -> String {
    crate::localization::format(
        "tools.run_sql_file.failure_line",
        &[
            ("statement", &statement_number(failure)),
            ("line", &failure.start_line.to_string()),
            ("message", &failure.message),
        ],
    )
}

/// Names the connection's rollback rule after a run, as the row count alone
/// reads as if the changes were kept. It names the rule and not a result,
/// which the summary can't vouch for.
fn rollback_note(ran_on: &ConnectionProfile, outcome: &ScriptOutcome) -> Option<String> {
    (ran_on.auto_wrap_rollback && outcome.units_done > 0)
        .then(|| crate::localization::text("connections.management.rollback_label"))
}

fn format_summary(outcome: &ScriptOutcome, rollback: Option<&str>) -> String {
    let mut text = crate::localization::format(
        "tools.run_sql_file.detailed_summary",
        &[
            ("total", &outcome.units_total.to_string()),
            ("done", &outcome.units_done.to_string()),
            ("failed", &outcome.units_failed.to_string()),
            ("skipped", &outcome.units_skipped.to_string()),
            ("rows", &outcome.rows_affected.to_string()),
            ("elapsed_ms", &outcome.elapsed_ms.to_string()),
        ],
    );
    if let Some(database) = &outcome.database_changed_to {
        text.push_str(&crate::localization::format(
            "tools.run_sql_file.database_changed",
            &[("database", database)],
        ));
    }
    if outcome.transaction == ScriptTransaction::Committed {
        text.push('\n');
        text.push_str(&crate::localization::format(
            "shell.transactions.committed",
            &[("count", &outcome.units_done.to_string())],
        ));
    }
    if let Some(rollback) = rollback {
        text.push('\n');
        text.push_str(rollback);
    }
    for notice in &outcome.notices {
        text.push('\n');
        text.push_str(&crate::localization::message(notice));
    }
    if !outcome.failures.is_empty() {
        text.push_str(&crate::localization::text(
            "tools.run_sql_file.failures_heading",
        ));
        for failure in &outcome.failures {
            let decision = match failure.decision {
                ErrorDecision::Retry => {
                    crate::localization::text("tools.run_sql_file.decision_retry")
                }
                ErrorDecision::Skip => {
                    crate::localization::text("tools.run_sql_file.decision_skip")
                }
                ErrorDecision::SkipAll => {
                    crate::localization::text("tools.run_sql_file.decision_skip_all")
                }
                ErrorDecision::Stop => {
                    crate::localization::text("tools.run_sql_file.decision_stop")
                }
            };
            text.push_str(&crate::localization::format(
                "tools.run_sql_file.failure_detail",
                &[
                    ("ordinal", &statement_number(failure)),
                    ("line", &failure.start_line.to_string()),
                    ("message", &failure.message),
                    ("decision", &decision),
                ],
            ));
        }
    }
    if !outcome.messages.is_empty() {
        text.push_str(&crate::localization::text(
            "tools.run_sql_file.messages_heading",
        ));
        for message in outcome.messages.iter().take(50) {
            text.push_str(&format!("  {message}\n"));
        }
    }
    text.trim_end().to_string()
}

impl gpui::Focusable for RunSqlFileDialog {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for RunSqlFileDialog {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        if self.selects_dirty {
            self.path_input.update(cx, |state, cx| {
                state.set_value(self.model.path.clone(), window, cx);
            });
            self.batch_input.update(cx, |state, cx| {
                state.set_value(self.model.batch_size.to_string(), window, cx);
            });
            self.selects_dirty = false;
        }

        let dialect = self.context.profile.database_type.family();
        let coalesce_enabled = dialect != Dialect::SqlServer;

        let body = match self.page {
            Page::Setup => self
                .render_setup(coalesce_enabled, s, cx)
                .into_any_element(),
            Page::Review => self.render_review(s).into_any_element(),
            Page::Progress => self.render_progress(s).into_any_element(),
        };

        // Phase-dependent footer: setup Scan; review Back/Run; progress
        // Cancel plus the error-decision buttons while a failure is pending.
        // The chrome's default Close replaces the old Cancel buttons.
        let mut leading_buttons: Vec<gpui::AnyElement> = Vec::new();
        let mut buttons: Vec<gpui::AnyElement> = Vec::new();
        match self.page {
            Page::Setup => {
                let validation = self.model.validate().err();
                buttons.push(
                    Button::new("rsf-scan")
                        .primary()
                        .label(if self.scanning {
                            crate::localization::text("tools.run_sql_file.scanning_button")
                        } else {
                            crate::localization::text("tools.run_sql_file.scan_button")
                        })
                        .disabled(self.scanning || validation.is_some())
                        .on_click(cx.listener(|this, _, _window, cx| this.start_scan(cx)))
                        .into_any_element(),
                );
            }
            Page::Review => {
                leading_buttons.push(
                    Button::new("rsf-back")
                        .label(crate::localization::text("tools.run_sql_file.back_button"))
                        .on_click(cx.listener(|this, _, _window, cx| {
                            this.page = Page::Setup;
                            cx.notify();
                        }))
                        .into_any_element(),
                );
                buttons.push(
                    Button::new("rsf-run")
                        .primary()
                        .label(crate::localization::text("tools.run_sql_file.run_button"))
                        .disabled(self.run_blocked_reason.is_some())
                        .on_click(cx.listener(|this, _, _window, cx| this.start_run(cx)))
                        .into_any_element(),
                );
            }
            Page::Progress => {
                buttons.push(
                    Button::new("rsf-cancel-run")
                        .label(crate::localization::text(
                            "tools.run_sql_file.cancel_run_button",
                        ))
                        .disabled(!self.running)
                        .on_click(cx.listener(|this, _, _window, cx| {
                            if let Some(cancel) = &this.cancel {
                                cancel.cancel();
                            }
                            cx.notify();
                        }))
                        .into_any_element(),
                );
                if self.pending_failure.is_some() {
                    buttons.push(
                        Button::new("rsf-retry")
                            .label(crate::localization::text("tools.run_sql_file.retry_button"))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.resolve_failure(ErrorDecision::Retry, cx)
                            }))
                            .into_any_element(),
                    );
                    buttons.push(
                        Button::new("rsf-skip")
                            .label(crate::localization::text("tools.run_sql_file.skip_button"))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.resolve_failure(ErrorDecision::Skip, cx)
                            }))
                            .into_any_element(),
                    );
                    buttons.push(
                        Button::new("rsf-skip-all")
                            .label(crate::localization::text(
                                "tools.run_sql_file.skip_all_button",
                            ))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.resolve_failure(ErrorDecision::SkipAll, cx);
                            }))
                            .into_any_element(),
                    );
                    buttons.push(
                        Button::new("rsf-stop")
                            .label(crate::localization::text("tools.run_sql_file.stop_button"))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.resolve_failure(ErrorDecision::Stop, cx)
                            }))
                            .into_any_element(),
                    );
                }
            }
        }

        let focus_handle = self.focus_handle.clone();
        let dirty = self.model != self.saved_model;
        self.frame.set_dirty(dirty);
        let mut dialog = Dialog::new("run-sql-file-dialog", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("tools.run_sql_file.dialog_title"))
            .easy_close(true)
            .key_context("RunSqlFileDialog")
            .track_focus(&focus_handle)
            .on_close(|this, _window, cx| this.close(cx))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .text_color(Theme::text_dim())
                    .child(self.connection_line()),
            )
            .child(body);
        for button in leading_buttons {
            dialog = dialog.leading_button(button);
        }
        for button in buttons {
            dialog = dialog.button(button);
        }
        dialog.build(self, window, cx)
    }
}

impl RunSqlFileDialog {
    fn field(label: String, control: impl IntoElement, s: fn(f32) -> f32) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                div()
                    .w(px(s(110.0)))
                    .flex_shrink_0()
                    .text_size(px(Theme::font_size_ratio(0.87)))
                    .text_color(Theme::text_dim())
                    .child(label),
            )
            .child(div().flex_1().child(control))
    }

    fn render_setup(
        &mut self,
        coalesce_enabled: bool,
        s: fn(f32) -> f32,
        cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(Self::field(
                crate::localization::text("tools.run_sql_file.file_label"),
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(6.0)))
                    .child(div().flex_1().child(Input::new(&self.path_input)))
                    .child(
                        Button::new("rsf-choose")
                            .label(crate::localization::text(
                                "tools.run_sql_file.choose_button",
                            ))
                            .on_click(cx.listener(|this, _, _window, cx| this.choose_file(cx))),
                    ),
                s,
            ))
            .child(Self::field(
                crate::localization::text("tools.run_sql_file.on_error_label"),
                Select::new(&self.on_error_select).w_full(),
                s,
            ))
            .child(Self::field(
                crate::localization::text("tools.run_sql_file.transaction_label"),
                Select::new(&self.transaction_select).w_full(),
                s,
            ))
            .when(
                self.context.profile.database_type.family() == Dialect::MySql,
                |this| {
                    this.child(Self::field(
                        crate::localization::text("tools.run_sql_file.definer_label"),
                        Select::new(&self.definer_select).w_full(),
                        s,
                    ))
                },
            )
            .child(
                div()
                    .pl(px(s(118.0)))
                    .opacity(if coalesce_enabled { 1.0 } else { 0.5 })
                    .child(self.checkbox(
                        "rsf-coalesce",
                        crate::localization::text("tools.run_sql_file.coalesce_label"),
                        self.model.coalesce && coalesce_enabled,
                        |m, v| m.coalesce = v,
                        cx,
                    )),
            )
            .child(Self::field(
                crate::localization::text("tools.run_sql_file.batch_size_label"),
                Input::new(&self.batch_input),
                s,
            ))
            .children(self.error_line())
    }

    fn error_line(&self) -> Option<gpui::Div> {
        self.error.clone().map(|error| {
            div()
                .text_size(px(Theme::font_size_ratio(0.87)))
                .text_color(Theme::error())
                .child(error)
        })
    }

    /// The status line. Progress reports are throttled, so while a failure
    /// waits for an answer the last one is out of date and not shown.
    fn status_line(&self) -> Option<String> {
        if self.pending_failure.is_some() {
            return None;
        }
        let progress = self.progress.as_ref()?;
        let finished = progress.units_done + progress.units_failed + progress.units_skipped;
        Some(crate::localization::format(
            "tools.run_sql_file.progress_status",
            &[
                ("statement", &finished.max(1).to_string()),
                ("line", &progress.current_line.to_string()),
                ("rows", &progress.rows_affected.to_string()),
            ],
        ))
    }

    /// What failed, the failure waiting for an answer last.
    fn failure_lines(&self) -> Vec<String> {
        self.failures
            .iter()
            .chain(self.pending_failure.iter().map(|(failure, _)| failure))
            .map(failure_line)
            .collect()
    }

    fn render_review(&self, s: fn(f32) -> f32) -> impl IntoElement {
        let scan = self.scan.as_ref();
        let units = scan.map(|s| s.units).unwrap_or(0);
        let mutating = scan.map(|s| s.mutating_units).unwrap_or(0);
        let size = scan.map(|s| s.total_bytes).unwrap_or(0);
        let preview = scan.map(|s| s.first_lines.clone()).unwrap_or_default();
        let definer_line = self
            .model
            .definer
            .review_line(scan.map(|s| s.definer_clauses).unwrap_or(0));
        let blocked = self.run_blocked_reason.clone();
        let safety_line = blocked.clone().unwrap_or_else(|| {
            crate::localization::format(
                "tools.run_sql_file.review_safety",
                &[
                    ("units", &units.to_string()),
                    ("mutating", &mutating.to_string()),
                ],
            )
        });

        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(div().text_size(px(Theme::font_size_ratio(0.87))).child(
                crate::localization::format(
                    "tools.run_sql_file.review_counts",
                    &[("units", &units.to_string()), ("bytes", &size.to_string())],
                ),
            ))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.87)))
                    .text_color(if blocked.is_some() {
                        Theme::error()
                    } else {
                        Theme::text()
                    })
                    .child(safety_line),
            )
            .children(definer_line.map(|line| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.87)))
                    .text_color(Theme::text())
                    .child(line)
            }))
            .child(
                div()
                    .p(px(s(8.0)))
                    .bg(Theme::sidebar_bg())
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .max_h(px(s(200.0)))
                    .overflow_hidden()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .text_color(Theme::kind_string())
                    .whitespace_normal()
                    .child(preview),
            )
    }

    fn render_progress(&self, s: fn(f32) -> f32) -> impl IntoElement {
        let progress = self.progress.clone();
        let pct = progress
            .as_ref()
            .map(|p| {
                if p.total_bytes == 0 {
                    0.0
                } else {
                    p.bytes_read as f32 / p.total_bytes as f32
                }
            })
            .unwrap_or(0.0);
        let last_msg = progress
            .as_ref()
            .and_then(|p| p.last_message.clone())
            .unwrap_or_default();

        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(
                div()
                    .h(px(s(4.0)))
                    .bg(Theme::border())
                    .rounded(px(s(2.0)))
                    .child(
                        div()
                            .h_full()
                            .w(relative(pct))
                            .bg(Theme::accent())
                            .rounded(px(s(2.0))),
                    ),
            )
            .children(self.status_line())
            .when(!last_msg.is_empty(), |el| el.child(last_msg))
            .children(self.failure_lines().into_iter().map(|line| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.80)))
                    .text_color(Theme::error())
                    .child(line)
            }))
            .children(self.error_line())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::DatabaseType;

    fn profile(db: DatabaseType) -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "t",
            "localhost",
            "u",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        profile.database_type = db;
        profile
    }

    #[test]
    fn choices_dispatch_on_row() {
        assert_eq!(OnErrorChoice::from_row(Some(0)), OnErrorChoice::Ask);
        assert_eq!(OnErrorChoice::from_row(Some(1)), OnErrorChoice::Stop);
        assert_eq!(OnErrorChoice::from_row(Some(2)), OnErrorChoice::Continue);
        assert_eq!(OnErrorChoice::from_row(None), OnErrorChoice::Ask);
        assert_eq!(
            TransactionChoice::from_row(Some(0)),
            TransactionChoice::None
        );
        assert_eq!(
            TransactionChoice::from_row(Some(1)),
            TransactionChoice::Single
        );
        assert_eq!(TransactionChoice::from_row(None), TransactionChoice::None);
    }

    #[test]
    fn validate_rejects_empty_path_and_bad_batch_size() {
        let mut model = RunSqlFileModel::default();
        assert!(model.validate().is_err());
        model.path = "/tmp/x.sql".into();
        model.batch_size = 0;
        assert!(model.validate().is_err());
        model.batch_size = 501;
        assert!(model.validate().is_err());
        model.batch_size = 1;
        assert!(model.validate().is_ok());
        model.batch_size = 500;
        assert!(model.validate().is_ok());
    }

    #[test]
    fn to_options_maps_fields() {
        let model = RunSqlFileModel {
            path: "/tmp/a.sql".into(),
            on_error: OnErrorChoice::Stop,
            transaction: TransactionChoice::Single,
            coalesce: true,
            batch_size: 100,
            definer: DefinerChoice::Strip,
        };
        let opts = model.to_options(Dialect::Postgres, "run-file:test".into());
        assert_eq!(opts.on_error, OnError::Stop);
        assert_eq!(opts.transaction, TransactionMode::Single);
        assert!(opts.coalesce_inserts);
        assert_eq!(opts.coalesce_max_rows, 100);
        // DEFINER clauses exist only in MySQL-family scripts.
        assert_eq!(opts.definer, None);
        let mysql = model.to_options(Dialect::MySql, "run-file:test".into());
        assert_eq!(mysql.definer, Some(DefinerMode::Strip));
    }

    #[test]
    fn definer_choice_dispatches_on_row_and_maps_to_a_mode() {
        assert_eq!(DefinerChoice::from_row(Some(0)), DefinerChoice::Keep);
        assert_eq!(DefinerChoice::from_row(Some(1)), DefinerChoice::Strip);
        assert_eq!(DefinerChoice::from_row(Some(2)), DefinerChoice::CurrentUser);
        assert_eq!(DefinerChoice::from_row(None), DefinerChoice::Keep);
        assert_eq!(DefinerChoice::Keep.to_mode(Dialect::MySql), None);
        assert_eq!(
            DefinerChoice::CurrentUser.to_mode(Dialect::MySql),
            Some(DefinerMode::CurrentUser)
        );
        assert_eq!(DefinerChoice::CurrentUser.to_mode(Dialect::SqlServer), None);
        assert_eq!(DefinerChoice::Strip.review_line(0), None);
        assert!(DefinerChoice::Strip.review_line(3).is_some());
    }

    #[test]
    fn scan_counts_definer_clauses_in_mysql_scripts_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dump.sql");
        std::fs::write(
            &path,
            "CREATE DEFINER=`root`@`localhost` PROCEDURE p() SELECT 1;\n/*!50013 DEFINER=`root`@`%` SQL SECURITY DEFINER */\nSELECT 'DEFINER=`x`@`y`';\n",
        )
        .unwrap();
        let clauses = |db| scan_file(&path, &profile(db)).unwrap().definer_clauses;
        assert_eq!(clauses(DatabaseType::MySql), 2);
        assert_eq!(clauses(DatabaseType::Postgres), 0);
    }

    #[test]
    fn the_scan_says_when_a_script_cannot_be_one_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sql");
        std::fs::write(
            &path,
            "INSERT INTO t VALUES (1);\nCREATE TABLE x (a INT);\n",
        )
        .unwrap();
        let refusal = |db| scan_file(&path, &profile(db)).unwrap().single_refusal;
        let reason = refusal(DatabaseType::MySql).expect("MySQL commits at CREATE TABLE");
        assert!(crate::localization::message(&reason).contains("CREATE TABLE"));
        assert_eq!(refusal(DatabaseType::Postgres), None);
        assert_eq!(refusal(DatabaseType::Sqlite), None);
        assert!(refusal(DatabaseType::ClickHouse).is_some());
    }

    #[test]
    fn an_unfinished_trigger_body_stops_the_review() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sql");
        std::fs::write(&path, "CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT 1;").unwrap();
        assert!(scan_file(&path, &profile(DatabaseType::Sqlite)).is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_dialog(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<RunSqlFileDialog>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context = crate::tool_dialog::unreachable_tool_context(DatabaseType::Sqlite);
        cx.add_window_view(|window, cx| {
            let (production, _) = crate::tool_dialog::test_production_lock();
            RunSqlFileDialog::new(context, production, None, window, cx)
        })
    }

    fn failure(ordinal: usize, start_line: u32, message: &str) -> ScriptUnitFailure {
        ScriptUnitFailure {
            ordinal,
            start_line,
            message: message.into(),
            decision: ErrorDecision::Stop,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn the_question_after_a_failure_names_the_statement_the_line_and_the_error(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = open_dialog(cx);
        view.update(cx, |view, cx| {
            view.page = Page::Progress;
            view.running = true;
            // The last report the runner's throttle let through.
            view.progress = Some(ScriptProgress {
                units_done: 0,
                units_failed: 0,
                units_skipped: 0,
                bytes_read: 0,
                total_bytes: 217,
                rows_affected: 0,
                current_line: 1,
                last_message: None,
                terminal: false,
            });
            assert_eq!(
                view.status_line().as_deref(),
                Some("Statement 1 · line 1 · 0 rows affected")
            );
            let (reply, mut answer) = oneshot::channel();
            view.pending_failure = Some((failure(2, 7, "no such table: shipments"), reply));
            assert_eq!(
                view.failure_lines(),
                ["Statement 3 · line 7: no such table: shipments"]
            );
            assert_eq!(view.status_line(), None);
            view.resolve_failure(ErrorDecision::Skip, cx);
            assert_eq!(answer.try_recv(), Ok(ErrorDecision::Skip));
            assert_eq!(view.failure_lines().len(), 1);
        });
        cx.run_until_parked();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_scan_error_stays_in_the_dialog_until_the_next_scan(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        // The review looks up safety settings: not in the real connections file.
        let _store = crate::connection::TestStoreGuard::with(
            crate::connection::ConnectionStore::from_path(dir.path().join("connections.json")),
        );
        let (view, cx) = open_dialog(cx);
        let path = dir.path().join("a.sql");
        std::fs::write(&path, "CREATE TRIGGER a AFTER INSERT ON t BEGIN SELECT 1;").unwrap();
        view.update(cx, |view, cx| {
            view.begin_scan();
            view.apply_scan_result(scan_file(&path, &profile(DatabaseType::Sqlite)), cx);
            assert!(view.page == Page::Setup && !view.scanning);
            assert!(view.error.as_deref().unwrap().contains("CREATE TRIGGER"));
            assert!(view.error_line().is_some());
        });
        cx.run_until_parked();
        std::fs::write(&path, "SELECT 1;").unwrap();
        view.update(cx, |view, cx| {
            view.begin_scan();
            assert_eq!(view.error, None);
            view.apply_scan_result(scan_file(&path, &profile(DatabaseType::Sqlite)), cx);
            assert!(view.page == Page::Review && view.error.is_none());
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn texts_of_the_scan_are_in_the_language_of_the_app(cx: &mut gpui::TestAppContext) {
        let _language = crate::localization::test_language(crate::localization::Language::German);
        let dir = tempfile::tempdir().unwrap();
        let _store = crate::connection::TestStoreGuard::with(
            crate::connection::ConnectionStore::from_path(dir.path().join("connections.json")),
        );
        // The language belongs to a thread, and the scan has one of its own.
        let scan = |path: PathBuf, db| {
            std::thread::spawn(move || scan_file(&path, &profile(db)))
                .join()
                .unwrap()
        };
        let (view, cx) = open_dialog(cx);
        let missing = scan(dir.path().join("missing.sql"), DatabaseType::Sqlite);
        let path = dir.path().join("a.sql");
        std::fs::write(
            &path,
            "INSERT INTO t VALUES (1);\nCREATE TABLE x (a INT);\n",
        )
        .unwrap();
        let refused = scan(path, DatabaseType::MySql);
        view.update(cx, |view, cx| {
            view.apply_scan_result(missing, cx);
            let error = view.error.clone().unwrap();
            assert!(
                error.starts_with("Datei konnte nicht geöffnet werden: "),
                "{error}"
            );
            view.model.transaction = TransactionChoice::Single;
            let refusal = refused.as_ref().unwrap().single_refusal.clone().unwrap();
            view.apply_scan_result(refused, cx);
            let reason = view.run_blocked_reason.clone().unwrap();
            assert_eq!(reason, crate::localization::message(&refusal));
            assert_ne!(reason, refusal.fallback());
        });
    }

    #[test]
    fn the_summary_gives_each_notice_its_own_line_and_counts_from_one() {
        let mut outcome = ScriptOutcome {
            units_total: 4,
            units_done: 2,
            units_failed: 1,
            units_skipped: 0,
            rows_affected: 2,
            elapsed_ms: 12,
            failures: vec![failure(2, 3, "no such table: shipments")],
            messages: Vec::new(),
            notices: vec![
                DisplayMessage::raw("First."),
                DisplayMessage::raw("Second."),
            ],
            cancelled: false,
            stopped_on_error: true,
            database_changed_to: Some("shop".into()),
            transaction: ScriptTransaction::RolledBack,
        };
        assert_eq!(
            format_summary(&outcome, None),
            "Statements: 4 total, 2 done, 1 failed, 0 skipped\nRows affected: 2\n\
             Elapsed: 12 ms\nDatabase changed to: shop\nFirst.\nSecond.\n\n\
             Failures:\n  #3 line 3: no such table: shipments (Stop)"
        );
        outcome.notices.clear();
        outcome.failures.clear();
        outcome.database_changed_to = None;
        outcome.transaction = ScriptTransaction::Committed;
        assert!(format_summary(&outcome, None).ends_with("12 ms\nCommitted 2 statement(s)"));
        outcome.transaction = ScriptTransaction::None;
        assert!(format_summary(&outcome, None).ends_with("12 ms"));
        let note = "Wrap execution in transaction + rollback";
        for db in [DatabaseType::Postgres, DatabaseType::MySql] {
            let mut ran_on = profile(db);
            assert_eq!(rollback_note(&ran_on, &outcome), None);
            ran_on.auto_wrap_rollback = true;
            let rollback = rollback_note(&ran_on, &outcome);
            assert_eq!(rollback.as_deref(), Some(note));
            let summary = format_summary(&outcome, rollback.as_deref());
            assert!(summary.ends_with(&format!("12 ms\n{note}")), "{summary}");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_script_runs_under_an_inherited_select_only_rule(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_dialog(cx);
        let (_dir, _store, cases) = crate::mutation_review::select_only_cases(DatabaseType::Sqlite);
        for (from, profile, select_only) in cases {
            view.update(cx, |view, _| {
                view.context.profile = profile.clone();
                let run = view.run_profile();
                let policy = sqlly_intel::query::safety::apply_connection_policy_for;
                assert_eq!(
                    policy(&run, "DELETE FROM t").is_err(),
                    select_only,
                    "{from}"
                );
                assert!(policy(&run, "SELECT 1").is_ok(), "{from}");
                assert!(view.context.profile == profile, "{from}");
            });
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_script_does_not_start_once_production_is_locked_again(cx: &mut gpui::TestAppContext) {
        use sqlly_intel::query::safety::ProductionDecision;
        cx.dispatcher.allow_parking();
        let (view, cx) = open_dialog(cx);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.sql");
        std::fs::write(&path, "SELECT 1;").unwrap();
        let (production, now) = crate::tool_dialog::test_production_lock();
        view.update(cx, |view, cx| {
            view.production = production;
            view.model.path = path.display().to_string();
            for (decision, refused) in [
                (ProductionDecision::ReadOnly, true),
                (ProductionDecision::WritesUnlocked, false),
                (ProductionDecision::NotProduction, false),
            ] {
                now.set(decision);
                view.running = false;
                view.start_run(cx);
                assert_eq!(view.running, !refused, "{decision:?}");
                view.cancel.iter().for_each(|cancel| cancel.cancel());
            }
        });
    }

    /// As with the connection's own rule: every statement is rolled back, and
    /// the review refuses to run the file as one transaction.
    #[cfg(not(target_arch = "wasm32"))]
    #[gpui::test]
    fn a_script_is_rolled_back_under_an_inherited_rule(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_dialog(cx);
        let safety = crate::connection::SafetyFeatures {
            use_outer_transaction_rollback_scope: true,
            ..Default::default()
        };
        let db = DatabaseType::Sqlite;
        let (dir, _store, cases) =
            crate::mutation_review::rule_cases(db, safety, |p| p.auto_wrap_rollback = true);
        let path = dir.path().join("a.sql");
        std::fs::write(&path, "DELETE FROM t;").unwrap();
        let sql = "DELETE FROM t";
        for (from, profile, rolled_back) in cases {
            view.update(cx, |view, _| {
                view.context.profile = profile.clone();
                let run = view.run_profile();
                let sent = sqlly_intel::query::safety::apply_connection_policy_for(&run, sql);
                assert_eq!(sent.unwrap().contains("ROLLBACK"), rolled_back, "{from}");
                let scan = scan_file(&path, &run).unwrap();
                assert_eq!(scan.single_refusal.is_some(), rolled_back, "{from}");
                assert!(view.context.profile == profile, "{from}");
            });
        }
    }
}

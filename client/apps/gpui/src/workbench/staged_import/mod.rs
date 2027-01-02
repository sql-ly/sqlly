//! Staged import: drop a file, check it, fix or set aside what does not fit,
//! load the rest. The work is in `sqlly_services::staged_import`; this is
//! the view over it.

mod render;
mod start;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{AnyView, App, Context, Entity, Subscription, Window};
use gpui_component::input::InputState;
use gpui_component::select::{SelectEvent, SelectState};
use sqlly_core::{
    CellValue, ConnectionProfile, ConnectionRoute, DatabaseType, DisplayMessage, ResultColumn,
};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::QueryExecutor;
use sqlly_services::audit_trail::AuditAction;
use sqlly_services::staged_import::load::{
    LoadOptions, LoadReport, Whereabouts, blocked, load, whereabouts,
};
use sqlly_services::staged_import::source::Overrides;
use sqlly_services::staged_import::stage::{ConnectionRef, RowState, discard, list, stage_dir};
use sqlly_services::staged_import::target::{self, TargetShape};
use sqlly_services::staged_import::template::Template;
use sqlly_services::staged_import::{
    Cell, ColumnProfile, Format, ImportError, Inspection, Question, Reason, RowFilter, Settings,
    Stage, StageSummary, StagedRow, Totals, ValueType, encoding, inspect, record_in_audit_trail,
    stage_file,
};
use sqlly_services::tool_read::{ReadError, ToolTable};
use sqlly_services::transfer::sink::open_sink;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop};
use crate::import_profile::{ImportProfile, ImportProfiles, ImportScope, source_pattern};
use crate::localization::{self, text};
use crate::mutation_review::SafetyFeatures;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| StagedImport::new(ctx, window, cx)).into()
}

const PAGE_ROWS: usize = 200;
/// Input fields in the row editor.
const EDITOR_FIELDS: usize = 40;

/// Why work with a connection came to nothing.
fn not_done(error: ReadError) -> ImportError {
    match error {
        ReadError::Cancelled => ImportError::cancelled(),
        other => ImportError::raw(other.to_string()),
    }
}

/// Cancels when dropped, so closing the tab stops the work. Rows already
/// committed stay committed and stay recorded.
struct StopOnDrop(CancellationToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Busy {
    Inspecting,
    Reading(u64),
    Checking,
    Describing,
    Loading(Option<Totals>),
}

enum Tick {
    Rows(u64),
    Totals(Totals),
}

/// Everything the view shows of a staged file, read in one go off the UI
/// thread.
struct Snapshot {
    file: String,
    format: Format,
    columns: Vec<String>,
    profiles: Vec<ColumnProfile>,
    settings: Settings,
    questions: Vec<Question>,
    blocked: Option<DisplayMessage>,
    totals: Totals,
    reasons: Vec<(Option<usize>, Reason, u64)>,
    rows: Vec<StagedRow>,
    places: Whereabouts,
    connection: ConnectionRef,
    /// An interrupted load can ask its receipts.
    has_receipts: bool,
    /// This import has made its table already.
    table_made: bool,
    /// Names the lists of a JSON file that were not read.
    left_lists: Option<DisplayMessage>,
    /// False after a check that was stopped halfway.
    checked: bool,
}

impl Snapshot {
    fn take(stage: &Stage, filter: RowFilter, offset: u64) -> Result<Self, ImportError> {
        let progress = stage.progress()?;
        Ok(Self {
            file: stage.file().to_string(),
            format: stage.format().clone(),
            columns: stage.columns().to_vec(),
            profiles: stage.profiles().to_vec(),
            settings: stage.settings().clone(),
            questions: stage.questions(),
            blocked: blocked(stage),
            totals: stage.totals()?,
            reasons: stage.reason_counts(20)?,
            rows: stage.page(filter, offset, PAGE_ROWS)?,
            places: whereabouts(stage)?,
            connection: stage.connection()?,
            has_receipts: progress.receipt.is_some() && !stage.needs_a_person()?,
            table_made: progress.table_created,
            left_lists: stage.lists()?.message(),
            checked: stage.is_checked(),
        })
    }
}

/// A finished piece of work. The stage always comes back.
struct Worked<R> {
    stage: Stage,
    result: Result<R, ImportError>,
    snapshot: Result<Snapshot, ImportError>,
}

struct ColumnEditor {
    column: usize,
    name: Entity<InputState>,
    ty: Entity<SelectState<Vec<String>>>,
    target: Entity<SelectState<Vec<String>>>,
    _subscriptions: Vec<Subscription>,
}

struct RowEditor {
    row: StagedRow,
    /// Column position and its field.
    fields: Vec<(usize, Entity<InputState>)>,
}

struct Controls {
    delimiter: Entity<SelectState<Vec<String>>>,
    encoding: Entity<SelectState<Vec<String>>>,
    sheet: Entity<SelectState<Vec<String>>>,
    header: Entity<SelectState<Vec<String>>>,
    skip: Entity<InputState>,
    connection: Entity<SelectState<Vec<String>>>,
    database: Entity<InputState>,
    schema: Entity<InputState>,
    table: Entity<InputState>,
    nulls: Entity<InputState>,
    filter: Entity<SelectState<Vec<String>>>,
    replace_column: Entity<SelectState<Vec<String>>>,
    find: Entity<InputState>,
    replace: Entity<InputState>,
    chunk: Entity<InputState>,
    template: Entity<SelectState<Vec<String>>>,
    template_name: Entity<InputState>,
}

pub(super) struct StagedImport {
    ctx: WorkbenchContext,
    controls: Controls,
    connections: Vec<ConnectionProfile>,
    templates: Vec<ImportProfile>,
    /// Imports kept on this computer. `None` while the list is read.
    kept: Option<Result<Vec<StageSummary>, ImportError>>,
    kept_guard: Option<CancelOnDrop>,
    /// Asked to delete this one; waiting for a yes.
    discarding: Option<String>,

    file: Option<PathBuf>,
    overrides: Overrides,
    inspection: Option<Inspection>,
    preview_grid: Option<Entity<SqllyDataTable>>,
    template: Option<Template>,

    stage: Option<Stage>,
    snapshot: Option<Snapshot>,
    shape: Option<TargetShape>,
    profile: Option<ConnectionProfile>,
    filter: RowFilter,
    offset: u64,
    column_grid: Option<Entity<SqllyDataTable>>,
    row_grid: Option<Entity<SqllyDataTable>>,
    grid_subscriptions: Vec<Subscription>,
    selected_column: Option<usize>,
    selected_row: Option<usize>,
    column_editor: Option<ColumnEditor>,
    row_editor: Option<RowEditor>,
    receipts: bool,
    confirming: bool,
    report: Option<LoadReport>,
    /// The controls no longer show what the snapshot holds.
    controls_stale: bool,

    busy: Option<Busy>,
    error: Option<ImportError>,
    notices: Vec<String>,
    stop: Option<StopOnDrop>,
    guard: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

const DELIMITERS: [Option<char>; 5] = [None, Some(','), Some(';'), Some('\t'), Some('|')];

fn delimiter_labels() -> Vec<String> {
    vec![
        text("workbench.staged_import.ui.detect"),
        text("workbench.staged_import.ui.comma"),
        text("workbench.staged_import.ui.semicolon"),
        text("workbench.staged_import.ui.tab"),
        text("workbench.staged_import.ui.bar"),
    ]
}

fn encoding_labels() -> Vec<String> {
    let mut labels = vec![text("workbench.staged_import.ui.detect")];
    labels.extend(encoding::CHOICES.map(str::to_string));
    labels
}

const HEADERS: [Option<bool>; 3] = [None, Some(true), Some(false)];

fn header_labels() -> Vec<String> {
    vec![
        text("workbench.staged_import.ui.detect"),
        text("workbench.staged_import.ui.header_yes"),
        text("workbench.staged_import.ui.header_no"),
    ]
}

const FILTERS: [RowFilter; 6] = [
    Some(RowState::Quarantined),
    None,
    Some(RowState::Waiting),
    Some(RowState::Skipped),
    Some(RowState::Loaded),
    Some(RowState::Unsure),
];

fn state_label(state: RowState) -> String {
    text(match state {
        RowState::Waiting => "workbench.staged_import.state.waiting",
        RowState::Quarantined => "workbench.staged_import.state.quarantined",
        RowState::Skipped => "workbench.staged_import.state.skipped",
        RowState::Loaded => "workbench.staged_import.state.loaded",
        RowState::Unsure => "workbench.staged_import.state.unsure",
    })
}

fn filter_labels() -> Vec<String> {
    FILTERS
        .iter()
        .map(|filter| match filter {
            Some(state) => state_label(*state),
            None => text("workbench.staged_import.state.all"),
        })
        .collect()
}

fn type_label(ty: ValueType) -> String {
    text(match ty {
        ValueType::Text => "workbench.staged_import.type.text",
        ValueType::Integer => "workbench.staged_import.type.integer",
        ValueType::Decimal => "workbench.staged_import.type.decimal",
        ValueType::Float => "workbench.staged_import.type.float",
        ValueType::Boolean => "workbench.staged_import.type.boolean",
        ValueType::Date => "workbench.staged_import.type.date",
        ValueType::DateTime => "workbench.staged_import.type.date_time",
        ValueType::DateTimeZone => "workbench.staged_import.type.date_time_zone",
        ValueType::Uuid => "workbench.staged_import.type.uuid",
    })
}

fn type_labels() -> Vec<String> {
    ValueType::ALL.map(type_label).to_vec()
}

/// Labels a person can tell apart, in the order of `names`.
fn distinct(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let mut label = name.clone();
        let mut n = 2;
        while out.contains(&label) {
            label = format!("{name} ({n})");
            n += 1;
        }
        out.push(label);
    }
    out
}

fn position(labels: &[String], value: Option<&String>) -> Option<usize> {
    let value = value?;
    labels.iter().position(|label| label == value)
}

/// Why rows may not be sent to this connection from here.
fn write_refusal(profile: &ConnectionProfile) -> Option<String> {
    let store = crate::connection::ConnectionStore::global();
    let safety = SafetyFeatures::effective_for_profile(profile, store);
    if safety.require_approved_changes && !safety.only_allow_select {
        return Some(crate::mutation_review::approved_changes_refusal());
    }
    let key = if matches!(profile.route, ConnectionRoute::ViaRelay { .. }) {
        "workbench.staged_import.refused.relay"
    } else if safety
        .production_guard()
        .forces_select_only(None, Instant::now())
    {
        "workbench.staged_import.refused.production"
    } else if safety.only_allow_select {
        "workbench.staged_import.refused.select_only"
    } else if safety.use_outer_transaction_rollback_scope {
        "workbench.staged_import.refused.rollback"
    } else {
        return None;
    };
    Some(text(key))
}

fn blank_as_none(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// What a person typed into the field of `old`. Text that did not change
/// keeps its cell, so quotes and dates survive a look.
fn edited_cell(old: &Cell, typed: &str) -> Cell {
    if old.shown().unwrap_or_default() == typed {
        return old.clone();
    }
    match old {
        _ if typed.is_empty() => Cell::Null,
        Cell::Quoted(_) => Cell::Quoted(typed.to_string()),
        _ => Cell::Text(typed.to_string()),
    }
}

fn text_column(name: String) -> ResultColumn {
    ResultColumn {
        name,
        data_type: "text".to_string(),
        nullable: true,
    }
}

fn shown(cell: Option<&Cell>) -> CellValue {
    match cell.and_then(Cell::shown) {
        Some(text) => CellValue::String(text.to_string()),
        None => CellValue::Null,
    }
}

/// Run file and SQLite work on a thread that may block.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ReadError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| ReadError::Failed(error.to_string()))
}

impl StagedImport {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let first = Some(gpui_component::IndexPath::new(0));
        let connections = ctx.connections();
        let connection_labels = distinct(connections.iter().map(|c| c.name.clone()));
        let chosen = ctx
            .profile
            .as_ref()
            .and_then(|profile| connections.iter().position(|c| c.id == profile.id));
        let mut fixed = |labels: fn() -> Vec<String>, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let items = localization::select_labels(window, cx, labels);
                SelectState::new(items, first, window, cx)
            })
        };
        let delimiter = fixed(delimiter_labels, cx);
        let encoding = fixed(encoding_labels, cx);
        let header = fixed(header_labels, cx);
        let filter = fixed(filter_labels, cx);
        let mut open = |items: Vec<String>, at: Option<usize>, cx: &mut Context<Self>| {
            cx.new(|cx| SelectState::new(items, at.map(gpui_component::IndexPath::new), window, cx))
        };
        let sheet = open(Vec::new(), None, cx);
        let replace_column = open(Vec::new(), None, cx);
        let template = open(Vec::new(), None, cx);
        let connection = open(connection_labels, chosen, cx);
        let mut input = |value: &str, cx: &mut Context<Self>| {
            let value = value.to_string();
            cx.new(|cx| {
                let mut state = InputState::new(window, cx);
                state.set_value(value, window, cx);
                state
            })
        };
        let controls = Controls {
            delimiter,
            encoding,
            sheet,
            header,
            skip: input("", cx),
            connection,
            database: input("", cx),
            schema: input("", cx),
            table: input("", cx),
            nulls: input("", cx),
            filter,
            replace_column,
            find: input("", cx),
            replace: input("", cx),
            chunk: input("1000", cx),
            template,
            template_name: input("", cx),
        };
        let subscriptions = Self::listen(&controls, window, cx);
        let mut this = Self {
            profile: chosen.map(|at| connections[at].clone()),
            ctx,
            controls,
            connections,
            templates: Vec::new(),
            kept: None,
            kept_guard: None,
            discarding: None,
            file: None,
            overrides: Overrides::default(),
            inspection: None,
            preview_grid: None,
            template: None,
            stage: None,
            snapshot: None,
            shape: None,
            filter: FILTERS[0],
            offset: 0,
            column_grid: None,
            row_grid: None,
            grid_subscriptions: Vec::new(),
            selected_column: None,
            selected_row: None,
            column_editor: None,
            row_editor: None,
            receipts: true,
            confirming: false,
            report: None,
            controls_stale: true,
            busy: None,
            error: None,
            notices: Vec::new(),
            stop: None,
            guard: None,
            _subscriptions: subscriptions,
        };
        this.refresh_kept(cx);
        this.refresh_templates();
        this
    }

    fn listen(
        controls: &Controls,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<Subscription> {
        type Picked = SelectEvent<Vec<String>>;
        vec![
            cx.subscribe_in(
                &controls.delimiter,
                window,
                |this, _, SelectEvent::Confirm(value): &Picked, _, cx| {
                    if let Some(at) = position(&delimiter_labels(), value.as_ref()) {
                        this.overrides.delimiter = DELIMITERS[at];
                        this.inspect(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &controls.encoding,
                window,
                |this, _, SelectEvent::Confirm(value): &Picked, _, cx| {
                    if let Some(at) = position(&encoding_labels(), value.as_ref()) {
                        this.overrides.encoding = at
                            .checked_sub(1)
                            .map(|at| encoding::CHOICES[at].to_string());
                        this.inspect(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &controls.header,
                window,
                |this, _, SelectEvent::Confirm(value): &Picked, _, cx| {
                    if let Some(at) = position(&header_labels(), value.as_ref()) {
                        this.overrides.has_header = HEADERS[at];
                        this.inspect(cx);
                    }
                },
            ),
            cx.subscribe_in(
                &controls.sheet,
                window,
                |this, _, SelectEvent::Confirm(value): &Picked, _, cx| {
                    this.overrides.sheet.clone_from(value);
                    // Where the table starts belongs to the old sheet.
                    this.overrides.skip_rows = None;
                    this.inspect(cx);
                },
            ),
            cx.subscribe_in(
                &controls.filter,
                window,
                |this, _, SelectEvent::Confirm(value): &Picked, _, cx| {
                    if let Some(at) = position(&filter_labels(), value.as_ref()) {
                        this.show_rows(FILTERS[at], 0, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &controls.connection,
                window,
                |this, _, SelectEvent::Confirm(value): &Picked, _, cx| {
                    let labels = distinct(this.connections.iter().map(|c| c.name.clone()));
                    this.profile = position(&labels, value.as_ref())
                        .and_then(|at| this.connections.get(at).cloned());
                    this.shape = None;
                    this.confirming = false;
                    this.controls_stale = true;
                    this.rebuild_grids(cx);
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &controls.template,
                window,
                |this, _, SelectEvent::Confirm(value): &Picked, _, cx| {
                    let labels = distinct(this.templates.iter().map(ImportProfile::label));
                    let picked = position(&labels, value.as_ref())
                        .and_then(|at| this.templates.get(at).cloned());
                    if let Some(profile) = picked {
                        this.use_template(&profile, cx);
                    }
                },
            ),
        ]
    }

    fn refresh_kept(&mut self, cx: &mut Context<Self>) {
        self.kept = None;
        self.kept_guard = Some(kit::run_task(
            cx,
            |_| async { blocking(|| stage_dir().and_then(|dir| list(&dir))).await },
            |this, result, _| {
                this.kept =
                    Some(result.unwrap_or_else(|error| Err(ImportError::raw(error.to_string()))));
            },
        ));
    }

    fn refresh_templates(&mut self) {
        match ImportProfiles::load() {
            Ok(store) => self.templates = store.profiles,
            Err(error) => self.notices.push(error),
        }
        self.controls_stale = true;
    }

    fn fail(&mut self, error: ImportError) {
        if error.is_cancelled() {
            self.notices.push(localization::message(&error.0));
        } else {
            self.error = Some(error);
        }
    }

    /// Get ready for new work: the token it stops on.
    fn begin(&mut self, busy: Busy) -> CancellationToken {
        self.busy = Some(busy);
        self.error = None;
        self.notices.clear();
        self.confirming = false;
        let stop = CancellationToken::new();
        self.stop = Some(StopOnDrop(stop.clone()));
        stop
    }

    fn end(&mut self) {
        self.busy = None;
        self.stop = None;
        self.guard = None;
    }

    /// Show progress while work sends it.
    fn follow(&self, mut ticks: mpsc::UnboundedReceiver<Tick>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Some(tick) = ticks.recv().await {
                let shown = this.update(cx, |this, cx| {
                    match (this.busy, tick) {
                        (Some(Busy::Reading(_)), Tick::Rows(rows)) => {
                            this.busy = Some(Busy::Reading(rows));
                        }
                        (Some(Busy::Loading(_)), Tick::Totals(totals)) => {
                            this.busy = Some(Busy::Loading(Some(totals)));
                        }
                        _ => return,
                    }
                    cx.notify();
                });
                if shown.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    // Picking and reading a file.

    fn choose_file(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| this.take_file(paths.into_iter().next(), cx));
        })
        .detach();
    }

    fn take_file(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(path) = path else { return };
        if self.busy.is_some() {
            return;
        }
        self.leave_stage(cx);
        self.file = Some(path);
        self.overrides = Overrides::default();
        self.template = None;
        self.controls_stale = true;
        self.inspect(cx);
    }

    /// Back to the start. The staged copy stays in the list.
    fn leave_stage(&mut self, cx: &mut Context<Self>) {
        self.stage = None;
        self.snapshot = None;
        self.shape = None;
        self.report = None;
        self.column_grid = None;
        self.row_grid = None;
        self.grid_subscriptions.clear();
        self.selected_column = None;
        self.selected_row = None;
        self.column_editor = None;
        self.row_editor = None;
        self.inspection = None;
        self.preview_grid = None;
        self.file = None;
        self.error = None;
        self.notices.clear();
        self.confirming = false;
        self.offset = 0;
        self.refresh_kept(cx);
    }

    fn inspect(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.file.clone().filter(|_| self.busy.is_none()) else {
            return;
        };
        self.begin(Busy::Inspecting);
        let overrides = self.overrides.clone();
        self.guard = Some(kit::run_task(
            cx,
            move |_| async move { blocking(move || inspect(&path, &overrides)).await },
            |this, result, cx| {
                this.end();
                match result {
                    Ok(Ok(found)) => {
                        this.preview_grid = kit::grid(&preview_table(&found), cx);
                        this.inspection = Some(found);
                    }
                    Ok(Err(error)) => {
                        this.inspection = None;
                        this.preview_grid = None;
                        this.fail(error);
                    }
                    Err(error) => this.fail(ImportError::raw(error.to_string())),
                }
                this.controls_stale = true;
            },
        ));
        cx.notify();
    }

    /// Read the whole file into a staging area and check it.
    fn stage_it(&mut self, cx: &mut Context<Self>) {
        let (Some(path), Some(found), None) = (&self.file, &self.inspection, &self.busy) else {
            return;
        };
        let (path, format, epoch_1904) = (path.clone(), found.format.clone(), found.epoch_1904);
        let template = self.template.clone();
        let filter = self.filter;
        let stop = self.begin(Busy::Reading(0));
        let (tx, rx) = mpsc::unbounded_channel();
        self.follow(rx, cx);
        let work = move || -> Result<Worked<Vec<String>>, ImportError> {
            let dir = stage_dir()?;
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let mut stage = Stage::create(&dir, &name, &format)?;
            let staged = stage_file(&path, &format, &mut stage, &stop, &mut |rows| {
                let _ = tx.send(Tick::Rows(rows));
            })
            .and_then(|()| stage.prepare(epoch_1904, &stop));
            if let Err(error) = staged {
                // Half a file is of no use to anybody.
                let id = stage.id().to_string();
                drop(stage);
                let _ = discard(&dir, &id);
                return Err(error);
            }
            let result = match &template {
                Some(template) => apply_template(&mut stage, template, &stop),
                None => Ok(Vec::new()),
            };
            let snapshot = Snapshot::take(&stage, filter, 0);
            Ok(Worked {
                stage,
                result,
                snapshot,
            })
        };
        self.guard = Some(kit::run_task(
            cx,
            move |_| async move { blocking(work).await },
            |this, result, cx| match result {
                Ok(Ok(worked)) => {
                    this.inspection = None;
                    this.preview_grid = None;
                    if let Some(notices) = this.finish(worked, cx) {
                        this.notices.extend(notices);
                    }
                    this.controls_stale = true;
                }
                Ok(Err(error)) => {
                    this.end();
                    this.fail(error);
                }
                Err(error) => {
                    this.end();
                    this.fail(ImportError::raw(error.to_string()));
                }
            },
        ));
        cx.notify();
    }

    fn open_kept(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.leave_stage(cx);
        self.begin(Busy::Checking);
        let filter = self.filter;
        let work = move || -> Result<Worked<()>, ImportError> {
            let stage = Stage::open(&stage_dir()?, &id)?;
            let snapshot = Snapshot::take(&stage, filter, 0);
            Ok(Worked {
                stage,
                result: Ok(()),
                snapshot,
            })
        };
        self.guard = Some(kit::run_task(
            cx,
            move |_| async move { blocking(work).await },
            |this, result, cx| {
                match result {
                    Ok(Ok(worked)) => {
                        this.finish(worked, cx);
                        this.recall_connection();
                        this.rebuild_grids(cx);
                    }
                    Ok(Err(error)) => {
                        this.end();
                        this.fail(error);
                    }
                    Err(error) => {
                        this.end();
                        this.fail(ImportError::raw(error.to_string()));
                    }
                }
                this.controls_stale = true;
            },
        ));
        cx.notify();
    }

    /// Point the view at the connection a kept import was made for.
    fn recall_connection(&mut self) {
        let Some(saved) = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.connection.clone())
            .filter(|saved| !saved.id.is_empty())
        else {
            return;
        };
        self.profile = self
            .connections
            .iter()
            .find(|profile| profile.id.0.to_string() == saved.id)
            .cloned()
            .map(|mut profile| {
                if saved.database.is_some() {
                    profile.database = saved.database;
                }
                profile
            });
    }

    fn discard_kept(&mut self, id: &str, cx: &mut Context<Self>) {
        self.discarding = None;
        if let Err(error) = stage_dir().and_then(|dir| discard(&dir, id)) {
            self.fail(error);
        }
        self.refresh_kept(cx);
        cx.notify();
    }

    // Working on a staged file.

    /// Run `job` on the stage off the UI thread, then show the new state.
    fn work<R: Send + 'static>(
        &mut self,
        busy: Busy,
        cx: &mut Context<Self>,
        job: impl FnOnce(&mut Stage, &CancellationToken) -> Result<R, ImportError> + Send + 'static,
        done: impl FnOnce(&mut Self, R, &mut Context<Self>) + 'static,
    ) {
        if self.busy.is_some() {
            return;
        }
        let Some(mut stage) = self.stage.take() else {
            return;
        };
        let (filter, offset) = (self.filter, self.offset);
        let stop = self.begin(busy);
        self.guard = Some(kit::run_task(
            cx,
            move |_| async move {
                blocking(move || {
                    let result = job(&mut stage, &stop);
                    let snapshot = Snapshot::take(&stage, filter, offset);
                    Worked {
                        stage,
                        result,
                        snapshot,
                    }
                })
                .await
            },
            |this, result, cx| match result {
                Ok(worked) => {
                    if let Some(value) = this.finish(worked, cx) {
                        done(this, value, cx);
                    }
                }
                Err(error) => {
                    // The stage went down with the thread. It is on disk.
                    this.leave_stage(cx);
                    this.end();
                    this.fail(ImportError::raw(error.to_string()));
                }
            },
        ));
        cx.notify();
    }

    /// Take the stage back and show its state. The result, unless it failed.
    fn finish<R>(&mut self, worked: Worked<R>, cx: &mut Context<Self>) -> Option<R> {
        self.end();
        self.stage = Some(worked.stage);
        match worked.snapshot {
            Ok(snapshot) => {
                self.snapshot = Some(snapshot);
                self.rebuild_grids(cx);
            }
            Err(error) => self.fail(error),
        }
        match worked.result {
            Ok(value) => Some(value),
            Err(error) => {
                self.fail(error);
                None
            }
        }
    }

    fn rebuild_grids(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let columns = column_table(snapshot, self.profile.as_ref().map(|p| p.database_type));
        let rows = row_table(snapshot);
        self.column_grid = kit::grid(&columns, cx);
        self.row_grid = kit::grid(&rows, cx);
        self.selected_column = None;
        self.selected_row = None;
        self.column_editor = None;
        self.row_editor = None;
        self.grid_subscriptions.clear();
        if let Some(grid) = self.column_grid.clone() {
            let state = grid.read(cx).state.clone();
            self.grid_subscriptions
                .push(cx.observe(&state, move |this, _, cx| {
                    let picked = crate::tool_dialog::selected_source_row(&grid, cx);
                    if picked.is_some() && picked != this.selected_column {
                        this.selected_column = picked;
                        this.column_editor = None;
                        cx.notify();
                    }
                }));
        }
        if let Some(grid) = self.row_grid.clone() {
            let state = grid.read(cx).state.clone();
            self.grid_subscriptions
                .push(cx.observe(&state, move |this, _, cx| {
                    let picked = crate::tool_dialog::selected_source_row(&grid, cx);
                    if picked.is_some() && picked != this.selected_row {
                        this.selected_row = picked;
                        this.row_editor = None;
                        cx.notify();
                    }
                }));
        }
    }

    fn show_rows(&mut self, filter: RowFilter, offset: u64, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.filter = filter;
        self.offset = offset;
        self.work(Busy::Checking, cx, |_, _| Ok(()), |_, (), _| {});
    }

    /// Change the settings and check every open row again.
    fn change(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Settings, &Snapshot)) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let mut settings = snapshot.settings.clone();
        edit(&mut settings, snapshot);
        self.offset = 0;
        self.work(
            Busy::Checking,
            cx,
            move |stage, stop| stage.apply(settings, stop),
            |_, (), _| {},
        );
    }

    fn check_again(&mut self, cx: &mut Context<Self>) {
        self.work(
            Busy::Checking,
            cx,
            |stage, stop| stage.retry_refused(stop),
            |_, (), _| {},
        );
    }

    fn apply_rules(&mut self, cx: &mut Context<Self>) {
        let tokens: Vec<String> = self
            .controls
            .nulls
            .read(cx)
            .value()
            .split(',')
            .filter_map(blank_as_none)
            .collect();
        self.change(cx, move |settings, _| settings.rules.null_tokens = tokens);
    }

    // The target.

    /// The connection with the database typed next to it.
    fn target_profile(&self, cx: &App) -> Option<ConnectionProfile> {
        let mut profile = self.profile.clone()?;
        if let Some(database) = blank_as_none(&self.controls.database.read(cx).value()) {
            profile.database = Some(database);
        }
        Some(profile)
    }

    /// Look the table up and match the columns to it. Without such a table
    /// the import will create it.
    fn use_table(&mut self, cx: &mut Context<Self>) {
        let (Some(profile), Some(snapshot)) = (self.target_profile(cx), &self.snapshot) else {
            return;
        };
        let mut settings = snapshot.settings.clone();
        let was = settings.target.clone();
        settings.target.schema = self.controls.schema.read(cx).value().trim().to_string();
        settings.target.table = self.controls.table.read(cx).value().trim().to_string();
        if settings.target.table.is_empty() {
            self.error = settings.problem().map(ImportError);
            cx.notify();
            return;
        }
        // A mapping made for this very table, or by a template, is kept.
        let keep = was.table == settings.target.table && was.schema == settings.target.schema;
        let created_here = keep && was.create;
        let executor = self.ctx.services(&profile).queries.clone();
        let table = settings.target.clone();
        if self.busy.is_some() {
            return;
        }
        let how = kit::How {
            stop: Some(self.begin(Busy::Describing)),
            ..Default::default()
        };
        self.guard = Some(kit::run_signed_with(
            &self.ctx,
            [profile.clone()],
            how,
            cx,
            move |[asked], stop| async move {
                Ok(target::describe(executor, &asked, &table, &stop).await)
            },
            move |this, result: Result<Result<TargetShape, ImportError>, ReadError>, cx| {
                this.end();
                match result {
                    Ok(Ok(shape)) => {
                        this.fit(settings, shape, profile, keep, created_here, cx);
                    }
                    Ok(Err(error)) => this.fail(error),
                    Err(error) => this.fail(not_done(error)),
                }
            },
        ));
        cx.notify();
    }

    fn fit(
        &mut self,
        mut settings: Settings,
        shape: TargetShape,
        profile: ConnectionProfile,
        keep: bool,
        created_here: bool,
        cx: &mut Context<Self>,
    ) {
        let db = profile.database_type;
        let connection = ConnectionRef {
            id: profile.id.0.to_string(),
            name: profile.name.clone(),
            database: profile.database.clone(),
        };
        self.profile = Some(profile);
        self.work(
            Busy::Checking,
            cx,
            move |stage, stop| {
                let sent = stage.progress()?;
                let mut missing = Vec::new();
                // Once this import has made the table, it stays the import's
                // own: the mapping is fixed.
                if !(created_here && sent.table_create_sent) {
                    settings.target.create = !shape.exists();
                    if !shape.exists() {
                        for (plan, profile) in settings.columns.iter_mut().zip(stage.profiles()) {
                            if plan.native.take().is_some() || !keep && plan.target.is_none() {
                                *plan = profile.suggest();
                            }
                        }
                    } else if keep {
                        missing = target::refit(&mut settings, stage.profiles(), &shape, db);
                    } else {
                        target::map_to_existing(&mut settings, stage.profiles(), &shape, db);
                    }
                }
                stage.apply(settings, stop)?;
                stage.set_connection(&connection)?;
                Ok((missing, shape))
            },
            move |this, (missing, shape), _| {
                if !missing.is_empty() {
                    this.notices.push(localization::format(
                        "workbench.staged_import.ui.targets_missing",
                        &[("columns", missing.join(", "))],
                    ));
                }
                this.shape = Some(shape);
                this.controls_stale = true;
            },
        );
    }

    // Rows.

    fn save_row(&mut self, cx: &mut Context<Self>) {
        let (Some(editor), Some(snapshot)) = (&self.row_editor, &self.snapshot) else {
            return;
        };
        let n = editor.row.n;
        let mut cells = editor.row.cells.clone();
        cells.resize(snapshot.columns.len(), Cell::Absent);
        for (column, field) in &editor.fields {
            cells[*column] = edited_cell(&cells[*column], &field.read(cx).value());
        }
        self.work(
            Busy::Checking,
            cx,
            move |stage, _| stage.edit_row(n, &cells),
            |this, state, _| {
                if state == RowState::Quarantined {
                    this.notices
                        .push(text("workbench.staged_import.ui.still_wrong"));
                }
            },
        );
    }

    fn skip_row(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.row_editor else {
            return;
        };
        let (n, back) = (editor.row.n, editor.row.state == RowState::Skipped);
        self.work(
            Busy::Checking,
            cx,
            move |stage, _| {
                if back {
                    stage.unskip(n).map(|_| ())
                } else {
                    stage.skip(n)
                }
            },
            |_, (), _| {},
        );
    }

    fn skip_quarantined(&mut self, cx: &mut Context<Self>) {
        self.offset = 0;
        self.work(
            Busy::Checking,
            cx,
            |stage, _| stage.skip_quarantined(),
            |this, rows, _| {
                this.notices.push(localization::format(
                    "workbench.staged_import.ui.skipped",
                    &[("count", localization::count(rows))],
                ));
            },
        );
    }

    fn replace_values(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let picked = self
            .controls
            .replace_column
            .read(cx)
            .selected_value()
            .cloned();
        let Some(column) = position(&distinct(snapshot.columns.iter().cloned()), picked.as_ref())
        else {
            self.notices = vec![text("workbench.staged_import.ui.pick_column")];
            cx.notify();
            return;
        };
        let find = self.controls.find.read(cx).value().to_string();
        let with = self.controls.replace.read(cx).value().to_string();
        let with = if with.is_empty() {
            Cell::Null
        } else {
            Cell::Text(with)
        };
        self.offset = 0;
        self.work(
            Busy::Checking,
            cx,
            move |stage, stop| stage.replace_in_column(column, &find, &with, stop),
            |this, rows, _| {
                this.notices.push(localization::format(
                    "workbench.staged_import.ui.replaced",
                    &[("count", localization::count(rows))],
                ));
            },
        );
    }

    fn export_quarantine(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        let stem = snapshot
            .file
            .rsplit_once('.')
            .map_or(snapshot.file.as_str(), |(stem, _)| stem);
        let name = format!("{stem}-quarantine.csv");
        let picked =
            cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = picked.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let shown = path.display().to_string();
                let subject = shown.clone();
                this.work(
                    Busy::Checking,
                    cx,
                    move |stage, stop| {
                        let mut file = std::io::BufWriter::new(std::fs::File::create(&path)?);
                        let rows = stage.export(RowState::Quarantined, &mut file, stop)?;
                        let audit = record_in_audit_trail(
                            AuditAction::Export,
                            &stage.connection()?,
                            subject,
                            rows,
                        );
                        Ok((rows, audit.err()))
                    },
                    move |this, (rows, audit), _| {
                        this.notices.push(localization::format(
                            "workbench.staged_import.ui.exported",
                            &[("count", localization::count(rows)), ("file", shown)],
                        ));
                        this.notices
                            .extend(audit.map(|error| localization::message(&error.0)));
                    },
                );
            });
        })
        .detach();
    }

    /// A person looked in the table and knows.
    fn settle(&mut self, in_table: bool, cx: &mut Context<Self>) {
        self.work(
            Busy::Checking,
            cx,
            move |stage, _| stage.settle_by_hand(in_table),
            |_, (), _| {},
        );
    }

    // Loading.

    fn start_load(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile.clone().filter(|_| self.busy.is_none()) else {
            return;
        };
        if self.stage.is_none() || !self.confirming || self.refuses(&profile, cx) {
            return;
        }
        let stop = self.begin(Busy::Loading(None));
        // A token of its own: the load takes over the guard, and dropping this
        // one must not stop the load.
        let how = kit::How {
            stop: Some(stop.child_token()),
            ..Default::default()
        };
        // The staged file stays here until there is a sign-in to load it with.
        self.guard = Some(kit::run_signed_with(
            &self.ctx,
            [profile],
            how,
            cx,
            |[profile], _| async move { Ok(profile) },
            move |this, signed, cx| match signed {
                Ok(profile) if !stop.is_cancelled() => this.load_into(profile, stop, cx),
                Ok(_) => {
                    this.end();
                    this.fail(ImportError::cancelled());
                }
                Err(error) => {
                    this.end();
                    this.fail(not_done(error));
                }
            },
        ));
        cx.notify();
    }

    fn refuses(&mut self, profile: &ConnectionProfile, cx: &mut Context<Self>) -> bool {
        let Some(refusal) = write_refusal(profile) else {
            return false;
        };
        self.confirming = false;
        self.error = Some(ImportError::raw(refusal));
        cx.notify();
        true
    }

    fn load_into(
        &mut self,
        profile: ConnectionProfile,
        stop: CancellationToken,
        cx: &mut Context<Self>,
    ) {
        // Again: the sign-in may have taken minutes.
        if self.refuses(&profile, cx) {
            return self.end();
        }
        let Some(mut stage) = self.stage.take() else {
            return self.end();
        };
        let chunk_rows = self
            .controls
            .chunk
            .read(cx)
            .value()
            .trim()
            .parse()
            .unwrap_or(1000);
        let options = LoadOptions {
            chunk_rows,
            receipts: self.receipts,
            // Set from a fresh look at the database.
            table_exists: false,
        };
        let filter = self.filter;
        let executor = self.ctx.services(&profile).queries.clone();
        self.offset = 0;
        self.report = None;
        let (tx, rx) = mpsc::unbounded_channel();
        self.follow(rx, cx);
        let running = crate::quit_question::begin_job("workbench.staged_import.tab_title", cx);
        self.guard = Some(kit::run_task(
            cx,
            move |_| async move {
                let _running = running;
                let result = run_load(&mut stage, executor, &profile, options, &stop, tx).await;
                let snapshot = Snapshot::take(&stage, filter, 0);
                Ok(Worked {
                    stage,
                    result,
                    snapshot,
                })
            },
            |this, result: Result<Worked<(LoadReport, Option<ImportError>)>, ReadError>, cx| {
                match result {
                    Ok(worked) => {
                        if let Some((report, audit)) = this.finish(worked, cx) {
                            this.notices
                                .extend(report.warnings.iter().map(localization::message));
                            this.notices
                                .extend(audit.map(|error| localization::message(&error.0)));
                            this.report = Some(report);
                        }
                    }
                    Err(error) => {
                        this.leave_stage(cx);
                        this.end();
                        this.fail(ImportError::raw(error.to_string()));
                    }
                }
            },
        ));
        cx.notify();
    }

    // Templates.

    fn use_template(&mut self, profile: &ImportProfile, cx: &mut Context<Self>) {
        let template = serde_json::to_value(profile)
            .ok()
            .and_then(|value| Template::from_profile(&value));
        let Some(template) = template else {
            self.notices = vec![text("workbench.staged_import.ui.template_unreadable")];
            cx.notify();
            return;
        };
        if self.snapshot.is_some() {
            self.offset = 0;
            self.shape = None;
            self.work(
                Busy::Checking,
                cx,
                move |stage, stop| apply_template(stage, &template, stop),
                |this, notices, _| {
                    this.notices.extend(notices);
                    this.controls_stale = true;
                },
            );
        } else {
            self.overrides = Overrides::from_format(&template.format);
            self.template = Some(template);
            self.inspect(cx);
        }
    }

    fn save_template(&mut self, cx: &mut Context<Self>) {
        let (Some(snapshot), Some(profile)) = (&self.snapshot, &self.profile) else {
            return;
        };
        let Some(name) = blank_as_none(&self.controls.template_name.read(cx).value()) else {
            self.notices = vec![text("workbench.staged_import.ui.template_needs_name")];
            cx.notify();
            return;
        };
        let saved = wizard_profile(snapshot, profile, &name);
        let result = ImportProfiles::load().and_then(|mut store| {
            store.upsert(saved);
            store.save()
        });
        self.notices = vec![match result {
            Ok(()) => localization::format(
                "workbench.staged_import.ui.template_saved",
                &[("name", name)],
            ),
            Err(error) => error,
        }];
        self.refresh_templates();
        cx.notify();
    }
}

async fn run_load(
    stage: &mut Stage,
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    options: LoadOptions,
    stop: &CancellationToken,
    ticks: mpsc::UnboundedSender<Tick>,
) -> Result<(LoadReport, Option<ImportError>), ImportError> {
    let before = stage.totals()?.loaded;
    // Look again: the table may have changed since it was chosen.
    let target = stage.settings().target.clone();
    let shape = target::describe(executor, profile, &target, stop).await?;
    let mut sink = open_sink(profile)
        .await
        .map_err(|error| ImportError::raw(error.to_string()))?;
    let options = LoadOptions {
        table_exists: shape.exists(),
        ..options
    };
    let mut last = Instant::now();
    let report = load(stage, &mut sink, options, stop, &mut |totals| {
        if last.elapsed().as_millis() >= 200 {
            last = Instant::now();
            let _ = ticks.send(Tick::Totals(totals));
        }
    })
    .await?;
    let audit = record_in_audit_trail(
        AuditAction::Query,
        &stage.connection()?,
        target.label(),
        report.totals.loaded.saturating_sub(before),
    );
    Ok((report, audit.err()))
}

/// Apply a template to a staged file. What did not match comes back as text.
fn apply_template(
    stage: &mut Stage,
    template: &Template,
    stop: &CancellationToken,
) -> Result<Vec<String>, ImportError> {
    let epoch_1904 = stage.settings().rules.epoch_1904;
    // The NULL markers decide what the columns hold, so they come first.
    let mut rules_only = stage.settings().clone();
    rules_only.rules = template.settings.rules.clone();
    rules_only.rules.epoch_1904 = epoch_1904;
    stage.apply(rules_only, stop)?;
    let (settings, drift) = template.apply(stage.profiles(), epoch_1904);
    stage.apply(settings, stop)?;
    let mut notices = Vec::new();
    if !drift.missing.is_empty() {
        notices.push(localization::format(
            "workbench.staged_import.ui.drift_missing",
            &[("columns", drift.missing.join(", "))],
        ));
    }
    if !drift.new.is_empty() {
        notices.push(localization::format(
            "workbench.staged_import.ui.drift_new",
            &[("columns", drift.new.join(", "))],
        ));
    }
    Ok(notices)
}

/// A profile the import wizard can use too.
fn wizard_profile(snapshot: &Snapshot, profile: &ConnectionProfile, name: &str) -> ImportProfile {
    let settings = &snapshot.settings;
    let join = |parts: Vec<String>| parts.join(", ");
    ImportProfile {
        id: uuid::Uuid::new_v4(),
        name: name.to_string(),
        scope: ImportScope {
            engine: profile.database_type.display_name().to_string(),
            connection_id: profile.id.0,
            database: profile.database.clone().unwrap_or_default(),
            schema: settings.target.schema.clone(),
            table: settings.target.table.clone(),
        },
        delimiter: snapshot.format.delimiter.unwrap_or(',').to_string(),
        has_header: snapshot.format.has_header,
        sheet: snapshot.format.sheet.clone(),
        null_token: settings
            .rules
            .null_tokens
            .first()
            .cloned()
            .unwrap_or_default(),
        mapping_spec: join(
            settings
                .columns
                .iter()
                .map(|plan| plan.target.clone().unwrap_or_else(|| "-".to_string()))
                .collect(),
        ),
        types_spec: join(
            settings
                .columns
                .iter()
                .map(|plan| {
                    // The wizard has no type for these two.
                    match plan.ty {
                        ValueType::Float => ValueType::Decimal,
                        ValueType::DateTimeZone => ValueType::DateTime,
                        ty => ty,
                    }
                    .id()
                    .to_string()
                })
                .collect(),
        ),
        create_table: settings.target.create,
        bulk_insert: false,
        source_columns: snapshot.columns.clone(),
        is_default: false,
        source_pattern: source_pattern(&snapshot.file),
        staged: Some(Template::new(&snapshot.format, settings)),
    }
}

fn preview_table(found: &Inspection) -> ToolTable {
    let mut columns = vec![text_column(text("workbench.staged_import.ui.line"))];
    columns.extend(found.columns.iter().cloned().map(text_column));
    let width = found.columns.len();
    let rows = found
        .preview
        .iter()
        .map(|row| {
            let mut cells = vec![CellValue::String(row.line.to_string())];
            cells.extend((0..width).map(|i| shown(row.cells.get(i))));
            cells
        })
        .collect();
    ToolTable {
        columns,
        rows,
        truncated: false,
    }
}

fn column_table(snapshot: &Snapshot, db: Option<DatabaseType>) -> ToolTable {
    let rows = snapshot
        .settings
        .columns
        .iter()
        .zip(&snapshot.profiles)
        .map(|(plan, profile)| {
            let target = plan
                .target
                .clone()
                .unwrap_or_else(|| text("workbench.staged_import.ui.left_out"));
            let native = db
                .filter(|_| plan.target.is_some())
                .map(|db| target::native_type(plan, db))
                .unwrap_or_default();
            let note = profile
                .evidence(plan)
                .iter()
                .map(localization::message)
                .collect::<Vec<_>>()
                .join(" ");
            [
                plan.source.clone(),
                target,
                type_label(plan.ty),
                native,
                localization::count(profile.values),
                note,
            ]
            .map(CellValue::String)
            .to_vec()
        })
        .collect();
    ToolTable {
        columns: [
            text("workbench.staged_import.ui.column_in_file"),
            text("workbench.staged_import.ui.goes_to"),
            text("workbench.staged_import.ui.read_as"),
            text("workbench.staged_import.ui.column_type"),
            text("workbench.staged_import.ui.values"),
            text("workbench.staged_import.ui.evidence"),
        ]
        .map(text_column)
        .to_vec(),
        rows,
        truncated: false,
    }
}

/// The reasons of a row in one line, each with its column.
fn reasons_text(row: &StagedRow, columns: &[String]) -> String {
    row.reasons
        .iter()
        .map(|(column, reason)| {
            let why = localization::message(reason.message());
            match column.and_then(|at| columns.get(at)) {
                Some(column) => format!("{column}: {why}"),
                None => why,
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn row_table(snapshot: &Snapshot) -> ToolTable {
    let mut columns = vec![
        text_column(text("workbench.staged_import.ui.line")),
        text_column(text("workbench.staged_import.ui.state")),
        text_column(text("workbench.staged_import.ui.reason")),
    ];
    columns.extend(snapshot.columns.iter().cloned().map(text_column));
    let rows = snapshot
        .rows
        .iter()
        .map(|row| {
            let mut cells = vec![
                CellValue::String(row.line.to_string()),
                CellValue::String(state_label(row.state)),
                CellValue::String(reasons_text(row, &snapshot.columns)),
            ];
            cells.extend((0..snapshot.columns.len()).map(|i| shown(row.cells.get(i))));
            cells
        })
        .collect();
    ToolTable {
        columns,
        rows,
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_look_at_a_row_does_not_change_it() {
        let quoted = Cell::Quoted(String::new());
        assert_eq!(edited_cell(&quoted, ""), quoted);
        assert_eq!(edited_cell(&Cell::Absent, ""), Cell::Absent);
        let date = Cell::Date("2024-01-02T00:00:00".into());
        assert_eq!(edited_cell(&date, "2024-01-02T00:00:00"), date);
        assert_eq!(
            edited_cell(&date, "2024-01-03"),
            Cell::Text("2024-01-03".into())
        );
        assert_eq!(edited_cell(&Cell::Text("x".into()), ""), Cell::Null);
        assert_eq!(
            edited_cell(&Cell::Quoted("a".into()), "NULL"),
            Cell::Quoted("NULL".into())
        );
    }

    #[test]
    fn two_connections_with_one_name_can_be_told_apart() {
        let labels = distinct(["a", "a", "b"].map(str::to_string).into_iter());
        assert_eq!(labels, ["a", "a (2)", "b"]);
        assert_eq!(position(&labels, Some(&"a (2)".to_string())), Some(1));
    }

    #[test]
    fn choices_and_their_labels_have_the_same_length() {
        assert_eq!(delimiter_labels().len(), DELIMITERS.len());
        assert_eq!(encoding_labels().len(), encoding::CHOICES.len() + 1);
        assert_eq!(header_labels().len(), HEADERS.len());
        assert_eq!(filter_labels().len(), FILTERS.len());
        assert_eq!(type_labels().len(), ValueType::ALL.len());
    }
}

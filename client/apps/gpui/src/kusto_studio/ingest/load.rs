//! The load wizard: choose data, choose a table, look at what each column
//! becomes, check every value, choose how it travels, confirm, and read
//! what landed.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{AnyElement, Context, Entity, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_engines::kusto::ingest::SendError;
use sqlly_kusto::RawTable;
use sqlly_kusto::ingest_plan::commands::{
    create_table, database_streaming_policy, ingest_inline, landed_command, load_tag,
    read_streaming_policy, read_table_schema, streaming_policy, table_schema,
};
use sqlly_kusto::ingest_plan::encode::{Finding, NoteCounts, Target};
use sqlly_kusto::ingest_plan::outcome::{Found, found, is_refusal};
use sqlly_kusto::ingest_plan::queue::QueueFailure;
use sqlly_kusto::ingest_plan::reader::ReadError;
use sqlly_kusto::ingest_plan::route::{Closed, RouteInput};
use sqlly_kusto::ingest_plan::survey::column_name;
use sqlly_kusto::ingest_plan::values::{Problem as ValueProblem, convert};
use sqlly_kusto::ingest_plan::{
    BatchingPolicy, ColumnSpec, LoadReport, PieceResult, Raw, Route, ScalarType, Verdict,
};
use sqlly_kusto::text::{entity, string_literal};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::super::StudioContext;
use super::super::kit::{self, CancelOnDrop, Load};
use super::forms::{Name, code_block, confirm_box, heading, is_direct, may_write, note};
use super::run::{self, Checked, Content, Inspected, Plan, Problem, Sent, Source, Trouble};
use crate::background_tasks::human_bytes;
use crate::extent_xray::model::FetchError;
use crate::form_controls::{checkbox_row, field, labeled_row};
use crate::localization::{count, format, text};
use crate::segmented::segmented_control;
use crate::theme::Theme;

const ID: &str = "kusto-load";

/// Work in progress on a file.
enum Step<T> {
    Idle,
    Busy(u64),
    Done(T),
    Failed(Problem),
}

impl<T> Step<T> {
    fn done(&self) -> Option<&T> {
        match self {
            Self::Done(value) => Some(value),
            _ => None,
        }
    }

    fn is_busy(&self) -> bool {
        matches!(self, Self::Busy(_))
    }
}

/// The table the data goes to.
enum Destination {
    Unknown,
    Looking,
    /// No table of this name that the account can see.
    New,
    Existing {
        columns: Vec<ColumnSpec>,
        streaming: Option<bool>,
    },
    /// The table is there, and its columns could not be read.
    Unreadable,
    Failed(FetchError),
}

struct Column {
    target: ColumnSpec,
    source: Option<usize>,
}

enum Sending {
    Idle,
    /// Making the table or reading its columns once more.
    Preparing,
    Busy(u64),
    /// Nothing was sent.
    NotStarted(NotStarted),
    Done(Sent),
}

enum NotStarted {
    /// The command that makes or sets up the table. `made`: a new table was
    /// created before the step that failed.
    Setup { error: FetchError, made: bool },
    /// The table's columns are not the ones that were checked.
    ColumnsDiffer,
    /// The connection became read-only while the table was prepared. `made`:
    /// a new table was created before that.
    ReadOnly { made: bool },
}

pub struct LoadView {
    ctx: StudioContext,
    pasting: bool,
    paste: Entity<TextareaState>,
    file: Option<Source>,
    has_header: bool,
    inspected: Step<Arc<Inspected>>,
    table: Entity<InputState>,
    destination: Destination,
    columns: Vec<Column>,
    allow_rounding: bool,
    checked: Step<Checked>,
    route: Option<Route>,
    batching: Entity<InputState>,
    preview: Option<Entity<SqllyDataTable>>,
    confirming: bool,
    sending: Sending,
    load_id: String,
    found: Load<Found>,
    failures: Option<Result<Vec<QueueFailure>, SendError>>,
    lookup: Option<CancelOnDrop>,
    command: Option<CancelOnDrop>,
    /// Stops the file pass or the load that runs.
    work: CancellationToken,
    _subscriptions: Vec<gpui::Subscription>,
}

impl Drop for LoadView {
    fn drop(&mut self) {
        self.work.cancel();
    }
}

impl LoadView {
    pub fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let paste = cx.new(|cx| TextareaState::new(window, cx).auto_grow(4, 12));
        let table = cx.new(|cx| InputState::new(window, cx));
        let batching = cx.new(|cx| InputState::new(window, cx));
        let subscriptions = vec![
            cx.subscribe(&paste, |this, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.source_changed(cx);
                }
            }),
            cx.subscribe(&table, |this, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.table_changed(cx);
                }
            }),
            cx.subscribe(&batching, |this, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    this.confirming = false;
                    cx.notify();
                }
            }),
        ];
        Self {
            ctx,
            pasting: false,
            paste,
            file: None,
            has_header: true,
            inspected: Step::Idle,
            table,
            destination: Destination::Unknown,
            columns: Vec::new(),
            allow_rounding: false,
            checked: Step::Idle,
            route: None,
            batching,
            preview: None,
            confirming: false,
            sending: Sending::Idle,
            load_id: String::new(),
            found: Load::Idle,
            failures: None,
            lookup: None,
            command: None,
            work: CancellationToken::new(),
            _subscriptions: subscriptions,
        }
    }

    fn is_sending(&self) -> bool {
        matches!(self.sending, Sending::Preparing | Sending::Busy(_))
    }

    /// Everything after the source is stale. A load that runs goes on: it
    /// has its own copy of what was confirmed.
    fn source_changed(&mut self, cx: &mut Context<Self>) {
        if self.is_sending() {
            return;
        }
        self.work.cancel();
        self.inspected = Step::Idle;
        self.columns.clear();
        self.unchecked(cx);
    }

    fn table_changed(&mut self, cx: &mut Context<Self>) {
        if self.is_sending() {
            return;
        }
        self.lookup = None;
        self.destination = Destination::Unknown;
        self.columns.clear();
        self.unchecked(cx);
    }

    /// The check, and the confirmation, were for other choices.
    fn unchecked(&mut self, cx: &mut Context<Self>) {
        if self.is_sending() {
            return;
        }
        if self.checked.is_busy() {
            self.work.cancel();
        }
        self.checked = Step::Idle;
        self.route = None;
        self.confirming = false;
        self.sending = Sending::Idle;
        self.found = Load::Idle;
        self.failures = None;
        self.build_preview(cx);
        cx.notify();
    }

    fn table_name(&self, cx: &gpui::App) -> String {
        self.table.read(cx).value().trim().to_string()
    }

    fn choose_file(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| {
                    if this.is_sending() {
                        return;
                    }
                    this.file = Some(Source::File(path));
                    this.source_changed(cx);
                    this.inspect(cx);
                });
            }
        })
        .detach();
    }

    /// Run `work` on a blocking thread, showing its progress in the step
    /// `step` picks, and give the result to `done`.
    fn background<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&run::Progress, &CancellationToken) -> T + Send + 'static,
        show: impl Fn(&mut Self, u64) + 'static,
        done: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) {
        self.work = CancellationToken::new();
        let cancel = self.work.clone();
        let (progress, mut steps) = mpsc::unbounded_channel();
        let task = crate::tokio_handle().spawn_blocking({
            let cancel = cancel.clone();
            move || work(&progress, &cancel)
        });
        cx.spawn(async move |this, cx| {
            while let Some(records) = steps.recv().await {
                if cancel.is_cancelled() {
                    return;
                }
                let _ = this.update(cx, |this, cx| {
                    show(this, records);
                    cx.notify();
                });
            }
            let Ok(result) = task.await else {
                return;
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
    }

    fn inspect(&mut self, cx: &mut Context<Self>) {
        // The file dialog can still be open when a load starts.
        if self.is_sending() {
            return;
        }
        let source = if self.pasting {
            Some(Source::Pasted(self.paste.read(cx).value().as_ref().into()))
        } else {
            self.file.clone()
        };
        let Some(source) = source else {
            return;
        };
        self.source_changed(cx);
        self.inspected = Step::Busy(0);
        let has_header = self.has_header;
        self.background(
            move |progress, cancel| run::inspect(source, has_header, progress, cancel),
            |this, records| this.inspected = Step::Busy(records),
            |this, result, cx| {
                this.inspected = match result {
                    Ok(inspected) => Step::Done(Arc::new(inspected)),
                    Err(problem) => Step::Failed(problem),
                };
                this.match_columns(cx);
            },
            cx,
        );
        cx.notify();
    }

    /// Find out whether the table exists, what its columns are, and whether
    /// it takes streaming.
    fn look_up(&mut self, cx: &mut Context<Self>) {
        let table = self.table_name(cx);
        if table.is_empty() {
            return;
        }
        self.table_changed(cx);
        self.destination = Destination::Looking;
        let command = std::format!(
            ".show tables | where TableName == {} | project TableName",
            string_literal(&table)
        );
        let ctx = self.ctx.clone();
        self.lookup = Some(kit::run_read(
            &ctx,
            command,
            cx,
            move |this, result, cx| match result {
                Err(error) => this.destination = Destination::Failed(error),
                Ok(found) if found.rows.is_empty() => {
                    this.destination = Destination::New;
                    this.match_columns(cx);
                }
                Ok(_) => this.read_columns(table, cx),
            },
        ));
        cx.notify();
    }

    fn read_columns(&mut self, table: String, cx: &mut Context<Self>) {
        let ctx = self.ctx.clone();
        let command = table_schema(&table);
        self.lookup = Some(kit::run_read(
            &ctx,
            command,
            cx,
            move |this, result, cx| match result.map(|answer| read_table_schema(&answer)) {
                Err(error) => this.destination = Destination::Failed(error),
                Ok(None) => this.destination = Destination::Unreadable,
                Ok(Some(columns)) => {
                    this.destination = Destination::Existing {
                        columns,
                        streaming: None,
                    };
                    this.match_columns(cx);
                    this.read_streaming(streaming_policy(&table), true, cx);
                }
            },
        ));
    }

    /// The table's own policy counts first, then the database's. A policy
    /// that cannot be read leaves streaming closed.
    fn read_streaming(&mut self, command: String, of_table: bool, cx: &mut Context<Self>) {
        let ctx = self.ctx.clone();
        self.lookup = Some(kit::run_read(&ctx, command, cx, move |this, result, cx| {
            let enabled = result
                .ok()
                .and_then(|answer| read_streaming_policy(&answer));
            if enabled.is_none() && of_table {
                let database = this.ctx.database();
                this.read_streaming(database_streaming_policy(&database), false, cx);
            } else if let Destination::Existing { streaming, .. } = &mut this.destination {
                *streaming = enabled;
            }
        }));
    }

    /// Pair the table's columns with the file's by name; a new table gets
    /// the file's columns.
    fn match_columns(&mut self, cx: &mut Context<Self>) {
        let Some(inspected) = self.inspected.done() else {
            return;
        };
        let source = inspected.columns();
        self.columns = match &self.destination {
            Destination::New => {
                let mut taken = Vec::new();
                source
                    .iter()
                    .enumerate()
                    .map(|(at, column)| {
                        let name = column_name(&column.name, &taken);
                        taken.push(name.clone());
                        Column {
                            target: ColumnSpec {
                                name,
                                ty: column.ty,
                            },
                            source: Some(at),
                        }
                    })
                    .collect()
            }
            Destination::Existing { columns, .. } => columns
                .iter()
                .map(|target| Column {
                    target: target.clone(),
                    source: source
                        .iter()
                        .position(|c| c.name == target.name)
                        .or_else(|| {
                            source
                                .iter()
                                .position(|c| c.name.eq_ignore_ascii_case(&target.name))
                        }),
                })
                .collect(),
            _ => return,
        };
        self.unchecked(cx);
    }

    fn targets(&self) -> Vec<Target> {
        let is_new = matches!(self.destination, Destination::New);
        self.columns
            .iter()
            .filter(|column| !is_new || column.source.is_some())
            .map(|column| Target {
                name: column.target.name.clone(),
                ty: column.target.ty,
                source: column.source,
            })
            .collect()
    }

    /// The first records as the table will have them.
    fn build_preview(&mut self, cx: &mut Context<Self>) {
        self.preview = None;
        let Some(Content::Text { survey, .. }) =
            self.inspected.done().map(|inspected| &inspected.content)
        else {
            return;
        };
        let targets = self.targets();
        if targets.is_empty() {
            return;
        }
        let rows = survey
            .sample
            .iter()
            .map(|record| {
                targets
                    .iter()
                    .map(|target| {
                        let raw = target
                            .source
                            .and_then(|at| record.get(at))
                            .unwrap_or(&Raw::Missing);
                        match convert(raw, target.ty, self.allow_rounding) {
                            Ok(converted) => {
                                converted.text.map_or(CellValue::Null, CellValue::String)
                            }
                            Err(_) => CellValue::String(std::format!("⚠ {}", raw_text(raw))),
                        }
                    })
                    .collect()
            })
            .collect();
        let table = RawTable {
            columns: targets
                .iter()
                .map(|target| ResultColumn {
                    name: target.name.clone(),
                    data_type: target.ty.kql().to_string(),
                    nullable: true,
                })
                .collect(),
            rows,
            truncated: false,
        };
        self.preview = kit::grid(&table, cx);
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        let Some(inspected) = self.inspected.done().cloned() else {
            return;
        };
        let targets = self.targets();
        if !targets.iter().any(|target| target.source.is_some()) {
            return;
        }
        self.unchecked(cx);
        self.checked = Step::Busy(0);
        self.load_id = uuid::Uuid::new_v4().to_string();
        let allow_rounding = self.allow_rounding;
        self.background(
            move |progress, cancel| {
                run::check(&inspected, targets, allow_rounding, progress, cancel)
            },
            |this, records| this.checked = Step::Busy(records),
            |this, result, cx| {
                this.checked = match result {
                    Ok(checked) => Step::Done(checked),
                    Err(problem) => Step::Failed(problem),
                };
                this.route = this.route_input(cx).and_then(|input| input.best());
            },
            cx,
        );
        cx.notify();
    }

    fn inline_command(&self, cx: &gpui::App) -> Option<String> {
        let csv = self.checked.done()?.inline.as_ref()?;
        Some(ingest_inline(
            &self.table_name(cx),
            &load_tag(&self.load_id),
            csv,
        ))
    }

    fn route_input(&self, cx: &gpui::App) -> Option<RouteInput> {
        let checked = self.checked.done()?;
        let inspected = self.inspected.done()?;
        let (new_table, streaming_enabled) = match &self.destination {
            Destination::New => (true, None),
            Destination::Existing { streaming, .. } => (false, *streaming),
            _ => return None,
        };
        // The engine tidies query text before sending it. Data must not be
        // tidied, so a command it would change is not used.
        let placeholder = sqlly_intel::metadata::kusto_dialect::KUSTO_CURRENT_DATABASE_PLACEHOLDER;
        let command_safe = self.inline_command(cx).is_some_and(|command| {
            sqlly_lang::kql::directives::normalize(&command).trim() == command.trim()
                && !command.contains(placeholder)
        });
        Some(RouteInput {
            bytes: checked.bytes,
            largest_record: checked.largest_record,
            binary: matches!(inspected.content, Content::Binary { .. }),
            streaming_enabled,
            new_table,
            direct: is_direct(&self.ctx.profile),
            local_emulator: sqlly_core::KustoEndpoint::parse(&self.ctx.profile.server)
                .is_ok_and(|endpoint| endpoint.local),
            command_safe,
        })
    }

    /// `None` when the field is blank: the service's own policy stays.
    /// `Some(None)` when it does not read.
    fn batching_policy(&self, cx: &gpui::App) -> Option<Option<BatchingPolicy>> {
        let typed = self.batching.read(cx).value().trim().to_string();
        (!typed.is_empty()).then(|| {
            typed
                .parse()
                .ok()
                .map(|seconds| BatchingPolicy {
                    seconds,
                    ..BatchingPolicy::default()
                })
                .filter(BatchingPolicy::in_range)
        })
    }

    fn can_load(&self, cx: &gpui::App) -> bool {
        let ready = self
            .checked
            .done()
            .is_some_and(|checked| checked.findings.is_empty());
        let open = self.route.is_some_and(|route| {
            self.route_input(cx)
                .is_some_and(|input| input.closed(route).is_none())
        });
        let is_new = matches!(self.destination, Destination::New);
        ready
            && open
            && !self.is_sending()
            && may_write(&self.ctx.profile_for_change())
            && !(is_new && self.batching_policy(cx) == Some(None))
    }

    /// The commands that make a new table, in order.
    fn setup_commands(&self, cx: &gpui::App) -> Vec<String> {
        if !matches!(self.destination, Destination::New) {
            return Vec::new();
        }
        let table = self.table_name(cx);
        let columns: Vec<ColumnSpec> = self
            .targets()
            .into_iter()
            .map(|target| ColumnSpec {
                name: target.name,
                ty: target.ty,
            })
            .collect();
        let mut commands = vec![create_table(&table, &columns)];
        if let Some(Some(policy)) = self.batching_policy(cx) {
            commands.push(policy.command(&table));
        }
        commands
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        self.confirming = false;
        if !self.can_load(cx) {
            return;
        }
        let (Some(inspected), Some(checked), Some(route)) = (
            self.inspected.done().cloned(),
            self.checked.done(),
            self.route,
        ) else {
            return;
        };
        let records = checked.records;
        let inline = self.inline_command(cx);
        let mut profile = self.ctx.profile_for_change();
        let database = self.ctx.database();
        profile.database = Some(database.clone());
        let plan = Plan {
            profile,
            database,
            table: self.table_name(cx),
            load_id: self.load_id.clone(),
            route,
            inspected,
            targets: self.targets(),
            allow_rounding: self.allow_rounding,
            records,
        };
        self.sending = Sending::Preparing;
        self.found = Load::Idle;
        self.failures = None;
        let mut setup = self.setup_commands(cx);
        setup.reverse();
        self.set_up(setup, false, plan, inline, cx);
        cx.notify();
    }

    /// Run the setup commands one after another, last in `rest` first, then
    /// verify the table. The first command creates it, so `made` is whether
    /// one has run.
    fn set_up(
        &mut self,
        mut rest: Vec<String>,
        made: bool,
        plan: Plan,
        inline: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(command) = rest.pop() else {
            return self.verify_columns(made, plan, inline, cx);
        };
        let ctx = self.ctx.clone();
        self.command = Some(kit::run_change(
            &ctx,
            command,
            cx,
            move |this, result, cx| match result {
                Ok(_) => this.set_up(rest, true, plan, inline, cx),
                Err(error) => {
                    this.sending = Sending::NotStarted(NotStarted::Setup { error, made });
                }
            },
        ));
    }

    /// `.create table` succeeds without doing anything when a table of the
    /// name exists, and an existing table may have changed since it was
    /// looked up. The data is laid out by position, so the columns must be
    /// exactly the ones it was checked against.
    fn verify_columns(
        &mut self,
        made: bool,
        mut plan: Plan,
        inline: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let ctx = self.ctx.clone();
        let command = table_schema(&plan.table);
        self.command = Some(kit::run_read(&ctx, command, cx, move |this, result, cx| {
            let columns = match result {
                Ok(answer) => read_table_schema(&answer),
                Err(error) => {
                    this.sending = Sending::NotStarted(NotStarted::Setup { error, made });
                    return;
                }
            };
            let same = columns.is_some_and(|columns| {
                columns.len() == plan.targets.len()
                    && columns.iter().zip(&plan.targets).all(|(column, target)| {
                        column.name == target.name && column.ty == target.ty
                    })
            });
            if !same {
                this.sending = Sending::NotStarted(NotStarted::ColumnsDiffer);
                return;
            }
            if matches!(this.destination, Destination::New) {
                // The table is there now, with only the columns it was given.
                this.columns.retain(|column| column.source.is_some());
                this.destination = Destination::Existing {
                    columns: this.columns.iter().map(|c| c.target.clone()).collect(),
                    streaming: None,
                };
                // The next load may stream if the database allows it.
                this.read_streaming(streaming_policy(&plan.table), true, cx);
            }
            // The rules may have changed since the load was confirmed.
            let profile = this.ctx.profile_for_change();
            if !may_write(&profile) {
                this.sending = Sending::NotStarted(NotStarted::ReadOnly { made });
                return;
            }
            plan.profile = ConnectionProfile {
                database: Some(plan.database.clone()),
                ..profile
            };
            match (plan.route, inline) {
                (Route::Inline, Some(command)) => this.send_inline(plan, command, cx),
                _ => this.send(plan, cx),
            }
        }));
    }

    fn send_inline(&mut self, plan: Plan, command: String, cx: &mut Context<Self>) {
        self.sending = Sending::Busy(0);
        let ctx = self.ctx.clone();
        self.command = Some(kit::run_change(
            &ctx,
            command,
            cx,
            move |this, result, cx| {
                let records = plan.records.unwrap_or(0);
                let mut report = LoadReport::new(Route::Inline, plan.records);
                report.pieces.push(inline_result(result.map(drop), records));
                this.finished(
                    Sent {
                        report,
                        trouble: None,
                    },
                    cx,
                );
            },
        ));
    }

    fn send(&mut self, plan: Plan, cx: &mut Context<Self>) {
        self.sending = Sending::Busy(0);
        self.work = CancellationToken::new();
        let (progress, mut steps) = mpsc::unbounded_channel();
        let cancel = self.work.clone();
        let (route, records) = (plan.route, plan.records);
        let task = crate::tokio_handle().spawn(async move {
            // The data goes out without the query services.
            let what = format!("data sent for loading into {}", plan.table);
            crate::app::production_rules::admit_change(&plan.profile, None, &what).await?;
            Ok::<_, sqlly_core::DisplayMessage>(run::send(plan, progress, cancel).await)
        });
        cx.spawn(async move |this, cx| {
            while let Some(records) = steps.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.sending = Sending::Busy(records);
                    cx.notify();
                });
            }
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(sent)) => this.finished(sent, cx),
                    Ok(Err(refusal)) => {
                        let mut report = LoadReport::new(route, records);
                        report.pieces.push(PieceResult::Refused {
                            records: records.unwrap_or(0),
                            reason: crate::localization::message(&refusal),
                        });
                        let trouble = None;
                        this.finished(Sent { report, trouble }, cx);
                    }
                    Err(error) => {
                        let mut report = LoadReport::new(Route::Queued, None);
                        report.pieces.push(PieceResult::NoAnswer {
                            records: 0,
                            reason: error.to_string(),
                        });
                        this.finished(
                            Sent {
                                report,
                                trouble: None,
                            },
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn finished(&mut self, sent: Sent, cx: &mut Context<Self>) {
        // The same data must be checked again before it can be sent again.
        self.checked = Step::Idle;
        self.route = None;
        // A load that was stopped still has its results to read.
        self.work = CancellationToken::new();
        let counts = sent.report.route != Route::Streaming && !sent.report.pieces.is_empty();
        self.sending = Sending::Done(sent);
        if counts {
            self.count_landed(cx);
        }
    }

    /// Count the rows under this load's tag, and ask for reported failures.
    fn count_landed(&mut self, cx: &mut Context<Self>) {
        let Sending::Done(sent) = &self.sending else {
            return;
        };
        let expected = sent.report.expected;
        let source_ids: Vec<String> = sent
            .report
            .pieces
            .iter()
            .filter_map(|piece| match piece {
                PieceResult::Queued { source_id, .. } => Some(source_id.clone()),
                _ => None,
            })
            .collect();
        self.found = Load::Loading;
        let command = landed_command(&self.table_name(cx), &load_tag(&self.load_id));
        let ctx = self.ctx.clone();
        self.command = Some(kit::run_read(&ctx, command, cx, move |this, result, _| {
            this.found = match result {
                Ok(answer) => Load::Ready(found(&answer, expected)),
                Err(error) => Load::Error(error),
            };
        }));
        if source_ids.is_empty() {
            return;
        }
        let task = crate::tokio_handle().spawn(run::failures(
            self.ctx.profile.clone(),
            source_ids,
            self.work.clone(),
        ));
        cx.spawn(async move |this, cx| {
            if let Ok(result) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.failures = Some(result);
                    cx.notify();
                });
            }
        })
        .detach();
    }
}

fn raw_text(raw: &Raw) -> &str {
    match raw {
        Raw::Missing | Raw::Null => "",
        Raw::Text(t) | Raw::JsonString(t) | Raw::Json(t) => t,
    }
}

fn problem_text(problem: &Problem) -> String {
    let at = |key: &str, record: u64| format(key, &[("record", count(record))]);
    match problem {
        Problem::Read(error) => match error {
            ReadError::Io(error) => format(
                "kusto_studio.ingest.file.cannot_read",
                &[("reason", error.to_string())],
            ),
            ReadError::NotUtf8File => text("kusto_studio.ingest.file.not_utf8"),
            ReadError::NotUtf8 { record } => at("kusto_studio.ingest.file.bad_utf8", *record),
            ReadError::UnclosedQuote { record } => {
                at("kusto_studio.ingest.file.unclosed_quote", *record)
            }
            ReadError::StrayQuote { record } => at("kusto_studio.ingest.file.stray_quote", *record),
            ReadError::BadJson { record, detail } => format(
                "kusto_studio.ingest.file.bad_json",
                &[("record", count(*record)), ("reason", detail.clone())],
            ),
            ReadError::NotAnObject { record } => {
                at("kusto_studio.ingest.file.not_an_object", *record)
            }
            ReadError::RepeatedProperty { record, name } => format(
                "kusto_studio.ingest.file.repeated_property",
                &[("record", count(*record)), ("name", name.clone())],
            ),
            ReadError::RecordTooLarge { record } => {
                at("kusto_studio.ingest.file.record_too_large", *record)
            }
            ReadError::Stopped => text("kusto_studio.ingest.file.stopped"),
        },
        Problem::Empty => text("kusto_studio.ingest.file.empty"),
        Problem::TooManyColumns => text("kusto_studio.ingest.file.too_many_columns"),
        Problem::UnknownFormat => text("kusto_studio.ingest.file.unknown_format"),
        Problem::NotAvro => text("kusto_studio.ingest.file.not_avro"),
        Problem::Unreadable(reason) => format(
            "kusto_studio.ingest.file.unreadable",
            &[("reason", reason.clone())],
        ),
        Problem::TooLarge => format(
            "kusto_studio.ingest.file.too_large",
            &[("size", human_bytes(run::MAX_BINARY_BYTES))],
        ),
        Problem::Changed => text("kusto_studio.ingest.file.changed"),
    }
}

fn finding_text(finding: &Finding, targets: &[Target]) -> String {
    let column = targets
        .get(finding.column)
        .map(|target| std::format!("{} ({})", target.name, target.ty.kql()))
        .unwrap_or_default();
    let key = match finding.problem {
        ValueProblem::WrongType => "kusto_studio.ingest.finding.wrong_type",
        ValueProblem::OutOfRange => "kusto_studio.ingest.finding.out_of_range",
        ValueProblem::LosesDigits => "kusto_studio.ingest.finding.loses_digits",
        ValueProblem::NotFinite => "kusto_studio.ingest.finding.not_finite",
        ValueProblem::TooLong => "kusto_studio.ingest.finding.too_long",
    };
    format(
        key,
        &[
            ("column", column),
            ("count", count(finding.count)),
            ("record", count(finding.first_record)),
            ("example", finding.example.replace(['\n', '\r'], " ")),
        ],
    )
}

fn route_name(route: Route) -> String {
    text(match route {
        Route::Inline => "kusto_studio.ingest.route.inline_option",
        Route::Streaming => "kusto_studio.ingest.route.streaming_option",
        Route::Queued => "kusto_studio.ingest.route.queued_option",
    })
}

fn route_text(route: Route) -> String {
    text(match route {
        Route::Inline => "kusto_studio.ingest.route.inline_about",
        Route::Streaming => "kusto_studio.ingest.route.streaming_about",
        Route::Queued => "kusto_studio.ingest.route.queued_about",
    })
}

fn closed_text(closed: Closed) -> String {
    text(match closed {
        Closed::TooLargeForInline => "kusto_studio.ingest.route.too_large_inline",
        Closed::NotCommandSafe => "kusto_studio.ingest.route.not_command_safe",
        Closed::BinaryFile | Closed::FormatNotStreamed => "kusto_studio.ingest.route.binary_file",
        Closed::StreamingOff => "kusto_studio.ingest.route.streaming_off",
        Closed::RecordTooLargeToStream => "kusto_studio.ingest.route.record_too_large",
        Closed::NeedsDirectConnection => "kusto_studio.ingest.route.needs_direct",
        Closed::NoIngestionService => "kusto_studio.ingest.route.no_service",
    })
}

impl LoadView {
    fn render_source(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let this = cx.entity();
        let busy = self.is_sending();
        let body = if self.pasting {
            div()
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .child(
                    Textarea::new(&self.paste)
                        .font_family(Theme::editor_font_family())
                        .disabled(busy),
                )
                .child(
                    div().flex().child(
                        Button::new((ID, 1usize))
                            .small()
                            .outline()
                            .disabled(busy)
                            .label(text("kusto_studio.ingest.load.read_paste_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.inspect(cx))),
                    ),
                )
        } else {
            let name = match &self.file {
                Some(Source::File(path)) => path.display().to_string(),
                _ => text("kusto_studio.ingest.load.file_types"),
            };
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .child(
                    Button::new((ID, 2usize))
                        .small()
                        .outline()
                        .disabled(busy)
                        .label(text("kusto_studio.ingest.load.choose_file_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
                )
                .child(note(name, Theme::text_dim()))
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(div().flex().child(segmented_control(
                "kusto-load-source",
                [
                    (false, text("kusto_studio.ingest.load.file_option")),
                    (true, text("kusto_studio.ingest.load.paste_option")),
                ],
                self.pasting,
                move |pasting, _, cx| {
                    this.update(cx, |this, cx| {
                        if !this.is_sending() && this.pasting != pasting {
                            this.pasting = pasting;
                            this.source_changed(cx);
                        }
                    });
                },
            )))
            .child(body)
            .child(checkbox_row(
                Checkbox::new((ID, 3usize))
                    .checked(self.has_header)
                    .disabled(busy)
                    .label(text("kusto_studio.ingest.load.header_checkbox"))
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.has_header = *on;
                        if this.inspected.done().is_some() {
                            this.inspect(cx);
                        } else {
                            this.source_changed(cx);
                        }
                    })),
            ))
            .children(self.render_inspected())
            .into_any_element()
    }

    fn render_inspected(&self) -> Vec<AnyElement> {
        match &self.inspected {
            Step::Idle => Vec::new(),
            Step::Busy(records) => vec![note(
                format(
                    "kusto_studio.ingest.load.reading",
                    &[("count", count(*records))],
                ),
                Theme::text_dim(),
            )],
            Step::Failed(problem) => vec![note(problem_text(problem), Theme::error())],
            Step::Done(inspected) => match &inspected.content {
                Content::Text { survey, .. } => {
                    let mut out = vec![note(
                        format(
                            "kusto_studio.ingest.load.read_records",
                            &[
                                ("records", count(survey.records)),
                                ("columns", count(survey.columns.len())),
                                ("size", human_bytes(inspected.bytes)),
                            ],
                        ),
                        Theme::text(),
                    )];
                    if let Some(uneven) = survey.uneven {
                        out.push(note(
                            format(
                                "kusto_studio.ingest.load.uneven_records",
                                &[
                                    ("count", count(uneven.records)),
                                    ("record", count(uneven.first_record)),
                                    ("found", count(uneven.found)),
                                    ("expected", count(uneven.expected)),
                                ],
                            ),
                            Theme::warning(),
                        ));
                    }
                    out
                }
                Content::Binary { columns, .. } => vec![note(
                    format(
                        "kusto_studio.ingest.load.read_binary",
                        &[
                            ("columns", count(columns.len())),
                            ("size", human_bytes(inspected.bytes)),
                        ],
                    ),
                    Theme::warning(),
                )],
            },
        }
    }

    fn render_table(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let state = match &self.destination {
            Destination::Unknown => None,
            Destination::Looking => Some(kit::loading()),
            Destination::New => Some(note(
                text("kusto_studio.ingest.load.table_is_new"),
                Theme::text(),
            )),
            Destination::Existing { columns, .. } => Some(note(
                format(
                    "kusto_studio.ingest.load.table_exists",
                    &[("count", count(columns.len()))],
                ),
                Theme::text(),
            )),
            Destination::Unreadable => Some(note(
                text("kusto_studio.ingest.tool.schema_unreadable"),
                Theme::error(),
            )),
            Destination::Failed(error) => Some(kit::error_block(error)),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(labeled_row(
                Name::Table.label(),
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(field(
                        Input::new(&self.table).small().disabled(self.is_sending()),
                    ))
                    .child(
                        Button::new((ID, 4usize))
                            .small()
                            .outline()
                            .disabled(self.is_sending() || self.table_name(cx).is_empty())
                            .label(text("kusto_studio.ingest.load.use_table_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.look_up(cx))),
                    ),
            ))
            .children(state)
            .into_any_element()
    }

    fn render_column(&self, at: usize, names: &[String], cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let column = &self.columns[at];
        let is_new = matches!(self.destination, Destination::New);
        let locked = self.is_sending();
        let this = cx.entity();
        let control = if is_new {
            let ty = column.target.ty;
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .child(
                    Checkbox::new(("kusto-load-include", at))
                        .checked(column.source.is_some())
                        .disabled(locked)
                        .label(text("kusto_studio.ingest.load.include_checkbox"))
                        .on_click(cx.listener(move |this, on: &bool, _, cx| {
                            this.columns[at].source = on.then_some(at);
                            this.unchecked(cx);
                        })),
                )
                .child(
                    Button::new(("kusto-load-type", at))
                        .small()
                        .outline()
                        .disabled(locked)
                        .label(ty.kql())
                        .dropdown_menu(move |mut menu, _, _| {
                            for ty in ScalarType::ALL {
                                let this = this.clone();
                                menu = menu.item(PopupMenuItem::new(ty.kql()).on_click(
                                    move |_, _, cx| {
                                        this.update(cx, |this, cx| {
                                            if let Some(column) = this.columns.get_mut(at) {
                                                column.target.ty = ty;
                                                this.unchecked(cx);
                                            }
                                        });
                                    },
                                ));
                            }
                            menu
                        }),
                )
        } else {
            let label = column
                .source
                .and_then(|source| names.get(source).cloned())
                .unwrap_or_else(|| text("kusto_studio.ingest.load.leave_empty_option"));
            let names = names.to_vec();
            div().child(
                Button::new(("kusto-load-source", at))
                    .small()
                    .outline()
                    .disabled(locked)
                    .label(label)
                    .dropdown_menu(move |mut menu, _, _| {
                        let options = std::iter::once((
                            None,
                            text("kusto_studio.ingest.load.leave_empty_option"),
                        ))
                        .chain(names.iter().cloned().enumerate().map(|(i, n)| (Some(i), n)));
                        for (source, name) in options {
                            let this = this.clone();
                            menu = menu.item(PopupMenuItem::new(name).on_click(move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    if let Some(column) = this.columns.get_mut(at) {
                                        column.source = source;
                                        this.unchecked(cx);
                                    }
                                });
                            }));
                        }
                        menu.scrollable(true)
                    }),
            )
        };
        let label = if is_new {
            column.target.name.clone()
        } else {
            std::format!("{} ({})", column.target.name, column.target.ty.kql())
        };
        labeled_row(label, control)
    }

    fn render_columns(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let names: Vec<String> = self
            .inspected
            .done()?
            .columns()
            .into_iter()
            .map(|column| column.name)
            .collect();
        if self.columns.is_empty() {
            return None;
        }
        let s = Theme::scaled;
        let rows: Vec<AnyElement> = (0..self.columns.len())
            .map(|at| self.render_column(at, &names, cx))
            .collect();
        let unused = names
            .iter()
            .enumerate()
            .filter(|(at, _)| !self.columns.iter().any(|c| c.source == Some(*at)))
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .child(heading(text("kusto_studio.ingest.load.columns_heading")))
                .child(
                    div()
                        .id("kusto-load-columns")
                        .max_h(px(s(320.0)))
                        .overflow_y_scroll()
                        .children(rows),
                )
                .when(!unused.is_empty(), |d| {
                    d.child(note(
                        format(
                            "kusto_studio.ingest.load.unused_columns",
                            &[("columns", unused.join(", "))],
                        ),
                        Theme::warning(),
                    ))
                })
                .children(self.preview.clone().map(|grid| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(s(4.0)))
                        .child(note(
                            text("kusto_studio.ingest.load.preview_note"),
                            Theme::text_dim(),
                        ))
                        .child(div().h(px(s(220.0))).child(grid))
                }))
                .child(checkbox_row(
                    Checkbox::new((ID, 5usize))
                        .checked(self.allow_rounding)
                        .disabled(self.is_sending())
                        .label(text("kusto_studio.ingest.load.rounding_checkbox"))
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            this.allow_rounding = *on;
                            this.unchecked(cx);
                        })),
                ))
                .child(
                    div().flex().child(
                        Button::new((ID, 6usize))
                            .small()
                            .outline()
                            .disabled(self.is_sending() || self.checked.is_busy())
                            .label(text("kusto_studio.ingest.load.check_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.check(cx))),
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_checked(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        let checked = match &self.checked {
            Step::Idle => return None,
            Step::Busy(records) => {
                return Some(note(
                    format(
                        "kusto_studio.ingest.load.checking",
                        &[("count", count(*records))],
                    ),
                    Theme::text_dim(),
                ));
            }
            Step::Failed(problem) => return Some(note(problem_text(problem), Theme::error())),
            Step::Done(checked) => checked,
        };
        if !checked.findings.is_empty() {
            let targets = self.targets();
            return Some(
                div()
                    .flex()
                    .flex_col()
                    .child(note(
                        text("kusto_studio.ingest.load.findings_heading"),
                        Theme::error(),
                    ))
                    .children(
                        checked
                            .findings
                            .iter()
                            .map(|finding| note(finding_text(finding, &targets), Theme::error())),
                    )
                    .into_any_element(),
            );
        }
        let input = self.route_input(cx)?;
        let notes = checked.notes;
        let told = [
            (
                notes.null_to_empty,
                "kusto_studio.ingest.load.null_to_empty_note",
            ),
            (
                notes.empty_to_null,
                "kusto_studio.ingest.load.empty_to_null_note",
            ),
            (
                notes.assumed_utc,
                "kusto_studio.ingest.load.assumed_utc_note",
            ),
            (notes.rounded, "kusto_studio.ingest.load.rounded_note"),
        ];
        let uneven = self.inspected.done().is_some_and(|inspected| {
            matches!(&inspected.content, Content::Text { survey, .. } if survey.uneven.is_some())
        });
        let result = match checked.records {
            Some(records) => note(
                format(passed_text(notes, uneven), &[("count", count(records))]),
                Theme::success(),
            ),
            None => note(
                text("kusto_studio.ingest.load.check_skipped"),
                Theme::warning(),
            ),
        };
        let routes = [Route::Inline, Route::Streaming, Route::Queued];
        let this = cx.entity();
        let chosen = self.route;
        let picker = chosen.map(|chosen| {
            labeled_row(
                text("kusto_studio.ingest.load.route_label"),
                segmented_control(
                    "kusto-load-route",
                    routes.map(|route| (route, route_name(route))),
                    chosen,
                    move |route, _, cx| {
                        this.update(cx, |this, cx| {
                            let open = this
                                .route_input(cx)
                                .is_some_and(|input| input.closed(route).is_none());
                            if open && !this.is_sending() {
                                this.route = Some(route);
                                this.confirming = false;
                                cx.notify();
                            }
                        });
                    },
                ),
            )
        });
        let is_new = matches!(self.destination, Destination::New);
        let bad_batching = self.batching_policy(cx) == Some(None);
        let blocked = !self.can_load(cx);
        // The result of a load that was stopped for it says so itself.
        let told_read_only = matches!(
            self.sending,
            Sending::NotStarted(NotStarted::ReadOnly { .. })
        );
        let read_only = !told_read_only && !may_write(&self.ctx.profile_for_change());
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .child(result)
                .children(
                    told.into_iter().filter(|(n, _)| *n > 0).map(|(n, key)| {
                        note(format(key, &[("count", count(n))]), Theme::warning())
                    }),
                )
                .children(picker)
                .children(chosen.map(|route| note(route_text(route), Theme::text_dim())))
                .when(chosen.is_none(), |d| {
                    d.child(note(
                        text("kusto_studio.ingest.load.no_route"),
                        Theme::error(),
                    ))
                })
                .children(routes.into_iter().filter_map(|route| {
                    let closed = input.closed(route)?;
                    Some(note(
                        std::format!("{}: {}", route_name(route), closed_text(closed)),
                        Theme::text_dim(),
                    ))
                }))
                .when(is_new, |d| {
                    d.child(labeled_row(
                        text("kusto_studio.ingest.load.batching_label"),
                        field(
                            Input::new(&self.batching)
                                .small()
                                .disabled(self.is_sending()),
                        ),
                    ))
                })
                .when(is_new && bad_batching, |d| {
                    d.child(note(
                        text("kusto_studio.ingest.load.bad_batching"),
                        Theme::error(),
                    ))
                })
                .when(is_new, |d| {
                    d.child(code_block(
                        "kusto-load-setup",
                        self.setup_commands(cx).join("\n\n"),
                    ))
                })
                .when(read_only, |d| {
                    d.child(note(
                        text("kusto_studio.ingest.load.read_only"),
                        Theme::error(),
                    ))
                })
                .child(
                    div().flex().child(
                        Button::new((ID, 7usize))
                            .small()
                            .primary()
                            .disabled(blocked)
                            .label(text("kusto_studio.ingest.load.load_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirming = true;
                                cx.notify();
                            })),
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_confirm(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.confirming || !self.can_load(cx) {
            return None;
        }
        let places = [
            ("table", self.table_name(cx)),
            ("database", self.ctx.database()),
            (
                "count",
                self.checked
                    .done()
                    .and_then(|checked| checked.records)
                    .map(count)
                    .unwrap_or_default(),
            ),
        ];
        let is_new = matches!(self.destination, Destination::New);
        let is_binary = self.checked.done()?.records.is_none();
        let question = match (is_new, is_binary) {
            (true, false) => format("kusto_studio.ingest.load.create_question", &places),
            (false, false) => format("kusto_studio.ingest.load.append_question", &places),
            (true, true) => format(
                "kusto_studio.ingest.load.create_file_question",
                &places[..2],
            ),
            (false, true) => format(
                "kusto_studio.ingest.load.append_file_question",
                &places[..2],
            ),
        };
        Some(confirm_box(
            ID,
            question,
            text("kusto_studio.ingest.load.confirm_button"),
            cx.listener(|this, _, _, cx| this.start(cx)),
            cx.listener(|this, _, _, cx| {
                this.confirming = false;
                cx.notify();
            }),
        ))
    }

    fn render_sending(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        let sent = match &self.sending {
            Sending::Idle => return None,
            Sending::Preparing => return Some(kit::loading()),
            Sending::Busy(records) => {
                return Some(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(8.0)))
                        .child(note(
                            format(
                                "kusto_studio.ingest.load.sending",
                                &[("count", count(*records))],
                            ),
                            Theme::text(),
                        ))
                        .child(
                            Button::new((ID, 8usize))
                                .small()
                                .outline()
                                .disabled(self.route == Some(Route::Inline))
                                .label(text("kusto_studio.ingest.load.stop_button"))
                                .on_click(cx.listener(|this, _, _, _| this.work.cancel())),
                        )
                        .into_any_element(),
                );
            }
            Sending::NotStarted(NotStarted::ColumnsDiffer) => {
                return Some(note(
                    text("kusto_studio.ingest.load.columns_differ"),
                    Theme::error(),
                ));
            }
            Sending::NotStarted(NotStarted::ReadOnly { made }) => {
                return Some(
                    div()
                        .flex()
                        .flex_col()
                        .child(note(
                            text(if *made {
                                "kusto_studio.ingest.load.table_made"
                            } else {
                                "kusto_studio.ingest.result.nothing"
                            }),
                            Theme::error(),
                        ))
                        .child(note(
                            text("kusto_studio.ingest.load.read_only"),
                            Theme::error(),
                        ))
                        .into_any_element(),
                );
            }
            Sending::NotStarted(NotStarted::Setup { error, made }) => {
                return Some(
                    div()
                        .flex()
                        .flex_col()
                        .child(note(
                            text(if *made {
                                "kusto_studio.ingest.load.table_made"
                            } else {
                                "kusto_studio.ingest.load.nothing_sent"
                            }),
                            Theme::error(),
                        ))
                        .child(kit::error_block(error))
                        .into_any_element(),
                );
            }
            Sending::Done(sent) => sent,
        };
        let tally = sent.report.tally();
        let verdict = sent.report.verdict();
        let (key, color) = match verdict {
            Verdict::Complete => ("kusto_studio.ingest.result.complete", Theme::success()),
            Verdict::Partial => ("kusto_studio.ingest.result.partial", Theme::error()),
            Verdict::Nothing => ("kusto_studio.ingest.result.nothing", Theme::error()),
            Verdict::Waiting => ("kusto_studio.ingest.result.waiting", Theme::warning()),
            Verdict::Unknown => ("kusto_studio.ingest.result.unknown", Theme::error()),
        };
        let counts = [
            (tally.landed, "kusto_studio.ingest.result.landed_count"),
            (tally.queued, "kusto_studio.ingest.result.queued_count"),
            (tally.refused, "kusto_studio.ingest.result.refused_count"),
            (tally.unknown, "kusto_studio.ingest.result.unknown_count"),
            (tally.unsent, "kusto_studio.ingest.result.unsent_count"),
        ];
        let trouble = sent.trouble.as_ref().map(|trouble| match trouble {
            Trouble::Source(problem) => problem_text(problem),
            Trouble::NothingLent => text("kusto_studio.ingest.result.nothing_lent"),
        });
        let tagged = sent.report.route != Route::Streaming && !sent.report.pieces.is_empty();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(s(4.0)))
                .child(note(text(key), color))
                .children(
                    counts
                        .into_iter()
                        .filter(|(n, _)| *n > 0)
                        .map(|(n, key)| note(format(key, &[("count", count(n))]), Theme::text())),
                )
                .children(trouble.map(|message| note(message, Theme::error())))
                .children(
                    sent.report
                        .first_reason()
                        .map(|reason| kit::error_block(&FetchError::Failed(reason.to_string()))),
                )
                .children(self.render_found())
                .children(self.render_failures())
                .when(tagged, |d| {
                    let query = std::format!(
                        "{}\n| where extent_tags() has {}",
                        entity(&self.table_name(cx)),
                        string_literal(&load_tag(&self.load_id))
                    );
                    d.child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(s(8.0)))
                            .child(
                                Button::new((ID, 9usize))
                                    .small()
                                    .outline()
                                    .disabled(matches!(self.found, Load::Loading))
                                    .label(text("kusto_studio.ingest.result.count_button"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.count_landed(cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new((ID, 10usize))
                                    .small()
                                    .outline()
                                    .label(text("kusto_studio.ingest.result.rows_button"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let title = text("kusto_studio.rail.ingest_item");
                                        this.ctx.open_kql(title, query.clone(), cx);
                                    })),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_found(&self) -> Option<AnyElement> {
        let found = match &self.found {
            Load::Idle => return None,
            Load::Loading => return Some(kit::loading()),
            Load::Error(error) => return Some(kit::error_block(error)),
            Load::Ready(found) => *found,
        };
        let pair =
            |found: u64, expected: u64| [("found", count(found)), ("expected", count(expected))];
        Some(match found {
            Found::All(rows) => note(
                format(
                    "kusto_studio.ingest.result.found_all",
                    &[("count", count(rows))],
                ),
                Theme::success(),
            ),
            Found::Some { found, expected } => note(
                format(
                    "kusto_studio.ingest.result.found_some",
                    &pair(found, expected),
                ),
                Theme::warning(),
            ),
            Found::Merged { found, expected } => note(
                format(
                    "kusto_studio.ingest.result.found_merged",
                    &pair(found, expected),
                ),
                Theme::warning(),
            ),
            Found::Counted(rows) => note(
                format(
                    "kusto_studio.ingest.result.found_count",
                    &[("count", count(rows))],
                ),
                Theme::text(),
            ),
            Found::None => note(
                text("kusto_studio.ingest.result.found_none"),
                Theme::warning(),
            ),
            Found::Unreadable => note(
                text("kusto_studio.ingest.result.found_unreadable"),
                Theme::warning(),
            ),
        })
    }

    fn render_failures(&self) -> Option<AnyElement> {
        Some(match self.failures.as_ref()? {
            Err(SendError::Refused(reason) | SendError::NoAnswer(reason)) => note(
                format(
                    "kusto_studio.ingest.result.failures_unread",
                    &[("reason", reason.clone())],
                ),
                Theme::warning(),
            ),
            Ok(failures) if failures.is_empty() => note(
                text("kusto_studio.ingest.result.no_failures"),
                Theme::text_dim(),
            ),
            Ok(failures) => div()
                .flex()
                .flex_col()
                .children(failures.iter().map(|failure| {
                    note(
                        format(
                            "kusto_studio.ingest.result.file_failed",
                            &[
                                ("code", failure.code.clone()),
                                ("reason", failure.details.clone()),
                            ],
                        ),
                        Theme::error(),
                    )
                }))
                .into_any_element(),
        })
    }
}

impl Render for LoadView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .max_w(px(Theme::scaled(900.0)))
            .child(self.render_source(cx))
            .child(self.render_table(cx))
            .children(self.render_columns(cx))
            .children(self.render_checked(cx))
            .children(self.render_confirm(cx))
            .children(self.render_sending(cx))
    }
}

fn inline_result(result: Result<(), FetchError>, records: u64) -> PieceResult {
    match result {
        Ok(()) => PieceResult::Landed { records },
        Err(FetchError::Denied(reason) | FetchError::Unsupported(reason)) => {
            PieceResult::Refused { records, reason }
        }
        Err(FetchError::Failed(reason)) if is_refusal(&reason) => {
            PieceResult::Refused { records, reason }
        }
        // Any other error may also be a lost connection after the command was
        // accepted; counting the rows tells.
        Err(FetchError::Failed(reason)) => PieceResult::NoAnswer { records, reason },
    }
}

/// The sentence for a check without findings. Only records that nothing is
/// left out of or changed in are stored as they are.
fn passed_text(notes: NoteCounts, uneven: bool) -> &'static str {
    if notes == NoteCounts::default() && !uneven {
        "kusto_studio.ingest.load.check_passed"
    } else {
        "kusto_studio.ingest.load.check_passed_with_changes"
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use sqlly_core::{DatabaseType, SecretRef, StudioResult};
    use sqlly_services::query::{QueryEvent, QueryExecutor, QueryHandle};

    use super::*;
    use crate::connection::{ConnectionStore, TestStoreGuard};

    #[test]
    fn a_file_that_loses_values_is_not_called_stored_as_it_is() {
        let exact = "kusto_studio.ingest.load.check_passed";
        assert_eq!(passed_text(NoteCounts::default(), false), exact);
        assert_ne!(passed_text(NoteCounts::default(), true), exact);
        let rounded = NoteCounts {
            rounded: 1,
            ..NoteCounts::default()
        };
        assert_ne!(passed_text(rounded, false), exact);
    }

    #[test]
    fn a_refused_command_is_not_reported_as_unanswered() {
        let failed = |reason: &str| inline_result(Err(FetchError::Failed(reason.into())), 3);
        assert!(matches!(
            failed("BadRequest_EntityNotFound: no such table"),
            PieceResult::Refused { records: 3, .. }
        ));
        assert!(matches!(
            failed("connection closed before the answer"),
            PieceResult::NoAnswer { records: 3, .. }
        ));
    }

    /// Answers every command with the schema of a table `T (a: long)`.
    struct Schema;

    #[async_trait::async_trait]
    impl QueryExecutor for Schema {
        async fn execute(
            &self,
            _: &ConnectionProfile,
            _: &str,
            _: usize,
        ) -> StudioResult<QueryHandle> {
            let (tx, events) = mpsc::channel(4);
            let columns = vec![ResultColumn {
                name: "Schema".into(),
                data_type: "string".into(),
                nullable: true,
            }];
            let schema = r#"{"Name":"T","OrderedColumns":[{"Name":"a","CslType":"long"}]}"#;
            let rows = vec![vec![CellValue::String(schema.into())]];
            let _ = tx.send(QueryEvent::ResultSet { index: 0, columns }).await;
            let _ = tx.send(QueryEvent::Rows { index: 0, rows }).await;
            let _ = tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await;
            Ok(QueryHandle {
                task_id: "fake".into(),
                events,
            })
        }

        async fn cancel(&self, _: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    /// Set up a load into `T`, change the connection with `change` while the
    /// columns are being read, and give how it ended. Nothing listens at the
    /// address, so data that is sent ends as [`Sending::Done`].
    fn load_while(
        route: Route,
        change: impl FnOnce(&mut ConnectionProfile),
        cx: &mut TestAppContext,
    ) -> Sending {
        crate::ensure_test_tokio_runtime();
        cx.executor().allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let _store = TestStoreGuard::with(ConnectionStore::from_path(
            dir.path().join("connections.json"),
        ));
        let mut profile = ConnectionProfile::sql_login(
            "c",
            "http://127.0.0.1:1",
            "u",
            SecretRef::empty_in_memory(),
        );
        profile.database_type = DatabaseType::Kusto;
        profile.database = Some("db".into());
        let store = ConnectionStore::global();
        store.change_in_memory(profile.id.0, Some(profile.clone()));
        let ctx = StudioContext {
            executor: Arc::new(Schema),
            profile: profile.clone(),
            emit: std::rc::Rc::new(|_, _| {}),
        };
        let (view, cx) = cx.add_window_view(|window, cx| LoadView::new(ctx, window, cx));
        let (progress, _steps) = mpsc::unbounded_channel();
        let source = Source::Pasted("a\n1\n".into());
        let Ok(inspected) = run::inspect(source, true, &progress, &CancellationToken::new()) else {
            panic!("the data does not read");
        };
        view.update(cx, |view, cx| {
            let plan = Plan {
                profile: view.ctx.profile_for_change(),
                database: "db".into(),
                table: "T".into(),
                load_id: "1".into(),
                route,
                inspected: Arc::new(inspected),
                targets: vec![Target {
                    name: "a".into(),
                    ty: ScalarType::Long,
                    source: Some(0),
                }],
                allow_rounding: false,
                records: Some(1),
            };
            view.sending = Sending::Preparing;
            view.verify_columns(false, plan, None, cx);
            change(&mut profile);
            store.change_in_memory(profile.id.0, Some(profile));
        });
        // An unchanged load really tries a closed port, six times. Windows needs
        // about two seconds to refuse each of them.
        let limit = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while std::time::Instant::now() < limit {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| !view.is_sending()) {
                return view.update(cx, |view, _| {
                    std::mem::replace(&mut view.sending, Sending::Idle)
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("the load never ended");
    }

    #[gpui::test]
    fn a_connection_that_became_read_only_during_the_setup_gets_no_data(cx: &mut TestAppContext) {
        for route in [Route::Streaming, Route::Queued] {
            let ended = load_while(route, |p| p.block_all_but_select = true, cx);
            assert!(matches!(
                ended,
                Sending::NotStarted(NotStarted::ReadOnly { made: false })
            ));
            let ended = load_while(route, |p| p.production_override = Some(true), cx);
            assert!(matches!(
                ended,
                Sending::NotStarted(NotStarted::ReadOnly { made: false })
            ));
            // The same load goes out when nothing changed.
            assert!(matches!(load_while(route, |_| {}, cx), Sending::Done(_)));
        }
    }
}

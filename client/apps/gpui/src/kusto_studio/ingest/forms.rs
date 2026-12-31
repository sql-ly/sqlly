//! A form that writes a script. Each tool is a list of fields and a function
//! from their values to a script, what is wrong with it, and test queries;
//! this view does the rest: the live preview, Copy, Open in a query tab, the
//! tests and, where a tool needs it, a run behind a confirmation.

use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, Entity, FontWeight, Hsla, SharedString, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::ConnectionProfile;
use sqlly_core::connection::{ConnectionProvenance, ConnectionRoute};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::ingest_plan::StorageSource;
use sqlly_kusto::ingest_plan::commands::{
    SchemaMismatch, compare_schemas, read_getschema, read_table_schema, table_schema,
};
use sqlly_kusto::ingest_plan::outcome::failed_items;

use super::super::StudioContext;
use super::super::kit::{self, AnswerMasks, CancelOnDrop, Load};
use crate::extent_xray::model::FetchError;
use crate::form_controls::{checkbox_row, field, labeled_row};
use crate::localization::{count, format, text};
use crate::segmented::segmented_control;
use crate::theme::Theme;

/// What a field is asked for. Tools share these, so a name reads the same
/// everywhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Name {
    Table,
    Source,
    Target,
    Renamed,
    Query,
    Address,
    SignIn,
    Secret,
    Identity,
    IdentityResource,
    Format,
    Header,
    Mapping,
    MappingKind,
    MappingJson,
    Columns,
    Mode,
    Async,
    Distributed,
    ExtendSchema,
    RecreateSchema,
    Folder,
    OnceKey,
    Prefix,
    Pattern,
    CreationTime,
    Tag,
    ListOnly,
    Shell,
    Kind,
    Output,
    Cluster,
    ResourceGroup,
    Location,
    EventHub,
    IotHub,
    AccessPolicy,
    StorageAccount,
    ConsumerGroup,
    Transactional,
    Propagate,
    Backfill,
    EffectiveFrom,
    Lookback,
    PartitionBy,
    Extension,
    Keys,
    NewestBy,
    Recipe,
    Interval,
    ExternalTable,
    StartDisabled,
    StartCursor,
}

impl Name {
    pub fn label(self) -> String {
        text(match self {
            Self::Table => "kusto_studio.ingest.field.table",
            Self::Source => "kusto_studio.ingest.field.source_table",
            Self::Target => "kusto_studio.ingest.field.target_table",
            Self::Renamed => "kusto_studio.ingest.field.new_name",
            Self::Query => "kusto_studio.ingest.field.query",
            Self::Address => "kusto_studio.ingest.field.address",
            Self::SignIn => "kusto_studio.ingest.field.sign_in",
            Self::Secret => "kusto_studio.ingest.field.secret",
            Self::Identity => "kusto_studio.ingest.field.identity",
            Self::IdentityResource => "kusto_studio.ingest.field.identity_resource",
            Self::Format => "kusto_studio.ingest.field.format",
            Self::Header => "kusto_studio.ingest.field.header",
            Self::Mapping => "kusto_studio.ingest.field.mapping",
            Self::MappingKind => "kusto_studio.ingest.field.mapping_kind",
            Self::MappingJson => "kusto_studio.ingest.field.mapping_json",
            Self::Columns => "kusto_studio.ingest.field.columns",
            Self::Mode => "kusto_studio.ingest.field.mode",
            Self::Async => "kusto_studio.ingest.field.run_async",
            Self::Distributed => "kusto_studio.ingest.field.distributed",
            Self::ExtendSchema => "kusto_studio.ingest.field.extend_schema",
            Self::RecreateSchema => "kusto_studio.ingest.field.recreate_schema",
            Self::Folder => "kusto_studio.ingest.field.folder",
            Self::OnceKey => "kusto_studio.ingest.field.once_key",
            Self::Prefix => "kusto_studio.ingest.field.prefix",
            Self::Pattern => "kusto_studio.ingest.field.pattern",
            Self::CreationTime => "kusto_studio.ingest.field.creation_time",
            Self::Tag => "kusto_studio.ingest.field.tag",
            Self::ListOnly => "kusto_studio.ingest.field.list_only",
            Self::Shell => "kusto_studio.ingest.field.shell",
            Self::Kind => "kusto_studio.ingest.field.kind",
            Self::Output => "kusto_studio.ingest.field.output",
            Self::Cluster => "kusto_studio.ingest.field.cluster",
            Self::ResourceGroup => "kusto_studio.ingest.field.resource_group",
            Self::Location => "kusto_studio.ingest.field.azure_region",
            Self::EventHub => "kusto_studio.ingest.field.event_hub",
            Self::IotHub => "kusto_studio.ingest.field.iot_hub",
            Self::AccessPolicy => "kusto_studio.ingest.field.access_policy",
            Self::StorageAccount => "kusto_studio.ingest.field.storage_account",
            Self::ConsumerGroup => "kusto_studio.ingest.field.consumer_group",
            Self::Transactional => "kusto_studio.transforms.field.transactional",
            Self::Propagate => "kusto_studio.transforms.field.propagate",
            Self::Backfill => "kusto_studio.transforms.field.backfill",
            Self::EffectiveFrom => "kusto_studio.transforms.field.effective_from",
            Self::Lookback => "kusto_studio.transforms.field.lookback",
            Self::PartitionBy => "kusto_studio.transforms.field.partition_by",
            Self::Extension => "kusto_studio.transforms.field.extension",
            Self::Keys => "kusto_studio.transforms.field.keys",
            Self::NewestBy => "kusto_studio.transforms.field.newest_by",
            Self::Recipe => "kusto_studio.transforms.field.recipe",
            Self::Interval => "kusto_studio.transforms.field.interval",
            Self::ExternalTable => "kusto_studio.transforms.field.external_table",
            Self::StartDisabled => "kusto_studio.transforms.field.start_disabled",
            Self::StartCursor => "kusto_studio.transforms.field.start_cursor",
        })
    }
}

pub enum Kind {
    Line(String),
    /// Several lines of KQL or JSON.
    Area(String),
    Secret,
    Flag(bool),
    Choice(Vec<String>),
}

enum Control {
    Line(Entity<InputState>),
    Area(Entity<TextareaState>),
    Flag(bool),
    Choice(Vec<String>, usize),
}

/// The form's current values. A secret is read here and nowhere else.
#[derive(Default)]
pub struct Values(Vec<(Name, Value)>);

enum Value {
    Text(String),
    Flag(bool),
    Choice(usize),
}

impl Values {
    #[cfg(test)]
    pub fn of(values: &[(Name, &str)]) -> Self {
        Self(
            values
                .iter()
                .map(|(name, text)| (*name, Value::Text(text.to_string())))
                .collect(),
        )
    }

    pub fn text(&self, name: Name) -> String {
        self.0
            .iter()
            .find_map(|(n, value)| match value {
                Value::Text(text) if *n == name => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }

    pub fn flag(&self, name: Name) -> bool {
        self.0
            .iter()
            .any(|(n, value)| *n == name && matches!(value, Value::Flag(true)))
    }

    /// The chosen one of `all`, which lists the options as the form does.
    pub fn choice<T: Copy>(&self, name: Name, all: &[T]) -> T {
        let at = self.0.iter().find_map(|(n, value)| match value {
            Value::Choice(at) if *n == name => Some(*at),
            _ => None,
        });
        all[at.unwrap_or(0).min(all.len() - 1)]
    }
}

pub struct Issue {
    pub fatal: bool,
    pub text: String,
}

impl Issue {
    pub fn fatal(text: String) -> Self {
        Self { fatal: true, text }
    }

    pub fn note(text: String) -> Self {
        Self { fatal: false, text }
    }

    pub fn missing(name: Name) -> Self {
        Self::fatal(format(
            "kusto_studio.ingest.issue.missing_field",
            &[("field", name.label())],
        ))
    }
}

/// A read the form offers beside its script.
pub struct Test {
    pub label: String,
    pub query: String,
    /// The storage the query reads, when it holds a credential.
    pub source: Option<StorageSource>,
}

/// Submission the command from here instead of from a query tab, because it holds
/// a credential that must not be in one.
pub struct Submission {
    /// The real command.
    pub command: String,
    pub table: String,
    pub source: StorageSource,
    /// The answer lists files with `HasErrors`.
    pub counts_files: bool,
}

/// Compare a query's columns with a table's, position by position.
pub struct Compare {
    pub query: String,
    pub table: String,
}

#[derive(Default)]
pub struct Output {
    pub issues: Vec<Issue>,
    /// Safe to show, copy and keep.
    pub script: String,
    /// Not KQL: a shell command or a template, which no query tab can run.
    pub foreign: bool,
    pub tests: Vec<Test>,
    pub compare: Option<Compare>,
    pub send: Option<Submission>,
}

pub struct Spec {
    pub id: &'static str,
    pub title: String,
    pub about: String,
    pub docs: &'static str,
    pub fields: Vec<(Name, Kind)>,
    pub build: Rc<dyn Fn(&Values) -> Output>,
}

enum Report {
    None,
    Mismatches(Vec<SchemaMismatch>),
    Unreadable,
    Files {
        failed: usize,
        all: usize,
    },
    /// The command was accepted and said nothing about files.
    Accepted,
}

pub struct ScriptTool {
    ctx: StudioContext,
    id: &'static str,
    title: String,
    about: String,
    docs: &'static str,
    fields: Vec<(Name, Control)>,
    build: Rc<dyn Fn(&Values) -> Output>,
    confirming: bool,
    result: Load<RawTable>,
    /// Those of a test's rows; other results show no values of a table.
    masks: Option<AnswerMasks>,
    result_title: String,
    grid: Option<Entity<SqllyDataTable>>,
    report: Report,
    running: Option<CancelOnDrop>,
    _subscriptions: Vec<gpui::Subscription>,
}

/// Whether commands run in this process. Through a relay the text of a
/// command passes another machine, and its log, first.
pub fn is_direct(profile: &ConnectionProfile) -> bool {
    matches!(profile.route, ConnectionRoute::Direct)
        && !matches!(profile.provenance, ConnectionProvenance::Proxied)
}

/// Whether the rules on `profile` allow loading data. Pass it
/// [`StudioContext::profile_for_change`], which has the inherited ones too.
pub fn may_write(profile: &ConnectionProfile) -> bool {
    sqlly_intel::query::safety::apply_connection_policy_for(
        profile,
        ".ingest inline into table ['T'] <| 1",
    )
    .is_ok()
}

pub fn scrub_error(error: FetchError, source: &StorageSource) -> FetchError {
    match error {
        FetchError::Denied(m) => FetchError::Denied(source.scrub(&m)),
        FetchError::Unsupported(m) => FetchError::Unsupported(source.scrub(&m)),
        FetchError::Failed(m) => FetchError::Failed(source.scrub(&m)),
    }
}

impl ScriptTool {
    pub fn new(
        ctx: StudioContext,
        spec: Spec,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let fields = spec
            .fields
            .into_iter()
            .map(|(name, kind)| {
                let control = match kind {
                    Kind::Line(initial) => {
                        let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
                        subscriptions.push(cx.subscribe(&input, Self::on_input));
                        Control::Line(input)
                    }
                    Kind::Secret => {
                        let input = cx.new(|cx| InputState::new(window, cx).masked(true));
                        subscriptions.push(cx.subscribe(&input, Self::on_input));
                        Control::Line(input)
                    }
                    Kind::Area(initial) => {
                        let input = cx.new(|cx| {
                            TextareaState::new(window, cx)
                                .auto_grow(3, 12)
                                .default_value(initial)
                        });
                        subscriptions.push(cx.subscribe(&input, Self::on_area));
                        Control::Area(input)
                    }
                    Kind::Flag(on) => Control::Flag(on),
                    Kind::Choice(options) => Control::Choice(options, 0),
                };
                (name, control)
            })
            .collect();
        Self {
            ctx,
            id: spec.id,
            title: spec.title,
            about: spec.about,
            docs: spec.docs,
            fields,
            build: spec.build,
            confirming: false,
            result: Load::Idle,
            masks: None,
            result_title: String::new(),
            grid: None,
            report: Report::None,
            running: None,
            _subscriptions: subscriptions,
        }
    }

    fn on_input(&mut self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>) {
        self.changed(event, cx);
    }

    fn on_area(&mut self, _: Entity<TextareaState>, event: &InputEvent, cx: &mut Context<Self>) {
        self.changed(event, cx);
    }

    /// A confirmation is for the script as it was read.
    fn changed(&mut self, event: &InputEvent, cx: &mut Context<Self>) {
        if let InputEvent::Change = event {
            self.confirming = false;
            cx.notify();
        }
    }

    fn values(&self, cx: &gpui::App) -> Values {
        Values(
            self.fields
                .iter()
                .map(|(name, control)| {
                    let value = match control {
                        Control::Line(input) => Value::Text(input.read(cx).value().to_string()),
                        Control::Area(input) => Value::Text(input.read(cx).value().to_string()),
                        Control::Flag(on) => Value::Flag(*on),
                        Control::Choice(_, at) => Value::Choice(*at),
                    };
                    (*name, value)
                })
                .collect(),
        )
    }

    fn output(&self, cx: &gpui::App) -> Output {
        (self.build)(&self.values(cx))
    }

    fn start(&mut self, title: String) {
        self.confirming = false;
        self.result = Load::Loading;
        self.masks = None;
        self.result_title = title;
        self.grid = None;
        self.report = Report::None;
    }

    fn finish(&mut self, result: Result<RawTable, FetchError>, cx: &mut Context<Self>) {
        self.running = None;
        self.result = match result {
            Ok(table) => {
                self.grid = kit::grid(&table, cx);
                Load::Ready(table)
            }
            Err(error) => Load::Error(error),
        };
    }

    /// Hide what was masked since the test ran.
    fn sync_masks(&mut self, cx: &mut Context<Self>) {
        let profile = &self.ctx.profile;
        let masks = self.masks.as_mut().filter(|masks| masks.stale(profile));
        if let (Some(masks), Load::Ready(table)) = (masks, &mut self.result) {
            masks.refresh(table, profile);
            self.grid = kit::grid(table, cx);
        }
    }

    fn run_test(&mut self, at: usize, cx: &mut Context<Self>) {
        let mut output = self.output(cx);
        if at >= output.tests.len() {
            return;
        }
        let test = output.tests.swap_remove(at);
        let source = test.source;
        // The same rule as for a load: a relay would see the credential.
        if source.as_ref().is_some_and(StorageSource::has_secret) && !is_direct(&self.ctx.profile) {
            self.start(test.label);
            self.result = Load::Error(FetchError::Failed(text(
                "kusto_studio.ingest.tool.secret_needs_direct",
            )));
            cx.notify();
            return;
        }
        self.start(test.label);
        let ctx = self.ctx.clone();
        let sql = test.query.clone();
        self.running = Some(kit::run_read(
            &ctx,
            test.query,
            cx,
            move |this, result, cx| {
                let mut result = result.map_err(|error| match &source {
                    Some(source) => scrub_error(error, source),
                    None => error,
                });
                if let Ok(table) = &mut result {
                    this.masks = Some(AnswerMasks::hide(table, sql, &this.ctx.profile));
                }
                this.finish(result, cx);
            },
        ));
        cx.notify();
    }

    fn run_compare(&mut self, cx: &mut Context<Self>) {
        let Some(compare) = self.output(cx).compare else {
            return;
        };
        self.start(text("kusto_studio.ingest.tool.compare_button"));
        let ctx = self.ctx.clone();
        let table = compare.table;
        self.running = Some(kit::run_read(
            &ctx,
            compare.query,
            cx,
            move |this, result, cx| {
                let query = match result {
                    Ok(answer) => read_getschema(&answer),
                    Err(error) => return this.finish(Err(error), cx),
                };
                let ctx = this.ctx.clone();
                this.running = Some(kit::run_read(
                    &ctx,
                    table_schema(&table),
                    cx,
                    move |this, result, cx| {
                        let answer = match result {
                            Ok(answer) => answer,
                            Err(error) => return this.finish(Err(error), cx),
                        };
                        this.running = None;
                        this.result = Load::Idle;
                        this.report = match (query, read_table_schema(&answer)) {
                            (Some(query), Some(table)) => {
                                Report::Mismatches(compare_schemas(&query, &table))
                            }
                            _ => Report::Unreadable,
                        };
                    },
                ));
            },
        ));
        cx.notify();
    }

    fn run_send(&mut self, cx: &mut Context<Self>) {
        let output = self.output(cx);
        let blocked = output.issues.iter().any(|issue| issue.fatal);
        let Some(send) = output.send.filter(|_| !blocked) else {
            return;
        };
        if !may_write(&self.ctx.profile_for_change())
            || (send.source.has_secret() && !is_direct(&self.ctx.profile))
        {
            return;
        }
        self.start(text("kusto_studio.ingest.tool.run_button"));
        let ctx = self.ctx.clone();
        let Submission {
            command,
            source,
            counts_files,
            ..
        } = send;
        self.running = Some(kit::run_change(
            &ctx,
            command,
            cx,
            move |this, result, cx| {
                if let Ok(answer) = &result {
                    this.report = match failed_items(answer) {
                        Some((failed, all)) if counts_files => Report::Files { failed, all },
                        _ => Report::Accepted,
                    };
                }
                this.finish(result.map_err(|error| scrub_error(error, &source)), cx);
            },
        ));
        cx.notify();
    }

    fn render_field(&self, at: usize, cx: &mut Context<Self>) -> AnyElement {
        let (name, control) = &self.fields[at];
        match control {
            Control::Line(input) => labeled_row(name.label(), field(Input::new(input).small())),
            Control::Area(input) => div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(4.0)))
                .child(name.label())
                .child(Textarea::new(input).font_family(Theme::editor_font_family()))
                .into_any_element(),
            Control::Flag(on) => checkbox_row(
                Checkbox::new((self.id, at))
                    .checked(*on)
                    .label(name.label())
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        this.fields[at].1 = Control::Flag(*on);
                        this.confirming = false;
                        cx.notify();
                    })),
            )
            .into_any_element(),
            Control::Choice(options, chosen) => {
                let this = cx.entity();
                labeled_row(
                    name.label(),
                    segmented_control(
                        choice_id(*name),
                        options.iter().cloned().enumerate(),
                        *chosen,
                        move |chosen, _, cx| {
                            this.update(cx, |this, cx| {
                                if let Control::Choice(_, at) = &mut this.fields[at].1 {
                                    *at = chosen;
                                }
                                this.confirming = false;
                                cx.notify();
                            });
                        },
                    ),
                )
            }
        }
    }

    fn render_actions(&self, output: &Output, cx: &mut Context<Self>) -> AnyElement {
        let blocked = output.issues.iter().any(|issue| issue.fatal);
        let busy = self.running.is_some();
        let s = Theme::scaled;
        let script = output.script.clone();
        let title = self.title.clone();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(s(8.0)))
            .child(
                Button::new((self.id, 1000usize))
                    .small()
                    .outline()
                    .disabled(blocked)
                    .label(text("kusto_studio.ingest.tool.copy_button"))
                    .on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(script.clone()));
                    }),
            )
            .when(!output.foreign, |row| {
                let script = output.script.clone();
                row.child(
                    Button::new((self.id, 1001usize))
                        .small()
                        .outline()
                        .disabled(blocked)
                        .label(text("kusto_studio.shared.open_command_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.ctx.open_kql(title.clone(), script.clone(), cx);
                        })),
                )
            })
            .children(output.tests.iter().enumerate().map(|(at, test)| {
                Button::new((self.id, 1100 + at))
                    .small()
                    .outline()
                    .disabled(blocked || busy)
                    .label(test.label.clone())
                    .on_click(cx.listener(move |this, _, _, cx| this.run_test(at, cx)))
            }))
            .when(output.compare.is_some(), |row| {
                row.child(
                    Button::new((self.id, 1002usize))
                        .small()
                        .outline()
                        .disabled(blocked || busy)
                        .label(text("kusto_studio.ingest.tool.compare_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.run_compare(cx))),
                )
            })
            .when(output.send.is_some(), |row| {
                row.child(
                    Button::new((self.id, 1003usize))
                        .small()
                        .primary()
                        .disabled(blocked || busy || !may_write(&self.ctx.profile_for_change()))
                        .label(text("kusto_studio.ingest.tool.run_button"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.confirming = true;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new((self.id, 1004usize))
                    .small()
                    .ghost()
                    .label(text("kusto_studio.ingest.tool.docs_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.ctx.open_url(this.docs, cx))),
            )
            .into_any_element()
    }

    fn render_confirm(&self, send: &Submission, cx: &mut Context<Self>) -> AnyElement {
        let relayed = send.source.has_secret() && !is_direct(&self.ctx.profile);
        if relayed {
            return note(
                text("kusto_studio.ingest.tool.secret_needs_direct"),
                Theme::error(),
            );
        }
        confirm_box(
            self.id,
            format(
                "kusto_studio.ingest.tool.run_question",
                &[
                    ("table", send.table.trim().to_string()),
                    ("database", self.ctx.database()),
                ],
            ),
            text("kusto_studio.ingest.tool.run_confirm_button"),
            cx.listener(|this, _, _, cx| this.run_send(cx)),
            cx.listener(|this, _, _, cx| {
                this.confirming = false;
                cx.notify();
            }),
        )
    }

    fn render_result(&self) -> Option<AnyElement> {
        let report = match &self.report {
            Report::None => None,
            Report::Unreadable => Some(note(
                text("kusto_studio.ingest.tool.schema_unreadable"),
                Theme::warning(),
            )),
            Report::Mismatches(found) if found.is_empty() => Some(note(
                text("kusto_studio.ingest.tool.schema_matches"),
                Theme::success(),
            )),
            Report::Mismatches(found) => Some(
                div()
                    .flex()
                    .flex_col()
                    .children(found.iter().map(|m| {
                        let color = if m.is_fatal() {
                            Theme::error()
                        } else {
                            Theme::warning()
                        };
                        note(mismatch_text(m), color)
                    }))
                    .into_any_element(),
            ),
            Report::Files { failed: 0, all } => Some(note(
                format(
                    "kusto_studio.ingest.tool.files_loaded",
                    &[("count", count(*all))],
                ),
                Theme::success(),
            )),
            Report::Files { failed, all } => Some(note(
                format(
                    "kusto_studio.ingest.tool.files_failed",
                    &[("failed", count(*failed)), ("count", count(*all))],
                ),
                Theme::error(),
            )),
            Report::Accepted => Some(note(
                text("kusto_studio.ingest.tool.command_accepted"),
                Theme::text(),
            )),
        };
        let body = match (&self.result, &self.grid) {
            (Load::Idle, _) => None,
            (Load::Loading, _) => Some(kit::loading()),
            (Load::Error(error), _) => Some(kit::error_block(error)),
            (Load::Ready(table), _) if table.rows.is_empty() => {
                Some(note(text("kusto_studio.shared.no_rows"), Theme::text_dim()))
            }
            (Load::Ready(_), Some(grid)) => Some(
                div()
                    .h(px(Theme::scaled(260.0)))
                    .child(grid.clone())
                    .into_any_element(),
            ),
            (Load::Ready(_), None) => None,
        };
        (report.is_some() || body.is_some()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(6.0)))
                .child(heading(self.result_title.clone()))
                .children(report)
                .children(body)
                .into_any_element()
        })
    }
}

/// `segmented_control` wants a static id; the field's name is one.
fn choice_id(name: Name) -> &'static str {
    match name {
        Name::SignIn => "kusto-tool-sign-in",
        Name::Mode => "kusto-tool-mode",
        Name::MappingKind => "kusto-tool-mapping-kind",
        Name::Shell => "kusto-tool-shell",
        Name::Output => "kusto-tool-output",
        Name::Recipe => "kusto-tool-recipe",
        _ => "kusto-tool-kind",
    }
}

pub fn mismatch_text(mismatch: &SchemaMismatch) -> String {
    match mismatch {
        SchemaMismatch::Type { position, from, to } => format(
            "kusto_studio.ingest.mismatch.type",
            &[
                ("position", count(*position)),
                ("column", from.name.clone()),
                ("from", from.ty.kql().to_string()),
                ("target", to.name.clone()),
                ("to", to.ty.kql().to_string()),
            ],
        ),
        SchemaMismatch::Name { position, from, to } => format(
            "kusto_studio.ingest.mismatch.name",
            &[
                ("position", count(*position)),
                ("column", from.name.clone()),
                ("target", to.name.clone()),
            ],
        ),
        SchemaMismatch::Count { from, to } => format(
            "kusto_studio.ingest.mismatch.count",
            &[("from", count(*from)), ("to", count(*to))],
        ),
    }
}

pub fn heading(title: String) -> AnyElement {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .child(title)
        .into_any_element()
}

pub fn note(message: String, color: Hsla) -> AnyElement {
    div().text_color(color).child(message).into_any_element()
}

/// Text a person may want to read closely, in the editor's font.
pub fn code_block(id: impl Into<gpui::ElementId>, code: String) -> AnyElement {
    let s = Theme::scaled;
    div()
        .id(id)
        .max_h(px(s(280.0)))
        .overflow_y_scroll()
        .p(px(s(8.0)))
        .rounded(px(s(6.0)))
        .border_1()
        .border_color(Theme::border())
        .bg(Theme::input_bg())
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size_ratio(0.9)))
        .children(
            code.lines()
                .map(|line| div().child(SharedString::from(shown_line(line))))
                .collect::<Vec<_>>(),
        )
        .into_any_element()
}

/// A blank line keeps its height, and a tab a width.
fn shown_line(line: &str) -> String {
    if line.is_empty() {
        " ".to_string()
    } else {
        line.replace('\t', "    ")
    }
}

/// The question a change asks before it is sent.
pub fn confirm_box(
    id: &'static str,
    question: String,
    confirm: String,
    on_confirm: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    on_cancel: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_col()
        .gap(px(s(8.0)))
        .p(px(s(10.0)))
        .rounded(px(s(6.0)))
        .border_1()
        .border_color(Theme::warning())
        .child(question)
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .child(
                    Button::new((id, 2000usize))
                        .small()
                        .primary()
                        .label(confirm)
                        .on_click(on_confirm),
                )
                .child(
                    Button::new((id, 2001usize))
                        .small()
                        .outline()
                        .label(text("kusto_studio.ingest.tool.cancel_button"))
                        .on_click(on_cancel),
                ),
        )
        .into_any_element()
}

impl Render for ScriptTool {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_masks(cx);
        let s = Theme::scaled;
        let output = self.output(cx);
        let fields: Vec<AnyElement> = (0..self.fields.len())
            .map(|at| self.render_field(at, cx))
            .collect();
        let actions = self.render_actions(&output, cx);
        let confirm = output
            .send
            .as_ref()
            .filter(|_| self.confirming)
            .map(|send| self.render_confirm(send, cx));
        let blocked = output.issues.iter().any(|issue| issue.fatal);
        // Nothing typed yet: what is still needed is a hint, not a mistake.
        let untouched = self.fields.iter().all(|(_, control)| match control {
            Control::Line(input) => input.read(cx).value().trim().is_empty(),
            Control::Area(input) => input.read(cx).value().trim().is_empty(),
            Control::Flag(_) | Control::Choice(..) => true,
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .max_w(px(s(900.0)))
            .child(heading(self.title.clone()))
            .child(note(self.about.clone(), Theme::text_dim()))
            .children(fields)
            .children(output.issues.iter().map(|issue| {
                let color = if untouched {
                    Theme::text_dim()
                } else if issue.fatal {
                    Theme::error()
                } else {
                    Theme::warning()
                };
                note(issue.text.clone(), color)
            }))
            .when(!blocked, |d| {
                d.child(code_block((self.id, 3000usize), output.script.clone()))
            })
            .child(actions)
            .children(confirm)
            .children(self.render_result())
    }
}

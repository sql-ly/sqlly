//! Masked Copy: make a smaller development copy of a database with the
//! personal data masked. The work is in `sqlly_services::masked_copy`; this
//! pane edits the plan and shows what a run does. Native only.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, Context, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::IndexPath;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::tab::{Tab, TabBar};
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::masked_copy::mask::{MIN_SECRET_CHARS, Masker};
use sqlly_services::masked_copy::plan::{DEFAULT_MAX_ROWS, DeclaredRelationship, Groups};
use sqlly_services::masked_copy::{
    self, ColumnRule, CopyCancel, CopyEngine, CopyEvent, CopyOutcome, CopyPlan, CopyRequest,
    CopyTarget, CountReport, DatabaseSchema, MaskKey, MaskKind, Problem, RowMode, Severity,
    Suggestion, TableId, TablePreview,
};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::app::StatusLevel;
use crate::app::production_rules::{
    admit_change, change_cancelled, change_failed, change_undone, change_unseen,
};
use crate::connection::ConnectionStore;
use crate::dialog::{Dialog, DialogFrame};
use crate::localization::{format as tr_with, text as tr};
use crate::mutation_review::SafetyFeatures;
use crate::service_router::ServiceRouter;
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

const KEYCHAIN_SERVICE: &str = "SQLly masked copy secret";
const PREVIEW_ROWS: usize = 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Databases,
    Rows,
    Masks,
    Preview,
    Copy,
}

impl Step {
    const ALL: [Self; 5] = [
        Self::Databases,
        Self::Rows,
        Self::Masks,
        Self::Preview,
        Self::Copy,
    ];

    fn label(self) -> String {
        tr(match self {
            Self::Databases => "masked_copy.steps.databases",
            Self::Rows => "masked_copy.steps.rows",
            Self::Masks => "masked_copy.steps.masks",
            Self::Preview => "masked_copy.steps.preview",
            Self::Copy => "masked_copy.steps.copy",
        })
    }
}

fn mask_label(kind: MaskKind) -> String {
    tr(match kind {
        MaskKind::Undecided => "masked_copy.masks.undecided",
        MaskKind::Keep => "masked_copy.masks.keep",
        MaskKind::Follow => "masked_copy.masks.follow",
        MaskKind::Null => "masked_copy.masks.null",
        MaskKind::Constant => "masked_copy.masks.constant",
        MaskKind::Pick => "masked_copy.masks.pick",
        MaskKind::FullName => "masked_copy.masks.full_name",
        MaskKind::FirstName => "masked_copy.masks.first_name",
        MaskKind::LastName => "masked_copy.masks.last_name",
        MaskKind::Email => "masked_copy.masks.email",
        MaskKind::Phone => "masked_copy.masks.phone",
        MaskKind::Address => "masked_copy.masks.address",
        MaskKind::City => "masked_copy.masks.city",
        MaskKind::Company => "masked_copy.masks.company",
        MaskKind::Format => "masked_copy.masks.format",
        MaskKind::Hash => "masked_copy.masks.hash",
        MaskKind::DateShift => "masked_copy.masks.date_shift",
        MaskKind::Filler => "masked_copy.masks.filler",
        MaskKind::Redact => "masked_copy.masks.redact",
        MaskKind::Json => "masked_copy.masks.json",
    })
}

fn rows_label(mode: RowMode) -> String {
    tr(match mode {
        RowMode::Start => "masked_copy.rows.mode_start",
        RowMode::Related => "masked_copy.rows.mode_related",
        RowMode::All => "masked_copy.rows.mode_all",
        RowMode::None => "masked_copy.rows.mode_none",
    })
}

/// The masks that can work on a column. One that refers to another column
/// follows it, or is NULL.
fn offered_masks(
    plan: &CopyPlan,
    schema: &DatabaseSchema,
    table: &TableId,
    column: &str,
) -> Vec<MaskKind> {
    let Some(found) = schema
        .tables
        .get(table)
        .and_then(|table| table.column(column))
    else {
        return Vec::new();
    };
    let groups = Groups::new(plan, schema);
    let place = (table.clone(), column.to_string());
    if groups.leader(&place) != &place {
        let mut kinds = vec![MaskKind::Follow];
        kinds.extend(found.nullable.then_some(MaskKind::Null));
        return kinds;
    }
    let shape = groups.shape(schema, &place);
    MaskKind::ALL
        .into_iter()
        .filter(|kind| match kind {
            MaskKind::Undecided | MaskKind::Follow => false,
            MaskKind::Null => found.nullable,
            // These need a setting first; it is typed after choosing them.
            MaskKind::Constant | MaskKind::Pick => !shape.unique,
            kind => Masker::new(&ColumnRule::new(*kind), shape.clone()).is_ok(),
        })
        .collect()
}

fn split_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn filled(text: &str) -> Option<String> {
    Some(text.trim())
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

/// A box that holds a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NumberBox {
    Limit,
    Percent,
    Days,
    MaxRows,
}

impl NumberBox {
    fn label(self) -> String {
        tr(match self {
            Self::Limit => "masked_copy.rows.limit_label",
            Self::Percent => "masked_copy.rows.percent_label",
            Self::Days => "masked_copy.masks.days_label",
            Self::MaxRows => "masked_copy.rows.max_rows_label",
        })
    }

    /// `1,000`, `5 %` and `2,5` are numbers; `180 days` is not. `None` for
    /// anything that cannot be read, `Some(None)` for an empty box.
    fn read(self, text: &str) -> Option<Option<f64>> {
        let text = text.trim();
        if text.is_empty() {
            return Some(None);
        }
        let number = match self {
            Self::Percent => {
                let text = text.strip_suffix('%').unwrap_or(text).trim_end();
                crate::localization::parse_decimal(text)
            }
            _ => crate::localization::parse_count(text).map(|number| number as f64),
        };
        number.filter(|number| *number > 0.0).map(Some)
    }
}

/// The table, the column and the box a number belongs to.
type NumberPlace = (Option<String>, Option<String>, NumberBox);

struct Side {
    profile: Option<ConnectionProfile>,
    databases: Vec<String>,
    database: Option<String>,
    /// Counts the times the server was asked for its databases.
    generation: u64,
    profile_select: Entity<SelectState<Vec<String>>>,
    database_select: Entity<SelectState<Vec<String>>>,
}

impl Side {
    /// The profile pointed at the chosen database, with the safety settings its
    /// connection has at this moment: they may have changed since the pane
    /// opened.
    fn chosen(&self) -> Option<ConnectionProfile> {
        let mut profile = ConnectionStore::global().current(self.profile.as_ref()?)?;
        if profile.database_type != DatabaseType::Sqlite {
            profile.database = Some(self.database.clone()?);
        }
        Some(profile)
    }
}

impl Side {
    /// Whether the chosen connection was deleted or leads elsewhere by now.
    fn gone(&self) -> bool {
        self.profile
            .as_ref()
            .is_some_and(|held| ConnectionStore::global().current(held).is_none())
    }
}

type TargetWay = (String, Option<String>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Source,
    Target,
}

struct Inputs {
    condition: Entity<InputState>,
    order: Entity<InputState>,
    limit: Entity<InputState>,
    percent: Entity<InputState>,
    value: Entity<InputState>,
    by: Entity<InputState>,
    days: Entity<InputState>,
    keep: Entity<InputState>,
    max_rows: Entity<InputState>,
    secret: Entity<InputState>,
    link_columns: Entity<InputState>,
    link_parent: Entity<InputState>,
    link_parent_columns: Entity<InputState>,
    link_condition: Entity<InputState>,
}

struct Busy {
    cancel: CopyCancel,
    line: String,
    copying: bool,
}

pub struct MaskedCopyPane {
    router: ServiceRouter,
    profiles: Vec<ConnectionProfile>,
    source: Side,
    target: Side,
    selects_dirty: bool,
    step: Step,
    to_script: bool,
    script: Option<PathBuf>,
    create_structure: bool,
    replace_rows: bool,
    undo_on_leak: bool,
    remember_secret: bool,
    plan: Option<CopyPlan>,
    plan_path: Option<PathBuf>,
    /// The source as last read, with its suggestions.
    inspection: Option<Arc<masked_copy::Inspection>>,
    reasons: BTreeMap<(String, String), Suggestion>,
    problems: Vec<Problem>,
    table: Option<String>,
    column: Option<String>,
    inputs: Inputs,
    /// Number boxes nobody could read, with what was typed. The plan keeps its
    /// old value, and nothing runs until they are put right.
    unread: BTreeMap<NumberPlace, String>,
    /// JSON field names by table and column: from the sample, then from the
    /// last run, which has read every row.
    fields: BTreeMap<(String, String), masked_copy::FieldNames>,
    /// The table and column inputs show other values than the plan holds.
    inputs_dirty: bool,
    busy: Option<Busy>,
    count: Option<CountReport>,
    preview: Option<(String, Option<Entity<SqllyDataTable>>)>,
    outcome: Option<CopyOutcome>,
    confirming: bool,
    /// How the target was reached when the first press asked.
    confirming_way: Option<TargetWay>,
    error: Option<String>,
    frame: DialogFrame,
    windowed: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolDialogEvent> for MaskedCopyPane {}

impl gpui::Focusable for MaskedCopyPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn profile_label(profile: &ConnectionProfile) -> String {
    let id = profile.id.0.to_string();
    format!(
        "{} · {} · {}",
        profile.name,
        profile.database_type.display_name(),
        &id[..8]
    )
}

/// The target with what its client, project and environment hand down, and
/// whether it counts as production.
fn guarded(mut profile: ConnectionProfile, store: &ConnectionStore) -> (ConnectionProfile, bool) {
    let safety = SafetyFeatures::effective_for_profile(&profile, store);
    profile.block_all_but_select |= safety.only_allow_select;
    profile.require_approved_changes |= safety.require_approved_changes;
    profile.auto_wrap_rollback |= safety.use_outer_transaction_rollback_scope;
    (profile, safety.is_production)
}

fn target_refusal(profile: ConnectionProfile, store: &ConnectionStore) -> Option<String> {
    let (profile, production) = guarded(profile, store);
    masked_copy::check_target(&profile, production)
        .err()
        .map(error_text)
}

fn error_text(error: sqlly_core::StudioError) -> String {
    match error {
        sqlly_core::StudioError::QueryExecutionMessage(message) => {
            crate::localization::message(message)
        }
        sqlly_core::StudioError::QueryCancelled => tr("masked_copy.status.stopped"),
        other => other.to_string(),
    }
}

impl MaskedCopyPane {
    pub fn is_running(&self) -> bool {
        self.busy.as_ref().is_some_and(|busy| busy.copying)
    }

    pub fn new(
        context: ToolDialogContext,
        router: ServiceRouter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut profiles: Vec<ConnectionProfile> = ConnectionStore::global()
            .list()
            .into_iter()
            .filter(|profile| CopyEngine::for_database(profile.database_type).is_some())
            .collect();
        if !profiles.iter().any(|p| p.id == context.profile.id) {
            profiles.push(context.profile.clone());
        }
        profiles.sort_by_key(profile_label);
        let mut side = |profile: Option<ConnectionProfile>, database: Option<String>| Side {
            profile,
            databases: Vec::new(),
            database,
            generation: 0,
            profile_select: cx.new(|cx| SelectState::new(Vec::new(), None, window, cx)),
            database_select: cx.new(|cx| SelectState::new(Vec::new(), None, window, cx)),
        };
        let source = side(
            Some(ConnectionStore::global().with_its_tunnel(context.profile.clone())),
            context.profile.database.clone(),
        );
        // The target stays empty: where to write is a decision, not a default.
        let target = side(None, None);
        let mut input = |placeholder: Option<&str>, masked: bool| {
            let placeholder = placeholder.map(tr).unwrap_or_default();
            cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(placeholder)
                    .masked(masked)
            })
        };
        let inputs = Inputs {
            condition: input(Some("masked_copy.rows.condition_placeholder"), false),
            order: input(Some("masked_copy.rows.order_placeholder"), false),
            limit: input(None, false),
            percent: input(None, false),
            value: input(None, false),
            by: input(None, false),
            days: input(None, false),
            keep: input(Some("masked_copy.masks.keep_placeholder"), false),
            max_rows: input(None, false),
            secret: input(None, true),
            link_columns: input(None, false),
            link_parent: input(None, false),
            link_parent_columns: input(None, false),
            link_condition: input(None, false),
        };
        let mut subscriptions = Vec::new();
        for which in [Which::Source, Which::Target] {
            let side = match which {
                Which::Source => &source,
                Which::Target => &target,
            };
            subscriptions.push(cx.subscribe_in(
                &side.profile_select,
                window,
                move |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _, cx| {
                    let SelectEvent::Confirm(Some(label)) = event else {
                        return;
                    };
                    let found = this
                        .profiles
                        .iter()
                        .find(|profile| profile_label(profile) == *label)
                        // As it is saved now, not as when the pane opened.
                        .map(|p| ConnectionStore::global().picked(p));
                    let side = this.side_mut(which);
                    side.database = found.as_ref().and_then(|p| p.database.clone());
                    side.profile = found;
                    side.databases.clear();
                    this.changed_database(which);
                    this.load_databases(which, cx);
                    cx.notify();
                },
            ));
            subscriptions.push(cx.subscribe_in(
                &side.database_select,
                window,
                move |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _, cx| {
                    let SelectEvent::Confirm(Some(name)) = event else {
                        return;
                    };
                    this.side_mut(which).database = Some(name.clone());
                    this.changed_database(which);
                    cx.notify();
                },
            ));
        }
        for input in [
            &inputs.condition,
            &inputs.order,
            &inputs.limit,
            &inputs.percent,
            &inputs.value,
            &inputs.by,
            &inputs.days,
            &inputs.keep,
            &inputs.max_rows,
            &inputs.secret,
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this: &mut Self, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.read_inputs(cx);
                    }
                },
            ));
        }
        // Nothing connects yet: the source is only filled in, and the user may
        // be about to pick another one.
        Self {
            router,
            profiles,
            source,
            target,
            selects_dirty: true,
            step: Step::Databases,
            to_script: false,
            script: None,
            create_structure: true,
            replace_rows: false,
            undo_on_leak: true,
            remember_secret: false,
            plan: None,
            plan_path: None,
            inspection: None,
            reasons: BTreeMap::new(),
            problems: Vec::new(),
            table: None,
            column: None,
            inputs,
            unread: BTreeMap::new(),
            fields: BTreeMap::new(),
            inputs_dirty: true,
            busy: None,
            count: None,
            preview: None,
            outcome: None,
            confirming: false,
            confirming_way: None,
            error: None,
            frame: DialogFrame::new(Theme::scaled(980.0), Theme::scaled(680.0)),
            windowed: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    fn side_mut(&mut self, which: Which) -> &mut Side {
        match which {
            Which::Source => &mut self.source,
            Which::Target => &mut self.target,
        }
    }

    fn changed_database(&mut self, which: Which) {
        self.selects_dirty = true;
        self.confirming = false;
        self.outcome = None;
        if which == Which::Source {
            self.inspection = None;
            self.unread.clear();
            self.reasons.clear();
            self.problems.clear();
            self.count = None;
            self.preview = None;
            // A plan from a file is for reuse; one made here is for the
            // database it was made from.
            if self.plan_path.is_none() {
                self.plan = None;
                self.table = None;
                self.column = None;
            }
        }
    }

    /// The database select. Opening it is what asks the server for its list.
    fn database_picker(&self, which: Which, cx: &mut Context<Self>) -> gpui::Div {
        let side = match which {
            Which::Source => &self.source,
            Which::Target => &self.target,
        };
        let load = move |this: &mut Self, cx: &mut Context<Self>| {
            if this.side_mut(which).databases.is_empty() {
                this.load_databases(which, cx);
            }
        };
        div()
            .w_full()
            .capture_any_mouse_down(cx.listener(move |this, _, _, cx| load(this, cx)))
            .capture_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, _, cx| {
                if matches!(
                    event.keystroke.key.as_str(),
                    "enter" | "space" | "down" | "up"
                ) {
                    load(this, cx);
                }
            }))
            .child(Select::new(&side.database_select).w_full())
    }

    fn load_databases(&mut self, which: Which, cx: &mut Context<Self>) {
        let router = self.router.clone();
        let side = self.side_mut(which);
        side.generation += 1;
        let generation = side.generation;
        let Some(profile) = side.profile.clone() else {
            return;
        };
        let sql = match CopyEngine::for_database(profile.database_type) {
            Some(CopyEngine::SqlServer) => {
                "SELECT name FROM sys.databases WHERE state = 0 AND database_id > 4 ORDER BY name"
            }
            Some(CopyEngine::Postgres) => {
                "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY datname"
            }
            Some(CopyEngine::MySql) => {
                "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN ('information_schema','mysql','performance_schema','sys') ORDER BY schema_name"
            }
            Some(CopyEngine::Sqlite) | None => return,
        };
        let context = ToolDialogContext::new(profile.clone(), router.services_for(&profile));
        crate::tool_dialog::run_query(&context, sql.to_string(), cx, move |this, outcome, cx| {
            let side = this.side_mut(which);
            if side.generation != generation {
                return;
            }
            if let Some(error) = outcome.error {
                this.error = Some(error);
            } else {
                side.databases = outcome
                    .sets
                    .first()
                    .into_iter()
                    .flat_map(|set| &set.rows)
                    .filter_map(|row| match row.first() {
                        Some(CellValue::String(name)) => Some(name.clone()),
                        _ => None,
                    })
                    .collect();
                if side
                    .database
                    .as_ref()
                    .is_some_and(|database| !side.databases.contains(database))
                {
                    side.database = None;
                }
            }
            this.selects_dirty = true;
            cx.notify();
        });
    }

    fn schema(&self) -> Option<&DatabaseSchema> {
        self.inspection.as_ref().map(|found| &found.schema)
    }

    fn selected_table(&self) -> Option<TableId> {
        let name = self.table.as_ref()?;
        self.schema()?
            .table_named(name)
            .map(|table| table.id.clone())
    }

    fn select_table(&mut self, name: Option<String>, cx: &mut Context<Self>) {
        self.table = name;
        self.column = None;
        self.inputs_dirty = true;
        cx.notify();
    }

    /// Why the plan is not what the boxes say, or `None`.
    fn unread_text(&self) -> Option<String> {
        let ((table, column, number), typed) = self.unread.iter().next()?;
        let place: Vec<&str> = [table, column]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        let field = if place.is_empty() {
            number.label()
        } else {
            format!("{}, {}", place.join("."), number.label())
        };
        Some(tr_with(
            "masked_copy.rows.unread_number",
            &[("field_name", field.as_str()), ("value", typed.as_str())],
        ))
    }

    fn replan(&mut self, cx: &mut Context<Self>) {
        if let Some(plan) = &self.plan {
            // Boxes that are no longer shown do not count.
            self.unread.retain(|(table, column, number), _| {
                let planned = table.as_ref().and_then(|table| plan.tables.get(table));
                match number {
                    NumberBox::MaxRows => true,
                    NumberBox::Limit | NumberBox::Percent => {
                        planned.is_some_and(|planned| planned.rows == RowMode::Start)
                    }
                    NumberBox::Days => column
                        .as_ref()
                        .and_then(|column| planned?.columns.get(column))
                        .is_some_and(|rule| rule.mask == MaskKind::DateShift),
                }
            });
        }
        self.problems = match (&self.plan, self.schema()) {
            (Some(plan), Some(schema)) => plan.check(schema, self.key(cx).as_ref()),
            _ => Vec::new(),
        };
        self.count = None;
        self.preview = None;
        self.outcome = None;
        self.confirming = false;
        cx.notify();
    }

    fn edit_plan(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut CopyPlan)) {
        if let Some(plan) = &mut self.plan {
            change(plan);
            self.replan(cx);
        }
    }

    /// Takes the text inputs into the plan.
    fn read_inputs(&mut self, cx: &mut Context<Self>) {
        // The inputs still show another table or column.
        if self.inputs_dirty {
            return;
        }
        let read = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let condition = filled(&read(&self.inputs.condition));
        let order = filled(&read(&self.inputs.order));
        let value = read(&self.inputs.value);
        let by = filled(&read(&self.inputs.by));
        let keep = split_list(&read(&self.inputs.keep));
        let (table, column) = (self.table.clone(), self.column.clone());
        let before = self.plan.clone();
        let unread_before = self.unread.clone();
        let unread = &mut self.unread;
        // `None` leaves the plan as it is.
        let mut number = |which: NumberBox, typed: String| -> Option<Option<f64>> {
            let place = match which {
                NumberBox::MaxRows => (None, None, which),
                NumberBox::Days => (table.clone(), column.clone(), which),
                _ => (table.clone(), None, which),
            };
            let found = which.read(&typed);
            match found {
                Some(_) => unread.remove(&place),
                None => unread.insert(place, typed),
            };
            found
        };
        let limit = number(NumberBox::Limit, read(&self.inputs.limit));
        let percent = number(NumberBox::Percent, read(&self.inputs.percent));
        let days = number(NumberBox::Days, read(&self.inputs.days));
        let max_rows = number(NumberBox::MaxRows, read(&self.inputs.max_rows));
        if let Some(plan) = &mut self.plan {
            if let Some(max_rows) = max_rows {
                plan.max_rows = max_rows.map_or(DEFAULT_MAX_ROWS, |rows| rows as u64);
            }
            if let Some(planned) = table.as_ref().and_then(|table| plan.tables.get_mut(table)) {
                planned.condition = condition;
                if planned.rows == RowMode::Start {
                    planned.order = order;
                    if let Some(limit) = limit {
                        planned.limit = limit.map(|limit| limit as u64);
                    }
                    planned.percent = percent.unwrap_or(planned.percent);
                }
                if let Some(rule) = column
                    .as_ref()
                    .and_then(|column| planned.columns.get_mut(column))
                {
                    match rule.mask {
                        MaskKind::Constant => rule.value = Some(value),
                        MaskKind::Pick => rule.values = split_list(&value),
                        MaskKind::DateShift => {
                            if let Some(days) = days {
                                rule.days = days.map(|days| days as u32);
                            }
                            rule.by = by;
                        }
                        _ => {}
                    }
                    if rule.mask.hides() {
                        rule.keep = keep;
                    }
                }
            }
        }
        // The secret decides whether the plan's check value matches.
        if before != self.plan
            || unread_before != self.unread
            || self.step != Step::Rows && self.step != Step::Masks
        {
            self.replan(cx);
        }
    }

    fn write_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let planned = self
            .table
            .as_ref()
            .and_then(|table| self.plan.as_ref()?.tables.get(table));
        let rule = self
            .column
            .as_ref()
            .and_then(|column| planned?.columns.get(column));
        let number = |value: Option<u64>| value.map(|v| v.to_string()).unwrap_or_default();
        let values = [
            (
                &self.inputs.condition,
                planned
                    .and_then(|p| p.condition.clone())
                    .unwrap_or_default(),
            ),
            (
                &self.inputs.order,
                planned.and_then(|p| p.order.clone()).unwrap_or_default(),
            ),
            (&self.inputs.limit, number(planned.and_then(|p| p.limit))),
            (
                &self.inputs.percent,
                planned
                    .and_then(|p| p.percent)
                    .map(|p| p.to_string())
                    .unwrap_or_default(),
            ),
            (
                &self.inputs.value,
                rule.map(|rule| match rule.mask {
                    MaskKind::Pick => rule.values.join(", "),
                    _ => rule.value.clone().unwrap_or_default(),
                })
                .unwrap_or_default(),
            ),
            (
                &self.inputs.by,
                rule.and_then(|rule| rule.by.clone()).unwrap_or_default(),
            ),
            (
                &self.inputs.days,
                number(rule.and_then(|rule| rule.days).map(u64::from)),
            ),
            (
                &self.inputs.keep,
                rule.map(|rule| rule.keep.join(", ")).unwrap_or_default(),
            ),
            (
                &self.inputs.max_rows,
                number(self.plan.as_ref().map(|plan| plan.max_rows)),
            ),
        ];
        // What was typed there comes back, not the older value of the plan.
        let typed = |which, column: Option<&String>| {
            let table = (which != NumberBox::MaxRows)
                .then(|| self.table.clone())
                .flatten();
            self.unread.get(&(table, column.cloned(), which)).cloned()
        };
        let unread = [
            (&self.inputs.limit, typed(NumberBox::Limit, None)),
            (&self.inputs.percent, typed(NumberBox::Percent, None)),
            (
                &self.inputs.days,
                typed(NumberBox::Days, self.column.as_ref()),
            ),
            (&self.inputs.max_rows, typed(NumberBox::MaxRows, None)),
        ];
        let values = values.map(|(input, value)| {
            let kept = unread.iter().find(|(other, _)| *other == input);
            (
                input,
                kept.and_then(|(_, typed)| typed.clone()).unwrap_or(value),
            )
        });
        for (input, value) in values {
            input.update(cx, |state, cx| {
                if state.value() != value.as_str() {
                    state.set_value(value, window, cx);
                }
            });
        }
    }

    fn secret(&self, cx: &gpui::App) -> String {
        self.inputs.secret.read(cx).value().trim().to_string()
    }

    fn key(&self, cx: &gpui::App) -> Option<MaskKey> {
        MaskKey::new(&self.secret(cx)).ok()
    }

    fn keychain_entry(&self) -> Option<keyring::Entry> {
        let profile = self.source.profile.as_ref()?;
        let user = format!(
            "{}/{}",
            profile.id.0,
            self.source.database.as_deref().unwrap_or_default()
        );
        keyring::Entry::new(KEYCHAIN_SERVICE, &user).ok()
    }

    fn set_secret(&mut self, secret: String, window: &mut Window, cx: &mut Context<Self>) {
        self.inputs.secret.update(cx, |state, cx| {
            state.set_value(secret, window, cx);
        });
        self.replan(cx);
    }

    fn load_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self
            .keychain_entry()
            .and_then(|entry| entry.get_password().ok())
        {
            Some(secret) => {
                self.remember_secret = true;
                self.set_secret(secret, window, cx);
            }
            None => {
                self.error = Some(tr("masked_copy.secret.none_saved"));
                cx.notify();
            }
        }
    }

    /// Runs one service call at a time, with its progress in the footer.
    fn start<T: Send + 'static, F>(
        &mut self,
        line: String,
        copying: bool,
        cx: &mut Context<Self>,
        work: impl FnOnce(CopyCancel, UnboundedSender<CopyEvent>) -> F,
        done: impl FnOnce(&mut Self, Result<T, sqlly_core::StudioError>, &mut Context<Self>) + 'static,
    ) where
        F: std::future::Future<Output = Result<T, sqlly_core::StudioError>> + Send + 'static,
    {
        if self.busy.is_some() {
            return;
        }
        let cancel = CopyCancel::default();
        let (events, mut received) = unbounded_channel();
        self.busy = Some(Busy {
            cancel: cancel.clone(),
            line,
            copying,
        });
        self.error = None;
        // On a thread with a deep stack: gpui's own have 512 KB, which reading
        // a database overflows in a debug build.
        let work = crate::run_on_tokio(work(cancel, events));
        crate::tool_dialog::run_async_service(cx, work, move |this, result, cx| {
            this.busy = None;
            done(this, result, cx);
            cx.notify();
        });
        cx.spawn(async move |this, cx| {
            while let Some(mut event) = received.recv().await {
                // Only the newest matters; a fast table sends many.
                while let Ok(next) = received.try_recv() {
                    event = next;
                }
                let alive = this.update(cx, |this, cx| {
                    if let Some(busy) = &mut this.busy {
                        busy.line = progress_text(&event);
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn fail(&mut self, error: sqlly_core::StudioError, cx: &mut Context<Self>) {
        let text = error_text(error);
        cx.emit(ToolDialogEvent::Status {
            level: StatusLevel::Error,
            message: text.clone(),
        });
        self.error = Some(text);
    }

    /// The chosen source. Says so if its connection is gone.
    fn reachable_source(&mut self, cx: &mut Context<Self>) -> Option<ConnectionProfile> {
        if self.source.gone() {
            self.error = Some(tr("masked_copy.copy.source_gone"));
            cx.notify();
            return None;
        }
        self.source.chosen()
    }

    fn read_source(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.reachable_source(cx) else {
            return;
        };
        self.start(
            tr("masked_copy.status.reading"),
            false,
            cx,
            move |cancel, _events| async move { masked_copy::inspect(&profile, &cancel).await },
            |this, result, cx| match result {
                Ok(inspection) => {
                    let mut suggested = masked_copy::suggest::new_plan(&inspection.schema);
                    this.reasons = inspection.fill(&mut suggested);
                    this.fields.clear();
                    this.found_fields(inspection.field_names());
                    this.inspection = Some(Arc::new(inspection));
                    // An opened plan keeps its gaps: they are new columns
                    // nobody has decided on, and the checks say so.
                    if this.plan.is_none() {
                        this.plan = Some(suggested);
                    }
                    let first = this
                        .plan
                        .as_ref()
                        .and_then(|plan| plan.tables.keys().next().cloned());
                    this.step = Step::Rows;
                    this.select_table(first, cx);
                    this.replan(cx);
                }
                Err(error) => this.fail(error, cx),
            },
        );
    }

    fn add_suggestions(&mut self, cx: &mut Context<Self>) {
        let Some(inspection) = self.inspection.clone() else {
            return;
        };
        self.edit_plan(cx, |plan| {
            inspection.fill(plan);
        });
    }

    fn count(&mut self, cx: &mut Context<Self>) {
        if self.unread_text().is_some() {
            return;
        }
        let (Some(profile), Some(plan)) = (self.reachable_source(cx), self.plan.clone()) else {
            return;
        };
        self.start(
            tr("masked_copy.status.counting"),
            false,
            cx,
            move |cancel, events| async move {
                masked_copy::count_rows(&profile, &plan, &cancel, &events).await
            },
            |this, result, cx| match result {
                Ok(count) => this.count = Some(count),
                Err(error) => this.fail(error, cx),
            },
        );
    }

    fn show_preview(&mut self, cx: &mut Context<Self>) {
        if self.unread_text().is_some() {
            return;
        }
        let (Some(profile), Some(plan), Some(key), Some(table)) = (
            self.reachable_source(cx),
            self.plan.clone(),
            self.key(cx),
            self.table.clone(),
        ) else {
            return;
        };
        self.start(
            tr("masked_copy.status.reading"),
            false,
            cx,
            move |_cancel, _events| async move {
                masked_copy::preview(&profile, &plan, &key, &table, PREVIEW_ROWS).await
            },
            |this, result, cx| match result {
                Ok(preview) => {
                    let grid = preview_grid(&preview, cx);
                    this.preview = Some((preview.table, grid));
                }
                Err(error) => this.fail(error, cx),
            },
        );
    }

    /// Why a copy cannot start, or `None`.
    fn refusal(&self, cx: &gpui::App) -> Option<String> {
        if self.source.gone() {
            return Some(tr("masked_copy.copy.source_gone"));
        }
        if self.plan.is_none() || self.inspection.is_none() {
            return Some(tr("masked_copy.copy.read_first"));
        }
        if let Some(unread) = self.unread_text() {
            return Some(unread);
        }
        let blocking = self.blocking();
        if blocking > 0 {
            return Some(tr_with(
                "services.masked_copy.errors.plan_blocked",
                &[("count", &crate::localization::count(blocking as u64))],
            ));
        }
        if self.key(cx).is_none() {
            return Some(tr_with(
                "services.masked_copy.errors.secret_short",
                &[("min_length", &MIN_SECRET_CHARS.to_string())],
            ));
        }
        if self.to_script {
            return self
                .script
                .is_none()
                .then(|| tr("masked_copy.copy.choose_file"));
        }
        if self.target.gone() {
            return Some(tr("masked_copy.copy.target_gone"));
        }
        match self.target.chosen() {
            Some(target) => target_refusal(target, ConnectionStore::global()),
            None => Some(tr("masked_copy.copy.choose_target")),
        }
    }

    fn blocking(&self) -> usize {
        self.problems
            .iter()
            .filter(|problem| problem.severity == Severity::Block)
            .count()
    }

    /// Writing to a database takes a second press, with the target named. For a
    /// script the save dialog has already asked.
    fn confirmed(&mut self) -> bool {
        let way = self.target_way();
        let go = self.to_script || (self.confirming && self.confirming_way == way);
        self.confirming = !go;
        self.confirming_way = way.filter(|_| !go);
        go
    }

    /// Where the target is, with its saved tunnel looked up now: this pane's
    /// copy of the connection, and the connection as it is saved.
    fn target_way(&self) -> Option<TargetWay> {
        let target = self.target.profile.as_ref()?;
        let saved = ConnectionStore::global().get(target.id.0);
        Some((
            target.session_identity(),
            saved.map(|saved| saved.session_identity()),
        ))
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if self.refusal(cx).is_some() {
            // What was confirmed no longer holds.
            self.confirming = false;
            cx.notify();
            return;
        }
        if !self.confirmed() {
            cx.notify();
            return;
        }
        let (Some(source), Some(plan), Some(key)) = (
            self.source.chosen(),
            &mut self.plan,
            MaskKey::new(self.inputs.secret.read(cx).value().trim()).ok(),
        ) else {
            return;
        };
        plan.secret_check = Some(key.check_value());
        let plan = plan.clone();
        let target = if self.to_script {
            let Some(path) = self.script.clone() else {
                return;
            };
            CopyTarget::Script {
                path,
                // The system's save dialog has already asked about replacing.
                overwrite: true,
            }
        } else {
            let Some(target) = self.target.chosen() else {
                return;
            };
            let (target, production) = guarded(target, ConnectionStore::global());
            CopyTarget::Database {
                profile: Box::new(target),
                production,
            }
        };
        let secret = self.secret(cx);
        if let Some(entry) = self.keychain_entry()
            && self.remember_secret
            && let Err(error) = entry.set_password(&secret)
        {
            self.error = Some(tr_with(
                "masked_copy.secret.save_failed",
                &[("error", &error.to_string())],
            ));
            cx.notify();
            return;
        }
        let services = self.router.services_for(&source);
        let request = CopyRequest {
            source,
            plan,
            key,
            target,
            create_structure: self.create_structure,
            replace_rows: self.replace_rows && !self.to_script,
            undo_on_leak: self.undo_on_leak,
        };
        self.outcome = None;
        let running = crate::quit_question::begin(
            if self.to_script {
                crate::quit_question::Work::MaskedScript
            } else {
                crate::quit_question::Work::MaskedCopy
            },
            cx,
        );
        self.start(
            tr("masked_copy.status.starting"),
            true,
            cx,
            move |cancel, events| async move {
                let _running = running;
                let (from, tables) = (&request.source, request.plan.tables.len());
                let (to, place) = match &request.target {
                    CopyTarget::Database { profile, .. } => {
                        (Some(profile.as_ref()), profile.name.clone())
                    }
                    CopyTarget::Script { .. } => (None, "a script".to_string()),
                };
                let changes = [
                    (
                        Some(from),
                        format!("masked copy of {tables} tables to {place}"),
                    ),
                    (
                        to,
                        format!("masked copy of {tables} tables from {}", from.name),
                    ),
                ];
                for (at, (profile, what)) in changes.iter().enumerate() {
                    if let Some(profile) = profile
                        && let Err(refusal) = admit_change(profile, None, what).await
                    {
                        for (profile, what) in &changes[..at] {
                            if let Some(profile) = profile {
                                change_failed(profile, None, what).await;
                            }
                        }
                        return Err(sqlly_core::StudioError::Message(refusal));
                    }
                }
                let done = masked_copy::run_copy(&services, &request, &cancel, &events).await;
                let end = CopyEnd::of(done.as_ref().map(|outcome| outcome.kept));
                for (profile, what) in &changes {
                    let Some(profile) = profile else { continue };
                    match end {
                        CopyEnd::Kept => {}
                        CopyEnd::Undone => change_undone(profile, None, what).await,
                        CopyEnd::Cancelled => change_cancelled(profile, None, what).await,
                        CopyEnd::NotKnown => change_unseen(profile, None, what).await,
                        CopyEnd::Failed => change_failed(profile, None, what).await,
                    }
                }
                done
            },
            |this, result, cx| match result {
                Ok(outcome) => {
                    let (level, message) = verdict(&outcome);
                    cx.emit(ToolDialogEvent::Status { level, message });
                    // The run read every row, the sample only a few.
                    this.found_fields(outcome.fields.clone());
                    this.outcome = Some(outcome);
                }
                Err(error) => this.fail(error, cx),
            },
        );
    }

    fn open_plan(&mut self, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                match CopyPlan::load(&path) {
                    Ok(plan) => {
                        let first = plan.tables.keys().next().cloned();
                        this.plan = Some(plan);
                        this.plan_path = Some(path);
                        this.unread.clear();
                        this.error = None;
                        this.select_table(first, cx);
                        this.replan(cx);
                    }
                    Err(error) => this.fail(error, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_plan(&mut self, cx: &mut Context<Self>) {
        if self.unread_text().is_some() {
            return;
        }
        let folder = self
            .plan_path
            .as_ref()
            .and_then(|path| path.parent().map(PathBuf::from))
            .or_else(dirs::home_dir)
            .unwrap_or_default();
        let name = self
            .plan_path
            .as_ref()
            .and_then(|path| path.file_name())
            .map_or_else(
                || "masked-copy.toml".to_string(),
                |name| name.to_string_lossy().into_owned(),
            );
        let chosen = cx.prompt_for_new_path(&folder, Some(&name));
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = chosen.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let check = this.key(cx).map(|key| key.check_value());
                if let Some(plan) = &mut this.plan {
                    if check.is_some() {
                        plan.secret_check = check;
                    }
                    match plan.save(&path) {
                        Ok(()) => {
                            cx.emit(ToolDialogEvent::Status {
                                level: StatusLevel::Success,
                                message: tr("masked_copy.status.plan_saved"),
                            });
                            this.plan_path = Some(path);
                        }
                        Err(error) => this.fail(error, cx),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_script(&mut self, cx: &mut Context<Self>) {
        let folder = dirs::home_dir().unwrap_or_default();
        let chosen = cx.prompt_for_new_path(&folder, Some("masked-copy.sql"));
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(path))) = chosen.await {
                let _ = this.update(cx, |this, cx| {
                    this.script = Some(path);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn add_relationship(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(child) = self.table.clone() else {
            return;
        };
        let read = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let declared = DeclaredRelationship {
            child,
            child_columns: split_list(&read(&self.inputs.link_columns)),
            parent: read(&self.inputs.link_parent).trim().to_string(),
            parent_columns: split_list(&read(&self.inputs.link_parent_columns)),
            condition: filled(&read(&self.inputs.link_condition)),
        };
        let known = self.schema().is_some_and(|schema| {
            let has = |table: &str, columns: &[String]| {
                schema.table_named(table).is_some_and(|table| {
                    !columns.is_empty() && columns.iter().all(|c| table.column(c).is_some())
                })
            };
            declared.child_columns.len() == declared.parent_columns.len()
                && has(&declared.child, &declared.child_columns)
                && has(&declared.parent, &declared.parent_columns)
        });
        if !known {
            self.error = Some(tr("masked_copy.rows.link_invalid"));
            cx.notify();
            return;
        }
        self.error = None;
        for input in [
            &self.inputs.link_columns,
            &self.inputs.link_parent,
            &self.inputs.link_parent_columns,
            &self.inputs.link_condition,
        ] {
            input.update(cx, |state, cx| state.set_value("", window, cx));
        }
        self.edit_plan(cx, |plan| {
            // The columns now belong to their parent.
            if let Some(table) = plan.tables.get_mut(&declared.child) {
                for column in &declared.child_columns {
                    table
                        .columns
                        .insert(column.clone(), ColumnRule::new(MaskKind::Follow));
                }
            }
            plan.relationships.push(declared);
        });
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        if let Some(busy) = &self.busy {
            busy.cancel.cancel();
            cx.notify();
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop(cx);
        if self.is_running() {
            return;
        }
        if self.windowed {
            window.remove_window();
        } else {
            cx.emit(ToolDialogEvent::Close);
        }
    }

    fn pop_out(&mut self, cx: &mut Context<Self>) {
        let entity = cx.entity();
        // The window renders this pane at once, which must not happen inside
        // the pane's own update.
        cx.defer(move |cx| {
            let pane = entity.clone();
            let opened = crate::dialog::open_detached(
                crate::dialog::DetachedOptions::localized(
                    "masked_copy.title",
                    Theme::scaled(1000.0),
                    Theme::scaled(720.0),
                ),
                None,
                cx,
                move |_, cx| {
                    pane.update(cx, |pane, _| pane.windowed = true);
                    pane
                },
            );
            if opened.is_some() {
                entity.update(cx, |_, cx| cx.emit(ToolDialogEvent::Close));
            }
        });
    }
}

/// How a finished run is announced. Original values in a copy that was kept
/// are not a success.
fn verdict(outcome: &CopyOutcome) -> (StatusLevel, String) {
    let (level, key) = match (outcome.kept, outcome.leaks.findings.is_empty()) {
        (true, true) if outcome.is_clean() => (StatusLevel::Success, "masked_copy.status.finished"),
        (true, true) => (StatusLevel::Warning, "masked_copy.status.finished_check"),
        (true, false) => (StatusLevel::Warning, "masked_copy.status.finished_leaks"),
        (false, _) => return (StatusLevel::Error, tr("masked_copy.report.undone")),
    };
    let rows = crate::localization::count(outcome.rows);
    (level, tr_with(key, &[("row_count", &rows)]))
}

fn progress_text(event: &CopyEvent) -> String {
    let count = |value: u64| crate::localization::count(value);
    match event {
        CopyEvent::Selecting { table, rows } => tr_with(
            "masked_copy.status.selecting",
            &[("table_name", table.as_str()), ("row_count", &count(*rows))],
        ),
        CopyEvent::CreatingStructure => tr("masked_copy.status.creating"),
        CopyEvent::Writing { table, done, total } => tr_with(
            "masked_copy.status.writing",
            &[
                ("table_name", table.as_str()),
                ("done_count", &count(*done)),
                ("row_count", &count(*total)),
            ],
        ),
        CopyEvent::Checking { table } => tr_with(
            "masked_copy.status.checking",
            &[("table_name", table.as_str())],
        ),
    }
}

/// Masked columns appear twice, the original first.
fn preview_grid(preview: &TablePreview, cx: &mut gpui::App) -> Option<Entity<SqllyDataTable>> {
    let column = |name: String| ResultColumn {
        name,
        data_type: "text".into(),
        nullable: true,
    };
    let mut columns = Vec::new();
    for (name, masked) in preview.columns.iter().zip(&preview.masked) {
        columns.push(column(name.clone()));
        if *masked {
            columns.push(column(tr_with(
                "masked_copy.preview.masked_column",
                &[("column_name", name.as_str())],
            )));
        }
    }
    let cell = |value: &Option<String>| match value {
        Some(text) => CellValue::String(text.clone()),
        None => CellValue::Null,
    };
    let rows: Vec<Vec<CellValue>> = preview
        .rows
        .iter()
        .map(|row| {
            let mut out = Vec::with_capacity(columns.len());
            for (at, masked) in preview.masked.iter().enumerate() {
                out.push(cell(&row.before[at]));
                if *masked {
                    out.push(cell(&row.after[at]));
                }
            }
            out
        })
        .collect();
    crate::tool_dialog::build_result_grid_from_slices(&columns, &rows, cx)
}

fn dim(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_color(Theme::text_dim())
        .text_size(px(Theme::font_size_ratio(0.84)))
        .whitespace_normal()
        .child(text.into())
}

fn heading(text: String) -> gpui::Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
}

fn form_row(label: String, control: impl IntoElement) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(s(8.0)))
        .child(dim(label).w(px(s(170.0))).flex_shrink_0())
        .child(div().flex_1().min_w(px(0.0)).child(control))
}

fn column_box(id: &'static str) -> gpui::Stateful<gpui::Div> {
    let s = Theme::scaled;
    div()
        .id(id)
        .min_h(px(0.0))
        .min_w(px(0.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(s(4.0)))
}

impl MaskedCopyPane {
    fn table_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut list = column_box("masked-copy-tables")
            .w(px(s(280.0)))
            .flex_shrink_0()
            .h_full()
            .pr(px(s(8.0)))
            .border_r_1()
            .border_color(Theme::border());
        let Some(plan) = &self.plan else {
            return list.into_any_element();
        };
        for (at, (name, planned)) in plan.tables.iter().enumerate() {
            let blocked = self.problems.iter().any(|problem| {
                problem.severity == Severity::Block && problem.table.as_deref() == Some(name)
            });
            let note = self
                .count
                .as_ref()
                .and_then(|count| count.tables.iter().find(|table| table.table == *name))
                .map_or_else(
                    || rows_label(planned.rows),
                    |table| {
                        tr_with(
                            "masked_copy.rows.row_count",
                            &[("row_count", &crate::localization::count(table.rows))],
                        )
                    },
                );
            let target = name.clone();
            list = list.child(
                crate::theme::themed_row(
                    div()
                        .id(("masked-copy-table", at))
                        .px(px(s(8.0)))
                        .py(px(s(4.0)))
                        .rounded(px(s(4.0)))
                        .cursor_pointer(),
                    self.table.as_ref() == Some(name),
                )
                .child(
                    div()
                        .when(blocked, |label| label.text_color(Theme::error()))
                        .truncate()
                        .child(name.clone()),
                )
                .child(dim(note))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.select_table(Some(target.clone()), cx);
                })),
            );
        }
        list.into_any_element()
    }

    fn problem_list(&self, only_table: bool) -> Option<AnyElement> {
        let s = Theme::scaled;
        let shown: Vec<&Problem> = self
            .problems
            .iter()
            .filter(|problem| !only_table || problem.table == self.table)
            .collect();
        if shown.is_empty() {
            return None;
        }
        let mut list = div().flex().flex_col().gap(px(s(3.0)));
        for problem in shown {
            let color = match problem.severity {
                Severity::Block => Theme::error(),
                Severity::Warning => Theme::warning(),
            };
            list = list.child(
                div()
                    .text_color(color)
                    .text_size(px(Theme::font_size_ratio(0.84)))
                    .whitespace_normal()
                    .child(crate::localization::message(&problem.message)),
            );
        }
        Some(list.into_any_element())
    }

    fn databases_step(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let file_based = |side: &Side| {
            side.profile
                .as_ref()
                .is_some_and(|p| p.database_type == DatabaseType::Sqlite)
        };
        let mut body = column_box("masked-copy-databases")
            .flex_1()
            .gap(px(s(9.0)))
            .child(dim(tr("masked_copy.databases.intro")))
            .child(heading(tr("masked_copy.databases.source_heading")))
            .child(form_row(
                tr("masked_copy.databases.connection_label"),
                Select::new(&self.source.profile_select).w_full(),
            ));
        if !file_based(&self.source) {
            body = body.child(form_row(
                tr("masked_copy.databases.database_label"),
                self.database_picker(Which::Source, cx),
            ));
        }
        body = body
            .child(dim(tr("masked_copy.databases.read_only_note")))
            .child(heading(tr("masked_copy.databases.plan_heading")))
            .child(dim(match &self.plan_path {
                Some(path) => path.display().to_string(),
                None => tr("masked_copy.databases.plan_new"),
            }))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("masked-copy-open-plan")
                            .label(tr("masked_copy.databases.open_plan_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_plan(cx))),
                    )
                    .child(
                        Button::new("masked-copy-read")
                            .primary()
                            .label(tr("masked_copy.databases.read_button"))
                            .disabled(
                                self.busy.is_some()
                                    || self.source.chosen().is_none() && !self.source.gone(),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.read_source(cx))),
                    ),
            );
        body.into_any_element()
    }

    fn rows_step(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut detail = column_box("masked-copy-rows")
            .flex_1()
            .h_full()
            .gap(px(s(8.0)));
        if let (Some(plan), Some(name)) = (&self.plan, &self.table)
            && let Some(planned) = plan.tables.get(name)
        {
            let pane = cx.entity();
            let table = name.clone();
            detail = detail.child(heading(name.clone())).child(form_row(
                tr("masked_copy.rows.mode_label"),
                Button::new("masked-copy-mode")
                    .label(rows_label(planned.rows))
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for mode in [
                            RowMode::Start,
                            RowMode::Related,
                            RowMode::All,
                            RowMode::None,
                        ] {
                            let (pane, table) = (pane.clone(), table.clone());
                            menu = menu.item(PopupMenuItem::new(rows_label(mode)).on_click(
                                move |_, _, app| {
                                    pane.update(app, |this, cx| {
                                        this.edit_plan(cx, |plan| {
                                            if let Some(table) = plan.tables.get_mut(&table) {
                                                table.rows = mode;
                                                if mode != RowMode::Start {
                                                    table.limit = None;
                                                    table.percent = None;
                                                    table.order = None;
                                                }
                                            }
                                        });
                                        this.inputs_dirty = true;
                                    });
                                },
                            ));
                        }
                        menu
                    }),
            ));
            if planned.rows != RowMode::None {
                detail = detail.child(form_row(
                    tr("masked_copy.rows.condition_label"),
                    Input::new(&self.inputs.condition).w_full(),
                ));
            }
            if planned.rows == RowMode::Start {
                detail = detail
                    .child(form_row(
                        tr("masked_copy.rows.limit_label"),
                        Input::new(&self.inputs.limit).w_full(),
                    ))
                    .child(form_row(
                        tr("masked_copy.rows.percent_label"),
                        Input::new(&self.inputs.percent).w_full(),
                    ))
                    .child(form_row(
                        tr("masked_copy.rows.order_label"),
                        Input::new(&self.inputs.order).w_full(),
                    ));
            }
            detail = detail.child(self.relationships(plan, name, cx));
            if let Some(problems) = self.problem_list(true) {
                detail = detail.child(problems);
            }
        }
        let options = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(12.0)))
            .child(
                Checkbox::new("masked-copy-children")
                    .label(tr("masked_copy.rows.follow_children"))
                    .checked(self.plan.as_ref().is_some_and(|plan| plan.follow_children))
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        let checked = *checked;
                        this.edit_plan(cx, |plan| plan.follow_children = checked);
                    })),
            )
            .child(dim(tr("masked_copy.rows.max_rows_label")))
            .child(
                div()
                    .w(px(s(110.0)))
                    .child(Input::new(&self.inputs.max_rows)),
            )
            .child(
                Button::new("masked-copy-count")
                    .label(tr("masked_copy.rows.count_button"))
                    .disabled(self.busy.is_some() || self.plan.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.count(cx))),
            );
        let mut page = div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(options);
        if let Some(count) = &self.count {
            page = page.child(dim(tr_with(
                "masked_copy.rows.count_total",
                &[
                    ("row_count", &crate::localization::count(count.rows)),
                    (
                        "table_count",
                        &crate::localization::count(count.tables.len() as u64),
                    ),
                ],
            )));
            for warning in &count.warnings {
                page = page
                    .child(dim(crate::localization::message(warning)).text_color(Theme::warning()));
            }
        }
        page.child(
            div()
                .flex_1()
                .min_h(px(0.0))
                .flex()
                .flex_row()
                .gap(px(s(10.0)))
                .child(self.table_list(cx))
                .child(detail),
        )
        .into_any_element()
    }

    fn relationships(&self, plan: &CopyPlan, name: &str, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(s(5.0)))
            .child(heading(tr("masked_copy.rows.links_heading")));
        let Some(schema) = self.schema() else {
            return list.into_any_element();
        };
        for (at, relationship) in plan
            .all_relationships(schema)
            .into_iter()
            .filter(|r| r.child.to_string() == name || r.parent.to_string() == name)
            .enumerate()
        {
            let key = relationship.key();
            let state = if plan.ignore_relationships.contains(&key) {
                "masked_copy.rows.link_ignored"
            } else if plan.parents_only.contains(&key) {
                "masked_copy.rows.link_parents"
            } else {
                "masked_copy.rows.link_both"
            };
            let pane = cx.entity();
            let menu_key = key.clone();
            let declared = !relationship.enforced;
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(div().flex_1().min_w(px(0.0)).truncate().child(key))
                    .child(
                        Button::new(("masked-copy-link", at))
                            .small()
                            .label(tr(state))
                            .dropdown_caret(true)
                            .dropdown_menu(move |mut menu, _, _| {
                                for (choice, label) in [
                                    (0, "masked_copy.rows.link_both"),
                                    (1, "masked_copy.rows.link_parents"),
                                    (2, "masked_copy.rows.link_ignored"),
                                ] {
                                    let (pane, key) = (pane.clone(), menu_key.clone());
                                    menu = menu.item(PopupMenuItem::new(tr(label)).on_click(
                                        move |_, _, app| {
                                            pane.update(app, |this, cx| {
                                                this.edit_plan(cx, |plan| {
                                                    plan.ignore_relationships.remove(&key);
                                                    plan.parents_only.remove(&key);
                                                    match choice {
                                                        1 => {
                                                            plan.parents_only.insert(key.clone());
                                                        }
                                                        2 => {
                                                            plan.ignore_relationships
                                                                .insert(key.clone());
                                                        }
                                                        _ => {}
                                                    }
                                                });
                                            });
                                        },
                                    ));
                                }
                                if declared {
                                    let (pane, key) = (pane.clone(), menu_key.clone());
                                    menu = menu.separator().item(
                                        PopupMenuItem::new(tr("masked_copy.rows.link_remove"))
                                            .on_click(move |_, _, app| {
                                                pane.update(app, |this, cx| {
                                                    this.remove_relationship(&key, cx);
                                                });
                                            }),
                                    );
                                }
                                menu
                            }),
                    ),
            );
        }
        list.child(dim(tr("masked_copy.rows.link_add_hint")))
            .child(form_row(
                tr("masked_copy.rows.link_columns_label"),
                Input::new(&self.inputs.link_columns).w_full(),
            ))
            .child(form_row(
                tr("masked_copy.rows.link_parent_label"),
                Input::new(&self.inputs.link_parent).w_full(),
            ))
            .child(form_row(
                tr("masked_copy.rows.link_parent_columns_label"),
                Input::new(&self.inputs.link_parent_columns).w_full(),
            ))
            .child(form_row(
                tr("masked_copy.rows.link_condition_label"),
                Input::new(&self.inputs.link_condition).w_full(),
            ))
            .child(
                div().flex().flex_row().child(
                    Button::new("masked-copy-link-add")
                        .small()
                        .label(tr("masked_copy.rows.link_add_button"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.add_relationship(window, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    fn remove_relationship(&mut self, key: &str, cx: &mut Context<Self>) {
        self.edit_plan(cx, |plan| {
            plan.relationships.retain(|declared| {
                let same = format!(
                    "{}({}) -> {}({})",
                    declared.child,
                    declared.child_columns.join(","),
                    declared.parent,
                    declared.parent_columns.join(",")
                ) == key;
                if same && let Some(table) = plan.tables.get_mut(&declared.child) {
                    // Without a parent to follow, someone has to decide.
                    for column in &declared.child_columns {
                        table
                            .columns
                            .insert(column.clone(), ColumnRule::new(MaskKind::Undecided));
                    }
                }
                !same
            });
            plan.ignore_relationships.remove(key);
            plan.parents_only.remove(key);
        });
    }

    fn masks_step(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut detail = column_box("masked-copy-masks")
            .flex_1()
            .h_full()
            .gap(px(s(6.0)));
        if let (Some(plan), Some(schema), Some(id)) =
            (&self.plan, self.schema(), self.selected_table())
        {
            let name = id.to_string();
            let guessed = plan
                .tables
                .get(&name)
                .is_some_and(|table| table.columns.values().any(|rule| rule.suggested));
            let checked = name.clone();
            detail = detail.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(heading(name.clone()).flex_1())
                    .when(guessed, |row| {
                        row.child(
                            Button::new("masked-copy-checked")
                                .small()
                                .label(tr("masked_copy.masks.checked_button"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.mark_checked(&checked, cx);
                                })),
                        )
                    }),
            );
            for (at, column) in schema.tables[&id].copied_columns().enumerate() {
                detail = detail.child(self.column_row(at, plan, schema, &id, column, cx));
                if self.column.as_ref() == Some(&column.name)
                    && let Some(rule) = plan.rule(&id, &column.name)
                {
                    detail = detail.children(self.rule_settings(&column.name, rule, cx));
                }
            }
            if let Some(problems) = self.problem_list(true) {
                detail = detail.child(problems);
            }
        }
        let gaps = self.problems.iter().any(|problem| {
            matches!(
                problem.message.key(),
                Some(
                    "services.masked_copy.problems.unplanned_column"
                        | "services.masked_copy.problems.unplanned_table"
                )
            )
        });
        let mut top = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(12.0)))
            .child(dim(tr("masked_copy.masks.intro")).flex_1());
        if gaps {
            top = top.child(
                Button::new("masked-copy-suggest")
                    .label(tr("masked_copy.masks.suggest_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.add_suggestions(cx))),
            );
        }
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(top)
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .gap(px(s(10.0)))
                    .child(self.table_list(cx))
                    .child(detail),
            )
            .into_any_element()
    }

    fn found_fields(&mut self, found: Vec<masked_copy::FieldNames>) {
        for mut fields in found {
            let place = (fields.table.clone(), fields.column.clone());
            // A run only names what is not approved; those stay in the list.
            if let Some(earlier) = self.fields.get(&place) {
                fields.include(earlier);
            }
            self.fields.insert(place, fields);
        }
    }

    fn edit_rule(
        &mut self,
        column: &str,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut ColumnRule),
    ) {
        let table = self.table.clone().unwrap_or_default();
        self.edit_plan(cx, |plan| {
            if let Some(rule) = plan
                .tables
                .get_mut(&table)
                .and_then(|table| table.columns.get_mut(column))
            {
                change(rule);
            }
        });
    }

    /// The field names of a JSON column, each with a tick for "may be copied".
    fn field_list(&self, column: &str, rule: &ColumnRule, cx: &mut Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let place = (self.table.clone().unwrap_or_default(), column.to_string());
        let found = self.fields.get(&place);
        let target = column.to_string();
        let mut out = div().flex().flex_col().gap(px(s(5.0))).child(
            Checkbox::new("masked-copy-mask-fields")
                .label(tr("masked_copy.masks.mask_fields_label"))
                .checked(rule.mask_fields)
                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                    let on = *on;
                    this.edit_rule(&target, cx, |rule| rule.mask_fields = on);
                })),
        );
        let Some(found) = found else {
            return out.child(dim(tr("masked_copy.masks.fields_none")));
        };
        let all: Vec<String> = found.names.iter().map(|(name, _)| name.clone()).collect();
        let target = column.to_string();
        out = out.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .child(
                    dim(tr("masked_copy.masks.fields_title"))
                        .flex_1()
                        .whitespace_normal(),
                )
                .child(
                    Button::new("masked-copy-approve-fields")
                        .small()
                        .label(tr("masked_copy.masks.approve_fields_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let all = all.clone();
                            this.edit_rule(&target, cx, |rule| {
                                for name in all {
                                    if !rule.fields.contains(&name) {
                                        rule.fields.push(name);
                                    }
                                }
                                rule.fields.sort();
                            });
                        })),
                ),
        );
        for (at, (name, count)) in found.names.iter().enumerate() {
            let (target, field) = (column.to_string(), name.clone());
            out = out.child(
                Checkbox::new(("masked-copy-field", at))
                    .label(format!("{name} ({})", crate::localization::count(*count)))
                    .checked(rule.fields.contains(name))
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        let (on, field) = (*on, field.clone());
                        this.edit_rule(&target, cx, |rule| {
                            rule.fields.retain(|other| *other != field);
                            if on {
                                rule.fields.push(field);
                                rule.fields.sort();
                            }
                        });
                    })),
            );
        }
        let more = found.distinct.saturating_sub(found.names.len() as u64);
        if more > 0 {
            out = out.child(dim(tr_with(
                "masked_copy.masks.fields_more",
                &[("count", &crate::localization::count(more))],
            )));
        }
        out
    }

    /// Somebody has looked at the columns SQLly suggested to keep.
    fn mark_checked(&mut self, table: &str, cx: &mut Context<Self>) {
        self.edit_plan(cx, |plan| {
            for rule in plan
                .tables
                .get_mut(table)
                .into_iter()
                .flat_map(|table| table.columns.values_mut())
            {
                rule.suggested = false;
            }
        });
    }

    fn column_row(
        &self,
        at: usize,
        plan: &CopyPlan,
        schema: &DatabaseSchema,
        table: &TableId,
        column: &masked_copy::Column,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let name = table.to_string();
        let kind = plan
            .rule(table, &column.name)
            .map_or(MaskKind::Undecided, |rule| rule.mask);
        let reason = self
            .reasons
            .get(&(name.clone(), column.name.clone()))
            .map(|suggestion| crate::localization::message(&suggestion.reason))
            .unwrap_or_default();
        let offered = offered_masks(plan, schema, table, &column.name);
        let pane = cx.entity();
        let chosen = column.name.clone();
        let button = Button::new(("masked-copy-mask", at))
            .small()
            .label(mask_label(kind))
            .dropdown_caret(true)
            .when(kind == MaskKind::Undecided, |button| button.danger())
            .dropdown_menu(move |mut menu, _, _| {
                for kind in &offered {
                    let kind = *kind;
                    let (pane, table, column) = (pane.clone(), name.clone(), chosen.clone());
                    menu = menu.item(PopupMenuItem::new(mask_label(kind)).on_click(
                        move |_, _, app| {
                            pane.update(app, |this, cx| {
                                this.edit_plan(cx, |plan| {
                                    if let Some(table) = plan.tables.get_mut(&table) {
                                        table.columns.insert(column.clone(), ColumnRule::new(kind));
                                    }
                                });
                                this.column = Some(column.clone());
                                this.inputs_dirty = true;
                            });
                        },
                    ));
                }
                menu
            });
        let select = column.name.clone();
        crate::theme::themed_row(
            div()
                .id(("masked-copy-column", at))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .px(px(s(8.0)))
                .py(px(s(3.0)))
                .rounded(px(s(4.0))),
            self.column.as_ref() == Some(&column.name),
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.column = Some(select.clone());
            this.inputs_dirty = true;
            cx.notify();
        }))
        .child(
            div()
                .w(px(s(170.0)))
                .flex_shrink_0()
                .truncate()
                .child(column.name.clone()),
        )
        .child(
            dim(column.sql_type.clone())
                .w(px(s(100.0)))
                .flex_shrink_0()
                .truncate(),
        )
        .child(div().w(px(s(170.0))).flex_shrink_0().child(button))
        .child(dim(reason).flex_1().min_w(px(0.0)).whitespace_normal())
        .into_any_element()
    }

    /// The settings of the selected column's mask.
    fn rule_settings(
        &self,
        column: &str,
        rule: &ColumnRule,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let s = Theme::scaled;
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(s(5.0)))
            .pl(px(s(20.0)))
            .pb(px(s(6.0)));
        match rule.mask {
            MaskKind::Constant => {
                out = out.child(form_row(
                    tr("masked_copy.masks.value_label"),
                    Input::new(&self.inputs.value).w_full(),
                ));
            }
            MaskKind::Pick => {
                out = out.child(form_row(
                    tr("masked_copy.masks.values_label"),
                    Input::new(&self.inputs.value).w_full(),
                ));
            }
            MaskKind::DateShift => {
                out = out
                    .child(form_row(
                        tr("masked_copy.masks.days_label"),
                        Input::new(&self.inputs.days).w_full(),
                    ))
                    .child(form_row(
                        tr("masked_copy.masks.by_label"),
                        Input::new(&self.inputs.by).w_full(),
                    ));
            }
            MaskKind::Json => out = out.child(self.field_list(column, rule, cx)),
            _ => {}
        }
        rule.mask.hides().then(|| {
            out.child(form_row(
                tr("masked_copy.masks.keep_label"),
                Input::new(&self.inputs.keep).w_full(),
            ))
            .into_any_element()
        })
    }

    fn secret_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_col()
            .gap(px(s(5.0)))
            .child(form_row(
                tr("masked_copy.secret.label"),
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.inputs.secret).mask_toggle().w_full()),
                    )
                    .child(
                        Button::new("masked-copy-secret-new")
                            .label(tr("masked_copy.secret.new_button"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_secret(MaskKey::generate_secret(), window, cx);
                            })),
                    )
                    .child(
                        Button::new("masked-copy-secret-load")
                            .label(tr("masked_copy.secret.load_button"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.load_secret(window, cx);
                            })),
                    ),
            ))
            .child(dim(tr("masked_copy.secret.hint")))
            .into_any_element()
    }

    fn preview_step(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut right = div()
            .flex_1()
            .min_w(px(0.0))
            .h_full()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(
                div().flex().flex_row().child(
                    Button::new("masked-copy-preview")
                        .label(tr("masked_copy.preview.show_button"))
                        .disabled(
                            self.busy.is_some() || self.table.is_none() || self.key(cx).is_none(),
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.show_preview(cx))),
                ),
            );
        match &self.preview {
            Some((table, Some(grid))) if self.table.as_ref() == Some(table) => {
                right = right.child(div().flex_1().min_h(px(0.0)).child(grid.clone()));
            }
            _ => right = right.child(dim(tr("masked_copy.preview.empty"))),
        }
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(self.secret_row(cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .gap(px(s(10.0)))
                    .child(self.table_list(cx))
                    .child(right),
            )
            .into_any_element()
    }

    fn copy_step(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut body = column_box("masked-copy-run")
            .flex_1()
            .gap(px(s(9.0)))
            .child(self.secret_row(cx))
            .child(
                Checkbox::new("masked-copy-remember")
                    .label(tr("masked_copy.secret.remember"))
                    .checked(self.remember_secret)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.remember_secret = *checked;
                        cx.notify();
                    })),
            )
            .child(heading(tr("masked_copy.copy.target_heading")))
            .child(
                Checkbox::new("masked-copy-script")
                    .label(tr("masked_copy.copy.to_script"))
                    .checked(self.to_script)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.to_script = *checked;
                        this.confirming = false;
                        cx.notify();
                    })),
            );
        if self.to_script {
            body = body.child(form_row(
                self.script.as_ref().map_or_else(
                    || tr("masked_copy.copy.no_file"),
                    |path| path.display().to_string(),
                ),
                Button::new("masked-copy-file")
                    .label(tr("masked_copy.copy.file_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.choose_script(cx))),
            ));
        } else {
            body = body.child(form_row(
                tr("masked_copy.databases.connection_label"),
                Select::new(&self.target.profile_select).w_full(),
            ));
            let sqlite = self
                .target
                .profile
                .as_ref()
                .is_some_and(|p| p.database_type == DatabaseType::Sqlite);
            if !sqlite {
                body = body.child(form_row(
                    tr("masked_copy.databases.database_label"),
                    self.database_picker(Which::Target, cx),
                ));
            }
        }
        let option = |id: &'static str, label: &str, checked: bool, set: fn(&mut Self, bool)| {
            Checkbox::new(id)
                .label(tr(label))
                .checked(checked)
                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                    set(this, *checked);
                    this.confirming = false;
                    cx.notify();
                }))
        };
        body = body.child(option(
            "masked-copy-create",
            "masked_copy.copy.create_structure",
            self.create_structure,
            |this, on| {
                this.create_structure = on;
                this.replace_rows &= !on;
            },
        ));
        if !self.create_structure && !self.to_script {
            body = body.child(option(
                "masked-copy-replace",
                "masked_copy.copy.replace_rows",
                self.replace_rows,
                |this, on| this.replace_rows = on,
            ));
            let mysql = self.target.profile.as_ref().is_some_and(|profile| {
                CopyEngine::for_database(profile.database_type) == Some(CopyEngine::MySql)
            });
            if mysql && self.replace_rows {
                body = body
                    .child(dim(tr("masked_copy.copy.replica_note")).text_color(Theme::warning()));
            }
        }
        body = body.child(option(
            "masked-copy-undo",
            "masked_copy.copy.undo_on_leak",
            self.undo_on_leak,
            |this, on| this.undo_on_leak = on,
        ));
        if self.confirming {
            body = body.child(
                div()
                    .text_color(Theme::warning())
                    .whitespace_normal()
                    .child(self.confirmation()),
            );
        }
        if let Some(outcome) = &self.outcome {
            body = body.child(self.report(outcome));
        } else {
            if let Some(refusal) = self.refusal(cx) {
                body = body.child(dim(refusal));
            }
            body = body.children(self.problem_list(false));
        }
        body.child(dim(tr("masked_copy.copy.not_anonymous")))
            .into_any_element()
    }

    fn report(&self, outcome: &CopyOutcome) -> AnyElement {
        let s = Theme::scaled;
        let count = |value: u64| crate::localization::count(value);
        let mut out = div()
            .flex()
            .flex_col()
            .gap(px(s(5.0)))
            .p(px(s(10.0)))
            .bg(Theme::panel_bg())
            .border_1()
            .border_color(Theme::border())
            .rounded(px(s(6.0)))
            .child(heading(verdict(outcome).1));
        for table in outcome.tables.iter().filter(|table| table.rows > 0) {
            out = out.child(dim(tr_with(
                "masked_copy.report.table_rows",
                &[
                    ("table_name", table.table.as_str()),
                    ("row_count", &count(table.rows)),
                ],
            )));
        }
        let leaks = &outcome.leaks;
        out = out.child(heading(tr("masked_copy.report.leak_heading")));
        let checked = tr_with(
            "masked_copy.report.leak_checked",
            &[
                ("original_count", &count(leaks.originals)),
                ("cell_count", &count(leaks.cells_checked)),
            ],
        );
        out = out.child(dim(checked));
        if leaks.originals == 0 {
            out =
                out.child(dim(tr("masked_copy.report.leak_nothing")).text_color(Theme::warning()));
        } else if leaks.findings.is_empty() {
            // Green only when every masked value was looked for everywhere.
            let complete = outcome.is_clean() && leaks.not_compared == 0 && leaks.whole_only == 0;
            out = out.child(
                div()
                    .when(complete, |line| line.text_color(Theme::success()))
                    .child(tr("masked_copy.report.leak_none")),
            );
        }
        for finding in &leaks.findings {
            let place = format!("{}.{}", finding.table, finding.column);
            out = out.child(
                div()
                    .text_color(Theme::error())
                    .whitespace_normal()
                    .child(tr_with(
                        "masked_copy.report.leak_found",
                        &[
                            ("column_name", place.as_str()),
                            ("cell_count", &count(finding.cells)),
                            ("origin_name", finding.origin.as_str()),
                        ],
                    )),
            );
        }
        if leaks.not_compared > 0 {
            out = out.child(dim(tr_with(
                "masked_copy.report.leak_skipped",
                &[("value_count", &count(leaks.not_compared))],
            )));
        }
        if leaks.whole_only > 0 {
            out = out.child(dim(tr_with(
                "masked_copy.report.leak_whole_only",
                &[("value_count", &count(leaks.whole_only))],
            )));
        }
        if leaks.originals > 0 {
            out = out.child(dim(tr("masked_copy.report.leak_limits")).whitespace_normal());
        }
        if !outcome.points.is_empty() {
            out = out.child(heading(tr_with(
                "masked_copy.report.points_heading",
                &[("point_count", &count(outcome.points.len() as u64))],
            )));
        }
        for point in &outcome.points {
            out = out.child(dim(crate::localization::message(point)).text_color(Theme::warning()));
        }
        if !outcome.accepted.is_empty() {
            out = out.child(heading(tr_with(
                "masked_copy.report.accepted_heading",
                &[("point_count", &count(outcome.accepted.len() as u64))],
            )));
        }
        for point in &outcome.accepted {
            out = out.child(dim(crate::localization::message(point)));
        }
        if !outcome.unreviewed.is_empty() {
            out = out.child(
                dim(tr_with(
                    "masked_copy.report.unreviewed",
                    &[("column_names", &outcome.unreviewed.join(", "))],
                ))
                .text_color(Theme::warning()),
            );
        }
        if !outcome.warnings.is_empty() {
            out = out.child(heading(tr_with(
                "masked_copy.report.warnings_heading",
                &[("warning_count", &count(outcome.warnings.len() as u64))],
            )));
        }
        for warning in &outcome.warnings {
            out =
                out.child(dim(crate::localization::message(warning)).text_color(Theme::warning()));
        }
        out.into_any_element()
    }

    /// What the second press will do. Each text gets only the names it shows.
    fn confirmation(&self) -> String {
        let connection = self
            .target
            .profile
            .as_ref()
            .map(|profile| profile.name.as_str())
            .unwrap_or_default();
        let database = self.target.database.as_deref().unwrap_or(connection);
        if self.replace_rows {
            tr_with(
                "masked_copy.copy.confirm_replace",
                &[("database_name", database)],
            )
        } else {
            tr_with(
                "masked_copy.copy.confirm_write",
                &[("database_name", database), ("connection_name", connection)],
            )
        }
    }

    fn sync_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let labels: Vec<String> = self.profiles.iter().map(profile_label).collect();
        for side in [&self.source, &self.target] {
            let profile_at = side
                .profile
                .as_ref()
                .and_then(|chosen| self.profiles.iter().position(|p| p.id == chosen.id))
                .map(IndexPath::new);
            // Before the list is read, the chosen database is all there is.
            let databases = if side.databases.is_empty() {
                side.database.iter().cloned().collect()
            } else {
                side.databases.clone()
            };
            let database_at = side
                .database
                .as_ref()
                .and_then(|chosen| databases.iter().position(|name| name == chosen))
                .map(IndexPath::new);
            side.profile_select.update(cx, |state, cx| {
                state.set_items(labels.clone(), window, cx);
                state.set_selected_index(profile_at, window, cx);
            });
            side.database_select.update(cx, |state, cx| {
                state.set_items(databases.clone(), window, cx);
                state.set_selected_index(database_at, window, cx);
            });
        }
    }
}

impl Render for MaskedCopyPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        if std::mem::take(&mut self.selects_dirty) {
            self.sync_selects(window, cx);
        }
        if self.inputs_dirty {
            self.write_inputs(window, cx);
            self.inputs_dirty = false;
        }
        let selected = Step::ALL
            .iter()
            .position(|step| *step == self.step)
            .unwrap_or_default();
        let ready = self.inspection.is_some();
        let pane = cx.entity();
        let tabs = TabBar::new("masked-copy-steps")
            .underline()
            .selected_index(selected)
            .on_click(move |at: &usize, _, app| {
                let step = Step::ALL.get(*at).copied();
                pane.update(app, |this, cx| {
                    if let Some(step) = step {
                        this.step = step;
                        this.error = None;
                        this.confirming = false;
                        cx.notify();
                    }
                });
            })
            .children(Step::ALL.iter().map(|step| {
                Tab::new()
                    .label(step.label())
                    .disabled(!ready && *step != Step::Databases)
            }));
        let page = match self.step {
            Step::Databases => self.databases_step(cx),
            Step::Rows => self.rows_step(cx),
            Step::Masks => self.masks_step(cx),
            Step::Preview => self.preview_step(cx),
            Step::Copy => self.copy_step(cx),
        };
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("masked-copy", |this: &mut Self| &mut this.frame)
            .title(tr("masked_copy.title"))
            .key_context("MaskedCopyPane")
            .track_focus(&focus_handle)
            .bare_body()
            .windowed(self.windowed)
            .on_close(|this, window, cx| this.close(window, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(s(10.0)))
                    .p(px(s(14.0)))
                    .child(tabs)
                    .when_some(self.error.clone(), |body, error| {
                        body.child(
                            div()
                                .text_color(Theme::error())
                                .whitespace_normal()
                                .child(error),
                        )
                    })
                    .when_some(
                        self.unread_text().filter(|_| self.step != Step::Copy),
                        |body, text| {
                            body.child(
                                div()
                                    .text_color(Theme::error())
                                    .whitespace_normal()
                                    .child(text),
                            )
                        },
                    )
                    .child(page),
            );
        if !self.windowed {
            dialog = dialog.detachable(|this, _, cx| this.pop_out(cx));
        }
        if let Some(busy) = &self.busy {
            dialog = dialog.leading_button(dim(busy.line.clone())).button(
                Button::new("masked-copy-stop")
                    .label(tr("masked_copy.copy.stop_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
            );
        }
        if self.plan.is_some() {
            dialog = dialog.button(
                Button::new("masked-copy-save-plan")
                    .label(tr("masked_copy.databases.save_plan_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.save_plan(cx))),
            );
        }
        if self.step == Step::Copy {
            let blocked = self.busy.is_some() || self.refusal(cx).is_some();
            let button = Button::new("masked-copy-start").disabled(blocked);
            let button = if self.confirming && self.replace_rows {
                button.danger().label(tr("masked_copy.copy.confirm_button"))
            } else if self.confirming {
                button.primary().label(tr("masked_copy.copy.write_button"))
            } else {
                button.primary().label(tr("masked_copy.copy.copy_button"))
            };
            dialog = dialog.button(button.on_click(cx.listener(|this, _, _, cx| this.copy(cx))));
        }
        dialog.build(self, window, cx)
    }
}

/// How a copy ended, for the audit log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopyEnd {
    Kept,
    /// The leak check took it back.
    Undone,
    Cancelled,
    NotKnown,
    Failed,
}

impl CopyEnd {
    /// `done`: whether the copy was kept, or why there is none.
    fn of(done: Result<bool, &sqlly_core::StudioError>) -> Self {
        match done {
            Ok(true) => Self::Kept,
            Ok(false) => Self::Undone,
            Err(sqlly_core::StudioError::QueryCancelled) => Self::Cancelled,
            Err(error)
                if error.message().key() == Some("services.masked_copy.errors.commit_unknown") =>
            {
                Self::NotKnown
            }
            Err(_) => Self::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<MaskedCopyPane>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let mut context = crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer);
        context.profile.database = Some("Shop".to_string());
        let router = ServiceRouter::new(context.services.clone());
        let (view, cx) =
            cx.add_window_view(|window, cx| MaskedCopyPane::new(context, router, window, cx));
        cx.run_until_parked();
        (view, cx)
    }

    #[test]
    fn the_log_tells_how_a_copy_ended() {
        use sqlly_core::{DisplayMessage, StudioError};
        let unsure = StudioError::QueryExecutionMessage(DisplayMessage::new(
            "services.masked_copy.errors.commit_unknown",
            "not known",
        ));
        for (done, end) in [
            (Ok(true), CopyEnd::Kept),
            (Ok(false), CopyEnd::Undone),
            (Err(StudioError::QueryCancelled), CopyEnd::Cancelled),
            (Err(unsure), CopyEnd::NotKnown),
            (
                Err(StudioError::QueryExecution("x".into())),
                CopyEnd::Failed,
            ),
        ] {
            assert_eq!(
                CopyEnd::of(done.as_ref().map(|kept| *kept)),
                end,
                "{done:?}"
            );
        }
    }

    #[test]
    fn a_target_is_refused_for_what_it_or_its_client_says() {
        let folder = tempfile::tempdir().expect("folder");
        let store = ConnectionStore::from_path(folder.path().join("connections.json"));
        let safety = |rollback, reading, production| crate::connection::SafetyFeatures {
            use_outer_transaction_rollback_scope: rollback,
            only_allow_select: reading,
            is_production: production,
            ..Default::default()
        };
        for (name, safety) in [
            ("undone", safety(true, false, false)),
            ("look", safety(false, true, false)),
            ("live", safety(false, false, true)),
            ("free", safety(false, false, false)),
        ] {
            store.upsert_client(crate::connection::ClientEntity {
                id: uuid::Uuid::new_v4(),
                name: name.into(),
                color_hex: None,
                image_path: None,
                safety,
            });
        }
        store.upsert_client(crate::connection::ClientEntity {
            id: uuid::Uuid::new_v4(),
            name: "approved".into(),
            color_hex: None,
            image_path: None,
            safety: crate::connection::SafetyFeatures {
                require_approved_changes: true,
                ..Default::default()
            },
        });
        let mut target =
            crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer).profile;
        let refused = |target: &ConnectionProfile| target_refusal(target.clone(), &store);
        for (client, key) in [
            ("undone", Some("rollback_target")),
            ("look", Some("read_only_target")),
            ("live", Some("production_target")),
            ("approved", Some("approved_target")),
            ("free", None),
        ] {
            target.client = Some(client.into());
            let wanted = key.map(|key| {
                tr_with(
                    &format!("services.masked_copy.errors.{key}"),
                    &[("profile_name", &target.name)],
                )
            });
            assert_eq!(refused(&target), wanted, "{client}");
        }
        target.auto_wrap_rollback = true;
        assert!(refused(&target).is_some());
    }

    /// Protecting a connection counts for a pane that is open already.
    #[gpui::test]
    fn an_open_pane_follows_the_settings_of_its_target(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx);
        let store = ConnectionStore::global();
        let mut saved =
            crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer).profile;
        saved.id = sqlly_core::ConnectionId::new();
        store.add(saved.clone());
        let id = saved.id.0;
        view.update(cx, |pane, _| {
            pane.target.profile = Some(saved.clone());
            pane.target.database = Some("shop_dev".into());
        });
        let refused = |cx: &mut gpui::VisualTestContext| {
            let target = view.read_with(cx, |pane, _| pane.target.chosen())?;
            assert_eq!(target.database.as_deref(), Some("shop_dev"));
            target_refusal(target, store)
        };
        assert_eq!(refused(cx), None);
        type Set = fn(&mut ConnectionProfile);
        let settings: [(Set, &str); 4] = [
            (|p| p.require_approved_changes = true, "approved_target"),
            (|p| p.block_all_but_select = true, "read_only_target"),
            (|p| p.production_override = Some(true), "production_target"),
            (|p| p.auto_wrap_rollback = true, "rollback_target"),
        ];
        for (set, key) in settings {
            let mut now = saved.clone();
            set(&mut now);
            store.update(id, now);
            let wanted = tr_with(
                &format!("services.masked_copy.errors.{key}"),
                &[("profile_name", &saved.name)],
            );
            assert_eq!(refused(cx), Some(wanted), "{key}");
        }
        store.update(id, saved.clone());
        assert_eq!(refused(cx), None);
        store.remove(id);
        view.read_with(cx, |pane, _| {
            assert!(pane.target.chosen().is_none() && pane.target.gone());
        });
    }

    /// A connected source keeps its token and its tunnel. A connection that
    /// leads elsewhere by now counts as gone.
    #[gpui::test]
    fn a_connected_source_keeps_its_token_and_its_tunnel(cx: &mut gpui::TestAppContext) {
        use sqlly_core::{ProxyHop, ProxyKind, TransportChain};
        let (view, cx) = open(cx);
        let store = ConnectionStore::global();
        let mut tunnel = sqlly_core::TunnelProfile {
            id: uuid::Uuid::new_v4(),
            name: "bastion".into(),
            chain: TransportChain {
                proxy: Some(ProxyHop {
                    kind: ProxyKind::Socks5,
                    host: "bastion.example.com".into(),
                    port: 1080,
                    username: None,
                    password: None,
                }),
                ..Default::default()
            },
        };
        store.upsert_tunnel_profile(tunnel.clone());
        let mut saved =
            crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer).profile;
        saved.id = sqlly_core::ConnectionId::new();
        saved.tunnel_profile = Some(tunnel.id);
        store.add(saved.clone());
        let mut connected = saved.clone();
        ConnectionStore::resolve_tunnel_profile(&mut connected).unwrap();
        connected.runtime_entra_access_token = Some("token".into());
        let mut protected = saved.clone();
        protected.require_approved_changes = true;
        store.update(saved.id.0, protected);
        view.update(cx, |pane, cx| {
            pane.source.profile = Some(connected.clone());
            let source = pane.source.chosen().expect("the source");
            assert_eq!(source.runtime_entra_access_token.as_deref(), Some("token"));
            assert_eq!(source.inline_transport(), tunnel.chain);
            assert!(source.require_approved_changes);

            type Move = fn(&mut ConnectionProfile);
            for (what, to) in [
                ("server", (|p| p.server = "other".into()) as Move),
                ("port", |p| p.port += 1),
                ("engine", |p| p.database_type = DatabaseType::Postgres),
                ("no tunnel", |p| p.tunnel_profile = None),
                ("another tunnel", |p| {
                    p.tunnel_profile = Some(uuid::Uuid::new_v4())
                }),
            ] {
                let mut moved = saved.clone();
                to(&mut moved);
                store.update(saved.id.0, moved);
                assert!(pane.source.gone(), "{what}");
                pane.confirming = true;
                pane.copy(cx);
                assert!(!pane.confirming, "{what}");
                assert_eq!(pane.refusal(cx), Some(tr("masked_copy.copy.source_gone")));
                pane.read_source(cx);
                assert!(pane.busy.is_none());
                assert_eq!(pane.error.take(), Some(tr("masked_copy.copy.source_gone")));
            }
            store.update(saved.id.0, saved.clone());
            assert!(!pane.source.gone());
            // The same tunnel by name, leading through another host.
            tunnel.chain.proxy.as_mut().unwrap().host = "elsewhere.example.com".into();
            store.upsert_tunnel_profile(tunnel.clone());
            assert!(pane.source.gone());
        });
        store.remove(saved.id.0);
        store.remove_tunnel_profile(tunnel.id);
    }

    /// A saved tunnel is edited under its name, so what was picked and
    /// confirmed is compared by the hops, not by the name.
    #[gpui::test]
    fn a_picked_target_whose_tunnel_was_edited_is_gone(cx: &mut gpui::TestAppContext) {
        use sqlly_core::{ProxyHop, ProxyKind, TransportChain};
        let (view, cx) = open(cx);
        let store = ConnectionStore::global();
        let mut tunnel = sqlly_core::TunnelProfile {
            id: uuid::Uuid::new_v4(),
            name: "bastion".into(),
            chain: TransportChain {
                proxy: Some(ProxyHop {
                    kind: ProxyKind::Socks5,
                    host: "127.0.0.1".into(),
                    port: 1,
                    username: None,
                    password: None,
                }),
                ..Default::default()
            },
        };
        store.upsert_tunnel_profile(tunnel.clone());
        let mut saved =
            crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer).profile;
        saved.id = sqlly_core::ConnectionId::new();
        saved.tunnel_profile = Some(tunnel.id);
        store.add(saved.clone());
        // What choosing it in the list sends.
        let pick = |cx: &mut gpui::VisualTestContext| {
            let label = profile_label(&saved);
            let list = view.read_with(cx, |pane, _| pane.target.profile_select.clone());
            list.update(cx, |_, cx| cx.emit(SelectEvent::Confirm(Some(label))));
        };
        view.update(cx, |pane, _| pane.profiles.push(saved.clone()));
        pick(cx);
        view.update(cx, |pane, cx| {
            pane.busy = None;
            pane.target.database = Some("shop_dev".into());
            assert!(!pane.target.gone());
            assert!(!pane.confirmed(), "the first press only asks");
            tunnel.chain.proxy.as_mut().unwrap().host = "localhost".into();
            store.upsert_tunnel_profile(tunnel.clone());
            assert!(pane.target.gone() && pane.target.chosen().is_none());
            pane.copy(cx);
            assert!(!pane.confirming && pane.busy.is_none());
        });
        // Choosing it again is a new decision.
        pick(cx);
        view.update(cx, |pane, _| {
            pane.target.database = Some("shop_dev".into());
            assert!(!pane.target.gone());
            assert!(!pane.confirmed(), "the new way is confirmed anew");
        });
        store.remove(saved.id.0);
        store.remove_tunnel_profile(tunnel.id);
    }

    #[gpui::test]
    fn every_write_to_a_database_takes_a_second_press(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx);
        view.update(cx, |pane, _| {
            for replace_rows in [false, true] {
                pane.replace_rows = replace_rows;
                assert!(!pane.confirmed(), "the first press only asks");
                assert!(pane.confirmed());
                assert!(!pane.confirmed(), "each copy asks again");
                pane.changed_database(Which::Target);
                assert!(!pane.confirmed(), "another target asks again");
                pane.confirming = false;
            }
            pane.to_script = true;
            assert!(pane.confirmed());
        });
    }

    #[gpui::test]
    fn a_target_reached_another_way_asks_again(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx);
        view.update(cx, |pane, _| {
            let mut target =
                crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer).profile;
            target.transport.proxy = Some(sqlly_core::ProxyHop {
                kind: sqlly_core::ProxyKind::Socks5,
                host: "one.example.com".into(),
                port: 1080,
                username: None,
                password: None,
            });
            pane.target.profile = Some(target);
            pane.confirming = false;
            pane.confirming_way = None;
            pane.to_script = false;
            assert!(!pane.confirmed(), "the first press only asks");
            let hops = &mut pane.target.profile.as_mut().unwrap().transport;
            hops.proxy.as_mut().unwrap().host = "two.example.com".into();
            assert!(!pane.confirmed(), "the tunnel leads elsewhere now");
            assert!(pane.confirmed());
        });
    }

    #[gpui::test]
    fn the_first_press_says_what_the_second_one_does(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx);
        view.update(cx, |pane, _| {
            pane.target.database = Some("shop_dev".into());
            for (replace_rows, key) in [
                (false, "masked_copy.copy.confirm_write"),
                (true, "masked_copy.copy.confirm_replace"),
            ] {
                pane.replace_rows = replace_rows;
                let said = pane.confirmation();
                assert!(said.contains("shop_dev") && !said.contains(key), "{said}");
            }
        });
    }

    #[test]
    fn numbers_are_read_as_people_type_them() {
        for (number, text, value) in [
            (NumberBox::Limit, "1,000", Some(1000.0)),
            (NumberBox::Limit, " 250 ", Some(250.0)),
            (NumberBox::Limit, "lots", None),
            (NumberBox::Limit, "0", None),
            (NumberBox::Percent, "5%", Some(5.0)),
            (NumberBox::Percent, "2.5 %", Some(2.5)),
            (NumberBox::Percent, "five", None),
            (NumberBox::Days, "180", Some(180.0)),
            (NumberBox::Days, "180 days", None),
            (NumberBox::MaxRows, "2 000 000", Some(2e6)),
            (NumberBox::MaxRows, "1e6", None),
        ] {
            assert_eq!(number.read(text), value.map(Some), "{number:?} {text}");
        }
        assert_eq!(NumberBox::Limit.read("  "), Some(None));
    }

    #[gpui::test]
    fn a_number_nobody_can_read_stops_the_copy(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx);
        let set = |pane: &Entity<MaskedCopyPane>,
                   input: fn(&Inputs) -> &Entity<InputState>,
                   text: &str,
                   cx: &mut gpui::VisualTestContext| {
            let text = text.to_string();
            cx.update(|window, cx| {
                let input = input(&pane.read(cx).inputs).clone();
                input.update(cx, |state, cx| state.set_value(text, window, cx));
                pane.update(cx, |pane, cx| pane.read_inputs(cx));
            });
        };
        view.update(cx, |pane, cx| {
            let mut plan = CopyPlan::new(CopyEngine::SqlServer);
            for (name, rows) in [("a", RowMode::Start), ("b", RowMode::Start)] {
                let planned = plan.tables.entry(name.into()).or_default();
                planned.rows = rows;
                planned.limit = Some(500);
            }
            pane.plan = Some(plan);
            pane.select_table(Some("a".into()), cx);
        });
        cx.run_until_parked();
        let limit = |pane: &MaskedCopyPane| pane.plan.as_ref().expect("plan").tables["a"].limit;
        set(&view, |inputs| &inputs.limit, "1,000", cx);
        view.read_with(cx, |pane, _| {
            assert_eq!((limit(pane), pane.unread_text()), (Some(1000), None));
        });
        set(&view, |inputs| &inputs.limit, "about 50", cx);
        // Another table and back: the box still says what was typed.
        for table in ["b", "a"] {
            view.update(cx, |pane, cx| pane.select_table(Some(table.into()), cx));
            cx.run_until_parked();
        }
        view.read_with(cx, |pane, cx| {
            assert_eq!(limit(pane), Some(1000), "never no limit");
            assert!(pane.unread_text().expect("said so").contains("about 50"));
            assert_eq!(pane.inputs.limit.read(cx).value().as_ref(), "about 50");
        });
        set(&view, |inputs| &inputs.limit, "50", cx);
        view.read_with(cx, |pane, _| {
            assert_eq!((limit(pane), pane.unread_text()), (Some(50), None));
        });
    }

    #[test]
    fn a_kept_copy_with_leaks_is_not_a_success() {
        let mut outcome = CopyOutcome {
            tables: Vec::new(),
            rows: 3,
            warnings: Vec::new(),
            leaks: masked_copy::LeakReport::default(),
            kept: true,
            script: None,
            elapsed: std::time::Duration::ZERO,
            fields: Vec::new(),
            definitions: 0,
            points: Vec::new(),
            unreviewed: Vec::new(),
            acceptable: Vec::new(),
            accepted: Vec::new(),
            gaps: 0,
        };
        assert!(matches!(verdict(&outcome).0, StatusLevel::Success));
        // Nothing found is not the same as nothing left to look at.
        for change in [
            |outcome: &mut CopyOutcome| outcome.definitions = 1,
            |outcome: &mut CopyOutcome| outcome.gaps = 1,
            |outcome: &mut CopyOutcome| outcome.unreviewed.push("notes.body".into()),
            |outcome: &mut CopyOutcome| {
                outcome.points.push(sqlly_core::DisplayMessage::raw("look"))
            },
            |outcome: &mut CopyOutcome| outcome.fields.push(masked_copy::FieldNames::default()),
        ] {
            let mut unsure = outcome.clone();
            change(&mut unsure);
            assert!(matches!(verdict(&unsure).0, StatusLevel::Warning));
        }
        outcome.leaks.findings.push(masked_copy::LeakFinding {
            table: "notes".into(),
            column: "body".into(),
            origin: "people.email".into(),
            cells: 1,
            inside: true,
        });
        assert!(matches!(verdict(&outcome).0, StatusLevel::Warning));
        outcome.kept = false;
        assert!(matches!(verdict(&outcome).0, StatusLevel::Error));
    }

    #[gpui::test]
    fn saving_a_plan_keeps_what_somebody_accepted(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("plan.toml");
        let accepted = vec![masked_copy::AcceptedPoint {
            object: "TABLE [dbo].[people]".into(),
            part: "DEFAULT".into(),
            text: "0011".into(),
        }];
        let (view, cx) = open(cx);
        view.update(cx, |pane, cx| {
            let mut plan = CopyPlan::new(CopyEngine::SqlServer);
            plan.accepted = accepted.clone();
            pane.plan = Some(plan);
            pane.save_plan(cx);
        });
        let chosen = path.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        assert_eq!(CopyPlan::load(&path).expect("saved").accepted, accepted);
    }

    #[gpui::test]
    fn field_names_are_approved_one_by_one_and_a_run_adds_more(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx);
        let names = |names: &[(&str, u64)]| masked_copy::FieldNames {
            table: "a".into(),
            column: "prefs".into(),
            names: names
                .iter()
                .map(|(name, n)| (name.to_string(), *n))
                .collect(),
            distinct: names.len() as u64,
        };
        view.update(cx, |pane, cx| {
            let mut plan = CopyPlan::new(CopyEngine::SqlServer);
            plan.tables
                .entry("a".into())
                .or_default()
                .columns
                .insert("prefs".into(), ColumnRule::new(MaskKind::Json));
            pane.plan = Some(plan);
            pane.select_table(Some("a".into()), cx);
            pane.found_fields(vec![names(&[("theme", 9)])]);
            pane.edit_rule("prefs", cx, |rule| rule.fields.push("theme".into()));
            pane.found_fields(vec![names(&[("mlopez", 2)])]);
            let rule = &pane.plan.as_ref().expect("plan").tables["a"].columns["prefs"];
            assert_eq!(rule.fields, ["theme"]);
            // The approved name is still there to be taken back.
            let listed = &pane.fields[&("a".to_string(), "prefs".to_string())];
            assert_eq!(listed.names, [("mlopez".into(), 2), ("theme".into(), 9)]);
            assert_eq!(listed.distinct, 2);
        });
    }

    #[gpui::test]
    fn opening_the_tool_does_not_connect(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open(cx);
        view.read_with(cx, |pane, _| {
            assert_eq!(pane.source.database.as_deref(), Some("Shop"));
            assert!(pane.target.profile.is_none());
            assert_eq!((pane.source.generation, pane.target.generation), (0, 0));
            assert!(pane.busy.is_none() && pane.error.is_none());
        });
    }

    #[test]
    fn lists_ignore_blanks() {
        assert_eq!(split_list(" a, ,b,"), ["a", "b"]);
        assert_eq!(filled("  "), None);
    }

    #[test]
    fn every_mask_step_and_row_mode_has_its_own_label() {
        let mut labels: Vec<String> = MaskKind::ALL.into_iter().map(mask_label).collect();
        labels.sort();
        labels.dedup();
        assert_eq!(labels.len(), MaskKind::ALL.len());
        assert!(labels.iter().all(|label| !label.contains("masked_copy.")));
        for step in Step::ALL {
            assert!(!step.label().contains("masked_copy."));
        }
    }

    #[test]
    fn a_reference_can_only_follow_or_be_null() {
        use sqlly_services::masked_copy::{Column, Relationship, Table, TypeClass};
        let parent = TableId::new("", "customers");
        let child = TableId::new("", "orders");
        let table = |id: &TableId, columns: Vec<Column>| Table {
            id: id.clone(),
            key: vec!["id".into()],
            columns,
            ..Table::default()
        };
        let schema = DatabaseSchema {
            engine: CopyEngine::Sqlite,
            functions: Default::default(),
            unknowns: Default::default(),
            login: Default::default(),
            tables: [
                table(
                    &parent,
                    vec![Column::new("id", "integer", TypeClass::Integer)],
                ),
                table(
                    &child,
                    vec![
                        Column::new("id", "integer", TypeClass::Integer),
                        Column::new("customer_id", "integer", TypeClass::Integer),
                    ],
                ),
            ]
            .into_iter()
            .map(|table| (table.id.clone(), table))
            .collect(),
            relationships: vec![Relationship {
                name: String::new(),
                child: child.clone(),
                child_columns: vec!["customer_id".into()],
                parent: parent.clone(),
                parent_columns: vec!["id".into()],
                enforced: true,
                condition: None,
                deferrable: false,
                deferred: false,
                enabled: true,
                trusted: true,
                restrict: false,
            }],
        };
        let plan = CopyPlan::new(CopyEngine::Sqlite);
        assert_eq!(
            offered_masks(&plan, &schema, &child, "customer_id"),
            [MaskKind::Follow, MaskKind::Null]
        );
        let masks = offered_masks(&plan, &schema, &parent, "id");
        assert!(masks.contains(&MaskKind::Format) && !masks.contains(&MaskKind::Email));
    }
}

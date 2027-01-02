//! Prove Migration: match the tables of two databases, correct the matches,
//! compare all rows and save the report.
//!
//! Desktop only. The work is `sqlly_services::datacompare::proof`; this pane
//! edits its plan and shows its report.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{
    AnyElement, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::IndexPath;
use gpui_component::Selectable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use sqlly_services::datacompare::proof::checkpoint::{Checkpoint, Existing, Header};
use sqlly_services::datacompare::proof::doubt::{self, Acceptance, Doubt, DoubtAbout};
use sqlly_services::datacompare::proof::edit;
use sqlly_services::datacompare::proof::plan::{Endpoint, Plan, TableName};
use sqlly_services::datacompare::proof::reader::{ReadError, Side, SideCatalog};
use sqlly_services::datacompare::proof::render;
use sqlly_services::datacompare::proof::report::{
    Example, Report, Shown, SideName, StructureStatus, TableReport, Verdict,
};
use sqlly_services::datacompare::proof::rules::{
    BooleanWords, Digits, LargeObjects, Rounding, UuidByteOrder, pair_rule,
};
use sqlly_services::datacompare::proof::run::{self, Progress};
use sqlly_services::datacompare::proof::words::{few_files_warning, grouped};
use tokio_util::sync::CancellationToken;

use crate::app::StatusLevel;
use crate::connection::ConnectionStore;
use crate::dialog::{Dialog, DialogFrame};
use crate::service_router::ServiceRouter;
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

const ROW_HEIGHT: f32 = 40.0;
const LIST_WIDTH: f32 = 400.0;
/// Differences drawn in the detail pane; the saved report holds them all.
const EXAMPLES_SHOWN: usize = 50;
const MAX_PROFILES: usize = 200;

type Choice = SelectState<SearchableVec<String>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    Source,
    Target,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Choosing the two databases.
    Choose,
    /// Reading both catalogs.
    Matching,
    /// Reviewing the plan.
    Plan,
    Running,
    Done,
}

/// What the detail pane shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shows {
    Rules,
    Pair(usize),
    SourceOnly(usize),
    TargetOnly(usize),
    /// A table of the running or finished check.
    Result(usize),
    Structure,
}

struct Pick {
    profile: Option<ConnectionProfile>,
    databases: Vec<String>,
    database: Option<String>,
    loading: bool,
    generation: u64,
    profile_select: Entity<Choice>,
    database_select: Entity<Choice>,
}

/// What is known about a table while the check runs.
#[derive(Clone, Default)]
struct Live {
    counted: Option<(u64, u64)>,
    rows: u64,
    /// Rows of a second reading, and how many it will read.
    again: Option<(u64, u64)>,
    started: bool,
    report: Option<TableReport>,
}

/// The two ends as opened for the current plan.
#[derive(Clone)]
struct Ends {
    source: Side,
    target: Side,
    source_catalog: Arc<SideCatalog>,
    target_catalog: Arc<SideCatalog>,
    /// The schemas they were read in; none is every one.
    schemas: (Vec<String>, Vec<String>),
}

/// A choice in the rules form and where it goes in the plan.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rule {
    Numbers,
    Times,
    Words,
    Uuid,
    Parallel,
    Speed,
}

const RULES: [Rule; 6] = [
    Rule::Numbers,
    Rule::Times,
    Rule::Words,
    Rule::Uuid,
    Rule::Parallel,
    Rule::Speed,
];
const PARALLEL: [usize; 5] = [1, 2, 4, 8, 16];
const SPEEDS: [u64; 6] = [0, 1_000, 5_000, 20_000, 50_000, 100_000];
const WORDS: [(&str, &str); 5] = [
    ("Y", "N"),
    ("T", "F"),
    ("1", "0"),
    ("YES", "NO"),
    ("TRUE", "FALSE"),
];
const UUID_ORDERS: [UuidByteOrder; 3] = [
    UuidByteOrder::Standard,
    UuidByteOrder::SqlServer,
    UuidByteOrder::MysqlSwapped,
];

/// Exact, then rounded, then cut.
fn digit_choices(rule: Rule) -> Vec<Option<Digits>> {
    let digits: &[u8] = if rule == Rule::Times {
        &[6, 3, 0]
    } else {
        &[10, 8, 6, 4, 3, 2, 1, 0]
    };
    let with = |mode| {
        digits
            .iter()
            .map(move |d| Some(Digits { digits: *d, mode }))
    };
    std::iter::once(None)
        .chain(with(Rounding::Round))
        .chain(with(Rounding::Truncate))
        .collect()
}

fn digit_label(choice: Option<Digits>) -> String {
    match choice {
        None => crate::localization::text("results.migration_check.exact"),
        Some(Digits {
            digits,
            mode: Rounding::Round,
        }) => crate::localization::format(
            "results.migration_check.round_to",
            &[("digit_count", digits)],
        ),
        Some(Digits { digits, .. }) => crate::localization::format(
            "results.migration_check.cut_to",
            &[("digit_count", digits)],
        ),
    }
}

impl Rule {
    fn labels(self) -> Vec<String> {
        match self {
            Self::Numbers | Self::Times => {
                digit_choices(self).into_iter().map(digit_label).collect()
            }
            Self::Words => std::iter::once(crate::localization::text(
                "results.migration_check.words_none",
            ))
            .chain(WORDS.iter().map(|(yes, no)| format!("{yes} / {no}")))
            .collect(),
            Self::Uuid => vec![
                crate::localization::text("results.migration_check.uuid_standard"),
                crate::localization::text("results.migration_check.uuid_sql_server"),
                crate::localization::text("results.migration_check.uuid_mysql"),
            ],
            Self::Parallel => PARALLEL.iter().map(ToString::to_string).collect(),
            Self::Speed => SPEEDS
                .iter()
                .map(|speed| match speed {
                    0 => crate::localization::text("results.migration_check.speed_unlimited"),
                    n => grouped(*n),
                })
                .collect(),
        }
    }

    /// Which choice the plan holds; `None` when a plan file set another value.
    fn position(self, plan: &Plan) -> Option<usize> {
        let t = &plan.tolerances;
        match self {
            Self::Numbers => digit_choices(self)
                .iter()
                .position(|c| *c == t.number_scale),
            Self::Times => digit_choices(self)
                .iter()
                .position(|c| *c == t.time_precision),
            Self::Words => match &t.boolean_words {
                None => Some(0),
                Some(words) => WORDS
                    .iter()
                    .position(|(yes, no)| words.yes == *yes && words.no == *no)
                    .map(|at| at + 1),
            },
            Self::Uuid => UUID_ORDERS.iter().position(|o| *o == t.uuid_byte_order),
            Self::Parallel => PARALLEL
                .iter()
                .position(|n| *n == plan.limits.parallel_tables),
            Self::Speed => SPEEDS
                .iter()
                .position(|n| *n == plan.limits.rows_per_second),
        }
    }

    fn apply(self, plan: &mut Plan, at: usize) {
        let t = &mut plan.tolerances;
        match self {
            Self::Numbers => t.number_scale = digit_choices(self).get(at).copied().flatten(),
            Self::Times => t.time_precision = digit_choices(self).get(at).copied().flatten(),
            Self::Words => {
                t.boolean_words = at
                    .checked_sub(1)
                    .and_then(|i| WORDS.get(i))
                    .map(|(yes, no)| BooleanWords {
                        yes: (*yes).to_string(),
                        no: (*no).to_string(),
                    });
            }
            Self::Uuid => t.uuid_byte_order = UUID_ORDERS.get(at).copied().unwrap_or_default(),
            Self::Parallel => {
                plan.limits.parallel_tables = PARALLEL.get(at).copied().unwrap_or(2);
            }
            Self::Speed => plan.limits.rows_per_second = SPEEDS.get(at).copied().unwrap_or(0),
        }
    }

    fn label(self) -> String {
        match self {
            Self::Numbers => crate::localization::text("results.migration_check.rule_numbers"),
            Self::Times => crate::localization::text("results.migration_check.rule_times"),
            Self::Words => crate::localization::text("results.migration_check.rule_words"),
            Self::Uuid => crate::localization::text("results.migration_check.rule_uuid"),
            Self::Parallel => crate::localization::text("results.migration_check.rule_parallel"),
            Self::Speed => crate::localization::text("results.migration_check.rule_speed"),
        }
    }
}

#[derive(Clone, Copy)]
enum SaveAs {
    Page,
    Json,
    Csv,
}

pub struct MigrationCheckPane {
    router: ServiceRouter,
    profiles: Vec<ConnectionProfile>,
    source: Pick,
    target: Pick,
    picks_dirty: bool,
    stage: Stage,
    plan: Option<Plan>,
    ends: Option<Ends>,
    shows: Shows,
    rule_selects: Vec<Entity<Choice>>,
    zone_input: Entity<InputState>,
    /// Editors of the selected table: its partner, then one per source column.
    partner_select: Entity<Choice>,
    column_selects: Vec<(String, Entity<Choice>)>,
    /// The plan changed under the rule or table editors.
    editors_dirty: bool,
    editor_subscriptions: Vec<Subscription>,
    filter: Option<Verdict>,
    live: Vec<Live>,
    report: Option<Report>,
    /// An interrupted run of this very plan is on disk.
    unfinished: Option<PathBuf>,
    /// A plan read from a file, waiting for Match Tables.
    opened: Option<Plan>,
    error: Option<String>,
    cancel: CancellationToken,
    generation: u64,
    frame: DialogFrame,
    /// Popped out into its own OS window.
    windowed: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolDialogEvent> for MigrationCheckPane {}

pub(crate) fn profile_label(profile: &ConnectionProfile) -> String {
    let id = profile.id.0.to_string();
    format!(
        "{} · {} · {} · {}",
        profile.name,
        profile.database_type.display_name(),
        profile.server,
        &id[..8]
    )
}

/// How the check ended, in one line.
fn headline(report: &Report) -> String {
    crate::localization::message(report.outcome.message())
}

/// The schemas a side was read in, those without a name aside.
fn schemas_seen(catalog: &SideCatalog) -> Vec<String> {
    let names = catalog.catalog.tables.iter().map(|t| &t.name.schema);
    let unread = catalog.unread.iter().map(|l| &l.table.schema);
    let seen: std::collections::BTreeSet<&String> = names
        .chain(unread)
        .filter(|name| !name.is_empty())
        .collect();
    seen.into_iter().cloned().collect()
}

pub(crate) fn database_list_sql(database_type: DatabaseType) -> Option<&'static str> {
    match database_type.connection_kind() {
        ConnectionKind::Tds => {
            Some("SELECT name FROM sys.databases WHERE state = 0 AND database_id > 4 ORDER BY name")
        }
        ConnectionKind::PostgresWire => Some(
            "SELECT datname FROM pg_database WHERE datallowconn AND NOT datistemplate ORDER BY datname",
        ),
        ConnectionKind::MySqlWire => Some(
            "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN ('information_schema','mysql','performance_schema','sys') ORDER BY schema_name",
        ),
        _ => None,
    }
}

/// Where the progress of a plan's run is kept until it finishes.
fn progress_path(plan: &Plan) -> Option<PathBuf> {
    let base = if cfg!(test) {
        std::env::temp_dir().join(format!("sqlly-migration-check-{}", std::process::id()))
    } else {
        dirs::data_dir()?.join("SQLLY").join("migration-checks")
    };
    Some(base.join(format!("{}.progress", plan.fingerprint())))
}

fn verdict_color(verdict: Verdict) -> gpui::Hsla {
    match verdict {
        Verdict::Matched => Theme::success(),
        Verdict::Different => Theme::error(),
        Verdict::NotComparable | Verdict::NotChecked => Theme::warning(),
    }
}

fn shown_text(value: &Shown) -> String {
    match &value.text {
        None => "NULL".to_string(),
        Some(text) if value.shortened => format!("{text}…"),
        Some(text) => text.clone(),
    }
}

fn read_error(error: ReadError) -> String {
    match error {
        ReadError::Incomplete(what) => crate::localization::message(what.message()),
        other => other.to_string(),
    }
}

pub(crate) fn small(text: impl Into<gpui::SharedString>) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.84)))
        .text_color(Theme::text_dim())
        .child(text.into())
}

pub(crate) fn heading(text: String) -> gpui::Div {
    div()
        .pt(px(Theme::scaled(6.0)))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text)
}

pub(crate) fn form_row(label: String, control: impl IntoElement) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(s(8.0)))
        .child(
            div()
                .w(px(s(190.0)))
                .flex_shrink_0()
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size_ratio(0.84)))
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(control))
}

impl MigrationCheckPane {
    pub fn new(
        context: ToolDialogContext,
        router: ServiceRouter,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let profiles = ConnectionStore::global()
            .list()
            .into_iter()
            .filter(|profile| {
                crate::capabilities::admin_tool(
                    profile.database_type,
                    crate::capabilities::AdminTool::MigrationCheck,
                )
                .is_available()
            })
            .take(MAX_PROFILES)
            .collect();
        Self::with_profiles(context, router, profiles, window, cx)
    }

    fn with_profiles(
        context: ToolDialogContext,
        router: ServiceRouter,
        mut profiles: Vec<ConnectionProfile>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        if !profiles.iter().any(|p| p.id == context.profile.id) {
            profiles.push(context.profile.clone());
        }
        profiles.sort_by_key(profile_label);
        let source_profile = profiles
            .iter()
            .find(|p| p.id == context.profile.id)
            .cloned();
        let mut subscriptions = Vec::new();
        let source = Self::new_pick(End::Source, source_profile, window, cx, &mut subscriptions);
        let target = Self::new_pick(End::Target, None, window, cx, &mut subscriptions);
        let rule_selects = RULES
            .into_iter()
            .map(|rule| {
                let select = cx.new(|cx| {
                    SelectState::new(SearchableVec::new(rule.labels()), None, window, cx)
                });
                subscriptions.push(cx.subscribe_in(
                    &select,
                    window,
                    move |this, select, _: &SelectEvent<SearchableVec<String>>, _window, cx| {
                        let at = select.read(cx).selected_index(cx).map(|ix| ix.row);
                        if let (Some(at), Some(plan)) = (at, this.plan.as_mut()) {
                            rule.apply(plan, at);
                            this.plan_changed(cx);
                        }
                    },
                ));
                select
            })
            .collect();
        let zone_input = cx.new(|cx| {
            // A time zone name, the same in every language.
            InputState::new(window, cx).placeholder("Europe/Berlin")
        });
        subscriptions.push(cx.subscribe_in(
            &zone_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                let zone = input.read(cx).value().trim().to_string();
                if let Some(plan) = this.plan.as_mut() {
                    plan.tolerances.assume_time_zone = (!zone.is_empty()).then_some(zone);
                    this.plan_changed(cx);
                }
            },
        ));
        let partner_select = Self::new_choice(window, cx);
        subscriptions.push(cx.subscribe_in(
            &partner_select,
            window,
            |this, _, event: &SelectEvent<SearchableVec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(label)) = event else {
                    return;
                };
                this.choose_partner(label, cx);
            },
        ));

        let mut this = Self {
            router,
            profiles,
            source,
            target,
            picks_dirty: true,
            stage: Stage::Choose,
            plan: None,
            ends: None,
            shows: Shows::Rules,
            rule_selects,
            zone_input,
            partner_select,
            column_selects: Vec::new(),
            editors_dirty: false,
            editor_subscriptions: Vec::new(),
            filter: None,
            live: Vec::new(),
            report: None,
            unfinished: None,
            opened: None,
            error: None,
            cancel: CancellationToken::new(),
            generation: 0,
            frame: DialogFrame::new(Theme::scaled(1100.0), Theme::scaled(700.0)),
            windowed: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.reset_databases(End::Source);
        this
    }

    fn new_choice(window: &mut Window, cx: &mut gpui::Context<Self>) -> Entity<Choice> {
        cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::<String>::new()), None, window, cx)
                .searchable(true)
        })
    }

    fn new_pick(
        end: End,
        profile: Option<ConnectionProfile>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Pick {
        let profile_select = Self::new_choice(window, cx);
        let database_select = Self::new_choice(window, cx);
        subscriptions.push(cx.subscribe_in(
            &profile_select,
            window,
            move |this, _, event: &SelectEvent<SearchableVec<String>>, _window, cx| {
                let SelectEvent::Confirm(value) = event;
                let profile = value.as_ref().and_then(|label| {
                    this.profiles
                        .iter()
                        .find(|profile| profile_label(profile) == *label)
                });
                this.choose_profile(end, profile.cloned(), cx);
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &database_select,
            window,
            move |this, _, event: &SelectEvent<SearchableVec<String>>, _window, cx| {
                let SelectEvent::Confirm(value) = event;
                this.pick_mut(end).database.clone_from(value);
                this.opened = None;
                this.error = None;
                cx.notify();
            },
        ));
        Pick {
            profile,
            databases: Vec::new(),
            database: None,
            loading: false,
            generation: 0,
            profile_select,
            database_select,
        }
    }

    fn pick(&self, end: End) -> &Pick {
        match end {
            End::Source => &self.source,
            End::Target => &self.target,
        }
    }

    fn pick_mut(&mut self, end: End) -> &mut Pick {
        match end {
            End::Source => &mut self.source,
            End::Target => &mut self.target,
        }
    }

    pub fn is_running(&self) -> bool {
        self.stage == Stage::Running
    }

    /// Select a connection. Nothing connects until the main button is pressed.
    fn choose_profile(
        &mut self,
        end: End,
        profile: Option<ConnectionProfile>,
        cx: &mut gpui::Context<Self>,
    ) {
        self.pick_mut(end).profile = profile;
        self.opened = None;
        self.error = None;
        self.reset_databases(end);
        cx.notify();
    }

    /// Forget the listed databases, and fill in what the profile alone tells.
    fn reset_databases(&mut self, end: End) {
        self.picks_dirty = true;
        let pick = self.pick_mut(end);
        pick.generation += 1;
        pick.databases.clear();
        pick.database = None;
        pick.loading = false;
        let Some(profile) = &pick.profile else {
            return;
        };
        if database_list_sql(profile.database_type).is_none() {
            // One database per connection: a file, or an Oracle service.
            let name = profile
                .database
                .clone()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| profile.server.clone());
            pick.databases = vec![name.clone()];
            pick.database = Some(name);
        }
    }

    /// Both connections are chosen, but the databases of one are not listed.
    fn needs_connect(&self) -> bool {
        self.source.profile.is_some()
            && self.target.profile.is_some()
            && [&self.source, &self.target]
                .iter()
                .any(|pick| pick.databases.is_empty())
    }

    /// The main button of the first step.
    fn proceed(&mut self, cx: &mut gpui::Context<Self>) {
        if !self.needs_connect() {
            self.match_tables(self.opened.clone(), cx);
            return;
        }
        self.error = None;
        for end in [End::Source, End::Target] {
            if self.pick(end).databases.is_empty() && !self.pick(end).loading {
                self.load_databases(end, cx);
            }
        }
        cx.notify();
    }

    fn load_databases(&mut self, end: End, cx: &mut gpui::Context<Self>) {
        self.reset_databases(end);
        let pick = self.pick_mut(end);
        let generation = pick.generation;
        let Some(profile) = pick.profile.clone() else {
            return;
        };
        let Some(sql) = database_list_sql(profile.database_type) else {
            return;
        };
        pick.loading = true;
        let context = ToolDialogContext::new(profile.clone(), self.router.services_for(&profile));
        crate::tool_dialog::run_query(&context, sql.to_string(), cx, move |this, outcome, cx| {
            let pick = this.pick_mut(end);
            if pick.generation != generation {
                return;
            }
            pick.loading = false;
            pick.databases = outcome
                .sets
                .first()
                .map(|set| {
                    set.rows
                        .iter()
                        .filter_map(|row| match row.first() {
                            Some(CellValue::String(name)) => Some(name.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            pick.database = profile
                .database
                .clone()
                .filter(|name| pick.databases.contains(name))
                .or_else(|| pick.databases.first().cloned());
            this.picks_dirty = true;
            if let Some(error) = outcome.error {
                this.error = Some(error);
            }
            cx.notify();
        });
    }

    /// The chosen end, opened on its chosen database.
    fn open_end(&self, end: End) -> Option<(Side, String)> {
        let pick = self.pick(end);
        let mut profile = pick.profile.clone()?;
        let database = pick.database.clone()?;
        // The other engines have one database, already in the profile.
        if database_list_sql(profile.database_type).is_some() {
            profile.database = Some(database.clone());
        }
        let queries = self.router.services_for(&profile).queries;
        let masking =
            <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
        Side::new(profile, queries, masking).map(|side| (side, database))
    }

    /// Why Match Tables cannot be pressed yet.
    fn blocked(&self) -> Option<String> {
        let (Some(a), Some(b)) = (&self.source.profile, &self.target.profile) else {
            return Some(crate::localization::text(
                "results.migration_check.choose_both",
            ));
        };
        if self.source.database.is_none() || self.target.database.is_none() {
            return Some(crate::localization::text(
                "results.migration_check.choose_both",
            ));
        }
        (a.id == b.id && self.source.database == self.target.database)
            .then(|| crate::localization::text("results.migration_check.same_database"))
    }

    /// Read both catalogs, then draft a plan or adopt an opened one.
    fn match_tables(&mut self, opened: Option<Plan>, cx: &mut gpui::Context<Self>) {
        let (Some((source, source_db)), Some((target, target_db))) =
            (self.open_end(End::Source), self.open_end(End::Target))
        else {
            return;
        };
        self.stage = Stage::Matching;
        self.error = None;
        self.generation += 1;
        let generation = self.generation;
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let schemas = opened
            .as_ref()
            .map(|p| (p.source.schemas.clone(), p.target.schemas.clone()))
            .unwrap_or_default();
        let task = {
            let (source, target, schemas) = (source.clone(), target.clone(), schemas.clone());
            crate::data_compare::spawn_on_app_runtime(cx, async move {
                run::read_both((&source, &schemas.0), (&target, &schemas.1), &cancel).await
            })
        };
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            weak.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                match result {
                    Ok((a, b)) => {
                        let endpoint = |side: &Side, database, schemas| Endpoint {
                            connection: side.profile.name.clone(),
                            database: Some(database),
                            schemas,
                        };
                        let plan = match opened {
                            // A saved connection may have been pointed at
                            // another database since.
                            Some(mut plan) => {
                                plan.source.database = Some(source_db);
                                plan.target.database = Some(target_db);
                                plan
                            }
                            None => run::plan_for(
                                (&a, endpoint(&source, source_db, schemas.0.clone())),
                                (&b, endpoint(&target, target_db, schemas.1.clone())),
                            ),
                        };
                        this.ends = Some(Ends {
                            source,
                            target,
                            source_catalog: Arc::new(a),
                            target_catalog: Arc::new(b),
                            schemas,
                        });
                        this.plan = Some(plan);
                        this.opened = None;
                        this.stage = Stage::Plan;
                        this.shows = Shows::Rules;
                        this.report = None;
                        this.plan_changed(cx);
                    }
                    Err(ReadError::Cancelled) => this.stage = Stage::Choose,
                    Err(error) => {
                        this.stage = Stage::Choose;
                        this.error = Some(read_error(error));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn plan_changed(&mut self, cx: &mut gpui::Context<Self>) {
        self.editors_dirty = true;
        self.error = self
            .plan
            .as_ref()
            .and_then(|plan| plan.validate().err())
            .map(|error| crate::localization::message(error.message()));
        self.unfinished = self
            .plan
            .as_ref()
            .and_then(progress_path)
            .filter(|path| path.exists());
        cx.notify();
    }

    fn show(&mut self, shows: Shows, cx: &mut gpui::Context<Self>) {
        self.shows = shows;
        self.editors_dirty = true;
        cx.notify();
    }

    fn choose_partner(&mut self, label: &str, cx: &mut gpui::Context<Self>) {
        let (Some(plan), Some(ends)) = (self.plan.as_mut(), self.ends.as_ref()) else {
            return;
        };
        let source = match self.shows {
            Shows::Pair(at) => plan.tables.get(at).map(|p| p.source.clone()),
            Shows::SourceOnly(at) => plan.source_left_out.get(at).map(|l| l.table.clone()),
            _ => None,
        };
        let target = ends
            .target_catalog
            .catalog
            .tables
            .iter()
            .map(|t| &t.name)
            .find(|name| name.to_string() == label);
        if let (Some(source), Some(target)) = (source, target)
            && let Some(at) = edit::pair_tables(
                plan,
                (&ends.source_catalog.catalog, &ends.target_catalog.catalog),
                &source,
                target,
            )
        {
            self.shows = Shows::Pair(at);
        }
        self.plan_changed(cx);
    }

    fn leave_out(&mut self, at: usize, cx: &mut gpui::Context<Self>) {
        if let Some(plan) = self.plan.as_mut() {
            edit::leave_out(plan, at);
            self.shows = Shows::SourceOnly(plan.source_left_out.len() - 1);
            self.plan_changed(cx);
        }
    }

    /// Put the plan's current values into the editors of the detail pane.
    fn sync_editors(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        self.editors_dirty = false;
        let Some(plan) = self.plan.clone() else {
            return;
        };
        for (rule, select) in RULES.into_iter().zip(&self.rule_selects) {
            let at = rule.position(&plan).map(IndexPath::new);
            select.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(rule.labels()), window, cx);
                select.set_selected_index(at, window, cx);
            });
        }
        let zone = plan.tolerances.assume_time_zone.clone().unwrap_or_default();
        if self.zone_input.read(cx).value().trim() != zone {
            self.zone_input
                .update(cx, |input, cx| input.set_value(zone, window, cx));
        }
        let Some(ends) = self.ends.clone() else {
            return;
        };
        let pair = match self.shows {
            Shows::Pair(at) => plan.tables.get(at),
            Shows::SourceOnly(_) => None,
            _ => return,
        };
        let names: Vec<String> = ends
            .target_catalog
            .catalog
            .tables
            .iter()
            .map(|t| t.name.to_string())
            .collect();
        let at = pair
            .and_then(|pair| names.iter().position(|n| *n == pair.target.to_string()))
            .map(IndexPath::new);
        self.partner_select.update(cx, |select, cx| {
            select.set_items(SearchableVec::new(names), window, cx);
            select.set_selected_index(at, window, cx);
        });

        self.column_selects.clear();
        self.editor_subscriptions.clear();
        let Some(pair) = pair else { return };
        let find = |catalog: &SideCatalog, name: &TableName| {
            catalog
                .catalog
                .tables
                .iter()
                .find(|t| t.name == *name)
                .cloned()
        };
        let (Some(source), Some(target)) = (
            find(&ends.source_catalog, &pair.source),
            find(&ends.target_catalog, &pair.target),
        ) else {
            return;
        };
        let mut choices = vec![crate::localization::text(
            "results.migration_check.not_compared",
        )];
        choices.extend(target.columns.iter().map(|c| c.name.clone()));
        for column in source.columns {
            let at = pair
                .columns
                .iter()
                .find(|c| c.source == column.name)
                .and_then(|c| target.columns.iter().position(|t| t.name == c.target))
                .map_or(0, |at| at + 1);
            let select = Self::new_choice(window, cx);
            select.update(cx, |select, cx| {
                select.set_items(SearchableVec::new(choices.clone()), window, cx);
                select.set_selected_index(Some(IndexPath::new(at)), window, cx);
            });
            let (name, targets) = (column.name.clone(), choices.clone());
            self.editor_subscriptions.push(cx.subscribe_in(
                &select,
                window,
                move |this, _, event: &SelectEvent<SearchableVec<String>>, _window, cx| {
                    let SelectEvent::Confirm(Some(chosen)) = event else {
                        return;
                    };
                    let (Shows::Pair(table), Some(plan)) = (this.shows, this.plan.as_mut()) else {
                        return;
                    };
                    // The first entry is a label; a column may share its text.
                    let target = targets[1..].iter().find(|t| *t == chosen);
                    edit::pair_column(plan, table, &name, target.map(String::as_str));
                    this.plan_changed(cx);
                },
            ));
            self.column_selects.push((column.name, select));
        }
    }

    fn start(&mut self, existing: Existing, cx: &mut gpui::Context<Self>) {
        let (Some(plan), Some(ends)) = (self.plan.clone(), self.ends.clone()) else {
            return;
        };
        if let Err(error) = plan.validate() {
            self.error = Some(crate::localization::message(error.message()));
            cx.notify();
            return;
        }
        let header = Header::new(
            plan.fingerprint(),
            doubt::connection_key(&ends.source.profile),
            doubt::connection_key(&ends.target.profile),
        );
        let path = progress_path(&plan);
        let opened = match &path {
            Some(path) => path
                .parent()
                .map_or(Ok(()), std::fs::create_dir_all)
                .map_err(Into::into)
                .and_then(|()| Checkpoint::open(path, &header, &run::now(), existing)),
            None => Ok((Checkpoint::none(), Default::default())),
        };
        let (checkpoint, earlier) = match opened {
            Ok(opened) => opened,
            Err(error) => {
                self.error = Some(crate::localization::message(error.message()));
                cx.notify();
                return;
            }
        };

        self.stage = Stage::Running;
        self.error = None;
        self.report = None;
        self.filter = None;
        self.unfinished = None;
        self.shows = Shows::Result(0);
        self.live = vec![Live::default(); plan.tables.len()];
        self.cancel = CancellationToken::new();
        self.generation += 1;
        let generation = self.generation;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let work = {
            let cancel = self.cancel.clone();
            let progress: run::OnProgress = Arc::new(move |event| {
                let _ = tx.send(event);
            });
            crate::data_compare::spawn_on_app_runtime(cx, async move {
                let mut report = run::run(
                    plan,
                    ends.source,
                    ends.target,
                    checkpoint,
                    earlier,
                    cancel,
                    progress,
                )
                .await?;
                report.produced_by = format!("SQLly {}", crate::about::APP_VERSION);
                Ok(report)
            })
        };
        cx.spawn(async move |weak, cx| {
            while let Some(first) = rx.recv().await {
                let mut events = vec![first];
                while let Ok(event) = rx.try_recv() {
                    events.push(event);
                }
                let alive = weak.update(cx, |this, cx| {
                    if this.generation == generation {
                        events.into_iter().for_each(|event| this.progress(event));
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                // Fast tables report far more often than a screen refreshes.
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(100))
                    .await;
            }
            let result = work.await;
            weak.update(cx, |this, cx| {
                if this.generation == generation {
                    this.finished(result, path, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn progress(&mut self, event: Progress) {
        match event {
            Progress::TableStarted { table } => self.live[table].started = true,
            Progress::Counted {
                table,
                source,
                target,
            } => self.live[table].counted = Some((source, target)),
            Progress::Rows { table, rows } => self.live[table].rows = rows,
            Progress::RowsAgain { table, rows, total } => {
                self.live[table].again = Some((rows, total));
            }
            Progress::TableFinished { table, report } => self.live[table].report = Some(*report),
            Progress::ReadingCatalogs | Progress::CheckingStructure => {}
        }
    }

    fn finished(
        &mut self,
        result: Result<Report, ReadError>,
        path: Option<PathBuf>,
        cx: &mut gpui::Context<Self>,
    ) {
        match result {
            Ok(report) => {
                if !report.cancelled
                    && !report.has_unfinished_tables()
                    && let Some(path) = path
                {
                    let _ = std::fs::remove_file(path);
                }
                cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Info,
                    message: headline(&report),
                });
                // Open on what needs attention first.
                let worst = report
                    .tables
                    .iter()
                    .position(|t| t.verdict == Verdict::Different)
                    .unwrap_or(0);
                self.shows = Shows::Result(worst);
                self.report = Some(report);
                self.stage = Stage::Done;
            }
            Err(error) => {
                self.stage = Stage::Plan;
                self.shows = Shows::Rules;
                self.plan_changed(cx);
                if error != ReadError::Cancelled {
                    self.error = Some(read_error(error));
                }
            }
        }
        cx.notify();
    }

    fn back_to_plan(&mut self, cx: &mut gpui::Context<Self>) {
        self.stage = Stage::Plan;
        self.shows = Shows::Rules;
        self.plan_changed(cx);
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        // Closing stops the servers' work; what is finished stays on disk.
        if matches!(self.stage, Stage::Running | Stage::Matching) {
            self.cancel.cancel();
            cx.notify();
            return;
        }
        if self.windowed {
            window.remove_window();
            return;
        }
        cx.emit(ToolDialogEvent::Close);
    }

    /// Move into an OS window of its own, a running check included.
    fn pop_out(&mut self, cx: &mut gpui::Context<Self>) {
        let entity = cx.entity();
        // The new window renders this pane at once, which must not happen
        // inside the pane's own update.
        cx.defer(move |cx| {
            let pane = entity.clone();
            let opened = crate::dialog::open_detached(
                crate::dialog::DetachedOptions::localized(
                    "results.migration_check.title",
                    Theme::scaled(1100.0),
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

    fn open_plan(&mut self, cx: &mut gpui::Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let text = cx
                .background_spawn(async move { std::fs::read_to_string(path) })
                .await;
            weak.update(cx, |this, cx| {
                let plan = text.map_err(|error| error.to_string()).and_then(|text| {
                    Plan::from_json(&text)
                        .map_err(|error| crate::localization::message(error.message()))
                });
                match plan {
                    Ok(plan) => this.adopt_plan(plan, cx),
                    Err(error) => {
                        this.error = Some(error);
                        cx.notify();
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// Point both ends at the connections an opened plan names. They are
    /// contacted only when Match Tables is pressed.
    fn adopt_plan(&mut self, plan: Plan, cx: &mut gpui::Context<Self>) {
        for (end, endpoint) in [(End::Source, &plan.source), (End::Target, &plan.target)] {
            let profile = self.profiles.iter().find(|p| {
                p.name == endpoint.connection || p.id.0.to_string() == endpoint.connection
            });
            let Some(profile) = profile.cloned() else {
                self.error = Some(crate::localization::format(
                    "results.migration_check.connection_missing",
                    &[("connection_name", &endpoint.connection)],
                ));
                cx.notify();
                return;
            };
            // A connection to one database is opened as it is saved now.
            let one = database_list_sql(profile.database_type).is_none();
            let database = endpoint
                .database
                .clone()
                .filter(|_| !one)
                .or_else(|| profile.database.clone().filter(|name| !name.is_empty()))
                .unwrap_or_else(|| profile.server.clone());
            let pick = self.pick_mut(end);
            // A list still loading must not overwrite the plan's database.
            pick.generation += 1;
            pick.loading = false;
            pick.profile = Some(profile);
            if one || !pick.databases.contains(&database) {
                pick.databases = vec![database.clone()];
            }
            pick.database = Some(database);
        }
        self.picks_dirty = true;
        self.opened = Some(plan);
        self.error = None;
        cx.notify();
    }

    fn save(&self, name: &str, text: String, cx: &mut gpui::Context<Self>) {
        let rx = cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(name));
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let shown = path.display().to_string();
            let written = cx
                .background_spawn(async move { std::fs::write(path, text) })
                .await;
            weak.update(cx, |this, cx| match written {
                Ok(()) => cx.emit(ToolDialogEvent::Status {
                    level: StatusLevel::Info,
                    message: crate::localization::format(
                        "results.migration_check.saved",
                        &[("path", &shown)],
                    ),
                }),
                Err(error) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn save_plan(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(plan) = &self.plan {
            self.save("migration-plan.json", plan.to_json(), cx);
        }
    }

    fn save_report(&mut self, how: SaveAs, cx: &mut gpui::Context<Self>) {
        let Some(report) = &self.report else { return };
        let (name, text) = match how {
            SaveAs::Page => ("migration-report.html", render::html(report)),
            SaveAs::Json => ("migration-report.json", report.to_json()),
            SaveAs::Csv => ("migration-report.csv", render::csv(report)),
        };
        self.save(name, text, cx);
    }
}

// ------------------------------------------------------------------ view

/// One line of the list on the left.
struct Entry {
    shows: Shows,
    title: String,
    detail: String,
    mark: Option<gpui::Hsla>,
}

impl MigrationCheckPane {
    fn plan_entries(&self) -> Vec<Entry> {
        let Some(plan) = &self.plan else {
            return Vec::new();
        };
        let mut entries = vec![Entry {
            shows: Shows::Rules,
            title: crate::localization::text("results.migration_check.rules_title"),
            detail: if plan.tolerances.is_strict() {
                crate::localization::text("results.migration_check.rules_strict")
            } else {
                plan.tolerances
                    .messages()
                    .iter()
                    .map(crate::localization::message)
                    .collect::<Vec<_>>()
                    .join("; ")
            },
            mark: None,
        }];
        for (at, pair) in plan.tables.iter().enumerate() {
            let skipped = pair.skipped_source_columns.len() + pair.skipped_target_columns.len();
            let problems = skipped + self.incomparable_columns(at);
            entries.push(Entry {
                shows: Shows::Pair(at),
                title: format!("{} → {}", pair.source, pair.target),
                detail: if problems == 0 {
                    crate::localization::format(
                        "results.migration_check.pair_columns",
                        &[("column_count", pair.columns.len())],
                    )
                } else {
                    crate::localization::format(
                        "results.migration_check.pair_columns_open",
                        &[
                            ("column_count", pair.columns.len()),
                            ("open_count", problems),
                        ],
                    )
                },
                mark: Some(if problems == 0 {
                    Theme::success()
                } else {
                    Theme::warning()
                }),
            });
        }
        let left_out = |list: &[sqlly_services::datacompare::proof::plan::LeftOut],
                        shows: fn(usize) -> Shows| {
            list.iter()
                .enumerate()
                .map(|(at, left)| Entry {
                    shows: shows(at),
                    title: left.table.to_string(),
                    detail: crate::localization::message(left.reason.message()),
                    mark: Some(Theme::text_disabled()),
                })
                .collect::<Vec<_>>()
        };
        entries.extend(left_out(&plan.source_left_out, Shows::SourceOnly));
        entries.extend(left_out(&plan.target_left_out, Shows::TargetOnly));
        entries
    }

    /// Mapped columns whose types need a decision or cannot be compared.
    fn incomparable_columns(&self, at: usize) -> usize {
        let Some(pair) = self.plan.as_ref().and_then(|p| p.tables.get(at)) else {
            return 0;
        };
        pair.columns
            .iter()
            .filter(|c| self.column_problem(at, &c.source).is_some())
            .count()
    }

    fn column_problem(&self, at: usize, source: &str) -> Option<String> {
        let (plan, ends) = (self.plan.as_ref()?, self.ends.as_ref()?);
        let pair = plan.tables.get(at)?;
        let column = pair.columns.iter().find(|c| c.source == source)?;
        let find = |catalog: &SideCatalog, table: &TableName, name: &str| {
            let table = catalog.catalog.tables.iter().find(|t| t.name == *table)?;
            table.column(name).map(|c| c.ty.clone())
        };
        let a = find(&ends.source_catalog, &pair.source, &column.source)?;
        let b = find(&ends.target_catalog, &pair.target, &column.target)?;
        pair_rule(
            (ends.source.dialect, &a),
            (ends.target.dialect, &b),
            column.compare_as,
            plan.tolerances_for(pair),
        )
        .err()
        .map(|why| crate::localization::message(why.message()))
    }

    fn result_tables(&self) -> Vec<(usize, Option<&TableReport>)> {
        match &self.report {
            Some(report) => report.tables.iter().map(Some).enumerate().collect(),
            None => self
                .live
                .iter()
                .map(|live| live.report.as_ref())
                .enumerate()
                .collect(),
        }
    }

    fn result_entries(&self) -> Vec<Entry> {
        let mut entries: Vec<Entry> = self
            .result_tables()
            .into_iter()
            .filter(|(_, table)| self.filter.is_none() || table.map(|t| t.verdict) == self.filter)
            .map(|(at, table)| match table {
                Some(table) => Entry {
                    shows: Shows::Result(at),
                    title: table.title(),
                    detail: self.verdict_line(table),
                    mark: Some(verdict_color(table.verdict)),
                },
                None => Entry {
                    shows: Shows::Result(at),
                    title: self
                        .plan
                        .as_ref()
                        .and_then(|p| p.tables.get(at))
                        .map(|p| p.source.to_string())
                        .unwrap_or_default(),
                    detail: self.live_line(at),
                    mark: None,
                },
            })
            .collect();
        if let Some(report) = &self.report
            && self.filter.is_none()
        {
            entries.insert(
                0,
                Entry {
                    shows: Shows::Structure,
                    title: crate::localization::text("results.migration_check.structure_title"),
                    detail: match (report.structure_status, report.structure.len()) {
                        (StructureStatus::Checked, 0) => {
                            crate::localization::text("results.migration_check.structure_kept")
                        }
                        (StructureStatus::Checked, n) => crate::localization::format(
                            "results.migration_check.structure_findings",
                            &[("finding_count", n)],
                        ),
                        _ => crate::localization::message(Verdict::NotChecked.message()),
                    },
                    mark: Some(match (report.structure_status, report.structure.len()) {
                        (StructureStatus::Checked, 0) => Theme::success(),
                        (StructureStatus::Checked, _) => Theme::error(),
                        _ => Theme::warning(),
                    }),
                },
            );
        }
        entries
    }

    fn verdict_line(&self, table: &TableReport) -> String {
        let verdict = crate::localization::message(table.verdict.message());
        let differences = table.counts.differences();
        if table.verdict == Verdict::Different && differences > 0 {
            return crate::localization::format(
                if table.cut_short() {
                    "results.migration_check.verdict_differences_minimum"
                } else {
                    "results.migration_check.verdict_differences"
                },
                &[
                    ("verdict", verdict),
                    ("difference_count", grouped(differences)),
                ],
            );
        }
        match (table.verdict, table.source_rows, table.notes().first()) {
            (Verdict::Matched, Some(rows), _) => crate::localization::format(
                "results.migration_check.verdict_rows",
                &[("verdict", verdict), ("row_count", grouped(rows))],
            ),
            (_, _, Some(note)) => format!("{verdict}: {}", crate::localization::message(note)),
            _ => verdict,
        }
    }

    fn live_line(&self, at: usize) -> String {
        let live = &self.live[at];
        if let Some((rows, total)) = live.again {
            return crate::localization::format(
                "results.migration_check.rows_read_again",
                &[
                    ("row_count", grouped(rows)),
                    ("total_count", grouped(total)),
                ],
            );
        }
        match live.counted {
            None if live.started => crate::localization::text("results.migration_check.counting"),
            None => crate::localization::text("results.migration_check.waiting"),
            Some((a, b)) => crate::localization::format(
                "results.migration_check.rows_read",
                &[
                    ("row_count", grouped(live.rows)),
                    ("total_count", grouped(a + b)),
                ],
            ),
        }
    }

    fn render_list(&self, entries: Vec<Entry>, cx: &mut gpui::Context<Self>) -> AnyElement {
        let entries = Arc::new(entries);
        let selected = self.shows;
        let rows = entries.clone();
        div()
            .w(px(Theme::scaled(LIST_WIDTH)))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(Theme::border())
            .child(
                gpui::uniform_list(
                    "migration-check-list",
                    entries.len(),
                    cx.processor(move |_: &mut Self, range: std::ops::Range<usize>, _, cx| {
                        range
                            .filter_map(|at| rows.get(at))
                            .map(|entry| Self::render_entry(entry, selected, cx))
                            .collect::<Vec<_>>()
                    }),
                )
                .size_full(),
            )
            .into_any_element()
    }

    fn render_entry(entry: &Entry, selected: Shows, cx: &mut gpui::Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let shows = entry.shows;
        let title: gpui::SharedString = entry.title.clone().into();
        div()
            .id(gpui::SharedString::from(format!("mc-{shows:?}")))
            .h(px(s(ROW_HEIGHT)))
            .w_full()
            .px(px(s(12.0)))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .cursor_pointer()
            .when(shows == selected, |row| row.bg(Theme::selection_fill()))
            .when(shows != selected, |row| {
                row.hover(|row| row.bg(Theme::row_hover()))
            })
            .on_click(cx.listener(move |this, _, _window, cx| this.show(shows, cx)))
            .child(
                div()
                    .size(px(s(8.0)))
                    .flex_shrink_0()
                    .rounded_full()
                    .when_some(entry.mark, |dot, color| dot.bg(color)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().truncate().child(title))
                    .child(small(entry.detail.clone()).truncate()),
            )
            .into_any_element()
    }

    fn render_choose(&self) -> AnyElement {
        let s = Theme::scaled;
        let side = |title: String, pick: &Pick| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(8.0)))
                .child(heading(title))
                .child(form_row(
                    crate::localization::text("results.migration_check.connection_label"),
                    Select::new(&pick.profile_select).w_full(),
                ))
                .child(form_row(
                    crate::localization::text("results.migration_check.database_label"),
                    Select::new(&pick.database_select)
                        .w_full()
                        .disabled(pick.loading || pick.databases.is_empty()),
                ))
        };
        div()
            .flex_1()
            .min_h(px(0.0))
            .p(px(s(16.0)))
            .flex()
            .flex_col()
            .gap(px(s(14.0)))
            .child(
                div()
                    .whitespace_normal()
                    .child(crate::localization::text("results.migration_check.intro")),
            )
            .child(side(
                crate::localization::text("results.migration_check.source_title"),
                &self.source,
            ))
            .child(side(
                crate::localization::text("results.migration_check.target_title"),
                &self.target,
            ))
            .when(self.stage == Stage::Matching, |body| {
                body.child(small(crate::localization::text(
                    "results.migration_check.matching",
                )))
            })
            .into_any_element()
    }

    fn render_rules(&self, cx: &mut gpui::Context<Self>) -> gpui::Div {
        let Some(plan) = &self.plan else { return div() };
        let s = Theme::scaled;
        let check = |id: &'static str, label: String, on: bool, set: fn(&mut Plan, bool)| {
            Checkbox::new(id)
                .label(label)
                .checked(on)
                .on_click(cx.listener(move |this, on: &bool, _window, cx| {
                    if let Some(plan) = this.plan.as_mut() {
                        set(plan, *on);
                        this.plan_changed(cx);
                    }
                }))
        };
        let row = |rule: Rule| {
            let select = &self.rule_selects[RULES.iter().position(|r| *r == rule).unwrap_or(0)];
            form_row(rule.label(), Select::new(select).w_full())
        };
        let t = &plan.tolerances;
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .children(self.render_schemas(plan, cx))
            .children(self.render_unknowns(plan, cx))
            .children(self.few_files_warning())
            .child(heading(crate::localization::text(
                "results.migration_check.tolerances_title",
            )))
            .child(
                small(crate::localization::text(
                    "results.migration_check.tolerances_help",
                ))
                .whitespace_normal(),
            )
            .child(row(Rule::Numbers))
            .child(row(Rule::Times))
            .child(form_row(
                crate::localization::text("results.migration_check.rule_zone"),
                Input::new(&self.zone_input).w_full(),
            ))
            .child(row(Rule::Words))
            .child(row(Rule::Uuid))
            .child(check(
                "mc-empty",
                crate::localization::text("results.migration_check.rule_empty"),
                t.empty_text_is_null,
                |plan, on| plan.tolerances.empty_text_is_null = on,
            ))
            .child(check(
                "mc-padding",
                crate::localization::text("results.migration_check.rule_padding"),
                t.ignore_char_padding,
                |plan, on| plan.tolerances.ignore_char_padding = on,
            ))
            .child(check(
                "mc-case",
                crate::localization::text("results.migration_check.rule_key_case"),
                t.ignore_key_case,
                |plan, on| plan.tolerances.ignore_key_case = on,
            ))
            .child(check(
                "mc-large",
                crate::localization::text("results.migration_check.rule_skip_large"),
                t.large_objects == LargeObjects::Skip,
                |plan, on| {
                    plan.tolerances.large_objects = if on {
                        LargeObjects::Skip
                    } else {
                        LargeObjects::Full
                    };
                },
            ))
            .child(heading(crate::localization::text(
                "results.migration_check.run_title",
            )))
            .child(row(Rule::Parallel))
            .child(row(Rule::Speed))
            .child(
                small(crate::localization::text(
                    "results.migration_check.speed_help",
                ))
                .whitespace_normal(),
            )
            .child(check(
                "mc-structure",
                crate::localization::text("results.migration_check.rule_structure"),
                plan.structure,
                |plan, on| plan.structure = on,
            ))
            .child(check(
                "mc-checksums",
                crate::localization::text("results.migration_check.rule_checksums"),
                plan.server_checksums,
                |plan, on| plan.server_checksums = on,
            ))
            .child(check(
                "mc-values",
                crate::localization::text("results.migration_check.rule_values"),
                plan.values_in_report,
                |plan, on| plan.values_in_report = on,
            ))
    }

    /// What the servers did not say about the plan as it is now, from the
    /// catalogs and from the last run.
    fn unknowns(&self, plan: &Plan, ends: &Ends) -> Vec<Doubt> {
        let mut all = run::open_questions(
            plan,
            (&ends.source, &ends.source_catalog),
            (&ends.target, &ends.target_catalog),
        );
        // Asked for every schema; for a choice of them the run finds out.
        all.retain(|doubt| {
            let (now, read) = match doubt.side {
                Some(SideName::Source) => (&plan.source.schemas, &ends.schemas.0),
                Some(SideName::Target) => (&plan.target.schemas, &ends.schemas.1),
                None => return true,
            };
            doubt.about != DoubtAbout::MissingTables || now == read
        });
        for mut doubt in self.report.iter().flat_map(Report::doubts) {
            let known = all
                .iter()
                .any(|d| d.about == doubt.about && d.side == doubt.side);
            // Without watching, a run reads twice instead.
            if known || doubt.about == DoubtAbout::Changes {
                continue;
            }
            doubt.accepted = plan.accepts(&self.acceptance(ends, &doubt));
            all.push(doubt);
        }
        all
    }

    fn acceptance(&self, ends: &Ends, doubt: &Doubt) -> Acceptance {
        doubt::acceptance(
            doubt.about,
            doubt.side,
            &ends.source.profile,
            &ends.target.profile,
        )
    }

    fn few_files_warning(&self) -> Option<gpui::Div> {
        let ends = self.ends.as_ref()?;
        let warning = few_files_warning(
            &ends.source,
            &ends.target,
            sqlly_core::hard_open_file_limit(),
        )?;
        Some(small(crate::localization::message(warning)).whitespace_normal())
    }

    /// One box for each thing a server left open, off until it is ticked.
    fn render_unknowns(&self, plan: &Plan, cx: &gpui::Context<Self>) -> Option<gpui::Div> {
        let ends = self.ends.as_ref()?;
        let unknowns = self.unknowns(plan, ends);
        if unknowns.is_empty() {
            return None;
        }
        let gap = px(Theme::scaled(4.0));
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(heading(crate::localization::text(
                "results.migration_check.unknowns_title",
            )));
        for (at, doubt) in unknowns.into_iter().enumerate() {
            let connection = match doubt.side {
                Some(SideName::Target) => &ends.target.profile.name,
                _ => &ends.source.profile.name,
            };
            let key = match doubt.about {
                DoubtAbout::Redaction => "results.migration_check.accept_redaction",
                DoubtAbout::RowFilters => "results.migration_check.accept_row_filters",
                DoubtAbout::MissingTables => "results.migration_check.accept_missing_tables",
                DoubtAbout::Identity => "results.migration_check.accept_identity",
                DoubtAbout::Changes => continue,
            };
            let label = if doubt.about == DoubtAbout::Identity {
                crate::localization::text(key)
            } else {
                crate::localization::format(key, &[("connection_name", connection)])
            };
            let one = self.acceptance(ends, &doubt);
            body =
                body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(gap)
                        .child(
                            Checkbox::new(("mc-accept", at))
                                .label(label)
                                .checked(doubt.accepted)
                                .on_click(cx.listener(move |this, on: &bool, _window, cx| {
                                    if let Some(plan) = this.plan.as_mut() {
                                        plan.set_accepted(std::slice::from_ref(&one), *on);
                                        this.plan_changed(cx);
                                    }
                                })),
                        )
                        .children(doubt.messages(connection).into_iter().map(|text| {
                            small(crate::localization::message(text)).whitespace_normal()
                        })),
                );
        }
        Some(body)
    }

    fn choose_schemas(&mut self, end: End, schemas: Vec<String>, cx: &mut gpui::Context<Self>) {
        if let (Some(plan), Some(ends)) = (self.plan.as_mut(), self.ends.as_ref()) {
            edit::choose_schemas(
                plan,
                (&ends.source_catalog.catalog, &ends.target_catalog.catalog),
                match end {
                    End::Source => SideName::Source,
                    End::Target => SideName::Target,
                },
                schemas,
            );
        }
        self.plan_changed(cx);
    }

    /// Names every schema the run is about to read, and lets a person choose
    /// among them.
    fn render_schemas(&self, plan: &Plan, cx: &gpui::Context<Self>) -> Option<gpui::Div> {
        let ends = self.ends.as_ref()?;
        let s = Theme::scaled;
        let mut rows = Vec::new();
        for (at, end, side, catalog, read, chosen) in [
            (
                0,
                End::Source,
                &ends.source,
                &ends.source_catalog,
                &ends.schemas.0,
                &plan.source.schemas,
            ),
            (
                1,
                End::Target,
                &ends.target,
                &ends.target_catalog,
                &ends.schemas.1,
                &plan.target.schemas,
            ),
        ] {
            let seen = schemas_seen(catalog);
            if seen.is_empty() {
                continue;
            }
            let label = crate::localization::format(
                "results.migration_check.schemas_on",
                &[("connection_name", &side.profile.name)],
            );
            // An opened plan that names its schemas was read in those alone.
            if !read.is_empty() || (seen.len() == 1 && catalog.schemas_unseen.is_empty()) {
                let names = if read.is_empty() { &seen } else { read };
                rows.push(form_row(label, small(names.join(", ")).whitespace_normal()));
                continue;
            }
            let every = {
                let seen = seen.clone();
                Checkbox::new(("mc-every-schema", at))
                    .label(crate::localization::text(
                        "results.migration_check.schemas_every",
                    ))
                    .checked(chosen.is_empty())
                    .on_click(cx.listener(move |this, on: &bool, _window, cx| {
                        let schemas = if *on { Vec::new() } else { seen.clone() };
                        this.choose_schemas(end, schemas, cx);
                    }))
            };
            let mut boxes = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(s(12.0)))
                .child(every);
            for (index, name) in seen.iter().enumerate() {
                let (all, name) = (seen.clone(), name.clone());
                boxes = boxes.child(
                    Checkbox::new(("mc-schema", at * 100_000 + index))
                        .label(name.clone())
                        .checked(chosen.is_empty() || chosen.contains(&name))
                        .on_click(cx.listener(move |this, on: &bool, _window, cx| {
                            let Some(plan) = this.plan.as_ref() else {
                                return;
                            };
                            let now = match end {
                                End::Source => &plan.source.schemas,
                                End::Target => &plan.target.schemas,
                            };
                            let next: Vec<String> = all
                                .iter()
                                .filter(|one| {
                                    if **one == name {
                                        *on
                                    } else {
                                        now.is_empty() || now.contains(one)
                                    }
                                })
                                .cloned()
                                .collect();
                            // None would mean every schema.
                            if !next.is_empty() {
                                this.choose_schemas(end, next, cx);
                            }
                            cx.notify();
                        })),
                );
            }
            rows.push(form_row(label, boxes));
        }
        (!rows.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(8.0)))
                .child(heading(crate::localization::text(
                    "results.migration_check.schemas_title",
                )))
                .children(rows)
        })
    }

    fn render_partner(&self) -> gpui::Div {
        form_row(
            crate::localization::text("results.migration_check.partner_label"),
            Select::new(&self.partner_select).w_full(),
        )
    }

    fn render_pair(&self, at: usize, cx: &mut gpui::Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let Some(pair) = self.plan.as_ref().and_then(|p| p.tables.get(at)) else {
            return div();
        };
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(heading(pair.source.to_string()))
            .child(self.render_partner())
            .child(
                div().flex().child(
                    Button::new("mc-leave-out")
                        .small()
                        .label(crate::localization::text(
                            "results.migration_check.leave_out_button",
                        ))
                        .on_click(cx.listener(move |this, _, _window, cx| {
                            this.leave_out(at, cx);
                        })),
                ),
            )
            .child(heading(crate::localization::text(
                "results.migration_check.columns_title",
            )));
        if pair.key.is_empty() {
            body = body.child(
                small(crate::localization::text(
                    "results.migration_check.no_key_help",
                ))
                .text_color(Theme::warning())
                .whitespace_normal(),
            );
        }
        for (index, (name, select)) in self.column_selects.iter().enumerate() {
            let mapped = pair.columns.iter().any(|c| c.source == *name);
            let column = name.clone();
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .w(px(s(190.0)))
                            .flex_shrink_0()
                            .truncate()
                            .child(name.clone()),
                    )
                    .child(div().flex_1().min_w_0().child(Select::new(select).w_full()))
                    .child(
                        div().w(px(s(70.0))).flex_shrink_0().child(
                            Checkbox::new(("mc-key", index))
                                .label(crate::localization::text(
                                    "results.migration_check.key_label",
                                ))
                                .checked(pair.key.contains(name))
                                .disabled(!mapped)
                                .on_click(cx.listener(move |this, _: &bool, _window, cx| {
                                    if let Some(plan) = this.plan.as_mut() {
                                        edit::toggle_key(plan, at, &column);
                                        this.plan_changed(cx);
                                    }
                                })),
                        ),
                    ),
            );
            if let Some(problem) = self.column_problem(at, name) {
                body = body.child(
                    small(problem)
                        .text_color(Theme::warning())
                        .whitespace_normal(),
                );
            }
        }
        if !pair.skipped_target_columns.is_empty() {
            body = body.child(
                small(crate::localization::format(
                    "results.migration_check.extra_target_columns",
                    &[("column_names", pair.skipped_target_columns.join(", "))],
                ))
                .text_color(Theme::warning())
                .whitespace_normal(),
            );
        }
        body
    }

    fn render_left_out(&self, end: End, at: usize) -> gpui::Div {
        let Some(plan) = &self.plan else { return div() };
        let list = match end {
            End::Source => &plan.source_left_out,
            End::Target => &plan.target_left_out,
        };
        let Some(left) = list.get(at) else {
            return div();
        };
        let body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(heading(left.table.to_string()))
            .child(small(crate::localization::message(left.reason.message())));
        match end {
            End::Source => body.child(self.render_partner()),
            End::Target => body.child(
                small(crate::localization::text(
                    "results.migration_check.target_only_help",
                ))
                .whitespace_normal(),
            ),
        }
    }

    fn render_example(&self, table: &TableReport, example: &Example) -> gpui::Div {
        let names: Vec<&str> = if table.key.is_empty() {
            table
                .columns
                .iter()
                .filter(|c| c.is_compared())
                .map(|c| c.source.as_str())
                .collect()
        } else {
            table.key.iter().map(String::as_str).collect()
        };
        let key = names
            .iter()
            .zip(&example.key)
            .map(|(name, value)| format!("{name} = {}", shown_text(value)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut row = div()
            .py(px(Theme::scaled(4.0)))
            .border_b_1()
            .border_color(Theme::border())
            .whitespace_normal()
            .child(small(crate::localization::message(example.kind.message())))
            .child(div().child(key));
        for cell in &example.cells {
            let mut line = cell.column.clone();
            if let (Some(a), Some(b)) = (&cell.source, &cell.target) {
                line = crate::localization::format(
                    "results.migration_check.cell_difference",
                    &[
                        ("column_name", line),
                        ("source_value", shown_text(a)),
                        ("target_value", shown_text(b)),
                    ],
                );
            }
            row = row.child(div().child(line));
            if let Some(hint) = cell.hint {
                row = row.child(small(crate::localization::message(hint.message())));
            }
        }
        row
    }

    fn render_result(&self, at: usize) -> gpui::Div {
        let s = Theme::scaled;
        let table = self
            .result_tables()
            .into_iter()
            .find(|(i, _)| *i == at)
            .and_then(|(_, table)| table);
        let body = div().flex().flex_col().gap(px(s(6.0)));
        let Some(table) = table else {
            return body.child(small(if at < self.live.len() {
                self.live_line(at)
            } else {
                String::new()
            }));
        };
        let mut body = body.child(heading(table.title())).child(
            div()
                .text_color(verdict_color(table.verdict))
                .child(self.verdict_line(table)),
        );
        if let (Some(a), Some(b)) = (table.source_rows, table.target_rows) {
            body = body.child(crate::localization::format(
                "results.migration_check.row_counts",
                &[("source_count", grouped(a)), ("target_count", grouped(b))],
            ));
        }
        if table.counts.differences() > 0 {
            body = body.child(crate::localization::format(
                if table.cut_short() {
                    "results.migration_check.difference_counts_minimum"
                } else {
                    "results.migration_check.difference_counts"
                },
                &[
                    ("missing_count", grouped(table.counts.missing)),
                    ("extra_count", grouped(table.counts.extra)),
                    ("changed_count", grouped(table.counts.changed)),
                ],
            ));
        }
        for note in table.notes() {
            body = body.child(small(crate::localization::message(note)).whitespace_normal());
        }
        if !table.examples.is_empty() {
            body = body.child(heading(crate::localization::format(
                if table.cut_short() {
                    "results.migration_check.examples_title_minimum"
                } else {
                    "results.migration_check.examples_title"
                },
                &[
                    (
                        "shown_count",
                        grouped(table.examples.len().min(EXAMPLES_SHOWN) as u64),
                    ),
                    ("total_count", grouped(table.counts.differences())),
                ],
            )));
            for example in table.examples.iter().take(EXAMPLES_SHOWN) {
                body = body.child(self.render_example(table, example));
            }
        }
        if !table.columns.is_empty() {
            body = body.child(heading(crate::localization::text(
                "results.migration_check.columns_result_title",
            )));
        }
        for column in &table.columns {
            let how = if let Some(why) = column.incomparable {
                crate::localization::message(why.message())
            } else if column.skipped {
                crate::localization::text("results.migration_check.not_compared")
            } else if column.conversions.is_empty() {
                crate::localization::text("results.migration_check.exact")
            } else {
                column
                    .conversions
                    .iter()
                    .map(|c| crate::localization::message(c.message()))
                    .collect::<Vec<_>>()
                    .join("; ")
            };
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .w(px(s(180.0)))
                            .flex_shrink_0()
                            .truncate()
                            .child(column.source.clone()),
                    )
                    .child(
                        small(format!("{} → {}", column.source_type, column.target_type))
                            .w(px(s(190.0)))
                            .flex_shrink_0()
                            .truncate(),
                    )
                    .child(small(how).flex_1().min_w_0().whitespace_normal()),
            );
        }
        body
    }

    fn render_structure(&self) -> gpui::Div {
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(heading(crate::localization::text(
                "results.migration_check.structure_title",
            )));
        let Some(report) = &self.report else {
            return body;
        };
        body = body.child(
            small(crate::localization::message(
                report.structure_status.message(),
            ))
            .whitespace_normal(),
        );
        for finding in &report.structure {
            body = body.child(
                div()
                    .whitespace_normal()
                    .child(small(finding.table.to_string()))
                    .child(crate::localization::message(finding.message())),
            );
        }
        body
    }

    fn render_filters(&self, report: &Report, cx: &mut gpui::Context<Self>) -> gpui::Div {
        let s = Theme::scaled;
        let button = |id: usize, label: String, filter: Option<Verdict>| {
            Button::new(("mc-filter", id))
                .small()
                .label(label)
                .when(self.filter == filter, |button| button.primary())
                .selected(self.filter == filter)
                .on_click(cx.listener(move |this, _, _window, cx| {
                    this.filter = filter;
                    cx.notify();
                }))
        };
        let mut row = div().flex().flex_row().gap(px(s(6.0))).child(button(
            0,
            crate::localization::format(
                "results.migration_check.filter_all",
                &[("table_count", report.tables.len())],
            ),
            None,
        ));
        for (at, verdict) in Verdict::ALL.into_iter().enumerate() {
            row = row.child(button(
                at + 1,
                crate::localization::format(
                    "results.migration_check.filter_verdict",
                    &[
                        ("verdict", crate::localization::message(verdict.message())),
                        ("table_count", report.count(verdict).to_string()),
                    ],
                ),
                Some(verdict),
            ));
        }
        row
    }

    /// The line above the list: what is going on, or how it ended.
    fn render_banner(&self, cx: &mut gpui::Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        let bar = || {
            div()
                .px(px(s(14.0)))
                .py(px(s(8.0)))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(s(10.0)))
                .border_b_1()
                .border_color(Theme::border())
        };
        match self.stage {
            Stage::Plan if self.unfinished.is_some() => Some(
                bar()
                    .child(div().flex_1().min_w_0().whitespace_normal().child(
                        crate::localization::text("results.migration_check.unfinished"),
                    ))
                    .child(
                        Button::new("mc-restart")
                            .small()
                            .label(crate::localization::text(
                                "results.migration_check.restart_button",
                            ))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.start(Existing::Replace, cx);
                            })),
                    )
                    .into_any_element(),
            ),
            Stage::Running => {
                let done = self.live.iter().filter(|l| l.report.is_some()).count();
                Some(
                    bar()
                        .child(if self.cancel.is_cancelled() {
                            crate::localization::text("results.migration_check.stopping")
                        } else {
                            crate::localization::format(
                                "results.migration_check.running",
                                &[("done_count", done), ("total_count", self.live.len())],
                            )
                        })
                        .into_any_element(),
                )
            }
            Stage::Done => self.report.as_ref().map(|report| {
                bar()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(headline(report)),
                            )
                            // What must be read together with the result.
                            .children(report.remarks().into_iter().map(|remark| {
                                small(crate::localization::message(remark)).whitespace_normal()
                            })),
                    )
                    .child(self.render_filters(report, cx))
                    .into_any_element()
            }),
            _ => None,
        }
    }
}

impl gpui::Focusable for MigrationCheckPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MigrationCheckPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        if self.picks_dirty {
            self.picks_dirty = false;
            let labels: Vec<String> = self.profiles.iter().map(profile_label).collect();
            for pick in [&self.source, &self.target] {
                let at = pick
                    .profile
                    .as_ref()
                    .and_then(|chosen| self.profiles.iter().position(|p| p.id == chosen.id))
                    .map(IndexPath::new);
                pick.profile_select.update(cx, |select, cx| {
                    select.set_items(SearchableVec::new(labels.clone()), window, cx);
                    select.set_selected_index(at, window, cx);
                });
                let at = pick
                    .database
                    .as_ref()
                    .and_then(|chosen| pick.databases.iter().position(|d| d == chosen))
                    .map(IndexPath::new);
                pick.database_select.update(cx, |select, cx| {
                    select.set_items(SearchableVec::new(pick.databases.clone()), window, cx);
                    select.set_selected_index(at, window, cx);
                });
            }
        }
        if self.editors_dirty {
            self.sync_editors(window, cx);
        }

        let body = match self.stage {
            Stage::Choose | Stage::Matching => self.render_choose(),
            _ => {
                let entries = if self.stage == Stage::Plan {
                    self.plan_entries()
                } else {
                    self.result_entries()
                };
                let detail = match self.shows {
                    Shows::Rules => self.render_rules(cx),
                    Shows::Pair(at) => self.render_pair(at, cx),
                    Shows::SourceOnly(at) => self.render_left_out(End::Source, at),
                    Shows::TargetOnly(at) => self.render_left_out(End::Target, at),
                    Shows::Result(at) => self.render_result(at),
                    Shows::Structure => self.render_structure(),
                };
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .flex()
                    .flex_row()
                    .child(self.render_list(entries, cx))
                    .child(
                        div()
                            .id(gpui::SharedString::from(format!(
                                "migration-check-detail-{:?}",
                                self.shows
                            )))
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .p(px(s(14.0)))
                            .child(detail),
                    )
                    .into_any_element()
            }
        };

        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("migration-check", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("results.migration_check.title"))
            .key_context("MigrationCheckPane")
            .track_focus(&focus_handle)
            .bare_body()
            .windowed(self.windowed)
            .on_close(|this, window, cx| this.close(window, cx));
        if let Some(banner) = self.render_banner(cx) {
            dialog = dialog.child(banner);
        }
        dialog = dialog.child(body);
        let connect = self.needs_connect();
        let blocked = (self.stage == Stage::Choose && !connect)
            .then(|| self.blocked())
            .flatten();
        if let Some(error) = self.error.clone() {
            dialog = dialog.child(
                div()
                    .px(px(s(14.0)))
                    .py(px(s(6.0)))
                    .text_color(Theme::error())
                    .whitespace_normal()
                    .child(error),
            );
        } else if let Some(reason) = blocked.clone() {
            dialog = dialog.child(small(reason).px(px(s(14.0))).py(px(s(6.0))));
        } else if self.stage == Stage::Choose && self.opened.is_some() {
            dialog = dialog.child(
                small(crate::localization::text(
                    "results.migration_check.plan_opened",
                ))
                .px(px(s(14.0)))
                .py(px(s(6.0))),
            );
        }
        if !self.windowed {
            dialog = dialog.detachable(|this, _window, cx| this.pop_out(cx));
        }

        let leading = |id: &'static str, label: String| Button::new(id).label(label);
        match self.stage {
            Stage::Choose => dialog
                .leading_button(
                    leading(
                        "mc-open-plan",
                        crate::localization::text("results.migration_check.open_plan_button"),
                    )
                    .on_click(cx.listener(|this, _, _window, cx| this.open_plan(cx))),
                )
                .button(
                    Button::new("mc-match")
                        .primary()
                        .label(if connect {
                            crate::localization::text("results.migration_check.connect_button")
                        } else {
                            crate::localization::text("results.migration_check.match_button")
                        })
                        .disabled(blocked.is_some() || self.source.loading || self.target.loading)
                        .on_click(cx.listener(|this, _, _window, cx| this.proceed(cx))),
                ),
            Stage::Matching | Stage::Running => dialog.button(
                Button::new("mc-stop")
                    .label(crate::localization::text(
                        "results.migration_check.stop_button",
                    ))
                    .disabled(self.cancel.is_cancelled())
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.cancel.cancel();
                        cx.notify();
                    })),
            ),
            Stage::Plan => dialog
                .leading_button(
                    leading(
                        "mc-back",
                        crate::localization::text("results.migration_check.change_databases"),
                    )
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.stage = Stage::Choose;
                        this.error = None;
                        cx.notify();
                    })),
                )
                .leading_button(
                    leading(
                        "mc-save-plan",
                        crate::localization::text("results.migration_check.save_plan_button"),
                    )
                    .on_click(cx.listener(|this, _, _window, cx| this.save_plan(cx))),
                )
                .button(
                    Button::new("mc-run")
                        .primary()
                        .label(if self.unfinished.is_some() {
                            crate::localization::text("results.migration_check.continue_button")
                        } else {
                            crate::localization::text("results.migration_check.run_button")
                        })
                        .disabled(self.error.is_some())
                        .on_click(cx.listener(|this, _, _window, cx| {
                            let how = if this.unfinished.is_some() {
                                Existing::Resume
                            } else {
                                Existing::Refuse
                            };
                            this.start(how, cx);
                        })),
                ),
            Stage::Done => dialog
                .leading_button(
                    leading(
                        "mc-to-plan",
                        crate::localization::text("results.migration_check.back_button"),
                    )
                    .on_click(cx.listener(|this, _, _window, cx| this.back_to_plan(cx))),
                )
                .leading_button(
                    leading(
                        "mc-save-json",
                        crate::localization::text("results.migration_check.save_json_button"),
                    )
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.save_report(SaveAs::Json, cx);
                    })),
                )
                .leading_button(
                    leading(
                        "mc-save-csv",
                        crate::localization::text("results.migration_check.save_csv_button"),
                    )
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.save_report(SaveAs::Csv, cx);
                    })),
                )
                .button(
                    Button::new("mc-save-page")
                        .primary()
                        .label(crate::localization::text(
                            "results.migration_check.save_report_button",
                        ))
                        .on_click(cx.listener(|this, _, _window, cx| {
                            this.save_report(SaveAs::Page, cx);
                        })),
                ),
        }
        .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::datacompare::proof::report::Outcome;

    fn sqlite(dir: &std::path::Path, file: &str, sql: &str) -> ConnectionProfile {
        let path = dir.join(file);
        rusqlite::Connection::open(&path)
            .expect("open sqlite")
            .execute_batch(sql)
            .expect("seed");
        let mut profile = ConnectionProfile::sql_login(
            file,
            path.to_string_lossy().to_string(),
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.name = file.into();
        profile.database_type = DatabaseType::Sqlite;
        profile
    }

    const SEED: &str = "CREATE TABLE ORDERS (ID INTEGER PRIMARY KEY, NOTE TEXT, OLD_NAME TEXT); INSERT INTO ORDERS VALUES (1,'a','x'),(2,'b','y')";

    fn wait(
        view: &Entity<MigrationCheckPane>,
        cx: &mut gpui::VisualTestContext,
        done: impl Fn(&MigrationCheckPane) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            cx.run_until_parked();
            cx.executor()
                .advance_clock(std::time::Duration::from_millis(200));
            if view.read_with(cx, |pane, _| done(pane)) {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "timed out");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Opening the window, picking connections and opening a plan contact no
    /// server. Only the main button does.
    #[gpui::test]
    fn no_server_is_contacted_before_the_button(cx: &mut gpui::TestAppContext) {
        crate::ensure_test_tokio_runtime();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        cx.dispatcher.allow_parking();
        // A server that counts its visitors and hangs up on them.
        let listen = || {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listen");
            let port = listener.local_addr().expect("address").port();
            let visits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let counter = visits.clone();
            std::thread::spawn(move || {
                for visitor in listener.incoming() {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    drop(visitor);
                }
            });
            (port, visits)
        };
        let ((old_port, old_visits), (new_port, new_visits)) = (listen(), listen());
        let visited = |visits: &std::sync::atomic::AtomicUsize| {
            visits.load(std::sync::atomic::Ordering::SeqCst) > 0
        };
        let server = |name: &str, port: u16| {
            let mut profile = ConnectionProfile::sql_login(
                name,
                "127.0.0.1",
                "nobody",
                sqlly_core::SecretRef {
                    provider: sqlly_core::SecretProvider::InMemory,
                    key: "unused".into(),
                },
            );
            profile.name = name.into();
            profile.port = port;
            profile.database_type = DatabaseType::Postgres;
            profile.database = Some("app".into());
            profile
        };
        let (old, new) = (server("old", old_port), server("new", new_port));
        let untouched = || {
            // Long enough for a background connection to arrive.
            std::thread::sleep(std::time::Duration::from_millis(300));
            !visited(&old_visits) && !visited(&new_visits)
        };
        let services = sqlly_services::Services::new();
        let context = ToolDialogContext::new(old.clone(), services.clone());
        let router = ServiceRouter::new(services);
        let profiles = vec![old.clone(), new.clone()];
        let (view, cx) = cx.add_window_view(|window, cx| {
            MigrationCheckPane::with_profiles(context, router, profiles, window, cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |pane, _| assert!(pane.target.profile.is_none()));
        assert!(untouched(), "opening the window connected");

        view.update(cx, |pane, cx| {
            pane.choose_profile(End::Source, Some(old), cx);
            pane.choose_profile(End::Target, Some(new), cx);
            assert!(pane.needs_connect());
        });
        cx.run_until_parked();
        assert!(untouched(), "picking a connection connected");

        let plan: Plan = serde_json::from_str(
            r#"{"version":1,"source":{"connection":"old"},"target":{"connection":"new"},"tables":[]}"#,
        )
        .expect("plan");
        view.update(cx, |pane, cx| {
            pane.adopt_plan(plan, cx);
            assert!(pane.opened.is_some());
            assert_eq!(pane.stage, Stage::Choose);
        });
        cx.run_until_parked();
        assert!(untouched(), "opening a plan connected");

        // Picking again drops the plan. The button then contacts both servers.
        view.update(cx, |pane, cx| {
            for end in [End::Source, End::Target] {
                let profile = pane.pick(end).profile.clone();
                pane.choose_profile(end, profile, cx);
            }
            assert!(pane.opened.is_none());
            pane.proceed(cx);
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !(visited(&old_visits) && visited(&new_visits)) {
            assert!(
                std::time::Instant::now() < deadline,
                "the button did not connect"
            );
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Match, correct a renamed column, run, and see the difference, through
    /// the real SQLite services.
    #[gpui::test]
    fn a_renamed_column_is_corrected_and_checked(cx: &mut gpui::TestAppContext) {
        crate::ensure_test_tokio_runtime();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        cx.dispatcher.allow_parking();
        let dir = tempfile::tempdir().expect("tempdir");
        let old = sqlite(dir.path(), "old.db", SEED);
        let new = sqlite(
            dir.path(),
            "new.db",
            &SEED
                .replace("ORDERS", "orders")
                .replace("OLD_NAME", "new_name")
                .replace("'b'", "'B'"),
        );
        let services = sqlly_services::Services::new();
        let context = ToolDialogContext::new(old.clone(), services.clone());
        let router = ServiceRouter::new(services);
        let (view, cx) = cx.add_window_view(|window, cx| {
            MigrationCheckPane::with_profiles(context, router, vec![old, new.clone()], window, cx)
        });
        cx.run_until_parked();
        view.update(cx, |pane, cx| {
            assert!(pane.target.profile.is_none());
            assert!(pane.blocked().is_some());
            pane.choose_profile(End::Target, Some(new), cx);
            assert_eq!(pane.blocked(), None);
            pane.match_tables(None, cx);
        });
        wait(&view, cx, |pane| pane.stage == Stage::Plan);
        view.update(cx, |pane, cx| {
            let pair = &pane.plan.as_ref().unwrap().tables[0];
            assert_eq!(pair.skipped_source_columns, ["OLD_NAME"]);
            pane.show(Shows::Pair(0), cx);
        });
        cx.run_until_parked();
        view.update(cx, |pane, cx| {
            // One editor per source column, drawn from the live catalog.
            assert_eq!(pane.column_selects.len(), 3);
            edit::pair_column(pane.plan.as_mut().unwrap(), 0, "OLD_NAME", Some("new_name"));
            pane.plan_changed(cx);
            pane.start(Existing::Replace, cx);
        });
        wait(&view, cx, |pane| pane.stage == Stage::Done);
        view.read_with(cx, |pane, _| {
            let report = pane.report.as_ref().unwrap();
            assert_eq!(report.outcome, Outcome::Different);
            assert_eq!(report.tables[0].counts.changed, 1);
            assert!(report.tables[0].skipped_source_columns.is_empty());
            assert_eq!(pane.shows, Shows::Result(0));
            assert!(!progress_path(pane.plan.as_ref().unwrap()).unwrap().exists());
        });
    }

    /// The saved connection was pointed at another service after the plan was
    /// saved: what is opened, named and accepted is the service it has now.
    #[gpui::test]
    fn an_opened_plan_follows_the_connection_as_it_is_now(cx: &mut gpui::TestAppContext) {
        crate::ensure_test_tokio_runtime();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let new = sqlite(dir.path(), "new.db", SEED);
        let mut old = new.clone();
        old.id = Default::default();
        old.name = "old".into();
        old.server = "127.0.0.1".into();
        old.database_type = DatabaseType::Oracle;
        old.database = Some("SALES".into());
        let mut plan: Plan = serde_json::from_str(
            r#"{"version":1,"source":{"connection":"old","database":"SALES"},
                "target":{"connection":"new.db"},"tables":[]}"#,
        )
        .expect("plan");
        let accepted = doubt::acceptances(DoubtAbout::Redaction, &old, &new);
        plan.set_accepted(&accepted, true);

        old.database = Some("HR".into());
        let services = sqlly_services::Services::new();
        let context = ToolDialogContext::new(old.clone(), services.clone());
        let router = ServiceRouter::new(services);
        let (view, cx) = cx.add_window_view(|window, cx| {
            MigrationCheckPane::with_profiles(context, router, vec![old, new], window, cx)
        });
        view.update(cx, |pane, cx| {
            pane.adopt_plan(plan.clone(), cx);
            let (side, database) = pane.open_end(End::Source).expect("a side");
            assert_eq!(database, "HR");
            assert_eq!(side.profile.database.as_deref(), Some("HR"));
            let (target, _) = pane.open_end(End::Target).expect("a side");
            let now = doubt::acceptance(
                DoubtAbout::Redaction,
                Some(SideName::Source),
                &side.profile,
                &target.profile,
            );
            assert!(!plan.accepts(&now), "accepted for another service");
        });
    }

    #[test]
    fn rule_choices_survive_a_round_trip() {
        let mut plan = Plan::from_json(
            r#"{"version":1,"source":{"connection":"a"},"target":{"connection":"b"},
                "tables":[{"source":{"table":"t"},"target":{"table":"t"},
                "columns":[{"source":"a","target":"a"}]}]}"#,
        )
        .expect("a plan by hand");
        for rule in RULES {
            for at in 0..rule.labels().len() {
                rule.apply(&mut plan, at);
                assert_eq!(rule.position(&plan), Some(at));
            }
        }
    }
}

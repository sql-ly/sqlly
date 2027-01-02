//! Cross-connection table data transfer wizard — pick source tables, target
//! connection/database/schema, mode and casing, then run with progress.

#[cfg(target_arch = "wasm32")]
use crate::wasm_tokio as tokio;

use std::collections::{BTreeSet, HashSet};
use std::time::Instant;

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::connection::ConnectionRoute;
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use sqlly_services::metadata::{BulkColumnRow, ForeignKeyRow};
use sqlly_services::{
    NameCasing, TransferCancel, TransferMode, TransferOutcome, TransferPlan, TransferProgress,
    TransferTable, chosen_parents, metadata::PrimaryKeyRow, ordered_tables, route_label,
    schema_is_database, statements_for,
};

#[cfg(not(target_arch = "wasm32"))]
use sqlly_services::{open_sink, run_transfer};

use crate::app::StatusLevel;
use crate::connection::ConnectionStore;
use crate::dialog::{Dialog, DialogFrame};
use crate::mutation_review::SafetyFeatures;
use crate::service_router::ServiceRouter;
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent};

const MAX_TRANSFER_PROFILES: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
struct TableEntry {
    schema: Option<String>,
    name: String,
    key: TableKey,
}

impl TableEntry {
    fn label(&self) -> String {
        match &self.schema {
            Some(schema) if !schema.is_empty() => format!("{schema}.{}", self.name),
            _ => self.name.clone(),
        }
    }
}

/// Schema and name exactly as the server lists them: `Orders` and `orders`
/// can be two tables.
type TableKey = (String, String);

fn table_key(schema: Option<&str>, name: &str) -> TableKey {
    (schema.unwrap_or("").to_string(), name.to_string())
}

fn profile_label(profile: &ConnectionProfile) -> String {
    let id = profile.id.0.to_string();
    format!(
        "{} · {} · {}:{} · {}",
        profile.name,
        profile.database_type.display_name(),
        profile.server,
        profile.port,
        &id[..8]
    )
}

fn database_list_sql(database_type: DatabaseType) -> Option<&'static str> {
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
        ConnectionKind::ClickHouseHttp => Some(
            "SELECT name FROM system.databases WHERE name NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema') ORDER BY name",
        ),
        ConnectionKind::SqliteFile => None,
        ConnectionKind::DuckDbFile => None,
        _ => None,
    }
}

/// Default target schema input per engine (mirrors import/export).
pub fn default_target_schema(db: DatabaseType) -> &'static str {
    match db {
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase => "dbo",
        DatabaseType::Postgres => "public",
        _ => "",
    }
}

fn localized_mode_label(mode: TransferMode) -> String {
    let key = match mode {
        TransferMode::CreateTable => "results.data_transfer.mode_create_table",
        TransferMode::Append => "results.data_transfer.mode_append",
        TransferMode::TruncateThenInsert => "results.data_transfer.mode_truncate_insert",
        TransferMode::UpsertOnPrimaryKey => "results.data_transfer.mode_upsert",
    };
    crate::localization::text(key)
}

fn localized_casing_label(casing: NameCasing) -> String {
    let key = match casing {
        NameCasing::AsIs => "results.data_transfer.casing_keep",
        NameCasing::Lower => "results.data_transfer.casing_lower",
        NameCasing::Upper => "results.data_transfer.casing_upper",
    };
    crate::localization::text(key)
}

/// Modes in the order of the mode select's labels.
const MODE_CHOICES: [TransferMode; 4] = [
    TransferMode::CreateTable,
    TransferMode::Append,
    TransferMode::TruncateThenInsert,
    TransferMode::UpsertOnPrimaryKey,
];

/// Casings in the order of the casing select's labels.
const CASING_CHOICES: [NameCasing; 3] = [NameCasing::AsIs, NameCasing::Lower, NameCasing::Upper];

fn mode_from_row(row: Option<usize>) -> TransferMode {
    row.and_then(|row| MODE_CHOICES.get(row).copied())
        .unwrap_or(TransferMode::CreateTable)
}

fn casing_from_row(row: Option<usize>) -> NameCasing {
    row.and_then(|row| CASING_CHOICES.get(row).copied())
        .unwrap_or(NameCasing::AsIs)
}

/// Returns an error line when source and target routes describe the same table
/// set (same profile, database, and schema).
pub fn same_source_and_target_error(
    source_profile_id: uuid::Uuid,
    target_profile_id: uuid::Uuid,
    source_db: &str,
    target_db: &str,
    target_schema: &str,
    selected: &[(Option<String>, String)],
) -> Option<String> {
    if source_profile_id != target_profile_id || source_db.trim() != target_db.trim() {
        return None;
    }
    if selected.is_empty() {
        return None;
    }
    let target_schema = target_schema.trim();
    let overlaps = selected.iter().any(|(schema, _name)| {
        let source_schema = schema.as_deref().unwrap_or("").trim();
        source_schema.eq_ignore_ascii_case(target_schema)
            || (source_schema.is_empty() && target_schema.is_empty())
    });
    overlaps.then(|| crate::localization::text("results.data_transfer.same_source_and_target"))
}

/// Build a transfer plan from source metadata and the checked table keys
/// (schema and name, exactly).
#[allow(clippy::too_many_arguments)]
pub fn plan_from_selection(
    source: DatabaseType,
    target: DatabaseType,
    target_schema: Option<String>,
    mode: TransferMode,
    casing: NameCasing,
    selected_keys: &BTreeSet<TableKey>,
    columns: &[BulkColumnRow],
    primary_keys: &[PrimaryKeyRow],
    foreign_keys: &[ForeignKeyRow],
) -> TransferPlan {
    let chosen: Vec<(&str, &str)> = selected_keys
        .iter()
        .map(|(schema, name)| (schema.as_str(), name.as_str()))
        .collect();
    let mut tables = Vec::new();
    for &(schema, name) in &chosen {
        let mut table_columns: Vec<_> = columns
            .iter()
            .filter(|row| row.schema == schema && row.object == name)
            .map(|row| {
                let pk_ordinal = primary_keys
                    .iter()
                    .find(|pk| pk.schema == schema && pk.table == name && pk.column == row.column)
                    .map(|pk| pk.key_ordinal);
                sqlly_services::TransferColumn {
                    name: row.column.clone(),
                    source_type: row.type_name.clone().unwrap_or_default(),
                    nullable: row.nullable.unwrap_or(true),
                    is_identity: row.is_identity,
                    pk_ordinal,
                }
            })
            .collect();
        table_columns.sort_by(|a, b| {
            a.pk_ordinal
                .unwrap_or(i64::MAX)
                .cmp(&b.pk_ordinal.unwrap_or(i64::MAX))
                .then_with(|| a.name.cmp(&b.name))
        });

        tables.push(TransferTable {
            schema: (!schema.is_empty()).then(|| schema.to_string()),
            name: name.to_string(),
            columns: table_columns,
            depends_on: chosen_parents((schema, name), &chosen, foreign_keys),
        });
    }

    TransferPlan {
        source,
        target,
        target_schema,
        mode,
        casing,
        tables,
    }
}

/// What the fields of the dialog say. The plan on screen and the run are both
/// made from this, so they cannot differ.
#[derive(Clone)]
struct Chosen {
    schema: Option<String>,
    mode: TransferMode,
    casing: NameCasing,
    tables: BTreeSet<TableKey>,
}

impl Chosen {
    fn plan(
        &self,
        source: DatabaseType,
        target: DatabaseType,
        columns: &[BulkColumnRow],
        primary_keys: &[PrimaryKeyRow],
        foreign_keys: &[ForeignKeyRow],
    ) -> TransferPlan {
        plan_from_selection(
            source,
            target,
            self.schema.clone(),
            self.mode,
            self.casing,
            &self.tables,
            columns,
            primary_keys,
            foreign_keys,
        )
    }
}

/// How many tables the plan summary lists one by one.
const MOST_ROUTES: usize = 20;

/// One line per table, `source → target`, as the statements name them.
fn route_lines(plan: &TransferPlan, target_db: &str) -> Vec<String> {
    let tables = plan.tables.iter();
    tables
        .map(|table| route_label(plan, table, target_db))
        .collect()
}

pub fn collect_plan_warnings(plan: &TransferPlan) -> Vec<String> {
    let mut warnings = Vec::new();
    let (_, order_warnings) = ordered_tables(plan);
    warnings.extend(order_warnings.into_iter().map(crate::localization::message));
    for table in &plan.tables {
        match statements_for(plan, table) {
            Ok(stmts) => {
                warnings.extend(stmts.warnings.into_iter().map(crate::localization::message))
            }
            Err(message) => warnings.push(crate::localization::message(message)),
        }
    }
    warnings.sort();
    warnings.dedup();
    warnings
}

#[allow(clippy::too_many_arguments)]
pub fn summary_text(
    selected_count: usize,
    target_profile: &str,
    target_db: &str,
    target_schema: &str,
    mode: TransferMode,
    routes: &[String],
    warnings: &[String],
    gate_error: Option<&str>,
) -> String {
    let count = selected_count.to_string();
    let target = if target_schema.is_empty() {
        crate::localization::format(
            if selected_count == 1 {
                "results.data_transfer.plan_target_database_one"
            } else {
                "results.data_transfer.plan_target_database"
            },
            &[
                ("table_count", count.as_str()),
                ("profile_name", target_profile),
                ("database_name", target_db),
            ],
        )
    } else {
        crate::localization::format(
            if selected_count == 1 {
                "results.data_transfer.plan_target_summary_one"
            } else {
                "results.data_transfer.plan_target_summary"
            },
            &[
                ("table_count", count.as_str()),
                ("profile_name", target_profile),
                ("database_name", target_db),
                ("schema_name", target_schema),
            ],
        )
    };
    let mut lines = vec![
        target,
        crate::localization::format(
            "results.data_transfer.plan_mode",
            &[("mode", &localized_mode_label(mode))],
        ),
        crate::localization::text("results.data_transfer.plan_row_estimate_unknown"),
    ];
    lines.extend(routes.iter().take(MOST_ROUTES).cloned());
    if routes.len() > MOST_ROUTES {
        lines.push("…".into());
    }
    for warning in warnings {
        lines.push(warning.clone());
    }
    if let Some(error) = gate_error {
        lines.push(error.to_string());
    }
    lines.join("\n")
}

/// For a transfer whose worker is gone without a word, as after a panic.
#[cfg(not(target_arch = "wasm32"))]
fn cut_short() -> sqlly_core::DisplayMessage {
    sqlly_core::DisplayMessage::new(
        "results.data_transfer.failed_status",
        "Data transfer failed",
    )
}

fn format_outcome_summary(
    plan: &TransferPlan,
    target_db: &str,
    outcome: &TransferOutcome,
) -> String {
    let mut lines = vec![
        crate::localization::format(
            "results.data_transfer.outcome_mode",
            &[("mode", &localized_mode_label(plan.mode))],
        ),
        crate::localization::format(
            "results.data_transfer.outcome_target_engine",
            &[("engine_name", plan.target.display_name())],
        ),
    ];
    if outcome.tables.is_empty() {
        lines.push(crate::localization::text(
            "results.data_transfer.outcome_no_tables",
        ));
    } else {
        lines.push(crate::localization::text(
            "results.data_transfer.outcome_tables_heading",
        ));
        for (table, rows) in &outcome.tables {
            let mut routes = route_lines(plan, target_db).into_iter();
            let route = routes.find(|route| {
                let mut ends = route.split(" → ");
                ends.next().is_some_and(|source| source == table)
            });
            let table = route.as_ref().unwrap_or(table);
            lines.push(crate::localization::format(
                "results.data_transfer.outcome_table_rows",
                &[("table_name", table), ("row_count", &rows.to_string())],
            ));
        }
    }
    for warning in &outcome.warnings {
        lines.push(crate::localization::format(
            "results.data_transfer.outcome_warning",
            &[("warning", &crate::localization::message(warning))],
        ));
    }
    if let Some(error) = &outcome.error {
        lines.push(crate::localization::format(
            "results.data_transfer.outcome_error",
            &[("error", &crate::localization::message(error))],
        ));
    }
    if outcome.cancelled {
        lines.push(crate::localization::text(
            "results.data_transfer.outcome_cancelled",
        ));
    }
    lines.join("\n")
}

fn target_route_error(profile: &ConnectionProfile) -> Option<String> {
    if matches!(profile.route, ConnectionRoute::ViaRelay { .. }) {
        Some(crate::localization::text(
            "results.data_transfer.direct_target_required",
        ))
    } else {
        None
    }
}

fn mutations_allowed(safety: &SafetyFeatures) -> bool {
    !safety.selects_only()
}

fn target_writes_error(profile: &ConnectionProfile) -> Option<String> {
    let store = ConnectionStore::global();
    let safety = SafetyFeatures::effective_for_profile(profile, store);
    if safety.require_approved_changes && !safety.only_allow_select {
        return Some(crate::mutation_review::approved_changes_refusal());
    }
    if !mutations_allowed(&safety) {
        return Some(crate::localization::format(
            "results.data_transfer.writes_disabled_safety",
            &[("profile_name", &profile.name)],
        ));
    }
    if safety
        .production_guard()
        .forces_select_only(None, Instant::now())
    {
        return Some(crate::localization::format(
            "results.data_transfer.writes_disabled_production",
            &[("profile_name", &profile.name)],
        ));
    }
    None
}

impl EventEmitter<ToolDialogEvent> for DataTransferPane {}

pub struct DataTransferPane {
    router: ServiceRouter,
    profiles: Vec<ConnectionProfile>,
    source_profile: Option<ConnectionProfile>,
    target_profile: Option<ConnectionProfile>,
    source_profile_select: Entity<SelectState<Vec<String>>>,
    target_profile_select: Entity<SelectState<Vec<String>>>,
    source_databases: Vec<String>,
    target_databases: Vec<String>,
    source_databases_loading: bool,
    target_databases_loading: bool,
    source_db: Option<String>,
    target_db: Option<String>,
    source_database_select: Entity<SelectState<Vec<String>>>,
    target_database_select: Entity<SelectState<Vec<String>>>,
    target_schema_input: Entity<InputState>,
    target_schema: String,
    /// The schema SQLly put into the field.
    filled_schema: String,
    mode_select: Entity<SelectState<Vec<String>>>,
    casing_select: Entity<SelectState<Vec<String>>>,
    mode: TransferMode,
    casing: NameCasing,
    /// Plan and target database of the run in progress.
    started: Option<(TransferPlan, String)>,
    tables: Vec<TableEntry>,
    /// Of the tables in the list, so that the plan names what a type changes.
    columns: Vec<BulkColumnRow>,
    primary_keys: Vec<PrimaryKeyRow>,
    tables_loading: bool,
    selected: HashSet<TableKey>,
    running: bool,
    progress_table: Option<String>,
    progress_rows: u64,
    progress_index: usize,
    progress_total: usize,
    cancel: TransferCancel,
    plan_warnings: Vec<String>,
    plan_routes: Vec<String>,
    error: Option<String>,
    last_summary: Option<String>,
    selects_dirty: bool,
    tables_generation: u64,
    source_database_generation: u64,
    target_database_generation: u64,
    frame: DialogFrame,
    /// True once the pane is popped out into its own OS window: the window
    /// boundary is the dialog boundary, and close tears the window down.
    windowed: bool,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

enum TransferSide {
    Source,
    Target,
}

impl DataTransferPane {
    pub fn is_running(&self) -> bool {
        self.running
    }

    pub fn new(
        context: ToolDialogContext,
        router: ServiceRouter,
        preselect: Option<(Option<String>, Option<String>, String)>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let mut profiles = ConnectionStore::global()
            .list()
            .into_iter()
            .filter(|profile| {
                crate::capabilities::admin_tool(
                    profile.database_type,
                    crate::capabilities::AdminTool::DataTransfer,
                )
                .is_available()
            })
            .take(MAX_TRANSFER_PROFILES)
            .collect::<Vec<_>>();
        if !profiles
            .iter()
            .any(|profile| profile.id == context.profile.id)
        {
            profiles.push(context.profile.clone());
        }
        profiles.sort_by_key(profile_label);

        let source_profile = profiles
            .iter()
            .find(|profile| profile.id == context.profile.id)
            .cloned();
        let target_profile = profiles
            .iter()
            .find(|profile| Some(profile.id) != source_profile.as_ref().map(|source| source.id))
            .cloned()
            .or_else(|| source_profile.clone())
            .map(|profile| ConnectionStore::global().with_its_tunnel(profile));

        let (preselect_db, preselect_schema, preselect_table) =
            preselect.unwrap_or((None, None, String::new()));

        let source_profile_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let target_profile_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let source_database_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let target_database_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let mode_select = cx.new(|cx| {
            SelectState::new(
                MODE_CHOICES.map(localized_mode_label).to_vec(),
                None,
                window,
                cx,
            )
        });
        let casing_select = cx.new(|cx| {
            SelectState::new(
                CASING_CHOICES.map(localized_casing_label).to_vec(),
                None,
                window,
                cx,
            )
        });

        let default_schema = target_profile
            .as_ref()
            .map(|profile| default_target_schema(profile.database_type).to_string())
            .unwrap_or_default();
        let preselect_table_key = if preselect_table.is_empty() {
            None
        } else {
            Some(
                preselect_schema
                    .as_ref()
                    .filter(|schema| !schema.is_empty())
                    .map(|schema| table_key(Some(schema.as_str()), &preselect_table))
                    .unwrap_or_else(|| table_key(None, &preselect_table)),
            )
        };
        let target_schema = preselect_schema
            .filter(|schema| !schema.is_empty())
            // There it is the name of the source's database.
            .filter(|_| {
                let sides = [&source_profile, &target_profile];
                let mut engines = sides.into_iter().flatten();
                !engines.any(|profile| schema_is_database(profile.database_type))
            })
            .unwrap_or_else(|| default_schema.clone());
        let target_schema_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(&target_schema, window, cx);
            state
        });

        let subscriptions = vec![
            cx.subscribe_in(
                &source_profile_select,
                window,
                |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let before = this.source_profile.as_ref().map(|profile| profile.id);
                    this.source_profile = value
                        .as_ref()
                        .and_then(|label| {
                            this.profiles
                                .iter()
                                .find(|profile| profile_label(profile) == label.as_str())
                        })
                        .cloned();
                    // Another connection has other databases.
                    if before != this.source_profile.as_ref().map(|profile| profile.id) {
                        this.source_db = None;
                        this.source_databases.clear();
                        this.selects_dirty = true;
                    }
                    this.invalidate_tables();
                    this.load_databases(TransferSide::Source, cx);
                    this.refresh_plan_preview(cx);
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &target_profile_select,
                window,
                |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    let before = this.target_profile.as_ref().map(|profile| profile.id);
                    this.target_profile = value
                        .as_ref()
                        .and_then(|label| {
                            this.profiles
                                .iter()
                                .find(|profile| profile_label(profile) == label.as_str())
                        })
                        // As it is saved now, not as when the pane opened.
                        .map(|p| ConnectionStore::global().picked(p));
                    if let Some(picked) = this.target_profile.clone() {
                        this.list_as_saved(&picked, cx);
                    }
                    if before != this.target_profile.as_ref().map(|profile| profile.id) {
                        this.target_db = None;
                        this.target_databases.clear();
                        this.fill_schema();
                    }
                    this.load_databases(TransferSide::Target, cx);
                    this.refresh_plan_preview(cx);
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &source_database_select,
                window,
                |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    this.source_db = value.as_ref().map(|value| value.to_string());
                    this.invalidate_tables();
                    this.load_tables(cx);
                    this.refresh_plan_preview(cx);
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &target_database_select,
                window,
                |this: &mut Self, _, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    this.target_db = value.as_ref().map(|value| value.to_string());
                    this.follow_target_database();
                    this.refresh_plan_preview(cx);
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &target_schema_input,
                window,
                |this: &mut Self, state, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        this.target_schema = state.read(cx).value().to_string();
                        this.refresh_plan_preview(cx);
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &mode_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    this.mode = if value.is_some() {
                        mode_from_row(select.read(cx).selected_index(cx).map(|ix| ix.row))
                    } else {
                        this.selects_dirty = true;
                        TransferMode::CreateTable
                    };
                    this.refresh_plan_preview(cx);
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &casing_select,
                window,
                |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    this.casing = if value.is_some() {
                        casing_from_row(select.read(cx).selected_index(cx).map(|ix| ix.row))
                    } else {
                        this.selects_dirty = true;
                        NameCasing::AsIs
                    };
                    this.refresh_plan_preview(cx);
                    cx.notify();
                },
            ),
        ];

        let mut this = Self {
            router,
            profiles,
            source_profile,
            target_profile,
            source_profile_select,
            target_profile_select,
            // The field shows it while the list loads.
            source_databases: preselect_db.iter().cloned().collect(),
            target_databases: Vec::new(),
            source_databases_loading: false,
            target_databases_loading: false,
            source_db: preselect_db,
            target_db: None,
            source_database_select,
            target_database_select,
            target_schema_input,
            filled_schema: target_schema.clone(),
            target_schema,
            mode_select,
            casing_select,
            mode: TransferMode::CreateTable,
            casing: NameCasing::AsIs,
            started: None,
            tables: Vec::new(),
            columns: Vec::new(),
            primary_keys: Vec::new(),
            tables_loading: false,
            selected: HashSet::new(),
            running: false,
            progress_table: None,
            progress_rows: 0,
            progress_index: 0,
            progress_total: 0,
            cancel: TransferCancel::default(),
            plan_warnings: Vec::new(),
            plan_routes: Vec::new(),
            error: None,
            last_summary: None,
            selects_dirty: true,
            tables_generation: 0,
            source_database_generation: 0,
            target_database_generation: 0,
            frame: DialogFrame::new(Theme::scaled(860.0), Theme::scaled(640.0)),
            windowed: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
        };

        if let Some(key) = preselect_table_key {
            this.selected.insert(key);
        }

        this.load_databases(TransferSide::Source, cx);
        this.load_databases(TransferSide::Target, cx);
        this.load_tables(cx);
        this
    }

    pub fn take_last_summary(&mut self) -> Option<String> {
        self.last_summary.take()
    }

    /// The lists name the address that the picked target connects to, and the
    /// source uses it too when it is the same connection.
    fn list_as_saved(&mut self, picked: &ConnectionProfile, cx: &mut Context<Self>) {
        for listed in self.profiles.iter_mut().filter(|p| p.id == picked.id) {
            *listed = picked.clone();
        }
        self.selects_dirty = true;
        let Some(shown) = self.source_profile.as_mut().filter(|p| p.id == picked.id) else {
            return;
        };
        let mut now = picked.clone();
        now.database = shown.database.clone();
        if *shown != now {
            *shown = now;
            self.invalidate_tables();
            self.load_databases(TransferSide::Source, cx);
        }
    }

    fn invalidate_tables(&mut self) {
        self.tables_generation += 1;
        self.tables.clear();
        self.columns.clear();
        self.primary_keys.clear();
        self.tables_loading = false;
    }

    /// Whether the target's schemas are its databases.
    fn schema_is_target_database(&self) -> bool {
        let target = self.target_profile.as_ref();
        target.is_some_and(|target| schema_is_database(target.database_type))
    }

    /// Suggest a schema for the target, unless the field holds something the
    /// person typed.
    fn fill_schema(&mut self) {
        self.selects_dirty = true;
        if self.target_schema != self.filled_schema {
            return;
        }
        let database = self.schema_is_target_database();
        self.filled_schema = match &self.target_profile {
            Some(_) if database => self.target_db.clone().unwrap_or_default(),
            Some(target) => default_target_schema(target.database_type).to_string(),
            None => String::new(),
        };
        self.target_schema = self.filled_schema.clone();
    }

    fn follow_target_database(&mut self) {
        if self.schema_is_target_database() {
            self.fill_schema();
        }
    }

    fn chosen(&self) -> Chosen {
        Chosen {
            // An empty field means the target database too, and naming it holds
            // when startup SQL changes to another one.
            schema: match self.target_schema.trim() {
                "" if self.schema_is_target_database() => self.target_db.clone(),
                "" => None,
                schema => Some(schema.to_string()),
            },
            mode: self.mode,
            casing: self.casing,
            tables: self.selected.iter().cloned().collect(),
        }
    }

    /// The plan as the dialog shows it, with columns once they are loaded.
    fn chosen_plan(&self) -> TransferPlan {
        let engine = |profile: &Option<ConnectionProfile>| {
            let profile = profile.as_ref();
            profile.map_or(DatabaseType::SqlServer, |profile| profile.database_type)
        };
        let (source, target) = (engine(&self.source_profile), engine(&self.target_profile));
        self.chosen()
            .plan(source, target, &self.columns, &self.primary_keys, &[])
    }

    /// Every chosen table is in the list on screen. It may still be loading
    /// for another database, or have failed to load.
    fn chosen_tables_are_listed(&self) -> bool {
        let mut chosen = self.selected.iter();
        !self.tables_loading && chosen.all(|key| self.tables.iter().any(|table| table.key == *key))
    }

    fn selected_table_pairs(&self) -> Vec<(Option<String>, String)> {
        self.selected
            .iter()
            .filter_map(|key| {
                self.tables
                    .iter()
                    .find(|table| table.key == *key)
                    .map(|table| (table.schema.clone(), table.name.clone()))
            })
            .collect()
    }

    /// Database and schema the statements write to. An engine whose schemas
    /// are databases has only the database, which a typed schema overrides.
    fn target_place<'a>(&'a self, target_db: &'a str) -> (&'a str, &'a str) {
        let schema = self.target_schema.trim();
        let target = self.target_profile.as_ref();
        match target.is_some_and(|target| schema_is_database(target.database_type)) {
            true if schema.is_empty() => (target_db, ""),
            true => (schema, ""),
            false => (target_db, schema),
        }
    }

    fn gate_error(&self) -> Option<String> {
        let (Some(source_profile), Some(target_profile), Some(source_db), Some(target_db)) = (
            self.source_profile.as_ref(),
            self.target_profile.as_ref(),
            self.source_db.as_ref(),
            self.target_db.as_ref(),
        ) else {
            return None;
        };
        // The connection may have been protected or deleted since the pane
        // opened.
        let Some(target_profile) = ConnectionStore::global().current(target_profile) else {
            return Some(crate::localization::text(
                "results.data_transfer.target_gone",
            ));
        };
        if let Some(error) = target_route_error(&target_profile) {
            return Some(error);
        }
        if let Some(error) = target_writes_error(&target_profile) {
            return Some(error);
        }
        let (target_db, schema) = self.target_place(target_db);
        // There the source's schema is its database too.
        let schema = match schema_is_database(target_profile.database_type) {
            true => target_db,
            false => schema,
        };
        same_source_and_target_error(
            source_profile.id.0,
            target_profile.id.0,
            source_db,
            target_db,
            schema,
            &self.selected_table_pairs(),
        )
    }

    fn refresh_plan_preview(&mut self, cx: &mut gpui::Context<Self>) {
        let _ = cx;
        self.plan_warnings.clear();
        self.plan_routes.clear();
        if self.selected.is_empty() {
            return;
        }
        if self.source_profile.is_none() || self.target_profile.is_none() {
            return;
        }
        let plan = self.chosen_plan();
        self.plan_routes = route_lines(&plan, self.target_db.as_deref().unwrap_or_default());
        self.plan_warnings = collect_plan_warnings(&plan);
        let typed = self.target_schema.trim();
        if let Some(target_db) = self.target_db.as_deref()
            && self.schema_is_target_database()
            && !typed.is_empty()
            && typed != target_db
        {
            let note = crate::localization::format(
                "results.data_transfer.schema_is_another_database",
                &[("schema_name", typed), ("database_name", target_db)],
            );
            self.plan_warnings.insert(0, note);
        }
    }

    fn load_databases(&mut self, side: TransferSide, cx: &mut gpui::Context<Self>) {
        let profile = match side {
            TransferSide::Source => self.source_profile.clone(),
            TransferSide::Target => self.target_profile.clone(),
        };
        let Some(profile) = profile else { return };
        let generation = match side {
            TransferSide::Source => {
                self.source_database_generation += 1;
                self.source_databases_loading = true;
                self.source_database_generation
            }
            TransferSide::Target => {
                self.target_database_generation += 1;
                self.target_databases_loading = true;
                self.target_database_generation
            }
        };
        let Some(sql) = database_list_sql(profile.database_type) else {
            let database = profile
                .database
                .clone()
                .unwrap_or_else(|| profile.server.clone());
            self.apply_databases(side, generation, vec![database], None, cx);
            return;
        };
        let context = ToolDialogContext::new(profile.clone(), self.router.services_for(&profile));
        crate::tool_dialog::run_query(&context, sql.to_string(), cx, move |this, outcome, cx| {
            let databases = outcome
                .sets
                .first()
                .map(|set| {
                    set.rows
                        .iter()
                        .filter_map(|row| match row.first() {
                            Some(CellValue::String(value)) => Some(value.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            this.apply_databases(side, generation, databases, outcome.error, cx);
        });
    }

    fn apply_databases(
        &mut self,
        side: TransferSide,
        generation: u64,
        databases: Vec<String>,
        error: Option<String>,
        cx: &mut gpui::Context<Self>,
    ) {
        let (current_generation, loading, values, selected, profile) = match side {
            TransferSide::Source => (
                &self.source_database_generation,
                &mut self.source_databases_loading,
                &mut self.source_databases,
                &mut self.source_db,
                self.source_profile.as_ref(),
            ),
            TransferSide::Target => (
                &self.target_database_generation,
                &mut self.target_databases_loading,
                &mut self.target_databases,
                &mut self.target_db,
                self.target_profile.as_ref(),
            ),
        };
        if *current_generation != generation {
            return;
        }
        *loading = false;
        if let Some(error) = error {
            self.error = Some(crate::localization::format(
                "results.data_transfer.database_list_failed",
                &[
                    (
                        "profile_name",
                        profile.map(|profile| profile.name.as_str()).unwrap_or(""),
                    ),
                    ("error", &error),
                ],
            ));
        } else {
            *values = databases;
            if selected.is_none() {
                *selected = profile
                    .and_then(|profile| profile.database.clone())
                    .filter(|database| values.contains(database))
                    .or_else(|| values.first().cloned());
            }
            // The field shows what is used, also when the list leaves it out.
            if let Some(held) = selected.as_ref().filter(|held| !values.contains(held)) {
                values.push(held.clone());
            }
            self.error = None;
        }
        self.selects_dirty = true;
        match side {
            TransferSide::Source => self.load_tables(cx),
            TransferSide::Target => self.follow_target_database(),
        }
        self.refresh_plan_preview(cx);
        cx.notify();
    }

    fn load_tables(&mut self, cx: &mut gpui::Context<Self>) {
        let (Some(mut profile), Some(database)) =
            (self.source_profile.clone(), self.source_db.clone())
        else {
            return;
        };
        profile.database = Some(database.clone());
        self.tables_loading = true;
        self.tables_generation += 1;
        let generation = self.tables_generation;
        let services = self.router.services_for(&profile);
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Vec<TableEntry>, String>>(1);
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let outcome = services
                        .metadata
                        .list_tables(&profile, &database, None)
                        .await
                        .map(|nodes| {
                            nodes
                                .into_iter()
                                .filter(|node| matches!(node.kind, sqlly_core::ObjectKind::Table))
                                .map(|node| {
                                    let schema = node.schema.filter(|s| !s.is_empty());
                                    let key = table_key(schema.as_deref(), &node.name);
                                    TableEntry {
                                        schema,
                                        name: node.name,
                                        key,
                                    }
                                })
                                .collect::<Vec<_>>()
                        })
                        .map_err(|error| error.to_string());
                    let _ = tx.send(outcome).await;
                })
                .await
                .ok();
        })
        .detach();

        let async_cx = cx.to_async();
        let weak_self = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            if let Some(outcome) = rx.recv().await {
                let mut cx = async_cx.clone();
                weak_self
                    .update(&mut cx, |this, cx| {
                        this.apply_tables(generation, outcome, cx);
                    })
                    .ok();
            }
        })
        .detach();
    }

    fn apply_tables(
        &mut self,
        generation: u64,
        outcome: Result<Vec<TableEntry>, String>,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.tables_generation != generation {
            return;
        }
        self.tables_loading = false;
        match outcome {
            Ok(tables) => {
                self.tables = tables;
                self.selected
                    .retain(|key| self.tables.iter().any(|t| t.key == *key));
                self.error = None;
                self.load_columns(cx);
            }
            Err(message) => {
                self.error = Some(message);
                self.tables.clear();
            }
        }
        self.refresh_plan_preview(cx);
        cx.notify();
    }

    /// For the plan only: a run reads the columns itself and reports what goes
    /// wrong there.
    fn load_columns(&mut self, cx: &mut gpui::Context<Self>) {
        self.columns.clear();
        self.primary_keys.clear();
        let (Some(mut profile), Some(database)) =
            (self.source_profile.clone(), self.source_db.clone())
        else {
            return;
        };
        profile.database = Some(database.clone());
        let generation = self.tables_generation;
        let services = self.router.services_for(&profile);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        cx.background_spawn(async move {
            let load = async move {
                let metadata = &services.metadata;
                let columns = metadata.list_full_columns(&profile, &database).await;
                let keys = metadata.list_primary_keys(&profile, &database).await;
                if let (Ok(columns), Ok(keys)) = (columns, keys) {
                    let _ = tx.send((columns, keys)).await;
                }
            };
            crate::tokio_handle().spawn(load).await.ok();
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let Some((columns, primary_keys)) = rx.recv().await else {
                return;
            };
            this.update(cx, |this, cx| {
                if this.tables_generation == generation {
                    this.columns = columns;
                    this.primary_keys = primary_keys;
                    this.refresh_plan_preview(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn toggle_table(&mut self, key: &TableKey, checked: bool, cx: &mut gpui::Context<Self>) {
        if checked {
            self.selected.insert(key.clone());
        } else {
            self.selected.remove(key);
        }
        self.refresh_plan_preview(cx);
        cx.notify();
    }

    fn run_enabled(&self) -> bool {
        !self.running
            && !self.selected.is_empty()
            && self.chosen_tables_are_listed()
            && self.source_profile.is_some()
            && self.target_profile.is_some()
            && self.source_db.is_some()
            && self.target_db.is_some()
            && self.gate_error().is_none()
            && self.error.is_none()
    }

    fn run_transfer(&mut self, cx: &mut gpui::Context<Self>) {
        if !self.run_enabled() {
            return;
        }

        #[cfg(target_arch = "wasm32")]
        {
            self.error = Some(crate::localization::text(
                "results.data_transfer.browser_unavailable",
            ));
            cx.notify();
            return;
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(mut source_profile) = self.source_profile.clone() else {
                return;
            };
            let Some(mut target_profile) = self
                .target_profile
                .as_ref()
                .and_then(|held| ConnectionStore::global().current(held))
            else {
                return;
            };
            let Some(source_db) = self.source_db.clone() else {
                return;
            };
            let Some(target_db) = self.target_db.clone() else {
                return;
            };
            source_profile.database = Some(source_db.clone());
            target_profile.database = Some(target_db.clone());

            let mut tables: Vec<String> = self
                .selected
                .iter()
                .map(|(schema, name)| match schema.as_str() {
                    "" => name.clone(),
                    schema => format!("{schema}.{name}"),
                })
                .collect();
            tables.sort();
            let what = format!("transfer to {}: {}", target_profile.name, tables.join(", "));
            let admitted = crate::app::production_rules::admit_export(
                &source_profile,
                &what,
                cx,
                |_, message, cx| {
                    cx.emit(ToolDialogEvent::Status {
                        level: StatusLevel::Error,
                        message,
                    });
                },
            );
            let export = match admitted {
                Ok(export) => export,
                Err(refusal) => {
                    self.error = Some(refusal);
                    cx.notify();
                    return;
                }
            };

            let chosen = self.chosen();
            self.started = Some((self.chosen_plan(), target_db.clone()));
            let source_services = self.router.services_for(&source_profile);
            let cancel = TransferCancel::default();
            self.cancel = cancel.clone();
            self.running = true;
            self.progress_table = None;
            self.progress_rows = 0;
            self.error = None;

            let running = crate::quit_question::begin_job("results.data_transfer.dialog_title", cx);
            let (plan_tx, mut plan_rx) =
                tokio::sync::mpsc::channel::<Result<TransferPlan, String>>(1);
            let (progress_tx, progress_rx) = tokio::sync::mpsc::channel::<TransferProgress>(64);

            cx.background_spawn({
                let source_services = source_services.clone();
                let source_profile = source_profile.clone();
                async move {
                    crate::tokio_handle()
                        .spawn(async move {
                            let outcome = async {
                                export.admit().await?;
                                let columns = source_services
                                    .metadata
                                    .list_full_columns(&source_profile, &source_db)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let primary_keys = source_services
                                    .metadata
                                    .list_primary_keys(&source_profile, &source_db)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let foreign_keys = source_services
                                    .metadata
                                    .list_foreign_keys(&source_profile, &source_db)
                                    .await
                                    .map_err(|e| e.to_string())?;
                                Ok(chosen.plan(
                                    source_profile.database_type,
                                    target_profile.database_type,
                                    &columns,
                                    &primary_keys,
                                    &foreign_keys,
                                ))
                            }
                            .await;
                            let _ = plan_tx.send(outcome).await;
                        })
                        .await
                        .ok();
                }
            })
            .detach();

            let from = format!("{}: {}", source_profile.name, tables.join(", "));
            let async_cx = cx.to_async();
            let weak_self = cx.weak_entity();
            cx.spawn(async move |_this, _cx| {
                let plan = match plan_rx.recv().await {
                    Some(Ok(plan)) => plan,
                    Some(Err(message)) => {
                        let mut cx = async_cx.clone();
                        weak_self
                            .update(&mut cx, |this, cx| {
                                this.running = false;
                                this.error = Some(message);
                                cx.notify();
                            })
                            .ok();
                        return;
                    }
                    None => {
                        let mut cx = async_cx.clone();
                        weak_self
                            .update(&mut cx, |this, cx| {
                                this.running = false;
                                this.error = Some(crate::localization::message(cut_short()));
                                cx.notify();
                            })
                            .ok();
                        return;
                    }
                };

                let source_services = source_services.clone();
                let source_profile = source_profile.clone();
                let target_profile = target_profile.clone();
                let (reporter, task) = crate::background_tasks::reported_task(cancel.flag());
                let progress = task.progress.clone();
                let mut emit_cx = async_cx.clone();
                let shown = weak_self.update(&mut emit_cx, |_, cx| {
                    cx.emit(ToolDialogEvent::TransferStarted(task));
                });
                // The window was closed meanwhile: nobody could see or stop it.
                if shown.is_err() {
                    return;
                }
                _cx.background_spawn(async move {
                    crate::tokio_handle()
                        .spawn(async move {
                            let _running = running;
                            use crate::app::production_rules::{
                                admit_change, change_cancelled, change_failed, change_unseen,
                            };
                            let what = format!("transfer from {from}");
                            let opened = match admit_change(&target_profile, None, &what).await {
                                Ok(()) => match open_sink(&target_profile).await {
                                    Ok(sink) => Ok(sink),
                                    Err(error) => {
                                        change_failed(&target_profile, None, &what).await;
                                        Err(sqlly_core::DisplayMessage::raw(error.to_string()))
                                    }
                                },
                                Err(refusal) => Err(refusal),
                            };
                            let mut sink = match opened {
                                Ok(sink) => sink,
                                Err(error) => {
                                    let outcome = TransferOutcome {
                                        error: Some(error),
                                        ..Default::default()
                                    };
                                    let _ =
                                        progress_tx.send(TransferProgress::Finished(outcome)).await;
                                    return;
                                }
                            };
                            let outcome = run_transfer(
                                &source_services,
                                &source_profile,
                                &mut sink,
                                &plan,
                                progress_tx.clone(),
                                cancel,
                            )
                            .await;
                            match &outcome.error {
                                Some(error)
                                    if error.key()
                                        == Some("services.transfer.errors.commit_unknown") =>
                                {
                                    change_unseen(&target_profile, None, &what).await;
                                }
                                Some(_) => change_failed(&target_profile, None, &what).await,
                                None if outcome.cancelled => {
                                    change_cancelled(&target_profile, None, &what).await;
                                }
                                None => {}
                            }
                            // Without a word the task counts as failed.
                            if outcome.error.is_none() {
                                reporter.end(if outcome.cancelled {
                                    crate::background_tasks::TaskState::Cancelled
                                } else {
                                    crate::background_tasks::TaskState::Finished
                                });
                            }
                            let _ = progress_tx.send(TransferProgress::Finished(outcome)).await;
                        })
                        .await
                        .ok();
                })
                .detach();

                let mut cx = async_cx.clone();
                Self::follow(weak_self, progress_rx, progress, &mut cx).await;
            })
            .detach();
            cx.notify();
        }
    }

    /// Counts what a transfer reports and shows it while the pane is there.
    #[cfg(not(target_arch = "wasm32"))]
    async fn follow(
        pane: gpui::WeakEntity<Self>,
        mut events: tokio::sync::mpsc::Receiver<TransferProgress>,
        task: crate::background_tasks::TaskProgress,
        cx: &mut gpui::AsyncApp,
    ) {
        let mut counted = 0;
        while let Some(event) = events.recv().await {
            match &event {
                TransferProgress::TableStarted { .. } => counted = 0,
                TransferProgress::Rows { copied, .. } => {
                    task.add_rows(copied.saturating_sub(counted));
                    counted = *copied;
                }
                _ => {}
            }
            let finished = matches!(event, TransferProgress::Finished(_));
            pane.update(cx, |this, cx| this.apply_progress(event, cx))
                .ok();
            if finished {
                return;
            }
        }
        let lost = TransferOutcome {
            error: Some(cut_short()),
            ..Default::default()
        };
        pane.update(cx, |this, cx| {
            this.apply_progress(TransferProgress::Finished(lost), cx);
        })
        .ok();
    }

    pub(crate) fn apply_progress(&mut self, event: TransferProgress, cx: &mut gpui::Context<Self>) {
        match event {
            TransferProgress::TableStarted {
                table,
                index,
                total,
            } => {
                self.progress_table = Some(table);
                self.progress_rows = 0;
                self.progress_index = index + 1;
                self.progress_total = total;
            }
            TransferProgress::Rows { copied, .. } => {
                self.progress_rows = copied;
            }
            TransferProgress::TableFinished { .. } => {}
            TransferProgress::Warning(message) => {
                self.plan_warnings
                    .push(crate::localization::message(message));
            }
            TransferProgress::Finished(outcome) => {
                self.running = false;
                self.progress_table = None;
                let level = if outcome.error.is_some() {
                    StatusLevel::Error
                } else if outcome.cancelled {
                    StatusLevel::Info
                } else {
                    StatusLevel::Success
                };
                let message = if outcome.error.is_some() {
                    crate::localization::text("results.data_transfer.failed_status")
                } else if outcome.cancelled {
                    crate::localization::text("results.data_transfer.stopped_status")
                } else {
                    crate::localization::text("results.data_transfer.finished_status")
                };
                // As it was started: the fields can be changed during a run.
                let (plan, target_db) = self.started.take().unwrap_or_else(|| {
                    let target_db = self.target_db.clone().unwrap_or_default();
                    (self.chosen_plan(), target_db)
                });
                self.last_summary = Some(format_outcome_summary(&plan, &target_db, &outcome));
                cx.emit(ToolDialogEvent::Status { level, message });
            }
        }
        cx.notify();
    }

    fn stop(&mut self, cx: &mut gpui::Context<Self>) {
        if self.running {
            self.cancel.request();
            cx.notify();
        }
    }

    fn close(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.running {
            self.stop(cx);
            return;
        }
        if self.windowed {
            window.remove_window();
            return;
        }
        cx.emit(ToolDialogEvent::Close);
    }

    /// Pop out into a standalone OS window: the same pane keeps running (an
    /// in-flight transfer included), the inline overlay closes, and the
    /// window boundary becomes the dialog boundary.
    fn pop_out(&mut self, cx: &mut gpui::Context<Self>) {
        let entity = cx.entity();
        // Opening the window renders this pane into it immediately, which
        // must not happen inside the pane's own update — defer past it.
        cx.defer(move |cx| {
            let build_entity = entity.clone();
            let opened = crate::dialog::open_detached(
                crate::dialog::DetachedOptions::localized(
                    "results.data_transfer.detached_title",
                    Theme::scaled(880.0),
                    Theme::scaled(680.0),
                ),
                None,
                cx,
                move |_, cx| {
                    // Flip to the windowed presentation before the new
                    // window's first render.
                    build_entity.update(cx, |pane, _| pane.windowed = true);
                    build_entity
                },
            );
            if opened.is_some() {
                // The window owns the pane now; drop the inline overlay.
                entity.update(cx, |_, cx| cx.emit(ToolDialogEvent::Close));
            }
        });
    }
}

impl gpui::Focusable for DataTransferPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for DataTransferPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        if self.selects_dirty {
            self.selects_dirty = false;
            let profile_items = self.profiles.iter().map(profile_label).collect::<Vec<_>>();
            let source_profile_index = self
                .source_profile
                .as_ref()
                .and_then(|selected| {
                    self.profiles
                        .iter()
                        .position(|profile| profile.id == selected.id)
                })
                .map(gpui_component::IndexPath::new);
            let target_profile_index = self
                .target_profile
                .as_ref()
                .and_then(|selected| {
                    self.profiles
                        .iter()
                        .position(|profile| profile.id == selected.id)
                })
                .map(gpui_component::IndexPath::new);
            let source_database_index = self
                .source_db
                .as_ref()
                .and_then(|database| {
                    self.source_databases
                        .iter()
                        .position(|candidate| candidate == database)
                })
                .map(gpui_component::IndexPath::new);
            let target_database_index = self
                .target_db
                .as_ref()
                .and_then(|database| {
                    self.target_databases
                        .iter()
                        .position(|candidate| candidate == database)
                })
                .map(gpui_component::IndexPath::new);
            self.source_profile_select.update(cx, |state, cx| {
                state.set_items(profile_items.clone(), window, cx);
                state.set_selected_index(source_profile_index, window, cx);
            });
            self.target_profile_select.update(cx, |state, cx| {
                state.set_items(profile_items, window, cx);
                state.set_selected_index(target_profile_index, window, cx);
            });
            self.source_database_select.update(cx, |state, cx| {
                state.set_items(self.source_databases.clone(), window, cx);
                state.set_selected_index(source_database_index, window, cx);
            });
            self.target_database_select.update(cx, |state, cx| {
                state.set_items(self.target_databases.clone(), window, cx);
                state.set_selected_index(target_database_index, window, cx);
            });
            let mode = MODE_CHOICES.iter().position(|mode| *mode == self.mode);
            let casing = CASING_CHOICES
                .iter()
                .position(|casing| *casing == self.casing);
            if self.target_schema_input.read(cx).value() != self.target_schema.as_str() {
                self.target_schema_input.update(cx, |state, cx| {
                    state.set_value(&self.target_schema, window, cx);
                });
            }
            self.mode_select.update(cx, |state, cx| {
                state.set_selected_index(mode.map(gpui_component::IndexPath::new), window, cx);
            });
            self.casing_select.update(cx, |state, cx| {
                state.set_selected_index(casing.map(gpui_component::IndexPath::new), window, cx);
            });
        }

        let gate_error = self.gate_error();
        let (target_db, target_schema) =
            self.target_place(self.target_db.as_deref().unwrap_or("database"));
        let summary = summary_text(
            self.selected.len(),
            self.target_profile
                .as_ref()
                .map(|profile| profile.name.as_str())
                .unwrap_or("target"),
            target_db,
            target_schema,
            self.mode,
            &self.plan_routes,
            &self.plan_warnings,
            gate_error.as_deref(),
        );

        let mut table_list = div()
            .id("data-transfer-tables")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s(2.0)));
        if self.tables_loading {
            table_list = table_list.child(div().text_color(Theme::text_dim()).child(
                crate::localization::text("results.data_transfer.loading_tables"),
            ));
        } else if let Some(error) = &self.error {
            table_list = table_list.child(
                div()
                    .text_color(Theme::error())
                    .whitespace_normal()
                    .child(error.clone()),
            );
        } else if self.tables.is_empty() {
            table_list = table_list.child(div().text_color(Theme::text_dim()).child(
                crate::localization::text("results.data_transfer.empty_table_instructions"),
            ));
        } else {
            for table in &self.tables {
                let key = table.key.clone();
                let label = table.label();
                let checked = self.selected.contains(&key);
                let weak = cx.weak_entity();
                table_list = table_list.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(6.0)))
                        .child(
                            Checkbox::new(format!("dt-{}|{}", key.0, key.1))
                                .checked(checked)
                                .label(label)
                                .on_click(move |checked: &bool, _window, app| {
                                    if let Some(this) = weak.upgrade() {
                                        this.update(app, |this, cx| {
                                            this.toggle_table(&key, *checked, cx);
                                        });
                                    }
                                }),
                        ),
                );
            }
        }

        let progress_line = if self.running {
            Some(crate::localization::format(
                "results.data_transfer.copy_progress",
                &[
                    ("table_name", self.progress_table.as_deref().unwrap_or("…")),
                    ("row_count", &self.progress_rows.to_string()),
                    ("current_table", &self.progress_index.to_string()),
                    ("table_count", &self.progress_total.max(1).to_string()),
                ],
            ))
        } else {
            None
        };

        let running = self.running;
        let run_enabled = self.run_enabled();
        let focus_handle = self.focus_handle.clone();
        let mut dialog = Dialog::new("data-transfer", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text(
                "results.data_transfer.dialog_title",
            ))
            .key_context("DataTransferPane")
            .track_focus(&focus_handle)
            .bare_body()
            .windowed(self.windowed)
            // While a transfer runs, close() stops it instead of dismissing —
            // ✕ and the Close button share that guard.
            .on_close(|this, window, cx| this.close(window, cx))
            .child(
                // The whole form scrolls: it is taller than the card on
                // smaller frames, and nothing may ever clip under the footer.
                div()
                    .id("data-transfer-body")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .p(px(s(14.0)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(s(7.0)))
                            .child(form_row(
                                crate::localization::text(
                                    "results.data_transfer.source_profile_label",
                                ),
                                Select::new(&self.source_profile_select).w_full(),
                            ))
                            .child(form_row(
                                crate::localization::text(
                                    "results.data_transfer.source_database_label",
                                ),
                                Select::new(&self.source_database_select).w_full(),
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_h(px(s(120.0)))
                                    .border_1()
                                    .border_color(Theme::border())
                                    .rounded(px(s(6.0)))
                                    .child(table_list),
                            )
                            .child(form_row(
                                crate::localization::text(
                                    "results.data_transfer.target_profile_label",
                                ),
                                Select::new(&self.target_profile_select).w_full(),
                            ))
                            .child(form_row(
                                crate::localization::text(
                                    "results.data_transfer.target_database_label",
                                ),
                                Select::new(&self.target_database_select).w_full(),
                            ))
                            .child(form_row(
                                crate::localization::text(
                                    "results.data_transfer.target_schema_label",
                                ),
                                Input::new(&self.target_schema_input).w_full(),
                            ))
                            .child(form_row(
                                crate::localization::text("results.data_transfer.mode_label"),
                                Select::new(&self.mode_select).w_full(),
                            ))
                            .child(form_row(
                                crate::localization::text("results.data_transfer.casing_label"),
                                Select::new(&self.casing_select).w_full(),
                            )),
                    )
                    .child(
                        div()
                            .p(px(s(10.0)))
                            .bg(Theme::panel_bg())
                            .border_1()
                            .border_color(Theme::border())
                            .rounded(px(s(6.0)))
                            .text_size(px(Theme::font_size_ratio(0.87)))
                            .whitespace_normal()
                            .child({
                                let mut block = div().flex().flex_col().gap(px(s(4.0)));
                                for line in summary.lines() {
                                    let color = if gate_error.is_some()
                                        && line == gate_error.as_deref().unwrap_or("")
                                    {
                                        Theme::error()
                                    } else if self.plan_warnings.iter().any(|w| w == line) {
                                        Theme::warning()
                                    } else {
                                        Theme::text()
                                    };
                                    block = block
                                        .child(div().text_color(color).child(line.to_string()));
                                }
                                block
                            }),
                    ),
            );
        if !self.windowed {
            dialog = dialog.detachable(|this, _window, cx| this.pop_out(cx));
        }
        if let Some(line) = progress_line {
            dialog = dialog.leading_button(
                div()
                    .text_size(px(Theme::font_size_ratio(0.74)))
                    .text_color(Theme::text_dim())
                    .child(line),
            );
        }
        dialog
            .button(
                Button::new("dt-run")
                    .primary()
                    .label(if running {
                        crate::localization::text("results.data_transfer.stop_button")
                    } else {
                        crate::localization::text("results.data_transfer.run_button")
                    })
                    .disabled(!running && !run_enabled)
                    .on_click(cx.listener(|this, click: &gpui::ClickEvent, _window, cx| {
                        if this.running {
                            // The button has just turned from Run into Stop
                            // under a double click.
                            if click.click_count() < 2 {
                                this.stop(cx);
                            }
                        } else {
                            this.run_transfer(cx);
                        }
                    })),
            )
            .build(self, window, cx)
    }
}

fn form_row(label: impl Into<String>, control: impl IntoElement) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(s(8.0)))
        .h(px(Theme::control_height()))
        .child(
            div()
                .w(px(s(220.0)))
                .flex_shrink_0()
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size_ratio(0.84)))
                .child(label.into()),
        )
        .child(div().flex_1().child(control))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::metadata::{BulkColumnRow, ForeignKeyRow};

    #[test]
    fn mode_and_casing_dispatch_on_row() {
        for (row, mode) in MODE_CHOICES.iter().enumerate() {
            assert_eq!(mode_from_row(Some(row)), *mode);
        }
        assert_eq!(mode_from_row(None), TransferMode::CreateTable);
        for (row, casing) in CASING_CHOICES.iter().enumerate() {
            assert_eq!(casing_from_row(Some(row)), *casing);
        }
        assert_eq!(casing_from_row(None), NameCasing::AsIs);
    }

    /// A saved tunnel is edited under its name, so a target chosen before that
    /// is compared by the hops.
    #[gpui::test]
    fn a_picked_target_whose_tunnel_was_edited_has_to_be_picked_again(
        cx: &mut gpui::TestAppContext,
    ) {
        use sqlly_core::{ProxyHop, ProxyKind, TransportChain};
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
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
        let context = crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer);
        let mut saved = context.profile.clone();
        saved.id = sqlly_core::ConnectionId::new();
        saved.tunnel_profile = Some(tunnel.id);
        store.add(saved.clone());
        let router = ServiceRouter::new(context.services.clone());
        let (view, cx) = cx
            .add_window_view(|window, cx| DataTransferPane::new(context, router, None, window, cx));
        view.update(cx, |pane, _| pane.profiles.push(saved.clone()));
        // What choosing it in the list sends; the refusal after it.
        let pick = |cx: &mut gpui::VisualTestContext| {
            let label = profile_label(&saved);
            let list = view.read_with(cx, |pane, _| pane.target_profile_select.clone());
            list.update(cx, |_, cx| cx.emit(SelectEvent::Confirm(Some(label))));
            view.update(cx, |pane, _| {
                pane.source_db = Some("shop".into());
                pane.target_db = Some("shop_dev".into());
                pane.gate_error()
            })
        };
        assert_eq!(pick(cx), None);
        tunnel.chain.proxy.as_mut().unwrap().host = "localhost".into();
        store.upsert_tunnel_profile(tunnel.clone());
        let gone = crate::localization::text("results.data_transfer.target_gone");
        let refused = view.read_with(cx, |pane, _| pane.gate_error());
        assert_eq!(refused, Some(gone));
        assert_eq!(pick(cx), None);
        store.remove(saved.id.0);
        store.remove_tunnel_profile(tunnel.id);
    }

    /// A worker that panics says nothing any more, and a closed window hears
    /// nothing; neither may leave the pane or the task list waiting.
    #[gpui::test]
    fn a_transfer_ends_without_a_word_and_without_its_pane(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context = crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer);
        let router = ServiceRouter::new(context.services.clone());
        let (view, cx) = cx
            .add_window_view(|window, cx| DataTransferPane::new(context, router, None, window, cx));
        let start = |pane: gpui::WeakEntity<DataTransferPane>, cx: &mut gpui::VisualTestContext| {
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let task = crate::background_tasks::TaskProgress::default();
            let follows = task.clone();
            cx.update(|_, cx| {
                cx.spawn(async move |cx| {
                    DataTransferPane::follow(pane, rx, follows, cx).await;
                })
                .detach();
            });
            (tx, task)
        };
        let rows = |copied| TransferProgress::Rows {
            table: "orders".into(),
            copied,
        };

        view.update(cx, |pane, _| pane.running = true);
        let (tx, task) = start(view.downgrade(), cx);
        tx.try_send(rows(5)).expect("room");
        cx.run_until_parked();
        assert!(view.read_with(cx, |pane, _| pane.running && pane.progress_rows == 5));
        drop(tx);
        cx.run_until_parked();
        assert_eq!(task.rows(), 5);
        let summary = view.update(cx, |pane, _| (pane.running, pane.take_last_summary()));
        assert!(!summary.0);
        assert!(summary.1.is_some_and(|text| text.contains("failed")));

        // Closed with the system's button while it runs.
        let (tx, task) = start(gpui::WeakEntity::new_invalid(), cx);
        tx.try_send(rows(5)).expect("room");
        tx.try_send(rows(7)).expect("room");
        cx.run_until_parked();
        assert_eq!(task.rows(), 7);
    }

    /// Nobody could see or stop a transfer whose window was closed while its
    /// plan was made. Cancel in the task list has to reach the worker without
    /// an event in between: an empty table sends none while it is emptied. The
    /// last round shows that the transfer runs otherwise.
    #[gpui::test]
    fn a_transfer_without_its_window_or_cancelled_in_the_task_list_changes_nothing(
        cx: &mut gpui::TestAppContext,
    ) {
        // The databases are files that Tokio threads read.
        cx.dispatcher.allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let dir = tempfile::tempdir().expect("a folder");
        // Another test's connection would be loaded as the first target.
        let _store = crate::connection::TestStoreGuard::with(ConnectionStore::from_path(
            dir.path().join("connections.json"),
        ));
        let store = ConnectionStore::global();
        let [source, target] = ["source", "target"].map(|name| {
            let path = dir.path().join(format!("{name}.db"));
            let path = path.display().to_string();
            let mut profile =
                ConnectionStore::create_sql_login(name, &path, 0, None, "", "", true, false);
            profile.database_type = DatabaseType::Sqlite;
            store.add(profile.clone());
            profile
        });
        let write = |profile: &ConnectionProfile, statements: &[&str]| {
            crate::tokio_handle().block_on(async {
                let client = sqlly_engines::sqlite::open_client(profile).await.unwrap();
                for sql in statements {
                    sqlly_engines::sqlite::execute_params_on_client(&client, sql, &[])
                        .await
                        .unwrap();
                }
            });
        };
        let table = "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)";
        write(&source, &[table, "INSERT INTO items VALUES (1, 'new')"]);
        write(&target, &[table, "INSERT INTO items VALUES (9, 'old')"]);

        for (closes, cancels) in [(true, false), (false, true), (false, false)] {
            let mut context = crate::tool_dialog::unreachable_tool_context(DatabaseType::Sqlite);
            context.profile = source.clone();
            let columns = context.services.metadata.list_full_columns(&source, "main");
            let columns = crate::tokio_handle().block_on(columns).unwrap();
            let schema = columns[0].schema.clone();
            let router = ServiceRouter::new(context.services.clone());
            let (view, cx) = cx.add_window_view(|window, cx| {
                DataTransferPane::new(context, router, None, window, cx)
            });
            let listed = std::rc::Rc::new(std::cell::RefCell::new(None));
            cx.update(|_, cx| {
                let listed = listed.clone();
                cx.subscribe(&view, move |pane, event: &ToolDialogEvent, cx| {
                    let ToolDialogEvent::TransferStarted(task) = event else {
                        return;
                    };
                    if cancels {
                        task.progress.cancel();
                        let seen = pane.read(cx).cancel.is_requested();
                        assert!(seen, "the worker's flag, before any event");
                    }
                    *listed.borrow_mut() = Some(task.clone());
                })
                .detach();
            });
            view.update(cx, |pane, cx| {
                // What the pane is still loading must not change the choice.
                pane.source_database_generation += 1;
                pane.target_database_generation += 1;
                pane.invalidate_tables();
                pane.source_profile = Some(source.clone());
                pane.target_profile = Some(target.clone());
                pane.source_db = Some("main".into());
                pane.target_db = Some("main".into());
                pane.target_schema = String::new();
                pane.mode = TransferMode::TruncateThenInsert;
                let key = table_key(Some(&schema), "items");
                pane.tables = vec![TableEntry {
                    schema: Some(schema),
                    name: "items".into(),
                    key: key.clone(),
                }];
                pane.selected = HashSet::from([key]);
                assert!(pane.run_enabled(), "{:?}", pane.gate_error());
                pane.run_transfer(cx);
            });
            let running = |cx: &mut gpui::VisualTestContext| {
                gpui::TestAppContext::update(cx, |cx| crate::quit_question::running(cx))
            };
            assert_eq!(running(cx), 1);
            let mut shown = Some(view);
            if closes {
                let pane = shown.take().expect("the pane").downgrade();
                cx.update(|window, _| window.remove_window());
                assert!(pane.upgrade().is_none(), "something keeps the pane");
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            loop {
                cx.run_until_parked();
                if running(cx) == 0 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "quitting would still ask about it"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let rows = crate::tokio_handle().block_on(async {
                let client = sqlly_engines::sqlite::open_client(&target).await.unwrap();
                let sql = "SELECT name FROM items";
                sqlly_engines::sqlite::query_rows_on_client(&client, sql, &[])
                    .await
                    .unwrap()
            });
            let name = if closes || cancels { "old" } else { "new" };
            let expected = vec![vec![sqlly_core::CellValue::String(name.into())]];
            let case = format!("window closed: {closes}, cancelled: {cancels}");
            assert_eq!(rows[0].rows, expected, "{case}");
            use crate::background_tasks::TaskState;
            let task = listed.borrow_mut().take();
            let end = task.and_then(|task| crate::tokio_handle().block_on(task.ended()));
            let expected = match (closes, cancels) {
                (true, _) => None,
                (_, true) => Some(TaskState::Cancelled),
                _ => Some(TaskState::Finished),
            };
            assert_eq!(end, expected, "{case}");
        }
    }

    /// The pane opens with the first other connection as target. If that one
    /// can't be reached, it says so, stays with it, and takes another one.
    #[gpui::test]
    fn an_unreachable_target_is_named_and_can_be_replaced(cx: &mut gpui::TestAppContext) {
        cx.dispatcher.allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let dir = tempfile::tempdir().expect("a folder");
        let _store = crate::connection::TestStoreGuard::with(ConnectionStore::from_path(
            dir.path().join("connections.json"),
        ));
        let store = ConnectionStore::global();
        let mut context = crate::tool_dialog::unreachable_tool_context(DatabaseType::Sqlite);
        let mut away = crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer);
        away.profile.name = "away".into();
        store.add(away.profile.clone());
        let [source, target] = ["source", "target"].map(|name| {
            let path = dir.path().join(format!("{name}.db"));
            let path = path.display().to_string();
            let mut profile =
                ConnectionStore::create_sql_login(name, &path, 0, None, "", "", true, false);
            profile.database_type = DatabaseType::Sqlite;
            store.add(profile.clone());
            profile
        });
        crate::tokio_handle().block_on(async {
            let client = sqlly_engines::sqlite::open_client(&source).await.unwrap();
            let table = "CREATE TABLE items (id INTEGER PRIMARY KEY)";
            sqlly_engines::sqlite::execute_params_on_client(&client, table, &[])
                .await
                .unwrap();
        });
        context.profile = source;
        let router = ServiceRouter::new(context.services.clone());
        let (view, cx) = cx
            .add_window_view(|window, cx| DataTransferPane::new(context, router, None, window, cx));
        let settle = |cx: &mut gpui::VisualTestContext| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            while view.read_with(cx, |pane, _| {
                pane.tables_loading || pane.target_databases_loading
            }) {
                assert!(std::time::Instant::now() < deadline, "still loading");
                cx.run_until_parked();
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        settle(cx);
        view.update(cx, |pane, cx| {
            pane.selected = pane.tables.iter().map(|table| table.key.clone()).collect();
            assert_eq!(pane.selected.len(), 1);
            // The answer about the target can come before or after the tables.
            let generation = pane.target_database_generation;
            let refused = Some("refused".to_string());
            pane.apply_databases(TransferSide::Target, generation, vec![], refused, cx);
            let error = pane.error.clone().expect("the reason");
            assert!(
                error.contains("away") && error.contains("refused"),
                "{error}"
            );
            assert!(!pane.run_enabled());
            let chosen = pane.target_profile.as_ref().map(|profile| profile.id);
            assert_eq!(chosen, Some(away.profile.id), "no other one by itself");
        });
        let list = view.read_with(cx, |pane, _| pane.target_profile_select.clone());
        let label = profile_label(&target);
        list.update(cx, |_, cx| cx.emit(SelectEvent::Confirm(Some(label))));
        settle(cx);
        view.read_with(cx, |pane, _| {
            assert_eq!(pane.error, None);
            assert!(pane.run_enabled(), "{:?}", pane.gate_error());
        });
    }

    /// Protecting a connection counts for a pane that is open already.
    #[gpui::test]
    fn an_open_transfer_follows_the_settings_of_its_target(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let store = ConnectionStore::global();
        let mut saved =
            crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer).profile;
        saved.id = sqlly_core::ConnectionId::new();
        store.add(saved.clone());
        let id = saved.id.0;
        let context = crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer);
        let router = ServiceRouter::new(context.services.clone());
        let (view, cx) = cx
            .add_window_view(|window, cx| DataTransferPane::new(context, router, None, window, cx));
        view.update(cx, |pane, _| {
            pane.target_profile = Some(saved.clone());
            pane.source_db = Some("shop".into());
            pane.target_db = Some("shop_dev".into());
        });
        let refused =
            |cx: &mut gpui::VisualTestContext| view.read_with(cx, |pane, _| pane.gate_error());
        assert_eq!(refused(cx), None);
        for set in [
            (|p| p.require_approved_changes = true) as fn(&mut ConnectionProfile),
            |p| p.block_all_but_select = true,
            |p| p.production_override = Some(true),
        ] {
            let mut now = saved.clone();
            set(&mut now);
            store.update(id, now);
            assert!(refused(cx).is_some());
        }
        let mut moved = saved.clone();
        moved.server = "elsewhere".into();
        store.update(id, moved);
        let gone = crate::localization::text("results.data_transfer.target_gone");
        assert_eq!(refused(cx), Some(gone));
        store.update(id, saved.clone());
        assert_eq!(refused(cx), None);
        store.remove(id);
        assert!(refused(cx).is_some());
    }

    /// After any change, the fields, the plan on screen and the plan that is
    /// run say the same.
    #[gpui::test]
    fn fields_plan_and_run_agree_after_every_change(cx: &mut gpui::TestAppContext) {
        // The servers don't exist: their refusals arrive from a Tokio thread.
        cx.dispatcher.allow_parking();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let store = ConnectionStore::global();
        let mut saved = Vec::new();
        for (name, engine) in [
            ("one", DatabaseType::MySql),
            ("two", DatabaseType::SqlServer),
            ("three", DatabaseType::MySql),
        ] {
            let mut profile = crate::tool_dialog::unreachable_tool_context(engine).profile;
            profile.id = sqlly_core::ConnectionId::new();
            profile.name = name.into();
            profile.database = None;
            store.add(profile.clone());
            saved.push(profile);
        }
        let mut context = crate::tool_dialog::unreachable_tool_context(DatabaseType::MySql);
        context.profile = saved[0].clone();
        let router = ServiceRouter::new(context.services.clone());
        let table = (Some("shop".into()), Some("shop".into()), "orders".into());
        let (view, cx) = cx.add_window_view(|window, cx| {
            DataTransferPane::new(context, router, Some(table), window, cx)
        });
        type View = gpui::Entity<DataTransferPane>;
        fn confirm(select: &Entity<SelectState<Vec<String>>>, value: &str, cx: &mut gpui::App) {
            select.update(cx, |_, cx| {
                cx.emit(SelectEvent::Confirm(Some(value.to_string())));
            });
        }
        fn databases(view: &View, side: TransferSide, names: &[&str], cx: &mut gpui::App) {
            view.update(cx, |pane, cx| {
                // Drops the answer of the server that does not exist.
                let generation = match side {
                    TransferSide::Source => &mut pane.source_database_generation,
                    TransferSide::Target => &mut pane.target_database_generation,
                };
                *generation += 1;
                let generation = *generation;
                let names = names.iter().map(|name| name.to_string()).collect();
                pane.apply_databases(side, generation, names, None, cx);
            });
        }
        fn tables(view: &View, names: &[(&str, &str)], cx: &mut gpui::App) {
            view.update(cx, |pane, cx| {
                pane.tables_generation += 1;
                let entry = |(schema, name): &(&str, &str)| TableEntry {
                    schema: Some(schema.to_string()),
                    name: name.to_string(),
                    key: table_key(Some(schema), name),
                };
                let listed = names.iter().map(entry).collect();
                pane.apply_tables(pane.tables_generation, Ok(listed), cx);
            });
        }
        // What the fields show has to be what the run would take.
        let agree = |step: &str, cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            view.read_with(cx, |pane, cx| {
                let row = |select: &Entity<SelectState<Vec<String>>>| {
                    select.read(cx).selected_index(cx).map(|index| index.row)
                };
                let plan = pane.chosen_plan();
                assert_eq!(
                    MODE_CHOICES[row(&pane.mode_select).unwrap()],
                    plan.mode,
                    "{step}"
                );
                let casing = CASING_CHOICES[row(&pane.casing_select).unwrap()];
                assert_eq!(casing, plan.casing, "{step}");
                for (select, profile) in [
                    (&pane.source_profile_select, &pane.source_profile),
                    (&pane.target_profile_select, &pane.target_profile),
                ] {
                    let shown = row(select).map(|row| pane.profiles[row].id);
                    assert_eq!(shown, profile.as_ref().map(|p| p.id), "{step}");
                }
                for (select, listed, held) in [
                    (
                        &pane.source_database_select,
                        &pane.source_databases,
                        &pane.source_db,
                    ),
                    (
                        &pane.target_database_select,
                        &pane.target_databases,
                        &pane.target_db,
                    ),
                ] {
                    let shown = row(select).and_then(|row| listed.get(row));
                    assert_eq!(shown, held.as_ref(), "{step}");
                }
                let typed = pane.target_schema_input.read(cx).value().to_string();
                assert_eq!(
                    typed,
                    plan.target_schema.clone().unwrap_or_default(),
                    "{step}"
                );
                let target_db = pane.target_db.clone().unwrap_or_default();
                assert_eq!(pane.plan_routes, route_lines(&plan, &target_db), "{step}");
                if pane.run_enabled() {
                    let listed = |table: &TransferTable| {
                        let key = table_key(table.schema.as_deref(), &table.name);
                        pane.tables.iter().any(|entry| entry.key == key)
                    };
                    assert!(
                        plan.tables.iter().all(listed),
                        "{step}: a table nobody sees"
                    );
                }
            });
        };
        let label = |at: usize| profile_label(&saved[at]);
        let runs = |cx: &mut gpui::VisualTestContext| view.read_with(cx, |p, _| p.run_enabled());

        // "Transfer Data To…" does not put the source's database into the schema.
        // Which target is suggested depends on the connections of other tests.
        view.read_with(cx, |pane, _| {
            let suggested = pane.target_profile.as_ref();
            let own = suggested.map_or("", |p| default_target_schema(p.database_type));
            assert_eq!(pane.target_schema, own);
        });
        let pick = |field: fn(&DataTransferPane) -> &Entity<SelectState<Vec<String>>>,
                    value: &str,
                    cx: &mut gpui::VisualTestContext| {
            let select = view.read_with(cx, |pane, _| field(pane).clone());
            cx.update(|_, cx| confirm(&select, value, cx));
        };
        // Picks a row the way a click does: the field moves, then tells.
        let choose = |field: fn(&DataTransferPane) -> &Entity<SelectState<Vec<String>>>,
                      row: usize,
                      cx: &mut gpui::VisualTestContext| {
            let select = view.read_with(cx, |pane, _| field(pane).clone());
            cx.update(|window, cx| {
                select.update(cx, |state, cx| {
                    let row = gpui_component::IndexPath::new(row);
                    state.set_selected_index(Some(row), window, cx);
                });
                confirm(&select, "picked", cx);
            });
        };
        agree("opened", cx);
        pick(|p| &p.target_profile_select, &label(2), cx);
        agree("target connection", cx);
        cx.update(|_, cx| databases(&view, TransferSide::Source, &["shop", "other"], cx));
        cx.update(|_, cx| databases(&view, TransferSide::Target, &["copy", "spare"], cx));
        let listed = [
            ("shop", "orders"),
            ("shop", "lines"),
            ("shop", "Customers"),
            ("shop", "Orders"),
        ];
        cx.update(|_, cx| tables(&view, &listed, cx));
        agree("lists loaded", cx);
        assert!(runs(cx));
        view.read_with(cx, |pane, _| {
            assert_eq!(pane.plan_routes, ["shop.orders → copy.orders"]);
            assert_eq!(pane.target_schema, "copy");
        });

        let truncate = MODE_CHOICES
            .iter()
            .position(|m| *m == TransferMode::TruncateThenInsert);
        choose(|p| &p.mode_select, truncate.unwrap(), cx);
        agree("mode", cx);
        choose(|p| &p.casing_select, 2, cx);
        agree("casing", cx);
        pick(|p| &p.target_database_select, "spare", cx);
        view.update(cx, |pane, cx| {
            pane.selects_dirty = true;
            cx.notify();
        });
        agree("target database", cx);
        view.read_with(cx, |pane, _| assert_eq!(pane.target_schema, "spare"));
        view.update_in(cx, |pane, window, cx| {
            pane.target_schema_input.update(cx, |state, cx| {
                state.set_value("typed", window, cx);
            });
            pane.target_schema = "typed".into();
            pane.refresh_plan_preview(cx);
        });
        agree("schema", cx);
        view.read_with(cx, |pane, _| {
            let first = pane.plan_warnings.first().unwrap();
            assert!(
                first.contains("typed") && first.contains("spare"),
                "{first}"
            );
        });
        // What was typed stays; what SQLly filled in follows.
        pick(|p| &p.target_database_select, "copy", cx);
        view.update(cx, |pane, cx| {
            pane.selects_dirty = true;
            cx.notify();
        });
        agree("target database after typing", cx);
        view.update(cx, |pane, cx| {
            assert_eq!(pane.target_schema, "typed");
            pane.target_schema = pane.filled_schema.clone();
            pane.follow_target_database();
            assert_eq!(pane.target_schema, "copy");
            pane.refresh_plan_preview(cx);
        });
        agree("schema taken back", cx);
        view.update(cx, |pane, cx| {
            pane.toggle_table(&table_key(Some("shop"), "lines"), true, cx)
        });
        agree("tables", cx);
        // Names keep their capitals, and two that differ only there stay two.
        // (The target's are in capitals because of the casing chosen above.)
        view.update(cx, |pane, cx| {
            pane.toggle_table(&table_key(Some("shop"), "lines"), false, cx);
            pane.toggle_table(&table_key(Some("shop"), "Customers"), true, cx);
            assert_eq!(
                pane.plan_routes,
                [
                    "shop.Customers → copy.CUSTOMERS",
                    "shop.orders → copy.ORDERS"
                ]
            );
            pane.toggle_table(&table_key(Some("shop"), "Orders"), true, cx);
            assert_eq!(pane.chosen_plan().tables.len(), 3);
            pane.toggle_table(&table_key(Some("shop"), "orders"), false, cx);
            let plan = pane.chosen_plan();
            let names: Vec<_> = plan.tables.iter().map(|table| &table.name).collect();
            assert_eq!(names, ["Customers", "Orders"]);
            pane.toggle_table(&table_key(Some("shop"), "orders"), true, cx);
        });
        agree("names with capitals", cx);

        // The database of the old connection does not stay behind.
        pick(|p| &p.target_profile_select, &label(1), cx);
        agree("another target connection", cx);
        assert!(!runs(cx));
        view.read_with(cx, |pane, _| {
            assert_eq!(
                (pane.target_db.as_deref(), pane.target_schema.as_str()),
                (None, "dbo")
            );
            assert_eq!(pane.mode, TransferMode::TruncateThenInsert);
        });
        cx.update(|_, cx| databases(&view, TransferSide::Target, &["sales"], cx));
        agree("its databases", cx);
        assert!(runs(cx));

        // Tables chosen from the old list are not run unseen.
        pick(|p| &p.source_database_select, "other", cx);
        view.update(cx, |pane, cx| {
            pane.selects_dirty = true;
            cx.notify();
        });
        agree("another source database", cx);
        assert!(!runs(cx));
        cx.update(|_, cx| tables(&view, &[("other", "orders")], cx));
        agree("its tables", cx);
        assert!(!runs(cx), "nothing is chosen any more");
        view.update(cx, |pane, cx| {
            pane.toggle_table(&table_key(Some("other"), "orders"), true, cx);
        });
        assert!(runs(cx));
        pick(|p| &p.source_profile_select, &label(2), cx);
        agree("another source connection", cx);
        assert!(!runs(cx));
        for profile in saved {
            store.remove(profile.id.0);
        }
    }

    #[test]
    fn default_target_schema_per_engine() {
        assert_eq!(default_target_schema(DatabaseType::SqlServer), "dbo");
        assert_eq!(default_target_schema(DatabaseType::AzureSqlDatabase), "dbo");
        assert_eq!(default_target_schema(DatabaseType::Postgres), "public");
        assert_eq!(default_target_schema(DatabaseType::MySql), "");
        assert_eq!(default_target_schema(DatabaseType::Sqlite), "");
    }

    #[test]
    fn same_source_and_target_is_rejected() {
        let id = uuid::Uuid::new_v4();
        let err = same_source_and_target_error(
            id,
            id,
            "AppDb",
            "AppDb",
            "dbo",
            &[(Some("dbo".into()), "Customers".into())],
        );
        assert_eq!(
            err.as_deref(),
            Some("Source and target are the same table set")
        );
        assert!(
            same_source_and_target_error(
                id,
                uuid::Uuid::new_v4(),
                "AppDb",
                "AppDb",
                "dbo",
                &[(Some("dbo".into()), "Customers".into())],
            )
            .is_none()
        );
    }

    #[test]
    fn plan_from_selection_marks_fk_parents_in_selection_only() {
        let selected = BTreeSet::from([
            table_key(Some("dbo"), "Orders"),
            table_key(Some("dbo"), "Customers"),
        ]);
        let columns = vec![
            BulkColumnRow {
                schema: "dbo".into(),
                object: "Orders".into(),
                column: "id".into(),
                type_name: Some("int".into()),
                nullable: Some(false),
                is_identity: false,
            },
            BulkColumnRow {
                schema: "dbo".into(),
                object: "Orders".into(),
                column: "customer_id".into(),
                type_name: Some("int".into()),
                nullable: Some(false),
                is_identity: false,
            },
            BulkColumnRow {
                schema: "dbo".into(),
                object: "Customers".into(),
                column: "id".into(),
                type_name: Some("int".into()),
                nullable: Some(false),
                is_identity: false,
            },
        ];
        let foreign_keys = vec![ForeignKeyRow {
            constraint_name: "FK_Orders_Customers".into(),
            from_schema: "dbo".into(),
            from_table: "Orders".into(),
            from_column: "customer_id".into(),
            to_schema: "dbo".into(),
            to_table: "Customers".into(),
            to_column: "id".into(),
        }];
        let plan = plan_from_selection(
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            Some("public".into()),
            TransferMode::Append,
            NameCasing::AsIs,
            &selected,
            &columns,
            &[],
            &foreign_keys,
        );
        let orders = plan
            .tables
            .iter()
            .find(|table| table.name == "Orders")
            .expect("orders table");
        assert_eq!(orders.depends_on, vec!["dbo.Customers".to_string()]);

        let child_only = BTreeSet::from([table_key(Some("dbo"), "Orders")]);
        let plan_child_only = plan_from_selection(
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            Some("public".into()),
            TransferMode::Append,
            NameCasing::AsIs,
            &child_only,
            &columns,
            &[],
            &foreign_keys,
        );
        let orders_only = plan_child_only
            .tables
            .iter()
            .find(|table| table.name == "Orders")
            .expect("orders table");
        assert!(orders_only.depends_on.is_empty());
    }

    #[test]
    fn summary_text_lists_mode_and_warnings() {
        let text = summary_text(
            2,
            "Test PG",
            "app",
            "public",
            TransferMode::TruncateThenInsert,
            &["dbo.t → public.t".into()],
            &["dbo.t.amount: money → numeric (Widened)".into()],
            None,
        );
        assert!(text.contains("2 table(s) → Test PG / app.public"));
        assert!(text.contains("Mode: Truncate then insert"));
        assert!(text.contains("Row estimate: unknown"));
        assert!(text.contains("money → numeric"));
        assert!(text.contains("dbo.t → public.t"));
        let mode = TransferMode::Append;
        let text = summary_text(1, "Test MySQL", "shop_copy", "", mode, &[], &[], None);
        assert!(
            text.contains("1 table → Test MySQL / shop_copy\n"),
            "{text}"
        );
    }

    /// Empty, the schema is the chosen database, not the one of the source.
    #[test]
    fn a_mysql_route_names_the_chosen_database() {
        let table = TransferTable {
            schema: Some("shop".into()),
            name: "orders".into(),
            columns: Vec::new(),
            depends_on: Vec::new(),
        };
        let mut plan = TransferPlan {
            source: DatabaseType::MySql,
            target: DatabaseType::MySql,
            target_schema: None,
            mode: TransferMode::TruncateThenInsert,
            casing: NameCasing::AsIs,
            tables: vec![table],
        };
        assert_eq!(route_lines(&plan, "copy"), ["shop.orders → copy.orders"]);
        let outcome = TransferOutcome {
            tables: vec![("shop.orders".into(), 3)],
            ..Default::default()
        };
        let summary = format_outcome_summary(&plan, "copy", &outcome);
        assert!(summary.contains("shop.orders → copy.orders"), "{summary}");
        plan.target_schema = Some("typed".into());
        assert_eq!(route_lines(&plan, "copy"), ["shop.orders → typed.orders"]);
        plan.target = DatabaseType::Postgres;
        plan.target_schema = None;
        assert_eq!(route_lines(&plan, "copy"), ["shop.orders → shop.orders"]);
    }

    /// What the list says is what both sides use.
    #[gpui::test]
    fn a_picked_connection_is_listed_with_the_address_it_uses(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let store = ConnectionStore::global();
        let mut context = crate::tool_dialog::unreachable_tool_context(DatabaseType::SqlServer);
        context.profile.id = sqlly_core::ConnectionId::new();
        let mut saved = context.profile.clone();
        store.add(saved.clone());
        let router = ServiceRouter::new(context.services.clone());
        let (view, cx) = cx
            .add_window_view(|window, cx| DataTransferPane::new(context, router, None, window, cx));
        view.update(cx, |pane, _| {
            pane.source_profile = Some(saved.clone());
            pane.target_profile = Some(saved.clone());
        });
        let before = profile_label(&saved);
        saved.server = "localhost".into();
        store.update(saved.id.0, saved.clone());
        let list = view.read_with(cx, |pane, _| pane.target_profile_select.clone());
        list.update(cx, |_, cx| {
            cx.emit(SelectEvent::Confirm(Some(before.clone())));
        });
        cx.run_until_parked();
        view.read_with(cx, |pane, _| {
            let label = profile_label(&saved);
            assert!(pane.profiles.iter().any(|p| profile_label(p) == label));
            assert!(pane.profiles.iter().all(|p| profile_label(p) != before));
            for side in [&pane.source_profile, &pane.target_profile] {
                assert_eq!(side.as_ref().map(profile_label), Some(label.clone()));
            }
        });
        store.remove(saved.id.0);
    }
}

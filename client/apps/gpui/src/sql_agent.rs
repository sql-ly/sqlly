//! SQL Agent browser — jobs, history, schedules, operators, and alerts from
//! `msdb`, in real grids, with SCRIPT-FIRST job control.
//!
//! Job actions (start, stop, enable, disable) never execute from the pane:
//! each puts the reviewed `sp_start_job` / `sp_stop_job` / `sp_update_job`
//! statement into an editor tab, per the script-first contract — running it
//! (and holding the msdb role it needs) stays the user's explicit act.
//! Capability is detected up front: Azure SQL Database has no Agent, and
//! the pane says so instead of showing empty grids.
//!
//! The Jobs tab opens into one job: its steps, and the schedules it could
//! use. History can be narrowed to one job or one result.

mod model;
mod query;
mod steps;

use gpui::{
    Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Window, div,
    prelude::*, px,
};
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{InputEvent, InputState, TextareaState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, Sizable as _};

use crate::field_input::FieldInput;
use sqlly_ai::agent::history::{HISTORY_ROW_CAP, HistoryFilter, RunStatus};
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_services::{
    AdminToolsService, AlertDefinition, JobDefinition, JobStepDefinition, OperatorDefinition,
    ScheduleDefinition, StepFlow, comment_safe, describe_schedule, next_run_after,
};

use crate::dialog::{Dialog, DialogFrame};
use crate::theme::Theme;
use crate::tool_dialog::{ToolDialogContext, ToolDialogEvent, ToolQuerySet};

use model::{HistoryRow, JobRow, JobScheduleRow, StepRow};
use query::{AgentOutcome, AgentRead};
use steps::{JobRef, STEP_FIELDS, STEP_POSITION, StepEditor};

/// Rows kept per load outside History, which has its own smaller page.
const LIST_ROW_CAP: usize = 5_000;

/// Characters of a message or command drawn under the grid. Copy always takes
/// the whole text; laying out more than this on every frame is slow.
const DETAIL_CHARS: usize = 20_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AgentTab {
    Jobs,
    History,
    Schedules,
    Operators,
    Alerts,
}

impl AgentTab {
    pub fn all() -> [AgentTab; 5] {
        [
            AgentTab::Jobs,
            AgentTab::History,
            AgentTab::Schedules,
            AgentTab::Operators,
            AgentTab::Alerts,
        ]
    }

    pub fn label(self) -> String {
        crate::localization::text(match self {
            AgentTab::Jobs => "explorer.sql_agent.tab_jobs",
            AgentTab::History => "explorer.sql_agent.tab_history",
            AgentTab::Schedules => "explorer.sql_agent.tab_schedules",
            AgentTab::Operators => "explorer.sql_agent.tab_operators",
            AgentTab::Alerts => "explorer.sql_agent.tab_alerts",
        })
    }

    pub fn query(self, admin: &dyn AdminToolsService) -> String {
        match self {
            AgentTab::Jobs => admin.agent_list_jobs_query(),
            AgentTab::History => admin.agent_filtered_history_query(&HistoryFilter::default()),
            AgentTab::Schedules => admin.agent_list_schedules_query(),
            AgentTab::Operators => admin.agent_list_operators_query(),
            AgentTab::Alerts => admin.agent_list_alerts_query(),
        }
    }
}

/// What the capability probe found.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Capability {
    Checking,
    Available,
    /// msdb.dbo.sysjobs does not exist (Azure SQL Database) or the probe
    /// failed; the string is the honest explanation.
    Unavailable(String),
}

/// What the Jobs tab shows: the list, or a part of one job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobView {
    List,
    Steps,
    Schedules,
}

/// The decoded rows behind the current grid, in the order the grid got them.
#[derive(Clone, Debug, Default, PartialEq)]
enum Loaded {
    /// Schedules, Operators and Alerts, read by column position.
    Raw(Vec<Vec<CellValue>>),
    Jobs(Vec<JobRow>),
    Steps(Vec<StepRow>),
    JobSchedules(Vec<JobScheduleRow>),
    History(Vec<HistoryRow>),
    #[default]
    Nothing,
}

/// The history result filter's choices, in dropdown order.
const HISTORY_RESULTS: [Option<RunStatus>; 6] = [
    None,
    Some(RunStatus::Failed),
    Some(RunStatus::Succeeded),
    Some(RunStatus::Retry),
    Some(RunStatus::Canceled),
    Some(RunStatus::InProgress),
];

fn history_result_labels() -> Vec<String> {
    vec![
        crate::localization::text("explorer.sql_agent.history_view.filter_all"),
        crate::localization::text("explorer.sql_agent.history_view.filter_failed"),
        crate::localization::text("explorer.sql_agent.history_view.filter_succeeded"),
        crate::localization::text("explorer.sql_agent.history_view.filter_retry"),
        crate::localization::text("explorer.sql_agent.history_view.filter_canceled"),
        crate::localization::text("explorer.sql_agent.history_view.filter_in_progress"),
    ]
}

/// Read the capability probe's row: available or not, and the engine edition
/// that explains a no.
fn capability_from(row: Option<&Vec<CellValue>>) -> Capability {
    let available = row
        .and_then(|row| row.first())
        .is_some_and(|cell| matches!(cell, CellValue::I64(1) | CellValue::Bool(true)));
    if available {
        return Capability::Available;
    }
    let edition = row.and_then(|row| cell_i32(row.get(1)));
    Capability::Unavailable(crate::localization::text(match edition {
        Some(4) => "explorer.sql_agent.unavailable_express",
        None | Some(5 | 6 | 11 | 12) => "explorer.sql_agent.unavailable",
        Some(_) => "explorer.sql_agent.unavailable_permission",
    }))
}

impl EventEmitter<ToolDialogEvent> for SqlAgentPane {}

pub struct SqlAgentPane {
    context: ToolDialogContext,
    capability: Capability,
    tab: AgentTab,
    grid: Option<Entity<SqllyDataTable>>,
    /// The loaded rows behind the grid, for the actions on a selected row.
    loaded: Loaded,
    /// More rows matched than were read.
    capped: bool,
    /// The rows came from msdb's procedures because the tables are closed to
    /// this login.
    through_procedures: bool,
    /// Whether the Agent service runs; `None` when the login may not know.
    agent_running: Option<bool>,
    /// The language the grid's headers and words were written in.
    grid_language: u64,
    job_view: JobView,
    /// The job whose steps or schedules are shown.
    job: Option<JobRef>,
    /// The job History is narrowed to.
    history_job: Option<JobRef>,
    history_result: Option<RunStatus>,
    history_select: Entity<SelectState<Vec<String>>>,
    step_editor: Option<StepEditor>,
    error: Option<String>,
    loading: bool,
    refresh_generation: u64,
    editor: Option<AgentEditor>,
    editor_inputs: [FieldInput; 8],
    editor_values: [String; 8],
    editor_enabled: bool,
    /// Values, enabled flag and flow as the editor was filled in.
    editor_filled: ([String; 8], bool, JobFlowFields),
    /// On success / On failure dropdowns of the job step editor, each with
    /// the box for its Go to step target.
    flow_selects: [Entity<SelectState<Vec<String>>>; 2],
    flow_step_inputs: [Entity<InputState>; 2],
    flow: JobFlowFields,
    _editor_subscriptions: Vec<gpui::Subscription>,
    focus_handle: FocusHandle,
    frame: DialogFrame,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorMode {
    Create,
    Edit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AgentEditor {
    tab: AgentTab,
    mode: EditorMode,
    original_name: Option<String>,
    record_id: Option<i32>,
    /// The job being edited, with the owner it had.
    job: Option<(JobRef, String)>,
    /// How many jobs use the schedule being edited.
    used_by: i32,
}

impl AgentEditor {
    fn title(&self) -> String {
        let mode = crate::localization::text(match self.mode {
            EditorMode::Create => "explorer.sql_agent.mode_create",
            EditorMode::Edit => "explorer.sql_agent.mode_edit",
        });
        let subject = crate::localization::text(match self.tab {
            AgentTab::Jobs if self.mode == EditorMode::Edit => {
                "explorer.sql_agent.jobs_view.column_name"
            }
            AgentTab::Jobs => "explorer.sql_agent.editor_job",
            AgentTab::Schedules => "explorer.sql_agent.editor_schedule",
            AgentTab::Alerts => "explorer.sql_agent.editor_alert",
            AgentTab::Operators => "explorer.sql_agent.editor_operator",
            AgentTab::History => "explorer.sql_agent.editor_item",
        });
        crate::localization::format(
            "explorer.sql_agent.editor_title",
            &[("mode", &mode), ("subject", &subject)],
        )
    }
}

/// Each job field's place in the shared editor inputs, with its label. The
/// first [`JOB_ONLY_FIELDS`] describe the job; the others are a new job's
/// first step. An existing job's steps are changed in its Steps view, which
/// knows which step is which.
const JOB_FIELDS: [(usize, &str); 7] = [
    (0, "explorer.sql_agent.field_job_name"),
    (1, "explorer.sql_agent.field_description"),
    (2, "explorer.sql_agent.field_owner_login"),
    (4, "explorer.sql_agent.field_step_name"),
    (5, "explorer.sql_agent.field_subsystem"),
    (6, "explorer.sql_agent.field_step_database"),
    (7, "explorer.sql_agent.field_step_command"),
];
const JOB_ONLY_FIELDS: usize = 3;
const SCHEDULE_FIELDS: [&str; 7] = [
    "explorer.sql_agent.field_schedule_name",
    "explorer.sql_agent.field_frequency_type",
    "explorer.sql_agent.field_frequency_interval",
    "explorer.sql_agent.field_recurrence_factor",
    "explorer.sql_agent.field_relative_interval",
    "explorer.sql_agent.field_start_time",
    "explorer.sql_agent.field_attach_job",
];
const ALERT_FIELDS: [&str; 5] = [
    "explorer.sql_agent.field_alert_name",
    "explorer.sql_agent.field_message_id",
    "explorer.sql_agent.field_severity",
    "explorer.sql_agent.field_delay_seconds",
    "explorer.sql_agent.field_notify_operator",
];
const OPERATOR_FIELDS: [&str; 2] = [
    "explorer.sql_agent.field_operator_name",
    "explorer.sql_agent.field_email",
];

/// Labels of the job step editor's On success / On failure dropdowns.
const FLOW_FIELDS: [&str; 2] = [
    "explorer.sql_agent.field_on_success",
    "explorer.sql_agent.field_on_failure",
];

/// The On success / On failure dropdown options, in row order; row 0 sets
/// nothing, so an edited step keeps what it has.
const FLOW_CHOICES: [&str; 5] = [
    "explorer.sql_agent.flow_unchanged",
    "explorer.sql_agent.flow_next_step",
    "explorer.sql_agent.flow_quit_success",
    "explorer.sql_agent.flow_quit_failure",
    "explorer.sql_agent.flow_go_to_step",
];
const FLOW_GO_TO_STEP: usize = 4;

/// The job step editor's flow settings: the chosen [`FLOW_CHOICES`] row and
/// the typed Go to step target, on success then on failure.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct JobFlowFields {
    choice: [usize; 2],
    step: [String; 2],
}

/// The step flow one dropdown asks for. `own_step` is the step being
/// scripted (the typed step ID, or 1 for a new job's only step): SQL Server
/// refuses a step that goes to itself.
fn step_flow(
    flow: &JobFlowFields,
    which: usize,
    own_step: Option<i32>,
) -> Result<Option<StepFlow>, String> {
    let label = || crate::localization::text(FLOW_FIELDS[which]);
    Ok(match flow.choice[which] {
        1 => Some(StepFlow::NextStep),
        2 => Some(StepFlow::QuitWithSuccess),
        3 => Some(StepFlow::QuitWithFailure),
        FLOW_GO_TO_STEP => {
            let target = flow.step[which]
                .trim()
                .parse::<i32>()
                .ok()
                .filter(|step| *step >= 1)
                .ok_or_else(|| {
                    crate::localization::format(
                        "explorer.sql_agent.flow_target_step_required",
                        &[("label", &label())],
                    )
                })?;
            if own_step == Some(target) {
                return Err(crate::localization::format(
                    "explorer.sql_agent.flow_target_step_self",
                    &[("label", &label())],
                ));
            }
            Some(StepFlow::GoToStep(target))
        }
        _ => None,
    })
}

/// What a Jobs-tab script action produces. Script-first: each variant maps
/// to reviewed SQL, never to direct execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobScriptAction {
    Start,
    Stop,
    Enable,
    Disable,
}

impl JobScriptAction {
    fn label(self) -> String {
        crate::localization::text(match self {
            JobScriptAction::Start => "explorer.sql_agent.script_start",
            JobScriptAction::Stop => "explorer.sql_agent.script_stop",
            JobScriptAction::Enable => "explorer.sql_agent.script_enable",
            JobScriptAction::Disable => "explorer.sql_agent.script_disable",
        })
    }

    fn sql_for(self, admin: &dyn AdminToolsService, job: &JobRef) -> String {
        let statement = match self {
            JobScriptAction::Start => admin.agent_start_job_sql(job.key()),
            JobScriptAction::Stop => admin.agent_stop_job_sql(job.key()),
            JobScriptAction::Enable => admin.agent_set_job_enabled_sql(job.key(), true),
            JobScriptAction::Disable => admin.agent_set_job_enabled_sql(job.key(), false),
        };
        format!(
            "-- Review, then run. Requires an msdb SQLAgent role (or sysadmin).\n-- Job: \"{}\"\n{statement}",
            comment_safe(&job.name)
        )
    }
}

/// Append "Recurrence" and "Next run" columns to the Schedules grid, computed
/// locally from the sysschedules frequency encoding — no server round trip.
/// Row shape (list_schedules_query): schedule_id, name, enabled, freq_type,
/// freq_interval, active_start_date, active_end_date, active_start_time,
/// freq_recurrence_factor, freq_relative_interval, job_count, server_now. The
/// last one is the server's clock, which schedules run by; it is taken out.
fn append_schedule_readability(set: &mut crate::tool_dialog::ToolQuerySet) {
    const SERVER_NOW: usize = 11;
    if set.columns.len() > SERVER_NOW {
        set.columns.remove(SERVER_NOW);
    }
    set.columns.push(sqlly_core::ResultColumn {
        name: "recurrence".into(),
        data_type: "nvarchar".into(),
        nullable: true,
    });
    set.columns.push(sqlly_core::ResultColumn {
        name: "next_run".into(),
        data_type: "nvarchar".into(),
        nullable: true,
    });
    for row in &mut set.rows {
        let now = (row.len() > SERVER_NOW)
            .then(|| cell_string(Some(&row.remove(SERVER_NOW))))
            .and_then(|now| {
                chrono::NaiveDateTime::parse_from_str(now.trim(), "%Y-%m-%d %H:%M:%S").ok()
            });
        // Every second week or month counts from the start date, which is not
        // worked out here.
        let skips = matches!(cell_i32(row.get(3)), Some(8 | 16))
            && cell_i32(row.get(8)).is_some_and(|factor| factor > 1);
        let freq_type = cell_i32(row.get(3));
        let freq_interval = cell_i32(row.get(4)).unwrap_or(0);
        let start_time = cell_i32(row.get(7)).unwrap_or(0);
        match freq_type {
            Some(freq_type) => {
                row.push(CellValue::String(describe_schedule(
                    freq_type,
                    freq_interval,
                    start_time,
                )));
                let next = now
                    .filter(|_| !skips)
                    .and_then(|now| next_run_after(freq_type, freq_interval, start_time, now));
                row.push(match next {
                    Some(when) => CellValue::String(when.format("%Y-%m-%d %H:%M:%S").to_string()),
                    None => CellValue::Null,
                });
            }
            None => {
                row.push(CellValue::Null);
                row.push(CellValue::Null);
            }
        }
    }
}

/// Append a human "condition" column to the Alerts grid via the typed alert
/// parser. Row shape (list_alerts_query): id, name, enabled, message_id,
/// severity, delay_between_responses.
fn append_alert_condition(
    admin: &dyn AdminToolsService,
    set: &mut crate::tool_dialog::ToolQuerySet,
) {
    set.columns.push(sqlly_core::ResultColumn {
        name: "condition".into(),
        data_type: "nvarchar".into(),
        nullable: true,
    });
    for row in &mut set.rows {
        let name = match row.get(1) {
            Some(CellValue::String(s)) => Some(s.clone()),
            _ => None,
        };
        let parsed = admin.agent_parse_alert_row(
            cell_i32(row.first()).map(i64::from),
            name.as_deref(),
            cell_i32(row.get(2)).map(i64::from),
            cell_i32(row.get(3)).map(i64::from),
            cell_i32(row.get(4)).map(i64::from),
            cell_i32(row.get(5)).map(i64::from),
        );
        row.push(match parsed {
            Some(alert) => CellValue::String(alert.condition),
            None => CellValue::Null,
        });
    }
}

/// The (name, enabled) pair from one Jobs-tab row (job_id, name, enabled),
/// tolerant of the driver's bool-vs-integer representation of `enabled`.
fn job_from_row(row: &[CellValue]) -> Option<(String, bool)> {
    let name = match row.get(1)? {
        CellValue::String(s) if !s.trim().is_empty() => s.clone(),
        _ => return None,
    };
    let enabled = match row.get(2) {
        Some(CellValue::Bool(b)) => *b,
        Some(CellValue::I64(n)) => *n != 0,
        Some(CellValue::String(s)) => s == "1" || s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    Some((name, enabled))
}

fn cell_string(value: Option<&CellValue>) -> String {
    match value {
        Some(CellValue::String(value)) => value.clone(),
        Some(CellValue::I64(value)) => value.to_string(),
        Some(CellValue::F64(value)) => value.to_string(),
        Some(CellValue::Bool(value)) => i32::from(*value).to_string(),
        _ => String::new(),
    }
}

fn cell_i32(value: Option<&CellValue>) -> Option<i32> {
    match value? {
        CellValue::I64(value) => i32::try_from(*value).ok(),
        CellValue::F64(value) if value.is_finite() => Some(*value as i32),
        CellValue::String(value) => value.trim().parse().ok(),
        _ => None,
    }
}

fn cell_bool(value: Option<&CellValue>) -> bool {
    matches!(value, Some(CellValue::Bool(true)) | Some(CellValue::I64(1)))
        || matches!(value, Some(CellValue::String(value)) if value == "1" || value.eq_ignore_ascii_case("true"))
}

fn parse_i32_field(value: &str, label: &str) -> Result<i32, String> {
    value.trim().parse::<i32>().map_err(|_| {
        crate::localization::format(
            "explorer.sql_agent.whole_number_required",
            &[("label", &crate::localization::text(label))],
        )
    })
}

/// msdb cuts a longer name off without a word, and the script would then make
/// or look for another name than the one typed.
fn check_name_length(name: &str) -> Result<(), String> {
    if name.trim().encode_utf16().count() <= 128 {
        return Ok(());
    }
    Err(crate::localization::text(
        "explorer.sql_agent.name_too_long",
    ))
}

fn valid_agent_time(value: i32) -> bool {
    (0..=23).contains(&(value / 10_000))
        && (0..=59).contains(&((value / 100) % 100))
        && (0..=59).contains(&(value % 100))
}

fn editor_script(
    admin: &dyn AdminToolsService,
    editor: &AgentEditor,
    values: &[String; 8],
    enabled: bool,
    flow: &JobFlowFields,
) -> Result<String, String> {
    let body = match editor.tab {
        AgentTab::Jobs => {
            let name = values[0].trim();
            if name.is_empty() {
                return Err(crate::localization::text(
                    "explorer.sql_agent.job_name_required",
                ));
            }
            check_name_length(name)?;
            let owner = values[2].trim();
            let mut job = JobDefinition {
                name: name.into(),
                enabled,
                description: values[1].trim().into(),
                owner_login: (!owner.is_empty()).then(|| owner.into()),
            };
            if editor.mode == EditorMode::Edit {
                let (target, old_owner) = editor
                    .job
                    .as_ref()
                    .ok_or_else(|| crate::localization::text("explorer.sql_agent.select_job"))?;
                // Only sysadmin may name an owner, even the one it has.
                if owner == old_owner.trim() {
                    job.owner_login = None;
                }
                format!(
                    "-- Job: \"{}\"\n{}",
                    comment_safe(&target.name),
                    admin.agent_update_job_sql(target.key(), &job)
                )
            } else {
                let has_step = !values[4].trim().is_empty()
                    || !values[7].trim().is_empty()
                    || flow.choice.iter().any(|choice| *choice != 0);
                if has_step && (values[4].trim().is_empty() || values[7].trim().is_empty()) {
                    return Err(crate::localization::text(
                        "explorer.sql_agent.step_name_command_required",
                    ));
                }
                check_name_length(&values[4])?;
                // A new job's only step is step 1.
                let on_success = step_flow(flow, 0, Some(1))?;
                let on_failure = step_flow(flow, 1, Some(1))?;
                let step = has_step.then(|| JobStepDefinition {
                    step_name: values[4].trim().into(),
                    subsystem: if values[5].trim().is_empty() {
                        "TSQL".into()
                    } else {
                        values[5].trim().into()
                    },
                    command: values[7].clone(),
                    database_name: (!values[6].trim().is_empty()).then(|| values[6].trim().into()),
                    on_success,
                    on_failure,
                });
                admin.agent_create_job_full_sql(&job, step.as_slice())
            }
        }
        AgentTab::Schedules => {
            let name = values[0].trim();
            if name.is_empty() {
                return Err(crate::localization::text(
                    "explorer.sql_agent.schedule_name_required",
                ));
            }
            check_name_length(name)?;
            let freq_type = parse_i32_field(&values[1], "explorer.sql_agent.field_frequency_type")?;
            if ![1, 4, 8, 16, 32, 64, 128].contains(&freq_type) {
                return Err(crate::localization::text(
                    "explorer.sql_agent.frequency_type_invalid",
                ));
            }
            let freq_interval =
                parse_i32_field(&values[2], "explorer.sql_agent.field_frequency_interval")?.max(1);
            // Weekly and monthly schedules need these; blank means every week
            // or month, and the first one in it.
            let or_one = |value: &str, label: &str| {
                if value.trim().is_empty() {
                    Ok(1)
                } else {
                    parse_i32_field(value, label).map(|number| number.max(1))
                }
            };
            let recurrence_factor =
                or_one(&values[3], "explorer.sql_agent.field_recurrence_factor")?;
            let relative_interval =
                or_one(&values[4], "explorer.sql_agent.field_relative_interval")?;
            let active_start_time =
                parse_i32_field(&values[5], "explorer.sql_agent.field_start_time")?;
            if !valid_agent_time(active_start_time) {
                return Err(crate::localization::text(
                    "explorer.sql_agent.start_time_invalid",
                ));
            }
            let definition = ScheduleDefinition {
                name: name.into(),
                enabled,
                freq_type,
                freq_interval,
                recurrence_factor,
                relative_interval,
                active_start_time,
            };
            let attach_to = Some(values[6].trim()).filter(|job| !job.is_empty());
            match editor.mode {
                EditorMode::Create => admin.agent_create_schedule_sql(&definition, attach_to),
                EditorMode::Edit => {
                    let shared = if editor.used_by > 1 {
                        format!(
                            "-- {} jobs use this schedule, and the change applies to all of them.\n",
                            editor.used_by
                        )
                    } else {
                        String::new()
                    };
                    let id = editor.record_id.ok_or_else(|| {
                        crate::localization::text("explorer.sql_agent.select_schedule_edit")
                    })?;
                    shared + &admin.agent_update_schedule_sql(id, &definition, attach_to)
                }
            }
        }
        AgentTab::Alerts => {
            let name = values[0].trim();
            if name.is_empty() {
                return Err(crate::localization::text(
                    "explorer.sql_agent.alert_name_required",
                ));
            }
            let message_id =
                parse_i32_field(&values[1], "explorer.sql_agent.field_message_id")?.max(0);
            let severity = parse_i32_field(&values[2], "explorer.sql_agent.field_severity")?;
            if !(0..=25).contains(&severity) {
                return Err(crate::localization::text(
                    "explorer.sql_agent.severity_invalid",
                ));
            }
            if (message_id > 0) == (severity > 0) {
                return Err(crate::localization::text(
                    "explorer.sql_agent.message_or_severity",
                ));
            }
            let alert = AlertDefinition {
                name: name.into(),
                enabled,
                message_id,
                severity,
                delay_between_responses: parse_i32_field(
                    &values[3],
                    "explorer.sql_agent.field_delay_seconds",
                )?
                .max(0),
            };
            let notify = Some(values[4].trim()).filter(|operator| !operator.is_empty());
            match editor.mode {
                EditorMode::Create => admin.agent_create_alert_sql(&alert, notify),
                EditorMode::Edit => admin.agent_update_alert_sql(
                    editor.original_name.as_deref().unwrap_or(name),
                    &alert,
                    notify,
                ),
            }
        }
        AgentTab::Operators => {
            let name = values[0].trim();
            if name.is_empty() {
                return Err(crate::localization::text(
                    "explorer.sql_agent.operator_name_required",
                ));
            }
            let operator = OperatorDefinition {
                name: name.into(),
                enabled,
                email_address: (!values[1].trim().is_empty()).then(|| values[1].trim().into()),
            };
            match editor.mode {
                EditorMode::Create => admin.agent_create_operator_sql(&operator),
                EditorMode::Edit => admin.agent_update_operator_sql(
                    editor.original_name.as_deref().unwrap_or(name),
                    &operator,
                ),
            }
        }
        AgentTab::History => {
            return Err(crate::localization::text("explorer.sql_agent.no_editor"));
        }
    };
    Ok(format!(
        "-- Review this SQL Agent change before running it. Requires an appropriate msdb SQLAgent role (or sysadmin).\n{body}"
    ))
}

/// The reviewed deletion script for one selected row of a tab. Pure so the
/// per-tab wiring is testable; the SQL always carries a warning header and,
/// per the script-first contract, never runs from the pane.
fn delete_script(
    admin: &dyn AdminToolsService,
    tab: AgentTab,
    row: &[CellValue],
) -> Result<String, String> {
    let body = match tab {
        AgentTab::Jobs => {
            let (name, _) = job_from_row(row)
                .ok_or_else(|| crate::localization::text("explorer.sql_agent.select_job"))?;
            let job = JobRef {
                id: cell_string(row.first()),
                name,
                start_step_id: 1,
            };
            format!(
                "-- Job: \"{}\"\n{}",
                comment_safe(&job.name),
                admin.agent_delete_job_sql(job.key())
            )
        }
        AgentTab::Schedules => {
            let id = cell_i32(row.first())
                .ok_or_else(|| crate::localization::text("explorer.sql_agent.select_schedule"))?;
            admin.agent_delete_schedule_sql(id)
        }
        AgentTab::Alerts => {
            let name = cell_string(row.get(1));
            if name.trim().is_empty() {
                return Err(crate::localization::text("explorer.sql_agent.select_alert"));
            }
            admin.agent_delete_alert_sql(name.trim())
        }
        AgentTab::Operators => {
            let name = cell_string(row.get(1));
            if name.trim().is_empty() {
                return Err(crate::localization::text(
                    "explorer.sql_agent.select_operator",
                ));
            }
            admin.agent_delete_operator_sql(name.trim())
        }
        AgentTab::History => {
            return Err(crate::localization::text(
                "explorer.sql_agent.history_delete_unsupported",
            ));
        }
    };
    Ok(format!(
        "-- Review before running: this permanently deletes the selected SQL Agent object.\n-- Requires an appropriate msdb SQLAgent role (or sysadmin).\n{body}"
    ))
}

impl SqlAgentPane {
    pub fn new(
        context: ToolDialogContext,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let editor_inputs: [FieldInput; 8] = std::array::from_fn(|index| {
            if index == 7 {
                FieldInput::Multi(cx.new(|cx| {
                    TextareaState::new(window, cx)
                        .auto_grow(4, 8)
                        .soft_wrap(true)
                }))
            } else {
                FieldInput::Single(cx.new(|cx| InputState::new(window, cx)))
            }
        });
        let mut editor_subscriptions = Vec::new();
        for (index, input) in editor_inputs.iter().enumerate() {
            editor_subscriptions.push(input.subscribe(
                window,
                cx,
                move |this: &mut Self, event, _window, cx| {
                    if let InputEvent::Change = event {
                        let value = this.editor_inputs[index].value(cx);
                        this.editor_values[index] = value;
                        cx.notify();
                    }
                },
            ));
        }
        let flow_selects: [Entity<SelectState<Vec<String>>>; 2] = std::array::from_fn(|_| {
            cx.new(|cx| {
                SelectState::new(
                    crate::localization::select_labels(window, cx, || {
                        FLOW_CHOICES
                            .iter()
                            .map(|key| crate::localization::text(key))
                            .collect()
                    }),
                    Some(gpui_component::IndexPath::new(0)),
                    window,
                    cx,
                )
            })
        });
        let history_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, history_result_labels),
                Some(gpui_component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        editor_subscriptions.push(cx.subscribe_in(
            &history_select,
            window,
            |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(value) = event;
                if value.is_none() {
                    return;
                }
                let result = select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| HISTORY_RESULTS.get(index.row).copied())
                    .flatten();
                if this.history_result != result {
                    this.history_result = result;
                    this.reload(cx);
                }
            },
        ));
        let flow_step_inputs: [Entity<InputState>; 2] = std::array::from_fn(|_| {
            cx.new(|cx| {
                let placeholder = crate::localization::input_placeholder(
                    window,
                    cx,
                    "explorer.sql_agent.flow_step_placeholder",
                );
                InputState::new(window, cx).placeholder(placeholder)
            })
        });
        for (which, select) in flow_selects.iter().enumerate() {
            editor_subscriptions.push(cx.subscribe_in(
                select,
                window,
                move |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    let SelectEvent::Confirm(value) = event;
                    if value.is_some() {
                        this.flow.choice[which] = select
                            .read(cx)
                            .selected_index(cx)
                            .map(|ix| ix.row)
                            .unwrap_or(0);
                        cx.notify();
                    }
                },
            ));
        }
        for (which, input) in flow_step_inputs.iter().enumerate() {
            editor_subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this: &mut Self, input, event: &InputEvent, _window, cx| {
                    if let InputEvent::Change = event {
                        this.flow.step[which] = input.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ));
        }
        let mut this = Self {
            context,
            capability: Capability::Checking,
            tab: AgentTab::Jobs,
            grid: None,
            loaded: Loaded::Nothing,
            capped: false,
            through_procedures: false,
            agent_running: None,
            grid_language: crate::localization::chrome_revision(),
            job_view: JobView::List,
            job: None,
            history_job: None,
            history_result: None,
            history_select,
            step_editor: None,
            error: None,
            loading: true,
            refresh_generation: 0,
            editor: None,
            editor_inputs,
            editor_values: std::array::from_fn(|_| String::new()),
            editor_enabled: true,
            editor_filled: Default::default(),
            flow_selects,
            flow_step_inputs,
            flow: JobFlowFields::default(),
            _editor_subscriptions: editor_subscriptions,
            focus_handle: cx.focus_handle(),
            frame: DialogFrame::new(Theme::scaled(1040.0), Theme::scaled(640.0)),
        };
        this.check_capability(cx);
        this
    }

    fn check_capability(&mut self, cx: &mut gpui::Context<Self>) {
        self.capability = Capability::Checking;
        self.refresh_generation += 1;
        let generation = self.refresh_generation;
        crate::tool_dialog::run_query(
            &self.context,
            self.context.services.admin_tools.agent_capability_query(),
            cx,
            move |this, outcome, cx| {
                if this.refresh_generation != generation {
                    return;
                }
                if let Some(err) = outcome.error {
                    this.capability = Capability::Unavailable(err);
                    this.loading = false;
                } else {
                    this.capability =
                        capability_from(outcome.sets.first().and_then(|set| set.rows.first()));
                    if this.capability == Capability::Available {
                        this.load_tab(cx);
                    } else {
                        this.loading = false;
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn switch_tab(&mut self, tab: AgentTab, cx: &mut gpui::Context<Self>) {
        if self.tab != tab || self.job_view != JobView::List || self.history_job.is_some() {
            self.tab = tab;
            self.job_view = JobView::List;
            self.job = None;
            self.history_job = None;
            self.reload(cx);
        }
    }

    /// Drop what is shown and read the current view again.
    fn reload(&mut self, cx: &mut gpui::Context<Self>) {
        self.editor = None;
        self.step_editor = None;
        self.grid = None;
        self.loaded = Loaded::Nothing;
        self.capped = false;
        self.through_procedures = false;
        self.error = None;
        if self.capability == Capability::Available {
            self.load_tab(cx);
        }
        cx.notify();
    }

    /// Open the selected job's steps or schedules in place of the list.
    fn open_job_view(&mut self, view: JobView, cx: &mut gpui::Context<Self>) {
        let Some(job) = self.selected_job_row(cx).map(JobRef::new) else {
            self.ask_for_job(cx);
            return;
        };
        self.job = Some(job);
        self.job_view = view;
        self.reload(cx);
    }

    fn open_job_history(&mut self, cx: &mut gpui::Context<Self>) {
        let job = match self.job_view {
            JobView::List => self.selected_job_row(cx).map(JobRef::new),
            JobView::Steps | JobView::Schedules => self.job.clone(),
        };
        let Some(job) = job else {
            self.ask_for_job(cx);
            return;
        };
        self.tab = AgentTab::History;
        self.job_view = JobView::List;
        self.job = None;
        self.history_job = Some(job);
        self.reload(cx);
    }

    fn back_to_jobs(&mut self, cx: &mut gpui::Context<Self>) {
        self.switch_tab(AgentTab::Jobs, cx);
    }

    fn ask_for_job(&mut self, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::Status {
            level: crate::app::StatusLevel::Info,
            message: crate::localization::text("explorer.sql_agent.jobs_view.select_job"),
        });
    }

    /// What to run for the current view.
    fn current_read(&self) -> AgentRead {
        let admin = &*self.context.services.admin_tools;
        let (sql, procedure, shown) = match (self.tab, self.job_view, &self.job) {
            (AgentTab::Jobs, JobView::Steps, Some(job)) => (
                admin.agent_job_steps_query(&job.id),
                Some(admin.agent_job_steps_procedure(&job.id)),
                LIST_ROW_CAP,
            ),
            (AgentTab::Jobs, JobView::Schedules, Some(job)) => (
                admin.agent_job_schedules_query(&job.id),
                Some(admin.agent_job_schedules_procedure(&job.id)),
                LIST_ROW_CAP,
            ),
            (AgentTab::Jobs, _, _) => (
                self.tab.query(admin),
                Some(admin.agent_list_jobs_procedure()),
                LIST_ROW_CAP,
            ),
            (AgentTab::History, _, _) => {
                let filter = HistoryFilter {
                    job_id: self.history_job.as_ref().map(|job| job.id.clone()),
                    status: self.history_result,
                };
                (
                    admin.agent_filtered_history_query(&filter),
                    Some(admin.agent_filtered_history_procedure(&filter)),
                    HISTORY_ROW_CAP,
                )
            }
            _ => (self.tab.query(admin), None, LIST_ROW_CAP),
        };
        AgentRead {
            sql,
            procedure,
            // One more than is shown, to notice when rows are left out.
            row_cap: shown + 1,
        }
    }

    fn load_tab(&mut self, cx: &mut gpui::Context<Self>) {
        self.loading = true;
        self.refresh_generation += 1;
        let generation = self.refresh_generation;
        let read = self.current_read();
        query::run(&self.context, read, cx, move |this, outcome, cx| {
            this.finish_load(generation, outcome, cx);
        });
        if self.tab == AgentTab::Jobs && self.job_view == JobView::List {
            crate::tool_dialog::run_query(
                &self.context,
                self.context.services.admin_tools.agent_service_query(),
                cx,
                move |this, outcome, cx| {
                    let status = match outcome.error {
                        Some(_) => None,
                        None => outcome
                            .sets
                            .first()
                            .and_then(|set| set.rows.first())
                            .and_then(|row| cell_i32(row.first())),
                    };
                    this.finish_service_check(generation, status, cx);
                },
            );
        }
        cx.notify();
    }

    /// Show a finished read, unless the pane has asked for something else
    /// since.
    fn finish_load(
        &mut self,
        generation: u64,
        outcome: AgentOutcome,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.refresh_generation != generation {
            return;
        }
        self.loading = false;
        self.grid = None;
        self.loaded = Loaded::Nothing;
        self.capped = false;
        self.through_procedures = outcome.through_procedures;
        self.error = outcome.error;
        if self.error.is_some() {
            cx.notify();
            return;
        }
        let shown = if self.tab == AgentTab::History {
            HISTORY_ROW_CAP
        } else {
            LIST_ROW_CAP
        };
        let mut sets = outcome.sets;
        for set in &mut sets {
            self.capped |= set.rows.len() > shown;
            set.rows.truncate(shown);
        }
        let first = sets.first().cloned().unwrap_or_default();
        match (self.tab, self.job_view) {
            (AgentTab::Jobs, JobView::List) => {
                self.loaded = Loaded::Jobs(model::decode_jobs(&first));
                self.rebuild_grid(cx);
            }
            (AgentTab::Jobs, JobView::Steps) => {
                self.loaded = Loaded::Steps(model::decode_steps(&first, &outcome.cut_rows));
                self.rebuild_grid(cx);
            }
            (AgentTab::Jobs, JobView::Schedules) => {
                self.loaded = Loaded::JobSchedules(model::decode_job_schedules(&sets));
                self.rebuild_grid(cx);
            }
            (AgentTab::History, _) => {
                self.loaded = Loaded::History(model::decode_history(&first));
                self.rebuild_grid(cx);
            }
            (AgentTab::Schedules | AgentTab::Operators | AgentTab::Alerts, _) => {
                let mut set = first;
                // Enrich raw msdb rows with locally computed, human-readable
                // columns. Appended at the END so the editors' fixed value
                // indices stay valid.
                match self.tab {
                    AgentTab::Schedules => append_schedule_readability(&mut set),
                    AgentTab::Alerts => {
                        append_alert_condition(&*self.context.services.admin_tools, &mut set)
                    }
                    _ => {}
                }
                if !set.rows.is_empty() {
                    self.grid = crate::tool_dialog::build_result_grid(&set, cx);
                }
                self.loaded = Loaded::Raw(set.rows);
            }
        }
        cx.notify();
    }

    /// `sys.dm_server_services` status: 4 is running, 1 stopped, the others
    /// on their way to one of those. No answer leaves it unknown.
    fn finish_service_check(
        &mut self,
        generation: u64,
        status: Option<i32>,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.refresh_generation != generation {
            return;
        }
        let was_stopped = self.agent_running == Some(false);
        self.agent_running = match status {
            Some(4) => Some(true),
            Some(1) => Some(false),
            _ => None,
        };
        let shows_running = matches!(
            &self.loaded,
            Loaded::Jobs(jobs) if jobs.iter().any(|job| job.running)
        );
        if shows_running && was_stopped != (self.agent_running == Some(false)) {
            self.rebuild_grid(cx);
        }
        cx.notify();
    }

    /// Build the grid from the decoded rows, in the current language. The
    /// tabs read by position keep the grid they were loaded with.
    fn rebuild_grid(&mut self, cx: &mut gpui::Context<Self>) {
        self.grid_language = crate::localization::chrome_revision();
        let set: ToolQuerySet = match &self.loaded {
            Loaded::Jobs(jobs) => model::jobs_grid(jobs, self.agent_running == Some(false)),
            Loaded::Steps(steps) => model::steps_grid(steps),
            Loaded::JobSchedules(schedules) => model::job_schedules_grid(schedules),
            Loaded::History(history) => model::history_grid(history),
            Loaded::Raw(_) | Loaded::Nothing => return,
        };
        self.grid = if set.rows.is_empty() {
            None
        } else {
            crate::tool_dialog::build_result_grid(&set, cx)
        };
    }

    fn row_count(&self) -> usize {
        match &self.loaded {
            Loaded::Raw(rows) => rows.len(),
            Loaded::Jobs(jobs) => jobs.len(),
            Loaded::Steps(steps) => steps.len(),
            Loaded::JobSchedules(schedules) => schedules.len(),
            Loaded::History(history) => history.len(),
            Loaded::Nothing => 0,
        }
    }

    fn selected_index(&self, cx: &gpui::App) -> Option<usize> {
        crate::tool_dialog::selected_source_row(self.grid.as_ref()?, cx)
    }

    fn selected_job_row(&self, cx: &gpui::App) -> Option<&JobRow> {
        match &self.loaded {
            Loaded::Jobs(jobs) => jobs.get(self.selected_index(cx)?),
            _ => None,
        }
    }

    fn selected_step(&self, cx: &gpui::App) -> Option<&StepRow> {
        match &self.loaded {
            Loaded::Steps(steps) => steps.get(self.selected_index(cx)?),
            _ => None,
        }
    }

    fn selected_job_schedule(&self, cx: &gpui::App) -> Option<&JobScheduleRow> {
        match &self.loaded {
            Loaded::JobSchedules(schedules) => schedules.get(self.selected_index(cx)?),
            _ => None,
        }
    }

    /// The Jobs list's selected job (name, enabled), if a row is selected.
    fn selected_job(&self, cx: &gpui::App) -> Option<(String, bool)> {
        self.selected_job_row(cx)
            .map(|job| (job.name.clone(), job.enabled))
    }

    /// The selected row of a list tab in the column order its editor and
    /// delete script read.
    fn selected_data_row(&self, cx: &gpui::App) -> Option<Vec<CellValue>> {
        match &self.loaded {
            Loaded::Raw(rows) => rows.get(self.selected_index(cx)?).cloned(),
            Loaded::Jobs(_) => self.selected_job_row(cx).map(|job| {
                vec![
                    CellValue::String(job.id.clone()),
                    CellValue::String(job.name.clone()),
                    CellValue::Bool(job.enabled),
                    CellValue::String(job.description.clone()),
                    CellValue::String(job.category.clone()),
                    CellValue::String(job.owner.clone()),
                ]
            }),
            _ => None,
        }
    }

    /// The full text behind the selected row: a history message or a step's
    /// command, with the heading that names it.
    fn selected_text(&self, cx: &gpui::App) -> Option<(String, String)> {
        let index = self.selected_index(cx)?;
        match &self.loaded {
            Loaded::History(history) => history.get(index).map(|row| {
                let heading = crate::localization::format(
                    "explorer.sql_agent.history_view.message_heading",
                    &[
                        ("job", &row.job_name),
                        ("part", &model::history_part(row)),
                        ("result", &model::status_text(row.status)),
                    ],
                );
                (heading, row.message.clone())
            }),
            Loaded::Steps(steps) => steps.get(index).map(|step| {
                let heading = crate::localization::format(
                    "explorer.sql_agent.steps_view.command_heading",
                    &[("step", &step.id.to_string()), ("name", &step.name)],
                );
                (heading, step.command.clone())
            }),
            _ => None,
        }
    }

    /// Hand a reviewed script to an editor tab and close, so the user lands
    /// on it.
    fn emit_script(&mut self, sql: String, message: String, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::ScriptToEditor { sql });
        cx.emit(ToolDialogEvent::Status {
            level: crate::app::StatusLevel::Info,
            message,
        });
        cx.emit(ToolDialogEvent::Close);
    }

    fn open_step_editor(
        &mut self,
        mode: EditorMode,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let (Some(job), Loaded::Steps(steps)) = (&self.job, &self.loaded) else {
            return;
        };
        let mut editor = StepEditor {
            job: job.clone(),
            step_id: None,
            steps: steps.clone(),
        };
        let (values, flow) = match mode {
            EditorMode::Create => {
                let mut values: [String; 8] = std::array::from_fn(|_| String::new());
                values[1] = "TSQL".into();
                values[2] = self.context.profile.database.clone().unwrap_or_default();
                (values, JobFlowFields::default())
            }
            EditorMode::Edit => {
                let Some(step) = self.selected_step(cx) else {
                    return;
                };
                if step.command_cut {
                    let message = crate::localization::format(
                        "explorer.sql_agent.steps_view.command_cut",
                        &[("step", &step.id.to_string())],
                    );
                    cx.emit(ToolDialogEvent::Status {
                        level: crate::app::StatusLevel::Warning,
                        message,
                    });
                    return;
                }
                editor.step_id = Some(step.id);
                (steps::step_values(step), steps::flow_fields(step))
            }
        };
        self.step_editor = Some(editor);
        self.fill_editor(values, flow, window, cx);
    }

    fn editor_fields(&self) -> ([String; 8], bool, JobFlowFields) {
        (
            self.editor_values.clone(),
            self.editor_enabled,
            self.flow.clone(),
        )
    }

    /// Put `values` and `flow` into the shared editor controls.
    fn fill_editor(
        &mut self,
        values: [String; 8],
        flow: JobFlowFields,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.editor_values = values.clone();
        for (input, value) in self.editor_inputs.iter().zip(values) {
            input.set_value(value, window, cx);
        }
        for (select, row) in self.flow_selects.iter().zip(flow.choice) {
            select.update(cx, |select, cx| {
                select.set_selected_index(Some(gpui_component::IndexPath::new(row)), window, cx);
            });
        }
        for (input, target) in self.flow_step_inputs.iter().zip(&flow.step) {
            input.update(cx, |input, cx| input.set_value(target.clone(), window, cx));
        }
        self.flow = flow;
        self.editor_filled = self.editor_fields();
        cx.notify();
    }

    fn script_step_delete(&mut self, cx: &mut gpui::Context<Self>) {
        let (Some(job), Loaded::Steps(all), Some(step)) =
            (&self.job, &self.loaded, self.selected_step(cx))
        else {
            return;
        };
        let admin = &*self.context.services.admin_tools;
        let Some(sql) = steps::step_delete_script(admin, job, all, step) else {
            return;
        };
        let message = crate::localization::format(
            "explorer.sql_agent.steps_view.delete_scripted",
            &[("step", &step.id.to_string()), ("job", &job.name)],
        );
        self.emit_script(sql, message, cx);
    }

    fn script_start_at_step(&mut self, cx: &mut gpui::Context<Self>) {
        let (Some(job), Some(step)) = (&self.job, self.selected_step(cx)) else {
            return;
        };
        let sql = steps::start_at_step_script(&*self.context.services.admin_tools, job, step);
        let message = crate::localization::format(
            "explorer.sql_agent.steps_view.start_scripted",
            &[("step", &step.id.to_string()), ("job", &job.name)],
        );
        self.emit_script(sql, message, cx);
    }

    fn script_schedule_link(&mut self, cx: &mut gpui::Context<Self>) {
        let (Some(job), Some(schedule)) = (&self.job, self.selected_job_schedule(cx)) else {
            return;
        };
        let sql = steps::schedule_link_script(&*self.context.services.admin_tools, job, schedule);
        let message = if schedule.attached {
            crate::localization::format(
                "explorer.sql_agent.schedules_view.detach_scripted",
                &[("schedule", &schedule.name), ("job", &job.name)],
            )
        } else {
            crate::localization::format(
                "explorer.sql_agent.schedules_view.attach_scripted",
                &[("schedule", &schedule.name), ("job", &job.name)],
            )
        };
        self.emit_script(sql, message, cx);
    }

    fn open_editor(&mut self, mode: EditorMode, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if !matches!(
            self.tab,
            AgentTab::Jobs | AgentTab::Schedules | AgentTab::Alerts | AgentTab::Operators
        ) || self.job_view != JobView::List
        {
            return;
        }
        let selected = (mode == EditorMode::Edit)
            .then(|| self.selected_data_row(cx))
            .flatten();
        let selected = selected.as_deref();
        if mode == EditorMode::Edit && selected.is_none() {
            cx.emit(ToolDialogEvent::Status {
                level: crate::app::StatusLevel::Info,
                message: crate::localization::format(
                    "explorer.sql_agent.select_row",
                    &[("tab", &self.tab.label().to_lowercase())],
                ),
            });
            return;
        }
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        let mut enabled = true;
        let mut original_name = None;
        let mut record_id = None;
        let mut job = None;
        let mut used_by = 0;
        match (self.tab, selected) {
            (AgentTab::Jobs, Some(row)) => {
                values[0] = cell_string(row.get(1));
                values[1] = cell_string(row.get(3));
                values[2] = cell_string(row.get(5));
                job = self
                    .selected_job_row(cx)
                    .map(|job| (JobRef::new(job), job.owner.clone()));
                enabled = cell_bool(row.get(2));
                original_name = Some(values[0].clone());
            }
            (AgentTab::Jobs, None) => {
                values[1] = "Created by SQLLY".into();
                values[4] = "Step 1".into();
                values[5] = "TSQL".into();
                values[6] = self.context.profile.database.clone().unwrap_or_default();
            }
            (AgentTab::Schedules, Some(row)) => {
                record_id = cell_i32(row.first());
                values[0] = cell_string(row.get(1));
                values[1] = cell_string(row.get(3));
                values[2] = cell_string(row.get(4));
                values[3] = cell_string(row.get(8));
                values[4] = cell_string(row.get(9));
                values[5] = cell_string(row.get(7));
                used_by = cell_i32(row.get(10)).unwrap_or(0);
                enabled = cell_bool(row.get(2));
                original_name = Some(values[0].clone());
            }
            (AgentTab::Schedules, None) => {
                values[1] = "4".into();
                values[2] = "1".into();
                values[3] = "1".into();
                values[4] = "1".into();
                values[5] = "020000".into();
            }
            (AgentTab::Alerts, Some(row)) => {
                record_id = cell_i32(row.first());
                values[0] = cell_string(row.get(1));
                values[1] = cell_string(row.get(3));
                values[2] = cell_string(row.get(4));
                values[3] = cell_string(row.get(5));
                enabled = cell_bool(row.get(2));
                original_name = Some(values[0].clone());
            }
            (AgentTab::Alerts, None) => {
                values[1] = "0".into();
                values[2] = "16".into();
                values[3] = "0".into();
            }
            (AgentTab::Operators, Some(row)) => {
                record_id = cell_i32(row.first());
                values[0] = cell_string(row.get(1));
                values[1] = cell_string(row.get(3));
                enabled = cell_bool(row.get(2));
                original_name = Some(values[0].clone());
            }
            (AgentTab::Operators, None) => {}
            _ => return,
        }
        self.editor = Some(AgentEditor {
            tab: self.tab,
            mode,
            original_name,
            record_id,
            job,
            used_by,
        });
        self.editor_enabled = enabled;
        self.fill_editor(values, JobFlowFields::default(), window, cx);
    }

    fn script_editor(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(editor) = &self.step_editor {
            match steps::step_script(
                &*self.context.services.admin_tools,
                editor,
                &self.editor_values,
                &self.flow,
            ) {
                Ok(sql) => {
                    let message = crate::localization::format(
                        "explorer.sql_agent.step_editor.scripted",
                        &[("job", &editor.job.name)],
                    );
                    self.emit_script(sql, message, cx);
                }
                Err(message) => cx.emit(ToolDialogEvent::Status {
                    level: crate::app::StatusLevel::Warning,
                    message,
                }),
            }
            return;
        }
        let Some(editor) = self.editor.as_ref() else {
            return;
        };
        match editor_script(
            &*self.context.services.admin_tools,
            editor,
            &self.editor_values,
            self.editor_enabled,
            &self.flow,
        ) {
            Ok(sql) => {
                let title = editor.title();
                cx.emit(ToolDialogEvent::ScriptToEditor { sql });
                cx.emit(ToolDialogEvent::Status {
                    level: crate::app::StatusLevel::Info,
                    message: crate::localization::format(
                        "explorer.sql_agent.editor_scripted",
                        &[("title", &title)],
                    ),
                });
                cx.emit(ToolDialogEvent::Close);
            }
            Err(message) => cx.emit(ToolDialogEvent::Status {
                level: crate::app::StatusLevel::Warning,
                message,
            }),
        }
    }

    fn render_editor(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let admin = &*self.context.services.admin_tools;
        // Each field's place in `editor_inputs`, with its label.
        let numbered = |labels: &[&'static str]| -> Vec<(usize, &'static str)> {
            labels.iter().copied().enumerate().collect()
        };
        let (title, fields, has_flow, preview): (String, Vec<(usize, &str)>, bool, _) =
            if let Some(editor) = &self.step_editor {
                let title = match editor.step_id {
                    Some(step) => crate::localization::format(
                        "explorer.sql_agent.step_editor.edit_title",
                        &[("step", &step.to_string()), ("job", &editor.job.name)],
                    ),
                    None => crate::localization::format(
                        "explorer.sql_agent.step_editor.add_title",
                        &[("job", &editor.job.name)],
                    ),
                };
                (
                    title,
                    // An existing step keeps its place.
                    STEP_FIELDS
                        .into_iter()
                        .filter(|(index, _)| editor.step_id.is_none() || *index != STEP_POSITION)
                        .collect(),
                    true,
                    steps::step_script(admin, editor, &self.editor_values, &self.flow),
                )
            } else if let Some(editor) = &self.editor {
                (
                    editor.title(),
                    match editor.tab {
                        AgentTab::Jobs if editor.mode == EditorMode::Edit => {
                            JOB_FIELDS[..JOB_ONLY_FIELDS].to_vec()
                        }
                        AgentTab::Jobs => JOB_FIELDS.to_vec(),
                        AgentTab::Schedules => numbered(&SCHEDULE_FIELDS),
                        AgentTab::Alerts => numbered(&ALERT_FIELDS),
                        AgentTab::Operators => numbered(&OPERATOR_FIELDS),
                        AgentTab::History => Vec::new(),
                    },
                    editor.tab == AgentTab::Jobs && editor.mode == EditorMode::Create,
                    editor_script(
                        admin,
                        editor,
                        &self.editor_values,
                        self.editor_enabled,
                        &self.flow,
                    ),
                )
            } else {
                return div().into_any_element();
            };
        let mut form = div()
            .id("agent-editor-form")
            .size_full()
            .overflow_scroll()
            .p(px(s(10.0)))
            .flex()
            .flex_col()
            .gap(px(s(7.0)))
            .child(
                div()
                    .text_color(Theme::text())
                    .text_size(px(Theme::font_size_ratio(1.02)))
                    .child(title),
            );
        for (index, label) in fields {
            form = form.child(
                div()
                    .flex()
                    .flex_row()
                    .map(|row| match index {
                        7 => row.items_start(),
                        _ => row.items_center(),
                    })
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .w(px(s(165.0)))
                            .flex_shrink_0()
                            .when(index == 7, |label| label.pt(px(s(6.0))))
                            .text_color(Theme::text_dim())
                            .text_size(px(Theme::font_size_ratio(0.84)))
                            .child(crate::localization::text(label)),
                    )
                    .child(
                        div()
                            .flex_1()
                            // The command is code.
                            .when(index == 7, |element| {
                                element.font_family(Theme::editor_font_family())
                            })
                            .child(self.editor_inputs[index].element()),
                    ),
            );
        }
        if has_flow {
            for (which, label) in FLOW_FIELDS.iter().enumerate() {
                form = form.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(s(8.0)))
                        .child(
                            div()
                                .w(px(s(165.0)))
                                .flex_shrink_0()
                                .text_color(Theme::text_dim())
                                .text_size(px(Theme::font_size_ratio(0.84)))
                                .child(crate::localization::text(label)),
                        )
                        .child(
                            div()
                                .w(px(s(260.0)))
                                .child(Select::new(&self.flow_selects[which]).w_full()),
                        )
                        .when(self.flow.choice[which] == FLOW_GO_TO_STEP, |row| {
                            row.child(div().w(px(s(90.0))).child(
                                gpui_component::input::Input::new(&self.flow_step_inputs[which]),
                            ))
                        }),
                );
            }
        }
        let hints = match (&self.step_editor, has_flow) {
            (Some(editor), _) => editor.flow_hints(&self.editor_values, &self.flow),
            (None, true) if self.flow.choice.contains(&0) => vec![crate::localization::text(
                "explorer.sql_agent.flow_hint.last",
            )],
            _ => Vec::new(),
        };
        let form = form.children(hints.into_iter().map(|hint| {
            div()
                .pl(px(s(173.0)))
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size_ratio(0.84)))
                .whitespace_normal()
                .child(hint)
        }));
        let this = cx.entity().downgrade();
        let enabled_box = self.step_editor.is_none().then(|| {
            div().pl(px(s(173.0))).child(
                Checkbox::new("agent-editor-enabled")
                    .checked(self.editor_enabled)
                    .label(crate::localization::text(
                        "explorer.sql_agent.enabled_checkbox",
                    ))
                    .on_click(move |checked: &bool, _window, app| {
                        if let Some(this) = this.upgrade() {
                            this.update(app, |this, cx| {
                                this.editor_enabled = *checked;
                                cx.notify();
                            });
                        }
                    }),
            )
        });
        form.children(enabled_box)
            .child(
                div()
                    .mt(px(s(4.0)))
                    .p(px(s(8.0)))
                    .min_h(px(s(72.0)))
                    .bg(Theme::sidebar_bg())
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .font_family(Theme::editor_font_family())
                    .whitespace_normal()
                    .child(match preview {
                        Ok(sql) => div().text_color(Theme::kind_string()).child(sql),
                        Err(reason) => div().text_color(Theme::warning()).child(reason),
                    }),
            )
            .into_any_element()
    }

    /// Script a job action into an editor tab (script-first — nothing runs
    /// from the pane) and close so the user lands on the reviewed SQL.
    fn script_job(&mut self, action: JobScriptAction, cx: &mut gpui::Context<Self>) {
        match self.selected_job_row(cx).map(JobRef::new) {
            Some(job) => {
                cx.emit(ToolDialogEvent::ScriptToEditor {
                    sql: action.sql_for(&*self.context.services.admin_tools, &job),
                });
                cx.emit(ToolDialogEvent::Status {
                    level: crate::app::StatusLevel::Info,
                    message: crate::localization::format(
                        "explorer.sql_agent.job_action_scripted",
                        &[("action", &action.label()), ("name", &job.name)],
                    ),
                });
                cx.emit(ToolDialogEvent::Close);
            }
            None => cx.emit(ToolDialogEvent::Status {
                level: crate::app::StatusLevel::Info,
                message: crate::localization::text("explorer.sql_agent.select_job"),
            }),
        }
    }

    /// Script deletion of the selected row into an editor tab. Same
    /// script-first contract as job control: the pane never deletes anything
    /// itself.
    fn script_delete(&mut self, cx: &mut gpui::Context<Self>) {
        let Some(row) = self.selected_data_row(cx) else {
            cx.emit(ToolDialogEvent::Status {
                level: crate::app::StatusLevel::Info,
                message: crate::localization::format(
                    "explorer.sql_agent.select_row",
                    &[("tab", &self.tab.label().to_lowercase())],
                ),
            });
            return;
        };
        match delete_script(&*self.context.services.admin_tools, self.tab, &row) {
            Ok(sql) => {
                cx.emit(ToolDialogEvent::ScriptToEditor { sql });
                cx.emit(ToolDialogEvent::Status {
                    level: crate::app::StatusLevel::Info,
                    message: crate::localization::text("explorer.sql_agent.deletion_scripted"),
                });
                cx.emit(ToolDialogEvent::Close);
            }
            Err(message) => cx.emit(ToolDialogEvent::Status {
                level: crate::app::StatusLevel::Warning,
                message,
            }),
        }
    }

    fn close(&mut self, cx: &mut gpui::Context<Self>) {
        cx.emit(ToolDialogEvent::Close);
    }

    fn editing(&self) -> bool {
        self.editor.is_some() || self.step_editor.is_some()
    }

    /// The row above the grid: what the view is about and the ways in and
    /// out of a job.
    fn render_view_bar(&self, cx: &mut gpui::Context<Self>) -> Option<gpui::AnyElement> {
        let s = Theme::scaled;
        let bar = div()
            .flex()
            .flex_row()
            .items_center()
            .flex_wrap()
            .gap(px(s(8.0)))
            .px(px(s(10.0)))
            .py(px(s(6.0)))
            .text_size(px(Theme::font_size_ratio(0.87)));
        let bar =
            match (self.tab, self.job_view, &self.job) {
                (AgentTab::Jobs, JobView::List, _) => {
                    let none = self.selected_job_row(cx).is_none();
                    bar.child(
                        Button::new("agent-job-steps")
                            .small()
                            .label(crate::localization::text(
                                "explorer.sql_agent.jobs_view.steps_button",
                            ))
                            .disabled(none)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.open_job_view(JobView::Steps, cx)
                            })),
                    )
                    .child(
                        Button::new("agent-job-history")
                            .small()
                            .label(crate::localization::text(
                                "explorer.sql_agent.jobs_view.history_button",
                            ))
                            .disabled(none)
                            .on_click(
                                cx.listener(|this, _, _window, cx| this.open_job_history(cx)),
                            ),
                    )
                    .child(
                        Button::new("agent-job-schedules")
                            .small()
                            .label(crate::localization::text(
                                "explorer.sql_agent.jobs_view.schedules_button",
                            ))
                            .disabled(none)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.open_job_view(JobView::Schedules, cx)
                            })),
                    )
                    .when(self.agent_running == Some(false), |bar| {
                        bar.child(div().text_color(Theme::warning()).child(
                            crate::localization::text("explorer.sql_agent.jobs_view.agent_stopped"),
                        ))
                    })
                }
                (AgentTab::Jobs, view, Some(job)) => {
                    let heading = if view == JobView::Steps {
                        crate::localization::format(
                            "explorer.sql_agent.steps_view.heading",
                            &[
                                ("job", &job.name),
                                ("start_step", &job.start_step_id.to_string()),
                            ],
                        )
                    } else {
                        crate::localization::format(
                            "explorer.sql_agent.schedules_view.heading",
                            &[("job", &job.name)],
                        )
                    };
                    bar.child(
                        Button::new("agent-back-to-jobs")
                            .small()
                            .label(crate::localization::text(
                                "explorer.sql_agent.jobs_view.back_button",
                            ))
                            .on_click(cx.listener(|this, _, _window, cx| this.back_to_jobs(cx))),
                    )
                    .child(div().text_color(Theme::text()).child(heading))
                }
                (AgentTab::History, _, _) => {
                    let scope = match &self.history_job {
                        Some(job) => crate::localization::format(
                            "explorer.sql_agent.history_view.one_job",
                            &[("job", &job.name)],
                        ),
                        None => {
                            crate::localization::text("explorer.sql_agent.history_view.all_jobs")
                        }
                    };
                    bar.child(div().text_color(Theme::text()).child(scope))
                        .when(self.history_job.is_some(), |bar| {
                            bar.child(
                                Button::new("agent-history-all-jobs")
                                    .small()
                                    .label(crate::localization::text(
                                        "explorer.sql_agent.history_view.show_all_button",
                                    ))
                                    .on_click(cx.listener(|this, _, _window, cx| {
                                        this.history_job = None;
                                        this.reload(cx);
                                    })),
                            )
                        })
                        .child(div().text_color(Theme::text_dim()).child(
                            crate::localization::text(
                                "explorer.sql_agent.history_view.filter_label",
                            ),
                        ))
                        .child(
                            div()
                                .w(px(s(180.0)))
                                .child(Select::new(&self.history_select).small().w_full()),
                        )
                }
                _ => return None,
            };
        Some(bar.into_any_element())
    }

    /// The whole message or command of the selected row, under the grid.
    fn render_detail(&self, cx: &mut gpui::Context<Self>) -> Option<gpui::AnyElement> {
        let s = Theme::scaled;
        let empty = match &self.loaded {
            Loaded::History(history) if !history.is_empty() => {
                crate::localization::text("explorer.sql_agent.history_view.select_row")
            }
            Loaded::Steps(steps) if !steps.is_empty() => {
                crate::localization::text("explorer.sql_agent.steps_view.select_row")
            }
            _ => return None,
        };
        let panel = div()
            .h(px(s(160.0)))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_t_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size_ratio(0.84)));
        let Some((heading, body)) = self.selected_text(cx) else {
            return Some(
                panel
                    .child(
                        div()
                            .p(px(s(10.0)))
                            .text_color(Theme::text_dim())
                            .child(empty),
                    )
                    .into_any_element(),
            );
        };
        let body = body.replace("\r\n", "\n").replace('\r', "\n");
        let shown: String = body.chars().take(DETAIL_CHARS).collect();
        let cut = shown.len() < body.len();
        Some(
            panel
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(s(8.0)))
                        .px(px(s(10.0)))
                        .py(px(s(4.0)))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .truncate()
                                .text_color(Theme::text_dim())
                                .child(heading),
                        )
                        .child(
                            Button::new("agent-copy-detail")
                                .xsmall()
                                .label(crate::localization::text(
                                    "explorer.sql_agent.copy_detail_button",
                                ))
                                .on_click(cx.listener(|this, _, _window, cx| {
                                    if let Some((_, body)) = this.selected_text(cx) {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            body,
                                        ));
                                    }
                                })),
                        ),
                )
                .child(
                    div()
                        .id("agent-detail-text")
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_y_scroll()
                        .px(px(s(10.0)))
                        .pb(px(s(8.0)))
                        .text_color(Theme::text())
                        .when(self.tab == AgentTab::Jobs, |command| {
                            command.font_family(Theme::editor_font_family())
                        })
                        .whitespace_normal()
                        .child(shown)
                        .when(cut, |text| {
                            text.child(div().text_color(Theme::text_dim()).child(
                                crate::localization::format(
                                    "explorer.sql_agent.detail_cut",
                                    &[("count", &crate::localization::count(DETAIL_CHARS))],
                                ),
                            ))
                        }),
                )
                .into_any_element(),
        )
    }

    /// Why the grid is empty, for the view that is shown.
    fn empty_text(&self) -> String {
        match (self.tab, self.job_view) {
            (AgentTab::Jobs, JobView::Steps) => {
                crate::localization::text("explorer.sql_agent.steps_view.empty")
            }
            (AgentTab::Jobs, JobView::Schedules) => {
                crate::localization::text("explorer.sql_agent.schedules_view.empty")
            }
            (AgentTab::History, _)
                if self.history_job.is_some() || self.history_result.is_some() =>
            {
                crate::localization::text("explorer.sql_agent.history_view.empty_filtered")
            }
            (AgentTab::History, _) => {
                crate::localization::text("explorer.sql_agent.history_view.empty")
            }
            _ => crate::localization::text("explorer.sql_agent.no_rows"),
        }
    }

    /// Things the reader should know about the rows: that some are missing,
    /// or that the login sees only part of the server.
    fn notes(&self) -> Vec<String> {
        let mut notes = Vec::new();
        if self.capped {
            notes.push(if self.tab == AgentTab::History {
                crate::localization::format(
                    "explorer.sql_agent.history_view.capped",
                    &[("count", &crate::localization::count(HISTORY_ROW_CAP))],
                )
            } else {
                crate::localization::format(
                    "explorer.sql_agent.list_capped",
                    &[("count", &crate::localization::count(LIST_ROW_CAP))],
                )
            });
        }
        if self.through_procedures {
            notes.push(crate::localization::text("explorer.sql_agent.role_view"));
        }
        notes
    }

    fn render_step_buttons(&self, cx: &mut gpui::Context<Self>) -> Vec<gpui::AnyElement> {
        let none = self.selected_step(cx).is_none();
        vec![
            Button::new("agent-step-add")
                .label(crate::localization::text(
                    "explorer.sql_agent.steps_view.add_button",
                ))
                .disabled(!matches!(self.loaded, Loaded::Steps(_)))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_step_editor(EditorMode::Create, window, cx)
                }))
                .into_any_element(),
            Button::new("agent-step-edit")
                .label(crate::localization::text(
                    "explorer.sql_agent.steps_view.edit_button",
                ))
                .disabled(none)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_step_editor(EditorMode::Edit, window, cx)
                }))
                .into_any_element(),
            Button::new("agent-step-delete")
                .label(crate::localization::text(
                    "explorer.sql_agent.steps_view.delete_button",
                ))
                .disabled(none)
                .on_click(cx.listener(|this, _, _window, cx| this.script_step_delete(cx)))
                .into_any_element(),
            Button::new("agent-step-start")
                .label(crate::localization::text(
                    "explorer.sql_agent.steps_view.start_button",
                ))
                .disabled(none)
                .on_click(cx.listener(|this, _, _window, cx| this.script_start_at_step(cx)))
                .into_any_element(),
        ]
    }

    fn render_schedule_button(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let selected = self.selected_job_schedule(cx);
        let label = if selected.is_some_and(|schedule| schedule.attached) {
            crate::localization::text("explorer.sql_agent.schedules_view.detach_button")
        } else {
            crate::localization::text("explorer.sql_agent.schedules_view.attach_button")
        };
        Button::new("agent-schedule-link")
            .label(label)
            .disabled(selected.is_none())
            .on_click(cx.listener(|this, _, _window, cx| this.script_schedule_link(cx)))
            .into_any_element()
    }
}

impl gpui::Focusable for SqlAgentPane {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SqlAgentPane {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        // A language switch rewrites the words baked into the grid.
        if self.grid_language != crate::localization::chrome_revision() {
            self.rebuild_grid(cx);
        }
        let active = self.tab;
        let available = self.capability == Capability::Available;

        let tabs = div()
            .flex()
            .flex_row()
            .gap(px(s(4.0)))
            .children(AgentTab::all().map(|tab| {
                let is_active = tab == active;
                div()
                    .px(px(s(10.0)))
                    .py(px(s(4.0)))
                    .rounded(px(s(6.0)))
                    .cursor_pointer()
                    .bg(if is_active {
                        Theme::selection()
                    } else {
                        gpui::transparent_black()
                    })
                    .text_color(if is_active {
                        Theme::text()
                    } else {
                        Theme::text_dim()
                    })
                    .child(tab.label())
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.switch_tab(tab, cx)),
                    )
            }));

        let content: gpui::AnyElement = if self.editing() {
            self.render_editor(cx)
        } else {
            match &self.capability {
                Capability::Checking => div()
                    .p(px(s(12.0)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("explorer.sql_agent.checking"))
                    .into_any_element(),
                Capability::Unavailable(reason) => div()
                    .p(px(s(12.0)))
                    .text_color(Theme::text())
                    .text_size(px(Theme::font_size_ratio(0.87)))
                    .whitespace_normal()
                    .child(reason.clone())
                    .into_any_element(),
                Capability::Available => {
                    let rows = if let Some(err) = &self.error {
                        div()
                            .p(px(s(12.0)))
                            .text_color(Theme::error())
                            .text_size(px(Theme::font_size_ratio(0.87)))
                            .whitespace_normal()
                            .child(crate::localization::format(
                                "explorer.sql_agent.load_failed",
                                &[("tab", &self.tab.label()), ("error", err)],
                            ))
                            .into_any_element()
                    } else if let Some(grid) = &self.grid {
                        div().size_full().child(grid.clone()).into_any_element()
                    } else if self.loading {
                        div()
                            .p(px(s(12.0)))
                            .text_color(Theme::text_dim())
                            .child(crate::localization::text("explorer.sql_agent.loading"))
                            .into_any_element()
                    } else {
                        div()
                            .p(px(s(12.0)))
                            .text_color(Theme::text_dim())
                            .child(self.empty_text())
                            .into_any_element()
                    };
                    div()
                        .size_full()
                        .flex()
                        .flex_col()
                        .children(self.render_view_bar(cx))
                        .child(div().flex_1().min_h(px(0.0)).child(rows))
                        .children(self.render_detail(cx))
                        .into_any_element()
                }
            }
        };

        // Footer actions are phase-dependent: the list phase offers
        // create/edit/script-delete (plus Jobs-tab script-first job control),
        // the inline editor phase offers cancel + the scripting action.
        let mut buttons: Vec<gpui::AnyElement> = Vec::new();
        if self.editing() {
            buttons.push(
                Button::new("agent-cancel-editor")
                    .label(crate::localization::text(
                        "explorer.sql_agent.cancel_editor_button",
                    ))
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.editor = None;
                        this.step_editor = None;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
            buttons.push(
                Button::new("agent-script-editor")
                    .label(crate::localization::text(
                        "explorer.sql_agent.open_reviewed_sql_button",
                    ))
                    .on_click(cx.listener(|this, _, _window, cx| this.script_editor(cx)))
                    .into_any_element(),
            );
        } else if available && self.job_view == JobView::Steps {
            buttons = self.render_step_buttons(cx);
        } else if available && self.job_view == JobView::Schedules {
            buttons.push(self.render_schedule_button(cx));
        } else if available {
            if matches!(
                self.tab,
                AgentTab::Jobs | AgentTab::Schedules | AgentTab::Alerts | AgentTab::Operators
            ) {
                buttons.push(
                    Button::new("agent-create")
                        .label(crate::localization::text(
                            "explorer.sql_agent.create_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_editor(EditorMode::Create, window, cx)
                        }))
                        .into_any_element(),
                );
                buttons.push(
                    Button::new("agent-edit")
                        .label(crate::localization::text(
                            "explorer.sql_agent.edit_selected_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_editor(EditorMode::Edit, window, cx)
                        }))
                        .into_any_element(),
                );
                buttons.push(
                    Button::new("agent-script-delete")
                        .label(crate::localization::text(
                            "explorer.sql_agent.script_delete_button",
                        ))
                        .disabled(self.selected_data_row(cx).is_none())
                        .on_click(cx.listener(|this, _, _window, cx| this.script_delete(cx)))
                        .into_any_element(),
                );
            }
            if self.tab == AgentTab::Jobs {
                // Script-first job control: visible on the Jobs tab, enabled
                // once a row is selected.
                let job = self.selected_job(cx);
                let enabled_flag = job.as_ref().map(|(_, e)| *e);
                let has_selection = job.is_some();
                for action in [
                    JobScriptAction::Start,
                    JobScriptAction::Stop,
                    // Offer the toggle that applies to the selected job's
                    // current state.
                    if enabled_flag == Some(true) {
                        JobScriptAction::Disable
                    } else {
                        JobScriptAction::Enable
                    },
                ] {
                    buttons.push(
                        Button::new(action.label())
                            .label(action.label())
                            .disabled(!has_selection)
                            .on_click(cx.listener(move |this, _, _window, cx| {
                                this.script_job(action, cx);
                            }))
                            .into_any_element(),
                    );
                }
            }
        }

        let focus_handle = self.focus_handle.clone();
        let dirty = self.editing() && self.editor_fields() != self.editor_filled;
        self.frame.set_dirty(dirty);
        let mut dialog = Dialog::new("sql-agent-pane", |this: &mut Self| &mut this.frame)
            .title(crate::localization::format(
                "explorer.sql_agent.title",
                &[("connection", &self.context.profile.name)],
            ))
            .easy_close(true)
            .key_context("SqlAgentPane")
            .track_focus(&focus_handle)
            .on_close(|this, _window, cx| this.close(cx))
            .bare_body()
            .child(div().px(px(s(14.0))).pt(px(s(10.0))).child(tabs))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .mx(px(s(14.0)))
                    .mt(px(s(8.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(6.0)))
                    .child(content),
            )
            .children_body(self.notes().into_iter().map(|note| {
                div()
                    .px(px(s(14.0)))
                    .pt(px(s(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::warning())
                    .whitespace_normal()
                    .child(note)
            }))
            .child(
                div()
                    .px(px(s(14.0)))
                    .py(px(s(8.0)))
                    .text_size(px(Theme::font_size_ratio(0.74)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "explorer.sql_agent.footer",
                        &[("count", &self.row_count().to_string())],
                    )),
            )
            .leading_button(
                Button::new("agent-refresh")
                    .label(crate::localization::text(
                        "explorer.sql_agent.refresh_button",
                    ))
                    .disabled(self.loading || !available || self.editing())
                    .on_click(cx.listener(|this, _, _window, cx| this.load_tab(cx))),
            );
        for button in buttons {
            dialog = dialog.button(button);
        }
        dialog.build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::DefaultAdminToolsService;

    #[test]
    fn every_tab_has_a_query_against_msdb() {
        let admin = DefaultAdminToolsService;
        for tab in AgentTab::all() {
            let sql = tab.query(&admin);
            assert!(
                sql.contains("msdb.dbo."),
                "{} query does not target msdb: {sql}",
                tab.label()
            );
        }
    }

    #[test]
    fn capability_probe_checks_sysjobs() {
        let admin = DefaultAdminToolsService;
        assert!(admin.agent_capability_query().contains("msdb.dbo.sysjobs"));
    }

    fn job_ref(id: &str, name: &str) -> JobRef {
        JobRef {
            id: id.into(),
            name: name.into(),
            start_step_id: 1,
        }
    }

    #[test]
    fn job_script_actions_are_guarded_and_escaped() {
        let admin = DefaultAdminToolsService;
        let sql = JobScriptAction::Start.sql_for(&admin, &job_ref("7f", "Nightly\nETL"));
        assert!(sql.starts_with("-- Review, then run."), "{sql}");
        assert!(sql.contains("sp_start_job @job_id = N'7f';"), "{sql}");
        assert!(!sql.contains("\nETL"), "{sql}");
        let sql = JobScriptAction::Stop.sql_for(&admin, &job_ref("", "O'Brien Job"));
        assert!(sql.contains("N'O''Brien Job'"), "{sql}");
        let sql = JobScriptAction::Enable.sql_for(&admin, &job_ref("7f", "J"));
        assert!(
            sql.contains("sp_update_job @job_id = N'7f', @enabled = 1;"),
            "{sql}"
        );
        let sql = JobScriptAction::Disable.sql_for(&admin, &job_ref("7f", "J"));
        assert!(sql.contains("@enabled = 0;"), "{sql}");
    }

    #[test]
    fn job_from_row_reads_name_and_enabled_variants() {
        let row = vec![
            CellValue::String("id".into()),
            CellValue::String("Nightly ETL".into()),
            CellValue::Bool(true),
        ];
        assert_eq!(job_from_row(&row), Some(("Nightly ETL".into(), true)));
        let row = vec![
            CellValue::String("id".into()),
            CellValue::String("J".into()),
            CellValue::I64(0),
        ];
        assert_eq!(job_from_row(&row), Some(("J".into(), false)));
        // No name → no action target.
        let row = vec![CellValue::Null, CellValue::Null];
        assert_eq!(job_from_row(&row), None);
    }

    #[test]
    fn operator_editor_scripts_create_and_edit() {
        let admin = DefaultAdminToolsService;
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        values[0] = "On-call DBA".into();
        values[1] = "oncall@example.com".into();
        let editor = AgentEditor {
            tab: AgentTab::Operators,
            mode: EditorMode::Create,
            original_name: None,
            record_id: None,
            job: None,
            used_by: 0,
        };
        let sql = editor_script(&admin, &editor, &values, true, &JobFlowFields::default()).unwrap();
        assert!(
            sql.contains("sp_add_operator @name = N'On-call DBA'"),
            "{sql}"
        );
        assert!(
            sql.contains("@email_address = N'oncall@example.com'"),
            "{sql}"
        );

        let editor = AgentEditor {
            tab: AgentTab::Operators,
            mode: EditorMode::Edit,
            original_name: Some("Old Name".into()),
            record_id: Some(3),
            job: None,
            used_by: 0,
        };
        let sql =
            editor_script(&admin, &editor, &values, false, &JobFlowFields::default()).unwrap();
        assert!(
            sql.contains("sp_update_operator @name = N'Old Name'"),
            "{sql}"
        );
        assert!(sql.contains("@enabled = 0"), "{sql}");

        values[0] = String::new();
        assert!(editor_script(&admin, &editor, &values, true, &JobFlowFields::default()).is_err());
    }

    #[test]
    fn alert_editor_appends_operator_notification_when_named() {
        let admin = DefaultAdminToolsService;
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        values[0] = "deadlocks".into();
        values[1] = "1205".into();
        values[2] = "0".into();
        values[3] = "60".into();
        values[4] = "On-call DBA".into();
        let editor = AgentEditor {
            tab: AgentTab::Alerts,
            mode: EditorMode::Create,
            original_name: None,
            record_id: None,
            job: None,
            used_by: 0,
        };
        let sql = editor_script(&admin, &editor, &values, true, &JobFlowFields::default()).unwrap();
        assert!(sql.contains("sp_add_alert"), "{sql}");
        assert!(
            sql.contains(
                "sp_add_notification @alert_name = N'deadlocks', @operator_name = N'On-call DBA'"
            ),
            "{sql}"
        );

        values[4] = String::new();
        let sql = editor_script(&admin, &editor, &values, true, &JobFlowFields::default()).unwrap();
        assert!(!sql.contains("sp_add_notification"), "{sql}");
    }

    #[test]
    fn delete_scripts_cover_every_editable_tab() {
        let admin = DefaultAdminToolsService;
        let job_row = vec![
            CellValue::String("id".into()),
            CellValue::String("Nightly ETL".into()),
            CellValue::Bool(true),
        ];
        let sql = delete_script(&admin, AgentTab::Jobs, &job_row).unwrap();
        assert!(sql.starts_with("-- Review before running"), "{sql}");
        assert!(
            sql.contains("sp_delete_job @job_id = N'id', @delete_history = 1;"),
            "{sql}"
        );
        assert!(sql.contains("-- Job: \"Nightly ETL\""), "{sql}");

        let schedule_row = vec![CellValue::I64(7), CellValue::String("daily".into())];
        let sql = delete_script(&admin, AgentTab::Schedules, &schedule_row).unwrap();
        assert!(sql.contains("sp_delete_schedule @schedule_id = 7"), "{sql}");

        let alert_row = vec![CellValue::I64(1), CellValue::String("deadlocks".into())];
        let sql = delete_script(&admin, AgentTab::Alerts, &alert_row).unwrap();
        assert!(
            sql.contains("sp_delete_alert @name = N'deadlocks'"),
            "{sql}"
        );

        let operator_row = vec![CellValue::I64(2), CellValue::String("On-call DBA".into())];
        let sql = delete_script(&admin, AgentTab::Operators, &operator_row).unwrap();
        assert!(
            sql.contains("sp_delete_operator @name = N'On-call DBA'"),
            "{sql}"
        );

        assert!(delete_script(&admin, AgentTab::History, &job_row).is_err());
        assert!(delete_script(&admin, AgentTab::Alerts, &[CellValue::Null]).is_err());
    }

    #[test]
    fn job_editor_scripts_create_edit_and_optional_steps() {
        let admin = DefaultAdminToolsService;
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        values[0] = "Nightly O'Brien".into();
        values[1] = "Load warehouse".into();
        values[4] = "Load".into();
        values[5] = "TSQL".into();
        values[6] = "Warehouse".into();
        values[7] = "EXEC dbo.LoadWarehouse".into();
        let create = editor_script(
            &admin,
            &AgentEditor {
                tab: AgentTab::Jobs,
                mode: EditorMode::Create,
                original_name: None,
                record_id: None,
                job: None,
                used_by: 0,
            },
            &values,
            true,
            &JobFlowFields::default(),
        )
        .unwrap();
        assert!(create.starts_with("-- Review this SQL Agent change"));
        assert!(create.contains("sp_add_job"));
        assert!(create.contains("sp_add_jobstep"));
        assert!(create.contains("sp_add_jobserver"));
        assert!(create.contains("ROLLBACK TRANSACTION"), "{create}");

        // Renaming and everything else goes by the job's id, and steps are
        // left to the Steps view.
        values[2] = "sa".into();
        let edit = AgentEditor {
            tab: AgentTab::Jobs,
            mode: EditorMode::Edit,
            original_name: Some("Old Job".into()),
            record_id: None,
            job: Some((job_ref("7f", "Old Job"), "sa".into())),
            used_by: 0,
        };
        let sql = editor_script(&admin, &edit, &values, false, &JobFlowFields::default()).unwrap();
        assert!(
            sql.contains("sp_update_job @job_id = N'7f', @new_name = N'Nightly O''Brien'"),
            "{sql}"
        );
        assert!(!sql.contains("jobstep"), "{sql}");
        assert!(!sql.contains("@owner_login_name"), "{sql}");
        values[2] = "etl".into();
        let sql = editor_script(&admin, &edit, &values, false, &JobFlowFields::default()).unwrap();
        assert!(sql.contains("@owner_login_name = N'etl'"), "{sql}");
    }

    #[test]
    fn job_editor_scripts_step_flow_and_checks_go_to_targets() {
        let admin = DefaultAdminToolsService;
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        values[0] = "Nightly".into();
        values[4] = "Load".into();
        values[5] = "TSQL".into();
        values[7] = "EXEC dbo.Load".into();
        let create = AgentEditor {
            tab: AgentTab::Jobs,
            mode: EditorMode::Create,
            original_name: None,
            record_id: None,
            job: None,
            used_by: 0,
        };
        let mut flow = JobFlowFields {
            choice: [FLOW_GO_TO_STEP, 3],
            step: ["two".into(), String::new()],
        };
        assert!(editor_script(&admin, &create, &values, true, &flow).is_err());
        // A new job's only step is step 1, and a step cannot go to itself.
        flow.step[0] = "1".into();
        assert!(editor_script(&admin, &create, &values, true, &flow).is_err());
        flow.choice = [1, FLOW_GO_TO_STEP];
        flow.step[1] = "3".into();
        let sql = editor_script(&admin, &create, &values, true, &flow).unwrap();
        assert!(
            sql.contains("@on_success_action = 3, @on_fail_action = 4, @on_fail_step_id = 3;"),
            "{sql}"
        );

        // A flow choice needs a step to apply to.
        values[4].clear();
        values[7].clear();
        assert!(editor_script(&admin, &create, &values, true, &flow).is_err());
    }

    #[test]
    fn schedule_editor_validates_time_and_scripts_attach() {
        let admin = DefaultAdminToolsService;
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        values[0] = "Weekdays".into();
        values[1] = "8".into();
        values[2] = "62".into();
        values[3] = "2".into();
        values[5] = "023000".into();
        values[6] = "Nightly".into();
        let script = editor_script(
            &admin,
            &AgentEditor {
                tab: AgentTab::Schedules,
                mode: EditorMode::Edit,
                original_name: Some("Old".into()),
                record_id: Some(7),
                job: None,
                used_by: 3,
            },
            &values,
            true,
            &JobFlowFields::default(),
        )
        .unwrap();
        assert!(script.contains("sp_update_schedule @schedule_id = 7"));
        assert!(script.contains("@freq_recurrence_factor = 2"), "{script}");
        assert!(script.contains("-- 3 jobs use this schedule"), "{script}");
        assert!(script.contains("sp_attach_schedule @job_name = N'Nightly', @schedule_id = 7"));
        assert!(script.contains("ROLLBACK TRANSACTION"), "{script}");
        values[5] = "256199".into();
        assert!(
            editor_script(
                &admin,
                &AgentEditor {
                    tab: AgentTab::Schedules,
                    mode: EditorMode::Create,
                    original_name: None,
                    record_id: None,
                    job: None,
                    used_by: 0,
                },
                &values,
                true,
                &JobFlowFields::default(),
            )
            .unwrap_err()
            .contains("HHMMSS")
        );
    }

    #[test]
    fn names_msdb_would_cut_off_are_refused() {
        let admin = sqlly_services::DefaultAdminToolsService;
        let none = JobFlowFields::default();
        let editor = |tab| AgentEditor {
            tab,
            mode: EditorMode::Create,
            original_name: None,
            record_id: None,
            job: None,
            used_by: 0,
        };
        let mut job: [String; 8] = std::array::from_fn(|_| String::new());
        let mut schedule = job.clone();
        for (at, value) in ["", "4", "1", "1", "1", "20000"].into_iter().enumerate() {
            schedule[at] = value.into();
        }
        job[4] = "Step".into();
        job[7] = "SELECT 1".into();
        let too_long = crate::localization::text("explorer.sql_agent.name_too_long");
        for (tab, mut values) in [
            (AgentTab::Jobs, job.clone()),
            (AgentTab::Schedules, schedule),
        ] {
            values[0] = "n".repeat(128);
            assert!(editor_script(&admin, &editor(tab), &values, true, &none).is_ok());
            values[0].push('n');
            assert_eq!(
                editor_script(&admin, &editor(tab), &values, true, &none),
                Err(too_long.clone())
            );
        }
        job[0] = "Job".into();
        job[4] = "n".repeat(129);
        assert_eq!(
            editor_script(&admin, &editor(AgentTab::Jobs), &job, true, &none),
            Err(too_long)
        );
    }

    #[test]
    fn next_runs_use_the_servers_clock() {
        let columns = [
            "schedule_id",
            "name",
            "enabled",
            "freq_type",
            "freq_interval",
            "active_start_date",
            "active_end_date",
            "active_start_time",
            "freq_recurrence_factor",
            "freq_relative_interval",
            "job_count",
            "server_now",
        ];
        let row = |freq_type, factor| {
            vec![
                CellValue::I64(7),
                CellValue::String("s".into()),
                CellValue::I64(1),
                CellValue::I64(freq_type),
                CellValue::I64(127),
                CellValue::I64(20260101),
                CellValue::I64(99991231),
                CellValue::I64(20000),
                CellValue::I64(factor),
                CellValue::I64(0),
                CellValue::I64(1),
                CellValue::String("2001-02-03 01:00:00".into()),
            ]
        };
        let mut set = model::tests::set(&columns, vec![row(8, 1), row(8, 2)]);
        append_schedule_readability(&mut set);
        assert!(set.columns.iter().all(|column| column.name != "server_now"));
        assert_eq!(set.columns.len(), set.rows[0].len());
        assert_eq!(
            cell_string(set.rows[0].last()),
            "2001-02-03 02:00:00",
            "{:?}",
            set.rows[0]
        );
        // Which week it is depends on the start date.
        assert_eq!(set.rows[1].last(), Some(&CellValue::Null));
    }

    #[test]
    fn alert_editor_requires_one_condition_and_scripts_updates() {
        let admin = DefaultAdminToolsService;
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        values[0] = "Deadlocks".into();
        values[1] = "1205".into();
        values[2] = "0".into();
        values[3] = "60".into();
        let script = editor_script(
            &admin,
            &AgentEditor {
                tab: AgentTab::Alerts,
                mode: EditorMode::Edit,
                original_name: Some("Old alert".into()),
                record_id: Some(3),
                job: None,
                used_by: 0,
            },
            &values,
            true,
            &JobFlowFields::default(),
        )
        .unwrap();
        assert!(script.contains("sp_update_alert"));
        assert!(script.contains("@message_id = 1205"));
        values[2] = "16".into();
        assert!(
            editor_script(
                &admin,
                &AgentEditor {
                    tab: AgentTab::Alerts,
                    mode: EditorMode::Create,
                    original_name: None,
                    record_id: None,
                    job: None,
                    used_by: 0,
                },
                &values,
                true,
                &JobFlowFields::default(),
            )
            .is_err()
        );
    }

    #[test]
    fn capability_explains_why_there_is_no_agent() {
        let row = |available, edition| vec![CellValue::I64(available), CellValue::I64(edition)];
        assert_eq!(capability_from(Some(&row(1, 3))), Capability::Available);
        // Managed Instance has an Agent.
        assert_eq!(capability_from(Some(&row(1, 8))), Capability::Available);
        let reason = |row: Option<&Vec<CellValue>>| match capability_from(row) {
            Capability::Unavailable(reason) => reason,
            other => panic!("expected unavailable, got {other:?}"),
        };
        let express = reason(Some(&row(0, 4)));
        let azure = reason(Some(&row(0, 5)));
        let permission = reason(Some(&row(0, 3)));
        assert_ne!(express, azure);
        assert_ne!(permission, azure);
        assert_ne!(permission, express);
        assert_eq!(reason(None), azure);
    }

    #[test]
    fn history_filter_choices_match_their_labels() {
        assert_eq!(history_result_labels().len(), HISTORY_RESULTS.len());
        assert_eq!(HISTORY_RESULTS[0], None);
    }

    fn open_pane(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<SqlAgentPane>, &mut gpui::VisualTestContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context =
            crate::tool_dialog::unreachable_tool_context(sqlly_core::DatabaseType::SqlServer);
        let (view, cx) = cx.add_window_view(|window, cx| SqlAgentPane::new(context, window, cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        cx.run_until_parked();
        view.update(cx, |pane, _cx| {
            pane.capability = Capability::Available;
            pane.error = None;
        });
        (view, cx)
    }

    fn outcome(sets: Vec<ToolQuerySet>) -> AgentOutcome {
        AgentOutcome {
            sets,
            ..AgentOutcome::default()
        }
    }

    fn jobs_set() -> ToolQuerySet {
        model::tests::set(
            &["job_id", "name", "enabled", "is_running", "start_step_id"],
            ["Extract", "O'Brien"]
                .into_iter()
                .map(|name| {
                    vec![
                        CellValue::String(format!("id-{name}")),
                        CellValue::String(name.into()),
                        CellValue::I64(1),
                        CellValue::I64(1),
                        CellValue::I64(1),
                    ]
                })
                .collect(),
        )
    }

    fn steps_set(count: i64) -> ToolQuerySet {
        model::tests::set(
            &["step_id", "step_name", "command", "on_success_action"],
            (1..=count)
                .map(|id| {
                    vec![
                        CellValue::I64(id),
                        CellValue::String(format!("Step {id}")),
                        CellValue::String(format!("EXEC dbo.S{id}\nWITH RECOMPILE")),
                        CellValue::I64(3),
                    ]
                })
                .collect(),
        )
    }

    fn history_set(count: usize) -> ToolQuerySet {
        model::tests::set(
            &["job_name", "step_id", "run_status", "message"],
            (0..count)
                .map(|row| {
                    vec![
                        CellValue::String("Nightly".into()),
                        CellValue::I64(0),
                        CellValue::I64(0),
                        CellValue::String(format!("message {row}")),
                    ]
                })
                .collect(),
        )
    }

    /// Show `sets` as the answer to whatever the pane asked for last.
    fn show(
        pane: &mut SqlAgentPane,
        sets: Vec<ToolQuerySet>,
        cx: &mut gpui::Context<SqlAgentPane>,
    ) {
        let generation = pane.refresh_generation;
        pane.finish_load(generation, outcome(sets), cx);
    }

    fn select_row(pane: &SqlAgentPane, row: usize, cx: &mut gpui::Context<SqlAgentPane>) {
        let state = pane.grid.as_ref().expect("grid").read(cx).state.clone();
        state.update(cx, |state, cx| {
            state.selection = sqlly_datatable::Selection::Row(row);
            cx.notify();
        });
    }

    /// Put the pane in a view without sending its query.
    fn enter(pane: &mut SqlAgentPane, tab: AgentTab, view: JobView) {
        pane.refresh_generation += 1;
        pane.tab = tab;
        pane.job_view = view;
        pane.loading = true;
        pane.grid = None;
        pane.loaded = Loaded::Nothing;
        pane.job = (view != JobView::List).then(|| JobRef {
            id: "id-1".into(),
            name: "O'Brien".into(),
            start_step_id: 1,
        });
    }

    #[gpui::test]
    fn a_late_answer_does_not_replace_the_current_view(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        view.update(cx, |pane, cx| {
            enter(pane, AgentTab::Jobs, JobView::List);
            let stale = pane.refresh_generation;
            enter(pane, AgentTab::History, JobView::List);
            pane.finish_load(stale, outcome(vec![jobs_set()]), cx);
            assert!(pane.loading);
            assert_eq!(pane.loaded, Loaded::Nothing);
            pane.finish_service_check(stale, Some(1), cx);
            assert_eq!(pane.agent_running, None);
            show(pane, vec![history_set(3)], cx);
            assert!(!pane.loading);
            assert_eq!(pane.row_count(), 3);
        });
    }

    #[gpui::test]
    fn errors_and_empty_answers_leave_no_grid(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        view.update(cx, |pane, cx| {
            enter(pane, AgentTab::Jobs, JobView::List);
            show(pane, vec![jobs_set()], cx);
            assert!(pane.grid.is_some());
            let generation = pane.refresh_generation;
            let failed = AgentOutcome {
                error: Some("SELECT permission was denied".into()),
                ..AgentOutcome::default()
            };
            pane.finish_load(generation, failed, cx);
            assert_eq!(pane.error.as_deref(), Some("SELECT permission was denied"));
            assert!(pane.grid.is_none());
            assert_eq!(pane.row_count(), 0);
        });
        cx.run_until_parked();
        view.update(cx, |pane, cx| {
            let mut texts = std::collections::HashSet::new();
            for (tab, job_view) in [
                (AgentTab::Jobs, JobView::List),
                (AgentTab::Jobs, JobView::Steps),
                (AgentTab::Jobs, JobView::Schedules),
                (AgentTab::History, JobView::List),
            ] {
                enter(pane, tab, job_view);
                show(pane, vec![], cx);
                assert!(pane.error.is_none());
                assert!(pane.grid.is_none());
                texts.insert(pane.empty_text());
            }
            pane.history_result = Some(RunStatus::Failed);
            texts.insert(pane.empty_text());
            assert_eq!(texts.len(), 5);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn history_says_when_older_rows_are_left_out(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        view.update(cx, |pane, cx| {
            enter(pane, AgentTab::History, JobView::List);
            show(pane, vec![history_set(HISTORY_ROW_CAP)], cx);
            assert!(!pane.capped);
            assert!(pane.notes().is_empty());
            show(pane, vec![history_set(HISTORY_ROW_CAP + 1)], cx);
            assert!(pane.capped);
            assert_eq!(pane.row_count(), HISTORY_ROW_CAP);
            assert_eq!(pane.notes().len(), 1);

            assert_eq!(pane.selected_text(cx), None);
            select_row(pane, 2, cx);
            let (_, message) = pane.selected_text(cx).expect("message");
            assert_eq!(message, "message 2");
        });
        cx.run_until_parked();
        view.read_with(cx, |pane, cx| {
            let grid = pane.grid.as_ref().expect("grid");
            crate::tool_dialog::assert_grid_shows_rows(grid, 3, "SQL Agent history", cx);
        });
    }

    #[gpui::test]
    fn history_is_read_for_the_chosen_job_and_result(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        view.update(cx, |pane, cx| {
            enter(pane, AgentTab::Jobs, JobView::List);
            show(pane, vec![jobs_set()], cx);
            select_row(pane, 1, cx);
            pane.open_job_history(cx);
            pane.history_result = Some(RunStatus::Failed);
            assert_eq!(pane.tab, AgentTab::History);
            let read = pane.current_read();
            assert!(
                read.sql
                    .contains("h.job_id = N'id-O''Brien' AND h.run_status = 0"),
                "{}",
                read.sql
            );
            assert!(
                read.procedure
                    .is_some_and(|sql| sql.contains("@run_status = 0"))
            );
            // The tab itself always opens on every job, from here too.
            pane.switch_tab(AgentTab::History, cx);
            assert_eq!(pane.history_job, None);
            pane.switch_tab(AgentTab::Jobs, cx);
            pane.switch_tab(AgentTab::History, cx);
            assert_eq!(pane.history_job, None);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_job_opens_into_its_steps_and_back(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        view.update(cx, |pane, cx| {
            enter(pane, AgentTab::Jobs, JobView::List);
            show(pane, vec![jobs_set()], cx);
            // Nothing selected: stay on the list.
            pane.open_job_view(JobView::Steps, cx);
            assert_eq!(pane.job_view, JobView::List);
            select_row(pane, 1, cx);
            assert_eq!(pane.selected_job(cx), Some(("O'Brien".into(), true)));
            pane.open_job_view(JobView::Steps, cx);
            assert_eq!(pane.job_view, JobView::Steps);
            assert_eq!(
                pane.job.as_ref().map(|job| job.name.as_str()),
                Some("O'Brien")
            );
            assert!(pane.current_read().sql.contains("N'id-O''Brien'"));
            // A step row must never be taken for a job.
            show(pane, vec![steps_set(3)], cx);
            select_row(pane, 0, cx);
            assert_eq!(pane.selected_job(cx), None);
            assert_eq!(pane.selected_data_row(cx), None);
            pane.back_to_jobs(cx);
            assert_eq!(pane.job_view, JobView::List);
            assert_eq!(pane.job, None);
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn steps_script_and_close_without_running(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        let scripts = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = scripts.clone();
        let _subscription = cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &ToolDialogEvent, _| {
                if let ToolDialogEvent::ScriptToEditor { sql } = event {
                    seen.borrow_mut().push(sql.clone());
                }
            })
        });
        view.update_in(cx, |pane, window, cx| {
            enter(pane, AgentTab::Jobs, JobView::Steps);
            show(pane, vec![steps_set(3)], cx);
            // No row selected: the actions do nothing.
            pane.script_step_delete(cx);
            pane.script_start_at_step(cx);
            select_row(pane, 1, cx);
            pane.script_step_delete(cx);
            pane.script_start_at_step(cx);
            pane.open_step_editor(EditorMode::Edit, window, cx);
            assert_eq!(pane.editor_values[0], "Step 2");
            assert_eq!(pane.editor_values[7], "EXEC dbo.S2\nWITH RECOMPILE");
            assert_eq!(pane.flow.choice[0], 1);
        });
        cx.run_until_parked();
        view.update(cx, |pane, cx| pane.script_editor(cx));
        cx.run_until_parked();
        let scripts = scripts.borrow();
        assert_eq!(scripts.len(), 3, "{scripts:?}");
        assert!(scripts[0].contains("sp_delete_jobstep @job_id = N'id-1', @step_id = 2"));
        assert!(scripts[1].contains("@step_name = N'Step 2'"));
        assert!(scripts[2].contains("sp_update_jobstep @job_id = N'id-1', @step_id = 2"));
        assert!(scripts[2].contains("step_id = 2 AND step_name = N'Step 2'"));
        assert!(scripts[2].contains("N'EXEC dbo.S2\nWITH RECOMPILE'"));
    }

    /// Scripting back a command that arrived cut would destroy the step.
    #[gpui::test]
    fn a_cut_command_cannot_be_edited(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        view.update_in(cx, |pane, window, cx| {
            enter(pane, AgentTab::Jobs, JobView::Steps);
            let generation = pane.refresh_generation;
            let cut = AgentOutcome {
                sets: vec![steps_set(2)],
                cut_rows: std::collections::HashSet::from([0]),
                ..AgentOutcome::default()
            };
            pane.finish_load(generation, cut, cx);
            select_row(pane, 0, cx);
            pane.open_step_editor(EditorMode::Edit, window, cx);
            assert!(!pane.editing());
            select_row(pane, 1, cx);
            pane.open_step_editor(EditorMode::Edit, window, cx);
            assert!(pane.editing());
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn role_logins_and_a_stopped_agent_are_explained(cx: &mut gpui::TestAppContext) {
        let (view, cx) = open_pane(cx);
        view.update(cx, |pane, cx| {
            enter(pane, AgentTab::Jobs, JobView::List);
            let generation = pane.refresh_generation;
            let limited = AgentOutcome {
                sets: vec![jobs_set()],
                through_procedures: true,
                ..AgentOutcome::default()
            };
            pane.finish_load(generation, limited, cx);
            assert_eq!(pane.notes().len(), 1);
            let before = pane.grid.clone();
            pane.finish_service_check(generation, Some(1), cx);
            assert_eq!(pane.agent_running, Some(false));
            assert_ne!(pane.grid, before, "the running column must be rewritten");
            // No answer is not the same as stopped.
            pane.finish_service_check(generation, None, cx);
            assert_eq!(pane.agent_running, None);
        });
        cx.run_until_parked();
    }

    /// The pane's grid, drawn in the real pane, gets room for its rows (a
    /// grid in an auto-height wrapper paints zero pixels tall).
    #[gpui::test]
    fn sql_agent_grid_gets_room_to_paint_its_rows(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let context =
            crate::tool_dialog::unreachable_tool_context(sqlly_core::DatabaseType::SqlServer);
        let (view, cx) = cx.add_window_view(|window, cx| SqlAgentPane::new(context, window, cx));
        cx.simulate_resize(gpui::size(gpui::px(1440.0), gpui::px(900.0)));
        cx.run_until_parked();
        view.update(cx, |pane, cx| {
            pane.capability = Capability::Available;
            pane.error = None;
            pane.loading = false;
            pane.grid =
                crate::tool_dialog::build_result_grid(&crate::tool_dialog::sample_tool_set(20), cx);
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |pane, cx| {
            let grid = pane.grid.as_ref().expect("grid");
            crate::tool_dialog::assert_grid_shows_rows(grid, 3, "SQL Agent", cx);
        });
    }
}

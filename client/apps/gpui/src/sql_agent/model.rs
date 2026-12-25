//! What the SQL Agent pane shows, decoded from msdb rows. Columns are looked
//! up by name, because the same view is filled either from msdb's tables or,
//! for a login that only holds a SQLAgent role, from its `sp_help_`
//! procedures, whose result sets have other columns in another order.

use chrono::NaiveDateTime;
use sqlly_ai::agent::history::{
    RunStatus, agent_datetime, agent_duration_seconds, format_agent_duration,
};
use sqlly_ai::agent::schedule::describe_schedule_message;
use sqlly_core::{CellValue, DisplayMessage, ResultColumn};
use sqlly_services::StepFlow;

use super::{cell_bool, cell_i32, cell_string};
use crate::tool_dialog::ToolQuerySet;

const TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S";

/// One result set read by column name.
struct Rows<'a> {
    set: &'a ToolQuerySet,
}

impl Rows<'_> {
    fn cell<'r>(&self, row: &'r [CellValue], names: &[&str]) -> Option<&'r CellValue> {
        names.iter().find_map(|name| {
            let index = self
                .set
                .columns
                .iter()
                .position(|column| column.name.eq_ignore_ascii_case(name))?;
            row.get(index)
        })
    }

    fn string(&self, row: &[CellValue], names: &[&str]) -> String {
        cell_string(self.cell(row, names))
    }

    fn int(&self, row: &[CellValue], name: &str) -> Option<i32> {
        cell_i32(self.cell(row, &[name]))
    }

    /// An integer date and time pair, such as `last_run_date` and
    /// `last_run_time`.
    fn when(&self, row: &[CellValue], date: &str, time: &str) -> Option<NaiveDateTime> {
        agent_datetime(self.int(row, date)?, self.int(row, time).unwrap_or(0))
    }

    /// A time the query already wrote as text.
    fn written_time(&self, row: &[CellValue], name: &str) -> Option<NaiveDateTime> {
        NaiveDateTime::parse_from_str(self.string(row, &[name]).trim(), TIME_FORMAT).ok()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct JobRow {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub description: String,
    pub category: String,
    pub owner: String,
    pub start_step_id: i32,
    pub running: bool,
    pub running_since: Option<NaiveDateTime>,
    pub last_run: Option<NaiveDateTime>,
    pub last_result: Option<RunStatus>,
    pub last_duration: Option<i64>,
    pub next_run: Option<NaiveDateTime>,
}

pub(super) fn decode_jobs(set: &ToolQuerySet) -> Vec<JobRow> {
    let rows = Rows { set };
    set.rows
        .iter()
        .map(|row| {
            let enabled = cell_bool(rows.cell(row, &["enabled"]));
            let running = match rows.cell(row, &["is_running"]) {
                Some(cell) => cell_bool(Some(cell)),
                // sp_help_job: 4 is idle and 5 suspended; the rest are at work.
                None => matches!(
                    rows.int(row, "current_execution_status"),
                    Some(1 | 2 | 3 | 6 | 7)
                ),
            };
            let last_run = rows.when(row, "last_run_date", "last_run_time");
            // A next run in the past is left over from a stopped Agent, and a
            // disabled job has none.
            let now = rows.written_time(row, "server_now");
            let next_run = [
                rows.written_time(row, "next_scheduled_run"),
                rows.when(row, "next_run_date", "next_run_time"),
            ]
            .into_iter()
            .flatten()
            .find(|next| enabled && now.is_none_or(|now| *next >= now));
            JobRow {
                id: rows.string(row, &["job_id"]),
                name: rows.string(row, &["name"]),
                enabled,
                description: rows.string(row, &["description"]),
                category: rows.string(row, &["category"]),
                owner: rows.string(row, &["owner"]),
                start_step_id: rows.int(row, "start_step_id").unwrap_or(1),
                running,
                running_since: rows.written_time(row, "running_since").filter(|_| running),
                last_run,
                // The outcome columns hold a placeholder until the first run.
                last_result: last_run
                    .and_then(|_| rows.int(row, "last_run_outcome"))
                    .map(RunStatus::from_code),
                last_duration: last_run
                    .and_then(|_| rows.int(row, "last_run_duration"))
                    .map(agent_duration_seconds),
                next_run,
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StepRow {
    pub id: i32,
    pub name: String,
    pub subsystem: String,
    pub database: String,
    pub command: String,
    /// The command did not arrive whole, so it must not be edited: scripting
    /// it back would cut the step.
    pub command_cut: bool,
    pub on_success: Option<StepFlow>,
    pub on_failure: Option<StepFlow>,
    pub retry_attempts: i32,
    pub retry_interval: i32,
    pub last_run: Option<NaiveDateTime>,
    pub last_result: Option<RunStatus>,
}

/// `cut_rows` are the rows the driver reported as shortened.
pub(super) fn decode_steps(
    set: &ToolQuerySet,
    cut_rows: &std::collections::HashSet<usize>,
) -> Vec<StepRow> {
    let rows = Rows { set };
    let flow = |row: &[CellValue], action: &str, target: &str| {
        StepFlow::from_catalog(
            rows.int(row, action)?,
            rows.int(row, target).unwrap_or_default(),
        )
    };
    set.rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let command = rows.string(row, &["command"]);
            let short = rows
                .int(row, "command_length")
                .is_some_and(|length| length as usize > command.encode_utf16().count());
            let last_run = rows.when(row, "last_run_date", "last_run_time");
            Some(StepRow {
                id: rows.int(row, "step_id")?,
                name: rows.string(row, &["step_name"]),
                subsystem: rows.string(row, &["subsystem"]),
                database: rows.string(row, &["database_name"]),
                command,
                command_cut: short || cut_rows.contains(&index),
                on_success: flow(row, "on_success_action", "on_success_step_id"),
                on_failure: flow(row, "on_fail_action", "on_fail_step_id"),
                retry_attempts: rows.int(row, "retry_attempts").unwrap_or(0),
                retry_interval: rows.int(row, "retry_interval").unwrap_or(0),
                last_run,
                last_result: last_run
                    .and_then(|_| rows.int(row, "last_run_outcome"))
                    .map(RunStatus::from_code),
            })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HistoryRow {
    pub job_name: String,
    /// 0 is the outcome of the whole job; the others are its steps.
    pub step_id: i32,
    pub step_name: String,
    pub status: RunStatus,
    pub started: Option<NaiveDateTime>,
    pub duration: i64,
    pub retries: i32,
    pub message: String,
}

pub(super) fn decode_history(set: &ToolQuerySet) -> Vec<HistoryRow> {
    let rows = Rows { set };
    set.rows
        .iter()
        .map(|row| HistoryRow {
            job_name: rows.string(row, &["job_name"]),
            step_id: rows.int(row, "step_id").unwrap_or(0),
            step_name: rows.string(row, &["step_name"]),
            status: RunStatus::from_code(rows.int(row, "run_status").unwrap_or(5)),
            started: rows.when(row, "run_date", "run_time"),
            duration: agent_duration_seconds(rows.int(row, "run_duration").unwrap_or(0)),
            retries: rows.int(row, "retries_attempted").unwrap_or(0),
            message: rows.string(row, &["message"]),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct JobScheduleRow {
    pub id: i32,
    pub name: String,
    pub enabled: bool,
    pub freq_type: i32,
    pub freq_interval: i32,
    pub subday_type: i32,
    pub subday_interval: i32,
    pub start_time: i32,
    pub attached: bool,
    pub next_run: Option<NaiveDateTime>,
}

/// Merge the two result sets of the schedules query: every schedule, and the
/// job's own. A schedule of the job that the first set leaves out (the login
/// may not list schedules it does not own) is still shown.
pub(super) fn decode_job_schedules(sets: &[ToolQuerySet]) -> Vec<JobScheduleRow> {
    let read = |set: &ToolQuerySet, attached: bool| -> Vec<JobScheduleRow> {
        let rows = Rows { set };
        set.rows
            .iter()
            .filter_map(|row| {
                Some(JobScheduleRow {
                    id: rows.int(row, "schedule_id")?,
                    name: rows.string(row, &["schedule_name", "name"]),
                    enabled: cell_bool(rows.cell(row, &["enabled"])),
                    freq_type: rows.int(row, "freq_type").unwrap_or(0),
                    freq_interval: rows.int(row, "freq_interval").unwrap_or(0),
                    subday_type: rows.int(row, "freq_subday_type").unwrap_or(0),
                    subday_interval: rows.int(row, "freq_subday_interval").unwrap_or(0),
                    start_time: rows.int(row, "active_start_time").unwrap_or(0),
                    attached,
                    next_run: rows.when(row, "next_run_date", "next_run_time"),
                })
            })
            .collect()
    };
    let mut schedules = sets.first().map(|set| read(set, false)).unwrap_or_default();
    for own in sets.get(1).map(|set| read(set, true)).unwrap_or_default() {
        match schedules.iter_mut().find(|schedule| schedule.id == own.id) {
            Some(schedule) => {
                schedule.attached = true;
                schedule.next_run = own.next_run;
            }
            None => schedules.push(own),
        }
    }
    // The job's own schedules first; the rest keep the server's name order.
    schedules.sort_by_key(|schedule| !schedule.attached);
    schedules
}

// ── Wording ─────────────────────────────────────────────────────────────────

pub(super) fn status_text(status: RunStatus) -> String {
    crate::localization::text(match status {
        RunStatus::Failed => "explorer.sql_agent.result.failed",
        RunStatus::Succeeded => "explorer.sql_agent.result.succeeded",
        RunStatus::Retry => "explorer.sql_agent.result.retry",
        RunStatus::Canceled => "explorer.sql_agent.result.canceled",
        RunStatus::InProgress => "explorer.sql_agent.result.in_progress",
        RunStatus::Unknown => "explorer.sql_agent.result.unknown",
    })
}

/// What the job does after a step, in words, naming the step it goes to.
pub(super) fn flow_text(flow: Option<StepFlow>, steps: &[StepRow]) -> String {
    match flow {
        Some(StepFlow::QuitWithSuccess) => {
            crate::localization::text("explorer.sql_agent.flow_words.quit_success")
        }
        Some(StepFlow::QuitWithFailure) => {
            crate::localization::text("explorer.sql_agent.flow_words.quit_failure")
        }
        Some(StepFlow::NextStep) => {
            crate::localization::text("explorer.sql_agent.flow_words.next_step")
        }
        Some(StepFlow::GoToStep(target)) => match steps.iter().find(|step| step.id == target) {
            Some(step) => crate::localization::format(
                "explorer.sql_agent.flow_words.go_to_step",
                &[("step", &target.to_string()), ("name", &step.name)],
            ),
            None => crate::localization::format(
                "explorer.sql_agent.flow_words.missing_step",
                &[("step", &target.to_string())],
            ),
        },
        None => crate::localization::text("explorer.sql_agent.flow_words.unknown"),
    }
}

/// Which part of a run a history row is about.
pub(super) fn history_part(row: &HistoryRow) -> String {
    if row.step_id == 0 {
        crate::localization::text("explorer.sql_agent.history_view.job_outcome")
    } else {
        crate::localization::format(
            "explorer.sql_agent.history_view.step_number",
            &[("step", &row.step_id.to_string())],
        )
    }
}

fn recurrence_text(schedule: &JobScheduleRow) -> String {
    let described = describe_schedule_message(
        schedule.freq_type,
        schedule.freq_interval,
        schedule.start_time,
    );
    if described.weekdays.is_empty() || schedule.freq_type != 8 {
        return crate::localization::message(&described.message);
    }
    let weekdays = described
        .weekdays
        .iter()
        .map(crate::localization::message)
        .collect::<Vec<_>>()
        .join(", ");
    let time = described
        .message
        .arguments()
        .find_map(|(name, value)| (name == "time").then(|| value.to_string()))
        .unwrap_or_default();
    crate::localization::message(
        DisplayMessage::new(
            "services.agent_schedule.weekly_days",
            described.message.fallback(),
        )
        .with_arg("weekdays", weekdays)
        .with_arg("time", time),
    )
}

/// How often a schedule repeats within a day; empty when it runs once a day.
fn repeat_text(schedule: &JobScheduleRow) -> String {
    let count = schedule.subday_interval.to_string();
    if schedule.subday_interval < 1 {
        return String::new();
    }
    match schedule.subday_type {
        2 => crate::localization::format(
            "explorer.sql_agent.schedules_view.every_seconds",
            &[("count", &count)],
        ),
        4 => crate::localization::format(
            "explorer.sql_agent.schedules_view.every_minutes",
            &[("count", &count)],
        ),
        8 => crate::localization::format(
            "explorer.sql_agent.schedules_view.every_hours",
            &[("count", &count)],
        ),
        _ => String::new(),
    }
}

fn yes_no(value: bool) -> CellValue {
    CellValue::String(crate::localization::text(if value {
        "explorer.sql_agent.grid_yes"
    } else {
        "explorer.sql_agent.grid_no"
    }))
}

pub(super) fn time_text(when: Option<NaiveDateTime>) -> String {
    when.map(|when| when.format(TIME_FORMAT).to_string())
        .unwrap_or_default()
}

fn string(value: impl Into<String>) -> CellValue {
    CellValue::String(value.into())
}

// ── Grids ───────────────────────────────────────────────────────────────────

fn grid_set(columns: Vec<(String, &str)>, rows: Vec<Vec<CellValue>>) -> ToolQuerySet {
    ToolQuerySet {
        columns: columns
            .into_iter()
            .map(|(name, data_type)| ResultColumn {
                name,
                data_type: data_type.to_string(),
                nullable: true,
            })
            .collect(),
        rows,
    }
}

/// `agent_stopped` when the Agent service is known to be down: nothing runs
/// then, whatever its last session left behind.
pub(super) fn jobs_grid(jobs: &[JobRow], agent_stopped: bool) -> ToolQuerySet {
    let text = "nvarchar";
    grid_set(
        vec![
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_name"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_enabled"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_running"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_last_run"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_last_result"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_last_duration"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_next_run"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_category"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_owner"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.jobs_view.column_description"),
                text,
            ),
        ],
        jobs.iter()
            .map(|job| {
                let running = match (job.running && !agent_stopped, job.running_since) {
                    (false, _) => yes_no(false),
                    (true, None) => yes_no(true),
                    (true, since) => string(crate::localization::format(
                        "explorer.sql_agent.jobs_view.running_since",
                        &[("time", &time_text(since))],
                    )),
                };
                let result = match (job.last_run, job.last_result) {
                    (None, _) => {
                        crate::localization::text("explorer.sql_agent.jobs_view.never_ran")
                    }
                    (Some(_), Some(result)) => status_text(result),
                    (Some(_), None) => String::new(),
                };
                vec![
                    string(&job.name),
                    yes_no(job.enabled),
                    running,
                    string(time_text(job.last_run)),
                    string(result),
                    string(
                        job.last_duration
                            .map(format_agent_duration)
                            .unwrap_or_default(),
                    ),
                    string(time_text(job.next_run)),
                    string(&job.category),
                    string(&job.owner),
                    string(&job.description),
                ]
            })
            .collect(),
    )
}

pub(super) fn steps_grid(steps: &[StepRow]) -> ToolQuerySet {
    let text = "nvarchar";
    grid_set(
        vec![
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_number"),
                "int",
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_name"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_subsystem"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_database"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_on_success"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_on_failure"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_retries"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_last_result"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_last_run"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.steps_view.column_command"),
                text,
            ),
        ],
        steps
            .iter()
            .map(|step| {
                let retries = if step.retry_attempts > 0 {
                    crate::localization::format(
                        "explorer.sql_agent.steps_view.retries",
                        &[
                            ("count", &step.retry_attempts.to_string()),
                            ("minutes", &step.retry_interval.to_string()),
                        ],
                    )
                } else {
                    crate::localization::text("explorer.sql_agent.steps_view.no_retries")
                };
                let result = match (step.last_run, step.last_result) {
                    (None, _) => {
                        crate::localization::text("explorer.sql_agent.steps_view.never_ran")
                    }
                    (Some(_), Some(result)) => status_text(result),
                    (Some(_), None) => String::new(),
                };
                vec![
                    CellValue::I64(i64::from(step.id)),
                    string(&step.name),
                    string(&step.subsystem),
                    string(&step.database),
                    string(flow_text(step.on_success, steps)),
                    string(flow_text(step.on_failure, steps)),
                    string(retries),
                    string(result),
                    string(time_text(step.last_run)),
                    string(&step.command),
                ]
            })
            .collect(),
    )
}

pub(super) fn history_grid(history: &[HistoryRow]) -> ToolQuerySet {
    let text = "nvarchar";
    grid_set(
        vec![
            (
                crate::localization::text("explorer.sql_agent.history_view.column_started"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.history_view.column_job"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.history_view.column_part"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.history_view.column_step_name"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.history_view.column_result"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.history_view.column_duration"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.history_view.column_retries"),
                "int",
            ),
            (
                crate::localization::text("explorer.sql_agent.history_view.column_message"),
                text,
            ),
        ],
        history
            .iter()
            .map(|row| {
                vec![
                    string(time_text(row.started)),
                    string(&row.job_name),
                    string(history_part(row)),
                    // The outcome row's step name is msdb's own "(Job outcome)".
                    string(if row.step_id == 0 {
                        ""
                    } else {
                        row.step_name.as_str()
                    }),
                    string(status_text(row.status)),
                    string(format_agent_duration(row.duration)),
                    CellValue::I64(i64::from(row.retries)),
                    string(&row.message),
                ]
            })
            .collect(),
    )
}

pub(super) fn job_schedules_grid(schedules: &[JobScheduleRow]) -> ToolQuerySet {
    let text = "nvarchar";
    grid_set(
        vec![
            (
                crate::localization::text("explorer.sql_agent.schedules_view.column_attached"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.schedules_view.column_name"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.schedules_view.column_enabled"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.schedules_view.column_recurrence"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.schedules_view.column_repeats"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.schedules_view.column_next_run"),
                text,
            ),
            (
                crate::localization::text("explorer.sql_agent.schedules_view.column_id"),
                "int",
            ),
        ],
        schedules
            .iter()
            .map(|schedule| {
                vec![
                    yes_no(schedule.attached),
                    string(&schedule.name),
                    yes_no(schedule.enabled),
                    string(recurrence_text(schedule)),
                    string(repeat_text(schedule)),
                    string(time_text(schedule.next_run)),
                    CellValue::I64(i64::from(schedule.id)),
                ]
            })
            .collect(),
    )
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::collections::HashSet;

    /// A result set from column names and rows.
    pub(in crate::sql_agent) fn set(columns: &[&str], rows: Vec<Vec<CellValue>>) -> ToolQuerySet {
        grid_set(
            columns
                .iter()
                .map(|name| ((*name).to_string(), "nvarchar"))
                .collect(),
            rows,
        )
    }

    pub(in crate::sql_agent) fn step(id: i32, name: &str) -> StepRow {
        StepRow {
            id,
            name: name.into(),
            subsystem: "TSQL".into(),
            database: "Warehouse".into(),
            command: format!("EXEC dbo.Step{id}"),
            command_cut: false,
            on_success: Some(StepFlow::NextStep),
            on_failure: Some(StepFlow::QuitWithFailure),
            retry_attempts: 0,
            retry_interval: 0,
            last_run: None,
            last_result: None,
        }
    }

    fn s(value: &str) -> CellValue {
        CellValue::String(value.into())
    }

    fn n(value: i64) -> CellValue {
        CellValue::I64(value)
    }

    fn text_at(set: &ToolQuerySet, row: usize, column: usize) -> String {
        cell_string(set.rows[row].get(column))
    }

    const TABLE_COLUMNS: [&str; 14] = [
        "job_id",
        "name",
        "enabled",
        "is_running",
        "running_since",
        "last_run_date",
        "last_run_time",
        "last_run_outcome",
        "last_run_duration",
        "next_scheduled_run",
        "next_run_date",
        "next_run_time",
        "server_now",
        "start_step_id",
    ];

    #[test]
    fn jobs_decode_running_finished_and_never_run() {
        let now = "2026-12-24 12:00:00";
        let jobs = decode_jobs(&set(
            &TABLE_COLUMNS,
            vec![
                vec![
                    s("id-1"),
                    s("Nightly"),
                    n(1),
                    n(1),
                    s("2026-12-24 11:59:00"),
                    n(20261223),
                    n(20000),
                    n(0),
                    n(260304),
                    s("2026-12-25 02:00:00"),
                    n(0),
                    n(0),
                    s(now),
                    n(2),
                ],
                vec![
                    s("id-2"),
                    s("Never"),
                    n(1),
                    n(0),
                    CellValue::Null,
                    n(0),
                    n(0),
                    n(5),
                    n(0),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                    s(now),
                    n(1),
                ],
            ],
        ));
        assert!(jobs[0].running);
        assert_eq!(jobs[0].start_step_id, 2);
        assert_eq!(time_text(jobs[0].last_run), "2026-12-23 02:00:00");
        assert_eq!(jobs[0].last_result, Some(RunStatus::Failed));
        assert_eq!(jobs[0].last_duration, Some(26 * 3600 + 184));
        assert_eq!(time_text(jobs[0].next_run), "2026-12-25 02:00:00");
        assert!(!jobs[1].running);
        assert_eq!(jobs[1].last_run, None);
        assert_eq!(jobs[1].last_result, None);
        assert_eq!(jobs[1].last_duration, None);
        assert_eq!(jobs[1].next_run, None);

        let grid = jobs_grid(&jobs, false);
        assert!(text_at(&grid, 0, 2).contains("2026-12-24 11:59:00"));
        assert_eq!(text_at(&grid, 0, 5), "26:03:04");
        assert_eq!(text_at(&grid, 1, 3), "");
        assert_ne!(text_at(&grid, 1, 4), "");
        // The columns and every row line up.
        assert!(grid.rows.iter().all(|row| row.len() == grid.columns.len()));

        // A stopped Agent runs nothing, whatever its last session recorded.
        let stopped = jobs_grid(&jobs, true);
        assert_eq!(text_at(&stopped, 0, 2), text_at(&stopped, 1, 2));
    }

    #[test]
    fn next_run_skips_stale_times_and_disabled_jobs() {
        let row = |enabled, scheduled: &str, date| {
            vec![
                s("id"),
                s("J"),
                n(enabled),
                n(0),
                CellValue::Null,
                n(0),
                n(0),
                n(5),
                n(0),
                s(scheduled),
                n(date),
                n(30000),
                s("2026-12-24 12:00:00"),
                n(1),
            ]
        };
        let jobs = decode_jobs(&set(
            &TABLE_COLUMNS,
            vec![
                row(1, "2026-12-01 03:00:00", 20261225),
                row(1, "2026-12-01 03:00:00", 0),
                row(0, "2026-12-25 03:00:00", 20261225),
            ],
        ));
        assert_eq!(time_text(jobs[0].next_run), "2026-12-25 03:00:00");
        assert_eq!(jobs[1].next_run, None);
        assert_eq!(jobs[2].next_run, None);
    }

    #[test]
    fn jobs_decode_from_sp_help_job() {
        let columns = [
            "job_id",
            "originating_server",
            "name",
            "enabled",
            "last_run_date",
            "last_run_time",
            "last_run_outcome",
            "next_run_date",
            "next_run_time",
            "current_execution_status",
        ];
        let row = |status| {
            vec![
                s("id"),
                s("SRV"),
                s("J"),
                n(1),
                n(20261224),
                n(500),
                n(3),
                n(20261225),
                n(0),
                n(status),
            ]
        };
        let jobs = decode_jobs(&set(&columns, vec![row(1), row(4), row(5)]));
        assert_eq!(
            jobs.iter().map(|job| job.running).collect::<Vec<_>>(),
            [true, false, false]
        );
        assert_eq!(jobs[0].name, "J");
        assert_eq!(jobs[0].last_result, Some(RunStatus::Canceled));
        assert_eq!(jobs[0].last_duration, None);
        assert_eq!(time_text(jobs[0].next_run), "2026-12-25 00:00:00");
    }

    #[test]
    fn steps_decode_and_flag_a_cut_command() {
        let columns = [
            "step_id",
            "step_name",
            "command",
            "command_length",
            "on_success_action",
            "on_success_step_id",
            "on_fail_action",
            "on_fail_step_id",
            "last_run_date",
            "last_run_outcome",
        ];
        let row = |id, command: &str, length| {
            vec![
                n(id),
                s("Load"),
                s(command),
                n(length),
                n(4),
                n(3),
                n(2),
                n(0),
                n(0),
                n(0),
            ]
        };
        let steps = decode_steps(
            &set(
                &columns,
                vec![row(1, "é😀", 3), row(2, "SELECT", 9000), row(3, "x", 1)],
            ),
            &HashSet::from([2]),
        );
        assert_eq!(steps[0].on_success, Some(StepFlow::GoToStep(3)));
        assert_eq!(steps[0].on_failure, Some(StepFlow::QuitWithFailure));
        // Outcome 0 means failed only once the step has run.
        assert_eq!(steps[0].last_result, None);
        assert_eq!(
            steps
                .iter()
                .map(|step| step.command_cut)
                .collect::<Vec<_>>(),
            [false, true, true]
        );
        let grid = steps_grid(&steps);
        assert!(grid.rows.iter().all(|row| row.len() == grid.columns.len()));
    }

    #[test]
    fn flow_names_the_target_step_and_reports_a_missing_one() {
        let steps = [step(1, "Extract"), step(2, "Load")];
        let found = flow_text(Some(StepFlow::GoToStep(2)), &steps);
        assert!(found.contains('2') && found.contains("Load"), "{found}");
        let missing = flow_text(Some(StepFlow::GoToStep(9)), &steps);
        assert!(missing.contains('9'), "{missing}");
        let words: HashSet<String> = [
            Some(StepFlow::QuitWithSuccess),
            Some(StepFlow::QuitWithFailure),
            Some(StepFlow::NextStep),
            Some(StepFlow::GoToStep(2)),
            Some(StepFlow::GoToStep(9)),
            None,
        ]
        .into_iter()
        .map(|flow| flow_text(flow, &steps))
        .collect();
        assert_eq!(words.len(), 6);
    }

    #[test]
    fn history_tells_the_outcome_from_its_steps() {
        let history = decode_history(&set(
            &[
                "job_name",
                "step_id",
                "step_name",
                "run_status",
                "run_date",
                "run_time",
                "run_duration",
                "retries_attempted",
                "message",
            ],
            vec![
                vec![
                    s("Nightly"),
                    n(0),
                    s("(Job outcome)"),
                    n(0),
                    n(20261224),
                    n(20000),
                    n(130),
                    n(0),
                    s("The job failed."),
                ],
                vec![
                    s("Nightly"),
                    n(2),
                    s("Load"),
                    n(2),
                    n(20261224),
                    n(20001),
                    n(5),
                    n(1),
                    s("Timeout"),
                ],
            ],
        ));
        assert_eq!(history[0].status, RunStatus::Failed);
        assert_eq!(history[1].status, RunStatus::Retry);
        assert_ne!(history_part(&history[0]), history_part(&history[1]));
        let grid = history_grid(&history);
        assert_eq!(text_at(&grid, 0, 0), "2026-12-24 02:00:00");
        assert_eq!(text_at(&grid, 0, 3), "");
        assert_eq!(text_at(&grid, 0, 5), "00:01:30");
        assert_eq!(text_at(&grid, 1, 3), "Load");
        assert!(grid.rows.iter().all(|row| row.len() == grid.columns.len()));
    }

    #[test]
    fn job_schedules_merge_attached_ones_first() {
        let all = set(
            &[
                "schedule_id",
                "schedule_name",
                "enabled",
                "freq_type",
                "freq_interval",
                "freq_subday_type",
                "freq_subday_interval",
                "active_start_time",
            ],
            vec![
                vec![n(1), s("A"), n(1), n(4), n(1), n(4), n(15), n(0)],
                vec![n(2), s("B"), n(1), n(8), n(62), n(1), n(0), n(20000)],
            ],
        );
        let own = set(
            &[
                "schedule_id",
                "schedule_name",
                "next_run_date",
                "next_run_time",
            ],
            vec![
                vec![n(2), s("B"), n(20261225), n(20000)],
                vec![n(9), s("Hidden"), n(0), n(0)],
            ],
        );
        let schedules = decode_job_schedules(&[all, own]);
        assert_eq!(
            schedules
                .iter()
                .map(|schedule| (schedule.id, schedule.attached))
                .collect::<Vec<_>>(),
            [(2, true), (9, true), (1, false)]
        );
        assert_eq!(time_text(schedules[0].next_run), "2026-12-25 02:00:00");
        assert_eq!(schedules[1].next_run, None);
        assert_eq!(repeat_text(&schedules[0]), "");
        assert!(repeat_text(&schedules[2]).contains("15"));
        assert!(recurrence_text(&schedules[0]).contains("02:00:00"));
        let grid = job_schedules_grid(&schedules);
        assert!(grid.rows.iter().all(|row| row.len() == grid.columns.len()));
        assert!(decode_job_schedules(&[]).is_empty());
    }
}

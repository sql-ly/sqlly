//! Scripts for one job's steps and schedules. Nothing here runs anything:
//! every function returns SQL for the user to review.

use sqlly_ai::agent::jobs::{StepChange, StepRetry};
use sqlly_ai::agent::script::{ExpectedSteps, JobKey};
use sqlly_services::{AdminToolsService, JobStepDefinition, StepFlow, comment_safe};

use super::model::{JobRow, JobScheduleRow, StepRow};
use super::{FLOW_FIELDS, FLOW_GO_TO_STEP, JobFlowFields, parse_i32_field, step_flow};

/// The step editor's fields: where each value sits in the pane's shared
/// editor inputs, and its label. The command uses the multi-line input.
pub(super) const STEP_FIELDS: [(usize, &str); 7] = [
    (0, "explorer.sql_agent.step_editor.name"),
    (1, "explorer.sql_agent.step_editor.subsystem"),
    (2, "explorer.sql_agent.step_editor.database"),
    (3, "explorer.sql_agent.step_editor.retry_attempts"),
    (4, "explorer.sql_agent.step_editor.retry_interval"),
    (STEP_POSITION, "explorer.sql_agent.step_editor.position"),
    (7, "explorer.sql_agent.step_editor.command"),
];
pub(super) const STEP_POSITION: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct JobRef {
    pub id: String,
    pub name: String,
    pub start_step_id: i32,
}

impl JobRef {
    pub fn new(job: &JobRow) -> Self {
        Self {
            id: job.id.clone(),
            name: job.name.clone(),
            start_step_id: job.start_step_id,
        }
    }

    /// How a script finds this job: by id, so a job that got the name since
    /// is never changed.
    pub fn key(&self) -> JobKey<'_> {
        if self.id.is_empty() {
            JobKey::Name(&self.name)
        } else {
            JobKey::Id(&self.id)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StepEditor {
    pub job: JobRef,
    /// The step being edited; `None` adds one.
    pub step_id: Option<i32>,
    /// The steps the job had when the editor opened.
    pub steps: Vec<StepRow>,
}

impl StepEditor {
    fn last_step(&self) -> Option<&StepRow> {
        self.steps.iter().max_by_key(|step| step.id)
    }

    /// Where a new step goes in; `None` puts it last.
    fn position(&self, values: &[String; 8]) -> Result<Option<i32>, String> {
        let typed = values[STEP_POSITION].trim();
        if self.step_id.is_some() || typed.is_empty() {
            return Ok(None);
        }
        let last = self.last_step().map_or(0, |step| step.id) + 1;
        let position = typed
            .parse::<i32>()
            .ok()
            .filter(|position| (1..=last).contains(position))
            .ok_or_else(|| {
                crate::localization::format(
                    "explorer.sql_agent.step_editor.position_invalid",
                    &[("last", &last.to_string())],
                )
            })?;
        // Past the last step is the same as leaving the box empty.
        Ok((position < last).then_some(position))
    }

    /// The step that ends the job today and has to go on to one added behind
    /// it.
    fn step_that_goes_on(&self, position: Option<i32>) -> Option<&StepRow> {
        if self.step_id.is_some() || position.is_some() {
            return None;
        }
        self.last_step()
            .filter(|step| step.on_success == Some(StepFlow::QuitWithSuccess))
    }

    /// What happens where a new step's flow is left on its default, for the
    /// lines under the dropdowns.
    pub fn flow_hints(&self, values: &[String; 8], flow: &JobFlowFields) -> Vec<String> {
        let (None, Ok(position)) = (self.step_id, self.position(values)) else {
            return Vec::new();
        };
        let mut hints = Vec::new();
        if flow.choice.contains(&0) {
            hints.push(crate::localization::text(if position.is_some() {
                "explorer.sql_agent.flow_hint.next"
            } else {
                "explorer.sql_agent.flow_hint.last"
            }));
        }
        if let Some(step) = self.step_that_goes_on(position) {
            hints.push(crate::localization::format(
                "explorer.sql_agent.flow_hint.previous",
                &[("step", &step.id.to_string()), ("name", &step.name)],
            ));
        }
        if position.is_some() && flow.choice.contains(&FLOW_GO_TO_STEP) {
            hints.push(crate::localization::text(
                "explorer.sql_agent.flow_hint.numbers",
            ));
        }
        hints
    }
}

/// The dropdown rows and Go to step boxes that show a step's current flow.
pub(super) fn flow_fields(step: &StepRow) -> JobFlowFields {
    let mut fields = JobFlowFields::default();
    for (which, flow) in [step.on_success, step.on_failure].into_iter().enumerate() {
        fields.choice[which] = match flow {
            Some(StepFlow::NextStep) => 1,
            Some(StepFlow::QuitWithSuccess) => 2,
            Some(StepFlow::QuitWithFailure) => 3,
            Some(StepFlow::GoToStep(target)) => {
                fields.step[which] = target.to_string();
                FLOW_GO_TO_STEP
            }
            None => 0,
        };
    }
    fields
}

pub(super) fn step_values(step: &StepRow) -> [String; 8] {
    let mut values: [String; 8] = std::array::from_fn(|_| String::new());
    values[0] = step.name.clone();
    values[1] = step.subsystem.clone();
    values[2] = step.database.clone();
    values[3] = step.retry_attempts.to_string();
    values[4] = step.retry_interval.to_string();
    values[7] = step.command.clone();
    values
}

fn optional_number(value: &str, label: &str) -> Result<Option<i32>, String> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    parse_i32_field(value, label).map(|number| Some(number.max(0)))
}

pub(super) fn step_script(
    admin: &dyn AdminToolsService,
    editor: &StepEditor,
    values: &[String; 8],
    flow: &JobFlowFields,
) -> Result<String, String> {
    if values[0].trim().is_empty() || values[7].trim().is_empty() {
        return Err(crate::localization::text(
            "explorer.sql_agent.step_editor.name_command_required",
        ));
    }
    super::check_name_length(&values[0])?;
    let mut retry = StepRetry {
        attempts: optional_number(&values[3], "explorer.sql_agent.step_editor.retry_attempts")?,
        interval_minutes: optional_number(
            &values[4],
            "explorer.sql_agent.step_editor.retry_interval",
        )?,
    };
    // sp_update_jobstep leaves out what it is not given, so an emptied box has
    // to name the value a new step would get.
    let editing = editor.step_id.is_some();
    if editing {
        retry.attempts = retry.attempts.or(Some(0));
        retry.interval_minutes = retry.interval_minutes.or(Some(0));
    }
    let position = editor.position(values)?;
    let mut expected = ExpectedSteps::default();
    let mut notes = String::new();
    // Typed targets are the numbers in the step list; the ones behind an
    // inserted step move down one.
    let mut target = |which: usize| -> Result<Option<StepFlow>, String> {
        let chosen = step_flow(flow, which, editor.step_id)?;
        let Some(StepFlow::GoToStep(target)) = chosen else {
            return Ok(chosen);
        };
        let Some(step) = editor.steps.iter().find(|step| step.id == target) else {
            return Err(crate::localization::format(
                "explorer.sql_agent.step_editor.target_missing",
                &[
                    ("label", &crate::localization::text(FLOW_FIELDS[which])),
                    ("step", &target.to_string()),
                ],
            ));
        };
        expected.names.push((step.id, step.name.clone()));
        if position.is_some_and(|position| target >= position) {
            notes.push_str(&format!(
                "-- It goes to step {target} \"{}\", which is number {} after the move.\n",
                comment_safe(&step.name),
                target + 1
            ));
            return Ok(Some(StepFlow::GoToStep(target + 1)));
        }
        Ok(chosen)
    };
    let mut on_success = target(0)?;
    let mut on_failure = target(1)?;
    if !editing {
        // msdb's own default would end the job here, before the steps behind.
        on_success = on_success.or(Some(if position.is_some() {
            StepFlow::NextStep
        } else {
            StepFlow::QuitWithSuccess
        }));
        on_failure = on_failure.or(Some(StepFlow::QuitWithFailure));
    }
    let is_last = match editor.step_id {
        Some(step_id) => editor.last_step().is_some_and(|last| last.id == step_id),
        None => position.is_none(),
    };
    if is_last && on_success == Some(StepFlow::NextStep) {
        notes.push_str(
            "-- This is the last step, so \"go to the next step\" on success makes SQL Server report the job as failed.\n",
        );
    }
    let subsystem = match values[1].trim() {
        "" => "TSQL",
        subsystem => subsystem,
    };
    // Only T-SQL and Analysis Services steps run in a database.
    let upper = subsystem.to_uppercase();
    let takes_database = upper == "TSQL" || upper.starts_with("ANALYSIS");
    let step = JobStepDefinition {
        step_name: values[0].trim().into(),
        subsystem: subsystem.into(),
        command: values[7].clone(),
        database_name: match values[2].trim() {
            _ if !takes_database => None,
            "" => editing.then(|| "master".into()),
            database => Some(database.into()),
        },
        on_success,
        on_failure,
    };
    let mut change = StepChange {
        job: editor.job.key(),
        expected,
        on_success: Vec::new(),
        on_failure: Vec::new(),
        start_step: None,
    };
    let mut sql = format!(
        "-- Review this job step change before running it. Requires owning the job, or sysadmin.\n-- Job: \"{}\"\n",
        comment_safe(&editor.job.name)
    );
    if let Some(step_id) = editor.step_id {
        expect_step(&mut change, &editor.steps, step_id);
        sql.push_str(&notes);
        sql.push_str(&admin.agent_update_job_step_sql(&change, step_id, &step, retry));
        return Ok(sql);
    }
    change.expected.count = Some(editor.steps.len());
    match position {
        Some(position) => {
            sql.push_str(&format!(
                "-- The steps from number {position} on move down one. msdb moves the go-to-step targets of the other steps with them.\n"
            ));
            let start = editor.job.start_step_id;
            if position == start {
                sql.push_str(
                    "-- The job starts at this number, so from now on it starts at the new step.\n",
                );
            } else if position < start {
                sql.push_str(&format!(
                    "-- The job starts at step {start}, which becomes number {}, so the script moves the start step too.\n",
                    start + 1
                ));
                change.start_step = Some(start + 1);
            }
            expect_step(&mut change, &editor.steps, position);
        }
        None => {
            if let Some(last) = editor.last_step() {
                expect_step(&mut change, &editor.steps, last.id);
                let name = comment_safe(&last.name);
                if editor.step_that_goes_on(position).is_some() {
                    sql.push_str(&format!(
                        "-- Step {id} \"{name}\" is last now and ends the job reporting success. The script makes it go on to the new step.\n\
                         -- To keep it as it is, remove the sp_update_jobstep line for step {id}.\n",
                        id = last.id
                    ));
                    change.on_success.push((last.id, StepFlow::NextStep));
                } else if last.on_success != Some(StepFlow::NextStep) {
                    sql.push_str(&format!(
                        "-- Step {} \"{name}\" is last now and doesn't go on to the next step on success. The script leaves that alone, so check that a step leads to the new one.\n",
                        last.id
                    ));
                }
            }
        }
    }
    sql.push_str(&notes);
    sql.push_str(&admin.agent_add_job_step_sql(&change, position, &step, retry));
    push_step_check(&mut sql, admin, &editor.job);
    Ok(sql)
}

/// Have the script check that step `id` still is the one in the list.
fn expect_step(change: &mut StepChange<'_>, steps: &[StepRow], id: i32) {
    change.expected.names.extend(
        steps
            .iter()
            .filter(|step| step.id == id)
            .map(|step| (step.id, step.name.clone())),
    );
}

/// End a script that renumbers steps by listing them, so a target that now
/// points at the wrong step is seen right away.
fn push_step_check(sql: &mut String, admin: &dyn AdminToolsService, job: &JobRef) {
    sql.push_str("\n\n-- Check where each step goes now.\n");
    sql.push_str(&admin.agent_list_job_steps_sql(job.key()));
}

/// Delete one step. The steps after it get new numbers, so the script says
/// and does what that touches: steps that went to the deleted one or to the
/// one behind it, a step that becomes the last, and the number the job starts
/// at.
pub(super) fn step_delete_script(
    admin: &dyn AdminToolsService,
    job: &JobRef,
    steps: &[StepRow],
    step: &StepRow,
) -> Option<String> {
    let mut change = StepChange {
        job: job.key(),
        expected: ExpectedSteps {
            count: Some(steps.len()),
            names: vec![(step.id, step.name.clone())],
        },
        on_success: Vec::new(),
        on_failure: Vec::new(),
        start_step: None,
    };
    let mut sql = format!(
        "-- Review before running: this permanently deletes step {} \"{}\" of job \"{}\".\n-- Requires owning the job, or sysadmin.\n",
        step.id,
        comment_safe(&step.name),
        comment_safe(&job.name)
    );
    for other in steps.iter().filter(|other| other.id != step.id) {
        for (flow, when) in [(other.on_success, "success"), (other.on_failure, "failure")] {
            if flow == Some(StepFlow::GoToStep(step.id)) {
                sql.push_str(&format!(
                    "-- Step {} \"{}\" goes to this step on {when}. msdb makes it quit the job reporting {when} instead: give it a new target with sp_update_jobstep if that is wrong.\n",
                    other.id,
                    comment_safe(&other.name)
                ));
            }
        }
    }
    let moves = steps.iter().any(|other| other.id > step.id);
    if moves {
        sql.push_str(
            "-- The steps after it move up one number, and go-to-step targets move with them.\n",
        );
        keep_targets_behind(&mut change, &mut sql, steps, step.id);
    } else if let Some(previous) = steps
        .iter()
        .filter(|other| other.id < step.id)
        .max_by_key(|other| other.id)
        .filter(|other| other.on_success == Some(StepFlow::NextStep))
    {
        // Going on to a step that isn't there ends the job as failed.
        sql.push_str(&format!(
            "-- Step {} \"{}\" becomes the last one, so the script makes it quit the job reporting success.\n",
            previous.id,
            comment_safe(&previous.name)
        ));
        expect_step(&mut change, steps, previous.id);
        change
            .on_success
            .push((previous.id, StepFlow::QuitWithSuccess));
    }
    let start = job.start_step_id;
    if steps.len() > 1 && start > step.id {
        sql.push_str(&format!(
            "-- The job starts at step {start}, which becomes number {}, so the script moves the start step too.\n",
            start - 1
        ));
        change.start_step = Some(start - 1);
    } else if steps.len() > 1 && start == step.id {
        if moves {
            sql.push_str(
                "-- The job starts at this step. From now on it starts at the one after it.\n",
            );
        } else {
            sql.push_str("-- The job starts at this step. The script makes it start at step 1.\n");
            change.start_step = Some(1);
        }
    }
    sql.push_str(&admin.agent_delete_job_step_sql(&change, step.id)?);
    if steps.len() > 1 {
        push_step_check(&mut sql, admin, job);
    }
    Some(sql)
}

/// sp_delete_jobstep moves the targets behind the deleted step down first and
/// then clears every one that carries its number, which now includes those
/// that went to the step right behind it. Set these again.
fn keep_targets_behind(
    change: &mut StepChange<'_>,
    sql: &mut String,
    steps: &[StepRow],
    deleted: i32,
) {
    let behind = deleted + 1;
    let lost = Some(StepFlow::GoToStep(behind));
    for other in steps.iter().filter(|other| other.id != deleted) {
        // Its own number once the step is gone.
        let id = other.id - i32::from(other.id > deleted);
        for (flow, when, set_again) in [
            (other.on_success, "success", &mut change.on_success),
            (other.on_failure, "failure", &mut change.on_failure),
        ] {
            if flow == lost {
                sql.push_str(&format!(
                    "-- Step {} \"{}\" goes to step {behind} on {when}, which becomes number {deleted}. msdb would make it quit the job instead, so the script sets it again.\n",
                    other.id,
                    comment_safe(&other.name)
                ));
                set_again.push((id, StepFlow::GoToStep(deleted)));
            }
        }
        if other.on_success == lost || other.on_failure == lost {
            expect_step(change, steps, other.id);
            expect_step(change, steps, behind);
        }
    }
}

pub(super) fn start_at_step_script(
    admin: &dyn AdminToolsService,
    job: &JobRef,
    step: &StepRow,
) -> String {
    format!(
        "-- Review, then run. Starts job \"{}\" at step {} \"{}\" and skips the steps before it.\n-- Requires owning the job, SQLAgentOperatorRole, or sysadmin.\n{}",
        comment_safe(&job.name),
        step.id,
        comment_safe(&step.name),
        admin.agent_start_job_at_step_sql(job.key(), &step.name)
    )
}

/// Attach the schedule to the job, or detach it when it already is.
pub(super) fn schedule_link_script(
    admin: &dyn AdminToolsService,
    job: &JobRef,
    schedule: &JobScheduleRow,
) -> String {
    let schedule_name = comment_safe(&schedule.name);
    let job_name = comment_safe(&job.name);
    if schedule.attached {
        format!(
            "-- Review, then run. This detaches schedule \"{schedule_name}\" from job \"{job_name}\".\n-- The schedule itself is kept, even if no other job uses it.\n-- Requires owning both the job and the schedule, or sysadmin.\n{}",
            admin.agent_detach_schedule_id_sql(job.key(), schedule.id)
        )
    } else {
        format!(
            "-- Review, then run. This attaches schedule \"{schedule_name}\" to job \"{job_name}\".\n-- Requires owning both the job and the schedule, or sysadmin.\n{}",
            admin.agent_attach_schedule_id_sql(job.key(), schedule.id)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::model::tests::step;
    use super::*;
    use sqlly_services::DefaultAdminToolsService;

    fn job() -> JobRef {
        JobRef {
            id: "id".into(),
            name: "O'Brien [nightly]\nDROP TABLE x".into(),
            start_step_id: 1,
        }
    }

    fn values() -> [String; 8] {
        let mut values: [String; 8] = std::array::from_fn(|_| String::new());
        values[0] = "Load 'all'".into();
        values[1] = "TSQL".into();
        values[2] = "Warehouse".into();
        values[7] = "EXEC dbo.Load N'x';\nGO".into();
        values
    }

    fn adding(step_count: i32) -> StepEditor {
        StepEditor {
            job: JobRef {
                id: "7f".into(),
                name: "Nightly".into(),
                start_step_id: 1,
            },
            step_id: None,
            steps: (1..=step_count)
                .map(|id| step(id, &format!("Step {id}")))
                .collect(),
        }
    }

    /// Names with line breaks must not end the leading comments early: the
    /// first line that is not a comment belongs to the script.
    fn assert_comments_hold(sql: &str) {
        let first = sql.lines().find(|line| !line.starts_with("--"));
        assert!(
            first.is_some_and(
                |line| line.starts_with("EXEC msdb.dbo.sp_") || line == "IF @@TRANCOUNT > 0"
            ),
            "{sql}"
        );
    }

    #[test]
    fn adding_a_step_appends_or_inserts() {
        let admin = DefaultAdminToolsService;
        let mut values = values();
        let flow = JobFlowFields::default();
        let append = step_script(&admin, &adding(2), &values, &flow).unwrap();
        assert!(append.starts_with("-- Review"), "{append}");
        assert!(append.contains("@step_name = N'Load ''all'''"), "{append}");
        assert!(append.contains("N'EXEC dbo.Load N''x'';\nGO'"), "{append}");
        assert!(
            append.contains("sp_add_jobstep @job_id = N'7f', @step_name"),
            "{append}"
        );

        values[STEP_POSITION] = "2".into();
        let insert = step_script(&admin, &adding(2), &values, &flow).unwrap();
        assert!(insert.contains("@step_id = 2"), "{insert}");
        assert!(insert.contains("move down one"), "{insert}");
        assert!(insert.contains("sp_help_jobstep"), "{insert}");

        values[STEP_POSITION] = "3".into();
        let last = step_script(&admin, &adding(2), &values, &flow).unwrap();
        assert!(
            last.contains("sp_add_jobstep @job_id = N'7f', @step_name"),
            "{last}"
        );
        for bad in ["0", "4", "x"] {
            values[STEP_POSITION] = bad.into();
            assert!(step_script(&admin, &adding(2), &values, &flow).is_err());
        }
    }

    #[test]
    fn editing_a_step_keeps_its_number_flow_and_retries() {
        let admin = DefaultAdminToolsService;
        let mut row = step(2, "Load");
        row.on_failure = Some(StepFlow::GoToStep(4));
        row.retry_attempts = 3;
        row.retry_interval = 5;
        let editor = StepEditor {
            step_id: Some(2),
            ..adding(4)
        };
        let sql = step_script(&admin, &editor, &step_values(&row), &flow_fields(&row)).unwrap();
        // An emptied box is written, or the server would keep the old value.
        let mut emptied = step_values(&row);
        for ix in [2, 3, 4] {
            emptied[ix].clear();
        }
        let cleared = step_script(&admin, &editor, &emptied, &flow_fields(&row)).unwrap();
        for part in [
            "@database_name = N'master'",
            "@retry_attempts = 0",
            "@retry_interval = 0",
        ] {
            assert!(cleared.contains(part), "{cleared}");
        }
        assert!(sql.contains("sp_update_jobstep"), "{sql}");
        assert!(sql.contains("@step_id = 2"), "{sql}");
        assert!(
            sql.contains(
                "@on_success_action = 3, @on_fail_action = 4, @on_fail_step_id = 4, @retry_attempts = 3, @retry_interval = 5;"
            ),
            "{sql}"
        );
        // A step cannot go to itself.
        row.on_failure = Some(StepFlow::GoToStep(2));
        assert!(step_script(&admin, &editor, &step_values(&row), &flow_fields(&row)).is_err());
    }

    #[test]
    fn step_editor_checks_its_fields() {
        let admin = DefaultAdminToolsService;
        let flow = JobFlowFields::default();
        let mut missing = values();
        missing[7] = "  ".into();
        assert!(step_script(&admin, &adding(0), &missing, &flow).is_err());
        let mut retries = values();
        retries[3] = "many".into();
        assert!(step_script(&admin, &adding(0), &retries, &flow).is_err());
        // Command-line steps do not run in a database.
        let mut cmd = values();
        cmd[1] = "CmdExec".into();
        let sql = step_script(&admin, &adding(0), &cmd, &flow).unwrap();
        assert!(sql.contains("@subsystem = N'CmdExec'"), "{sql}");
        assert!(!sql.contains("@database_name"), "{sql}");
    }

    #[test]
    fn deleting_a_step_names_what_it_disturbs() {
        let admin = DefaultAdminToolsService;
        let mut steps = [
            step(1, "Extract"),
            step(2, "Load\nEXEC evil"),
            step(3, "Mail"),
        ];
        steps[0].on_failure = Some(StepFlow::GoToStep(2));
        let mut job = job();
        job.start_step_id = 2;
        let sql = step_delete_script(&admin, &job, &steps, &steps[1]).unwrap();
        assert!(
            sql.contains("sp_delete_jobstep @job_id = N'id', @step_id = 2;"),
            "{sql}"
        );
        assert!(
            sql.contains("-- Step 1 \"Extract\" goes to this step on failure."),
            "{sql}"
        );
        assert!(sql.contains("move up one number"), "{sql}");
        assert!(
            sql.contains("-- The job starts at this step. From now on"),
            "{sql}"
        );
        assert!(sql.contains("sp_help_jobstep"), "{sql}");
        // Only inside the literal the step's name is checked with.
        assert_eq!(sql.matches("\nEXEC evil").count(), 1, "{sql}");
        assert!(sql.contains("step_name = N'Load\nEXEC evil'"), "{sql}");
        assert_comments_hold(&sql);

        // The last step disturbs nothing.
        job.start_step_id = 1;
        let sql = step_delete_script(&admin, &job, &steps, &steps[2]).unwrap();
        assert!(!sql.contains("move up"), "{sql}");
        assert!(!sql.contains("-- The job starts"), "{sql}");
        assert!(step_delete_script(&admin, &job, &steps, &step(0, "all")).is_none());
    }

    #[test]
    fn start_and_schedule_scripts_escape_names() {
        let admin = DefaultAdminToolsService;
        let start = start_at_step_script(&admin, &job(), &step(2, "Load 'x'"));
        assert!(start.contains("@step_name = N'Load ''x'''"), "{start}");
        assert_comments_hold(&start);
        let mut schedule = JobScheduleRow {
            id: 7,
            name: "Daily\nDROP".into(),
            enabled: true,
            freq_type: 4,
            freq_interval: 1,
            subday_type: 1,
            subday_interval: 0,
            start_time: 0,
            attached: false,
            next_run: None,
        };
        let attach = schedule_link_script(&admin, &job(), &schedule);
        assert!(attach.contains("sp_attach_schedule"), "{attach}");
        assert!(attach.contains("@schedule_id = 7;"), "{attach}");
        assert!(!attach.contains("\nDROP\""), "{attach}");
        schedule.attached = true;
        let detach = schedule_link_script(&admin, &job(), &schedule);
        assert!(detach.contains("sp_detach_schedule"), "{detach}");
        assert!(detach.contains("@delete_unused_schedule = 0"), "{detach}");
    }

    /// msdb's default ends the job after a step, so a step added in the middle
    /// or at the end kept the others from running, or never ran itself.
    #[test]
    fn an_added_step_keeps_the_job_running_in_order() {
        let admin = DefaultAdminToolsService;
        let flow = JobFlowFields::default();
        let mut values = values();
        let mut editor = adding(3);
        editor.steps[2].on_success = Some(StepFlow::QuitWithSuccess);
        let append = step_script(&admin, &editor, &values, &flow).unwrap();
        let add = append.find("sp_add_jobstep").unwrap();
        assert!(
            append[add..].contains("@on_success_action = 1, @on_fail_action = 2;"),
            "{append}"
        );
        assert!(
            append[add..].contains(
                "sp_update_jobstep @job_id = N'7f', @step_id = 3, @on_success_action = 3;"
            ),
            "{append}"
        );
        assert!(
            append.contains("-- Step 3 \"Step 3\" is last now"),
            "{append}"
        );
        assert!(append.contains("COUNT(*) FROM @steps) <> 3"), "{append}");
        assert!(
            append.contains("step_id = 3 AND step_name = N'Step 3'"),
            "{append}"
        );
        assert_eq!(editor.flow_hints(&values, &flow).len(), 2);

        // A last step that does something else on purpose keeps doing it.
        editor.steps[2].on_success = Some(StepFlow::GoToStep(1));
        let kept = step_script(&admin, &editor, &values, &flow).unwrap();
        assert!(!kept.contains("sp_update_jobstep"), "{kept}");
        assert!(kept.contains("The script leaves that alone"), "{kept}");

        editor.steps[2].on_success = Some(StepFlow::QuitWithSuccess);
        values[STEP_POSITION] = "2".into();
        let insert = step_script(&admin, &editor, &values, &flow).unwrap();
        assert!(
            insert.contains("@on_success_action = 3, @on_fail_action = 2;"),
            "{insert}"
        );
        assert!(!insert.contains("sp_update_jobstep @"), "{insert}");
        assert_eq!(editor.flow_hints(&values, &flow).len(), 1);
        assert_comments_hold(&insert);
    }

    #[test]
    fn step_numbers_follow_the_steps_they_meant() {
        let admin = DefaultAdminToolsService;
        let mut values = values();
        values[STEP_POSITION] = "2".into();
        let mut flow = JobFlowFields {
            choice: [FLOW_GO_TO_STEP, FLOW_GO_TO_STEP],
            step: ["3".into(), "1".into()],
        };
        let mut editor = adding(3);
        editor.job.start_step_id = 3;
        let sql = step_script(&admin, &editor, &values, &flow).unwrap();
        assert!(
            sql.contains("@on_success_action = 4, @on_success_step_id = 4, @on_fail_action = 4, @on_fail_step_id = 1;"),
            "{sql}"
        );
        assert!(
            sql.contains("step 3 \"Step 3\", which is number 4"),
            "{sql}"
        );
        assert!(sql.contains("@start_step_id = 4;"), "{sql}");
        // The new step takes the start step's place.
        editor.job.start_step_id = 2;
        let sql = step_script(&admin, &editor, &values, &flow).unwrap();
        assert!(!sql.contains("@start_step_id"), "{sql}");
        flow.step[0] = "4".into();
        assert!(step_script(&admin, &editor, &values, &flow).is_err());
    }

    #[test]
    fn a_step_name_msdb_would_cut_off_is_refused() {
        let mut values = values();
        values[0] = "\u{e9}".repeat(128);
        let script = |values: &[String; 8]| {
            step_script(
                &DefaultAdminToolsService,
                &adding(2),
                values,
                &JobFlowFields::default(),
            )
        };
        assert!(script(&values).is_ok());
        values[0].push('x');
        assert_eq!(
            script(&values),
            Err(crate::localization::text(
                "explorer.sql_agent.name_too_long"
            ))
        );
    }

    /// msdb moves the targets behind the deleted step down first, and then
    /// clears the ones that now carry its number.
    #[test]
    fn steps_that_went_to_the_one_behind_a_deleted_step_still_do() {
        let mut steps: Vec<StepRow> = (1..=5).map(|id| step(id, &format!("Step {id}"))).collect();
        steps[0].on_success = Some(StepFlow::GoToStep(3));
        steps[3].on_success = Some(StepFlow::GoToStep(3));
        steps[4].on_failure = Some(StepFlow::GoToStep(3));
        steps[4].on_success = Some(StepFlow::GoToStep(4));
        let sql = step_delete_script(&DefaultAdminToolsService, &job(), &steps, &steps[1]).unwrap();
        let updates: Vec<&str> = sql
            .lines()
            .filter_map(|line| {
                line.trim()
                    .strip_prefix("EXEC @result = msdb.dbo.sp_update_jobstep ")
            })
            .collect();
        assert_eq!(
            updates,
            [
                "@job_id = N'id', @step_id = 1, @on_success_action = 4, @on_success_step_id = 2;",
                "@job_id = N'id', @step_id = 3, @on_success_action = 4, @on_success_step_id = 2;",
                "@job_id = N'id', @step_id = 4, @on_fail_action = 4, @on_fail_step_id = 2;",
            ],
            "{sql}"
        );
        assert!(
            sql.find("sp_delete_jobstep") < sql.find("sp_update_jobstep"),
            "{sql}"
        );
        for checked in [1, 2, 3, 4, 5] {
            assert!(
                sql.contains(&format!("step_id = {checked} AND step_name")),
                "{sql}"
            );
        }
        assert_comments_hold(&sql);
    }

    #[test]
    fn deleting_moves_the_start_step_and_the_new_last_step() {
        let admin = DefaultAdminToolsService;
        let steps = [step(1, "Extract"), step(2, "Load"), step(3, "Mail")];
        let mut job = job();
        job.start_step_id = 3;
        let sql = step_delete_script(&admin, &job, &steps, &steps[0]).unwrap();
        assert!(sql.contains("@start_step_id = 2;"), "{sql}");
        assert!(
            sql.contains("step_id = 1 AND step_name = N'Extract'"),
            "{sql}"
        );
        assert!(!sql.contains("sp_update_jobstep @"), "{sql}");
        // Going on to a step that is gone would fail the job.
        let sql = step_delete_script(&admin, &job, &steps, &steps[2]).unwrap();
        assert!(
            sql.contains(
                "sp_update_jobstep @job_id = N'id', @step_id = 2, @on_success_action = 1;"
            ),
            "{sql}"
        );
        assert!(sql.contains("@start_step_id = 1;"), "{sql}");
    }
}

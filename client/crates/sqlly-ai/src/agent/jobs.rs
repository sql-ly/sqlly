use serde::{Deserialize, Serialize};

use super::script::{AgentScript, ExpectedSteps, JobKey, quote_literal};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: uuid::Uuid,
    pub name: String,
    pub enabled: bool,
    pub description: String,
    pub category: String,
    pub owner: String,
    pub date_created: chrono::DateTime<chrono::Utc>,
    pub date_modified: chrono::DateTime<chrono::Utc>,
}

pub struct JobBrowser;

impl JobBrowser {
    /// Whether this connection can use SQL Agent, and the engine edition that
    /// explains a no: 4 is Express; 5, 6, 11 and 12 are the Azure and Fabric
    /// databases without an Agent; any other edition means this login cannot
    /// see msdb's Agent objects. `OBJECT_ID` is NULL for an object the login
    /// has no permission on, so a login that may only run the `sp_help_`
    /// procedures is found through one of those.
    pub fn capability_query() -> &'static str {
        "SELECT CASE \
         WHEN CAST(SERVERPROPERTY('EngineEdition') AS int) IN (4, 5, 6, 11, 12) THEN 0 \
         WHEN OBJECT_ID(N'msdb.dbo.sysjobs') IS NULL \
         AND OBJECT_ID(N'msdb.dbo.sp_help_job') IS NULL THEN 0 \
         ELSE 1 END AS sql_agent_available, \
         CAST(SERVERPROPERTY('EngineEdition') AS int) AS engine_edition"
    }

    /// Every job with what it is doing now, how it last ended and when it
    /// runs next. Only the newest Agent session's activity counts: rows of
    /// older sessions keep a start without a stop when the Agent was killed.
    pub fn list_jobs_query() -> &'static str {
        "SELECT CONVERT(nvarchar(36), j.job_id) AS job_id, j.name, j.enabled, j.description, \
         c.name AS category, SUSER_SNAME(j.owner_sid) AS owner, j.date_created, j.date_modified, \
         j.start_step_id, \
         CASE WHEN a.start_execution_date IS NOT NULL AND a.stop_execution_date IS NULL \
         THEN 1 ELSE 0 END AS is_running, \
         CONVERT(nvarchar(19), a.start_execution_date, 120) AS running_since, \
         t.last_run_date, t.last_run_time, t.last_run_outcome, t.last_run_duration, \
         CONVERT(nvarchar(19), a.next_scheduled_run_date, 120) AS next_scheduled_run, \
         n.next_run_date, n.next_run_time, \
         CONVERT(nvarchar(19), GETDATE(), 120) AS server_now \
         FROM msdb.dbo.sysjobs j \
         LEFT JOIN msdb.dbo.syscategories c ON j.category_id = c.category_id \
         LEFT JOIN msdb.dbo.sysjobservers t ON t.job_id = j.job_id AND t.server_id = 0 \
         OUTER APPLY (SELECT TOP (1) x.start_execution_date, x.stop_execution_date, \
         x.next_scheduled_run_date FROM msdb.dbo.sysjobactivity x \
         WHERE x.job_id = j.job_id \
         AND x.session_id = (SELECT MAX(s.session_id) FROM msdb.dbo.syssessions s) \
         ORDER BY x.start_execution_date DESC) a \
         OUTER APPLY (SELECT TOP (1) y.next_run_date, y.next_run_time \
         FROM msdb.dbo.sysjobschedules y \
         WHERE y.job_id = j.job_id AND y.next_run_date > 0 \
         ORDER BY y.next_run_date, y.next_run_time) n \
         ORDER BY j.name"
    }

    /// The job list for logins that hold a SQLAgent role but cannot read the
    /// msdb tables. It has no last duration.
    pub fn list_jobs_procedure() -> &'static str {
        "EXEC msdb.dbo.sp_help_job;"
    }

    /// Whether the Agent service is running (`status` 4). Needs a server
    /// permission many logins lack, so no answer means unknown, not stopped.
    pub fn agent_service_query() -> &'static str {
        "SELECT status FROM sys.dm_server_services WHERE servicename LIKE N'SQL Server Agent%'"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobDefinition {
    pub name: String,
    pub enabled: bool,
    pub description: String,
    pub owner_login: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStepDefinition {
    pub step_name: String,
    pub subsystem: String,
    pub command: String,
    pub database_name: Option<String>,
    /// What the job does when the step succeeds. `None` leaves it alone: an
    /// edited step keeps its current setting, and a new one gets msdb's
    /// default, which ends the job there reporting success. That is only right
    /// for a last step, so callers set it for any other.
    #[serde(default)]
    pub on_success: Option<StepFlow>,
    /// What the job does when the step fails; `None` as for `on_success`
    /// (a new step quits reporting failure).
    #[serde(default)]
    pub on_failure: Option<StepFlow>,
}

/// Where SQL Server Agent goes after a step finishes: `sysjobsteps`'
/// `on_success_action` / `on_fail_action` codes 1-4, with the target step of
/// code 4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepFlow {
    QuitWithSuccess,
    QuitWithFailure,
    NextStep,
    GoToStep(i32),
}

impl StepFlow {
    pub fn action_code(self) -> i32 {
        match self {
            StepFlow::QuitWithSuccess => 1,
            StepFlow::QuitWithFailure => 2,
            StepFlow::NextStep => 3,
            StepFlow::GoToStep(_) => 4,
        }
    }

    /// Read back a `sysjobsteps` action code and its step id.
    pub fn from_catalog(action: i32, step_id: i32) -> Option<StepFlow> {
        match action {
            1 => Some(StepFlow::QuitWithSuccess),
            2 => Some(StepFlow::QuitWithFailure),
            3 => Some(StepFlow::NextStep),
            4 if step_id > 0 => Some(StepFlow::GoToStep(step_id)),
            _ => None,
        }
    }

    /// `, @on_success_action = 4, @on_success_step_id = 3` (or the
    /// `@on_fail_` pair), the arguments `sp_add_jobstep` and
    /// `sp_update_jobstep` both take.
    fn arguments(self, prefix: &str) -> String {
        let mut sql = format!(", @{prefix}_action = {}", self.action_code());
        if let StepFlow::GoToStep(step_id) = self {
            sql.push_str(&format!(", @{prefix}_step_id = {step_id}"));
        }
        sql
    }
}

/// How often SQL Server Agent retries a failed step. `None` leaves the
/// setting alone, as for [`JobStepDefinition::on_success`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepRetry {
    pub attempts: Option<i32>,
    pub interval_minutes: Option<i32>,
}

fn push_step_flow(sql: &mut String, step: &JobStepDefinition) {
    if let Some(flow) = step.on_success {
        sql.push_str(&flow.arguments("on_success"));
    }
    if let Some(flow) = step.on_failure {
        sql.push_str(&flow.arguments("on_fail"));
    }
}

/// A change to one job's steps, with everything that has to change along with
/// it.
#[derive(Debug, Clone)]
pub struct StepChange<'a> {
    pub job: JobKey<'a>,
    pub expected: ExpectedSteps,
    /// Steps that have to do something else on success afterwards, such as
    /// the last one when another is added behind it.
    pub on_success: Vec<(i32, StepFlow)>,
    /// The same for what steps do on failure.
    pub on_failure: Vec<(i32, StepFlow)>,
    /// The step the job starts at once the numbers have moved. msdb moves
    /// go-to-step targets itself (all but the ones that pointed right behind
    /// a deleted step, which it clears), but not this.
    pub start_step: Option<i32>,
}

pub struct JobWriter;

impl JobWriter {
    pub fn start_job_sql(job: JobKey<'_>) -> String {
        format!("EXEC msdb.dbo.sp_start_job {};", job.argument())
    }

    /// Start a job at one of its steps instead of its start step.
    pub fn start_job_at_step_sql(job: JobKey<'_>, step_name: &str) -> String {
        format!(
            "EXEC msdb.dbo.sp_start_job {}, @step_name = {};",
            job.argument(),
            quote_literal(step_name)
        )
    }

    pub fn stop_job_sql(job: JobKey<'_>) -> String {
        format!("EXEC msdb.dbo.sp_stop_job {};", job.argument())
    }

    /// `@delete_history = 1` matches SSMS's default: removing a job clears
    /// its history rows too.
    pub fn delete_job_sql(job: JobKey<'_>) -> String {
        format!(
            "EXEC msdb.dbo.sp_delete_job {}, @delete_history = 1;",
            job.argument()
        )
    }

    /// Enable or disable a job (`sp_update_job @enabled`). Script-first like
    /// start/stop: callers put this in an editor tab for review, never run it
    /// from a dialog.
    pub fn set_job_enabled_sql(job: JobKey<'_>, enabled: bool) -> String {
        format!(
            "EXEC msdb.dbo.sp_update_job {}, @enabled = {};",
            job.argument(),
            i32::from(enabled)
        )
    }

    /// Create a job with its steps. Only the new job's id is used after
    /// sp_add_job, so a name that is already taken changes nothing.
    pub fn create_job_sql(job: &JobDefinition, steps: &[JobStepDefinition]) -> String {
        let mut add_job = format!(
            "sp_add_job @job_name = {}, @enabled = {}, @description = {}",
            quote_literal(&job.name),
            i32::from(job.enabled),
            quote_literal(&job.description)
        );
        if let Some(owner) = &job.owner_login {
            add_job.push_str(&format!(", @owner_login_name = {}", quote_literal(owner)));
        }
        add_job.push_str(", @job_id = @job_id OUTPUT");
        let mut script = AgentScript::new();
        script.declare("@job_id uniqueidentifier").call(&add_job);
        for (index, step) in steps.iter().enumerate() {
            let mut step = step.clone();
            if step.on_success.is_none() && index + 1 < steps.len() {
                step.on_success = Some(StepFlow::NextStep);
            }
            script.call(&Self::job_step_call(
                "sp_add_jobstep",
                "@job_id = @job_id",
                None,
                &step,
                StepRetry::default(),
            ));
        }
        script.call("sp_add_jobserver @job_id = @job_id");
        script.finish()
    }

    /// Edit job properties without touching its steps or schedules.
    pub fn update_job_sql(target: JobKey<'_>, job: &JobDefinition) -> String {
        let mut sql = format!(
            "EXEC msdb.dbo.sp_update_job {}, @new_name = {}, @enabled = {}, @description = {}",
            target.argument(),
            quote_literal(&job.name),
            i32::from(job.enabled),
            quote_literal(&job.description)
        );
        if let Some(owner) = &job.owner_login {
            sql.push_str(&format!(", @owner_login_name = {}", quote_literal(owner)));
        }
        sql.push(';');
        sql
    }

    /// Add a step. With `position` it goes in there and the steps from that
    /// number on move down one; without, it goes last.
    pub fn add_job_step_sql(
        change: &StepChange<'_>,
        position: Option<i32>,
        step: &JobStepDefinition,
        retry: StepRetry,
    ) -> String {
        Self::step_script(
            change,
            &Self::job_step_call(
                "sp_add_jobstep",
                &change.job.argument(),
                position,
                step,
                retry,
            ),
        )
    }

    pub fn update_job_step_sql(
        change: &StepChange<'_>,
        step_id: i32,
        step: &JobStepDefinition,
        retry: StepRetry,
    ) -> String {
        Self::step_script(
            change,
            &Self::job_step_call(
                "sp_update_jobstep",
                &change.job.argument(),
                Some(step_id),
                step,
                retry,
            ),
        )
    }

    /// `None` for a step number below 1: `sp_delete_jobstep` reads step 0 as
    /// "every step of the job".
    pub fn delete_job_step_sql(change: &StepChange<'_>, step_id: i32) -> Option<String> {
        (step_id >= 1).then(|| {
            Self::step_script(
                change,
                &format!(
                    "sp_delete_jobstep {}, @step_id = {step_id}",
                    change.job.argument()
                ),
            )
        })
    }

    fn step_script(change: &StepChange<'_>, call: &str) -> String {
        let job = change.job.argument();
        let mut script = AgentScript::new();
        script.expect_steps(change.job, &change.expected).call(call);
        for (flows, prefix) in [
            (&change.on_success, "on_success"),
            (&change.on_failure, "on_fail"),
        ] {
            for (step_id, flow) in flows {
                script.call(&format!(
                    "sp_update_jobstep {job}, @step_id = {step_id}{}",
                    flow.arguments(prefix)
                ));
            }
        }
        if let Some(start) = change.start_step {
            script.call(&format!("sp_update_job {job}, @start_step_id = {start}"));
        }
        script.finish()
    }

    fn job_step_call(
        procedure: &str,
        job_argument: &str,
        step_id: Option<i32>,
        step: &JobStepDefinition,
        retry: StepRetry,
    ) -> String {
        let mut sql = format!("{procedure} {job_argument}");
        if let Some(step_id) = step_id {
            sql.push_str(&format!(", @step_id = {}", step_id.max(1)));
        }
        sql.push_str(&format!(
            ", @step_name = {}, @subsystem = {}, @command = {}",
            quote_literal(&step.step_name),
            quote_literal(&step.subsystem),
            quote_literal(&step.command)
        ));
        if let Some(database) = &step.database_name {
            sql.push_str(&format!(", @database_name = {}", quote_literal(database)));
        }
        push_step_flow(&mut sql, step);
        if let Some(attempts) = retry.attempts {
            sql.push_str(&format!(", @retry_attempts = {}", attempts.max(0)));
        }
        if let Some(minutes) = retry.interval_minutes {
            sql.push_str(&format!(", @retry_interval = {}", minutes.max(0)));
        }
        sql
    }
}

pub struct JobReader;

impl JobReader {
    pub fn job_details_query(job_id: &str) -> String {
        format!(
            "SELECT j.job_id, j.name, j.enabled, j.description, j.start_step_id \
             FROM msdb.dbo.sysjobs j WHERE j.job_id = {}",
            quote_literal(job_id)
        )
    }

    /// `command_length` is in characters, to notice a command that arrived
    /// cut.
    pub fn job_steps_query(job_id: &str) -> String {
        format!(
            "SELECT s.step_id, s.step_name, s.subsystem, s.command, s.database_name, \
             s.on_success_action, s.on_success_step_id, s.on_fail_action, s.on_fail_step_id, \
             s.retry_attempts, s.retry_interval, s.last_run_outcome, s.last_run_date, \
             s.last_run_time, DATALENGTH(s.command) / 2 AS command_length \
             FROM msdb.dbo.sysjobsteps s WHERE s.job_id = {} ORDER BY s.step_id",
            quote_literal(job_id)
        )
    }

    /// List a job's steps, for a script the user runs.
    pub fn list_job_steps_sql(job: JobKey<'_>) -> String {
        format!("EXEC msdb.dbo.sp_help_jobstep {};", job.argument())
    }

    /// The same steps for logins that cannot read the msdb tables.
    pub fn job_steps_procedure(job_id: &str) -> String {
        format!(
            "EXEC msdb.dbo.sp_help_jobstep @job_id = {};",
            quote_literal(job_id)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new_job(name: &str) -> JobDefinition {
        JobDefinition {
            name: name.into(),
            enabled: true,
            description: String::new(),
            owner_login: None,
        }
    }

    fn sql_step(name: &str) -> JobStepDefinition {
        JobStepDefinition {
            step_name: name.into(),
            subsystem: "TSQL".into(),
            command: "SELECT 1".into(),
            database_name: None,
            on_success: None,
            on_failure: None,
        }
    }

    /// sp_add_job refuses a name in use. The steps after it must not land in
    /// the job that has the name.
    #[test]
    fn creating_a_job_never_touches_one_with_the_same_name() {
        let sql = JobWriter::create_job_sql(&new_job("Nightly"), &[sql_step("Load")]);
        assert_eq!(sql.matches("N'Nightly'").count(), 1, "{sql}");
        assert!(sql.contains("@job_id = @job_id OUTPUT"), "{sql}");
        assert!(sql.contains("sp_add_jobstep @job_id = @job_id,"), "{sql}");
        assert!(sql.contains("sp_add_jobserver @job_id = @job_id"), "{sql}");
        assert!(sql.contains("BEGIN TRANSACTION"), "{sql}");
        assert!(sql.contains("ROLLBACK TRANSACTION"), "{sql}");
    }

    /// msdb's own default ends the job after any step.
    #[test]
    fn a_new_jobs_steps_run_one_after_the_other() {
        let sql = JobWriter::create_job_sql(
            &new_job("J"),
            &[sql_step("a"), sql_step("b"), sql_step("c")],
        );
        assert_eq!(sql.matches("@on_success_action = 3").count(), 2, "{sql}");
        let last = sql.split("N'c'").nth(1).unwrap();
        assert!(!last.contains("@on_success_action = 3"), "{sql}");
    }

    #[test]
    fn job_writer_scripts_delete_with_history_cleanup() {
        let sql = JobWriter::delete_job_sql(JobKey::Name("Nightly O'Brien load"));
        assert!(sql.contains("sp_delete_job @job_name = N'Nightly O''Brien load'"));
        assert!(sql.contains("@delete_history = 1;"));
    }

    #[test]
    fn job_reader_escapes_job_id_literals() {
        let sql = JobReader::job_details_query("abc'def");
        assert!(sql.contains("N'abc''def'"));
    }

    #[test]
    fn job_writer_scripts_start_stop_and_create() {
        assert!(JobBrowser::capability_query().contains("sysjobs"));
        assert!(JobWriter::start_job_sql(JobKey::Name("Nightly Load")).contains("sp_start_job"));
        assert!(JobWriter::stop_job_sql(JobKey::Name("Nightly Load")).contains("sp_stop_job"));
        let sql = JobWriter::create_job_sql(
            &JobDefinition {
                name: "Nightly Load".to_string(),
                enabled: true,
                description: "Load O'Brien".to_string(),
                owner_login: Some("sa".to_string()),
            },
            &[JobStepDefinition {
                step_name: "run".to_string(),
                subsystem: "TSQL".to_string(),
                command: "SELECT 1".to_string(),
                database_name: Some("appdb".to_string()),
                on_success: None,
                on_failure: None,
            }],
        );
        assert!(sql.contains("sp_add_job"));
        assert!(sql.contains("Load O''Brien"));
        assert!(sql.contains("sp_add_jobstep"));
        assert!(sql.contains("sp_add_jobserver"));
    }

    fn change(job: JobKey<'_>) -> StepChange<'_> {
        StepChange {
            job,
            expected: ExpectedSteps {
                count: Some(2),
                names: vec![(2, "Load".into())],
            },
            on_success: Vec::new(),
            on_failure: Vec::new(),
            start_step: None,
        }
    }

    #[test]
    fn a_renamed_job_is_found_by_its_id() {
        let mut job = new_job("Renamed O'Brien");
        job.enabled = false;
        let update = JobWriter::update_job_sql(JobKey::Id("7f"), &job);
        assert!(
            update.starts_with("EXEC msdb.dbo.sp_update_job @job_id = N'7f', @new_name = N'Renamed O''Brien', @enabled = 0"),
            "{update}"
        );
        assert!(!update.contains("@owner_login_name"), "{update}");
    }

    #[test]
    fn step_edits_check_the_step_and_leave_unset_flow_alone() {
        let edit = JobWriter::update_job_step_sql(
            &change(JobKey::Id("7f")),
            2,
            &sql_step("Load"),
            StepRetry::default(),
        );
        let check = edit.find("step_id = 2 AND step_name = N'Load'").unwrap();
        let update = edit
            .find("sp_update_jobstep @job_id = N'7f', @step_id = 2,")
            .unwrap();
        assert!(check < update, "{edit}");
        assert!(edit.contains("THROW 50000"), "{edit}");
        assert!(!edit.contains("@on_success_action"), "{edit}");
        assert!(!edit.contains("@on_fail_action"), "{edit}");
    }

    #[test]
    fn step_flow_scripts_go_to_step_and_quit_actions() {
        let step = JobStepDefinition {
            step_name: "Load".into(),
            subsystem: "TSQL".into(),
            command: "SELECT 1".into(),
            database_name: None,
            on_success: Some(StepFlow::GoToStep(4)),
            on_failure: Some(StepFlow::QuitWithFailure),
        };
        let edit = JobWriter::update_job_step_sql(
            &change(JobKey::Name("Nightly")),
            2,
            &step,
            StepRetry::default(),
        );
        assert!(
            edit.contains(
                ", @on_success_action = 4, @on_success_step_id = 4, @on_fail_action = 2;"
            ),
            "{edit}"
        );
        let next = JobStepDefinition {
            on_success: Some(StepFlow::NextStep),
            on_failure: Some(StepFlow::GoToStep(3)),
            ..step
        };
        let create = JobWriter::create_job_sql(
            &JobDefinition {
                name: "Nightly".into(),
                enabled: true,
                description: String::new(),
                owner_login: None,
            },
            &[next],
        );
        assert!(
            create.contains("@on_success_action = 3, @on_fail_action = 4, @on_fail_step_id = 3;\n"),
            "{create}"
        );
    }

    /// Regression: a step with no flow choice scripts exactly what it did
    /// before step flow existed, and step JSON written before the fields
    /// existed still parses.
    #[test]
    fn step_without_flow_scripts_no_flow_arguments() {
        let step: JobStepDefinition = serde_json::from_str(
            r#"{"step_name":"Load","subsystem":"TSQL","command":"SELECT 1","database_name":"app"}"#,
        )
        .unwrap();
        assert_eq!(step.on_success, None);
        assert_eq!(step.on_failure, None);
        let call = JobWriter::job_step_call(
            "sp_update_jobstep",
            "@job_name = N'Nightly'",
            Some(1),
            &step,
            StepRetry::default(),
        );
        assert_eq!(
            call,
            "sp_update_jobstep @job_name = N'Nightly', @step_id = 1, \
             @step_name = N'Load', @subsystem = N'TSQL', @command = N'SELECT 1', \
             @database_name = N'app'"
        );
    }

    #[test]
    fn step_flow_reads_catalog_codes() {
        assert_eq!(
            StepFlow::from_catalog(1, 0),
            Some(StepFlow::QuitWithSuccess)
        );
        assert_eq!(
            StepFlow::from_catalog(2, 0),
            Some(StepFlow::QuitWithFailure)
        );
        assert_eq!(StepFlow::from_catalog(3, 0), Some(StepFlow::NextStep));
        assert_eq!(StepFlow::from_catalog(4, 5), Some(StepFlow::GoToStep(5)));
        assert_eq!(StepFlow::from_catalog(4, 0), None);
        assert_eq!(StepFlow::from_catalog(9, 0), None);
        assert!(JobReader::job_steps_query("x").contains("s.on_fail_step_id"));
    }

    #[test]
    fn job_list_reads_live_state_of_the_current_agent_session() {
        let sql = JobBrowser::list_jobs_query();
        assert!(
            sql.contains("MAX(s.session_id) FROM msdb.dbo.syssessions"),
            "{sql}"
        );
        assert!(sql.contains("a.stop_execution_date IS NULL"), "{sql}");
        assert!(sql.contains("y.next_run_date > 0"), "{sql}");
        // Never-run and never-scheduled jobs must stay in the list.
        assert!(!sql.contains("INNER JOIN"), "{sql}");
        assert!(!sql.contains("CROSS APPLY"), "{sql}");
    }

    #[test]
    fn starting_at_a_step_escapes_both_names() {
        assert_eq!(
            JobWriter::start_job_at_step_sql(JobKey::Name("O'Brien [x]"), "Load 'all'"),
            "EXEC msdb.dbo.sp_start_job @job_name = N'O''Brien [x]', \
             @step_name = N'Load ''all''';"
        );
    }

    #[test]
    fn deleting_a_step_never_deletes_them_all() {
        let job = change(JobKey::Name("O'Brien"));
        let sql = JobWriter::delete_job_step_sql(&job, 3).unwrap();
        assert!(
            sql.contains("sp_delete_jobstep @job_name = N'O''Brien', @step_id = 3;"),
            "{sql}"
        );
        assert_eq!(JobWriter::delete_job_step_sql(&job, 0), None);
        assert_eq!(JobWriter::delete_job_step_sql(&job, -1), None);
    }

    #[test]
    fn step_scripts_carry_position_and_retries() {
        let step = JobStepDefinition {
            step_name: "Load".into(),
            subsystem: "TSQL".into(),
            command: "SELECT 1".into(),
            database_name: None,
            on_success: Some(StepFlow::NextStep),
            on_failure: None,
        };
        let retry = StepRetry {
            attempts: Some(3),
            interval_minutes: Some(5),
        };
        let insert = JobWriter::add_job_step_sql(&change(JobKey::Name("J")), Some(2), &step, retry);
        assert!(
            insert.contains("sp_add_jobstep @job_name = N'J', @step_id = 2,"),
            "{insert}"
        );
        assert!(
            insert.contains("@on_success_action = 3, @retry_attempts = 3, @retry_interval = 5;"),
            "{insert}"
        );
        let append = JobWriter::add_job_step_sql(
            &change(JobKey::Name("J")),
            None,
            &step,
            StepRetry::default(),
        );
        assert!(
            append.contains("sp_add_jobstep @job_name = N'J', @step_name"),
            "{append}"
        );
        assert!(!append.contains("@retry_"), "{append}");
        let update = JobWriter::update_job_step_sql(
            &change(JobKey::Name("J")),
            4,
            &step,
            StepRetry::default(),
        );
        assert!(
            update.contains("sp_update_jobstep @job_name = N'J', @step_id = 4,"),
            "{update}"
        );
    }

    #[test]
    fn step_procedure_escapes_the_job_id() {
        assert_eq!(
            JobReader::job_steps_procedure("a'b"),
            "EXEC msdb.dbo.sp_help_jobstep @job_id = N'a''b';"
        );
        assert_eq!(
            JobReader::list_job_steps_sql(JobKey::Name("O'Brien")),
            "EXEC msdb.dbo.sp_help_jobstep @job_name = N'O''Brien';"
        );
    }

    #[test]
    fn a_step_change_carries_what_moves_with_it() {
        let mut append = change(JobKey::Id("7f"));
        append.on_success = vec![(2, StepFlow::NextStep)];
        append.start_step = Some(3);
        let sql =
            JobWriter::add_job_step_sql(&append, None, &sql_step("Mail"), StepRetry::default());
        let order: Vec<usize> = [
            "COUNT(*) FROM @steps) <> 2",
            "sp_add_jobstep @job_id = N'7f'",
            "sp_update_jobstep @job_id = N'7f', @step_id = 2, @on_success_action = 3",
            "sp_update_job @job_id = N'7f', @start_step_id = 3;",
            "COMMIT TRANSACTION",
        ]
        .iter()
        .map(|part| sql.find(part).unwrap_or_else(|| panic!("{part} in {sql}")))
        .collect();
        assert!(order.is_sorted(), "{sql}");
    }
}

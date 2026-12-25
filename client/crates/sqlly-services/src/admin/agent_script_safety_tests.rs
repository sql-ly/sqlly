//! What the SELECT-only gate and the audit log's masking make of every
//! SQL Agent and query profiler text the app can produce.

use std::collections::BTreeSet;

use sqlly_ai::agent::history::{HistoryFilter, RunStatus};
use sqlly_ai::agent::jobs::{JobDefinition, JobStepDefinition, StepChange, StepFlow, StepRetry};
use sqlly_ai::agent::operator::{AlertDefinition, OperatorDefinition};
use sqlly_ai::agent::schedule::ScheduleDefinition;
use sqlly_ai::agent::script::{ExpectedSteps, JobKey};
use sqlly_core::{
    ConnectionProfile, DatabaseType, SecretProvider, SecretRef, mask_statement_secrets,
    strip_statement_values,
};
use sqlly_intel::query::safety::{apply_connection_policy, classify_select_only_for};

use super::query_profiler::{
    ProfilerScope, ProfilerTemplate, ServerFilter, SessionPlan, leftover_sessions_sql,
    list_sessions_sql, read_ring_sql,
};
use crate::admin_tools::{AdminToolsService, DefaultAdminToolsService};

const ID: &str = "7f9c1d2e-0000-4000-8000-000000000001";
const SECRET: &str = "hunter2";

/// The generator's name and what it generated.
type Scripts = Vec<(&'static str, String)>;

fn step(name: &str, command: &str) -> JobStepDefinition {
    JobStepDefinition {
        step_name: name.into(),
        subsystem: "TSQL".into(),
        command: command.into(),
        database_name: Some("app".into()),
        on_success: Some(StepFlow::GoToStep(2)),
        on_failure: Some(StepFlow::QuitWithFailure),
    }
}

/// Every script that carries a step's name or command.
fn step_scripts(name: &str, command: &str) -> Scripts {
    let svc = DefaultAdminToolsService;
    let step = step(name, command);
    let job = JobDefinition {
        name: "Nightly O'Brien".into(),
        enabled: true,
        description: "Loads the warehouse".into(),
        owner_login: Some("sa".into()),
    };
    let retry = StepRetry {
        attempts: Some(3),
        interval_minutes: Some(5),
    };
    let mut scripts = vec![
        (
            "agent_create_job_sql",
            svc.agent_create_job_sql("Nightly", name, command),
        ),
        (
            "agent_create_job_full_sql",
            svc.agent_create_job_full_sql(&job, &[step.clone(), step.clone()]),
        ),
    ];
    for key in [JobKey::Id(ID), JobKey::Name("Nightly O'Brien")] {
        let plain = StepChange {
            job: key,
            expected: ExpectedSteps::default(),
            on_success: Vec::new(),
            on_failure: Vec::new(),
            start_step: None,
        };
        let full = StepChange {
            job: key,
            expected: ExpectedSteps {
                count: Some(3),
                names: vec![(2, name.into())],
            },
            on_success: vec![(1, StepFlow::NextStep)],
            on_failure: vec![(1, StepFlow::GoToStep(3))],
            start_step: Some(2),
        };
        scripts.push((
            "agent_start_job_at_step_sql",
            svc.agent_start_job_at_step_sql(key, name),
        ));
        for change in [plain, full] {
            for position in [None, Some(2)] {
                scripts.push((
                    "agent_add_job_step_sql",
                    svc.agent_add_job_step_sql(&change, position, &step, retry),
                ));
            }
            scripts.push((
                "agent_update_job_step_sql",
                svc.agent_update_job_step_sql(&change, 2, &step, StepRetry::default()),
            ));
            scripts.push((
                "agent_delete_job_step_sql",
                svc.agent_delete_job_step_sql(&change, 2).unwrap(),
            ));
        }
    }
    scripts
}

/// Every script that changes something on the server.
fn changes() -> Scripts {
    let svc = DefaultAdminToolsService;
    let mut scripts = step_scripts("Load", "SELECT 1");
    for key in [JobKey::Id(ID), JobKey::Name("Nightly O'Brien")] {
        let renamed = JobDefinition {
            name: "Renamed".into(),
            enabled: false,
            description: String::new(),
            owner_login: None,
        };
        scripts.extend([
            ("agent_start_job_sql", svc.agent_start_job_sql(key)),
            ("agent_stop_job_sql", svc.agent_stop_job_sql(key)),
            ("agent_delete_job_sql", svc.agent_delete_job_sql(key)),
            (
                "agent_update_job_sql",
                svc.agent_update_job_sql(key, &renamed),
            ),
            (
                "agent_set_job_enabled_sql",
                svc.agent_set_job_enabled_sql(key, true),
            ),
            (
                "agent_set_job_enabled_sql",
                svc.agent_set_job_enabled_sql(key, false),
            ),
            (
                "agent_attach_schedule_id_sql",
                svc.agent_attach_schedule_id_sql(key, 7),
            ),
            (
                "agent_detach_schedule_id_sql",
                svc.agent_detach_schedule_id_sql(key, 7),
            ),
        ]);
    }
    // Once, daily, weekly, monthly, monthly relative, at start, when idle.
    for freq_type in [1, 4, 8, 16, 32, 64, 128] {
        let schedule = ScheduleDefinition {
            name: "Nightly".into(),
            enabled: true,
            freq_type,
            freq_interval: 1,
            recurrence_factor: 1,
            relative_interval: 1,
            active_start_time: 20_000,
        };
        for job in [None, Some("Nightly")] {
            scripts.extend([
                (
                    "agent_create_schedule_sql",
                    svc.agent_create_schedule_sql(&schedule, job),
                ),
                (
                    "agent_update_schedule_sql",
                    svc.agent_update_schedule_sql(7, &schedule, job),
                ),
            ]);
        }
    }
    let alert = AlertDefinition {
        name: "Deadlocks".into(),
        enabled: true,
        message_id: 1205,
        severity: 0,
        delay_between_responses: 60,
    };
    for operator in [None, Some("On-call")] {
        scripts.extend([
            (
                "agent_create_alert_sql",
                svc.agent_create_alert_sql(&alert, operator),
            ),
            (
                "agent_update_alert_sql",
                svc.agent_update_alert_sql("Old", &alert, operator),
            ),
        ]);
    }
    let operator = OperatorDefinition {
        name: "On-call".into(),
        enabled: true,
        email_address: Some("oncall@example.com".into()),
    };
    scripts.extend([
        (
            "agent_delete_schedule_sql",
            svc.agent_delete_schedule_sql(7),
        ),
        (
            "agent_delete_alert_sql",
            svc.agent_delete_alert_sql("Deadlocks"),
        ),
        (
            "agent_create_operator_sql",
            svc.agent_create_operator_sql(&operator),
        ),
        (
            "agent_update_operator_sql",
            svc.agent_update_operator_sql("Old", &operator),
        ),
        (
            "agent_delete_operator_sql",
            svc.agent_delete_operator_sql("On-call"),
        ),
    ]);
    scripts
}

fn history_filters() -> Vec<HistoryFilter> {
    [None, Some(ID.to_string())]
        .into_iter()
        .flat_map(|job_id| {
            [None, Some(RunStatus::Failed)].map(|status| HistoryFilter {
                job_id: job_id.clone(),
                status,
            })
        })
        .collect()
}

/// Every list the SQL Agent window reads from msdb's tables.
fn reads() -> Scripts {
    let svc = DefaultAdminToolsService;
    let mut queries = vec![
        ("agent_capability_query", svc.agent_capability_query()),
        ("agent_service_query", svc.agent_service_query()),
        ("agent_list_jobs_query", svc.agent_list_jobs_query()),
        ("agent_job_steps_query", svc.agent_job_steps_query(ID)),
        (
            "agent_job_schedules_query",
            svc.agent_job_schedules_query(ID),
        ),
        (
            "agent_list_schedules_query",
            svc.agent_list_schedules_query(),
        ),
        (
            "agent_list_operators_query",
            svc.agent_list_operators_query(),
        ),
        ("agent_list_alerts_query", svc.agent_list_alerts_query()),
        ("agent_history_query", svc.agent_history_query(None)),
        ("agent_history_query", svc.agent_history_query(Some(ID))),
    ];
    for filter in history_filters() {
        queries.push((
            "agent_filtered_history_query",
            svc.agent_filtered_history_query(&filter),
        ));
    }
    queries
}

/// The same lists through msdb's `sp_help_` procedures.
fn procedures() -> Scripts {
    let svc = DefaultAdminToolsService;
    let mut calls = vec![
        ("agent_list_jobs_procedure", svc.agent_list_jobs_procedure()),
        (
            "agent_job_steps_procedure",
            svc.agent_job_steps_procedure(ID),
        ),
        (
            "agent_list_job_steps_sql",
            svc.agent_list_job_steps_sql(JobKey::Id(ID)),
        ),
        (
            "agent_job_schedules_procedure",
            svc.agent_job_schedules_procedure(ID),
        ),
    ];
    for filter in history_filters() {
        calls.push((
            "agent_filtered_history_procedure",
            svc.agent_filtered_history_procedure(&filter),
        ));
    }
    calls
}

fn select_only_profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "local",
        "localhost",
        "sa",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "password".to_string(),
        },
    );
    profile.block_all_but_select = true;
    profile
}

fn assert_refused(name: &str, sql: &str) {
    assert!(
        !classify_select_only_for(DatabaseType::SqlServer, sql).select_only,
        "{name} reads as SELECT-only:\n{sql}"
    );
    let error = apply_connection_policy(&select_only_profile(), sql)
        .expect_err(name)
        .to_string();
    assert!(
        error.contains("allows SELECT statements only"),
        "{name} was refused for something else: {error}"
    );
}

fn assert_allowed(name: &str, sql: &str) {
    let sent = apply_connection_policy(&select_only_profile(), sql);
    assert_eq!(
        sent.unwrap_or_else(|error| panic!("{name}: {error}\n{sql}")),
        sql
    );
}

/// A generator added to the service has to be added to the lists above.
#[test]
fn every_agent_generator_is_checked() {
    let offered: BTreeSet<&str> = include_str!("../admin_tools.rs")
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("fn agent_"))
        .filter_map(|rest| rest.split('(').next())
        // Reads a row; makes no SQL.
        .filter(|name| *name != "parse_alert_row")
        .collect();
    let checked: BTreeSet<&str> = [changes(), reads(), procedures()]
        .into_iter()
        .flatten()
        .filter_map(|(name, _)| name.strip_prefix("agent_"))
        .collect();
    assert_eq!(offered, checked);
}

#[test]
fn select_only_refuses_every_agent_script() {
    for (name, sql) in changes() {
        assert_refused(name, &sql);
    }
}

/// `EXEC` is refused whatever it calls, so a SELECT-only connection has the
/// table queries and not the procedures that stand in for them.
#[test]
fn select_only_refuses_the_agent_help_procedures() {
    for (name, sql) in procedures() {
        assert_refused(name, &sql);
    }
}

#[test]
fn select_only_allows_every_agent_list_query() {
    for (name, sql) in reads() {
        assert_allowed(name, &sql);
    }
}

#[test]
fn select_only_lets_the_profiler_look_but_not_start_or_drop_a_session() {
    for scope in [ProfilerScope::Server, ProfilerScope::Database] {
        assert_allowed("leftover_sessions_sql", &leftover_sessions_sql(scope));
        assert_allowed("list_sessions_sql", &list_sessions_sql(scope));
        assert_allowed("read_ring_sql", &read_ring_sql(scope, "SQLly_Profiler_a"));
        for template in ProfilerTemplate::ALL {
            let plan = SessionPlan::new(
                "SQLly_Profiler_a".into(),
                scope,
                template,
                &ServerFilter::default(),
            )
            .unwrap();
            assert_refused("start_sql", &plan.start_sql);
            assert_refused("drop_sql", &plan.drop_sql);
        }
    }
}

/// The text the audit log keeps under its "full" setting.
#[test]
fn audit_masking_hides_a_password_in_an_agent_step() {
    let commands = [
        "ALTER LOGIN app WITH PASSWORD = 'hunter2'",
        "CREATE LOGIN app WITH PASSWORD = N'hunter2' MUST_CHANGE, CHECK_EXPIRATION = ON",
        "EXEC sp_addlogin 'bob', 'hunter2'",
        "DECLARE @rc int; EXEC @rc = sp_password NULL, 'hunter2', 'bob'",
        "CREATE CREDENTIAL c WITH IDENTITY = 'bob', SECRET = 'hunter2'",
        "SELECT * FROM OPENROWSET('MSOLEDBSQL', 'srv';'sa';'hunter2', 'SELECT 1')",
        "dtexec /F load.dtsx /CONN \"Data Source=srv;User ID=sa;Password=hunter2;\"",
        "Invoke-Sqlcmd -ServerInstance srv -Username sa -Password 'hunter2'",
        "Invoke-Sqlcmd -ServerInstance srv -Username sa -Password hunter2 -Query x",
        "Invoke-Sqlcmd -ServerInstance srv -Username sa -Password:hunter2 -Query x",
        "curl https://bob:hunter2@files.example.com/load.csv",
        "sqlcmd -S srv -U sa -P hunter2 -i load.sql",
        "bcp app.dbo.t out t.csv -c -U sa -Phunter2",
        "osql -S srv -U sa -P \"my hunter2\" -i load.sql",
        "isql -S srv -U sa -P'hunter2'",
        "DECLARE @password nvarchar(50) = 'hunter2'",
        "DECLARE @id int = 1, @pwd varchar(max) = N'hunter2', @n int = 2",
        "INSERT INTO t VALUES (ENCRYPTBYPASSPHRASE('hunter2', 'x'))",
        "SELECT DECRYPTBYPASSPHRASE(N'hunter2', c) FROM t",
        "SELECT PWDCOMPARE('hunter2', password_hash) FROM t",
        "EXEC('DECLARE @password sysname = ''hunter2''')",
        "EXEC sp_executesql N'SELECT ENCRYPTBYPASSPHRASE(''hunter2'', c) FROM t'",
        "EXEC xp_cmdshell 'sqlcmd -S srv -P hunter2'",
        "DECLARE @pw nvarchar(50) = 'hunter2'; SET @pass = 'hunter2'",
        "$p = ConvertTo-SecureString 'hunter2' -AsPlainText -Force",
        "New-Object PSCredential('bob', (ConvertTo-SecureString \"hunter2\" -AsPlainText))",
        "net use Z: \\\\srv\\share hunter2 /user:bob",
        "net user bob hunter2 /add",
    ];
    let names = ["Reset password=hunter2", "O'Brien password='hunter2'"];
    let cases = commands
        .iter()
        .map(|command| ("Load", *command))
        .chain(names.iter().map(|name| (*name, "SELECT 1")));
    for (step_name, command) in cases {
        let mut held = 0;
        for (generator, sql) in step_scripts(step_name, command) {
            let audited = mask_statement_secrets(&sql, DatabaseType::SqlServer);
            assert!(
                !audited.contains(SECRET),
                "{generator} with {step_name} / {command}:\n{audited}"
            );
            // Only the value goes; what was done stays readable.
            for call in ["EXEC @result = msdb.dbo.", "EXEC msdb.dbo."] {
                assert_eq!(audited.matches(call).count(), sql.matches(call).count());
            }
            if sql.contains(SECRET) && sql.contains("EXEC @result = msdb.dbo.") {
                held += 1;
            }
        }
        // Two that create a job, and four adding and two editing per job key
        // at least, all in the transaction frame.
        assert!(held >= 2 + 2 * 6, "{step_name} / {command}: {held}");
    }
}

/// What holds no password: some of it is kept, and some is hidden all the
/// same because it could be one.
#[test]
fn audit_masking_of_agent_steps_without_a_password() {
    for (command, from, to) in [
        ("SELECT password_changed_at FROM users", "", ""),
        ("SELECT password FROM users WHERE id = 5", "", ""),
        ("sqlcmd -S srv -E -p1 -i load.sql", "", ""),
        ("bcp app.dbo.t out t.csv -T -c", "", ""),
        ("Get-ChildItem -Path C:\\load", "", ""),
        ("robocopy C:\\in D:\\out /PURGE", "", ""),
        // `-P` alone, whatever the program is.
        ("mkdir -P /srv/load", "-P /srv/load", "-P ***"),
        // An option starting with P next to a tool that takes `-Psecret`.
        ("bcp t out f -T; dir -Path x", "-Path x", "-P*** x"),
        // Prose that names a secret and holds a quote is no SQL.
        ("See Bob's password note", "See Bob''s password note", "***"),
    ] {
        for (generator, sql) in step_scripts("Load", command) {
            assert_eq!(
                mask_statement_secrets(&sql, DatabaseType::SqlServer),
                sql.replace(from, to),
                "{generator} with {command}"
            );
        }
    }
}

/// The text the audit log keeps under its "masked" setting: no literal at
/// all, so also passwords that nothing marks as one.
#[test]
fn audit_text_without_values_keeps_nothing_of_an_agent_step() {
    for (step_name, command) in [
        ("Load", "ALTER LOGIN app WITH PASSWORD = 'hunter2'"),
        ("Load", "sqlcmd -S srv -U sa -P hunter2 -i load.sql"),
        ("Load", "DECLARE @password nvarchar(50) = 'hunter2'"),
        ("Set sa's password to hunter2", "SELECT 1"),
    ] {
        for (generator, sql) in step_scripts(step_name, command) {
            let audited = strip_statement_values(&sql, DatabaseType::SqlServer)
                .unwrap_or_else(|| panic!("{generator} was not read:\n{sql}"));
            assert!(!audited.contains(SECRET), "{generator}:\n{audited}");
            assert!(audited.contains("msdb.dbo.sp_"), "{generator}:\n{audited}");
        }
    }
}

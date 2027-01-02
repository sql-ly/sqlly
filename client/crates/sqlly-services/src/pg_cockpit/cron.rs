//! pg_cron: jobs, run history, and the scripts that change them.
//!
//! What pg_cron can do depends on its version: run history and named jobs
//! came with 1.3, `alter_job` and jobs in other databases with 1.4, schedules
//! in seconds with 1.5, `$` for the last day of the month with 1.6.
//! <https://github.com/citusdata/pg_cron/blob/main/CHANGELOG.md>

use sqlly_core::ConnectionProfile;

use super::{ExtVersion, cell, dollar_quoted, flag, literal};
use crate::tool_read::{ErrorMask, ToolTable};

/// No row: pg_cron is not in this database. It lives in one of them. A
/// function this version does not have gives NULL for its right.
pub const VERSION_SQL: &str = "SELECT x.extversion AS version, \
(SELECT bool_or(has_function_privilege(p.oid, 'EXECUTE'))::text FROM pg_catalog.pg_proc p \
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
WHERE n.nspname = 'cron' AND p.proname = 'alter_job') AS may_alter, \
(SELECT bool_or(has_function_privilege(p.oid, 'EXECUTE'))::text FROM pg_catalog.pg_proc p \
JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
WHERE n.nspname = 'cron' AND p.proname = 'schedule_in_database') AS may_schedule_elsewhere \
FROM pg_catalog.pg_extension x WHERE x.extname = 'pg_cron'";

pub fn read_version(table: &ToolTable) -> Option<ExtVersion> {
    ExtVersion::parse(&cell(table, 0, "version")?)
}

/// The functions of pg_cron the server said this role may not execute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MissingRights {
    /// `cron.alter_job`, which an edit, a pause and a resume call.
    pub alter_job: bool,
    /// `cron.schedule_in_database`, for a new job in another database.
    pub schedule_in_database: bool,
}

pub fn read_missing_rights(table: &ToolTable) -> MissingRights {
    let missing = |name| matches!(cell(table, 0, name).as_deref(), Some("false" | "f"));
    MissingRights {
        alter_job: missing("may_alter"),
        schedule_in_database: missing("may_schedule_elsewhere"),
    }
}

/// The same connection, in another database of the server.
pub fn in_database(profile: &ConnectionProfile, database: &str) -> ConnectionProfile {
    let mut profile = profile.clone();
    profile.database = Some(database.to_string());
    profile
}

pub fn has_history(version: ExtVersion) -> bool {
    version >= ExtVersion(1, 3)
}

/// Runs looked at for the last run of every job.
pub const RECENT_RUNS: usize = 5_000;
/// Runs looked at for the history of one job: the table has no index on it.
pub const SEARCHED_RUNS: usize = 100_000;
/// Runs listed.
pub const LISTED_RUNS: usize = 200;

pub fn jobs_sql(version: ExtVersion) -> String {
    let active = if version >= ExtVersion(1, 1) {
        "j.active::text"
    } else {
        "'true'"
    };
    let (name, last, join) = if has_history(version) {
        (
            "j.jobname::text",
            "l.status AS last_status, l.start_time::text AS last_start",
            format!(
                " LEFT JOIN (SELECT DISTINCT ON (r.jobid) r.jobid, r.status, r.start_time FROM \
                 (SELECT d.jobid, d.runid, d.status, d.start_time FROM cron.job_run_details d \
                 ORDER BY d.runid DESC LIMIT {RECENT_RUNS}) r ORDER BY r.jobid, r.runid DESC) l \
                 ON l.jobid = j.jobid"
            ),
        )
    } else {
        (
            "NULL::text",
            "NULL::text AS last_status, NULL::text AS last_start",
            String::new(),
        )
    };
    format!(
        "SELECT j.jobid::text AS id, {name} AS name, j.schedule AS schedule, \
         j.command AS command, j.database AS db, j.username AS role_name, \
         {active} AS active, {last} FROM cron.job j{join} ORDER BY j.jobid"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CronJob {
    pub id: i64,
    pub name: Option<String>,
    pub schedule: String,
    pub command: String,
    pub database: String,
    pub role: String,
    pub active: bool,
    pub last_status: Option<String>,
    pub last_start: Option<String>,
}

pub fn read_jobs(table: &ToolTable) -> Vec<CronJob> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(CronJob {
                id: cell(table, row, "id")?.parse().ok()?,
                name: cell(table, row, "name").filter(|name| !name.is_empty()),
                schedule: cell(table, row, "schedule")?,
                command: cell(table, row, "command").unwrap_or_default(),
                database: cell(table, row, "db").unwrap_or_default(),
                role: cell(table, row, "role_name").unwrap_or_default(),
                active: flag(table, row, "active"),
                last_status: cell(table, row, "last_status"),
                last_start: cell(table, row, "last_start"),
            })
        })
        .collect()
}

pub fn runs_sql(job: i64) -> String {
    format!(
        "SELECT r.status AS status, r.start_time::text AS started, \
         (EXTRACT(EPOCH FROM (r.end_time - r.start_time)) * 1000)::float8 AS duration_ms, \
         r.return_message AS message, r.command AS command FROM \
         (SELECT d.* FROM cron.job_run_details d ORDER BY d.runid DESC LIMIT {SEARCHED_RUNS}) r \
         WHERE r.jobid = {job} ORDER BY r.runid DESC LIMIT {LISTED_RUNS}"
    )
}

#[derive(Clone, Debug, PartialEq)]
pub struct CronRun {
    pub status: String,
    pub started: Option<String>,
    /// `None` while it runs, or when it never ended.
    pub duration_ms: Option<f64>,
    pub message: String,
}

/// An error message may quote values of the tables the job reads, so it goes
/// through the masking rules. A job can read more than its command names, such
/// as in a procedure or a trigger.
pub fn read_runs(table: &ToolTable, mask: &ErrorMask) -> Vec<CronRun> {
    (0..table.rows.len())
        .map(|row| CronRun {
            status: cell(table, row, "status").unwrap_or_default(),
            started: cell(table, row, "started"),
            duration_ms: table.number(row, &["duration_ms"]),
            message: mask.text_of_any_read(
                &cell(table, row, "command").unwrap_or_default(),
                &cell(table, row, "message").unwrap_or_default(),
            ),
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JobDraft {
    /// May be empty for a job in pg_cron's own database.
    pub name: String,
    pub schedule: String,
    pub command: String,
    pub database: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobProblem {
    NoCommand,
    NoDatabase,
    BadSchedule,
    /// The installed pg_cron is older than this.
    NeedsVersion(u32, u32),
    /// `cron.schedule` with the name of a job replaces that job.
    NameTaken,
    /// `schedule_in_database` takes no job without one.
    NameNeeded,
}

pub fn check_schedule(schedule: &str, version: ExtVersion) -> Result<(), JobProblem> {
    let schedule = schedule.trim().to_ascii_lowercase();
    let needs = |minor| {
        if version < ExtVersion(1, minor) {
            Err(JobProblem::NeedsVersion(1, minor))
        } else {
            Ok(())
        }
    };
    const WORDS: [&str; 8] = [
        "@reboot",
        "@yearly",
        "@annually",
        "@monthly",
        "@weekly",
        "@daily",
        "@midnight",
        "@hourly",
    ];
    if WORDS.contains(&schedule.as_str()) {
        return Ok(());
    }
    let fields: Vec<&str> = schedule.split_whitespace().collect();
    if let [count, "second" | "seconds"] = fields[..] {
        return match count.parse::<u32>() {
            Ok(1..=59) => needs(5),
            _ => Err(JobProblem::BadSchedule),
        };
    }
    let [minute, hour, day, month, weekday] = fields[..] else {
        return Err(JobProblem::BadSchedule);
    };
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    let last_day = day == "$";
    let valid = field_is_valid(minute, 0, 59, &[])
        && field_is_valid(hour, 0, 23, &[])
        && (last_day || field_is_valid(day, 1, 31, &[]))
        && field_is_valid(month, 1, 12, &MONTHS)
        && field_is_valid(weekday, 0, 7, &DAYS);
    match (valid, last_day) {
        (false, _) => Err(JobProblem::BadSchedule),
        (true, true) => needs(6),
        (true, false) => Ok(()),
    }
}

fn field_is_valid(field: &str, low: u32, high: u32, names: &[&str]) -> bool {
    let value = |text: &str| {
        names.contains(&text)
            || (text.bytes().all(|b| b.is_ascii_digit())
                && text.parse().is_ok_and(|n: u32| (low..=high).contains(&n)))
    };
    field.split(',').all(|part| {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, Some(step)),
            None => (part, None),
        };
        let step_ok = step.is_none_or(|step| step.parse::<u32>().is_ok_and(|n| n > 0));
        let range_ok = range == "*"
            || match range.split_once('-') {
                Some((from, to)) => value(from) && value(to),
                None => value(range),
            };
        step_ok && range_ok
    })
}

/// Where a job is defined and with what.
#[derive(Clone, Copy, Debug)]
pub struct CronHome<'a> {
    pub version: ExtVersion,
    /// The database pg_cron is installed in.
    pub database: &'a str,
}

fn check(draft: &JobDraft, home: CronHome<'_>) -> Result<(), JobProblem> {
    if draft.command.trim().is_empty() {
        return Err(JobProblem::NoCommand);
    }
    if draft.database.is_empty() {
        return Err(JobProblem::NoDatabase);
    }
    check_schedule(&draft.schedule, home.version)
}

/// `existing` guards the name: a taken one would replace that job.
pub fn create_script(
    draft: &JobDraft,
    home: CronHome<'_>,
    existing: &[CronJob],
) -> Result<String, JobProblem> {
    check(draft, home)?;
    let name = draft.name.trim();
    let elsewhere = draft.database != home.database;
    if !name.is_empty() && home.version < ExtVersion(1, 3) {
        return Err(JobProblem::NeedsVersion(1, 3));
    }
    if elsewhere && home.version < ExtVersion(1, 4) {
        return Err(JobProblem::NeedsVersion(1, 4));
    }
    if elsewhere && name.is_empty() {
        return Err(JobProblem::NameNeeded);
    }
    if existing.iter().any(|job| job.name.as_deref() == Some(name)) {
        return Err(JobProblem::NameTaken);
    }
    let schedule = literal(draft.schedule.trim());
    let command = dollar_quoted(&draft.command);
    Ok(if elsewhere {
        format!(
            "SELECT cron.schedule_in_database({}, {schedule}, {command}, {});\n",
            literal(name),
            literal(&draft.database)
        )
    } else if name.is_empty() {
        format!("SELECT cron.schedule({schedule}, {command});\n")
    } else {
        format!(
            "SELECT cron.schedule({}, {schedule}, {command});\n",
            literal(name)
        )
    })
}

/// `Ok(None)` when nothing changed. A job keeps its name: pg_cron has no way
/// to change it.
pub fn edit_script(
    job: &CronJob,
    draft: &JobDraft,
    home: CronHome<'_>,
) -> Result<Option<String>, JobProblem> {
    check(draft, home)?;
    let schedule = draft.schedule.trim();
    let mut changes = Vec::new();
    if schedule != job.schedule {
        changes.push(format!("schedule := {}", literal(schedule)));
    }
    if draft.command != job.command {
        changes.push(format!("command := {}", dollar_quoted(&draft.command)));
    }
    let moves = draft.database != job.database;
    if moves {
        changes.push(format!("database := {}", literal(&draft.database)));
    }
    if changes.is_empty() {
        return Ok(None);
    }
    if home.version >= ExtVersion(1, 4) {
        return Ok(Some(format!(
            "SELECT cron.alter_job({}, {});\n",
            job.id,
            changes.join(", ")
        )));
    }
    if moves {
        return Err(JobProblem::NeedsVersion(1, 4));
    }
    // cron.schedule would make a new job for the wrong role or database, and
    // an update keeps the job's number and its history.
    let mut sets = Vec::new();
    if schedule != job.schedule {
        sets.push(format!("schedule = {}", literal(schedule)));
    }
    if draft.command != job.command {
        sets.push(format!("command = {}", dollar_quoted(&draft.command)));
    }
    Ok(Some(format!(
        "UPDATE cron.job SET {} WHERE jobid = {};\n",
        sets.join(", "),
        job.id
    )))
}

pub fn active_script(
    job: &CronJob,
    active: bool,
    version: ExtVersion,
) -> Result<String, JobProblem> {
    if version >= ExtVersion(1, 4) {
        Ok(format!(
            "SELECT cron.alter_job({}, active := {active});\n",
            job.id
        ))
    } else if version >= ExtVersion(1, 1) {
        Ok(format!(
            "UPDATE cron.job SET active = {active} WHERE jobid = {};\n",
            job.id
        ))
    } else {
        Err(JobProblem::NeedsVersion(1, 1))
    }
}

pub fn unschedule_script(job: &CronJob) -> String {
    let name = job.name.as_deref().unwrap_or("").replace(['\n', '\r'], " ");
    format!("-- {name}\nSELECT cron.unschedule({}::bigint);\n", job.id)
}

/// pg_cron never cleans its history up.
pub const PURGE_SCRIPT: &str = "DELETE FROM cron.job_run_details WHERE end_time < now() - interval '7 days';\n\n\
-- Or every day at noon:\n\
-- SELECT cron.schedule('delete-job-run-details', '0 12 * * *',\n\
--   $$DELETE FROM cron.job_run_details WHERE end_time < now() - interval '7 days'$$);\n";

#[cfg(test)]
mod tests {
    use super::super::test_support::{assert_read, table};
    use super::*;

    const NEW: ExtVersion = ExtVersion(1, 6);

    fn home(version: ExtVersion) -> CronHome<'static> {
        CronHome {
            version,
            database: "postgres",
        }
    }

    fn job() -> CronJob {
        read_jobs(&table(
            &["id", "name", "schedule", "command", "db", "active"],
            &[&[
                Some("7"),
                Some("nightly"),
                Some("0 3 * * *"),
                Some("VACUUM"),
                Some("postgres"),
                Some("true"),
            ]],
        ))
        .remove(0)
    }

    fn draft() -> JobDraft {
        JobDraft {
            name: "it's".into(),
            schedule: " 0 3 * * * ".into(),
            command: "SELECT $$x$$, $job$y$job$".into(),
            database: "postgres".into(),
        }
    }

    #[test]
    fn reads_fit_the_installed_version() {
        for version in [ExtVersion(1, 0), ExtVersion(1, 2), ExtVersion(1, 3), NEW] {
            assert_read(&jobs_sql(version));
        }
        assert!(!jobs_sql(ExtVersion(1, 2)).contains("job_run_details"));
        assert!(!jobs_sql(ExtVersion(1, 0)).contains("j.active"));
        assert_read(&runs_sql(7));
        assert_read(VERSION_SQL);
    }

    #[test]
    fn a_message_of_a_run_shows_no_stored_value() {
        use crate::tool_read::test_support::mask_of;
        let said = "ERROR:  invalid input syntax for type integer: \"hunter2\"";
        for command in ["CALL nightly()", "SELECT nightly()", "VACUUM"] {
            let runs = table(
                &["status", "command", "message"],
                &[&[Some("failed"), Some(command), Some(said)]],
            );
            let message = read_runs(&runs, &mask_of("tax_no")).remove(0).message;
            assert!(!message.contains("hunter2"), "{command}: {message}");
            assert!(message.contains("invalid input syntax"), "{message}");
        }
    }

    #[test]
    fn a_right_is_missing_only_when_the_server_says_so() {
        let rights = |alter, elsewhere| {
            read_missing_rights(&table(
                &["version", "may_alter", "may_schedule_elsewhere"],
                &[&[Some("1.6"), alter, elsewhere]],
            ))
        };
        assert_eq!(rights(None, None), MissingRights::default());
        assert_eq!(rights(Some("true"), None), MissingRights::default());
        let missing = rights(Some("false"), Some("true"));
        assert!(missing.alter_job && !missing.schedule_in_database);
        assert!(rights(None, Some("false")).schedule_in_database);
    }

    #[test]
    fn schedules_are_checked_against_the_version() {
        for good in [
            "* * * * *",
            "*/5 0-6,22 1 jan-mar MON",
            "@Daily",
            "0 0 1,15 * 7",
        ] {
            assert_eq!(check_schedule(good, ExtVersion(1, 0)), Ok(()), "{good}");
        }
        for bad in [
            "",
            "* * * *",
            "60 * * * *",
            "* * 0 * *",
            "*/0 * * * *",
            "0 seconds",
            "1; x",
        ] {
            assert_eq!(
                check_schedule(bad, NEW),
                Err(JobProblem::BadSchedule),
                "{bad}"
            );
        }
        assert_eq!(check_schedule("30 seconds", NEW), Ok(()));
        assert_eq!(
            check_schedule("30 seconds", ExtVersion(1, 4)),
            Err(JobProblem::NeedsVersion(1, 5))
        );
        assert_eq!(
            check_schedule("0 0 $ * *", ExtVersion(1, 5)),
            Err(JobProblem::NeedsVersion(1, 6))
        );
    }

    #[test]
    fn a_new_job_never_replaces_another_and_keeps_its_command_whole() {
        assert_eq!(
            create_script(&draft(), home(NEW), &[]).unwrap(),
            "SELECT cron.schedule('it''s', '0 3 * * *', $job1$SELECT $$x$$, $job$y$job$$job1$);\n"
        );
        let mut taken = draft();
        taken.name = "nightly".into();
        assert_eq!(
            create_script(&taken, home(NEW), &[job()]),
            Err(JobProblem::NameTaken)
        );
        let mut elsewhere = draft();
        elsewhere.database = "app".into();
        assert!(
            create_script(&elsewhere, home(NEW), &[])
                .unwrap()
                .starts_with("SELECT cron.schedule_in_database('it''s'")
        );
        assert_eq!(
            create_script(&elsewhere, home(ExtVersion(1, 3)), &[]),
            Err(JobProblem::NeedsVersion(1, 4))
        );
        elsewhere.name.clear();
        assert_eq!(
            create_script(&elsewhere, home(NEW), &[]),
            Err(JobProblem::NameNeeded)
        );
    }

    #[test]
    fn an_edit_sends_only_what_changed() {
        let job = job();
        let mut draft = JobDraft {
            name: "nightly".into(),
            schedule: job.schedule.clone(),
            command: job.command.clone(),
            database: job.database.clone(),
        };
        assert_eq!(edit_script(&job, &draft, home(NEW)), Ok(None));
        draft.schedule = "@hourly".into();
        assert_eq!(
            edit_script(&job, &draft, home(NEW)).unwrap().unwrap(),
            "SELECT cron.alter_job(7, schedule := '@hourly');\n"
        );
        assert_eq!(
            edit_script(&job, &draft, home(ExtVersion(1, 3)))
                .unwrap()
                .unwrap(),
            "UPDATE cron.job SET schedule = '@hourly' WHERE jobid = 7;\n"
        );
        assert_eq!(
            active_script(&job, false, NEW).unwrap(),
            "SELECT cron.alter_job(7, active := false);\n"
        );
    }

    #[test]
    fn a_job_name_cannot_leave_its_comment() {
        let mut job = job();
        job.name = Some("x\nDROP TABLE t; --".into());
        assert_eq!(unschedule_script(&job).lines().count(), 2);
    }
}

//! Handing a job to this computer's own scheduler. The entry only starts
//! `jobs run --scheduled`, which works out itself whether a time has come.

use std::path::Path;

use chrono::Utc;

use super::file::JobsFile;
use super::install::{self, Backend, OsJob};
use super::store::{Installed, NAMES, Store, job_id, run_command};
use super::{consent, timing};

pub struct Plan {
    pub entry: OsJob,
    pub installed: Installed,
}

/// `file` is absolute: the scheduler starts jobs from another folder.
pub fn plan(
    program: &str,
    file: &Path,
    name: &str,
    jobs: &JobsFile,
    backend: Backend,
) -> Result<Plan, String> {
    let job = jobs.job(name)?;
    let schedule = job
        .schedule
        .as_ref()
        .ok_or_else(|| format!("job '{name}' has no schedule in the file"))?;
    // Schedulers read lines: a line break in a path would start a new one.
    let place = file.display().to_string();
    if program.chars().chain(place.chars()).any(char::is_control) {
        return Err("the path of the jobs file or of this program has a control character".into());
    }
    let folder = super::file::folder(file);
    if let Some(why) = consent::refusal(job, folder)? {
        return Err(why);
    }
    let approved = Some(consent::approval(jobs, job, folder)?);
    let cron = schedule.cron()?;
    let tz = schedule.tz.clone();
    let now = Utc::now();
    if timing::next_after(&cron, tz.as_deref(), now).is_none() {
        return Err("the schedule never comes due".into());
    }
    let command = run_command(program, file, name);
    let attempts = u64::from(job.retry.attempts) + 1;
    let waits: u64 = timing::retry_delays(job.retry)
        .iter()
        .map(std::time::Duration::as_secs)
        .sum();
    let longest = job
        .timeout_seconds
        .saturating_mul(attempts)
        .saturating_add(waits);
    Ok(Plan {
        entry: OsJob {
            names: NAMES,
            id: job_id(file, name),
            description: format!("SQLLY job {name}"),
            every_minute: timing::meets_clock_change(&cron, tz.as_deref(), now),
            cron,
            tz: tz.clone(),
            created_at: now,
            run: command.clone(),
            tick: command,
            run_at_load: true,
            limit_hours: (longest / 3600 + 1).min(720),
        },
        installed: Installed {
            id: job_id(file, name),
            file: file.to_path_buf(),
            job: name.to_string(),
            cron: schedule.cron.clone(),
            tz,
            backend,
            at: now,
            approved,
        },
    })
}

/// Install the entry, replacing an earlier one also in another scheduler.
pub fn install(store: &Store, plan: Plan) -> Result<(), String> {
    let installed = plan.installed;
    let before = store.find_installed(&installed.file, &installed.job)?;
    if let Some(old) = &before
        && (old.backend != installed.backend || entry_id(old) != installed.id)
    {
        install::uninstall(NAMES, &entry_id(old), old.backend)?;
    }
    let logs = store.logs();
    std::fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
    // Remembered first: an entry the scheduler has and SQLly does not know
    // of could not be removed again.
    store.add_installed(installed.clone())?;
    // Times before `installed.at` are never due, so the entry may start its
    // first run before this returns.
    if let Err(e) = install::install(&plan.entry, installed.backend, &logs) {
        match before {
            Some(old) if old.backend == installed.backend => store.add_installed(old)?,
            _ => store.remove_installed(&installed.file, &installed.job)?,
        }
        return Err(e);
    }
    Ok(())
}

/// The scheduler's name for an entry, also when its file is gone.
fn entry_id(entry: &Installed) -> String {
    if entry.id.is_empty() {
        job_id(&entry.file, &entry.job)
    } else {
        entry.id.clone()
    }
}

/// An edit made with SQLly on this computer needs no second acceptance: the
/// jobs whose old form was accepted stay accepted in their new one. New work
/// that changes data still needs its own consent.
pub fn keep_accepted(
    store: &Store,
    file: &Path,
    before: &JobsFile,
    after: &JobsFile,
) -> Result<(), String> {
    let folder = super::file::folder(file);
    for mut entry in store.installed()? {
        if job_id(&entry.file, &entry.job) != job_id(file, &entry.job) {
            continue;
        }
        let (Ok(old), Ok(new)) = (before.job(&entry.job), after.job(&entry.job)) else {
            continue;
        };
        // A script that cannot be read now was not accepted either.
        let was = consent::approval(before, old, folder).ok();
        let is = consent::approval(after, new, folder).ok();
        if was.is_some() && entry.approved == was && is != was {
            entry.approved = is;
            store.add_installed(entry)?;
        }
    }
    Ok(())
}

/// `false` when the job was not scheduled.
pub fn remove(store: &Store, file: &Path, name: &str) -> Result<bool, String> {
    let Some(old) = store.find_installed(file, name)? else {
        return Ok(false);
    };
    install::uninstall(NAMES, &entry_id(&old), old.backend)?;
    store.remove_installed(file, name)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::Task;
    use crate::jobs::file::{Job, Schedule};

    fn jobs(name: &str, task: Task) -> JobsFile {
        let mut job = Job::new(task);
        job.connection = Some("Dev".into());
        job.schedule = Some(Schedule {
            cron: "0 7 * * *".into(),
            tz: Some("UTC".into()),
            missed: crate::jobs::file::Missed::RunOnce,
        });
        let mut file = JobsFile::parse("version = 1").unwrap();
        file.jobs.insert(name.into(), job);
        file
    }

    fn query(sql: &str) -> Task {
        Task::Query {
            sql: Some(sql.into()),
            file: None,
        }
    }

    #[test]
    fn the_entry_starts_a_scheduled_run_of_this_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a b.toml");
        let jobs = jobs("late", query("select 1"));
        let plan = plan("sqlly-cli", &file, "late", &jobs, Backend::Cron).unwrap();
        assert_eq!(plan.entry.run.args.last().unwrap(), "--scheduled");
        assert!(plan.entry.run.args.contains(&file.display().to_string()));
        assert!(plan.installed.approved.is_some());
        assert_eq!(plan.installed.id, plan.entry.id);
    }

    #[test]
    fn a_path_cannot_add_a_line_to_a_crontab() {
        let jobs = jobs("late", query("select 1"));
        let file = Path::new("/tmp/a\n* * * * * evil/sqlly-jobs.toml");
        assert!(plan("sqlly-cli", file, "late", &jobs, Backend::Cron).is_err());
    }

    #[test]
    fn an_entry_keeps_its_name_when_its_file_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sqlly-jobs.toml");
        let jobs = jobs("late", query("select 1"));
        let mut entry = plan("sqlly-cli", &file, "late", &jobs, Backend::Cron)
            .unwrap()
            .installed;
        entry.id = "late-0123456789".into();
        assert_eq!(entry_id(&entry), "late-0123456789");
    }

    #[test]
    fn an_edit_made_here_stays_accepted_and_one_made_elsewhere_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("data"));
        let file = dir.path().join("sqlly-jobs.toml");
        let one = jobs("late", query("select 1"));
        let two = jobs("late", query("select 2"));
        let three = jobs("late", query("select 3"));
        let entry = plan("sqlly-cli", &file, "late", &one, Backend::Cron)
            .unwrap()
            .installed;
        store.add_installed(entry).unwrap();
        let refused = |jobs: &JobsFile| {
            let entry = store.find_installed(&file, "late").unwrap();
            consent::unaccepted(jobs, &jobs.jobs["late"], dir.path(), entry.as_ref())
                .unwrap()
                .is_some()
        };
        keep_accepted(&store, &file, &one, &two).unwrap();
        assert!(!refused(&two));
        // Pulled from elsewhere, then edited here: not what was accepted.
        keep_accepted(&store, &file, &three, &one).unwrap();
        assert!(refused(&one));
    }

    #[test]
    fn a_change_nobody_allowed_cannot_be_scheduled() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.sql"), "delete from x").unwrap();
        let script = Task::SqlFile {
            file: "a.sql".into(),
            options: vec![],
        };
        let file = dir.path().join("jobs.toml");
        let jobs = jobs("clean", script);
        assert!(plan("sqlly-cli", &file, "clean", &jobs, Backend::Cron).is_err());
    }
}

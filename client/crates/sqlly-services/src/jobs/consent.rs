//! Consent to change data. It names who allowed it, when, and a fingerprint
//! of the exact work, so a later edit of the task, its SQL file, its
//! connection or its parameters needs a new consent.

use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::Task;
use super::condition::hex;
use super::file::{Job, JobsFile};
use super::store::Installed;
use crate::script_runner::sqlcmd_files::{SqlcmdFiles, decode};
use sqlly_lang::sqlcmd::IncludeSource;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Consent {
    pub by: String,
    pub at: DateTime<Utc>,
    pub sha256: String,
}

const SQLCMD: &str = "--sqlcmd";

/// The words of a task that may name files or options.
fn words(job: &Job) -> &[String] {
    match &job.task {
        Task::Command { args } => args,
        Task::SqlFile { options, .. } | Task::Dump { options, .. } => options,
        Task::Query { .. } | Task::Export { .. } => &[],
    }
}

/// The files a SQLCMD script includes with `:r`, and those they include, as
/// (name as written, text). One that cannot be read now is an error: nobody could say
/// what it will hold.
pub fn included(job: &Job, folder: &Path) -> Result<Vec<(String, String)>, String> {
    let mut found = Vec::new();
    if !words(job).iter().any(|word| word == SQLCMD) {
        return Ok(found);
    }
    let named = words(job).iter().map(|word| {
        word.split_once('=')
            .map_or(word.as_str(), |(_, value)| value)
    });
    let scripts = job
        .task
        .sql_file()
        .map(|file| folder.join(file))
        .into_iter()
        .chain(
            named
                .filter(|name| !name.is_empty())
                .map(|name| folder.join(name)),
        )
        .filter(|path| path.is_file());
    let mut seen = BTreeSet::new();
    for script in scripts {
        let failed = |e: std::io::Error| format!("cannot read {}: {e}", script.display());
        let main = std::fs::canonicalize(&script).map_err(failed)?;
        // Another file of the command need not be a script, or text.
        let Some(text) = decode(&std::fs::read(&main).map_err(failed)?) else {
            continue;
        };
        let mut files = SqlcmdFiles::new(Some(&main));
        let mut open = vec![(main.display().to_string(), text)];
        while let Some((from, text)) = open.pop() {
            for name in text.lines().filter_map(include_name) {
                if name.contains("$(") {
                    return Err(format!(
                        "{from} includes a file through a variable ({name}); a job needs its plain name"
                    ));
                }
                let (path, text) = files.read(Some(&from), &name).map_err(|e| {
                    format!(
                        "{from} includes {name}, which cannot be read: {}",
                        e.fallback()
                    )
                })?;
                if seen.insert(path.clone()) {
                    found.push((name, text.clone()));
                    open.push((path, text));
                }
            }
        }
    }
    Ok(found)
}

/// The file a `:r` line names.
fn include_name(line: &str) -> Option<String> {
    let text = line.trim();
    let end = text.find(|c: char| c.is_whitespace() || c == '(')?;
    let (word, rest) = (&text[..end], text[end..].trim());
    if !word.eq_ignore_ascii_case(":r") {
        return None;
    }
    let quoted = rest
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'));
    Some(quoted.map_or_else(|| rest.to_string(), |name| name.replace("\"\"", "\"")))
}

/// The work of `job` as one hash, including the content of every file it
/// names.
pub fn fingerprint(job: &Job, folder: &Path) -> Result<String, String> {
    digest(job, folder, true)
}

fn digest(job: &Job, folder: &Path, named_files: bool) -> Result<String, String> {
    let mut hash = Sha256::new();
    let mut part = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    let settings = serde_json::to_vec(&(&job.task, &job.connection, &job.database, &job.params))
        .map_err(|e| e.to_string())?;
    part(&settings);
    if let Some(file) = job.task.sql_file() {
        let path = folder.join(file);
        let text =
            std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        part(&text);
    }
    if !named_files {
        return Ok(hex(&hash.finalize()));
    }
    // `run-file --file x.sql`, `--config=x.toml`: what the command reads.
    for word in words(job) {
        let name = word
            .split_once('=')
            .map_or(word.as_str(), |(_, value)| value);
        let path = folder.join(name);
        if !name.is_empty() && path.is_file() {
            let bytes =
                std::fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
            part(name.as_bytes());
            part(&bytes);
        }
    }
    for (name, text) in included(job, folder)? {
        part(name.as_bytes());
        part(text.as_bytes());
    }
    Ok(hex(&hash.finalize()))
}

/// The job as someone at this computer accepts it by scheduling it: the work,
/// and where its results go.
pub fn approval(file: &JobsFile, job: &Job, folder: &Path) -> Result<String, String> {
    // A command that only reads may write a file it names (a report).
    let work = digest(job, folder, job.task.changes())?;
    let channels: Vec<_> = job
        .deliver
        .iter()
        .map(|name| (name, file.channels.get(name)))
        .collect();
    let all =
        serde_json::to_vec(&(work, channels, job.attach_output)).map_err(|e| e.to_string())?;
    Ok(hex(&Sha256::digest(&all)))
}

/// SQL as it appears in the audit trail.
pub fn sql_hash(sql: &str) -> String {
    hex(&Sha256::digest(sql.as_bytes()))
}

/// Why `job` may not change data now, or `None`.
pub fn refusal(job: &Job, folder: &Path) -> Result<Option<String>, String> {
    if !job.task.changes() {
        return Ok(None);
    }
    let Some(consent) = &job.consent else {
        return Ok(Some(
            "this job can change data and nobody has allowed that yet (jobs allow-changes)".into(),
        ));
    };
    let current = fingerprint(job, folder)?;
    if consent.sha256 != current {
        return Ok(Some(
            "the job was changed after its changes were allowed; look at it and allow it again (jobs allow-changes)"
                .into(),
        ));
    }
    Ok(None)
}

/// Why a scheduled run of `job` may not go on, or `None`. The file may come
/// from someone else (a shared repository), so an edit, even with a matching
/// new consent in it, is refused until this computer's user schedules it
/// again. A read that something else than `jobs schedule` starts has no entry
/// here and may run.
pub fn unaccepted(
    file: &JobsFile,
    job: &Job,
    folder: &Path,
    entry: Option<&Installed>,
) -> Result<Option<String>, String> {
    let accepted = match entry {
        Some(entry) => entry.approved.as_deref() == Some(approval(file, job, folder)?.as_str()),
        None => !job.task.changes(),
    };
    Ok((!accepted).then(|| {
        "the job is not the one that was scheduled on this computer; schedule it again to accept it"
            .into()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(folder: &Path) -> Job {
        std::fs::write(folder.join("a.sql"), "delete from x where old").unwrap();
        let mut job = Job::new(Task::SqlFile {
            file: "a.sql".into(),
            options: vec![],
        });
        job.connection = Some("Dev".into());
        job
    }

    fn allow(job: &mut Job, folder: &Path) {
        job.consent = Some(Consent {
            by: "ann".into(),
            at: Utc::now(),
            sha256: fingerprint(job, folder).unwrap(),
        });
    }

    #[test]
    fn consent_covers_only_the_work_that_was_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mut allowed = job(dir.path());
        assert!(refusal(&allowed, dir.path()).unwrap().is_some());
        allow(&mut allowed, dir.path());
        assert_eq!(refusal(&allowed, dir.path()), Ok(None));

        let mut elsewhere = allowed.clone();
        elsewhere.connection = Some("Other".into());
        assert!(refusal(&elsewhere, dir.path()).unwrap().is_some());

        std::fs::write(dir.path().join("a.sql"), "delete from x").unwrap();
        assert!(refusal(&allowed, dir.path()).unwrap().is_some());
    }

    fn entry(approved: String) -> Installed {
        Installed {
            id: String::new(),
            file: "sqlly-jobs.toml".into(),
            job: "clean".into(),
            cron: "@daily".into(),
            tz: None,
            backend: crate::jobs::install::Backend::Cron,
            at: Utc::now(),
            approved: Some(approved),
        }
    }

    #[test]
    fn a_new_consent_in_the_file_is_not_enough_for_a_scheduled_run() {
        let dir = tempfile::tempdir().unwrap();
        let file = JobsFile::parse("version = 1").unwrap();
        let mut scheduled = job(dir.path());
        allow(&mut scheduled, dir.path());
        let entry = entry(approval(&file, &scheduled, dir.path()).unwrap());
        let check = |job: &Job| unaccepted(&file, job, dir.path(), Some(&entry)).unwrap();
        assert_eq!(check(&scheduled), None);
        std::fs::write(dir.path().join("a.sql"), "drop table x").unwrap();
        allow(&mut scheduled, dir.path());
        assert_eq!(refusal(&scheduled, dir.path()), Ok(None));
        assert!(check(&scheduled).unwrap().contains("schedule it again"));
        assert!(
            unaccepted(&file, &scheduled, dir.path(), None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_scheduled_read_does_not_go_to_a_new_place_by_itself() {
        let dir = tempfile::tempdir().unwrap();
        let text = |sql: &str, to: &str| {
            let text = format!(
                "version = 1\n[channels.ops]\nkind = \"email\"\nsecret = \"ops\"\nto = [\"{to}\"]\n[jobs.late]\nconnection = \"Dev\"\ntask = {{ kind = \"query\", sql = \"{sql}\" }}\ndeliver = [\"ops\"]\n"
            );
            JobsFile::parse(&text).unwrap()
        };
        let old = text("select 1", "ann@example.com");
        let entry = entry(approval(&old, &old.jobs["late"], dir.path()).unwrap());
        let refused = |file: &JobsFile, entry: Option<&Installed>| {
            unaccepted(file, &file.jobs["late"], dir.path(), entry)
                .unwrap()
                .is_some()
        };
        assert!(!refused(&old, Some(&entry)));
        assert!(refused(&text("select 1", "eve@example.com"), Some(&entry)));
        assert!(refused(&text("select 2", "ann@example.com"), Some(&entry)));
        assert!(!refused(&old, None), "started by another scheduler");
    }

    #[test]
    fn included_scripts_count() {
        let dir = tempfile::tempdir().unwrap();
        let mut script = job(dir.path());
        script.task = Task::SqlFile {
            file: "a.sql".into(),
            options: vec![SQLCMD.into()],
        };
        std::fs::create_dir(dir.path().join("parts")).unwrap();
        std::fs::write(dir.path().join("a.sql"), "  :R \"parts/b.sql\"\r\n").unwrap();
        std::fs::write(dir.path().join("parts/b.sql"), ":r c.sql\n").unwrap();
        std::fs::write(dir.path().join("parts/c.sql"), "delete from x where old\n").unwrap();
        allow(&mut script, dir.path());
        assert_eq!(refusal(&script, dir.path()), Ok(None));
        std::fs::write(dir.path().join("parts/c.sql"), "drop table x\n").unwrap();
        assert!(refusal(&script, dir.path()).unwrap().is_some());
        std::fs::write(dir.path().join("a.sql"), ":r $(part).sql\n").unwrap();
        assert!(fingerprint(&script, dir.path()).is_err());
    }

    #[test]
    fn files_a_command_reads_count() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.sql"), "one").unwrap();
        let command = Job::new(Task::Command {
            args: vec!["run-file".into(), "Dev".into(), "--file=x.sql".into()],
        });
        let before = fingerprint(&command, dir.path()).unwrap();
        std::fs::write(dir.path().join("x.sql"), "two").unwrap();
        assert_ne!(fingerprint(&command, dir.path()).unwrap(), before);
    }
}

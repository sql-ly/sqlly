//! The jobs file: channels and jobs in TOML, made to live in a repository.
//! It holds names of secrets, never a secret. Paths in it start from the
//! folder the file is in.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Task;
use super::condition::Condition;
use super::consent::Consent;
use super::cron::Cron;
use super::params::Parameter;
use super::timing::RetryPolicy;
use crate::delivery::Channel;
use crate::delivery::secret::check_name;
use crate::report::chart::ChartKind;

pub const FILE_NAME: &str = "sqlly-jobs.toml";
pub const VERSION: u32 = 1;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobsFile {
    pub version: u32,
    #[serde(default)]
    pub channels: BTreeMap<String, Channel>,
    #[serde(default)]
    pub jobs: BTreeMap<String, Job>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A saved connection's name or id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    pub task: Task,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Parameter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Schedule>,
    /// Without one, every finished run is reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<Condition>,
    /// Names of channels.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deliver: Vec<String>,
    /// Send on every run while the condition holds, not only when it starts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub repeat: bool,
    /// Rows of the result shown in the message.
    #[serde(default = "table_rows")]
    pub table_rows: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chart: Option<Chart>,
    /// Attach the exported file.
    #[serde(default, skip_serializing_if = "is_false")]
    pub attach_output: bool,
    #[serde(default = "timeout_seconds")]
    pub timeout_seconds: u64,
    #[serde(default)]
    pub retry: RetryPolicy,
    /// Failed runs in a row, also those started by hand, that pause the job; 0 never pauses.
    #[serde(default = "pause_after")]
    pub pause_after: u32,
    /// Who allowed this exact work to change data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<Consent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    pub cron: String,
    /// IANA zone; the computer's own when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    #[serde(default)]
    pub missed: Missed,
}

/// What happens to times the computer slept through.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Missed {
    /// One run as soon as possible, however many were missed.
    #[default]
    RunOnce,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chart {
    pub kind: ChartKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<String>,
    pub y: Vec<String>,
}

fn is_false(value: &bool) -> bool {
    !value
}

fn table_rows() -> usize {
    20
}

fn timeout_seconds() -> u64 {
    3600
}

fn pause_after() -> u32 {
    5
}

impl Job {
    pub fn new(task: Task) -> Self {
        Self {
            description: None,
            connection: None,
            database: None,
            task,
            params: BTreeMap::new(),
            schedule: None,
            condition: None,
            deliver: Vec::new(),
            repeat: false,
            table_rows: table_rows(),
            chart: None,
            attach_output: false,
            timeout_seconds: timeout_seconds(),
            retry: RetryPolicy::default(),
            pause_after: pause_after(),
            consent: None,
        }
    }
}

impl Schedule {
    pub fn cron(&self) -> Result<Cron, String> {
        Cron::parse(&self.cron)
    }
}

impl JobsFile {
    pub fn parse(text: &str) -> Result<Self, String> {
        let file: Self = toml_edit::de::from_str(text).map_err(|e| e.to_string())?;
        if file.version != VERSION {
            return Err(format!(
                "version {} of the jobs file is not one this SQLly knows ({VERSION})",
                file.version
            ));
        }
        for (name, channel) in &file.channels {
            check_name(name).map_err(|e| format!("channel {e}"))?;
            check_name(channel.secret_name())
                .map_err(|e| format!("channel '{name}': secret {e}"))?;
        }
        for (name, job) in &file.jobs {
            check_name(name).map_err(|e| format!("job {e}"))?;
            file.check(job).map_err(|e| format!("job '{name}': {e}"))?;
        }
        Ok(file)
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Self::parse(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn job(&self, name: &str) -> Result<&Job, String> {
        self.jobs.get(name).ok_or_else(|| {
            let known: Vec<&str> = self.jobs.keys().map(String::as_str).collect();
            if known.is_empty() {
                format!("there is no job '{name}'; the file has no jobs")
            } else {
                format!("there is no job '{name}' (jobs: {})", known.join(", "))
            }
        })
    }

    /// Everything that can be known to be wrong without running the job.
    fn check(&self, job: &Job) -> Result<(), String> {
        match &job.task {
            Task::Query { sql, file } | Task::Export { sql, file, .. }
                if sql.is_some() == file.is_some() =>
            {
                return Err("the task needs either sql or file".into());
            }
            Task::Command { args } => match args.first().map(String::as_str) {
                None => return Err("the command has no arguments".into()),
                Some("jobs" | "engine" | "mcp" | "api" | "lsp") => {
                    return Err("a job cannot start this command".into());
                }
                Some(name) if name.starts_with('-') => {
                    return Err("the command must start with the command's name".into());
                }
                Some(_) => {}
            },
            _ => {}
        }
        let is_command = matches!(job.task, Task::Command { .. });
        if job.connection.is_none() && (!is_command || job.task.changes()) {
            return Err("the job needs a connection".into());
        }
        if matches!(job.task, Task::Dump { .. }) && job.database.is_none() {
            return Err("a dump needs a database".into());
        }
        let has_rows = matches!(job.task, Task::Query { .. } | Task::Export { .. });
        if !has_rows && (job.condition.is_some() || job.chart.is_some()) {
            return Err("a condition or chart needs a query or export task".into());
        }
        if let Task::SqlFile { options, .. } = &job.task
            && !job.params.is_empty()
            && !options.iter().any(|option| option == "--sqlcmd")
        {
            return Err(
                "a SQL file takes parameters only with --sqlcmd in its options, as $(name)".into(),
            );
        }
        if job.attach_output && !matches!(job.task, Task::Export { .. }) {
            return Err("attach_output needs an export task".into());
        }
        if job.timeout_seconds == 0 {
            return Err("timeout_seconds must be at least 1".into());
        }
        for channel in &job.deliver {
            if !self.channels.contains_key(channel) {
                return Err(format!("there is no channel '{channel}'"));
            }
        }
        for name in job.params.keys() {
            super::params::check_name(name)?;
        }
        if let Some(schedule) = &job.schedule {
            schedule.cron()?;
            if let Some(tz) = &schedule.tz {
                tz.parse::<chrono_tz::Tz>()
                    .map_err(|_| format!("unknown time zone '{tz}'"))?;
            }
        }
        Ok(())
    }
}

/// The folder paths in the jobs file start from.
pub fn folder(path: &Path) -> &Path {
    match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder,
        _ => Path::new("."),
    }
}

/// `pattern` with `{job}`, `{date}` and `{time}` filled in, from `folder`.
pub fn output_path(pattern: &str, folder: &Path, job: &str, at: chrono::NaiveDateTime) -> PathBuf {
    let name = pattern
        .replace("{job}", job)
        .replace("{date}", &at.format("%Y-%m-%d").to_string())
        .replace("{time}", &at.format("%H%M%S").to_string());
    folder.join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub const EXAMPLE: &str = r#"
version = 1

[channels.ops]
kind = "slack"
secret = "ops-slack"

[jobs.late-orders]
description = "Orders older than a day"
connection = "Shop"
params = { region = "EMEA", since = { type = "date", value = "yesterday" }, pin = { secret = { env = "PIN" } } }
schedule = { cron = "0 7 * * 1-5", tz = "Europe/London" }
condition = { kind = "rows" }
deliver = ["ops"]

[jobs.late-orders.task]
kind = "query"
sql = "select * from orders where region = :region and day < :since"
"#;

    #[test]
    fn a_job_reads_as_written_and_survives_saving() {
        let file = JobsFile::parse(EXAMPLE).unwrap();
        let job = file.job("late-orders").unwrap();
        assert_eq!(job.schedule.as_ref().unwrap().missed, Missed::RunOnce);
        assert_eq!(job.table_rows, 20);
        assert_eq!(job.params.len(), 3);
        let saved = toml_edit::ser::to_string(&file).unwrap();
        assert_eq!(JobsFile::parse(&saved).unwrap(), file);
    }

    #[test]
    fn windows_line_ends_do_not_matter() {
        let windows = EXAMPLE.replace("\r\n", "\n").replace('\n', "\r\n");
        assert_eq!(JobsFile::parse(&windows), JobsFile::parse(EXAMPLE));
    }

    #[test]
    fn mistakes_are_found_before_anything_runs() {
        for (from, to, says) in [
            ("version = 1", "version = 9", "version 9"),
            ("deliver = [\"ops\"]", "deliver = [\"opz\"]", "opz"),
            ("0 7 * * 1-5", "0 7 * *", "cron"),
            ("Europe/London", "Europe/Londn", "Europe/Londn"),
            ("connection = \"Shop\"", "", "needs a connection"),
            ("secret = \"ops-slack\"", "secret = \"../x\"", "../x"),
            ("kind = \"rows\"", "kind = \"rowz\"", "rowz"),
            ("deliver = ", "delivr = ", "delivr"),
        ] {
            assert!(EXAMPLE.contains(from), "{from}");
            let error = JobsFile::parse(&EXAMPLE.replace(from, to)).unwrap_err();
            assert!(
                error.to_lowercase().contains(&says.to_lowercase()),
                "{says}: {error}"
            );
        }
    }

    #[test]
    fn a_job_cannot_start_jobs_or_a_server() {
        for name in ["jobs", "mcp", "engine", "--json"] {
            let text = format!(
                "version = 1\n[jobs.x]\nconnection = \"a\"\ntask = {{ kind = \"command\", args = [\"{name}\"] }}\n"
            );
            assert!(JobsFile::parse(&text).is_err(), "{name}");
        }
    }

    #[test]
    fn output_names_carry_the_time() {
        let at = chrono::NaiveDate::from_ymd_opt(2026, 12, 27)
            .unwrap()
            .and_hms_opt(7, 5, 9)
            .unwrap();
        let path = output_path("out/{job}_{date}_{time}.csv", Path::new("/r"), "late", at);
        assert_eq!(path, Path::new("/r").join("out/late_2026-12-27_070509.csv"));
    }
}

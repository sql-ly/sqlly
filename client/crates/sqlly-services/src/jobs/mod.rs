//! Named jobs: what to run, when, on which condition, and whom to tell.

pub mod alerts;
pub mod condition;
pub mod consent;
pub mod cron;
pub mod edit;
pub mod export;
pub mod file;
pub mod install;
pub mod params;
pub mod render;
pub mod report;
pub mod run;
pub mod schedule;
pub mod store;
pub mod timing;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The work of one job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Task {
    /// Read rows, for a condition or a table in a message.
    Query {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sql: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<PathBuf>,
    },
    /// Read rows into a file.
    Export {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sql: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<PathBuf>,
        format: ExportFormat,
        output: String,
    },
    /// Back up a database, as `sqlly-cli dump-database` does.
    Dump {
        output: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
    },
    /// Run a script, as `sqlly-cli run-file` does. Counts as a change.
    SqlFile {
        file: PathBuf,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
    },
    /// Any other `sqlly-cli` command, without the program name.
    Command { args: Vec<String> },
}

impl Task {
    /// The SQL text in the job or the file that holds it.
    pub fn sql_file(&self) -> Option<&PathBuf> {
        match self {
            Task::Query { file, .. } | Task::Export { file, .. } => file.as_ref(),
            Task::SqlFile { file, .. } => Some(file),
            Task::Dump { .. } | Task::Command { .. } => None,
        }
    }

    /// Whether this may change something, so it needs consent and is never
    /// run on a production connection. Unknown commands count as a change.
    pub fn changes(&self) -> bool {
        match self {
            // The read is checked again by `tool_read` before it is sent.
            Task::Query { .. } | Task::Export { .. } | Task::Dump { .. } => false,
            Task::SqlFile { .. } => true,
            Task::Command { args } => !command_only_reads(args),
        }
    }
}

/// Commands known to read only, unless one of their flags says otherwise.
fn command_only_reads(args: &[String]) -> bool {
    const READS: [&str; 7] = [
        "check", "drift", "query", "schema", "spend", "workload", "doctor",
    ];
    const CHANGES: [&str; 5] = ["--yes", "-y", "--allow-writes", "--write", "--fix"];
    // `check --write` only says where its report goes.
    let reports = args.first().is_some_and(|name| name == "check");
    // `spend rules` saves limits, `spend alert` sends a message.
    let settings = args.first().is_some_and(|name| name == "spend")
        && args.iter().any(|arg| arg == "rules" || arg == "alert");
    !settings
        && args
            .first()
            .is_some_and(|name| READS.contains(&name.as_str()))
        && !args.iter().any(|arg| {
            let flag = arg.split('=').next().unwrap_or(arg);
            CHANGES.contains(&flag) && !(reports && flag == "--write")
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Csv,
    Excel,
    Parquet,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(args: &[&str]) -> Task {
        Task::Command {
            args: args.iter().map(|a| (*a).to_string()).collect(),
        }
    }

    #[test]
    fn an_unknown_command_counts_as_a_change() {
        assert!(!command(&["drift", "prod"]).changes());
        assert!(!command(&["query", "dev", "--sql", "select 1"]).changes());
        assert!(!command(&["check", "db", "--write", "sarif=check.sarif"]).changes());
        assert!(command(&["query", "dev", "--write", "x"]).changes());
        for args in [
            &["query", "dev", "--allow-writes"][..],
            &["query", "dev", "--allow-writes=true"],
            &["drift", "prod", "--yes"],
            &["spend", "rules", "prod", "--budget", "5"],
            &["sync", "a", "b"],
            &["run-file", "dev"],
            &[],
        ] {
            assert!(command(args).changes(), "{args:?}");
        }
    }
}

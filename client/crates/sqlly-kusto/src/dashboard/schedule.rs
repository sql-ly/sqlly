//! Running a tile's query without the dashboard open.
//!
//! Two ways, both reviewed by the user first: SQLLY's own notebook schedule
//! on this computer, and a continuous export on the cluster
//! (<https://learn.microsoft.com/kusto/management/data-export/create-alter-continuous>).

use crate::text::entity;

/// How often a scheduled query runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Every {
    FifteenMinutes,
    #[default]
    Hour,
    Day,
}

impl Every {
    pub const ALL: [Self; 3] = [Self::FifteenMinutes, Self::Hour, Self::Day];

    pub fn cron(self) -> &'static str {
        match self {
            Self::FifteenMinutes => "*/15 * * * *",
            Self::Hour => "0 * * * *",
            Self::Day => "0 7 * * *",
        }
    }

    fn timespan(self) -> &'static str {
        match self {
            Self::FifteenMinutes => "15m",
            Self::Hour => "1h",
            Self::Day => "1d",
        }
    }
}

/// `value` as one argument of a POSIX shell, or of PowerShell with
/// `windows`.
fn shell_argument(value: &str, windows: bool) -> String {
    let escaped = if windows {
        value.replace('\'', "''")
    } else {
        value.replace('\'', "'\\''")
    };
    format!("'{escaped}'")
}

/// The command that adds the notebook at `path` to this computer's own
/// scheduler. `--trust` is left out: the user reads the notebook first.
pub fn local_command(path: &str, every: Every, windows: bool) -> String {
    format!(
        "sqlly-cli notebook schedule add {} --cron '{}' --notify desktop",
        shell_argument(path, windows),
        every.cron()
    )
}

/// A continuous export of `query` for review. The external table must
/// already exist, and the export only ever covers newly ingested records.
/// `comments` are written above it, one line each.
pub fn continuous_export(
    name: &str,
    external_table: &str,
    query: &str,
    every: Every,
    comments: &[String],
) -> String {
    let mut out = String::new();
    for line in comments.iter().flat_map(|c| c.lines()) {
        out.push_str("// ");
        out.push_str(line);
        out.push('\n');
    }
    out.push_str(&format!(
        ".create-or-alter continuous-export {}\nto table {}\nwith (intervalBetweenRuns={}, isDisabled=true)\n<| {}\n",
        entity(name),
        entity(external_table),
        every.timespan(),
        query.trim()
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_paths_stay_quoted() {
        let script = continuous_export(
            "it's",
            "out'] <| T",
            "T | count",
            Every::Hour,
            &["first\n.drop table T".to_string()],
        );
        assert!(script.starts_with("// first\n// .drop table T\n.create-or-alter"));
        assert!(script.contains(r"continuous-export ['it\'s']"));
        assert!(script.contains(r"to table ['out\'] <| T']"));
        assert!(script.contains("isDisabled=true"));
        assert_eq!(
            local_command("/a b/it's.sqllynb", Every::Day, false),
            r"sqlly-cli notebook schedule add '/a b/it'\''s.sqllynb' --cron '0 7 * * *' --notify desktop"
        );
        assert!(local_command("C:\\it's", Every::Day, true).contains("'C:\\it''s'"));
    }
}

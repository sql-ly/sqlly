//! The cluster's own logs: operations, journal, data operations, streaming
//! ingestion failures and materialized view failures.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use crate::RawTable;
use crate::text::entity;

/// One more row than the studio keeps, so a log that is longer arrives
/// marked as cut instead of looking complete.
const LOG_ROWS: usize = 5_001;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
    Hour,
    SixHours,
    Day,
    Week,
    TwoWeeks,
    Month,
}

impl Since {
    pub const ALL: [Self; 6] = [
        Self::Hour,
        Self::SixHours,
        Self::Day,
        Self::Week,
        Self::TwoWeeks,
        Self::Month,
    ];

    /// The KQL timespan.
    pub fn kql(self) -> &'static str {
        match self {
            Self::Hour => "1h",
            Self::SixHours => "6h",
            Self::Day => "1d",
            Self::Week => "7d",
            Self::TwoWeeks => "14d",
            Self::Month => "30d",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Log {
    Operations,
    Journal,
    DataOperations,
    StreamingFailures,
}

impl Log {
    /// Newest first. Operations show their latest state, one row each.
    pub fn command(self, since: Since) -> String {
        let ago = since.kql();
        let (show, time) = match self {
            Self::Operations => {
                return format!(
                    ".show operations\n| where LastUpdatedOn > ago({ago})\n| summarize arg_max(LastUpdatedOn, *) by OperationId\n| top {LOG_ROWS} by LastUpdatedOn desc"
                );
            }
            Self::Journal => (".show journal", "EventTimestamp"),
            Self::DataOperations => (".show data operations", "Timestamp"),
            Self::StreamingFailures => (".show streamingingestion failures", "LastFailureOn"),
        };
        format!("{show}\n| where {time} > ago({ago})\n| top {LOG_ROWS} by {time} desc")
    }
}

pub fn view_failures_command(view: &str, since: Since) -> String {
    format!(
        ".show materialized-view {} failures\n| where Timestamp > ago({})\n| top {LOG_ROWS} by Timestamp desc",
        entity(view),
        since.kql()
    )
}

/// The result of one operation. `None` unless `id` is an operation id.
pub fn details_command(id: &str) -> Option<String> {
    let id = uuid::Uuid::parse_str(id.trim()).ok()?;
    Some(format!(".show operation {id} details"))
}

/// Operations by state, most common first.
pub fn states(table: &RawTable) -> Vec<(String, usize)> {
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for row in 0..table.rows.len() {
        if let Some(state) = table.text(row, &["State"]) {
            *counts.entry(state).or_default() += 1;
        }
    }
    let mut out: Vec<_> = counts.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// Whether an operation in this state ended without doing its work.
pub fn state_failed(state: &str) -> bool {
    [
        "Failed",
        "PartiallySucceeded",
        "Abandoned",
        "BadInput",
        "Throttled",
    ]
    .iter()
    .any(|s| s.eq_ignore_ascii_case(state))
}

/// Failed operations of one kind that gave the same reason.
#[derive(Clone, Debug, PartialEq)]
pub struct FailureGroup {
    pub operation: String,
    pub state: String,
    pub reason: Option<String>,
    pub count: usize,
    pub latest: Option<DateTime<Utc>>,
}

pub fn failure_groups(table: &RawTable) -> Vec<FailureGroup> {
    /// Operation, state and reason.
    type Key = (String, String, Option<String>);
    let mut groups: BTreeMap<Key, (usize, Option<DateTime<Utc>>)> = BTreeMap::new();
    for row in 0..table.rows.len() {
        let Some(state) = table.text(row, &["State"]).filter(|s| state_failed(s)) else {
            continue;
        };
        let key = (
            table.text(row, &["Operation"]).unwrap_or_default(),
            state,
            table.text(row, &["Status"]),
        );
        let group = groups.entry(key).or_default();
        group.0 += 1;
        group.1 = group.1.max(table.time(row, &["LastUpdatedOn"]));
    }
    let mut out: Vec<FailureGroup> = groups
        .into_iter()
        .map(
            |((operation, state, reason), (count, latest))| FailureGroup {
                operation,
                state,
                reason,
                count,
                latest,
            },
        )
        .collect();
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| b.latest.cmp(&a.latest)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_log_is_filtered_by_its_own_time_column() {
        for (log, time) in [
            (Log::Operations, "LastUpdatedOn"),
            (Log::Journal, "EventTimestamp"),
            (Log::DataOperations, "Timestamp"),
            (Log::StreamingFailures, "LastFailureOn"),
        ] {
            for since in Since::ALL {
                let command = log.command(since);
                assert!(command.starts_with(".show "), "{command}");
                let filter = format!("| where {time} > ago({})", since.kql());
                assert!(command.contains(&filter), "{command}");
            }
        }
    }

    #[test]
    fn names_and_ids_cannot_add_a_command() {
        assert!(
            view_failures_command("v'] | x\n.drop table T", Since::Day)
                .starts_with(r".show materialized-view ['v\'] | x\n.drop table T'] failures")
        );
        assert_eq!(details_command("x; .drop table T"), None);
        assert_eq!(
            details_command(" 56e51622-eb49-4d1a-b896-06a03178efcd ").as_deref(),
            Some(".show operation 56e51622-eb49-4d1a-b896-06a03178efcd details")
        );
    }

    #[test]
    fn failures_group_by_what_failed_and_why() {
        let table = RawTable::from_text(
            &["State", "Operation", "Status", "LastUpdatedOn"],
            &[
                &["Completed", "DataIngestPull", "", "2026-01-06T09:00:00Z"],
                &[
                    "Failed",
                    "DataIngestPull",
                    "no blob",
                    "2026-01-06T09:00:00Z",
                ],
                &["Throttled", "TableAppend", "", "2026-01-06T10:00:00Z"],
                &[
                    "Failed",
                    "DataIngestPull",
                    "no blob",
                    "2026-01-06T11:00:00Z",
                ],
            ],
        );
        assert_eq!(states(&table)[0], ("Failed".to_string(), 2));
        let groups = failure_groups(&table);
        assert_eq!(groups.len(), 2);
        assert_eq!(
            (groups[0].count, groups[0].reason.as_deref()),
            (2, Some("no blob"))
        );
        assert_eq!(
            groups[0].latest.map(|t| t.to_rfc3339()).as_deref(),
            Some("2026-01-06T11:00:00+00:00")
        );
        assert_eq!(groups[1].reason, None);
    }
}

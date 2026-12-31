//! What the cluster is doing now: running queries and commands, the
//! commands that cancel them, and when to read the list again.

use std::cmp::Ordering;

use chrono::{DateTime, Utc};
use sqlly_core::{CellValue, ResultColumn};

use crate::RawTable;
use crate::text::string_literal;

/// Everyone's running queries. An account without the rights sees its own.
/// The service gives a running query a `Duration` of zero, so the time since
/// its start stands in, by the cluster's own clock.
pub const SHOW_RUNNING_QUERIES: &str = ".show running queries by *\n\
| extend Duration = iff(Duration == 0s, now() - StartedOn, Duration)";
/// The caller's own running queries, for a service without `by *`.
pub const SHOW_OWN_RUNNING_QUERIES: &str = ".show running queries\n\
| extend Duration = iff(Duration == 0s, now() - StartedOn, Duration)";
/// The log holds a record per state change, so the latest one decides
/// whether an operation still runs. This read lists itself, so it is left out.
/// One without an update in the last day is left out too, and the panel says
/// so: reading the whole two weeks every few seconds would load the cluster.
/// `Duration` is the one at that record, close to zero for as long as the
/// command runs.
pub const SHOW_RUNNING_COMMANDS: &str = ".show operations\n\
| where LastUpdatedOn > ago(1d)\n\
| summarize arg_max(LastUpdatedOn, *) by OperationId\n\
| where State in ('InProgress', 'Scheduled') and Operation != 'OperationsShow'\n\
| extend Duration = now() - StartedOn";
/// Rows [`heavy_commands`] asks for.
pub const HEAVY_COMMAND_ROWS: usize = 200;

/// Finished commands that used the most CPU since `ago` (a KQL timespan).
pub fn heavy_commands(ago: &str) -> String {
    format!(
        ".show commands\n| where StartedOn > ago({ago})\n| top {HEAVY_COMMAND_ROWS} by TotalCpu desc"
    )
}

/// Seconds in a KQL timespan as the service prints it:
/// `[-][days.]hh:mm:ss[.fraction]`.
pub fn timespan_seconds(text: &str) -> Option<f64> {
    let text = text.trim();
    let (sign, text) = match text.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, text),
    };
    let mut parts = text.split(':');
    let (first, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (days, hours) = first.split_once('.').unwrap_or(("0", first));
    let whole = |s: &str| s.parse::<u32>().ok().map(f64::from);
    let seconds = seconds
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.')
        .then(|| seconds.parse::<f64>().ok())??;
    Some(
        sign * (whole(days)? * 86_400.0
            + whole(hours)? * 3_600.0
            + whole(minutes)? * 60.0
            + seconds),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkKind {
    Query,
    Command,
}

/// One running query or command. What the cluster left out stays `None`.
#[derive(Clone, Debug, PartialEq)]
pub struct Work {
    pub kind: WorkKind,
    /// What `.cancel` takes: a query's `ClientActivityId`, or a command's
    /// operation id.
    pub id: Option<String>,
    /// The query text, or the kind of command.
    pub text: String,
    pub user: Option<String>,
    pub application: Option<String>,
    pub database: Option<String>,
    pub started: Option<DateTime<Utc>>,
    pub duration_seconds: Option<f64>,
    pub cpu_seconds: Option<f64>,
    pub memory_peak_bytes: Option<i64>,
    pub state: Option<String>,
    pub workload_group: Option<String>,
}

impl Work {
    /// The command that asks the cluster to stop this. `None` without a
    /// usable id.
    pub fn cancel_command(&self) -> Option<String> {
        let id = self.id.as_deref()?;
        match self.kind {
            WorkKind::Query => Some(format!(".cancel query {}", string_literal(id))),
            WorkKind::Command => {
                let id = uuid::Uuid::parse_str(id).ok()?;
                Some(format!(".cancel operation {id}"))
            }
        }
    }
}

/// Running work, longest first; work of unknown length goes last.
///
/// The cluster sends zero for the CPU time and memory of a query until it
/// ends. Zero is no reading, so it is left out.
pub fn parse_running(table: &RawTable, kind: WorkKind) -> Vec<Work> {
    let seconds = |row, names: &[&str]| {
        table
            .text(row, names)
            .and_then(|text| timespan_seconds(&text))
            .filter(|seconds| *seconds > 0.0)
    };
    let mut work: Vec<Work> = (0..table.rows.len())
        .map(|row| Work {
            kind,
            id: match kind {
                WorkKind::Query => table.text(row, &["ClientActivityId", "ClientRequestId"]),
                WorkKind::Command => table.text(row, &["OperationId"]),
            },
            text: match kind {
                WorkKind::Query => table.text(row, &["Text"]),
                WorkKind::Command => table.text(row, &["Operation"]),
            }
            .unwrap_or_default(),
            user: table
                .text(row, &["User"])
                .or_else(|| table.text(row, &["Principal"])),
            application: table.text(row, &["Application"]),
            database: table.text(row, &["Database"]),
            started: table.time(row, &["StartedOn"]),
            duration_seconds: seconds(row, &["Duration"]),
            cpu_seconds: seconds(row, &["TotalCpu"]),
            memory_peak_bytes: table.integer(row, &["MemoryPeak"]).filter(|n| *n > 0),
            state: table.text(row, &["State"]),
            workload_group: table.text(row, &["WorkloadGroup"]),
        })
        .collect();
    work.sort_by(|a, b| {
        let longest = match (a.duration_seconds, b.duration_seconds) {
            (Some(a), Some(b)) => b.total_cmp(&a),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        };
        longest.then_with(|| a.id.cmp(&b.id))
    });
    work
}

/// What the cluster said to a `.cancel`. `succeeded` is `None` when the
/// reply does not say; it is never assumed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CancelAnswer {
    pub succeeded: Option<bool>,
    /// Every value of the reply, as `Column: value`. Blank for an empty one.
    pub text: String,
}

pub fn cancel_answer(table: &RawTable) -> CancelAnswer {
    // A query's reply has a flag, a command's has words.
    let state = table
        .text(0, &["CancellationState"])
        .map(|s| s.to_ascii_lowercase());
    let flag = table.boolean(0, &["RunningQueryCanceled"]);
    let succeeded = flag.or_else(|| {
        let state = state?;
        if state.contains("fail") {
            Some(false)
        } else if state.contains("success") {
            Some(true)
        } else {
            None
        }
    });
    let text = table
        .columns
        .iter()
        .filter_map(|c| {
            let value = table.text(0, &[c.name.as_str()])?;
            Some(format!("{}: {value}", c.name))
        })
        .collect::<Vec<_>>()
        .join(", ");
    CancelAnswer { succeeded, text }
}

/// `.show commands` with the peak memory, which arrives inside a dynamic
/// column, lifted into its own column, and the useful columns first.
pub fn arrange_commands(table: &RawTable) -> RawTable {
    let memory: Vec<CellValue> = (0..table.rows.len())
        .map(|row| {
            table
                .integer(row, &["MemoryPeak"])
                .or_else(|| {
                    table
                        .json(row, &["ResourcesUtilization", "ResourceUtilization"])?
                        .get("MemoryPeak")?
                        .as_i64()
                })
                .map_or(CellValue::Null, CellValue::I64)
        })
        .collect();
    let first = [
        "CommandType",
        "State",
        "User",
        "Application",
        "Duration",
        "TotalCpu",
    ];
    let mut order: Vec<usize> = first.iter().filter_map(|n| table.column(&[n])).collect();
    let lifted = order.len();
    order.extend(
        (0..table.columns.len())
            .filter(|i| !order.contains(i))
            .collect::<Vec<_>>(),
    );
    order.retain(|i| !table.columns[*i].name.eq_ignore_ascii_case("MemoryPeak"));
    let mut columns: Vec<ResultColumn> = order.iter().map(|i| table.columns[*i].clone()).collect();
    columns.insert(
        lifted,
        ResultColumn {
            name: "MemoryPeak".into(),
            data_type: "long".into(),
            nullable: true,
        },
    );
    let rows = table
        .rows
        .iter()
        .zip(memory)
        .map(|(row, memory)| {
            let mut cells: Vec<CellValue> = order
                .iter()
                .map(|i| row.get(*i).cloned().unwrap_or(CellValue::Null))
                .collect();
            cells.insert(lifted, memory);
            cells
        })
        .collect();
    RawTable {
        columns,
        rows,
        truncated: table.truncated,
    }
}

/// When to read the running work again. The next read is due `interval`
/// seconds after the last one *ended*, so a slow cluster is asked less, two
/// reads never overlap, and a hidden panel asks nothing.
#[derive(Clone, Debug)]
pub struct Poller {
    pub interval: u64,
    pub paused: bool,
    seen: bool,
    in_flight: bool,
    ended_at: Option<u64>,
}

impl Poller {
    pub fn new(interval: u64) -> Self {
        Self {
            interval,
            paused: false,
            seen: false,
            in_flight: false,
            ended_at: None,
        }
    }

    /// The panel was drawn. Without this between two ticks it is hidden.
    pub fn drawn(&mut self) {
        self.seen = true;
    }

    /// Called about once a second with a clock in seconds. True when a read
    /// should start now; the caller then calls [`Self::started`].
    pub fn tick(&mut self, now: u64) -> bool {
        let visible = std::mem::take(&mut self.seen);
        visible
            && !self.paused
            && !self.in_flight
            && self
                .ended_at
                .is_none_or(|at| now.saturating_sub(at) >= self.interval)
    }

    /// False when a read is still running: do not start another.
    pub fn started(&mut self) -> bool {
        !std::mem::replace(&mut self.in_flight, true)
    }

    pub fn ended(&mut self, now: u64) {
        self.in_flight = false;
        self.ended_at = Some(now);
    }

    pub fn in_flight(&self) -> bool {
        self.in_flight
    }

    /// Seconds since the last read ended.
    pub fn age(&self, now: u64) -> Option<u64> {
        self.ended_at.map(|at| now.saturating_sub(at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timespans_read_as_the_service_prints_them() {
        assert_eq!(timespan_seconds("00:00:01.5000000"), Some(1.5));
        assert_eq!(timespan_seconds("1.02:03:04"), Some(93_784.0));
        assert_eq!(timespan_seconds("-00:01:00"), Some(-60.0));
        for bad in ["", "5", "1:2", "a:b:c", "00:00:inf", "00:00:00:00"] {
            assert_eq!(timespan_seconds(bad), None, "{bad}");
        }
    }

    #[test]
    fn running_queries_are_longest_first_with_gaps_kept() {
        let table = RawTable::from_text(
            &["Text", "ClientActivityId", "Duration", "Principal", "User"],
            &[
                &["short", "a", "00:00:01", "aaduser=1", "ann@contoso.com"],
                &["unknown", "b", "", "aadapp=2", ""],
                &["long", "c", "00:10:00", "", ""],
            ],
        );
        let work = parse_running(&table, WorkKind::Query);
        let texts: Vec<_> = work.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, ["long", "short", "unknown"]);
        assert_eq!(work[0].user, None);
        assert_eq!(work[0].memory_peak_bytes, None);
        assert_eq!(work[1].user.as_deref(), Some("ann@contoso.com"));
        assert_eq!(work[2].user.as_deref(), Some("aadapp=2"));
    }

    #[test]
    fn zeros_of_a_running_query_are_not_readings() {
        let table = RawTable::from_text(
            &["Duration", "TotalCpu", "MemoryPeak"],
            &[&["00:02:50", "00:00:00", "0"]],
        );
        let work = parse_running(&table, WorkKind::Query).remove(0);
        assert_eq!(work.duration_seconds, Some(170.0));
        assert_eq!((work.cpu_seconds, work.memory_peak_bytes), (None, None));
    }

    #[test]
    fn a_hostile_id_cannot_become_another_command() {
        let mut work = parse_running(
            &RawTable::from_text(&["ClientActivityId"], &[&["x'\n.drop table T"]]),
            WorkKind::Query,
        )
        .remove(0);
        assert_eq!(
            work.cancel_command().as_deref(),
            Some(r".cancel query 'x\'\n.drop table T'")
        );
        work.kind = WorkKind::Command;
        assert_eq!(work.cancel_command(), None);
        work.id = Some("078b2641-f10d-4694-96f8-1ee2b75dda48".into());
        assert_eq!(
            work.cancel_command().as_deref(),
            Some(".cancel operation 078b2641-f10d-4694-96f8-1ee2b75dda48")
        );
        work.id = None;
        assert_eq!(work.cancel_command(), None);
    }

    /// A live cluster reports 00:00:00 for a query and 00:00:00.0000485 for a
    /// command that have run for minutes.
    #[test]
    fn running_work_is_timed_from_its_start() {
        for command in [
            SHOW_RUNNING_QUERIES,
            SHOW_OWN_RUNNING_QUERIES,
            SHOW_RUNNING_COMMANDS,
        ] {
            assert!(command.contains("now() - StartedOn"), "{command}");
        }
    }

    #[test]
    fn a_cancel_reports_only_what_the_cluster_said() {
        let answer = |state: &str| {
            cancel_answer(&RawTable::from_text(
                &["Operation", "CancellationState"],
                &[&["TableAppend", state]],
            ))
        };
        assert_eq!(answer("Canceled successfully").succeeded, Some(true));
        assert_eq!(answer("Cancel failed").succeeded, Some(false));
        assert_eq!(answer("Pending").succeeded, None);
        assert_eq!(
            answer("Cancel failed").text,
            "Operation: TableAppend, CancellationState: Cancel failed"
        );
        // What a live cluster says of a query, running and already over.
        let query = |cancelled: &str| {
            cancel_answer(&RawTable::from_text(
                &["RunningQueryCanceled", "ClientRequestId", "ReasonPhrase"],
                &[&[
                    cancelled,
                    "SQLLY.Query;1",
                    "Query cancelled by the user's request",
                ]],
            ))
            .succeeded
        };
        assert_eq!(query("true"), Some(true));
        assert_eq!(query("false"), Some(false));
        let empty = cancel_answer(&RawTable::default());
        assert_eq!(empty.succeeded, None);
        assert!(empty.text.is_empty());
    }

    #[test]
    fn command_memory_is_lifted_from_either_spelling() {
        for name in ["ResourcesUtilization", "ResourceUtilization"] {
            let table = RawTable::from_text(
                &["Text", "CommandType", name],
                &[
                    &[".x", "TableAppend", r#"{"MemoryPeak": 42}"#],
                    &[".y", "T", "cut o"],
                ],
            );
            let out = arrange_commands(&table);
            assert_eq!(out.columns[0].name, "CommandType");
            assert_eq!(out.integer(0, &["MemoryPeak"]), Some(42));
            assert_eq!(out.integer(1, &["MemoryPeak"]), None);
            assert_eq!(out.text(1, &["Text"]).as_deref(), Some(".y"));
            assert_eq!(out.columns.len(), 4);
        }
    }

    #[test]
    fn polling_never_overlaps_and_stops_when_hidden() {
        let mut poll = Poller::new(10);
        assert!(!poll.tick(0), "not drawn yet");
        poll.drawn();
        assert!(poll.tick(1));
        assert!(poll.started());
        assert!(!poll.started(), "a manual refresh joins the running read");
        for now in 2..60 {
            poll.drawn();
            assert!(!poll.tick(now), "a read is still running");
        }
        poll.ended(60);
        poll.drawn();
        assert!(!poll.tick(69));
        // Hidden: due, but not drawn since the last tick.
        assert!(!poll.tick(70));
        assert!(!poll.tick(500));
        poll.drawn();
        assert!(poll.tick(501), "shown again");
        poll.paused = true;
        poll.drawn();
        assert!(!poll.tick(600));
    }
}

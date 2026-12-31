//! The cluster's own run history: `.show queries` and
//! `.show commands-and-queries`, filtered on the server.
//!
//! The service keeps 30 days and returns only what the signed-in user may
//! see: their own runs, plus every run in a database where they hold admin or
//! monitor permission. Nothing in the answer says which of the two it is, so
//! [`Totals`] carries how many users it covers and the caller states the limit.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::RawTable;
use crate::text::string_literal;

/// The service cuts a stored query text after this many bytes.
pub const TEXT_LIMIT: usize = 64 * 1024;
/// Days of history the service keeps.
pub const RETENTION_DAYS: u32 = 30;
/// Groups one summary returns.
pub const GROUP_LIMIT: usize = 200;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Queries,
    CommandsAndQueries,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    #[default]
    Any,
    Completed,
    /// Failed, cancelled, throttled: every state but `Completed`.
    NotCompleted,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    Cpu,
    Duration,
    Memory,
    Newest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    LastHours(u32),
    Between(DateTime<Utc>, DateTime<Utc>),
}

impl Default for Window {
    fn default() -> Self {
        Self::LastHours(24)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupBy {
    Application,
    User,
    WorkloadGroup,
    /// Queries that differ only in literals, comments and white space.
    Shape,
}

impl GroupBy {
    /// The column whose value names a group. A shape has none.
    fn column(self) -> Option<&'static str> {
        match self {
            Self::Application => Some("Application"),
            Self::User => Some("User"),
            Self::WorkloadGroup => Some("WorkloadGroup"),
            Self::Shape => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    pub source: Source,
    pub window: Window,
    pub outcome: Outcome,
    /// Exact name, any letter case. Blank fields do not filter.
    pub database: String,
    pub user: String,
    pub application: String,
    pub text: String,
    pub workload_group: String,
    /// Only the runs of this group, its name matched exactly. It takes the
    /// place of the typed filter on the same column.
    pub only: Option<(GroupBy, String)>,
    pub min_duration_ms: Option<u64>,
    pub min_cpu_ms: Option<u64>,
    pub min_memory_mb: Option<u64>,
}

impl Filter {
    /// The command up to its last filter. Every typed value is a quoted
    /// literal or a number.
    fn base(&self) -> String {
        let mut out = String::from(match self.source {
            Source::Queries => ".show queries",
            Source::CommandsAndQueries => ".show commands-and-queries",
        });
        let mut pipe = |stage: String| {
            out.push_str("\n| ");
            out.push_str(&stage);
        };
        match self.window {
            Window::LastHours(hours) => pipe(format!("where StartedOn >= ago({hours}h)")),
            Window::Between(from, to) => pipe(format!(
                "where StartedOn between (datetime({}) .. datetime({}))",
                from.format("%Y-%m-%dT%H:%M:%SZ"),
                to.format("%Y-%m-%dT%H:%M:%SZ"),
            )),
        }
        match self.outcome {
            Outcome::Any => {}
            Outcome::Completed => pipe("where State == 'Completed'".to_string()),
            Outcome::NotCompleted => pipe("where State != 'Completed'".to_string()),
        }
        let only = self
            .only
            .as_ref()
            .and_then(|(by, key)| Some((by.column()?, key)));
        if let Some((column, key)) = only {
            pipe(format!("where {column} == {}", string_literal(key)));
        }
        for (column, operator, value) in [
            ("Database", "=~", &self.database),
            ("User", "contains", &self.user),
            ("Application", "contains", &self.application),
            ("Text", "contains", &self.text),
            ("WorkloadGroup", "=~", &self.workload_group),
        ] {
            let value = value.trim();
            if !value.is_empty() && only.is_none_or(|(exact, _)| exact != column) {
                pipe(format!(
                    "where {column} {operator} {}",
                    string_literal(value)
                ));
            }
        }
        if let Some(ms) = self.min_duration_ms {
            pipe(format!("where Duration >= {ms} * 1ms"));
        }
        if let Some(ms) = self.min_cpu_ms {
            pipe(format!("where TotalCpu >= {ms} * 1ms"));
        }
        if let Some(mb) = self.min_memory_mb {
            pipe(format!("where MemoryPeak >= {mb} * 1000000"));
        }
        pipe("extend DurationMs = Duration / 1ms, CpuMs = TotalCpu / 1ms".to_string());
        out
    }

    /// The runs themselves, most expensive first. Asks for one row past
    /// `limit`, so [`read_runs`] knows whether more matched.
    pub fn runs_command(&self, order: Order, limit: usize) -> String {
        let column = match order {
            Order::Cpu => "CpuMs",
            Order::Duration => "DurationMs",
            Order::Memory => "MemoryPeak",
            Order::Newest => "StartedOn",
        };
        format!(
            "{}\n| top {} by {column} desc nulls last",
            self.base(),
            limit.saturating_add(1)
        )
    }

    /// One row over everything that matches.
    pub fn totals_command(&self) -> String {
        format!(
            "{}\n| summarize Runs = count(), NotCompleted = countif(State != 'Completed'), Users = dcount(User), Databases = dcount(Database), TotalCpuMs = sum(CpuMs), Oldest = min(StartedOn), Newest = max(StartedOn)",
            self.base()
        )
    }

    /// Load per application, user, workload group or query shape, over every
    /// matching run and not only the ones on screen.
    pub fn groups_command(&self, by: GroupBy) -> String {
        let mut out = self.base();
        let key = match by.column() {
            Some(column) => column,
            None => {
                out.push_str("\n| extend Shape = Text");
                for (pattern, rewrite) in shape_steps() {
                    out.push_str(&format!(
                        "\n| extend Shape = replace_regex(Shape, {}, {})",
                        string_literal(&pattern),
                        string_literal(rewrite)
                    ));
                }
                "Shape"
            }
        };
        let sample = if by == GroupBy::Shape {
            ", (SampleCpuMs, SampleText, SampleDatabase) = arg_max(CpuMs, Text, Database)"
        } else {
            ""
        };
        out.push_str(&format!(
            "\n| summarize Runs = count(), NotCompleted = countif(State != 'Completed'), Users = dcount(User), TotalCpuMs = sum(CpuMs), AverageMs = avg(DurationMs), P95Ms = percentile(DurationMs, 95), PeakMemory = max(MemoryPeak), LastRun = max(StartedOn){sample} by GroupKey = {key}\n| top {} by TotalCpuMs desc nulls last",
            GROUP_LIMIT + 1
        ));
        out
    }
}

/// A KQL string literal: multi-line, verbatim or plain, in either quote, with
/// the optional `h` that hides it from logs.
const STRING: &str = r#"[hH]?(?:```(?s:.*?)```|~~~(?s:.*?)~~~|@"(?:[^"]|"")*"|@'(?:[^']|'')*'|"(?:[^"\\]|\\(?s:.))*"|'(?:[^'\\]|\\(?s:.))*')"#;

/// Regex steps that turn a query into its shape, in Kusto's own rewrite
/// syntax. The cluster runs them, so grouping covers every matching run; the
/// tests run the same patterns here. One pass reads strings and comments
/// together, so `//` inside a string and a quote inside a comment stay what
/// they are, and a bracketed name such as `['2024 logs']` is kept.
fn shape_steps() -> [(String, &'static str); 6] {
    [
        (format!("({STRING})|//[^\\n]*"), r"\1"),
        (
            format!(
                r"(\[\s*{STRING}\s*\])|{STRING}|\b(?:datetime|date|timespan|time|guid)\s*\([^()]*\)|\b\d+(?:\.\d+)?(?:[eE][+-]?\d+|[a-zA-Z]\w*)?"
            ),
            r"\1?",
        ),
        // The step above writes `?` after a kept name too.
        (r"\]\?".to_string(), "]"),
        (r"\s+".to_string(), " "),
        // `in (1, 2, 3)` and `in (1, 2)` are the same query.
        (r"\?(?:\s*,\s*\?)+".to_string(), "?"),
        (r"^ | $".to_string(), ""),
    ]
}

/// The shape of one query, computed the way the cluster does it.
pub fn shape(text: &str) -> String {
    shape_steps()
        .iter()
        .fold(text.to_string(), |text, (pattern, rewrite)| {
            let rewrite = rewrite.replace(r"\1", "${1}");
            match regex::Regex::new(pattern) {
                Ok(regex) => regex.replace_all(&text, rewrite.as_str()).into_owned(),
                Err(_) => text,
            }
        })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    pub id: Option<String>,
    pub client_id: Option<String>,
    /// `Query` or the management command's type, when the source reports it.
    pub kind: Option<String>,
    pub text: String,
    pub database: Option<String>,
    pub user: Option<String>,
    pub principal: Option<String>,
    pub application: Option<String>,
    pub workload_group: Option<String>,
    pub state: Option<String>,
    pub failure: Option<String>,
    pub started: Option<DateTime<Utc>>,
    pub duration_ms: Option<f64>,
    pub cpu_ms: Option<f64>,
    pub memory_bytes: Option<i64>,
    pub cache: Option<Value>,
    pub scanned: Option<Value>,
    pub results: Option<Value>,
    pub properties: Option<Value>,
}

/// The service keeps the first 64 KB of a query, so a text that long may
/// lack its end and must not be run as if it were whole.
pub fn text_may_be_cut(text: &str) -> bool {
    text.len() >= TEXT_LIMIT
}

impl Run {
    pub fn text_may_be_cut(&self) -> bool {
        text_may_be_cut(&self.text)
    }

    /// Share of hot-cache reads served from the cache, 0 to 1.
    pub fn cache_hit_share(&self) -> Option<f64> {
        let cache = self.cache.as_ref()?;
        let hit = number_at(cache, &["shards", "hot", "hitbytes"])?;
        let miss = number_at(cache, &["shards", "hot", "missbytes"])?;
        (hit + miss > 0.0).then(|| hit / (hit + miss))
    }

    pub fn figure(&self, metric: Metric) -> Option<f64> {
        let scanned = |name| number_at(self.scanned.as_ref()?, &[name]);
        match metric {
            Metric::Duration => self.duration_ms,
            Metric::Cpu => self.cpu_ms,
            Metric::Memory => self.memory_bytes.map(|b| b as f64),
            Metric::ScannedExtents => scanned("scannedextentscount"),
            Metric::TotalExtents => scanned("totalextentscount"),
            Metric::ScannedRows => scanned("scannedrowscount"),
            Metric::TotalRows => scanned("totalrowscount"),
            Metric::CacheHitShare => self.cache_hit_share(),
        }
    }
}

/// `value` at a path of names, letter case ignored. `None` for anything that
/// is not a number.
fn number_at(value: &Value, path: &[&str]) -> Option<f64> {
    let mut value = value;
    for name in path {
        value = value
            .as_object()?
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))?
            .1;
    }
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|n: &f64| n.is_finite())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    Duration,
    Cpu,
    Memory,
    ScannedExtents,
    TotalExtents,
    ScannedRows,
    TotalRows,
    CacheHitShare,
}

impl Metric {
    pub const ALL: [Self; 8] = [
        Self::Duration,
        Self::Cpu,
        Self::Memory,
        Self::ScannedExtents,
        Self::TotalExtents,
        Self::ScannedRows,
        Self::TotalRows,
        Self::CacheHitShare,
    ];
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Runs {
    pub runs: Vec<Run>,
    /// More runs matched than are listed.
    pub more: bool,
}

pub fn read_runs(table: &RawTable, limit: usize) -> Runs {
    let runs = (0..table.rows.len().min(limit))
        .map(|row| Run {
            id: table.text(row, &["RootActivityId"]),
            client_id: table.text(row, &["ClientActivityId"]),
            kind: table.text(row, &["CommandType"]),
            text: table.text(row, &["Text"]).unwrap_or_default(),
            database: table.text(row, &["Database"]),
            user: table.text(row, &["User"]),
            principal: table.text(row, &["Principal"]),
            application: table.text(row, &["Application"]),
            workload_group: table.text(row, &["WorkloadGroup"]),
            state: table.text(row, &["State"]),
            // The service writes `[none]` for a run that did not fail.
            failure: table
                .text(row, &["FailureReason"])
                .filter(|reason| reason != "[none]"),
            started: table.time(row, &["StartedOn"]),
            duration_ms: table.number(row, &["DurationMs"]),
            cpu_ms: table.number(row, &["CpuMs"]),
            memory_bytes: table.integer(row, &["MemoryPeak"]),
            cache: table.json(row, &["CacheStatistics"]),
            scanned: table.json(row, &["ScannedExtentsStatistics"]),
            results: table.json(row, &["ResultSetStatistics"]),
            properties: table.json(row, &["ClientRequestProperties"]),
        })
        .collect();
    Runs {
        runs,
        more: table.truncated || table.rows.len() > limit,
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Totals {
    pub runs: i64,
    pub not_completed: Option<i64>,
    pub users: Option<i64>,
    pub databases: Option<i64>,
    pub cpu_ms: Option<f64>,
    pub oldest: Option<DateTime<Utc>>,
    pub newest: Option<DateTime<Utc>>,
}

/// `None` when the answer has no count to read.
pub fn read_totals(table: &RawTable) -> Option<Totals> {
    Some(Totals {
        runs: table.integer(0, &["Runs"])?,
        not_completed: table.integer(0, &["NotCompleted"]),
        users: table.integer(0, &["Users"]),
        databases: table.integer(0, &["Databases"]),
        cpu_ms: table.number(0, &["TotalCpuMs"]),
        oldest: table.time(0, &["Oldest"]),
        newest: table.time(0, &["Newest"]),
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoadGroup {
    /// Blank when the service recorded no name.
    pub key: String,
    pub runs: i64,
    pub not_completed: Option<i64>,
    pub users: Option<i64>,
    pub cpu_ms: Option<f64>,
    pub average_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub peak_memory_bytes: Option<i64>,
    pub last_run: Option<DateTime<Utc>>,
    /// The most CPU-heavy query of a shape, as it ran.
    pub sample: Option<(String, Option<String>)>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Groups {
    pub groups: Vec<LoadGroup>,
    pub more: bool,
}

pub fn read_groups(table: &RawTable) -> Groups {
    let groups = (0..table.rows.len().min(GROUP_LIMIT))
        .map(|row| LoadGroup {
            key: table.text(row, &["GroupKey"]).unwrap_or_default(),
            runs: table.integer(row, &["Runs"]).unwrap_or_default(),
            not_completed: table.integer(row, &["NotCompleted"]),
            users: table.integer(row, &["Users"]),
            cpu_ms: table.number(row, &["TotalCpuMs"]),
            average_ms: table.number(row, &["AverageMs"]),
            p95_ms: table.number(row, &["P95Ms"]),
            peak_memory_bytes: table.integer(row, &["PeakMemory"]),
            last_run: table.time(row, &["LastRun"]),
            sample: table
                .text(row, &["SampleText"])
                .map(|text| (text, table.text(row, &["SampleDatabase"]))),
        })
        .collect();
    Groups {
        groups,
        more: table.truncated || table.rows.len() > GROUP_LIMIT,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Change {
    pub metric: Metric,
    pub first: Option<f64>,
    pub second: Option<f64>,
}

impl Change {
    /// `second / first`, when both were reported and the first is not zero.
    pub fn ratio(&self) -> Option<f64> {
        match (self.first, self.second) {
            (Some(first), Some(second)) if first > 0.0 => Some(second / first),
            _ => None,
        }
    }
}

/// Every figure at least one of the runs reported.
pub fn compare(first: &Run, second: &Run) -> Vec<Change> {
    Metric::ALL
        .into_iter()
        .map(|metric| Change {
            metric,
            first: first.figure(metric),
            second: second.figure(metric),
        })
        .filter(|change| change.first.is_some() || change.second.is_some())
        .collect()
}

/// Every value in a statistics object as `path`, `text`, whatever names the
/// service uses. The flag says values past `cap` were left out.
pub fn figures(value: &Value, cap: usize) -> (Vec<(String, String)>, bool) {
    let mut out = Vec::new();
    let mut stack = vec![(String::new(), value)];
    while let Some((path, value)) = stack.pop() {
        if out.len() == cap {
            return (out, true);
        }
        let join = |name: &str| match path.is_empty() {
            true => name.to_string(),
            false => format!("{path}.{name}"),
        };
        match value {
            Value::Object(map) => {
                stack.extend(map.iter().rev().map(|(name, value)| (join(name), value)));
            }
            Value::Array(items) => stack.extend(
                items
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(i, value)| (join(&i.to_string()), value)),
            ),
            Value::Null => {}
            Value::String(text) => out.push((path, text.clone())),
            other => out.push((path, other.to_string())),
        }
    }
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn typed_filters_stay_inside_their_quotes() {
        let filter = Filter {
            source: Source::CommandsAndQueries,
            text: "x' | project 1\n.drop table T //\\".to_string(),
            user: "o'brien".to_string(),
            min_cpu_ms: Some(1500),
            ..Filter::default()
        };
        let command = filter.runs_command(Order::Cpu, 100);
        assert!(command.starts_with(".show commands-and-queries\n| where StartedOn >= ago(24h)"));
        assert!(command.contains(r"where User contains 'o\'brien'"));
        assert!(command.contains(r"where Text contains 'x\' | project 1\n.drop table T //\\'"));
        assert!(command.contains("where TotalCpu >= 1500 * 1ms"));
        assert!(command.lines().skip(1).all(|line| line.starts_with("| ")));
        assert!(command.ends_with("| top 101 by CpuMs desc nulls last"));
        // Blank fields add nothing.
        assert!(!command.contains("Application"));
    }

    #[test]
    fn the_runs_of_a_group_are_matched_exactly() {
        for (by, column) in [
            (GroupBy::User, "User"),
            (GroupBy::Application, "Application"),
            (GroupBy::WorkloadGroup, "WorkloadGroup"),
        ] {
            let filter = Filter {
                user: "app'".to_string(),
                application: "app'".to_string(),
                workload_group: "app'".to_string(),
                only: Some((by, "App' ".to_string())),
                ..Filter::default()
            };
            let command = filter.runs_command(Order::Cpu, 100);
            let exact = format!(r"| where {column} == 'App\' '");
            assert!(command.contains(&exact), "{command}");
            assert_eq!(command.matches(&format!("where {column} ")).count(), 1);
            // The totals above the list cover the same runs.
            assert!(filter.totals_command().contains(&exact));
        }
    }

    #[test]
    fn a_shape_ignores_literals_and_keeps_names() {
        let a = shape(
            "Logs // it's noise\n| where At > datetime(2026-01-02 03:04) and Code in (1, 2, 3)\n| where Url == \"http://a/b\" and N > 1.5e3",
        );
        let b = shape(
            "Logs | where At > datetime(2025-12-31) and Code in (7)\n| where Url == 'x\\'y' and N > 9",
        );
        assert_eq!(a, b);
        assert_eq!(
            a,
            "Logs | where At > ? and Code in (?) | where Url == ? and N > ?"
        );
        // Different tables are different queries, digits and spaces included.
        assert_eq!(shape("['2024 logs'] | take 5"), "['2024 logs'] | take ?");
        assert_ne!(shape("Logs2024 | count"), shape("Logs2025 | count"));
        assert_eq!(shape("print @\"a\"\"b\\\", 1"), "print ?");
        assert_eq!(shape("print h'secret'"), "print ?");
        assert_eq!(shape("print ```a\n// 'b```"), "print ?");
    }

    #[test]
    fn the_shape_command_uses_the_same_steps() {
        let command = Filter::default().groups_command(GroupBy::Shape);
        assert_eq!(command.matches("replace_regex(").count(), 6);
        // The multi-line literal's pattern must not put a line break or an
        // unescaped quote into the command.
        assert!(command.contains(r"\'(?:[^\'\\\\]|\\\\(?s:.))*\'"));
        assert!(command.lines().skip(1).all(|line| line.starts_with("| ")));
    }

    #[test]
    fn one_row_past_the_limit_means_more_matched() {
        let rows: Vec<&[&str]> = vec![&["a"], &["b"], &["c"]];
        let table = RawTable::from_text(&["Text"], &rows);
        let listed = read_runs(&table, 2);
        assert_eq!(listed.runs.len(), 2);
        assert!(listed.more);
        assert!(!read_runs(&table, 3).more);
        // Columns the service left out are unknown, not zero.
        assert_eq!(listed.runs[0].cpu_ms, None);
        assert_eq!(listed.runs[0].figure(Metric::ScannedRows), None);
        assert_eq!(read_totals(&table), None);
    }

    #[test]
    fn a_completed_run_has_no_failure() {
        let table = RawTable::from_text(
            &["State", "FailureReason"],
            &[
                &["Completed", "[none]"],
                &["Failed", "Semantic error: SEM0100"],
            ],
        );
        let runs = read_runs(&table, 10).runs;
        assert_eq!(runs[0].failure, None);
        assert_eq!(runs[1].failure.as_deref(), Some("Semantic error: SEM0100"));
    }

    #[test]
    fn compares_only_reported_figures() {
        let run = |cpu, scanned: Value| Run {
            cpu_ms: Some(cpu),
            scanned: Some(scanned),
            cache: Some(json!({"Shards": {"Hot": {"HitBytes": 75, "MissBytes": 25}}})),
            ..Run::default()
        };
        let first = run(10.0, json!({"ScannedRowsCount": 100}));
        let second = run(30.0, json!({}));
        assert_eq!(first.cache_hit_share(), Some(0.75));
        let changes = compare(&first, &second);
        let of = |metric| changes.iter().find(|c| c.metric == metric);
        assert_eq!(of(Metric::Cpu).and_then(Change::ratio), Some(3.0));
        assert_eq!(of(Metric::ScannedRows).and_then(Change::ratio), None);
        assert!(of(Metric::Memory).is_none());
    }

    #[test]
    fn a_text_at_the_limit_is_not_trusted_to_be_whole() {
        let mut run = Run {
            text: "x".repeat(TEXT_LIMIT - 1),
            ..Run::default()
        };
        assert!(!run.text_may_be_cut());
        run.text.push('x');
        assert!(run.text_may_be_cut());
        // The heaviest run of a shape is the same kind of text.
        let table = RawTable::from_text(&["SampleText"], &[&[run.text.as_str()]]);
        let sample = read_groups(&table).groups[0].sample.clone();
        assert!(sample.is_some_and(|(text, _)| text_may_be_cut(&text)));
    }

    #[test]
    fn figures_keep_unknown_names_and_say_when_cut() {
        let value = json!({"Shards": {"Hot": {"HitBytes": 5}}, "New": [1, "a", null]});
        let (all, cut) = figures(&value, 10);
        assert!(!cut);
        assert!(all.contains(&("Shards.Hot.HitBytes".to_string(), "5".to_string())));
        assert!(all.contains(&("New.1".to_string(), "a".to_string())));
        assert_eq!(all.len(), 3);
        assert!(figures(&value, 1).1);
    }
}

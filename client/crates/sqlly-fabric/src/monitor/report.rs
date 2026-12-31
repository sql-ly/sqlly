//! The monitor's findings as rows plus notes, for the command line and MCP.

use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};

use super::history::{Columns, Freshness, HistoryRow, Window};
use super::live::Visibility;
use super::query_text::{CUT_MARK, EXAMPLE_LIMIT, QueryText, TEXT_LIMIT, hold_back, mark_cut};
use super::regression::Cause;
use super::rows::{ReadProblem, Rows, classify_error};
use super::{
    INSIGHTS_DELAY_MINUTES, INSIGHTS_KEEP_DAYS, capacity_history, correlate, cost, history, live,
    plan_store, pools, regression, sample,
};
use crate::capacity::health::AVERAGE_NOTE;
use crate::capacity::price::{CuPrice, PriceSource};
use crate::export::{csv_field, csv_notice, md_cell};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Live,
    History,
    TopCpu,
    LongRunning,
    FrequentlyRun,
    Regressions,
    PlanRegressions,
    PoolPressure,
    CapacityHistory,
}

impl Kind {
    pub const ALL: [Self; 9] = [
        Self::Live,
        Self::History,
        Self::TopCpu,
        Self::LongRunning,
        Self::FrequentlyRun,
        Self::Regressions,
        Self::PlanRegressions,
        Self::PoolPressure,
        Self::CapacityHistory,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::History => "history",
            Self::TopCpu => "top_cpu",
            Self::LongRunning => "long_running",
            Self::FrequentlyRun => "frequently_run",
            Self::Regressions => "regressions",
            Self::PlanRegressions => "plan_regressions",
            Self::PoolPressure => "pool_pressure",
            Self::CapacityHistory => "capacity_history",
        }
    }

    /// Accepts the name with `_` or `-`.
    pub fn from_name(name: &str) -> Result<Self, String> {
        let wanted = name.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL
            .into_iter()
            .find(|k| k.name() == wanted)
            .ok_or_else(|| {
                let names: Vec<&str> = Self::ALL.iter().map(|k| k.name()).collect();
                format!("unknown report `{name}`; use one of: {}", names.join(", "))
            })
    }

    pub fn sample(self, now: DateTime<Utc>) -> Rows {
        match self {
            Self::Live => sample::live(now),
            Self::History => sample::history(now),
            Self::TopCpu => sample::top_cpu(),
            Self::LongRunning => sample::long_running(now),
            Self::FrequentlyRun => sample::frequent(now),
            Self::Regressions => sample::regression_runs(),
            Self::PlanRegressions => Rows::default(),
            Self::PoolPressure => sample::pools(now),
            Self::CapacityHistory => sample::capacity(now),
        }
    }
}

/// What to ask the server for.
#[derive(Clone, Copy, Debug)]
pub struct Ask {
    pub hours: u32,
    /// History only: queries that ran at any moment of this interval.
    pub between: Option<(DateTime<Utc>, DateTime<Utc>)>,
    pub limit: u32,
    pub text: bool,
    /// The reduced form of `live` and `history`, for when the full one failed.
    pub simple: bool,
}

impl Kind {
    /// The T-SQL behind the report. `None` for capacity history, which is
    /// KQL on a table only the user can name.
    pub fn sql(self, ask: &Ask) -> Option<String> {
        Some(match self {
            Self::Live => live::sessions_sql(ask.limit, ask.text && !ask.simple),
            Self::History => history::history_sql(
                match ask.between {
                    Some((from, to)) => Window::Overlapping(from, to),
                    None => Window::LastHours(ask.hours),
                },
                ask.limit,
                Columns {
                    text: ask.text,
                    acceleration: !ask.simple,
                },
            ),
            Self::TopCpu => history::top_cpu_sql(ask.hours, ask.limit),
            Self::LongRunning => crate::insights::long_running_queries_sql(ask.limit),
            Self::FrequentlyRun => crate::insights::frequently_run_queries_sql(ask.limit),
            Self::Regressions => regression::runs_sql(7, 21, ask.text),
            Self::PlanRegressions => plan_store::plans_sql(30, ask.text),
            Self::PoolPressure => pools::pools_sql(ask.hours),
            Self::CapacityHistory => return None,
        })
    }

    /// Whether the read stops at [`Ask::limit`]; the others have their own.
    pub fn takes_limit(self) -> bool {
        matches!(
            self,
            Self::Live | Self::History | Self::TopCpu | Self::LongRunning | Self::FrequentlyRun
        )
    }

    /// Whether the reduced form is worth trying after `message`.
    pub fn has_simple_form(self, message: &str) -> bool {
        let problem = classify_error(message);
        match self {
            Self::History => problem == ReadProblem::MissingColumn,
            Self::Live => problem != ReadProblem::Throttled,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub kind: Kind,
    pub read_at: DateTime<Utc>,
    /// Limits of the figures, to be read with them.
    pub notes: Vec<String>,
    pub rows: Rows,
}

/// What is known besides the rows.
#[derive(Clone, Copy, Default)]
pub struct Context<'a> {
    pub price: Option<&'a CuPrice>,
    /// `live` only. `None` means the check was not made.
    pub visibility: Option<Visibility>,
    /// The read stopped at its row limit.
    pub cut_off: bool,
    /// Query text was asked for. Without it, text columns are removed.
    pub text: bool,
}

const CUT_OFF: &str = "The read stopped at its row limit, so this is not everything.";
const PART_COMPARED: &str =
    "Only part of the queries were compared, so a slower one can be missing here.";
const TEXT_CUT: &str = "Only the start of a long query is read. Text that ends with … was cut, so do not run it as it is.";

const TEXT_COLUMNS: [&str; 4] = [
    "command",
    "last_run_command",
    "sample_command",
    "query_text",
];

/// Replaces the query texts of a read that `may_show` does not accept, before
/// [`build`] sees them. Returns how many.
pub fn hold_back_texts(
    kind: Kind,
    rows: &mut Rows,
    instead: &str,
    may_show: impl Fn(&str) -> bool,
) -> usize {
    match kind {
        // Its `command` is only the type of the statement.
        Kind::Live => hold_back(rows, &["query_text"], TEXT_LIMIT, instead, may_show),
        Kind::Regressions | Kind::PlanRegressions => {
            hold_back(rows, &TEXT_COLUMNS, EXAMPLE_LIMIT, instead, may_show)
        }
        _ => {
            let examples = ["sample_command"];
            hold_back(rows, &examples, EXAMPLE_LIMIT, instead, &may_show)
                + hold_back(
                    rows,
                    &["command", "last_run_command", "query_text"],
                    TEXT_LIMIT,
                    instead,
                    |sql| sql == instead || may_show(sql),
                )
        }
    }
}

pub fn build(kind: Kind, mut rows: Rows, read_at: DateTime<Utc>, context: Context<'_>) -> Report {
    // `live` has a `command` column too, holding only the statement type.
    if !context.text && kind != Kind::Live {
        remove_columns(&mut rows, &TEXT_COLUMNS);
    } else if !context.text {
        remove_columns(&mut rows, &["query_text"]);
    }
    let mut notes = Vec::new();
    let pools_cut = kind == Kind::PoolPressure && rows.rows.len() >= pools::ROW_CAP;
    if context.cut_off || pools_cut {
        notes.push(CUT_OFF.to_string());
    }
    let rows = match kind {
        Kind::Live => {
            notes.push(
                match context.visibility {
                    Some(Visibility::AllSessions) => "Lists the sessions of all users.",
                    Some(Visibility::OwnOnly) => {
                        "Lists only your own sessions. Fabric shows other people's sessions to workspace admins only."
                    }
                    Some(Visibility::Unknown) | None => {
                        "It is not known whether this lists everyone's sessions. Without the workspace Admin role Fabric lists only your own."
                    }
                }
                .to_string(),
            );
            mark_cut(&mut rows);
            rows
        }
        Kind::History => {
            let read = history::read(&rows);
            insights_notes(&mut notes, Some(history::freshness(&read, read_at)));
            cost_notes(&mut notes, &read, context.price);
            mark_cut(&mut rows);
            with_cost(rows, &read, context.price)
        }
        Kind::TopCpu | Kind::LongRunning | Kind::FrequentlyRun => {
            mark_cut(&mut rows);
            insights_notes(&mut notes, None);
            rows
        }
        Kind::Regressions => {
            insights_notes(&mut notes, None);
            let found = regression::compare(&rows, context.cut_off);
            notes.push(format!(
                "Compared {} query shapes: the last 7 days against the 21 before, by median. {} more had fewer than {} runs on one side. Runs answered from the result cache are left out.",
                found.compared, found.too_few_runs, regression::MIN_RUNS
            ));
            if found.cut_off && !context.cut_off {
                notes.push(CUT_OFF.to_string());
            }
            if found.cut_off {
                notes.push(PART_COMPARED.to_string());
            }
            notes.push("Query Insights does not record plans, so this shows slower runs, not changed plans.".into());
            regression_rows(&found)
        }
        Kind::PlanRegressions => {
            let found = plan_store::compare(&rows, context.cut_off);
            notes.push(format!(
                "Compared {} queries with more than one plan in Query Store. {} more had fewer than {} runs on a plan.",
                found.compared, found.too_few_runs, plan_store::MIN_RUNS
            ));
            if found.cut_off && !context.cut_off {
                notes.push(CUT_OFF.to_string());
            }
            if found.cut_off {
                notes.push(PART_COMPARED.to_string());
            }
            plan_rows(&found)
        }
        Kind::PoolPressure => {
            insights_notes(&mut notes, None);
            notes.push("Fabric records a pool event when something changes, not at a steady pace, so a quiet stretch is not proof of spare capacity.".into());
            pressure_rows(&pools::pressure(&rows))
        }
        Kind::CapacityHistory => {
            notes.push("From the capacity overview events you store. Use billed on demand is not in them, and 30-second windows above 500 % are left out.".into());
            notes.push(AVERAGE_NOTE.into());
            capacity_rows(&capacity_history::read(&rows))
        }
    };
    if has_cut_text(&rows) {
        notes.push(TEXT_CUT.to_string());
    }
    Report {
        kind,
        read_at,
        notes,
        rows,
    }
}

fn has_cut_text(rows: &Rows) -> bool {
    rows.columns.iter().enumerate().any(|(i, column)| {
        TEXT_COLUMNS.iter().any(|t| column.eq_ignore_ascii_case(t))
            && rows.rows.iter().any(|row| {
                let cell = row.get(i).and_then(Option::as_deref);
                cell.is_some_and(|text| text.ends_with(CUT_MARK))
            })
    })
}

fn insights_notes(notes: &mut Vec<String>, freshness: Option<Freshness>) {
    match freshness {
        Some(Freshness::Newest { at, minutes }) => notes.push(format!(
            "Newest finished query: {} UTC, {minutes} minutes before this read.",
            at.format("%Y-%m-%d %H:%M")
        )),
        Some(Freshness::Nothing) => notes.push(
            "No finished queries are listed. Recent ones may not have been reported yet.".into(),
        ),
        None => {}
    }
    notes.push(format!(
        "Query Insights reports a query up to {INSIGHTS_DELAY_MINUTES} minutes after it ends, later under load, and keeps {INSIGHTS_KEEP_DAYS} days."
    ));
}

fn cost_notes(notes: &mut Vec<String>, rows: &[HistoryRow], price: Option<&CuPrice>) {
    let sum = cost::total(rows);
    let mut line = format!(
        "Estimate: {:.1} CU seconds for {} queries, from CPU time at Microsoft's published rate per warehouse core ({} CU, or {} CU with query acceleration).",
        sum.cu_seconds,
        sum.estimated,
        cost::CU_PER_CORE,
        cost::CU_PER_CORE_ACCELERATED
    );
    if let Some(price) = price {
        let source = match &price.source {
            PriceSource::Entered => "the price you entered".to_string(),
            PriceSource::RetailApi { fetched_at } => format!(
                "the Azure retail price for {} read on {}",
                price.region,
                fetched_at.format("%Y-%m-%d")
            ),
        };
        line.push_str(&format!(
            " That is {:.4} {} at {source}, {} per CU hour.",
            price.amount_for_cu_seconds(sum.cu_seconds),
            price.currency,
            price.per_cu_hour
        ));
    }
    notes.push(line);
    notes.push("Fabric bills the time compute nodes are active, not single queries, so this is a share of a capacity you already pay for and not a charge. Data scanned has no published rate and is not priced.".into());
    if sum.left_out > 0 {
        notes.push(format!(
            "{} queries have no estimate, because Fabric did not report their CPU time or whether they were accelerated.",
            sum.left_out
        ));
    }
}

fn remove_columns(rows: &mut Rows, names: &[&str]) {
    let keep: Vec<bool> = rows
        .columns
        .iter()
        .map(|c| !names.iter().any(|n| c.eq_ignore_ascii_case(n)))
        .collect();
    let mut at = keep.iter();
    rows.columns.retain(|_| *at.next().unwrap_or(&true));
    for row in &mut rows.rows {
        let mut at = keep.iter();
        row.retain(|_| *at.next().unwrap_or(&true));
    }
}

fn with_cost(mut rows: Rows, read: &[HistoryRow], price: Option<&CuPrice>) -> Rows {
    rows.columns.push("estimated_cu_seconds".into());
    if price.is_some() {
        rows.columns.push("estimated_amount".into());
    }
    for (cells, row) in rows.rows.iter_mut().zip(read) {
        let units = row.cu_seconds().ok();
        cells.push(units.map(|u| format!("{u:.3}")));
        if let Some(price) = price {
            cells.push(units.map(|u| format!("{:.6}", price.amount_for_cu_seconds(u))));
        }
    }
    rows
}

fn regression_rows(found: &regression::Report) -> Rows {
    Rows::new(
        &[
            "query_hash",
            "times_slower",
            "baseline_median_ms",
            "recent_median_ms",
            "baseline_runs",
            "recent_runs",
            "cause",
            "command",
        ],
        found
            .slower
            .iter()
            .map(|s| {
                vec![
                    Some(s.query_hash.clone()),
                    Some(format!("{:.1}", s.ratio())),
                    Some(format!("{:.0}", s.baseline_ms)),
                    Some(format!("{:.0}", s.recent_ms)),
                    Some(s.baseline_runs.to_string()),
                    Some(s.recent_runs.to_string()),
                    Some(
                        match s.cause {
                            Cause::MoreWork => "more CPU per run",
                            Cause::Waiting => "waiting, CPU did not grow",
                            Cause::Unknown => "unknown",
                        }
                        .to_string(),
                    ),
                    s.command.as_ref().map(QueryText::shown),
                ]
            })
            .collect(),
    )
}

fn plan_rows(found: &plan_store::PlanReport) -> Rows {
    Rows::new(
        &[
            "query_id",
            "better_plan_id",
            "better_avg_ms",
            "current_plan_id",
            "current_avg_ms",
            "current_last_run",
            "command",
        ],
        found
            .slower
            .iter()
            .map(|r| {
                vec![
                    Some(r.query_id.to_string()),
                    Some(r.better.plan_id.to_string()),
                    Some(format!("{:.1}", r.better.avg_ms)),
                    Some(r.current.plan_id.to_string()),
                    Some(format!("{:.1}", r.current.avg_ms)),
                    Some(r.current.last_run.to_rfc3339()),
                    r.command.as_ref().map(QueryText::shown),
                ]
            })
            .collect(),
    )
}

fn pressure_rows(spans: &[pools::PressureSpan]) -> Rows {
    Rows::new(
        &["sql_pool_name", "from", "to", "minutes"],
        spans
            .iter()
            .map(|s| {
                vec![
                    Some(s.pool.clone()),
                    Some(s.from.to_rfc3339()),
                    s.to.map(|t| t.to_rfc3339()),
                    s.length().map(|l| l.num_minutes().to_string()),
                ]
            })
            .collect(),
    )
}

fn capacity_rows(hours: &[capacity_history::CapacityHour]) -> Rows {
    let mut rows = Vec::new();
    for (id, name) in capacity_history::capacities(hours) {
        for day in capacity_history::by_day(hours, &id) {
            rows.push(vec![
                Some(name.clone()),
                Some(id.clone()),
                Some(day.day.to_string()),
                Some(format!("{:.1}", day.average_pct)),
                Some(format!("{:.1}", day.peak_pct)),
                Some(day.hours.to_string()),
            ]);
        }
    }
    Rows::new(
        &[
            "capacity",
            "capacity_id",
            "day",
            "average_pct",
            "peak_pct",
            "hours_with_data",
        ],
        rows,
    )
}

impl Report {
    /// Only the queries that ran in `from..to`, largest estimated use in it
    /// first, with a note on what Query Insights cannot tell about it.
    /// Matching is by time, as Microsoft documents for capacity spikes.
    pub fn during(mut self, from: DateTime<Utc>, to: DateTime<Utc>) -> Self {
        let read = history::read(&self.rows);
        self.rows.rows = correlate::overlapping(&read, from, to)
            .into_iter()
            .filter_map(|i| self.rows.rows.get(i).cloned())
            .collect();
        let gaps = history::gaps(from, to, self.read_at);
        if gaps.starts_before_retention {
            self.notes
                .push("The interval starts before the days Query Insights keeps.".into());
        }
        if gaps.ends_inside_delay {
            self.notes
                .push("The interval is so recent that some queries may not be listed yet.".into());
        }
        self.notes.push(
            "Matched by time: a capacity spike can also come from other items on the capacity."
                .into(),
        );
        self
    }

    pub fn to_value(&self) -> Value {
        let rows: Vec<Value> = self
            .rows
            .rows
            .iter()
            .map(|row| {
                let cells: Map<String, Value> = self
                    .rows
                    .columns
                    .iter()
                    .cloned()
                    .zip(row.iter().map(|c| json!(c)))
                    .collect();
                Value::Object(cells)
            })
            .collect();
        json!({
            "report": self.kind.name(),
            "read_at": self.read_at.to_rfc3339(),
            "notes": self.notes,
            "rows": rows,
        })
    }

    pub fn to_csv(&self) -> String {
        let line = |cells: Vec<String>| cells.join(",");
        // The other notes explain; this one changes what the rows are.
        let mut out = if self.notes.iter().any(|n| n == CUT_OFF) {
            csv_notice(CUT_OFF)
        } else {
            String::new()
        };
        out.push_str(&line(
            self.rows.columns.iter().map(|c| csv_field(c)).collect(),
        ));
        for row in &self.rows.rows {
            out.push('\n');
            out.push_str(&line(
                row.iter()
                    .map(|c| csv_field(c.as_deref().unwrap_or_default()))
                    .collect(),
            ));
        }
        out.push('\n');
        out
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        for note in &self.notes {
            out.push_str(&format!("- {note}\n"));
        }
        if self.rows.rows.is_empty() {
            out.push_str("\nNo rows.\n");
            return out;
        }
        let columns: Vec<String> = self.rows.columns.iter().map(|c| md_cell(c)).collect();
        out.push_str(&format!("\n| {} |\n", columns.join(" | ")));
        out.push_str(&format!("|{}\n", "---|".repeat(columns.len())));
        for row in &self.rows.rows {
            let cells: Vec<String> = row
                .iter()
                .map(|c| md_cell(c.as_deref().unwrap_or_default()))
                .collect();
            out.push_str(&format!("| {} |\n", cells.join(" | ")));
        }
        out
    }
}

/// `2026-12-20T10:00:00Z`, or the same without a zone, as UTC.
pub fn parse_interval(from: &str, to: &str) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
    let read = |name: &str, text: &str| {
        super::rows::parse_time(text)
            .ok_or_else(|| format!("`{name}` is not a time such as 2026-12-20T10:00:00Z"))
    };
    let (from, to) = (read("from", from)?, read("to", to)?);
    if to <= from {
        return Err("`to` must be later than `from`".into());
    }
    if to - from > Duration::days(INSIGHTS_KEEP_DAYS) {
        return Err(format!(
            "the interval is longer than {INSIGHTS_KEEP_DAYS} days"
        ));
    }
    Ok((from, to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 10, 0, 0).unwrap()
    }

    fn report(kind: Kind, context: Context<'_>) -> Report {
        build(kind, kind.sample(now()), now(), context)
    }

    #[test]
    fn names_round_trip() {
        for kind in Kind::ALL {
            assert_eq!(Kind::from_name(kind.name()), Ok(kind));
        }
        assert_eq!(Kind::from_name("top-cpu"), Ok(Kind::TopCpu));
        assert!(Kind::from_name("x").unwrap_err().contains("history"));
    }

    #[test]
    fn query_text_leaves_only_when_asked_for() {
        for kind in Kind::ALL {
            let text = report(kind, Context::default()).to_value().to_string();
            assert!(!text.contains("fact_sales"), "{}", kind.name());
        }
        let with = Context {
            text: true,
            ..Context::default()
        };
        assert!(report(Kind::History, with).to_csv().contains("fact_sales"));
        let live = report(Kind::Live, Context::default());
        assert!(live.rows.has("command") && !live.rows.has("query_text"));
    }

    #[test]
    fn a_held_back_text_is_in_no_report() {
        let with = Context {
            text: true,
            ..Context::default()
        };
        for kind in Kind::ALL {
            let mut rows = kind.sample(now());
            let has_text = report(kind, with).to_value().to_string();
            let held = hold_back_texts(kind, &mut rows, "[no]", |_| false);
            let after = build(kind, rows, now(), with).to_value().to_string();
            assert_eq!(held > 0, after != has_text, "{}", kind.name());
            assert!(!after.contains("fact_sales"), "{}: {after}", kind.name());
        }
    }

    #[test]
    fn cut_query_text_is_marked_and_explained() {
        let with = Context {
            text: true,
            ..Context::default()
        };
        assert!(
            !report(Kind::History, with)
                .notes
                .iter()
                .any(|n| n == TEXT_CUT)
        );
        for (kind, column, length) in [
            (Kind::Live, "query_text", 4000),
            (Kind::History, "command", 4000),
            (Kind::TopCpu, "sample_command", 1000),
            (Kind::Regressions, "command", 1000),
        ] {
            let mut rows = kind.sample(now());
            let at = rows.columns.iter().position(|c| c == column).unwrap();
            for row in &mut rows.rows {
                row[at] = Some("x".repeat(length));
            }
            let r = build(kind, rows, now(), with);
            assert!(r.notes.iter().any(|n| n == TEXT_CUT), "{}", kind.name());
            assert!(r.to_csv().contains('…'), "{}", kind.name());
        }
    }

    #[test]
    fn a_cut_comparison_says_that_only_part_was_compared() {
        for kind in [Kind::Regressions, Kind::PlanRegressions] {
            let cut = Context {
                cut_off: true,
                ..Context::default()
            };
            let has = |r: Report| r.notes.iter().any(|n| n == PART_COMPARED);
            assert!(has(report(kind, cut)));
            assert!(!has(report(kind, Context::default())));
        }
    }

    #[test]
    fn live_never_claims_everyone_without_the_check() {
        for visibility in [None, Some(Visibility::Unknown), Some(Visibility::OwnOnly)] {
            let r = report(
                Kind::Live,
                Context {
                    visibility,
                    ..Context::default()
                },
            );
            assert!(!r.notes.iter().any(|n| n.contains("all users")));
        }
    }

    #[test]
    fn an_amount_names_its_price() {
        let price = CuPrice {
            per_cu_hour: 0.18,
            currency: "USD".into(),
            region: String::new(),
            source: PriceSource::Entered,
        };
        let r = report(
            Kind::History,
            Context {
                price: Some(&price),
                ..Context::default()
            },
        );
        assert!(r.rows.has("estimated_amount"));
        assert!(r.notes.iter().any(|n| n.contains("the price you entered")));
        assert!(
            !report(Kind::History, Context::default())
                .rows
                .has("estimated_amount")
        );
    }

    #[test]
    fn during_keeps_only_the_interval() {
        let all = report(Kind::History, Context::default());
        let whole = all.rows.rows.len();
        let (from, to) = (now() - Duration::hours(1), now());
        let part = all.during(from, to);
        assert!(!part.rows.rows.is_empty() && part.rows.rows.len() < whole);
        assert!(part.notes.iter().any(|n| n.contains("so recent")));
    }

    #[test]
    fn every_report_renders() {
        for kind in Kind::ALL {
            let r = report(kind, Context::default());
            assert!(!r.notes.is_empty() && !r.to_markdown().is_empty());
            assert_eq!(r.to_csv().lines().count(), r.rows.rows.len() + 1);
        }
    }

    #[test]
    fn a_cut_off_read_says_so_in_every_format() {
        let cut = Context {
            cut_off: true,
            ..Context::default()
        };
        let r = report(Kind::History, cut);
        assert!(r.to_csv().starts_with("\"# The read stopped"));
        assert!(r.to_markdown().contains("row limit"));
        let run = vec![
            Some("h".to_string()),
            Some("1".into()),
            Some("5".into()),
            Some("5".into()),
        ];
        let rows = Rows::new(
            &[
                "query_hash",
                "is_recent",
                "total_elapsed_time_ms",
                "allocated_cpu_time_ms",
            ],
            vec![run; regression::ROW_CAP],
        );
        let r = build(Kind::Regressions, rows, now(), Context::default());
        assert!(r.notes.iter().any(|n| n == CUT_OFF));
    }

    #[test]
    fn a_capacity_average_says_idle_time_is_not_in_it() {
        let r = report(Kind::CapacityHistory, Context::default());
        assert!(r.notes.iter().any(|n| n.contains("idle or paused")));
    }

    #[test]
    fn an_interval_must_run_forward() {
        assert!(parse_interval("2026-12-20T10:00:00Z", "2026-12-20T11:00:00").is_ok());
        assert!(parse_interval("2026-12-20T11:00:00", "2026-12-20T10:00:00").is_err());
        assert!(parse_interval("now", "2026-12-20T10:00:00").is_err());
    }
}

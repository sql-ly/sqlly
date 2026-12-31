//! Pure model for the Kusto Stats tab (execution profiler).
//!
//! Turns the server statistics of each Kusto run into grouped key/value rows,
//! keeps the last few runs of a results pane for A/B comparison, works out
//! the comparison caveats and medians, and evaluates the local
//! recommendation rules against the statistics and the query text. No GPUI
//! and no I/O, so every rule is unit tested directly; `kusto_stats_pane`
//! paints the result.
//!
//! Honesty rules: a value the server did not report is "Not reported",
//! never 0; a delta exists only when both runs reported the value; medians
//! exist only for repeated runs of identical query text; recommendations
//! state their evidence and never rewrite the query.

use std::collections::VecDeque;
use std::hash::{Hash, Hasher};

#[cfg(not(target_arch = "wasm32"))]
use std::time::SystemTime;
#[cfg(target_arch = "wasm32")]
use web_time::SystemTime;

use sqlly_core::ServerStatistics;
use sqlly_lang::kql::pipeline::{StageKind, Statement, StatementKind, parse_queries};

use crate::number_format::{group_digits, millis as format_millis};

/// Runs kept per results pane for comparison.
pub(crate) const HISTORY_LIMIT: usize = 10;

/// Extents-scanned ratio at or above which a missing early time filter is
/// worth a suggestion.
const EXTENT_RATIO_THRESHOLD: f64 = 0.5;
/// A table with fewer extents than this cannot be pruned meaningfully.
const MIN_EXTENTS_FOR_PRUNING: u64 = 2;
/// Result size at or above which "return less data" is suggested.
const LARGE_RESULT_ROWS: u64 = 100_000;
const LARGE_RESULT_BYTES: u64 = 16 * 1024 * 1024;
/// Absolute difference in cache-hit ratio that makes two runs' cache state
/// "different".
const CACHE_RATIO_TOLERANCE: f64 = 0.10;

/// How a profiled run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunOutcome {
    Completed,
    Failed,
    Cancelled,
}

impl RunOutcome {
    fn label(self) -> String {
        crate::localization::text(match self {
            Self::Completed => "results.kusto_stats.status.completed",
            Self::Failed => "results.kusto_stats.status.failed",
            Self::Cancelled => "results.kusto_stats.status.cancelled",
        })
    }

    fn export_id(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Where a run was sent: the saved connection and the database. Two runs of
/// the same text against different targets are different measurements.
/// Empty fields mean "not known" and match anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RunTarget {
    pub connection_id: String,
    pub database: String,
}

impl RunTarget {
    fn is_known(&self) -> bool {
        !self.connection_id.is_empty()
    }

    /// False only when both targets are known and name different places.
    pub fn same_as(&self, other: &RunTarget) -> bool {
        !(self.is_known() && other.is_known()) || self == other
    }
}

/// One finished Kusto run as the Stats tab remembers it. Holds the query
/// text (for the recommendation rules and the opt-in export) but never any
/// result values.
#[derive(Debug, Clone)]
pub(crate) struct ProfiledRun {
    /// 1-based run number within this results pane.
    pub number: u64,
    pub finished_at: SystemTime,
    pub query_text: String,
    /// Hash of the whitespace-normalized query text, for "same query"
    /// checks. Process-local; never exported.
    pub query_hash: u64,
    pub outcome: RunOutcome,
    /// `None` when the server reported nothing.
    pub stats: Option<ServerStatistics>,
    /// The connection and database the run was sent to.
    pub target: RunTarget,
    /// The local recommendation rules' verdict for this run, evaluated when
    /// the run (or its late statistics) is recorded, never per paint.
    pub recommendations: Vec<Recommendation>,
}

impl ProfiledRun {
    pub fn new(
        number: u64,
        finished_at: SystemTime,
        query_text: &str,
        outcome: RunOutcome,
        stats: Option<ServerStatistics>,
    ) -> Self {
        let stats = stats.filter(has_any_statistic);
        Self {
            number,
            finished_at,
            query_hash: query_text_hash(query_text),
            recommendations: recommendations(stats.as_ref(), query_text),
            query_text: query_text.to_string(),
            outcome,
            stats,
            target: RunTarget::default(),
        }
    }

    pub fn with_target(mut self, target: RunTarget) -> Self {
        self.target = target;
        self
    }

    fn set_stats(&mut self, stats: Option<ServerStatistics>) {
        self.stats = stats.filter(has_any_statistic);
        self.recommendations = recommendations(self.stats.as_ref(), &self.query_text);
    }
}

fn normalized_query(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Hash of the query text with runs of whitespace collapsed, so re-running
/// the same query after reformatting still counts as the same text.
pub(crate) fn query_text_hash(text: &str) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    normalized_query(text).hash(&mut hasher);
    hasher.finish()
}

/// True when the statistics carry at least one reported value.
fn has_any_statistic(stats: &ServerStatistics) -> bool {
    !stats.raw_json.trim().is_empty()
        || STAT_METRICS
            .iter()
            .any(|metric| metric.numeric(stats).is_some())
        || stats.request_id.is_some()
}

/// The last [`HISTORY_LIMIT`] Kusto runs of one results pane plus the
/// Stats tab's choices (compare baseline, include query text in exports).
#[derive(Debug, Default)]
pub(crate) struct ProfileHistory {
    runs: VecDeque<ProfiledRun>,
    next_number: u64,
    /// Run number picked in the Compare menu.
    compare_with: Option<u64>,
    pub include_query_in_export: bool,
    /// Bumped by every change to the runs or the compare choice, so a
    /// painted table can be cached against it.
    revision: u64,
}

impl ProfileHistory {
    pub fn record(
        &mut self,
        finished_at: SystemTime,
        query_text: &str,
        outcome: RunOutcome,
        stats: Option<ServerStatistics>,
        target: RunTarget,
    ) {
        self.next_number += 1;
        self.revision += 1;
        self.runs.push_back(
            ProfiledRun::new(self.next_number, finished_at, query_text, outcome, stats)
                .with_target(target),
        );
        while self.runs.len() > HISTORY_LIMIT {
            self.runs.pop_front();
        }
        if self
            .compare_with
            .is_some_and(|n| !self.runs.iter().any(|r| r.number == n))
        {
            self.compare_with = None;
        }
    }

    pub fn latest(&self) -> Option<&ProfiledRun> {
        self.runs.back()
    }

    /// Changes whenever the runs or the compare choice do.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// An error reported after the run was recorded.
    pub fn mark_latest_failed(&mut self) {
        if let Some(run) = self.runs.back_mut() {
            run.outcome = RunOutcome::Failed;
            self.revision += 1;
        }
    }

    /// Statistics that arrived after the run was recorded.
    pub fn replace_latest_stats(&mut self, stats: ServerStatistics) {
        if let Some(run) = self.runs.back_mut() {
            let client_ms = run.stats.as_ref().and_then(|s| s.client_duration_ms);
            let mut stats = stats;
            if stats.client_duration_ms.is_none() {
                stats.client_duration_ms = client_ms;
            }
            run.set_stats(Some(stats));
            self.revision += 1;
        }
    }

    /// Runs the Compare menu offers: every remembered run but the latest,
    /// newest first.
    pub fn earlier_runs(&self) -> impl Iterator<Item = &ProfiledRun> {
        self.runs.iter().rev().skip(1)
    }

    pub fn set_compare(&mut self, number: Option<u64>) {
        self.compare_with = number;
        self.revision += 1;
    }

    /// The run picked as A, when it is still remembered and is not the
    /// latest run itself.
    pub fn baseline(&self) -> Option<&ProfiledRun> {
        let latest = self.latest()?.number;
        let wanted = self.compare_with?;
        (wanted != latest)
            .then(|| self.runs.iter().find(|r| r.number == wanted))
            .flatten()
    }

    /// Remembered runs of the same measurement as `run` (itself included):
    /// the same query text sent to the same connection and database. A run
    /// of that text against another cluster is not a repeat.
    pub fn runs_like(&self, run: &ProfiledRun) -> Vec<&ProfiledRun> {
        self.runs
            .iter()
            .filter(|r| r.query_hash == run.query_hash && r.target.same_as(&run.target))
            .collect()
    }
}

/// Group a metric row belongs to, in display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Request,
    Timing,
    Compute,
    Cache,
    DataScanned,
    Result,
}

impl Group {
    pub const ALL: [Group; 6] = [
        Group::Request,
        Group::Timing,
        Group::Compute,
        Group::Cache,
        Group::DataScanned,
        Group::Result,
    ];

    pub fn title(self) -> String {
        crate::localization::text(match self {
            Self::Request => "results.kusto_stats.group.request",
            Self::Timing => "results.kusto_stats.group.timing",
            Self::Compute => "results.kusto_stats.group.compute",
            Self::Cache => "results.kusto_stats.group.cache",
            Self::DataScanned => "results.kusto_stats.group.data_scanned",
            Self::Result => "results.kusto_stats.group.result",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Text,
    Millis,
    Bytes,
    Count,
}

/// One row of the Stats table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Metric {
    Status,
    RequestId,
    ServerDuration,
    ClientDuration,
    TotalCpu,
    PeakMemory,
    MemoryCacheHits,
    MemoryCacheMisses,
    DiskCacheHits,
    DiskCacheMisses,
    HotShardHitBytes,
    HotShardMissBytes,
    ColdShardHitBytes,
    ColdShardMissBytes,
    ExtentsScanned,
    ExtentsTotal,
    RowsScanned,
    RowsTotal,
    ResultRows,
    ResultBytes,
}

/// Every metric, in display order.
pub(crate) const METRICS: [Metric; 20] = [
    Metric::Status,
    Metric::RequestId,
    Metric::ServerDuration,
    Metric::ClientDuration,
    Metric::TotalCpu,
    Metric::PeakMemory,
    Metric::MemoryCacheHits,
    Metric::MemoryCacheMisses,
    Metric::DiskCacheHits,
    Metric::DiskCacheMisses,
    Metric::HotShardHitBytes,
    Metric::HotShardMissBytes,
    Metric::ColdShardHitBytes,
    Metric::ColdShardMissBytes,
    Metric::ExtentsScanned,
    Metric::ExtentsTotal,
    Metric::RowsScanned,
    Metric::RowsTotal,
    Metric::ResultRows,
    Metric::ResultBytes,
];

/// The numeric statistics (everything but status and request id).
const STAT_METRICS: [Metric; 18] = [
    Metric::ServerDuration,
    Metric::ClientDuration,
    Metric::TotalCpu,
    Metric::PeakMemory,
    Metric::MemoryCacheHits,
    Metric::MemoryCacheMisses,
    Metric::DiskCacheHits,
    Metric::DiskCacheMisses,
    Metric::HotShardHitBytes,
    Metric::HotShardMissBytes,
    Metric::ColdShardHitBytes,
    Metric::ColdShardMissBytes,
    Metric::ExtentsScanned,
    Metric::ExtentsTotal,
    Metric::RowsScanned,
    Metric::RowsTotal,
    Metric::ResultRows,
    Metric::ResultBytes,
];

impl Metric {
    /// Hot/cold shard byte counters, whose terms need explaining.
    pub fn is_shard_metric(self) -> bool {
        matches!(
            self,
            Self::HotShardHitBytes
                | Self::HotShardMissBytes
                | Self::ColdShardHitBytes
                | Self::ColdShardMissBytes
        )
    }

    pub fn group(self) -> Group {
        match self {
            Self::Status | Self::RequestId => Group::Request,
            Self::ServerDuration | Self::ClientDuration => Group::Timing,
            Self::TotalCpu | Self::PeakMemory => Group::Compute,
            Self::MemoryCacheHits
            | Self::MemoryCacheMisses
            | Self::DiskCacheHits
            | Self::DiskCacheMisses
            | Self::HotShardHitBytes
            | Self::HotShardMissBytes
            | Self::ColdShardHitBytes
            | Self::ColdShardMissBytes => Group::Cache,
            Self::ExtentsScanned | Self::ExtentsTotal | Self::RowsScanned | Self::RowsTotal => {
                Group::DataScanned
            }
            Self::ResultRows | Self::ResultBytes => Group::Result,
        }
    }

    pub fn label(self) -> String {
        crate::localization::text(match self {
            Self::Status => "results.kusto_stats.metric.status",
            Self::RequestId => "results.kusto_stats.metric.request_id",
            Self::ServerDuration => "results.kusto_stats.metric.server_duration",
            Self::ClientDuration => "results.kusto_stats.metric.client_duration",
            Self::TotalCpu => "results.kusto_stats.metric.total_cpu",
            Self::PeakMemory => "results.kusto_stats.metric.peak_memory",
            Self::MemoryCacheHits => "results.kusto_stats.metric.memory_cache_hits",
            Self::MemoryCacheMisses => "results.kusto_stats.metric.memory_cache_misses",
            Self::DiskCacheHits => "results.kusto_stats.metric.disk_cache_hits",
            Self::DiskCacheMisses => "results.kusto_stats.metric.disk_cache_misses",
            Self::HotShardHitBytes => "results.kusto_stats.metric.hot_shard_hit",
            Self::HotShardMissBytes => "results.kusto_stats.metric.hot_shard_miss",
            Self::ColdShardHitBytes => "results.kusto_stats.metric.cold_shard_hit",
            Self::ColdShardMissBytes => "results.kusto_stats.metric.cold_shard_miss",
            Self::ExtentsScanned => "results.kusto_stats.metric.extents_scanned",
            Self::ExtentsTotal => "results.kusto_stats.metric.extents_total",
            Self::RowsScanned => "results.kusto_stats.metric.rows_scanned",
            Self::RowsTotal => "results.kusto_stats.metric.rows_total",
            Self::ResultRows => "results.kusto_stats.metric.result_rows",
            Self::ResultBytes => "results.kusto_stats.metric.result_bytes",
        })
    }

    fn unit(self) -> Unit {
        match self {
            Self::Status | Self::RequestId => Unit::Text,
            Self::ServerDuration | Self::ClientDuration | Self::TotalCpu => Unit::Millis,
            Self::PeakMemory
            | Self::HotShardHitBytes
            | Self::HotShardMissBytes
            | Self::ColdShardHitBytes
            | Self::ColdShardMissBytes
            | Self::ResultBytes => Unit::Bytes,
            _ => Unit::Count,
        }
    }

    /// The reported number, or `None` when the server left it out.
    pub fn numeric(self, s: &ServerStatistics) -> Option<f64> {
        let n = |v: Option<u64>| v.map(|v| v as f64);
        match self {
            Self::Status | Self::RequestId => None,
            Self::ServerDuration => s.server_duration_ms,
            Self::ClientDuration => s.client_duration_ms,
            Self::TotalCpu => s.total_cpu_ms,
            Self::PeakMemory => n(s.peak_memory_bytes),
            Self::MemoryCacheHits => n(s.memory_cache_hits),
            Self::MemoryCacheMisses => n(s.memory_cache_misses),
            Self::DiskCacheHits => n(s.disk_cache_hits),
            Self::DiskCacheMisses => n(s.disk_cache_misses),
            Self::HotShardHitBytes => n(s.shards_hot_hit_bytes),
            Self::HotShardMissBytes => n(s.shards_hot_miss_bytes),
            Self::ColdShardHitBytes => n(s.shards_cold_hit_bytes),
            Self::ColdShardMissBytes => n(s.shards_cold_miss_bytes),
            Self::ExtentsScanned => n(s.extents_scanned),
            Self::ExtentsTotal => n(s.extents_total),
            Self::RowsScanned => n(s.rows_scanned),
            Self::RowsTotal => n(s.rows_total),
            Self::ResultRows => n(s.result_rows),
            Self::ResultBytes => n(s.result_bytes),
        }
    }

    /// The run's value as display text, `None` when not reported.
    fn display(self, run: &ProfiledRun) -> Option<String> {
        match self {
            Self::Status => Some(run.outcome.label()),
            Self::RequestId => run.stats.as_ref()?.request_id.clone(),
            _ => self
                .numeric(run.stats.as_ref()?)
                .map(|v| format_value(self.unit(), v)),
        }
    }
}

/// `text` cut to at most `max_chars` characters by replacing its middle
/// with an ellipsis, keeping both ends: a client request ID such as
/// `KD2RunQuery;26a93c11-…` is recognized by its prefix and its tail.
pub(crate) fn middle_ellipsis(text: &str, max_chars: usize) -> String {
    let len = text.chars().count();
    if len <= max_chars {
        return text.to_string();
    }
    if max_chars == 0 {
        return String::new();
    }
    let keep = max_chars - 1;
    let tail = keep / 2;
    let head = keep - tail;
    let mut out: String = text.chars().take(head).collect();
    out.push('\u{2026}');
    out.extend(text.chars().skip(len - tail));
    out
}

/// A byte count on the app's one (decimal) base.
fn format_bytes(bytes: f64) -> String {
    crate::number_format::short_bytes_f64(bytes)
}

fn format_value(unit: Unit, v: f64) -> String {
    match unit {
        Unit::Text => String::new(),
        Unit::Millis => format_millis(v),
        Unit::Bytes => format_bytes(v),
        Unit::Count => group_digits(v.max(0.0).round() as u64),
    }
}

/// A Δ cell: the formatted `B − A` and whether anything changed. An
/// unchanged value reads "—" and is painted muted; only real changes stand
/// out.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Delta {
    pub text: String,
    pub changed: bool,
}

/// Shown in the Δ column when both runs reported the same value.
pub(crate) const UNCHANGED_DELTA: &str = "\u{2014}";

/// Fewest identical-text runs that get a median column: the median of two
/// is only their mean, which says nothing the A/B columns do not.
pub(crate) const MEDIAN_MIN_RUNS: usize = 3;

/// `v` rounded the way [`format_value`] shows it, so a Δ is the difference
/// of the figures as shown (6.2 ms and 4.9 ms differ by 1.3 ms, whatever the
/// unrounded values were).
fn as_shown(unit: Unit, v: f64) -> f64 {
    match unit {
        Unit::Text => v,
        Unit::Count => v.max(0.0).round(),
        Unit::Millis => crate::number_format::millis_as_shown(v),
        Unit::Bytes => crate::number_format::bytes_as_shown(v),
    }
}

fn delta(unit: Unit, a: f64, b: f64) -> Delta {
    let (a, b) = (as_shown(unit, a), as_shown(unit, b));
    // A zero timing means the server measured nothing (a cached answer, a
    // run too short to register), not that the work vanished: no
    // "−100%" from or to it.
    let changed = b - a != 0.0 && !(unit == Unit::Millis && (a == 0.0 || b == 0.0));
    Delta {
        text: format_delta(unit, a, b),
        changed,
    }
}

/// `B − A` with sign and unit, plus the relative change when A is non-zero:
/// `+12.0 ms (+8%)`, `−3 (−25%)`, and "—" when nothing changed or when
/// either timing is zero. Both values are taken as shown (see [`as_shown`]).
fn format_delta(unit: Unit, a: f64, b: f64) -> String {
    let (a, b) = (as_shown(unit, a), as_shown(unit, b));
    if unit == Unit::Millis && (a == 0.0 || b == 0.0) {
        return UNCHANGED_DELTA.to_string();
    }
    let d = b - a;
    if d == 0.0 {
        return UNCHANGED_DELTA.to_string();
    }
    let sign = if d > 0.0 { "+" } else { "\u{2212}" };
    let magnitude = match unit {
        Unit::Count => group_digits(d.abs().round() as u64),
        other => format_value(other, d.abs()),
    };
    if a != 0.0 {
        let pct = (d / a * 100.0).abs();
        format!("{sign}{magnitude} ({sign}{pct:.0}%)")
    } else {
        // No percentage from zero; say so, so the column keeps one shape.
        crate::localization::format(
            "results.kusto_stats.delta_from_zero",
            &[("delta", format!("{sign}{magnitude}"))],
        )
    }
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let mid = values.len() / 2;
    Some(if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    })
}

/// One painted row. `None` cells say "Not reported" (or are blank for Δ).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatRow {
    pub metric: Metric,
    pub label: String,
    /// The latest run (B when comparing).
    pub value: Option<String>,
    /// The comparison run (A); `None` inside when A did not report it.
    pub baseline: Option<Option<String>>,
    /// `B − A`, only when both reported a number.
    pub delta: Option<Delta>,
    /// Median over repeated runs of identical text, when shown; `None`
    /// outside for the text rows (status, request id).
    pub median: Option<Option<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatGroup {
    pub group: Group,
    pub title: String,
    pub rows: Vec<StatRow>,
    /// Muted lines under the title: what the group's terms mean, and which
    /// of its rows the cluster left out.
    pub notes: Vec<String>,
}

/// The memory and disk cache counters: many clusters report none of them.
const CACHE_LOOKUP_METRICS: [Metric; 4] = [
    Metric::MemoryCacheHits,
    Metric::MemoryCacheMisses,
    Metric::DiskCacheHits,
    Metric::DiskCacheMisses,
];

/// Fold four "Not reported" cache rows into one note, and explain hot/cold.
fn tidy_cache_group(group: &mut StatGroup) {
    if group.group != Group::Cache {
        return;
    }
    let unreported =
        |row: &StatRow| row.value.is_none() && row.baseline.as_ref().is_none_or(|a| a.is_none());
    let lookups_missing = group
        .rows
        .iter()
        .filter(|r| CACHE_LOOKUP_METRICS.contains(&r.metric))
        .all(unreported);
    if lookups_missing {
        group
            .rows
            .retain(|r| !CACHE_LOOKUP_METRICS.contains(&r.metric));
        group.notes.push(crate::localization::text(
            "results.kusto_stats.group.cache_lookups_not_reported",
        ));
    }
    if group.rows.iter().any(|r| r.metric.is_shard_metric()) {
        group.notes.push(crate::localization::text(
            "results.kusto_stats.group.hot_cold_hint",
        ));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StatTable {
    pub groups: Vec<StatGroup>,
    pub comparing: bool,
    /// Number of identical-text runs behind the median column, when shown.
    pub median_runs: Option<usize>,
}

/// Build the grouped rows for `current`, optionally against `baseline`, with
/// a median column when `same_text` (runs sharing `current`'s query text,
/// `current` included) holds at least [`MEDIAN_MIN_RUNS`] runs that reported
/// statistics.
pub(crate) fn build_table(
    current: &ProfiledRun,
    baseline: Option<&ProfiledRun>,
    same_text: &[&ProfiledRun],
) -> StatTable {
    // Only runs that reported statistics count towards a median.
    let reported = same_text.iter().filter(|r| r.stats.is_some()).count();
    let median_runs = (reported >= MEDIAN_MIN_RUNS).then_some(reported);
    let groups = Group::ALL
        .iter()
        .map(|&group| StatGroup {
            group,
            title: group.title(),
            rows: METRICS
                .iter()
                .filter(|m| m.group() == group)
                .map(|&metric| {
                    let delta = baseline.and_then(|a| {
                        let av = metric.numeric(a.stats.as_ref()?)?;
                        let bv = metric.numeric(current.stats.as_ref()?)?;
                        Some(delta(metric.unit(), av, bv))
                    });
                    // Status and request id have no median: no cell at all.
                    let median = median_runs
                        .filter(|_| metric.unit() != Unit::Text)
                        .map(|_| {
                            let mut values: Vec<f64> = same_text
                                .iter()
                                .filter_map(|r| metric.numeric(r.stats.as_ref()?))
                                .collect();
                            if values.len() < MEDIAN_MIN_RUNS {
                                return None;
                            }
                            median(&mut values).map(|v| format_value(metric.unit(), v))
                        });
                    StatRow {
                        metric,
                        label: metric.label(),
                        value: metric.display(current),
                        baseline: baseline.map(|a| metric.display(a)),
                        delta,
                        median,
                    }
                })
                .collect(),
            notes: Vec::new(),
        })
        .map(|mut group| {
            tidy_cache_group(&mut group);
            group
        })
        .collect();
    StatTable {
        groups,
        comparing: baseline.is_some(),
        median_runs,
    }
}

/// Share of cache lookups served from memory or disk cache, when reported.
pub(crate) fn cache_hit_ratio(s: &ServerStatistics) -> Option<f64> {
    let pairs = [
        (s.memory_cache_hits, s.memory_cache_misses),
        (s.disk_cache_hits, s.disk_cache_misses),
    ];
    let mut hits = 0u64;
    let mut total = 0u64;
    let mut any = false;
    for (h, m) in pairs {
        if let (Some(h), Some(m)) = (h, m) {
            any = true;
            // Server-supplied counters: a nonsense value must not overflow.
            hits = hits.saturating_add(h);
            total = total.saturating_add(h).saturating_add(m);
        }
    }
    (any && total > 0).then(|| hits as f64 / total as f64)
}

/// A caution printed above a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Caveat {
    CacheDiffers,
    QueryDiffers,
    /// The runs went to different connections or databases.
    ConnectionDiffers,
    /// One run reported no server time and no CPU: most likely answered
    /// from the query results cache, so the numbers are not comparable.
    NoServerWork,
}

impl Caveat {
    pub fn text(self) -> String {
        crate::localization::text(match self {
            Self::CacheDiffers => "results.kusto_stats.caveat.cache_differs",
            Self::QueryDiffers => "results.kusto_stats.caveat.query_differs",
            Self::ConnectionDiffers => "results.kusto_stats.caveat.connection_differs",
            Self::NoServerWork => "results.kusto_stats.caveat.no_server_work",
        })
    }
}

pub(crate) fn compare_caveats(a: &ProfiledRun, b: &ProfiledRun) -> Vec<Caveat> {
    let mut caveats = Vec::new();
    let ratio = |r: &ProfiledRun| r.stats.as_ref().and_then(cache_hit_ratio);
    if let (Some(ra), Some(rb)) = (ratio(a), ratio(b))
        && (ra - rb).abs() >= CACHE_RATIO_TOLERANCE
    {
        caveats.push(Caveat::CacheDiffers);
    }
    if a.query_hash != b.query_hash {
        caveats.push(Caveat::QueryDiffers);
    }
    if !a.target.same_as(&b.target) {
        caveats.push(Caveat::ConnectionDiffers);
    }
    let no_server_work = |r: &ProfiledRun| {
        r.stats.as_ref().is_some_and(|s| {
            s.server_duration_ms == Some(0.0) && s.total_cpu_ms.is_none_or(|cpu| cpu == 0.0)
        })
    };
    if no_server_work(a) != no_server_work(b) {
        caveats.push(Caveat::NoServerWork);
    }
    caveats
}

/// Why a run has no statistics to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoStatsReason {
    ManagementCommand,
    Cancelled,
    NotReported,
}

impl NoStatsReason {
    pub fn text(self) -> String {
        crate::localization::text(match self {
            Self::ManagementCommand => "results.kusto_stats.state.no_stats_command",
            Self::Cancelled => "results.kusto_stats.state.no_stats_cancelled",
            Self::NotReported => "results.kusto_stats.state.no_stats_generic",
        })
    }
}

pub(crate) fn no_stats_reason(run: &ProfiledRun) -> Option<NoStatsReason> {
    if run.stats.is_some() {
        return None;
    }
    Some(
        if sqlly_lang::kql::pipeline::is_management_command(&run.query_text) {
            NoStatsReason::ManagementCommand
        } else if run.outcome == RunOutcome::Cancelled {
            NoStatsReason::Cancelled
        } else {
            NoStatsReason::NotReported
        },
    )
}

/// True when the run reported some, but not all, numeric statistics.
pub(crate) fn is_partial(run: &ProfiledRun) -> bool {
    run.stats.as_ref().is_some_and(|s| {
        STAT_METRICS
            .iter()
            .any(|metric| metric.numeric(s).is_none())
    })
}

// ---------------------------------------------------------------------------
// Recommendations
// ---------------------------------------------------------------------------

/// A local recommendation rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    EarlyTimeFilter,
    FilterBeforeDynamicParse,
    ProjectBeforeJoin,
    ReduceResultSize,
}

impl Rule {
    pub fn title(self) -> String {
        crate::localization::text(match self {
            Self::EarlyTimeFilter => "results.kusto_stats.rule.time_filter.title",
            Self::FilterBeforeDynamicParse => "results.kusto_stats.rule.dynamic_parse.title",
            Self::ProjectBeforeJoin => "results.kusto_stats.rule.project_early.title",
            Self::ReduceResultSize => "results.kusto_stats.rule.result_size.title",
        })
    }

    pub fn rationale(self) -> String {
        crate::localization::text(match self {
            Self::EarlyTimeFilter => "results.kusto_stats.rule.time_filter.rationale",
            Self::FilterBeforeDynamicParse => "results.kusto_stats.rule.dynamic_parse.rationale",
            Self::ProjectBeforeJoin => "results.kusto_stats.rule.project_early.rationale",
            Self::ReduceResultSize => "results.kusto_stats.rule.result_size.rationale",
        })
    }

    /// Microsoft documentation the rule is based on.
    pub fn doc_url(self) -> &'static str {
        match self {
            Self::EarlyTimeFilter => "https://learn.microsoft.com/kusto/query/best-practices",
            Self::FilterBeforeDynamicParse => {
                "https://learn.microsoft.com/kusto/query/best-practices#dynamic-columns"
            }
            Self::ProjectBeforeJoin => "https://learn.microsoft.com/kusto/query/join-operator",
            Self::ReduceResultSize => "https://learn.microsoft.com/kusto/concepts/query-limits",
        }
    }
}

/// The fact a recommendation rests on.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Evidence {
    ExtentsScanned {
        scanned: u64,
        total: u64,
    },
    NoTimeFilter,
    LateTimeFilter {
        stage_number: usize,
        after: String,
    },
    DynamicBeforeFilter {
        parse_stage: usize,
        operator: String,
        filter_stage: usize,
    },
    NoProjectBefore {
        operator: String,
        stage_number: usize,
    },
    ResultSize {
        rows: Option<u64>,
        bytes: Option<u64>,
    },
}

impl Evidence {
    pub fn text(&self) -> String {
        match self {
            Self::ExtentsScanned { scanned, total } => {
                let pct = if *total > 0 {
                    (*scanned as f64 / *total as f64 * 100.0).round() as u64
                } else {
                    0
                };
                crate::localization::format(
                    "results.kusto_stats.evidence.extents_scanned",
                    &[
                        ("scanned", group_digits(*scanned)),
                        ("total", group_digits(*total)),
                        ("percent", pct.to_string()),
                    ],
                )
            }
            Self::NoTimeFilter => {
                crate::localization::text("results.kusto_stats.evidence.no_time_filter")
            }
            Self::LateTimeFilter {
                stage_number,
                after,
            } => crate::localization::format(
                "results.kusto_stats.evidence.late_time_filter",
                &[
                    ("stage_number", stage_number.to_string()),
                    ("operator", after.clone()),
                ],
            ),
            Self::DynamicBeforeFilter {
                parse_stage,
                operator,
                filter_stage,
            } => crate::localization::format(
                "results.kusto_stats.evidence.dynamic_before_filter",
                &[
                    ("parse_stage", parse_stage.to_string()),
                    ("operator", operator.clone()),
                    ("filter_stage", filter_stage.to_string()),
                ],
            ),
            Self::NoProjectBefore {
                operator,
                stage_number,
            } => crate::localization::format(
                "results.kusto_stats.evidence.no_project_before",
                &[
                    ("operator", operator.clone()),
                    ("stage_number", stage_number.to_string()),
                ],
            ),
            Self::ResultSize { rows, bytes } => {
                let not_reported =
                    || crate::localization::text("results.kusto_stats.evidence.size_not_reported");
                crate::localization::format(
                    "results.kusto_stats.evidence.result_size",
                    &[
                        ("rows", rows.map(group_digits).unwrap_or_else(not_reported)),
                        (
                            "size",
                            bytes
                                .map(|b| format_bytes(b as f64))
                                .unwrap_or_else(not_reported),
                        ),
                    ],
                )
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Recommendation {
    pub rule: Rule,
    pub evidence: Vec<Evidence>,
}

/// Words that mark a `where` stage as a time filter.
const TIME_FILTER_MARKERS: &[&str] = &[
    "ago(",
    "now(",
    "datetime(",
    "between",
    "startofday(",
    "startofweek(",
    "startofmonth(",
    "startofyear(",
    "endofday(",
    "ingestion_time()",
    "timestamp",
    "timegenerated",
];

const DYNAMIC_PARSERS: &[&str] = &[
    "parse_json(",
    "todynamic(",
    "parse_xml(",
    "extract_json(",
    "extractjson(",
];

fn is_project_operator(op: &str) -> bool {
    matches!(op, "project" | "project-away" | "project-keep")
}

/// The tabular statements of the script, last one first (the one that
/// returns the rows the user sees).
fn tabular_statements(script: &sqlly_lang::kql::pipeline::Script) -> Vec<&Statement> {
    script
        .statements
        .iter()
        .rev()
        .filter(|s| s.kind == StatementKind::Tabular && !s.stages.is_empty())
        .collect()
}

/// The query as the rules read it: parsed once, with one lowercased copy
/// (ASCII lowercasing keeps every byte offset).
struct ParsedQuery<'a> {
    statements: Vec<&'a Statement>,
    lower: String,
}

fn time_filter_rule(stats: &ServerStatistics, query: &ParsedQuery<'_>) -> Option<Recommendation> {
    let scanned = stats.extents_scanned?;
    let total = stats.extents_total?;
    if total < MIN_EXTENTS_FOR_PRUNING || (scanned as f64 / total as f64) < EXTENT_RATIO_THRESHOLD {
        return None;
    }
    let statement = *query.statements.first()?;
    let lower = &query.lower;
    let first_time_filter = statement.stages.iter().skip(1).find(|stage| {
        stage.kind == StageKind::Filter && {
            let text = &lower[stage.start..stage.end];
            TIME_FILTER_MARKERS.iter().any(|m| text.contains(m))
        }
    });
    let extents = Evidence::ExtentsScanned { scanned, total };
    match first_time_filter {
        None => Some(Recommendation {
            rule: Rule::EarlyTimeFilter,
            evidence: vec![extents, Evidence::NoTimeFilter],
        }),
        Some(filter) => {
            // Early means only filters sit between the source and it.
            let blocker = statement.stages[1..filter.index]
                .iter()
                .find(|s| s.kind != StageKind::Filter)?;
            Some(Recommendation {
                rule: Rule::EarlyTimeFilter,
                evidence: vec![
                    extents,
                    Evidence::LateTimeFilter {
                        stage_number: filter.index + 1,
                        after: blocker.operator.clone(),
                    },
                ],
            })
        }
    }
}

fn dynamic_parse_rule(query: &ParsedQuery<'_>) -> Option<Recommendation> {
    let lower = &query.lower;
    for statement in &query.statements {
        let parse = statement.stages.iter().skip(1).find(|stage| {
            stage.kind != StageKind::Filter && {
                let text = &lower[stage.start..stage.end];
                DYNAMIC_PARSERS.iter().any(|p| text.contains(p))
            }
        });
        let Some(parse) = parse else { continue };
        if let Some(filter) = statement
            .stages
            .iter()
            .skip(parse.index + 1)
            .find(|s| s.kind == StageKind::Filter)
        {
            return Some(Recommendation {
                rule: Rule::FilterBeforeDynamicParse,
                evidence: vec![Evidence::DynamicBeforeFilter {
                    parse_stage: parse.index + 1,
                    operator: parse.operator.clone(),
                    filter_stage: filter.index + 1,
                }],
            });
        }
    }
    None
}

fn project_rule(query: &ParsedQuery<'_>) -> Option<Recommendation> {
    for statement in &query.statements {
        let stages = &statement.stages;
        // `summarize` is left alone: it already drops every column it does
        // not group or aggregate, so a project before it changes nothing.
        let join = stages.iter().skip(1).find(|s| s.kind == StageKind::Join);
        if let Some(join) = join
            && !stages[1..join.index]
                .iter()
                .any(|s| is_project_operator(&s.operator))
        {
            return Some(Recommendation {
                rule: Rule::ProjectBeforeJoin,
                evidence: vec![Evidence::NoProjectBefore {
                    operator: join.operator.clone(),
                    stage_number: join.index + 1,
                }],
            });
        }
    }
    None
}

fn result_size_rule(stats: &ServerStatistics) -> Option<Recommendation> {
    let large = stats.result_rows.is_some_and(|r| r >= LARGE_RESULT_ROWS)
        || stats.result_bytes.is_some_and(|b| b >= LARGE_RESULT_BYTES);
    large.then(|| Recommendation {
        rule: Rule::ReduceResultSize,
        evidence: vec![Evidence::ResultSize {
            rows: stats.result_rows,
            bytes: stats.result_bytes,
        }],
    })
}

/// Evaluate every rule. Management commands and T-SQL get no suggestions. Parses the
/// query, so it runs when a run is recorded ([`ProfiledRun`] keeps the
/// result), not on the paint path.
pub(crate) fn recommendations(
    stats: Option<&ServerStatistics>,
    query: &str,
) -> Vec<Recommendation> {
    if sqlly_lang::kql::pipeline::is_management_command(query)
        || sqlly_lang::kql::request::is_tsql(query)
    {
        return Vec::new();
    }
    let script = parse_queries(query);
    let parsed = ParsedQuery {
        statements: tabular_statements(&script),
        lower: query.to_ascii_lowercase(),
    };
    let mut out = Vec::new();
    out.extend(stats.and_then(|s| time_filter_rule(s, &parsed)));
    out.extend(dynamic_parse_rule(&parsed));
    out.extend(project_rule(&parsed));
    out.extend(stats.and_then(result_size_rule));
    out
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

fn sha256_hex(text: &str) -> String {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(normalized_query(text).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn rfc3339(at: SystemTime) -> String {
    let ms = at
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap_or_default()
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// The statistics an export carries: the request id and the numeric metrics
/// the Stats table shows, each named explicitly. A field added to
/// [`ServerStatistics`] later (a principal, a cluster URL, another raw
/// payload) is not exported until it is listed here.
fn exported_statistics(s: &ServerStatistics) -> serde_json::Value {
    serde_json::json!({
        "request_id": s.request_id,
        "server_duration_ms": s.server_duration_ms,
        "client_duration_ms": s.client_duration_ms,
        "total_cpu_ms": s.total_cpu_ms,
        "peak_memory_bytes": s.peak_memory_bytes,
        "memory_cache_hits": s.memory_cache_hits,
        "memory_cache_misses": s.memory_cache_misses,
        "disk_cache_hits": s.disk_cache_hits,
        "disk_cache_misses": s.disk_cache_misses,
        "shards_hot_hit_bytes": s.shards_hot_hit_bytes,
        "shards_hot_miss_bytes": s.shards_hot_miss_bytes,
        "shards_cold_hit_bytes": s.shards_cold_hit_bytes,
        "shards_cold_miss_bytes": s.shards_cold_miss_bytes,
        "extents_scanned": s.extents_scanned,
        "extents_total": s.extents_total,
        "rows_scanned": s.rows_scanned,
        "rows_total": s.rows_total,
        "result_rows": s.result_rows,
        "result_bytes": s.result_bytes,
    })
}

/// The redacted profile written by Export profile: normalized statistics of
/// each run (role `A` / `B` / `latest`), outcome, time and a SHA-256 of the
/// query text. The query text itself only when `include_query`; never the
/// raw provider payload or any result value.
pub(crate) fn redacted_profile_json(
    runs: &[(&str, &ProfiledRun)],
    include_query: bool,
    exported_at: SystemTime,
) -> String {
    let runs: Vec<serde_json::Value> = runs
        .iter()
        .map(|(role, run)| {
            let statistics = run.stats.as_ref().map(exported_statistics);
            let mut entry = serde_json::json!({
                "role": role,
                "run_number": run.number,
                "finished_at": rfc3339(run.finished_at),
                "outcome": run.outcome.export_id(),
                "query_sha256": sha256_hex(&run.query_text),
                "statistics": statistics,
            });
            if include_query && let Some(map) = entry.as_object_mut() {
                map.insert(
                    "query_text".to_string(),
                    serde_json::Value::String(run.query_text.clone()),
                );
            }
            entry
        })
        .collect();
    let doc = serde_json::json!({
        "format": "sqlly.kusto-profile",
        "version": 1,
        "exported_at": rfc3339(exported_at),
        "query_text_included": include_query,
        "runs": runs,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn middle_ellipsis_keeps_both_ends_within_the_budget() {
        let id = "KD2RunQuery;26a93c11-5d1e-4b7a-9f2e-0c3d8b1a7e44";
        assert_eq!(middle_ellipsis(id, 100), id);
        let cut = middle_ellipsis(id, 24);
        assert_eq!(cut.chars().count(), 24);
        assert!(cut.starts_with("KD2RunQuery"), "{cut}");
        assert!(cut.ends_with("7e44"), "{cut}");
        assert!(cut.contains('\u{2026}'));
        assert_eq!(middle_ellipsis("abc", 0), "");
        assert_eq!(middle_ellipsis("abcdef", 1), "\u{2026}");
    }

    const FIXTURE: &str = include_str!(
        "../../../../crates/sqlly-engines/tests/fixtures/kusto/resource_consumption.json"
    );

    fn fixture_stats() -> ServerStatistics {
        sqlly_engines::kusto::format::parse_resource_consumption(FIXTURE)
    }

    fn run(n: u64, text: &str, stats: Option<ServerStatistics>) -> ProfiledRun {
        ProfiledRun::new(
            n,
            SystemTime::UNIX_EPOCH,
            text,
            RunOutcome::Completed,
            stats,
        )
    }

    fn row(table: &StatTable, metric: Metric) -> &StatRow {
        table
            .groups
            .iter()
            .flat_map(|g| &g.rows)
            .find(|r| r.metric == metric)
            .expect("metric row")
    }

    fn rules(recs: &[Recommendation]) -> Vec<Rule> {
        recs.iter().map(|r| r.rule).collect()
    }

    #[test]
    fn every_metric_appears_once_in_its_group_in_display_order() {
        let r = run(1, "T", Some(fixture_stats()));
        let table = build_table(&r, None, &[&r]);
        let groups: Vec<_> = table.groups.iter().map(|g| g.group).collect();
        assert_eq!(groups, Group::ALL);
        let metrics: Vec<_> = table
            .groups
            .iter()
            .flat_map(|g| g.rows.iter().map(|r| r.metric))
            .collect();
        assert_eq!(metrics, METRICS);
        assert!(!table.comparing);
        assert_eq!(table.median_runs, None);
    }

    #[test]
    fn fixture_maps_to_formatted_values() {
        let r = run(1, "T", Some(fixture_stats()));
        let t = build_table(&r, None, &[&r]);
        assert_eq!(row(&t, Metric::Status).value.as_deref(), Some("Completed"));
        assert_eq!(
            row(&t, Metric::ServerDuration).value.as_deref(),
            Some("140.6 ms")
        );
        assert_eq!(row(&t, Metric::TotalCpu).value.as_deref(), Some("218.8 ms"));
        assert_eq!(
            row(&t, Metric::PeakMemory).value.as_deref(),
            Some("53.1 MB")
        );
        assert_eq!(
            row(&t, Metric::MemoryCacheHits).value.as_deref(),
            Some("46")
        );
        assert_eq!(
            row(&t, Metric::HotShardHitBytes).value.as_deref(),
            Some("1 MB")
        );
        assert_eq!(
            row(&t, Metric::RowsScanned).value.as_deref(),
            Some("14,821")
        );
        assert_eq!(row(&t, Metric::ResultRows).value.as_deref(), Some("5"));
        assert_eq!(row(&t, Metric::ResultBytes).value.as_deref(), Some("500 B"));
    }

    #[test]
    fn unreported_values_are_none_never_zero() {
        // The fixture has no request id or client duration; a real zero
        // (cold shard bytes) stays a zero.
        let r = run(1, "T", Some(fixture_stats()));
        let t = build_table(&r, None, &[&r]);
        assert_eq!(row(&t, Metric::RequestId).value, None);
        assert_eq!(row(&t, Metric::ClientDuration).value, None);
        assert_eq!(
            row(&t, Metric::ColdShardHitBytes).value.as_deref(),
            Some("0 B")
        );
        assert!(is_partial(&r));
    }

    #[test]
    fn empty_statistics_count_as_not_reported() {
        let r = run(1, "T | take 1", Some(ServerStatistics::default()));
        assert!(r.stats.is_none());
        assert_eq!(no_stats_reason(&r), Some(NoStatsReason::NotReported));
        let cmd = run(2, ".show tables", None);
        assert_eq!(
            no_stats_reason(&cmd),
            Some(NoStatsReason::ManagementCommand)
        );
        let cancelled =
            ProfiledRun::new(3, SystemTime::UNIX_EPOCH, "T", RunOutcome::Cancelled, None);
        assert_eq!(no_stats_reason(&cancelled), Some(NoStatsReason::Cancelled));
        assert_eq!(no_stats_reason(&run(4, "T", Some(fixture_stats()))), None);
    }

    #[test]
    fn failed_run_keeps_its_statistics() {
        let r = ProfiledRun::new(
            1,
            SystemTime::UNIX_EPOCH,
            "T",
            RunOutcome::Failed,
            Some(fixture_stats()),
        );
        let t = build_table(&r, None, &[&r]);
        assert_eq!(row(&t, Metric::Status).value.as_deref(), Some("Failed"));
        assert_eq!(row(&t, Metric::ExtentsScanned).value.as_deref(), Some("3"));
    }

    #[test]
    fn compare_adds_baseline_and_delta_only_when_both_reported() {
        let mut a_stats = fixture_stats();
        a_stats.server_duration_ms = Some(100.0);
        a_stats.rows_scanned = None;
        let mut b_stats = fixture_stats();
        b_stats.server_duration_ms = Some(150.0);
        let a = run(1, "T | take 5", Some(a_stats));
        let b = run(2, "T | take 5", Some(b_stats));
        let t = build_table(&b, Some(&a), &[&b]);
        assert!(t.comparing);
        let dur = row(&t, Metric::ServerDuration);
        assert_eq!(dur.baseline, Some(Some("100.0 ms".to_string())));
        assert_eq!(
            dur.delta,
            Some(Delta {
                text: "+50.0 ms (+50%)".to_string(),
                changed: true,
            })
        );
        let scanned = row(&t, Metric::RowsScanned);
        assert_eq!(scanned.baseline, Some(None));
        assert_eq!(scanned.delta, None);
        // Unchanged reads as a dash, not "0", and is not emphasized.
        assert_eq!(
            row(&t, Metric::MemoryCacheHits).delta,
            Some(Delta {
                text: "\u{2014}".to_string(),
                changed: false,
            })
        );
        assert_eq!(row(&t, Metric::Status).delta, None);
    }

    // Regression (R-N10): the cells read 6.2 ms and 4.9 ms but Δ said
    // −1.2 ms because it came from the unrounded values.
    #[test]
    fn delta_is_the_difference_of_the_figures_as_shown() {
        assert_eq!(format_value(Unit::Millis, 6.24), "6.2 ms");
        assert_eq!(format_value(Unit::Millis, 4.94), "4.9 ms");
        assert_eq!(
            format_delta(Unit::Millis, 6.24, 4.94),
            "\u{2212}1.3 ms (\u{2212}21%)"
        );
        // Values that show the same are unchanged, whatever lies below.
        let same = delta(Unit::Millis, 140.61, 140.64);
        assert_eq!(same.text, "\u{2014}");
        assert!(!same.changed);
        assert_eq!(format_value(Unit::Bytes, 1100.0), "1.1 KB");
        assert_eq!(format_value(Unit::Bytes, 1300.0), "1.3 KB");
        // 1.1 KB to 1.3 KB: 0.2 KB as shown, which is 200 bytes (sizes are
        // decimal, the same base as the Extent X-ray).
        assert_eq!(format_delta(Unit::Bytes, 1100.0, 1300.0), "+200 B (+18%)");
        assert_eq!(format_value(Unit::Bytes, 16_000_000.0), "16 MB");
        // 1.23 s to 2.35 s.
        assert_eq!(format_delta(Unit::Millis, 1234.0, 2346.0), "+1.12 s (+91%)");
    }

    // Regression (R-N11): run B's CPU read 0.0 ms and Δ said "−100%"; a
    // zero timing is not a measured change.
    #[test]
    fn a_zero_timing_has_no_delta_or_percentage() {
        let gone = delta(Unit::Millis, 31.2, 0.0);
        assert_eq!(gone.text, "\u{2014}");
        assert!(!gone.changed);
        let from_zero = delta(Unit::Millis, 0.0, 12.0);
        assert_eq!(from_zero.text, "\u{2014}");
        assert!(!from_zero.changed);
        // Counts keep their real drop to zero.
        assert_eq!(
            format_delta(Unit::Count, 4.0, 0.0),
            "\u{2212}4 (\u{2212}100%)"
        );

        // In the table: B reported 0 CPU; A's figure stays, Δ is a dash.
        // When B leaves CPU out, it reads "Not reported" and there is no Δ.
        let mut a_stats = fixture_stats();
        a_stats.total_cpu_ms = Some(31.2);
        let mut b_stats = fixture_stats();
        b_stats.total_cpu_ms = Some(0.0);
        let a = run(1, "T | take 5", Some(a_stats));
        let b = run(2, "T | take 5", Some(b_stats.clone()));
        let t = build_table(&b, Some(&a), &[&b]);
        let cpu = row(&t, Metric::TotalCpu);
        assert_eq!(cpu.value.as_deref(), Some("0.0 ms"));
        assert_eq!(
            cpu.delta,
            Some(Delta {
                text: "\u{2014}".to_string(),
                changed: false,
            })
        );
        b_stats.total_cpu_ms = None;
        let b = run(2, "T | take 5", Some(b_stats));
        let t = build_table(&b, Some(&a), &[&b]);
        let cpu = row(&t, Metric::TotalCpu);
        assert_eq!(cpu.value, None, "painted as Not reported");
        assert_eq!(cpu.delta, None);
    }

    #[test]
    fn delta_formats_sign_unit_and_percent() {
        assert_eq!(
            format_delta(Unit::Count, 4.0, 3.0),
            "\u{2212}1 (\u{2212}25%)"
        );
        assert_eq!(format_delta(Unit::Count, 0.0, 7.0), "+7 (from 0)");
        assert_eq!(format_delta(Unit::Millis, 140.6, 140.6), "\u{2014}");
        assert!(!delta(Unit::Bytes, 0.0, 0.0).changed);
        assert!(delta(Unit::Count, 3.0, 4.0).changed);
        assert_eq!(format_delta(Unit::Bytes, 1000.0, 3000.0), "+2 KB (+200%)");
        assert_eq!(
            format_delta(Unit::Millis, 2000.0, 500.0),
            "\u{2212}1.50 s (\u{2212}75%)"
        );
    }

    #[test]
    fn caveats_flag_cache_and_text_differences() {
        let warm = fixture_stats(); // 48 of 52 lookups hit
        let mut cold = fixture_stats();
        cold.memory_cache_hits = Some(1);
        cold.memory_cache_misses = Some(48);
        let a = run(1, "T | take 5", Some(cold));
        let b = run(2, "T  |  take 5", Some(warm.clone()));
        assert_eq!(compare_caveats(&a, &b), vec![Caveat::CacheDiffers]);
        let c = run(3, "T | take 6", Some(warm.clone()));
        let d = run(4, "T | take 5", Some(warm));
        assert_eq!(compare_caveats(&c, &d), vec![Caveat::QueryDiffers]);
        assert!(compare_caveats(&d, &d.clone()).is_empty());

        let mut cached = fixture_stats();
        cached.server_duration_ms = Some(0.0);
        cached.total_cpu_ms = Some(0.0);
        let mut worked = fixture_stats();
        worked.server_duration_ms = Some(3.5);
        let e = run(5, "T | take 5", Some(cached.clone()));
        let f = run(6, "T | take 5", Some(worked));
        assert_eq!(compare_caveats(&e, &f), vec![Caveat::NoServerWork]);
        let g = run(7, "T | take 5", Some(cached));
        assert!(compare_caveats(&e, &g).is_empty());
    }

    #[test]
    fn unknown_cache_state_is_not_called_different() {
        let mut no_cache = fixture_stats();
        no_cache.memory_cache_hits = None;
        no_cache.disk_cache_hits = None;
        let a = run(1, "T", Some(no_cache));
        let b = run(2, "T", Some(fixture_stats()));
        assert!(compare_caveats(&a, &b).is_empty());
    }

    #[test]
    fn median_needs_repeated_identical_text() {
        let durations = [100.0, 300.0, 200.0];
        let runs: Vec<_> = durations
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let mut s = fixture_stats();
                s.server_duration_ms = Some(*d);
                run(i as u64 + 1, "T | count", Some(s))
            })
            .collect();
        let refs: Vec<&ProfiledRun> = runs.iter().collect();
        let t = build_table(&runs[2], None, &refs);
        assert_eq!(t.median_runs, Some(3));
        assert_eq!(
            row(&t, Metric::ServerDuration).median,
            Some(Some("200.0 ms".to_string()))
        );
        assert_eq!(row(&t, Metric::RequestId).median, None);
        let single = build_table(&runs[2], None, &refs[2..]);
        assert_eq!(single.median_runs, None);
        assert_eq!(row(&single, Metric::ServerDuration).median, None);
        // Two runs are what A/B compare is for: no "median of 2".
        let two = build_table(&runs[2], None, &refs[1..]);
        assert_eq!(two.median_runs, None);
        assert_eq!(row(&two, Metric::ServerDuration).median, None);
    }

    #[test]
    fn history_keeps_ten_runs_and_drops_a_forgotten_baseline() {
        let mut h = ProfileHistory::default();
        h.record(
            SystemTime::UNIX_EPOCH,
            "T",
            RunOutcome::Completed,
            None,
            RunTarget::default(),
        );
        h.set_compare(Some(1));
        h.record(
            SystemTime::UNIX_EPOCH,
            "T",
            RunOutcome::Completed,
            None,
            RunTarget::default(),
        );
        assert_eq!(h.baseline().map(|r| r.number), Some(1));
        assert_eq!(h.earlier_runs().map(|r| r.number).collect::<Vec<_>>(), [1]);
        for _ in 0..HISTORY_LIMIT {
            h.record(
                SystemTime::UNIX_EPOCH,
                "T",
                RunOutcome::Completed,
                None,
                RunTarget::default(),
            );
        }
        assert_eq!(h.runs.len(), HISTORY_LIMIT);
        assert!(h.baseline().is_none(), "run 1 fell out of the history");
        assert_eq!(h.latest().map(|r| r.number), Some(12));
        h.set_compare(Some(12));
        assert!(
            h.baseline().is_none(),
            "the latest run is never its own baseline"
        );
        let latest = h.latest().unwrap();
        assert_eq!(h.runs_like(latest).len(), HISTORY_LIMIT);
    }

    fn target(connection: &str, database: &str) -> RunTarget {
        RunTarget {
            connection_id: connection.to_string(),
            database: database.to_string(),
        }
    }

    /// The same text on prod and on staging is two measurements: no shared
    /// median, and comparing them says so.
    #[test]
    fn runs_against_another_connection_or_database_are_not_repeats() {
        let mut h = ProfileHistory::default();
        let record = |h: &mut ProfileHistory, t: RunTarget| {
            h.record(
                SystemTime::UNIX_EPOCH,
                "T | count",
                RunOutcome::Completed,
                Some(fixture_stats()),
                t,
            );
        };
        record(&mut h, target("prod", "Db"));
        record(&mut h, target("prod", "Db"));
        record(&mut h, target("staging", "Db"));
        record(&mut h, target("prod", "Other"));
        record(&mut h, target("prod", "Db"));
        let latest = h.latest().unwrap();
        let like: Vec<u64> = h.runs_like(latest).iter().map(|r| r.number).collect();
        assert_eq!(like, [1, 2, 5]);
        let runs: Vec<&ProfiledRun> = h.runs.iter().collect();
        assert!(compare_caveats(runs[0], runs[1]).is_empty());
        assert_eq!(
            compare_caveats(runs[0], runs[2]),
            [Caveat::ConnectionDiffers],
            "same text, another cluster"
        );
        assert_eq!(
            compare_caveats(runs[0], runs[3]),
            [Caveat::ConnectionDiffers],
            "same cluster, another database"
        );
        // An unknown target (no scope recorded) is not called different.
        let unknown = run(9, "T | count", Some(fixture_stats()));
        assert!(compare_caveats(runs[0], &unknown).is_empty());
    }

    /// The rules run when a run is recorded and again when late statistics
    /// replace it; painting only reads the stored result.
    #[test]
    fn recommendations_are_stored_on_the_run() {
        let mut h = ProfileHistory::default();
        let q = "StormEvents | where State == 'TEXAS' | count";
        h.record(
            SystemTime::UNIX_EPOCH,
            q,
            RunOutcome::Completed,
            None,
            RunTarget::default(),
        );
        assert!(h.latest().unwrap().recommendations.is_empty());
        let before = h.revision();
        h.replace_latest_stats(stats_with_extents(10, 12));
        assert!(h.revision() > before, "a painted table is rebuilt");
        let recs = &h.latest().unwrap().recommendations;
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].rule, Rule::EarlyTimeFilter);
        assert_eq!(
            *recs,
            recommendations(h.latest().unwrap().stats.as_ref(), q)
        );
        let before = h.revision();
        h.set_compare(None);
        h.mark_latest_failed();
        assert_eq!(h.revision(), before + 2);
    }

    /// Server-supplied counters near `u64::MAX` saturate; they never wrap
    /// or panic.
    #[test]
    fn cache_hit_ratio_saturates_on_absurd_counters() {
        let s = ServerStatistics {
            memory_cache_hits: Some(u64::MAX),
            memory_cache_misses: Some(u64::MAX),
            disk_cache_hits: Some(u64::MAX),
            disk_cache_misses: Some(7),
            ..ServerStatistics::default()
        };
        let ratio = cache_hit_ratio(&s).unwrap();
        assert!((0.0..=1.0).contains(&ratio), "{ratio}");
    }

    fn stats_with_extents(scanned: u64, total: u64) -> ServerStatistics {
        ServerStatistics {
            extents_scanned: Some(scanned),
            extents_total: Some(total),
            ..ServerStatistics::default()
        }
    }

    #[test]
    fn time_filter_rule_fires_when_most_extents_scanned_without_a_time_filter() {
        let s = stats_with_extents(90, 100);
        let recs = recommendations(Some(&s), "StormEvents | where State == 'TEXAS' | count");
        assert_eq!(rules(&recs), [Rule::EarlyTimeFilter]);
        assert_eq!(
            recs[0].evidence,
            [
                Evidence::ExtentsScanned {
                    scanned: 90,
                    total: 100
                },
                Evidence::NoTimeFilter
            ]
        );
    }

    #[test]
    fn time_filter_rule_flags_a_late_time_filter() {
        let s = stats_with_extents(10, 10);
        let recs = recommendations(
            Some(&s),
            "T | extend d = Duration * 2 | where Timestamp > ago(1d)",
        );
        assert_eq!(
            recs[0].evidence[1],
            Evidence::LateTimeFilter {
                stage_number: 3,
                after: "extend".to_string()
            }
        );
    }

    #[test]
    fn time_filter_rule_stays_quiet_when_not_warranted() {
        let q = "T | where Timestamp > ago(1d) | count";
        assert!(recommendations(Some(&stats_with_extents(10, 10)), q).is_empty());
        let no_filter = "T | count";
        assert!(recommendations(Some(&stats_with_extents(3, 12)), no_filter).is_empty());
        assert!(recommendations(Some(&stats_with_extents(1, 1)), no_filter).is_empty());
        assert!(recommendations(Some(&ServerStatistics::default()), no_filter).is_empty());
        assert!(recommendations(None, no_filter).is_empty());
    }

    #[test]
    fn dynamic_parse_rule_fires_only_for_parsing_before_a_filter() {
        let q = "T | extend p = parse_json(Payload) | where p.level == 'error'";
        let recs = recommendations(None, q);
        assert_eq!(rules(&recs), [Rule::FilterBeforeDynamicParse]);
        assert_eq!(
            recs[0].evidence,
            [Evidence::DynamicBeforeFilter {
                parse_stage: 2,
                operator: "extend".to_string(),
                filter_stage: 3
            }]
        );
        let filtered_first = "T | where Payload has 'error' | extend p = todynamic(Payload)";
        assert!(recommendations(None, filtered_first).is_empty());
        assert!(recommendations(None, "T | where x > 1 | take 10").is_empty());
    }

    #[test]
    fn project_rule_fires_for_an_unprojected_join_only() {
        let join = "T | join kind=inner (U) on Id";
        let recs = recommendations(None, join);
        assert_eq!(rules(&recs), [Rule::ProjectBeforeJoin]);
        assert_eq!(
            recs[0].evidence,
            [Evidence::NoProjectBefore {
                operator: "join".to_string(),
                stage_number: 2
            }]
        );
        let lookup = "T | where x > 1 | lookup (U) on Id";
        assert_eq!(
            recommendations(None, lookup)[0].evidence,
            [Evidence::NoProjectBefore {
                operator: "lookup".to_string(),
                stage_number: 3
            }]
        );
        let projected =
            "T | project Id, Name | join (U | project Id) on Id | summarize count() by Name";
        assert!(recommendations(None, projected).is_empty());
        assert!(recommendations(None, "T | summarize count() by State").is_empty());
    }

    #[test]
    fn result_size_rule_uses_reported_size_only() {
        let big = ServerStatistics {
            result_rows: Some(250_000),
            ..ServerStatistics::default()
        };
        let recs = recommendations(Some(&big), "T");
        assert_eq!(rules(&recs), [Rule::ReduceResultSize]);
        assert_eq!(
            recs[0].evidence,
            [Evidence::ResultSize {
                rows: Some(250_000),
                bytes: None
            }]
        );
        assert!(recommendations(Some(&fixture_stats()), "T | take 5").is_empty());
    }

    #[test]
    fn management_commands_get_no_suggestions() {
        let s = stats_with_extents(10, 10);
        assert!(recommendations(Some(&s), ".show tables | join (U) on x").is_empty());
    }

    #[test]
    fn every_rule_and_evidence_has_text_and_a_docs_link() {
        for rule in [
            Rule::EarlyTimeFilter,
            Rule::FilterBeforeDynamicParse,
            Rule::ProjectBeforeJoin,
            Rule::ReduceResultSize,
        ] {
            assert!(!rule.title().contains("results.kusto_stats"));
            assert!(!rule.rationale().is_empty());
            assert!(rule.doc_url().starts_with("https://learn.microsoft.com/"));
        }
        let evidence = Evidence::ResultSize {
            rows: Some(5),
            bytes: None,
        };
        assert_eq!(evidence.text(), "Result: 5 rows, size not reported.");
        assert_eq!(
            Evidence::ExtentsScanned {
                scanned: 3,
                total: 12
            }
            .text(),
            "Scanned 3 of 12 extents (25%)."
        );
    }

    #[test]
    fn every_catalog_key_resolves_in_english() {
        // Labels that fall back to their key are missing from the catalog.
        let mut texts: Vec<String> = METRICS.iter().map(|m| m.label()).collect();
        texts.extend(Group::ALL.iter().map(|g| g.title()));
        texts.extend(
            [
                RunOutcome::Completed,
                RunOutcome::Failed,
                RunOutcome::Cancelled,
            ]
            .map(RunOutcome::label),
        );
        texts.extend(
            [
                Caveat::CacheDiffers,
                Caveat::QueryDiffers,
                Caveat::NoServerWork,
            ]
            .map(Caveat::text),
        );
        texts.extend(
            [
                NoStatsReason::ManagementCommand,
                NoStatsReason::Cancelled,
                NoStatsReason::NotReported,
            ]
            .map(NoStatsReason::text),
        );
        for t in texts {
            assert!(
                !t.is_empty() && !t.starts_with("results."),
                "missing catalog text: {t}"
            );
        }
    }

    #[test]
    fn export_is_redacted_unless_query_text_is_opted_in() {
        let mut s = fixture_stats();
        s.request_id = Some("req-1".to_string());
        let r = run(7, "StormEvents | where Secret == 'x'", Some(s));
        let json = redacted_profile_json(&[("latest", &r)], false, SystemTime::UNIX_EPOCH);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let entry = &value["runs"][0];
        assert_eq!(value["query_text_included"], false);
        assert!(entry.get("query_text").is_none());
        assert!(!json.contains("Secret"));
        assert!(
            entry["statistics"].get("raw_json").is_none(),
            "raw payload never exported"
        );
        assert_eq!(entry["statistics"]["extents_scanned"], 3);
        assert_eq!(entry["statistics"]["request_id"], "req-1");
        // An allowlist: exactly the request id and the Stats metrics, so a
        // field added to the statistics later is not exported by default.
        let exported: Vec<&str> = entry["statistics"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(exported.len(), 1 + STAT_METRICS.len());
        let whole = serde_json::to_value(r.stats.as_ref().unwrap()).unwrap();
        for key in &exported {
            assert!(whole.get(key).is_some(), "{key} is a statistics field");
            assert_eq!(entry["statistics"][key], whole[key], "{key}");
        }
        assert_eq!(entry["outcome"], "completed");
        assert_eq!(entry["query_sha256"].as_str().unwrap().len(), 64);
        let with_query = redacted_profile_json(&[("latest", &r)], true, SystemTime::UNIX_EPOCH);
        assert!(with_query.contains("StormEvents | where Secret == 'x'"));
    }
}

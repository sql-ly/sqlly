//! Extent X-ray model (KST-014/015): parses the rows of `.show table T
//! details` and `.show table T extents` into typed values, buckets extents
//! by size and age, runs the health rules and builds / compares local
//! snapshots. Pure: no I/O, no clock reads (callers pass `now`), no
//! translated text. Every value here is "reported by cluster"; a column the
//! cluster did not send stays `None` and is shown as not reported, never 0.

use chrono::{DateTime, Datelike as _, NaiveDateTime, TimeZone as _, Utc};
use serde::{Deserialize, Serialize};
use sqlly_core::{CellValue, ResultColumn};

/// The most extents one Load extents request asks for (newest first).
pub const EXTENT_CAP: usize = 1000;
/// Below this many extents a rule says "not enough extents to judge".
pub const MIN_EXTENTS_TO_JUDGE: usize = 10;
/// Percentiles need a few more points to mean anything.
pub const MIN_EXTENTS_FOR_SKEW: usize = 20;
/// Share of extents whose compression must be off before the rule warns.
pub const COMPRESSION_OUTLIER_SHARE_PCT: f64 = 5.0;
/// Saved snapshots kept per table; the oldest drop first.
pub const MAX_SNAPSHOTS_PER_TABLE: usize = 50;

const MB: u64 = 1_000_000;
const GB: u64 = 1_000_000_000;

// ---- commands ---------------------------------------------------------------

/// A table name as a KQL entity reference, always `['…']`. Machine-built
/// commands never emit a bare name: a table called `where` or `project`
/// is a reserved word bare and breaks the command. Escaping is the shared
/// KQL string escaper's.
pub fn table_ref(name: &str) -> String {
    format!("[{}]", sqlly_lang::kql::json_path::string_literal(name))
}

/// The one command sent when the tab opens.
pub fn details_command(table: &str) -> String {
    format!(".show table {} details", table_ref(table))
}

/// The command behind Load extents: newest extents first, capped by the
/// server (management `.show` output accepts query operators).
pub fn extents_command(table: &str) -> String {
    format!(
        ".show table {} extents | top {EXTENT_CAP} by MaxCreatedOn desc",
        table_ref(table)
    )
}

// ---- raw results --------------------------------------------------------------

/// The first result set of one command, as the query service delivered it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RawTable {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<CellValue>>,
}

fn column(columns: &[ResultColumn], names: &[&str]) -> Option<usize> {
    names.iter().find_map(|wanted| {
        columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(wanted))
    })
}

fn cell(row: &[CellValue], index: Option<usize>) -> Option<&CellValue> {
    index.and_then(|i| row.get(i))
}

fn as_u64(value: Option<&CellValue>) -> Option<u64> {
    match value? {
        CellValue::I64(n) if *n >= 0 => Some(*n as u64),
        CellValue::F64(f) if f.is_finite() && *f >= 0.0 => Some(f.round() as u64),
        CellValue::String(s) => {
            let s = s.trim();
            s.parse::<u64>().ok().or_else(|| {
                s.parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f.round() as u64)
            })
        }
        _ => None,
    }
}

fn as_text(value: Option<&CellValue>) -> Option<String> {
    match value? {
        CellValue::String(s) => {
            let s = s.trim();
            (!s.is_empty()).then(|| s.to_string())
        }
        CellValue::I64(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Kusto datetimes arrive as ISO 8601 text (seven fractional digits).
pub fn parse_datetime(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(text) {
        return Some(dt.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(Utc.from_utc_datetime(&naive));
        }
    }
    None
}

fn as_datetime(value: Option<&CellValue>) -> Option<DateTime<Utc>> {
    match value? {
        // Year 1 is how the service writes "never", as for an empty table.
        CellValue::String(s) => parse_datetime(s).filter(|at| at.year() > 1),
        _ => None,
    }
}

/// A Kusto timespan (`d.hh:mm:ss[.fffffff]` or `hh:mm:ss`) in seconds, by
/// the engine's own parser. `None` for anything that is not a finite span
/// (`nan:00:00` parses as a float but is not a duration).
pub fn parse_timespan_secs(text: &str) -> Option<f64> {
    let text = text.trim().trim_matches('"');
    sqlly_engines::kusto::format::timespan_ms(text)
        .map(|ms| ms / 1000.0)
        .filter(|secs| secs.is_finite())
}

/// `TimeSpan.MaxValue` (`10675199.02:48:05.4775807`), which a policy uses
/// for "never": at or past this many seconds a period is unlimited.
pub const UNLIMITED_SPAN_SECS: f64 = 10_675_199.0 * 86_400.0;

/// The period is `TimeSpan.MaxValue`: no limit, not a number of days.
pub fn is_unlimited_span(secs: f64) -> bool {
    secs >= UNLIMITED_SPAN_SECS
}

/// A timespan field of a policy JSON document; the value may be a string
/// or an object carrying it under `Value`.
fn policy_timespan(policy: Option<&str>, key: &str) -> Option<f64> {
    let policy = policy?.trim();
    if policy.is_empty() || policy.eq_ignore_ascii_case("null") {
        return None;
    }
    let json: serde_json::Value = serde_json::from_str(policy).ok()?;
    let field = json
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v)?;
    let text = match field {
        serde_json::Value::String(s) => s.as_str(),
        serde_json::Value::Object(o) => o
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Value"))
            .and_then(|(_, v)| v.as_str())?,
        _ => return None,
    };
    parse_timespan_secs(text)
}

// ---- table details ------------------------------------------------------------

/// `.show table T details`, every field optional.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TableDetails {
    pub table_name: Option<String>,
    pub total_extents: Option<u64>,
    pub total_rows: Option<u64>,
    pub original_bytes: Option<u64>,
    pub compressed_bytes: Option<u64>,
    pub hot_bytes: Option<u64>,
    /// Retention soft-delete period, in seconds.
    pub retention_secs: Option<f64>,
    /// Caching policy hot span, in seconds.
    pub hot_span_secs: Option<f64>,
    pub min_created: Option<DateTime<Utc>>,
    pub max_created: Option<DateTime<Utc>>,
}

impl TableDetails {
    /// Original / compressed size, when both are reported and nonzero.
    pub fn compression_ratio(&self) -> Option<f64> {
        ratio(self.original_bytes, self.compressed_bytes)
    }

    /// The cluster reported no extents at all: an empty table.
    pub fn is_empty_table(&self) -> bool {
        self.total_extents == Some(0)
    }
}

fn ratio(original: Option<u64>, compressed: Option<u64>) -> Option<f64> {
    match (original, compressed) {
        (Some(o), Some(c)) if c > 0 && o > 0 => Some(o as f64 / c as f64),
        _ => None,
    }
}

/// The first row of `.show table T details`; `None` when the cluster sent
/// no row. Missing or renamed columns become `None` fields.
pub fn parse_details(raw: &RawTable) -> Option<TableDetails> {
    let row = raw.rows.first()?;
    let c = |names: &[&str]| column(&raw.columns, names);
    let retention = as_text(cell(row, c(&["RetentionPolicy"])));
    let caching = as_text(cell(row, c(&["CachingPolicy"])));
    Some(TableDetails {
        table_name: as_text(cell(row, c(&["TableName"]))),
        total_extents: as_u64(cell(row, c(&["TotalExtents", "ExtentCount"]))),
        total_rows: as_u64(cell(row, c(&["TotalRowCount", "RowCount"]))),
        original_bytes: as_u64(cell(row, c(&["TotalOriginalSize", "OriginalSize"]))),
        // Data plus index, the figure `TotalExtentSize` reports; extents
        // use the same definition (`ExtentSize`) so the two ratios agree.
        compressed_bytes: as_u64(cell(
            row,
            c(&["TotalExtentSize", "ExtentSize", "TotalCompressedSize"]),
        )),
        hot_bytes: as_u64(cell(row, c(&["HotCompressedSize", "HotExtentSize"]))),
        retention_secs: policy_timespan(retention.as_deref(), "SoftDeletePeriod"),
        hot_span_secs: policy_timespan(caching.as_deref(), "DataHotSpan"),
        min_created: as_datetime(cell(row, c(&["MinExtentsCreationTime"]))),
        max_created: as_datetime(cell(row, c(&["MaxExtentsCreationTime"]))),
    })
}

// ---- extents ------------------------------------------------------------------

/// One row of `.show table T extents`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Extent {
    pub id: Option<String>,
    pub rows: Option<u64>,
    pub original_bytes: Option<u64>,
    pub compressed_bytes: Option<u64>,
    pub min_created: Option<DateTime<Utc>>,
    pub max_created: Option<DateTime<Utc>>,
    pub tags: Option<String>,
}

impl Extent {
    pub fn compression_ratio(&self) -> Option<f64> {
        ratio(self.original_bytes, self.compressed_bytes)
    }
}

pub fn parse_extents(raw: &RawTable) -> Vec<Extent> {
    let c = |names: &[&str]| column(&raw.columns, names);
    let id = c(&["ExtentId"]);
    let rows = c(&["RowCount"]);
    let original = c(&["OriginalSize"]);
    // `ExtentSize` (data plus index) first: it is what the table-level
    // `TotalExtentSize` sums, so per-extent and table ratios match.
    let compressed = c(&["ExtentSize", "CompressedSize"]);
    let min_created = c(&["MinCreatedOn"]);
    let max_created = c(&["MaxCreatedOn", "CreatedOn", "ExtentCreationTime"]);
    let tags = c(&["Tags"]);
    raw.rows
        .iter()
        .map(|row| Extent {
            id: as_text(cell(row, id)),
            rows: as_u64(cell(row, rows)),
            original_bytes: as_u64(cell(row, original)),
            compressed_bytes: as_u64(cell(row, compressed)),
            min_created: as_datetime(cell(row, min_created)),
            max_created: as_datetime(cell(row, max_created)),
            tags: as_text(cell(row, tags)),
        })
        .collect()
}

/// How complete the extent list is compared with the table's total.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Coverage {
    /// Every extent the table reported is in the list.
    Complete,
    /// The newest `shown` of `total` extents.
    Partial { shown: usize, total: u64 },
    /// The list hit the cap and the table total is unknown.
    CappedUnknownTotal { shown: usize },
}

pub fn coverage(shown: usize, total: Option<u64>) -> Coverage {
    match total {
        Some(total) if (shown as u64) < total => Coverage::Partial { shown, total },
        Some(_) => Coverage::Complete,
        None if shown >= EXTENT_CAP => Coverage::CappedUnknownTotal { shown },
        None => Coverage::Complete,
    }
}

/// Whether the loaded list is every extent of the table: `truncated` says
/// rows past the cap arrived and were dropped client-side.
pub fn is_complete(shown: usize, total: Option<u64>, truncated: bool) -> bool {
    !truncated && coverage(shown, total) == Coverage::Complete
}

// ---- size histogram and age bands -------------------------------------------

/// Upper edges (exclusive) of the size buckets, by original size; the last
/// bucket is open-ended. Log-spaced by 4x from 1 MB.
pub const SIZE_EDGES: [u64; 7] = [MB, 4 * MB, 16 * MB, 64 * MB, 256 * MB, GB, 4 * GB];
pub const SIZE_BUCKETS: usize = SIZE_EDGES.len() + 1;

/// The bucket bounds `(low, high)` of a size bucket; `None` is open.
pub fn size_bucket_bounds(bucket: usize) -> (Option<u64>, Option<u64>) {
    let low = bucket.checked_sub(1).map(|i| SIZE_EDGES[i]);
    let high = SIZE_EDGES.get(bucket).copied();
    (low, high)
}

pub fn size_bucket(bytes: u64) -> usize {
    SIZE_EDGES
        .iter()
        .position(|edge| bytes < *edge)
        .unwrap_or(SIZE_EDGES.len())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Distribution {
    pub counts: Vec<usize>,
    /// Extents without the field the distribution is built from.
    pub unknown: usize,
}

impl Distribution {
    pub fn max(&self) -> usize {
        self.counts.iter().copied().max().unwrap_or(0)
    }
    pub fn total(&self) -> usize {
        self.counts.iter().sum()
    }
}

pub fn size_histogram(extents: &[Extent]) -> Distribution {
    let mut d = Distribution {
        counts: vec![0; SIZE_BUCKETS],
        unknown: 0,
    };
    for extent in extents {
        match extent.original_bytes {
            Some(bytes) => d.counts[size_bucket(bytes)] += 1,
            None => d.unknown += 1,
        }
    }
    d
}

/// How long ago an extent was created (its `MaxCreatedOn`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgeBand {
    LastHour,
    LastDay,
    LastWeek,
    LastMonth,
    LastQuarter,
    LastYear,
    Older,
}

impl AgeBand {
    pub const ALL: [AgeBand; 7] = [
        AgeBand::LastHour,
        AgeBand::LastDay,
        AgeBand::LastWeek,
        AgeBand::LastMonth,
        AgeBand::LastQuarter,
        AgeBand::LastYear,
        AgeBand::Older,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|b| *b == self).unwrap_or(0)
    }

    pub fn of(created: DateTime<Utc>, now: DateTime<Utc>) -> AgeBand {
        let hours = (now - created).num_seconds() as f64 / 3_600.0;
        match hours {
            h if h < 1.0 => AgeBand::LastHour,
            h if h < 24.0 => AgeBand::LastDay,
            h if h < 24.0 * 7.0 => AgeBand::LastWeek,
            h if h < 24.0 * 30.0 => AgeBand::LastMonth,
            h if h < 24.0 * 90.0 => AgeBand::LastQuarter,
            h if h < 24.0 * 365.0 => AgeBand::LastYear,
            _ => AgeBand::Older,
        }
    }
}

pub fn age_bands(extents: &[Extent], now: DateTime<Utc>) -> Distribution {
    let mut d = Distribution {
        counts: vec![0; AgeBand::ALL.len()],
        unknown: 0,
    };
    for extent in extents {
        match extent.max_created {
            Some(created) => d.counts[AgeBand::of(created, now).index()] += 1,
            None => d.unknown += 1,
        }
    }
    d
}

/// A clicked bar; the grid then lists only the extents in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarSelection {
    Size(usize),
    Age(AgeBand),
}

impl BarSelection {
    pub fn matches(self, extent: &Extent, now: DateTime<Utc>) -> bool {
        match self {
            BarSelection::Size(bucket) => extent
                .original_bytes
                .is_some_and(|b| size_bucket(b) == bucket),
            BarSelection::Age(band) => extent
                .max_created
                .is_some_and(|c| AgeBand::of(c, now) == band),
        }
    }
}

// ---- health rules -------------------------------------------------------------

/// Editable rule thresholds. No universal healthy size is assumed: the
/// defaults are starting points shown next to every finding.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Thresholds {
    pub small_extent_mb: f64,
    pub small_share_pct: f64,
    pub burst_window_minutes: f64,
    pub burst_extents: f64,
    pub skew_ratio: f64,
    pub compression_factor: f64,
    pub retention_grace_days: f64,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            // A size-histogram edge, so the Small extents rule and the
            // chart split extents at the same place.
            small_extent_mb: 64.0,
            small_share_pct: 50.0,
            burst_window_minutes: 10.0,
            burst_extents: 100.0,
            skew_ratio: 20.0,
            compression_factor: 4.0,
            retention_grace_days: 7.0,
        }
    }
}

/// Which threshold an editable field changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ThresholdField {
    SmallExtentMb,
    SmallSharePct,
    BurstWindowMinutes,
    BurstExtents,
    SkewRatio,
    CompressionFactor,
    RetentionGraceDays,
}

impl ThresholdField {
    pub const ALL: [ThresholdField; 7] = [
        ThresholdField::SmallExtentMb,
        ThresholdField::SmallSharePct,
        ThresholdField::BurstWindowMinutes,
        ThresholdField::BurstExtents,
        ThresholdField::SkewRatio,
        ThresholdField::CompressionFactor,
        ThresholdField::RetentionGraceDays,
    ];

    pub fn rule(self) -> RuleId {
        match self {
            Self::SmallExtentMb | Self::SmallSharePct => RuleId::SmallExtents,
            Self::BurstWindowMinutes | Self::BurstExtents => RuleId::CreationBurst,
            Self::SkewRatio => RuleId::SizeSkew,
            Self::CompressionFactor => RuleId::CompressionOutliers,
            Self::RetentionGraceDays => RuleId::BeyondRetention,
        }
    }
}

impl Thresholds {
    pub fn get(&self, field: ThresholdField) -> f64 {
        match field {
            ThresholdField::SmallExtentMb => self.small_extent_mb,
            ThresholdField::SmallSharePct => self.small_share_pct,
            ThresholdField::BurstWindowMinutes => self.burst_window_minutes,
            ThresholdField::BurstExtents => self.burst_extents,
            ThresholdField::SkewRatio => self.skew_ratio,
            ThresholdField::CompressionFactor => self.compression_factor,
            ThresholdField::RetentionGraceDays => self.retention_grace_days,
        }
    }

    /// Set a field from user text; `false` (and no change) when the text is
    /// not a usable positive number. Percent is clamped to 100, factors to
    /// at least 1.
    pub fn set_from_text(&mut self, field: ThresholdField, text: &str) -> bool {
        let Ok(value) = text.trim().replace(',', ".").parse::<f64>() else {
            return false;
        };
        if !value.is_finite() || value <= 0.0 {
            return false;
        }
        let value = match field {
            ThresholdField::SmallSharePct => value.min(100.0),
            ThresholdField::SkewRatio | ThresholdField::CompressionFactor => value.max(1.0),
            _ => value,
        };
        let slot = match field {
            ThresholdField::SmallExtentMb => &mut self.small_extent_mb,
            ThresholdField::SmallSharePct => &mut self.small_share_pct,
            ThresholdField::BurstWindowMinutes => &mut self.burst_window_minutes,
            ThresholdField::BurstExtents => &mut self.burst_extents,
            ThresholdField::SkewRatio => &mut self.skew_ratio,
            ThresholdField::CompressionFactor => &mut self.compression_factor,
            ThresholdField::RetentionGraceDays => &mut self.retention_grace_days,
        };
        *slot = value;
        true
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RuleId {
    SmallExtents,
    CreationBurst,
    SizeSkew,
    CompressionOutliers,
    BeyondRetention,
}

impl RuleId {
    #[cfg(test)]
    pub const ALL: [RuleId; 5] = [
        RuleId::SmallExtents,
        RuleId::CreationBurst,
        RuleId::SizeSkew,
        RuleId::CompressionOutliers,
        RuleId::BeyondRetention,
    ];

    /// Stable id of the documentation page the rule links to.
    pub fn doc_id(self) -> &'static str {
        match self {
            RuleId::SmallExtents => "kusto-merge-policy",
            RuleId::CreationBurst => "kusto-ingestion-batching-policy",
            RuleId::SizeSkew => "kusto-partitioning-policy",
            RuleId::CompressionOutliers => "kusto-extents-overview",
            RuleId::BeyondRetention => "kusto-retention-policy",
        }
    }

    /// The documentation page behind [`Self::doc_id`].
    pub fn doc_url(self) -> &'static str {
        match self.doc_id() {
            "kusto-merge-policy" => "https://learn.microsoft.com/kusto/management/merge-policy",
            "kusto-ingestion-batching-policy" => {
                "https://learn.microsoft.com/kusto/management/batching-policy"
            }
            "kusto-partitioning-policy" => {
                "https://learn.microsoft.com/kusto/management/partitioning-policy"
            }
            "kusto-retention-policy" => {
                "https://learn.microsoft.com/kusto/management/retention-policy"
            }
            _ => "https://learn.microsoft.com/kusto/management/extents-overview",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// Checked; nothing past the threshold.
    Ok,
    /// Past the threshold: worth a look.
    Warning,
    /// Too few extents (with the needed fields) to judge.
    NotEnoughData,
    /// The cluster did not report something the rule needs.
    NotReported,
    /// Only part of the extent list is loaded and the rule needs all of
    /// it: not judged, rather than a pass it cannot vouch for.
    PartialList,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Evidence {
    SmallExtents {
        small: usize,
        judged: usize,
        share_pct: f64,
    },
    CreationBurst {
        extents: usize,
        start: Option<DateTime<Utc>>,
    },
    SizeSkew {
        p50: u64,
        p95: u64,
        ratio: f64,
    },
    Compression {
        outliers: usize,
        judged: usize,
        median_ratio: f64,
    },
    Retention {
        beyond: usize,
        retention_days: f64,
        oldest: Option<DateTime<Utc>>,
    },
    /// The table's oldest extent (from the table details) is past
    /// retention; the loaded list is partial, so how many are is unknown.
    RetentionOldest {
        retention_days: f64,
        oldest: DateTime<Utc>,
    },
    /// The list holds only the newest `shown` extents and the cluster did
    /// not report the table's oldest creation time.
    RetentionPartial {
        shown: usize,
    },
    NotEnough {
        have: usize,
        need: usize,
    },
    RetentionNotReported,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Finding {
    pub rule: RuleId,
    pub severity: Severity,
    pub evidence: Evidence,
}

fn not_enough(rule: RuleId, have: usize, need: usize) -> Finding {
    Finding {
        rule,
        severity: Severity::NotEnoughData,
        evidence: Evidence::NotEnough { have, need },
    }
}

/// Nearest-rank percentile of sorted values.
pub fn percentile(sorted: &[u64], pct: f64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let rank = ((pct / 100.0) * sorted.len() as f64).ceil() as usize;
    Some(sorted[rank.clamp(1, sorted.len()) - 1])
}

fn median_f64(values: &mut [f64]) -> Option<f64> {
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

pub fn rule_small_extents(extents: &[Extent], t: &Thresholds) -> Finding {
    let sizes: Vec<u64> = extents.iter().filter_map(|e| e.original_bytes).collect();
    if sizes.len() < MIN_EXTENTS_TO_JUDGE {
        return not_enough(RuleId::SmallExtents, sizes.len(), MIN_EXTENTS_TO_JUDGE);
    }
    let limit = t.small_extent_mb * MB as f64;
    let small = sizes.iter().filter(|b| (**b as f64) < limit).count();
    let share_pct = small as f64 * 100.0 / sizes.len() as f64;
    Finding {
        rule: RuleId::SmallExtents,
        severity: if share_pct >= t.small_share_pct {
            Severity::Warning
        } else {
            Severity::Ok
        },
        evidence: Evidence::SmallExtents {
            small,
            judged: sizes.len(),
            share_pct,
        },
    }
}

pub fn rule_creation_burst(extents: &[Extent], t: &Thresholds) -> Finding {
    let mut times: Vec<DateTime<Utc>> = extents.iter().filter_map(|e| e.max_created).collect();
    if times.len() < MIN_EXTENTS_TO_JUDGE {
        return not_enough(RuleId::CreationBurst, times.len(), MIN_EXTENTS_TO_JUDGE);
    }
    times.sort();
    let window = chrono::Duration::milliseconds((t.burst_window_minutes * 60_000.0) as i64);
    let (mut best, mut best_start, mut lo) = (0usize, None, 0usize);
    for hi in 0..times.len() {
        while times[hi] - times[lo] > window {
            lo += 1;
        }
        if hi - lo + 1 > best {
            best = hi - lo + 1;
            best_start = Some(times[lo]);
        }
    }
    Finding {
        rule: RuleId::CreationBurst,
        severity: if best as f64 >= t.burst_extents {
            Severity::Warning
        } else {
            Severity::Ok
        },
        evidence: Evidence::CreationBurst {
            extents: best,
            start: best_start,
        },
    }
}

pub fn rule_size_skew(extents: &[Extent], t: &Thresholds) -> Finding {
    let mut sizes: Vec<u64> = extents.iter().filter_map(|e| e.original_bytes).collect();
    if sizes.len() < MIN_EXTENTS_FOR_SKEW {
        return not_enough(RuleId::SizeSkew, sizes.len(), MIN_EXTENTS_FOR_SKEW);
    }
    sizes.sort_unstable();
    let p50 = percentile(&sizes, 50.0).unwrap_or(0);
    let p95 = percentile(&sizes, 95.0).unwrap_or(0);
    let ratio = p95 as f64 / p50.max(1) as f64;
    Finding {
        rule: RuleId::SizeSkew,
        severity: if ratio >= t.skew_ratio {
            Severity::Warning
        } else {
            Severity::Ok
        },
        evidence: Evidence::SizeSkew { p50, p95, ratio },
    }
}

pub fn rule_compression(extents: &[Extent], t: &Thresholds) -> Finding {
    let mut ratios: Vec<f64> = extents
        .iter()
        .filter_map(Extent::compression_ratio)
        .collect();
    if ratios.len() < MIN_EXTENTS_TO_JUDGE {
        return not_enough(
            RuleId::CompressionOutliers,
            ratios.len(),
            MIN_EXTENTS_TO_JUDGE,
        );
    }
    let judged = ratios.len();
    let median_ratio = median_f64(&mut ratios).unwrap_or(1.0);
    let factor = t.compression_factor.max(1.0);
    let outliers = ratios
        .iter()
        .filter(|r| **r > median_ratio * factor || **r < median_ratio / factor)
        .count();
    let share = outliers as f64 * 100.0 / judged as f64;
    Finding {
        rule: RuleId::CompressionOutliers,
        severity: if outliers > 0 && share >= COMPRESSION_OUTLIER_SHARE_PCT {
            Severity::Warning
        } else {
            Severity::Ok
        },
        evidence: Evidence::Compression {
            outliers,
            judged,
            median_ratio,
        },
    }
}

/// `complete` says the list holds every extent of the table. The list is
/// loaded newest first, so a partial one cannot contain the old extents
/// this rule looks for: it is then judged from the table's own oldest
/// creation time (`MinExtentsCreationTime`) when reported, and not judged
/// at all otherwise. It never passes on extents it did not see.
pub fn rule_retention(
    extents: &[Extent],
    details: Option<&TableDetails>,
    t: &Thresholds,
    now: DateTime<Utc>,
    complete: bool,
) -> Finding {
    let finding = |severity, evidence| Finding {
        rule: RuleId::BeyondRetention,
        severity,
        evidence,
    };
    let Some(retention_secs) = details
        .and_then(|d| d.retention_secs)
        .filter(|secs| secs.is_finite())
    else {
        return finding(Severity::NotReported, Evidence::RetentionNotReported);
    };
    let limit_secs = retention_secs + t.retention_grace_days * 86_400.0;
    let retention_days = retention_secs / 86_400.0;
    let is_beyond = |created: DateTime<Utc>| (now - created).num_seconds() as f64 > limit_secs;
    if !complete {
        return match details.and_then(|d| d.min_created) {
            Some(oldest) if is_beyond(oldest) => finding(
                Severity::Warning,
                Evidence::RetentionOldest {
                    retention_days,
                    oldest,
                },
            ),
            // The oldest extent of the whole table is inside the limit, so
            // none is past it.
            Some(oldest) => finding(
                Severity::Ok,
                Evidence::Retention {
                    beyond: 0,
                    retention_days,
                    oldest: Some(oldest),
                },
            ),
            None => finding(
                Severity::PartialList,
                Evidence::RetentionPartial {
                    shown: extents.len(),
                },
            ),
        };
    }
    let dated: Vec<DateTime<Utc>> = extents
        .iter()
        .filter_map(|e| e.min_created.or(e.max_created))
        .collect();
    if dated.len() < MIN_EXTENTS_TO_JUDGE {
        return not_enough(RuleId::BeyondRetention, dated.len(), MIN_EXTENTS_TO_JUDGE);
    }
    let beyond = dated.iter().filter(|c| is_beyond(**c)).count();
    finding(
        if beyond > 0 {
            Severity::Warning
        } else {
            Severity::Ok
        },
        Evidence::Retention {
            beyond,
            retention_days,
            oldest: dated.iter().min().copied(),
        },
    )
}

/// Every rule, in display order. `complete`: see [`rule_retention`].
pub fn run_rules(
    extents: &[Extent],
    details: Option<&TableDetails>,
    t: &Thresholds,
    now: DateTime<Utc>,
    complete: bool,
) -> Vec<Finding> {
    vec![
        rule_small_extents(extents, t),
        rule_creation_burst(extents, t),
        rule_size_skew(extents, t),
        rule_compression(extents, t),
        rule_retention(extents, details, t, now, complete),
    ]
}

// ---- fetch errors -------------------------------------------------------------

/// Why a command produced no result. Carries the server's own text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FetchError {
    /// The principal may not run the command (403 / not authorized).
    Denied(String),
    /// The service does not offer the command (e.g. some Fabric surfaces).
    Unsupported(String),
    Failed(String),
}

pub fn classify_error(message: &str) -> FetchError {
    // A Kusto error code says what happened; the prose around it can name
    // anything (an entity called `Permissions`, a request id with 403 in it).
    if let Some(code) = kusto_error_code(message) {
        return if code.contains("NotSupported") {
            FetchError::Unsupported(message.to_string())
        } else if matches!(code, "Forbidden" | "Unauthorized" | "Unauthenticated") {
            FetchError::Denied(message.to_string())
        } else {
            // BadRequest_SyntaxError, BadRequest_EntityNotFound, …: the
            // command was malformed or named something missing.
            FetchError::Failed(message.to_string())
        };
    }
    let lower = message.to_ascii_lowercase();
    // No code: phrases, not bare fragments ("403" or "principal" also turn
    // up in unrelated messages). The query service's own refusal for an
    // HTTP 403 starts "Permission denied".
    let denied = [
        "forbidden",
        "unauthorized",
        "permission denied",
        "not authorized",
        "access denied",
        "insufficient permissions",
    ];
    let unsupported = [
        "not supported",
        "unsupported",
        "unknown command",
        "is not allowed on",
    ];
    if denied.iter().any(|n| lower.contains(n)) {
        FetchError::Denied(message.to_string())
    } else if unsupported.iter().any(|n| lower.contains(n)) {
        FetchError::Unsupported(message.to_string())
    } else {
        FetchError::Failed(message.to_string())
    }
}

/// The first Kusto error code in a message: `BadRequest_SyntaxError`,
/// `General_BadRequest`, `Forbidden`, `Unauthorized`, … (whole words, as
/// the cluster spells them).
pub fn kusto_error_code(message: &str) -> Option<&str> {
    message
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .find(|w| {
            w.starts_with("BadRequest")
                || w.starts_with("General_")
                || w.ends_with("_NotSupported")
                || matches!(*w, "Forbidden" | "Unauthorized" | "Unauthenticated")
        })
}

/// The `ClientRequestId` a Kusto error names (`ClientRequestId=KD2;8b3…`,
/// `ClientRequestId: SQLLY.Query;…`), for a support ticket.
pub fn client_request_id(message: &str) -> Option<String> {
    const NAME: &str = "clientrequestid";
    let lower = message.to_ascii_lowercase();
    let at = lower.find(NAME)? + NAME.len();
    let rest = message[at..]
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '=' | ':' | '"' | '\''));
    let id: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, ',' | '"' | '\'' | ')' | ']' | '}'))
        .collect();
    let id = id.trim_end_matches(['.', ';']);
    (!id.is_empty()).then(|| id.to_string())
}

// ---- snapshots ----------------------------------------------------------------

/// A saved summary of one table. Metadata only: no extent ids, tags,
/// principals, policies or data values.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub version: u32,
    pub id: String,
    pub saved_at_ms: i64,
    pub connection_id: String,
    pub database: String,
    pub table: String,
    pub total_extents: Option<u64>,
    pub total_rows: Option<u64>,
    pub original_bytes: Option<u64>,
    pub compressed_bytes: Option<u64>,
    pub hot_bytes: Option<u64>,
    /// How many extents the extent-level figures were computed from.
    pub sampled_extents: Option<usize>,
    pub small_share_pct: Option<f64>,
    pub p50_bytes: Option<u64>,
    pub p95_bytes: Option<u64>,
    /// The Small extents threshold (MB) the small share was judged with;
    /// absent in snapshots saved before it was recorded.
    #[serde(default)]
    pub small_extent_mb: Option<f64>,
}

pub const SNAPSHOT_VERSION: u32 = 1;
/// Snapshots kept in the store across every table; the oldest drop first,
/// so the file does not grow with every table ever inspected.
pub const MAX_SNAPSHOTS_TOTAL: usize = 2000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotKey {
    pub connection_id: String,
    pub database: String,
    pub table: String,
}

impl Snapshot {
    /// Written by this build or an older one. A newer build's snapshot may
    /// mean its fields differently: it is kept on disk but not shown.
    pub fn is_readable(&self) -> bool {
        self.version <= SNAPSHOT_VERSION
    }

    pub fn key_matches(&self, key: &SnapshotKey) -> bool {
        self.connection_id == key.connection_id
            && self.database == key.database
            && self.table == key.table
    }
}

pub fn build_snapshot(
    key: &SnapshotKey,
    id: String,
    saved_at_ms: i64,
    details: Option<&TableDetails>,
    extents: Option<&[Extent]>,
    t: &Thresholds,
) -> Snapshot {
    let (sampled, small_share, p50, p95) = match extents {
        Some(extents) if !extents.is_empty() => {
            let mut sizes: Vec<u64> = extents.iter().filter_map(|e| e.original_bytes).collect();
            sizes.sort_unstable();
            let small_share = match rule_small_extents(extents, t).evidence {
                Evidence::SmallExtents { share_pct, .. } => Some(share_pct),
                _ => None,
            };
            (
                Some(extents.len()),
                small_share,
                percentile(&sizes, 50.0),
                percentile(&sizes, 95.0),
            )
        }
        _ => (None, None, None, None),
    };
    Snapshot {
        version: SNAPSHOT_VERSION,
        id,
        saved_at_ms,
        connection_id: key.connection_id.clone(),
        database: key.database.clone(),
        table: key.table.clone(),
        total_extents: details.and_then(|d| d.total_extents),
        total_rows: details.and_then(|d| d.total_rows),
        original_bytes: details.and_then(|d| d.original_bytes),
        compressed_bytes: details.and_then(|d| d.compressed_bytes),
        hot_bytes: details.and_then(|d| d.hot_bytes),
        sampled_extents: sampled,
        small_share_pct: small_share,
        p50_bytes: p50,
        p95_bytes: p95,
        small_extent_mb: sampled.map(|_| t.small_extent_mb),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    TotalExtents,
    TotalRows,
    OriginalSize,
    CompressedSize,
    CompressionRatio,
    HotSize,
    /// How many extents the extent-level figures below came from.
    SampledExtents,
    /// The size under which an extent counted as small.
    SmallThreshold,
    SmallShare,
    P50Size,
    P95Size,
}

/// How a metric's numbers are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricUnit {
    Count,
    Bytes,
    Ratio,
    Percent,
}

impl Metric {
    pub fn unit(self) -> MetricUnit {
        match self {
            Metric::TotalExtents | Metric::TotalRows | Metric::SampledExtents => MetricUnit::Count,
            Metric::OriginalSize
            | Metric::CompressedSize
            | Metric::HotSize
            | Metric::SmallThreshold
            | Metric::P50Size
            | Metric::P95Size => MetricUnit::Bytes,
            Metric::CompressionRatio => MetricUnit::Ratio,
            Metric::SmallShare => MetricUnit::Percent,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MetricDelta {
    pub metric: Metric,
    pub before: Option<f64>,
    pub after: Option<f64>,
}

impl MetricDelta {
    /// `after - before`, only when both sides were reported.
    pub fn change(&self) -> Option<f64> {
        Some(self.after? - self.before?)
    }
}

fn metric_value(s: &Snapshot, metric: Metric) -> Option<f64> {
    let n = |v: Option<u64>| v.map(|v| v as f64);
    match metric {
        Metric::TotalExtents => n(s.total_extents),
        Metric::TotalRows => n(s.total_rows),
        Metric::OriginalSize => n(s.original_bytes),
        Metric::CompressedSize => n(s.compressed_bytes),
        Metric::CompressionRatio => ratio(s.original_bytes, s.compressed_bytes),
        Metric::HotSize => n(s.hot_bytes),
        Metric::SampledExtents => s.sampled_extents.map(|v| v as f64),
        Metric::SmallThreshold => s.small_extent_mb.map(|mb| mb * 1_000_000.0),
        Metric::SmallShare => s.small_share_pct,
        Metric::P50Size => n(s.p50_bytes),
        Metric::P95Size => n(s.p95_bytes),
    }
}

pub fn compare(before: &Snapshot, after: &Snapshot) -> Vec<MetricDelta> {
    [
        Metric::TotalExtents,
        Metric::TotalRows,
        Metric::OriginalSize,
        Metric::CompressedSize,
        Metric::CompressionRatio,
        Metric::HotSize,
        Metric::SampledExtents,
        Metric::SmallThreshold,
        Metric::SmallShare,
        Metric::P50Size,
        Metric::P95Size,
    ]
    .into_iter()
    .map(|metric| MetricDelta {
        metric,
        before: metric_value(before, metric),
        after: metric_value(after, metric),
    })
    .collect()
}

/// The extent-level figures of two snapshots were computed from different
/// samples or with a different Small extents threshold, so their change
/// may say more about the sampling than about the table.
pub fn sample_differs(before: &Snapshot, after: &Snapshot) -> bool {
    let differs = |a: Option<f64>, b: Option<f64>| matches!((a, b), (Some(a), Some(b)) if a != b);
    differs(
        before.sampled_extents.map(|v| v as f64),
        after.sampled_extents.map(|v| v as f64),
    ) || differs(before.small_extent_mb, after.small_extent_mb)
}

/// Add `snapshot` to `all`, keeping at most [`MAX_SNAPSHOTS_PER_TABLE`]
/// for its table and [`MAX_SNAPSHOTS_TOTAL`] overall (the oldest drop
/// first).
pub fn push_snapshot(all: &mut Vec<Snapshot>, snapshot: Snapshot) {
    let key = SnapshotKey {
        connection_id: snapshot.connection_id.clone(),
        database: snapshot.database.clone(),
        table: snapshot.table.clone(),
    };
    all.push(snapshot);
    let mut same: Vec<(i64, String)> = all
        .iter()
        .filter(|s| s.key_matches(&key))
        .map(|s| (s.saved_at_ms, s.id.clone()))
        .collect();
    if same.len() > MAX_SNAPSHOTS_PER_TABLE {
        same.sort();
        let drop: Vec<String> = same[..same.len() - MAX_SNAPSHOTS_PER_TABLE]
            .iter()
            .map(|(_, id)| id.clone())
            .collect();
        all.retain(|s| !drop.contains(&s.id));
    }
    if all.len() > MAX_SNAPSHOTS_TOTAL {
        all.sort_by_key(|s| s.saved_at_ms);
        let excess = all.len() - MAX_SNAPSHOTS_TOTAL;
        all.drain(..excess);
    }
}

/// The table's snapshots, newest first.
pub fn snapshots_for<'a>(all: &'a [Snapshot], key: &SnapshotKey) -> Vec<&'a Snapshot> {
    let mut out: Vec<&Snapshot> = all.iter().filter(|s| s.key_matches(key)).collect();
    out.sort_by_key(|s| std::cmp::Reverse(s.saved_at_ms));
    out
}

/// What the Compare button says: nothing saved yet, comparison switched
/// off while snapshots exist, or the snapshot being compared with.
#[derive(Clone, Debug, PartialEq)]
pub enum CompareChoice<'a> {
    NoneSaved,
    Off,
    Snapshot(&'a Snapshot),
}

/// The Compare button state for `key`. A chosen id that is not one of this
/// table's snapshots (deleted, or another table's) reads as Off.
pub fn compare_choice<'a>(
    all: &'a [Snapshot],
    key: &SnapshotKey,
    chosen: Option<&str>,
) -> CompareChoice<'a> {
    let mine = snapshots_for(all, key);
    if mine.is_empty() {
        return CompareChoice::NoneSaved;
    }
    chosen
        .and_then(|id| mine.into_iter().find(|s| s.id == id))
        .map_or(CompareChoice::Off, CompareChoice::Snapshot)
}

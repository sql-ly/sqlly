//! Lakehouse table health from Delta logs alone: one row per table with its
//! version, live files, small-file share, last maintenance and write,
//! deletion vectors, V-Order and protocol, plus findings that each carry a
//! reason and a Microsoft docs link. Data files are never read.

use chrono::{DateTime, Utc};

use crate::delta_log::{
    FileStats, Inline, LogGap, LogLimits, LogStore, Offload, TableDiscovery, TableLog, TablePath,
    discover_tables, read_table_log_with,
};
use crate::drift::DeltaSchema;
use crate::export::{csv_field, csv_notice, md_cell};
use crate::model::{FactSource, ResourceKey};
use crate::rest::ApiError;

/// Files under this size count as small. 32 MB is a quarter of the 128 MB
/// that Fabric's adaptive target file size starts at for small tables
/// (SQL analytics endpoint performance guidance), so a file this small is
/// well under what compaction aims for on any table.
pub const SMALL_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// The small-file finding needs at least this many live files...
pub const SMALL_FILE_MIN_FILES: u64 = 10;
/// ...and more than this share of them small.
pub const SMALL_FILE_SHARE: f64 = 0.5;
/// Tables read at once.
pub const TABLE_CONCURRENCY: usize = 5;
/// Tables read per lakehouse in one click.
pub const TABLE_BUDGET: usize = 200;

pub const DOCS_TABLE_MAINTENANCE: &str =
    "https://learn.microsoft.com/en-us/fabric/data-engineering/lakehouse-table-maintenance";
pub const DOCS_V_ORDER: &str =
    "https://learn.microsoft.com/en-us/fabric/data-engineering/delta-optimization-and-v-order";
pub const DOCS_SQL_ENDPOINT_PERFORMANCE: &str =
    "https://learn.microsoft.com/en-us/fabric/data-warehouse/sql-analytics-endpoint-performance";
pub const DOCS_DELTA_PROTOCOL: &str = "https://github.com/delta-io/delta/blob/master/PROTOCOL.md";

/// Operations that change a table's data, as Delta names them in
/// `commitInfo.operation`.
const WRITE_OPERATIONS: &[&str] = &[
    "WRITE",
    "STREAMING UPDATE",
    "MERGE",
    "UPDATE",
    "DELETE",
    "TRUNCATE",
    "COPY INTO",
    "RESTORE",
    "CREATE TABLE AS SELECT",
    "REPLACE TABLE AS SELECT",
    "CREATE OR REPLACE TABLE AS SELECT",
];

/// When an operation last ran, as far as the log shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LastOp {
    Found {
        version: u64,
        at: Option<DateTime<Utc>>,
    },
    /// Every retained commit was read and none is this operation.
    NotInRetainedLog,
    /// Not among the commits read; older ones were not read.
    NotInCommitsRead { read: usize },
}

/// A setting the log records, or does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    On,
    Off,
    NotReported,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HealthFinding {
    /// More than half the live files are under [`SMALL_FILE_BYTES`].
    SmallFiles { small: u64, total: u64 },
    /// No OPTIMIZE in the retained log.
    NoOptimizeInLog,
    /// No VACUUM in the retained log although files were rewritten.
    NoVacuumInLog,
    /// Live files carry deletion vectors.
    DeletionVectorFiles { files: u64 },
    /// Part of the log was not read.
    PartlyRead(LogGap),
    /// The table's log could not be read at all.
    ReadFailed(ApiError),
}

impl HealthFinding {
    pub fn docs_url(&self) -> &'static str {
        match self {
            Self::SmallFiles { .. } => DOCS_SQL_ENDPOINT_PERFORMANCE,
            Self::NoOptimizeInLog | Self::NoVacuumInLog | Self::DeletionVectorFiles { .. } => {
                DOCS_TABLE_MAINTENANCE
            }
            Self::PartlyRead(_) | Self::ReadFailed(_) => DOCS_DELTA_PROTOCOL,
        }
    }

    /// Plain English for exports; the app translates its own.
    pub fn english(&self) -> String {
        match self {
            Self::SmallFiles { small, total } => format!(
                "{small} of {total} live files are under 32 MB; many small files slow reads and the SQL analytics endpoint's sync. Run OPTIMIZE."
            ),
            Self::NoOptimizeInLog => {
                "No OPTIMIZE in the retained log; the table may never have been compacted."
                    .to_string()
            }
            Self::NoVacuumInLog => "No VACUUM in the retained log; files rewritten by OPTIMIZE, MERGE or DELETE stay in storage until VACUUM removes them (or vacuum logging is off).".to_string(),
            Self::DeletionVectorFiles { files } => format!(
                "{files} live files carry deletion vectors; deleted rows stay in them until OPTIMIZE rewrites them."
            ),
            Self::PartlyRead(gap) => format!("Partly read: {}", gap_english(gap)),
            Self::ReadFailed(e) => format!("Log not read: {e}"),
        }
    }
}

/// One table's row.
#[derive(Clone, Debug, PartialEq)]
pub struct TableHealth {
    pub table: TablePath,
    pub log: Result<TableLog, ApiError>,
    pub last_optimize: LastOp,
    pub last_vacuum: LastOp,
    pub last_write: LastOp,
    pub deletion_vectors: Flag,
    pub v_order: Flag,
    pub findings: Vec<HealthFinding>,
}

impl TableHealth {
    pub fn version(&self) -> Option<u64> {
        self.log.as_ref().ok()?.state_version
    }

    pub fn files(&self) -> Option<&FileStats> {
        self.log.as_ref().ok()?.files.as_ref()
    }

    /// Mean live file size.
    pub fn average_file_bytes(&self) -> Option<u64> {
        let f = self.files()?;
        (f.count > 0).then(|| f.total_bytes / f.count)
    }

    /// Share of live files under [`SMALL_FILE_BYTES`], 0.0 to 1.0.
    pub fn small_file_share(&self) -> Option<f64> {
        let f = self.files()?;
        (f.count > 0).then(|| f.small_files as f64 / f.count as f64)
    }

    pub fn partition_columns(&self) -> Option<&[String]> {
        Some(&self.log.as_ref().ok()?.metadata.as_ref()?.partition_columns)
    }

    /// `(reader, writer)` protocol versions.
    pub fn protocol(&self) -> Option<(Option<i64>, Option<i64>)> {
        let p = self.log.as_ref().ok()?.protocol.as_ref()?;
        Some((p.min_reader_version, p.min_writer_version))
    }

    pub fn is_partial(&self) -> bool {
        self.log.as_ref().map_or(true, TableLog::is_partial)
    }

    pub fn delta_schema(&self) -> Option<DeltaSchema> {
        self.log.as_ref().ok()?.delta_schema()
    }
}

fn last_op(log: &TableLog, matches: impl Fn(&str) -> bool) -> LastOp {
    if let Some(c) = log
        .history
        .iter()
        .find(|c| c.operation.as_deref().is_some_and(&matches))
    {
        return LastOp::Found {
            version: c.version,
            at: c.timestamp,
        };
    }
    let every_commit_known =
        log.history_complete && log.history.iter().all(|c| c.operation.is_some());
    if every_commit_known {
        LastOp::NotInRetainedLog
    } else {
        LastOp::NotInCommitsRead {
            read: log.history.len(),
        }
    }
}

/// Builds a table's row from its log.
pub fn assess(table: TablePath, read: Result<TableLog, ApiError>) -> TableHealth {
    let log = match read {
        Err(e) => {
            return TableHealth {
                table,
                findings: vec![HealthFinding::ReadFailed(e.clone())],
                log: Err(e),
                last_optimize: LastOp::NotInCommitsRead { read: 0 },
                last_vacuum: LastOp::NotInCommitsRead { read: 0 },
                last_write: LastOp::NotInCommitsRead { read: 0 },
                deletion_vectors: Flag::NotReported,
                v_order: Flag::NotReported,
            };
        }
        Ok(log) => log,
    };
    let last_optimize = last_op(&log, |op| op == "OPTIMIZE");
    let last_vacuum = last_op(&log, |op| op.starts_with("VACUUM"));
    let last_write = last_op(&log, |op| WRITE_OPERATIONS.contains(&op));

    let deletion_vectors = match (&log.metadata, &log.protocol) {
        (Some(m), _)
            if m.property("delta.enableDeletionVectors")
                .is_some_and(|v| v.eq_ignore_ascii_case("true")) =>
        {
            Flag::On
        }
        (_, Some(p)) if p.has_feature("deletionVectors") && log.metadata.is_none() => {
            Flag::NotReported
        }
        (Some(_), _) => Flag::Off,
        (None, _) => Flag::NotReported,
    };
    // Fabric records V-Order as the table property; a session default
    // applied at write time is not in the log.
    let v_order = match log.metadata.as_ref().and_then(|m| {
        m.property("delta.parquet.vorder.enabled")
            .or_else(|| m.property("delta.parquet.vorder.default"))
    }) {
        Some(v) if v.eq_ignore_ascii_case("true") => Flag::On,
        Some(v) if v.eq_ignore_ascii_case("false") => Flag::Off,
        _ => Flag::NotReported,
    };

    let mut findings = Vec::new();
    if let Some(f) = &log.files {
        if f.count >= SMALL_FILE_MIN_FILES
            && (f.small_files as f64) > (f.count as f64) * SMALL_FILE_SHARE
        {
            findings.push(HealthFinding::SmallFiles {
                small: f.small_files,
                total: f.count,
            });
        }
        if last_optimize == LastOp::NotInRetainedLog && f.count > 1 {
            findings.push(HealthFinding::NoOptimizeInLog);
        }
        if f.with_deletion_vectors > 0 {
            findings.push(HealthFinding::DeletionVectorFiles {
                files: f.with_deletion_vectors,
            });
        }
    }
    let rewrites = log.history.iter().any(|c| {
        matches!(
            c.operation.as_deref(),
            Some("OPTIMIZE" | "MERGE" | "UPDATE" | "DELETE")
        )
    });
    if last_vacuum == LastOp::NotInRetainedLog && rewrites {
        findings.push(HealthFinding::NoVacuumInLog);
    }
    findings.extend(
        log.gaps
            .iter()
            .filter(|g| !matches!(g, LogGap::HistoryCapped { .. }))
            .cloned()
            .map(HealthFinding::PartlyRead),
    );
    TableHealth {
        table,
        log: Ok(log),
        last_optimize,
        last_vacuum,
        last_write,
        deletion_vectors,
        v_order,
        findings,
    }
}

/// Every table of one lakehouse.
#[derive(Clone, Debug, PartialEq)]
pub struct LakehouseHealth {
    pub lakehouse: ResourceKey,
    pub discovery: TableDiscovery,
    /// Tables found beyond [`TABLE_BUDGET`], not read.
    pub tables_not_read: usize,
    pub tables: Vec<TableHealth>,
    pub read_at: DateTime<Utc>,
    pub source: FactSource,
}

impl LakehouseHealth {
    pub fn is_partial(&self) -> bool {
        !self.discovery.complete
            || self.tables_not_read > 0
            || self.tables.iter().any(TableHealth::is_partial)
    }
}

/// Lists the lakehouse's tables, then reads up to [`TABLE_BUDGET`] logs,
/// `concurrency` at a time, calling `on_each(done, total)` as each finishes.
/// A throttled reply stops starting new reads.
pub async fn read_lakehouse<S: LogStore + ?Sized>(
    store: &S,
    lakehouse: ResourceKey,
    limits: &LogLimits,
    concurrency: usize,
    now: DateTime<Utc>,
    source: FactSource,
    on_each: impl FnMut(usize, usize),
) -> Result<LakehouseHealth, ApiError> {
    read_lakehouse_with(
        store,
        lakehouse,
        limits,
        concurrency,
        now,
        source,
        on_each,
        &Inline,
    )
    .await
}

/// [`read_lakehouse`] with each table's checkpoint decode and large commit
/// parses run through `offload` (see [`Offload`]), so a UI thread awaiting
/// this only does the reads' bookkeeping.
#[allow(clippy::too_many_arguments)]
pub async fn read_lakehouse_with<S: LogStore + ?Sized, O: Offload + ?Sized>(
    store: &S,
    lakehouse: ResourceKey,
    limits: &LogLimits,
    concurrency: usize,
    now: DateTime<Utc>,
    source: FactSource,
    mut on_each: impl FnMut(usize, usize),
    offload: &O,
) -> Result<LakehouseHealth, ApiError> {
    use futures::StreamExt as _;
    use futures::stream::FuturesUnordered;

    let discovery = discover_tables(store).await?;
    let wanted: Vec<TablePath> = discovery
        .tables
        .iter()
        .take(TABLE_BUDGET)
        .cloned()
        .collect();
    let total = wanted.len();
    on_each(0, total);
    let read = |t: &TablePath| {
        let t = t.clone();
        async move {
            let r = read_table_log_with(store, &t, limits, offload).await;
            (t, r)
        }
    };
    let mut waiting = wanted.iter();
    let mut running = FuturesUnordered::new();
    for t in waiting.by_ref().take(concurrency.max(1)) {
        running.push(read(t));
    }
    let mut throttled = false;
    let mut tables = Vec::with_capacity(total);
    while let Some((t, r)) = running.next().await {
        throttled |= matches!(r, Err(ApiError::Throttled { .. }));
        tables.push(assess(t, r));
        on_each(tables.len(), total);
        if !throttled && let Some(next) = waiting.next() {
            running.push(read(next));
        }
    }
    // Tables never started because of throttling are reported as such.
    for t in waiting {
        tables.push(assess(
            t.clone(),
            Err(ApiError::Throttled {
                retry_after_secs: None,
                message: "Not read: OneLake throttled an earlier read.".into(),
            }),
        ));
    }
    tables.sort_by(|a, b| a.table.cmp(&b.table));
    Ok(LakehouseHealth {
        lakehouse,
        tables_not_read: discovery.tables.len().saturating_sub(total),
        discovery,
        tables,
        read_at: now,
        source,
    })
}

// ---- export -------------------------------------------------------------------

/// Decimal megabytes with one decimal, as shown in exports.
pub fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

fn last_op_english(op: &LastOp) -> String {
    match op {
        LastOp::Found { version, at } => match at {
            Some(t) => format!("v{version} {}", t.format("%Y-%m-%d %H:%M UTC")),
            None => format!("v{version}"),
        },
        LastOp::NotInRetainedLog => "Not in the retained log".into(),
        LastOp::NotInCommitsRead { read } => format!("Not in the {read} commits read"),
    }
}

fn flag_english(f: Flag) -> &'static str {
    match f {
        Flag::On => "On",
        Flag::Off => "Off",
        Flag::NotReported => "Not reported",
    }
}

pub fn gap_english(gap: &LogGap) -> String {
    match gap {
        LogGap::ListingIncomplete { entries } => {
            format!("the _delta_log listing stopped after {entries} entries")
        }
        LogGap::NoLog => "no commits or checkpoints in _delta_log".into(),
        LogGap::CheckpointRefused { version, reason } => match reason {
            crate::delta_log::CheckpointRefusal::UuidNamed => {
                format!("checkpoint v{version} is a V2 checkpoint, which is not read")
            }
            crate::delta_log::CheckpointRefusal::Sidecars => {
                format!("checkpoint v{version} keeps its files in sidecars, which are not read")
            }
        },
        LogGap::CheckpointTooLarge {
            version,
            bytes,
            budget,
        } => format!(
            "checkpoint v{version} is {} (read budget {})",
            megabytes(*bytes),
            megabytes(*budget)
        ),
        LogGap::CheckpointUnreadable { version, message } => {
            format!("checkpoint v{version} could not be read: {message}")
        }
        LogGap::NoReplayBase { oldest_retained } => format!(
            "no readable checkpoint and commits before v{oldest_retained} are no longer retained, so live files are not known"
        ),
        LogGap::StateCommitsCapped {
            replayed_to,
            latest,
        } => format!("files are as of v{replayed_to}; commits up to v{latest} were not replayed"),
        LogGap::CommitTooLarge {
            version,
            bytes,
            budget,
        } => format!(
            "commit v{version} is {} (read budget {})",
            megabytes(*bytes),
            megabytes(*budget)
        ),
        LogGap::CommitUnreadable { version, message } => {
            format!("commit v{version} could not be read: {message}")
        }
        LogGap::MissingCommit { version } => format!("commit v{version} is missing from the log"),
        LogGap::ByteBudget { budget } => {
            format!("stopped at the {} read budget", megabytes(*budget))
        }
        LogGap::HistoryCapped { unread } => {
            format!("{unread} older commits were not read for history")
        }
    }
}

const HEADERS: [&str; 15] = [
    "table",
    "delta_version",
    "latest_version",
    "live_files",
    "total_size",
    "average_file_size",
    "small_files_under_32mb",
    "partition_columns",
    "last_optimize",
    "last_vacuum",
    "last_write",
    "deletion_vectors",
    "v_order",
    "protocol",
    "findings",
];

fn row_cells(t: &TableHealth) -> [String; 15] {
    let nr = || "Not reported".to_string();
    let files = t.files();
    [
        t.table.display(),
        t.version().map_or_else(nr, |v| v.to_string()),
        t.log
            .as_ref()
            .ok()
            .and_then(|l| l.latest_version)
            .map_or_else(nr, |v| v.to_string()),
        files.map_or_else(nr, |f| f.count.to_string()),
        files.map_or_else(nr, |f| megabytes(f.total_bytes)),
        t.average_file_bytes().map_or_else(nr, megabytes),
        match (files, t.small_file_share()) {
            (Some(f), Some(s)) => format!("{} ({:.0}%)", f.small_files, s * 100.0),
            (Some(_), None) => "0".into(),
            _ => nr(),
        },
        t.partition_columns().map_or_else(nr, |p| {
            if p.is_empty() {
                "None".into()
            } else {
                p.join(", ")
            }
        }),
        last_op_english(&t.last_optimize),
        last_op_english(&t.last_vacuum),
        last_op_english(&t.last_write),
        flag_english(t.deletion_vectors).into(),
        flag_english(t.v_order).into(),
        t.protocol().map_or_else(nr, |(r, w)| {
            let v = |x: Option<i64>| x.map_or("?".to_string(), |n| n.to_string());
            format!("reader {} / writer {}", v(r), v(w))
        }),
        t.findings
            .iter()
            .map(HealthFinding::english)
            .collect::<Vec<_>>()
            .join(" "),
    ]
}

fn scope_line(h: &LakehouseHealth, lakehouse_name: &str) -> String {
    let source = match h.source {
        FactSource::SampleData => "Sample data",
        _ => "Delta log",
    };
    let mut line = format!(
        "{lakehouse_name}: {} tables read from {source} at {}; only _delta_log was read, never data files",
        h.tables.len(),
        h.read_at.format("%Y-%m-%d %H:%M UTC")
    );
    if h.is_partial() {
        line.push_str("; PARTIAL");
        if h.tables_not_read > 0 {
            line.push_str(&format!(", {} tables not read", h.tables_not_read));
        }
        if !h.discovery.failed_schemas.is_empty() {
            line.push_str(&format!(
                ", {} folders could not be listed",
                h.discovery.failed_schemas.len()
            ));
        }
    }
    line
}

/// CSV (CRLF, formula-guarded) with a leading `#` scope line.
pub fn to_csv(h: &LakehouseHealth, lakehouse_name: &str) -> String {
    let mut out = format!("{}\r\n", csv_notice(&scope_line(h, lakehouse_name)));
    out.push_str(&HEADERS.join(","));
    out.push_str("\r\n");
    for t in &h.tables {
        let cells: Vec<String> = row_cells(t).iter().map(|c| csv_field(c)).collect();
        out.push_str(&cells.join(","));
        out.push_str("\r\n");
    }
    out
}

/// Markdown table with a scope line and a docs footer.
pub fn to_markdown(h: &LakehouseHealth, lakehouse_name: &str) -> String {
    let mut out = format!("{}\n\n", scope_line(h, lakehouse_name));
    out.push_str(&format!("| {} |\n", HEADERS.join(" | ")));
    out.push_str(&format!("|{}\n", "---|".repeat(HEADERS.len())));
    for t in &h.tables {
        let cells: Vec<String> = row_cells(t).iter().map(|c| md_cell(c)).collect();
        out.push_str(&format!("| {} |\n", cells.join(" | ")));
    }
    out.push_str(&format!(
        "\nSmall files are under 32 MB. Guidance: {DOCS_TABLE_MAINTENANCE} · {DOCS_V_ORDER} · {DOCS_SQL_ENDPOINT_PERFORMANCE}\n"
    ));
    out
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::delta_log::read_table_log;
    use crate::sample_delta::LogBuilder;

    fn t0() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 10, 8, 0, 0).unwrap()
    }

    async fn health_of(b: &LogBuilder) -> TableHealth {
        let t = TablePath::new(None, "t");
        let log = read_table_log(&b.store(), &t, &LogLimits::default()).await;
        assess(t, log)
    }

    #[tokio::test]
    async fn small_files_are_flagged_with_the_threshold() {
        let mut b = LogBuilder::new("Tables/t", t0());
        b.create(&[("a", "long")], &[], &[], (1, 2, &[], &[]));
        for i in 0..12 {
            b.write("WRITE", &[(&format!("f{i}"), 1024 * 1024)], &[]);
        }
        b.write("OPTIMIZE", &[], &[]);
        let h = health_of(&b).await;
        // OPTIMIZE rewrote files and nothing vacuumed them since.
        assert_eq!(
            h.findings,
            vec![
                HealthFinding::SmallFiles {
                    small: 12,
                    total: 12
                },
                HealthFinding::NoVacuumInLog
            ]
        );
        assert_eq!(h.small_file_share(), Some(1.0));
        assert!(matches!(h.last_optimize, LastOp::Found { version: 13, .. }));
        assert_eq!(h.last_vacuum, LastOp::NotInRetainedLog);
        assert!(matches!(h.last_write, LastOp::Found { version: 12, .. }));
        assert_eq!(h.findings[0].docs_url(), DOCS_SQL_ENDPOINT_PERFORMANCE);
    }

    #[tokio::test]
    async fn never_optimized_and_never_vacuumed_need_the_whole_retained_log() {
        let mut b = LogBuilder::new("Tables/t", t0());
        b.create(
            &[("a", "long")],
            &[],
            &[("delta.enableDeletionVectors", "true")],
            (3, 7, &["deletionVectors"], &["deletionVectors"]),
        );
        b.write("WRITE", &[("a", 100 << 20), ("b", 100 << 20)], &[]);
        b.write("MERGE", &[("c", 100 << 20)], &["a"]);
        b.delete_with_dv("b", 3);
        let h = health_of(&b).await;
        assert!(h.findings.contains(&HealthFinding::NoOptimizeInLog));
        assert!(h.findings.contains(&HealthFinding::NoVacuumInLog));
        assert!(
            h.findings
                .contains(&HealthFinding::DeletionVectorFiles { files: 1 })
        );
        assert_eq!(h.deletion_vectors, Flag::On);
        assert_eq!(h.v_order, Flag::NotReported);
        assert_eq!(h.protocol(), Some((Some(3), Some(7))));
    }

    #[tokio::test]
    async fn a_capped_history_never_claims_an_operation_is_absent() {
        let mut b = LogBuilder::new("Tables/t", t0());
        b.create(&[("a", "long")], &[], &[], (1, 2, &[], &[]));
        b.write("OPTIMIZE", &[], &[]);
        for i in 0..5 {
            b.write("WRITE", &[(&format!("f{i}"), 1)], &[]);
        }
        b.checkpoint(crate::sample_delta::CheckpointFile::Single);
        let t = TablePath::new(None, "t");
        let limits = LogLimits {
            max_history_commits: 2,
            ..LogLimits::default()
        };
        let log = read_table_log(&b.store(), &t, &limits).await;
        let h = assess(t, log);
        assert!(matches!(h.last_optimize, LastOp::NotInCommitsRead { .. }));
        assert!(!h.findings.contains(&HealthFinding::NoOptimizeInLog));
    }

    #[tokio::test]
    async fn v_order_comes_only_from_the_table_property() {
        let mut b = LogBuilder::new("Tables/t", t0());
        b.create(
            &[("a", "long")],
            &[],
            &[("delta.parquet.vorder.enabled", "true")],
            (1, 2, &[], &[]),
        );
        assert_eq!(health_of(&b).await.v_order, Flag::On);
    }

    #[test]
    fn a_failed_read_is_a_row_with_its_error_and_nothing_else_known() {
        let h = assess(
            TablePath::new(Some("dbo"), "x"),
            Err(ApiError::Forbidden {
                message: "no".into(),
                request_id: None,
            }),
        );
        assert_eq!(h.version(), None);
        assert_eq!(h.files(), None);
        assert!(h.is_partial());
        let cells = row_cells(&h);
        assert_eq!(cells[0], "dbo.x");
        assert_eq!(cells[3], "Not reported");
        assert!(cells[14].starts_with("Log not read: Forbidden"));
    }

    #[tokio::test]
    async fn the_sample_lakehouses_cover_every_health_state() {
        let now = t0();
        let key = |id: &str| ResourceKey {
            workspace_id: "ws".into(),
            item_id: id.into(),
        };
        let logs = crate::sample_delta::sample_lakehouse_logs(now, key("g"), key("s"), key("b"));
        let mut all = Vec::new();
        for (k, store) in &logs {
            let h = read_lakehouse(
                store,
                k.clone(),
                &LogLimits::default(),
                TABLE_CONCURRENCY,
                now,
                FactSource::SampleData,
                |_, _| {},
            )
            .await
            .unwrap();
            all.push(h);
        }
        let find = |name: &str| {
            all.iter()
                .flat_map(|h| &h.tables)
                .find(|t| t.table.name == name)
                .unwrap_or_else(|| panic!("{name}"))
        };
        // Clean.
        let clean = find("daily_revenue");
        assert!(clean.findings.is_empty(), "{:?}", clean.findings);
        assert_eq!(clean.v_order, Flag::On);
        assert!(matches!(clean.last_vacuum, LastOp::Found { .. }));
        assert!(clean.log.as_ref().unwrap().checkpoint.is_some());
        // Small-file-heavy, version as the drift sample says.
        let orders = find("orders");
        assert!(
            orders
                .findings
                .iter()
                .any(|f| matches!(f, HealthFinding::SmallFiles { .. }))
        );
        assert_eq!(orders.version(), Some(124));
        assert_eq!(
            orders
                .log
                .as_ref()
                .unwrap()
                .checkpoint
                .as_ref()
                .map(|c| c.parts),
            Some(2)
        );
        // Never optimized.
        let customers = find("customers");
        assert!(customers.findings.contains(&HealthFinding::NoOptimizeInLog));
        assert_eq!(customers.deletion_vectors, Flag::On);
        // Partly read.
        let raw = find("raw_orders");
        assert_eq!(raw.table.schema.as_deref(), Some("dbo"));
        assert!(raw.findings.iter().any(|f| matches!(
            f,
            HealthFinding::PartlyRead(LogGap::StateCommitsCapped { .. })
        )));
        // V2 UUID checkpoint is now decoded cleanly even without a retained v0 commit.
        let events = find("events");
        assert!(events.files().is_some());
        assert!(events.log.as_ref().unwrap().checkpoint.is_some());
        // The restricted folder could not be listed.
        let bronze = all.iter().find(|h| h.lakehouse == key("b")).unwrap();
        assert_eq!(bronze.discovery.failed_schemas.len(), 1);
        assert!(bronze.is_partial());
        assert!(
            !all.iter()
                .find(|h| h.lakehouse == key("g"))
                .unwrap()
                .is_partial()
        );
    }

    #[tokio::test]
    async fn exports_state_scope_and_unknowns_plainly() {
        let mut b = LogBuilder::new("Tables/t", t0());
        b.create(&[("a", "long")], &["a"], &[], (1, 2, &[], &[]));
        b.write("WRITE", &[("=f", 2 << 20)], &[]);
        let mut store = b.store();
        store.put("Tables/u/_delta_log/x.crc", b"{}".to_vec(), None);
        let h = read_lakehouse(
            &store,
            ResourceKey {
                workspace_id: "w".into(),
                item_id: "i".into(),
            },
            &LogLimits::default(),
            2,
            t0(),
            FactSource::DeltaLog,
            |_, _| {},
        )
        .await
        .unwrap();
        let csv = to_csv(&h, "Gold");
        assert!(csv.starts_with("\"# Gold: 2 tables read from Delta log at 2026-12-10 08:00 UTC; only _delta_log was read, never data files; PARTIAL\"\r\n"));
        assert!(csv.contains("\r\nt,1,1,1,2.0 MB,2.0 MB,1 (100%),a,"));
        let md = to_markdown(&h, "Gold");
        assert!(md.contains("| u | Not reported |"), "{md}");
        assert!(md.contains(DOCS_V_ORDER));
    }

    /// Runs the work where it is called and counts the calls.
    #[derive(Default)]
    struct CountingOffload(std::cell::Cell<usize>);

    impl Offload for CountingOffload {
        fn run<R: Send + 'static>(
            &self,
            work: impl FnOnce() -> R + Send + 'static,
        ) -> impl Future<Output = R> {
            self.0.set(self.0.get() + 1);
            std::future::ready(work())
        }
    }

    #[tokio::test]
    async fn a_lakehouse_read_hands_every_checkpoint_to_the_offload() {
        use crate::sample_delta::CheckpointFile;
        let mut store = crate::delta_log::MemoryLogStore::new();
        for name in ["t", "u", "v"] {
            let mut b = LogBuilder::new(&format!("Tables/{name}"), t0());
            b.create(&[("a", "long")], &[], &[], (1, 2, &[], &[]));
            b.write("WRITE", &[("f", 2 << 20)], &[]);
            if name != "v" {
                b.checkpoint(CheckpointFile::Single);
            }
            b.merge_into(&mut store);
        }
        let lakehouse = ResourceKey {
            workspace_id: "w".into(),
            item_id: "i".into(),
        };
        let offload = CountingOffload::default();
        let with = read_lakehouse_with(
            &store,
            lakehouse.clone(),
            &LogLimits::default(),
            2,
            t0(),
            FactSource::DeltaLog,
            |_, _| {},
            &offload,
        )
        .await
        .unwrap();
        // The two checkpoints; the small commits are parsed in place.
        assert_eq!(offload.0.get(), 2);
        let inline = read_lakehouse(
            &store,
            lakehouse,
            &LogLimits::default(),
            2,
            t0(),
            FactSource::DeltaLog,
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(with, inline);
        assert_eq!(with.tables.len(), 3);
    }
}

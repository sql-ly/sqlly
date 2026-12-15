//! Pure health rules: functions from snapshots to findings, no server, no
//! clock, no I/O — unit-testable with constructed snapshots alone.
//!
//! Each rule is a unit struct implementing [`HealthRule`]. A rule maps its
//! collector outcome to a status (`Unsupported` / `PermissionDenied` /
//! `Skipped` / `Unknown`), turns measured rows into bounded findings
//! worst-first, attaches rich [`RuleMetadata`], and writes remediation guidance
//! that explains trade-offs and shows SQL — guidance the UI displays, never
//! executes automatically.

use std::collections::{BTreeMap, HashSet};

use super::snapshots::{
    CollectorOutcome, HealthSnapshots, PartsSummary, WorkloadQueryRow, WorkloadRank,
};
use super::{
    CheckStatus, EvidenceTable, FindingConfidence, HealthCategory, HealthFinding, HealthThresholds,
    RemediationRisk, RuleMetadata, RuleResult, Severity, qualified_clickhouse_table,
    quote_clickhouse_ident, sql_string_literal,
};

/// Stable rule ids — the contract the UI keys panels and suppression on.
pub const RULE_TOO_MANY_PARTS: &str = "too_many_parts";
pub const RULE_TINY_INSERT_BATCHES: &str = "tiny_insert_batches";
pub const RULE_MERGE_PRESSURE: &str = "merge_pressure";
pub const RULE_STUCK_MUTATIONS: &str = "stuck_mutations";
pub const RULE_EXPENSIVE_QUERIES: &str = "expensive_queries";
pub const RULE_RECENT_QUERY_FAILURES: &str = "recent_query_failures";
pub const RULE_REPLICATION_HEALTH: &str = "replication_health";
pub const RULE_LOW_DISK_SPACE: &str = "low_disk_space";
pub const RULE_MEMORY_PRESSURE: &str = "memory_pressure";
pub const RULE_SCHEMA_ANTIPATTERNS: &str = "schema_antipatterns";

const CLICKHOUSE_ENGINES: &[&str] = &["ClickHouse"];
const PRIV_PARTS: &[&str] = &["SELECT ON system.parts"];
const PRIV_MERGES: &[&str] = &["SELECT ON system.merges"];
const PRIV_MUTATIONS: &[&str] = &["SELECT ON system.mutations"];
const PRIV_QUERY_LOG: &[&str] = &["SELECT ON system.query_log"];
const PRIV_REPLICAS: &[&str] = &["SELECT ON system.replicas"];
const PRIV_DISKS: &[&str] = &["SELECT ON system.disks"];
const PRIV_MEMORY: &[&str] = &[
    "SELECT ON system.metrics",
    "SELECT ON system.asynchronous_metrics",
];
const PRIV_SCHEMA: &[&str] = &["SELECT ON system.tables", "SELECT ON system.columns"];

/// The typed rule contract: stable metadata + pure evaluation from snapshots
/// and thresholds to a [`RuleResult`].
pub trait HealthRule: Send + Sync {
    fn metadata(&self) -> RuleMetadata;

    fn rule_id(&self) -> &'static str {
        self.metadata().rule_id
    }

    fn title(&self) -> &'static str {
        self.metadata().title
    }

    fn docs(&self) -> &'static str {
        self.metadata().docs
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult;
}

/// Every rule (all 10), in the stable order reports present them.
pub fn all_rules() -> [&'static dyn HealthRule; 10] {
    [
        &TOO_MANY_PARTS,
        &TINY_INSERT_BATCHES,
        &MERGE_PRESSURE,
        &STUCK_MUTATIONS,
        &EXPENSIVE_QUERIES,
        &RECENT_QUERY_FAILURES,
        &REPLICATION_HEALTH,
        &LOW_DISK_SPACE,
        &MEMORY_PRESSURE,
        &SCHEMA_ANTIPATTERNS,
    ]
}

pub const TOO_MANY_PARTS: TooManyPartsRule = TooManyPartsRule;
pub const TINY_INSERT_BATCHES: TinyInsertBatchesRule = TinyInsertBatchesRule;
pub const MERGE_PRESSURE: MergePressureRule = MergePressureRule;
pub const STUCK_MUTATIONS: StuckMutationsRule = StuckMutationsRule;
pub const EXPENSIVE_QUERIES: ExpensiveQueriesRule = ExpensiveQueriesRule;
pub const RECENT_QUERY_FAILURES: RecentQueryFailuresRule = RecentQueryFailuresRule;
pub const REPLICATION_HEALTH: ReplicationHealthRule = ReplicationHealthRule;
pub const LOW_DISK_SPACE: LowDiskSpaceRule = LowDiskSpaceRule;
pub const MEMORY_PRESSURE: MemoryPressureRule = MemoryPressureRule;
pub const SCHEMA_ANTIPATTERNS: SchemaAntipatternsRule = SchemaAntipatternsRule;

// ---- shared helpers --------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn make_finding(
    meta: RuleMetadata,
    confidence: Option<FindingConfidence>,
    risk: Option<RemediationRisk>,
    target: String,
    severity: Severity,
    measured: String,
    threshold: String,
    evidence: Option<EvidenceTable>,
    sql: String,
    remediation: String,
) -> HealthFinding {
    HealthFinding {
        rule_id: meta.rule_id.to_string(),
        revision: meta.revision,
        category: meta.category,
        confidence: confidence.unwrap_or(meta.default_confidence),
        remediation_risk: risk.unwrap_or(meta.remediation_risk),
        i18n_key: meta.i18n_key.to_string(),
        applicable_engines: meta
            .applicable_engines
            .iter()
            .map(|e| (*e).to_string())
            .collect(),
        required_privileges: meta
            .required_privileges
            .iter()
            .map(|p| (*p).to_string())
            .collect(),
        target,
        severity,
        measured,
        threshold,
        evidence,
        sql,
        remediation,
        docs: meta.docs.to_string(),
    }
}

fn skipped<T>(meta: RuleMetadata, outcome: &CollectorOutcome<T>) -> RuleResult {
    let (status, reason) = match outcome {
        CollectorOutcome::Unsupported { reason } => {
            (CheckStatus::Unsupported, Some(reason.clone()))
        }
        CollectorOutcome::PermissionDenied { reason } => {
            (CheckStatus::PermissionDenied, Some(reason.clone()))
        }
        CollectorOutcome::Cancelled => (CheckStatus::Skipped, Some("scan cancelled".to_string())),
        CollectorOutcome::Failed { reason } => (CheckStatus::Unknown, Some(reason.clone())),
        CollectorOutcome::Collected(_) => (CheckStatus::Skipped, None),
    };
    RuleResult {
        rule_id: meta.rule_id.to_string(),
        title: meta.title.to_string(),
        category: meta.category,
        revision: meta.revision,
        i18n_key: meta.i18n_key.to_string(),
        status,
        severity: Severity::Unknown,
        summary: String::new(),
        reason,
        findings: Vec::new(),
    }
}

fn evaluated(
    meta: RuleMetadata,
    summary: String,
    reason: Option<String>,
    mut findings: Vec<HealthFinding>,
    max_findings: usize,
) -> RuleResult {
    findings.sort_by_key(|finding| std::cmp::Reverse(finding.severity));
    findings.truncate(max_findings.max(1));
    let severity = findings.iter().fold(Severity::Healthy, |worst, finding| {
        worst.worst(finding.severity)
    });
    let status = match severity {
        Severity::Healthy | Severity::Unknown => CheckStatus::Ok,
        Severity::Warning => CheckStatus::Warning,
        Severity::Critical => CheckStatus::Critical,
    };
    RuleResult {
        rule_id: meta.rule_id.to_string(),
        title: meta.title.to_string(),
        category: meta.category,
        revision: meta.revision,
        i18n_key: meta.i18n_key.to_string(),
        status,
        severity,
        summary,
        reason,
        findings,
    }
}

fn evidence(columns: &[&str], rows: Vec<Vec<String>>, max_rows: usize) -> EvidenceTable {
    EvidenceTable {
        columns: columns.iter().map(|column| (*column).to_string()).collect(),
        rows: rows.into_iter().take(max_rows.max(1)).collect(),
    }
}

/// Format bytes the way the UI shows sizes (1024 base, one decimal).
pub fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if value < KB * KB {
        format!("{:.1} KB", value / KB)
    } else if value < KB * KB * KB {
        format!("{:.1} MB", value / (KB * KB))
    } else if value < KB * KB * KB * KB {
        format!("{:.1} GB", value / (KB * KB * KB))
    } else {
        format!("{:.1} TB", value / (KB * KB * KB * KB))
    }
}

/// Format a count with thousands separators.
pub fn fmt_count(count: u64) -> String {
    let digits = count.to_string();
    let mut out = String::new();
    for (idx, digit) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Format milliseconds as a duration for evidence display.
pub fn fmt_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1_000.0)
    } else if ms < 3_600_000 {
        format!("{:.1} min", ms as f64 / 60_000.0)
    } else {
        format!("{:.1} h", ms as f64 / 3_600_000.0)
    }
}

/// Format an age in seconds compactly ("45s", "2m 05s", "3h 04m", "5d 03h").
pub fn fmt_age_seconds(seconds: i64) -> String {
    if seconds < 0 {
        return format!("{seconds}s");
    }
    let days = seconds / 86_400;
    let hours = (seconds % 86_400) / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let secs = seconds % 60;
    if days > 0 {
        format!("{days}d {hours:02}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Shorten long text (query shapes, commands, exception text) for targets
/// and evidence cells.
pub fn truncate_text(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            return out;
        }
        out.push(ch);
    }
    out
}

fn whitespace_collapsed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---- 1. TOO_MANY_PARTS ------------------------------------------------------

pub struct TooManyPartsRule;

const PARTS_DOCS: &str =
    "https://clickhouse.com/docs/en/engines/table-engines/mergetree-family/mergetree";

impl HealthRule for TooManyPartsRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_TOO_MANY_PARTS,
            revision: 2,
            title: "Too many active parts",
            i18n_key: "clickhouse.health.rules.too_many_parts",
            category: HealthCategory::Storage,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::Moderate,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_PARTS,
            docs: PARTS_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let summary_data = match &snapshots.parts {
            CollectorOutcome::Collected(parts) => parts,
            other => return skipped(meta, other),
        };
        if summary_data.rows.is_empty() {
            return evaluated(
                meta,
                "no active parts found outside system tables".to_string(),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        }

        let warning = thresholds.parts_warning_per_partition;
        let critical = thresholds.parts_critical_per_partition;
        let mut findings = Vec::new();
        let mut warned_partitions = 0u64;
        let mut critical_partitions = 0u64;

        let mut table_totals: BTreeMap<(String, String), (u64, u64, u64, u64)> = BTreeMap::new();

        for row in &summary_data.rows {
            let entry = table_totals
                .entry((row.database.clone(), row.table.clone()))
                .or_insert((0, 0, 0, 0));
            entry.0 = entry.0.saturating_add(row.part_count);
            entry.1 = entry.1.saturating_add(row.row_count);
            entry.2 = entry.2.saturating_add(row.compressed_bytes);
            entry.3 = entry.3.saturating_add(1);

            let severity = if row.part_count >= critical {
                critical_partitions += 1;
                Some(Severity::Critical)
            } else if row.part_count >= warning {
                warned_partitions += 1;
                Some(Severity::Warning)
            } else {
                None
            };
            let Some(severity) = severity else { continue };
            let age = row
                .oldest_part_age_seconds
                .map(fmt_age_seconds)
                .unwrap_or_else(|| "unknown".to_string());
            let table_ref = qualified_clickhouse_table(&row.database, &row.table);
            let partition_id = row.effective_partition_id();
            let target = format!("{table_ref}[{partition_id}]");
            findings.push(make_finding(
                meta,
                None,
                None,
                target,
                severity,
                format!("{} active parts", fmt_count(row.part_count)),
                if severity == Severity::Critical {
                    format!(
                        "≥ {} parts/partition (critical — servers before 23.6 reject inserts at 300; newer ones slow them at 1,000)",
                        fmt_count(critical)
                    )
                } else {
                    format!("≥ {} parts/partition (warning)", fmt_count(warning))
                },
                Some(evidence(
                    &[
                        "database",
                        "table",
                        "partition_id",
                        "parts",
                        "rows",
                        "compressed",
                        "oldest part",
                    ],
                    vec![vec![
                        row.database.clone(),
                        row.table.clone(),
                        partition_id.to_string(),
                        fmt_count(row.part_count),
                        fmt_count(row.row_count),
                        fmt_bytes(row.compressed_bytes),
                        age,
                    ]],
                    thresholds.max_evidence_rows,
                )),
                summary_data.sql.clone(),
                partition_parts_remediation(&row.database, &row.table, partition_id),
            ));
        }

        // Table-wide active part total check (>= 1,000 warning / >= 3,000 critical).
        let mut table_alerts = 0u64;
        for ((database, table), (total_parts, total_rows, total_bytes, partition_count)) in
            table_totals
        {
            let table_severity = if total_parts >= thresholds.parts_critical_per_table {
                Some(Severity::Critical)
            } else if total_parts >= thresholds.parts_warning_per_table {
                Some(Severity::Warning)
            } else {
                None
            };
            let Some(severity) = table_severity else {
                continue;
            };
            table_alerts += 1;
            let table_ref = qualified_clickhouse_table(&database, &table);
            findings.push(make_finding(
                meta,
                None,
                Some(RemediationRisk::High),
                table_ref.clone(),
                severity,
                format!(
                    "{} total active parts across {} partition(s)",
                    fmt_count(total_parts),
                    fmt_count(partition_count)
                ),
                if severity == Severity::Critical {
                    format!(
                        "≥ {} total active parts/table (critical)",
                        fmt_count(thresholds.parts_critical_per_table)
                    )
                } else {
                    format!(
                        "≥ {} total active parts/table (warning)",
                        fmt_count(thresholds.parts_warning_per_table)
                    )
                },
                Some(evidence(
                    &[
                        "database",
                        "table",
                        "total parts",
                        "partitions",
                        "rows",
                        "compressed",
                    ],
                    vec![vec![
                        database.clone(),
                        table.clone(),
                        fmt_count(total_parts),
                        fmt_count(partition_count),
                        fmt_count(total_rows),
                        fmt_bytes(total_bytes),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                summary_data.sql.clone(),
                table_parts_remediation(&database, &table),
            ));
        }

        // Tiny-parts skew on partitions already exceeding the warning threshold:
        // kept as a secondary table signal without inflating the partition `warned`
        // counter.
        for (database, table, partitions, min_rows) in tiny_part_skew(summary_data, thresholds) {
            let table_ref = qualified_clickhouse_table(&database, &table);
            findings.push(make_finding(
                meta,
                Some(FindingConfidence::Medium),
                Some(RemediationRisk::Low),
                table_ref,
                Severity::Warning,
                format!("smallest part holds {} rows", min_rows),
                format!(
                    "≤ {} row(s) with ≥ {} parts",
                    thresholds.tiny_part_rows,
                    fmt_count(warning)
                ),
                Some(evidence(
                    &[
                        "database",
                        "table",
                        "partitions over threshold",
                        "smallest part rows",
                    ],
                    vec![vec![
                        database.clone(),
                        table.clone(),
                        fmt_count(partitions),
                        fmt_count(min_rows),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                summary_data.sql.clone(),
                table_parts_remediation(&database, &table),
            ));
        }

        let summary = if findings.is_empty() {
            format!(
                "all {} partitions within thresholds (≥ {} parts/partition warns)",
                fmt_count(summary_data.rows.len() as u64),
                fmt_count(warning)
            )
        } else if table_alerts > 0 {
            format!(
                "{critical_partitions} critical, {warned_partitions} warned of {} partitions scanned ({table_alerts} table(s) over total-parts cap)",
                fmt_count(summary_data.rows.len() as u64)
            )
        } else {
            format!(
                "{critical_partitions} critical, {warned_partitions} warned of {} partitions scanned",
                fmt_count(summary_data.rows.len() as u64)
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

fn tiny_part_skew(
    parts: &PartsSummary,
    thresholds: &HealthThresholds,
) -> Vec<(String, String, u64, u64)> {
    let mut by_table: Vec<(String, String, u64, u64)> = Vec::new();
    for row in &parts.rows {
        if row.part_count < thresholds.parts_warning_per_partition
            || row.min_part_rows > thresholds.tiny_part_rows
        {
            continue;
        }
        match by_table
            .iter_mut()
            .find(|(database, table, _, _)| database == &row.database && table == &row.table)
        {
            Some((_, _, partitions, smallest)) => {
                *partitions += 1;
                *smallest = (*smallest).min(row.min_part_rows);
            }
            None => by_table.push((
                row.database.clone(),
                row.table.clone(),
                1,
                row.min_part_rows,
            )),
        }
    }
    by_table
}

fn partition_parts_remediation(database: &str, table: &str, partition_id: &str) -> String {
    let table_ref = qualified_clickhouse_table(database, table);
    let pid_lit = sql_string_literal(partition_id);
    format!(
        "Investigate insert batching first: micro-batch or single-row INSERTs create parts faster than background merges can compact them (batch 10,000–100,000 rows per INSERT or enable `async_insert = 1`). Avoid running whole-table `OPTIMIZE TABLE {table_ref} FINAL`, which causes severe I/O and CPU write amplification across every partition; if you must consolidate this partition manually off-peak, target only `OPTIMIZE TABLE {table_ref} PARTITION ID {pid_lit};` (add `FINAL` only when immediate single-part compaction is worth rewriting the entire partition)."
    )
}

fn table_parts_remediation(database: &str, table: &str) -> String {
    let table_ref = qualified_clickhouse_table(database, table);
    format!(
        "High table-wide active part counts slow metadata startup, primary-key memory loading, and query planning. Check whether the `PARTITION BY` expression is overly granular (e.g. per-hour or high-cardinality tenant IDs instead of `toYYYYMM(...)`) and batch small writes (`async_insert = 1`). Do NOT run whole-table `OPTIMIZE TABLE {table_ref} FINAL` on a large table — it triggers massive I/O amplification across all partitions; compact individual hot partitions via `OPTIMIZE TABLE {table_ref} PARTITION ID '<partition_id>';` or drop expired partitions."
    )
}

// ---- 2. TINY_INSERT_BATCHES -------------------------------------------------

pub struct TinyInsertBatchesRule;

const ASYNC_INSERT_DOCS: &str = "https://clickhouse.com/docs/en/optimize/asynchronous-inserts";

impl HealthRule for TinyInsertBatchesRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_TINY_INSERT_BATCHES,
            revision: 1,
            title: "Tiny insert batches",
            i18n_key: "clickhouse.health.rules.tiny_insert_batches",
            category: HealthCategory::Storage,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::Low,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_PARTS,
            docs: ASYNC_INSERT_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let parts = match &snapshots.parts {
            CollectorOutcome::Collected(parts) => parts,
            other => return skipped(meta, other),
        };
        if parts.rows.is_empty() {
            return evaluated(
                meta,
                "no active parts to inspect for micro-batching".to_string(),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        }

        let min_parts = thresholds.tiny_batch_min_parts.max(2);
        let avg_floor = thresholds.tiny_batch_avg_rows_warning.max(1);
        let mut findings = Vec::new();

        for row in &parts.rows {
            if row.part_count < min_parts {
                continue;
            }
            let avg_rows = row.row_count / row.part_count.max(1);
            if avg_rows >= avg_floor && row.min_part_rows > thresholds.tiny_part_rows {
                continue;
            }
            let severity = if row.part_count >= thresholds.parts_warning_per_partition
                && avg_rows <= avg_floor / 10
            {
                Severity::Critical
            } else {
                Severity::Warning
            };
            let table_ref = qualified_clickhouse_table(&row.database, &row.table);
            let partition_id = row.effective_partition_id();
            findings.push(make_finding(
                meta,
                None,
                None,
                format!("{table_ref}[{partition_id}]"),
                severity,
                format!(
                    "{} parts averaging {} rows/part (min {} row(s))",
                    fmt_count(row.part_count),
                    fmt_count(avg_rows),
                    fmt_count(row.min_part_rows)
                ),
                format!(
                    "≥ {} parts with avg < {} rows/part or min ≤ {} row(s)",
                    fmt_count(min_parts),
                    fmt_count(avg_floor),
                    fmt_count(thresholds.tiny_part_rows)
                ),
                Some(evidence(
                    &[
                        "database",
                        "table",
                        "partition_id",
                        "parts",
                        "total rows",
                        "avg rows/part",
                        "min rows/part",
                    ],
                    vec![vec![
                        row.database.clone(),
                        row.table.clone(),
                        partition_id.to_string(),
                        fmt_count(row.part_count),
                        fmt_count(row.row_count),
                        fmt_count(avg_rows),
                        fmt_count(row.min_part_rows),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                parts.sql.clone(),
                format!(
                    "Each `INSERT` into {table_ref} creates at least one new data part on disk. Batch 10,000–100,000 rows per client `INSERT`, or enable server-side buffering with `SETTINGS async_insert = 1, wait_for_async_insert = 1` on the ingestion user/profile so ClickHouse coalesces micro-batches in memory before writing parts."
                ),
            ));
        }

        let summary = if findings.is_empty() {
            format!(
                "no micro-batch part fragmentation across {} partition(s)",
                fmt_count(parts.rows.len() as u64)
            )
        } else {
            format!(
                "{} partition(s) show micro-batch insert fragmentation",
                findings.len()
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

// ---- 3. MERGE_PRESSURE ------------------------------------------------------

pub struct MergePressureRule;

const MERGES_DOCS: &str = "https://clickhouse.com/docs/en/operations/system-tables/merges";

impl HealthRule for MergePressureRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_MERGE_PRESSURE,
            revision: 1,
            title: "Background merge pressure",
            i18n_key: "clickhouse.health.rules.merge_pressure",
            category: HealthCategory::MergesAndMutations,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::ReadOnly,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_MERGES,
            docs: MERGES_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let merges = match &snapshots.merges {
            CollectorOutcome::Collected(merges) => merges,
            other => return skipped(meta, other),
        };
        if merges.rows.is_empty() {
            return evaluated(
                meta,
                "no active background merges running".to_string(),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        }

        let mut findings = Vec::new();
        let active_count = merges.rows.len() as u64;
        if active_count >= thresholds.merge_backlog_warning {
            let severity = if active_count >= thresholds.merge_backlog_critical {
                Severity::Critical
            } else {
                Severity::Warning
            };
            let total_bytes: u64 = merges
                .rows
                .iter()
                .map(|r| r.total_size_bytes)
                .fold(0u64, u64::saturating_add);
            let ev_rows: Vec<Vec<String>> = merges
                .rows
                .iter()
                .take(thresholds.max_evidence_rows)
                .map(|r| {
                    vec![
                        r.database.clone(),
                        r.table.clone(),
                        fmt_count(r.num_parts),
                        format!("{:.1}s", r.elapsed_seconds),
                        format!("{:.1}%", r.progress * 100.0),
                        fmt_bytes(r.total_size_bytes),
                    ]
                })
                .collect();
            findings.push(make_finding(
                meta,
                None,
                None,
                "system.merges".to_string(),
                severity,
                format!(
                    "{} concurrent merges ({} compressed source data)",
                    fmt_count(active_count),
                    fmt_bytes(total_bytes)
                ),
                format!(
                    "≥ {} active merges warns, ≥ {} is critical",
                    fmt_count(thresholds.merge_backlog_warning),
                    fmt_count(thresholds.merge_backlog_critical)
                ),
                Some(evidence(
                    &["database", "table", "parts", "elapsed", "progress", "size"],
                    ev_rows,
                    thresholds.max_evidence_rows,
                )),
                merges.sql.clone(),
                "Sustained high concurrent merge counts saturate background pool threads and disk bandwidth. Reduce incoming part creation rate (batch inserts / `async_insert = 1`), inspect disk I/O throughput, and verify `background_pool_size` in `system.settings` matches available CPU cores and NVMe/object-storage bandwidth.".to_string(),
            ));
        }

        for row in &merges.rows {
            let elapsed_u64 = row.elapsed_seconds.max(0.0) as u64;
            let severity = if elapsed_u64 >= thresholds.merge_long_running_critical_seconds {
                Some(Severity::Critical)
            } else if elapsed_u64 >= thresholds.merge_long_running_warning_seconds {
                Some(Severity::Warning)
            } else {
                None
            };
            let Some(severity) = severity else { continue };
            let table_ref = qualified_clickhouse_table(&row.database, &row.table);
            let kind = if row.is_mutation {
                "mutation merge"
            } else {
                "merge"
            };
            findings.push(make_finding(
                meta,
                None,
                None,
                table_ref.clone(),
                severity,
                format!(
                    "{kind} running for {} ({:.1}% of {})",
                    fmt_age_seconds(elapsed_u64 as i64),
                    row.progress * 100.0,
                    fmt_bytes(row.total_size_bytes)
                ),
                format!(
                    "elapsed ≥ {} warns, ≥ {} is critical",
                    fmt_age_seconds(thresholds.merge_long_running_warning_seconds as i64),
                    fmt_age_seconds(thresholds.merge_long_running_critical_seconds as i64)
                ),
                Some(evidence(
                    &["database", "table", "kind", "parts", "elapsed", "progress", "size"],
                    vec![vec![
                        row.database.clone(),
                        row.table.clone(),
                        kind.to_string(),
                        fmt_count(row.num_parts),
                        fmt_age_seconds(elapsed_u64 as i64),
                        format!("{:.1}%", row.progress * 100.0),
                        fmt_bytes(row.total_size_bytes),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                merges.sql.clone(),
                format!(
                    "Long-running merges on {table_ref} hold disk read/write bandwidth and memory while rewriting wide parts. Check whether disk I/O is throttled, whether an expensive mutation or `OPTIMIZE ... FINAL` triggered a giant merge, and inspect `system.merges` (`memory_usage`, `merge_algorithm`) before scheduling additional compactions."
                ),
            ));
        }

        let summary = if findings.is_empty() {
            format!(
                "{} active merge(s), all within duration and concurrency thresholds",
                fmt_count(active_count)
            )
        } else {
            format!(
                "{} merge-pressure finding(s) across {} active merge(s)",
                findings.len(),
                fmt_count(active_count)
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

// ---- 4. STUCK_MUTATIONS -----------------------------------------------------

pub struct StuckMutationsRule;

const MUTATIONS_DOCS: &str = "https://clickhouse.com/docs/en/sql-reference/statements/alter";

impl HealthRule for StuckMutationsRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_STUCK_MUTATIONS,
            revision: 2,
            title: "Stuck or failed mutations",
            i18n_key: "clickhouse.health.rules.stuck_mutations",
            category: HealthCategory::MergesAndMutations,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::Moderate,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_MUTATIONS,
            docs: MUTATIONS_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let data = match &snapshots.mutations {
            CollectorOutcome::Collected(mutations) => mutations,
            other => return skipped(meta, other),
        };
        let mut findings = Vec::new();
        let mut failed = 0u64;
        let mut stale = 0u64;
        let mut pending = 0u64;

        for row in &data.rows {
            if row.is_done {
                continue;
            }
            pending += 1;
            let age_text = row
                .age_seconds
                .map(fmt_age_seconds)
                .unwrap_or_else(|| "unknown age".to_string());
            let failure_severity = if !row.latest_fail_reason.is_empty() {
                failed += 1;
                Some(Severity::Critical)
            } else if row
                .age_seconds
                .is_some_and(|age| age >= thresholds.mutation_stuck_seconds)
            {
                stale += 1;
                Some(Severity::Critical)
            } else if row
                .age_seconds
                .is_some_and(|age| age >= thresholds.mutation_stale_seconds)
            {
                stale += 1;
                Some(Severity::Warning)
            } else {
                None
            };
            let Some(severity) = failure_severity else {
                continue;
            };
            let (measured, threshold) = if row.latest_fail_reason.is_empty() {
                (
                    format!("pending for {age_text}"),
                    format!(
                        "≥ {} warns, ≥ {} is critical",
                        fmt_age_seconds(thresholds.mutation_stale_seconds),
                        fmt_age_seconds(thresholds.mutation_stuck_seconds)
                    ),
                )
            } else {
                (
                    format!(
                        "failed: {}",
                        truncate_text(&whitespace_collapsed(&row.latest_fail_reason), 160)
                    ),
                    "no failed mutations".to_string(),
                )
            };
            let table_ref = qualified_clickhouse_table(&row.database, &row.table);
            findings.push(make_finding(
                meta,
                None,
                None,
                format!("{table_ref}[{}]", truncate_text(&row.mutation_id, 40)),
                severity,
                measured,
                threshold,
                Some(evidence(
                    &[
                        "database",
                        "table",
                        "mutation",
                        "command",
                        "parts to do",
                        "age",
                        "fail reason",
                    ],
                    vec![vec![
                        row.database.clone(),
                        row.table.clone(),
                        truncate_text(&row.mutation_id, 40),
                        truncate_text(&whitespace_collapsed(&row.command), 80),
                        fmt_count(row.parts_to_do),
                        age_text,
                        truncate_text(&whitespace_collapsed(&row.latest_fail_reason), 120),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                data.sql.clone(),
                mutation_remediation(&row.database, &row.table, &row.mutation_id),
            ));
        }

        let summary = if findings.is_empty() {
            format!("no mutations pending beyond thresholds ({pending} pending, all fresh)")
        } else {
            format!("{failed} failed, {stale} stale of {pending} pending mutations")
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

fn mutation_remediation(database: &str, table: &str, mutation_id: &str) -> String {
    format!(
        "Mutations rewrite whole parts asynchronously, so a mutation on a large table can take time — the age thresholds flag mutations that appear wedged or failed. A failed mutation stays in `system.mutations` with `is_done = 0` until cancelled: `KILL MUTATION WHERE database = {} AND table = {} AND mutation_id = {};` removes it from the queue. Fix the underlying expression or column issue first, and prefer lightweight `DELETE FROM` (23.3+) or partition drops (`ALTER TABLE ... DROP PARTITION ID ...`) over heavy row-level `ALTER TABLE ... UPDATE/DELETE` mutations.",
        sql_string_literal(database),
        sql_string_literal(table),
        sql_string_literal(mutation_id)
    )
}

// ---- 5. EXPENSIVE_QUERIES ---------------------------------------------------

pub struct ExpensiveQueriesRule;

const WORKLOAD_DOCS: &str = "https://clickhouse.com/docs/en/operations/system-tables/query_log";

impl HealthRule for ExpensiveQueriesRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_EXPENSIVE_QUERIES,
            revision: 2,
            title: "Expensive queries",
            i18n_key: "clickhouse.health.rules.expensive_queries",
            category: HealthCategory::Workload,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::ReadOnly,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_QUERY_LOG,
            docs: WORKLOAD_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let workload = match &snapshots.workload {
            CollectorOutcome::Collected(workload) => workload,
            other => return skipped(meta, other),
        };

        struct AggregatedHit {
            row: WorkloadQueryRow,
            ranks: Vec<WorkloadRank>,
            measured_parts: Vec<String>,
            threshold_parts: Vec<String>,
            severity: Severity,
            sql: String,
        }

        let mut by_hash: Vec<(String, AggregatedHit)> = Vec::new();

        for (rank, rows) in [
            (WorkloadRank::ReadBytes, &workload.top_by_read_bytes),
            (WorkloadRank::Duration, &workload.top_by_duration),
            (WorkloadRank::Frequency, &workload.top_by_frequency),
        ] {
            let rank_sql = workload
                .sql
                .iter()
                .find(|sql| sql.contains(&format!("ORDER BY {} DESC", rank.order_column())))
                .cloned()
                .unwrap_or_default();
            for row in rows.iter() {
                let Some((measured, threshold, severity)) = workload_finding(rank, row, thresholds)
                else {
                    continue;
                };
                let key = if row.query_hash.is_empty() {
                    row.query_text.clone()
                } else {
                    row.query_hash.clone()
                };
                if let Some((_, existing)) = by_hash.iter_mut().find(|(k, _)| *k == key) {
                    if !existing.ranks.contains(&rank) {
                        existing.ranks.push(rank);
                        existing.measured_parts.push(measured);
                        existing.threshold_parts.push(threshold);
                    }
                    existing.severity = existing.severity.worst(severity);
                } else {
                    by_hash.push((
                        key,
                        AggregatedHit {
                            row: row.clone(),
                            ranks: vec![rank],
                            measured_parts: vec![measured],
                            threshold_parts: vec![threshold],
                            severity,
                            sql: rank_sql.clone(),
                        },
                    ));
                }
            }
        }

        let mut findings = Vec::new();
        for (_, hit) in by_hash {
            let rank_labels = hit
                .ranks
                .iter()
                .map(|r| r.label())
                .collect::<Vec<_>>()
                .join(", ");
            let primary_rank = hit.ranks[0];
            findings.push(make_finding(
                meta,
                None,
                None,
                format!(
                    "[{rank_labels}] {} ({})",
                    truncate_text(&whitespace_collapsed(&hit.row.query_text), 72),
                    truncate_text(&hit.row.query_hash, 12)
                ),
                hit.severity,
                hit.measured_parts.join("; "),
                hit.threshold_parts.join("; "),
                Some(evidence(
                    &[
                        "dimensions",
                        "query",
                        "executions",
                        "total read",
                        "avg read",
                        "total duration",
                        "avg duration",
                        "last seen",
                    ],
                    vec![vec![
                        rank_labels,
                        truncate_text(&whitespace_collapsed(&hit.row.query_text), 96),
                        fmt_count(hit.row.executions),
                        fmt_bytes(hit.row.total_read_bytes),
                        fmt_bytes(hit.row.avg_read_bytes),
                        fmt_duration_ms(hit.row.total_duration_ms),
                        fmt_duration_ms(hit.row.avg_duration_ms),
                        hit.row.last_seen.clone(),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                hit.sql,
                workload_remediation(primary_rank),
            ));
        }

        let top_degraded: Vec<&str> = workload
            .degraded
            .iter()
            .filter(|d| d.starts_with("top queries"))
            .map(String::as_str)
            .collect();
        let degraded_note = if top_degraded.is_empty() {
            None
        } else {
            Some(top_degraded.join("; "))
        };
        let degraded_suffix = if top_degraded.is_empty() {
            String::new()
        } else {
            format!(" (partial — {} ranking query failed)", top_degraded.len())
        };

        let summary = if findings.is_empty() {
            format!(
                "no query over thresholds in the last {} h (total read ≥ {}, avg duration ≥ {}, executions ≥ {}){degraded_suffix}",
                workload.window_hours,
                fmt_bytes(thresholds.expensive_read_bytes),
                fmt_duration_ms(thresholds.expensive_duration_ms),
                fmt_count(thresholds.expensive_executions)
            )
        } else {
            format!(
                "{} workload query shape(s) over thresholds in the last {} h{degraded_suffix}",
                findings.len(),
                workload.window_hours
            )
        };
        evaluated(
            meta,
            summary,
            degraded_note,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

fn workload_finding(
    rank: WorkloadRank,
    row: &WorkloadQueryRow,
    thresholds: &HealthThresholds,
) -> Option<(String, String, Severity)> {
    match rank {
        WorkloadRank::ReadBytes => {
            let limit = thresholds.expensive_read_bytes;
            (row.total_read_bytes >= limit).then(|| {
                (
                    format!("{} read over the window", fmt_bytes(row.total_read_bytes)),
                    format!("≥ {} total read", fmt_bytes(limit)),
                    if row.total_read_bytes >= limit.saturating_mul(10) {
                        Severity::Critical
                    } else {
                        Severity::Warning
                    },
                )
            })
        }
        WorkloadRank::Duration => {
            let limit = thresholds.expensive_duration_ms;
            (row.avg_duration_ms >= limit).then(|| {
                (
                    format!("{} average", fmt_duration_ms(row.avg_duration_ms)),
                    format!("≥ {} average duration", fmt_duration_ms(limit)),
                    if row.avg_duration_ms >= limit.saturating_mul(5) {
                        Severity::Critical
                    } else {
                        Severity::Warning
                    },
                )
            })
        }
        WorkloadRank::Frequency => {
            let limit = thresholds.expensive_executions;
            (row.executions >= limit).then(|| {
                (
                    format!("{} executions over the window", fmt_count(row.executions)),
                    format!("≥ {} executions", fmt_count(limit)),
                    if row.executions >= limit.saturating_mul(10) {
                        Severity::Critical
                    } else {
                        Severity::Warning
                    },
                )
            })
        }
    }
}

fn workload_remediation(rank: WorkloadRank) -> String {
    match rank {
        WorkloadRank::ReadBytes => {
            "These shapes read the most bytes over the window. Verify `WHERE` predicates align with the table's `ORDER BY` prefix and `PARTITION BY` key (`EXPLAIN indexes = 1 <query>;`), avoid `SELECT *` on wide columnar tables, and consider projections or incremental materialized views for recurring aggregations.".to_string()
        }
        WorkloadRank::Duration => {
            "These shapes average the longest runtimes. Inspect primary-key granule pruning with `EXPLAIN indexes = 1 <query>;`, push filters before `JOIN` / `GROUP BY`, and check whether `PREWHERE` or a projection can eliminate full-part column scans.".to_string()
        }
        WorkloadRank::Frequency => {
            "These shapes execute at high frequency. Per-row point lookups or sub-second polling against raw analytical tables contend for query slots and CPU; batch client reads, enable the ClickHouse query cache (`use_query_cache = 1`) for dashboard queries, or pre-aggregate into a summary table via a materialized view.".to_string()
        }
    }
}

// ---- 6. RECENT_QUERY_FAILURES -----------------------------------------------

pub struct RecentQueryFailuresRule;

impl HealthRule for RecentQueryFailuresRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_RECENT_QUERY_FAILURES,
            revision: 1,
            title: "Recent query failures",
            i18n_key: "clickhouse.health.rules.recent_query_failures",
            category: HealthCategory::Workload,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::ReadOnly,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_QUERY_LOG,
            docs: WORKLOAD_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let workload = match &snapshots.workload {
            CollectorOutcome::Collected(workload) => workload,
            other => return skipped(meta, other),
        };

        if let Some(failure_err) = workload
            .degraded
            .iter()
            .find(|d| d.starts_with("recent failures:"))
        {
            return RuleResult {
                rule_id: meta.rule_id.to_string(),
                title: meta.title.to_string(),
                category: meta.category,
                revision: meta.revision,
                i18n_key: meta.i18n_key.to_string(),
                status: CheckStatus::Unknown,
                severity: Severity::Unknown,
                summary: String::new(),
                reason: Some(failure_err.clone()),
                findings: Vec::new(),
            };
        }

        if workload.recent_failures.is_empty() {
            return evaluated(
                meta,
                format!(
                    "no query exceptions recorded in the last {} h",
                    workload.window_hours
                ),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        }

        let failures_sql = workload
            .sql
            .iter()
            .find(|s| s.contains("ExceptionWhileProcessing"))
            .cloned()
            .unwrap_or_default();

        // Group failures by exception_code so operational error classes surface
        // cleanly without drowning the panel in duplicate rows.
        let mut by_code: BTreeMap<i64, Vec<&super::snapshots::WorkloadFailureRow>> =
            BTreeMap::new();
        for row in &workload.recent_failures {
            by_code.entry(row.exception_code).or_default().push(row);
        }

        let mut findings = Vec::new();
        for (code, group) in by_code {
            let count = group.len() as u64;
            let is_severe_engine_code = matches!(
                code,
                241 // MEMORY_LIMIT_EXCEEDED
                | 252 // TOO_MANY_PARTS
                | 159 // TIMEOUT_EXCEEDED
                | 202 // TOO_MANY_SIMULTANEOUS_QUERIES
                | 242 // TABLE_IS_READ_ONLY
                | 225 // NO_ZOOKEEPER
            );
            let severity = if (is_severe_engine_code && count >= 1)
                || count >= thresholds.recent_failures_critical
            {
                if count >= thresholds.recent_failures_warning || code == 252 || code == 242 {
                    Severity::Critical
                } else {
                    Severity::Warning
                }
            } else if count >= thresholds.recent_failures_warning {
                Severity::Warning
            } else {
                continue;
            };

            let sample = group[0];
            let code_label = clickhouse_exception_code_name(code);
            let target = match code_label {
                Some(name) => format!("Code {code} ({name})"),
                None => format!("Code {code}"),
            };
            let ev_rows: Vec<Vec<String>> = group
                .iter()
                .take(thresholds.max_evidence_rows)
                .map(|r| {
                    vec![
                        r.failed_at.clone(),
                        r.user_name.clone(),
                        r.exception_code.to_string(),
                        truncate_text(&whitespace_collapsed(&r.exception), 96),
                        truncate_text(&whitespace_collapsed(&r.query_text), 80),
                    ]
                })
                .collect();
            findings.push(make_finding(
                meta,
                None,
                None,
                target,
                severity,
                format!(
                    "{} failure(s) in last {} h — latest: {}",
                    fmt_count(count),
                    workload.window_hours,
                    truncate_text(&whitespace_collapsed(&sample.exception), 100)
                ),
                if is_severe_engine_code {
                    "resource/capacity exception in workload".to_string()
                } else {
                    format!(
                        "≥ {} failures warns, ≥ {} is critical",
                        fmt_count(thresholds.recent_failures_warning),
                        fmt_count(thresholds.recent_failures_critical)
                    )
                },
                Some(evidence(
                    &["failed_at", "user", "code", "exception", "sample query"],
                    ev_rows,
                    thresholds.max_evidence_rows,
                )),
                failures_sql.clone(),
                failure_code_remediation(code),
            ));
        }

        let summary = if findings.is_empty() {
            format!(
                "{} isolated query exception(s) in the last {} h (below repeat thresholds)",
                fmt_count(workload.recent_failures.len() as u64),
                workload.window_hours
            )
        } else {
            format!(
                "{} recurring/critical exception class(es) across {} recent failure(s)",
                findings.len(),
                fmt_count(workload.recent_failures.len() as u64)
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

fn clickhouse_exception_code_name(code: i64) -> Option<&'static str> {
    match code {
        159 => Some("TIMEOUT_EXCEEDED"),
        202 => Some("TOO_MANY_SIMULTANEOUS_QUERIES"),
        225 => Some("NO_ZOOKEEPER"),
        241 => Some("MEMORY_LIMIT_EXCEEDED"),
        242 => Some("TABLE_IS_READ_ONLY"),
        252 => Some("TOO_MANY_PARTS"),
        60 => Some("UNKNOWN_TABLE"),
        47 => Some("UNKNOWN_IDENTIFIER"),
        497 => Some("ACCESS_DENIED"),
        _ => None,
    }
}

fn failure_code_remediation(code: i64) -> String {
    match code {
        252 => "Inserts are being rejected with `TOO_MANY_PARTS` (`parts_to_throw_insert`). Stop micro-batch writes immediately, switch ingestion to batched `INSERT`s or `async_insert = 1`, and allow background merges to drain active parts.".to_string(),
        241 => "Queries are hitting `MEMORY_LIMIT_EXCEEDED`. Inspect high-cardinality `GROUP BY` / `JOIN` queries in `system.query_log`, enable external spill (`max_bytes_before_external_group_by`, `max_bytes_before_external_sort`) where appropriate, or tighten `WHERE` key pruning.".to_string(),
        159 => "Queries are aborting with `TIMEOUT_EXCEEDED`. Check `EXPLAIN indexes = 1` on the failing query shapes for missing primary-key or partition pruning, and review `max_execution_time` on the user profile.".to_string(),
        242 => "Writes failed with `TABLE_IS_READ_ONLY`. Inspect `system.replicas` and ClickHouse Keeper / ZooKeeper connectivity to restore the replica session.".to_string(),
        _ => "Review the exception text and sample queries in `system.query_log` to fix broken client SQL, missing grants, or workload capacity limits.".to_string(),
    }
}

// ---- 7. REPLICATION_HEALTH --------------------------------------------------

pub struct ReplicationHealthRule;

const REPLICAS_DOCS: &str = "https://clickhouse.com/docs/en/operations/system-tables/replicas";

impl HealthRule for ReplicationHealthRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_REPLICATION_HEALTH,
            revision: 2,
            title: "Replication health",
            i18n_key: "clickhouse.health.rules.replication_health",
            category: HealthCategory::Replication,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::Moderate,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_REPLICAS,
            docs: REPLICAS_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let data = match &snapshots.replicas {
            CollectorOutcome::Collected(replicas) => replicas,
            other => return skipped(meta, other),
        };
        if data.rows.is_empty() {
            return evaluated(
                meta,
                "no replicated tables registered (system.replicas is empty)".to_string(),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        }
        let mut findings = Vec::new();
        let mut unhealthy = 0u64;
        for row in &data.rows {
            let readonly = row.is_readonly || row.is_session_expired;
            let severity = if readonly
                || row.absolute_delay_seconds >= thresholds.replica_delay_critical_seconds
                || row.queue_size >= thresholds.replica_queue_critical
            {
                Severity::Critical
            } else if row.absolute_delay_seconds >= thresholds.replica_delay_warning_seconds
                || row.queue_size >= thresholds.replica_queue_warning
            {
                Severity::Warning
            } else {
                continue;
            };
            unhealthy += 1;
            let measured = if readonly {
                let why = if row.is_session_expired && row.is_readonly {
                    "read-only (session expired)"
                } else if row.is_session_expired {
                    "session expired"
                } else {
                    "read-only"
                };
                format!("replica is {why}, delay {}s", row.absolute_delay_seconds)
            } else {
                format!(
                    "delay {}s, queue {} ({} inserts, {} merges)",
                    row.absolute_delay_seconds,
                    fmt_count(row.queue_size),
                    fmt_count(row.inserts_in_queue),
                    fmt_count(row.merges_in_queue)
                )
            };
            let threshold = if readonly {
                "no read-only replicas".to_string()
            } else if severity == Severity::Critical {
                format!(
                    "delay ≥ {}s or queue ≥ {}",
                    thresholds.replica_delay_critical_seconds, thresholds.replica_queue_critical
                )
            } else {
                format!(
                    "delay ≥ {}s or queue ≥ {}",
                    thresholds.replica_delay_warning_seconds, thresholds.replica_queue_warning
                )
            };
            let table_ref = qualified_clickhouse_table(&row.database, &row.table);
            findings.push(make_finding(
                meta,
                None,
                None,
                format!("{table_ref} @ {}", row.replica_name),
                severity,
                measured,
                threshold,
                Some(evidence(
                    &[
                        "database",
                        "table",
                        "replica",
                        "read-only",
                        "session expired",
                        "delay s",
                        "queue",
                        "inserts",
                        "merges",
                        "queue updated",
                    ],
                    vec![vec![
                        row.database.clone(),
                        row.table.clone(),
                        row.replica_name.clone(),
                        row.is_readonly.to_string(),
                        row.is_session_expired.to_string(),
                        row.absolute_delay_seconds.to_string(),
                        fmt_count(row.queue_size),
                        fmt_count(row.inserts_in_queue),
                        fmt_count(row.merges_in_queue),
                        row.seconds_since_last_queue_update
                            .map(|seconds| format!("{seconds}s ago"))
                            .unwrap_or_else(|| "never".to_string()),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                data.sql.clone(),
                replica_remediation(&row.database, &row.table, readonly),
            ));
        }
        let summary = if unhealthy == 0 {
            format!(
                "all {} replicas within thresholds",
                fmt_count(data.rows.len() as u64)
            )
        } else {
            format!(
                "{unhealthy} of {} replicas over thresholds",
                fmt_count(data.rows.len() as u64)
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

fn replica_remediation(database: &str, table: &str, readonly: bool) -> String {
    let table_ref = qualified_clickhouse_table(database, table);
    if readonly {
        return format!(
            "A read-only replica on {table_ref} usually lost its ClickHouse Keeper / ZooKeeper session. Verify Keeper quorum and network reachability (`SELECT * FROM system.zookeeper WHERE path = '/';`), check `zookeeper_exception` in `system.replicas`, and once Keeper is healthy run `SYSTEM RESTART REPLICA {table_ref};` (or `SYSTEM RESTORE REPLICA {table_ref};` if metadata was lost)."
        );
    }
    format!(
        "A lagging replication queue on {table_ref} drains once network fetches and background merges catch up. Inspect `system.replication_queue` (`postpone_reason`, `last_exception`) and `system.replicated_fetches` to see whether fetches are throttled or blocked on merges."
    )
}

// ---- 8. LOW_DISK_SPACE ------------------------------------------------------

pub struct LowDiskSpaceRule;

const DISKS_DOCS: &str = "https://clickhouse.com/docs/en/operations/system-tables/disks";

impl HealthRule for LowDiskSpaceRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_LOW_DISK_SPACE,
            revision: 2,
            title: "Low disk space",
            i18n_key: "clickhouse.health.rules.low_disk_space",
            category: HealthCategory::Resources,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::High,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_DISKS,
            docs: DISKS_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let data = match &snapshots.disks {
            CollectorOutcome::Collected(disks) => disks,
            other => return skipped(meta, other),
        };
        if data.rows.is_empty() {
            return evaluated(
                meta,
                "no disks reported by system.disks".to_string(),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        }
        let mut findings = Vec::new();
        let mut skipped_disks = 0u64;
        let mut lowest_percent = u64::MAX;

        for row in &data.rows {
            if row.is_virtual_or_object_storage() {
                skipped_disks += 1;
                continue;
            }
            let free_percent =
                ((u128::from(row.free_bytes) * 100) / u128::from(row.total_bytes)) as u64;
            lowest_percent = lowest_percent.min(free_percent);
            let severity = if free_percent <= thresholds.disk_free_percent_critical
                || row.free_bytes <= thresholds.disk_free_bytes_critical
            {
                Severity::Critical
            } else if free_percent <= thresholds.disk_free_percent_warning {
                Severity::Warning
            } else {
                continue;
            };
            let by_percent = free_percent <= thresholds.disk_free_percent_critical;
            let absolute_floor_hit = row.free_bytes <= thresholds.disk_free_bytes_critical;
            findings.push(make_finding(
                meta,
                None,
                None,
                row.name.clone(),
                severity,
                format!(
                    "{}% free ({}, {} of {})",
                    free_percent,
                    row.path,
                    fmt_bytes(row.free_bytes),
                    fmt_bytes(row.total_bytes)
                ),
                if severity == Severity::Critical {
                    format!(
                        "≤ {}% or ≤ {} free (tripped by {})",
                        thresholds.disk_free_percent_critical,
                        fmt_bytes(thresholds.disk_free_bytes_critical),
                        if by_percent && absolute_floor_hit {
                            "both"
                        } else if by_percent {
                            "percent"
                        } else {
                            "absolute floor"
                        }
                    )
                } else {
                    format!("≤ {}% free", thresholds.disk_free_percent_warning)
                },
                Some(evidence(
                    &["disk", "type", "path", "free", "total", "free %"],
                    vec![vec![
                        row.name.clone(),
                        if row.disk_type.is_empty() {
                            "local".to_string()
                        } else {
                            row.disk_type.clone()
                        },
                        row.path.clone(),
                        fmt_bytes(row.free_bytes),
                        fmt_bytes(row.total_bytes),
                        format!("{free_percent}%"),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                data.sql.clone(),
                disk_remediation(),
            ));
        }

        let summary = if findings.is_empty() {
            let lowest = if lowest_percent == u64::MAX {
                "n/a (object-storage/virtual only)".to_string()
            } else {
                format!("{lowest_percent}%")
            };
            if skipped_disks > 0 {
                format!(
                    "local disks within thresholds (lowest free {lowest}; {skipped_disks} virtual/object-storage disk(s) skipped)"
                )
            } else {
                format!("disks within thresholds (lowest free {lowest})")
            }
        } else {
            format!(
                "{} local disk(s) low on space{}",
                findings.len(),
                if skipped_disks > 0 {
                    format!("; {skipped_disks} virtual/object-storage disk(s) skipped")
                } else {
                    String::new()
                }
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

fn disk_remediation() -> String {
    "ClickHouse requires free local disk headroom to merge parts and execute mutations; exhausting a disk blocks inserts and merges. Inspect largest tables in `system.parts`, drop expired partitions (`ALTER TABLE `db`.`table` DROP PARTITION ID '<id>';`), truncate oversized `system.*_log` tables (or configure TTL on log tables in `config.xml`), or move cold partitions to an object-storage tier.".to_string()
}

// ---- 9. MEMORY_PRESSURE -----------------------------------------------------

pub struct MemoryPressureRule;

const MEMORY_DOCS: &str = "https://clickhouse.com/docs/en/operations/settings/memory-overcommit";

impl HealthRule for MemoryPressureRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_MEMORY_PRESSURE,
            revision: 1,
            title: "Server memory pressure",
            i18n_key: "clickhouse.health.rules.memory_pressure",
            category: HealthCategory::Resources,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::ReadOnly,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_MEMORY,
            docs: MEMORY_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let mem = match &snapshots.memory {
            CollectorOutcome::Collected(mem) => mem,
            other => return skipped(meta, other),
        };

        let Some(limit_bytes) = mem.effective_limit_bytes() else {
            return evaluated(
                meta,
                format!(
                    "MemoryTracking is {} (OS/container memory ceiling not reported)",
                    fmt_bytes(mem.memory_tracking_bytes)
                ),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        };

        let tracked = mem.memory_tracking_bytes;
        let used_pct = ((u128::from(tracked) * 100) / u128::from(limit_bytes.max(1))) as u64;
        let mut findings = Vec::new();

        let severity = if used_pct >= thresholds.memory_usage_percent_critical {
            Some(Severity::Critical)
        } else if used_pct >= thresholds.memory_usage_percent_warning {
            Some(Severity::Warning)
        } else {
            None
        };

        if let Some(severity) = severity {
            findings.push(make_finding(
                meta,
                None,
                None,
                "MemoryTracking".to_string(),
                severity,
                format!(
                    "{}% of memory limit ({} tracked of {})",
                    used_pct,
                    fmt_bytes(tracked),
                    fmt_bytes(limit_bytes)
                ),
                format!(
                    "≥ {}% warns, ≥ {}% is critical",
                    thresholds.memory_usage_percent_warning,
                    thresholds.memory_usage_percent_critical
                ),
                Some(evidence(
                    &[
                        "tracked",
                        "merges & mutations",
                        "effective limit",
                        "used %",
                        "os available",
                    ],
                    vec![vec![
                        fmt_bytes(tracked),
                        fmt_bytes(mem.merges_mutations_memory_bytes),
                        fmt_bytes(limit_bytes),
                        format!("{used_pct}%"),
                        mem.os_memory_available_bytes
                            .map(fmt_bytes)
                            .unwrap_or_else(|| "unknown".to_string()),
                    ]],
                    thresholds.max_evidence_rows,
                )),
                mem.sql.clone(),
                "High `MemoryTracking` leaves thin headroom before queries fail with `MEMORY_LIMIT_EXCEEDED` (Code 241) or trigger the OS OOM killer. Check active queries in `system.processes`, in-memory primary keys (`SELECT sum(primary_key_bytes_in_memory_allocated) FROM system.parts`), dictionaries (`system.dictionaries`), and background merge memory (`MergesMutationsMemoryTracking`).".to_string(),
            ));
        }

        let summary = if findings.is_empty() {
            format!(
                "MemoryTracking at {used_pct}% ({} of {})",
                fmt_bytes(tracked),
                fmt_bytes(limit_bytes)
            )
        } else {
            format!(
                "MemoryTracking elevated at {used_pct}% ({} of {})",
                fmt_bytes(tracked),
                fmt_bytes(limit_bytes)
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

// ---- 10. SCHEMA_ANTIPATTERNS ------------------------------------------------

pub struct SchemaAntipatternsRule;

const SCHEMA_DOCS: &str = "https://clickhouse.com/docs/en/optimize/sparse-primary-indexes";

impl HealthRule for SchemaAntipatternsRule {
    fn metadata(&self) -> RuleMetadata {
        RuleMetadata {
            rule_id: RULE_SCHEMA_ANTIPATTERNS,
            revision: 1,
            title: "MergeTree schema anti-patterns",
            i18n_key: "clickhouse.health.rules.schema_antipatterns",
            category: HealthCategory::Schema,
            default_confidence: FindingConfidence::High,
            remediation_risk: RemediationRisk::High,
            applicable_engines: CLICKHOUSE_ENGINES,
            required_privileges: PRIV_SCHEMA,
            docs: SCHEMA_DOCS,
        }
    }

    fn evaluate(&self, snapshots: &HealthSnapshots, thresholds: &HealthThresholds) -> RuleResult {
        let meta = self.metadata();
        let schema = match &snapshots.schema {
            CollectorOutcome::Collected(schema) => schema,
            other => return skipped(meta, other),
        };
        if schema.tables.is_empty() {
            return evaluated(
                meta,
                "no user MergeTree tables found".to_string(),
                None,
                Vec::new(),
                thresholds.max_findings_per_rule,
            );
        }

        let mut findings = Vec::new();
        let mut flagged_tables: HashSet<(String, String)> = HashSet::new();

        // (a) Empty sorting_key (`ORDER BY tuple()`).
        for row in &schema.tables {
            let sk = row.sorting_key.trim();
            if sk.is_empty() || sk.eq_ignore_ascii_case("tuple()") {
                flagged_tables.insert((row.database.clone(), row.table.clone()));
                let table_ref = qualified_clickhouse_table(&row.database, &row.table);
                let severity = if row.total_rows >= thresholds.schema_unpartitioned_rows_warning {
                    Severity::Critical
                } else {
                    Severity::Warning
                };
                findings.push(make_finding(
                    meta,
                    None,
                    None,
                    format!("{table_ref} (sorting key)"),
                    severity,
                    format!(
                        "empty ORDER BY key ({} rows, {})",
                        fmt_count(row.total_rows),
                        fmt_bytes(row.total_bytes)
                    ),
                    "non-empty MergeTree ORDER BY key".to_string(),
                    Some(evidence(
                        &["database", "table", "engine", "sorting_key", "rows", "size"],
                        vec![vec![
                            row.database.clone(),
                            row.table.clone(),
                            row.engine.clone(),
                            if sk.is_empty() { "tuple()".to_string() } else { sk.to_string() },
                            fmt_count(row.total_rows),
                            fmt_bytes(row.total_bytes),
                        ]],
                        thresholds.max_evidence_rows,
                    )),
                    schema.tables_sql.clone(),
                    format!(
                        "{table_ref} has an empty `ORDER BY` sorting key (`tuple()`), so ClickHouse has no sparse primary index and must scan every granule on filtered queries. Recreate the table with an `ORDER BY (...)` matching your most selective filter columns (low-to-high cardinality, e.g. `(tenant_id, toDate(ts), ts)`), copy data with `INSERT INTO ... SELECT`, and swap via `EXCHANGE TABLES`."
                    ),
                ));
            }
        }

        // (b) Nullable columns in sorting key.
        let mut nullable_by_table: BTreeMap<(String, String), Vec<(String, String)>> =
            BTreeMap::new();
        for col in &schema.nullable_key_columns {
            nullable_by_table
                .entry((col.database.clone(), col.table.clone()))
                .or_default()
                .push((col.column.clone(), col.data_type.clone()));
        }
        for ((database, table), cols) in nullable_by_table {
            flagged_tables.insert((database.clone(), table.clone()));
            let table_ref = qualified_clickhouse_table(&database, &table);
            let col_names = cols
                .iter()
                .map(|(name, _)| quote_clickhouse_ident(name))
                .collect::<Vec<_>>()
                .join(", ");
            let ev_rows = cols
                .iter()
                .map(|(name, ty)| vec![database.clone(), table.clone(), name.clone(), ty.clone()])
                .collect();
            findings.push(make_finding(
                meta,
                Some(FindingConfidence::Medium),
                None,
                format!("{table_ref} (nullable key)"),
                Severity::Warning,
                format!("{} Nullable column(s) in sorting key ({col_names})", cols.len()),
                "non-Nullable columns in MergeTree ORDER BY key".to_string(),
                Some(evidence(
                    &["database", "table", "column", "type"],
                    ev_rows,
                    thresholds.max_evidence_rows,
                )),
                schema.columns_sql.clone(),
                format!(
                    "Nullable columns ({col_names}) in {table_ref}'s sorting key require `allow_nullable_key = 1`, store an extra null-mask stream, and weaken index conditioning. Prefer non-nullable types with explicit sentinel defaults (`DEFAULT ''` or `DEFAULT 0`) for `ORDER BY` key columns when designing new tables."
                ),
            ));
        }

        // (c) Large unpartitioned MergeTree tables (> schema_unpartitioned_rows_warning, default 10M rows).
        for row in &schema.tables {
            let pk = row.partition_key.trim();
            if (pk.is_empty() || pk.eq_ignore_ascii_case("tuple()"))
                && row.total_rows > thresholds.schema_unpartitioned_rows_warning
            {
                flagged_tables.insert((row.database.clone(), row.table.clone()));
                let table_ref = qualified_clickhouse_table(&row.database, &row.table);
                findings.push(make_finding(
                    meta,
                    Some(FindingConfidence::Medium),
                    None,
                    format!("{table_ref} (partitioning)"),
                    Severity::Warning,
                    format!(
                        "unpartitioned table with {} rows ({})",
                        fmt_count(row.total_rows),
                        fmt_bytes(row.total_bytes)
                    ),
                    format!(
                        "≤ {} rows without PARTITION BY",
                        fmt_count(thresholds.schema_unpartitioned_rows_warning)
                    ),
                    Some(evidence(
                        &["database", "table", "engine", "partition_key", "rows", "size"],
                        vec![vec![
                            row.database.clone(),
                            row.table.clone(),
                            row.engine.clone(),
                            "none".to_string(),
                            fmt_count(row.total_rows),
                            fmt_bytes(row.total_bytes),
                        ]],
                        thresholds.max_evidence_rows,
                    )),
                    schema.tables_sql.clone(),
                    format!(
                        "{table_ref} holds {} rows in a single partition, which forces merges across the entire dataset and prevents cheap retention drops (`DROP PARTITION`). For time-series or append-heavy tables, partition coarsely by month (`PARTITION BY toYYYYMM(timestamp)`), keeping total partitions in the tens or low hundreds.",
                        fmt_count(row.total_rows)
                    ),
                ));
            }
        }

        let summary = if findings.is_empty() {
            format!(
                "all {} MergeTree table(s) pass sorting-key and partitioning checks",
                fmt_count(schema.tables.len() as u64)
            )
        } else {
            format!(
                "{} schema anti-pattern(s) across {} of {} MergeTree table(s)",
                findings.len(),
                fmt_count(flagged_tables.len() as u64),
                fmt_count(schema.tables.len() as u64)
            )
        };
        evaluated(
            meta,
            summary,
            None,
            findings,
            thresholds.max_findings_per_rule,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::clickhouse_health::snapshots::{
        DiskRow, DiskSnapshot, MemorySnapshot, MergeSnapshot, MergeTaskRow, MutationRow,
        MutationSnapshot, NullableKeyColumnRow, PartsSummaryRow, QueryWorkload, ReplicaSnapshot,
        SchemaHealthSnapshot, SchemaTableRow, WorkloadFailureRow,
    };

    fn base_snapshots() -> HealthSnapshots {
        HealthSnapshots {
            parts: CollectorOutcome::Collected(PartsSummary {
                rows: vec![],
                sql: "/* sqlly:health */ SELECT … FROM system.parts".to_string(),
            }),
            merges: CollectorOutcome::Collected(MergeSnapshot {
                rows: vec![],
                sql: "/* sqlly:health */ SELECT … FROM system.merges".to_string(),
            }),
            mutations: CollectorOutcome::Collected(MutationSnapshot {
                rows: vec![],
                sql: "/* sqlly:health */ SELECT … FROM system.mutations".to_string(),
            }),
            replicas: CollectorOutcome::Collected(ReplicaSnapshot {
                rows: vec![],
                sql: "/* sqlly:health */ SELECT … FROM system.replicas".to_string(),
            }),
            disks: CollectorOutcome::Collected(DiskSnapshot {
                rows: vec![],
                sql: "/* sqlly:health */ SELECT … FROM system.disks".to_string(),
            }),
            workload: CollectorOutcome::Collected(QueryWorkload {
                window_hours: 24,
                top_by_read_bytes: vec![],
                top_by_duration: vec![],
                top_by_frequency: vec![],
                recent_failures: vec![],
                degraded: vec![],
                sql: vec![
                    "SELECT … ORDER BY total_read_bytes DESC".to_string(),
                    "SELECT … ExceptionWhileProcessing".to_string(),
                ],
            }),
            memory: CollectorOutcome::Collected(MemorySnapshot {
                memory_tracking_bytes: 1024 * 1024 * 512,
                merges_mutations_memory_bytes: 0,
                memory_resident_bytes: Some(1024 * 1024 * 600),
                os_memory_total_bytes: Some(1024 * 1024 * 1024 * 16),
                os_memory_available_bytes: Some(1024 * 1024 * 1024 * 12),
                cgroup_memory_total_bytes: Some(0),
                cgroup_memory_used_bytes: Some(0),
                max_server_memory_usage_bytes: None,
                sql: "/* sqlly:health */ SELECT … FROM system.metrics".to_string(),
            }),
            schema: CollectorOutcome::Collected(SchemaHealthSnapshot {
                tables: vec![],
                nullable_key_columns: vec![],
                tables_sql: "/* sqlly:health */ SELECT … FROM system.tables".to_string(),
                columns_sql: "/* sqlly:health */ SELECT … FROM system.columns".to_string(),
            }),
        }
    }

    fn parts_row(part_count: u64, min_rows: u64) -> PartsSummaryRow {
        PartsSummaryRow {
            database: "db".to_string(),
            table: "events".to_string(),
            partition: "tuple()".to_string(),
            partition_id: "all".to_string(),
            part_count,
            row_count: part_count * 5_000,
            compressed_bytes: 4_096,
            uncompressed_bytes: 16_384,
            oldest_part_age_seconds: Some(600),
            youngest_part_age_seconds: Some(30),
            min_part_rows: min_rows,
            max_part_rows: 10_000,
        }
    }

    #[test]
    fn all_ten_rules_have_complete_metadata() {
        let rules = all_rules();
        assert_eq!(rules.len(), 10);
        let mut ids = HashSet::new();
        for rule in rules {
            let meta = rule.metadata();
            assert!(
                ids.insert(meta.rule_id),
                "duplicate rule id {}",
                meta.rule_id
            );
            assert!(meta.revision >= 1);
            assert!(!meta.title.is_empty());
            assert!(meta.i18n_key.starts_with("clickhouse.health.rules."));
            assert!(!meta.applicable_engines.is_empty());
            assert!(!meta.required_privileges.is_empty());
            assert!(meta.docs.starts_with("https://clickhouse.com/"));
        }
    }

    #[test]
    fn too_many_parts_uses_250_critical_partition_id_backticks_and_accurate_warned_count() {
        let thresholds = HealthThresholds::default();
        assert_eq!(thresholds.parts_warning_per_partition, 100);
        assert_eq!(thresholds.parts_critical_per_partition, 250);

        let mut snaps = base_snapshots();
        snaps.parts = CollectorOutcome::Collected(PartsSummary {
            rows: vec![parts_row(150, 1)],
            sql: "/* sqlly:health */ SELECT … FROM system.parts".to_string(),
        });
        let result = TOO_MANY_PARTS.evaluate(&snaps, &thresholds);
        assert_eq!(result.status, CheckStatus::Warning);
        // Only 1 partition was scanned, so `warned` must be 1 (not 2) even when tiny_part_skew triggers!
        assert!(
            result
                .summary
                .contains("0 critical, 1 warned of 1 partitions scanned"),
            "{}",
            result.summary
        );
        let part_finding = &result.findings[0];
        assert_eq!(part_finding.target, "`db`.`events`[all]");
        assert!(
            part_finding.remediation.contains("PARTITION ID 'all'"),
            "{}",
            part_finding.remediation
        );
        assert!(
            !part_finding.remediation.contains("PARTITION 'tuple()'"),
            "{}",
            part_finding.remediation
        );
        assert!(
            part_finding.remediation.contains("amplification"),
            "{}",
            part_finding.remediation
        );

        // Critical at 250 parts/partition (below the pre-23.6 parts_to_throw_insert of 300).
        snaps.parts = CollectorOutcome::Collected(PartsSummary {
            rows: vec![parts_row(250, 100)],
            sql: "SELECT 1".to_string(),
        });
        let crit = TOO_MANY_PARTS.evaluate(&snaps, &thresholds);
        assert_eq!(crit.status, CheckStatus::Critical);

        // Table-level active parts check (>= 1000 across 20 healthy 50-part partitions).
        let many_partitions: Vec<PartsSummaryRow> = (0..20)
            .map(|i| {
                let mut r = parts_row(50, 100);
                r.partition = format!("2025{i:02}");
                r.partition_id = format!("2025{i:02}");
                r
            })
            .collect();
        snaps.parts = CollectorOutcome::Collected(PartsSummary {
            rows: many_partitions,
            sql: "SELECT 1".to_string(),
        });
        let table_warn = TOO_MANY_PARTS.evaluate(&snaps, &thresholds);
        assert_eq!(table_warn.status, CheckStatus::Warning);
        assert!(
            table_warn
                .findings
                .iter()
                .any(|f| f.measured.contains("1,000 total active parts")),
            "{:?}",
            table_warn.findings
        );
    }

    #[test]
    fn tiny_insert_batches_and_merge_pressure_trigger() {
        let thresholds = HealthThresholds::default();
        let mut snaps = base_snapshots();
        let mut sliver = parts_row(30, 1);
        sliver.row_count = 60; // avg 2 rows/part!
        snaps.parts = CollectorOutcome::Collected(PartsSummary {
            rows: vec![sliver],
            sql: "SELECT 1".to_string(),
        });
        let tiny = TINY_INSERT_BATCHES.evaluate(&snaps, &thresholds);
        assert_eq!(tiny.status, CheckStatus::Warning);
        assert!(tiny.findings[0].remediation.contains("async_insert = 1"));

        snaps.merges = CollectorOutcome::Collected(MergeSnapshot {
            rows: vec![MergeTaskRow {
                database: "db".into(),
                table: "events".into(),
                is_mutation: false,
                num_parts: 8,
                elapsed_seconds: 1_900.0,
                progress: 0.42,
                total_size_bytes: 1024 * 1024 * 1024,
            }],
            sql: "SELECT 1".to_string(),
        });
        let merges = MERGE_PRESSURE.evaluate(&snaps, &thresholds);
        assert_eq!(merges.status, CheckStatus::Critical);
        assert_eq!(merges.findings[0].target, "`db`.`events`");
    }

    #[test]
    fn stuck_mutations_counts_stuck_age_in_stale_summary() {
        let thresholds = HealthThresholds::default();
        let mut snaps = base_snapshots();
        snaps.mutations = CollectorOutcome::Collected(MutationSnapshot {
            rows: vec![MutationRow {
                database: "db".into(),
                table: "events".into(),
                mutation_id: "mutation_9.txt".into(),
                command: "UPDATE x = 1 WHERE 1".into(),
                is_done: false,
                parts_to_do: 4,
                latest_fail_reason: String::new(),
                age_seconds: Some(90_000), // >= 86,400 critical!
            }],
            sql: "SELECT 1".to_string(),
        });
        let res = STUCK_MUTATIONS.evaluate(&snaps, &thresholds);
        assert_eq!(res.status, CheckStatus::Critical);
        assert_eq!(
            res.summary, "0 failed, 1 stale of 1 pending mutations",
            "must never emit '0 failed, 0 stale of 1 pending'"
        );
    }

    #[test]
    fn expensive_queries_deduplicates_by_hash_and_surfaces_degraded() {
        let thresholds = HealthThresholds::default();
        let mut snaps = base_snapshots();
        let heavy = WorkloadQueryRow {
            query_hash: "hash-abc".into(),
            query_text: "SELECT * FROM big_events".into(),
            executions: thresholds.expensive_executions * 2,
            total_read_bytes: thresholds.expensive_read_bytes * 12,
            avg_read_bytes: 1024,
            total_duration_ms: 999_999,
            avg_duration_ms: thresholds.expensive_duration_ms * 2,
            last_seen: "2026-12-14 10:00:00".into(),
        };
        snaps.workload = CollectorOutcome::Collected(QueryWorkload {
            window_hours: 24,
            top_by_read_bytes: vec![heavy.clone()],
            top_by_duration: vec![heavy.clone()],
            top_by_frequency: vec![heavy],
            recent_failures: vec![WorkloadFailureRow {
                failed_at: "2026-12-14 10:01:00".into(),
                query_text: "INSERT INTO events VALUES (1)".into(),
                exception_code: 252,
                exception: "Too many parts (300)".into(),
                user_name: "ingest".into(),
                duration_ms: 5,
            }],
            degraded: vec!["top queries by duration: timeout".into()],
            sql: vec![
                "SELECT … ORDER BY total_read_bytes DESC".into(),
                "SELECT … ExceptionWhileProcessing".into(),
            ],
        });

        let exp = EXPENSIVE_QUERIES.evaluate(&snaps, &thresholds);
        assert_eq!(exp.status, CheckStatus::Critical);
        assert_eq!(
            exp.findings.len(),
            1,
            "same normalized_query_hash across 3 lists must deduplicate to 1 finding"
        );
        assert!(
            exp.findings[0]
                .target
                .contains("read bytes, duration, frequency")
        );
        assert!(exp.reason.as_deref().unwrap().contains("duration: timeout"));
        assert!(exp.summary.contains("partial"));

        let fail = RECENT_QUERY_FAILURES.evaluate(&snaps, &thresholds);
        assert_eq!(fail.status, CheckStatus::Critical);
        assert_eq!(fail.findings[0].target, "Code 252 (TOO_MANY_PARTS)");
    }

    #[test]
    fn low_disk_space_skips_s3_and_never_overflows_u64() {
        let thresholds = HealthThresholds::default();
        let mut snaps = base_snapshots();
        snaps.disks = CollectorOutcome::Collected(DiskSnapshot {
            rows: vec![
                DiskRow {
                    name: "s3_main".into(),
                    path: "/var/lib/clickhouse/disks/s3/".into(),
                    free_bytes: u64::MAX,
                    total_bytes: u64::MAX,
                    disk_type: "s3".into(),
                },
                DiskRow {
                    name: "huge_local".into(),
                    path: "/mnt/nvme".into(),
                    // Values that would saturate `free_bytes.saturating_mul(100)` if computed in u64!
                    free_bytes: 400_000_000_000_000_000,
                    total_bytes: 1_000_000_000_000_000_000,
                    disk_type: "local".into(),
                },
            ],
            sql: "SELECT 1".to_string(),
        });
        let res = LOW_DISK_SPACE.evaluate(&snaps, &thresholds);
        assert_eq!(res.status, CheckStatus::Ok, "{res:?}");
        assert!(res.summary.contains("lowest free 40%"), "{}", res.summary);
        assert!(
            res.summary
                .contains("1 virtual/object-storage disk(s) skipped")
        );
    }

    #[test]
    fn memory_pressure_and_schema_antipatterns_trigger() {
        let thresholds = HealthThresholds::default();
        let mut snaps = base_snapshots();
        snaps.memory = CollectorOutcome::Collected(MemorySnapshot {
            memory_tracking_bytes: 15 * 1024 * 1024 * 1024,
            merges_mutations_memory_bytes: 1024 * 1024 * 1024,
            memory_resident_bytes: None,
            os_memory_total_bytes: Some(16 * 1024 * 1024 * 1024),
            os_memory_available_bytes: Some(1024 * 1024 * 1024),
            cgroup_memory_total_bytes: Some(0),
            cgroup_memory_used_bytes: Some(0),
            max_server_memory_usage_bytes: None,
            sql: "SELECT 1".to_string(),
        });
        let mem = MEMORY_PRESSURE.evaluate(&snaps, &thresholds);
        assert_eq!(mem.status, CheckStatus::Critical);
        assert!(mem.findings[0].measured.contains("93%"));

        snaps.schema = CollectorOutcome::Collected(SchemaHealthSnapshot {
            tables: vec![SchemaTableRow {
                database: "analytics".into(),
                table: "raw_logs".into(),
                engine: "MergeTree".into(),
                sorting_key: String::new(),
                primary_key: String::new(),
                partition_key: String::new(),
                total_rows: 25_000_000,
                total_bytes: 2 * 1024 * 1024 * 1024,
            }],
            nullable_key_columns: vec![NullableKeyColumnRow {
                database: "analytics".into(),
                table: "raw_logs".into(),
                column: "tenant_id".into(),
                data_type: "Nullable(String)".into(),
            }],
            tables_sql: "SELECT 1".into(),
            columns_sql: "SELECT 1".into(),
        });
        let schema_res = SCHEMA_ANTIPATTERNS.evaluate(&snaps, &thresholds);
        assert_eq!(schema_res.status, CheckStatus::Critical);
        assert_eq!(schema_res.findings.len(), 3);
    }
}

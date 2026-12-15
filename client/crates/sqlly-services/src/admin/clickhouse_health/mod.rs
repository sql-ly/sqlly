//! ClickHouse Health Doctor — read-only snapshots of parts, merges,
//! mutations, replicas, disks, memory, MergeTree schema hygiene, and the
//! recent query workload, plus pure rules that turn them into findings with
//! remediation guidance and portable report envelopes.

pub mod envelope;
pub mod rules;
pub mod snapshots;
pub mod stats;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, StudioError};

use crate::query::{QueryEvent, QueryExecutor};

pub use envelope::{
    FindingDelta, HealthReportDiff, REPORT_SCHEMA_VERSION, RedactOptions, ReportEnvelope,
    ReportScope, compare_reports, redact_sql_literals_in_text,
};
pub use rules::{
    EXPENSIVE_QUERIES, ExpensiveQueriesRule, HealthRule, LOW_DISK_SPACE, LowDiskSpaceRule,
    MEMORY_PRESSURE, MERGE_PRESSURE, MemoryPressureRule, MergePressureRule, RECENT_QUERY_FAILURES,
    REPLICATION_HEALTH, RULE_EXPENSIVE_QUERIES, RULE_LOW_DISK_SPACE, RULE_MEMORY_PRESSURE,
    RULE_MERGE_PRESSURE, RULE_RECENT_QUERY_FAILURES, RULE_REPLICATION_HEALTH,
    RULE_SCHEMA_ANTIPATTERNS, RULE_STUCK_MUTATIONS, RULE_TINY_INSERT_BATCHES, RULE_TOO_MANY_PARTS,
    RecentQueryFailuresRule, ReplicationHealthRule, SCHEMA_ANTIPATTERNS, STUCK_MUTATIONS,
    SchemaAntipatternsRule, StuckMutationsRule, TINY_INSERT_BATCHES, TOO_MANY_PARTS,
    TinyInsertBatchesRule, TooManyPartsRule, all_rules,
};
pub use snapshots::{
    CollectorOutcome, DiskRow, DiskSnapshot, HealthSnapshots, MemorySnapshot, MergeSnapshot,
    MergeTaskRow, MutationRow, MutationSnapshot, NullableKeyColumnRow, PartsSummary,
    PartsSummaryRow, QueryWorkload, ReplicaRow, ReplicaSnapshot, ScanBudgets, SchemaHealthSnapshot,
    SchemaTableRow, SnapshotScope, VIRTUAL_DISK_SPACE_SENTINEL, WorkloadFailureRow,
    WorkloadQueryRow, WorkloadRank, collect_disks, collect_disks_scoped, collect_memory,
    collect_merges, collect_merges_scoped, collect_mutations, collect_mutations_scoped,
    collect_parts, collect_parts_scoped, collect_replicas, collect_replicas_scoped,
    collect_schema_scoped, collect_snapshots, collect_snapshots_scoped, collect_workload,
    collect_workload_scoped, disks_sql, disks_sql_scoped, memory_sql, merges_sql,
    merges_sql_scoped, mutations_sql, mutations_sql_scoped, parts_summary_sql,
    parts_summary_sql_scoped, replicas_sql, replicas_sql_scoped, schema_nullable_keys_sql_scoped,
    schema_tables_sql_scoped, system_table_source, workload_failures_sql,
    workload_failures_sql_scoped, workload_top_sql, workload_top_sql_scoped,
};
pub use stats::{
    QueryStats, QueryStatsOptions, QueryStatsOutcome, StatsLogTable, query_runtime_stats,
    query_runtime_stats_with, query_runtime_stats_with_retry, stats_lookup_sql,
};

/// Marker comment on every health query. The workload collectors exclude
/// this exact comment so the doctor never measures its own reads while still
/// measuring user queries that inspect `system.query_log`.
pub const HEALTH_MARKER: &str = "/* sqlly:health */";

/// `LIKE` pattern matching [`HEALTH_MARKER`] in `system.query_log.query`.
pub const HEALTH_MARKER_LIKE: &str = "%/* sqlly:health */%";

/// Safe query-budget settings appended by [`ExecutorHealthRunner`] so Health
/// Doctor queries never wedge or pollute `system.query_log`.
pub const HEALTH_QUERY_SETTINGS_SUFFIX: &str = " SETTINGS max_execution_time = 10, log_queries = 0";

/// A query failure a collector or stats lookup can treat by class, rather
/// than failing everything around it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum HealthQueryError {
    #[error("not supported: {reason}")]
    Unsupported { reason: String },
    #[error("permission denied: {reason}")]
    PermissionDenied { reason: String },
    #[error("query failed: {reason}")]
    Failed { reason: String },
}

/// The one seam a host needs to provide: run one read-only statement, return
/// its rows.
#[async_trait::async_trait]
pub trait HealthQueryRunner: Send + Sync {
    async fn query(&self, sql: &str) -> Result<Vec<Vec<CellValue>>, HealthQueryError>;
}

/// Built-in [`HealthQueryRunner`] adapter over SQLLY's [`QueryExecutor`] port.
///
/// Enforces read-only safety classification, appends
/// `SETTINGS max_execution_time = 10, log_queries = 0` so health queries never
/// hang or pollute `system.query_log`, and transparently retries without
/// `SETTINGS` if a locked-down ClickHouse profile (`readonly = 1`) forbids
/// setting overrides.
pub struct ExecutorHealthRunner<'a> {
    pub queries: &'a dyn QueryExecutor,
    pub profile: &'a ConnectionProfile,
    settings_blocked: AtomicBool,
}

impl<'a> ExecutorHealthRunner<'a> {
    pub fn new(queries: &'a dyn QueryExecutor, profile: &'a ConnectionProfile) -> Self {
        Self {
            queries,
            profile,
            settings_blocked: AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl HealthQueryRunner for ExecutorHealthRunner<'_> {
    async fn query(&self, sql: &str) -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
        execute_health_sql_with_budget(
            self.queries,
            self.profile,
            sql,
            Some(&self.settings_blocked),
        )
        .await
    }
}

#[async_trait::async_trait]
impl<'a> HealthQueryRunner for (&'a dyn QueryExecutor, &'a ConnectionProfile) {
    async fn query(&self, sql: &str) -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
        execute_health_sql_with_budget(self.0, self.1, sql, None).await
    }
}

/// Append safe ClickHouse query budgets unless the SQL already specifies a
/// trailing `SETTINGS` clause.
pub fn with_health_query_settings(sql: &str) -> String {
    let trimmed = sql.trim().trim_end_matches(';').trim_end();
    if trimmed.to_ascii_uppercase().contains(" SETTINGS ") {
        trimmed.to_string()
    } else {
        format!("{trimmed}{HEALTH_QUERY_SETTINGS_SUFFIX}")
    }
}

/// True when a ClickHouse error indicates a `readonly = 1` profile rejected
/// inline `SETTINGS` changes (Code 164 `READONLY` or `Cannot modify ... setting`).
pub fn is_readonly_settings_rejection(message: &str) -> bool {
    if parse_error_code(message) == Some(164) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    (lower.contains("readonly") || lower.contains("read-only"))
        && (lower.contains("setting") || lower.contains("cannot modify"))
}

async fn run_executor_select(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
) -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
    let verdict =
        sqlly_intel::query::safety::classify_select_only_for(DatabaseType::ClickHouse, sql);
    if !verdict.select_only {
        return Err(HealthQueryError::Failed {
            reason: verdict
                .reason
                .unwrap_or_else(|| "health query must be read-only".to_string()),
        });
    }
    let effective =
        sqlly_intel::query::safety::apply_connection_policy_for(profile, sql).map_err(|err| {
            HealthQueryError::Failed {
                reason: err.to_string(),
            }
        })?;
    let handle = queries
        .execute_full_values(profile, None, &effective, 64)
        .await
        .map_err(|err| match err {
            StudioError::QueryExecution(text) | StudioError::Authentication(text) => {
                classify_health_error(&text)
            }
            other => classify_health_error(&other.to_string()),
        })?;
    let mut events = handle.events;
    let mut collected = Vec::new();
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::Rows { index: 0, rows } => collected.extend(rows),
            QueryEvent::Error { message } => return Err(classify_health_error(&message)),
            QueryEvent::Cancelled => {
                return Err(HealthQueryError::Failed {
                    reason: "query cancelled".to_string(),
                });
            }
            QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }
    Ok(collected)
}

async fn execute_health_sql_with_budget(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
    settings_blocked_cache: Option<&AtomicBool>,
) -> Result<Vec<Vec<CellValue>>, HealthQueryError> {
    let blocked = settings_blocked_cache.is_some_and(|flag| flag.load(Ordering::Relaxed));
    if blocked {
        return run_executor_select(queries, profile, sql).await;
    }

    let budgeted = with_health_query_settings(sql);
    match run_executor_select(queries, profile, &budgeted).await {
        Ok(rows) => Ok(rows),
        Err(err) => {
            let raw_reason = match &err {
                HealthQueryError::Unsupported { reason }
                | HealthQueryError::PermissionDenied { reason }
                | HealthQueryError::Failed { reason } => reason.as_str(),
            };
            if budgeted != sql && is_readonly_settings_rejection(raw_reason) {
                if let Some(flag) = settings_blocked_cache {
                    flag.store(true, Ordering::Relaxed);
                }
                return run_executor_select(queries, profile, sql).await;
            }
            Err(err)
        }
    }
}

/// Convenience entry point for GPUI / CLI: run a full ClickHouse health scan
/// over SQLLY's [`QueryExecutor`] port.
pub async fn scan_with_executor(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    config: &HealthScanConfig,
) -> HealthReport {
    let runner = ExecutorHealthRunner::new(queries, profile);
    scan(&runner, config).await
}

/// Convenience entry point for GPUI / CLI: look up per-query runtime stats in
/// `system.query_log` (with `system.user_query_log` fallback and bounded retry)
/// over SQLLY's [`QueryExecutor`] port.
pub async fn query_runtime_stats_with_executor(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    query_id: &str,
) -> QueryStatsOutcome {
    let runner = ExecutorHealthRunner::new(queries, profile);
    query_runtime_stats(&runner, query_id).await
}

/// Explicit-options variant of [`query_runtime_stats_with_executor`].
pub async fn query_runtime_stats_with_executor_options(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    query_id: &str,
    options: &QueryStatsOptions,
) -> QueryStatsOutcome {
    let runner = ExecutorHealthRunner::new(queries, profile);
    query_runtime_stats_with_retry(&runner, query_id, options).await
}

/// Severity of a finding or a whole report.
///
/// Ordered `Unknown < Healthy < Warning < Critical`: when at least one check
/// succeeded (`Healthy`), `Unknown.worst(Healthy)` promotes to `Healthy`, while
/// a completely uninspected server (0 checks succeeded) stays `Unknown` instead
/// of falsely claiming `Healthy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Severity {
    Unknown,
    Healthy,
    Warning,
    Critical,
}

impl Severity {
    /// The worse of two severities.
    pub fn worst(self, other: Severity) -> Severity {
        if other > self { other } else { self }
    }
}

/// Status of one rule's check against the snapshots (or overall report status).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckStatus {
    /// The rule had data and everything was within thresholds.
    Ok,
    /// The rule had data and something deserves attention.
    Warning,
    /// The rule had data and something needs action.
    Critical,
    /// The server cannot answer this check (missing table / version skew).
    Unsupported,
    /// The connected user may not read what this check needs.
    PermissionDenied,
    /// The check did not run (e.g. cancelled).
    Skipped,
    /// Check failed unexpectedly, or 0 checks succeeded across the report.
    Unknown,
}

/// Confidence level of a health rule's diagnosis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub enum FindingConfidence {
    Low,
    Medium,
    #[default]
    High,
}

/// Domain category of a ClickHouse health rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum HealthCategory {
    #[default]
    Storage,
    MergesAndMutations,
    Workload,
    Replication,
    Resources,
    Schema,
}

/// Operational risk of executing a rule's suggested remediation SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Default)]
pub enum RemediationRisk {
    #[default]
    ReadOnly,
    Low,
    Moderate,
    High,
}

/// Static contract metadata for a [`HealthRule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuleMetadata {
    pub rule_id: &'static str,
    pub revision: u32,
    pub title: &'static str,
    pub i18n_key: &'static str,
    pub category: HealthCategory,
    pub default_confidence: FindingConfidence,
    pub remediation_risk: RemediationRisk,
    pub applicable_engines: &'static [&'static str],
    pub required_privileges: &'static [&'static str],
    pub docs: &'static str,
}

/// A small bounded evidence table attached to a finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceTable {
    pub columns: Vec<String>,
    /// At most `HealthThresholds::max_evidence_rows` rows.
    pub rows: Vec<Vec<String>>,
}

/// One actionable finding: what was measured, against which threshold, with
/// bounded evidence, rule contract metadata, the exact SQL behind it, and
/// remediation guidance that explains trade-offs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthFinding {
    pub rule_id: String,
    #[serde(default = "default_revision")]
    pub revision: u32,
    #[serde(default)]
    pub category: HealthCategory,
    #[serde(default)]
    pub confidence: FindingConfidence,
    #[serde(default)]
    pub remediation_risk: RemediationRisk,
    #[serde(default)]
    pub i18n_key: String,
    #[serde(default)]
    pub applicable_engines: Vec<String>,
    #[serde(default)]
    pub required_privileges: Vec<String>,
    pub target: String,
    pub severity: Severity,
    pub measured: String,
    pub threshold: String,
    pub evidence: Option<EvidenceTable>,
    pub sql: String,
    pub remediation: String,
    pub docs: String,
}

fn default_revision() -> u32 {
    1
}

/// The outcome of one rule: metadata, status, summary sentence, optional
/// degradation/skip reason, and its findings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleResult {
    pub rule_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub category: HealthCategory,
    #[serde(default = "default_revision")]
    pub revision: u32,
    #[serde(default)]
    pub i18n_key: String,
    pub status: CheckStatus,
    pub severity: Severity,
    pub summary: String,
    pub reason: Option<String>,
    pub findings: Vec<HealthFinding>,
}

/// The window a scan covered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanWindow {
    pub workload_hours: u32,
    pub rows_per_collector: usize,
}

/// Everything one health scan produced.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthReport {
    pub window: ScanWindow,
    /// One entry per rule, in stable rule order.
    pub checks: Vec<RuleResult>,
    /// Every Warning/Critical finding across checks, flattened in check order.
    pub findings: Vec<HealthFinding>,
}

impl HealthReport {
    /// Count of checks that actually inspected server state (`Ok`, `Warning`, `Critical`).
    pub fn inspected_check_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| {
                matches!(
                    c.status,
                    CheckStatus::Ok | CheckStatus::Warning | CheckStatus::Critical
                )
            })
            .count()
    }

    /// Worst severity across checks, or [`Severity::Unknown`] when 0 checks
    /// succeeded (`Ok`/`Warning`/`Critical`).
    pub fn overall_severity(&self) -> Severity {
        if self.inspected_check_count() == 0 {
            return Severity::Unknown;
        }
        self.checks.iter().fold(Severity::Unknown, |worst, check| {
            worst.worst(check.severity)
        })
    }

    /// Overall check status of the report (`Unknown` when 0 checks succeeded).
    pub fn overall_status(&self) -> CheckStatus {
        match self.overall_severity() {
            Severity::Critical => CheckStatus::Critical,
            Severity::Warning => CheckStatus::Warning,
            Severity::Healthy => CheckStatus::Ok,
            Severity::Unknown => CheckStatus::Unknown,
        }
    }

    /// Checks that could not run (`Unsupported`, `PermissionDenied`, `Skipped`, `Unknown`).
    pub fn skipped_checks(&self) -> Vec<&RuleResult> {
        self.checks
            .iter()
            .filter(|check| {
                matches!(
                    check.status,
                    CheckStatus::Unsupported
                        | CheckStatus::PermissionDenied
                        | CheckStatus::Skipped
                        | CheckStatus::Unknown
                )
            })
            .collect()
    }
}

/// Rule thresholds; every field has a sane default and the UI may tune any
/// of them per connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthThresholds {
    /// Active parts per partition where a check starts complaining (`100`).
    pub parts_warning_per_partition: u64,
    /// Active parts per partition where a check is critical (`250`, below the
    /// pre-23.6 `parts_to_throw_insert` of 300; 23.6+ slows inserts at 1,000 and
    /// rejects them at 3,000, so 250 is a deliberate early warning there).
    pub parts_critical_per_partition: u64,
    /// Total active parts across a whole table where a check warns (`1,000`).
    pub parts_warning_per_table: u64,
    /// Total active parts across a whole table where a check is critical (`3,000`).
    pub parts_critical_per_table: u64,
    /// Smallest part row count that flags tiny-part skew (`1`).
    pub tiny_part_rows: u64,
    /// Minimum active parts in a partition before `TINY_INSERT_BATCHES` evaluates (`20`).
    pub tiny_batch_min_parts: u64,
    /// Average rows/part below which `TINY_INSERT_BATCHES` warns (`1,000`).
    pub tiny_batch_avg_rows_warning: u64,
    /// Active merge elapsed seconds where `MERGE_PRESSURE` warns (`300`).
    pub merge_long_running_warning_seconds: u64,
    /// Active merge elapsed seconds where `MERGE_PRESSURE` is critical (`1,800`).
    pub merge_long_running_critical_seconds: u64,
    /// Concurrent active merges where `MERGE_PRESSURE` warns (`12`).
    pub merge_backlog_warning: u64,
    /// Concurrent active merges where `MERGE_PRESSURE` is critical (`32`).
    pub merge_backlog_critical: u64,
    /// Pending mutation age where a check warns (`3,600`).
    pub mutation_stale_seconds: i64,
    /// Pending mutation age where a check is critical (`86,400`).
    pub mutation_stuck_seconds: i64,
    /// Workload total read bytes over the window that warns (`10 GiB`; 10× critical).
    pub expensive_read_bytes: u64,
    /// Workload average duration ms that warns (`30,000`; 5× critical).
    pub expensive_duration_ms: u64,
    /// Workload execution count over the window that warns (`10,000`; 10× critical).
    pub expensive_executions: u64,
    /// Repeated exception count per code over the window that warns (`5`).
    pub recent_failures_warning: u64,
    /// Repeated exception count per code over the window that is critical (`25`).
    pub recent_failures_critical: u64,
    /// Replica queue depth where a check warns (`10`).
    pub replica_queue_warning: u64,
    /// Replica queue depth where a check is critical (`100`).
    pub replica_queue_critical: u64,
    /// Replica `absolute_delay` seconds where a check warns (`120`).
    pub replica_delay_warning_seconds: u64,
    /// Replica `absolute_delay` seconds where a check is critical (`600`).
    pub replica_delay_critical_seconds: u64,
    /// Local disk free-space percent where a check warns (`20`).
    pub disk_free_percent_warning: u64,
    /// Local disk free-space percent where a check is critical (`10`).
    pub disk_free_percent_critical: u64,
    /// Local disk absolute free-bytes floor (`10 GiB`).
    pub disk_free_bytes_critical: u64,
    /// `MemoryTracking` % of limit where `MEMORY_PRESSURE` warns (`80`).
    pub memory_usage_percent_warning: u64,
    /// `MemoryTracking` % of limit where `MEMORY_PRESSURE` is critical (`90`).
    pub memory_usage_percent_critical: u64,
    /// Row count above which an unpartitioned MergeTree table warns (`10,000,000`).
    pub schema_unpartitioned_rows_warning: u64,
    /// Cap on findings one rule may emit (worst-first, deterministic).
    pub max_findings_per_rule: usize,
    /// Cap on evidence rows per finding.
    pub max_evidence_rows: usize,
}

impl Default for HealthThresholds {
    fn default() -> Self {
        Self {
            parts_warning_per_partition: 100,
            parts_critical_per_partition: 250,
            parts_warning_per_table: 1_000,
            parts_critical_per_table: 3_000,
            tiny_part_rows: 1,
            tiny_batch_min_parts: 20,
            tiny_batch_avg_rows_warning: 1_000,
            merge_long_running_warning_seconds: 300,
            merge_long_running_critical_seconds: 1_800,
            merge_backlog_warning: 12,
            merge_backlog_critical: 32,
            mutation_stale_seconds: 3_600,
            mutation_stuck_seconds: 86_400,
            expensive_read_bytes: 10 * 1024 * 1024 * 1024,
            expensive_duration_ms: 30_000,
            expensive_executions: 10_000,
            recent_failures_warning: 5,
            recent_failures_critical: 25,
            replica_queue_warning: 10,
            replica_queue_critical: 100,
            replica_delay_warning_seconds: 120,
            replica_delay_critical_seconds: 600,
            disk_free_percent_warning: 20,
            disk_free_percent_critical: 10,
            disk_free_bytes_critical: 10 * 1024 * 1024 * 1024,
            memory_usage_percent_warning: 80,
            memory_usage_percent_critical: 90,
            schema_unpartitioned_rows_warning: 10_000_000,
            max_findings_per_rule: 10,
            max_evidence_rows: 5,
        }
    }
}

/// Everything a scan needs: thresholds, collector budgets, optional
/// database/cluster scoping, and an optional cancellation flag checked between
/// collectors.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthScanConfig {
    pub thresholds: HealthThresholds,
    pub budgets: ScanBudgets,
    /// Restrict table-scoped collectors (`parts`, `merges`, `mutations`,
    /// `replicas`, `schema`, `workload`) to a single database when `Some`.
    pub database: Option<String>,
    /// Opt-in ClickHouse cluster name for `clusterAllReplicas('<cluster>', ...)`;
    /// local node when `None`.
    pub cluster: Option<String>,
    /// Optional cancellation flag checked between collectors so GPUI can abort
    /// an in-flight scan cleanly.
    #[serde(skip)]
    pub cancel: Option<Arc<AtomicBool>>,
}

impl PartialEq for HealthScanConfig {
    fn eq(&self, other: &Self) -> bool {
        self.thresholds == other.thresholds
            && self.budgets == other.budgets
            && self.database == other.database
            && self.cluster == other.cluster
            && match (&self.cancel, &other.cancel) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for HealthScanConfig {}

impl HealthScanConfig {
    pub fn snapshot_scope(&self) -> SnapshotScope {
        SnapshotScope {
            database: self.database.clone(),
            cluster: self.cluster.clone(),
        }
    }
}

/// Format a ClickHouse string literal safely (`\` and `'` escaped).
pub fn sql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
}

/// Backtick-quote a single ClickHouse identifier (`\` and `` ` `` escaped).
pub fn quote_clickhouse_ident(ident: &str) -> String {
    DatabaseType::ClickHouse.quote_identifier(ident)
}

/// Backtick-quote a qualified `` `database`.`table` `` reference.
pub fn qualified_clickhouse_table(database: &str, table: &str) -> String {
    if database.trim().is_empty() {
        quote_clickhouse_ident(table)
    } else {
        format!(
            "{}.{}",
            quote_clickhouse_ident(database),
            quote_clickhouse_ident(table)
        )
    }
}

/// Classify a server error message into the typed health outcomes:
/// - Missing tables/databases/functions/columns (`60`, `81`, `46`, `10`, `16`) -> `Unsupported`
/// - `Code: 47` (`UNKNOWN_IDENTIFIER` — SQL bug in a query!) -> `Failed` (NEVER `Unsupported`!)
/// - Privilege/authentication failures (`497`, `516`) -> `PermissionDenied`
/// - Everything else -> `Failed`.
pub fn classify_health_error(message: &str) -> HealthQueryError {
    if let Some(code) = parse_error_code(message) {
        match code {
            // UNKNOWN_IDENTIFIER (47) is a query/alias/column-reference bug,
            // never a benign missing-table capability gap!
            47 => {
                return HealthQueryError::Failed {
                    reason: message.trim().to_string(),
                };
            }
            // UNKNOWN_TABLE (60), UNKNOWN_DATABASE (81), UNKNOWN_FUNCTION (46),
            // NO_SUCH_COLUMN_IN_TABLE (10 / 16): missing table or version skew.
            60 | 81 | 46 | 10 | 16 => {
                return HealthQueryError::Unsupported {
                    reason: message.trim().to_string(),
                };
            }
            // ACCESS_DENIED (497), AUTHENTICATION_FAILED (516).
            497 | 516 => {
                return HealthQueryError::PermissionDenied {
                    reason: message.trim().to_string(),
                };
            }
            _ => {}
        }
    }
    let lowered = message.to_ascii_lowercase();
    if lowered.contains("unknown_identifier") {
        return HealthQueryError::Failed {
            reason: message.trim().to_string(),
        };
    }
    if lowered.contains("unknown_table")
        || lowered.contains("unknown_database")
        || lowered.contains("no_such_column_in_table")
        || lowered.contains("doesn't exist")
        || lowered.contains("does not exist")
    {
        return HealthQueryError::Unsupported {
            reason: message.trim().to_string(),
        };
    }
    if lowered.contains("access_denied")
        || lowered.contains("access denied")
        || lowered.contains("not enough privileges")
        || lowered.contains("authentication failed")
        || lowered.contains("not_allowed")
    {
        return HealthQueryError::PermissionDenied {
            reason: message.trim().to_string(),
        };
    }
    HealthQueryError::Failed {
        reason: message.trim().to_string(),
    }
}

/// The `Code: <n>.` prefix ClickHouse puts on server exceptions.
fn parse_error_code(message: &str) -> Option<u32> {
    let start = message.find("Code: ")? + "Code: ".len();
    let rest = &message[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    let digits = &rest[..end];
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

// ---- Tolerant cell readers -------------------------------------------------

pub(crate) fn cell_u64(cells: &[CellValue], idx: usize) -> u64 {
    cells.get(idx).and_then(cell_as_u64).unwrap_or(0)
}

fn cell_as_u64(cell: &CellValue) -> Option<u64> {
    match cell {
        CellValue::I64(n) => u64::try_from(*n).ok(),
        CellValue::F64(f) if f.is_finite() && *f >= 0.0 => Some(*f as u64),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub(crate) fn cell_i64_opt(cells: &[CellValue], idx: usize) -> Option<i64> {
    match cells.get(idx)? {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(i64::from(*b)),
        CellValue::I64(n) => Some(*n),
        CellValue::F64(f) if f.is_finite() => Some(*f as i64),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub(crate) fn cell_f64(cells: &[CellValue], idx: usize) -> f64 {
    match cells.get(idx) {
        Some(CellValue::F64(f)) => *f,
        Some(CellValue::I64(n)) => *n as f64,
        Some(CellValue::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

pub(crate) fn cell_string(cells: &[CellValue], idx: usize) -> String {
    match cells.get(idx) {
        Some(CellValue::String(s)) => s.clone(),
        Some(CellValue::Bytes(b)) => String::from_utf8_lossy(b).to_string(),
        Some(CellValue::I64(n)) => n.to_string(),
        Some(CellValue::F64(f)) => f.to_string(),
        Some(CellValue::Bool(b)) => b.to_string(),
        Some(CellValue::Null) | None => String::new(),
    }
}

pub(crate) fn cell_string_opt(cells: &[CellValue], idx: usize) -> Option<String> {
    match cells.get(idx) {
        Some(CellValue::Null) | None => None,
        Some(_) => Some(cell_string(cells, idx)),
    }
}

pub(crate) fn cell_bool(cells: &[CellValue], idx: usize) -> bool {
    match cells.get(idx) {
        Some(CellValue::Bool(b)) => *b,
        Some(CellValue::I64(n)) => *n != 0,
        Some(CellValue::String(s)) => matches!(s.trim(), "1" | "true" | "TRUE" | "True"),
        _ => false,
    }
}

/// Collect all snapshots within the config's budgets/scope/cancellation and
/// evaluate all 10 rules over them.
pub async fn scan(runner: &dyn HealthQueryRunner, config: &HealthScanConfig) -> HealthReport {
    let scope = config.snapshot_scope();
    let snapshots =
        collect_snapshots_scoped(runner, &config.budgets, &scope, config.cancel.as_deref()).await;
    let window = ScanWindow {
        workload_hours: config.budgets.workload_hours.max(1),
        rows_per_collector: config.budgets.rows_per_collector.max(1),
    };
    evaluate_report(&snapshots, &config.thresholds, window)
}

/// Pure half of [`scan`]: rules over snapshots you already hold.
pub fn evaluate_report(
    snapshots: &HealthSnapshots,
    thresholds: &HealthThresholds,
    window: ScanWindow,
) -> HealthReport {
    let checks = all_rules()
        .into_iter()
        .map(|rule| rule.evaluate(snapshots, thresholds))
        .collect::<Vec<_>>();
    let findings = checks
        .iter()
        .flat_map(|check| check.findings.iter().cloned())
        .collect();
    HealthReport {
        window,
        checks,
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    #[test]
    fn string_and_identifier_quoting_escape_quotes_and_backslashes() {
        assert_eq!(sql_string_literal("plain"), "'plain'");
        assert_eq!(sql_string_literal("o'brien"), "'o''brien'");
        assert_eq!(sql_string_literal(r"back\slash"), r"'back\\slash'");
        assert_eq!(
            qualified_clickhouse_table("my`db", r"we\ird`tbl"),
            r"`my``db`.`we\\ird``tbl`"
        );
    }

    #[test]
    fn classify_treats_code_47_and_404_substrings_as_failed_not_unsupported() {
        for unsupported in [
            "Code: 60. DB::Exception: Table default.nope does not exist. (UNKNOWN_TABLE)",
            "Code: 81. DB::Exception: Database nope does not exist (UNKNOWN_DATABASE)",
            "Code: 16. DB::Exception: No such column x in table (NO_SUCH_COLUMN_IN_TABLE)",
        ] {
            assert!(
                matches!(
                    classify_health_error(unsupported),
                    HealthQueryError::Unsupported { .. }
                ),
                "{unsupported}"
            );
        }

        for failed in [
            "Code: 47. DB::Exception: Missing columns: 'new_col' (UNKNOWN_IDENTIFIER)",
            "HTTP 404: gateway route missing",
            "Row 40404 caused an exception",
            "Code: 62. DB::Exception: Syntax error",
        ] {
            assert!(
                matches!(
                    classify_health_error(failed),
                    HealthQueryError::Failed { .. }
                ),
                "{failed}"
            );
        }

        for denied in [
            "Code: 497. DB::Exception: default: Not enough privileges. (ACCESS_DENIED)",
            "Code: 516. DB::Exception: default: Authentication failed (AUTHENTICATION_FAILED)",
        ] {
            assert!(
                matches!(
                    classify_health_error(denied),
                    HealthQueryError::PermissionDenied { .. }
                ),
                "{denied}"
            );
        }
    }

    #[test]
    fn uninspected_report_is_unknown_never_falsely_healthy() {
        let denied_snaps = HealthSnapshots {
            parts: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
            merges: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
            mutations: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
            replicas: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
            disks: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
            workload: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
            memory: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
            schema: CollectorOutcome::PermissionDenied {
                reason: "no".into(),
            },
        };
        let report = evaluate_report(
            &denied_snaps,
            &HealthThresholds::default(),
            ScanWindow {
                workload_hours: 24,
                rows_per_collector: 200,
            },
        );
        assert_eq!(report.inspected_check_count(), 0);
        assert_eq!(report.overall_severity(), Severity::Unknown);
        assert_eq!(report.overall_status(), CheckStatus::Unknown);
        assert_eq!(report.skipped_checks().len(), 10);
    }

    struct ReadonlyRetryExecutor {
        seen: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl QueryExecutor for ReadonlyRetryExecutor {
        async fn execute(
            &self,
            _profile: &ConnectionProfile,
            sql: &str,
            _row_buffer: usize,
        ) -> sqlly_core::StudioResult<crate::query::QueryHandle> {
            self.seen.lock().unwrap().push(sql.to_string());
            let (tx, rx) = mpsc::channel(8);
            let fail = sql.contains("SETTINGS max_execution_time");
            if fail {
                let _ = tx.try_send(QueryEvent::Error {
                    message: "Code: 164. DB::Exception: Cannot modify 'max_execution_time' setting in readonly mode. (READONLY)".to_string(),
                });
            } else {
                let _ = tx.try_send(QueryEvent::Rows {
                    index: 0,
                    rows: vec![vec![CellValue::I64(1)]],
                });
                let _ = tx.try_send(QueryEvent::Completed { elapsed_ms: 1 });
            }
            Ok(crate::query::QueryHandle {
                task_id: "t".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> sqlly_core::StudioResult<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn executor_runner_retries_without_settings_on_readonly_164_and_caches() {
        let exec = ReadonlyRetryExecutor {
            seen: Mutex::new(Vec::new()),
        };
        let mut profile = ConnectionProfile::sql_login(
            "ch",
            "localhost",
            "default",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        profile.database_type = DatabaseType::ClickHouse;
        let runner = ExecutorHealthRunner::new(&exec, &profile);

        let rows1 = runner
            .query("/* sqlly:health */ SELECT 1 LIMIT 1")
            .await
            .unwrap();
        assert_eq!(rows1.len(), 1);
        let rows2 = runner
            .query("/* sqlly:health */ SELECT 2 LIMIT 1")
            .await
            .unwrap();
        assert_eq!(rows2.len(), 1);

        let seen = exec.seen.lock().unwrap().clone();
        assert_eq!(
            seen.len(),
            3,
            "first query tries SETTINGS then retries bare; second query skips SETTINGS straight away: {seen:?}"
        );
        assert!(seen[0].contains("SETTINGS max_execution_time = 10, log_queries = 0"));
        assert!(!seen[1].contains("SETTINGS"));
        assert!(!seen[2].contains("SETTINGS"));
    }

    #[tokio::test]
    async fn cancellation_flag_skips_collectors_cleanly() {
        let exec = ReadonlyRetryExecutor {
            seen: Mutex::new(Vec::new()),
        };
        let mut profile = ConnectionProfile::sql_login(
            "ch",
            "localhost",
            "default",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        profile.database_type = DatabaseType::ClickHouse;
        let cancel = Arc::new(AtomicBool::new(true));
        let config = HealthScanConfig {
            cancel: Some(cancel),
            ..HealthScanConfig::default()
        };
        let report = scan_with_executor(&exec, &profile, &config).await;
        assert_eq!(exec.seen.lock().unwrap().len(), 0);
        assert_eq!(report.overall_status(), CheckStatus::Unknown);
        assert!(
            report
                .checks
                .iter()
                .all(|c| c.status == CheckStatus::Skipped)
        );
    }
}

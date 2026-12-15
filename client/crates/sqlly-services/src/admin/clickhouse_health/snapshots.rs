//! Read-only ClickHouse snapshot collectors: bounded `SELECT`s over the
//! `system.*` tables a health check needs, parsed into typed structs.
//!
//! Every query here is a single statement with an explicit column list, a
//! bounded window (row `LIMIT`, a time + partition window for the query log)
//! and the [`HEALTH_MARKER`] comment, which keeps the doctor's own reads out
//! of the workload statistics it gathers. Collectors never write, never `KILL`
//! and never scan `system.part_log`-sized tables unbounded. A missing table
//! (engine version skew) or a privilege gap becomes a typed
//! [`CollectorOutcome`] — never an error that fails the whole scan.

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use sqlly_core::CellValue;

use super::{
    HEALTH_MARKER, HEALTH_MARKER_LIKE, HealthQueryError, cell_bool, cell_f64, cell_i64_opt,
    cell_string, cell_string_opt, cell_u64, sql_string_literal,
};

/// Sentinel floor (`~18 EB`, just below `u64::MAX = 18_446_744_073_709_551_615`)
/// that ClickHouse reports for virtual/unlimited object-storage disks.
pub const VIRTUAL_DISK_SPACE_SENTINEL: u64 = 18_000_000_000_000_000_000;

/// Optional database and cluster scoping applied to health collectors.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotScope {
    /// Restrict table-level collectors (`parts`, `merges`, `mutations`,
    /// `replicas`, `schema`) to a single database when `Some`.
    #[serde(default)]
    pub database: Option<String>,
    /// Opt-in cluster name for `clusterAllReplicas('<cluster>', system.<table>)`;
    /// `None` queries the connected node only.
    #[serde(default)]
    pub cluster: Option<String>,
}

/// Format `system.<table>` or `clusterAllReplicas('<cluster>', system.<table>)`.
pub fn system_table_source(cluster: Option<&str>, table: &str) -> String {
    match cluster.map(str::trim).filter(|c| !c.is_empty()) {
        Some(cluster_name) => format!(
            "clusterAllReplicas({}, system.{table})",
            sql_string_literal(cluster_name)
        ),
        None => format!("system.{table}"),
    }
}

fn database_predicate(
    column: &str,
    database: Option<&str>,
    exclude_system_when_none: bool,
) -> String {
    match database.map(str::trim).filter(|d| !d.is_empty()) {
        Some(db) => format!("{column} = {}", sql_string_literal(db)),
        None if exclude_system_when_none => {
            format!("{column} NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema')")
        }
        None => String::new(),
    }
}

/// One `system.*` table read, or the typed reason it could not be read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CollectorOutcome<T> {
    /// The collector's query answered; `T` carries the parsed rows.
    Collected(T),
    /// The server has no such table (or shape of it) — engine version skew.
    Unsupported { reason: String },
    /// The connected user may not read this table.
    PermissionDenied { reason: String },
    /// Any other failure; the check is marked unknown/skipped with this reason.
    Failed { reason: String },
    /// The scan was cancelled via `HealthScanConfig::cancel` before running.
    Cancelled,
}

impl<T> CollectorOutcome<T> {
    /// The parsed data when the collector succeeded.
    pub fn data(&self) -> Option<&T> {
        match self {
            CollectorOutcome::Collected(data) => Some(data),
            _ => None,
        }
    }

    /// The reason the collector produced no data, if it produced none.
    pub fn failure_reason(&self) -> Option<String> {
        match self {
            CollectorOutcome::Unsupported { reason } => Some(format!("not supported: {reason}")),
            CollectorOutcome::PermissionDenied { reason } => {
                Some(format!("permission denied: {reason}"))
            }
            CollectorOutcome::Failed { reason } => Some(reason.clone()),
            CollectorOutcome::Cancelled => Some("scan cancelled".to_string()),
            CollectorOutcome::Collected(_) => None,
        }
    }
}

impl HealthQueryError {
    /// Map a query error onto a skipped-collector outcome, preserving the
    /// Unsupported / PermissionDenied distinction the rules report.
    pub fn into_outcome<T>(self) -> CollectorOutcome<T> {
        match self {
            HealthQueryError::Unsupported { reason } => CollectorOutcome::Unsupported { reason },
            HealthQueryError::PermissionDenied { reason } => {
                CollectorOutcome::PermissionDenied { reason }
            }
            HealthQueryError::Failed { reason } => CollectorOutcome::Failed { reason },
        }
    }
}

/// Active parts per database/table/partition, from `system.parts WHERE active`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartsSummary {
    pub rows: Vec<PartsSummaryRow>,
    /// The exact SQL that produced this snapshot (shown in rule evidence).
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartsSummaryRow {
    pub database: String,
    pub table: String,
    pub partition: String,
    #[serde(default)]
    pub partition_id: String,
    pub part_count: u64,
    pub row_count: u64,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
    /// Seconds since the oldest active part in the partition was written;
    /// `None` when the server could not compute it.
    pub oldest_part_age_seconds: Option<i64>,
    /// Seconds since the youngest active part was written.
    pub youngest_part_age_seconds: Option<i64>,
    /// Smallest active part by rows — the tiny-parts skew signal.
    pub min_part_rows: u64,
    pub max_part_rows: u64,
}

impl PartsSummaryRow {
    /// Safe `PARTITION ID` value for `OPTIMIZE` / `ALTER` remediation scripts.
    /// Unpartitioned MergeTree tables report `partition = "tuple()"` and
    /// `partition_id = "all"`.
    pub fn effective_partition_id(&self) -> &str {
        if !self.partition_id.is_empty() {
            &self.partition_id
        } else if self.partition == "tuple()" || self.partition.is_empty() {
            "all"
        } else {
            &self.partition
        }
    }
}

/// Currently running background merges, from `system.merges`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeSnapshot {
    pub rows: Vec<MergeTaskRow>,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeTaskRow {
    pub database: String,
    pub table: String,
    pub is_mutation: bool,
    pub num_parts: u64,
    pub elapsed_seconds: f64,
    /// 0.0–1.0 fraction of source data already merged.
    pub progress: f64,
    pub total_size_bytes: u64,
}

/// Pending or failed table mutations, from `system.mutations`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MutationSnapshot {
    pub rows: Vec<MutationRow>,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MutationRow {
    pub database: String,
    pub table: String,
    pub mutation_id: String,
    pub command: String,
    pub is_done: bool,
    pub parts_to_do: u64,
    pub latest_fail_reason: String,
    /// Seconds since the mutation was created; `None` when unknown.
    pub age_seconds: Option<i64>,
}

/// Replicated-table queue state, from `system.replicas`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplicaSnapshot {
    pub rows: Vec<ReplicaRow>,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplicaRow {
    pub database: String,
    pub table: String,
    pub replica_name: String,
    pub is_readonly: bool,
    pub is_session_expired: bool,
    pub queue_size: u64,
    pub inserts_in_queue: u64,
    pub merges_in_queue: u64,
    /// Seconds the replica lags the leader, per the server.
    pub absolute_delay_seconds: u64,
    /// Seconds since the replica last touched its queue; `None` when idle
    /// since forever or when the server could not compute it.
    pub seconds_since_last_queue_update: Option<i64>,
}

/// Storage capacity per configured disk, from `system.disks`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskSnapshot {
    pub rows: Vec<DiskRow>,
    pub sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskRow {
    pub name: String,
    pub path: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
    #[serde(default)]
    pub disk_type: String,
}

impl DiskRow {
    /// True when the disk represents object storage, a cache/encryption wrapper,
    /// or reports `0` / `u64::MAX`-class virtual capacity rather than bounded
    /// local block storage.
    pub fn is_virtual_or_object_storage(&self) -> bool {
        let lower = self.disk_type.trim().to_ascii_lowercase();
        let non_local_type = matches!(
            lower.as_str(),
            "s3" | "s3_plain"
                | "s3_plain_rewritable"
                | "objectstorage"
                | "object_storage"
                | "azure_blob_storage"
                | "gcs"
                | "web"
                | "cache"
                | "encrypted"
                | "memory"
                | "readonly"
        );
        non_local_type
            || self.total_bytes == 0
            || self.total_bytes >= VIRTUAL_DISK_SPACE_SENTINEL
            || self.free_bytes >= VIRTUAL_DISK_SPACE_SENTINEL
            || self.free_bytes > self.total_bytes
    }
}

/// The recent query workload over a bounded window, from `system.query_log`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryWorkload {
    pub window_hours: u32,
    pub top_by_read_bytes: Vec<WorkloadQueryRow>,
    pub top_by_duration: Vec<WorkloadQueryRow>,
    pub top_by_frequency: Vec<WorkloadQueryRow>,
    pub recent_failures: Vec<WorkloadFailureRow>,
    /// Sub-queries that failed while their siblings answered; each entry
    /// names the sub-query and the server's reason.
    pub degraded: Vec<String>,
    pub sql: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadQueryRow {
    /// ClickHouse's `normalized_query_hash` as text — stable per query shape.
    pub query_hash: String,
    /// The normalized query text (literals stripped by the server).
    pub query_text: String,
    pub executions: u64,
    pub total_read_bytes: u64,
    pub avg_read_bytes: u64,
    pub total_duration_ms: u64,
    pub avg_duration_ms: u64,
    pub last_seen: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadFailureRow {
    pub failed_at: String,
    pub query_text: String,
    pub exception_code: i64,
    pub exception: String,
    pub user_name: String,
    pub duration_ms: u64,
}

/// Server memory tracking vs OS / cgroup / server memory limits, from
/// `system.metrics` and `system.asynchronous_metrics`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemorySnapshot {
    pub memory_tracking_bytes: u64,
    pub merges_mutations_memory_bytes: u64,
    pub memory_resident_bytes: Option<u64>,
    pub os_memory_total_bytes: Option<u64>,
    pub os_memory_available_bytes: Option<u64>,
    pub cgroup_memory_total_bytes: Option<u64>,
    pub cgroup_memory_used_bytes: Option<u64>,
    pub max_server_memory_usage_bytes: Option<u64>,
    pub sql: String,
}

impl MemorySnapshot {
    /// Effective total memory ceiling in bytes: prefers a bounded cgroup limit
    /// (`> 0` and `< OSMemoryTotal`), then `MaxServerMemoryUsage` (`> 0`), then
    /// `OSMemoryTotal`.
    pub fn effective_limit_bytes(&self) -> Option<u64> {
        let valid_cap =
            |v: Option<u64>| v.filter(|&bytes| bytes > 0 && bytes < VIRTUAL_DISK_SPACE_SENTINEL);
        let os_total = valid_cap(self.os_memory_total_bytes);
        let cgroup_total = valid_cap(self.cgroup_memory_total_bytes)
            .filter(|&cg| os_total.is_none_or(|os| cg <= os));
        let server_cap = valid_cap(self.max_server_memory_usage_bytes)
            .filter(|&cap| os_total.is_none_or(|os| cap <= os));
        match (cgroup_total, server_cap, os_total) {
            (Some(cg), Some(sc), _) => Some(cg.min(sc)),
            (Some(cg), None, _) => Some(cg),
            (None, Some(sc), _) => Some(sc),
            (None, None, os) => os,
        }
    }
}

/// MergeTree table & sorting-key hygiene snapshot, from `system.tables` and
/// `system.columns`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaHealthSnapshot {
    pub tables: Vec<SchemaTableRow>,
    pub nullable_key_columns: Vec<NullableKeyColumnRow>,
    pub tables_sql: String,
    pub columns_sql: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaTableRow {
    pub database: String,
    pub table: String,
    pub engine: String,
    pub sorting_key: String,
    pub primary_key: String,
    pub partition_key: String,
    pub total_rows: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NullableKeyColumnRow {
    pub database: String,
    pub table: String,
    pub column: String,
    pub data_type: String,
}

/// Which dimension a workload top-list is ranked by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkloadRank {
    ReadBytes,
    Duration,
    Frequency,
}

impl WorkloadRank {
    /// `ORDER BY` column for [`workload_top_sql`] and a human label.
    pub fn order_column(self) -> &'static str {
        match self {
            WorkloadRank::ReadBytes => "total_read_bytes",
            WorkloadRank::Duration => "total_duration_ms",
            WorkloadRank::Frequency => "executions",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WorkloadRank::ReadBytes => "read bytes",
            WorkloadRank::Duration => "duration",
            WorkloadRank::Frequency => "frequency",
        }
    }
}

/// Row and window budgets every collector obeys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanBudgets {
    /// `system.query_log` lookback window in hours (minimum 1).
    pub workload_hours: u32,
    /// Row cap for the parts / merges / mutations / replicas / disks / schema reads.
    pub rows_per_collector: usize,
    /// Row cap per workload top-list.
    pub workload_rows: usize,
    /// Row cap for the recent-failures list.
    pub failure_rows: usize,
}

impl Default for ScanBudgets {
    fn default() -> Self {
        Self {
            workload_hours: 24,
            rows_per_collector: 200,
            workload_rows: 20,
            failure_rows: 20,
        }
    }
}

/// All snapshots for one scan, each with its typed outcome.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSnapshots {
    pub parts: CollectorOutcome<PartsSummary>,
    pub merges: CollectorOutcome<MergeSnapshot>,
    pub mutations: CollectorOutcome<MutationSnapshot>,
    pub replicas: CollectorOutcome<ReplicaSnapshot>,
    pub disks: CollectorOutcome<DiskSnapshot>,
    pub workload: CollectorOutcome<QueryWorkload>,
    #[serde(default = "default_unsupported_memory")]
    pub memory: CollectorOutcome<MemorySnapshot>,
    #[serde(default = "default_unsupported_schema")]
    pub schema: CollectorOutcome<SchemaHealthSnapshot>,
}

fn default_unsupported_memory() -> CollectorOutcome<MemorySnapshot> {
    CollectorOutcome::Unsupported {
        reason: "memory snapshot not collected".to_string(),
    }
}

fn default_unsupported_schema() -> CollectorOutcome<SchemaHealthSnapshot> {
    CollectorOutcome::Unsupported {
        reason: "schema snapshot not collected".to_string(),
    }
}

/// `system.parts` grouped to database/table/partition/partition_id.
pub fn parts_summary_sql(limit: usize) -> String {
    parts_summary_sql_scoped(&SnapshotScope::default(), limit)
}

/// Scoped variant of [`parts_summary_sql`].
pub fn parts_summary_sql_scoped(scope: &SnapshotScope, limit: usize) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "parts");
    let db_filter = database_predicate("database", scope.database.as_deref(), true);
    format!(
        "{} SELECT database, table, partition, partition_id, count() AS part_count, sum(rows) AS row_count, \
         sum(bytes_on_disk) AS compressed_bytes, sum(data_uncompressed_bytes) AS uncompressed_bytes, \
         toInt64(dateDiff('second', min(modification_time), now())) AS oldest_part_age_seconds, \
         toInt64(dateDiff('second', max(modification_time), now())) AS youngest_part_age_seconds, \
         min(rows) AS min_part_rows, max(rows) AS max_part_rows \
         FROM {source} WHERE active AND {db_filter} \
         GROUP BY database, table, partition, partition_id \
         ORDER BY part_count DESC, compressed_bytes DESC LIMIT {}",
        HEALTH_MARKER,
        limit.max(1)
    )
}

/// Running merges (and mutations in flight) with their shape and progress.
pub fn merges_sql(limit: usize) -> String {
    merges_sql_scoped(&SnapshotScope::default(), limit)
}

/// Scoped variant of [`merges_sql`].
pub fn merges_sql_scoped(scope: &SnapshotScope, limit: usize) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "merges");
    let db_pred = database_predicate("database", scope.database.as_deref(), false);
    let where_clause = if db_pred.is_empty() {
        String::new()
    } else {
        format!("WHERE {db_pred} ")
    };
    format!(
        "{} SELECT database, table, is_mutation, num_parts, round(elapsed, 1) AS elapsed_seconds, \
         round(progress, 3) AS progress, toInt64(total_size_bytes_compressed) AS total_size_bytes \
         FROM {source} {where_clause}ORDER BY elapsed DESC LIMIT {}",
        HEALTH_MARKER,
        limit.max(1)
    )
}

/// Only pending (`is_done = 0`) or failed mutations, ordered so incomplete and
/// oldest stuck mutations come first and are never truncated by `LIMIT`.
pub fn mutations_sql(limit: usize) -> String {
    mutations_sql_scoped(&SnapshotScope::default(), limit)
}

/// Scoped variant of [`mutations_sql`].
pub fn mutations_sql_scoped(scope: &SnapshotScope, limit: usize) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "mutations");
    let db_pred = database_predicate("database", scope.database.as_deref(), false);
    let db_and = if db_pred.is_empty() {
        String::new()
    } else {
        format!(" AND {db_pred}")
    };
    format!(
        "{} SELECT database, table, mutation_id, command, is_done, toUInt64(greatest(parts_to_do, 0)) AS parts_to_do_count, latest_fail_reason, \
         toInt64(dateDiff('second', create_time, now())) AS age_seconds \
         FROM {source} WHERE (is_done = 0 OR latest_fail_reason != ''){db_and} \
         ORDER BY is_done ASC, create_time ASC LIMIT {}",
        HEALTH_MARKER,
        limit.max(1)
    )
}

/// Queue state per replica, worst delay first.
pub fn replicas_sql(limit: usize) -> String {
    replicas_sql_scoped(&SnapshotScope::default(), limit)
}

/// Scoped variant of [`replicas_sql`].
pub fn replicas_sql_scoped(scope: &SnapshotScope, limit: usize) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "replicas");
    let db_pred = database_predicate("database", scope.database.as_deref(), false);
    let where_clause = if db_pred.is_empty() {
        String::new()
    } else {
        format!("WHERE {db_pred} ")
    };
    format!(
        "{} SELECT database, table, replica_name, is_readonly, is_session_expired, queue_size, \
         inserts_in_queue, merges_in_queue, absolute_delay, \
         if(last_queue_update = toDateTime(0), NULL, toInt64(dateDiff('second', last_queue_update, now()))) \
           AS seconds_since_last_queue_update \
         FROM {source} {where_clause}ORDER BY absolute_delay DESC, queue_size DESC LIMIT {}",
        HEALTH_MARKER,
        limit.max(1)
    )
}

/// Capacity and type of every configured disk.
pub fn disks_sql(limit: usize) -> String {
    disks_sql_scoped(&SnapshotScope::default(), limit)
}

/// Scoped variant of [`disks_sql`].
pub fn disks_sql_scoped(scope: &SnapshotScope, limit: usize) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "disks");
    format!(
        "{} SELECT name, path, free_space, total_space, type FROM {source} ORDER BY name LIMIT {}",
        HEALTH_MARKER,
        limit.max(1)
    )
}

/// Workload top-list for one rank, pruning partitions via `event_date` and
/// excluding only `/* sqlly:health */` reads so user queries touching
/// `system.query_log` are never hidden.
pub fn workload_top_sql(rank: WorkloadRank, hours: u32, limit: usize) -> String {
    workload_top_sql_scoped(&SnapshotScope::default(), rank, hours, limit)
}

/// Scoped variant of [`workload_top_sql`].
pub fn workload_top_sql_scoped(
    scope: &SnapshotScope,
    rank: WorkloadRank,
    hours: u32,
    limit: usize,
) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "query_log");
    let seconds = u64::from(hours.max(1)) * 3_600;
    let db_and = match scope
        .database
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        Some(db) => format!(" AND current_database = {}", sql_string_literal(db)),
        None => String::new(),
    };
    format!(
        "{} SELECT toString(normalized_query_hash) AS query_hash, any(normalizeQuery(query)) AS query_text, \
         count() AS executions, sum(read_bytes) AS total_read_bytes, \
         toInt64(round(avg(read_bytes))) AS avg_read_bytes, \
         sum(query_duration_ms) AS total_duration_ms, \
         toInt64(round(avg(query_duration_ms))) AS avg_duration_ms, \
         toString(max(event_time)) AS last_seen \
         FROM {source} WHERE type = 'QueryFinish' AND is_initial_query \
         AND event_date >= toDate(now() - INTERVAL {seconds} SECOND) \
         AND event_time >= now() - INTERVAL {seconds} SECOND{db_and} \
         AND query NOT LIKE '{}' \
         GROUP BY normalized_query_hash ORDER BY {} DESC LIMIT {}",
        HEALTH_MARKER,
        HEALTH_MARKER_LIKE,
        rank.order_column(),
        limit.max(1)
    )
}

/// Recent failed queries with the server's exception text, newest first,
/// pruned by `event_date`.
pub fn workload_failures_sql(hours: u32, limit: usize) -> String {
    workload_failures_sql_scoped(&SnapshotScope::default(), hours, limit)
}

/// Scoped variant of [`workload_failures_sql`].
pub fn workload_failures_sql_scoped(scope: &SnapshotScope, hours: u32, limit: usize) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "query_log");
    let seconds = u64::from(hours.max(1)) * 3_600;
    let db_and = match scope
        .database
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
    {
        Some(db) => format!(" AND current_database = {}", sql_string_literal(db)),
        None => String::new(),
    };
    format!(
        "{} SELECT toString(event_time) AS failed_at, query AS query_text, exception_code, exception, \
         user AS user_name, query_duration_ms \
         FROM {source} WHERE type IN ('ExceptionBeforeStart', 'ExceptionWhileProcessing') \
         AND is_initial_query \
         AND event_date >= toDate(now() - INTERVAL {seconds} SECOND) \
         AND event_time >= now() - INTERVAL {seconds} SECOND{db_and} \
         AND query NOT LIKE '{}' \
         ORDER BY event_time DESC LIMIT {}",
        HEALTH_MARKER,
        HEALTH_MARKER_LIKE,
        limit.max(1)
    )
}

/// Memory metrics from `system.metrics` and `system.asynchronous_metrics`.
pub fn memory_sql() -> String {
    format!(
        "{} SELECT metric, val FROM (\
         SELECT metric, toFloat64(value) AS val FROM system.metrics \
         WHERE metric IN ('MemoryTracking', 'MergesMutationsMemoryTracking') \
         UNION ALL \
         SELECT metric, value AS val FROM system.asynchronous_metrics \
         WHERE metric IN ('OSMemoryTotal', 'OSMemoryAvailable', 'CGroupMemoryTotal', 'CGroupMemoryUsed', 'MemoryResident', 'MaxServerMemoryUsage')\
         ) ORDER BY metric ASC LIMIT 32",
        HEALTH_MARKER
    )
}

/// MergeTree table metadata for `SCHEMA_ANTIPATTERNS`.
pub fn schema_tables_sql_scoped(scope: &SnapshotScope, limit: usize) -> String {
    let source = system_table_source(scope.cluster.as_deref(), "tables");
    let db_filter = database_predicate("database", scope.database.as_deref(), true);
    format!(
        "{} SELECT database, name, engine, sorting_key, primary_key, partition_key, \
         coalesce(total_rows, 0) AS total_rows_val, coalesce(total_bytes, 0) AS total_bytes_val \
         FROM {source} WHERE engine LIKE '%MergeTree%' AND NOT startsWith(name, '.inner') \
         AND {db_filter} \
         ORDER BY total_rows_val DESC, database ASC, name ASC LIMIT {}",
        HEALTH_MARKER,
        limit.max(1)
    )
}

/// MergeTree sorting-key columns that wrap `Nullable(...)`.
pub fn schema_nullable_keys_sql_scoped(scope: &SnapshotScope, limit: usize) -> String {
    let cols_source = system_table_source(scope.cluster.as_deref(), "columns");
    let tbls_source = system_table_source(scope.cluster.as_deref(), "tables");
    let db_filter = database_predicate("c.database", scope.database.as_deref(), true);
    format!(
        "{} SELECT c.database, c.table, c.name, c.type \
         FROM {cols_source} AS c \
         INNER JOIN {tbls_source} AS t ON t.database = c.database AND t.name = c.table \
         WHERE t.engine LIKE '%MergeTree%' AND NOT startsWith(t.name, '.inner') \
         AND {db_filter} AND c.is_in_sorting_key = 1 \
         AND (startsWith(c.type, 'Nullable(') OR startsWith(c.type, 'LowCardinality(Nullable(')) \
         ORDER BY c.database ASC, c.table ASC, c.position ASC LIMIT {}",
        HEALTH_MARKER,
        limit.max(1)
    )
}

async fn collect_one<T, F>(
    runner: &dyn super::HealthQueryRunner,
    sql: &str,
    parse: F,
) -> CollectorOutcome<T>
where
    F: FnOnce(&[Vec<CellValue>], String) -> T,
{
    match runner.query(sql).await {
        Ok(rows) => CollectorOutcome::Collected(parse(&rows, sql.to_string())),
        Err(error) => error.into_outcome(),
    }
}

/// Active-parts summary, [`parts_summary_sql`].
pub async fn collect_parts(
    runner: &dyn super::HealthQueryRunner,
    limit: usize,
) -> CollectorOutcome<PartsSummary> {
    collect_parts_scoped(runner, &SnapshotScope::default(), limit).await
}

pub async fn collect_parts_scoped(
    runner: &dyn super::HealthQueryRunner,
    scope: &SnapshotScope,
    limit: usize,
) -> CollectorOutcome<PartsSummary> {
    let sql = parts_summary_sql_scoped(scope, limit);
    collect_one(runner, &sql, |rows, sql| PartsSummary {
        rows: rows.iter().map(|row| parse_parts_row(row)).collect(),
        sql,
    })
    .await
}

/// Running merges, [`merges_sql`].
pub async fn collect_merges(
    runner: &dyn super::HealthQueryRunner,
    limit: usize,
) -> CollectorOutcome<MergeSnapshot> {
    collect_merges_scoped(runner, &SnapshotScope::default(), limit).await
}

pub async fn collect_merges_scoped(
    runner: &dyn super::HealthQueryRunner,
    scope: &SnapshotScope,
    limit: usize,
) -> CollectorOutcome<MergeSnapshot> {
    let sql = merges_sql_scoped(scope, limit);
    collect_one(runner, &sql, |rows, sql| MergeSnapshot {
        rows: rows.iter().map(|row| parse_merge_row(row)).collect(),
        sql,
    })
    .await
}

/// Pending/failed mutations, [`mutations_sql`].
pub async fn collect_mutations(
    runner: &dyn super::HealthQueryRunner,
    limit: usize,
) -> CollectorOutcome<MutationSnapshot> {
    collect_mutations_scoped(runner, &SnapshotScope::default(), limit).await
}

pub async fn collect_mutations_scoped(
    runner: &dyn super::HealthQueryRunner,
    scope: &SnapshotScope,
    limit: usize,
) -> CollectorOutcome<MutationSnapshot> {
    let sql = mutations_sql_scoped(scope, limit);
    collect_one(runner, &sql, |rows, sql| MutationSnapshot {
        rows: rows.iter().map(|row| parse_mutation_row(row)).collect(),
        sql,
    })
    .await
}

/// Replica queue state, [`replicas_sql`].
pub async fn collect_replicas(
    runner: &dyn super::HealthQueryRunner,
    limit: usize,
) -> CollectorOutcome<ReplicaSnapshot> {
    collect_replicas_scoped(runner, &SnapshotScope::default(), limit).await
}

pub async fn collect_replicas_scoped(
    runner: &dyn super::HealthQueryRunner,
    scope: &SnapshotScope,
    limit: usize,
) -> CollectorOutcome<ReplicaSnapshot> {
    let sql = replicas_sql_scoped(scope, limit);
    collect_one(runner, &sql, |rows, sql| ReplicaSnapshot {
        rows: rows.iter().map(|row| parse_replica_row(row)).collect(),
        sql,
    })
    .await
}

/// Disk capacity, [`disks_sql`].
pub async fn collect_disks(
    runner: &dyn super::HealthQueryRunner,
    limit: usize,
) -> CollectorOutcome<DiskSnapshot> {
    collect_disks_scoped(runner, &SnapshotScope::default(), limit).await
}

pub async fn collect_disks_scoped(
    runner: &dyn super::HealthQueryRunner,
    scope: &SnapshotScope,
    limit: usize,
) -> CollectorOutcome<DiskSnapshot> {
    let sql = disks_sql_scoped(scope, limit);
    collect_one(runner, &sql, |rows, sql| DiskSnapshot {
        rows: rows.iter().map(|row| parse_disk_row(row)).collect(),
        sql,
    })
    .await
}

/// Memory usage and limits, [`memory_sql`].
pub async fn collect_memory(
    runner: &dyn super::HealthQueryRunner,
) -> CollectorOutcome<MemorySnapshot> {
    let sql = memory_sql();
    collect_one(runner, &sql, parse_memory_snapshot).await
}

/// MergeTree schema anti-patterns, [`schema_tables_sql_scoped`] + [`schema_nullable_keys_sql_scoped`].
pub async fn collect_schema_scoped(
    runner: &dyn super::HealthQueryRunner,
    scope: &SnapshotScope,
    limit: usize,
) -> CollectorOutcome<SchemaHealthSnapshot> {
    let tables_sql = schema_tables_sql_scoped(scope, limit);
    let tables: Vec<SchemaTableRow> = match runner.query(&tables_sql).await {
        Ok(rows) => rows.iter().map(|r| parse_schema_table_row(r)).collect(),
        Err(error) => return error.into_outcome(),
    };
    let columns_sql = schema_nullable_keys_sql_scoped(scope, limit);
    let nullable_key_columns: Vec<NullableKeyColumnRow> = match runner.query(&columns_sql).await {
        Ok(rows) => rows.iter().map(|r| parse_nullable_key_row(r)).collect(),
        // If `system.columns` is denied while `system.tables` succeeded, keep
        // table-level checks working rather than discarding the snapshot.
        Err(_) => Vec::new(),
    };
    CollectorOutcome::Collected(SchemaHealthSnapshot {
        tables,
        nullable_key_columns,
        tables_sql,
        columns_sql,
    })
}

/// Workload over the window: three bounded top-lists plus recent failures.
pub async fn collect_workload(
    runner: &dyn super::HealthQueryRunner,
    hours: u32,
    limit: usize,
    failure_limit: usize,
) -> CollectorOutcome<QueryWorkload> {
    collect_workload_scoped(
        runner,
        &SnapshotScope::default(),
        hours,
        limit,
        failure_limit,
        None,
    )
    .await
}

pub async fn collect_workload_scoped(
    runner: &dyn super::HealthQueryRunner,
    scope: &SnapshotScope,
    hours: u32,
    limit: usize,
    failure_limit: usize,
    cancel: Option<&AtomicBool>,
) -> CollectorOutcome<QueryWorkload> {
    if is_cancelled(cancel) {
        return CollectorOutcome::Cancelled;
    }
    let hours = hours.max(1);
    let mut degraded = Vec::new();
    let mut errors: Vec<HealthQueryError> = Vec::new();
    let mut sql_shapes = Vec::new();

    #[allow(clippy::too_many_arguments)]
    async fn top_list(
        runner: &dyn super::HealthQueryRunner,
        scope: &SnapshotScope,
        rank: WorkloadRank,
        hours: u32,
        limit: usize,
        degraded: &mut Vec<String>,
        errors: &mut Vec<HealthQueryError>,
        sql_shapes: &mut Vec<String>,
    ) -> Vec<WorkloadQueryRow> {
        let sql = workload_top_sql_scoped(scope, rank, hours, limit);
        sql_shapes.push(sql.clone());
        match runner.query(&sql).await {
            Ok(rows) => rows.iter().map(|row| parse_workload_row(row)).collect(),
            Err(error) => {
                degraded.push(format!("top queries by {}: {error}", rank.label()));
                errors.push(error);
                Vec::new()
            }
        }
    }

    let top_by_read_bytes = top_list(
        runner,
        scope,
        WorkloadRank::ReadBytes,
        hours,
        limit,
        &mut degraded,
        &mut errors,
        &mut sql_shapes,
    )
    .await;
    if is_cancelled(cancel) {
        return CollectorOutcome::Cancelled;
    }
    let top_by_duration = top_list(
        runner,
        scope,
        WorkloadRank::Duration,
        hours,
        limit,
        &mut degraded,
        &mut errors,
        &mut sql_shapes,
    )
    .await;
    if is_cancelled(cancel) {
        return CollectorOutcome::Cancelled;
    }
    let top_by_frequency = top_list(
        runner,
        scope,
        WorkloadRank::Frequency,
        hours,
        limit,
        &mut degraded,
        &mut errors,
        &mut sql_shapes,
    )
    .await;
    if is_cancelled(cancel) {
        return CollectorOutcome::Cancelled;
    }

    let failures_sql = workload_failures_sql_scoped(scope, hours, failure_limit);
    sql_shapes.push(failures_sql.clone());
    let recent_failures = match runner.query(&failures_sql).await {
        Ok(rows) => rows.iter().map(|row| parse_failure_row(row)).collect(),
        Err(error) => {
            degraded.push(format!("recent failures: {error}"));
            errors.push(error);
            Vec::new()
        }
    };

    if errors.len() == 4 {
        return errors.swap_remove(0).into_outcome();
    }

    CollectorOutcome::Collected(QueryWorkload {
        window_hours: hours,
        top_by_read_bytes,
        top_by_duration,
        top_by_frequency,
        recent_failures,
        degraded,
        sql: sql_shapes,
    })
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// Run all collectors on the local node without database filtering.
pub async fn collect_snapshots(
    runner: &dyn super::HealthQueryRunner,
    budget: &ScanBudgets,
) -> HealthSnapshots {
    collect_snapshots_scoped(runner, budget, &SnapshotScope::default(), None).await
}

/// Run all eight collectors within budget, honoring optional scope and
/// checking `cancel` between every collector.
pub async fn collect_snapshots_scoped(
    runner: &dyn super::HealthQueryRunner,
    budget: &ScanBudgets,
    scope: &SnapshotScope,
    cancel: Option<&AtomicBool>,
) -> HealthSnapshots {
    let limit = budget.rows_per_collector.max(1);
    let parts = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_parts_scoped(runner, scope, limit).await
    };
    let merges = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_merges_scoped(runner, scope, limit).await
    };
    let mutations = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_mutations_scoped(runner, scope, limit).await
    };
    let replicas = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_replicas_scoped(runner, scope, limit).await
    };
    let disks = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_disks_scoped(runner, scope, limit).await
    };
    let workload = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_workload_scoped(
            runner,
            scope,
            budget.workload_hours,
            budget.workload_rows.max(1),
            budget.failure_rows.max(1),
            cancel,
        )
        .await
    };
    let memory = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_memory(runner).await
    };
    let schema = if is_cancelled(cancel) {
        CollectorOutcome::Cancelled
    } else {
        collect_schema_scoped(runner, scope, limit).await
    };
    HealthSnapshots {
        parts,
        merges,
        mutations,
        replicas,
        disks,
        workload,
        memory,
        schema,
    }
}

fn parse_parts_row(row: &[CellValue]) -> PartsSummaryRow {
    PartsSummaryRow {
        database: cell_string(row, 0),
        table: cell_string(row, 1),
        partition: cell_string(row, 2),
        partition_id: cell_string(row, 3),
        part_count: cell_u64(row, 4),
        row_count: cell_u64(row, 5),
        compressed_bytes: cell_u64(row, 6),
        uncompressed_bytes: cell_u64(row, 7),
        oldest_part_age_seconds: cell_i64_opt(row, 8),
        youngest_part_age_seconds: cell_i64_opt(row, 9),
        min_part_rows: cell_u64(row, 10),
        max_part_rows: cell_u64(row, 11),
    }
}

fn parse_merge_row(row: &[CellValue]) -> MergeTaskRow {
    MergeTaskRow {
        database: cell_string(row, 0),
        table: cell_string(row, 1),
        is_mutation: cell_bool(row, 2),
        num_parts: cell_u64(row, 3),
        elapsed_seconds: cell_f64(row, 4),
        progress: cell_f64(row, 5),
        total_size_bytes: cell_u64(row, 6),
    }
}

fn parse_mutation_row(row: &[CellValue]) -> MutationRow {
    MutationRow {
        database: cell_string(row, 0),
        table: cell_string(row, 1),
        mutation_id: cell_string(row, 2),
        command: cell_string(row, 3),
        is_done: cell_bool(row, 4),
        parts_to_do: cell_u64(row, 5),
        latest_fail_reason: cell_string(row, 6),
        age_seconds: cell_i64_opt(row, 7),
    }
}

fn parse_replica_row(row: &[CellValue]) -> ReplicaRow {
    ReplicaRow {
        database: cell_string(row, 0),
        table: cell_string(row, 1),
        replica_name: cell_string(row, 2),
        is_readonly: cell_bool(row, 3),
        is_session_expired: cell_bool(row, 4),
        queue_size: cell_u64(row, 5),
        inserts_in_queue: cell_u64(row, 6),
        merges_in_queue: cell_u64(row, 7),
        absolute_delay_seconds: cell_u64(row, 8),
        seconds_since_last_queue_update: cell_i64_opt(row, 9),
    }
}

fn parse_disk_row(row: &[CellValue]) -> DiskRow {
    DiskRow {
        name: cell_string(row, 0),
        path: cell_string(row, 1),
        free_bytes: cell_u64(row, 2),
        total_bytes: cell_u64(row, 3),
        disk_type: cell_string(row, 4),
    }
}

fn parse_workload_row(row: &[CellValue]) -> WorkloadQueryRow {
    WorkloadQueryRow {
        query_hash: cell_string(row, 0),
        query_text: cell_string(row, 1),
        executions: cell_u64(row, 2),
        total_read_bytes: cell_u64(row, 3),
        avg_read_bytes: cell_u64(row, 4),
        total_duration_ms: cell_u64(row, 5),
        avg_duration_ms: cell_u64(row, 6),
        last_seen: cell_string_opt(row, 7).unwrap_or_default(),
    }
}

fn parse_failure_row(row: &[CellValue]) -> WorkloadFailureRow {
    WorkloadFailureRow {
        failed_at: cell_string(row, 0),
        query_text: cell_string(row, 1),
        exception_code: cell_i64_opt(row, 2).unwrap_or(0),
        exception: cell_string(row, 3),
        user_name: cell_string(row, 4),
        duration_ms: cell_u64(row, 5),
    }
}

fn parse_memory_snapshot(rows: &[Vec<CellValue>], sql: String) -> MemorySnapshot {
    let mut snap = MemorySnapshot {
        memory_tracking_bytes: 0,
        merges_mutations_memory_bytes: 0,
        memory_resident_bytes: None,
        os_memory_total_bytes: None,
        os_memory_available_bytes: None,
        cgroup_memory_total_bytes: None,
        cgroup_memory_used_bytes: None,
        max_server_memory_usage_bytes: None,
        sql,
    };
    for row in rows {
        let name = cell_string(row, 0);
        let value = cell_f64(row, 1);
        let non_neg = if value.is_finite() && value >= 0.0 {
            value as u64
        } else {
            0
        };
        match name.as_str() {
            "MemoryTracking" => snap.memory_tracking_bytes = non_neg,
            "MergesMutationsMemoryTracking" => snap.merges_mutations_memory_bytes = non_neg,
            "MemoryResident" => snap.memory_resident_bytes = Some(non_neg),
            "OSMemoryTotal" => snap.os_memory_total_bytes = Some(non_neg),
            "OSMemoryAvailable" => snap.os_memory_available_bytes = Some(non_neg),
            "CGroupMemoryTotal" => snap.cgroup_memory_total_bytes = Some(non_neg),
            "CGroupMemoryUsed" => snap.cgroup_memory_used_bytes = Some(non_neg),
            "MaxServerMemoryUsage" => snap.max_server_memory_usage_bytes = Some(non_neg),
            _ => {}
        }
    }
    snap
}

fn parse_schema_table_row(row: &[CellValue]) -> SchemaTableRow {
    SchemaTableRow {
        database: cell_string(row, 0),
        table: cell_string(row, 1),
        engine: cell_string(row, 2),
        sorting_key: cell_string(row, 3),
        primary_key: cell_string(row, 4),
        partition_key: cell_string(row, 5),
        total_rows: cell_u64(row, 6),
        total_bytes: cell_u64(row, 7),
    }
}

fn parse_nullable_key_row(row: &[CellValue]) -> NullableKeyColumnRow {
    NullableKeyColumnRow {
        database: cell_string(row, 0),
        table: cell_string(row, 1),
        column: cell_string(row, 2),
        data_type: cell_string(row, 3),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sql_of_all() -> Vec<String> {
        let scope = SnapshotScope::default();
        vec![
            parts_summary_sql(50),
            merges_sql(50),
            mutations_sql(50),
            replicas_sql(50),
            disks_sql(50),
            workload_top_sql(WorkloadRank::ReadBytes, 24, 20),
            workload_top_sql(WorkloadRank::Duration, 6, 20),
            workload_top_sql(WorkloadRank::Frequency, 24, 20),
            workload_failures_sql(24, 20),
            memory_sql(),
            schema_tables_sql_scoped(&scope, 50),
            schema_nullable_keys_sql_scoped(&scope, 50),
        ]
    }

    #[test]
    fn every_collector_sql_is_bounded_and_explicit() {
        for sql in sql_of_all() {
            let upper = sql.to_ascii_uppercase();
            assert!(upper.contains("SELECT"), "no SELECT: {sql}");
            assert!(upper.contains(" LIMIT "), "unbounded: {sql}");
            assert!(sql.starts_with(HEALTH_MARKER), "unmarked: {sql}");
            assert!(
                upper.starts_with(&format!("{} SELECT", HEALTH_MARKER.to_ascii_uppercase())),
                "statement after the marker is not a SELECT: {sql}"
            );
            for verb in [
                "INSERT INTO",
                "DELETE FROM",
                "DROP ",
                "TRUNCATE",
                "KILL ",
                "GRANT ",
                "ALTER ",
                "CREATE ",
                "UPDATE SET",
                "ATTACH ",
                "DETACH ",
                "SYSTEM ",
            ] {
                assert!(!upper.contains(verb), "{verb} in: {sql}");
            }
        }
    }

    #[test]
    fn collector_sql_targets_the_system_tables_and_orders_stuck_mutations_oldest_first() {
        assert!(parts_summary_sql(10).contains("FROM system.parts"));
        assert!(parts_summary_sql(10).contains("partition_id"));
        assert!(parts_summary_sql(10).contains("WHERE active"));
        assert!(parts_summary_sql(10).contains("min(rows) AS min_part_rows"));
        assert!(merges_sql(10).contains("FROM system.merges"));
        let mut_sql = mutations_sql(10);
        assert!(mut_sql.contains("FROM system.mutations"), "{mut_sql}");
        assert!(
            mut_sql.contains("WHERE (is_done = 0 OR latest_fail_reason != '')"),
            "{mut_sql}"
        );
        assert!(
            mut_sql.contains("ORDER BY is_done ASC, create_time ASC LIMIT 10"),
            "{mut_sql}"
        );
        assert!(replicas_sql(10).contains("FROM system.replicas"));
        assert!(
            disks_sql(10).contains("name, path, free_space, total_space, type FROM system.disks")
        );
        assert!(parts_summary_sql(0).ends_with("LIMIT 1"));
    }

    #[test]
    fn scoped_sql_supports_database_and_cluster_escaping() {
        let scope = SnapshotScope {
            database: Some("analytics'db".to_string()),
            cluster: Some("prod'cluster".to_string()),
        };
        let parts = parts_summary_sql_scoped(&scope, 25);
        assert!(
            parts.contains("FROM clusterAllReplicas('prod''cluster', system.parts)"),
            "{parts}"
        );
        assert!(parts.contains("database = 'analytics''db'"), "{parts}");
    }

    #[test]
    fn workload_sql_prunes_event_date_and_excludes_only_health_marker() {
        for rank in [
            WorkloadRank::ReadBytes,
            WorkloadRank::Duration,
            WorkloadRank::Frequency,
        ] {
            let sql = workload_top_sql(rank, 24, 20);
            assert!(sql.contains("FROM system.query_log"));
            assert!(
                sql.contains("event_date >= toDate(now() - INTERVAL 86400 SECOND)"),
                "{sql}"
            );
            assert!(sql.contains("INTERVAL 86400 SECOND"), "{sql}");
            assert!(sql.contains("type = 'QueryFinish'"));
            assert!(sql.contains("is_initial_query"));
            assert!(sql.contains("GROUP BY normalized_query_hash"));
            assert!(sql.contains(&format!("ORDER BY {} DESC", rank.order_column())));
            assert!(
                !sql.contains("system.query_log%"),
                "must not exclude user queries touching system.query_log: {sql}"
            );
            assert!(sql.contains(HEALTH_MARKER_LIKE), "{sql}");
        }
        let one_hour = workload_top_sql(WorkloadRank::Duration, 0, 20);
        assert!(one_hour.contains("INTERVAL 3600 SECOND"), "{one_hour}");
        let failures = workload_failures_sql(12, 5);
        assert!(failures.contains("INTERVAL 43200 SECOND"), "{failures}");
        assert!(failures.contains("event_date >= toDate(now() - INTERVAL 43200 SECOND)"));
        assert!(!failures.contains("system.query_log%"), "{failures}");
    }

    #[test]
    fn marker_and_like_pattern_agree() {
        assert_eq!(HEALTH_MARKER, "/* sqlly:health */");
        assert_eq!(HEALTH_MARKER_LIKE, "%/* sqlly:health */%");
    }

    #[test]
    fn disk_virtual_and_object_storage_detection() {
        let local = DiskRow {
            name: "default".into(),
            path: "/var/lib/clickhouse/".into(),
            free_bytes: 50 * 1024 * 1024 * 1024,
            total_bytes: 200 * 1024 * 1024 * 1024,
            disk_type: "local".into(),
        };
        assert!(!local.is_virtual_or_object_storage());

        for ty in [
            "s3",
            "S3_Plain",
            "ObjectStorage",
            "object_storage",
            "cache",
            "web",
            "encrypted",
        ] {
            let mut d = local.clone();
            d.disk_type = ty.into();
            assert!(d.is_virtual_or_object_storage(), "{ty}");
        }

        let sentinel = DiskRow {
            name: "cloud_disk".into(),
            path: "/cloud".into(),
            free_bytes: u64::MAX - 1024,
            total_bytes: u64::MAX,
            disk_type: "local".into(),
        };
        assert!(sentinel.is_virtual_or_object_storage());
    }

    fn cell(value: &str) -> CellValue {
        CellValue::String(value.to_string())
    }

    #[test]
    fn parts_rows_parse_quoted_64bit_values_and_partition_id() {
        let row = vec![
            cell("db"),
            cell("events"),
            cell("202401"),
            cell("202401"),
            cell("312"),
            cell("1000000"),
            cell("5242880"),
            cell("20971520"),
            cell("7200"),
            cell("60"),
            cell("1"),
            cell("5000"),
        ];
        let parsed = parse_parts_row(&row);
        assert_eq!(parsed.database, "db");
        assert_eq!(parsed.table, "events");
        assert_eq!(parsed.partition, "202401");
        assert_eq!(parsed.partition_id, "202401");
        assert_eq!(parsed.part_count, 312);
        assert_eq!(parsed.row_count, 1_000_000);
        assert_eq!(parsed.compressed_bytes, 5_242_880);
        assert_eq!(parsed.uncompressed_bytes, 20_971_520);
        assert_eq!(parsed.oldest_part_age_seconds, Some(7200));
        assert_eq!(parsed.youngest_part_age_seconds, Some(60));
        assert_eq!(parsed.min_part_rows, 1);
        assert_eq!(parsed.max_part_rows, 5000);
    }
}

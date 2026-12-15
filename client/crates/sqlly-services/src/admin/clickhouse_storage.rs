//! ClickHouse Storage Studio (`CH-04` & `CH-13`) — read-only inspection of
//! MergeTree partitions, active parts, in-flight merges, table mutations, and
//! per-column compression codecs, paired with a pure codec advisor and
//! review-only maintenance script builders (never auto-executed).

use serde::{Deserialize, Serialize};

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, StudioError, StudioResult};

use crate::admin::clickhouse_health::{
    HEALTH_QUERY_SETTINGS_SUFFIX, cell_bool, cell_f64, cell_string, cell_string_opt, cell_u64,
    is_readonly_settings_rejection, qualified_clickhouse_table, quote_clickhouse_ident,
    sql_string_literal,
};
use crate::query::{QueryEvent, QueryExecutor};

/// Marker comment placed on every Storage Studio read so log queries can
/// exclude diagnostic traffic.
pub const STORAGE_MARKER: &str = "/* sqlly:storage */";

// ---- Typed models ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartitionOverviewRow {
    pub database: String,
    pub table: String,
    pub partition: String,
    pub partition_id: String,
    pub active_parts: u64,
    pub rows: u64,
    pub bytes_on_disk: u64,
    pub data_uncompressed_bytes: u64,
    pub compression_ratio: f64,
    pub marks: u64,
    pub min_time: Option<String>,
    pub max_time: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivePartRow {
    pub database: String,
    pub table: String,
    pub name: String,
    pub part_type: String,
    pub partition_id: String,
    pub rows: u64,
    pub bytes_on_disk: u64,
    pub data_uncompressed_bytes: u64,
    pub marks: u64,
    pub modification_time: String,
    pub disk_name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActiveMergeRow {
    pub database: String,
    pub table: String,
    pub result_part_name: String,
    pub elapsed: f64,
    pub progress: f64,
    pub num_parts: u64,
    pub total_size_bytes_compressed: u64,
    pub rows_read: u64,
    pub rows_written: u64,
    pub memory_usage: u64,
    pub merge_type: String,
    pub merge_algorithm: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MutationMonitorRow {
    pub database: String,
    pub table: String,
    pub mutation_id: String,
    pub command: String,
    pub create_time: String,
    pub parts_to_do: u64,
    pub is_done: bool,
    pub latest_failed_part: String,
    pub latest_fail_time: Option<String>,
    pub latest_fail_reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CodecSuggestion {
    /// Suggested ClickHouse `CODEC(...)` clause, e.g. `CODEC(Delta, ZSTD(1))`.
    pub recommended_codec: String,
    /// Optional column type refinement, e.g. `LowCardinality(String)`.
    pub recommended_type: Option<String>,
    /// Short explanation of why this codec fits the column's type and ratio.
    pub rationale: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnCompressionRow {
    pub database: String,
    pub table: String,
    pub column: String,
    pub column_type: String,
    pub compression_codec: String,
    pub compressed_bytes: u64,
    pub uncompressed_bytes: u64,
    pub compression_ratio: f64,
    /// Percentage (`0.0..=100.0`) of the parent table's total column bytes on disk.
    pub share_of_table_bytes_pct: f64,
    pub suggestion: Option<CodecSuggestion>,
}

// ---- SQL scope helpers -----------------------------------------------------

fn scope_predicates(
    db_col: &str,
    tbl_col: &str,
    database: Option<&str>,
    table: Option<&str>,
    exclude_system_when_unscoped: bool,
) -> Vec<String> {
    let mut preds = Vec::new();
    match database.map(str::trim).filter(|d| !d.is_empty()) {
        Some(db) => preds.push(format!("{db_col} = {}", sql_string_literal(db))),
        None if exclude_system_when_unscoped => preds.push(format!(
            "{db_col} NOT IN ('system', 'INFORMATION_SCHEMA', 'information_schema')"
        )),
        None => {}
    }
    if let Some(tbl) = table.map(str::trim).filter(|t| !t.is_empty()) {
        preds.push(format!("{tbl_col} = {}", sql_string_literal(tbl)));
    }
    preds
}

fn where_from_predicates(preds: &[String]) -> String {
    if preds.is_empty() {
        String::new()
    } else {
        format!("WHERE {} ", preds.join(" AND "))
    }
}

// ---- 1. Partitions Overview ------------------------------------------------

pub fn partitions_overview_sql(
    database: Option<&str>,
    table: Option<&str>,
    limit: usize,
) -> String {
    let mut preds = vec!["active = 1".to_string()];
    preds.extend(scope_predicates("database", "table", database, table, true));
    let where_clause = where_from_predicates(&preds);
    format!(
        "{STORAGE_MARKER} SELECT database, table, partition, partition_id, \
         count() AS active_parts, \
         sum(rows) AS total_rows, \
         sum(bytes_on_disk) AS total_bytes_on_disk, \
         sum(data_uncompressed_bytes) AS total_uncompressed_bytes, \
         if(sum(bytes_on_disk) > 0, round(sum(data_uncompressed_bytes) / sum(bytes_on_disk), 2), 0) AS compression_ratio, \
         sum(marks) AS total_marks, \
         if(min(min_time) = toDateTime(0), NULL, toString(min(min_time))) AS min_part_time, \
         if(max(max_time) = toDateTime(0), NULL, toString(max(max_time))) AS max_part_time \
         FROM system.parts {where_clause}\
         GROUP BY database, table, partition, partition_id \
         ORDER BY total_bytes_on_disk DESC, active_parts DESC LIMIT {}",
        limit.max(1)
    )
}

pub fn parse_partitions_overview(rows: &[Vec<CellValue>]) -> Vec<PartitionOverviewRow> {
    rows.iter()
        .map(|row| PartitionOverviewRow {
            database: cell_string(row, 0),
            table: cell_string(row, 1),
            partition: cell_string(row, 2),
            partition_id: cell_string(row, 3),
            active_parts: cell_u64(row, 4),
            rows: cell_u64(row, 5),
            bytes_on_disk: cell_u64(row, 6),
            data_uncompressed_bytes: cell_u64(row, 7),
            compression_ratio: cell_f64(row, 8),
            marks: cell_u64(row, 9),
            min_time: cell_string_opt(row, 10).filter(|s| !s.is_empty()),
            max_time: cell_string_opt(row, 11).filter(|s| !s.is_empty()),
        })
        .collect()
}

pub async fn fetch_partitions_overview(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    database: Option<&str>,
    table: Option<&str>,
    limit: usize,
) -> StudioResult<Vec<PartitionOverviewRow>> {
    let sql = partitions_overview_sql(database, table, limit);
    let rows = run_storage_select(queries, profile, &sql).await?;
    Ok(parse_partitions_overview(&rows))
}

// ---- 2. Active Parts -------------------------------------------------------

pub fn active_parts_sql(database: Option<&str>, table: Option<&str>, limit: usize) -> String {
    let mut preds = vec!["active = 1".to_string()];
    preds.extend(scope_predicates("database", "table", database, table, true));
    let where_clause = where_from_predicates(&preds);
    format!(
        "{STORAGE_MARKER} SELECT database, table, name, part_type, partition_id, \
         rows, bytes_on_disk, data_uncompressed_bytes, marks, \
         toString(modification_time) AS mod_time, disk_name \
         FROM system.parts {where_clause}\
         ORDER BY bytes_on_disk DESC, modification_time DESC LIMIT {}",
        limit.max(1)
    )
}

pub fn parse_active_parts(rows: &[Vec<CellValue>]) -> Vec<ActivePartRow> {
    rows.iter()
        .map(|row| ActivePartRow {
            database: cell_string(row, 0),
            table: cell_string(row, 1),
            name: cell_string(row, 2),
            part_type: cell_string(row, 3),
            partition_id: cell_string(row, 4),
            rows: cell_u64(row, 5),
            bytes_on_disk: cell_u64(row, 6),
            data_uncompressed_bytes: cell_u64(row, 7),
            marks: cell_u64(row, 8),
            modification_time: cell_string(row, 9),
            disk_name: cell_string(row, 10),
        })
        .collect()
}

pub async fn fetch_active_parts(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    database: Option<&str>,
    table: Option<&str>,
    limit: usize,
) -> StudioResult<Vec<ActivePartRow>> {
    let sql = active_parts_sql(database, table, limit);
    let rows = run_storage_select(queries, profile, &sql).await?;
    Ok(parse_active_parts(&rows))
}

// ---- 3. Active Merges ------------------------------------------------------

pub fn active_merges_sql(database: Option<&str>, table: Option<&str>, limit: usize) -> String {
    let preds = scope_predicates("database", "table", database, table, false);
    let where_clause = where_from_predicates(&preds);
    format!(
        "{STORAGE_MARKER} SELECT database, table, result_part_name, \
         round(elapsed, 2) AS elapsed_sec, round(progress, 4) AS merge_progress, \
         num_parts, total_size_bytes_compressed, rows_read, rows_written, \
         memory_usage, merge_type, merge_algorithm \
         FROM system.merges {where_clause}\
         ORDER BY elapsed DESC LIMIT {}",
        limit.max(1)
    )
}

pub fn parse_active_merges(rows: &[Vec<CellValue>]) -> Vec<ActiveMergeRow> {
    rows.iter()
        .map(|row| ActiveMergeRow {
            database: cell_string(row, 0),
            table: cell_string(row, 1),
            result_part_name: cell_string(row, 2),
            elapsed: cell_f64(row, 3),
            progress: cell_f64(row, 4),
            num_parts: cell_u64(row, 5),
            total_size_bytes_compressed: cell_u64(row, 6),
            rows_read: cell_u64(row, 7),
            rows_written: cell_u64(row, 8),
            memory_usage: cell_u64(row, 9),
            merge_type: cell_string(row, 10),
            merge_algorithm: cell_string(row, 11),
        })
        .collect()
}

pub async fn fetch_active_merges(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    database: Option<&str>,
    table: Option<&str>,
    limit: usize,
) -> StudioResult<Vec<ActiveMergeRow>> {
    let sql = active_merges_sql(database, table, limit);
    let rows = run_storage_select(queries, profile, &sql).await?;
    Ok(parse_active_merges(&rows))
}

// ---- 4. Mutations Monitor --------------------------------------------------

pub fn mutations_monitor_sql(database: Option<&str>, table: Option<&str>, limit: usize) -> String {
    let preds = scope_predicates("database", "table", database, table, false);
    let where_clause = where_from_predicates(&preds);
    format!(
        "{STORAGE_MARKER} SELECT database, table, mutation_id, command, \
         toString(create_time) AS created_at, \
         toUInt64(greatest(parts_to_do, 0)) AS pending_parts, \
         is_done, latest_failed_part, \
         if(latest_fail_time = toDateTime(0), NULL, toString(latest_fail_time)) AS failed_at, \
         latest_fail_reason \
         FROM system.mutations {where_clause}\
         ORDER BY is_done ASC, create_time DESC LIMIT {}",
        limit.max(1)
    )
}

pub fn parse_mutations_monitor(rows: &[Vec<CellValue>]) -> Vec<MutationMonitorRow> {
    rows.iter()
        .map(|row| MutationMonitorRow {
            database: cell_string(row, 0),
            table: cell_string(row, 1),
            mutation_id: cell_string(row, 2),
            command: cell_string(row, 3),
            create_time: cell_string(row, 4),
            parts_to_do: cell_u64(row, 5),
            is_done: cell_bool(row, 6),
            latest_failed_part: cell_string(row, 7),
            latest_fail_time: cell_string_opt(row, 8).filter(|s| !s.is_empty()),
            latest_fail_reason: cell_string(row, 9),
        })
        .collect()
}

pub async fn fetch_mutations(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    database: Option<&str>,
    table: Option<&str>,
    limit: usize,
) -> StudioResult<Vec<MutationMonitorRow>> {
    let sql = mutations_monitor_sql(database, table, limit);
    let rows = run_storage_select(queries, profile, &sql).await?;
    Ok(parse_mutations_monitor(&rows))
}

// ---- 5. Column Compression & Codec Advisor ---------------------------------

pub fn column_compression_sql(database: Option<&str>, table: Option<&str>, limit: usize) -> String {
    let mut preds = vec!["pc.active = 1".to_string()];
    preds.extend(scope_predicates(
        "pc.database",
        "pc.table",
        database,
        table,
        true,
    ));
    let where_clause = where_from_predicates(&preds);
    format!(
        "{STORAGE_MARKER} SELECT pc.database, pc.table, pc.column, pc.type, \
         if(any(c.compression_codec) != '', any(c.compression_codec), 'DEFAULT') AS codec, \
         sum(pc.column_bytes_on_disk) AS compressed_bytes, \
         sum(pc.column_data_uncompressed_bytes) AS uncompressed_bytes, \
         if(sum(pc.column_bytes_on_disk) > 0, round(sum(pc.column_data_uncompressed_bytes) / sum(pc.column_bytes_on_disk), 2), 0) AS compression_ratio, \
         if(sum(sum(pc.column_bytes_on_disk)) OVER (PARTITION BY pc.database, pc.table) > 0, \
            round(sum(pc.column_bytes_on_disk) * 100.0 / sum(sum(pc.column_bytes_on_disk)) OVER (PARTITION BY pc.database, pc.table), 2), \
            0) AS share_of_table_bytes_pct \
         FROM system.parts_columns AS pc \
         LEFT JOIN system.columns AS c ON c.database = pc.database AND c.table = pc.table AND c.name = pc.column \
         {where_clause}\
         GROUP BY pc.database, pc.table, pc.column, pc.type \
         ORDER BY compressed_bytes DESC, uncompressed_bytes DESC LIMIT {}",
        limit.max(1)
    )
}

pub fn parse_column_compression(rows: &[Vec<CellValue>]) -> Vec<ColumnCompressionRow> {
    rows.iter()
        .map(|row| {
            let column_type = cell_string(row, 3);
            let compression_codec = cell_string(row, 4);
            let compressed_bytes = cell_u64(row, 5);
            let uncompressed_bytes = cell_u64(row, 6);
            let suggestion = advise_column_codec(
                &column_type,
                &compression_codec,
                compressed_bytes,
                uncompressed_bytes,
            );
            ColumnCompressionRow {
                database: cell_string(row, 0),
                table: cell_string(row, 1),
                column: cell_string(row, 2),
                column_type,
                compression_codec,
                compressed_bytes,
                uncompressed_bytes,
                compression_ratio: cell_f64(row, 7),
                share_of_table_bytes_pct: cell_f64(row, 8),
                suggestion,
            }
        })
        .collect()
}

pub async fn fetch_column_compression(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    database: Option<&str>,
    table: Option<&str>,
    limit: usize,
) -> StudioResult<Vec<ColumnCompressionRow>> {
    let sql = column_compression_sql(database, table, limit);
    let rows = run_storage_select(queries, profile, &sql).await?;
    Ok(parse_column_compression(&rows))
}

/// Pure column codec advisor based on declared ClickHouse type, current codec,
/// and measured on-disk compression ratio.
pub fn advise_column_codec(
    col_type: &str,
    current_codec: &str,
    compressed_bytes: u64,
    uncompressed_bytes: u64,
) -> Option<CodecSuggestion> {
    if compressed_bytes == 0 || uncompressed_bytes == 0 {
        return None;
    }

    let (base_type, is_low_cardinality, is_nullable) = unwrap_type_wrappers(col_type.trim());
    let codec_upper = current_codec.to_ascii_uppercase();
    let ratio = uncompressed_bytes as f64 / compressed_bytes as f64;

    let has_delta = codec_upper.contains("DELTA") || codec_upper.contains("T64");
    let has_gorilla_or_fpc = codec_upper.contains("GORILLA") || codec_upper.contains("FPC");
    let has_zstd = codec_upper.contains("ZSTD");

    // 1. Timestamps & 64-bit integers without Delta/DoubleDelta/T64.
    let is_temporal_or_wide_int = base_type == "Date"
        || base_type == "Date32"
        || base_type == "DateTime"
        || base_type.starts_with("DateTime(")
        || base_type.starts_with("DateTime64")
        || base_type == "Int64"
        || base_type == "UInt64";
    if is_temporal_or_wide_int && !has_delta && ratio < 4.0 {
        return Some(CodecSuggestion {
            recommended_codec: "CODEC(Delta, ZSTD(1))".to_string(),
            recommended_type: None,
            rationale: format!(
                "Monotonic or sequential `{base_type}` values compress substantially better with delta encoding before ZSTD (current ratio {ratio:.2}x)."
            ),
        });
    }

    // 2. Floating-point gauges/metrics with poor LZ4/default compression.
    let is_float = base_type == "Float64" || base_type == "Float32";
    if is_float && !has_gorilla_or_fpc && !has_zstd && ratio < 2.0 {
        return Some(CodecSuggestion {
            recommended_codec: "CODEC(Gorilla, ZSTD(1))".to_string(),
            recommended_type: None,
            rationale: format!(
                "`{base_type}` column achieves only {ratio:.2}x with `{current_codec}`; `CODEC(Gorilla, ZSTD(1))` (for slowly changing gauge series) or `CODEC(ZSTD(3))` typically shrinks float streams."
            ),
        });
    }

    // 3. String / FixedString columns on LZ4/DEFAULT with < 2x compression.
    let is_string = base_type == "String" || base_type.starts_with("FixedString(");
    if is_string && !has_zstd && ratio < 2.0 {
        let recommended_type = if !is_low_cardinality && base_type == "String" {
            if is_nullable {
                Some("LowCardinality(Nullable(String))".to_string())
            } else {
                Some("LowCardinality(String)".to_string())
            }
        } else {
            None
        };
        return Some(CodecSuggestion {
            recommended_codec: "CODEC(ZSTD(3))".to_string(),
            recommended_type,
            rationale: format!(
                "String column achieves {ratio:.2}x compression under `{current_codec}`; `CODEC(ZSTD(3))` improves text compression, and `LowCardinality` dictionary-encodes columns with < 10,000 distinct values."
            ),
        });
    }

    None
}

fn unwrap_type_wrappers(mut ty: &str) -> (&str, bool, bool) {
    let mut is_low_cardinality = false;
    let mut is_nullable = false;
    loop {
        if let Some(inner) = ty
            .strip_prefix("LowCardinality(")
            .and_then(|s| s.strip_suffix(')'))
        {
            is_low_cardinality = true;
            ty = inner.trim();
            continue;
        }
        if let Some(inner) = ty
            .strip_prefix("Nullable(")
            .and_then(|s| s.strip_suffix(')'))
        {
            is_nullable = true;
            ty = inner.trim();
            continue;
        }
        break;
    }
    (ty, is_low_cardinality, is_nullable)
}

// ---- Reviewed SQL script builders (NEVER auto-executed!) -------------------

/// Script a targeted partition merge (`OPTIMIZE TABLE \`db\`.\`tbl\` PARTITION ID '...' [FINAL];`).
pub fn script_optimize_partition(
    database: &str,
    table: &str,
    partition_id: &str,
    final_merge: bool,
) -> String {
    let table_ref = qualified_clickhouse_table(database, table);
    let pid = sql_string_literal(partition_id);
    let final_kw = if final_merge { " FINAL" } else { "" };
    format!(
        "-- Review carefully: OPTIMIZE rewrites parts on disk and increases I/O load.\n\
         OPTIMIZE TABLE {table_ref} PARTITION ID {pid}{final_kw};\n"
    )
}

/// Script detaching a partition (`ALTER TABLE \`db\`.\`tbl\` DETACH PARTITION ID '...';`).
pub fn script_detach_partition(database: &str, table: &str, partition_id: &str) -> String {
    let table_ref = qualified_clickhouse_table(database, table);
    let pid = sql_string_literal(partition_id);
    format!(
        "-- Review carefully: moves the partition to the `detached/` directory (data remains on disk until dropped).\n\
         ALTER TABLE {table_ref} DETACH PARTITION ID {pid};\n"
    )
}

/// Script permanently dropping a partition (`ALTER TABLE \`db\`.\`tbl\` DROP PARTITION ID '...';`).
pub fn script_drop_partition(database: &str, table: &str, partition_id: &str) -> String {
    let table_ref = qualified_clickhouse_table(database, table);
    let pid = sql_string_literal(partition_id);
    format!(
        "-- DESTRUCTIVE: permanently deletes every row in partition ID {pid} from {table_ref}.\n\
         ALTER TABLE {table_ref} DROP PARTITION ID {pid};\n"
    )
}

/// Script cancelling a stuck/failed mutation (`KILL MUTATION WHERE ...;`).
pub fn script_kill_mutation(database: &str, table: &str, mutation_id: &str) -> String {
    format!(
        "-- Cancels and removes the pending/failed mutation from system.mutations.\n\
         KILL MUTATION WHERE database = {} AND table = {} AND mutation_id = {};\n",
        sql_string_literal(database),
        sql_string_literal(table),
        sql_string_literal(mutation_id)
    )
}

/// Script modifying a column's compression codec (plus optional `OPTIMIZE ... FINAL` comment note
/// explaining that new codecs apply to newly written/merged parts by default).
pub fn script_modify_column_codec(
    database: &str,
    table: &str,
    column: &str,
    column_type: &str,
    codec: &str,
) -> String {
    let table_ref = qualified_clickhouse_table(database, table);
    let col_ref = quote_clickhouse_ident(column);
    let normalized_codec = {
        let trimmed = codec.trim();
        if trimmed.to_ascii_uppercase().starts_with("CODEC(") {
            trimmed.to_string()
        } else {
            format!("CODEC({trimmed})")
        }
    };
    format!(
        "-- New compression codecs apply to newly written and newly merged parts.\n\
         -- Existing parts retain their current codec until compacted per partition.\n\
         ALTER TABLE {table_ref} MODIFY COLUMN {col_ref} {} {normalized_codec};\n",
        column_type.trim()
    )
}

// ---- QueryExecutor runner helper -------------------------------------------

async fn run_storage_select(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
) -> StudioResult<Vec<Vec<CellValue>>> {
    let verdict =
        sqlly_intel::query::safety::classify_select_only_for(DatabaseType::ClickHouse, sql);
    if !verdict.select_only {
        return Err(StudioError::QueryExecution(verdict.reason.unwrap_or_else(
            || "storage inspection query must be read-only".to_string(),
        )));
    }

    let budgeted = format!(
        "{}{}",
        sql.trim().trim_end_matches(';'),
        HEALTH_QUERY_SETTINGS_SUFFIX
    );
    match run_once(queries, profile, &budgeted).await {
        Ok(rows) => Ok(rows),
        Err(err) if is_readonly_settings_rejection(&err.to_string()) => {
            run_once(queries, profile, sql).await
        }
        Err(err) => Err(err),
    }
}

async fn run_once(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    sql: &str,
) -> StudioResult<Vec<Vec<CellValue>>> {
    let effective = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql)?;
    let handle = queries
        .execute_full_values(profile, None, &effective, 128)
        .await?;
    let mut events = handle.events;
    let mut collected = Vec::new();
    while let Some(event) = events.recv().await {
        match event {
            QueryEvent::Rows { index: 0, rows } => collected.extend(rows),
            QueryEvent::Error { message } => return Err(StudioError::QueryExecution(message)),
            QueryEvent::Cancelled => {
                return Err(StudioError::QueryExecution("query cancelled".to_string()));
            }
            QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }
    Ok(collected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_sql_builders_are_marked_bounded_and_escaped() {
        for sql in [
            partitions_overview_sql(Some("db'1"), Some("tbl'1"), 100),
            active_parts_sql(Some("db'1"), Some("tbl'1"), 100),
            active_merges_sql(Some("db'1"), Some("tbl'1"), 100),
            mutations_monitor_sql(Some("db'1"), Some("tbl'1"), 100),
            column_compression_sql(Some("db'1"), Some("tbl'1"), 100),
        ] {
            assert!(sql.starts_with(STORAGE_MARKER), "{sql}");
            assert!(sql.contains("'db''1'"), "{sql}");
            assert!(sql.contains("'tbl''1'"), "{sql}");
            assert!(sql.ends_with("LIMIT 100"), "{sql}");
            let verdict = sqlly_intel::query::safety::classify_select_only_for(
                DatabaseType::ClickHouse,
                &sql,
            );
            assert!(verdict.select_only, "{sql}: {verdict:?}");
        }
    }

    #[test]
    fn codec_advisor_recommends_delta_gorilla_and_zstd() {
        // Monotonic DateTime64 without Delta -> Delta + ZSTD(1)
        let dt = advise_column_codec("DateTime64(3, 'UTC')", "CODEC(LZ4)", 500_000, 1_000_000)
            .expect("expected Delta suggestion");
        assert_eq!(dt.recommended_codec, "CODEC(Delta, ZSTD(1))");

        // Already using Delta -> no nag
        assert!(
            advise_column_codec("DateTime", "CODEC(Delta(4), ZSTD(1))", 500_000, 1_000_000)
                .is_none()
        );

        // Float64 with poor LZ4 ratio -> Gorilla + ZSTD(1)
        let fl = advise_column_codec("Float64", "LZ4", 800_000, 1_000_000)
            .expect("expected Gorilla suggestion");
        assert_eq!(fl.recommended_codec, "CODEC(Gorilla, ZSTD(1))");

        // Nullable(String) with poor LZ4 ratio -> ZSTD(3) + LowCardinality(Nullable(String))
        let st = advise_column_codec("Nullable(String)", "DEFAULT", 700_000, 1_000_000)
            .expect("expected String ZSTD suggestion");
        assert_eq!(st.recommended_codec, "CODEC(ZSTD(3))");
        assert_eq!(
            st.recommended_type.as_deref(),
            Some("LowCardinality(Nullable(String))")
        );
    }

    #[test]
    fn maintenance_script_builders_escape_identifiers_and_partition_ids() {
        let opt = script_optimize_partition("my`db", "my`tbl", "2026'01", true);
        assert!(
            opt.contains("OPTIMIZE TABLE `my``db`.`my``tbl` PARTITION ID '2026''01' FINAL;"),
            "{opt}"
        );
        let det = script_detach_partition("db", "tbl", "all");
        assert!(det.contains("ALTER TABLE `db`.`tbl` DETACH PARTITION ID 'all';"));
        let drp = script_drop_partition("db", "tbl", "all");
        assert!(drp.contains("ALTER TABLE `db`.`tbl` DROP PARTITION ID 'all';"));
        let kill = script_kill_mutation("db'1", "tbl", "mutation_1.txt");
        assert!(
            kill.contains(
                "KILL MUTATION WHERE database = 'db''1' AND table = 'tbl' AND mutation_id = 'mutation_1.txt';"
            ),
            "{kill}"
        );
        let codec = script_modify_column_codec("db", "tbl", "ts", "DateTime", "Delta, ZSTD(1)");
        assert!(
            codec.contains(
                "ALTER TABLE `db`.`tbl` MODIFY COLUMN `ts` DateTime CODEC(Delta, ZSTD(1));"
            ),
            "{codec}"
        );
    }
}

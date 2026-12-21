//! What the Stats tab of a warehouse run says: one block per statement, one
//! row per fact. Each warehouse engine reports its own set of metrics so
//! inapplicable fields (like BigQuery slot time on Snowflake) are omitted
//! instead of shown as "Not reported". A fact the engine *could* report but did
//! not has no value, and is never shown as zero, because zero bytes billed is a
//! claim.

use serde_json::Value;
use sqlly_core::ServerStatistics;
use sqlly_lang::sqlmodel::DatabaseType;

use super::clickhouse_telemetry::format_compact_bytes;
use crate::number_format::{group_digits, millis};

/// Statements kept for one run. A script can have thousands.
pub(super) const MAX_STATEMENTS: usize = 100;

const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;

/// The statements of the latest run, in the order they were first reported.
#[derive(Debug, Clone, Default)]
pub(crate) struct WarehouseRun {
    statements: Vec<ServerStatistics>,
    dropped: usize,
}

impl WarehouseRun {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(super) fn statements(&self) -> &[ServerStatistics] {
        &self.statements
    }

    /// Older statements left out of a long script.
    pub(super) fn dropped(&self) -> usize {
        self.dropped
    }

    /// Take one report. Engines report a statement more than once as more
    /// becomes known, so a report with a known id updates that statement; a
    /// value it leaves out keeps what was reported before.
    pub(super) fn record(&mut self, incoming: ServerStatistics) {
        let known = incoming
            .request_id
            .is_some()
            .then(|| {
                self.statements
                    .iter_mut()
                    .find(|s| s.request_id == incoming.request_id)
            })
            .flatten();
        if let Some(previous) = known {
            *previous = updated(previous, incoming);
            return;
        }
        if self.statements.len() == MAX_STATEMENTS {
            self.statements.remove(0);
            self.dropped += 1;
        }
        self.statements.push(incoming);
    }
}

fn updated(previous: &ServerStatistics, incoming: ServerStatistics) -> ServerStatistics {
    ServerStatistics {
        server_duration_ms: incoming.server_duration_ms.or(previous.server_duration_ms),
        client_duration_ms: incoming.client_duration_ms.or(previous.client_duration_ms),
        queued_ms: incoming.queued_ms.or(previous.queued_ms),
        slot_ms: incoming.slot_ms.or(previous.slot_ms),
        bytes_scanned: incoming.bytes_scanned.or(previous.bytes_scanned),
        bytes_billed: incoming.bytes_billed.or(previous.bytes_billed),
        bytes_spilled: incoming.bytes_spilled.or(previous.bytes_spilled),
        rows_scanned: incoming.rows_scanned.or(previous.rows_scanned),
        rows_written: incoming.rows_written.or(previous.rows_written),
        bytes_written: incoming.bytes_written.or(previous.bytes_written),
        result_rows: incoming.result_rows.or(previous.result_rows),
        result_bytes: incoming.result_bytes.or(previous.result_bytes),
        extents_scanned: incoming.extents_scanned.or(previous.extents_scanned),
        extents_total: incoming.extents_total.or(previous.extents_total),
        partitions_scanned: incoming.partitions_scanned.or(previous.partitions_scanned),
        partitions_total: incoming.partitions_total.or(previous.partitions_total),
        cache_hit: incoming.cache_hit.or(previous.cache_hit),
        compute_name: incoming
            .compute_name
            .clone()
            .or_else(|| previous.compute_name.clone()),
        statement_type: incoming
            .statement_type
            .clone()
            .or_else(|| previous.statement_type.clone()),
        raw_json: if incoming.raw_json.is_empty() {
            previous.raw_json.clone()
        } else {
            incoming.raw_json.clone()
        },
        ..incoming
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fact {
    QueryId,
    StatementType,
    Duration,
    ClientDuration,
    QueueTime,
    CompileTime,
    PlanningTime,
    ExecutionTime,
    LockWaitTime,
    PhotonTime,
    SlotTime,
    BytesScanned,
    BytesBilled,
    EstimatedCost,
    BytesWritten,
    RowsScanned,
    ResultRows,
    Partitions,
    FilesPruned,
    CacheHit,
    BytesSpilled,
    BiEngine,
    Compute,
    ComputeCapacity,
}

impl Fact {
    pub(super) fn label(self) -> String {
        crate::localization::text(match self {
            Self::QueryId => "warehouse.stats.query_id",
            Self::StatementType => "warehouse.stats.statement_type",
            Self::Duration => "warehouse.stats.duration",
            Self::ClientDuration => "warehouse.stats.client_duration",
            Self::QueueTime => "warehouse.stats.queue_time",
            Self::CompileTime => "warehouse.stats.compile_time",
            Self::PlanningTime => "warehouse.stats.planning_time",
            Self::ExecutionTime => "warehouse.stats.execution_time",
            Self::LockWaitTime => "warehouse.stats.lock_wait_time",
            Self::PhotonTime => "warehouse.stats.photon_time",
            Self::SlotTime => "warehouse.stats.slot_time",
            Self::BytesScanned => "warehouse.stats.bytes_scanned",
            Self::BytesBilled => "warehouse.stats.bytes_billed",
            Self::EstimatedCost => "warehouse.stats.estimated_cost",
            Self::BytesWritten => "warehouse.stats.bytes_written",
            Self::RowsScanned => "warehouse.stats.rows_scanned",
            Self::ResultRows => "warehouse.stats.result_rows",
            Self::Partitions => "warehouse.stats.partitions",
            Self::FilesPruned => "warehouse.stats.files_pruned",
            Self::CacheHit => "warehouse.stats.cache_hit",
            Self::BytesSpilled => "warehouse.stats.bytes_spilled",
            Self::BiEngine => "warehouse.stats.bi_engine",
            Self::Compute => "warehouse.stats.compute",
            Self::ComputeCapacity => "warehouse.stats.compute_capacity",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FactValue {
    NotReported,
    Text(String),
    YesNo(bool),
    /// Scanned (or pruned), and the total when it was reported.
    Partitions(u64, Option<u64>),
}

impl FactValue {
    pub(super) fn text(&self) -> String {
        match self {
            Self::NotReported => crate::localization::text("warehouse.stats.not_reported"),
            Self::Text(text) => text.clone(),
            Self::YesNo(true) => crate::localization::text("warehouse.stats.yes"),
            Self::YesNo(false) => crate::localization::text("warehouse.stats.no"),
            Self::Partitions(scanned, None) => group_digits(*scanned),
            Self::Partitions(scanned, Some(total)) => crate::localization::format(
                "warehouse.stats.partitions_value",
                &[
                    ("scanned", &group_digits(*scanned)),
                    ("total", &group_digits(*total)),
                ],
            ),
        }
    }
}

fn text_value(value: Option<String>) -> FactValue {
    value
        .filter(|v| !v.trim().is_empty())
        .map_or(FactValue::NotReported, FactValue::Text)
}

fn bytes_value(value: Option<u64>) -> FactValue {
    text_value(value.map(format_compact_bytes))
}

fn time_value(value: Option<f64>) -> FactValue {
    text_value(value.filter(|ms| ms.is_finite()).map(millis))
}

fn count_value(value: Option<u64>) -> FactValue {
    text_value(value.map(group_digits))
}

fn rows_and_bytes_value(rows: Option<u64>, bytes: Option<u64>) -> FactValue {
    match (rows, bytes) {
        (Some(r), Some(b)) => {
            FactValue::Text(format!("{} ({})", group_digits(r), format_compact_bytes(b)))
        }
        (Some(r), None) => FactValue::Text(group_digits(r)),
        (None, Some(b)) => FactValue::Text(format_compact_bytes(b)),
        (None, None) => FactValue::NotReported,
    }
}

fn written_value(bytes: Option<u64>, rows: Option<u64>) -> FactValue {
    match (bytes, rows) {
        (Some(b), Some(r)) => FactValue::Text(format!(
            "{} ({} rows)",
            format_compact_bytes(b),
            group_digits(r)
        )),
        (Some(b), None) => FactValue::Text(format_compact_bytes(b)),
        (None, Some(r)) => FactValue::Text(format!("{} rows", group_digits(r))),
        (None, None) => FactValue::NotReported,
    }
}

fn partitions_value(scanned: Option<u64>, total: Option<u64>) -> FactValue {
    scanned.map_or(FactValue::NotReported, |s| FactValue::Partitions(s, total))
}

fn cache_value(hit: Option<bool>) -> FactValue {
    hit.map_or(FactValue::NotReported, FactValue::YesNo)
}

fn estimated_cost(bytes_billed: u64, cents_per_tib: u32) -> String {
    if bytes_billed == 0 {
        return "$0.00".to_string();
    }
    let dollars = bytes_billed as f64 / TIB * f64::from(cents_per_tib) / 100.0;
    if dollars < 0.005 {
        "<$0.01".to_string()
    } else {
        format!("${dollars:.2}")
    }
}

fn parse_raw_json(raw_json: &str) -> Option<Value> {
    if raw_json.trim().is_empty() {
        return None;
    }
    serde_json::from_str(raw_json).ok()
}

fn json_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
}

fn extract_bi_engine(raw: Option<&Value>) -> Option<String> {
    let root = raw?;
    let bi = if root["query"]["biEngineStatistics"].is_object() {
        &root["query"]["biEngineStatistics"]
    } else if root["biEngineStatistics"].is_object() {
        &root["biEngineStatistics"]
    } else {
        return None;
    };
    let mode = bi["biEngineMode"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| bi["accelerationMode"].as_str().filter(|s| !s.is_empty()));
    let reasons: Vec<&str> = bi["biEngineReasons"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|reason| {
            reason["code"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| reason["message"].as_str().filter(|s| !s.is_empty()))
        })
        .collect();
    match (mode, reasons.is_empty()) {
        (Some(m), true) => Some(m.to_string()),
        (Some(m), false) => Some(format!("{m} ({})", reasons.join(", "))),
        (None, false) => Some(reasons.join(", ")),
        (None, true) => None,
    }
}

#[derive(Default)]
struct DatabricksRawMetrics {
    photon_total_time_ms: Option<u64>,
    compilation_time_ms: Option<u64>,
    execution_time_ms: Option<u64>,
    result_fetch_time_ms: Option<u64>,
    pruned_files_count: Option<u64>,
    read_files_count: Option<u64>,
}

fn databricks_entry_u64(entry: &Value, field: &str) -> Option<u64> {
    entry
        .get("extracted_metrics")
        .and_then(|m| m.get(field))
        .and_then(json_u64)
        .or_else(|| {
            entry
                .get("metrics")
                .and_then(|m| m.get(field))
                .and_then(json_u64)
        })
}

fn extract_databricks_metrics(raw: Option<&Value>) -> DatabricksRawMetrics {
    let Some(root) = raw else {
        return DatabricksRawMetrics::default();
    };
    let field = |name: &str| -> Option<u64> {
        if let Some(entries) = root.as_array() {
            let values: Vec<u64> = entries
                .iter()
                .filter_map(|e| databricks_entry_u64(e, name))
                .collect();
            (!values.is_empty()).then(|| values.into_iter().sum())
        } else {
            databricks_entry_u64(root, name)
        }
    };
    DatabricksRawMetrics {
        photon_total_time_ms: field("photon_total_time_ms"),
        compilation_time_ms: field("compilation_time_ms"),
        execution_time_ms: field("execution_time_ms"),
        result_fetch_time_ms: field("result_fetch_time_ms"),
        pruned_files_count: field("pruned_files_count"),
        read_files_count: field("read_files_count"),
    }
}

#[derive(Default)]
struct RedshiftRawMetrics {
    compile_time_ms: Option<f64>,
    planning_time_ms: Option<f64>,
    execution_time_ms: Option<f64>,
    lock_wait_time_ms: Option<f64>,
    returned_rows: Option<u64>,
    returned_bytes: Option<u64>,
    compute_capacity: Option<u64>,
}

fn extract_redshift_metrics(raw: Option<&Value>) -> RedshiftRawMetrics {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return RedshiftRawMetrics::default();
    };
    let micros_to_ms = |key: &str| obj.get(key).and_then(json_u64).map(|us| us as f64 / 1000.0);
    let count = |key: &str| obj.get(key).and_then(json_u64);
    RedshiftRawMetrics {
        compile_time_ms: micros_to_ms("compile_time"),
        planning_time_ms: micros_to_ms("planning_time"),
        execution_time_ms: micros_to_ms("execution_time"),
        lock_wait_time_ms: micros_to_ms("lock_wait_time"),
        returned_rows: count("returned_rows"),
        returned_bytes: count("returned_bytes"),
        compute_capacity: count("compute_capacity").filter(|rpu| *rpu > 0),
    }
}

fn snowflake_facts(stats: &ServerStatistics) -> Vec<(Fact, FactValue)> {
    let mut rows = vec![(Fact::QueryId, text_value(stats.request_id.clone()))];
    if stats
        .statement_type
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        rows.push((
            Fact::StatementType,
            text_value(stats.statement_type.clone()),
        ));
    }
    if stats.server_duration_ms.is_some() {
        rows.push((Fact::Duration, time_value(stats.server_duration_ms)));
    } else {
        rows.push((Fact::ClientDuration, time_value(stats.client_duration_ms)));
    }
    if stats.queued_ms.is_some() {
        rows.push((Fact::QueueTime, time_value(stats.queued_ms)));
    }
    if stats.bytes_scanned.is_some() {
        rows.push((Fact::BytesScanned, bytes_value(stats.bytes_scanned)));
    }
    if stats.rows_scanned.is_some() {
        rows.push((Fact::RowsScanned, count_value(stats.rows_scanned)));
    }
    if stats.result_rows.is_some() || stats.result_bytes.is_some() {
        rows.push((
            Fact::ResultRows,
            rows_and_bytes_value(stats.result_rows, stats.result_bytes),
        ));
    }
    if stats.bytes_written.is_some() || stats.rows_written.is_some() {
        rows.push((
            Fact::BytesWritten,
            written_value(stats.bytes_written, stats.rows_written),
        ));
    }
    rows.push((
        Fact::Partitions,
        partitions_value(stats.partitions_scanned, stats.partitions_total),
    ));
    rows.push((Fact::CacheHit, cache_value(stats.cache_hit)));
    rows.push((Fact::BytesSpilled, bytes_value(stats.bytes_spilled)));
    rows.push((Fact::Compute, text_value(stats.compute_name.clone())));
    rows
}

fn bigquery_facts(stats: &ServerStatistics, cents_per_tib: Option<u32>) -> Vec<(Fact, FactValue)> {
    let raw = parse_raw_json(&stats.raw_json);
    let mut rows = vec![
        (Fact::QueryId, text_value(stats.request_id.clone())),
        (
            Fact::StatementType,
            text_value(stats.statement_type.clone()),
        ),
    ];
    if stats.server_duration_ms.is_some() || stats.client_duration_ms.is_none() {
        rows.push((Fact::Duration, time_value(stats.server_duration_ms)));
    } else {
        rows.push((Fact::ClientDuration, time_value(stats.client_duration_ms)));
    }
    rows.push((Fact::QueueTime, time_value(stats.queued_ms)));
    rows.push((
        Fact::SlotTime,
        time_value(stats.slot_ms.map(|ms| ms as f64)),
    ));
    rows.push((Fact::BytesScanned, bytes_value(stats.bytes_scanned)));
    rows.push((Fact::BytesBilled, bytes_value(stats.bytes_billed)));
    if let (Some(billed), Some(cents)) = (stats.bytes_billed, cents_per_tib) {
        rows.push((
            Fact::EstimatedCost,
            FactValue::Text(estimated_cost(billed, cents)),
        ));
    }
    if stats.partitions_scanned.is_some() {
        rows.push((
            Fact::Partitions,
            partitions_value(stats.partitions_scanned, stats.partitions_total),
        ));
    }
    rows.push((Fact::CacheHit, cache_value(stats.cache_hit)));
    rows.push((Fact::BytesSpilled, bytes_value(stats.bytes_spilled)));
    if let Some(bi_engine) = extract_bi_engine(raw.as_ref()) {
        rows.push((Fact::BiEngine, FactValue::Text(bi_engine)));
    }
    rows.push((Fact::Compute, text_value(stats.compute_name.clone())));
    rows
}

fn databricks_facts(stats: &ServerStatistics) -> Vec<(Fact, FactValue)> {
    let raw = parse_raw_json(&stats.raw_json);
    let extra = extract_databricks_metrics(raw.as_ref());
    let mut rows = vec![
        (Fact::QueryId, text_value(stats.request_id.clone())),
        (
            Fact::StatementType,
            text_value(stats.statement_type.clone()),
        ),
        (Fact::Duration, time_value(stats.server_duration_ms)),
    ];
    if stats.client_duration_ms.is_some() {
        rows.push((Fact::ClientDuration, time_value(stats.client_duration_ms)));
    }
    if stats.queued_ms.is_some() {
        rows.push((Fact::QueueTime, time_value(stats.queued_ms)));
    }
    if let Some(compile_ms) = extra.compilation_time_ms {
        rows.push((Fact::CompileTime, time_value(Some(compile_ms as f64))));
    }
    if let Some(exec_ms) = extra.execution_time_ms {
        let value = match extra.result_fetch_time_ms {
            Some(fetch_ms) if fetch_ms > 0 => FactValue::Text(format!(
                "{} (fetch: {})",
                millis(exec_ms as f64),
                millis(fetch_ms as f64)
            )),
            _ => time_value(Some(exec_ms as f64)),
        };
        rows.push((Fact::ExecutionTime, value));
    }
    if let Some(photon_ms) = extra.photon_total_time_ms {
        let value = match extra.execution_time_ms {
            Some(exec_ms) if exec_ms > 0 => {
                let pct = (photon_ms as f64 / exec_ms as f64) * 100.0;
                FactValue::Text(format!("{} ({pct:.0}%)", millis(photon_ms as f64)))
            }
            _ => time_value(Some(photon_ms as f64)),
        };
        rows.push((Fact::PhotonTime, value));
    }
    rows.push((Fact::BytesScanned, bytes_value(stats.bytes_scanned)));
    if stats.rows_scanned.is_some() {
        rows.push((Fact::RowsScanned, count_value(stats.rows_scanned)));
    }
    if stats.result_rows.is_some() || stats.result_bytes.is_some() {
        rows.push((
            Fact::ResultRows,
            rows_and_bytes_value(stats.result_rows, stats.result_bytes),
        ));
    }
    if stats.bytes_written.is_some() {
        rows.push((Fact::BytesWritten, bytes_value(stats.bytes_written)));
    }
    if stats.partitions_scanned.is_some() {
        rows.push((
            Fact::Partitions,
            partitions_value(stats.partitions_scanned, stats.partitions_total),
        ));
    }
    let read_files = extra.read_files_count.or(stats.extents_scanned);
    let pruned_files =
        extra
            .pruned_files_count
            .or_else(|| match (stats.extents_total, stats.extents_scanned) {
                (Some(total), Some(read)) => Some(total.saturating_sub(read)),
                _ => None,
            });
    if let Some(pruned) = pruned_files {
        let total = read_files.map(|read| pruned.saturating_add(read));
        rows.push((Fact::FilesPruned, FactValue::Partitions(pruned, total)));
    }
    rows.push((Fact::CacheHit, cache_value(stats.cache_hit)));
    rows.push((Fact::BytesSpilled, bytes_value(stats.bytes_spilled)));
    if stats
        .compute_name
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        rows.push((Fact::Compute, text_value(stats.compute_name.clone())));
    }
    rows
}

fn redshift_facts(stats: &ServerStatistics) -> Vec<(Fact, FactValue)> {
    let raw = parse_raw_json(&stats.raw_json);
    let extra = extract_redshift_metrics(raw.as_ref());
    let mut rows = vec![
        (Fact::QueryId, text_value(stats.request_id.clone())),
        (
            Fact::StatementType,
            text_value(stats.statement_type.clone()),
        ),
    ];
    if stats.server_duration_ms.is_some() {
        rows.push((Fact::Duration, time_value(stats.server_duration_ms)));
    } else {
        rows.push((Fact::ClientDuration, time_value(stats.client_duration_ms)));
    }
    rows.push((Fact::QueueTime, time_value(stats.queued_ms)));
    if extra.compile_time_ms.is_some() {
        rows.push((Fact::CompileTime, time_value(extra.compile_time_ms)));
    }
    if extra.planning_time_ms.is_some() {
        rows.push((Fact::PlanningTime, time_value(extra.planning_time_ms)));
    }
    if extra.execution_time_ms.is_some() {
        rows.push((Fact::ExecutionTime, time_value(extra.execution_time_ms)));
    }
    if extra.lock_wait_time_ms.is_some() {
        rows.push((Fact::LockWaitTime, time_value(extra.lock_wait_time_ms)));
    }
    if stats.bytes_scanned.is_some() {
        rows.push((Fact::BytesScanned, bytes_value(stats.bytes_scanned)));
    }
    if stats.rows_scanned.is_some() {
        rows.push((Fact::RowsScanned, count_value(stats.rows_scanned)));
    }
    let result_rows = stats.result_rows.or(extra.returned_rows);
    let result_bytes = stats.result_bytes.or(extra.returned_bytes);
    if result_rows.is_some() || result_bytes.is_some() {
        rows.push((
            Fact::ResultRows,
            rows_and_bytes_value(result_rows, result_bytes),
        ));
    }
    rows.push((Fact::CacheHit, cache_value(stats.cache_hit)));
    rows.push((Fact::BytesSpilled, bytes_value(stats.bytes_spilled)));
    let compute_text = match (
        stats
            .compute_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        extra.compute_capacity,
    ) {
        (Some(name), Some(rpu)) if !name.contains("RPU") => Some(format!("{name} ({rpu} RPU)")),
        (Some(name), _) => Some(name.to_string()),
        (None, Some(rpu)) => Some(format!("{rpu} RPU")),
        (None, None) => None,
    };
    rows.push((Fact::Compute, text_value(compute_text)));
    if let Some(rpu) = extra.compute_capacity {
        rows.push((Fact::ComputeCapacity, FactValue::Text(format!("{rpu} RPU"))));
    }
    rows
}

fn generic_facts(stats: &ServerStatistics) -> Vec<(Fact, FactValue)> {
    vec![
        (Fact::QueryId, text_value(stats.request_id.clone())),
        (
            Fact::StatementType,
            text_value(stats.statement_type.clone()),
        ),
        (Fact::Duration, time_value(stats.server_duration_ms)),
        (Fact::QueueTime, time_value(stats.queued_ms)),
        (
            Fact::SlotTime,
            time_value(stats.slot_ms.map(|ms| ms as f64)),
        ),
        (Fact::BytesScanned, bytes_value(stats.bytes_scanned)),
        (Fact::BytesBilled, bytes_value(stats.bytes_billed)),
        (
            Fact::Partitions,
            partitions_value(stats.partitions_scanned, stats.partitions_total),
        ),
        (Fact::CacheHit, cache_value(stats.cache_hit)),
        (Fact::BytesSpilled, bytes_value(stats.bytes_spilled)),
        (Fact::Compute, text_value(stats.compute_name.clone())),
    ]
}

/// Engine-aware rows for one statement.
pub(super) fn facts_for(
    db: Option<DatabaseType>,
    stats: &ServerStatistics,
    cents_per_tib: Option<u32>,
) -> Vec<(Fact, FactValue)> {
    match db {
        Some(DatabaseType::Snowflake) => snowflake_facts(stats),
        Some(DatabaseType::BigQuery) => bigquery_facts(stats, cents_per_tib),
        Some(DatabaseType::Databricks) => databricks_facts(stats),
        Some(DatabaseType::Redshift) => redshift_facts(stats),
        _ => generic_facts(stats),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(rows: &[(Fact, FactValue)], fact: Fact) -> Option<&FactValue> {
        rows.iter().find(|(f, _)| *f == fact).map(|(_, v)| v)
    }

    fn with_id(id: &str) -> ServerStatistics {
        ServerStatistics {
            request_id: Some(id.into()),
            ..Default::default()
        }
    }

    #[test]
    fn unreported_values_are_never_zero() {
        let rows = facts_for(None, &ServerStatistics::default(), None);
        assert_eq!(rows.len(), 11);
        assert!(rows.iter().all(|(_, v)| *v == FactValue::NotReported));
    }

    #[test]
    fn a_reported_zero_stays_a_zero() {
        let stats = ServerStatistics {
            bytes_billed: Some(0),
            partitions_scanned: Some(0),
            cache_hit: Some(false),
            ..Default::default()
        };
        let rows = facts_for(None, &stats, None);
        assert_eq!(
            find(&rows, Fact::BytesBilled),
            Some(&FactValue::Text("0 B".into()))
        );
        assert_eq!(
            find(&rows, Fact::Partitions),
            Some(&FactValue::Partitions(0, None))
        );
        assert_eq!(find(&rows, Fact::CacheHit), Some(&FactValue::YesNo(false)));
        assert_eq!(
            find(&rows, Fact::BytesScanned),
            Some(&FactValue::NotReported)
        );
    }

    #[test]
    fn a_total_without_a_scanned_count_is_not_a_partition_figure() {
        let stats = ServerStatistics {
            partitions_total: Some(9),
            ..Default::default()
        };
        let rows = facts_for(None, &stats, None);
        assert_eq!(find(&rows, Fact::Partitions), Some(&FactValue::NotReported));
    }

    #[test]
    fn a_later_report_fills_in_and_keeps_what_was_known() {
        let mut run = WarehouseRun::default();
        run.record(ServerStatistics {
            bytes_scanned: Some(10),
            compute_name: Some("WH".into()),
            ..with_id("q1")
        });
        run.record(ServerStatistics {
            bytes_scanned: Some(20),
            bytes_billed: Some(30),
            ..with_id("q1")
        });
        let [only] = run.statements() else {
            panic!("one statement expected");
        };
        assert_eq!(only.bytes_scanned, Some(20));
        assert_eq!(only.bytes_billed, Some(30));
        assert_eq!(only.compute_name.as_deref(), Some("WH"));
    }

    #[test]
    fn statements_without_an_id_are_not_merged() {
        let mut run = WarehouseRun::default();
        run.record(with_id("q1"));
        run.record(with_id("q2"));
        run.record(ServerStatistics::default());
        run.record(ServerStatistics::default());
        assert_eq!(run.statements().len(), 4);
    }

    #[test]
    fn a_long_script_keeps_the_last_statements_and_counts_the_rest() {
        let mut run = WarehouseRun::default();
        for n in 0..MAX_STATEMENTS + 3 {
            run.record(with_id(&n.to_string()));
        }
        assert_eq!(run.statements().len(), MAX_STATEMENTS);
        assert_eq!(run.dropped(), 3);
        assert_eq!(run.statements()[0].request_id.as_deref(), Some("3"));
        run.clear();
        assert!(run.statements().is_empty() && run.dropped() == 0);
    }

    #[test]
    fn snowflake_uses_client_duration_and_omits_bigquery_facts() {
        let stats = ServerStatistics {
            request_id: Some("01b2c3".into()),
            client_duration_ms: Some(420.0),
            result_rows: Some(1_250),
            result_bytes: Some(49_152),
            rows_written: Some(12),
            partitions_scanned: Some(3),
            partitions_total: Some(10),
            cache_hit: Some(false),
            bytes_spilled: Some(0),
            compute_name: Some("COMPUTE_WH".into()),
            ..Default::default()
        };
        let rows = facts_for(Some(DatabaseType::Snowflake), &stats, None);
        assert!(find(&rows, Fact::SlotTime).is_none());
        assert!(find(&rows, Fact::BytesBilled).is_none());
        assert!(find(&rows, Fact::Duration).is_none());
        assert!(matches!(
            find(&rows, Fact::ClientDuration),
            Some(FactValue::Text(_))
        ));
        assert_eq!(
            find(&rows, Fact::ResultRows),
            Some(&FactValue::Text("1,250 (48.0 KiB)".into()))
        );
        assert_eq!(
            find(&rows, Fact::BytesWritten),
            Some(&FactValue::Text("12 rows".into()))
        );
        assert_eq!(
            find(&rows, Fact::Partitions),
            Some(&FactValue::Partitions(3, Some(10)))
        );
        assert_eq!(
            find(&rows, Fact::Compute),
            Some(&FactValue::Text("COMPUTE_WH".into()))
        );
    }

    #[test]
    fn bigquery_shows_slot_time_cost_and_bi_engine() {
        let gib = 1024 * 1024 * 1024;
        let stats = ServerStatistics {
            request_id: Some("job_123".into()),
            statement_type: Some("SELECT".into()),
            server_duration_ms: Some(850.0),
            slot_ms: Some(4_200),
            bytes_scanned: Some(512 * gib),
            bytes_billed: Some(512 * gib),
            cache_hit: Some(false),
            bytes_spilled: Some(0),
            compute_name: Some("BI Engine (PARTIAL: INPUT_TOO_LARGE)".into()),
            raw_json: serde_json::json!({
                "query": {
                    "biEngineStatistics": {
                        "biEngineMode": "PARTIAL",
                        "biEngineReasons": [{ "code": "INPUT_TOO_LARGE", "message": "too big" }]
                    }
                }
            })
            .to_string(),
            ..Default::default()
        };
        let rows = facts_for(Some(DatabaseType::BigQuery), &stats, Some(625));
        assert!(find(&rows, Fact::SlotTime).is_some());
        assert_eq!(
            find(&rows, Fact::BytesBilled),
            Some(&FactValue::Text("512.00 GiB".into()))
        );
        assert_eq!(
            find(&rows, Fact::EstimatedCost),
            Some(&FactValue::Text("$3.12".into()))
        );
        assert_eq!(
            find(&rows, Fact::BiEngine),
            Some(&FactValue::Text("PARTIAL (INPUT_TOO_LARGE)".into()))
        );
        assert!(find(&rows, Fact::PhotonTime).is_none());
    }

    #[test]
    fn databricks_extracts_photon_timings_and_pruned_files() {
        let stats = ServerStatistics {
            request_id: Some("dbx-q1".into()),
            statement_type: Some("SELECT".into()),
            server_duration_ms: Some(1_500.0),
            client_duration_ms: Some(1_650.0),
            bytes_scanned: Some(1024 * 1024),
            rows_scanned: Some(50_000),
            result_rows: Some(100),
            bytes_written: Some(2048),
            cache_hit: Some(false),
            raw_json: serde_json::json!({
                "metrics": {
                    "photon_total_time_ms": 800,
                    "compilation_time_ms": 120,
                    "execution_time_ms": 1000,
                    "result_fetch_time_ms": 250,
                    "pruned_files_count": 80,
                    "read_files_count": 20
                }
            })
            .to_string(),
            ..Default::default()
        };
        let rows = facts_for(Some(DatabaseType::Databricks), &stats, None);
        assert!(find(&rows, Fact::SlotTime).is_none());
        assert!(find(&rows, Fact::BytesBilled).is_none());
        assert!(find(&rows, Fact::CompileTime).is_some());
        assert!(find(&rows, Fact::ClientDuration).is_some());
        let Some(FactValue::Text(exec)) = find(&rows, Fact::ExecutionTime) else {
            panic!("expected ExecutionTime");
        };
        assert!(exec.contains("fetch:"), "expected fetch time in {exec}");
        let Some(FactValue::Text(photon)) = find(&rows, Fact::PhotonTime) else {
            panic!("expected PhotonTime");
        };
        assert!(
            photon.contains("80%"),
            "expected photon percentage in {photon}"
        );
        assert_eq!(
            find(&rows, Fact::FilesPruned),
            Some(&FactValue::Partitions(80, Some(100)))
        );
        assert_eq!(
            find(&rows, Fact::RowsScanned),
            Some(&FactValue::Text("50,000".into()))
        );
        assert_eq!(
            find(&rows, Fact::ResultRows),
            Some(&FactValue::Text("100".into()))
        );
        assert_eq!(
            find(&rows, Fact::BytesWritten),
            Some(&FactValue::Text("2.0 KiB".into()))
        );
    }

    #[test]
    fn redshift_extracts_phase_timings_and_omits_bigquery_facts() {
        let stats = ServerStatistics {
            request_id: Some("9001".into()),
            statement_type: Some("SELECT".into()),
            server_duration_ms: Some(120.0),
            queued_ms: Some(5.0),
            result_rows: Some(42),
            result_bytes: Some(4096),
            bytes_spilled: Some(1024 * 1024),
            cache_hit: Some(false),
            compute_name: Some("serverless".into()),
            raw_json: serde_json::json!({
                "compile_time": "15000",
                "planning_time": "8000",
                "execution_time": "92000",
                "lock_wait_time": "5000"
            })
            .to_string(),
            ..Default::default()
        };
        let rows = facts_for(Some(DatabaseType::Redshift), &stats, None);
        assert!(find(&rows, Fact::SlotTime).is_none());
        assert!(find(&rows, Fact::BytesBilled).is_none());
        assert!(find(&rows, Fact::CompileTime).is_some());
        assert!(find(&rows, Fact::PlanningTime).is_some());
        assert!(find(&rows, Fact::ExecutionTime).is_some());
        assert!(find(&rows, Fact::LockWaitTime).is_some());
        assert_eq!(
            find(&rows, Fact::ResultRows),
            Some(&FactValue::Text("42 (4.0 KiB)".into()))
        );
        assert_eq!(
            find(&rows, Fact::BytesSpilled),
            Some(&FactValue::Text("1.0 MiB".into()))
        );
    }

    #[test]
    fn redshift_surfaces_serverless_rpu_compute_capacity() {
        let stats = ServerStatistics {
            request_id: Some("9001".into()),
            compute_name: Some("SERVERLESS".into()),
            raw_json: serde_json::json!({
                "compute_capacity": 128
            })
            .to_string(),
            ..Default::default()
        };
        let rows = facts_for(Some(DatabaseType::Redshift), &stats, None);
        assert_eq!(
            find(&rows, Fact::Compute),
            Some(&FactValue::Text("SERVERLESS (128 RPU)".into()))
        );
        assert_eq!(
            find(&rows, Fact::ComputeCapacity),
            Some(&FactValue::Text("128 RPU".into()))
        );
    }
}

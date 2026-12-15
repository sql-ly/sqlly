//! ClickHouse Benchmark Lab (`CH-08`, §6.3) — interleaved A/B read-only query
//! benchmarking with warmup runs, wall & server timing percentiles (p50/p95/min/max),
//! scanned rows/bytes, peak memory, speedup factor, and an order-insensitive
//! multiset row-hash equivalence check.

use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use sqlly_core::{CellValue, ConnectionProfile, ServerStatistics, StudioError, StudioResult};

use crate::query::{QueryEvent, QueryExecutor};

/// Hard safety ceiling on warmup iterations per query.
pub const MAX_WARMUP_RUNS: usize = 5;

/// Hard safety ceiling on measured iterations per query.
pub const MAX_MEASURED_RUNS: usize = 20;

/// Configuration for an A/B query benchmark run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkConfig {
    pub warmup_runs: usize,
    pub measured_runs: usize,
}

impl Default for BenchmarkConfig {
    fn default() -> Self {
        Self {
            warmup_runs: 1,
            measured_runs: 5,
        }
    }
}

impl BenchmarkConfig {
    /// Clamp `warmup_runs` to `0..=5` and `measured_runs` to `1..=20`.
    pub fn clamped(self) -> Self {
        Self {
            warmup_runs: self.warmup_runs.min(MAX_WARMUP_RUNS),
            measured_runs: self.measured_runs.clamp(1, MAX_MEASURED_RUNS),
        }
    }
}

/// Measurements captured for a single execution of one query variant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkSample {
    pub iteration: usize,
    pub wall_duration_ms: f64,
    pub server_duration_ms: Option<f64>,
    pub rows_scanned: Option<u64>,
    pub bytes_scanned: Option<u64>,
    pub peak_memory_bytes: Option<u64>,
    pub row_count: u64,
    /// Order-insensitive 128-bit multiset checksum folded to `u64` for display.
    pub result_checksum: u64,
}

/// Aggregated timing, resource, and result-consistency summary for one query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkSeriesSummary {
    pub label: String,
    pub sql: String,
    pub runs: usize,
    pub samples: Vec<BenchmarkSample>,
    pub wall_min_ms: f64,
    pub wall_p50_ms: f64,
    pub wall_p95_ms: f64,
    pub wall_max_ms: f64,
    pub wall_mean_ms: f64,
    pub server_min_ms: Option<f64>,
    pub server_p50_ms: Option<f64>,
    pub server_p95_ms: Option<f64>,
    pub server_max_ms: Option<f64>,
    pub mean_rows_scanned: Option<f64>,
    pub mean_bytes_scanned: Option<f64>,
    pub peak_memory_bytes: Option<u64>,
    pub row_count: u64,
    pub result_checksum: u64,
    /// True when every measured iteration returned the exact same row count and
    /// multiset row checksum.
    pub consistent_across_runs: bool,
}

/// Full comparison between baseline (`A`) and candidate (`B`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkComparison {
    pub config: BenchmarkConfig,
    pub a: BenchmarkSeriesSummary,
    pub b: BenchmarkSeriesSummary,
    /// True when A and B produced identical row counts and order-insensitive
    /// multiset row checksums across all measured runs.
    pub equivalent_results: bool,
    /// `a.wall_p50_ms / b.wall_p50_ms` (`> 1.0` means B is faster than A).
    pub wall_speedup_factor: f64,
    /// `a.server_p50_ms / b.server_p50_ms` when server timing was reported.
    pub server_speedup_factor: Option<f64>,
}

/// Validate that a benchmark SQL query is strictly a single read-only SELECT
/// with no mutating verbs or server-side side-effect artifacts.
pub fn validate_benchmark_query(
    db: sqlly_core::DatabaseType,
    label: &str,
    sql: &str,
) -> StudioResult<()> {
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        return Err(StudioError::QueryExecution(format!(
            "benchmark query {label:?} is empty"
        )));
    }
    let classification = sqlly_intel::query::safety::classify_select_only_for(db, trimmed);
    if !classification.select_only {
        return Err(StudioError::QueryExecution(format!(
            "benchmark query {label:?} rejected (read-only queries only): {}",
            classification
                .reason
                .unwrap_or_else(|| "not a SELECT statement".to_string())
        )));
    }
    if let Some(violation) = sqlly_intel::query::safety::read_only_violation(db, trimmed) {
        return Err(StudioError::QueryExecution(format!(
            "benchmark query {label:?} rejected: {}",
            violation.message()
        )));
    }
    if let Some(artifact) = sqlly_intel::query::safety::find_dangerous_artifact_for(db, trimmed) {
        return Err(StudioError::QueryExecution(format!(
            "benchmark query {label:?} rejected (unsafe artifact {:?})",
            artifact
        )));
    }
    if !sqlly_intel::query::safety::is_single_statement_for(db, trimmed) {
        return Err(StudioError::QueryExecution(format!(
            "benchmark query {label:?} must be a single SELECT statement"
        )));
    }
    Ok(())
}

/// Run an interleaved A/B read-only query benchmark (`A_w1, B_w1, ...` warmups
/// followed by `A_1, B_1, A_2, B_2, ...` measured runs) to eliminate cache and
/// thermal bias.
#[allow(clippy::too_many_arguments)]
pub async fn run_query_benchmark(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    label_a: &str,
    sql_a: &str,
    label_b: &str,
    sql_b: &str,
    config: &BenchmarkConfig,
    cancel: Option<&AtomicBool>,
) -> StudioResult<BenchmarkComparison> {
    let db = profile.database_type;
    validate_benchmark_query(db, label_a, sql_a)?;
    validate_benchmark_query(db, label_b, sql_b)?;

    let effective_a = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql_a)?;
    let effective_b = sqlly_intel::query::safety::apply_connection_policy_for(profile, sql_b)?;

    let cfg = config.clamped();

    // Interleaved warmup runs.
    for _ in 0..cfg.warmup_runs {
        check_cancel(cancel)?;
        let _ = execute_single_run(queries, profile, &effective_a, 0, cancel).await?;
        check_cancel(cancel)?;
        let _ = execute_single_run(queries, profile, &effective_b, 0, cancel).await?;
    }

    // Interleaved measured runs: A1, B1, A2, B2, ...
    let mut samples_a = Vec::with_capacity(cfg.measured_runs);
    let mut hashes_a = Vec::with_capacity(cfg.measured_runs);
    let mut samples_b = Vec::with_capacity(cfg.measured_runs);
    let mut hashes_b = Vec::with_capacity(cfg.measured_runs);

    for idx in 0..cfg.measured_runs {
        let iter_num = idx + 1;
        check_cancel(cancel)?;
        let (sample_a, hash_a) =
            execute_single_run(queries, profile, &effective_a, iter_num, cancel).await?;
        samples_a.push(sample_a);
        hashes_a.push(hash_a);

        check_cancel(cancel)?;
        let (sample_b, hash_b) =
            execute_single_run(queries, profile, &effective_b, iter_num, cancel).await?;
        samples_b.push(sample_b);
        hashes_b.push(hash_b);
    }

    let summary_a = summarize_series(label_a, sql_a, samples_a, &hashes_a);
    let summary_b = summarize_series(label_b, sql_b, samples_b, &hashes_b);

    let equivalent_results = summary_a.consistent_across_runs
        && summary_b.consistent_across_runs
        && summary_a.row_count == summary_b.row_count
        && hashes_a.first() == hashes_b.first();

    let wall_speedup_factor = if summary_b.wall_p50_ms > 0.0 {
        summary_a.wall_p50_ms / summary_b.wall_p50_ms
    } else {
        1.0
    };
    let server_speedup_factor = match (summary_a.server_p50_ms, summary_b.server_p50_ms) {
        (Some(a_ms), Some(b_ms)) if b_ms > 0.0 => Some(a_ms / b_ms),
        _ => None,
    };

    Ok(BenchmarkComparison {
        config: cfg,
        a: summary_a,
        b: summary_b,
        equivalent_results,
        wall_speedup_factor,
        server_speedup_factor,
    })
}

fn check_cancel(cancel: Option<&AtomicBool>) -> StudioResult<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(StudioError::QueryExecution(
            "benchmark cancelled".to_string(),
        ));
    }
    Ok(())
}

async fn execute_single_run(
    queries: &dyn QueryExecutor,
    profile: &ConnectionProfile,
    effective_sql: &str,
    iteration: usize,
    cancel: Option<&AtomicBool>,
) -> StudioResult<(BenchmarkSample, u128)> {
    let start = Instant::now();
    let handle = queries
        .execute_full_values(profile, None, effective_sql, 256)
        .await?;
    let task_id = handle.task_id;
    let mut events = handle.events;

    let mut row_count = 0u64;
    let mut multiset_hash = 0u128;
    let mut stats: Option<ServerStatistics> = None;

    while let Some(event) = events.recv().await {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            let _ = queries.cancel(&task_id).await;
            return Err(StudioError::QueryExecution(
                "benchmark cancelled".to_string(),
            ));
        }
        match event {
            QueryEvent::Rows { rows, .. } => {
                for row in &rows {
                    row_count = row_count.saturating_add(1);
                    multiset_hash = multiset_hash.wrapping_add(hash_row_128(row));
                }
            }
            QueryEvent::ServerStatistics { statistics } => {
                stats = Some(*statistics);
            }
            QueryEvent::Error { message } => {
                return Err(StudioError::QueryExecution(message));
            }
            QueryEvent::Cancelled => {
                return Err(StudioError::QueryExecution(
                    "benchmark query cancelled".to_string(),
                ));
            }
            QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }

    let wall_duration_ms = start.elapsed().as_secs_f64() * 1_000.0;
    let folded_checksum = (multiset_hash as u64) ^ ((multiset_hash >> 64) as u64);

    let sample = BenchmarkSample {
        iteration,
        wall_duration_ms,
        server_duration_ms: stats.as_ref().and_then(|s| s.server_duration_ms),
        rows_scanned: stats.as_ref().and_then(|s| s.rows_scanned),
        bytes_scanned: stats.as_ref().and_then(|s| s.bytes_scanned),
        peak_memory_bytes: stats.as_ref().and_then(|s| s.peak_memory_bytes),
        row_count,
        result_checksum: folded_checksum,
    };
    Ok((sample, multiset_hash))
}

/// Order-insensitive multiset checksum over a result set: each row's typed cells
/// are hashed with SHA-256 to 128 bits and summed mod `2^128` so row ordering
/// differences never cause false mismatches while duplicate rows never cancel out.
pub fn multiset_rows_checksum(rows: &[Vec<CellValue>]) -> u128 {
    rows.iter()
        .fold(0u128, |acc, row| acc.wrapping_add(hash_row_128(row)))
}

fn hash_row_128(row: &[CellValue]) -> u128 {
    let mut hasher = Sha256::new();
    hasher.update((row.len() as u64).to_le_bytes());
    for cell in row {
        match cell {
            CellValue::Null => {
                hasher.update([0u8]);
            }
            CellValue::Bool(b) => {
                hasher.update([1u8, u8::from(*b)]);
            }
            CellValue::I64(n) => {
                hasher.update([2u8]);
                hasher.update(n.to_le_bytes());
            }
            CellValue::F64(f) => {
                hasher.update([3u8]);
                // Canonicalize -0.0 and NaN so IEEE-754 quirks don't break equivalence.
                let bits = if f.is_nan() {
                    f64::NAN.to_bits()
                } else if *f == 0.0 {
                    0.0f64.to_bits()
                } else {
                    f.to_bits()
                };
                hasher.update(bits.to_le_bytes());
            }
            CellValue::String(s) => {
                hasher.update([4u8]);
                hasher.update((s.len() as u64).to_le_bytes());
                hasher.update(s.as_bytes());
            }
            CellValue::Bytes(bytes) => {
                hasher.update([5u8]);
                hasher.update((bytes.len() as u64).to_le_bytes());
                hasher.update(bytes);
            }
        }
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    u128::from_le_bytes(bytes)
}

fn summarize_series(
    label: &str,
    sql: &str,
    samples: Vec<BenchmarkSample>,
    hashes: &[u128],
) -> BenchmarkSeriesSummary {
    let runs = samples.len();
    let mut walls: Vec<f64> = samples.iter().map(|s| s.wall_duration_ms).collect();
    walls.sort_by(|a, b| a.total_cmp(b));

    let wall_min_ms = walls.first().copied().unwrap_or(0.0);
    let wall_max_ms = walls.last().copied().unwrap_or(0.0);
    let wall_p50_ms = percentile_sorted(&walls, 0.50);
    let wall_p95_ms = percentile_sorted(&walls, 0.95);
    let wall_mean_ms = if walls.is_empty() {
        0.0
    } else {
        walls.iter().sum::<f64>() / walls.len() as f64
    };

    let mut servers: Vec<f64> = samples
        .iter()
        .filter_map(|s| s.server_duration_ms)
        .collect();
    servers.sort_by(|a, b| a.total_cmp(b));
    let (server_min_ms, server_p50_ms, server_p95_ms, server_max_ms) = if servers.is_empty() {
        (None, None, None, None)
    } else {
        (
            servers.first().copied(),
            Some(percentile_sorted(&servers, 0.50)),
            Some(percentile_sorted(&servers, 0.95)),
            servers.last().copied(),
        )
    };

    let scanned_rows: Vec<u64> = samples.iter().filter_map(|s| s.rows_scanned).collect();
    let mean_rows_scanned = (!scanned_rows.is_empty())
        .then(|| scanned_rows.iter().map(|&v| v as f64).sum::<f64>() / scanned_rows.len() as f64);

    let scanned_bytes: Vec<u64> = samples.iter().filter_map(|s| s.bytes_scanned).collect();
    let mean_bytes_scanned = (!scanned_bytes.is_empty())
        .then(|| scanned_bytes.iter().map(|&v| v as f64).sum::<f64>() / scanned_bytes.len() as f64);

    let peak_memory_bytes = samples.iter().filter_map(|s| s.peak_memory_bytes).max();

    let first_row_count = samples.first().map(|s| s.row_count).unwrap_or(0);
    let first_checksum = samples.first().map(|s| s.result_checksum).unwrap_or(0);
    let first_hash = hashes.first().copied().unwrap_or(0);
    let consistent_across_runs = samples
        .iter()
        .zip(hashes.iter())
        .all(|(s, h)| s.row_count == first_row_count && *h == first_hash);

    BenchmarkSeriesSummary {
        label: label.to_string(),
        sql: sql.to_string(),
        runs,
        samples,
        wall_min_ms,
        wall_p50_ms,
        wall_p95_ms,
        wall_max_ms,
        wall_mean_ms,
        server_min_ms,
        server_p50_ms,
        server_p95_ms,
        server_max_ms,
        mean_rows_scanned,
        mean_bytes_scanned,
        peak_memory_bytes,
        row_count: first_row_count,
        result_checksum: first_checksum,
        consistent_across_runs,
    }
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let weight = rank - lo as f64;
        sorted[lo] * (1.0 - weight) + sorted[hi] * weight
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    fn ch_profile() -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "bench",
            "localhost",
            "default",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        p.database_type = DatabaseType::ClickHouse;
        p
    }

    struct InterleavedFakeExecutor {
        seen: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl QueryExecutor for InterleavedFakeExecutor {
        async fn execute(
            &self,
            _profile: &ConnectionProfile,
            sql: &str,
            _row_buffer: usize,
        ) -> StudioResult<crate::query::QueryHandle> {
            self.seen.lock().unwrap().push(sql.to_string());
            let is_a = sql.contains("/* A */");
            let (tx, rx) = mpsc::channel(8);
            let rows = if is_a {
                vec![
                    vec![CellValue::I64(1), CellValue::String("alpha".into())],
                    vec![CellValue::I64(2), CellValue::String("beta".into())],
                ]
            } else {
                // Reversed row order — must still pass order-insensitive equivalence!
                vec![
                    vec![CellValue::I64(2), CellValue::String("beta".into())],
                    vec![CellValue::I64(1), CellValue::String("alpha".into())],
                ]
            };
            let stats = ServerStatistics {
                server_duration_ms: Some(if is_a { 40.0 } else { 10.0 }),
                rows_scanned: Some(if is_a { 10_000 } else { 1_000 }),
                bytes_scanned: Some(if is_a { 80_000 } else { 8_000 }),
                peak_memory_bytes: Some(if is_a { 2_097_152 } else { 524_288 }),
                ..ServerStatistics::default()
            };
            let _ = tx.try_send(QueryEvent::Rows { index: 0, rows });
            let _ = tx.try_send(QueryEvent::ServerStatistics {
                statistics: Box::new(stats),
            });
            let _ = tx.try_send(QueryEvent::Completed { elapsed_ms: 1 });
            Ok(crate::query::QueryHandle {
                task_id: "bench-task".into(),
                events: rx,
            })
        }

        async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
            Ok(())
        }
    }

    #[test]
    fn rejects_mutating_or_multi_statement_queries() {
        for bad in [
            "",
            "INSERT INTO events VALUES (1)",
            "ALTER TABLE events DELETE WHERE id = 1",
            "DROP TABLE events",
            "OPTIMIZE TABLE events FINAL",
            "SYSTEM FLUSH LOGS",
            "SELECT 1; SELECT 2",
        ] {
            assert!(
                validate_benchmark_query(DatabaseType::ClickHouse, "bad", bad).is_err(),
                "expected rejection for: {bad}"
            );
        }
        assert!(
            validate_benchmark_query(
                DatabaseType::ClickHouse,
                "ok",
                "WITH cte AS (SELECT 1 AS x) SELECT x FROM cte"
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn interleaves_runs_and_verifies_order_insensitive_equivalence() {
        let exec = InterleavedFakeExecutor {
            seen: Mutex::new(Vec::new()),
        };
        let profile = ch_profile();
        let cfg = BenchmarkConfig {
            warmup_runs: 1,
            measured_runs: 3,
        };
        let cmp = run_query_benchmark(
            &exec,
            &profile,
            "Baseline",
            "SELECT id, name FROM t /* A */",
            "Candidate",
            "SELECT id, name FROM t /* B */",
            &cfg,
            None,
        )
        .await
        .unwrap();

        let seen = exec.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 8, "2 warmup + 6 measured interleaved");
        for pair in seen.as_chunks::<2>().0 {
            assert!(pair[0].contains("/* A */"));
            assert!(pair[1].contains("/* B */"));
        }
        assert!(cmp.equivalent_results);
        assert_eq!(cmp.a.row_count, 2);
        assert_eq!(cmp.b.row_count, 2);
        assert_eq!(cmp.a.server_p50_ms, Some(40.0));
        assert_eq!(cmp.b.server_p50_ms, Some(10.0));
        assert_eq!(cmp.server_speedup_factor, Some(4.0));
        assert_eq!(cmp.a.mean_rows_scanned, Some(10_000.0));
        assert_eq!(cmp.b.mean_rows_scanned, Some(1_000.0));
        assert_eq!(cmp.a.peak_memory_bytes, Some(2_097_152));
        assert_eq!(cmp.b.peak_memory_bytes, Some(524_288));
    }

    #[test]
    fn multiset_checksum_distinguishes_duplicate_rows_unlike_xor() {
        let one = vec![vec![CellValue::I64(7)]];
        let two_dups = vec![vec![CellValue::I64(7)], vec![CellValue::I64(7)]];
        assert_ne!(multiset_rows_checksum(&one), 0);
        assert_ne!(multiset_rows_checksum(&two_dups), 0);
        assert_ne!(
            multiset_rows_checksum(&one),
            multiset_rows_checksum(&two_dups)
        );
    }
}

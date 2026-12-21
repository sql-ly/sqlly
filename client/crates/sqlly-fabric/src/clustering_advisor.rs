//! Liquid Clustering & Partitioning Advisor.
//!
//! Analyzes Delta table partition distributions, file counts, file-size skew,
//! and protocol versions to detect over-partitioning, skewed partitions,
//! small-files-per-partition anti-patterns, and large unpartitioned tables,
//! recommending Liquid Clustering (`CLUSTER BY`) migrations where beneficial.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};

const BYTES_PER_MB: f64 = (1024u64 * 1024) as f64;
const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;

/// Partition count above which a table is always considered over-partitioned.
pub const OVER_PARTITION_HARD_LIMIT: usize = 1000;
/// Partition count above which small average file sizes indicate over-partitioning.
pub const OVER_PARTITION_SOFT_LIMIT: usize = 100;
/// Average file size (MB) below which >100 partitions is flagged as over-partitioned.
pub const OVER_PARTITION_SMALL_AVG_MB: f64 = 64.0;
/// Skew ratio (`max_partition_bytes / median_partition_bytes`) threshold.
pub const HIGH_SKEW_RATIO: f64 = 5.0;
/// Average file size (MB) below which a partitioned table suffers from small files per partition.
pub const SMALL_FILE_AVG_MB: f64 = 32.0;
/// Minimum table size (10 GB) before an unpartitioned, non-clustered table is flagged.
pub const UNPARTITIONED_LARGE_TABLE_BYTES: u64 = 10 * BYTES_PER_GB;

/// Per-partition file and byte statistics for a Delta table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionStat {
    pub partition_key: String,
    pub file_count: u64,
    pub total_bytes: u64,
    pub min_file_bytes: u64,
    pub max_file_bytes: u64,
}

/// Input describing a Delta table's current partitioning / clustering state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusteringInput {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub partition_columns: Vec<String>,
    pub clustering_columns: Vec<String>,
    pub total_files: u64,
    pub total_bytes: u64,
    pub partitions: Vec<PartitionStat>,
    pub protocol_min_writer_version: Option<i64>,
}

/// Primary clustering/partitioning diagnosis for a Delta table.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClusteringAdviceKind {
    AlreadyLiquidClustered,
    OverPartitioned,
    HighPartitionSkew,
    SmallFilesPerPartition,
    UnpartitionedLargeTable,
    Healthy,
}

impl ClusteringAdviceKind {
    /// Human-readable label for reports and exports.
    pub fn label(self) -> &'static str {
        match self {
            Self::AlreadyLiquidClustered => "Already Liquid Clustered",
            Self::OverPartitioned => "Over-Partitioned",
            Self::HighPartitionSkew => "High Partition Skew",
            Self::SmallFilesPerPartition => "Small Files Per Partition",
            Self::UnpartitionedLargeTable => "Unpartitioned Large Table",
            Self::Healthy => "Healthy",
        }
    }
}

impl fmt::Display for ClusteringAdviceKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Severity of a clustering recommendation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ClusteringSeverity {
    High,
    Medium,
    Low,
    Info,
}

impl ClusteringSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "High",
            Self::Medium => "Medium",
            Self::Low => "Low",
            Self::Info => "Info",
        }
    }
}

/// Actionable clustering/partitioning recommendation for one Delta table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClusteringRecommendation {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub advice_kind: ClusteringAdviceKind,
    pub severity: ClusteringSeverity,
    pub partition_count: usize,
    pub avg_file_size_mb: f64,
    pub skew_ratio: f64,
    pub suggested_sql: Option<String>,
    pub rationale: String,
}

/// Summary report across all analyzed tables.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClusteringReport {
    pub tables_analyzed: usize,
    pub already_clustered_count: usize,
    pub needs_attention_count: usize,
    pub recommendations: Vec<ClusteringRecommendation>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn quote_spark_ident(ident: &str) -> String {
    ident
        .split('.')
        .map(|part| format!("`{}`", part.replace('`', "``")))
        .collect::<Vec<_>>()
        .join(".")
}

/// Computes `max_partition_bytes / median_partition_bytes`.
/// Returns `1.0` when fewer than 2 partitions exist or all partitions are empty.
fn compute_skew_ratio(partitions: &[PartitionStat]) -> f64 {
    if partitions.len() < 2 {
        return 1.0;
    }
    let mut sizes: Vec<u64> = partitions.iter().map(|p| p.total_bytes).collect();
    sizes.sort_unstable();
    let max_bytes = *sizes.last().unwrap_or(&0);
    if max_bytes == 0 {
        return 1.0;
    }
    let mid = sizes.len() / 2;
    let median = if sizes.len() % 2 == 1 {
        sizes[mid] as f64
    } else {
        (sizes[mid - 1] as f64 + sizes[mid] as f64) / 2.0
    };
    if median <= 0.0 {
        return max_bytes as f64;
    }
    round2(max_bytes as f64 / median)
}

fn format_cluster_columns(cols: &[String]) -> String {
    if cols.is_empty() {
        return "<key_col_1>, <key_col_2>".to_string();
    }
    cols.iter()
        .take(4)
        .map(|c| quote_spark_ident(c))
        .collect::<Vec<_>>()
        .join(", ")
}

fn protocol_upgrade_note(min_writer: Option<i64>) -> String {
    match min_writer {
        Some(v) if v < 7 => format!(
            "-- Note: Current Delta protocol minWriterVersion is {v}; Liquid Clustering requires minWriterVersion >= 7.\n"
        ),
        _ => String::new(),
    }
}

fn build_migration_sql(input: &ClusteringInput, is_partitioned: bool) -> String {
    let table_sql = quote_spark_ident(&input.table);
    let cols_sql = format_cluster_columns(&input.partition_columns);
    let note = protocol_upgrade_note(input.protocol_min_writer_version);

    if is_partitioned {
        format!(
            "{note}-- Delta tables with Hive partitions must be rewritten to adopt Liquid Clustering:\n\
             CREATE OR REPLACE TABLE {table_sql}\n\
             USING DELTA\n\
             CLUSTER BY ({cols_sql})\n\
             AS SELECT * FROM {table_sql};\n\
             OPTIMIZE {table_sql};"
        )
    } else {
        format!(
            "{note}ALTER TABLE {table_sql} CLUSTER BY ({cols_sql});\n\
             OPTIMIZE {table_sql};"
        )
    }
}

fn analyze_one(input: &ClusteringInput) -> ClusteringRecommendation {
    let partition_count = input.partitions.len();
    let avg_file_size_mb = if input.total_files > 0 {
        round2((input.total_bytes as f64 / input.total_files as f64) / BYTES_PER_MB)
    } else {
        0.0
    };
    let skew_ratio = compute_skew_ratio(&input.partitions);

    if !input.clustering_columns.is_empty() {
        return ClusteringRecommendation {
            workspace: input.workspace.clone(),
            lakehouse: input.lakehouse.clone(),
            table: input.table.clone(),
            advice_kind: ClusteringAdviceKind::AlreadyLiquidClustered,
            severity: ClusteringSeverity::Info,
            partition_count,
            avg_file_size_mb,
            skew_ratio,
            suggested_sql: None,
            rationale: format!(
                "Table already uses Liquid Clustering on ({}). Run OPTIMIZE periodically to maintain clustering layout.",
                input.clustering_columns.join(", ")
            ),
        };
    }

    let is_partitioned = !input.partition_columns.is_empty() || partition_count > 0;

    if partition_count > OVER_PARTITION_HARD_LIMIT
        || (partition_count > OVER_PARTITION_SOFT_LIMIT
            && avg_file_size_mb < OVER_PARTITION_SMALL_AVG_MB)
    {
        return ClusteringRecommendation {
            workspace: input.workspace.clone(),
            lakehouse: input.lakehouse.clone(),
            table: input.table.clone(),
            advice_kind: ClusteringAdviceKind::OverPartitioned,
            severity: ClusteringSeverity::High,
            partition_count,
            avg_file_size_mb,
            skew_ratio,
            suggested_sql: Some(build_migration_sql(input, true)),
            rationale: format!(
                "Table has {partition_count} partitions with an average file size of {avg_file_size_mb:.1} MB. Over-partitioning fragments Parquet files and slows Delta log replay; migrate to Liquid Clustering."
            ),
        };
    }

    if partition_count >= 2 && skew_ratio >= HIGH_SKEW_RATIO {
        let severity = if skew_ratio >= 10.0 {
            ClusteringSeverity::High
        } else {
            ClusteringSeverity::Medium
        };
        return ClusteringRecommendation {
            workspace: input.workspace.clone(),
            lakehouse: input.lakehouse.clone(),
            table: input.table.clone(),
            advice_kind: ClusteringAdviceKind::HighPartitionSkew,
            severity,
            partition_count,
            avg_file_size_mb,
            skew_ratio,
            suggested_sql: Some(build_migration_sql(input, true)),
            rationale: format!(
                "Largest partition is {skew_ratio:.1}x the median partition size across {partition_count} partitions. High skew causes straggler Spark tasks; Liquid Clustering balances file sizes automatically."
            ),
        };
    }

    if is_partitioned && avg_file_size_mb < SMALL_FILE_AVG_MB && input.total_files >= 10 {
        return ClusteringRecommendation {
            workspace: input.workspace.clone(),
            lakehouse: input.lakehouse.clone(),
            table: input.table.clone(),
            advice_kind: ClusteringAdviceKind::SmallFilesPerPartition,
            severity: ClusteringSeverity::Medium,
            partition_count,
            avg_file_size_mb,
            skew_ratio,
            suggested_sql: Some(build_migration_sql(input, true)),
            rationale: format!(
                "Partitioned table averages {avg_file_size_mb:.1} MB across {} files ({partition_count} partitions). Partition boundaries prevent cross-partition compaction; consider migrating to Liquid Clustering.",
                input.total_files
            ),
        };
    }

    if !is_partitioned && input.total_bytes >= UNPARTITIONED_LARGE_TABLE_BYTES {
        let gb = round2(input.total_bytes as f64 / BYTES_PER_GB as f64);
        return ClusteringRecommendation {
            workspace: input.workspace.clone(),
            lakehouse: input.lakehouse.clone(),
            table: input.table.clone(),
            advice_kind: ClusteringAdviceKind::UnpartitionedLargeTable,
            severity: ClusteringSeverity::Medium,
            partition_count,
            avg_file_size_mb,
            skew_ratio,
            suggested_sql: Some(build_migration_sql(input, false)),
            rationale: format!(
                "Unpartitioned table is {gb:.1} GB ({} files) without Liquid Clustering. Enabling CLUSTER BY on frequently filtered columns improves data skipping without Hive partition overhead.",
                input.total_files
            ),
        };
    }

    ClusteringRecommendation {
        workspace: input.workspace.clone(),
        lakehouse: input.lakehouse.clone(),
        table: input.table.clone(),
        advice_kind: ClusteringAdviceKind::Healthy,
        severity: ClusteringSeverity::Info,
        partition_count,
        avg_file_size_mb,
        skew_ratio,
        suggested_sql: None,
        rationale: format!(
            "Partitioning and file layout look healthy ({partition_count} partitions, avg file {avg_file_size_mb:.1} MB, skew {skew_ratio:.1}x)."
        ),
    }
}

/// Evaluates partitioning and Liquid Clustering health across all input tables.
pub fn analyze_clustering(inputs: &[ClusteringInput]) -> ClusteringReport {
    let mut recommendations: Vec<ClusteringRecommendation> =
        inputs.iter().map(analyze_one).collect();

    // Sort highest severity first, then by skew ratio descending, then table name.
    recommendations.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| {
                b.skew_ratio
                    .partial_cmp(&a.skew_ratio)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.workspace.cmp(&b.workspace))
            .then_with(|| a.lakehouse.cmp(&b.lakehouse))
            .then_with(|| a.table.cmp(&b.table))
    });

    let already_clustered_count = recommendations
        .iter()
        .filter(|r| r.advice_kind == ClusteringAdviceKind::AlreadyLiquidClustered)
        .count();
    let needs_attention_count = recommendations
        .iter()
        .filter(|r| {
            !matches!(
                r.advice_kind,
                ClusteringAdviceKind::AlreadyLiquidClustered | ClusteringAdviceKind::Healthy
            )
        })
        .count();

    ClusteringReport {
        tables_analyzed: recommendations.len(),
        already_clustered_count,
        needs_attention_count,
        recommendations,
    }
}

/// Serializes a [`ClusteringReport`] to pretty-printed JSON.
pub fn clustering_report_to_json(report: &ClusteringReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

/// Renders a [`ClusteringReport`] as a Markdown table.
pub fn clustering_report_to_markdown(report: &ClusteringReport) -> String {
    let mut out = format!(
        "# Liquid Clustering & Partitioning Report\n\n\
         **Tables analyzed:** {} | **Needs attention:** {} | **Already Liquid Clustered:** {}\n\n\
         | Severity | Advice | Workspace | Lakehouse | Table | Partitions | Avg File (MB) | Skew Ratio | Rationale |\n\
         |---|---|---|---|---|---:|---:|---:|---|\n",
        report.tables_analyzed, report.needs_attention_count, report.already_clustered_count,
    );

    for r in &report.recommendations {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {:.1} | {:.1}x | {} |\n",
            md_cell(r.severity.label()),
            md_cell(r.advice_kind.label()),
            md_cell(&r.workspace),
            md_cell(&r.lakehouse),
            md_cell(&r.table),
            r.partition_count,
            r.avg_file_size_mb,
            r.skew_ratio,
            md_cell(&r.rationale),
        ));
    }

    out
}

/// Renders a [`ClusteringReport`] as RFC 4180 CSV with formula-injection protection.
pub fn clustering_report_to_csv(report: &ClusteringReport) -> String {
    let mut out = String::from(
        "severity,advice_kind,workspace,lakehouse,table,partition_count,avg_file_size_mb,skew_ratio,suggested_sql,rationale\n",
    );
    for r in &report.recommendations {
        let cells = [
            csv_field(r.severity.label()),
            csv_field(r.advice_kind.label()),
            csv_field(&r.workspace),
            csv_field(&r.lakehouse),
            csv_field(&r.table),
            r.partition_count.to_string(),
            format!("{:.2}", r.avg_file_size_mb),
            format!("{:.2}", r.skew_ratio),
            csv_field(r.suggested_sql.as_deref().unwrap_or("")),
            csv_field(&r.rationale),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Generates a deterministic sample [`ClusteringReport`] illustrating common
/// Fabric Lakehouse partitioning anti-patterns and Liquid Clustering targets.
pub fn sample_clustering_report() -> ClusteringReport {
    let mb = 1024u64 * 1024;
    let gb = 1024 * mb;

    let over_partitions: Vec<PartitionStat> = (0..180)
        .map(|i| PartitionStat {
            partition_key: format!("IngestedDate=2026-{:02}-{:02}", (i / 30) + 1, (i % 30) + 1),
            file_count: 6,
            total_bytes: 18 * mb,
            min_file_bytes: 2 * mb,
            max_file_bytes: 5 * mb,
        })
        .collect();

    let skewed_partitions = vec![
        PartitionStat {
            partition_key: "Region=US".into(),
            file_count: 42,
            total_bytes: 12 * gb,
            min_file_bytes: 180 * mb,
            max_file_bytes: 340 * mb,
        },
        PartitionStat {
            partition_key: "Region=EU".into(),
            file_count: 8,
            total_bytes: gb,
            min_file_bytes: 100 * mb,
            max_file_bytes: 160 * mb,
        },
        PartitionStat {
            partition_key: "Region=APAC".into(),
            file_count: 6,
            total_bytes: 800 * mb,
            min_file_bytes: 110 * mb,
            max_file_bytes: 150 * mb,
        },
        PartitionStat {
            partition_key: "Region=LATAM".into(),
            file_count: 4,
            total_bytes: 400 * mb,
            min_file_bytes: 80 * mb,
            max_file_bytes: 120 * mb,
        },
    ];

    let inputs = vec![
        ClusteringInput {
            workspace: "Sales Prod".into(),
            lakehouse: "Bronze_Lakehouse".into(),
            table: "dbo.raw_orders".into(),
            partition_columns: vec!["IngestedDate".into()],
            clustering_columns: vec![],
            total_files: 1080,
            total_bytes: 180 * 18 * mb,
            partitions: over_partitions,
            protocol_min_writer_version: Some(2),
        },
        ClusteringInput {
            workspace: "Sales Prod".into(),
            lakehouse: "Silver_Lakehouse".into(),
            table: "sales_by_region".into(),
            partition_columns: vec!["Region".into()],
            clustering_columns: vec![],
            total_files: 60,
            total_bytes: 14 * gb + 200 * mb,
            partitions: skewed_partitions,
            protocol_min_writer_version: Some(7),
        },
        ClusteringInput {
            workspace: "Sales Prod".into(),
            lakehouse: "Gold_Lakehouse".into(),
            table: "fact_clickstream".into(),
            partition_columns: vec![],
            clustering_columns: vec![],
            total_files: 210,
            total_bytes: 48 * gb,
            partitions: vec![],
            protocol_min_writer_version: Some(7),
        },
        ClusteringInput {
            workspace: "Sales Prod".into(),
            lakehouse: "Gold_Lakehouse".into(),
            table: "daily_revenue".into(),
            partition_columns: vec![],
            clustering_columns: vec!["Day".into(), "Region".into()],
            total_files: 18,
            total_bytes: 4 * gb,
            partitions: vec![],
            protocol_min_writer_version: Some(7),
        },
    ];

    analyze_clustering(&inputs)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;

    #[test]
    fn detects_all_advice_kinds() {
        let report = sample_clustering_report();
        assert_eq!(report.tables_analyzed, 4);
        assert_eq!(report.already_clustered_count, 1);
        assert_eq!(report.needs_attention_count, 3);

        let by_table = |name: &str| {
            report
                .recommendations
                .iter()
                .find(|r| r.table == name)
                .expect("table present")
        };

        let raw = by_table("dbo.raw_orders");
        assert_eq!(raw.advice_kind, ClusteringAdviceKind::OverPartitioned);
        assert_eq!(raw.severity, ClusteringSeverity::High);
        let raw_sql = raw.suggested_sql.as_deref().unwrap();
        assert!(raw_sql.contains("minWriterVersion is 2"));
        assert!(raw_sql.contains("CLUSTER BY (`IngestedDate`)"));

        let skewed = by_table("sales_by_region");
        assert_eq!(skewed.advice_kind, ClusteringAdviceKind::HighPartitionSkew);
        assert!(skewed.skew_ratio >= 10.0);
        assert_eq!(skewed.severity, ClusteringSeverity::High);

        let large = by_table("fact_clickstream");
        assert_eq!(
            large.advice_kind,
            ClusteringAdviceKind::UnpartitionedLargeTable
        );
        assert!(
            large
                .suggested_sql
                .as_deref()
                .unwrap()
                .contains("ALTER TABLE `fact_clickstream` CLUSTER BY")
        );

        let clustered = by_table("daily_revenue");
        assert_eq!(
            clustered.advice_kind,
            ClusteringAdviceKind::AlreadyLiquidClustered
        );
        assert!(clustered.suggested_sql.is_none());
    }

    #[test]
    fn detects_small_files_per_partition_and_healthy() {
        let inputs = vec![
            ClusteringInput {
                workspace: "WS".into(),
                lakehouse: "LH".into(),
                table: "small_parts".into(),
                partition_columns: vec!["dt".into()],
                clustering_columns: vec![],
                total_files: 40,
                total_bytes: 200 * MB,
                partitions: (0..10)
                    .map(|i| PartitionStat {
                        partition_key: format!("dt=2026-01-{i:02}"),
                        file_count: 4,
                        total_bytes: 20 * MB,
                        min_file_bytes: 4 * MB,
                        max_file_bytes: 6 * MB,
                    })
                    .collect(),
                protocol_min_writer_version: Some(7),
            },
            ClusteringInput {
                workspace: "WS".into(),
                lakehouse: "LH".into(),
                table: "healthy_tbl".into(),
                partition_columns: vec!["year".into()],
                clustering_columns: vec![],
                total_files: 12,
                total_bytes: 2 * GB,
                partitions: vec![
                    PartitionStat {
                        partition_key: "year=2025".into(),
                        file_count: 6,
                        total_bytes: GB,
                        min_file_bytes: 150 * MB,
                        max_file_bytes: 180 * MB,
                    },
                    PartitionStat {
                        partition_key: "year=2026".into(),
                        file_count: 6,
                        total_bytes: GB,
                        min_file_bytes: 150 * MB,
                        max_file_bytes: 180 * MB,
                    },
                ],
                protocol_min_writer_version: Some(7),
            },
        ];

        let report = analyze_clustering(&inputs);
        let small = report
            .recommendations
            .iter()
            .find(|r| r.table == "small_parts")
            .unwrap();
        assert_eq!(
            small.advice_kind,
            ClusteringAdviceKind::SmallFilesPerPartition
        );

        let healthy = report
            .recommendations
            .iter()
            .find(|r| r.table == "healthy_tbl")
            .unwrap();
        assert_eq!(healthy.advice_kind, ClusteringAdviceKind::Healthy);
        assert_eq!(healthy.skew_ratio, 1.0);
        assert!(healthy.suggested_sql.is_none());
    }

    #[test]
    fn exporters_round_trip_and_format_cleanly() {
        let report = sample_clustering_report();

        let json_str = clustering_report_to_json(&report).expect("json");
        let parsed: ClusteringReport = serde_json::from_str(&json_str).expect("parse json");
        assert_eq!(parsed.tables_analyzed, report.tables_analyzed);

        let md = clustering_report_to_markdown(&report).replace("\r\n", "\n");
        assert!(md.contains("# Liquid Clustering & Partitioning Report"));
        assert!(md.contains("Over-Partitioned"));

        let csv = clustering_report_to_csv(&report).replace("\r\n", "\n");
        assert!(csv.starts_with("severity,advice_kind,workspace,lakehouse,table,"));
        assert!(csv.contains("Over-Partitioned"));
        assert!(csv.contains("dbo.raw_orders"));
        assert!(csv.contains("Already Liquid Clustered"));
    }
}

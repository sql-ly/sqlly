//! Interactive Delta Maintenance Planner.
//!
//! Ranks Delta tables across workspaces and lakehouses by maintenance urgency
//! (small-file bloat, unvacuumed orphan bytes, deletion vectors, and missing
//! V-Order), estimates compaction and vacuum storage savings, and generates
//! ready-to-run Fabric Spark notebooks (`.ipynb`, nbformat 4) and plain
//! PySpark scripts containing `OPTIMIZE ... VORDER` and `VACUUM ... RETAIN`
//! statements.

use std::fmt;

use chrono::{TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::delta_log::{LogLimits, TableLog};
use crate::export::{csv_field, md_cell, single_line};
use crate::model::{FactSource, ResourceKey};
use crate::table_health::{Flag, LastOp, SMALL_FILE_BYTES, TableHealth};

const BYTES_PER_GB: f64 = (1024u64 * 1024 * 1024) as f64;
const TARGET_COMPACTED_FILE_BYTES: u64 = 128 * 1024 * 1024;

/// Default retention window (7 days) used by Delta `VACUUM`.
pub const DEFAULT_RETENTION_HOURS: u32 = 168;

/// Maintenance urgency tier derived from a candidate's 0..=100 priority score.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MaintenancePriority {
    Critical,
    High,
    Medium,
    Low,
}

impl MaintenancePriority {
    /// Human-readable label for tables, notebooks, and exports.
    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "Critical",
            Self::High => "High",
            Self::Medium => "Medium",
            Self::Low => "Low",
        }
    }

    /// Maps a `0..=100` priority score to its tier.
    pub fn from_score(score: u8) -> Self {
        match score {
            75..=100 => Self::Critical,
            50..=74 => Self::High,
            25..=49 => Self::Medium,
            _ => Self::Low,
        }
    }
}

impl fmt::Display for MaintenancePriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Concrete maintenance operation recommended for a Delta table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaintenanceAction {
    /// Run `OPTIMIZE <table> VORDER` to compact small files and apply V-Order.
    OptimizeVOrder,
    /// Run `OPTIMIZE <table>` to compact small files.
    Optimize,
    /// Run `OPTIMIZE <table> VORDER` to materialize deletion vectors.
    RewriteDeletionVectors,
    /// Run `VACUUM <table> RETAIN <hours> HOURS` to purge orphan files.
    Vacuum { retention_hours: u32 },
}

impl MaintenanceAction {
    /// Short human-readable description of the action.
    pub fn label(&self) -> String {
        match self {
            Self::OptimizeVOrder => "OPTIMIZE VORDER".to_string(),
            Self::Optimize => "OPTIMIZE".to_string(),
            Self::RewriteDeletionVectors => "Rewrite Deletion Vectors".to_string(),
            Self::Vacuum { retention_hours } => format!("VACUUM RETAIN {retention_hours} HOURS"),
        }
    }
}

/// Input metrics for a single Delta table fed into [`build_maintenance_plan`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceTableInput {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub active_bytes: u64,
    pub orphan_bytes: u64,
    pub active_files: u64,
    pub small_files: u64,
    pub has_v_order: bool,
    pub deletion_vector_files: u64,
    pub never_optimized: bool,
    pub never_vacuumed: bool,
}

/// Builds a [`MaintenanceTableInput`] directly from a [`TableHealth`] row
/// produced by `crate::table_health::assess` and an optional observed
/// unvacuumed/orphan byte count from OneLake storage listing.
pub fn from_table_health(
    workspace: &str,
    lakehouse: &str,
    health: &TableHealth,
    orphan_bytes: u64,
) -> MaintenanceTableInput {
    let (active_bytes, active_files, small_files, dv_files) = match health.files() {
        Some(f) => (
            f.total_bytes,
            f.count,
            f.small_files,
            f.with_deletion_vectors,
        ),
        None => (0, 0, 0, 0),
    };
    MaintenanceTableInput {
        workspace: workspace.to_string(),
        lakehouse: lakehouse.to_string(),
        table: health.table.display(),
        active_bytes,
        orphan_bytes,
        active_files,
        small_files,
        has_v_order: health.v_order == Flag::On,
        deletion_vector_files: dv_files,
        never_optimized: health.last_optimize == LastOp::NotInRetainedLog,
        never_vacuumed: health.last_vacuum == LastOp::NotInRetainedLog,
    }
}

/// Builds a [`MaintenanceTableInput`] directly from a replayed [`TableLog`].
pub fn from_table_log(
    workspace: &str,
    lakehouse: &str,
    log: &TableLog,
    orphan_bytes: u64,
) -> MaintenanceTableInput {
    let health = crate::table_health::assess(log.table.clone(), Ok(log.clone()));
    from_table_health(workspace, lakehouse, &health, orphan_bytes)
}

/// Scored and prioritized maintenance candidate for a single Delta table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MaintenanceCandidate {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub active_bytes: u64,
    pub orphan_bytes: u64,
    pub active_files: u64,
    pub small_files: u64,
    pub small_file_pct: f64,
    pub has_v_order: bool,
    pub deletion_vector_files: u64,
    pub priority_score: u8,
    pub priority_tier: MaintenancePriority,
    pub estimated_compaction_gb_saved: f64,
    pub estimated_vacuum_gb_saved: f64,
    pub estimated_small_files_eliminated: u64,
    pub recommended_actions: Vec<MaintenanceAction>,
}

/// Complete ranked maintenance plan with generated Spark notebook and PySpark script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MaintenancePlan {
    pub retention_hours: u32,
    pub candidates: Vec<MaintenanceCandidate>,
    pub total_estimated_compaction_gb_saved: f64,
    pub total_estimated_vacuum_gb_saved: f64,
    pub total_estimated_gb_saved: f64,
    pub total_small_files_eliminated: u64,
    pub spark_notebook_ipynb: String,
    pub pyspark_script: String,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

/// Quotes a Spark SQL table identifier (`schema.table` or `table`) with backticks.
fn quote_spark_table(table: &str) -> String {
    table
        .split('.')
        .map(|part| format!("`{}`", part.replace('`', "``")))
        .collect::<Vec<_>>()
        .join(".")
}

fn score_candidate(input: &MaintenanceTableInput, retention_hours: u32) -> MaintenanceCandidate {
    let small_file_pct = if input.active_files > 0 {
        round2((input.small_files as f64 / input.active_files as f64) * 100.0)
    } else {
        0.0
    };

    let mut score: f64 = 0.0;

    // 1. Small-file bloat (up to 40 points).
    if input.small_files > 0 {
        let share_pts = (small_file_pct / 100.0) * 25.0;
        let volume_pts = match input.small_files {
            0..=9 => 3.0,
            10..=49 => 7.0,
            50..=199 => 11.0,
            _ => 15.0,
        };
        score += (share_pts + volume_pts).min(40.0);
    }

    // 2. Orphan / unvacuumed storage waste (up to 30 points).
    let orphan_gb = input.orphan_bytes as f64 / BYTES_PER_GB;
    if input.orphan_bytes > 0 {
        let gb_pts = if orphan_gb >= 100.0 {
            18.0
        } else if orphan_gb >= 10.0 {
            13.0
        } else if orphan_gb >= 1.0 {
            8.0
        } else {
            4.0
        };
        let ratio = if input.active_bytes > 0 {
            input.orphan_bytes as f64 / input.active_bytes as f64
        } else {
            1.0
        };
        let ratio_pts = (ratio * 12.0).min(12.0);
        score += (gb_pts + ratio_pts).min(30.0);
    } else if input.never_vacuumed && input.active_files > 1 {
        score += 5.0;
    }

    // 3. Deletion vectors pending materialization (up to 15 points).
    if input.deletion_vector_files > 0 {
        let dv_pts = match input.deletion_vector_files {
            1..=4 => 8.0,
            5..=24 => 12.0,
            _ => 15.0,
        };
        score += dv_pts;
    }

    // 4. Missing V-Order or never optimized (up to 15 points).
    if !input.has_v_order && input.active_bytes >= SMALL_FILE_BYTES {
        score += 10.0;
    }
    if input.never_optimized && input.active_files > 1 {
        score += 5.0;
    }

    let priority_score = score.round().clamp(0.0, 100.0) as u8;
    let priority_tier = MaintenancePriority::from_score(priority_score);

    // Recommended actions.
    let mut actions = Vec::new();
    let needs_compaction = input.small_files >= 10
        || small_file_pct >= 50.0
        || (input.never_optimized && input.active_files > 1);
    let needs_v_order = !input.has_v_order && input.active_bytes >= SMALL_FILE_BYTES;

    if needs_compaction || needs_v_order {
        actions.push(MaintenanceAction::OptimizeVOrder);
    }
    if input.deletion_vector_files > 0 {
        actions.push(MaintenanceAction::RewriteDeletionVectors);
    }
    if input.orphan_bytes > 0 || (input.never_vacuumed && input.active_files > 1) {
        actions.push(MaintenanceAction::Vacuum { retention_hours });
    }

    // Estimated storage savings.
    // Compaction + V-Order typically reduces storage by ~15% on small-file-heavy
    // or non-V-Ordered active data.
    let active_gb = input.active_bytes as f64 / BYTES_PER_GB;
    let compaction_factor = if needs_compaction && needs_v_order {
        0.18
    } else if needs_v_order {
        0.12
    } else if needs_compaction {
        0.10
    } else {
        0.0
    };
    let estimated_compaction_gb_saved = round2(active_gb * compaction_factor);
    let estimated_vacuum_gb_saved = round2(orphan_gb);

    // Estimate small files eliminated by compacting them toward 128 MB target files.
    let estimated_small_files_eliminated =
        if (needs_compaction || needs_v_order) && input.small_files > 1 {
            let est_small_bytes =
                if let Some(avg_bytes) = input.active_bytes.checked_div(input.active_files) {
                    let per_small = avg_bytes.clamp(1, SMALL_FILE_BYTES / 2);
                    per_small.saturating_mul(input.small_files)
                } else {
                    0
                };
            let target_files = (est_small_bytes / TARGET_COMPACTED_FILE_BYTES).max(1);
            input.small_files.saturating_sub(target_files)
        } else {
            0
        };

    MaintenanceCandidate {
        workspace: input.workspace.clone(),
        lakehouse: input.lakehouse.clone(),
        table: input.table.clone(),
        active_bytes: input.active_bytes,
        orphan_bytes: input.orphan_bytes,
        active_files: input.active_files,
        small_files: input.small_files,
        small_file_pct,
        has_v_order: input.has_v_order,
        deletion_vector_files: input.deletion_vector_files,
        priority_score,
        priority_tier,
        estimated_compaction_gb_saved,
        estimated_vacuum_gb_saved,
        estimated_small_files_eliminated,
        recommended_actions: actions,
    }
}

/// One `spark.sql(…)` line. A table name is a folder name anyone with write
/// access can choose, so it is escaped and cannot end the Python string.
/// JSON's escapes are all valid in Python.
fn spark_sql_line(command: &str) -> String {
    format!("spark.sql({})\n", json!(command))
}

/// Said with every storage estimate.
const ESTIMATE_NOTE: &str = "The compaction figure is a rule of thumb (10 to 18 percent of the active data), not a measurement. OPTIMIZE first adds files; space is only freed when VACUUM removes the old ones. A vacuum figure of 0 can mean that unused files were not measured.";

fn candidate_commands(c: &MaintenanceCandidate, retention_hours: u32) -> Vec<String> {
    let quoted = quote_spark_table(&c.table);
    let mut cmds = Vec::new();
    let needs_optimize = c.recommended_actions.iter().any(|a| {
        matches!(
            a,
            MaintenanceAction::OptimizeVOrder
                | MaintenanceAction::Optimize
                | MaintenanceAction::RewriteDeletionVectors
        )
    });
    if needs_optimize {
        cmds.push(format!("OPTIMIZE {quoted} VORDER"));
    }
    if c.recommended_actions
        .iter()
        .any(|a| matches!(a, MaintenanceAction::Vacuum { .. }))
    {
        cmds.push(format!("VACUUM {quoted} RETAIN {retention_hours} HOURS"));
    }
    cmds
}

fn build_pyspark_script(candidates: &[MaintenanceCandidate], retention_hours: u32) -> String {
    let mut out = String::new();
    out.push_str("# Fabric Delta Maintenance Script\n");
    out.push_str(&format!(
        "# Generated by SQLLY Fabric Studio | Retention: {retention_hours} hours\n"
    ));
    out.push_str("# Review targets before executing in a Fabric Spark Notebook.\n\n");
    out.push_str("spark.conf.set(\"spark.microsoft.delta.optimizeWrite.enabled\", \"true\")\n");
    out.push_str("spark.conf.set(\"spark.sql.parquet.vorder.enabled\", \"true\")\n\n");

    let mut any_cmd = false;
    for c in candidates {
        let cmds = candidate_commands(c, retention_hours);
        if cmds.is_empty() {
            continue;
        }
        any_cmd = true;
        out.push_str(&format!(
            "# [{}] {} / {} / {} (score: {}, small files: {}/{} [{:.1}%], orphan: {:.2} GB)\n",
            c.priority_tier.label(),
            single_line(&c.workspace),
            single_line(&c.lakehouse),
            single_line(&c.table),
            c.priority_score,
            c.small_files,
            c.active_files,
            c.small_file_pct,
            c.estimated_vacuum_gb_saved,
        ));
        for cmd in cmds {
            out.push_str(&spark_sql_line(&cmd));
        }
        out.push('\n');
    }

    if !any_cmd {
        out.push_str("# No maintenance actions required for the analyzed tables.\n");
    }
    out
}

/// Builds a ranked [`MaintenancePlan`] from table metrics and a vacuum retention window.
pub fn build_maintenance_plan(
    tables: &[MaintenanceTableInput],
    retention_hours: u32,
) -> MaintenancePlan {
    let mut candidates: Vec<MaintenanceCandidate> = tables
        .iter()
        .map(|t| score_candidate(t, retention_hours))
        .collect();

    // Rank highest priority score first; break ties by reclaimable bytes, small files, then name.
    candidates.sort_by(|a, b| {
        b.priority_score
            .cmp(&a.priority_score)
            .then_with(|| b.orphan_bytes.cmp(&a.orphan_bytes))
            .then_with(|| b.small_files.cmp(&a.small_files))
            .then_with(|| a.workspace.cmp(&b.workspace))
            .then_with(|| a.lakehouse.cmp(&b.lakehouse))
            .then_with(|| a.table.cmp(&b.table))
    });

    let total_estimated_compaction_gb_saved = round2(
        candidates
            .iter()
            .map(|c| c.estimated_compaction_gb_saved)
            .sum::<f64>(),
    );
    let total_estimated_vacuum_gb_saved = round2(
        candidates
            .iter()
            .map(|c| c.estimated_vacuum_gb_saved)
            .sum::<f64>(),
    );
    let total_estimated_gb_saved =
        round2(total_estimated_compaction_gb_saved + total_estimated_vacuum_gb_saved);
    let total_small_files_eliminated = candidates
        .iter()
        .map(|c| c.estimated_small_files_eliminated)
        .sum();

    let pyspark_script = build_pyspark_script(&candidates, retention_hours);

    let mut plan = MaintenancePlan {
        retention_hours,
        candidates,
        total_estimated_compaction_gb_saved,
        total_estimated_vacuum_gb_saved,
        total_estimated_gb_saved,
        total_small_files_eliminated,
        spark_notebook_ipynb: String::new(),
        pyspark_script,
    };
    plan.spark_notebook_ipynb = maintenance_plan_to_ipynb(&plan);
    plan
}

/// Renders a [`MaintenancePlan`] as a valid nbformat 4 Jupyter/Fabric Spark notebook JSON string.
///
/// Includes a markdown summary cell followed by one PySpark code cell per priority tier
/// that has actionable maintenance commands.
pub fn maintenance_plan_to_ipynb(plan: &MaintenancePlan) -> String {
    let mut cells = Vec::new();

    // Markdown summary cell.
    let mut summary_lines = vec![
        "# Delta Lake Maintenance Plan\n".to_string(),
        "\n".to_string(),
        format!("- **Tables analyzed:** {}\n", plan.candidates.len()),
        format!(
            "- **Estimated storage saved:** {:.2} GB (Compaction: {:.2} GB, Vacuum: {:.2} GB)\n",
            plan.total_estimated_gb_saved,
            plan.total_estimated_compaction_gb_saved,
            plan.total_estimated_vacuum_gb_saved
        ),
        format!(
            "- **Estimated small files eliminated:** {}\n",
            plan.total_small_files_eliminated
        ),
        format!("- **Vacuum retention:** {} hours\n", plan.retention_hours),
        format!("\n{ESTIMATE_NOTE}\n"),
    ];
    if let Some(last) = summary_lines.last_mut() {
        *last = last.trim_end_matches('\n').to_string();
    }
    cells.push(json!({
        "cell_type": "markdown",
        "metadata": {},
        "source": summary_lines,
    }));

    // Session configuration cell.
    cells.push(json!({
        "cell_type": "code",
        "execution_count": null,
        "metadata": {},
        "outputs": [],
        "source": [
            "# Enable V-Order and Optimize Write for this Spark session\n",
            "spark.conf.set(\"spark.microsoft.delta.optimizeWrite.enabled\", \"true\")\n",
            "spark.conf.set(\"spark.sql.parquet.vorder.enabled\", \"true\")"
        ],
    }));

    // Per-priority-tier Spark cells.
    for tier in [
        MaintenancePriority::Critical,
        MaintenancePriority::High,
        MaintenancePriority::Medium,
        MaintenancePriority::Low,
    ] {
        let tier_candidates: Vec<&MaintenanceCandidate> = plan
            .candidates
            .iter()
            .filter(|c| c.priority_tier == tier)
            .filter(|c| !candidate_commands(c, plan.retention_hours).is_empty())
            .collect();

        if tier_candidates.is_empty() {
            continue;
        }

        let mut source_lines = vec![format!(
            "# {} Priority Maintenance ({} table(s))\n",
            tier.label(),
            tier_candidates.len()
        )];
        for c in tier_candidates {
            source_lines.push(format!(
                "# {} / {} / {} (score: {})\n",
                single_line(&c.workspace),
                single_line(&c.lakehouse),
                single_line(&c.table),
                c.priority_score
            ));
            for cmd in candidate_commands(c, plan.retention_hours) {
                source_lines.push(spark_sql_line(&cmd));
            }
        }
        if let Some(last) = source_lines.last_mut() {
            *last = last.trim_end_matches('\n').to_string();
        }

        cells.push(json!({
            "cell_type": "code",
            "execution_count": null,
            "metadata": {},
            "outputs": [],
            "source": source_lines,
        }));
    }

    let notebook = json!({
        "nbformat": 4,
        "nbformat_minor": 5,
        "metadata": {
            "kernelspec": {
                "display_name": "Synapse PySpark",
                "language": "Python",
                "name": "synapse_pyspark"
            },
            "language_info": {
                "name": "python"
            }
        },
        "cells": cells,
    });

    serde_json::to_string_pretty(&notebook).unwrap_or_else(|_| "{}".to_string())
}

/// Renders a [`MaintenancePlan`] as a Markdown report.
pub fn maintenance_plan_to_markdown(plan: &MaintenancePlan) -> String {
    let mut out = format!(
        "# Delta Maintenance Plan\n\n\
         **Tables analyzed:** {} | **Estimated storage saved:** {:.2} GB (Compaction: {:.2} GB, Vacuum: {:.2} GB) | **Small files eliminated:** {} | **Retention:** {}h\n\n{ESTIMATE_NOTE}\n\n\
         | Priority | Score | Workspace | Lakehouse | Table | Active Files | Small Files | Small % | V-Order | DVs | Compaction GB | Vacuum GB | Actions |\n\
         |---|---:|---|---|---|---:|---:|---:|---|---:|---:|---:|---|\n",
        plan.candidates.len(),
        plan.total_estimated_gb_saved,
        plan.total_estimated_compaction_gb_saved,
        plan.total_estimated_vacuum_gb_saved,
        plan.total_small_files_eliminated,
        plan.retention_hours,
    );

    for c in &plan.candidates {
        let actions = if c.recommended_actions.is_empty() {
            "None".to_string()
        } else {
            c.recommended_actions
                .iter()
                .map(MaintenanceAction::label)
                .collect::<Vec<_>>()
                .join(", ")
        };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {:.1}% | {} | {} | {:.2} | {:.2} | {} |\n",
            md_cell(c.priority_tier.label()),
            c.priority_score,
            md_cell(&c.workspace),
            md_cell(&c.lakehouse),
            md_cell(&c.table),
            c.active_files,
            c.small_files,
            c.small_file_pct,
            if c.has_v_order { "Yes" } else { "No" },
            c.deletion_vector_files,
            c.estimated_compaction_gb_saved,
            c.estimated_vacuum_gb_saved,
            md_cell(&actions),
        ));
    }

    out
}

/// Renders a [`MaintenancePlan`] as RFC 4180 CSV with formula-injection protection.
pub fn maintenance_plan_to_csv(plan: &MaintenancePlan) -> String {
    let mut out = String::from(
        "priority_tier,priority_score,workspace,lakehouse,table,active_bytes,orphan_bytes,active_files,small_files,small_file_pct,has_v_order,deletion_vector_files,estimated_compaction_gb_saved,estimated_vacuum_gb_saved,estimated_small_files_eliminated,recommended_actions\n",
    );
    for c in &plan.candidates {
        let actions = c
            .recommended_actions
            .iter()
            .map(MaintenanceAction::label)
            .collect::<Vec<_>>()
            .join("; ");
        let cells = [
            csv_field(c.priority_tier.label()),
            c.priority_score.to_string(),
            csv_field(&c.workspace),
            csv_field(&c.lakehouse),
            csv_field(&c.table),
            c.active_bytes.to_string(),
            c.orphan_bytes.to_string(),
            c.active_files.to_string(),
            c.small_files.to_string(),
            format!("{:.2}", c.small_file_pct),
            c.has_v_order.to_string(),
            c.deletion_vector_files.to_string(),
            format!("{:.2}", c.estimated_compaction_gb_saved),
            format!("{:.2}", c.estimated_vacuum_gb_saved),
            c.estimated_small_files_eliminated.to_string(),
            csv_field(&actions),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Serializes a [`MaintenancePlan`] to pretty-printed JSON.
pub fn maintenance_plan_to_json(plan: &MaintenancePlan) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(plan)
}

/// Generates a deterministic sample [`MaintenancePlan`] by replaying the
/// built-in sample lakehouse Delta logs from [`crate::sample_delta`].
pub fn sample_maintenance_plan() -> MaintenancePlan {
    let now = Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap();
    let gold_key = ResourceKey {
        workspace_id: "ws-sales-prod".into(),
        item_id: "lh-gold".into(),
    };
    let silver_key = ResourceKey {
        workspace_id: "ws-sales-prod".into(),
        item_id: "lh-silver".into(),
    };
    let bronze_key = ResourceKey {
        workspace_id: "ws-sales-prod".into(),
        item_id: "lh-bronze".into(),
    };

    let stores = crate::sample_delta::sample_lakehouse_logs(
        now,
        gold_key.clone(),
        silver_key.clone(),
        bronze_key.clone(),
    );

    let lakehouse_names = [
        (&gold_key, "Sales Prod", "Gold_Lakehouse"),
        (&silver_key, "Sales Prod", "Silver_Lakehouse"),
        (&bronze_key, "Sales Prod", "Bronze_Lakehouse"),
    ];

    let mut inputs = Vec::new();
    for (key, store) in stores {
        let (ws_name, lh_name) = lakehouse_names
            .iter()
            .find(|(k, _, _)| **k == key)
            .map(|(_, w, l)| (*w, *l))
            .unwrap_or(("Sample Workspace", "Lakehouse"));

        let health = futures::executor::block_on(crate::table_health::read_lakehouse(
            &store,
            key,
            &LogLimits::default(),
            4,
            now,
            FactSource::SampleData,
            |_, _| {},
        ));

        if let Ok(lh) = health {
            for t in &lh.tables {
                // Assign realistic synthetic orphan byte counts for tables that have not been vacuumed.
                let orphan_bytes = match t.table.name.as_str() {
                    "orders" => 18 * 1024 * 1024 * 1024,
                    "customers" => 6 * 1024 * 1024 * 1024,
                    "raw_orders" => 35 * 1024 * 1024 * 1024,
                    _ => 0,
                };
                if t.log.is_ok() && t.files().is_some() {
                    inputs.push(from_table_health(ws_name, lh_name, t, orphan_bytes));
                }
            }
        }
    }

    build_maintenance_plan(&inputs, DEFAULT_RETENTION_HOURS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta_log::{TablePath, read_table_log};
    use crate::sample_delta::LogBuilder;
    use crate::table_health::assess;

    fn sample_inputs() -> Vec<MaintenanceTableInput> {
        vec![
            MaintenanceTableInput {
                workspace: "Analytics Prod".into(),
                lakehouse: "Gold".into(),
                table: "dbo.orders".into(),
                active_bytes: 20 * 1024 * 1024 * 1024,
                orphan_bytes: 45 * 1024 * 1024 * 1024,
                active_files: 400,
                small_files: 380,
                has_v_order: false,
                deletion_vector_files: 12,
                never_optimized: true,
                never_vacuumed: true,
            },
            MaintenanceTableInput {
                workspace: "Analytics Prod".into(),
                lakehouse: "Gold".into(),
                table: "daily_revenue".into(),
                active_bytes: 10 * 1024 * 1024 * 1024,
                orphan_bytes: 0,
                active_files: 5,
                small_files: 0,
                has_v_order: true,
                deletion_vector_files: 0,
                never_optimized: false,
                never_vacuumed: false,
            },
            MaintenanceTableInput {
                workspace: "Analytics Prod".into(),
                lakehouse: "Silver".into(),
                table: "customers".into(),
                active_bytes: 4 * 1024 * 1024 * 1024,
                orphan_bytes: 3 * 1024 * 1024 * 1024,
                active_files: 30,
                small_files: 5,
                has_v_order: false,
                deletion_vector_files: 3,
                never_optimized: true,
                never_vacuumed: true,
            },
        ]
    }

    #[test]
    fn ranks_candidates_and_computes_savings() {
        let plan = build_maintenance_plan(&sample_inputs(), 168);
        assert_eq!(plan.candidates.len(), 3);
        assert_eq!(plan.candidates[0].table, "dbo.orders");
        assert_eq!(
            plan.candidates[0].priority_tier,
            MaintenancePriority::Critical
        );
        assert!(plan.candidates[0].priority_score >= 75);
        assert_eq!(plan.candidates[2].table, "daily_revenue");
        assert_eq!(plan.candidates[2].priority_tier, MaintenancePriority::Low);
        assert_eq!(plan.candidates[2].priority_score, 0);
        assert!(plan.candidates[2].recommended_actions.is_empty());

        assert!(plan.total_estimated_vacuum_gb_saved >= 48.0);
        assert!(plan.total_estimated_compaction_gb_saved > 0.0);
        assert!(plan.total_small_files_eliminated > 300);
        assert_eq!(
            plan.total_estimated_gb_saved,
            round2(plan.total_estimated_compaction_gb_saved + plan.total_estimated_vacuum_gb_saved)
        );
    }

    #[test]
    fn generates_valid_nbformat4_ipynb_and_pyspark() {
        let plan = build_maintenance_plan(&sample_inputs(), 168);

        let nb: serde_json::Value =
            serde_json::from_str(&plan.spark_notebook_ipynb).expect("valid ipynb json");
        assert_eq!(nb["nbformat"], 4);
        assert_eq!(nb["nbformat_minor"], 5);
        let cells = nb["cells"].as_array().expect("cells array");
        assert!(cells.len() >= 3);
        assert_eq!(cells[0]["cell_type"], "markdown");

        assert!(
            plan.pyspark_script
                .contains("OPTIMIZE `dbo`.`orders` VORDER")
        );
        assert!(
            plan.pyspark_script
                .contains("VACUUM `dbo`.`orders` RETAIN 168 HOURS")
        );
        assert!(!plan.pyspark_script.contains("daily_revenue"));
    }

    #[test]
    fn a_table_name_cannot_put_code_in_the_script() {
        let mut inputs = sample_inputs();
        inputs.truncate(1);
        inputs[0].table = "a\"); evil(); #\nimport os".into();
        let plan = build_maintenance_plan(&inputs, 168);
        for text in [&plan.pyspark_script, &plan.spark_notebook_ipynb] {
            assert!(!text.contains("`a\"); evil()"));
        }
        assert!(
            !plan
                .pyspark_script
                .lines()
                .any(|l| l.starts_with("import os"))
        );
        assert!(
            plan.pyspark_script
                .contains(r#"`a\"); evil(); #\nimport os`"#)
        );
    }

    #[test]
    fn a_rule_of_thumb_is_not_shown_as_a_measurement() {
        let plan = build_maintenance_plan(&sample_inputs(), 168);
        assert!(plan.spark_notebook_ipynb.contains("rule of thumb"));
        assert!(maintenance_plan_to_markdown(&plan).contains("rule of thumb"));
    }

    #[test]
    fn exporters_produce_valid_outputs() {
        let plan = build_maintenance_plan(&sample_inputs(), 168);

        let json_str = maintenance_plan_to_json(&plan).expect("json export");
        let decoded: MaintenancePlan = serde_json::from_str(&json_str).expect("round-trip json");
        assert_eq!(decoded.candidates.len(), 3);

        let md = maintenance_plan_to_markdown(&plan).replace("\r\n", "\n");
        assert!(md.contains("# Delta Maintenance Plan"));
        assert!(md.contains("dbo.orders"));
        assert!(md.contains("Critical"));

        let csv = maintenance_plan_to_csv(&plan).replace("\r\n", "\n");
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with("priority_tier,priority_score,"));
        assert!(lines[1].starts_with("Critical,"));
    }

    #[tokio::test]
    async fn from_table_health_maps_delta_log_fields() {
        let t0 = Utc.with_ymd_and_hms(2026, 12, 10, 8, 0, 0).unwrap();
        let mut b = LogBuilder::new("Tables/events", t0);
        b.create(
            &[("id", "long")],
            &[],
            &[("delta.enableDeletionVectors", "true")],
            (3, 7, &["deletionVectors"], &["deletionVectors"]),
        );
        for i in 0..12 {
            b.write("WRITE", &[(&format!("p{i}.parquet"), 2 * 1024 * 1024)], &[]);
        }
        b.delete_with_dv("p0.parquet", 5);
        let tp = TablePath::new(None, "events");
        let log = read_table_log(&b.store(), &tp, &LogLimits::default()).await;
        let health = assess(tp, log);

        let input = from_table_health("WS", "LH", &health, 5 * 1024 * 1024 * 1024);
        assert_eq!(input.table, "events");
        assert_eq!(input.active_files, 12);
        assert_eq!(input.small_files, 12);
        assert_eq!(input.deletion_vector_files, 1);
        assert!(!input.has_v_order);
        assert!(input.never_optimized);
        assert_eq!(input.orphan_bytes, 5 * 1024 * 1024 * 1024);
    }

    #[test]
    fn sample_maintenance_plan_replays_sample_delta_logs() {
        let plan = sample_maintenance_plan();
        assert!(plan.candidates.len() >= 3);
        assert!(plan.total_estimated_gb_saved > 0.0);
        assert!(plan.candidates.iter().any(|c| c.table == "orders"));
        assert!(plan.candidates.iter().any(|c| c.table == "daily_revenue"));
    }
}

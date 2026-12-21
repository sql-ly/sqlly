//! OneLake Storage & Orphan-File Cost Breakdown.
//!
//! Rolls up OneLake storage consumption across tables (`active_bytes`,
//! `time_travel_bytes`, `orphan_bytes`), Lakehouse `Files/` folders,
//! Lakehouses, Workspaces, and the full Tenant, estimating monthly storage
//! costs and reclaimable waste at a configurable per-GB-month rate (defaulting
//! to `$0.023/GB-month`, the OneLake standard storage rate).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};

/// OneLake standard storage rate in USD per GB-month (GiB = 1024^3 bytes).
pub const DEFAULT_ONELAKE_PRICE_PER_GB_MONTH: f64 = 0.023;

const BYTES_PER_GB: f64 = (1024u64 * 1024 * 1024) as f64;

/// Storage byte counts for a single Delta table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableStorageInput {
    pub table_name: String,
    pub active_bytes: u64,
    pub time_travel_bytes: u64,
    pub orphan_bytes: u64,
}

/// Storage byte counts for a single Lakehouse (all tables plus `Files/`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LakehouseStorageInput {
    pub workspace_id: String,
    pub workspace_name: String,
    pub lakehouse_id: String,
    pub lakehouse_name: String,
    pub files_bytes: u64,
    pub tables: Vec<TableStorageInput>,
}

/// Cost and byte breakdown for a single Delta table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableStorageBreakdown {
    pub table_name: String,
    pub active_bytes: u64,
    pub time_travel_bytes: u64,
    pub orphan_bytes: u64,
    pub total_bytes: u64,
    pub estimated_monthly_cost_usd: f64,
}

/// Cost and byte breakdown rolled up for a single Lakehouse.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LakehouseStorageBreakdown {
    pub workspace_id: String,
    pub workspace_name: String,
    pub lakehouse_id: String,
    pub lakehouse_name: String,
    pub tables_active_bytes: u64,
    pub tables_time_travel_bytes: u64,
    pub tables_orphan_bytes: u64,
    pub files_bytes: u64,
    pub total_bytes: u64,
    pub wasted_pct: f64,
    pub estimated_monthly_cost_usd: f64,
    pub estimated_reclaimable_monthly_cost_usd: f64,
    pub tables: Vec<TableStorageBreakdown>,
}

/// Cost and byte breakdown rolled up for a Fabric Workspace.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceStorageBreakdown {
    pub workspace_id: String,
    pub workspace_name: String,
    pub tables_active_bytes: u64,
    pub tables_time_travel_bytes: u64,
    pub tables_orphan_bytes: u64,
    pub files_bytes: u64,
    pub total_bytes: u64,
    pub wasted_pct: f64,
    pub estimated_monthly_cost_usd: f64,
    pub estimated_reclaimable_monthly_cost_usd: f64,
    pub lakehouses: Vec<LakehouseStorageBreakdown>,
}

/// Tenant-wide OneLake storage and orphan-file cost breakdown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantStorageBreakdown {
    pub price_per_gb_month: f64,
    pub tables_active_bytes: u64,
    pub tables_time_travel_bytes: u64,
    pub tables_orphan_bytes: u64,
    pub files_bytes: u64,
    pub total_bytes: u64,
    pub wasted_pct: f64,
    pub estimated_monthly_cost_usd: f64,
    pub estimated_reclaimable_monthly_cost_usd: f64,
    pub workspaces: Vec<WorkspaceStorageBreakdown>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn cost_usd(bytes: u64, price_per_gb_month: f64) -> f64 {
    round2((bytes as f64 / BYTES_PER_GB) * price_per_gb_month)
}

fn wasted_pct(orphan_bytes: u64, total_bytes: u64) -> f64 {
    if total_bytes == 0 {
        0.0
    } else {
        round2((orphan_bytes as f64 / total_bytes as f64) * 100.0)
    }
}

fn bytes_to_gb(bytes: u64) -> f64 {
    round2(bytes as f64 / BYTES_PER_GB)
}

/// Rolls up OneLake storage and estimated monthly cost per table, lakehouse,
/// workspace, and tenant.
pub fn analyze_storage_breakdown(
    inputs: &[LakehouseStorageInput],
    price_per_gb_month: f64,
) -> TenantStorageBreakdown {
    let rate = if price_per_gb_month.is_finite() {
        price_per_gb_month.max(0.0)
    } else {
        DEFAULT_ONELAKE_PRICE_PER_GB_MONTH
    };

    let mut by_workspace: BTreeMap<String, (String, Vec<LakehouseStorageBreakdown>)> =
        BTreeMap::new();

    for lh in inputs {
        let mut tables: Vec<TableStorageBreakdown> = lh
            .tables
            .iter()
            .map(|t| {
                let total_bytes = t
                    .active_bytes
                    .saturating_add(t.time_travel_bytes)
                    .saturating_add(t.orphan_bytes);
                TableStorageBreakdown {
                    table_name: t.table_name.clone(),
                    active_bytes: t.active_bytes,
                    time_travel_bytes: t.time_travel_bytes,
                    orphan_bytes: t.orphan_bytes,
                    total_bytes,
                    estimated_monthly_cost_usd: cost_usd(total_bytes, rate),
                }
            })
            .collect();

        tables.sort_by(|a, b| {
            b.total_bytes
                .cmp(&a.total_bytes)
                .then_with(|| a.table_name.cmp(&b.table_name))
        });

        let tables_active_bytes: u64 = tables
            .iter()
            .fold(0u64, |acc, t| acc.saturating_add(t.active_bytes));
        let tables_time_travel_bytes: u64 = tables
            .iter()
            .fold(0u64, |acc, t| acc.saturating_add(t.time_travel_bytes));
        let tables_orphan_bytes: u64 = tables
            .iter()
            .fold(0u64, |acc, t| acc.saturating_add(t.orphan_bytes));
        let total_bytes = tables_active_bytes
            .saturating_add(tables_time_travel_bytes)
            .saturating_add(tables_orphan_bytes)
            .saturating_add(lh.files_bytes);

        let breakdown = LakehouseStorageBreakdown {
            workspace_id: lh.workspace_id.clone(),
            workspace_name: lh.workspace_name.clone(),
            lakehouse_id: lh.lakehouse_id.clone(),
            lakehouse_name: lh.lakehouse_name.clone(),
            tables_active_bytes,
            tables_time_travel_bytes,
            tables_orphan_bytes,
            files_bytes: lh.files_bytes,
            total_bytes,
            wasted_pct: wasted_pct(tables_orphan_bytes, total_bytes),
            estimated_monthly_cost_usd: cost_usd(total_bytes, rate),
            estimated_reclaimable_monthly_cost_usd: cost_usd(tables_orphan_bytes, rate),
            tables,
        };

        by_workspace
            .entry(lh.workspace_id.clone())
            .or_insert_with(|| (lh.workspace_name.clone(), Vec::new()))
            .1
            .push(breakdown);
    }

    let mut workspaces: Vec<WorkspaceStorageBreakdown> = by_workspace
        .into_iter()
        .map(|(workspace_id, (workspace_name, mut lakehouses))| {
            lakehouses.sort_by(|a, b| {
                b.total_bytes
                    .cmp(&a.total_bytes)
                    .then_with(|| a.lakehouse_name.cmp(&b.lakehouse_name))
            });

            let tables_active_bytes = lakehouses
                .iter()
                .fold(0u64, |acc, l| acc.saturating_add(l.tables_active_bytes));
            let tables_time_travel_bytes = lakehouses.iter().fold(0u64, |acc, l| {
                acc.saturating_add(l.tables_time_travel_bytes)
            });
            let tables_orphan_bytes = lakehouses
                .iter()
                .fold(0u64, |acc, l| acc.saturating_add(l.tables_orphan_bytes));
            let files_bytes = lakehouses
                .iter()
                .fold(0u64, |acc, l| acc.saturating_add(l.files_bytes));
            let total_bytes = tables_active_bytes
                .saturating_add(tables_time_travel_bytes)
                .saturating_add(tables_orphan_bytes)
                .saturating_add(files_bytes);

            WorkspaceStorageBreakdown {
                workspace_id,
                workspace_name,
                tables_active_bytes,
                tables_time_travel_bytes,
                tables_orphan_bytes,
                files_bytes,
                total_bytes,
                wasted_pct: wasted_pct(tables_orphan_bytes, total_bytes),
                estimated_monthly_cost_usd: cost_usd(total_bytes, rate),
                estimated_reclaimable_monthly_cost_usd: cost_usd(tables_orphan_bytes, rate),
                lakehouses,
            }
        })
        .collect();

    workspaces.sort_by(|a, b| {
        b.total_bytes
            .cmp(&a.total_bytes)
            .then_with(|| a.workspace_name.cmp(&b.workspace_name))
    });

    let tables_active_bytes = workspaces
        .iter()
        .fold(0u64, |acc, w| acc.saturating_add(w.tables_active_bytes));
    let tables_time_travel_bytes = workspaces.iter().fold(0u64, |acc, w| {
        acc.saturating_add(w.tables_time_travel_bytes)
    });
    let tables_orphan_bytes = workspaces
        .iter()
        .fold(0u64, |acc, w| acc.saturating_add(w.tables_orphan_bytes));
    let files_bytes = workspaces
        .iter()
        .fold(0u64, |acc, w| acc.saturating_add(w.files_bytes));
    let total_bytes = tables_active_bytes
        .saturating_add(tables_time_travel_bytes)
        .saturating_add(tables_orphan_bytes)
        .saturating_add(files_bytes);

    TenantStorageBreakdown {
        price_per_gb_month: rate,
        tables_active_bytes,
        tables_time_travel_bytes,
        tables_orphan_bytes,
        files_bytes,
        total_bytes,
        wasted_pct: wasted_pct(tables_orphan_bytes, total_bytes),
        estimated_monthly_cost_usd: cost_usd(total_bytes, rate),
        estimated_reclaimable_monthly_cost_usd: cost_usd(tables_orphan_bytes, rate),
        workspaces,
    }
}

/// Serializes a [`TenantStorageBreakdown`] to pretty-printed JSON.
pub fn storage_breakdown_to_json(
    report: &TenantStorageBreakdown,
) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

/// Renders a [`TenantStorageBreakdown`] as a Markdown report.
pub fn storage_breakdown_to_markdown(report: &TenantStorageBreakdown) -> String {
    let mut out = format!(
        "# OneLake Storage & Orphan-File Cost Breakdown\n\n\
         **Rate:** ${:.4}/GB-month | **Total:** {:.2} GB (${:.2}/mo) | **Orphan waste:** {:.2} GB ({:.1}%, reclaimable ${:.2}/mo)\n\n\
         | Workspace | Lakehouse | Active GB | Time Travel GB | Orphan GB | Files GB | Total GB | Wasted % | Monthly USD |\n\
         |---|---|---:|---:|---:|---:|---:|---:|---:|\n",
        report.price_per_gb_month,
        bytes_to_gb(report.total_bytes),
        report.estimated_monthly_cost_usd,
        bytes_to_gb(report.tables_orphan_bytes),
        report.wasted_pct,
        report.estimated_reclaimable_monthly_cost_usd,
    );

    for ws in &report.workspaces {
        for lh in &ws.lakehouses {
            out.push_str(&format!(
                "| {} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1}% | ${:.2} |\n",
                md_cell(&ws.workspace_name),
                md_cell(&lh.lakehouse_name),
                bytes_to_gb(lh.tables_active_bytes),
                bytes_to_gb(lh.tables_time_travel_bytes),
                bytes_to_gb(lh.tables_orphan_bytes),
                bytes_to_gb(lh.files_bytes),
                bytes_to_gb(lh.total_bytes),
                lh.wasted_pct,
                lh.estimated_monthly_cost_usd,
            ));
        }
    }

    out
}

/// Renders a [`TenantStorageBreakdown`] as RFC 4180 CSV (one row per Lakehouse)
/// with formula-injection protection.
pub fn storage_breakdown_to_csv(report: &TenantStorageBreakdown) -> String {
    let mut out = String::from(
        "workspace_id,workspace_name,lakehouse_id,lakehouse_name,tables_active_bytes,tables_time_travel_bytes,tables_orphan_bytes,files_bytes,total_bytes,wasted_pct,estimated_monthly_cost_usd,estimated_reclaimable_monthly_cost_usd\n",
    );
    for ws in &report.workspaces {
        for lh in &ws.lakehouses {
            let cells = [
                csv_field(&ws.workspace_id),
                csv_field(&ws.workspace_name),
                csv_field(&lh.lakehouse_id),
                csv_field(&lh.lakehouse_name),
                lh.tables_active_bytes.to_string(),
                lh.tables_time_travel_bytes.to_string(),
                lh.tables_orphan_bytes.to_string(),
                lh.files_bytes.to_string(),
                lh.total_bytes.to_string(),
                format!("{:.2}", lh.wasted_pct),
                format!("{:.2}", lh.estimated_monthly_cost_usd),
                format!("{:.2}", lh.estimated_reclaimable_monthly_cost_usd),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        }
    }
    out
}

/// Generates a deterministic sample [`TenantStorageBreakdown`] across two
/// workspaces and three Lakehouses using [`DEFAULT_ONELAKE_PRICE_PER_GB_MONTH`].
pub fn sample_storage_breakdown() -> TenantStorageBreakdown {
    let gb: u64 = 1024 * 1024 * 1024;
    let inputs = vec![
        LakehouseStorageInput {
            workspace_id: "ws-sales-prod".into(),
            workspace_name: "Sales Prod".into(),
            lakehouse_id: "lh-gold".into(),
            lakehouse_name: "Gold_Lakehouse".into(),
            files_bytes: 120 * gb,
            tables: vec![
                TableStorageInput {
                    table_name: "orders".into(),
                    active_bytes: 640 * gb,
                    time_travel_bytes: 180 * gb,
                    orphan_bytes: 420 * gb,
                },
                TableStorageInput {
                    table_name: "daily_revenue".into(),
                    active_bytes: 220 * gb,
                    time_travel_bytes: 30 * gb,
                    orphan_bytes: 10 * gb,
                },
            ],
        },
        LakehouseStorageInput {
            workspace_id: "ws-sales-prod".into(),
            workspace_name: "Sales Prod".into(),
            lakehouse_id: "lh-bronze".into(),
            lakehouse_name: "Bronze_Lakehouse".into(),
            files_bytes: 850 * gb,
            tables: vec![TableStorageInput {
                table_name: "dbo.raw_orders".into(),
                active_bytes: 500 * gb,
                time_travel_bytes: 120 * gb,
                orphan_bytes: 980 * gb,
            }],
        },
        LakehouseStorageInput {
            workspace_id: "ws-finance-prod".into(),
            workspace_name: "Finance Prod".into(),
            lakehouse_id: "lh-ledger".into(),
            lakehouse_name: "Ledger_Lakehouse".into(),
            files_bytes: 40 * gb,
            tables: vec![TableStorageInput {
                table_name: "gl_entries".into(),
                active_bytes: 310 * gb,
                time_travel_bytes: 90 * gb,
                orphan_bytes: 55 * gb,
            }],
        },
    ];

    analyze_storage_breakdown(&inputs, DEFAULT_ONELAKE_PRICE_PER_GB_MONTH)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn rolls_up_table_lakehouse_workspace_and_tenant_totals() {
        let report = sample_storage_breakdown();
        assert_eq!(report.workspaces.len(), 2);
        assert_eq!(report.workspaces[0].workspace_name, "Sales Prod");
        assert_eq!(report.workspaces[0].lakehouses.len(), 2);
        assert_eq!(report.workspaces[1].workspace_name, "Finance Prod");

        let expected_active = (640 + 220 + 500 + 310) * GB;
        let expected_tt = (180 + 30 + 120 + 90) * GB;
        let expected_orphan = (420 + 10 + 980 + 55) * GB;
        let expected_files = (120 + 850 + 40) * GB;
        let expected_total = expected_active + expected_tt + expected_orphan + expected_files;

        assert_eq!(report.tables_active_bytes, expected_active);
        assert_eq!(report.tables_time_travel_bytes, expected_tt);
        assert_eq!(report.tables_orphan_bytes, expected_orphan);
        assert_eq!(report.files_bytes, expected_files);
        assert_eq!(report.total_bytes, expected_total);

        let expected_cost = round2((expected_total as f64 / BYTES_PER_GB) * 0.023);
        assert_eq!(report.estimated_monthly_cost_usd, expected_cost);
        assert!(report.wasted_pct > 30.0);
        assert!(report.estimated_reclaimable_monthly_cost_usd > 30.0);
    }

    #[test]
    fn handles_empty_and_zero_byte_inputs_without_nan() {
        let empty = analyze_storage_breakdown(&[], DEFAULT_ONELAKE_PRICE_PER_GB_MONTH);
        assert_eq!(empty.total_bytes, 0);
        assert_eq!(empty.wasted_pct, 0.0);
        assert_eq!(empty.estimated_monthly_cost_usd, 0.0);

        let zero_lh = analyze_storage_breakdown(
            &[LakehouseStorageInput {
                workspace_id: "w1".into(),
                workspace_name: "Empty WS".into(),
                lakehouse_id: "l1".into(),
                lakehouse_name: "Empty LH".into(),
                files_bytes: 0,
                tables: vec![],
            }],
            f64::NAN,
        );
        assert_eq!(
            zero_lh.price_per_gb_month,
            DEFAULT_ONELAKE_PRICE_PER_GB_MONTH
        );
        assert_eq!(zero_lh.workspaces[0].wasted_pct, 0.0);
    }

    #[test]
    fn exporters_round_trip_and_format_cleanly() {
        let report = sample_storage_breakdown();

        let json_str = storage_breakdown_to_json(&report).expect("json");
        let parsed: TenantStorageBreakdown = serde_json::from_str(&json_str).expect("parse json");
        assert_eq!(parsed.total_bytes, report.total_bytes);

        let md = storage_breakdown_to_markdown(&report).replace("\r\n", "\n");
        assert!(md.contains("# OneLake Storage & Orphan-File Cost Breakdown"));
        assert!(md.contains("Bronze\\_Lakehouse") || md.contains("Bronze_Lakehouse"));

        let csv = storage_breakdown_to_csv(&report).replace("\r\n", "\n");
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].starts_with("workspace_id,workspace_name,"));
    }
}

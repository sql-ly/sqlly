//! OneLake Storage & Orphan-File Cost Breakdown.
//!
//! Rolls up OneLake storage consumption across tables (`active_bytes`,
//! `time_travel_bytes`, `orphan_bytes`), Lakehouse `Files/` folders,
//! Lakehouses, Workspaces, and the full Tenant, estimating monthly storage
//! costs and reclaimable waste from the price the caller names. Without a price
//! the report has bytes and no amounts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::capacity::price::{PriceSource, format_amount};
use crate::export::{csv_field, md_cell};

/// What a GB (1024^3 bytes) of OneLake storage costs for a month.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StoragePrice {
    pub per_gb_month: f64,
    /// ISO 4217 code, such as `USD`.
    pub currency: String,
    /// Azure region name, such as `eastus2`; empty when the user typed a
    /// price without one.
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub source: PriceSource,
}

impl StoragePrice {
    /// The price with its origin, to stand next to the amounts.
    fn describe(&self) -> String {
        let from = match self.source {
            PriceSource::RetailApi { fetched_at } => {
                format!("Azure price list, read {}", fetched_at.format("%Y-%m-%d"))
            }
            PriceSource::Entered => "entered price".to_string(),
        };
        let region = if self.region.is_empty() {
            "region not named"
        } else {
            &self.region
        };
        format!(
            "{} {} per GB-month ({region}, {from})",
            self.per_gb_month, self.currency
        )
    }
}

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
    pub estimated_monthly_cost: Option<f64>,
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
    pub estimated_monthly_cost: Option<f64>,
    pub estimated_reclaimable_monthly_cost: Option<f64>,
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
    pub estimated_monthly_cost: Option<f64>,
    pub estimated_reclaimable_monthly_cost: Option<f64>,
    pub lakehouses: Vec<LakehouseStorageBreakdown>,
}

/// Tenant-wide OneLake storage and orphan-file cost breakdown.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantStorageBreakdown {
    /// The price behind every amount. Without it every amount is `None`.
    pub price: Option<StoragePrice>,
    pub tables_active_bytes: u64,
    pub tables_time_travel_bytes: u64,
    pub tables_orphan_bytes: u64,
    pub files_bytes: u64,
    pub total_bytes: u64,
    pub wasted_pct: f64,
    pub estimated_monthly_cost: Option<f64>,
    pub estimated_reclaimable_monthly_cost: Option<f64>,
    pub workspaces: Vec<WorkspaceStorageBreakdown>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn cost(bytes: u64, price: Option<&StoragePrice>) -> Option<f64> {
    price.map(|p| (bytes as f64 / BYTES_PER_GB) * p.per_gb_month)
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
/// workspace, and tenant. A price that is not a number of zero or more is
/// the same as none.
pub fn analyze_storage_breakdown(
    inputs: &[LakehouseStorageInput],
    price: Option<&StoragePrice>,
) -> TenantStorageBreakdown {
    let price = price.filter(|p| p.per_gb_month.is_finite() && p.per_gb_month >= 0.0);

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
                    estimated_monthly_cost: cost(total_bytes, price),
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
            estimated_monthly_cost: cost(total_bytes, price),
            estimated_reclaimable_monthly_cost: cost(tables_orphan_bytes, price),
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
                estimated_monthly_cost: cost(total_bytes, price),
                estimated_reclaimable_monthly_cost: cost(tables_orphan_bytes, price),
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
        price: price.cloned(),
        tables_active_bytes,
        tables_time_travel_bytes,
        tables_orphan_bytes,
        files_bytes,
        total_bytes,
        wasted_pct: wasted_pct(tables_orphan_bytes, total_bytes),
        estimated_monthly_cost: cost(total_bytes, price),
        estimated_reclaimable_monthly_cost: cost(tables_orphan_bytes, price),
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
    let amount = |v: Option<f64>| match (v, &report.price) {
        (Some(v), Some(p)) => md_cell(&format_amount(v, &p.currency)),
        _ => "not known".to_string(),
    };
    let price = report.price.as_ref().map_or_else(
        || "none given, so no costs are shown".to_string(),
        StoragePrice::describe,
    );
    let mut out = format!(
        "# OneLake Storage & Orphan-File Cost Breakdown\n\n\
         **Price:** {} | **Total:** {:.2} GB ({} per month) | **Orphan waste:** {:.2} GB ({:.1}%, reclaimable {} per month)\n\n\
         | Workspace | Lakehouse | Active GB | Time Travel GB | Orphan GB | Files GB | Total GB | Wasted % | Monthly cost |\n\
         |---|---|---:|---:|---:|---:|---:|---:|---:|\n",
        md_cell(&price),
        bytes_to_gb(report.total_bytes),
        amount(report.estimated_monthly_cost),
        bytes_to_gb(report.tables_orphan_bytes),
        report.wasted_pct,
        amount(report.estimated_reclaimable_monthly_cost),
    );

    for ws in &report.workspaces {
        for lh in &ws.lakehouses {
            out.push_str(&format!(
                "| {} | {} | {:.2} | {:.2} | {:.2} | {:.2} | {:.2} | {:.1}% | {} |\n",
                md_cell(&ws.workspace_name),
                md_cell(&lh.lakehouse_name),
                bytes_to_gb(lh.tables_active_bytes),
                bytes_to_gb(lh.tables_time_travel_bytes),
                bytes_to_gb(lh.tables_orphan_bytes),
                bytes_to_gb(lh.files_bytes),
                bytes_to_gb(lh.total_bytes),
                lh.wasted_pct,
                amount(lh.estimated_monthly_cost),
            ));
        }
    }

    out
}

/// Renders a [`TenantStorageBreakdown`] as RFC 4180 CSV (one row per Lakehouse)
/// with formula-injection protection. Amounts are empty without a price.
pub fn storage_breakdown_to_csv(report: &TenantStorageBreakdown) -> String {
    let mut out = String::from(
        "workspace_id,workspace_name,lakehouse_id,lakehouse_name,tables_active_bytes,tables_time_travel_bytes,tables_orphan_bytes,files_bytes,total_bytes,wasted_pct,estimated_monthly_cost,estimated_reclaimable_monthly_cost,currency,price_per_gb_month,price_region\n",
    );
    let amount = |v: Option<f64>| v.map(|v| format!("{v:.2}")).unwrap_or_default();
    let (currency, per_gb, region) = report.price.as_ref().map_or_else(Default::default, |p| {
        (
            csv_field(&p.currency),
            p.per_gb_month.to_string(),
            csv_field(&p.region),
        )
    });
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
                amount(lh.estimated_monthly_cost),
                amount(lh.estimated_reclaimable_monthly_cost),
                currency.clone(),
                per_gb.clone(),
                region.clone(),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        }
    }
    out
}

/// Generates a deterministic sample [`TenantStorageBreakdown`] across two
/// workspaces and three Lakehouses at [`sample_storage_price`].
pub fn sample_storage_breakdown() -> TenantStorageBreakdown {
    analyze_storage_breakdown(&sample_storage_inputs(), Some(&sample_storage_price()))
}

/// The invented storage price of the sample tenant.
pub fn sample_storage_price() -> StoragePrice {
    let capacity = crate::capacity::sample::price();
    StoragePrice {
        per_gb_month: 0.024,
        currency: capacity.currency,
        region: capacity.region,
        source: capacity.source,
    }
}

/// The byte counts behind [`sample_storage_breakdown`].
pub fn sample_storage_inputs() -> Vec<LakehouseStorageInput> {
    let gb: u64 = 1024 * 1024 * 1024;
    vec![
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
    ]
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

        let expected_cost = (expected_total as f64 / BYTES_PER_GB) * 0.024;
        assert!((report.estimated_monthly_cost.unwrap() - expected_cost).abs() < 1e-9);
        assert!(report.wasted_pct > 30.0);
        assert!(report.estimated_reclaimable_monthly_cost.unwrap() > 30.0);
    }

    #[test]
    fn handles_empty_and_zero_byte_inputs_without_nan() {
        let empty = analyze_storage_breakdown(&[], Some(&sample_storage_price()));
        assert_eq!(empty.total_bytes, 0);
        assert_eq!(empty.wasted_pct, 0.0);
        assert_eq!(empty.estimated_monthly_cost, Some(0.0));

        let zero_lh = analyze_storage_breakdown(
            &[LakehouseStorageInput {
                workspace_id: "w1".into(),
                workspace_name: "Empty WS".into(),
                lakehouse_id: "l1".into(),
                lakehouse_name: "Empty LH".into(),
                files_bytes: 0,
                tables: vec![],
            }],
            Some(&StoragePrice {
                per_gb_month: f64::NAN,
                ..sample_storage_price()
            }),
        );
        assert_eq!(zero_lh.price, None, "no price is made up for a bad one");
        assert_eq!(zero_lh.estimated_monthly_cost, None);
        assert_eq!(zero_lh.workspaces[0].wasted_pct, 0.0);
    }

    #[test]
    fn an_amount_names_its_price_and_is_left_out_without_one() {
        let inputs = sample_storage_inputs();
        let none = analyze_storage_breakdown(&inputs, None);
        assert_eq!(
            none.workspaces[0].lakehouses[0].estimated_monthly_cost,
            None
        );
        let md = storage_breakdown_to_markdown(&none);
        assert!(md.contains("no costs are shown") && !md.contains('$') && !md.contains("USD"));
        assert!(
            storage_breakdown_to_csv(&none)
                .lines()
                .nth(1)
                .unwrap()
                .ends_with(",,,,,")
        );

        let euro = StoragePrice {
            per_gb_month: 0.03,
            currency: "EUR".into(),
            region: "westeurope".into(),
            source: PriceSource::Entered,
        };
        let priced = analyze_storage_breakdown(&inputs, Some(&euro));
        let md = storage_breakdown_to_markdown(&priced);
        assert!(md.contains("0.03 EUR per GB-month (westeurope, entered price)"));
        assert!(!md.contains('$'));
        let csv = storage_breakdown_to_csv(&priced);
        assert!(
            csv.lines()
                .nth(1)
                .unwrap()
                .ends_with(",EUR,0.03,westeurope")
        );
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

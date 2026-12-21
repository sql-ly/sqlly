//! Direct Lake Framing & Staleness Monitor for Microsoft Fabric.
//!
//! Correlates each Direct Lake Semantic Model's refresh history against the
//! backing Lakehouse Delta commit timeline to determine which Delta version is
//! currently framed in memory, how many commits behind the Lakehouse it lags,
//! and whether the latest framing attempt failed.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};

/// Execution status of a semantic model refresh / framing run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefreshStatus {
    Completed,
    Failed,
    InProgress,
}

impl RefreshStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::InProgress => "InProgress",
        }
    }
}

/// Kind of semantic model refresh operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefreshType {
    Full,
    Automatic,
    Framing,
}

impl RefreshType {
    pub fn label(self) -> &'static str {
        match self {
            Self::Full => "Full",
            Self::Automatic => "Automatic",
            Self::Framing => "Framing",
        }
    }
}

/// One refresh or framing execution record for a Semantic Model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticModelRefreshRecord {
    pub model_name: String,
    pub workspace: String,
    pub refresh_id: String,
    pub status: RefreshStatus,
    pub refresh_type: RefreshType,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub error_message: Option<String>,
}

/// Lightweight reference to one Delta commit version and its UTC timestamp.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaCommitRef {
    pub version: u64,
    pub timestamp: String,
}

/// Observed Delta log state for a backing Lakehouse table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LakehouseTableDeltaState {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub latest_version: u64,
    pub latest_commit_time: String,
    pub commits: Vec<DeltaCommitRef>,
}

/// Binding between one table in a Direct Lake Semantic Model and its backing
/// Lakehouse Delta table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectLakeTableBinding {
    pub model_name: String,
    pub model_table: String,
    pub lakehouse: String,
    pub delta_table: String,
}

/// Framing freshness classification for a Direct Lake table binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FramingStatus {
    Fresh,
    Stale { commits_behind: u64 },
    FramingFailed { error: String },
    NeverRefreshed,
    UnknownDelta,
}

impl FramingStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Fresh => "Fresh",
            Self::Stale { .. } => "Stale",
            Self::FramingFailed { .. } => "FramingFailed",
            Self::NeverRefreshed => "NeverRefreshed",
            Self::UnknownDelta => "UnknownDelta",
        }
    }

    fn sort_rank(&self) -> u8 {
        match self {
            Self::FramingFailed { .. } => 0,
            Self::Stale { .. } => 1,
            Self::NeverRefreshed => 2,
            Self::UnknownDelta => 3,
            Self::Fresh => 4,
        }
    }
}

/// Framing correlation result for one Direct Lake table binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableFramingEntry {
    pub model_name: String,
    pub workspace: String,
    pub model_table: String,
    pub lakehouse: String,
    pub delta_table: String,
    pub status: FramingStatus,
    pub framed_version: Option<u64>,
    pub lakehouse_version: Option<u64>,
    pub commits_behind: Option<u64>,
    pub last_refresh_at: Option<String>,
    pub latest_commit_at: Option<String>,
    pub summary: String,
}

/// Full Direct Lake framing & staleness report across all analyzed bindings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FramingReport {
    pub total_bindings: usize,
    pub fresh_count: usize,
    pub stale_count: usize,
    pub failed_count: usize,
    pub never_refreshed_count: usize,
    pub unknown_delta_count: usize,
    pub entries: Vec<TableFramingEntry>,
}

fn parse_ts(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn ts_lte(a: &str, b: &str) -> bool {
    match (parse_ts(a), parse_ts(b)) {
        (Some(da), Some(db)) => da <= db,
        _ => a <= b,
    }
}

fn ts_gte(a: &str, b: &str) -> bool {
    match (parse_ts(a), parse_ts(b)) {
        (Some(da), Some(db)) => da >= db,
        _ => a >= b,
    }
}

fn effective_refresh_time(r: &SemanticModelRefreshRecord) -> &str {
    r.ended_at.as_deref().unwrap_or(r.started_at.as_str())
}

fn compute_framed_version(
    refresh_ts: &str,
    delta: &LakehouseTableDeltaState,
) -> (Option<u64>, u64) {
    if ts_gte(refresh_ts, &delta.latest_commit_time) {
        return (Some(delta.latest_version), 0);
    }
    if delta.commits.is_empty() {
        return (None, 1);
    }
    let framed = delta
        .commits
        .iter()
        .filter(|c| ts_lte(&c.timestamp, refresh_ts))
        .map(|c| c.version)
        .max();
    match framed {
        Some(v) => (Some(v), delta.latest_version.saturating_sub(v)),
        None => {
            // Refresh happened before the oldest commit in the retained window.
            let behind = delta
                .commits
                .iter()
                .filter(|c| !ts_lte(&c.timestamp, refresh_ts))
                .count() as u64;
            (None, behind.max(1))
        }
    }
}

/// Correlate Direct Lake table bindings with semantic model refresh records
/// and backing Lakehouse Delta commit timelines.
pub fn analyze_direct_lake_framing(
    bindings: &[DirectLakeTableBinding],
    refreshes: &[SemanticModelRefreshRecord],
    delta_states: &[LakehouseTableDeltaState],
) -> FramingReport {
    let mut entries = Vec::with_capacity(bindings.len());

    for binding in bindings {
        let delta = delta_states.iter().find(|d| {
            d.lakehouse.eq_ignore_ascii_case(&binding.lakehouse)
                && d.table.eq_ignore_ascii_case(&binding.delta_table)
        });

        let mut model_refreshes: Vec<&SemanticModelRefreshRecord> = refreshes
            .iter()
            .filter(|r| r.model_name.eq_ignore_ascii_case(&binding.model_name))
            .collect();
        model_refreshes.sort_by(|a, b| {
            let ta = effective_refresh_time(a);
            let tb = effective_refresh_time(b);
            match (parse_ts(tb), parse_ts(ta)) {
                (Some(db), Some(da)) => db.cmp(&da),
                _ => tb.cmp(ta),
            }
        });

        let latest_overall = model_refreshes.first().copied();
        let latest_completed = model_refreshes
            .iter()
            .copied()
            .find(|r| r.status == RefreshStatus::Completed);

        let workspace = latest_overall
            .map(|r| r.workspace.clone())
            .or_else(|| delta.map(|d| d.workspace.clone()))
            .unwrap_or_default();

        let lakehouse_version = delta.map(|d| d.latest_version);
        let latest_commit_at = delta.map(|d| d.latest_commit_time.clone());

        let (status, framed_version, commits_behind, last_refresh_at, summary) =
            match latest_overall {
                None => {
                    let msg = match lakehouse_version {
                        Some(lv) => {
                            format!("Model has never been refreshed; Lakehouse is at Delta v{lv}.")
                        }
                        None => "Model has never been refreshed and Delta state is unknown.".into(),
                    };
                    (FramingStatus::NeverRefreshed, None, None, None, msg)
                }
                Some(latest) if latest.status == RefreshStatus::Failed => {
                    let err = latest
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Framing refresh failed".into());
                    let (fv, behind) = match (latest_completed, delta) {
                        (Some(comp), Some(d)) => {
                            let (v, b) = compute_framed_version(effective_refresh_time(comp), d);
                            (v, Some(b))
                        }
                        _ => (None, None),
                    };
                    let msg = match (fv, lakehouse_version) {
                        (Some(v), Some(lv)) => format!(
                            "Latest framing failed ({err}); last framed at Delta v{v}, Lakehouse is at v{lv}."
                        ),
                        _ => format!("Latest framing failed: {err}."),
                    };
                    (
                        FramingStatus::FramingFailed { error: err },
                        fv,
                        behind,
                        Some(effective_refresh_time(latest).to_string()),
                        msg,
                    )
                }
                Some(_) => match latest_completed {
                    None => {
                        let msg = match lakehouse_version {
                            Some(lv) => format!(
                                "No completed refresh yet (refresh in progress); Lakehouse is at Delta v{lv}."
                            ),
                            None => "No completed refresh yet and Delta state is unknown.".into(),
                        };
                        (
                            FramingStatus::NeverRefreshed,
                            None,
                            None,
                            latest_overall.map(|r| effective_refresh_time(r).to_string()),
                            msg,
                        )
                    }
                    Some(comp) => {
                        let comp_ts = effective_refresh_time(comp).to_string();
                        match delta {
                            None => (
                                FramingStatus::UnknownDelta,
                                None,
                                None,
                                Some(comp_ts),
                                "Model refreshed, but backing Lakehouse Delta state was not found."
                                    .into(),
                            ),
                            Some(d) => {
                                let (fv, behind) = compute_framed_version(&comp_ts, d);
                                if behind == 0 {
                                    let ver = fv.unwrap_or(d.latest_version);
                                    (
                                        FramingStatus::Fresh,
                                        Some(ver),
                                        Some(0),
                                        Some(comp_ts),
                                        format!(
                                            "Model framed at Delta v{ver}; Lakehouse is at v{} (fresh).",
                                            d.latest_version
                                        ),
                                    )
                                } else {
                                    let msg = match fv {
                                        Some(v) => format!(
                                            "Model framed at Delta v{v}; Lakehouse is at v{} ({behind} commit(s) behind).",
                                            d.latest_version
                                        ),
                                        None => format!(
                                            "Model framed before oldest recorded commit; Lakehouse is at v{} ({behind}+ commit(s) behind).",
                                            d.latest_version
                                        ),
                                    };
                                    (
                                        FramingStatus::Stale {
                                            commits_behind: behind,
                                        },
                                        fv,
                                        Some(behind),
                                        Some(comp_ts),
                                        msg,
                                    )
                                }
                            }
                        }
                    }
                },
            };

        entries.push(TableFramingEntry {
            model_name: binding.model_name.clone(),
            workspace,
            model_table: binding.model_table.clone(),
            lakehouse: binding.lakehouse.clone(),
            delta_table: binding.delta_table.clone(),
            status,
            framed_version,
            lakehouse_version,
            commits_behind,
            last_refresh_at,
            latest_commit_at,
            summary,
        });
    }

    entries.sort_by(|a, b| {
        a.status
            .sort_rank()
            .cmp(&b.status.sort_rank())
            .then_with(|| b.commits_behind.cmp(&a.commits_behind))
            .then_with(|| a.model_name.cmp(&b.model_name))
            .then_with(|| a.model_table.cmp(&b.model_table))
    });

    let fresh_count = entries
        .iter()
        .filter(|e| matches!(e.status, FramingStatus::Fresh))
        .count();
    let stale_count = entries
        .iter()
        .filter(|e| matches!(e.status, FramingStatus::Stale { .. }))
        .count();
    let failed_count = entries
        .iter()
        .filter(|e| matches!(e.status, FramingStatus::FramingFailed { .. }))
        .count();
    let never_refreshed_count = entries
        .iter()
        .filter(|e| matches!(e.status, FramingStatus::NeverRefreshed))
        .count();
    let unknown_delta_count = entries
        .iter()
        .filter(|e| matches!(e.status, FramingStatus::UnknownDelta))
        .count();

    FramingReport {
        total_bindings: entries.len(),
        fresh_count,
        stale_count,
        failed_count,
        never_refreshed_count,
        unknown_delta_count,
        entries,
    }
}

/// Export a [`FramingReport`] as pretty-printed JSON.
pub fn framing_to_json(report: &FramingReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

/// Export a [`FramingReport`] as a Markdown report.
pub fn framing_to_markdown(report: &FramingReport) -> String {
    let mut out = format!(
        "# Direct Lake Framing & Staleness Report\n\nAnalyzed **{}** table binding(s) — **{}** fresh, **{}** stale, **{}** failed, **{}** never refreshed, **{}** unknown Delta.\n\n",
        report.total_bindings,
        report.fresh_count,
        report.stale_count,
        report.failed_count,
        report.never_refreshed_count,
        report.unknown_delta_count,
    );
    if report.entries.is_empty() {
        out.push_str("No Direct Lake table bindings found.\n");
        return out;
    }
    out.push_str(
        "| Status | Model | Table | Lakehouse.Delta | Framed | Lakehouse | Behind | Summary |\n|---|---|---|---|---:|---:|---:|---|\n",
    );
    for e in &report.entries {
        let fv = e
            .framed_version
            .map(|v| format!("v{v}"))
            .unwrap_or_else(|| "—".into());
        let lv = e
            .lakehouse_version
            .map(|v| format!("v{v}"))
            .unwrap_or_else(|| "—".into());
        let behind = e
            .commits_behind
            .map(|b| b.to_string())
            .unwrap_or_else(|| "—".into());
        out.push_str(&format!(
            "| **{}** | {} | {} | {}.{} | {} | {} | {} | {} |\n",
            e.status.label(),
            md_cell(&e.model_name),
            md_cell(&e.model_table),
            md_cell(&e.lakehouse),
            md_cell(&e.delta_table),
            fv,
            lv,
            behind,
            md_cell(&e.summary),
        ));
    }
    out
}

/// Export a [`FramingReport`] as RFC 4180 CSV.
pub fn framing_to_csv(report: &FramingReport) -> String {
    let mut out = String::from(
        "status,workspace,model,model_table,lakehouse,delta_table,framed_version,lakehouse_version,commits_behind,last_refresh_at,latest_commit_at,summary\n",
    );
    for e in &report.entries {
        let cells = [
            csv_field(e.status.label()),
            csv_field(&e.workspace),
            csv_field(&e.model_name),
            csv_field(&e.model_table),
            csv_field(&e.lakehouse),
            csv_field(&e.delta_table),
            e.framed_version.map(|v| v.to_string()).unwrap_or_default(),
            e.lakehouse_version
                .map(|v| v.to_string())
                .unwrap_or_default(),
            e.commits_behind.map(|b| b.to_string()).unwrap_or_default(),
            csv_field(e.last_refresh_at.as_deref().unwrap_or("")),
            csv_field(e.latest_commit_at.as_deref().unwrap_or("")),
            csv_field(&e.summary),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

/// Build a realistic sample [`FramingReport`] covering fresh, stale, failed,
/// and never-refreshed bindings.
pub fn sample_framing_report() -> FramingReport {
    let bindings = vec![
        DirectLakeTableBinding {
            model_name: "RetailSales".into(),
            model_table: "Orders".into(),
            lakehouse: "RetailGold".into(),
            delta_table: "orders".into(),
        },
        DirectLakeTableBinding {
            model_name: "RetailSales".into(),
            model_table: "Customers".into(),
            lakehouse: "RetailGold".into(),
            delta_table: "customers".into(),
        },
        DirectLakeTableBinding {
            model_name: "FinanceExec".into(),
            model_table: "Ledger".into(),
            lakehouse: "FinanceGold".into(),
            delta_table: "gl_ledger".into(),
        },
        DirectLakeTableBinding {
            model_name: "InventoryOps".into(),
            model_table: "StockLevels".into(),
            lakehouse: "OpsLakehouse".into(),
            delta_table: "stock_levels".into(),
        },
    ];

    let refreshes = vec![
        SemanticModelRefreshRecord {
            model_name: "RetailSales".into(),
            workspace: "Analytics Prod".into(),
            refresh_id: "ref-1001".into(),
            status: RefreshStatus::Completed,
            refresh_type: RefreshType::Framing,
            started_at: "2026-12-20T06:00:00Z".into(),
            ended_at: Some("2026-12-20T06:00:18Z".into()),
            error_message: None,
        },
        SemanticModelRefreshRecord {
            model_name: "FinanceExec".into(),
            workspace: "Finance Prod".into(),
            refresh_id: "ref-2001".into(),
            status: RefreshStatus::Completed,
            refresh_type: RefreshType::Automatic,
            started_at: "2026-12-19T22:00:00Z".into(),
            ended_at: Some("2026-12-19T22:00:25Z".into()),
            error_message: None,
        },
        SemanticModelRefreshRecord {
            model_name: "FinanceExec".into(),
            workspace: "Finance Prod".into(),
            refresh_id: "ref-2002".into(),
            status: RefreshStatus::Failed,
            refresh_type: RefreshType::Framing,
            started_at: "2026-12-20T07:00:00Z".into(),
            ended_at: Some("2026-12-20T07:00:09Z".into()),
            error_message: Some("OneLake guardrail exceeded on gl_ledger".into()),
        },
    ];

    let delta_states = vec![
        LakehouseTableDeltaState {
            workspace: "Analytics Prod".into(),
            lakehouse: "RetailGold".into(),
            table: "orders".into(),
            latest_version: 149,
            latest_commit_time: "2026-12-20T08:15:00Z".into(),
            commits: vec![
                DeltaCommitRef {
                    version: 142,
                    timestamp: "2026-12-20T05:50:00Z".into(),
                },
                DeltaCommitRef {
                    version: 145,
                    timestamp: "2026-12-20T06:30:00Z".into(),
                },
                DeltaCommitRef {
                    version: 149,
                    timestamp: "2026-12-20T08:15:00Z".into(),
                },
            ],
        },
        LakehouseTableDeltaState {
            workspace: "Analytics Prod".into(),
            lakehouse: "RetailGold".into(),
            table: "customers".into(),
            latest_version: 38,
            latest_commit_time: "2026-12-20T04:00:00Z".into(),
            commits: vec![DeltaCommitRef {
                version: 38,
                timestamp: "2026-12-20T04:00:00Z".into(),
            }],
        },
        LakehouseTableDeltaState {
            workspace: "Finance Prod".into(),
            lakehouse: "FinanceGold".into(),
            table: "gl_ledger".into(),
            latest_version: 91,
            latest_commit_time: "2026-12-20T06:45:00Z".into(),
            commits: vec![
                DeltaCommitRef {
                    version: 88,
                    timestamp: "2026-12-19T21:30:00Z".into(),
                },
                DeltaCommitRef {
                    version: 91,
                    timestamp: "2026-12-20T06:45:00Z".into(),
                },
            ],
        },
        LakehouseTableDeltaState {
            workspace: "Ops Prod".into(),
            lakehouse: "OpsLakehouse".into(),
            table: "stock_levels".into(),
            latest_version: 12,
            latest_commit_time: "2026-12-20T07:30:00Z".into(),
            commits: vec![DeltaCommitRef {
                version: 12,
                timestamp: "2026-12-20T07:30:00Z".into(),
            }],
        },
    ];

    analyze_direct_lake_framing(&bindings, &refreshes, &delta_states)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_report_classifies_fresh_stale_failed_and_never_refreshed() {
        let report = sample_framing_report();
        assert_eq!(report.total_bindings, 4);
        assert_eq!(report.fresh_count, 1);
        assert_eq!(report.stale_count, 1);
        assert_eq!(report.failed_count, 1);
        assert_eq!(report.never_refreshed_count, 1);
        assert_eq!(report.unknown_delta_count, 0);

        let orders = report
            .entries
            .iter()
            .find(|e| e.model_table == "Orders")
            .unwrap();
        assert_eq!(orders.status, FramingStatus::Stale { commits_behind: 7 });
        assert_eq!(orders.framed_version, Some(142));
        assert_eq!(orders.lakehouse_version, Some(149));
        assert!(orders.summary.contains("v142"));
        assert!(orders.summary.contains("v149"));

        let customers = report
            .entries
            .iter()
            .find(|e| e.model_table == "Customers")
            .unwrap();
        assert_eq!(customers.status, FramingStatus::Fresh);
        assert_eq!(customers.commits_behind, Some(0));

        let ledger = report
            .entries
            .iter()
            .find(|e| e.model_table == "Ledger")
            .unwrap();
        assert!(matches!(ledger.status, FramingStatus::FramingFailed { .. }));
        assert_eq!(ledger.framed_version, Some(88));

        let stock = report
            .entries
            .iter()
            .find(|e| e.model_table == "StockLevels")
            .unwrap();
        assert_eq!(stock.status, FramingStatus::NeverRefreshed);
    }

    #[test]
    fn handles_unknown_delta_and_exporters() {
        let bindings = vec![DirectLakeTableBinding {
            model_name: "OrphanModel".into(),
            model_table: "Events".into(),
            lakehouse: "MissingLH".into(),
            delta_table: "events".into(),
        }];
        let refreshes = vec![SemanticModelRefreshRecord {
            model_name: "OrphanModel".into(),
            workspace: "Dev".into(),
            refresh_id: "r1".into(),
            status: RefreshStatus::Completed,
            refresh_type: RefreshType::Full,
            started_at: "2026-12-20T01:00:00Z".into(),
            ended_at: Some("2026-12-20T01:01:00Z".into()),
            error_message: None,
        }];
        let report = analyze_direct_lake_framing(&bindings, &refreshes, &[]);
        assert_eq!(report.unknown_delta_count, 1);
        assert_eq!(report.entries[0].status, FramingStatus::UnknownDelta);

        let json = framing_to_json(&report).unwrap();
        assert!(json.contains("UnknownDelta"));
        let md = framing_to_markdown(&report);
        assert!(md.contains("# Direct Lake Framing & Staleness Report"));
        let csv = framing_to_csv(&report);
        assert!(csv.contains("UnknownDelta,Dev,OrphanModel,Events"));
    }
}

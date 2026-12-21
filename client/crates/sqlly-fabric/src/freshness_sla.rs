//! Data freshness SLA evaluation and Direct Lake → DirectQuery fallback
//! telemetry aggregation for Microsoft Fabric Lakehouses and Semantic Models.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};

/// SLA rule asserting maximum acceptable table staleness and optional non-zero
/// row ingestion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FreshnessSlaRule {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub max_staleness_hours: f64,
    /// When `true`, a recent commit or succeeded pipeline that added 0 rows is
    /// flagged as a silent freshness breach.
    pub require_non_zero_rows: bool,
}

/// Latest Delta log commit observation for a Lakehouse table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCommitObservation {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub last_commit_utc: DateTime<Utc>,
    pub last_operation: String,
    pub rows_added: u64,
    pub last_pipeline_status: Option<String>,
}

/// Telemetry record when a Direct Lake Semantic Model query fell back to
/// DirectQuery over the SQL Analytics Endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectLakeFallbackEvent {
    pub model_name: String,
    pub table_name: String,
    pub timestamp_utc: DateTime<Utc>,
    pub reason: String,
    pub query_duration_ms: u64,
    pub user_principal: String,
}

/// Compliance state for one table SLA rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FreshnessStatus {
    Healthy,
    Stale,
    SilentZeroRowBreach,
    MissingObservation,
}

impl FreshnessStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Healthy => "Healthy",
            Self::Stale => "Stale",
            Self::SilentZeroRowBreach => "Silent Breach (0 Rows)",
            Self::MissingObservation => "Missing Observation",
        }
    }

    pub fn is_compliant(self) -> bool {
        matches!(self, Self::Healthy)
    }
}

/// Evaluated SLA result for one table.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TableFreshnessResult {
    pub workspace: String,
    pub lakehouse: String,
    pub table: String,
    pub max_staleness_hours: f64,
    pub observed_staleness_hours: Option<f64>,
    pub rows_added: Option<u64>,
    pub last_pipeline_status: Option<String>,
    pub status: FreshnessStatus,
    pub detail: String,
}

/// Aggregated Direct Lake → DirectQuery fallback summary per `(model, table)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DirectLakeFallbackSummary {
    pub model_name: String,
    pub table_name: String,
    pub fallback_count: usize,
    pub avg_duration_ms: f64,
    pub max_duration_ms: u64,
    pub top_reasons: Vec<(String, usize)>,
    pub affected_users: Vec<String>,
}

/// Combined Data Freshness SLA & Direct Lake Fallback report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FreshnessSlaReport {
    pub evaluated_at_utc: DateTime<Utc>,
    pub total_rules: usize,
    pub compliant_rules: usize,
    pub breached_rules: usize,
    pub silent_zero_row_breaches: usize,
    pub compliance_pct: f64,
    pub table_results: Vec<TableFreshnessResult>,
    pub total_fallback_events: usize,
    pub fallback_summaries: Vec<DirectLakeFallbackSummary>,
}

fn table_key(workspace: &str, lakehouse: &str, table: &str) -> (String, String, String) {
    (
        workspace.to_ascii_lowercase(),
        lakehouse.to_ascii_lowercase(),
        table.to_ascii_lowercase(),
    )
}

/// Evaluate table freshness SLAs against Delta commit observations and
/// aggregate Direct Lake → DirectQuery fallback telemetry.
pub fn evaluate_freshness_and_fallbacks(
    now_utc: DateTime<Utc>,
    rules: &[FreshnessSlaRule],
    observations: &[TableCommitObservation],
    fallback_events: &[DirectLakeFallbackEvent],
) -> FreshnessSlaReport {
    let mut latest_obs: BTreeMap<(String, String, String), &TableCommitObservation> =
        BTreeMap::new();
    for obs in observations {
        let key = table_key(&obs.workspace, &obs.lakehouse, &obs.table);
        latest_obs
            .entry(key)
            .and_modify(|existing| {
                if obs.last_commit_utc > existing.last_commit_utc {
                    *existing = obs;
                }
            })
            .or_insert(obs);
    }

    let mut table_results = Vec::with_capacity(rules.len());
    let mut compliant_rules = 0_usize;
    let mut silent_zero_row_breaches = 0_usize;

    for rule in rules {
        let key = table_key(&rule.workspace, &rule.lakehouse, &rule.table);
        let result = match latest_obs.get(&key) {
            None => TableFreshnessResult {
                workspace: rule.workspace.clone(),
                lakehouse: rule.lakehouse.clone(),
                table: rule.table.clone(),
                max_staleness_hours: rule.max_staleness_hours,
                observed_staleness_hours: None,
                rows_added: None,
                last_pipeline_status: None,
                status: FreshnessStatus::MissingObservation,
                detail: format!(
                    "No Delta commit observation found for `{}.{}` in workspace `{}`.",
                    rule.lakehouse, rule.table, rule.workspace
                ),
            },
            Some(obs) => {
                let age_hours =
                    ((now_utc - obs.last_commit_utc).num_seconds() as f64 / 3600.0).max(0.0);
                let pipeline_succeeded = obs.last_pipeline_status.as_deref().is_some_and(|s| {
                    s.eq_ignore_ascii_case("succeeded") || s.eq_ignore_ascii_case("completed")
                });

                if age_hours > rule.max_staleness_hours {
                    TableFreshnessResult {
                        workspace: rule.workspace.clone(),
                        lakehouse: rule.lakehouse.clone(),
                        table: rule.table.clone(),
                        max_staleness_hours: rule.max_staleness_hours,
                        observed_staleness_hours: Some(age_hours),
                        rows_added: Some(obs.rows_added),
                        last_pipeline_status: obs.last_pipeline_status.clone(),
                        status: FreshnessStatus::Stale,
                        detail: format!(
                            "Last commit ({}) was {:.1}h ago, exceeding SLA of {:.1}h.",
                            obs.last_operation, age_hours, rule.max_staleness_hours
                        ),
                    }
                } else if rule.require_non_zero_rows && obs.rows_added == 0 {
                    silent_zero_row_breaches += 1;
                    let pipeline_note = if pipeline_succeeded {
                        "Pipeline reported Succeeded with 0 rows added"
                    } else {
                        "Latest commit added 0 rows"
                    };
                    TableFreshnessResult {
                        workspace: rule.workspace.clone(),
                        lakehouse: rule.lakehouse.clone(),
                        table: rule.table.clone(),
                        max_staleness_hours: rule.max_staleness_hours,
                        observed_staleness_hours: Some(age_hours),
                        rows_added: Some(0),
                        last_pipeline_status: obs.last_pipeline_status.clone(),
                        status: FreshnessStatus::SilentZeroRowBreach,
                        detail: format!(
                            "{pipeline_note} (operation={}, {:.1}h ago); silent freshness breach.",
                            obs.last_operation, age_hours
                        ),
                    }
                } else {
                    compliant_rules += 1;
                    TableFreshnessResult {
                        workspace: rule.workspace.clone(),
                        lakehouse: rule.lakehouse.clone(),
                        table: rule.table.clone(),
                        max_staleness_hours: rule.max_staleness_hours,
                        observed_staleness_hours: Some(age_hours),
                        rows_added: Some(obs.rows_added),
                        last_pipeline_status: obs.last_pipeline_status.clone(),
                        status: FreshnessStatus::Healthy,
                        detail: format!(
                            "Fresh ({:.1}h <= {:.1}h SLA, {} rows added via {}).",
                            age_hours, rule.max_staleness_hours, obs.rows_added, obs.last_operation
                        ),
                    }
                }
            }
        };
        table_results.push(result);
    }

    let total_rules = rules.len();
    let breached_rules = total_rules.saturating_sub(compliant_rules);
    let compliance_pct = if total_rules == 0 {
        100.0
    } else {
        (compliant_rules as f64 / total_rules as f64) * 100.0
    };

    let fallback_summaries = summarize_fallbacks(fallback_events);

    FreshnessSlaReport {
        evaluated_at_utc: now_utc,
        total_rules,
        compliant_rules,
        breached_rules,
        silent_zero_row_breaches,
        compliance_pct,
        table_results,
        total_fallback_events: fallback_events.len(),
        fallback_summaries,
    }
}

fn summarize_fallbacks(events: &[DirectLakeFallbackEvent]) -> Vec<DirectLakeFallbackSummary> {
    struct Acc {
        count: usize,
        total_ms: u128,
        max_ms: u64,
        reasons: BTreeMap<String, usize>,
        users: BTreeSet<String>,
    }

    let mut grouped: BTreeMap<(String, String), Acc> = BTreeMap::new();
    for ev in events {
        let entry = grouped
            .entry((ev.model_name.clone(), ev.table_name.clone()))
            .or_insert_with(|| Acc {
                count: 0,
                total_ms: 0,
                max_ms: 0,
                reasons: BTreeMap::new(),
                users: BTreeSet::new(),
            });
        entry.count += 1;
        entry.total_ms += u128::from(ev.query_duration_ms);
        entry.max_ms = entry.max_ms.max(ev.query_duration_ms);
        *entry.reasons.entry(ev.reason.clone()).or_insert(0) += 1;
        if !ev.user_principal.trim().is_empty() {
            entry.users.insert(ev.user_principal.clone());
        }
    }

    let mut out: Vec<DirectLakeFallbackSummary> = grouped
        .into_iter()
        .map(|((model_name, table_name), acc)| {
            let mut top_reasons: Vec<(String, usize)> = acc.reasons.into_iter().collect();
            top_reasons.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let avg_duration_ms = if acc.count == 0 {
                0.0
            } else {
                acc.total_ms as f64 / acc.count as f64
            };
            DirectLakeFallbackSummary {
                model_name,
                table_name,
                fallback_count: acc.count,
                avg_duration_ms,
                max_duration_ms: acc.max_ms,
                top_reasons,
                affected_users: acc.users.into_iter().collect(),
            }
        })
        .collect();
    out.sort_by(|a, b| {
        b.fallback_count
            .cmp(&a.fallback_count)
            .then_with(|| a.model_name.cmp(&b.model_name))
    });
    out
}

impl FreshnessSlaReport {
    /// Render a Markdown report covering SLA compliance and Direct Lake fallbacks.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Fabric Data Freshness SLAs & Direct Lake Fallback Report\n\n");
        out.push_str(&format!(
            "- **Evaluated:** {}\n- **SLA Compliance:** {:.1}% ({}/{} compliant, {} breached, {} silent 0-row)\n- **Direct Lake Fallbacks:** {} event(s) across {} table(s)\n\n",
            self.evaluated_at_utc.to_rfc3339(),
            self.compliance_pct,
            self.compliant_rules,
            self.total_rules,
            self.breached_rules,
            self.silent_zero_row_breaches,
            self.total_fallback_events,
            self.fallback_summaries.len()
        ));

        if !self.table_results.is_empty() {
            out.push_str("## Table Freshness SLAs\n\n");
            out.push_str("| Workspace | Lakehouse | Table | Status | Age (h) | SLA (h) | Rows Added | Detail |\n");
            out.push_str("| --- | --- | --- | --- | ---: | ---: | ---: | --- |\n");
            for r in &self.table_results {
                let age = r
                    .observed_staleness_hours
                    .map(|h| format!("{h:.1}"))
                    .unwrap_or_else(|| "—".into());
                let rows = r
                    .rows_added
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "—".into());
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {:.1} | {} | {} |\n",
                    md_cell(&r.workspace),
                    md_cell(&r.lakehouse),
                    md_cell(&r.table),
                    r.status.label(),
                    age,
                    r.max_staleness_hours,
                    rows,
                    md_cell(&r.detail)
                ));
            }
            out.push('\n');
        }

        if !self.fallback_summaries.is_empty() {
            out.push_str("## Direct Lake → DirectQuery Fallbacks\n\n");
            out.push_str(
                "| Semantic Model | Table | Fallbacks | Avg ms | Max ms | Top Reason | Users |\n",
            );
            out.push_str("| --- | --- | ---: | ---: | ---: | --- | ---: |\n");
            for fb in &self.fallback_summaries {
                let top_reason = fb
                    .top_reasons
                    .first()
                    .map(|(r, c)| format!("{r} ({c})"))
                    .unwrap_or_else(|| "—".into());
                out.push_str(&format!(
                    "| {} | {} | {} | {:.0} | {} | {} | {} |\n",
                    md_cell(&fb.model_name),
                    md_cell(&fb.table_name),
                    fb.fallback_count,
                    fb.avg_duration_ms,
                    fb.max_duration_ms,
                    md_cell(&top_reason),
                    fb.affected_users.len()
                ));
            }
            out.push('\n');
        }

        out
    }

    /// Render the SLA evaluation table as RFC 4180 CSV.
    pub fn to_csv(&self) -> String {
        let mut out = String::from(
            "workspace,lakehouse,table,status,observed_staleness_hours,max_staleness_hours,rows_added,last_pipeline_status,detail\r\n",
        );
        for r in &self.table_results {
            let cols = [
                csv_field(&r.workspace),
                csv_field(&r.lakehouse),
                csv_field(&r.table),
                csv_field(r.status.label()),
                r.observed_staleness_hours
                    .map(|h| format!("{h:.2}"))
                    .unwrap_or_default(),
                format!("{:.2}", r.max_staleness_hours),
                r.rows_added.map(|n| n.to_string()).unwrap_or_default(),
                csv_field(r.last_pipeline_status.as_deref().unwrap_or("")),
                csv_field(&r.detail),
            ];
            out.push_str(&cols.join(","));
            out.push_str("\r\n");
        }
        out
    }

    /// Render the full report as pretty-printed JSON.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn ts(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 15, hour, 0, 0).unwrap()
    }

    #[test]
    fn flags_silent_zero_row_breach_staleness_and_summarizes_fallbacks() {
        let now = ts(12);
        let rules = vec![
            FreshnessSlaRule {
                workspace: "Prod".into(),
                lakehouse: "Gold".into(),
                table: "fact_sales".into(),
                max_staleness_hours: 4.0,
                require_non_zero_rows: true,
            },
            FreshnessSlaRule {
                workspace: "Prod".into(),
                lakehouse: "Gold".into(),
                table: "fact_returns".into(),
                max_staleness_hours: 4.0,
                require_non_zero_rows: true,
            },
            FreshnessSlaRule {
                workspace: "Prod".into(),
                lakehouse: "Gold".into(),
                table: "dim_customer".into(),
                max_staleness_hours: 6.0,
                require_non_zero_rows: false,
            },
        ];
        let observations = vec![
            TableCommitObservation {
                workspace: "Prod".into(),
                lakehouse: "Gold".into(),
                table: "fact_sales".into(),
                last_commit_utc: ts(11),
                last_operation: "MERGE".into(),
                rows_added: 0,
                last_pipeline_status: Some("Succeeded".into()),
            },
            TableCommitObservation {
                workspace: "Prod".into(),
                lakehouse: "Gold".into(),
                table: "fact_returns".into(),
                last_commit_utc: ts(2),
                last_operation: "WRITE".into(),
                rows_added: 500,
                last_pipeline_status: Some("Succeeded".into()),
            },
            TableCommitObservation {
                workspace: "Prod".into(),
                lakehouse: "Gold".into(),
                table: "dim_customer".into(),
                last_commit_utc: ts(10),
                last_operation: "WRITE".into(),
                rows_added: 25,
                last_pipeline_status: Some("Succeeded".into()),
            },
        ];
        let fallbacks = vec![
            DirectLakeFallbackEvent {
                model_name: "Sales Executive".into(),
                table_name: "fact_sales".into(),
                timestamp_utc: ts(11),
                reason: "SQLViewNotSupportedInDirectLake".into(),
                query_duration_ms: 4200,
                user_principal: "ceo@contoso.com".into(),
            },
            DirectLakeFallbackEvent {
                model_name: "Sales Executive".into(),
                table_name: "fact_sales".into(),
                timestamp_utc: ts(11),
                reason: "RowGroupGuardrailExceeded".into(),
                query_duration_ms: 6800,
                user_principal: "cfo@contoso.com".into(),
            },
        ];

        let report = evaluate_freshness_and_fallbacks(now, &rules, &observations, &fallbacks);
        assert_eq!(report.total_rules, 3);
        assert_eq!(report.compliant_rules, 1);
        assert_eq!(report.breached_rules, 2);
        assert_eq!(report.silent_zero_row_breaches, 1);
        assert_eq!(
            report.table_results[0].status,
            FreshnessStatus::SilentZeroRowBreach
        );
        assert_eq!(report.table_results[1].status, FreshnessStatus::Stale);
        assert_eq!(report.table_results[2].status, FreshnessStatus::Healthy);
        assert_eq!(report.fallback_summaries.len(), 1);
        assert_eq!(report.fallback_summaries[0].fallback_count, 2);
        assert_eq!(report.fallback_summaries[0].affected_users.len(), 2);

        let md = report.to_markdown().replace("\r\n", "\n");
        assert!(md.contains("Silent Breach (0 Rows)"));
        assert!(md.contains("Sales Executive"));

        let csv = report.to_csv().replace("\r\n", "\n");
        assert!(csv.contains("fact_sales"));

        let json: serde_json::Value = serde_json::from_str(&report.to_json()).unwrap();
        assert_eq!(json["silent_zero_row_breaches"], 1);
    }
}

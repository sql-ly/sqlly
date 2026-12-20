//! Capacity & CU hotspot triage for Microsoft Fabric.
//!
//! Combines capacity assignments, item schedules, job run history, and Delta
//! table health to surface the concrete operational drivers behind Fabric
//! capacity throttling — schedule collision storms, retry loops, runaway job
//! durations, paused capacities, and small-file scan amplification.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};
use crate::insights;
use crate::jobs::JobStatus;
use crate::model::{Inventory, ResourceKey};
use crate::run_history::StoredRun;
use crate::schedules::{ItemSchedule, NextRuns, next_runs};
use crate::table_health::TableHealth;
use crate::workspace_meta::Capacity;

/// Severity of a capacity/compute hotspot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HotspotSeverity {
    Info,
    Warning,
    Critical,
}

impl HotspotSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Critical => "Critical",
        }
    }
}

/// Category of operational hotspot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HotspotKind {
    ScheduleStorm,
    RetryStorm,
    RunawayDuration,
    SmallFileTax,
    CapacityState,
}

impl HotspotKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ScheduleStorm => "Schedule collision",
            Self::RetryStorm => "Retry storm",
            Self::RunawayDuration => "Runaway duration",
            Self::SmallFileTax => "Small-file scan tax",
            Self::CapacityState => "Capacity state",
        }
    }
}

/// One prioritized operational hotspot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotspotFinding {
    pub severity: HotspotSeverity,
    pub kind: HotspotKind,
    pub title: String,
    pub detail: String,
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    pub item_key: Option<ResourceKey>,
    pub item_name: Option<String>,
    pub capacity_name: Option<String>,
    pub capacity_sku: Option<String>,
    pub metric: String,
    pub remediation: String,
    pub recommended_sql: Option<String>,
}

/// Aggregate hotspot triage report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotspotReport {
    pub generated_at: DateTime<Utc>,
    pub capacities_checked: usize,
    pub runs_checked: usize,
    pub schedules_checked: usize,
    pub tables_checked: usize,
    pub critical_count: usize,
    pub warning_count: usize,
    pub info_count: usize,
    pub findings: Vec<HotspotFinding>,
}

/// Inputs to [`analyze_hotspots`]. Any slice may be empty when that surface
/// has not been loaded yet.
pub struct HotspotInput<'a> {
    pub inventory: &'a Inventory,
    pub capacities: &'a [Capacity],
    pub runs: &'a [StoredRun],
    pub schedules: &'a [ItemSchedule],
    pub table_health: &'a [TableHealth],
    pub now: DateTime<Utc>,
}

/// Analyze operational hotspots across capacities, schedules, runs, and Delta
/// table health.
pub fn analyze_hotspots(input: HotspotInput<'_>) -> HotspotReport {
    let mut findings = Vec::new();
    let ws_map: HashMap<&str, &crate::model::Workspace> = input
        .inventory
        .workspaces
        .iter()
        .map(|w| (w.id.as_str(), w))
        .collect();
    let item_map: HashMap<ResourceKey, &crate::model::Item> = input
        .inventory
        .items
        .iter()
        .map(|i| (i.key.clone(), i))
        .collect();
    let cap_map: HashMap<&str, &Capacity> = input
        .capacities
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();

    // 1. Paused / inactive capacities hosting workspaces.
    for cap in input.capacities {
        if !cap.state.eq_ignore_ascii_case("Active") && !cap.state.is_empty() {
            let affected: Vec<&str> = input
                .inventory
                .workspaces
                .iter()
                .filter(|w| w.capacity_id.as_deref() == Some(cap.id.as_str()))
                .map(|w| w.display_name.as_str())
                .collect();
            if !affected.is_empty() {
                findings.push(HotspotFinding {
                    severity: HotspotSeverity::Critical,
                    kind: HotspotKind::CapacityState,
                    title: format!("Capacity {} ({}) is {}", cap.display_name, cap.sku, cap.state),
                    detail: format!(
                        "{} workspace(s) are assigned to this non-active capacity: {}.",
                        affected.len(),
                        affected.join(", ")
                    ),
                    workspace_id: None,
                    workspace_name: None,
                    item_key: None,
                    item_name: None,
                    capacity_name: Some(cap.display_name.clone()),
                    capacity_sku: Some(cap.sku.clone()),
                    metric: cap.state.clone(),
                    remediation: "Resume the capacity in the Azure/Fabric portal or reassign active workspaces to a running F-SKU.".into(),
                    recommended_sql: None,
                });
            }
        }
    }

    // 2. Schedule collision storms (5-minute UTC buckets over next 24 hours).
    let horizon = input.now + Duration::hours(24);
    // Key: (bucket_start_utc, capacity_or_ws_group)
    let mut slots: BTreeMap<(DateTime<Utc>, String), Vec<String>> = BTreeMap::new();
    for sched in input.schedules {
        if !sched.enabled {
            continue;
        }
        let NextRuns::At(times) = next_runs(sched, input.now, 24) else {
            continue;
        };
        let cap_label = ws_map
            .get(sched.item.workspace_id.as_str())
            .and_then(|w| w.capacity_id.as_deref())
            .and_then(|cid| cap_map.get(cid))
            .map(|c| format!("{} ({})", c.display_name, c.sku))
            .unwrap_or_else(|| {
                ws_map
                    .get(sched.item.workspace_id.as_str())
                    .map(|w| w.display_name.clone())
                    .unwrap_or_else(|| sched.item.workspace_id.clone())
            });
        let item_name = item_map
            .get(&sched.item)
            .map(|i| i.display_name.clone())
            .unwrap_or_else(|| sched.item.item_id.clone());
        for t in times {
            if t > horizon {
                break;
            }
            let minute_bucket = (t.minute() / 5) * 5;
            if let Some(bucket) = t
                .with_minute(minute_bucket)
                .and_then(|dt| dt.with_second(0))
                .and_then(|dt| dt.with_nanosecond(0))
            {
                let entry = slots.entry((bucket, cap_label.clone())).or_default();
                if !entry.contains(&item_name) {
                    entry.push(item_name.clone());
                }
            }
        }
    }
    for ((bucket, scope), items) in slots {
        if items.len() >= 3 {
            let severity = if items.len() >= 5 {
                HotspotSeverity::Critical
            } else {
                HotspotSeverity::Warning
            };
            findings.push(HotspotFinding {
                severity,
                kind: HotspotKind::ScheduleStorm,
                title: format!(
                    "{} scheduled jobs collide at {} UTC",
                    items.len(),
                    bucket.format("%H:%M")
                ),
                detail: format!(
                    "On {}, {} items start within the same 5-minute window: {}.",
                    scope,
                    items.len(),
                    items.join(", ")
                ),
                workspace_id: None,
                workspace_name: None,
                item_key: None,
                item_name: None,
                capacity_name: Some(scope),
                capacity_sku: None,
                metric: format!("{} concurrent starts", items.len()),
                remediation: "Stagger schedule start times by 5–15 minutes to reduce bursting and CU smoothing pressure.".into(),
                recommended_sql: Some(insights::long_running_queries_sql(25)),
            });
        }
    }

    // 3. Retry storms & runaway durations in the last 7 days.
    let cutoff = input.now - Duration::days(7);
    let mut by_item: BTreeMap<ResourceKey, Vec<&StoredRun>> = BTreeMap::new();
    for r in input.runs {
        if r.start.is_some_and(|t| t >= cutoff) || r.start.is_none() {
            by_item.entry(r.item.clone()).or_default().push(r);
        }
    }
    for (key, mut item_runs) in by_item {
        item_runs.sort_by_key(|a| std::cmp::Reverse(a.start));
        let ws = ws_map.get(key.workspace_id.as_str()).copied();
        let item = item_map.get(&key).copied();
        let cap = ws
            .and_then(|w| w.capacity_id.as_deref())
            .and_then(|cid| cap_map.get(cid))
            .copied();
        let item_name = item
            .map(|i| i.display_name.clone())
            .unwrap_or_else(|| key.item_id.clone());

        let failed_count = item_runs
            .iter()
            .filter(|r| matches!(JobStatus::from_api(&r.status), JobStatus::Failed))
            .count();
        let consecutive_failures = item_runs
            .iter()
            .take_while(|r| matches!(JobStatus::from_api(&r.status), JobStatus::Failed))
            .count();
        let total = item_runs.len();

        if consecutive_failures >= 3 || (total >= 4 && failed_count * 2 >= total) {
            let severity = if consecutive_failures >= 5 || failed_count >= 6 {
                HotspotSeverity::Critical
            } else {
                HotspotSeverity::Warning
            };
            findings.push(HotspotFinding {
                severity,
                kind: HotspotKind::RetryStorm,
                title: format!("{item_name}: repeated failures ({failed_count}/{total} runs)"),
                detail: format!(
                    "{item_name} has {consecutive_failures} consecutive failure(s) and {failed_count} failed out of {total} recent runs, burning capacity on retries."
                ),
                workspace_id: Some(key.workspace_id.clone()),
                workspace_name: ws.map(|w| w.display_name.clone()),
                item_key: Some(key.clone()),
                item_name: Some(item_name.clone()),
                capacity_name: cap.map(|c| c.display_name.clone()),
                capacity_sku: cap.map(|c| c.sku.clone()),
                metric: format!("{failed_count}/{total} failed"),
                remediation: "Inspect the latest failure reason and pause or fix the schedule before repeated retries trigger throttling.".into(),
                recommended_sql: Some(insights::exec_requests_history_sql(50, 24)),
            });
        }

        // Runaway duration: latest run >= 3x median of succeeded durations (and >= 10 minutes).
        let mut ok_durs: Vec<i64> = item_runs
            .iter()
            .filter(|r| matches!(JobStatus::from_api(&r.status), JobStatus::Completed))
            .filter_map(|r| match (r.start, r.end) {
                (Some(s), Some(e)) => Some((e - s).num_seconds().max(0)),
                _ => None,
            })
            .collect();
        if ok_durs.len() >= 3 {
            ok_durs.sort_unstable();
            let median = ok_durs[ok_durs.len() / 2].max(1);
            if let Some(latest) = item_runs.first()
                && let (Some(s), Some(e)) = (latest.start, latest.end)
            {
                let dur = (e - s).num_seconds().max(0);
                if dur >= 600 && dur >= median * 3 {
                    let ratio = dur as f64 / median as f64;
                    findings.push(HotspotFinding {
                        severity: HotspotSeverity::Warning,
                        kind: HotspotKind::RunawayDuration,
                        title: format!("{item_name}: duration spike ({ratio:.1}x baseline)"),
                        detail: format!(
                            "Latest run took {}m vs {}m median across {} completed runs.",
                            dur / 60,
                            median / 60,
                            ok_durs.len()
                        ),
                        workspace_id: Some(key.workspace_id.clone()),
                        workspace_name: ws.map(|w| w.display_name.clone()),
                        item_key: Some(key.clone()),
                        item_name: Some(item_name.clone()),
                        capacity_name: cap.map(|c| c.display_name.clone()),
                        capacity_sku: cap.map(|c| c.sku.clone()),
                        metric: format!("{:.1}x ({}m)", ratio, dur / 60),
                        remediation: "Check Query Insights for remote-storage scan inflation or small-file bloat on backing Delta tables.".into(),
                        recommended_sql: Some(insights::frequently_run_queries_sql(25)),
                    });
                }
            }
        }
    }

    // 4. Small-file scan tax from Table Health.
    for th in input.table_health {
        let Some(fs) = th.files() else {
            continue;
        };
        let files = fs.count;
        let small = fs.small_files;
        let pct = (small * 100).checked_div(files).unwrap_or(0);
        if files >= 100 && pct >= 50 {
            let severity = if files >= 500 || pct >= 80 {
                HotspotSeverity::Critical
            } else {
                HotspotSeverity::Warning
            };
            let table_name = th.table.display();
            let sql_name = table_name.replace('`', "``");
            findings.push(HotspotFinding {
                severity,
                kind: HotspotKind::SmallFileTax,
                title: format!(
                    "Table `{table_name}` has {files} files ({pct}% small)"
                ),
                detail: format!(
                    "{small} of {files} active Parquet files are small, multiplying OneLake read IOPS and Direct Lake framing overhead."
                ),
                workspace_id: None,
                workspace_name: None,
                item_key: None,
                item_name: Some(table_name),
                capacity_name: None,
                capacity_sku: None,
                metric: format!("{files} files ({pct}% small)"),
                remediation: format!("Run `OPTIMIZE `{sql_name}` VORDER` followed by `VACUUM `{sql_name}` RETAIN 168 HOURS`."),
                recommended_sql: Some(format!("OPTIMIZE `{sql_name}` VORDER;\nVACUUM `{sql_name}` RETAIN 168 HOURS;")),
            });
        }
    }

    // Sort Critical -> Warning -> Info, then by title for determinism.
    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.title.cmp(&b.title))
    });

    let critical_count = findings
        .iter()
        .filter(|f| f.severity == HotspotSeverity::Critical)
        .count();
    let warning_count = findings
        .iter()
        .filter(|f| f.severity == HotspotSeverity::Warning)
        .count();
    let info_count = findings
        .iter()
        .filter(|f| f.severity == HotspotSeverity::Info)
        .count();

    HotspotReport {
        generated_at: input.now,
        capacities_checked: input.capacities.len(),
        runs_checked: input.runs.len(),
        schedules_checked: input.schedules.len(),
        tables_checked: input.table_health.len(),
        critical_count,
        warning_count,
        info_count,
        findings,
    }
}

pub fn hotspots_to_csv(report: &HotspotReport) -> String {
    let mut out =
        String::from("severity,kind,title,workspace,item,capacity,sku,metric,detail,remediation\n");
    for f in &report.findings {
        let cells = [
            csv_field(f.severity.label()),
            csv_field(f.kind.label()),
            csv_field(&f.title),
            csv_field(f.workspace_name.as_deref().unwrap_or("")),
            csv_field(f.item_name.as_deref().unwrap_or("")),
            csv_field(f.capacity_name.as_deref().unwrap_or("")),
            csv_field(f.capacity_sku.as_deref().unwrap_or("")),
            csv_field(&f.metric),
            csv_field(&f.detail),
            csv_field(&f.remediation),
        ];
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

pub fn hotspots_to_markdown(report: &HotspotReport) -> String {
    let mut out = format!(
        "# Fabric Capacity & CU Hotspot Report\n\nChecked **{}** capacities, **{}** runs, **{}** schedules, and **{}** tables — **{}** critical, **{}** warnings, **{}** info.\n\n",
        report.capacities_checked,
        report.runs_checked,
        report.schedules_checked,
        report.tables_checked,
        report.critical_count,
        report.warning_count,
        report.info_count
    );
    if report.findings.is_empty() {
        out.push_str("No hotspots detected across the loaded surfaces.\n");
        return out;
    }
    out.push_str("| Severity | Category | Title | Metric | Remediation |\n|---|---|---|---|---|\n");
    for f in &report.findings {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            md_cell(f.severity.label()),
            md_cell(f.kind.label()),
            md_cell(&f.title),
            md_cell(&f.metric),
            md_cell(&f.remediation),
        ));
    }
    out
}

pub fn hotspots_to_json(report: &HotspotReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ItemType;
    use crate::sample::{sample_schedules, sample_tenant};

    #[tokio::test]
    async fn detects_paused_capacity_and_small_file_tax() {
        let now = Utc::now();
        let mut tenant = sample_tenant(now);
        tenant.inventory.workspaces[0].capacity_id = Some("cap-paused".into());
        let cap = Capacity {
            id: "cap-paused".into(),
            display_name: "Analytics-F32".into(),
            sku: "F32".into(),
            region: "eastus".into(),
            state: "Paused".into(),
        };
        let mut b = crate::sample_delta::LogBuilder::new("Tables/fact_events", now);
        let tiny_files: Vec<(String, u64)> = (0..120)
            .map(|i| (format!("part-{i:04}.parquet"), 128 * 1024))
            .collect();
        let refs: Vec<(&str, u64)> = tiny_files.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        b.create(&[("id", "long")], &[], &[], (2, 5, &[], &[]));
        b.write("WRITE", &refs, &[]);
        let store = b.store();
        let tp = crate::delta_log::TablePath {
            schema: None,
            name: "fact_events".into(),
        };
        let log =
            crate::delta_log::read_table_log(&store, &tp, &crate::delta_log::LogLimits::default())
                .await;
        let th = crate::table_health::assess(tp, log);

        let report = analyze_hotspots(HotspotInput {
            inventory: &tenant.inventory,
            capacities: &[cap],
            runs: &[],
            schedules: &sample_schedules(now),
            table_health: &[th],
            now,
        });

        assert!(report.critical_count >= 1);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == HotspotKind::CapacityState)
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == HotspotKind::SmallFileTax)
        );
        assert!(hotspots_to_markdown(&report).contains("Analytics-F32"));
        assert!(hotspots_to_csv(&report).contains("Small-file scan tax"));
    }

    #[test]
    fn detects_retry_storm_on_consecutive_failures() {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let item = tenant
            .inventory
            .items
            .iter()
            .find(|i| i.item_type == ItemType::DataPipeline)
            .unwrap();
        let runs: Vec<StoredRun> = (0..4)
            .map(|idx| StoredRun {
                id: format!("run-{idx}"),
                item: item.key.clone(),
                item_name: Some(item.display_name.clone()),
                workspace_name: None,
                job_type: "Pipeline".into(),
                invoke_type: "Scheduled".into(),
                status: "Failed".into(),
                failure_code: Some("Timeout".into()),
                failure_message: Some("Timeout".into()),
                root_activity_id: None,
                start: Some(now - Duration::hours(idx as i64 + 1)),
                end: Some(now - Duration::hours(idx as i64 + 1) + Duration::minutes(4)),
                first_seen: now,
                last_seen: now,
            })
            .collect();

        let report = analyze_hotspots(HotspotInput {
            inventory: &tenant.inventory,
            capacities: &[],
            runs: &runs,
            schedules: &[],
            table_health: &[],
            now,
        });
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == HotspotKind::RetryStorm)
        );
    }
}

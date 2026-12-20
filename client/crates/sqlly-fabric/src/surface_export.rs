//! Formula-safe CSV, Markdown, Mermaid, and JSON exports for every Fabric
//! Studio surface that did not previously have one:
//! - Schema drift reports (CSV, Markdown, JSON)
//! - Job runs (CSV, JSON)
//! - Scheduled jobs (CSV, JSON)
//! - Lineage graphs (Mermaid flowchart, JSON)
//! - Table health (JSON — complements `table_health::to_csv` / `to_markdown`)
//! - Deployment pipeline stage comparisons (CSV, JSON — complements `deployment::comparison_markdown`)

use std::collections::{BTreeMap, HashMap};

use serde_json::{Value, json};

use crate::deployment::{StageComparison, StageStatus};
use crate::drift::{ColumnVerdict, DriftReport};
use crate::export::{csv_field, csv_notice, md_cell};
use crate::lineage::{EdgeKind, LineageGraph};
use crate::model::{Inventory, ResourceKey};
use crate::run_history::StoredRun;
use crate::schedules::ItemSchedule;
use crate::table_health::LakehouseHealth;

fn item_name<'a>(inv: &'a Inventory, key: &'a ResourceKey) -> &'a str {
    inv.items
        .iter()
        .find(|i| i.key == *key)
        .map(|i| i.display_name.as_str())
        .unwrap_or(&key.item_id)
}

fn workspace_name<'a>(inv: &'a Inventory, workspace_id: &'a str) -> &'a str {
    inv.workspaces
        .iter()
        .find(|w| w.id == workspace_id)
        .map(|w| w.display_name.as_str())
        .unwrap_or(workspace_id)
}

// ---- Schema drift -----------------------------------------------------------

fn drift_status_label(status: ColumnVerdict) -> &'static str {
    match status {
        ColumnVerdict::Match => "match",
        ColumnVerdict::CasingDiffers => "casing_differs",
        ColumnVerdict::MissingInSql => "missing_in_sql",
        ColumnVerdict::MissingInDelta => "missing_in_delta",
        ColumnVerdict::TypeDiffers => "type_differs",
        ColumnVerdict::UnsupportedType => "unsupported_type",
        ColumnVerdict::EndpointNotRead => "endpoint_not_read",
    }
}

pub fn drift_to_csv(report: &DriftReport) -> String {
    let mut out = csv_notice(&format!(
        "Schema drift for {}; {} difference(s); rules {}",
        report.table,
        report.difference_count(),
        report.rules_version
    ));
    out.push_str("column,delta_type,sql_type,expected_sql_type,verdict\r\n");
    for r in &report.rows {
        let name = r
            .delta
            .as_ref()
            .map(|c| c.name.as_str())
            .or_else(|| r.sql.as_ref().map(|c| c.name.as_str()))
            .unwrap_or("");
        let cells = [
            name,
            r.delta.as_ref().map_or("", |c| c.data_type.as_str()),
            r.sql.as_ref().map_or("", |c| c.data_type.as_str()),
            r.expected_sql_type.as_deref().unwrap_or(""),
            drift_status_label(r.verdict),
        ];
        out.push_str(
            &cells
                .iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }
    out
}

pub fn drift_to_markdown(report: &DriftReport) -> String {
    let mut out = format!(
        "# Schema drift — {}\n\nDifferences: {} (rules `{}`)\n\n",
        md_cell(&report.table),
        report.difference_count(),
        report.rules_version
    );
    out.push_str("| Column | Delta type | SQL type | Expected SQL | Verdict |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for r in &report.rows {
        let name = r
            .delta
            .as_ref()
            .map(|c| c.name.as_str())
            .or_else(|| r.sql.as_ref().map(|c| c.name.as_str()))
            .unwrap_or("");
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            md_cell(name),
            md_cell(r.delta.as_ref().map_or("—", |c| c.data_type.as_str())),
            md_cell(r.sql.as_ref().map_or("—", |c| c.data_type.as_str())),
            md_cell(r.expected_sql_type.as_deref().unwrap_or("—")),
            drift_status_label(r.verdict),
        ));
    }
    out
}

pub fn drift_to_json(report: &DriftReport) -> String {
    let rows: Vec<Value> = report
        .rows
        .iter()
        .map(|r| {
            let name = r
                .delta
                .as_ref()
                .map(|c| c.name.as_str())
                .or_else(|| r.sql.as_ref().map(|c| c.name.as_str()))
                .unwrap_or("");
            json!({
                "name": name,
                "deltaType": r.delta.as_ref().map(|c| c.data_type.as_str()),
                "sqlType": r.sql.as_ref().map(|c| c.data_type.as_str()),
                "expectedSqlType": r.expected_sql_type,
                "verdict": drift_status_label(r.verdict),
            })
        })
        .collect();
    let doc = json!({
        "table": report.table,
        "differences": report.difference_count(),
        "deltaVersion": report.delta_version,
        "deltaCommittedAt": report.delta_committed_at.map(|t| t.to_rfc3339()),
        "sqlObservedAt": report.sql_observed_at.map(|t| t.to_rfc3339()),
        "identity": report.identity,
        "rulesVersion": report.rules_version,
        "rows": rows,
    });
    serde_json::to_string_pretty(&doc).unwrap_or_default()
}

// ---- Job runs ---------------------------------------------------------------

pub fn runs_to_csv(runs: &[StoredRun]) -> String {
    let mut out = csv_notice(&format!("Job runs export: {} run(s)", runs.len()));
    out.push_str(
        "workspace,item,item_id,run_id,job_type,invoke_type,status,start_utc,end_utc,duration_secs,failure_code,failure_message\r\n",
    );
    for r in runs {
        let start = r.start.map(|t| t.to_rfc3339()).unwrap_or_default();
        let end = r.end.map(|t| t.to_rfc3339()).unwrap_or_default();
        let dur = match (r.start, r.end) {
            (Some(s), Some(e)) => (e - s).num_seconds().max(0).to_string(),
            _ => String::new(),
        };
        let status = format!("{:?}", r.status);
        let cells = [
            r.workspace_name.as_deref().unwrap_or(""),
            r.item_name.as_deref().unwrap_or(""),
            r.item.item_id.as_str(),
            r.id.as_str(),
            r.job_type.as_str(),
            r.invoke_type.as_str(),
            status.as_str(),
            start.as_str(),
            end.as_str(),
            dur.as_str(),
            r.failure_code.as_deref().unwrap_or(""),
            r.failure_message.as_deref().unwrap_or(""),
        ];
        out.push_str(
            &cells
                .iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }
    out
}

pub fn runs_to_json(runs: &[StoredRun]) -> String {
    let list: Vec<Value> = runs
        .iter()
        .map(|r| {
            let dur = match (r.start, r.end) {
                (Some(s), Some(e)) => Some((e - s).num_seconds().max(0)),
                _ => None,
            };
            json!({
                "workspace": r.workspace_name,
                "workspaceId": r.item.workspace_id,
                "item": r.item_name,
                "itemId": r.item.item_id,
                "runId": r.id,
                "jobType": r.job_type,
                "invokeType": r.invoke_type,
                "status": format!("{:?}", r.status),
                "startUtc": r.start.map(|t| t.to_rfc3339()),
                "endUtc": r.end.map(|t| t.to_rfc3339()),
                "durationSecs": dur,
                "failureCode": r.failure_code,
                "failureMessage": r.failure_message,
                "rootActivityId": r.root_activity_id,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({ "runs": list })).unwrap_or_default()
}

// ---- Scheduled jobs ---------------------------------------------------------

pub fn schedules_to_csv(schedules: &[ItemSchedule], inventory: &Inventory) -> String {
    let mut out = csv_notice(&format!(
        "Scheduled jobs export: {} schedule(s)",
        schedules.len()
    ));
    out.push_str("workspace,item,item_id,schedule_id,job_type,enabled,time_zone,config\r\n");
    for s in schedules {
        let enabled = if s.enabled { "true" } else { "false" };
        let cfg = format!("{:?}", s.config);
        let cells = [
            workspace_name(inventory, &s.item.workspace_id),
            item_name(inventory, &s.item),
            s.item.item_id.as_str(),
            s.id.as_str(),
            s.job_type.as_str(),
            enabled,
            s.time_zone.as_deref().unwrap_or(""),
            cfg.as_str(),
        ];
        out.push_str(
            &cells
                .iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }
    out
}

pub fn schedules_to_json(schedules: &[ItemSchedule], inventory: &Inventory) -> String {
    let list: Vec<Value> = schedules
        .iter()
        .map(|s| {
            json!({
                "workspace": workspace_name(inventory, &s.item.workspace_id),
                "workspaceId": s.item.workspace_id,
                "item": item_name(inventory, &s.item),
                "itemId": s.item.item_id,
                "scheduleId": s.id,
                "jobType": s.job_type,
                "enabled": s.enabled,
                "timeZone": s.time_zone,
                "config": format!("{:?}", s.config),
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({ "schedules": list })).unwrap_or_default()
}

// ---- Lineage ----------------------------------------------------------------

fn mermaid_label(s: &str) -> String {
    s.replace('"', "'").replace(['\n', '\r'], " ")
}

/// Exports the lineage graph as a Mermaid `flowchart LR` diagram.
/// Declared edges use solid arrows (`-->`); inferred edges use dotted arrows (`-.->`).
pub fn lineage_to_mermaid(graph: &LineageGraph, inventory: &Inventory) -> String {
    let mut out = String::from("flowchart LR\n");
    let mut ids: HashMap<&ResourceKey, String> = HashMap::new();
    let mut ordered: BTreeMap<String, (&ResourceKey, String)> = BTreeMap::new();
    for e in &graph.edges {
        for key in [&e.from, &e.to] {
            if !ids.contains_key(key) {
                let node_id = format!("n{}", ids.len() + 1);
                let label = format!(
                    "{} ({})",
                    item_name(inventory, key),
                    workspace_name(inventory, &key.workspace_id)
                );
                ids.insert(key, node_id.clone());
                ordered.insert(node_id, (key, label));
            }
        }
    }
    for (node_id, (_, label)) in &ordered {
        out.push_str(&format!("    {node_id}[\"{}\"]\n", mermaid_label(label)));
    }
    for e in &graph.edges {
        let from_id = &ids[&e.from];
        let to_id = &ids[&e.to];
        let arrow = match e.kind {
            EdgeKind::Declared | EdgeKind::ShortcutTarget => "-->",
            EdgeKind::StaticReference => "-.->",
            EdgeKind::ObservedExecution => "==>",
        };
        let kind_label = match e.kind {
            EdgeKind::Declared => "declared",
            EdgeKind::ShortcutTarget => "shortcut",
            EdgeKind::StaticReference => "reference",
            EdgeKind::ObservedExecution => "observed",
        };
        out.push_str(&format!("    {from_id} {arrow}|{kind_label}| {to_id}\n"));
    }
    out
}

pub fn lineage_to_json(graph: &LineageGraph, inventory: &Inventory) -> String {
    let edges: Vec<Value> = graph
        .edges
        .iter()
        .map(|e| {
            json!({
                "fromWorkspace": workspace_name(inventory, &e.from.workspace_id),
                "fromWorkspaceId": e.from.workspace_id,
                "fromItem": item_name(inventory, &e.from),
                "fromItemId": e.from.item_id,
                "toWorkspace": workspace_name(inventory, &e.to.workspace_id),
                "toWorkspaceId": e.to.workspace_id,
                "toItem": item_name(inventory, &e.to),
                "toItemId": e.to.item_id,
                "kind": format!("{:?}", e.kind),
                "evidence": e.evidence,
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({
        "inspectedCount": graph.inspected.len(),
        "edges": edges,
    }))
    .unwrap_or_default()
}

// ---- Table health JSON ------------------------------------------------------

pub fn table_health_to_json(health: &LakehouseHealth, lakehouse_name: &str) -> String {
    let tables: Vec<Value> = health
        .tables
        .iter()
        .map(|t| {
            let files = t.files();
            json!({
                "table": t.table.display(),
                "deltaVersion": t.version(),
                "liveFiles": files.map(|f| f.count),
                "totalBytes": files.map(|f| f.total_bytes),
                "averageFileBytes": t.average_file_bytes(),
                "smallFiles": files.map(|f| f.small_files),
                "smallFileShare": t.small_file_share(),
                "deletionVectorFiles": files.map(|f| f.with_deletion_vectors),
                "partitionColumns": t.partition_columns(),
                "findings": t.findings.iter().map(|f| format!("{f:?}")).collect::<Vec<_>>(),
                "error": t.log.as_ref().err().map(|e| e.to_string()),
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({
        "lakehouse": lakehouse_name,
        "readAt": health.read_at.to_rfc3339(),
        "partial": health.is_partial(),
        "tables": tables,
    }))
    .unwrap_or_default()
}

// ---- Deployment stage comparison --------------------------------------------

fn stage_status_label(status: StageStatus) -> &'static str {
    match status {
        StageStatus::Same => "same",
        StageStatus::Different => "different",
        StageStatus::InBoth => "in_both",
        StageStatus::NotDeployed => "not_deployed",
        StageStatus::OnlyInTarget => "only_in_target",
        StageStatus::NoAccess => "no_access",
    }
}

pub fn comparison_to_csv(
    comparison: &StageComparison,
    pipeline_name: &str,
    source_stage: &str,
    target_stage: &str,
) -> String {
    let mut out = csv_notice(&format!(
        "Stage comparison: {pipeline_name} ({source_stage} -> {target_stage}); {} row(s)",
        comparison.rows.len()
    ));
    out.push_str("item_type,source_name,target_name,status\r\n");
    for r in &comparison.rows {
        let cells = [
            r.item_type.api_name(),
            r.source.as_ref().map_or("", |i| i.display_name.as_str()),
            r.target.as_ref().map_or("", |i| i.display_name.as_str()),
            stage_status_label(r.status),
        ];
        out.push_str(
            &cells
                .iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }
    out
}

pub fn comparison_to_json(
    comparison: &StageComparison,
    pipeline_name: &str,
    source_stage: &str,
    target_stage: &str,
) -> String {
    let rows: Vec<Value> = comparison
        .rows
        .iter()
        .map(|r| {
            json!({
                "itemType": r.item_type.api_name(),
                "sourceName": r.source.as_ref().map(|i| i.display_name.as_str()),
                "sourceId": r.source.as_ref().map(|i| i.item_id.as_str()),
                "targetName": r.target.as_ref().map(|i| i.display_name.as_str()),
                "targetId": r.target.as_ref().map(|i| i.item_id.as_str()),
                "status": stage_status_label(r.status),
            })
        })
        .collect();
    serde_json::to_string_pretty(&json!({
        "pipeline": pipeline_name,
        "sourceStage": source_stage,
        "targetStage": target_stage,
        "definitionsCompared": comparison.definitions_compared,
        "pairingNotReported": comparison.pairing_not_reported,
        "rows": rows,
    }))
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lineage::DependencyEdge;
    use crate::sample;

    #[test]
    fn lineage_exports_valid_mermaid_and_json() {
        let tenant = sample::sample_tenant(chrono::Utc::now());
        let inv = &tenant.inventory;
        let mut g = LineageGraph::new();
        g.add_edge(DependencyEdge {
            from: inv.items[0].key.clone(),
            to: inv.items[1].key.clone(),
            kind: EdgeKind::Declared,
            evidence: "test".into(),
            observed_at: chrono::Utc::now(),
        });
        let m = lineage_to_mermaid(&g, inv);
        assert!(m.starts_with("flowchart LR\n"));
        assert!(m.contains("-->|declared|"));
        let j: Value = serde_json::from_str(&lineage_to_json(&g, inv)).unwrap();
        assert_eq!(j["edges"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn runs_and_schedules_export_csv_and_json() {
        let now = chrono::Utc::now();
        let tenant = sample::sample_tenant(now);
        let inv = &tenant.inventory;
        let runs = sample::sample_run_history(now).runs;
        let csv = runs_to_csv(&runs);
        assert!(csv.contains("workspace,item,item_id,run_id"));
        let j: Value = serde_json::from_str(&runs_to_json(&runs)).unwrap();
        assert_eq!(j["runs"].as_array().unwrap().len(), runs.len());

        let schedules = sample::sample_schedules(now);
        let scsv = schedules_to_csv(&schedules, inv);
        assert!(scsv.contains("workspace,item,item_id,schedule_id"));
        let sj: Value = serde_json::from_str(&schedules_to_json(&schedules, inv)).unwrap();
        assert_eq!(sj["schedules"].as_array().unwrap().len(), schedules.len());
    }
}

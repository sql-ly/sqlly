//! Live Microsoft Fabric Git Operations, Selective Deployment Pipeline Plans,
//! and Schedule Optimizer Apply Plans.
//!
//! Builds exact Fabric REST request payloads and dry-run previews without
//! mutating remote state directly.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::rest::{FABRIC_API_BASE, encode_path_segment};
use crate::schedule_optimizer::StaggerProposal;

/// Conflict resolution policy for Fabric Git sync operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitConflictPolicy {
    PreferWorkspace,
    PreferRemote,
    Abort,
}

impl GitConflictPolicy {
    pub fn api_value(self) -> &'static str {
        match self {
            Self::PreferWorkspace => "PreferWorkspace",
            Self::PreferRemote => "PreferRemote",
            Self::Abort => "Abort",
        }
    }
}

/// Direction of a Fabric workspace Git operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GitOperationKind {
    CommitToGit,
    UpdateFromGit,
}

/// Reference to a Fabric item included in a selective Git commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitItemRef {
    pub logical_id: Option<String>,
    pub object_id: String,
    pub display_name: String,
    pub item_type: String,
}

/// Request to plan a `commitToGit` or `updateFromGit` Fabric REST call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitOperationRequest {
    pub workspace_id: String,
    pub kind: GitOperationKind,
    pub conflict_policy: GitConflictPolicy,
    pub commit_message: Option<String>,
    pub workspace_head: Option<String>,
    pub remote_commit_hash: Option<String>,
    /// Empty means commit all changed items (for `CommitToGit`).
    pub items: Vec<GitItemRef>,
}

/// Materialized Fabric Git REST call plan with dry-run preview.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GitOperationPlan {
    pub kind: GitOperationKind,
    pub method: String,
    pub url: String,
    pub payload: Value,
    pub conflict_policy: GitConflictPolicy,
    pub dry_run_preview: String,
    pub item_count: usize,
}

/// Build the exact Fabric Git REST endpoint, JSON payload, and dry-run preview.
pub fn plan_git_operation(req: &GitOperationRequest) -> GitOperationPlan {
    match req.kind {
        GitOperationKind::CommitToGit => {
            let url = format!(
                "{FABRIC_API_BASE}/workspaces/{}/git/commitToGit",
                encode_path_segment(&req.workspace_id)
            );
            let mode = if req.items.is_empty() {
                "All"
            } else {
                "Selective"
            };
            let mut body = serde_json::Map::new();
            body.insert("mode".into(), json!(mode));
            if let Some(head) = req.workspace_head.as_deref().filter(|s| !s.is_empty()) {
                body.insert("workspaceHead".into(), json!(head));
            }
            if let Some(msg) = req.commit_message.as_deref().filter(|s| !s.is_empty()) {
                body.insert("comment".into(), json!(msg));
            }
            if !req.items.is_empty() {
                let items_json: Vec<Value> = req
                    .items
                    .iter()
                    .map(|it| {
                        let mut obj = serde_json::Map::new();
                        obj.insert("objectId".into(), json!(it.object_id));
                        if let Some(lid) = it.logical_id.as_deref().filter(|s| !s.is_empty()) {
                            obj.insert("logicalId".into(), json!(lid));
                        }
                        Value::Object(obj)
                    })
                    .collect();
                body.insert("items".into(), Value::Array(items_json));
            }
            let preview = format!(
                "CommitToGit ({mode}) on workspace `{}` ({} item(s), message: {:?}).",
                req.workspace_id,
                req.items.len(),
                req.commit_message.as_deref().unwrap_or("")
            );
            GitOperationPlan {
                kind: GitOperationKind::CommitToGit,
                method: "POST".into(),
                url,
                payload: Value::Object(body),
                conflict_policy: req.conflict_policy,
                dry_run_preview: preview,
                item_count: req.items.len(),
            }
        }
        GitOperationKind::UpdateFromGit => {
            let url = format!(
                "{FABRIC_API_BASE}/workspaces/{}/git/updateFromGit",
                encode_path_segment(&req.workspace_id)
            );
            let mut body = serde_json::Map::new();
            if let Some(head) = req.workspace_head.as_deref().filter(|s| !s.is_empty()) {
                body.insert("workspaceHead".into(), json!(head));
            }
            if let Some(hash) = req.remote_commit_hash.as_deref().filter(|s| !s.is_empty()) {
                body.insert("remoteCommitHash".into(), json!(hash));
            }
            body.insert(
                "conflictResolution".into(),
                json!({
                    "conflictResolutionType": "Workspace",
                    "conflictResolutionPolicy": req.conflict_policy.api_value()
                }),
            );
            body.insert(
                "options".into(),
                json!({ "allowOverrideItems": req.conflict_policy == GitConflictPolicy::PreferRemote }),
            );
            let preview = format!(
                "UpdateFromGit on workspace `{}` (policy={}, remoteCommit={}).",
                req.workspace_id,
                req.conflict_policy.api_value(),
                req.remote_commit_hash.as_deref().unwrap_or("HEAD")
            );
            GitOperationPlan {
                kind: GitOperationKind::UpdateFromGit,
                method: "POST".into(),
                url,
                payload: Value::Object(body),
                conflict_policy: req.conflict_policy,
                dry_run_preview: preview,
                item_count: req.items.len(),
            }
        }
    }
}

/// One item selected for Dev → Test → Prod deployment pipeline promotion.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectiveDeployItem {
    pub source_item_id: String,
    pub item_type: String,
    pub display_name: String,
}

/// Input for building a selective Fabric Deployment Pipeline promotion plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentPlanRequest {
    pub pipeline_id: String,
    pub pipeline_name: String,
    pub source_stage_id: String,
    pub source_stage_name: String,
    pub target_stage_id: String,
    pub target_stage_name: String,
    pub items: Vec<SelectiveDeployItem>,
    pub note: Option<String>,
    pub allow_create_item: bool,
    pub allow_overwrite_item: bool,
    /// Blocking findings from `preflight` (if non-empty, plan is marked blocked).
    pub preflight_blockers: Vec<String>,
    /// Fully qualified table names (`schema.table`) to include in post-deploy smoke tests.
    pub smoke_test_tables: Vec<String>,
}

/// Materialized `deployStageContent` plan with preflight gate and smoke tests.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeploymentPlan {
    pub pipeline_id: String,
    pub pipeline_name: String,
    pub from_stage: String,
    pub to_stage: String,
    pub method: String,
    pub url: String,
    pub payload: Value,
    pub blocked: bool,
    pub blockers: Vec<String>,
    pub note: String,
    pub smoke_test_queries: Vec<String>,
    pub dry_run_preview: String,
}

/// Build a selective `deployStageContent` Fabric REST plan with preflight
/// blocker gating and post-deploy SQL smoke test queries.
pub fn plan_selective_deployment(req: &DeploymentPlanRequest) -> DeploymentPlan {
    let url = format!(
        "{FABRIC_API_BASE}/deploymentPipelines/{}/deploy",
        encode_path_segment(&req.pipeline_id)
    );
    let note = req.note.clone().unwrap_or_else(|| {
        format!(
            "Promote {} item(s) from {} to {}",
            req.items.len(),
            req.source_stage_name,
            req.target_stage_name
        )
    });

    let items_json: Vec<Value> = req
        .items
        .iter()
        .map(|it| {
            json!({
                "sourceItemId": it.source_item_id,
                "itemType": it.item_type
            })
        })
        .collect();

    let payload = json!({
        "sourceStageId": req.source_stage_id,
        "targetStageId": req.target_stage_id,
        "items": items_json,
        "note": note,
        "options": {
            "allowCreateArtifact": req.allow_create_item,
            "allowOverwriteArtifact": req.allow_overwrite_item
        }
    });

    let blocked = !req.preflight_blockers.is_empty();
    let smoke_test_queries: Vec<String> = req
        .smoke_test_tables
        .iter()
        .filter(|t| !t.trim().is_empty())
        .map(|t| format!("SELECT COUNT(*) AS row_count FROM {t};"))
        .collect();

    let status_prefix = if blocked { "BLOCKED" } else { "READY" };
    let dry_run_preview = format!(
        "[{status_prefix}] Deploy {} item(s) in pipeline `{}`: {} -> {} ({} blocker(s), {} smoke test(s)).",
        req.items.len(),
        req.pipeline_name,
        req.source_stage_name,
        req.target_stage_name,
        req.preflight_blockers.len(),
        smoke_test_queries.len()
    );

    DeploymentPlan {
        pipeline_id: req.pipeline_id.clone(),
        pipeline_name: req.pipeline_name.clone(),
        from_stage: req.source_stage_name.clone(),
        to_stage: req.target_stage_name.clone(),
        method: "POST".into(),
        url,
        payload,
        blocked,
        blockers: req.preflight_blockers.clone(),
        note,
        smoke_test_queries,
        dry_run_preview,
    }
}

/// Target schedule metadata paired with a [`StaggerProposal`] from
/// [`crate::schedule_optimizer`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduleApplyTarget {
    pub workspace_id: String,
    pub item_id: String,
    pub job_type: String,
    pub schedule_id: String,
    pub enabled: bool,
    pub start_date_time: String,
    pub end_date_time: String,
    pub local_time_zone_id: String,
    pub proposal: StaggerProposal,
}

/// One Fabric Job Scheduler `PATCH` call for applying a staggered schedule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SchedulePatchCall {
    pub workspace_id: String,
    pub item_id: String,
    pub item_name: String,
    pub job_type: String,
    pub schedule_id: String,
    pub method: String,
    pub url: String,
    pub payload: Value,
    pub before_cron: String,
    pub after_cron: String,
    pub offset_minutes: i32,
}

/// Batch plan converting schedule optimizer proposals into Fabric Job Scheduler
/// `PATCH` calls.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduleApplyPlan {
    pub patches: Vec<SchedulePatchCall>,
    pub skipped_pinned_or_unchanged: usize,
    pub dry_run_preview: String,
}

fn format_minutes_as_cron(minutes: &[u16], frequency_minutes: u16) -> String {
    if minutes.is_empty() {
        return "* * * * *".into();
    }
    if frequency_minutes <= 60 {
        let mins: Vec<String> = minutes.iter().map(|m| (m % 60).to_string()).collect();
        format!("{} * * * *", mins.join(","))
    } else {
        let first = minutes[0];
        let hh = (first / 60) % 24;
        let mm = first % 60;
        format!("{mm} {hh} * * *")
    }
}

fn format_times_hhmm(minutes: &[u16]) -> Vec<String> {
    minutes
        .iter()
        .map(|&m| format!("{:02}:{:02}", (m / 60) % 24, m % 60))
        .collect()
}

/// Convert [`StaggerProposal`] items into Fabric Job Scheduler
/// `PATCH /v1/workspaces/{ws}/items/{item}/jobs/{job_type}/schedules/{schedule_id}`
/// payloads with before/after cron previews.
pub fn plan_schedule_apply(targets: &[ScheduleApplyTarget]) -> ScheduleApplyPlan {
    let mut patches = Vec::new();
    let mut skipped = 0_usize;

    for t in targets {
        if t.proposal.pinned || t.proposal.offset_minutes == 0 {
            skipped += 1;
            continue;
        }
        let url = format!(
            "{FABRIC_API_BASE}/workspaces/{}/items/{}/jobs/{}/schedules/{}",
            encode_path_segment(&t.workspace_id),
            encode_path_segment(&t.item_id),
            encode_path_segment(&t.job_type),
            encode_path_segment(&t.schedule_id),
        );

        let configuration = if t.proposal.frequency_minutes <= 60 {
            json!({
                "type": "Cron",
                "startDateTime": t.start_date_time,
                "endDateTime": t.end_date_time,
                "localTimeZoneId": t.local_time_zone_id,
                "interval": t.proposal.frequency_minutes
            })
        } else {
            json!({
                "type": "Daily",
                "startDateTime": t.start_date_time,
                "endDateTime": t.end_date_time,
                "localTimeZoneId": t.local_time_zone_id,
                "times": format_times_hhmm(&t.proposal.proposed_minutes)
            })
        };

        let payload = json!({
            "enabled": t.enabled,
            "configuration": configuration
        });

        let before_cron =
            format_minutes_as_cron(&t.proposal.old_minutes, t.proposal.frequency_minutes);
        let after_cron = if t.proposal.suggested_cron.trim().is_empty() {
            format_minutes_as_cron(&t.proposal.proposed_minutes, t.proposal.frequency_minutes)
        } else {
            t.proposal.suggested_cron.clone()
        };

        patches.push(SchedulePatchCall {
            workspace_id: t.workspace_id.clone(),
            item_id: t.item_id.clone(),
            item_name: t.proposal.item_name.clone(),
            job_type: t.job_type.clone(),
            schedule_id: t.schedule_id.clone(),
            method: "PATCH".into(),
            url,
            payload,
            before_cron,
            after_cron,
            offset_minutes: t.proposal.offset_minutes,
        });
    }

    let dry_run_preview = format!(
        "Prepared {} schedule PATCH call(s); skipped {} pinned/unchanged schedule(s).",
        patches.len(),
        skipped
    );

    ScheduleApplyPlan {
        patches,
        skipped_pinned_or_unchanged: skipped,
        dry_run_preview,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_git_commit_and_update_operations() {
        let commit = plan_git_operation(&GitOperationRequest {
            workspace_id: "ws-dev".into(),
            kind: GitOperationKind::CommitToGit,
            conflict_policy: GitConflictPolicy::PreferWorkspace,
            commit_message: Some("feat: add silver orders notebook".into()),
            workspace_head: Some("abc123".into()),
            remote_commit_hash: None,
            items: vec![GitItemRef {
                logical_id: Some("log-1".into()),
                object_id: "obj-1".into(),
                display_name: "Silver Orders".into(),
                item_type: "Notebook".into(),
            }],
        });
        assert_eq!(commit.method, "POST");
        assert!(commit.url.ends_with("/workspaces/ws-dev/git/commitToGit"));
        assert_eq!(commit.payload["mode"], "Selective");
        assert_eq!(commit.item_count, 1);

        let update = plan_git_operation(&GitOperationRequest {
            workspace_id: "ws-dev".into(),
            kind: GitOperationKind::UpdateFromGit,
            conflict_policy: GitConflictPolicy::PreferRemote,
            commit_message: None,
            workspace_head: Some("abc123".into()),
            remote_commit_hash: Some("def456".into()),
            items: vec![],
        });
        assert!(update.url.ends_with("/workspaces/ws-dev/git/updateFromGit"));
        assert_eq!(
            update.payload["conflictResolution"]["conflictResolutionPolicy"],
            "PreferRemote"
        );
        assert_eq!(update.payload["options"]["allowOverrideItems"], true);
    }

    #[test]
    fn plans_selective_deployment_with_preflight_blocker_and_smoke_tests() {
        let plan = plan_selective_deployment(&DeploymentPlanRequest {
            pipeline_id: "dp-1".into(),
            pipeline_name: "Core Analytics".into(),
            source_stage_id: "st-dev".into(),
            source_stage_name: "Dev".into(),
            target_stage_id: "st-test".into(),
            target_stage_name: "Test".into(),
            items: vec![SelectiveDeployItem {
                source_item_id: "nb-1".into(),
                item_type: "Notebook".into(),
                display_name: "Transform Sales".into(),
            }],
            note: None,
            allow_create_item: true,
            allow_overwrite_item: true,
            preflight_blockers: vec!["Cross-env shortcut points to Dev workspace".into()],
            smoke_test_tables: vec!["gold.fact_sales".into()],
        });
        assert!(plan.blocked);
        assert!(plan.url.ends_with("/deploymentPipelines/dp-1/deploy"));
        assert_eq!(
            plan.smoke_test_queries,
            vec!["SELECT COUNT(*) AS row_count FROM gold.fact_sales;"]
        );
        assert!(plan.dry_run_preview.contains("[BLOCKED]"));
    }

    #[test]
    fn converts_stagger_proposals_to_fabric_schedule_patch_calls() {
        let plan = plan_schedule_apply(&[
            ScheduleApplyTarget {
                workspace_id: "ws-1".into(),
                item_id: "pl-1".into(),
                job_type: "Pipeline".into(),
                schedule_id: "sch-1".into(),
                enabled: true,
                start_date_time: "2026-06-15T00:00:00".into(),
                end_date_time: "2027-06-15T00:00:00".into(),
                local_time_zone_id: "UTC".into(),
                proposal: StaggerProposal {
                    workspace: "Prod".into(),
                    item_name: "Daily ETL".into(),
                    item_type: "DataPipeline".into(),
                    pinned: false,
                    estimated_cu_weight: 3.0,
                    frequency_minutes: 1440,
                    old_minutes: vec![360],
                    proposed_minutes: vec![375],
                    offset_minutes: 15,
                    suggested_cron: "15 6 * * *".into(),
                    reason: "De-collide 06:00 burst".into(),
                },
            },
            ScheduleApplyTarget {
                workspace_id: "ws-1".into(),
                item_id: "nb-pinned".into(),
                job_type: "RunNotebook".into(),
                schedule_id: "sch-2".into(),
                enabled: true,
                start_date_time: "2026-06-15T00:00:00".into(),
                end_date_time: "2027-06-15T00:00:00".into(),
                local_time_zone_id: "UTC".into(),
                proposal: StaggerProposal {
                    workspace: "Prod".into(),
                    item_name: "SLA Critical".into(),
                    item_type: "Notebook".into(),
                    pinned: true,
                    estimated_cu_weight: 5.0,
                    frequency_minutes: 60,
                    old_minutes: vec![0],
                    proposed_minutes: vec![0],
                    offset_minutes: 0,
                    suggested_cron: "0 * * * *".into(),
                    reason: "Pinned".into(),
                },
            },
        ]);

        assert_eq!(plan.patches.len(), 1);
        assert_eq!(plan.skipped_pinned_or_unchanged, 1);
        let p = &plan.patches[0];
        assert_eq!(p.method, "PATCH");
        assert!(
            p.url
                .ends_with("/workspaces/ws-1/items/pl-1/jobs/Pipeline/schedules/sch-1")
        );
        assert_eq!(p.before_cron, "0 6 * * *");
        assert_eq!(p.after_cron, "15 6 * * *");
        assert_eq!(p.payload["configuration"]["times"][0], "06:15");
    }
}

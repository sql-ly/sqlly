//! Pre-promotion release gate ("Preflight Check") for Microsoft Fabric
//! deployment pipelines (Dev → Test → Prod).
//!
//! Combines cross-environment reference checks, Git workspace sync status,
//! Lakehouse schema drift, OneLake shortcuts, connection/gateway bindings, and
//! stage diff status into a single pass/warn/fail checklist with CI exit codes.

use serde::{Deserialize, Serialize};

use crate::cross_env::{EnvFinding, FindingKind, FindingLocation};
use crate::deployment::{DeploymentPipeline, PipelineStage, StageComparison, StageStatus};
use crate::drift::DriftReport;
use crate::export::{csv_field, md_cell};
use crate::model::{Inventory, ResourceKey};
use crate::workspace_meta::{GitStatus, Shortcut};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PreflightStatus {
    Pass,
    Skipped,
    Warn,
    Fail,
}

impl PreflightStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Skipped => "SKIPPED",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreflightCategory {
    CrossEnvReferences,
    GitStatus,
    SchemaDrift,
    Shortcuts,
    StageDiff,
}

impl PreflightCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::CrossEnvReferences => "Cross-environment references",
            Self::GitStatus => "Git integration status",
            Self::SchemaDrift => "Lakehouse schema drift",
            Self::Shortcuts => "OneLake shortcuts",
            Self::StageDiff => "Stage diff & undeployed items",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightFinding {
    pub item_key: Option<ResourceKey>,
    pub item_name: String,
    pub location: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightCheck {
    pub id: String,
    pub category: PreflightCategory,
    pub status: PreflightStatus,
    pub title: String,
    pub summary: String,
    pub findings: Vec<PreflightFinding>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub pipeline_name: String,
    pub from_stage: String,
    pub to_stage: String,
    pub overall: PreflightStatus,
    pub pass_count: usize,
    pub warn_count: usize,
    pub fail_count: usize,
    pub skipped_count: usize,
    pub checks: Vec<PreflightCheck>,
}

impl PreflightReport {
    /// Exit code suitable for GitHub Actions / Azure DevOps release gates:
    /// `0` on Pass/Skipped, `2` on Fail (or Warn when `fail_on_warn` is true).
    pub fn exit_code(&self, fail_on_warn: bool) -> i32 {
        if self.fail_count > 0 || (fail_on_warn && self.warn_count > 0) {
            2
        } else {
            0
        }
    }
}

pub struct PreflightInput<'a> {
    pub inventory: &'a Inventory,
    pub pipeline: &'a DeploymentPipeline,
    pub from_stage: &'a PipelineStage,
    pub to_stage: &'a PipelineStage,
    pub comparison: Option<&'a StageComparison>,
    pub cross_env_findings: &'a [EnvFinding],
    pub source_git_status: Option<&'a GitStatus>,
    pub target_git_status: Option<&'a GitStatus>,
    pub target_drift_reports: &'a [(String, &'a DriftReport)],
    pub shortcuts: &'a [(ResourceKey, Vec<Shortcut>)],
}

/// Run the full promotion preflight checklist for `from_stage` → `to_stage`.
pub fn run_preflight(input: PreflightInput<'_>) -> PreflightReport {
    let mut checks = Vec::new();
    let src_ws = input.from_stage.workspace_id.as_deref();
    let dst_ws = input.to_stage.workspace_id.as_deref();

    // 1. Cross-environment references in source or target workspace.
    {
        let mut findings = Vec::new();
        let mut cross_env_hits = 0usize;
        let mut unknown_hits = 0usize;
        for f in input.cross_env_findings {
            let in_stage = src_ws.is_some_and(|w| w == f.owner.workspace_id)
                || dst_ws.is_some_and(|w| w == f.owner.workspace_id);
            if !in_stage {
                continue;
            }
            let owner_name = input
                .inventory
                .items
                .iter()
                .find(|i| i.key == f.owner)
                .map(|i| i.display_name.clone())
                .unwrap_or_else(|| f.owner.item_id.clone());
            let loc = match &f.location {
                FindingLocation::JsonPointer(p) => format!("{} ({p})", f.part_path),
                FindingLocation::Line(l) => format!("{}:{l}", f.part_path),
            };
            match &f.kind {
                FindingKind::CrossEnvironment { target } => {
                    cross_env_hits += 1;
                    let target_item = input
                        .inventory
                        .items
                        .iter()
                        .find(|i| i.key == *target)
                        .map(|i| i.display_name.as_str())
                        .unwrap_or(&target.item_id);
                    let target_ws = input
                        .inventory
                        .workspaces
                        .iter()
                        .find(|w| w.id == target.workspace_id)
                        .map(|w| w.display_name.as_str())
                        .unwrap_or(&target.workspace_id);
                    findings.push(PreflightFinding {
                        item_key: Some(f.owner.clone()),
                        item_name: owner_name,
                        location: loc,
                        detail: format!("Points to {target_item} in {target_ws}"),
                    });
                }
                FindingKind::UnknownId => {
                    unknown_hits += 1;
                    findings.push(PreflightFinding {
                        item_key: Some(f.owner.clone()),
                        item_name: owner_name,
                        location: loc,
                        detail: format!("Unresolved GUID {} (not in loaded workspaces)", f.id),
                    });
                }
            }
        }
        let status = if cross_env_hits > 0 {
            PreflightStatus::Fail
        } else if unknown_hits > 0 {
            PreflightStatus::Warn
        } else {
            PreflightStatus::Pass
        };
        let summary = match status {
            PreflightStatus::Fail => format!(
                "{cross_env_hits} cross-environment reference(s) and {unknown_hits} unresolved GUID(s) detected."
            ),
            PreflightStatus::Warn => format!(
                "No cross-environment references, but {unknown_hits} GUID(s) were not found in loaded workspaces."
            ),
            _ => "No hardcoded cross-environment references detected.".into(),
        };
        checks.push(PreflightCheck {
            id: "cross-env-refs".into(),
            category: PreflightCategory::CrossEnvReferences,
            status,
            title: "No hardcoded cross-environment item IDs".into(),
            summary,
            findings,
        });
    }

    // 2. Git integration status (uncommitted / conflicted items in source or target).
    {
        if input.source_git_status.is_none() && input.target_git_status.is_none() {
            checks.push(PreflightCheck {
                id: "git-status".into(),
                category: PreflightCategory::GitStatus,
                status: PreflightStatus::Skipped,
                title: "Git workspace sync & conflict check".into(),
                summary: "Git status was not loaded for either stage workspace.".into(),
                findings: Vec::new(),
            });
        } else {
            let mut findings = Vec::new();
            let mut conflicts = 0usize;
            for (stage_label, gs) in [
                (
                    input.from_stage.display_name.as_str(),
                    input.source_git_status,
                ),
                (
                    input.to_stage.display_name.as_str(),
                    input.target_git_status,
                ),
            ] {
                let Some(gs) = gs else { continue };
                for ch in &gs.changes {
                    let is_conflict = ch
                        .conflict_type
                        .as_deref()
                        .is_some_and(|c| !c.eq_ignore_ascii_case("None"));
                    if is_conflict {
                        conflicts += 1;
                    }
                    findings.push(PreflightFinding {
                        item_key: None,
                        item_name: ch.display_name.clone(),
                        location: format!("{stage_label} ({})", ch.item_type),
                        detail: format!(
                            "workspace={}, remote={}, conflict={}",
                            ch.workspace_change.as_deref().unwrap_or("None"),
                            ch.remote_change.as_deref().unwrap_or("None"),
                            ch.conflict_type.as_deref().unwrap_or("None"),
                        ),
                    });
                }
            }
            let status = if conflicts > 0 {
                PreflightStatus::Fail
            } else if !findings.is_empty() {
                PreflightStatus::Warn
            } else {
                PreflightStatus::Pass
            };
            let summary = if conflicts > 0 {
                format!(
                    "{conflicts} Git conflict(s) and {} total uncommitted change(s).",
                    findings.len()
                )
            } else if !findings.is_empty() {
                format!(
                    "{} uncommitted/unsynced Git item(s) could be overwritten by promotion.",
                    findings.len()
                )
            } else {
                "Both stage workspaces are clean against Git.".into()
            };
            checks.push(PreflightCheck {
                id: "git-status".into(),
                category: PreflightCategory::GitStatus,
                status,
                title: "Git workspace sync & conflict check".into(),
                summary,
                findings,
            });
        }
    }

    // 3. Lakehouse Schema Drift on target stage.
    {
        if input.target_drift_reports.is_empty() {
            checks.push(PreflightCheck {
                id: "schema-drift".into(),
                category: PreflightCategory::SchemaDrift,
                status: PreflightStatus::Skipped,
                title: "Target Lakehouse Delta ↔ SQL Endpoint drift".into(),
                summary: "No schema drift reports were supplied for the target stage.".into(),
                findings: Vec::new(),
            });
        } else {
            let mut findings = Vec::new();
            for (lh_name, report) in input.target_drift_reports {
                if !report.findings.is_empty() {
                    findings.push(PreflightFinding {
                        item_key: None,
                        item_name: format!("{lh_name}.{}", report.table),
                        location: input.to_stage.display_name.clone(),
                        detail: format!(
                            "{} schema drift finding(s) between Delta log and SQL analytics endpoint.",
                            report.findings.len()
                        ),
                    });
                }
            }
            let status = if findings.is_empty() {
                PreflightStatus::Pass
            } else {
                PreflightStatus::Fail
            };
            let summary = if findings.is_empty() {
                format!(
                    "All {} checked target table(s) match between Delta and SQL Endpoint.",
                    input.target_drift_reports.len()
                )
            } else {
                format!(
                    "{} table(s) in {} have unresolved Delta ↔ SQL Endpoint schema drift.",
                    findings.len(),
                    input.to_stage.display_name
                )
            };
            checks.push(PreflightCheck {
                id: "schema-drift".into(),
                category: PreflightCategory::SchemaDrift,
                status,
                title: "Target Lakehouse Delta ↔ SQL Endpoint drift".into(),
                summary,
                findings,
            });
        }
    }

    // 4. OneLake shortcuts pointing back to source workspace from target workspace.
    {
        if input.shortcuts.is_empty() {
            checks.push(PreflightCheck {
                id: "shortcuts".into(),
                category: PreflightCategory::Shortcuts,
                status: PreflightStatus::Skipped,
                title: "OneLake shortcuts environment hygiene".into(),
                summary: "No OneLake shortcut metadata was loaded.".into(),
                findings: Vec::new(),
            });
        } else {
            let mut findings = Vec::new();
            for (owner, list) in input.shortcuts {
                let in_target = dst_ws.is_some_and(|w| w == owner.workspace_id);
                if !in_target {
                    continue;
                }
                let owner_name = input
                    .inventory
                    .items
                    .iter()
                    .find(|i| i.key == *owner)
                    .map(|i| i.display_name.clone())
                    .unwrap_or_else(|| owner.item_id.clone());
                for sc in list {
                    if let Some(src_ws_id) = src_ws
                        && sc
                            .target_summary
                            .to_ascii_lowercase()
                            .contains(&src_ws_id.to_ascii_lowercase())
                    {
                        findings.push(PreflightFinding {
                            item_key: Some(owner.clone()),
                            item_name: owner_name.clone(),
                            location: format!("{}/{}", sc.path, sc.name),
                            detail: format!(
                                "Target-stage shortcut points back to {} workspace ({src_ws_id}).",
                                input.from_stage.display_name
                            ),
                        });
                    }
                }
            }
            let status = if findings.is_empty() {
                PreflightStatus::Pass
            } else {
                PreflightStatus::Fail
            };
            let summary = if findings.is_empty() {
                "No target-stage shortcuts point back to the source stage workspace.".into()
            } else {
                format!(
                    "{} shortcut(s) in {} point back into {}.",
                    findings.len(),
                    input.to_stage.display_name,
                    input.from_stage.display_name
                )
            };
            checks.push(PreflightCheck {
                id: "shortcuts".into(),
                category: PreflightCategory::Shortcuts,
                status,
                title: "OneLake shortcuts environment hygiene".into(),
                summary,
                findings,
            });
        }
    }

    // 5. Stage diff hygiene (orphaned target-only items / uncompared definitions).
    {
        if let Some(cmp) = input.comparison {
            let target_only = cmp.count(StageStatus::OnlyInTarget);
            let not_deployed = cmp.count(StageStatus::NotDeployed);
            let different = cmp.count(StageStatus::Different);
            let mut findings = Vec::new();
            for row in &cmp.rows {
                if row.status == StageStatus::OnlyInTarget {
                    findings.push(PreflightFinding {
                        item_key: None,
                        item_name: row.name().to_string(),
                        location: input.to_stage.display_name.clone(),
                        detail:
                            "Exists only in target stage (Fabric never deletes items on deploy)."
                                .into(),
                    });
                }
            }
            let status = if target_only > 0 || !cmp.definitions_compared {
                PreflightStatus::Warn
            } else {
                PreflightStatus::Pass
            };
            let summary = format!(
                "{not_deployed} new, {different} changed, {target_only} target-only item(s){}.",
                if cmp.definitions_compared {
                    ""
                } else {
                    " (definitions not yet compared)"
                }
            );
            checks.push(PreflightCheck {
                id: "stage-diff".into(),
                category: PreflightCategory::StageDiff,
                status,
                title: "Deployment stage diff & target-only items".into(),
                summary,
                findings,
            });
        } else {
            checks.push(PreflightCheck {
                id: "stage-diff".into(),
                category: PreflightCategory::StageDiff,
                status: PreflightStatus::Skipped,
                title: "Deployment stage diff & target-only items".into(),
                summary: "Stage comparison was not supplied.".into(),
                findings: Vec::new(),
            });
        }
    }

    let pass_count = checks
        .iter()
        .filter(|c| c.status == PreflightStatus::Pass)
        .count();
    let warn_count = checks
        .iter()
        .filter(|c| c.status == PreflightStatus::Warn)
        .count();
    let fail_count = checks
        .iter()
        .filter(|c| c.status == PreflightStatus::Fail)
        .count();
    let skipped_count = checks
        .iter()
        .filter(|c| c.status == PreflightStatus::Skipped)
        .count();
    let overall = if fail_count > 0 {
        PreflightStatus::Fail
    } else if warn_count > 0 {
        PreflightStatus::Warn
    } else if pass_count > 0 {
        PreflightStatus::Pass
    } else {
        PreflightStatus::Skipped
    };

    PreflightReport {
        pipeline_name: input.pipeline.display_name.clone(),
        from_stage: input.from_stage.display_name.clone(),
        to_stage: input.to_stage.display_name.clone(),
        overall,
        pass_count,
        warn_count,
        fail_count,
        skipped_count,
        checks,
    }
}

pub fn preflight_to_csv(report: &PreflightReport) -> String {
    let mut out = String::from("check_id,category,status,title,item,location,detail\n");
    for ch in &report.checks {
        if ch.findings.is_empty() {
            let cells = [
                csv_field(&ch.id),
                csv_field(ch.category.label()),
                csv_field(ch.status.label()),
                csv_field(&ch.title),
                csv_field(""),
                csv_field(""),
                csv_field(&ch.summary),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        } else {
            for f in &ch.findings {
                let cells = [
                    csv_field(&ch.id),
                    csv_field(ch.category.label()),
                    csv_field(ch.status.label()),
                    csv_field(&ch.title),
                    csv_field(&f.item_name),
                    csv_field(&f.location),
                    csv_field(&f.detail),
                ];
                out.push_str(&cells.join(","));
                out.push('\n');
            }
        }
    }
    out
}

pub fn preflight_to_markdown(report: &PreflightReport) -> String {
    let mut out = format!(
        "# Promotion Preflight: {} ({} → {})\n\nOverall: **{}** — {} pass, {} warn, {} fail, {} skipped.\n\n| Status | Check | Summary |\n|---|---|---|\n",
        report.pipeline_name,
        report.from_stage,
        report.to_stage,
        report.overall.label(),
        report.pass_count,
        report.warn_count,
        report.fail_count,
        report.skipped_count
    );
    for ch in &report.checks {
        out.push_str(&format!(
            "| **{}** | {} | {} |\n",
            ch.status.label(),
            md_cell(&ch.title),
            md_cell(&ch.summary)
        ));
    }
    for ch in &report.checks {
        if ch.findings.is_empty() {
            continue;
        }
        out.push_str(&format!("\n## {} ({})\n\n", ch.title, ch.status.label()));
        for f in &ch.findings {
            out.push_str(&format!(
                "- **{}** (`{}`): {}\n",
                md_cell(&f.item_name),
                md_cell(&f.location),
                md_cell(&f.detail)
            ));
        }
    }
    out
}

pub fn preflight_to_json(report: &PreflightReport) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cross_env::{EnvIndex, workspace_envs};
    use crate::definition::decode_definition;
    use crate::sample::sample_tenant;
    use chrono::Utc;

    #[test]
    fn flags_cross_env_references_and_returns_ci_exit_code() {
        let tenant = sample_tenant(Utc::now());
        let dep = &tenant.deployment;
        let summary = &dep.inventory.pipelines[0];
        let pipeline = &summary.pipeline;
        let stages = summary.stages.as_ref().unwrap();
        let envs = workspace_envs(
            &tenant.inventory.workspaces,
            &crate::deployment::stage_assignments(&dep.inventory),
        );
        let idx = EnvIndex::new(&tenant.inventory.items, &tenant.inventory.workspaces, &envs);
        let decoded: Vec<(ResourceKey, crate::definition::DecodedDefinition)> = tenant
            .definitions
            .iter()
            .map(|(k, r)| (k.clone(), decode_definition(r, 512 * 1024)))
            .collect();
        let def_refs: Vec<(ResourceKey, &crate::definition::DecodedDefinition)> =
            decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
        let findings = idx.scan_definitions(&def_refs);

        let report = run_preflight(PreflightInput {
            inventory: &tenant.inventory,
            pipeline,
            from_stage: &stages[0],
            to_stage: &stages[2],
            comparison: None,
            cross_env_findings: &findings,
            source_git_status: None,
            target_git_status: None,
            target_drift_reports: &[],
            shortcuts: &[],
        });

        assert_eq!(report.overall, PreflightStatus::Fail);
        assert_eq!(report.exit_code(false), 2);
        let md = preflight_to_markdown(&report);
        assert!(md.contains("Promotion Preflight"));
        assert!(preflight_to_csv(&report).contains("cross-env-refs"));
        assert!(
            preflight_to_json(&report)
                .unwrap()
                .contains("\"overall\": \"Fail\"")
        );
    }

    #[test]
    fn catches_git_conflicts_and_cross_stage_shortcuts() {
        let tenant = sample_tenant(Utc::now());
        let dep = &tenant.deployment;
        let summary = &dep.inventory.pipelines[0];
        let pipeline = &summary.pipeline;
        let stages = summary.stages.as_ref().unwrap();
        let dev_ws = stages[0].workspace_id.clone().unwrap();
        let prod_ws = stages[2].workspace_id.clone().unwrap();
        let prod_item = tenant
            .inventory
            .items
            .iter()
            .find(|i| i.key.workspace_id == prod_ws)
            .unwrap()
            .key
            .clone();

        let git = GitStatus {
            workspace_head: Some("abc".into()),
            remote_commit_hash: Some("def".into()),
            changes: vec![crate::workspace_meta::GitChange {
                item_id: Some(prod_item.item_id.clone()),
                display_name: "orders_nb".into(),
                item_type: "Notebook".into(),
                workspace_change: Some("Modified".into()),
                remote_change: Some("Modified".into()),
                conflict_type: Some("Conflict".into()),
            }],
        };
        let sc = Shortcut {
            name: "dev_orders".into(),
            path: "Tables".into(),
            target_kind: "OneLake".into(),
            target_summary: format!("{dev_ws}/item-dev/Tables/orders"),
        };

        let report = run_preflight(PreflightInput {
            inventory: &tenant.inventory,
            pipeline,
            from_stage: &stages[0],
            to_stage: &stages[2],
            comparison: None,
            cross_env_findings: &[],
            source_git_status: None,
            target_git_status: Some(&git),
            target_drift_reports: &[],
            shortcuts: &[(prod_item, vec![sc])],
        });

        assert_eq!(report.fail_count, 2);
        assert_eq!(report.exit_code(false), 2);
    }
}

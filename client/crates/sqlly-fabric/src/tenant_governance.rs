//! Monthly Microsoft Fabric Tenant Admin & Governance Pack.
//!
//! Audits tenant security settings against a hardened baseline, flags stale /
//! zero-view items and orphaned workspaces, scores Domain / Sensitivity Label /
//! Endorsement coverage, and checks Entra credential expirations, on-premises
//! gateway health, and BCDR posture.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::export::{csv_field, md_cell};

/// Severity classification for governance findings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum GovernanceSeverity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl GovernanceSeverity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Critical => "Critical",
            Self::High => "High",
            Self::Medium => "Medium",
            Self::Low => "Low",
            Self::Info => "Info",
        }
    }
}

/// One Fabric tenant setting exported from `/v1/admin/tenantsettings`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantSettingEntry {
    pub setting_name: String,
    pub enabled: bool,
    pub security_groups: Vec<String>,
    pub enabled_for_entire_org: bool,
}

/// Result of auditing a tenant setting against the secure baseline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantSettingFinding {
    pub setting_name: String,
    pub severity: GovernanceSeverity,
    pub baseline_expectation: String,
    pub actual_state: String,
    pub remediation: String,
}

/// Activity summary for an item over the governance lookback window.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEventSummary {
    pub workspace_id: String,
    pub item_id: String,
    pub last_viewed_utc: Option<DateTime<Utc>>,
    pub view_count_in_window: u64,
}

/// Workspace item metadata for stale-item, orphan-workspace, and governance
/// coverage audits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceAsset {
    pub workspace_id: String,
    pub workspace_name: String,
    pub item_id: String,
    pub item_name: String,
    pub item_type: String,
    pub domain: Option<String>,
    pub sensitivity_label: Option<String>,
    /// e.g. `"Certified"`, `"Promoted"`, or `None`.
    pub endorsement: Option<String>,
    /// Active workspace admins/owners for this item's workspace.
    pub active_admins: Vec<String>,
}

/// Coverage metrics for Domains, Sensitivity Labels, and Endorsements.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EndorsementAndDomainAudit {
    pub total_assets: usize,
    pub domain_assigned_count: usize,
    pub domain_coverage_pct: f64,
    pub sensitivity_label_count: usize,
    pub sensitivity_label_coverage_pct: f64,
    pub certified_count: usize,
    pub promoted_count: usize,
    pub endorsed_pct: f64,
}

/// Entra application credential type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialKind {
    Secret,
    Certificate,
}

impl CredentialKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Secret => "Client Secret",
            Self::Certificate => "Certificate",
        }
    }
}

/// Entra service principal credential expiry record linked to Fabric connections.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialExpiryRecord {
    pub app_name: String,
    pub app_id: String,
    pub kind: CredentialKind,
    pub expires_utc: DateTime<Utc>,
    pub used_by_connections: Vec<String>,
}

/// On-premises or VNet data gateway health record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayHealthRecord {
    pub gateway_name: String,
    pub status: String,
    pub version: String,
    pub out_of_date: bool,
    pub failed_datasources: Vec<String>,
}

/// Workspace BCDR (Business Continuity & Disaster Recovery) posture record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BcdrPostureRecord {
    pub workspace: String,
    pub has_restore_points: bool,
    pub bcdr_enabled: bool,
    pub cross_region_backup: bool,
}

/// Unified governance finding across all audit pillars.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernanceFinding {
    pub category: String,
    pub severity: GovernanceSeverity,
    pub subject: String,
    pub detail: String,
    pub remediation: String,
}

/// Input bundle for the monthly Fabric tenant governance audit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantGovernanceInput {
    pub evaluated_at_utc: DateTime<Utc>,
    /// Days without views before a Report or SemanticModel is flagged stale (e.g. 30 or 90).
    pub stale_lookback_days: i64,
    /// Days before expiry to warn on Entra secrets/certificates (e.g. 30).
    pub credential_warning_days: i64,
    pub tenant_settings: Vec<TenantSettingEntry>,
    pub assets: Vec<WorkspaceAsset>,
    pub activity: Vec<ActivityEventSummary>,
    pub credentials: Vec<CredentialExpiryRecord>,
    pub gateways: Vec<GatewayHealthRecord>,
    pub bcdr_records: Vec<BcdrPostureRecord>,
}

/// Complete monthly Fabric tenant governance audit report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TenantGovernanceReport {
    pub evaluated_at_utc: DateTime<Utc>,
    pub setting_findings: Vec<TenantSettingFinding>,
    pub stale_assets: Vec<String>,
    pub orphaned_workspaces: Vec<String>,
    pub endorsement_audit: EndorsementAndDomainAudit,
    pub findings: Vec<GovernanceFinding>,
    pub critical_count: usize,
    pub high_count: usize,
    pub medium_count: usize,
    pub low_count: usize,
    pub severity_counts: BTreeMap<String, usize>,
    pub remediation_checklist: Vec<String>,
}

struct SettingBaseline {
    name: &'static str,
    severity: GovernanceSeverity,
    disallow_entire_org: bool,
    prefer_disabled: bool,
    expectation: &'static str,
    remediation: &'static str,
}

const SECURE_BASELINES: &[SettingBaseline] = &[
    SettingBaseline {
        name: "PublishToWeb",
        severity: GovernanceSeverity::Critical,
        disallow_entire_org: true,
        prefer_disabled: true,
        expectation: "Disabled or restricted to an approved public-comms security group.",
        remediation: "Restrict PublishToWeb to a dedicated security group and audit existing public embed codes.",
    },
    SettingBaseline {
        name: "ExportExcel",
        severity: GovernanceSeverity::Medium,
        disallow_entire_org: true,
        prefer_disabled: false,
        expectation: "Scoped to approved security groups rather than the entire organization.",
        remediation: "Scope ExportExcel to approved analyst security groups and enforce sensitivity labels.",
    },
    SettingBaseline {
        name: "ExportCsv",
        severity: GovernanceSeverity::Medium,
        disallow_entire_org: true,
        prefer_disabled: false,
        expectation: "Scoped to approved security groups rather than the entire organization.",
        remediation: "Scope ExportCsv to approved security groups to curb unmanaged data exfiltration.",
    },
    SettingBaseline {
        name: "GuestUserAccess",
        severity: GovernanceSeverity::High,
        disallow_entire_org: true,
        prefer_disabled: false,
        expectation: "Restricted to specific B2B security groups, never entire org.",
        remediation: "Restrict GuestUserAccess to an Entra B2B security group with Conditional Access.",
    },
    SettingBaseline {
        name: "ServicePrincipalApi",
        severity: GovernanceSeverity::High,
        disallow_entire_org: true,
        prefer_disabled: false,
        expectation: "Enabled only for a dedicated Fabric automation security group.",
        remediation: "Restrict ServicePrincipalApi to a dedicated automation security group.",
    },
    SettingBaseline {
        name: "OneLakeExternalSharing",
        severity: GovernanceSeverity::High,
        disallow_entire_org: true,
        prefer_disabled: true,
        expectation: "Disabled or tightly scoped to approved data-sharing security groups.",
        remediation: "Disable OneLakeExternalSharing org-wide and allow only approved security groups.",
    },
];

/// Run the full monthly Fabric tenant governance audit.
pub fn audit_tenant_governance(input: &TenantGovernanceInput) -> TenantGovernanceReport {
    let mut findings = Vec::new();
    let mut setting_findings = Vec::new();

    // 1. Tenant settings baseline audit
    for setting in &input.tenant_settings {
        if let Some(baseline) = SECURE_BASELINES
            .iter()
            .find(|b| b.name.eq_ignore_ascii_case(&setting.setting_name))
        {
            let violates_entire_org =
                baseline.disallow_entire_org && setting.enabled && setting.enabled_for_entire_org;
            let violates_prefer_disabled =
                baseline.prefer_disabled && setting.enabled && setting.security_groups.is_empty();
            if violates_entire_org || violates_prefer_disabled {
                let actual = if setting.enabled_for_entire_org {
                    "Enabled for entire organization".to_string()
                } else {
                    format!(
                        "Enabled with {} security group(s)",
                        setting.security_groups.len()
                    )
                };
                let sf = TenantSettingFinding {
                    setting_name: setting.setting_name.clone(),
                    severity: baseline.severity,
                    baseline_expectation: baseline.expectation.to_string(),
                    actual_state: actual.clone(),
                    remediation: baseline.remediation.to_string(),
                };
                findings.push(GovernanceFinding {
                    category: "Tenant Setting".into(),
                    severity: baseline.severity,
                    subject: setting.setting_name.clone(),
                    detail: format!("{actual} — expected: {}", baseline.expectation),
                    remediation: baseline.remediation.to_string(),
                });
                setting_findings.push(sf);
            }
        }
    }

    // 2. Stale / zero-view Reports & Semantic Models + Orphaned Workspaces
    let mut activity_map: BTreeMap<(String, String), &ActivityEventSummary> = BTreeMap::new();
    for act in &input.activity {
        activity_map.insert((act.workspace_id.clone(), act.item_id.clone()), act);
    }

    let mut stale_assets = Vec::new();
    let mut orphan_ws_set: BTreeSet<String> = BTreeSet::new();
    let mut domain_assigned = 0_usize;
    let mut label_assigned = 0_usize;
    let mut certified = 0_usize;
    let mut promoted = 0_usize;

    for asset in &input.assets {
        if asset
            .domain
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty())
        {
            domain_assigned += 1;
        }
        if asset
            .sensitivity_label
            .as_deref()
            .is_some_and(|l| !l.trim().is_empty())
        {
            label_assigned += 1;
        }
        if let Some(end) = asset.endorsement.as_deref() {
            if end.eq_ignore_ascii_case("certified") {
                certified += 1;
            } else if end.eq_ignore_ascii_case("promoted") {
                promoted += 1;
            }
        }

        if asset.active_admins.is_empty() {
            orphan_ws_set.insert(format!("{} ({})", asset.workspace_name, asset.workspace_id));
        }

        let is_bi_asset = asset.item_type.eq_ignore_ascii_case("Report")
            || asset.item_type.eq_ignore_ascii_case("SemanticModel");
        if is_bi_asset {
            let key = (asset.workspace_id.clone(), asset.item_id.clone());
            let is_stale = match activity_map.get(&key) {
                None => true,
                Some(act) => {
                    act.view_count_in_window == 0
                        || act.last_viewed_utc.is_none_or(|dt| {
                            (input.evaluated_at_utc - dt).num_days() > input.stale_lookback_days
                        })
                }
            };
            if is_stale {
                let label = format!(
                    "{} / {} ({})",
                    asset.workspace_name, asset.item_name, asset.item_type
                );
                stale_assets.push(label.clone());
                findings.push(GovernanceFinding {
                    category: "Stale Asset".into(),
                    severity: GovernanceSeverity::Low,
                    subject: label,
                    detail: format!(
                        "Zero views or no activity in the last {} days.",
                        input.stale_lookback_days
                    ),
                    remediation: "Archive or retire unused Report/Semantic Model to reclaim capacity CU and reduce clutter.".into(),
                });
            }
        }
    }

    let orphaned_workspaces: Vec<String> = orphan_ws_set.into_iter().collect();
    for ws in &orphaned_workspaces {
        findings.push(GovernanceFinding {
            category: "Orphaned Workspace".into(),
            severity: GovernanceSeverity::High,
            subject: ws.clone(),
            detail: "Workspace has no active Admin/Owner assigned.".into(),
            remediation: "Assign at least two active Entra users or an admin security group as Workspace Admin.".into(),
        });
    }

    let total_assets = input.assets.len();
    let pct = |n: usize| {
        if total_assets == 0 {
            100.0
        } else {
            (n as f64 / total_assets as f64) * 100.0
        }
    };
    let endorsement_audit = EndorsementAndDomainAudit {
        total_assets,
        domain_assigned_count: domain_assigned,
        domain_coverage_pct: pct(domain_assigned),
        sensitivity_label_count: label_assigned,
        sensitivity_label_coverage_pct: pct(label_assigned),
        certified_count: certified,
        promoted_count: promoted,
        endorsed_pct: pct(certified + promoted),
    };

    // 3. Credential expiry checks
    for cred in &input.credentials {
        let days_left = (cred.expires_utc - input.evaluated_at_utc).num_days();
        if days_left <= 0 {
            findings.push(GovernanceFinding {
                category: "Credential Expiry".into(),
                severity: GovernanceSeverity::Critical,
                subject: format!("{} ({})", cred.app_name, cred.kind.label()),
                detail: format!(
                    "Expired {} day(s) ago; affects {} connection(s): {}.",
                    -days_left,
                    cred.used_by_connections.len(),
                    cred.used_by_connections.join(", ")
                ),
                remediation: "Rotate the Entra credential immediately and update affected Fabric connections.".into(),
            });
        } else if days_left <= input.credential_warning_days {
            findings.push(GovernanceFinding {
                category: "Credential Expiry".into(),
                severity: GovernanceSeverity::High,
                subject: format!("{} ({})", cred.app_name, cred.kind.label()),
                detail: format!(
                    "Expires in {days_left} day(s); affects {} connection(s): {}.",
                    cred.used_by_connections.len(),
                    cred.used_by_connections.join(", ")
                ),
                remediation: "Schedule secret/certificate rotation before expiry to prevent pipeline and gateway outages.".into(),
            });
        }
    }

    // 4. Gateway health checks
    for gw in &input.gateways {
        let offline =
            !gw.status.eq_ignore_ascii_case("online") && !gw.status.eq_ignore_ascii_case("live");
        if offline || !gw.failed_datasources.is_empty() {
            findings.push(GovernanceFinding {
                category: "Gateway Health".into(),
                severity: if offline {
                    GovernanceSeverity::Critical
                } else {
                    GovernanceSeverity::High
                },
                subject: gw.gateway_name.clone(),
                detail: format!(
                    "Status={}, version={}, failed datasources={}.",
                    gw.status,
                    gw.version,
                    gw.failed_datasources.len()
                ),
                remediation: "Verify gateway cluster service health, network connectivity, and failed datasource credentials.".into(),
            });
        } else if gw.out_of_date {
            findings.push(GovernanceFinding {
                category: "Gateway Health".into(),
                severity: GovernanceSeverity::Medium,
                subject: gw.gateway_name.clone(),
                detail: format!("Gateway version {} is out of date.", gw.version),
                remediation:
                    "Upgrade the on-premises data gateway to the latest supported monthly release."
                        .into(),
            });
        }
    }

    // 5. BCDR posture checks
    for bcdr in &input.bcdr_records {
        if !bcdr.bcdr_enabled || !bcdr.has_restore_points {
            findings.push(GovernanceFinding {
                category: "BCDR Posture".into(),
                severity: if !bcdr.bcdr_enabled {
                    GovernanceSeverity::High
                } else {
                    GovernanceSeverity::Medium
                },
                subject: bcdr.workspace.clone(),
                detail: format!(
                    "bcdr_enabled={}, has_restore_points={}, cross_region_backup={}.",
                    bcdr.bcdr_enabled, bcdr.has_restore_points, bcdr.cross_region_backup
                ),
                remediation: "Enable Fabric BCDR / OneLake disaster recovery and verify periodic restore points.".into(),
            });
        }
    }

    findings.sort_by(|a, b| {
        a.severity
            .cmp(&b.severity)
            .then_with(|| a.category.cmp(&b.category))
            .then_with(|| a.subject.cmp(&b.subject))
    });

    let mut critical_count = 0_usize;
    let mut high_count = 0_usize;
    let mut medium_count = 0_usize;
    let mut low_count = 0_usize;
    let mut severity_counts: BTreeMap<String, usize> = BTreeMap::new();
    for f in &findings {
        *severity_counts
            .entry(f.severity.label().to_string())
            .or_insert(0) += 1;
        match f.severity {
            GovernanceSeverity::Critical => critical_count += 1,
            GovernanceSeverity::High => high_count += 1,
            GovernanceSeverity::Medium => medium_count += 1,
            GovernanceSeverity::Low | GovernanceSeverity::Info => low_count += 1,
        }
    }

    let mut remediation_checklist = Vec::new();
    let mut seen_rem: BTreeSet<String> = BTreeSet::new();
    for f in &findings {
        let item = format!("[{}] {}: {}", f.severity.label(), f.subject, f.remediation);
        if seen_rem.insert(item.clone()) {
            remediation_checklist.push(item);
        }
    }

    TenantGovernanceReport {
        evaluated_at_utc: input.evaluated_at_utc,
        setting_findings,
        stale_assets,
        orphaned_workspaces,
        endorsement_audit,
        findings,
        critical_count,
        high_count,
        medium_count,
        low_count,
        severity_counts,
        remediation_checklist,
    }
}

impl TenantGovernanceReport {
    /// Render the monthly governance pack as Markdown.
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# Microsoft Fabric Monthly Tenant Governance Pack\n\n");
        out.push_str(&format!(
            "- **Evaluated:** {}\n- **Findings:** Critical {} | High {} | Medium {} | Low {}\n- **Coverage:** Domains {:.1}% | Sensitivity Labels {:.1}% | Endorsed {:.1}% ({} certified, {} promoted)\n- **Hygiene:** {} stale asset(s) | {} orphaned workspace(s)\n\n",
            self.evaluated_at_utc.to_rfc3339(),
            self.critical_count,
            self.high_count,
            self.medium_count,
            self.low_count,
            self.endorsement_audit.domain_coverage_pct,
            self.endorsement_audit.sensitivity_label_coverage_pct,
            self.endorsement_audit.endorsed_pct,
            self.endorsement_audit.certified_count,
            self.endorsement_audit.promoted_count,
            self.stale_assets.len(),
            self.orphaned_workspaces.len()
        ));

        if !self.findings.is_empty() {
            out.push_str("## Findings\n\n");
            out.push_str("| Severity | Category | Subject | Detail | Remediation |\n");
            out.push_str("| --- | --- | --- | --- | --- |\n");
            for f in &self.findings {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} |\n",
                    f.severity.label(),
                    md_cell(&f.category),
                    md_cell(&f.subject),
                    md_cell(&f.detail),
                    md_cell(&f.remediation)
                ));
            }
            out.push('\n');
        }

        if !self.remediation_checklist.is_empty() {
            out.push_str("## Remediation Checklist\n\n");
            for item in &self.remediation_checklist {
                out.push_str(&format!("- [ ] {}\n", md_cell(item)));
            }
            out.push('\n');
        }

        out
    }

    /// Render all findings as RFC 4180 CSV.
    pub fn to_csv(&self) -> String {
        let mut out = String::from("severity,category,subject,detail,remediation\r\n");
        for f in &self.findings {
            let cols = [
                csv_field(f.severity.label()),
                csv_field(&f.category),
                csv_field(&f.subject),
                csv_field(&f.detail),
                csv_field(&f.remediation),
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

    fn ts(year: i32, month: u32, day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(year, month, day, 0, 0, 0).unwrap()
    }

    #[test]
    fn audits_all_governance_pillars_and_generates_checklist() {
        let now = ts(2026, 6, 15);
        let input = TenantGovernanceInput {
            evaluated_at_utc: now,
            stale_lookback_days: 30,
            credential_warning_days: 30,
            tenant_settings: vec![
                TenantSettingEntry {
                    setting_name: "PublishToWeb".into(),
                    enabled: true,
                    security_groups: vec![],
                    enabled_for_entire_org: true,
                },
                TenantSettingEntry {
                    setting_name: "ServicePrincipalApi".into(),
                    enabled: true,
                    security_groups: vec!["sg-fabric-automation".into()],
                    enabled_for_entire_org: false,
                },
            ],
            assets: vec![
                WorkspaceAsset {
                    workspace_id: "ws-1".into(),
                    workspace_name: "Finance".into(),
                    item_id: "rep-1".into(),
                    item_name: "Old Q1 Deck".into(),
                    item_type: "Report".into(),
                    domain: Some("Finance".into()),
                    sensitivity_label: Some("Confidential".into()),
                    endorsement: Some("Certified".into()),
                    active_admins: vec![],
                },
                WorkspaceAsset {
                    workspace_id: "ws-2".into(),
                    workspace_name: "Sales".into(),
                    item_id: "sm-1".into(),
                    item_name: "Revenue".into(),
                    item_type: "SemanticModel".into(),
                    domain: None,
                    sensitivity_label: None,
                    endorsement: Some("Promoted".into()),
                    active_admins: vec!["admin@contoso.com".into()],
                },
            ],
            activity: vec![ActivityEventSummary {
                workspace_id: "ws-2".into(),
                item_id: "sm-1".into(),
                last_viewed_utc: Some(ts(2026, 6, 14)),
                view_count_in_window: 142,
            }],
            credentials: vec![CredentialExpiryRecord {
                app_name: "sp-fabric-ci".into(),
                app_id: "0000-1111".into(),
                kind: CredentialKind::Secret,
                expires_utc: ts(2026, 6, 25),
                used_by_connections: vec!["conn-sql-prod".into()],
            }],
            gateways: vec![GatewayHealthRecord {
                gateway_name: "gw-onprem-01".into(),
                status: "Online".into(),
                version: "3000.210.1".into(),
                out_of_date: true,
                failed_datasources: vec![],
            }],
            bcdr_records: vec![BcdrPostureRecord {
                workspace: "Finance".into(),
                has_restore_points: false,
                bcdr_enabled: false,
                cross_region_backup: false,
            }],
        };

        let report = audit_tenant_governance(&input);
        assert_eq!(report.setting_findings.len(), 1);
        assert_eq!(report.stale_assets.len(), 1);
        assert_eq!(report.orphaned_workspaces.len(), 1);
        assert_eq!(report.critical_count, 1);
        assert_eq!(report.high_count, 3); // orphan ws + expiring cred + bcdr
        assert_eq!(report.medium_count, 1); // out-of-date gateway
        assert_eq!(report.low_count, 1); // stale report
        assert!((report.endorsement_audit.domain_coverage_pct - 50.0).abs() < 0.01);
        assert!((report.endorsement_audit.endorsed_pct - 100.0).abs() < 0.01);
        assert!(!report.remediation_checklist.is_empty());

        let md = report.to_markdown().replace("\r\n", "\n");
        assert!(md.contains("PublishToWeb"));
        assert!(md.contains("- [ ] \\[Critical\\]"));

        let csv = report.to_csv().replace("\r\n", "\n");
        assert!(csv.contains("Gateway Health"));

        let json: serde_json::Value = serde_json::from_str(&report.to_json()).unwrap();
        assert_eq!(json["critical_count"], 1);
    }
}

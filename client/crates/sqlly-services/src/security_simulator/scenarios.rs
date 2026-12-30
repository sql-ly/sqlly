use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sqlly_core::DatabaseType;

use super::core::SimText;
use super::core::{
    AccessRequest, DataOutcome, Decision, Effect, EvidenceCategory, ExecutionSecurityMode, Grant,
    IdentityMappingKind, Membership, MembershipOptions, NativeAction, NativeId, Outcome,
    PolicyRule, PrincipalKind, ResourceKind, SecuritySnapshot, SessionContext, VerificationLevel,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HypotheticalChange {
    GrantPrivilege {
        subject: NativeId,
        resource: NativeId,
        action: NativeAction,
        columns: Vec<String>,
        with_grant_option: bool,
    },
    DenyPrivilege {
        subject: NativeId,
        resource: NativeId,
        action: NativeAction,
        columns: Vec<String>,
    },
    RevokePrivilege {
        subject: NativeId,
        resource: NativeId,
        action: NativeAction,
        columns: Vec<String>,
    },
    AddRoleMember {
        member: NativeId,
        role: NativeId,
        options: MembershipOptions,
    },
    RemoveRoleMember {
        member: NativeId,
        role: NativeId,
    },
    DropPrincipal {
        principal: NativeId,
    },
    ChangeOwner {
        resource: NativeId,
        new_owner: NativeId,
    },
    UpsertPolicy {
        policy: PolicyRule,
    },
    RemovePolicy {
        policy_id: NativeId,
    },
    SetRlsEnabled {
        resource: NativeId,
        enabled: bool,
        force_rls: bool,
    },
}

impl HypotheticalChange {
    pub fn summary(&self) -> SimText {
        match self {
            Self::GrantPrivilege {
                subject,
                resource,
                action,
                columns,
                with_grant_option,
            } => {
                let cols = if columns.is_empty() {
                    String::new()
                } else {
                    format!("({})", columns.join(", "))
                };
                let wgo = if *with_grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                };
                sim_text!(
                    "services.security_simulator.scenarios.change_summary.grant",
                    "GRANT {action}{cols} ON {resource} TO {subject}{wgo}",
                    action = action,
                    cols = cols,
                    resource = resource,
                    subject = subject,
                    wgo = wgo
                )
            }
            Self::DenyPrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let cols = if columns.is_empty() {
                    String::new()
                } else {
                    format!("({})", columns.join(", "))
                };
                sim_text!(
                    "services.security_simulator.scenarios.change_summary.deny",
                    "DENY {action}{cols} ON {resource} TO {subject}",
                    action = action,
                    cols = cols,
                    resource = resource,
                    subject = subject
                )
            }
            Self::RevokePrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let cols = if columns.is_empty() {
                    String::new()
                } else {
                    format!("({})", columns.join(", "))
                };
                sim_text!(
                    "services.security_simulator.scenarios.change_summary.revoke",
                    "REVOKE {action}{cols} ON {resource} FROM {subject}",
                    action = action,
                    cols = cols,
                    resource = resource,
                    subject = subject
                )
            }
            Self::AddRoleMember {
                member,
                role,
                options,
            } => {
                let admin = if options.admin_option {
                    " WITH ADMIN OPTION"
                } else {
                    ""
                };
                sim_text!(
                    "services.security_simulator.scenarios.change_summary.add_member_role",
                    "ADD MEMBER {member} TO ROLE {role}{admin}",
                    member = member,
                    role = role,
                    admin = admin
                )
            }
            Self::RemoveRoleMember { member, role } => {
                sim_text!(
                    "services.security_simulator.scenarios.change_summary.remove_member_role",
                    "REMOVE MEMBER {member} FROM ROLE {role}",
                    member = member,
                    role = role
                )
            }
            Self::DropPrincipal { principal } => sim_text!(
                "services.security_simulator.scenarios.change_summary.drop_principal",
                "DROP PRINCIPAL {principal}",
                principal = principal
            ),
            Self::ChangeOwner {
                resource,
                new_owner,
            } => sim_text!(
                "services.security_simulator.scenarios.change_summary.alter_owner",
                "ALTER OWNER OF {resource} TO {new_owner}",
                resource = resource,
                new_owner = new_owner
            ),
            Self::UpsertPolicy { policy } => {
                sim_text!(
                    "services.security_simulator.scenarios.change_summary.upsert_policy",
                    "UPSERT POLICY {policy_name} ON {resource}",
                    policy_name = policy.name,
                    resource = policy.resource
                )
            }
            Self::RemovePolicy { policy_id } => sim_text!(
                "services.security_simulator.scenarios.change_summary.drop_policy",
                "DROP POLICY {policy_id}",
                policy_id = policy_id
            ),
            Self::SetRlsEnabled {
                resource,
                enabled,
                force_rls,
            } => sim_text!(
                "services.security_simulator.scenarios.change_summary.set_rls_enabled_force",
                "SET RLS ON {resource} (enabled={enabled}, force={force_rls})",
                resource = resource,
                enabled = enabled,
                force_rls = force_rls
            ),
        }
    }
}

/// Stable content hash of an overlay's change list, so two different What-If overlays never
/// share a snapshot id (and therefore never share `DecisionCache` entries).
fn overlay_fingerprint(changes: &[HypotheticalChange]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for change in changes {
        // Serialization of these plain structs is deterministic (no maps).
        hasher.update(serde_json::to_vec(change).unwrap_or_default());
        hasher.update([0u8]);
    }
    hasher
        .finalize()
        .iter()
        .take(12)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn actions_match(a: &NativeAction, b: &NativeAction) -> bool {
    a.as_str().trim().eq_ignore_ascii_case(b.as_str().trim())
}

/// Removes the catalog entries a GRANT, DENY or REVOKE on `(subject, resource, action, columns)`
/// replaces, the way the engine's permission catalog does (verified on SQL Server 2022 and
/// PostgreSQL 18):
/// - Entries for other principals (including roles the subject belongs to) and default-ACL or
///   future grants are never touched, so a DENY held through a role still wins.
/// - A column-level statement replaces only the named columns of that principal's column entries.
/// - A table-level statement replaces the table-level entry. On SQL Server a table-level GRANT or
///   DENY also replaces that principal's column entries for the action (one row per permission in
///   `sys.database_permissions`); on PostgreSQL column privileges survive a table-level GRANT.
/// - A table-level REVOKE removes the column entries too on both engines.
fn clear_replaced_entries(
    grants: &mut Vec<Grant>,
    target: (&NativeId, &NativeId, &NativeAction),
    columns: &[String],
    table_statement_clears_columns: bool,
) {
    let (subject, resource, action) = target;
    let named: BTreeSet<String> = columns
        .iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .collect();
    grants.retain_mut(|g| {
        let same = g.subject == *subject
            && g.resource == *resource
            && !g.is_default_acl
            && !g.is_future_grant
            && actions_match(&g.action, action);
        if !same {
            return true;
        }
        match (named.is_empty(), g.columns.is_empty()) {
            // Table-level statement vs table-level entry.
            (true, true) => false,
            // Table-level statement vs column entry.
            (true, false) => !table_statement_clears_columns,
            // Column statement vs table-level entry: separate scope.
            (false, true) => true,
            // Column statement vs column entry: drop just the named columns.
            (false, false) => {
                g.columns
                    .retain(|c| !named.contains(&c.trim().to_ascii_lowercase()));
                !g.columns.is_empty()
            }
        }
    });
}

/// Applies hypothetical changes over a cloned snapshot without touching any live database.
pub fn apply_hypothetical_overlay(
    baseline: &SecuritySnapshot,
    changes: &[HypotheticalChange],
) -> SecuritySnapshot {
    let mut overlay = baseline.clone();
    overlay.id = format!("{}:whatif:{}", baseline.id, overlay_fingerprint(changes));
    overlay.is_hypothetical_overlay = true;
    let sql_server_catalog = matches!(
        baseline.database_type,
        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
    );

    for change in changes {
        match change {
            HypotheticalChange::GrantPrivilege {
                subject,
                resource,
                action,
                columns,
                with_grant_option,
            } => {
                clear_replaced_entries(
                    &mut overlay.grants,
                    (subject, resource, action),
                    columns,
                    sql_server_catalog,
                );
                overlay.grants.push(Grant {
                    subject: subject.clone(),
                    resource: resource.clone(),
                    action: action.clone(),
                    columns: columns.clone(),
                    effect: Effect::Allow,
                    grantor: Some(NativeId::new("what_if_overlay")),
                    delegable: *with_grant_option,
                    is_default_acl: false,
                    is_future_grant: false,
                    host_scope: None,
                    condition: None,
                    provenance: None,
                });
            }
            HypotheticalChange::DenyPrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                clear_replaced_entries(
                    &mut overlay.grants,
                    (subject, resource, action),
                    columns,
                    sql_server_catalog,
                );
                overlay.grants.push(Grant {
                    subject: subject.clone(),
                    resource: resource.clone(),
                    action: action.clone(),
                    columns: columns.clone(),
                    effect: Effect::Deny,
                    grantor: Some(NativeId::new("what_if_overlay")),
                    delegable: false,
                    is_default_acl: false,
                    is_future_grant: false,
                    host_scope: None,
                    condition: None,
                    provenance: None,
                });
            }
            HypotheticalChange::RevokePrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                clear_replaced_entries(
                    &mut overlay.grants,
                    (subject, resource, action),
                    columns,
                    true,
                );
            }
            HypotheticalChange::AddRoleMember {
                member,
                role,
                options,
            } => {
                overlay
                    .memberships
                    .retain(|m| !(m.member == *member && m.role == *role));
                overlay.memberships.push(Membership {
                    grantor: None,
                    member: member.clone(),
                    role: role.clone(),
                    options: *options,
                    provenance: None,
                });
            }
            HypotheticalChange::RemoveRoleMember { member, role } => {
                overlay
                    .memberships
                    .retain(|m| !(m.member == *member && m.role == *role));
            }
            HypotheticalChange::DropPrincipal { principal } => {
                overlay.principals.retain(|p| p.id != *principal);
                overlay
                    .memberships
                    .retain(|m| m.member != *principal && m.role != *principal);
                overlay.grants.retain(|g| g.subject != *principal);
            }
            HypotheticalChange::ChangeOwner {
                resource,
                new_owner,
            } => {
                if let Some(res) = overlay.resources.iter_mut().find(|r| r.id == *resource) {
                    res.attributes.owner = Some(new_owner.clone());
                }
            }
            HypotheticalChange::UpsertPolicy { policy } => {
                overlay.policies.retain(|p| p.id != policy.id);
                overlay.policies.push(policy.clone());
            }
            HypotheticalChange::RemovePolicy { policy_id } => {
                overlay.policies.retain(|p| p.id != *policy_id);
            }
            HypotheticalChange::SetRlsEnabled {
                resource,
                enabled,
                force_rls,
            } => {
                if let Some(res) = overlay.resources.iter_mut().find(|r| r.id == *resource) {
                    res.attributes.rls_enabled = *enabled;
                    res.attributes.force_rls = *force_rls;
                }
            }
        }
    }

    overlay
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffTransition {
    NewlyAllowed,
    NewlyDenied,
    NewlyConditional,
    NewlyUnknown,
    DataRestrictionChanged,
    DelegationChanged,
    ScopeHidden,
    Unchanged,
}

impl DiffTransition {
    pub fn code(self) -> &'static str {
        match self {
            Self::NewlyAllowed => "newly_allowed",
            Self::NewlyDenied => "newly_denied",
            Self::NewlyConditional => "newly_conditional",
            Self::NewlyUnknown => "newly_unknown",
            Self::DataRestrictionChanged => "data_restriction_changed",
            Self::DelegationChanged => "delegation_changed",
            Self::ScopeHidden => "scope_hidden",
            Self::Unchanged => "unchanged",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionDiffEntry {
    pub principal: NativeId,
    pub resource: NativeId,
    pub action: NativeAction,
    pub before: Outcome,
    pub after: Outcome,
    pub before_row: DataOutcome,
    pub after_row: DataOutcome,
    pub before_delegable: bool,
    pub after_delegable: bool,
    pub transition: DiffTransition,
    pub explanation: SimText,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub label_before: String,
    pub label_after: String,
    pub entries: Vec<DecisionDiffEntry>,
    pub affected_principals: Vec<NativeId>,
    pub affected_resources: Vec<NativeId>,
    pub warnings: Vec<SimText>,
}

impl ComparisonReport {
    pub fn count(&self, transition: DiffTransition) -> usize {
        self.entries
            .iter()
            .filter(|e| e.transition == transition)
            .count()
    }
}

/// Compares decisions across two snapshots (or baseline vs What-If) without false revocations on hidden objects.
pub fn compare_snapshots(
    before: &SecuritySnapshot,
    after: &SecuritySnapshot,
    actions: &[NativeAction],
    evaluate: impl Fn(&SecuritySnapshot, &AccessRequest) -> Decision,
) -> ComparisonReport {
    let mut principal_ids = BTreeSet::new();
    for p in &before.principals {
        if p.kind != PrincipalKind::PublicPseudoRole {
            principal_ids.insert(p.id.clone());
        }
    }
    for p in &after.principals {
        if p.kind != PrincipalKind::PublicPseudoRole {
            principal_ids.insert(p.id.clone());
        }
    }

    let mut resource_ids = BTreeSet::new();
    for r in &before.resources {
        resource_ids.insert(r.id.clone());
    }
    for r in &after.resources {
        resource_ids.insert(r.id.clone());
    }

    let mut entries = Vec::new();
    let mut warnings: Vec<SimText> = Vec::new();

    if before.has_incomplete_discovery() || after.has_incomplete_discovery() {
        warnings.push(
            sim_text!(
                "services.security_simulator.scenarios.warning.one_both_snapshots_partial_metadata_visibility",
                "One or both snapshots have partial metadata visibility; objects missing due to collector scope are marked scope_hidden rather than revoked."
            ),
        );
    }

    for principal in &principal_ids {
        for resource in &resource_ids {
            let in_before = before.resource(resource).is_some();
            let in_after = after.resource(resource).is_some();
            if in_before
                && !in_after
                && !after.is_hypothetical_overlay
                && after.has_incomplete_discovery()
            {
                for action in actions {
                    entries.push(DecisionDiffEntry {
                        principal: principal.clone(),
                        resource: resource.clone(),
                        action: action.clone(),
                        before: Outcome::Unknown,
                        after: Outcome::Unknown,
                        before_row: DataOutcome::Unknown,
                        after_row: DataOutcome::Unknown,
                        before_delegable: false,
                        after_delegable: false,
                        transition: DiffTransition::ScopeHidden,
                        explanation: sim_text!(
                            "services.security_simulator.scenarios.explanation.resource_absent_newer_incomplete_snapshot_not",
                            "Resource '{resource}' is absent from the newer incomplete snapshot; not treated as a permission revocation.",
                            resource = resource
                        ),
                    });
                }
                continue;
            }

            for action in actions {
                let req = AccessRequest::new(principal.clone(), resource.clone(), action.clone());
                let mut dec_before = evaluate(before, &req);
                let mut dec_after = evaluate(after, &req);
                if after.is_hypothetical_overlay {
                    dec_after.verification = VerificationLevel::StaticInferred;
                }
                if before.is_hypothetical_overlay {
                    dec_before.verification = VerificationLevel::StaticInferred;
                }

                let transition = classify_transition(&dec_before, &dec_after);
                entries.push(DecisionDiffEntry {
                    principal: principal.clone(),
                    resource: resource.clone(),
                    action: action.clone(),
                    before: dec_before.authorization,
                    after: dec_after.authorization,
                    before_row: dec_before.row_access,
                    after_row: dec_after.row_access,
                    before_delegable: dec_before.delegable,
                    after_delegable: dec_after.delegable,
                    transition,
                    explanation: change_path(&dec_before, &dec_after),
                });
            }
        }
    }

    let entries = drop_login_mirrors(before, after, entries);
    let mut affected_principals = BTreeSet::new();
    let mut affected_resources = BTreeSet::new();
    for e in &entries {
        // Resources hidden by a partial snapshot are not counted as affected.
        if !matches!(
            e.transition,
            DiffTransition::Unchanged | DiffTransition::ScopeHidden
        ) {
            affected_principals.insert(e.principal.clone());
            affected_resources.insert(e.resource.clone());
        }
    }

    ComparisonReport {
        label_before: before.id.clone(),
        label_after: after.id.clone(),
        entries,
        affected_principals: affected_principals.into_iter().collect(),
        affected_resources: affected_resources.into_iter().collect(),
        warnings,
    }
}

/// Drops a login's entries that only repeat the change of the database user it
/// maps to (a SQL Server login reaches database objects through that user), so
/// each change is listed once. A login entry that differs from its user's, such
/// as a server-level grant, is kept.
fn drop_login_mirrors(
    before: &SecuritySnapshot,
    after: &SecuritySnapshot,
    entries: Vec<DecisionDiffEntry>,
) -> Vec<DecisionDiffEntry> {
    let mut mapped_user: BTreeMap<&NativeId, &NativeId> = BTreeMap::new();
    for m in before
        .identity_mappings
        .iter()
        .chain(&after.identity_mappings)
    {
        if m.kind == IdentityMappingKind::LoginToDatabaseUserSid {
            mapped_user.insert(&m.from_principal, &m.to_principal);
        }
    }
    if mapped_user.is_empty() {
        return entries;
    }
    let key = |e: &DecisionDiffEntry| {
        (
            e.before,
            e.after,
            e.before_row,
            e.after_row,
            e.before_delegable,
            e.after_delegable,
            e.transition,
        )
    };
    let by_user: BTreeMap<(&NativeId, &NativeId, &NativeAction), _> = entries
        .iter()
        .map(|e| ((&e.principal, &e.resource, &e.action), key(e)))
        .collect();
    let keep: Vec<bool> = entries
        .iter()
        .map(|e| {
            mapped_user
                .get(&e.principal)
                .is_none_or(|user| by_user.get(&(*user, &e.resource, &e.action)) != Some(&key(e)))
        })
        .collect();
    entries
        .into_iter()
        .zip(keep)
        .filter_map(|(e, k)| k.then_some(e))
        .collect()
}

/// The grant path behind a changed decision: the one that now applies, or the
/// one that no longer does. Outcomes and row access are separate fields on the
/// entry, so the UI can show them in the reader's language.
fn change_path(before: &Decision, after: &Decision) -> SimText {
    let path = after
        .winning_paths
        .first()
        .or_else(|| before.winning_paths.first())
        .map(|p| {
            p.chain
                .iter()
                .map(NativeId::as_str)
                .collect::<Vec<_>>()
                .join(" -> ")
        });
    match path {
        Some(path) => sim_text!(
            "services.security_simulator.scenarios.explanation.via_path",
            "via {path}",
            path = path
        ),
        None => SimText::raw(String::new()),
    }
}

/// Compares effective permissions of two principals within the same snapshot.
pub fn compare_principals(
    snapshot: &SecuritySnapshot,
    principal_a: &NativeId,
    principal_b: &NativeId,
    actions: &[NativeAction],
    session: &SessionContext,
    evaluate: impl Fn(&SecuritySnapshot, &AccessRequest) -> Decision,
) -> ComparisonReport {
    let mut entries = Vec::new();
    let mut affected_resources = BTreeSet::new();
    for res in &snapshot.resources {
        for action in actions {
            let req_a = AccessRequest::new(principal_a.clone(), res.id.clone(), action.clone())
                .with_session(session.clone());
            let req_b = AccessRequest::new(principal_b.clone(), res.id.clone(), action.clone())
                .with_session(session.clone());
            let dec_a = evaluate(snapshot, &req_a);
            let dec_b = evaluate(snapshot, &req_b);
            let transition = classify_transition(&dec_a, &dec_b);
            if transition != DiffTransition::Unchanged {
                affected_resources.insert(res.id.clone());
            }
            entries.push(DecisionDiffEntry {
                principal: principal_b.clone(),
                resource: res.id.clone(),
                action: action.clone(),
                before: dec_a.authorization,
                after: dec_b.authorization,
                before_row: dec_a.row_access,
                after_row: dec_b.row_access,
                before_delegable: dec_a.delegable,
                after_delegable: dec_b.delegable,
                transition,
                explanation: sim_text!(
                    "services.security_simulator.scenarios.explanation.principal_comparison",
                    "{principal_a}: {outcome_a} vs {principal_b}: {outcome_b}",
                    principal_a = principal_a,
                    outcome_a = dec_a.authorization.code(),
                    principal_b = principal_b,
                    outcome_b = dec_b.authorization.code()
                ),
            });
        }
    }
    ComparisonReport {
        label_before: principal_a.to_string(),
        label_after: principal_b.to_string(),
        entries,
        affected_principals: vec![principal_a.clone(), principal_b.clone()],
        affected_resources: affected_resources.into_iter().collect(),
        warnings: Vec::new(),
    }
}

fn classify_transition(before: &Decision, after: &Decision) -> DiffTransition {
    if before.authorization != after.authorization {
        return match after.authorization {
            Outcome::Allowed => DiffTransition::NewlyAllowed,
            Outcome::Denied => DiffTransition::NewlyDenied,
            Outcome::Conditional => DiffTransition::NewlyConditional,
            Outcome::Unknown | Outcome::NotApplicable | Outcome::Error => {
                DiffTransition::NewlyUnknown
            }
        };
    }
    if before.row_access != after.row_access || before.column_access != after.column_access {
        return DiffTransition::DataRestrictionChanged;
    }
    if before.delegable != after.delegable {
        return DiffTransition::DelegationChanged;
    }
    DiffTransition::Unchanged
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    High,
    Medium,
    Low,
    Advisory,
}

impl FindingSeverity {
    pub fn code(self) -> &'static str {
        match self {
            Self::High => "HIGH",
            Self::Medium => "MEDIUM",
            Self::Low => "LOW",
            Self::Advisory => "ADVISORY",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingConfidence {
    High,
    Medium,
    ContextualIntentRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RiskFinding {
    pub id: String,
    pub rule_id: String,
    pub title: SimText,
    pub severity: FindingSeverity,
    pub confidence: FindingConfidence,
    pub rationale: SimText,
    pub affected_principals: Vec<NativeId>,
    pub affected_resources: Vec<NativeId>,
    pub evidence: Vec<String>,
    pub assumptions: Vec<String>,
    pub suggested_remediation: SimText,
    pub verification_steps: Vec<String>,
    pub suppressed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingSuppression {
    pub rule_id: String,
    pub resource_id: Option<NativeId>,
    pub owner: String,
    pub reason: String,
    pub expires_at_utc: Option<String>,
}

impl FindingSuppression {
    pub fn is_active(&self, now_utc: &str) -> bool {
        self.expires_at_utc
            .as_deref()
            .is_none_or(|exp| exp >= now_utc)
    }
}

/// Evaluates evidence-driven risk findings without labeling broad access a confirmed vulnerability without policy intent.
pub fn evaluate_risk_findings(
    snapshot: &SecuritySnapshot,
    suppressions: &[FindingSuppression],
    now_utc: &str,
    snapshot_stale: bool,
) -> Vec<RiskFinding> {
    let mut findings = Vec::new();

    if snapshot.has_incomplete_discovery() {
        let incomplete_cats: Vec<String> = snapshot
            .completeness
            .iter()
            .filter(|(_, c)| !c.is_complete())
            .map(|(cat, _)| format!("{cat:?}"))
            .collect();
        findings.push(RiskFinding {
            id: format!("{}:incomplete_metadata", snapshot.id),
            rule_id: "RISK_INCOMPLETE_METADATA".to_string(),
            title: sim_text!(
                "services.security_simulator.scenarios.finding_title.incomplete_authorization_metadata_inventory",
                "Incomplete authorization metadata inventory"
            ),
            severity: FindingSeverity::Advisory,
            confidence: FindingConfidence::High,
            rationale: sim_text!(
                "services.security_simulator.scenarios.finding_rationale.one_more_catalog_views_external_identity",
                "One or more catalog views or external identity sources could not be read; an incomplete inventory cannot confirm absence of unintended grants."
            ),
            affected_principals: Vec::new(),
            affected_resources: Vec::new(),
            evidence: if incomplete_cats.is_empty() {
                snapshot.partial_errors.clone()
            } else {
                vec![format!("Incomplete categories: {}", incomplete_cats.join(", "))]
            },
            assumptions: vec!["Collector identity may lack catalog read privileges.".to_string()],
            suggested_remediation: sim_text!(
                "services.security_simulator.scenarios.finding_remediation.re_capture_snapshot_using_authorized_security",
                "Re-capture the snapshot using an authorized security reader role (for example VIEW DEFINITION / pg_read_all_stats / SELECT_CATALOG_ROLE) to inspect hidden grants."
            ),
            verification_steps: vec!["Verify every EvidenceCategory reports Complete on the Security Dashboard.".to_string()],
            suppressed: false,
        });
    }

    if snapshot_stale {
        findings.push(RiskFinding {
            id: format!("{}:stale_snapshot", snapshot.id),
            rule_id: "RISK_STALE_SNAPSHOT".to_string(),
            title: sim_text!(
                "services.security_simulator.scenarios.finding_title.security_snapshot_stale_older_recent_policy",
                "Security snapshot is stale or older than recent policy changes"
            ),
            severity: FindingSeverity::Advisory,
            confidence: FindingConfidence::High,
            rationale: sim_text!(
                "services.security_simulator.scenarios.finding_rationale.snapshot_captured_may_no_longer_reflect",
                "Snapshot was captured at {captured_at_utc} and may no longer reflect live grants, role memberships, or row policies.",
                captured_at_utc = snapshot.captured_at_utc
            ),
            affected_principals: Vec::new(),
            affected_resources: Vec::new(),
            evidence: vec![format!("captured_at_utc = {}", snapshot.captured_at_utc)],
            assumptions: Vec::new(),
            suggested_remediation: sim_text!(
                "services.security_simulator.scenarios.finding_remediation.refresh_security_snapshot_before_relying_decisions",
                "Refresh the security snapshot before relying on decisions for change reviews."
            ),
            verification_steps: vec!["Click Capture Snapshot and compare against the previous baseline.".to_string()],
            suppressed: false,
        });
    }

    // Public grants on tables, views, or sensitive resources.
    for g in &snapshot.grants {
        if g.effect == Effect::Allow
            && (g.subject.as_str().eq_ignore_ascii_case("PUBLIC")
                || snapshot
                    .principal(&g.subject)
                    .is_some_and(|p| p.kind == PrincipalKind::PublicPseudoRole))
            && let Some(res) = snapshot.resource(&g.resource)
            && matches!(
                res.kind,
                ResourceKind::Table | ResourceKind::View | ResourceKind::MaterializedView
            )
        {
            let is_sensitive = res.attributes.sensitive_classification.is_some()
                || res.display_name.to_ascii_lowercase().contains("payroll")
                || res.display_name.to_ascii_lowercase().contains("secret")
                || res.display_name.to_ascii_lowercase().contains("credential");
            findings.push(RiskFinding {
                id: format!("{}:public_grant:{}:{}", snapshot.id, g.resource, g.action),
                rule_id: "RISK_PUBLIC_GRANT".to_string(),
                title: sim_text!(
                    "services.security_simulator.scenarios.finding_title.public_holds",
                    "PUBLIC holds {action} on {res_name}",
                    action = g.action,
                    res_name = res.display_name
                ),
                severity: if is_sensitive {
                    FindingSeverity::High
                } else {
                    FindingSeverity::Medium
                },
                confidence: FindingConfidence::ContextualIntentRequired,
                rationale: sim_text!(
                    "services.security_simulator.scenarios.finding_rationale.every_authenticated_database_user_inherits_public",
                    "Every authenticated database user inherits PUBLIC grants unless explicitly denied where supported."
                ),
                affected_principals: vec![g.subject.clone()],
                affected_resources: vec![g.resource.clone()],
                evidence: vec![format!(
                    "Grant: {} -> {} on {}",
                    g.subject, g.action, g.resource
                )],
                assumptions: vec![
                    "Broad PUBLIC access may be intentional for shared lookup tables; confirm data sensitivity policy before revoking."
                        .to_string(),
                ],
                suggested_remediation: sim_text!(
                    "services.security_simulator.scenarios.finding_remediation.revoke_public_grant_explicit_role_instead",
                    "REVOKE {action} ON {res_name} FROM PUBLIC; grant to an explicit role instead.",
                    action = g.action,
                    res_name = res.display_name
                ),
                verification_steps: vec![
                    "Simulate access in What-If after revoking from PUBLIC to inspect impacted application roles."
                        .to_string(),
                ],
                suppressed: false,
            });
        }
    }

    // Delegable grants: one finding per grantee and resource, naming every
    // privilege held WITH GRANT OPTION there (an admin account holds dozens).
    let mut delegable: BTreeMap<(&NativeId, &NativeId), Vec<&NativeAction>> = BTreeMap::new();
    for g in &snapshot.grants {
        if g.effect == Effect::Allow && g.delegable {
            let actions = delegable.entry((&g.subject, &g.resource)).or_default();
            if !actions.contains(&&g.action) {
                actions.push(&g.action);
            }
        }
    }
    for ((subject, resource), actions) in delegable {
        let action = actions
            .iter()
            .map(|a| a.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        findings.push(RiskFinding {
            id: format!("{}:grant_option:{}:{}", snapshot.id, subject, resource),
            rule_id: "RISK_DELEGABLE_GRANT".to_string(),
            title: sim_text!(
                "services.security_simulator.scenarios.finding_title.delegable_grant_held",
                "Delegable grant ({action}) held by {subject}",
                action = action,
                subject = subject
            ),
            severity: FindingSeverity::Low,
            confidence: FindingConfidence::ContextualIntentRequired,
            rationale: sim_text!(
                "services.security_simulator.scenarios.finding_rationale.grant_option_allows_grantee_propagate_access",
                "WITH GRANT OPTION allows the grantee to propagate access to other identities outside central role administration."
            ),
            affected_principals: vec![subject.clone()],
            affected_resources: vec![resource.clone()],
            evidence: vec![format!(
                "{subject} holds {action} WITH GRANT OPTION on {resource}"
            )],
            assumptions: vec!["Delegation may be expected for deployment service accounts.".to_string()],
            suggested_remediation: sim_text!(
                "services.security_simulator.scenarios.finding_remediation.re_grant_without_grant_option_if",
                "Re-grant {action} ON {resource} TO {subject} without GRANT OPTION if delegation is unnecessary.",
                action = action,
                resource = resource,
                subject = subject
            ),
            verification_steps: vec![
                "Check dependent grants granted by this principal before revoking GRANT OPTION."
                    .to_string(),
            ],
            suppressed: false,
        });
    }

    // Orphaned or excessive administrative principals.
    for p in &snapshot.principals {
        if p.attributes.is_orphaned {
            findings.push(RiskFinding {
                id: format!("{}:orphaned:{}", snapshot.id, p.id),
                rule_id: "RISK_ORPHANED_USER".to_string(),
                title: sim_text!(
                    "services.security_simulator.scenarios.finding_title.orphaned_database_user",
                    "Orphaned database user '{principal}'",
                    principal = p.display_name
                ),
                severity: FindingSeverity::Low,
                confidence: FindingConfidence::High,
                rationale: sim_text!(
                    "services.security_simulator.scenarios.finding_rationale.database_user_no_matching_server_login",
                    "Database user has no matching server login SID and may retain stale object ownership or grants after a restore."
                ),
                affected_principals: vec![p.id.clone()],
                affected_resources: Vec::new(),
                evidence: vec![format!("Principal '{}' marked orphaned (SID unmatched)", p.id)],
                assumptions: Vec::new(),
                suggested_remediation: sim_text!(
                    "services.security_simulator.scenarios.finding_remediation.remap_alter_user_login_drop_unused",
                    "Remap with ALTER USER {principal} WITH LOGIN = ... or drop the unused database user after transferring owned schemas.",
                    principal = p.display_name
                ),
                verification_steps: vec!["Confirm no modules use EXECUTE AS targeting this user.".to_string()],
                suppressed: false,
            });
        }

        if (p.attributes.is_superuser || p.attributes.bypass_rls)
            && p.kind != PrincipalKind::SystemPrincipal
        {
            findings.push(RiskFinding {
                id: format!("{}:admin_bypass:{}", snapshot.id, p.id),
                rule_id: "RISK_ELEVATED_BYPASS".to_string(),
                title: sim_text!(
                    "services.security_simulator.scenarios.finding_title.principal_holds_superuser_row_policy_bypass",
                    "Principal '{principal}' holds superuser or row-policy bypass authority",
                    principal = p.display_name
                ),
                severity: FindingSeverity::Medium,
                confidence: FindingConfidence::ContextualIntentRequired,
                rationale: sim_text!(
                    "services.security_simulator.scenarios.finding_rationale.superuser_sysadmin_bypassrls_principals_bypass_row",
                    "Superuser, sysadmin, and BYPASSRLS principals bypass row-level security and object grants."
                ),
                affected_principals: vec![p.id.clone()],
                affected_resources: Vec::new(),
                evidence: vec![format!(
                    "is_superuser={}, bypass_rls={}",
                    p.attributes.is_superuser, p.attributes.bypass_rls
                )],
                assumptions: vec![
                    "Application runtime pools should not connect with superuser or BYPASSRLS accounts."
                        .to_string(),
                ],
                suggested_remediation: sim_text!(
                    "services.security_simulator.scenarios.finding_remediation.use_dedicated_least_privilege_application_role",
                    "Use a dedicated least-privilege application role without superuser or BYPASSRLS attributes."
                ),
                verification_steps: vec!["Run Policy Lab tenant scenarios under the application's actual runtime account.".to_string()],
                suppressed: false,
            });
        }

        if p.attributes.host_pattern.as_deref() == Some("%") && p.can_authenticate() {
            findings.push(RiskFinding {
                id: format!("{}:wildcard_host:{}", snapshot.id, p.id),
                rule_id: "RISK_WILDCARD_HOST".to_string(),
                title: sim_text!(
                    "services.security_simulator.scenarios.finding_title.wildcard_host_account",
                    "Wildcard host '%' on account '{principal}'",
                    principal = p.display_name
                ),
                severity: FindingSeverity::Low,
                confidence: FindingConfidence::ContextualIntentRequired,
                rationale: sim_text!(
                    "services.security_simulator.scenarios.finding_rationale.account_accepts_connections_client_ip_permitted",
                    "Account accepts connections from any client IP permitted by network controls; narrower host patterns may shadow or be shadowed by host sorting rules."
                ),
                affected_principals: vec![p.id.clone()],
                affected_resources: Vec::new(),
                evidence: vec![format!("host_pattern = '%' on {}", p.id)],
                assumptions: vec!["VPC or firewall rules may already bound client network origin.".to_string()],
                suggested_remediation: sim_text!(
                    "services.security_simulator.scenarios.finding_remediation.restrict_account_host_patterns_known_application",
                    "Restrict account host patterns to known application subnets where static CIDR ranges exist."
                ),
                verification_steps: vec!["Check MySQL/MariaDB mysql.user host-sorting precedence for overlapping usernames.".to_string()],
                suppressed: false,
            });
        }
    }

    // Tenant tables without RLS, RLS without write predicates, definer routines without search_path, masking misconceptions.
    for res in &snapshot.resources {
        if res.kind == ResourceKind::Table
            && res.attributes.is_tenant_scoped
            && !res.attributes.rls_enabled
            && !snapshot
                .policies
                .iter()
                .any(|p| p.resource == res.id && p.enabled)
        {
            findings.push(RiskFinding {
                id: format!("{}:unprotected_tenant_table:{}", snapshot.id, res.id),
                rule_id: "RISK_UNPROTECTED_TENANT_TABLE".to_string(),
                title: sim_text!(
                    "services.security_simulator.scenarios.finding_title.tenant_scoped_table_no_active_database",
                    "Tenant-scoped table '{res_name}' has no active database row policy",
                    res_name = res.display_name
                ),
                severity: FindingSeverity::Medium,
                confidence: FindingConfidence::ContextualIntentRequired,
                rationale: sim_text!(
                    "services.security_simulator.scenarios.finding_rationale.table_carries_tenant_identifier_column_but",
                    "Table carries a tenant identifier column, but no RLS or filter predicate enforces isolation in the database engine."
                ),
                affected_principals: Vec::new(),
                affected_resources: vec![res.id.clone()],
                evidence: vec![format!(
                    "tenant_column={:?}, rls_enabled=false",
                    res.attributes.tenant_column
                )],
                assumptions: vec![
                    "Isolation may be enforced solely in application code; presence or absence of a tenant column alone does not prove vulnerability."
                        .to_string(),
                ],
                suggested_remediation: sim_text!(
                    "services.security_simulator.scenarios.finding_remediation.enable_row_level_security_add_read",
                    "Enable row-level security and add read/write tenant policies on {res_name} if database-enforced tenant isolation is intended.",
                    res_name = res.display_name
                ),
                verification_steps: vec!["Test Tenant A vs Tenant B read and write cases in Policy Lab.".to_string()],
                suppressed: false,
            });
        }

        let active_pols: Vec<_> = snapshot
            .policies
            .iter()
            .filter(|p| p.resource == res.id && p.enabled)
            .collect();
        if !active_pols.is_empty() {
            let has_read = active_pols.iter().any(|p| p.using_predicate.is_some());
            let has_write = active_pols.iter().any(|p| {
                p.check_predicate.is_some()
                    || matches!(
                        p.command,
                        super::core::PolicyCommand::All
                            | super::core::PolicyCommand::Insert
                            | super::core::PolicyCommand::Update
                    ) && p.sql_server_kind.is_none()
            });
            if has_read && !has_write {
                findings.push(RiskFinding {
                    id: format!("{}:missing_write_policy:{}", snapshot.id, res.id),
                    rule_id: "RISK_MISSING_WRITE_PREDICATE".to_string(),
                    title: sim_text!(
                        "services.security_simulator.scenarios.finding_title.row_policy_filters_reads_without_covering",
                        "Row policy on '{res_name}' filters reads without covering writes",
                        res_name = res.display_name
                    ),
                    severity: FindingSeverity::Medium,
                    confidence: FindingConfidence::High,
                    rationale: sim_text!(
                        "services.security_simulator.scenarios.finding_rationale.read_predicates_select_filter_hide_cross",
                        "Read predicates (SELECT / FILTER) hide cross-tenant rows during SELECT but do not prevent INSERT or UPDATE into another tenant's partition without WITH CHECK or BLOCK predicates."
                    ),
                    affected_principals: Vec::new(),
                    affected_resources: vec![res.id.clone()],
                    evidence: active_pols.iter().map(|p| format!("Policy '{}': command={:?}", p.name, p.command)).collect(),
                    assumptions: vec!["Relevant when non-admin identities also hold INSERT, UPDATE, or DELETE on this table.".to_string()],
                    suggested_remediation: sim_text!(
                        "services.security_simulator.scenarios.finding_remediation.add_check_postgresql_after_insert_before",
                        "Add WITH CHECK (PostgreSQL) or AFTER INSERT / BEFORE UPDATE BLOCK predicates (SQL Server) on {res_name}.",
                        res_name = res.display_name
                    ),
                    verification_steps: vec!["Run Policy Lab with a synthetic_proposed_row belonging to Tenant B.".to_string()],
                    suppressed: false,
                });
            }
        }

        if matches!(res.kind, ResourceKind::Procedure | ResourceKind::Function)
            && matches!(
                res.attributes.security_mode,
                Some(ExecutionSecurityMode::Definer { .. })
            )
            && res.attributes.pinned_search_path.is_none()
            && snapshot.category_complete(EvidenceCategory::RoutinesAndViews)
        {
            findings.push(RiskFinding {
                id: format!("{}:definer_search_path:{}", snapshot.id, res.id),
                rule_id: "RISK_DEFINER_SEARCH_PATH".to_string(),
                title: sim_text!(
                    "services.security_simulator.scenarios.finding_title.definer_routine_no_pinned_search_path",
                    "Definer routine '{res_name}' has no pinned search_path or schema resolution",
                    res_name = res.display_name
                ),
                severity: FindingSeverity::Medium,
                confidence: FindingConfidence::High,
                rationale: sim_text!(
                    "services.security_simulator.scenarios.finding_rationale.routines_executing_definer_privileges_can_resolve",
                    "Routines executing with definer privileges can resolve unqualified object or operator calls through a caller-controlled search path."
                ),
                affected_principals: match &res.attributes.security_mode {
                    Some(ExecutionSecurityMode::Definer { run_as, .. }) => vec![run_as.clone()],
                    _ => Vec::new(),
                },
                affected_resources: vec![res.id.clone()],
                evidence: vec![format!("security_mode=Definer, pinned_search_path=None on {}", res.id)],
                assumptions: Vec::new(),
                suggested_remediation: sim_text!(
                    "services.security_simulator.scenarios.finding_remediation.pin_search_path_example_set_search",
                    "Pin search_path on {res_name} (for example SET search_path = pg_catalog, trusted_schema) and schema-qualify all references.",
                    res_name = res.display_name
                ),
                verification_steps: vec!["Inspect routine dependencies in Query Inspector.".to_string()],
                suppressed: false,
            });
        }
    }

    for mask in &snapshot.masks {
        if mask.kind == super::core::MaskKind::DynamicDataMask {
            findings.push(RiskFinding {
                id: format!("{}:mask_not_encryption:{}:{}", snapshot.id, mask.resource, mask.column),
                rule_id: "RISK_MASKING_BOUNDARY".to_string(),
                title: sim_text!(
                    "services.security_simulator.scenarios.finding_title.dynamic_mask_presentation_masking_not_hard",
                    "Dynamic mask on {resource}.{column} is presentation masking, not a hard access boundary",
                    resource = mask.resource,
                    column = mask.column
                ),
                severity: FindingSeverity::Advisory,
                confidence: FindingConfidence::High,
                rationale: sim_text!(
                    "services.security_simulator.scenarios.finding_rationale.dynamic_data_masking_obfuscates_result_output",
                    "Dynamic data masking obfuscates result output for callers without UNMASK, but callers with WHERE/JOIN access on the base column can still infer values via brute-force predicates."
                ),
                affected_principals: mask.unmask_roles.clone(),
                affected_resources: vec![mask.resource.clone()],
                evidence: vec![format!("Mask expression '{}' on {}.{}", mask.mask_expression, mask.resource, mask.column)],
                assumptions: Vec::new(),
                suggested_remediation: sim_text!(
                    "services.security_simulator.scenarios.finding_remediation.combine_masking_column_level_revoke_select",
                    "Combine masking with column-level REVOKE SELECT or restricted projections when callers can run ad-hoc queries."
                ),
                verification_steps: vec!["Check column-level SELECT permissions in Permissions Matrix.".to_string()],
                suppressed: false,
            });
        }
    }

    for finding in &mut findings {
        finding.suppressed = suppressions.iter().any(|sup| {
            sup.is_active(now_utc)
                && sup.rule_id == finding.rule_id
                && sup
                    .resource_id
                    .as_ref()
                    .is_none_or(|rid| finding.affected_resources.contains(rid))
        });
    }

    findings
}

impl super::core::Principal {
    pub fn can_authenticate(&self) -> bool {
        !self.attributes.is_disabled && self.attributes.can_login
    }
}

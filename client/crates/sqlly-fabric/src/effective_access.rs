//! Effective permissions simulator ("What can Alice access?") for Microsoft Fabric.
//!
//! Merges four Fabric permission layers into one effective-access matrix per
//! principal (user, group, or service principal), including transitive group
//! memberships with provenance:
//!
//! 1. Workspace roles (`Admin`, `Member`, `Contributor`, `Viewer`)
//! 2. Item shares (`Read`, `ReadData`, `Write`, `Reshare`, `Execute`)
//! 3. SQL Analytics Endpoint `GRANT` / `DENY` rules
//! 4. OneLake Data Access Roles (lakehouse folder/table path rules)
//!
//! Enforces Microsoft Fabric security semantics:
//! - Workspace `Admin`, `Member`, and `Contributor` bypass OneLake Data Access
//!   Roles and receive full Read/Write on workspace items, emitting an explicit
//!   [`BypassNote`].
//! - Workspace `Viewer` receives Read on items and is restricted by OneLake
//!   Data Access Roles and SQL Endpoint `GRANT` / `DENY` rules.
//! - Explicit SQL `DENY` overrides `GRANT` for Viewers and non-elevated
//!   principals.
//! - Group memberships propagate permissions with provenance strings such as
//!   `via group "Analytics-Engineers"`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::access::{
    AccessReport, AdminShares, ItemMember, Principal, PrincipalType, WorkspaceRole,
};
use crate::export::{csv_field, csv_notice, md_cell};
use crate::governance::security::reads_items;

/// Workspace-level role assignment input for the simulator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRoleGrant {
    pub workspace: String,
    pub principal_id: String,
    pub role: WorkspaceRole,
}

/// Fabric item share permission verbs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ItemSharePermission {
    Read,
    ReadData,
    Write,
    Reshare,
    Execute,
}

impl ItemSharePermission {
    /// Parse a Fabric REST permission verb (case-insensitive).
    pub fn from_api(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read" => Some(Self::Read),
            "readdata" | "read_data" | "readall" | "read_all" => Some(Self::ReadData),
            "write" => Some(Self::Write),
            "reshare" => Some(Self::Reshare),
            "execute" => Some(Self::Execute),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "Read",
            Self::ReadData => "ReadData",
            Self::Write => "Write",
            Self::Reshare => "Reshare",
            Self::Execute => "Execute",
        }
    }
}

/// Item-level share grant input for the simulator.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemShareGrant {
    pub workspace: String,
    pub item_name: String,
    pub item_type: Option<String>,
    pub principal_id: String,
    pub permissions: Vec<ItemSharePermission>,
}

/// Effect of a SQL Analytics Endpoint permission rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SqlEffect {
    Grant,
    Deny,
}

impl SqlEffect {
    pub fn label(self) -> &'static str {
        match self {
            Self::Grant => "GRANT",
            Self::Deny => "DENY",
        }
    }
}

/// SQL Analytics Endpoint `GRANT` or `DENY` rule.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SqlPermission {
    /// Principal ID, display name, or UPN targeted by the SQL rule.
    pub principal: String,
    /// Schema-qualified table, view, or endpoint object (e.g. `dbo.fact_sales`).
    pub object: String,
    /// SQL permission verb (e.g. `SELECT`, `EXECUTE`, `VIEW DEFINITION`).
    pub permission: String,
    pub effect: SqlEffect,
}

/// OneLake Data Access Role definition on a lakehouse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OneLakeRole {
    /// Workspace of the lakehouse, named as in [`WorkspaceRoleGrant`]: a
    /// workspace role reaches only its own workspace's lakehouses.
    #[serde(default)]
    pub workspace: String,
    pub lakehouse: String,
    pub role_name: String,
    /// Principal IDs (users, groups, or service principals) assigned to this role.
    pub members: Vec<String>,
    /// OneLake paths covered by the role (e.g. `/Tables/sales_public`).
    pub paths: Vec<String>,
    /// Effective OneLake action (e.g. `Read`, `ReadWrite`).
    pub permission: String,
}

/// A OneLake role whose members come from item permissions that were not
/// read in full, so people may be missing from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnmatchedRole {
    pub workspace: String,
    pub lakehouse: String,
    pub role_name: String,
}

impl UnmatchedRole {
    pub fn label(&self) -> String {
        format!(
            "{} / {} / {}",
            self.workspace, self.lakehouse, self.role_name
        )
    }
}

/// The principals a role takes from an item's permissions, and whether that
/// is all of them.
fn members_from_item(report: &AccessReport, rule: &ItemMember) -> (Vec<String>, bool) {
    // A rule that names no permission cannot be followed.
    if rule.item_access.is_empty() {
        return (Vec::new(), false);
    }
    let AdminShares::Read { items, .. } = &report.shares else {
        return (Vec::new(), false);
    };
    let Some(source) = items.iter().find(|i| {
        format!("{}/{}", i.item.workspace_id, i.item.item_id)
            .eq_ignore_ascii_case(&rule.source_path)
    }) else {
        return (Vec::new(), false);
    };
    let Some(shares) = source.shares.ready() else {
        return (Vec::new(), false);
    };
    let mut held: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for s in shares {
        held.entry(s.principal.id.as_str()).or_default().extend(
            s.permissions
                .iter()
                .chain(&s.additional_permissions)
                .map(String::as_str),
        );
    }
    let roles = report
        .workspaces
        .iter()
        .filter(|w| w.workspace_id == source.item.workspace_id)
        .filter_map(|w| w.roles.ready())
        .flatten();
    for a in roles.filter(|a| reads_items(&a.role)) {
        held.entry(a.principal.id.as_str())
            .or_default()
            .push("Read");
    }
    let members = held
        .into_iter()
        .filter(|(_, have)| {
            rule.item_access
                .iter()
                .all(|need| have.iter().any(|h| h.eq_ignore_ascii_case(need)))
        })
        .map(|(id, _)| id.to_string())
        .collect();
    (members, source.shares.is_whole())
}

/// Complete four-layer input to [`simulate_effective_access`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveAccessInput {
    pub principals: Vec<Principal>,
    /// Map from `principal_id` to direct `group_id`s it belongs to.
    pub group_memberships: BTreeMap<String, Vec<String>>,
    pub workspace_roles: Vec<WorkspaceRoleGrant>,
    pub item_shares: Vec<ItemShareGrant>,
    pub sql_permissions: Vec<SqlPermission>,
    pub onelake_roles: Vec<OneLakeRole>,
    #[serde(default)]
    pub unmatched_roles: Vec<UnmatchedRole>,
}

impl EffectiveAccessInput {
    /// Build simulator input from a fetched [`AccessReport`] plus optional
    /// group memberships and SQL Analytics Endpoint rules.
    pub fn from_access_report(
        report: &AccessReport,
        group_memberships: BTreeMap<String, Vec<String>>,
        sql_permissions: Vec<SqlPermission>,
    ) -> Self {
        let mut principals_by_id: BTreeMap<String, Principal> = BTreeMap::new();
        let mut workspace_roles = Vec::new();
        let mut item_shares = Vec::new();
        let mut onelake_roles = Vec::new();
        let mut unmatched_roles = Vec::new();

        let ws_names: BTreeMap<&str, &str> = report
            .workspaces
            .iter()
            .map(|w| (w.workspace_id.as_str(), w.workspace_name.as_str()))
            .collect();

        for ws in &report.workspaces {
            if let Some(assignments) = ws.roles.ready() {
                for ra in assignments {
                    principals_by_id
                        .entry(ra.principal.id.clone())
                        .or_insert_with(|| ra.principal.clone());
                    workspace_roles.push(WorkspaceRoleGrant {
                        workspace: ws.workspace_name.clone(),
                        principal_id: ra.principal.id.clone(),
                        role: ra.role.clone(),
                    });
                }
            }
        }

        if let AdminShares::Read { items, .. } = &report.shares {
            for item in items {
                let ws_label = ws_names
                    .get(item.item.workspace_id.as_str())
                    .copied()
                    .unwrap_or(item.item.workspace_id.as_str())
                    .to_string();
                if let Some(shares) = item.shares.ready() {
                    for s in shares {
                        principals_by_id
                            .entry(s.principal.id.clone())
                            .or_insert_with(|| s.principal.clone());
                        let perms: Vec<ItemSharePermission> = s
                            .permissions
                            .iter()
                            .chain(s.additional_permissions.iter())
                            .filter_map(|p| ItemSharePermission::from_api(p))
                            .collect();
                        if !perms.is_empty() {
                            item_shares.push(ItemShareGrant {
                                workspace: ws_label.clone(),
                                item_name: item.item_name.clone(),
                                item_type: Some(item.item_type.api_name().to_string()),
                                principal_id: s.principal.id.clone(),
                                permissions: perms,
                            });
                        }
                    }
                }
            }
        }

        for lh in &report.onelake {
            let workspace = ws_names
                .get(lh.item.workspace_id.as_str())
                .copied()
                .unwrap_or(lh.item.workspace_id.as_str());
            if let Some(roles) = lh.roles.ready() {
                for role in roles {
                    let permission = if role.actions.is_empty() {
                        "Read".to_string()
                    } else {
                        role.actions.join(", ")
                    };
                    let mut members = role.entra_members.clone();
                    let mut all_matched = true;
                    for rule in &role.item_members {
                        let (found, whole) = members_from_item(report, rule);
                        all_matched &= whole;
                        for id in found {
                            if !members.iter().any(|m| m.eq_ignore_ascii_case(&id)) {
                                members.push(id);
                            }
                        }
                    }
                    if !all_matched {
                        unmatched_roles.push(UnmatchedRole {
                            workspace: workspace.to_string(),
                            lakehouse: lh.item_name.clone(),
                            role_name: role.name.clone(),
                        });
                    }
                    onelake_roles.push(OneLakeRole {
                        workspace: workspace.to_string(),
                        lakehouse: lh.item_name.clone(),
                        role_name: role.name.clone(),
                        members,
                        paths: role.paths.clone(),
                        permission,
                    });
                }
            }
        }

        Self {
            principals: principals_by_id.into_values().collect(),
            group_memberships,
            workspace_roles,
            item_shares,
            sql_permissions,
            onelake_roles,
            unmatched_roles,
        }
    }
}

/// Resolved group membership attached to a principal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMembershipRef {
    pub group_id: String,
    pub display_name: String,
}

/// Explicit explanation when a workspace role bypasses OneLake Data Access Roles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BypassNote {
    pub workspace: String,
    pub principal_id: String,
    pub role: WorkspaceRole,
    pub provenance: String,
    pub reason: String,
}

/// Effective workspace-level access for one principal in one workspace.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveWorkspaceAccess {
    pub workspace: String,
    pub effective_role: WorkspaceRole,
    pub can_read_items: bool,
    pub can_write_items: bool,
    pub bypasses_onelake_roles: bool,
    pub provenance: Vec<String>,
}

/// Effective item-level share access for one principal on one item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveItemAccess {
    pub workspace: String,
    pub item_name: String,
    pub item_type: Option<String>,
    pub permissions: Vec<ItemSharePermission>,
    pub provenance: Vec<String>,
}

/// Resolved outcome for a SQL Analytics Endpoint permission rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SqlAccessOutcome {
    Granted,
    Denied,
}

impl SqlAccessOutcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Granted => "Granted",
            Self::Denied => "Denied",
        }
    }
}

/// Effective SQL Analytics Endpoint access on one `(object, permission)` pair.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveSqlAccess {
    pub object: String,
    pub permission: String,
    pub outcome: SqlAccessOutcome,
    /// Provenance of any `GRANT` rules overridden by an explicit `DENY`.
    pub overridden_grants: Vec<String>,
    pub provenance: Vec<String>,
}

/// Effective OneLake Data Access entry for one principal on one lakehouse.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveOneLakeAccess {
    #[serde(default)]
    pub workspace: String,
    pub lakehouse: String,
    pub role_name: String,
    pub paths: Vec<String>,
    pub permission: String,
    /// `true` when access is granted by workspace-role bypass rather than a
    /// matching OneLake Data Access Role.
    pub bypassed: bool,
    pub provenance: Vec<String>,
}

/// Full effective access profile for a single principal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrincipalEffectiveAccess {
    pub principal: Principal,
    pub effective_groups: Vec<GroupMembershipRef>,
    pub workspace_access: Vec<EffectiveWorkspaceAccess>,
    pub item_access: Vec<EffectiveItemAccess>,
    pub sql_access: Vec<EffectiveSqlAccess>,
    pub onelake_access: Vec<EffectiveOneLakeAccess>,
    pub bypass_notes: Vec<BypassNote>,
}

/// Effective permissions matrix across all matching principals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveAccessMatrix {
    pub principal_filter: Option<String>,
    pub principals: Vec<PrincipalEffectiveAccess>,
    pub total_principals_evaluated: usize,
    pub total_bypass_notes: usize,
    pub total_sql_denies: usize,
    /// Roles that may have more members than shown, whatever the filter.
    #[serde(default)]
    pub unmatched_roles: Vec<UnmatchedRole>,
}

impl EffectiveAccessMatrix {
    /// English, for the exports.
    fn unmatched_note(&self) -> Option<String> {
        if self.unmatched_roles.is_empty() {
            return None;
        }
        let names: Vec<String> = self
            .unmatched_roles
            .iter()
            .map(UnmatchedRole::label)
            .collect();
        Some(format!(
            "These OneLake roles take members from item permissions that were not read in full, so people may be missing: {}",
            names.join("; ")
        ))
    }
}

/// Simulate effective permissions across all four Fabric permission layers.
///
/// When `principal_filter` is `Some(needle)` (non-empty), only principals whose
/// `id`, `display_name`, `user_principal_name`, or `app_id` contains `needle`
/// (case-insensitive) are included in the returned matrix.
pub fn simulate_effective_access(
    input: &EffectiveAccessInput,
    principal_filter: Option<&str>,
) -> EffectiveAccessMatrix {
    let mut principal_index: BTreeMap<String, Principal> = BTreeMap::new();
    for p in &input.principals {
        principal_index
            .entry(p.id.clone())
            .or_insert_with(|| p.clone());
    }

    // Ensure any principal referenced only in grants/memberships/roles still appears.
    for ws in &input.workspace_roles {
        ensure_principal(&mut principal_index, &ws.principal_id, PrincipalType::User);
    }
    for share in &input.item_shares {
        ensure_principal(
            &mut principal_index,
            &share.principal_id,
            PrincipalType::User,
        );
    }
    for (member, groups) in &input.group_memberships {
        ensure_principal(&mut principal_index, member, PrincipalType::User);
        for g in groups {
            ensure_principal(&mut principal_index, g, PrincipalType::Group);
        }
    }
    for role in &input.onelake_roles {
        for member in &role.members {
            ensure_principal(&mut principal_index, member, PrincipalType::User);
        }
    }

    let filter_norm = principal_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    let mut principals_list: Vec<&Principal> = principal_index.values().collect();
    principals_list.sort_by(|a, b| {
        principal_label(a)
            .to_ascii_lowercase()
            .cmp(&principal_label(b).to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });

    let all_lakehouses: BTreeSet<(&str, &str)> = input
        .onelake_roles
        .iter()
        .map(|r| (r.workspace.as_str(), r.lakehouse.as_str()))
        .collect();

    let mut evaluated = Vec::new();
    for principal in principals_list {
        if let Some(needle) = &filter_norm
            && !principal_matches(principal, needle)
        {
            continue;
        }
        evaluated.push(evaluate_principal(
            principal,
            input,
            &principal_index,
            &all_lakehouses,
        ));
    }

    let total_principals_evaluated = evaluated.len();
    let total_bypass_notes = evaluated.iter().map(|p| p.bypass_notes.len()).sum();
    let total_sql_denies = evaluated
        .iter()
        .flat_map(|p| &p.sql_access)
        .filter(|s| s.outcome == SqlAccessOutcome::Denied)
        .count();

    EffectiveAccessMatrix {
        principal_filter: principal_filter
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        principals: evaluated,
        total_principals_evaluated,
        total_bypass_notes,
        total_sql_denies,
        unmatched_roles: input.unmatched_roles.clone(),
    }
}

fn ensure_principal(
    index: &mut BTreeMap<String, Principal>,
    id: &str,
    default_type: PrincipalType,
) {
    index.entry(id.to_string()).or_insert_with(|| Principal {
        id: id.to_string(),
        display_name: Some(id.to_string()),
        principal_type: default_type,
        user_principal_name: None,
        app_id: None,
        group_type: None,
    });
}

fn principal_label(p: &Principal) -> &str {
    p.display_name
        .as_deref()
        .or(p.user_principal_name.as_deref())
        .unwrap_or(p.id.as_str())
}

fn principal_matches(p: &Principal, needle_lower: &str) -> bool {
    [
        p.display_name.as_deref(),
        Some(p.id.as_str()),
        p.user_principal_name.as_deref(),
        p.app_id.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|s| s.to_ascii_lowercase().contains(needle_lower))
}

/// Expand direct and transitive group memberships with cycle protection.
fn expand_groups(
    principal_id: &str,
    memberships: &BTreeMap<String, Vec<String>>,
    principal_index: &BTreeMap<String, Principal>,
) -> Vec<GroupMembershipRef> {
    let mut visited = BTreeSet::new();
    visited.insert(principal_id.to_string());
    let mut queue = VecDeque::new();
    if let Some(direct) = memberships.get(principal_id) {
        for g in direct {
            if visited.insert(g.clone()) {
                queue.push_back(g.clone());
            }
        }
    }
    let mut groups = Vec::new();
    while let Some(gid) = queue.pop_front() {
        let display_name = principal_index
            .get(&gid)
            .map(|p| principal_label(p).to_string())
            .unwrap_or_else(|| gid.clone());
        groups.push(GroupMembershipRef {
            group_id: gid.clone(),
            display_name,
        });
        if let Some(parents) = memberships.get(&gid) {
            for parent in parents {
                if visited.insert(parent.clone()) {
                    queue.push_back(parent.clone());
                }
            }
        }
    }
    groups.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
            .then_with(|| a.group_id.cmp(&b.group_id))
    });
    groups
}

/// Build the set of identity keys that match a principal directly or via group,
/// mapped to their provenance label (`"direct"` or `via group "<name>"`).
fn identity_provenance(
    principal: &Principal,
    groups: &[GroupMembershipRef],
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    out.push((principal.id.to_ascii_lowercase(), "direct".to_string()));
    if let Some(name) = &principal.display_name {
        let lower = name.to_ascii_lowercase();
        if !out.iter().any(|(k, _)| k == &lower) {
            out.push((lower, "direct".to_string()));
        }
    }
    if let Some(upn) = &principal.user_principal_name {
        let lower = upn.to_ascii_lowercase();
        if !out.iter().any(|(k, _)| k == &lower) {
            out.push((lower, "direct".to_string()));
        }
    }
    for g in groups {
        let prov = format!("via group \"{}\"", g.display_name);
        let gid_lower = g.group_id.to_ascii_lowercase();
        if !out.iter().any(|(k, _)| k == &gid_lower) {
            out.push((gid_lower, prov.clone()));
        }
        let name_lower = g.display_name.to_ascii_lowercase();
        if !out.iter().any(|(k, _)| k == &name_lower) {
            out.push((name_lower, prov));
        }
    }
    out
}

fn match_provenance(target: &str, identities: &[(String, String)]) -> Option<String> {
    let needle = target.trim().to_ascii_lowercase();
    identities
        .iter()
        .find(|(k, _)| *k == needle)
        .map(|(_, prov)| prov.clone())
}

fn evaluate_principal(
    principal: &Principal,
    input: &EffectiveAccessInput,
    principal_index: &BTreeMap<String, Principal>,
    all_lakehouses: &BTreeSet<(&str, &str)>,
) -> PrincipalEffectiveAccess {
    let effective_groups = expand_groups(&principal.id, &input.group_memberships, principal_index);
    let identities = identity_provenance(principal, &effective_groups);

    // 1. Workspace roles: take highest privilege role per workspace.
    let mut ws_roles_map: BTreeMap<String, (WorkspaceRole, BTreeSet<String>)> = BTreeMap::new();
    for grant in &input.workspace_roles {
        if let Some(prov) = match_provenance(&grant.principal_id, &identities) {
            let entry = ws_roles_map
                .entry(grant.workspace.clone())
                .or_insert_with(|| (grant.role.clone(), BTreeSet::new()));
            if grant.role > entry.0 {
                entry.0 = grant.role.clone();
            }
            entry
                .1
                .insert(format!("{} ({})", grant.role.api_name(), prov));
        }
    }

    let mut workspace_access = Vec::new();
    let mut bypass_notes = Vec::new();

    for (workspace, (effective_role, prov_set)) in ws_roles_map {
        let bypasses = effective_role.bypasses_onelake_roles();
        let can_read_items = matches!(
            effective_role,
            WorkspaceRole::Viewer
                | WorkspaceRole::Contributor
                | WorkspaceRole::Member
                | WorkspaceRole::Admin
        );
        let can_write_items = bypasses;
        let provenance: Vec<String> = prov_set.into_iter().collect();

        if bypasses {
            let prov_summary = provenance.join("; ");
            bypass_notes.push(BypassNote {
                workspace: workspace.clone(),
                principal_id: principal.id.clone(),
                role: effective_role.clone(),
                provenance: prov_summary.clone(),
                reason: format!(
                    "Workspace {} role ({}) automatically bypasses OneLake Data Access Roles and grants full Read/Write on items in \"{}\".",
                    effective_role.api_name(),
                    prov_summary,
                    workspace
                ),
            });
        }

        workspace_access.push(EffectiveWorkspaceAccess {
            workspace,
            effective_role,
            can_read_items,
            can_write_items,
            bypasses_onelake_roles: bypasses,
            provenance,
        });
    }

    // 2. Item shares: union permissions per (workspace, item_name).
    #[derive(Default)]
    struct ItemAcc {
        item_type: Option<String>,
        permissions: BTreeSet<ItemSharePermission>,
        provenance: BTreeSet<String>,
    }
    let mut item_map: BTreeMap<(String, String), ItemAcc> = BTreeMap::new();
    for share in &input.item_shares {
        if let Some(prov) = match_provenance(&share.principal_id, &identities) {
            let entry = item_map
                .entry((share.workspace.clone(), share.item_name.clone()))
                .or_default();
            if entry.item_type.is_none() && share.item_type.is_some() {
                entry.item_type = share.item_type.clone();
            }
            for perm in &share.permissions {
                entry.permissions.insert(*perm);
                entry
                    .provenance
                    .insert(format!("{} ({})", perm.label(), prov));
            }
        }
    }
    let item_access: Vec<EffectiveItemAccess> = item_map
        .into_iter()
        .map(|((workspace, item_name), acc)| EffectiveItemAccess {
            workspace,
            item_name,
            item_type: acc.item_type,
            permissions: acc.permissions.into_iter().collect(),
            provenance: acc.provenance.into_iter().collect(),
        })
        .collect();

    // 3. SQL Endpoint GRANT / DENY rules: explicit DENY overrides GRANT.
    let mut sql_map: BTreeMap<(String, String), (Vec<String>, Vec<String>)> = BTreeMap::new();
    for rule in &input.sql_permissions {
        if let Some(prov) = match_provenance(&rule.principal, &identities) {
            let key = (rule.object.clone(), rule.permission.to_ascii_uppercase());
            let entry = sql_map.entry(key).or_default();
            let desc = format!("{} ({})", rule.effect.label(), prov);
            match rule.effect {
                SqlEffect::Grant => {
                    if !entry.0.contains(&desc) {
                        entry.0.push(desc);
                    }
                }
                SqlEffect::Deny => {
                    if !entry.1.contains(&desc) {
                        entry.1.push(desc);
                    }
                }
            }
        }
    }
    let sql_access: Vec<EffectiveSqlAccess> = sql_map
        .into_iter()
        .map(|((object, permission), (grants, denies))| {
            if !denies.is_empty() {
                EffectiveSqlAccess {
                    object,
                    permission,
                    outcome: SqlAccessOutcome::Denied,
                    overridden_grants: grants,
                    provenance: denies,
                }
            } else {
                EffectiveSqlAccess {
                    object,
                    permission,
                    outcome: SqlAccessOutcome::Granted,
                    overridden_grants: Vec::new(),
                    provenance: grants,
                }
            }
        })
        .collect();

    // 4. OneLake Data Access Roles.
    let mut onelake_access = Vec::new();
    // An elevated role skips them, but only for its own workspace.
    for note in &bypass_notes {
        let provenance = vec![format!(
            "{} on {} ({})",
            note.role.api_name(),
            note.workspace,
            note.provenance
        )];
        let mut lakehouses: Vec<String> = all_lakehouses
            .iter()
            .filter(|(workspace, _)| *workspace == note.workspace)
            .map(|(_, lakehouse)| (*lakehouse).to_string())
            .collect();
        if lakehouses.is_empty() {
            lakehouses.push("* (all workspace lakehouses)".to_string());
        }
        for lakehouse in lakehouses {
            onelake_access.push(EffectiveOneLakeAccess {
                workspace: note.workspace.clone(),
                lakehouse,
                role_name: "Workspace Role Bypass".to_string(),
                paths: vec!["/*".to_string()],
                permission: "ReadWrite".to_string(),
                bypassed: true,
                provenance: provenance.clone(),
            });
        }
    }
    // Everywhere else only the roles the principal is a member of count.
    for role in &input.onelake_roles {
        if bypass_notes.iter().any(|n| n.workspace == role.workspace) {
            continue;
        }
        let matched: BTreeSet<String> = role
            .members
            .iter()
            .filter_map(|member| match_provenance(member, &identities))
            .collect();
        if !matched.is_empty() {
            onelake_access.push(EffectiveOneLakeAccess {
                workspace: role.workspace.clone(),
                lakehouse: role.lakehouse.clone(),
                role_name: role.role_name.clone(),
                paths: role.paths.clone(),
                permission: role.permission.clone(),
                bypassed: false,
                provenance: matched.into_iter().collect(),
            });
        }
    }

    PrincipalEffectiveAccess {
        principal: principal.clone(),
        effective_groups,
        workspace_access,
        item_access,
        sql_access,
        onelake_access,
        bypass_notes,
    }
}

/// Export the effective access matrix as pretty-printed JSON.
pub fn effective_access_to_json(
    matrix: &EffectiveAccessMatrix,
) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(matrix)
}

/// Export the effective access matrix as a Markdown report.
pub fn effective_access_to_markdown(matrix: &EffectiveAccessMatrix) -> String {
    let mut out = String::from("# Fabric Effective Permissions Matrix\n\n");
    if let Some(filter) = &matrix.principal_filter {
        out.push_str(&format!("Filter: `{}`\n\n", filter));
    }
    out.push_str(&format!(
        "Evaluated **{}** principals — **{}** OneLake role bypasses, **{}** explicit SQL denies.\n\n",
        matrix.total_principals_evaluated, matrix.total_bypass_notes, matrix.total_sql_denies
    ));

    if let Some(note) = matrix.unmatched_note() {
        out.push_str(&format!("{}\n\n", md_cell(&note)));
    }

    if matrix.principals.is_empty() {
        out.push_str("No matching principals found.\n");
        return out;
    }

    for entry in &matrix.principals {
        let name = principal_label(&entry.principal);
        out.push_str(&format!(
            "## {} ({})\n\n",
            name,
            entry.principal.principal_type.api_name()
        ));
        if !entry.effective_groups.is_empty() {
            let groups: Vec<&str> = entry
                .effective_groups
                .iter()
                .map(|g| g.display_name.as_str())
                .collect();
            out.push_str(&format!("**Groups:** {}\n\n", groups.join(", ")));
        }

        if !entry.bypass_notes.is_empty() {
            out.push_str("**Bypass Notes:**\n");
            for note in &entry.bypass_notes {
                out.push_str(&format!("- {}\n", note.reason));
            }
            out.push('\n');
        }

        if !entry.workspace_access.is_empty() {
            out.push_str("| Workspace | Effective Role | Read | Write | Bypasses OneLake | Provenance |\n|---|---|---|---|---|---|\n");
            for ws in &entry.workspace_access {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} |\n",
                    md_cell(&ws.workspace),
                    md_cell(ws.effective_role.api_name()),
                    if ws.can_read_items { "Yes" } else { "No" },
                    if ws.can_write_items { "Yes" } else { "No" },
                    if ws.bypasses_onelake_roles {
                        "Yes"
                    } else {
                        "No"
                    },
                    md_cell(&ws.provenance.join("; ")),
                ));
            }
            out.push('\n');
        }

        if !entry.item_access.is_empty() {
            out.push_str("| Workspace | Item | Type | Share Permissions | Provenance |\n|---|---|---|---|---|\n");
            for item in &entry.item_access {
                let perms: Vec<&str> = item.permissions.iter().map(|p| p.label()).collect();
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} |\n",
                    md_cell(&item.workspace),
                    md_cell(&item.item_name),
                    md_cell(item.item_type.as_deref().unwrap_or("")),
                    md_cell(&perms.join(", ")),
                    md_cell(&item.provenance.join("; ")),
                ));
            }
            out.push('\n');
        }

        if !entry.sql_access.is_empty() {
            out.push_str("| SQL Object | Permission | Outcome | Provenance | Overridden Grants |\n|---|---|---|---|---|\n");
            for sql in &entry.sql_access {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} |\n",
                    md_cell(&sql.object),
                    md_cell(&sql.permission),
                    md_cell(sql.outcome.label()),
                    md_cell(&sql.provenance.join("; ")),
                    md_cell(&sql.overridden_grants.join("; ")),
                ));
            }
            out.push('\n');
        }

        if !entry.onelake_access.is_empty() {
            out.push_str("| Lakehouse | OneLake Role | Paths | Permission | Bypassed | Provenance |\n|---|---|---|---|---|---|\n");
            for ol in &entry.onelake_access {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} |\n",
                    md_cell(&ol.lakehouse),
                    md_cell(&ol.role_name),
                    md_cell(&ol.paths.join(", ")),
                    md_cell(&ol.permission),
                    if ol.bypassed { "Yes" } else { "No" },
                    md_cell(&ol.provenance.join("; ")),
                ));
            }
            out.push('\n');
        }
    }

    out
}

/// Export the effective access matrix as flat CSV rows (one row per effective permission).
pub fn effective_access_to_csv(matrix: &EffectiveAccessMatrix) -> String {
    let mut out = matrix
        .unmatched_note()
        .map(|note| csv_notice(&note))
        .unwrap_or_default();
    out.push_str(
        "principal_id,principal_name,principal_type,layer,scope,target,permission,outcome,bypassed,provenance\n",
    );
    for entry in &matrix.principals {
        let pid = &entry.principal.id;
        let pname = principal_label(&entry.principal);
        let ptype = entry.principal.principal_type.api_name();

        for ws in &entry.workspace_access {
            let cells = [
                csv_field(pid),
                csv_field(pname),
                csv_field(ptype),
                csv_field("WorkspaceRole"),
                csv_field(&ws.workspace),
                csv_field(&ws.workspace),
                csv_field(ws.effective_role.api_name()),
                csv_field("Granted"),
                csv_field(if ws.bypasses_onelake_roles {
                    "true"
                } else {
                    "false"
                }),
                csv_field(&ws.provenance.join("; ")),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        }

        for item in &entry.item_access {
            let perms: Vec<&str> = item.permissions.iter().map(|p| p.label()).collect();
            let cells = [
                csv_field(pid),
                csv_field(pname),
                csv_field(ptype),
                csv_field("ItemShare"),
                csv_field(&item.workspace),
                csv_field(&item.item_name),
                csv_field(&perms.join(", ")),
                csv_field("Granted"),
                csv_field("false"),
                csv_field(&item.provenance.join("; ")),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        }

        for sql in &entry.sql_access {
            let cells = [
                csv_field(pid),
                csv_field(pname),
                csv_field(ptype),
                csv_field("SqlEndpoint"),
                csv_field("SQL Analytics Endpoint"),
                csv_field(&sql.object),
                csv_field(&sql.permission),
                csv_field(sql.outcome.label()),
                csv_field("false"),
                csv_field(&sql.provenance.join("; ")),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        }

        for ol in &entry.onelake_access {
            let cells = [
                csv_field(pid),
                csv_field(pname),
                csv_field(ptype),
                csv_field("OneLakeRole"),
                csv_field(&ol.lakehouse),
                csv_field(&ol.paths.join(", ")),
                csv_field(&ol.permission),
                csv_field("Granted"),
                csv_field(if ol.bypassed { "true" } else { "false" }),
                csv_field(&ol.provenance.join("; ")),
            ];
            out.push_str(&cells.join(","));
            out.push('\n');
        }
    }
    out
}

/// Synthetic sample input demonstrating all four Fabric permission layers.
pub fn sample_effective_access_input() -> EffectiveAccessInput {
    let alice = Principal {
        id: "user-alice".into(),
        display_name: Some("Alice Chen".into()),
        principal_type: PrincipalType::User,
        user_principal_name: Some("alice@contoso.com".into()),
        app_id: None,
        group_type: None,
    };
    let bob = Principal {
        id: "user-bob".into(),
        display_name: Some("Bob Patel".into()),
        principal_type: PrincipalType::User,
        user_principal_name: Some("bob@contoso.com".into()),
        app_id: None,
        group_type: None,
    };
    let spn = Principal {
        id: "spn-etl".into(),
        display_name: Some("Fabric-ETL-Runner".into()),
        principal_type: PrincipalType::ServicePrincipal,
        user_principal_name: None,
        app_id: Some("00000000-1111-2222-3333-444444444444".into()),
        group_type: None,
    };
    let grp_engineers = Principal {
        id: "grp-analytics-eng".into(),
        display_name: Some("Analytics-Engineers".into()),
        principal_type: PrincipalType::Group,
        user_principal_name: None,
        app_id: None,
        group_type: Some("SecurityGroup".into()),
    };
    let grp_readers = Principal {
        id: "grp-bi-readers".into(),
        display_name: Some("BI-Readers".into()),
        principal_type: PrincipalType::Group,
        user_principal_name: None,
        app_id: None,
        group_type: Some("SecurityGroup".into()),
    };

    let mut group_memberships = BTreeMap::new();
    group_memberships.insert("user-alice".into(), vec!["grp-bi-readers".into()]);
    group_memberships.insert("user-bob".into(), vec!["grp-analytics-eng".into()]);

    EffectiveAccessInput {
        principals: vec![alice, bob, spn, grp_engineers, grp_readers],
        group_memberships,
        workspace_roles: vec![
            WorkspaceRoleGrant {
                workspace: "Retail-Analytics-Prod".into(),
                principal_id: "grp-bi-readers".into(),
                role: WorkspaceRole::Viewer,
            },
            WorkspaceRoleGrant {
                workspace: "Retail-Analytics-Prod".into(),
                principal_id: "grp-analytics-eng".into(),
                role: WorkspaceRole::Contributor,
            },
            WorkspaceRoleGrant {
                workspace: "Retail-Analytics-Prod".into(),
                principal_id: "spn-etl".into(),
                role: WorkspaceRole::Member,
            },
        ],
        item_shares: vec![ItemShareGrant {
            workspace: "Retail-Analytics-Prod".into(),
            item_name: "Sales-Executive-Model".into(),
            item_type: Some("SemanticModel".into()),
            principal_id: "user-alice".into(),
            permissions: vec![ItemSharePermission::Read, ItemSharePermission::ReadData],
        }],
        sql_permissions: vec![
            SqlPermission {
                principal: "grp-bi-readers".into(),
                object: "dbo.fact_sales".into(),
                permission: "SELECT".into(),
                effect: SqlEffect::Grant,
            },
            SqlPermission {
                principal: "grp-bi-readers".into(),
                object: "dbo.dim_customer_pii".into(),
                permission: "SELECT".into(),
                effect: SqlEffect::Grant,
            },
            SqlPermission {
                principal: "user-alice".into(),
                object: "dbo.dim_customer_pii".into(),
                permission: "SELECT".into(),
                effect: SqlEffect::Deny,
            },
        ],
        onelake_roles: vec![OneLakeRole {
            workspace: "Retail-Analytics-Prod".into(),
            lakehouse: "Retail-Gold-Lakehouse".into(),
            role_name: "PublicSalesReader".into(),
            members: vec!["grp-bi-readers".into()],
            paths: vec!["/Tables/fact_sales".into(), "/Tables/dim_store".into()],
            permission: "Read".into(),
        }],
        unmatched_roles: Vec::new(),
    }
}

/// Ready-to-display sample effective access matrix.
pub fn sample_effective_access() -> EffectiveAccessMatrix {
    simulate_effective_access(&sample_effective_access_input(), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn alice_as_viewer_is_restricted_by_onelake_and_sql_deny_overrides_grant() {
        let input = sample_effective_access_input();
        let matrix = simulate_effective_access(&input, Some("Alice"));
        assert_eq!(matrix.principals.len(), 1);
        let alice = &matrix.principals[0];
        assert_eq!(alice.principal.id, "user-alice");

        // Workspace role inherited from BI-Readers is Viewer (no bypass, no write).
        assert_eq!(alice.workspace_access.len(), 1);
        let ws = &alice.workspace_access[0];
        assert_eq!(ws.effective_role, WorkspaceRole::Viewer);
        assert!(ws.can_read_items);
        assert!(!ws.can_write_items);
        assert!(!ws.bypasses_onelake_roles);
        assert!(
            ws.provenance
                .iter()
                .any(|p| p.contains("via group \"BI-Readers\""))
        );
        assert!(alice.bypass_notes.is_empty());

        // OneLake access is restricted to PublicSalesReader paths only (not bypassed).
        assert_eq!(alice.onelake_access.len(), 1);
        assert!(!alice.onelake_access[0].bypassed);
        assert_eq!(alice.onelake_access[0].role_name, "PublicSalesReader");
        assert_eq!(
            alice.onelake_access[0].paths,
            vec!["/Tables/fact_sales", "/Tables/dim_store"]
        );

        // SQL DENY on dbo.dim_customer_pii overrides group GRANT.
        let pii = alice
            .sql_access
            .iter()
            .find(|s| s.object == "dbo.dim_customer_pii")
            .expect("pii rule");
        assert_eq!(pii.outcome, SqlAccessOutcome::Denied);
        assert!(!pii.overridden_grants.is_empty());
        assert!(
            pii.overridden_grants
                .iter()
                .any(|g| g.contains("via group \"BI-Readers\""))
        );

        // SQL GRANT on dbo.fact_sales remains Granted.
        let sales = alice
            .sql_access
            .iter()
            .find(|s| s.object == "dbo.fact_sales")
            .expect("sales rule");
        assert_eq!(sales.outcome, SqlAccessOutcome::Granted);
    }

    #[test]
    fn alice_promoted_to_contributor_bypasses_onelake_with_bypass_note() {
        let mut input = sample_effective_access_input();
        input
            .group_memberships
            .entry("user-alice".into())
            .or_default()
            .push("grp-analytics-eng".into());

        let matrix = simulate_effective_access(&input, Some("alice@contoso.com"));
        assert_eq!(matrix.principals.len(), 1);
        let alice = &matrix.principals[0];

        // Highest role wins: Contributor > Viewer.
        let ws = &alice.workspace_access[0];
        assert_eq!(ws.effective_role, WorkspaceRole::Contributor);
        assert!(ws.can_read_items);
        assert!(ws.can_write_items);
        assert!(ws.bypasses_onelake_roles);
        assert!(
            ws.provenance
                .iter()
                .any(|p| p.contains("via group \"Analytics-Engineers\""))
        );

        // Explicit BypassNote explains why OneLake Data Access Roles are bypassed.
        assert_eq!(alice.bypass_notes.len(), 1);
        assert!(alice.bypass_notes[0].reason.contains("Contributor"));
        assert!(alice.bypass_notes[0].reason.contains("bypasses OneLake"));

        // OneLake access now shows bypassed ReadWrite on /*.
        assert_eq!(alice.onelake_access.len(), 1);
        assert!(alice.onelake_access[0].bypassed);
        assert_eq!(alice.onelake_access[0].paths, vec!["/*"]);
        assert_eq!(alice.onelake_access[0].permission, "ReadWrite");
    }

    #[test]
    fn an_elevated_role_reaches_only_its_own_workspace() {
        let mut input = sample_effective_access_input();
        input.workspace_roles.push(WorkspaceRoleGrant {
            workspace: "Retail-Dev".into(),
            principal_id: "user-alice".into(),
            role: WorkspaceRole::Admin,
        });
        input.onelake_roles.push(OneLakeRole {
            workspace: "Finance".into(),
            lakehouse: "Payroll".into(),
            role_name: "PayrollReader".into(),
            members: vec!["user-someone-else".into()],
            paths: vec!["/Tables/salaries".into()],
            permission: "Read".into(),
        });

        let matrix = simulate_effective_access(&input, Some("Alice"));
        let access = &matrix.principals[0].onelake_access;
        let bypassed: Vec<_> = access.iter().filter(|a| a.bypassed).collect();
        assert_eq!(bypassed.len(), 1);
        assert_eq!(bypassed[0].workspace, "Retail-Dev");
        // Still only the role's paths where Alice is a Viewer.
        let gold = access
            .iter()
            .find(|a| a.lakehouse == "Retail-Gold-Lakehouse")
            .expect("role access");
        assert!(!gold.bypassed);
        assert_eq!(gold.role_name, "PublicSalesReader");
        assert!(!access.iter().any(|a| a.lakehouse == "Payroll"));
    }

    #[test]
    fn transitive_group_inheritance_and_cycle_safety() {
        let mut input = sample_effective_access_input();
        input.principals.push(Principal {
            id: "grp-parent".into(),
            display_name: Some("Platform-Admins".into()),
            principal_type: PrincipalType::Group,
            user_principal_name: None,
            app_id: None,
            group_type: Some("SecurityGroup".into()),
        });
        // Create a transitive chain with a cycle: alice -> bi-readers -> parent -> bi-readers.
        input
            .group_memberships
            .insert("grp-bi-readers".into(), vec!["grp-parent".into()]);
        input
            .group_memberships
            .insert("grp-parent".into(), vec!["grp-bi-readers".into()]);
        input.workspace_roles.push(WorkspaceRoleGrant {
            workspace: "Retail-Analytics-Prod".into(),
            principal_id: "grp-parent".into(),
            role: WorkspaceRole::Admin,
        });

        let matrix = simulate_effective_access(&input, Some("Alice"));
        let alice = &matrix.principals[0];
        assert_eq!(
            alice.workspace_access[0].effective_role,
            WorkspaceRole::Admin
        );
        assert!(
            alice.workspace_access[0]
                .provenance
                .iter()
                .any(|p| p.contains("via group \"Platform-Admins\""))
        );
    }

    #[test]
    fn role_members_come_from_item_permissions_or_the_role_is_named() {
        use crate::access::{Fetched, ItemShare, ItemShares};

        let mut report = crate::sample_access::sample_access(Utc::now(), false);
        let (item, item_name) = report
            .onelake
            .iter()
            .find(|l| {
                l.roles
                    .ready()
                    .is_some_and(|roles| roles.iter().any(|r| !r.item_members.is_empty()))
            })
            .map(|l| (l.item.clone(), l.item_name.clone()))
            .expect("a role with item members");
        let build = |report: &AccessReport| {
            EffectiveAccessInput::from_access_report(report, BTreeMap::new(), Vec::new())
        };
        let members = |input: &EffectiveAccessInput| {
            input
                .onelake_roles
                .iter()
                .find(|r| r.role_name == "DefaultReader")
                .expect("the role")
                .members
                .clone()
        };

        let off = build(&report);
        assert!(members(&off).is_empty());
        assert_eq!(off.unmatched_roles.len(), 1);
        let matrix = simulate_effective_access(&off, Some("nobody at all"));
        assert!(matrix.principals.is_empty());
        for text in [
            effective_access_to_markdown(&matrix),
            effective_access_to_csv(&matrix),
            effective_access_to_json(&matrix).expect("json"),
        ] {
            assert!(text.contains("DefaultReader"), "{text}");
        }

        let share = |id: &str, extra: &[&str]| ItemShare {
            principal: Principal {
                id: id.into(),
                display_name: None,
                principal_type: PrincipalType::User,
                user_principal_name: None,
                app_id: None,
                group_type: None,
            },
            permissions: vec!["Read".into()],
            additional_permissions: extra.iter().map(|p| p.to_string()).collect(),
        };
        let mut read = |complete| {
            report.shares = AdminShares::Read {
                items: vec![ItemShares {
                    item: item.clone(),
                    item_name: item_name.clone(),
                    item_type: crate::model::ItemType::Lakehouse,
                    shares: Fetched::Ready {
                        value: vec![share("reads-all", &["ReadAll"]), share("opens", &[])],
                        complete,
                    },
                }],
                total_items: 1,
            };
            build(&report)
        };
        let whole = read(true);
        assert_eq!(members(&whole), ["reads-all"]);
        assert!(whole.unmatched_roles.is_empty());
        let part = read(false);
        assert_eq!(members(&part), ["reads-all"]);
        assert_eq!(part.unmatched_roles.len(), 1);
    }

    #[test]
    fn builds_input_from_access_report_and_exports_all_formats() {
        let report = crate::sample_access::sample_access(Utc::now(), true);
        let input = EffectiveAccessInput::from_access_report(&report, BTreeMap::new(), Vec::new());
        assert!(!input.principals.is_empty());
        assert!(!input.workspace_roles.is_empty());

        let sample = sample_effective_access();
        let json = effective_access_to_json(&sample).expect("json");
        let parsed: EffectiveAccessMatrix = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(parsed, sample);

        let md = effective_access_to_markdown(&sample).replace("\r\n", "\n");
        assert!(md.contains("# Fabric Effective Permissions Matrix"));
        assert!(md.contains("Alice Chen"));
        assert!(md.contains("Bypass Notes"));

        let csv = effective_access_to_csv(&sample).replace("\r\n", "\n");
        assert!(csv.starts_with("principal_id,principal_name,principal_type,layer"));
        assert!(csv.contains("SqlEndpoint"));
        assert!(csv.contains("Denied"));
    }
}

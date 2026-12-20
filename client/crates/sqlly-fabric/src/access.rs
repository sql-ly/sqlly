//! Who can reach what: workspace role assignments, OneLake data access roles
//! on lakehouses and, behind an explicit admin switch, item-level shares.
//!
//! Every read is per workspace or per item, and each one can fail on its own
//! (a non-admin cannot list role assignments, the data access role API is
//! preview, the admin API needs a Fabric administrator). A failure is kept
//! next to the workspace or item it belongs to, with the service code and
//! request ID, so a refusal is never shown as "nobody has access".
//!
//! Endpoints (Microsoft Learn, Fabric REST v1):
//! - `GET /workspaces/{id}/roleAssignments`: caller needs Member or higher;
//!   delegated scope Workspace.Read.All.
//! - `GET /workspaces/{id}/items/{id}/dataAccessRoles`: caller needs read on
//!   the item; delegated scope OneLake.Read.All.
//! - `GET /admin/workspaces/{id}/items/{id}/users` (preview): Fabric
//!   administrator; delegated scope Tenant.Read.All; 200 requests per hour.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{FactSource, Inventory, ItemType, ListingFailure, ResourceKey};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, encode_path_segment, json_str,
    non_empty, parse_page, required_str,
};

/// Lakehouses whose OneLake data access roles one load reads.
pub const ONELAKE_ROLE_BUDGET: usize = 25;
/// Items whose shares one admin load reads. The admin API allows 200
/// requests an hour, so a load stays well under it.
pub const ADMIN_SHARE_BUDGET: usize = 20;

/// Principal kinds the Fabric API reports. Managed identities are Entra
/// service principals and arrive as `ServicePrincipal`; the API does not
/// tell them apart.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PrincipalType {
    User,
    Group,
    ServicePrincipal,
    ServicePrincipalProfile,
    EntireTenant,
    Other(String),
}

impl PrincipalType {
    pub fn from_api(raw: &str) -> Self {
        match raw {
            "User" => Self::User,
            "Group" => Self::Group,
            "ServicePrincipal" => Self::ServicePrincipal,
            "ServicePrincipalProfile" => Self::ServicePrincipalProfile,
            "EntireTenant" => Self::EntireTenant,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn api_name(&self) -> &str {
        match self {
            Self::User => "User",
            Self::Group => "Group",
            Self::ServicePrincipal => "ServicePrincipal",
            Self::ServicePrincipalProfile => "ServicePrincipalProfile",
            Self::EntireTenant => "EntireTenant",
            Self::Other(raw) => raw,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    /// Entra object ID; the identity key.
    pub id: String,
    /// `None` when the service sent no name.
    pub display_name: Option<String>,
    pub principal_type: PrincipalType,
    /// Users: the user principal name.
    pub user_principal_name: Option<String>,
    /// Service principals: the Entra application (client) ID.
    pub app_id: Option<String>,
    /// Groups: `SecurityGroup`, `DistributionList` or `Unknown`.
    pub group_type: Option<String>,
}

impl Principal {
    /// The second identifier shown beside the name: UPN for users, app ID
    /// for service principals.
    pub fn detail(&self) -> Option<&str> {
        self.user_principal_name
            .as_deref()
            .or(self.app_id.as_deref())
    }

    fn matches(&self, needle: &str) -> bool {
        [
            self.display_name.as_deref(),
            Some(self.id.as_str()),
            self.user_principal_name.as_deref(),
            self.app_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|s| s.to_lowercase().contains(needle))
    }
}

/// A workspace role. Ordered weakest to strongest.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum WorkspaceRole {
    Other(String),
    Viewer,
    Contributor,
    Member,
    Admin,
}

impl WorkspaceRole {
    pub fn from_api(raw: &str) -> Self {
        match raw {
            "Admin" => Self::Admin,
            "Member" => Self::Member,
            "Contributor" => Self::Contributor,
            "Viewer" => Self::Viewer,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn api_name(&self) -> &str {
        match self {
            Self::Admin => "Admin",
            Self::Member => "Member",
            Self::Contributor => "Contributor",
            Self::Viewer => "Viewer",
            Self::Other(raw) => raw,
        }
    }

    /// Admins, Members and Contributors can read and write all OneLake data
    /// in the workspace; OneLake data access roles do not limit them.
    pub fn bypasses_onelake_roles(&self) -> bool {
        matches!(self, Self::Admin | Self::Member | Self::Contributor)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleAssignment {
    pub principal: Principal,
    pub role: WorkspaceRole,
}

/// A read that failed, in the shape the UI explains: what kind, the short
/// service code, the request ID for a support ticket, and the message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessFailure {
    pub kind: ListingFailure,
    pub code: Option<String>,
    pub request_id: Option<String>,
    pub message: String,
}

impl From<&ApiError> for AccessFailure {
    fn from(e: &ApiError) -> Self {
        Self {
            kind: e.listing_failure(),
            code: e.code(),
            request_id: e.request_id().map(str::to_string),
            message: e.to_string(),
        }
    }
}

/// One per-workspace or per-item read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fetched<T> {
    /// `complete` is false when paging stopped at the page budget.
    Ready {
        value: T,
        complete: bool,
    },
    Failed(AccessFailure),
    /// Not read: past the budget, or a throttled reply stopped the sweep.
    NotChecked,
}

impl<T> Fetched<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn failure(&self) -> Option<&AccessFailure> {
        match self {
            Self::Failed(f) => Some(f),
            _ => None,
        }
    }

    /// True only for a read that finished: not failed, not skipped and not
    /// stopped at the page budget.
    pub fn is_whole(&self) -> bool {
        matches!(self, Self::Ready { complete: true, .. })
    }
}

impl<T> Fetched<Vec<T>> {
    /// A finished listing, or the failure it ended with.
    pub fn from_result(result: Result<Listing<T>, ApiError>) -> Self {
        match result {
            Ok(l) => Self::Ready {
                value: l.items,
                complete: l.complete,
            },
            Err(e) => Self::Failed((&e).into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceAccess {
    pub workspace_id: String,
    pub workspace_name: String,
    pub roles: Fetched<Vec<RoleAssignment>>,
}

/// One permission scope of a data access role.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataAccessRole {
    pub name: String,
    pub id: Option<String>,
    /// OneLake paths the role grants (`*`, `Tables/orders`, …).
    pub paths: Vec<String>,
    /// Actions it grants (`Read`, …).
    pub actions: Vec<String>,
    /// True when a rule carries row or column constraints.
    pub constrained: bool,
    /// Entra members, by object ID (the API sends no names).
    pub entra_members: Vec<String>,
    /// Members added by an item permission (`ReadAll`, …) on `sourcePath`.
    pub item_members: Vec<ItemMember>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemMember {
    /// `workspaceId/itemId`.
    pub source_path: String,
    pub item_access: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LakehouseRoles {
    pub item: ResourceKey,
    pub item_name: String,
    pub roles: Fetched<Vec<DataAccessRole>>,
}

/// A principal's access to one item from the admin API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemShare {
    pub principal: Principal,
    /// `Read`, `Write`, `Reshare`, `Explore`, `Execute`.
    pub permissions: Vec<String>,
    /// Workload permissions such as `ReadAll` or `viewOutput`.
    pub additional_permissions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemShares {
    pub item: ResourceKey,
    pub item_name: String,
    pub item_type: ItemType,
    pub shares: Fetched<Vec<ItemShare>>,
}

/// Item shares behind the Admin APIs switch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdminShares {
    /// The switch is off; nothing was requested.
    Off,
    /// The admin API refused the caller (not a Fabric administrator, or the
    /// Tenant.Read.All permission is not consented).
    Denied(AccessFailure),
    Read {
        items: Vec<ItemShares>,
        /// Items in the loaded workspaces; `items` covers at most
        /// [`ADMIN_SHARE_BUDGET`] of them.
        total_items: usize,
    },
}

impl AdminShares {
    /// True when shares were asked for and some are missing: the admin API
    /// refused, the item budget left items unread, or an item's read failed
    /// or was skipped. Off is not partial: nothing was asked for.
    pub fn is_partial(&self) -> bool {
        match self {
            Self::Off => false,
            Self::Denied(_) => true,
            Self::Read { items, total_items } => {
                items.len() < *total_items || items.iter().any(|i| !i.shares.is_whole())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessReport {
    pub workspaces: Vec<WorkspaceAccess>,
    pub onelake: Vec<LakehouseRoles>,
    /// Lakehouses in the loaded workspaces; `onelake` covers at most
    /// [`ONELAKE_ROLE_BUDGET`] of them.
    pub lakehouses_total: usize,
    pub shares: AdminShares,
    pub source: FactSource,
    pub observed_at: DateTime<Utc>,
}

impl AccessReport {
    /// Workspaces whose role assignments could not be read.
    pub fn refused(&self) -> impl Iterator<Item = (&WorkspaceAccess, &AccessFailure)> {
        self.workspaces
            .iter()
            .filter_map(|w| w.roles.failure().map(|f| (w, f)))
    }

    /// True when any part of the report is missing or cut short: a
    /// workspace's role assignments, a lakehouse's data access roles
    /// (refused, skipped, stopped early or past the budget) or, with the
    /// Admin APIs switch on, item shares.
    pub fn is_partial(&self) -> bool {
        self.workspaces.iter().any(|w| !w.roles.is_whole())
            || self.onelake_partial()
            || self.shares.is_partial()
    }

    /// True when some lakehouse's data access roles are missing or cut short.
    pub fn onelake_partial(&self) -> bool {
        self.onelake.len() < self.lakehouses_total
            || self.onelake.iter().any(|l| !l.roles.is_whole())
    }

    /// Lakehouses whose data access roles were read in full.
    pub fn onelake_whole(&self) -> usize {
        self.onelake.iter().filter(|l| l.roles.is_whole()).count()
    }

    /// Name of an Entra object ID when a role assignment names it.
    pub fn principal_name(&self, object_id: &str) -> Option<&str> {
        self.workspaces
            .iter()
            .filter_map(|w| w.roles.ready())
            .flatten()
            .find(|a| a.principal.id.eq_ignore_ascii_case(object_id))
            .and_then(|a| a.principal.display_name.as_deref())
    }
}

// ---- parsing ---------------------------------------------------------------

fn parse_principal(v: &Value) -> Result<Principal, ApiError> {
    let principal_type = PrincipalType::from_api(&json_str(v, "type").unwrap_or_default());
    let detail = |obj: &str, key: &str| non_empty(v.get(obj).and_then(|d| json_str(d, key)));
    Ok(Principal {
        id: required_str(v, "id")?,
        display_name: non_empty(json_str(v, "displayName")),
        user_principal_name: detail("userDetails", "userPrincipalName"),
        app_id: detail("servicePrincipalDetails", "aadAppId"),
        group_type: detail("groupDetails", "groupType"),
        principal_type,
    })
}

/// `GET /workspaces/{id}/roleAssignments` body:
/// `{value:[{id, principal:{id, displayName, type, userDetails|groupDetails|servicePrincipalDetails}, role}], continuationToken, continuationUri}`.
pub fn parse_role_assignments_page(body: &str) -> Result<Page<RoleAssignment>, ApiError> {
    parse_page(body, |v| {
        let principal = v
            .get("principal")
            .ok_or_else(|| ApiError::InvalidResponse("role assignment has no principal".into()))?;
        Ok(RoleAssignment {
            principal: parse_principal(principal)?,
            role: WorkspaceRole::from_api(&json_str(v, "role").unwrap_or_default()),
        })
    })
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn push_unique(into: &mut Vec<String>, values: Vec<String>) {
    for v in values {
        if !into.contains(&v) {
            into.push(v);
        }
    }
}

/// `GET …/items/{id}/dataAccessRoles` body: `{value:[{name, id, decisionRules:[{effect, permission:[{attributeName, attributeValueIncludedIn}], constraints}], members:{fabricItemMembers:[{itemAccess, sourcePath}], microsoftEntraMembers:[{tenantId, objectId}]}}], …}`.
pub fn parse_data_access_roles_page(body: &str) -> Result<Page<DataAccessRole>, ApiError> {
    parse_page(body, |v| {
        let mut role = DataAccessRole {
            name: json_str(v, "name").unwrap_or_default(),
            id: non_empty(json_str(v, "id")),
            paths: Vec::new(),
            actions: Vec::new(),
            constrained: false,
            entra_members: Vec::new(),
            item_members: Vec::new(),
        };
        for rule in v
            .get("decisionRules")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            role.constrained |= rule
                .get("constraints")
                .is_some_and(|c| c.as_object().is_some_and(|o| !o.is_empty()));
            for scope in rule
                .get("permission")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let values = strings(scope.get("attributeValueIncludedIn"));
                match json_str(scope, "attributeName").as_deref() {
                    Some("Path") => push_unique(&mut role.paths, values),
                    Some("Action") => push_unique(&mut role.actions, values),
                    _ => {}
                }
            }
        }
        let members = v.get("members");
        for m in members
            .and_then(|m| m.get("microsoftEntraMembers"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = non_empty(json_str(m, "objectId")) {
                role.entra_members.push(id);
            }
        }
        for m in members
            .and_then(|m| m.get("fabricItemMembers"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            role.item_members.push(ItemMember {
                source_path: json_str(m, "sourcePath").unwrap_or_default(),
                item_access: strings(m.get("itemAccess")),
            });
        }
        Ok(role)
    })
}

/// `GET /admin/workspaces/{id}/items/{id}/users` body:
/// `{accessDetails:[{principal:{…}, itemAccessDetails:{type, permissions, additionalPermissions}}]}`.
/// Not paged.
pub fn parse_item_access_details(body: &str) -> Result<Vec<ItemShare>, ApiError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("access details are not JSON: {e}")))?;
    let list = root
        .get("accessDetails")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("no `accessDetails` array".into()))?;
    list.iter()
        .map(|entry| {
            let principal = entry.get("principal").ok_or_else(|| {
                ApiError::InvalidResponse("access detail has no principal".into())
            })?;
            let details = entry.get("itemAccessDetails");
            Ok(ItemShare {
                principal: parse_principal(principal)?,
                permissions: strings(details.and_then(|d| d.get("permissions"))),
                additional_permissions: strings(
                    details.and_then(|d| d.get("additionalPermissions")),
                ),
            })
        })
        .collect()
}

/// The admin API needs `type=` for these item types.
fn admin_type_param(item_type: &ItemType) -> Option<&str> {
    match item_type {
        ItemType::Report | ItemType::SemanticModel | ItemType::Dataflow => {
            Some(item_type.api_name())
        }
        ItemType::Other(raw) if raw == "Dashboard" || raw == "App" => Some(raw),
        _ => None,
    }
}

// ---- matrix ----------------------------------------------------------------

/// One cell of the access matrix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MatrixCell {
    Role(WorkspaceRole),
    /// The workspace was read in full and this principal holds no role
    /// there.
    NoRole,
    /// The workspace's listing stopped at the page budget and this principal
    /// was not on the pages read: it may or may not hold a role.
    Incomplete,
    /// The workspace refused the read; nothing is known about anyone.
    NoPermission,
    /// The workspace was not read.
    NotChecked,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatrixRow {
    pub principal: Principal,
    pub cells: Vec<MatrixCell>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccessMatrix {
    /// `(workspace id, workspace name)` in report order.
    pub columns: Vec<(String, String)>,
    pub rows: Vec<MatrixRow>,
}

/// What one workspace column knows, indexed once so a row is a lookup.
enum Column<'a> {
    /// Each principal's strongest role; `complete` as in [`Fetched::Ready`].
    Read {
        strongest: HashMap<&'a str, &'a WorkspaceRole>,
        complete: bool,
    },
    NoPermission,
    NotChecked,
}

impl<'a> Column<'a> {
    fn of(roles: &'a Fetched<Vec<RoleAssignment>>) -> Self {
        match roles {
            Fetched::Ready { value, complete } => {
                let mut strongest: HashMap<&str, &WorkspaceRole> = HashMap::new();
                for a in value {
                    strongest
                        .entry(a.principal.id.as_str())
                        .and_modify(|role| *role = (*role).max(&a.role))
                        .or_insert(&a.role);
                }
                Self::Read {
                    strongest,
                    complete: *complete,
                }
            }
            Fetched::Failed(_) => Self::NoPermission,
            Fetched::NotChecked => Self::NotChecked,
        }
    }

    fn cell(&self, principal_id: &str) -> MatrixCell {
        match self {
            Self::Read {
                strongest,
                complete,
            } => match strongest.get(principal_id) {
                Some(role) => MatrixCell::Role((*role).clone()),
                None if *complete => MatrixCell::NoRole,
                None => MatrixCell::Incomplete,
            },
            Self::NoPermission => MatrixCell::NoPermission,
            Self::NotChecked => MatrixCell::NotChecked,
        }
    }
}

/// Principals as rows (by name, then ID), workspaces as columns. A principal
/// assigned twice in one workspace shows its strongest role; one missing
/// from a listing that stopped early is [`MatrixCell::Incomplete`], not
/// [`MatrixCell::NoRole`]. `filter` matches name, UPN, app ID or object ID,
/// case-insensitively.
///
/// One pass over the assignments builds a role index per workspace and the
/// distinct principals, so the cost is assignments plus rows × workspaces.
pub fn access_matrix(report: &AccessReport, filter: &str) -> AccessMatrix {
    let needle = filter.trim().to_lowercase();
    let columns: Vec<(String, String)> = report
        .workspaces
        .iter()
        .map(|w| (w.workspace_id.clone(), w.workspace_name.clone()))
        .collect();
    let indexed: Vec<Column<'_>> = report
        .workspaces
        .iter()
        .map(|w| Column::of(&w.roles))
        .collect();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut principals: Vec<&Principal> = report
        .workspaces
        .iter()
        .filter_map(|w| w.roles.ready())
        .flatten()
        .map(|a| &a.principal)
        .filter(|p| seen.insert(p.id.as_str()))
        .filter(|p| needle.is_empty() || p.matches(&needle))
        .collect();
    principals.sort_by_cached_key(|p| {
        (
            p.display_name.clone().unwrap_or_default().to_lowercase(),
            p.id.clone(),
        )
    });
    let rows = principals
        .into_iter()
        .map(|principal| MatrixRow {
            cells: indexed.iter().map(|c| c.cell(&principal.id)).collect(),
            principal: principal.clone(),
        })
        .collect();
    AccessMatrix { columns, rows }
}

// ---- client ------------------------------------------------------------------

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    pub async fn list_role_assignments(
        &self,
        workspace_id: &str,
    ) -> Result<Listing<RoleAssignment>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/roleAssignments",
            self.base(),
            encode_path_segment(workspace_id)
        );
        self.list_paged(url, parse_role_assignments_page).await
    }

    pub async fn list_data_access_roles(
        &self,
        key: &ResourceKey,
    ) -> Result<Listing<DataAccessRole>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/items/{}/dataAccessRoles",
            self.base(),
            encode_path_segment(&key.workspace_id),
            encode_path_segment(&key.item_id)
        );
        self.list_paged(url, parse_data_access_roles_page).await
    }

    /// Admin API: who can reach one item, including direct shares.
    pub async fn item_access_details(
        &self,
        key: &ResourceKey,
        item_type: &ItemType,
    ) -> Result<Vec<ItemShare>, ApiError> {
        let mut url = format!(
            "{}/admin/workspaces/{}/items/{}/users",
            self.base(),
            encode_path_segment(&key.workspace_id),
            encode_path_segment(&key.item_id)
        );
        if let Some(t) = admin_type_param(item_type) {
            url.push_str(&format!("?type={}", encode_path_segment(t)));
        }
        let reply = self.get_ok(&url).await?;
        parse_item_access_details(&reply.body)
    }

    /// Role assignments for every listed workspace and every workspace whose
    /// item listing failed, data access roles for up to
    /// [`ONELAKE_ROLE_BUDGET`] lakehouses, and (when `admin`) shares for up
    /// to [`ADMIN_SHARE_BUDGET`] items. Each read fails on its own; a
    /// throttled reply leaves the rest of that sweep not checked; the first
    /// admin 401/403 stops the admin sweep as denied.
    pub async fn load_access(
        &self,
        inventory: &Inventory,
        admin: bool,
        now: DateTime<Utc>,
    ) -> AccessReport {
        let mut seen = std::collections::HashSet::new();
        let targets: Vec<(String, String)> = inventory
            .workspaces
            .iter()
            .map(|w| (w.id.clone(), w.display_name.clone()))
            .chain(
                inventory
                    .failed_workspaces
                    .iter()
                    .map(|f| (f.id.clone(), f.name.clone())),
            )
            .filter(|(id, _)| seen.insert(id.clone()))
            .collect();
        let mut throttled = false;
        let mut workspaces = Vec::new();
        for (id, name) in targets {
            let roles = if throttled {
                Fetched::NotChecked
            } else {
                let r = self.list_role_assignments(&id).await;
                throttled |= matches!(r, Err(ApiError::Throttled { .. }));
                Fetched::from_result(r)
            };
            workspaces.push(WorkspaceAccess {
                workspace_id: id,
                workspace_name: name,
                roles,
            });
        }

        let lakehouses: Vec<_> = inventory
            .items
            .iter()
            .filter(|i| i.item_type == ItemType::Lakehouse)
            .collect();
        let mut throttled = false;
        let mut onelake = Vec::new();
        for item in lakehouses.iter().take(ONELAKE_ROLE_BUDGET) {
            let roles = if throttled {
                Fetched::NotChecked
            } else {
                let r = self.list_data_access_roles(&item.key).await;
                throttled |= matches!(r, Err(ApiError::Throttled { .. }));
                Fetched::from_result(r)
            };
            onelake.push(LakehouseRoles {
                item: item.key.clone(),
                item_name: item.display_name.clone(),
                roles,
            });
        }

        let shares = if admin {
            self.load_shares(inventory).await
        } else {
            AdminShares::Off
        };

        AccessReport {
            workspaces,
            onelake,
            lakehouses_total: lakehouses.len(),
            shares,
            source: FactSource::FabricRest,
            observed_at: now,
        }
    }

    async fn load_shares(&self, inventory: &Inventory) -> AdminShares {
        let mut items = Vec::new();
        let mut throttled = false;
        for item in inventory.items.iter().take(ADMIN_SHARE_BUDGET) {
            let shares = if throttled {
                Fetched::NotChecked
            } else {
                match self.item_access_details(&item.key, &item.item_type).await {
                    Ok(list) => Fetched::Ready {
                        value: list,
                        complete: true,
                    },
                    Err(e @ (ApiError::Forbidden { .. } | ApiError::Unauthorized { .. }))
                        if items.is_empty() =>
                    {
                        return AdminShares::Denied((&e).into());
                    }
                    Err(e) => {
                        throttled |= matches!(e, ApiError::Throttled { .. });
                        Fetched::Failed((&e).into())
                    }
                }
            };
            items.push(ItemShares {
                item: item.key.clone(),
                item_name: item.display_name.clone(),
                item_type: item.item_type.clone(),
                shares,
            });
        }
        AdminShares::Read {
            items,
            total_items: inventory.items.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FailedWorkspace, Item, Workspace};
    use crate::rest::{HttpReply, HttpRequest};
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct Fake {
        replies: RefCell<VecDeque<HttpReply>>,
        urls: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(replies: Vec<(u16, &str)>) -> Self {
            Self {
                replies: RefCell::new(
                    replies
                        .into_iter()
                        .map(|(status, body)| HttpReply {
                            status,
                            headers: Vec::new(),
                            body: body.to_string(),
                        })
                        .collect(),
                ),
                urls: RefCell::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait(?Send)]
    impl FabricTransport for Fake {
        async fn send(&self, req: &HttpRequest, _bearer: &str) -> Result<HttpReply, String> {
            assert_eq!(req.method, crate::rest::Method::Get, "access reads only");
            self.urls.borrow_mut().push(req.url.clone());
            self.replies
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| "no scripted reply".to_string())
        }
    }

    struct NoSleep;

    #[async_trait::async_trait(?Send)]
    impl Sleeper for NoSleep {
        async fn sleep_secs(&self, _secs: u64) {}
    }

    fn run<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    const ROLES: &str = r#"{"value":[
      {"id":"a1","principal":{"id":"u-1","displayName":"Eric Solomon","type":"User","userDetails":{"userPrincipalName":"eric@contoso.example"}},"role":"Admin"},
      {"id":"a2","principal":{"id":"sp-1","displayName":"ci-deploy","type":"ServicePrincipal","servicePrincipalDetails":{"aadAppId":"app-1"}},"role":"Contributor"},
      {"id":"a3","principal":{"id":"g-1","displayName":"Analysts","type":"Group","groupDetails":{"groupType":"SecurityGroup"}},"role":"Viewer"},
      {"id":"a4","principal":{"id":"x-1","type":"EntireTenant"},"role":"Reader"}
    ]}"#;

    fn inventory() -> Inventory {
        let ws = |id: &str| Workspace {
            id: id.into(),
            display_name: format!("WS {id}"),
            description: None,
            capacity_id: None,
            environment: None,
        };
        let item = |ws: &str, id: &str, t: &str| Item {
            key: ResourceKey {
                workspace_id: ws.into(),
                item_id: id.into(),
            },
            item_type: ItemType::from_api(t),
            display_name: format!("Item {id}"),
            description: None,
            folder_id: None,
        };
        Inventory {
            workspaces: vec![ws("w1"), ws("w2")],
            items: vec![item("w1", "lh1", "Lakehouse"), item("w1", "r1", "Report")],
            failed_workspaces: vec![FailedWorkspace {
                id: "w3".into(),
                name: "Finance".into(),
                reason: "Forbidden".into(),
                kind: ListingFailure::NoAccess,
                code: None,
                request_id: None,
            }],
            complete: false,
            source: FactSource::FabricRest,
            observed_at: Utc::now(),
        }
    }

    #[test]
    fn role_assignments_parse_every_principal_kind() {
        let page = parse_role_assignments_page(ROLES).unwrap();
        let a = &page.items;
        assert_eq!(a.len(), 4);
        assert_eq!(a[0].principal.principal_type, PrincipalType::User);
        assert_eq!(a[0].principal.detail(), Some("eric@contoso.example"));
        assert_eq!(a[0].role, WorkspaceRole::Admin);
        assert_eq!(a[1].principal.app_id.as_deref(), Some("app-1"));
        assert_eq!(a[2].principal.group_type.as_deref(), Some("SecurityGroup"));
        assert_eq!(a[3].principal.display_name, None);
        assert_eq!(a[3].role, WorkspaceRole::Other("Reader".into()));
        assert_eq!(a[3].role.api_name(), "Reader");
    }

    #[test]
    fn only_admin_member_contributor_bypass_onelake_roles() {
        assert!(WorkspaceRole::Admin.bypasses_onelake_roles());
        assert!(WorkspaceRole::Member.bypasses_onelake_roles());
        assert!(WorkspaceRole::Contributor.bypasses_onelake_roles());
        assert!(!WorkspaceRole::Viewer.bypasses_onelake_roles());
        assert!(WorkspaceRole::Admin > WorkspaceRole::Viewer);
    }

    #[test]
    fn data_access_roles_collect_paths_members_and_constraints() {
        let body = r#"{"value":[{"name":"Regional","id":"r-1","decisionRules":[{"effect":"Permit",
          "permission":[{"attributeName":"Path","attributeValueIncludedIn":["Tables/orders","Tables/orders"]},
                        {"attributeName":"Action","attributeValueIncludedIn":["Read"]}],
          "constraints":{"rows":[{"tablePath":"/Tables/orders","value":"Region = 'West'"}]}}],
          "members":{"microsoftEntraMembers":[{"tenantId":"t","objectId":"g-1"}],
                     "fabricItemMembers":[{"itemAccess":["ReadAll"],"sourcePath":"w1/lh1"}]}}]}"#;
        let roles = parse_data_access_roles_page(body).unwrap().items;
        assert_eq!(roles[0].paths, vec!["Tables/orders"]);
        assert_eq!(roles[0].actions, vec!["Read"]);
        assert!(roles[0].constrained);
        assert_eq!(roles[0].entra_members, vec!["g-1"]);
        assert_eq!(roles[0].item_members[0].item_access, vec!["ReadAll"]);
    }

    #[test]
    fn item_access_details_parse() {
        let body = r#"{"accessDetails":[{"principal":{"id":"u-2","displayName":"Jacob","type":"User"},
          "itemAccessDetails":{"type":"Report","permissions":["Read","Reshare"],"additionalPermissions":["ReadAll"]}}]}"#;
        let shares = parse_item_access_details(body).unwrap();
        assert_eq!(shares[0].permissions, vec!["Read", "Reshare"]);
        assert_eq!(shares[0].additional_permissions, vec!["ReadAll"]);
        assert!(parse_item_access_details("{}").is_err());
    }

    #[test]
    fn a_refused_workspace_is_no_permission_with_its_request_id_never_empty() {
        let forbidden = r#"{"errorCode":"InsufficientWorkspaceRole","message":"Member role required","requestId":"req-403"}"#;
        let fake = Fake::new(vec![
            (200, ROLES),
            (403, forbidden),
            (403, forbidden),
            (200, r#"{"value":[]}"#),
        ]);
        let client = FabricClient::new(&fake, &NoSleep, "t");
        let report = run(client.load_access(&inventory(), false, Utc::now()));
        assert_eq!(report.workspaces.len(), 3, "failed listings are tried too");
        let refused: Vec<_> = report.refused().collect();
        assert_eq!(refused.len(), 2);
        assert_eq!(refused[0].1.kind, ListingFailure::NoAccess);
        assert_eq!(refused[0].1.request_id.as_deref(), Some("req-403"));
        assert!(report.is_partial());
        assert_eq!(report.shares, AdminShares::Off);
        let m = access_matrix(&report, "");
        assert_eq!(m.columns.len(), 3);
        let eric = m.rows.iter().find(|r| r.principal.id == "u-1").unwrap();
        assert_eq!(
            eric.cells,
            vec![
                MatrixCell::Role(WorkspaceRole::Admin),
                MatrixCell::NoPermission,
                MatrixCell::NoPermission
            ]
        );
        let urls = fake.urls.borrow();
        assert!(urls[0].ends_with("/workspaces/w1/roleAssignments"));
        assert!(urls[3].ends_with("/workspaces/w1/items/lh1/dataAccessRoles"));
    }

    #[test]
    fn throttling_leaves_the_rest_not_checked() {
        let fake = Fake::new(vec![(429, "{}"), (200, r#"{"value":[]}"#)]);
        let client = FabricClient::new(&fake, &NoSleep, "t");
        let report = run(client.load_access(&inventory(), false, Utc::now()));
        assert!(matches!(report.workspaces[0].roles, Fetched::Failed(_)));
        assert_eq!(report.workspaces[1].roles, Fetched::NotChecked);
        assert_eq!(report.workspaces[2].roles, Fetched::NotChecked);
        let m = access_matrix(&report, "");
        assert!(m.rows.is_empty());
    }

    #[test]
    fn admin_denied_stops_and_says_so() {
        let fake = Fake::new(vec![
            (200, ROLES),
            (200, ROLES),
            (200, ROLES),
            (200, r#"{"value":[]}"#),
            (
                403,
                r#"{"message":"Not a Fabric administrator","requestId":"adm-1"}"#,
            ),
        ]);
        let client = FabricClient::new(&fake, &NoSleep, "t");
        let report = run(client.load_access(&inventory(), true, Utc::now()));
        match &report.shares {
            AdminShares::Denied(f) => assert_eq!(f.request_id.as_deref(), Some("adm-1")),
            other => panic!("expected denied, got {other:?}"),
        }
        assert_eq!(fake.urls.borrow().len(), 5, "one admin call, then stop");
    }

    #[test]
    fn admin_shares_pass_the_type_the_api_requires() {
        let ok = r#"{"accessDetails":[]}"#;
        let fake = Fake::new(vec![
            (200, ROLES),
            (200, ROLES),
            (200, ROLES),
            (200, r#"{"value":[]}"#),
            (200, ok),
            (200, ok),
        ]);
        let client = FabricClient::new(&fake, &NoSleep, "t");
        let report = run(client.load_access(&inventory(), true, Utc::now()));
        let urls = fake.urls.borrow();
        assert!(urls[4].ends_with("/admin/workspaces/w1/items/lh1/users"));
        assert!(urls[5].ends_with("/admin/workspaces/w1/items/r1/users?type=Report"));
        match report.shares {
            AdminShares::Read { items, total_items } => {
                assert_eq!(items.len(), 2);
                assert_eq!(total_items, 2);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn matrix_filters_by_principal_and_keeps_strongest_role() {
        let roles = parse_role_assignments_page(ROLES).unwrap().items;
        let mut twice = roles.clone();
        twice.push(RoleAssignment {
            principal: roles[2].principal.clone(),
            role: WorkspaceRole::Member,
        });
        let report = AccessReport {
            workspaces: vec![WorkspaceAccess {
                workspace_id: "w1".into(),
                workspace_name: "One".into(),
                roles: Fetched::Ready {
                    value: twice,
                    complete: true,
                },
            }],
            onelake: Vec::new(),
            lakehouses_total: 0,
            shares: AdminShares::Off,
            source: FactSource::SampleData,
            observed_at: Utc::now(),
        };
        assert!(!report.is_partial());
        let m = access_matrix(&report, "ANALYST");
        assert_eq!(m.rows.len(), 1);
        assert_eq!(
            m.rows[0].cells,
            vec![MatrixCell::Role(WorkspaceRole::Member)]
        );
        assert_eq!(access_matrix(&report, "app-1").rows.len(), 1);
        assert_eq!(access_matrix(&report, "eric@").rows.len(), 1);
        assert_eq!(report.principal_name("G-1"), Some("Analysts"));
    }

    fn assignment(id: &str, name: &str, role: WorkspaceRole) -> RoleAssignment {
        RoleAssignment {
            principal: Principal {
                id: id.into(),
                display_name: Some(name.into()),
                principal_type: PrincipalType::User,
                user_principal_name: None,
                app_id: None,
                group_type: None,
            },
            role,
        }
    }

    fn workspace_access(id: &str, roles: Fetched<Vec<RoleAssignment>>) -> WorkspaceAccess {
        WorkspaceAccess {
            workspace_id: id.into(),
            workspace_name: format!("WS {id}"),
            roles,
        }
    }

    fn whole<T>(value: T) -> Fetched<T> {
        Fetched::Ready {
            value,
            complete: true,
        }
    }

    fn failed() -> AccessFailure {
        AccessFailure {
            kind: ListingFailure::Throttled,
            code: None,
            request_id: None,
            message: "Throttled".into(),
        }
    }

    fn report_of(workspaces: Vec<WorkspaceAccess>) -> AccessReport {
        AccessReport {
            workspaces,
            onelake: Vec::new(),
            lakehouses_total: 0,
            shares: AdminShares::Off,
            source: FactSource::FabricRest,
            observed_at: Utc::now(),
        }
    }

    #[test]
    fn a_listing_that_stopped_early_is_incomplete_not_no_role() {
        let report = report_of(vec![
            workspace_access(
                "w1",
                Fetched::Ready {
                    value: vec![assignment("u-1", "Ada", WorkspaceRole::Viewer)],
                    complete: false,
                },
            ),
            workspace_access(
                "w2",
                whole(vec![assignment("u-2", "Ben", WorkspaceRole::Admin)]),
            ),
        ]);
        assert!(report.is_partial());
        let m = access_matrix(&report, "");
        assert_eq!(
            m.rows[0].cells,
            vec![MatrixCell::Role(WorkspaceRole::Viewer), MatrixCell::NoRole],
            "a role on a page that was read is known"
        );
        assert_eq!(
            m.rows[1].cells,
            vec![
                MatrixCell::Incomplete,
                MatrixCell::Role(WorkspaceRole::Admin)
            ],
            "absence from a cut-short listing proves nothing"
        );
    }

    #[test]
    fn matrix_rows_are_distinct_sorted_and_keep_the_strongest_role_per_workspace() {
        let report = report_of(vec![
            workspace_access(
                "w1",
                whole(vec![
                    assignment("u-2", "yuki", WorkspaceRole::Viewer),
                    assignment("u-1", "Ada", WorkspaceRole::Contributor),
                    assignment("u-2", "yuki", WorkspaceRole::Admin),
                    assignment("u-2", "yuki", WorkspaceRole::Member),
                ]),
            ),
            workspace_access(
                "w2",
                whole(vec![
                    assignment("u-1", "Ada", WorkspaceRole::Viewer),
                    assignment("u-3", "Ada", WorkspaceRole::Other("Reader".into())),
                ]),
            ),
            workspace_access("w3", Fetched::NotChecked),
        ]);
        let m = access_matrix(&report, "");
        let ids: Vec<&str> = m.rows.iter().map(|r| r.principal.id.as_str()).collect();
        assert_eq!(ids, ["u-1", "u-3", "u-2"], "by name, then ID, each once");
        assert_eq!(
            m.rows[2].cells,
            vec![
                MatrixCell::Role(WorkspaceRole::Admin),
                MatrixCell::NoRole,
                MatrixCell::NotChecked
            ]
        );
        assert_eq!(
            m.rows[1].cells[1],
            MatrixCell::Role(WorkspaceRole::Other("Reader".into()))
        );
    }

    #[test]
    fn matrix_of_many_principals_and_workspaces_is_built_in_one_pass() {
        // 200 workspaces x 1,000 principals: the per-row rescan this replaced
        // compared 200 million IDs here.
        let workspaces = (0..200)
            .map(|w| {
                workspace_access(
                    &format!("w{w}"),
                    whole(
                        (0..1000)
                            .map(|p| assignment(&format!("u-{p:05}"), "n", WorkspaceRole::Viewer))
                            .collect(),
                    ),
                )
            })
            .collect();
        let m = access_matrix(&report_of(workspaces), "");
        assert_eq!(m.rows.len(), 1000);
        assert!(
            m.rows
                .iter()
                .all(|r| r.cells.len() == 200 && r.cells[199] != MatrixCell::NoRole)
        );
    }

    fn lakehouse(id: &str, roles: Fetched<Vec<DataAccessRole>>) -> LakehouseRoles {
        LakehouseRoles {
            item: ResourceKey {
                workspace_id: "w1".into(),
                item_id: id.into(),
            },
            item_name: id.into(),
            roles,
        }
    }

    fn shares_of(id: &str, shares: Fetched<Vec<ItemShare>>) -> ItemShares {
        ItemShares {
            item: ResourceKey {
                workspace_id: "w1".into(),
                item_id: id.into(),
            },
            item_name: id.into(),
            item_type: ItemType::Report,
            shares,
        }
    }

    #[test]
    fn a_report_is_partial_when_onelake_roles_or_shares_are_missing() {
        let base = || {
            let mut r = report_of(vec![workspace_access("w1", whole(Vec::new()))]);
            r.onelake = vec![lakehouse("lh1", whole(Vec::new()))];
            r.lakehouses_total = 1;
            r
        };
        assert!(!base().is_partial(), "everything read, Admin APIs off");

        type Change = fn(&mut AccessReport);
        let cases: [(&str, Change); 8] = [
            ("a lakehouse read failed", |r| {
                r.onelake[0].roles = Fetched::Failed(failed())
            }),
            ("a lakehouse was skipped", |r| {
                r.onelake[0].roles = Fetched::NotChecked
            }),
            ("a lakehouse listing stopped early", |r| {
                r.onelake[0].roles = Fetched::Ready {
                    value: Vec::new(),
                    complete: false,
                }
            }),
            ("lakehouses past the budget", |r| r.lakehouses_total = 2),
            ("the admin API refused", |r| {
                r.shares = AdminShares::Denied(failed())
            }),
            ("items past the share budget", |r| {
                r.shares = AdminShares::Read {
                    items: vec![shares_of("r1", whole(Vec::new()))],
                    total_items: 2,
                }
            }),
            ("an item's shares failed", |r| {
                r.shares = AdminShares::Read {
                    items: vec![shares_of("r1", Fetched::Failed(failed()))],
                    total_items: 1,
                }
            }),
            ("an item's shares were skipped", |r| {
                r.shares = AdminShares::Read {
                    items: vec![shares_of("r1", Fetched::NotChecked)],
                    total_items: 1,
                }
            }),
        ];
        for (what, change) in cases {
            let mut r = base();
            change(&mut r);
            assert!(r.is_partial(), "{what}");
        }

        let mut read = base();
        read.shares = AdminShares::Read {
            items: vec![shares_of("r1", whole(Vec::new()))],
            total_items: 1,
        };
        assert!(!read.is_partial(), "every item's shares read");
        assert_eq!(read.onelake_whole(), 1);
    }

    #[test]
    fn throttled_onelake_reads_make_the_loaded_report_partial() {
        // Roles for w1, w2 and w3 read in full; the one lakehouse is throttled.
        let empty = r#"{"value":[]}"#;
        let fake = Fake::new(vec![(200, empty), (200, empty), (200, empty), (429, "{}")]);
        let client = FabricClient::new(&fake, &NoSleep, "t");
        let report = run(client.load_access(&inventory(), false, Utc::now()));
        assert!(report.workspaces.iter().all(|w| w.roles.is_whole()));
        assert_eq!(report.onelake.len(), report.lakehouses_total);
        assert!(report.onelake_partial());
        assert!(report.is_partial());
    }

    #[test]
    fn admin_share_sweep_stops_reading_after_a_throttled_item() {
        let empty = r#"{"value":[]}"#;
        let fake = Fake::new(vec![
            (200, empty),
            (200, empty),
            (200, empty),
            (200, empty),
            (429, "{}"),
        ]);
        let client = FabricClient::new(&fake, &NoSleep, "t");
        let report = run(client.load_access(&inventory(), true, Utc::now()));
        match &report.shares {
            AdminShares::Read { items, total_items } => {
                assert_eq!(*total_items, 2);
                assert!(matches!(items[0].shares, Fetched::Failed(_)));
                assert_eq!(items[1].shares, Fetched::NotChecked);
            }
            other => panic!("{other:?}"),
        }
        assert!(report.shares.is_partial() && report.is_partial());
    }

    #[test]
    fn an_admin_refusal_after_the_first_item_is_that_items_failure() {
        let empty = r#"{"value":[]}"#;
        let fake = Fake::new(vec![
            (200, empty),
            (200, empty),
            (200, empty),
            (200, empty),
            (200, r#"{"accessDetails":[]}"#),
            (403, r#"{"message":"No access to this item"}"#),
        ]);
        let client = FabricClient::new(&fake, &NoSleep, "t");
        let report = run(client.load_access(&inventory(), true, Utc::now()));
        match &report.shares {
            AdminShares::Read { items, .. } => {
                assert!(items[0].shares.is_whole());
                assert_eq!(
                    items[1].shares.failure().map(|f| f.kind),
                    Some(ListingFailure::NoAccess)
                );
            }
            other => panic!("{other:?}"),
        }
        assert!(report.is_partial());
    }
}

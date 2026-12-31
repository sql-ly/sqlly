//! Everyone who reaches one item, and through what: workspace role, item
//! permission, SQL grant, OneLake role.
//!
//! Access from the four places adds up, so an unread place can only mean
//! more access than shown. [`ItemSecurity::gaps`] names each one; there is
//! no "no access" answer anywhere in this module.

use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Utc};

use super::restrictions::{TableRule, parse_roles_with_rules};
use super::sql_grants::{GrantScope, SqlAccess, SqlGrant};
use super::{CallFailure, Pages};
use crate::access::{
    AccessFailure, DataAccessRole, ItemShare, PrincipalType, RoleAssignment, WorkspaceRole,
    parse_item_access_details, parse_role_assignments_page,
};
use crate::endpoint::{EndpointKind, endpoint_kind};
use crate::model::{FactSource, Item, ItemType};
use crate::rest::{FabricClient, FabricTransport, Sleeper, encode_path_segment};

/// One place access can come from, as far as it was read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Layer<T> {
    /// This kind of item has no such layer.
    NotApplicable,
    /// Not asked for: the admin switch is off, or the SQL check was not run.
    NotRead,
    Ready {
        value: T,
        complete: bool,
    },
    Failed(AccessFailure),
}

impl<T> Layer<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready { value, .. } => Some(value),
            _ => None,
        }
    }
}

impl<T> From<Result<Pages<T>, CallFailure>> for Layer<Vec<T>> {
    fn from(result: Result<Pages<T>, CallFailure>) -> Self {
        match result {
            Ok(pages) => Self::Ready {
                value: pages.items,
                complete: pages.complete,
            },
            Err(e) => Self::Failed(e.access_failure()),
        }
    }
}

/// Everything read about one item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemReads {
    pub item: Item,
    pub workspace_name: String,
    pub roles: Layer<Vec<RoleAssignment>>,
    pub shares: Layer<Vec<ItemShare>>,
    pub onelake: Layer<Vec<(DataAccessRole, Vec<TableRule>)>>,
    pub sql: Layer<SqlAccess>,
    pub source: FactSource,
    pub observed_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LayerKind {
    WorkspaceRoles,
    ItemPermissions,
    SqlGrants,
    OneLakeRoles,
}

/// Why the list may be short, or a line on it less certain than it looks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gap {
    NotRead(LayerKind),
    Failed(LayerKind, AccessFailure),
    /// Reading stopped at a limit.
    CutShort(LayerKind),
    /// Fabric names groups, not the people in them.
    GroupMembers(usize),
    /// SQL lists only what the signed-in person may see.
    SqlVisibility,
    /// SQL principals carry a name, not an Entra ID, so they were matched
    /// to people by name.
    SqlMatchedByName(usize),
    /// Fabric does not say whether the SQL endpoint uses OneLake roles or
    /// SQL grants, and only one of the two applies.
    AccessModeUnknown,
    /// A OneLake role takes its members from item permissions that were not
    /// read, or from another item.
    OneLakeMembersElsewhere(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capability {
    /// See the item and connect to it. Not its data.
    Open,
    ReadWithSql,
    ReadFiles,
    Write,
    Share,
}

/// Whether a capability covers the whole item or only parts of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reach {
    Part,
    Whole,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrincipalAccess {
    /// Entra object ID, or `None` for a principal only SQL knows.
    pub id: Option<String>,
    pub name: String,
    pub detail: Option<String>,
    pub principal_type: PrincipalType,
    pub role: Option<WorkspaceRole>,
    /// Item permissions exactly as the service names them.
    pub item_permissions: Vec<String>,
    pub sql_roles: Vec<String>,
    pub sql_grants: Vec<SqlGrant>,
    pub onelake_roles: Vec<String>,
    pub can: BTreeMap<Capability, Reach>,
    /// No role in the workspace, and the role list was read in full: this
    /// access does not show up in the workspace's Manage access pane.
    pub item_only: bool,
    /// A SQL DENY exists. It wins over grants, but not over what an item's
    /// owner or an administrator can do.
    pub has_deny: bool,
}

impl PrincipalAccess {
    pub fn matches(&self, needle: &str) -> bool {
        let needle = needle.trim().to_lowercase();
        [Some(&self.name), self.detail.as_ref(), self.id.as_ref()]
            .into_iter()
            .flatten()
            .any(|s| s.to_lowercase().contains(&needle))
    }

    fn allow(&mut self, capability: Capability, reach: Reach) {
        let slot = self.can.entry(capability).or_insert(reach);
        *slot = (*slot).max(reach);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemSecurity {
    pub item: Item,
    pub workspace_name: String,
    pub principals: Vec<PrincipalAccess>,
    /// Never empty in practice: groups are always unexpanded.
    pub gaps: Vec<Gap>,
    pub source: FactSource,
    pub observed_at: DateTime<Utc>,
}

fn has_sql(item_type: &ItemType) -> bool {
    endpoint_kind(item_type) == Some(EndpointKind::Sql)
}

/// Item types whose OneLake data access roles can be listed:
/// <https://learn.microsoft.com/en-us/fabric/onelake/security/data-access-control-model>
fn has_onelake_roles(item_type: &ItemType) -> bool {
    match item_type {
        ItemType::Lakehouse | ItemType::MirroredDatabase => true,
        ItemType::Other(raw) => {
            matches!(
                raw.as_str(),
                "MirroredCatalog" | "MirroredAzureDatabricksCatalog"
            )
        }
        _ => false,
    }
}

/// Item types this version does not know may have roles too. These are known
/// to have none.
fn may_have_onelake_roles(item_type: &ItemType) -> bool {
    match item_type {
        ItemType::Other(raw) => !matches!(raw.as_str(), "Dashboard" | "PaginatedReport"),
        // Its lakehouse holds the roles; this item does not name it.
        ItemType::SqlEndpoint => true,
        _ => false,
    }
}

/// Every workspace role that Fabric documents has Read on the items.
pub(crate) fn reads_items(role: &WorkspaceRole) -> bool {
    !matches!(role, WorkspaceRole::Other(_))
}

struct Builder {
    rows: Vec<PrincipalAccess>,
    by_id: HashMap<String, usize>,
}

impl Builder {
    fn row(&mut self, p: &crate::access::Principal) -> &mut PrincipalAccess {
        let key = p.id.to_lowercase();
        let ix = *self.by_id.entry(key).or_insert_with(|| {
            self.rows.push(PrincipalAccess {
                id: Some(p.id.clone()),
                name: p.display_name.clone().unwrap_or_default(),
                detail: p.detail().map(str::to_string),
                principal_type: p.principal_type.clone(),
                ..empty_row()
            });
            self.rows.len() - 1
        });
        &mut self.rows[ix]
    }

    /// The row a SQL principal belongs to: a user by sign-in name, a group
    /// or service principal by display name when only one carries it.
    fn sql_row(&mut self, name: &str, kind: &str) -> (usize, bool) {
        let same = |s: Option<&str>| s.is_some_and(|s| s.eq_ignore_ascii_case(name));
        let mut hits = self.rows.iter().enumerate().filter(|(_, r)| {
            r.id.is_some()
                && match r.principal_type {
                    PrincipalType::User => same(r.detail.as_deref()),
                    _ => same(Some(&r.name)),
                }
        });
        if let (Some((ix, _)), None) = (hits.next(), hits.next()) {
            return (ix, true);
        }
        if let Some(ix) = self
            .rows
            .iter()
            .position(|r| r.id.is_none() && same(Some(&r.name)))
        {
            return (ix, false);
        }
        self.rows.push(PrincipalAccess {
            name: name.to_string(),
            principal_type: sql_principal_type(kind),
            ..empty_row()
        });
        (self.rows.len() - 1, false)
    }
}

fn empty_row() -> PrincipalAccess {
    PrincipalAccess {
        id: None,
        name: String::new(),
        detail: None,
        principal_type: PrincipalType::Other(String::new()),
        role: None,
        item_permissions: Vec::new(),
        sql_roles: Vec::new(),
        sql_grants: Vec::new(),
        onelake_roles: Vec::new(),
        can: BTreeMap::new(),
        item_only: false,
        has_deny: false,
    }
}

/// `sys.database_principals.type_desc`. An external user can be a person or
/// a service principal, so only groups and database roles are told apart.
fn sql_principal_type(kind: &str) -> PrincipalType {
    match kind {
        "EXTERNAL_GROUP" => PrincipalType::Group,
        other => PrincipalType::Other(other.to_string()),
    }
}

fn layer_gap<T>(layer: &Layer<T>, kind: LayerKind, gaps: &mut Vec<Gap>) {
    match layer {
        Layer::NotApplicable | Layer::Ready { complete: true, .. } => {}
        Layer::NotRead => gaps.push(Gap::NotRead(kind)),
        Layer::Ready { .. } => gaps.push(Gap::CutShort(kind)),
        Layer::Failed(f) => gaps.push(Gap::Failed(kind, f.clone())),
    }
}

pub fn item_security(reads: &ItemReads) -> ItemSecurity {
    use Capability::{Open, ReadFiles, ReadWithSql, Share, Write};
    let item_type = &reads.item.item_type;
    let sql_item = has_sql(item_type);
    let mut gaps = Vec::new();
    layer_gap(&reads.roles, LayerKind::WorkspaceRoles, &mut gaps);
    layer_gap(&reads.shares, LayerKind::ItemPermissions, &mut gaps);
    layer_gap(&reads.sql, LayerKind::SqlGrants, &mut gaps);
    layer_gap(&reads.onelake, LayerKind::OneLakeRoles, &mut gaps);
    let mut b = Builder {
        rows: Vec::new(),
        by_id: HashMap::new(),
    };

    for a in reads.roles.ready().into_iter().flatten() {
        let row = b.row(&a.principal);
        if row.role.as_ref().is_none_or(|r| *r < a.role) {
            row.role = Some(a.role.clone());
        }
        // Defaults per role: learn.microsoft.com/fabric/data-warehouse/share-warehouse-manage-permissions
        if !matches!(a.role, WorkspaceRole::Other(_)) {
            row.allow(Open, Reach::Whole);
            if sql_item {
                row.allow(ReadWithSql, Reach::Whole);
            }
        }
        if a.role.bypasses_onelake_roles() {
            row.allow(Write, Reach::Whole);
            if sql_item || has_onelake_roles(item_type) {
                row.allow(ReadFiles, Reach::Whole);
            }
        }
        if matches!(a.role, WorkspaceRole::Admin | WorkspaceRole::Member) {
            row.allow(Share, Reach::Whole);
        }
    }

    for share in reads.shares.ready().into_iter().flatten() {
        let row = b.row(&share.principal);
        for p in share
            .permissions
            .iter()
            .chain(&share.additional_permissions)
        {
            if !row.item_permissions.contains(p) {
                row.item_permissions.push(p.clone());
            }
            match p.to_ascii_lowercase().as_str() {
                "read" => row.allow(Open, Reach::Whole),
                "readdata" => row.allow(ReadWithSql, Reach::Whole),
                "readall" => row.allow(ReadFiles, Reach::Whole),
                "write" => row.allow(Write, Reach::Whole),
                "reshare" => row.allow(Share, Reach::Whole),
                // Shown as named; what it allows depends on the item type.
                _ => {}
            }
        }
    }

    let mut elsewhere = 0;
    let own_path = format!("{}/{}", reads.item.key.workspace_id, reads.item.key.item_id);
    for (role, _) in reads.onelake.ready().into_iter().flatten() {
        let reach = if role.constrained || !role.paths.iter().any(|p| p == "*") {
            Reach::Part
        } else {
            Reach::Whole
        };
        let mut members: Vec<usize> = Vec::new();
        for id in &role.entra_members {
            // The service sends an ID without a name or a kind.
            let ix = match b.by_id.get(&id.to_lowercase()) {
                Some(ix) => *ix,
                None => {
                    b.rows.push(PrincipalAccess {
                        id: Some(id.clone()),
                        ..empty_row()
                    });
                    b.by_id.insert(id.to_lowercase(), b.rows.len() - 1);
                    b.rows.len() - 1
                }
            };
            members.push(ix);
        }
        for m in &role.item_members {
            // A rule that names no permission cannot be followed either.
            if !m.source_path.eq_ignore_ascii_case(&own_path)
                || m.item_access.is_empty()
                || reads.shares.ready().is_none()
            {
                elsewhere += 1;
            }
            if !m.source_path.eq_ignore_ascii_case(&own_path) || m.item_access.is_empty() {
                continue;
            }
            members.extend(b.rows.iter().enumerate().filter_map(|(ix, r)| {
                m.item_access
                    .iter()
                    .all(|need| {
                        r.item_permissions
                            .iter()
                            .any(|have| have.eq_ignore_ascii_case(need))
                            || (need.eq_ignore_ascii_case("Read")
                                && r.role.as_ref().is_some_and(reads_items))
                    })
                    .then_some(ix)
            }));
        }
        for ix in members {
            let row = &mut b.rows[ix];
            if !row.onelake_roles.contains(&role.name) {
                row.onelake_roles.push(role.name.clone());
            }
            row.allow(ReadFiles, reach);
            if role
                .actions
                .iter()
                .any(|a| a.to_ascii_lowercase().contains("write"))
            {
                row.allow(Write, reach);
            }
        }
    }

    let mut by_name = 0;
    if let Some(sql) = reads.sql.ready() {
        let mut named = std::collections::HashSet::new();
        for m in &sql.members {
            let (ix, matched) = b.sql_row(&m.principal, &m.principal_type);
            if matched && named.insert(ix) {
                by_name += 1;
            }
            let row = &mut b.rows[ix];
            row.sql_roles.push(m.role.clone());
            match m.role.to_ascii_lowercase().as_str() {
                "db_owner" => {
                    row.allow(ReadWithSql, Reach::Whole);
                    row.allow(Write, Reach::Whole);
                }
                "db_datareader" => row.allow(ReadWithSql, Reach::Whole),
                "db_datawriter" => row.allow(Write, Reach::Whole),
                // A custom role: its own grants are listed on its own line.
                _ => {}
            }
        }
        for g in &sql.grants {
            let (ix, matched) = b.sql_row(&g.principal, &g.principal_type);
            if matched && named.insert(ix) {
                by_name += 1;
            }
            let row = &mut b.rows[ix];
            row.sql_grants.push(g.clone());
            if g.denied {
                row.has_deny = true;
                continue;
            }
            let reach = match g.scope {
                GrantScope::Database => Reach::Whole,
                _ => Reach::Part,
            };
            match g.permission.as_str() {
                "CONNECT" => row.allow(Open, Reach::Whole),
                "SELECT" => row.allow(ReadWithSql, reach),
                "INSERT" | "UPDATE" | "DELETE" | "ALTER" => row.allow(Write, reach),
                "CONTROL" => {
                    row.allow(ReadWithSql, reach);
                    row.allow(Write, reach);
                }
                _ => {}
            }
        }
        gaps.push(Gap::SqlVisibility);
    }
    if by_name > 0 {
        gaps.push(Gap::SqlMatchedByName(by_name));
    }
    if elsewhere > 0 {
        gaps.push(Gap::OneLakeMembersElsewhere(elsewhere));
    }
    if sql_item && !matches!(item_type, ItemType::Warehouse | ItemType::SqlDatabase) {
        gaps.push(Gap::AccessModeUnknown);
    }

    let roles_whole = matches!(reads.roles, Layer::Ready { complete: true, .. });
    for row in &mut b.rows {
        row.item_only = roles_whole && row.id.is_some() && row.role.is_none();
    }
    let groups = b
        .rows
        .iter()
        .filter(|r| r.principal_type == PrincipalType::Group)
        .count();
    if groups > 0 {
        gaps.push(Gap::GroupMembers(groups));
    }
    b.rows.sort_by_cached_key(|r| {
        (
            !r.item_only,
            r.name.is_empty(),
            r.name.to_lowercase(),
            r.id.clone(),
        )
    });
    ItemSecurity {
        item: reads.item.clone(),
        workspace_name: reads.workspace_name.clone(),
        principals: b.rows,
        gaps,
        source: reads.source,
        observed_at: reads.observed_at,
    }
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// Reads one item's layers. `admin` also asks the admin API for item
    /// permissions. SQL grants come from the item's SQL endpoint and are
    /// left as [`Layer::NotRead`] for the caller to fill in.
    pub async fn load_item_reads(
        &self,
        item: &Item,
        workspace_name: &str,
        admin: bool,
        now: DateTime<Utc>,
    ) -> ItemReads {
        let base = format!(
            "{}/workspaces/{}",
            self.base(),
            encode_path_segment(&item.key.workspace_id)
        );
        let id = encode_path_segment(&item.key.item_id);
        let roles = self
            .list_explained(
                format!("{base}/roleAssignments"),
                parse_role_assignments_page,
            )
            .await
            .into();
        let onelake = if has_onelake_roles(&item.item_type) {
            self.list_explained(
                format!("{base}/items/{id}/dataAccessRoles"),
                parse_roles_with_rules,
            )
            .await
            .into()
        } else if may_have_onelake_roles(&item.item_type) {
            Layer::NotRead
        } else {
            Layer::NotApplicable
        };
        let shares = if admin {
            self.load_item_shares(item).await
        } else {
            Layer::NotRead
        };
        ItemReads {
            item: item.clone(),
            workspace_name: workspace_name.to_string(),
            roles,
            shares,
            onelake,
            sql: if has_sql(&item.item_type) {
                Layer::NotRead
            } else {
                Layer::NotApplicable
            },
            source: FactSource::FabricRest,
            observed_at: now,
        }
    }

    async fn load_item_shares(&self, item: &Item) -> Layer<Vec<ItemShare>> {
        let mut url = format!(
            "{}/admin/workspaces/{}/items/{}/users",
            self.base(),
            encode_path_segment(&item.key.workspace_id),
            encode_path_segment(&item.key.item_id)
        );
        // The reference asks for `type` for these item types.
        let raw = item.item_type.api_name();
        if ["Report", "Dashboard", "SemanticModel", "App", "Dataflow"].contains(&raw) {
            url.push_str(&format!("?type={}", encode_path_segment(raw)));
        }
        match self.get_explained(&url).await {
            Err(e) => Layer::Failed(e.access_failure()),
            Ok(reply) => match parse_item_access_details(&reply.body) {
                Ok(value) => Layer::Ready {
                    value,
                    complete: true,
                },
                Err(e) => Layer::Failed((&e).into()),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::sql_grants::RoleMember;
    use super::*;
    use crate::access::{ItemMember, Principal};
    use crate::model::ResourceKey;
    use crate::test_support::{FakeTransport, NoSleep, reply, run};

    fn person(id: &str, name: &str) -> Principal {
        Principal {
            id: id.into(),
            display_name: Some(name.into()),
            principal_type: PrincipalType::User,
            user_principal_name: Some(format!("{name}@x.example")),
            app_id: None,
            group_type: None,
        }
    }

    fn whole<T>(value: T) -> Layer<T> {
        Layer::Ready {
            value,
            complete: true,
        }
    }

    fn reads(item_type: ItemType) -> ItemReads {
        ItemReads {
            item: Item {
                key: ResourceKey {
                    workspace_id: "w".into(),
                    item_id: "i".into(),
                },
                item_type,
                display_name: "Gold".into(),
                description: None,
                folder_id: None,
            },
            workspace_name: "W".into(),
            roles: whole(vec![RoleAssignment {
                principal: person("1", "ann"),
                role: WorkspaceRole::Viewer,
            }]),
            shares: whole(vec![ItemShare {
                principal: person("2", "bo"),
                permissions: vec!["Read".into(), "Explore".into()],
                additional_permissions: vec!["ReadAll".into()],
            }]),
            onelake: Layer::NotApplicable,
            sql: Layer::NotApplicable,
            source: FactSource::SampleData,
            observed_at: DateTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn item_only_access_is_marked_and_unknown_permissions_are_kept() {
        let out = item_security(&reads(ItemType::Warehouse));
        let bo = &out.principals[0];
        assert_eq!(bo.name, "bo");
        assert!(bo.item_only, "listed first");
        assert_eq!(bo.item_permissions, ["Read", "Explore", "ReadAll"]);
        assert_eq!(bo.can.get(&Capability::ReadFiles), Some(&Reach::Whole));
        assert!(!bo.can.contains_key(&Capability::ReadWithSql));
        assert!(!out.principals[1].item_only);
    }

    #[test]
    fn nobody_is_item_only_when_the_roles_were_not_read_in_full() {
        let mut r = reads(ItemType::Warehouse);
        r.roles = Layer::Ready {
            value: Vec::new(),
            complete: false,
        };
        let out = item_security(&r);
        assert!(out.principals.iter().all(|p| !p.item_only));
        assert!(out.gaps.contains(&Gap::CutShort(LayerKind::WorkspaceRoles)));
    }

    #[test]
    fn every_unread_layer_is_a_gap() {
        let mut r = reads(ItemType::Lakehouse);
        let failure = AccessFailure {
            kind: crate::model::ListingFailure::NoAccess,
            code: Some("HTTP 403".into()),
            request_id: None,
            message: "no".into(),
        };
        r.roles = Layer::Failed(failure.clone());
        r.shares = Layer::NotRead;
        r.sql = Layer::NotRead;
        r.onelake = Layer::Failed(failure.clone());
        let out = item_security(&r);
        assert!(out.principals.is_empty());
        assert_eq!(
            out.gaps,
            [
                Gap::Failed(LayerKind::WorkspaceRoles, failure.clone()),
                Gap::NotRead(LayerKind::ItemPermissions),
                Gap::NotRead(LayerKind::SqlGrants),
                Gap::Failed(LayerKind::OneLakeRoles, failure),
                Gap::AccessModeUnknown,
            ]
        );
    }

    #[test]
    fn sql_principals_join_by_sign_in_name_or_stand_alone() {
        let mut r = reads(ItemType::Warehouse);
        let grant = |principal: &str, denied| SqlGrant {
            principal: principal.into(),
            principal_type: "EXTERNAL_USER".into(),
            denied,
            permission: "SELECT".into(),
            scope: GrantScope::Object("dbo.t".into()),
        };
        r.sql = whole(SqlAccess {
            grants: vec![grant("BO@x.example", false), grant("cy@x.example", true)],
            members: vec![RoleMember {
                role: "db_datareader".into(),
                principal: "cy@x.example".into(),
                principal_type: "EXTERNAL_USER".into(),
            }],
        });
        let out = item_security(&r);
        let find = |n: &str| out.principals.iter().find(|p| p.name == n).unwrap();
        assert_eq!(
            find("bo").can.get(&Capability::ReadWithSql),
            Some(&Reach::Part)
        );
        let cy = find("cy@x.example");
        assert!(cy.id.is_none() && !cy.item_only && cy.has_deny);
        assert!(out.gaps.contains(&Gap::SqlVisibility));
        assert!(out.gaps.contains(&Gap::SqlMatchedByName(1)));
    }

    #[test]
    fn a_onelake_role_takes_members_from_item_permissions() {
        let mut r = reads(ItemType::Lakehouse);
        r.onelake = whole(vec![(
            DataAccessRole {
                name: "DefaultReader".into(),
                id: None,
                paths: vec!["*".into()],
                actions: vec!["Read".into()],
                constrained: false,
                entra_members: vec!["9".into()],
                item_members: vec![ItemMember {
                    source_path: "w/i".into(),
                    item_access: vec!["ReadAll".into()],
                }],
            },
            Vec::new(),
        )]);
        let out = item_security(&r);
        let with_role: Vec<_> = out
            .principals
            .iter()
            .filter(|p| !p.onelake_roles.is_empty())
            .map(|p| p.id.as_deref().unwrap())
            .collect();
        assert_eq!(with_role, ["2", "9"]);
        assert!(!out.gaps.contains(&Gap::OneLakeMembersElsewhere(1)));
        r.shares = Layer::NotRead;
        assert!(
            item_security(&r)
                .gaps
                .contains(&Gap::OneLakeMembersElsewhere(1)),
            "members cannot be worked out without the item permissions"
        );
    }

    #[test]
    fn a_refused_admin_read_leaves_the_other_layers() {
        let transport = FakeTransport::default();
        transport.route(
            "/roleAssignments",
            vec![reply(
                200,
                r#"{"value":[{"id":"a","role":"Admin","principal":{"id":"1","displayName":"Ann","type":"User"}}]}"#,
            )],
        );
        transport.route(
            "/users",
            vec![reply(403, r#"{"errorCode":"InsufficientPrivileges"}"#)],
        );
        let client = FabricClient::new(&transport, &NoSleep, "t");
        let item = reads(ItemType::Report).item;
        let out = run(client.load_item_reads(&item, "W", true, DateTime::UNIX_EPOCH));
        assert_eq!(out.roles.ready().map(Vec::len), Some(1));
        assert!(matches!(out.shares, Layer::Failed(_)));
        assert!(transport.urls().iter().any(|u| u.ends_with("?type=Report")));
        assert_eq!(out.sql, Layer::NotApplicable);
    }

    #[test]
    fn mirrored_catalogs_have_roles_and_unknown_types_are_not_cleared() {
        let read = |raw: &str| {
            let transport = FakeTransport::default();
            transport.route("/roleAssignments", vec![reply(200, r#"{"value":[]}"#)]);
            transport.route(
                "/dataAccessRoles",
                vec![reply(200, r#"{"value":[{"name":"R","decisionRules":[]}]}"#)],
            );
            let client = FabricClient::new(&transport, &NoSleep, "t");
            let item = reads(ItemType::from_api(raw)).item;
            run(client.load_item_reads(&item, "W", false, DateTime::UNIX_EPOCH))
        };
        for raw in ["MirroredCatalog", "MirroredAzureDatabricksCatalog"] {
            assert_eq!(read(raw).onelake.ready().map(Vec::len), Some(1), "{raw}");
        }
        let unknown = read("SomethingNew");
        assert_eq!(unknown.onelake, Layer::NotRead);
        assert!(
            item_security(&unknown)
                .gaps
                .contains(&Gap::NotRead(LayerKind::OneLakeRoles))
        );
        for raw in ["Report", "Dashboard"] {
            assert_eq!(read(raw).onelake, Layer::NotApplicable, "{raw}");
        }
    }

    #[test]
    fn a_role_for_readers_of_a_catalog_includes_workspace_viewers() {
        let mut r = reads(ItemType::from_api("MirroredCatalog"));
        r.onelake = whole(vec![(onelake_role(&["Read"], &["Read"]), Vec::new())]);
        let out = item_security(&r);
        let ann = out.principals.iter().find(|p| p.name == "ann").unwrap();
        assert_eq!(ann.onelake_roles, ["R"]);
    }

    fn onelake_role(actions: &[&str], item_access: &[&str]) -> DataAccessRole {
        DataAccessRole {
            name: "R".into(),
            id: None,
            paths: vec!["*".into()],
            actions: actions.iter().map(|a| a.to_string()).collect(),
            constrained: false,
            entra_members: vec!["2".into()],
            item_members: vec![ItemMember {
                source_path: "w/i".into(),
                item_access: item_access.iter().map(|a| a.to_string()).collect(),
            }],
        }
    }

    #[test]
    fn a_onelake_role_that_writes_is_not_shown_as_reading() {
        for (actions, writes) in [(&["Read"][..], false), (&["Read", "Write"][..], true)] {
            let mut r = reads(ItemType::Lakehouse);
            r.onelake = whole(vec![(onelake_role(actions, &["ReadAll"]), Vec::new())]);
            let security = item_security(&r);
            let bo = security
                .principals
                .iter()
                .find(|p| p.id.as_deref() == Some("2"))
                .unwrap();
            assert_eq!(bo.can.contains_key(&Capability::Write), writes);
        }
    }

    #[test]
    fn a_member_rule_without_a_permission_is_a_gap() {
        let mut r = reads(ItemType::Lakehouse);
        r.onelake = whole(vec![(onelake_role(&["Read"], &[]), Vec::new())]);
        assert!(
            item_security(&r)
                .gaps
                .contains(&Gap::OneLakeMembersElsewhere(1))
        );
    }
}

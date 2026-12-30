//! Turns one security snapshot into reviewable assignments and effective access. Pure: no I/O.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sqlly_core::DatabaseType;

use super::model::{
    AccessItem, AccountFacts, AccountFlag, Activation, AssignmentKind, BuiltInRight, ConnectRoute,
    EffectiveAccess, Elevation,
};
use crate::security_simulator::adapters::mysql::typed_routine_id;
use crate::security_simulator::{
    AccessRequest, Effect, EvidenceCategory, Grant, Membership, NativeAction, NativeId, Outcome,
    Principal, PrincipalKind, SecurityAdapter, SecuritySnapshot, SessionContext, adapter_for,
};

/// Effective rows kept per database; beyond it the review says the list was cut.
pub(super) const MAX_EFFECTIVE_ROWS: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Family {
    SqlServer,
    Postgres,
    MySql,
    Oracle,
}

impl Family {
    pub fn of(engine: DatabaseType) -> Option<Self> {
        use DatabaseType::*;
        match engine {
            SqlServer | AzureSqlDatabase => Some(Self::SqlServer),
            Postgres
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg => Some(Self::Postgres),
            MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql => {
                Some(Self::MySql)
            }
            Oracle => Some(Self::Oracle),
            _ => None,
        }
    }
}

/// Facts the simulator snapshot does not carry, gathered by the collector.
#[derive(Debug, Clone, Default)]
pub(super) struct Extras {
    pub facts: HashMap<String, AccountFacts>,
    /// PostgreSQL role attributes, by role name.
    pub attributes: BTreeMap<String, Vec<String>>,
    /// Grants on securables the adapter does not model.
    pub grants: Vec<Grant>,
    pub database_owner: Option<String>,
    /// Accounts with no sign-in inside the stale window, on engines that record sign-ins.
    pub stale: BTreeSet<String>,
    pub expired: BTreeSet<String>,
    /// One of SQL Server's own databases is being read.
    pub system_database: bool,
    /// Objects in it that came with the server.
    pub shipped: BTreeSet<String>,
}

pub(super) struct Built {
    pub items: Vec<AccessItem>,
    pub effective: Vec<EffectiveAccess>,
    pub effective_truncated: bool,
    /// Directory groups that hold access, as named by the engine.
    pub groups: BTreeSet<String>,
    /// Accounts whose name reads as another account's id, so the two cannot be told apart.
    pub ambiguous: Vec<String>,
    pub built_in: Vec<BuiltInRight>,
}

const SERVER_PREFIX: &str = "server:";
pub(super) const DATABASE_SCOPE: &str = "database:current";

fn is_server_side(family: Family, id: &str) -> bool {
    family == Family::SqlServer && id.starts_with(SERVER_PREFIX)
}

/// Rights that lead to control of the server, and rights that are broad within a database or
/// change who has access. Names only: a grant of `CONTROL` on one table is still worth a look.
fn right_elevation(family: Family, right: &str, resource_id: Option<&str>) -> Elevation {
    use Elevation::{Critical, Elevated, None};
    let upper = right.trim().to_ascii_uppercase();
    let r = upper.as_str();
    match family {
        Family::SqlServer => {
            let on_server = resource_id == Some("server:current");
            match r {
                "CONTROL SERVER"
                | "IMPERSONATE ANY LOGIN"
                | "ALTER ANY LOGIN"
                | "UNSAFE ASSEMBLY"
                | "EXTERNAL ACCESS ASSEMBLY"
                | "ALTER ANY SERVER ROLE" => Critical,
                "IMPERSONATE" | "CONTROL" | "TAKE OWNERSHIP"
                    if resource_id.is_some_and(|id| id.starts_with(SERVER_PREFIX)) =>
                {
                    Critical
                }
                "CONTROL"
                | "TAKE OWNERSHIP"
                | "IMPERSONATE"
                | "UNMASK"
                | "ALTER ANY DATABASE"
                | "ADMINISTER BULK OPERATIONS"
                | "ADMINISTER DATABASE BULK OPERATIONS"
                | "CONNECT ANY DATABASE"
                | "SELECT ALL USER SECURABLES"
                | "SHUTDOWN"
                | "CREATE ANY DATABASE" => Elevated,
                "ALTER" if resource_id == Some(DATABASE_SCOPE) => Elevated,
                // Extended procedures reach the operating system.
                "EXECUTE" if resource_id.is_some_and(is_extended_procedure) => Elevated,
                _ if r.starts_with("ALTER ANY ") || (on_server && r.starts_with("ALTER ")) => {
                    Elevated
                }
                _ => None,
            }
        }
        Family::Postgres => match r {
            "SUPERUSER" => Critical,
            "CREATEROLE" | "REPLICATION" | "BYPASSRLS" | "CREATEDB" => Elevated,
            _ => None,
        },
        Family::MySql => {
            let global = resource_id == Some("*.*");
            match r {
                "SUPER"
                | "ALL PRIVILEGES"
                | "CREATE USER"
                | "SYSTEM_USER"
                | "GRANT OPTION"
                | "GRANT"
                | "FILE"
                | "SET_USER_ID"
                | "SET_ANY_DEFINER"
                | "ROLE_ADMIN"
                | "SYSTEM_VARIABLES_ADMIN"
                | "SET USER"
                    if global =>
                {
                    Critical
                }
                "ALL PRIVILEGES" | "GRANT OPTION" | "GRANT" | "PROXY" => Elevated,
                "SHUTDOWN" | "PROCESS" | "RELOAD" | "DROP" | "ALTER" | "SELECT" | "INSERT"
                | "UPDATE" | "DELETE" | "EXECUTE"
                    if global =>
                {
                    Elevated
                }
                _ if global && (r.ends_with("_ADMIN") || r.ends_with(" ADMIN")) => Elevated,
                _ => None,
            }
        }
        Family::Oracle => match r {
            "SYSDBA"
            | "SYSASM"
            | "SYSBACKUP"
            | "SYSDG"
            | "SYSKM"
            | "GRANT ANY PRIVILEGE"
            | "GRANT ANY ROLE"
            | "BECOME USER"
            | "ALTER USER"
            | "CREATE ANY PROCEDURE"
            | "EXECUTE ANY PROCEDURE" => Critical,
            "SYSOPER"
            | "ALTER SYSTEM"
            | "ALTER DATABASE"
            | "EXEMPT ACCESS POLICY"
            | "EXEMPT REDACTION POLICY"
            | "CREATE USER"
            | "DROP USER"
            | "AUDIT SYSTEM"
            | "CONNECT THROUGH"
            | "SELECT ANY DICTIONARY" => Elevated,
            _ if r.contains(" ANY ") => Elevated,
            _ => None,
        },
    }
}

fn is_extended_procedure(resource_id: &str) -> bool {
    resource_id.starts_with("other:")
        && resource_id
            .rsplit([':', '.'])
            .next()
            .is_some_and(|name| name.starts_with("xp_") || name.starts_with("sp_OA"))
}

fn role_elevation(family: Family, role_id: &str) -> Elevation {
    use Elevation::{Critical, Elevated, None};
    let role = role_id.to_ascii_lowercase();
    match family {
        Family::SqlServer => match role.as_str() {
            "server:sysadmin" | "server:securityadmin" => Critical,
            "server:serveradmin"
            | "server:setupadmin"
            | "server:processadmin"
            | "server:diskadmin"
            | "server:dbcreator"
            | "server:bulkadmin"
            | "db_owner"
            | "db_securityadmin"
            | "db_accessadmin"
            | "db_ddladmin"
            | "db_backupoperator" => Elevated,
            "server:##ms_loginmanager##" | "server:##ms_databasemanager##" => Elevated,
            _ => None,
        },
        Family::Postgres => match role.as_str() {
            "pg_execute_server_program"
            | "pg_write_server_files"
            | "pg_read_server_files"
            | "rds_superuser"
            | "azure_pg_admin"
            | "cloudsqlsuperuser"
            | "neon_superuser" => Critical,
            "pg_read_all_data"
            | "pg_write_all_data"
            | "pg_maintain"
            | "pg_signal_backend"
            | "pg_create_subscription" => Elevated,
            _ => None,
        },
        Family::MySql => None,
        Family::Oracle => match role.as_str() {
            "dba" | "imp_full_database" | "datapump_imp_full_database" => Critical,
            "exp_full_database"
            | "datapump_exp_full_database"
            | "select_catalog_role"
            | "execute_catalog_role"
            | "resource" => Elevated,
            _ => None,
        },
    }
}

/// How elevated each role is once its own rights and the roles above it are counted, and why.
fn role_elevations(
    family: Family,
    snap: &SecuritySnapshot,
    extras: &Extras,
) -> BTreeMap<String, (Elevation, String)> {
    let mut out: BTreeMap<String, (Elevation, String)> = BTreeMap::new();
    let raise = |out: &mut BTreeMap<String, (Elevation, String)>,
                 role: &str,
                 level: Elevation,
                 source: String| {
        let current = out.get(role).map_or(Elevation::None, |(l, _)| *l);
        if level > current {
            out.insert(role.to_string(), (level, source));
            return true;
        }
        false
    };
    for m in &snap.memberships {
        for id in [m.role.as_str(), m.member.as_str()] {
            raise(
                &mut out,
                id,
                role_elevation(family, id),
                short_name(family, id),
            );
        }
    }
    for g in snap.grants.iter().chain(&extras.grants) {
        if g.effect == Effect::Allow {
            let level = right_elevation(family, g.action.as_str(), Some(g.resource.as_str()));
            raise(&mut out, g.subject.as_str(), level, g.action.to_string());
        }
    }
    for (role, attributes) in &extras.attributes {
        for a in attributes {
            raise(&mut out, role, right_elevation(family, a, None), a.clone());
        }
    }
    // Each pass can only raise a level, and there are three, so this ends even with role cycles.
    loop {
        let mut changed = false;
        for m in &snap.memberships {
            if let Some((level, source)) = out.get(m.role.as_str()).cloned() {
                changed |= raise(&mut out, m.member.as_str(), level, source);
            }
        }
        if !changed {
            break;
        }
    }
    out
}

/// The name a person would recognise, without the adapter's id prefixes.
pub(super) fn short_name(family: Family, id: &str) -> String {
    if family == Family::SqlServer {
        match id {
            "server:current" => return "SERVER".to_string(),
            DATABASE_SCOPE => return "DATABASE".to_string(),
            _ => {}
        }
        if let Some(name) = id.strip_prefix(SERVER_PREFIX) {
            return name.to_string();
        }
        if let Some(name) = id.strip_prefix("principal:") {
            return format!("user {name}");
        }
    }
    if let Some(rest) = id.strip_prefix("other:") {
        return rest.replacen(':', " ", 1);
    }
    if family == Family::MySql
        && let Some((kind, name)) = id.split_once(':')
        && typed_routine_id(kind, name).is_some()
    {
        return format!("{kind} {name}");
    }
    if let Some(name) = id.strip_prefix("schema:") {
        return format!("schema {name}");
    }
    if let Some(name) = id.strip_prefix("database:") {
        return format!("database {name}");
    }
    id.to_string()
}

/// The adapter files Oracle system privileges under `SYSTEM`, which reads like that schema.
fn resource_name(family: Family, id: &str) -> String {
    if family == Family::Oracle && id == "SYSTEM" {
        return "DATABASE".to_string();
    }
    short_name(family, id)
}

fn is_system_account(family: Family, p: &Principal) -> bool {
    let name = p.display_name.to_ascii_lowercase();
    match family {
        Family::SqlServer => {
            name.starts_with("##ms_")
                || name.starts_with("nt service\\")
                || name.starts_with("nt authority\\")
                || matches!(name.as_str(), "sys" | "information_schema" | "dbo")
        }
        Family::Postgres => name.starts_with("pg_"),
        Family::MySql => matches!(
            name.split('@')
                .next()
                .unwrap_or("")
                .trim_matches(['\'', '`']),
            "mysql.sys" | "mysql.session" | "mysql.infoschema" | "mariadb.sys"
        ),
        // The Oracle adapter records ORACLE_MAINTAINED here for users and roles alike.
        Family::Oracle => p.attributes.is_fixed_role,
    }
}

/// Oracle locks an account for a time after failed sign-ins and says so in its status. The other
/// engines keep such locks out of the setting that switches an account off.
fn lock_ends_by_itself(family: Family, p: &Principal) -> bool {
    family == Family::Oracle
        && p.provenance
            .as_ref()
            .and_then(|x| x.raw_detail.as_deref())
            .is_some_and(|status| status.contains("LOCKED(TIMED)"))
}

fn is_account(p: &Principal) -> bool {
    matches!(
        p.kind,
        PrincipalKind::Login
            | PrincipalKind::DatabaseUser
            | PrincipalKind::Group
            | PrincipalKind::ServiceAccount
            | PrincipalKind::ManagedIdentity
            | PrincipalKind::ExternalIdentity
    )
}

pub(super) struct Context<'a> {
    pub server: &'a str,
    pub database: Option<&'a str>,
    pub family: Family,
    pub snap: &'a SecuritySnapshot,
    pub extras: &'a Extras,
}

pub(super) fn build(ctx: &Context<'_>) -> Built {
    let Context {
        family,
        snap,
        extras,
        ..
    } = *ctx;
    let elevations = role_elevations(family, snap, extras);
    let principals: HashMap<&str, &Principal> =
        snap.principals.iter().map(|p| (p.id.as_str(), p)).collect();
    let mut items: BTreeMap<String, AccessItem> = BTreeMap::new();
    let mut groups = BTreeSet::new();

    // Which accounts may connect: SQL Server spells that as a grant, folded into the account row.
    let connectors = connectors(family, snap);

    for p in &snap.principals {
        if p.kind == PrincipalKind::Group {
            groups.insert(p.display_name.clone());
        }
        if !is_account(p) || is_builtin(family, p, &connectors) {
            continue;
        }
        let mut item = ctx.item(
            AssignmentKind::Account,
            &principals,
            p.id.as_str(),
            ("CONNECT", "CONNECT"),
            None,
        );
        if family == Family::SqlServer {
            item.login = p
                .attributes
                .mapped_login
                .as_ref()
                .map(|l| short_name(family, l.as_str()));
            let (routes, known) = connection(ctx, p, &connectors);
            item.connection_unknown = !known;
            match routes {
                Some(routes) => item.connects_through = routes,
                None if known => {
                    item.flags.insert(AccountFlag::CannotConnect);
                }
                None => {}
            }
        }
        if family == Family::SqlServer && is_guest(p) {
            // Every login without a user of its own enters this database as guest.
            item.elevation = Elevation::Elevated;
            item.flags.remove(&AccountFlag::Orphaned);
        }
        for g in snap.grants.iter().filter(|g| {
            g.subject == p.id && g.effect == Effect::Allow && is_connect_grant(family, g)
        }) {
            item.add_grantor(g.grantor.as_ref());
            item.can_grant |= g.delegable;
        }
        insert(&mut items, item);
    }

    for m in &snap.memberships {
        let role = m.role.as_str();
        let mut item = ctx.item(
            AssignmentKind::RoleMembership,
            &principals,
            m.member.as_str(),
            (&short_name(family, role), role),
            None,
        );
        item.can_grant = m.options.admin_option;
        item.activation = activation(ctx, m);
        item.add_grantor(m.grantor.as_ref());
        let own = role_elevation(family, role);
        if let Some((level, source)) = elevations.get(role) {
            item.elevation = *level;
            if *level > own {
                item.elevation_source = Some(source.clone());
            }
        }
        insert(&mut items, item);
    }

    let owners: HashMap<&str, &str> = snap
        .resources
        .iter()
        .filter_map(|r| Some((r.id.as_str(), r.attributes.owner.as_ref()?.as_str())))
        .collect();
    let holds_everything = mysql_full_accounts(ctx);
    for subject in &holds_everything {
        let mut item = ctx.item(
            AssignmentKind::Permission,
            &principals,
            subject,
            (MYSQL_ALL, MYSQL_ALL),
            Some(MYSQL_GLOBAL),
        );
        item.elevation = Elevation::Critical;
        item.includes = snap
            .grants
            .iter()
            .chain(&extras.grants)
            .filter(|g| g.effect == Effect::Allow)
            .filter(|g| g.subject.as_str() == *subject && g.resource.as_str() == MYSQL_GLOBAL)
            .map(|g| g.action.as_str().to_ascii_uppercase())
            .filter(|right| !MYSQL_EVERY.contains(&right.as_str()))
            .collect();
        item.includes.sort();
        item.includes.dedup();
        item.can_grant = snap.grants.iter().any(|g| {
            g.subject.as_str() == *subject && g.resource.as_str() == MYSQL_GLOBAL && g.delegable
        });
        insert(&mut items, item);
    }
    for g in snap.grants.iter().chain(&extras.grants) {
        let subject = g.subject.as_str();
        if g.effect == Effect::Allow
            && g.resource.as_str() == MYSQL_GLOBAL
            && holds_everything.contains(subject)
        {
            continue;
        }
        // An unlisted subject means the accounts were not read; the account row is what is missing,
        // and a separate right would look like something new.
        let accounted = principals.get(subject).is_none_or(|p| is_account(p));
        if g.effect == Effect::Allow && is_connect_grant(family, g) && accounted {
            continue;
        }
        // PostgreSQL spells out the owner's own rights on every object; ownership has its own row.
        if family == Family::Postgres && owners.get(g.resource.as_str()) == Some(&subject) {
            continue;
        }
        let resource = resource_id(family, g);
        let mut item = ctx.item(
            AssignmentKind::Permission,
            &principals,
            subject,
            (g.action.as_str(), g.action.as_str()),
            Some(&resource),
        );
        item.add_grantor(g.grantor.as_ref());
        if family == Family::Postgres && !item.grantors.is_empty() {
            item.resource_owner = if resource.starts_with("database:") {
                extras.database_owner.clone()
            } else {
                owners.get(g.resource.as_str()).map(|o| (*o).to_string())
            };
        }
        item.columns = g.columns.clone();
        item.denied = g.effect != Effect::Allow;
        item.exception = is_exception(family, g);
        item.can_grant = g.delegable;
        item.elevation = right_elevation(family, g.action.as_str(), Some(g.resource.as_str()));
        // Access through guest or to everyone reaches people nobody listed.
        if subject.eq_ignore_ascii_case("guest") && family == Family::SqlServer {
            item.elevation = item.elevation.max(Elevation::Elevated);
        }
        insert(&mut items, item);
    }

    for (role, attributes) in &extras.attributes {
        for a in attributes {
            let mut item = ctx.item(AssignmentKind::Attribute, &principals, role, (a, a), None);
            item.elevation = right_elevation(family, a, None);
            insert(&mut items, item);
        }
    }

    for (owner, resource) in ownership(ctx) {
        let mut item = ctx.item(
            AssignmentKind::Ownership,
            &principals,
            &owner,
            ("OWNER", "OWNER"),
            Some(&resource),
        );
        item.elevation = Elevation::Elevated;
        insert(&mut items, item);
    }

    let (effective, effective_truncated) = effective(ctx);
    let (built_in, items): (Vec<_>, Vec<_>) = items
        .into_values()
        .partition(|i| ctx.extras.system_database && came_with_server(i, &ctx.extras.shipped));
    Built {
        items,
        built_in: built_in
            .into_iter()
            .map(|i| BuiltInRight {
                server: i.server,
                database: i.database,
                principal: i.principal,
                entitlement: if i.can_grant {
                    format!("{} WITH GRANT OPTION", i.entitlement)
                } else {
                    i.entitlement
                },
                resource: i.resource,
                denied: i.denied,
            })
            .collect(),
        effective,
        effective_truncated,
        groups,
        ambiguous: snap
            .principals
            .iter()
            .filter(|p| match family {
                // A login's display name has no prefix, so this is a user named like a login id.
                Family::SqlServer => {
                    p.id.as_str().starts_with(SERVER_PREFIX) && p.id.as_str() == p.display_name
                }
                Family::Postgres => {
                    p.kind != PrincipalKind::PublicPseudoRole
                        && p.id.as_str().eq_ignore_ascii_case("public")
                }
                Family::MySql | Family::Oracle => false,
            })
            .map(|p| p.display_name.clone())
            .collect(),
    }
}

/// PostgreSQL's own roles and those a cloud provider adds.
pub(super) fn is_provider_role(name: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "pg_", "rds", "cloudsql", "alloydb", "azure_", "neon_", "supabase",
    ];
    let name = name.to_lowercase();
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Roles and accounts SQL Server creates in `master`, `msdb` and its other own databases.
pub(super) fn is_shipped_principal(name: &str) -> bool {
    const SHIPPED: [&str; 28] = [
        "public",
        "guest",
        "dbo",
        "DatabaseMailUserRole",
        "MS_DataCollectorInternalUser",
        "MS_SSISServerCleanupJobUser",
        "PolicyAdministratorRole",
        "RSExecRole",
        "SQLAgentOperatorRole",
        "SQLAgentReaderRole",
        "SQLAgentUserRole",
        "ServerGroupAdministratorRole",
        "ServerGroupReaderRole",
        "TargetServersRole",
        "UtilityCMRReader",
        "UtilityIMRReader",
        "UtilityIMRWriter",
        "db_ssisadmin",
        "db_ssisltduser",
        "db_ssisoperator",
        "dc_admin",
        "dc_operator",
        "dc_proxy",
        "distributor_admin",
        "replmonitor",
        "db_owner",
        "db_datareader",
        "db_datawriter",
    ];
    name.starts_with("##MS_") || SHIPPED.contains(&name)
}

/// Who is in which role in a new server's own databases. `guest` in `db_owner` is not among them.
const SHIPPED_MEMBERS: [(&str, &str); 17] = [
    ("dbo", "db_owner"),
    ("SQLAgentReaderRole", "SQLAgentUserRole"),
    ("dc_operator", "SQLAgentUserRole"),
    ("MS_DataCollectorInternalUser", "SQLAgentUserRole"),
    ("SQLAgentOperatorRole", "SQLAgentReaderRole"),
    ("PolicyAdministratorRole", "SQLAgentOperatorRole"),
    ("dc_operator", "db_ssisltduser"),
    ("dc_proxy", "db_ssisltduser"),
    ("dc_operator", "db_ssisoperator"),
    ("dc_proxy", "db_ssisoperator"),
    ("MS_DataCollectorInternalUser", "db_ssisoperator"),
    ("dc_admin", "dc_operator"),
    ("MS_DataCollectorInternalUser", "dc_admin"),
    (
        "##MS_PolicyEventProcessingLogin##",
        "PolicyAdministratorRole",
    ),
    ("##MS_PolicyTsqlExecutionLogin##", "PolicyAdministratorRole"),
    ("ServerGroupAdministratorRole", "ServerGroupReaderRole"),
    ("UtilityIMRWriter", "UtilityIMRReader"),
];

/// What `public` may do on the objects in a new server's `master` and `msdb`.
fn is_public_default(right: &str, object: &str) -> bool {
    let name = object.rsplit('.').next().unwrap_or(object);
    let starts = |with: &[&str]| with.iter().any(|w| name.starts_with(w));
    match right {
        "SELECT" => starts(&[
            "autoadmin_backup_configuration_summary",
            "backupfile",
            "backupmedia",
            "backupset",
            "dm_hadr_automatic_seeding_history",
            "logmarkhistory",
            "restorefile",
            "restorehistory",
            "spt_",
            "suspect_pages",
            "sysdac_instances",
            "syspolicy_",
        ]),
        "EXECUTE" => starts(&[
            "fn_sysdac_",
            "fn_syspolicy_",
            "sp_sysdac_",
            "sp_sysutility_cag_create_db",
        ]),
        _ => false,
    }
}

/// Whether SQL Server set this up itself: its own role or account holds something on its own
/// object, or the few database rights every new server has. A right on anything else is access.
fn came_with_server(item: &AccessItem, shipped_objects: &BTreeSet<String>) -> bool {
    let Some(database) = item.database.as_deref() else {
        return false;
    };
    if item.kind == AssignmentKind::Ownership {
        let on = item.resource_id.as_deref().unwrap_or_default();
        // The roles in msdb each own a schema of their name.
        return item.principal.eq_ignore_ascii_case("sa") && on == format!("database:{database}")
            || is_shipped_principal(&item.principal) && on == format!("schema:{}", item.principal);
    }
    // Nothing it sets up may be passed on.
    let own_grant = item.kind != AssignmentKind::Account && item.can_grant;
    if !is_shipped_principal(&item.principal) || own_grant {
        return false;
    }
    match item.kind {
        AssignmentKind::Account => {
            item.principal != "guest" || matches!(database, "master" | "tempdb" | "msdb")
        }
        AssignmentKind::RoleMembership => {
            SHIPPED_MEMBERS.contains(&(item.principal.as_str(), item.entitlement_id.as_str()))
        }
        AssignmentKind::Permission => {
            let resource = item.resource_id.as_deref().unwrap_or_default();
            let on_shipped = shipped_objects.contains(resource)
                && match item.principal.as_str() {
                    "public" => is_public_default(&item.entitlement_id, resource),
                    // It holds nothing on a new server, and anyone who gets in can use it.
                    "guest" => false,
                    _ => true,
                };
            on_shipped
                || match (item.principal.as_str(), item.entitlement_id.as_str()) {
                    _ if resource.starts_with("other:xml schema collection:") => {
                        item.principal == "dc_admin"
                    }
                    ("dc_admin", _) => resource.starts_with("principal:"),
                    (
                        "public",
                        "VIEW ANY COLUMN ENCRYPTION KEY DEFINITION"
                        | "VIEW ANY COLUMN MASTER KEY DEFINITION",
                    ) => resource == DATABASE_SCOPE,
                    (name, "CONNECT" | "EXECUTE") if resource == DATABASE_SCOPE => {
                        name.starts_with("##MS_")
                    }
                    // Its one right on a system object, in master.
                    ("##MS_PolicyEventProcessingLogin##", "EXECUTE") => {
                        resource.starts_with("other:object or column:")
                    }
                    _ => false,
                }
        }
        AssignmentKind::Ownership | AssignmentKind::Attribute => false,
    }
}

/// Whether a SQL Server account gets in, by the engine's rules: CONNECT held directly, through a
/// role or public, or implied by a stronger right, unless a DENY stands against it. The routes
/// besides its own CONNECT, `None` when there is no way in, and whether all that decides this was
/// read.
fn connection(
    ctx: &Context<'_>,
    p: &Principal,
    connectors: &BTreeSet<&str>,
) -> (Option<Vec<ConnectRoute>>, bool) {
    let id = p.id.as_str();
    let on_server = id.starts_with(SERVER_PREFIX);
    let mut routes = BTreeSet::new();
    let mut denied = false;
    let mut over_deny = false;
    let mut visit = |who: &NativeId, server_wide: bool| {
        let closure = ctx.snap.membership_closure(who, &SessionContext::default());
        let mut holders: Vec<(&str, Option<String>)> = closure
            .active_roles
            .iter()
            .map(|holder| {
                // The role the account itself is in, which is what a person can take away.
                let first = closure
                    .active_paths
                    .get(holder)
                    .and_then(|paths| paths.first())
                    .and_then(|path| path.get(1))
                    .map(|r| r.as_str().to_string());
                (holder.as_str(), first)
            })
            .collect();
        let everyone = if server_wide {
            "server:public"
        } else {
            "public"
        };
        holders.push((everyone, Some(everyone.to_string())));
        for (holder, member_of) in holders {
            let route = |right: &str| ConnectRoute {
                right: right.to_string(),
                member_of: member_of.clone(),
                server_wide,
            };
            // What these roles may do is fixed and appears in no catalog.
            match holder.to_ascii_lowercase().as_str() {
                "server:sysadmin" => {
                    over_deny = true;
                    routes.insert(route("sysadmin"));
                }
                "db_owner" | "db_accessadmin" if !server_wide => {
                    routes.insert(route(holder));
                }
                _ => {}
            }
            for g in ctx
                .snap
                .grants
                .iter()
                .filter(|g| g.subject.as_str() == holder)
            {
                let right = g.action.as_str();
                let place = g.resource.as_str();
                let connects = if server_wide {
                    place == "server:current"
                        && (right == "CONTROL SERVER"
                            || right
                                == if on_server {
                                    "CONNECT SQL"
                                } else {
                                    "CONNECT ANY DATABASE"
                                })
                } else {
                    place == DATABASE_SCOPE
                        && matches!(right, "CONNECT" | "CONNECT REPLICATION" | "CONTROL")
                };
                if !connects {
                    continue;
                }
                if g.effect == Effect::Allow {
                    let own = holder == id && is_connect_grant(Family::SqlServer, g);
                    if !own {
                        routes.insert(route(right));
                    }
                } else if on_server || !server_wide {
                    denied = true;
                }
            }
        }
    };
    visit(&p.id, on_server);
    let login = p.attributes.mapped_login.as_ref().filter(|_| !on_server);
    if let Some(login) = login {
        visit(login, true);
    }
    let mut needed = vec![EvidenceCategory::RoleMemberships];
    if !on_server {
        needed.push(EvidenceCategory::ObjectPermissions);
    }
    if on_server || login.is_some() {
        needed.push(EvidenceCategory::ServerPermissions);
    }
    let known = needed.into_iter().all(|c| ctx.snap.category_complete(c));
    let blocked = (denied && !over_deny) || (routes.is_empty() && !connectors.contains(id));
    ((!blocked).then(|| routes.into_iter().collect()), known)
}

/// Which accounts may connect: SQL Server spells that as a grant.
fn connectors(family: Family, snap: &SecuritySnapshot) -> BTreeSet<&str> {
    snap.grants
        .iter()
        .filter(|g| g.effect == Effect::Allow && is_connect_grant(family, g))
        .map(|g| g.subject.as_str())
        .collect()
}

fn is_guest(p: &Principal) -> bool {
    p.id.as_str().eq_ignore_ascii_case("guest")
}

/// Users every SQL Server database has. `guest` is one until someone lets it connect. A login may
/// have any of these names.
fn is_builtin(family: Family, p: &Principal, connectors: &BTreeSet<&str>) -> bool {
    family == Family::SqlServer
        && !p.id.as_str().starts_with(SERVER_PREFIX)
        && is_builtin_user(&p.display_name)
        && !(is_guest(p) && connectors.contains(p.id.as_str()))
}

/// The snapshot's id, except that a MySQL routine says whether it is a function or a procedure.
fn resource_id(family: Family, g: &Grant) -> String {
    let id = g.resource.as_str();
    match &g.condition {
        Some(kind) if family == Family::MySql => typed_routine_id(kind, id),
        _ => None,
    }
    .unwrap_or_else(|| id.to_string())
}

pub(super) const MYSQL_ALL: &str = "ALL PRIVILEGES";
pub(super) const MYSQL_GLOBAL: &str = "*.*";

/// Every global privilege MySQL and MariaDB have in common.
pub(super) const MYSQL_EVERY: [&str; 28] = [
    "ALTER",
    "ALTER ROUTINE",
    "CREATE",
    "CREATE ROUTINE",
    "CREATE TABLESPACE",
    "CREATE TEMPORARY TABLES",
    "CREATE USER",
    "CREATE VIEW",
    "DELETE",
    "DROP",
    "EVENT",
    "EXECUTE",
    "FILE",
    "INDEX",
    "INSERT",
    "LOCK TABLES",
    "PROCESS",
    "REFERENCES",
    "RELOAD",
    "REPLICATION CLIENT",
    "REPLICATION SLAVE",
    "SELECT",
    "SHOW DATABASES",
    "SHOW VIEW",
    "SHUTDOWN",
    "SUPER",
    "TRIGGER",
    "UPDATE",
];

/// Accounts holding all of [`MYSQL_EVERY`]. `GRANT ALL` is stored
/// as some seventy separate privileges; a reviewer decides it once, so it is shown once. The
/// effective access list still names each privilege.
fn mysql_full_accounts<'a>(ctx: &Context<'a>) -> BTreeSet<&'a str> {
    if ctx.family != Family::MySql {
        return BTreeSet::new();
    }
    let mut held: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for g in &ctx.snap.grants {
        if g.effect == Effect::Allow && g.resource.as_str() == MYSQL_GLOBAL {
            held.entry(g.subject.as_str())
                .or_default()
                .insert(g.action.as_str().to_ascii_uppercase());
        }
    }
    held.retain(|_, rights| MYSQL_EVERY.iter().all(|r| rights.contains(*r)));
    held.into_keys().collect()
}

fn insert(items: &mut BTreeMap<String, AccessItem>, mut item: AccessItem) {
    item.key = item.compute_key();
    items
        .entry(item.key.clone())
        // The same right granted twice (by two grantors) is one row; keep the stronger form and both grantors.
        .and_modify(|e| e.add_grant(&item))
        .or_insert(item);
}

fn is_connect_grant(family: Family, g: &Grant) -> bool {
    match family {
        Family::SqlServer => matches!(
            (g.action.as_str(), g.resource.as_str()),
            ("CONNECT", DATABASE_SCOPE) | ("CONNECT SQL", "server:current")
        ),
        // USAGE on *.* is MySQL's spelling of "no privileges".
        Family::MySql => g.action.as_str() == "USAGE" && g.resource.as_str() == "*.*",
        Family::Postgres | Family::Oracle => false,
    }
}

/// SQL Server keeps a row when a column is revoked while the right on the table stays.
fn is_exception(family: Family, g: &Grant) -> bool {
    family == Family::SqlServer && g.effect == Effect::Revoke
}

/// What of `right` on `on` stays closed although it is held: columns revoked while the right on the
/// table stayed, from this account or a role it is in. `None` stands for every right, or the whole
/// database. SQL Server opens such a column again only for the same right on the table or on the
/// column itself, whoever holds it; rights on the schema, CONTROL and `db_owner` do not count.
fn taken_out(right: Option<&str>, on: Option<&str>, held: &[&Grant]) -> Vec<String> {
    let same = |a: &Grant, b: &Grant| a.action == b.action && a.resource == b.resource;
    let holes = || held.iter().filter(|g| g.effect == Effect::Revoke);
    let mut out: Vec<String> = holes()
        .filter(|hole| {
            let opened = held.iter().any(|g| {
                g.effect == Effect::Allow
                    && g.columns.is_empty()
                    && same(g, hole)
                    && !holes()
                        .any(|h| same(h, g) && h.subject == g.subject && h.grantor == g.grantor)
            });
            let table = hole.resource.as_str();
            let within =
                on.is_none_or(|on| on == table || on == DATABASE_SCOPE || is_in_schema(table, on));
            !opened && within && right.is_none_or(|r| r == hole.action.as_str() || r == "CONTROL")
        })
        .flat_map(|hole| {
            let is_same = on == Some(hole.resource.as_str()) && right == Some(hole.action.as_str());
            hole.columns.iter().map(move |c| {
                if is_same {
                    c.clone()
                } else {
                    format!("{} on {}.{c}", hole.action, hole.resource)
                }
            })
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Whether `sales.pay` lies in `schema:sales`.
pub(super) fn is_in_schema(object: &str, schema: &str) -> bool {
    schema
        .strip_prefix("schema:")
        .is_some_and(|s| object.split_once('.').is_some_and(|(name, _)| name == s))
}

fn activation(ctx: &Context<'_>, m: &Membership) -> Option<Activation> {
    let automatic = match ctx.family {
        Family::SqlServer => return None,
        // Before version 16 the member's own INHERIT decides for all its roles.
        Family::Postgres => {
            m.options.inherit
                && (ctx.snap.membership_inherit_per_grant()
                    || ctx
                        .snap
                        .principal(&m.member)
                        .is_none_or(|p| p.attributes.inherit_privileges))
        }
        Family::MySql | Family::Oracle => m.options.default_active,
    };
    Some(Activation {
        automatic,
        // Oracle also has roles that a package or a password switches on.
        by_switching: m.options.can_set_role || ctx.family == Family::Oracle,
    })
}

/// As the catalog spells them: in a case-sensitive database `DBO` is somebody else.
fn is_builtin_user(name: &str) -> bool {
    matches!(name, "dbo" | "guest" | "sys" | "INFORMATION_SCHEMA")
}

/// Every SQL Server database has a schema for each of its fixed roles, owned by that role.
fn is_fixed_role_schema(owner: &str, schema: &str) -> bool {
    const FIXED: [&str; 9] = [
        "db_accessadmin",
        "db_backupoperator",
        "db_datareader",
        "db_datawriter",
        "db_ddladmin",
        "db_denydatareader",
        "db_denydatawriter",
        "db_owner",
        "db_securityadmin",
    ];
    FIXED.contains(&owner) && schema.strip_prefix("schema:") == Some(owner)
}

impl AccessItem {
    fn add_grantor(&mut self, grantor: Option<&NativeId>) {
        if let Some(name) = grantor.map(|g| g.as_str().to_string())
            && !self.grantors.contains(&name)
        {
            self.grantors.push(name);
            self.grantors.sort();
        }
    }
}

/// Owners outside the engine's defaults, one row per schema or database rather than per object.
fn ownership(ctx: &Context<'_>) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    if let Some(owner) = &ctx.extras.database_owner {
        let database = ctx.database.unwrap_or_default();
        out.insert((owner.clone(), format!("database:{database}")));
    }
    // Every Oracle schema is owned by the user of the same name; MySQL objects have no owner.
    if matches!(ctx.family, Family::Oracle | Family::MySql) {
        return out;
    }
    let mut schema_owner: HashMap<&str, &str> = HashMap::new();
    for r in &ctx.snap.resources {
        if let Some(owner) = &r.attributes.owner
            && r.id.as_str().starts_with("schema:")
        {
            schema_owner.insert(r.id.as_str(), owner.as_str());
            let shipped = match ctx.family {
                Family::SqlServer => {
                    is_builtin_user(owner.as_str())
                        || is_fixed_role_schema(owner.as_str(), r.id.as_str())
                }
                // PostgreSQL lets nobody else use this prefix.
                _ => owner.as_str().starts_with("pg_"),
            };
            if !shipped {
                out.insert((owner.0.clone(), r.id.0.clone()));
            }
        }
    }
    for r in &ctx.snap.resources {
        let (Some(owner), Some(parent)) = (&r.attributes.owner, &r.parent) else {
            continue;
        };
        if parent.as_str().starts_with("schema:")
            && schema_owner.get(parent.as_str()) != Some(&owner.as_str())
            && !(ctx.family == Family::SqlServer && is_builtin_user(owner.as_str()))
        {
            out.insert((
                owner.0.clone(),
                format!("objects in {}", short_name(ctx.family, parent.as_str())),
            ));
        }
    }
    out
}

impl Context<'_> {
    /// Whether an assignment belongs to the server rather than to the database being read.
    fn server_wide(
        &self,
        kind: AssignmentKind,
        principal_id: &str,
        resource: Option<&str>,
    ) -> bool {
        match self.family {
            Family::SqlServer => is_server_side(self.family, principal_id),
            Family::MySql | Family::Oracle => true,
            // Roles, their attributes and memberships are shared by every PostgreSQL database.
            Family::Postgres => {
                resource.is_none()
                    && matches!(
                        kind,
                        AssignmentKind::Account
                            | AssignmentKind::RoleMembership
                            | AssignmentKind::Attribute
                    )
            }
        }
    }

    fn item(
        &self,
        kind: AssignmentKind,
        principals: &HashMap<&str, &Principal>,
        principal_id: &str,
        (entitlement, entitlement_id): (&str, &str),
        resource: Option<&str>,
    ) -> AccessItem {
        let principal = principals.get(principal_id);
        let mut flags = BTreeSet::new();
        let name = principal.map_or_else(
            || short_name(self.family, principal_id),
            |p| p.display_name.clone(),
        );
        if let Some(p) = principal {
            let a = &p.attributes;
            let checks = [
                // MySQL locks every role; only an account can be switched off.
                (
                    a.is_disabled && is_account(p) && !lock_ends_by_itself(self.family, p),
                    AccountFlag::Disabled,
                ),
                (
                    a.is_disabled && lock_ends_by_itself(self.family, p),
                    AccountFlag::TemporarilyLocked,
                ),
                (a.is_orphaned, AccountFlag::Orphaned),
                (is_system_account(self.family, p), AccountFlag::System),
                (p.kind == PrincipalKind::Group, AccountFlag::DirectoryGroup),
                (self.extras.stale.contains(principal_id), AccountFlag::Stale),
                (
                    self.extras.expired.contains(principal_id),
                    AccountFlag::Expired,
                ),
            ];
            flags.extend(checks.iter().filter(|(on, _)| *on).map(|(_, f)| *f));
        }
        if principal.is_some_and(|p| p.kind == PrincipalKind::PublicPseudoRole)
            || principal_id.eq_ignore_ascii_case("public")
            || self.family == Family::SqlServer && principal_id == "server:public"
        {
            flags.insert(AccountFlag::Public);
        }
        AccessItem {
            key: String::new(),
            server: self.server.to_string(),
            database: if self.server_wide(kind, principal_id, resource) {
                None
            } else {
                self.database.map(str::to_string)
            },
            kind,
            principal: name,
            principal_id: principal_id.to_string(),
            principal_kind: match principal {
                Some(p) => p.kind,
                // A SQL Server database is owned by a login, which its own catalog does not list.
                None if kind == AssignmentKind::Ownership && self.family == Family::SqlServer => {
                    PrincipalKind::Login
                }
                None => PrincipalKind::Role,
            },
            entitlement: entitlement.to_string(),
            entitlement_id: entitlement_id.to_string(),
            resource: resource.map(|r| resource_name(self.family, r)),
            resource_id: resource.map(str::to_string),
            columns: Vec::new(),
            denied: false,
            exception: false,
            activation: None,
            includes: Vec::new(),
            can_grant: false,
            elevation: Elevation::None,
            elevation_source: None,
            flags,
            facts: self
                .extras
                .facts
                .get(principal_id)
                .cloned()
                .unwrap_or_default(),
            grantors: Vec::new(),
            resource_owner: None,
            login: None,
            connects_through: Vec::new(),
            connection_unknown: false,
        }
    }
}

/// Every right each account ends up with, through any chain of roles.
fn effective(ctx: &Context<'_>) -> (Vec<EffectiveAccess>, bool) {
    let snap = ctx.snap;
    let adapter = adapter_for(snap.database_type);
    let session = SessionContext::default();
    let mut grants_of: HashMap<&str, Vec<&Grant>> = HashMap::new();
    for g in snap.grants.iter().chain(&ctx.extras.grants) {
        grants_of.entry(g.subject.as_str()).or_default().push(g);
    }
    let names: HashMap<&str, &str> = snap
        .principals
        .iter()
        .map(|p| (p.id.as_str(), p.display_name.as_str()))
        .collect();
    let name_of = |id: &NativeId| {
        names
            .get(id.as_str())
            .map_or_else(|| short_name(ctx.family, id.as_str()), |n| (*n).to_string())
    };

    let mut out: BTreeSet<EffectiveAccess> = BTreeSet::new();
    let connectors = connectors(ctx.family, snap);
    for p in snap.principals.iter().filter(|p| is_account(p)) {
        if is_builtin(ctx.family, p, &connectors)
            || ctx.extras.system_database && is_shipped_principal(&p.display_name)
        {
            continue;
        }
        // A login and its database user are one person: rows carry the login's name.
        let who = p
            .attributes
            .mapped_login
            .as_ref()
            .map_or_else(|| p.display_name.clone(), &name_of);
        let closure = snap.membership_closure(&p.id, &session);
        let holders = closure
            .active_roles
            .iter()
            .map(|r| (r, true))
            .chain(closure.activatable_roles.iter().map(|r| (r, false)));
        let subject_has_deny = closure.active_roles.iter().any(|r| {
            grants_of.get(r.as_str()).is_some_and(|gs| {
                gs.iter()
                    .any(|g| g.effect != Effect::Allow && !is_exception(ctx.family, g))
            })
        });
        if ctx.family == Family::SqlServer && is_guest(p) {
            // Other accounts have a row in the assignments that says they connect. What guest
            // gives is access for everyone else, so it belongs here as well.
            out.insert(ctx.effective_row(
                &who,
                p.id.as_str(),
                "CONNECT",
                None,
                &[],
                std::slice::from_ref(&who),
                "ALLOWED",
                AssignmentKind::Account,
            ));
        }
        let held: Vec<&Grant> = closure
            .active_roles
            .iter()
            .filter_map(|r| grants_of.get(r.as_str()))
            .flatten()
            .copied()
            .collect();
        let has_holes = held.iter().any(|g| is_exception(ctx.family, g));
        for (holder, active) in holders {
            let via: Vec<String> = closure
                .active_paths
                .get(holder)
                .and_then(|paths| paths.first())
                .map_or_else(
                    || vec![who.clone(), name_of(holder)],
                    |path| path.iter().map(&name_of).collect(),
                );
            let mut via = via;
            if let Some(first) = via.first_mut() {
                first.clone_from(&who);
            }
            let verdict = if active { "ALLOWED" } else { "CONDITIONAL" };
            if holder != &p.id {
                let mut row = ctx.effective_row(
                    &who,
                    holder.as_str(),
                    &name_of(holder),
                    None,
                    &[],
                    &via[..via.len() - 1],
                    verdict,
                    AssignmentKind::RoleMembership,
                );
                if has_holes {
                    row.except = match holder.as_str() {
                        "db_owner" => taken_out(None, None, &held),
                        "db_datareader" => taken_out(Some("SELECT"), None, &held),
                        "db_datawriter" => taken_out(Some("UPDATE"), None, &held),
                        _ => Vec::new(),
                    };
                }
                out.insert(row);
            }
            for g in grants_of.get(holder.as_str()).into_iter().flatten() {
                if g.effect != Effect::Allow || is_connect_grant(ctx.family, g) {
                    continue;
                }
                let verdict = if active && subject_has_deny {
                    resolve(adapter.as_ref(), snap, &p.id, g)
                } else {
                    verdict
                };
                let mut row = ctx.effective_row(
                    &who,
                    holder.as_str(),
                    g.action.as_str(),
                    Some(&resource_id(ctx.family, g)),
                    &g.columns,
                    &via,
                    verdict,
                    AssignmentKind::Permission,
                );
                if has_holes && g.columns.is_empty() && !is_server_side(ctx.family, holder.as_str())
                {
                    row.except =
                        taken_out(Some(g.action.as_str()), Some(g.resource.as_str()), &held);
                }
                out.insert(row);
                if out.len() >= MAX_EFFECTIVE_ROWS {
                    return (out.into_iter().collect(), true);
                }
            }
        }
    }
    (out.into_iter().collect(), false)
}

/// Lets the engine's own rules decide when a DENY is in play.
fn resolve(
    adapter: &dyn SecurityAdapter,
    snap: &SecuritySnapshot,
    who: &NativeId,
    g: &Grant,
) -> &'static str {
    let mut request = AccessRequest::new(
        who.clone(),
        g.resource.clone(),
        NativeAction::new(g.action.as_str()),
    );
    if let Some(column) = g.columns.first() {
        request = request.with_column(column.clone());
    }
    match adapter.evaluate(snap, &request).authorization {
        Outcome::NotApplicable | Outcome::Error => Outcome::Unknown.code(),
        outcome => outcome.code(),
    }
}

impl Context<'_> {
    #[allow(clippy::too_many_arguments)]
    fn effective_row(
        &self,
        who: &str,
        holder: &str,
        entitlement: &str,
        resource: Option<&str>,
        columns: &[String],
        via: &[String],
        verdict: &str,
        kind: AssignmentKind,
    ) -> EffectiveAccess {
        EffectiveAccess {
            server: self.server.to_string(),
            database: if self.server_wide(kind, holder, resource) {
                None
            } else {
                self.database.map(str::to_string)
            },
            principal: who.to_string(),
            entitlement: entitlement.to_string(),
            resource: resource.map(|r| resource_name(self.family, r)),
            columns: columns.to_vec(),
            except: Vec::new(),
            via: via.to_vec(),
            verdict: verdict.to_string(),
        }
    }
}

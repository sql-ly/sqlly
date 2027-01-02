use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::OnceLock;

use async_trait::async_trait;
use sqlly_core::{ConnectionProfile, DatabaseType};
use uuid::Uuid;

use crate::query::QueryExecutor;

use super::{
    CancelToken, ChangeScript, DiscoveryScope, ProbeError, ProbeKind, ProbePlan, SecurityAdapter,
    UnsupportedChange, cell_bool_flag, cell_str, quote_tsql_ident, quote_tsql_nvarchar,
    quote_tsql_parts, resource_name_parts, run_discovery_query,
};
use crate::security_simulator::core::{
    AccessRequest, CapabilityId, CapabilitySet, CapabilityStatus, CatalogProvenance,
    CompletenessGap, DataOutcome, Decision, Effect, EngineVersion, Evidence, EvidenceCategory,
    EvidenceCompleteness, ExecutionSecurityMode, Grant, GrantPath, IdentityMapping,
    IdentityMappingKind, MaskKind, MaskingRule, Membership, MembershipOptions, NativeAction,
    NativeId, Outcome, PolicyCommand, PolicyModality, PolicyRule, PrerequisiteStatus, Principal,
    PrincipalAttributes, PrincipalKind, RejectedPath, Resource, ResourceAttributes, ResourceKind,
    SecuritySnapshot, SessionContext, SimText, SqlServerPredicateKind, VerificationLevel,
};
use crate::security_simulator::scenarios::HypotheticalChange;

/// Resource id for database-scoped grants (`GRANT SELECT TO x`).
const DATABASE_SCOPE: &str = "database:current";
/// Resource id for server-scoped grants (`GRANT CONTROL SERVER TO x`).
const SERVER_SCOPE: &str = "server:current";
/// Prefix for server principals (logins and server roles); also the resource id of a login.
const SERVER_PREFIX: &str = "server:";
/// Prefix for database principals used as securables (`GRANT IMPERSONATE ON USER::x`).
const PRINCIPAL_PREFIX: &str = "principal:";
/// Ownership-chain recursion bound; deeper chains report UNKNOWN.
const MAX_CHAIN_DEPTH: usize = 32;

pub struct SqlServerSecurityAdapter {
    database_type: DatabaseType,
}

impl SqlServerSecurityAdapter {
    pub fn new(database_type: DatabaseType) -> Self {
        Self { database_type }
    }

    fn is_azure_sql_db(&self, version: &EngineVersion) -> bool {
        self.database_type == DatabaseType::AzureSqlDatabase
            || version.is_managed_cloud
            || version
                .edition
                .as_deref()
                .is_some_and(|e| e.to_ascii_lowercase().contains("sql azure"))
    }
}

/// Securable classes from `sys.fn_builtin_permissions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SecClass {
    Object,
    Schema,
    Database,
    Server,
    User,
    Role,
    Login,
}

impl SecClass {
    fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "OBJECT" => Self::Object,
            "SCHEMA" => Self::Schema,
            "DATABASE" => Self::Database,
            "SERVER" => Self::Server,
            "USER" => Self::User,
            "ROLE" => Self::Role,
            "LOGIN" => Self::Login,
            _ => return None,
        })
    }
}

/// `(class, permission, covering permission, parent class, parent covering permission)`
/// rows copied from `sys.fn_builtin_permissions(DEFAULT)` on SQL Server 2022.
const PERMISSION_HIERARCHY: &[(&str, &str, &str, &str, &str)] = &[
    (
        "DATABASE",
        "ADMINISTER DATABASE BULK OPERATIONS",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER",
        "CONTROL",
        "SERVER",
        "ALTER ANY DATABASE",
    ),
    (
        "DATABASE",
        "ALTER ANY APPLICATION ROLE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY ASSEMBLY",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY ASYMMETRIC KEY",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY CERTIFICATE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY COLUMN ENCRYPTION KEY",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY COLUMN MASTER KEY",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY CONTRACT",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY DATABASE AUDIT",
        "ALTER",
        "SERVER",
        "ALTER ANY SERVER AUDIT",
    ),
    (
        "DATABASE",
        "ALTER ANY DATABASE DDL TRIGGER",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY DATABASE EVENT NOTIFICATION",
        "ALTER",
        "SERVER",
        "ALTER ANY EVENT NOTIFICATION",
    ),
    (
        "DATABASE",
        "ALTER ANY DATABASE EVENT SESSION",
        "ALTER",
        "SERVER",
        "ALTER ANY EVENT SESSION",
    ),
    (
        "DATABASE",
        "ALTER ANY DATABASE SCOPED CONFIGURATION",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY DATASPACE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY EXTERNAL DATA SOURCE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY EXTERNAL FILE FORMAT",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY FULLTEXT CATALOG",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY MASK",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY MESSAGE TYPE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY REMOTE SERVICE BINDING",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY ROLE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY ROUTE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY SCHEMA",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY SECURITY POLICY",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY SENSITIVITY CLASSIFICATION",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY SERVICE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY SYMMETRIC KEY",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "ALTER ANY USER",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "AUTHENTICATE",
        "CONTROL",
        "SERVER",
        "AUTHENTICATE SERVER",
    ),
    (
        "DATABASE",
        "BACKUP DATABASE",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "BACKUP LOG",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CHECKPOINT",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CONNECT",
        "CONNECT REPLICATION",
        "SERVER",
        "CONNECT ANY DATABASE",
    ),
    (
        "DATABASE",
        "CONNECT REPLICATION",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    ("DATABASE", "CONTROL", "", "SERVER", "CONTROL SERVER"),
    (
        "DATABASE",
        "CREATE AGGREGATE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE ASSEMBLY",
        "ALTER ANY ASSEMBLY",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE ASYMMETRIC KEY",
        "ALTER ANY ASYMMETRIC KEY",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE CERTIFICATE",
        "ALTER ANY CERTIFICATE",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE CONTRACT",
        "ALTER ANY CONTRACT",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE DATABASE",
        "",
        "SERVER",
        "CREATE ANY DATABASE",
    ),
    (
        "DATABASE",
        "CREATE DEFAULT",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE FULLTEXT CATALOG",
        "ALTER ANY FULLTEXT CATALOG",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE FUNCTION",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE MESSAGE TYPE",
        "ALTER ANY MESSAGE TYPE",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE PROCEDURE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE QUEUE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE ROLE",
        "ALTER ANY ROLE",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE ROUTE",
        "ALTER ANY ROUTE",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE RULE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE SCHEMA",
        "ALTER ANY SCHEMA",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE SERVICE",
        "ALTER ANY SERVICE",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE SYMMETRIC KEY",
        "ALTER ANY SYMMETRIC KEY",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE SYNONYM",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE TABLE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE TYPE",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE USER",
        "ALTER ANY USER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE VIEW",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    (
        "DATABASE",
        "CREATE XML SCHEMA COLLECTION",
        "ALTER",
        "SERVER",
        "CONTROL SERVER",
    ),
    ("DATABASE", "DELETE", "CONTROL", "SERVER", "CONTROL SERVER"),
    ("DATABASE", "EXECUTE", "CONTROL", "SERVER", "CONTROL SERVER"),
    ("DATABASE", "INSERT", "CONTROL", "SERVER", "CONTROL SERVER"),
    (
        "DATABASE",
        "KILL DATABASE CONNECTION",
        "CONTROL",
        "SERVER",
        "ALTER ANY CONNECTION",
    ),
    (
        "DATABASE",
        "REFERENCES",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    ("DATABASE", "SELECT", "CONTROL", "SERVER", "CONTROL SERVER"),
    ("DATABASE", "SHOWPLAN", "CONTROL", "SERVER", "ALTER TRACE"),
    (
        "DATABASE",
        "TAKE OWNERSHIP",
        "CONTROL",
        "SERVER",
        "CONTROL SERVER",
    ),
    ("DATABASE", "UNMASK", "CONTROL", "SERVER", "CONTROL SERVER"),
    ("DATABASE", "UPDATE", "CONTROL", "SERVER", "CONTROL SERVER"),
    (
        "DATABASE",
        "VIEW DATABASE PERFORMANCE STATE",
        "VIEW DATABASE STATE",
        "SERVER",
        "VIEW SERVER PERFORMANCE STATE",
    ),
    (
        "DATABASE",
        "VIEW DATABASE SECURITY STATE",
        "VIEW DATABASE STATE",
        "SERVER",
        "VIEW SERVER SECURITY STATE",
    ),
    (
        "DATABASE",
        "VIEW DATABASE STATE",
        "CONTROL",
        "SERVER",
        "VIEW SERVER STATE",
    ),
    (
        "DATABASE",
        "VIEW DEFINITION",
        "CONTROL",
        "SERVER",
        "VIEW ANY DEFINITION",
    ),
    (
        "DATABASE",
        "VIEW PERFORMANCE DEFINITION",
        "VIEW DEFINITION",
        "SERVER",
        "VIEW ANY PERFORMANCE DEFINITION",
    ),
    (
        "DATABASE",
        "VIEW SECURITY DEFINITION",
        "VIEW DEFINITION",
        "SERVER",
        "VIEW ANY SECURITY DEFINITION",
    ),
    ("LOGIN", "ALTER", "CONTROL", "SERVER", "ALTER ANY LOGIN"),
    ("LOGIN", "CONTROL", "", "SERVER", "CONTROL SERVER"),
    (
        "LOGIN",
        "IMPERSONATE",
        "CONTROL",
        "SERVER",
        "IMPERSONATE ANY LOGIN",
    ),
    (
        "LOGIN",
        "VIEW DEFINITION",
        "CONTROL",
        "SERVER",
        "VIEW ANY DEFINITION",
    ),
    ("OBJECT", "ALTER", "CONTROL", "SCHEMA", "ALTER"),
    ("OBJECT", "CONTROL", "", "SCHEMA", "CONTROL"),
    ("OBJECT", "DELETE", "CONTROL", "SCHEMA", "DELETE"),
    ("OBJECT", "EXECUTE", "CONTROL", "SCHEMA", "EXECUTE"),
    ("OBJECT", "INSERT", "CONTROL", "SCHEMA", "INSERT"),
    ("OBJECT", "RECEIVE", "CONTROL", "SCHEMA", "CONTROL"),
    ("OBJECT", "REFERENCES", "CONTROL", "SCHEMA", "REFERENCES"),
    ("OBJECT", "SELECT", "RECEIVE", "SCHEMA", "SELECT"),
    ("OBJECT", "TAKE OWNERSHIP", "CONTROL", "SCHEMA", "CONTROL"),
    ("OBJECT", "UNMASK", "CONTROL", "SCHEMA", "UNMASK"),
    ("OBJECT", "UPDATE", "CONTROL", "SCHEMA", "UPDATE"),
    (
        "OBJECT",
        "VIEW CHANGE TRACKING",
        "CONTROL",
        "SCHEMA",
        "VIEW CHANGE TRACKING",
    ),
    (
        "OBJECT",
        "VIEW DEFINITION",
        "CONTROL",
        "SCHEMA",
        "VIEW DEFINITION",
    ),
    ("ROLE", "ALTER", "CONTROL", "DATABASE", "ALTER ANY ROLE"),
    ("ROLE", "CONTROL", "", "DATABASE", "CONTROL"),
    ("ROLE", "TAKE OWNERSHIP", "CONTROL", "DATABASE", "CONTROL"),
    (
        "ROLE",
        "VIEW DEFINITION",
        "CONTROL",
        "DATABASE",
        "VIEW DEFINITION",
    ),
    ("SCHEMA", "ALTER", "CONTROL", "DATABASE", "ALTER ANY SCHEMA"),
    ("SCHEMA", "CONTROL", "", "DATABASE", "CONTROL"),
    ("SCHEMA", "CREATE SEQUENCE", "ALTER", "DATABASE", "CONTROL"),
    ("SCHEMA", "DELETE", "CONTROL", "DATABASE", "DELETE"),
    ("SCHEMA", "EXECUTE", "CONTROL", "DATABASE", "EXECUTE"),
    ("SCHEMA", "INSERT", "CONTROL", "DATABASE", "INSERT"),
    ("SCHEMA", "REFERENCES", "CONTROL", "DATABASE", "REFERENCES"),
    ("SCHEMA", "SELECT", "CONTROL", "DATABASE", "SELECT"),
    ("SCHEMA", "TAKE OWNERSHIP", "CONTROL", "DATABASE", "CONTROL"),
    ("SCHEMA", "UNMASK", "CONTROL", "DATABASE", "UNMASK"),
    ("SCHEMA", "UPDATE", "CONTROL", "DATABASE", "UPDATE"),
    (
        "SCHEMA",
        "VIEW CHANGE TRACKING",
        "CONTROL",
        "DATABASE",
        "CONTROL",
    ),
    (
        "SCHEMA",
        "VIEW DEFINITION",
        "CONTROL",
        "DATABASE",
        "VIEW DEFINITION",
    ),
    ("SERVER", "ALTER ANY CONNECTION", "CONTROL SERVER", "", ""),
    ("SERVER", "ALTER ANY DATABASE", "CONTROL SERVER", "", ""),
    ("SERVER", "ALTER ANY LOGIN", "CONTROL SERVER", "", ""),
    ("SERVER", "ALTER SERVER STATE", "CONTROL SERVER", "", ""),
    ("SERVER", "CONNECT ANY DATABASE", "CONTROL SERVER", "", ""),
    ("SERVER", "CONNECT SQL", "CONTROL SERVER", "", ""),
    ("SERVER", "CONTROL SERVER", "", "", ""),
    (
        "SERVER",
        "CREATE ANY DATABASE",
        "ALTER ANY DATABASE",
        "",
        "",
    ),
    ("SERVER", "CREATE LOGIN", "ALTER ANY LOGIN", "", ""),
    ("SERVER", "IMPERSONATE ANY LOGIN", "CONTROL SERVER", "", ""),
    (
        "SERVER",
        "SELECT ALL USER SECURABLES",
        "CONTROL SERVER",
        "",
        "",
    ),
    ("SERVER", "VIEW ANY DATABASE", "VIEW ANY DEFINITION", "", ""),
    ("SERVER", "VIEW ANY DEFINITION", "CONTROL SERVER", "", ""),
    (
        "SERVER",
        "VIEW ANY PERFORMANCE DEFINITION",
        "VIEW ANY DEFINITION",
        "",
        "",
    ),
    (
        "SERVER",
        "VIEW ANY SECURITY DEFINITION",
        "VIEW ANY DEFINITION",
        "",
        "",
    ),
    (
        "SERVER",
        "VIEW SERVER PERFORMANCE STATE",
        "VIEW SERVER STATE",
        "",
        "",
    ),
    (
        "SERVER",
        "VIEW SERVER SECURITY STATE",
        "VIEW SERVER STATE",
        "",
        "",
    ),
    ("SERVER", "VIEW SERVER STATE", "ALTER SERVER STATE", "", ""),
    ("USER", "ALTER", "CONTROL", "DATABASE", "ALTER ANY USER"),
    ("USER", "CONTROL", "", "DATABASE", "CONTROL"),
    ("USER", "IMPERSONATE", "CONTROL", "", ""),
    (
        "USER",
        "VIEW DEFINITION",
        "CONTROL",
        "DATABASE",
        "VIEW DEFINITION",
    ),
];

type ClassPerm = (SecClass, String);

fn hierarchy_index() -> &'static BTreeMap<ClassPerm, Vec<ClassPerm>> {
    static INDEX: OnceLock<BTreeMap<ClassPerm, Vec<ClassPerm>>> = OnceLock::new();
    INDEX.get_or_init(|| {
        let mut map: BTreeMap<ClassPerm, Vec<ClassPerm>> = BTreeMap::new();
        for (class, perm, covering, parent_class, parent_covering) in PERMISSION_HIERARCHY {
            let Some(class) = SecClass::from_code(class) else {
                continue;
            };
            let entry = map.entry((class, (*perm).to_string())).or_default();
            if !covering.is_empty() {
                entry.push((class, (*covering).to_string()));
            }
            if let Some(parent) = SecClass::from_code(parent_class)
                && !parent_covering.is_empty()
            {
                entry.push((parent, (*parent_covering).to_string()));
            }
        }
        // SELECT ALL USER SECURABLES grants (and, when denied, blocks) data reads in every
        // database the login can connect to, without being in the builtin parent chain.
        map.entry((SecClass::Database, "SELECT".to_string()))
            .or_default()
            .push((SecClass::Server, "SELECT ALL USER SECURABLES".to_string()));
        map
    })
}

/// Every `(class, permission)` whose GRANT or DENY reaches `perm` on `class`, itself included.
fn covering_permissions(class: SecClass, perm: &str) -> BTreeSet<ClassPerm> {
    let index = hierarchy_index();
    let mut out = BTreeSet::new();
    let mut queue = VecDeque::from([(class, perm.to_string())]);
    while let Some(node) = queue.pop_front() {
        if !out.insert(node.clone()) {
            continue;
        }
        let parents = match index.get(&node) {
            Some(p) => p.clone(),
            None => {
                // Unknown permission: CONTROL (or CONTROL SERVER) always covers it.
                let (c, p) = &node;
                match c {
                    SecClass::Server if p != "CONTROL SERVER" => {
                        vec![(SecClass::Server, "CONTROL SERVER".to_string())]
                    }
                    SecClass::Server => Vec::new(),
                    _ if p != "CONTROL" => vec![(*c, "CONTROL".to_string())],
                    _ => Vec::new(),
                }
            }
        };
        queue.extend(parents);
    }
    out
}

/// Implicit permissions of fixed database roles, expressed as database-scope rows.
fn fixed_database_role_rows(role: &str) -> &'static [(&'static str, Effect)] {
    match role.to_ascii_lowercase().as_str() {
        "db_owner" => &[("CONTROL", Effect::Allow)],
        "db_datareader" => &[("SELECT", Effect::Allow)],
        "db_datawriter" => &[
            ("INSERT", Effect::Allow),
            ("UPDATE", Effect::Allow),
            ("DELETE", Effect::Allow),
        ],
        "db_denydatareader" => &[("SELECT", Effect::Deny)],
        "db_denydatawriter" => &[
            ("INSERT", Effect::Deny),
            ("UPDATE", Effect::Deny),
            ("DELETE", Effect::Deny),
        ],
        "db_ddladmin" => &[
            ("ALTER ANY SCHEMA", Effect::Allow),
            ("CREATE TABLE", Effect::Allow),
            ("CREATE VIEW", Effect::Allow),
            ("CREATE PROCEDURE", Effect::Allow),
            ("CREATE FUNCTION", Effect::Allow),
            ("CREATE TYPE", Effect::Allow),
            ("CREATE SYNONYM", Effect::Allow),
            ("REFERENCES", Effect::Allow),
        ],
        "db_securityadmin" => &[
            ("ALTER ANY ROLE", Effect::Allow),
            ("ALTER ANY APPLICATION ROLE", Effect::Allow),
            ("CREATE SCHEMA", Effect::Allow),
            ("VIEW DEFINITION", Effect::Allow),
        ],
        "db_accessadmin" => &[
            ("ALTER ANY USER", Effect::Allow),
            ("CREATE SCHEMA", Effect::Allow),
        ],
        "db_backupoperator" => &[
            ("BACKUP DATABASE", Effect::Allow),
            ("BACKUP LOG", Effect::Allow),
            ("CHECKPOINT", Effect::Allow),
        ],
        _ => &[],
    }
}

/// Implicit permissions of fixed server roles other than sysadmin (which bypasses checks).
fn fixed_server_role_rows(role: &str) -> &'static [&'static str] {
    match role.to_ascii_lowercase().as_str() {
        "securityadmin" => &["ALTER ANY LOGIN"],
        "serveradmin" => &[
            "ALTER SETTINGS",
            "ALTER RESOURCES",
            "ALTER SERVER STATE",
            "SHUTDOWN",
        ],
        "processadmin" => &["ALTER ANY CONNECTION", "ALTER SERVER STATE"],
        "setupadmin" => &["ALTER ANY LINKED SERVER"],
        "bulkadmin" => &["ADMINISTER BULK OPERATIONS"],
        "diskadmin" => &["ALTER RESOURCES"],
        "dbcreator" => &["ALTER ANY DATABASE"],
        "##ms_databaseconnector##" => &["CONNECT ANY DATABASE"],
        "##ms_databasemanager##" => &["CREATE ANY DATABASE", "ALTER ANY DATABASE"],
        "##ms_definitionreader##" => &["VIEW ANY DATABASE", "VIEW ANY DEFINITION"],
        "##ms_loginmanager##" => &["ALTER ANY LOGIN"],
        "##ms_securitydefinitionreader##" => &["VIEW ANY SECURITY DEFINITION"],
        "##ms_serverstatereader##" => &["VIEW SERVER STATE"],
        "##ms_serverstatemanager##" => &["ALTER SERVER STATE"],
        "##ms_performancedefinitionreader##" => &["VIEW ANY PERFORMANCE DEFINITION"],
        "##ms_serverperformancestatereader##" => &["VIEW SERVER PERFORMANCE STATE"],
        "##ms_serversecuritystatereader##" => &["VIEW SERVER SECURITY STATE"],
        _ => &[],
    }
}

/// Every principal, active role, and server-level token that takes part in a permission check.
struct Subjects {
    db: Vec<NativeId>,
    server: Vec<NativeId>,
    chains: BTreeMap<NativeId, Vec<NativeId>>,
}

impl Subjects {
    fn contains(&self, id: &NativeId) -> bool {
        self.db
            .iter()
            .chain(self.server.iter())
            .any(|s| s.as_str().eq_ignore_ascii_case(id.as_str()))
    }

    fn chain_for(&self, subject: &NativeId, fallback_root: &NativeId) -> Vec<NativeId> {
        self.chains
            .get(subject)
            .cloned()
            .unwrap_or_else(|| vec![fallback_root.clone(), subject.clone()])
    }
}

/// A permission row: a catalog grant, or one implied by a fixed role or schema ownership.
struct PermRow {
    subject: NativeId,
    resource: NativeId,
    class: SecClass,
    action_up: String,
    columns: Vec<String>,
    effect: Effect,
    delegable: bool,
    implicit: bool,
    source: Option<String>,
}

/// Columns revoked while the right on the table stayed. SQL Server opens them again only for the
/// same right on the table or the column itself, whoever holds it: a right on the schema, CONTROL
/// or a fixed role such as `db_owner` does not.
fn closed_columns(
    snapshot: &SecuritySnapshot,
    subjects: &Subjects,
    table: &NativeId,
    action_up: &str,
) -> Vec<String> {
    let grants = || {
        snapshot.grants.iter().filter(|g| {
            g.resource == *table
                && g.action.as_str().trim().eq_ignore_ascii_case(action_up)
                && subjects.contains(&g.subject)
        })
    };
    let holes = || grants().filter(|g| g.effect == Effect::Revoke);
    let opened = grants().any(|g| {
        g.effect == Effect::Allow
            && g.columns.is_empty()
            && !holes().any(|h| h.subject == g.subject && h.grantor == g.grantor)
    });
    if opened {
        return Vec::new();
    }
    let mut out: Vec<String> = holes().flat_map(|h| h.columns.iter().cloned()).collect();
    out.sort();
    out.dedup();
    out
}

/// The securable a request targets.
struct Target {
    id: NativeId,
    class: SecClass,
    schema: Option<NativeId>,
}

#[derive(Default)]
struct Resolution {
    allows: Vec<GrantPath>,
    denies: Vec<GrantPath>,
    column_denies: Vec<GrantPath>,
    overridden_denies: Vec<GrantPath>,
    /// Grants on some columns only, for a request that names none.
    column_only: Vec<(GrantPath, Vec<String>)>,
    evidence: Vec<Evidence>,
    via_server: bool,
}

impl Resolution {
    fn effect(&self) -> Option<Effect> {
        if !self.column_denies.is_empty() || !self.denies.is_empty() {
            Some(Effect::Deny)
        } else if !self.allows.is_empty() {
            Some(Effect::Allow)
        } else {
            None
        }
    }
}

/// Securable class of a resource id. `lookup_kind` consults the snapshot's resource kind for
/// ids without a scope prefix (needed for request targets, skipped for grant rows).
fn class_for_resource_id(
    snapshot: &SecuritySnapshot,
    id: &NativeId,
    lookup_kind: bool,
) -> SecClass {
    let s = id.as_str();
    if s == SERVER_SCOPE {
        SecClass::Server
    } else if s == DATABASE_SCOPE {
        SecClass::Database
    } else if s.starts_with("schema:") {
        SecClass::Schema
    } else if s.starts_with(SERVER_PREFIX) {
        SecClass::Login
    } else if let Some(name) = s.strip_prefix(PRINCIPAL_PREFIX) {
        match snapshot.principal(&NativeId::new(name)).map(|p| p.kind) {
            Some(PrincipalKind::Role | PrincipalKind::ApplicationRole) => SecClass::Role,
            _ => SecClass::User,
        }
    } else if !lookup_kind {
        SecClass::Object
    } else {
        match snapshot.resource(id).map(|r| r.kind) {
            Some(ResourceKind::Schema) => SecClass::Schema,
            Some(ResourceKind::Database) => SecClass::Database,
            Some(ResourceKind::Server) => SecClass::Server,
            _ => SecClass::Object,
        }
    }
}

fn target_for(snapshot: &SecuritySnapshot, resource: &Resource) -> Target {
    let class = class_for_resource_id(snapshot, &resource.id, true);
    let schema = if class == SecClass::Object {
        snapshot
            .resource_ancestors(&resource.id)
            .into_iter()
            .find(|a| a.as_str().starts_with("schema:"))
    } else {
        None
    };
    Target {
        id: resource.id.clone(),
        class,
        schema,
    }
}

/// Synthesizes resources for database, server, and principal securables that discovery
/// does not list as objects.
fn virtual_resource(snapshot: &SecuritySnapshot, id: &NativeId) -> Option<Resource> {
    let s = id.as_str();
    let kind = if s == DATABASE_SCOPE {
        ResourceKind::Database
    } else if s == SERVER_SCOPE
        || (snapshot.principal(id).is_some() && s.starts_with(SERVER_PREFIX))
    {
        ResourceKind::Server
    } else if let Some(name) = s.strip_prefix(PRINCIPAL_PREFIX)
        && snapshot.principal(&NativeId::new(name)).is_some()
    {
        ResourceKind::Database
    } else {
        return None;
    };
    Some(Resource {
        id: id.clone(),
        display_name: s.to_string(),
        kind,
        scope: snapshot.scope.clone(),
        parent: None,
        attributes: ResourceAttributes::default(),
        provenance: None,
    })
}

fn deny_decision(mut d: Decision, reason: SimText, evidence: Evidence) -> Decision {
    d.authorization = Outcome::Denied;
    d.row_access = DataOutcome::NoRows;
    d.column_access = DataOutcome::NotApplicable;
    d.write_check_access = DataOutcome::NoRows;
    d.rejected_paths.push(RejectedPath {
        chain: vec![d.principal.clone()],
        reason,
    });
    d.evidence.push(evidence);
    d
}

fn is_server_id(id: &NativeId) -> bool {
    id.as_str().starts_with(SERVER_PREFIX) && id.as_str() != SERVER_SCOPE
}

fn server_role_name(id: &NativeId) -> &str {
    id.as_str()
        .strip_prefix(SERVER_PREFIX)
        .unwrap_or(id.as_str())
}

/// Combined outcome of walking a module's ownership chain.
struct ChainOutcome {
    outcome: Outcome,
    prerequisites: Vec<PrerequisiteStatus>,
    rejected: Vec<RejectedPath>,
    evidence: Vec<Evidence>,
    limitations: Vec<SimText>,
}

impl ChainOutcome {
    fn allowed() -> Self {
        Self {
            outcome: Outcome::Allowed,
            prerequisites: Vec::new(),
            rejected: Vec::new(),
            evidence: Vec::new(),
            limitations: Vec::new(),
        }
    }

    /// Keeps the most restrictive outcome: DENIED > UNKNOWN > CONDITIONAL > ALLOWED.
    fn merge(&mut self, outcome: Outcome) {
        let rank = |o: Outcome| match o {
            Outcome::Denied => 3,
            Outcome::Unknown | Outcome::Error => 2,
            Outcome::Conditional => 1,
            _ => 0,
        };
        if rank(outcome) > rank(self.outcome) {
            self.outcome = outcome;
        }
    }

    fn absorb(&mut self, other: ChainOutcome) {
        self.merge(other.outcome);
        self.prerequisites.extend(other.prerequisites);
        self.rejected.extend(other.rejected);
        self.evidence.extend(other.evidence);
        self.limitations.extend(other.limitations);
    }
}

fn dependency_action(kind: ResourceKind) -> &'static str {
    match kind {
        ResourceKind::Procedure | ResourceKind::Function => "EXECUTE",
        _ => "SELECT",
    }
}

fn is_module(kind: ResourceKind) -> bool {
    matches!(
        kind,
        ResourceKind::View | ResourceKind::Procedure | ResourceKind::Function
    )
}

#[async_trait]
impl SecurityAdapter for SqlServerSecurityAdapter {
    fn database_type(&self) -> DatabaseType {
        self.database_type
    }

    fn adapter_name(&self) -> &'static str {
        if self.database_type == DatabaseType::AzureSqlDatabase {
            "sqlserver-azure-sqldb"
        } else {
            "sqlserver"
        }
    }

    fn capabilities(&self, version: &EngineVersion) -> CapabilitySet {
        let mut caps = CapabilitySet::new(self.database_type, self.adapter_name());
        let is_azure = self.is_azure_sql_db(version);
        if let Some(major) = version.major
            && major < 13
        {
            caps.warnings.push(sim_text!(
                "services.security_simulator.sqlserver.capability_warning.sql_server_major_version_predates_sql",
                "SQL Server major version {major} predates SQL Server 2016; native RLS, Dynamic Data Masking, and Always Encrypted capabilities are reduced.",
                major = major
            ));
        }
        let rls_status = if version.major.is_some_and(|m| m < 13) {
            CapabilityStatus::Unsupported
        } else {
            CapabilityStatus::Supported
        };

        caps.set(
            CapabilityId::PrincipalInventory,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.discovers_sys_database_principals_outside_azure",
                "Discovers sys.database_principals and (outside Azure SQL DB) sys.server_principals; collectors without VIEW ANY DEFINITION see a partial server inventory."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleGraph,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.discovers_fixed_custom_database_server_role",
                "Discovers fixed and custom database/server role memberships and login-to-user SID mappings."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ExplicitDenial,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.models_grant_deny_revoke_across_builtin",
                "Models GRANT, DENY, and REVOKE across the builtin permission hierarchy, fixed deny roles, and the same-principal column GRANT over table DENY exception."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::ColumnGrants,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.models_column_scoped_grant_deny_rows",
                "Models column-scoped GRANT and DENY rows in sys.database_permissions."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RoleActivation,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.sqlserver.capability.database_roles_always_active_application_roles",
                "Database roles are always active; application roles require sp_setapprole."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowPolicyDiscovery,
            rls_status,
            sim_text!(
                "services.security_simulator.sqlserver.capability.discovers_sys_security_policies_sys_security",
                "Discovers sys.security_policies and sys.security_predicates (FILTER and BLOCK)."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::RowEvaluation,
            rls_status,
            sim_text!(
                "services.security_simulator.sqlserver.capability.evaluates_static_session_context_user_name",
                "Evaluates static SESSION_CONTEXT / USER_NAME / IS_MEMBER filter predicates."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WritePredicateEvaluation,
            rls_status,
            sim_text!(
                "services.security_simulator.sqlserver.capability.evaluates_after_insert_after_update_before",
                "Evaluates AFTER INSERT, AFTER UPDATE, BEFORE UPDATE, and BEFORE DELETE block predicates."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Masks,
            rls_status,
            sim_text!(
                "services.security_simulator.sqlserver.capability.discovers_sys_masked_columns_database_schema",
                "Discovers sys.masked_columns, database/schema/object/column UNMASK, and Always Encrypted column metadata."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::NativePermissionCheck,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.supports_perms_name_sys_fn_my",
                "Supports HAS_PERMS_BY_NAME and sys.fn_my_permissions in current or scoped context."
            ),
            VerificationLevel::NativePermissionFunction,
        )
        .set(
            CapabilityId::Impersonation,
            if is_azure {
                CapabilityStatus::Partial
            } else {
                CapabilityStatus::Supported
            },
            if is_azure {
                sim_text!(
                    "services.security_simulator.sqlserver.capability.azure_sql_database_supports_execute_user",
                    "Azure SQL Database supports EXECUTE AS USER within the database, not server-level EXECUTE AS LOGIN."
                )
            } else {
                sim_text!(
                    "services.security_simulator.sqlserver.capability.supports_isolated_execute_user_login_guaranteed",
                    "Supports isolated EXECUTE AS USER / LOGIN with guaranteed REVERT and connection disposal."
                )
            },
            VerificationLevel::ObservedBoundedRead,
        )
        .set(
            CapabilityId::DelegatedExecution,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.models_ownership_chaining_sys_sql_expression",
                "Models ownership chaining from sys.sql_expression_dependencies, dynamic SQL chain breaks, certificate signing, and EXECUTE AS."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::FutureGrants,
            CapabilityStatus::Unsupported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.sql_server_schema_scoped_covering_grants",
                "SQL Server has schema-scoped covering grants rather than separate future-grant catalogs."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::ExternalIam,
            CapabilityStatus::Partial,
            sim_text!(
                "services.security_simulator.sqlserver.capability.windows_microsoft_entra_group_memberships_opaque",
                "Windows and Microsoft Entra group memberships are opaque unless resolved externally."
            ),
            VerificationLevel::Unavailable,
        )
        .set(
            CapabilityId::EffectiveAccessExplanation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.emits_full_grant_denial_ownership_chain",
                "Emits full grant, denial, ownership-chain, RLS, and masking traces."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::WhatIfSimulation,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.simulates_virtual_grants_denials_revocations_memberships",
                "Simulates virtual grants, denials, revocations, memberships, ownership, and RLS policies."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::PolicyDiff,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.diffs_principals_snapshots_hypothetical_overlays",
                "Diffs principals, snapshots, and hypothetical overlays."
            ),
            VerificationLevel::StaticInferred,
        )
        .set(
            CapabilityId::Audit,
            CapabilityStatus::Supported,
            sim_text!(
                "services.security_simulator.sqlserver.capability.exports_redacted_snapshots_signed_manifests_probe",
                "Exports redacted snapshots, signed manifests, and probe audit records."
            ),
            VerificationLevel::StaticInferred,
        );
        caps
    }

    fn default_matrix_actions(&self) -> Vec<NativeAction> {
        vec![
            NativeAction::new("SELECT"),
            NativeAction::new("INSERT"),
            NativeAction::new("UPDATE"),
            NativeAction::new("DELETE"),
            NativeAction::new("EXECUTE"),
            NativeAction::new("ALTER"),
            NativeAction::new("UNMASK"),
        ]
    }

    async fn discover(
        &self,
        executor: &dyn QueryExecutor,
        profile: &ConnectionProfile,
        scope: &DiscoveryScope,
        cancel: &CancelToken,
    ) -> SecuritySnapshot {
        let now = chrono::Utc::now().to_rfc3339();
        let mut snap = SecuritySnapshot::empty(
            format!("mssql-{}", Uuid::new_v4()),
            profile.id.0.to_string(),
            profile.name.clone(),
            self.database_type,
            scope.scope.clone(),
        );
        snap.captured_at_utc = now.clone();
        let prov = |source: &str| {
            Some(CatalogProvenance {
                source_object: source.to_string(),
                query_or_api: source.to_string(),
                observed_at_utc: now.clone(),
                raw_detail: None,
            })
        };

        // Session, version, and what the collector is allowed to see. Catalog views only
        // return rows the collector has metadata visibility on, so a collector without
        // VIEW DEFINITION would otherwise make missing grants look like DENIED.
        let mut sees_db_metadata = true;
        let mut sees_server_metadata = true;
        match run_discovery_query(
            executor,
            profile,
            "SELECT ORIGINAL_LOGIN(), USER_NAME(), CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)), CAST(SERVERPROPERTY('Edition') AS nvarchar(128)), COALESCE(HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW ANY DEFINITION'), 0), COALESCE(HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DEFINITION'), 0), COALESCE(IS_SRVROLEMEMBER('sysadmin'), 0)",
            cancel,
        )
        .await
        {
            Ok(rs) => {
                if let Some(row) = rs.rows.first() {
                    let login = cell_str(row, 0).unwrap_or_default();
                    let user = cell_str(row, 1).unwrap_or_default();
                    let ver = cell_str(row, 2).unwrap_or_default();
                    let ed = cell_str(row, 3);
                    let is_sysadmin = cell_bool_flag(row, 6);
                    sees_server_metadata = cell_bool_flag(row, 4) || is_sysadmin;
                    sees_db_metadata = cell_bool_flag(row, 5) || is_sysadmin;
                    snap.collector_identity = if login.is_empty() {
                        user
                    } else {
                        format!("{login} (db user: {user})")
                    };
                    snap.engine_version = EngineVersion::parse(
                        ver,
                        ed,
                        self.database_type == DatabaseType::AzureSqlDatabase,
                    );
                }
                snap.completeness
                    .insert(EvidenceCategory::SessionContext, EvidenceCompleteness::Complete);
            }
            Err(e) => {
                snap.partial_errors.push(format!("Session context read failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::SessionContext,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }
        let is_azure = self.is_azure_sql_db(&snap.engine_version);
        let db_visibility_gap = (!sees_db_metadata).then(|| {
            "Collector lacks VIEW DEFINITION on the database; catalog views only show rows it can see.".to_string()
        });
        let complete_or_gap = |gap: &Option<String>| match gap {
            Some(reason) => EvidenceCompleteness::Partial {
                reason: reason.clone(),
            },
            None => EvidenceCompleteness::Complete,
        };

        // Database chaining / TRUSTWORTHY and the common-criteria column-precedence switch.
        match run_discovery_query(
            executor,
            profile,
            "SELECT CAST(d.is_trustworthy_on AS int), CAST(d.is_db_chaining_on AS int), (SELECT CAST(c.value_in_use AS int) FROM sys.configurations c WHERE c.name = N'common criteria compliance enabled') FROM sys.databases d WHERE d.database_id = DB_ID()",
            cancel,
        )
        .await
        {
            Ok(rs) => {
                if let Some(row) = rs.rows.first() {
                    snap.config.database_trustworthy = cell_bool_flag(row, 0);
                    snap.config.cross_db_ownership_chaining = cell_bool_flag(row, 1);
                    snap.config.sqlserver_common_criteria = cell_bool_flag(row, 2);
                }
            }
            Err(e) => snap
                .partial_errors
                .push(format!("Database configuration read failed: {e}")),
        }

        // Database principals, joined to logins by SID outside Azure SQL Database.
        let db_principals_sql = if is_azure {
            "SELECT dp.name, dp.type, dp.authentication_type_desc, dp.default_schema_name, CONVERT(varchar(180), dp.sid, 1) AS sid_hex, CAST(NULL AS sysname) AS login_name, 0 FROM sys.database_principals dp WHERE dp.type IN ('S','U','G','E','X','R','A','C','K') ORDER BY dp.name"
        } else {
            "SELECT dp.name, dp.type, dp.authentication_type_desc, dp.default_schema_name, CONVERT(varchar(180), dp.sid, 1) AS sid_hex, sp.name AS login_name, COALESCE(CAST(sp.is_disabled AS int), 0) FROM sys.database_principals dp LEFT JOIN sys.server_principals sp ON dp.sid = sp.sid WHERE dp.type IN ('S','U','G','E','X','R','A','C','K') ORDER BY dp.name"
        };
        match run_discovery_query(executor, profile, db_principals_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let Some(name) = cell_str(row, 0) else {
                        continue;
                    };
                    let ptype = cell_str(row, 1).unwrap_or_default();
                    let auth_desc = cell_str(row, 2).unwrap_or_default();
                    let def_schema = cell_str(row, 3);
                    let sid_hex = cell_str(row, 4);
                    let login_name = cell_str(row, 5);
                    let is_disabled = cell_bool_flag(row, 6);

                    let kind = if name.eq_ignore_ascii_case("public") {
                        PrincipalKind::PublicPseudoRole
                    } else {
                        match ptype.trim() {
                            "R" => PrincipalKind::Role,
                            "A" => PrincipalKind::ApplicationRole,
                            "G" | "X" => PrincipalKind::Group,
                            "E" => PrincipalKind::ExternalIdentity,
                            "C" | "K" => PrincipalKind::SystemPrincipal,
                            _ => PrincipalKind::DatabaseUser,
                        }
                    };
                    let is_fixed = matches!(
                        name.to_ascii_lowercase().as_str(),
                        "db_owner"
                            | "db_accessadmin"
                            | "db_securityadmin"
                            | "db_ddladmin"
                            | "db_backupoperator"
                            | "db_datareader"
                            | "db_datawriter"
                            | "db_denydatareader"
                            | "db_denydatawriter"
                    );
                    // Without server metadata visibility every login looks missing, so only
                    // flag orphaned users when the login list is trustworthy.
                    let is_orphaned = !is_azure
                        && sees_server_metadata
                        && kind == PrincipalKind::DatabaseUser
                        && auth_desc.eq_ignore_ascii_case("INSTANCE")
                        && login_name.is_none()
                        && !matches!(
                            name.to_ascii_lowercase().as_str(),
                            "dbo" | "guest" | "sys" | "information_schema"
                        );

                    // A login-mapped user whose login the collector cannot see: its
                    // server roles and permissions are missing from the snapshot.
                    let mapped_login_unresolved = !is_azure
                        && !sees_server_metadata
                        && kind == PrincipalKind::DatabaseUser
                        && auth_desc.eq_ignore_ascii_case("INSTANCE")
                        && login_name.is_none();

                    if let Some(ln) = &login_name {
                        snap.identity_mappings.push(IdentityMapping {
                            from_principal: NativeId::new(format!("{SERVER_PREFIX}{ln}")),
                            to_principal: NativeId::new(&name),
                            kind: IdentityMappingKind::LoginToDatabaseUserSid,
                            target_scope: snap.scope.database.clone(),
                            verified: true,
                            provenance: prov(
                                "sys.database_principals.sid = sys.server_principals.sid",
                            ),
                        });
                    }

                    snap.principals.push(Principal {
                        id: NativeId::new(&name),
                        display_name: name.clone(),
                        kind,
                        scope: snap.scope.clone(),
                        attributes: PrincipalAttributes {
                            is_disabled,
                            is_superuser: name.eq_ignore_ascii_case("dbo"),
                            can_login: matches!(
                                kind,
                                PrincipalKind::DatabaseUser
                                    | PrincipalKind::Group
                                    | PrincipalKind::ExternalIdentity
                            ),
                            inherit_privileges: kind != PrincipalKind::ApplicationRole,
                            is_fixed_role: is_fixed,
                            is_orphaned,
                            external_membership_uncertain: matches!(ptype.trim(), "G" | "X" | "E"),
                            sid_hex,
                            mapped_login: login_name
                                .map(|l| NativeId::new(format!("{SERVER_PREFIX}{l}"))),
                            mapped_login_unresolved,
                            default_schema: def_schema,
                            default_role_all: true,
                            ..Default::default()
                        },
                        provenance: prov("sys.database_principals"),
                    });
                }
                snap.completeness.insert(
                    EvidenceCategory::Principals,
                    complete_or_gap(&db_visibility_gap),
                );
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("Principals read failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::Principals,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // Database role memberships.
        let role_mem_sql = "SELECT r.name AS role_name, m.name AS member_name FROM sys.database_role_members drm JOIN sys.database_principals r ON drm.role_principal_id = r.principal_id JOIN sys.database_principals m ON drm.member_principal_id = m.principal_id";
        let mut memberships_ok =
            match run_discovery_query(executor, profile, role_mem_sql, cancel).await {
                Ok(rs) => {
                    for row in &rs.rows {
                        if let (Some(role), Some(member)) = (cell_str(row, 0), cell_str(row, 1)) {
                            snap.memberships.push(Membership {
                                grantor: None,
                                member: NativeId::new(member),
                                role: NativeId::new(role),
                                options: MembershipOptions::default(),
                                provenance: prov("sys.database_role_members"),
                            });
                        }
                    }
                    Ok(())
                }
                Err(e) => {
                    snap.partial_errors
                        .push(format!("Role memberships read failed: {e}"));
                    Err(e)
                }
            };

        // Server scope: logins, server roles, memberships, and server permissions.
        if is_azure {
            snap.completeness.insert(
                EvidenceCategory::ServerPermissions,
                EvidenceCompleteness::Partial {
                    reason: "Azure SQL Database exposes no server-level principals inside a user database; the server admin maps to dbo.".to_string(),
                },
            );
        } else {
            let mut server_errors = Vec::new();
            let mut server_gap = None;
            let unread = |source: &str, error: &str| CompletenessGap::Unread {
                source: source.to_string(),
                error: error.to_string(),
            };
            match run_discovery_query(
                executor,
                profile,
                "SELECT name, type, CAST(is_disabled AS int), CAST(is_fixed_role AS int) FROM sys.server_principals WHERE type IN ('S','U','G','R','C','K','E','X')",
                cancel,
            )
            .await
            {
                Ok(rs) => {
                    for row in &rs.rows {
                        let (Some(name), Some(ptype)) = (cell_str(row, 0), cell_str(row, 1)) else {
                            continue;
                        };
                        let ptype = ptype.trim().to_string();
                        let kind = match ptype.as_str() {
                            "R" => PrincipalKind::Role,
                            "G" | "X" => PrincipalKind::Group,
                            "E" => PrincipalKind::ExternalIdentity,
                            "C" | "K" => PrincipalKind::SystemPrincipal,
                            _ => PrincipalKind::Login,
                        };
                        snap.principals.push(Principal {
                            id: NativeId::new(format!("{SERVER_PREFIX}{name}")),
                            display_name: name,
                            kind,
                            scope: snap.scope.clone(),
                            attributes: PrincipalAttributes {
                                is_disabled: cell_bool_flag(row, 2),
                                can_login: matches!(
                                    kind,
                                    PrincipalKind::Login
                                        | PrincipalKind::Group
                                        | PrincipalKind::ExternalIdentity
                                ),
                                inherit_privileges: true,
                                is_fixed_role: cell_bool_flag(row, 3),
                                external_membership_uncertain: matches!(
                                    ptype.as_str(),
                                    "G" | "X"
                                ),
                                default_role_all: true,
                                ..Default::default()
                            },
                            provenance: prov("sys.server_principals"),
                        });
                    }
                }
                Err(e) => {
                    server_gap = Some(unread("sys.server_principals", &e));
                    server_errors.push(format!("Server principals read failed: {e}"));
                }
            }
            match run_discovery_query(
                executor,
                profile,
                "SELECT r.name, m.name FROM sys.server_role_members srm JOIN sys.server_principals r ON r.principal_id = srm.role_principal_id JOIN sys.server_principals m ON m.principal_id = srm.member_principal_id",
                cancel,
            )
            .await
            {
                Ok(rs) => {
                    for row in &rs.rows {
                        if let (Some(role), Some(member)) = (cell_str(row, 0), cell_str(row, 1)) {
                            snap.memberships.push(Membership {
                                grantor: None,
                                member: NativeId::new(format!("{SERVER_PREFIX}{member}")),
                                role: NativeId::new(format!("{SERVER_PREFIX}{role}")),
                                options: MembershipOptions::default(),
                                provenance: prov("sys.server_role_members"),
                            });
                        }
                    }
                }
                Err(e) => {
                    server_gap.get_or_insert_with(|| unread("sys.server_role_members", &e));
                    server_errors.push(format!("Server role memberships read failed: {e}"));
                    memberships_ok = Err(e);
                }
            }
            match run_discovery_query(
                executor,
                profile,
                "SELECT g.name, sp.state_desc, sp.permission_name, sp.class_desc, t.name, gr.name FROM sys.server_permissions sp JOIN sys.server_principals g ON g.principal_id = sp.grantee_principal_id LEFT JOIN sys.server_principals t ON sp.class = 101 AND t.principal_id = sp.major_id LEFT JOIN sys.server_principals gr ON gr.principal_id = sp.grantor_principal_id WHERE sp.class IN (100, 101)",
                cancel,
            )
            .await
            {
                Ok(rs) => {
                    for row in &rs.rows {
                        let (Some(grantee), Some(state), Some(perm), Some(class_desc)) = (
                            cell_str(row, 0),
                            cell_str(row, 1),
                            cell_str(row, 2),
                            cell_str(row, 3),
                        ) else {
                            continue;
                        };
                        let resource = if class_desc == "SERVER" {
                            NativeId::new(SERVER_SCOPE)
                        } else if let Some(target) = cell_str(row, 4) {
                            NativeId::new(format!("{SERVER_PREFIX}{target}"))
                        } else {
                            continue;
                        };
                        let (effect, delegable) = match state.as_str() {
                            "DENY" => (Effect::Deny, false),
                            "GRANT_WITH_GRANT_OPTION" => (Effect::Allow, true),
                            "GRANT" => (Effect::Allow, false),
                            _ => continue,
                        };
                        snap.grants.push(Grant {
                            subject: NativeId::new(format!("{SERVER_PREFIX}{grantee}")),
                            resource,
                            action: NativeAction::new(perm),
                            columns: Vec::new(),
                            effect,
                            grantor: cell_str(row, 5).map(NativeId::new),
                            delegable,
                            is_default_acl: false,
                            is_future_grant: false,
                            host_scope: None,
                            condition: None,
                            provenance: prov("sys.server_permissions"),
                        });
                    }
                }
                Err(e) => {
                    server_gap.get_or_insert_with(|| unread("sys.server_permissions", &e));
                    server_errors.push(format!("Server permissions read failed: {e}"));
                }
            }
            let completeness = if let Some(first) = server_errors.first() {
                EvidenceCompleteness::Partial {
                    reason: first.clone(),
                }
            } else if !sees_server_metadata {
                server_gap = Some(CompletenessGap::NoViewAnyDefinition);
                EvidenceCompleteness::Partial {
                    reason: "Collector lacks VIEW ANY DEFINITION; sys.server_principals and sys.server_permissions only show the collector's own login and fixed roles.".to_string(),
                }
            } else {
                EvidenceCompleteness::Complete
            };
            if let Some(gap) = server_gap {
                snap.gaps.insert(EvidenceCategory::ServerPermissions, gap);
            }
            snap.partial_errors.extend(server_errors);
            snap.completeness
                .insert(EvidenceCategory::ServerPermissions, completeness);
        }
        snap.completeness.insert(
            EvidenceCategory::RoleMemberships,
            match memberships_ok {
                Ok(()) => complete_or_gap(&db_visibility_gap),
                Err(reason) => EvidenceCompleteness::Partial { reason },
            },
        );

        // Schemas (including empty ones) with their owners.
        let mut seen_schemas = BTreeSet::new();
        let schemas = run_discovery_query(
            executor,
            profile,
            "SELECT s.name, p.name FROM sys.schemas s LEFT JOIN sys.database_principals p ON p.principal_id = s.principal_id WHERE s.schema_id < 16384 AND s.name NOT IN (N'sys', N'INFORMATION_SCHEMA')",
            cancel,
        )
        .await;
        // Reported once the objects are read, which marks ownership complete.
        let schemas_unread = schemas.as_ref().err().cloned();
        if let Ok(rs) = schemas {
            for row in &rs.rows {
                let Some(schema) = cell_str(row, 0) else {
                    continue;
                };
                if seen_schemas.insert(schema.clone()) {
                    snap.resources.push(Resource {
                        id: NativeId::new(format!("schema:{schema}")),
                        display_name: schema,
                        kind: ResourceKind::Schema,
                        scope: snap.scope.clone(),
                        parent: None,
                        attributes: ResourceAttributes {
                            owner: cell_str(row, 1).map(NativeId::new),
                            ..Default::default()
                        },
                        provenance: prov("sys.schemas"),
                    });
                }
            }
        }

        // Objects: owner (object owner or schema owner), EXECUTE AS (-2 = OWNER), and a
        // whitespace-insensitive dynamic SQL heuristic over the module definition.
        let objects_sql = format!(
            "SELECT TOP ({}) s.name AS schema_name, o.name AS obj_name, o.type AS obj_type, COALESCE(op.name, sp.name) AS owner_name, CASE WHEN m.execute_as_principal_id = -2 THEN COALESCE(op.name, sp.name) WHEN m.execute_as_principal_id IS NOT NULL THEN ep.name END AS exec_as_name, CASE WHEN x.d LIKE N'%SP[_]EXECUTESQL%' OR x.d LIKE N'%EXEC(%' OR x.d LIKE N'%EXECUTE(%' THEN 1 ELSE 0 END AS has_dyn, CASE WHEN m.object_id IS NOT NULL AND m.definition IS NULL THEN 1 ELSE 0 END AS is_encrypted FROM sys.objects o JOIN sys.schemas s ON o.schema_id = s.schema_id LEFT JOIN sys.database_principals op ON o.principal_id = op.principal_id LEFT JOIN sys.database_principals sp ON s.principal_id = sp.principal_id LEFT JOIN sys.sql_modules m ON o.object_id = m.object_id LEFT JOIN sys.database_principals ep ON m.execute_as_principal_id = ep.principal_id CROSS APPLY (SELECT UPPER(REPLACE(REPLACE(REPLACE(REPLACE(m.definition, N' ', N''), NCHAR(9), N''), NCHAR(10), N''), NCHAR(13), N'')) AS d) x WHERE o.is_ms_shipped = 0 AND o.type IN ('U','V','P','FN','IF','TF','SO')",
            scope.max_objects.max(1)
        );
        match run_discovery_query(executor, profile, &objects_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(schema), Some(obj_name), Some(otype)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let owner = cell_str(row, 3).map(NativeId::new);
                    let exec_as = cell_str(row, 4).map(NativeId::new);
                    let has_dyn = cell_bool_flag(row, 5);
                    let is_encrypted = cell_bool_flag(row, 6);

                    let schema_id = NativeId::new(format!("schema:{schema}"));
                    if seen_schemas.insert(schema.clone()) {
                        snap.resources.push(Resource {
                            id: schema_id.clone(),
                            display_name: schema.clone(),
                            kind: ResourceKind::Schema,
                            scope: snap.scope.clone(),
                            parent: None,
                            attributes: ResourceAttributes::default(),
                            provenance: None,
                        });
                    }

                    let kind = match otype.trim() {
                        "U" => ResourceKind::Table,
                        "V" => ResourceKind::View,
                        "P" => ResourceKind::Procedure,
                        "SO" => ResourceKind::Sequence,
                        _ => ResourceKind::Function,
                    };
                    let security_mode = if let Some(run_as) = exec_as {
                        Some(ExecutionSecurityMode::Definer {
                            run_as,
                            roles_disabled: false,
                        })
                    } else if is_module(kind) {
                        Some(ExecutionSecurityMode::OwnerChained)
                    } else {
                        None
                    };

                    snap.resources.push(Resource {
                        id: NativeId::new(format!("{schema}.{obj_name}")),
                        display_name: format!("{schema}.{obj_name}"),
                        kind,
                        scope: snap.scope.clone(),
                        parent: Some(schema_id),
                        attributes: ResourceAttributes {
                            owner,
                            security_mode,
                            // An encrypted module cannot be inspected, so treat it like
                            // dynamic SQL: its runtime targets are unknown.
                            has_dynamic_sql: has_dyn || is_encrypted,
                            ..Default::default()
                        },
                        provenance: Some(CatalogProvenance {
                            source_object: "sys.objects".to_string(),
                            query_or_api: "sys.objects + sys.sql_modules".to_string(),
                            observed_at_utc: now.clone(),
                            raw_detail: is_encrypted.then(|| {
                                "Module definition is encrypted (WITH ENCRYPTION).".to_string()
                            }),
                        }),
                    });
                }
                snap.completeness.insert(
                    EvidenceCategory::Ownership,
                    complete_or_gap(&db_visibility_gap),
                );
                snap.completeness.insert(
                    EvidenceCategory::RoutinesAndViews,
                    complete_or_gap(&db_visibility_gap),
                );
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("Object discovery failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::Ownership,
                    EvidenceCompleteness::Unavailable { reason: e.clone() },
                );
                snap.completeness.insert(
                    EvidenceCategory::RoutinesAndViews,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        if let Some(e) = schemas_unread {
            snap.note_unread(EvidenceCategory::Ownership, "sys.schemas", &e);
        }

        // Module dependencies drive ownership chaining.
        match run_discovery_query(
            executor,
            profile,
            "SELECT OBJECT_SCHEMA_NAME(d.referencing_id), OBJECT_NAME(d.referencing_id), COALESCE(OBJECT_SCHEMA_NAME(d.referenced_id), d.referenced_schema_name), COALESCE(OBJECT_NAME(d.referenced_id), d.referenced_entity_name), d.referenced_database_name, d.referenced_server_name, CASE WHEN d.referenced_database_name IS NULL OR d.referenced_database_name = DB_NAME() THEN 0 ELSE 1 END FROM sys.sql_expression_dependencies d WHERE d.referencing_class = 1 AND d.referenced_class = 1 AND d.is_ambiguous = 0",
            cancel,
        )
        .await
        {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(rs_schema), Some(rs_name), Some(ref_name)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 3))
                    else {
                        continue;
                    };
                    let external = cell_bool_flag(row, 6) || cell_str(row, 5).is_some();
                    let dep_id = if external {
                        // Cross-database or linked-server references are never in this
                        // snapshot, so they evaluate as UNKNOWN rather than ALLOWED.
                        NativeId::new(format!(
                            "external:{}.{}.{}",
                            cell_str(row, 4).unwrap_or_default(),
                            cell_str(row, 2).unwrap_or_default(),
                            ref_name
                        ))
                    } else {
                        // Unqualified names without a resolved id depend on the caller's
                        // default schema; dbo is the overwhelmingly common resolution.
                        let ref_schema = cell_str(row, 2).unwrap_or_else(|| "dbo".to_string());
                        NativeId::new(format!("{ref_schema}.{ref_name}"))
                    };
                    let referencing = NativeId::new(format!("{rs_schema}.{rs_name}"));
                    if let Some(res) = snap.resources.iter_mut().find(|r| r.id == referencing)
                        && !res.attributes.dependencies.contains(&dep_id)
                        && dep_id != referencing
                    {
                        res.attributes.dependencies.push(dep_id);
                    }
                }
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("Module dependency read failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::RoutinesAndViews,
                    EvidenceCompleteness::Partial { reason: e },
                );
            }
        }

        // Module signatures (certificate or asymmetric key) and the principals they map to.
        match run_discovery_query(
            executor,
            profile,
            "SELECT OBJECT_SCHEMA_NAME(cp.major_id), OBJECT_NAME(cp.major_id), COALESCE(cu.name, au.name) FROM sys.crypt_properties cp LEFT JOIN sys.certificates c ON c.thumbprint = cp.thumbprint LEFT JOIN sys.database_principals cu ON cu.sid = c.sid LEFT JOIN sys.asymmetric_keys ak ON ak.thumbprint = cp.thumbprint LEFT JOIN sys.database_principals au ON au.sid = ak.sid WHERE cp.class = 1 AND cp.crypt_type IN ('SPVC', 'SPVA')",
            cancel,
        )
        .await
        {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(sc), Some(ob)) = (cell_str(row, 0), cell_str(row, 1)) else {
                        continue;
                    };
                    let id = NativeId::new(format!("{sc}.{ob}"));
                    if let Some(res) = snap.resources.iter_mut().find(|r| r.id == id) {
                        res.attributes.is_signed_module = true;
                        res.attributes.signing_principal = cell_str(row, 2).map(NativeId::new);
                    }
                }
            }
            Err(e) => snap
                .partial_errors
                .push(format!("Module signature read failed: {e}")),
        }

        // Database permissions (object, column, schema, database, database principal).
        let perms_sql = "SELECT gp.name AS grantee, pe.state_desc, pe.permission_name, pe.class_desc, s.name AS schema_name, o.name AS obj_name, c.name AS col_name, gr.name AS grantor, tp.name AS target_principal FROM sys.database_permissions pe JOIN sys.database_principals gp ON pe.grantee_principal_id = gp.principal_id LEFT JOIN sys.database_principals gr ON pe.grantor_principal_id = gr.principal_id LEFT JOIN sys.objects o ON pe.class = 1 AND pe.major_id = o.object_id LEFT JOIN sys.schemas s ON (pe.class = 3 AND pe.major_id = s.schema_id) OR (pe.class = 1 AND o.schema_id = s.schema_id) LEFT JOIN sys.columns c ON pe.class = 1 AND pe.minor_id <> 0 AND pe.major_id = c.object_id AND pe.minor_id = c.column_id LEFT JOIN sys.database_principals tp ON pe.class = 4 AND pe.major_id = tp.principal_id";
        match run_discovery_query(executor, profile, perms_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(grantee), Some(state_desc), Some(perm_name), Some(class_desc)) = (
                        cell_str(row, 0),
                        cell_str(row, 1),
                        cell_str(row, 2),
                        cell_str(row, 3),
                    ) else {
                        continue;
                    };
                    let schema_name = cell_str(row, 4);
                    let obj_name = cell_str(row, 5);
                    let col_name = cell_str(row, 6);
                    let grantor = cell_str(row, 7).map(NativeId::new);

                    let (effect, delegable) = match state_desc.as_str() {
                        "DENY" => (Effect::Deny, false),
                        "GRANT_WITH_GRANT_OPTION" => (Effect::Allow, true),
                        "GRANT" => (Effect::Allow, false),
                        // Left behind when a column is revoked and the right on the table stays.
                        "REVOKE" if col_name.is_some() => (Effect::Revoke, false),
                        _ => continue,
                    };

                    let resource = match class_desc.as_str() {
                        "OBJECT_OR_COLUMN" => match (schema_name, obj_name) {
                            (Some(sc), Some(ob)) => NativeId::new(format!("{sc}.{ob}")),
                            _ => continue,
                        },
                        "SCHEMA" => match schema_name {
                            Some(sc) => NativeId::new(format!("schema:{sc}")),
                            None => continue,
                        },
                        "DATABASE" => NativeId::new(DATABASE_SCOPE),
                        "DATABASE_PRINCIPAL" => match cell_str(row, 8) {
                            Some(tp) => NativeId::new(format!("{PRINCIPAL_PREFIX}{tp}")),
                            None => continue,
                        },
                        _ => continue,
                    };

                    snap.grants.push(Grant {
                        subject: NativeId::new(grantee),
                        resource,
                        action: NativeAction::new(perm_name),
                        columns: col_name.into_iter().collect(),
                        effect,
                        grantor,
                        delegable,
                        is_default_acl: false,
                        is_future_grant: false,
                        host_scope: None,
                        condition: None,
                        provenance: prov("sys.database_permissions"),
                    });
                }
                snap.completeness.insert(
                    EvidenceCategory::ObjectPermissions,
                    complete_or_gap(&db_visibility_gap),
                );
                snap.completeness.insert(
                    EvidenceCategory::ColumnPermissions,
                    complete_or_gap(&db_visibility_gap),
                );
            }
            Err(e) => {
                snap.partial_errors
                    .push(format!("Database permissions read failed: {e}"));
                snap.completeness.insert(
                    EvidenceCategory::ObjectPermissions,
                    EvidenceCompleteness::Unavailable { reason: e.clone() },
                );
                snap.completeness.insert(
                    EvidenceCategory::ColumnPermissions,
                    EvidenceCompleteness::Unavailable { reason: e },
                );
            }
        }

        // Row-level security policies & predicates. A BLOCK predicate without an
        // operation applies to all four write operations.
        let rls_sql = "SELECT sp.name AS policy_name, CAST(sp.is_enabled AS int), s.name AS target_schema, o.name AS target_obj, pr.predicate_type_desc, pr.operation_desc, pr.predicate_definition FROM sys.security_predicates pr JOIN sys.security_policies sp ON pr.object_id = sp.object_id JOIN sys.objects o ON pr.target_object_id = o.object_id JOIN sys.schemas s ON o.schema_id = s.schema_id";
        match run_discovery_query(executor, profile, rls_sql, cancel).await {
            Ok(rs) => {
                for (idx, row) in rs.rows.iter().enumerate() {
                    let (Some(pol_name), Some(sc), Some(ob)) =
                        (cell_str(row, 0), cell_str(row, 2), cell_str(row, 3))
                    else {
                        continue;
                    };
                    let enabled = cell_bool_flag(row, 1);
                    let pred_type = cell_str(row, 4).unwrap_or_default();
                    let op_desc = cell_str(row, 5);
                    let def = cell_str(row, 6).unwrap_or_default();
                    let res_id = NativeId::new(format!("{sc}.{ob}"));
                    if enabled && let Some(res) = snap.resources.iter_mut().find(|r| r.id == res_id)
                    {
                        res.attributes.rls_enabled = true;
                    }
                    for (n, (sql_kind, command)) in predicate_kinds(&pred_type, op_desc.as_deref())
                        .into_iter()
                        .enumerate()
                    {
                        let is_filter = sql_kind == SqlServerPredicateKind::Filter;
                        snap.policies.push(PolicyRule {
                            id: NativeId::new(format!("{pol_name}:{idx}:{n}")),
                            name: pol_name.clone(),
                            resource: res_id.clone(),
                            enabled,
                            modality: PolicyModality::Restrictive,
                            command,
                            sql_server_kind: Some(sql_kind),
                            target_roles: Vec::new(),
                            using_predicate: is_filter.then(|| def.clone()),
                            check_predicate: (!is_filter).then(|| def.clone()),
                            context_requirements: Vec::new(),
                            provenance: prov("sys.security_predicates"),
                        });
                    }
                }
                snap.completeness.insert(
                    EvidenceCategory::RowPolicies,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                snap.completeness.insert(
                    EvidenceCategory::RowPolicies,
                    EvidenceCompleteness::Partial { reason: e },
                );
            }
        }

        // Masked & Always Encrypted columns.
        let mask_sql = "SELECT s.name, o.name, c.name, CAST(c.is_masked AS int), mc.masking_function, c.encryption_type_desc FROM sys.columns c JOIN sys.objects o ON c.object_id = o.object_id JOIN sys.schemas s ON o.schema_id = s.schema_id LEFT JOIN sys.masked_columns mc ON c.object_id = mc.object_id AND c.column_id = mc.column_id WHERE o.is_ms_shipped = 0 AND (c.is_masked = 1 OR c.encryption_type IS NOT NULL)";
        match run_discovery_query(executor, profile, mask_sql, cancel).await {
            Ok(rs) => {
                for row in &rs.rows {
                    let (Some(sc), Some(ob), Some(col)) =
                        (cell_str(row, 0), cell_str(row, 1), cell_str(row, 2))
                    else {
                        continue;
                    };
                    let is_masked = cell_bool_flag(row, 3);
                    let mask_fn = cell_str(row, 4).unwrap_or_else(|| "default()".to_string());
                    let enc_desc = cell_str(row, 5);
                    let res_id = NativeId::new(format!("{sc}.{ob}"));
                    if is_masked {
                        snap.masks.push(MaskingRule {
                            id: NativeId::new(format!("ddm:{sc}.{ob}.{col}")),
                            resource: res_id.clone(),
                            column: col.clone(),
                            kind: MaskKind::DynamicDataMask,
                            mask_expression: mask_fn,
                            unmask_action: Some(NativeAction::new("UNMASK")),
                            unmask_roles: vec![NativeId::new("dbo"), NativeId::new("db_owner")],
                            requires_client_key: false,
                            provenance: prov("sys.masked_columns"),
                        });
                    }
                    if let Some(enc) = enc_desc {
                        let kind = if enc.to_ascii_uppercase().contains("RANDOMIZED") {
                            MaskKind::AlwaysEncryptedRandomized
                        } else {
                            MaskKind::AlwaysEncryptedDeterministic
                        };
                        snap.masks.push(MaskingRule {
                            id: NativeId::new(format!("ae:{sc}.{ob}.{col}")),
                            resource: res_id,
                            column: col,
                            kind,
                            mask_expression: enc,
                            unmask_action: None,
                            unmask_roles: Vec::new(),
                            requires_client_key: true,
                            provenance: prov("sys.columns.encryption_type"),
                        });
                    }
                }
                snap.completeness.insert(
                    EvidenceCategory::ColumnMasks,
                    EvidenceCompleteness::Complete,
                );
                snap.completeness.insert(
                    EvidenceCategory::EncryptionMetadata,
                    EvidenceCompleteness::Complete,
                );
            }
            Err(e) => {
                snap.completeness.insert(
                    EvidenceCategory::ColumnMasks,
                    EvidenceCompleteness::Partial { reason: e },
                );
            }
        }

        if let Some(gap) = &db_visibility_gap {
            for (category, state) in &snap.completeness {
                if matches!(state, EvidenceCompleteness::Partial { reason } if reason == gap) {
                    snap.gaps
                        .insert(*category, CompletenessGap::NoViewDefinition);
                }
            }
        }
        snap
    }

    fn evaluate(&self, snapshot: &SecuritySnapshot, request: &AccessRequest) -> Decision {
        self.evaluate_inner(snapshot, request, &mut Vec::new())
    }

    fn plan_probe(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        kind: ProbeKind,
    ) -> Result<ProbePlan, ProbeError> {
        let act_lit = quote_tsql_nvarchar(request.action.as_str())?;
        let user_lit = quote_tsql_nvarchar(request.principal.as_str())?;
        let resource = request.resource.as_str();

        let needs_impersonation =
            !collector_is(&snapshot.collector_identity, request.principal.as_str());

        match kind {
            ProbeKind::NativePermissionCheck => {
                let mut stmts = Vec::new();
                let mut cleanup = Vec::new();
                if needs_impersonation {
                    stmts.push(format!("EXECUTE AS USER = {user_lit}"));
                    cleanup.push("REVERT".to_string());
                }
                let check = if resource == DATABASE_SCOPE {
                    format!("SELECT HAS_PERMS_BY_NAME(DB_NAME(), N'DATABASE', {act_lit}) AS has_perm")
                } else if resource == SERVER_SCOPE {
                    format!("SELECT HAS_PERMS_BY_NAME(NULL, NULL, {act_lit}) AS has_perm")
                } else if let Some(schema) = resource.strip_prefix("schema:") {
                    let sc_lit = quote_tsql_nvarchar(&quote_tsql_ident(schema)?)?;
                    format!("SELECT HAS_PERMS_BY_NAME({sc_lit}, N'SCHEMA', {act_lit}) AS has_perm")
                } else {
                    // HAS_PERMS_BY_NAME parses the securable as a multi-part name, so
                    // bracket each part before turning it into a literal.
                    let obj_lit = quote_tsql_nvarchar(&quote_tsql_parts(&resource_name_parts(Some(snapshot), resource))?)?;
                    if let Some(col) = &request.column {
                        let col_lit = quote_tsql_nvarchar(col)?;
                        format!(
                            "SELECT HAS_PERMS_BY_NAME({obj_lit}, N'OBJECT', {act_lit}, {col_lit}, N'COLUMN') AS has_perm"
                        )
                    } else {
                        format!("SELECT HAS_PERMS_BY_NAME({obj_lit}, N'OBJECT', {act_lit}) AS has_perm")
                    }
                };
                stmts.push(check);
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::NativePermissionFunction,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: needs_impersonation,
                    statements: stmts,
                    cleanup_statements: cleanup,
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: vec![
                        "Runs on a dedicated disposable physical connection; EXECUTE AS USER carries only the database token, so server-level permissions (sysadmin, CONTROL SERVER, SELECT ALL USER SECURABLES) are not reproduced."
                            .to_string(),
                    ],
                })
            }
            ProbeKind::BoundedRead => {
                if !request.action.as_str().trim().eq_ignore_ascii_case("SELECT") {
                    return Err(ProbeError::Unsupported {
                        reason: "Bounded read probes apply only to SELECT operations.".to_string(),
                    });
                }
                let obj_ident = quote_tsql_parts(&resource_name_parts(Some(snapshot), resource))?;
                let projection = if let Some(col) = &request.column {
                    quote_tsql_ident(col)?
                } else {
                    "1 AS probe_marker".to_string()
                };
                let mut stmts = Vec::new();
                let mut cleanup = Vec::new();
                if needs_impersonation {
                    stmts.push(format!("EXECUTE AS USER = {user_lit}"));
                    cleanup.push("REVERT".to_string());
                }
                for (k, v) in &request.session.attributes {
                    let k_lit = quote_tsql_nvarchar(k)?;
                    let v_lit = quote_tsql_nvarchar(v)?;
                    stmts.push(format!(
                        "EXEC sys.sp_set_session_context @key = {k_lit}, @value = {v_lit}"
                    ));
                }
                stmts.push(format!("SELECT TOP (1) {projection} FROM {obj_ident}"));
                Ok(ProbePlan {
                    kind,
                    verification_level: VerificationLevel::ObservedBoundedRead,
                    target_principal: request.principal.clone(),
                    target_resource: request.resource.clone(),
                    requires_ephemeral_connection: true,
                    requires_impersonation: needs_impersonation,
                    statements: stmts,
                    cleanup_statements: cleanup,
                    row_limit: 1,
                    timeout_ms: 5_000,
                    notes: vec![
                        "Executes on an ephemeral connection with TOP (1), REVERT, and immediate socket disposal."
                            .to_string(),
                    ],
                })
            }
            ProbeKind::SandboxWrite => Err(ProbeError::Unsupported {
                reason: "Live SQL Server write probes are disabled outside isolated disposable fixtures."
                    .to_string(),
            }),
        }
    }

    fn render_change(
        &self,
        change: &HypotheticalChange,
    ) -> Result<ChangeScript, UnsupportedChange> {
        let map_q = |r: Result<String, ProbeError>| {
            r.map_err(|e| UnsupportedChange {
                reason: SimText::raw(e.to_string()),
            })
        };
        let principal_ident = |id: &NativeId| map_q(quote_tsql_ident(server_role_name(id)));
        let col_list = |columns: &[String]| -> Result<String, UnsupportedChange> {
            if columns.is_empty() {
                return Ok(String::new());
            }
            let cs = columns
                .iter()
                .map(|c| map_q(quote_tsql_ident(c)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(format!(" ({})", cs.join(", ")))
        };
        match change {
            HypotheticalChange::GrantPrivilege {
                subject,
                resource,
                action,
                columns,
                with_grant_option,
            } => {
                let perm = tsql_permission(action)?;
                let subj = principal_ident(subject)?;
                let on = tsql_securable(resource)?;
                let cols = col_list(columns)?;
                let wgo = if *with_grant_option {
                    " WITH GRANT OPTION"
                } else {
                    ""
                };
                Ok(ChangeScript {
                    dialect: "tsql".to_string(),
                    forward_sql: vec![format!("GRANT {perm}{cols}{on} TO {subj}{wgo};")],
                    rollback_guidance: vec![format!(
                        "REVOKE{}{perm}{cols}{on} FROM {subj}{};",
                        if *with_grant_option {
                            " GRANT OPTION FOR "
                        } else {
                            " "
                        },
                        if *with_grant_option { " CASCADE" } else { "" }
                    )],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.sqlserver.script_prerequisite.requires_grantor_permission_grant_option_alter",
                        "Requires GRANTOR permission (WITH GRANT OPTION, ALTER, or CONTROL on target)."
                    )],
                    warnings: vec![sim_text!(
                        "services.security_simulator.sqlserver.warning.simulation_never_executes_ddl_review_dependent",
                        "Simulation never executes DDL; review dependent DENY rules before applying."
                    )],
                })
            }
            HypotheticalChange::DenyPrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let perm = tsql_permission(action)?;
                let subj = principal_ident(subject)?;
                let on = tsql_securable(resource)?;
                let cols = col_list(columns)?;
                Ok(ChangeScript {
                    dialect: "tsql".to_string(),
                    forward_sql: vec![format!("DENY {perm}{cols}{on} TO {subj} CASCADE;")],
                    rollback_guidance: vec![format!("REVOKE {perm}{cols}{on} FROM {subj};")],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.sqlserver.script_prerequisite.requires_control_ownership_target_object",
                        "Requires CONTROL or ownership on target object."
                    )],
                    warnings: vec![sim_text!(
                        "services.security_simulator.sqlserver.warning.revoke_removes_deny_entry_but_does",
                        "REVOKE removes the DENY entry but does not restore any prior GRANT or dependent grants dropped by CASCADE. A DENY never applies to sysadmin members, the dbo user, or the object owner."
                    )],
                })
            }
            HypotheticalChange::RevokePrivilege {
                subject,
                resource,
                action,
                columns,
            } => {
                let perm = tsql_permission(action)?;
                let subj = principal_ident(subject)?;
                let on = tsql_securable(resource)?;
                let cols = col_list(columns)?;
                Ok(ChangeScript {
                    dialect: "tsql".to_string(),
                    forward_sql: vec![format!("REVOKE {perm}{cols}{on} FROM {subj} CASCADE;")],
                    // REVOKE removes a GRANT or a DENY alike, and the script does not
                    // know which one exists, so the rollback names both.
                    rollback_guidance: vec![
                        format!("GRANT {perm}{cols}{on} TO {subj};"),
                        format!("DENY {perm}{cols}{on} TO {subj};"),
                    ],
                    prerequisites: Vec::new(),
                    warnings: vec![
                        sim_text!(
                            "services.security_simulator.sqlserver.warning.cascade_also_revokes_downstream_grants_issued",
                            "CASCADE also revokes downstream grants issued by this grantee; rollback will not automatically restore downstream grants."
                        ),
                        sim_text!(
                            "services.security_simulator.sqlserver.warning.revoke_removes_grant_or_deny",
                            "REVOKE removes a GRANT and a DENY alike. The rollback lists both statements: re-create only the entry that existed before."
                        ),
                    ],
                })
            }
            HypotheticalChange::AddRoleMember { member, role, .. } => {
                let r = principal_ident(role)?;
                let m = principal_ident(member)?;
                let stmt = if is_server_id(role) {
                    "ALTER SERVER ROLE"
                } else {
                    "ALTER ROLE"
                };
                Ok(ChangeScript {
                    dialect: "tsql".to_string(),
                    forward_sql: vec![format!("{stmt} {r} ADD MEMBER {m};")],
                    rollback_guidance: vec![format!("{stmt} {r} DROP MEMBER {m};")],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.sqlserver.script_prerequisite.requires_alter_role_db_securityadmin_server",
                        "Requires ALTER on the role, db_securityadmin, or (server roles) ALTER ANY SERVER ROLE."
                    )],
                    warnings: Vec::new(),
                })
            }
            HypotheticalChange::RemoveRoleMember { member, role } => {
                let r = principal_ident(role)?;
                let m = principal_ident(member)?;
                let stmt = if is_server_id(role) {
                    "ALTER SERVER ROLE"
                } else {
                    "ALTER ROLE"
                };
                Ok(ChangeScript {
                    dialect: "tsql".to_string(),
                    forward_sql: vec![format!("{stmt} {r} DROP MEMBER {m};")],
                    rollback_guidance: vec![format!("{stmt} {r} ADD MEMBER {m};")],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.sqlserver.script_prerequisite.requires_alter_role_db_securityadmin_server",
                        "Requires ALTER on the role, db_securityadmin, or (server roles) ALTER ANY SERVER ROLE."
                    )],
                    warnings: Vec::new(),
                })
            }
            HypotheticalChange::ChangeOwner {
                resource,
                new_owner,
            } => {
                let target = if let Some(sc) = resource.as_str().strip_prefix("schema:") {
                    format!("SCHEMA::{}", map_q(quote_tsql_ident(sc))?)
                } else {
                    format!(
                        "OBJECT::{}",
                        map_q(quote_tsql_parts(&resource_name_parts(
                            None,
                            resource.as_str()
                        )))?
                    )
                };
                let owner = map_q(quote_tsql_ident(new_owner.as_str()))?;
                Ok(ChangeScript {
                    dialect: "tsql".to_string(),
                    forward_sql: vec![format!("ALTER AUTHORIZATION ON {target} TO {owner};")],
                    rollback_guidance: vec![
                        "-- Record previous principal_id / schema owner before altering authorization."
                            .to_string(),
                    ],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.sqlserver.script_prerequisite.requires_take_ownership_target_impersonate_new",
                        "Requires TAKE OWNERSHIP on target and IMPERSONATE on new owner."
                    )],
                    warnings: vec![
                        sim_text!(
                            "services.security_simulator.sqlserver.warning.changing_object_ownership_alters_ownership_chaining",
                            "Changing object ownership alters ownership chaining and drops explicit grants held by the old owner."
                        ),
                    ],
                })
            }
            HypotheticalChange::DropPrincipal { principal } => {
                let p = principal_ident(principal)?;
                let stmt = if is_server_id(principal) {
                    format!("DROP LOGIN {p};")
                } else {
                    format!("DROP USER {p}; -- or DROP ROLE {p};")
                };
                Ok(ChangeScript {
                    dialect: "tsql".to_string(),
                    forward_sql: vec![stmt],
                    rollback_guidance: vec![
                        "-- Dropping a principal removes its grants and memberships; recreate from a saved security snapshot script."
                            .to_string(),
                    ],
                    prerequisites: vec![sim_text!(
                        "services.security_simulator.sqlserver.script_prerequisite.principal_must_not_own_schemas_bound",
                        "Principal must not own schemas or bound security objects."
                    )],
                    warnings: vec![
                        sim_text!(
                            "services.security_simulator.sqlserver.warning.rollback_cannot_automatically_restore_sids_external",
                            "Rollback cannot automatically restore SIDs or external identity bindings."
                        ),
                    ],
                })
            }
            _ => Err(UnsupportedChange {
                reason: sim_text!(
                    "services.security_simulator.sqlserver.unsupported.policy_ddl_generation_requires_inline_table",
                    "Policy DDL generation requires inline table-valued predicate function definitions in T-SQL."
                ),
            }),
        }
    }
}

impl SqlServerSecurityAdapter {
    fn evaluate_inner(
        &self,
        snapshot: &SecuritySnapshot,
        request: &AccessRequest,
        module_stack: &mut Vec<NativeId>,
    ) -> Decision {
        let mut d = Decision::unknown(request);

        let Some(principal) = snapshot.principal(&request.principal) else {
            d.evidence.push(Evidence {
                category: EvidenceCategory::Principals,
                summary: sim_text!(
                    "services.security_simulator.sqlserver.evidence.principal_not_present_discovered_catalog_scope",
                    "Principal '{principal}' is not present in discovered catalog scope.",
                    principal = request.principal
                ),
                source: "sys.database_principals".to_string(),
                is_runtime_observed: false,
            });
            d.limitations.push(sim_text!(
                "services.security_simulator.sqlserver.limitation.missing_principal_metadata_yields_unknown_rather",
                "Missing principal metadata yields UNKNOWN rather than assuming DENIED."
            ));
            return d;
        };

        // A request may name a database user (the normal case) or a login. Logins act
        // through the user their SID maps to, or enter without one (guest / CONNECT ANY
        // DATABASE / sysadmin).
        let (db_principal, login): (Option<NativeId>, Option<NativeId>) =
            if is_server_id(&principal.id) {
                let mapped = snapshot
                    .identity_mappings
                    .iter()
                    .find(|m| m.from_principal == principal.id)
                    .map(|m| m.to_principal.clone());
                (mapped, Some(principal.id.clone()))
            } else {
                (
                    Some(principal.id.clone()),
                    principal.attributes.mapped_login.clone(),
                )
            };

        let db_closure = db_principal
            .as_ref()
            .map(|p| snapshot.membership_closure(p, &request.session));
        let server_closure = login
            .as_ref()
            .map(|l| snapshot.membership_closure(l, &SessionContext::default()));
        d.cycle_detected = db_closure.as_ref().is_some_and(|c| !c.cycles.is_empty())
            || server_closure
                .as_ref()
                .is_some_and(|c| !c.cycles.is_empty());
        if d.cycle_detected {
            d.limitations.push(sim_text!(
                "services.security_simulator.sqlserver.limitation.role_membership_cycle_detected_safely_bounded",
                "Role membership cycle detected and safely bounded."
            ));
        }
        if let Some(c) = &db_closure {
            d.active_roles = c.active_roles.clone();
            d.activatable_roles = c.activatable_roles.clone();
        }

        let mut subjects = Subjects {
            db: Vec::new(),
            server: Vec::new(),
            chains: BTreeMap::new(),
        };
        if let Some(c) = &db_closure {
            for role in &c.active_roles {
                subjects.db.push(role.clone());
                if let Some(path) = c.active_paths.get(role).and_then(|p| p.first()) {
                    subjects.chains.insert(role.clone(), path.clone());
                }
            }
        }
        let root = request.principal.clone();
        if let (Some(c), Some(login_id)) = (&server_closure, &login) {
            let prefix: Vec<NativeId> = if root == *login_id {
                Vec::new()
            } else {
                vec![root.clone()]
            };
            for role in &c.active_roles {
                subjects.server.push(role.clone());
                let tail = c
                    .active_paths
                    .get(role)
                    .and_then(|p| p.first().cloned())
                    .unwrap_or_else(|| vec![role.clone()]);
                let mut chain = prefix.clone();
                chain.extend(tail);
                subjects.chains.insert(role.clone(), chain);
            }
            let public = NativeId::new(format!("{SERVER_PREFIX}public"));
            if !subjects.server.contains(&public) {
                let mut chain = prefix;
                chain.extend([login_id.clone(), public.clone()]);
                subjects.chains.insert(public.clone(), chain);
                subjects.server.push(public);
            }
        }

        let is_sysadmin = subjects
            .server
            .iter()
            .any(|s| server_role_name(s).eq_ignore_ascii_case("sysadmin"))
            || subjects
                .db
                .iter()
                .any(|s| s.as_str().eq_ignore_ascii_case("sysadmin"));
        let is_dbo = db_principal
            .as_ref()
            .is_some_and(|p| p.as_str().eq_ignore_ascii_case("dbo"))
            || (!is_server_id(&principal.id) && principal.attributes.is_superuser);

        // A login without a database user gets in only through sysadmin, CONNECT ANY
        // DATABASE (or CONTROL SERVER), or an enabled guest user.
        if db_principal.is_none() && !is_sysadmin {
            let connect = self.resolve(
                snapshot,
                &subjects,
                &root,
                &Target {
                    id: NativeId::new(DATABASE_SCOPE),
                    class: SecClass::Database,
                    schema: None,
                },
                "CONNECT",
                None,
            );
            if connect.effect() == Some(Effect::Allow) {
                d.evidence.push(Evidence {
                    category: EvidenceCategory::ServerPermissions,
                    summary: sim_text!(
                        "services.security_simulator.sqlserver.evidence.login_no_database_user_but_enters",
                        "Login has no database user but enters through CONNECT ANY DATABASE or CONTROL SERVER."
                    ),
                    source: "sys.server_permissions".to_string(),
                    is_runtime_observed: false,
                });
            } else if guest_enabled(snapshot) {
                let guest = NativeId::new("guest");
                let guest_closure = snapshot.membership_closure(&guest, &request.session);
                for role in guest_closure.active_roles {
                    subjects.chains.insert(
                        role.clone(),
                        vec![root.clone(), guest.clone(), role.clone()],
                    );
                    subjects.db.push(role);
                }
                d.evidence.push(Evidence {
                    category: EvidenceCategory::Principals,
                    summary: sim_text!(
                        "services.security_simulator.sqlserver.evidence.login_no_database_user_enters_enabled",
                        "Login has no database user and enters as the enabled guest user."
                    ),
                    source: "sys.database_permissions (guest CONNECT)".to_string(),
                    is_runtime_observed: false,
                });
            } else {
                return deny_decision(
                    d,
                    sim_text!(
                        "services.security_simulator.sqlserver.reason.login_no_user_guest_disabled",
                        "Login has no user in this database, guest is disabled, and it lacks CONNECT ANY DATABASE."
                    ),
                    Evidence {
                        category: EvidenceCategory::Principals,
                        summary: sim_text!(
                            "services.security_simulator.sqlserver.evidence.no_database_user_maps_login",
                            "No database user maps to login '{principal_name}'.",
                            principal_name = principal.display_name
                        ),
                        source: "sys.database_principals / sys.server_principals".to_string(),
                        is_runtime_observed: false,
                    },
                );
            }
        }
        let public = NativeId::new("public");
        if !subjects
            .db
            .iter()
            .any(|s| s.as_str().eq_ignore_ascii_case("public"))
        {
            subjects.db.push(public);
        }

        let login_disabled = login
            .as_ref()
            .and_then(|l| snapshot.principal(l))
            .is_some_and(|p| p.attributes.is_disabled);
        if principal.attributes.is_disabled || login_disabled {
            return deny_decision(
                d,
                sim_text!(
                    "services.security_simulator.sqlserver.reason.mapped_login_or_principal_disabled",
                    "Mapped server login or principal is disabled."
                ),
                Evidence {
                    category: EvidenceCategory::Principals,
                    summary: sim_text!(
                        "services.security_simulator.sqlserver.evidence.login_principal_disabled_1",
                        "Login/principal '{principal}' has is_disabled = 1.",
                        principal = request.principal
                    ),
                    source: "sys.server_principals".to_string(),
                    is_runtime_observed: false,
                },
            );
        }

        if principal.attributes.external_membership_uncertain {
            d.limitations.push(
                sim_text!(
                    "services.security_simulator.sqlserver.limitation.principal_relies_windows_microsoft_entra_group",
                    "Principal relies on Windows or Microsoft Entra group tokens that are not expanded inside SQL catalogs."
                ),
            );
        }
        if principal.attributes.is_orphaned {
            d.limitations.push(
                sim_text!(
                    "services.security_simulator.sqlserver.limitation.orphaned_user_no_login_maps_sid",
                    "Orphaned user: no login maps to its SID, so it is reachable only through EXECUTE AS USER or after remapping."
                ),
            );
        }

        let virtual_res;
        let resource: &Resource = match snapshot.resource(&request.resource) {
            Some(r) => r,
            None => match virtual_resource(snapshot, &request.resource) {
                Some(v) => {
                    virtual_res = v;
                    &virtual_res
                }
                None => {
                    d.limitations.push(sim_text!(
                        "services.security_simulator.sqlserver.limitation.resource_not_found_discovered_snapshot",
                        "Resource '{resource}' not found in discovered snapshot.",
                        resource = request.resource
                    ));
                    return d;
                }
            },
        };
        let target = target_for(snapshot, resource);
        let action_up = request.action.as_str().trim().to_ascii_uppercase();

        // UNMASK is granted on the database, a schema, a table or a column only;
        // on a view, routine or other object there is nothing to unmask.
        if action_up == "UNMASK"
            && !matches!(
                resource.kind,
                ResourceKind::Database
                    | ResourceKind::Schema
                    | ResourceKind::Table
                    | ResourceKind::Column
            )
        {
            d.authorization = Outcome::NotApplicable;
            d.row_access = DataOutcome::NotApplicable;
            d.column_access = DataOutcome::NotApplicable;
            d.write_check_access = DataOutcome::NotApplicable;
            d.limitations.push(sim_text!(
                "services.security_simulator.sqlserver.limitation.unmask_not_a_permission_on_this_object",
                "UNMASK applies to a database, schema, table or column, not to '{resource}'.",
                resource = request.resource
            ));
            return d;
        }

        // sysadmin members and the dbo user skip permission checks entirely (DENY
        // included); RLS predicates still filter them.
        if is_sysadmin || is_dbo {
            let (holder, why) = if is_sysadmin {
                (
                    NativeId::new(format!("{SERVER_PREFIX}sysadmin")),
                    sim_text!(
                        "services.security_simulator.sqlserver.explanation.sysadmin_bypasses_permission_checks",
                        "sysadmin membership bypasses every permission check, including DENY; the login acts as dbo."
                    ),
                )
            } else {
                (
                    NativeId::new("dbo"),
                    sim_text!(
                        "services.security_simulator.sqlserver.explanation.dbo_bypasses_permission_checks",
                        "The dbo user (database owner) bypasses permission checks, including DENY."
                    ),
                )
            };
            d.winning_paths.push(GrantPath {
                chain: subjects.chain_for(&holder, &root),
                grant_resource: request.resource.clone(),
                grant_action: request.action.clone(),
                effect: Effect::Allow,
                delegable: true,
                explanation: why,
            });
            d.evidence.push(Evidence {
                category: EvidenceCategory::RoleMemberships,
                summary: sim_text!(
                    "services.security_simulator.sqlserver.evidence.active_fixed_authority",
                    "Active fixed authority '{holder}'",
                    holder = holder
                ),
                source: "SQL Server fixed role rules".to_string(),
                is_runtime_observed: false,
            });
            let (row_access, write_check, applied_policies) =
                compute_sqlserver_rls_outcomes(snapshot, resource, &action_up);
            let (col_access, applied_masks) = compute_sqlserver_mask_outcomes(
                snapshot,
                resource,
                request.column.as_deref(),
                |_| true,
                request.session.has_client_encryption_keys,
            );
            d.authorization = Outcome::Allowed;
            d.row_access = row_access;
            d.column_access = col_access;
            d.write_check_access = write_check;
            d.applied_policies = applied_policies;
            d.applied_masks = applied_masks;
            d.delegable = true;
            d.effective_execution_principal = is_sysadmin.then(|| NativeId::new("dbo"));
            return d;
        }

        // Database access itself requires CONNECT. Only enforced when discovery saw
        // CONNECT rows; hand-built fixtures omit them.
        let snapshot_tracks_connect = snapshot.grants.iter().any(|g| {
            g.resource.as_str() == DATABASE_SCOPE
                && g.action.as_str().eq_ignore_ascii_case("CONNECT")
        });
        if snapshot_tracks_connect && db_principal.is_some() {
            let connect = self.resolve(
                snapshot,
                &subjects,
                &root,
                &Target {
                    id: NativeId::new(DATABASE_SCOPE),
                    class: SecClass::Database,
                    schema: None,
                },
                "CONNECT",
                None,
            );
            let outcome = match connect.effect() {
                Some(Effect::Allow) => Outcome::Allowed,
                _ => Outcome::Denied,
            };
            d.prerequisites.push(PrerequisiteStatus {
                resource: NativeId::new(DATABASE_SCOPE),
                action: NativeAction::new("CONNECT"),
                outcome,
                detail: sim_text!(
                    "services.security_simulator.sqlserver.prerequisite.database_user_needs_connect_database_before",
                    "A database user needs CONNECT on the database before any object permission applies."
                ),
            });
            if outcome == Outcome::Denied {
                return deny_decision(
                    d,
                    sim_text!(
                        "services.security_simulator.sqlserver.reason.user_lacks_connect_database_revoked_denied",
                        "User lacks CONNECT on the database (revoked, denied, or guest disabled)."
                    ),
                    Evidence {
                        category: EvidenceCategory::ObjectPermissions,
                        summary: sim_text!(
                            "services.security_simulator.sqlserver.evidence.no_effective_connect_permission_database",
                            "No effective CONNECT permission on the database."
                        ),
                        source: "sys.database_permissions".to_string(),
                        is_runtime_observed: false,
                    },
                );
            }
        }

        // Object owners hold CONTROL that no DENY can remove.
        let owner_hit = matches!(target.class, SecClass::Object | SecClass::Schema)
            .then(|| resource.attributes.owner.as_ref())
            .flatten()
            .filter(|o| subjects.db.iter().any(|s| s == *o))
            .cloned();

        let resolution = if owner_hit.is_some() {
            Resolution::default()
        } else {
            self.resolve(
                snapshot,
                &subjects,
                &root,
                &target,
                &action_up,
                request.column.as_deref(),
            )
        };

        let mut authorization;
        if let Some(owner) = owner_hit {
            authorization = Outcome::Allowed;
            d.delegable = true;
            d.winning_paths.push(GrantPath {
                chain: subjects.chain_for(&owner, &root),
                grant_resource: request.resource.clone(),
                grant_action: request.action.clone(),
                effect: Effect::Allow,
                delegable: true,
                explanation: sim_text!(
                    "services.security_simulator.sqlserver.explanation.owns_holds_implicit_control_deny_cannot",
                    "'{owner}' owns '{resource_name}' and holds implicit CONTROL; DENY cannot be applied to an owner.",
                    owner = owner,
                    resource_name = resource.display_name
                ),
            });
            d.evidence.push(Evidence {
                category: EvidenceCategory::Ownership,
                summary: sim_text!(
                    "services.security_simulator.sqlserver.evidence.ownership_via",
                    "Ownership of '{resource_name}' via '{owner}'.",
                    resource_name = resource.display_name,
                    owner = owner
                ),
                source: "sys.objects.principal_id / sys.schemas.principal_id".to_string(),
                is_runtime_observed: false,
            });
        } else {
            d.evidence.extend(resolution.evidence);
            if resolution.via_server {
                d.limitations.push(
                    sim_text!(
                        "services.security_simulator.sqlserver.limitation.access_depends_server_level_permissions_mapped",
                        "Access depends on server-level permissions of the mapped login; EXECUTE AS USER probes carry only the database token and will not reproduce it."
                    ),
                );
            }
            if !resolution.column_denies.is_empty() {
                authorization = Outcome::Denied;
                for g in resolution.allows {
                    d.rejected_paths.push(RejectedPath {
                        chain: g.chain,
                        reason: sim_text!(
                            "services.security_simulator.sqlserver.reason.overridden_column_level_deny",
                            "Overridden by column-level DENY {action} on {resource}",
                            action = resolution.column_denies[0].grant_action,
                            resource = resolution.column_denies[0].grant_resource
                        ),
                    });
                }
                d.winning_paths = resolution.column_denies;
            } else if !resolution.denies.is_empty() {
                authorization = Outcome::Denied;
                for g in resolution.allows {
                    d.rejected_paths.push(RejectedPath {
                        chain: g.chain,
                        reason: sim_text!(
                            "services.security_simulator.sqlserver.reason.overridden_deny_active_role_scope_hierarchy",
                            "Overridden by DENY in active role/scope hierarchy."
                        ),
                    });
                }
                d.winning_paths = resolution.denies;
            } else if !resolution.allows.is_empty() {
                authorization = Outcome::Allowed;
                d.delegable = resolution.allows.iter().any(|g| g.delegable);
                let mut allows = resolution.allows.into_iter();
                d.winning_paths.extend(allows.next());
                d.alternate_paths.extend(allows);
                if !resolution.overridden_denies.is_empty() {
                    d.evidence.push(Evidence {
                        category: EvidenceCategory::ColumnPermissions,
                        summary: sim_text!(
                            "services.security_simulator.sqlserver.evidence.sql_server_precedence_exception_column_level",
                            "SQL Server precedence exception: a column-level GRANT overrides a table-level DENY held by the same principal (common criteria compliance is off)."
                        ),
                        source: "sys.database_permissions / sys.configurations".to_string(),
                        is_runtime_observed: false,
                    });
                    for g in resolution.overridden_denies {
                        d.rejected_paths.push(RejectedPath {
                            chain: g.chain,
                            reason: sim_text!(
                                "services.security_simulator.sqlserver.reason.table_level_deny_superseded_column_same",
                                "Table-level DENY superseded for this column by the same principal's column-level GRANT."
                            ),
                        });
                    }
                }
            } else if !resolution.column_only.is_empty() {
                authorization = Outcome::Conditional;
                let mut columns = BTreeSet::new();
                for (path, granted) in resolution.column_only {
                    columns.extend(granted);
                    d.alternate_paths.push(path);
                }
                for g in resolution.overridden_denies {
                    d.rejected_paths.push(RejectedPath {
                        chain: g.chain,
                        reason: sim_text!(
                            "services.security_simulator.sqlserver.reason.table_level_deny_superseded_column_same",
                            "Table-level DENY superseded for this column by the same principal's column-level GRANT."
                        ),
                    });
                }
                let list = columns.into_iter().collect::<Vec<_>>().join(", ");
                d.limitations.push(sim_text!(
                "services.security_simulator.mysql.limitation.granted_columns_statements_touching_other_columns",
                "{action_up} is granted only on columns ({list}); statements touching other columns (or SELECT *) are refused.",
                action_up = action_up,
                list = list
            ));
            } else {
                let server_scope_incomplete = (login.is_some()
                    || principal.attributes.mapped_login_unresolved)
                    && !self.is_azure_sql_db(&snapshot.engine_version)
                    && snapshot
                        .completeness
                        .get(&EvidenceCategory::ServerPermissions)
                        .is_some_and(|c| !c.is_complete());
                if !snapshot.category_complete(EvidenceCategory::ObjectPermissions)
                    || principal.attributes.external_membership_uncertain
                    || server_scope_incomplete
                {
                    authorization = Outcome::Unknown;
                    d.limitations.push(
                        sim_text!(
                            "services.security_simulator.sqlserver.limitation.no_explicit_grant_found_permission_group",
                            "No explicit GRANT found, and permission/group discovery is incomplete; reporting UNKNOWN instead of DENIED."
                        ),
                    );
                } else {
                    authorization = Outcome::Denied;
                    d.evidence.push(Evidence {
                        category: EvidenceCategory::ObjectPermissions,
                        summary: sim_text!(
                            "services.security_simulator.sqlserver.evidence.complete_permission_catalog_contains_no_matching",
                            "Complete permission catalog contains no matching GRANT or covering role authority."
                        ),
                        source: "sys.database_permissions".to_string(),
                        is_runtime_observed: false,
                    });
                }
            }
        }

        // Ownership chaining, EXECUTE AS, dynamic SQL, and module signing (AC09).
        if matches!(authorization, Outcome::Allowed | Outcome::Conditional)
            && is_module(resource.kind)
        {
            if let Some(ExecutionSecurityMode::Definer { run_as, .. }) =
                &resource.attributes.security_mode
            {
                d.effective_execution_principal = Some(run_as.clone());
                d.evidence.push(Evidence {
                    category: EvidenceCategory::RoutinesAndViews,
                    summary: sim_text!(
                        "services.security_simulator.sqlserver.evidence.module_switches_execution_context_via_execute",
                        "Module '{resource_name}' switches execution context via EXECUTE AS '{run_as}'.",
                        resource_name = resource.display_name,
                        run_as = run_as
                    ),
                    source: "sys.sql_modules.execute_as_principal_id".to_string(),
                    is_runtime_observed: false,
                });
            }
            let chain = self.check_module_chain(snapshot, resource, request, module_stack);
            d.prerequisites.extend(chain.prerequisites);
            d.rejected_paths.extend(chain.rejected);
            d.evidence.extend(chain.evidence);
            d.limitations.extend(chain.limitations);
            if chain.outcome != Outcome::Allowed {
                if chain.outcome == Outcome::Denied {
                    d.winning_paths.clear();
                    d.alternate_paths.clear();
                    d.delegable = false;
                }
                authorization = chain.outcome;
            }
        }
        d.authorization = authorization;

        let (row_access, write_check, applied_policies) = if authorization == Outcome::Denied {
            (DataOutcome::NoRows, DataOutcome::NoRows, Vec::new())
        } else {
            compute_sqlserver_rls_outcomes(snapshot, resource, &action_up)
        };
        if !applied_policies.is_empty() && authorization == Outcome::Allowed {
            d.evidence.push(Evidence {
                category: EvidenceCategory::RowPolicies,
                summary: sim_text!(
                    "services.security_simulator.sqlserver.evidence.active_sql_server_security_predicates_apply",
                    "Active SQL Server security predicates apply: {applied_policies_list}",
                    applied_policies_list = applied_policies.join(", ")
                ),
                source: "sys.security_predicates".to_string(),
                is_runtime_observed: false,
            });
        }

        let (column_access, applied_masks) = if authorization == Outcome::Denied {
            (DataOutcome::NotApplicable, Vec::new())
        } else {
            let owns = resource
                .attributes
                .owner
                .as_ref()
                .is_some_and(|o| subjects.db.contains(o));
            compute_sqlserver_mask_outcomes(
                snapshot,
                resource,
                request.column.as_deref(),
                |col| {
                    owns || self
                        .resolve(snapshot, &subjects, &root, &target, "UNMASK", Some(col))
                        .effect()
                        == Some(Effect::Allow)
                },
                request.session.has_client_encryption_keys,
            )
        };
        // When the statement itself may be refused, "all rows" or "all
        // columns" would overstate what the principal can read.
        let unless_unknown = |access: DataOutcome| {
            if authorization == Outcome::Unknown && access == DataOutcome::FullRows {
                DataOutcome::Unknown
            } else {
                access
            }
        };
        d.row_access = unless_unknown(row_access);
        d.write_check_access = write_check;
        d.applied_policies = applied_policies;
        d.column_access =
            if authorization == Outcome::Conditional && column_access == DataOutcome::FullRows {
                DataOutcome::Unknown
            } else {
                unless_unknown(column_access)
            };
        d.applied_masks = applied_masks;
        d
    }

    /// Resolves one permission for the subject set against catalog rows, fixed-role rows,
    /// and the builtin hierarchy.
    fn resolve(
        &self,
        snapshot: &SecuritySnapshot,
        subjects: &Subjects,
        root: &NativeId,
        target: &Target,
        action_up: &str,
        column: Option<&str>,
    ) -> Resolution {
        let covering = covering_permissions(target.class, action_up);
        let mut rows: Vec<PermRow> = Vec::new();
        for subject in &subjects.db {
            for (perm, effect) in fixed_database_role_rows(subject.as_str()) {
                rows.push(PermRow {
                    subject: subject.clone(),
                    resource: NativeId::new(DATABASE_SCOPE),
                    class: SecClass::Database,
                    action_up: (*perm).to_string(),
                    columns: Vec::new(),
                    effect: *effect,
                    delegable: false,
                    implicit: true,
                    source: None,
                });
            }
        }
        for subject in &subjects.server {
            for perm in fixed_server_role_rows(server_role_name(subject)) {
                rows.push(PermRow {
                    subject: subject.clone(),
                    resource: NativeId::new(SERVER_SCOPE),
                    class: SecClass::Server,
                    action_up: (*perm).to_string(),
                    columns: Vec::new(),
                    effect: Effect::Allow,
                    delegable: false,
                    implicit: true,
                    source: None,
                });
            }
        }
        // Schema owners hold CONTROL on the schema (and so on every object in it).
        if let Some(schema_id) = &target.schema
            && let Some(owner) = snapshot
                .resource(schema_id)
                .and_then(|s| s.attributes.owner.clone())
            && subjects.db.contains(&owner)
        {
            rows.push(PermRow {
                subject: owner,
                resource: schema_id.clone(),
                class: SecClass::Schema,
                action_up: "CONTROL".to_string(),
                columns: Vec::new(),
                effect: Effect::Allow,
                delegable: true,
                implicit: true,
                source: None,
            });
        }
        for g in &snapshot.grants {
            if g.effect == Effect::Revoke || !subjects.contains(&g.subject) {
                continue;
            }
            rows.push(PermRow {
                subject: g.subject.clone(),
                resource: g.resource.clone(),
                class: class_for_resource_id(snapshot, &g.resource, false),
                action_up: g.action.as_str().trim().to_ascii_uppercase(),
                columns: g.columns.clone(),
                effect: g.effect,
                delegable: g.delegable,
                implicit: false,
                source: g.provenance.as_ref().map(|p| p.source_object.clone()),
            });
        }

        let mut res = Resolution::default();
        let closed = closed_columns(snapshot, subjects, &target.id, action_up);
        let mut excepted: Vec<GrantPath> = Vec::new();
        let mut column_allows: Vec<(NativeId, GrantPath)> = Vec::new();
        let mut object_denies: Vec<(NativeId, GrantPath)> = Vec::new();
        let mut column_only: Vec<(NativeId, GrantPath, Vec<String>)> = Vec::new();
        let mut overridden_for: Vec<NativeId> = Vec::new();
        for row in rows {
            if !covering.contains(&(row.class, row.action_up.clone())) {
                continue;
            }
            let in_scope = match row.class {
                SecClass::Object => target.class == SecClass::Object && row.resource == target.id,
                SecClass::Schema => {
                    (target.class == SecClass::Schema && row.resource == target.id)
                        || target.schema.as_ref() == Some(&row.resource)
                }
                SecClass::Database => {
                    target.class != SecClass::Server && target.class != SecClass::Login
                }
                SecClass::Server => true,
                SecClass::User | SecClass::Role | SecClass::Login => row.resource == target.id,
            };
            if !in_scope {
                continue;
            }
            if let Some(src) = &row.source {
                res.evidence.push(Evidence {
                    category: if row.columns.is_empty() {
                        if row.class == SecClass::Server {
                            EvidenceCategory::ServerPermissions
                        } else {
                            EvidenceCategory::ObjectPermissions
                        }
                    } else {
                        EvidenceCategory::ColumnPermissions
                    },
                    summary: sim_text!(
                        "services.security_simulator.sqlserver.evidence.message",
                        "{effect} {action_up} on {resource} to {subject}",
                        effect = format!("{:?}", row.effect),
                        action_up = row.action_up,
                        resource = row.resource,
                        subject = row.subject
                    ),
                    source: src.clone(),
                    is_runtime_observed: false,
                });
            }
            let chain = subjects.chain_for(&row.subject, root);
            let scope_label = if row.columns.is_empty() {
                row.resource.to_string()
            } else {
                format!("{}({})", row.resource, row.columns.join(", "))
            };
            let explanation: SimText = if row.implicit {
                sim_text!(
                    "services.security_simulator.sqlserver.explanation.implicit_permission",
                    "Implicit {effect} {action_up} on {scope_label} via '{subject}'",
                    effect = format!("{:?}", row.effect),
                    action_up = row.action_up,
                    scope_label = scope_label,
                    subject = row.subject
                )
            } else {
                sim_text!(
                    "services.security_simulator.sqlserver.explanation.explicit_permission",
                    "{effect} {action_up} on {scope_label}",
                    effect = format!("{:?}", row.effect),
                    action_up = row.action_up,
                    scope_label = scope_label
                )
            };
            let gp = GrantPath {
                chain,
                grant_resource: row.resource.clone(),
                grant_action: NativeAction::new(row.action_up.clone()),
                effect: row.effect,
                delegable: row.delegable,
                explanation,
            };

            if !row.columns.is_empty() {
                match column {
                    Some(col) if row.columns.iter().any(|c| c.eq_ignore_ascii_case(col)) => {
                        match row.effect {
                            Effect::Deny => res.column_denies.push(gp),
                            _ => column_allows.push((row.subject.clone(), gp)),
                        }
                    }
                    // Reading every column fails when any column carries a DENY.
                    None if row.effect == Effect::Deny => res.column_denies.push(GrantPath {
                        explanation: sim_text!(
                            "services.security_simulator.sqlserver.explanation.column_level_deny_blocks_full_row",
                            "Column-level DENY {action_up}({columns_list}) blocks full-row {action_up_2} on {resource}",
                            action_up = row.action_up,
                            columns_list = row.columns.join(", "),
                            action_up_2 = action_up,
                            resource = row.resource
                        ),
                        ..gp
                    }),
                    None => {
                        column_allows.push((row.subject.clone(), gp.clone()));
                        column_only.push((row.subject.clone(), gp, row.columns.clone()));
                    }
                    Some(_) => {}
                }
                continue;
            }
            // Nothing is checked for a server administrator or for the schema's owner.
            let checked =
                row.class != SecClass::Server && !(row.class == SecClass::Schema && row.implicit);
            if checked && row.effect == Effect::Allow && !closed.is_empty() {
                match column {
                    Some(col) if closed.iter().any(|c| c.eq_ignore_ascii_case(col)) => continue,
                    Some(_) => {}
                    None => excepted.push(GrantPath {
                        explanation: sim_text!(
                            "services.security_simulator.sqlserver.explanation.revoked_columns_block_full_row",
                            "{action_up} was revoked on the columns {columns_list} of {resource}, so reading or changing every column fails",
                            action_up = action_up,
                            columns_list = closed.join(", "),
                            resource = target.id
                        ),
                        ..gp.clone()
                    }),
                }
            }
            match row.effect {
                Effect::Deny if row.class == SecClass::Object && !row.implicit => {
                    object_denies.push((row.subject.clone(), gp));
                }
                Effect::Deny => res.denies.push(gp),
                _ => res.allows.push(gp),
            }
        }

        // Another right without such a gap reaches every column.
        if excepted.len() == res.allows.len() {
            res.column_denies.append(&mut excepted);
        }

        // A table-level DENY is overridden for a column when the same principal also
        // holds a column-level GRANT on it, unless common criteria compliance is on.
        for (subject, deny) in object_denies {
            let overridden = !snapshot.config.sqlserver_common_criteria
                && column_allows.iter().any(|(s, _)| s == &subject);
            if overridden {
                overridden_for.push(subject);
                res.overridden_denies.push(deny);
            } else {
                res.denies.push(deny);
            }
        }
        if column.is_some() {
            let mut col_paths: Vec<GrantPath> =
                column_allows.into_iter().map(|(_, gp)| gp).collect();
            col_paths.append(&mut res.allows);
            res.allows = col_paths;
        } else if !res.overridden_denies.is_empty() {
            // The DENY still holds for every other column.
            res.allows.clear();
        }
        // A column is readable when each holder of such a DENY also has the
        // column granted.
        let granted_to = |subject: &NativeId, name: &str| {
            column_only.iter().any(|(holder, _, columns)| {
                holder == subject && columns.iter().any(|c| c.eq_ignore_ascii_case(name))
            })
        };
        for (_, path, columns) in &column_only {
            let open: Vec<String> = columns
                .iter()
                .filter(|name| overridden_for.iter().all(|s| granted_to(s, name)))
                .cloned()
                .collect();
            if !open.is_empty() {
                res.column_only.push((path.clone(), open));
            }
        }
        if column.is_none() && res.column_only.is_empty() {
            res.denies.append(&mut res.overridden_denies);
        }
        res.via_server =
            !res.allows.is_empty() && res.allows.iter().all(|g| g.chain.iter().any(is_server_id));
        res
    }

    /// Walks a module's static dependencies: same-owner links skip the permission check,
    /// owner changes check the execution principal (or the signer), and dynamic SQL in an
    /// unsigned caller-context module breaks the chain.
    fn check_module_chain(
        &self,
        snapshot: &SecuritySnapshot,
        module: &Resource,
        request: &AccessRequest,
        module_stack: &mut Vec<NativeId>,
    ) -> ChainOutcome {
        let mut out = ChainOutcome::allowed();
        if module_stack.contains(&module.id) || module_stack.len() >= MAX_CHAIN_DEPTH {
            out.merge(Outcome::Unknown);
            out.limitations.push(sim_text!(
                "services.security_simulator.sqlserver.limitation.ownership_chain_walk_stopped_dependency_cycle",
                "Ownership-chain walk stopped at '{module_name}': dependency cycle or depth limit reached.",
                module_name = module.display_name
            ));
            return out;
        }
        module_stack.push(module.id.clone());

        let definer = match &module.attributes.security_mode {
            Some(ExecutionSecurityMode::Definer { run_as, .. }) => Some(run_as.clone()),
            _ => None,
        };
        let exec_principal = definer.clone().unwrap_or_else(|| request.principal.clone());
        let signer = module
            .attributes
            .is_signed_module
            .then(|| module.attributes.signing_principal.clone())
            .flatten();

        if module.attributes.has_dynamic_sql {
            if definer.is_none() && !module.attributes.is_signed_module {
                out.merge(Outcome::Conditional);
                out.limitations.push(
                    sim_text!(
                        "services.security_simulator.sqlserver.limitation.routine_contains_dynamic_sql_breaks_ownership",
                        "Routine contains dynamic SQL that breaks ownership chaining; runtime success depends on caller permissions over dynamically constructed targets."
                    ),
                );
            } else {
                out.limitations.push(if definer.is_some() {
                    sim_text!(
                        "services.security_simulator.sqlserver.limitation.dynamic_sql_checked_against_execute_as",
                        "Routine contains dynamic SQL; its targets are checked against the EXECUTE AS principal '{principal}' and are not statically known.",
                        principal = exec_principal
                    )
                } else {
                    sim_text!(
                        "services.security_simulator.sqlserver.limitation.dynamic_sql_checked_against_caller_and_certificate",
                        "Routine contains dynamic SQL; its targets are checked against the caller plus the signing certificate's user and are not statically known."
                    )
                });
            }
        }

        for dep_id in &module.attributes.dependencies {
            let Some(dep) = snapshot.resource(dep_id) else {
                out.merge(Outcome::Unknown);
                out.limitations.push(sim_text!(
                    "services.security_simulator.sqlserver.limitation.dependency_outside_discovered_scope_cross_database",
                    "Dependency '{dep_id}' of '{module_name}' is outside the discovered scope (cross-database or not captured); ownership chain cannot be verified.",
                    dep_id = dep_id,
                    module_name = module.display_name
                ));
                continue;
            };
            let same_owner = module.attributes.owner.is_some()
                && module.attributes.owner == dep.attributes.owner;
            if same_owner {
                out.evidence.push(Evidence {
                    category: EvidenceCategory::Ownership,
                    summary: sim_text!(
                        "services.security_simulator.sqlserver.evidence.ownership_chain_intact_under_owner_underlying",
                        "Ownership chain intact from '{module_name}' to '{dep_name}' under owner '{owner}'; underlying permission check skipped.",
                        module_name = module.display_name,
                        dep_name = dep.display_name,
                        owner = module.attributes.owner.as_ref().map(|o| o.as_str()).unwrap_or_default()
                    ),
                    source: "SQL Server ownership chaining".to_string(),
                    is_runtime_observed: false,
                });
                if is_module(dep.kind) {
                    let nested = self.check_module_chain(snapshot, dep, request, module_stack);
                    out.absorb(nested);
                }
                continue;
            }

            let action = dependency_action(dep.kind);
            let check = |who: &NativeId, stack: &mut Vec<NativeId>| {
                let dep_req =
                    AccessRequest::new(who.clone(), dep_id.clone(), NativeAction::new(action))
                        .with_session(if *who == request.principal {
                            request.session.clone()
                        } else {
                            SessionContext::default()
                        });
                let nested = self.evaluate_inner(snapshot, &dep_req, stack);
                (nested.authorization, nested.limitations)
            };
            let (mut outcome, nested_limits) = check(&exec_principal, module_stack);
            if outcome != Outcome::Allowed
                && let Some(sig) = &signer
                && check(sig, module_stack).0 == Outcome::Allowed
            {
                outcome = Outcome::Allowed;
                out.evidence.push(Evidence {
                    category: EvidenceCategory::RoutinesAndViews,
                    summary: sim_text!(
                        "services.security_simulator.sqlserver.evidence.signature_adds_permissions_covers",
                        "Signature on '{module_name}' adds permissions of '{signer}', which covers {action} on '{dep_name}'.",
                        module_name = module.display_name,
                        signer = sig,
                        action = action,
                        dep_name = dep.display_name
                    ),
                    source: "sys.crypt_properties".to_string(),
                    is_runtime_observed: false,
                });
            }
            if matches!(outcome, Outcome::Unknown | Outcome::Conditional) {
                for l in nested_limits {
                    if !out.limitations.contains(&l) {
                        out.limitations.push(l);
                    }
                }
            }
            out.prerequisites.push(PrerequisiteStatus {
                resource: dep_id.clone(),
                action: NativeAction::new(action),
                outcome,
                detail: {
                    let module_owner = module
                        .attributes
                        .owner
                        .as_ref()
                        .map(|o| o.as_str())
                        .unwrap_or("?");
                    let dep_owner = dep
                        .attributes
                        .owner
                        .as_ref()
                        .map(|o| o.as_str())
                        .unwrap_or("?");
                    if definer.is_some() {
                        sim_text!(
                            "services.security_simulator.sqlserver.prerequisite.broken_chain_requires_execute_as_permission",
                            "Broken ownership chain ('{module}' owned by {module_owner}, '{dependency}' owned by {dependency_owner}) requires the EXECUTE AS principal '{principal}' to hold permission on the referenced object.",
                            module = module.display_name,
                            module_owner = module_owner,
                            dependency = dep.display_name,
                            dependency_owner = dep_owner,
                            principal = exec_principal
                        )
                    } else {
                        sim_text!(
                            "services.security_simulator.sqlserver.prerequisite.broken_chain_requires_caller_permission",
                            "Broken ownership chain ('{module}' owned by {module_owner}, '{dependency}' owned by {dependency_owner}) requires the caller to hold permission on the referenced object.",
                            module = module.display_name,
                            module_owner = module_owner,
                            dependency = dep.display_name,
                            dependency_owner = dep_owner
                        )
                    }
                },
            });
            if outcome == Outcome::Denied {
                out.rejected.push(RejectedPath {
                    chain: vec![exec_principal.clone(), dep_id.clone()],
                    reason: sim_text!(
                        "services.security_simulator.sqlserver.reason.broken_ownership_chain_lacks",
                        "Broken ownership chain to '{dep_id}' and '{exec_principal}' lacks {action}.",
                        dep_id = dep_id,
                        exec_principal = exec_principal,
                        action = action
                    ),
                });
            }
            out.merge(outcome);
        }
        module_stack.pop();
        out
    }
}

/// True when the snapshot's guest user holds CONNECT (guest is disabled by default).
fn guest_enabled(snapshot: &SecuritySnapshot) -> bool {
    snapshot.grants.iter().any(|g| {
        g.subject.as_str().eq_ignore_ascii_case("guest")
            && g.resource.as_str() == DATABASE_SCOPE
            && g.action.as_str().eq_ignore_ascii_case("CONNECT")
            && g.effect == Effect::Allow
    })
}

/// Whether `name` is the collector's login or database user (`"login (db user: user)"`).
fn collector_is(collector_identity: &str, name: &str) -> bool {
    let (login, user) = match collector_identity.split_once(" (db user: ") {
        Some((l, rest)) => (l, rest.trim_end_matches(')')),
        None => (collector_identity, collector_identity),
    };
    login.eq_ignore_ascii_case(name) || user.eq_ignore_ascii_case(name)
}

/// Validates a permission name against the T-SQL permission keywords before it is
/// interpolated into a script.
fn tsql_permission(action: &NativeAction) -> Result<String, UnsupportedChange> {
    let perm = action.as_str().trim().to_ascii_uppercase();
    let known = perm == "ALL"
        || hierarchy_index().keys().any(|(_, p)| *p == perm)
        || PERMISSION_HIERARCHY
            .iter()
            .any(|row| row.2 == perm || row.4 == perm);
    if known && perm.chars().all(|c| c.is_ascii_uppercase() || c == ' ') {
        Ok(perm)
    } else {
        Err(UnsupportedChange {
            reason: sim_text!(
                "services.security_simulator.sqlserver.unsupported.not_sql_server_permission_name",
                "'{action}' is not a SQL Server permission name.",
                action = action.as_str()
            ),
        })
    }
}

/// The `ON ...` clause for a securable id, or nothing for database/server scope.
fn tsql_securable(resource: &NativeId) -> Result<String, UnsupportedChange> {
    let map_q = |r: Result<String, ProbeError>| {
        r.map_err(|e| UnsupportedChange {
            reason: SimText::raw(e.to_string()),
        })
    };
    let s = resource.as_str();
    Ok(if s == DATABASE_SCOPE || s == SERVER_SCOPE {
        String::new()
    } else if let Some(sc) = s.strip_prefix("schema:") {
        format!(" ON SCHEMA::{}", map_q(quote_tsql_ident(sc))?)
    } else if let Some(p) = s.strip_prefix(PRINCIPAL_PREFIX) {
        format!(" ON USER::{}", map_q(quote_tsql_ident(p))?)
    } else if let Some(l) = s.strip_prefix(SERVER_PREFIX) {
        format!(" ON LOGIN::{}", map_q(quote_tsql_ident(l))?)
    } else {
        format!(
            " ON {}",
            map_q(quote_tsql_parts(&resource_name_parts(None, s)))?
        )
    })
}

/// Expands one `sys.security_predicates` row into the predicate kinds it enforces.
fn predicate_kinds(
    predicate_type: &str,
    operation: Option<&str>,
) -> Vec<(SqlServerPredicateKind, PolicyCommand)> {
    if predicate_type.eq_ignore_ascii_case("FILTER") {
        return vec![(SqlServerPredicateKind::Filter, PolicyCommand::Select)];
    }
    let all = [
        (
            SqlServerPredicateKind::BlockAfterInsert,
            PolicyCommand::Insert,
        ),
        (
            SqlServerPredicateKind::BlockAfterUpdate,
            PolicyCommand::Update,
        ),
        (
            SqlServerPredicateKind::BlockBeforeUpdate,
            PolicyCommand::Update,
        ),
        (
            SqlServerPredicateKind::BlockBeforeDelete,
            PolicyCommand::Delete,
        ),
    ];
    match operation.map(|o| o.trim().to_ascii_uppercase()) {
        Some(op) if op == "AFTER INSERT" => vec![all[0]],
        Some(op) if op == "AFTER UPDATE" => vec![all[1]],
        Some(op) if op == "BEFORE UPDATE" => vec![all[2]],
        Some(op) if op == "BEFORE DELETE" => vec![all[3]],
        _ => all.to_vec(),
    }
}

fn compute_sqlserver_rls_outcomes(
    snapshot: &SecuritySnapshot,
    resource: &Resource,
    action_up: &str,
) -> (DataOutcome, DataOutcome, Vec<String>) {
    let mut filter_names = Vec::new();
    let mut block_names = Vec::new();
    for pol in &snapshot.policies {
        if !pol.enabled || pol.resource != resource.id {
            continue;
        }
        match pol.sql_server_kind {
            Some(SqlServerPredicateKind::Filter) | None if pol.using_predicate.is_some() => {
                // FILTER predicates silently drop rows for SELECT, UPDATE, and DELETE.
                if matches!(action_up, "SELECT" | "UPDATE" | "DELETE") {
                    filter_names.push(format!("{} (FILTER)", pol.name));
                }
            }
            Some(kind) => {
                let applies = match kind {
                    SqlServerPredicateKind::BlockAfterInsert => action_up == "INSERT",
                    SqlServerPredicateKind::BlockAfterUpdate
                    | SqlServerPredicateKind::BlockBeforeUpdate => action_up == "UPDATE",
                    SqlServerPredicateKind::BlockBeforeDelete => action_up == "DELETE",
                    SqlServerPredicateKind::Filter => false,
                };
                // Hand-built fixtures model a block with an unspecified operation as
                // BlockAfterUpdate; keep it visible on every write path.
                let legacy_all_ops = kind == SqlServerPredicateKind::BlockAfterUpdate
                    && matches!(action_up, "INSERT" | "DELETE")
                    && !snapshot.policies.iter().any(|p| {
                        p.resource == resource.id
                            && p.name == pol.name
                            && p.sql_server_kind.is_some_and(|k| {
                                k != SqlServerPredicateKind::BlockAfterUpdate
                                    && k != SqlServerPredicateKind::Filter
                            })
                    });
                let label = format!("{} ({kind:?})", pol.name);
                if (applies || legacy_all_ops) && !block_names.contains(&label) {
                    block_names.push(label);
                }
            }
            None => {}
        }
    }
    let row_access = if filter_names.is_empty() {
        DataOutcome::FullRows
    } else {
        DataOutcome::FilteredRows
    };
    let write_check = if block_names.is_empty() {
        DataOutcome::FullRows
    } else {
        DataOutcome::FilteredRows
    };
    let mut all = filter_names;
    all.extend(block_names);
    (row_access, write_check, all)
}

fn compute_sqlserver_mask_outcomes(
    snapshot: &SecuritySnapshot,
    resource: &Resource,
    requested_col: Option<&str>,
    has_unmask: impl Fn(&str) -> bool,
    has_client_keys: bool,
) -> (DataOutcome, Vec<String>) {
    let mut outcome = DataOutcome::FullRows;
    let mut names = Vec::new();
    for mask in &snapshot.masks {
        if mask.resource != resource.id {
            continue;
        }
        if let Some(col) = requested_col
            && !mask.column.eq_ignore_ascii_case(col)
        {
            continue;
        }
        match mask.kind {
            MaskKind::AlwaysEncryptedDeterministic | MaskKind::AlwaysEncryptedRandomized
                if !has_client_keys =>
            {
                outcome = DataOutcome::Encrypted;
                names.push(format!(
                    "{} (Always Encrypted: client key required)",
                    mask.column
                ));
            }
            MaskKind::DynamicDataMask
                if outcome != DataOutcome::Encrypted && !has_unmask(&mask.column) =>
            {
                outcome = DataOutcome::Masked;
                names.push(format!("{} ({})", mask.column, mask.mask_expression));
            }
            _ => {}
        }
    }
    (outcome, names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> SecuritySnapshot {
        let mut snap = SecuritySnapshot::empty(
            "t",
            "c",
            "c",
            DatabaseType::SqlServer,
            crate::security_simulator::core::ScopeId::database("c", "db"),
        );
        for cat in [
            EvidenceCategory::Principals,
            EvidenceCategory::RoleMemberships,
            EvidenceCategory::ObjectPermissions,
            EvidenceCategory::ColumnPermissions,
            EvidenceCategory::Ownership,
            EvidenceCategory::RoutinesAndViews,
            EvidenceCategory::ServerPermissions,
        ] {
            snap.completeness
                .insert(cat, EvidenceCompleteness::Complete);
        }
        snap.resources.push(Resource {
            id: NativeId::new("schema:dbo"),
            display_name: "dbo".into(),
            kind: ResourceKind::Schema,
            scope: snap.scope.clone(),
            parent: None,
            attributes: ResourceAttributes {
                owner: Some(NativeId::new("dbo")),
                ..Default::default()
            },
            provenance: None,
        });
        snap
    }

    fn user(snap: &mut SecuritySnapshot, name: &str, login: Option<&str>) {
        snap.principals.push(Principal {
            id: NativeId::new(name),
            display_name: name.into(),
            kind: PrincipalKind::DatabaseUser,
            scope: snap.scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                can_login: true,
                mapped_login: login.map(|l| NativeId::new(format!("server:{l}"))),
                ..Default::default()
            },
            provenance: None,
        });
        if let Some(l) = login {
            snap.principals.push(Principal {
                id: NativeId::new(format!("server:{l}")),
                display_name: l.into(),
                kind: PrincipalKind::Login,
                scope: snap.scope.clone(),
                attributes: PrincipalAttributes {
                    inherit_privileges: true,
                    can_login: true,
                    ..Default::default()
                },
                provenance: None,
            });
            snap.identity_mappings.push(IdentityMapping {
                from_principal: NativeId::new(format!("server:{l}")),
                to_principal: NativeId::new(name),
                kind: IdentityMappingKind::LoginToDatabaseUserSid,
                target_scope: None,
                verified: true,
                provenance: None,
            });
        }
    }

    fn object(snap: &mut SecuritySnapshot, id: &str, kind: ResourceKind, owner: &str) {
        snap.resources.push(Resource {
            id: NativeId::new(id),
            display_name: id.into(),
            kind,
            scope: snap.scope.clone(),
            parent: Some(NativeId::new("schema:dbo")),
            attributes: ResourceAttributes {
                owner: Some(NativeId::new(owner)),
                security_mode: is_module(kind).then_some(ExecutionSecurityMode::OwnerChained),
                ..Default::default()
            },
            provenance: None,
        });
    }

    fn member(snap: &mut SecuritySnapshot, member: &str, role: &str) {
        snap.memberships.push(Membership {
            grantor: None,
            member: NativeId::new(member),
            role: NativeId::new(role),
            options: MembershipOptions::default(),
            provenance: None,
        });
    }

    fn grant(
        snap: &mut SecuritySnapshot,
        subject: &str,
        resource: &str,
        action: &str,
        effect: Effect,
        cols: &[&str],
    ) {
        snap.grants.push(Grant {
            subject: NativeId::new(subject),
            resource: NativeId::new(resource),
            action: NativeAction::new(action),
            columns: cols.iter().map(|c| c.to_string()).collect(),
            effect,
            grantor: None,
            delegable: false,
            is_default_acl: false,
            is_future_grant: false,
            host_scope: None,
            condition: None,
            provenance: None,
        });
    }

    fn eval(
        snap: &SecuritySnapshot,
        who: &str,
        what: &str,
        action: &str,
        col: Option<&str>,
    ) -> Decision {
        let mut req = AccessRequest::new(who, what, action);
        if let Some(c) = col {
            req = req.with_column(c);
        }
        SqlServerSecurityAdapter::new(DatabaseType::SqlServer).evaluate(snap, &req)
    }

    #[test]
    fn db_owner_is_subject_to_explicit_deny() {
        let mut snap = snapshot();
        user(&mut snap, "u", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        member(&mut snap, "u", "db_owner");
        assert_eq!(
            eval(&snap, "u", "dbo.t", "SELECT", None).authorization,
            Outcome::Allowed
        );
        grant(&mut snap, "u", "dbo.t", "SELECT", Effect::Deny, &[]);
        assert_eq!(
            eval(&snap, "u", "dbo.t", "SELECT", None).authorization,
            Outcome::Denied
        );
    }

    #[test]
    fn sysadmin_login_and_dbo_bypass_deny_but_control_server_does_not() {
        let mut snap = snapshot();
        user(&mut snap, "sa_user", Some("sa_login"));
        user(&mut snap, "cs_user", Some("cs_login"));
        snap.principals.push(Principal {
            id: NativeId::new("server:sysadmin"),
            display_name: "sysadmin".into(),
            kind: PrincipalKind::Role,
            scope: snap.scope.clone(),
            attributes: PrincipalAttributes {
                inherit_privileges: true,
                is_fixed_role: true,
                ..Default::default()
            },
            provenance: None,
        });
        member(&mut snap, "server:sa_login", "server:sysadmin");
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        grant(&mut snap, "sa_user", "dbo.t", "SELECT", Effect::Deny, &[]);
        grant(&mut snap, "cs_user", "dbo.t", "SELECT", Effect::Deny, &[]);
        grant(
            &mut snap,
            "server:cs_login",
            SERVER_SCOPE,
            "CONTROL SERVER",
            Effect::Allow,
            &[],
        );
        assert_eq!(
            eval(&snap, "sa_user", "dbo.t", "SELECT", None).authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&snap, "cs_user", "dbo.t", "SELECT", None).authorization,
            Outcome::Denied
        );
        // Without the DENY, CONTROL SERVER covers SELECT through the hierarchy.
        snap.grants.retain(|g| g.subject.as_str() != "cs_user");
        let dec = eval(&snap, "cs_user", "dbo.t", "SELECT", None);
        assert_eq!(dec.authorization, Outcome::Allowed);
        assert!(dec.limitations.iter().any(|l| l.contains("server-level")));
    }

    #[test]
    fn fixed_deny_role_is_never_overridden_by_column_grant() {
        let mut snap = snapshot();
        user(&mut snap, "u", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        member(&mut snap, "u", "db_denydatareader");
        grant(&mut snap, "u", "dbo.t", "SELECT", Effect::Allow, &["id"]);
        assert_eq!(
            eval(&snap, "u", "dbo.t", "SELECT", Some("id")).authorization,
            Outcome::Denied
        );
    }

    /// As SQL Server 2022 answers: only the same right on the table opens the column.
    #[test]
    fn a_column_revoked_under_a_table_grant_stays_closed() {
        let mut snap = snapshot();
        user(&mut snap, "u", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        grant(&mut snap, "u", "dbo.t", "SELECT", Effect::Allow, &[]);
        grant(&mut snap, "u", "dbo.t", "CONTROL", Effect::Allow, &[]);
        grant(&mut snap, "u", "schema:dbo", "SELECT", Effect::Allow, &[]);
        grant(&mut snap, "u", "dbo.t", "SELECT", Effect::Revoke, &["pay"]);
        let ask = |snap: &SecuritySnapshot, column| {
            eval(snap, "u", "dbo.t", "SELECT", column).authorization
        };
        assert_ne!(ask(&snap, Some("pay")), Outcome::Allowed);
        assert_eq!(ask(&snap, Some("id")), Outcome::Allowed);
        assert_ne!(ask(&snap, None), Outcome::Allowed);
        member(&mut snap, "u", "db_datareader");
        assert_ne!(ask(&snap, Some("pay")), Outcome::Allowed);
        member(&mut snap, "u", "readers");
        grant(&mut snap, "readers", "dbo.t", "SELECT", Effect::Allow, &[]);
        assert_eq!(ask(&snap, Some("pay")), Outcome::Allowed);
        assert_eq!(ask(&snap, None), Outcome::Allowed);
    }

    #[test]
    fn column_grant_overrides_only_same_principal_table_deny() {
        let mut snap = snapshot();
        user(&mut snap, "same", None);
        user(&mut snap, "split", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        grant(&mut snap, "same", "dbo.t", "SELECT", Effect::Deny, &[]);
        grant(&mut snap, "same", "dbo.t", "SELECT", Effect::Allow, &["id"]);
        member(&mut snap, "split", "r_deny");
        grant(&mut snap, "r_deny", "dbo.t", "SELECT", Effect::Deny, &[]);
        grant(
            &mut snap,
            "split",
            "dbo.t",
            "SELECT",
            Effect::Allow,
            &["id"],
        );
        assert_eq!(
            eval(&snap, "same", "dbo.t", "SELECT", Some("id")).authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&snap, "same", "dbo.t", "SELECT", Some("c2")).authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&snap, "split", "dbo.t", "SELECT", Some("id")).authorization,
            Outcome::Denied
        );
        snap.config.sqlserver_common_criteria = true;
        assert_eq!(
            eval(&snap, "same", "dbo.t", "SELECT", Some("id")).authorization,
            Outcome::Denied
        );
    }

    /// Columns that are open are named, whoever opened them, and a DENY on the
    /// table leaves those of the same principal open.
    #[test]
    fn a_grant_on_columns_is_no_denial_of_the_table() {
        let mut snap = snapshot();
        user(&mut snap, "u", None);
        user(&mut snap, "none", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        member(&mut snap, "u", "readers");
        grant(
            &mut snap,
            "readers",
            "dbo.t",
            "SELECT",
            Effect::Allow,
            &["id"],
        );
        grant(&mut snap, "u", "dbo.t", "SELECT", Effect::Allow, &["city"]);
        let whole = |snap: &SecuritySnapshot| eval(snap, "u", "dbo.t", "SELECT", None);
        let names = |d: &Decision, list: &str| {
            let texts: Vec<_> = d.limitations.iter().map(ToString::to_string).collect();
            assert!(texts.iter().any(|text| text.contains(list)), "{texts:?}");
        };
        let open = whole(&snap);
        assert_eq!(open.authorization, Outcome::Conditional);
        assert_eq!(open.row_access, DataOutcome::FullRows);
        names(&open, "(city, id)");
        let other = eval(&snap, "none", "dbo.t", "SELECT", None);
        assert_eq!(other.authorization, Outcome::Denied);

        // Whatever opens the whole table elsewhere, the DENY closes the rest.
        grant(&mut snap, "u", "dbo.t", "SELECT", Effect::Deny, &[]);
        member(&mut snap, "u", "db_datareader");
        let closed = whole(&snap);
        assert_eq!(closed.authorization, Outcome::Conditional);
        names(&closed, "(city)");
        assert_eq!(closed.column_access, DataOutcome::Unknown);
        assert!(!closed.rejected_paths.is_empty());
        let id = eval(&snap, "u", "dbo.t", "SELECT", Some("id"));
        assert_eq!(id.authorization, Outcome::Denied);
        snap.config.sqlserver_common_criteria = true;
        assert_eq!(whole(&snap).authorization, Outcome::Denied);
        snap.config.sqlserver_common_criteria = false;
        grant(&mut snap, "readers", "dbo.t", "SELECT", Effect::Deny, &[]);
        snap.grants
            .retain(|g| g.subject.as_str() != "readers" || g.effect == Effect::Deny);
        assert_eq!(whole(&snap).authorization, Outcome::Denied);
    }

    #[test]
    fn schema_deny_beats_column_grant_and_control_deny_beats_select_grant() {
        let mut snap = snapshot();
        user(&mut snap, "a", None);
        user(&mut snap, "b", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        grant(&mut snap, "a", "schema:dbo", "SELECT", Effect::Deny, &[]);
        grant(&mut snap, "a", "dbo.t", "SELECT", Effect::Allow, &["id"]);
        grant(&mut snap, "b", "dbo.t", "CONTROL", Effect::Deny, &[]);
        grant(&mut snap, "b", "dbo.t", "SELECT", Effect::Allow, &[]);
        assert_eq!(
            eval(&snap, "a", "dbo.t", "SELECT", Some("id")).authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&snap, "b", "dbo.t", "SELECT", None).authorization,
            Outcome::Denied
        );
    }

    #[test]
    fn hierarchy_covers_database_grants_and_alter_does_not_imply_select() {
        let mut snap = snapshot();
        user(&mut snap, "db", None);
        user(&mut snap, "alt", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        grant(
            &mut snap,
            "db",
            DATABASE_SCOPE,
            "SELECT",
            Effect::Allow,
            &[],
        );
        grant(&mut snap, "alt", "dbo.t", "ALTER", Effect::Allow, &[]);
        assert_eq!(
            eval(&snap, "db", "dbo.t", "SELECT", None).authorization,
            Outcome::Allowed
        );
        assert_eq!(
            eval(&snap, "alt", "dbo.t", "SELECT", None).authorization,
            Outcome::Denied
        );
        assert!(
            covering_permissions(SecClass::Object, "SELECT")
                .contains(&(SecClass::Server, "SELECT ALL USER SECURABLES".to_string()))
        );
        assert!(
            !covering_permissions(SecClass::Object, "VIEW DEFINITION")
                .contains(&(SecClass::Object, "ALTER".to_string()))
        );
    }

    #[test]
    fn owner_cannot_be_denied_and_role_owned_schema_grants_members() {
        let mut snap = snapshot();
        user(&mut snap, "owner", None);
        user(&mut snap, "m", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "owner");
        grant(&mut snap, "owner", "dbo.t", "SELECT", Effect::Deny, &[]);
        assert_eq!(
            eval(&snap, "owner", "dbo.t", "SELECT", None).authorization,
            Outcome::Allowed
        );
        member(&mut snap, "m", "r_owner");
        object(&mut snap, "dbo.t2", ResourceKind::Table, "r_owner");
        assert_eq!(
            eval(&snap, "m", "dbo.t2", "SELECT", None).authorization,
            Outcome::Allowed
        );
    }

    #[test]
    fn unmask_follows_scope_and_column_deny() {
        let mut snap = snapshot();
        user(&mut snap, "other", None);
        user(&mut snap, "col", None);
        user(&mut snap, "dbdeny", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        object(&mut snap, "dbo.t_other", ResourceKind::Table, "dbo");
        snap.masks.push(MaskingRule {
            id: NativeId::new("m"),
            resource: NativeId::new("dbo.t"),
            column: "secret".into(),
            kind: MaskKind::DynamicDataMask,
            mask_expression: "default()".into(),
            unmask_action: Some(NativeAction::new("UNMASK")),
            unmask_roles: Vec::new(),
            requires_client_key: false,
            provenance: None,
        });
        for u in ["other", "col", "dbdeny"] {
            grant(&mut snap, u, "dbo.t", "SELECT", Effect::Allow, &[]);
        }
        grant(
            &mut snap,
            "other",
            "dbo.t_other",
            "UNMASK",
            Effect::Allow,
            &[],
        );
        grant(
            &mut snap,
            "col",
            "dbo.t",
            "UNMASK",
            Effect::Allow,
            &["secret"],
        );
        grant(
            &mut snap,
            "dbdeny",
            DATABASE_SCOPE,
            "UNMASK",
            Effect::Allow,
            &[],
        );
        grant(
            &mut snap,
            "dbdeny",
            "dbo.t",
            "UNMASK",
            Effect::Deny,
            &["secret"],
        );
        assert_eq!(
            eval(&snap, "other", "dbo.t", "SELECT", Some("secret")).column_access,
            DataOutcome::Masked
        );
        assert_eq!(
            eval(&snap, "col", "dbo.t", "SELECT", Some("secret")).column_access,
            DataOutcome::FullRows
        );
        assert_eq!(
            eval(&snap, "dbdeny", "dbo.t", "SELECT", Some("secret")).column_access,
            DataOutcome::Masked
        );
    }

    #[test]
    fn hidden_login_with_partial_server_inventory_is_unknown_not_denied() {
        // A collector without VIEW ANY DEFINITION sees the user but not its login, so
        // sysadmin or CONTROL SERVER on that login cannot be ruled out.
        let mut snap = snapshot();
        snap.completeness.insert(
            EvidenceCategory::ServerPermissions,
            EvidenceCompleteness::Partial {
                reason: "Collector lacks VIEW ANY DEFINITION".into(),
            },
        );
        user(&mut snap, "app_reader", None);
        user(&mut snap, "report_bot", None);
        snap.principals[0].attributes.mapped_login_unresolved = true;
        object(&mut snap, "hr.salaries", ResourceKind::Table, "dbo");
        let dec = eval(&snap, "app_reader", "hr.salaries", "SELECT", None);
        assert_eq!(dec.authorization, Outcome::Unknown);
        // Rows a statement may not even be allowed to read are not "all rows".
        assert_eq!(dec.row_access, DataOutcome::Unknown);
        // A user WITHOUT LOGIN has no server identity to hide.
        assert_eq!(
            eval(&snap, "report_bot", "hr.salaries", "SELECT", None).authorization,
            Outcome::Denied
        );
    }

    #[test]
    fn unmask_is_not_applicable_to_views_and_routines() {
        let mut snap = snapshot();
        user(&mut snap, "u", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        object(&mut snap, "dbo.v", ResourceKind::View, "dbo");
        object(&mut snap, "dbo.p", ResourceKind::Procedure, "dbo");
        for obj in ["dbo.v", "dbo.p"] {
            assert_eq!(
                eval(&snap, "u", obj, "UNMASK", None).authorization,
                Outcome::NotApplicable,
                "{obj}"
            );
        }
        assert_ne!(
            eval(&snap, "u", "dbo.t", "UNMASK", None).authorization,
            Outcome::NotApplicable
        );
    }

    #[test]
    fn ownership_chain_cycle_is_bounded_and_unknown() {
        let mut snap = snapshot();
        user(&mut snap, "caller", None);
        object(&mut snap, "dbo.p1", ResourceKind::Procedure, "dbo");
        object(&mut snap, "dbo.p2", ResourceKind::Procedure, "other");
        snap.resources[1].attributes.dependencies = vec![NativeId::new("dbo.p2")];
        snap.resources[2].attributes.dependencies = vec![NativeId::new("dbo.p1")];
        grant(&mut snap, "caller", "dbo.p1", "EXECUTE", Effect::Allow, &[]);
        grant(&mut snap, "caller", "dbo.p2", "EXECUTE", Effect::Allow, &[]);
        let dec = eval(&snap, "caller", "dbo.p1", "EXECUTE", None);
        assert_eq!(dec.authorization, Outcome::Unknown);
        assert!(dec.limitations.iter().any(|l| l.contains("cycle")));
    }

    #[test]
    fn broken_chain_signed_module_and_execute_as_owner() {
        let mut snap = snapshot();
        user(&mut snap, "caller", None);
        user(&mut snap, "cert_user", None);
        user(&mut snap, "s1_owner", None);
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        object(&mut snap, "dbo.v_broken", ResourceKind::View, "s1_owner");
        object(
            &mut snap,
            "dbo.p_signed",
            ResourceKind::Procedure,
            "s1_owner",
        );
        object(&mut snap, "dbo.p_owner", ResourceKind::Procedure, "dbo");
        for i in 2..=4 {
            snap.resources[i].attributes.dependencies = vec![NativeId::new("dbo.t")];
        }
        snap.resources[3].attributes.is_signed_module = true;
        snap.resources[3].attributes.signing_principal = Some(NativeId::new("cert_user"));
        snap.resources[4].attributes.has_dynamic_sql = true;
        snap.resources[4].attributes.security_mode = Some(ExecutionSecurityMode::Definer {
            run_as: NativeId::new("dbo"),
            roles_disabled: false,
        });
        grant(
            &mut snap,
            "caller",
            "dbo.v_broken",
            "SELECT",
            Effect::Allow,
            &[],
        );
        grant(
            &mut snap,
            "caller",
            "dbo.p_signed",
            "EXECUTE",
            Effect::Allow,
            &[],
        );
        grant(
            &mut snap,
            "caller",
            "dbo.p_owner",
            "EXECUTE",
            Effect::Allow,
            &[],
        );
        grant(
            &mut snap,
            "cert_user",
            "dbo.t",
            "SELECT",
            Effect::Allow,
            &[],
        );
        assert_eq!(
            eval(&snap, "caller", "dbo.v_broken", "SELECT", None).authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&snap, "caller", "dbo.p_signed", "EXECUTE", None).authorization,
            Outcome::Allowed
        );
        let owner = eval(&snap, "caller", "dbo.p_owner", "EXECUTE", None);
        assert_eq!(owner.authorization, Outcome::Allowed);
        assert_eq!(
            owner.effective_execution_principal,
            Some(NativeId::new("dbo"))
        );

        // Rights on one column of the view do not mend the broken chain.
        user(&mut snap, "reader", None);
        let view = |snap: &SecuritySnapshot| eval(snap, "reader", "dbo.v_broken", "SELECT", None);
        grant(
            &mut snap,
            "reader",
            "dbo.v_broken",
            "SELECT",
            Effect::Allow,
            &["city"],
        );
        assert_eq!(view(&snap).authorization, Outcome::Denied);
        grant(&mut snap, "reader", "dbo.t", "SELECT", Effect::Allow, &[]);
        let open = view(&snap);
        assert_eq!(open.authorization, Outcome::Conditional);
        assert_eq!(open.column_access, DataOutcome::Unknown);

        // All of the view but one column of its table: the answer names it.
        user(&mut snap, "partly", None);
        let all: &[&str] = &[];
        for (on, columns) in [("dbo.v_broken", all), ("dbo.t", &["city"])] {
            grant(&mut snap, "partly", on, "SELECT", Effect::Allow, columns);
        }
        let some = eval(&snap, "partly", "dbo.v_broken", "SELECT", None);
        assert_eq!(some.authorization, Outcome::Conditional);
        assert!(some.limitations.iter().any(|l| l.contains("city")));
    }

    #[test]
    fn login_without_user_needs_connect_any_database_or_guest() {
        let mut snap = snapshot();
        object(&mut snap, "dbo.t", ResourceKind::Table, "dbo");
        for l in ["nouser", "connector"] {
            snap.principals.push(Principal {
                id: NativeId::new(format!("server:{l}")),
                display_name: l.into(),
                kind: PrincipalKind::Login,
                scope: snap.scope.clone(),
                attributes: PrincipalAttributes {
                    inherit_privileges: true,
                    ..Default::default()
                },
                provenance: None,
            });
        }
        grant(
            &mut snap,
            "server:connector",
            SERVER_SCOPE,
            "SELECT ALL USER SECURABLES",
            Effect::Allow,
            &[],
        );
        grant(
            &mut snap,
            "server:connector",
            SERVER_SCOPE,
            "CONNECT ANY DATABASE",
            Effect::Allow,
            &[],
        );
        assert_eq!(
            eval(&snap, "server:nouser", "dbo.t", "SELECT", None).authorization,
            Outcome::Denied
        );
        assert_eq!(
            eval(&snap, "server:connector", "dbo.t", "SELECT", None).authorization,
            Outcome::Allowed
        );
    }

    #[test]
    fn block_predicates_without_operation_cover_every_write() {
        let kinds = predicate_kinds("BLOCK", None);
        assert_eq!(kinds.len(), 4);
        assert_eq!(predicate_kinds("BLOCK", Some("BEFORE DELETE")).len(), 1);
        assert_eq!(
            predicate_kinds("FILTER", None)[0].0,
            SqlServerPredicateKind::Filter
        );
    }

    #[test]
    fn change_scripts_reject_unknown_permissions_and_quote_securables() {
        let adapter = SqlServerSecurityAdapter::new(DatabaseType::SqlServer);
        let bad = HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("u"),
            resource: NativeId::new("dbo.t"),
            action: NativeAction::new("SELECT ON dbo.t TO x; DROP TABLE y; --"),
            columns: Vec::new(),
            with_grant_option: false,
        };
        assert!(adapter.render_change(&bad).is_err());
        let ok = HypotheticalChange::GrantPrivilege {
            subject: NativeId::new("we]ird"),
            resource: NativeId::new("schema:s]x"),
            action: NativeAction::new("select"),
            columns: Vec::new(),
            with_grant_option: false,
        };
        let script = adapter.render_change(&ok).unwrap();
        assert_eq!(
            script.forward_sql[0],
            "GRANT SELECT ON SCHEMA::[s]]x] TO [we]]ird];"
        );
        let db = HypotheticalChange::DenyPrivilege {
            subject: NativeId::new("u"),
            resource: NativeId::new(DATABASE_SCOPE),
            action: NativeAction::new("UNMASK"),
            columns: Vec::new(),
        };
        assert_eq!(
            adapter.render_change(&db).unwrap().forward_sql[0],
            "DENY UNMASK TO [u] CASCADE;"
        );
        // REVOKE removes a DENY as readily as a GRANT; the rollback must not
        // suggest only GRANT (that would turn a removed DENY into access).
        let revoke = HypotheticalChange::RevokePrivilege {
            subject: NativeId::new("dana"),
            resource: NativeId::new("hr.salaries"),
            action: NativeAction::new("SELECT"),
            columns: Vec::new(),
        };
        assert_eq!(
            adapter.render_change(&revoke).unwrap().rollback_guidance,
            vec![
                "GRANT SELECT ON [hr].[salaries] TO [dana];".to_string(),
                "DENY SELECT ON [hr].[salaries] TO [dana];".to_string(),
            ]
        );
    }

    #[test]
    fn collector_identity_matches_exact_names_only() {
        assert!(collector_is("sa (db user: dbo)", "dbo"));
        assert!(collector_is("sa (db user: dbo)", "sa"));
        assert!(!collector_is("sa (db user: dbo)", "s"));
    }
}

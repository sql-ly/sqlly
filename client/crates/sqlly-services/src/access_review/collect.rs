//! Reads every requested server and database into one review.
//!
//! A server or database that cannot be read becomes a failed scope with the reason, and the rest
//! of the collection carries on. Only cancelling stops it, and then no review is produced.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_core::connection::ConnectionRoute;
use sqlly_core::{ConnectionProfile, DatabaseType, saved_tunnel};

use super::directory::{self, ImportedGroups};
use super::items::{self, Extras, Family};
use super::model::*;
use super::notice::Notice;
use super::record::RecordingExecutor;
use super::same_way::{SameWay, WayTo};
use crate::query::QueryExecutor;
use crate::security_simulator::adapters::{
    CollectedResultSet, cell_bool_flag, cell_str, mysql::mysql_account_id, run_discovery_query,
};
use crate::security_simulator::{
    CancelToken, DiscoveryScope, Effect, EvidenceCategory, EvidenceCompleteness, Grant,
    NativeAction, NativeId, ScopeId, SecuritySnapshot, adapter_for,
};

/// How the PostgreSQL database list marks a database that lets nobody in.
const PG_NO_CONNECTIONS: &str = "connections are not allowed";

/// The template every Oracle container database has.
const PDB_SEED: &str = "PDB$SEED";

/// Databases cloud providers keep for themselves; no customer account can open them.
const PROVIDER_DATABASES: &[&str] = &[
    "rdsadmin",
    "azure_maintenance",
    "azure_sys",
    "cloudsqladmin",
    "alloydbadmin",
];

/// `public`'s rights on built-in SQL Server objects, apart from the extended procedures that are
/// listed as access because public cannot run them by default.
const SQL_SERVER_BUILT_IN: &str = "SELECT pe.state_desc, pe.permission_name, SCHEMA_NAME(ao.schema_id) + N'.' + ao.name + CASE WHEN pe.minor_id = 0 THEN N'' ELSE N' column ' + CONVERT(nvarchar(10), pe.minor_id) END FROM sys.database_permissions pe JOIN sys.all_objects ao ON ao.object_id = pe.major_id LEFT JOIN sys.objects o ON o.object_id = pe.major_id WHERE pe.class = 1 AND pe.grantee_principal_id = 0 AND o.object_id IS NULL AND NOT (ao.type = 'X' AND (ao.name LIKE N'xp[_]%' OR ao.name LIKE N'sp[_]OA%') AND ao.name NOT IN (N'xp_dirtree', N'xp_fileexist', N'xp_fixeddrives', N'xp_getnetname', N'xp_instance_regread', N'xp_msver', N'xp_qv', N'xp_regread', N'xp_replposteor', N'xp_sprintf', N'xp_sscanf'))";

const ORACLE_BUILT_IN: &str = "SELECT CASE GRANTABLE WHEN 'YES' THEN 'GRANT_WITH_GRANT_OPTION' ELSE 'GRANT' END, PRIVILEGE, OWNER || '.' || TABLE_NAME FROM DBA_TAB_PRIVS WHERE GRANTEE = 'PUBLIC' AND OWNER IN (SELECT USERNAME FROM DBA_USERS WHERE ORACLE_MAINTAINED = 'Y')";

/// Rights that differ from what initdb or an extension set up, or from the built-in default where
/// neither did. initdb does not record the rights it gives PUBLIC on information_schema.
const PG_OTHER_RIGHTS: &str = "WITH acls(kind, classid, objid, subid, class, name, owner, acl) AS (SELECT CASE c.relkind WHEN 'S' THEN 's' ELSE 'r' END::\"char\", 'pg_catalog.pg_class'::regclass::oid, c.oid, 0, 'system object', n.nspname || '.' || c.relname, c.relowner, c.relacl FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname IN ('pg_catalog', 'information_schema') UNION ALL SELECT 'c', 'pg_catalog.pg_class'::regclass::oid, c.oid, a.attnum, 'system column', n.nspname || '.' || c.relname || '.' || a.attname, c.relowner, a.attacl FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname IN ('pg_catalog', 'information_schema') AND NOT a.attisdropped UNION ALL SELECT 'f', 'pg_catalog.pg_proc'::regclass::oid, p.oid, 0, 'system function', p.oid::regprocedure::text, p.proowner, p.proacl FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname IN ('pg_catalog', 'information_schema') UNION ALL SELECT 'n', 'pg_catalog.pg_namespace'::regclass::oid, oid, 0, 'system schema', nspname, nspowner, nspacl FROM pg_catalog.pg_namespace WHERE nspname IN ('pg_catalog', 'information_schema') UNION ALL SELECT 'T', 'pg_catalog.pg_type'::regclass::oid, t.oid, 0, 'type', n.nspname || '.' || t.typname, t.typowner, t.typacl FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace UNION ALL SELECT 'l', 'pg_catalog.pg_language'::regclass::oid, oid, 0, 'language', lanname, lanowner, lanacl FROM pg_catalog.pg_language UNION ALL SELECT 'F', 'pg_catalog.pg_foreign_data_wrapper'::regclass::oid, oid, 0, 'foreign data wrapper', fdwname, fdwowner, fdwacl FROM pg_catalog.pg_foreign_data_wrapper UNION ALL SELECT 'S', 'pg_catalog.pg_foreign_server'::regclass::oid, oid, 0, 'foreign server', srvname, srvowner, srvacl FROM pg_catalog.pg_foreign_server UNION ALL SELECT 'L', 'pg_catalog.pg_largeobject'::regclass::oid, oid, 0, 'large object', oid::text, lomowner, lomacl FROM pg_catalog.pg_largeobject_metadata UNION ALL SELECT 't', 'pg_catalog.pg_tablespace'::regclass::oid, oid, 0, 'tablespace', spcname, spcowner, spcacl FROM pg_catalog.pg_tablespace) SELECT CASE x.grantee WHEN 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(x.grantee) END, CASE WHEN x.is_grantable THEN 'GRANT_WITH_GRANT_OPTION' ELSE 'GRANT' END, x.privilege_type, a.class, a.name FROM acls a LEFT JOIN pg_catalog.pg_init_privs i ON i.classoid = a.classid AND i.objoid = a.objid AND i.objsubid = a.subid CROSS JOIN LATERAL pg_catalog.aclexplode(a.acl) x WHERE a.acl IS NOT NULL AND x.grantee <> a.owner AND NOT (x.grantee = 0 AND a.name LIKE 'information\\_schema%' AND x.privilege_type IN ('SELECT', 'USAGE')) AND NOT EXISTS (SELECT 1 FROM pg_catalog.aclexplode(COALESCE(i.initprivs, pg_catalog.acldefault(a.kind, a.owner))) y WHERE y.grantee = x.grantee AND y.privilege_type = x.privilege_type AND (y.is_grantable OR NOT x.is_grantable))";

/// Rights on Oracle's own objects, except those of PUBLIC and of Oracle's own accounts.
const ORACLE_OTHER_RIGHTS: &str = "SELECT GRANTEE, CASE GRANTABLE WHEN 'YES' THEN 'GRANT_WITH_GRANT_OPTION' ELSE 'GRANT' END, PRIVILEGE, CLASS, NAME FROM (SELECT GRANTEE, GRANTABLE, PRIVILEGE, 'system object' CLASS, OWNER || '.' || TABLE_NAME NAME, OWNER FROM DBA_TAB_PRIVS UNION ALL SELECT GRANTEE, GRANTABLE, PRIVILEGE, 'system column', OWNER || '.' || TABLE_NAME || '.' || COLUMN_NAME, OWNER FROM DBA_COL_PRIVS) WHERE OWNER IN (SELECT USERNAME FROM DBA_USERS WHERE ORACLE_MAINTAINED = 'Y') AND GRANTEE <> 'PUBLIC' AND GRANTEE NOT IN (SELECT USERNAME FROM DBA_USERS WHERE ORACLE_MAINTAINED = 'Y') AND GRANTEE NOT IN (SELECT ROLE FROM DBA_ROLES WHERE ORACLE_MAINTAINED = 'Y')";

/// Objects read per database, for ownership. Permissions are read without a cap.
const MAX_OBJECTS: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DatabaseChoice {
    /// Every database the server lists, the engine's own included unless they are to be skipped.
    All,
    Named(Vec<String>),
}

#[derive(Debug, Clone)]
pub struct CollectTarget {
    pub profile: ConnectionProfile,
    pub databases: DatabaseChoice,
}

#[derive(Debug, Clone)]
pub struct CollectOptions {
    pub name: String,
    pub skip_system_databases: bool,
    /// Accounts with no sign-in for this many days are flagged, where the engine records it.
    pub stale_after_days: u32,
    pub imported_groups: Option<ImportedGroups>,
    pub tool_version: String,
}

impl Default for CollectOptions {
    fn default() -> Self {
        Self {
            name: String::new(),
            skip_system_databases: false,
            stale_after_days: 90,
            imported_groups: None,
            tool_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectError {
    NoTargets,
    Cancelled,
    UnsupportedEngine { connection: String, engine: String },
}

impl std::fmt::Display for CollectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTargets => write!(f, "no connections were chosen for this review"),
            Self::Cancelled => write!(f, "collection was cancelled; nothing was saved"),
            Self::UnsupportedEngine { connection, engine } => write!(
                f,
                "{connection} is {engine}; access reviews cover SQL Server, Azure SQL Database, PostgreSQL, MySQL, MariaDB and Oracle"
            ),
        }
    }
}

impl std::error::Error for CollectError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Progress {
    pub server: String,
    /// `None` while the server itself or its directory groups are being read.
    pub database: Option<String>,
    pub done: usize,
    pub total: usize,
}

pub fn supports_engine(engine: DatabaseType) -> bool {
    Family::of(engine).is_some()
}

/// The address a connection uses, which identifies a server across reviews: host and port, the
/// Oracle service or Azure database, and the tunnel or relay it goes through. `localhost:5432` is a
/// different server behind every tunnel.
pub fn server_address(profile: &ConnectionProfile) -> String {
    let host = profile.server.trim();
    let oracle = profile.database_type == DatabaseType::Oracle;
    // An Azure SQL connection reviews one database's accounts, not the logical server's.
    let azure = profile.database_type == DatabaseType::AzureSqlDatabase;
    // Oracle takes a whole connect string here, with its own port and service.
    let whole = oracle && host.contains(['/', '(']);
    let mut address = if host.is_empty() {
        profile.name.clone()
    } else if whole || profile.port == 0 || host.contains([',', '\\']) {
        host.to_lowercase()
    } else {
        format!("{}:{}", host.to_lowercase(), profile.port)
    };
    if azure || oracle && !whole {
        let service = profile.database.as_deref().unwrap_or("").trim();
        if !service.is_empty() {
            address.push('/');
            address.push_str(&service.to_lowercase());
        }
    }
    if let Some(route) = route(profile) {
        address.push_str(" via ");
        address.push_str(&route);
    }
    address
}

/// How the connection gets there, without user names. `None` when it goes straight to the server.
fn route(profile: &ConnectionProfile) -> Option<String> {
    if let ConnectionRoute::ViaRelay {
        relay_device_id, ..
    } = &profile.route
    {
        return Some(format!("relay {relay_device_id}"));
    }
    // The saved tunnel as it is now, which is the one the queries go through.
    let Ok(chain) = saved_tunnel::transport_for(profile) else {
        return profile.tunnel_profile.map(|id| format!("tunnel {id}"));
    };
    let mut hops = Vec::new();
    if let Some(k) = &chain.kube {
        let config = k.kubeconfig.as_deref().unwrap_or("").trim();
        if !config.is_empty() {
            hops.push(format!("kubeconfig {}", without_home(config)));
        }
        hops.push(format!(
            "kubernetes {}/{}/{}/{}:{}",
            k.context.as_deref().unwrap_or("").trim(),
            k.namespace.trim(),
            k.target_kind.label(),
            k.target_name.trim(),
            k.remote_port
        ));
    }
    if let Some(s) = &chain.ssm {
        let host = s.remote_host.as_deref().unwrap_or("").trim();
        let mut hop = format!("ssm {}", s.target.trim());
        for (label, value) in [
            ("to", host),
            ("region", s.region.as_deref().unwrap_or("").trim()),
            ("profile", s.profile.as_deref().unwrap_or("").trim()),
        ] {
            if !value.is_empty() {
                hop.push_str(&format!(" {label} {value}"));
            }
        }
        hops.push(hop);
    }
    if let Some(p) = &chain.proxy {
        hops.push(format!("proxy {}:{}", p.host.trim(), p.port));
    }
    if let Some(s) = &chain.ssh {
        if let Some(jump) = &s.jump {
            hops.push(format!("ssh {}:{}", jump.host.trim(), jump.port));
        }
        hops.push(format!("ssh {}:{}", s.target.host.trim(), s.target.port));
    }
    (!hops.is_empty()).then(|| hops.join(" and ").to_lowercase())
}

/// A path without the user's home folder, whose name is often a person's.
fn without_home(path: &str) -> String {
    let homes = ["HOME", "USERPROFILE"].map(|v| std::env::var(v).unwrap_or_default());
    without_homes(path, &homes)
}

/// Windows paths match in any case and with either slash, as Windows itself reads them.
pub(super) fn without_homes(path: &str, homes: &[String]) -> String {
    let slash = ['/', '\\'];
    let rest_after = |home: &String| {
        let home = home.trim_end_matches(slash);
        if home.is_empty() {
            return None;
        }
        let windows = home.as_bytes().get(1) == Some(&b':') || home.starts_with(r"\\");
        let mut rest = path.chars();
        for h in home.chars() {
            let c = rest.next()?;
            let same = c == h
                || windows
                    && (slash.contains(&c) && slash.contains(&h)
                        || c.to_lowercase().eq(h.to_lowercase()));
            if !same {
                return None;
            }
        }
        let rest = rest.as_str();
        // `/home/lee` is not the start of `/home/leeann`.
        (rest.is_empty() || rest.starts_with(slash)).then(|| format!("~{rest}"))
    };
    homes
        .iter()
        .find_map(rest_after)
        .unwrap_or_else(|| path.to_string())
}

/// What a server says of itself, to tell two connections with one address apart.
#[derive(Default)]
struct Identity {
    /// Unique to one running server. `None` where the engine has nothing that good: hostnames,
    /// ids and folders repeat in every copy of one deployment.
    proof: Option<String>,
    /// When that server started, in epoch seconds, where the proof has no exact start time.
    started: Option<i64>,
    /// Stays the same across restarts, but another server could have it too.
    name: Option<String>,
}

impl Identity {
    fn proves_same(&self, other: &Self) -> bool {
        self.proof.is_some()
            && self.proof == other.proof
            && match (self.started, other.started) {
                // Derived from an uptime in whole seconds.
                (Some(a), Some(b)) => (a - b).abs() <= 2,
                (None, None) => true,
                _ => false,
            }
    }
}

/// `(proof, start time, name)`; see [`Identity`].
fn identity_check_sql(engine: DatabaseType, family: Family) -> &'static str {
    match (family, engine) {
        // Editions 2 to 4 and 8 are whole instances. The `+` makes one missing part void the proof.
        (Family::SqlServer, _) => {
            "SELECT CASE WHEN CAST(SERVERPROPERTY('EngineEdition') AS int) IN (2, 3, 4, 8) THEN CAST(SERVERPROPERTY('ServerName') AS nvarchar(256)) + N' ' + (SELECT CONVERT(nvarchar(36), service_broker_guid) + N' ' + CONVERT(nvarchar(33), create_date, 126) FROM sys.databases WHERE name = N'tempdb') END, NULL, CAST(SERVERPROPERTY('ServerName') AS nvarchar(256)) + CASE WHEN CAST(SERVERPROPERTY('EngineEdition') AS int) IN (2, 3, 4, 8) THEN N'' ELSE N'/' + DB_NAME() END"
        }
        (Family::Postgres, _) => {
            "SELECT system_identifier::text || ' ' || pg_catalog.pg_postmaster_start_time()::text, NULL, system_identifier::text FROM pg_catalog.pg_control_system()"
        }
        (Family::MySql, DatabaseType::MariaDb) => {
            "SELECT NULL, NULL, CONCAT(@@hostname, ' ', @@port, ' ', @@server_id, ' ', @@datadir)"
        }
        // A copied data folder keeps the server_uuid, so the start time has to match as well.
        (Family::MySql, _) => {
            "SELECT CONCAT(@@server_uuid, ' ', @@hostname, ' ', @@port), (SELECT CAST(UNIX_TIMESTAMP() - VARIABLE_VALUE AS SIGNED) FROM performance_schema.global_status WHERE VARIABLE_NAME = 'Uptime'), @@server_uuid"
        }
        (Family::Oracle, _) => {
            "SELECT NULL, NULL, SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') || ' ' || SYS_CONTEXT('USERENV', 'CON_NAME') || ' ' || SYS_CONTEXT('USERENV', 'SERVER_HOST') FROM dual"
        }
    }
}

/// Database lists use the adapter's default connection database when none is set.
fn with_database(profile: &ConnectionProfile, database: &str) -> ConnectionProfile {
    let mut profile = profile.clone();
    profile.database = Some(database.to_string());
    profile
}

struct Collector<'a> {
    options: &'a CollectOptions,
    cancel: &'a CancelToken,
    review: AccessReview,
    items: BTreeMap<String, AccessItem>,
    effective: BTreeSet<EffectiveAccess>,
    /// Names of row policies, for each place where they were read.
    row_policies: BTreeMap<(String, Option<String>), RowPolicies>,
    /// Roles named in the sign-in rules, for each server where those were read.
    sign_in_roles: BTreeMap<String, Vec<String>>,
    /// Databases asked for by name, per server that does not list them.
    not_listed: Vec<(String, String)>,
    /// Servers that said they list only some of their databases.
    hiding: BTreeSet<String>,
    /// Pluggable databases a root container listed: address, database name, their names.
    containers: Vec<(String, String, Vec<String>)>,
}

pub async fn collect(
    executor: &dyn QueryExecutor,
    targets: &[CollectTarget],
    options: &CollectOptions,
    cancel: &CancelToken,
    on_progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<AccessReview, CollectError> {
    let way = &saved_tunnel::way_to_server;
    collect_along(way, executor, targets, options, cancel, on_progress).await
}

pub(super) async fn collect_along(
    way: &WayTo,
    executor: &dyn QueryExecutor,
    targets: &[CollectTarget],
    options: &CollectOptions,
    cancel: &CancelToken,
    on_progress: &(dyn Fn(Progress) + Send + Sync),
) -> Result<AccessReview, CollectError> {
    if targets.is_empty() {
        return Err(CollectError::NoTargets);
    }
    for t in targets {
        if !supports_engine(t.profile.database_type) {
            return Err(CollectError::UnsupportedEngine {
                connection: t.profile.name.clone(),
                engine: t.profile.database_type.display_name().to_string(),
            });
        }
    }
    // Before the addresses are worked out, so that they belong to the same tunnels.
    let same_way = SameWay::new(executor, way, targets);
    let now = now();
    let mut c = Collector {
        options,
        cancel,
        review: AccessReview {
            format: REVIEW_FORMAT.to_string(),
            format_version: REVIEW_VERSION,
            id: uuid::Uuid::new_v4().to_string(),
            name: options.name.trim().to_string(),
            started_at_utc: now.clone(),
            finished_at_utc: now,
            tool_version: options.tool_version.clone(),
            servers: Vec::new(),
            scopes: Vec::new(),
            items: Vec::new(),
            effective: Vec::new(),
            built_in: Vec::new(),
            groups: Vec::new(),
            warnings: Vec::new(),
            queries: Vec::new(),
            content_sha256: String::new(),
            baseline: None,
            decisions: Vec::new(),
            acceptances: Vec::new(),
            library_copy: None,
        },
        items: BTreeMap::new(),
        effective: BTreeSet::new(),
        row_policies: BTreeMap::new(),
        sign_in_roles: BTreeMap::new(),
        not_listed: Vec::new(),
        hiding: BTreeSet::new(),
        containers: Vec::new(),
    };
    for (target, address) in targets.iter().zip(c.addresses(&same_way, targets).await?) {
        let Some(address) = address else { continue };
        let recorder = RecordingExecutor::new(&same_way, &address);
        c.server(&recorder, target, &address, on_progress).await?;
        if same_way.changed(&target.profile) {
            c.way_changed(&address);
        }
        c.review.queries.extend(recorder.take());
    }
    c.unused_imports();
    c.not_listed_anywhere();
    c.unread_containers();
    Ok(c.finish())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

struct DatabaseRow {
    name: String,
    owner: Option<String>,
    system: bool,
    /// Why it cannot be read, when the server already says so.
    blocked: Option<Notice>,
}

impl Collector<'_> {
    fn warn(
        &mut self,
        level: WarningLevel,
        server: Option<&str>,
        database: Option<&str>,
        message: Notice,
    ) {
        let warning = ReviewWarning {
            level,
            server: server.map(str::to_string),
            database: database.map(str::to_string),
            message,
        };
        if !self.review.warnings.contains(&warning) {
            self.review.warnings.push(warning);
        }
    }

    /// Records a limit of the review, at the level the limit itself has.
    fn note(&mut self, server: Option<&str>, database: Option<&str>, message: Notice) {
        self.warn(message.limit_level(), server, database, message);
    }

    fn scope(
        &mut self,
        server: &str,
        database: Option<&str>,
        state: ScopeState,
        reasons: Vec<Notice>,
    ) {
        self.review.scopes.push(ScopeStatus {
            server: server.to_string(),
            database: database.map(str::to_string),
            state,
            reasons,
            collected_at_utc: now(),
            row_policies: None,
            row_policies_sha256: None,
        });
    }

    /// Nobody can say from which query on the answers came from elsewhere, so nothing read from
    /// this server counts as complete.
    fn way_changed(&mut self, address: &str) {
        let scopes = self.review.scopes.iter_mut();
        for scope in scopes.filter(|s| s.server == address) {
            if !scope.reasons.contains(&Notice::TunnelChanged) {
                scope.reasons.insert(0, Notice::TunnelChanged);
            }
            if scope.state == ScopeState::Complete {
                scope.state = ScopeState::Partial;
            }
        }
    }

    fn check_cancelled(&self) -> Result<(), CollectError> {
        if self.cancel.is_cancelled() {
            Err(CollectError::Cancelled)
        } else {
            Ok(())
        }
    }

    /// The address each target is reviewed under, or `None` for one that is proven to repeat an
    /// earlier target. Several servers behind one address get a suffix from what the servers say
    /// of themselves, not from names or order, which people change between reviews.
    async fn addresses(
        &mut self,
        executor: &SameWay<'_>,
        targets: &[CollectTarget],
    ) -> Result<Vec<Option<String>>, CollectError> {
        let plain: Vec<String> = targets.iter().map(|t| server_address(&t.profile)).collect();
        let mut out: Vec<Option<String>> = plain.iter().cloned().map(Some).collect();
        for address in plain.iter().collect::<BTreeSet<_>>() {
            let sharing: Vec<usize> = (0..plain.len()).filter(|n| plain[*n] == *address).collect();
            let mut kept: Vec<(usize, Identity)> = Vec::new();
            let mut repeats = Vec::new();
            let asking = RecordingExecutor::new(executor, address.as_str());
            for n in sharing {
                let profile = &targets[n].profile;
                if kept
                    .iter()
                    .any(|(k, _)| targets[*k].profile.id == profile.id)
                {
                    repeats.push(n);
                    continue;
                }
                kept.push((n, Identity::default()));
            }
            if kept.len() > 1 {
                let mut distinct: Vec<(usize, Identity)> = Vec::new();
                for (n, _) in kept {
                    let mut identity = self.identify(&asking, &targets[n].profile).await;
                    self.check_cancelled()?;
                    if executor.changed(&targets[n].profile) {
                        // The answer may be another server's, and proves nothing.
                        identity = Identity::default();
                    }
                    let same = distinct.iter().any(|(k, other)| {
                        targets[*k].profile.database_type == targets[n].profile.database_type
                            && identity.proves_same(other)
                    });
                    if same {
                        repeats.push(n);
                    } else {
                        distinct.push((n, identity));
                    }
                }
                kept = distinct;
            }
            self.review.queries.extend(asking.take());
            for n in repeats {
                out[n] = None;
                let connection = targets[n].profile.name.clone();
                self.note(
                    Some(address.as_str()),
                    None,
                    Notice::DuplicateConnection { connection },
                );
            }
            if kept.len() < 2 {
                continue;
            }
            for (at, (n, identity)) in kept.iter().enumerate() {
                let profile = &targets[*n].profile;
                let connection = &sha256_hex(profile.id.0.to_string().as_bytes())[..8];
                let suffix = match &identity.name {
                    Some(name) => {
                        let mut suffix = sha256_hex(name.as_bytes())[..8].to_string();
                        if kept
                            .iter()
                            .filter(|(_, i)| i.name.as_ref() == Some(name))
                            .count()
                            > 1
                        {
                            suffix = format!("{suffix}-{connection}");
                        }
                        suffix
                    }
                    None => format!("connection-{connection}"),
                };
                let own = format!("{address} #{suffix}");
                // Two proofs that differ settle it, as long as both servers gave one.
                for (k, other) in &kept[..at] {
                    let settled = identity.proof.is_some() && other.proof.is_some();
                    let differ =
                        matches!((&identity.name, &other.name), (Some(a), Some(b)) if a != b);
                    if !settled && !differ {
                        self.note(
                            Some(&own),
                            None,
                            Notice::PossiblySameServer {
                                connection: profile.name.clone(),
                                other: targets[*k].profile.name.clone(),
                            },
                        );
                    }
                }
                out[*n] = Some(own);
            }
        }
        Ok(out)
    }

    async fn identify(
        &self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
    ) -> Identity {
        let Some(family) = Family::of(profile.database_type) else {
            return Identity::default();
        };
        let sql = identity_check_sql(profile.database_type, family);
        let rows = run_discovery_query(executor, profile, sql, self.cancel).await;
        let Some(row) = rows.ok().and_then(|rs| rs.rows.into_iter().next()) else {
            return Identity::default();
        };
        let started = text(&row, 1).and_then(|t| t.parse().ok());
        // Without its start time a MySQL id does not prove anything.
        let needs_start = family == Family::MySql;
        Identity {
            proof: text(&row, 0).filter(|_| !needs_start || started.is_some()),
            started,
            name: text(&row, 2),
        }
    }

    async fn server(
        &mut self,
        executor: &RecordingExecutor<'_>,
        target: &CollectTarget,
        address: &str,
        on_progress: &(dyn Fn(Progress) + Send + Sync),
    ) -> Result<(), CollectError> {
        self.check_cancelled()?;
        let profile = &target.profile;
        let family = Family::of(profile.database_type).expect("engine checked before collecting");
        let mut record = ServerRecord {
            address: address.to_string(),
            connection_name: profile.name.clone(),
            engine: profile.database_type,
            reported_name: None,
            version: None,
            edition: None,
            collector: None,
            server_time_utc: None,
            databases_seen: Vec::new(),
            sign_in_roles: None,
        };
        on_progress(Progress {
            server: address.to_string(),
            database: None,
            done: 0,
            total: 0,
        });

        let identity =
            run_discovery_query(executor, profile, identity_sql(family), self.cancel).await;
        self.check_cancelled()?;
        let row = match identity {
            Ok(rs) => rs.rows.into_iter().next().unwrap_or_default(),
            Err(e) => {
                self.review.servers.push(record);
                self.scope(address, None, ScopeState::Failed, vec![Notice::error(&e)]);
                return Ok(());
            }
        };
        record.reported_name = text(&row, 0);
        record.version = text(&row, 1);
        record.edition = text(&row, 2);
        record.collector = text(&row, 3).map(|name| match name.rsplit_once('@') {
            // CURRENT_USER() leaves out the quotes every other place has.
            Some((user, host)) if family == Family::MySql => mysql_account_id(user, host),
            _ => name,
        });
        record.server_time_utc = text(&row, 4);
        let azure = profile.database_type == DatabaseType::AzureSqlDatabase
            || (family == Family::SqlServer && text(&row, 5).as_deref() == Some("5"));

        let per_database = matches!(family, Family::SqlServer | Family::Postgres);
        let mut databases: Vec<DatabaseRow> = Vec::new();
        if per_database {
            let all = target.databases == DatabaseChoice::All;
            databases = self
                .databases(executor, profile, family, address, all)
                .await;
            self.check_cancelled()?;
            record.databases_seen = databases.iter().map(|d| d.name.clone()).collect();
        }
        let mut server_reasons: Vec<Notice> = Vec::new();
        if family == Family::Oracle {
            let container = text(&row, 5);
            let name = record.reported_name.clone().unwrap_or_default();
            self.container(
                executor,
                profile,
                address,
                (container.as_deref(), &name),
                &mut server_reasons,
            )
            .await;
        }
        self.review.servers.push(record);

        let mut server_extras = self
            .server_extras(
                executor,
                profile,
                family,
                address,
                azure,
                &mut server_reasons,
            )
            .await;
        self.limitations(family, address, azure);

        let mut groups: BTreeSet<String> = BTreeSet::new();
        if per_database {
            let chosen = self.choose(&target.databases, databases, profile, address);
            let total = chosen.len();
            let mut any_read = false;
            if total == 0 {
                server_reasons.push(Notice::NoDatabaseRead);
            }
            for (done, database) in chosen.into_iter().enumerate() {
                self.check_cancelled()?;
                on_progress(Progress {
                    server: address.to_string(),
                    database: Some(database.name.clone()),
                    done,
                    total,
                });
                server_extras.database_owner = database.owner.clone();
                server_extras.system_database = family == Family::SqlServer && database.system;
                server_extras.shipped.clear();
                server_extras
                    .grants
                    .retain(|g| g.subject.as_str().starts_with("server:"));
                let found = self
                    .database(
                        executor,
                        &with_database(profile, &database.name),
                        family,
                        address,
                        Some(&database.name),
                        azure,
                        &mut server_extras,
                        &mut server_reasons,
                    )
                    .await?;
                if let Some(found) = found {
                    any_read = true;
                    groups.extend(found);
                }
            }
            // Accounts of the server are read through a database, so without one nothing here is
            // known, and it must not pass for a server that has no accounts.
            if total > 0 && !any_read {
                server_reasons.push(Notice::NoDatabaseRead);
            }
        } else {
            if matches!(target.databases, DatabaseChoice::Named(_)) {
                self.note(Some(address), None, Notice::DatabaseFilterIgnored);
            }
            // Group members are a SQL Server matter, so the names found here are not used.
            self.database(
                executor,
                profile,
                family,
                address,
                None,
                azure,
                &mut server_extras,
                &mut server_reasons,
            )
            .await?;
        }
        server_reasons.sort();
        server_reasons.dedup();
        let state = if server_reasons.is_empty() {
            ScopeState::Complete
        } else {
            ScopeState::Partial
        };
        self.scope(address, None, state, server_reasons);

        self.groups(executor, profile, address, groups).await
    }

    /// An Oracle connection sees one container. `(CON_ID, "DB_UNIQUE_NAME/CON_NAME")` says which:
    /// 1 is the root, 0 a database without containers, anything else a pluggable database.
    async fn container(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        address: &str,
        (id, reported): (Option<&str>, &str),
        server_reasons: &mut Vec<Notice>,
    ) {
        let (database, container) = reported.split_once('/').unwrap_or((reported, ""));
        match id {
            None | Some("0") => {}
            Some("1") => {
                let sql = "SELECT NAME FROM V$PDBS ORDER BY NAME";
                let names: Vec<String> = run_discovery_query(executor, profile, sql, self.cancel)
                    .await
                    .map(|rs| rs.rows.iter().filter_map(|r| cell_str(r, 0)).collect())
                    .unwrap_or_default();
                // An account limited to the root gets an empty list instead of an error. The seed
                // is in every full list.
                if !names.iter().any(|n| n == PDB_SEED) {
                    server_reasons.push(Notice::OraclePdbsUnknown);
                }
                let names = names.into_iter().filter(|n| n != PDB_SEED).collect();
                self.containers
                    .push((address.to_string(), database.to_string(), names));
            }
            Some(_) => self.note(
                Some(address),
                None,
                Notice::OracleOnePdb {
                    name: container.to_string(),
                },
            ),
        }
    }

    /// Pluggable databases a root listed and no other connection of this review read.
    fn unread_containers(&mut self) {
        for (address, database, names) in std::mem::take(&mut self.containers) {
            let read = |name: &String| {
                let reported = format!("{database}/{name}");
                self.review.servers.iter().any(|s| {
                    s.engine == DatabaseType::Oracle
                        && s.reported_name.as_ref() == Some(&reported)
                        && self
                            .review
                            .scope(&s.address, None)
                            .is_some_and(|x| x.state != ScopeState::Failed)
                })
            };
            let names: Vec<String> = names.into_iter().filter(|n| !read(n)).collect();
            if names.is_empty() {
                continue;
            }
            if let Some(scope) = self
                .review
                .scopes
                .iter_mut()
                .find(|s| s.server == address && s.database.is_none())
            {
                scope.reasons.insert(0, Notice::OraclePdbsUnread { names });
                if scope.state == ScopeState::Complete {
                    scope.state = ScopeState::Partial;
                }
            }
        }
    }

    async fn databases(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        family: Family,
        address: &str,
        all: bool,
    ) -> Vec<DatabaseRow> {
        // The last column says whether the account sees every database. SQL Server leaves out the
        // others without a word, and so does Azure SQL from inside a user database.
        let sql = match family {
            Family::SqlServer => {
                "SELECT name, state_desc, CAST(HAS_DBACCESS(name) AS int), COALESCE(SUSER_SNAME(owner_sid), CONVERT(nvarchar(200), owner_sid, 1)), CASE WHEN database_id <= 4 OR name = N'distribution' THEN 1 ELSE 0 END, CASE WHEN CAST(SERVERPROPERTY('EngineEdition') AS int) = 5 THEN CASE WHEN DB_NAME() = N'master' THEN 1 ELSE 0 END ELSE COALESCE(HAS_PERMS_BY_NAME(NULL, NULL, 'VIEW ANY DATABASE'), 0) END FROM sys.databases ORDER BY name"
            }
            _ => {
                "SELECT datname, CASE WHEN datallowconn THEN 'ONLINE' ELSE 'connections are not allowed' END, CASE WHEN pg_catalog.has_database_privilege(oid, 'CONNECT') THEN 1 ELSE 0 END, pg_catalog.pg_get_userbyid(datdba), CASE WHEN datistemplate OR datname = 'postgres' THEN 1 ELSE 0 END, 1 FROM pg_catalog.pg_database WHERE datname <> 'template0' ORDER BY datname"
            }
        };
        match run_discovery_query(executor, profile, sql, self.cancel).await {
            Ok(rs) => {
                if rs.rows.iter().any(|row| !cell_bool_flag(row, 5)) {
                    // Naming the databases makes the rest of the list irrelevant to this review.
                    let level = if all {
                        WarningLevel::Incomplete
                    } else {
                        WarningLevel::Information
                    };
                    self.warn(level, Some(address), None, Notice::DatabaseListPartial);
                    self.hiding.insert(address.to_string());
                }
                rs.rows
                    .iter()
                    .filter_map(|row| {
                        let state = cell_str(row, 1).unwrap_or_default();
                        let blocked = if state == PG_NO_CONNECTIONS {
                            Some(Notice::DatabaseRefusesConnections)
                        } else if !state.eq_ignore_ascii_case("ONLINE") {
                            Some(Notice::DatabaseUnavailable { state })
                        } else if !cell_bool_flag(row, 2) {
                            Some(Notice::NoDatabaseAccess)
                        } else {
                            None
                        };
                        Some(DatabaseRow {
                            name: cell_str(row, 0)?,
                            owner: cell_str(row, 3),
                            system: cell_bool_flag(row, 4),
                            blocked,
                        })
                    })
                    .collect()
            }
            Err(e) => {
                self.warn(
                    WarningLevel::Incomplete,
                    Some(address),
                    None,
                    Notice::DatabaseListUnread {
                        error: Notice::cause(&e),
                    },
                );
                Vec::new()
            }
        }
    }

    /// Applies the choice, and records every database that was wanted but cannot be read.
    fn choose(
        &mut self,
        choice: &DatabaseChoice,
        listed: Vec<DatabaseRow>,
        profile: &ConnectionProfile,
        address: &str,
    ) -> Vec<DatabaseRow> {
        let mut wanted = match choice {
            DatabaseChoice::All if listed.is_empty() => {
                // No list: fall back to the one database the connection opens.
                let name = profile.database.clone().unwrap_or_default();
                if name.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![unlisted(&name)]
                }
            }
            DatabaseChoice::All => {
                let names: Vec<String> = listed
                    .iter()
                    .filter(|d| d.system && self.options.skip_system_databases)
                    .map(|d| d.name.clone())
                    .collect();
                if !names.is_empty() {
                    let message = Notice::SystemDatabasesSkipped { names };
                    self.note(Some(address), None, message);
                }
                listed
                    .into_iter()
                    .filter(|d| !d.system || !self.options.skip_system_databases)
                    .collect()
            }
            DatabaseChoice::Named(names) => {
                let mut listed = listed;
                let have_list = !listed.is_empty();
                let mut taken: Vec<String> = Vec::new();
                names
                    .iter()
                    .filter_map(|name| {
                        if taken.contains(name) {
                            return None;
                        }
                        let exact = listed.iter().position(|d| &d.name == name);
                        match exact.or_else(|| {
                            listed
                                .iter()
                                .position(|d| d.name.eq_ignore_ascii_case(name))
                        }) {
                            Some(n) => {
                                let found = listed.swap_remove(n);
                                taken.push(found.name.clone());
                                Some(found)
                            }
                            // `sales` after `Sales`: the same database, unless both are listed.
                            None if have_list
                                && taken.iter().any(|t| t.eq_ignore_ascii_case(name)) =>
                            {
                                let name = name.clone();
                                self.note(Some(address), None, Notice::DatabaseNamedTwice { name });
                                None
                            }
                            None if have_list => {
                                self.not_listed.push((address.to_string(), name.clone()));
                                None
                            }
                            None => {
                                taken.push(name.clone());
                                Some(unlisted(name))
                            }
                        }
                    })
                    .collect()
            }
        };
        let mut providers = Vec::new();
        wanted.retain(|d| match &d.blocked {
            Some(_) if PROVIDER_DATABASES.contains(&d.name.as_str()) => {
                providers.push(d.name.clone());
                false
            }
            Some(reason) => {
                self.scope(
                    address,
                    Some(&d.name),
                    ScopeState::Failed,
                    vec![reason.clone()],
                );
                false
            }
            None => true,
        });
        if !providers.is_empty() {
            self.note(
                Some(address),
                None,
                Notice::ProviderDatabases { names: providers },
            );
        }
        wanted
    }

    #[allow(clippy::too_many_arguments)]
    async fn database(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        family: Family,
        address: &str,
        database: Option<&str>,
        azure: bool,
        extras: &mut Extras,
        server_reasons: &mut Vec<Notice>,
    ) -> Result<Option<BTreeSet<String>>, CollectError> {
        let scope = DiscoveryScope {
            scope: match database {
                Some(db) => ScopeId::database(profile.id.0.to_string(), db.to_string()),
                None => ScopeId::server(profile.id.0.to_string(), profile.server.clone()),
            },
            include_system_objects: false,
            max_objects: MAX_OBJECTS,
        };
        let snap = adapter_for(profile.database_type)
            .discover(executor, profile, &scope, self.cancel)
            .await;
        self.check_cancelled()?;
        if snap
            .principals
            .iter()
            .all(|p| p.display_name.eq_ignore_ascii_case("public"))
        {
            // A failed sign-in is the cause of everything after it, so it comes first.
            let reason = [
                EvidenceCategory::SessionContext,
                EvidenceCategory::Principals,
            ]
            .into_iter()
            .find_map(|c| gap(&snap, c))
            .unwrap_or(Notice::NoAccountsRead);
            if database.is_some() {
                self.scope(address, database, ScopeState::Failed, vec![reason]);
            } else {
                server_reasons.push(reason);
            }
            return Ok(None);
        }

        let mut reasons = Vec::new();
        if database.is_some() && extras.database_owner.is_none() {
            reasons.push(Notice::DatabaseOwnerUnknown);
        }
        self.database_extras(
            executor,
            profile,
            (family, address),
            database,
            extras,
            &mut reasons,
        )
        .await;
        self.check_cancelled()?;
        completeness(
            &snap,
            family,
            azure,
            &mut reasons,
            server_reasons,
            database.is_some(),
        );
        if snap.resources.len() >= MAX_OBJECTS {
            let limit = Notice::ObjectLimit { limit: MAX_OBJECTS };
            if !reasons.contains(&limit) {
                reasons.push(limit);
            }
        }

        let built = items::build(&items::Context {
            server: address,
            database,
            family,
            snap: &snap,
            extras,
        });
        self.review.built_in.extend(built.built_in);
        for name in built.ambiguous {
            reasons.push(Notice::AmbiguousName { name });
        }
        if built.effective_truncated {
            reasons.push(Notice::EffectiveLimit {
                limit: items::MAX_EFFECTIVE_ROWS,
            });
        }
        for item in built.items {
            // Something server-wide is seen once per database, and a role can be powerful in one
            // database only: the strongest reading counts.
            self.items
                .entry(item.key.clone())
                .and_modify(|e| {
                    if item.elevation > e.elevation {
                        e.elevation = item.elevation;
                        e.elevation_source.clone_from(&item.elevation_source);
                    }
                    e.add_grant(&item);
                })
                .or_insert(item);
        }
        self.effective.extend(built.effective);
        match database {
            Some(db) => {
                let state = if reasons.is_empty() {
                    ScopeState::Complete
                } else {
                    ScopeState::Partial
                };
                self.scope(address, Some(db), state, reasons);
            }
            None => server_reasons.extend(reasons),
        }
        Ok(Some(built.groups))
    }

    /// Server-wide facts the simulator does not collect.
    async fn server_extras(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        family: Family,
        address: &str,
        azure: bool,
        server_reasons: &mut Vec<Notice>,
    ) -> Extras {
        let mut extras = Extras::default();
        match family {
            Family::SqlServer if azure => {}
            Family::SqlServer => {
                let sql = "SELECT name, CONVERT(varchar(33), create_date, 126), CONVERT(varchar(33), CAST(LOGINPROPERTY(name, 'PasswordLastSetTime') AS datetime), 126), COALESCE(CAST(LOGINPROPERTY(name, 'IsExpired') AS int), 0) FROM sys.server_principals WHERE type IN ('S','U','G','E','X')";
                if let Some(rs) = self
                    .facts(executor, profile, sql, address, |error| {
                        Notice::LoginDatesUnread { error }
                    })
                    .await
                {
                    for row in &rs.rows {
                        let Some(name) = cell_str(row, 0) else {
                            continue;
                        };
                        let id = format!("server:{name}");
                        if cell_bool_flag(row, 3) {
                            extras.expired.insert(id.clone());
                        }
                        let facts = AccountFacts {
                            created: text(row, 1),
                            password_changed: text(row, 2),
                            ..Default::default()
                        };
                        extras.facts.insert(id, facts);
                    }
                }
                let sql = "SELECT g.name, sp.state_desc, sp.permission_name, sp.class_desc, COALESCE(e.name, CONVERT(nvarchar(20), sp.major_id)) FROM sys.server_permissions sp JOIN sys.server_principals g ON g.principal_id = sp.grantee_principal_id LEFT JOIN sys.endpoints e ON sp.class = 105 AND e.endpoint_id = sp.major_id WHERE sp.class NOT IN (100, 101)";
                match run_discovery_query(executor, profile, sql, self.cancel).await {
                    Ok(rs) => extras.grants.extend(other_grants(&rs, "server:")),
                    Err(e) => server_reasons.push(Notice::EndpointPermissionsUnread {
                        error: Notice::cause(&e),
                    }),
                }
            }
            Family::Postgres => {
                let sql = "SELECT rolname, rolsuper, rolcreaterole, rolcreatedb, rolreplication, rolbypassrls, rolvaliduntil::text, COALESCE(rolvaliduntil < now(), false) FROM pg_catalog.pg_roles";
                let attributes = run_discovery_query(executor, profile, sql, self.cancel).await;
                if let Err(e) = &attributes {
                    server_reasons.push(Notice::RoleAttributesUnread {
                        error: Notice::cause(e),
                    });
                }
                if let Ok(rs) = attributes {
                    for row in &rs.rows {
                        let Some(name) = cell_str(row, 0) else {
                            continue;
                        };
                        let held: Vec<String> = [
                            (1, "SUPERUSER"),
                            (2, "CREATEROLE"),
                            (3, "CREATEDB"),
                            (4, "REPLICATION"),
                            (5, "BYPASSRLS"),
                        ]
                        .iter()
                        .filter(|(n, _)| cell_bool_flag(row, *n))
                        .map(|(_, a)| (*a).to_string())
                        .collect();
                        if !held.is_empty() {
                            extras.attributes.insert(name.clone(), held);
                        }
                        if cell_bool_flag(row, 7) {
                            extras.expired.insert(name.clone());
                        }
                        if let Some(expires) = text(row, 6) {
                            extras.facts.insert(
                                name,
                                AccountFacts {
                                    expires: Some(expires),
                                    ..Default::default()
                                },
                            );
                        }
                    }
                }
            }
            Family::MySql if profile.database_type != DatabaseType::MariaDb => {
                let sql = "SELECT User, Host, DATE_FORMAT(password_last_changed, '%Y-%m-%dT%H:%i:%s'), CASE WHEN password_expired = 'Y' THEN 1 ELSE 0 END FROM mysql.user";
                if let Some(rs) = self
                    .facts(executor, profile, sql, address, |error| {
                        Notice::PasswordDatesUnread { error }
                    })
                    .await
                {
                    for row in &rs.rows {
                        let (Some(user), Some(host)) = (cell_str(row, 0), cell_str(row, 1)) else {
                            continue;
                        };
                        let id = mysql_account_id(&user, &host);
                        if cell_bool_flag(row, 3) {
                            extras.expired.insert(id.clone());
                        }
                        let facts = AccountFacts {
                            password_changed: text(row, 2),
                            ..Default::default()
                        };
                        extras.facts.insert(id, facts);
                    }
                }
            }
            Family::MySql => {}
            Family::Oracle => {
                let sql = "SELECT USERNAME, TO_CHAR(CREATED, 'YYYY-MM-DD\"T\"HH24:MI:SS'), TO_CHAR(SYS_EXTRACT_UTC(LAST_LOGIN), 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), TO_CHAR(EXPIRY_DATE, 'YYYY-MM-DD\"T\"HH24:MI:SS'), ACCOUNT_STATUS FROM DBA_USERS";
                if let Some(rs) = self
                    .facts(executor, profile, sql, address, |error| {
                        Notice::SignInDatesUnread { error }
                    })
                    .await
                {
                    let cutoff = (chrono::Utc::now()
                        - chrono::Duration::days(i64::from(self.options.stale_after_days)))
                    .format("%Y-%m-%dT%H:%M:%S")
                    .to_string();
                    for row in &rs.rows {
                        let Some(name) = cell_str(row, 0) else {
                            continue;
                        };
                        let facts = AccountFacts {
                            created: text(row, 1),
                            last_login: text(row, 2),
                            expires: text(row, 3),
                            ..Default::default()
                        };
                        // Never signed in counts from the day the account was made.
                        let last = facts.last_login.as_ref().or(facts.created.as_ref());
                        if last.is_some_and(|l| l.as_str() < cutoff.as_str()) {
                            extras.stale.insert(name.clone());
                        }
                        // In the grace period the password still works.
                        let status = cell_str(row, 4).unwrap_or_default().to_ascii_uppercase();
                        if status.replace("EXPIRED(GRACE)", "").contains("EXPIRED") {
                            extras.expired.insert(name.clone());
                        }
                        extras.facts.insert(name, facts);
                    }
                }
            }
        }
        extras
    }

    /// A read of dates. Failing it hides no access, so the place still counts as read.
    async fn facts(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        sql: &str,
        address: &str,
        notice: fn(Box<Notice>) -> Notice,
    ) -> Option<CollectedResultSet> {
        match run_discovery_query(executor, profile, sql, self.cancel).await {
            Ok(rs) => Some(rs),
            Err(e) => {
                self.warn(
                    WarningLevel::Incomplete,
                    Some(address),
                    None,
                    notice(Notice::cause(&e)),
                );
                None
            }
        }
    }

    async fn database_extras(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        (family, address): (Family, &str),
        database: Option<&str>,
        extras: &mut Extras,
        reasons: &mut Vec<Notice>,
    ) {
        match family {
            Family::SqlServer => {
                let sql = "SELECT gp.name, pe.state_desc, pe.permission_name, pe.class_desc, COALESCE(ty.name, a.name, ce.name, sk.name, ak.name, x.name, ao.name, CONVERT(nvarchar(20), pe.major_id)) FROM sys.database_permissions pe JOIN sys.database_principals gp ON gp.principal_id = pe.grantee_principal_id LEFT JOIN sys.objects o ON pe.class = 1 AND o.object_id = pe.major_id LEFT JOIN sys.all_objects ao ON pe.class = 1 AND ao.object_id = pe.major_id LEFT JOIN sys.types ty ON pe.class = 6 AND ty.user_type_id = pe.major_id LEFT JOIN sys.assemblies a ON pe.class = 5 AND a.assembly_id = pe.major_id LEFT JOIN sys.certificates ce ON pe.class = 25 AND ce.certificate_id = pe.major_id LEFT JOIN sys.symmetric_keys sk ON pe.class = 24 AND sk.symmetric_key_id = pe.major_id LEFT JOIN sys.asymmetric_keys ak ON pe.class = 26 AND ak.asymmetric_key_id = pe.major_id LEFT JOIN sys.xml_schema_collections x ON pe.class = 10 AND x.xml_collection_id = pe.major_id WHERE pe.class NOT IN (0, 1, 3, 4) OR (pe.class = 1 AND o.object_id IS NULL AND (gp.name <> N'public' OR (ao.type = 'X' AND (ao.name LIKE N'xp[_]%' OR ao.name LIKE N'sp[_]OA%') AND ao.name NOT IN (N'xp_dirtree', N'xp_fileexist', N'xp_fixeddrives', N'xp_getnetname', N'xp_instance_regread', N'xp_msver', N'xp_qv', N'xp_regread', N'xp_replposteor', N'xp_sprintf', N'xp_sscanf'))))";
                match run_discovery_query(executor, profile, sql, self.cancel).await {
                    Ok(rs) => extras.grants.extend(other_grants(&rs, "")),
                    Err(e) => reasons.push(Notice::OtherPermissionsUnread {
                        error: Notice::cause(&e),
                    }),
                }
            }
            Family::Postgres => {
                let sql = "SELECT CASE x.grantee WHEN 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(x.grantee) END, x.privilege_type, x.is_grantable, pg_catalog.pg_get_userbyid(x.grantor) FROM pg_catalog.pg_database d CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(d.datacl, pg_catalog.acldefault('d', d.datdba))) x WHERE d.datname = current_database() AND x.grantee <> d.datdba";
                match run_discovery_query(executor, profile, sql, self.cancel).await {
                    Ok(rs) => extras.grants.extend(rs.rows.iter().filter_map(|row| {
                        let mut found = grant(
                            &cell_str(row, 0)?,
                            &format!("database:{}", database.unwrap_or_default()),
                            &cell_str(row, 1)?,
                            Effect::Allow,
                            cell_bool_flag(row, 2),
                        );
                        found.grantor = cell_str(row, 3).map(NativeId::new);
                        Some(found)
                    })),
                    Err(e) => reasons.push(Notice::DatabasePrivilegesUnread {
                        error: Notice::cause(&e),
                    }),
                }
                // Only some logins may read these rules, and nothing about access is missing without
                // them. A line PostgreSQL cannot parse has no names, so then nothing is claimed.
                if !self.sign_in_roles.contains_key(address)
                    && let Ok(rs) =
                        run_discovery_query(executor, profile, SIGN_IN_ROLES, self.cancel).await
                    && let Some(roles) = rs.rows.iter().map(|r| cell_str(r, 0)).collect()
                {
                    self.sign_in_roles.insert(address.to_string(), roles);
                }
                let sql = "SELECT count(*)::text FROM pg_catalog.pg_default_acl";
                match run_discovery_query(executor, profile, sql, self.cancel).await {
                    Ok(rs) => {
                        if let Some(count) = rs.rows.first().and_then(|r| cell_str(r, 0))
                            && count != "0"
                        {
                            self.note(Some(address), database, Notice::DefaultPrivileges { count });
                        }
                    }
                    Err(e) => self.warn(
                        WarningLevel::Incomplete,
                        Some(address),
                        database,
                        Notice::CatalogUnread {
                            source: "pg_catalog.pg_default_acl".to_string(),
                            error: Notice::cause(&e),
                        },
                    ),
                }
            }
            Family::MySql | Family::Oracle => {}
        }
        let place = (address.to_string(), database.map(str::to_string));
        let server = self.review.servers.iter().find(|s| s.address == address);
        if server.is_some_and(|s| family == Family::SqlServer && has_no_row_policies(s)) {
            self.row_policies.insert(place, RowPolicies::of(&[]));
        } else if let Some(sql) = row_policies_sql(family)
            && let Ok(rs) = run_discovery_query(executor, profile, &sql, self.cancel).await
        {
            let rows: Vec<(Option<String>, Option<String>)> = rs
                .rows
                .iter()
                .map(|row| (cell_str(row, 0), cell_str(row, 1)))
                .collect();
            self.row_policies.insert(place, RowPolicies::of(&rows));
        }
        if let Err(e) = self
            .other_rights(executor, profile, family, (address, database), extras)
            .await
        {
            let error = Notice::cause(&e);
            self.note(Some(address), database, Notice::OtherRightsUnread { error });
        }
    }

    fn built_in(
        &mut self,
        address: &str,
        database: Option<&str>,
        principal: &str,
        rights: &CollectedResultSet,
    ) {
        self.review
            .built_in
            .extend(rights.rows.iter().filter_map(|row| {
                let state = cell_str(row, 0)?;
                let right = cell_str(row, 1)?;
                Some(BuiltInRight {
                    server: address.to_string(),
                    database: database.map(str::to_string),
                    principal: principal.to_string(),
                    entitlement: if state == "GRANT_WITH_GRANT_OPTION" {
                        format!("{right} WITH GRANT OPTION")
                    } else {
                        right
                    },
                    resource: cell_str(row, 2),
                    denied: state == "DENY",
                })
            }));
    }

    /// Rights outside the ones the simulator models, as grants on `other:` resources. For built-in
    /// objects only what differs from the engine's defaults, where the engine says what those are.
    async fn other_rights(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        family: Family,
        (address, database): (&str, Option<&str>),
        extras: &mut Extras,
    ) -> Result<(), String> {
        let cancel = self.cancel;
        let read = async |sql: &str| run_discovery_query(executor, profile, sql, cancel).await;
        match family {
            Family::SqlServer => {
                // The rest is read with the certificates and assemblies.
                self.built_in(
                    address,
                    database,
                    "public",
                    &read(SQL_SERVER_BUILT_IN).await?,
                );
                if extras.system_database {
                    let sql = "SELECT SCHEMA_NAME(schema_id) + N'.' + name FROM sys.objects WHERE is_ms_shipped = 1";
                    let shipped = read(sql).await?;
                    extras.shipped = shipped.rows.iter().filter_map(|r| cell_str(r, 0)).collect();
                }
            }
            Family::Postgres => {
                extras
                    .grants
                    .extend(other_grants(&read(PG_OTHER_RIGHTS).await?, ""));
                // Added in PostgreSQL 15.
                let sql = "SELECT CASE WHEN pg_catalog.to_regclass('pg_catalog.pg_parameter_acl') IS NULL THEN 0 ELSE 1 END";
                if read(sql)
                    .await?
                    .rows
                    .first()
                    .is_some_and(|r| cell_bool_flag(r, 0))
                {
                    let sql = "SELECT CASE x.grantee WHEN 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(x.grantee) END, CASE WHEN x.is_grantable THEN 'GRANT_WITH_GRANT_OPTION' ELSE 'GRANT' END, x.privilege_type, 'parameter', p.parname FROM pg_catalog.pg_parameter_acl p CROSS JOIN LATERAL pg_catalog.aclexplode(p.paracl) x WHERE x.grantee <> 10";
                    extras.grants.extend(other_grants(&read(sql).await?, ""));
                }
            }
            Family::MySql => {
                let sql = "SELECT User, Host, Proxied_user, Proxied_host, With_grant FROM mysql.proxies_priv";
                for row in &read(sql).await?.rows {
                    let cell = |n| cell_str(row, n).unwrap_or_default();
                    let (holder, target) = ((cell(0), cell(1)), (cell(2), cell(3)));
                    let default =
                        holder.0 == "root" && holder.1 == "localhost" && target.0.is_empty();
                    if default {
                        continue;
                    }
                    let target = if target.0.is_empty() {
                        "any account".to_string()
                    } else {
                        mysql_account_id(&target.0, &target.1)
                    };
                    extras.grants.push(grant(
                        &mysql_account_id(&holder.0, &holder.1),
                        &format!("other:account:{target}"),
                        "PROXY",
                        Effect::Allow,
                        cell_bool_flag(row, 4),
                    ));
                }
                if profile.database_type == DatabaseType::MariaDb {
                    let sql = "SELECT COUNT(*) FROM mysql.user WHERE is_role = 'Y'";
                    let roles = read(sql).await?;
                    if let Some(count) = roles.rows.first().and_then(|r| text(r, 0))
                        && count != "0"
                    {
                        self.note(
                            Some(address),
                            None,
                            Notice::MariadbRoleAdminOmitted { count },
                        );
                    }
                }
            }
            Family::Oracle => {
                extras
                    .grants
                    .extend(other_grants(&read(ORACLE_OTHER_RIGHTS).await?, ""));
                self.built_in(address, None, "PUBLIC", &read(ORACLE_BUILT_IN).await?);
                let sql =
                    "SELECT PROXY, 'GRANT', 'CONNECT THROUGH', 'account', CLIENT FROM DBA_PROXIES";
                extras.grants.extend(other_grants(&read(sql).await?, ""));
            }
        }
        Ok(())
    }

    fn limitations(&mut self, family: Family, address: &str, azure: bool) {
        let mut say = |message: Notice| {
            self.note(Some(address), None, message);
        };
        match family {
            Family::SqlServer => {
                if azure {
                    say(Notice::AzureServerLevel);
                    say(Notice::AzureEntraGroups);
                }
                say(Notice::SqlServerNoSignInDates);
                say(Notice::SqlServerOwners);
            }
            Family::Postgres => {
                say(Notice::PostgresNoSignInDates);
                say(Notice::PostgresSignInRules);
                say(Notice::PostgresOwners);
            }
            Family::MySql => {
                say(Notice::MysqlNoSignInDates);
            }
            Family::Oracle => {
                say(Notice::OracleOsGroups);
                say(Notice::OracleOwners);
            }
        }
    }

    async fn groups(
        &mut self,
        executor: &RecordingExecutor<'_>,
        profile: &ConnectionProfile,
        address: &str,
        groups: BTreeSet<String>,
    ) -> Result<(), CollectError> {
        for group in groups {
            self.check_cancelled()?;
            let imported = self
                .options
                .imported_groups
                .as_ref()
                .and_then(|i| i.expand(address, &group));
            let expansion = match imported {
                Some(expansion) => expansion,
                None if group.contains('\\') => {
                    directory::expand_windows_group(executor, profile, address, &group, self.cancel)
                        .await
                }
                None => directory::not_expanded(address, &group, Notice::EntraGroup),
            };
            self.review.groups.push(expansion);
        }
        self.check_cancelled()
    }

    fn unused_imports(&mut self) {
        let Some(imported) = &self.options.imported_groups else {
            return;
        };
        // Groups nested in others are used without holding access themselves.
        let used: BTreeSet<String> = self
            .review
            .groups
            .iter()
            .filter(|g| g.source == GroupSource::ImportedFile)
            .flat_map(|g| {
                std::iter::once(g.group.to_lowercase())
                    .chain(g.members.iter().map(|m| m.name.to_lowercase()))
            })
            .collect();
        let names: Vec<String> = imported
            .names()
            .filter(|n| !used.contains(&n.to_lowercase()))
            .map(str::to_string)
            .collect();
        if !names.is_empty() {
            self.note(None, None, Notice::UnusedImportedGroups { names });
        }
    }

    /// A named database usually lives on one of several servers, so its absence elsewhere is only
    /// noted. One that no server lists is a gap: a typing mistake must not look like a clean read.
    /// So is one missing from a list the server itself calls partial.
    fn not_listed_anywhere(&mut self) {
        for (address, name) in std::mem::take(&mut self.not_listed) {
            let found = !self.hiding.contains(&address)
                && self.review.servers.iter().any(|s| {
                    s.databases_seen
                        .iter()
                        .any(|d| d.eq_ignore_ascii_case(&name))
                });
            if found {
                self.note(Some(&address), None, Notice::DatabaseElsewhere { name });
            } else {
                self.scope(
                    &address,
                    Some(&name),
                    ScopeState::Failed,
                    vec![Notice::DatabaseMissing],
                );
            }
        }
    }

    /// A Windows account without CONNECT of its own still gets in when a group it is in may.
    fn connect_through_groups(&mut self) {
        let gets_in = |i: &AccessItem| {
            !i.has_flag(AccountFlag::CannotConnect) && !i.has_flag(AccountFlag::Disabled)
        };
        let mut found = Vec::new();
        for (n, item) in self.review.items.iter().enumerate() {
            if item.kind != AssignmentKind::Account || !item.has_flag(AccountFlag::CannotConnect) {
                continue;
            }
            for group in self.review.groups.iter().filter(|g| {
                g.server == item.server
                    && g.members
                        .iter()
                        .any(|m| same_account(&m.name, &item.principal))
            }) {
                let open = self.review.items.iter().any(|i| {
                    i.kind == AssignmentKind::Account
                        && i.server == item.server
                        && i.database == item.database
                        && i.principal.eq_ignore_ascii_case(&group.group)
                        && gets_in(i)
                });
                if open {
                    found.push((n, group.group.clone()));
                }
            }
        }
        for (n, group) in found {
            let item = &mut self.review.items[n];
            item.flags.remove(&AccountFlag::CannotConnect);
            item.connects_through.push(ConnectRoute {
                right: "CONNECT".to_string(),
                member_of: Some(group),
                server_wide: false,
            });
        }
    }

    /// Every SQL Server database repeats the rights master has on system objects; once is enough.
    fn count_built_in(&mut self) {
        let mut rights = std::mem::take(&mut self.review.built_in);
        rights.sort();
        rights.dedup();
        let in_master: BTreeSet<BuiltInRight> = rights
            .iter()
            .filter(|r| r.database.as_deref() == Some("master"))
            .cloned()
            .collect();
        rights.retain(|r| r.is_master_or_none() || !in_master.contains(&r.in_master()));
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for right in &rights {
            *counts.entry(right.server.clone()).or_default() += 1;
        }
        self.review.built_in = rights;
        for (server, count) in counts {
            let count = count.to_string();
            self.note(Some(&server), None, Notice::BuiltInRights { count });
        }
    }

    fn finish(mut self) -> AccessReview {
        self.review.items = std::mem::take(&mut self.items).into_values().collect();
        self.review.items.sort_by(|a, b| {
            (
                &a.server,
                &a.database,
                a.principal.to_lowercase(),
                a.kind,
                &a.key,
            )
                .cmp(&(
                    &b.server,
                    &b.database,
                    b.principal.to_lowercase(),
                    b.kind,
                    &b.key,
                ))
        });
        for s in &mut self.review.servers {
            s.sign_in_roles = self.sign_in_roles.remove(&s.address);
        }
        for s in &mut self.review.scopes {
            let place = (s.server.clone(), s.database.clone());
            if let Some(found) = self.row_policies.remove(&place) {
                s.row_policies = Some(found.names);
                s.row_policies_sha256 = found.sha256;
            }
        }
        self.count_built_in();
        self.connect_through_groups();
        self.review.effective = self.effective.into_iter().collect();
        self.review.finished_at_utc = now();
        self.review.seal();
        self.review
    }
}

fn unlisted(name: &str) -> DatabaseRow {
    DatabaseRow {
        name: name.to_string(),
        owner: None,
        system: false,
        blocked: None,
    }
}

/// Roles the lines of `pg_hba.conf` ask about: `+role`, a role a rejecting line names, and with
/// `samerole` the role called like the database. NULL stands for a line with an error.
const SIGN_IN_ROLES: &str = "SELECT CASE WHEN u.name LIKE '+%' THEN substr(u.name, 2) ELSE u.name END FROM pg_catalog.pg_hba_file_rules r CROSS JOIN LATERAL unnest(r.user_name) u(name) WHERE r.error IS NULL AND (u.name LIKE '+%' OR r.auth_method = 'reject' AND u.name <> 'all') UNION SELECT d.datname::text FROM pg_catalog.pg_hba_file_rules r CROSS JOIN pg_catalog.pg_database d WHERE r.database && ARRAY['samerole', 'samegroup'] UNION SELECT NULL FROM pg_catalog.pg_hba_file_rules r WHERE r.error IS NOT NULL ORDER BY 1";

/// The row policies of one place: what they are called, and a hash of what they say.
struct RowPolicies {
    names: Vec<String>,
    sha256: Option<String>,
}

impl RowPolicies {
    /// From rows of a name and a definition. One policy can have several.
    fn of(rows: &[(Option<String>, Option<String>)]) -> Self {
        let names: BTreeSet<String> = rows.iter().filter_map(|(name, _)| name.clone()).collect();
        let all: Option<BTreeSet<(&str, &str)>> = rows
            .iter()
            .map(|(name, says)| Some((name.as_deref()?, says.as_deref()?)))
            .collect();
        let sha256 = all
            .filter(|_| rows.len() < MAX_ROW_POLICIES)
            .and_then(|all| serde_json::to_vec(&all).ok())
            .map(|text| sha256_hex(&text));
        Self {
            names: names.into_iter().collect(),
            sha256,
        }
    }
}

/// SQL Server before 2016 has no row policies and no view that would say so. Azure gives an old
/// version number and has them.
fn has_no_row_policies(server: &ServerRecord) -> bool {
    let major = server.version.as_deref().and_then(|v| v.split('.').next());
    let azure = server.engine == DatabaseType::AzureSqlDatabase
        || server
            .edition
            .as_deref()
            .is_some_and(|e| e.trim().eq_ignore_ascii_case("SQL Azure"));
    !azure
        && major
            .and_then(|m| m.parse::<u32>().ok())
            .is_some_and(|m| m < 13)
}

/// Policies someone set up to show each person only some rows, with what each says. A definition
/// this login may not see is NULL. A failed read is not a gap in who has access; it only means that
/// nothing is claimed about leaving a role. The code of functions a policy calls is not read.
fn row_policies_sql(family: Family) -> Option<String> {
    const MAX: usize = MAX_ROW_POLICIES;
    match family {
        // The descriptions have another collation than the names.
        Family::SqlServer => Some(format!(
            "SELECT TOP ({MAX}) SCHEMA_NAME(p.schema_id) + N'.' + p.name, CASE WHEN r.object_id IS NULL THEN N'none' ELSE r.predicate_type_desc COLLATE DATABASE_DEFAULT + NCHAR(31) + COALESCE(r.operation_desc COLLATE DATABASE_DEFAULT, N'all') + NCHAR(31) + OBJECT_SCHEMA_NAME(r.target_object_id) COLLATE DATABASE_DEFAULT + N'.' + OBJECT_NAME(r.target_object_id) COLLATE DATABASE_DEFAULT + NCHAR(31) + r.predicate_definition COLLATE DATABASE_DEFAULT END + NCHAR(31) + CAST(p.is_schema_bound AS nvarchar(1)) FROM sys.security_policies p LEFT JOIN sys.security_predicates r ON r.object_id = p.object_id WHERE p.is_enabled = 1 ORDER BY 1, r.security_predicate_id"
        )),
        // A policy does nothing until the table has row security switched on. PostgreSQL 9 has no
        // polpermissive.
        Family::Postgres => Some(format!(
            "SELECT p.polname || ' on ' || n.nspname || '.' || c.relname, concat_ws(chr(31), (SELECT string_agg(CASE WHEN o.id = 0 THEN 'PUBLIC' ELSE quote_ident(COALESCE(r.rolname::text, o.id::text)) END, ',' ORDER BY r.rolname) FROM unnest(p.polroles) o(id) LEFT JOIN pg_catalog.pg_roles r ON r.oid = o.id), p.polcmd::text, COALESCE(to_jsonb(p) ->> 'polpermissive', 'true'), c.relforcerowsecurity::text) || chr(31) || CASE WHEN p.polqual IS NULL THEN 'none' ELSE 'using ' || pg_catalog.pg_get_expr(p.polqual, p.polrelid) END || chr(31) || CASE WHEN p.polwithcheck IS NULL THEN 'none' ELSE 'check ' || pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid) END FROM pg_catalog.pg_policy p JOIN pg_catalog.pg_class c ON c.oid = p.polrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE c.relrowsecurity ORDER BY 1 LIMIT {MAX}"
        )),
        Family::Oracle => Some(format!(
            "SELECT * FROM (SELECT p.POLICY_NAME || ' on ' || p.OBJECT_OWNER || '.' || p.OBJECT_NAME, CASE WHEN p.PF_OWNER IS NOT NULL AND p.FUNCTION IS NOT NULL THEN p.POLICY_GROUP || CHR(31) || p.PF_OWNER || CHR(31) || p.PACKAGE || CHR(31) || p.FUNCTION || CHR(31) || p.SEL || CHR(31) || p.INS || CHR(31) || p.UPD || CHR(31) || p.DEL || CHR(31) || p.IDX || CHR(31) || p.CHK_OPTION || CHR(31) || p.POLICY_TYPE || CHR(31) || (SELECT LISTAGG(c.SEC_REL_COLUMN || ' ' || c.COLUMN_OPTION, ',') WITHIN GROUP (ORDER BY c.SEC_REL_COLUMN) FROM DBA_SEC_RELEVANT_COLS c WHERE c.OBJECT_OWNER = p.OBJECT_OWNER AND c.OBJECT_NAME = p.OBJECT_NAME AND c.POLICY_GROUP = p.POLICY_GROUP AND c.POLICY_NAME = p.POLICY_NAME) END FROM DBA_POLICIES p WHERE p.ENABLE = 'YES' AND p.OBJECT_OWNER IN (SELECT USERNAME FROM DBA_USERS WHERE ORACLE_MAINTAINED = 'N') ORDER BY 1) WHERE ROWNUM <= {MAX}"
        )),
        Family::MySql => None,
    }
}

fn text(row: &[sqlly_core::CellValue], n: usize) -> Option<String> {
    cell_str(row, n)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn identity_sql(family: Family) -> &'static str {
    match family {
        Family::SqlServer => {
            "SELECT CAST(SERVERPROPERTY('ServerName') AS nvarchar(256)), CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)), CAST(SERVERPROPERTY('Edition') AS nvarchar(128)), ORIGINAL_LOGIN(), CONVERT(varchar(33), SYSUTCDATETIME(), 126) + 'Z', CAST(SERVERPROPERTY('EngineEdition') AS nvarchar(10))"
        }
        Family::Postgres => {
            "SELECT NULLIF(concat_ws(':', host(inet_server_addr()), inet_server_port()::text), ''), current_setting('server_version'), NULL::text, session_user::text, to_char(now() AT TIME ZONE 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), NULL::text"
        }
        Family::MySql => {
            "SELECT @@hostname, VERSION(), @@version_comment, CURRENT_USER(), DATE_FORMAT(UTC_TIMESTAMP(), '%Y-%m-%dT%H:%i:%sZ'), NULL"
        }
        Family::Oracle => {
            "SELECT SYS_CONTEXT('USERENV', 'DB_UNIQUE_NAME') || '/' || SYS_CONTEXT('USERENV', 'CON_NAME'), (SELECT MAX(VERSION) FROM PRODUCT_COMPONENT_VERSION), NULL, SYS_CONTEXT('USERENV', 'SESSION_USER'), TO_CHAR(SYS_EXTRACT_UTC(SYSTIMESTAMP), 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'), SYS_CONTEXT('USERENV', 'CON_ID') FROM dual"
        }
    }
}

pub(super) fn grant(
    subject: &str,
    resource: &str,
    action: &str,
    effect: Effect,
    delegable: bool,
) -> Grant {
    Grant {
        subject: NativeId::new(subject),
        resource: NativeId::new(resource),
        action: NativeAction::new(action),
        columns: Vec::new(),
        effect,
        grantor: None,
        delegable,
        is_default_acl: false,
        is_future_grant: false,
        host_scope: None,
        condition: None,
        provenance: None,
    }
}

/// Rows of `grantee, state, permission, class, name` for securables the adapter does not model.
fn other_grants(rs: &CollectedResultSet, prefix: &str) -> Vec<Grant> {
    rs.rows
        .iter()
        .filter_map(|row| {
            let (effect, delegable) = match cell_str(row, 1)?.as_str() {
                "DENY" => (Effect::Deny, false),
                "GRANT_WITH_GRANT_OPTION" => (Effect::Allow, true),
                "GRANT" => (Effect::Allow, false),
                _ => return None,
            };
            let class = cell_str(row, 3)?.to_ascii_lowercase().replace('_', " ");
            Some(grant(
                &format!("{prefix}{}", cell_str(row, 0)?),
                &format!("other:{class}:{}", cell_str(row, 4)?),
                &cell_str(row, 2)?,
                effect,
                delegable,
            ))
        })
        .collect()
}

/// Why the adapter could not fully read a category, or `None` when it did or never said.
fn gap(snap: &SecuritySnapshot, category: EvidenceCategory) -> Option<Notice> {
    match snap.completeness.get(&category)? {
        EvidenceCompleteness::Complete => None,
        EvidenceCompleteness::Partial { reason } | EvidenceCompleteness::Unavailable { reason } => {
            Some(match snap.gaps.get(&category) {
                Some(gap) => gap.into(),
                None => Notice::error(reason),
            })
        }
    }
}

/// Sorts what the adapter could not see into server-wide and per-database reasons.
fn completeness(
    snap: &SecuritySnapshot,
    family: Family,
    azure: bool,
    reasons: &mut Vec<Notice>,
    server_reasons: &mut Vec<Notice>,
    per_database: bool,
) {
    use EvidenceCategory::*;
    // Every PostgreSQL database shares the roles and their memberships, so a gap there is a gap
    // in the server-wide list as well.
    let shared = |c: EvidenceCategory| {
        per_database && family == Family::Postgres && matches!(c, Principals | RoleMemberships)
    };
    for category in [
        SessionContext,
        Principals,
        RoleMemberships,
        ServerPermissions,
        ObjectPermissions,
        ColumnPermissions,
        Ownership,
    ] {
        // Azure never shows server principals: a limit of the service, already stated.
        if azure && category == ServerPermissions {
            continue;
        }
        let Some(reason) = gap(snap, category) else {
            continue;
        };
        if shared(category) && !server_reasons.contains(&reason) {
            server_reasons.push(reason.clone());
        }
        let out = if per_database && category == ServerPermissions {
            &mut *server_reasons
        } else {
            &mut *reasons
        };
        if !out.contains(&reason) {
            out.push(reason);
        }
    }
    for (required, notice) in [
        (Principals, Notice::AccountsUnconfirmed),
        (RoleMemberships, Notice::MembershipsUnconfirmed),
        (ObjectPermissions, Notice::PermissionsUnconfirmed),
    ] {
        if !snap.completeness.contains_key(&required) {
            if shared(required) {
                server_reasons.push(notice.clone());
            }
            reasons.push(notice);
        }
    }
}
